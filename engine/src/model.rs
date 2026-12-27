//! Plain data: what is persisted (`Record`, `Settings`) and what the UI sees (`View`).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Queued,
    Running,
    Paused,
    Completed,
    Failed,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A regular file fetched over HTTP(S).
    #[default]
    File,
    /// An HLS stream (.m3u8) assembled from its media segments.
    Stream,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Idle,
    Connecting,
    Downloading,
    Assembling,
    Verifying,
}

/// A byte range `[start, end)` of the file; `pos` is the next byte to fetch.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub start: u64,
    pub end: u64,
    pub pos: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Checksum {
    /// "md5", "sha1", "sha256" or "sha512".
    pub algo: String,
    #[serde(default)]
    pub expected: Option<String>,
    #[serde(default)]
    pub actual: Option<String>,
    #[serde(default)]
    pub ok: Option<bool>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamState {
    /// The media playlist chosen from the master playlist (kept so a resume uses the same quality).
    #[serde(default)]
    pub variant_url: Option<String>,
    #[serde(default)]
    pub audio_url: Option<String>,
    #[serde(default)]
    pub seg_total: u32,
    #[serde(default)]
    pub seg_done: u32,
    /// Item count per track; if the playlist changes shape the partial data is discarded.
    #[serde(default)]
    pub layout: Vec<u32>,
    #[serde(default)]
    pub quality: Option<String>,
}

/// Everything about one download that survives a restart.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Record {
    pub id: u64,
    pub url: String,
    pub dir: PathBuf,
    /// The file name on disk once known.
    #[serde(default)]
    pub filename: Option<String>,
    /// The name the user asked for, if any.
    #[serde(default)]
    pub requested_name: Option<String>,
    /// `filename` is final and its `.part` file / work folder belongs to this download.
    #[serde(default)]
    pub named: bool,
    pub status: Status,
    #[serde(default)]
    pub kind: Kind,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub total: Option<u64>,
    #[serde(default)]
    pub downloaded: u64,
    #[serde(default)]
    pub resumable: Option<bool>,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
    #[serde(default)]
    pub segments: Vec<Segment>,
    /// Extra request headers (Referer, Cookie, ...).
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub connections: Option<u32>,
    #[serde(default)]
    pub checksum: Option<Checksum>,
    #[serde(default)]
    pub stream: Option<StreamState>,
    /// For links that go through a hosting site: the file address the site handed out.
    /// It expires, so it is asked for again when it stops working.
    #[serde(default)]
    pub fetch_url: Option<String>,
    /// Finished files.
    #[serde(default)]
    pub outputs: Vec<PathBuf>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub added_at: u64,
    #[serde(default)]
    pub finished_at: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub download_dir: PathBuf,
    /// How many downloads run at once.
    pub max_active: u32,
    /// Connections per download.
    pub connections: u32,
    /// Global speed limit in bytes per second; 0 means unlimited.
    pub speed_limit: u64,
    /// How often a failing connection is retried before it gives up.
    pub retries: u32,
    pub user_agent: String,
    /// Preferred maximum video height for streams; 0 means best available.
    pub stream_max_height: u32,
    /// Watch the clipboard for links (used by the desktop shell).
    pub clipboard_watch: bool,
}

pub const DEFAULT_USER_AGENT: &str = concat!("Haul/", env!("CARGO_PKG_VERSION"));

impl Default for Settings {
    fn default() -> Self {
        Settings {
            download_dir: PathBuf::from("."),
            max_active: 3,
            connections: 8,
            speed_limit: 0,
            retries: 8,
            user_agent: DEFAULT_USER_AGENT.to_string(),
            stream_max_height: 0,
            clipboard_watch: false,
        }
    }
}

impl Settings {
    /// Clamp everything into a sane range.
    pub fn sanitized(mut self) -> Settings {
        self.max_active = self.max_active.clamp(1, 16);
        self.connections = self.connections.clamp(1, 32);
        self.retries = self.retries.min(50);
        self.user_agent = self
            .user_agent
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .trim()
            .to_string();
        if self.user_agent.is_empty() {
            self.user_agent = DEFAULT_USER_AGENT.to_string();
        }
        self
    }
}

/// A signed-in session with a hosting site. The password is never stored: only what the
/// site handed back when it was used once.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Account {
    pub site: String,
    pub login: String,
    pub cookies: Vec<(String, String)>,
    #[serde(default)]
    pub signed_in_at: u64,
}

/// What the UI may know about an account (never the session itself).
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct AccountView {
    pub site: String,
    pub name: String,
    pub host: String,
    pub login: Option<String>,
    pub signed_in: bool,
    pub since: Option<u64>,
}

/// What the UI needs to draw one row.
#[derive(Serialize, Clone, Debug)]
pub struct View {
    pub id: u64,
    pub url: String,
    pub host: String,
    pub filename: String,
    pub dir: String,
    /// Path of the finished file, once there is one.
    pub path: Option<String>,
    pub category: &'static str,
    pub status: Status,
    pub phase: Phase,
    pub kind: Kind,
    pub error: Option<String>,
    pub note: Option<String>,
    pub total: Option<u64>,
    /// `total` is an estimate (streams).
    pub total_estimated: bool,
    pub downloaded: u64,
    /// 0..1 when known.
    pub progress: Option<f64>,
    /// Bytes per second.
    pub speed: f64,
    pub eta_secs: Option<u64>,
    pub resumable: Option<bool>,
    pub connections: u32,
    /// `[start, pos, end]` of every byte range as fractions of the file.
    pub segments: Vec<[f32; 3]>,
    pub checksum: Option<Checksum>,
    pub quality: Option<String>,
    pub added_at: u64,
    pub finished_at: Option<u64>,
}
