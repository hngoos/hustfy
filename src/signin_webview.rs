#[cfg(not(windows))]
pub fn run_signin_window(
    _initial_url: &str,
    _profile_dir: &str,
    _out_cookies: &str,
    _dark: bool,
    _owner_hwnd: u64,
    _site_name: &str,
    _clear_domains_path: &str,
    _lang: &str,
) -> i32 {
    eprintln!("Built-in sign-in popup is currently supported on Windows only.");
    1
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
pub fn run_signin_window(
    initial_url: &str,
    profile_dir: &str,
    out_cookies: &str,
    dark: bool,
    owner_hwnd: u64,
    site_name: &str,
    clear_domains_path: &str,
    lang: &str,
) -> i32 {
    match imp::run(
        initial_url,
        profile_dir,
        out_cookies,
        dark,
        owner_hwnd,
        site_name,
        clear_domains_path,
        lang,
    ) {
        Ok(true) => 0,  // Saved (auto-detected login or user confirmed)
        Ok(false) => 3, // Cancelled / closed without saving
        Err(e) => {
            eprintln!("{}", e);
            1
        }
    }
}

#[cfg(windows)]
mod imp {
    use hustfy_lib::downloader::{
        format_netscape_cookies, parse_netscape_cookies, registrable_host, NetscapeCookie,
    };
    use hustfy_lib::state::{is_dev_target_dir, write_file_atomic};
    use std::cell::{Cell, RefCell};
    use std::ffi::c_void;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use url::Url;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2, ICoreWebView2Controller, ICoreWebView2Controller2, ICoreWebView2CookieList,
        ICoreWebView2CookieManager, ICoreWebView2Environment, ICoreWebView2_13, ICoreWebView2_2,
        COREWEBVIEW2_COLOR, COREWEBVIEW2_KEY_EVENT_KIND, COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN,
        COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC, COREWEBVIEW2_PREFERRED_COLOR_SCHEME_DARK,
        COREWEBVIEW2_PREFERRED_COLOR_SCHEME_LIGHT,
    };
    use webview2_com::{
        take_pwstr, AcceleratorKeyPressedEventHandler,
        CreateCoreWebView2ControllerCompletedHandler,
        CreateCoreWebView2EnvironmentCompletedHandler, GetCookiesCompletedHandler,
        NavigationCompletedEventHandler, NewWindowRequestedEventHandler,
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
        CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_END_ELLIPSIS,
        DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, FW_BOLD, FW_SEMIBOLD, HFONT, OUT_DEFAULT_PRECIS,
        PAINTSTRUCT, PS_SOLID, TRANSPARENT,
    };
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::WinRT::EventRegistrationToken;
    use windows::Win32::UI::HiDpi::{
        GetDpiForSystem, GetDpiForWindow, SetProcessDpiAwarenessContext,
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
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
        SW_SHOWNOACTIVATE, WM_APP, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
        WM_MOUSEMOVE, WM_NCHITTEST, WM_PAINT, WM_QUIT, WM_SETFOCUS, WM_SIZE, WM_TIMER, WNDCLASSW,
        WS_CLIPCHILDREN, WS_EX_TOOLWINDOW, WS_POPUP, WS_THICKFRAME, WS_VISIBLE,
    };

    const WM_MOUSELEAVE: u32 = 0x02A3;
    const WM_DPICHANGED: u32 = 0x02E0;
    const WM_APP_SAVE_AND_CLOSE: u32 = WM_APP + 1;
    const WM_APP_CANCEL_AND_CLOSE: u32 = WM_APP + 2;
    const TIMER_OWNER_TRACK: usize = 1;
    const TIMER_LOGIN_POLL: usize = 2;

    type CreateEnvFn = unsafe extern "system" fn(
        browser_executable_folder: PCWSTR,
        user_data_folder: PCWSTR,
        environment_options: *mut c_void,
        environment_created_handler: *mut c_void,
    ) -> HRESULT;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum HeaderBtn {
        Confirm,
        Close,
    }

    struct HeaderLayout {
        confirm: Option<RECT>,
        close: RECT,
        title: RECT,
    }

    struct ThemeColors {
        header_bg: COLORREF,
        header_rgb: (u8, u8, u8),
        border: COLORREF,
        text: COLORREF,
        muted: COLORREF,
        hover: COLORREF,
        success: COLORREF,
    }

    fn colors(dark: bool) -> ThemeColors {
        // COLORREF is 0x00BBGGRR
        if dark {
            ThemeColors {
                header_bg: COLORREF(0x0014_1414),
                header_rgb: (0x14, 0x14, 0x14),
                border: COLORREF(0x002E_2A2A),
                text: COLORREF(0x00F5_F4F4),
                muted: COLORREF(0x0093_8A8A),
                hover: COLORREF(0x0025_2222),
                success: COLORREF(0x0080_DE4A), // #4ADE80
            }
        } else {
            ThemeColors {
                header_bg: COLORREF(0x00F8_F7F7),
                header_rgb: (0xF7, 0xF7, 0xF8),
                border: COLORREF(0x00D8_D4D4),
                text: COLORREF(0x0011_1111),
                muted: COLORREF(0x0063_5A5A),
                hover: COLORREF(0x00EB_E8E8),
                success: COLORREF(0x003D_8015), // #15803D
            }
        }
    }

    #[derive(Clone, Debug)]
    enum SiteTarget {
        Known {
            cookie_host_suffixes: &'static [&'static str],
            landing_host_suffixes: &'static [&'static str],
            auth_cookies: &'static [&'static str],
        },
        Other {
            host_suffix: String,
        },
    }

    fn domain_matches(domain: &str, suffix: &str) -> bool {
        let d = domain.trim_start_matches('.').to_ascii_lowercase();
        let s = suffix.trim_start_matches('.').to_ascii_lowercase();
        d == s
            || (d.len() > s.len() && d.ends_with(&s) && d.as_bytes()[d.len() - s.len() - 1] == b'.')
    }

    fn classify_target(initial_url: &str) -> SiteTarget {
        let parsed = Url::parse(initial_url)
            .or_else(|_| Url::parse(&format!("https://{}", initial_url.trim())));
        let Ok(u) = parsed else {
            return SiteTarget::Other {
                host_suffix: String::new(),
            };
        };
        let host = u.host_str().unwrap_or("").to_ascii_lowercase();
        let query = u.query().unwrap_or("").to_ascii_lowercase();
        if domain_matches(&host, "pixiv.net") {
            SiteTarget::Known {
                cookie_host_suffixes: &["pixiv.net"],
                landing_host_suffixes: &["pixiv.net"],
                auth_cookies: &["PHPSESSID"],
            }
        } else if domain_matches(&host, "x.com") || domain_matches(&host, "twitter.com") {
            SiteTarget::Known {
                cookie_host_suffixes: &["x.com", "twitter.com"],
                landing_host_suffixes: &["x.com", "twitter.com"],
                auth_cookies: &["auth_token"],
            }
        } else if domain_matches(&host, "tiktok.com") {
            SiteTarget::Known {
                cookie_host_suffixes: &["tiktok.com"],
                landing_host_suffixes: &["tiktok.com"],
                auth_cookies: &["sessionid", "sid_tt", "sessionid_ss"],
            }
        } else if domain_matches(&host, "youtube.com")
            || host == "youtu.be"
            || query.contains("service=youtube")
        {
            SiteTarget::Known {
                cookie_host_suffixes: &["youtube.com", "google.com"],
                landing_host_suffixes: &["youtube.com"],
                auth_cookies: &["LOGIN_INFO", "SAPISID", "__Secure-3PAPISID"],
            }
        } else if domain_matches(&host, "instagram.com") {
            SiteTarget::Known {
                cookie_host_suffixes: &["instagram.com"],
                landing_host_suffixes: &["instagram.com"],
                auth_cookies: &["sessionid"],
            }
        } else if domain_matches(&host, "reddit.com") {
            SiteTarget::Known {
                cookie_host_suffixes: &["reddit.com"],
                landing_host_suffixes: &["reddit.com"],
                auth_cookies: &["reddit_session", "token_v2"],
            }
        } else if domain_matches(&host, "drive.google.com")
            || domain_matches(&host, "drive.usercontent.google.com")
            || domain_matches(&host, "docs.google.com")
            || query.contains("service=wise")
        {
            SiteTarget::Known {
                cookie_host_suffixes: &["drive.google.com", "docs.google.com", "google.com"],
                landing_host_suffixes: &["drive.google.com", "docs.google.com"],
                auth_cookies: &["SID", "__Secure-3PSID", "SAPISID"],
            }
        } else if domain_matches(&host, "onedrive.live.com")
            || domain_matches(&host, "1drv.ms")
            || domain_matches(&host, "sharepoint.com")
            || (domain_matches(&host, "live.com") && query.contains("onedrive"))
        {
            SiteTarget::Known {
                cookie_host_suffixes: &[
                    "onedrive.live.com",
                    "live.com",
                    "1drv.ms",
                    "sharepoint.com",
                    "microsoftonline.com",
                ],
                landing_host_suffixes: &["onedrive.live.com", "1drv.ms", "sharepoint.com"],
                auth_cookies: &[
                    "FedAuth",
                    "rtFa",
                    "WLSSC",
                    "__Host-MSAAUTH",
                    "RPSSecAuth",
                    "ANON",
                    "NAP",
                ],
            }
        } else {
            let root = registrable_host(&host);
            SiteTarget::Other { host_suffix: root }
        }
    }

    fn is_login_or_oauth_url(raw_url: &str) -> bool {
        let Ok(u) = Url::parse(raw_url) else {
            return true;
        };
        let host = u.host_str().unwrap_or("").to_ascii_lowercase();
        let path = u.path().to_ascii_lowercase();
        if host.is_empty()
            || host == "accounts.pixiv.net"
            || host == "accounts.google.com"
            || host == "gds.google.com"
            || host == "consent.google.com"
            || host == "myaccount.google.com"
            || host == "appleid.apple.com"
            || host == "login.live.com"
            || host == "login.microsoftonline.com"
            || host == "challenges.cloudflare.com"
        {
            return true;
        }
        [
            "/login",
            "/signin",
            "/sign-in",
            "/i/flow/login",
            "/i/flow/consent",
            "/accounts/login",
            "/oauth",
            "/challenge",
            "/account/login",
            "/servicelogin",
            "/two-factor",
            "/2fa",
        ]
        .iter()
        .any(|p| path.contains(p))
    }

    fn cookie_in_target_scope(cookie: &NetscapeCookie, target: &SiteTarget) -> bool {
        match target {
            SiteTarget::Known {
                cookie_host_suffixes,
                ..
            } => cookie_host_suffixes
                .iter()
                .any(|s| domain_matches(&cookie.domain, s)),
            SiteTarget::Other { host_suffix } => {
                !host_suffix.is_empty() && domain_matches(&cookie.domain, host_suffix)
            }
        }
    }

    fn merge_scoped_cookies(
        existing: Vec<NetscapeCookie>,
        fresh: &[NetscapeCookie],
        target: &SiteTarget,
    ) -> (Vec<NetscapeCookie>, usize) {
        let scoped: Vec<NetscapeCookie> = fresh
            .iter()
            .filter(|c| cookie_in_target_scope(c, target))
            .cloned()
            .collect();
        let added = scoped.len();
        let mut merged: Vec<NetscapeCookie> = existing
            .into_iter()
            .filter(|old| {
                !scoped.iter().any(|nw| {
                    old.domain
                        .trim_start_matches('.')
                        .eq_ignore_ascii_case(nw.domain.trim_start_matches('.'))
                        && old.path == nw.path
                        && old.name == nw.name
                })
            })
            .collect();
        merged.extend(scoped);
        (merged, added)
    }

    fn write_scoped_cookies(
        out_path: &Path,
        fresh: &[NetscapeCookie],
        target: &SiteTarget,
    ) -> bool {
        let existing = fs::read_to_string(out_path)
            .map(|s| parse_netscape_cookies(&s))
            .unwrap_or_default();
        let (merged, added) = merge_scoped_cookies(existing, fresh, target);
        if added == 0 {
            return false;
        }
        let text = format_netscape_cookies(&merged);
        write_file_atomic(out_path, text.as_bytes()).is_ok()
    }

    fn snapshot_relevant_cookies(
        cookies: &[NetscapeCookie],
        target: &SiteTarget,
    ) -> Vec<(String, String)> {
        let mut pairs: Vec<(String, String)> = match target {
            SiteTarget::Known {
                cookie_host_suffixes,
                auth_cookies,
                ..
            } => cookies
                .iter()
                .filter(|c| {
                    !c.value.is_empty()
                        && cookie_host_suffixes
                            .iter()
                            .any(|s| domain_matches(&c.domain, s))
                        && auth_cookies.iter().any(|n| c.name == *n)
                })
                .map(|c| (c.name.clone(), c.value.clone()))
                .collect(),
            SiteTarget::Other { host_suffix } => {
                if host_suffix.is_empty() {
                    Vec::new()
                } else {
                    cookies
                        .iter()
                        .filter(|c| !c.value.is_empty() && domain_matches(&c.domain, host_suffix))
                        .map(|c| (c.name.clone(), c.value.clone()))
                        .collect()
                }
            }
        };
        pairs.sort();
        pairs.dedup();
        pairs
    }

    struct WindowState {
        hwnd: HWND,
        owner: Option<HWND>,
        controller: RefCell<Option<ICoreWebView2Controller>>,
        webview: RefCell<Option<ICoreWebView2>>,
        out_cookies: PathBuf,
        site_title: String,
        target: SiteTarget,
        dark: bool,
        vi: bool,
        header_h: Cell<i32>,
        dpi: Cell<i32>,
        font_title: Cell<HFONT>,
        font_btn: Cell<HFONT>,
        hovered: Cell<Option<HeaderBtn>>,
        pressed_btn: Cell<Option<HeaderBtn>>,
        tracking_leave: Cell<bool>,
        closing: Cell<bool>,
        saved_flag: Rc<Cell<bool>>,
        closing_flag: Rc<Cell<bool>>,
        can_confirm: Cell<bool>,
        pre_snapshot: RefCell<Vec<(String, String)>>,
        pending_cookies: RefCell<Option<Vec<NetscapeCookie>>>,
        stable_auth_hits: Cell<u32>,
        cookie_check_inflight: Cell<bool>,
        last_rect: Cell<(i32, i32, i32, i32)>,
        owner_hidden: Cell<bool>,
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn find_webview2_loader() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let dir = exe.parent()?;
        for rel in [
            dir.join("tools").join("webview2").join("WebView2Loader.dll"),
            dir.join("WebView2Loader.dll"),
        ] {
            if rel.is_file() {
                return Some(rel);
            }
        }
        if is_dev_target_dir(dir) {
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
        None
    }

    fn scale_px(px: i32, dpi: i32) -> i32 {
        (px * dpi + 48) / 96
    }

    fn create_header_fonts(dpi: i32) -> (HFONT, HFONT) {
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
        (font_title, font_btn)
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

    fn header_layout(client_w: i32, header_h: i32, dpi: i32, show_confirm: bool) -> HeaderLayout {
        let pad_x = scale_px(10, dpi);
        let gap = scale_px(4, dpi);
        let btn_h = scale_px(26, dpi).min((header_h - 8).max(18));
        let btn_y = (header_h - btn_h) / 2;
        let btn_w = scale_px(28, dpi);
        let confirm_w = scale_px(64, dpi);

        let close_right = client_w - pad_x;
        let close = RECT {
            left: close_right - btn_w,
            top: btn_y,
            right: close_right,
            bottom: btn_y + btn_h,
        };
        let confirm = show_confirm.then_some(RECT {
            left: close.left - gap - confirm_w,
            top: btn_y,
            right: close.left - gap,
            bottom: btn_y + btn_h,
        });
        let side_reserve =
            pad_x + btn_w + if show_confirm { gap + confirm_w } else { 0 } + scale_px(8, dpi);
        let title = RECT {
            left: side_reserve.min(client_w / 2),
            top: 0,
            right: (client_w - side_reserve).max(client_w / 2),
            bottom: header_h,
        };
        HeaderLayout {
            confirm,
            close,
            title,
        }
    }

    fn pt_in_rect(r: &RECT, x: i32, y: i32) -> bool {
        x >= r.left && x < r.right && y >= r.top && y < r.bottom
    }

    fn hit_test_header(state: &WindowState, client_w: i32, x: i32, y: i32) -> Option<HeaderBtn> {
        let l = header_layout(
            client_w,
            state.header_h.get(),
            state.dpi.get(),
            state.can_confirm.get(),
        );
        if pt_in_rect(&l.close, x, y) {
            Some(HeaderBtn::Close)
        } else if l.confirm.as_ref().is_some_and(|r| pt_in_rect(r, x, y)) {
            Some(HeaderBtn::Confirm)
        } else {
            None
        }
    }

    fn update_dpi_metrics(state: &WindowState, new_dpi: i32) {
        let new_dpi = new_dpi.max(96);
        if new_dpi == state.dpi.get() {
            return;
        }
        state.dpi.set(new_dpi);
        state.header_h.set(scale_px(42, new_dpi).max(38));
        let (nt, nb) = create_header_fonts(new_dpi);
        let ot = state.font_title.replace(nt);
        let ob = state.font_btn.replace(nb);
        unsafe {
            let _ = DeleteObject(ot);
            let _ = DeleteObject(ob);
        }
        resize_controller(state);
        invalidate_header(state);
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
        let l = header_layout(w, hh, dpi, state.can_confirm.get());
        let hov = state.hovered.get();

        unsafe {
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
            let _ = MoveToEx(hdc, 0, hh - 1, None);
            let _ = LineTo(hdc, w, hh - 1);
            let _ = MoveToEx(hdc, 0, 0, None);
            let _ = LineTo(hdc, w - 1, 0);
            let _ = LineTo(hdc, w - 1, h - 1);
            let _ = LineTo(hdc, 0, h - 1);
            let _ = LineTo(hdc, 0, 0);
            SelectObject(hdc, old_pen);
            let _ = DeleteObject(border_pen);

            let _ = SetBkMode(hdc, TRANSPARENT);
            let old_font = SelectObject(hdc, state.font_title.get());
            SetTextColor(hdc, c.text);
            let mut title_str = state.site_title.clone();
            if state.can_confirm.get() {
                title_str.push_str(if state.vi {
                    "  —  Đã đăng nhập? Bấm Xong ✓"
                } else {
                    "  —  Already signed in? Click Done ✓"
                });
            }
            let mut title_w: Vec<u16> = title_str.encode_utf16().collect();
            let mut title_rc = l.title;
            DrawTextW(
                hdc,
                &mut title_w,
                &mut title_rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );

            SelectObject(hdc, state.font_btn.get());
            let radius = scale_px(6, dpi);

            // Optional confirm ✓ button (once new cookies exist or already signed in)
            if let Some(cf_rc) = l.confirm {
                if hov == Some(HeaderBtn::Confirm) {
                    let pen = CreatePen(PS_SOLID, 1, c.hover);
                    let brush = CreateSolidBrush(c.hover);
                    let op = SelectObject(hdc, pen);
                    let ob = SelectObject(hdc, brush);
                    let _ = RoundRect(hdc, cf_rc.left, cf_rc.top, cf_rc.right, cf_rc.bottom, radius, radius);
                    SelectObject(hdc, op);
                    SelectObject(hdc, ob);
                    let _ = DeleteObject(pen);
                    let _ = DeleteObject(brush);
                }
                SetTextColor(hdc, c.success);
                let mut ok_txt: Vec<u16> = (if state.vi { "Xong \u{2713}" } else { "Done \u{2713}" })
                    .encode_utf16()
                    .collect();
                let mut ok_rc = cf_rc;
                DrawTextW(hdc, &mut ok_txt, &mut ok_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }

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
            SetTextColor(
                hdc,
                if hov == Some(HeaderBtn::Close) {
                    c.text
                } else {
                    c.muted
                },
            );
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
                        PostQuitMessage(msg.wParam.0 as i32);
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

    fn cookie_manager(wv: &ICoreWebView2) -> Option<ICoreWebView2CookieManager> {
        let wv2 = wv.cast::<ICoreWebView2_2>().ok()?;
        unsafe { wv2.CookieManager() }.ok()
    }

    fn apply_pending_domain_clears(wv: &ICoreWebView2, clear_path: &str) {
        if clear_path.trim().is_empty() {
            return;
        }
        let path = Path::new(clear_path);
        if !path.is_file() {
            return;
        }
        let Ok(raw) = fs::read_to_string(path) else {
            return;
        };
        let Ok(domains) = serde_json::from_str::<Vec<String>>(&raw) else {
            let _ = fs::remove_file(path);
            return;
        };
        let Some(mgr) = cookie_manager(wv) else {
            return;
        };
        if domains.iter().any(|d| d == "*") {
            if unsafe { mgr.DeleteAllCookies() }.is_ok() {
                let _ = fs::remove_file(path);
            }
            return;
        }
        let (tx, rx) = mpsc::channel::<bool>();
        let mgr_c = mgr.clone();
        let doms_c = domains.clone();
        let handler = GetCookiesCompletedHandler::create(Box::new(move |res, list_opt| {
            let ok = if res.is_ok() {
                if let Some(list) = list_opt.as_ref() {
                    let mut count = 0u32;
                    if unsafe { list.Count(&mut count) }.is_ok() {
                        for i in 0..count {
                            let Ok(cookie) = (unsafe { list.GetValueAtIndex(i) }) else {
                                continue;
                            };
                            let mut raw_dom = PWSTR::null();
                            if unsafe { cookie.Domain(&mut raw_dom) }.is_ok() {
                                let dom = take_pwstr(raw_dom);
                                if doms_c.iter().any(|suffix| domain_matches(&dom, suffix)) {
                                    let _ = unsafe { mgr_c.DeleteCookie(&cookie) };
                                }
                            } else {
                                let _ = take_pwstr(raw_dom);
                            }
                        }
                        true
                    } else {
                        false
                    }
                } else {
                    true
                }
            } else {
                false
            };
            let _ = tx.send(ok);
            Ok(())
        }));
        if unsafe { mgr.GetCookies(w!(""), &handler) }.is_ok()
            && matches!(wait_with_pump(&rx, Duration::from_secs(4)), Ok(true))
        {
            let _ = fs::remove_file(path);
        }
    }

    fn fetch_cookies_sync(wv: &ICoreWebView2) -> Vec<NetscapeCookie> {
        let Some(mgr) = cookie_manager(wv) else {
            return Vec::new();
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
            return Vec::new();
        }
        wait_with_pump(&rx, Duration::from_secs(4)).unwrap_or_default()
    }

    fn export_cookies_before_close(state: &WindowState) -> bool {
        let Some(wv) = state.webview.borrow().clone() else {
            return false;
        };
        let cookies = fetch_cookies_sync(&wv);
        if cookies.is_empty() {
            return false;
        }
        write_scoped_cookies(&state.out_cookies, &cookies, &state.target)
    }

    fn current_source_url(wv: &ICoreWebView2) -> String {
        let mut raw = PWSTR::null();
        if unsafe { wv.Source(&mut raw) }.is_ok() {
            take_pwstr(raw)
        } else {
            let _ = take_pwstr(raw);
            String::new()
        }
    }

    fn schedule_login_check(state_rc: &Rc<WindowState>) {
        if state_rc.closing.get() || state_rc.cookie_check_inflight.get() {
            return;
        }
        let Some(wv) = state_rc.webview.borrow().clone() else {
            return;
        };
        let src = current_source_url(&wv);
        if !src.is_empty() && is_login_or_oauth_url(&src) {
            state_rc.stable_auth_hits.set(0);
        }
        let Some(mgr) = cookie_manager(&wv) else {
            return;
        };
        state_rc.cookie_check_inflight.set(true);
        let weak = Rc::downgrade(state_rc);
        let handler = GetCookiesCompletedHandler::create(Box::new(move |res, list_opt| {
            let Some(st) = weak.upgrade() else {
                return Ok(());
            };
            st.cookie_check_inflight.set(false);
            if st.closing.get() || res.is_err() {
                return Ok(());
            }
            let cookies = list_opt
                .as_ref()
                .map(extract_cookies_list)
                .unwrap_or_default();
            let cur_snap = snapshot_relevant_cookies(&cookies, &st.target);
            let pre_snap = st.pre_snapshot.borrow().clone();
            match &st.target {
                SiteTarget::Known {
                    landing_host_suffixes,
                    ..
                } => {
                    let wv = st.webview.borrow().clone();
                    let on_target_non_login = wv
                        .as_ref()
                        .map(current_source_url)
                        .is_some_and(|u| {
                            !u.is_empty()
                                && !is_login_or_oauth_url(&u)
                                && Url::parse(&u)
                                    .ok()
                                    .and_then(|p| p.host_str().map(str::to_string))
                                    .is_some_and(|h| {
                                        landing_host_suffixes
                                            .iter()
                                            .any(|s| domain_matches(&h, s))
                                    })
                        });
                    if on_target_non_login && !cur_snap.is_empty() {
                        if cur_snap != pre_snap {
                            let hits = st.stable_auth_hits.get() + 1;
                            st.stable_auth_hits.set(hits);
                            if hits >= 2 {
                                // Never close controller or pump nested GetCookies inside a COM callback.
                                *st.pending_cookies.borrow_mut() = Some(cookies);
                                let _ = unsafe {
                                    PostMessageW(st.hwnd, WM_APP_SAVE_AND_CLOSE, WPARAM(0), LPARAM(0))
                                };
                            }
                        } else if !st.can_confirm.replace(true) {
                            // User already holds valid cookies on the target domain (e.g. Drive after YouTube login).
                            invalidate_header(&st);
                        }
                    } else {
                        st.stable_auth_hits.set(0);
                    }
                }
                SiteTarget::Other { .. } => {
                    let has_new = !cur_snap.is_empty() && cur_snap != pre_snap;
                    if has_new && !st.can_confirm.replace(true) {
                        invalidate_header(&st);
                    }
                }
            }
            Ok(())
        }));
        if unsafe { mgr.GetCookies(w!(""), &handler) }.is_err() {
            state_rc.cookie_check_inflight.set(false);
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
            let ctrl = state.controller.borrow().clone();
            if let Some(ctrl) = ctrl {
                let _ = unsafe { ctrl.SetBounds(bounds) };
            }
        }
    }

    fn close_window(state: &WindowState, save_cookies: bool) {
        if state.closing.replace(true) {
            return;
        }
        state.closing_flag.set(true);
        if save_cookies {
            let pending = state.pending_cookies.borrow_mut().take();
            let saved = if let Some(cookies) = pending {
                if cookies.is_empty() {
                    false
                } else {
                    write_scoped_cookies(&state.out_cookies, &cookies, &state.target)
                }
            } else {
                export_cookies_before_close(state)
            };
            if saved {
                state.saved_flag.set(true);
            }
        }
        let ctrl = state.controller.borrow_mut().take();
        if let Some(ctrl) = ctrl {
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
            // Keep WindowState alive across synchronous DestroyWindow -> WM_DESTROY inside wndproc.
            unsafe { Rc::increment_strong_count(ptr) };
            let state_rc = unsafe { Rc::from_raw(ptr) };
            let state = &*state_rc;
            match msg {
                WM_SIZE => {
                    resize_controller(state);
                    invalidate_header(state);
                    return LRESULT(0);
                }
                WM_SETFOCUS => {
                    let ctrl = state.controller.borrow().clone();
                    if let Some(ctrl) = ctrl {
                        let _ =
                            unsafe { ctrl.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC) };
                    }
                    return LRESULT(0);
                }
                WM_DPICHANGED => {
                    let new_dpi = (wparam.0 & 0xFFFF) as i32;
                    update_dpi_metrics(state, new_dpi);
                    if state.owner.is_none() && lparam.0 != 0 {
                        let suggested = unsafe { &*(lparam.0 as *const RECT) };
                        let _ = unsafe {
                            SetWindowPos(
                                hwnd,
                                HWND::default(),
                                suggested.left,
                                suggested.top,
                                (suggested.right - suggested.left).max(320),
                                (suggested.bottom - suggested.top).max(240),
                                SWP_NOZORDER | SWP_NOACTIVATE,
                            )
                        };
                    }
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
                                || hit_test_header(state, cr.right, pt.x, pt.y).is_some()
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
                    let next = hit_test_header(state, cr.right, mx, my);
                    if next != state.hovered.get() {
                        state.hovered.set(next);
                        invalidate_header(state);
                    }
                    return LRESULT(0);
                }
                WM_MOUSELEAVE => {
                    state.tracking_leave.set(false);
                    state.pressed_btn.set(None);
                    if state.hovered.replace(None).is_some() {
                        invalidate_header(state);
                    }
                    return LRESULT(0);
                }
                WM_LBUTTONDOWN => {
                    let mx = (lparam.0 & 0xFFFF) as i16 as i32;
                    let my = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                    let mut cr = RECT::default();
                    let _ = unsafe { GetClientRect(hwnd, &mut cr) };
                    state.pressed_btn.set(hit_test_header(state, cr.right, mx, my));
                    return LRESULT(0);
                }
                WM_LBUTTONUP => {
                    let mx = (lparam.0 & 0xFFFF) as i16 as i32;
                    let my = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                    let mut cr = RECT::default();
                    let _ = unsafe { GetClientRect(hwnd, &mut cr) };
                    let released = hit_test_header(state, cr.right, mx, my);
                    let pressed = state.pressed_btn.replace(None);
                    if let Some(btn) = released {
                        if pressed == Some(btn) {
                            match btn {
                                HeaderBtn::Confirm => close_window(state, true),
                                HeaderBtn::Close => close_window(state, false),
                            }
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
                WM_APP_SAVE_AND_CLOSE => {
                    close_window(state, true);
                    return LRESULT(0);
                }
                WM_APP_CANCEL_AND_CLOSE => {
                    close_window(state, false);
                    return LRESULT(0);
                }
                WM_TIMER => {
                    if wparam.0 == TIMER_OWNER_TRACK {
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
                                update_dpi_metrics(state, dpi);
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
                    } else if wparam.0 == TIMER_LOGIN_POLL {
                        schedule_login_check(&state_rc);
                    }
                    return LRESULT(0);
                }
                WM_CLOSE => {
                    close_window(state, false);
                    return LRESULT(0);
                }
                WM_DESTROY => {
                    state.closing.set(true);
                    state.closing_flag.set(true);
                    let ctrl = state.controller.borrow_mut().take();
                    if let Some(ctrl) = ctrl {
                        let _ = unsafe { ctrl.Close() };
                    }
                    let _ = state.webview.borrow_mut().take();
                    let _ = unsafe { KillTimer(hwnd, TIMER_OWNER_TRACK) };
                    let _ = unsafe { KillTimer(hwnd, TIMER_LOGIN_POLL) };
                    let _ = unsafe { DeleteObject(state.font_title.get()) };
                    let _ = unsafe { DeleteObject(state.font_btn.get()) };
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

    #[allow(clippy::too_many_arguments)]
    pub fn run(
        initial_url: &str,
        profile_dir: &str,
        out_cookies: &str,
        dark: bool,
        owner_hwnd: u64,
        site_name: &str,
        clear_domains_path: &str,
        lang: &str,
    ) -> Result<bool, String> {
        let vi = lang.eq_ignore_ascii_case("vi");
        let nav_target = initial_url.trim();
        let parsed_init = Url::parse(nav_target).map_err(|_| "Invalid sign-in URL.".to_string())?;
        if !matches!(parsed_init.scheme(), "http" | "https") || parsed_init.host_str().is_none() {
            return Err("Sign-in URL must use http:// or https://.".into());
        }

        let profile_path = PathBuf::from(profile_dir);
        fs::create_dir_all(&profile_path)
            .map_err(|e| format!("Failed to create sign-in profile directory: {}", e))?;
        let loader_path = find_webview2_loader().ok_or_else(|| {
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

        let saved_flag = Rc::new(Cell::new(false));
        let closing_flag = Rc::new(Cell::new(false));
        let leak_lib = Rc::new(Cell::new(false));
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
                let sys_dpi = unsafe { GetDpiForSystem() }.max(96) as i32;
                let pw = scale_px(820, sys_dpi).min((sw - 40).max(460));
                let ph = scale_px(620, sys_dpi).min((sh - 60).max(420));
                (
                    ((sw - pw) / 2).max(20),
                    ((sh - ph) / 2).max(20),
                    pw,
                    ph,
                    WS_POPUP | WS_CLIPCHILDREN | WS_VISIBLE | WS_THICKFRAME,
                    WS_EX_TOOLWINDOW,
                    HWND::default(),
                )
            };

            let site_title = if site_name.trim().is_empty() {
                if vi { "Đăng nhập" } else { "Sign in" }.to_string()
            } else if vi {
                format!("Đăng nhập {}", site_name.trim())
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
            let (font_title, font_btn) = create_header_fonts(dpi);

            let target = classify_target(nav_target);

            let state = Rc::new(WindowState {
                hwnd,
                owner: owner_opt,
                controller: RefCell::new(None),
                webview: RefCell::new(None),
                out_cookies: PathBuf::from(out_cookies),
                site_title,
                target,
                dark,
                vi,
                header_h: Cell::new(header_h),
                dpi: Cell::new(dpi),
                font_title: Cell::new(font_title),
                font_btn: Cell::new(font_btn),
                hovered: Cell::new(None),
                pressed_btn: Cell::new(None),
                tracking_leave: Cell::new(false),
                closing: Cell::new(false),
                saved_flag: Rc::clone(&saved_flag),
                closing_flag: Rc::clone(&closing_flag),
                can_confirm: Cell::new(false),
                pre_snapshot: RefCell::new(Vec::new()),
                pending_cookies: RefCell::new(None),
                stable_auth_hits: Cell::new(0),
                cookie_check_inflight: Cell::new(false),
                last_rect: Cell::new((x, y, win_w, win_h)),
                owner_hidden: Cell::new(false),
            });
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, Rc::into_raw(Rc::clone(&state)) as isize);
                if owner_opt.is_some() {
                    let _ = SetTimer(hwnd, TIMER_OWNER_TRACK, 50, None);
                }
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = UpdateWindow(hwnd);
            }

            let cleanup_hwnd_and_brush = |hwnd: HWND, bg_brush: windows::Win32::Graphics::Gdi::HBRUSH| {
                unsafe {
                    if IsWindow(hwnd).as_bool() {
                        let _ = DestroyWindow(hwnd);
                    }
                    let _ = DeleteObject(bg_brush);
                }
            };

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
                cleanup_hwnd_and_brush(hwnd, bg_brush);
                return Err(
                    "Microsoft Edge WebView2 Runtime is required for built-in sign-in.".into(),
                );
            }
            let env = match wait_with_pump(&env_rx, Duration::from_secs(20)) {
                Ok(Ok(e)) => {
                    if closing_flag.get() || !unsafe { IsWindow(hwnd) }.as_bool() {
                        cleanup_hwnd_and_brush(hwnd, bg_brush);
                        return Ok(());
                    }
                    e
                }
                Ok(Err(e)) => {
                    cleanup_hwnd_and_brush(hwnd, bg_brush);
                    return Err(e);
                }
                Err(_) if closing_flag.get() => {
                    leak_lib.set(true);
                    cleanup_hwnd_and_brush(hwnd, bg_brush);
                    return Ok(());
                }
                Err(e) => {
                    leak_lib.set(true);
                    cleanup_hwnd_and_brush(hwnd, bg_brush);
                    return Err(e);
                }
            };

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
            if let Err(e) = unsafe { env.CreateCoreWebView2Controller(hwnd, &ctrl_handler) } {
                cleanup_hwnd_and_brush(hwnd, bg_brush);
                return Err(format!("Failed to create WebView2 controller: {}", e));
            }
            let controller = match wait_with_pump(&ctrl_rx, Duration::from_secs(20)) {
                Ok(Ok(ctrl)) => {
                    if closing_flag.get() || !unsafe { IsWindow(hwnd) }.as_bool() {
                        let _ = unsafe { ctrl.Close() };
                        cleanup_hwnd_and_brush(hwnd, bg_brush);
                        return Ok(());
                    }
                    ctrl
                }
                Ok(Err(e)) => {
                    cleanup_hwnd_and_brush(hwnd, bg_brush);
                    return Err(e);
                }
                Err(_) if closing_flag.get() => {
                    leak_lib.set(true);
                    cleanup_hwnd_and_brush(hwnd, bg_brush);
                    return Ok(());
                }
                Err(e) => {
                    leak_lib.set(true);
                    cleanup_hwnd_and_brush(hwnd, bg_brush);
                    return Err(e);
                }
            };
            let webview = match unsafe { controller.CoreWebView2() } {
                Ok(wv) => wv,
                Err(e) => {
                    let _ = unsafe { controller.Close() };
                    cleanup_hwnd_and_brush(hwnd, bg_brush);
                    return Err(format!("Failed to access WebView2 instance: {}", e));
                }
            };

            // Eliminate bright white flash on dark mode open and hint site color scheme.
            if let Ok(ctrl2) = controller.cast::<ICoreWebView2Controller2>() {
                let bg = COREWEBVIEW2_COLOR {
                    A: 255,
                    R: c.header_rgb.0,
                    G: c.header_rgb.1,
                    B: c.header_rgb.2,
                };
                let _ = unsafe { ctrl2.SetDefaultBackgroundColor(bg) };
            }
            if let Ok(wv13) = webview.cast::<ICoreWebView2_13>() {
                if let Ok(profile) = unsafe { wv13.Profile() } {
                    let scheme = if dark {
                        COREWEBVIEW2_PREFERRED_COLOR_SCHEME_DARK
                    } else {
                        COREWEBVIEW2_PREFERRED_COLOR_SCHEME_LIGHT
                    };
                    let _ = unsafe { profile.SetPreferredColorScheme(scheme) };
                }
            }

            // Route Esc inside Chromium back to host cancel path.
            let weak_accel = Rc::downgrade(&state);
            let mut accel_tok = EventRegistrationToken::default();
            let accel_handler = AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
                let Some(st) = weak_accel.upgrade() else {
                    return Ok(());
                };
                let Some(args) = args else {
                    return Ok(());
                };
                let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
                let mut vk = 0u32;
                if unsafe { args.KeyEventKind(&mut kind) }.is_ok()
                    && kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                    && unsafe { args.VirtualKey(&mut vk) }.is_ok()
                    && vk == VK_ESCAPE.0 as u32
                {
                    let _ = unsafe { args.SetHandled(true) };
                    let _ = unsafe {
                        PostMessageW(st.hwnd, WM_APP_CANCEL_AND_CLOSE, WPARAM(0), LPARAM(0))
                    };
                }
                Ok(())
            }));
            let _ = unsafe { controller.add_AcceleratorKeyPressed(&accel_handler, &mut accel_tok) };

            *state.controller.borrow_mut() = Some(controller.clone());
            *state.webview.borrow_mut() = Some(webview.clone());
            resize_controller(&state);

            // Apply queued sign-outs inside WebView2 CookieManager BEFORE navigating.
            apply_pending_domain_clears(&webview, clear_domains_path);
            if closing_flag.get() || !unsafe { IsWindow(hwnd) }.as_bool() {
                let _ = unsafe { DeleteObject(bg_brush) };
                return Ok(());
            }

            // Snapshot cookies prior to navigation so stale cookies never trigger auto-close.
            let pre_cookies = fetch_cookies_sync(&webview);
            if closing_flag.get() || !unsafe { IsWindow(hwnd) }.as_bool() {
                let _ = unsafe { DeleteObject(bg_brush) };
                return Ok(());
            }
            *state.pre_snapshot.borrow_mut() =
                snapshot_relevant_cookies(&pre_cookies, &state.target);

            let weak_nav = Rc::downgrade(&state);
            let mut nav_tok = EventRegistrationToken::default();
            let nav_handler = NavigationCompletedEventHandler::create(Box::new(move |_, _| {
                if let Some(st) = weak_nav.upgrade() {
                    schedule_login_check(&st);
                }
                Ok(())
            }));
            let _ = unsafe { webview.add_NavigationCompleted(&nav_handler, &mut nav_tok) };

            // Route target="_blank" OAuth popups (Continue with Google/Apple) back into this WebView.
            let weak_nw = Rc::downgrade(&state);
            let mut nw_tok = EventRegistrationToken::default();
            let nw_handler = NewWindowRequestedEventHandler::create(Box::new(move |wv_opt, args_opt| {
                let (Some(_st), Some(args)) = (weak_nw.upgrade(), args_opt) else {
                    return Ok(());
                };
                let mut uri_ptr = PWSTR::null();
                if unsafe { args.Uri(&mut uri_ptr) }.is_ok() {
                    let uri = take_pwstr(uri_ptr);
                    if let Ok(u) = url::Url::parse(&uri) {
                        if matches!(u.scheme(), "http" | "https") && u.host_str().is_some() {
                            let _ = unsafe { args.SetHandled(true) };
                            if let Some(wv) = wv_opt {
                                let w = to_wide(&uri);
                                let _ = unsafe { wv.Navigate(PCWSTR::from_raw(w.as_ptr())) };
                            }
                        }
                    }
                }
                Ok(())
            }));
            let _ = unsafe { webview.add_NewWindowRequested(&nw_handler, &mut nw_tok) };

            let nav_w = to_wide(nav_target);
            let _ = unsafe { webview.Navigate(PCWSTR::from_raw(nav_w.as_ptr())) };
            let _ = unsafe { controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC) };
            let _ = unsafe { SetTimer(hwnd, TIMER_LOGIN_POLL, 700, None) };

            drop(state);
            if closing_flag.get() || !unsafe { IsWindow(hwnd) }.as_bool() {
                let _ = unsafe { DeleteObject(bg_brush) };
                return Ok(());
            }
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
        if leak_lib.get() {
            // Keep WebView2Loader.dll mapped until process exit if an async init timed out in-flight.
            std::mem::forget(lib);
        } else {
            drop(lib);
        }
        res.map(|()| saved_flag.get())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn gdrive_target_separates_cookie_and_landing_hosts_and_blocks_interstitials() {
            match classify_target("https://accounts.google.com/ServiceLogin?service=wise&continue=https://drive.google.com/") {
                SiteTarget::Known {
                    cookie_host_suffixes,
                    landing_host_suffixes,
                    ..
                } => {
                    assert!(cookie_host_suffixes.contains(&"google.com"));
                    assert!(!landing_host_suffixes.contains(&"google.com"));
                    assert!(landing_host_suffixes.contains(&"drive.google.com"));
                }
                SiteTarget::Other { .. } => panic!("expected Known Google Drive target"),
            }
            assert!(is_login_or_oauth_url("https://gds.google.com/web/chip"));
            assert!(is_login_or_oauth_url("https://consent.google.com/m"));
            assert!(is_login_or_oauth_url("https://myaccount.google.com/"));
            assert!(!is_login_or_oauth_url("https://drive.google.com/drive/my-drive"));
        }

        #[test]
        fn scoped_cookie_merge_drops_unrelated_oauth_sessions() {
            let mk = |d: &str, n: &str, v: &str| NetscapeCookie {
                domain: d.into(),
                include_subdomains: true,
                path: "/".into(),
                secure: true,
                http_only: false,
                expires: 0,
                name: n.into(),
                value: v.into(),
            };
            let existing = vec![mk(".x.com", "auth_token", "old_x")];
            let fresh = vec![
                mk(".pixiv.net", "PHPSESSID", "pix123"),
                mk(".google.com", "SID", "google_master"),
                mk(".appleid.apple.com", "myacinfo", "apple_master"),
            ];
            let target = classify_target("https://accounts.pixiv.net/login");
            let (merged, added) = merge_scoped_cookies(existing, &fresh, &target);
            assert_eq!(added, 1);
            assert!(merged.iter().any(|c| c.domain == ".x.com" && c.name == "auth_token"));
            assert!(merged.iter().any(|c| c.domain == ".pixiv.net" && c.name == "PHPSESSID"));
            assert!(!merged.iter().any(|c| c.domain.contains("google.com")));
            assert!(!merged.iter().any(|c| c.domain.contains("appleid")));
        }
    }
}
