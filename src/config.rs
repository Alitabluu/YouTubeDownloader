use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloadMode {
    Video,
    Audio,
}

impl Default for DownloadMode {
    fn default() -> Self {
        Self::Video
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioProfile {
    Quality,
    Compatibility,
}

impl Default for AudioProfile {
    fn default() -> Self {
        Self::Quality
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    Dark,
    Light,
}

impl Default for ThemeMode {
    fn default() -> Self {
        Self::Dark
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    pub output_dir: String,
    #[serde(default)]
    pub mode: DownloadMode,
    #[serde(default)]
    pub audio_profile: AudioProfile,
    #[serde(default = "default_exact_cut")]
    pub exact_cut: bool,
    #[serde(default)]
    pub theme: ThemeMode,
}

fn default_exact_cut() -> bool {
    true
}

impl Default for AppSettings {
    fn default() -> Self {
        let output_dir = dirs::download_dir()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
            .to_string_lossy()
            .into_owned();
        Self {
            output_dir,
            mode: DownloadMode::Video,
            audio_profile: AudioProfile::Quality,
            exact_cut: true,
            theme: ThemeMode::Dark,
        }
    }
}

/// Base writable app data directory: `%LOCALAPPDATA%\YouTubeDownloader`
pub fn app_data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| std::env::temp_dir())
        .join("YouTubeDownloader")
}

/// Directory where auto-downloaded tools (yt-dlp, ffmpeg, ffprobe, deno) are stored.
pub fn tools_dir() -> PathBuf {
    app_data_dir().join("bin")
}

/// Directory containing the running executable (if resolvable).
pub fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|parent| parent.to_path_buf()))
}

/// All local candidate directories checked before falling back to system PATH.
pub fn local_tool_search_dirs() -> Vec<PathBuf> {
    let mut dirs_list = Vec::new();
    if let Some(ed) = exe_dir() {
        dirs_list.push(ed);
    }
    if let Ok(cwd) = std::env::current_dir() {
        if !dirs_list.iter().any(|d| d == &cwd) {
            dirs_list.push(cwd);
        }
    }
    let td = tools_dir();
    if !dirs_list.iter().any(|d| d == &td) {
        dirs_list.push(td);
    }
    dirs_list
}

/// Builds a PATH environment variable value with our local tool directories prepended,
/// mirroring the PowerShell script's `$env:Path = "$InstallDir;$env:Path"` behavior.
pub fn enriched_path_env() -> std::ffi::OsString {
    let mut paths: Vec<PathBuf> = local_tool_search_dirs();
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    std::env::join_paths(paths).unwrap_or_else(|_| std::env::var_os("PATH").unwrap_or_default())
}

fn settings_path() -> PathBuf {
    app_data_dir().join("settings.json")
}

pub fn load_settings() -> AppSettings {
    let path = settings_path();
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return AppSettings::default();
    };
    let mut settings: AppSettings = serde_json::from_str(&raw).unwrap_or_default();
    if settings.output_dir.trim().is_empty() || !Path::new(&settings.output_dir).exists() {
        settings.output_dir = AppSettings::default().output_dir;
    }
    settings
}

pub fn save_settings(settings: &AppSettings) -> Result<(), String> {
    let path = settings_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create settings directory: {e}"))?;
    }
    let json = serde_json::to_string_pretty(settings)
        .map_err(|e| format!("Failed to serialize settings: {e}"))?;
    std::fs::write(&path, json).map_err(|e| format!("Failed to save settings: {e}"))
}
