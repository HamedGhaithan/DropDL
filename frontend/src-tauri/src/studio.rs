//! Clip Studio for the Rust engine: projects (catalogue in studio-projects.json, timelines in
//! editor-projects/<sha256>.json with 30 recovery snapshots), editor export, smart tools and transcripts.
//! Same files and API shapes as DropDL 3.0, so projects made with the Python edition open unchanged.
use crate::api::{base_job, blocking, err, ok, ApiError, Res};
use crate::core::*;
use crate::engine::Engine;
use crate::{analysis, editor, tools, transcripts};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

type Shared = Arc<Engine>;
static PROJECT_ID: Lazy<Regex> = Lazy::new(|| Regex::new(r"^p[0-9a-f]{20}$").unwrap());
static LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));
static HISTORY_LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));
const ASPECTS: [&str; 6] = ["16:9", "9:16", "1:1", "4:5", "4:3", "original"];

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/studio/projects", get(list_projects).post(create_project))
        .route("/api/studio/projects/:id", get(open_project))
        .route("/api/studio/projects/:id/rename", post(rename_project))
        .route("/api/studio/projects/:id/duplicate", post(duplicate_project))
        .route("/api/studio/projects/:id/remove", post(remove_project))
        .route("/api/studio/projects/:id/poster", get(project_poster))
        .route("/api/studio/analyze/silence", post(analyze_silence))
        .route("/api/studio/analyze/scenes", post(analyze_scenes))
        .route("/api/studio/analyze/beats", post(analyze_beats))
        .route("/api/studio/analyze/loudness", post(analyze_loudness))
        .route("/api/studio/transcript/:id", get(get_transcript))
        .route("/api/studio/transcript/:id/fetch", post(fetch_transcript))
        .route("/api/studio/transcript/:id/import", post(import_transcript))
        .route("/api/studio/transcript/:id/remove", post(remove_transcript))
        .route("/api/studio/transcript/:id/export", get(export_transcript))
        .route("/api/studio/transcripts/search", get(search_transcripts))
        .route("/api/editor/projects/:id", get(load_editor_project).put(save_editor_project))
        .route("/api/editor/export", post(editor_export))
        .route("/api/jobs/:id/waveform", get(waveform))
        .route("/api/library/:id", get(media_record))
}

fn is_project(id: &str) -> bool { PROJECT_ID.is_match(id) }
fn catalogue(e: &Engine) -> PathBuf { e.root.join("studio-projects.json") }
fn load(e: &Engine) -> Vec<Value> {
    std::fs::read_to_string(catalogue(e)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v.as_array().cloned())
        .map(|a| a.into_iter().filter(|i| i["id"].as_str().map(is_project).unwrap_or(false)).collect()).unwrap_or_default()
}
fn store(e: &Engine, items: &[Value]) -> Result<(), ApiError> {
    let path = catalogue(e);
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(items).unwrap_or_default()).map_err(|x| err(500, x.to_string()))?;
    std::fs::rename(&tmp, &path).map_err(|x| err(500, x.to_string()))
}
fn record(e: &Engine, id: &str) -> Result<Value, ApiError> {
    if !is_project(id) { return Err(err(404, "Project not found.")); }
    load(e).into_iter().find(|i| i["id"] == json!(id)).ok_or_else(|| err(404, "Project not found."))
}
fn clean_name(value: &str) -> Result<String, ApiError> {
    let name: String = value.chars().filter(|c| !c.is_control()).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect();
    if name.is_empty() { return Err(err(422, "Give the project a name.")); }
    Ok(name)
}
fn template(name: &str) -> Option<(&'static str, &'static str, Value)> {
    Some(match name {
        "podcast" => ("Podcast clip", "9:16", json!({"fit": "blur", "height": 1920, "caption_style": "pop", "loudness": -14, "duck": true, "export_preset": "shorts"})),
        "short" => ("Captioned short", "9:16", json!({"fit": "blur", "height": 1920, "caption_style": "karaoke", "loudness": -14, "export_preset": "shorts"})),
        "music" => ("Music video", "16:9", json!({"fit": "crop", "height": 1080, "loudness": -14, "export_preset": "youtube"})),
        "tutorial" => ("Tutorial", "16:9", json!({"fit": "fit", "height": 1080, "caption_style": "boxed", "loudness": -16, "duck": true, "export_preset": "youtube"})),
        _ => return None,
    })
}
fn blank(aspect: &str) -> Value {
    json!({"segments": [], "ratio": aspect, "rotate": 0, "flip": false, "brightness": 0, "contrast": 1, "saturation": 1, "volume": 1, "fadeIn": 0, "fadeOut": 0})
}
fn referenced(project: &Value) -> Vec<String> {
    let mut ids: Vec<String> = vec![];
    for p in project["segments"].as_array().cloned().unwrap_or_default() { if let Some(i) = p["source_job_id"].as_str() { if !ids.contains(&i.to_string()) { ids.push(i.into()); } } }
    if let Some(i) = project["soundtrack"]["source_job_id"].as_str() { if !ids.contains(&i.to_string()) { ids.push(i.into()); } }
    ids
}
fn usable(e: &Engine, id: &str) -> Option<Job> {
    e.jobs.get(id).filter(|j| j.status == "completed" && j.filename.as_ref().map(|f| Path::new(f).is_file()).unwrap_or(false))
}
fn source(e: &Engine, id: &str) -> Result<Job, ApiError> { usable(e, id).ok_or_else(|| err(409, "This clip's file is not available.")) }
fn probe(e: &Engine, path: &str) -> Result<Map<String, Value>, ApiError> { tools::probe(Path::new(path), &e.root).map_err(|m| err(422, m)) }
fn ffmpeg(e: &Engine) -> Result<PathBuf, ApiError> { e.tool("ffmpeg").ok_or_else(|| err(424, "FFmpeg is missing. Reinstall DropDL.")) }

/// A completed task for a local file (reused when one exists), adding the file to the media library.
pub fn register_file(e: &Engine, path: &str, title: &str) -> Option<String> {
    let file = Path::new(path);
    if !file.is_file() { return None; }
    if let Some(j) = e.jobs.all().into_iter().find(|j| j.status == "completed" && j.filename.as_deref() == Some(path)) { return Some(j.id); }
    let meta = tools::probe(file, &e.root).ok()?;
    let kind = meta["kind"].as_str().unwrap_or("video").to_string();
    let stem = file.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let title = if title.is_empty() { stem } else { title.to_string() };
    let rec = e.library.add(file, &title, &kind, "Local", "", false, meta, false).ok().flatten();
    let url = rec.as_ref().and_then(|r| r["url"].as_str().filter(|u| !u.is_empty()).map(String::from))
        .unwrap_or_else(|| format!("local://{}", rec.as_ref().and_then(|r| r["id"].as_str()).unwrap_or("file")));
    let container = file.extension().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
    let mut job = base_job(e, &url, &kind, &container, "best");
    job.purpose = "preview".into(); job.title = title; job.status = "completed".into(); job.percent = 100.0;
    job.filename = Some(path.into()); job.preview_filename = Some(path.into()); job.source_filename = Some(path.into());
    Some(e.jobs.add(vec![job])[0].id.clone())
}

fn relink(e: &Engine, project: Value, media: &Map<String, Value>) -> (Value, usize) {
    let mut mapping: HashMap<String, String> = HashMap::new();
    for id in referenced(&project) {
        if usable(e, &id).is_some() { continue; }
        let known = media.get(&id).cloned().unwrap_or(Value::Null);
        if let Some(p) = known["path"].as_str() {
            if let Some(new) = register_file(e, p, known["title"].as_str().unwrap_or("")) { if new != id { mapping.insert(id, new); } }
        }
    }
    if mapping.is_empty() { return (project, 0); }
    let mut p = project;
    if let Some(segs) = p["segments"].as_array_mut() {
        for s in segs { if let Some(new) = s["source_job_id"].as_str().and_then(|i| mapping.get(i)) { s["source_job_id"] = json!(new); } }
    }
    if let Some(new) = p["soundtrack"]["source_job_id"].as_str().and_then(|i| mapping.get(i)).cloned() { p["soundtrack"]["source_job_id"] = json!(new); }
    let n = mapping.len();
    (p, n)
}

/// Refresh a project's card after its timeline was saved.
fn touch(e: &Engine, id: &str, project: &Value) {
    if !is_project(id) { return; }
    let _g = LOCK.lock();
    let mut items = load(e);
    let Some(rec) = items.iter_mut().find(|i| i["id"] == json!(id)) else { return };
    let ids = referenced(project);
    let mut media: Map<String, Value> = rec["media"].as_object().cloned().unwrap_or_default().into_iter().filter(|(k, _)| ids.contains(k)).collect();
    for k in &ids {
        if let Some(j) = e.jobs.get(k) { if let Some(f) = &j.filename {
            let title = if j.title.is_empty() { Path::new(f).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default() } else { j.title.clone() };
            media.insert(k.clone(), json!({"path": f, "title": title}));
        } }
    }
    let segs = project["segments"].as_array().cloned().unwrap_or_default();
    let first = segs.iter().min_by(|a, b| (a["offset"].as_f64().unwrap_or(0.0), a["track"].as_i64().unwrap_or(0)).partial_cmp(&(b["offset"].as_f64().unwrap_or(0.0), b["track"].as_i64().unwrap_or(0))).unwrap_or(std::cmp::Ordering::Equal));
    let poster = first.filter(|f| f["source_job_id"].is_string()).map(|f| {
        let (s, en) = (f["start"].as_f64().unwrap_or(0.0), f["end"].as_f64().unwrap_or(0.0));
        json!({"job": f["source_job_id"], "at": ((s + 1.5f64.min((en - s) / 3.0)) * 1000.0).round() / 1000.0})
    }).unwrap_or(Value::Null);
    rec["modified"] = json!(now()); rec["media"] = Value::Object(media); rec["clips"] = json!(segs.len());
    rec["ratio"] = project.get("ratio").cloned().unwrap_or(json!("original"));
    rec["duration"] = json!(if segs.is_empty() { 0.0 } else { (editor::timeline_duration(&segs) * 1000.0).round() / 1000.0 });
    rec["poster"] = poster;
    let _ = store(e, &items);
}

// ---------------------------------------------------------------- timeline snapshots (recovery history)
fn project_path(e: &Engine, id: &str) -> PathBuf { e.root.join("editor-projects").join(format!("{:x}.json", Sha256::digest(id.as_bytes()))) }

fn history(e: &Engine, id: &str) -> Vec<Value> {
    let path = project_path(e, id);
    for candidate in [path.clone(), path.with_extension("backup.json")] {
        if let Some(a) = std::fs::read_to_string(&candidate).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v.as_array().cloned()) {
            return a.into_iter().take(30).filter(|i| i["project"].is_object()).collect();
        }
    }
    vec![]
}

/// Checks the timeline the way 3.0's model did (shape and ranges), dropping private keys.
fn validate(project: &Value) -> Result<Value, ApiError> {
    let mut p = project.as_object().cloned().ok_or_else(|| err(422, "Invalid project."))?;
    p.retain(|k, _| !k.starts_with('_'));
    let segs = p.get("segments").and_then(|s| s.as_array()).cloned().unwrap_or_default();
    if segs.len() > 100 { return Err(err(422, "A timeline can hold up to 100 clips.")); }
    for s in &segs {
        let (a, b, sp) = (s["start"].as_f64().unwrap_or(-1.0), s["end"].as_f64().unwrap_or(0.0), s["speed"].as_f64().unwrap_or(1.0));
        if a < 0.0 || b - a < 0.05 { return Err(err(422, "Keep at least 0.05 seconds per segment.")); }
        if !(0.25..=4.0).contains(&sp) { return Err(err(422, "Speed must be between 0.25x and 4x.")); }
    }
    p.insert("segments".into(), json!(segs));
    if let Some(r) = p.get("ratio").and_then(|v| v.as_str()) { if !ASPECTS.contains(&r) { return Err(err(422, "Invalid frame shape.")); } }
    if p.get("texts").and_then(|t| t.as_array()).map(|t| t.len() > 500).unwrap_or(false) { return Err(err(422, "Too many text cues.")); }
    Ok(Value::Object(p))
}

fn store_project(e: &Engine, id: &str, project: &Value) -> Result<Vec<Value>, ApiError> {
    let project = validate(project)?;
    let _g = HISTORY_LOCK.lock();
    let mut list = history(e, id);
    if list.first().map(|h| h["project"] == project).unwrap_or(false) { return Ok(list); }
    let path = project_path(e, id);
    std::fs::create_dir_all(path.parent().unwrap()).map_err(|x| err(500, x.to_string()))?;
    if !list.is_empty() { let _ = std::fs::write(path.with_extension("backup.json"), Value::Array(list.clone()).to_string()); }
    list.truncate(29);
    list.insert(0, json!({"id": new_id(), "time": now(), "project": project}));
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, Value::Array(list.clone()).to_string()).map_err(|x| err(500, x.to_string()))?;
    std::fs::rename(&tmp, &path).map_err(|x| err(500, x.to_string()))?;
    Ok(list)
}

fn snapshot(e: &Engine, id: &str) -> Option<Value> { let _g = HISTORY_LOCK.lock(); history(e, id).first().map(|h| h["project"].clone()) }

async fn load_editor_project(State(e): State<Shared>, UrlPath(id): UrlPath<String>) -> Res {
    blocking(move || { let _g = HISTORY_LOCK.lock(); ok(json!({"history": history(&e, &id)})) }).await
}
async fn save_editor_project(State(e): State<Shared>, UrlPath(id): UrlPath<String>, Json(body): Json<Value>) -> Res {
    blocking(move || {
        if id.len() > 100 { return Err(err(422, "Invalid project identity.")); }
        if is_project(&id) { record(&e, &id)?; }
        let list = store_project(&e, &id, &body["project"])?;
        touch(&e, &id, &list[0]["project"]);
        ok(json!({"history": list}))
    }).await
}

// ---------------------------------------------------------------- projects
async fn list_projects(State(e): State<Shared>) -> Res {
    blocking(move || {
        let mut items = load(&e);
        items.sort_by(|a, b| b["modified"].as_f64().unwrap_or(0.0).partial_cmp(&a["modified"].as_f64().unwrap_or(0.0)).unwrap_or(std::cmp::Ordering::Equal));
        for i in items.iter_mut() {
            let missing = i["media"].as_object().map(|m| m.values().filter(|v| !Path::new(v["path"].as_str().unwrap_or("")).is_file()).count()).unwrap_or(0);
            i["missing"] = json!(missing);
        }
        ok(json!({"projects": items}))
    }).await
}

async fn create_project(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    blocking(move || {
        let tpl = body["template"].as_str().and_then(template);
        if body["template"].is_string() && tpl.is_none() { return Err(err(422, "Unknown template.")); }
        let aspect = tpl.as_ref().map(|t| t.1.to_string()).unwrap_or_else(|| body["aspect"].as_str().unwrap_or("16:9").to_string());
        if !ASPECTS.contains(&aspect.as_str()) { return Err(err(422, "Invalid frame shape.")); }
        let mut project = blank(&aspect);
        if let Some((_, _, settings)) = &tpl { for (k, v) in settings.as_object().unwrap() { project[k] = v.clone(); } }
        let (mut cursor, mut titles) = (0.0f64, vec![]);
        let mut seen = vec![];
        for id in body["media"].as_array().cloned().unwrap_or_default().iter().filter_map(|v| v.as_str()).take(50) {
            if seen.contains(&id) { continue; }
            seen.push(id);
            let job = usable(&e, id).ok_or_else(|| err(409, "A chosen file is not ready or was moved."))?;
            let info = probe(&e, job.filename.as_deref().unwrap())?;
            let d = info["duration"].as_f64().unwrap_or(0.0);
            if d < 0.05 { return Err(err(422, "A chosen file has no usable duration.")); }
            project["segments"].as_array_mut().unwrap().push(json!({"source_job_id": job.id, "start": 0, "end": (d * 1000.0).round() / 1000.0, "speed": 1, "gain": 1, "offset": (cursor * 1000.0).round() / 1000.0, "track": 0}));
            cursor += d;
            titles.push(if job.title.is_empty() { Path::new(job.filename.as_deref().unwrap()).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default() } else { job.title.clone() });
        }
        let rec = {
            let _g = LOCK.lock();
            let mut items = load(&e);
            if items.len() >= 500 { return Err(err(409, "You have 500 projects. Delete some before creating more.")); }
            let given = body["name"].as_str().unwrap_or("").trim().to_string();
            let name = if !given.is_empty() { clean_name(&given)? } else if let Some(t) = titles.first() { clean_name(t)? } else {
                let stem = tpl.as_ref().map(|t| t.0).unwrap_or("Untitled project");
                let taken: Vec<String> = items.iter().filter_map(|i| i["name"].as_str().map(String::from)).collect();
                let mut n = 1; while taken.contains(&format!("{stem} {n}")) { n += 1; }
                format!("{stem} {n}")
            };
            let t = now();
            let rec = json!({"id": format!("p{}", &new_id()[..20]), "name": name, "created": t, "modified": t, "aspect": aspect, "ratio": aspect, "duration": 0, "clips": 0, "media": {}, "poster": null});
            items.push(rec.clone());
            store(&e, &items)?;
            rec
        };
        let id = rec["id"].as_str().unwrap().to_string();
        store_project(&e, &id, &project)?;
        touch(&e, &id, &project);
        Ok((axum::http::StatusCode::CREATED, Json(record(&e, &id)?)).into_response())
    }).await
}

async fn open_project(State(e): State<Shared>, UrlPath(id): UrlPath<String>) -> Res {
    blocking(move || {
        let mut rec = record(&e, &id)?;
        let project = snapshot(&e, &id).unwrap_or_else(|| blank(rec["aspect"].as_str().unwrap_or("16:9")));
        let (project, relinked) = relink(&e, project, &rec["media"].as_object().cloned().unwrap_or_default());
        if relinked > 0 { store_project(&e, &id, &project)?; touch(&e, &id, &project); rec = record(&e, &id)?; }
        let missing: Vec<String> = referenced(&project).into_iter().filter(|i| usable(&e, i).is_none()).collect();
        ok(json!({"record": rec, "project": project, "relinked": relinked, "missing": missing}))
    }).await
}

async fn rename_project(State(e): State<Shared>, UrlPath(id): UrlPath<String>, Json(body): Json<Value>) -> Res {
    blocking(move || {
        let name = clean_name(body["name"].as_str().unwrap_or(""))?;
        let _g = LOCK.lock();
        let mut items = load(&e);
        let rec = items.iter_mut().find(|i| i["id"] == json!(id)).ok_or_else(|| err(404, "Project not found."))?;
        rec["name"] = json!(name); rec["modified"] = json!(now());
        let out = rec.clone();
        store(&e, &items)?;
        ok(out)
    }).await
}

async fn duplicate_project(State(e): State<Shared>, UrlPath(id): UrlPath<String>) -> Res {
    blocking(move || {
        let src = record(&e, &id)?;
        let project = snapshot(&e, &id).unwrap_or_else(|| blank(src["aspect"].as_str().unwrap_or("16:9")));
        let copy = {
            let _g = LOCK.lock();
            let mut items = load(&e);
            let mut copy = src.clone();
            let t = now();
            let base: String = src["name"].as_str().unwrap_or("Project").chars().take(72).collect();
            copy["id"] = json!(format!("p{}", &new_id()[..20])); copy["name"] = json!(clean_name(&format!("{base} (copy)"))?);
            copy["created"] = json!(t); copy["modified"] = json!(t);
            if let Some(o) = copy.as_object_mut() { o.remove("missing"); }
            items.push(copy.clone());
            store(&e, &items)?;
            copy
        };
        store_project(&e, copy["id"].as_str().unwrap(), &project)?;
        Ok((axum::http::StatusCode::CREATED, Json(copy)).into_response())
    }).await
}

async fn remove_project(State(e): State<Shared>, UrlPath(id): UrlPath<String>) -> Res {
    blocking(move || {
        {
            let _g = LOCK.lock();
            let items = load(&e);
            if !items.iter().any(|i| i["id"] == json!(id)) { return Err(err(404, "Project not found.")); }
            store(&e, &items.into_iter().filter(|i| i["id"] != json!(id)).collect::<Vec<_>>())?;
        }
        let path = project_path(&e, &id);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("backup.json"));
        if let Ok(dir) = std::fs::read_dir(e.root.join("thumbnails")) {
            for f in dir.flatten() { if f.file_name().to_string_lossy().starts_with(&format!("studio-{id}-")) { let _ = std::fs::remove_file(f.path()); } }
        }
        ok(json!({"ok": true}))
    }).await
}

async fn project_poster(State(e): State<Shared>, UrlPath(id): UrlPath<String>, headers: axum::http::HeaderMap) -> Res {
    let e2 = e.clone();
    let target = blocking(move || -> Result<PathBuf, ApiError> {
        let rec = record(&e2, &id)?;
        let poster = rec["poster"].clone();
        let job = poster["job"].as_str().and_then(|j| usable(&e2, j)).filter(|j| j.kind != "audio").ok_or_else(|| err(404, "This project has no picture yet."))?;
        let file = job.filename.clone().unwrap();
        let at = poster["at"].as_f64().unwrap_or(0.0);
        let folder = e2.root.join("thumbnails");
        let _ = std::fs::create_dir_all(&folder);
        let key = format!("{:x}", Sha1::digest(format!("{file}|{at}").as_bytes()));
        let target = folder.join(format!("studio-{id}-{}.jpg", &key[..16]));
        if !target.exists() {
            if let Ok(dir) = std::fs::read_dir(&folder) { for f in dir.flatten() { if f.file_name().to_string_lossy().starts_with(&format!("studio-{id}-")) { let _ = std::fs::remove_file(f.path()); } } }
            let ok = tools::command(&ffmpeg(&e2)?).args(["-nostdin", "-v", "error", "-y", "-ss", &at.max(0.0).to_string(), "-i", &file, "-frames:v", "1", "-vf", "scale=640:-2", "-q:v", "4"])
                .arg(&target).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().map(|s| s.success()).unwrap_or(false);
            if !ok || !target.exists() { return Err(err(404, "This project has no picture yet.")); }
        }
        Ok(target)
    }).await?;
    let mut r = crate::api::send_file(target, &headers, true).await?;
    r.headers_mut().insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
    Ok(r)
}

// ---------------------------------------------------------------- smart tools
fn range_of(body: &Value) -> Result<(String, f64, f64), ApiError> {
    let id = body["source_job_id"].as_str().filter(|s| s.len() <= 100).ok_or_else(|| err(422, "Choose a clip."))?.to_string();
    let (start, end) = (body["start"].as_f64().unwrap_or(0.0), body["end"].as_f64().unwrap_or(0.0));
    if start < 0.0 || end <= 0.0 || !start.is_finite() || !end.is_finite() { return Err(err(422, "Invalid range.")); }
    Ok((id, start, end))
}

async fn analyze_silence(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    blocking(move || {
        let (id, start, end) = range_of(&body)?;
        let threshold = body["threshold"].as_f64().unwrap_or(-35.0).clamp(-70.0, -10.0);
        let minimum = body["minimum"].as_f64().unwrap_or(0.6).clamp(0.2, 5.0);
        let padding = body["padding"].as_f64().unwrap_or(0.12).clamp(0.0, 1.0);
        let job = source(&e, &id)?;
        let file = job.filename.clone().unwrap();
        let info = probe(&e, &file)?;
        if info["audio_codec"].is_null() { return Err(err(422, "This clip has no sound to analyse.")); }
        let duration = info["duration"].as_f64().unwrap_or(0.0);
        let end = end.min(duration);
        if end - start < 0.2 { return Err(err(422, "Select a longer clip.")); }
        let quiet = analysis::silences(&ffmpeg(&e)?, &e.root, Path::new(&file), threshold, minimum, duration).map_err(|m| err(422, m))?;
        let inside: Vec<[f64; 2]> = quiet.iter().filter(|[a, b]| *b > start && *a < end).map(|[a, b]| [a.max(start), b.min(end)]).collect();
        let keep = analysis::keep_ranges(&quiet, start, end, padding);
        let kept: f64 = keep.iter().map(|[a, b]| b - a).sum();
        ok(json!({"silences": inside, "keep": keep, "removed": ((((end - start) - kept) * 1000.0).round() / 1000.0).max(0.0) + 0.0}))
    }).await
}

async fn analyze_scenes(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    blocking(move || {
        let (id, start, end) = range_of(&body)?;
        let job = source(&e, &id)?;
        let file = job.filename.clone().unwrap();
        if probe(&e, &file)?["video_codec"].is_null() { return Err(err(422, "This clip has no picture to analyse.")); }
        let cuts = analysis::scenes(&ffmpeg(&e)?, &e.root, Path::new(&file), body["sensitivity"].as_f64().unwrap_or(0.35)).map_err(|m| err(422, m))?;
        ok(json!({"cuts": cuts.into_iter().filter(|m| start + 0.2 < *m && *m < end - 0.2).collect::<Vec<_>>()}))
    }).await
}

async fn analyze_beats(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    blocking(move || {
        let (id, start, end) = range_of(&body)?;
        let job = source(&e, &id)?;
        let file = job.filename.clone().unwrap();
        if probe(&e, &file)?["audio_codec"].is_null() { return Err(err(422, "This file has no sound to find beats in.")); }
        analysis::beats(&ffmpeg(&e)?, &e.root, Path::new(&file), start, Some(end)).map(|v| Json(v).into_response()).map_err(|m| err(422, m))
    }).await
}

async fn analyze_loudness(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    blocking(move || {
        let (id, start, end) = range_of(&body)?;
        let job = source(&e, &id)?;
        analysis::loudness(&ffmpeg(&e)?, &e.root, Path::new(job.filename.as_deref().unwrap()), start, Some(end))
            .map(|v| Json(v).into_response()).map_err(|_| err(422, "Loudness could not be measured for this clip."))
    }).await
}

// ---------------------------------------------------------------- transcripts
fn transcript_key(job: &Job) -> String {
    let file = job.filename.clone().unwrap_or_default();
    let resolved = std::fs::canonicalize(&file).map(|p| crate::library::clean(&p)).unwrap_or(file);
    format!("{:x}", Sha1::digest(resolved.to_lowercase().as_bytes()))[..32].to_string()
}
fn remote(job: &Job) -> bool { job.url.starts_with("http://") || job.url.starts_with("https://") }
fn view(job: &Job, rec: Option<Value>) -> Value {
    match rec {
        None => json!({"segments": [], "source": null, "language": "", "can_fetch": remote(job)}),
        Some(mut r) => { r["can_fetch"] = json!(remote(job)); r }
    }
}
fn save_transcript(e: &Engine, job: &Job, segments: Vec<Value>, language: &str, src: &str) -> Result<Value, ApiError> {
    if segments.is_empty() { return Err(err(422, "No timed lines were found.")); }
    let file = job.filename.clone().unwrap_or_default();
    let title = if job.title.is_empty() { Path::new(&file).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default() } else { job.title.clone() };
    let mut extra = Map::new();
    extra.insert("job_id".into(), json!(job.id)); extra.insert("path".into(), json!(file));
    transcripts::save(&e.root, "media", &transcript_key(job), segments.into_iter().take(20000).collect(), language, src, &title, extra).map_err(|m| err(500, m))
}

async fn get_transcript(State(e): State<Shared>, UrlPath(id): UrlPath<String>) -> Res {
    blocking(move || {
        let job = source(&e, &id)?;
        let mut rec = transcripts::load(&e.root, "media", &transcript_key(&job));
        if rec.is_none() {
            if let Some((segs, lang)) = transcripts::from_sidecar(Path::new(job.filename.as_deref().unwrap())) { rec = Some(save_transcript(&e, &job, segs, &lang, "file")?); }
        }
        ok(view(&job, rec))
    }).await
}

async fn fetch_transcript(State(e): State<Shared>, UrlPath(id): UrlPath<String>) -> Res {
    let e2 = e.clone();
    let (job, info) = blocking(move || -> Result<(Job, Value), ApiError> {
        let job = source(&e2, &id)?;
        if !remote(&job) { return Err(err(422, "This file did not come from a link, so there are no online captions. Import an .srt or .vtt file instead.")); }
        let info = e2.inspect_raw(&job.url).map_err(|m| err(422, format!("Captions could not be fetched: {}", m.chars().rev().take(300).collect::<String>().chars().rev().collect::<String>())))?;
        Ok((job, info))
    }).await?;
    let (url, language, kind) = transcripts::choose_track(&info).ok_or_else(|| err(404, "This video has no captions or automatic captions."))?;
    let text = crate::stream::client().get(&url).send().await.map_err(|x| err(422, format!("Captions could not be fetched: {x}")))?
        .text().await.map_err(|x| err(422, format!("Captions could not be fetched: {x}")))?;
    let segments = transcripts::parse(&text);
    if segments.is_empty() { return Err(err(404, "This video has no captions or automatic captions.")); }
    blocking(move || { let rec = save_transcript(&e, &job, segments, &language, &kind)?; ok(view(&job, Some(rec))) }).await
}

async fn import_transcript(State(e): State<Shared>, UrlPath(id): UrlPath<String>, Json(body): Json<Value>) -> Res {
    blocking(move || {
        let job = source(&e, &id)?;
        let text = body["text"].as_str().unwrap_or("");
        if text.trim().is_empty() { return Err(err(422, "The subtitle file is empty.")); }
        if text.len() > 4_000_000 { return Err(err(413, "The subtitle file is too large.")); }
        let rec = save_transcript(&e, &job, transcripts::parse(text), "", "import")?;
        ok(view(&job, Some(rec)))
    }).await
}

async fn remove_transcript(State(e): State<Shared>, UrlPath(id): UrlPath<String>) -> Res {
    blocking(move || { let job = source(&e, &id)?; transcripts::remove(&e.root, "media", &transcript_key(&job)); ok(view(&job, None)) }).await
}

#[derive(serde::Deserialize)]
struct ExportQuery { format: Option<String> }
async fn export_transcript(State(e): State<Shared>, UrlPath(id): UrlPath<String>, Query(q): Query<ExportQuery>) -> Res {
    blocking(move || {
        let job = source(&e, &id)?;
        let rec = transcripts::load(&e.root, "media", &transcript_key(&job)).ok_or_else(|| err(404, "There is no transcript for this clip yet."))?;
        let format = q.format.unwrap_or_else(|| "srt".into());
        let segs = rec["segments"].as_array().cloned().unwrap_or_default();
        let body = match format.as_str() { "srt" => transcripts::to_srt(&segs), "txt" => transcripts::to_text(&segs), _ => return Err(err(400, "Choose srt or txt.")) };
        let name: String = rec["title"].as_str().unwrap_or("transcript").chars().filter(|c| c.is_alphanumeric() || " -_.".contains(*c)).take(80).collect::<String>().trim().to_string();
        let name = if name.is_empty() { "transcript".into() } else { name };
        Ok(([(header::CONTENT_TYPE, "text/plain; charset=utf-8".to_string()), (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}.{format}\""))], body).into_response())
    }).await
}

#[derive(serde::Deserialize)]
struct SearchQuery { q: Option<String> }
async fn search_transcripts(State(e): State<Shared>, Query(q): Query<SearchQuery>) -> Res {
    let q = q.q.unwrap_or_default();
    if q.len() > 200 { return Err(err(422, "Search for fewer words.")); }
    blocking(move || ok(json!({"results": transcripts::search(&e.root, &q)}))).await
}

// ---------------------------------------------------------------- editor export, waveform, library record
async fn editor_export(State(e): State<Shared>, Json(body): Json<Value>) -> Res {
    blocking(move || {
        let project = validate(&body["project"])?;
        if project["segments"].as_array().map(|s| s.is_empty()).unwrap_or(true) { return Err(err(422, "Add a clip to the timeline before exporting.")); }
        let mut name = None;
        if let Some(pid) = body["project_id"].as_str() {
            if !is_project(pid) { return Err(err(422, "Invalid project.")); }
            name = record(&e, pid)?["name"].as_str().map(String::from);
        }
        let src_id = body["source_job_id"].as_str().unwrap_or("");
        let src = e.jobs.get(src_id).filter(|j| j.status == "completed" && j.filename.is_some()).ok_or_else(|| err(409, "Complete the source first."))?;
        if !Path::new(src.filename.as_deref().unwrap()).is_file() { return Err(err(410, "Source file is missing.")); }
        let mut sources = Map::new();
        for id in editor::source_order(&project, &src.id) {
            let item = e.jobs.get(&id).filter(|j| j.status == "completed" && j.filename.is_some()).ok_or_else(|| err(409, "A timeline source is not ready."))?;
            let file = item.filename.clone().unwrap();
            if !Path::new(&file).is_file() { return Err(err(410, "A timeline source is missing.")); }
            sources.insert(id, json!({"path": file, "metadata": probe(&e, &file)?}));
        }
        for p in project["segments"].as_array().unwrap() {
            let id = p["source_job_id"].as_str().filter(|s| !s.is_empty()).unwrap_or(&src.id);
            if p["end"].as_f64().unwrap_or(0.0) > sources[id]["metadata"]["duration"].as_f64().unwrap_or(0.0) + 0.05 { return Err(err(422, "A segment exceeds its source duration.")); }
        }
        if let Some(bed) = project.get("soundtrack").filter(|s| s.is_object()) {
            let info = &sources[bed["source_job_id"].as_str().unwrap_or("")]["metadata"];
            if info["audio_codec"].is_null() || bed["start"].as_f64().unwrap_or(0.0) >= info["duration"].as_f64().unwrap_or(0.0) { return Err(err(422, "Soundtrack has no usable audio.")); }
        }
        let format = project["export_format"].as_str().unwrap_or("mp4").to_string();
        let audio_only = ["mp3", "m4a", "wav"].contains(&format.as_str());
        let video = !audio_only && project["segments"].as_array().unwrap().iter().any(|p| {
            let id = p["source_job_id"].as_str().filter(|s| !s.is_empty()).unwrap_or(&src.id);
            !sources[id]["metadata"]["video_codec"].is_null()
        });
        if !video && !sources.values().any(|v| !v["metadata"]["audio_codec"].is_null()) { return Err(err(422, "This timeline has no audio to export.")); }
        if format == "gif" && !video { return Err(err(422, "An animated GIF needs at least one video clip.")); }
        let container = if video { match format.as_str() { "prores" => "mov", "gif" => "gif", _ => "mp4" } } else if audio_only { format.as_str() } else { "mp3" };
        let mut edit = project.clone();
        edit["_sources"] = Value::Object(sources); edit["_default_source"] = json!(src.id);
        if let Some(n) = &name { edit["_name"] = json!(n); }
        let mut job = base_job(&e, &src.url, if video { "video" } else { "audio" }, container, "best");
        job.purpose = "clip".into(); job.source_filename = src.filename.clone();
        job.title = name.clone().unwrap_or_else(|| format!("{} — edit", src.title));
        job.destination = Some(e.settings.str("export_directory"));
        job.conversion_options.insert("preset".into(), json!(if video { "device" } else { "mp3" }));
        job.conversion_options.insert("edit".into(), edit);
        let job = e.jobs.add(vec![job]).remove(0);
        Ok((axum::http::StatusCode::ACCEPTED, Json(job.public())).into_response())
    }).await
}

#[derive(serde::Deserialize)]
struct WaveQuery { variant: Option<String> }
async fn waveform(State(e): State<Shared>, UrlPath(id): UrlPath<String>, Query(q): Query<WaveQuery>, headers: axum::http::HeaderMap) -> Res {
    let variant = q.variant.unwrap_or_default();
    if !(variant.is_empty() || variant == "strip") { return Err(err(400, "Unknown waveform variant.")); }
    let e2 = e.clone();
    let target = blocking(move || -> Result<PathBuf, ApiError> {
        let job = e2.jobs.get(&id).filter(|j| j.status == "completed" && j.filename.is_some()).ok_or_else(|| err(409, "Source is not ready."))?;
        if !id.chars().all(|c| c.is_ascii_alphanumeric()) { return Err(err(400, "Invalid task.")); }
        let folder = e2.root.join("thumbnails");
        let _ = std::fs::create_dir_all(&folder);
        let target = folder.join(format!("{id}-wave{}.png", if variant.is_empty() { "" } else { "-strip" }));
        if !target.exists() {
            let spec = if variant.is_empty() { "aformat=channel_layouts=mono,showwavespic=s=1000x100:colors=70a8ff" } else { "aformat=channel_layouts=mono,showwavespic=s=4000x96:colors=5fd8a4:scale=sqrt" };
            let ok = tools::command(&ffmpeg(&e2)?).args(["-nostdin", "-v", "error", "-y", "-i", job.filename.as_deref().unwrap(), "-filter_complex", spec, "-frames:v", "1"]).arg(&target)
                .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().map(|s| s.success()).unwrap_or(false);
            if !ok { return Err(err(422, "Waveform unavailable (the source may have no audio).")); }
        }
        Ok(target)
    }).await?;
    crate::api::send_file(target, &headers, true).await
}

async fn media_record(State(e): State<Shared>, UrlPath(id): UrlPath<String>) -> Res {
    let rec = e.library.get(&id).ok_or_else(|| err(404, "Media not found."))?;
    if !rec["exists"].as_bool().unwrap_or(false) { return Err(err(410, "The file was moved or removed.")); }
    ok(rec)
}

/// Run an editor export job (called by the engine's task runner).
pub fn run_export(e: &Engine, job: &Job) -> Result<PathBuf, String> {
    let edit = job.conversion_options.get("edit").cloned().ok_or("Missing timeline.")?;
    let default = edit["_default_source"].as_str().unwrap_or("").to_string();
    let ffmpeg = e.tool("ffmpeg").ok_or("FFmpeg is missing. Reinstall DropDL.")?;
    let mut sources = vec![];
    for id in editor::source_order(&edit, &default) {
        let path = edit["_sources"][&id]["path"].as_str().ok_or("A timeline source is missing.")?.to_string();
        let meta = tools::probe(Path::new(&path), &e.root)?;
        sources.push((id, PathBuf::from(path), meta));
    }
    std::fs::create_dir_all(&job.directory).map_err(|x| x.to_string())?;
    let temp = PathBuf::from(&job.directory).join(format!("converted.tmp.{}", job.container));
    let cleanup = |t: &Path| for ext in ["filters.txt", "captions.ass", "chapters.txt"] { let _ = std::fs::remove_file(t.with_extension(ext)); };
    let (args, duration) = editor::build(&ffmpeg, &e.root, &edit, &default, &sources, &temp)?;
    let mut result = e.run_ffmpeg(job, args.clone(), duration);
    if result.is_err() && !job.cancel.load(std::sync::atomic::Ordering::SeqCst) && edit["encoder"].as_str() != Some("cpu") && args.iter().any(|a| crate::hardware::is_hardware(a)) {
        // A graphics driver can refuse a session the probe allowed (busy GPU, driver update): use the CPU.
        let mut cpu = edit.clone(); cpu["encoder"] = json!("cpu");
        let (args, duration) = editor::build(&ffmpeg, &e.root, &cpu, &default, &sources, &temp)?;
        result = e.run_ffmpeg(job, args, duration);
    }
    cleanup(&temp);
    if let Err(x) = result { let _ = std::fs::remove_file(&temp); return Err(x); }
    let destination = PathBuf::from(job.destination.clone().unwrap_or(job.directory.clone()));
    std::fs::create_dir_all(&destination).map_err(|x| x.to_string())?;
    let source_stem = Path::new(job.source_filename.as_deref().unwrap_or("edit")).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let stem = edit["_name"].as_str().map(|n| n.chars().filter(|c| !"<>:\"/\\|?*".contains(*c) && !c.is_control()).collect::<String>().trim_matches(|c| c == ' ' || c == '.').to_string())
        .filter(|s| !s.is_empty()).unwrap_or(source_stem);
    let final_path = destination.join(format!("{} [{} edited].{}", stem.chars().take(130).collect::<String>(), &job.id[..8], job.container));
    if final_path.exists() { let _ = std::fs::remove_file(&temp); return Err("Output path already exists; the original is preserved.".into()); }
    crate::engine::move_file(&temp, &final_path)?;
    Ok(final_path)
}
