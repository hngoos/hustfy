#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod icons;
mod image_canvas;
mod image_ui;
mod notify;
mod signin_webview;
mod single_instance;
mod theme;
mod tray;
mod ui;
mod video_player;
mod video_timeline;
mod video_ui;
mod video_viewer;

use hustfy_lib::events::CoreEvent;
use hustfy_lib::state::AppCore;
use std::sync::Arc;
use tokio::sync::mpsc::unbounded_channel;
use ui::App;

fn main() -> iced::Result {
    let args: Vec<String> = std::env::args().collect();
    if let Some(pos) = args.iter().position(|a| a == "--sign-in") {
        let initial_url = args.get(pos + 1).map(String::as_str).unwrap_or("");
        let profile_dir = args.get(pos + 2).map(String::as_str).unwrap_or("");
        let out_cookies = args.get(pos + 3).map(String::as_str).unwrap_or("");
        let dark = args.get(pos + 4).map(String::as_str) != Some("light");
        let owner_hwnd: u64 = args
            .get(pos + 5)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let site_name = args.get(pos + 6).map(String::as_str).unwrap_or("");
        let clear_domains_path = args.get(pos + 7).map(String::as_str).unwrap_or("");
        let lang = args.get(pos + 8).map(String::as_str).unwrap_or("en");
        let code = signin_webview::run_signin_window(
            initial_url,
            profile_dir,
            out_cookies,
            dark,
            owner_hwnd,
            site_name,
            clear_domains_path,
            lang,
        );
        std::process::exit(code);
    }

    #[cfg(debug_assertions)]
    let qa_mode = args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--qa-video" | "--qa-image" | "--qa-route" | "--qa-light" | "--qa-vi" | "--qa-width"
        )
    });
    #[cfg(not(debug_assertions))]
    let qa_mode = false;

    let start_hidden = !qa_mode && args.iter().any(|a| a == "--tray" || a == "--minimized");
    let _instance_guard = if qa_mode {
        None
    } else {
        let Some(g) = single_instance::acquire_or_notify(!start_hidden) else {
            return Ok(());
        };
        Some(g)
    };
    let mut instance_guard = _instance_guard;

    if !qa_mode {
        tray::sync_start_with_windows_if_enabled();
        hustfy_lib::updater::spawn_startup_temp_cleanup();
    }

    let (tx, rx) = unbounded_channel::<CoreEvent>();
    if let Some(ref mut g) = instance_guard {
        g.spawn_wakeup_listener(tx.clone());
    }
    let core = Arc::new(AppCore::load(tx.clone()));

    let is_vi = hustfy_lib::state::lock_unpoison(&core.config)
        .language
        .eq_ignore_ascii_case("vi");
    let tray_guard = if qa_mode {
        None
    } else {
        // At Windows login Shell_TrayWnd may not exist immediately; retry briefly before giving up.
        let max_attempts = if start_hidden { 5 } else { 1 };
        let mut g_opt = None;
        for attempt in 0..max_attempts {
            if let Ok(g) = tray::init_tray(tx.clone(), is_vi) {
                g_opt = Some(g);
                break;
            }
            if attempt + 1 < max_attempts {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        }
        g_opt
    };
    let tray_ready = tray_guard.is_some();
    let _tray_guard = tray_guard;

    ui::set_bootstrap(core, rx, start_hidden && tray_ready, tray_ready);

    iced::daemon(App::boot, App::update, App::view)
        .title(App::title)
        .theme(App::theme)
        .subscription(App::subscription)
        .default_font(iced::Font {
            family: iced::font::Family::Name("Segoe UI"),
            weight: iced::font::Weight::Bold,
            ..iced::Font::DEFAULT
        })
        .run()
}
