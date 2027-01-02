use hustfy_lib::events::{CoreEvent, EventTx};
use std::sync::Arc;
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub struct TrayGuard {
    _tray: TrayIcon,
}

thread_local! {
    static TRAY_MENU_ITEMS: std::cell::RefCell<Option<(MenuItem, MenuItem)>> = const { std::cell::RefCell::new(None) };
}

pub fn set_tray_language(vi: bool) {
    TRAY_MENU_ITEMS.with(|cell| {
        if let Some((open_item, quit_item)) = cell.borrow().as_ref() {
            open_item.set_text(if vi { "Mở Hustfy" } else { "Open Hustfy" });
            quit_item.set_text(if vi { "Thoát Hustfy" } else { "Quit Hustfy" });
        }
    });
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
    fn RegCreateKeyExW(
        hkey: *mut std::ffi::c_void,
        sub_key: *const u16,
        reserved: u32,
        class: *mut u16,
        options: u32,
        sam_desired: u32,
        security_attributes: *const std::ffi::c_void,
        result: *mut *mut std::ffi::c_void,
        disposition: *mut u32,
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
        let mut disposition: u32 = 0;
        let rc = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            sub_key.as_ptr(),
            0,
            std::ptr::null_mut(),
            0,
            KEY_SET_VALUE,
            std::ptr::null(),
            &mut hkey,
            &mut disposition,
        );
        if rc != ERROR_SUCCESS {
            return Err(format!("Failed to open startup registry key ({})", rc));
        }
        let res = if enabled {
            let exe = std::env::current_exe().map_err(|e| {
                let _ = RegCloseKey(hkey);
                e.to_string()
            })?;
            let cmd = wide(&format!("\"{}\" --tray", exe.to_string_lossy()));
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

pub fn sync_start_with_windows_if_enabled() {
    if !is_start_with_windows_enabled() {
        return;
    }
    if let Some(dir) = hustfy_lib::state::exe_dir() {
        if !hustfy_lib::state::is_dev_target_dir(&dir) {
            let _ = set_start_with_windows(true);
        }
    }
}

#[cfg(windows)]
pub fn apply_window_taskbar_icon(hwnd_raw: u64) {
    use std::ffi::c_void;

    if hwnd_raw == 0 {
        return;
    }
    const IMAGE_ICON: u32 = 1;
    const LR_DEFAULTSIZE: u32 = 0x0000_0040;
    const LR_SHARED: u32 = 0x0000_8000;
    const WM_SETICON: u32 = 0x0080;
    const ICON_SMALL: usize = 0;
    const ICON_BIG: usize = 1;
    const SM_CXSMICON: i32 = 49;
    const SM_CYSMICON: i32 = 50;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(module_name: *const u16) -> *mut c_void;
    }
    #[link(name = "user32")]
    extern "system" {
        fn LoadImageW(
            inst: *mut c_void,
            name: *const u16,
            img_type: u32,
            cx: i32,
            cy: i32,
            load: u32,
        ) -> *mut c_void;
        fn GetSystemMetrics(index: i32) -> i32;
        fn SendMessageW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> isize;
    }

    #[allow(clippy::manual_dangling_ptr)]
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        if hinst.is_null() {
            return;
        }
        let hwnd = hwnd_raw as *mut c_void;
        // Win32 MAKEINTRESOURCEW(1): integer resource ID 1, not a memory pointer.
        let big = LoadImageW(
            hinst,
            1usize as *const u16,
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE | LR_SHARED,
        );
        if !big.is_null() {
            let _ = SendMessageW(hwnd, WM_SETICON, ICON_BIG, big as isize);
        }
        let sm_w = GetSystemMetrics(SM_CXSMICON);
        let sm_h = GetSystemMetrics(SM_CYSMICON);
        let small = LoadImageW(hinst, 1usize as *const u16, IMAGE_ICON, sm_w, sm_h, LR_SHARED);
        if !small.is_null() {
            let _ = SendMessageW(hwnd, WM_SETICON, ICON_SMALL, small as isize);
        }
    }
}

#[cfg(not(windows))]
pub fn apply_window_taskbar_icon(_hwnd_raw: u64) {}

fn decode_tray_icon() -> Result<Icon, String> {
    let bytes = include_bytes!("../assets/icon-32.png");
    let img = image::load_from_memory(bytes)
        .map_err(|e| format!("Failed to decode tray icon: {}", e))?
        .to_rgba8();
    let (w, h) = img.dimensions();
    Icon::from_rgba(img.into_raw(), w, h)
        .map_err(|e| format!("Failed to create tray icon: {}", e))
}

pub fn init_tray(events: EventTx, vi: bool) -> Result<TrayGuard, String> {
    let menu = Menu::new();
    let open_item = MenuItem::with_id("open", if vi { "Mở Hustfy" } else { "Open Hustfy" }, true, None);
    let quit_item = MenuItem::with_id("quit", if vi { "Thoát Hustfy" } else { "Quit Hustfy" }, true, None);

    menu.append(&open_item).map_err(|e| e.to_string())?;
    menu.append(&quit_item).map_err(|e| e.to_string())?;
    TRAY_MENU_ITEMS.with(|cell| {
        *cell.borrow_mut() = Some((open_item, quit_item));
    });

    let icon_tx = events.clone();
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| match event {
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        }
        | TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } => {
            let _ = icon_tx.send(CoreEvent::TrayShowWindow);
        }
        _ => {}
    }));

    let menu_tx = events;
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        match event.id.0.as_str() {
            "open" => {
                let _ = menu_tx.send(CoreEvent::TrayShowWindow);
            }
            "quit" => {
                let _ = menu_tx.send(CoreEvent::TrayQuit);
            }
            _ => {}
        }
    })));

    let icon = decode_tray_icon()?;
    let tray = TrayIconBuilder::new()
        .with_tooltip(format!("Hustfy v{}", hustfy_lib::updater::CURRENT_VERSION))
        .with_icon(icon)
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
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
