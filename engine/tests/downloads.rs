//! End-to-end tests of file downloads against a local server.

mod common;

use common::{engine, fresh_dir, wait, Resource, Server};
use haul_engine::testutil::noise;
use haul_engine::{AddRequest, Position, Settings, Status};
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const MIB: usize = 1 << 20;

fn add(e: &haul_engine::Engine, url: String) -> u64 {
    e.add(AddRequest { url, ..AddRequest::default() }).unwrap()
}

fn done(v: &haul_engine::View) -> bool {
    assert_ne!(v.status, Status::Failed, "download failed: {:?}", v.error);
    v.status == Status::Completed
}

fn sha256_hex(data: &[u8]) -> String {
    let p = std::env::temp_dir().join(format!("haul-sum-{}-{}", std::process::id(), data.len()));
    fs::write(&p, data).unwrap();
    let h = haul_engine::hash_file(&p, haul_engine::Algo::Sha256, &|| false).unwrap().unwrap();
    fs::remove_file(&p).unwrap();
    h
}

#[test]
fn downloads_over_several_connections() {
    let root = fresh_dir("segmented");
    let server = Server::start();
    let data = noise(6 * MIB + 12345, 1);
    let res = server.set(
        "/get/file",
        Resource {
            disposition: Some("attachment; filename=\"big file.bin\"".into()),
            throttle: Some(2 * MIB),
            ..Resource::file(data.clone())
        },
    );
    let e = engine(&root);
    let id = add(&e, server.url("/get/file"));
    let v = wait(&e, id, 30, done);

    // Joined part by part so the expected text uses the platform's own separator.
    let path = root.join("dl").join("big file.bin");
    assert_eq!(v.path.as_deref(), Some(path.to_str().unwrap()));
    assert_eq!(fs::read(&path).unwrap(), data, "file content differs");
    assert_eq!(v.total, Some(data.len() as u64));
    assert_eq!(v.resumable, Some(true));
    assert!(!root.join("dl/big file.bin.part").exists(), "partial file left behind");
    let peak = res.peak.load(Ordering::SeqCst);
    assert!(peak >= 4, "expected parallel connections, saw at most {peak}");
    // Every data request asked for a byte range and carried the validator.
    let hits = server.hits("/get/file");
    assert!(hits.iter().all(|h| h.header("range").is_some()));
    assert!(hits.iter().skip(1).all(|h| h.header("if-range") == Some("\"v1\"")));
    assert!(hits.iter().all(|h| h.header("accept-encoding") == Some("identity")));
    e.shutdown();
}

#[test]
fn pause_then_resume_continues_where_it_stopped() {
    let root = fresh_dir("pause");
    let server = Server::start();
    let data = noise(4 * MIB, 2);
    server.set("/f.bin", Resource { throttle: Some(256 * 1024), ..Resource::file(data.clone()) });
    let e = engine(&root);
    let id = add(&e, server.url("/f.bin"));
    wait(&e, id, 20, |v| v.downloaded > MIB as u64);
    e.pause(&[id]);
    let paused = wait(&e, id, 10, |v| v.status == Status::Paused && v.connections == 0);
    assert!(paused.downloaded > MIB as u64 && paused.downloaded < data.len() as u64);
    let part = root.join("dl/f.bin.part");
    assert_eq!(fs::metadata(&part).unwrap().len(), data.len() as u64);
    assert!(!root.join("dl/f.bin").exists());

    // Nothing moves while paused.
    std::thread::sleep(Duration::from_millis(300));
    let before = server.served();
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(server.served(), before, "data still flowing while paused");

    e.resume(&[id]);
    wait(&e, id, 30, done);
    assert_eq!(fs::read(root.join("dl/f.bin")).unwrap(), data);
    // Resuming must not fetch the first part again.
    let served = server.served();
    assert!(served < (data.len() as f64 * 1.25) as u64, "served {served} bytes for a {} byte file", data.len());
    e.shutdown();
}

#[test]
fn survives_a_crash_and_resumes_from_the_last_checkpoint() {
    let root = fresh_dir("crash");
    let server = Server::start();
    let data = noise(5 * MIB, 3);
    server.set("/crash.bin", Resource { throttle: Some(200 * 1024), ..Resource::file(data.clone()) });
    let e = engine(&root);
    let id = add(&e, server.url("/crash.bin"));
    wait(&e, id, 20, |v| v.downloaded > MIB as u64);
    // Let at least one checkpoint (every 300 ms in tests) record that progress.
    std::thread::sleep(Duration::from_millis(900));
    e.kill(); // no clean shutdown, no final save

    std::thread::sleep(Duration::from_millis(300));
    let state = fs::read_to_string(root.join("state/state.json")).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&state).unwrap();
    let rec = &doc["downloads"][0];
    assert_eq!(rec["status"], "running", "state should still say it was running");
    let saved: u64 = rec["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["pos"].as_u64().unwrap() - s["start"].as_u64().unwrap())
        .sum();
    assert!(saved > (MIB / 2) as u64, "checkpoint saved only {saved} bytes of progress");
    let before = server.served();

    // "Relaunch": it carries on by itself.
    let e = engine(&root);
    let v = wait(&e, id, 40, done);
    assert_eq!(fs::read(root.join("dl/crash.bin")).unwrap(), data, "resumed file is corrupt");
    assert_eq!(v.total, Some(data.len() as u64));
    let second_run = server.served() - before;
    // Only the missing part is fetched (plus a little slack for ranges that were re-split).
    assert!(
        second_run <= data.len() as u64 - saved + 512 * 1024,
        "second run fetched {second_run} bytes although {saved} were already saved"
    );
    e.shutdown();
}

#[test]
fn a_clean_shutdown_saves_exact_progress_and_resumes() {
    let root = fresh_dir("shutdown");
    let server = Server::start();
    let data = noise(4 * MIB, 21);
    server.set("/quit.bin", Resource { throttle: Some(200 * 1024), ..Resource::file(data.clone()) });
    let e = engine(&root);
    let id = add(&e, server.url("/quit.bin"));
    let seen = wait(&e, id, 20, |v| v.downloaded > MIB as u64).downloaded;
    e.shutdown(); // what quitting the app does

    let doc: serde_json::Value = serde_json::from_str(&fs::read_to_string(root.join("state/state.json")).unwrap()).unwrap();
    let rec = &doc["downloads"][0];
    assert_eq!(rec["status"], "running", "a download that was running must come back by itself");
    let saved: u64 =
        rec["segments"].as_array().unwrap().iter().map(|s| s["pos"].as_u64().unwrap() - s["start"].as_u64().unwrap()).sum();
    // Not just the last periodic checkpoint: everything received up to the moment of quitting.
    assert!(saved >= seen, "saved {saved} bytes but {seen} had already arrived");
    drop(e);

    let e = engine(&root);
    wait(&e, id, 40, done);
    assert_eq!(fs::read(root.join("dl/quit.bin")).unwrap(), data);
    e.shutdown();
}

#[cfg(unix)]
#[test]
fn the_state_file_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let root = fresh_dir("private");
    let server = Server::start();
    server.set("/s.bin", Resource::file(noise(10_000, 22)));
    let e = engine(&root);
    let id = e
        .add(AddRequest {
            url: server.url("/s.bin"),
            headers: vec![("Cookie".into(), "session=secret".into())],
            ..AddRequest::default()
        })
        .unwrap();
    wait(&e, id, 20, done);
    e.shutdown();
    let mode = fs::metadata(root.join("state/state.json")).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "state.json is readable by others: {mode:o}");
    assert_eq!(server.hits("/s.bin")[0].header("cookie"), Some("session=secret"));
}

#[test]
fn a_second_instance_is_refused() {
    let root = fresh_dir("lock");
    let first = engine(&root);
    let mut cfg = haul_engine::EngineConfig::new(root.join("state"), root.join("dl"));
    cfg.tick_ms = 100;
    let second = haul_engine::Engine::new(cfg.clone(), |_| {});
    assert!(second.err().unwrap().contains("already running"));
    first.shutdown();
    drop(first);
    assert!(haul_engine::Engine::new(cfg, |_| {}).is_ok(), "the lock must be released when the engine goes away");
}

#[test]
fn recovers_from_dropped_connections() {
    let root = fresh_dir("flaky");
    let server = Server::start();
    let data = noise(3 * MIB, 4);
    let res = server.set(
        "/flaky.bin",
        Resource { drop_after: Some(150_000), drops: AtomicUsize::new(7), ..Resource::file(data.clone()) },
    );
    let e = engine(&root);
    let id = add(&e, server.url("/flaky.bin"));
    wait(&e, id, 30, done);
    assert_eq!(res.drops.load(Ordering::SeqCst), 0, "the server never got to drop its connections");
    assert_eq!(fs::read(root.join("dl/flaky.bin")).unwrap(), data);
    e.shutdown();
}

#[test]
fn works_when_the_server_limits_connections() {
    let root = fresh_dir("limited");
    let server = Server::start();
    let data = noise(4 * MIB, 5);
    let res = server.set(
        "/limited.bin",
        Resource { max_conns: Some(2), throttle: Some(4 * MIB), ..Resource::file(data.clone()) },
    );
    let e = engine(&root);
    let id = add(&e, server.url("/limited.bin"));
    wait(&e, id, 40, done);
    assert_eq!(fs::read(root.join("dl/limited.bin")).unwrap(), data);
    assert!(res.peak.load(Ordering::SeqCst) > 2, "the limit was never hit, so this proved nothing");
    e.shutdown();
}

#[test]
fn servers_without_range_support_use_one_connection() {
    let root = fresh_dir("norange");
    let server = Server::start();
    let data = noise(MIB + MIB / 2, 6);
    server.set("/plain.dat", Resource { ranges: false, ..Resource::file(data.clone()) });
    let unknown = noise(700_000, 7);
    server.set("/stream.dat", Resource { ranges: false, no_length: true, ..Resource::file(unknown.clone()) });
    let e = engine(&root);
    let a = add(&e, server.url("/plain.dat"));
    let b = add(&e, server.url("/stream.dat"));
    let va = wait(&e, a, 20, done);
    let vb = wait(&e, b, 20, done);
    assert_eq!(fs::read(root.join("dl/plain.dat")).unwrap(), data);
    assert_eq!(fs::read(root.join("dl/stream.dat")).unwrap(), unknown);
    assert_eq!(va.resumable, Some(false));
    assert_eq!(vb.total, Some(unknown.len() as u64));
    // The probe's answer was the download itself: one request, not two.
    assert_eq!(server.hits("/plain.dat").len(), 1);
    e.shutdown();
}

#[test]
fn empty_files_and_errors() {
    let root = fresh_dir("edge");
    let server = Server::start();
    server.set("/empty.txt", Resource::file(Vec::new()));
    server.set("/gone.zip", Resource { status: Some(404), ..Resource::default() });
    let e = engine(&root);
    let a = add(&e, server.url("/empty.txt"));
    let b = add(&e, server.url("/gone.zip"));
    wait(&e, a, 20, done);
    assert_eq!(fs::metadata(root.join("dl/empty.txt")).unwrap().len(), 0);
    let vb = wait(&e, b, 20, |v| v.status == Status::Failed);
    assert!(vb.error.as_deref().unwrap().contains("404"), "{:?}", vb.error);
    assert!(!root.join("dl/gone.zip").exists() && !root.join("dl/gone.zip.part").exists());

    // Things that are not downloads at all are refused up front.
    assert!(e.add(AddRequest { url: "ftp://example.com/x".into(), ..AddRequest::default() }).is_err());
    assert!(e.add(AddRequest { url: "file:///etc/passwd".into(), ..AddRequest::default() }).is_err());
    assert!(e.add(AddRequest { url: "not a url".into(), ..AddRequest::default() }).is_err());
    let dup = server.url("/dup.bin");
    server.set("/dup.bin", Resource { throttle: Some(1000), ..Resource::file(noise(MIB, 8)) });
    add(&e, dup.clone());
    assert!(e.add(AddRequest { url: dup, ..AddRequest::default() }).unwrap_err().contains("already"));
    e.shutdown();
}

#[test]
fn verifies_checksums() {
    let root = fresh_dir("checksum");
    let server = Server::start();
    let data = noise(2 * MIB, 9);
    server.set("/good.bin", Resource::file(data.clone()));
    server.set("/bad.bin", Resource::file(data.clone()));
    let digest = sha256_hex(&data);
    let e = engine(&root);
    let good = e
        .add(AddRequest { url: server.url("/good.bin"), checksum: Some(digest.to_uppercase()), ..AddRequest::default() })
        .unwrap();
    let bad = e
        .add(AddRequest {
            url: server.url("/bad.bin"),
            checksum: Some(format!("sha256:{}", "0".repeat(64))),
            ..AddRequest::default()
        })
        .unwrap();
    let vg = wait(&e, good, 20, done);
    let c = vg.checksum.unwrap();
    assert_eq!((c.algo.as_str(), c.ok, c.actual.as_deref()), ("sha256", Some(true), Some(digest.as_str())));

    let vb = wait(&e, bad, 20, |v| v.status == Status::Failed);
    assert!(vb.error.as_deref().unwrap().contains("Checksum mismatch"), "{:?}", vb.error);
    assert_eq!(vb.checksum.unwrap().ok, Some(false));
    // A file that failed verification never gets its real name.
    assert!(!root.join("dl/bad.bin").exists());
    assert!(root.join("dl/bad.bin.part").exists());

    // Checking a finished file afterwards.
    let later = e.block_on(e.checksum(good, "md5")).unwrap();
    assert_eq!(later.algo, "md5");
    assert_eq!(later.actual.as_ref().unwrap().len(), 32);
    let wrong = e.block_on(e.checksum(good, &"a".repeat(64))).unwrap();
    assert_eq!(wrong.ok, Some(false));
    assert!(e.block_on(e.checksum(good, "not-a-digest")).is_err());
    assert!(e.add(AddRequest { url: server.url("/x"), checksum: Some("abc".into()), ..AddRequest::default() }).is_err());
    e.shutdown();
}

#[test]
fn notices_when_the_file_changed_on_the_server() {
    let root = fresh_dir("changed");
    let server = Server::start();
    let old = noise(3 * MIB, 10);
    server.set("/doc.bin", Resource { throttle: Some(200 * 1024), ..Resource::file(old) });
    let e = engine(&root);
    let id = add(&e, server.url("/doc.bin"));
    wait(&e, id, 20, |v| v.downloaded > (MIB / 2) as u64);
    e.pause(&[id]);
    wait(&e, id, 10, |v| v.status == Status::Paused && v.connections == 0);

    // Same size, different bytes: only the validator can tell.
    let new = noise(3 * MIB, 11);
    server.set("/doc.bin", Resource { etag: Some("\"v2\"".into()), ..Resource::file(new.clone()) });
    e.resume(&[id]);
    let v = wait(&e, id, 20, |v| v.status == Status::Failed);
    assert!(v.error.as_deref().unwrap().contains("changed on the server"), "{:?}", v.error);
    assert!(!root.join("dl/doc.bin").exists(), "a spliced file must never be produced");

    e.restart(&[id]);
    wait(&e, id, 30, done);
    assert_eq!(fs::read(root.join("dl/doc.bin")).unwrap(), new);
    e.shutdown();
}

#[test]
fn speed_limit_is_respected() {
    let root = fresh_dir("limit");
    let server = Server::start();
    let data = noise(MIB + MIB / 2, 12);
    server.set("/fast.bin", Resource::file(data.clone()));
    let e = engine(&root);
    e.set_settings(Settings { speed_limit: 512 * 1024, ..e.settings() }).unwrap();
    let start = Instant::now();
    let id = add(&e, server.url("/fast.bin"));
    wait(&e, id, 30, done);
    let secs = start.elapsed().as_secs_f64();
    // 1.5 MiB at 512 KiB/s is about 3 s (a little less thanks to the initial burst).
    assert!((2.2..8.0).contains(&secs), "took {secs:.2}s");
    assert_eq!(fs::read(root.join("dl/fast.bin")).unwrap(), data);
    e.shutdown();
}

#[test]
fn queue_runs_in_order_and_respects_the_limit() {
    let root = fresh_dir("queue");
    let server = Server::start();
    for name in ["a", "b", "c"] {
        server.set(&format!("/{name}.bin"), Resource { throttle: Some(MIB), ..Resource::file(noise(MIB / 2, 13)) });
    }
    let e = engine(&root);
    e.set_settings(Settings { max_active: 1, ..e.settings() }).unwrap();
    let ids: Vec<u64> = ["a", "b", "c"].iter().map(|n| add(&e, server.url(&format!("/{n}.bin")))).collect();
    // Move the last one to the front of the waiting line (the first is already running).
    e.reorder(ids[2], Position::Up);
    let mut finished: Vec<u64> = Vec::new();
    let start = Instant::now();
    while finished.len() < 3 {
        let views = e.list();
        let running = views.iter().filter(|v| v.status == Status::Running).count();
        assert!(running <= 1, "{running} downloads running with a limit of 1");
        for v in &views {
            if v.status == Status::Completed && !finished.contains(&v.id) {
                finished.push(v.id);
            }
        }
        assert!(start.elapsed() < Duration::from_secs(30), "queue stalled");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(finished, [ids[0], ids[2], ids[1]]);
    e.clear_completed();
    assert!(e.list().is_empty());
    e.shutdown();
}

#[test]
fn names_are_safe_and_nothing_is_overwritten() {
    let root = fresh_dir("names");
    let server = Server::start();
    let evil = noise(50_000, 14);
    // A redirect to a server that tries to place the file outside the download folder.
    server.set("/start", Resource { redirect: Some("/real".into()), ..Resource::default() });
    server.set(
        "/real",
        Resource { disposition: Some("attachment; filename=\"../../../evil.sh\"".into()), ..Resource::file(evil.clone()) },
    );
    let same = noise(40_000, 15);
    server.set("/same.txt", Resource::file(same.clone()));
    server.set("/typed", Resource { content_type: Some("application/pdf".into()), ..Resource::file(noise(10_000, 16)) });

    fs::create_dir_all(root.join("dl")).unwrap();
    fs::write(root.join("dl/same.txt"), b"precious").unwrap();

    let e = engine(&root);
    let a = add(&e, server.url("/start"));
    let b = add(&e, server.url("/same.txt"));
    let c = add(&e, server.url("/typed"));
    let d = e
        .add(AddRequest {
            url: server.url("/same.txt?again"),
            filename: Some("../custom name.txt".into()),
            headers: vec![("Referer".into(), "https://origin.example/page".into())],
            ..AddRequest::default()
        })
        .unwrap();
    for id in [a, b, c, d] {
        wait(&e, id, 20, done);
    }
    assert_eq!(fs::read(root.join("dl/evil.sh")).unwrap(), evil);
    assert!(!root.join("evil.sh").exists() && !root.parent().unwrap().join("evil.sh").exists());
    assert_eq!(fs::read(root.join("dl/same.txt")).unwrap(), b"precious", "an existing file was overwritten");
    assert_eq!(fs::read(root.join("dl/same (1).txt")).unwrap(), same);
    assert!(root.join("dl/typed.pdf").exists(), "extension should come from the content type");
    assert_eq!(fs::read(root.join("dl/custom name.txt")).unwrap(), same);
    assert!(server.hits("/same.txt").iter().any(|h| h.header("referer") == Some("https://origin.example/page")));
    // Everything landed inside the download folder.
    let outside: Vec<_> = fs::read_dir(&root).unwrap().flatten().map(|d| d.file_name()).collect();
    assert_eq!(outside.len(), 2, "unexpected entries next to dl/ and state/: {outside:?}");
    e.shutdown();
}

#[test]
fn removing_cleans_up() {
    let root = fresh_dir("remove");
    let server = Server::start();
    server.set("/slow.bin", Resource { throttle: Some(100 * 1024), ..Resource::file(noise(3 * MIB, 17)) });
    server.set("/quick.bin", Resource::file(noise(100_000, 18)));
    let e = engine(&root);
    let slow = add(&e, server.url("/slow.bin"));
    let quick = add(&e, server.url("/quick.bin"));
    wait(&e, slow, 20, |v| v.downloaded > 100_000);
    wait(&e, quick, 20, done);
    assert!(root.join("dl/slow.bin.part").exists());

    e.remove(&[slow], false);
    let start = Instant::now();
    while root.join("dl/slow.bin.part").exists() {
        assert!(start.elapsed() < Duration::from_secs(10), "partial file not removed");
        std::thread::sleep(Duration::from_millis(20));
    }
    // Removing a finished download keeps the file unless asked otherwise.
    e.remove(&[quick], false);
    assert!(root.join("dl/quick.bin").exists());
    let again = add(&e, server.url("/quick.bin"));
    let v = wait(&e, again, 20, done);
    assert!(v.path.unwrap().ends_with("quick (1).bin"));
    e.remove(&[again], true);
    assert!(!root.join("dl/quick (1).bin").exists());
    assert!(root.join("dl/quick.bin").exists());
    assert!(e.list().is_empty());
    e.shutdown();
}

#[test]
fn grabs_links_from_a_page() {
    let root = fresh_dir("grab");
    let server = Server::start();
    let page = r#"<html><head><title>Release 1.2 files</title></head><body>
        <a href="/files/tool-1.2.tar.gz">Source</a> <a href="files/tool.dmg">Mac</a>
        <a href="notes.html">Notes</a> <video src="/media/demo.mp4"></video></body></html>"#;
    server.set("/releases/", Resource { content_type: Some("text/html; charset=utf-8".into()), ..Resource::file(page.as_bytes().to_vec()) });
    server.set("/files/tool-1.2.tar.gz", Resource::file(noise(123_456, 19)));
    // Big and slow: reading its body would take over a minute.
    server.set(
        "/direct.zip",
        Resource { content_type: Some("application/zip".into()), throttle: Some(100 * 1024), ..Resource::file(noise(8 * MIB, 20)) },
    );
    let e = engine(&root);

    let scanned = e.block_on(e.grab(server.url("/releases/"), true));
    assert_eq!(scanned.pages.len(), 1);
    assert_eq!(scanned.pages[0].title.as_deref(), Some("Release 1.2 files"));
    let by_name = |n: &str| scanned.links.iter().find(|l| l.name == n).unwrap_or_else(|| panic!("{n} not found in {:#?}", scanned.links));
    assert_eq!(by_name("tool-1.2.tar.gz").category, "archive");
    assert_eq!(by_name("tool.dmg").url, server.url("/releases/files/tool.dmg"));
    assert_eq!(by_name("demo.mp4").category, "video");
    assert_eq!(by_name("notes.html").category, "page");
    assert_eq!(by_name("tool.dmg").referer.as_deref(), Some(server.url("/releases/").as_str()));

    // Scanning something that is a file, not a page, offers the file itself.
    let start = Instant::now();
    let direct = e.block_on(e.grab(server.url("/direct.zip"), true));
    assert_eq!(direct.links.len(), 1);
    assert_eq!(direct.links[0].category, "archive");
    assert!(start.elapsed() < Duration::from_secs(5), "the grabber must not download file bodies");

    // Without scanning, pasted text is just searched for links.
    let listed = e.block_on(e.grab(format!("see {} and {}", server.url("/a.iso"), server.url("/b.mp3")), false));
    assert_eq!(listed.links.iter().map(|l| l.category).collect::<Vec<_>>(), ["program", "audio"]);

    let info = e.block_on(e.probe_links(vec![(server.url("/files/tool-1.2.tar.gz"), None), (server.url("/missing"), None)]));
    assert_eq!(info[0].size, Some(123_456));
    assert!(info[0].resumable);
    assert!(info[1].error.as_deref().unwrap().contains("404"));
    e.shutdown();
}
