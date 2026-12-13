use crate::config::{AudioProfile, DownloadMode, enriched_path_env};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChapterInfo {
    pub title: String,
    pub start_time: f64,
    pub end_time: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PreviewStreamKind {
    Direct,
    Hls,
}

#[derive(Debug, Clone)]
pub struct PreviewStreamSource {
    pub url: String,
    pub headers: HashMap<String, String>,
    pub mime_type: String,
    pub kind: PreviewStreamKind,
}

#[derive(Debug, Clone, Default)]
pub struct PreviewCandidateSet {
    pub video: Vec<PreviewStreamSource>,
    pub audio: Vec<PreviewStreamSource>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaInfo {
    pub url: String,
    pub title: String,
    pub uploader: Option<String>,
    pub duration: Option<f64>,
    pub thumbnail: Option<String>,
    pub extractor: Option<String>,
    pub youtube_id: Option<String>,
    pub playable_in_embed: Option<bool>,
    pub is_live: bool,
    pub chapters: Vec<ChapterInfo>,
    pub preview_video_url: Option<String>,
    pub preview_video_kind: Option<PreviewStreamKind>,
    pub preview_audio_url: Option<String>,
    pub preview_audio_kind: Option<PreviewStreamKind>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CropRequest {
    pub enabled: bool,
    pub start: Option<String>,
    pub end: Option<String>,
    #[serde(default = "default_exact_cut")]
    pub exact_cut: bool,
}

fn default_exact_cut() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct DownloadRequest {
    pub url: String,
    pub mode: DownloadMode,
    #[serde(default)]
    pub audio_profile: AudioProfile,
    pub output_dir: String,
    pub crop: Option<CropRequest>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProgressUpdate {
    pub percent: Option<f64>,
    pub speed: Option<String>,
    pub eta: Option<String>,
    pub stage: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedCrop {
    pub section_arg: String,
    pub filename_tag: String,
    pub start_secs: f64,
    pub end_secs: Option<f64>,
    pub exact_cut: bool,
}

/// Parses a user-supplied timestamp string (`SS`, `MM:SS`, `HH:MM:SS`, optional decimals) into seconds.
pub fn parse_timestamp(raw: &str) -> Result<f64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Timestamp is empty.".into());
    }

    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() > 3 {
        return Err(format!("Invalid timestamp '{trimmed}': expected HH:MM:SS, MM:SS, or seconds."));
    }

    let mut total = 0.0_f64;
    for (idx, part) in parts.iter().enumerate() {
        if part.trim().is_empty() {
            return Err(format!("Invalid timestamp '{trimmed}'."));
        }
        let val: f64 = part
            .trim()
            .parse()
            .map_err(|_| format!("Invalid number '{part}' in timestamp '{trimmed}'."))?;
        if !val.is_finite() || val < 0.0 {
            return Err(format!("Timestamp '{trimmed}' must be non-negative."));
        }
        if idx > 0 && val >= 60.0 {
            return Err(format!(
                "Invalid timestamp '{trimmed}': minutes/seconds segment must be < 60."
            ));
        }
        total = total * 60.0 + val;
    }

    Ok(total)
}

/// Formats seconds into `HH:MM:SS` (or `HH:MM:SS.d` if fractional) for yt-dlp `--download-sections`.
pub fn format_ytdlp_timestamp(secs: f64) -> String {
    let clamped = secs.max(0.0);
    let rounded_tenths = (clamped * 10.0).round() as u64;
    let tenths = rounded_tenths % 10;
    let total_secs = rounded_tenths / 10;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    if tenths == 0 {
        format!("{hours:02}:{mins:02}:{s:02}")
    } else {
        format!("{hours:02}:{mins:02}:{s:02}.{tenths}")
    }
}

/// Formats seconds into a Windows-safe filename fragment like `01m15s` or `1h02m03s`.
pub fn format_filename_timestamp(secs: f64) -> String {
    let total_secs = secs.max(0.0).round() as u64;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    if hours > 0 {
        format!("{hours}h{mins:02}m{s:02}s")
    } else {
        format!("{mins:02}m{s:02}s")
    }
}

/// Validates and normalizes a crop range into a yt-dlp `--download-sections` specification.
pub fn normalize_crop(crop: &CropRequest) -> Result<Option<NormalizedCrop>, String> {
    if !crop.enabled {
        return Ok(None);
    }

    let start_str = crop.start.as_deref().unwrap_or("").trim();
    let end_str = crop.end.as_deref().unwrap_or("").trim();

    if start_str.is_empty() && end_str.is_empty() {
        return Ok(None);
    }

    let start_secs = if start_str.is_empty() {
        0.0
    } else {
        parse_timestamp(start_str)?
    };

    let end_secs = if end_str.is_empty() || end_str.eq_ignore_ascii_case("inf") || end_str.eq_ignore_ascii_case("end") {
        None
    } else {
        Some(parse_timestamp(end_str)?)
    };

    if let Some(end) = end_secs
        && end <= start_secs
    {
        return Err(format!(
            "End timestamp ({}) must be greater than start timestamp ({}).",
            format_ytdlp_timestamp(end),
            format_ytdlp_timestamp(start_secs)
        ));
    }

    let start_fmt = format_ytdlp_timestamp(start_secs);
    let end_fmt = match end_secs {
        Some(e) => format_ytdlp_timestamp(e),
        None => "inf".to_string(),
    };

    let start_tag = format_filename_timestamp(start_secs);
    let end_tag = match end_secs {
        Some(e) => format_filename_timestamp(e),
        None => "end".to_string(),
    };

    Ok(Some(NormalizedCrop {
        section_arg: format!("*{start_fmt}-{end_fmt}"),
        filename_tag: format!("{start_tag}-{end_tag}"),
        start_secs,
        end_secs,
        exact_cut: crop.exact_cut,
    }))
}

/// Builds the exact yt-dlp CLI arguments matching `youtube_download.ps1` plus optional cropping.
pub fn build_download_args(
    req: &DownloadRequest,
    normalized_crop: Option<&NormalizedCrop>,
) -> Vec<String> {
    let mut args = vec!["--newline".to_string(), "--progress".to_string()];

    if !req.output_dir.trim().is_empty() {
        args.push("-P".into());
        args.push(req.output_dir.clone());
    }

    match req.mode {
        DownloadMode::Audio => match req.audio_profile {
            AudioProfile::Quality => {
                args.extend([
                    "-f".into(),
                    "ba[ext=flac]/ba[acodec=flac]/ba[ext=wav]/ba[acodec=alac]/ba[acodec^=opus]/ba[ext=opus]/ba[ext=m4a]/ba[acodec^=mp4a]/ba[acodec=aac]/ba[ext=mp3]/ba[acodec=mp3]/ba/b".into(),
                    "-x".into(),
                    "--audio-format".into(),
                    "flac>flac/wav>flac/alac>flac/aiff>flac/opus>opus/webm>opus/weba>opus/m4a>m4a/aac>m4a/mp4>m4a/mp3".into(),
                    "--audio-quality".into(),
                    "0".into(),
                    "--embed-thumbnail".into(),
                    "--embed-metadata".into(),
                ]);
            }
            AudioProfile::Compatibility => {
                args.extend([
                    "-x".into(),
                    "--audio-format".into(),
                    "mp3".into(),
                    "--audio-quality".into(),
                    "0".into(),
                    "--embed-thumbnail".into(),
                    "--embed-metadata".into(),
                ]);
            }
        },
        DownloadMode::Video => {
            args.extend([
                "--audio-quality".into(),
                "0".into(),
                "--remux-video".into(),
                "mp4".into(),
                "--embed-thumbnail".into(),
            ]);
        }
    }

    if let Some(crop) = normalized_crop {
        args.push("--no-playlist".into());
        args.push("--download-sections".into());
        args.push(crop.section_arg.clone());
        if crop.exact_cut {
            args.push("--force-keyframes-at-cuts".into());
        }
        args.push("-o".into());
        args.push(format!("%(title)s [%(id)s] [{}].%(ext)s", crop.filename_tag));
    }

    args.push("--".into());
    args.push(req.url.trim().to_string());
    args
}

/// Extracts a YouTube 11-character video ID from common YouTube URL formats if present.
pub fn extract_youtube_id(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.contains("youtube.com") || lower.contains("youtu.be")) {
        return None;
    }

    for marker in ["youtu.be/", "/shorts/", "/embed/", "/live/", "?v=", "&v="] {
        if let Some(idx) = lower.find(marker) {
            let rest = &trimmed[idx + marker.len()..];
            let id: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            if id.len() == 11 {
                return Some(id);
            }
        }
    }

    None
}

/// Returns ranked browser-playable preview stream candidates split into Video and Audio lists
/// from `yt-dlp --dump-json` output.
///
/// Video candidates prefer direct progressive A/V first (non-TVHTML5 before TVHTML5), then HLS
/// master manifests (`manifest_url`) / HLS video playlists so embed-blocked YouTube videos (where
/// TVHTML5 progressive MP4 returns 403) still play full video+audio via HLS.
/// Audio candidates prefer direct audio streams (non-TVHTML5 before TVHTML5), then HLS audio.
fn pick_preview_candidates(json: &serde_json::Value) -> PreviewCandidateSet {
    let top_headers = extract_headers(json.get("http_headers"));
    let mut result = PreviewCandidateSet::default();

    let push_unique = |list: &mut Vec<PreviewStreamSource>, src: PreviewStreamSource| {
        if !list.iter().any(|c| c.url == src.url && c.kind == src.kind) {
            list.push(src);
        }
    };

    if let Some(formats) = json.get("formats").and_then(|v| v.as_array()) {
        // Direct progressive A/V and direct audio-only (non-TVHTML5 preferred over TVHTML5).
        let mut best_av_preferred: Option<(i64, PreviewStreamSource)> = None;
        let mut best_av_tv: Option<(i64, PreviewStreamSource)> = None;
        let mut best_audio_preferred: Option<(i64, PreviewStreamSource)> = None;
        let mut best_audio_tv: Option<(i64, PreviewStreamSource)> = None;

        // HLS fallbacks (critical for YouTube videos where TVHTML5 direct URLs return HTTP 403,
        // and for HLS-only platforms like Twitch/Vimeo/X).
        let mut best_hls_master: Option<PreviewStreamSource> = None;
        let mut best_hls_video_variant: Option<(i64, PreviewStreamSource)> = None;
        let mut best_hls_audio: Option<(i64, PreviewStreamSource)> = None;

        for fmt in formats {
            let Some(url) = fmt.get("url").and_then(|v| v.as_str()) else {
                continue;
            };
            let protocol = fmt
                .get("protocol")
                .and_then(|v| v.as_str())
                .unwrap_or("https");
            let ext = fmt.get("ext").and_then(|v| v.as_str()).unwrap_or("");
            if ext == "mhtml" || protocol == "mhtml" {
                continue;
            }

            let vcodec = fmt.get("vcodec").and_then(|v| v.as_str()).unwrap_or("none");
            let acodec = fmt.get("acodec").and_then(|v| v.as_str()).unwrap_or("none");
            let height = fmt.get("height").and_then(|v| v.as_i64()).unwrap_or(0);
            let abr = fmt.get("abr").and_then(|v| v.as_f64()).unwrap_or(0.0) as i64;
            let tbr = fmt.get("tbr").and_then(|v| v.as_f64()).unwrap_or(0.0) as i64;
            let format_id = fmt.get("format_id").and_then(|v| v.as_str()).unwrap_or("");

            let mut headers = top_headers.clone();
            for (k, v) in extract_headers(fmt.get("http_headers")) {
                headers.insert(k, v);
            }

            let has_video = !vcodec.is_empty() && vcodec != "none";
            let has_audio = !acodec.is_empty() && acodec != "none";
            let is_hls = protocol.contains("m3u8") || url.contains(".m3u8");

            if is_hls {
                if has_video {
                    // Master HLS manifest links both video variants AND audio tracks together.
                    if best_hls_master.is_none()
                        && let Some(m_url) = fmt
                            .get("manifest_url")
                            .and_then(|v| v.as_str())
                            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
                    {
                        best_hls_master = Some(PreviewStreamSource {
                            url: m_url.to_string(),
                            headers: headers.clone(),
                            mime_type: "application/vnd.apple.mpegurl".to_string(),
                            kind: PreviewStreamKind::Hls,
                        });
                    }

                    // Fallback single HLS video playlist (useful on sites without manifest_url).
                    if url.starts_with("http://") || url.starts_with("https://") {
                        let mut score: i64 = if vcodec.starts_with("avc1") { 1000 } else { 300 };
                        if has_audio {
                            score += 500;
                        }
                        if (360..=720).contains(&height) {
                            score += height;
                        } else if height > 720 {
                            score += 720 - ((height - 720) / 4);
                        } else {
                            score += height;
                        }
                        if best_hls_video_variant
                            .as_ref()
                            .is_none_or(|(best_s, _)| score > *best_s)
                        {
                            best_hls_video_variant = Some((
                                score,
                                PreviewStreamSource {
                                    url: url.to_string(),
                                    headers,
                                    mime_type: "application/vnd.apple.mpegurl".to_string(),
                                    kind: PreviewStreamKind::Hls,
                                },
                            ));
                        }
                    }
                } else if height == 0 && (url.starts_with("http://") || url.starts_with("https://"))
                {
                    // HLS audio-only media playlist (e.g. YouTube itags 234 / 233).
                    let mut score = abr.max(tbr);
                    if format_id == "234" {
                        score += 500;
                    } else if has_audio {
                        score += 100;
                    }
                    if best_hls_audio
                        .as_ref()
                        .is_none_or(|(best_s, _)| score > *best_s)
                    {
                        best_hls_audio = Some((
                            score,
                            PreviewStreamSource {
                                url: url.to_string(),
                                headers,
                                mime_type: "application/vnd.apple.mpegurl".to_string(),
                                kind: PreviewStreamKind::Hls,
                            },
                        ));
                    }
                }
                continue;
            }

            if protocol != "https" && protocol != "http" {
                continue;
            }
            if url.contains(".mpd") {
                continue;
            }

            let is_tv_client = url.contains("c=TVHTML5");

            if has_video && has_audio && matches!(ext, "mp4" | "webm") {
                let mut score: i64 = if ext == "mp4" { 1000 } else { 500 };
                if (360..=720).contains(&height) {
                    score += height;
                } else if height > 720 {
                    score += 720 - ((height - 720) / 4);
                } else {
                    score += height;
                }
                let mime_type = if ext == "webm" {
                    "video/webm".to_string()
                } else {
                    "video/mp4".to_string()
                };
                let slot = if is_tv_client {
                    &mut best_av_tv
                } else {
                    &mut best_av_preferred
                };
                if slot.as_ref().is_none_or(|(best_s, _)| score > *best_s) {
                    *slot = Some((
                        score,
                        PreviewStreamSource {
                            url: url.to_string(),
                            headers,
                            mime_type,
                            kind: PreviewStreamKind::Direct,
                        },
                    ));
                }
            } else if !has_video
                && has_audio
                && matches!(ext, "m4a" | "mp4" | "mp3" | "webm" | "ogg" | "opus")
            {
                let mut score = abr;
                if ext == "m4a" || ext == "mp3" {
                    score += 200;
                }
                let mime_type = match ext {
                    "mp3" => "audio/mpeg",
                    "webm" => "audio/webm",
                    "ogg" | "opus" => "audio/ogg",
                    _ => "audio/mp4",
                }
                .to_string();
                let slot = if is_tv_client {
                    &mut best_audio_tv
                } else {
                    &mut best_audio_preferred
                };
                if slot.as_ref().is_none_or(|(best_s, _)| score > *best_s) {
                    *slot = Some((
                        score,
                        PreviewStreamSource {
                            url: url.to_string(),
                            headers,
                            mime_type,
                            kind: PreviewStreamKind::Direct,
                        },
                    ));
                }
            }
        }

        // Ranked Video candidates: direct non-TV -> direct TV -> HLS master -> HLS variant
        for src in [
            best_av_preferred.map(|(_, s)| s),
            best_av_tv.map(|(_, s)| s),
            best_hls_master,
            best_hls_video_variant.map(|(_, s)| s),
        ]
        .into_iter()
        .flatten()
        {
            push_unique(&mut result.video, src);
        }

        // Ranked Audio candidates: direct non-TV -> direct TV -> HLS audio
        for src in [
            best_audio_preferred.map(|(_, s)| s),
            best_audio_tv.map(|(_, s)| s),
            best_hls_audio.map(|(_, s)| s),
        ]
        .into_iter()
        .flatten()
        {
            push_unique(&mut result.audio, src);
        }
    }

    // Fallback to top-level direct or HLS URL if present
    if let Some(url) = json.get("url").and_then(|v| v.as_str())
        && (url.starts_with("http://") || url.starts_with("https://"))
        && !url.contains(".mpd")
    {
        let ext = json.get("ext").and_then(|v| v.as_str()).unwrap_or("mp4");
        let protocol = json
            .get("protocol")
            .and_then(|v| v.as_str())
            .unwrap_or("https");
        let is_hls = protocol.contains("m3u8") || url.contains(".m3u8");
        let is_audio_only = matches!(ext, "mp3" | "m4a" | "wav" | "flac" | "ogg" | "opus");
        let mime_type = if is_hls {
            "application/vnd.apple.mpegurl".to_string()
        } else {
            match ext {
                "mp3" => "audio/mpeg",
                "m4a" => "audio/mp4",
                "wav" => "audio/wav",
                "flac" => "audio/flac",
                "ogg" | "opus" => "audio/ogg",
                "webm" => "video/webm",
                _ => "video/mp4",
            }
            .to_string()
        };
        let src = PreviewStreamSource {
            url: url.to_string(),
            headers: top_headers,
            mime_type,
            kind: if is_hls {
                PreviewStreamKind::Hls
            } else {
                PreviewStreamKind::Direct
            },
        };
        if is_audio_only {
            push_unique(&mut result.audio, src);
        } else {
            push_unique(&mut result.video, src);
        }
    }

    result
}

fn extract_headers(val: Option<&serde_json::Value>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(obj) = val.and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                map.insert(k.clone(), s.to_string());
            }
        }
    }
    map
}

/// Runs `yt-dlp --dump-json --no-playlist --no-warnings -- <url>` to inspect media metadata & preview stream.
pub async fn inspect_url(
    yt_dlp: &Path,
    url: &str,
) -> Result<(MediaInfo, PreviewCandidateSet), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("Please enter a URL.".into());
    }

    let mut cmd = Command::new(yt_dlp);
    cmd.args(["--dump-json", "--no-playlist", "--no-warnings", "--", trimmed])
        .env("PATH", enriched_path_env())
        .env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = cmd
        .output()
        .await
        .map_err(|e| format!("Failed to launch yt-dlp: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("yt-dlp exited with status {}", output.status)
        } else {
            stderr
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let first_json_line = stdout
        .lines()
        .find(|line| line.trim_start().starts_with('{'))
        .ok_or_else(|| "yt-dlp returned no JSON metadata for this URL.".to_string())?;

    let json: serde_json::Value = serde_json::from_str(first_json_line)
        .map_err(|e| format!("Failed to parse yt-dlp metadata JSON: {e}"))?;

    let title = json
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("Untitled")
        .to_string();
    let uploader = json
        .get("uploader")
        .or_else(|| json.get("channel"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let duration = json.get("duration").and_then(|v| v.as_f64());
    let thumbnail = json
        .get("thumbnail")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let extractor = json
        .get("extractor_key")
        .or_else(|| json.get("extractor"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let is_live = json
        .get("is_live")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let playable_in_embed = json.get("playable_in_embed").and_then(|v| v.as_bool());

    let youtube_id = {
        let is_yt = extractor
            .as_deref()
            .is_some_and(|e| e.to_ascii_lowercase().contains("youtube"));
        if is_yt {
            json.get("id")
                .and_then(|v| v.as_str())
                .filter(|s| s.len() == 11)
                .map(|s| s.to_string())
                .or_else(|| extract_youtube_id(trimmed))
        } else {
            extract_youtube_id(trimmed)
        }
    };

    let chapters = json
        .get("chapters")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    let title = c.get("title")?.as_str()?.to_string();
                    let start_time = c.get("start_time")?.as_f64()?;
                    let end_time = c.get("end_time")?.as_f64()?;
                    Some(ChapterInfo {
                        title,
                        start_time,
                        end_time,
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let preview_candidates = pick_preview_candidates(&json);

    let info = MediaInfo {
        url: json
            .get("webpage_url")
            .and_then(|v| v.as_str())
            .unwrap_or(trimmed)
            .to_string(),
        title,
        uploader,
        duration,
        thumbnail,
        extractor,
        youtube_id,
        playable_in_embed,
        is_live,
        chapters,
        preview_video_url: None,
        preview_video_kind: None,
        preview_audio_url: None,
        preview_audio_kind: None,
    };

    Ok((info, preview_candidates))
}

/// Parses a single yt-dlp / ffmpeg output line into a progress update if applicable.
pub fn parse_progress_line(line: &str, clip_duration_secs: Option<f64>) -> Option<ProgressUpdate> {
    let trimmed = line.trim();

    // Standard yt-dlp download progress line:
    // `[download]  42.3% of   15.23MiB at    3.45MiB/s ETA 00:03`
    if trimmed.starts_with("[download]") && trimmed.contains('%') {
        let after_tag = trimmed.trim_start_matches("[download]").trim();
        let pct_str = after_tag.split('%').next()?.trim();
        let percent = pct_str.parse::<f64>().ok()?;

        let speed = trimmed
            .split(" at ")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .map(|s| s.to_string());

        let eta = trimmed
            .split(" ETA ")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .map(|s| s.to_string());

        return Some(ProgressUpdate {
            percent: Some(percent.clamp(0.0, 100.0)),
            speed,
            eta,
            stage: "Downloading".into(),
        });
    }

    // FFmpeg progress line (emitted during --download-sections & re-encoding):
    // `frame=  120 fps= 60 q=28.0 size=    1024KiB time=00:00:04.20 bitrate=...`
    if let Some(idx) = trimmed.find("time=") {
        let rest = &trimmed[idx + 5..];
        let time_token = rest.split_whitespace().next().unwrap_or("");
        if let Ok(elapsed) = parse_timestamp(time_token) {
            let percent = clip_duration_secs
                .filter(|d| *d > 0.0)
                .map(|d| ((elapsed / d) * 100.0).clamp(0.0, 99.5));
            let speed = trimmed
                .find("speed=")
                .and_then(|i| trimmed[i + 6..].split_whitespace().next())
                .map(|s| s.to_string());
            return Some(ProgressUpdate {
                percent,
                speed,
                eta: None,
                stage: "Processing / Cropping (FFmpeg)".into(),
            });
        }
    }

    if trimmed.starts_with("[ExtractAudio]") {
        return Some(ProgressUpdate {
            percent: None,
            speed: None,
            eta: None,
            stage: "Extracting audio".into(),
        });
    }
    if trimmed.starts_with("[VideoRemuxer]") {
        return Some(ProgressUpdate {
            percent: None,
            speed: None,
            eta: None,
            stage: "Remuxing to MP4".into(),
        });
    }
    if trimmed.starts_with("[Merger]") {
        return Some(ProgressUpdate {
            percent: None,
            speed: None,
            eta: None,
            stage: "Merging streams".into(),
        });
    }
    if trimmed.starts_with("[EmbedThumbnail]") {
        return Some(ProgressUpdate {
            percent: None,
            speed: None,
            eta: None,
            stage: "Embedding thumbnail".into(),
        });
    }
    if trimmed.starts_with("[Metadata]") {
        return Some(ProgressUpdate {
            percent: None,
            speed: None,
            eta: None,
            stage: "Embedding metadata".into(),
        });
    }

    None
}

/// Attempts to extract the output file path from yt-dlp status lines.
pub fn parse_output_path(line: &str, output_dir: &str) -> Option<String> {
    let trimmed = line.trim();

    let candidate = if let Some(rest) = trimmed.strip_prefix("[ExtractAudio] Destination: ") {
        Some(rest.trim())
    } else if let Some(rest) = trimmed.strip_prefix("[ExtractAudio] Not converting audio ") {
        rest.split(';').next().map(|s| s.trim().trim_matches('"'))
    } else if let Some(rest) = trimmed.strip_prefix("[download] Destination: ") {
        Some(rest.trim())
    } else if let Some(rest) = trimmed.strip_prefix("[Merger] Merging formats into \"") {
        rest.strip_suffix('"')
    } else if let Some(rest) = trimmed.strip_prefix("[VideoRemuxer] Remuxing video from ") {
        // Format: `[VideoRemuxer] Remuxing video from "a.webm" to "a.mp4"` or without quotes
        rest.rsplit(" to ").next().map(|s| s.trim().trim_matches('"'))
    } else if let Some(rest) = trimmed.strip_prefix("[VideoRemuxer] Not remuxing media file \"") {
        rest.split('"').next().map(|s| s.trim())
    } else if let Some(rest) = trimmed.strip_prefix("[Metadata] Adding metadata to \"") {
        rest.strip_suffix('"')
    } else if trimmed.starts_with("[EmbedThumbnail]")
        && let Some(idx) = trimmed.find("Adding thumbnail to \"")
    {
        trimmed[idx + "Adding thumbnail to \"".len()..].strip_suffix('"')
    } else if let Some(rest) = trimmed.strip_prefix("[download] ") {
        rest.strip_suffix(" has already been downloaded")
            .map(|s| s.trim())
    } else {
        None
    }?;

    if candidate.is_empty() {
        return None;
    }

    let p = PathBuf::from(candidate);
    if p.is_absolute() {
        Some(p.to_string_lossy().into_owned())
    } else {
        Some(Path::new(output_dir).join(p).to_string_lossy().into_owned())
    }
}

/// Reads an AsyncRead stream and invokes `on_line` for every `\n` or `\r`-delimited segment.
/// This ensures both standard yt-dlp lines and carriage-return-updated ffmpeg progress lines stream live.
pub async fn stream_lines_cr_lf<R, F>(mut reader: R, mut on_line: F)
where
    R: tokio::io::AsyncRead + Unpin,
    F: FnMut(String),
{
    let mut chunk = [0u8; 4096];
    let mut pending: Vec<u8> = Vec::with_capacity(512);

    while let Ok(n) = reader.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        for &b in &chunk[..n] {
            if b == b'\n' || b == b'\r' {
                if !pending.is_empty() {
                    let line = String::from_utf8_lossy(&pending).to_string();
                    pending.clear();
                    if !line.trim().is_empty() {
                        on_line(line);
                    }
                }
            } else {
                pending.push(b);
            }
        }
    }

    if !pending.is_empty() {
        let line = String::from_utf8_lossy(&pending).to_string();
        if !line.trim().is_empty() {
            on_line(line);
        }
    }
}

/// Returns true if an output line indicates FFmpeg failed to open a remote HTTP(S) stream
/// (for example, YouTube returning `403 Forbidden` to FFmpeg during `--download-sections`).
pub fn is_ffmpeg_remote_http_error(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("http error 403")
        || lower.contains("403 forbidden")
        || lower.contains("error opening input file http")
        || lower.contains("server returned 403")
        || lower.contains("server returned 401")
}

/// Builds FFmpeg CLI arguments for locally trimming a downloaded media file when falling back
/// from a failed remote `--download-sections` download.
pub fn build_local_trim_args(
    input: &Path,
    output: &Path,
    crop: &NormalizedCrop,
    mode: DownloadMode,
) -> Vec<String> {
    let mut args = vec!["-y".to_string(), "-hide_banner".to_string()];
    let start_str = format_ytdlp_timestamp(crop.start_secs);
    let duration_opt = crop
        .end_secs
        .map(|end| format_ytdlp_timestamp((end - crop.start_secs).max(0.1)));

    let ext = output
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if !crop.exact_cut {
        // Fast keyframe/packet stream copy preserving streams & metadata
        args.extend(["-ss".into(), start_str, "-i".into(), input.to_string_lossy().into_owned()]);
        if let Some(dur) = duration_opt {
            args.extend(["-t".into(), dur]);
        }
        let audio_only_container = matches!(ext.as_str(), "opus" | "ogg" | "wav" | "aac");
        if audio_only_container {
            args.extend(["-map".into(), "0:a".into(), "-map_metadata".into(), "0".into(), "-c:a".into(), "copy".into()]);
        } else {
            args.extend(["-map".into(), "0".into(), "-map_metadata".into(), "0".into(), "-c".into(), "copy".into()]);
        }
        if ext == "mp4" {
            args.extend(["-movflags".into(), "+faststart".into()]);
        }
        args.push(output.to_string_lossy().into_owned());
        return args;
    }

    // Frame/sample-accurate trim while preserving metadata and embedded cover thumbnail
    match mode {
        DownloadMode::Audio => {
            args.extend([
                "-i".into(),
                input.to_string_lossy().into_owned(),
                "-ss".into(),
                start_str,
            ]);
            if let Some(dur) = duration_opt {
                args.extend(["-t".into(), dur]);
            }
            args.extend(["-map".into(), "0:a".into(), "-map_metadata".into(), "0".into()]);
            // Ogg/Opus stores cover art in Vorbis comment tags (preserved by -map_metadata 0),
            // not as a video stream; WAV and raw ADTS AAC do not support attached video streams.
            let supports_video_cover_stream = !matches!(ext.as_str(), "opus" | "ogg" | "wav" | "aac");
            if supports_video_cover_stream {
                args.extend(["-map".into(), "0:v?".into(), "-c:v".into(), "copy".into()]);
            }
            match ext.as_str() {
                "mp3" => {
                    args.extend([
                        "-c:a".into(),
                        "libmp3lame".into(),
                        "-q:a".into(),
                        "0".into(),
                        "-id3v2_version".into(),
                        "3".into(),
                    ]);
                }
                "flac" => {
                    args.extend(["-c:a".into(), "flac".into()]);
                }
                "opus" => {
                    args.extend(["-c:a".into(), "libopus".into(), "-b:a".into(), "192k".into()]);
                }
                "wav" => {
                    args.extend(["-c:a".into(), "pcm_s16le".into()]);
                }
                "m4a" => {
                    args.extend([
                        "-c:a".into(),
                        "aac".into(),
                        "-b:a".into(),
                        "256k".into(),
                        "-movflags".into(),
                        "+faststart".into(),
                    ]);
                }
                "aac" => {
                    args.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "256k".into()]);
                }
                _ => {
                    args.extend(["-c:a".into(), "copy".into()]);
                }
            }
        }
        DownloadMode::Video => {
            args.extend([
                "-ss".into(),
                start_str,
                "-i".into(),
                input.to_string_lossy().into_owned(),
            ]);
            if let Some(dur) = duration_opt {
                args.extend(["-t".into(), dur]);
            }
            args.extend([
                "-map".into(),
                "0:v:0".into(),
                "-map".into(),
                "0:a?".into(),
                "-map_metadata".into(),
                "0".into(),
                "-c:v".into(),
                "libx264".into(),
                "-crf".into(),
                "18".into(),
                "-preset".into(),
                "veryfast".into(),
                "-c:a".into(),
                "aac".into(),
                "-b:a".into(),
                "192k".into(),
                "-movflags".into(),
                "+faststart".into(),
            ]);
        }
    }

    args.push(output.to_string_lossy().into_owned());
    args
}

/// Kills a process and its entire child tree on Windows (e.g., yt-dlp + spawned ffmpeg).
pub async fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("taskkill");
        cmd.args(["/F", "/T", "/PID", &pid.to_string()])
            .creation_flags(CREATE_NO_WINDOW);
        let _ = cmd.output().await;
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .output()
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_timestamp_variants() {
        assert!((parse_timestamp("0").unwrap() - 0.0).abs() < 1e-6);
        assert!((parse_timestamp("45").unwrap() - 45.0).abs() < 1e-6);
        assert!((parse_timestamp("12.5").unwrap() - 12.5).abs() < 1e-6);
        assert!((parse_timestamp("1:30").unwrap() - 90.0).abs() < 1e-6);
        assert!((parse_timestamp("01:02:03.5").unwrap() - 3723.5).abs() < 1e-6);
        assert!(parse_timestamp("1:65").is_err());
        assert!(parse_timestamp("-5").is_err());
        assert!(parse_timestamp("abc").is_err());
    }

    #[test]
    fn test_normalize_crop_and_args() {
        let crop = CropRequest {
            enabled: true,
            start: Some("1:05".into()),
            end: Some("2:30.5".into()),
            exact_cut: true,
        };
        let norm = normalize_crop(&crop).unwrap().unwrap();
        assert_eq!(norm.section_arg, "*00:01:05-00:02:30.5");
        assert_eq!(norm.filename_tag, "01m05s-02m31s");

        let req = DownloadRequest {
            url: "https://youtu.be/dQw4w9WgXcQ".into(),
            mode: DownloadMode::Audio,
            audio_profile: AudioProfile::Quality,
            output_dir: "C:\\Downloads".into(),
            crop: Some(crop),
        };
        let args = build_download_args(&req, Some(&norm));
        assert!(args.contains(&"-f".to_string()));
        assert!(args.contains(&"-x".to_string()));
        assert!(args.contains(&"flac>flac/wav>flac/alac>flac/aiff>flac/opus>opus/webm>opus/weba>opus/m4a>m4a/aac>m4a/mp4>m4a/mp3".to_string()));
        assert!(args.contains(&"--download-sections".to_string()));
        assert!(args.contains(&"*00:01:05-00:02:30.5".to_string()));
        assert!(args.contains(&"--force-keyframes-at-cuts".to_string()));

        let compat_req = DownloadRequest {
            url: "https://youtu.be/dQw4w9WgXcQ".into(),
            mode: DownloadMode::Audio,
            audio_profile: AudioProfile::Compatibility,
            output_dir: "C:\\Downloads".into(),
            crop: None,
        };
        let compat_args = build_download_args(&compat_req, None);
        assert!(!compat_args.contains(&"-f".to_string()));
        assert!(compat_args.contains(&"-x".to_string()));
        assert!(compat_args.contains(&"--audio-format".to_string()));
        assert!(compat_args.contains(&"mp3".to_string()));
        assert!(compat_args.contains(&"--embed-thumbnail".to_string()));
        assert!(compat_args.contains(&"--embed-metadata".to_string()));
    }

    #[test]
    fn test_invalid_crop_range() {
        let crop = CropRequest {
            enabled: true,
            start: Some("2:00".into()),
            end: Some("1:00".into()),
            exact_cut: false,
        };
        assert!(normalize_crop(&crop).is_err());
    }

    #[test]
    fn test_extract_youtube_id() {
        assert_eq!(
            extract_youtube_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42s").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            extract_youtube_id("https://youtu.be/dQw4w9WgXcQ?si=abc").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            extract_youtube_id("https://www.youtube.com/shorts/dQw4w9WgXcQ").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(extract_youtube_id("https://vimeo.com/12345678"), None);
    }

    #[test]
    fn test_parse_progress_line() {
        let p = parse_progress_line(
            "[download]  42.3% of   15.23MiB at    3.45MiB/s ETA 00:03",
            None,
        )
        .unwrap();
        assert!((p.percent.unwrap() - 42.3).abs() < 1e-6);
        assert_eq!(p.speed.as_deref(), Some("3.45MiB/s"));
        assert_eq!(p.eta.as_deref(), Some("00:03"));

        let ff = parse_progress_line(
            "frame=  120 fps= 60 q=28.0 size= 1024KiB time=00:00:10.00 bitrate=800kbits/s speed=2.0x",
            Some(20.0),
        )
        .unwrap();
        assert!((ff.percent.unwrap() - 50.0).abs() < 1e-6);
        assert_eq!(ff.speed.as_deref(), Some("2.0x"));
    }

    #[test]
    fn test_ffmpeg_remote_error_and_local_trim_args() {
        assert!(is_ffmpeg_remote_http_error(
            "[https @ 000001b9b49b5340] HTTP error 403 Forbidden"
        ));
        assert!(is_ffmpeg_remote_http_error(
            "Error opening input files: Server returned 403 Forbidden (access denied)"
        ));
        assert!(!is_ffmpeg_remote_http_error(
            "[download] 100% of 4.20MiB in 00:01"
        ));

        let crop = NormalizedCrop {
            section_arg: "*00:00:10-00:01:40".into(),
            filename_tag: "00m10s-01m40s".into(),
            start_secs: 10.0,
            end_secs: Some(100.0),
            exact_cut: true,
        };
        let args = build_local_trim_args(
            Path::new("C:\\tmp\\song.mp3"),
            Path::new("C:\\Downloads\\song [00m10s-01m40s].mp3"),
            &crop,
            DownloadMode::Audio,
        );
        assert!(args.contains(&"-ss".to_string()));
        assert!(args.contains(&"00:00:10".to_string()));
        assert!(args.contains(&"-t".to_string()));
        assert!(args.contains(&"00:01:30".to_string()));
        assert!(args.contains(&"libmp3lame".to_string()));
    }

    #[test]
    fn test_pick_preview_candidates_ranks_fallback_streams() {
        let sample = serde_json::json!({
            "formats": [
                {
                    "format_id": "18",
                    "protocol": "https",
                    "ext": "mp4",
                    "height": 360,
                    "vcodec": "avc1",
                    "acodec": "mp4a",
                    "url": "https://example.googlevideo.com/videoplayback?itag=18&c=TVHTML5"
                },
                {
                    "format_id": "231",
                    "protocol": "m3u8_native",
                    "ext": "mp4",
                    "height": 480,
                    "vcodec": "avc1.4D401F",
                    "acodec": "none",
                    "manifest_url": "https://manifest.googlevideo.com/api/manifest/hls_variant/master.m3u8",
                    "url": "https://manifest.googlevideo.com/api/manifest/hls_playlist/itag/231/index.m3u8"
                },
                {
                    "format_id": "234",
                    "protocol": "m3u8_native",
                    "ext": "mp4",
                    "vcodec": "none",
                    "acodec": null,
                    "url": "https://manifest.googlevideo.com/api/manifest/hls_playlist/itag/234/index.m3u8"
                },
                {
                    "format_id": "139",
                    "protocol": "https",
                    "ext": "m4a",
                    "abr": 48.0,
                    "vcodec": "none",
                    "acodec": "mp4a.40.5",
                    "url": "https://example.googlevideo.com/videoplayback?itag=139&c=VISIONOS"
                },
                {
                    "format_id": "140",
                    "protocol": "https",
                    "ext": "m4a",
                    "abr": 128.0,
                    "vcodec": "none",
                    "acodec": "mp4a.40.2",
                    "url": "https://example.googlevideo.com/videoplayback?itag=140&c=TVHTML5"
                }
            ]
        });

        let cands = pick_preview_candidates(&sample);
        // Video candidates: direct itag 18 -> HLS master manifest -> HLS variant
        assert_eq!(cands.video.len(), 3);
        assert_eq!(cands.video[0].kind, PreviewStreamKind::Direct);
        assert!(cands.video[0].url.contains("itag=18"));
        assert_eq!(cands.video[1].kind, PreviewStreamKind::Hls);
        assert!(cands.video[1].url.contains("hls_variant"));
        assert_eq!(cands.video[2].kind, PreviewStreamKind::Hls);
        assert!(cands.video[2].url.contains("itag/231"));

        // Audio candidates: direct VISIONOS -> direct TVHTML5 -> HLS audio 234
        assert_eq!(cands.audio.len(), 3);
        assert_eq!(cands.audio[0].kind, PreviewStreamKind::Direct);
        assert!(cands.audio[0].url.contains("c=VISIONOS"));
        assert_eq!(cands.audio[1].kind, PreviewStreamKind::Direct);
        assert!(cands.audio[1].url.contains("c=TVHTML5"));
        assert_eq!(cands.audio[2].kind, PreviewStreamKind::Hls);
        assert!(cands.audio[2].url.contains("itag/234"));
    }

    #[test]
    fn test_parse_output_path_variants() {
        let dir = r"C:\Users\demo\Music";
        assert_eq!(
            parse_output_path(
                r#"[EmbedThumbnail] ffmpeg: Adding thumbnail to "C:\Users\demo\Music\aespa - Hold On Tight [abc].mp4""#,
                dir
            )
            .as_deref(),
            Some(r"C:\Users\demo\Music\aespa - Hold On Tight [abc].mp4")
        );
        assert_eq!(
            parse_output_path(
                r#"[Metadata] Adding metadata to "C:\Users\demo\Music\track.opus""#,
                dir
            )
            .as_deref(),
            Some(r"C:\Users\demo\Music\track.opus")
        );
        assert_eq!(
            parse_output_path(
                r#"[VideoRemuxer] Not remuxing media file "C:\Users\demo\Music\clip.mp4"; already is in target format mp4"#,
                dir
            )
            .as_deref(),
            Some(r"C:\Users\demo\Music\clip.mp4")
        );
        assert_eq!(
            parse_output_path(
                r#"[ExtractAudio] Not converting audio C:\Users\demo\Music\song.m4a; the file is already in a target format"#,
                dir
            )
            .as_deref(),
            Some(r"C:\Users\demo\Music\song.m4a")
        );
    }
}
