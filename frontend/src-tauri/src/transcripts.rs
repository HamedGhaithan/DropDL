//! Transcripts: subtitles (saved next to a download, fetched from the site, or imported) as timed, searchable
//! text, stored as JSON under <data>/transcripts in the same format as DropDL 3.0.
use crate::core::now;
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

static TIME: Lazy<Regex> = Lazy::new(|| Regex::new(r"^(?:(\d+):)?(\d{1,2}):(\d{2})[.,](\d{1,3})$").unwrap());
static ARROW: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\s*(\S+)\s*-->\s*(\S+)").unwrap());
static TAG: Lazy<Regex> = Lazy::new(|| Regex::new(r"<[^>]+>").unwrap());
static STAMP: Lazy<Regex> = Lazy::new(|| Regex::new(r"<((?:\d+:)?\d{1,2}:\d{2}[.,]\d{1,3})>").unwrap());
static KEY: Lazy<Regex> = Lazy::new(|| Regex::new(r"^[A-Za-z0-9_-]{1,64}$").unwrap());

fn round3(v: f64) -> f64 { (v * 1000.0).round() / 1000.0 }

fn seconds(stamp: &str) -> Option<f64> {
    let m = TIME.captures(stamp.trim())?;
    let h: f64 = m.get(1).map(|v| v.as_str().parse().unwrap_or(0.0)).unwrap_or(0.0);
    let frac = format!("{:0<3}", &m[4]);
    Some(h * 3600.0 + m[2].parse::<f64>().ok()? * 60.0 + m[3].parse::<f64>().ok()? + frac[..3].parse::<f64>().ok()? / 1000.0)
}

fn unescape(text: &str) -> String {
    let mut t = text.replace("&nbsp;", " ").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'").replace("&apos;", "'");
    t = t.replace("&amp;", "&");
    t
}

fn clean(text: &str) -> String {
    let t = unescape(&TAG.replace_all(text, "")).replace('\u{200b}', "");
    t.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn timed_words(line: &str, start: f64) -> Option<Vec<(f64, String)>> {
    if !STAMP.is_match(line) { return None; }
    let (mut words, mut moment, mut last) = (vec![], start, 0);
    for m in STAMP.captures_iter(line) {
        let whole = m.get(0).unwrap();
        for w in clean(&line[last..whole.start()]).split_whitespace() { words.push((round3(moment), w.to_string())); }
        moment = seconds(&m[1])?;
        last = whole.end();
    }
    for w in clean(&line[last..]).split_whitespace() { words.push((round3(moment), w.to_string())); }
    Some(words)
}

/// Parse SRT or WebVTT into [{start, end, text, words?}], merging YouTube's rolling auto-captions.
pub fn parse(text: &str) -> Vec<Value> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let text = text.trim_start_matches('\u{feff}');
    struct Cue { start: f64, end: f64, raw: Vec<String> }
    let mut cues: Vec<Cue> = vec![];
    let mut open = false;
    for line in text.split('\n') {
        if let Some(m) = ARROW.captures(line) {
            if open { if let Some(c) = cues.last_mut() { if c.raw.last().map(|l| !l.trim().is_empty() && l.trim().chars().all(|ch| ch.is_ascii_digit())).unwrap_or(false) { c.raw.pop(); } } }
            match (seconds(&m[1]), seconds(&m[2])) {
                (Some(a), Some(b)) => { cues.push(Cue { start: round3(a), end: round3(b), raw: vec![] }); open = true; }
                _ => { open = false; }
            }
        } else if open {
            let c = cues.last_mut().unwrap();
            if line.is_empty() && !c.raw.is_empty() { open = false; }
            else if !line.is_empty() { c.raw.push(line.to_string()); }
        }
    }
    let mut segments: Vec<Value> = vec![];
    let mut previous: Vec<String> = vec![];
    for cue in cues {
        let cleaned: Vec<(String, String)> = cue.raw.iter().map(|l| (clean(l), l.clone())).filter(|(c, _)| !c.is_empty()).collect();
        if cleaned.is_empty() || cue.end <= cue.start { continue; }
        let lines: Vec<String> = cleaned.iter().map(|(c, _)| c.clone()).collect();
        let fresh: Vec<&(String, String)> = cleaned.iter().filter(|(c, _)| !previous.contains(c)).collect();
        previous = lines;
        if fresh.is_empty() { continue; }
        let sentence = fresh.iter().map(|(c, _)| c.as_str()).collect::<Vec<_>>().join(" ");
        if let Some(last) = segments.last_mut() {
            if last["text"] == json!(sentence) { let e = last["end"].as_f64().unwrap_or(0.0).max(cue.end); last["end"] = json!(e); continue; }
        }
        if !segments.is_empty() && cue.end - cue.start < 0.05 { continue; }
        let mut seg = json!({"start": cue.start, "end": cue.end, "text": sentence});
        let timed: Vec<Option<Vec<(f64, String)>>> = fresh.iter().map(|(_, raw)| timed_words(raw, cue.start)).collect();
        if timed.iter().all(|t| t.is_some()) {
            let words: Vec<f64> = timed.into_iter().flatten().flatten().map(|(t, _)| t.max(cue.start).min(cue.end)).collect();
            if words.len() == sentence.split_whitespace().count() { seg["words"] = json!(words); }
        }
        segments.push(seg);
    }
    for i in 0..segments.len().saturating_sub(1) {
        let next_start = segments[i + 1]["start"].as_f64().unwrap_or(0.0);
        let (start, end) = (segments[i]["start"].as_f64().unwrap_or(0.0), segments[i]["end"].as_f64().unwrap_or(0.0));
        if end > next_start { segments[i]["end"] = json!((start + 0.2).max(next_start)); }
    }
    segments
}

pub fn to_srt(segments: &[Value]) -> String {
    let stamp = |v: f64| { let ms = (v * 1000.0).round() as i64; format!("{:02}:{:02}:{:02},{:03}", ms / 3600000, ms / 60000 % 60, ms / 1000 % 60, ms % 1000) };
    segments.iter().enumerate().map(|(i, s)| format!("{}\n{} --> {}\n{}\n", i + 1, stamp(s["start"].as_f64().unwrap_or(0.0)), stamp(s["end"].as_f64().unwrap_or(0.0)), s["text"].as_str().unwrap_or(""))).collect::<Vec<_>>().join("\n")
}

pub fn to_text(segments: &[Value]) -> String { segments.iter().map(|s| s["text"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>().join("\n") }

// ---------------------------------------------------------------- storage
fn folder(root: &Path) -> PathBuf { let f = root.join("transcripts"); let _ = std::fs::create_dir_all(&f); f }

fn file(root: &Path, kind: &str, id: &str) -> Result<PathBuf, String> {
    if !(kind == "job" || kind == "media") || !KEY.is_match(id) { return Err("Invalid transcript reference.".into()); }
    Ok(folder(root).join(format!("{kind}-{id}.json")))
}

pub fn load(root: &Path, kind: &str, id: &str) -> Option<Value> {
    std::fs::read_to_string(file(root, kind, id).ok()?).ok().and_then(|t| serde_json::from_str(&t).ok())
}

pub fn save(root: &Path, kind: &str, id: &str, segments: Vec<Value>, language: &str, source: &str, title: &str, extra: Map<String, Value>) -> Result<Value, String> {
    let words: usize = segments.iter().map(|s| s["text"].as_str().unwrap_or("").split_whitespace().count()).sum();
    let mut record = extra;
    for (k, v) in [("kind", json!(kind)), ("id", json!(id)), ("language", json!(language)), ("source", json!(source)), ("title", json!(title)),
        ("segments", json!(segments)), ("words", json!(words)), ("created_at", json!(now()))] { record.insert(k.into(), v); }
    let path = file(root, kind, id)?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, Value::Object(record.clone()).to_string()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    Ok(Value::Object(record))
}

pub fn remove(root: &Path, kind: &str, id: &str) { if let Ok(p) = file(root, kind, id) { let _ = std::fs::remove_file(p); } }

/// Subtitle files saved next to a media file (title.en.vtt, title.srt...), English first.
pub fn from_sidecar(media: &Path) -> Option<(Vec<Value>, String)> {
    let (dir, stem) = (media.parent()?, media.file_stem()?.to_string_lossy().to_string());
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).filter(|p| {
        let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        (ext == "vtt" || ext == "srt") && name.starts_with(&stem)
    }).collect();
    found.sort_by_key(|p| { let n = p.file_name().unwrap().to_string_lossy().to_lowercase(); (if n.contains(".en") { 0 } else { 1 }, n.len()) });
    for p in found {
        let Ok(bytes) = std::fs::read(&p) else { continue };
        let segments = parse(&String::from_utf8_lossy(&bytes));
        if !segments.is_empty() {
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            let rest = name[stem.len()..].trim_matches('.').to_string();
            let language = rest.rsplit_once('.').map(|(a, _)| a.to_string()).unwrap_or_default();
            return Some((segments, language));
        }
    }
    None
}

fn pick(table: &Map<String, Value>, language: &str) -> Option<String> {
    if language.is_empty() { return None; }
    if table.contains_key(language) { return Some(language.into()); }
    table.keys().find(|k| k.split('-').next() == Some(language) && !k.ends_with("-orig")).cloned()
}

/// The caption URL to fetch for a video: (url, language, "subtitles" | "auto"). `info` is yt-dlp's -J output.
pub fn choose_track(info: &Value) -> Option<(String, String, String)> {
    let mut manual = info["subtitles"].as_object().cloned().unwrap_or_default();
    manual.remove("live_chat");
    let automatic = info["automatic_captions"].as_object().cloned().unwrap_or_default();
    let spoken = info["language"].as_str().unwrap_or("").split('-').next().unwrap_or("").to_string();
    let mut order: Vec<(&str, Option<String>)> = vec![];
    let mut seen = vec![];
    for language in [spoken.as_str(), "en", "ar"] {
        if language.is_empty() || seen.contains(&language) { continue; }
        seen.push(language);
        order.push(("subtitles", pick(&manual, language)));
        let orig = format!("{language}-orig");
        order.push(("auto", automatic.contains_key(&orig).then_some(orig)));
        order.push(("auto", pick(&automatic, language)));
    }
    order.extend(manual.keys().map(|k| ("subtitles", Some(k.clone()))));
    order.extend(automatic.keys().filter(|k| k.ends_with("-orig")).map(|k| ("auto", Some(k.clone()))));
    for (kind, key) in order {
        let Some(key) = key else { continue };
        let tracks = if kind == "subtitles" { &manual } else { &automatic };
        let list = tracks.get(&key).and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let chosen = list.iter().find(|t| t["ext"] == "vtt").or_else(|| list.iter().find(|t| t["ext"] == "srt"));
        if let Some(url) = chosen.and_then(|t| t["url"].as_str()) {
            return Some((url.to_string(), key.trim_end_matches("-orig").to_string(), kind.to_string()));
        }
    }
    None
}

/// Find `query` (all words, any order within a line) across every saved transcript.
pub fn search(root: &Path, query: &str) -> Vec<Value> {
    let words: Vec<String> = query.to_lowercase().split_whitespace().map(String::from).collect();
    if words.is_empty() { return vec![]; }
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(folder(root)).map(|d| d.flatten()
        .filter(|e| e.path().extension().map(|x| x == "json").unwrap_or(false))
        .map(|e| (e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH), e.path())).collect()).unwrap_or_default();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    let mut results = vec![];
    for (_, path) in files {
        let Some(record) = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { continue };
        for seg in record["segments"].as_array().cloned().unwrap_or_default() {
            let line = seg["text"].as_str().unwrap_or("").to_lowercase();
            if words.iter().all(|w| line.contains(w.as_str())) {
                results.push(json!({"kind": record["kind"], "id": record["id"], "title": record["title"].as_str().unwrap_or(""),
                    "job_id": record["job_id"].as_str().unwrap_or(""), "path": record["path"].as_str().unwrap_or(""),
                    "start": seg["start"], "end": seg["end"], "text": seg["text"]}));
                if results.len() >= 60 { return results; }
            }
        }
    }
    results
}
