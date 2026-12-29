# Haul

![Haul downloading three files, one paused](docs/screenshot.png)

[![tests](https://github.com/SwirlClinic/haul/actions/workflows/test.yml/badge.svg)](https://github.com/SwirlClinic/haul/actions/workflows/test.yml)

A download manager you can read. Haul does what JDownloader, Internet Download Manager and
Free Download Manager are used for, in a code base small enough for one person to read from
end to end.

> **Status: version 0.1.** New, and so far used by one person on one Mac. You can
> [download a build](#download) that GitHub made from this source, or
> [build it yourself](#build-it-yourself). Read [Limits](#limits) before relying on it.

- **Fast, resumable downloads.** Files are split into byte ranges fetched over parallel
  connections. A connection that finishes early takes over half of the largest remaining
  range, so no connection sits idle.
- **Pause, quit, crash, carry on.** Progress is flushed to disk and saved every few seconds.
  After a pause, a quit or a crash, a download continues from where it was. A download that
  was running when the app closed resumes by itself at the next launch.
- **Integrity.** Give an expected MD5, SHA-1, SHA-256 or SHA-512 and the file only gets its
  real name once it matches. Finished files can be verified at any time. If a file changes on
  the server between sessions, Haul notices (ETag / Last-Modified) and refuses to splice the
  two versions together.
- **Queue.** Run a chosen number of downloads at once, reorder the rest, limit total speed.
- **Link grabber.** Paste text and Haul picks out the links; or give it a page address and it
  lists the files that page links to, by type, with sizes on request.
- **Streams.** HLS (`.m3u8`) video is downloaded piece by piece and joined into one file,
  including AES-128 encrypted streams whose playlist hands out the key.
- **Hosting sites.** FileKeeper links work directly: Haul reads the file page and asks the
  site for the file the way the page's own Download button does. Sign in with your account
  under Settings and the site's waiting time for free downloads no longer applies.

## Why you can trust it

**It only talks to the servers you point it at.** No telemetry, no update check, no Haul
account, no analytics, no bundled offers. Start it with no downloads and it makes no network
request.

**The page cannot do anything on its own.** The interface is three static files (`ui/`) with no
framework, no bundler and no npm packages. It runs under a content security policy that
forbids inline and evaluated scripts and all network access, and it has been granted no file,
shell, clipboard or dialog API. It can only call the 22 commands listed in
`src-tauri/src/main.rs`. Text from servers (file names, addresses, error messages, page
titles) is inserted as text, never as HTML.

**Servers cannot choose where files go.** Names from servers are reduced to a single safe
path component: no folders, no `..`, no hidden files, no device names, no invisible
characters that disguise an extension. Existing files are never overwritten; a clash gets
` (1)`, ` (2)`, and so on.

**Nothing is opened or run for you.** Opening a file always takes your click, and programs and
installers ask for confirmation first. On macOS, downloads carry the system quarantine mark,
so Gatekeeper checks downloaded apps exactly as it does for a browser download.

**Web pages are read, not run.** The link grabber scans a page's text with a small tokenizer.
No script from the page is executed and nothing is rendered.

**No DRM circumvention.** Copy-protected streams (FairPlay, Widevine, SAMPLE-AES) are detected
and refused.

**Site accounts stay yours.** When you sign in to a hosting site, your password goes to that
site once and is then dropped: it is never written to disk. Haul keeps the session the site
returns and sends it to that site only, never to the server a file finally comes from or to
any other host, and never over plain http. A wait the site imposes is kept, not skipped, and
a captcha is never solved or worked around: the download stops and says why.

**One instance, private state.** A lock file stops two copies sharing one list. The state file
is readable by your user only, and written atomically so a crash can never leave it half
written.

### What is ours and what is not

| Part | Lines | Written here |
| --- | --- | --- |
| `engine/` — downloads, streams, link grabber, hosting sites, queue, persistence, command-line tool | about 5,400 including unit tests, plus 1,500 of end-to-end tests | yes |
| `src-tauri/` — window and commands | about 300 | yes |
| `ui/` — interface | about 1,700 | yes |

Third-party code, all open source and pinned in `Cargo.lock`:

| Crate | Used for |
| --- | --- |
| `tauri` + its three official plugins (dialog, opener, clipboard) | the window, folder picker, "show in folder", optional clipboard watching |
| `reqwest` (with `rustls`) | HTTP and TLS, checking certificates against your system's trust store |
| `tokio` | async runtime |
| `serde`, `serde_json`, `url` | state file and address parsing |
| `sha2`, `sha1`, `md-5`, `aes` (RustCrypto) | checksums and AES-128; cryptographic primitives are deliberately not hand-written |

Tauri brings a large tree of transitive crates (windowing, WebView bindings, and so on): the
macOS build compiles about 360 crates in all, of which about 140 are behind the engine. To
review exactly what gets compiled:

```bash
cargo tree -p haul -e normal --target all
```

```bash
cargo vendor
```

The engine has no dependency on Tauri: `cargo tree -p haul-engine` shows the much smaller set
that touches your downloads, and `haul-cli` runs that engine with no interface at all.

## Download

Builds for macOS, Windows and Linux are on the
[releases page](https://github.com/SwirlClinic/haul/releases/latest). Nobody uploads them by
hand: GitHub's machines make them from the tagged source by following
[`.github/workflows/release.yml`](.github/workflows/release.yml), and start each one once to
check that it runs.

They are **not signed with a paid Apple or Microsoft certificate**, so macOS and Windows warn
before the first launch.

| System | File | First launch |
| --- | --- | --- |
| macOS, Apple Silicon and Intel | `Haul_…_universal.dmg` | Drag Haul to Applications and open it. macOS says it could not verify the app. Open System Settings → Privacy & Security, find the message about Haul and choose **Open Anyway**. Needed once. |
| Windows 10 and 11, 64-bit | `Haul_…_x64-setup.exe` | Windows says it protected your PC. Choose **More info**, then **Run anyway**. Installs for your user only, no administrator rights. |
| Debian, Ubuntu and relatives | `Haul_…_amd64.deb` | `sudo apt install ./Haul_…_amd64.deb` |
| Fedora, openSUSE and relatives | `Haul-…-1.x86_64.rpm` | `sudo dnf install ./Haul-…-1.x86_64.rpm` |

On Windows, Haul draws its window with Microsoft's WebView2, which Windows 11 and an
up-to-date Windows 10 already have. The installer does not download it, or anything else.

### Check that a download is the file built here

Each release has a `SHA256SUMS.txt` to compare against. Better, GitHub keeps a signed record
of which commit and which run of the workflow produced each file. The
[GitHub command-line tool](https://cli.github.com) checks a download against it:

```bash
gh attestation verify Haul_0.1.0_universal.dmg --repo SwirlClinic/haul
```

A build still asks you to trust GitHub's machines and the compilers on them. If you would
rather trust only what you can read, build it yourself.

## Build it yourself

Needs Rust 1.92 or newer and, for bundling, Node (only for the Tauri command-line tool). On
Linux and Windows the window also needs the system packages listed in Tauri's
[prerequisites](https://tauri.app/start/prerequisites/).

```bash
git clone https://github.com/SwirlClinic/haul.git
```

```bash
cd haul
```

```bash
npm install
```

```bash
npm run dev
```

```bash
npm run build
```

`npm run dev` opens the app straight from the source. `npm run build` produces the app bundle
under `target/release/bundle/`. The interface is static, so `cargo run -p haul` works too,
without Node.

Set `HAUL_STATE_DIR` and `HAUL_DOWNLOAD_DIR` to try things out without touching your real
list and Downloads folder.

### Command line

```bash
cargo run --release -p haul-engine --bin haul-cli -- get https://example.com/file.iso -c 8 --checksum sha256:…
```

```bash
cargo run --release -p haul-engine --bin haul-cli -- grab https://example.com/downloads/ --scan
```

`haul-cli --help` lists everything. With `--state <folder>` an interrupted `get` continues
when run again.

### Tests

```bash
cargo test -p haul-engine
```

50 tests, no internet needed. Every change is tested on GitHub on Linux, macOS and Windows
(48 on Windows: two check Unix file permissions).

The tests run the engine against a small local web server (`engine/tests/common/mod.rs`) that
can throttle, drop connections, refuse extra connections, ignore byte ranges and change a
file between requests. Covered, among others: parallel ranges,
pause and resume, resume after a simulated crash and after a clean quit, flaky and
connection-limited servers, servers without range support, checksums, a file that changed on
the server, the speed limit, queue order, hostile file names, never overwriting, the link
grabber, HLS with AES-128, byte ranges, separate audio, resume, DRM and live-stream refusal,
and hosting-site support against a stand-in that serves the same sign-in form, file page and
download form as FileKeeper (sign-in, a kept wait, captcha refusal, an expired link renewed
on resume, the session staying on the site, and the different ways a signed-in file page can
be laid out).

## Using it

- **Add links**: the button, `Ctrl/⌘ N`, paste anywhere in the window, or drop a link on it.
- **Scan pages for files** in the same dialog lists what a page links to. Tick what you want.
- Click a row to select it (`Shift`/`Ctrl/⌘` for several), right-click for everything else.
  `Space` pauses or resumes, `Delete` removes, `Enter` opens a finished file.
- The bar under a download shows each connection's byte range filling in.
- **Settings** (`Ctrl/⌘ ,`): folder, simultaneous downloads, connections per download, speed
  limit, retries, stream quality, clipboard watching (off by default; while off the clipboard
  is never read), and accounts for hosting sites.

## Where things live

```
engine/src/
  engine.rs    the list, scheduler, checkpoints, public API
  http.rs      probing, byte ranges, work stealing, resume, verification
  hls.rs       playlists, AES-128, joining segments
  grab.rs      links in text and HTML
  sites.rs     hosting sites: account sign-in, file page to file
  names.rs     safe file names, reserving names on disk
  net.rs       HTTP client, retries, error wording
  limiter.rs   speed limit      checksum.rs  hashes      store.rs  state file
  bin/haul-cli.rs
src-tauri/     window, commands, permissions (capabilities/default.json), CSP (tauri.conf.json)
ui/            index.html, styles.css, app.js
```

State is one JSON file, `state.json`, in the app's data folder (shown at the bottom of
Settings). If Haul cannot read a hosting site's page, it keeps one private copy of that page
there (`unread-page-<site>.html`, replaced each time) so the cause can be found. Unfinished
files are `name.ext.part` next to where the finished file will be; unfinished streams keep
their pieces in `name.ext.haulparts/`.

## Limits

- A stream whose sound is a separate track is saved as two files (video, and
  `name.audio.m4a`). Joining them needs a muxer, which Haul does not include;
  `ffmpeg -i video.mp4 -i video.audio.m4a -c copy joined.mp4` does it.
- A paused stream resumes at the last finished piece; half-fetched pieces are fetched again.
- Live streams, MPEG-DASH and BitTorrent are not supported. Captchas are never solved.
- FileKeeper is the only hosting site Haul knows so far. Signed-in downloads from the real
  site have been checked by hand: two files of about 10 GB each, both finished at the size
  the site reported. The signed-out path, with its wait, has only been run against the local
  stand-in the tests use. Files with their own password on the site are not supported.
- A site session is stored in `state.json` (private to your user) until you sign out or it
  expires; after that, sign in again.
- No browser extension yet. Copy a link and paste it, or switch on clipboard watching.
- Addresses and extra headers (which may include cookies or `user:password@`) are stored in
  `state.json` as they were entered.
- The engine's tests pass on Linux, macOS and Windows. The Mac app on Apple Silicon is the
  one in daily use. The Windows and Linux builds are started once on GitHub's machines each
  time they are made, and the build fails if the app does not come up, but nobody has used
  them by hand yet. The Intel half of the Mac build and the `.rpm` have not been run at all.
- `Cargo.lock` pins Tauri to the newest releases that build with Rust 1.92. After upgrading
  Rust, `cargo update` moves to the latest.

## What it is for

Haul fetches what you point it at, the way a browser would, only faster and more patiently.
Whether you may download a particular file is between you, the site and whoever owns the
file. Haul does not get around the things sites use to decide that: copy protection is
refused, captchas are not solved, a wait a site imposes is kept, and a paid account is only
ever used on the site it belongs to.

## Problems and security

Bugs and sites that stopped working are welcome as
[issues](https://github.com/SwirlClinic/haul/issues). For anything that could put people who
use Haul at risk, see [SECURITY.md](SECURITY.md) and report it privately first.

## Licence

[MIT](LICENSE). The crates Haul depends on keep their own licences.
