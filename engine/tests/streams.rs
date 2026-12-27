//! End-to-end tests of HLS stream downloads against a local server.

mod common;

use common::{engine, fresh_dir, wait, Resource, Server};
use haul_engine::testutil::{aes128_cbc_encrypt, noise};
use haul_engine::{AddRequest, Kind, Settings, Status};
use std::fs;

const M3U8: &str = "application/vnd.apple.mpegurl";

fn playlist(text: String) -> Resource {
    Resource { content_type: Some(M3U8.into()), ranges: false, ..Resource::file(text.into_bytes()) }
}

fn add(e: &haul_engine::Engine, url: String) -> u64 {
    e.add(AddRequest { url, ..AddRequest::default() }).unwrap()
}

fn done(v: &haul_engine::View) -> bool {
    assert_ne!(v.status, Status::Failed, "download failed: {:?}", v.error);
    v.status == Status::Completed
}

fn sequence_iv(seq: u64) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[8..].copy_from_slice(&seq.to_be_bytes());
    iv
}

#[test]
fn joins_plain_and_aes_encrypted_segments() {
    let root = fresh_dir("hls-aes");
    let server = Server::start();
    let key1 = [0x11u8; 16];
    let key2 = [0x22u8; 16];
    let explicit_iv: [u8; 16] = [9, 8, 7, 6, 5, 4, 3, 2, 1, 0, 1, 2, 3, 4, 5, 6];
    let plain: Vec<Vec<u8>> = (0..7).map(|i| noise(150_000 + i * 7919, 100 + i as u64)).collect();

    // Segments 0-2: key1 with an explicit IV. 3-4: key2, IV from the sequence number.
    // 5-6: not encrypted.
    let mut text = String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:40\n");
    text += "#EXT-X-KEY:METHOD=AES-128,URI=\"keys/one.key\",IV=0x09080706050403020100010203040506\n";
    for (i, p) in plain.iter().enumerate() {
        if i == 3 {
            text += "#EXT-X-KEY:METHOD=AES-128,URI=\"keys/two.key\"\n";
        }
        if i == 5 {
            text += "#EXT-X-KEY:METHOD=NONE\n";
        }
        let body = match i {
            0..=2 => aes128_cbc_encrypt(&key1, &explicit_iv, p),
            3..=4 => aes128_cbc_encrypt(&key2, &sequence_iv(40 + i as u64), p),
            _ => p.clone(),
        };
        text += &format!("#EXTINF:4.0,\nseg{i}.ts\n");
        server.set(&format!("/movies/holiday/seg{i}.ts"), Resource { ranges: false, ..Resource::file(body) });
    }
    text += "#EXT-X-ENDLIST\n";
    server.set("/movies/holiday/index.m3u8", playlist(text));
    server.set("/movies/holiday/keys/one.key", Resource::file(key1.to_vec()));
    server.set("/movies/holiday/keys/two.key", Resource::file(key2.to_vec()));

    let e = engine(&root);
    let id = add(&e, server.url("/movies/holiday/index.m3u8"));
    let v = wait(&e, id, 30, done);
    assert_eq!(v.kind, Kind::Stream);
    assert_eq!(v.filename, "holiday.ts");
    assert_eq!(fs::read(root.join("dl/holiday.ts")).unwrap(), plain.concat(), "joined stream differs");
    assert_eq!(v.total, Some(plain.iter().map(|p| p.len() as u64).sum()));
    assert!(!root.join("dl/holiday.ts.haulparts").exists(), "work folder left behind");
    // Each key is fetched once, however many segments use it.
    assert_eq!(server.hits("/movies/holiday/keys/one.key").len(), 1);
    assert_eq!(server.hits("/movies/holiday/keys/two.key").len(), 1);
    e.shutdown();
}

/// A master playlist with two qualities, fragmented MP4 with byte ranges, separate audio.
fn fmp4_site(server: &Server) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let master = "#EXTM3U\n\
        #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"snd\",NAME=\"English\",DEFAULT=YES,URI=\"audio/en.m3u8\"\n\
        #EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=640x360,AUDIO=\"snd\"\n360/video.m3u8\n\
        #EXT-X-STREAM-INF:BANDWIDTH=3200000,RESOLUTION=1280x720,AUDIO=\"snd\"\n720/video.m3u8\n";
    server.set("/show/ep1/master.m3u8", playlist(master.to_string()));

    let mut outputs = Vec::new();
    for (dir, seed) in [("360", 200u64), ("720", 300), ("audio", 400)] {
        // One file on the server: an init section followed by three fragments.
        let init = noise(800, seed);
        let frags: Vec<Vec<u8>> = (0..3).map(|i| noise(90_000 + i * 1000, seed + 1 + i as u64)).collect();
        let whole: Vec<u8> = [init.clone(), frags.concat()].concat();
        let name = if dir == "audio" { "en" } else { "video" };
        let mut text = format!("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"{name}.mp4\",BYTERANGE=\"800@0\"\n");
        let mut offset = 800;
        for (i, f) in frags.iter().enumerate() {
            // The first range states its offset; the following ones continue from there.
            if i == 0 {
                text += &format!("#EXTINF:4.0,\n#EXT-X-BYTERANGE:{}@{offset}\n{name}.mp4\n", f.len());
            } else {
                text += &format!("#EXTINF:4.0,\n#EXT-X-BYTERANGE:{}\n{name}.mp4\n", f.len());
            }
            offset += f.len();
        }
        text += "#EXT-X-ENDLIST\n";
        server.set(&format!("/show/ep1/{dir}/{name}.m3u8"), playlist(text));
        server.set(&format!("/show/ep1/{dir}/{name}.mp4"), Resource::file(whole.clone()));
        outputs.push(whole);
    }
    let audio = outputs.pop().unwrap();
    let hd = outputs.pop().unwrap();
    let sd = outputs.pop().unwrap();
    (sd, hd, audio)
}

#[test]
fn picks_the_best_quality_and_saves_separate_audio() {
    let root = fresh_dir("hls-master");
    let server = Server::start();
    let (_sd, hd, audio) = fmp4_site(&server);
    let e = engine(&root);
    let id = add(&e, server.url("/show/ep1/master.m3u8"));
    let v = wait(&e, id, 30, done);
    assert_eq!(v.filename, "ep1.mp4");
    assert!(v.quality.as_deref().unwrap().starts_with("720p"), "{:?}", v.quality);
    assert_eq!(fs::read(root.join("dl/ep1.mp4")).unwrap(), hd);
    assert_eq!(fs::read(root.join("dl/ep1.audio.m4a")).unwrap(), audio);
    assert!(v.note.as_deref().unwrap().contains("two files"));
    assert!(server.hits("/show/ep1/360/video.m3u8").is_empty(), "the lower quality should not be touched");
    // Byte ranges were requested, not the whole file each time.
    assert!(server.hits("/show/ep1/720/video.mp4").iter().all(|h| h.header("range").is_some()));
    e.shutdown();
}

#[test]
fn honours_the_preferred_height_and_a_custom_name() {
    let root = fresh_dir("hls-height");
    let server = Server::start();
    let (sd, _hd, _audio) = fmp4_site(&server);
    let e = engine(&root);
    e.set_settings(Settings { stream_max_height: 480, ..e.settings() }).unwrap();
    let id = e
        .add(AddRequest { url: server.url("/show/ep1/master.m3u8"), filename: Some("My Show".into()), ..AddRequest::default() })
        .unwrap();
    let v = wait(&e, id, 30, done);
    assert!(v.quality.as_deref().unwrap().starts_with("360p"));
    assert_eq!(fs::read(root.join("dl/My Show.mp4")).unwrap(), sd);
    assert!(root.join("dl/My Show.audio.m4a").exists());
    e.shutdown();
}

#[test]
fn resumes_a_paused_stream_without_refetching() {
    let root = fresh_dir("hls-resume");
    let server = Server::start();
    let parts: Vec<Vec<u8>> = (0..12).map(|i| noise(60_000, 500 + i as u64)).collect();
    let mut text = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
    for (i, p) in parts.iter().enumerate() {
        text += &format!("#EXTINF:2.0,\npart{i:02}.ts\n");
        server.set(&format!("/talk/part{i:02}.ts"), Resource { ranges: false, throttle: Some(120_000), ..Resource::file(p.clone()) });
    }
    text += "#EXT-X-ENDLIST\n";
    // Served without an .m3u8 address: the content type alone identifies it.
    server.set("/talk/watch", playlist(text));

    let e = engine(&root);
    e.set_settings(Settings { connections: 3, ..e.settings() }).unwrap();
    let id = add(&e, server.url("/talk/watch"));
    wait(&e, id, 30, |v| v.kind == Kind::Stream && v.progress.unwrap_or(0.0) >= 0.25);
    e.pause(&[id]);
    let paused = wait(&e, id, 10, |v| v.status == Status::Paused && v.connections == 0);
    let fraction = paused.progress.unwrap();
    assert!(fraction >= 0.25 && fraction < 1.0, "{fraction}");
    // While paused, the byte count covers finished pieces only (half-fetched ones are dropped).
    assert_eq!(paused.downloaded % 60_000, 0, "paused at {} bytes", paused.downloaded);
    assert!(root.join("dl/watch.ts.haulparts").is_dir());
    let finished_before: Vec<String> = (0..12)
        .map(|i| format!("/talk/part{i:02}.ts"))
        .filter(|p| root.join(format!("dl/watch.ts.haulparts/t0_{:06}.seg", p[10..12].parse::<usize>().unwrap())).exists())
        .collect();
    assert!(!finished_before.is_empty());

    e.resume(&[id]);
    wait(&e, id, 40, done);
    assert_eq!(fs::read(root.join("dl/watch.ts")).unwrap(), parts.concat());
    for path in &finished_before {
        assert_eq!(server.hits(path).len(), 1, "{path} was fetched again after resuming");
    }
    e.shutdown();
}

#[test]
fn refuses_drm_and_live_streams_and_reports_missing_pieces() {
    let root = fresh_dir("hls-refuse");
    let server = Server::start();
    server.set(
        "/drm/index.m3u8",
        playlist("#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://k\",KEYFORMAT=\"com.apple.streamingkeydelivery\"\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".into()),
    );
    server.set("/live/index.m3u8", playlist("#EXTM3U\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n".into()));
    server.set("/holes/index.m3u8", playlist("#EXTM3U\n#EXTINF:4,\nhere.ts\n#EXTINF:4,\nmissing.ts\n#EXT-X-ENDLIST\n".into()));
    server.set("/holes/here.ts", Resource::file(noise(1000, 600)));
    server.set("/badkey/index.m3u8", playlist("#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXTINF:4,\ns.ts\n#EXT-X-ENDLIST\n".into()));
    server.set("/badkey/k", Resource::file(vec![1u8; 16]));
    // Encrypted with a different key than the one the server hands out.
    server.set("/badkey/s.ts", Resource::file(aes128_cbc_encrypt(&[2u8; 16], &[0u8; 16], &noise(5000, 601))));

    let e = engine(&root);
    let cases = [("/drm/index.m3u8", "DRM"), ("/live/index.m3u8", "live stream"), ("/holes/index.m3u8", "404"), ("/badkey/index.m3u8", "key")];
    for (path, expect) in cases {
        let id = add(&e, server.url(path));
        let v = wait(&e, id, 20, |v| v.status == Status::Failed);
        assert!(v.error.as_deref().unwrap().contains(expect), "{path}: {:?}", v.error);
    }
    // Nothing that looks like a finished video was produced.
    let produced: Vec<_> = fs::read_dir(root.join("dl"))
        .map(|d| d.flatten().map(|f| f.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    assert!(produced.iter().all(|n: &String| n.ends_with(".haulparts")), "{produced:?}");
    // The DRM stream's media was never even requested.
    assert!(server.hits("/drm/a.ts").is_empty());
    e.shutdown();
}
