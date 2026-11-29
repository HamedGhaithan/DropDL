//! Live clip preview: the engine finds a direct stream with yt-dlp and relays it to the
//! player with seeking (HTTP ranges). Nothing is written to disk.
use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub struct Source {
    pub url: String,
    pub headers: Vec<(String, String)>,
    created: Instant,
}

static SOURCES: Lazy<Mutex<HashMap<String, Source>>> = Lazy::new(|| Mutex::new(HashMap::new()));
static CLIENT: Lazy<reqwest::Client> = Lazy::new(|| {
    reqwest::Client::builder().connect_timeout(Duration::from_secs(20)).build().expect("http client")
});
/// The shared HTTP client (also used to fetch caption files).
pub fn client() -> &'static reqwest::Client { &CLIENT }

const LIFETIME: Duration = Duration::from_secs(4 * 60 * 60);

/// Remember a stream found by yt-dlp and hand back the token the player will use.
pub fn register(info: &Value) -> String {
    let headers = info["http_headers"].as_object().map(|m| {
        m.iter().filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string()))).collect()
    }).unwrap_or_default();
    let token = uuid::Uuid::new_v4().simple().to_string();
    let mut all = SOURCES.lock();
    all.retain(|_, s| s.created.elapsed() < LIFETIME);
    if all.len() >= 24 {
        if let Some(oldest) = all.iter().min_by_key(|(_, s)| s.created).map(|(k, _)| k.clone()) { all.remove(&oldest); }
    }
    all.insert(token.clone(), Source { url: info["url"].as_str().unwrap_or_default().to_string(), headers, created: Instant::now() });
    token
}

fn problem(code: StatusCode, message: &str) -> Response {
    (code, axum::Json(serde_json::json!({"detail": message}))).into_response()
}

/// Relay the stream, passing the player's Range request through so seeking works.
pub async fn relay(token: &str, request: &HeaderMap) -> Response {
    let (url, headers) = match SOURCES.lock().get(token) {
        Some(s) => (s.url.clone(), s.headers.clone()),
        None => return problem(StatusCode::GONE, "This preview has expired. Open the preview again."),
    };
    let mut call = CLIENT.get(&url);
    for (k, v) in &headers { call = call.header(k.as_str(), v.as_str()); }
    if let Some(range) = request.get(header::RANGE) { call = call.header(header::RANGE.as_str(), range.as_bytes()); }
    let upstream = match call.send().await {
        Ok(r) => r,
        Err(_) => return problem(StatusCode::BAD_GATEWAY, "The video site did not answer. Check your connection."),
    };
    let status = StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    if !status.is_success() {
        return problem(StatusCode::BAD_GATEWAY, "The video site refused the live preview. Download a preview instead.");
    }
    let mut response = Response::builder().status(status);
    for name in ["content-type", "content-length", "content-range", "accept-ranges", "last-modified", "etag"] {
        if let Some(value) = upstream.headers().get(name) {
            if let (Ok(n), Ok(v)) = (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_bytes(value.as_bytes())) {
                response = response.header(n, v);
            }
        }
    }
    if upstream.headers().get("accept-ranges").is_none() { response = response.header(header::ACCEPT_RANGES, "bytes"); }
    response = response.header(header::CACHE_CONTROL, "no-store");
    response.body(Body::from_stream(upstream.bytes_stream())).unwrap_or_else(|_| problem(StatusCode::BAD_GATEWAY, "Live preview failed."))
}
