//! DropDL Studio: a native window (Tauri + the system WebView) around a Rust engine. No Python, no console windows.
pub mod analysis;
pub mod api;
pub mod core;
pub mod editor;
pub mod engine;
pub mod hardware;
pub mod library;
pub mod localsend;
pub mod phone;
pub mod stream;
pub mod studio;
pub mod subscriptions;
pub mod tools;
pub mod transcripts;

use engine::Engine;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tauri::{Emitter, Manager, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use tauri_plugin_opener::OpenerExt;

pub const PORT: u16 = 17321;

/// Serve the API and the interface on 127.0.0.1. Returns once the port is bound, or an error if it is taken.
pub fn start_server(engine: Arc<Engine>, port: u16) -> Result<(), String> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", port)).map_err(|_| format!("Port {port} is in use"))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    std::thread::Builder::new().name("api".into()).spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().expect("runtime");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("listener");
            axum::serve(listener, api::router(engine)).await.expect("server");
        });
    }).map_err(|e| e.to_string())?;
    Ok(())
}

// The interface was written for pywebview's `window.pywebview.api`; this shim gives it the same functions.
const BRIDGE: &str = r#"
(() => {
  // Tauri rejects with a plain string: turn it into an Error so the interface shows the real reason.
  const call = (name) => (...args) => window.__TAURI_INTERNALS__.invoke('bridge', { name, args })
    .catch((e) => { throw new Error(typeof e === 'string' ? e : (e && e.message) || String(e)); });
  const names = ['choose_folder','choose_export_folder','open_folder','choose_media_files','choose_cookies','open_downloaded','open_library',
    'reveal_library','locate_media','open_player','dock_player','close_player','open_editor','open_project','close_editor','export_diagnostics','launch_repair'];
  window.pywebview = { api: Object.fromEntries(names.map(n => [n, call(n)])) };
  const ready = () => window.dispatchEvent(new Event('pywebviewready'));
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', ready); else setTimeout(ready, 0);
})();
"#;

struct App { engine: Arc<Engine>, base: String }

fn arg_str(args: &[Value], i: usize) -> Option<String> { args.get(i).and_then(|v| v.as_str()).map(String::from) }

fn open_media(app: &tauri::AppHandle, path: &str) -> Result<Value, String> {
    let p = PathBuf::from(path);
    if !p.is_file() { return Err("The media file was moved or removed.".into()); }
    let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if !["mp4", "mkv", "webm", "mov", "mp3", "m4a", "aac", "wav", "flac", "ogg", "opus"].contains(&ext.as_str()) { return Err("Only media can be opened.".into()); }
    app.opener().open_path(path, None::<&str>).map_err(|e| e.to_string())?;
    Ok(json!(true))
}

#[tauri::command]
async fn bridge(app: tauri::AppHandle, window: tauri::WebviewWindow, state: tauri::State<'_, App>, name: String, args: Vec<Value>) -> Result<Value, String> {
    let e = state.engine.clone();
    let job_file = |id: &str| -> Result<String, String> {
        e.jobs.get(id).filter(|j| j.status == "completed").and_then(|j| j.filename).ok_or_else(|| "The downloaded media is not ready.".into())
    };
    let media_path = |id: &str| -> Result<String, String> {
        e.library.get(id).filter(|r| r["exists"].as_bool().unwrap_or(false)).and_then(|r| r["path"].as_str().map(String::from)).ok_or_else(|| "The media file was moved or removed.".into())
    };
    match name.as_str() {
        "choose_folder" | "choose_export_folder" => {
            let key = if name == "choose_folder" { "download_directory" } else { "export_directory" };
            let current = PathBuf::from(e.settings.str(key));
            let Some(folder) = app.dialog().file().set_directory(&current).blocking_pick_folder() else { return Ok(Value::Null) };
            let path = folder.into_path().map_err(|e| e.to_string())?;
            let mut changes = Map::new();
            changes.insert(key.into(), json!(path.to_string_lossy()));
            let mut s = e.settings.change(changes)?;
            s.insert("native_folder_picker".into(), json!(true));
            Ok(Value::Object(s))
        }
        "open_folder" => {
            let folder = match arg_str(&args, 0) {
                Some(id) => {
                    let file = PathBuf::from(job_file(&id)?);
                    // Open Explorer with the file itself selected, not just its folder.
                    if file.is_file() { app.opener().reveal_item_in_dir(&file).map_err(|e| e.to_string())?; return Ok(json!(true)); }
                    file.parent().map(PathBuf::from).unwrap_or_default()
                }
                None => PathBuf::from(e.settings.str("download_directory")),
            };
            if !folder.is_dir() { return Err("The folder does not exist.".into()); }
            app.opener().open_path(folder.to_string_lossy(), None::<&str>).map_err(|e| e.to_string())?;
            Ok(json!(true))
        }
        "choose_media_files" => {
            let picked = app.dialog().file().add_filter("Media", &["mp4", "mkv", "webm", "mov", "avi", "m4v", "mp3", "m4a", "aac", "wav", "flac", "ogg", "opus"]).blocking_pick_files();
            let paths: Vec<String> = picked.unwrap_or_default().into_iter().filter_map(|f| f.into_path().ok()).map(|p| p.to_string_lossy().to_string()).collect();
            if paths.is_empty() { return Ok(json!({"files": [], "errors": []})); }
            Ok(tauri::async_runtime::spawn_blocking(move || api::import_files(&e, paths)).await.map_err(|e| e.to_string())?)
        }
        "choose_cookies" => {
            let Some(file) = app.dialog().file().add_filter("Cookie file", &["txt"]).blocking_pick_file() else { return Ok(Value::Null) };
            let path = file.into_path().map_err(|e| e.to_string())?;
            api::import_cookies(&e, &path.to_string_lossy())
        }
        "open_downloaded" => open_media(&app, &job_file(&arg_str(&args, 0).unwrap_or_default())?),
        "open_library" => open_media(&app, &media_path(&arg_str(&args, 0).unwrap_or_default())?),
        "reveal_library" => {
            let path = media_path(&arg_str(&args, 0).unwrap_or_default())?;
            app.opener().reveal_item_in_dir(&path).map_err(|e| e.to_string())?;
            Ok(json!(true))
        }
        "locate_media" => {
            let id = arg_str(&args, 0).unwrap_or_default();
            let Some(file) = app.dialog().file().blocking_pick_file() else { return Ok(Value::Null) };
            let path = file.into_path().map_err(|e| e.to_string())?;
            let info = tools::probe(&path, &e.root)?;
            let _ = std::fs::remove_file(e.root.join("thumbnails").join(format!("{id}-poster.jpg")));
            e.library.relink(&id, &path, info)
        }
        "open_player" => {
            let key = arg_str(&args, 0).ok_or("Invalid media identity.")?;
            let (kind, id) = key.split_once(':').ok_or("Invalid media identity.")?;
            if !id.chars().all(|c| c.is_ascii_alphanumeric()) { return Err("Invalid media identity.".into()); }
            if kind == "job" { job_file(id)?; } else if kind == "library" { media_path(id)?; } else { return Err("Invalid media identity.".into()); }
            let label = format!("player-{}", key.replace(':', "-"));
            if let Some(existing) = app.get_webview_window(&label) { let _ = existing.set_focus(); return Ok(json!(true)); }
            let lang = arg_str(&args, 1).filter(|l| l == "ar").unwrap_or_else(|| "en".into());
            let (time, rate) = (args.get(2).and_then(|v| v.as_f64()).unwrap_or(0.0), args.get(3).and_then(|v| v.as_f64()).unwrap_or(1.0));
            let url = format!("{}/?player={}&lang={lang}&time={time}&rate={rate}", state.base, key);
            WebviewWindowBuilder::new(&app, label, WebviewUrl::External(url.parse().map_err(|_| "Invalid player address.")?))
                .title("DropDL Player").disable_drag_drop_handler().inner_size(640.0, 500.0).min_inner_size(420.0, 320.0).initialization_script(BRIDGE)
                .build().map_err(|e| e.to_string())?;
            Ok(json!(true))
        }
        "dock_player" => {
            let key = window.label().strip_prefix("player-").map(|k| k.replacen('-', ":", 1)).ok_or("This player is already attached.")?;
            let detail = json!({"key": key, "time": args.first().and_then(|v| v.as_f64()).unwrap_or(0.0), "rate": args.get(1).and_then(|v| v.as_f64()).unwrap_or(1.0)});
            if let Some(main) = app.get_webview_window("main") {
                let _ = main.eval(&format!("window.dispatchEvent(new CustomEvent('dropdl-player-docked',{{detail:{detail}}}))"));
            }
            let _ = window.close();
            Ok(json!(true))
        }
        "close_player" | "close_editor" => { let _ = window.close(); Ok(json!(true)) }
        "open_editor" | "open_project" => {
            let id = arg_str(&args, 0).ok_or("Invalid project.")?;
            let lang = arg_str(&args, 1).filter(|l| l == "ar").unwrap_or_else(|| "en".into());
            let time = args.get(2).and_then(|v| v.as_f64()).filter(|t| t.is_finite() && *t > 0.0);
            let (param, label) = if name == "open_editor" {
                if !id.chars().all(|c| c.is_ascii_alphanumeric()) { return Err("Choose a completed local media file.".into()); }
                let file = job_file(&id).map_err(|_| "Choose a completed local media file.")?;
                if !std::path::Path::new(&file).is_file() { return Err("Choose a completed local media file.".into()); }
                ("editor", format!("editor-job-{id}"))
            } else {
                if !(id.len() == 21 && id.starts_with('p') && id[1..].chars().all(|c| c.is_ascii_hexdigit())) { return Err("Invalid project.".into()); }
                ("project", format!("editor-project-{id}"))
            };
            if let Some(existing) = app.get_webview_window(&label) { let _ = existing.unminimize(); let _ = existing.set_focus(); return Ok(json!(true)); }
            let mut url = format!("{}/?{param}={id}&lang={lang}", state.base);
            if let Some(t) = time { url.push_str(&format!("&t={t:.2}")); }
            let window = WebviewWindowBuilder::new(&app, label, WebviewUrl::External(url.parse().map_err(|_| "Invalid editor address.")?))
                .title("DropDL Clip Studio").inner_size(1440.0, 960.0).min_inner_size(1000.0, 720.0).initialization_script(BRIDGE)
                .build().map_err(|e| e.to_string())?;
            // Files dragged in from Explorer arrive as real paths and are imported, as in DropDL 3.0.
            let (target, engine) = (window.clone(), e.clone());
            window.on_window_event(move |event| {
                if let tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Drop { paths, .. }) = event {
                    let (target, engine) = (target.clone(), engine.clone());
                    let paths: Vec<String> = paths.iter().map(|p| p.to_string_lossy().to_string()).collect();
                    std::thread::spawn(move || {
                        let result = if paths.len() > 100 { json!({"files": [], "errors": [{"name": "Dropped media", "error": "Drop up to 100 media files at a time."}]}) } else { api::import_files(&engine, paths) };
                        let _ = target.eval(&format!("window.dispatchEvent(new CustomEvent('dropdl-files',{{detail:{result}}}))"));
                    });
                }
            });
            Ok(json!(true))
        }
        "export_diagnostics" | "launch_repair" => Ok(json!(false)),
        _ => Err(format!("Unknown desktop action: {name}")),
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let engine = Engine::start(core::config_root());
    let port: u16 = std::env::var("PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(PORT);
    let server = start_server(engine.clone(), port);
    let base = format!("http://127.0.0.1:{port}");
    let closing = engine.clone();
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(App { engine: engine.clone(), base: base.clone() })
        .invoke_handler(tauri::generate_handler![bridge])
        .setup(move |app| {
            if let Err(problem) = &server {
                app.dialog().message(format!("DropDL could not start: {problem}.\n\nDropDL may already be open. Close the other copy (including an older version) and try again."))
                    .kind(MessageDialogKind::Error).title("DropDL Studio").blocking_show();
                std::process::exit(1);
            }
            let url = format!("{base}/?desktop_build={}", core::VERSION);
            WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url.parse().expect("url")))
                .title(format!("DropDL Studio {}", core::VERSION)).disable_drag_drop_handler().inner_size(1320.0, 900.0).min_inner_size(800.0, 620.0)
                .initialization_script(BRIDGE).build()?;
            Ok(())
        })
        .on_window_event(move |window, event| {
            if let tauri::WindowEvent::CloseRequested { .. } = event {
                if window.label() == "main" {
                    closing.shutdown();                       // queue checkpoint: active downloads resume next launch
                    let _ = window.app_handle().emit("dropdl-closing", ());
                    window.app_handle().exit(0);
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running DropDL");
}
