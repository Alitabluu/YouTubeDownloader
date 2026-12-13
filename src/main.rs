#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod deps;
mod server;
mod updater;
mod ytdlp;

use server::{AppState, build_router, spawn_app_update_task, spawn_bootstrap_task};
use std::net::SocketAddr;
use tao::dpi::{LogicalSize, Size};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::WindowBuilder;
use wry::WebViewBuilder;

#[derive(Debug, Clone, Copy)]
enum AppUserEvent {
    Exit,
}

fn main() {
    let server_only = std::env::args().any(|a| a == "--server-only");
    let skip_auto_update = server_only || std::env::args().any(|a| a == "--no-auto-update");

    let state = AppState::new();

    let event_loop = if server_only {
        None
    } else {
        let el = EventLoopBuilder::<AppUserEvent>::with_user_event().build();
        let proxy = el.create_proxy();
        state.set_exit_handler(move || {
            let _ = proxy.send_event(AppUserEvent::Exit);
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

            // Clean up any leftover `.old` executable from a previous self-update.
            updater::cleanup_old_executable_async();

            // Check GitHub Releases for a newer version of this app on startup.
            spawn_app_update_task(bg_state.clone(), !skip_auto_update);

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
        .build(&event_loop)
        .expect("failed to create native window");

    #[allow(unused_mut)]
    let mut webview_builder = WebViewBuilder::new()
        .with_url(&app_url)
        .with_autoplay(true);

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
            }
            | Event::UserEvent(AppUserEvent::Exit) => {
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    });
}
