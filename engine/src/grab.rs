//! The link grabber: find downloadable links in pasted text or on a web page.
//!
//! Pages are read as text and scanned with a small tolerant tokenizer of our own. Nothing
//! from the page is ever executed or rendered.

use crate::names;
use crate::net;
use reqwest::Client;
use serde::Serialize;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

/// Most of a page we will read while looking for links.
const PAGE_CAP: usize = 8 << 20;

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct GrabbedLink {
    pub url: String,
    /// File name suggested by the address.
    pub name: String,
    pub ext: Option<String>,
    /// video, audio, image, archive, document, program, stream, page or other.
    pub category: &'static str,
    /// The page the link was found on; sent as Referer when downloading.
    pub referer: Option<String>,
    pub page_title: Option<String>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct PageResult {
    pub url: String,
    pub title: Option<String>,
    pub error: Option<String>,
    pub found: usize,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct GrabResult {
    pub pages: Vec<PageResult>,
    pub links: Vec<GrabbedLink>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct LinkInfo {
    pub url: String,
    pub size: Option<u64>,
    pub resumable: bool,
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub error: Option<String>,
}

fn ends_url(c: char) -> bool {
    c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '<' | '>' | '`' | '\\' | '{' | '}' | '|' | '^')
}

/// Punctuation that belongs to the sentence around a link, not to the link.
fn trim_trailing(mut s: &str) -> &str {
    loop {
        let before = s.len();
        s = s.trim_end_matches(['.', ',', ';', ':', '!', '?', '*', '~']);
        for (open, close) in [('(', ')'), ('[', ']')] {
            if s.ends_with(close) && s.matches(close).count() > s.matches(open).count() {
                s = &s[..s.len() - 1];
            }
        }
        if s.len() == before {
            return s;
        }
    }
}

fn normalize(u: &Url) -> Option<String> {
    if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none() {
        return None;
    }
    let mut u = u.clone();
    u.set_fragment(None);
    Some(u.to_string())
}

/// Every http(s) address in a piece of text, in order, without duplicates.
pub fn urls_in_text(text: &str) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut i = 0;
    while i < lower.len() {
        let rest = &lower[i..];
        let Some(off) = [rest.find("http://"), rest.find("https://")].into_iter().flatten().min() else {
            break;
        };
        let start = i + off;
        let mut end = start;
        for (j, c) in text[start..].char_indices() {
            if ends_url(c) {
                break;
            }
            end = start + j + c.len_utf8();
        }
        let candidate = trim_trailing(&text[start..end]);
        if let Some(u) = Url::parse(candidate).ok().and_then(|u| normalize(&u)) {
            if seen.insert(u.clone()) {
                out.push(u);
            }
        }
        i = end.max(start + 7);
    }
    out
}

/// Like [`urls_in_text`], but also accepts addresses typed without `https://`.
pub fn urls_from_input(text: &str) -> Vec<String> {
    let found = urls_in_text(text);
    if !found.is_empty() {
        return found;
    }
    let mut out = Vec::new();
    for token in text.split_whitespace() {
        let token = trim_trailing(token);
        let host = token.split(['/', '?', '#']).next().unwrap_or("");
        let plausible = host.contains('.')
            && !host.starts_with('.')
            && !host.ends_with('.')
            && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'));
        if plausible {
            if let Some(u) = Url::parse(&format!("https://{token}")).ok().and_then(|u| normalize(&u)) {
                if !out.contains(&u) {
                    out.push(u);
                }
            }
        }
    }
    out
}

fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let semi = rest.as_bytes().iter().take(12).position(|&b| b == b';');
        let decoded = semi.and_then(|end| {
            let name = &rest[1..end];
            let c = match name {
                "amp" => Some('&'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "nbsp" => Some(' '),
                _ => {
                    let code = if let Some(hex) = name.strip_prefix("#x").or_else(|| name.strip_prefix("#X")) {
                        u32::from_str_radix(hex, 16).ok()
                    } else if let Some(dec) = name.strip_prefix('#') {
                        dec.parse().ok()
                    } else {
                        None
                    };
                    code.and_then(char::from_u32)
                }
            };
            c.map(|c| (c, end + 1))
        });
        match decoded {
            Some((c, used)) => {
                out.push(c);
                rest = &rest[used..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return None;
    }
    (0..=h.len() - n.len()).find(|&i| h[i..i + n.len()].eq_ignore_ascii_case(n))
}

/// Parse a tag's attributes starting at byte `j`; returns them and the index after `>`.
fn parse_attrs(html: &str, mut j: usize) -> (Vec<(String, String)>, usize) {
    let b = html.as_bytes();
    let mut attrs = Vec::new();
    loop {
        while j < b.len() && (b[j].is_ascii_whitespace() || b[j] == b'/') {
            j += 1;
        }
        if j >= b.len() {
            return (attrs, b.len());
        }
        if b[j] == b'>' {
            return (attrs, j + 1);
        }
        let name_start = j;
        while j < b.len() && !b[j].is_ascii_whitespace() && !matches!(b[j], b'=' | b'>' | b'/') {
            j += 1;
        }
        if j == name_start {
            j += 1;
            continue;
        }
        let name = html[name_start..j].to_ascii_lowercase();
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        let mut value = "";
        if j < b.len() && b[j] == b'=' {
            j += 1;
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < b.len() && (b[j] == b'"' || b[j] == b'\'') {
                let quote = b[j];
                j += 1;
                let start = j;
                while j < b.len() && b[j] != quote {
                    j += 1;
                }
                value = &html[start..j];
                if j < b.len() {
                    j += 1;
                }
            } else {
                let start = j;
                while j < b.len() && !b[j].is_ascii_whitespace() && b[j] != b'>' {
                    j += 1;
                }
                value = &html[start..j];
            }
        }
        if attrs.len() < 64 {
            attrs.push((name, decode_entities(value)));
        }
    }
}

/// One HTML tag with its attributes.
pub(crate) struct Tag {
    pub name: String,
    pub closing: bool,
    pub attrs: Vec<(String, String)>,
    /// Byte index just after the tag.
    pub end: usize,
}

impl Tag {
    pub fn attr(&self, key: &str) -> Option<&str> {
        self.attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
}

/// Every tag of a page in order. Comments and the bodies of scripts and styles are skipped.
pub(crate) fn tags(html: &str) -> Vec<Tag> {
    let b = html.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() && out.len() < 50_000 {
        if b[i] != b'<' {
            i += 1;
            continue;
        }
        if html[i..].starts_with("<!--") {
            i = html[i + 4..].find("-->").map(|p| i + 4 + p + 3).unwrap_or(b.len());
            continue;
        }
        let mut j = i + 1;
        let closing = j < b.len() && b[j] == b'/';
        if closing {
            j += 1;
        }
        let name_start = j;
        while j < b.len() && b[j].is_ascii_alphanumeric() {
            j += 1;
        }
        if j == name_start {
            i += 1;
            continue;
        }
        let name = html[name_start..j].to_ascii_lowercase();
        let (attrs, end) = parse_attrs(html, j);
        i = end;
        if !closing && (name == "script" || name == "style") {
            let close = format!("</{name}");
            i += find_ci(&html[i..], &close).unwrap_or(b.len() - i);
        }
        out.push(Tag { name, closing, attrs, end });
    }
    out
}

/// The page title and every address the page links to or embeds, resolved against `base`.
pub fn links_in_html(html: &str, base: &Url) -> (Option<String>, Vec<String>) {
    let b = html.as_bytes();
    let mut base = base.clone();
    let mut title: Option<String> = None;
    let mut raw: Vec<String> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'<' {
            i += 1;
            continue;
        }
        if html[i..].starts_with("<!--") {
            i = html[i + 4..].find("-->").map(|p| i + 4 + p + 3).unwrap_or(b.len());
            continue;
        }
        let mut j = i + 1;
        let closing = j < b.len() && b[j] == b'/';
        if closing {
            j += 1;
        }
        let name_start = j;
        while j < b.len() && b[j].is_ascii_alphanumeric() {
            j += 1;
        }
        if j == name_start {
            i += 1;
            continue;
        }
        let name = html[name_start..j].to_ascii_lowercase();
        let (attrs, end) = parse_attrs(html, j);
        i = end;
        if closing {
            continue;
        }
        for (key, value) in &attrs {
            let value = value.trim();
            if value.is_empty() {
                continue;
            }
            match key.as_str() {
                "href" if name == "base" => {
                    if let Ok(u) = base.join(value) {
                        base = u;
                    }
                }
                "href" | "src" | "data-src" | "data-href" | "data-url" | "data-file" | "data-video"
                | "data-original" | "poster" => raw.push(value.to_string()),
                "srcset" | "data-srcset" => {
                    for candidate in value.split(',') {
                        if let Some(u) = candidate.split_whitespace().next() {
                            raw.push(u.to_string());
                        }
                    }
                }
                "content" if name == "meta" && (value.starts_with("http://") || value.starts_with("https://")) => {
                    raw.push(value.to_string())
                }
                _ => {}
            }
        }
        match name.as_str() {
            "title" if title.is_none() => {
                let close = find_ci(&html[i..], "</title").unwrap_or(0);
                let text = decode_entities(&html[i..i + close]);
                let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                if !text.is_empty() {
                    title = Some(text.chars().take(200).collect());
                }
                i += close;
            }
            // Script and style bodies are not markup; skip them here (plain addresses
            // inside them are still picked up by the text scan below).
            "script" | "style" => {
                let close = format!("</{name}");
                i += find_ci(&html[i..], &close).unwrap_or(b.len() - i);
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for r in raw {
        let lower = r.to_ascii_lowercase();
        if lower.starts_with('#') || ["javascript:", "mailto:", "data:", "tel:", "blob:", "about:"].iter().any(|p| lower.starts_with(p)) {
            continue;
        }
        if let Some(u) = base.join(&r).ok().and_then(|u| normalize(&u)) {
            if seen.insert(u.clone()) {
                out.push(u);
            }
        }
    }
    // Addresses that appear as plain text or inside scripts/JSON, if they look like files.
    let unescaped = html.replace("\\/", "/").replace("\\u0026", "&").replace("\\u002F", "/").replace("&amp;", "&");
    for u in urls_in_text(&unescaped) {
        let file_like = Url::parse(&u)
            .ok()
            .and_then(|p| names::extension(p.path()))
            .map(|e| !matches!(names::category_for_ext(&e), "other" | "page"))
            .unwrap_or(false);
        if file_like && seen.insert(u.clone()) {
            out.push(u);
        }
    }
    (title, out)
}

fn to_link(url: &str, referer: Option<&str>, page_title: Option<&str>) -> GrabbedLink {
    let parsed = Url::parse(url).ok();
    let from_path = parsed.as_ref().and_then(names::filename_from_url);
    let ext = from_path.as_deref().and_then(names::extension);
    let category = match &ext {
        Some(e) => names::category_for_ext(e),
        None => "page",
    };
    let name = from_path
        .map(|n| names::sanitize_filename(&n))
        .unwrap_or_else(|| parsed.as_ref().and_then(|u| u.host_str()).unwrap_or("link").to_string());
    GrabbedLink {
        url: url.to_string(),
        name,
        ext,
        category,
        referer: referer.map(str::to_string),
        page_title: page_title.map(str::to_string),
    }
}

async fn scan_page(client: &Client, url: &str) -> (PageResult, Vec<GrabbedLink>) {
    let mut page = PageResult { url: url.to_string(), ..PageResult::default() };
    let work = async {
        let mut resp = net::get(client, url, &[], None, None)
            .header("accept", "text/html,application/xhtml+xml,*/*;q=0.8")
            .send()
            .await
            .map_err(|e| net::describe(&e))?;
        if !resp.status().is_success() {
            return Err(net::status_message(resp.status()));
        }
        let final_url = resp.url().clone();
        let ctype = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let is_page = ctype.is_empty() || ctype == "text/html" || ctype == "application/xhtml+xml" || ctype == "text/plain";
        if !is_page {
            // Not a page at all: the address itself is the thing to download.
            return Ok((None, vec![to_link(final_url.as_str(), None, None)]));
        }
        let mut body: Vec<u8> = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| net::describe(&e))? {
            let room = PAGE_CAP - body.len();
            body.extend_from_slice(&chunk[..chunk.len().min(room)]);
            if body.len() >= PAGE_CAP {
                break;
            }
        }
        let html = String::from_utf8_lossy(&body);
        let (title, urls) = links_in_html(&html, &final_url);
        let own = normalize(&final_url);
        let links = urls
            .iter()
            .filter(|u| Some(*u) != own.as_ref())
            .map(|u| to_link(u, Some(final_url.as_str()), title.as_deref()))
            .collect();
        Ok::<_, String>((title, links))
    };
    match tokio::time::timeout(Duration::from_secs(45), work).await {
        Ok(Ok((title, links))) => {
            page.title = title;
            page.found = links.len();
            (page, links)
        }
        Ok(Err(e)) => {
            page.error = Some(e);
            (page, Vec::new())
        }
        Err(_) => {
            page.error = Some("The page took too long to load".to_string());
            (page, Vec::new())
        }
    }
}

pub(crate) async fn grab(client: &Client, text: &str, scan: bool, max_pages: usize) -> GrabResult {
    let urls = urls_from_input(text);
    let mut result = GrabResult::default();
    if !scan {
        result.links = urls.iter().map(|u| to_link(u, None, None)).collect();
        return result;
    }
    let tasks: Vec<_> = urls
        .iter()
        .take(max_pages)
        .map(|u| {
            let (client, u) = (client.clone(), u.clone());
            tokio::spawn(async move { scan_page(&client, &u).await })
        })
        .collect();
    let mut seen = HashSet::new();
    for task in tasks {
        if let Ok((page, links)) = task.await {
            result.pages.push(page);
            for link in links {
                if seen.insert(link.url.clone()) {
                    result.links.push(link);
                }
            }
        }
    }
    for skipped in urls.iter().skip(max_pages) {
        result.pages.push(PageResult {
            url: skipped.clone(),
            error: Some(format!("Skipped: at most {max_pages} pages are scanned at once")),
            ..PageResult::default()
        });
    }
    result
}

/// Ask each server for the first byte only, to learn size and name without downloading.
pub(crate) async fn probe_links(client: &Client, links: Vec<(String, Option<String>)>) -> Vec<LinkInfo> {
    let gate = Arc::new(tokio::sync::Semaphore::new(6));
    let tasks: Vec<_> = links
        .into_iter()
        .map(|(url, referer)| {
            let (client, gate) = (client.clone(), gate.clone());
            tokio::spawn(async move {
                let _permit = gate.acquire().await;
                let mut info = LinkInfo { url: url.clone(), ..LinkInfo::default() };
                let headers: Vec<(String, String)> = referer.into_iter().map(|r| ("Referer".to_string(), r)).collect();
                let send = net::get(&client, &url, &headers, Some((0, Some(0))), None).send();
                match tokio::time::timeout(Duration::from_secs(25), send).await {
                    Ok(Ok(resp)) if resp.status().is_success() => {
                        let meta = net::inspect(&resp);
                        info.size = meta.total;
                        info.resumable = meta.resumable;
                        info.filename = meta.filename.map(|n| names::sanitize_filename(&n));
                        info.content_type = meta.content_type;
                    }
                    Ok(Ok(resp)) => info.error = Some(net::status_message(resp.status())),
                    Ok(Err(e)) => info.error = Some(net::describe(&e)),
                    Err(_) => info.error = Some("No answer".to_string()),
                }
                info
            })
        })
        .collect();
    let mut out = Vec::new();
    for task in tasks {
        if let Ok(info) = task.await {
            out.push(info);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_urls_in_plain_text() {
        let text = "Get it here: https://example.com/a/file.zip, or (https://example.com/b_(1).pdf). \
                    Mirror <http://mirror.example/x.iso> and HTTPS://UPPER.example/Y.MP4! Again https://example.com/a/file.zip";
        assert_eq!(
            urls_in_text(text),
            [
                "https://example.com/a/file.zip",
                "https://example.com/b_(1).pdf",
                "http://mirror.example/x.iso",
                "https://upper.example/Y.MP4",
            ]
        );
        assert_eq!(urls_in_text("nothing here, ftp://nope and http:// alone"), Vec::<String>::new());
        assert_eq!(urls_from_input("example.com/file.zip  sub.example.org"), ["https://example.com/file.zip", "https://sub.example.org/"]);
        assert_eq!(urls_from_input("just some words"), Vec::<String>::new());
    }

    #[test]
    fn extracts_links_from_html() {
        let html = r#"<!doctype html><html><head><title> My &amp; Page
            </title><base href="/files/"><meta property="og:video" content="https://cdn.example/v/clip.mp4">
            <script src="app.js">var a = "<a href='ignored.zip'>"; var s = "https:\/\/cdn.example\/hls\/master.m3u8?t=1\u0026u=2";</script>
            <!-- <a href="commented.zip"> --></head><body>
            <a href="one.zip">One</a> <A HREF='two.tar.gz'>Two</A> <a href=three.pdf>Three</a>
            <a href="/abs/four.mkv?x=1&amp;y=2#frag">Four</a> <a href="javascript:void(0)">x</a> <a href="mailto:a@b.c">m</a>
            <img srcset="img/a.jpg 1x, img/b.jpg 2x" src="img/a.jpg"><video poster="p.png"><source src="//media.example/v.webm"></video>
            <a href="page.html">A page</a><a href="../up/">Up</a> text https://plain.example/doc.epub.
            </body></html>"#;
        let base = Url::parse("https://site.example/dir/index.html").unwrap();
        let (title, links) = links_in_html(html, &base);
        assert_eq!(title.as_deref(), Some("My & Page"));
        let has = |u: &str| links.iter().any(|l| l == u);
        assert!(has("https://site.example/files/one.zip"), "{links:#?}");
        assert!(has("https://site.example/files/two.tar.gz"));
        assert!(has("https://site.example/files/three.pdf"));
        assert!(has("https://site.example/abs/four.mkv?x=1&y=2"));
        assert!(has("https://site.example/files/img/b.jpg"));
        assert!(has("https://site.example/files/p.png"));
        assert!(has("https://media.example/v.webm"));
        assert!(has("https://cdn.example/v/clip.mp4"));
        assert!(has("https://cdn.example/hls/master.m3u8?t=1&u=2"));
        assert!(has("https://plain.example/doc.epub"));
        assert!(has("https://site.example/files/page.html"));
        assert!(has("https://site.example/up/"));
        assert!(!links.iter().any(|l| l.contains("ignored") || l.contains("commented") || l.contains("javascript") || l.contains("mailto")));
        assert_eq!(links.iter().filter(|l| l.ends_with("img/a.jpg")).count(), 1);
    }

    #[test]
    fn classifies_links() {
        let l = to_link("https://h.example/dl/My%20Movie.mkv?token=1", Some("https://h.example/"), None);
        assert_eq!((l.name.as_str(), l.category, l.ext.as_deref()), ("My Movie.mkv", "video", Some("mkv")));
        assert_eq!(to_link("https://h.example/watch", None, None).category, "page");
        assert_eq!(to_link("https://h.example/live/index.m3u8", None, None).category, "stream");
        assert_eq!(to_link("https://h.example/", None, None).name, "h.example");
    }

    #[test]
    fn malformed_html_does_not_panic() {
        let base = Url::parse("https://site.example/").unwrap();
        for html in ["<", "<a", "<a href", "<a href=", "<a href=\"x", "<<<>>>", "<a href='é.zip'>é</a><", "<title>", "<script>", "é<é>é", "<!--"] {
            let _ = links_in_html(html, &base);
        }
        assert_eq!(decode_entities("a &amp; b &#x41;&#66; &bogus; & &"), "a & b AB &bogus; & &");
    }
}
