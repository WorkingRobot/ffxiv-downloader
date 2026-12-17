use crate::file::patch_ref::PatchRef;
use crate::file::version::PatchVersion;
use anyhow::{Context, Result};
use bytes::Bytes;
use flate2::read::DeflateDecoder;
use futures::{FutureExt, Stream, StreamExt, TryFutureExt, TryStreamExt, future, stream};
use http_content_range::{ContentRange, ContentRangeBytes};
use multer::Multipart;
use prometheus::{
    Histogram, HistogramOpts, HistogramVec, IntCounterVec, IntGaugeVec, Opts, Registry,
};
use reqwest::{
    Client, Response, StatusCode,
    header::{self, HeaderMap},
};
use reqwest_leaky_bucket::leaky_bucket::RateLimiter;
use reqwest_middleware::{ClientBuilder, ClientWithMiddleware};
use reqwest_retry::{Jitter, RetryTransientMiddleware, policies::ExponentialBackoff};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use std::{fmt, io::Read, slice};
use tokio::sync::Semaphore;
use tokio_util::io::StreamReader;

const MAX_RANGE_HEADER_SIZE: usize = 8800;
const MAX_RANGES_PER_REQUEST: usize = 400;
const MIN_RANGE_DISTANCE: u64 = 1 << 9;
const BODY_ATTEMPTS: u32 = 4;
/// How long a host's refusal holds before it is asked for a full batch again.
const AT_ONCE_RECHECK: Duration = Duration::from_secs(60 * 60);

/// Reference to a `DataRef` by its indices
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DataReference {
    pub file_name_index: usize,
    pub data_ref_index: usize,
}

/// Reference to a `PatchRef` by its indices
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PatchReference(DataReference);

/// Represents merged/consolidated HTTP ranges for efficient downloading
/// Matches the C# `MergedRange` class functionality
#[derive(Debug, Clone)]
pub struct MergedRange {
    pub offset: u64,
    pub size: u64,
    pub parts: Vec<PatchRef>,
}

impl MergedRange {
    /// Create a new merged range from a single patch reference
    pub fn new(patch_ref: PatchRef) -> Self {
        Self {
            offset: patch_ref.offset,
            size: patch_ref.size as u64,
            parts: vec![patch_ref],
        }
    }

    /// Try to add another patch reference to this range
    ///
    /// Returns true if merged, false if the reference starts too far past the end to be worth
    /// pulling the bytes in between. Callers add references in ascending offset order, so the
    /// comparison is against this range's end: testing the other direction can never be true for
    /// sorted input, which silently merged every reference in a patch into one range spanning the
    /// whole file.
    pub fn try_add(&mut self, patch_ref: &PatchRef) -> bool {
        if patch_ref.offset > self.offset + self.size + MIN_RANGE_DISTANCE {
            false
        } else {
            self.size = self
                .size
                .max(patch_ref.offset + patch_ref.size as u64 - self.offset);
            self.parts.push(patch_ref.clone());
            true
        }
    }

    pub fn end(&self) -> u64 {
        self.offset + self.size - 1
    }

    /// Get the range header string for this range
    pub fn to_range_header_value(&self) -> String {
        self.to_string()
    }
}

impl fmt::Display for MergedRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.offset, self.end())
    }
}

fn host(url: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .ok()?
        .host_str()
        .map(ToOwned::to_owned)
}

/// A batch of HTTP ranges to download together
#[derive(Debug, Default)]
pub struct RangeBatch(Vec<MergedRange>);

impl RangeBatch {
    /// Try to add a range to this batch
    /// Returns true if added successfully, false if it would exceed the range or header limits
    pub fn try_add(&mut self, range: MergedRange, at_once: usize) -> bool {
        if self.0.len() >= at_once {
            return false;
        }
        self.0.push(range);
        if self.to_range_header().len() > MAX_RANGE_HEADER_SIZE {
            self.0.pop(); // Remove last added range if it exceeds limit
            false
        } else {
            true
        }
    }

    pub fn to_range_header(&self) -> String {
        self.to_string()
    }
}

impl fmt::Display for RangeBatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bytes=")?;
        for (i, range) in self.0.iter().enumerate() {
            if i > 0 {
                write!(f, ",")?;
            }
            write!(f, "{range}")?;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct Downloader {
    client: ClientWithMiddleware,
    semaphore: Semaphore,
    /// How many ranges a host, or one patch on it, will answer at once, where it has refused
    /// more. The Chinese CDN takes 32 and answers a 33rd with a 416 whatever their offsets, so
    /// what it bounds is the count rather than the header's length.
    at_once: Mutex<HashMap<String, (usize, Instant)>>,
    metrics: Metrics,
}

#[derive(Debug, Clone)]
struct Metrics {
    requests: IntCounterVec,
    ranges: IntCounterVec,
    bytes: IntCounterVec,
    body_retries: IntCounterVec,
    duration: HistogramVec,
    queue_wait: Histogram,
    at_once: IntGaugeVec,
}

impl Metrics {
    fn new() -> prometheus::Result<Self> {
        let buckets = vec![
            0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0,
        ];
        Ok(Self {
            requests: IntCounterVec::new(
                Opts::new("xiv_dl_requests_total", "Patch requests by host and status"),
                &["host", "status"],
            )?,
            ranges: IntCounterVec::new(
                Opts::new("xiv_dl_ranges_total", "Patch ranges received"),
                &["host"],
            )?,
            bytes: IntCounterVec::new(
                Opts::new("xiv_dl_bytes_total", "Patch bytes received"),
                &["host"],
            )?,
            body_retries: IntCounterVec::new(
                Opts::new(
                    "xiv_dl_body_retries_total",
                    "Responses cut off before every range was read",
                ),
                &["host"],
            )?,
            duration: HistogramVec::new(
                HistogramOpts::new(
                    "xiv_dl_request_duration_seconds",
                    "Patch request time from send to body read, rate limiting included",
                )
                .buckets(buckets.clone()),
                &["host"],
            )?,
            queue_wait: Histogram::with_opts(
                HistogramOpts::new(
                    "xiv_dl_queue_wait_seconds",
                    "Time spent waiting for a download slot",
                )
                .buckets(buckets),
            )?,
            at_once: IntGaugeVec::new(
                Opts::new(
                    "xiv_dl_ranges_at_once",
                    "Ranges a host or patch is asked for per request, where it has refused more",
                ),
                &["scope"],
            )?,
        })
    }

    fn register(&self, registry: &Registry) -> prometheus::Result<()> {
        registry.register(Box::new(self.requests.clone()))?;
        registry.register(Box::new(self.ranges.clone()))?;
        registry.register(Box::new(self.bytes.clone()))?;
        registry.register(Box::new(self.body_retries.clone()))?;
        registry.register(Box::new(self.duration.clone()))?;
        registry.register(Box::new(self.queue_wait.clone()))?;
        registry.register(Box::new(self.at_once.clone()))
    }
}

impl Downloader {
    pub fn new(max_concurrent_downloads: usize) -> Result<Self> {
        let client = Client::builder()
            .pool_max_idle_per_host(max_concurrent_downloads)
            .read_timeout(std::time::Duration::from_secs(5))
            .user_agent("FFXIV PATCH CLIENT")
            .build()
            .context("Failed to create HTTP client")?;

        let limiter = RateLimiter::builder()
            .max(32)
            .initial(64)
            .refill(16)
            .interval(Duration::from_millis(500))
            .build();

        let retry_policy = ExponentialBackoff::builder()
            .retry_bounds(Duration::from_secs(1), Duration::from_secs(15))
            .jitter(Jitter::Bounded)
            .base(2)
            .build_with_total_retry_duration(Duration::from_secs(30));

        let client = ClientBuilder::new(client)
            .with(RetryTransientMiddleware::new_with_policy(retry_policy))
            .with(reqwest_leaky_bucket::rate_limit_all(limiter))
            .build();

        Ok(Self {
            client,
            semaphore: Semaphore::new(max_concurrent_downloads),
            at_once: Mutex::default(),
            metrics: Metrics::new()?,
        })
    }

    pub fn register_metrics(&self, registry: &Registry) -> prometheus::Result<()> {
        self.metrics.register(registry)
    }

    fn at_once(&self, url: &str) -> usize {
        let held = &mut *self.at_once.lock().unwrap();
        [Some(url.to_owned()), host(url)]
            .into_iter()
            .flatten()
            .filter_map(|scope| match held.get(&scope) {
                Some(&(at_once, since)) if since.elapsed() < AT_ONCE_RECHECK => Some(at_once),
                Some(_) => {
                    held.remove(&scope);
                    self.metrics.at_once.remove_label_values(&[&scope]).ok();
                    None
                }
                None => None,
            })
            .min()
            .unwrap_or(MAX_RANGES_PER_REQUEST)
    }

    fn serves_fewer(&self, scope: String, at_once: usize) {
        let held = &mut *self.at_once.lock().unwrap();
        let known = held
            .entry(scope.clone())
            .or_insert((at_once, Instant::now()));
        *known = (known.0.min(at_once), Instant::now());
        self.metrics
            .at_once
            .with_label_values(&[&scope])
            .set(known.0 as i64);
    }

    pub fn get_patch_data<'a>(
        &self,
        base_patch_url: &str,
        refs: impl Iterator<Item = (&'a PatchVersion, &'a PatchRef)>,
    ) -> impl Stream<Item = Result<((Arc<PatchVersion>, PatchRef), Bytes)>> + Send {
        let refs_by_version = refs.into_iter().fold(
            HashMap::new(),
            |mut acc: HashMap<&_, Vec<&_>>, (version, patch_ref)| {
                acc.entry(version).or_default().push(patch_ref);
                acc
            },
        );

        let base_patch_url = base_patch_url.trim_end_matches('/');

        let stream_by_version = refs_by_version.into_iter().map(|(version, patches)| {
            self.get_patch_data_for_version(base_patch_url, version, patches)
        });

        stream::select_all(stream_by_version)
    }

    fn get_patch_data_for_version(
        &self,
        base_patch_url: &str,
        version: &PatchVersion,
        mut patches: Vec<&PatchRef>,
    ) -> impl Stream<Item = Result<((Arc<PatchVersion>, PatchRef), Bytes)>> + Send {
        patches.sort_by_key(|patch| patch.offset);
        let mut merged_ranges: Vec<MergedRange> = vec![];
        for patch_ref in patches {
            if let Some(last) = merged_ranges.last_mut()
                && last.try_add(patch_ref)
            {
                continue;
            }
            merged_ranges.push(MergedRange::new(patch_ref.clone()));
        }

        let url = format!("{base_patch_url}/{version}.patch");
        let at_once = self.at_once(&url);
        let mut range_batches: Vec<RangeBatch> = vec![];
        for range in merged_ranges {
            if let Some(last) = range_batches.last_mut()
                && last.try_add(range.clone(), at_once)
            {
                continue;
            }
            range_batches.push(RangeBatch(vec![range]));
        }

        let version = Arc::new(version.clone());
        let batch_streams = range_batches.into_iter().map(|batch| {
            let version = version.clone();
            let url = url.clone();
            async move {
                let fetched = self.fetch_ranges(&url, &batch.0).await?;
                Ok::<_, anyhow::Error>(stream::iter(
                    fetched
                        .into_iter()
                        .map(move |(range, bytes)| Ok(((version.clone(), range), bytes))),
                ))
            }
            .try_flatten_stream()
            .boxed()
        });

        let range_streams =
            stream::select_all(batch_streams).map_ok(|((version, range), bytes)| {
                stream::iter(range.parts.into_iter().map(move |patch_ref| {
                    let relative_start = patch_ref
                        .offset
                        .checked_sub(range.offset)
                        .expect("PatchRef offset should always be within range");
                    let relative_end = relative_start + patch_ref.size as u64;
                    Ok((
                        (version.clone(), patch_ref.clone()),
                        bytes.slice(relative_start as usize..relative_end as usize),
                    ))
                }))
                .and_then(|((version, patch_ref), bytes)| {
                    if patch_ref.is_compressed {
                        async move {
                            let decompressed = Self::decompress_patch_data(&bytes)?;
                            Ok(((version, patch_ref), Bytes::from(decompressed)))
                        }
                        .boxed()
                    } else {
                        future::ok(((version, patch_ref), bytes)).boxed()
                    }
                })
            });

        range_streams.try_flatten_unordered(None)
    }

    async fn fetch_ranges(
        &self,
        url: &str,
        ranges: &[MergedRange],
    ) -> Result<Vec<(MergedRange, Bytes)>> {
        let parts = self.request_ranges(url, ranges, 0).await?;
        let paired = Self::pair_with_ranges(ranges, parts)?;
        // A server may answer a request for several ranges with only one of them, which pairs up
        // cleanly and leaves the refs behind the rest holding no data at all.
        anyhow::ensure!(
            paired.len() == ranges.len(),
            "{url} answered {} of {} requested ranges",
            paired.len(),
            ranges.len()
        );
        Ok(paired)
    }

    async fn request_ranges(
        &self,
        url: &str,
        ranges: &[MergedRange],
        attempt: u32,
    ) -> Result<Vec<(ContentRangeBytes, Bytes)>> {
        let host = host(url).unwrap_or_default();
        let queued = Instant::now();
        let permit = self.semaphore.acquire().await?;
        self.metrics
            .queue_wait
            .observe(queued.elapsed().as_secs_f64());
        let header = RangeBatch(ranges.to_vec()).to_range_header();
        log::debug!(
            "Downloading {} ({:.2} MiB; {} ranges) {}",
            url,
            ranges.iter().map(|r| r.size).sum::<u64>() as f64 / (1 << 20) as f64,
            ranges.len(),
            self.semaphore.available_permits()
        );

        let started = Instant::now();
        let response = self
            .client
            .get(url)
            .header(header::RANGE, header)
            .send()
            .await
            .inspect_err(|_| {
                self.metrics
                    .requests
                    .with_label_values(&[host.as_str(), "error"])
                    .inc();
            })?;
        self.metrics
            .requests
            .with_label_values(&[host.as_str(), response.status().as_str()])
            .inc();

        // A host that will only serve so many ranges at once refuses the whole request, rather
        // than answering with the ones it will serve. Every ref is in the patch it names, so the
        // count is the only thing a refusal can be about: back off, remember it, and ask again.
        // A 503 refuses ranges past a point that varies by file, on the Taiwanese CDN and on
        // Akamai alike, so only that file is asked one range at a time.
        let refused = match response.status() {
            StatusCode::RANGE_NOT_SATISFIABLE => Some((host.clone(), ranges.len() * 4 / 5)),
            StatusCode::SERVICE_UNAVAILABLE => Some((url.to_owned(), 1)),
            _ => None,
        };
        if let Some((scope, at_once)) = refused.filter(|_| ranges.len() > 1) {
            drop(response);
            drop(permit);
            self.serves_fewer(scope, at_once);
            log::debug!("{url} refused {} ranges at once", ranges.len());
            let mut parts = Vec::with_capacity(ranges.len());
            let mut rest = ranges;
            while !rest.is_empty() {
                let (head, tail) = rest.split_at(self.at_once(url).min(rest.len()));
                parts.extend(Box::pin(self.request_ranges(url, head, attempt)).await?);
                rest = tail;
            }
            return Ok(parts);
        }
        let response = response.error_for_status()?;

        // A server that will not serve several ranges at once answers with the whole file rather
        // than a 206, which for a patch is tens of megabytes to reach a few kilobytes. The Korean
        // CDN serves one range at a time perfectly well, so ask it that way instead. Dropping the
        // response before its body is read leaves the download unmade.
        if response.status() == StatusCode::OK && ranges.len() > 1 {
            drop(response);
            drop(permit);
            log::debug!(
                "{url} ignored a {}-range request; asking singly",
                ranges.len()
            );
            let mut parts = Vec::with_capacity(ranges.len());
            for range in ranges {
                parts.extend(
                    Box::pin(self.request_ranges(url, slice::from_ref(range), attempt)).await?,
                );
            }
            return Ok(parts);
        }

        let mut parts = Vec::with_capacity(ranges.len());
        let read = Self::read_parts(response, &mut parts).await;
        drop(permit);

        let bytes = parts.iter().map(|(_, b)| b.len()).sum::<usize>();
        self.metrics
            .ranges
            .with_label_values(&[host.as_str()])
            .inc_by(parts.len() as u64);
        self.metrics
            .bytes
            .with_label_values(&[host.as_str()])
            .inc_by(bytes as u64);
        self.metrics
            .duration
            .with_label_values(&[host.as_str()])
            .observe(started.elapsed().as_secs_f64());
        log::debug!(
            "Downloaded {:.2} MiB in {:.2}ms",
            bytes as f64 / (1 << 20) as f64,
            started.elapsed().as_secs_f32() * 1000.0
        );

        // Akamai ends a multi-range response by closing the connection, so a cut reads as an
        // early end of body. Parts read before the cut are whole.
        if let Err(err) = read {
            let missing = ranges
                .iter()
                .filter(|r| {
                    !parts
                        .iter()
                        .any(|(c, _)| c.first_byte == r.offset && c.last_byte == r.end())
                })
                .cloned()
                .collect::<Vec<_>>();
            if missing.is_empty() {
                return Ok(parts);
            }
            if attempt + 1 >= BODY_ATTEMPTS {
                return Err(err.context(format!("{url} cut off {BODY_ATTEMPTS} times")));
            }
            log::warn!(
                "{url} cut off after {} of {} ranges ({err:#}); asking for the rest",
                ranges.len() - missing.len(),
                ranges.len()
            );
            self.metrics
                .body_retries
                .with_label_values(&[host.as_str()])
                .inc();
            tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
            parts.extend(Box::pin(self.request_ranges(url, &missing, attempt + 1)).await?);
        }
        Ok(parts)
    }

    async fn read_parts(
        response: Response,
        parts: &mut Vec<(ContentRangeBytes, Bytes)>,
    ) -> Result<()> {
        let boundary = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(Self::byteranges_boundary);

        let Some(boundary) = boundary else {
            let content_range = Self::get_content_range_bytes(response.headers())?;
            parts.push((content_range, response.bytes().await?));
            return Ok(());
        };

        let reader = StreamReader::new(response.bytes_stream().map_err(std::io::Error::other));
        let mut multipart = Multipart::with_reader(reader, boundary);
        while let Some(field) = multipart.next_field().await? {
            let content_range = Self::get_content_range_bytes(field.headers())?;
            parts.push((content_range, field.bytes().await?));
        }
        Ok(())
    }

    fn byteranges_boundary(content_type: &str) -> Option<String> {
        let (media_type, parameters) = content_type.split_once(';')?;
        if !media_type
            .trim()
            .eq_ignore_ascii_case("multipart/byteranges")
        {
            return None;
        }
        parameters.split(';').find_map(|parameter| {
            let (key, value) = parameter.split_once('=')?;
            key.trim()
                .eq_ignore_ascii_case("boundary")
                .then(|| value.trim().trim_matches('"').to_owned())
        })
    }

    fn pair_with_ranges(
        ranges: &[MergedRange],
        parts: Vec<(ContentRangeBytes, Bytes)>,
    ) -> Result<Vec<(MergedRange, Bytes)>> {
        parts
            .into_iter()
            .map(|(content_range, bytes)| {
                ranges
                    .iter()
                    .find(|r| {
                        r.offset == content_range.first_byte && r.end() == content_range.last_byte
                    })
                    .cloned()
                    .map(|range| (range, bytes))
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "No matching range found for {}-{} in batch",
                            content_range.first_byte,
                            content_range.last_byte
                        )
                    })
            })
            .collect()
    }

    fn get_content_range_bytes(headers: &HeaderMap) -> Result<ContentRangeBytes> {
        let content_range = headers
            .get(header::CONTENT_RANGE)
            .ok_or_else(|| anyhow::anyhow!("Missing Content-Range header in response"))
            .and_then(|v| {
                ContentRange::parse_bytes(v.as_bytes()).ok_or_else(|| {
                    anyhow::anyhow!("Missing/Invalid Content-Range header in multipart field")
                })
            })?;

        let content_range = match content_range {
            ContentRange::Bytes(range) => range,
            range => {
                return Err(anyhow::anyhow!(
                    "Expected byte range in multipart field, got {range:?}",
                ));
            }
        };
        Ok(content_range)
    }

    /// Decompress patch data using raw DEFLATE
    fn decompress_patch_data(compressed_data: &[u8]) -> Result<Vec<u8>> {
        let mut decoder = DeflateDecoder::new_with_buf(compressed_data, vec![0; 1 << 14]);
        let mut decompressed = Vec::new();

        decoder
            .read_to_end(&mut decompressed)
            .context("Failed to decompress patch data")?;

        Ok(decompressed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch_ref(offset: u64, size: u32) -> PatchRef {
        PatchRef {
            offset,
            size,
            is_compressed: false,
        }
    }

    #[test]
    fn merges_adjacent_and_nearby_references() {
        let mut range = MergedRange::new(patch_ref(1000, 100));
        assert!(range.try_add(&patch_ref(1100, 100)), "contiguous");
        assert!(
            range.try_add(&patch_ref(1200 + MIN_RANGE_DISTANCE, 50)),
            "within the merge distance"
        );
        assert_eq!(range.offset, 1000);
        assert_eq!(range.size, 250 + MIN_RANGE_DISTANCE);
        assert_eq!(range.parts.len(), 3);
    }

    #[test]
    fn refuses_a_reference_past_the_merge_distance() {
        let mut range = MergedRange::new(patch_ref(0, 1024));
        assert!(!range.try_add(&patch_ref(1024 + MIN_RANGE_DISTANCE + 1, 16)));
        assert_eq!(
            range.size, 1024,
            "a refused reference must not grow the range"
        );
        assert_eq!(range.parts.len(), 1);
    }

    #[test]
    fn reads_the_boundary_out_of_a_byteranges_content_type() {
        assert_eq!(
            Downloader::byteranges_boundary("multipart/byteranges; boundary=04257D9608554D01"),
            Some("04257D9608554D01".to_owned())
        );
        assert_eq!(
            Downloader::byteranges_boundary("multipart/byteranges;boundary=\"quoted\""),
            Some("quoted".to_owned())
        );
        // A single-range reply must not be mistaken for a multipart one.
        assert_eq!(Downloader::byteranges_boundary("text/plain"), None);
        assert_eq!(
            Downloader::byteranges_boundary("multipart/form-data; boundary=x"),
            None
        );
    }

    const PATCH_LEN: usize = 4096;

    fn patch_bytes() -> Vec<u8> {
        (0..=255u8).cycle().take(PATCH_LEN).collect()
    }

    fn multipart_head(start: usize, len: usize) -> Vec<u8> {
        format!(
            "--B\r\nContent-Range: bytes {start}-{}/{PATCH_LEN}\r\n\r\n",
            start + len - 1
        )
        .into_bytes()
    }

    /// Serves `responses` to successive connections, closing each after writing it, and returns
    /// the `Range` header of every request.
    async fn serve(responses: Vec<Vec<u8>>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/x.patch", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut asked = vec![];
            for response in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = vec![0; 4096];
                let n = socket.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..n]).to_lowercase();
                asked.extend(
                    request
                        .lines()
                        .find_map(|l| l.strip_prefix("range: "))
                        .map(|r| r.trim().to_owned()),
                );
                socket.write_all(&response).await.unwrap();
            }
            asked
        });
        (url, server)
    }

    fn multipart_response(body: Vec<u8>) -> Vec<u8> {
        let mut response = b"HTTP/1.1 206 Partial Content\r\nContent-Type: multipart/byteranges; boundary=B\r\nConnection: close\r\n\r\n".to_vec();
        response.extend(body);
        response
    }

    fn two_ranges() -> [MergedRange; 2] {
        [
            MergedRange::new(patch_ref(0, 100)),
            MergedRange::new(patch_ref(2000, 100)),
        ]
    }

    #[tokio::test]
    async fn asks_again_for_the_ranges_a_cut_off_body_left_out() {
        let data = patch_bytes();
        let mut cut = multipart_head(0, 100);
        cut.extend_from_slice(&data[0..100]);
        cut.extend_from_slice(b"\r\n");
        cut.extend(multipart_head(2000, 100));
        cut.extend_from_slice(&data[2000..2050]);
        let mut rest = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2000-2099/{PATCH_LEN}\r\nContent-Length: 100\r\nConnection: close\r\n\r\n"
        )
        .into_bytes();
        rest.extend_from_slice(&data[2000..2100]);

        let (url, server) = serve(vec![multipart_response(cut), rest]).await;
        let fetched = Downloader::new(1)
            .unwrap()
            .fetch_ranges(&url, &two_ranges())
            .await
            .unwrap();
        assert_eq!(
            server.await.unwrap(),
            ["bytes=0-99,2000-2099", "bytes=2000-2099"]
        );
        for (range, bytes) in fetched {
            let start = range.offset as usize;
            assert_eq!(bytes, data[start..start + 100]);
        }
    }

    #[tokio::test]
    async fn keeps_a_body_cut_off_after_its_last_part() {
        let data = patch_bytes();
        let mut body = vec![];
        for start in [0, 2000] {
            body.extend(multipart_head(start, 100));
            body.extend_from_slice(&data[start..start + 100]);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(b"--B");

        let (url, server) = serve(vec![multipart_response(body)]).await;
        let fetched = Downloader::new(1)
            .unwrap()
            .fetch_ranges(&url, &two_ranges())
            .await
            .unwrap();
        assert_eq!(server.await.unwrap(), ["bytes=0-99,2000-2099"]);
        assert_eq!(fetched.len(), 2);
    }

    #[test]
    fn asks_a_host_for_a_full_batch_again_once_its_refusal_is_old() {
        let downloader = Downloader::new(1).unwrap();
        let url = "http://patch-dl.example/x.patch";
        downloader.serves_fewer("patch-dl.example".to_owned(), 1);
        assert_eq!(downloader.at_once(url), 1);
        downloader
            .at_once
            .lock()
            .unwrap()
            .get_mut("patch-dl.example")
            .unwrap()
            .1 -= AT_ONCE_RECHECK;
        assert_eq!(downloader.at_once(url), MAX_RANGES_PER_REQUEST);
    }

    #[test]
    fn holds_a_patch_refusal_to_that_patch() {
        let downloader = Downloader::new(1).unwrap();
        let url = "http://patch-dl.example/x.patch";
        downloader.serves_fewer(url.to_owned(), 1);
        assert_eq!(downloader.at_once(url), 1);
        assert_eq!(
            downloader.at_once("http://patch-dl.example/y.patch"),
            MAX_RANGES_PER_REQUEST
        );
    }

    #[test]
    fn batches_many_ranges_within_the_documented_limits() {
        let mut batch = RangeBatch(vec![]);
        let mut added = 0;
        for i in 0..10_000u64 {
            if !batch.try_add(
                MergedRange::new(patch_ref(i * 1_000_000, 16)),
                MAX_RANGES_PER_REQUEST,
            ) {
                break;
            }
            added += 1;
        }
        assert!(added > 1, "multi-range requests are the point of batching");
        assert!(added <= MAX_RANGES_PER_REQUEST);
        assert!(batch.to_range_header().len() <= MAX_RANGE_HEADER_SIZE);
        assert!(batch.to_range_header().starts_with("bytes="));
    }
}
