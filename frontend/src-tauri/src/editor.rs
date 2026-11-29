//! Clip Studio export: multi-track timeline -> one FFmpeg filter graph (a port of DropDL 3.0's editor.py).
//! Per clip: trims, speed, looks, fades, opacity, picture-in-picture, Ken Burns motion, voice cleanup.
//! Per sequence: frame shape (crop / blurred fill / fit), captions and titles (libass), soundtrack with
//! ducking, loudness normalization, chapters, GPU encoding with CPU fallback, H.265, target size and GIFs.
use crate::hardware;
use crate::tools::command;
use once_cell::sync::OnceCell;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;

pub type Meta = Map<String, Value>;

fn f(v: &Value, k: &str, d: f64) -> f64 { v.get(k).and_then(|x| x.as_f64()).unwrap_or(d) }
fn st<'a>(v: &'a Value, k: &str, d: &'a str) -> &'a str { v.get(k).and_then(|x| x.as_str()).unwrap_or(d) }
fn b(v: &Value, k: &str) -> bool { v.get(k).and_then(|x| x.as_bool()).unwrap_or(false) }
fn has_video(m: &Meta) -> bool { m.get("video_codec").map(|v| !v.is_null()).unwrap_or(false) }
fn has_audio(m: &Meta) -> bool { m.get("audio_codec").map(|v| !v.is_null()).unwrap_or(false) }
fn num(v: f64) -> String { let s = format!("{v}"); s }

pub fn timeline_duration(segments: &[Value]) -> f64 {
    let (mut cursor, mut total) = (0.0f64, 0.0f64);
    for p in segments {
        cursor = p.get("offset").and_then(|x| x.as_f64()).unwrap_or(cursor) + (f(p, "end", 0.0) - f(p, "start", 0.0)) / f(p, "speed", 1.0);
        total = total.max(cursor);
    }
    total
}

const LUMA: [f64; 3] = [0.2126, 0.7152, 0.0722];
const SEPIA: [[f64; 3]; 3] = [[0.393, 0.769, 0.189], [0.349, 0.686, 0.168], [0.272, 0.534, 0.131]];

/// (gains, sat, sepia, contrast, brightness, vignette) — keep in step with frontend/src/looks.ts.
fn look(name: &str) -> Option<([f64; 3], f64, f64, f64, f64, bool)> {
    Some(match name {
        "vivid" => ([1.0, 1.0, 1.0], 1.35, 0.0, 1.06, 0.0, false),
        "warm" => ([1.08, 1.0, 0.86], 1.06, 0.0, 1.0, 0.015, false),
        "cool" => ([0.9, 0.99, 1.1], 0.96, 0.0, 1.0, 0.0, false),
        "cinematic" => ([1.04, 1.0, 0.95], 0.86, 0.0, 1.14, -0.02, true),
        "punch" => ([1.0, 1.0, 1.0], 1.2, 0.0, 1.2, -0.01, false),
        "mono" => ([1.0, 1.0, 1.0], 0.0, 0.0, 1.05, 0.0, false),
        "noir" => ([1.0, 1.0, 1.0], 0.0, 0.0, 1.38, -0.04, true),
        "vintage" => ([1.0, 1.0, 1.0], 0.92, 0.6, 0.9, 0.03, true),
        "fade" => ([1.0, 1.0, 1.0], 0.82, 0.0, 0.8, 0.05, false),
        "dream" => ([1.04, 0.98, 1.06], 1.1, 0.0, 0.9, 0.04, false),
        _ => return None,
    })
}

fn look_filters(name: Option<&str>) -> Vec<String> {
    let Some((gains, s, k, contrast, brightness, vignette)) = name.and_then(look) else { return vec![] };
    let mut sat = [[0.0; 3]; 3];
    let mut sep = [[0.0; 3]; 3];
    for r in 0..3 { for c in 0..3 {
        sat[r][c] = LUMA[c] * (1.0 - s) + if r == c { s } else { 0.0 };
        sep[r][c] = (1.0 - k) * if r == c { 1.0 } else { 0.0 } + k * SEPIA[r][c];
    } }
    let names = ['r', 'g', 'b'];
    let mut parts = vec![];
    for r in 0..3 { for c in 0..3 {
        let mixed: f64 = (0..3).map(|m| sep[r][m] * sat[m][c]).sum();
        parts.push(format!("{}{}={:.4}", names[r], names[c], gains[r] * mixed));
    } }
    let mut out = vec![format!("colorchannelmixer={}", parts.join(":"))];
    if contrast != 1.0 || brightness != 0.0 { out.push(format!("eq=contrast={}:brightness={}", num(contrast), num(brightness))); }
    if vignette { out.push("vignette=angle=PI/4.5".into()); }
    out
}

fn tempo(mut speed: f64) -> Vec<String> {
    let mut out = vec![];
    while speed > 2.0 { out.push("atempo=2".to_string()); speed /= 2.0; }
    while speed < 0.5 { out.push("atempo=0.5".to_string()); speed /= 0.5; }
    out.push(format!("atempo={}", num(speed)));
    out
}

fn clip_audio_filters(p: &Value, length: f64) -> Vec<String> {
    let mut out = vec![];
    if b(p, "denoise") { out.push("afftdn=nf=-25:tn=1".into()); }
    if b(p, "voice") { out.extend(["highpass=f=85", "equalizer=f=250:t=q:w=1:g=-2", "equalizer=f=3200:t=q:w=1.2:g=3", "acompressor=threshold=0.1:ratio=3:attack=15:release=250:makeup=2"].map(String::from)); }
    let (fi, fo) = (f(p, "fade_in", 0.0).min(length / 2.0), f(p, "fade_out", 0.0).min(length / 2.0));
    if fi > 0.0 { out.push(format!("afade=t=in:st=0:d={fi:.3}")); }
    if fo > 0.0 { out.push(format!("afade=t=out:st={:.3}:d={fo:.3}", length - fo)); }
    out
}

fn motion_filters(p: &Value, length: f64, w: i64, h: i64) -> Vec<String> {
    let Some(kind) = p.get("motion").and_then(|v| v.as_str()) else { return vec![] };
    if length <= 0.0 || w < 2 || h < 2 { return vec![]; }
    let (amount, span) = (f(p, "motion_amount", 0.12), format!("{length:.3}"));
    if kind == "zoom-in" || kind == "zoom-out" {
        let progress = if kind == "zoom-in" { format!("t/{span}") } else { format!("(1-t/{span})") };
        return vec![format!("scale=w='trunc(iw*(1+{}*min(1,{progress}))/2)*2':h=-2:eval=frame", num(amount)), format!("crop={w}:{h}")];
    }
    let travel = if kind == "pan-right" { format!("min(1,t/{span})") } else { format!("(1-min(1,t/{span}))") };
    vec![format!("scale=w='trunc(iw*{}/2)*2':h=-2", num(1.0 + amount)), format!("crop={w}:{h}:x='(iw-ow)*{travel}':y='(ih-oh)/2'")]
}

fn chapters_file(path: &Path, markers: &[Value], duration: f64) -> bool {
    let mut points: Vec<(f64, String)> = markers.iter().map(|m| (f(m, "t", 0.0).clamp(0.0, duration), st(m, "label", "").to_string())).map(|(t, l)| (t, if l.is_empty() { "Chapter".into() } else { l })).collect();
    points.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    if points.is_empty() { return false; }
    if points[0].0 > 0.5 { points.insert(0, (0.0, "Start".into())); }
    let clean = |t: &str| t.replace('\n', " ").chars().map(|c| if "=;#\\\n".contains(c) { format!("\\{c}") } else { c.to_string() }).collect::<String>();
    let mut lines = vec![";FFMETADATA1".to_string()];
    for (i, (start, label)) in points.iter().enumerate() {
        let end = points.get(i + 1).map(|p| p.0).unwrap_or(duration);
        if end - start < 0.05 { continue; }
        lines.extend(["[CHAPTER]".into(), "TIMEBASE=1/1000".into(), format!("START={}", (start * 1000.0) as i64), format!("END={}", (end * 1000.0) as i64), format!("title={}", clean(label))]);
    }
    std::fs::write(path, lines.join("\n") + "\n").is_ok()
}

fn export_threads() -> String {
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    (n / 2).clamp(2, 16).to_string()
}

/// FFmpeg 7+ reads a filter graph from a file with `-/filter_complex`; older builds use -filter_complex_script.
fn filter_script_option(ffmpeg: &Path) -> &'static str {
    static FOUND: OnceCell<&'static str> = OnceCell::new();
    FOUND.get_or_init(|| {
        let out = command(ffmpeg).args(["-nostdin", "-v", "error", "-/filter_complex"]).stdout(Stdio::piped()).stderr(Stdio::piped()).output();
        let message = out.map(|o| String::from_utf8_lossy(&o.stderr).to_string() + &String::from_utf8_lossy(&o.stdout)).unwrap_or_default();
        if message.contains("Unrecognized option") && message.contains("/filter_complex") { "-filter_complex_script" } else { "-/filter_complex" }
    })
}

// ---------------------------------------------------------------- captions and titles (ASS for libass)
const CAPTION_STYLES: [(&str, f64, &str, &str, &str, i64, i64, i64, f64); 6] = [
    ("classic", 0.045, "&H00FFFFFF", "&H70000000", "&H70000000", 3, 2, 0, 0.07),
    ("bold", 0.06, "&H00FFFFFF", "&H00000000", "&H00000000", 1, 4, -1, 0.12),
    ("highlight", 0.055, "&H0000E8FF", "&H00000000", "&H00000000", 1, 4, -1, 0.12),
    ("boxed", 0.045, "&H00FFFFFF", "&H00000000", "&HC0000000", 3, 8, 0, 0.08),
    ("karaoke", 0.058, "&H0000E8FF", "&H00000000", "&H00000000", 1, 4, -1, 0.12),
    ("pop", 0.064, "&H00FFFFFF", "&H00000000", "&H00000000", 1, 5, -1, 0.14),
];

fn ass_escape(t: &str) -> String { t.replace('\\', "／").replace('{', "｛").replace('}', "｝").replace('\r', "").replace('\n', "\\N") }

fn word_times(cue: &Value) -> (Vec<String>, Vec<f64>) {
    let words: Vec<String> = st(cue, "text", "").split_whitespace().map(String::from).collect();
    let (start, end) = (f(cue, "start", 0.0), f(cue, "end", 0.0));
    if let Some(times) = cue.get("words").and_then(|w| w.as_array()) {
        let t: Vec<f64> = times.iter().filter_map(|v| v.as_f64()).collect();
        if t.len() == words.len() && t.iter().all(|&x| start - 0.01 <= x && x <= end + 0.01) {
            return (words, t.into_iter().map(|x| x.max(start).min(end)).collect());
        }
    }
    let total: usize = words.iter().map(|w| w.chars().count() + 1).sum::<usize>().max(1);
    let (span, mut moment, mut out) = (end - start, start, vec![]);
    for w in &words { out.push(moment); moment += span * (w.chars().count() + 1) as f64 / total as f64; }
    (words, out)
}

fn title_text(cue: &Value, width: i64, height: i64) -> String {
    let (animation, place) = (st(cue, "animation", "none"), st(cue, "position", "top"));
    let (align, fx, fy) = match place { "center" => (5, 0.5, 0.5), "bottom" => (2, 0.5, 0.86), "lower" => (1, 0.06, 0.84), _ => (8, 0.5, 0.14) };
    let (x, y) = ((width as f64 * fx) as i64, (height as f64 * fy) as i64);
    let text = st(cue, "text", "");
    let mut body = ass_escape(text);
    let tags = match animation {
        "slide" => {
            let (sx, sy) = if place == "lower" { (x - (width as f64 * 0.08) as i64, y) } else { (x, y + (height as f64 * 0.04) as i64) };
            format!("\\an{align}\\move({sx},{sy},{x},{y},0,450)\\fad(200,250)")
        }
        "pop" => format!("\\an{align}\\pos({x},{y})\\fad(90,200)\\fscx30\\fscy30\\t(0,220,\\fscx112\\fscy112)\\t(220,340,\\fscx100\\fscy100)"),
        "fade" => format!("\\an{align}\\pos({x},{y})\\fad(350,350)"),
        "typewriter" => {
            let chars: Vec<char> = text.chars().collect();
            let shown = &chars[..chars.len().min(160)];
            let step = (1400 / shown.len().max(1) as i64).min(60);
            body = shown.iter().enumerate().map(|(n, c)| if c.is_whitespace() { ass_escape(&c.to_string()) } else {
                format!("{{\\alpha&HFF&\\t({},{},\\alpha&H00&)}}{}", n as i64 * step, n as i64 * step + 1, ass_escape(&c.to_string())) }).collect::<String>()
                + &ass_escape(&chars[shown.len()..].iter().collect::<String>());
            format!("\\an{align}\\pos({x},{y})")
        }
        _ => format!("\\an{align}\\pos({x},{y})"),
    };
    format!("{{{tags}}}{body}")
}

fn write_text_track(path: &Path, texts: &[Value], width: i64, height: i64, duration: f64, style: &str) -> Result<(), String> {
    let clock = |v: f64| { let cs = (v * 100.0).round() as i64; format!("{}:{:02}:{:02}.{:02}", cs / 360000, cs / 6000 % 60, cs / 100 % 60, cs % 100) };
    let (_, size, primary, outline, back, border, outline_w, bold, margin) = CAPTION_STYLES.iter().find(|s| s.0 == style).copied().unwrap_or(CAPTION_STYLES[0]);
    let short = width.min(height) as f64;
    let font = if height > width { short * size * 16.0 / 9.0 } else { height as f64 * size };
    let side = ((width as f64 * 0.06) as i64).max(20);
    let mut out = format!("[Script Info]\nScriptType: v4.00+\nPlayResX: {width}\nPlayResY: {height}\nWrapStyle: 0\n\n[V4+ Styles]\n\
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
Style: caption,Arial,{},{primary},&H00FFFFFF,{outline},{back},{bold},0,0,0,100,100,0,0,{border},{},0,2,{side},{side},{},1\n\
Style: title,Arial,{},&H00FFFFFF,&H00FFFFFF,&H00000000,&H70000000,-1,0,0,0,100,100,0,0,1,2,1,8,20,20,{},1\n\
Style: lower,Arial,{},&H00FFFFFF,&H00FFFFFF,&H00000000,&H30E07A1F,-1,0,0,0,100,100,0,0,3,{},0,1,20,20,20,1\n\n\
[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        (font as i64).max(12), if style != "classic" { outline_w } else { 2 }, ((height as f64 * margin) as i64).max(10),
        ((height as f64 * 0.07) as i64).max(18), ((height as f64 * 0.14) as i64).max(10), ((short * 0.05) as i64).max(14), ((short * 0.016) as i64).max(6));
    let mut lines = vec![];
    for cue in texts {
        let (start, end_raw) = (f(cue, "start", 0.0), f(cue, "end", 0.0));
        if start >= duration { continue; }
        let end = end_raw.min(duration);
        if st(cue, "kind", "caption") == "title" {
            let name = if st(cue, "position", "") == "lower" { "lower" } else { "title" };
            lines.push(format!("Dialogue: 0,{},{},{name},,0,0,0,,{}", clock(start), clock(end), title_text(cue, width, height)));
            continue;
        }
        if style == "karaoke" {
            let (words, times) = word_times(cue);
            let mut parts = vec![];
            let lead = times.first().map(|t| t - start).unwrap_or(0.0);
            if lead > 0.01 { parts.push(format!("{{\\k{}}}", (lead * 100.0).round() as i64)); }
            for (n, w) in words.iter().enumerate() {
                let stop = times.get(n + 1).copied().unwrap_or(end_raw);
                parts.push(format!("{{\\kf{}}}{}{}", ((stop - times[n]) * 100.0).round().max(1.0) as i64, ass_escape(w), if n + 1 < words.len() { " " } else { "" }));
            }
            lines.push(format!("Dialogue: 0,{},{},caption,,0,0,0,,{}", clock(start), clock(end), parts.join("")));
        } else if style == "pop" {
            let (words, times) = word_times(cue);
            for n in 0..words.len() {
                let begin = if n == 0 { start } else { times[n] };
                let stop = times.get(n + 1).copied().unwrap_or(end_raw);
                if stop <= begin || begin >= duration { continue; }
                let shown = words.iter().enumerate().map(|(k, w)| if k == n { format!("{{\\c&H00E8FF&\\fscx116\\fscy116}}{}{{\\r}}", ass_escape(w)) } else { ass_escape(w) }).collect::<Vec<_>>().join(" ");
                lines.push(format!("Dialogue: 0,{},{},caption,,0,0,0,,{shown}", clock(begin), clock(stop.min(duration))));
            }
        } else {
            lines.push(format!("Dialogue: 0,{},{},{},,0,0,0,,{}", clock(start), clock(end), st(cue, "kind", "caption"), ass_escape(st(cue, "text", ""))));
        }
    }
    out.push_str(&lines.join("\n"));
    out.push('\n');
    std::fs::write(path, out).map_err(|e| e.to_string())
}

pub fn target_bitrate(target_mb: f64, duration: f64, audio_kbps: f64) -> Result<i64, String> {
    let rate = (target_mb * 1024.0 * 1024.0 * 8.0 * 0.93 / duration.max(0.1) - audio_kbps * 1000.0) as i64;
    if rate < 80_000 { return Err("The target size is too small for this length. Shorten the timeline or choose a larger size.".into()); }
    Ok(rate)
}

/// The order FFmpeg inputs are given in: each clip's source (first use first), then the soundtrack.
pub fn source_order(edit: &Value, default: &str) -> Vec<String> {
    let mut ids: Vec<String> = vec![];
    let segs = edit["segments"].as_array().cloned().unwrap_or_default();
    for p in &segs { let id = p.get("source_job_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or(default).to_string(); if !ids.contains(&id) { ids.push(id); } }
    if let Some(id) = edit.get("soundtrack").and_then(|s| s.get("source_job_id")).and_then(|v| v.as_str()) { if !ids.contains(&id.to_string()) { ids.push(id.to_string()); } }
    ids
}

/// FFmpeg arguments (without the program) and the timeline length. `sources` maps ids to (path, probe).
pub fn build(ffmpeg: &Path, root: &Path, edit: &Value, default: &str, sources: &[(String, PathBuf, Meta)], target: &Path) -> Result<(Vec<String>, f64), String> {
    let segments = edit["segments"].as_array().cloned().unwrap_or_default();
    if segments.is_empty() { return Err("Add a clip to the timeline before exporting.".into()); }
    let index_of = |id: &str| sources.iter().position(|s| s.0 == id);
    let ids: Vec<String> = segments.iter().map(|p| p.get("source_job_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or(default).to_string()).collect();
    let meta = |id: &str| -> &Meta { &sources[index_of(id).unwrap()].2 };
    if ids.iter().any(|i| index_of(i).is_none()) { return Err("A timeline source is not ready.".into()); }
    let format = st(edit, "export_format", "mp4");
    let gif = format == "gif";
    let audio_only = ["mp3", "m4a", "wav"].contains(&format);
    let video = !audio_only && ids.iter().any(|k| has_video(meta(k)));
    if gif && !video { return Err("An animated GIF needs at least one video clip.".into()); }
    let tracks = edit["tracks"].as_array().cloned().unwrap_or_default();
    let track = |p: &Value| tracks.get(p.get("track").and_then(|v| v.as_u64()).unwrap_or(0) as usize).cloned().unwrap_or(Value::Null);
    let visible = |i: usize| !b(&track(&segments[i]), "hidden");
    let soundtrack = edit.get("soundtrack").filter(|s| s.is_object()).cloned();
    let audio = !gif && (ids.iter().any(|k| has_audio(meta(k))) || soundtrack.is_some());
    if !video && !audio { return Err("No media stream.".into()); }
    let first = ids.iter().map(|k| meta(k)).find(|m| has_video(m)).cloned().unwrap_or_else(|| meta(&ids[0]).clone());
    let (mut width, mut height) = (first["width"].as_f64().unwrap_or(1280.0), first["height"].as_f64().unwrap_or(720.0));
    let rotation = edit["rotate"].as_i64().unwrap_or(0);
    if rotation == 90 || rotation == 270 { std::mem::swap(&mut width, &mut height); }
    let ratio = st(edit, "ratio", "original").to_string();
    let fit = st(edit, "fit", "crop").to_string();
    let parse_ratio = |r: &str| { let mut it = r.split(':').map(|x| x.parse::<f64>().unwrap_or(1.0)); (it.next().unwrap_or(1.0), it.next().unwrap_or(1.0)) };
    if ratio != "original" { let (rw, rh) = parse_ratio(&ratio); width = width.min(height * rw / rh); height = height.min(width * rh / rw); }
    let mut requested = edit["height"].as_f64().unwrap_or(0.0);
    if gif {
        let limit = requested.max(0.0).min(640.0);
        let limit = if limit == 0.0 { 640.0 } else { limit } / width.max(height);
        if limit < 1.0 { width *= limit; height *= limit; }
        requested = 0.0;
    }
    let (width, height) = if video {
        if requested > 0.0 { width = width / height * requested; height = requested; }
        (((width as i64) / 2 * 2).max(2), ((height as i64) / 2 * 2).max(2))
    } else { (width as i64, height as i64) };
    let fps = if gif { edit["fps"].as_i64().unwrap_or(30).min(15) } else { edit["fps"].as_i64().unwrap_or(30) };
    let mut graph: Vec<String> = vec![];
    let mut args: Vec<String> = vec!["-nostdin".into(), "-y".into(), "-v".into(), "error".into()];
    for s in sources { args.extend(["-i".into(), s.1.to_string_lossy().into()]); }
    for (index, s) in sources.iter().enumerate() {
        let uses: Vec<usize> = (0..ids.len()).filter(|&i| ids[i] == s.0).collect();
        let vuses: Vec<usize> = uses.iter().copied().filter(|&i| visible(i)).collect();
        if !vuses.is_empty() && has_video(&s.2) && video { graph.push(format!("[{index}:v]split={}{}", vuses.len(), vuses.iter().map(|i| format!("[vin{i}]")).collect::<String>())); }
        if !uses.is_empty() && has_audio(&s.2) && audio { graph.push(format!("[{index}:a]asplit={}{}", uses.len(), uses.iter().map(|i| format!("[ain{i}]")).collect::<String>())); }
    }
    let (mut duration, mut offsets, mut cursor) = (0.0f64, vec![], 0.0f64);
    let mut positions: std::collections::HashMap<usize, (f64, f64)> = Default::default();
    for (i, part) in segments.iter().enumerate() {
        let (a, bb, speed) = (f(part, "start", 0.0), f(part, "end", 0.0), f(part, "speed", 1.0));
        let info = meta(&ids[i]);
        if a < 0.0 || bb <= a || bb > info["duration"].as_f64().unwrap_or(0.0) + 0.05 { return Err("A segment is outside its source duration.".into()); }
        let length = (bb - a) / speed;
        let offset = part.get("offset").and_then(|v| v.as_f64()).unwrap_or(cursor);
        cursor = offset + length; offsets.push(offset); duration = duration.max(cursor);
        let mut effects: Vec<String> = vec![];
        match rotation { 90 => effects.push("transpose=1".into()), 180 => effects.extend(["hflip".into(), "vflip".into()]), 270 => effects.push("transpose=2".into()), _ => {} }
        if b(edit, "flip") { effects.push("hflip".into()); }
        effects.extend(look_filters(part.get("look").and_then(|v| v.as_str())));
        effects.push(format!("eq=brightness={}:contrast={}:saturation={}", num(f(edit, "brightness", 0.0)), num(f(edit, "contrast", 1.0)), num(f(edit, "saturation", 1.0))));
        let (scale, cx, cy, opacity) = (f(part, "scale", 1.0), f(part, "x", 0.5), f(part, "y", 0.5), f(part, "opacity", 1.0));
        let (fi, fo) = (f(part, "fade_in", 0.0).min(length / 2.0), f(part, "fade_out", 0.0).min(length / 2.0));
        let mut tail = vec!["setsar=1".to_string(), format!("fps={fps}")];
        if opacity < 1.0 || fi > 0.0 || fo > 0.0 {
            tail.push("format=yuva420p".into());
            if opacity < 1.0 { tail.push(format!("colorchannelmixer=aa={}", num(opacity))); }
            if fi > 0.0 { tail.push(format!("fade=t=in:st=0:d={fi:.3}:alpha=1")); }
            if fo > 0.0 { tail.push(format!("fade=t=out:st={:.3}:d={fo:.3}:alpha=1", length - fo)); }
        } else { tail.push("format=yuv420p".into()); }
        if scale < 1.0 || cx != 0.5 || cy != 0.5 { positions.insert(i, (cx, cy)); }
        if video && has_video(info) && visible(i) {
            let (iw, ih) = (info["width"].as_i64().unwrap_or(0), info["height"].as_i64().unwrap_or(0));
            let (sw, sh) = if rotation == 90 || rotation == 270 { (ih, iw) } else { (iw, ih) };
            let mut fx = effects.clone(); fx.extend(motion_filters(part, length, sw / 2 * 2, sh / 2 * 2));
            let head = format!("[vin{i}]trim=start={}:end={},setpts=(PTS-STARTPTS)/{},{}", num(a), num(bb), num(speed), fx.join(","));
            if scale < 1.0 {
                let bx = format!("{}:{}", (((width as f64 * scale) as i64) / 2 * 2).max(2), (((height as f64 * scale) as i64) / 2 * 2).max(2));
                graph.push(format!("{head},scale={bx}:force_original_aspect_ratio=decrease:force_divisible_by=2,{}[v{i}]", tail.join(",")));
            } else if fit == "blur" {
                let small = format!("{}:{}", (width / 4 / 2 * 2).max(2), (height / 4 / 2 * 2).max(2));
                graph.push(format!("{head},split[fg{i}][bs{i}]"));
                graph.push(format!("[bs{i}]scale={small}:force_original_aspect_ratio=increase,crop={small},gblur=sigma=6,eq=brightness=-0.07:saturation=0.85,scale={width}:{height}[bg{i}]"));
                graph.push(format!("[fg{i}]scale={width}:{height}:force_original_aspect_ratio=decrease:force_divisible_by=2[ff{i}]"));
                graph.push(format!("[bg{i}][ff{i}]overlay=(W-w)/2:(H-h)/2,{}[v{i}]", tail.join(",")));
            } else {
                let mut frame = vec![];
                if ratio != "original" && fit == "crop" {
                    let (rw, rh) = parse_ratio(&ratio); let r = rw / rh;
                    let (fx, fy) = (f(part, "focus_x", 0.5), f(part, "focus_y", 0.5));
                    let mut c = format!("crop=w='trunc(min(iw,ih*{})/2)*2':h='trunc(min(ih,iw/{})/2)*2'", num(r), num(r));
                    if (fx, fy) != (0.5, 0.5) { c.push_str(&format!(":x='(iw-ow)*{}':y='(ih-oh)*{}'", num(fx), num(fy))); }
                    frame.push(c);
                }
                frame.push(format!("scale={width}:{height}:force_original_aspect_ratio=decrease:force_divisible_by=2"));
                frame.push(format!("pad={width}:{height}:(ow-iw)/2:(oh-ih)/2"));
                frame.extend(tail.clone());
                graph.push(format!("{head},{}[v{i}]", frame.join(",")));
            }
        }
        if audio {
            if has_audio(info) {
                let gain = if b(&track(part), "muted") { 0.0 } else { f(part, "gain", 1.0) };
                let extra: String = clip_audio_filters(part, length).iter().map(|x| format!("{x},")).collect();
                graph.push(format!("[ain{i}]atrim=start={}:end={},asetpts=PTS-STARTPTS,{},volume={},{extra}aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,apad,atrim=duration={}[a{i}]",
                    num(a), num(bb), tempo(speed).join(","), num(gain), num(length)));
            } else { graph.push(format!("anullsrc=r=48000:cl=stereo,atrim=duration={}[a{i}]", num(length))); }
        }
    }
    if video {
        graph.push(format!("color=c=black:s={width}x{height}:r={fps}:d={},setsar=1[canvas0]", num(duration)));
        let mut order: Vec<usize> = (0..segments.len()).filter(|&i| visible(i) && has_video(meta(&ids[i]))).collect();
        order.sort_by_key(|&i| (segments[i].get("track").and_then(|v| v.as_i64()).unwrap_or(0), i));
        if order.is_empty() { graph.push("[canvas0]null[joinedv]".into()); }
        for (layer, &i) in order.iter().enumerate() {
            let offset = offsets[i];
            let length = (f(&segments[i], "end", 0.0) - f(&segments[i], "start", 0.0)) / f(&segments[i], "speed", 1.0);
            graph.push(format!("[v{i}]setpts=PTS+{}/TB[placed{i}]", num(offset)));
            let label = if layer == order.len() - 1 { "joinedv".to_string() } else { format!("canvas{}", layer + 1) };
            let place = positions.get(&i).map(|(x, y)| format!("x='{}*W-w/2':y='{}*H-h/2':", num(*x), num(*y))).unwrap_or_default();
            graph.push(format!("[canvas{layer}][placed{i}]overlay={place}eof_action=pass:repeatlast=0:enable='gte(t,{})*lt(t,{})'[{label}]", num(offset), num(offset + length)));
        }
    }
    if audio {
        graph.push(format!("anullsrc=r=48000:cl=stereo,atrim=duration={}[silence]", num(duration)));
        for (i, o) in offsets.iter().enumerate() { graph.push(format!("[a{i}]adelay={}:all=1[placed_a{i}]", (o * 1000.0).round() as i64)); }
        graph.push(format!("[silence]{}amix=inputs={}:duration=first:normalize=0:dropout_transition=0[joineda]", (0..segments.len()).map(|i| format!("[placed_a{i}]")).collect::<String>(), segments.len() + 1));
    }
    let (fade_in, fade_out) = (f(edit, "fadeIn", 0.0).min(duration / 2.0), f(edit, "fadeOut", 0.0).min(duration / 2.0));
    if video {
        let mut vf = vec![];
        if edit["texts"].as_array().map(|t| !t.is_empty()).unwrap_or(false) {
            let captions = target.with_extension("captions.ass");
            write_text_track(&captions, edit["texts"].as_array().unwrap(), width, height, duration, st(edit, "caption_style", "classic"))?;
            let esc = |v: &str, special: &str| v.chars().map(|c| if special.contains(c) { format!("\\{c}") } else { c.to_string() }).collect::<String>();
            let resolved = crate::library::clean(&std::fs::canonicalize(&captions).unwrap_or(captions.clone())).replace('\\', "/");
            vf.push(format!("subtitles=filename={}", esc(&esc(&resolved, "\\':"), "\\'[],;")));
        }
        if fade_in > 0.0 { vf.push(format!("fade=t=in:st=0:d={}", num(fade_in))); }
        if fade_out > 0.0 { vf.push(format!("fade=t=out:st={}:d={}", num(duration - fade_out), num(fade_out))); }
        if gif {
            let mut chain = vf.clone(); chain.push("split".into());
            graph.push(format!("[joinedv]{}[gifa][gifb]", chain.join(",")));
            graph.push("[gifa]palettegen=max_colors=192:stats_mode=diff[palette]".into());
            graph.push("[gifb][palette]paletteuse=dither=bayer:bayer_scale=4:diff_mode=rectangle[outv]".into());
        } else { graph.push(format!("[joinedv]{}[outv]", if vf.is_empty() { "null".to_string() } else { vf.join(",") })); }
    }
    if audio {
        let mut joined = "joineda".to_string();
        if let Some(bed) = &soundtrack {
            let id = st(bed, "source_job_id", "");
            let index = index_of(id).ok_or("A timeline source is not ready.")?;
            let gain = if b(bed, "muted") { 0.0 } else { f(bed, "gain", 0.3) };
            graph.push(format!("[{index}:a]atrim=start={},asetpts=PTS-STARTPTS,aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,volume={},adelay={}:all=1,apad,atrim=duration={}[bed]",
                num(f(bed, "start", 0.0)), num(gain), (f(bed, "offset", 0.0) * 1000.0) as i64, num(duration)));
            if b(edit, "duck") {
                graph.push("[joineda]asplit=2[voice][key]".into());
                graph.push("[bed][key]sidechaincompress=threshold=0.025:ratio=9:attack=25:release=550:makeup=1[ducked]".into());
                graph.push("[voice][ducked]amix=inputs=2:duration=first:normalize=0:dropout_transition=0[mixed]".into());
            } else { graph.push("[joineda][bed]amix=inputs=2:duration=first:normalize=0:dropout_transition=0[mixed]".into()); }
            joined = "mixed".into();
        }
        let mut af = vec![format!("volume={}", num(f(edit, "volume", 1.0)))];
        if fade_in > 0.0 { af.push(format!("afade=t=in:st=0:d={}", num(fade_in))); }
        if fade_out > 0.0 { af.push(format!("afade=t=out:st={}:d={}", num(duration - fade_out), num(fade_out))); }
        let loud = edit["loudness"].as_i64().unwrap_or(0);
        if loud != 0 { af.push(format!("loudnorm=I={loud}:TP=-1.5:LRA=11")); af.push("aresample=48000".into()); }
        af.push("alimiter=limit=0.95:level=false:latency=true".into());
        graph.push(format!("[{joined}]{}[outa]", af.join(",")));
    }
    let filters = target.with_extension("filters.txt");
    std::fs::write(&filters, graph.join(";")).map_err(|e| e.to_string())?;
    let threads = export_threads();
    args.extend(["-filter_complex_threads".into(), threads.clone(), filter_script_option(ffmpeg).into(), filters.to_string_lossy().into()]);
    let mut chapter_input = None;
    if edit["markers"].as_array().map(|m| !m.is_empty()).unwrap_or(false) && ["mp4", "prores", "m4a"].contains(&format) {
        let path = target.with_extension("chapters.txt");
        if chapters_file(&path, edit["markers"].as_array().unwrap(), duration) {
            args.extend(["-f".into(), "ffmetadata".into(), "-i".into(), path.to_string_lossy().into()]);
            chapter_input = Some(sources.len());
        }
    }
    let prores = format == "prores";
    if video {
        args.extend(["-map".into(), "[outv]".into()]);
        if prores { args.extend(["-c:v", "prores_ks", "-profile:v", "2", "-pix_fmt", "yuv422p10le"].map(String::from)); }
        else if gif { args.extend(["-c:v", "gif", "-loop", "0"].map(String::from)); }
        else {
            let family = if st(edit, "codec", "h264") == "hevc" { "hevc" } else { "h264" };
            let encoder = if st(edit, "encoder", "auto") == "cpu" { hardware::software(family).to_string() } else { hardware::choose(Some(ffmpeg), root, family) };
            let audio_kbps = if audio { f(edit, "audio_bitrate", 256.0) } else { 0.0 };
            let bitrate = match edit.get("target_mb").and_then(|v| v.as_f64()) { Some(mb) => Some(target_bitrate(mb, duration, audio_kbps)?), None => None };
            args.extend(hardware::video_flags(&encoder, edit["crf"].as_i64().unwrap_or(18), st(edit, "speed", "balanced"), bitrate));
            if family == "hevc" { args.extend(["-tag:v".into(), "hvc1".into()]); }
        }
    }
    if audio {
        let codec = if (prores && video) || format == "wav" { "pcm_s24le" } else if video || format == "m4a" { "aac" } else { "libmp3lame" };
        args.extend(["-map".into(), "[outa]".into(), "-c:a".into(), codec.into()]);
        if codec != "pcm_s24le" { args.extend(["-b:a".into(), format!("{}k", edit["audio_bitrate"].as_i64().unwrap_or(256))]); }
    }
    if let Some(ci) = chapter_input { args.extend(["-map_chapters".into(), ci.to_string()]); }
    if video && !gif { args.extend(["-movflags".into(), "+faststart".into()]); }
    args.extend(["-t".into(), num(duration), "-threads".into(), threads, "-progress".into(), "pipe:1".into(), "-nostats".into(), target.to_string_lossy().into()]);
    Ok((args, duration))
}
