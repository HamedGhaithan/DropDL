//! Phone Link: pair a phone on the same network and use it as a remote for DropDL (port of 3.0's phone_link.py).
//!
//! The phone talks to a separate, minimal web server on its own port that runs only while Phone Link is on.
//! Safety rules, all enforced here:
//!   * off until the user switches it on;
//!   * only private networks (home Wi-Fi, Tailscale) are answered, never the internet;
//!   * the Host header must be an address or this PC's name (blocks DNS-rebinding pages);
//!   * a phone pairs with a one-time code shown on the PC (10 minutes, rate limited);
//!   * each request then carries a per-device token (HttpOnly cookie); the PC stores only its SHA-256 hash.
//! State lives in <data>/phone.json in the same format as 3.0, so paired phones stay paired.
use crate::api::{base_job, checked_url, err, ok, ApiError, Res};
use crate::core::*;
use crate::engine::Engine;
use axum::body::Body;
use axum::extract::{ConnectInfo, Path as UrlPath, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

type Shared = Arc<Engine>;
const DEFAULT_PORT: u16 = 17330;
const COOKIE: &str = "dropdl_phone";
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTVWXYZ23456789";
const CODE_TTL: f64 = 600.0;
const MAX_DEVICES: usize = 12;
const MAX_INBOX: usize = 40;
const CSP: &str = "default-src 'self'; img-src 'self' https: data: blob:; media-src 'self' blob:; style-src 'self'; script-src 'self'; font-src 'self'; connect-src 'self'; manifest-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

#[derive(rust_embed::RustEmbed)]
#[folder = "../../backend/app/phone"]
struct PhoneApp;

fn random_bytes(n: usize) -> Vec<u8> {
    let mut out = vec![];
    while out.len() < n { out.extend_from_slice(uuid::Uuid::new_v4().as_bytes()); }
    out.truncate(n);
    out
}
fn hex(bytes: &[u8]) -> String { bytes.iter().map(|b| format!("{b:02x}")).collect() }
fn hash(token: &str) -> String { format!("{:x}", Sha256::digest(token.as_bytes())) }
fn hostname() -> String { std::env::var("COMPUTERNAME").unwrap_or_else(|_| "this PC".into()) }

// ---------------------------------------------------------------- persistent state
struct PhoneState { root: PathBuf, data: Value, last_seen_save: f64 }

static STATE: Lazy<Mutex<Option<PhoneState>>> = Lazy::new(|| Mutex::new(None));

fn with_state<T>(e: &Engine, f: impl FnOnce(&mut PhoneState) -> T) -> T {
    let mut guard = STATE.lock();
    if guard.is_none() {
        let mut data = json!({"enabled": false, "port": DEFAULT_PORT, "devices": [], "inbox": [], "firewall_hint_shown": false});
        if let Some(saved) = std::fs::read_to_string(e.root.join("phone.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
            data["enabled"] = json!(saved["enabled"] == json!(true));
            if let Some(p) = saved["port"].as_u64().filter(|p| (1024..=65535).contains(p)) { data["port"] = json!(p); }
            data["devices"] = json!(saved["devices"].as_array().cloned().unwrap_or_default().into_iter().filter(|d| d["token"].is_string()).take(MAX_DEVICES).collect::<Vec<_>>());
            data["inbox"] = json!(saved["inbox"].as_array().cloned().unwrap_or_default().into_iter().filter(|i| i.is_object()).take(MAX_INBOX).collect::<Vec<_>>());
            data["firewall_hint_shown"] = json!(saved["firewall_hint_shown"] == json!(true));
        }
        *guard = Some(PhoneState { root: e.root.clone(), data, last_seen_save: 0.0 });
    }
    f(guard.as_mut().unwrap())
}

impl PhoneState {
    fn save(&self) {
        let path = self.root.join("phone.json");
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, serde_json::to_string_pretty(&self.data).unwrap_or_default()).is_ok() { let _ = std::fs::rename(&tmp, &path); }
    }
    fn device_index(&self, token: Option<&str>) -> Option<usize> {
        let token = token.filter(|t| !t.is_empty() && t.len() <= 200)?;
        let digest = hash(token);
        self.data["devices"].as_array()?.iter().position(|d| constant_eq(d["token"].as_str().unwrap_or(""), &digest))
    }
}

fn constant_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ---------------------------------------------------------------- pairing codes and rate limits
struct Pairing { code: String, expires: f64, attempts: HashMap<String, VecDeque<f64>>, global: VecDeque<f64> }
static PAIRING: Lazy<Mutex<Pairing>> = Lazy::new(|| Mutex::new(Pairing { code: String::new(), expires: 0.0, attempts: HashMap::new(), global: VecDeque::new() }));

fn current_code(renew: bool) -> (String, f64) {
    let mut p = PAIRING.lock();
    if renew || p.code.is_empty() || now() >= p.expires {
        p.code = random_bytes(8).iter().map(|b| CODE_ALPHABET[*b as usize % CODE_ALPHABET.len()] as char).collect();
        p.expires = now() + CODE_TTL;
    }
    (p.code.clone(), p.expires)
}

fn allow_attempt(ip: &str) -> bool {
    let t = now();
    let mut p = PAIRING.lock();
    while p.global.front().map(|x| t - x > 3600.0).unwrap_or(false) { p.global.pop_front(); }
    let global_count = p.global.len();
    let per = p.attempts.entry(ip.to_string()).or_default();
    while per.front().map(|x| t - x > 3600.0).unwrap_or(false) { per.pop_front(); }
    let recent = per.iter().filter(|x| t - **x < 60.0).count();
    if recent >= 6 || per.len() >= 20 || global_count >= 60 { return false; }
    per.push_back(t);
    p.global.push_back(t);
    true
}

fn check_code(candidate: &str) -> bool {
    let cleaned: String = candidate.to_uppercase().chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    let mut p = PAIRING.lock();
    if p.code.is_empty() || now() >= p.expires || cleaned.len() != p.code.len() { return false; }
    if constant_eq(&cleaned, &p.code) { p.code.clear(); return true; }   // one use only
    false
}

// ---------------------------------------------------------------- network helpers
fn private(ip: IpAddr) -> bool {
    let ip = match ip { IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)), other => other };
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            v.is_loopback() || v.is_link_local() || v.is_private() || (o[0] == 100 && (64..128).contains(&o[1]))
        }
        IpAddr::V6(v) => v.is_loopback() || (v.segments()[0] & 0xffc0) == 0xfe80 || (v.segments()[0] & 0xfe00) == 0xfc00,
    }
}

const VIRTUAL: [&str; 12] = ["vethernet", "wsl", "virtualbox", "vmware", "hyper-v", "docker", "loopback", "bluetooth", "npcap", "isatap", "teredo", "pseudo"];
const VPN: [&str; 12] = ["wt0", "wg", "wireguard", "zerotier", "netbird", "openvpn", "proton", "nordlynx", "tun", "tap", "vpn", "hamachi"];

/// IPv4 addresses a phone can use, most likely first (the Wi-Fi/Ethernet adapter with the default gateway).
fn lan_addresses() -> Vec<Value> {
    let mut rows: Vec<(String, String, bool, bool)> = vec![];   // ip, adapter name, has gateway, wireless
    for i in netdev::get_interfaces() {
        if !i.is_up() { continue; }
        let alias = i.friendly_name.clone().unwrap_or_else(|| i.name.clone());
        let wireless = matches!(i.if_type, netdev::interface::InterfaceType::Wireless80211);
        for net in &i.ipv4 { rows.push((net.addr().to_string(), alias.clone(), i.gateway.is_some(), wireless)); }
    }
    if rows.is_empty() {
        if let Ok(s) = std::net::UdpSocket::bind("0.0.0.0:0") {
            if s.connect("192.0.2.1:9").is_ok() { if let Ok(a) = s.local_addr() { rows.push((a.ip().to_string(), String::new(), true, false)); } }
        }
    }
    let mut out: Vec<(i32, Value)> = vec![];
    let mut seen = vec![];
    for (ip, alias, gw, wifi) in rows {
        let name = alias.to_lowercase();
        let Ok(addr) = ip.parse::<IpAddr>() else { continue };
        if seen.contains(&ip) || ip.starts_with("127.") || ip.starts_with("169.254.") || !private(addr) || VIRTUAL.iter().any(|v| name.contains(v)) { continue; }
        seen.push(ip.clone());
        let o = match addr { IpAddr::V4(v) => v.octets(), _ => [0; 4] };
        let tailscale = name.contains("tailscale") || (o[0] == 100 && (64..128).contains(&o[1]));
        let vpn = !tailscale && VPN.iter().any(|v| name == *v || name.starts_with(v) || name.split_whitespace().any(|w| w == *v));
        let wireless = wifi || ["wi-fi", "wifi", "wlan", "wireless"].iter().any(|w| name.contains(w));
        let kind = if tailscale { "tailscale" } else if vpn { "vpn" } else { "lan" };
        let rank = if tailscale { 4 } else if vpn { 3 } else if gw && wireless { 0 } else if gw { 1 } else { 2 };
        out.push((rank, json!({"ip": ip, "kind": kind, "label": alias})));
    }
    out.sort_by_key(|(r, _)| *r);
    out.into_iter().map(|(_, v)| v).collect()
}

/// This PC's usable IPv4 addresses (for finding phones on the same network).
pub(crate) fn lan_ips() -> Vec<std::net::Ipv4Addr> { lan_addresses().iter().filter_map(|a| a["ip"].as_str()?.parse().ok()).collect() }

/// The last address each paired Phone Link device was seen at.
pub(crate) fn device_ips(e: &Engine) -> Vec<String> {
    with_state(e, |s| s.data["devices"].as_array().cloned().unwrap_or_default().iter().filter_map(|d| d["ip"].as_str().map(String::from)).filter(|ip| ip.parse::<std::net::Ipv4Addr>().is_ok()).collect())
}

fn host_allowed(host: Option<&str>) -> bool {
    let Some(host) = host else { return false };
    let host = host.trim().to_lowercase();
    let name = if host.starts_with('[') { host[1..host.find(']').unwrap_or(host.len())].to_string() }
        else if host.matches(':').count() == 1 { host.rsplit_once(':').unwrap().0.to_string() } else { host.clone() };
    if name.parse::<IpAddr>().is_ok() { return true; }
    let pc = hostname().to_lowercase();
    name == "localhost" || name == pc || name == format!("{pc}.local") || name.ends_with(".ts.net")
}

fn qr_svg(text: &str) -> Option<String> {
    let code = qrcode::QrCode::with_error_correction_level(text.as_bytes(), qrcode::EcLevel::M).ok()?;
    Some(code.render::<qrcode::render::svg::Color>().min_dimensions(220, 220).quiet_zone(true)
        .dark_color(qrcode::render::svg::Color("#000000")).light_color(qrcode::render::svg::Color("#ffffff")).build())
}

// ---------------------------------------------------------------- the phone server
struct Server { stop: Option<tokio::sync::oneshot::Sender<()>>, port: Option<u16>, error: String, running: Arc<std::sync::atomic::AtomicBool> }
static SERVER: Lazy<Mutex<Server>> = Lazy::new(|| Mutex::new(Server { stop: None, port: None, error: String::new(), running: Arc::new(false.into()) }));

fn start_server(e: &Shared, port: u16) -> bool {
    let mut s = SERVER.lock();
    if let Some(stop) = s.stop.take() { let _ = stop.send(()); }
    std::thread::sleep(std::time::Duration::from_millis(150));
    let host = std::env::var("DROPDL_PHONE_HOST").unwrap_or_else(|_| "0.0.0.0".into());
    let listener = match std::net::TcpListener::bind((host.as_str(), port)) {
        Ok(l) => l,
        Err(_) => { s.error = format!("Port {port} is already in use on this PC."); s.port = None; return false; }
    };
    let _ = listener.set_nonblocking(true);
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (flag, engine) = (running.clone(), e.clone());
    std::thread::Builder::new().name("phone-link".into()).spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("phone runtime");
        rt.block_on(async move {
            if let Ok(l) = tokio::net::TcpListener::from_std(listener) {
                let _ = axum::serve(l, phone_router(engine).into_make_service_with_connect_info::<SocketAddr>())
                    .with_graceful_shutdown(async { let _ = rx.await; }).await;
            }
        });
        flag.store(false, std::sync::atomic::Ordering::SeqCst);
    }).ok();
    s.stop = Some(tx); s.port = Some(port); s.error.clear(); s.running = running;
    true
}

fn stop_server() {
    let mut s = SERVER.lock();
    if let Some(stop) = s.stop.take() { let _ = stop.send(()); }
    s.port = None;
}

fn running() -> bool { let s = SERVER.lock(); s.stop.is_some() && s.running.load(std::sync::atomic::Ordering::SeqCst) }

/// Start the phone server at launch when Phone Link was left on.
pub fn start_if_enabled(e: Shared) {
    let (enabled, port) = with_state(&e, |s| (s.data["enabled"] == json!(true), s.data["port"].as_u64().unwrap_or(DEFAULT_PORT as u64) as u16));
    if enabled { start_server(&e, port); }
}

// ---------------------------------------------------------------- shared views
fn job_view(job: &Job, device: Option<&str>) -> Value {
    let p = job.public();
    let mut size = p["total_bytes"].clone();
    if job.status == "completed" { if let Some(f) = &job.filename { size = std::fs::metadata(f).map(|m| json!(m.len())).unwrap_or(Value::Null); } }
    let mut v = serde_json::Map::new();
    for k in ["id", "title", "url", "site", "kind", "container", "quality", "status", "phase", "percent", "downloaded_bytes", "total_bytes", "speed", "eta", "filename", "error", "error_code", "created_at", "updated_at", "thumbnail"] {
        v.insert(k.into(), p.get(k).cloned().unwrap_or(Value::Null));
    }
    v.insert("size".into(), size);
    v.insert("mine".into(), json!(device.map(|d| job.origin == format!("phone:{d}")).unwrap_or(false)));
    v.insert("from_phone".into(), json!(job.origin.starts_with("phone:")));
    Value::Object(v)
}

fn media_view(r: &Value) -> Value {
    json!({"id": r["id"], "title": if r["title"].as_str().map(|t| !t.is_empty()).unwrap_or(false) { r["title"].clone() } else { r["filename"].clone() },
        "kind": r["kind"], "size": r["size"], "filename": r["filename"], "site": r["site"], "added": if r["created_at"].is_null() { r["added_at"].clone() } else { r["created_at"].clone() }})
}

fn status_payload(e: &Engine, address: Option<&str>) -> Value {
    let (port, enabled, hint_shown, devices, inbox) = with_state(e, |s| {
        let devices: Vec<Value> = s.data["devices"].as_array().cloned().unwrap_or_default().iter().map(|d| {
            let seen = d["last_seen"].as_f64();
            json!({"id": d["id"], "name": d["name"].as_str().filter(|n| !n.is_empty()).unwrap_or("Phone"), "created": d["created"], "last_seen": d["last_seen"],
                "online": seen.map(|t| now() - t < 120.0).unwrap_or(false)})
        }).collect();
        (s.data["port"].as_u64().unwrap_or(DEFAULT_PORT as u64), s.data["enabled"] == json!(true), s.data["firewall_hint_shown"] == json!(true), devices, s.data["inbox"].as_array().map(|a| a.len()).unwrap_or(0))
    });
    let addresses = lan_addresses();
    let ips: Vec<String> = addresses.iter().filter_map(|a| a["ip"].as_str().map(String::from)).collect();
    let primary = address.filter(|a| ips.iter().any(|i| i == a)).map(String::from).or_else(|| ips.first().cloned());
    let (code, expires) = current_code(false);
    let pair_url = primary.as_ref().map(|p| format!("http://{p}:{port}/#pair={code}"));
    let error = SERVER.lock().error.clone();
    json!({
        "enabled": enabled, "running": running(), "error": error, "port": port,
        "addresses": addresses.iter().map(|a| json!({"kind": a["kind"], "label": a["label"], "ip": a["ip"], "url": format!("http://{}:{port}", a["ip"].as_str().unwrap_or(""))})).collect::<Vec<_>>(),
        "chosen": primary,
        "pairing": {"code": format!("{}-{}", &code[..4], &code[4..]), "url": pair_url, "qr": pair_url.as_deref().and_then(qr_svg), "expires_in": (expires - now()).max(0.0) as i64},
        "devices": devices, "inbox": inbox,
        "firewall_hint": enabled && !hint_shown,
        "youtube": e.root.join("cookies.txt").is_file(),
    })
}

// ---------------------------------------------------------------- local API (desktop interface only)
pub fn local_routes() -> Router<Shared> {
    Router::new()
        .route("/api/phone/status", get(local_status))
        .route("/api/phone/enable", post(local_enable))
        .route("/api/phone/firewall-hint/dismiss", post(local_dismiss))
        .route("/api/phone/pairing/renew", post(local_renew))
        .route("/api/phone/devices/:id/remove", post(local_remove))
        .route("/api/phone/send", post(local_send))
}

fn local_only(headers: &HeaderMap) -> Result<(), ApiError> {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("").to_lowercase();
    let name = if host.starts_with('[') { host[1..host.find(']').unwrap_or(host.len())].to_string() } else { host.rsplit_once(':').map(|x| x.0.to_string()).unwrap_or(host.clone()) };
    if !["127.0.0.1", "localhost", "::1"].contains(&name.as_str()) { return Err(err(403, "This request must come from DropDL on this PC.")); }
    Ok(())
}

#[derive(serde::Deserialize)]
struct StatusQuery { address: Option<String> }
async fn local_status(State(e): State<Shared>, headers: HeaderMap, Query(q): Query<StatusQuery>) -> Res {
    local_only(&headers)?;
    crate::api::blocking(move || ok(status_payload(&e, q.address.as_deref()))).await
}
async fn local_enable(State(e): State<Shared>, headers: HeaderMap, Json(b): Json<Value>) -> Res {
    local_only(&headers)?;
    let enabled = b["enabled"].as_bool().unwrap_or(false);
    crate::api::blocking(move || {
        let port = with_state(&e, |s| { s.data["enabled"] = json!(enabled); s.save(); s.data["port"].as_u64().unwrap_or(DEFAULT_PORT as u64) as u16 });
        if enabled { start_server(&e, port); } else { stop_server(); SERVER.lock().error.clear(); }
        ok(status_payload(&e, None))
    }).await
}
async fn local_dismiss(State(e): State<Shared>, headers: HeaderMap) -> Res {
    local_only(&headers)?;
    crate::api::blocking(move || { with_state(&e, |s| { s.data["firewall_hint_shown"] = json!(true); s.save(); }); ok(status_payload(&e, None)) }).await
}
async fn local_renew(State(e): State<Shared>, headers: HeaderMap) -> Res {
    local_only(&headers)?;
    current_code(true);
    crate::api::blocking(move || ok(status_payload(&e, None))).await
}
async fn local_remove(State(e): State<Shared>, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Res {
    local_only(&headers)?;
    crate::api::blocking(move || {
        with_state(&e, |s| { let kept: Vec<Value> = s.data["devices"].as_array().cloned().unwrap_or_default().into_iter().filter(|d| d["id"] != json!(id)).collect(); s.data["devices"] = json!(kept); s.save(); });
        ok(status_payload(&e, None))
    }).await
}
async fn local_send(State(e): State<Shared>, headers: HeaderMap, Json(b): Json<Value>) -> Res {
    local_only(&headers)?;
    let (job_id, media_id) = (b["job_id"].as_str().filter(|s| !s.is_empty()), b["media_id"].as_str().filter(|s| !s.is_empty()));
    if job_id.is_some() == media_id.is_some() { return Err(err(400, "Choose one download or one library item.")); }
    let item = if let Some(id) = job_id {
        let job = e.jobs.get(id).filter(|j| j.status == "completed" && j.filename.as_ref().map(|f| std::path::Path::new(f).is_file()).unwrap_or(false))
            .ok_or_else(|| err(409, "Only finished downloads whose file still exists can be sent."))?;
        let f = job.filename.clone().unwrap();
        let title = if job.title.is_empty() { std::path::Path::new(&f).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default() } else { job.title.clone() };
        json!({"kind": "job", "ref": job.id, "title": title, "size": std::fs::metadata(&f).map(|m| m.len()).unwrap_or(0)})
    } else {
        let r = e.library.get(media_id.unwrap()).filter(|r| r["exists"] == json!(true)).ok_or_else(|| err(404, "That file is no longer in the library."))?;
        json!({"kind": "media", "ref": r["id"], "title": if r["title"].as_str().map(|t| !t.is_empty()).unwrap_or(false) { r["title"].clone() } else { r["filename"].clone() }, "size": r["size"]})
    };
    let (inbox, devices) = with_state(&e, |s| {
        let mut inbox: Vec<Value> = s.data["inbox"].as_array().cloned().unwrap_or_default().into_iter().filter(|i| !(i["kind"] == item["kind"] && i["ref"] == item["ref"])).collect();
        let mut entry = item.clone();
        entry["id"] = json!(hex(&random_bytes(8))); entry["added"] = json!(now());
        inbox.insert(0, entry); inbox.truncate(MAX_INBOX);
        s.data["inbox"] = json!(inbox); s.save();
        (s.data["inbox"].as_array().map(|a| a.len()).unwrap_or(0), s.data["devices"].as_array().map(|a| a.len()).unwrap_or(0))
    });
    ok(json!({"sent": true, "inbox": inbox, "devices": devices}))
}

// ---------------------------------------------------------------- the phone web app and its API
fn phone_router(e: Shared) -> Router {
    Router::new()
        .route("/api/pair", post(phone_pair))
        .route("/api/session", get(phone_session))
        .route("/api/unpair", post(phone_unpair))
        .route("/api/info", post(phone_info))
        .route("/api/download", post(phone_download))
        .route("/api/jobs", get(phone_jobs))
        .route("/api/jobs/:id/file", get(phone_job_file))
        .route("/api/jobs/:id/cancel", post(phone_cancel))
        .route("/api/jobs/:id/retry", post(phone_retry))
        .route("/api/library", get(phone_library))
        .route("/api/library/:id/file", get(phone_media_file))
        .route("/api/library/:id/thumbnail", get(phone_media_thumbnail))
        .route("/api/inbox/:id/file", get(phone_inbox_file))
        .route("/api/inbox/:id/done", post(phone_inbox_done))
        .route("/", get(phone_index))
        .route("/share", get(phone_index))
        .route("/:name", get(phone_static))
        .layer(middleware::from_fn(guard))
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024))
        .with_state(e)
}

#[derive(Clone)]
struct ClientIp(String);

fn problem(code: u16, message: &str) -> Response { (StatusCode::from_u16(code).unwrap(), Json(json!({"detail": message}))).into_response() }

async fn guard(ConnectInfo(addr): ConnectInfo<SocketAddr>, mut request: Request, next: Next) -> Response {
    if !private(addr.ip()) { return problem(403, "Phone Link only answers devices on your own network."); }
    let host = request.headers().get(header::HOST).and_then(|h| h.to_str().ok()).map(String::from);
    if !host_allowed(host.as_deref()) { return problem(400, "Open DropDL with the address shown on your PC."); }
    let method = request.method().clone();
    if !matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS") {
        if let Some(origin) = request.headers().get(header::ORIGIN).and_then(|o| o.to_str().ok()) {
            let o = origin.split("://").last().unwrap_or("").trim_end_matches('/').to_lowercase();
            if o != host.clone().unwrap_or_default().to_lowercase() { return problem(403, "Cross-site request refused."); }
        }
        let length = request.headers().get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).map(|v| v.parse::<u64>());
        match length { Some(Ok(n)) if n > 64 * 1024 => return problem(413, "Request too large."), Some(Err(_)) => return problem(400, "Bad request."), _ => {} }
    }
    let path = request.uri().path().to_string();
    request.extensions_mut().insert(ClientIp(addr.ip().to_string()));
    let mut response = next.run(request).await;
    let h = response.headers_mut();
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert("permissions-policy", HeaderValue::from_static("camera=(), microphone=(), geolocation=()"));
    if path.starts_with("/api/") || ["/", "/share", "/index.html", "/sw.js"].contains(&path.as_str()) { h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store")); }
    response
}

fn cookie(headers: &HeaderMap) -> Option<String> {
    headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';'))
        .filter_map(|p| p.trim().split_once('=')).find(|(k, _)| *k == COOKIE).map(|(_, v)| v.to_string())
}

/// The paired device making this request (its id), or 401.
fn device(e: &Engine, headers: &HeaderMap, ip: &str) -> Result<(String, String), ApiError> {
    let token = cookie(headers);
    with_state(e, |s| {
        let i = s.device_index(token.as_deref()).ok_or_else(|| err(401, "This phone is not paired with DropDL. Scan the code on your PC."))?;
        let d = &mut s.data["devices"][i];
        d["last_seen"] = json!(now()); d["ip"] = json!(ip);
        let out = (d["id"].as_str().unwrap_or("").to_string(), d["name"].as_str().unwrap_or("Phone").to_string());
        if now() - s.last_seen_save > 60.0 { s.last_seen_save = now(); s.save(); }
        Ok(out)
    })
}

fn device_name(given: &str, agent: &str) -> String {
    let name: String = given.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(60).collect();
    if !name.is_empty() { return name; }
    for (marker, label) in [("iPhone", "iPhone"), ("iPad", "iPad"), ("Android", "Android phone"), ("Mac OS", "Mac"), ("Windows", "Windows PC")] {
        if agent.contains(marker) { return label.into(); }
    }
    "Phone".into()
}

async fn phone_pair(State(e): State<Shared>, axum::Extension(ip): axum::Extension<ClientIp>, headers: HeaderMap, Json(b): Json<Value>) -> Res {
    let code = b["code"].as_str().unwrap_or("");
    if !(4..=20).contains(&code.len()) { return Err(err(422, "Enter the code shown on your PC.")); }
    if !allow_attempt(&ip.0) { return Err(err(429, "Too many tries. Wait a minute, then use the code shown on your PC.")); }
    if !check_code(code) {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        return Err(err(403, "That code is not right, or it has expired. Check the code on your PC."));
    }
    let token = hex(&random_bytes(32));
    let agent = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("");
    let dev = json!({"id": hex(&random_bytes(8)), "name": device_name(b["name"].as_str().unwrap_or(""), agent), "token": hash(&token), "created": now(), "last_seen": now(), "ip": ip.0});
    with_state(&e, |s| {
        let mut list = vec![dev.clone()];
        list.extend(s.data["devices"].as_array().cloned().unwrap_or_default());
        list.truncate(MAX_DEVICES);
        s.data["devices"] = json!(list); s.save();
    });
    let mut r = Json(json!({"paired": true, "device": {"id": dev["id"], "name": dev["name"]}})).into_response();
    r.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_str(&format!("{COOKIE}={token}; Max-Age={}; Path=/; HttpOnly; SameSite=Strict", 400 * 86400)).unwrap());
    Ok(r)
}

async fn phone_session(State(e): State<Shared>, axum::Extension(ip): axum::Extension<ClientIp>, headers: HeaderMap) -> Res {
    let base = json!({"pc": hostname(), "version": VERSION});
    match device(&e, &headers, &ip.0) {
        Err(_) => { let mut v = base; v["paired"] = json!(false); ok(v) }
        Ok((id, name)) => { let mut v = base; v["paired"] = json!(true); v["device"] = json!({"id": id, "name": name}); v["youtube"] = json!(e.root.join("cookies.txt").is_file()); ok(v) }
    }
}

async fn phone_unpair(State(e): State<Shared>, axum::Extension(ip): axum::Extension<ClientIp>, headers: HeaderMap) -> Res {
    let (id, _) = device(&e, &headers, &ip.0)?;
    with_state(&e, |s| { let kept: Vec<Value> = s.data["devices"].as_array().cloned().unwrap_or_default().into_iter().filter(|d| d["id"] != json!(id)).collect(); s.data["devices"] = json!(kept); s.save(); });
    let mut r = Json(json!({"paired": false})).into_response();
    r.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_str(&format!("{COOKIE}=; Max-Age=0; Path=/")).unwrap());
    Ok(r)
}

async fn phone_info(State(e): State<Shared>, axum::Extension(ip): axum::Extension<ClientIp>, headers: HeaderMap, Json(b): Json<Value>) -> Res {
    device(&e, &headers, &ip.0)?;
    let url = checked_url(b["url"].as_str().unwrap_or(""))?;
    crate::api::blocking(move || e.inspect(&url)).await.map(|v| Json(v).into_response()).map_err(|m| err(422, format!("Could not inspect this URL: {m}")))
}

async fn phone_download(State(e): State<Shared>, axum::Extension(ip): axum::Extension<ClientIp>, headers: HeaderMap, Json(b): Json<Value>) -> Res {
    let (dev, _) = device(&e, &headers, &ip.0)?;
    let url = checked_url(b["url"].as_str().unwrap_or(""))?;
    let kind = b["kind"].as_str().unwrap_or("video");
    let container = b["container"].as_str().unwrap_or("mp4");
    let quality = b["quality"].as_str().unwrap_or("best");
    if kind == "audio" && !["mp3", "m4a", "opus", "flac", "wav"].contains(&container) { return Err(err(400, "Audio can be MP3, M4A, Opus, FLAC or WAV.")); }
    if kind == "video" && !["mp4", "webm", "mkv"].contains(&container) { return Err(err(400, "Video can be MP4, WebM or MKV.")); }
    if kind != "video" && kind != "audio" { return Err(err(422, "Choose video or audio.")); }
    let mut job = base_job(&e, &url, kind, container, quality);
    job.origin = format!("phone:{dev}");
    let title: String = b["title"].as_str().unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect();
    if !title.is_empty() { job.title = title; }
    if let Some(t) = b["thumbnail"].as_str().filter(|t| t.starts_with("https://") && t.len() <= 2000) { job.thumbnail = Some(t.into()); }
    let job = e.jobs.add(vec![job]).remove(0);
    Ok((StatusCode::ACCEPTED, Json(job_view(&job, Some(&dev)))).into_response())
}

async fn phone_jobs(State(e): State<Shared>, axum::Extension(ip): axum::Extension<ClientIp>, headers: HeaderMap) -> Res {
    let (dev, _) = device(&e, &headers, &ip.0)?;
    let rows: Vec<Value> = e.jobs.all().iter().filter(|j| j.purpose == "download").take(40).map(|j| job_view(j, Some(&dev))).collect();
    let inbox = with_state(&e, |s| s.data["inbox"].clone());
    ok(json!({"revision": now(), "jobs": rows, "inbox": inbox}))
}

fn completed_file(e: &Engine, id: &str) -> Result<PathBuf, ApiError> {
    let job = e.jobs.get(id).filter(|j| j.purpose == "download").ok_or_else(|| err(404, "Download not found."))?;
    if job.status != "completed" || job.filename.is_none() { return Err(err(409, "This download has not finished yet.")); }
    let path = PathBuf::from(job.filename.unwrap());
    if !path.is_file() { return Err(err(410, "The file was moved or deleted on the PC.")); }
    Ok(path)
}
fn media_path(e: &Engine, id: &str) -> Result<PathBuf, ApiError> {
    let r = e.library.get(id).filter(|r| r["exists"] == json!(true)).ok_or_else(|| err(404, "That file is no longer on the PC."))?;
    Ok(PathBuf::from(r["path"].as_str().unwrap_or("")))
}

#[derive(serde::Deserialize)]
struct InlineQuery { inline: Option<bool> }

async fn phone_job_file(State(e): State<Shared>, axum::Extension(ip): axum::Extension<ClientIp>, headers: HeaderMap, UrlPath(id): UrlPath<String>, Query(q): Query<InlineQuery>) -> Res {
    device(&e, &headers, &ip.0)?;
    crate::api::send_file(completed_file(&e, &id)?, &headers, q.inline.unwrap_or(false)).await
}
async fn phone_cancel(State(e): State<Shared>, axum::Extension(ip): axum::Extension<ClientIp>, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Res {
    let (dev, _) = device(&e, &headers, &ip.0)?;
    let job = e.stop(&id, false).ok_or_else(|| err(404, "Download not found."))?;
    ok(job_view(&job, Some(&dev)))
}
async fn phone_retry(State(e): State<Shared>, axum::Extension(ip): axum::Extension<ClientIp>, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Res {
    let (dev, _) = device(&e, &headers, &ip.0)?;
    e.jobs.get(&id).filter(|j| matches!(j.status.as_str(), "failed" | "cancelled" | "paused")).ok_or_else(|| err(409, "Only failed, cancelled or paused tasks can be resumed."))?;
    let job = e.jobs.retry(&id).ok_or_else(|| err(409, "The task is already active."))?;
    Ok((StatusCode::ACCEPTED, Json(job_view(&job, Some(&dev)))).into_response())
}

#[derive(serde::Deserialize)]
struct LibraryQuery { q: Option<String>, offset: Option<usize>, limit: Option<usize> }
async fn phone_library(State(e): State<Shared>, axum::Extension(ip): axum::Extension<ClientIp>, headers: HeaderMap, Query(q): Query<LibraryQuery>) -> Res {
    device(&e, &headers, &ip.0)?;
    let words: Vec<String> = q.q.unwrap_or_default().to_lowercase().split_whitespace().map(String::from).collect();
    let rows: Vec<Value> = e.library.list().into_iter().filter(|r| r["exists"] == json!(true)).filter(|r| {
        let hay = format!("{} {} {}", r["title"].as_str().unwrap_or(""), r["filename"].as_str().unwrap_or(""), r["site"].as_str().unwrap_or("")).to_lowercase();
        words.iter().all(|w| hay.contains(w.as_str()))
    }).collect();
    let (offset, limit) = (q.offset.unwrap_or(0), q.limit.unwrap_or(30).clamp(1, 60));
    ok(json!({"total": rows.len(), "items": rows.iter().skip(offset).take(limit).map(media_view).collect::<Vec<_>>()}))
}
async fn phone_media_file(State(e): State<Shared>, axum::Extension(ip): axum::Extension<ClientIp>, headers: HeaderMap, UrlPath(id): UrlPath<String>, Query(q): Query<InlineQuery>) -> Res {
    device(&e, &headers, &ip.0)?;
    crate::api::send_file(media_path(&e, &id)?, &headers, q.inline.unwrap_or(false)).await
}
async fn phone_media_thumbnail(State(e): State<Shared>, axum::Extension(ip): axum::Extension<ClientIp>, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Res {
    device(&e, &headers, &ip.0)?;
    crate::api::library_thumbnail(State(e), UrlPath(id), headers).await
}
async fn phone_inbox_file(State(e): State<Shared>, axum::Extension(ip): axum::Extension<ClientIp>, headers: HeaderMap, UrlPath(id): UrlPath<String>, Query(q): Query<InlineQuery>) -> Res {
    device(&e, &headers, &ip.0)?;
    let item = with_state(&e, |s| s.data["inbox"].as_array().cloned().unwrap_or_default().into_iter().find(|i| i["id"] == json!(id))).ok_or_else(|| err(404, "That item was removed."))?;
    let r = item["ref"].as_str().unwrap_or("");
    let path = if item["kind"] == "job" { completed_file(&e, r)? } else { media_path(&e, r)? };
    crate::api::send_file(path, &headers, q.inline.unwrap_or(false)).await
}
async fn phone_inbox_done(State(e): State<Shared>, axum::Extension(ip): axum::Extension<ClientIp>, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Res {
    device(&e, &headers, &ip.0)?;
    let inbox = with_state(&e, |s| { let kept: Vec<Value> = s.data["inbox"].as_array().cloned().unwrap_or_default().into_iter().filter(|i| i["id"] != json!(id)).collect(); s.data["inbox"] = json!(kept); s.save(); s.data["inbox"].clone() });
    ok(json!({"inbox": inbox}))
}

fn static_file(name: &str) -> Response {
    let Some(file) = PhoneApp::get(name) else { return problem(404, "Not found.") };
    let mime = match name.rsplit('.').next().unwrap_or("") {
        "webmanifest" => "application/manifest+json", "js" => "text/javascript; charset=utf-8", "css" => "text/css; charset=utf-8",
        "woff2" => "font/woff2", "svg" => "image/svg+xml", "png" => "image/png", "html" => "text/html; charset=utf-8", _ => "application/octet-stream",
    };
    let mut r = Response::new(Body::from(file.data.into_owned()));
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    if [".woff2", ".png", ".svg"].iter().any(|x| name.ends_with(x)) { r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=604800")); }
    r
}
async fn phone_index() -> Response { static_file("index.html") }
async fn phone_static(UrlPath(name): UrlPath<String>) -> Response { static_file(&name) }
