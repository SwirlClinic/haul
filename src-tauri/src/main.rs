//! Haul's desktop shell: a window, and a thin set of commands in front of the engine.
//!
//! The page (ui/) can call exactly the commands listed in `main()` and nothing else. Folder
//! pickers, opening files and the clipboard are used from here in Rust; the page is given
//! no file-system, shell or network access of its own.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use haul_engine::{
    names, AccountView, AddRequest, Checksum, Engine, EngineConfig, Event, GrabResult, LinkInfo, Position, Settings,
    View,
};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, RunEvent, State};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use tauri_plugin_opener::OpenerExt;

type Eng<'a> = State<'a, Arc<Engine>>;

#[derive(Serialize)]
struct Added {
    url: String,
    id: Option<u64>,
    error: Option<String>,
}

#[derive(Serialize)]
struct Info {
    version: &'static str,
    state_dir: String,
}

struct Paths {
    state_dir: PathBuf,
}

#[tauri::command(async)]
fn list(engine: Eng) -> Vec<View> {
    engine.list()
}

#[tauri::command(async)]
fn add(engine: Eng, items: Vec<AddRequest>) -> Vec<Added> {
    let urls: Vec<String> = items.iter().map(|i| i.url.clone()).collect();
    engine
        .add_many(items)
        .into_iter()
        .zip(urls)
        .map(|(result, url)| match result {
            Ok(id) => Added { url, id: Some(id), error: None },
            Err(e) => Added { url, id: None, error: Some(e) },
        })
        .collect()
}

#[tauri::command(async)]
fn pause(engine: Eng, ids: Vec<u64>) {
    engine.pause(&ids);
}

#[tauri::command(async)]
fn resume(engine: Eng, ids: Vec<u64>) {
    engine.resume(&ids);
}

#[tauri::command(async)]
fn restart(engine: Eng, ids: Vec<u64>) {
    engine.restart(&ids);
}

#[tauri::command(async)]
fn remove(engine: Eng, ids: Vec<u64>, delete_files: bool) {
    engine.remove(&ids, delete_files);
}

#[tauri::command(async)]
fn pause_all(engine: Eng) {
    engine.pause_all();
}

#[tauri::command(async)]
fn resume_all(engine: Eng) {
    engine.resume_all();
}

#[tauri::command(async)]
fn clear_completed(engine: Eng) {
    engine.clear_completed();
}

#[tauri::command(async)]
fn reorder(engine: Eng, id: u64, to: Position) {
    engine.reorder(id, to);
}

#[tauri::command(async)]
fn get_settings(engine: Eng) -> Settings {
    engine.settings()
}

#[tauri::command(async)]
fn set_settings(engine: Eng, settings: Settings) -> Result<Settings, String> {
    engine.set_settings(settings)
}

#[tauri::command]
async fn grab(engine: Eng<'_>, text: String, scan: bool) -> Result<GrabResult, String> {
    Ok(engine.grab(text, scan).await)
}

#[tauri::command]
async fn probe_links(engine: Eng<'_>, links: Vec<(String, Option<String>)>) -> Result<Vec<LinkInfo>, String> {
    Ok(engine.probe_links(links).await)
}

#[tauri::command]
async fn checksum(engine: Eng<'_>, id: u64, spec: String) -> Result<Checksum, String> {
    engine.checksum(id, &spec).await
}

#[tauri::command(async)]
fn accounts(engine: Eng) -> Vec<AccountView> {
    engine.accounts()
}

/// Sign in to a hosting site. The password passes through here once and is not kept.
#[tauri::command]
async fn sign_in(engine: Eng<'_>, site: String, login: String, password: String) -> Result<AccountView, String> {
    engine.sign_in(&site, login, password).await
}

#[tauri::command(async)]
fn sign_out(engine: Eng, site: String) -> Vec<AccountView> {
    engine.sign_out(&site);
    engine.accounts()
}

/// Open a finished download with the system's default application. Only ever called
/// because the user clicked "Open"; nothing is opened automatically.
#[tauri::command(async)]
fn open_file(app: AppHandle, engine: Eng, id: u64) -> Result<(), String> {
    let view = engine.get(id).ok_or("That download is no longer in the list")?;
    let path = view.path.ok_or("The file isn't finished yet")?;
    if !Path::new(&path).exists() {
        return Err("The file is no longer there (it was moved or deleted)".to_string());
    }
    app.opener().open_path(path, None::<&str>).map_err(|e| e.to_string())
}

/// Show a download in the file manager.
#[tauri::command(async)]
fn reveal(app: AppHandle, engine: Eng, id: u64) -> Result<(), String> {
    let view = engine.get(id).ok_or("That download is no longer in the list")?;
    match view.path.filter(|p| Path::new(p).exists()) {
        Some(path) => app.opener().reveal_item_in_dir(path).map_err(|e| e.to_string()),
        None => app.opener().open_path(view.dir, None::<&str>).map_err(|e| e.to_string()),
    }
}

#[tauri::command]
async fn pick_folder(app: AppHandle, start: Option<String>) -> Option<String> {
    let mut dialog = app.dialog().file().set_title("Choose a folder for downloads");
    if let Some(dir) = start.filter(|s| !s.is_empty() && Path::new(s).is_dir()) {
        dialog = dialog.set_directory(dir);
    }
    dialog.blocking_pick_folder().map(|p| p.to_string())
}

#[tauri::command]
fn info(paths: State<Paths>) -> Info {
    Info { version: env!("CARGO_PKG_VERSION"), state_dir: paths.state_dir.display().to_string() }
}

/// While the user has clipboard watching switched on, tell the page when links to files
/// are copied. The clipboard is not read at all while the setting is off.
fn watch_clipboard(app: AppHandle, engine: Arc<Engine>) {
    std::thread::spawn(move || {
        let mut last: Option<String> = None;
        let mut watching = false;
        loop {
            std::thread::sleep(Duration::from_millis(1000));
            if !engine.settings().clipboard_watch {
                watching = false;
                continue;
            }
            let Ok(text) = app.clipboard().read_text() else { continue };
            if !watching {
                // Whatever was copied before watching began is not news.
                watching = true;
                last = Some(text);
                continue;
            }
            if last.as_deref() == Some(text.as_str()) {
                continue;
            }
            last = Some(text.clone());
            if text.len() > 200_000 {
                continue;
            }
            let files: Vec<String> = haul_engine::urls_in_text(&text)
                .into_iter()
                .filter(|u| {
                    tauri::Url::parse(u)
                        .ok()
                        .and_then(|p| names::extension(p.path()))
                        .map(|ext| names::category_for_ext(&ext) != "page")
                        .unwrap_or(false)
                })
                .collect();
            if !files.is_empty() {
                let _ = app.emit("clipboard-links", files);
            }
        }
    });
}

fn main() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .setup(|app| {
            let handle = app.handle().clone();
            // HAUL_STATE_DIR / HAUL_DOWNLOAD_DIR let a test run keep away from real data.
            let state_dir = match std::env::var_os("HAUL_STATE_DIR") {
                Some(dir) => PathBuf::from(dir),
                None => app.path().app_data_dir()?,
            };
            let download_dir = match std::env::var_os("HAUL_DOWNLOAD_DIR") {
                Some(dir) => PathBuf::from(dir),
                None => app.path().download_dir().or_else(|_| app.path().home_dir())?,
            };
            app.manage(Paths { state_dir: state_dir.clone() });
            let emitter = handle.clone();
            let engine = Engine::new(EngineConfig::new(state_dir, download_dir), move |event| {
                let _ = match event {
                    Event::Snapshot(views) => emitter.emit("snapshot", views),
                    Event::Progress(views) => emitter.emit("progress", views),
                };
            });
            match engine {
                Ok(engine) => {
                    let engine = Arc::new(engine);
                    watch_clipboard(handle, engine.clone());
                    app.manage(engine);
                }
                Err(message) => {
                    if let Some(window) = app.get_webview_window("main") {
                        let _ = window.hide();
                    }
                    app.dialog()
                        .message(message)
                        .title("Haul can't start")
                        .kind(MessageDialogKind::Error)
                        .show(move |_| handle.exit(1));
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            list,
            add,
            pause,
            resume,
            restart,
            remove,
            pause_all,
            resume_all,
            clear_completed,
            reorder,
            get_settings,
            set_settings,
            grab,
            probe_links,
            checksum,
            accounts,
            sign_in,
            sign_out,
            open_file,
            reveal,
            pick_folder,
            info
        ])
        .build(tauri::generate_context!())
        .expect("Haul could not start");

    app.run(|handle, event| {
        if let RunEvent::Exit = event {
            // Stop connections, flush files and save progress before the process ends.
            if let Some(engine) = handle.try_state::<Arc<Engine>>() {
                engine.shutdown();
            }
        }
    });
}
