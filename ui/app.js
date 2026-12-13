(() => {
  "use strict";

  // ---------------------------------------------------------------------------
  // State
  // ---------------------------------------------------------------------------
  const state = {
    mode: "video",
    audioProfile: "quality",
    theme: "dark",
    outputDir: "",
    exactCut: true,
    isDownloading: false,
    depsBusy: false,
    isAppUpdating: false,
    appVersion: "",
    lastReleaseUrl: null,
    lastOutputPath: null,

    // Media & Preview
    media: null,           // MediaInfo from /api/inspect
    duration: 0,           // Total media duration in seconds
    currentTime: 0,        // Live player playhead in seconds
    playerKind: "none",    // "none" | "youtube" | "html5-video" | "html5-audio"
    ytPlayer: null,
    ytApiReady: false,
    ytApiLoading: false,
    ytPendingId: null,
    inspectSeq: 0,

    // Crop Range (in seconds when duration > 0)
    cropEnabled: false,
    clipStart: 0,
    clipEnd: 0,
    clipPlaying: false,

    // Console
    logLines: [],
    autoScroll: true,
  };

  // ---------------------------------------------------------------------------
  // DOM Elements
  // ---------------------------------------------------------------------------
  const $ = (id) => document.getElementById(id);

  const el = {
    appShell: $("app-shell"),
    appVersionTag: $("app-version-tag"),
    pillYtDlp: $("pill-ytdlp"),
    pillFfmpeg: $("pill-ffmpeg"),
    pillJs: $("pill-js"),
    btnInstallDeps: $("btn-install-deps"),
    btnUpdateYtDlp: $("btn-update-ytdlp"),
    btnThemeToggle: $("btn-theme-toggle"),
    themeIconSun: $("theme-icon-sun"),
    themeIconMoon: $("theme-icon-moon"),
    themeToggleLabel: $("theme-toggle-label"),

    updateErrorBanner: $("update-error-banner"),
    updateErrorTitle: $("update-error-title"),
    updateErrorDetail: $("update-error-detail"),
    btnRetryAppUpdate: $("btn-retry-app-update"),
    btnOpenRelease: $("btn-open-release"),
    btnDismissUpdateError: $("btn-dismiss-update-error"),

    updateOverlay: $("update-overlay"),
    updateVersionBadge: $("update-version-badge"),
    updateOverlayMessage: $("update-overlay-message"),
    updateProgressFill: $("update-progress-fill"),
    updateProgressPct: $("update-progress-pct"),
    updateProgressBytes: $("update-progress-bytes"),

    urlInput: $("url-input"),
    btnClearUrl: $("btn-clear-url"),
    btnInspect: $("btn-inspect"),
    modeVideo: $("mode-video"),
    modeAudio: $("mode-audio"),
    audioModeHint: $("audio-mode-hint"),
    audioProfileBar: $("audio-profile-bar"),
    audioProfileQuality: $("audio-profile-quality"),
    audioProfileSwitch: $("audio-profile-switch"),
    audioProfileCompat: $("audio-profile-compat"),
    audioProfileDesc: $("audio-profile-desc"),
    outputDirInput: $("output-dir-input"),
    btnBrowse: $("btn-browse"),
    btnOpenFolder: $("btn-open-folder"),

    mediaTitle: $("media-title"),
    mediaSub: $("media-sub"),
    previewSourceBadge: $("preview-source-badge"),
    btnSwitchPreview: $("btn-switch-preview"),

    playerStage: $("player-stage"),
    playerPlaceholder: $("player-placeholder"),
    placeholderText: $("placeholder-text"),
    ytPlayerHost: $("yt-player-host"),
    html5Video: $("html5-video"),
    html5AudioWrap: $("html5-audio-wrap"),
    html5Audio: $("html5-audio"),
    audioThumb: $("audio-thumb"),

    cropEnabled: $("crop-enabled"),
    btnPlayClip: $("btn-play-clip"),
    btnSetStart: $("btn-set-start"),
    btnSetEnd: $("btn-set-end"),
    loopClip: $("loop-clip"),
    btnResetCrop: $("btn-reset-crop"),

    timelineWrap: $("timeline-wrap"),
    timelineTrack: $("timeline-track"),
    timelineDimLeft: $("timeline-dim-left"),
    timelineDimRight: $("timeline-dim-right"),
    timelineSelection: $("timeline-selection"),
    timelineChapters: $("timeline-chapters"),
    timelinePlayhead: $("timeline-playhead"),
    handleStart: $("handle-start"),
    handleEnd: $("handle-end"),
    tipStart: $("tip-start"),
    tipEnd: $("tip-end"),
    scaleStart: $("scale-start"),
    scaleCurrent: $("scale-current"),
    scaleEnd: $("scale-end"),
    chaptersBar: $("chapters-bar"),

    startInput: $("start-input"),
    endInput: $("end-input"),
    clipLengthBadge: $("clip-length-badge"),
    exactCut: $("exact-cut"),

    btnDownload: $("btn-download"),
    btnCancel: $("btn-cancel"),
    progressPanel: $("progress-panel"),
    progressStage: $("progress-stage"),
    progressStats: $("progress-stats"),
    progressFill: $("progress-fill"),
    resultBanner: $("result-banner"),
    resultText: $("result-text"),
    btnRevealFile: $("btn-reveal-file"),

    consoleDot: $("console-dot"),
    consoleCount: $("console-count"),
    consoleOutput: $("console-output"),
    btnCopyLogs: $("btn-copy-logs"),
    btnClearLogs: $("btn-clear-logs"),
  };

  // ---------------------------------------------------------------------------
  // Formatting & Parsing Helpers
  // ---------------------------------------------------------------------------
  function formatTime(secs, includeHours = false) {
    if (!Number.isFinite(secs) || secs < 0) secs = 0;
    const rounded = Math.round(secs * 10) / 10;
    const whole = Math.floor(rounded);
    const tenths = Math.round((rounded - whole) * 10);
    const h = Math.floor(whole / 3600);
    const m = Math.floor((whole % 3600) / 60);
    const s = whole % 60;
    const pad = (n) => String(n).padStart(2, "0");
    const base = h > 0 || includeHours ? `${pad(h)}:${pad(m)}:${pad(s)}` : `${pad(m)}:${pad(s)}`;
    return tenths > 0 ? `${base}.${tenths}` : base;
  }

  function parseTimestamp(raw) {
    const trimmed = (raw || "").trim();
    if (!trimmed) return null;
    if (trimmed.toLowerCase() === "inf" || trimmed.toLowerCase() === "end") return Infinity;
    const parts = trimmed.split(":");
    if (parts.length > 3) return NaN;
    let total = 0;
    for (let i = 0; i < parts.length; i++) {
      const val = Number(parts[i].trim());
      if (!Number.isFinite(val) || val < 0) return NaN;
      if (i > 0 && val >= 60) return NaN;
      total = total * 60 + val;
    }
    return total;
  }

  function extractYoutubeId(url) {
    const s = (url || "").trim();
    if (!/youtube\.com|youtu\.be/i.test(s)) return null;
    const patterns = [
      /youtu\.be\/([a-zA-Z0-9_-]{11})/,
      /youtube\.com\/(?:shorts|embed|live)\/([a-zA-Z0-9_-]{11})/,
      /[?&]v=([a-zA-Z0-9_-]{11})/,
    ];
    for (const re of patterns) {
      const m = s.match(re);
      if (m) return m[1];
    }
    return null;
  }

  function clamp(val, min, max) {
    return Math.min(Math.max(val, min), max);
  }

  // ---------------------------------------------------------------------------
  // Console Logging
  // ---------------------------------------------------------------------------
  function appendLog(line, level = "stdout") {
    state.logLines.push(line);
    if (state.logLines.length > 2500) {
      state.logLines.shift();
      if (el.consoleOutput.firstChild) {
        el.consoleOutput.removeChild(el.consoleOutput.firstChild);
      }
    }

    const div = document.createElement("div");
    div.className = `log-line ${level}`;
    div.textContent = line;
    el.consoleOutput.appendChild(div);
    el.consoleCount.textContent = `${state.logLines.length} lines`;

    if (state.autoScroll) {
      el.consoleOutput.scrollTop = el.consoleOutput.scrollHeight;
    }
  }

  el.consoleOutput.addEventListener("scroll", () => {
    const nearBottom =
      el.consoleOutput.scrollHeight - el.consoleOutput.scrollTop - el.consoleOutput.clientHeight < 36;
    state.autoScroll = nearBottom;
  });

  el.btnClearLogs.addEventListener("click", () => {
    state.logLines = [];
    el.consoleOutput.innerHTML = "";
    el.consoleCount.textContent = "0 lines";
  });

  el.btnCopyLogs.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(state.logLines.join("\n"));
      const orig = el.btnCopyLogs.textContent;
      el.btnCopyLogs.textContent = "Copied!";
      setTimeout(() => (el.btnCopyLogs.textContent = orig), 1200);
    } catch {
      appendLog("Could not copy logs to clipboard.", "warn");
    }
  });

  // ---------------------------------------------------------------------------
  // Dependencies & Settings UI
  // ---------------------------------------------------------------------------
  function renderDeps(deps) {
    state.depsBusy = Boolean(deps.busy);
    el.btnUpdateYtDlp.disabled = state.depsBusy || state.isDownloading || !deps.yt_dlp;
    el.btnInstallDeps.disabled = state.depsBusy || state.isDownloading;

    if (deps.yt_dlp) {
      el.pillYtDlp.textContent = deps.yt_dlp_version ? `yt-dlp ${deps.yt_dlp_version}` : "yt-dlp ready";
      el.pillYtDlp.className = "dep-pill ok";
      el.pillYtDlp.title = deps.yt_dlp;
    } else {
      el.pillYtDlp.textContent = deps.busy ? "yt-dlp: installing..." : "yt-dlp: missing";
      el.pillYtDlp.className = deps.busy ? "dep-pill loading" : "dep-pill missing";
    }

    if (deps.ffmpeg && deps.ffprobe) {
      el.pillFfmpeg.textContent = "ffmpeg ready";
      el.pillFfmpeg.className = "dep-pill ok";
      el.pillFfmpeg.title = deps.ffmpeg;
    } else {
      el.pillFfmpeg.textContent = deps.busy ? "ffmpeg: installing..." : "ffmpeg: missing";
      el.pillFfmpeg.className = deps.busy ? "dep-pill loading" : "dep-pill missing";
    }

    if (deps.js_runtime) {
      el.pillJs.textContent = `${deps.js_runtime.name} ready`;
      el.pillJs.className = "dep-pill ok";
      el.pillJs.title = deps.js_runtime.path;
    } else {
      el.pillJs.textContent = deps.busy ? "deno: installing..." : "js runtime: optional";
      el.pillJs.className = deps.busy ? "dep-pill loading" : "dep-pill missing";
    }

    const missingCore = !deps.yt_dlp || !deps.ffmpeg || !deps.ffprobe;
    el.btnInstallDeps.classList.toggle("hidden", !missingCore || deps.busy);
  }

  function setMode(mode, persist = true) {
    state.mode = mode === "audio" ? "audio" : "video";
    const isAudio = state.mode === "audio";
    el.modeVideo.classList.toggle("active", !isAudio);
    el.modeAudio.classList.toggle("active", isAudio);
    el.audioProfileBar.classList.toggle("hidden", !isAudio);
    updateDownloadButtonLabel();
    if (persist) saveSettings();
  }

  function setAudioProfile(profile, persist = true) {
    state.audioProfile = profile === "compatibility" ? "compatibility" : "quality";
    const isCompat = state.audioProfile === "compatibility";
    el.audioProfileQuality.classList.toggle("active", !isCompat);
    el.audioProfileCompat.classList.toggle("active", isCompat);
    el.audioProfileSwitch.classList.toggle("is-compat", isCompat);
    el.audioProfileSwitch.setAttribute("aria-checked", isCompat ? "true" : "false");
    el.audioProfileDesc.classList.toggle("is-compat", isCompat);
    el.audioProfileDesc.textContent = isCompat
      ? "MP3 • universal compatibility"
      : "FLAC → OPUS → M4A → MP3";
    el.audioModeHint.textContent = isCompat ? "MP3" : "Best";
    updateDownloadButtonLabel();
    if (persist) saveSettings();
  }

  function updateDownloadButtonLabel() {
    const base =
      state.mode === "audio"
        ? state.audioProfile === "compatibility"
          ? "Audio (MP3)"
          : "Audio (FLAC / OPUS / M4A / MP3)"
        : "Video (MP4)";
    el.btnDownload.textContent = state.cropEnabled
      ? `Download Cropped ${base}`
      : `Download ${base}`;
  }

  function setTheme(theme, persist = true) {
    state.theme = theme === "light" ? "light" : "dark";
    const isLight = state.theme === "light";
    if (isLight) {
      document.documentElement.setAttribute("data-theme", "light");
    } else {
      document.documentElement.removeAttribute("data-theme");
    }
    try {
      localStorage.setItem("ytdl_theme", state.theme);
    } catch {}
    el.themeIconSun.classList.toggle("hidden", isLight);
    el.themeIconMoon.classList.toggle("hidden", !isLight);
    el.themeToggleLabel.textContent = isLight ? "Dark" : "Light";
    el.btnThemeToggle.title = isLight
      ? "Switch to Dark Retro theme"
      : "Switch to Liquid Glass Light theme";
    if (persist) saveSettings();
  }

  function formatBytes(bytes) {
    if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
    const units = ["B", "KB", "MB", "GB"];
    let val = bytes;
    let idx = 0;
    while (val >= 1024 && idx < units.length - 1) {
      val /= 1024;
      idx++;
    }
    return `${val.toFixed(idx === 0 ? 0 : 1)} ${units[idx]}`;
  }

  function renderAppUpdate(upd) {
    if (!upd) return;
    if (upd.current_version) {
      state.appVersion = upd.current_version;
      el.appVersionTag.textContent = `v${upd.current_version}`;
    }

    const blocking = Boolean(upd.blocking);
    state.isAppUpdating = blocking;
    el.updateOverlay.classList.toggle("hidden", !blocking);
    if (el.appShell) {
      el.appShell.inert = blocking;
    }

    if (blocking) {
      el.updateErrorBanner.classList.add("hidden");
      const fromVer = upd.current_version ? `v${upd.current_version}` : "current";
      const toVer = upd.latest_version ? `v${upd.latest_version}` : "latest";
      el.updateVersionBadge.textContent = `${fromVer} → ${toVer}`;
      el.updateOverlayMessage.textContent = upd.message || "Updating application...";

      if (typeof upd.progress_percent === "number") {
        el.updateProgressFill.classList.remove("indeterminate");
        el.updateProgressFill.style.width = `${clamp(upd.progress_percent, 0, 100).toFixed(1)}%`;
        el.updateProgressPct.textContent =
          upd.phase === "restarting"
            ? "Restarting..."
            : upd.phase === "installing"
              ? "Installing..."
              : `${upd.progress_percent.toFixed(1)}%`;
      } else {
        el.updateProgressFill.classList.add("indeterminate");
        el.updateProgressPct.textContent = "Working...";
      }

      if (upd.total_bytes && upd.total_bytes > 0) {
        el.updateProgressBytes.textContent = `${formatBytes(upd.downloaded_bytes)} / ${formatBytes(upd.total_bytes)}`;
      } else if (upd.downloaded_bytes > 0) {
        el.updateProgressBytes.textContent = formatBytes(upd.downloaded_bytes);
      } else {
        el.updateProgressBytes.textContent = "";
      }
      return;
    }

    if (upd.phase === "failed") {
      state.lastReleaseUrl = upd.release_url || null;
      el.updateErrorTitle.textContent = upd.message || "Auto-update failed";
      el.updateErrorDetail.textContent = upd.error || "";
      el.btnOpenRelease.classList.toggle("hidden", !state.lastReleaseUrl);
      el.updateErrorBanner.classList.remove("hidden");
    } else {
      el.updateErrorBanner.classList.add("hidden");
    }
  }

  async function saveSettings() {
    if (!state.outputDir) return;
    try {
      await fetch("/api/settings", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          output_dir: state.outputDir,
          mode: state.mode,
          audio_profile: state.audioProfile,
          exact_cut: state.exactCut,
          theme: state.theme,
        }),
      });
    } catch {
      // non-fatal
    }
  }

  // ---------------------------------------------------------------------------
  // Preview Player Abstraction (YouTube IFrame API + HTML5 Video/Audio Fallback)
  // ---------------------------------------------------------------------------
  function ensureYouTubeApi() {
    if (state.ytApiReady || state.ytApiLoading) return;
    state.ytApiLoading = true;
    window.onYouTubeIframeAPIReady = () => {
      state.ytApiReady = true;
      state.ytApiLoading = false;
      if (state.ytPendingId) {
        const id = state.ytPendingId;
        state.ytPendingId = null;
        mountYouTubePlayer(id);
      }
    };
    const tag = document.createElement("script");
    tag.src = "https://www.youtube.com/iframe_api";
    tag.async = true;
    document.head.appendChild(tag);
  }

  function stopAndHideAllPlayers() {
    state.clipPlaying = false;
    el.btnPlayClip.textContent = "Play Clip";

    if (state.ytPlayer) {
      try {
        state.ytPlayer.stopVideo();
        state.ytPlayer.destroy();
      } catch {}
      state.ytPlayer = null;
    }
    el.ytPlayerHost.innerHTML = "";
    el.ytPlayerHost.classList.add("hidden");

    el.html5Video.pause();
    el.html5Video.removeAttribute("src");
    el.html5Video.load();
    el.html5Video.classList.add("hidden");

    el.html5Audio.pause();
    el.html5Audio.removeAttribute("src");
    el.html5Audio.load();
    el.html5AudioWrap.classList.add("hidden");

    el.playerStage.classList.remove("audio-only");
    state.playerKind = "none";
  }

  function showPlaceholder(msg) {
    stopAndHideAllPlayers();
    el.playerStage.classList.add("empty");
    el.playerPlaceholder.classList.remove("hidden");
    el.placeholderText.textContent = msg;
    el.previewSourceBadge.classList.add("hidden");
    el.btnSwitchPreview.classList.add("hidden");
  }

  function mountYouTubePlayer(videoId) {
    stopAndHideAllPlayers();
    el.playerStage.classList.remove("empty");
    el.playerPlaceholder.classList.add("hidden");
    el.ytPlayerHost.classList.remove("hidden");
    el.ytPlayerHost.innerHTML = '<div id="yt-iframe-target"></div>';
    state.playerKind = "youtube";
    el.previewSourceBadge.textContent = "YouTube Preview";
    el.previewSourceBadge.classList.remove("hidden");
    updateSwitchPreviewButton();

    if (!state.ytApiReady) {
      state.ytPendingId = videoId;
      ensureYouTubeApi();
      return;
    }

    state.ytPlayer = new window.YT.Player("yt-iframe-target", {
      videoId,
      width: "100%",
      height: "100%",
      playerVars: {
        origin: window.location.origin,
        rel: 0,
        modestbranding: 1,
        playsinline: 1,
      },
      events: {
        onReady: (ev) => {
          const d = ev.target.getDuration?.();
          if (Number.isFinite(d) && d > 0 && state.duration <= 0) {
            setMediaDuration(d);
          }
          updatePlaybackButtonsEnabled();
        },
        onError: (ev) => {
          const code = ev.data;
          appendLog(
            `YouTube embed returned error ${code} (embedding may be disabled by uploader). Falling back to direct stream preview if available.`,
            "warn"
          );
          if (state.media?.preview_proxy_url) {
            mountHtml5Player(state.media.preview_proxy_url, state.media.preview_is_audio_only, state.media.thumbnail);
          } else {
            showPlaceholder("YouTube embedding is disabled for this video. You can still type Start/End timestamps below to crop.");
          }
        },
      },
    });
  }

  function mountHtml5Player(proxyUrl, isAudioOnly, thumbnailUrl) {
    stopAndHideAllPlayers();
    el.playerStage.classList.remove("empty");
    el.playerPlaceholder.classList.add("hidden");
    el.previewSourceBadge.textContent = isAudioOnly ? "Audio Stream" : "Direct Stream";
    el.previewSourceBadge.classList.remove("hidden");
    updateSwitchPreviewButton();

    if (isAudioOnly) {
      state.playerKind = "html5-audio";
      el.playerStage.classList.add("audio-only");
      el.html5AudioWrap.classList.remove("hidden");
      if (thumbnailUrl) {
        el.audioThumb.src = thumbnailUrl;
        el.audioThumb.classList.remove("hidden");
      } else {
        el.audioThumb.classList.add("hidden");
      }
      el.html5Audio.src = proxyUrl;
      el.html5Audio.load();
    } else {
      state.playerKind = "html5-video";
      el.html5Video.classList.remove("hidden");
      if (thumbnailUrl) el.html5Video.poster = thumbnailUrl;
      el.html5Video.src = proxyUrl;
      el.html5Video.load();
    }
    updatePlaybackButtonsEnabled();
  }

  function updateSwitchPreviewButton() {
    const hasBoth = Boolean(state.media?.youtube_id && state.media?.preview_proxy_url);
    el.btnSwitchPreview.classList.toggle("hidden", !hasBoth);
    if (hasBoth) {
      el.btnSwitchPreview.textContent =
        state.playerKind === "youtube" ? "Use Direct Stream" : "Use YouTube Embed";
    }
  }

  el.btnSwitchPreview.addEventListener("click", () => {
    if (!state.media) return;
    if (state.playerKind === "youtube" && state.media.preview_proxy_url) {
      mountHtml5Player(state.media.preview_proxy_url, state.media.preview_is_audio_only, state.media.thumbnail);
    } else if (state.media.youtube_id) {
      mountYouTubePlayer(state.media.youtube_id);
    }
  });

  function playerGetTime() {
    try {
      if (state.playerKind === "youtube" && state.ytPlayer?.getCurrentTime) {
        return state.ytPlayer.getCurrentTime() || 0;
      }
      if (state.playerKind === "html5-video") return el.html5Video.currentTime || 0;
      if (state.playerKind === "html5-audio") return el.html5Audio.currentTime || 0;
    } catch {}
    return 0;
  }

  function playerSeekTo(secs) {
    const target = clamp(secs, 0, Math.max(state.duration, 0));
    try {
      if (state.playerKind === "youtube" && state.ytPlayer?.seekTo) {
        state.ytPlayer.seekTo(target, true);
      } else if (state.playerKind === "html5-video") {
        el.html5Video.currentTime = target;
      } else if (state.playerKind === "html5-audio") {
        el.html5Audio.currentTime = target;
      }
      state.currentTime = target;
      renderPlayhead();
    } catch {}
  }

  function playerPlay() {
    try {
      if (state.playerKind === "youtube" && state.ytPlayer?.playVideo) {
        state.ytPlayer.playVideo();
      } else if (state.playerKind === "html5-video") {
        el.html5Video.play().catch(() => {});
      } else if (state.playerKind === "html5-audio") {
        el.html5Audio.play().catch(() => {});
      }
    } catch {}
  }

  function playerPause() {
    try {
      if (state.playerKind === "youtube" && state.ytPlayer?.pauseVideo) {
        state.ytPlayer.pauseVideo();
      } else if (state.playerKind === "html5-video") {
        el.html5Video.pause();
      } else if (state.playerKind === "html5-audio") {
        el.html5Audio.pause();
      }
    } catch {}
  }

  function playerIsPlaying() {
    try {
      if (state.playerKind === "youtube" && state.ytPlayer?.getPlayerState) {
        return state.ytPlayer.getPlayerState() === 1;
      }
      if (state.playerKind === "html5-video") return !el.html5Video.paused;
      if (state.playerKind === "html5-audio") return !el.html5Audio.paused;
    } catch {}
    return false;
  }

  // Capture duration from HTML5 metadata if yt-dlp didn't know it
  for (const mediaEl of [el.html5Video, el.html5Audio]) {
    mediaEl.addEventListener("loadedmetadata", () => {
      if (Number.isFinite(mediaEl.duration) && mediaEl.duration > 0 && state.duration <= 0) {
        setMediaDuration(mediaEl.duration);
      }
    });
  }

  // Live Playhead & Clip Loop Sync (~12fps)
  setInterval(() => {
    if (state.playerKind === "none") return;
    const now = playerGetTime();
    state.currentTime = now;
    renderPlayhead();

    if (state.clipPlaying && state.duration > 0) {
      if (!playerIsPlaying()) {
        // User paused manually inside the player
        return;
      }
      const endBound = state.cropEnabled ? state.clipEnd : state.duration;
      const startBound = state.cropEnabled ? state.clipStart : 0;
      if (now >= endBound - 0.08) {
        if (el.loopClip.checked) {
          playerSeekTo(startBound);
          playerPlay();
        } else {
          playerPause();
          state.clipPlaying = false;
          el.btnPlayClip.textContent = "Play Clip";
        }
      }
    }
  }, 85);

  // ---------------------------------------------------------------------------
  // Timeline / Twitch-Clip Dual-Handle Scrubber
  // ---------------------------------------------------------------------------
  function setMediaDuration(durationSecs) {
    state.duration = Math.max(0, Number(durationSecs) || 0);
    state.clipStart = 0;
    state.clipEnd = state.duration;
    state.cropEnabled = false;
    el.cropEnabled.checked = false;

    const hasDur = state.duration > 0;
    el.timelineWrap.classList.toggle("disabled", !hasDur);
    el.scaleStart.textContent = formatTime(0);
    el.scaleEnd.textContent = hasDur ? formatTime(state.duration) : "--:--";

    syncInputsFromRange();
    renderTimeline();
    updatePlaybackButtonsEnabled();
    updateDownloadButtonLabel();
  }

  function updatePlaybackButtonsEnabled() {
    const hasPlayer = state.playerKind !== "none";
    el.btnPlayClip.disabled = !hasPlayer;
    el.btnSetStart.disabled = !hasPlayer;
    el.btnSetEnd.disabled = !hasPlayer;
  }

  function syncInputsFromRange() {
    const includeHours = state.duration >= 3600;
    if (state.cropEnabled) {
      el.startInput.value = formatTime(state.clipStart, includeHours);
      el.endInput.value =
        state.duration > 0 ? formatTime(state.clipEnd, includeHours) : el.endInput.value;
    } else {
      el.startInput.value = "";
      el.endInput.value = "";
    }
    updateClipLengthBadge();
  }

  function updateClipLengthBadge() {
    if (!state.cropEnabled) {
      el.clipLengthBadge.textContent =
        state.duration > 0 ? `Full (${formatTime(state.duration)})` : "Full length";
      return;
    }
    const s = parseTimestamp(el.startInput.value);
    const e = parseTimestamp(el.endInput.value);
    const startVal = s === null ? 0 : s;
    const endVal = e === null || e === Infinity ? (state.duration > 0 ? state.duration : Infinity) : e;

    if (Number.isNaN(startVal) || Number.isNaN(endVal)) {
      el.clipLengthBadge.textContent = "Invalid timestamp";
      return;
    }
    if (!Number.isFinite(endVal)) {
      el.clipLengthBadge.textContent = `From ${formatTime(startVal)} to end`;
      return;
    }
    const len = endVal - startVal;
    if (len <= 0) {
      el.clipLengthBadge.textContent = "End must be > Start";
    } else {
      el.clipLengthBadge.textContent = `Clip: ${formatTime(len)}`;
    }
  }

  function renderTimeline() {
    if (state.duration <= 0) return;
    const startPct = (clamp(state.clipStart, 0, state.duration) / state.duration) * 100;
    const endPct = (clamp(state.clipEnd, 0, state.duration) / state.duration) * 100;

    el.handleStart.style.left = `${startPct}%`;
    el.handleEnd.style.left = `${endPct}%`;
    el.timelineSelection.style.left = `${startPct}%`;
    el.timelineSelection.style.width = `${Math.max(0, endPct - startPct)}%`;
    el.timelineDimLeft.style.width = `${startPct}%`;
    el.timelineDimRight.style.width = `${Math.max(0, 100 - endPct)}%`;

    el.tipStart.textContent = formatTime(state.clipStart);
    el.tipEnd.textContent = formatTime(state.clipEnd);
    renderPlayhead();
  }

  function renderPlayhead() {
    el.scaleCurrent.textContent = `Now: ${formatTime(state.currentTime)}`;
    if (state.duration <= 0) return;
    const pct = (clamp(state.currentTime, 0, state.duration) / state.duration) * 100;
    el.timelinePlayhead.style.left = `${pct}%`;
  }

  function renderChapters(chapters) {
    el.timelineChapters.innerHTML = "";
    el.chaptersBar.innerHTML = "";

    if (!chapters || chapters.length === 0 || state.duration <= 0) {
      el.chaptersBar.classList.add("hidden");
      return;
    }

    el.chaptersBar.classList.remove("hidden");
    for (const ch of chapters) {
      const pct = clamp((ch.start_time / state.duration) * 100, 0, 100);
      const tick = document.createElement("div");
      tick.className = "chapter-tick";
      tick.style.left = `${pct}%`;
      el.timelineChapters.appendChild(tick);

      const chip = document.createElement("button");
      chip.type = "button";
      chip.className = "chapter-chip";
      chip.textContent = `${formatTime(ch.start_time)} ${ch.title}`;
      chip.title = `Crop to chapter: ${ch.title} (${formatTime(ch.start_time)} - ${formatTime(ch.end_time)})`;
      chip.addEventListener("click", () => {
        state.clipStart = clamp(ch.start_time, 0, state.duration);
        state.clipEnd = clamp(ch.end_time, state.clipStart + 0.5, state.duration);
        enableCrop(true);
        syncInputsFromRange();
        renderTimeline();
        playerSeekTo(state.clipStart);
      });
      el.chaptersBar.appendChild(chip);
    }
  }

  function enableCrop(enabled) {
    state.cropEnabled = Boolean(enabled);
    el.cropEnabled.checked = state.cropEnabled;
    updateDownloadButtonLabel();
    updateClipLengthBadge();
  }

  // Pointer dragging for Start handle, End handle, Selection pan, and Track seek
  function setupTimelineDragging() {
    const MIN_GAP = 0.5;
    let dragMode = null; // "start" | "end" | "pan" | "seek"
    let panOffset = 0;
    let panLen = 0;

    function timeFromClientX(clientX) {
      const rect = el.timelineTrack.getBoundingClientRect();
      const ratio = clamp((clientX - rect.left) / rect.width, 0, 1);
      return Math.round(ratio * state.duration * 10) / 10;
    }

    el.handleStart.addEventListener("pointerdown", (e) => {
      if (state.duration <= 0) return;
      e.stopPropagation();
      dragMode = "start";
      el.handleStart.classList.add("dragging");
      el.handleStart.setPointerCapture(e.pointerId);
      enableCrop(true);
    });

    el.handleEnd.addEventListener("pointerdown", (e) => {
      if (state.duration <= 0) return;
      e.stopPropagation();
      dragMode = "end";
      el.handleEnd.classList.add("dragging");
      el.handleEnd.setPointerCapture(e.pointerId);
      enableCrop(true);
    });

    el.timelineSelection.addEventListener("pointerdown", (e) => {
      if (state.duration <= 0) return;
      // Only pan when crop is smaller than full video; otherwise click seeks
      const isFull = state.clipStart <= 0.1 && state.clipEnd >= state.duration - 0.1;
      if (isFull) return;
      e.stopPropagation();
      dragMode = "pan";
      const clickT = timeFromClientX(e.clientX);
      panOffset = clickT - state.clipStart;
      panLen = state.clipEnd - state.clipStart;
      el.timelineSelection.setPointerCapture(e.pointerId);
      enableCrop(true);
    });

    el.timelineTrack.addEventListener("pointerdown", (e) => {
      if (state.duration <= 0 || dragMode) return;
      dragMode = "seek";
      el.timelineTrack.setPointerCapture(e.pointerId);
      playerSeekTo(timeFromClientX(e.clientX));
    });

    window.addEventListener("pointermove", (e) => {
      if (!dragMode || state.duration <= 0) return;
      const t = timeFromClientX(e.clientX);

      if (dragMode === "start") {
        state.clipStart = clamp(t, 0, Math.max(0, state.clipEnd - MIN_GAP));
        syncInputsFromRange();
        renderTimeline();
        playerSeekTo(state.clipStart);
      } else if (dragMode === "end") {
        state.clipEnd = clamp(t, Math.min(state.duration, state.clipStart + MIN_GAP), state.duration);
        syncInputsFromRange();
        renderTimeline();
        playerSeekTo(state.clipEnd);
      } else if (dragMode === "pan") {
        const newStart = clamp(t - panOffset, 0, Math.max(0, state.duration - panLen));
        state.clipStart = Math.round(newStart * 10) / 10;
        state.clipEnd = Math.round((newStart + panLen) * 10) / 10;
        syncInputsFromRange();
        renderTimeline();
        playerSeekTo(state.clipStart);
      } else if (dragMode === "seek") {
        playerSeekTo(t);
      }
    });

    window.addEventListener("pointerup", () => {
      if (!dragMode) return;
      el.handleStart.classList.remove("dragging");
      el.handleEnd.classList.remove("dragging");
      dragMode = null;
    });
  }

  setupTimelineDragging();

  // Manual Start / End textbox changes sync back to slider
  function onTimestampInputChanged() {
    const startRaw = el.startInput.value.trim();
    const endRaw = el.endInput.value.trim();
    if (startRaw || endRaw) {
      enableCrop(true);
    }

    if (state.duration > 0) {
      const s = parseTimestamp(startRaw);
      const e = parseTimestamp(endRaw);
      if (s !== null && Number.isFinite(s)) {
        state.clipStart = clamp(s, 0, state.duration);
      } else if (startRaw === "") {
        state.clipStart = 0;
      }
      if (e !== null && Number.isFinite(e)) {
        state.clipEnd = clamp(e, 0, state.duration);
      } else if (endRaw === "" || e === Infinity) {
        state.clipEnd = state.duration;
      }
      renderTimeline();
    }
    updateClipLengthBadge();
  }

  el.startInput.addEventListener("input", onTimestampInputChanged);
  el.endInput.addEventListener("input", onTimestampInputChanged);

  el.cropEnabled.addEventListener("change", () => {
    enableCrop(el.cropEnabled.checked);
    if (state.cropEnabled && state.duration > 0 && !el.startInput.value && !el.endInput.value) {
      syncInputsFromRange();
    }
  });

  el.exactCut.addEventListener("change", () => {
    state.exactCut = el.exactCut.checked;
    saveSettings();
  });

  el.btnResetCrop.addEventListener("click", () => {
    state.clipStart = 0;
    state.clipEnd = state.duration;
    enableCrop(false);
    el.startInput.value = "";
    el.endInput.value = "";
    renderTimeline();
    updateClipLengthBadge();
  });

  el.btnSetStart.addEventListener("click", () => {
    const now = Math.round(playerGetTime() * 10) / 10;
    state.clipStart = state.duration > 0 ? clamp(now, 0, Math.max(0, state.clipEnd - 0.5)) : now;
    if (state.duration > 0 && state.clipEnd <= state.clipStart) {
      state.clipEnd = state.duration;
    }
    enableCrop(true);
    if (state.duration > 0) {
      syncInputsFromRange();
      renderTimeline();
    } else {
      el.startInput.value = formatTime(now);
      updateClipLengthBadge();
    }
  });

  el.btnSetEnd.addEventListener("click", () => {
    const now = Math.round(playerGetTime() * 10) / 10;
    state.clipEnd = state.duration > 0 ? clamp(now, Math.min(state.duration, state.clipStart + 0.5), state.duration) : now;
    enableCrop(true);
    if (state.duration > 0) {
      syncInputsFromRange();
      renderTimeline();
    } else {
      el.endInput.value = formatTime(now);
      updateClipLengthBadge();
    }
  });

  el.btnPlayClip.addEventListener("click", () => {
    if (state.playerKind === "none") return;
    if (state.clipPlaying && playerIsPlaying()) {
      playerPause();
      state.clipPlaying = false;
      el.btnPlayClip.textContent = "Play Clip";
      return;
    }
    const startTarget = state.cropEnabled ? state.clipStart : 0;
    playerSeekTo(startTarget);
    playerPlay();
    state.clipPlaying = true;
    el.btnPlayClip.textContent = "Pause Clip";
  });

  // ---------------------------------------------------------------------------
  // URL Inspection & Preview Loading
  // ---------------------------------------------------------------------------
  async function inspectCurrentUrl() {
    if (state.isAppUpdating) return;
    const url = el.urlInput.value.trim();
    if (!url) return;

    const seq = ++state.inspectSeq;
    el.btnInspect.disabled = true;
    el.btnInspect.textContent = "Loading...";
    el.mediaTitle.textContent = "Fetching video info...";
    el.mediaSub.textContent = url;
    el.chaptersBar.classList.add("hidden");

    // Instant YouTube preview while yt-dlp fetches full metadata + chapters!
    const fastYtId = extractYoutubeId(url);
    if (fastYtId) {
      mountYouTubePlayer(fastYtId);
    } else {
      showPlaceholder("Inspecting media stream via yt-dlp...");
    }

    try {
      const resp = await fetch("/api/inspect", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ url }),
      });
      const data = await resp.json();
      if (seq !== state.inspectSeq) return;

      if (!resp.ok) {
        el.mediaTitle.textContent = "Could not load preview metadata";
        el.mediaSub.textContent = data.error || "Unknown error";
        if (!fastYtId) {
          showPlaceholder("Preview unavailable — you can still enter Start/End timestamps and download.");
        }
        return;
      }

      state.media = data;
      el.mediaTitle.textContent = data.title || "Untitled";
      const subParts = [];
      if (data.uploader) subParts.push(data.uploader);
      if (data.extractor) subParts.push(data.extractor);
      if (data.duration) subParts.push(formatTime(data.duration));
      if (data.is_live) subParts.push("LIVE");
      el.mediaSub.textContent = subParts.join("  •  ") || url;

      setMediaDuration(data.duration || 0);
      renderChapters(data.chapters || []);

      if (data.youtube_id) {
        if (state.playerKind !== "youtube" || fastYtId !== data.youtube_id) {
          mountYouTubePlayer(data.youtube_id);
        } else {
          updateSwitchPreviewButton();
        }
      } else if (data.preview_proxy_url) {
        mountHtml5Player(data.preview_proxy_url, data.preview_is_audio_only, data.thumbnail);
      } else {
        showPlaceholder(
          "No direct browser preview available for this site, but the timeline and Start/End crop inputs are ready."
        );
      }
    } catch (err) {
      if (seq !== state.inspectSeq) return;
      el.mediaTitle.textContent = "Preview request failed";
      el.mediaSub.textContent = String(err);
      appendLog(`Inspect error: ${err}`, "error");
    } finally {
      if (seq === state.inspectSeq) {
        el.btnInspect.disabled = false;
        el.btnInspect.textContent = "Load Preview";
      }
    }
  }

  el.urlInput.addEventListener("input", () => {
    el.btnClearUrl.classList.toggle("hidden", el.urlInput.value.trim().length === 0);
  });

  el.urlInput.addEventListener("paste", () => {
    // Auto-inspect right after paste lands in the input box
    setTimeout(() => {
      const val = el.urlInput.value.trim();
      el.btnClearUrl.classList.toggle("hidden", val.length === 0);
      if (/^https?:\/\//i.test(val)) {
        inspectCurrentUrl();
      }
    }, 30);
  });

  el.urlInput.addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      inspectCurrentUrl();
    }
  });

  el.btnInspect.addEventListener("click", inspectCurrentUrl);

  el.btnClearUrl.addEventListener("click", () => {
    el.urlInput.value = "";
    el.btnClearUrl.classList.add("hidden");
    state.media = null;
    state.inspectSeq++;
    setMediaDuration(0);
    renderChapters([]);
    el.mediaTitle.textContent = "Paste a link to load preview & clip timeline";
    el.mediaSub.textContent = "Supports YouTube embeds & direct stream preview for other sites";
    showPlaceholder("Video or audio preview will appear here");
    el.urlInput.focus();
  });

  // ---------------------------------------------------------------------------
  // Download Execution & Live Progress
  // ---------------------------------------------------------------------------
  function setDownloadingUi(active) {
    state.isDownloading = active;
    el.btnDownload.disabled = active;
    el.btnCancel.classList.toggle("hidden", !active);
    el.btnUpdateYtDlp.disabled = active || state.depsBusy;
    el.consoleDot.className = active ? "status-dot running" : "status-dot idle";
    if (active) {
      el.resultBanner.classList.add("hidden");
      el.progressPanel.classList.remove("hidden");
      el.progressStage.textContent = "Starting yt-dlp...";
      el.progressStats.textContent = "";
      el.progressFill.style.width = "0%";
      el.progressFill.classList.add("indeterminate");
    }
  }

  function showResultBanner(kind, message, outputPath = null) {
    el.resultBanner.className = `result-banner ${kind}`;
    el.resultBanner.classList.remove("hidden");
    el.resultText.textContent = message;
    state.lastOutputPath = outputPath;
    el.btnRevealFile.classList.toggle("hidden", !outputPath && kind !== "success");
    el.btnRevealFile.textContent = outputPath ? "Show File in Folder" : "Open Download Folder";
  }

  async function startDownload() {
    if (state.isAppUpdating) return;
    const url = el.urlInput.value.trim();
    if (!url) {
      showResultBanner("warn", "Please paste a media URL first.");
      el.urlInput.focus();
      return;
    }

    const payload = {
      url,
      mode: state.mode,
      audio_profile: state.audioProfile,
      output_dir: state.outputDir,
      crop: state.cropEnabled
        ? {
            enabled: true,
            start: el.startInput.value.trim() || null,
            end: el.endInput.value.trim() || null,
            exact_cut: state.exactCut,
          }
        : null,
    };

    setDownloadingUi(true);

    try {
      const resp = await fetch("/api/download", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      const data = await resp.json();
      if (!resp.ok) {
        setDownloadingUi(false);
        el.progressPanel.classList.add("hidden");
        showResultBanner("error", data.error || "Failed to start download.");
        appendLog(`Error: ${data.error || "Failed to start download."}`, "error");
      }
    } catch (err) {
      setDownloadingUi(false);
      el.progressPanel.classList.add("hidden");
      showResultBanner("error", `Network error: ${err}`);
    }
  }

  el.btnDownload.addEventListener("click", startDownload);

  el.btnCancel.addEventListener("click", async () => {
    el.btnCancel.disabled = true;
    try {
      await fetch("/api/download/cancel", { method: "POST" });
    } finally {
      el.btnCancel.disabled = false;
    }
  });

  el.btnRevealFile.addEventListener("click", async () => {
    const path = state.lastOutputPath || state.outputDir;
    if (!path) return;
    await fetch("/api/open-path", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ path, reveal_file: Boolean(state.lastOutputPath) }),
    });
  });

  // Mode, Audio Profile, Theme & Folder Buttons
  el.modeVideo.addEventListener("click", () => setMode("video"));
  el.modeAudio.addEventListener("click", () => setMode("audio"));
  el.audioProfileQuality.addEventListener("click", () => setAudioProfile("quality"));
  el.audioProfileCompat.addEventListener("click", () => setAudioProfile("compatibility"));
  el.audioProfileSwitch.addEventListener("click", () => {
    setAudioProfile(state.audioProfile === "quality" ? "compatibility" : "quality");
  });
  el.btnThemeToggle.addEventListener("click", () => {
    setTheme(state.theme === "light" ? "dark" : "light");
  });

  el.btnRetryAppUpdate.addEventListener("click", async () => {
    el.updateErrorBanner.classList.add("hidden");
    const resp = await fetch("/api/app-update/retry", { method: "POST" });
    if (!resp.ok) {
      const data = await resp.json().catch(() => ({}));
      appendLog(data.error || "Could not retry app update.", "warn");
    }
  });

  el.btnOpenRelease.addEventListener("click", async () => {
    if (!state.lastReleaseUrl) return;
    await fetch("/api/open-url", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ url: state.lastReleaseUrl }),
    });
  });

  el.btnDismissUpdateError.addEventListener("click", () => {
    el.updateErrorBanner.classList.add("hidden");
  });

  el.btnBrowse.addEventListener("click", async () => {
    const resp = await fetch("/api/pick-folder", { method: "POST" });
    const data = await resp.json();
    if (data.path) {
      state.outputDir = data.path;
      el.outputDirInput.value = data.path;
    }
  });

  el.btnOpenFolder.addEventListener("click", async () => {
    if (!state.outputDir) return;
    await fetch("/api/open-path", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ path: state.outputDir, reveal_file: false }),
    });
  });

  el.btnInstallDeps.addEventListener("click", async () => {
    await fetch("/api/deps/bootstrap", { method: "POST" });
  });

  el.btnUpdateYtDlp.addEventListener("click", async () => {
    const resp = await fetch("/api/deps/update", { method: "POST" });
    if (!resp.ok) {
      const data = await resp.json().catch(() => ({}));
      appendLog(data.error || "Could not start yt-dlp update.", "warn");
    }
  });

  // ---------------------------------------------------------------------------
  // SSE Event Stream
  // ---------------------------------------------------------------------------
  function connectEvents() {
    const es = new EventSource("/api/events");
    es.onmessage = (msg) => {
      let ev;
      try {
        ev = JSON.parse(msg.data);
      } catch {
        return;
      }

      switch (ev.type) {
        case "log":
          appendLog(ev.line, ev.level || "stdout");
          break;

        case "deps":
          renderDeps(ev.status);
          break;

        case "app_update":
          renderAppUpdate(ev.status);
          break;

        case "download_started":
          setDownloadingUi(true);
          break;

        case "progress": {
          const p = ev.progress;
          el.progressStage.textContent = p.stage || "Working...";
          const parts = [];
          if (typeof p.percent === "number") {
            el.progressFill.classList.remove("indeterminate");
            el.progressFill.style.width = `${clamp(p.percent, 0, 100).toFixed(1)}%`;
            parts.push(`${p.percent.toFixed(1)}%`);
          } else {
            el.progressFill.classList.add("indeterminate");
          }
          if (p.speed) parts.push(p.speed);
          if (p.eta) parts.push(`ETA ${p.eta}`);
          el.progressStats.textContent = parts.join("  •  ");
          break;
        }

        case "download_finished":
          setDownloadingUi(false);
          if (ev.success) {
            el.progressFill.classList.remove("indeterminate");
            el.progressFill.style.width = "100%";
            el.progressStage.textContent = "Complete";
            el.consoleDot.className = "status-dot success";
            const msgText = ev.output_path
              ? `Saved to ${ev.output_path}`
              : `Download saved in ${state.outputDir}`;
            showResultBanner("success", msgText, ev.output_path || null);
          } else if (ev.cancelled) {
            el.progressPanel.classList.add("hidden");
            el.consoleDot.className = "status-dot idle";
            showResultBanner("warn", "Download cancelled.");
          } else {
            el.progressPanel.classList.add("hidden");
            el.consoleDot.className = "status-dot error";
            showResultBanner("error", ev.error || "Download failed. Check yt-dlp output for details.");
          }
          break;
      }
    };

    es.onerror = () => {
      // Browser EventSource automatically reconnects.
    };
  }

  // ---------------------------------------------------------------------------
  // Initial Boot
  // ---------------------------------------------------------------------------
  async function init() {
    connectEvents();
    try {
      const resp = await fetch("/api/state");
      const data = await resp.json();

      state.outputDir = data.settings.output_dir || "";
      el.outputDirInput.value = state.outputDir;
      state.exactCut = data.settings.exact_cut !== false;
      el.exactCut.checked = state.exactCut;
      setTheme(data.settings.theme || "dark", false);
      setAudioProfile(data.settings.audio_profile || "quality", false);
      setMode(data.settings.mode || "video", false);
      renderDeps(data.deps);

      if (data.app_version) {
        state.appVersion = data.app_version;
        el.appVersionTag.textContent = `v${data.app_version}`;
      }
      if (data.app_update) {
        renderAppUpdate(data.app_update);
      }

      if (data.active_job) {
        setDownloadingUi(true);
      }

      appendLog("Ready. Paste a link to preview, optionally crop with the timeline, and download.", "info");
    } catch (err) {
      appendLog(`Failed to load initial state: ${err}`, "error");
    }
  }

  init();
})();
