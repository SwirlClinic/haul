//! A small command-line front end to the engine. Handy for scripting and for testing the
//! engine without the desktop app.

use haul_engine::{AddRequest, Engine, EngineConfig, Event, Settings, Status, View};
use std::path::PathBuf;
use std::time::Duration;

const HELP: &str = "haul-cli — download files with Haul's engine

USAGE
  haul-cli get <url>... [options]     download one or more files or HLS streams
  haul-cli grab <url|text> [--scan]   list the links in some text, or on a page with --scan
  haul-cli sizes <url>...             ask servers for size and name without downloading

OPTIONS for get
  -o, --dir <folder>        where to save (default: current folder)
  -n, --name <file name>    save under this name (single URL only)
  -c, --connections <n>     connections per download (default 8)
  -l, --limit <KiB/s>       speed limit, 0 for none
      --checksum <digest>   expected digest: hex, or sha256:<hex>
      --referer <url>       send this Referer
      --max-height <px>     for streams: best quality up to this height
      --state <folder>      keep state here, so an interrupted run can be resumed
";

fn human(n: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{v:.0} {}", UNITS[u])
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

fn line(v: &View) -> String {
    let pct = v.progress.map(|p| format!("{:5.1}%", p * 100.0)).unwrap_or_else(|| "   ?  ".into());
    let total = v.total.map(|t| human(t as f64)).unwrap_or_else(|| "?".into());
    let eta = v.eta_secs.map(|s| format!(" eta {s}s")).unwrap_or_default();
    format!(
        "[{}] {pct} {} / {total} at {}/s, {} conn{eta}  {}",
        v.id,
        human(v.downloaded as f64),
        human(v.speed),
        v.connections,
        v.filename
    )
}

fn fail(msg: &str) -> ! {
    eprintln!("haul-cli: {msg}");
    std::process::exit(2);
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{HELP}");
        return;
    }
    let command = args.remove(0);
    let mut positional: Vec<String> = Vec::new();
    let mut dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let (mut name, mut checksum, mut referer, mut state) = (None, None, None, None::<PathBuf>);
    let (mut connections, mut limit, mut max_height, mut scan) = (8u32, 0u64, 0u32, false);
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut value = |flag: &str| it.next().unwrap_or_else(|| fail(&format!("{flag} needs a value")));
        match a.as_str() {
            "-o" | "--dir" => dir = PathBuf::from(value(&a)),
            "-n" | "--name" => name = Some(value(&a)),
            "-c" | "--connections" => connections = value(&a).parse().unwrap_or_else(|_| fail("--connections needs a number")),
            "-l" | "--limit" => limit = value(&a).parse().unwrap_or_else(|_| fail("--limit needs a number")),
            "--checksum" => checksum = Some(value(&a)),
            "--referer" => referer = Some(value(&a)),
            "--max-height" => max_height = value(&a).parse().unwrap_or_else(|_| fail("--max-height needs a number")),
            "--state" => state = Some(PathBuf::from(value(&a))),
            "--scan" => scan = true,
            _ if a.starts_with('-') => fail(&format!("unknown option {a}")),
            _ => positional.push(a),
        }
    }
    if positional.is_empty() {
        fail("nothing to do; see --help");
    }

    let temp_state = state.is_none();
    let state_dir = state.unwrap_or_else(|| std::env::temp_dir().join(format!("haul-cli-{}", std::process::id())));
    let engine = Engine::new(EngineConfig::new(&state_dir, &dir), |event| {
        if let Event::Progress(views) = event {
            for v in &views {
                eprintln!("{}", line(v));
            }
        }
    })
    .unwrap_or_else(|e| fail(&e));
    let finish = |code: i32| -> ! {
        engine.shutdown();
        if temp_state {
            let _ = std::fs::remove_dir_all(&state_dir);
        }
        std::process::exit(code);
    };

    match command.as_str() {
        "grab" => {
            let result = engine.block_on(engine.grab(positional.join(" "), scan));
            for p in &result.pages {
                match &p.error {
                    Some(e) => eprintln!("! {}: {e}", p.url),
                    None => eprintln!("# {} — {} ({} links)", p.url, p.title.as_deref().unwrap_or("untitled"), p.found),
                }
            }
            for l in &result.links {
                println!("{:9} {}", l.category, l.url);
            }
            finish(0);
        }
        "sizes" => {
            let infos = engine.block_on(engine.probe_links(positional.into_iter().map(|u| (u, None)).collect()));
            for i in &infos {
                match &i.error {
                    Some(e) => println!("{}\n  error: {e}", i.url),
                    None => println!(
                        "{}\n  size: {}  resumable: {}  name: {}  type: {}",
                        i.url,
                        i.size.map(|s| human(s as f64)).unwrap_or_else(|| "unknown".into()),
                        i.resumable,
                        i.filename.as_deref().unwrap_or("-"),
                        i.content_type.as_deref().unwrap_or("-")
                    ),
                }
            }
            finish(0);
        }
        "get" => {
            let _ = engine.set_settings(Settings {
                download_dir: dir.clone(),
                connections,
                speed_limit: limit * 1024,
                stream_max_height: max_height,
                max_active: 4,
                ..engine.settings()
            });
            if name.is_some() && positional.len() > 1 {
                fail("--name only works with a single URL");
            }
            for url in &positional {
                let req = AddRequest {
                    url: url.clone(),
                    filename: name.clone(),
                    checksum: checksum.clone(),
                    headers: referer.iter().map(|r| ("Referer".to_string(), r.clone())).collect(),
                    ..AddRequest::default()
                };
                match engine.add(req) {
                    Ok(_) => {}
                    // With --state, a link from an earlier run is simply continued.
                    Err(e) if e.contains("already in the list") => {}
                    Err(e) => eprintln!("! {url}: {e}"),
                }
            }
            engine.resume_all();
            loop {
                std::thread::sleep(Duration::from_millis(200));
                let views = engine.list();
                if views.iter().all(|v| matches!(v.status, Status::Completed | Status::Failed | Status::Paused)) {
                    let mut code = 0;
                    for v in &views {
                        match v.status {
                            Status::Completed => {
                                let sum = v.checksum.as_ref().filter(|c| c.ok == Some(true)).map(|c| format!(" ({} verified)", c.algo)).unwrap_or_default();
                                println!("done    {} ({}){sum}", v.path.as_deref().unwrap_or(&v.filename), human(v.downloaded as f64));
                                if let Some(n) = &v.note {
                                    println!("        {n}");
                                }
                            }
                            _ => {
                                code = 1;
                                println!("FAILED  {}: {}", v.url, v.error.as_deref().unwrap_or("stopped"));
                            }
                        }
                    }
                    finish(code);
                }
            }
        }
        other => fail(&format!("unknown command \"{other}\"; see --help")),
    }
}
