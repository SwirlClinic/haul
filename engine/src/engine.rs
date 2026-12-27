//! The engine: the download list, the scheduler, persistence and the public API.

use crate::checksum::{self, Algo};
use crate::grab::{self, GrabResult, LinkInfo};
use crate::http;
use crate::limiter::Limiter;
use crate::model::*;
use crate::names;
use crate::net;
use crate::sites::{self, Site};
use crate::store::{self, Doc};
use serde::Deserialize;
use std::collections::HashSet;
use std::fs::{self, File};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::runtime::{Handle, Runtime};
use tokio::sync::watch;

pub(crate) fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Lock a mutex, shrugging off poisoning (a panicked task must not take the app down).
pub(crate) trait Lk<T> {
    fn lk(&self) -> MutexGuard<'_, T>;
}

impl<T> Lk<T> for Mutex<T> {
    fn lk(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A stop signal that can be both polled and awaited.
#[derive(Clone)]
pub(crate) struct Cancel(Arc<watch::Sender<bool>>);

impl Cancel {
    pub fn new() -> Cancel {
        Cancel(Arc::new(watch::channel(false).0))
    }

    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    pub async fn cancelled(&self) {
        let mut rx = self.0.subscribe();
        let _ = rx.wait_for(|v| *v).await;
    }

    /// Sleep; returns true if cancelled in the meantime.
    pub async fn sleep(&self, d: Duration) -> bool {
        tokio::select! {
            _ = tokio::time::sleep(d) => false,
            _ = self.cancelled() => true,
        }
    }
}

pub(crate) enum JobError {
    Cancelled,
    Failed(String),
}

pub(crate) struct Job {
    pub st: Mutex<JobState>,
    /// Bytes received since the last tick, for the speed display.
    pub window: AtomicU64,
}

pub(crate) struct JobState {
    pub rec: Record,
    /// A task is working on this download right now.
    pub running: bool,
    pub removed: bool,
    pub delete_outputs: bool,
    /// Discard all progress before the next start.
    pub wipe: bool,
    pub run_gen: u64,
    pub cancel: Option<Cancel>,
    pub file: Option<File>,
    /// Which byte ranges currently have a connection.
    pub claimed: Vec<bool>,
    pub conns: u32,
    pub speed: f64,
    pub phase: Phase,
    /// The newest state whose data is known to be on disk; this is what gets persisted
    /// while the download runs, so a crash can never claim more than was written.
    pub synced: Option<Record>,
}

impl Job {
    fn new(rec: Record) -> Arc<Job> {
        Arc::new(Job {
            st: Mutex::new(JobState {
                rec,
                running: false,
                removed: false,
                delete_outputs: false,
                wipe: false,
                run_gen: 0,
                cancel: None,
                file: None,
                claimed: Vec::new(),
                conns: 0,
                speed: 0.0,
                phase: Phase::Idle,
                synced: None,
            }),
            window: AtomicU64::new(0),
        })
    }
}

#[derive(Clone, Debug)]
pub struct EngineConfig {
    /// Where `state.json` lives.
    pub state_dir: PathBuf,
    /// Download folder used until the user picks another.
    pub default_dir: PathBuf,
    /// How often progress is reported.
    pub tick_ms: u64,
    /// How often running downloads are flushed to disk and their progress saved.
    pub checkpoint_ms: u64,
    /// First retry delay; doubles on every further failure.
    pub retry_base_ms: u64,
    /// `(site id, address)`: point a known hosting site somewhere else. For tests, which
    /// run a local stand-in instead of the real site.
    #[doc(hidden)]
    pub site_overrides: Vec<(String, String)>,
}

impl EngineConfig {
    pub fn new(state_dir: impl Into<PathBuf>, default_dir: impl Into<PathBuf>) -> EngineConfig {
        EngineConfig {
            state_dir: state_dir.into(),
            default_dir: default_dir.into(),
            tick_ms: 500,
            checkpoint_ms: 3000,
            retry_base_ms: 1000,
            site_overrides: Vec::new(),
        }
    }
}

pub enum Event {
    /// The whole list, sent whenever a download is added, removed or changes state.
    Snapshot(Vec<View>),
    /// Fresh numbers for the downloads that are running.
    Progress(Vec<View>),
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct AddRequest {
    pub url: String,
    pub filename: Option<String>,
    pub dir: Option<PathBuf>,
    pub headers: Vec<(String, String)>,
    /// Expected digest: plain hex (type guessed from its length) or `sha256:<hex>`.
    pub checksum: Option<String>,
    pub connections: Option<u32>,
    /// Add without starting.
    pub paused: bool,
}

#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Position {
    Top,
    Up,
    Down,
    Bottom,
}

pub(crate) struct Inner {
    pub cfg: EngineConfig,
    state_path: PathBuf,
    jobs: Mutex<Vec<Arc<Job>>>,
    settings: Mutex<Settings>,
    client: Mutex<reqwest::Client>,
    /// Same client, but it does not follow redirects (site sign-in and link requests).
    plain: Mutex<reqwest::Client>,
    sites: Vec<Site>,
    accounts: Mutex<Vec<Account>>,
    pub limiter: Limiter,
    next_id: AtomicU64,
    events: Box<dyn Fn(Event) + Send + Sync>,
    handle: Handle,
    sched_lock: Mutex<()>,
    save_lock: Mutex<()>,
    shutting_down: AtomicBool,
    /// (last tick, last checkpoint)
    clock: Mutex<(Instant, Instant)>,
}

pub struct Engine {
    inner: Arc<Inner>,
    rt: Mutex<Option<Runtime>>,
    /// Held for the engine's lifetime so two instances never share one state folder.
    _lock: File,
}

/// Parse `sha256:<hex>`, `md5=<hex>` or bare hex into a checksum to verify against.
pub fn parse_checksum(spec: &str) -> Result<Checksum, String> {
    let spec = spec.trim();
    let (algo, digest) = match spec.split_once([':', '=']) {
        Some((a, d)) => (Some(Algo::parse(a).ok_or_else(|| format!("Unknown checksum type \"{}\"", a.trim()))?), d),
        None => (None, spec),
    };
    let digest = checksum::normalize_hex(digest).ok_or("A checksum must be hexadecimal digits")?;
    let guessed = Algo::from_hex_len(digest.len());
    let algo = match (algo, guessed) {
        (Some(a), Some(g)) if a == g => a,
        (Some(a), _) => return Err(format!("That is not the right length for {}", a.name())),
        (None, Some(g)) => g,
        (None, None) => return Err("Can't tell which checksum type this is (expected MD5, SHA-1, SHA-256 or SHA-512)".into()),
    };
    Ok(Checksum { algo: algo.name().to_string(), expected: Some(digest), actual: None, ok: None })
}

impl Inner {
    pub(crate) fn settings(&self) -> Settings {
        self.settings.lk().clone()
    }

    pub(crate) fn client(&self) -> reqwest::Client {
        self.client.lk().clone()
    }

    pub(crate) fn plain_client(&self) -> reqwest::Client {
        self.plain.lk().clone()
    }

    /// The hosting site a link belongs to, if Haul knows it.
    pub(crate) fn site_for(&self, url: &str) -> Option<&Site> {
        self.sites.iter().find(|s| s.owns(url))
    }

    pub(crate) fn signed_in(&self, site: &Site) -> bool {
        self.accounts.lk().iter().any(|a| a.site == site.id && !a.cookies.is_empty())
    }

    /// The signed-in session for a site, as a Cookie header value.
    pub(crate) fn site_cookie(&self, site: &Site) -> Option<String> {
        let accounts = self.accounts.lk();
        accounts.iter().find(|a| a.site == site.id).and_then(|a| net::cookie_header(&a.cookies))
    }

    /// Headers for a request made on behalf of a download. The site session is added only
    /// when `target` is on that site: it never travels to any other host.
    pub(crate) fn request_headers(&self, rec: &Record, target: &str) -> Vec<(String, String)> {
        let mut headers = rec.headers.clone();
        let has = |h: &[(String, String)], name: &str| h.iter().any(|(k, _)| k.eq_ignore_ascii_case(name));
        if let Some(site) = self.site_for(target) {
            if !has(&headers, "cookie") {
                if let Some(cookie) = self.site_cookie(site) {
                    headers.push(("Cookie".to_string(), cookie));
                }
            }
        }
        if target != rec.url && !has(&headers, "referer") {
            headers.push(("Referer".to_string(), rec.url.clone()));
        }
        headers
    }

    /// Where a download's bytes come from right now, and the headers to ask with.
    pub(crate) fn request_target(&self, rec: &Record) -> (String, Vec<(String, String)>) {
        let target = rec.fetch_url.clone().unwrap_or_else(|| rec.url.clone());
        let headers = self.request_headers(rec, &target);
        (target, headers)
    }

    fn account_view(&self, site: &Site) -> AccountView {
        let accounts = self.accounts.lk();
        let account = accounts.iter().find(|a| a.site == site.id && !a.cookies.is_empty());
        AccountView {
            site: site.id.clone(),
            name: site.name.clone(),
            host: site.base.host_str().unwrap_or("").to_string(),
            login: account.map(|a| a.login.clone()),
            signed_in: account.is_some(),
            since: account.map(|a| a.signed_in_at),
        }
    }

    fn jobs(&self) -> Vec<Arc<Job>> {
        self.jobs.lk().clone()
    }

    fn pick(&self, ids: &[u64]) -> Vec<Arc<Job>> {
        let want: HashSet<u64> = ids.iter().copied().collect();
        self.jobs().into_iter().filter(|j| want.contains(&j.st.lk().rec.id)).collect()
    }

    /// Persist the list. Running downloads are written as of their last disk flush.
    pub(crate) fn save(&self) {
        let _guard = self.save_lock.lk();
        let downloads = self
            .jobs()
            .iter()
            .map(|j| {
                let st = j.st.lk();
                match (&st.synced, st.running) {
                    (Some(s), true) => s.clone(),
                    _ => st.rec.clone(),
                }
            })
            .collect();
        let doc = Doc {
            version: 1,
            next_id: self.next_id.load(Ordering::Relaxed),
            settings: self.settings(),
            downloads,
            accounts: self.accounts.lk().clone(),
        };
        if let Err(e) = store::save(&self.state_path, &doc) {
            eprintln!("haul: can't save state to {}: {e}", self.state_path.display());
        }
    }

    fn views(&self) -> Vec<View> {
        self.jobs().iter().map(|j| view(&j.st.lk())).collect()
    }

    pub(crate) fn emit_snapshot(&self) {
        (self.events)(Event::Snapshot(self.views()));
    }

    /// Start queued downloads, in list order, while there are free slots.
    fn schedule(self: &Arc<Self>) {
        if self.shutting_down.load(Ordering::Relaxed) {
            return;
        }
        let _guard = self.sched_lock.lk();
        let max = self.settings().max_active.max(1) as usize;
        let jobs = self.jobs();
        let mut active = jobs.iter().filter(|j| j.st.lk().running).count();
        for job in jobs {
            if active >= max {
                break;
            }
            let cancel = {
                let mut st = job.st.lk();
                if st.rec.status != Status::Queued || st.running || st.removed {
                    continue;
                }
                if st.wipe {
                    apply_wipe(&mut st);
                }
                st.running = true;
                st.run_gen += 1;
                st.rec.status = Status::Running;
                st.rec.error = None;
                st.phase = Phase::Connecting;
                st.speed = 0.0;
                let cancel = Cancel::new();
                st.cancel = Some(cancel.clone());
                st.synced = Some(st.rec.clone());
                cancel
            };
            active += 1;
            let inner = self.clone();
            self.handle.spawn(async move { inner.run_job(job, cancel).await });
        }
    }

    async fn run_job(self: Arc<Self>, job: Arc<Job>, cancel: Cancel) {
        self.emit_snapshot();
        job.window.store(0, Ordering::Relaxed);
        let result = http::run(&self, &job, &cancel).await;

        // Make everything written so far durable before the final positions are saved.
        let file = job.st.lk().file.take();
        if let Some(f) = file {
            let _ = tokio::task::spawn_blocking(move || f.sync_all()).await;
        }
        {
            let mut st = job.st.lk();
            st.running = false;
            st.cancel = None;
            st.conns = 0;
            st.speed = 0.0;
            st.phase = Phase::Idle;
            st.synced = None;
            st.claimed.clear();
            match result {
                Ok(()) => {
                    st.rec.status = Status::Completed;
                    st.rec.error = None;
                    st.rec.finished_at = Some(now());
                    st.rec.segments.clear();
                    // The .part file is gone; the finished file is the user's now.
                    st.rec.named = false;
                    st.wipe = false;
                }
                Err(JobError::Cancelled) => {
                    // Paused, removed or restarted: the caller already set the new status.
                    // On shutdown the status stays Running, so it resumes on next launch.
                    if st.rec.status == Status::Running && !self.shutting_down.load(Ordering::Relaxed) {
                        st.rec.status = Status::Paused;
                    }
                }
                Err(JobError::Failed(msg)) => {
                    if st.rec.status == Status::Running {
                        st.rec.status = Status::Failed;
                        st.rec.error = Some(msg);
                    }
                }
            }
            if st.removed {
                cleanup(&mut st);
            } else if st.wipe {
                apply_wipe(&mut st);
            }
        }
        self.save();
        self.emit_snapshot();
        self.schedule();
    }

    async fn tick(self: &Arc<Self>) {
        let (dt, checkpoint_due) = {
            let mut clock = self.clock.lk();
            let now = Instant::now();
            let dt = now.duration_since(clock.0).as_secs_f64().max(0.001);
            clock.0 = now;
            let due = now.duration_since(clock.1) >= Duration::from_millis(self.cfg.checkpoint_ms);
            if due {
                clock.1 = now;
            }
            (dt, due)
        };
        let jobs = self.jobs();
        let mut views = Vec::new();
        for job in &jobs {
            let mut st = job.st.lk();
            if !st.running {
                continue;
            }
            let instant = job.window.swap(0, Ordering::Relaxed) as f64 / dt;
            st.speed = if st.speed <= 0.0 { instant } else { st.speed * 0.7 + instant * 0.3 };
            if st.speed < 1.0 {
                st.speed = 0.0;
            }
            views.push(view(&st));
        }
        if !views.is_empty() {
            (self.events)(Event::Progress(views));
        }
        if checkpoint_due {
            self.checkpoint(&jobs).await;
        }
    }

    /// Flush running downloads to disk, then record how far each one had got *before* the
    /// flush. Saved progress therefore never runs ahead of the data it describes.
    async fn checkpoint(self: &Arc<Self>, jobs: &[Arc<Job>]) {
        let mut any = false;
        for job in jobs {
            let snap = {
                let st = job.st.lk();
                if !st.running {
                    continue;
                }
                (st.rec.clone(), st.file.as_ref().and_then(|f| f.try_clone().ok()), st.run_gen)
            };
            let (rec, file, gen) = snap;
            if let Some(f) = file {
                let _ = tokio::task::spawn_blocking(move || f.sync_data()).await;
            }
            let mut st = job.st.lk();
            if st.running && st.run_gen == gen {
                st.synced = Some(rec);
                any = true;
            }
        }
        if any {
            self.save();
        }
    }
}

/// Throw away partial data so the next start begins from scratch.
fn apply_wipe(st: &mut JobState) {
    st.wipe = false;
    st.file = None;
    if let Some(p) = http::part_path(&st.rec) {
        let _ = fs::remove_file(p);
    }
    if let Some(p) = http::work_path(&st.rec) {
        let _ = fs::remove_dir_all(p);
    }
    let r = &mut st.rec;
    r.named = false;
    r.filename = None;
    r.segments.clear();
    r.downloaded = 0;
    r.total = None;
    r.resumable = None;
    r.etag = None;
    r.last_modified = None;
    r.stream = None;
    r.fetch_url = None;
    r.outputs.clear();
    r.note = None;
    r.finished_at = None;
    if let Some(c) = r.checksum.as_mut() {
        c.actual = None;
        c.ok = None;
    }
}

/// Delete what a removed download leaves behind.
fn cleanup(st: &mut JobState) {
    st.file = None;
    if let Some(p) = http::part_path(&st.rec) {
        let _ = fs::remove_file(p);
    }
    if let Some(p) = http::work_path(&st.rec) {
        let _ = fs::remove_dir_all(p);
    }
    if st.delete_outputs {
        for p in &st.rec.outputs {
            let _ = fs::remove_file(p);
        }
    }
}

pub(crate) fn view(st: &JobState) -> View {
    let r = &st.rec;
    let parsed = url::Url::parse(&r.url).ok();
    let host = parsed.as_ref().and_then(|u| u.host_str()).unwrap_or("").to_string();
    let filename = r
        .filename
        .clone()
        .or_else(|| r.requested_name.clone())
        .or_else(|| {
            parsed.as_ref().and_then(|u| match r.kind {
                Kind::Stream => Some(names::stream_name(u)),
                Kind::File => names::filename_from_url(u),
            })
        })
        .unwrap_or_else(|| host.clone());

    let mut total = r.total;
    let mut total_estimated = false;
    let mut progress = match r.total {
        Some(t) if t > 0 => Some((r.downloaded as f64 / t as f64).min(1.0)),
        _ => None,
    };
    if r.kind == Kind::Stream && r.status != Status::Completed {
        total = None;
        progress = None;
        if let Some(s) = r.stream.as_ref().filter(|s| s.seg_total > 0) {
            let frac = (s.seg_done as f64 / s.seg_total as f64).min(1.0);
            progress = Some(frac);
            if s.seg_done >= 2 && frac > 0.0 {
                total = Some((r.downloaded as f64 / frac) as u64);
                total_estimated = true;
            }
        }
    }
    if r.status == Status::Completed {
        progress = Some(1.0);
    }
    let eta_secs = match total {
        Some(t) if st.running && st.speed > 1.0 && t > r.downloaded => {
            Some(((t - r.downloaded) as f64 / st.speed).ceil() as u64)
        }
        _ => None,
    };
    let segments = match r.total {
        Some(t) if t > 0 && r.kind == Kind::File && r.status != Status::Completed => r
            .segments
            .iter()
            .map(|s| {
                let t = t as f64;
                [(s.start as f64 / t) as f32, (s.pos as f64 / t) as f32, (s.end as f64 / t) as f32]
            })
            .collect(),
        _ => Vec::new(),
    };
    View {
        id: r.id,
        url: r.url.clone(),
        host,
        category: if r.kind == Kind::Stream { "video" } else { names::category(&filename) },
        filename,
        dir: r.dir.display().to_string(),
        path: r.outputs.first().map(|p| p.display().to_string()),
        status: r.status,
        phase: st.phase,
        kind: r.kind,
        error: r.error.clone(),
        note: r.note.clone(),
        total,
        total_estimated,
        downloaded: r.downloaded,
        progress,
        speed: if st.running { st.speed } else { 0.0 },
        eta_secs,
        resumable: r.resumable,
        connections: st.conns,
        segments,
        checksum: r.checksum.clone(),
        quality: r.stream.as_ref().and_then(|s| s.quality.clone()),
        added_at: r.added_at,
        finished_at: r.finished_at,
    }
}

impl Engine {
    /// Open (or create) the state in `cfg.state_dir` and start working through the queue.
    /// `events` is called from engine threads whenever there is something to show.
    pub fn new(cfg: EngineConfig, events: impl Fn(Event) + Send + Sync + 'static) -> Result<Engine, String> {
        fs::create_dir_all(&cfg.state_dir)
            .map_err(|e| format!("can't create {}: {e}", cfg.state_dir.display()))?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(cfg.state_dir.join("haul.lock"))
            .map_err(|e| format!("can't open the state folder {}: {e}", cfg.state_dir.display()))?;
        lock.try_lock()
            .map_err(|_| "Haul is already running. Its downloads are in the window that is already open.".to_string())?;
        let state_path = cfg.state_dir.join("state.json");
        let doc = store::load(&state_path)?.unwrap_or_else(|| Doc {
            version: 1,
            next_id: 1,
            settings: Settings { download_dir: cfg.default_dir.clone(), ..Settings::default() },
            downloads: Vec::new(),
            accounts: Vec::new(),
        });
        let settings = doc.settings.clone().sanitized();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("haul-engine")
            .enable_all()
            .build()
            .map_err(|e| format!("can't start the engine: {e}"))?;
        let client = net::build_client(&settings, true)?;
        let plain = net::build_client(&settings, false)?;
        let max_id = doc.downloads.iter().map(|r| r.id).max().unwrap_or(0);
        let jobs: Vec<Arc<Job>> = doc
            .downloads
            .into_iter()
            .map(|mut rec| {
                // Whatever was running when the app closed (or crashed) carries on.
                if rec.status == Status::Running {
                    rec.status = Status::Queued;
                }
                Job::new(rec)
            })
            .collect();
        let inner = Arc::new(Inner {
            limiter: Limiter::new(settings.speed_limit),
            state_path,
            jobs: Mutex::new(jobs),
            settings: Mutex::new(settings),
            client: Mutex::new(client),
            plain: Mutex::new(plain),
            sites: sites::known(&cfg.site_overrides),
            accounts: Mutex::new(doc.accounts),
            next_id: AtomicU64::new(doc.next_id.max(max_id + 1)),
            events: Box::new(events),
            handle: rt.handle().clone(),
            sched_lock: Mutex::new(()),
            save_lock: Mutex::new(()),
            shutting_down: AtomicBool::new(false),
            clock: Mutex::new((Instant::now(), Instant::now())),
            cfg,
        });
        let weak = Arc::downgrade(&inner);
        let tick = Duration::from_millis(inner.cfg.tick_ms.max(50));
        rt.spawn(async move {
            loop {
                tokio::time::sleep(tick).await;
                let Some(inner) = weak.upgrade() else { break };
                inner.tick().await;
            }
        });
        inner.schedule();
        Ok(Engine { inner, rt: Mutex::new(Some(rt)), _lock: lock })
    }

    fn add_one(&self, req: AddRequest) -> Result<u64, String> {
        let url = req.url.trim().to_string();
        let parsed = url::Url::parse(&url).map_err(|_| format!("Not a valid address: {url}"))?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err("Only http and https links can be downloaded".to_string());
        }
        for job in self.inner.jobs() {
            let st = job.st.lk();
            if st.rec.url == url && !matches!(st.rec.status, Status::Completed | Status::Failed) {
                return Err("This link is already in the list".to_string());
            }
        }
        for (k, v) in &req.headers {
            reqwest::header::HeaderName::from_bytes(k.as_bytes())
                .map_err(|_| format!("\"{k}\" is not a valid header name"))?;
            reqwest::header::HeaderValue::from_str(v).map_err(|_| format!("The value of header \"{k}\" is not valid"))?;
        }
        let checksum = match req.checksum.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(spec) => Some(parse_checksum(spec)?),
            None => None,
        };
        let settings = self.inner.settings();
        let requested_name = req
            .filename
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(names::sanitize_filename);
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let rec = Record {
            id,
            kind: if names::is_playlist_url(&url) { Kind::Stream } else { Kind::File },
            url,
            dir: req.dir.filter(|d| !d.as_os_str().is_empty()).unwrap_or(settings.download_dir),
            filename: None,
            requested_name,
            named: false,
            status: if req.paused { Status::Paused } else { Status::Queued },
            error: None,
            total: None,
            downloaded: 0,
            resumable: None,
            etag: None,
            last_modified: None,
            segments: Vec::new(),
            headers: req.headers,
            connections: req.connections.map(|c| c.clamp(1, 32)),
            checksum,
            stream: None,
            fetch_url: None,
            outputs: Vec::new(),
            note: None,
            added_at: now(),
            finished_at: None,
        };
        self.inner.jobs.lk().push(Job::new(rec));
        Ok(id)
    }

    fn changed(&self) {
        self.inner.save();
        self.inner.emit_snapshot();
        self.inner.schedule();
    }

    pub fn add(&self, req: AddRequest) -> Result<u64, String> {
        let id = self.add_one(req)?;
        self.changed();
        Ok(id)
    }

    /// Add several at once; each entry succeeds or fails on its own.
    pub fn add_many(&self, reqs: Vec<AddRequest>) -> Vec<Result<u64, String>> {
        let out = reqs.into_iter().map(|r| self.add_one(r)).collect();
        self.changed();
        out
    }

    pub fn list(&self) -> Vec<View> {
        self.inner.views()
    }

    pub fn get(&self, id: u64) -> Option<View> {
        self.inner.pick(&[id]).first().map(|j| view(&j.st.lk()))
    }

    pub fn pause(&self, ids: &[u64]) {
        for job in self.inner.pick(ids) {
            let mut st = job.st.lk();
            match st.rec.status {
                Status::Queued => st.rec.status = Status::Paused,
                Status::Running => {
                    st.rec.status = Status::Paused;
                    if let Some(c) = &st.cancel {
                        c.cancel();
                    }
                }
                _ => {}
            }
        }
        self.changed();
    }

    /// Continue paused or failed downloads from where they stopped.
    pub fn resume(&self, ids: &[u64]) {
        for job in self.inner.pick(ids) {
            let mut st = job.st.lk();
            if matches!(st.rec.status, Status::Paused | Status::Failed) {
                st.rec.status = Status::Queued;
                st.rec.error = None;
            }
        }
        self.changed();
    }

    /// Discard progress and download again from the beginning.
    pub fn restart(&self, ids: &[u64]) {
        for job in self.inner.pick(ids) {
            let mut st = job.st.lk();
            st.rec.status = Status::Queued;
            st.rec.error = None;
            if st.running {
                st.wipe = true;
                if let Some(c) = &st.cancel {
                    c.cancel();
                }
            } else {
                apply_wipe(&mut st);
            }
        }
        self.changed();
    }

    /// Take downloads off the list. Partial data is always deleted; finished files only
    /// when `delete_files` is set.
    pub fn remove(&self, ids: &[u64], delete_files: bool) {
        let want: HashSet<u64> = ids.iter().copied().collect();
        let mut gone = Vec::new();
        self.inner.jobs.lk().retain(|j| {
            let hit = want.contains(&j.st.lk().rec.id);
            if hit {
                gone.push(j.clone());
            }
            !hit
        });
        for job in gone {
            let mut st = job.st.lk();
            st.removed = true;
            st.delete_outputs = delete_files;
            if st.running {
                if let Some(c) = &st.cancel {
                    c.cancel();
                }
            } else {
                cleanup(&mut st);
            }
        }
        self.changed();
    }

    pub fn pause_all(&self) {
        let ids: Vec<u64> = self.inner.jobs().iter().map(|j| j.st.lk().rec.id).collect();
        self.pause(&ids);
    }

    pub fn resume_all(&self) {
        let ids: Vec<u64> = self
            .inner
            .jobs()
            .iter()
            .filter_map(|j| {
                let st = j.st.lk();
                (st.rec.status == Status::Paused).then_some(st.rec.id)
            })
            .collect();
        self.resume(&ids);
    }

    /// Forget finished downloads (their files stay where they are).
    pub fn clear_completed(&self) {
        self.inner.jobs.lk().retain(|j| j.st.lk().rec.status != Status::Completed);
        self.changed();
    }

    /// Move a download within the queue; the queue is worked through top to bottom.
    pub fn reorder(&self, id: u64, to: Position) {
        {
            let mut jobs = self.inner.jobs.lk();
            let Some(i) = jobs.iter().position(|j| j.st.lk().rec.id == id) else {
                return;
            };
            let last = jobs.len() - 1;
            let target = match to {
                Position::Top => 0,
                Position::Up => i.saturating_sub(1),
                Position::Down => (i + 1).min(last),
                Position::Bottom => last,
            };
            let job = jobs.remove(i);
            jobs.insert(target, job);
        }
        self.changed();
    }

    pub fn settings(&self) -> Settings {
        self.inner.settings()
    }

    pub fn set_settings(&self, new: Settings) -> Result<Settings, String> {
        let new = new.sanitized();
        if new.download_dir.as_os_str().is_empty() {
            return Err("Choose a download folder".to_string());
        }
        let agent_changed = new.user_agent != self.inner.settings().user_agent;
        if agent_changed {
            *self.inner.client.lk() = net::build_client(&new, true)?;
            *self.inner.plain.lk() = net::build_client(&new, false)?;
        }
        self.inner.limiter.set_rate(new.speed_limit);
        *self.inner.settings.lk() = new.clone();
        self.inner.save();
        self.inner.schedule();
        Ok(new)
    }

    /// Compute a checksum of a finished download. `spec` is a type (`sha256`) to just
    /// compute it, or an expected digest (`sha256:<hex>` or bare hex) to compare against.
    pub async fn checksum(&self, id: u64, spec: &str) -> Result<Checksum, String> {
        let mut want = match Algo::parse(spec) {
            Some(a) => Checksum { algo: a.name().to_string(), expected: None, actual: None, ok: None },
            None => parse_checksum(spec)?,
        };
        let algo = Algo::parse(&want.algo).ok_or("Unknown checksum type")?;
        let job = self.inner.pick(&[id]).into_iter().next().ok_or("That download is no longer in the list")?;
        let path = {
            let st = job.st.lk();
            if st.rec.status != Status::Completed {
                return Err("Only finished downloads can be verified".to_string());
            }
            st.rec.outputs.first().cloned().ok_or("The file's location is unknown")?
        };
        let digest = self
            .inner
            .handle
            .spawn_blocking(move || checksum::hash_file(&path, algo, &|| false))
            .await
            .map_err(|_| "Hashing was interrupted".to_string())?
            .map_err(|e| format!("Can't read the file: {e}"))?
            .ok_or("Hashing was interrupted")?;
        want.ok = want.expected.as_ref().map(|e| *e == digest);
        want.actual = Some(digest);
        job.st.lk().rec.checksum = Some(want.clone());
        self.inner.save();
        self.inner.emit_snapshot();
        Ok(want)
    }

    /// Find links in pasted text; with `scan`, also fetch each address and list what it links to.
    pub async fn grab(&self, text: String, scan: bool) -> GrabResult {
        let (client, cap) = (self.inner.client(), 12usize);
        match self.inner.handle.spawn(async move { grab::grab(&client, &text, scan, cap).await }).await {
            Ok(r) => r,
            Err(_) => GrabResult::default(),
        }
    }

    /// Ask the servers for size and name of each link without downloading it.
    pub async fn probe_links(&self, links: Vec<(String, Option<String>)>) -> Vec<LinkInfo> {
        let client = self.inner.client();
        self.inner.handle.spawn(async move { grab::probe_links(&client, links).await }).await.unwrap_or_default()
    }

    /// The hosting sites Haul can sign in to, and whether it is signed in.
    pub fn accounts(&self) -> Vec<AccountView> {
        self.inner.sites.iter().map(|s| self.inner.account_view(s)).collect()
    }

    /// Sign in to a hosting site. The password is used for this one request and then
    /// dropped; only the session the site hands back is kept (in the private state file).
    pub async fn sign_in(&self, site: &str, login: String, password: String) -> Result<AccountView, String> {
        let site = self.inner.sites.iter().find(|s| s.id == site).cloned().ok_or("Haul does not know that site")?;
        let login = login.trim().to_string();
        if login.is_empty() || password.is_empty() {
            return Err("Enter your login and password".to_string());
        }
        let plain = self.inner.plain_client();
        let (target, name) = (site.clone(), login.clone());
        let cookies = self
            .inner
            .handle
            .spawn(async move { sites::sign_in(&plain, &target, &name, &password).await })
            .await
            .map_err(|_| "Signing in was interrupted".to_string())??;
        {
            let mut accounts = self.inner.accounts.lk();
            accounts.retain(|a| a.site != site.id);
            accounts.push(Account { site: site.id.clone(), login, cookies, signed_in_at: now() });
        }
        self.inner.save();
        Ok(self.inner.account_view(&site))
    }

    /// Forget a site's session.
    pub fn sign_out(&self, site: &str) {
        self.inner.accounts.lk().retain(|a| a.site != site);
        self.inner.save();
    }

    /// Run a future on the engine's runtime from ordinary (non-async) code.
    pub fn block_on<F: Future>(&self, fut: F) -> F::Output {
        self.inner.handle.block_on(fut)
    }

    /// Stop cleanly: halt every connection, flush files, save progress. Downloads that
    /// were running continue automatically the next time the engine starts.
    pub fn shutdown(&self) {
        self.inner.shutting_down.store(true, Ordering::Relaxed);
        let jobs = self.inner.jobs();
        for job in &jobs {
            if let Some(c) = &job.st.lk().cancel {
                c.cancel();
            }
        }
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline && jobs.iter().any(|j| j.st.lk().running) {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.inner.save();
        if let Some(rt) = self.rt.lk().take() {
            rt.shutdown_timeout(Duration::from_secs(2));
        }
    }

    /// Stop dead without saving anything, as a crash or power cut would. For tests.
    #[doc(hidden)]
    pub fn kill(self) {
        self.inner.shutting_down.store(true, Ordering::Relaxed);
        if let Some(rt) = self.rt.lk().take() {
            rt.shutdown_background();
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Some(rt) = self.rt.lk().take() {
            rt.shutdown_background();
        }
    }
}
