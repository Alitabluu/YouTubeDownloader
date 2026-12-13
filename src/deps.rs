use crate::config::{enriched_path_env, local_tool_search_dirs, tools_dir};
use futures_util::StreamExt;
use serde::Serialize;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const YTDLP_URL: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe";
const FFMPEG_URL: &str =
    "https://github.com/yt-dlp/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip";
const DENO_URL: &str =
    "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip";

#[derive(Debug, Clone, Serialize)]
pub struct JsRuntimeInfo {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DependencyStatus {
    pub yt_dlp: Option<String>,
    pub yt_dlp_version: Option<String>,
    pub ffmpeg: Option<String>,
    pub ffprobe: Option<String>,
    pub js_runtime: Option<JsRuntimeInfo>,
    pub tools_dir: String,
    pub busy: bool,
}

/// Finds an executable in local directories first, then on system PATH.
pub fn find_executable(exe_name: &str) -> Option<PathBuf> {
    for dir in local_tool_search_dirs() {
        let candidate = dir.join(exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    which::which(exe_name).ok()
}

pub fn find_js_runtime() -> Option<JsRuntimeInfo> {
    for (name, exe) in [("deno", "deno.exe"), ("node", "node.exe"), ("bun", "bun.exe")] {
        if let Some(path) = find_executable(exe) {
            return Some(JsRuntimeInfo {
                name: name.to_string(),
                path: path.to_string_lossy().into_owned(),
            });
        }
    }
    None
}

pub async fn get_yt_dlp_version(yt_dlp: &Path) -> Option<String> {
    let mut cmd = Command::new(yt_dlp);
    cmd.arg("--version").env("PATH", enriched_path_env());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let out = cmd.output().await.ok()?;
    if !out.status.success() {
        return None;
    }
    let version = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if version.is_empty() {
        None
    } else {
        Some(version)
    }
}

pub async fn probe_dependencies(busy: bool) -> DependencyStatus {
    let yt_dlp_path = find_executable("yt-dlp.exe");
    let yt_dlp_version = match &yt_dlp_path {
        Some(p) => get_yt_dlp_version(p).await,
        None => None,
    };
    let ffmpeg = find_executable("ffmpeg.exe").map(|p| p.to_string_lossy().into_owned());
    let ffprobe = find_executable("ffprobe.exe").map(|p| p.to_string_lossy().into_owned());
    let js_runtime = find_js_runtime();

    DependencyStatus {
        yt_dlp: yt_dlp_path.map(|p| p.to_string_lossy().into_owned()),
        yt_dlp_version,
        ffmpeg,
        ffprobe,
        js_runtime,
        tools_dir: tools_dir().to_string_lossy().into_owned(),
        busy,
    }
}

async fn download_to_file<F>(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    label: &str,
    emit: &F,
) -> Result<(), String>
where
    F: Fn(String, &str),
{
    emit(format!("Downloading {label} from {url}"), "info");
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("Failed to create directory {}: {e}", parent.display()))?;
    }

    let resp = client
        .get(url)
        .header("User-Agent", "YouTubeDownloader-GUI/0.1")
        .send()
        .await
        .map_err(|e| format!("Request failed for {label}: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!(
            "HTTP {} while downloading {label}",
            resp.status().as_u16()
        ));
    }

    let total = resp.content_length();
    let mut stream = resp.bytes_stream();
    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| format!("Failed to create {}: {e}", dest.display()))?;

    let mut downloaded: u64 = 0;
    let mut last_bucket: u64 = 0;

    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| format!("Download stream error for {label}: {e}"))?;
        tokio::io::AsyncWriteExt::write_all(&mut file, &bytes)
            .await
            .map_err(|e| format!("Write failed for {label}: {e}"))?;
        downloaded += bytes.len() as u64;

        if let Some(total_bytes) = total {
            if total_bytes > 0 {
                let pct = (downloaded * 100) / total_bytes;
                let bucket = pct / 20;
                if bucket > last_bucket && pct < 100 {
                    last_bucket = bucket;
                    emit(
                        format!(
                            "  {label}: {pct}% ({:.1} / {:.1} MB)",
                            downloaded as f64 / 1_048_576.0,
                            total_bytes as f64 / 1_048_576.0
                        ),
                        "muted",
                    );
                }
            }
        }
    }

    tokio::io::AsyncWriteExt::flush(&mut file)
        .await
        .map_err(|e| format!("Flush failed for {label}: {e}"))?;

    emit(
        format!(
            "  {label}: downloaded ({:.1} MB)",
            downloaded as f64 / 1_048_576.0
        ),
        "muted",
    );
    Ok(())
}

fn extract_exes_from_zip(
    zip_path: &Path,
    dest_dir: &Path,
    wanted_exes: &[&str],
) -> Result<Vec<String>, String> {
    std::fs::create_dir_all(dest_dir)
        .map_err(|e| format!("Failed to create tools dir: {e}"))?;

    let file = std::fs::File::open(zip_path)
        .map_err(|e| format!("Failed to open archive {}: {e}", zip_path.display()))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("Failed to read zip archive: {e}"))?;

    let mut extracted = Vec::new();
    let mut buf = Vec::new();

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("Zip entry error: {e}"))?;
        if entry.is_dir() {
            continue;
        }
        let Some(file_name) = Path::new(entry.name())
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_string())
        else {
            continue;
        };

        if wanted_exes
            .iter()
            .any(|target| target.eq_ignore_ascii_case(&file_name))
        {
            buf.clear();
            entry
                .read_to_end(&mut buf)
                .map_err(|e| format!("Failed reading {file_name} from archive: {e}"))?;
            let out_path = dest_dir.join(&file_name);
            let mut out_file = std::fs::File::create(&out_path)
                .map_err(|e| format!("Failed creating {}: {e}", out_path.display()))?;
            out_file
                .write_all(&buf)
                .map_err(|e| format!("Failed writing {}: {e}", out_path.display()))?;
            extracted.push(file_name);
        }
    }

    for target in wanted_exes {
        if !extracted.iter().any(|e| e.eq_ignore_ascii_case(target)) {
            return Err(format!("Could not find {target} inside downloaded archive."));
        }
    }

    Ok(extracted)
}

/// Checks and installs any missing dependencies (yt-dlp, ffmpeg/ffprobe, deno),
/// mirroring the PowerShell script's bootstrap helpers.
pub async fn ensure_dependencies<F>(client: &reqwest::Client, emit: F) -> Result<(), String>
where
    F: Fn(String, &str) + Send + Sync + 'static,
{
    let dest_dir = tools_dir();
    tokio::fs::create_dir_all(&dest_dir)
        .await
        .map_err(|e| format!("Failed to create tools directory: {e}"))?;

    // 1. yt-dlp.exe
    if find_executable("yt-dlp.exe").is_none() {
        emit(
            "yt-dlp.exe not found — downloading latest release...".into(),
            "warn",
        );
        let dest = dest_dir.join("yt-dlp.exe");
        download_to_file(client, YTDLP_URL, &dest, "yt-dlp.exe", &emit).await?;
        emit(
            format!("yt-dlp.exe installed at {}", dest.display()),
            "success",
        );
    }

    // 2. ffmpeg.exe + ffprobe.exe
    if find_executable("ffmpeg.exe").is_none() || find_executable("ffprobe.exe").is_none() {
        emit(
            "ffmpeg/ffprobe not found — downloading yt-dlp's recommended FFmpeg build...".into(),
            "warn",
        );
        let zip_path = std::env::temp_dir().join(format!("ffmpeg-ytdlp-{}.zip", uuid::Uuid::new_v4()));
        let download_res =
            download_to_file(client, FFMPEG_URL, &zip_path, "FFmpeg archive", &emit).await;

        if let Err(e) = download_res {
            let _ = tokio::fs::remove_file(&zip_path).await;
            return Err(e);
        }

        emit("  Extracting ffmpeg.exe and ffprobe.exe...".into(), "muted");
        let zip_clone = zip_path.clone();
        let dest_clone = dest_dir.clone();
        let extract_res = tokio::task::spawn_blocking(move || {
            extract_exes_from_zip(&zip_clone, &dest_clone, &["ffmpeg.exe", "ffprobe.exe"])
        })
        .await
        .map_err(|e| format!("Extraction task panicked: {e}"))?;

        let _ = tokio::fs::remove_file(&zip_path).await;
        extract_res?;
        emit(
            format!("ffmpeg.exe and ffprobe.exe installed in {}", dest_dir.display()),
            "success",
        );
    }

    // 3. JS runtime (deno / node / bun) — optional/recommended, non-fatal if download fails.
    if find_js_runtime().is_none() {
        emit(
            "JavaScript runtime not found — downloading Deno (recommended for full YouTube support)..."
                .into(),
            "warn",
        );
        let zip_path = std::env::temp_dir().join(format!("deno-ytdlp-{}.zip", uuid::Uuid::new_v4()));
        match download_to_file(client, DENO_URL, &zip_path, "Deno archive", &emit).await {
            Ok(()) => {
                emit("  Extracting deno.exe...".into(), "muted");
                let zip_clone = zip_path.clone();
                let dest_clone = dest_dir.clone();
                let res = tokio::task::spawn_blocking(move || {
                    extract_exes_from_zip(&zip_clone, &dest_clone, &["deno.exe"])
                })
                .await;
                let _ = tokio::fs::remove_file(&zip_path).await;
                match res {
                    Ok(Ok(_)) => emit(
                        format!("deno.exe installed in {}", dest_dir.display()),
                        "success",
                    ),
                    Ok(Err(e)) => emit(
                        format!("Skipping Deno (full YouTube support may be limited): {e}"),
                        "warn",
                    ),
                    Err(e) => emit(
                        format!("Skipping Deno (extraction error): {e}"),
                        "warn",
                    ),
                }
            }
            Err(e) => {
                let _ = tokio::fs::remove_file(&zip_path).await;
                emit(
                    format!("Skipping Deno (full YouTube support may be limited): {e}"),
                    "warn",
                );
            }
        }
    }

    Ok(())
}

/// Downloads the standalone self-updatable `yt-dlp.exe` release into `tools_dir()`.
async fn install_standalone_yt_dlp<F>(client: &reqwest::Client, emit: &F) -> Result<PathBuf, String>
where
    F: Fn(String, &str),
{
    let dest_dir = tools_dir();
    tokio::fs::create_dir_all(&dest_dir)
        .await
        .map_err(|e| format!("Failed to create tools directory: {e}"))?;

    let dest = dest_dir.join("yt-dlp.exe");
    let tmp = dest_dir.join(format!("yt-dlp.{}.tmp", uuid::Uuid::new_v4()));

    if let Err(e) = download_to_file(client, YTDLP_URL, &tmp, "yt-dlp.exe", emit).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }

    if dest.exists() {
        let _ = tokio::fs::remove_file(&dest).await;
    }
    tokio::fs::rename(&tmp, &dest)
        .await
        .map_err(|e| format!("Failed placing yt-dlp.exe at {}: {e}", dest.display()))?;

    emit(
        format!("Standalone yt-dlp.exe installed at {}", dest.display()),
        "success",
    );
    Ok(dest)
}

/// Runs `yt-dlp -U` and streams stdout/stderr lines via `emit`.
/// If the discovered `yt-dlp.exe` is managed by pip / a package manager and cannot self-update,
/// automatically installs the standalone self-updatable `yt-dlp.exe` into `tools_dir()` so the
/// app immediately switches to the latest release.
pub async fn run_yt_dlp_update<F>(client: &reqwest::Client, emit: F) -> Result<(), String>
where
    F: Fn(String, &str) + Send + Sync + Clone + 'static,
{
    let Some(yt_dlp) = find_executable("yt-dlp.exe") else {
        emit(
            "yt-dlp.exe not found — installing latest standalone release...".into(),
            "warn",
        );
        install_standalone_yt_dlp(client, &emit).await?;
        return Ok(());
    };

    emit(format!("> {} -U", yt_dlp.display()), "cmd");

    let mut cmd = Command::new(&yt_dlp);
    cmd.arg("-U")
        .env("PATH", enriched_path_env())
        .env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn yt-dlp -U: {e}"))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let unmanaged_self_update = Arc::new(AtomicBool::new(false));

    let emit_out = emit.clone();
    let flag_out = unmanaged_self_update.clone();
    let out_task = tokio::spawn(async move {
        if let Some(s) = stdout {
            let mut lines = BufReader::new(s).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if !line.trim().is_empty() {
                    if is_package_manager_update_error(&line) {
                        flag_out.store(true, Ordering::Relaxed);
                    }
                    emit_out(line, "stdout");
                }
            }
        }
    });

    let emit_err = emit.clone();
    let flag_err = unmanaged_self_update.clone();
    let err_task = tokio::spawn(async move {
        if let Some(s) = stderr {
            let mut lines = BufReader::new(s).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if !line.trim().is_empty() {
                    if is_package_manager_update_error(&line) {
                        flag_err.store(true, Ordering::Relaxed);
                    }
                    emit_err(line, "stderr");
                }
            }
        }
    });

    let status = child
        .wait()
        .await
        .map_err(|e| format!("Failed waiting on yt-dlp -U: {e}"))?;
    let _ = out_task.await;
    let _ = err_task.await;

    if status.success() {
        emit("yt-dlp update check finished.".into(), "success");
        return Ok(());
    }

    let code = status.code().unwrap_or(-1);
    if unmanaged_self_update.load(Ordering::Relaxed) || code == 100 {
        emit(
            "This yt-dlp binary is managed by pip/a package manager and cannot self-update via -U."
                .into(),
            "warn",
        );
        emit(
            format!(
                "Installing standalone yt-dlp.exe into {} so this app uses the latest self-updatable build...",
                tools_dir().display()
            ),
            "info",
        );
        install_standalone_yt_dlp(client, &emit).await?;
        emit(
            "Switched to standalone yt-dlp.exe — future updates will work automatically with -U."
                .into(),
            "success",
        );
        return Ok(());
    }

    Err(format!("yt-dlp -U exited with code {code}"))
}

fn is_package_manager_update_error(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("installed yt-dlp with pip")
        || lower.contains("wheel from pypi")
        || lower.contains("use that to update")
        || lower.contains("package manager")
}
