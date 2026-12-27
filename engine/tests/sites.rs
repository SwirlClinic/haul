//! Hosting-site support, tested against a local stand-in that behaves like FileKeeper's
//! public pages: the same sign-in form, the same file page, the same download form.

mod common;

use common::{engine_for, fresh_dir, wait, Reply, Resource, Server};
use haul_engine::testutil::noise;
use haul_engine::{AddRequest, Engine, Status};
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const LOGIN: &str = "member";
const PASSWORD: &str = "correct horse battery";
const SESSION: &str = "SESSION-abc123";
const TOKEN: &str = "csrf-777";

fn login_page(base: &str, error: &str) -> String {
    format!(
        r#"<html><head><title>Sign in - FileKeeper</title></head><body>
        <form method="GET" action="{base}/search"><input type="text" name="q"></form>
        {error}
        <form method="POST" action="{base}/" name="FL" class="space-y-6">
          <input type="hidden" name="op" value="login">
          <input type="hidden" name="token" value="{TOKEN}">
          <input type="hidden" name="rand" value="">
          <input type="hidden" name="redirect" value="">
          <input id="email" name="login" type="text" autocomplete="username">
          <input id="password" name="password" type="password" autocomplete="current-password">
          <button type="submit">Sign in</button>
        </form></body></html>"#
    )
}

/// A file page as the real site serves it: everything the download needs sits in the
/// attributes of one element, which the page's own script reads.
fn file_page(code: &str, countdown: u64, method: &str, token: &str, captcha: bool) -> String {
    format!(
        r#"<html><head><title>Download {code}</title></head><body>
        <a href="?op=login">Sign In</a>
        <div id="download-countdown" class="box" data-countdown="{countdown}" data-code="{code}" data-referer=""
             data-rand="" data-dl-token="{token}" data-method="{method}" data-has-password="false"
             data-has-captcha="{captcha}"></div>
        </body></html>"#
    )
}

struct StandIn {
    server: Server,
    /// What the site answers the download form with: the path of the file to hand out.
    link: Arc<Mutex<String>>,
    /// Whether it answers with a redirect (true) or with a page containing the link.
    redirect: Arc<Mutex<bool>>,
    /// How a wrong password is answered: 0 = the form again with an error box,
    /// 1 = a redirect carrying the message in its address, 2 = a bare redirect to the form.
    refusal: Arc<AtomicUsize>,
    /// How a file page looks to a signed-in visitor: 0 = the download element, 1 = the
    /// file's address already on the page, 2 = an ordinary download form, 3 = the element
    /// under another id, 4 = nothing recognisable, 5 = "free or premium?" first, then a form.
    premium_view: Arc<AtomicUsize>,
    posts: Arc<AtomicUsize>,
}

impl StandIn {
    fn start() -> StandIn {
        let server = Server::start();
        let base = server.url("");
        // Files live on "another host": same machine, but a name the site does not own.
        let files = format!("http://localhost:{}", server.addr.port());
        let link = Arc::new(Mutex::new("/d/t1/report.bin".to_string()));
        let redirect = Arc::new(Mutex::new(true));
        let posts = Arc::new(AtomicUsize::new(0));
        let refusal = Arc::new(AtomicUsize::new(0));
        let premium_view = Arc::new(AtomicUsize::new(0));

        let (b, how) = (base.clone(), refusal.clone());
        server.script("/", move |hit| {
            let signed_in = hit.cookie("xfss").as_deref() == Some(SESSION);
            if hit.method == "POST" {
                let ok = hit.field("op").as_deref() == Some("login")
                    && hit.field("token").as_deref() == Some(TOKEN)
                    && hit.field("login").as_deref() == Some(LOGIN)
                    && hit.field("password").as_deref() == Some(PASSWORD);
                return if ok {
                    Reply::redirect(format!("{b}/?op=my_account"))
                        .with("Set-Cookie", format!("login={LOGIN}; path=/"))
                        .with("Set-Cookie", format!("xfss={SESSION}; path=/; HttpOnly"))
                } else {
                    match how.load(Ordering::SeqCst) {
                        0 => Reply::html(login_page(&b, r#"<div class="alert alert-danger">Incorrect Login or Password</div>"#)),
                        1 => Reply::redirect(format!("{b}/?op=login&msg=Account%20is%20banned")),
                        _ => Reply::redirect(format!("{b}/?op=login")).with("Set-Cookie", "lang=english; path=/"),
                    }
                };
            }
            match hit.query.as_str() {
                "op=login" => Reply::html(login_page(&b, "")),
                // Like a real account page: it has password fields of its own.
                "op=my_account" if signed_in => Reply::html(
                    r#"<html><title>My account</title>Premium until 2027
                    <form method="POST"><input type="hidden" name="op" value="my_account">
                    <input type="password" name="password_new"><input type="password" name="password_new2"></form></html>"#,
                ),
                "op=my_account" => Reply::redirect(format!("{b}/?op=login")),
                _ => Reply::html("<html><title>FileKeeper</title></html>"),
            }
        });

        // Remember when each visitor was shown the page, to hold free users to the wait.
        let shown: Arc<Mutex<Option<Instant>>> = Arc::default();
        let (l, r, p, f, view) = (link.clone(), redirect.clone(), posts.clone(), files.clone(), premium_view.clone());
        server.script("/download", move |hit| {
            let signed_in = hit.cookie("xfss").as_deref() == Some(SESSION);
            let view = if signed_in { view.load(Ordering::SeqCst) } else { 0 };
            let classic = r#"<html><title>Download report bin</title><form name="F1" method="POST" action="">
                <input type="hidden" name="op" value="download2"><input type="hidden" name="id" value="abc123">
                <input type="hidden" name="rand" value="r-classic"><input type="hidden" name="referer" value="">
                <input type="hidden" name="down_direct" value="1">
                <button type="submit" name="method_free" value="Free Download">Free</button>
                <button type="submit" name="method_premium" value="1">Premium Download</button></form></html>"#;
            if hit.method != "POST" {
                *shown.lock().unwrap() = Some(Instant::now());
                let target = format!("{f}{}", l.lock().unwrap());
                return Reply::html(match (signed_in, view) {
                    (false, _) => file_page("abc123", 1, "", "dl-free", false),
                    (true, 1) => format!(
                        r#"<html><title>Download report bin</title><link rel="stylesheet" href="/theme/a.css">
                        <a href="/abc123/report.bin">Share this file</a> <a href="{target}">Download now</a></html>"#
                    ),
                    (true, 2) => classic.to_string(),
                    (true, 3) => file_page("abc123", 0, "Premium download", "dl-premium", false)
                        .replace(r#"id="download-countdown""#, r#"id="premium-box""#),
                    (true, 4) => "<html><title>Download report bin</title><p>Your download is being prepared by our app.</p></html>".to_string(),
                    (true, 5) => r#"<html><title>Download report bin</title><form method="POST" action="">
                        <input type="hidden" name="op" value="download1"><input type="hidden" name="id" value="abc123">
                        <input type="submit" name="method_free" value="Free Download">
                        <input type="submit" name="method_premium" value="Premium Download"></form></html>"#
                        .to_string(),
                    (true, _) => file_page("abc123", 0, "Premium download", "dl-premium", false),
                });
            }
            p.fetch_add(1, Ordering::SeqCst);
            if hit.field("op").as_deref() == Some("download1") {
                let pressed_premium = hit.field("method_premium").is_some() && hit.field("method_free").is_none();
                return Reply::html(if pressed_premium { classic } else { r#"<title>Error</title><div class="err">Pick one</div>"# });
            }
            let waited = shown.lock().unwrap().map(|t| t.elapsed()).unwrap_or_default();
            let expected = if signed_in { "dl-premium" } else { "dl-free" };
            let by_form = matches!(view, 2 | 5)
                && hit.field("rand").as_deref() == Some("r-classic")
                && hit.field("method_premium").as_deref() == Some("1")
                && hit.field("method_free").is_none();
            let in_order = hit.field("op").as_deref() == Some("download2")
                && hit.field("id").as_deref() == Some("abc123")
                && (by_form || hit.field("dl_token").as_deref() == Some(expected))
                && hit.field("down_direct").as_deref() == Some("1");
            if !in_order {
                return Reply::html(r#"<title>Error</title><div class="err">Wrong request</div>"#);
            }
            if !signed_in && waited < Duration::from_secs(1) {
                return Reply::html(r#"<title>Error</title><div class="alert alert-danger">Skipped countdown</div>"#);
            }
            let target = format!("{f}{}", l.lock().unwrap());
            if *r.lock().unwrap() {
                Reply::redirect(target)
            } else {
                Reply::html(format!(
                    r#"<html><head><link rel="stylesheet" href="/theme/style.css"></head><body>
                    <img src="/logo.png"><a href="{target}">Click here to download</a></body></html>"#
                ))
            }
        });
        server.script("/needs-captcha", |_| Reply::html(file_page("cap1", 0, "", "t", true)));
        server.script("/gone", |_| Reply::html("<html><title>File Not Found</title><h1>No such file</h1></html>"));
        StandIn { server, link, redirect, refusal, premium_view, posts }
    }

    fn engine(&self, name: &str) -> (Engine, std::path::PathBuf) {
        let root = fresh_dir(name);
        (engine_for(&root, &[("filekeeper", self.server.url("/"))]), root)
    }

    fn sign_in(&self, e: &Engine) {
        e.block_on(e.sign_in("filekeeper", LOGIN.into(), PASSWORD.into())).expect("sign-in should work");
    }
}

fn add(e: &Engine, url: String) -> u64 {
    e.add(AddRequest { url, ..AddRequest::default() }).unwrap()
}

fn done(v: &haul_engine::View) -> bool {
    assert_ne!(v.status, Status::Failed, "download failed: {:?}", v.error);
    v.status == Status::Completed
}

#[test]
fn signing_in_keeps_the_session_and_never_the_password() {
    let site = StandIn::start();
    let (e, root) = site.engine("site-signin");
    let before = &e.accounts()[0];
    assert_eq!((before.name.as_str(), before.signed_in, before.login.as_deref()), ("FileKeeper", false, None));

    let wrong = e.block_on(e.sign_in("filekeeper", LOGIN.into(), "nope".into())).unwrap_err();
    assert!(wrong.contains("Incorrect Login or Password"), "{wrong}");
    assert!(!e.accounts()[0].signed_in);
    assert!(e.block_on(e.sign_in("filekeeper", "".into(), "x".into())).is_err());
    // Other ways a site says no: in the address it redirects to, or not at all. Then the
    // message says what happened, naming cookies but never showing their values.
    site.refusal.store(1, Ordering::SeqCst);
    let banned = e.block_on(e.sign_in("filekeeper", LOGIN.into(), "nope".into())).unwrap_err();
    assert!(banned.ends_with("Account is banned"), "{banned}");
    site.refusal.store(2, Ordering::SeqCst);
    let silent = e.block_on(e.sign_in("filekeeper", LOGIN.into(), "nope".into())).unwrap_err();
    assert!(silent.contains("answered the sign-in with 302 and sent us to /?op=login"), "{silent}");
    assert!(silent.contains("cookies it set: lang") && silent.contains("account page: 302"), "{silent}");
    assert!(!silent.contains("english") && !silent.contains("nope"), "{silent}");
    assert!(e.block_on(e.sign_in("elsewhere", "a".into(), "b".into())).is_err());

    let view = e.block_on(e.sign_in("filekeeper", format!("  {LOGIN} "), PASSWORD.into())).unwrap();
    assert!(view.signed_in);
    assert_eq!(view.login.as_deref(), Some(LOGIN));
    // The form's hidden fields went back exactly as the page gave them.
    let post = site.server.hits("/").into_iter().rev().find(|h| h.method == "POST").unwrap();
    assert_eq!(post.field("token").as_deref(), Some(TOKEN));
    assert_eq!(post.field("redirect").as_deref(), Some(""));
    assert_eq!(post.field("q"), None, "fields of other forms on the page must not be sent");

    e.shutdown();
    let state = fs::read_to_string(root.join("state/state.json")).unwrap();
    assert!(state.contains(SESSION), "the session should be kept");
    assert!(!state.contains(PASSWORD), "the password must never be written to disk");
    drop(e);

    // Still signed in after a restart; signing out forgets the session.
    let e = engine_for(&root, &[("filekeeper", site.server.url("/"))]);
    assert!(e.accounts()[0].signed_in);
    e.sign_out("filekeeper");
    assert!(!e.accounts()[0].signed_in);
    e.shutdown();
    assert!(!fs::read_to_string(root.join("state/state.json")).unwrap().contains(SESSION));
}

#[test]
fn a_signed_in_download_goes_through_the_file_page() {
    let site = StandIn::start();
    let data = noise(3 << 20, 700);
    site.server.set("/d/t1/report.bin", Resource::file(data.clone()));
    let (e, root) = site.engine("site-premium");
    site.sign_in(&e);

    let page = site.server.url("/download?f=abc123");
    let id = add(&e, page.clone());
    let started = Instant::now();
    let v = wait(&e, id, 30, done);
    assert!(started.elapsed() < Duration::from_millis(900), "a premium download must not wait");
    assert_eq!(v.filename, "report.bin");
    assert_eq!(fs::read(root.join("dl/report.bin")).unwrap(), data);
    assert_eq!(v.url, page, "the list keeps showing the address the user gave");

    // The page was asked for with the session; the form was sent the way the page's button sends it.
    let form = site.server.hits("/download").into_iter().find(|h| h.method == "POST").unwrap();
    assert_eq!(form.cookie("xfss").as_deref(), Some(SESSION));
    assert_eq!(form.field("method_free").as_deref(), Some("Premium download"));
    assert_eq!(form.header("referer"), Some(page.as_str()));
    // The file came from another host: over several connections, and without the session.
    let file_hits = site.server.hits("/d/t1/report.bin");
    assert!(file_hits.len() >= 3, "expected parallel ranges, saw {}", file_hits.len());
    for hit in &file_hits {
        assert_eq!(hit.header("cookie"), None, "the session was sent to a host that is not the site");
        assert_eq!(hit.header("referer"), Some(page.as_str()));
        assert!(hit.header("host").unwrap().starts_with("localhost"));
    }
    e.shutdown();
}

#[test]
fn without_an_account_the_wait_is_kept_not_skipped() {
    let site = StandIn::start();
    *site.redirect.lock().unwrap() = false; // answer with a page that links to the file
    let data = noise(400_000, 701);
    site.server.set("/d/t1/report.bin", Resource::file(data.clone()));
    let (e, root) = site.engine("site-free");

    let id = add(&e, site.server.url("/download?f=abc123"));
    let waiting = wait(&e, id, 10, |v| v.note.is_some());
    assert!(waiting.note.unwrap().contains("Waiting 1 s"));
    let v = wait(&e, id, 30, done);
    assert_eq!(v.note, None);
    assert_eq!(fs::read(root.join("dl/report.bin")).unwrap(), data);

    let hits = site.server.hits("/download");
    let shown = hits.iter().find(|h| h.method == "GET").unwrap().at;
    let sent = hits.iter().find(|h| h.method == "POST").unwrap();
    assert!(sent.at.duration_since(shown) >= Duration::from_secs(1), "the form was sent before the wait was over");
    assert_eq!(sent.field("method_free").as_deref(), Some("Free download"));
    assert_eq!(sent.cookie("xfss"), None);
    assert_eq!(site.posts.load(Ordering::SeqCst), 1);
    e.shutdown();
}

#[test]
fn a_captcha_or_a_missing_file_stops_the_download() {
    let site = StandIn::start();
    let (e, root) = site.engine("site-refuse");
    let captcha = add(&e, site.server.url("/needs-captcha"));
    let gone = add(&e, site.server.url("/gone"));

    let v = wait(&e, captcha, 20, |v| v.status == Status::Failed);
    let msg = v.error.unwrap();
    assert!(msg.contains("captcha") && msg.contains("does not solve"), "{msg}");
    assert!(msg.contains("sign in under Settings"), "{msg}");
    // Nothing was sent past the page that asked for the captcha.
    assert!(site.server.hits("/needs-captcha").iter().all(|h| h.method == "GET"));

    let v = wait(&e, gone, 20, |v| v.status == Status::Failed);
    let msg = v.error.unwrap();
    assert!(msg.contains("may have been removed") && msg.contains("File Not Found"), "{msg}");
    // A site page is never saved as if it were the download.
    let saved: Vec<_> = fs::read_dir(root.join("dl")).map(|d| d.flatten().collect()).unwrap_or_default();
    assert!(saved.is_empty(), "{saved:?}");
    e.shutdown();
}

#[test]
fn an_expired_link_is_renewed_when_resuming() {
    let site = StandIn::start();
    let data = noise(3 << 20, 702);
    let slow = || Resource { throttle: Some(200 * 1024), ..Resource::file(data.clone()) };
    site.server.set("/d/t1/report.bin", slow());
    let (e, root) = site.engine("site-expired");
    site.sign_in(&e);

    let id = add(&e, site.server.url("/download?f=abc123"));
    wait(&e, id, 20, |v| v.downloaded > 600_000);
    e.pause(&[id]);
    let paused = wait(&e, id, 10, |v| v.status == Status::Paused && v.connections == 0);

    // The link dies while paused; the site now hands out a different one for the same file.
    site.server.unset("/d/t1/report.bin");
    site.server.set("/d/t2/report.bin", Resource { etag: Some("\"other-machine\"".into()), ..Resource::file(data.clone()) });
    *site.link.lock().unwrap() = "/d/t2/report.bin".to_string();
    let before = site.server.served();

    e.resume(&[id]);
    wait(&e, id, 30, done);
    assert_eq!(fs::read(root.join("dl/report.bin")).unwrap(), data);
    assert_eq!(site.posts.load(Ordering::SeqCst), 2, "the site should have been asked for a link exactly twice");
    // Only what was missing came from the new link.
    let fetched = site.server.served() - before;
    assert!(fetched <= data.len() as u64 - paused.downloaded + 300_000, "refetched {fetched} bytes after {} were done", paused.downloaded);
    e.shutdown();
}

#[test]
fn signed_in_pages_in_other_layouts_still_download() {
    let site = StandIn::start();
    let data = noise(300_000, 703);
    site.server.set("/d/t1/report.bin", Resource::file(data.clone()));
    let (e, root) = site.engine("site-layouts");
    site.sign_in(&e);

    // (layout, how many forms Haul should send for it)
    for (view, forms) in [(1usize, 0usize), (2, 1), (3, 1), (5, 2)] {
        site.premium_view.store(view, Ordering::SeqCst);
        let before = site.posts.load(Ordering::SeqCst);
        let id = add(&e, site.server.url(&format!("/download?f=abc123&layout={view}")));
        let v = wait(&e, id, 30, |v| {
            assert_ne!(v.status, Status::Failed, "layout {view} failed: {:?}", v.error);
            v.status == Status::Completed
        });
        assert_eq!(fs::read(root.join("dl").join(&v.filename)).unwrap(), data, "layout {view}");
        assert_eq!(site.posts.load(Ordering::SeqCst) - before, forms, "forms sent for layout {view}");
        e.remove(&[id], true);
    }
    // Nothing was kept for diagnosis, because nothing went wrong.
    assert!(!root.join("state/unread-page-filekeeper.html").exists());
    e.shutdown();
}

#[cfg(unix)]
#[test]
fn a_page_haul_cannot_read_is_kept_privately_for_diagnosis() {
    use std::os::unix::fs::PermissionsExt;
    let site = StandIn::start();
    let (e, root) = site.engine("site-unread");
    site.sign_in(&e);
    site.premium_view.store(4, Ordering::SeqCst);

    let id = add(&e, site.server.url("/download?f=abc123"));
    let v = wait(&e, id, 20, |v| v.status == Status::Failed);
    let msg = v.error.unwrap();
    let kept = root.join("state/unread-page-filekeeper.html");
    assert!(msg.contains("could not find the download") && msg.contains("Download report bin"), "{msg}");
    assert!(msg.contains(kept.to_str().unwrap()), "{msg}");
    assert!(fs::read_to_string(&kept).unwrap().contains("being prepared by our app"));
    assert_eq!(fs::metadata(&kept).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(site.posts.load(Ordering::SeqCst), 0, "nothing should be sent to a page that offers no form");
    let saved: Vec<_> = fs::read_dir(root.join("dl")).map(|d| d.flatten().collect()).unwrap_or_default();
    assert!(saved.is_empty(), "{saved:?}");
    e.shutdown();
}
