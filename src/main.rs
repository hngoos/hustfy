#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod icons;
mod theme;
mod tray;
mod ui;

use hustfy_lib::events::CoreEvent;
use hustfy_lib::state::AppCore;
use std::sync::Arc;
use tokio::sync::mpsc::unbounded_channel;
use ui::App;

fn main() -> iced::Result {
    let (tx, rx) = unbounded_channel::<CoreEvent>();
    let core = Arc::new(AppCore::load(tx.clone()));

    // Keep tray handle alive for the entire lifetime of the process.
    let _tray_guard = tray::init_tray(tx).ok();

    ui::set_bootstrap(core, rx);

    iced::daemon(App::boot, App::update, App::view)
        .title(App::title)
        .theme(App::theme)
        .subscription(App::subscription)
        .default_font(iced::Font::with_name("Segoe UI"))
        .run()
}
