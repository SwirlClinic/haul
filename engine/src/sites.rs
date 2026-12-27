//! Hosting sites that give out a file only through their own page: sign-in with the user's
//! account, and turning a file page into the real download link.
//!
//! The rules here are the same as everywhere else in Haul:
//!
//! * Haul does what the site's own page does, in the same order, and nothing more. If the
//!   page says "wait N seconds", Haul waits N seconds.
//! * A captcha is never solved or worked around; the download stops and says why.
//! * A password is used for one sign-in request and then dropped. What is kept is the
//!   session the site hands back, and that is only ever sent to the site itself.

use crate::engine::{Cancel, Inner, Job, JobError, Lk};
use crate::grab::{self, Tag};
use crate::net;
use reqwest::header::{CONTENT_TYPE, COOKIE, LOCATION, REFERER};
use reqwest::Client;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

/// Most of a site page we will read.
const PAGE_CAP: usize = 4 << 20;
/// Longest wait a site may impose before Haul gives up instead of sitting there.
const MAX_WAIT_SECS: u64 = 300;

#[derive(Clone, Debug)]
pub(crate) struct Site {
    pub id: String,
    pub name: String,
    pub base: Url,
}

impl Site {
    /// Whether `url` is on this site (the site's host or a subdomain of it). A session is
    /// never sent anywhere this returns false for, nor over plain http to an https site.
    pub fn owns(&self, url: &str) -> bool {
        let Ok(u) = Url::parse(url) else { return false };
        let (Some(host), Some(base)) = (u.host_str(), self.base.host_str()) else { return false };
        let (host, base) = (host.to_ascii_lowercase(), base.to_ascii_lowercase());
        let same_site = host == base || host.ends_with(&format!(".{base}"));
        same_site && (self.base.scheme() == "http" || u.scheme() == "https")
    }
}

/// The sites Haul knows. `overrides` replaces a site's address (used by tests to point a
/// site at a local stand-in server).
pub(crate) fn known(overrides: &[(String, String)]) -> Vec<Site> {
    let mut sites = vec![Site {
        id: "filekeeper".to_string(),
        name: "FileKeeper".to_string(),
        base: Url::parse("https://filekeeper.net/").expect("valid address"),
    }];
    for (id, base) in overrides {
        if let (Some(site), Ok(url)) = (sites.iter_mut().find(|s| s.id == *id), Url::parse(base)) {
            site.base = url;
        }
    }
    sites
}

fn text_of(html: &str, from: usize, max: usize) -> String {
    let rest = &html[from.min(html.len())..];
    let mut out = String::new();
    let mut in_tag = false;
    for c in rest.chars().take(1200) {
        match c {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    let joined = out.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().take(max).collect()
}

/// What an error box on the page says, if there is one.
fn page_message(html: &str, tags: &[Tag]) -> Option<String> {
    for tag in tags {
        if tag.closing {
            continue;
        }
        let class = tag.attr("class").unwrap_or("").to_ascii_lowercase();
        let is_error = class.split_whitespace().any(|c| c == "err" || c == "error" || c.contains("alert-danger") || c.contains("error-message"));
        if is_error {
            let text = text_of(html, tag.end, 200);
            if text.len() > 3 {
                return Some(text);
            }
        }
    }
    None
}

fn page_title(html: &str, tags: &[Tag]) -> Option<String> {
    let tag = tags.iter().find(|t| t.name == "title" && !t.closing)?;
    let rest = &html[tag.end.min(html.len())..];
    let end = rest.find('<').unwrap_or(rest.len());
    let title = rest[..end].split_whitespace().collect::<Vec<_>>().join(" ");
    (!title.is_empty()).then(|| title.chars().take(120).collect())
}

fn form_body(fields: &[(String, String)]) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in fields {
        ser.append_pair(k, v);
    }
    ser.finish()
}

fn has_captcha(tags: &[Tag]) -> bool {
    tags.iter().any(|t| {
        let class = t.attr("class").unwrap_or("").to_ascii_lowercase();
        let name = t.attr("name").unwrap_or("").to_ascii_lowercase();
        class.contains("g-recaptcha")
            || class.contains("h-captcha")
            || class.contains("cf-turnstile")
            || name.contains("captcha")
            || name == "cf-turnstile-response"
    })
}

async fn get_page(client: &Client, url: &str, jar: &mut Vec<(String, String)>) -> Result<(reqwest::StatusCode, String), String> {
    let mut req = net::get(client, url, &[], None, None);
    if let Some(c) = net::cookie_header(jar) {
        req = req.header(COOKIE, c);
    }
    let resp = req.send().await.map_err(|e| net::describe(&e))?;
    net::absorb_cookies(resp.headers(), jar);
    let status = resp.status();
    let body = net::read_capped(resp, PAGE_CAP).await?;
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

/// Sign in with the account's own login form and return the session cookies.
///
/// `plain` must not follow redirects: the session arrives on the redirect itself.
pub(crate) async fn sign_in(plain: &Client, site: &Site, login: &str, password: &str) -> Result<Vec<(String, String)>, String> {
    let work = async {
        let name = &site.name;
        let login_url = site.base.join("?op=login").map_err(|_| "Bad site address".to_string())?;
        let mut jar: Vec<(String, String)> = Vec::new();
        let (status, html) = get_page(plain, login_url.as_str(), &mut jar).await?;
        if !status.is_success() {
            return Err(format!("{name}'s sign-in page could not be opened. {}", net::status_message(status)));
        }

        // The sign-in form is the one that carries op=login; send back exactly its fields.
        let tags = grab::tags(&html);
        let mut form: Option<(String, Vec<&Tag>)> = None;
        let mut current: Option<(String, Vec<&Tag>)> = None;
        for tag in &tags {
            match (tag.name.as_str(), tag.closing) {
                ("form", false) => current = Some((tag.attr("action").unwrap_or("").to_string(), Vec::new())),
                ("form", true) => {
                    if let Some(f) = current.take() {
                        let is_login = f.1.iter().any(|t| t.attr("name") == Some("op") && t.attr("value") == Some("login"));
                        if is_login && form.is_none() {
                            form = Some(f);
                        }
                    }
                }
                ("input", false) => {
                    if let Some(f) = current.as_mut() {
                        f.1.push(tag);
                    }
                }
                _ => {}
            }
        }
        let Some((action, inputs)) = form else {
            return Err(format!("{name}'s sign-in page has changed and Haul no longer recognises it."));
        };
        if has_captcha(&tags) {
            return Err(format!(
                "{name} asks for a captcha when signing in. Haul does not solve captchas, so it can't sign in right now."
            ));
        }
        let mut fields: Vec<(String, String)> = Vec::new();
        let (mut login_set, mut password_set) = (false, false);
        for input in inputs {
            let Some(field) = input.attr("name").filter(|n| !n.is_empty()) else { continue };
            let kind = input.attr("type").unwrap_or("text").to_ascii_lowercase();
            let value = match kind.as_str() {
                "hidden" => input.attr("value").unwrap_or("").to_string(),
                "password" if !password_set => {
                    password_set = true;
                    password.to_string()
                }
                "text" | "email" if !login_set => {
                    login_set = true;
                    login.to_string()
                }
                _ => continue,
            };
            fields.push((field.to_string(), value));
        }
        if !login_set || !password_set {
            return Err(format!("{name}'s sign-in page has changed and Haul no longer recognises it."));
        }
        let target = login_url.join(&action).unwrap_or_else(|_| site.base.clone());
        if !site.owns(target.as_str()) {
            return Err(format!("{name}'s sign-in form points at another site, so nothing was sent."));
        }

        let mut req = plain
            .post(target.as_str())
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(REFERER, login_url.as_str())
            .body(form_body(&fields));
        if let Some(c) = net::cookie_header(&jar) {
            req = req.header(COOKIE, c);
        }
        let resp = req.send().await.map_err(|e| net::describe(&e))?;
        net::absorb_cookies(resp.headers(), &mut jar);
        let status = resp.status();
        let location = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let answer = String::from_utf8_lossy(&net::read_capped(resp, PAGE_CAP).await.unwrap_or_default()).into_owned();
        if status.is_client_error() || status.is_server_error() {
            return Err(format!("{name} did not accept the sign-in. {}", net::status_message(status)));
        }

        // Signed in, first sign: the site handed out its session cookie.
        if jar.iter().any(|(n, v)| n.eq_ignore_ascii_case("xfss") && !v.is_empty()) {
            return Ok(jar);
        }
        // Second sign, for a session under another name: the account page opens and does not
        // offer the sign-in form. (It may well contain password fields of its own, for
        // changing the password, so those say nothing.)
        let account_url = site.base.join("?op=my_account").map_err(|_| "Bad site address".to_string())?;
        let (account_status, page) = get_page(plain, account_url.as_str(), &mut jar).await?;
        let offers_sign_in = grab::tags(&page)
            .iter()
            .any(|t| t.name == "input" && t.attr("name") == Some("op") && t.attr("value") == Some("login"));
        if account_status.is_success() && !offers_sign_in && !jar.is_empty() {
            return Ok(jar);
        }

        // Not signed in. Say what the site said: on the page it answered with, in the address
        // it sent us to, or on the page at that address.
        let mut said = page_message(&answer, &grab::tags(&answer));
        let sent_to = if status.is_redirection() && !location.is_empty() { login_url.join(&location).ok() } else { None };
        if let (None, Some(target)) = (&said, &sent_to) {
            said = target
                .query_pairs()
                .find(|(k, v)| (k == "msg" || k == "error" || k == "err") && !v.trim().is_empty())
                .map(|(_, v)| v.chars().take(200).collect());
            if said.is_none() && site.owns(target.as_str()) {
                if let Ok((_, html)) = get_page(plain, target.as_str(), &mut jar.clone()).await {
                    said = page_message(&html, &grab::tags(&html));
                }
            }
        }
        Err(match said {
            Some(text) => format!("{name} did not accept the sign-in: {text}"),
            None => {
                // Nothing readable: report what happened, without any secret in it (cookie
                // names only, never their values), so the cause can be worked out.
                let to = sent_to.map(|t| format!(" and sent us to {}", t.path().to_string() + &t.query().map(|q| format!("?{q}")).unwrap_or_default())).unwrap_or_default();
                let names: Vec<&str> = jar.iter().map(|(n, _)| n.as_str()).collect();
                let cookies = if names.is_empty() { "none".to_string() } else { names.join(", ") };
                format!(
                    "{name} did not accept that login and password. (What the site did: answered the sign-in with {}{to}; cookies it set: {cookies}; account page: {}.)",
                    status.as_u16(),
                    account_status.as_u16()
                )
            }
        })
    };
    match tokio::time::timeout(Duration::from_secs(60), work).await {
        Ok(result) => result,
        Err(_) => Err(format!("{} took too long to answer.", site.name)),
    }
}

/// What a file page offers, read from the element its own script reads.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Offer {
    pub code: String,
    pub rand: String,
    pub dl_token: String,
    pub referer: String,
    pub method: String,
    pub countdown: u64,
    pub has_password: bool,
    pub has_captcha: bool,
}

pub(crate) fn read_offer(tags: &[Tag]) -> Option<Offer> {
    let el = tags
        .iter()
        .find(|t| !t.closing && t.attr("id") == Some("download-countdown"))
        // Same data under another id: what matters is what the element carries.
        .or_else(|| tags.iter().find(|t| !t.closing && t.attr("data-code").is_some() && t.attr("data-dl-token").is_some()))?;
    let get = |k: &str| el.attr(k).unwrap_or("").to_string();
    let code = get("data-code");
    if code.is_empty() {
        return None;
    }
    let method = get("data-method");
    Some(Offer {
        code,
        rand: get("data-rand"),
        dl_token: get("data-dl-token"),
        referer: get("data-referer"),
        // The page's script falls back to this label when the attribute is empty.
        method: if method.is_empty() { "Free download".to_string() } else { method },
        // Absent or unreadable means the page's default of five seconds; zero means no wait.
        countdown: el.attr("data-countdown").and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(5),
        has_password: get("data-has-password") == "true",
        has_captcha: get("data-has-captcha") == "true" || tags.iter().any(|t| t.attr("id") == Some("captcha-content")),
    })
}

/// File-like links in an answer page, most likely first.
fn link_candidates(html: &str, base: &Url, page_url: &str) -> Vec<String> {
    const ASSETS: &[&str] = &[
        "css", "js", "mjs", "map", "json", "xml", "txt", "png", "jpg", "jpeg", "gif", "svg", "ico", "webp", "avif",
        "woff", "woff2", "ttf", "eot",
    ];
    let (_, links) = grab::links_in_html(html, base);
    let page_host = Url::parse(page_url).ok().and_then(|u| u.host_str().map(str::to_string));
    let mut scored: Vec<(u8, String)> = Vec::new();
    for link in links {
        if link == page_url {
            continue;
        }
        let Ok(u) = Url::parse(&link) else { continue };
        let Some(ext) = crate::names::extension(u.path()) else { continue };
        if ASSETS.contains(&ext.as_str()) || crate::names::category_for_ext(&ext) == "page" {
            continue;
        }
        // A file server is usually another host than the page itself.
        let other_host = u.host_str().map(str::to_string) != page_host;
        scored.push((if other_host { 0 } else { 1 }, link));
    }
    scored.sort_by_key(|(rank, _)| *rank);
    scored.into_iter().map(|(_, l)| l).take(4).collect()
}

/// A page laid out the older way: an ordinary form that asks for the download. Returns the
/// fields to send, taking the "premium" button when signed in and the "free" one otherwise.
fn download_form(tags: &[Tag], signed_in: bool) -> Option<(String, Vec<(String, String)>)> {
    let mut inside: Option<Vec<&Tag>> = None;
    let mut found: Option<Vec<&Tag>> = None;
    for tag in tags {
        match (tag.name.as_str(), tag.closing) {
            ("form", false) => inside = Some(Vec::new()),
            ("form", true) => {
                if let Some(inputs) = inside.take() {
                    let wanted = inputs.iter().any(|t| {
                        t.attr("name") == Some("op") && matches!(t.attr("value"), Some("download1" | "download2"))
                    });
                    if wanted && found.is_none() {
                        found = Some(inputs);
                    }
                }
            }
            ("input" | "button", false) => {
                if let Some(inputs) = inside.as_mut() {
                    inputs.push(tag);
                }
            }
            _ => {}
        }
    }
    let inputs = found?;
    let mut fields: Vec<(String, String)> = Vec::new();
    let mut methods: Vec<(String, String)> = Vec::new();
    for input in inputs {
        let Some(name) = input.attr("name").filter(|n| !n.is_empty()) else { continue };
        let kind = input.attr("type").unwrap_or(if input.name == "button" { "submit" } else { "text" }).to_ascii_lowercase();
        let value = input.attr("value").unwrap_or("").to_string();
        match kind.as_str() {
            "hidden" => fields.push((name.to_string(), value)),
            // Only one button of a form is ever "pressed": pick it below.
            "submit" | "button" if name.starts_with("method_") => methods.push((name.to_string(), value)),
            _ => {}
        }
    }
    let op = fields.iter().find(|(k, _)| k == "op").map(|(_, v)| v.clone())?;
    let preferred = if signed_in { "method_premium" } else { "method_free" };
    let pressed = methods.iter().find(|(k, _)| k == preferred).or_else(|| methods.first());
    if let Some((name, value)) = pressed {
        if !fields.iter().any(|(k, _)| k == name) {
            fields.push((name.clone(), if value.is_empty() { "1".to_string() } else { value.clone() }));
        }
    }
    Some((op, fields))
}

/// Seconds an older-style page asks to wait (`<span id="countdown_str">Wait <b>5</b> seconds`).
fn classic_wait(html: &str, tags: &[Tag]) -> u64 {
    tags.iter()
        .find(|t| !t.closing && matches!(t.attr("id"), Some("countdown_str" | "countdown")))
        .and_then(|t| {
            let text = text_of(html, t.end, 60);
            let digits: String = text.chars().skip_while(|c| !c.is_ascii_digit()).take_while(|c| c.is_ascii_digit()).collect();
            digits.parse().ok()
        })
        .unwrap_or(0)
}

/// Keep a page Haul could not use, in the private state folder, so the cause can be found.
/// One file per site, replaced each time.
pub(crate) fn keep_for_diagnosis(inner: &Arc<Inner>, site: &Site, html: &str) -> String {
    let path = inner.cfg.state_dir.join(format!("unread-page-{}.html", site.id));
    match crate::store::write_private(&path, html.as_bytes()) {
        Ok(()) => format!(" Haul kept a copy of that page to find out why: {}", path.display()),
        Err(_) => String::new(),
    }
}

/// Do what the file page itself does to start a download, and return the address(es) the
/// site answers with. The caller checks which one actually serves the file.
///
/// Three layouts are understood, tried in this order: the page's download element (read
/// by its own script), an ordinary download form, and a file address already on the page.
pub(crate) async fn request_link(
    inner: &Arc<Inner>,
    job: &Arc<Job>,
    site: &Site,
    page_url: &str,
    html: &str,
    signed_in: bool,
    cancel: &Cancel,
) -> Result<Vec<String>, JobError> {
    let name = &site.name;
    let hint = if signed_in {
        format!("Your {name} session may have run out: sign in again under Settings.")
    } else {
        format!("If you have a {name} account, sign in under Settings.")
    };
    let base = Url::parse(page_url).map_err(|_| JobError::Failed("Bad page address".into()))?;
    let mut page = html.to_string();
    let mut last_op = String::new();

    // At most two requests: an older-style site may ask "free or premium?" before the real form.
    for _ in 0..2 {
        let tags = grab::tags(&page);
        let (op, fields, wait) = if let Some(offer) = read_offer(&tags) {
            if offer.has_captcha {
                return Err(JobError::Failed(format!(
                    "{name} asks for a captcha before this download, and Haul does not solve captchas. {hint}"
                )));
            }
            if offer.has_password {
                return Err(JobError::Failed(format!(
                    "This file is protected with its own password on {name}, which Haul can't enter yet."
                )));
            }
            let fields: Vec<(String, String)> = [
                ("op", "download2"),
                ("id", offer.code.as_str()),
                ("rand", offer.rand.as_str()),
                ("dl_token", offer.dl_token.as_str()),
                ("referer", offer.referer.as_str()),
                ("method_free", offer.method.as_str()),
                ("down_direct", "1"),
            ]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
            ("download2".to_string(), fields, offer.countdown)
        } else if let Some((op, fields)) = download_form(&tags, signed_in) {
            if has_captcha(&tags) {
                return Err(JobError::Failed(format!(
                    "{name} asks for a captcha before this download, and Haul does not solve captchas. {hint}"
                )));
            }
            (op, fields, classic_wait(&page, &tags))
        } else {
            break;
        };
        if op == last_op {
            // The site showed the same form again instead of the file: it is refusing.
            let said = page_message(&page, &tags).or_else(|| page_title(&page, &tags)).unwrap_or_default();
            return Err(JobError::Failed(format!("{name} did not hand out the file. The page says: {said}. {hint}")));
        }
        last_op = op;

        if wait > MAX_WAIT_SECS {
            return Err(JobError::Failed(format!(
                "{name} asks to wait {} minutes before this download. {hint}",
                wait.div_ceil(60)
            )));
        }
        if wait > 0 {
            // The site sets this wait; Haul keeps to it exactly as the page would.
            job.st.lk().rec.note = Some(format!("Waiting {wait} s, as {name} asks before a download…"));
            inner.emit_snapshot();
            let cancelled = cancel.sleep(Duration::from_secs(wait) + Duration::from_millis(300)).await;
            job.st.lk().rec.note = None;
            if cancelled {
                return Err(JobError::Cancelled);
            }
        }

        let mut req = inner
            .plain_client()
            .post(page_url)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(REFERER, page_url)
            .body(form_body(&fields));
        if let Some(c) = inner.site_cookie(site) {
            req = req.header(COOKIE, c);
        }
        let resp = tokio::select! {
            r = req.send() => r.map_err(|e| JobError::Failed(net::describe(&e)))?,
            _ = cancel.cancelled() => return Err(JobError::Cancelled),
        };
        let status = resp.status();
        if status.is_redirection() {
            let location = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()).unwrap_or("");
            let target = base.join(location).map_err(|_| JobError::Failed(format!("{name} answered with a bad address.")))?;
            if target.query().map(|q| q.contains("op=login")).unwrap_or(false) {
                return Err(JobError::Failed(format!("{name} wants a signed-in account for this file. {hint}")));
            }
            return Ok(vec![target.to_string()]);
        }
        if !status.is_success() {
            return Err(JobError::Failed(format!("{name} refused the download. {}", net::status_message(status))));
        }
        let body = net::read_capped(resp, PAGE_CAP).await.map_err(JobError::Failed)?;
        page = String::from_utf8_lossy(&body).into_owned();
        let links = link_candidates(&page, &base, page_url);
        if !links.is_empty() {
            return Ok(links);
        }
        // No file address in the answer: it may be the next form, so look again.
    }

    // No form (left) to send. A signed-in page can simply show the file's address.
    let links = link_candidates(&page, &base, page_url);
    if !links.is_empty() {
        return Ok(links);
    }
    let tags = grab::tags(&page);
    let said = page_message(&page, &tags).or_else(|| page_title(&page, &tags)).unwrap_or_default();
    let kept = keep_for_diagnosis(inner, site, &page);
    Err(JobError::Failed(format!(
        "Haul could not find the download on this {name} page (the file may have been removed, or the page is laid out in a way Haul does not know yet). The page says: {said}.{kept}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_only_goes_to_the_site_itself() {
        let site = &known(&[])[0];
        assert!(site.owns("https://filekeeper.net/download?f=abc"));
        assert!(site.owns("https://s12.filekeeper.net/d/xyz/file.bin"));
        assert!(site.owns("https://FileKeeper.NET/abc"));
        // Not over plain http, not to look-alikes, not to other hosts.
        assert!(!site.owns("http://filekeeper.net/abc"));
        assert!(!site.owns("https://evilfilekeeper.net/abc"));
        assert!(!site.owns("https://filekeeper.net.evil.example/abc"));
        assert!(!site.owns("https://cdn.example/filekeeper.net/file.bin"));
        assert!(!site.owns("not a url"));
    }

    #[test]
    fn reads_the_offer_the_way_the_page_script_does() {
        let page = r#"<html><title>Download report pdf</title><body>
            <div id="download-countdown" class="x" data-countdown="0" data-code="abc123" data-referer=""
                 data-rand="r1" data-dl-token="tok" data-method="Premium download"
                 data-has-password="false" data-has-captcha="false"></div></body></html>"#;
        let offer = read_offer(&grab::tags(page)).unwrap();
        assert_eq!(offer.code, "abc123");
        assert_eq!((offer.countdown, offer.method.as_str()), (0, "Premium download"));
        assert!(!offer.has_captcha && !offer.has_password);

        // Missing wait means the page's default of five seconds; an empty method its default label.
        let bare = r#"<div id="download-countdown" data-code="c" data-method="" data-has-captcha="true"></div>"#;
        let offer = read_offer(&grab::tags(bare)).unwrap();
        assert_eq!((offer.countdown, offer.method.as_str(), offer.has_captcha), (5, "Free download", true));

        assert_eq!(read_offer(&grab::tags("<html><body>File Not Found</body></html>")), None);
        assert_eq!(read_offer(&grab::tags(r#"<div id="download-countdown" data-code=""></div>"#)), None);
    }

    #[test]
    fn picks_file_links_out_of_an_answer_page() {
        let page = r#"<html><head><link href="/theme/style.css" rel="stylesheet"><script src="/app.js"></script></head>
            <body><img src="/logo.png"><a href="/premium/">Premium</a>
            <a href="https://filekeeper.net/abc123/report.pdf">Share link</a>
            <a href="https://s3.filekeeper.net/d/longtoken/report.pdf">Download</a></body></html>"#;
        let base = Url::parse("https://filekeeper.net/abc123").unwrap();
        let got = link_candidates(page, &base, "https://filekeeper.net/abc123");
        assert_eq!(got, ["https://s3.filekeeper.net/d/longtoken/report.pdf", "https://filekeeper.net/abc123/report.pdf"]);
    }

    #[test]
    fn error_boxes_are_read_as_text() {
        let page = r#"<div class="alert alert-danger"><b>Wrong</b> IP: download link expired</div>"#;
        assert_eq!(page_message(page, &grab::tags(page)).as_deref(), Some("Wrong IP: download link expired"));
        let page = "<title> File   Not Found </title><p>nothing</p>";
        assert_eq!(page_title(page, &grab::tags(page)).as_deref(), Some("File Not Found"));
    }
}
