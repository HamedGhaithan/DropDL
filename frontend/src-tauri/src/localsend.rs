//! Send finished files straight to a phone over Wi-Fi with LocalSend's open protocol (v2), like AirDrop:
//! nothing goes through the internet and nothing is downloaded again. The phone runs the free LocalSend app,
//! accepts the transfer, and can save it straight to the gallery.
//!
//! DropDL is only a sender here: it finds phones by asking every address on the local network (and the
//! last address of each Phone Link device first), then uses prepare-upload + upload. Outgoing connections
//! only, so no firewall rule is needed. LocalSend uses self-signed HTTPS certificates, which is expected.
use crate::api::{err, ok, Res};
use crate::core::*;
use crate::engine::Engine;
use axum::extract::{Path as UrlPath, Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

type Shared = Arc<Engine>;
const PORT: u16 = 53317;

static CLIENT: Lazy<reqwest::Client> = Lazy::new(|| reqwest::Client::builder()
    .danger_accept_invalid_certs(true)          // LocalSend devices use self-signed certificates
    .connect_timeout(Duration::from_millis(1500)).build().expect("client"));
static DEVICES: Lazy<Mutex<HashMap<String, Value>>> = Lazy::new(|| Mutex::new(HashMap::new()));

struct Transfer { info: Mutex<Value>, sent: AtomicU64, cancel: AtomicBool }
static TRANSFERS: Lazy<Mutex<Vec<Arc<Transfer>>>> = Lazy::new(|| Mutex::new(vec![]));

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/localsend/devices", get(devices))
        .route("/api/localsend/send", post(send))
        .route("/api/localsend/transfers", get(transfers))
        .route("/api/localsend/transfers/:id/cancel", post(cancel))
}

/// Who DropDL is to the phone (shown in LocalSend's "accept" dialog). The fingerprint is kept stable.
fn me(e: &Engine) -> Value {
    let file = e.root.join("localsend.json");
    let fp = std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v["fingerprint"].as_str().map(String::from))
        .unwrap_or_else(|| { let f = new_id() + &new_id(); let _ = std::fs::write(&file, json!({"fingerprint": f}).to_string()); f });
    let pc = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into());
    json!({"alias": format!("DropDL ({pc})"), "version": "2.1", "deviceModel": "DropDL", "deviceType": "desktop", "fingerprint": fp,
        "port": PORT, "protocol": "https", "download": false})
}

async fn probe(ip: String, info: Value) -> Option<Value> {
    for proto in ["https", "http"] {
        let url = format!("{proto}://{ip}:{PORT}/api/localsend/v2/register");
        let Ok(r) = CLIENT.post(&url).json(&info).timeout(Duration::from_millis(2500)).send().await else { continue };
        if !r.status().is_success() { continue; }
        let Ok(mut v) = r.json::<Value>().await else { continue };
        if v["fingerprint"] == info["fingerprint"] { return None; }   // ourselves
        v["ip"] = json!(ip); v["port"] = json!(PORT); v["protocol"] = json!(proto); v["seen"] = json!(now());
        return Some(v);
    }
    None
}

/// Phones with LocalSend open on this network. Known addresses first, then the whole local subnet.
async fn discover(e: &Shared) -> Vec<Value> {
    let info = me(e);
    let mut targets: Vec<String> = vec![];
    for ip in crate::phone::device_ips(e).into_iter().chain(DEVICES.lock().values().filter_map(|d| d["ip"].as_str().map(String::from))) {
        if !targets.contains(&ip) { targets.push(ip); }
    }
    if let Ok(extra) = std::env::var("DROPDL_LOCALSEND_EXTRA") { for ip in extra.split(',') { let ip = ip.trim().to_string(); if !targets.contains(&ip) { targets.push(ip); } } }   // tests only
    let own: Vec<Ipv4Addr> = crate::phone::lan_ips().into_iter().filter(|ip| { let o = ip.octets(); !(o[0] == 100 && (64..128).contains(&o[1])) }).collect();
    for ip in &own {
        let o = ip.octets();
        for last in 1..=254u8 { let t = format!("{}.{}.{}.{last}", o[0], o[1], o[2]); if t != ip.to_string() && !targets.contains(&t) { targets.push(t); } }
    }
    let limit = Arc::new(tokio::sync::Semaphore::new(96));
    let mut set = tokio::task::JoinSet::new();
    for ip in targets.into_iter().take(1100) {
        let (limit, info) = (limit.clone(), info.clone());
        set.spawn(async move { let _p = limit.acquire().await; probe(ip, info).await });
    }
    let mut found = vec![];
    while let Some(r) = set.join_next().await { if let Ok(Some(d)) = r { found.push(d); } }
    let mut known = DEVICES.lock();
    known.retain(|_, d| now() - d["seen"].as_f64().unwrap_or(0.0) < 600.0);
    for d in &found { known.insert(d["fingerprint"].as_str().unwrap_or("").to_string(), d.clone()); }
    let mut list: Vec<Value> = vec![];
    for d in found { if !list.iter().any(|x: &Value| x["fingerprint"] == d["fingerprint"]) { list.push(d); } }   // one entry per device
    list.sort_by(|a, b| a["alias"].as_str().unwrap_or("").cmp(b["alias"].as_str().unwrap_or("")));
    list
}

async fn devices(State(e): State<Shared>) -> Res {
    let list = discover(&e).await;
    ok(json!({"devices": list.iter().map(|d| json!({"id": d["fingerprint"], "alias": d["alias"], "model": d["deviceModel"], "type": d["deviceType"], "ip": d["ip"]})).collect::<Vec<_>>()}))
}

fn mime(path: &std::path::Path) -> &'static str {
    match path.extension().map(|x| x.to_string_lossy().to_lowercase()).as_deref() {
        Some("mp4") | Some("m4v") => "video/mp4", Some("webm") => "video/webm", Some("mkv") => "video/x-matroska", Some("mov") => "video/quicktime",
        Some("mp3") => "audio/mpeg", Some("m4a") => "audio/mp4", Some("opus") => "audio/opus", Some("flac") => "audio/flac", Some("wav") => "audio/wav",
        Some("gif") => "image/gif", Some("jpg") | Some("jpeg") => "image/jpeg", Some("png") => "image/png", _ => "application/octet-stream",
    }
}

async fn send(State(e): State<Shared>, Json(b): Json<Value>) -> Res {
    let device = DEVICES.lock().get(b["device"].as_str().unwrap_or("")).cloned().ok_or_else(|| err(404, "That phone is no longer visible. Open LocalSend on the phone and search again."))?;
    let path: PathBuf = if let Some(id) = b["job_id"].as_str().filter(|s| !s.is_empty()) {
        let j = e.jobs.get(id).filter(|j| j.status == "completed").and_then(|j| j.filename).ok_or_else(|| err(409, "Only finished downloads can be sent."))?;
        PathBuf::from(j)
    } else if let Some(id) = b["media_id"].as_str().filter(|s| !s.is_empty()) {
        let r = e.library.get(id).filter(|r| r["exists"] == json!(true)).ok_or_else(|| err(404, "That file is no longer in the library."))?;
        PathBuf::from(r["path"].as_str().unwrap_or(""))
    } else { return Err(err(400, "Choose a file to send.")) };
    let size = std::fs::metadata(&path).map(|m| m.len()).map_err(|_| err(410, "The file was moved or deleted."))?;
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "video".into());
    let id = new_id();
    let t = Arc::new(Transfer { info: Mutex::new(json!({"id": id, "device": device["alias"], "name": name, "size": size, "status": "waiting", "error": null, "started": now()})), sent: AtomicU64::new(0), cancel: AtomicBool::new(false) });
    { let mut all = TRANSFERS.lock(); all.retain(|x| now() - x.info.lock()["started"].as_f64().unwrap_or(0.0) < 3600.0); all.push(t.clone()); }
    let info = me(&e);
    tokio::spawn(async move {
        let result = deliver(t.clone(), &device, &info, &path, &name, size).await;
        let mut i = t.info.lock();
        match result {
            Ok(()) => { i["status"] = json!("done"); }
            Err(m) if t.cancel.load(Ordering::SeqCst) => { i["status"] = json!("cancelled"); let _ = m; }
            Err(m) => { i["status"] = json!(if m.starts_with("declined") { "declined" } else { "failed" }); i["error"] = json!(m.trim_start_matches("declined:").trim()); }
        }
    });
    ok(json!({"transfer": id}))
}

async fn deliver(t: Arc<Transfer>, device: &Value, me: &Value, path: &PathBuf, name: &str, size: u64) -> Result<(), String> {
    let base = format!("{}://{}:{}/api/localsend/v2", device["protocol"].as_str().unwrap_or("https"), device["ip"].as_str().unwrap_or(""), device["port"].as_u64().unwrap_or(PORT as u64));
    let file_id = "dropdl-file";
    let body = json!({"info": me, "files": {file_id: {"id": file_id, "fileName": name, "size": size, "fileType": mime(path)}}});
    // The phone shows an accept dialog; give the person up to three minutes to answer.
    let r = CLIENT.post(format!("{base}/prepare-upload")).json(&body).timeout(Duration::from_secs(180)).send().await
        .map_err(|x| if x.is_timeout() { "declined: Nobody accepted on the phone in time.".to_string() } else { "The phone could not be reached. Keep LocalSend open on it.".to_string() })?;
    match r.status().as_u16() {
        200 => {}
        204 => return Ok(()),
        401 => return Err("declined: The phone asks for a PIN. Turn off \"Require PIN\" in LocalSend settings, then try again.".into()),
        403 => return Err("declined: The transfer was declined on the phone.".into()),
        409 => return Err("declined: The phone is busy with another transfer.".into()),
        429 => return Err("declined: Too many requests. Wait a moment and try again.".into()),
        code => return Err(format!("The phone refused the transfer ({code}).")),
    }
    let v: Value = r.json().await.map_err(|_| "The phone sent an unexpected reply.".to_string())?;
    let session = v["sessionId"].as_str().ok_or("The phone sent an unexpected reply.")?.to_string();
    let token = v["files"][file_id].as_str().ok_or("The phone did not accept this file.")?.to_string();
    if t.cancel.load(Ordering::SeqCst) { let _ = CLIENT.post(format!("{base}/cancel?sessionId={session}")).send().await; return Err("cancelled".into()); }
    t.info.lock()["status"] = json!("sending");
    let file = tokio::fs::File::open(path).await.map_err(|x| x.to_string())?;
    let counter = t.clone();
    let stream = tokio_util::io::ReaderStream::with_capacity(file, 256 * 1024).map(move |chunk| {
        if counter.cancel.load(Ordering::SeqCst) { return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled")); }
        if let Ok(c) = &chunk { counter.sent.fetch_add(c.len() as u64, Ordering::Relaxed); }
        chunk
    });
    let url = format!("{base}/upload?sessionId={session}&fileId={file_id}&token={token}");
    let r = CLIENT.post(&url).header("content-type", mime(path)).header("content-length", size).body(reqwest::Body::wrap_stream(stream)).send().await;
    match r {
        Ok(r) if r.status().is_success() => Ok(()),
        Ok(r) => Err(format!("The phone stopped the transfer ({}).", r.status().as_u16())),
        Err(_) => { let _ = CLIENT.post(format!("{base}/cancel?sessionId={session}")).send().await; Err(if t.cancel.load(Ordering::SeqCst) { "cancelled".into() } else { "The connection to the phone was lost.".into() }) }
    }
}

async fn transfers() -> Res {
    let list: Vec<Value> = TRANSFERS.lock().iter().rev().map(|t| { let mut v = t.info.lock().clone(); v["sent"] = json!(t.sent.load(Ordering::Relaxed)); v }).collect();
    ok(json!({"transfers": list}))
}

#[derive(serde::Deserialize)]
struct Empty {}
async fn cancel(UrlPath(id): UrlPath<String>, _q: Query<Empty>) -> Res {
    let t = TRANSFERS.lock().iter().find(|t| t.info.lock()["id"] == json!(id)).cloned().ok_or_else(|| err(404, "Transfer not found."))?;
    t.cancel.store(true, Ordering::SeqCst);
    ok(json!({"ok": true}))
}
