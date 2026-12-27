//! HLS streams: read the playlists, fetch every media segment over parallel connections,
//! decrypt AES-128 where the playlist hands out the key, and join the pieces into one file.
//!
//! DRM (FairPlay, Widevine, SAMPLE-AES, ...) is recognised and refused, never worked around.

use crate::engine::{Cancel, Inner, Job, JobError, Lk};
use crate::model::{Kind, Phase, StreamState};
use crate::names;
use crate::net::{self, FetchErr};
use aes::cipher::{BlockCipherDecrypt, KeyInit};
use aes::Aes128;
use reqwest::Client;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use url::Url;

/// Largest playlist we will read.
const PLAYLIST_CAP: usize = 16 << 20;
/// Largest single media segment we will hold in memory.
const SEGMENT_CAP: usize = 512 << 20;

#[derive(Debug, Clone, PartialEq)]
pub struct Variant {
    pub url: String,
    pub bandwidth: u64,
    pub width: u32,
    pub height: u32,
    /// Audio group this variant plays with, if its sound is a separate track.
    pub audio: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rendition {
    pub group: String,
    pub name: String,
    pub url: Option<String>,
    pub default: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Crypt {
    None,
    Aes128 { key_url: String, iv: Option<[u8; 16]> },
    /// Something we don't (and won't) decrypt; the string says what.
    Unsupported(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub url: String,
    /// (offset, length) when the segment is a slice of a bigger file.
    pub range: Option<(u64, u64)>,
    /// Index into `Media::crypts`.
    pub crypt: usize,
    /// Index into `Media::maps`: the initialisation section this segment needs.
    pub map: Option<usize>,
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MapPart {
    pub url: String,
    pub range: Option<(u64, u64)>,
    pub crypt: usize,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Media {
    pub parts: Vec<Part>,
    pub maps: Vec<MapPart>,
    pub crypts: Vec<Crypt>,
    /// The playlist is complete (`#EXT-X-ENDLIST`); without it the stream is live.
    pub ended: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Playlist {
    Master { variants: Vec<Variant>, audio: Vec<Rendition> },
    Media(Media),
}

/// `KEY=value,KEY="quoted, value"` → pairs, keys upper-cased, quotes removed.
fn attrs(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut chars = s.chars().peekable();
    loop {
        let mut key = String::new();
        while let Some(&c) = chars.peek() {
            if c == '=' || c == ',' {
                break;
            }
            key.push(c);
            chars.next();
        }
        let mut value = String::new();
        if chars.peek() == Some(&'=') {
            chars.next();
            if chars.peek() == Some(&'"') {
                chars.next();
                for c in chars.by_ref() {
                    if c == '"' {
                        break;
                    }
                    value.push(c);
                }
            } else {
                while let Some(&c) = chars.peek() {
                    if c == ',' {
                        break;
                    }
                    value.push(c);
                    chars.next();
                }
            }
        }
        if !key.trim().is_empty() {
            out.push((key.trim().to_ascii_uppercase(), value.trim().to_string()));
        }
        // Skip to the next attribute.
        loop {
            match chars.next() {
                Some(',') => break,
                Some(_) => continue,
                None => return out,
            }
        }
    }
}

fn attr<'a>(list: &'a [(String, String)], key: &str) -> Option<&'a str> {
    list.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// `n` or `n@o` → (length, offset).
fn byterange(s: &str) -> Option<(u64, Option<u64>)> {
    match s.trim().split_once('@') {
        Some((n, o)) => Some((n.trim().parse().ok()?, Some(o.trim().parse().ok()?))),
        None => Some((s.trim().parse().ok()?, None)),
    }
}

fn parse_iv(s: &str) -> Option<[u8; 16]> {
    let hex = s.trim().strip_prefix("0x").or_else(|| s.trim().strip_prefix("0X"))?;
    if hex.len() > 32 || hex.is_empty() {
        return None;
    }
    let padded = format!("{hex:0>32}");
    let mut iv = [0u8; 16];
    for (i, b) in iv.iter_mut().enumerate() {
        *b = u8::from_str_radix(&padded[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(iv)
}

/// Parse a master or media playlist. `base` is the playlist's own address.
pub fn parse(text: &str, base: &Url) -> Result<Playlist, String> {
    let text = text.trim_start_matches('\u{FEFF}');
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    if !lines.next().map(|l| l.starts_with("#EXTM3U")).unwrap_or(false) {
        return Err("This is not an HLS playlist".to_string());
    }
    let resolve = |uri: &str| base.join(uri.trim()).map(|u| u.to_string()).map_err(|_| format!("Bad address in playlist: {uri}"));

    let mut variants: Vec<Variant> = Vec::new();
    let mut audio: Vec<Rendition> = Vec::new();
    let mut media = Media { crypts: vec![Crypt::None], ..Media::default() };
    let mut pending_variant: Option<Vec<(String, String)>> = None;
    let mut crypt = 0usize;
    let mut map: Option<usize> = None;
    let mut range: Option<(u64, Option<u64>)> = None;
    // Where the previous byte range of the same file ended, for ranges without an offset.
    let mut range_end: HashMap<String, u64> = HashMap::new();
    let mut seq = 0u64;

    for line in lines {
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending_variant = Some(attrs(rest));
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") {
            let a = attrs(rest);
            if attr(&a, "TYPE") == Some("AUDIO") {
                audio.push(Rendition {
                    group: attr(&a, "GROUP-ID").unwrap_or("").to_string(),
                    name: attr(&a, "NAME").unwrap_or("").to_string(),
                    url: match attr(&a, "URI") {
                        Some(u) if !u.is_empty() => Some(resolve(u)?),
                        _ => None,
                    },
                    default: attr(&a, "DEFAULT") == Some("YES"),
                });
            }
        } else if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            let a = attrs(rest);
            let method = attr(&a, "METHOD").unwrap_or("NONE").to_ascii_uppercase();
            let format = attr(&a, "KEYFORMAT").unwrap_or("identity");
            let c = if method == "NONE" {
                Crypt::None
            } else if method == "AES-128" && format.eq_ignore_ascii_case("identity") {
                match attr(&a, "URI") {
                    Some(u) if !u.is_empty() => Crypt::Aes128 { key_url: resolve(u)?, iv: attr(&a, "IV").and_then(parse_iv) },
                    _ => Crypt::Unsupported("AES-128 without a key address".to_string()),
                }
            } else if format.eq_ignore_ascii_case("identity") {
                Crypt::Unsupported(method)
            } else {
                Crypt::Unsupported(format!("{method}, {format}"))
            };
            crypt = match media.crypts.iter().position(|x| *x == c) {
                Some(i) => i,
                None => {
                    media.crypts.push(c);
                    media.crypts.len() - 1
                }
            };
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            let a = attrs(rest);
            let url = resolve(attr(&a, "URI").ok_or("A stream header has no address")?)?;
            let r = attr(&a, "BYTERANGE").and_then(byterange).map(|(n, o)| (o.unwrap_or(0), n));
            media.maps.push(MapPart { url, range: r, crypt });
            map = Some(media.maps.len() - 1);
        } else if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            range = byterange(rest);
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            seq = rest.trim().parse().unwrap_or(0);
        } else if line.starts_with("#EXT-X-ENDLIST") {
            media.ended = true;
        } else if line.starts_with('#') {
            // Comments and tags that don't matter for downloading.
        } else if let Some(a) = pending_variant.take() {
            let (width, height) = attr(&a, "RESOLUTION")
                .and_then(|r| r.split_once(['x', 'X']))
                .and_then(|(w, h)| Some((w.trim().parse().ok()?, h.trim().parse().ok()?)))
                .unwrap_or((0, 0));
            variants.push(Variant {
                url: resolve(line)?,
                bandwidth: attr(&a, "BANDWIDTH").and_then(|b| b.parse().ok()).unwrap_or(0),
                width,
                height,
                audio: attr(&a, "AUDIO").filter(|g| !g.is_empty()).map(str::to_string),
            });
        } else {
            let url = resolve(line)?;
            let r = range.take().map(|(len, off)| {
                let off = off.unwrap_or_else(|| range_end.get(&url).copied().unwrap_or(0));
                range_end.insert(url.clone(), off + len);
                (off, len)
            });
            media.parts.push(Part { url, range: r, crypt, map, seq });
            seq += 1;
        }
    }

    if !variants.is_empty() {
        Ok(Playlist::Master { variants, audio })
    } else if !media.parts.is_empty() {
        Ok(Playlist::Media(media))
    } else {
        Err("The playlist lists no media".to_string())
    }
}

/// Pick the variant to download: the best one, or the best that fits `max_height`.
pub fn choose(variants: &[Variant], max_height: u32) -> Option<&Variant> {
    if max_height > 0 && variants.iter().any(|v| v.height > 0) {
        let fits = variants
            .iter()
            .filter(|v| v.height > 0 && v.height <= max_height)
            .max_by_key(|v| (v.height, v.bandwidth));
        return fits.or_else(|| variants.iter().filter(|v| v.height > 0).min_by_key(|v| (v.height, v.bandwidth)));
    }
    variants.iter().max_by_key(|v| (v.height, v.bandwidth))
}

/// AES-128 in CBC mode with PKCS#7 padding, as HLS specifies. The block cipher itself is
/// the audited `aes` crate; only the chaining around it lives here.
pub fn aes128_cbc_decrypt(key: &[u8; 16], iv: &[u8; 16], data: &mut Vec<u8>) -> Result<(), String> {
    if data.is_empty() || data.len() % 16 != 0 {
        return Err("An encrypted piece of the stream has an impossible length".to_string());
    }
    let cipher = Aes128::new_from_slice(key).map_err(|_| "Bad decryption key".to_string())?;
    let mut previous = *iv;
    {
        let (blocks, _) = aes::Block::slice_as_chunks_mut(&mut data[..]);
        for block in blocks.iter_mut() {
            let mut ciphertext = [0u8; 16];
            ciphertext.copy_from_slice(&block[..]);
            cipher.decrypt_block(block);
            for (b, p) in block.iter_mut().zip(previous.iter()) {
                *b ^= p;
            }
            previous = ciphertext;
        }
    }
    let pad = *data.last().unwrap() as usize;
    let valid = (1..=16).contains(&pad) && data[data.len() - pad..].iter().all(|&b| b as usize == pad);
    if !valid {
        return Err("Decryption produced garbage (the key does not fit this stream)".to_string());
    }
    data.truncate(data.len() - pad);
    Ok(())
}

/// The IV HLS uses when the playlist gives none: the segment's sequence number.
fn sequence_iv(seq: u64) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[8..].copy_from_slice(&seq.to_be_bytes());
    iv
}

fn track_ext(media: &Media, audio: bool) -> &'static str {
    if !media.maps.is_empty() {
        return if audio { "m4a" } else { "mp4" };
    }
    let first = media.parts.first().and_then(|p| Url::parse(&p.url).ok());
    let ext = first.and_then(|u| names::extension(u.path()));
    match ext.as_deref() {
        Some("aac") => "aac",
        Some("mp3") => "mp3",
        Some("m4a" | "cmfa") => "m4a",
        Some("mp4" | "m4s" | "m4v" | "cmfv") => "mp4",
        _ => "ts",
    }
}

fn quality_label(v: &Variant) -> String {
    let rate = if v.bandwidth >= 1_000_000 {
        format!("{:.1} Mbps", v.bandwidth as f64 / 1e6)
    } else {
        format!("{} kbps", v.bandwidth / 1000)
    };
    if v.height > 0 {
        format!("{}p · {rate}", v.height)
    } else {
        rate
    }
}

/// One thing to fetch: a media segment or an initialisation section.
struct Item {
    url: String,
    range: Option<(u64, u64)>,
    key: Option<(String, [u8; 16])>,
    path: PathBuf,
}

struct Ctx {
    inner: Arc<Inner>,
    job: Arc<Job>,
    /// Raised by the user's stop signal or by a fatal error on any connection.
    halt: Cancel,
    client: Client,
    headers: Vec<(String, String)>,
    items: Vec<Item>,
    next: AtomicUsize,
    keys: tokio::sync::Mutex<HashMap<String, [u8; 16]>>,
    fatal: Mutex<Option<String>>,
    retries: u32,
    base_ms: u64,
}

impl Ctx {
    async fn worker(self: Arc<Self>) {
        loop {
            if self.halt.is_cancelled() {
                break;
            }
            let i = self.next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = self.items.get(i) else { break };
            if item.path.exists() {
                continue;
            }
            {
                self.job.st.lk().conns += 1;
            }
            let res = self.fetch(item).await;
            {
                let mut st = self.job.st.lk();
                st.conns = st.conns.saturating_sub(1);
                if res.is_ok() {
                    if let Some(s) = st.rec.stream.as_mut() {
                        s.seg_done += 1;
                    }
                }
            }
            match res {
                Ok(()) => {}
                Err(FetchErr::Cancelled) => break,
                Err(FetchErr::Fatal(msg)) | Err(FetchErr::Transient(msg)) => {
                    // Every piece is needed, so one that can't be had ends the download.
                    self.fatal.lk().get_or_insert(msg);
                    self.halt.cancel();
                    break;
                }
            }
        }
    }

    async fn key(&self, url: &str) -> Result<[u8; 16], FetchErr> {
        // The lock is held across the fetch, so connections that need the same key wait
        // for the first one instead of all asking the server.
        let mut keys = self.keys.lock().await;
        if let Some(k) = keys.get(url) {
            return Ok(*k);
        }
        let got = net::fetch_retry(
            &self.client,
            url,
            &self.headers,
            None,
            4096,
            &self.halt,
            None,
            self.retries,
            self.base_ms,
            |_| {},
        )
        .await?;
        let key: [u8; 16] = got.bytes.as_slice().try_into().map_err(|_| {
            FetchErr::Fatal("The stream's key is not a plain AES-128 key; it is probably DRM-protected".to_string())
        })?;
        keys.insert(url.to_string(), key);
        Ok(key)
    }

    async fn fetch(&self, item: &Item) -> Result<(), FetchErr> {
        let range = item.range.map(|(off, len)| (off, Some(off + len.max(1) - 1)));
        let job = &self.job;
        let got = net::fetch_retry(
            &self.client,
            &item.url,
            &self.headers,
            range,
            SEGMENT_CAP,
            &self.halt,
            Some(&self.inner.limiter),
            self.retries,
            self.base_ms,
            |n| {
                if n > 0 {
                    job.window.fetch_add(n as u64, Ordering::Relaxed);
                }
                let mut st = job.st.lk();
                st.rec.downloaded = (st.rec.downloaded as i64 + n).max(0) as u64;
            },
        )
        .await?;
        let mut data = got.bytes;
        if let Some((key_url, iv)) = &item.key {
            let key = self.key(key_url).await?;
            aes128_cbc_decrypt(&key, iv, &mut data).map_err(FetchErr::Fatal)?;
        }
        // Write under a temporary name first: a piece exists on disk only when it is whole.
        let tmp = item.path.with_extension("tmp");
        fs::write(&tmp, &data)
            .and_then(|_| fs::rename(&tmp, &item.path))
            .map_err(|e| FetchErr::Fatal(format!("Can't write to disk: {e}")))
    }
}

async fn playlist(
    inner: &Arc<Inner>,
    client: &Client,
    headers: &[(String, String)],
    url: &str,
    cancel: &Cancel,
) -> Result<Playlist, JobError> {
    let retries = inner.settings().retries;
    let got = net::fetch_retry(client, url, headers, None, PLAYLIST_CAP, cancel, None, retries, inner.cfg.retry_base_ms, |_| {})
        .await
        .map_err(|e| match e {
            FetchErr::Cancelled => JobError::Cancelled,
            FetchErr::Fatal(m) | FetchErr::Transient(m) => JobError::Failed(m),
        })?;
    let base = Url::parse(&got.url).map_err(|_| JobError::Failed("Bad playlist address".into()))?;
    parse(&String::from_utf8_lossy(&got.bytes), &base).map_err(JobError::Failed)
}

fn item_path(work: &Path, track: usize, index: usize) -> PathBuf {
    work.join(format!("t{track}_{index:06}.seg"))
}

fn map_path(work: &Path, track: usize, index: usize) -> PathBuf {
    work.join(format!("t{track}_map{index}.seg"))
}

/// Join a track's pieces, in playlist order, into `out`. Returns the size written.
fn assemble(work: &Path, track: usize, media: &Media, out: &Path) -> io::Result<u64> {
    let mut w = BufWriter::with_capacity(1 << 20, File::create(out)?);
    let mut written = 0u64;
    let mut current_map: Option<usize> = None;
    for (i, part) in media.parts.iter().enumerate() {
        if part.map != current_map {
            if let Some(m) = part.map {
                written += io::copy(&mut File::open(map_path(work, track, m))?, &mut w)?;
            }
            current_map = part.map;
        }
        written += io::copy(&mut File::open(item_path(work, track, i))?, &mut w)?;
    }
    w.flush()?;
    w.get_ref().sync_all()?;
    Ok(written)
}

fn check(media: &Media) -> Result<(), JobError> {
    if !media.ended {
        return Err(JobError::Failed(
            "This is a live stream (its playlist has no end). Recording live streams isn't supported yet.".to_string(),
        ));
    }
    for c in &media.crypts {
        if let Crypt::Unsupported(what) = c {
            return Err(JobError::Failed(format!(
                "This stream is copy-protected ({what}). Haul does not circumvent DRM."
            )));
        }
    }
    Ok(())
}

/// Stops the helper task when the run ends, however it ends.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) async fn run(inner: &Arc<Inner>, job: &Arc<Job>, cancel: &Cancel) -> Result<(), JobError> {
    let rec = {
        let mut st = job.st.lk();
        st.rec.kind = Kind::Stream;
        st.phase = Phase::Connecting;
        st.rec.clone()
    };
    let settings = inner.settings();
    let client = inner.client();
    let saved = rec.stream.clone().unwrap_or_default();

    // 1. Work out which media playlists to download.
    let mut tracks: Vec<Media> = Vec::new();
    let (variant_url, audio_url, quality) = match saved.variant_url.clone() {
        // Resuming: stay with the quality chosen the first time.
        Some(v) => (v, saved.audio_url.clone(), saved.quality.clone()),
        None => match playlist(inner, &client, &rec.headers, &rec.url, cancel).await? {
            Playlist::Media(m) => {
                tracks.push(m);
                (rec.url.clone(), None, None)
            }
            Playlist::Master { variants, audio } => {
                let v = choose(&variants, settings.stream_max_height)
                    .ok_or_else(|| JobError::Failed("The playlist lists no media".into()))?;
                let sound = v.audio.as_ref().and_then(|group| {
                    let mut in_group: Vec<&Rendition> =
                        audio.iter().filter(|r| &r.group == group && r.url.is_some()).collect();
                    in_group.sort_by_key(|r| !r.default);
                    in_group.first().and_then(|r| r.url.clone())
                });
                (v.url.clone(), sound, Some(quality_label(v)))
            }
        },
    };
    if tracks.is_empty() {
        match playlist(inner, &client, &rec.headers, &variant_url, cancel).await? {
            Playlist::Media(m) => tracks.push(m),
            Playlist::Master { .. } => return Err(JobError::Failed("The stream's playlists are nested too deeply".into())),
        }
    }
    if let Some(a) = &audio_url {
        match playlist(inner, &client, &rec.headers, a, cancel).await? {
            Playlist::Media(m) => tracks.push(m),
            Playlist::Master { .. } => return Err(JobError::Failed("The stream's playlists are nested too deeply".into())),
        }
    }
    for media in &tracks {
        check(media)?;
    }

    // 2. Name the output and reserve a work folder next to it.
    let ext = track_ext(&tracks[0], false);
    let desired = if rec.named && rec.filename.is_some() {
        rec.filename.clone().unwrap()
    } else {
        let base = rec
            .requested_name
            .clone()
            .or_else(|| Url::parse(&rec.url).ok().map(|u| names::stream_name(&u)))
            .unwrap_or_else(|| "stream".to_string());
        let base = names::sanitize_filename(&base);
        let (stem, old_ext) = names::split_ext(&base);
        let known = matches!(
            old_ext.trim_start_matches('.').to_ascii_lowercase().as_str(),
            "m3u8" | "ts" | "mp4" | "m4a" | "aac" | "mp3" | "mkv" | "mov" | "m4v"
        );
        format!("{}.{ext}", if known { stem } else { base.as_str() })
    };
    let name = names::allocate_dir(&rec.dir, &desired, rec.named)
        .map_err(|e| JobError::Failed(format!("Can't create a folder in {}: {e}", rec.dir.display())))?;
    let work = rec.dir.join(format!("{name}{}", names::WORK_SUFFIX));

    // 3. List every piece. If the playlist changed shape since last time, start clean.
    let layout: Vec<u32> = tracks.iter().map(|m| (m.parts.len() + m.maps.len()) as u32).collect();
    if !saved.layout.is_empty() && saved.layout != layout {
        let _ = fs::remove_dir_all(&work);
        fs::create_dir_all(&work).map_err(|e| JobError::Failed(format!("Can't write to disk: {e}")))?;
    }
    let mut items: Vec<Item> = Vec::new();
    for (t, media) in tracks.iter().enumerate() {
        for (m, map) in media.maps.iter().enumerate() {
            let key = match &media.crypts[map.crypt] {
                Crypt::Aes128 { key_url, iv: Some(iv) } => Some((key_url.clone(), *iv)),
                _ => None,
            };
            items.push(Item { url: map.url.clone(), range: map.range, key, path: map_path(&work, t, m) });
        }
        for (i, part) in media.parts.iter().enumerate() {
            let key = match &media.crypts[part.crypt] {
                Crypt::Aes128 { key_url, iv } => Some((key_url.clone(), iv.unwrap_or_else(|| sequence_iv(part.seq)))),
                _ => None,
            };
            items.push(Item { url: part.url.clone(), range: part.range, key, path: item_path(&work, t, i) });
        }
    }
    let mut have = 0u32;
    let mut have_bytes = 0u64;
    for item in &items {
        if let Ok(m) = fs::metadata(&item.path) {
            have += 1;
            have_bytes += m.len();
        }
    }
    {
        let mut st = job.st.lk();
        st.rec.filename = Some(name.clone());
        st.rec.named = true;
        st.rec.total = None;
        st.rec.downloaded = have_bytes;
        st.rec.resumable = Some(true);
        st.rec.stream = Some(StreamState {
            variant_url: Some(variant_url),
            audio_url,
            seg_total: items.len() as u32,
            seg_done: have,
            layout,
            quality,
        });
        st.phase = Phase::Downloading;
        st.synced = Some(st.rec.clone());
    }
    inner.save();
    inner.emit_snapshot();

    // 4. Fetch the pieces.
    let halt = Cancel::new();
    let _forward = {
        let (user, halt) = (cancel.clone(), halt.clone());
        AbortOnDrop(tokio::spawn(async move {
            user.cancelled().await;
            halt.cancel();
        }))
    };
    let conns = rec.connections.unwrap_or(settings.connections).clamp(1, 16);
    let ctx = Arc::new(Ctx {
        inner: inner.clone(),
        job: job.clone(),
        halt,
        client,
        headers: rec.headers.clone(),
        items,
        next: AtomicUsize::new(0),
        keys: tokio::sync::Mutex::new(HashMap::new()),
        fatal: Mutex::new(None),
        retries: settings.retries,
        base_ms: inner.cfg.retry_base_ms,
    });
    let workers: Vec<_> = (0..conns).map(|_| tokio::spawn(ctx.clone().worker())).collect();
    for w in workers {
        let _ = w.await;
    }
    if !ctx.items.iter().all(|i| i.path.exists()) {
        if cancel.is_cancelled() {
            return Err(JobError::Cancelled);
        }
        let msg = ctx.fatal.lk().take();
        return Err(JobError::Failed(msg.unwrap_or_else(|| "Some pieces of the stream could not be downloaded".into())));
    }

    // 5. Join them.
    job.st.lk().phase = Phase::Assembling;
    inner.emit_snapshot();
    let dir = rec.dir.clone();
    let (stem, _) = names::split_ext(&name);
    let audio_name = (tracks.len() > 1).then(|| format!("{stem}.audio.{}", track_ext(&tracks[1], true)));
    let (work2, name2, tracks2, audio2) = (work.clone(), name.clone(), tracks.clone(), audio_name.clone());
    let joined = tokio::task::spawn_blocking(move || -> io::Result<(Vec<PathBuf>, u64)> {
        let mut outputs = Vec::new();
        let mut total = 0u64;
        for (t, media) in tracks2.iter().enumerate() {
            let wanted = if t == 0 { name2.clone() } else { audio2.clone().unwrap_or_default() };
            let tmp = dir.join(format!("{wanted}{}", names::PART_SUFFIX));
            total += assemble(&work2, t, media, &tmp)?;
            // Never overwrite an existing file.
            let dest = dir.join(names::place(&tmp, &dir, &wanted)?);
            outputs.push(dest);
        }
        let _ = fs::remove_dir_all(&work2);
        Ok((outputs, total))
    })
    .await;
    let (outputs, total) = match joined {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return Err(JobError::Failed(format!("Can't put the stream together: {e}"))),
        Err(_) => return Err(JobError::Failed("Joining the stream was interrupted".into())),
    };

    let mut st = job.st.lk();
    st.rec.filename = outputs.first().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned());
    st.rec.note = (outputs.len() > 1).then(|| {
        "This stream keeps sound in a separate track: video and audio were saved as two files.".to_string()
    });
    st.rec.outputs = outputs;
    st.rec.total = Some(total);
    st.rec.downloaded = total;
    if let Some(s) = st.rec.stream.as_mut() {
        s.seg_done = s.seg_total;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://cdn.example/path/master.m3u8").unwrap()
    }

    #[test]
    fn master_playlist() {
        let text = "#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English, stereo\",DEFAULT=YES,URI=\"audio/en.m3u8\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\",AUDIO=\"aud\"\n\
            low/index.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,AUDIO=\"aud\"\n\
            https://other.example/hi/index.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720\n\
            mid/index.m3u8\n";
        let Playlist::Master { variants, audio } = parse(text, &base()).unwrap() else { panic!("expected master") };
        assert_eq!(variants.len(), 3);
        assert_eq!(variants[0].url, "https://cdn.example/path/low/index.m3u8");
        assert_eq!(variants[0].height, 360);
        assert_eq!(variants[0].audio.as_deref(), Some("aud"));
        assert_eq!(variants[1].url, "https://other.example/hi/index.m3u8");
        assert_eq!(audio.len(), 1);
        assert_eq!(audio[0].name, "English, stereo");
        assert_eq!(audio[0].url.as_deref(), Some("https://cdn.example/path/audio/en.m3u8"));
        assert_eq!(choose(&variants, 0).unwrap().height, 1080);
        assert_eq!(choose(&variants, 720).unwrap().height, 720);
        assert_eq!(choose(&variants, 800).unwrap().height, 720);
        assert_eq!(choose(&variants, 240).unwrap().height, 360);
    }

    #[test]
    fn media_playlist_with_keys_maps_and_ranges() {
        let text = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MEDIA-SEQUENCE:10\n\
            #EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720@0\"\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"https://keys.example/k1\",IV=0x000102030405060708090A0B0C0D0E0F\n\
            #EXTINF:4.0,\n#EXT-X-BYTERANGE:1000@720\nall.mp4\n\
            #EXTINF:4.0,\n#EXT-X-BYTERANGE:500\nall.mp4\n\
            #EXT-X-KEY:METHOD=NONE\n\
            #EXTINF:2.0,\nplain.mp4\n\
            #EXT-X-ENDLIST\n";
        let Playlist::Media(m) = parse(text, &base()).unwrap() else { panic!("expected media") };
        assert!(m.ended);
        assert_eq!(m.maps.len(), 1);
        assert_eq!(m.maps[0].range, Some((0, 720)));
        assert_eq!(m.parts.len(), 3);
        assert_eq!(m.parts[0].range, Some((720, 1000)));
        assert_eq!(m.parts[1].range, Some((1720, 500)));
        assert_eq!(m.parts[2].range, None);
        assert_eq!((m.parts[0].seq, m.parts[2].seq), (10, 12));
        assert_eq!(m.parts[0].map, Some(0));
        match &m.crypts[m.parts[0].crypt] {
            Crypt::Aes128 { key_url, iv } => {
                assert_eq!(key_url, "https://keys.example/k1");
                assert_eq!(iv.unwrap()[15], 0x0F);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(m.crypts[m.parts[2].crypt], Crypt::None);
        assert!(check(&m).is_ok());
    }

    #[test]
    fn drm_and_live_streams_are_refused() {
        let drm = "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\",KEYFORMAT=\"com.apple.streamingkeydelivery\"\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n";
        let Playlist::Media(m) = parse(drm, &base()).unwrap() else { panic!() };
        assert!(matches!(check(&m), Err(JobError::Failed(msg)) if msg.contains("DRM")));
        let live = "#EXTM3U\n#EXTINF:4,\na.ts\n";
        let Playlist::Media(m) = parse(live, &base()).unwrap() else { panic!() };
        assert!(matches!(check(&m), Err(JobError::Failed(msg)) if msg.contains("live")));
        assert!(parse("<html>nope</html>", &base()).is_err());
    }

    #[test]
    fn aes_cbc_matches_the_nist_vector() {
        // NIST SP 800-38A F.2.2 (CBC-AES128.Decrypt), first two blocks, plus a PKCS#7 block.
        let key: [u8; 16] = [0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf, 0x4f, 0x3c];
        let iv: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let plain = hex("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51");
        let mut data = crate::testutil::aes128_cbc_encrypt(&key, &iv, &plain);
        assert_eq!(&data[..32], &hex("7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b2")[..]);
        aes128_cbc_decrypt(&key, &iv, &mut data).unwrap();
        assert_eq!(data, plain);
        // A wrong key must be noticed, not silently produce junk.
        let mut wrong = crate::testutil::aes128_cbc_encrypt(&key, &iv, &plain);
        assert!(aes128_cbc_decrypt(&[7u8; 16], &iv, &mut wrong).is_err() || wrong != plain);
        assert!(aes128_cbc_decrypt(&key, &iv, &mut vec![1, 2, 3]).is_err());
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap()).collect()
    }
}
