use hustfy_lib::events::{CoreEvent, EventTx};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub struct TrayGuard {
    _tray: TrayIcon,
}

fn decode_tray_icon() -> Result<Icon, String> {
    let bytes = include_bytes!("../assets/icon-32.png");
    let img = image::load_from_memory(bytes)
        .map_err(|e| format!("Failed to decode tray icon: {}", e))?
        .to_rgba8();
    let (w, h) = img.dimensions();
    Icon::from_rgba(img.into_raw(), w, h)
        .map_err(|e| format!("Failed to create tray icon: {}", e))
}

pub fn init_tray(events: EventTx) -> Result<TrayGuard, String> {
    let menu = Menu::new();
    let open_item = MenuItem::with_id("open", "Open Hustfy", true, None);
    menu.append(&open_item).map_err(|e| e.to_string())?;
    menu.append(&PredefinedMenuItem::separator())
        .map_err(|e| e.to_string())?;
    let quit_item = MenuItem::with_id("quit", "Quit", true, None);
    menu.append(&quit_item).map_err(|e| e.to_string())?;

    let icon_tx = events.clone();
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
        {
            let _ = icon_tx.send(CoreEvent::TrayShowWindow);
        }
    }));

    let menu_tx = events;
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
        let id = event.id.0.as_str();
        if id == "open" {
            let _ = menu_tx.send(CoreEvent::TrayShowWindow);
        } else if id == "quit" {
            let _ = menu_tx.send(CoreEvent::TrayQuit);
        }
    })));

    let icon = decode_tray_icon()?;
    let tray = TrayIconBuilder::new()
        .with_tooltip("Hustfy")
        .with_icon(icon)
        .with_menu(Box::new(menu))
        .build()
        .map_err(|e| format!("Failed to build system tray: {}", e))?;

    Ok(TrayGuard { _tray: tray })
}

#[cfg(windows)]
pub fn trim_working_set() {
    extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn SetProcessWorkingSetSize(
            process: *mut std::ffi::c_void,
            min_size: usize,
            max_size: usize,
        ) -> i32;
    }
    unsafe {
        let proc_handle = GetCurrentProcess();
        let _ = SetProcessWorkingSetSize(proc_handle, usize::MAX, usize::MAX);
    }
}

#[cfg(not(windows))]
pub fn trim_working_set() {}
