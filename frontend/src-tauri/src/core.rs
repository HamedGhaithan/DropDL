//! Paths, settings and the task queue. File formats match the 3.0 Python engine, so an upgrade keeps the
//! user's queue, settings, cookies and library exactly as they were.
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}
pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

// ------------------------------------------------------------------ paths
pub fn config_root() -> PathBuf {
    if let Ok(root) = std::env::var("DROPDL_DATA_ROOT") {
        return PathBuf::from(root);
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        return PathBuf::from(home).join("Library/Application Support/DropDL");
    }
    #[allow(unreachable_code)]
    {
        let base = std::env::var("LOCALAPPDATA").or_else(|_| std::env::var("HOME")).unwrap_or_else(|_| ".".into());
        PathBuf::from(base).join("DropDL")
    }
}

pub fn default_download_root() -> PathBuf {
    if let Ok(root) = std::env::var("DOWNLOAD_ROOT") {
        return PathBuf::from(root);
    }
    let home = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join("Downloads").join("DropDL")
}

pub fn site_folder(url: &str) -> String {
    let host = url::Url::parse(url).ok().and_then(|u| u.host_str().map(|h| h.to_lowercase())).unwrap_or_else(|| "Other".into());
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    let known = [("youtu.be", "YouTube"), ("youtube.com", "YouTube"), ("dai.ly", "Dailymotion"), ("dailymotion.com", "Dailymotion"),
        ("vimeo.com", "Vimeo"), ("tiktok.com", "TikTok"), ("instagram.com", "Instagram"), ("facebook.com", "Facebook"),
        ("fb.watch", "Facebook"), ("twitter.com", "X"), ("x.com", "X")];
    for (domain, label) in known {
        if host == domain || host.ends_with(&format!(".{domain}")) {
            return label.into();
        }
    }
    let cleaned: String = host.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).take(100).collect();
    let cleaned = cleaned.trim_matches('.').to_string();
    if cleaned.is_empty() { "Other".into() } else { cleaned }
}

/// Write JSON atomically (temporary file, then rename), keeping a .bak of the last good copy.
pub fn write_json(path: &Path, value: &Value, backup: bool) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, serde_json::to_vec(value)?)?;
    if backup {
        if let Ok(previous) = std::fs::read(path) {
            if serde_json::from_slice::<Value>(&previous).map(|v| v.is_array()).unwrap_or(false) {
                let _ = std::fs::write(path.with_extension("bak"), previous);
            }
        }
    }
    std::fs::rename(&temporary, path)
}

// ------------------------------------------------------------------ settings
pub struct Settings {
    path: PathBuf,
    pub values: Mutex<Map<String, Value>>,
}

impl Settings {
    pub fn load(root: &Path) -> Settings {
        let download = default_download_root();
        let mut v = Map::new();
        v.insert("download_directory".into(), json!(download.to_string_lossy()));
        v.insert("export_directory".into(), json!(download.join("Exports").to_string_lossy()));
        for (k, d) in [("group_by_site", json!(true)), ("speed_limit_kbps", json!(0)), ("global_speed_limit_kbps", json!(0)),
            ("auto_recover", json!(true)), ("keep_in_tray", json!(false)), ("clipboard_watch", json!(true)), ("notify_done", json!(true)),
            ("auto_cleanup", json!(true)), ("skip_duplicates", json!(false)), ("duplicate_naming_version", json!(1)),
            ("folder_rule", json!("none")), ("name_rule", json!("original")), ("max_concurrent_downloads", json!(2)),
            ("max_auto_retries", json!(4)), ("stall_timeout", json!(90)), ("concurrent_fragments", json!(4)), ("proxy", json!("")),
            ("force_ipv4", json!(false)), ("impersonate", json!("auto")), ("cookies_browser", json!(""))] {
            v.insert(k.into(), d);
        }
        let path = root.join("settings.json");
        if let Ok(saved) = std::fs::read(&path).map_err(|_| ()).and_then(|b| serde_json::from_slice::<Map<String, Value>>(&b).map_err(|_| ())) {
            for (key, value) in saved {
                if let Some(current) = v.get(&key) {
                    let same_type = std::mem::discriminant(current) == std::mem::discriminant(&value);
                    if same_type { v.insert(key, value); }
                }
            }
        }
        Settings { path, values: Mutex::new(v) }
    }
    pub fn get(&self) -> Map<String, Value> {
        self.values.lock().clone()
    }
    pub fn str(&self, key: &str) -> String {
        self.values.lock().get(key).and_then(|v| v.as_str()).unwrap_or("").to_string()
    }
    pub fn int(&self, key: &str) -> i64 {
        self.values.lock().get(key).and_then(|v| v.as_i64()).unwrap_or(0)
    }
    pub fn bool(&self, key: &str) -> bool {
        self.values.lock().get(key).and_then(|v| v.as_bool()).unwrap_or(false)
    }
    pub fn change(&self, changes: Map<String, Value>) -> Result<Map<String, Value>, String> {
        let mut values = self.values.lock().clone();
        let export_changed = changes.contains_key("export_directory");
        for (k, v) in changes { values.insert(k, v); }
        let dir = PathBuf::from(values.get(if export_changed { "export_directory" } else { "download_directory" }).and_then(|v| v.as_str()).unwrap_or(""));
        std::fs::create_dir_all(&dir).map_err(|_| "The download directory is not writable.".to_string())?;
        let probe = dir.join(format!(".dropdl-{}.tmp", new_id()));
        std::fs::write(&probe, b"").map_err(|_| "The download directory is not writable.".to_string())?;
        let _ = std::fs::remove_file(&probe);
        if let Some(parent) = self.path.parent() { let _ = std::fs::create_dir_all(parent); }
        let temporary = self.path.with_extension("tmp");
        std::fs::write(&temporary, serde_json::to_vec_pretty(&values).unwrap_or_default()).map_err(|e| e.to_string())?;
        std::fs::rename(&temporary, &self.path).map_err(|e| e.to_string())?;
        *self.values.lock() = values.clone();
        Ok(values)
    }
}

// ------------------------------------------------------------------ jobs
fn empty_map() -> Map<String, Value> { Map::new() }
fn default_purpose() -> String { "download".into() }
fn default_status() -> String { "queued".into() }
fn one() -> i64 { 1 }

#[derive(Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub url: String,
    pub kind: String,
    pub container: String,
    pub quality: String,
    pub directory: String,
    #[serde(default = "empty_map")] pub organization: Map<String, Value>,
    #[serde(default)] pub collection: String,
    #[serde(default)] pub destination: Option<String>,
    #[serde(default)] pub site: String,
    #[serde(default)] pub speed_limit_kbps: i64,
    #[serde(default)] pub auto_retries: i64,
    #[serde(default)] pub priority: i64,
    #[serde(default)] pub scheduled_at: f64,
    #[serde(default)] pub pause_requested: bool,
    #[serde(default = "empty_map")] pub conversion_options: Map<String, Value>,
    #[serde(default)] pub subtitle_languages: Vec<String>,
    #[serde(default)] pub embed_metadata: bool,
    #[serde(default = "empty_map")] pub download_options: Map<String, Value>,
    #[serde(default = "empty_map")] pub network: Map<String, Value>,
    #[serde(default)] pub retry_at: f64,
    #[serde(default)] pub stalls: i64,
    #[serde(default)] pub cookie_file: Option<String>,
    #[serde(default = "one")] pub attempt: i64,
    #[serde(default = "default_purpose")] pub purpose: String,
    #[serde(default)] pub origin: String,
    #[serde(default)] pub preview_filename: Option<String>,
    #[serde(default)] pub thumbnail: Option<String>,
    #[serde(default)] pub title: String,
    #[serde(default)] pub batch_id: Option<String>,
    #[serde(default)] pub clip_start: Option<f64>,
    #[serde(default)] pub clip_end: Option<f64>,
    #[serde(default)] pub source_filename: Option<String>,
    #[serde(default)] pub interrupted: bool,
    #[serde(default)] pub phase: String,
    #[serde(default = "default_status")] pub status: String,
    #[serde(default)] pub percent: f64,
    #[serde(default)] pub downloaded_bytes: Option<i64>,
    #[serde(default)] pub total_bytes: Option<i64>,
    #[serde(default)] pub speed: Option<f64>,
    #[serde(default)] pub eta: Option<i64>,
    #[serde(default)] pub filename: Option<String>,
    #[serde(default)] pub error: Option<String>,
    #[serde(default = "now")] pub created_at: f64,
    #[serde(default = "now")] pub updated_at: f64,
    #[serde(skip)] pub cancel: Arc<AtomicBool>,
}

impl Job {
    pub fn new(url: &str, kind: &str, container: &str, quality: &str, directory: &str) -> Job {
        let mut job: Job = serde_json::from_value(json!({"id": new_id(), "url": url, "kind": kind, "container": container,
            "quality": quality, "directory": directory})).expect("job defaults");
        job.cancel = Arc::new(AtomicBool::new(false));
        job
    }
    pub fn finished(&self) -> bool {
        matches!(self.status.as_str(), "completed" | "failed" | "cancelled")
    }
    pub fn public(&self) -> Value {
        json!({
            "id": self.id, "site": self.site, "destination": self.destination, "output_path": self.filename,
            "priority": self.priority, "scheduled_at": self.scheduled_at, "conversion_options": self.conversion_options,
            "subtitle_languages": self.subtitle_languages, "embed_metadata": self.embed_metadata, "download_options": self.download_options,
            "retry_at": self.retry_at, "auto_retries": self.auto_retries, "attempt": self.attempt, "speed_limit_kbps": self.speed_limit_kbps,
            "url": self.url, "kind": self.kind, "container": self.container, "quality": self.quality, "purpose": self.purpose,
            "origin": self.origin, "preview_ready": self.preview_filename.is_some(), "title": self.title, "thumbnail": self.thumbnail,
            "batch_id": self.batch_id, "clip_start": self.clip_start, "clip_end": self.clip_end, "status": self.status,
            "phase": self.phase, "interrupted": self.interrupted, "percent": self.percent, "downloaded_bytes": self.downloaded_bytes,
            "total_bytes": self.total_bytes, "speed": self.speed, "eta": self.eta,
            "filename": self.filename.as_ref().and_then(|f| Path::new(f).file_name().map(|n| n.to_string_lossy().to_string())),
            "error": self.error, "error_code": classify(self.error.as_deref()),
            "created_at": self.created_at, "updated_at": self.updated_at,
        })
    }
}

/// Short codes the interface turns into friendly advice (same buckets as 3.0).
pub fn classify(error: Option<&str>) -> Option<&'static str> {
    let text = error?.to_lowercase();
    let pairs: [(&[&str], &str); 14] = [
        (&["no space left", "disk full", "not enough space", "errno 28"], "disk_space"),
        (&["permission denied", "access is denied", "permissionerror"], "permissions"),
        (&["ffmpeg is missing", "ffprobe is missing", "ffmpeg not found"], "dependency"),
        (&["download stalled"], "stalled"),
        (&["http error 429", "too many requests", "rate-limit", "rate limit"], "rate_limited"),
        (&["sign in to confirm you're not a bot", "sign in to confirm you\u{2019}re not a bot", "confirm you are not a bot", "not a bot"], "bot_check"),
        (&["available in your country", "not available in your region", "geo restrict", "geo-restrict", "blocked it in your country"], "geo"),
        (&["sign in", "login required", "cookies", "http error 401", "private video", "members-only", "members only"], "authentication"),
        (&["requested format is not available", "no video formats found"], "format"),
        (&["video unavailable", "has been removed", "not available", "http error 404", "does not exist"], "unavailable"),
        (&["unsupported url", "no suitable extractor"], "unsupported"),
        (&["timeout", "timed out", "connection", "http error 502", "http error 503", "http error 504", "temporary failure",
           "remote end closed", "incompleteread", "incomplete read", "ssl", "eof occurred", "getaddrinfo failed", "name resolution",
           "network is unreachable", "unable to download video data", "did not get any data blocks", "fragment", "http error 500"], "network"),
        (&["http error 403", "forbidden"], "forbidden"),
        (&["worker stopped unexpectedly", "worker finished without reporting", "worker exited before finishing"], "worker_crash"),
    ];
    for (needles, code) in pairs {
        if needles.iter().any(|n| text.contains(n)) { return Some(code); }
    }
    Some("unknown")
}

pub struct JobStore {
    path: PathBuf,
    jobs: Mutex<Vec<Job>>,           // oldest first; the API lists newest first
    pub revision: AtomicU64,
    pub recovered: AtomicU64,
    last_save: Mutex<f64>,
    pub save_error: Mutex<Option<String>>,
}

impl JobStore {
    pub fn load(root: &Path) -> JobStore {
        let path = root.join("queue.json");
        let mut list: Vec<Job> = Vec::new();
        let mut recovered = 0;
        for candidate in [path.clone(), path.with_extension("bak")] {
            let Ok(bytes) = std::fs::read(&candidate) else { continue };
            let Ok(Value::Array(items)) = serde_json::from_slice::<Value>(&bytes) else { continue };
            for item in items {
                if let Ok(mut job) = serde_json::from_value::<Job>(item) {
                    job.cancel = Arc::new(AtomicBool::new(false));
                    match job.status.as_str() {
                        "cancelling" => { job.status = "cancelled".into(); job.interrupted = false; }
                        "pausing" => { job.status = "paused".into(); job.interrupted = false; }
                        "completed" | "failed" | "cancelled" | "paused" => {}
                        _ => { job.status = "paused".into(); job.interrupted = true; }
                    }
                    if job.interrupted {
                        recovered += 1;
                        job.phase = "interrupted".into(); job.speed = None; job.eta = None; job.error = None;
                    }
                    list.push(job);
                }
            }
            break;
        }
        let store = JobStore { path, jobs: Mutex::new(list), revision: AtomicU64::new(1), recovered: AtomicU64::new(recovered),
            last_save: Mutex::new(0.0), save_error: Mutex::new(None) };
        store.save(true);
        store
    }
    pub fn rev(&self) -> u64 { self.revision.load(Ordering::SeqCst) }
    fn bump(&self) { self.revision.fetch_add(1, Ordering::SeqCst); }

    pub fn save(&self, force: bool) {
        {
            let mut last = self.last_save.lock();
            if !force && now() - *last < 1.0 { return; }
            *last = now();
        }
        let records: Vec<Value> = self.jobs.lock().iter().filter_map(|j| serde_json::to_value(j).ok()).collect();
        *self.save_error.lock() = write_json(&self.path, &Value::Array(records), true).err().map(|e| e.to_string());
    }
    pub fn add(&self, jobs: Vec<Job>) -> Vec<Job> {
        self.jobs.lock().extend(jobs.iter().cloned());
        self.bump(); self.save(true);
        jobs
    }
    pub fn get(&self, id: &str) -> Option<Job> {
        self.jobs.lock().iter().find(|j| j.id == id).cloned()
    }
    pub fn all(&self) -> Vec<Job> {
        self.jobs.lock().iter().rev().cloned().collect()
    }
    pub fn snapshot(&self) -> (u64, Vec<Value>) {
        let jobs = self.jobs.lock();
        (self.rev(), jobs.iter().rev().map(|j| j.public()).collect())
    }
    /// Change a task; `attempt` (the cancel flag of the worker making the change) stops late updates from an
    /// older attempt overwriting a retried task.
    pub fn update<F: FnOnce(&mut Job)>(&self, id: &str, attempt: Option<&Arc<AtomicBool>>, change: F) -> Option<Job> {
        let (job, force) = {
            let mut jobs = self.jobs.lock();
            let job = jobs.iter_mut().find(|j| j.id == id)?;
            if let Some(flag) = attempt { if !Arc::ptr_eq(flag, &job.cancel) { return None; } }
            let before = job.status.clone();
            change(job);
            job.updated_at = now();
            let force = job.status != before || matches!(job.status.as_str(), "completed" | "failed" | "cancelled" | "paused" | "queued");
            (job.clone(), force)
        };
        self.bump(); self.save(force);
        Some(job)
    }
    pub fn retry(&self, id: &str) -> Option<Job> {
        let job = {
            let mut jobs = self.jobs.lock();
            let job = jobs.iter_mut().find(|j| j.id == id)?;
            if !matches!(job.status.as_str(), "failed" | "cancelled" | "paused") { return None; }
            job.cancel.store(true, Ordering::SeqCst);
            job.cancel = Arc::new(AtomicBool::new(false));
            job.status = "queued".into(); job.error = None; job.speed = None; job.eta = None; job.filename = None;
            job.preview_filename = None; job.pause_requested = false; job.interrupted = false; job.auto_retries = 0;
            job.retry_at = 0.0; job.phase = "resuming".into(); job.attempt += 1; job.updated_at = now();
            job.clone()
        };
        self.bump(); self.save(true);
        Some(job)
    }
    pub fn remove(&self, ids: &[String]) -> Value {
        let mut removed = vec![]; let mut missing = vec![]; let mut stopped = 0;
        {
            let mut jobs = self.jobs.lock();
            for id in ids {
                if let Some(index) = jobs.iter().position(|j| &j.id == id) {
                    let job = jobs.remove(index);
                    job.cancel.store(true, Ordering::SeqCst);
                    if !matches!(job.status.as_str(), "completed" | "failed" | "cancelled" | "paused") { stopped += 1; }
                    removed.push(id.clone());
                } else { missing.push(id.clone()); }
            }
        }
        self.bump(); self.save(true);
        json!({"removed": removed, "missing": missing, "stopped": stopped})
    }
    pub fn clear(&self, include_active: bool) -> Value {
        let (removed, stopped, remaining) = {
            let mut jobs = self.jobs.lock();
            let before = jobs.len();
            let mut stopped = 0;
            jobs.retain(|j| {
                let drop = include_active || j.finished();
                if drop && !j.finished() && j.status != "paused" { j.cancel.store(true, Ordering::SeqCst); stopped += 1; }
                !drop
            });
            (before - jobs.len(), stopped, jobs.len())
        };
        self.bump(); self.save(true);
        json!({"removed": removed, "stopped": stopped, "remaining": remaining})
    }
    pub fn checkpoint_for_shutdown(&self) {
        {
            let mut jobs = self.jobs.lock();
            for job in jobs.iter_mut() {
                if !matches!(job.status.as_str(), "completed" | "failed" | "cancelled" | "paused" | "cancelling" | "pausing") {
                    job.interrupted = true; job.pause_requested = true; job.cancel.store(true, Ordering::SeqCst);
                }
            }
        }
        self.bump(); self.save(true);
    }
    pub fn counts(&self) -> HashMap<String, usize> {
        let mut map = HashMap::new();
        for job in self.jobs.lock().iter() { *map.entry(job.status.clone()).or_insert(0) += 1; }
        map
    }
}
