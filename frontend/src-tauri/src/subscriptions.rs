//! Opt-in channel and playlist checks while DropDL is open (subscriptions.json, same format as 3.0):
//! new entries that match the filters are queued, skipping anything already downloaded.
use crate::api::{base_job, checked_url, err, ok, Res};
use crate::core::*;
use crate::engine::Engine;
use axum::extract::{Path as UrlPath, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::Arc;

type Shared = Arc<Engine>;
static LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/subscriptions", get(list).post(add))
        .route("/api/subscriptions/:id/toggle", post(toggle))
        .route("/api/subscriptions/:id/remove", post(remove))
        .route("/api/subscriptions/:id/check", post(check_now))
}

fn load(e: &Engine) -> Vec<Value> {
    std::fs::read_to_string(e.root.join("subscriptions.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v.as_array().cloned()).unwrap_or_default()
}
fn save(e: &Engine, rows: &[Value]) {
    let path = e.root.join("subscriptions.json");
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, Value::Array(rows.to_vec()).to_string()).is_ok() { let _ = std::fs::rename(&tmp, &path); }
}

async fn list(State(e): State<Shared>) -> Res { ok(json!({"subscriptions": load(&e)})) }

async fn add(State(e): State<Shared>, Json(b): Json<Value>) -> Res {
    let name = b["name"].as_str().unwrap_or("").trim().to_string();
    if name.is_empty() || name.chars().count() > 80 { return Err(err(422, "Give the subscription a name (up to 80 characters).")); }
    let url = checked_url(b["url"].as_str().unwrap_or(""))?;
    let interval = b["interval_hours"].as_i64().unwrap_or(24);
    if !(1..=720).contains(&interval) { return Err(err(422, "Check every 1 to 720 hours.")); }
    let mode = b["mode"].as_str().unwrap_or("video");
    if !["video", "audio", "both"].contains(&mode) { return Err(err(422, "Unknown mode.")); }
    let quality = b["quality"].as_str().unwrap_or("1080p");
    let row = json!({"id": new_id(), "name": name, "url": url, "interval_hours": interval, "mode": mode, "quality": quality,
        "title_contains": b["title_contains"].as_str().unwrap_or("").chars().take(100).collect::<String>(),
        "max_duration": b["max_duration"].as_i64().unwrap_or(0).clamp(0, 86400), "enabled": true, "next_check": now(), "last_check": null, "error": null});
    let _g = LOCK.lock();
    let mut rows = load(&e); rows.push(row.clone()); save(&e, &rows);
    ok(row)
}

async fn toggle(State(e): State<Shared>, UrlPath(id): UrlPath<String>, Json(b): Json<Value>) -> Res {
    let _g = LOCK.lock();
    let mut rows = load(&e);
    let row = rows.iter_mut().find(|r| r["id"] == json!(id)).ok_or_else(|| err(404, "Subscription not found."))?;
    row["enabled"] = json!(b["enabled"].as_bool().unwrap_or(true));
    let out = row.clone();
    save(&e, &rows);
    ok(out)
}

async fn remove(State(e): State<Shared>, UrlPath(id): UrlPath<String>) -> Res {
    let _g = LOCK.lock();
    let rows: Vec<Value> = load(&e).into_iter().filter(|r| r["id"] != json!(id)).collect();
    save(&e, &rows);
    ok(json!({"ok": true}))
}

async fn check_now(State(e): State<Shared>, UrlPath(id): UrlPath<String>) -> Res {
    let _g = LOCK.lock();
    let mut rows = load(&e);
    let row = rows.iter_mut().find(|r| r["id"] == json!(id)).ok_or_else(|| err(404, "Subscription not found."))?;
    row["next_check"] = json!(0);
    save(&e, &rows);
    ok(json!({"ok": true}))
}

fn check(e: &Engine, row: &Value) -> Result<usize, String> {
    let url = checked_url(row["url"].as_str().unwrap_or("")).map_err(|_| "This link can no longer be checked.".to_string())?;
    let result = e.playlist(&url, 1, 100)?;
    let filter = row["title_contains"].as_str().unwrap_or("").to_lowercase();
    let max = row["max_duration"].as_f64().unwrap_or(0.0);
    let urls: Vec<String> = result["entries"].as_array().cloned().unwrap_or_default().iter().filter(|en| {
        en["url"].is_string() && (filter.is_empty() || en["title"].as_str().unwrap_or("").to_lowercase().contains(&filter))
            && (max <= 0.0 || en["duration"].as_f64().map(|d| d <= max).unwrap_or(false))
    }).filter_map(|en| en["url"].as_str().map(String::from)).collect();
    let mode = row["mode"].as_str().unwrap_or("video");
    let quality = row["quality"].as_str().unwrap_or("1080p");
    let known: Vec<String> = e.jobs.all().iter().filter(|j| j.status != "failed" && j.status != "cancelled").map(|j| format!("{}|{}", j.url, j.kind)).collect();
    let mut created = vec![];
    let batch = new_id();
    for u in &urls {
        let kinds: Vec<&str> = if mode == "both" { vec!["video", "audio"] } else { vec![mode] };
        for kind in kinds {
            if known.contains(&format!("{u}|{kind}")) { continue; }
            let (container, q) = if kind == "video" { ("mp4", quality) } else { ("mp3", "best") };
            let mut job = base_job(e, u, kind, container, q);
            job.batch_id = Some(batch.clone());
            created.push(job);
        }
    }
    let n = created.len();
    if n > 0 { e.jobs.add(created); }
    Ok(n)
}

/// Background checks every 10 seconds for subscriptions that are due.
pub fn start(engine: Arc<Engine>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(10));
        for row in load(&engine) {
            if !row["enabled"].as_bool().unwrap_or(false) || row["next_check"].as_f64().unwrap_or(0.0) > now() { continue; }
            let (count, error) = match check(&engine, &row) { Ok(n) => (n, Value::Null), Err(m) => (0, json!(m)) };
            let _g = LOCK.lock();
            let mut rows = load(&engine);
            if let Some(cur) = rows.iter_mut().find(|r| r["id"] == row["id"]) {
                let hours = cur["interval_hours"].as_f64().unwrap_or(24.0);
                cur["last_check"] = json!(now()); cur["next_check"] = json!(now() + hours * 3600.0); cur["error"] = error; cur["last_matches"] = json!(count);
                save(&engine, &rows);
            }
        }
    });
}
