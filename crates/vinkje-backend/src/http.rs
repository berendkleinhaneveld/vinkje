//! HTTP helpers shared by the real backends: one client configuration,
//! status-to-error mapping, retries with backoff, and a bandwidth limiter.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use reqwest::StatusCode;
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::{BackendError, ErrorKind, Result};

pub const USER_AGENT: &str = concat!("Vinkje/", env!("CARGO_PKG_VERSION"));

pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(120))
        .build()
        .expect("the HTTP client configuration is static and valid")
}

impl From<reqwest::Error> for BackendError {
    fn from(e: reqwest::Error) -> Self {
        // Anything that went wrong on the wire is worth another try. A
        // response that could not be decoded is not.
        if e.is_decode() || e.is_builder() {
            BackendError::other(e.to_string())
        } else {
            BackendError::transient(e.to_string())
        }
    }
}

/// Maps an HTTP status to an error kind the engine can act on.
pub fn kind_for_status(status: StatusCode) -> ErrorKind {
    match status.as_u16() {
        401 => ErrorKind::Auth,
        404 | 410 => ErrorKind::NotFound,
        409 | 412 => ErrorKind::Conflict,
        423 => ErrorKind::Transient,
        429 => ErrorKind::RateLimited,
        507 => ErrorKind::QuotaExceeded,
        408 | 500..=599 => ErrorKind::Transient,
        _ => ErrorKind::Other,
    }
}

/// Turns a response that is not a success into an error, keeping the start
/// of the body for the log and honouring `Retry-After`.
pub async fn check(resp: reqwest::Response) -> Result<reqwest::Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let retry_after = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    let url = resp.url().path().to_string();
    let body = resp.text().await.unwrap_or_default();
    let snippet: String = body.chars().take(300).collect();
    Err(BackendError { kind: kind_for_status(status), message: format!("HTTP {status} for {url}: {snippet}"), retry_after })
}

/// Runs `op` until it succeeds, fails for good, or has been tried five times.
pub async fn retry<T, F, Fut>(what: &str, mut op: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut delay = Duration::from_millis(500);
    for attempt in 1.. {
        match op().await {
            Ok(v) => return Ok(v),
            Err(e) if e.is_retryable() && attempt < 5 => {
                let wait = e.retry_after.unwrap_or(delay).min(Duration::from_secs(120));
                tracing::debug!("{what}: attempt {attempt} failed ({e}), retrying in {wait:?}");
                tokio::time::sleep(wait).await;
                delay = (delay * 2).min(Duration::from_secs(30));
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!("the loop returns on the fifth attempt at the latest")
}

/// A token bucket shared by every transfer in one direction. A limit of zero
/// means unlimited.
#[derive(Clone)]
pub struct Throttle {
    bytes_per_sec: Arc<AtomicU64>,
    next_free: Arc<Mutex<Instant>>,
}

impl Default for Throttle {
    fn default() -> Self {
        Self::new(0)
    }
}

impl Throttle {
    pub fn new(bytes_per_sec: u64) -> Self {
        Throttle { bytes_per_sec: Arc::new(AtomicU64::new(bytes_per_sec)), next_free: Arc::new(Mutex::new(Instant::now())) }
    }

    pub fn set(&self, bytes_per_sec: u64) {
        self.bytes_per_sec.store(bytes_per_sec, Ordering::Relaxed);
    }

    pub fn limit(&self) -> u64 {
        self.bytes_per_sec.load(Ordering::Relaxed)
    }

    /// Waits until `n` more bytes fit under the limit.
    pub async fn take(&self, n: u64) {
        let rate = self.limit();
        if rate == 0 || n == 0 {
            return;
        }
        let cost = Duration::from_secs_f64(n as f64 / rate as f64);
        let until = {
            let mut next = self.next_free.lock().await;
            let start = (*next).max(Instant::now());
            *next = start + cost;
            start
        };
        tokio::time::sleep_until(until).await;
    }
}

/// Limits for both directions, handed to each backend.
#[derive(Clone, Default)]
pub struct Limits {
    pub up: Throttle,
    pub down: Throttle,
}

/// Streams a response body into a file, reporting progress and respecting
/// the download limit.
pub async fn save_body(resp: reqwest::Response, dest: &std::path::Path, limits: &Limits, progress: &crate::Progress) -> Result<u64> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::File::create(dest).await?;
    let mut stream = resp.bytes_stream();
    let mut total = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        limits.down.take(chunk.len() as u64).await;
        file.write_all(&chunk).await?;
        total += chunk.len() as u64;
        progress(chunk.len() as u64);
    }
    file.flush().await?;
    file.sync_all().await?;
    Ok(total)
}

/// A request body that reads `len` bytes of a file from `offset`, reporting
/// progress and respecting the upload limit.
pub async fn file_body(path: &std::path::Path, offset: u64, len: u64, limits: &Limits, progress: &crate::Progress) -> Result<reqwest::Body> {
    use futures_util::StreamExt;
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut file = tokio::fs::File::open(path).await?;
    if offset > 0 {
        file.seek(std::io::SeekFrom::Start(offset)).await?;
    }
    let limits = limits.clone();
    let progress = progress.clone();
    let stream = tokio_util::io::ReaderStream::with_capacity(file.take(len), 64 * 1024).then(move |chunk| {
        let limits = limits.clone();
        let progress = progress.clone();
        async move {
            if let Ok(c) = &chunk {
                limits.up.take(c.len() as u64).await;
                progress(c.len() as u64);
            }
            chunk
        }
    });
    Ok(reqwest::Body::wrap_stream(stream))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn throttle_spreads_bytes_over_time() {
        let t = Throttle::new(1000);
        let start = Instant::now();
        t.take(500).await;
        t.take(500).await;
        t.take(500).await;
        // The third request may start only after the first two are paid for.
        assert!(start.elapsed() >= Duration::from_millis(990), "{:?}", start.elapsed());
        let unlimited = Throttle::new(0);
        let start = Instant::now();
        unlimited.take(1 << 30).await;
        assert!(start.elapsed() < Duration::from_millis(1));
    }

    #[tokio::test(start_paused = true)]
    async fn retry_gives_up_on_permanent_errors() {
        let mut calls = 0;
        let r: Result<()> = retry("test", || {
            calls += 1;
            async { Err(BackendError::not_found("gone")) }
        })
        .await;
        assert_eq!(r.unwrap_err().kind, ErrorKind::NotFound);
        assert_eq!(calls, 1);

        let mut calls = 0;
        let r: Result<u32> = retry("test", || {
            calls += 1;
            let n = calls;
            async move { if n < 3 { Err(BackendError::transient("flaky")) } else { Ok(n) } }
        })
        .await;
        assert_eq!(r.unwrap(), 3);
    }
}

/// How a backend proves who it is.
#[derive(Clone)]
pub enum Auth {
    None,
    Basic { user: String, password: String },
    Bearer(Arc<crate::oauth::TokenSource>),
}

/// Sends a request with authentication, retries, and status checking. The
/// request is built by `build` each time, because a body that streams from
/// a file cannot be replayed. A bearer token the service rejects is renewed
/// once before giving up.
pub async fn send<F, Fut>(what: &str, auth: &Auth, build: F) -> Result<reqwest::Response>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<reqwest::RequestBuilder>>,
{
    let renewed = std::sync::atomic::AtomicBool::new(false);
    retry(what, || async {
        loop {
            let mut req = build().await?;
            match auth {
                Auth::None => {}
                Auth::Basic { user, password } => req = req.basic_auth(user, Some(password)),
                Auth::Bearer(tokens) => req = req.bearer_auth(tokens.access_token().await?),
            }
            match check(req.send().await?).await {
                Err(e) if e.kind == ErrorKind::Auth && !renewed.swap(true, Ordering::Relaxed) => {
                    if let Auth::Bearer(tokens) = auth {
                        tokens.invalidate().await?;
                        continue;
                    }
                    return Err(e);
                }
                other => return other,
            }
        }
    })
    .await
}

/// Seconds since the Unix epoch for an RFC 3339 time such as
/// `2027-01-01T09:35:47.123Z`.
pub fn parse_rfc3339(s: &str) -> Option<i64> {
    time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok().map(|t| t.unix_timestamp())
}

/// `2027-01-01T09:35:47Z`.
pub fn format_rfc3339(secs: i64) -> String {
    let t = time::OffsetDateTime::from_unix_timestamp(secs).unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", t.year(), u8::from(t.month()), t.day(), t.hour(), t.minute(), t.second())
}

/// Seconds since the Unix epoch for an HTTP date such as
/// `Fri, 01 Jan 2027 09:35:47 GMT`.
pub fn parse_http_date(s: &str) -> Option<i64> {
    time::OffsetDateTime::parse(s.trim(), &time::format_description::well_known::Rfc2822).ok().map(|t| t.unix_timestamp())
}

/// Percent-encodes one path segment for use in a URL.
pub fn encode_segment(segment: &str) -> String {
    use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
    const SET: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');
    utf8_percent_encode(segment, SET).to_string()
}

/// Percent-encodes a slash-separated path, keeping the slashes.
pub fn encode_path(path: &str) -> String {
    path.split('/').map(encode_segment).collect::<Vec<_>>().join("/")
}

#[cfg(test)]
mod time_tests {
    use super::*;

    #[test]
    fn times_round_trip() {
        assert_eq!(parse_rfc3339("2027-01-01T09:35:47.123Z"), Some(1798796147));
        assert_eq!(format_rfc3339(1798796147), "2027-01-01T09:35:47Z");
        assert_eq!(parse_http_date("Fri, 01 Jan 2027 09:35:47 GMT"), Some(1798796147));
        assert_eq!(parse_rfc3339("nonsense"), None);
        assert_eq!(encode_path("a b/ü&c/d#1.txt"), "a%20b/%C3%BC%26c/d%231.txt");
    }
}
