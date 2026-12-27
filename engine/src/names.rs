//! File names: where they come from, making them safe, and reserving them on disk.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;
use url::Url;

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn percent_decode_bytes(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex_val(b[i + 1]), hex_val(b[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

pub fn percent_decode(s: &str) -> String {
    String::from_utf8_lossy(&percent_decode_bytes(s)).into_owned()
}

/// Invisible characters that can disguise a file's real extension (right-to-left overrides etc.).
fn is_deceptive(c: char) -> bool {
    matches!(c,
        '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}')
}

/// Turn any server- or user-supplied name into a single safe path component.
///
/// Directory parts are dropped, so a name can never escape the download folder.
pub fn sanitize_filename(raw: &str) -> String {
    let last = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let mut s: String = last
        .chars()
        .filter(|c| !is_deceptive(*c))
        .map(|c| match c {
            ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    s = s.trim().trim_end_matches(['.', ' ']).to_string();
    // No hidden files, no "." or "..".
    while s.starts_with('.') {
        s.replace_range(0..1, "_");
    }
    // Names Windows reserves for devices.
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        s.insert(0, '_');
    }
    // Keep it comfortably below file-system limits, preserving the extension.
    const MAX: usize = 180;
    if s.len() > MAX {
        let (stem, ext) = split_ext(&s);
        let ext = if ext.len() <= 20 { ext.to_string() } else { String::new() };
        let mut keep = MAX - ext.len();
        while !stem.is_char_boundary(keep) {
            keep -= 1;
        }
        s = format!("{}{}", &stem[..keep], ext);
    }
    if s.is_empty() {
        "download".to_string()
    } else {
        s
    }
}

/// Split into `(stem, ".ext")`; `.tar.gz`-style double extensions stay together.
pub fn split_ext(name: &str) -> (&str, &str) {
    let Some(dot) = name.rfind('.') else {
        return (name, "");
    };
    if dot == 0 || name.len() - dot > 12 || name[dot + 1..].contains(' ') {
        return (name, "");
    }
    let stem = &name[..dot];
    if stem.to_ascii_lowercase().ends_with(".tar") && stem.len() > 4 {
        let d2 = stem.len() - 4;
        return (&name[..d2], &name[d2..]);
    }
    (stem, &name[dot..])
}

/// Lower-cased extension without the dot.
pub fn extension(name: &str) -> Option<String> {
    let dot = name.rfind('.')?;
    let ext = &name[dot + 1..];
    if dot == 0 || ext.is_empty() || ext.len() > 10 || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

/// Which kind of file a name looks like.
pub fn category(name: &str) -> &'static str {
    let Some(ext) = extension(name) else {
        return "other";
    };
    category_for_ext(&ext)
}

pub fn category_for_ext(ext: &str) -> &'static str {
    match ext {
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "wmv" | "flv" | "m4v" | "mpg" | "mpeg" | "ts"
        | "3gp" | "ogv" | "m2ts" => "video",
        "m3u8" => "stream",
        "mp3" | "flac" | "wav" | "aac" | "ogg" | "opus" | "m4a" | "wma" | "aiff" | "alac" => "audio",
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "svg" | "bmp" | "tif" | "tiff" | "avif"
        | "heic" | "ico" | "psd" | "raw" => "image",
        "zip" | "rar" | "7z" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "lz" | "lzma"
        | "cab" => "archive",
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "epub" | "mobi" | "txt"
        | "csv" | "odt" | "ods" | "rtf" | "md" | "djvu" => "document",
        "exe" | "msi" | "dmg" | "pkg" | "deb" | "rpm" | "appimage" | "apk" | "ipa" | "iso"
        | "img" | "bin" | "jar" | "run" | "sh" | "bat" => "program",
        "html" | "htm" | "php" | "asp" | "aspx" | "jsp" | "cgi" | "shtml" | "xhtml" => "page",
        _ => "other",
    }
}

/// Extension to add when the server names no file but tells us its type.
pub fn ext_for_content_type(ct: &str) -> Option<&'static str> {
    let ct = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    Some(match ct.as_str() {
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        "application/gzip" | "application/x-gzip" => "gz",
        "application/x-7z-compressed" => "7z",
        "application/x-tar" => "tar",
        "application/json" => "json",
        "application/xml" | "text/xml" => "xml",
        "application/epub+zip" => "epub",
        "application/x-apple-diskimage" => "dmg",
        "application/vnd.android.package-archive" => "apk",
        "text/html" => "html",
        "text/plain" => "txt",
        "text/csv" => "csv",
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "image/avif" => "avif",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/x-matroska" => "mkv",
        "video/quicktime" => "mov",
        "video/mp2t" => "ts",
        "audio/mpeg" => "mp3",
        "audio/mp4" | "audio/x-m4a" => "m4a",
        "audio/flac" => "flac",
        "audio/ogg" => "ogg",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/aac" => "aac",
        _ => return None,
    })
}

pub fn is_playlist_content_type(ct: &str) -> bool {
    let ct = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    matches!(
        ct.as_str(),
        "application/vnd.apple.mpegurl" | "application/x-mpegurl" | "audio/mpegurl" | "audio/x-mpegurl"
    )
}

pub fn is_playlist_url(url: &str) -> bool {
    Url::parse(url)
        .map(|u| u.path().to_ascii_lowercase().ends_with(".m3u8"))
        .unwrap_or(false)
}

/// The value of `filename*=` / `filename=` in a Content-Disposition header.
pub fn filename_from_content_disposition(value: &str) -> Option<String> {
    let mut star: Option<String> = None;
    let mut plain: Option<String> = None;
    for part in split_params(value) {
        let Some((key, val)) = part.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let val = val.trim();
        if key == "filename*" {
            // charset'language'percent-encoded
            let mut it = val.splitn(3, '\'');
            let charset = it.next().unwrap_or("");
            let _lang = it.next();
            if let Some(enc) = it.next() {
                let bytes = percent_decode_bytes(enc);
                star = Some(if charset.eq_ignore_ascii_case("utf-8") {
                    String::from_utf8_lossy(&bytes).into_owned()
                } else {
                    bytes.iter().map(|&b| b as char).collect()
                });
            }
        } else if key == "filename" {
            let v = unquote(val);
            plain = Some(if v.contains('%') { percent_decode(&v) } else { v });
        }
    }
    star.or(plain).filter(|s| !s.trim().is_empty())
}

fn split_params(v: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for c in v.chars() {
        if escaped {
            cur.push(c);
            escaped = false;
        } else if quoted && c == '\\' {
            cur.push(c);
            escaped = true;
        } else if c == '"' {
            quoted = !quoted;
            cur.push(c);
        } else if c == ';' && !quoted {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    out.push(cur);
    out
}

fn unquote(v: &str) -> String {
    let v = v.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        let inner = &v[1..v.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(n) = chars.next() {
                    out.push(n);
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        v.to_string()
    }
}

/// The last path component of a URL, decoded.
pub fn filename_from_url(url: &Url) -> Option<String> {
    let seg = url.path_segments()?.filter(|s| !s.is_empty()).last()?;
    if url.path().ends_with('/') {
        return None;
    }
    let name = percent_decode(seg);
    if name.trim().is_empty() {
        None
    } else {
        Some(name)
    }
}

/// A readable name for a stream whose playlist is called something generic like `master.m3u8`.
pub fn stream_name(url: &Url) -> String {
    const GENERIC: &[&str] = &[
        "master", "index", "playlist", "prog_index", "chunklist", "manifest", "main", "stream",
        "video", "hls", "output", "media",
    ];
    let segs: Vec<String> = url
        .path_segments()
        .map(|it| it.filter(|s| !s.is_empty()).map(percent_decode).collect())
        .unwrap_or_default();
    for seg in segs.iter().rev() {
        let stem = split_ext(seg).0;
        let lower = stem.to_ascii_lowercase();
        if stem.len() >= 3 && !GENERIC.iter().any(|g| lower == *g || lower.starts_with(&format!("{g}_"))) {
            return stem.to_string();
        }
    }
    url.host_str().unwrap_or("stream").to_string()
}

/// `name`, `name (1)`, `name (2)`, ... keeping the extension in place.
pub fn candidates(name: &str) -> impl Iterator<Item = String> + '_ {
    let (stem, ext) = split_ext(name);
    (0u32..).map(move |i| {
        if i == 0 {
            name.to_string()
        } else {
            format!("{stem} ({i}){ext}")
        }
    })
}

pub const PART_SUFFIX: &str = ".part";
pub const WORK_SUFFIX: &str = ".haulparts";

fn occupied(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

/// Reserve a free name in `dir` by creating its `.part` file.
///
/// Creation is exclusive, so two downloads can never end up writing the same file and an
/// existing file is never overwritten. With `reuse`, a `.part` file left by this same
/// download is taken over (and emptied) instead.
pub fn allocate_file(dir: &Path, desired: &str, reuse: bool) -> io::Result<(String, File)> {
    fs::create_dir_all(dir)?;
    for (i, cand) in candidates(desired).enumerate().take(100_000) {
        let part = dir.join(format!("{cand}{PART_SUFFIX}"));
        if occupied(&dir.join(&cand)) || occupied(&dir.join(format!("{cand}{WORK_SUFFIX}"))) {
            continue;
        }
        if i == 0 && reuse && part.is_file() {
            return OpenOptions::new().write(true).truncate(true).open(&part).map(|f| (cand, f));
        }
        match OpenOptions::new().write(true).create_new(true).open(&part) {
            Ok(f) => return Ok((cand, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("could not find a free file name"))
}

/// Like [`allocate_file`], but reserves a work folder (used by streams).
pub fn allocate_dir(dir: &Path, desired: &str, reuse: bool) -> io::Result<String> {
    fs::create_dir_all(dir)?;
    for (i, cand) in candidates(desired).enumerate().take(100_000) {
        let work = dir.join(format!("{cand}{WORK_SUFFIX}"));
        if occupied(&dir.join(&cand)) || occupied(&dir.join(format!("{cand}{PART_SUFFIX}"))) {
            continue;
        }
        if i == 0 && reuse && work.is_dir() {
            return Ok(cand);
        }
        match fs::create_dir(&work) {
            Ok(()) => return Ok(cand),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("could not find a free file name"))
}

/// Give `from` the first free name among `desired`, `desired (1)`, ... in `dir` and return
/// the name it got. The move cannot replace an existing file even if one appears at the
/// very last moment: it is done by linking the data under the new name (which fails if the
/// name is taken) and then dropping the old name.
pub fn place(from: &Path, dir: &Path, desired: &str) -> io::Result<String> {
    for cand in candidates(desired).take(100_000) {
        let to = dir.join(&cand);
        match fs::hard_link(from, &to) {
            Ok(()) => {
                let _ = fs::remove_file(from);
                return Ok(cand);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                // File systems without hard links (FAT, some network shares): fall back
                // to check-then-rename.
                if occupied(&to) {
                    continue;
                }
                fs::rename(from, &to)?;
                return Ok(cand);
            }
        }
    }
    Err(io::Error::other("could not find a free file name"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizing_keeps_names_inside_the_folder() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename("..\\..\\boot.ini"), "boot.ini");
        assert_eq!(sanitize_filename(".."), "download");
        assert_eq!(sanitize_filename(".bashrc"), "_bashrc");
        assert_eq!(sanitize_filename("a:b*c?.txt"), "a_b_c_.txt");
        assert_eq!(sanitize_filename("   "), "download");
        assert_eq!(sanitize_filename("con.txt"), "_con.txt");
        assert_eq!(sanitize_filename("COM1"), "_COM1");
        assert_eq!(sanitize_filename("report.pdf. . ."), "report.pdf");
        for bad in ["../x", "/abs/path", "a/b\\c", "\0nul"] {
            let s = sanitize_filename(bad);
            assert!(!s.contains('/') && !s.contains('\\') && !s.contains('\0'), "{s}");
        }
    }

    #[test]
    fn sanitizing_removes_extension_spoofing_characters() {
        // "invoice\u{202E}fdp.exe" displays as "invoiceexe.pdf".
        assert_eq!(sanitize_filename("invoice\u{202E}fdp.exe"), "invoicefdp.exe");
    }

    #[test]
    fn long_names_are_cut_but_keep_their_extension() {
        let long = format!("{}.tar.gz", "é".repeat(200));
        let s = sanitize_filename(&long);
        assert!(s.len() <= 180);
        assert!(s.ends_with(".tar.gz"));
    }

    #[test]
    fn content_disposition_variants() {
        let f = filename_from_content_disposition;
        assert_eq!(f("attachment; filename=\"a b.zip\"").as_deref(), Some("a b.zip"));
        assert_eq!(f("attachment; filename=plain.bin").as_deref(), Some("plain.bin"));
        assert_eq!(
            f("attachment; filename=\"fallback.txt\"; filename*=UTF-8''na%C3%AFve%20file.txt").as_deref(),
            Some("naïve file.txt")
        );
        assert_eq!(f("attachment; filename=\"semi;colon.txt\"").as_deref(), Some("semi;colon.txt"));
        assert_eq!(f("attachment; filename=\"quo\\\"te.txt\"").as_deref(), Some("quo\"te.txt"));
        assert_eq!(f("attachment; filename=my%20file.pdf").as_deref(), Some("my file.pdf"));
        assert_eq!(f("inline"), None);
        assert_eq!(f("attachment; filename=\"\""), None);
    }

    #[test]
    fn url_names() {
        let u = |s: &str| Url::parse(s).unwrap();
        assert_eq!(filename_from_url(&u("https://h/a/b/My%20File.zip?x=1")).as_deref(), Some("My File.zip"));
        assert_eq!(filename_from_url(&u("https://h/a/b/")), None);
        assert_eq!(filename_from_url(&u("https://h")), None);
        assert_eq!(stream_name(&u("https://cdn.example/videos/big_buck_bunny/master.m3u8")), "big_buck_bunny");
        assert_eq!(stream_name(&u("https://cdn.example/lecture-4.m3u8")), "lecture-4");
        assert_eq!(stream_name(&u("https://cdn.example/index.m3u8")), "cdn.example");
    }

    #[test]
    fn extensions_and_candidates() {
        assert_eq!(split_ext("a.tar.gz"), ("a", ".tar.gz"));
        assert_eq!(split_ext("photo.JPG"), ("photo", ".JPG"));
        assert_eq!(split_ext("noext"), ("noext", ""));
        assert_eq!(split_ext(".hidden"), (".hidden", ""));
        let c: Vec<String> = candidates("a.tar.gz").take(3).collect();
        assert_eq!(c, ["a.tar.gz", "a (1).tar.gz", "a (2).tar.gz"]);
        assert_eq!(category("Movie.MKV"), "video");
        assert_eq!(category("x.m3u8"), "stream");
        assert_eq!(category("README"), "other");
        assert_eq!(percent_decode("a%2"), "a%2");
        assert_eq!(percent_decode("%41%zz"), "A%zz");
    }

    #[test]
    fn placing_a_file_never_replaces_another() {
        let dir = std::env::temp_dir().join(format!("haul-place-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), b"old").unwrap();
        fs::write(dir.join("a (1).txt"), b"older").unwrap();
        fs::write(dir.join("a.txt.part"), b"new").unwrap();
        assert_eq!(place(&dir.join("a.txt.part"), &dir, "a.txt").unwrap(), "a (2).txt");
        assert_eq!(fs::read(dir.join("a.txt")).unwrap(), b"old");
        assert_eq!(fs::read(dir.join("a (1).txt")).unwrap(), b"older");
        assert_eq!(fs::read(dir.join("a (2).txt")).unwrap(), b"new");
        assert!(!dir.join("a.txt.part").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn allocation_never_reuses_an_existing_name() {
        let dir = std::env::temp_dir().join(format!("haul-names-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("f.bin"), b"existing").unwrap();
        let (n1, _f1) = allocate_file(&dir, "f.bin", false).unwrap();
        assert_eq!(n1, "f (1).bin");
        let (n2, _f2) = allocate_file(&dir, "f.bin", false).unwrap();
        assert_eq!(n2, "f (2).bin");
        // The owner of "f (1).bin" may take its own part file over again.
        let (n3, _f3) = allocate_file(&dir, "f (1).bin", true).unwrap();
        assert_eq!(n3, "f (1).bin");
        assert_eq!(fs::read(dir.join("f.bin")).unwrap(), b"existing");
        let d1 = allocate_dir(&dir, "f.bin", false).unwrap();
        assert_eq!(d1, "f (3).bin");
        fs::remove_dir_all(&dir).unwrap();
    }
}
