//! Clip Studio smart-edit analysis: silences, scene cuts, loudness and music beats, measured with FFmpeg.
//! Results are cached per file (path, size, modification time) and setting, so asking again is instant.
use crate::tools::command;
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::process::Stdio;

static SILENCE_START: Lazy<Regex> = Lazy::new(|| Regex::new(r"silence_start:\s*(-?[\d.]+)").unwrap());
static SILENCE_END: Lazy<Regex> = Lazy::new(|| Regex::new(r"silence_end:\s*(-?[\d.]+)").unwrap());
static SCENE_TIME: Lazy<Regex> = Lazy::new(|| Regex::new(r"pts_time:\s*([\d.]+)").unwrap());
const RATE: usize = 100; // envelope frames per second

fn round3(v: f64) -> f64 { (v * 1000.0).round() / 1000.0 }

fn cached(root: &Path, path: &Path, kind: &str, settings: &Value, work: impl FnOnce() -> Result<Value, String>) -> Result<Value, String> {
    let meta = std::fs::metadata(path).map_err(|_| "This clip's file is not available.".to_string())?;
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    let key = format!("{}|{}|{}|{}|{}", path.display(), meta.len(), mtime, kind, settings);
    let folder = root.join("analysis");
    let _ = std::fs::create_dir_all(&folder);
    let target = folder.join(format!("{}.json", &format!("{:x}", Sha256::digest(key.as_bytes()))[..32]));
    if let Some(v) = std::fs::read_to_string(&target).ok().and_then(|t| serde_json::from_str(&t).ok()) { return Ok(v); }
    let result = work()?;
    let _ = std::fs::write(&target, result.to_string());
    Ok(result)
}

/// FFmpeg's log (stderr) for an analysis pass.
fn run(ffmpeg: &Path, args: &[String]) -> Result<String, String> {
    let out = command(ffmpeg).args(args).stdout(Stdio::null()).stderr(Stdio::piped()).output().map_err(|e| e.to_string())?;
    let log = String::from_utf8_lossy(&out.stderr).to_string();
    if !out.status.success() { return Err(format!("FFmpeg could not analyse this file: {}", tail(&log, 400))); }
    Ok(log)
}

fn tail(text: &str, n: usize) -> String { let c: Vec<char> = text.chars().collect(); c[c.len().saturating_sub(n)..].iter().collect() }

fn s(v: &[&str]) -> Vec<String> { v.iter().map(|x| x.to_string()).collect() }

/// Quiet stretches as [[start, end]] in source seconds.
pub fn silences(ffmpeg: &Path, root: &Path, path: &Path, threshold: f64, minimum: f64, duration: f64) -> Result<Vec<[f64; 2]>, String> {
    let settings = json!({"threshold": (threshold * 10.0).round() / 10.0, "minimum": (minimum * 100.0).round() / 100.0});
    let found = cached(root, path, "silence", &settings, || {
        let mut a = s(&["-nostdin", "-hide_banner", "-v", "info", "-i"]);
        a.push(path.to_string_lossy().into());
        a.extend(s(&["-map", "0:a:0", "-vn", "-sn", "-dn", "-af"]));
        a.push(format!("silencedetect=noise={}dB:d={}", settings["threshold"], settings["minimum"]));
        a.extend(s(&["-f", "null", "-"]));
        let log = run(ffmpeg, &a)?;
        let (mut found, mut start): (Vec<Value>, Option<f64>) = (vec![], None);
        for line in log.lines() {
            if let Some(m) = SILENCE_START.captures(line) { start = m[1].parse::<f64>().ok().map(|v| v.max(0.0)); }
            else if let (Some(m), Some(a)) = (SILENCE_END.captures(line), start) {
                if let Ok(b) = m[1].parse::<f64>() { found.push(json!([round3(a), round3(b)])); }
                start = None;
            }
        }
        if let Some(a) = start { found.push(json!([round3(a), null])); }
        Ok(json!(found))
    })?;
    Ok(found.as_array().cloned().unwrap_or_default().iter().filter_map(|p| {
        let a = p[0].as_f64()?;
        let b = p[1].as_f64().unwrap_or(duration);
        (b > a).then_some([a, b])
    }).collect())
}

/// Times where the picture cuts to a new shot.
pub fn scenes(ffmpeg: &Path, root: &Path, path: &Path, sensitivity: f64) -> Result<Vec<f64>, String> {
    let sens = (sensitivity.clamp(0.05, 0.9) * 100.0).round() / 100.0;
    let settings = json!({"sensitivity": sens});
    let found = cached(root, path, "scenes", &settings, || {
        let mut a = s(&["-nostdin", "-hide_banner", "-v", "info", "-i"]);
        a.push(path.to_string_lossy().into());
        a.extend(s(&["-map", "0:v:0", "-an", "-sn", "-dn", "-vf"]));
        a.push(format!("scale=320:-2,select='gt(scene,{sens})',showinfo"));
        a.extend(s(&["-f", "null", "-"]));
        let log = run(ffmpeg, &a)?;
        Ok(json!(log.lines().filter(|l| l.contains("showinfo")).filter_map(|l| SCENE_TIME.captures(l).and_then(|m| m[1].parse::<f64>().ok())).map(round3).collect::<Vec<_>>()))
    })?;
    let mut cuts = vec![];
    let mut last = -1e9;
    for m in found.as_array().cloned().unwrap_or_default().iter().filter_map(|v| v.as_f64()) {
        if m - last >= 0.8 { cuts.push(m); last = m; }
    }
    Ok(cuts)
}

/// Integrated loudness (LUFS), true peak (dBTP) and loudness range (LU).
pub fn loudness(ffmpeg: &Path, root: &Path, path: &Path, start: f64, end: Option<f64>) -> Result<Value, String> {
    let settings = json!({"start": (start * 100.0).round() / 100.0, "end": end.map(|e| (e * 100.0).round() / 100.0)});
    cached(root, path, "loudness", &settings, || {
        let mut a = s(&["-nostdin", "-hide_banner", "-v", "info"]);
        if start > 0.0 { a.extend(["-ss".into(), start.to_string()]); }
        a.extend(["-i".into(), path.to_string_lossy().into()]);
        if let Some(e) = end { a.extend(["-t".into(), (e - start).max(0.1).to_string()]); }
        a.extend(s(&["-map", "0:a:0", "-vn", "-af", "loudnorm=print_format=json", "-f", "null", "-"]));
        let log = run(ffmpeg, &a)?;
        let (from, to) = (log.rfind('{').ok_or("no loudness")?, log.rfind('}').ok_or("no loudness")?);
        let data: Value = serde_json::from_str(&log[from..=to]).map_err(|e| e.to_string())?;
        let f = |k: &str| data[k].as_str().and_then(|v| v.parse::<f64>().ok()).ok_or_else(|| "Loudness could not be measured for this clip.".to_string());
        Ok(json!({"integrated": f("input_i")?, "true_peak": f("input_tp")?, "range": f("input_lra")?}))
    })
}

/// The parts of [start, end] that are not silent, each widened by `padding` so words are not clipped.
pub fn keep_ranges(quiet: &[[f64; 2]], start: f64, end: f64, padding: f64) -> Vec<[f64; 2]> {
    let mut sorted = quiet.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let (mut keep, mut cursor) = (vec![], start);
    for [a, b] in sorted {
        let (a, b) = (start.max(a + padding), end.min(b - padding));
        if b <= a { continue; }
        if a > cursor { keep.push([cursor, a]); }
        cursor = cursor.max(b);
    }
    if end > cursor { keep.push([cursor, end]); }
    keep.into_iter().filter(|[a, b]| b - a >= 0.2).map(|[a, b]| [round3(a), round3(b)]).collect()
}

// ---------------------------------------------------------------- music beats
fn envelopes(ffmpeg: &Path, path: &Path, start: f64, end: Option<f64>) -> Result<(Vec<f64>, Vec<f64>), String> {
    let mut a = s(&["-nostdin", "-hide_banner", "-v", "error"]);
    if start > 0.0 { a.extend(["-ss".into(), start.to_string()]); }
    a.extend(["-i".into(), path.to_string_lossy().into()]);
    if let Some(e) = end { a.extend(["-t".into(), (e - start).max(0.5).to_string()]); }
    a.extend(["-filter_complex".into(), format!("[0:a:0]aformat=channel_layouts=mono,aresample=22050,asplit[a][b];[a]lowpass=f=150,aeval=val(0)*val(0)[l];[b]highpass=f=2500,aeval=val(0)*val(0)[h];[l][h]amerge=inputs=2,aresample={RATE}:filter_size=64[out]"),
        "-map".into(), "[out]".into(), "-f".into(), "f32le".into(), "-".into()]);
    let out = command(ffmpeg).args(&a).stdout(Stdio::piped()).stderr(Stdio::piped()).output().map_err(|e| e.to_string())?;
    if !out.status.success() { return Err(format!("FFmpeg could not read the music: {}", tail(&String::from_utf8_lossy(&out.stderr), 300))); }
    let values: Vec<f64> = out.stdout.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64).collect();
    let low = values.iter().step_by(2).map(|v| v.max(0.0)).collect();
    let high = values.iter().skip(1).step_by(2).map(|v| v.max(0.0)).collect();
    Ok((low, high))
}

fn onset_strength(low: &[f64], high: &[f64]) -> Vec<f64> {
    let mut result = vec![0.0; low.len()];
    for band in [low, high] {
        let peak = band.iter().cloned().fold(0.0, f64::max);
        let peak = if peak > 0.0 { peak } else { 1.0 };
        let logs: Vec<f64> = band.iter().map(|v| (1000.0 * v / peak).ln_1p()).collect();
        let mut flux = vec![0.0; logs.len()];
        for i in 1..logs.len() { flux[i] = (logs[i] - logs[i - 1]).max(0.0); }
        let n = flux.len().max(1) as f64;
        let mean = flux.iter().sum::<f64>() / n;
        let spread = (flux.iter().map(|f| (f - mean).powi(2)).sum::<f64>() / n).sqrt();
        let spread = if spread > 0.0 { spread } else { 1.0 };
        for (i, f) in flux.iter().enumerate() { if i < result.len() { result[i] += f / spread; } }
    }
    result
}

fn tempo_and_beats(onset: &[f64]) -> (f64, Vec<f64>) {
    let n = onset.len();
    if n < RATE * 3 { return (0.0, vec![]); }
    let mean = onset.iter().sum::<f64>() / n as f64;
    let centred: Vec<f64> = onset.iter().map(|v| v - mean).collect();
    let (mut best, mut best_lag) = (-1e18, 0usize);
    let mut scores = std::collections::HashMap::new();
    for lag in (RATE * 60 / 200)..=(RATE * 60 / 60) {
        if lag >= n { break; }
        let mut score = (0..n - lag).map(|i| centred[i] * centred[i + lag]).sum::<f64>() / (n - lag) as f64;
        let bpm = 60.0 * RATE as f64 / lag as f64;
        score *= (-0.5 * ((bpm / 120.0).log2() / 0.9).powi(2)).exp();
        scores.insert(lag, score);
        if score > best { best = score; best_lag = lag; }
    }
    if best <= 0.0 { return (0.0, vec![]); }
    let (a, b, c) = (*scores.get(&(best_lag - 1)).unwrap_or(&best), best, *scores.get(&(best_lag + 1)).unwrap_or(&best));
    let denom = a - 2.0 * b + c;
    let shift = if denom != 0.0 { 0.5 * (a - c) / denom } else { 0.0 };
    track_beats(onset, best_lag as f64 + shift.clamp(-0.5, 0.5))
}

/// Dynamic-programming beat tracking (Ellis 2007), as in DropDL 3.0.
fn track_beats(onset: &[f64], period: f64) -> (f64, Vec<f64>) {
    let n = onset.len();
    let mean = onset.iter().sum::<f64>() / n.max(1) as f64;
    let spread = (onset.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n.max(1) as f64).sqrt();
    let spread = if spread > 0.0 { spread } else { 1.0 };
    let strength: Vec<f64> = onset.iter().map(|v| v / spread).collect();
    let (low, high) = (((period / 2.0).round() as usize).max(1), ((period * 2.0).round() as usize).max(2));
    let gaps: Vec<(usize, f64)> = (low..=high).map(|g| (g, -120.0 * (g as f64 / period).ln().powi(2))).collect();
    let (mut score, mut back) = (vec![0.0; n], vec![-1i64; n]);
    for t in 0..n {
        let (mut best, mut arg) = (0.0, -1i64);
        for &(gap, cost) in &gaps {
            if gap > t { break; }
            let value = score[t - gap] + cost;
            if value > best { best = value; arg = (t - gap) as i64; }
        }
        score[t] = strength[t] + best;
        back[t] = arg;
    }
    let from = n.saturating_sub((period * 1.5) as usize);
    let mut t = (from..n).max_by(|a, b| score[*a].partial_cmp(&score[*b]).unwrap_or(std::cmp::Ordering::Equal)).map(|v| v as i64).unwrap_or(-1);
    let mut found: Vec<i64> = vec![];
    while t >= 0 { found.push(t); t = back[t as usize]; }
    found.reverse();
    while !found.is_empty() && found[0] as f64 - period >= -period * 0.25 {
        found.insert(0, ((found[0] as f64 - period).round() as i64).max(0));
        if found.len() > 1 && found[0] == found[1] { found.remove(0); break; }
    }
    if found.len() < 2 { return (0.0, vec![]); }
    let mut intervals: Vec<i64> = found.windows(2).map(|w| w[1] - w[0]).collect();
    intervals.sort();
    let median = intervals[intervals.len() / 2] as f64;
    let steady: Vec<f64> = intervals.iter().map(|&i| i as f64).filter(|i| (i - median).abs() <= median * 0.25).collect();
    let beat = if steady.is_empty() { median } else { steady.iter().sum::<f64>() / steady.len() as f64 };
    if found.len() >= 3 {
        let expected = found[1] as f64 - beat;
        if expected >= -beat * 0.1 && (found[0] as f64 - expected).abs() <= beat * 0.2 { found[0] = (expected.round() as i64).max(0); }
    }
    ((600.0 * RATE as f64 / beat).round() / 10.0, found.iter().map(|&i| round3(i as f64 / RATE as f64)).collect())
}

/// {bpm, beats: [seconds from `start`]} for the music in a file.
pub fn beats(ffmpeg: &Path, root: &Path, path: &Path, start: f64, end: Option<f64>) -> Result<Value, String> {
    let settings = json!({"start": (start * 100.0).round() / 100.0, "end": end.map(|e| (e * 100.0).round() / 100.0), "version": 4});
    cached(root, path, "beats", &settings, || {
        let stop = end.map(|e| e.min(start + 1200.0)).unwrap_or(start + 1200.0);
        let (low, high) = envelopes(ffmpeg, path, start, Some(stop))?;
        let (bpm, found) = tempo_and_beats(&onset_strength(&low, &high));
        Ok(json!({"bpm": bpm, "beats": found}))
    })
}
