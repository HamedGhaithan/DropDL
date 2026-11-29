//! Hardware video encoding: find the GPU encoders that really work on this PC (each is proven with a short
//! test encode, cached per FFmpeg build) and build their FFmpeg flags. The CPU encoder is always the fallback.
use crate::core::now;
use crate::tools::command;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::path::Path;
use std::process::Stdio;

const CANDIDATES: [(&str, [&str; 3]); 3] = [
    ("h264", ["h264_nvenc", "h264_amf", "h264_qsv"]),
    ("hevc", ["hevc_nvenc", "hevc_amf", "hevc_qsv"]),
    ("av1", ["av1_nvenc", "av1_amf", "av1_qsv"]),
];
const PROBE_VERSION: u32 = 2;
static CACHE: Lazy<Mutex<Option<Value>>> = Lazy::new(|| Mutex::new(None));

pub fn software(codec: &str) -> &'static str {
    match codec { "hevc" => "libx265", "av1" => "libsvtav1", _ => "libx264" }
}

pub fn is_hardware(encoder: &str) -> bool {
    encoder.ends_with("_nvenc") || encoder.ends_with("_amf") || encoder.ends_with("_qsv")
}

/// Flags for `encoder` at a quality comparable to x264 CRF `quality`, or at `bitrate` bits per second.
pub fn video_flags(encoder: &str, quality: i64, speed: &str, bitrate: Option<i64>) -> Vec<String> {
    let q = quality.clamp(0, 51);
    let rate: Vec<String> = bitrate.map(|b| vec!["-b:v".into(), b.to_string(), "-maxrate".into(), ((b as f64 * 1.4) as i64).to_string(), "-bufsize".into(), (b * 2).to_string()]).unwrap_or_default();
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
    let mut out: Vec<String>;
    if encoder == "libx264" || encoder == "libx265" {
        let preset = if encoder == "libx265" { match speed { "fast" => "superfast", "best" => "medium", _ => "fast" } } else { match speed { "fast" => "veryfast", "best" => "slow", _ => "medium" } };
        out = s(&["-c:v", encoder, "-preset", preset]);
        if rate.is_empty() { out.extend(["-crf".into(), (q + if encoder == "libx265" { 5 } else { 0 }).min(51).to_string()]); } else { out.extend(rate); }
        out.extend(s(&["-pix_fmt", "yuv420p"]));
    } else if encoder == "libsvtav1" {
        let preset = match speed { "fast" => "10", "best" => "4", _ => "7" };
        out = s(&["-c:v", encoder, "-preset", preset]);
        if rate.is_empty() { out.extend(["-crf".into(), (q + 10).min(63).to_string()]); } else { out.extend(rate); }
        out.extend(s(&["-pix_fmt", "yuv420p"]));
    } else if encoder.ends_with("_nvenc") {
        let preset = match speed { "fast" => "p3", "best" => "p7", _ => "p5" };
        out = s(&["-c:v", encoder, "-preset", preset, "-tune", "hq", "-rc", "vbr"]);
        if rate.is_empty() { out.extend(["-cq".into(), (q + 7).min(51).to_string(), "-b:v".into(), "0".into()]); } else { out.extend(rate); }
        out.extend(s(&["-spatial-aq", "1", "-temporal-aq", "1", "-rc-lookahead", "20", "-bf", "3", "-pix_fmt", "yuv420p"]));
    } else if encoder.ends_with("_amf") {
        let mode = match speed { "fast" => "speed", "best" => "quality", _ => "balanced" };
        out = s(&["-c:v", encoder, "-quality", mode]);
        if rate.is_empty() { out.extend(["-rc".into(), "cqp".into(), "-qp_i".into(), q.to_string(), "-qp_p".into(), (q + 2).to_string(), "-qp_b".into(), (q + 4).to_string()]); }
        else { out.extend(["-rc".into(), "vbr_peak".into()]); out.extend(rate); }
        out.extend(s(&["-pix_fmt", "nv12"]));
    } else if encoder.ends_with("_qsv") {
        let preset = match speed { "fast" => "veryfast", "best" => "slow", _ => "medium" };
        out = s(&["-c:v", encoder, "-preset", preset]);
        if rate.is_empty() { out.extend(["-global_quality".into(), (q + 2).to_string()]); } else { out.extend(rate); }
        out.extend(s(&["-pix_fmt", "nv12"]));
    } else {
        out = s(&["-c:v", encoder]);
    }
    out
}

fn signature(ffmpeg: &Path) -> String {
    match std::fs::metadata(ffmpeg) {
        Ok(m) => format!("{PROBE_VERSION}|rs|{}|{}|{}", ffmpeg.display(), m.len(), m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0)),
        Err(_) => ffmpeg.display().to_string(),
    }
}

fn probe(ffmpeg: &Path, encoder: &str) -> bool {
    command(ffmpeg).args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30", "-t", "1"])
        .args(video_flags(encoder, 20, "balanced", None)).args(["-f", "null", "-"])
        .stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

/// {encoders: {codec: [working GPU encoders]}, gpu: vendor or null, checked_at}. Cached on disk for 30 days.
pub fn detect(ffmpeg: Option<&Path>, root: &Path, force: bool) -> Value {
    let mut cache = CACHE.lock();
    let Some(ffmpeg) = ffmpeg else { return json!({"encoders": {}, "gpu": null, "checked_at": null, "error": "FFmpeg is missing."}) };
    let sig = signature(ffmpeg);
    let file = root.join("hardware.json");
    if !force {
        if let Some(c) = cache.as_ref().filter(|c| c["signature"] == json!(sig)) { return c.clone(); }
        if let Some(saved) = std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
            if saved["signature"] == json!(sig) && now() - saved["checked_at"].as_f64().unwrap_or(0.0) < 30.0 * 86400.0 {
                *cache = Some(saved.clone());
                return saved;
            }
        }
    }
    let listed = command(ffmpeg).args(["-hide_banner", "-encoders"]).stderr(Stdio::null()).output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
    let mut working = serde_json::Map::new();
    let mut first: Option<String> = None;
    for (codec, names) in CANDIDATES {
        let ok: Vec<String> = names.iter().filter(|n| listed.contains(&format!(" {n} ")) && probe(ffmpeg, n)).map(|n| n.to_string()).collect();
        if first.is_none() { first = ok.first().cloned(); }
        working.insert(codec.into(), json!(ok));
    }
    let gpu = first.and_then(|f| match f.rsplit('_').next() { Some("nvenc") => Some("NVIDIA"), Some("amf") => Some("AMD"), Some("qsv") => Some("Intel"), _ => None });
    let result = json!({"signature": sig, "encoders": working, "gpu": gpu, "checked_at": now()});
    let _ = std::fs::create_dir_all(root);
    let _ = std::fs::write(&file, result.to_string());
    *cache = Some(result.clone());
    result
}

pub fn choose(ffmpeg: Option<&Path>, root: &Path, codec: &str) -> String {
    detect(ffmpeg, root, false)["encoders"][codec].as_array().and_then(|a| a.first()).and_then(|v| v.as_str()).map(String::from)
        .unwrap_or_else(|| software(codec).to_string())
}

pub fn summary(ffmpeg: Option<&Path>, root: &Path) -> Value {
    let found = detect(ffmpeg, root, false);
    let first = |c: &str| found["encoders"][c].as_array().and_then(|a| a.first()).cloned().unwrap_or(Value::Null);
    json!({"gpu": found["gpu"], "h264": first("h264"), "hevc": first("hevc"), "av1": first("av1"), "checked_at": found["checked_at"], "error": found.get("error").cloned().unwrap_or(Value::Null)})
}
