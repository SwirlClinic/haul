//! A tiny HTTP/1.1 server for tests: byte ranges, ETags, throttling, dropped connections,
//! connection limits. Deliberately simple and entirely local.

#![allow(dead_code)]

use haul_engine::{Engine, EngineConfig, View};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Resource {
    pub data: Vec<u8>,
    /// Honour `Range` requests.
    pub ranges: bool,
    pub etag: Option<String>,
    pub content_type: Option<String>,
    pub disposition: Option<String>,
    /// Bytes per second, per connection.
    pub throttle: Option<usize>,
    /// Break the connection after this many body bytes...
    pub drop_after: Option<usize>,
    /// ...for this many requests.
    pub drops: AtomicUsize,
    /// Answer with this status and no body.
    pub status: Option<u16>,
    pub redirect: Option<String>,
    /// Send no Content-Length; the end of the connection ends the body.
    pub no_length: bool,
    /// Refuse (503) connections beyond this many at once.
    pub max_conns: Option<usize>,
    pub active: AtomicUsize,
    pub peak: AtomicUsize,
}

impl Resource {
    pub fn file(data: Vec<u8>) -> Resource {
        Resource { data, ranges: true, etag: Some("\"v1\"".into()), ..Resource::default() }
    }
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: HashMap<String, String>,
    /// Request body (form posts).
    pub body: String,
    pub at: Instant,
}

/// What a scripted route answers with.
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn html(body: impl Into<String>) -> Reply {
        Reply { status: 200, headers: vec![("Content-Type".into(), "text/html; charset=UTF-8".into())], body: body.into().into_bytes() }
    }

    pub fn redirect(to: impl Into<String>) -> Reply {
        Reply { status: 302, headers: vec![("Location".into(), to.into())], body: Vec::new() }
    }

    pub fn with(mut self, name: &str, value: impl Into<String>) -> Reply {
        self.headers.push((name.to_string(), value.into()));
        self
    }
}

type Script = Arc<dyn Fn(&Hit) -> Reply + Send + Sync>;

impl Hit {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    /// A field of a form post.
    pub fn field(&self, name: &str) -> Option<String> {
        url::form_urlencoded::parse(self.body.as_bytes()).find(|(k, _)| k == name).map(|(_, v)| v.into_owned())
    }

    pub fn cookie(&self, name: &str) -> Option<String> {
        self.header("cookie")?.split(';').filter_map(|p| p.trim().split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v.to_string())
    }
}

pub struct Server {
    pub addr: SocketAddr,
    routes: Arc<Mutex<HashMap<String, Arc<Resource>>>>,
    scripts: Arc<Mutex<HashMap<String, Script>>>,
    log: Arc<Mutex<Vec<Hit>>>,
    served: Arc<AtomicU64>,
}

impl Server {
    pub fn start() -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let routes: Arc<Mutex<HashMap<String, Arc<Resource>>>> = Arc::default();
        let log: Arc<Mutex<Vec<Hit>>> = Arc::default();
        let served = Arc::new(AtomicU64::new(0));
        let scripts: Arc<Mutex<HashMap<String, Script>>> = Arc::default();
        let (r, l, s, d) = (routes.clone(), log.clone(), served.clone(), scripts.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (r, l, s, d) = (r.clone(), l.clone(), s.clone(), d.clone());
                std::thread::spawn(move || {
                    let _ = handle(stream, &r, &d, &l, &s);
                });
            }
        });
        Server { addr, routes, scripts, log, served }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    pub fn set(&self, path: &str, res: Resource) -> Arc<Resource> {
        let res = Arc::new(res);
        self.routes.lock().unwrap().insert(path.to_string(), res.clone());
        res
    }

    /// Answer a path with code (for pages that depend on cookies, form posts, timing).
    pub fn script(&self, path: &str, f: impl Fn(&Hit) -> Reply + Send + Sync + 'static) {
        self.scripts.lock().unwrap().insert(path.to_string(), Arc::new(f));
    }

    pub fn unset(&self, path: &str) {
        self.routes.lock().unwrap().remove(path);
    }

    pub fn hits(&self, path: &str) -> Vec<Hit> {
        self.log.lock().unwrap().iter().filter(|h| h.path == path).cloned().collect()
    }

    /// Body bytes sent so far, over all connections.
    pub fn served(&self) -> u64 {
        self.served.load(Ordering::Relaxed)
    }
}

struct Active<'a>(&'a Resource);

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

fn handle(
    stream: TcpStream,
    routes: &Mutex<HashMap<String, Arc<Resource>>>,
    scripts: &Mutex<HashMap<String, Script>>,
    log: &Mutex<Vec<Hit>>,
    served: &AtomicU64,
) -> std::io::Result<()> {
    stream.set_nodelay(true)?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let (route, query) = match path.split_once('?') {
        Some((r, q)) => (r.to_string(), q.to_string()),
        None => (path.clone(), String::new()),
    };
    let length: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut body = vec![0u8; length.min(1 << 20)];
    std::io::Read::read_exact(&mut reader, &mut body)?;
    let hit = Hit {
        method: first.split_whitespace().next().unwrap_or("GET").to_string(),
        path: route.clone(),
        query,
        headers: headers.clone(),
        body: String::from_utf8_lossy(&body).into_owned(),
        at: Instant::now(),
    };
    log.lock().unwrap().push(hit.clone());
    let mut out = stream;
    let script = scripts.lock().unwrap().get(&route).cloned();
    if let Some(script) = script {
        let reply = script(&hit);
        let mut head = format!("HTTP/1.1 {} Scripted\r\nContent-Length: {}\r\nConnection: close\r\n", reply.status, reply.body.len());
        for (k, v) in &reply.headers {
            head += &format!("{k}: {v}\r\n");
        }
        head += "\r\n";
        out.write_all(head.as_bytes())?;
        return out.write_all(&reply.body);
    }
    let Some(res) = routes.lock().unwrap().get(&route).cloned() else {
        return out.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    };
    let now = res.active.fetch_add(1, Ordering::SeqCst) + 1;
    let _active = Active(&res);
    res.peak.fetch_max(now, Ordering::SeqCst);
    if res.max_conns.map(|m| now > m).unwrap_or(false) {
        return out.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    }
    if let Some(to) = &res.redirect {
        return out.write_all(format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes());
    }
    if let Some(code) = res.status {
        return out.write_all(format!("HTTP/1.1 {code} Nope\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes());
    }

    let len = res.data.len();
    let mut range: Option<(usize, usize)> = None;
    if res.ranges {
        let validator_ok = match (headers.get("if-range"), &res.etag) {
            (Some(sent), Some(etag)) => sent == etag,
            (Some(_), None) => false,
            (None, _) => true,
        };
        if let (Some(spec), true) = (headers.get("range").and_then(|r| r.strip_prefix("bytes=")), validator_ok) {
            let (a, b) = spec.split_once('-').unwrap_or((spec, ""));
            let a: usize = a.trim().parse().unwrap_or(0);
            let b: usize = b.trim().parse().unwrap_or(len.saturating_sub(1)).min(len.saturating_sub(1));
            if a >= len || a > b {
                return out.write_all(format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes());
            }
            range = Some((a, b + 1));
        }
    }
    let (from, to) = range.unwrap_or((0, len));
    let mut head = match range {
        Some(_) => format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{}/{len}\r\n", to - 1),
        None => "HTTP/1.1 200 OK\r\n".to_string(),
    };
    if !res.no_length {
        head += &format!("Content-Length: {}\r\n", to - from);
    }
    if res.ranges {
        head += "Accept-Ranges: bytes\r\n";
    }
    if let Some(e) = &res.etag {
        head += &format!("ETag: {e}\r\n");
    }
    if let Some(c) = &res.content_type {
        head += &format!("Content-Type: {c}\r\n");
    }
    if let Some(d) = &res.disposition {
        head += &format!("Content-Disposition: {d}\r\n");
    }
    head += "Connection: close\r\n\r\n";
    out.write_all(head.as_bytes())?;

    let body = &res.data[from..to];
    let drop_at = match res.drop_after {
        Some(n) if body.len() > n => {
            // Use up one of the planned drops, if any are left.
            // Newer Rust renames this to `try_update`; the old name is kept so the
            // tests still build with the Rust 1.92 the project supports.
            #[allow(deprecated)]
            let took = res.drops.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |d| d.checked_sub(1)).is_ok();
            took.then_some(n)
        }
        _ => None,
    };
    let step = res.throttle.map(|t| (t / 20).max(1)).unwrap_or(64 * 1024);
    let mut sent = 0;
    while sent < body.len() {
        if let Some(n) = drop_at {
            if sent >= n {
                // Hang up mid-body.
                return Ok(());
            }
        }
        let end = (sent + step).min(body.len());
        out.write_all(&body[sent..end])?;
        served.fetch_add((end - sent) as u64, Ordering::Relaxed);
        sent = end;
        if res.throttle.is_some() {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    out.flush()
}

/// A fresh, empty folder for one test.
pub fn fresh_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("haul-it-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// An engine with short timers, storing state in `root/state` and files in `root/dl`.
pub fn engine(root: &Path) -> Engine {
    engine_for(root, &[])
}

/// Like [`engine`], with hosting sites pointed at local stand-ins: `(site id, address)`.
pub fn engine_for(root: &Path, sites: &[(&str, String)]) -> Engine {
    let mut cfg = EngineConfig::new(root.join("state"), root.join("dl"));
    cfg.tick_ms = 100;
    cfg.checkpoint_ms = 300;
    cfg.retry_base_ms = 30;
    cfg.site_overrides = sites.iter().map(|(id, base)| (id.to_string(), base.clone())).collect();
    Engine::new(cfg, |_| {}).unwrap()
}

/// Poll until `pred` holds for download `id`, or fail after `secs`.
pub fn wait(engine: &Engine, id: u64, secs: u64, pred: impl Fn(&View) -> bool) -> View {
    let start = Instant::now();
    loop {
        let view = engine.get(id);
        if let Some(v) = &view {
            if pred(v) {
                return v.clone();
            }
        }
        if start.elapsed() > Duration::from_secs(secs) {
            panic!("timed out after {secs}s; last state: {view:#?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
