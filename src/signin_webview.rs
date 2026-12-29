#[cfg(not(windows))]
pub fn run_signin_window(
    _initial_url: &str,
    _profile_dir: &str,
    _out_cookies: &str,
    _dark: bool,
    _owner_hwnd: u64,
    _site_name: &str,
) -> i32 {
    eprintln!("Built-in sign-in popup is currently supported on Windows only.");
    1
}

#[cfg(windows)]
pub fn run_signin_window(
    initial_url: &str,
    profile_dir: &str,
    out_cookies: &str,
    dark: bool,
    owner_hwnd: u64,
    site_name: &str,
) -> i32 {
    match imp::run(initial_url, profile_dir, out_cookies, dark, owner_hwnd, site_name) {
        Ok(true) => 2,  // Signed out
        Ok(false) => 0, // Saved / closed normally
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
        ICoreWebView2_2,
    };
    use webview2_com::{
        take_pwstr, CreateCoreWebView2ControllerCompletedHandler,
        CreateCoreWebView2EnvironmentCompletedHandler, GetCookiesCompletedHandler,
    };
    use windows::core::{w, Interface, HRESULT, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{BOOL, COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWCP_ROUND, DWMWA_USE_IMMERSIVE_DARK_MODE,
        DWMWA_WINDOW_CORNER_PREFERENCE,
    };
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, ClientToScreen, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject,
        DrawTextW, EndPaint, FillRect, InvalidateRect, LineTo, MoveToEx, RoundRect, ScreenToClient,
        SelectObject, SetBkMode, SetTextColor, UpdateWindow, CLEARTYPE_QUALITY,
        CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT,
        DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, FW_BOLD, FW_SEMIBOLD, HFONT, OUT_DEFAULT_PRECIS,
        PAINTSTRUCT, PS_SOLID, TRANSPARENT,
    };
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::{
        GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
        GetMessageW, GetSystemMetrics, GetWindowLongPtrW, IsIconic, IsWindow, KillTimer,
        LoadCursorW, MsgWaitForMultipleObjects, PeekMessageW, PostMessageW, PostQuitMessage,
        RegisterClassW, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage,
        CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, HTCAPTION, HTCLIENT, IDC_ARROW, MSG, PM_REMOVE,
        QS_ALLINPUT, SM_CXSCREEN, SM_CYSCREEN, SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE, SW_SHOW,
        SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_LBUTTONUP,
        WM_MOUSEMOVE, WM_NCHITTEST, WM_PAINT, WM_QUIT, WM_SIZE, WM_TIMER, WNDCLASSW,
        WS_CLIPCHILDREN, WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
    };

    const WM_MOUSELEAVE: u32 = 0x02A3;

    type CreateEnvFn = unsafe extern "system" fn(
        browser_executable_folder: PCWSTR,
        user_data_folder: PCWSTR,
        environment_options: *mut c_void,
        environment_created_handler: *mut c_void,
    ) -> HRESULT;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum HeaderBtn {
        SignOut,
        Done,
        Close,
    }

    struct HeaderLayout {
        sign_out: RECT,
        done: RECT,
        close: RECT,
        title: RECT,
    }

    struct ThemeColors {
        header_bg: COLORREF,
        border: COLORREF,
        text: COLORREF,
        muted: COLORREF,
        hover: COLORREF,
        primary_bg: COLORREF,
        primary_fg: COLORREF,
        primary_hover: COLORREF,
        danger: COLORREF,
    }

    fn colors(dark: bool) -> ThemeColors {
        // COLORREF is 0x00BBGGRR
        if dark {
            ThemeColors {
                header_bg: COLORREF(0x0014_1414),
                border: COLORREF(0x002E_2A2A),
                text: COLORREF(0x00F5_F4F4),
                muted: COLORREF(0x0093_8A8A),
                hover: COLORREF(0x0025_2222),
                primary_bg: COLORREF(0x00F5_F4F4),
                primary_fg: COLORREF(0x000A_0A0A),
                primary_hover: COLORREF(0x00E0_DCDC),
                danger: COLORREF(0x0073_73E5),
            }
        } else {
            ThemeColors {
                header_bg: COLORREF(0x00F8_F7F7),
                border: COLORREF(0x00D8_D4D4),
                text: COLORREF(0x0011_1111),
                muted: COLORREF(0x0063_5A5A),
                hover: COLORREF(0x00EB_E8E8),
                primary_bg: COLORREF(0x0011_1111),
                primary_fg: COLORREF(0x00FF_FFFF),
                primary_hover: COLORREF(0x002E_2A2A),
                danger: COLORREF(0x0018_23B4),
            }
        }
    }

    struct WindowState {
        hwnd: HWND,
        owner: Option<HWND>,
        controller: RefCell<Option<ICoreWebView2Controller>>,
        webview: RefCell<Option<ICoreWebView2>>,
        out_cookies: PathBuf,
        site_title: String,
        dark: bool,
        header_h: Cell<i32>,
        dpi: Cell<i32>,
        font_title: HFONT,
        font_btn: HFONT,
        hovered: Cell<Option<HeaderBtn>>,
        tracking_leave: Cell<bool>,
        closing: Cell<bool>,
        signed_out: Cell<bool>,
        signed_out_flag: Rc<Cell<bool>>,
        last_rect: Cell<(i32, i32, i32, i32)>,
        owner_hidden: Cell<bool>,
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
                let build_dir = dir.join("build");
                if let Ok(entries) = fs::read_dir(&build_dir) {
                    for e in entries.flatten() {
                        let name = e.file_name().to_string_lossy().into_owned();
                        if name.starts_with("webview2-com-sys-") {
                            let cand = e.path().join("out").join("x64").join("WebView2Loader.dll");
                            if cand.is_file() {
                                return Some(cand);
                            }
                        } else if name == "webview2-com-sys" {
                            if let Ok(hashes) = fs::read_dir(e.path()) {
                                for h in hashes.flatten() {
                                    let cand =
                                        h.path().join("out").join("x64").join("WebView2Loader.dll");
                                    if cand.is_file() {
                                        return Some(cand);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        None
    }

    fn scale_px(px: i32, dpi: i32) -> i32 {
        (px * dpi + 48) / 96
    }

    fn compute_in_owner_rect(owner: HWND, dpi: i32) -> (i32, i32, i32, i32) {
        let mut crect = RECT::default();
        let _ = unsafe { GetClientRect(owner, &mut crect) };
        let cw = (crect.right - crect.left).max(320);
        let ch = (crect.bottom - crect.top).max(260);
        let mut origin = POINT { x: 0, y: 0 };
        let _ = unsafe { ClientToScreen(owner, &mut origin) };
        let pad = scale_px(18, dpi);
        let max_w = (cw - pad * 2).max(320);
        let max_h = (ch - pad * 2).max(260);
        let pw = max_w.min(scale_px(820, dpi));
        let ph = max_h.min(scale_px(620, dpi));
        let px = origin.x + (cw - pw) / 2;
        let py = origin.y + (ch - ph) / 2;
        (px, py, pw, ph)
    }

    fn header_layout(client_w: i32, header_h: i32, dpi: i32) -> HeaderLayout {
        let pad_x = scale_px(12, dpi);
        let gap = scale_px(6, dpi);
        let btn_h = scale_px(26, dpi).min(header_h - 8);
        let btn_y = (header_h - btn_h) / 2;

        let close_w = scale_px(28, dpi);
        let done_w = scale_px(56, dpi);
        let sign_out_w = scale_px(66, dpi);

        let close_right = client_w - pad_x;
        let close = RECT {
            left: close_right - close_w,
            top: btn_y,
            right: close_right,
            bottom: btn_y + btn_h,
        };
        let done = RECT {
            left: close.left - gap - done_w,
            top: btn_y,
            right: close.left - gap,
            bottom: btn_y + btn_h,
        };
        let sign_out = RECT {
            left: done.left - gap - sign_out_w,
            top: btn_y,
            right: done.left - gap,
            bottom: btn_y + btn_h,
        };
        let title = RECT {
            left: pad_x + scale_px(2, dpi),
            top: 0,
            right: (sign_out.left - gap).max(pad_x),
            bottom: header_h,
        };
        HeaderLayout {
            sign_out,
            done,
            close,
            title,
        }
    }

    fn pt_in_rect(r: &RECT, x: i32, y: i32) -> bool {
        x >= r.left && x < r.right && y >= r.top && y < r.bottom
    }

    fn hit_test_header(client_w: i32, header_h: i32, dpi: i32, x: i32, y: i32) -> Option<HeaderBtn> {
        let l = header_layout(client_w, header_h, dpi);
        if pt_in_rect(&l.close, x, y) {
            Some(HeaderBtn::Close)
        } else if pt_in_rect(&l.done, x, y) {
            Some(HeaderBtn::Done)
        } else if pt_in_rect(&l.sign_out, x, y) {
            Some(HeaderBtn::SignOut)
        } else {
            None
        }
    }

    fn paint_header(state: &WindowState) {
        let mut ps = PAINTSTRUCT::default();
        let hdc = unsafe { BeginPaint(state.hwnd, &mut ps) };
        if hdc.is_invalid() {
            return;
        }
        let mut cr = RECT::default();
        let _ = unsafe { GetClientRect(state.hwnd, &mut cr) };
        let w = cr.right;
        let h = cr.bottom;
        let hh = state.header_h.get();
        let dpi = state.dpi.get();
        let c = colors(state.dark);
        let l = header_layout(w, hh, dpi);
        let hov = state.hovered.get();

        unsafe {
            // Fill header strip and outer frame background
            let hdr_brush = CreateSolidBrush(c.header_bg);
            FillRect(
                hdc,
                &RECT {
                    left: 0,
                    top: 0,
                    right: w,
                    bottom: h,
                },
                hdr_brush,
            );
            let _ = DeleteObject(hdr_brush);

            let border_pen = CreatePen(PS_SOLID, 1, c.border);
            let old_pen = SelectObject(hdc, border_pen);
            // Bottom divider under header
            let _ = MoveToEx(hdc, 0, hh - 1, None);
            let _ = LineTo(hdc, w, hh - 1);
            // Outer 1px border around popup
            let _ = MoveToEx(hdc, 0, 0, None);
            let _ = LineTo(hdc, w - 1, 0);
            let _ = LineTo(hdc, w - 1, h - 1);
            let _ = LineTo(hdc, 0, h - 1);
            let _ = LineTo(hdc, 0, 0);
            SelectObject(hdc, old_pen);
            let _ = DeleteObject(border_pen);

            let _ = SetBkMode(hdc, TRANSPARENT);
            let old_font = SelectObject(hdc, state.font_title);
            SetTextColor(hdc, c.text);
            let mut title_w: Vec<u16> = state.site_title.encode_utf16().collect();
            let mut title_rc = l.title;
            DrawTextW(
                hdc,
                &mut title_w,
                &mut title_rc,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );

            SelectObject(hdc, state.font_btn);
            let radius = scale_px(6, dpi);

            // Sign out button
            let so_fill = if hov == Some(HeaderBtn::SignOut) {
                c.hover
            } else {
                c.header_bg
            };
            let so_pen = CreatePen(PS_SOLID, 1, if hov == Some(HeaderBtn::SignOut) { c.danger } else { c.border });
            let so_brush = CreateSolidBrush(so_fill);
            let op = SelectObject(hdc, so_pen);
            let ob = SelectObject(hdc, so_brush);
            let _ = RoundRect(hdc, l.sign_out.left, l.sign_out.top, l.sign_out.right, l.sign_out.bottom, radius, radius);
            SelectObject(hdc, op);
            SelectObject(hdc, ob);
            let _ = DeleteObject(so_pen);
            let _ = DeleteObject(so_brush);
            SetTextColor(hdc, if hov == Some(HeaderBtn::SignOut) { c.danger } else { c.muted });
            let mut so_txt: Vec<u16> = "Sign out".encode_utf16().collect();
            let mut so_rc = l.sign_out;
            DrawTextW(hdc, &mut so_txt, &mut so_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

            // Done primary button
            let d_fill = if hov == Some(HeaderBtn::Done) {
                c.primary_hover
            } else {
                c.primary_bg
            };
            let d_pen = CreatePen(PS_SOLID, 1, d_fill);
            let d_brush = CreateSolidBrush(d_fill);
            let op = SelectObject(hdc, d_pen);
            let ob = SelectObject(hdc, d_brush);
            let _ = RoundRect(hdc, l.done.left, l.done.top, l.done.right, l.done.bottom, radius, radius);
            SelectObject(hdc, op);
            SelectObject(hdc, ob);
            let _ = DeleteObject(d_pen);
            let _ = DeleteObject(d_brush);
            SetTextColor(hdc, c.primary_fg);
            let mut d_txt: Vec<u16> = "Done".encode_utf16().collect();
            let mut d_rc = l.done;
            DrawTextW(hdc, &mut d_txt, &mut d_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

            // Close (×) button
            if hov == Some(HeaderBtn::Close) {
                let x_pen = CreatePen(PS_SOLID, 1, c.hover);
                let x_brush = CreateSolidBrush(c.hover);
                let op = SelectObject(hdc, x_pen);
                let ob = SelectObject(hdc, x_brush);
                let _ = RoundRect(hdc, l.close.left, l.close.top, l.close.right, l.close.bottom, radius, radius);
                SelectObject(hdc, op);
                SelectObject(hdc, ob);
                let _ = DeleteObject(x_pen);
                let _ = DeleteObject(x_brush);
            }
            SetTextColor(hdc, if hov == Some(HeaderBtn::Close) { c.text } else { c.muted });
            let mut x_txt: Vec<u16> = "\u{00D7}".encode_utf16().collect();
            let mut x_rc = l.close;
            DrawTextW(hdc, &mut x_txt, &mut x_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

            SelectObject(hdc, old_font);
            let _ = EndPaint(state.hwnd, &ps);
        }
    }

    fn invalidate_header(state: &WindowState) {
        let mut cr = RECT::default();
        if unsafe { GetClientRect(state.hwnd, &mut cr) }.is_ok() {
            let rc = RECT {
                left: 0,
                top: 0,
                right: cr.right,
                bottom: state.header_h.get(),
            };
            unsafe {
                let _ = InvalidateRect(state.hwnd, Some(&rc), false);
            }
        }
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
            let top = state.header_h.get();
            let bounds = RECT {
                left: 1,
                top,
                right: (rect.right - 1).max(1),
                bottom: (rect.bottom - 1).max(top),
            };
            if let Some(ctrl) = state.controller.borrow().as_ref() {
                let _ = unsafe { ctrl.SetBounds(bounds) };
            }
        }
    }

    fn close_window(state: &WindowState, sign_out: bool) {
        if state.closing.replace(true) {
            return;
        }
        if sign_out {
            state.signed_out.set(true);
            state.signed_out_flag.set(true);
        } else {
            export_cookies_before_close(state);
        }
        if let Some(ctrl) = state.controller.borrow_mut().take() {
            let _ = unsafe { ctrl.Close() };
        }
        let _ = state.webview.borrow_mut().take();
        let _ = unsafe { DestroyWindow(state.hwnd) };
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
                    invalidate_header(state);
                    return LRESULT(0);
                }
                WM_PAINT => {
                    paint_header(state);
                    return LRESULT(0);
                }
                WM_NCHITTEST => {
                    let sx = (lparam.0 & 0xFFFF) as i16 as i32;
                    let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                    let mut pt = POINT { x: sx, y: sy };
                    if unsafe { ScreenToClient(hwnd, &mut pt) }.as_bool() {
                        let hh = state.header_h.get();
                        if pt.y >= 0 && pt.y < hh {
                            let mut cr = RECT::default();
                            let _ = unsafe { GetClientRect(hwnd, &mut cr) };
                            if state.owner.is_some()
                                || hit_test_header(cr.right, hh, state.dpi.get(), pt.x, pt.y)
                                    .is_some()
                            {
                                return LRESULT(HTCLIENT as isize);
                            }
                            return LRESULT(HTCAPTION as isize);
                        }
                    }
                }
                WM_MOUSEMOVE => {
                    if !state.tracking_leave.replace(true) {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        let _ = unsafe { TrackMouseEvent(&mut tme) };
                    }
                    let mx = (lparam.0 & 0xFFFF) as i16 as i32;
                    let my = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                    let mut cr = RECT::default();
                    let _ = unsafe { GetClientRect(hwnd, &mut cr) };
                    let next = hit_test_header(cr.right, state.header_h.get(), state.dpi.get(), mx, my);
                    if next != state.hovered.get() {
                        state.hovered.set(next);
                        invalidate_header(state);
                    }
                    return LRESULT(0);
                }
                WM_MOUSELEAVE => {
                    state.tracking_leave.set(false);
                    if state.hovered.replace(None).is_some() {
                        invalidate_header(state);
                    }
                    return LRESULT(0);
                }
                WM_LBUTTONUP => {
                    let mx = (lparam.0 & 0xFFFF) as i16 as i32;
                    let my = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                    let mut cr = RECT::default();
                    let _ = unsafe { GetClientRect(hwnd, &mut cr) };
                    if let Some(btn) =
                        hit_test_header(cr.right, state.header_h.get(), state.dpi.get(), mx, my)
                    {
                        match btn {
                            HeaderBtn::SignOut => close_window(state, true),
                            HeaderBtn::Done | HeaderBtn::Close => close_window(state, false),
                        }
                    }
                    return LRESULT(0);
                }
                WM_KEYDOWN => {
                    if wparam.0 == VK_ESCAPE.0 as usize {
                        close_window(state, false);
                        return LRESULT(0);
                    }
                }
                WM_TIMER => {
                    if let Some(owner) = state.owner {
                        if !unsafe { IsWindow(owner) }.as_bool() {
                            let _ = unsafe { PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)) };
                        } else if unsafe { IsIconic(owner) }.as_bool() {
                            if !state.owner_hidden.replace(true) {
                                let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
                            }
                        } else {
                            if state.owner_hidden.replace(false) {
                                let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
                            }
                            let dpi = unsafe { GetDpiForWindow(owner) }.max(96) as i32;
                            let next = compute_in_owner_rect(owner, dpi);
                            if next != state.last_rect.get() {
                                state.last_rect.set(next);
                                let _ = unsafe {
                                    SetWindowPos(
                                        hwnd,
                                        HWND::default(),
                                        next.0,
                                        next.1,
                                        next.2,
                                        next.3,
                                        SWP_NOZORDER | SWP_NOACTIVATE,
                                    )
                                };
                            }
                        }
                    }
                    return LRESULT(0);
                }
                WM_CLOSE => {
                    close_window(state, state.signed_out.get());
                    return LRESULT(0);
                }
                WM_DESTROY => {
                    let _ = unsafe { KillTimer(hwnd, 1) };
                    let _ = unsafe { DeleteObject(state.font_title) };
                    let _ = unsafe { DeleteObject(state.font_btn) };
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
        owner_hwnd: u64,
        site_name: &str,
    ) -> Result<bool, String> {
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

        let signed_out_flag = Rc::new(Cell::new(false));
        let res = (|| -> Result<(), String> {
            let hinst = unsafe { GetModuleHandleW(None) }
                .map_err(|e| format!("GetModuleHandleW failed: {}", e))?;
            let class_name = to_wide("HustfySignInPopup");
            let c = colors(dark);
            let bg_brush = unsafe { CreateSolidBrush(c.header_bg) };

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

            let owner_opt = (owner_hwnd != 0)
                .then_some(HWND(owner_hwnd as *mut c_void))
                .filter(|h| unsafe { IsWindow(*h) }.as_bool());

            let (x, y, win_w, win_h, style, ex_style, parent) = if let Some(owner) = owner_opt {
                let owner_dpi = unsafe { GetDpiForWindow(owner) }.max(96) as i32;
                let (px, py, pw, ph) = compute_in_owner_rect(owner, owner_dpi);
                (
                    px,
                    py,
                    pw,
                    ph,
                    WS_POPUP | WS_CLIPCHILDREN | WS_VISIBLE,
                    WS_EX_TOOLWINDOW,
                    owner,
                )
            } else {
                let sw = unsafe { GetSystemMetrics(SM_CXSCREEN) };
                let sh = unsafe { GetSystemMetrics(SM_CYSCREEN) };
                let pw = 900.min((sw - 40).max(460));
                let ph = 640.min((sh - 60).max(420));
                (
                    ((sw - pw) / 2).max(20),
                    ((sh - ph) / 2).max(20),
                    pw,
                    ph,
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    WINDOW_EX_STYLE::default(),
                    HWND::default(),
                )
            };

            let site_title = if site_name.trim().is_empty() {
                "Sign in".to_string()
            } else {
                format!("Sign in to {}", site_name.trim())
            };
            let title_w = to_wide(&site_title);
            let hwnd = unsafe {
                CreateWindowExW(
                    ex_style,
                    PCWSTR::from_raw(class_name.as_ptr()),
                    PCWSTR::from_raw(title_w.as_ptr()),
                    style,
                    x,
                    y,
                    win_w,
                    win_h,
                    parent,
                    None,
                    hinst,
                    None,
                )
            }
            .map_err(|e| {
                let _ = unsafe { DeleteObject(bg_brush) };
                format!("Failed to create sign-in popup: {}", e)
            })?;

            // Enable native Windows 11 rounded corners + dark frame where supported.
            unsafe {
                let pref = DWMWCP_ROUND;
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    &pref as *const _ as *const c_void,
                    std::mem::size_of_val(&pref) as u32,
                );
                let dark_val: i32 = i32::from(dark);
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_USE_IMMERSIVE_DARK_MODE,
                    &dark_val as *const _ as *const c_void,
                    std::mem::size_of_val(&dark_val) as u32,
                );
            }

            let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as i32;
            let header_h = scale_px(42, dpi).max(38);
            let font_name = to_wide("Segoe UI");
            let font_title = unsafe {
                CreateFontW(
                    -scale_px(13, dpi),
                    0,
                    0,
                    0,
                    FW_BOLD.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET.0 as u32,
                    OUT_DEFAULT_PRECIS.0 as u32,
                    CLIP_DEFAULT_PRECIS.0 as u32,
                    CLEARTYPE_QUALITY.0 as u32,
                    (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
                    PCWSTR::from_raw(font_name.as_ptr()),
                )
            };
            let font_btn = unsafe {
                CreateFontW(
                    -scale_px(12, dpi),
                    0,
                    0,
                    0,
                    FW_SEMIBOLD.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET.0 as u32,
                    OUT_DEFAULT_PRECIS.0 as u32,
                    CLIP_DEFAULT_PRECIS.0 as u32,
                    CLEARTYPE_QUALITY.0 as u32,
                    (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
                    PCWSTR::from_raw(font_name.as_ptr()),
                )
            };

            let state = Rc::new(WindowState {
                hwnd,
                owner: owner_opt,
                controller: RefCell::new(None),
                webview: RefCell::new(None),
                out_cookies: PathBuf::from(out_cookies),
                site_title,
                dark,
                header_h: Cell::new(header_h),
                dpi: Cell::new(dpi),
                font_title,
                font_btn,
                hovered: Cell::new(None),
                tracking_leave: Cell::new(false),
                closing: Cell::new(false),
                signed_out: Cell::new(false),
                signed_out_flag: Rc::clone(&signed_out_flag),
                last_rect: Cell::new((x, y, win_w, win_h)),
                owner_hidden: Cell::new(false),
            });
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, Rc::into_raw(Rc::clone(&state)) as isize);
                let _ = SetTimer(hwnd, 1, 50, None);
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

            *state.controller.borrow_mut() = Some(controller);
            *state.webview.borrow_mut() = Some(webview.clone());
            resize_controller(&state);

            let nav_target = if initial_url.trim().is_empty() {
                "https://accounts.pixiv.net/login"
            } else {
                initial_url.trim()
            };
            let nav_w = to_wide(nav_target);
            let _ = unsafe { webview.Navigate(PCWSTR::from_raw(nav_w.as_ptr())) };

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
        res.map(|()| signed_out_flag.get())
    }
}
