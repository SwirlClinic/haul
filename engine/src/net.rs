//! Shared HTTP plumbing: the client, request building, error wording and small fetches.

use crate::engine::Cancel;
use crate::limiter::Limiter;
use crate::model::Settings;
use crate::names;
use reqwest::header::{HeaderMap, ACCEPT, ACCEPT_ENCODING, IF_RANGE, RANGE};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use std::error::Error as _;
use std::time::Duration;

/// `follow` decides whether redirects are followed. Site sign-in and link requests need to
/// see the redirect itself, so they use a client that does not follow them.
pub(crate) fn build_client(settings: &Settings, follow: bool) -> Result<Client, String> {
    let policy = if follow { reqwest::redirect::Policy::limited(10) } else { reqwest::redirect::Policy::none() };
    Client::builder()
        .redirect(policy)
        .user_agent(settings.user_agent.clone())
        // One TCP connection per request: that is the whole point of segmented downloading.
        .http1_only()
        .connect_timeout(Duration::from_secs(20))
        // Give up on a connection that delivers nothing for this long (not a total time limit).
        .read_timeout(Duration::from_secs(40))
        .tcp_nodelay(true)
        .build()
        .map_err(|e| format!("can't set up the HTTP client: {e}"))
}

/// A GET that asks for the bytes exactly as stored (no compression), optionally a byte range.
pub(crate) fn get(
    client: &Client,
    url: &str,
    headers: &[(String, String)],
    range: Option<(u64, Option<u64>)>,
    if_range: Option<&str>,
) -> RequestBuilder {
    let mut rb = client.get(url).header(ACCEPT, "*/*").header(ACCEPT_ENCODING, "identity");
    for (k, v) in headers {
        rb = rb.header(k.as_str(), v.as_str());
    }
    if let Some((from, to)) = range {
        let value = match to {
            Some(to) => format!("bytes={from}-{to}"),
            None => format!("bytes={from}-"),
        };
        rb = rb.header(RANGE, value);
        if let Some(v) = if_range {
            rb = rb.header(IF_RANGE, v);
        }
    }
    rb
}

/// Take the cookies a response sets into `jar` (name and value only; the jar belongs to
/// one site, so scoping is done by whoever sends it).
pub(crate) fn absorb_cookies(headers: &HeaderMap, jar: &mut Vec<(String, String)>) {
    for value in headers.get_all("set-cookie") {
        let text = String::from_utf8_lossy(value.as_bytes()).into_owned();
        let Some((name, val)) = text.split(';').next().unwrap_or("").split_once('=') else { continue };
        let (name, val) = (name.trim().to_string(), val.trim().to_string());
        if name.is_empty() {
            continue;
        }
        jar.retain(|(n, _)| *n != name);
        let lower = text.to_ascii_lowercase();
        let removed = val.is_empty() || val == "deleted" || lower.contains("max-age=0") || lower.contains("max-age=-");
        if !removed {
            jar.push((name, val));
        }
    }
}

pub(crate) fn cookie_header(jar: &[(String, String)]) -> Option<String> {
    if jar.is_empty() {
        return None;
    }
    Some(jar.iter().map(|(n, v)| format!("{n}={v}")).collect::<Vec<_>>().join("; "))
}

/// Read a response body, stopping at `cap` bytes.
pub(crate) async fn read_capped(mut resp: Response, cap: usize) -> Result<Vec<u8>, String> {
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| describe(&e))? {
        let room = cap - body.len();
        body.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if body.len() >= cap {
            break;
        }
    }
    Ok(body)
}

/// Exponential backoff: base, 2×, 4×, ... capped at 30 s.
pub(crate) fn backoff(base_ms: u64, attempt: u32) -> Duration {
    let ms = base_ms.saturating_mul(1u64 << attempt.saturating_sub(1).min(10));
    Duration::from_millis(ms.min(30_000))
}

/// Statuses worth retrying: the server is busy or briefly broken.
pub(crate) fn transient_status(s: StatusCode) -> bool {
    s.is_server_error() || matches!(s.as_u16(), 408 | 425 | 429)
}

pub(crate) fn status_message(s: StatusCode) -> String {
    let hint = match s.as_u16() {
        401 => " (the server wants a login)",
        403 => " (access denied; the link may have expired or need a referrer)",
        404 => " (file not found)",
        410 => " (the file is gone)",
        429 => " (too many requests)",
        _ => "",
    };
    format!("The server answered {}{}", s, hint)
}

/// A readable description of a transport error, including its innermost cause.
pub(crate) fn describe(e: &reqwest::Error) -> String {
    let mut causes: Vec<String> = Vec::new();
    let mut src = e.source();
    while let Some(s) = src {
        causes.push(s.to_string());
        src = s.source();
    }
    let head = if e.is_timeout() {
        "The connection timed out"
    } else if e.is_connect() {
        "Couldn't connect to the server"
    } else if e.is_redirect() {
        "Too many redirects"
    } else if e.is_builder() {
        "The address or a header is not valid"
    } else if e.is_body() || e.is_decode() {
        "The connection broke while receiving data"
    } else {
        "The request failed"
    };
    match causes.last() {
        Some(c) if !c.is_empty() => format!("{head}: {c}"),
        _ => head.to_string(),
    }
}

/// Errors that will not go away by trying again.
pub(crate) fn permanent(e: &reqwest::Error) -> bool {
    if e.is_builder() || e.is_redirect() {
        return true;
    }
    let text = format!("{e:?}").to_ascii_lowercase();
    text.contains("certificate") || text.contains("invalid url") || text.contains("unsupported scheme")
}

/// What response headers say about the file behind a URL.
#[derive(Debug, Default, Clone)]
pub(crate) struct Meta {
    pub total: Option<u64>,
    pub resumable: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub filename: Option<String>,
    pub content_type: Option<String>,
}

fn header_text(h: &HeaderMap, name: &str) -> Option<String> {
    h.get(name).map(|v| String::from_utf8_lossy(v.as_bytes()).trim().to_string()).filter(|s| !s.is_empty())
}

/// `bytes 0-0/1234` → (0, 0, Some(1234)).
pub(crate) fn parse_content_range(v: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = v.trim().strip_prefix("bytes")?.trim();
    let (range, total) = rest.split_once('/')?;
    let (a, b) = range.trim().split_once('-')?;
    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse().ok()?),
    };
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?, total))
}

/// Read file facts from the response to a `Range: bytes=0-0` (or plain) GET.
pub(crate) fn inspect(resp: &Response) -> Meta {
    let h = resp.headers();
    let mut meta = Meta {
        etag: header_text(h, "etag"),
        last_modified: header_text(h, "last-modified"),
        content_type: header_text(h, "content-type"),
        filename: header_text(h, "content-disposition")
            .and_then(|v| names::filename_from_content_disposition(&v)),
        ..Meta::default()
    };
    if resp.status() == StatusCode::PARTIAL_CONTENT {
        if let Some((_, _, total)) = header_text(h, "content-range").and_then(|v| parse_content_range(&v)) {
            meta.total = total;
            meta.resumable = total.is_some();
        }
    } else {
        meta.total = header_text(h, "content-length").and_then(|v| v.parse().ok());
    }
    meta
}

/// The validator to send as `If-Range`, so a changed file is detected instead of spliced.
pub(crate) fn if_range_value(etag: &Option<String>, last_modified: &Option<String>) -> Option<String> {
    match etag {
        Some(e) if !e.starts_with("W/") => Some(e.clone()),
        _ => last_modified.clone(),
    }
}

pub(crate) enum FetchErr {
    Cancelled,
    /// Worth another try.
    Transient(String),
    Fatal(String),
}

pub(crate) struct Fetched {
    pub bytes: Vec<u8>,
    /// The address after redirects; relative links resolve against this.
    pub url: String,
}

/// Download a small resource (playlist, key, page, media segment) into memory.
pub(crate) async fn fetch_bytes(
    client: &Client,
    url: &str,
    headers: &[(String, String)],
    range: Option<(u64, Option<u64>)>,
    cap: usize,
    cancel: &Cancel,
    limiter: Option<&Limiter>,
    mut on_bytes: impl FnMut(u64),
) -> Result<Fetched, FetchErr> {
    let send = get(client, url, headers, range, None).send();
    let mut resp = tokio::select! {
        r = send => r.map_err(|e| if permanent(&e) { FetchErr::Fatal(describe(&e)) } else { FetchErr::Transient(describe(&e)) })?,
        _ = cancel.cancelled() => return Err(FetchErr::Cancelled),
    };
    let status = resp.status();
    if !status.is_success() {
        let msg = status_message(status);
        return Err(if transient_status(status) { FetchErr::Transient(msg) } else { FetchErr::Fatal(msg) });
    }
    let final_url = resp.url().to_string();
    let mut out: Vec<u8> = Vec::new();
    loop {
        let chunk = tokio::select! {
            c = resp.chunk() => c.map_err(|e| FetchErr::Transient(describe(&e)))?,
            _ = cancel.cancelled() => return Err(FetchErr::Cancelled),
        };
        let Some(chunk) = chunk else { break };
        if out.len() + chunk.len() > cap {
            return Err(FetchErr::Fatal(format!("The response is larger than expected (over {} MB)", cap >> 20)));
        }
        if let Some(l) = limiter {
            // Account in small pieces, like file downloads do, so every connection gets
            // an even share of a speed limit whatever size its chunks arrive in.
            for piece in chunk.chunks(16 * 1024) {
                tokio::select! {
                    _ = l.acquire(piece.len() as u64) => {}
                    _ = cancel.cancelled() => return Err(FetchErr::Cancelled),
                }
            }
        }
        on_bytes(chunk.len() as u64);
        out.extend_from_slice(&chunk);
    }
    // A ranged request answered with the whole resource: cut out the part that was asked for.
    if let (Some((from, to)), StatusCode::OK) = (range, status) {
        let from = (from as usize).min(out.len());
        let to = to.map(|t| (t as usize + 1).min(out.len())).unwrap_or(out.len());
        out = out[from..to.max(from)].to_vec();
    }
    Ok(Fetched { bytes: out, url: final_url })
}

/// [`fetch_bytes`] with retries and backoff for transient failures.
pub(crate) async fn fetch_retry(
    client: &Client,
    url: &str,
    headers: &[(String, String)],
    range: Option<(u64, Option<u64>)>,
    cap: usize,
    cancel: &Cancel,
    limiter: Option<&Limiter>,
    retries: u32,
    base_ms: u64,
    mut on_bytes: impl FnMut(i64),
) -> Result<Fetched, FetchErr> {
    let mut attempt = 0u32;
    loop {
        let mut got = 0i64;
        let res = fetch_bytes(client, url, headers, range, cap, cancel, limiter, |n| {
            got += n as i64;
            on_bytes(n as i64);
        })
        .await;
        // A piece that did not arrive whole is thrown away, so take back what the attempt
        // reported: totals only ever count data that was kept.
        if res.is_err() {
            on_bytes(-got);
        }
        match res {
            Err(FetchErr::Transient(msg)) => {
                attempt += 1;
                if attempt > retries {
                    return Err(FetchErr::Fatal(msg));
                }
                if cancel.sleep(backoff(base_ms, attempt)).await {
                    return Err(FetchErr::Cancelled);
                }
            }
            other => return other,
        }
    }
}
