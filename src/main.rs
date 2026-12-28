#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod icons;
mod image_canvas;
mod image_ui;
mod notify;
mod single_instance;
mod theme;
mod tray;
mod ui;

use hustfy_lib::events::CoreEvent;
use hustfy_lib::state::AppCore;
use std::sync::Arc;
use tokio::sync::mpsc::unbounded_channel;
use ui::App;

fn main() -> iced::Result {
    let Some(mut instance_guard) = single_instance::acquire_or_notify() else {
        return Ok(());
    };

    let start_hidden = std::env::args().any(|a| a == "--tray" || a == "--minimized");
    tray::sync_start_with_windows_if_enabled();
    hustfy_lib::updater::spawn_startup_temp_cleanup();

    let (tx, rx) = unbounded_channel::<CoreEvent>();
    instance_guard.spawn_wakeup_listener(tx.clone());
    let core = Arc::new(AppCore::load(tx.clone()));

    // Keep tray handle and single-instance guard alive for the entire lifetime of the process.
    let _tray_guard = tray::init_tray(tx).ok();

    ui::set_bootstrap(core, rx, start_hidden);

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
