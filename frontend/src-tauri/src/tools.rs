//! The bundled helper programs (yt-dlp, FFmpeg, ffprobe, Deno), started without any console window.
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const BELOW_NORMAL: u32 = 0x0000_4000;

pub fn exe(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
}

fn bundled_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![];
    if let Ok(d) = std::env::var("DROPDL_TOOLS") { dirs.push(PathBuf::from(d)); }
    if let Ok(me) = std::env::current_exe() {
        if let Some(dir) = me.parent() {
            dirs.push(dir.join("tools"));
            dirs.push(dir.join("resources").join("tools"));
            dirs.push(dir.to_path_buf());
            dirs.push(dir.join("../Resources/tools"));
        }
    }
    dirs
}

/// Full path of a helper. yt-dlp lives in the user's data folder so it can update itself (`yt-dlp -U`).
pub fn tool(name: &str, data_root: &Path) -> Option<PathBuf> {
    let file = exe(name);
    if name == "yt-dlp" {
        let writable = data_root.join("bin").join(&file);
        if writable.is_file() { return Some(writable); }
        if let Some(bundled) = bundled_dirs().into_iter().map(|d| d.join(&file)).find(|p| p.is_file()) {
            if std::fs::create_dir_all(writable.parent().unwrap()).is_ok() && std::fs::copy(&bundled, &writable).is_ok() {
                return Some(writable);
            }
            return Some(bundled);
        }
    }
    if let Some(found) = bundled_dirs().into_iter().map(|d| d.join(&file)).find(|p| p.is_file()) { return Some(found); }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(&file)).find(|p| p.is_file())
}

pub fn command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    // yt-dlp is a frozen Python program: make it write UTF-8, not the old Windows code page.
    cmd.stdin(Stdio::null()).env("PYTHONIOENCODING", "utf-8").env("PYTHONUTF8", "1");
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// For long encodes: lower priority so the desktop stays responsive.
pub fn background_command(program: &Path) -> Command {
    let mut cmd = command(program);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL);
    cmd
}

/// Stop a helper and everything it started (yt-dlp runs FFmpeg as a child).
pub fn kill_tree(pid: u32) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("pkill").args(["-TERM", "-P", &pid.to_string()]).status();
        let _ = Command::new("kill").args(["-TERM", &pid.to_string()]).status();
    }
}

fn rate(value: &str) -> f64 {
    let mut parts = value.split('/');
    let (a, b) = (parts.next().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0), parts.next().and_then(|v| v.parse::<f64>().ok()).unwrap_or(1.0));
    if b == 0.0 { 0.0 } else { a / b }
}

/// The same summary 3.0 returned: duration, size, codecs and whether it is video or audio.
pub fn probe(path: &Path, data_root: &Path) -> Result<Map<String, Value>, String> {
    let ffprobe = tool("ffprobe", data_root).ok_or("ffprobe is missing. Reinstall DropDL.")?;
    let out = command(&ffprobe).args(["-v", "error", "-show_format", "-show_streams", "-of", "json"]).arg(path)
        .stdout(Stdio::piped()).stderr(Stdio::null()).output().map_err(|e| e.to_string())?;
    if !out.status.success() { return Err("This file could not be read as media.".into()); }
    let data: Value = serde_json::from_slice(&out.stdout).map_err(|_| "This file could not be read as media.".to_string())?;
    let streams = data["streams"].as_array().cloned().unwrap_or_default();
    let video = streams.iter().find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"].as_i64().unwrap_or(0) == 0);
    let audio = streams.iter().find(|s| s["codec_type"] == "audio");
    if video.is_none() && audio.is_none() { return Err("No playable video or audio stream was found.".into()); }
    let duration = data["format"]["duration"].as_str().and_then(|d| d.parse::<f64>().ok()).filter(|d| d.is_finite()).unwrap_or(0.0);
    let mut m = Map::new();
    m.insert("duration".into(), json!(duration));
    m.insert("width".into(), json!(video.and_then(|v| v["width"].as_i64()).unwrap_or(0)));
    m.insert("height".into(), json!(video.and_then(|v| v["height"].as_i64()).unwrap_or(0)));
    m.insert("fps".into(), json!(video.map(|v| rate(v["avg_frame_rate"].as_str().unwrap_or("0/1"))).unwrap_or(0.0)));
    m.insert("video_codec".into(), json!(video.and_then(|v| v["codec_name"].as_str())));
    m.insert("audio_codec".into(), json!(audio.and_then(|a| a["codec_name"].as_str())));
    m.insert("kind".into(), json!(if video.is_some() { "video" } else { "audio" }));
    Ok(m)
}

/// A representative still (a third of the way in, not the often-black first frame), or cover art for audio.
pub fn poster(source: &Path, target: &Path, width: u32, data_root: &Path) -> bool {
    let Some(ffmpeg) = tool("ffmpeg", data_root) else { return false };
    if let Some(parent) = target.parent() { let _ = std::fs::create_dir_all(parent); }
    let duration = probe(source, data_root).ok().and_then(|m| m["duration"].as_f64()).unwrap_or(0.0);
    let scale = format!("scale={width}:-2");
    for position in [duration / 3.0, 0.0] {
        let ok = command(&ffmpeg).args(["-nostdin", "-v", "error", "-y", "-ss", &format!("{position:.2}"), "-i"]).arg(source)
            .args(["-frames:v", "1", "-vf", &scale, "-threads", "2"]).arg(target)
            .stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false);
        if ok && target.is_file() && std::fs::metadata(target).map(|m| m.len() > 0).unwrap_or(false) { return true; }
    }
    let _ = std::fs::remove_file(target);
    false
}

/// Lines from a helper's output, tolerating bytes that are not valid UTF-8 (one odd byte must never stop the reader).
pub fn lossy_lines<R: std::io::BufRead>(reader: R) -> impl Iterator<Item = String> {
    reader.split(b'\n').map_while(Result::ok).map(|bytes| String::from_utf8_lossy(&bytes).trim_end_matches('\r').to_string())
}
