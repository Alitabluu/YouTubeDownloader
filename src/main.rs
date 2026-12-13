#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod deps;
mod server;
mod updater;
mod ytdlp;

use config::ThemeMode;
use server::{AppState, build_router, spawn_app_update_check, spawn_bootstrap_task};
use std::net::SocketAddr;
use tao::dpi::{LogicalSize, Size};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::WindowBuilder;
use wry::WebViewBuilder;

#[derive(Debug, Clone, Copy)]
enum AppUserEvent {
    ApplyTheme(ThemeMode),
}

fn main() {
    #[cfg(target_os = "windows")]
    // SAFETY: called at startup before any background threads are spawned.
    unsafe {
        std::env::set_var("WEBVIEW2_DEFAULT_BACKGROUND_COLOR", "0");
    }

    let server_only = std::env::args().any(|a| a == "--server-only");
    let state = AppState::new();
    let initial_theme = state.settings.blocking_read().theme;

    let event_loop = if server_only {
        None
    } else {
        let el = EventLoopBuilder::<AppUserEvent>::with_user_event().build();
        let proxy = el.create_proxy();
        state.set_theme_handler(move |theme| {
            let _ = proxy.send_event(AppUserEvent::ApplyTheme(theme));
        });
        Some(el)
    };

    // Start embedded async HTTP/SSE server on an ephemeral loopback port.
    // Using http://127.0.0.1:<port> gives WebView2 a valid HTTP origin & Referer header,
    // which YouTube's IFrame Player API requires (avoiding Error 153 on custom schemes).
    let (addr_tx, addr_rx) = std::sync::mpsc::channel::<SocketAddr>();
    let bg_state = state.clone();

    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to start tokio runtime");

        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("failed to bind local server");
            let local_addr = listener.local_addr().expect("failed to get local address");
            let _ = addr_tx.send(local_addr);

            // Read-only startup check for newer GitHub releases (non-blocking).
            if !server_only {
                spawn_app_update_check(bg_state.clone(), false);
            }

            // Auto-bootstrap missing dependencies (yt-dlp / ffmpeg / deno) on startup,
            // matching youtube_download.ps1 behavior without blocking window launch.
            spawn_bootstrap_task(bg_state.clone(), true);

            let router = build_router(bg_state);
            axum::serve(listener, router)
                .await
                .expect("embedded server failed");
        });
    });

    let server_addr = addr_rx
        .recv()
        .expect("embedded server failed to initialize");
    let app_url = format!("http://{server_addr}/");

    // Optional headless server mode (`--server-only`) for automated testing or browser use.
    if server_only {
        println!("SERVER_URL={app_url}");
        loop {
            std::thread::sleep(std::time::Duration::from_secs(3600));
        }
    }

    let event_loop = event_loop.expect("event loop must exist in GUI mode");
    let window = WindowBuilder::new()
        .with_title("YouTube & Media Downloader")
        .with_inner_size(LogicalSize::new(1120.0, 960.0))
        .with_min_inner_size(Size::Logical(LogicalSize::new(760.0, 680.0)))
        .with_background_color((0, 0, 0, 0))
        .build(&event_loop)
        .expect("failed to create native window");

    #[cfg(target_os = "windows")]
    {
        use tao::platform::windows::WindowExtWindows;
        apply_windows_theme_backdrop(window.hwnd(), initial_theme);
    }

    #[allow(unused_mut)]
    let mut webview_builder = WebViewBuilder::new()
        .with_url(&app_url)
        .with_autoplay(true)
        .with_transparent(true);

    // wry 0.50 enables `--enable-features=RemoveRedirectionBitmap` by default, which
    // breaks WebView2 transparency on Windows 11 (rendering an opaque white backdrop).
    #[cfg(target_os = "windows")]
    {
        use wry::WebViewBuilderExtWindows;
        webview_builder = webview_builder.with_additional_browser_args(
            "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,RemoveRedirectionBitmap --autoplay-policy=no-user-gesture-required",
        );
    }

    #[cfg(debug_assertions)]
    {
        webview_builder = webview_builder.with_devtools(true);
    }

    let _webview = webview_builder
        .build(&window)
        .expect("failed to initialize WebView2");

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(AppUserEvent::ApplyTheme(theme)) => {
                #[cfg(target_os = "windows")]
                {
                    use tao::platform::windows::WindowExtWindows;
                    apply_windows_theme_backdrop(window.hwnd(), theme);
                }
                #[cfg(not(target_os = "windows"))]
                let _ = theme;
            }
            _ => {}
        }
    });
}

/// Dynamically configures Windows 11 DWM backdrop & title bar styling per theme:
/// - `Retro`: solid dark native title bar (opaque dark CSS)
/// - `Galaxy`: solid light native title bar (opaque luminous Liquid Glass CSS)
/// - `Frost`: Windows 11 native Light Desktop Acrylic (`DWMSBT_TRANSIENTWINDOW`)
/// - `Glass`: 100% clear unblurred see-through glass with clear extended title bar
#[cfg(target_os = "windows")]
fn apply_windows_theme_backdrop(hwnd: isize, theme: ThemeMode) {
    #[repr(C)]
    struct Margins {
        cx_left_width: i32,
        cx_right_width: i32,
        cy_top_height: i32,
        cy_bottom_height: i32,
    }

    #[repr(C)]
    struct DwmBlurBehind {
        dw_flags: u32,
        f_enable: i32,
        h_rgn_blur: isize,
        f_transition_on_maximized: i32,
    }

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmEnableBlurBehindWindow(hwnd: isize, p_blur_behind: *const DwmBlurBehind) -> i32;
        fn DwmExtendFrameIntoClientArea(hwnd: isize, p_mar_inset: *const Margins) -> i32;
        fn DwmSetWindowAttribute(
            hwnd: isize,
            dw_attribute: u32,
            pv_attribute: *const std::ffi::c_void,
            cb_attribute: u32,
        ) -> i32;
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn CreateRectRgn(x1: i32, y1: i32, x2: i32, y2: i32) -> isize;
        fn DeleteObject(ho: isize) -> i32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetWindowPos(
            hwnd: isize,
            hwnd_insert_after: isize,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            u_flags: u32,
        ) -> i32;
        fn RedrawWindow(
            hwnd: isize,
            lprc_update: *const std::ffi::c_void,
            hrgn_update: isize,
            flags: u32,
        ) -> i32;
    }

    const DWM_BB_ENABLE: u32 = 0x0000_0001;
    const DWM_BB_BLURREGION: u32 = 0x0000_0002;
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_SYSTEMBACKDROP_TYPE: u32 = 38;
    const DWMSBT_NONE: i32 = 1;
    const DWMSBT_TRANSIENTWINDOW: i32 = 3; // Windows 11 Desktop Acrylic
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_FRAMECHANGED: u32 = 0x0020;
    const RDW_INVALIDATE: u32 = 0x0001;
    const RDW_ALLCHILDREN: u32 = 0x0080;
    const RDW_FRAME: u32 = 0x0400;

    unsafe {
        let set_dwm_i32 = |attr: u32, val: i32| {
            let _ = DwmSetWindowAttribute(
                hwnd,
                attr,
                (&val as *const i32).cast(),
                std::mem::size_of::<i32>() as u32,
            );
        };
        let disable_blur_behind = || {
            let bb = DwmBlurBehind {
                dw_flags: DWM_BB_ENABLE,
                f_enable: 0,
                h_rgn_blur: 0,
                f_transition_on_maximized: 0,
            };
            let _ = DwmEnableBlurBehindWindow(hwnd, &bb);
        };
        let full_frame = Margins {
            cx_left_width: -1,
            cx_right_width: -1,
            cy_top_height: -1,
            cy_bottom_height: -1,
        };
        let zero_frame = Margins {
            cx_left_width: 0,
            cx_right_width: 0,
            cy_top_height: 0,
            cy_bottom_height: 0,
        };

        match theme {
            ThemeMode::Glass => {
                // 100% clear unblurred transparency + clear extended title bar.
                set_dwm_i32(DWMWA_SYSTEMBACKDROP_TYPE, DWMSBT_NONE);
                set_dwm_i32(DWMWA_USE_IMMERSIVE_DARK_MODE, 1);

                let region = CreateRectRgn(0, 0, -1, -1);
                let bb = DwmBlurBehind {
                    dw_flags: DWM_BB_ENABLE | DWM_BB_BLURREGION,
                    f_enable: 1,
                    h_rgn_blur: region,
                    f_transition_on_maximized: 0,
                };
                let _ = DwmEnableBlurBehindWindow(hwnd, &bb);
                let _ = DeleteObject(region);
                let _ = DwmExtendFrameIntoClientArea(hwnd, &full_frame);
            }
            ThemeMode::Frost => {
                // Light native Windows 11 Desktop Acrylic (smooth, frosted glass).
                disable_blur_behind();
                set_dwm_i32(DWMWA_USE_IMMERSIVE_DARK_MODE, 0);
                let _ = DwmExtendFrameIntoClientArea(hwnd, &full_frame);
                set_dwm_i32(DWMWA_SYSTEMBACKDROP_TYPE, DWMSBT_TRANSIENTWINDOW);
            }
            ThemeMode::Retro | ThemeMode::Galaxy => {
                // Opaque themes: restore standard native frame & matching dark/light title bar.
                disable_blur_behind();
                set_dwm_i32(DWMWA_SYSTEMBACKDROP_TYPE, DWMSBT_NONE);
                set_dwm_i32(
                    DWMWA_USE_IMMERSIVE_DARK_MODE,
                    i32::from(theme == ThemeMode::Retro),
                );
                let _ = DwmExtendFrameIntoClientArea(hwnd, &zero_frame);
            }
        }

        let _ = SetWindowPos(
            hwnd,
            0,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
        );
        let _ = RedrawWindow(
            hwnd,
            std::ptr::null(),
            0,
            RDW_INVALIDATE | RDW_FRAME | RDW_ALLCHILDREN,
        );
    }
}
