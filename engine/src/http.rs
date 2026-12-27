//! Regular file downloads: probe the server, split the file into byte ranges, fetch the
//! ranges over parallel connections, and pick up exactly where a previous run stopped.

use crate::checksum::{self, Algo};
use crate::engine::{Cancel, Inner, Job, JobError, Lk};
use crate::hls;
use crate::model::{Kind, Phase, Record, Segment};
use crate::names;
use crate::net::{self, Meta};
use crate::sites::{self, Site};
use reqwest::{Client, Response, StatusCode};
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Don't open an extra connection for less than this.
pub(crate) const MIN_SEGMENT: u64 = 1 << 20;
/// A range is only split in two if each half keeps at least this much.
const MIN_SPLIT: u64 = 512 * 1024;
/// With a speed limit, data is accounted in pieces this small to keep the flow smooth.
const PIECE: usize = 16 * 1024;

pub(crate) fn part_path(rec: &Record) -> Option<PathBuf> {
    if !rec.named {
        return None;
    }
    rec.filename.as_ref().map(|f| rec.dir.join(format!("{f}{}", names::PART_SUFFIX)))
}

pub(crate) fn work_path(rec: &Record) -> Option<PathBuf> {
    if !rec.named {
        return None;
    }
    rec.filename.as_ref().map(|f| rec.dir.join(format!("{f}{}", names::WORK_SUFFIX)))
}

pub(crate) async fn run(inner: &Arc<Inner>, job: &Arc<Job>, cancel: &Cancel) -> Result<(), JobError> {
    let rec = job.st.lk().rec.clone();
    if rec.kind == Kind::Stream || names::is_playlist_url(&rec.url) {
        return hls::run(inner, job, cancel).await;
    }

    // Resume: the partial file is still there and has the size we expect.
    if rec.resumable == Some(true) && !rec.segments.is_empty() {
        if let (Some(total), Some(part)) = (rec.total, part_path(&rec)) {
            let intact = fs::metadata(&part).map(|m| m.is_file() && m.len() == total).unwrap_or(false);
            if intact {
                if let Ok(file) = OpenOptions::new().write(true).open(&part) {
                    if rec.fetch_url.is_some() {
                        ensure_link(inner, job, &rec, total, cancel).await?;
                    }
                    {
                        let mut st = job.st.lk();
                        st.claimed = vec![false; st.rec.segments.len()];
                        st.rec.downloaded = st.rec.segments.iter().map(|s| s.pos - s.start).sum();
                        st.file = Some(file);
                        st.phase = Phase::Downloading;
                    }
                    run_segments(inner, job, cancel, total).await?;
                    return finalize(inner, job, cancel).await;
                }
            }
        }
    }

    fresh(inner, job, cancel).await
}

/// Start from byte zero.
async fn fresh(inner: &Arc<Inner>, job: &Arc<Job>, cancel: &Cancel) -> Result<(), JobError> {
    let rec = {
        let mut st = job.st.lk();
        st.rec.segments.clear();
        st.rec.downloaded = 0;
        st.rec.total = None;
        // Always start from the address the user gave; a site link is asked for anew.
        st.rec.fetch_url = None;
        st.phase = Phase::Connecting;
        st.rec.clone()
    };
    let (mut target, headers) = inner.request_target(&rec);
    let (mut resp, mut meta) = probe(inner, &target, &headers, cancel).await?;

    // A hosting site's page rather than the file: ask the site for the file itself.
    if is_page(&meta) {
        if let Some(site) = inner.site_for(&rec.url).cloned() {
            let (link, file_resp, file_meta) = site_file(inner, job, &site, &rec, resp, cancel).await?;
            job.st.lk().rec.fetch_url = Some(link.clone());
            (target, resp, meta) = (link, file_resp, file_meta);
        }
    }

    if meta.content_type.as_deref().map(names::is_playlist_content_type).unwrap_or(false) {
        drop(resp);
        job.st.lk().rec.kind = Kind::Stream;
        return hls::run(inner, job, cancel).await;
    }

    // Decide the file name: what the user asked for, else what the server says, else the URL.
    let desired = if rec.named && rec.filename.is_some() {
        rec.filename.clone().unwrap()
    } else {
        let mut name = rec
            .requested_name
            .clone()
            .or_else(|| meta.filename.clone())
            .or_else(|| url::Url::parse(&target).ok().and_then(|u| names::filename_from_url(&u)))
            .unwrap_or_else(|| "download".to_string());
        name = names::sanitize_filename(&name);
        if names::extension(&name).is_none() {
            if let Some(ext) = meta.content_type.as_deref().and_then(names::ext_for_content_type) {
                name = format!("{name}.{ext}");
            }
        }
        name
    };
    let (name, file) = names::allocate_file(&rec.dir, &desired, rec.named)
        .map_err(|e| JobError::Failed(format!("Can't create a file in {}: {e}", rec.dir.display())))?;

    let segmented = meta.resumable && meta.total.map(|t| t > 0).unwrap_or(false);
    if segmented {
        let total = meta.total.unwrap();
        file.set_len(total)
            .map_err(|e| JobError::Failed(format!("Can't reserve {total} bytes on disk: {e}")))?;
        let settings = inner.settings();
        let conns = rec.connections.unwrap_or(settings.connections).clamp(1, 32) as u64;
        let n = conns.min((total / MIN_SEGMENT).max(1));
        let size = total / n;
        let segments: Vec<Segment> = (0..n)
            .map(|i| {
                let start = i * size;
                let end = if i == n - 1 { total } else { (i + 1) * size };
                Segment { start, end, pos: start }
            })
            .collect();
        {
            let mut st = job.st.lk();
            st.claimed = vec![false; segments.len()];
            st.rec.filename = Some(name);
            st.rec.named = true;
            st.rec.total = Some(total);
            st.rec.resumable = Some(true);
            st.rec.etag = meta.etag.clone();
            st.rec.last_modified = meta.last_modified.clone();
            st.rec.segments = segments;
            st.file = Some(file);
            st.phase = Phase::Downloading;
            // Nothing has been written yet, so this plan is trivially safe to persist.
            st.synced = Some(st.rec.clone());
        }
        inner.save();
        inner.emit_snapshot();
        drop(resp);
        run_segments(inner, job, cancel, total).await?;
    } else {
        {
            let mut st = job.st.lk();
            st.rec.filename = Some(name);
            st.rec.named = true;
            st.rec.total = meta.total;
            st.rec.resumable = Some(false);
            st.rec.etag = None;
            st.rec.last_modified = None;
            st.file = Some(file);
            st.phase = Phase::Downloading;
            st.synced = Some(st.rec.clone());
        }
        inner.save();
        inner.emit_snapshot();
        run_single(inner, job, cancel, resp, meta.total).await?;
    }
    finalize(inner, job, cancel).await
}

fn is_page(meta: &Meta) -> bool {
    meta.content_type.as_deref().map(|c| c.trim().to_ascii_lowercase().starts_with("text/html")).unwrap_or(false)
}

/// Turn a hosting site's file page into a response from the file itself. Returns the file's
/// address together with the first response from it.
async fn site_file(
    inner: &Arc<Inner>,
    job: &Arc<Job>,
    site: &Site,
    rec: &Record,
    page: Response,
    cancel: &Cancel,
) -> Result<(String, Response, Meta), JobError> {
    let page_url = page.url().to_string();
    // The probe asked for one byte; a server that honoured that sent one byte of page.
    let page = if page.status() == StatusCode::PARTIAL_CONTENT {
        let send = net::get(&inner.client(), &page_url, &inner.request_headers(rec, &page_url), None, None).send();
        tokio::select! {
            r = send => r.map_err(|e| JobError::Failed(net::describe(&e)))?,
            _ = cancel.cancelled() => return Err(JobError::Cancelled),
        }
    } else {
        page
    };
    let body = net::read_capped(page, 4 << 20).await.map_err(JobError::Failed)?;
    let html = String::from_utf8_lossy(&body);
    let links = sites::request_link(inner, job, site, &page_url, &html, inner.signed_in(site), cancel).await?;
    let mut problem = None;
    for link in links {
        let headers = inner.request_headers(rec, &link);
        match probe(inner, &link, &headers, cancel).await {
            Ok((resp, meta)) if !is_page(&meta) => return Ok((link, resp, meta)),
            Ok(_) => problem = Some(format!("{} answered with another page instead of the file.", site.name)),
            Err(JobError::Cancelled) => return Err(JobError::Cancelled),
            Err(JobError::Failed(msg)) => problem = Some(msg),
        }
    }
    let kept = sites::keep_for_diagnosis(inner, site, &html);
    let problem = problem.unwrap_or_else(|| format!("{} did not hand out the file.", site.name));
    Err(JobError::Failed(format!("{problem}{kept}")))
}

/// Before resuming a download that came through a hosting site: check that its file address
/// still works, and ask the site for a new one if it has expired.
async fn ensure_link(inner: &Arc<Inner>, job: &Arc<Job>, rec: &Record, total: u64, cancel: &Cancel) -> Result<(), JobError> {
    job.st.lk().phase = Phase::Connecting;
    let (target, headers) = inner.request_target(rec);
    match probe(inner, &target, &headers, cancel).await {
        Ok((_, meta)) if !is_page(&meta) && meta.resumable && meta.total == Some(total) => return Ok(()),
        Err(JobError::Cancelled) => return Err(JobError::Cancelled),
        _ => {}
    }
    let Some(site) = inner.site_for(&rec.url).cloned() else {
        return Ok(());
    };
    let mut from_page = rec.clone();
    from_page.fetch_url = None;
    let (page_url, page_headers) = inner.request_target(&from_page);
    let (page, meta) = probe(inner, &page_url, &page_headers, cancel).await?;
    let (link, meta) = if is_page(&meta) {
        let (link, _resp, meta) = site_file(inner, job, &site, &from_page, page, cancel).await?;
        (Some(link), meta)
    } else {
        (None, meta)
    };
    // Same size means the same file: a site's files do not change under one address.
    if meta.total != Some(total) || !meta.resumable {
        return Err(JobError::Failed(CHANGED.to_string()));
    }
    let mut st = job.st.lk();
    st.rec.fetch_url = link;
    // The new address may be served by another machine with its own validators.
    st.rec.etag = meta.etag;
    st.rec.last_modified = meta.last_modified;
    Ok(())
}

/// Ask for the first byte only: the answer reveals size, name and whether ranges work.
async fn probe(
    inner: &Arc<Inner>,
    url: &str,
    headers: &[(String, String)],
    cancel: &Cancel,
) -> Result<(Response, Meta), JobError> {
    let client = inner.client();
    let retries = inner.settings().retries;
    let mut attempt = 0u32;
    let mut ranged = true;
    loop {
        let range = if ranged { Some((0, Some(0))) } else { None };
        let send = net::get(&client, url, headers, range, None).send();
        let res = tokio::select! {
            r = send => r,
            _ = cancel.cancelled() => return Err(JobError::Cancelled),
        };
        let problem = match res {
            Ok(resp) => {
                let status = resp.status();
                if status == StatusCode::PARTIAL_CONTENT {
                    let meta = net::inspect(&resp);
                    if meta.total.is_some() {
                        return Ok((resp, meta));
                    }
                    // A partial answer without a total size is useless: take the plain file.
                    ranged = false;
                    continue;
                } else if status == StatusCode::OK {
                    // The whole file is coming: either the server ignores ranges or we
                    // asked for everything. This response is the download.
                    let mut meta = net::inspect(&resp);
                    meta.resumable = false;
                    return Ok((resp, meta));
                } else if status == StatusCode::RANGE_NOT_SATISFIABLE && ranged {
                    // Typically an empty file.
                    ranged = false;
                    continue;
                } else if net::transient_status(status) {
                    net::status_message(status)
                } else {
                    return Err(JobError::Failed(net::status_message(status)));
                }
            }
            Err(e) => {
                if net::permanent(&e) {
                    return Err(JobError::Failed(net::describe(&e)));
                }
                net::describe(&e)
            }
        };
        attempt += 1;
        if attempt > retries {
            return Err(JobError::Failed(problem));
        }
        if cancel.sleep(net::backoff(inner.cfg.retry_base_ms, attempt)).await {
            return Err(JobError::Cancelled);
        }
    }
}

enum SegErr {
    /// Stopped on purpose (pause, removal, or a sibling connection hit a fatal error).
    Halt,
    /// The whole download cannot continue.
    Fatal(String),
    /// This attempt failed; `weight` is how hard it counts against the retry budget.
    Transient(String, u32),
}

/// Everything one run of a download shares between its connections.
struct Ctx {
    inner: Arc<Inner>,
    job: Arc<Job>,
    cancel: Cancel,
    stop: Cancel,
    client: Client,
    url: String,
    headers: Vec<(String, String)>,
    if_range: Option<String>,
    total: Option<u64>,
    retries: u32,
    base_ms: u64,
    fatal: Mutex<Option<String>>,
    last_err: Mutex<Option<String>>,
}

impl Ctx {
    fn new(inner: &Arc<Inner>, job: &Arc<Job>, cancel: &Cancel, total: Option<u64>) -> Arc<Ctx> {
        let rec = job.st.lk().rec.clone();
        let (url, headers) = inner.request_target(&rec);
        Arc::new(Ctx {
            inner: inner.clone(),
            job: job.clone(),
            cancel: cancel.clone(),
            stop: Cancel::new(),
            client: inner.client(),
            if_range: net::if_range_value(&rec.etag, &rec.last_modified),
            url,
            headers,
            total,
            retries: inner.settings().retries,
            base_ms: inner.cfg.retry_base_ms,
            fatal: Mutex::new(None),
            last_err: Mutex::new(None),
        })
    }

    fn halted_now(&self) -> bool {
        self.cancel.is_cancelled() || self.stop.is_cancelled()
    }

    async fn halted(&self) {
        tokio::select! {
            _ = self.cancel.cancelled() => {}
            _ = self.stop.cancelled() => {}
        }
    }

    /// Sleep unless halted first; true means halted.
    async fn pause(&self, d: Duration) -> bool {
        tokio::select! {
            _ = tokio::time::sleep(d) => false,
            _ = self.halted() => true,
        }
    }

    /// Take a range to work on: an idle one, or the second half of the biggest busy one.
    fn claim(&self) -> Option<usize> {
        let mut st = self.job.st.lk();
        let n = st.rec.segments.len();
        if st.claimed.len() != n {
            st.claimed.resize(n, false);
        }
        let mut pick = (0..n).find(|&i| !st.claimed[i] && st.rec.segments[i].pos < st.rec.segments[i].end);
        if pick.is_none() {
            let busiest = (0..n)
                .filter(|&i| st.claimed[i])
                .max_by_key(|&i| st.rec.segments[i].end - st.rec.segments[i].pos);
            if let Some(i) = busiest {
                let seg = &mut st.rec.segments[i];
                let left = seg.end - seg.pos;
                if left >= 2 * MIN_SPLIT {
                    // The connection on `i` notices its shortened range on its next write.
                    let mid = seg.pos + left / 2;
                    let tail = Segment { start: mid, end: seg.end, pos: mid };
                    seg.end = mid;
                    st.rec.segments.push(tail);
                    st.claimed.push(false);
                    pick = Some(n);
                }
            }
        }
        if let Some(i) = pick {
            st.claimed[i] = true;
            st.conns += 1;
        }
        pick
    }

    fn release(&self, idx: usize) {
        let mut st = self.job.st.lk();
        if let Some(c) = st.claimed.get_mut(idx) {
            *c = false;
        }
        st.conns = st.conns.saturating_sub(1);
    }

    async fn worker(self: Arc<Self>) {
        let mut failures = 0u32;
        loop {
            if self.halted_now() {
                break;
            }
            let Some(idx) = self.claim() else { break };
            let (res, progressed) = self.fetch(idx).await;
            self.release(idx);
            if progressed {
                failures = 0;
            }
            match res {
                Ok(()) => {}
                Err(SegErr::Halt) => break,
                Err(SegErr::Fatal(msg)) => {
                    *self.fatal.lk() = Some(msg);
                    self.stop.cancel();
                    break;
                }
                Err(SegErr::Transient(msg, weight)) => {
                    failures += weight;
                    *self.last_err.lk() = Some(msg);
                    // Other connections keep going; this one simply bows out.
                    if failures > self.retries || self.pause(net::backoff(self.base_ms, failures)).await {
                        break;
                    }
                }
            }
        }
    }

    /// Fetch one byte range. The bool says whether any data arrived.
    async fn fetch(&self, idx: usize) -> (Result<(), SegErr>, bool) {
        let (pos, end) = {
            let st = self.job.st.lk();
            let s = &st.rec.segments[idx];
            (s.pos, s.end)
        };
        if pos >= end {
            return (Ok(()), false);
        }
        let send = net::get(&self.client, &self.url, &self.headers, Some((pos, Some(end - 1))), self.if_range.as_deref()).send();
        let resp = tokio::select! {
            r = send => r,
            _ = self.halted() => return (Err(SegErr::Halt), false),
        };
        let resp = match resp {
            Ok(r) => r,
            Err(e) => return (Err(SegErr::Transient(net::describe(&e), 1)), false),
        };
        let status = resp.status();
        if status == StatusCode::OK {
            return (Err(SegErr::Fatal(CHANGED.to_string())), false);
        }
        if status == StatusCode::RANGE_NOT_SATISFIABLE {
            return (Err(SegErr::Fatal(CHANGED.to_string())), false);
        }
        if status != StatusCode::PARTIAL_CONTENT {
            // 5xx/429 are ordinary hiccups; other statuses use the retry budget up faster.
            let weight = if net::transient_status(status) { 1 } else { 3 };
            return (Err(SegErr::Transient(net::status_message(status), weight)), false);
        }
        let range = resp
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .and_then(net::parse_content_range);
        match range {
            Some((from, _, total)) if from == pos && (total.is_none() || total == self.total) => {}
            _ => return (Err(SegErr::Fatal(CHANGED.to_string())), false),
        }
        self.receive(resp, Some(idx)).await
    }

    /// Write a response body to the file: into range `idx`, or front to back when `None`.
    async fn receive(&self, mut resp: Response, idx: Option<usize>) -> (Result<(), SegErr>, bool) {
        let mut progressed = false;
        loop {
            let chunk = tokio::select! {
                c = resp.chunk() => c,
                _ = self.halted() => return (Err(SegErr::Halt), progressed),
            };
            let chunk = match chunk {
                Ok(Some(c)) => c,
                Ok(None) => {
                    // End of body: fine only if the range (or the known size) is complete.
                    let st = self.job.st.lk();
                    let complete = match idx {
                        Some(i) => st.rec.segments[i].pos >= st.rec.segments[i].end,
                        None => self.total.map(|t| st.rec.downloaded >= t).unwrap_or(true),
                    };
                    return if complete {
                        (Ok(()), progressed)
                    } else {
                        (Err(SegErr::Transient("The connection closed before the data was complete".into(), 1)), progressed)
                    };
                }
                Err(e) => return (Err(SegErr::Transient(net::describe(&e), 1)), progressed),
            };
            let piece_len = if self.inner.limiter.limited() { PIECE } else { usize::MAX };
            for piece in chunk.chunks(piece_len.min(chunk.len().max(1))) {
                tokio::select! {
                    _ = self.inner.limiter.acquire(piece.len() as u64) => {}
                    _ = self.halted() => return (Err(SegErr::Halt), progressed),
                }
                // The lock is held across the write on purpose: a range can be shortened by
                // another connection, and position and data must never disagree.
                let (written, done) = {
                    let mut guard = self.job.st.lk();
                    let st = &mut *guard;
                    let Some(file) = st.file.as_mut() else {
                        return (Err(SegErr::Halt), progressed);
                    };
                    let (at, n) = match idx {
                        Some(i) => {
                            let s = &st.rec.segments[i];
                            (s.pos, (piece.len() as u64).min(s.end.saturating_sub(s.pos)) as usize)
                        }
                        None => (st.rec.downloaded, piece.len()),
                    };
                    if n > 0 {
                        let io = file.seek(SeekFrom::Start(at)).and_then(|_| file.write_all(&piece[..n]));
                        if let Err(e) = io {
                            return (Err(SegErr::Fatal(format!("Can't write to disk: {e}"))), progressed);
                        }
                        st.rec.downloaded += n as u64;
                    }
                    let done = match idx {
                        Some(i) => {
                            let s = &mut st.rec.segments[i];
                            s.pos += n as u64;
                            s.pos >= s.end
                        }
                        None => false,
                    };
                    (n, done)
                };
                if written > 0 {
                    progressed = true;
                    self.job.window.fetch_add(written as u64, std::sync::atomic::Ordering::Relaxed);
                }
                if done {
                    // Dropping the response closes the connection; anything further is not ours.
                    return (Ok(()), progressed);
                }
            }
        }
    }
}

const CHANGED: &str =
    "The file changed on the server (or it stopped allowing resume). Use Restart to download it again.";

async fn run_segments(inner: &Arc<Inner>, job: &Arc<Job>, cancel: &Cancel, total: u64) -> Result<(), JobError> {
    let ctx = Ctx::new(inner, job, cancel, Some(total));
    let conns = {
        let st = job.st.lk();
        st.rec.connections.unwrap_or(inner.settings().connections).clamp(1, 32)
    };
    let workers: Vec<_> = (0..conns).map(|_| tokio::spawn(ctx.clone().worker())).collect();
    for w in workers {
        let _ = w.await;
    }
    let complete = job.st.lk().rec.segments.iter().all(|s| s.pos >= s.end);
    if complete {
        return Ok(());
    }
    if cancel.is_cancelled() {
        return Err(JobError::Cancelled);
    }
    if let Some(msg) = ctx.fatal.lk().take() {
        return Err(JobError::Failed(msg));
    }
    let last = ctx.last_err.lk().take();
    Err(JobError::Failed(last.unwrap_or_else(|| "Every connection failed".to_string())))
}

/// One connection, front to back, for servers that can't serve byte ranges. A broken
/// transfer has to start over, because there is no way to ask for "the rest".
async fn run_single(
    inner: &Arc<Inner>,
    job: &Arc<Job>,
    cancel: &Cancel,
    first: Response,
    total: Option<u64>,
) -> Result<(), JobError> {
    let ctx = Ctx::new(inner, job, cancel, total);
    let mut next = Some(first);
    let mut failures = 0u32;
    loop {
        let resp = match next.take() {
            Some(r) => Ok(r),
            None => {
                // Start over with an empty file.
                {
                    let mut st = job.st.lk();
                    st.rec.downloaded = 0;
                    if let Some(f) = st.file.as_mut() {
                        let _ = f.set_len(0);
                    }
                }
                let send = net::get(&ctx.client, &ctx.url, &ctx.headers, None, None).send();
                tokio::select! {
                    r = send => match r {
                        Ok(r) if r.status() == StatusCode::OK => Ok(r),
                        Ok(r) if net::transient_status(r.status()) => Err(net::status_message(r.status())),
                        Ok(r) => return Err(JobError::Failed(net::status_message(r.status()))),
                        Err(e) => Err(net::describe(&e)),
                    },
                    _ = cancel.cancelled() => return Err(JobError::Cancelled),
                }
            }
        };
        let problem = match resp {
            Ok(r) => match ctx.receive(r, None).await {
                (Ok(()), _) => return Ok(()),
                (Err(SegErr::Halt), _) => return Err(JobError::Cancelled),
                (Err(SegErr::Fatal(m)), _) => return Err(JobError::Failed(m)),
                (Err(SegErr::Transient(m, _)), _) => m,
            },
            Err(m) => m,
        };
        failures += 1;
        if failures > ctx.retries {
            return Err(JobError::Failed(problem));
        }
        if cancel.sleep(net::backoff(ctx.base_ms, failures)).await {
            return Err(JobError::Cancelled);
        }
    }
}

/// Flush to disk, verify the checksum if one was given, then give the file its real name.
async fn finalize(inner: &Arc<Inner>, job: &Arc<Job>, cancel: &Cancel) -> Result<(), JobError> {
    let (file, rec) = {
        let mut st = job.st.lk();
        (st.file.take(), st.rec.clone())
    };
    if let Some(f) = file {
        let synced = tokio::task::spawn_blocking(move || f.sync_all()).await;
        if let Ok(Err(e)) = synced {
            return Err(JobError::Failed(format!("Can't flush the file to disk: {e}")));
        }
    }
    let part = part_path(&rec).ok_or_else(|| JobError::Failed("The partial file is missing".into()))?;
    let name = rec.filename.clone().unwrap_or_default();

    if let Some(cs) = rec.checksum.as_ref().filter(|c| c.expected.is_some()) {
        let algo = Algo::parse(&cs.algo).ok_or_else(|| JobError::Failed("Unknown checksum type".into()))?;
        job.st.lk().phase = Phase::Verifying;
        inner.emit_snapshot();
        let (p, c) = (part.clone(), cancel.clone());
        let hashed = tokio::task::spawn_blocking(move || checksum::hash_file(&p, algo, &|| c.is_cancelled())).await;
        let actual = match hashed {
            Ok(Ok(Some(h))) => h,
            Ok(Ok(None)) => return Err(JobError::Cancelled),
            Ok(Err(e)) => return Err(JobError::Failed(format!("Can't read the file to verify it: {e}"))),
            Err(_) => return Err(JobError::Failed("Verification was interrupted".into())),
        };
        let expected = cs.expected.clone().unwrap_or_default();
        let ok = actual == expected;
        {
            let mut st = job.st.lk();
            if let Some(c) = st.rec.checksum.as_mut() {
                c.actual = Some(actual.clone());
                c.ok = Some(ok);
            }
        }
        if !ok {
            return Err(JobError::Failed(format!(
                "Checksum mismatch: the file is not what was expected ({} is {actual}). It was kept as a .part file; use Restart to download it again.",
                algo.name()
            )));
        }
    }

    // Never overwrite: if something took the name in the meantime, the next free one is used.
    let final_name = names::place(&part, &rec.dir, &name)
        .map_err(|e| JobError::Failed(format!("Can't move the finished file into place: {e}")))?;
    let dest = rec.dir.join(&final_name);
    let size = fs::metadata(&dest).map(|m| m.len()).ok();
    let mut st = job.st.lk();
    st.rec.filename = Some(final_name);
    st.rec.outputs = vec![dest];
    if let Some(size) = size {
        st.rec.total = Some(size);
        st.rec.downloaded = size;
    }
    Ok(())
}
