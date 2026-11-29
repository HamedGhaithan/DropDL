//! The HTTP API the interface talks to: same routes, shapes and `{"detail": ...}` errors as the 3.0 engine.
use crate::core::*;
use crate::engine::{presets, Engine};
use crate::tools;
use axum::body::Body;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

type Shared = Arc<Engine>;
pub struct ApiError(StatusCode, String);
pub(crate) type Res = Result<Response, ApiError>;

impl IntoResponse for ApiError {
    fn into_response(self) -> Response { (self.0, Json(json!({"detail": self.1}))).into_response() }
}
pub(crate) fn err(code: u16, message: impl Into<String>) -> ApiError { ApiError(StatusCode::from_u16(code).unwrap(), message.into()) }
pub(crate) fn ok(value: Value) -> Res { Ok(Json(value).into_response()) }
fn accepted(value: Value) -> Res { Ok((StatusCode::ACCEPTED, Json(value)).into_response()) }
pub(crate) async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T { tokio::task::spawn_blocking(f).await.expect("task") }

#[derive(rust_embed::RustEmbed)]
#[folder = "../dist"]
struct Interface;

pub fn router(engine: Shared) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/settings", get(get_settings).post(set_settings))
        .route("/api/info", post(info))
        .route("/api/download", post(download))
        .route("/api/playlist", post(playlist))
        .route("/api/batch", post(batch))
        .route("/api/preview", post(preview))
        .route("/api/stream", post(stream_open))
        .route("/api/stream/:token", get(stream_relay))
        .route("/api/diagnostics", post(|| async { Json(json!({"ok": true})) }))
        .route("/api/queue/remove", post(queue_remove))
        .route("/api/queue/clear", post(queue_clear))
        .route("/api/queue/control", post(queue_control))
        .route("/api/queue/reorder", post(queue_reorder))
        .route("/api/queue/archive", get(queue_archive))
        .route("/api/jobs", get(list_jobs))
        .route("/api/jobs/:id", get(get_job))
        .route("/api/jobs/:id/retry", post(retry))
        .route("/api/jobs/:id/cancel", post(cancel))
        .route("/api/jobs/:id/pause", post(pause))
        .route("/api/jobs/:id/priority", post(priority))
        .route("/api/jobs/:id/clip", post(clip))
        .route("/api/jobs/:id/file", get(job_file))
        .route("/api/jobs/:id/poster", get(job_poster))
        .route("/api/jobs/:id/media-info", get(job_media_info))
        .route("/api/jobs/:id/frame/:index", get(job_frame))
        .route("/api/batches/:id/archive", get(batch_archive))
        .route("/api/library", get(library_list))
        .route("/api/library/selection/remove", post(library_remove_selection))
        .route("/api/library/selection/organize", post(library_organize))
        .route("/api/library/selection/archive", get(library_archive))
        .route("/api/library/:id/info", get(library_info))
        .route("/api/library/:id/file", get(library_file))
        .route("/api/library/:id/thumbnail", get(library_thumbnail))
        .route("/api/library/:id/remove", post(library_remove))
        .route("/api/library/:id/preview", post(library_preview))
        .route("/api/collections", get(collections).post(collection_create))
        .route("/api/collections/:id/rename", post(collection_rename))
        .route("/api/collections/:id/remove", post(collection_remove))
        .route("/api/convert/presets", get(convert_presets).post(save_preset))
        .route("/api/convert", post(convert))
        .route("/api/storage", get(storage))
        .route("/api/storage/cleanup", post(cleanup))
        .route("/api/cookies", get(cookies))
        .route("/api/cookies/remove", post(cookies_remove))
        .route("/api/hardware", get(hardware))
        .route("/api/engine-update", get(engine_update))
        .route("/api/engine-update/check", post(engine_update_check))
        // Features that are not in this engine yet answer with a clear, harmless state instead of an error page.
        .route("/api/youtube/status", get(|| async { Json(json!({"connected": false, "available": false, "account": null, "checked_at": null})) }))
        .route("/api/support/status", get(support_status))
        .route("/api/browser/inbox", get(|| async { Json(json!({"links": []})) }))
        .route("/api/browser", get(|| async { Json(json!({"paired": false, "links": []})) }))
        .fallback(fallback)
        .layer(axum::middleware::map_response(json_errors))
        .merge(crate::studio::routes())
        .merge(crate::subscriptions::routes())
        .merge(crate::phone::local_routes())
        .merge(crate::localsend::routes())
        .with_state(engine)
}

/// Every error the interface sees carries a readable JSON message (axum's own 404/405/413 replies are empty).
async fn json_errors(response: Response) -> Response {
    let status = response.status();
    let is_json = response.headers().get(header::CONTENT_TYPE).map(|v| v.as_bytes().starts_with(b"application/json")).unwrap_or(false);
    if !(status.is_client_error() || status.is_server_error()) || is_json { return response; }
    let message = match status.as_u16() {
        404 => "This feature is not available in the new DropDL engine yet.".to_string(),
        405 => "This action is not available in the new DropDL engine yet.".to_string(),
        413 => "That request is too large.".to_string(),
        code => format!("The engine could not complete this request ({code})."),
    };
    (status, Json(json!({"detail": message}))).into_response()
}

async fn fallback(uri: Uri) -> Response {
    let path = uri.path();
    if path.starts_with("/api/") {
        return err(501, "This feature is not available in the new DropDL engine yet.").into_response();
    }
    let file = path.trim_start_matches('/');
    let (asset, name) = match Interface::get(if file.is_empty() { "index.html" } else { file }) {
        Some(a) => (a, if file.is_empty() { "index.html".to_string() } else { file.to_string() }),
        None => match Interface::get("index.html") { Some(a) => (a, "index.html".to_string()), None => return (StatusCode::NOT_FOUND, "Missing interface").into_response() },
    };
    let mime = mime_guess::from_path(&name).first_or_octet_stream();
    let cache = if name == "index.html" || name == "build.json" { "no-store, max-age=0" } else { "public, max-age=31536000, immutable" };
    ([(header::CONTENT_TYPE, mime.as_ref().to_string()), (header::CACHE_CONTROL, cache.to_string())], asset.data.into_owned()).into_response()
}

// ------------------------------------------------------------------ helpers
pub(crate) fn checked_url(url: &str) -> Result<String, ApiError> {
    let url = url.trim();
    if url.len() < 8 || url.len() > 4096 { return Err(err(422, "Enter a valid web address.")); }
    let parsed = url::Url::parse(url).map_err(|_| err(400, "Enter a valid web address starting with http:// or https://."))?;
    if !matches!(parsed.scheme(), "http" | "https") { return Err(err(400, "Only http and https links can be downloaded.")); }
    let host = parsed.host_str().unwrap_or("").to_lowercase();
    let private = host.is_empty() || host == "localhost" || host.ends_with(".local") || host.ends_with(".localhost")
        || host.parse::<std::net::IpAddr>().map(|ip| match ip {
            std::net::IpAddr::V4(v) => v.is_private() || v.is_loopback() || v.is_link_local() || v.is_unspecified(),
            std::net::IpAddr::V6(v) => v.is_loopback() || v.is_unspecified(),
        }).unwrap_or(false);
    if private { return Err(err(400, "Links to this computer or your private network cannot be downloaded.")); }
    Ok(url.to_string())
}

fn check_storage(engine: &Engine, destination: Option<&Path>) -> Result<(), ApiError> {
    let dir = destination.map(PathBuf::from).unwrap_or_else(|| PathBuf::from(engine.settings.str("download_directory")));
    if std::fs::create_dir_all(&dir).is_err() { return Err(err(422, "The output folder is unavailable or not writable. Choose another location.")); }
    if let Some(free) = free_space(&dir) { if free < 100 * 1024 * 1024 { return Err(err(507, "Less than 100 MB of storage remains. Free space before starting a new task.")); } }
    Ok(())
}

pub fn free_space(dir: &Path) -> Option<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" { fn GetDiskFreeSpaceExW(path: *const u16, free: *mut u64, total: *mut u64, total_free: *mut u64) -> i32; }
        let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
        let (mut free, mut total, mut tf) = (0u64, 0u64, 0u64);
        if unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut tf) } != 0 { return Some(free); }
        None
    }
    #[cfg(not(windows))]
    { let _ = dir; None }
}
#[cfg(windows)]
fn disk(dir: &Path) -> (u64, u64) {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" { fn GetDiskFreeSpaceExW(path: *const u16, free: *mut u64, total: *mut u64, total_free: *mut u64) -> i32; }
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let (mut free, mut total, mut tf) = (0u64, 0u64, 0u64);
    unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut tf) };
    (free, total)
}
#[cfg(not(windows))]
fn disk(_dir: &Path) -> (u64, u64) { (0, 0) }

fn destination_for(engine: &Engine, url: &str) -> String {
    let root = engine.settings.str("download_directory");
    if engine.settings.bool("group_by_site") { PathBuf::from(root).join(site_folder(url)).to_string_lossy().into() } else { root }
}

pub(crate) fn base_job(engine: &Engine, url: &str, kind: &str, container: &str, quality: &str) -> Job {
    let mut job = Job::new(url, kind, container, quality, &engine.root.join("work").join(new_id()).to_string_lossy());
    job.destination = Some(destination_for(engine, url));
    job.site = site_folder(url);
    job.speed_limit_kbps = engine.settings.int("speed_limit_kbps");
    for k in ["folder_rule", "name_rule"] { job.organization.insert(k.into(), json!(engine.settings.str(k))); }
    let cookies = engine.root.join("cookies.txt");
    if cookies.is_file() { job.cookie_file = Some(cookies.to_string_lossy().into()); }
    job
}

fn quality_ok(q: &str) -> bool { q == "best" || (q.ends_with('p') && q.len() >= 4 && q.len() <= 5 && q[..q.len() - 1].chars().all(|c| c.is_ascii_digit())) }

fn extras(v: &Value) -> Map<String, Value> {
    let mut m = v.as_object().cloned().unwrap_or_default();
    if m.get("codec").and_then(|c| c.as_str()) == Some("auto") { m.remove("codec"); }
    m
}

fn clip_range(v: &Value) -> Result<(Option<f64>, Option<f64>), ApiError> {
    let (s, e) = (v["clip_start"].as_f64(), v["clip_end"].as_f64());
    if v["clip_enabled"].as_bool().unwrap_or(false) && (s.is_none() || e.is_none()) { return Err(err(422, "Clipping is enabled; provide both start and finish.")); }
    if s.is_some() != e.is_some() { return Err(err(422, "Provide both clip start and finish.")); }
    if let (Some(s), Some(e)) = (s, e) { if s < 0.0 || e <= s { return Err(err(422, "Clip finish must be later than start.")); } }
    Ok((s, e))
}

pub(crate) async fn send_file(path: PathBuf, headers: &HeaderMap, inline: bool) -> Res {
    let mut file = tokio::fs::File::open(&path).await.map_err(|_| err(410, "The output file is no longer available"))?;
    let size = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    let mime = mime_guess::from_path(&path).first_or_octet_stream().to_string();
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let encoded: String = url::form_urlencoded::byte_serialize(name.as_bytes()).collect::<String>().replace('+', "%20");
    let disposition = format!("{}; filename*=UTF-8''{}", if inline { "inline" } else { "attachment" }, encoded);
    let range = headers.get(header::RANGE).and_then(|r| r.to_str().ok()).and_then(|r| r.strip_prefix("bytes=")).and_then(|r| {
        let (a, b) = r.split_once('-')?;
        let start = if a.is_empty() { size.saturating_sub(b.parse::<u64>().ok()?) } else { a.parse::<u64>().ok()? };
        let end = if a.is_empty() || b.is_empty() { size.saturating_sub(1) } else { b.parse::<u64>().ok()?.min(size.saturating_sub(1)) };
        (start <= end && end < size).then_some((start, end))
    });
    if let Some((start, end)) = range {
        file.seek(std::io::SeekFrom::Start(start)).await.map_err(|e| err(500, e.to_string()))?;
        let stream = tokio_util::io::ReaderStream::new(file.take(end - start + 1));
        return Ok(Response::builder().status(StatusCode::PARTIAL_CONTENT).header(header::CONTENT_TYPE, mime).header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}")).header(header::CONTENT_LENGTH, end - start + 1)
            .header(header::CONTENT_DISPOSITION, disposition).body(Body::from_stream(stream)).unwrap());
    }
    Ok(Response::builder().header(header::CONTENT_TYPE, mime).header(header::ACCEPT_RANGES, "bytes").header(header::CONTENT_LENGTH, size)
        .header(header::CONTENT_DISPOSITION, disposition).body(Body::from_stream(tokio_util::io::ReaderStream::new(file))).unwrap())
}

fn zip_files(files: Vec<(PathBuf, String)>, name: &str) -> Res {
    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored).large_file(true);
        for (index, (path, kind)) in files.iter().enumerate() {
            let file_name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            zip.start_file(format!("{:04}-{}-{}", index + 1, kind, file_name), options).map_err(|e| err(500, e.to_string()))?;
            let mut f = std::fs::File::open(path).map_err(|_| err(410, "A selected file is no longer available."))?;
            std::io::copy(&mut f, &mut zip).map_err(|e| err(500, e.to_string()))?;
        }
        zip.finish().map_err(|e| err(500, e.to_string()))?;
    }
    Ok(([(header::CONTENT_TYPE, "application/zip".to_string()), (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\""))], buffer.into_inner()).into_response())
}

fn ids_param(ids: &str, max: usize, message: &str) -> Result<Vec<String>, ApiError> {
    let mut list: Vec<String> = vec![];
    for id in ids.split(',') { if !list.contains(&id.to_string()) { list.push(id.to_string()); } }
    if list.is_empty() || list.len() > max || list.iter().any(|i| i.len() != 32 || !i.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())) {
        return Err(err(400, message));
    }
    Ok(list)
}

// ------------------------------------------------------------------ health + settings
async fn health(State(e): State<Shared>) -> Res {
    let e2 = e.clone();
    let (engine_version, ffmpeg, ffprobe) = blocking(move || (e2.engine_version(), e2.tool("ffmpeg").is_some(), e2.tool("ffprobe").is_some())).await;
    let dir = PathBuf::from(e.settings.str("download_directory"));
    ok(json!({"revision": e.jobs.rev(), "disk_free": free_space(&dir), "engine_version": engine_version, "max_parallel": e.settings.int("max_concurrent_downloads"),
        "queue_checkpoint_ok": e.jobs.save_error.lock().is_none(), "recovered_count": e.jobs.recovered.load(Ordering::SeqCst), "restored_from_backup": false,
        "ok": true, "version": VERSION, "max_concurrent_downloads": e.settings.int("max_concurrent_downloads"), "ffmpeg": ffmpeg, "ffprobe": ffprobe, "engine": "rust"}))
}

async fn get_settings(State(e): State<Shared>) -> Res {
    let mut s = e.settings.get();
    s.insert("native_folder_picker".into(), json!(true));
    ok(Value::Object(s))
}

async fn set_settings(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    let allowed = ["group_by_site", "speed_limit_kbps", "global_speed_limit_kbps", "auto_recover", "auto_cleanup", "keep_in_tray", "clipboard_watch",
        "notify_done", "skip_duplicates", "folder_rule", "name_rule", "max_concurrent_downloads", "max_auto_retries", "stall_timeout",
        "concurrent_fragments", "proxy", "force_ipv4", "impersonate", "cookies_browser"];
    let mut changes = Map::new();
    for key in allowed { if let Some(v) = body.get(key) { changes.insert(key.into(), v.clone()); } }
    let int = |k: &str, lo: i64, hi: i64| changes.get(k).map(|v| v.as_i64().map(|n| n >= lo && n <= hi).unwrap_or(false)).unwrap_or(true);
    if !(int("speed_limit_kbps", 0, 1_000_000) && int("global_speed_limit_kbps", 0, 1_000_000) && int("max_concurrent_downloads", 1, 8)
        && int("max_auto_retries", 0, 10) && int("concurrent_fragments", 1, 16)) { return Err(err(422, "A setting is outside its allowed range.")); }
    if let Some(s) = changes.get("stall_timeout").and_then(|v| v.as_i64()) { if !(s == 0 || (30..=900).contains(&s)) { return Err(err(422, "Stall timeout must be 0 (off) or between 30 and 900 seconds.")); } }
    if let Some(p) = changes.get("proxy").and_then(|v| v.as_str()) {
        let re = regex::Regex::new(r"(?i)^(https?|socks4a?|socks5h?)://([^\s/?#@]+@)?[^\s/?#@]+(:\d{1,5})?/?$").unwrap();
        if !p.trim().is_empty() && !re.is_match(p.trim()) { return Err(err(422, "Proxy must look like http://host:port, socks5://host:port or socks5h://user:pass@host:port.")); }
        changes.insert("proxy".into(), json!(p.trim()));
    }
    let mut s = e.settings.change(changes).map_err(|m| err(422, m))?;
    s.insert("native_folder_picker".into(), json!(true));
    ok(Value::Object(s))
}

// ------------------------------------------------------------------ inspection + creating tasks
async fn info(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    let url = checked_url(body["url"].as_str().unwrap_or(""))?;
    blocking(move || e.inspect(&url)).await.map(Json).map(|j| j.into_response()).map_err(|m| err(422, format!("Could not inspect this URL: {m}")))
}

async fn playlist(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    let url = checked_url(body["url"].as_str().unwrap_or(""))?;
    let (start, limit) = (body["start"].as_i64().unwrap_or(1).max(1), body["limit"].as_i64().unwrap_or(100).clamp(1, 200));
    blocking(move || e.playlist(&url, start, limit)).await.map(|v| Json(v).into_response()).map_err(|m| err(422, format!("Could not load playlist: {m}")))
}

async fn download(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    let url = checked_url(body["url"].as_str().unwrap_or(""))?;
    let kind = body["kind"].as_str().unwrap_or("video").to_string();
    let container = body["container"].as_str().unwrap_or("mp4").to_string();
    let quality = body["quality"].as_str().unwrap_or("1080p").to_string();
    if kind == "audio" && !["mp3", "m4a", "opus", "flac", "wav"].contains(&container.as_str()) { return Err(err(400, "Audio mode supports MP3, M4A, Opus, FLAC or WAV.")); }
    if kind == "video" && !["mp4", "webm", "mkv"].contains(&container.as_str()) { return Err(err(400, "Video mode supports MP4, WebM or MKV.")); }
    if !quality_ok(&quality) { return Err(err(422, "Unknown quality.")); }
    let (s, end) = clip_range(&body)?;
    let mut job = base_job(&e, &url, &kind, &container, &quality);
    check_storage(&e, job.destination.as_deref().map(Path::new))?;
    job.clip_start = s; job.clip_end = end; job.download_options = extras(&body["download_options"]);
    let created = e.jobs.add(vec![job]);
    accepted(created[0].public())
}

async fn batch(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    let urls: Vec<String> = body["urls"].as_array().map(|a| a.iter().filter_map(|u| u.as_str().map(String::from)).collect()).unwrap_or_default();
    if urls.is_empty() || urls.len() > 500 { return Err(err(422, "Add between 1 and 500 links.")); }
    let mut unique: Vec<String> = vec![];
    for u in urls { let u = checked_url(&u)?; if !unique.contains(&u) { unique.push(u); } }
    check_storage(&e, None)?;
    let mode = body["mode"].as_str().unwrap_or("video");
    let (vc, ac, quality) = (body["video_container"].as_str().unwrap_or("mp4"), body["audio_container"].as_str().unwrap_or("mp3"), body["quality"].as_str().unwrap_or("1080p"));
    if !quality_ok(quality) { return Err(err(422, "Unknown quality.")); }
    let (s, end) = clip_range(&body)?;
    let skip = body["skip_duplicates"].as_bool().unwrap_or(false);
    let batch_id = new_id();
    let mut known: Vec<String> = if skip { e.jobs.all().iter().filter(|j| j.status != "failed" && j.status != "cancelled")
        .map(|j| format!("{}|{}|{}|{}|{:?}|{:?}", j.url, j.kind, j.container, j.quality, j.clip_start, j.clip_end)).collect() } else { vec![] };
    let (mut created, mut skipped) = (vec![], 0);
    for url in &unique {
        let kinds: Vec<&str> = if mode == "both" { vec!["video", "audio"] } else { vec![mode] };
        for kind in kinds {
            let (container, q) = if kind == "video" { (vc, quality) } else { (ac, "best") };
            let key = format!("{url}|{kind}|{container}|{q}|{s:?}|{end:?}");
            if skip && known.contains(&key) { skipped += 1; continue; }
            known.push(key);
            let mut job = base_job(&e, url, kind, container, q);
            job.batch_id = Some(batch_id.clone()); job.clip_start = s; job.clip_end = end; job.download_options = extras(&body["download_options"]);
            job.collection = body["collection"].as_str().unwrap_or("").chars().take(200).collect();
            job.scheduled_at = body["scheduled_at"].as_f64().unwrap_or(0.0).max(0.0);
            job.subtitle_languages = body["subtitle_languages"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).take(10).collect()).unwrap_or_default();
            job.embed_metadata = body["embed_metadata"].as_bool().unwrap_or(false);
            created.push(job);
        }
    }
    let created = e.jobs.add(created);
    accepted(json!({"batch_id": batch_id, "jobs": created.iter().map(|j| j.public()).collect::<Vec<_>>(), "skipped": skipped}))
}

async fn preview(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    if let Some(source_id) = body["source_job_id"].as_str() {
        let source = e.jobs.get(source_id).filter(|j| j.status == "completed" && j.filename.is_some()).ok_or_else(|| err(409, "Choose a completed source to preview."))?;
        let file = source.filename.clone().unwrap();
        if !Path::new(&file).exists() { return Err(err(410, "The source file is no longer available.")); }
        let (force, proxy) = (body["force_transcode"].as_bool().unwrap_or(false), body["proxy"].as_bool().unwrap_or(false));
        if !force && !proxy { let mut v = source.public(); v["preview_ready"] = json!(true); return accepted(v); }
        if !proxy { if let Some(p) = &source.preview_filename { if p != &file && Path::new(p).exists() { return accepted(source.public()); } } }
        for cached in e.jobs.all() {
            if cached.purpose == "preview" && cached.status == "completed" && cached.filename.as_deref() == Some(file.as_str())
                && cached.conversion_options.get("proxy").and_then(|v| v.as_bool()).unwrap_or(false) == proxy
                && cached.preview_filename.as_ref().map(|p| p != &file && Path::new(p).exists()).unwrap_or(false) { return accepted(cached.public()); }
        }
        let mut job = base_job(&e, &source.url, &source.kind, &source.container, &source.quality);
        job.purpose = "preview".into(); job.source_filename = Some(file.clone());
        job.title = if source.title.is_empty() { Path::new(&file).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default() } else { source.title.clone() };
        job.conversion_options.insert("proxy".into(), json!(proxy));
        return accepted(e.jobs.add(vec![job])[0].public());
    }
    let url = checked_url(body["url"].as_str().unwrap_or(""))?;
    let mut job = base_job(&e, &url, "video", "mp4", body["quality"].as_str().unwrap_or("1080p"));
    job.purpose = "preview".into();
    accepted(e.jobs.add(vec![job])[0].public())
}

async fn stream_open(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    let url = checked_url(body["url"].as_str().unwrap_or(""))?;
    let info = blocking(move || e.stream_source(&url)).await.map_err(|m| err(422, m))?;
    let token = crate::stream::register(&info);
    ok(json!({"stream": format!("/api/stream/{token}"), "duration": info["duration"], "title": info["title"], "width": info["width"], "height": info["height"]}))
}

async fn stream_relay(UrlPath(token): UrlPath<String>, headers: HeaderMap) -> Response { crate::stream::relay(&token, &headers).await }

async fn clip(State(e): State<Shared>, UrlPath(id): UrlPath<String>, Json(body): Json<Value>) -> Res {
    let source = e.jobs.get(&id).filter(|j| j.status == "completed" && j.filename.is_some()).ok_or_else(|| err(409, "Choose a completed download to clip."))?;
    let file = source.filename.clone().unwrap();
    if !Path::new(&file).exists() { return Err(err(410, "The source file is no longer available.")); }
    let mode = body["mode"].as_str().unwrap_or("video");
    if source.kind == "audio" && mode != "audio" { return Err(err(400, "An audio file can only produce audio clips.")); }
    let (s, end) = (body["clip_start"].as_f64().ok_or_else(|| err(422, "Provide a clip start."))?, body["clip_end"].as_f64().ok_or_else(|| err(422, "Provide a clip finish."))?);
    if s < 0.0 || end <= s { return Err(err(422, "Clip finish must be later than start.")); }
    let batch_id = new_id();
    let kinds: Vec<&str> = if mode == "both" { vec!["video", "audio"] } else { vec![mode] };
    let mut created = vec![];
    for kind in kinds {
        let container = if kind == "video" { body["video_container"].as_str().unwrap_or("mp4") } else { body["audio_container"].as_str().unwrap_or("mp3") };
        let mut job = base_job(&e, &source.url, kind, container, "best");
        job.purpose = if body["show_in_downloads"].as_bool().unwrap_or(false) { "download".into() } else { "clip".into() };
        job.source_filename = Some(file.clone()); job.clip_start = Some(s); job.clip_end = Some(end); job.batch_id = Some(batch_id.clone());
        job.title = if source.title.is_empty() { Path::new(&file).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default() } else { source.title.clone() };
        created.push(job);
    }
    let created = e.jobs.add(created);
    accepted(json!({"batch_id": batch_id, "jobs": created.iter().map(|j| j.public()).collect::<Vec<_>>()}))
}

// ------------------------------------------------------------------ the queue
#[derive(Deserialize)]
struct RevisionQuery { revision: Option<u64> }
async fn list_jobs(State(e): State<Shared>, Query(q): Query<RevisionQuery>) -> Res {
    if q.revision == Some(e.jobs.rev()) { return ok(json!({"revision": q.revision, "unchanged": true})); }
    let (revision, jobs) = e.jobs.snapshot();
    ok(json!({"revision": revision, "jobs": jobs}))
}
async fn get_job(State(e): State<Shared>, UrlPath(id): UrlPath<String>) -> Res {
    e.jobs.get(&id).map(|j| Json(j.public()).into_response()).ok_or_else(|| err(404, "Task not found."))
}
async fn retry(State(e): State<Shared>, UrlPath(id): UrlPath<String>) -> Res {
    let previous = e.jobs.get(&id).filter(|j| matches!(j.status.as_str(), "failed" | "cancelled" | "paused")).ok_or_else(|| err(409, "Only failed, cancelled or paused tasks can be resumed."))?;
    if let Some(src) = &previous.source_filename { if !Path::new(src).exists() { return Err(err(410, "The clip source is no longer available.")); } }
    e.jobs.retry(&id).map(|j| (StatusCode::ACCEPTED, Json(j.public())).into_response()).ok_or_else(|| err(409, "The task is already active."))
}
async fn cancel(State(e): State<Shared>, UrlPath(id): UrlPath<String>) -> Res {
    e.stop(&id, false).map(|j| Json(j.public()).into_response()).ok_or_else(|| err(404, "Job not found"))
}
async fn pause(State(e): State<Shared>, UrlPath(id): UrlPath<String>) -> Res {
    let job = e.jobs.get(&id).filter(|j| (j.purpose == "download" || j.purpose == "preview") && matches!(j.status.as_str(), "queued" | "starting" | "downloading"))
        .ok_or_else(|| err(409, "Pause is available for queued or downloading media. Use Cancel during conversion or processing."))?;
    e.stop(&job.id, true).map(|j| Json(j.public()).into_response()).ok_or_else(|| err(404, "Job not found"))
}
async fn priority(State(e): State<Shared>, UrlPath(id): UrlPath<String>, Json(body): Json<Value>) -> Res {
    e.jobs.get(&id).filter(|j| j.status == "queued" || j.status == "paused").ok_or_else(|| err(409, "Only waiting tasks can be reordered or scheduled."))?;
    let (p, at) = (body["priority"].as_i64().unwrap_or(0).clamp(-1000, 1000), body["scheduled_at"].as_f64().unwrap_or(0.0).max(0.0));
    e.jobs.update(&id, None, |j| { j.priority = p; j.scheduled_at = at; }).map(|j| Json(j.public()).into_response()).ok_or_else(|| err(404, "Task not found."))
}
async fn queue_remove(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    let ids: Vec<String> = body["ids"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
    if ids.is_empty() || ids.len() > 500 { return Err(err(422, "Choose between 1 and 500 tasks.")); }
    for id in &ids { let _ = e.stop(id, false); }
    ok(e.jobs.remove(&ids))
}
async fn queue_clear(State(e): State<Shared>, Json(body): Json<Value>) -> Res { ok(e.jobs.clear(body["include_active"].as_bool().unwrap_or(false))) }
async fn queue_control(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    let action = body["action"].as_str().unwrap_or("");
    if action != "pause" && action != "resume" { return Err(err(422, "Unknown queue action.")); }
    e.queue_paused.store(action == "pause", Ordering::SeqCst);
    for job in e.jobs.all() {
        if action == "pause" && (job.purpose == "download" || job.purpose == "preview") && !matches!(job.status.as_str(), "completed" | "failed" | "cancelled" | "paused") {
            e.stop(&job.id, true);
        } else if action == "resume" && job.status == "paused" { e.jobs.retry(&job.id); }
    }
    ok(json!({"paused": e.queue_paused.load(Ordering::SeqCst)}))
}
async fn queue_reorder(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    let ids: Vec<String> = body["ids"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).take(1000).collect()).unwrap_or_default();
    let n = ids.len() as i64;
    for (index, id) in ids.iter().enumerate() {
        if e.jobs.get(id).map(|j| j.status == "queued").unwrap_or(false) { e.jobs.update(id, None, |j| j.priority = (n - index as i64).min(1000)); }
    }
    ok(json!({"ok": true}))
}
#[derive(Deserialize)]
struct IdsQuery { ids: String }
async fn queue_archive(State(e): State<Shared>, Query(q): Query<IdsQuery>) -> Res {
    let ids = ids_param(&q.ids, 500, "Choose between 1 and 500 tasks.")?;
    let mut files = vec![];
    for id in ids {
        let job = e.jobs.get(&id).filter(|j| j.status == "completed" && j.filename.is_some()).ok_or_else(|| err(409, "Select completed tasks to save copies."))?;
        let path = PathBuf::from(job.filename.unwrap());
        if !path.is_file() { return Err(err(410, "A selected file is no longer available.")); }
        files.push((path, job.kind));
    }
    blocking(move || zip_files(files, "DropDL-selected.zip")).await
}
async fn batch_archive(State(e): State<Shared>, UrlPath(id): UrlPath<String>) -> Res {
    let files: Vec<(PathBuf, String)> = e.jobs.all().into_iter().filter(|j| j.batch_id.as_deref() == Some(id.as_str()) && j.status == "completed")
        .filter_map(|j| j.filename.clone().map(|f| (PathBuf::from(f), j.kind.clone()))).filter(|(p, _)| p.is_file()).collect();
    if files.is_empty() { return Err(err(409, "This batch has no completed files available.")); }
    blocking(move || zip_files(files, "DropDL-batch.zip")).await
}
#[derive(Deserialize)]
struct FileQuery { preview: Option<bool>, inline: Option<bool> }
async fn job_file(State(e): State<Shared>, UrlPath(id): UrlPath<String>, Query(q): Query<FileQuery>, headers: HeaderMap) -> Res {
    let job = e.jobs.get(&id).ok_or_else(|| err(404, "Job not found"))?;
    if job.status != "completed" || job.filename.is_none() { return Err(err(409, "The file is not ready yet")); }
    let preview = q.preview.unwrap_or(false);
    let path = PathBuf::from(if preview { job.preview_filename.clone().or(job.filename.clone()).unwrap() } else { job.filename.clone().unwrap() });
    send_file(path, &headers, preview || q.inline.unwrap_or(false)).await
}
async fn job_poster(State(e): State<Shared>, UrlPath(id): UrlPath<String>, headers: HeaderMap) -> Res {
    let job = e.jobs.get(&id).filter(|j| j.status == "completed" && j.filename.is_some()).ok_or_else(|| err(409, "Source is not ready."))?;
    let target = e.root.join("thumbnails").join(format!("{id}-poster.jpg"));
    if !target.is_file() {
        let (src, t, root) = (PathBuf::from(job.filename.unwrap()), target.clone(), e.root.clone());
        if !blocking(move || tools::poster(&src, &t, 320, &root)).await { return Err(err(404, "No picture in this media.")); }
    }
    send_file(target, &headers, true).await
}
async fn job_media_info(State(e): State<Shared>, UrlPath(id): UrlPath<String>) -> Res {
    let job = e.jobs.get(&id).filter(|j| j.status == "completed" && j.filename.is_some()).ok_or_else(|| err(409, "Complete the source preview first."))?;
    let root = e.root.clone();
    blocking(move || tools::probe(Path::new(&job.filename.unwrap()), &root)).await.map(|m| Json(Value::Object(m)).into_response()).map_err(|m| err(422, m))
}
async fn job_frame(State(e): State<Shared>, UrlPath((id, index)): UrlPath<(String, u32)>, headers: HeaderMap) -> Res {
    if index > 7 { return Err(err(400, "Invalid frame index.")); }
    let job = e.jobs.get(&id).filter(|j| j.status == "completed" && j.filename.is_some()).ok_or_else(|| err(409, "Source is not ready."))?;
    let target = e.root.join("thumbnails").join(format!("{id}-{index}.jpg"));
    if !target.is_file() {
        let (src, t, root) = (PathBuf::from(job.filename.unwrap()), target.clone(), e.root.clone());
        let made = blocking(move || {
            let duration = tools::probe(&src, &root).ok().and_then(|m| m["duration"].as_f64()).unwrap_or(0.0);
            let Some(ffmpeg) = tools::tool("ffmpeg", &root) else { return false };
            let _ = std::fs::create_dir_all(t.parent().unwrap());
            tools::command(&ffmpeg).args(["-nostdin", "-v", "error", "-y", "-ss", &format!("{:.2}", duration * index as f64 / 8.0), "-i"]).arg(&src)
                .args(["-frames:v", "1", "-vf", "scale=180:-2"]).arg(&t).status().map(|s| s.success()).unwrap_or(false)
        }).await;
        if !made { return Err(err(422, "Frame unavailable.")); }
    }
    send_file(target, &headers, true).await
}

// ------------------------------------------------------------------ library
fn require_media(e: &Engine, id: &str) -> Result<Value, ApiError> {
    let record = e.library.get(id).ok_or_else(|| err(404, "Media not found."))?;
    if !record["exists"].as_bool().unwrap_or(false) { return Err(err(410, "The file was moved or removed.")); }
    Ok(record)
}
async fn library_list(State(e): State<Shared>) -> Res { let e2 = e.clone(); ok(json!({"files": blocking(move || e2.library.list()).await})) }
async fn library_info(State(e): State<Shared>, UrlPath(id): UrlPath<String>) -> Res {
    let record = require_media(&e, &id)?;
    let e2 = e.clone();
    blocking(move || {
        let info = tools::probe(Path::new(record["path"].as_str().unwrap_or("")), &e2.root)?;
        e2.library.cache_info(&id, &info);
        Ok::<Value, String>(json!({"file": e2.library.get(&id), "info": info}))
    }).await.map(|v| Json(v).into_response()).map_err(|m| err(422, m))
}
async fn library_file(State(e): State<Shared>, UrlPath(id): UrlPath<String>, headers: HeaderMap) -> Res {
    let record = require_media(&e, &id)?;
    send_file(PathBuf::from(record["path"].as_str().unwrap_or("")), &headers, true).await
}
pub(crate) async fn library_thumbnail(State(e): State<Shared>, UrlPath(id): UrlPath<String>, headers: HeaderMap) -> Res {
    let record = require_media(&e, &id)?;
    let target = e.root.join("thumbnails").join(format!("{id}-poster.jpg"));
    if !target.is_file() {
        let (src, t, root) = (PathBuf::from(record["path"].as_str().unwrap_or("")), target.clone(), e.root.clone());
        if !blocking(move || tools::poster(&src, &t, 320, &root)).await {
            return Err(err(if record["kind"] == "audio" { 404 } else { 422 }, "Thumbnail unavailable."));
        }
    }
    send_file(target, &headers, true).await
}
async fn library_remove(State(e): State<Shared>, UrlPath(id): UrlPath<String>, Json(body): Json<Value>) -> Res {
    e.library.remove(&id, body["delete_file"].as_bool().unwrap_or(false)).map_err(|m| err(400, m))?;
    ok(json!({"ok": true}))
}
async fn library_remove_selection(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    let ids: Vec<String> = body["ids"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
    if ids.is_empty() || ids.len() > 500 { return Err(err(422, "Choose between 1 and 500 media files.")); }
    let delete = body["delete_file"].as_bool().unwrap_or(false);
    let records: Vec<Option<Value>> = ids.iter().map(|id| e.library.get(id)).collect();
    if records.iter().any(|r| r.is_none()) { return Err(err(404, "Media not found.")); }
    if delete && records.iter().any(|r| !r.as_ref().unwrap()["owned"].as_bool().unwrap_or(false)) { return Err(err(400, "Imported originals cannot be deleted. Select output files only.")); }
    let (mut removed, mut errors) = (vec![], vec![]);
    for id in ids { match e.library.remove(&id, delete) { Ok(()) => removed.push(id), Err(m) => errors.push(json!({"id": id, "error": m})) } }
    ok(json!({"removed": removed, "errors": errors}))
}
async fn library_organize(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    let ids: Vec<String> = body["ids"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
    let favorite = body.get("favorite").and_then(|v| v.as_bool());
    let collection = body.get("collection_id").map(|v| v.as_str().map(String::from));
    let title = body.get("title").and_then(|v| v.as_str()).map(String::from);
    if favorite.is_none() && collection.is_none() && title.is_none() { return Err(err(400, "Choose an organization action.")); }
    e.library.organize(&ids, favorite, collection, title).map(|files| Json(json!({"files": files})).into_response()).map_err(|m| err(400, m))
}
async fn library_archive(State(e): State<Shared>, Query(q): Query<IdsQuery>) -> Res {
    let ids = ids_param(&q.ids, 500, "Choose between 1 and 500 media files.")?;
    let mut files = vec![];
    for id in ids { let r = require_media(&e, &id)?; files.push((PathBuf::from(r["path"].as_str().unwrap_or("")), r["kind"].as_str().unwrap_or("video").to_string())); }
    blocking(move || zip_files(files, "DropDL-selected-media.zip")).await
}
async fn library_preview(State(e): State<Shared>, UrlPath(id): UrlPath<String>) -> Res {
    let source = require_media(&e, &id)?;
    let path = source["path"].as_str().unwrap_or("").to_string();
    for cached in e.jobs.all() {
        if cached.status == "completed" && cached.filename.as_deref() == Some(path.as_str()) { let mut v = cached.public(); v["preview_ready"] = json!(true); return accepted(v); }
    }
    let url = source["url"].as_str().filter(|u| !u.is_empty()).map(String::from).unwrap_or(format!("local://{id}"));
    let ext = Path::new(&path).extension().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
    let mut job = Job::new(&url, source["kind"].as_str().unwrap_or("video"), &ext, "best", &e.root.join("work").join(new_id()).to_string_lossy());
    job.source_filename = Some(path.clone()); job.purpose = "preview".into(); job.title = source["title"].as_str().unwrap_or("").into();
    job.status = "completed".into(); job.percent = 100.0; job.filename = Some(path.clone()); job.preview_filename = Some(path);
    accepted(e.jobs.add(vec![job])[0].public())
}
async fn collections(State(e): State<Shared>) -> Res { ok(json!({"collections": e.library.collections()})) }
async fn collection_create(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    e.library.save_collection(body["name"].as_str().unwrap_or(""), None).map(|v| Json(v).into_response()).map_err(|m| err(400, m))
}
async fn collection_rename(State(e): State<Shared>, UrlPath(id): UrlPath<String>, Json(body): Json<Value>) -> Res {
    e.library.save_collection(body["name"].as_str().unwrap_or(""), Some(&id)).map(|v| Json(v).into_response()).map_err(|m| err(400, m))
}
async fn collection_remove(State(e): State<Shared>, UrlPath(id): UrlPath<String>) -> Res {
    e.library.remove_collection(&id).map_err(|m| err(404, m))?;
    ok(json!({"ok": true}))
}

// ------------------------------------------------------------------ convert, storage, cookies, engine
fn custom_presets(e: &Engine) -> Value {
    std::fs::read(e.root.join("presets.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(json!([]))
}
async fn convert_presets(State(e): State<Shared>) -> Res { ok(json!({"presets": presets(), "custom": custom_presets(&e)})) }
async fn save_preset(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    let name = body["name"].as_str().unwrap_or("").trim().to_string();
    if name.is_empty() || name.chars().count() > 60 { return Err(err(422, "Use a preset name between 1 and 60 characters.")); }
    let mut list: Vec<Value> = custom_presets(&e).as_array().cloned().unwrap_or_default().into_iter().filter(|r| r["name"] != json!(name)).collect();
    list.push(json!({"name": name, "options": body["options"]}));
    let len = list.len();
    let list: Vec<Value> = list.into_iter().skip(len.saturating_sub(50)).collect();
    write_json(&e.root.join("presets.json"), &json!(list), false).map_err(|m| err(500, m.to_string()))?;
    ok(json!({"custom": list}))
}
async fn convert(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    check_storage(&e, None)?;
    let preset_name = body["preset"].as_str().unwrap_or("device");
    let all = presets();
    let preset = all.get(preset_name).ok_or_else(|| err(422, "Unknown conversion preset."))?;
    if let Some(r) = body["rotate"].as_i64() { if ![0, 90, 180, 270].contains(&r) { return Err(err(422, "Unsupported rotation.")); } }
    let container = body["container"].as_str();
    if container.is_some() && preset_name != "remux" { return Err(err(422, "Container overrides apply only to fast container changes.")); }
    if let Some(c) = container { if !["mp4", "mkv", "mov", "webm"].contains(&c) { return Err(err(422, "Unsupported output container.")); } }
    let ids: Vec<String> = body["media_ids"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
    if ids.is_empty() || ids.len() > 200 { return Err(err(422, "Choose between 1 and 200 files.")); }
    let mut options = body.as_object().cloned().unwrap_or_default();
    options.remove("media_ids");
    options.retain(|_, v| !v.is_null());
    let batch_id = new_id();
    let destination = PathBuf::from(e.settings.str("download_directory")).join("Converted");
    let mut jobs = vec![];
    for id in ids {
        let r = require_media(&e, &id)?;
        let url = r["url"].as_str().filter(|u| !u.is_empty()).map(String::from).unwrap_or(format!("local://{id}"));
        let mut job = Job::new(&url, preset["kind"].as_str().unwrap_or("video"), container.unwrap_or(preset["container"].as_str().unwrap_or("mp4")), "best", &e.root.join("work").join(new_id()).to_string_lossy());
        job.title = r["title"].as_str().unwrap_or("").into(); job.site = r["site"].as_str().unwrap_or("Local").into();
        job.source_filename = r["path"].as_str().map(String::from);
        job.purpose = if body["sample"].as_bool().unwrap_or(false) { "conversion_sample".into() } else { "conversion".into() };
        job.conversion_options = options.clone(); job.destination = Some(destination.to_string_lossy().into()); job.batch_id = Some(batch_id.clone());
        jobs.push(job);
    }
    let created = e.jobs.add(jobs);
    accepted(json!({"batch_id": batch_id, "jobs": created.iter().map(|j| j.public()).collect::<Vec<_>>()}))
}
async fn storage(State(e): State<Shared>) -> Res {
    let dir = PathBuf::from(e.settings.str("download_directory"));
    let _ = std::fs::create_dir_all(&dir);
    let root = e.root.clone();
    let temporary = blocking(move || dir_size(&root.join("work"))).await;
    let (free, total) = disk(&dir);
    ok(json!({"free": free, "total": total, "used": total.saturating_sub(free), "temporary_bytes": temporary, "directory": dir, "low_space": free < 1024 * 1024 * 1024}))
}
fn dir_size(path: &Path) -> u64 {
    std::fs::read_dir(path).map(|it| it.flatten().map(|e| { let p = e.path(); if p.is_dir() { dir_size(&p) } else { e.metadata().map(|m| m.len()).unwrap_or(0) } }).sum()).unwrap_or(0)
}
async fn cleanup(State(e): State<Shared>) -> Res {
    let keep: Vec<PathBuf> = e.jobs.all().into_iter().filter(|j| !matches!(j.status.as_str(), "completed")).map(|j| PathBuf::from(j.directory)).collect();
    let work = e.root.join("work");
    let mut removed = 0;
    if let Ok(entries) = std::fs::read_dir(&work) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() && !keep.iter().any(|k| k == &p) && std::fs::remove_dir_all(&p).is_ok() { removed += 1; }
        }
    }
    ok(json!({"removed": removed}))
}
async fn cookies(State(e): State<Shared>) -> Res { ok(json!({"configured": e.root.join("cookies.txt").is_file()})) }
async fn cookies_remove(State(e): State<Shared>) -> Res { let _ = std::fs::remove_file(e.root.join("cookies.txt")); ok(json!({"configured": false})) }
async fn hardware(State(e): State<Shared>) -> Res {
    blocking(move || ok(crate::hardware::summary(e.tool("ffmpeg").as_deref(), &e.root))).await
}
async fn engine_update(State(e): State<Shared>) -> Res {
    let e2 = e.clone();
    let current = blocking(move || e2.engine_version()).await;
    let mut s = e.engine_update.lock().clone();
    s.insert("current".into(), json!(current)); s.insert("auto".into(), json!(true)); s.insert("supported".into(), json!(true));
    s.insert("channel".into(), json!("stable")); s.entry("checking").or_insert(json!(false));
    ok(Value::Object(s))
}
async fn engine_update_check(State(e): State<Shared>) -> Res { e.update_engine(); engine_update(State(e)).await.map(|r| (StatusCode::ACCEPTED, r).into_response()) }
async fn support_status(State(e): State<Shared>) -> Res {
    let e2 = e.clone();
    let (ytdlp, ffmpeg, deno) = blocking(move || (e2.engine_version(), e2.tool("ffmpeg").is_some(), e2.tool("deno").is_some())).await;
    ok(json!({"checks": [
        {"id": "backend", "ok": true, "detail": format!("{VERSION} (Rust engine)")},
        {"id": "engine", "ok": ytdlp.is_some(), "detail": ytdlp.unwrap_or_else(|| "yt-dlp is missing".into())},
        {"id": "ffmpeg", "ok": ffmpeg, "detail": if ffmpeg { "bundled" } else { "missing" }},
        {"id": "javascript", "ok": deno, "detail": if deno { "Deno (bundled)" } else { "missing" }},
    ], "version": VERSION}))
}

// ------------------------------------------------------------------ desktop-only actions (called by the window, not over HTTP)
pub fn import_files(e: &Engine, paths: Vec<String>) -> Value {
    let (mut files, mut errors) = (vec![], vec![]);
    for name in paths {
        let path = PathBuf::from(&name);
        match tools::probe(&path, &e.root) {
            Ok(meta) => {
                let kind = meta["kind"].as_str().unwrap_or("video").to_string();
                match e.library.add(&path, "", &kind, "Local", "", false, meta, false) { Ok(Some(r)) => files.push(r), Ok(None) => {}, Err(m) => errors.push(json!({"name": name, "error": m})) }
            }
            Err(m) => errors.push(json!({"name": path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or(name), "error": m})),
        }
    }
    json!({"files": files, "errors": errors})
}
pub fn import_cookies(e: &Engine, path: &str) -> Result<Value, String> {
    let source = PathBuf::from(path);
    let meta = std::fs::metadata(&source).map_err(|_| "Choose a Netscape-format cookie text file smaller than 5 MB.")?;
    if !meta.is_file() || meta.len() > 5 * 1024 * 1024 { return Err("Choose a Netscape-format cookie text file smaller than 5 MB.".into()); }
    let text = std::fs::read_to_string(&source).map_err(|e| e.to_string())?;
    let head: String = text.chars().take(500).collect();
    if !head.contains("HTTP Cookie File") { return Err("This is not a Netscape-format cookie export.".into()); }
    std::fs::write(e.root.join("cookies.txt"), text).map_err(|e| e.to_string())?;
    Ok(json!({"configured": true}))
}
