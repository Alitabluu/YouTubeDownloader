use crate::config::{AppSettings, ThemeMode, enriched_path_env, load_settings, save_settings};
use crate::deps::{DependencyStatus, ensure_dependencies, find_executable, probe_dependencies, run_yt_dlp_update};
use crate::updater::{
    AppUpdateStatus, CURRENT_VERSION, GITHUB_REPO, fetch_latest_release, is_newer_version,
};
use crate::ytdlp::{
    DownloadRequest, MediaInfo, PreviewStreamKind, PreviewStreamSource, ProgressUpdate,
    build_download_args, build_local_trim_args, inspect_url, is_ffmpeg_remote_http_error,
    kill_process_tree, normalize_crop, parse_output_path, parse_progress_line, stream_lines_cr_lf,
};
use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Json, Response};
use axum::routing::{get, post};
use axum::Router;
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::{Mutex, RwLock, broadcast};
use tokio_stream::StreamExt as _;
use tokio_stream::wrappers::BroadcastStream;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const INDEX_HTML: &str = include_str!("../ui/index.html");
const STYLE_CSS: &str = include_str!("../ui/style.css");
const APP_JS: &str = include_str!("../ui/app.js");
const HLS_JS: &str = include_str!("../ui/hls.min.js");

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerEvent {
    Log {
        line: String,
        level: String,
    },
    Deps {
        status: DependencyStatus,
    },
    AppUpdate {
        status: AppUpdateStatus,
    },
    DownloadStarted {
        job_id: String,
        command: String,
    },
    Progress {
        job_id: String,
        progress: ProgressUpdate,
    },
    DownloadFinished {
        job_id: String,
        success: bool,
        cancelled: bool,
        exit_code: Option<i32>,
        output_path: Option<String>,
        error: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct ActiveJobInfo {
    pub job_id: String,
    pub command: String,
}

pub struct ActiveProcess {
    pub job_id: String,
    pub command: String,
    pub pid: Option<u32>,
    pub cancelled: bool,
}

pub struct HlsSession {
    pub root_url: String,
    pub headers: HashMap<String, String>,
    pub url_to_id: HashMap<String, String>,
    pub id_to_url: HashMap<String, String>,
    pub next_id: u64,
}

impl HlsSession {
    fn new(root_url: String, headers: HashMap<String, String>) -> Self {
        Self {
            root_url,
            headers,
            url_to_id: HashMap::new(),
            id_to_url: HashMap::new(),
            next_id: 1,
        }
    }

    fn register_url(&mut self, resolved_url: String) -> String {
        if let Some(existing) = self.url_to_id.get(&resolved_url) {
            return existing.clone();
        }
        let id = self.next_id.to_string();
        self.next_id += 1;
        self.url_to_id.insert(resolved_url.clone(), id.clone());
        self.id_to_url.insert(id.clone(), resolved_url);
        id
    }
}

type ThemeHandler = Arc<dyn Fn(ThemeMode) + Send + Sync>;

/// Bounded FIFO map so registering a new preview stream evicts only the oldest entry
/// instead of clearing the entire cache (and wiping a sibling video/audio token).
pub struct BoundedCache<V> {
    map: HashMap<String, V>,
    order: VecDeque<String>,
    capacity: usize,
}

impl<V: Clone> BoundedCache<V> {
    fn new(capacity: usize) -> Self {
        Self {
            map: HashMap::with_capacity(capacity),
            order: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    fn insert(&mut self, key: String, value: V) {
        while self.order.len() >= self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, value);
    }

    fn get(&self, key: &str) -> Option<V> {
        self.map.get(key).cloned()
    }
}

pub struct AppState {
    pub settings: RwLock<AppSettings>,
    pub deps_busy: RwLock<bool>,
    pub app_update: std::sync::RwLock<AppUpdateStatus>,
    pub app_update_busy: AtomicBool,
    theme_handler: std::sync::RwLock<Option<ThemeHandler>>,
    pub active_job: Mutex<Option<ActiveProcess>>,
    pub preview_streams: RwLock<BoundedCache<PreviewStreamSource>>,
    pub hls_sessions: RwLock<BoundedCache<Arc<Mutex<HlsSession>>>>,
    pub events_tx: broadcast::Sender<ServerEvent>,
    pub http_client: reqwest::Client,
}

impl AppState {
    pub fn new() -> Arc<Self> {
        let (events_tx, _) = broadcast::channel(512);
        let http_client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .build()
            .expect("failed to build reqwest client");

        Arc::new(Self {
            settings: RwLock::new(load_settings()),
            deps_busy: RwLock::new(false),
            app_update: std::sync::RwLock::new(AppUpdateStatus::checking()),
            app_update_busy: AtomicBool::new(false),
            theme_handler: std::sync::RwLock::new(None),
            active_job: Mutex::new(None),
            preview_streams: RwLock::new(BoundedCache::new(16)),
            hls_sessions: RwLock::new(BoundedCache::new(12)),
            events_tx,
            http_client,
        })
    }

    pub fn set_theme_handler<F>(&self, handler: F)
    where
        F: Fn(ThemeMode) + Send + Sync + 'static,
    {
        if let Ok(mut guard) = self.theme_handler.write() {
            *guard = Some(Arc::new(handler));
        }
    }

    pub fn notify_theme_changed(&self, theme: ThemeMode) {
        if let Ok(guard) = self.theme_handler.read()
            && let Some(ref handler) = *guard
        {
            handler(theme);
        }
    }

    pub fn get_app_update(&self) -> AppUpdateStatus {
        self.app_update
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| AppUpdateStatus::up_to_date(None))
    }

    pub fn set_app_update(&self, status: AppUpdateStatus) {
        if let Ok(mut guard) = self.app_update.write() {
            *guard = status.clone();
        }
        self.emit(ServerEvent::AppUpdate { status });
    }

    pub fn emit_log(&self, line: impl Into<String>, level: &str) {
        let _ = self.events_tx.send(ServerEvent::Log {
            line: line.into(),
            level: level.to_string(),
        });
    }

    pub fn emit(&self, event: ServerEvent) {
        let _ = self.events_tx.send(event);
    }
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(serve_index))
        .route("/style.css", get(serve_css))
        .route("/app.js", get(serve_js))
        .route("/hls.min.js", get(serve_hls_js))
        .route("/api/state", get(api_get_state))
        .route("/api/settings", post(api_save_settings))
        .route("/api/pick-folder", post(api_pick_folder))
        .route("/api/open-path", post(api_open_path))
        .route("/api/deps/bootstrap", post(api_bootstrap_deps))
        .route("/api/deps/update", post(api_update_ytdlp))
        .route("/api/inspect", post(api_inspect))
        .route("/api/proxy-media/{token}", get(api_proxy_media))
        .route("/api/proxy-hls/{token}/master.m3u8", get(api_proxy_hls_master))
        .route("/api/proxy-hls/{token}/item/{item_id}", get(api_proxy_hls_item))
        .route("/api/download", post(api_start_download))
        .route("/api/download/cancel", post(api_cancel_download))
        .route("/api/events", get(api_events))
        .with_state(state)
}

async fn serve_index() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        Html(INDEX_HTML),
    )
}

async fn serve_css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        STYLE_CSS,
    )
}

async fn serve_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/javascript; charset=utf-8")],
        APP_JS,
    )
}

async fn serve_hls_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/javascript; charset=utf-8")],
        HLS_JS,
    )
}

#[derive(Serialize)]
struct StateResponse {
    app_version: String,
    app_update: AppUpdateStatus,
    settings: AppSettings,
    deps: DependencyStatus,
    active_job: Option<ActiveJobInfo>,
}

async fn api_get_state(State(state): State<Arc<AppState>>) -> Json<StateResponse> {
    let settings = state.settings.read().await.clone();
    let busy = *state.deps_busy.read().await;
    let deps = probe_dependencies(busy).await;
    let app_update = state.get_app_update();
    let active_job = state.active_job.lock().await.as_ref().map(|j| ActiveJobInfo {
        job_id: j.job_id.clone(),
        command: j.command.clone(),
    });
    Json(StateResponse {
        app_version: CURRENT_VERSION.to_string(),
        app_update,
        settings,
        deps,
        active_job,
    })
}

async fn api_save_settings(
    State(state): State<Arc<AppState>>,
    Json(mut payload): Json<AppSettings>,
) -> Result<Json<AppSettings>, (StatusCode, Json<ErrorBody>)> {
    payload.output_dir = payload.output_dir.trim().to_string();
    if payload.output_dir.is_empty() {
        return Err(err_json(StatusCode::BAD_REQUEST, "Output folder cannot be empty."));
    }
    if let Err(e) = save_settings(&payload) {
        return Err(err_json(StatusCode::INTERNAL_SERVER_ERROR, e));
    }
    let prev_theme = state.settings.read().await.theme;
    *state.settings.write().await = payload.clone();
    if payload.theme != prev_theme {
        state.notify_theme_changed(payload.theme);
    }
    Ok(Json(payload))
}

#[derive(Serialize)]
struct PickFolderResponse {
    path: Option<String>,
}

async fn api_pick_folder(State(state): State<Arc<AppState>>) -> Json<PickFolderResponse> {
    let current = state.settings.read().await.output_dir.clone();
    let picked = tokio::task::spawn_blocking(move || {
        let mut dialog = rfd::FileDialog::new().set_title("Choose Download Folder");
        let p = Path::new(&current);
        if p.is_dir() {
            dialog = dialog.set_directory(p);
        }
        dialog
            .pick_folder()
            .map(|dir| dir.to_string_lossy().into_owned())
    })
    .await
    .ok()
    .flatten();

    if let Some(ref dir) = picked {
        let mut s = state.settings.write().await;
        s.output_dir = dir.clone();
        let _ = save_settings(&s);
    }

    Json(PickFolderResponse { path: picked })
}

#[derive(Deserialize)]
struct OpenPathRequest {
    path: String,
    #[serde(default)]
    reveal_file: bool,
}

#[cfg(windows)]
fn normalize_windows_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('/', "\\");
    raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
}

/// Opens Windows Explorer with `file_path` highlighted using the native Win32 Shell API
/// (`SHOpenFolderAndSelectItems`), which handles spaces, commas, brackets, and Unicode
/// reliably without `explorer.exe` command-line quoting issues. Falls back to
/// `explorer.exe /select,"<path>"` via `raw_arg` if Shell initialization fails.
#[cfg(windows)]
fn reveal_file_in_explorer(file_path: &Path) -> Result<(), String> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> i32;
        fn CoUninitialize();
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ILCreateFromPathW(psz_path: *const u16) -> *mut c_void;
        fn SHOpenFolderAndSelectItems(
            pidl_folder: *const c_void,
            cidl: u32,
            apidl: *const *const c_void,
            dw_flags: u32,
        ) -> i32;
        fn ILFree(pidl: *mut c_void);
    }

    const COINIT_APARTMENTTHREADED: u32 = 0x2;

    let normalized = normalize_windows_path(file_path);
    let wide: Vec<u16> = std::ffi::OsStr::new(&normalized)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let shell_ok = unsafe {
        let hr_init = CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED);
        let should_uninit = hr_init >= 0; // S_OK (0) or S_FALSE (1)
        let pidl = ILCreateFromPathW(wide.as_ptr());
        let ok = if !pidl.is_null() {
            let hr = SHOpenFolderAndSelectItems(pidl, 0, std::ptr::null(), 0);
            ILFree(pidl);
            hr >= 0
        } else {
            false
        };
        if should_uninit {
            CoUninitialize();
        }
        ok
    };

    if shell_ok {
        return Ok(());
    }

    let safe_path = normalized.replace('"', "");
    std::process::Command::new("explorer")
        .raw_arg(format!("/select,\"{safe_path}\""))
        .spawn()
        .map_err(|e| format!("Failed to open Explorer: {e}"))?;
    Ok(())
}

async fn api_open_path(
    Json(req): Json<OpenPathRequest>,
) -> Result<StatusCode, (StatusCode, Json<ErrorBody>)> {
    let trimmed = req.path.trim();
    if trimmed.is_empty() {
        return Err(err_json(StatusCode::BAD_REQUEST, "Path is empty."));
    }
    let path = PathBuf::from(trimmed);
    let target = if path.exists() {
        path
    } else if req.reveal_file
        && let Some(parent) = path.parent()
        && parent.exists()
    {
        parent.to_path_buf()
    } else {
        return Err(err_json(
            StatusCode::NOT_FOUND,
            format!("Path does not exist: {trimmed}"),
        ));
    };

    #[cfg(windows)]
    {
        let reveal = req.reveal_file && target.is_file();
        tokio::task::spawn_blocking(move || {
            if reveal {
                reveal_file_in_explorer(&target)
            } else {
                let folder = if target.is_file() {
                    target.parent().unwrap_or(&target)
                } else {
                    target.as_path()
                };
                let normalized = normalize_windows_path(folder);
                std::process::Command::new("explorer")
                    .arg(normalized)
                    .spawn()
                    .map(|_| ())
                    .map_err(|e| format!("Failed to open Explorer: {e}"))
            }
        })
        .await
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, format!("Explorer task failed: {e}")))?
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    }

    Ok(StatusCode::NO_CONTENT)
}

fn open_release_url_in_browser(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    let allowed_prefix = format!("https://github.com/{GITHUB_REPO}");
    if !trimmed.starts_with(&allowed_prefix) {
        return Err("Only GitHub release URLs for this app can be opened.".to_string());
    }

    #[cfg(windows)]
    {
        std::process::Command::new("explorer")
            .arg(trimmed)
            .spawn()
            .map_err(|e| format!("Failed to open browser: {e}"))?;
    }

    Ok(())
}

/// Performs a read-only GitHub Releases check. Never downloads or overwrites executables.
async fn check_app_update_once(
    state: &AppState,
    open_browser_if_available: bool,
    log_when_up_to_date: bool,
) {
    state.set_app_update(AppUpdateStatus::checking());

    match fetch_latest_release(&state.http_client).await {
        Ok(Some(release)) if is_newer_version(CURRENT_VERSION, &release.version) => {
            state.set_app_update(AppUpdateStatus::available(
                release.version.clone(),
                release.release_url.clone(),
            ));
            if open_browser_if_available {
                state.emit_log(
                    format!(
                        "App update available: v{} -> v{}. Opening GitHub Releases in your browser...",
                        CURRENT_VERSION, release.version
                    ),
                    "info",
                );
                if let Err(e) = open_release_url_in_browser(&release.release_url) {
                    state.emit_log(format!("Could not open release page: {e}"), "warn");
                }
            } else {
                state.emit_log(
                    format!(
                        "New version available: Media Downloader v{} (current: v{}). Click 'Update' in the top bar to open the release page and update yt-dlp.",
                        release.version, CURRENT_VERSION
                    ),
                    "info",
                );
            }
        }
        Ok(release_opt) => {
            let latest = release_opt.map(|r| r.version);
            state.set_app_update(AppUpdateStatus::up_to_date(latest));
            if log_when_up_to_date {
                state.emit_log(
                    format!("Media Downloader is up to date (v{CURRENT_VERSION})."),
                    "success",
                );
            }
        }
        Err(e) => {
            state.set_app_update(AppUpdateStatus::up_to_date(None));
            state.emit_log(format!("App update check skipped: {e}"), "muted");
        }
    }
}

/// Runs a non-blocking read-only GitHub Releases check in the background.
pub fn spawn_app_update_check(state: Arc<AppState>, open_browser_if_available: bool) {
    if state
        .app_update_busy
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }

    tokio::spawn(async move {
        struct ResetFlag(Arc<AppState>);
        impl Drop for ResetFlag {
            fn drop(&mut self) {
                self.0.app_update_busy.store(false, Ordering::SeqCst);
            }
        }
        let _reset = ResetFlag(state.clone());

        check_app_update_once(&state, open_browser_if_available, open_browser_if_available).await;
    });
}

/// Runs dependency bootstrap (yt-dlp, ffmpeg/ffprobe, deno) in the background.
pub fn spawn_bootstrap_task(state: Arc<AppState>, auto_startup: bool) {
    tokio::spawn(async move {
        {
            let mut busy = state.deps_busy.write().await;
            if *busy {
                return;
            }
            *busy = true;
        }

        let mut status = probe_dependencies(true).await;
        let missing_any = status.yt_dlp.is_none()
            || status.ffmpeg.is_none()
            || status.ffprobe.is_none()
            || status.js_runtime.is_none();

        if !missing_any && auto_startup {
            *state.deps_busy.write().await = false;
            status.busy = false;
            state.emit(ServerEvent::Deps { status });
            return;
        }

        state.emit(ServerEvent::Deps { status });

        let st_log = state.clone();
        let res = ensure_dependencies(&state.http_client, move |line, level| {
            st_log.emit_log(line, level);
        })
        .await;

        if let Err(e) = res {
            state.emit_log(format!("Dependency setup error: {e}"), "error");
        } else {
            state.emit_log("All dependencies are ready.", "success");
        }

        *state.deps_busy.write().await = false;
        let final_status = probe_dependencies(false).await;
        state.emit(ServerEvent::Deps {
            status: final_status,
        });
    });
}

async fn api_bootstrap_deps(State(state): State<Arc<AppState>>) -> StatusCode {
    spawn_bootstrap_task(state, false);
    StatusCode::ACCEPTED
}

async fn api_update_ytdlp(
    State(state): State<Arc<AppState>>,
) -> Result<StatusCode, (StatusCode, Json<ErrorBody>)> {
    if state.active_job.lock().await.is_some() {
        return Err(err_json(
            StatusCode::CONFLICT,
            "Wait for the active download to finish before checking for updates.",
        ));
    }
    {
        let mut busy = state.deps_busy.write().await;
        if *busy {
            return Err(err_json(
                StatusCode::CONFLICT,
                "Update operation already in progress.",
            ));
        }
        *busy = true;
    }

    let status = probe_dependencies(true).await;
    state.emit(ServerEvent::Deps { status });

    let st = state.clone();
    tokio::spawn(async move {
        // 1. Check GitHub Releases for a newer app version (opens release page if newer).
        if st
            .app_update_busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            check_app_update_once(&st, true, true).await;
            st.app_update_busy.store(false, Ordering::SeqCst);
        }

        // 2. Update yt-dlp if present (or install latest standalone binary).
        let st_log = st.clone();
        if let Err(e) = run_yt_dlp_update(&st.http_client, move |line, level| {
            st_log.emit_log(line, level);
        })
        .await
        {
            st.emit_log(format!("yt-dlp update failed: {e}"), "error");
        }
        *st.deps_busy.write().await = false;
        let final_status = probe_dependencies(false).await;
        st.emit(ServerEvent::Deps {
            status: final_status,
        });
    });

    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize)]
struct InspectRequest {
    url: String,
}

async fn api_inspect(
    State(state): State<Arc<AppState>>,
    Json(req): Json<InspectRequest>,
) -> Result<Json<MediaInfo>, (StatusCode, Json<ErrorBody>)> {
    let Some(yt_dlp) = find_executable("yt-dlp.exe") else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "yt-dlp.exe is not installed yet. Wait for setup to complete or click Install Dependencies.",
        ));
    };

    let url = req.url.trim().to_string();
    state.emit_log(format!("Inspecting URL: {url}"), "info");

    let (mut info, preview_candidates) = inspect_url(&yt_dlp, &url)
        .await
        .map_err(|e| {
            state.emit_log(format!("Inspect failed: {e}"), "error");
            err_json(StatusCode::BAD_GATEWAY, e)
        })?;

    let (video_stream, audio_stream) = tokio::join!(
        select_playable_preview(&state.http_client, preview_candidates.video),
        select_playable_preview(&state.http_client, preview_candidates.audio),
    );

    if let Some(src) = video_stream {
        let kind = src.kind;
        let url = register_preview_source(&state, src).await;
        info.preview_video_url = Some(url);
        info.preview_video_kind = Some(kind);
    }

    if let Some(src) = audio_stream {
        let kind = src.kind;
        let url = register_preview_source(&state, src).await;
        info.preview_audio_url = Some(url);
        info.preview_audio_kind = Some(kind);
    }

    let dur_text = info
        .duration
        .map(crate::ytdlp::format_ytdlp_timestamp)
        .unwrap_or_else(|| "unknown".into());
    state.emit_log(
        format!("Loaded: \"{}\" (duration: {dur_text})", info.title),
        "success",
    );

    Ok(Json(info))
}

async fn register_preview_source(state: &Arc<AppState>, source: PreviewStreamSource) -> String {
    let token = uuid::Uuid::new_v4().to_string();
    match source.kind {
        PreviewStreamKind::Direct => {
            state.preview_streams.write().await.insert(token.clone(), source);
            format!("/api/proxy-media/{token}")
        }
        PreviewStreamKind::Hls => {
            state.hls_sessions.write().await.insert(
                token.clone(),
                Arc::new(Mutex::new(HlsSession::new(source.url, source.headers))),
            );
            format!("/api/proxy-hls/{token}/master.m3u8")
        }
    }
}

fn apply_upstream_headers(
    mut req: reqwest::RequestBuilder,
    headers: &HashMap<String, String>,
) -> reqwest::RequestBuilder {
    for (k, v) in headers {
        let lower = k.to_ascii_lowercase();
        if lower == "host" || lower == "accept-encoding" || lower == "range" {
            continue;
        }
        req = req.header(k.as_str(), v.as_str());
    }
    req
}

/// Probes ranked preview candidates and returns the first playable stream:
/// - Direct HTTP(S): tiny `Range: bytes=0-1023` check returning HTTP 200/206.
/// - HLS `.m3u8`: fetches manifest and verifies HTTP 200 + `#EXTM3U` header.
async fn select_playable_preview(
    client: &reqwest::Client,
    candidates: Vec<PreviewStreamSource>,
) -> Option<PreviewStreamSource> {
    for candidate in candidates {
        let mut req = apply_upstream_headers(
            client.get(&candidate.url).timeout(Duration::from_secs(5)),
            &candidate.headers,
        );
        if candidate.kind == PreviewStreamKind::Direct {
            req = req.header(header::RANGE, "bytes=0-1023");
        }
        if let Ok(resp) = req.send().await {
            if !resp.status().is_success() {
                continue;
            }
            match candidate.kind {
                PreviewStreamKind::Direct => return Some(candidate),
                PreviewStreamKind::Hls => {
                    if let Ok(body) = resp.text().await
                        && body.trim_start().starts_with("#EXTM3U")
                    {
                        return Some(candidate);
                    }
                }
            }
        }
    }
    None
}

async fn api_proxy_hls_master(
    State(state): State<Arc<AppState>>,
    AxumPath(token): AxumPath<String>,
) -> Response {
    let Some(session_arc) = state.hls_sessions.read().await.get(&token) else {
        return (StatusCode::NOT_FOUND, "HLS preview session expired or not found").into_response();
    };

    let (root_url, headers) = {
        let sess = session_arc.lock().await;
        (sess.root_url.clone(), sess.headers.clone())
    };

    fetch_and_proxy_hls_resource(&state, &token, &session_arc, &root_url, &headers, None, true)
        .await
}

async fn api_proxy_hls_item(
    State(state): State<Arc<AppState>>,
    AxumPath((token, item_id)): AxumPath<(String, String)>,
    req_headers: HeaderMap,
) -> Response {
    let Some(session_arc) = state.hls_sessions.read().await.get(&token) else {
        return (StatusCode::NOT_FOUND, "HLS preview session expired or not found").into_response();
    };

    let (target_url, headers) = {
        let sess = session_arc.lock().await;
        let Some(url) = sess.id_to_url.get(&item_id).cloned() else {
            return (StatusCode::NOT_FOUND, "HLS preview item not found").into_response();
        };
        (url, sess.headers.clone())
    };

    fetch_and_proxy_hls_resource(
        &state,
        &token,
        &session_arc,
        &target_url,
        &headers,
        Some(&req_headers),
        false,
    )
    .await
}

async fn fetch_and_proxy_hls_resource(
    state: &Arc<AppState>,
    token: &str,
    session_arc: &Arc<Mutex<HlsSession>>,
    target_url: &str,
    headers: &HashMap<String, String>,
    req_headers: Option<&HeaderMap>,
    force_playlist: bool,
) -> Response {
    let mut upstream_req = apply_upstream_headers(state.http_client.get(target_url), headers);
    if !force_playlist
        && let Some(hdrs) = req_headers
        && let Some(range) = hdrs.get(header::RANGE)
        && let Ok(r_str) = range.to_str()
    {
        upstream_req = upstream_req.header(header::RANGE, r_str);
    }

    let upstream = match upstream_req.send().await {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("Failed fetching HLS stream: {e}"),
            )
                .into_response();
        }
    };

    let status = StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::OK);
    let content_type = upstream
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    if !status.is_success() {
        return (status, format!("Upstream returned HTTP {}", status.as_u16())).into_response();
    }

    if force_playlist || is_hls_playlist_response(target_url, &content_type) {
        let Ok(bytes) = upstream.bytes().await else {
            return (StatusCode::BAD_GATEWAY, "Failed reading HLS playlist").into_response();
        };
        if let Ok(text) = std::str::from_utf8(&bytes)
            && text.trim_start().starts_with("#EXTM3U")
        {
            let rewritten = {
                let mut sess = session_arc.lock().await;
                rewrite_hls_playlist(text, target_url, token, &mut sess)
            };
            let mut resp_headers = HeaderMap::new();
            resp_headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/vnd.apple.mpegurl; charset=utf-8"),
            );
            resp_headers.insert(
                HeaderName::from_static("cache-control"),
                HeaderValue::from_static("no-store"),
            );
            return (StatusCode::OK, resp_headers, rewritten).into_response();
        }

        let mut resp_headers = HeaderMap::new();
        if let Ok(val) = HeaderValue::from_str(if content_type.is_empty() {
            "application/octet-stream"
        } else {
            &content_type
        }) {
            resp_headers.insert(header::CONTENT_TYPE, val);
        }
        return (status, resp_headers, bytes).into_response();
    }

    let mut resp_headers = HeaderMap::new();
    for hname in [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::ACCEPT_RANGES,
    ] {
        if let Some(val) = upstream.headers().get(&hname) {
            resp_headers.insert(hname, val.clone());
        }
    }
    resp_headers.insert(
        HeaderName::from_static("cache-control"),
        HeaderValue::from_static("no-store"),
    );

    let body = Body::from_stream(upstream.bytes_stream());
    (status, resp_headers, body).into_response()
}

fn is_hls_playlist_response(target_url: &str, content_type: &str) -> bool {
    let ct_lower = content_type.to_ascii_lowercase();
    if ct_lower.contains("mpegurl") || ct_lower.contains("m3u8") {
        return true;
    }
    let path_only = target_url.split('?').next().unwrap_or(target_url);
    let path_lower = path_only.to_ascii_lowercase();
    if path_lower.ends_with(".ts")
        || path_lower.ends_with(".m4s")
        || path_lower.ends_with(".mp4")
        || path_lower.ends_with(".aac")
    {
        return false;
    }
    path_lower.ends_with(".m3u8")
        || path_lower.contains("/hls_playlist/")
        || path_lower.contains("/hls_variant/")
}

fn resolve_hls_url(base_url: &str, candidate: &str) -> String {
    let trimmed = candidate.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return trimmed.to_string();
    }
    reqwest::Url::parse(base_url)
        .ok()
        .and_then(|base| base.join(trimmed).ok())
        .map(|u| u.to_string())
        .unwrap_or_else(|| trimmed.to_string())
}

fn rewrite_uri_attributes(
    line: &str,
    base_url: &str,
    token: &str,
    session: &mut HlsSession,
) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(idx) = rest.find("URI=\"") {
        out.push_str(&rest[..idx + 5]);
        let after_quote = &rest[idx + 5..];
        if let Some(end_quote) = after_quote.find('"') {
            let raw_uri = &after_quote[..end_quote];
            let resolved = resolve_hls_url(base_url, raw_uri);
            let id = session.register_url(resolved);
            out.push_str(&format!("/api/proxy-hls/{token}/item/{id}"));
            out.push('"');
            rest = &after_quote[end_quote + 1..];
        } else {
            out.push_str(after_quote);
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn stream_inf_height(line: &str) -> Option<u32> {
    let idx = line.find("RESOLUTION=")?;
    let rest = &line[idx + "RESOLUTION=".len()..];
    let token = rest.split(',').next()?;
    let (_, h) = token.split_once('x')?;
    h.trim().parse::<u32>().ok()
}

/// Rewrites an HLS master or media playlist so all child playlists & segments flow through our
/// local proxy. For master playlists that offer H.264 (`avc1`) variants alongside VP9/AV1,
/// keeps H.264 variants (capped at <=1080p when available) for instant, glitch-free playback in
/// WebView2 / `hls.js`.
fn rewrite_hls_playlist(
    content: &str,
    base_url: &str,
    token: &str,
    session: &mut HlsSession,
) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let has_avc1 = lines
        .iter()
        .any(|l| l.starts_with("#EXT-X-STREAM-INF:") && l.contains("avc1"));
    let has_avc1_hd_or_lower = lines.iter().any(|l| {
        l.starts_with("#EXT-X-STREAM-INF:")
            && l.contains("avc1")
            && stream_inf_height(l).is_none_or(|h| h <= 1080)
    });

    let mut out = Vec::with_capacity(lines.len());
    let mut skip_next_url = false;

    for raw_line in lines {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();

        if skip_next_url {
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                skip_next_url = false;
                continue;
            }
            if !trimmed.is_empty() {
                skip_next_url = false;
            }
        }

        if trimmed.is_empty() {
            continue;
        }

        if trimmed.starts_with("#EXT-X-STREAM-INF:") && has_avc1 {
            let is_avc1 = trimmed.contains("avc1");
            let too_high = has_avc1_hd_or_lower
                && stream_inf_height(trimmed).is_some_and(|h| h > 1080);
            if !is_avc1 || too_high {
                skip_next_url = true;
                continue;
            }
        }

        if trimmed.starts_with('#') {
            if trimmed.contains("URI=\"") {
                out.push(rewrite_uri_attributes(line, base_url, token, session));
            } else {
                out.push(line.to_string());
            }
        } else {
            let resolved = resolve_hls_url(base_url, trimmed);
            let id = session.register_url(resolved);
            out.push(format!("/api/proxy-hls/{token}/item/{id}"));
        }
    }

    out.join("\n") + "\n"
}

/// Proxies direct preview media streams with Range request support so HTML5 `<video>`/`<audio>`
/// can scrub any non-YouTube or non-embeddable video smoothly without CORS/header restrictions.
async fn api_proxy_media(
    State(state): State<Arc<AppState>>,
    AxumPath(token): AxumPath<String>,
    req_headers: HeaderMap,
) -> Response {
    let Some(source) = state.preview_streams.read().await.get(&token) else {
        return (StatusCode::NOT_FOUND, "Preview stream expired or not found").into_response();
    };

    let mut upstream_req = apply_upstream_headers(state.http_client.get(&source.url), &source.headers);
    if let Some(range) = req_headers.get(header::RANGE)
        && let Ok(r_str) = range.to_str()
    {
        upstream_req = upstream_req.header(header::RANGE, r_str);
    }

    let upstream = match upstream_req.send().await {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("Failed fetching preview stream: {e}"),
            )
                .into_response();
        }
    };

    let status = StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::OK);
    if !status.is_success() {
        state.emit_log(
            format!("Preview proxy received HTTP {} from upstream.", status.as_u16()),
            "muted",
        );
    }
    let mut resp_headers = HeaderMap::new();

    for hname in [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::ACCEPT_RANGES,
    ] {
        if let Some(val) = upstream.headers().get(&hname) {
            resp_headers.insert(hname, val.clone());
        }
    }

    if !resp_headers.contains_key(header::CONTENT_TYPE)
        && let Ok(val) = HeaderValue::from_str(&source.mime_type)
    {
        resp_headers.insert(header::CONTENT_TYPE, val);
    }
    if !resp_headers.contains_key(header::ACCEPT_RANGES) {
        resp_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    }
    resp_headers.insert(
        HeaderName::from_static("cache-control"),
        HeaderValue::from_static("no-store"),
    );

    let body = Body::from_stream(upstream.bytes_stream());
    (status, resp_headers, body).into_response()
}

#[derive(Serialize)]
struct StartDownloadResponse {
    job_id: String,
    command: String,
}

async fn api_start_download(
    State(state): State<Arc<AppState>>,
    Json(req): Json<DownloadRequest>,
) -> Result<Json<StartDownloadResponse>, (StatusCode, Json<ErrorBody>)> {
    if req.url.trim().is_empty() {
        return Err(err_json(StatusCode::BAD_REQUEST, "Please enter a media URL."));
    }

    let Some(yt_dlp) = find_executable("yt-dlp.exe") else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "yt-dlp.exe is not installed yet.",
        ));
    };

    let normalized_crop = match &req.crop {
        Some(c) => normalize_crop(c).map_err(|e| err_json(StatusCode::BAD_REQUEST, e))?,
        None => None,
    };

    let output_dir = if req.output_dir.trim().is_empty() {
        state.settings.read().await.output_dir.clone()
    } else {
        req.output_dir.trim().to_string()
    };

    if let Err(e) = tokio::fs::create_dir_all(&output_dir).await {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            format!("Cannot create output directory '{output_dir}': {e}"),
        ));
    }

    let mut clean_req = req.clone();
    clean_req.output_dir = output_dir.clone();

    let args = build_download_args(&clean_req, normalized_crop.as_ref());
    let display_cmd = format!("yt-dlp {}", format_cmd_for_log(&args));

    let job_id = uuid::Uuid::new_v4().to_string();

    {
        let mut guard = state.active_job.lock().await;
        if guard.is_some() {
            return Err(err_json(
                StatusCode::CONFLICT,
                "A download is already running. Cancel it or wait for it to finish.",
            ));
        }
        *guard = Some(ActiveProcess {
            job_id: job_id.clone(),
            command: display_cmd.clone(),
            pid: None,
            cancelled: false,
        });
    }

    // Persist chosen mode / audio_profile / output_dir / exact_cut automatically
    {
        let mut s = state.settings.write().await;
        s.output_dir = output_dir.clone();
        s.mode = clean_req.mode;
        s.audio_profile = clean_req.audio_profile;
        if let Some(c) = &clean_req.crop {
            s.exact_cut = c.exact_cut;
        }
        let _ = save_settings(&s);
    }

    let clip_duration = normalized_crop
        .as_ref()
        .and_then(|c| c.end_secs.map(|end| (end - c.start_secs).max(0.1)));

    let st = state.clone();
    let job_id_bg = job_id.clone();
    let display_cmd_bg = display_cmd.clone();

    tokio::spawn(async move {
        st.emit(ServerEvent::DownloadStarted {
            job_id: job_id_bg.clone(),
            command: display_cmd_bg.clone(),
        });
        st.emit_log(format!("> {display_cmd_bg}"), "cmd");

        let outcome = run_streaming_process(
            &st,
            &job_id_bg,
            &yt_dlp,
            &args,
            Path::new(&output_dir),
            clip_duration,
        )
        .await;

        let mut final_success = outcome.success;
        let mut final_exit_code = outcome.exit_code;
        let mut final_output_path = outcome.output_path.clone();
        let mut final_error = outcome.error.clone();

        // Automatic fallback: when `--download-sections` fails because the remote server
        // rejected FFmpeg's direct HTTP request (e.g., YouTube 403 Forbidden), download with
        // yt-dlp's own resilient downloader into a temp folder and trim locally with FFmpeg.
        let cancelled_after_first = is_job_cancelled(&st).await;
        if !final_success
            && !cancelled_after_first
            && outcome.saw_remote_http_error
            && let Some(ref crop) = normalized_crop
            && let Some(ffmpeg) = find_executable("ffmpeg.exe")
        {
            // Clean up any stray sidecar thumbnail yt-dlp wrote before FFmpeg failed.
            for leftover in &outcome.written_thumbnails {
                let _ = tokio::fs::remove_file(leftover).await;
            }

            st.emit_log(
                "FFmpeg received HTTP 403/access denied opening the remote stream for --download-sections.",
                "warn",
            );
            st.emit_log(
                "Falling back to full download via yt-dlp + local FFmpeg trim (tip: keep yt-dlp updated for faster direct section downloads)...",
                "info",
            );

            let tmp_dir = Path::new(&output_dir)
                .join(format!(".ytdl_trim_{}", uuid::Uuid::new_v4()));
            if let Err(e) = tokio::fs::create_dir_all(&tmp_dir).await {
                final_error = Some(format!("Fallback temp folder error: {e}"));
            } else {
                let mut full_req = clean_req.clone();
                full_req.output_dir = tmp_dir.to_string_lossy().into_owned();
                let mut full_args = build_download_args(&full_req, None);
                // Insert --no-playlist before `--` so fallback downloads just the single target media.
                if let Some(sep_idx) = full_args.iter().position(|a| a == "--") {
                    full_args.insert(sep_idx, "--no-playlist".into());
                }

                st.emit_log(format!("> yt-dlp {}", format_cmd_for_log(&full_args)), "cmd");
                let dl_outcome = run_streaming_process(
                    &st,
                    &job_id_bg,
                    &yt_dlp,
                    &full_args,
                    &tmp_dir,
                    None,
                )
                .await;

                if dl_outcome.success && !is_job_cancelled(&st).await {
                    match resolve_downloaded_media_file(&tmp_dir, dl_outcome.output_path.as_deref())
                    {
                        Some(downloaded_file) => {
                            let dest_file = build_trimmed_destination(
                                Path::new(&output_dir),
                                &downloaded_file,
                                &crop.filename_tag,
                            );
                            let trim_args = build_local_trim_args(
                                &downloaded_file,
                                &dest_file,
                                crop,
                                clean_req.mode,
                            );
                            st.emit_log(
                                format!("> ffmpeg {}", format_cmd_for_log(&trim_args)),
                                "cmd",
                            );
                            let trim_outcome = run_streaming_process(
                                &st,
                                &job_id_bg,
                                &ffmpeg,
                                &trim_args,
                                Path::new(&output_dir),
                                clip_duration,
                            )
                            .await;

                            final_success = trim_outcome.success;
                            final_exit_code = trim_outcome.exit_code;
                            if trim_outcome.success {
                                final_output_path =
                                    Some(dest_file.to_string_lossy().into_owned());
                                final_error = None;
                            } else {
                                final_error = trim_outcome.error.or_else(|| {
                                    Some(format!(
                                        "Local FFmpeg trim exited with code {}",
                                        trim_outcome.exit_code.unwrap_or(-1)
                                    ))
                                });
                            }
                        }
                        None => {
                            final_success = false;
                            final_error = Some(
                                "Fallback download succeeded, but the downloaded media file could not be located."
                                    .into(),
                            );
                        }
                    }
                } else {
                    final_success = false;
                    final_exit_code = dl_outcome.exit_code;
                    final_error = dl_outcome.error.or_else(|| {
                        Some(format!(
                            "Fallback yt-dlp exited with code {}",
                            dl_outcome.exit_code.unwrap_or(-1)
                        ))
                    });
                }

                let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
            }
        }

        let was_cancelled = {
            let mut guard = st.active_job.lock().await;
            let c = guard.as_ref().is_some_and(|a| a.cancelled);
            *guard = None;
            c
        };

        if was_cancelled {
            st.emit_log("Download cancelled by user.", "warn");
            st.emit(ServerEvent::DownloadFinished {
                job_id: job_id_bg,
                success: false,
                cancelled: true,
                exit_code: final_exit_code,
                output_path: None,
                error: None,
            });
        } else if final_success {
            let verified_path = final_output_path.and_then(|p| verify_output_file_path(&p));
            st.emit_log("Download completed successfully!", "success");
            st.emit(ServerEvent::DownloadFinished {
                job_id: job_id_bg,
                success: true,
                cancelled: false,
                exit_code: final_exit_code,
                output_path: verified_path,
                error: None,
            });
        } else {
            let msg = final_error.unwrap_or_else(|| {
                format!("yt-dlp exited with code {}", final_exit_code.unwrap_or(-1))
            });
            st.emit_log(msg.clone(), "error");
            st.emit(ServerEvent::DownloadFinished {
                job_id: job_id_bg,
                success: false,
                cancelled: false,
                exit_code: final_exit_code,
                output_path: None,
                error: Some(msg),
            });
        }
    });

    Ok(Json(StartDownloadResponse {
        job_id,
        command: display_cmd,
    }))
}

struct ProcessOutcome {
    success: bool,
    exit_code: Option<i32>,
    output_path: Option<String>,
    saw_remote_http_error: bool,
    written_thumbnails: Vec<PathBuf>,
    error: Option<String>,
}

async fn is_job_cancelled(state: &Arc<AppState>) -> bool {
    state
        .active_job
        .lock()
        .await
        .as_ref()
        .is_some_and(|a| a.cancelled)
}

fn format_cmd_for_log(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.contains(' ') || a.contains('>') || a.contains('*') {
                format!("\"{a}\"")
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_written_thumbnail_path(line: &str) -> Option<PathBuf> {
    let trimmed = line.trim();
    if let Some(idx) = trimmed.find("Writing video thumbnail") {
        let rest = &trimmed[idx..];
        if let Some(to_idx) = rest.find(" to: ") {
            let p = rest[to_idx + 5..].trim();
            if !p.is_empty() {
                return Some(PathBuf::from(p));
            }
        }
    }
    None
}

fn resolve_downloaded_media_file(dir: &Path, hinted: Option<&str>) -> Option<PathBuf> {
    if let Some(h) = hinted {
        let p = PathBuf::from(h);
        if p.is_file() {
            return Some(p);
        }
    }
    let entries = std::fs::read_dir(dir).ok()?;
    let mut best: Option<(u64, PathBuf)> = None;
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(ext.as_str(), "webp" | "jpg" | "jpeg" | "png" | "part" | "ytdl" | "json") {
            continue;
        }
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if best.as_ref().is_none_or(|(best_sz, _)| size > *best_sz) {
            best = Some((size, p));
        }
    }
    best.map(|(_, p)| p)
}

fn verify_output_file_path(raw: &str) -> Option<String> {
    let p = PathBuf::from(raw);
    if p.is_file() {
        return Some(p.to_string_lossy().into_owned());
    }
    // If yt-dlp remuxed or converted the file after our last matched log line (e.g. `.webm` -> `.mp4`),
    // check common final media extensions sharing the same stem.
    for ext in ["mp4", "m4a", "opus", "mp3", "flac", "webm", "mkv"] {
        let alt = p.with_extension(ext);
        if alt.is_file() {
            return Some(alt.to_string_lossy().into_owned());
        }
    }
    None
}

fn build_trimmed_destination(output_dir: &Path, source_file: &Path, filename_tag: &str) -> PathBuf {
    let stem = source_file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let ext = source_file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mp4");
    output_dir.join(format!("{stem} [{filename_tag}].{ext}"))
}

async fn run_streaming_process(
    st: &Arc<AppState>,
    job_id: &str,
    exe: &Path,
    args: &[String],
    cwd: &Path,
    clip_duration: Option<f64>,
) -> ProcessOutcome {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .current_dir(cwd)
        .env("PATH", enriched_path_env())
        .env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return ProcessOutcome {
                success: false,
                exit_code: None,
                output_path: None,
                saw_remote_http_error: false,
                written_thumbnails: Vec::new(),
                error: Some(format!("Failed to start {}: {e}", exe.display())),
            };
        }
    };

    let pid = child.id();
    {
        let mut guard = st.active_job.lock().await;
        if let Some(active) = guard.as_mut() {
            active.pid = pid;
        }
    }

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let last_output_path = Arc::new(std::sync::Mutex::new(None::<String>));
    let written_thumbs = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
    let saw_remote_err = Arc::new(AtomicBool::new(false));
    let cwd_str = cwd.to_string_lossy().into_owned();

    let st_out = st.clone();
    let job_out = job_id.to_string();
    let out_dir_1 = cwd_str.clone();
    let path_out = last_output_path.clone();
    let thumbs_out = written_thumbs.clone();
    let remote_out = saw_remote_err.clone();
    let out_task = tokio::spawn(async move {
        if let Some(reader) = stdout {
            stream_lines_cr_lf(reader, |line| {
                if is_ffmpeg_remote_http_error(&line) {
                    remote_out.store(true, Ordering::Relaxed);
                }
                if let Some(thumb) = parse_written_thumbnail_path(&line)
                    && let Ok(mut guard) = thumbs_out.lock()
                {
                    guard.push(thumb);
                }
                if let Some(progress) = parse_progress_line(&line, clip_duration) {
                    st_out.emit(ServerEvent::Progress {
                        job_id: job_out.clone(),
                        progress,
                    });
                }
                if let Some(p) = parse_output_path(&line, &out_dir_1)
                    && let Ok(mut guard) = path_out.lock()
                {
                    *guard = Some(p);
                }
                st_out.emit_log(line, "stdout");
            })
            .await;
        }
    });

    let st_err = st.clone();
    let job_err = job_id.to_string();
    let out_dir_2 = cwd_str;
    let path_err = last_output_path.clone();
    let remote_err = saw_remote_err.clone();
    let err_task = tokio::spawn(async move {
        if let Some(reader) = stderr {
            stream_lines_cr_lf(reader, |line| {
                if is_ffmpeg_remote_http_error(&line) {
                    remote_err.store(true, Ordering::Relaxed);
                }
                if let Some(progress) = parse_progress_line(&line, clip_duration) {
                    st_err.emit(ServerEvent::Progress {
                        job_id: job_err.clone(),
                        progress,
                    });
                }
                if let Some(p) = parse_output_path(&line, &out_dir_2)
                    && let Ok(mut guard) = path_err.lock()
                {
                    *guard = Some(p);
                }
                let level = if line.starts_with("ERROR:") {
                    "error"
                } else if line.starts_with("WARNING:") {
                    "warn"
                } else {
                    "stderr"
                };
                st_err.emit_log(line, level);
            })
            .await;
        }
    });

    let status = child.wait().await;
    let _ = out_task.await;
    let _ = err_task.await;

    let detected_path = last_output_path.lock().ok().and_then(|g| g.clone());
    let thumbs = written_thumbs
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let remote_flag = saw_remote_err.load(Ordering::Relaxed);

    match status {
        Ok(exit_status) => ProcessOutcome {
            success: exit_status.success(),
            exit_code: exit_status.code(),
            output_path: detected_path,
            saw_remote_http_error: remote_flag,
            written_thumbnails: thumbs,
            error: None,
        },
        Err(e) => ProcessOutcome {
            success: false,
            exit_code: None,
            output_path: None,
            saw_remote_http_error: remote_flag,
            written_thumbnails: thumbs,
            error: Some(format!("Failed waiting for {}: {e}", exe.display())),
        },
    }
}

async fn api_cancel_download(State(state): State<Arc<AppState>>) -> StatusCode {
    let pid = {
        let mut guard = state.active_job.lock().await;
        if let Some(active) = guard.as_mut() {
            active.cancelled = true;
            active.pid
        } else {
            return StatusCode::NO_CONTENT;
        }
    };

    state.emit_log("Cancelling active download...", "warn");
    if let Some(pid) = pid {
        kill_process_tree(pid).await;
    }
    StatusCode::ACCEPTED
}

async fn api_events(
    State(state): State<Arc<AppState>>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.events_tx.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(|msg| match msg {
        Ok(event) => {
            let json = serde_json::to_string(&event).ok()?;
            Some(Ok(Event::default().data(json)))
        }
        Err(_) => None,
    });

    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

#[derive(Serialize)]
struct ErrorBody {
    error: String,
}

fn err_json(status: StatusCode, msg: impl Into<String>) -> (StatusCode, Json<ErrorBody>) {
    (status, Json(ErrorBody { error: msg.into() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_hls_playlist_response_distinguishes_youtube_ts_segments() {
        assert!(!is_hls_playlist_response(
            "https://rr4.googlevideo.com/videoplayback/playlist/index.m3u8/govp/slices=0-100/file/seg.ts",
            "application/octet-stream"
        ));
        assert!(is_hls_playlist_response(
            "https://manifest.googlevideo.com/api/manifest/hls_playlist/expire/123/index.m3u8",
            "application/vnd.apple.mpegurl"
        ));
        assert!(is_hls_playlist_response(
            "https://example.com/live/master.m3u8?token=abc",
            ""
        ));
    }

    #[test]
    fn test_rewrite_hls_playlist_filters_vp9_and_rewrites_urls() {
        let master = "\
#EXTM3U
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"234\",URI=\"https://manifest.googlevideo.com/audio/234/index.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=1461249,CODECS=\"avc1.4D401F,mp4a.40.2\",RESOLUTION=854x480,AUDIO=\"234\"
https://manifest.googlevideo.com/video/231/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=20256111,CODECS=\"vp09.00.51.08,mp4a.40.2\",RESOLUTION=3840x2160,AUDIO=\"234\"
https://manifest.googlevideo.com/video/628/index.m3u8
";
        let mut sess = HlsSession::new(
            "https://manifest.googlevideo.com/master.m3u8".into(),
            HashMap::new(),
        );
        let rewritten = rewrite_hls_playlist(
            master,
            "https://manifest.googlevideo.com/master.m3u8",
            "tok1",
            &mut sess,
        );

        assert!(rewritten.contains("URI=\"/api/proxy-hls/tok1/item/1\""));
        assert!(rewritten.contains("/api/proxy-hls/tok1/item/2"));
        assert!(rewritten.contains("avc1.4D401F"));
        assert!(!rewritten.contains("vp09"));
        assert!(!rewritten.contains("video/628"));
        assert_eq!(
            sess.id_to_url.get("1").map(|s| s.as_str()),
            Some("https://manifest.googlevideo.com/audio/234/index.m3u8")
        );
        assert_eq!(
            sess.id_to_url.get("2").map(|s| s.as_str()),
            Some("https://manifest.googlevideo.com/video/231/index.m3u8")
        );
    }

    #[test]
    fn test_bounded_cache_evicts_oldest_only() {
        let mut cache = BoundedCache::new(2);
        cache.insert("a".into(), 1);
        cache.insert("b".into(), 2);
        cache.insert("c".into(), 3);
        assert_eq!(cache.get("a"), None);
        assert_eq!(cache.get("b"), Some(2));
        assert_eq!(cache.get("c"), Some(3));
    }
}
