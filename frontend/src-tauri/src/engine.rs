//! The download engine: a scheduler that runs queued tasks, yt-dlp for downloads, FFmpeg for clips, previews and
//! conversions. Every task runs on its own thread; a panic or a crashed helper fails that task, never the app.
use crate::core::*;
use crate::library::Library;
use crate::tools::{self, background_command, command, kill_tree, tool};
use parking_lot::Mutex;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub struct Engine {
    pub root: PathBuf,
    pub settings: Settings,
    pub jobs: JobStore,
    pub library: Library,
    pub queue_paused: AtomicBool,
    running: Mutex<HashSet<String>>,
    pids: Mutex<HashMap<String, u32>>,
    pub engine_update: Mutex<Map<String, Value>>,
    version: Mutex<Option<String>>,
}

const MEDIA_EXT: [&str; 14] = ["mp4", "mkv", "webm", "mov", "m4a", "mp3", "opus", "ogg", "flac", "wav", "aac", "m4v", "avi", "ts"];

impl Engine {
    pub fn start(root: PathBuf) -> Arc<Engine> {
        let _ = std::fs::create_dir_all(&root);
        let engine = Arc::new(Engine {
            settings: Settings::load(&root), jobs: JobStore::load(&root), library: Library::new(&root), root,
            queue_paused: AtomicBool::new(false), running: Mutex::new(HashSet::new()), pids: Mutex::new(HashMap::new()),
            engine_update: Mutex::new(Map::new()), version: Mutex::new(None),
        });
        let me = engine.clone();
        std::thread::spawn(move || {
            me.refresh_version();
            crate::hardware::detect(me.tool("ffmpeg").as_deref(), &me.root, false);   // GPU encoders, ready before the first export
        });
        crate::subscriptions::start(engine.clone());
        crate::phone::start_if_enabled(engine.clone());   // Phone Link resumes if it was left on
        // Interrupted downloads resume on launch, as in 3.0.
        if engine.settings.bool("auto_recover") {
            for job in engine.jobs.all() {
                if job.interrupted && job.status == "paused" && job.purpose == "download" { engine.jobs.retry(&job.id); }
            }
        }
        let me = engine.clone();
        std::thread::Builder::new().name("scheduler".into()).spawn(move || loop {
            me.schedule();
            std::thread::sleep(Duration::from_millis(250));
        }).expect("scheduler");
        engine
    }

    pub fn tool(&self, name: &str) -> Option<PathBuf> { tool(name, &self.root) }

    fn lane(job: &Job) -> &'static str {
        if job.purpose == "clip" || (job.purpose == "preview" && job.source_filename.is_some()) { "local" } else { "network" }
    }

    /// Start whatever may start: respects the parallel limit, the queue pause, priorities and schedules.
    fn schedule(self: &Arc<Self>) {
        let limit = self.settings.int("max_concurrent_downloads").clamp(1, 8) as usize;
        let t = now();
        let jobs = self.jobs.all();
        let running = self.running.lock().clone();
        let mut busy: HashMap<&str, usize> = HashMap::new();
        for job in jobs.iter().filter(|j| running.contains(&j.id)) { *busy.entry(Self::lane(job)).or_insert(0) += 1; }
        let mut waiting: Vec<&Job> = jobs.iter().filter(|j| j.status == "queued" && !running.contains(&j.id) && j.scheduled_at <= t && j.retry_at <= t).collect();
        waiting.sort_by(|a, b| b.priority.cmp(&a.priority).then(a.created_at.partial_cmp(&b.created_at).unwrap_or(std::cmp::Ordering::Equal)));
        for job in waiting {
            let lane = Self::lane(job);
            if lane == "network" && self.queue_paused.load(Ordering::SeqCst) { continue; }
            let cap = if lane == "local" { 1 } else { limit };
            if *busy.get(lane).unwrap_or(&0) >= cap { continue; }
            *busy.entry(lane).or_insert(0) += 1;
            self.running.lock().insert(job.id.clone());
            let me = self.clone();
            let job = job.clone();
            std::thread::spawn(move || {
                let id = job.id.clone();
                let flag = job.cancel.clone();
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| me.run(job)));
                if outcome.is_err() {
                    me.jobs.update(&id, Some(&flag), |j| { j.status = "failed".into(); j.error = Some("Worker stopped unexpectedly.".into()); });
                }
                me.running.lock().remove(&id);
                me.pids.lock().remove(&id);
            });
        }
    }

    fn run(&self, job: Job) {
        let flag = job.cancel.clone();
        if flag.load(Ordering::SeqCst) { self.finish_cancel(&job); return; }
        let network = self.settings.get();
        self.jobs.update(&job.id, Some(&flag), |j| {
            j.network = ["max_concurrent_downloads", "max_auto_retries", "stall_timeout", "concurrent_fragments", "proxy", "force_ipv4", "impersonate", "cookies_browser"]
                .iter().filter_map(|k| network.get(*k).map(|v| (k.to_string(), v.clone()))).collect();
        });
        let result = if job.conversion_options.contains_key("edit") {
            self.jobs.update(&job.id, Some(&flag), |j| { j.status = "converting".into(); j.phase = "exporting".into(); j.percent = 0.0; j.eta = None; j.error = None; });
            crate::studio::run_export(self, &job).map(|path| self.complete(&job, &path))
        }
        else if job.purpose == "conversion" || job.purpose == "conversion_sample" { self.convert(&job) }
            else if job.source_filename.is_some() { self.local(&job) }
            else { self.download(&job) };
        match result {
            Ok(()) => {}
            Err(_) if flag.load(Ordering::SeqCst) => self.finish_cancel(&job),
            Err(error) => { self.jobs.update(&job.id, Some(&flag), |j| { j.status = "failed".into(); j.error = Some(error); j.speed = None; j.eta = None; }); }
        }
    }

    fn finish_cancel(&self, job: &Job) {
        let current = self.jobs.get(&job.id);
        let paused = current.as_ref().map(|j| j.pause_requested).unwrap_or(false);
        self.jobs.update(&job.id, Some(&job.cancel), |j| {
            j.status = if paused { "paused".into() } else { "cancelled".into() };
            j.error = None; j.speed = None; j.eta = None;
        });
    }

    /// Stop a task: `pause` keeps partial files so the next attempt continues where this one stopped.
    pub fn stop(&self, id: &str, pause: bool) -> Option<Job> {
        let job = self.jobs.get(id)?;
        if job.finished() { return Some(job); }
        let active = self.running.lock().contains(id);
        let job = self.jobs.update(id, None, |j| {
            j.pause_requested = pause; j.interrupted = false; j.phase = String::new();
            j.status = match (pause, active) { (true, true) => "pausing", (true, false) => "paused", (false, true) => "cancelling", (false, false) => "cancelled" }.into();
        })?;
        job.cancel.store(true, Ordering::SeqCst);
        if let Some(pid) = self.pids.lock().get(id).copied() { kill_tree(pid); }
        Some(job)
    }

    pub fn shutdown(&self) {
        self.jobs.checkpoint_for_shutdown();
        for pid in self.pids.lock().values() { kill_tree(*pid); }
    }

    // ------------------------------------------------------------------ yt-dlp
    fn common_args(&self, network: &Map<String, Value>, cookie_file: Option<&str>) -> Vec<String> {
        let mut a: Vec<String> = vec!["--ignore-config".into(), "--no-colors".into(), "--encoding".into(), "utf-8".into(), "--socket-timeout".into(), "30".into()];
        if let Some(proxy) = network.get("proxy").and_then(|v| v.as_str()).filter(|p| !p.trim().is_empty()) { a.extend(["--proxy".into(), proxy.trim().into()]); }
        if network.get("force_ipv4").and_then(|v| v.as_bool()).unwrap_or(false) { a.push("--force-ipv4".into()); }
        if let Some(b) = network.get("cookies_browser").and_then(|v| v.as_str()).filter(|b| !b.is_empty()) { a.extend(["--cookies-from-browser".into(), b.into()]); }
        if network.get("impersonate").and_then(|v| v.as_str()) == Some("always") { a.extend(["--impersonate".into(), "chrome".into()]); }
        let cookies = cookie_file.map(PathBuf::from).or_else(|| Some(self.root.join("cookies.txt"))).filter(|p| p.is_file());
        if let Some(c) = cookies { a.extend(["--cookies".into(), c.to_string_lossy().into()]); }
        if let Some(deno) = self.tool("deno") { a.extend(["--js-runtimes".into(), format!("deno:{}", deno.to_string_lossy())]); }
        if let Some(ffmpeg) = self.tool("ffmpeg") { a.extend(["--ffmpeg-location".into(), ffmpeg.parent().unwrap().to_string_lossy().into()]); }
        a
    }

    fn ytdlp_json(&self, args: Vec<String>, url: &str) -> Result<Value, String> {
        let ytdlp = self.tool("yt-dlp").ok_or("yt-dlp is missing. Reinstall DropDL.")?;
        let mut a = self.common_args(&self.settings.get(), None);
        a.extend(args);
        let run = |extra: &[&str]| command(&ytdlp).args(&a).args(extra).arg("--").arg(url).stdout(Stdio::piped()).stderr(Stdio::piped()).output();
        let mut out = run(&[]).map_err(|e| e.to_string())?;
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        if !out.status.success() && (stderr.to_lowercase().contains("http error 403")) && !a.contains(&"--impersonate".to_string()) {
            out = run(&["--impersonate", "chrome"]).map_err(|e| e.to_string())?;   // a 403 is often a browser check
        }
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            let line = err.lines().rev().find(|l| l.contains("ERROR")).unwrap_or(err.trim()).replace("ERROR: ", "");
            return Err(line.chars().take(1500).collect());
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let last = text.lines().rev().find(|l| l.trim_start().starts_with('{')).ok_or("yt-dlp returned no information.")?;
        serde_json::from_str(last).map_err(|e| e.to_string())
    }

    /// A direct, seekable stream for the live clip preview: nothing is saved to disk.
    pub fn stream_source(&self, url: &str) -> Result<Value, String> {
        // one file with picture and sound, in a format the built-in browser plays (MP4/WebM, not Ogg), up to 720p
        let pick = "b[vcodec!=none][acodec!=none][protocol^=http][ext!=ogv][ext!=ogg]/b[vcodec!=none][acodec!=none][protocol^=http]/b[protocol^=http]";
        let info = self.ytdlp_json(vec!["-J".into(), "--no-playlist".into(), "-f".into(), pick.into(), "-S".into(), "proto:https,ext:mp4:m4a,res:720".into(), "--extractor-retries".into(), "2".into()], url)?;
        let media = info["url"].as_str().filter(|u| u.starts_with("http")).ok_or("This site only offers a segmented stream that cannot be previewed live.")?;
        let protocol = info["protocol"].as_str().unwrap_or("https");
        if protocol.contains("m3u8") || protocol.contains("dash") { return Err("This site only offers a segmented stream that cannot be previewed live.".into()); }
        Ok(serde_json::json!({"url": media, "http_headers": info["http_headers"].clone(), "duration": info["duration"].clone(),
            "title": info["title"].clone(), "width": info["width"].clone(), "height": info["height"].clone()}))
    }

    /// yt-dlp's full information for one video (used to find caption tracks).
    pub fn inspect_raw(&self, url: &str) -> Result<Value, String> {
        self.ytdlp_json(vec!["-J".into(), "--no-playlist".into(), "--skip-download".into(), "--extractor-retries".into(), "2".into()], url)
    }

    pub fn inspect(&self, url: &str) -> Result<Value, String> {
        let info = self.ytdlp_json(vec!["-J".into(), "--no-playlist".into(), "--flat-playlist".into(), "--playlist-end".into(), "1".into(), "--extractor-retries".into(), "2".into()], url)?;
        if info.get("entries").is_some() && info.get("formats").is_none() {
            return Err("This is a playlist. Select Playlist and load its entries instead.".into());
        }
        let formats = info["formats"].as_array().cloned().unwrap_or_default();
        let duration = info["duration"].as_f64();
        let size = |f: &Value| -> Option<i64> {
            f["filesize"].as_f64().or_else(|| f["filesize_approx"].as_f64())
                .or_else(|| f["tbr"].as_f64().zip(duration).map(|(t, d)| t * 1000.0 / 8.0 * d)).map(|v| v as i64)
        };
        let audio_size = formats.iter().filter(|f| f["vcodec"] == "none" && !f["acodec"].is_null() && f["acodec"] != "none").filter_map(size).max();
        let mut sizes: Map<String, Value> = Map::new();
        let mut heights: Vec<i64> = vec![];
        let mut vcodecs: HashSet<String> = HashSet::new();
        for f in &formats {
            if let Some(h) = f["height"].as_f64() { if !heights.contains(&(h as i64)) { heights.push(h as i64); } }
            if f["vcodec"].is_null() || f["vcodec"] == "none" { continue; }
            vcodecs.insert(f["vcodec"].as_str().unwrap_or("").split('.').next().unwrap_or("").to_string());
            let (Some(h), Some(mut v)) = (f["height"].as_f64(), size(f)) else { continue };
            if (f["acodec"].is_null() || f["acodec"] == "none") && audio_size.is_some() { v += audio_size.unwrap(); }
            let key = format!("{}p", h as i64);
            let best = sizes.get(&key).and_then(|x| x.as_i64()).unwrap_or(0).max(v);
            sizes.insert(key, json!(best));
        }
        heights.sort_unstable_by(|a, b| b.cmp(a));
        let email = Regex::new(r"[^\s@]+@[^\s@]+\.[^\s@]+").unwrap();
        let uploader = info["uploader"].as_str().or(info["channel"].as_str()).filter(|u| !u.trim().is_empty() && !email.is_match(u))
            .map(|s| json!(s)).unwrap_or(info["extractor_key"].clone());
        let mut subs: Vec<String> = info["subtitles"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
        subs.sort(); subs.truncate(40);
        Ok(json!({
            "id": info["id"], "title": info["title"].as_str().unwrap_or("Untitled media"), "uploader": uploader,
            "duration": info["duration"], "thumbnail": info["thumbnail"], "webpage_url": info["webpage_url"].as_str().unwrap_or(url),
            "extractor": info["extractor_key"].as_str().or(info["extractor"].as_str()), "heights": heights,
            "suggested_qualities": heights.iter().take(10).map(|h| format!("{h}p")).collect::<Vec<_>>(), "sizes": sizes,
            "audio_size": audio_size, "is_live": info["is_live"].as_bool().unwrap_or(false), "live_status": info["live_status"],
            "has_h264": vcodecs.contains("avc1") || vcodecs.contains("h264"),
            "chapters": info["chapters"].as_array().map(|c| c.len()).unwrap_or(0), "subtitles": subs,
        }))
    }

    pub fn playlist(&self, url: &str, start: i64, limit: i64) -> Result<Value, String> {
        let info = self.ytdlp_json(vec!["-J".into(), "--flat-playlist".into(), "--yes-playlist".into(), "--ignore-errors".into(),
            "--playlist-items".into(), format!("{}:{}", start, start + limit - 1)], url)?;
        let Some(raw) = info["entries"].as_array() else { return Err("This URL did not return a playlist. Use Single URL or Batch URLs instead.".into()) };
        let entries: Vec<Value> = raw.iter().take(limit as usize).enumerate().map(|(i, item)| {
            let index = start + i as i64;
            if !item.is_object() { return json!({"index": index, "title": "Unavailable item", "url": null, "duration": null}); }
            let mut link = item["webpage_url"].as_str().or(item["url"].as_str()).map(|s| s.to_string());
            if link.as_deref().map(|l| !l.starts_with("http")).unwrap_or(false) {
                link = if item["ie_key"].as_str().unwrap_or("").eq_ignore_ascii_case("youtube") { item["id"].as_str().map(|id| format!("https://www.youtube.com/watch?v={id}")) } else { None };
            }
            json!({"index": item["playlist_index"].as_i64().filter(|v| *v > 0).unwrap_or(index),
                   "title": item["title"].as_str().or(item["id"].as_str()).unwrap_or("Untitled"), "url": link,
                   "duration": item["duration"].as_f64().filter(|d| d.is_finite() && *d >= 0.0)})
        }).collect();
        let total = info["playlist_count"].as_i64();
        let more = match total { Some(t) => start + (entries.len() as i64) - 1 < t, None => entries.len() as i64 == limit };
        Ok(json!({"title": info["title"].as_str().unwrap_or("Playlist"), "entries": entries, "total": total,
                  "has_more": !entries.is_empty() && more, "next_start": start + entries.len() as i64}))
    }

    fn download_args(&self, job: &Job, dir: &Path, ladder: &HashSet<&str>) -> Vec<String> {
        let x = &job.download_options;
        let height = job.quality.trim_end_matches('p').parse::<i64>().ok();
        let res = height.map(|h| format!("res:{h}")).unwrap_or_else(|| "res".into());
        let codec = x.get("codec").and_then(|v| v.as_str()).unwrap_or(if job.container == "mp4" { "compatible" } else { "any" });
        let (format, sort) = if job.kind == "audio" {
            ("ba/b".to_string(), match job.container.as_str() { "m4a" => "acodec:aac,abr,asr", "opus" => "acodec:opus,abr,asr", _ => "abr,asr" }.to_string())
        } else if codec == "compatible" {
            ("bv*+ba/b".into(), format!("vcodec:h264,ext:mp4:m4a,{res},fps,acodec:aac"))
        } else if job.container == "webm" { ("bv*+ba/b".into(), format!("{res},fps,vcodec:vp9,acodec:opus,ext:webm:webm")) }
        else if job.container == "mp4" { ("bv*+ba/b".into(), format!("{res},fps,ext:mp4:m4a")) }
        else { ("bv*+ba/b".into(), format!("{res},fps")) };
        let mut a = self.common_args(&job.network, job.cookie_file.as_deref());
        a.extend(["--newline", "--progress", "--no-simulate", "--no-playlist", "--windows-filenames", "--continue", "--no-overwrites",
            "--retries", "15", "--fragment-retries", "15", "--extractor-retries", "3", "--file-access-retries", "10", "--http-chunk-size", "10M"].map(String::from));
        a.extend(["-f".into(), format]);
        if !ladder.contains("format") { a.extend(["-S".into(), sort]); }
        let fragments = job.network.get("concurrent_fragments").and_then(|v| v.as_i64()).unwrap_or(4).clamp(1, 16);
        a.extend(["-N".into(), fragments.to_string()]);
        if job.speed_limit_kbps > 0 { a.extend(["--limit-rate".into(), format!("{}K", job.speed_limit_kbps)]); }
        if ladder.contains("forbidden") && !a.contains(&"--impersonate".to_string()) { a.extend(["--impersonate".into(), "chrome".into()]); a.push("--rm-cache-dir".into()); }
        a.extend(["-o".into(), dir.join("%(title).180B [%(id)s].%(ext)s").to_string_lossy().to_string()]);
        a.extend(["--progress-template".into(), "download:DLP|%(progress.status)s|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s|%(progress.speed)s|%(progress.eta)s|%(info.format_id)s|%(progress.filename)s".into()]);
        a.extend(["--progress-template".into(), "postprocess:DLPP|%(progress.status)s|%(progress.postprocessor)s".into()]);
        a.extend(["--print".into(), "before_dl:DLPINFO|%(.{title,thumbnail,uploader,channel,playlist_title})j".into()]);
        a.extend(["--print".into(), "after_move:DLPFILE|%(filepath)s".into()]);
        let sponsor = x.get("sponsorblock").and_then(|v| v.as_str()).unwrap_or("off");
        let mut sponsor = if job.clip_start.is_some() && sponsor == "remove" { "mark" } else { sponsor };
        if job.kind == "audio" && job.container == "wav" && sponsor == "mark" { sponsor = "off"; }
        if ladder.contains("sponsorblock") { sponsor = "off"; }
        match sponsor {
            "mark" => a.extend(["--sponsorblock-mark".into(), "all".into()]),
            "remove" => a.extend(["--sponsorblock-remove".into(), "sponsor,selfpromo,interaction,intro,outro,preview,music_offtopic".into()]),
            _ => {}
        }
        if !job.subtitle_languages.is_empty() && !ladder.contains("subtitles") {
            a.extend(["--write-subs", "--write-auto-subs", "--sub-format", "srt/vtt/best", "--sub-langs"].map(String::from));
            a.push(job.subtitle_languages.join(","));
        }
        if job.kind == "audio" {
            let q = x.get("audio_quality").and_then(|v| v.as_str()).unwrap_or("best").trim_end_matches('k').to_string();
            let container = if ["mp3", "m4a", "opus", "flac", "wav"].contains(&job.container.as_str()) { job.container.clone() } else { "mp3".into() };
            let quality = if q == "best" || container == "flac" || container == "wav" { "0".to_string() } else { format!("{q}K") };
            a.extend(["-x".into(), "--audio-format".into(), container, "--audio-quality".into(), quality]);
        } else {
            a.extend(["--merge-output-format".into(), job.container.clone()]);
            a.extend([if ladder.contains("convert") { "--recode-video" } else { "--remux-video" }.into(), job.container.clone()]);
            if x.get("embed_subtitles").and_then(|v| v.as_bool()).unwrap_or(false) && !job.subtitle_languages.is_empty() && !ladder.contains("subtitles") { a.push("--embed-subs".into()); }
        }
        if job.embed_metadata || sponsor == "mark" { a.push("--embed-metadata".into()); if sponsor == "mark" { a.push("--embed-chapters".into()); } }
        if x.get("embed_thumbnail").and_then(|v| v.as_bool()).unwrap_or(false) && !["webm", "wav"].contains(&job.container.as_str()) && !ladder.contains("thumbnail") { a.push("--embed-thumbnail".into()); }
        if x.get("split_chapters").and_then(|v| v.as_bool()).unwrap_or(false) && job.clip_start.is_none() {
            a.extend(["--split-chapters".into(), "-o".into(), format!("chapter:{}", dir.join("chapters").join("%(section_number)03d %(section_title).100B.%(ext)s").to_string_lossy())]);
        }
        if let (Some(s), Some(e)) = (job.clip_start, job.clip_end) {
            a.extend(["--download-sections".into(), format!("*{s:.3}-{e:.3}"), "--force-keyframes-at-cuts".into()]);
        }
        a
    }

    fn download(&self, job: &Job) -> Result<(), String> {
        let flag = job.cancel.clone();
        let ytdlp = self.tool("yt-dlp").ok_or("yt-dlp is missing. Reinstall DropDL.")?;
        if self.tool("ffmpeg").is_none() { return Err("FFmpeg is missing. Reinstall DropDL to enable video merging and audio conversion.".into()); }
        let dir = PathBuf::from(&job.directory);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        self.jobs.update(&job.id, Some(&flag), |j| { j.status = "starting".into(); j.phase = if j.attempt > 1 { "resuming".into() } else { "connecting".into() }; });
        let mut ladder: HashSet<&str> = HashSet::new();
        let mut info: Map<String, Value> = Map::new();
        let result = loop {
            // An FFmpeg step that failed can leave an empty file that yt-dlp would treat as finished.
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for e in entries.flatten() { if e.metadata().map(|m| m.len() == 0).unwrap_or(false) { let _ = std::fs::remove_file(e.path()); } }
            }
            let args = self.download_args(job, &dir, &ladder);
            match self.run_ytdlp(job, &ytdlp, &args, &mut info) {
                Ok(file) => break file,
                Err(_) if flag.load(Ordering::SeqCst) => return Err("cancelled".into()),
                Err(error) => {
                    let text = error.to_lowercase();
                    let step = if text.contains("requested format is not available") && !ladder.contains("format") { Some("format") }
                        else if (text.contains("conversion failed") || text.contains("postprocessing")) && !ladder.contains("convert") && job.kind == "video" { Some("convert") }
                        else if text.contains("thumbnail") && !ladder.contains("thumbnail") { Some("thumbnail") }
                        else if text.contains("sponsorblock") && !ladder.contains("sponsorblock") { Some("sponsorblock") }
                        else if text.contains("subtitle") && !ladder.contains("subtitles") { Some("subtitles") }
                        else if (text.contains("http error 403") || text.contains("forbidden")) && !ladder.contains("forbidden") { Some("forbidden") }
                        else { None };
                    match step {
                        Some(s) => {
                            ladder.insert(s);
                            self.jobs.update(&job.id, Some(&flag), |j| { j.status = "starting".into(); j.phase = format!("fallback_{s}"); j.speed = None; j.eta = None; });
                        }
                        None => {
                            // Network trouble: automatic retries with growing waits, continuing the partial file.
                            let retries = self.jobs.get(&job.id).map(|j| j.auto_retries).unwrap_or(0);
                            let max = job.network.get("max_auto_retries").and_then(|v| v.as_i64()).unwrap_or(4);
                            if classify(Some(&error)) == Some("network") && retries < max {
                                let wait = (5.0 * 2f64.powi(retries as i32)).min(120.0);
                                self.jobs.update(&job.id, Some(&flag), |j| { j.status = "queued".into(); j.phase = "retrying".into(); j.auto_retries += 1; j.retry_at = now() + wait; j.error = Some(error.clone()); });
                                return Ok(());
                            }
                            return Err(error);
                        }
                    }
                }
            }
        };
        if flag.load(Ordering::SeqCst) { return Err("cancelled".into()); }
        let file = result.or_else(|| newest_media(&dir)).ok_or("The download completed but no output file was found.")?;
        if job.purpose == "preview" {
            let preview = self.preview_copy(job, &file)?;
            self.jobs.update(&job.id, Some(&flag), |j| { j.status = "completed".into(); j.phase = "completed".into(); j.percent = 100.0; j.filename = Some(file.to_string_lossy().into()); j.preview_filename = Some(preview.to_string_lossy().into()); j.eta = Some(0); });
            return Ok(());
        }
        let final_path = self.publish(job, &file, &dir, &info)?;
        self.complete(job, &final_path);
        Ok(())
    }

    fn run_ytdlp(&self, job: &Job, ytdlp: &Path, args: &[String], info: &mut Map<String, Value>) -> Result<Option<PathBuf>, String> {
        let flag = job.cancel.clone();
        let mut child = command(ytdlp).args(args).arg("--").arg(&job.url).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
        self.pids.lock().insert(job.id.clone(), child.id());
        let stderr = child.stderr.take().unwrap();
        let errors = Arc::new(Mutex::new(String::new()));
        let sink = errors.clone();
        let reader = std::thread::spawn(move || {
            for line in tools::lossy_lines(BufReader::new(stderr)) {
                let mut s = sink.lock();
                if s.len() < 20000 { s.push_str(&line); s.push('\n'); }
            }
        });
        let mut parts: HashMap<String, (f64, f64)> = HashMap::new();
        let mut final_file: Option<PathBuf> = None;
        let mut last_bytes = (0f64, now());
        let stall = job.network.get("stall_timeout").and_then(|v| v.as_i64()).unwrap_or(90);
        let stdout = child.stdout.take().unwrap();
        for line in tools::lossy_lines(BufReader::new(stdout)) {
            if flag.load(Ordering::SeqCst) { kill_tree(child.id()); break; }
            if let Some(rest) = line.strip_prefix("DLP|") {
                let f: Vec<&str> = rest.splitn(8, '|').collect();
                if f.len() < 8 { continue; }
                let num = |s: &str| s.parse::<f64>().ok();
                let (status, done, total) = (f[0], num(f[1]).unwrap_or(0.0), num(f[2]).or(num(f[3])).unwrap_or(0.0));
                let pieces = f[6].matches('+').count() + 1;
                parts.insert(f[7].to_string(), (if status == "finished" { done.max(total) } else { done }, if status == "finished" { done.max(total) } else { total }));
                let sum_done: f64 = parts.values().map(|p| p.0).sum();
                let mut grand: f64 = parts.values().map(|p| p.1).sum();
                if parts.len() < pieces && !parts.is_empty() { grand = grand / parts.len() as f64 * pieces as f64; }
                let percent = if grand > 0.0 { (sum_done / grand * 100.0).min(100.0) } else { 0.0 };
                let speed = num(f[4]);
                let eta = speed.filter(|s| *s > 0.0).map(|s| ((grand - sum_done).max(0.0) / s) as i64).or(num(f[5]).map(|v| v as i64));
                if sum_done > last_bytes.0 { last_bytes = (sum_done, now()); }
                else if stall > 0 && now() - last_bytes.1 > stall as f64 && status == "downloading" {
                    kill_tree(child.id());
                    let _ = child.wait();
                    return Err("Download stalled: no data received. It will retry automatically (connection timeout).".into());
                }
                if status == "finished" && parts.len() >= pieces {
                    self.jobs.update(&job.id, Some(&flag), |j| { j.status = "processing".into(); j.phase = "processing".into(); j.percent = 100.0; j.speed = None; j.eta = None; });
                } else {
                    self.jobs.update(&job.id, Some(&flag), |j| {
                        j.status = "downloading".into(); j.phase = "downloading".into();
                        j.percent = (percent.max(j.percent) * 100.0).round() / 100.0;     // never jumps backwards
                        j.downloaded_bytes = Some(sum_done as i64); j.total_bytes = if grand > 0.0 { Some(grand as i64) } else { None };
                        j.speed = speed; j.eta = eta;
                    });
                }
            } else if let Some(rest) = line.strip_prefix("DLPP|") {
                let mut f = rest.splitn(2, '|');
                if f.next() == Some("started") {
                    let name = f.next().unwrap_or("").to_lowercase();
                    let phase = if name.contains("merger") { "merging" } else if name.contains("extractaudio") { "converting" } else if name.contains("remux") || name.contains("convertor") { "remuxing" }
                        else if name.contains("sponsorblock") || name.contains("modifychapters") { "sponsorblock" } else if name.contains("thumbnail") { "thumbnail" }
                        else if name.contains("subtitle") { "subtitles" } else if name.contains("metadata") { "metadata" } else { "processing" };
                    self.jobs.update(&job.id, Some(&flag), |j| { j.status = "processing".into(); j.phase = phase.into(); j.speed = None; j.eta = None; });
                }
            } else if let Some(rest) = line.strip_prefix("DLPINFO|") {
                if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(rest) {
                    let title = m.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let thumb = m.get("thumbnail").and_then(|v| v.as_str()).map(String::from);
                    info.extend(m);
                    if !title.is_empty() { self.jobs.update(&job.id, Some(&flag), |j| { j.title = title.clone(); if thumb.is_some() { j.thumbnail = thumb.clone(); } }); }
                }
            } else if let Some(rest) = line.strip_prefix("DLPFILE|") {
                let p = PathBuf::from(rest.trim());
                if p.is_file() { final_file = Some(p); }
            }
        }
        let status = child.wait().map_err(|e| e.to_string())?;
        let _ = reader.join();
        if flag.load(Ordering::SeqCst) { return Err("cancelled".into()); }
        if !status.success() {
            let text = errors.lock().clone();
            let line = text.lines().rev().find(|l| l.contains("ERROR")).map(|l| l.replace("ERROR: ", "")).unwrap_or_else(|| text.lines().last().unwrap_or("yt-dlp stopped unexpectedly.").to_string());
            return Err(line.chars().take(2000).collect());
        }
        Ok(final_file)
    }

    /// Move the finished file into the download folder using the chosen folder and name rules.
    fn publish(&self, job: &Job, file: &Path, work: &Path, info: &Map<String, Value>) -> Result<PathBuf, String> {
        let Some(destination) = job.destination.clone() else { return Ok(file.to_path_buf()) };
        let mut destination = PathBuf::from(destination);
        let date = chrono_date(job.created_at);
        let s = |k: &str| info.get(k).and_then(|v| v.as_str()).filter(|v| !v.is_empty()).map(String::from);
        let folder = job.organization.get("folder_rule").and_then(|v| v.as_str()).unwrap_or("none");
        let label = match folder {
            "creator" => Some(s("uploader").or(s("channel")).unwrap_or_else(|| "Unknown creator".into())),
            "playlist" => Some(if job.collection.is_empty() { s("playlist_title").unwrap_or_else(|| "Unsorted".into()) } else { job.collection.clone() }),
            "date" => Some(date.clone()),
            "media_type" => Some(if job.kind == "audio" { "Audio".into() } else { "Video".into() }),
            _ => None,
        };
        if let Some(l) = label { destination = destination.join(component(&l, "Unknown")); }
        let stem_of = |p: &Path| p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let mut stem: String = stem_of(file).chars().take(160).collect();
        let name_rule = job.organization.get("name_rule").and_then(|v| v.as_str()).unwrap_or("original");
        if name_rule == "title" || name_rule == "date_title" {
            stem = component(if job.title.is_empty() { &stem } else { &job.title }, "Media");
            if name_rule == "date_title" { stem = format!("{date} {stem}"); }
        }
        std::fs::create_dir_all(&destination).map_err(|e| e.to_string())?;
        let ext = file.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        let mut copy = 0;
        let target = loop {
            let suffix = if copy > 0 { format!(" (+{copy})") } else { String::new() };
            let candidate = destination.join(format!("{stem}{suffix}{ext}"));
            if std::fs::OpenOptions::new().write(true).create_new(true).open(&candidate).is_ok() { break candidate; }
            copy += 1;
            if copy > 100000 { return Err("Too many copies with this filename.".into()); }
        };
        move_file(file, &target)?;
        if copy > 0 { let t = format!("{} (+{copy})", if job.title.is_empty() { stem.clone() } else { job.title.clone() }); self.jobs.update(&job.id, Some(&job.cancel), |j| j.title = t); }
        // subtitles and chapter files travel with the download
        let base = stem_of(file);
        if let Ok(entries) = std::fs::read_dir(work) {
            for e in entries.flatten() {
                let p = e.path();
                let ext = p.extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
                if p.is_file() && ["srt", "vtt", "ass", "lrc"].contains(&ext.as_str()) {
                    let name = p.file_name().unwrap().to_string_lossy().to_string();
                    let suffix = name.strip_prefix(&base).map(String::from).unwrap_or(format!(".{name}"));
                    let _ = move_file(&p, &target.with_file_name(format!("{}{}", stem_of(&target), suffix)));
                }
            }
        }
        let chapters = work.join("chapters");
        if chapters.is_dir() {
            let folder = target.with_file_name(format!("{} - chapters", stem_of(&target)));
            let _ = std::fs::create_dir_all(&folder);
            if let Ok(entries) = std::fs::read_dir(&chapters) { for e in entries.flatten() { let _ = move_file(&e.path(), &folder.join(e.file_name())); } }
            let _ = std::fs::remove_dir_all(&chapters);
        }
        Ok(target)
    }

    fn complete(&self, job: &Job, path: &Path) {
        let size = std::fs::metadata(path).map(|m| m.len() as i64).ok();
        let done = self.jobs.update(&job.id, Some(&job.cancel), |j| {
            j.status = "completed".into(); j.phase = "completed".into(); j.percent = 100.0; j.filename = Some(path.to_string_lossy().into());
            j.eta = Some(0); j.speed = None; j.error = None;
            if size.is_some() { j.total_bytes = size; j.downloaded_bytes = size; }
        });
        if let Some(j) = done {
            if j.purpose != "preview" && j.purpose != "conversion_sample" {
                let mut meta = Map::new();
                for (k, v) in [("purpose", json!(j.purpose)), ("job_id", json!(j.id)), ("container", json!(j.container)), ("quality", json!(j.quality)),
                    ("clip_start", json!(j.clip_start)), ("clip_end", json!(j.clip_end))] { meta.insert(k.into(), v); }
                let _ = self.library.add(path, &j.title, &j.kind, if j.site.is_empty() { "Local" } else { &j.site }, &j.url, true, meta, true);
            }
            let _ = std::fs::remove_dir_all(&j.directory);
        }
    }

    // ------------------------------------------------------------------ FFmpeg: clips, previews, conversions
    /// Run FFmpeg for a task with live progress (used by editor exports).
    pub fn run_ffmpeg(&self, job: &Job, args: Vec<String>, duration: f64) -> Result<(), String> { self.ffmpeg_progress(job, args, duration) }

    fn ffmpeg_progress(&self, job: &Job, args: Vec<String>, duration: f64) -> Result<(), String> {
        let ffmpeg = self.tool("ffmpeg").ok_or("FFmpeg is missing. Reinstall DropDL.")?;
        let flag = job.cancel.clone();
        let mut child = background_command(&ffmpeg).args(&args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
        self.pids.lock().insert(job.id.clone(), child.id());
        let stderr = child.stderr.take().unwrap();
        let errors = std::thread::spawn(move || { let mut s = String::new(); for l in tools::lossy_lines(BufReader::new(stderr)) { if s.len() < 8000 { s.push_str(&l); s.push('\n'); } } s });
        let began = now();
        for line in tools::lossy_lines(BufReader::new(child.stdout.take().unwrap())) {
            if flag.load(Ordering::SeqCst) { kill_tree(child.id()); break; }
            if let Some(v) = line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<f64>().ok()) {
                let done = v / 1e6;
                let percent = (done / duration.max(0.1) * 100.0).min(99.0);
                let elapsed = now() - began;
                self.jobs.update(&job.id, Some(&flag), |j| { j.percent = (percent * 10.0).round() / 10.0; j.eta = if done > 0.0 { Some(((duration - done).max(0.0) * elapsed / done) as i64) } else { None }; });
            }
        }
        let status = child.wait().map_err(|e| e.to_string())?;
        let log = errors.join().unwrap_or_default();
        if flag.load(Ordering::SeqCst) { return Err("cancelled".into()); }
        if !status.success() { return Err(format!("Conversion failed: {}", log.chars().rev().take(1500).collect::<String>().chars().rev().collect::<String>())); }
        Ok(())
    }

    fn preview_copy(&self, job: &Job, file: &Path) -> Result<PathBuf, String> {
        let meta = tools::probe(file, &self.root)?;
        let playable = matches!(meta["video_codec"].as_str(), Some("h264") | Some("vp8") | Some("vp9") | Some("av1") | None)
            && matches!(meta["audio_codec"].as_str(), Some("aac") | Some("mp3") | Some("opus") | Some("vorbis") | None);
        let proxy = job.conversion_options.get("proxy").and_then(|v| v.as_bool()).unwrap_or(false);
        if playable && !proxy { return Ok(file.to_path_buf()); }
        let target = PathBuf::from(&job.directory).join("preview.mp4");
        let height = if proxy { 540 } else { 1080 };
        self.jobs.update(&job.id, Some(&job.cancel), |j| { j.status = "processing".into(); j.phase = "preparing_preview".into(); j.percent = 0.0; });
        let args: Vec<String> = vec!["-nostdin".into(), "-y".into(), "-v".into(), "error".into(), "-i".into(), file.to_string_lossy().into(),
            "-map".into(), "0:v:0?".into(), "-map".into(), "0:a:0?".into(), "-vf".into(), format!("scale=-2:'trunc(min({height},ih)/2)*2'"),
            "-c:v".into(), "libx264".into(), "-preset".into(), "veryfast".into(), "-crf".into(), "23".into(), "-pix_fmt".into(), "yuv420p".into(),
            "-c:a".into(), "aac".into(), "-b:a".into(), "160k".into(), "-movflags".into(), "+faststart".into(),
            "-progress".into(), "pipe:1".into(), "-nostats".into(), target.to_string_lossy().into()];
        std::fs::create_dir_all(&job.directory).map_err(|e| e.to_string())?;
        self.ffmpeg_progress(job, args, meta["duration"].as_f64().unwrap_or(1.0))?;
        Ok(target)
    }

    /// Clips and previews of files already on this PC.
    fn local(&self, job: &Job) -> Result<(), String> {
        let source = PathBuf::from(job.source_filename.clone().unwrap_or_default());
        if !source.is_file() { return Err("The clip source is no longer available.".into()); }
        std::fs::create_dir_all(&job.directory).map_err(|e| e.to_string())?;
        if job.purpose == "preview" {
            let preview = self.preview_copy(job, &source)?;
            self.jobs.update(&job.id, Some(&job.cancel), |j| { j.status = "completed".into(); j.phase = "completed".into(); j.percent = 100.0; j.filename = Some(source.to_string_lossy().into()); j.preview_filename = Some(preview.to_string_lossy().into()); });
            return Ok(());
        }
        let (start, end) = (job.clip_start.unwrap_or(0.0), job.clip_end.unwrap_or(0.0));
        self.jobs.update(&job.id, Some(&job.cancel), |j| { j.status = "processing".into(); j.phase = "clipping".into(); j.percent = 0.0; });
        let stem = source.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let temp = PathBuf::from(&job.directory).join(format!("{} [clip {}-{}].{}", stem.chars().take(140).collect::<String>(), start as i64, end as i64, job.container));
        let mut args: Vec<String> = vec!["-nostdin".into(), "-y".into(), "-v".into(), "error".into(), "-ss".into(), format!("{start:.3}"), "-to".into(), format!("{end:.3}"),
            "-i".into(), source.to_string_lossy().into()];
        if job.kind == "audio" {
            let codec = match job.container.as_str() { "mp3" => "libmp3lame", "m4a" => "aac", "opus" => "libopus", "flac" => "flac", _ => "pcm_s16le" };
            args.extend(["-vn".into(), "-c:a".into(), codec.into()]);
        } else {
            let (v, a) = if job.container == "webm" { ("libvpx-vp9", "libopus") } else { ("libx264", "aac") };
            args.extend(["-map".into(), "0:v:0".into(), "-map".into(), "0:a:0?".into(), "-c:v".into(), v.into(), "-crf".into(), "20".into(), "-pix_fmt".into(), "yuv420p".into(), "-c:a".into(), a.into()]);
            if v == "libx264" { args.extend(["-preset".into(), "fast".into()]); }
        }
        args.extend(["-progress".into(), "pipe:1".into(), "-nostats".into(), temp.to_string_lossy().into()]);
        self.ffmpeg_progress(job, args, (end - start).max(0.1))?;
        let final_path = if job.destination.is_some() { self.publish(job, &temp, Path::new(&job.directory), &Map::new())? } else { temp };
        self.complete(job, &final_path);
        Ok(())
    }

    fn convert(&self, job: &Job) -> Result<(), String> {
        let source = PathBuf::from(job.source_filename.clone().unwrap_or_default());
        let meta = tools::probe(&source, &self.root)?;
        let o = &job.conversion_options;
        let preset_name = o.get("preset").and_then(|v| v.as_str()).unwrap_or("device");
        let preset = presets().get(preset_name).cloned().ok_or("Unknown conversion preset.")?;
        let f = |k: &str| o.get(k).and_then(|v| v.as_f64());
        let duration = meta["duration"].as_f64().unwrap_or(0.0);
        let (start, finish, sample) = (f("start").unwrap_or(0.0), f("finish"), o.get("sample").and_then(|v| v.as_bool()).unwrap_or(false));
        if start > 0.0 && start >= duration { return Err("Start is outside the source duration.".into()); }
        if let Some(fin) = finish { if fin <= start || fin > duration + 0.1 { return Err("Finish must be after start and within the source duration.".into()); } }
        let kind = preset["kind"].as_str().unwrap_or("video");
        if kind == "video" && meta["video_codec"].is_null() { return Err("This source has no video stream. Choose an audio preset.".into()); }
        if kind == "audio" && meta["audio_codec"].is_null() { return Err("This source has no audio stream.".into()); }
        std::fs::create_dir_all(&job.directory).map_err(|e| e.to_string())?;
        let temp = PathBuf::from(&job.directory).join(format!("converted.tmp.{}", job.container));
        let mut a: Vec<String> = vec!["-nostdin".into(), "-y".into(), "-v".into(), "error".into(), "-i".into(), source.to_string_lossy().into()];
        if start > 0.0 { a.extend(["-ss".into(), start.to_string()]); }
        let length = finish.unwrap_or(duration) - start;
        if sample { a.extend(["-t".into(), length.min(10.0).max(0.1).to_string()]); } else if finish.is_some() { a.extend(["-t".into(), length.to_string()]); }
        a.extend(["-map_metadata", "0", "-map_chapters", "0"].map(String::from));
        let codec = preset["codec"].as_str().unwrap_or("libx264");
        let has = |k: &str| o.get(k).map(|v| !(v.is_null() || v == &json!(false) || v == &json!(0))).unwrap_or(false);
        if codec == "copy" {
            if ["height", "fps", "rotate", "normalize", "target_mb", "crop"].iter().any(|k| has(k)) { return Err("Fast container changes cannot resize, rotate, normalize or target a file size.".into()); }
            a.extend(["-map", "0:v:0", "-map", "0:a?", "-map", "0:s?", "-c", "copy"].map(String::from));
        } else if kind == "audio" {
            a.extend(["-vn".into(), "-map".into(), "0:a:0".into(), "-c:a".into(), codec.into()]);
            if codec == "aac" || codec == "libmp3lame" { a.extend(["-b:a".into(), "192k".into()]); }
            if has("normalize") { a.extend(["-af".into(), "loudnorm=I=-16:TP=-1.5:LRA=11".into()]); }
        } else {
            let mut filters: Vec<String> = vec![];
            if let Some(c) = o.get("crop").filter(|c| c.is_object()) {
                let g = |k: &str| c[k].as_i64().unwrap_or(0);
                if g("x") + g("width") > meta["width"].as_i64().unwrap_or(0) || g("y") + g("height") > meta["height"].as_i64().unwrap_or(0) { return Err("Crop rectangle exceeds the source dimensions.".into()); }
                filters.push(format!("crop={}:{}:{}:{}", g("width"), g("height"), g("x"), g("y")));
            }
            match o.get("rotate").and_then(|v| v.as_i64()).unwrap_or(0) { 90 => filters.push("transpose=1".into()), 180 => { filters.push("hflip".into()); filters.push("vflip".into()); }, 270 => filters.push("transpose=2".into()), _ => {} }
            if let Some(h) = f("height").or(preset["height"].as_f64()) { filters.push(format!("scale=-2:'trunc(min({},ih)/2)*2'", h as i64)); }
            if !filters.is_empty() { a.extend(["-vf".into(), filters.join(",")]); }
            a.extend(["-map".into(), "0:v:0".into(), "-map".into(), "0:a:0?".into(), "-c:v".into(), codec.into()]);
            if codec == "prores_ks" { a.extend(["-profile:v", "2", "-pix_fmt", "yuv422p10le", "-c:a", "pcm_s24le"].map(String::from)); }
            else if codec == "dnxhd" { a.extend(["-profile:v", "dnxhr_hq", "-pix_fmt", "yuv422p", "-c:a", "pcm_s24le"].map(String::from)); }
            else {
                a.extend(["-pix_fmt".into(), "yuv420p".into(), "-c:a".into(), if preset["container"] == "webm" { "libopus" } else { "aac" }.into(), "-b:a".into(), "128k".into()]);
                if let Some(mb) = f("target_mb") {
                    let len = if sample { length.min(10.0) } else { length };
                    let rate = (mb * 1024.0 * 1024.0 * 8.0 / len.max(0.1) * 0.95 - 128000.0) as i64;
                    if rate < 50000 { return Err("Target size is too small for this duration.".into()); }
                    a.extend(["-b:v".into(), rate.to_string()]);
                } else { a.extend(["-crf".into(), preset["crf"].as_i64().unwrap_or(22).to_string()]); }
                if codec == "libx264" { a.extend(["-preset".into(), "fast".into()]); } else if f("target_mb").is_none() { a.extend(["-b:v".into(), "0".into()]); }
            }
            if let Some(fps) = f("fps") { a.extend(["-r".into(), fps.to_string()]); }
            if has("normalize") { a.extend(["-af".into(), "loudnorm=I=-16:TP=-1.5:LRA=11".into()]); }
        }
        if ["mp4", "m4a", "mov"].contains(&job.container.as_str()) { a.extend(["-movflags".into(), "+faststart".into()]); }
        a.extend(["-threads", "2", "-progress", "pipe:1", "-nostats"].map(String::from));
        a.push(temp.to_string_lossy().into());
        self.jobs.update(&job.id, Some(&job.cancel), |j| { j.status = "converting".into(); j.percent = 0.0; j.eta = None; j.error = None; });
        let result = self.ffmpeg_progress(job, a, if sample { length.min(10.0) } else { length });
        if let Err(e) = result { let _ = std::fs::remove_file(&temp); return Err(e); }
        let destination = PathBuf::from(job.destination.clone().unwrap_or(job.directory.clone()));
        std::fs::create_dir_all(&destination).map_err(|e| e.to_string())?;
        let stem: String = source.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default().chars().take(130).collect();
        let tag = if sample { "sample" } else { "converted" };
        let final_path = destination.join(format!("{stem} [{} {tag}].{}", &job.id[..8], job.container));
        if final_path.exists() { return Err("Output path already exists; the original is preserved.".into()); }
        move_file(&temp, &final_path)?;
        if sample {
            let preview = self.preview_copy(job, &final_path).unwrap_or(final_path.clone());
            self.jobs.update(&job.id, Some(&job.cancel), |j| { j.status = "completed".into(); j.percent = 100.0; j.eta = Some(0); j.filename = Some(final_path.to_string_lossy().into()); j.preview_filename = Some(preview.to_string_lossy().into()); });
        } else { self.complete(job, &final_path); }
        Ok(())
    }

    // ------------------------------------------------------------------ engine update (yt-dlp -U)
    /// yt-dlp's version, read once (starting the program takes a moment) and again after an update.
    pub fn engine_version(&self) -> Option<String> { self.version.lock().clone() }
    pub fn refresh_version(&self) {
        let found = self.tool("yt-dlp").and_then(|y| command(&y).arg("--version").stdout(Stdio::piped()).stderr(Stdio::null()).output().ok())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|v| !v.is_empty());
        *self.version.lock() = found;
    }
    pub fn update_engine(self: &Arc<Self>) {
        {
            let mut s = self.engine_update.lock();
            if s.get("checking").and_then(|v| v.as_bool()).unwrap_or(false) { return; }
            s.insert("checking".into(), json!(true));
        }
        let me = self.clone();
        std::thread::spawn(move || {
            let result = me.tool("yt-dlp").map(|y| command(&y).arg("-U").stdout(Stdio::piped()).stderr(Stdio::piped()).output());
            me.refresh_version();
            let mut s = me.engine_update.lock();
            s.insert("checking".into(), json!(false));
            s.insert("last_check".into(), json!(now()));
            match result {
                Some(Ok(out)) => {
                    let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
                    s.insert("message".into(), json!(text.lines().last().unwrap_or("").trim()));
                    s.insert("error".into(), if out.status.success() { Value::Null } else { json!(text.lines().last().unwrap_or("Update failed")) });
                }
                _ => { s.insert("error".into(), json!("yt-dlp is missing.")); }
            }
        });
    }
}

pub fn presets() -> Map<String, Value> {
    let v = json!({
        "device": {"label": "Universal MP4", "ar": "MP4 متوافق", "container": "mp4", "kind": "video", "codec": "libx264", "crf": 22},
        "compact": {"label": "Small mobile video", "ar": "فيديو صغير للهاتف", "container": "mp4", "kind": "video", "codec": "libx264", "crf": 28, "height": 720},
        "quality": {"label": "High quality video", "ar": "فيديو عالي الجودة", "container": "mp4", "kind": "video", "codec": "libx264", "crf": 18},
        "webm": {"label": "WebM / VP9", "ar": "WebM / VP9", "container": "webm", "kind": "video", "codec": "libvpx-vp9", "crf": 32},
        "mp3": {"label": "MP3 audio", "ar": "صوت MP3", "container": "mp3", "kind": "audio", "codec": "libmp3lame"},
        "m4a": {"label": "AAC / M4A audio", "ar": "صوت AAC / M4A", "container": "m4a", "kind": "audio", "codec": "aac"},
        "wav": {"label": "WAV for editing", "ar": "WAV للمونتاج", "container": "wav", "kind": "audio", "codec": "pcm_s24le"},
        "flac": {"label": "Lossless FLAC", "ar": "FLAC دون فقد", "container": "flac", "kind": "audio", "codec": "flac"},
        "prores": {"label": "ProRes 422 editing", "ar": "ProRes 422 للمونتاج", "container": "mov", "kind": "video", "codec": "prores_ks"},
        "dnxhr": {"label": "DNxHR HQ editing", "ar": "DNxHR HQ للمونتاج", "container": "mov", "kind": "video", "codec": "dnxhd"},
        "remux": {"label": "Fast container change", "ar": "تغيير الحاوية بسرعة", "container": "mkv", "kind": "video", "codec": "copy"},
    });
    v.as_object().cloned().unwrap()
}

pub fn component(value: &str, fallback: &str) -> String {
    let re = Regex::new(r#"[\x00-\x1f<>:"/\\|?*]"#).unwrap();
    let text: String = re.replace_all(value, "_").trim_matches(|c| c == ' ' || c == '.').chars().take(100).collect();
    let text = text.trim_end_matches(|c| c == ' ' || c == '.').to_string();
    let text = if text.is_empty() || text == "." || text == ".." { fallback.to_string() } else { text };
    let reserved = Regex::new(r"(?i)^(CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])(\..*)?$").unwrap();
    if reserved.is_match(&text) { format!("_{text}") } else { text }
}

fn chrono_date(t: f64) -> String {
    // Days since 1970 → civil date (UTC), enough for folder names.
    let days = (t / 86400.0).floor() as i64;
    let (z, era) = { let z = days + 719468; (z, if z >= 0 { z } else { z - 146096 } / 146097) };
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn move_file(from: &Path, to: &Path) -> Result<(), String> {
    if std::fs::rename(from, to).is_ok() { return Ok(()); }
    std::fs::copy(from, to).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(from);
    Ok(())
}

fn newest_media(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().map(|e| MEDIA_EXT.contains(&e.to_string_lossy().to_lowercase().as_str())).unwrap_or(false))
        .max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
}
