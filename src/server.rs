use crate::config::{AppSettings, enriched_path_env, load_settings, save_settings};
use crate::deps::{DependencyStatus, ensure_dependencies, find_executable, probe_dependencies, run_yt_dlp_update};
use crate::updater::{
    AppUpdateStatus, CURRENT_VERSION, GITHUB_REPO, UpdatePhase, download_and_install_update,
    fetch_latest_release, is_newer_version,
};
use crate::ytdlp::{
    DownloadRequest, MediaInfo, PreviewStreamSource, ProgressUpdate, build_download_args,
    build_local_trim_args, inspect_url, is_ffmpeg_remote_http_error, kill_process_tree,
    normalize_crop, parse_output_path, parse_progress_line, stream_lines_cr_lf,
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
use std::collections::HashMap;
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

pub struct AppState {
    pub settings: RwLock<AppSettings>,
    pub deps_busy: RwLock<bool>,
    pub app_update: std::sync::RwLock<AppUpdateStatus>,
    pub app_update_busy: AtomicBool,
    exit_handler: std::sync::RwLock<Option<Arc<dyn Fn() + Send + Sync>>>,
    pub active_job: Mutex<Option<ActiveProcess>>,
    pub preview_streams: RwLock<HashMap<String, PreviewStreamSource>>,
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
            app_update: std::sync::RwLock::new(AppUpdateStatus::initial()),
            app_update_busy: AtomicBool::new(false),
            exit_handler: std::sync::RwLock::new(None),
            active_job: Mutex::new(None),
            preview_streams: RwLock::new(HashMap::new()),
            events_tx,
            http_client,
        })
    }

    pub fn set_exit_handler<F>(&self, handler: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        if let Ok(mut guard) = self.exit_handler.write() {
            *guard = Some(Arc::new(handler));
        }
    }

    pub fn request_exit(&self) {
        if let Ok(guard) = self.exit_handler.read() {
            if let Some(ref handler) = *guard {
                handler();
                return;
            }
        }
        std::process::exit(0);
    }

    pub fn get_app_update(&self) -> AppUpdateStatus {
        self.app_update
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| AppUpdateStatus::initial())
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
        .route("/api/state", get(api_get_state))
        .route("/api/settings", post(api_save_settings))
        .route("/api/pick-folder", post(api_pick_folder))
        .route("/api/open-path", post(api_open_path))
        .route("/api/open-url", post(api_open_url))
        .route("/api/app-update/retry", post(api_retry_app_update))
        .route("/api/deps/bootstrap", post(api_bootstrap_deps))
        .route("/api/deps/update", post(api_update_ytdlp))
        .route("/api/inspect", post(api_inspect))
        .route("/api/proxy-media/{token}", get(api_proxy_media))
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

fn reject_if_updating(state: &AppState) -> Result<(), (StatusCode, Json<ErrorBody>)> {
    let upd = state.get_app_update();
    if upd.blocking {
        let target = upd
            .latest_version
            .map(|v| format!(" to v{v}"))
            .unwrap_or_default();
        return Err(err_json(
            StatusCode::LOCKED,
            format!("Media Downloader is updating{target}. Please wait for the app to restart."),
        ));
    }
    Ok(())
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
    *state.settings.write().await = payload.clone();
    Ok(Json(payload))
}

#[derive(Serialize)]
struct PickFolderResponse {
    path: Option<String>,
}

async fn api_pick_folder(
    State(state): State<Arc<AppState>>,
) -> Result<Json<PickFolderResponse>, (StatusCode, Json<ErrorBody>)> {
    reject_if_updating(&state)?;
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

    Ok(Json(PickFolderResponse { path: picked }))
}

#[derive(Deserialize)]
struct OpenPathRequest {
    path: String,
    #[serde(default)]
    reveal_file: bool,
}

async fn api_open_path(
    Json(req): Json<OpenPathRequest>,
) -> Result<StatusCode, (StatusCode, Json<ErrorBody>)> {
    let trimmed = req.path.trim();
    if trimmed.is_empty() {
        return Err(err_json(StatusCode::BAD_REQUEST, "Path is empty."));
    }
    let path = Path::new(trimmed);
    if !path.exists() {
        return Err(err_json(
            StatusCode::NOT_FOUND,
            format!("Path does not exist: {trimmed}"),
        ));
    }

    #[cfg(windows)]
    {
        let mut cmd = std::process::Command::new("explorer");
        if req.reveal_file && path.is_file() {
            cmd.arg(format!("/select,{}", trimmed));
        } else if path.is_file() {
            if let Some(parent) = path.parent() {
                cmd.arg(parent);
            } else {
                cmd.arg(trimmed);
            }
        } else {
            cmd.arg(trimmed);
        }
        cmd.spawn()
            .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to open Explorer: {e}")))?;
    }

    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct OpenUrlRequest {
    url: String,
}

async fn api_open_url(
    Json(req): Json<OpenUrlRequest>,
) -> Result<StatusCode, (StatusCode, Json<ErrorBody>)> {
    let trimmed = req.url.trim();
    let allowed_prefix = format!("https://github.com/{GITHUB_REPO}");
    if !trimmed.starts_with(&allowed_prefix) {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "Only GitHub release URLs for this app can be opened.",
        ));
    }

    #[cfg(windows)]
    {
        let mut cmd = std::process::Command::new("cmd");
        cmd.args(["/C", "start", "", trimmed]);
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.spawn()
            .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to open browser: {e}")))?;
    }

    Ok(StatusCode::NO_CONTENT)
}

/// Checks GitHub Releases on startup and automatically downloads, swaps, and restarts
/// when a newer version is published.
pub fn spawn_app_update_task(state: Arc<AppState>, auto_install: bool) {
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

        if !auto_install {
            state.set_app_update(AppUpdateStatus::up_to_date(None));
            return;
        }

        state.set_app_update(AppUpdateStatus::initial());

        let release_opt = match fetch_latest_release(&state.http_client).await {
            Ok(opt) => opt,
            Err(e) => {
                state.emit_log(format!("App update check skipped: {e}"), "muted");
                state.set_app_update(AppUpdateStatus::up_to_date(None));
                return;
            }
        };

        let Some(release) = release_opt else {
            state.set_app_update(AppUpdateStatus::up_to_date(None));
            return;
        };

        if !is_newer_version(CURRENT_VERSION, &release.version) {
            state.set_app_update(AppUpdateStatus::up_to_date(Some(release.version)));
            return;
        }

        state.emit_log(
            format!(
                "New app version available: v{} -> v{}. Starting automatic update...",
                CURRENT_VERSION, release.version
            ),
            "info",
        );

        // Lock UI and backend against downloads/conversions immediately.
        state.set_app_update(AppUpdateStatus {
            phase: UpdatePhase::Downloading,
            current_version: CURRENT_VERSION.to_string(),
            latest_version: Some(release.version.clone()),
            release_url: Some(release.release_url.clone()),
            progress_percent: Some(0.0),
            downloaded_bytes: 0,
            total_bytes: release.expected_size,
            message: format!("Downloading update v{}...", release.version),
            blocking: true,
            error: None,
        });

        // Cancel any download that may have raced in before the update check finished.
        let active_pid = {
            let mut guard = state.active_job.lock().await;
            guard.as_mut().and_then(|proc_info| {
                proc_info.cancelled = true;
                proc_info.pid
            })
        };
        if let Some(pid) = active_pid {
            kill_process_tree(pid).await;
        }

        let st_progress = state.clone();
        let rel_ver = release.version.clone();
        let rel_url = release.release_url.clone();

        let install_res = download_and_install_update(
            &state.http_client,
            &release,
            move |downloaded, total, pct| {
                let phase = if pct.is_some_and(|p| p >= 100.0) {
                    UpdatePhase::Installing
                } else {
                    UpdatePhase::Downloading
                };
                let message = match phase {
                    UpdatePhase::Installing => {
                        format!("Verifying & installing v{rel_ver}...")
                    }
                    _ => format!("Downloading update v{rel_ver}..."),
                };
                st_progress.set_app_update(AppUpdateStatus {
                    phase,
                    current_version: CURRENT_VERSION.to_string(),
                    latest_version: Some(rel_ver.clone()),
                    release_url: Some(rel_url.clone()),
                    progress_percent: pct,
                    downloaded_bytes: downloaded,
                    total_bytes: total,
                    message,
                    blocking: true,
                    error: None,
                });
            },
        )
        .await;

        match install_res {
            Ok(()) => {
                state.emit_log(
                    format!("Updated to v{}. Restarting application...", release.version),
                    "success",
                );
                state.set_app_update(AppUpdateStatus {
                    phase: UpdatePhase::Restarting,
                    current_version: CURRENT_VERSION.to_string(),
                    latest_version: Some(release.version.clone()),
                    release_url: Some(release.release_url.clone()),
                    progress_percent: Some(100.0),
                    downloaded_bytes: release.expected_size.unwrap_or(0),
                    total_bytes: release.expected_size,
                    message: format!("Update v{} installed! Restarting...", release.version),
                    blocking: true,
                    error: None,
                });
                tokio::time::sleep(Duration::from_millis(450)).await;
                state.request_exit();
                // Safety net in case the window loop doesn't exit immediately.
                tokio::time::sleep(Duration::from_millis(1500)).await;
                std::process::exit(0);
            }
            Err(e) => {
                state.emit_log(format!("Automatic app update failed: {e}"), "error");
                state.set_app_update(AppUpdateStatus {
                    phase: UpdatePhase::Failed,
                    current_version: CURRENT_VERSION.to_string(),
                    latest_version: Some(release.version.clone()),
                    release_url: Some(release.release_url.clone()),
                    progress_percent: None,
                    downloaded_bytes: 0,
                    total_bytes: release.expected_size,
                    message: format!("Failed to auto-update to v{}", release.version),
                    blocking: false,
                    error: Some(e),
                });
            }
        }
    });
}

async fn api_retry_app_update(
    State(state): State<Arc<AppState>>,
) -> Result<StatusCode, (StatusCode, Json<ErrorBody>)> {
    if state.active_job.lock().await.is_some() {
        return Err(err_json(
            StatusCode::CONFLICT,
            "Wait for the active download to finish before updating the app.",
        ));
    }
    spawn_app_update_task(state, true);
    Ok(StatusCode::ACCEPTED)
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

        let status = probe_dependencies(true).await;
        let missing_any = status.yt_dlp.is_none()
            || status.ffmpeg.is_none()
            || status.ffprobe.is_none()
            || status.js_runtime.is_none();

        if !missing_any && auto_startup {
            *state.deps_busy.write().await = false;
            let final_status = probe_dependencies(false).await;
            state.emit(ServerEvent::Deps {
                status: final_status,
            });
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

async fn api_bootstrap_deps(
    State(state): State<Arc<AppState>>,
) -> Result<StatusCode, (StatusCode, Json<ErrorBody>)> {
    reject_if_updating(&state)?;
    spawn_bootstrap_task(state, false);
    Ok(StatusCode::ACCEPTED)
}

async fn api_update_ytdlp(
    State(state): State<Arc<AppState>>,
) -> Result<StatusCode, (StatusCode, Json<ErrorBody>)> {
    reject_if_updating(&state)?;
    if state.active_job.lock().await.is_some() {
        return Err(err_json(
            StatusCode::CONFLICT,
            "Wait for the active download to finish before updating yt-dlp.",
        ));
    }
    {
        let mut busy = state.deps_busy.write().await;
        if *busy {
            return Err(err_json(
                StatusCode::CONFLICT,
                "Dependency operation already in progress.",
            ));
        }
        *busy = true;
    }

    let status = probe_dependencies(true).await;
    state.emit(ServerEvent::Deps { status });

    let st = state.clone();
    tokio::spawn(async move {
        let st_log = st.clone();
        if let Err(e) = run_yt_dlp_update(&st.http_client, move |line, level| {
            st_log.emit_log(line, level);
        })
        .await
        {
            st.emit_log(format!("Update failed: {e}"), "error");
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
    reject_if_updating(&state)?;
    let Some(yt_dlp) = find_executable("yt-dlp.exe") else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "yt-dlp.exe is not installed yet. Wait for setup to complete or click Install Dependencies.",
        ));
    };

    let url = req.url.trim().to_string();
    state.emit_log(format!("Inspecting URL: {url}"), "info");

    let (mut info, preview) = inspect_url(&yt_dlp, &url)
        .await
        .map_err(|e| {
            state.emit_log(format!("Inspect failed: {e}"), "error");
            err_json(StatusCode::BAD_GATEWAY, e)
        })?;

    if let Some(stream_src) = preview {
        let token = uuid::Uuid::new_v4().to_string();
        let mut map = state.preview_streams.write().await;
        if map.len() > 8 {
            map.clear();
        }
        map.insert(token.clone(), stream_src);
        info.preview_proxy_url = Some(format!("/api/proxy-media/{token}"));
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

/// Proxies direct preview media streams with Range request support so HTML5 `<video>`/`<audio>`
/// can scrub any non-YouTube or non-embeddable video smoothly without CORS/header restrictions.
async fn api_proxy_media(
    State(state): State<Arc<AppState>>,
    AxumPath(token): AxumPath<String>,
    req_headers: HeaderMap,
) -> Response {
    let source = {
        let map = state.preview_streams.read().await;
        map.get(&token).cloned()
    };

    let Some(source) = source else {
        return (StatusCode::NOT_FOUND, "Preview stream expired or not found").into_response();
    };

    let mut upstream_req = state.http_client.get(&source.url);
    for (k, v) in &source.headers {
        let lower = k.to_ascii_lowercase();
        if lower == "host" || lower == "accept-encoding" || lower == "range" {
            continue;
        }
        upstream_req = upstream_req.header(k.as_str(), v.as_str());
    }

    if let Some(range) = req_headers.get(header::RANGE) {
        if let Ok(r_str) = range.to_str() {
            upstream_req = upstream_req.header(header::RANGE, r_str);
        }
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

    if !resp_headers.contains_key(header::CONTENT_TYPE) {
        if let Ok(val) = HeaderValue::from_str(&source.mime_type) {
            resp_headers.insert(header::CONTENT_TYPE, val);
        }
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
    reject_if_updating(&state)?;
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
    let display_cmd = format!(
        "yt-dlp {}",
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
    );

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
            st.emit_log("Download completed successfully!", "success");
            st.emit(ServerEvent::DownloadFinished {
                job_id: job_id_bg,
                success: true,
                cancelled: false,
                exit_code: final_exit_code,
                output_path: final_output_path,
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
    let last_output_path = Arc::new(Mutex::new(None::<String>));
    let written_thumbs = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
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
                if let Some(thumb) = parse_written_thumbnail_path(&line) {
                    if let Ok(mut guard) = thumbs_out.try_lock() {
                        guard.push(thumb);
                    }
                }
                if let Some(progress) = parse_progress_line(&line, clip_duration) {
                    st_out.emit(ServerEvent::Progress {
                        job_id: job_out.clone(),
                        progress,
                    });
                }
                if let Some(p) = parse_output_path(&line, &out_dir_1) {
                    if let Ok(mut guard) = path_out.try_lock() {
                        *guard = Some(p);
                    }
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
                if let Some(p) = parse_output_path(&line, &out_dir_2) {
                    if let Ok(mut guard) = path_err.try_lock() {
                        *guard = Some(p);
                    }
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

    let detected_path = last_output_path.lock().await.clone();
    let thumbs = written_thumbs.lock().await.clone();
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
