#[cfg(not(windows))]
pub fn run_signin_window(
    _initial_url: &str,
    _profile_dir: &str,
    _out_cookies: &str,
    _dark: bool,
) -> i32 {
    eprintln!("Built-in sign-in window is currently supported on Windows only.");
    1
}

#[cfg(windows)]
pub fn run_signin_window(
    initial_url: &str,
    profile_dir: &str,
    out_cookies: &str,
    dark: bool,
) -> i32 {
    match imp::run(initial_url, profile_dir, out_cookies, dark) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{}", e);
            1
        }
    }
}

#[cfg(windows)]
mod imp {
    use hustfy_lib::downloader::{format_netscape_cookies, NetscapeCookie};
    use hustfy_lib::state::{bundled_tool_search_dirs, write_file_atomic};
    use std::cell::{Cell, RefCell};
    use std::ffi::c_void;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2, ICoreWebView2Controller, ICoreWebView2CookieList, ICoreWebView2Environment,
        ICoreWebView2Settings2, ICoreWebView2_2,
    };
    use webview2_com::{
        take_pwstr, CreateCoreWebView2ControllerCompletedHandler,
        CreateCoreWebView2EnvironmentCompletedHandler, GetCookiesCompletedHandler,
    };
    use windows::core::{w, Interface, HRESULT, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, UpdateWindow};
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
        GetMessageW, GetSystemMetrics, GetWindowLongPtrW, LoadCursorW, MsgWaitForMultipleObjects,
        PeekMessageW, PostQuitMessage, RegisterClassW, SetWindowLongPtrW, ShowWindow,
        TranslateMessage, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, IDC_ARROW, MSG,
        PM_REMOVE, QS_ALLINPUT, SM_CXSCREEN, SM_CYSCREEN, SW_SHOW, WINDOW_EX_STYLE, WM_CLOSE,
        WM_DESTROY, WM_QUIT, WM_SIZE, WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    type CreateEnvFn = unsafe extern "system" fn(
        browser_executable_folder: PCWSTR,
        user_data_folder: PCWSTR,
        environment_options: *mut c_void,
        environment_created_handler: *mut c_void,
    ) -> HRESULT;

    struct WindowState {
        hwnd: HWND,
        controller: RefCell<Option<ICoreWebView2Controller>>,
        webview: RefCell<Option<ICoreWebView2>>,
        out_cookies: PathBuf,
        closing: Cell<bool>,
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn find_webview2_loader(profile_dir: &Path) -> Option<PathBuf> {
        let data_dir = profile_dir.parent();
        for dir in bundled_tool_search_dirs(data_dir) {
            let cand = dir.join("webview2").join("WebView2Loader.dll");
            if cand.is_file() {
                return Some(cand);
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                for rel in [
                    dir.join("tools").join("webview2").join("WebView2Loader.dll"),
                    dir.join("WebView2Loader.dll"),
                ] {
                    if rel.is_file() {
                        return Some(rel);
                    }
                }
                // Dev fallback: target\{debug,release}\build\webview2-com-sys-*\out\x64\WebView2Loader.dll
                let build_dir = dir.join("build");
                if let Ok(entries) = fs::read_dir(&build_dir) {
                    for e in entries.flatten() {
                        let name = e.file_name().to_string_lossy().into_owned();
                        if name.starts_with("webview2-com-sys-") {
                            let cand = e.path().join("out").join("x64").join("WebView2Loader.dll");
                            if cand.is_file() {
                                return Some(cand);
                            }
                        }
                    }
                }
            }
        }
        None
    }

    fn launcher_html(dark: bool) -> String {
        let (bg, fg, card, border, muted, accent, accent_fg) = if dark {
            (
                "#0A0A0A", "#F4F4F5", "#141414", "#262626", "#8A8A93", "#F4F4F5", "#0A0A0A",
            )
        } else {
            (
                "#FFFFFF", "#111111", "#F7F7F8", "#E2E2E6", "#5A5A63", "#111111", "#FFFFFF",
            )
        };
        format!(
            r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Hustfy Sign in</title>
<style>
  * {{ box-sizing: border-box; font-family: "Segoe UI", system-ui, sans-serif; }}
  body {{ margin: 0; background: {bg}; color: {fg}; padding: 42px 32px; display: flex; justify-content: center; }}
  .wrap {{ width: 100%; max-width: 680px; }}
  h1 {{ font-size: 22px; margin: 0 0 8px; }}
  p {{ margin: 0 0 24px; color: {muted}; font-size: 13.5px; line-height: 1.5; }}
  .grid {{ display: grid; grid-template-columns: repeat(auto-fill, minmax(150px, 1fr)); gap: 10px; margin-bottom: 24px; }}
  a.card {{ display: block; text-decoration: none; color: {fg}; background: {card}; border: 1px solid {border}; border-radius: 8px; padding: 14px 16px; font-weight: 600; font-size: 13.5px; text-align: center; }}
  a.card:hover {{ border-color: {fg}; }}
  form {{ display: flex; gap: 8px; }}
  input {{ flex: 1; background: {card}; color: {fg}; border: 1px solid {border}; border-radius: 7px; padding: 10px 12px; font-size: 13px; }}
  button {{ background: {accent}; color: {accent_fg}; border: none; border-radius: 7px; padding: 10px 18px; font-weight: 600; font-size: 13px; cursor: pointer; }}
</style>
</head>
<body>
  <div class="wrap">
    <h1>Sign in to download advanced links</h1>
    <p>Choose a site below, sign in normally, then close this window. Hustfy saves your session locally so you won't need to sign in again.</p>
    <div class="grid">
      <a class="card" href="https://accounts.pixiv.net/login">Pixiv</a>
      <a class="card" href="https://x.com/i/flow/login">X / Twitter</a>
      <a class="card" href="https://www.tiktok.com/login">TikTok</a>
      <a class="card" href="https://www.instagram.com/accounts/login/">Instagram</a>
      <a class="card" href="https://www.reddit.com/login/">Reddit</a>
      <a class="card" href="https://accounts.google.com/ServiceLogin?service=youtube&continue=https://www.youtube.com/">YouTube</a>
      <a class="card" href="https://accounts.google.com/ServiceLogin?continue=https://drive.google.com/">Google Drive</a>
    </div>
    <form onsubmit="var v=document.getElementById('u').value.trim(); if(!v) return false; if(!/^https?:\/\//i.test(v)) v='https://'+v; location.href=v; return false;">
      <input id="u" placeholder="Or enter another website URL (e.g. https://...)" />
      <button type="submit">Go</button>
    </form>
  </div>
</body>
</html>"#
        )
    }

    fn wait_with_pump<T>(rx: &mpsc::Receiver<T>, timeout: Duration) -> Result<T, String> {
        let deadline = Instant::now() + timeout;
        let mut msg = MSG::default();
        loop {
            if let Ok(val) = rx.try_recv() {
                return Ok(val);
            }
            if Instant::now() >= deadline {
                return Err("Timed out waiting for WebView2.".into());
            }
            unsafe {
                while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        return Err("Window closed.".into());
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if let Ok(val) = rx.try_recv() {
                    return Ok(val);
                }
                let _ = MsgWaitForMultipleObjects(None, false, 20, QS_ALLINPUT);
            }
        }
    }

    fn extract_cookies_list(list: &ICoreWebView2CookieList) -> Vec<NetscapeCookie> {
        let mut out = Vec::new();
        let mut count = 0u32;
        if unsafe { list.Count(&mut count) }.is_err() {
            return out;
        }
        for i in 0..count {
            let Ok(cookie) = (unsafe { list.GetValueAtIndex(i) }) else {
                continue;
            };
            let mut raw_name = PWSTR::null();
            let mut raw_val = PWSTR::null();
            let mut raw_dom = PWSTR::null();
            let mut raw_path = PWSTR::null();
            let mut expires = 0.0f64;
            let mut is_secure = BOOL::default();
            let mut is_http_only = BOOL::default();
            unsafe {
                if cookie.Name(&mut raw_name).is_err()
                    || cookie.Value(&mut raw_val).is_err()
                    || cookie.Domain(&mut raw_dom).is_err()
                    || cookie.Path(&mut raw_path).is_err()
                {
                    let _ = take_pwstr(raw_name);
                    let _ = take_pwstr(raw_val);
                    let _ = take_pwstr(raw_dom);
                    let _ = take_pwstr(raw_path);
                    continue;
                }
                let _ = cookie.Expires(&mut expires);
                let _ = cookie.IsSecure(&mut is_secure);
                let _ = cookie.IsHttpOnly(&mut is_http_only);
            }
            let name = take_pwstr(raw_name);
            let value = take_pwstr(raw_val);
            let dom_str = take_pwstr(raw_dom);
            let path = take_pwstr(raw_path);
            let include_subdomains = dom_str.starts_with('.');
            let domain = dom_str.trim_start_matches('.').to_ascii_lowercase();
            let exp_i64 = if !expires.is_finite() || expires <= 0.0 {
                0
            } else {
                expires.floor() as i64
            };
            out.push(NetscapeCookie {
                domain,
                include_subdomains,
                path: if path.is_empty() { "/".into() } else { path },
                secure: is_secure.as_bool(),
                http_only: is_http_only.as_bool(),
                expires: exp_i64,
                name,
                value,
            });
        }
        out
    }

    fn export_cookies_before_close(state: &WindowState) {
        let Some(wv) = state.webview.borrow().clone() else {
            return;
        };
        let Ok(wv2) = wv.cast::<ICoreWebView2_2>() else {
            return;
        };
        let Ok(mgr) = (unsafe { wv2.CookieManager() }) else {
            return;
        };
        let (tx, rx) = mpsc::channel::<Vec<NetscapeCookie>>();
        let handler = GetCookiesCompletedHandler::create(Box::new(move |res, list_opt| {
            let cookies = if res.is_ok() {
                list_opt
                    .as_ref()
                    .map(extract_cookies_list)
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let _ = tx.send(cookies);
            Ok(())
        }));
        if unsafe { mgr.GetCookies(w!(""), &handler) }.is_err() {
            return;
        }
        if let Ok(cookies) = wait_with_pump(&rx, Duration::from_secs(4)) {
            if !cookies.is_empty() {
                let text = format_netscape_cookies(&cookies);
                let _ = write_file_atomic(&state.out_cookies, text.as_bytes());
            }
        }
    }

    fn resize_controller(state: &WindowState) {
        let mut rect = RECT::default();
        if unsafe { GetClientRect(state.hwnd, &mut rect) }.is_ok() {
            if let Some(ctrl) = state.controller.borrow().as_ref() {
                let _ = unsafe { ctrl.SetBounds(rect) };
            }
        }
    }

    unsafe extern "system" fn wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WindowState;
        if !ptr.is_null() {
            let state = unsafe { &*ptr };
            match msg {
                WM_SIZE => {
                    resize_controller(state);
                    return LRESULT(0);
                }
                WM_CLOSE => {
                    if !state.closing.replace(true) {
                        export_cookies_before_close(state);
                        if let Some(ctrl) = state.controller.borrow_mut().take() {
                            let _ = unsafe { ctrl.Close() };
                        }
                        let _ = state.webview.borrow_mut().take();
                        let _ = unsafe { DestroyWindow(hwnd) };
                    }
                    return LRESULT(0);
                }
                WM_DESTROY => {
                    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
                    let _ = unsafe { Rc::from_raw(ptr) };
                    unsafe { PostQuitMessage(0) };
                    return LRESULT(0);
                }
                _ => {}
            }
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    pub fn run(
        initial_url: &str,
        profile_dir: &str,
        out_cookies: &str,
        dark: bool,
    ) -> Result<(), String> {
        let profile_path = PathBuf::from(profile_dir);
        fs::create_dir_all(&profile_path)
            .map_err(|e| format!("Failed to create sign-in profile directory: {}", e))?;
        let loader_path = find_webview2_loader(&profile_path).ok_or_else(|| {
            "WebView2Loader.dll not found inside Hustfy tools folder.".to_string()
        })?;

        let lib = unsafe { libloading::Library::new(&loader_path) }
            .map_err(|e| format!("Failed to load WebView2Loader.dll: {}", e))?;
        let create_env: CreateEnvFn = unsafe {
            let sym = lib
                .get::<CreateEnvFn>(b"CreateCoreWebView2EnvironmentWithOptions\0")
                .map_err(|e| format!("Missing WebView2 entry point: {}", e))?;
            *sym
        };

        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }

        let res = (|| -> Result<(), String> {
            let hinst = unsafe { GetModuleHandleW(None) }
                .map_err(|e| format!("GetModuleHandleW failed: {}", e))?;
            let class_name = to_wide("HustfySignInWindow");
            let bg_color = if dark { 0x000A_0A0A } else { 0x00FF_FFFF };
            let bg_brush = unsafe { CreateSolidBrush(windows::Win32::Foundation::COLORREF(bg_color)) };

            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wndproc),
                hInstance: hinst.into(),
                hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
                hbrBackground: bg_brush,
                lpszClassName: PCWSTR::from_raw(class_name.as_ptr()),
                ..Default::default()
            };
            unsafe { RegisterClassW(&wc) };

            let win_w = 1040;
            let win_h = 720;
            let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
            let screen_h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
            let x = ((screen_w - win_w) / 2).max(20);
            let y = ((screen_h - win_h) / 2).max(20);
            let title = to_wide("Hustfy — Sign in (close when done)");

            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    PCWSTR::from_raw(class_name.as_ptr()),
                    PCWSTR::from_raw(title.as_ptr()),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    x,
                    y,
                    win_w,
                    win_h,
                    None,
                    None,
                    hinst,
                    None,
                )
            }
            .map_err(|e| {
                let _ = unsafe { DeleteObject(bg_brush) };
                format!("Failed to create sign-in window: {}", e)
            })?;

            let state = Rc::new(WindowState {
                hwnd,
                controller: RefCell::new(None),
                webview: RefCell::new(None),
                out_cookies: PathBuf::from(out_cookies),
                closing: Cell::new(false),
            });
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, Rc::into_raw(Rc::clone(&state)) as isize);
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = UpdateWindow(hwnd);
            }

            let user_data_w = to_wide(profile_dir);
            let (env_tx, env_rx) = mpsc::channel::<Result<ICoreWebView2Environment, String>>();
            let env_handler =
                CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |hr, env| {
                    let out = if hr.is_ok() {
                        env.ok_or_else(|| "WebView2 returned no environment.".to_string())
                    } else {
                        Err("Microsoft Edge WebView2 Runtime is required for built-in sign-in."
                            .to_string())
                    };
                    let _ = env_tx.send(out);
                    Ok(())
                }));
            let hr = unsafe {
                create_env(
                    PCWSTR::null(),
                    PCWSTR::from_raw(user_data_w.as_ptr()),
                    std::ptr::null_mut(),
                    env_handler.as_raw(),
                )
            };
            if hr.is_err() {
                let _ = unsafe { DestroyWindow(hwnd) };
                let _ = unsafe { DeleteObject(bg_brush) };
                return Err(
                    "Microsoft Edge WebView2 Runtime is required for built-in sign-in.".into(),
                );
            }
            let env = wait_with_pump(&env_rx, Duration::from_secs(20))??;

            let (ctrl_tx, ctrl_rx) = mpsc::channel::<Result<ICoreWebView2Controller, String>>();
            let ctrl_handler =
                CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |hr, ctrl| {
                    let out = if hr.is_ok() {
                        ctrl.ok_or_else(|| "WebView2 returned no controller.".to_string())
                    } else {
                        Err(format!("Failed to initialize WebView2 controller: {:?}", hr))
                    };
                    let _ = ctrl_tx.send(out);
                    Ok(())
                }));
            unsafe { env.CreateCoreWebView2Controller(hwnd, &ctrl_handler) }
                .map_err(|e| format!("Failed to create WebView2 controller: {}", e))?;
            let controller = wait_with_pump(&ctrl_rx, Duration::from_secs(20))??;
            let webview = unsafe { controller.CoreWebView2() }
                .map_err(|e| format!("Failed to access WebView2 instance: {}", e))?;

            if let Ok(settings) = unsafe { webview.Settings() } {
                if let Ok(s2) = settings.cast::<ICoreWebView2Settings2>() {
                    let ua = to_wide("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36");
                    let _ = unsafe { s2.SetUserAgent(PCWSTR::from_raw(ua.as_ptr())) };
                }
            }

            *state.controller.borrow_mut() = Some(controller);
            *state.webview.borrow_mut() = Some(webview.clone());
            resize_controller(&state);

            if !initial_url.trim().is_empty() {
                let nav = to_wide(initial_url.trim());
                let _ = unsafe { webview.Navigate(PCWSTR::from_raw(nav.as_ptr())) };
            } else {
                let html = to_wide(&launcher_html(dark));
                let _ = unsafe { webview.NavigateToString(PCWSTR::from_raw(html.as_ptr())) };
            }

            drop(state);
            let mut msg = MSG::default();
            while unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) }.0 > 0 {
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            let _ = unsafe { DeleteObject(bg_brush) };
            Ok(())
        })();

        unsafe { CoUninitialize() };
        drop(lib);
        res
    }
}
