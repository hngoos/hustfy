use hustfy_lib::events::{CoreEvent, EventTx};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub struct TrayGuard {
    _tray: TrayIcon,
}

#[cfg(windows)]
const HKEY_CURRENT_USER: *mut std::ffi::c_void = 0x8000_0001usize as *mut std::ffi::c_void;
#[cfg(windows)]
const KEY_READ: u32 = 0x20019;
#[cfg(windows)]
const KEY_SET_VALUE: u32 = 0x0002;
#[cfg(windows)]
const REG_SZ: u32 = 1;
#[cfg(windows)]
const ERROR_SUCCESS: i32 = 0;
#[cfg(windows)]
const ERROR_FILE_NOT_FOUND: i32 = 2;

#[cfg(windows)]
#[link(name = "advapi32")]
extern "system" {
    fn RegOpenKeyExW(
        hkey: *mut std::ffi::c_void,
        sub_key: *const u16,
        options: u32,
        sam_desired: u32,
        result: *mut *mut std::ffi::c_void,
    ) -> i32;
    fn RegQueryValueExW(
        hkey: *mut std::ffi::c_void,
        value_name: *const u16,
        reserved: *mut u32,
        value_type: *mut u32,
        data: *mut u8,
        data_len: *mut u32,
    ) -> i32;
    fn RegSetValueExW(
        hkey: *mut std::ffi::c_void,
        value_name: *const u16,
        reserved: u32,
        value_type: u32,
        data: *const u8,
        data_len: u32,
    ) -> i32;
    fn RegDeleteValueW(hkey: *mut std::ffi::c_void, value_name: *const u16) -> i32;
    fn RegCloseKey(hkey: *mut std::ffi::c_void) -> i32;
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
pub fn is_start_with_windows_enabled() -> bool {
    let sub_key = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    let val_name = wide("Hustfy");
    let mut hkey: *mut std::ffi::c_void = std::ptr::null_mut();
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, sub_key.as_ptr(), 0, KEY_READ, &mut hkey)
            != ERROR_SUCCESS
        {
            return false;
        }
        let mut data_len: u32 = 0;
        let rc = RegQueryValueExW(
            hkey,
            val_name.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut data_len,
        );
        let _ = RegCloseKey(hkey);
        rc == ERROR_SUCCESS && data_len > 2
    }
}

#[cfg(not(windows))]
pub fn is_start_with_windows_enabled() -> bool {
    false
}

#[cfg(windows)]
pub fn set_start_with_windows(enabled: bool) -> Result<(), String> {
    let sub_key = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    let val_name = wide("Hustfy");
    let mut hkey: *mut std::ffi::c_void = std::ptr::null_mut();
    unsafe {
        let rc = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            sub_key.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        );
        if rc != ERROR_SUCCESS {
            return Err(format!("Failed to open startup registry key ({})", rc));
        }
        let res = if enabled {
            let exe = std::env::current_exe().map_err(|e| {
                let _ = RegCloseKey(hkey);
                e.to_string()
            })?;
            let cmd = wide(&format!("\"{}\"", exe.to_string_lossy()));
            let byte_len = (cmd.len() * 2) as u32;
            let set_rc = RegSetValueExW(
                hkey,
                val_name.as_ptr(),
                0,
                REG_SZ,
                cmd.as_ptr() as *const u8,
                byte_len,
            );
            if set_rc == ERROR_SUCCESS {
                Ok(())
            } else {
                Err(format!("Failed to write startup registry value ({})", set_rc))
            }
        } else {
            let del_rc = RegDeleteValueW(hkey, val_name.as_ptr());
            if del_rc == ERROR_SUCCESS || del_rc == ERROR_FILE_NOT_FOUND {
                Ok(())
            } else {
                Err(format!("Failed to delete startup registry value ({})", del_rc))
            }
        };
        let _ = RegCloseKey(hkey);
        res
    }
}

#[cfg(not(windows))]
pub fn set_start_with_windows(_enabled: bool) -> Result<(), String> {
    Ok(())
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
    let folder_item = MenuItem::with_id("open_folder", "Open Save Folder", true, None);
    let startup_initial = is_start_with_windows_enabled();
    let startup_item = CheckMenuItem::with_id(
        "startup",
        "Start with Windows",
        true,
        startup_initial,
        None,
    );
    let startup_checked = Arc::new(AtomicBool::new(startup_initial));
    let quit_item = MenuItem::with_id("quit", "Quit", true, None);

    menu.append(&open_item).map_err(|e| e.to_string())?;
    menu.append(&folder_item).map_err(|e| e.to_string())?;
    menu.append(&PredefinedMenuItem::separator())
        .map_err(|e| e.to_string())?;
    menu.append(&startup_item).map_err(|e| e.to_string())?;
    menu.append(&PredefinedMenuItem::separator())
        .map_err(|e| e.to_string())?;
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
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        match event.id.0.as_str() {
            "open" => {
                let _ = menu_tx.send(CoreEvent::TrayShowWindow);
            }
            "open_folder" => {
                let _ = menu_tx.send(CoreEvent::TrayOpenFolder);
            }
            "startup" => {
                let prev = startup_checked.fetch_xor(true, Ordering::AcqRel);
                let enabled = !prev;
                if set_start_with_windows(enabled).is_err() {
                    startup_checked.store(prev, Ordering::Release);
                } else {
                    let _ = menu_tx.send(CoreEvent::TrayToggleStartup(enabled));
                }
            }
            "quit" => {
                let _ = menu_tx.send(CoreEvent::TrayQuit);
            }
            _ => {}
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
