use crate::icons;
use crate::image_ui::{ImageMessage, ImageWorkspace};
use crate::notify;
use crate::theme;
use crate::tray;
use crate::video_ui::{VideoMessage, VideoWorkspace};
use futures_util::stream;
use hustfy_lib::converter::{self, ConverterJob, EngineStatus};
use hustfy_lib::downloader::{self, DownloadItem, LinkKind, LinkPreview, SignedInSite};
use hustfy_lib::events::CoreEvent;
use hustfy_lib::i18n::Lang;
use hustfy_lib::state::AppCore;
use hustfy_lib::updater::{self, UpdateInfo};
use hustfy_lib::video_tools;
use iced::widget::{
    button, checkbox, column, container, image as iced_image, mouse_area, opaque, operation,
    pick_list, progress_bar, row, scrollable, slider, space, stack, text, text_input, tooltip,
    Column,
};
use iced::{
    clipboard, keyboard, window, Alignment, Element, Length, Padding, Size, Subscription, Task,
    Theme,
};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

static INIT_RX: OnceLock<Mutex<Option<UnboundedReceiver<CoreEvent>>>> = OnceLock::new();
static INIT_CORE: OnceLock<Arc<AppCore>> = OnceLock::new();
static INIT_START_HIDDEN: AtomicBool = AtomicBool::new(false);
static INIT_TRAY_READY: AtomicBool = AtomicBool::new(true);

pub fn set_bootstrap(
    core: Arc<AppCore>,
    rx: UnboundedReceiver<CoreEvent>,
    start_hidden: bool,
    tray_ready: bool,
) {
    let _ = INIT_CORE.set(core);
    let _ = INIT_RX.set(Mutex::new(Some(rx)));
    INIT_START_HIDDEN.store(start_hidden, Ordering::Release);
    INIT_TRAY_READY.store(tray_ready, Ordering::Release);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Downloads,
    Converter,
    Image,
    Video,
    Settings,
}

impl Route {
    fn from_str(s: &str) -> Self {
        match s {
            "converter" => Self::Converter,
            "image" => Self::Image,
            "video" => Self::Video,
            _ => Self::Downloads,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Downloads => "downloads",
            Self::Converter => "converter",
            Self::Image => "image",
            Self::Video => "video",
            Self::Settings => "downloads",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    System,
    Preferences,
    Updates,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadFilter {
    All,
    Active,
    Completed,
}

const MAX_GALLERY_THUMBNAILS: usize = 60;

enum GalleryThumbState {
    Loading,
    Ready(iced_image::Handle),
    Failed,
}

fn threads_to_label(t: u8, lang: Lang) -> String {
    match t {
        8 => lang.pick("8 thr", "8 luồng").into(),
        16 => lang.pick("16 thr", "16 luồng").into(),
        32 => lang.pick("32 thr", "32 luồng").into(),
        _ => lang.pick("Auto", "Tự động").into(),
    }
}

fn label_to_threads(label: &str) -> u8 {
    match label {
        "8 thr" | "8 luồng" => 8,
        "16 thr" | "16 luồng" => 16,
        "32 thr" | "32 luồng" => 32,
        _ => 0,
    }
}

fn format_duration(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{}:{:02}:{:02}", h, m, s)
    } else {
        format!("{}:{:02}", m, s)
    }
}

fn icon_tooltip<'a>(
    target: impl Into<Element<'a, Message>>,
    label: impl Into<String>,
    p: theme::Palette,
    position: tooltip::Position,
) -> Element<'a, Message> {
    tooltip(target, text(label.into()).size(11.5).color(p.text), position)
        .gap(6.0)
        .padding(6.0)
        .delay(Duration::from_millis(220))
        .style(theme::tooltip_style(p))
        .into()
}

#[derive(Debug, Clone)]
pub enum Message {
    WindowOpened(window::Id),
    WindowOpenedSize(Size),
    WindowRawHandle(u64),
    WindowResized(Size),
    WindowFocused,
    WindowUnfocused,
    WindowMaximizedChecked(bool, Size),
    FlushWindowSize(u64),
    SpacePeekChanged(bool),
    MissingFilesChecked {
        seq: u64,
        set: HashSet<String>,
    },
    PortableUpdateFailure(Option<String>),
    WindowCloseRequested(window::Id),
    FinishExit,
    FileHovered,
    FileHoverLeft,
    FileDropped(PathBuf),
    Core(CoreEvent),

    SelectRoute(Route),
    EscapePressed,
    CtrlZPressed,
    CtrlYPressed,
    CtrlVPressed,
    CtrlKPressed,
    CtrlRunPressed,
    CtrlShiftCPressed,
    TrimWorkingSetAfterHide,
    DismissDlError,
    DismissConvError,
    Noop,

    // Settings view
    OpenSettings,
    SelectSettingsTab(SettingsTab),
    ThemeModeChanged(String),
    LanguageChanged(String),
    SettingsSizesLoaded(Vec<(String, String, u64, bool)>),
    TempSizeLoaded(u64, bool),
    ClearTempFiles,
    TempFilesCleared(u64),
    DismissSettingsToolNote,
    RequestResetSettings,
    CancelResetSettings,
    ConfirmResetSettings,
    ToggleStartWithWindows(bool),
    ToggleCloseToTray(bool),
    DlMaxConcurrentChanged(u8),
    DlSpeedLimitChanged(String),
    ToggleDlEmbedMetadata(bool),
    ToggleDlEmbedSubs(bool),
    ConvPresetChanged(String),
    ConvMaxConcurrentChanged(u8),
    ToggleConvHwAccel(bool),
    SettingsInstallAi(String),
    SettingsUninstallTool(String),
    RequestUninstallTool(String),
    CancelUninstallTool,
    SettingsToolUninstalled {
        name: String,
        res: Result<String, String>,
    },

    // Cross-tab handoff
    HandoffToConverter(String),
    HandoffToImage(String),
    HandoffToVideo(String),
    Video(VideoMessage),
    VideoPlaybackTick,
    VideoKeyNudge(f64),
    VideoKeySetIn,
    VideoKeySetOut,

    // Downloads (2-step: inspect -> confirm)
    DownloadUrlChanged(String),
    PasteDownloadUrl,
    DownloadUrlPasted(Option<String>),
    SubmitDownloadUrl,
    InspectDownloadUrl,
    CancelDownloadInspect,
    QueueMultiUrls,
    MultiUrlsQueued(u64, usize, usize),
    PauseAllDownloads,
    ResumeAllDownloads,
    RetryFailedDownloads,
    LinkInspected {
        seq: u64,
        url: String,
        res: Result<LinkPreview, String>,
    },
    PreviewFormatChanged(String),
    PreviewOutputChanged(String),
    DownloadThreadsChanged(String),
    TogglePlaylist,
    ClearPreview,
    ConfirmDownload,
    DownloadStarted(Result<DownloadItem, String>),
    GalleryThumbLoaded {
        seq: u64,
        index: usize,
        result: Result<(u32, u32, Vec<u8>), String>,
    },
    DownloadGalleryImage(usize),
    GalleryImageDownloadStarted {
        seq: u64,
        index: usize,
        res: Result<DownloadItem, String>,
    },
    PauseDownload(String),
    ResumeDownload(String),
    ResumeFinished(Result<(), String>),
    RemoveDownload(String),
    CopyDownloadUrl { id: String, url: String },
    ClearCopiedBadge(u64),
    ClearDoneDownloads,
    SetDownloadFilter(DownloadFilter),
    PickDownloadDir,
    DownloadDirPicked(Result<Option<String>, String>),
    OpenFile(String),
    OpenPath(String),

    // Shared tool detection & local install
    EnginesDetected {
        seq: u64,
        res: Result<(Vec<EngineStatus>, Vec<ConverterJob>), String>,
    },
    InstallEngine(String),
    CancelToolInstall,
    ToolInstalled(Result<String, String>),

    // Converter
    PickConverterFiles,
    ConverterFilesAdded {
        from_picker: bool,
        res: Result<converter::AddFilesReport, String>,
    },
    SetConverterTarget { id: String, target: String },
    ConverterTargetUpdated(Result<ConverterJob, String>),
    SetAllConverterTargets(String),
    AllConverterTargetsUpdated(Result<Vec<ConverterJob>, String>),
    StartConvertJob(String),
    CancelConvertJob(String),
    CancelAllConverterJobs,
    RetryFailedConverterJobs,
    RetryFailedConverterStarted(Result<usize, String>),
    ConvertJobStarted(Result<(), String>),
    ConvertAllJobs,
    ConvertAllStarted(Result<usize, String>),
    SetConverterJobSvgPreset { id: String, preset: String },
    SetConverterJobSvgDetail { id: String, detail: u8 },
    ToggleConverterJobIcoPack { id: String, pack: bool },
    RemoveConverterJob(String),
    ClearDoneConverterJobs,
    ClearAllConverterJobs,

    // Image toolkit
    Image(ImageMessage),

    // Auto-updater
    StartDeferredUpdateCheck,
    CheckForUpdate,
    UpdateChecked(Result<updater::UpdateCheckResult, String>),
    YtDlpChecked {
        res: Result<updater::YtDlpUpdateResult, String>,
        manual: bool,
    },
    ClearUpdateFlash(u64),
    DismissUpdate,
    DismissUpdateError,
    InstallUpdate,
    ConfirmInstallUpdate,
    CancelInstallUpdate,
    CancelUpdateDownload,
    UpdateLaunched {
        seq: u64,
        res: Result<PathBuf, String>,
    },
    OpenSignIn(String),
    OpenSignInForDownload {
        id: String,
        url: String,
    },
    CancelSignIn,
    SignInFinished(Result<downloader::SignInOutcome, String>),
    SignedInSitesLoaded {
        seq: u64,
        sites: Vec<SignedInSite>,
    },
    SignOutSite(String),
    SignOutAllSites,
}

pub struct App {
    core: Arc<AppCore>,
    main_window: Option<window::Id>,
    main_hwnd: u64,
    tray_ready: bool,
    win_width: f32,
    win_height: f32,
    viewport_width: f32,
    viewport_height: f32,
    window_maximized: bool,
    resize_save_seq: u64,
    route: Route,
    last_workspace_route: Route,
    theme_mode: String,
    dark: bool,
    lang: Lang,

    // Shared output folder & Download Manager state
    download_dir: String,
    dir_picking: bool,
    close_to_tray: bool,
    start_with_windows: bool,
    startup_initialized: bool,
    dl_max_concurrent: u8,
    dl_speed_limit_kbs: u32,
    dl_embed_metadata: bool,
    dl_embed_subs: bool,
    dl_last_media_format: String,
    dl_last_media_quality: String,
    conv_preset: String,
    conv_max_concurrent: u8,
    conv_hw_accel: bool,
    settings_tab: SettingsTab,
    settings_sizes: Vec<(String, String, u64, bool)>,
    tool_uninstall_busy: bool,
    settings_tool_note: Option<(String, bool)>,
    download_dir_missing: bool,
    temp_size_bytes: Option<u64>,
    temp_clearing: bool,
    temp_cleared_bytes: Option<u64>,
    reset_confirm_active: bool,
    uninstall_confirm_tool: Option<String>,
    settings_ai_installing: Option<(String, f32, String)>,
    signin_active: bool,
    signin_target_url: Option<String>,
    signin_retry_download_id: Option<String>,
    signin_cancel: Option<tokio::sync::watch::Sender<bool>>,
    cookie_op_busy: bool,
    cookie_load_seq: u64,
    signed_in_sites: Vec<SignedInSite>,
    dl_url: String,
    dl_inspecting: bool,
    dl_inspect_seq: u64,
    dl_inspect_cancel: Option<tokio::sync::watch::Sender<bool>>,
    dl_starting: bool,
    dl_multi_queueing: bool,
    dl_multi_queue_input: String,
    dl_preview: Option<LinkPreview>,
    dl_preview_input_url: String,
    dl_preview_seq: u64,
    dl_thumb_seq: u64,
    dl_preview_format: String,
    dl_preview_output: String,
    dl_gallery_thumbs: Vec<GalleryThumbState>,
    dl_gallery_started: HashMap<usize, String>,
    dl_gallery_starting: HashSet<usize>,
    dl_thumb_cancel: Option<Arc<AtomicBool>>,
    dl_threads: u8,
    dl_playlist: bool,
    dl_filter: DownloadFilter,
    downloads: Vec<DownloadItem>,
    missing_paths: HashSet<String>,
    missing_check_seq: u64,
    dl_error: Option<String>,
    dl_error_url: Option<String>,
    copied_dl: Option<(String, u64)>,
    copy_seq: u64,

    // Local tool install state (LibreOffice 1-click)
    installing_tool: Option<String>,
    tool_install_progress: f32,
    tool_install_stage: String,

    // Converter state
    engines: Vec<EngineStatus>,
    engines_seq: u64,
    engines_loading: bool,
    jobs: Vec<ConverterJob>,
    drag_hover: bool,
    conv_picking: bool,
    conv_error: Option<String>,
    conv_drop_note: Option<String>,
    conv_drop_dups: usize,
    conv_drop_unsupported: usize,
    conv_drop_cap: bool,
    conv_drop_last_at: Option<std::time::Instant>,

    // Image toolkit state
    image_ws: ImageWorkspace,

    // Video editor state
    video_ws: VideoWorkspace,

    // Auto-updater state
    update_checking: bool,
    update_manual: bool,
    update_available: Option<UpdateInfo>,
    update_dismissed_tag: Option<String>,
    update_confirm_active: bool,
    update_installing: Option<f32>,
    update_cancelling: bool,
    update_cancel_tx: Option<tokio::sync::watch::Sender<bool>>,
    update_seq: u64,
    update_error: Option<String>,
    update_etag: Option<String>,
    ytdlp_etag: Option<String>,
    last_update_check_epoch: u64,
    update_flash: Option<(String, u64)>,
    update_flash_seq: u64,
    exiting: bool,
    #[cfg(debug_assertions)]
    qa_no_save: bool,
}

fn load_window_icon() -> Option<window::Icon> {
    let bytes = include_bytes!("../assets/icon-32.png");
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    window::icon::from_rgba(img.into_raw(), w, h).ok()
}

fn clamp_to_work_area(width: f32, height: f32) -> (f32, f32) {
    let (max_w, max_h) = hustfy_lib::state::primary_work_area()
        .map(|(wa_w, wa_h)| (wa_w.max(820.0), wa_h.max(520.0)))
        .unwrap_or((3840.0, 2160.0));
    (width.clamp(820.0, max_w), height.clamp(520.0, max_h))
}

fn open_main_window(width: f32, height: f32, maximized: bool) -> (window::Id, Task<Message>) {
    let (w, h) = clamp_to_work_area(width, height);
    let settings = window::Settings {
        size: Size::new(w, h),
        min_size: Some(Size::new(820.0, 520.0)),
        resizable: true,
        maximized,
        exit_on_close_request: false,
        icon: load_window_icon(),
        ..Default::default()
    };
    let (id, task) = window::open(settings);
    (id, task.map(Message::WindowOpened))
}

fn format_update_notes_snippet(raw: &str) -> String {
    let mut bullets = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed
            .chars()
            .all(|c| matches!(c, '-' | '*' | '_' | ' '))
        {
            continue;
        }
        let body = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("• "))
            .unwrap_or(trimmed);
        let cleaned = body.replace("**", "").replace("__", "").replace('`', "");
        let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            continue;
        }
        let short = if collapsed.chars().count() > 48 {
            let cut: String = collapsed.chars().take(47).collect();
            format!("{}…", cut.trim_end())
        } else {
            collapsed
        };
        bullets.push(format!("• {}", short));
        if bullets.len() >= 3 {
            break;
        }
    }
    bullets.join("\n")
}

fn now_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}

fn format_speed(bps: f64) -> String {
    if bps <= 1.0 {
        return "0 B/s".into();
    }
    format!("{}/s", format_bytes(bps as u64))
}

fn format_eta(remaining_bytes: u64, speed_bps: f64) -> Option<String> {
    if remaining_bytes == 0 || speed_bps <= 1.0 || !speed_bps.is_finite() {
        return None;
    }
    let secs = (remaining_bytes as f64 / speed_bps).ceil() as u64;
    if secs < 60 {
        Some(format!("~{}s", secs))
    } else if secs < 3600 {
        let m = secs / 60;
        let s = secs % 60;
        if s == 0 {
            Some(format!("~{}m", m))
        } else {
            Some(format!("~{}m {}s", m, s))
        }
    } else {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        Some(format!("~{}h {}m", h, m))
    }
}

fn core_event_stream() -> impl futures_util::Stream<Item = CoreEvent> + Send + 'static {
    let rx_opt = INIT_RX
        .get()
        .and_then(|m| m.lock().ok().and_then(|mut g| g.take()));
    stream::unfold(rx_opt, |mut opt| async move {
        let rx = opt.as_mut()?;
        let ev = rx.recv().await?;
        Some((ev, opt))
    })
}

impl App {
    pub fn boot() -> (Self, Task<Message>) {
        let core = INIT_CORE
            .get()
            .cloned()
            .expect("AppCore must be initialized before iced::daemon");

        let cfg = hustfy_lib::state::lock_unpoison(&core.config).clone();
        let persisted_downloads = downloader::list_downloads(&core);
        let start_hidden = INIT_START_HIDDEN.load(Ordering::Acquire);
        let tray_ready = INIT_TRAY_READY.load(Ordering::Acquire);
        let route = Route::from_str(&cfg.last_route);

        let (init_w, init_h) = clamp_to_work_area(cfg.window_width, cfg.window_height);
        let theme_mode = cfg.theme.clone();
        let dark = hustfy_lib::state::resolve_is_dark(&theme_mode);
        let lang = Lang::from_code(&cfg.language);

        downloader::set_dl_speed_limit_kbs(cfg.dl_speed_limit_kbs);
        converter::sync_converter_settings(&cfg.conv_preset, cfg.conv_hw_accel);
        let image_ws = ImageWorkspace::new(Arc::clone(&core));
        let video_ws = VideoWorkspace::new(Arc::clone(&core));
        let mut app = Self {
            core,
            main_window: None,
            main_hwnd: 0,
            tray_ready,
            win_width: init_w,
            win_height: init_h,
            viewport_width: init_w,
            viewport_height: init_h,
            window_maximized: cfg.window_maximized,
            resize_save_seq: 0,
            route,
            last_workspace_route: route,
            theme_mode,
            dark,
            lang,
            download_dir: cfg.download_dir,
            dir_picking: false,
            close_to_tray: cfg.close_to_tray,
            start_with_windows: tray::is_start_with_windows_enabled(),
            startup_initialized: cfg.startup_initialized,
            dl_max_concurrent: cfg.dl_max_concurrent,
            dl_speed_limit_kbs: cfg.dl_speed_limit_kbs,
            dl_embed_metadata: cfg.dl_embed_metadata,
            dl_embed_subs: cfg.dl_embed_subs,
            dl_last_media_format: cfg.dl_last_media_format.unwrap_or_default(),
            dl_last_media_quality: cfg.dl_last_media_quality.unwrap_or_default(),
            conv_preset: cfg.conv_preset,
            conv_max_concurrent: cfg.conv_max_concurrent,
            conv_hw_accel: cfg.conv_hw_accel,
            settings_tab: SettingsTab::System,
            settings_sizes: Vec::new(),
            tool_uninstall_busy: false,
            settings_tool_note: None,
            download_dir_missing: false,
            temp_size_bytes: None,
            temp_clearing: false,
            temp_cleared_bytes: None,
            reset_confirm_active: false,
            uninstall_confirm_tool: None,
            settings_ai_installing: None,
            signin_active: false,
            signin_target_url: None,
            signin_retry_download_id: None,
            signin_cancel: None,
            cookie_op_busy: false,
            cookie_load_seq: 1,
            signed_in_sites: Vec::new(),
            dl_url: String::new(),
            dl_inspecting: false,
            dl_inspect_seq: 0,
            dl_inspect_cancel: None,
            dl_starting: false,
            dl_multi_queueing: false,
            dl_multi_queue_input: String::new(),
            dl_preview: None,
            dl_preview_input_url: String::new(),
            dl_preview_seq: 0,
            dl_thumb_seq: 0,
            dl_preview_format: String::new(),
            dl_preview_output: String::new(),
            dl_gallery_thumbs: Vec::new(),
            dl_gallery_started: HashMap::new(),
            dl_gallery_starting: HashSet::new(),
            dl_thumb_cancel: None,
            dl_threads: cfg.dl_threads,
            dl_playlist: false,
            dl_filter: DownloadFilter::All,
            downloads: persisted_downloads,
            missing_paths: HashSet::new(),
            missing_check_seq: 0,
            dl_error: None,
            dl_error_url: None,
            copied_dl: None,
            copy_seq: 0,
            installing_tool: None,
            tool_install_progress: 0.0,
            tool_install_stage: String::new(),
            engines: Vec::new(),
            engines_seq: 0,
            engines_loading: false,
            jobs: Vec::new(),
            drag_hover: false,
            conv_picking: false,
            conv_error: None,
            conv_drop_note: None,
            conv_drop_dups: 0,
            conv_drop_unsupported: 0,
            conv_drop_cap: false,
            conv_drop_last_at: None,
            image_ws,
            video_ws,
            update_checking: false,
            update_manual: false,
            update_available: None,
            update_dismissed_tag: None,
            update_confirm_active: false,
            update_installing: None,
            update_cancelling: false,
            update_cancel_tx: None,
            update_seq: 0,
            update_error: None,
            update_etag: cfg.update_etag,
            ytdlp_etag: cfg.ytdlp_etag,
            last_update_check_epoch: cfg.last_update_check_epoch,
            update_flash: None,
            update_flash_seq: 0,
            exiting: false,
            #[cfg(debug_assertions)]
            qa_no_save: false,
        };

        #[cfg(debug_assertions)]
        {
            let qa_args: Vec<String> = std::env::args().collect();
            app.qa_no_save = qa_args.iter().any(|a| {
                matches!(
                    a.as_str(),
                    "--qa-video" | "--qa-image" | "--qa-route" | "--qa-light" | "--qa-vi" | "--qa-width"
                )
            });
        }
        if !app.startup_initialized {
            if !Self::is_dev_build() {
                let _ = tray::set_start_with_windows(true);
            }
            app.start_with_windows = tray::is_start_with_windows_enabled();
            app.startup_initialized = true;
            app.save_config();
        }

        #[cfg(debug_assertions)]
        let (init_w, init_h, init_max) = {
            let qa_args: Vec<String> = std::env::args().collect();
            let qa_w = qa_args
                .iter()
                .position(|a| a == "--qa-width")
                .and_then(|i| qa_args.get(i + 1))
                .and_then(|s| s.parse::<f32>().ok());
            if let Some(w) = qa_w {
                (w, 680.0, false)
            } else if qa_args.iter().any(|a| a == "--qa-route" || a == "--qa-video" || a == "--qa-image") {
                (1040.0, 680.0, false)
            } else {
                (init_w, init_h, cfg.window_maximized)
            }
        };
        #[cfg(not(debug_assertions))]
        let init_max = cfg.window_maximized;

        let mut tasks: Vec<Task<Message>> = Vec::new();
        if start_hidden && tray_ready {
            tray::trim_working_set();
        } else {
            let (id, open_task) = open_main_window(init_w, init_h, init_max);
            app.main_window = Some(id);
            tasks.push(open_task);
            if route == Route::Converter {
                app.engines_loading = true;
                app.engines_seq = app.engines_seq.wrapping_add(1);
                let seq = app.engines_seq;
                let core = Arc::clone(&app.core);
                tasks.push(Task::perform(
                    converter::detect_engines_and_sync(core),
                    move |res| Message::EnginesDetected { seq, res },
                ));
            }
        }
        tasks.push(Task::perform(
            async move {
                tokio::task::spawn_blocking(|| {
                    updater::take_recent_portable_update_failure(&std::env::temp_dir())
                })
                .await
                .ok()
                .flatten()
            },
            Message::PortableUpdateFailure,
        ));
        let delay_secs = if start_hidden { 3 } else { 2 };
        tasks.push(Task::perform(
            async move {
                tokio::time::sleep(Duration::from_secs(delay_secs)).await;
            },
            |_| Message::StartDeferredUpdateCheck,
        ));
        tasks.push(app.refresh_missing_files_task());
        #[cfg(debug_assertions)]
        {
            let args: Vec<String> = std::env::args().collect();
            let is_qa = args.iter().any(|a| {
                matches!(
                    a.as_str(),
                    "--qa-video" | "--qa-image" | "--qa-route" | "--qa-light" | "--qa-vi" | "--qa-width"
                )
            });
            app.qa_no_save = is_qa;
            if args.iter().any(|a| a == "--qa-light") {
                app.dark = false;
                app.theme_mode = "light".into();
            }
            if args.iter().any(|a| a == "--qa-vi") {
                app.lang = Lang::Vi;
            }
            if let Some(pos) = args.iter().position(|a| a == "--qa-route") {
                if let Some(rname) = args.get(pos + 1) {
                    match rname.as_str() {
                        "downloads" => {
                            app.route = Route::Downloads;
                            app.last_workspace_route = Route::Downloads;
                        }
                        "converter" => {
                            app.route = Route::Converter;
                            app.last_workspace_route = Route::Converter;
                        }
                        "image" => {
                            app.route = Route::Image;
                            app.last_workspace_route = Route::Image;
                        }
                        "video" => {
                            app.route = Route::Video;
                            app.last_workspace_route = Route::Video;
                        }
                        "settings-sys" => {
                            app.route = Route::Settings;
                            app.settings_tab = SettingsTab::System;
                            tasks.push(app.load_temp_size_task());
                        }
                        "settings-pref" => {
                            app.route = Route::Settings;
                            app.settings_tab = SettingsTab::Preferences;
                            tasks.push(app.load_signed_in_sites_task());
                        }
                        "settings-upd" => {
                            app.route = Route::Settings;
                            app.settings_tab = SettingsTab::Updates;
                            tasks.push(app.load_settings_sizes_task());
                        }
                        _ => {}
                    }
                }
            }
            if let Some(pos) = args.iter().position(|a| a == "--qa-video") {
                if let Some(vp) = args.get(pos + 1) {
                    let tool = args
                        .iter()
                        .position(|a| a == "--qa-tool")
                        .and_then(|i| args.get(i + 1))
                        .map(String::as_str)
                        .unwrap_or("trim");
                    let demo = args.iter().any(|a| a == "--qa-demo");
                    app.route = Route::Video;
                    app.last_workspace_route = Route::Video;
                    app.video_ws.qa_configure(tool, demo);
                    tasks.push(
                        app.video_ws
                            .open_with_files(vec![std::path::PathBuf::from(vp)])
                            .map(Message::Video),
                    );
                }
            } else if let Some(pos) = args.iter().position(|a| a == "--qa-image") {
                if let Some(ip) = args.get(pos + 1) {
                    let tool = args
                        .iter()
                        .position(|a| a == "--qa-tool")
                        .and_then(|i| args.get(i + 1))
                        .map(String::as_str)
                        .unwrap_or("hub");
                    let demo = args.iter().any(|a| a == "--qa-demo");
                    if args.iter().any(|a| a == "--qa-vi") {
                        app.lang = Lang::Vi;
                    }
                    app.route = Route::Image;
                    app.last_workspace_route = Route::Image;
                    tasks.push(
                        app.image_ws
                            .qa_open_image(std::path::PathBuf::from(ip), tool, demo)
                            .map(Message::Image),
                    );
                }
            }
        }
        let auto_resume_ids = downloader::take_pending_auto_resume_ids(&app.core.app_data_dir);
        if !auto_resume_ids.is_empty() {
            let core_resume = Arc::clone(&app.core);
            tasks.push(Task::perform(
                async move {
                    for id in auto_resume_ids {
                        let _ = downloader::resume_download(Arc::clone(&core_resume), id).await;
                    }
                },
                |_| Message::Noop,
            ));
        }
        let core_ck = Arc::clone(&app.core);
        let ck_seq = app.cookie_load_seq;
        tasks.push(Task::perform(
            async move {
                tokio::task::spawn_blocking(move || downloader::list_signed_in_sites(&core_ck))
                    .await
                    .unwrap_or_default()
            },
            move |sites| Message::SignedInSitesLoaded { seq: ck_seq, sites },
        ));
        (app, Task::batch(tasks))
    }

    pub fn title(&self, _id: window::Id) -> String {
        format!("Hustfy v{}", updater::CURRENT_VERSION)
    }

    pub fn theme(&self, _id: window::Id) -> Theme {
        theme::iced_theme(self.dark)
    }

    pub fn subscription(&self) -> Subscription<Message> {
        let close_sub = window::close_requests().map(Message::WindowCloseRequested);
        let resize_sub = window::resize_events().map(|(_id, size)| Message::WindowResized(size));
        let win_events = window::events().filter_map(|(_id, event)| match event {
            window::Event::Opened { size, .. } => Some(Message::WindowOpenedSize(size)),
            window::Event::Focused => Some(Message::WindowFocused),
            window::Event::Unfocused => Some(Message::WindowUnfocused),
            window::Event::FileHovered(_) => Some(Message::FileHovered),
            window::Event::FilesHoveredLeft => Some(Message::FileHoverLeft),
            window::Event::FileDropped(path) => Some(Message::FileDropped(path)),
            _ => None,
        });
        let key_sub = iced::event::listen_with(|ev, status, _id| match ev {
            iced::Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Character(ref c),
                modifiers,
                repeat,
                ..
            }) if modifiers.control() && !modifiers.alt() && !modifiers.shift() => match c.as_str() {
                "1" => Some(Message::SelectRoute(Route::Downloads)),
                "2" => Some(Message::SelectRoute(Route::Converter)),
                "3" => Some(Message::SelectRoute(Route::Image)),
                "4" => Some(Message::SelectRoute(Route::Video)),
                "," if !repeat => Some(Message::OpenSettings),
                "z" | "Z" if status == iced::event::Status::Ignored => Some(Message::CtrlZPressed),
                "y" | "Y" if status == iced::event::Status::Ignored => Some(Message::CtrlYPressed),
                "v" | "V" if !repeat && status == iced::event::Status::Ignored => {
                    Some(Message::CtrlVPressed)
                }
                "k" | "K" if !repeat => Some(Message::CtrlKPressed),
                "s" | "S" if !repeat => Some(Message::CtrlRunPressed),
                _ => None,
            },
            iced::Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Character(ref c),
                modifiers,
                repeat,
                ..
            }) if !repeat
                && status == iced::event::Status::Ignored
                && modifiers.control()
                && modifiers.shift()
                && !modifiers.alt() =>
            {
                match c.as_str() {
                    "c" | "C" => Some(Message::CtrlShiftCPressed),
                    _ => None,
                }
            }
            iced::Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Enter),
                modifiers,
                repeat,
                ..
            }) if !repeat
                && status == iced::event::Status::Ignored
                && modifiers.control()
                && !modifiers.alt()
                && !modifiers.shift() =>
            {
                Some(Message::CtrlRunPressed)
            }
            iced::Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Escape),
                ..
            }) if status == iced::event::Status::Ignored => Some(Message::EscapePressed),
            _ => None,
        });
        let space_sub = iced::event::listen_with(|ev, status, _id| match ev {
            iced::Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Space),
                modifiers,
                repeat,
                ..
            }) if !repeat
                && status == iced::event::Status::Ignored
                && !modifiers.control()
                && !modifiers.alt()
                && !modifiers.shift() =>
            {
                Some(Message::SpacePeekChanged(true))
            }
            iced::Event::Keyboard(keyboard::Event::KeyReleased {
                key: keyboard::Key::Named(keyboard::key::Named::Space),
                ..
            }) if status == iced::event::Status::Ignored => Some(Message::SpacePeekChanged(false)),
            iced::Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::ArrowLeft),
                modifiers,
                ..
            }) if status == iced::event::Status::Ignored
                && !modifiers.control()
                && !modifiers.alt()
                && !modifiers.shift() =>
            {
                Some(Message::VideoKeyNudge(-0.5))
            }
            iced::Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::ArrowRight),
                modifiers,
                ..
            }) if status == iced::event::Status::Ignored
                && !modifiers.control()
                && !modifiers.alt()
                && !modifiers.shift() =>
            {
                Some(Message::VideoKeyNudge(0.5))
            }
            iced::Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Character(ref c),
                modifiers,
                repeat,
                ..
            }) if !repeat
                && status == iced::event::Status::Ignored
                && !modifiers.control()
                && !modifiers.alt()
                && !modifiers.shift() =>
            {
                match c.as_str() {
                    "i" | "I" => Some(Message::VideoKeySetIn),
                    "o" | "O" => Some(Message::VideoKeySetOut),
                    _ => None,
                }
            }
            _ => None,
        });
        let core_sub = Subscription::run(core_event_stream).map(Message::Core);
        if self.route == Route::Video && self.video_ws.is_playing() {
            let tick_sub =
                iced::time::every(Duration::from_millis(33)).map(|_| Message::VideoPlaybackTick);
            Subscription::batch([
                close_sub, resize_sub, win_events, key_sub, space_sub, core_sub, tick_sub,
            ])
        } else {
            Subscription::batch([close_sub, resize_sub, win_events, key_sub, space_sub, core_sub])
        }
    }

    fn save_config(&self) {
        #[cfg(debug_assertions)]
        if self.qa_no_save {
            return;
        }
        let mut cfg = hustfy_lib::state::lock_unpoison(&self.core.config);
        cfg.theme = self.theme_mode.clone();
        cfg.language = self.lang.as_str().into();
        cfg.last_route = self.last_workspace_route.as_str().into();
        cfg.dl_threads = self.dl_threads;
        cfg.window_width = self.win_width;
        cfg.window_height = self.win_height;
        cfg.window_maximized = self.window_maximized;
        cfg.update_etag = self.update_etag.clone();
        cfg.ytdlp_etag = self.ytdlp_etag.clone();
        cfg.last_update_check_epoch = self.last_update_check_epoch;
        cfg.download_dir = self.download_dir.clone();
        cfg.startup_initialized = self.startup_initialized;
        cfg.close_to_tray = self.close_to_tray;
        cfg.dl_max_concurrent = self.dl_max_concurrent;
        cfg.dl_speed_limit_kbs = self.dl_speed_limit_kbs;
        cfg.dl_embed_metadata = self.dl_embed_metadata;
        cfg.dl_embed_subs = self.dl_embed_subs;
        cfg.dl_last_media_format = (!self.dl_last_media_format.is_empty())
            .then(|| self.dl_last_media_format.clone());
        cfg.dl_last_media_quality = (!self.dl_last_media_quality.is_empty())
            .then(|| self.dl_last_media_quality.clone());
        cfg.conv_preset = self.conv_preset.clone();
        cfg.conv_max_concurrent = self.conv_max_concurrent;
        cfg.conv_hw_accel = self.conv_hw_accel;
        let _ = self.core.save_config(&cfg);
    }

    fn clear_download_preview(&mut self) {
        if let Some(cancel) = self.dl_thumb_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.dl_preview_seq = self.dl_preview_seq.wrapping_add(1);
        self.dl_preview = None;
        self.dl_preview_input_url.clear();
        self.dl_preview_output.clear();
        self.dl_playlist = false;
        self.dl_gallery_thumbs.clear();
        self.dl_gallery_started.clear();
        self.dl_gallery_starting.clear();
    }

    fn gallery_tile_skip_for_all(&self, idx: usize) -> bool {
        if self.dl_gallery_starting.contains(&idx) {
            return true;
        }
        self.dl_gallery_started
            .get(&idx)
            .and_then(|id| self.downloads.iter().find(|d| &d.id == id))
            .is_some_and(|d| {
                matches!(d.status.as_str(), "active" | "queued" | "paused")
                    || (d.status == "done"
                        && !d.file_path.is_empty()
                        && !self.missing_paths.contains(&d.file_path))
            })
    }

    fn refresh_missing_files_task(&mut self) -> Task<Message> {
        self.missing_check_seq = self.missing_check_seq.wrapping_add(1);
        let seq = self.missing_check_seq;
        let mut paths = Vec::new();
        for d in &self.downloads {
            if d.status == "done" && !d.file_path.is_empty() {
                paths.push(d.file_path.clone());
            }
        }
        for j in &self.jobs {
            if j.status == "done" && !j.output_path.is_empty() {
                paths.push(j.output_path.clone());
            }
        }
        paths.extend(self.image_ws.result_paths());
        if paths.is_empty() {
            return Task::none();
        }
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    paths
                        .into_iter()
                        .filter(|p| !std::path::Path::new(p).exists())
                        .collect::<HashSet<String>>()
                })
                .await
                .unwrap_or_default()
            },
            move |set| Message::MissingFilesChecked { seq, set },
        )
    }

    fn is_image_handoff_path(path: &str) -> bool {
        let ext = std::path::Path::new(path)
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        matches!(
            ext.as_str(),
            "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "gif"
                | "bmp"
                | "tiff"
                | "tif"
                | "ico"
                | "avif"
                | "heic"
                | "heif"
                | "svg"
                | "qoi"
                | "tga"
                | "pdf"
        )
    }

    fn compute_dir_size_bytes(path: &std::path::Path) -> u64 {
        if path.is_file() {
            return std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        }
        if !path.is_dir() {
            return 0;
        }
        let mut total = 0u64;
        let Ok(entries) = std::fs::read_dir(path) else {
            return 0;
        };
        for entry in entries.flatten() {
            total = total.saturating_add(Self::compute_dir_size_bytes(&entry.path()));
        }
        total
    }

    fn spawn_gallery_thumbs(&mut self, preview: &LinkPreview) -> Task<Message> {
        match &preview.kind {
            LinkKind::ImageGallery { images, .. } if images.len() > 1 => {
                if let Some(prev_cancel) = self.dl_thumb_cancel.take() {
                    prev_cancel.store(true, Ordering::Release);
                }
                let cancel = Arc::new(AtomicBool::new(false));
                self.dl_thumb_cancel = Some(Arc::clone(&cancel));
                self.dl_thumb_seq = self.dl_thumb_seq.wrapping_add(1);
                let seq = self.dl_thumb_seq;
                self.dl_gallery_thumbs = (0..images.len())
                    .map(|i| {
                        if i < MAX_GALLERY_THUMBNAILS {
                            GalleryThumbState::Loading
                        } else {
                            GalleryThumbState::Failed
                        }
                    })
                    .collect();
                let sem = Arc::new(tokio::sync::Semaphore::new(4));
                let tasks: Vec<Task<Message>> = images
                    .iter()
                    .take(MAX_GALLERY_THUMBNAILS)
                    .enumerate()
                    .map(|(idx, img)| {
                        let client = self.core.download_client.clone();
                        let url = img
                            .thumb_url
                            .clone()
                            .unwrap_or_else(|| img.url.clone());
                        let referer = img.referer.clone();
                        let cancel_c = Arc::clone(&cancel);
                        let sem_c = Arc::clone(&sem);
                        Task::perform(
                            async move {
                                if cancel_c.load(Ordering::Acquire) {
                                    return Err("Cancelled".into());
                                }
                                let Ok(_permit) = sem_c.acquire_owned().await else {
                                    return Err("Cancelled".into());
                                };
                                if cancel_c.load(Ordering::Acquire) {
                                    return Err("Cancelled".into());
                                }
                                downloader::fetch_gallery_thumbnail(
                                    client, url, referer, cancel_c,
                                )
                                .await
                            },
                            move |result| Message::GalleryThumbLoaded {
                                seq,
                                index: idx,
                                result,
                            },
                        )
                    })
                    .collect();
                Task::batch(tasks)
            }
            _ => Task::none(),
        }
    }

    fn load_temp_size_task(&self) -> Task<Message> {
        let dl_dir = self.download_dir.clone();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    let missing = !std::path::Path::new(&dl_dir).exists();
                    let temp_root = std::env::temp_dir();
                    let mut total = 0u64;
                    if let Ok(entries) = std::fs::read_dir(&temp_root) {
                        for entry in entries.flatten() {
                            let name = entry.file_name();
                            let name_s = name.to_string_lossy();
                            if !name_s.starts_with("hustfy-") {
                                continue;
                            }
                            let Ok(ft) = entry.file_type() else {
                                continue;
                            };
                            if ft.is_symlink() {
                                continue;
                            }
                            let p = entry.path();
                            if ft.is_dir() {
                                total = total.saturating_add(Self::compute_dir_size_bytes(&p));
                            } else {
                                total = total.saturating_add(
                                    entry.metadata().map(|m| m.len()).unwrap_or(0),
                                );
                            }
                        }
                    }
                    (total, missing)
                })
                .await
                .unwrap_or((0, false))
            },
            |(bytes, missing)| Message::TempSizeLoaded(bytes, missing),
        )
    }

    fn load_signed_in_sites_task(&mut self) -> Task<Message> {
        if self.cookie_op_busy {
            return Task::none();
        }
        self.cookie_load_seq = self.cookie_load_seq.wrapping_add(1);
        let seq = self.cookie_load_seq;
        let core_ck = Arc::clone(&self.core);
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || downloader::list_signed_in_sites(&core_ck))
                    .await
                    .unwrap_or_default()
            },
            move |sites| Message::SignedInSitesLoaded { seq, sites },
        )
    }

    fn is_dev_build() -> bool {
        hustfy_lib::state::exe_dir()
            .is_some_and(|d| hustfy_lib::state::is_dev_target_dir(&d))
    }

    fn load_settings_sizes_task(&self) -> Task<Message> {
        let data_dir = self.core.app_data_dir.clone();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    let roots = hustfy_lib::state::bundled_tool_search_dirs(Some(&data_dir));
                    let sum_tool_dir = |sub: &str| -> u64 {
                        roots
                            .iter()
                            .map(|r| Self::compute_dir_size_bytes(&r.join(sub)))
                            .sum()
                    };
                    let rembg_sz: u64 = roots
                        .iter()
                        .map(|r| {
                            let ai = r.join("ai");
                            std::fs::read_dir(&ai)
                                .ok()
                                .into_iter()
                                .flatten()
                                .flatten()
                                .filter(|e| {
                                    if !e.path().is_file() {
                                        return false;
                                    }
                                    let n = e.file_name().to_string_lossy().to_ascii_lowercase();
                                    !n.ends_with(".del") && !n.ends_with(".tmp")
                                })
                                .map(|e| e.metadata().map(|m| m.len()).unwrap_or(0))
                                .sum::<u64>()
                        })
                        .sum();
                    let upscale_sz = sum_tool_dir("ai/realesrgan");
                    let rembg_ready = hustfy_lib::image_tools::ai_ocr::is_rembg_ready(&data_dir)
                        || hustfy_lib::image_tools::ai_ocr::is_rembg_hq_ready(&data_dir);
                    let upscale_ready =
                        hustfy_lib::image_tools::ai_ocr::is_upscale_ready(&data_dir);
                    let user_tools_root = hustfy_lib::state::resolve_tools_dir(&data_dir);
                    let is_user_removable = |sub: &str| -> bool {
                        let d = user_tools_root.join(sub);
                        d.exists()
                            || hustfy_lib::state::exe_dir().is_some_and(|e| {
                                e.join("tools").join(sub).exists()
                                    && !e.to_string_lossy().to_ascii_lowercase().contains("program files")
                            })
                    };
                    let entries = [
                        (
                            "yt-dlp",
                            sum_tool_dir("yt-dlp"),
                            hustfy_lib::state::find_binary("yt-dlp").is_some(),
                            false,
                        ),
                        (
                            "FFmpeg",
                            sum_tool_dir("ffmpeg"),
                            hustfy_lib::state::find_binary("ffmpeg").is_some(),
                            is_user_removable("ffmpeg"),
                        ),
                        (
                            "PDFium",
                            sum_tool_dir("pdfium"),
                            hustfy_lib::image_tools::pdf_gif::find_pdfium_dll().is_some(),
                            false,
                        ),
                        (
                            "LibreOffice",
                            sum_tool_dir("libreoffice"),
                            hustfy_lib::state::find_binary("soffice").is_some(),
                            is_user_removable("libreoffice"),
                        ),
                        ("Remove BG AI", rembg_sz, rembg_ready, user_tools_root.join("ai").exists()),
                        ("Upscale AI", upscale_sz, upscale_ready, user_tools_root.join("ai/realesrgan").exists()),
                    ];
                    entries
                        .into_iter()
                        .map(|(name, sz, ready, removable)| {
                            let status = if ready {
                                "Installed".to_string()
                            } else {
                                "Not installed".to_string()
                            };
                            (name.to_string(), status, sz, removable)
                        })
                        .collect()
                })
                .await
                .unwrap_or_default()
            },
            Message::SettingsSizesLoaded,
        )
    }

    fn begin_graceful_exit(&mut self) -> Task<Message> {
        if self.exiting {
            return Task::none();
        }
        self.exiting = true;
        if let Some(cancel) = &self.dl_thumb_cancel {
            cancel.store(true, Ordering::Release);
        }
        if let Some(tx) = self.dl_inspect_cancel.take() {
            let _ = tx.send(true);
        }
        if let Some(tx) = self.signin_cancel.take() {
            let _ = tx.send(true);
        }
        if let Some(tx) = self.update_cancel_tx.take() {
            let _ = tx.send(true);
        }
        updater::cancel_update_download();
        self.save_config();
        downloader::cancel_all_downloads(&self.core);
        converter::cancel_all_conversions(&self.core);
        converter::cancel_tool_install();
        self.image_ws.cancel_active_work();
        self.video_ws.stop_playback();
        self.video_ws.cancel_export();
        hustfy_lib::image_tools::ai_ocr::cancel_ai_install();
        let close_win_task = if let Some(id) = self.main_window.take() {
            self.main_hwnd = 0;
            window::close(id)
        } else {
            Task::none()
        };
        let wait_task = Task::perform(
            async {
                let deadline = std::time::Instant::now() + Duration::from_millis(2500);
                while (downloader::active_worker_count() > 0
                    || converter::active_worker_count() > 0
                    || converter::is_tool_install_active()
                    || updater::is_update_download_active()
                    || crate::image_ui::active_image_worker_count() > 0
                    || hustfy_lib::image_tools::ai_ocr::is_ai_install_active())
                    && std::time::Instant::now() < deadline
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
            |_| Message::FinishExit,
        );
        Task::batch([close_win_task, wait_task])
    }

    fn has_active_work(&self) -> bool {
        self.signin_active
            || self.dl_multi_queueing
            || self.installing_tool.is_some()
            || self.image_ws.is_installing_ai()
            || hustfy_lib::image_tools::ai_ocr::is_ai_install_active()
            || self.image_ws.is_busy()
            || self.video_ws.is_busy()
            || hustfy_lib::video_tools::active_export_count() > 0
            || self
                .downloads
                .iter()
                .any(|d| matches!(d.status.as_str(), "active" | "queued"))
            || self
                .jobs
                .iter()
                .any(|j| matches!(j.status.as_str(), "converting" | "queued"))
    }

    fn office_hint_label(&self) -> Option<&'static str> {
        // Don't flash the reminder before initial detection completes.
        if self.engines.is_empty() {
            return None;
        }
        let office = self.engines.iter().find(|e| e.name == "Office")?;
        if office.ready {
            None
        } else if office.display_name.contains("partial") {
            Some("Some Office apps missing · Install LibreOffice")
        } else {
            Some("MS Office not detected · Install LibreOffice")
        }
    }

    fn upsert_download(&mut self, item: DownloadItem) {
        if let Some(pos) = self.downloads.iter().position(|d| d.id == item.id) {
            self.downloads[pos] = item;
        } else {
            self.downloads.insert(0, item);
        }
    }

    fn upsert_job(&mut self, job: ConverterJob) {
        if let Some(pos) = self.jobs.iter().position(|j| j.id == job.id) {
            self.jobs[pos] = job;
        } else {
            self.jobs.insert(0, job);
        }
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        if self.exiting
            && !matches!(
                message,
                Message::FinishExit
                    | Message::Core(_)
                    | Message::WindowOpened(_)
                    | Message::WindowOpenedSize(_)
                    | Message::WindowRawHandle(_)
                    | Message::WindowResized(_)
                    | Message::WindowMaximizedChecked(_, _)
                    | Message::WindowFocused
                    | Message::WindowUnfocused
                    | Message::WindowCloseRequested(_)
                    | Message::SignInFinished(_)
            )
        {
            return Task::none();
        }
        match message {
            Message::WindowOpened(id) => {
                self.main_window = Some(id);
                if self.exiting {
                    return window::close(id);
                }
                let mut tasks = vec![
                    window::raw_id::<Message>(id).map(Message::WindowRawHandle),
                    window::size(id).map(Message::WindowOpenedSize),
                    window::gain_focus(id),
                ];
                if self.route == Route::Converter && self.engines.is_empty() && !self.engines_loading {
                    self.engines_loading = true;
                    self.engines_seq = self.engines_seq.wrapping_add(1);
                    let seq = self.engines_seq;
                    let core = Arc::clone(&self.core);
                    tasks.push(Task::perform(
                        converter::detect_engines_and_sync(core),
                        move |res| Message::EnginesDetected { seq, res },
                    ));
                }
                if self.image_ws.has_active_tool() {
                    tasks.push(self.image_ws.reload_active_previews().map(Message::Image));
                }
                if self.dl_gallery_thumbs.is_empty() {
                    if let Some(prev) = self.dl_preview.clone() {
                        tasks.push(self.spawn_gallery_thumbs(&prev));
                    }
                }
                Task::batch(tasks)
            }
            Message::WindowOpenedSize(size) => {
                if size.width >= 320.0 {
                    self.viewport_width = size.width;
                }
                if size.height >= 200.0 {
                    self.viewport_height = size.height;
                }
                Task::none()
            }
            Message::WindowRawHandle(raw) => {
                self.main_hwnd = raw;
                tray::apply_window_taskbar_icon(raw);
                Task::none()
            }
            Message::WindowResized(size) => {
                if size.width < 320.0 || size.height < 200.0 {
                    return Task::none();
                }
                self.viewport_width = size.width;
                self.viewport_height = size.height;
                if let Some(id) = self.main_window {
                    return window::is_maximized(id)
                        .map(move |is_max| Message::WindowMaximizedChecked(is_max, size));
                }
                Task::none()
            }
            Message::WindowMaximizedChecked(is_max, size) => {
                let mut dirty = self.window_maximized != is_max;
                self.window_maximized = is_max;
                if !is_max && size.width >= 820.0 && size.height >= 520.0 {
                    let nw = size.width.min(3840.0);
                    let nh = size.height.min(2160.0);
                    if (self.win_width - nw).abs() > 1.0 || (self.win_height - nh).abs() > 1.0 {
                        self.win_width = nw;
                        self.win_height = nh;
                        dirty = true;
                    }
                }
                if dirty {
                    self.resize_save_seq = self.resize_save_seq.wrapping_add(1);
                    let seq = self.resize_save_seq;
                    return Task::perform(
                        async move {
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            seq
                        },
                        Message::FlushWindowSize,
                    );
                }
                Task::none()
            }
            Message::FlushWindowSize(seq) => {
                if seq == self.resize_save_seq {
                    self.save_config();
                }
                Task::none()
            }
            Message::WindowUnfocused => {
                self.image_ws.set_peek_original(false);
                Task::none()
            }
            Message::SpacePeekChanged(pressed) => {
                if !pressed {
                    self.image_ws.set_peek_original(false);
                } else if !self.signin_active && self.route == Route::Video {
                    return self.video_ws.shortcut_toggle_play().map(Message::Video);
                } else if !self.signin_active
                    && self.route == Route::Image
                    && self.image_ws.can_peek_with_space()
                {
                    self.image_ws.set_peek_original(true);
                }
                Task::none()
            }
            Message::PortableUpdateFailure(msg) => {
                if let Some(err) = msg {
                    self.update_error = Some(format!("Previous portable update failed: {}", err));
                }
                Task::none()
            }
            Message::WindowCloseRequested(id) => {
                if self.signin_active {
                    return self.update(Message::CancelSignIn);
                }
                if self.dl_inspecting || self.dl_multi_queueing {
                    return self.update(Message::CancelDownloadInspect);
                }
                if !self.tray_ready || !self.close_to_tray {
                    return self.begin_graceful_exit();
                }
                if self.main_window == Some(id) {
                    self.main_window = None;
                    self.main_hwnd = 0;
                }
                if let Some(cancel) = self.dl_thumb_cancel.take() {
                    cancel.store(true, Ordering::Release);
                }
                self.dl_gallery_thumbs.clear();
                self.drag_hover = false;
                self.image_ws.release_memory();
                self.video_ws.release_memory();
                self.save_config();
                let close_task = window::close(id);
                let trim_task = Task::perform(
                    async {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                    },
                    |_| Message::TrimWorkingSetAfterHide,
                );
                Task::batch([close_task, trim_task])
            }
            Message::TrimWorkingSetAfterHide => {
                if self.main_window.is_none() {
                    tray::trim_working_set();
                }
                Task::none()
            }
            Message::FinishExit => iced::exit(),
            Message::FileHovered => {
                if !self.signin_active && self.route != Route::Settings {
                    self.drag_hover = true;
                }
                Task::none()
            }
            Message::FileHoverLeft => {
                self.drag_hover = false;
                Task::none()
            }
            Message::FileDropped(path) => {
                self.drag_hover = false;
                if self.signin_active || self.route == Route::Settings {
                    return Task::none();
                }
                if self.route == Route::Image {
                    return self.image_ws.handle_file_dropped(path).map(Message::Image);
                }
                if self.route == Route::Video {
                    return self
                        .video_ws
                        .handle_dropped_paths(vec![path])
                        .map(Message::Video);
                }
                if self.route != Route::Converter {
                    self.route = Route::Converter;
                    self.last_workspace_route = Route::Converter;
                    self.save_config();
                }
                let core = Arc::clone(&self.core);
                let paths = vec![path.to_string_lossy().to_string()];
                let add_task = Task::perform(
                    converter::add_converter_files(core, paths),
                    |res| Message::ConverterFilesAdded {
                        from_picker: false,
                        res,
                    },
                );
                if self.engines.is_empty() && !self.engines_loading {
                    self.engines_loading = true;
                    self.engines_seq = self.engines_seq.wrapping_add(1);
                    let seq = self.engines_seq;
                    let core = Arc::clone(&self.core);
                    Task::batch([
                        add_task,
                        Task::perform(
                            converter::detect_engines_and_sync(core),
                            move |res| Message::EnginesDetected { seq, res },
                        ),
                    ])
                } else {
                    add_task
                }
            }
            Message::Core(ev) => match ev {
                CoreEvent::DownloadUpdated(item) => {
                    let exists = hustfy_lib::state::lock_unpoison(&self.core.downloads)
                        .iter()
                        .any(|d| d.id == item.id);
                    if !exists {
                        return Task::none();
                    }
                    let prev_status = self
                        .downloads
                        .iter()
                        .find(|d| d.id == item.id)
                        .map(|d| d.status.clone());
                    let just_done = prev_status.as_deref() != Some("done") && item.status == "done";
                    let done_title = item.title.clone();
                    if item.status == "done" && !item.file_path.is_empty() {
                        self.missing_paths.remove(&item.file_path);
                        self.missing_check_seq = self.missing_check_seq.wrapping_add(1);
                    }
                    self.upsert_download(item);
                    if just_done
                        && !self.exiting
                        && self.main_window.is_none()
                        && !self
                            .downloads
                            .iter()
                            .any(|d| matches!(d.status.as_str(), "active" | "queued"))
                    {
                        notify::show_background_toast(
                            self.lang.pick("Hustfy · Download complete", "Hustfy · Đã tải xong"),
                            &done_title,
                        );
                    }
                    Task::none()
                }
                CoreEvent::ConverterUpdated(job) => {
                    let exists = hustfy_lib::state::lock_unpoison(&self.core.converter_jobs)
                        .iter()
                        .any(|j| j.id == job.id);
                    if !exists {
                        return Task::none();
                    }
                    let prev_status = self
                        .jobs
                        .iter()
                        .find(|j| j.id == job.id)
                        .map(|j| j.status.clone());
                    let just_done = prev_status.as_deref() == Some("converting") && job.status == "done";
                    let done_name = job.name.clone();
                    if job.status == "done" && !job.output_path.is_empty() {
                        self.missing_paths.remove(&job.output_path);
                        self.missing_check_seq = self.missing_check_seq.wrapping_add(1);
                    }
                    self.upsert_job(job);
                    if just_done
                        && !self.exiting
                        && self.main_window.is_none()
                        && !self
                            .jobs
                            .iter()
                            .any(|j| matches!(j.status.as_str(), "converting" | "queued"))
                    {
                        notify::show_background_toast(
                            self.lang.pick("Hustfy · Conversion complete", "Hustfy · Đã chuyển đổi xong"),
                            &done_name,
                        );
                    }
                    Task::none()
                }
                CoreEvent::UpdateProgress(pct) => {
                    if self.update_installing.is_some() {
                        self.update_installing = Some(pct);
                    }
                    Task::none()
                }
                CoreEvent::ToolInstallProgress {
                    name,
                    progress,
                    stage,
                } => {
                    if matches!(
                        name.as_str(),
                        "Remove Background"
                            | "Remove Background HQ"
                            | "Repair Remove Background"
                            | "Upscale AI"
                    ) {
                        if progress < 0.0 && (stage == "Done" || stage.is_empty() || stage == "Cancelled") {
                            self.settings_ai_installing = None;
                        } else {
                            self.settings_ai_installing = Some((name.clone(), progress, stage.clone()));
                        }
                        self.image_ws
                            .on_tool_install_progress(name, progress, stage);
                    } else if self.installing_tool.as_deref() == Some(name.as_str())
                        && self.tool_install_stage != "Cancelling..."
                    {
                        self.tool_install_progress = progress;
                        self.tool_install_stage = stage;
                    }
                    Task::none()
                }
                CoreEvent::ImageBatchProgress {
                    session,
                    done,
                    total,
                    current,
                } => {
                    self.image_ws
                        .on_batch_progress(session, done, total, current);
                    Task::none()
                }
                CoreEvent::VideoExportProgress {
                    session,
                    pct,
                    stage,
                } => {
                    self.video_ws.on_export_progress(session, pct, stage);
                    Task::none()
                }
                CoreEvent::TrayShowWindow => {
                    if self.exiting {
                        return Task::none();
                    }
                    if let Some(id) = self.main_window {
                        window::minimize(id, false).chain(window::gain_focus(id))
                    } else {
                        let (id, open_task) =
                            open_main_window(self.win_width, self.win_height, self.window_maximized);
                        self.main_window = Some(id);
                        open_task
                    }
                }
                CoreEvent::TrayQuit => self.begin_graceful_exit(),
            },

            Message::SelectRoute(route) => {
                if self.signin_active {
                    return Task::none();
                }
                if route == Route::Settings {
                    return self.update(Message::OpenSettings);
                }
                if self.route == Route::Image && route != Route::Image {
                    self.image_ws.release_memory();
                }
                if self.route == Route::Video && route != Route::Video {
                    self.video_ws.release_memory();
                }
                self.route = route;
                self.last_workspace_route = route;
                self.reset_confirm_active = false;
                self.uninstall_confirm_tool = None;
                self.save_config();
                let missing_task = self.refresh_missing_files_task();
                if route == Route::Video {
                    self.video_ws.refresh_ffmpeg_ready();
                }
                if route == Route::Image && self.image_ws.has_active_tool() {
                    return Task::batch([
                        missing_task,
                        self.image_ws.reload_active_previews().map(Message::Image),
                    ]);
                }
                if route == Route::Converter {
                    self.engines_seq = self.engines_seq.wrapping_add(1);
                    let seq = self.engines_seq;
                    let core = Arc::clone(&self.core);
                    return Task::batch([
                        missing_task,
                        Task::perform(
                            converter::detect_engines_and_sync(core),
                            move |res| Message::EnginesDetected { seq, res },
                        ),
                    ]);
                }
                missing_task
            }
            Message::WindowFocused => {
                if self.theme_mode == "system" {
                    self.dark = hustfy_lib::state::system_prefers_dark();
                }
                self.refresh_missing_files_task()
            }
            Message::MissingFilesChecked { seq, set } => {
                if seq == self.missing_check_seq {
                    self.missing_paths = set.clone();
                    self.image_ws.set_missing_paths(set);
                }
                Task::none()
            }
            Message::CtrlZPressed => {
                if !self.signin_active && self.route == Route::Image {
                    return self.image_ws.handle_undo().map(Message::Image);
                }
                if !self.signin_active && self.route == Route::Video {
                    return self.video_ws.shortcut_undo().map(Message::Video);
                }
                Task::none()
            }
            Message::CtrlYPressed => {
                if !self.signin_active && self.route == Route::Video {
                    return self.video_ws.shortcut_redo().map(Message::Video);
                }
                Task::none()
            }
            Message::VideoKeySetIn => {
                if !self.signin_active && self.route == Route::Video {
                    return self.video_ws.shortcut_set_in().map(Message::Video);
                }
                Task::none()
            }
            Message::VideoKeySetOut => {
                if !self.signin_active && self.route == Route::Video {
                    return self.video_ws.shortcut_set_out().map(Message::Video);
                }
                Task::none()
            }
            Message::CtrlVPressed => {
                if !self.signin_active && self.route == Route::Downloads {
                    return self.update(Message::PasteDownloadUrl);
                }
                if !self.signin_active
                    && self.route == Route::Image
                    && self.image_ws.accepts_ctrl_v_image()
                    && hustfy_lib::image_tools::clipboard_has_image()
                {
                    return self.image_ws.handle_paste_image().map(Message::Image);
                }
                Task::none()
            }
            Message::CtrlKPressed => {
                if !self.signin_active && self.route == Route::Downloads {
                    return operation::focus(iced::widget::Id::new("dm-url-input"));
                }
                if !self.signin_active
                    && self.route == Route::Image
                    && !self.image_ws.has_active_tool()
                {
                    return operation::focus(ImageWorkspace::search_input_id());
                }
                Task::none()
            }
            Message::CtrlRunPressed => {
                if !self.signin_active
                    && self.route == Route::Downloads
                    && !self.dl_url.trim().is_empty()
                {
                    return self.update(Message::SubmitDownloadUrl);
                }
                if !self.signin_active && self.route == Route::Image {
                    return self.image_ws.handle_run_shortcut().map(Message::Image);
                }
                if !self.signin_active && self.route == Route::Video {
                    return self.video_ws.shortcut_save().map(Message::Video);
                }
                Task::none()
            }
            Message::CtrlShiftCPressed => {
                if !self.signin_active && self.route == Route::Image {
                    return self.image_ws.handle_copy_shortcut().map(Message::Image);
                }
                Task::none()
            }
            Message::OpenSettings => {
                if self.signin_active {
                    return Task::none();
                }
                if self.route == Route::Settings {
                    self.uninstall_confirm_tool = None;
                    return self.update(Message::SelectRoute(self.last_workspace_route));
                }
                if self.route == Route::Image {
                    self.image_ws.release_memory();
                }
                if self.route == Route::Video {
                    self.video_ws.release_memory();
                }
                self.route = Route::Settings;
                self.temp_cleared_bytes = None;
                self.settings_tool_note = None;
                self.reset_confirm_active = false;
                self.uninstall_confirm_tool = None;
                self.start_with_windows = tray::is_start_with_windows_enabled();
                Task::batch([
                    self.load_settings_sizes_task(),
                    self.load_temp_size_task(),
                    self.load_signed_in_sites_task(),
                ])
            }
            Message::SelectSettingsTab(tab) => {
                self.settings_tab = tab;
                self.reset_confirm_active = false;
                self.uninstall_confirm_tool = None;
                self.settings_tool_note = None;
                match tab {
                    SettingsTab::Preferences => self.load_signed_in_sites_task(),
                    SettingsTab::System => self.load_temp_size_task(),
                    SettingsTab::Updates => self.load_settings_sizes_task(),
                }
            }
            Message::ThemeModeChanged(label) => {
                let mode = match label.as_str() {
                    "System" | "Theo hệ thống" | "Theo máy" => "system",
                    "Light" | "Sáng" => "light",
                    _ => "dark",
                };
                self.theme_mode = mode.into();
                self.dark = hustfy_lib::state::resolve_is_dark(&self.theme_mode);
                self.save_config();
                Task::none()
            }
            Message::LanguageChanged(label) => {
                self.lang = if label == "Tiếng Việt" || label.eq_ignore_ascii_case("vi") {
                    Lang::Vi
                } else {
                    Lang::En
                };
                tray::set_tray_language(self.lang == Lang::Vi);
                self.save_config();
                Task::none()
            }
            Message::SettingsSizesLoaded(sizes) => {
                self.settings_sizes = sizes;
                Task::none()
            }
            Message::TempSizeLoaded(bytes, missing) => {
                self.temp_size_bytes = Some(bytes);
                self.download_dir_missing = missing;
                Task::none()
            }
            Message::DismissSettingsToolNote => {
                self.settings_tool_note = None;
                Task::none()
            }
            Message::ClearTempFiles => {
                if self.temp_clearing {
                    return Task::none();
                }
                self.temp_clearing = true;
                self.temp_cleared_bytes = None;
                let protected_clips: std::collections::HashSet<PathBuf> = self
                    .image_ws
                    .active_pasted_temp_paths()
                    .into_iter()
                    .collect();
                let any_conv_busy = converter::active_worker_count() > 0
                    || converter::is_tool_install_active();
                let any_dl_busy = downloader::active_worker_count() > 0;
                let any_img_busy = self.image_ws.is_busy()
                    || crate::image_ui::active_image_worker_count() > 0;
                let any_vid_busy = self.video_ws.is_busy();
                let update_active = updater::is_update_download_active();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let temp_root = std::env::temp_dir();
                            let mut freed = 0u64;
                            if let Ok(entries) = std::fs::read_dir(&temp_root) {
                                for entry in entries.flatten() {
                                    let name = entry.file_name();
                                    let name_s = name.to_string_lossy();
                                    if !name_s.starts_with("hustfy-") {
                                        continue;
                                    }
                                    if update_active && name_s.starts_with("hustfy-update-") {
                                        continue;
                                    }
                                    if any_conv_busy
                                        && (name_s.starts_with("hustfy-lo-")
                                            || name_s.starts_with("hustfy-svg-")
                                            || name_s.starts_with("hustfy-ico-")
                                            || name_s.starts_with("hustfy-heic-")
                                            || name_s.starts_with("hustfy-arch-"))
                                    {
                                        continue;
                                    }
                                    if any_dl_busy && name_s.starts_with("hustfy-ugoira-") {
                                        continue;
                                    }
                                    if any_img_busy
                                        && (name_s.starts_with("hustfy-up-")
                                            || name_s.starts_with("hustfy-img-")
                                            || name_s.starts_with("hustfy-webp-")
                                            || name_s.starts_with("hustfy-kb-")
                                            || name_s.starts_with("hustfy-est-")
                                            || name_s.starts_with("hustfy-pdfpage-")
                                            || name_s.starts_with("hustfy-gifseq-")
                                            || name_s.starts_with("hustfy-ocr-"))
                                    {
                                        continue;
                                    }
                                    if any_vid_busy
                                        && (name_s.starts_with("hustfy-video-")
                                            || name_s.starts_with("hustfy-txt-")
                                            || name_s.starts_with("hustfy-stab-")
                                            || name_s.starts_with("hustfy-seg-"))
                                    {
                                        continue;
                                    }
                                    let p = entry.path();
                                    if protected_clips.contains(&p) {
                                        continue;
                                    }
                                    let Ok(ft) = entry.file_type() else {
                                        continue;
                                    };
                                    if ft.is_symlink() {
                                        continue;
                                    }
                                    if ft.is_dir() {
                                        let sz = Self::compute_dir_size_bytes(&p);
                                        if std::fs::remove_dir_all(&p).is_ok() {
                                            freed = freed.saturating_add(sz);
                                        }
                                    } else {
                                        let sz = entry.metadata().map(|m| m.len()).unwrap_or(0);
                                        if std::fs::remove_file(&p).is_ok() {
                                            freed = freed.saturating_add(sz);
                                        }
                                    }
                                }
                            }
                            freed
                        })
                        .await
                        .unwrap_or(0)
                    },
                    Message::TempFilesCleared,
                )
            }
            Message::TempFilesCleared(freed) => {
                self.temp_clearing = false;
                self.temp_cleared_bytes = Some(freed);
                self.load_temp_size_task()
            }
            Message::RequestResetSettings => {
                self.reset_confirm_active = true;
                Task::none()
            }
            Message::CancelResetSettings => {
                self.reset_confirm_active = false;
                Task::none()
            }
            Message::ConfirmResetSettings => {
                self.reset_confirm_active = false;
                self.theme_mode = "system".into();
                self.dark = hustfy_lib::state::resolve_is_dark(&self.theme_mode);
                self.lang = Lang::En;
                self.download_dir = hustfy_lib::state::AppConfig::default_download_dir();
                self.close_to_tray = true;
                self.dl_threads = 0;
                self.dl_max_concurrent = 3;
                self.dl_speed_limit_kbs = 0;
                self.dl_embed_metadata = true;
                self.dl_embed_subs = false;
                self.dl_last_media_format.clear();
                self.dl_last_media_quality.clear();
                self.conv_preset = "lossless".into();
                self.conv_max_concurrent = 2;
                self.conv_hw_accel = true;
                if !Self::is_dev_build() {
                    let _ = tray::set_start_with_windows(true);
                }
                self.start_with_windows = tray::is_start_with_windows_enabled();
                tray::set_tray_language(false);
                downloader::set_dl_speed_limit_kbs(0);
                converter::sync_converter_settings("lossless", true);
                self.save_config();
                downloader::pump_download_queue(&self.core);
                converter::pump_converter_queue(&self.core);
                self.settings_tool_note = Some((
                    self.lang
                        .pick("Settings restored to defaults.", "Đã khôi phục cài đặt gốc.")
                        .to_string(),
                    false,
                ));
                self.load_temp_size_task()
            }
            Message::ToggleStartWithWindows(enabled) => {
                if Self::is_dev_build() {
                    return Task::none();
                }
                match tray::set_start_with_windows(enabled) {
                    Ok(()) => self.start_with_windows = enabled,
                    Err(e) => {
                        self.settings_tool_note = Some((e, true));
                    }
                }
                Task::none()
            }
            Message::ToggleCloseToTray(enabled) => {
                self.close_to_tray = enabled;
                self.save_config();
                Task::none()
            }
            Message::DlMaxConcurrentChanged(n) => {
                let prev = self.dl_max_concurrent;
                self.dl_max_concurrent = n.clamp(1, 6);
                self.save_config();
                if self.dl_max_concurrent > prev {
                    downloader::pump_download_queue(&self.core);
                }
                Task::none()
            }
            Message::DlSpeedLimitChanged(label) => {
                let kbs = match label.as_str() {
                    "1 MB/s" => 1024,
                    "5 MB/s" => 5 * 1024,
                    "10 MB/s" => 10 * 1024,
                    "25 MB/s" => 25 * 1024,
                    _ => 0,
                };
                self.dl_speed_limit_kbs = kbs;
                downloader::set_dl_speed_limit_kbs(kbs);
                self.save_config();
                Task::none()
            }
            Message::ToggleDlEmbedMetadata(enabled) => {
                self.dl_embed_metadata = enabled;
                self.save_config();
                Task::none()
            }
            Message::ToggleDlEmbedSubs(enabled) => {
                self.dl_embed_subs = enabled;
                self.save_config();
                Task::none()
            }
            Message::ConvPresetChanged(preset) => {
                let norm = match preset.as_str() {
                    "Balanced" | "Cân bằng" | "balanced" => "balanced",
                    "Small" | "Nhỏ gọn" | "small" => "small",
                    _ => "lossless",
                };
                self.conv_preset = norm.to_string();
                converter::sync_converter_settings(&self.conv_preset, self.conv_hw_accel);
                self.save_config();
                Task::none()
            }
            Message::ConvMaxConcurrentChanged(n) => {
                let prev = self.conv_max_concurrent;
                self.conv_max_concurrent = n.clamp(1, 4);
                self.save_config();
                if self.conv_max_concurrent > prev {
                    converter::pump_converter_queue(&self.core);
                }
                Task::none()
            }
            Message::ToggleConvHwAccel(enabled) => {
                self.conv_hw_accel = enabled;
                converter::sync_converter_settings(&self.conv_preset, self.conv_hw_accel);
                self.save_config();
                Task::none()
            }
            Message::SettingsInstallAi(which) => {
                if self.tool_uninstall_busy
                    || self.image_ws.is_busy()
                    || self.video_ws.is_busy()
            || hustfy_lib::video_tools::active_export_count() > 0
                    || self.image_ws.is_installing_ai()
                {
                    return Task::none();
                }
                self.settings_tool_note = None;
                self.settings_ai_installing = Some((which.clone(), -1.0, "Preparing...".into()));
                self
                    .image_ws
                    .update(ImageMessage::InstallAiModel(which))
                    .map(Message::Image)
            }
            Message::RequestUninstallTool(name) => {
                self.uninstall_confirm_tool = Some(name);
                Task::none()
            }
            Message::CancelUninstallTool => {
                self.uninstall_confirm_tool = None;
                Task::none()
            }
            Message::SettingsUninstallTool(name) => {
                self.uninstall_confirm_tool = None;
                if self.tool_uninstall_busy
                    || self.installing_tool.is_some()
                    || self.image_ws.is_installing_ai()
                    || self.image_ws.is_busy()
            || self.video_ws.is_busy()
            || hustfy_lib::video_tools::active_export_count() > 0
                {
                    return Task::none();
                }
                if name == "FFmpeg" {
                    let dl_busy = self
                        .downloads
                        .iter()
                        .any(|d| matches!(d.status.as_str(), "active" | "queued"));
                    let conv_busy = self
                        .jobs
                        .iter()
                        .any(|j| matches!(j.status.as_str(), "converting" | "queued"));
                    let vid_busy = self.video_ws.is_busy() || self.video_ws.is_playing();
                    if dl_busy || conv_busy || vid_busy {
                        self.settings_tool_note = Some((
                            self.lang
                                .pick(
                                    "Wait for active downloads or conversions before uninstalling FFmpeg.",
                                    "Hãy chờ tải xuống hoặc chuyển đổi hoàn tất trước khi gỡ FFmpeg.",
                                )
                                .to_string(),
                            true,
                        ));
                        return Task::none();
                    }
                } else if name == "LibreOffice"
                    && self
                        .jobs
                        .iter()
                        .any(|j| matches!(j.status.as_str(), "converting" | "queued"))
                {
                    self.settings_tool_note = Some((
                        self.lang
                            .pick(
                                "Wait for active conversions before uninstalling LibreOffice.",
                                "Hãy chờ chuyển đổi hoàn tất trước khi gỡ LibreOffice.",
                            )
                            .to_string(),
                        true,
                    ));
                    return Task::none();
                }
                self.tool_uninstall_busy = true;
                self.settings_tool_note = None;
                let data_dir = self.core.app_data_dir.clone();
                let name_cb = name.clone();
                Task::perform(
                    async move {
                        let res = tokio::task::spawn_blocking(move || match name.as_str() {
                            "Remove BG AI" => {
                                hustfy_lib::image_tools::ai_ocr::uninstall_ai_rembg(&data_dir)
                            }
                            "Upscale AI" => {
                                hustfy_lib::image_tools::ai_ocr::uninstall_ai_upscale(&data_dir)
                            }
                            "FFmpeg" | "LibreOffice" => {
                                converter::uninstall_tool_local(&data_dir, &name)
                            }
                            _ => Err(format!("Cannot uninstall {}", name)),
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        (name_cb, res)
                    },
                    |(name, res)| Message::SettingsToolUninstalled { name, res },
                )
            }
            Message::SettingsToolUninstalled { name, res } => {
                self.tool_uninstall_busy = false;
                self.settings_tool_note = match res {
                    Ok(msg) => {
                        let note = if msg.to_ascii_lowercase().contains("restart") {
                            match self.lang {
                                Lang::Vi => format!(
                                    "Đã gỡ {}. Tệp đang dùng sẽ được dọn khi khởi động lại.",
                                    name
                                ),
                                Lang::En => format!(
                                    "Uninstalled {}. Active library will clear after restart.",
                                    name
                                ),
                            }
                        } else {
                            match self.lang {
                                Lang::Vi => format!("Đã gỡ {}.", name),
                                Lang::En => format!("Uninstalled {}.", name),
                            }
                        };
                        Some((note, false))
                    }
                    Err(e) => Some((hustfy_lib::i18n::friendly_error(self.lang, &e), true)),
                };
                self.image_ws.refresh_ai_ready();
                self.video_ws.refresh_ffmpeg_ready();
                self.engines_seq = self.engines_seq.wrapping_add(1);
                let seq = self.engines_seq;
                let core = Arc::clone(&self.core);
                Task::batch([
                    Task::perform(
                        converter::detect_engines_and_sync(core),
                        move |res| Message::EnginesDetected { seq, res },
                    ),
                    self.load_settings_sizes_task(),
                ])
            }
            Message::HandoffToConverter(path) => {
                let p = std::path::Path::new(&path);
                if !p.exists() {
                    self.missing_paths.insert(path);
                    return Task::none();
                }
                if !p.is_file() {
                    return Task::none();
                }
                if self.route == Route::Image {
                    self.image_ws.release_memory();
                } else if self.route == Route::Video {
                    self.video_ws.release_memory();
                }
                self.route = Route::Converter;
                self.last_workspace_route = Route::Converter;
                self.save_config();
                let core = Arc::clone(&self.core);
                let mut tasks = vec![Task::perform(
                    converter::add_converter_files(core, vec![path]),
                    |res| Message::ConverterFilesAdded {
                        from_picker: false,
                        res,
                    },
                )];
                if self.engines.is_empty() && !self.engines_loading {
                    self.engines_loading = true;
                    self.engines_seq = self.engines_seq.wrapping_add(1);
                    let seq = self.engines_seq;
                    let core = Arc::clone(&self.core);
                    tasks.push(Task::perform(
                        converter::detect_engines_and_sync(core),
                        move |res| Message::EnginesDetected { seq, res },
                    ));
                }
                Task::batch(tasks)
            }
            Message::HandoffToImage(path) => {
                let p = PathBuf::from(&path);
                if !p.is_file() {
                    self.missing_paths.insert(path);
                    return Task::none();
                }
                if self.route == Route::Video {
                    self.video_ws.release_memory();
                }
                self.route = Route::Image;
                self.last_workspace_route = Route::Image;
                self.save_config();
                self.image_ws.open_with_files(vec![p]).map(Message::Image)
            }
            Message::EscapePressed => {
                self.image_ws.set_peek_original(false);
                if self.signin_active {
                    return self.update(Message::CancelSignIn);
                }
                if self.dl_inspecting || self.dl_multi_queueing {
                    return self.update(Message::CancelDownloadInspect);
                }
                if self.reset_confirm_active {
                    self.reset_confirm_active = false;
                    return Task::none();
                }
                if self.update_confirm_active {
                    self.update_confirm_active = false;
                    return Task::none();
                }
                if self.uninstall_confirm_tool.is_some() {
                    self.uninstall_confirm_tool = None;
                    return Task::none();
                }
                if self.route == Route::Settings {
                    return self.update(Message::SelectRoute(self.last_workspace_route));
                }
                if self.route == Route::Image
                    && self.image_ws.has_active_tool()
                    && !self.image_ws.is_busy()
                    && !self.image_ws.is_installing_ai()
                {
                    return self.image_ws.update(ImageMessage::BackToHub).map(Message::Image);
                }
                if self.route == Route::Downloads {
                    if self.dl_inspecting {
                        self.dl_inspect_seq = self.dl_inspect_seq.wrapping_add(1);
                        self.dl_inspecting = false;
                        return Task::none();
                    }
                    if self.dl_preview.is_some() && !self.dl_starting {
                        self.clear_download_preview();
                        self.dl_error = None;
                        self.dl_error_url = None;
                    } else if self.dl_error.is_some() && !self.dl_starting {
                        self.dl_error = None;
                        self.dl_error_url = None;
                    }
                } else if self.route == Route::Converter {
                    self.conv_error = None;
                    self.conv_drop_note = None;
                }
                Task::none()
            }
            Message::DismissDlError => {
                self.dl_error = None;
                self.dl_error_url = None;
                Task::none()
            }
            Message::DismissConvError => {
                self.conv_error = None;
                Task::none()
            }
            Message::Noop => Task::none(),

            // Downloads (2-step)
            Message::DownloadUrlChanged(val) => {
                if self.signin_active || self.dl_starting || self.dl_multi_queueing {
                    return Task::none();
                }
                if val != self.dl_url {
                    if self.dl_inspecting {
                        self.dl_inspect_seq = self.dl_inspect_seq.wrapping_add(1);
                        self.dl_inspecting = false;
                    }
                    if self.dl_preview.is_some() {
                        let cur_norm = downloader::normalize_download_url(&val).ok();
                        let matches_prev = self
                            .dl_preview
                            .as_ref()
                            .is_some_and(|p| cur_norm.as_deref() == Some(p.url.as_str()))
                            || (!self.dl_preview_input_url.is_empty()
                                && cur_norm.as_deref() == Some(self.dl_preview_input_url.as_str()));
                        if !matches_prev {
                            self.clear_download_preview();
                        }
                    }
                }
                self.dl_url = val;
                Task::none()
            }
            Message::PasteDownloadUrl => {
                if self.signin_active || self.dl_starting || self.dl_multi_queueing {
                    return Task::none();
                }
                clipboard::read().map(Message::DownloadUrlPasted)
            }
            Message::DownloadUrlPasted(opt) => {
                if self.signin_active || self.dl_starting || self.dl_multi_queueing {
                    return Task::none();
                }
                if let Some(raw) = opt {
                    let multi = downloader::extract_all_url_tokens(&raw);
                    if multi.len() >= 2 {
                        if self.dl_inspecting {
                            self.dl_inspect_seq = self.dl_inspect_seq.wrapping_add(1);
                            self.dl_inspecting = false;
                        }
                        self.dl_url = multi.join(" ");
                        self.clear_download_preview();
                        self.dl_error = None;
                        self.dl_error_url = None;
                        return Task::none();
                    }
                    let txt = downloader::extract_first_url_token(&raw);
                    if !txt.is_empty() {
                        if self.dl_inspecting {
                            self.dl_inspect_seq = self.dl_inspect_seq.wrapping_add(1);
                            self.dl_inspecting = false;
                        }
                        self.dl_url = txt;
                        return self.update(Message::InspectDownloadUrl);
                    }
                }
                Task::none()
            }
            Message::CancelDownloadInspect => {
                if let Some(tx) = self.dl_inspect_cancel.take() {
                    let _ = tx.send(true);
                }
                self.dl_inspect_seq = self.dl_inspect_seq.wrapping_add(1);
                self.dl_inspecting = false;
                self.dl_multi_queueing = false;
                Task::none()
            }
            Message::QueueMultiUrls => {
                if self.signin_active || self.dl_multi_queueing {
                    return Task::none();
                }
                let urls = downloader::extract_all_url_tokens(&self.dl_url);
                if urls.len() < 2 {
                    return self.update(Message::InspectDownloadUrl);
                }
                self.dl_multi_queueing = true;
                self.dl_multi_queue_input = self.dl_url.clone();
                self.dl_inspect_seq = self.dl_inspect_seq.wrapping_add(1);
                let seq = self.dl_inspect_seq;
                self.dl_error = None;
                self.dl_error_url = None;
                self.clear_download_preview();
                let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
                self.dl_inspect_cancel = Some(cancel_tx);
                let threads = self.dl_threads;
                let pref_fmt = self.dl_last_media_format.clone();
                let pref_q = self.dl_last_media_quality.clone();
                let core = Arc::clone(&self.core);
                Task::perform(
                    async move {
                        let mut ok_count = 0usize;
                        let mut err_count = 0usize;
                        for url in urls {
                            if *cancel_rx.borrow() {
                                break;
                            }
                            match downloader::inspect_download_url_cancel(
                                Arc::clone(&core),
                                url,
                                cancel_rx.clone(),
                            )
                            .await
                            {
                                Ok(preview) => {
                                    let prim_opts = downloader::primary_options_for_preview(&preview.kind);
                                    let prim = if !pref_fmt.is_empty() && prim_opts.iter().any(|o| o.eq_ignore_ascii_case(&pref_fmt)) {
                                        prim_opts.into_iter().find(|o| o.eq_ignore_ascii_case(&pref_fmt)).unwrap()
                                    } else {
                                        prim_opts.into_iter().next().unwrap_or_else(|| "Direct HTTP".into())
                                    };
                                    let out_opts = downloader::output_options_for_preview(&preview.kind, &prim);
                                    let out = if !pref_q.is_empty() {
                                        downloader::match_quality_pref(&out_opts, &pref_q)
                                            .or_else(|| out_opts.into_iter().next())
                                            .unwrap_or_default()
                                    } else {
                                        out_opts.into_iter().next().unwrap_or_default()
                                    };
                                    let fmt = downloader::compose_preview_format(&preview.kind, &prim, &out);
                                    let pl = downloader::is_pure_playlist_url(&preview.url);
                                    if downloader::start_download_from_preview(
                                        Arc::clone(&core),
                                        preview,
                                        fmt,
                                        pl,
                                        threads,
                                    )
                                    .await
                                    .is_ok()
                                    {
                                        ok_count += 1;
                                    } else {
                                        err_count += 1;
                                    }
                                }
                                Err(e) if e == "Cancelled" => break,
                                Err(_) => err_count += 1,
                            }
                        }
                        (ok_count, err_count)
                    },
                    move |(ok, err)| Message::MultiUrlsQueued(seq, ok, err),
                )
            }
            Message::MultiUrlsQueued(seq, ok, err) => {
                if seq != self.dl_inspect_seq {
                    return Task::none();
                }
                self.dl_multi_queueing = false;
                self.dl_inspect_cancel = None;
                if ok > 0 && self.dl_url == self.dl_multi_queue_input {
                    self.dl_url.clear();
                }
                self.dl_multi_queue_input.clear();
                if err > 0 {
                    self.dl_error = Some(match self.lang {
                        Lang::Vi => format!("Đã thêm {} liên kết; {} bị bỏ qua hoặc lỗi.", ok, err),
                        Lang::En => format!("Queued {} link(s); {} skipped or failed.", ok, err),
                    });
                }
                Task::none()
            }
            Message::PauseAllDownloads => {
                downloader::pause_all_downloads(&self.core);
                Task::none()
            }
            Message::ResumeAllDownloads => {
                downloader::resume_all_downloads(&self.core);
                Task::none()
            }
            Message::RetryFailedDownloads => {
                downloader::retry_failed_downloads(&self.core);
                Task::none()
            }
            Message::SubmitDownloadUrl => {
                if self.signin_active || self.dl_starting {
                    return Task::none();
                }
                if downloader::extract_all_url_tokens(&self.dl_url).len() >= 2 {
                    return self.update(Message::QueueMultiUrls);
                }
                if let Some(preview) = &self.dl_preview {
                    let cur_norm = downloader::normalize_download_url(&self.dl_url).ok();
                    if cur_norm.as_deref() == Some(preview.url.as_str())
                        || (!self.dl_preview_input_url.is_empty()
                            && cur_norm.as_deref() == Some(self.dl_preview_input_url.as_str()))
                    {
                        return self.update(Message::ConfirmDownload);
                    }
                }
                self.update(Message::InspectDownloadUrl)
            }
            Message::InspectDownloadUrl => {
                if self.signin_active
                    || self.dl_inspecting
                    || self.dl_starting
                {
                    return Task::none();
                }
                let url = downloader::extract_first_url_token(&self.dl_url);
                if url.is_empty() {
                    self.dl_error = Some("Paste a URL first".into());
                    self.dl_error_url = None;
                    return Task::none();
                }
                self.dl_url = url.clone();
                self.dl_inspect_seq = self.dl_inspect_seq.wrapping_add(1);
                let seq = self.dl_inspect_seq;
                let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
                self.dl_inspect_cancel = Some(cancel_tx);
                self.dl_inspecting = true;
                self.dl_error = None;
                self.dl_error_url = None;
                self.clear_download_preview();
                let core = Arc::clone(&self.core);
                Task::perform(
                    async move {
                        let res = downloader::inspect_download_url_cancel(core, url.clone(), cancel_rx).await;
                        (url, res)
                    },
                    move |(url, res)| Message::LinkInspected { seq, url, res },
                )
            }
            Message::LinkInspected { seq, url, res } => {
                if seq != self.dl_inspect_seq {
                    return Task::none();
                }
                self.dl_inspecting = false;
                self.dl_inspect_cancel = None;
                match res {
                    Ok(preview) => {
                        self.dl_error = None;
                        self.dl_error_url = None;
                        self.clear_download_preview();
                        self.dl_playlist = downloader::is_pure_playlist_url(&preview.url);
                        let primary_opts = downloader::primary_options_for_preview(&preview.kind);
                        let is_media = matches!(preview.kind, LinkKind::Media { .. });
                        self.dl_preview_format = if is_media
                            && !self.dl_last_media_format.is_empty()
                            && primary_opts.contains(&self.dl_last_media_format)
                        {
                            self.dl_last_media_format.clone()
                        } else {
                            primary_opts
                                .into_iter()
                                .next()
                                .unwrap_or_else(|| "Direct HTTP".into())
                        };
                        let out_opts = downloader::output_options_for_preview(
                            &preview.kind,
                            &self.dl_preview_format,
                        );
                        self.dl_preview_output = if is_media && !self.dl_last_media_quality.is_empty() {
                            downloader::match_quality_pref(&out_opts, &self.dl_last_media_quality)
                                .unwrap_or_else(|| out_opts.into_iter().next().unwrap_or_default())
                        } else {
                            out_opts.into_iter().next().unwrap_or_default()
                        };
                        self.dl_preview_input_url =
                            downloader::normalize_download_url(&url).unwrap_or(url);
                        let thumb_task = self.spawn_gallery_thumbs(&preview);
                        self.dl_preview = Some(preview);
                        thumb_task
                    }
                    Err(e) => {
                        self.clear_download_preview();
                        self.dl_error = Some(e);
                        self.dl_error_url = Some(url);
                        Task::none()
                    }
                }
            }
            Message::PreviewFormatChanged(fmt) => {
                self.dl_preview_format = fmt;
                let mut remember = false;
                if let Some(ref preview) = self.dl_preview {
                    remember = matches!(preview.kind, LinkKind::Media { .. });
                    let opts = downloader::output_options_for_preview(
                        &preview.kind,
                        &self.dl_preview_format,
                    );
                    if !opts.contains(&self.dl_preview_output) {
                        self.dl_preview_output = downloader::match_quality_pref(
                            &opts,
                            &self.dl_preview_output,
                        )
                        .unwrap_or_else(|| opts.into_iter().next().unwrap_or_default());
                    }
                } else {
                    self.dl_preview_output.clear();
                }
                if remember {
                    self.dl_last_media_format = self.dl_preview_format.clone();
                    self.dl_last_media_quality =
                        downloader::normalize_quality_pref(&self.dl_preview_output);
                    self.save_config();
                }
                Task::none()
            }
            Message::PreviewOutputChanged(out) => {
                self.dl_preview_output = out;
                if matches!(
                    self.dl_preview.as_ref().map(|p| &p.kind),
                    Some(LinkKind::Media { .. })
                ) {
                    self.dl_last_media_format = self.dl_preview_format.clone();
                    self.dl_last_media_quality =
                        downloader::normalize_quality_pref(&self.dl_preview_output);
                    self.save_config();
                }
                Task::none()
            }
            Message::DownloadThreadsChanged(label) => {
                self.dl_threads = label_to_threads(&label);
                self.save_config();
                Task::none()
            }
            Message::TogglePlaylist => {
                self.dl_playlist = !self.dl_playlist;
                Task::none()
            }
            Message::ClearPreview => {
                if self.dl_starting {
                    return Task::none();
                }
                self.clear_download_preview();
                Task::none()
            }
            Message::ConfirmDownload => {
                if self.dl_starting {
                    return Task::none();
                }
                let preview = self.dl_preview.clone();
                let Some(preview) = preview else {
                    return Task::none();
                };
                // Keep FULL original image list & pass skipped indices into gallery_done so resume never duplicates!
                let mut pre_done = Vec::new();
                if let LinkKind::ImageGallery { images, .. } = &preview.kind {
                    if images.len() > 1 {
                        pre_done = (0..images.len())
                            .filter(|idx| self.gallery_tile_skip_for_all(*idx))
                            .collect();
                        if pre_done.len() >= images.len() {
                            return Task::none();
                        }
                    }
                }
                self.dl_starting = true;
                self.dl_error = None;
                self.dl_error_url = None;
                let fmt = downloader::compose_preview_format(
                    &preview.kind,
                    &self.dl_preview_format,
                    &self.dl_preview_output,
                );
                let playlist = self.dl_playlist;
                let threads = self.dl_threads;
                let core = Arc::clone(&self.core);
                Task::perform(
                    downloader::start_download_from_preview_with_skip(
                        core, preview, fmt, playlist, threads, pre_done,
                    ),
                    Message::DownloadStarted,
                )
            }
            Message::DownloadStarted(res) => {
                self.dl_starting = false;
                match res {
                    Ok(item) => {
                        self.dl_url.clear();
                        self.clear_download_preview();
                        self.dl_error = None;
                        self.dl_error_url = None;
                        let exists_in_core = hustfy_lib::state::lock_unpoison(&self.core.downloads)
                            .iter()
                            .any(|d| d.id == item.id);
                        if exists_in_core && !self.downloads.iter().any(|d| d.id == item.id) {
                            self.upsert_download(item);
                        }
                        Task::none()
                    }
                    Err(e) => {
                        self.dl_error = Some(e);
                        Task::none()
                    }
                }
            }
            Message::GalleryThumbLoaded { seq, index, result } => {
                if seq != self.dl_thumb_seq {
                    return Task::none();
                }
                if let Some(slot) = self.dl_gallery_thumbs.get_mut(index) {
                    *slot = match result {
                        Ok((w, h, rgba)) => {
                            GalleryThumbState::Ready(iced_image::Handle::from_rgba(w, h, rgba))
                        }
                        Err(_) => GalleryThumbState::Failed,
                    };
                }
                Task::none()
            }
            Message::DownloadGalleryImage(idx) => {
                if self.dl_starting || self.dl_gallery_starting.contains(&idx) {
                    return Task::none();
                }
                if let Some(dl_id) = self.dl_gallery_started.get(&idx).cloned() {
                    if let Some(existing) = self.downloads.iter().find(|d| d.id == dl_id) {
                        if matches!(existing.status.as_str(), "active" | "queued") {
                            return Task::none();
                        }
                        if matches!(existing.status.as_str(), "paused" | "error")
                            || (existing.status == "done"
                                && !existing.file_path.is_empty()
                                && self.missing_paths.contains(&existing.file_path))
                        {
                            return self.update(Message::ResumeDownload(dl_id));
                        }
                    }
                }
                let Some(preview) = self.dl_preview.as_ref() else {
                    return Task::none();
                };
                let LinkKind::ImageGallery { images, .. } = &preview.kind else {
                    return Task::none();
                };
                let Some(img) = images.get(idx).cloned() else {
                    return Task::none();
                };
                self.dl_gallery_starting.insert(idx);
                let fmt = downloader::compose_preview_format(
                    &preview.kind,
                    &self.dl_preview_format,
                    &self.dl_preview_output,
                );
                let seq = self.dl_preview_seq;
                let core = Arc::clone(&self.core);
                self.dl_error = None;
                self.dl_error_url = None;
                Task::perform(
                    downloader::start_single_gallery_image_download(core, img, fmt),
                    move |res| Message::GalleryImageDownloadStarted {
                        seq,
                        index: idx,
                        res,
                    },
                )
            }
            Message::GalleryImageDownloadStarted { seq, index, res } => {
                if seq == self.dl_preview_seq {
                    self.dl_gallery_starting.remove(&index);
                }
                match res {
                    Ok(item) => {
                        if seq == self.dl_preview_seq {
                            self.dl_gallery_started.insert(index, item.id.clone());
                        }
                        if !item.file_path.is_empty() {
                            self.missing_paths.remove(&item.file_path);
                            self.missing_check_seq = self.missing_check_seq.wrapping_add(1);
                        }
                        let exists_in_core = hustfy_lib::state::lock_unpoison(&self.core.downloads)
                            .iter()
                            .any(|d| d.id == item.id);
                        if exists_in_core && !self.downloads.iter().any(|d| d.id == item.id) {
                            self.upsert_download(item);
                        }
                    }
                    Err(e) => {
                        if seq == self.dl_preview_seq {
                            self.dl_error = Some(e);
                        }
                    }
                }
                Task::none()
            }
            Message::PauseDownload(id) => {
                let _ = downloader::pause_download(&self.core, &id);
                Task::none()
            }
            Message::ResumeDownload(id) => {
                let core = Arc::clone(&self.core);
                Task::perform(downloader::resume_download(core, id), Message::ResumeFinished)
            }
            Message::ResumeFinished(res) => {
                if let Err(e) = res {
                    self.dl_error = Some(e);
                }
                Task::none()
            }
            Message::RemoveDownload(id) => {
                let _ = downloader::remove_download(&self.core, &id);
                self.downloads.retain(|d| d.id != id);
                Task::none()
            }
            Message::CopyDownloadUrl { id, url } => {
                self.copy_seq = self.copy_seq.wrapping_add(1);
                let seq = self.copy_seq;
                self.copied_dl = Some((id, seq));
                Task::batch([
                    clipboard::write(url),
                    Task::perform(
                        async move {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            seq
                        },
                        Message::ClearCopiedBadge,
                    ),
                ])
            }
            Message::ClearCopiedBadge(seq) => {
                if self.copied_dl.as_ref().map(|(_, s)| *s) == Some(seq) {
                    self.copied_dl = None;
                }
                Task::none()
            }
            Message::ClearDoneDownloads => {
                downloader::clear_done_downloads(&self.core);
                let live_ids: HashSet<String> =
                    hustfy_lib::state::lock_unpoison(&self.core.downloads)
                        .iter()
                        .map(|d| d.id.clone())
                        .collect();
                self.downloads.retain(|d| live_ids.contains(&d.id));
                Task::none()
            }
            Message::SetDownloadFilter(f) => {
                self.dl_filter = f;
                Task::none()
            }
            Message::PickDownloadDir => {
                if self.dir_picking {
                    return Task::none();
                }
                self.dir_picking = true;
                let core = Arc::clone(&self.core);
                Task::perform(
                    downloader::pick_download_dir(core),
                    Message::DownloadDirPicked,
                )
            }
            Message::OpenSignIn(target_url) => {
                if self.signin_active || self.cookie_op_busy {
                    return Task::none();
                }
                let trimmed = target_url.trim().to_string();
                self.signin_active = true;
                self.signin_target_url = Some(trimmed.clone());
                self.signin_retry_download_id = None;
                let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
                self.signin_cancel = Some(cancel_tx);
                let core = Arc::clone(&self.core);
                let dark = self.dark;
                let owner_hwnd = self.main_hwnd;
                let lang_code = self.lang.as_str().to_string();
                Task::perform(
                    downloader::launch_signin_window(
                        core, trimmed, dark, owner_hwnd, lang_code, cancel_rx,
                    ),
                    Message::SignInFinished,
                )
            }
            Message::OpenSignInForDownload { id, url } => {
                if self.signin_active || self.cookie_op_busy {
                    return Task::none();
                }
                let trimmed = url.trim().to_string();
                self.signin_active = true;
                self.signin_target_url = Some(trimmed.clone());
                self.signin_retry_download_id = Some(id);
                let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
                self.signin_cancel = Some(cancel_tx);
                let core = Arc::clone(&self.core);
                let dark = self.dark;
                let owner_hwnd = self.main_hwnd;
                let lang_code = self.lang.as_str().to_string();
                Task::perform(
                    downloader::launch_signin_window(
                        core, trimmed, dark, owner_hwnd, lang_code, cancel_rx,
                    ),
                    Message::SignInFinished,
                )
            }
            Message::CancelSignIn => {
                self.signin_retry_download_id = None;
                if let Some(tx) = self.signin_cancel.take() {
                    let _ = tx.send(true);
                }
                Task::none()
            }
            Message::SignInFinished(res) => {
                self.signin_active = false;
                self.signin_cancel = None;
                let signin_url = self.signin_target_url.take();
                let retry_dl_id = self.signin_retry_download_id.take();
                if matches!(res, Ok(downloader::SignInOutcome::Saved { .. })) {
                    downloader::invalidate_preview_cache();
                }
                let make_refresh = |this: &mut Self| {
                    this.cookie_load_seq = this.cookie_load_seq.wrapping_add(1);
                    let seq = this.cookie_load_seq;
                    let core_ck = Arc::clone(&this.core);
                    Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || {
                                downloader::list_signed_in_sites(&core_ck)
                            })
                            .await
                            .unwrap_or_default()
                        },
                        move |sites| Message::SignedInSitesLoaded { seq, sites },
                    )
                };
                match res {
                    Ok(downloader::SignInOutcome::Saved { .. }) => {
                        self.dl_error = None;
                        self.dl_error_url = None;
                        let refresh_sites = make_refresh(self);
                        if let Some(id) = retry_dl_id {
                            let can_retry = self.downloads.iter().any(|d| {
                                d.id == id && matches!(d.status.as_str(), "error" | "cancelled")
                            });
                            if can_retry {
                                return Task::batch([
                                    refresh_sites,
                                    self.update(Message::ResumeDownload(id)),
                                ]);
                            }
                        }
                        let same_url = signin_url.as_deref().is_some_and(|su| {
                            let a = downloader::normalize_download_url(su).ok();
                            let b = downloader::normalize_download_url(&self.dl_url).ok();
                            a.is_some() && a == b
                        });
                        if same_url && self.dl_preview.is_none() && !self.dl_inspecting {
                            return Task::batch([
                                refresh_sites,
                                self.update(Message::InspectDownloadUrl),
                            ]);
                        }
                        refresh_sites
                    }
                    Ok(downloader::SignInOutcome::Closed) => Task::none(),
                    Err(e) => {
                        self.dl_error = Some(e);
                        self.dl_error_url = None;
                        Task::none()
                    }
                }
            }
            Message::SignedInSitesLoaded { seq, sites } => {
                if seq != self.cookie_load_seq {
                    return Task::none();
                }
                self.cookie_op_busy = false;
                self.signed_in_sites = sites;
                Task::none()
            }
            Message::SignOutSite(key) => {
                if self.cookie_op_busy {
                    return Task::none();
                }
                self.cookie_op_busy = true;
                self.cookie_load_seq = self.cookie_load_seq.wrapping_add(1);
                let seq = self.cookie_load_seq;
                let core_ck = Arc::clone(&self.core);
                Task::perform(
                    async move {
                        downloader::invalidate_preview_cache();
                        tokio::task::spawn_blocking(move || downloader::sign_out_site(&core_ck, &key))
                            .await
                            .unwrap_or_default()
                    },
                    move |sites| Message::SignedInSitesLoaded { seq, sites },
                )
            }
            Message::SignOutAllSites => {
                if self.cookie_op_busy {
                    return Task::none();
                }
                self.cookie_op_busy = true;
                self.cookie_load_seq = self.cookie_load_seq.wrapping_add(1);
                let seq = self.cookie_load_seq;
                let core_ck = Arc::clone(&self.core);
                Task::perform(
                    async move {
                        downloader::invalidate_preview_cache();
                        tokio::task::spawn_blocking(move || {
                            downloader::sign_out_session(&core_ck);
                            Vec::new()
                        })
                        .await
                        .unwrap_or_default()
                    },
                    move |sites| Message::SignedInSitesLoaded { seq, sites },
                )
            }
            Message::DownloadDirPicked(res) => {
                self.dir_picking = false;
                match res {
                    Ok(Some(dir)) => {
                        self.download_dir = dir;
                        self.dl_error = None;
                        self.conv_error = None;
                    }
                    Ok(None) => {}
                    Err(e) => match self.route {
                        Route::Converter => self.conv_error = Some(e),
                        Route::Image => self.image_ws.set_error(e),
                        Route::Settings => {
                            self.settings_tool_note =
                                Some((hustfy_lib::i18n::friendly_error(self.lang, &e), true));
                        }
                        Route::Video | Route::Downloads => self.dl_error = Some(e),
                    },
                }
                Task::none()
            }
            Message::OpenFile(path) => {
                if !std::path::Path::new(&path).is_file() {
                    self.missing_paths.insert(path);
                    self.missing_check_seq = self.missing_check_seq.wrapping_add(1);
                    self.image_ws.set_missing_paths(self.missing_paths.clone());
                    return Task::none();
                }
                if let Err(e) = downloader::open_file_default(&path) {
                    match self.route {
                        Route::Converter => self.conv_error = Some(e),
                        Route::Image => self.image_ws.set_error(e),
                        Route::Settings => {
                            self.settings_tool_note =
                                Some((hustfy_lib::i18n::friendly_error(self.lang, &e), true));
                        }
                        Route::Video | Route::Downloads => self.dl_error = Some(e),
                    }
                }
                Task::none()
            }
            Message::OpenPath(path) => {
                if path == self.download_dir {
                    let _ = std::fs::create_dir_all(&path);
                }
                if !std::path::Path::new(&path).exists() {
                    self.missing_paths.insert(path);
                    self.missing_check_seq = self.missing_check_seq.wrapping_add(1);
                    self.image_ws.set_missing_paths(self.missing_paths.clone());
                    return Task::none();
                }
                if let Err(e) = downloader::open_path_in_explorer(&path) {
                    match self.route {
                        Route::Converter => self.conv_error = Some(e),
                        Route::Image => self.image_ws.set_error(e),
                        Route::Settings => {
                            self.settings_tool_note =
                                Some((hustfy_lib::i18n::friendly_error(self.lang, &e), true));
                        }
                        Route::Video | Route::Downloads => self.dl_error = Some(e),
                    }
                }
                Task::none()
            }

            // Shared tools
            Message::EnginesDetected { seq, res } => {
                if seq != self.engines_seq {
                    return Task::none();
                }
                self.engines_loading = false;
                match res {
                    Ok((list, synced_jobs)) => {
                        self.engines = list;
                        for sj in synced_jobs {
                            if let Some(local) = self.jobs.iter_mut().find(|j| j.id == sj.id) {
                                if local.engine == sj.engine {
                                    local.engine_ready = sj.engine_ready;
                                }
                            }
                        }
                        Task::none()
                    }
                    Err(e) => {
                        self.conv_error = Some(e);
                        Task::none()
                    }
                }
            }
            Message::InstallEngine(name) => {
                if self.installing_tool.is_some() || self.tool_uninstall_busy {
                    return Task::none();
                }
                self.settings_tool_note = None;
                let canonical = if name == "Office" {
                    "LibreOffice".to_string()
                } else {
                    name
                };
                if canonical == "FFmpeg" {
                    let dl_busy = self
                        .downloads
                        .iter()
                        .any(|d| matches!(d.status.as_str(), "active" | "queued"));
                    let conv_busy = self
                        .jobs
                        .iter()
                        .any(|j| matches!(j.status.as_str(), "converting" | "queued"));
                    if dl_busy || conv_busy || self.video_ws.is_busy() || self.video_ws.is_playing() {
                        self.settings_tool_note = Some((
                            self.lang
                                .pick(
                                    "Finish active downloads, conversions, or video tasks before updating FFmpeg.",
                                    "Hãy hoàn tất tải xuống, chuyển đổi hoặc xuất video trước khi cập nhật FFmpeg.",
                                )
                                .to_string(),
                            true,
                        ));
                        return Task::none();
                    }
                }
                self.installing_tool = Some(canonical.clone());
                self.tool_install_progress = -1.0;
                self.tool_install_stage = "Preparing...".into();
                self.conv_error = None;
                let cancel = converter::begin_tool_install_token();
                let core = Arc::clone(&self.core);
                Task::perform(
                    converter::install_tool_local(core, canonical, cancel),
                    Message::ToolInstalled,
                )
            }
            Message::CancelToolInstall => {
                converter::cancel_tool_install();
                self.tool_install_progress = -1.0;
                self.tool_install_stage = "Cancelling...".into();
                Task::none()
            }
            Message::ToolInstalled(res) => {
                self.installing_tool = None;
                self.tool_install_progress = 0.0;
                self.tool_install_stage.clear();
                match res {
                    Ok(msg) => {
                        self.settings_tool_note = Some((msg, false));
                    }
                    Err(e) if e != "Cancelled" => {
                        let friendly = hustfy_lib::i18n::friendly_error(self.lang, &e);
                        self.conv_error = Some(friendly.clone());
                        self.settings_tool_note = Some((friendly, true));
                    }
                    Err(_) => {}
                }
                self.video_ws.refresh_ffmpeg_ready();
                self.engines_seq = self.engines_seq.wrapping_add(1);
                let seq = self.engines_seq;
                let core = Arc::clone(&self.core);
                Task::batch([
                    Task::perform(
                        converter::detect_engines_and_sync(core),
                        move |res| Message::EnginesDetected { seq, res },
                    ),
                    self.load_settings_sizes_task(),
                ])
            }

            // Converter
            Message::PickConverterFiles => {
                if self.conv_picking {
                    return Task::none();
                }
                self.conv_picking = true;
                let core = Arc::clone(&self.core);
                Task::perform(
                    converter::pick_converter_files(core),
                    |res| Message::ConverterFilesAdded {
                        from_picker: true,
                        res,
                    },
                )
            }
            Message::ConverterFilesAdded { from_picker, res } => {
                if from_picker {
                    self.conv_picking = false;
                }
                match res {
                    Ok(report) => {
                        if !report.added.is_empty() {
                            self.conv_error = None;
                        }
                        if !from_picker {
                            let in_burst = self
                                .conv_drop_last_at
                                .is_some_and(|t| t.elapsed() < Duration::from_secs(2));
                            if !in_burst {
                                self.conv_drop_dups = 0;
                                self.conv_drop_unsupported = 0;
                                self.conv_drop_cap = false;
                            }
                            self.conv_drop_last_at = Some(std::time::Instant::now());
                            self.conv_drop_dups += report.skipped_duplicates;
                            self.conv_drop_unsupported += report.skipped_unsupported;
                            self.conv_drop_cap |= report.hit_cap;
                        } else {
                            self.conv_drop_dups = report.skipped_duplicates;
                            self.conv_drop_unsupported = report.skipped_unsupported;
                            self.conv_drop_cap = report.hit_cap;
                            self.conv_drop_last_at = None;
                        }
                        let mut notes = Vec::new();
                        if self.conv_drop_dups > 0 {
                            notes.push(format!(
                                "{} duplicate{} skipped",
                                self.conv_drop_dups,
                                if self.conv_drop_dups == 1 { "" } else { "s" }
                            ));
                        }
                        if self.conv_drop_unsupported > 0 {
                            notes.push(format!(
                                "{} unsupported skipped",
                                self.conv_drop_unsupported
                            ));
                        }
                        if self.conv_drop_cap {
                            notes.push(format!("max {} files per batch", converter::MAX_DROP_FILES));
                        }
                        if from_picker || !notes.is_empty() {
                            self.conv_drop_note = (!notes.is_empty()).then(|| notes.join(" · "));
                        }
                        for job in report.added {
                            self.upsert_job(job);
                        }
                        Task::none()
                    }
                    Err(e) => {
                        self.conv_error = Some(e);
                        Task::none()
                    }
                }
            }
            Message::SetConverterTarget { id, target } => {
                let core = Arc::clone(&self.core);
                Task::perform(
                    converter::set_converter_target(core, id, target),
                    Message::ConverterTargetUpdated,
                )
            }
            Message::ConverterTargetUpdated(res) => match res {
                Ok(job) => {
                    let current = hustfy_lib::state::lock_unpoison(&self.core.converter_jobs)
                        .iter()
                        .find(|j| j.id == job.id)
                        .cloned();
                    if let Some(live) = current {
                        self.conv_error = None;
                        self.upsert_job(live);
                    }
                    Task::none()
                }
                Err(e) => {
                    if e != "Job not found" {
                        self.conv_error = Some(e);
                    }
                    Task::none()
                }
            },
            Message::SetAllConverterTargets(target) => {
                let core = Arc::clone(&self.core);
                Task::perform(
                    converter::set_all_converter_targets(core, target),
                    Message::AllConverterTargetsUpdated,
                )
            }
            Message::AllConverterTargetsUpdated(res) => match res {
                Ok(updated) => {
                    let live_map: HashMap<String, ConverterJob> =
                        hustfy_lib::state::lock_unpoison(&self.core.converter_jobs)
                            .iter()
                            .map(|j| (j.id.clone(), j.clone()))
                            .collect();
                    for job in updated {
                        if let Some(live) = live_map.get(&job.id) {
                            self.upsert_job(live.clone());
                        }
                    }
                    self.conv_error = None;
                    Task::none()
                }
                Err(e) => {
                    self.conv_error = Some(e);
                    Task::none()
                }
            },
            Message::StartConvertJob(id) => {
                let core = Arc::clone(&self.core);
                Task::perform(
                    converter::start_convert_job(core, id),
                    Message::ConvertJobStarted,
                )
            }
            Message::ConvertJobStarted(res) => {
                if let Err(e) = res {
                    if e != "Job not found" {
                        self.conv_error = Some(e);
                    }
                }
                Task::none()
            }
            Message::ConvertAllJobs => {
                self.conv_drop_note = None;
                let core = Arc::clone(&self.core);
                Task::perform(
                    converter::convert_all_jobs(core),
                    Message::ConvertAllStarted,
                )
            }
            Message::ConvertAllStarted(res) => {
                if let Err(e) = res {
                    self.conv_error = Some(e);
                }
                Task::none()
            }
            Message::RemoveConverterJob(id) => {
                converter::remove_converter_job(&self.core, &id);
                self.jobs.retain(|j| j.id != id);
                Task::none()
            }
            Message::ClearDoneConverterJobs => {
                self.conv_drop_note = None;
                converter::clear_done_converter_jobs(&self.core);
                let live_ids: HashSet<String> =
                    hustfy_lib::state::lock_unpoison(&self.core.converter_jobs)
                        .iter()
                        .map(|j| j.id.clone())
                        .collect();
                self.jobs.retain(|j| live_ids.contains(&j.id));
                Task::none()
            }
            Message::ClearAllConverterJobs => {
                self.conv_drop_note = None;
                converter::clear_all_converter_jobs(&self.core);
                self.jobs.clear();
                Task::none()
            }
            Message::CancelAllConverterJobs => {
                converter::cancel_all_conversions(&self.core);
                Task::none()
            }
            Message::RetryFailedConverterJobs => {
                let core = Arc::clone(&self.core);
                Task::perform(
                    converter::retry_failed_converter_jobs(core),
                    Message::RetryFailedConverterStarted,
                )
            }
            Message::RetryFailedConverterStarted(res) => {
                if let Err(e) = res {
                    self.conv_error = Some(e);
                }
                Task::none()
            }
            Message::SetConverterJobSvgPreset { id, preset } => {
                let detail = self
                    .jobs
                    .iter()
                    .find(|j| j.id == id)
                    .and_then(|j| j.svg_detail);
                let ico_pack = self
                    .jobs
                    .iter()
                    .find(|j| j.id == id)
                    .is_some_and(|j| j.ico_web_pack);
                if let Some(updated) = converter::set_converter_job_options(
                    &self.core,
                    &id,
                    Some(preset),
                    detail,
                    ico_pack,
                ) {
                    self.upsert_job(updated);
                }
                Task::none()
            }
            Message::SetConverterJobSvgDetail { id, detail } => {
                let preset = self
                    .jobs
                    .iter()
                    .find(|j| j.id == id)
                    .and_then(|j| j.svg_preset.clone());
                let ico_pack = self
                    .jobs
                    .iter()
                    .find(|j| j.id == id)
                    .is_some_and(|j| j.ico_web_pack);
                if let Some(updated) = converter::set_converter_job_options(
                    &self.core,
                    &id,
                    preset,
                    Some(detail),
                    ico_pack,
                ) {
                    self.upsert_job(updated);
                }
                Task::none()
            }
            Message::ToggleConverterJobIcoPack { id, pack } => {
                let preset = self
                    .jobs
                    .iter()
                    .find(|j| j.id == id)
                    .and_then(|j| j.svg_preset.clone());
                let detail = self
                    .jobs
                    .iter()
                    .find(|j| j.id == id)
                    .and_then(|j| j.svg_detail);
                if let Some(updated) = converter::set_converter_job_options(
                    &self.core,
                    &id,
                    preset,
                    detail,
                    pack,
                ) {
                    self.upsert_job(updated);
                }
                Task::none()
            }

            // Image toolkit
            Message::Image(im) => {
                let ai_done = match &im {
                    ImageMessage::AiModelInstalled(res) => Some(res.clone()),
                    _ => None,
                };
                let task = self.image_ws.update(im).map(Message::Image);
                if let Some(res) = ai_done {
                    let was_settings = self.settings_ai_installing.take().is_some();
                    if was_settings {
                        match res {
                            Ok(msg) => {
                                self.settings_tool_note = Some((msg, false));
                            }
                            Err(e) if e == "Cancelled" => {}
                            Err(e) => {
                                self.settings_tool_note = Some((e, true));
                            }
                        }
                        return Task::batch([task, self.load_settings_sizes_task()]);
                    }
                }
                task
            }
            Message::HandoffToVideo(path) => {
                let p = std::path::PathBuf::from(&path);
                if !p.is_file() {
                    self.missing_paths.insert(path);
                    return Task::none();
                }
                if self.route == Route::Image {
                    self.image_ws.release_memory();
                }
                self.uninstall_confirm_tool = None;
                self.route = Route::Video;
                self.last_workspace_route = Route::Video;
                self.save_config();
                self.video_ws.open_with_files(vec![p]).map(Message::Video)
            }
            Message::Video(vm) => self.video_ws.update(vm).map(Message::Video),
            Message::VideoPlaybackTick => {
                self.video_ws.on_playback_tick().map(Message::Video)
            }
            Message::VideoKeyNudge(d) => {
                if !self.signin_active && self.route == Route::Video {
                    return self.video_ws.shortcut_nudge(d).map(Message::Video);
                }
                Task::none()
            }

            // Auto-updater
            Message::StartDeferredUpdateCheck => {
                if self.update_checking
                    || self.update_installing.is_some()
                    || self.update_available.is_some()
                {
                    return Task::none();
                }
                let now = now_epoch_secs();
                if self.last_update_check_epoch > 0
                    && now.saturating_sub(self.last_update_check_epoch) < 6 * 3600
                {
                    return Task::none();
                }
                self.update_checking = true;
                self.update_manual = false;
                let client = self.core.http_client.clone();
                let etag = self.update_etag.clone();
                Task::perform(
                    updater::check_for_update_cached(client, etag),
                    Message::UpdateChecked,
                )
            }
            Message::CheckForUpdate => {
                if self.update_checking || self.update_installing.is_some() {
                    return Task::none();
                }
                self.update_checking = true;
                self.update_manual = true;
                self.update_dismissed_tag = None;
                self.update_confirm_active = false;
                self.update_error = None;
                self.update_flash = None;
                let client = self.core.http_client.clone();
                // Manual checks always bypass cached ETag so dismissed/pending updates reappear cleanly.
                Task::perform(
                    updater::check_for_update_cached(client, None),
                    Message::UpdateChecked,
                )
            }
            Message::UpdateChecked(res) => {
                let manual = self.update_manual;
                self.update_manual = false;
                match res {
                    Ok(chk) => {
                        self.last_update_check_epoch = now_epoch_secs();
                        if let Some(info) = chk.info {
                            // Never cache an ETag while an update is still pending/uninstalled.
                            self.update_etag = None;
                            self.save_config();
                            self.update_checking = false;
                            if manual || self.update_dismissed_tag.as_deref() != Some(info.tag_name.as_str()) {
                                self.update_available = Some(info);
                            }
                            self.update_error = None;
                            self.update_flash = None;
                            Task::none()
                        } else {
                            if chk.etag.is_some() {
                                self.update_etag = chk.etag;
                            }
                            self.save_config();
                            if !chk.not_modified {
                                self.update_available = None;
                            }
                            let core = Arc::clone(&self.core);
                            let yt_etag = if manual { None } else { self.ytdlp_etag.clone() };
                            Task::perform(
                                updater::check_and_update_ytdlp_cached(core, yt_etag),
                                move |yt_res| Message::YtDlpChecked {
                                    res: yt_res,
                                    manual,
                                },
                            )
                        }
                    }
                    Err(e) => {
                        self.update_checking = false;
                        if manual {
                            self.update_error = Some(e);
                        }
                        Task::none()
                    }
                }
            }
            Message::YtDlpChecked { res, manual } => {
                self.update_checking = false;
                let updated = res.as_ref().is_ok_and(|yr| yr.updated_tag.is_some());
                if let Ok(ref yr) = res {
                    if yr.etag.is_some() {
                        self.ytdlp_etag = yr.etag.clone();
                        self.save_config();
                    }
                }
                let mut tasks: Vec<Task<Message>> = Vec::new();
                if updated {
                    tasks.push(self.load_settings_sizes_task());
                }
                if manual {
                    let up_to_date = self.lang.pick("Up to date", "Đang dùng bản mới nhất");
                    let tip = match res {
                        Ok(yr) if yr.updated_tag.is_some() => format!(
                            "{} · v{} (yt-dlp {})",
                            up_to_date,
                            updater::CURRENT_VERSION,
                            yr.updated_tag.unwrap_or_default()
                        ),
                        Err(_) => self
                            .lang
                            .pick(
                                "Hustfy up to date (yt-dlp check failed)",
                                "Hustfy đã mới nhất (lỗi kiểm tra yt-dlp)",
                            )
                            .to_string(),
                        _ => format!("{} · v{}", up_to_date, updater::CURRENT_VERSION),
                    };
                    self.update_flash_seq = self.update_flash_seq.wrapping_add(1);
                    let seq = self.update_flash_seq;
                    self.update_flash = Some((tip, seq));
                    tasks.push(Task::perform(
                        async move {
                            tokio::time::sleep(Duration::from_secs(3)).await;
                            seq
                        },
                        Message::ClearUpdateFlash,
                    ));
                }
                Task::batch(tasks)
            }
            Message::ClearUpdateFlash(seq) => {
                if self.update_flash.as_ref().map(|(_, s)| *s) == Some(seq) {
                    self.update_flash = None;
                }
                Task::none()
            }
            Message::DismissUpdate => {
                if let Some(info) = &self.update_available {
                    self.update_dismissed_tag = Some(info.tag_name.clone());
                }
                self.update_confirm_active = false;
                Task::none()
            }
            Message::DismissUpdateError => {
                self.update_error = None;
                Task::none()
            }
            Message::InstallUpdate => {
                if self.update_installing.is_some() || self.update_available.is_none() {
                    return Task::none();
                }
                if self.has_active_work() {
                    self.update_confirm_active = true;
                    return Task::none();
                }
                self.update(Message::ConfirmInstallUpdate)
            }
            Message::CancelInstallUpdate => {
                self.update_confirm_active = false;
                Task::none()
            }
            Message::ConfirmInstallUpdate => {
                if self.update_installing.is_some() {
                    return Task::none();
                }
                let Some(info) = self.update_available.clone() else {
                    return Task::none();
                };
                self.update_confirm_active = false;
                self.update_installing = Some(0.0);
                self.update_cancelling = false;
                self.update_seq = self.update_seq.wrapping_add(1);
                let seq = self.update_seq;
                self.update_error = None;
                let core = Arc::clone(&self.core);
                let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
                self.update_cancel_tx = Some(cancel_tx.clone());
                Task::perform(
                    updater::download_and_launch_update_with_cancel(core, info, cancel_tx, cancel_rx),
                    move |res| Message::UpdateLaunched { seq, res },
                )
            }
            Message::CancelUpdateDownload => {
                if self.update_installing.is_some() && !self.update_cancelling {
                    self.update_cancelling = true;
                    if let Some(tx) = self.update_cancel_tx.as_ref() {
                        let _ = tx.send(true);
                    }
                    updater::cancel_update_download();
                }
                Task::none()
            }
            Message::CancelConvertJob(id) => {
                converter::cancel_convert_job(&self.core, &id);
                Task::none()
            }
            Message::UpdateLaunched { seq, res } => {
                if seq != self.update_seq {
                    return Task::none();
                }
                self.update_cancel_tx = None;
                self.update_cancelling = false;
                match res {
                    Ok(_) => self.begin_graceful_exit(),
                    Err(e) => {
                        self.update_installing = None;
                        if e != "Cancelled" {
                            self.update_error = Some(e);
                        }
                        Task::none()
                    }
                }
            }
        }
    }

    pub fn view(&self, _id: window::Id) -> Element<'_, Message> {
        let p = theme::palette(self.dark);

        let sidebar = self.view_sidebar(p);
        let divider = container(space::horizontal())
            .width(1)
            .height(Length::Fill)
            .style(theme::divider_style(p));

        let content_w = (self.viewport_width - 232.0 - 1.0 - 52.0).max(320.0);
        let main_content = match self.route {
            Route::Downloads => self.view_downloads(p, content_w),
            Route::Converter => self.view_converter(p, content_w),
            Route::Image => self
                .image_ws
                .view(p, self.dark, content_w, self.drag_hover, self.lang)
                .map(Message::Image),
            Route::Video => self
                .video_ws
                .view(p, self.dark, self.drag_hover, self.lang)
                .map(Message::Video),
            Route::Settings => self.view_settings(p, content_w),
        };

        let body = container(main_content)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(Padding::from([22, 26]))
            .style(theme::content_style(p));

        let base_layout = row![sidebar, divider, body]
            .width(Length::Fill)
            .height(Length::Fill);

        if self.signin_active {
            // Seal background widgets from keyboard/mouse and show a clear centered card.
            let lang = self.lang;
            let blocked_base = Element::from(base_layout).map(|_| Message::Noop);
            let card = container(
                column![
                    row![
                        icons::lock(16.0, p.text),
                        text(lang.pick("Sign-in window open", "Cửa sổ đăng nhập đang mở"))
                            .size(13.5)
                            .color(p.text),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                    text(lang.pick(
                        "Finish signing in inside the popup window, or cancel to return.",
                        "Hoàn tất đăng nhập ở cửa sổ bật lên, hoặc bấm Hủy để quay lại.",
                    ))
                    .size(11.5)
                    .color(p.muted)
                    .align_x(iced::alignment::Horizontal::Center),
                    button(text(lang.pick("Cancel", "Hủy")).size(12.0))
                        .on_press(Message::CancelSignIn)
                        .padding(Padding::from([6, 16]))
                        .style(theme::secondary_btn_style(p)),
                ]
                .spacing(10)
                .align_x(Alignment::Center),
            )
            .padding(20)
            .max_width(360)
            .style(theme::card_style(p));
            let scrim = opaque(
                container(card)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center_x(Length::Fill)
                    .center_y(Length::Fill)
                    .style(theme::modal_scrim_style()),
            );
            stack![blocked_base, scrim]
                .width(Length::Fill)
                .height(Length::Fill)
                .into()
        } else {
            base_layout.into()
        }
    }

    fn view_settings(&self, p: theme::Palette, content_w: f32) -> Element<'_, Message> {
        let lang = self.lang;
        let two_col = content_w >= 720.0;
        let header = row![
            icons::settings(17.0, p.text),
            text(lang.pick("Settings", "Cài đặt")).size(17.0).color(p.text),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let tabs = row![
            button(text(lang.pick("System", "Hệ thống")).size(12.0))
                .on_press(Message::SelectSettingsTab(SettingsTab::System))
                .padding(Padding::from([6, 14]))
                .style(theme::filter_btn_style(
                    p,
                    self.settings_tab == SettingsTab::System,
                )),
            button(text(lang.pick("Preferences", "Tùy chọn")).size(12.0))
                .on_press(Message::SelectSettingsTab(SettingsTab::Preferences))
                .padding(Padding::from([6, 14]))
                .style(theme::filter_btn_style(
                    p,
                    self.settings_tab == SettingsTab::Preferences,
                )),
            button(text(lang.pick("Updates", "Cập nhật")).size(12.0))
                .on_press(Message::SelectSettingsTab(SettingsTab::Updates))
                .padding(Padding::from([6, 14]))
                .style(theme::filter_btn_style(
                    p,
                    self.settings_tab == SettingsTab::Updates,
                )),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        let mut panel = Column::new().spacing(14).width(Length::Fill);
        if let Some((note, is_err)) = &self.settings_tool_note {
            let is_err_note = *is_err;
            panel = panel.push(
                container(
                    row![
                        text(note.as_str())
                            .size(12.0)
                            .color(if *is_err { p.error_fg } else { p.success })
                            .width(Length::Fill),
                        button(icons::close(10.0, if *is_err { p.error_fg } else { p.muted }))
                            .on_press(Message::DismissSettingsToolNote)
                            .padding(Padding::from([2, 4]))
                            .style(theme::ghost_btn_style(p)),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                )
                .padding(Padding::from([8, 12]))
                .width(Length::Fill)
                .style(move |t| {
                    if is_err_note {
                        theme::error_box_style(p)(t)
                    } else {
                        theme::card_style(p)(t)
                    }
                }),
            );
        }

        match self.settings_tab {
            SettingsTab::System => {
                let theme_opts = vec![
                    lang.pick("System", "Theo hệ thống").to_string(),
                    lang.pick("Dark", "Tối").to_string(),
                    lang.pick("Light", "Sáng").to_string(),
                ];
                let cur_theme = match self.theme_mode.as_str() {
                    "system" => lang.pick("System", "Theo hệ thống"),
                    "light" => lang.pick("Light", "Sáng"),
                    _ => lang.pick("Dark", "Tối"),
                }
                .to_string();

                let lang_opts = vec!["English".to_string(), "Tiếng Việt".to_string()];
                let cur_lang = self.lang.label().to_string();

                let appear_card = container(
                    column![
                        text(lang.pick("Appearance & Language", "Giao diện & Ngôn ngữ"))
                            .size(13.0)
                            .color(p.text),
                        row![
                            text(lang.pick("Theme", "Giao diện"))
                                .size(12.5)
                                .color(p.muted)
                                .width(Length::Fill),
                            pick_list(theme_opts, Some(cur_theme), Message::ThemeModeChanged)
                                .text_size(12.0)
                                .padding(Padding::from([5, 10]))
                                .width(160)
                                .style(theme::pick_style(p))
                                .menu_style(theme::menu_style(p)),
                        ]
                        .align_y(Alignment::Center),
                        row![
                            text(lang.pick("Language", "Ngôn ngữ"))
                                .size(12.5)
                                .color(p.muted)
                                .width(Length::Fill),
                            pick_list(lang_opts, Some(cur_lang), Message::LanguageChanged)
                                .text_size(12.0)
                                .padding(Padding::from([5, 10]))
                                .width(160)
                                .style(theme::pick_style(p))
                                .menu_style(theme::menu_style(p)),
                        ]
                        .align_y(Alignment::Center),
                    ]
                    .spacing(12)
                    .width(Length::Fill),
                )
                .padding(16)
                .width(Length::Fill)
                .style(theme::card_style(p));

                let folder_missing = self.download_dir_missing;
                let mut folder_col = column![
                    text(lang.pick("Output Folder", "Thư mục lưu mặc định"))
                        .size(13.0)
                        .color(p.text),
                    text(self.download_dir.as_str())
                        .size(12.0)
                        .color(if folder_missing { p.error_fg } else { p.muted })
                        .wrapping(text::Wrapping::WordOrGlyph)
                        .width(Length::Fill),
                ]
                .spacing(8)
                .width(Length::Fill);
                if folder_missing {
                    folder_col = folder_col.push(
                        text(lang.pick(
                            "Folder not found or drive disconnected.",
                            "Không tìm thấy thư mục hoặc ổ đĩa đã ngắt kết nối.",
                        ))
                        .size(11.0)
                        .color(p.error_fg),
                    );
                }
                folder_col = folder_col.push(
                    row![
                        button(text(lang.pick("Open folder", "Mở thư mục")).size(11.5))
                            .on_press(Message::OpenPath(self.download_dir.clone()))
                            .padding(Padding::from([6, 11]))
                            .style(theme::secondary_btn_style(p)),
                        button(text(lang.pick("Change folder", "Đổi thư mục")).size(11.5))
                            .on_press_maybe(
                                (!self.dir_picking).then_some(Message::PickDownloadDir),
                            )
                            .padding(Padding::from([6, 11]))
                            .style(theme::secondary_btn_style(p)),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                );
                let folder_card = container(folder_col)
                    .padding(16)
                    .width(Length::Fill)
                    .style(theme::card_style(p));

                let sys_card = container(
                    column![
                        text(lang.pick("Startup & Tray", "Khởi động & Khay hệ thống"))
                            .size(13.0)
                            .color(p.text),
                        checkbox(self.start_with_windows)
                            .label(lang.pick(
                                "Start with Windows (minimized to tray)",
                                "Khởi động cùng Windows (chạy ẩn dưới khay hệ thống)",
                            ))
                            .on_toggle_maybe(
                                (!Self::is_dev_build()).then_some(Message::ToggleStartWithWindows),
                            )
                            .style(theme::checkbox_style(p))
                            .text_size(12.0),
                        checkbox(self.close_to_tray && self.tray_ready)
                            .label(lang.pick(
                                "Close button hides to system tray",
                                "Đóng cửa sổ sẽ ẩn xuống khay hệ thống",
                            ))
                            .on_toggle_maybe(
                                self.tray_ready.then_some(Message::ToggleCloseToTray),
                            )
                            .style(theme::checkbox_style(p))
                            .text_size(12.0),
                        if !self.tray_ready {
                            Element::from(
                                text(lang.pick(
                                    "System tray is unavailable in this session.",
                                    "Khay hệ thống không khả dụng trong phiên này.",
                                ))
                                .size(11.0)
                                .color(p.muted),
                            )
                        } else {
                            Element::from(space::horizontal().width(0))
                        },
                    ]
                    .spacing(10)
                    .width(Length::Fill),
                )
                .padding(16)
                .width(Length::Fill)
                .style(theme::card_style(p));

                let temp_label = match (self.temp_cleared_bytes, self.temp_size_bytes) {
                    (Some(freed), Some(b)) => format!(
                        "{} ({} {})",
                        format_bytes(b),
                        lang.pick("Cleared", "Đã dọn"),
                        format_bytes(freed)
                    ),
                    (Some(freed), None) => format!(
                        "{} {}",
                        lang.pick("Cleared", "Đã dọn"),
                        format_bytes(freed)
                    ),
                    (None, Some(b)) => format_bytes(b),
                    (None, None) => lang.pick("Measuring…", "Đang đo…").into(),
                };
                let reset_controls: Element<'_, Message> = if self.reset_confirm_active {
                    row![
                        button(text(lang.pick("Confirm", "Xác nhận")).size(11.5))
                            .on_press(Message::ConfirmResetSettings)
                            .padding(Padding::from([5, 11]))
                            .style(theme::danger_btn_style(p)),
                        button(text(lang.pick("Cancel", "Hủy")).size(11.5))
                            .on_press(Message::CancelResetSettings)
                            .padding(Padding::from([5, 10]))
                            .style(theme::ghost_btn_style(p)),
                    ]
                    .spacing(6)
                    .into()
                } else {
                    button(
                        text(lang.pick("Reset to defaults", "Khôi phục mặc định"))
                            .size(11.5)
                            .color(p.error_fg),
                    )
                    .on_press(Message::RequestResetSettings)
                    .padding(Padding::from([6, 12]))
                    .style(theme::secondary_btn_style(p))
                    .into()
                };
                let maint_card = container(
                    column![
                        text(lang.pick("Maintenance", "Bảo trì"))
                            .size(13.0)
                            .color(p.text),
                        row![
                            column![
                                text(lang.pick("Temporary files", "Tệp tạm"))
                                    .size(12.5)
                                    .color(p.text),
                                text(temp_label).size(11.5).color(p.muted),
                            ]
                            .spacing(2)
                            .width(Length::Fill),
                            button(
                                text(if self.temp_clearing {
                                    lang.pick("Clearing…", "Đang dọn…")
                                } else {
                                    lang.pick("Clear", "Dọn dẹp")
                                })
                                .size(11.5),
                            )
                            .on_press_maybe(
                                (!self.temp_clearing).then_some(Message::ClearTempFiles),
                            )
                            .padding(Padding::from([6, 12]))
                            .style(theme::secondary_btn_style(p)),
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                        container(space::horizontal())
                            .height(1)
                            .width(Length::Fill)
                            .style(theme::divider_style(p)),
                        row![
                            column![
                                text(lang.pick("Reset settings", "Khôi phục cài đặt"))
                                    .size(12.5)
                                    .color(p.text),
                                text(lang.pick(
                                    "Restore default theme, language, and limits.",
                                    "Đưa giao diện, ngôn ngữ và các tùy chọn về mặc định.",
                                ))
                                .size(11.5)
                                .color(p.muted),
                            ]
                            .spacing(2)
                            .width(Length::Fill),
                            reset_controls,
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                    ]
                    .spacing(12)
                    .width(Length::Fill),
                )
                .padding(16)
                .width(Length::Fill)
                .style(theme::card_style(p));

                if two_col {
                    panel = panel
                        .push(
                            row![
                                appear_card.width(Length::FillPortion(1)),
                                folder_card.width(Length::FillPortion(1)),
                            ]
                            .spacing(14)
                            .width(Length::Fill),
                        )
                        .push(
                            row![
                                sys_card.width(Length::FillPortion(1)),
                                maint_card.width(Length::FillPortion(1)),
                            ]
                            .spacing(14)
                            .width(Length::Fill),
                        );
                } else {
                    panel = panel
                        .push(appear_card)
                        .push(folder_card)
                        .push(sys_card)
                        .push(maint_card);
                }
            }
            SettingsTab::Preferences => {
                let unlimited_lbl = lang.pick("Unlimited", "Không giới hạn");
                let speed_label = match self.dl_speed_limit_kbs {
                    1024 => "1 MB/s",
                    5120 => "5 MB/s",
                    10240 => "10 MB/s",
                    25600 => "25 MB/s",
                    _ => unlimited_lbl,
                };
                let speed_opts: Vec<String> = vec![
                    unlimited_lbl.to_string(),
                    "1 MB/s".into(),
                    "5 MB/s".into(),
                    "10 MB/s".into(),
                    "25 MB/s".into(),
                ];
                let dl_conc_opts: Vec<u8> = (1..=6).collect();
                let conv_conc_opts: Vec<u8> = (1..=4).collect();
                let preset_opts: Vec<String> = vec![
                    lang.pick("Lossless", "Chất lượng gốc").to_string(),
                    lang.pick("Balanced", "Cân bằng").to_string(),
                    lang.pick("Small", "Nhỏ gọn").to_string(),
                ];
                let cur_preset = match self.conv_preset.as_str() {
                    "balanced" => lang.pick("Balanced", "Cân bằng"),
                    "small" => lang.pick("Small", "Nhỏ gọn"),
                    _ => lang.pick("Lossless", "Chất lượng gốc"),
                };

                let dl_card = container(
                    column![
                        text(lang.pick("Downloads", "Tải xuống"))
                            .size(13.0)
                            .color(p.text),
                        row![
                            text(lang.pick("Max concurrent downloads", "Số lượt tải song song"))
                                .size(12.5)
                                .color(p.muted)
                                .width(Length::Fill),
                            pick_list(
                                dl_conc_opts,
                                Some(self.dl_max_concurrent.clamp(1, 6)),
                                Message::DlMaxConcurrentChanged,
                            )
                            .text_size(12.0)
                            .padding(Padding::from([5, 10]))
                            .width(80)
                            .style(theme::pick_style(p))
                            .menu_style(theme::menu_style(p)),
                        ]
                        .align_y(Alignment::Center),
                        row![
                            text(lang.pick("Speed limit", "Giới hạn tốc độ"))
                                .size(12.5)
                                .color(p.muted)
                                .width(Length::Fill),
                            pick_list(
                                speed_opts,
                                Some(speed_label.to_string()),
                                Message::DlSpeedLimitChanged,
                            )
                            .text_size(12.0)
                            .padding(Padding::from([5, 10]))
                            .width(150)
                            .style(theme::pick_style(p))
                            .menu_style(theme::menu_style(p)),
                        ]
                        .align_y(Alignment::Center),
                        row![
                            text(lang.pick("HTTP connections", "Số luồng tải HTTP"))
                                .size(12.5)
                                .color(p.muted)
                                .width(Length::Fill),
                            pick_list(
                                vec![
                                    lang.pick("Auto", "Tự động").into(),
                                    lang.pick("8 thr", "8 luồng").into(),
                                    lang.pick("16 thr", "16 luồng").into(),
                                    lang.pick("32 thr", "32 luồng").into(),
                                ],
                                Some(threads_to_label(self.dl_threads, lang)),
                                Message::DownloadThreadsChanged,
                            )
                            .text_size(12.0)
                            .padding(Padding::from([5, 10]))
                            .width(150)
                            .style(theme::pick_style(p))
                            .menu_style(theme::menu_style(p)),
                        ]
                        .align_y(Alignment::Center),
                        checkbox(self.dl_embed_metadata)
                            .label(lang.pick(
                                "Embed metadata & thumbnail (yt-dlp + FFmpeg)",
                                "Tự nhúng ảnh bìa & thông tin tệp",
                            ))
                            .on_toggle(Message::ToggleDlEmbedMetadata)
                            .style(theme::checkbox_style(p))
                            .text_size(12.0),
                        checkbox(self.dl_embed_subs)
                            .label(lang.pick(
                                "Embed EN/VI subtitles when available",
                                "Tự nhúng phụ đề EN/VI nếu có",
                            ))
                            .on_toggle(Message::ToggleDlEmbedSubs)
                            .style(theme::checkbox_style(p))
                            .text_size(12.0),
                    ]
                    .spacing(12)
                    .width(Length::Fill),
                )
                .padding(16)
                .width(Length::Fill)
                .style(theme::card_style(p));

                let conv_card = container(
                    column![
                        text(lang.pick("Converter", "Chuyển đổi tệp"))
                            .size(13.0)
                            .color(p.text),
                        row![
                            text(lang.pick("Quality preset", "Chất lượng mặc định"))
                                .size(12.5)
                                .color(p.muted)
                                .width(Length::Fill),
                            pick_list(
                                preset_opts,
                                Some(cur_preset.to_string()),
                                Message::ConvPresetChanged,
                            )
                            .text_size(12.0)
                            .padding(Padding::from([5, 10]))
                            .width(150)
                            .style(theme::pick_style(p))
                            .menu_style(theme::menu_style(p)),
                        ]
                        .align_y(Alignment::Center),
                        row![
                            text(lang.pick("Max concurrent jobs", "Số tệp xử lý song song"))
                                .size(12.5)
                                .color(p.muted)
                                .width(Length::Fill),
                            pick_list(
                                conv_conc_opts,
                                Some(self.conv_max_concurrent.clamp(1, 4)),
                                Message::ConvMaxConcurrentChanged,
                            )
                            .text_size(12.0)
                            .padding(Padding::from([5, 10]))
                            .width(80)
                            .style(theme::pick_style(p))
                            .menu_style(theme::menu_style(p)),
                        ]
                        .align_y(Alignment::Center),
                        checkbox(self.conv_hw_accel)
                            .label(lang.pick(
                                "Use GPU H.264 acceleration (auto CPU fallback)",
                                "Tăng tốc GPU H.264 (tự chuyển CPU khi cần)",
                            ))
                            .on_toggle(Message::ToggleConvHwAccel)
                            .style(theme::checkbox_style(p))
                            .text_size(12.0),
                    ]
                    .spacing(12)
                    .width(Length::Fill),
                )
                .padding(16)
                .width(Length::Fill)
                .style(theme::card_style(p));

                let mut list_col = Column::new().spacing(8).width(Length::Fill);
                if self.signed_in_sites.is_empty() {
                    list_col = list_col.push(
                        text(lang.pick("No active sign-ins.", "Chưa đăng nhập tài khoản nào."))
                            .size(12.0)
                            .color(p.muted),
                    );
                } else {
                    for site in &self.signed_in_sites {
                        list_col = list_col.push(
                            row![
                                icons::cookie(14.0, p.text),
                                text(site.label.as_str())
                                    .size(12.5)
                                    .color(p.text)
                                    .width(Length::Fill),
                                button(
                                    text(lang.pick("Sign out", "Đăng xuất"))
                                        .size(11.5)
                                        .color(p.error_fg),
                                )
                                .on_press_maybe(
                                    (!self.cookie_op_busy)
                                        .then_some(Message::SignOutSite(site.key.clone())),
                                )
                                .padding(Padding::from([4, 10]))
                                .style(theme::secondary_btn_style(p)),
                            ]
                            .spacing(8)
                            .align_y(Alignment::Center),
                        );
                    }
                    if self.signed_in_sites.len() >= 2 {
                    list_col = list_col.push(
                        row![
                            space::horizontal(),
                            button(
                                text(lang.pick("Sign out all", "Đăng xuất tất cả"))
                                    .size(11.5)
                                    .color(p.error_fg),
                            )
                            .on_press_maybe(
                                (!self.cookie_op_busy).then_some(Message::SignOutAllSites),
                            )
                            .padding(Padding::from([5, 11]))
                            .style(theme::secondary_btn_style(p)),
                        ]
                        .width(Length::Fill),
                    );
                    }
                }
                let accounts_card = container(
                    column![
                        text(lang.pick("Signed-in Accounts", "Tài khoản đã đăng nhập"))
                            .size(13.0)
                            .color(p.text),
                        list_col,
                    ]
                    .spacing(10)
                    .width(Length::Fill),
                )
                .padding(16)
                .width(Length::Fill)
                .style(theme::card_style(p));

                if two_col {
                    panel = panel
                        .push(
                            row![
                                dl_card.width(Length::FillPortion(1)),
                                conv_card.width(Length::FillPortion(1)),
                            ]
                            .spacing(14)
                            .width(Length::Fill),
                        )
                        .push(accounts_card);
                } else {
                    panel = panel.push(dl_card).push(conv_card).push(accounts_card);
                }
            }
            SettingsTab::Updates => {
                let upd_status = if let Some(info) = &self.update_available {
                    format!(
                        "{}: {}",
                        lang.pick("New version available", "Có phiên bản mới"),
                        info.tag_name
                    )
                } else if let Some((tip, _)) = &self.update_flash {
                    tip.clone()
                } else if self.update_checking {
                    lang.pick("Checking for updates…", "Đang kiểm tra cập nhật…").into()
                } else {
                    lang.pick("Up to date", "Đang dùng bản mới nhất").into()
                };
                let mut upd_row = row![
                    column![
                        text(format!("Hustfy v{}", updater::CURRENT_VERSION))
                            .size(13.5)
                            .color(p.text),
                        text(upd_status).size(11.5).color(
                            if self.update_available.is_some() {
                                p.success
                            } else {
                                p.muted
                            }
                        ),
                    ]
                    .spacing(2)
                    .width(Length::Fill),
                    button(text(lang.pick("Check updates", "Kiểm tra cập nhật")).size(11.5))
                        .on_press_maybe(
                            (!self.update_checking && self.update_installing.is_none())
                                .then_some(Message::CheckForUpdate),
                        )
                        .padding(Padding::from([6, 12]))
                        .style(theme::secondary_btn_style(p)),
                ]
                .spacing(8)
                .align_y(Alignment::Center);
                if self.update_available.is_some()
                    && self.update_installing.is_none()
                    && !self.update_confirm_active
                {
                    upd_row = upd_row.push(
                        button(text(lang.pick("Update now", "Cập nhật ngay")).size(11.5))
                            .on_press(Message::InstallUpdate)
                            .padding(Padding::from([6, 12]))
                            .style(theme::primary_btn_style(p)),
                    );
                }
                let mut version_col = column![upd_row].spacing(10).width(Length::Fill);
                if let Some(pct) = self.update_installing {
                    version_col = version_col.push(
                        column![
                            row![
                                text(if self.update_cancelling {
                                    lang.pick("Cancelling…", "Đang hủy…").into()
                                } else {
                                    format!(
                                        "{} {:.0}%",
                                        lang.pick("Updating…", "Đang cập nhật…"),
                                        pct.clamp(0.0, 100.0)
                                    )
                                })
                                .size(11.5)
                                .color(p.muted)
                                .width(Length::Fill),
                                button(text(lang.pick("Cancel", "Hủy")).size(11.0))
                                    .on_press_maybe(
                                        (!self.update_cancelling)
                                            .then_some(Message::CancelUpdateDownload),
                                    )
                                    .padding(Padding::from([4, 10]))
                                    .style(theme::secondary_btn_style(p)),
                            ]
                            .spacing(8)
                            .align_y(Alignment::Center),
                            progress_bar(0.0..=100.0, pct.clamp(0.0, 100.0))
                                .girth(5.0)
                                .style(theme::progress_style(p)),
                        ]
                        .spacing(6)
                        .width(Length::Fill),
                    );
                } else if self.update_confirm_active && self.update_available.is_some() {
                    version_col = version_col.push(
                        row![
                            text(lang.pick(
                                "Active tasks will be stopped.",
                                "Các tác vụ đang chạy sẽ tạm dừng.",
                            ))
                            .size(11.5)
                            .color(p.error_fg)
                            .width(Length::Fill),
                            button(text(lang.pick("Confirm", "Xác nhận")).size(11.5))
                                .on_press(Message::ConfirmInstallUpdate)
                                .padding(Padding::from([5, 10]))
                                .style(theme::primary_btn_style(p)),
                            button(text(lang.pick("Cancel", "Hủy")).size(11.5))
                                .on_press(Message::CancelInstallUpdate)
                                .padding(Padding::from([5, 10]))
                                .style(theme::secondary_btn_style(p)),
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                    );
                }
                if let Some(err) = &self.update_error {
                    version_col = version_col.push(
                        row![
                            text(hustfy_lib::i18n::friendly_error(lang, err))
                                .size(11.5)
                                .color(p.error_fg)
                                .width(Length::Fill),
                            button(icons::close(10.0, p.error_fg))
                                .on_press(Message::DismissUpdateError)
                                .padding(Padding::from([2, 4]))
                                .style(theme::ghost_btn_style(p)),
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center),
                    );
                }
                let version_card = container(version_col)
                    .padding(16)
                    .width(Length::Fill)
                    .style(theme::card_style(p));

                panel = panel.push(version_card);
                panel = panel.push(
                    text(lang.pick("Companion Tools & Storage", "Công cụ bổ trợ & Dung lượng"))
                        .size(13.0)
                        .color(p.text),
                );
                if self.settings_sizes.is_empty() {
                    panel = panel.push(
                        container(
                            text(lang.pick("Measuring disk usage…", "Đang đo dung lượng…"))
                                .size(11.5)
                                .color(p.muted),
                        )
                        .padding(16)
                        .width(Length::Fill)
                        .style(theme::card_style(p)),
                    );
                } else {
                    let ai_action_ok = !self.tool_uninstall_busy
                        && self.installing_tool.is_none()
                        && !self.image_ws.is_installing_ai()
                        && !self.image_ws.is_busy()
                        && !self.video_ws.is_busy();
                    let engine_install_ok =
                        !self.tool_uninstall_busy && self.installing_tool.is_none();
                    let mut tool_cards: Vec<Element<'_, Message>> = Vec::new();
                    for (name, status, sz, removable) in &self.settings_sizes {
                        let installed = status == "Installed";
                        let st_label = if installed {
                            lang.pick("Installed", "Đã cài")
                        } else {
                            lang.pick("Not installed", "Chưa cài")
                        };
                        let st_text = if *sz > 0 {
                            format!("{} · {}", st_label, format_bytes(*sz))
                        } else {
                            st_label.to_string()
                        };
                        let mut actions = row![].spacing(8).align_y(Alignment::Center);
                        let upd_lbl = if installed {
                            lang.pick("Update", "Cập nhật")
                        } else {
                            lang.pick("Install", "Cài đặt")
                        };
                        let mut inline_prog: Option<Element<'_, Message>> = None;
                        if self.installing_tool.as_deref() == Some(name.as_str()) {
                            let stg = hustfy_lib::i18n::localize_stage(lang, &self.tool_install_stage);
                            let pct = self.tool_install_progress.clamp(0.0, 100.0);
                            let lbl = if self.tool_install_progress >= 0.0 {
                                format!("{} {:.0}%", stg, pct)
                            } else {
                                stg
                            };
                            let mut pc = column![
                                row![
                                    text(lbl).size(11.0).color(p.muted).width(Length::Fill),
                                    button(text(lang.pick("Cancel", "Hủy")).size(10.5))
                                        .on_press(Message::CancelToolInstall)
                                        .padding(Padding::from([3, 8]))
                                        .style(theme::secondary_btn_style(p)),
                                ]
                                .spacing(6)
                                .align_y(Alignment::Center),
                            ]
                            .spacing(4)
                            .width(Length::Fill);
                            if self.tool_install_progress >= 0.0 {
                                pc = pc.push(
                                    progress_bar(0.0..=100.0, pct)
                                        .girth(4.0)
                                        .style(theme::progress_style(p)),
                                );
                            }
                            inline_prog = Some(pc.into());
                        } else if let Some((ai_name, ai_pct, ai_stage)) = &self.settings_ai_installing {
                            let matches_card = (name == "Upscale AI" && ai_name.contains("Upscale"))
                                || (name == "Remove BG AI" && !ai_name.contains("Upscale"));
                            if matches_card && self.image_ws.is_installing_ai() {
                                let stg = hustfy_lib::i18n::localize_stage(lang, ai_stage);
                                let pct = ai_pct.clamp(0.0, 100.0);
                                let lbl = if *ai_pct >= 0.0 {
                                    format!("{} {:.0}%", stg, pct)
                                } else {
                                    stg
                                };
                                let mut pc = column![
                                    row![
                                        text(lbl).size(11.0).color(p.muted).width(Length::Fill),
                                        button(text(lang.pick("Cancel", "Hủy")).size(10.5))
                                            .on_press(Message::Image(ImageMessage::CancelAiInstall))
                                            .padding(Padding::from([3, 8]))
                                            .style(theme::secondary_btn_style(p)),
                                    ]
                                    .spacing(6)
                                    .align_y(Alignment::Center),
                                ]
                                .spacing(4)
                                .width(Length::Fill);
                                if *ai_pct >= 0.0 {
                                    pc = pc.push(
                                        progress_bar(0.0..=100.0, pct)
                                            .girth(4.0)
                                            .style(theme::progress_style(p)),
                                    );
                                }
                                inline_prog = Some(pc.into());
                            }
                        }
                        let show_uninst = *sz > 0 && *removable;
                        let uninstall_ui = |tool_name: &'static str, ok: bool| -> Element<'_, Message> {
                            if self.uninstall_confirm_tool.as_deref() == Some(tool_name) {
                                row![
                                    button(text(lang.pick("Confirm", "Xác nhận")).size(11.0))
                                        .on_press_maybe(ok.then(|| {
                                            Message::SettingsUninstallTool(tool_name.into())
                                        }))
                                        .padding(Padding::from([5, 10]))
                                        .style(theme::danger_btn_style(p)),
                                    button(text(lang.pick("Cancel", "Hủy")).size(11.0))
                                        .on_press(Message::CancelUninstallTool)
                                        .padding(Padding::from([5, 10]))
                                        .style(theme::ghost_btn_style(p)),
                                ]
                                .spacing(6)
                                .into()
                            } else {
                                button(text(lang.pick("Uninstall", "Gỡ")).size(11.0))
                                    .on_press_maybe(ok.then(|| {
                                        Message::RequestUninstallTool(tool_name.into())
                                    }))
                                    .padding(Padding::from([5, 10]))
                                    .style(theme::secondary_btn_style(p))
                                    .into()
                            }
                        };
                        match name.as_str() {
                            "LibreOffice" => {
                                actions = actions.push(
                                    button(text(upd_lbl).size(11.0))
                                        .on_press_maybe(
                                            engine_install_ok
                                                .then(|| Message::InstallEngine("LibreOffice".into())),
                                        )
                                        .padding(Padding::from([5, 10]))
                                        .style(theme::secondary_btn_style(p)),
                                );
                                if show_uninst {
                                    actions = actions.push(uninstall_ui("LibreOffice", ai_action_ok));
                                }
                            }
                            "FFmpeg" => {
                                actions = actions.push(
                                    button(text(upd_lbl).size(11.0))
                                        .on_press_maybe(
                                            engine_install_ok
                                                .then(|| Message::InstallEngine("FFmpeg".into())),
                                        )
                                        .padding(Padding::from([5, 10]))
                                        .style(theme::secondary_btn_style(p)),
                                );
                                if show_uninst {
                                    actions = actions.push(uninstall_ui("FFmpeg", !self.tool_uninstall_busy && self.installing_tool.is_none()));
                                }
                            }
                            "Remove BG AI" => {
                                actions = actions.push(
                                    button(text(upd_lbl).size(11.0))
                                        .on_press_maybe(ai_action_ok.then(|| {
                                            Message::SettingsInstallAi(if installed {
                                                "Repair Remove Background".into()
                                            } else {
                                                "Remove Background".into()
                                            })
                                        }))
                                        .padding(Padding::from([5, 10]))
                                        .style(theme::secondary_btn_style(p)),
                                );
                                if show_uninst {
                                    actions = actions.push(uninstall_ui("Remove BG AI", ai_action_ok));
                                }
                            }
                            "Upscale AI" => {
                                actions = actions.push(
                                    button(text(upd_lbl).size(11.0))
                                        .on_press_maybe(ai_action_ok.then(|| {
                                            Message::SettingsInstallAi("Upscale AI".into())
                                        }))
                                        .padding(Padding::from([5, 10]))
                                        .style(theme::secondary_btn_style(p)),
                                );
                                if show_uninst {
                                    actions = actions.push(uninstall_ui("Upscale AI", ai_action_ok));
                                }
                            }
                            _ => {
                                let hint = if name == "yt-dlp" {
                                    lang.pick(
                                        "Updates via Check updates",
                                        "Tự cập nhật khi kiểm tra",
                                    )
                                } else {
                                    lang.pick("Bundled with Hustfy", "Đóng gói sẵn")
                                };
                                actions = actions.push(text(hint).size(11.0).color(p.muted));
                            }
                        }
                        let mut card_col = column![
                            row![
                                text(name.as_str())
                                    .size(13.0)
                                    .color(p.text)
                                    .width(Length::Fill),
                                text(st_text)
                                    .size(11.5)
                                    .color(if installed { p.success } else { p.muted }),
                            ]
                            .spacing(8)
                            .align_y(Alignment::Center),
                        ]
                        .spacing(10)
                        .width(Length::Fill);
                        if let Some(ip) = inline_prog {
                            card_col = card_col.push(ip);
                        } else {
                            card_col = card_col.push(actions);
                        }
                        let card = container(card_col)
                            .padding(14)
                            .width(Length::Fill)
                            .style(theme::card_style(p));
                        tool_cards.push(card.into());
                    }
                    if two_col {
                        let mut iter = tool_cards.into_iter();
                        while let Some(left) = iter.next() {
                            if let Some(right) = iter.next() {
                                panel = panel.push(
                                    row![
                                        container(left).width(Length::FillPortion(1)),
                                        container(right).width(Length::FillPortion(1)),
                                    ]
                                    .spacing(14)
                                    .width(Length::Fill),
                                );
                            } else {
                                panel = panel.push(
                                    row![
                                        container(left).width(Length::FillPortion(1)),
                                        space::horizontal().width(Length::FillPortion(1)),
                                    ]
                                    .spacing(14)
                                    .width(Length::Fill),
                                );
                            }
                        }
                    } else {
                        for card in tool_cards {
                            panel = panel.push(card);
                        }
                    }
                }
            }
        }

        column![
            header,
            tabs.wrap().vertical_spacing(6),
            scrollable(panel)
                .height(Length::Fill)
                .direction(theme::hidden_scroll_dir())
                .style(theme::scroll_style(p)),
        ]
        .spacing(14)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn view_sidebar(&self, p: theme::Palette) -> Element<'_, Message> {
        let lang = self.lang;
        let active_dl = self
            .downloads
            .iter()
            .filter(|d| d.status == "active" || d.status == "queued")
            .count();
        let job_count = self
            .jobs
            .iter()
            .filter(|j| matches!(j.status.as_str(), "converting" | "queued" | "ready"))
            .count();

        let top_bar = row![text(lang.pick("WORKSPACE", "KHÔNG GIAN")).size(11.5).color(p.muted)]
            .padding(Padding::from([2, 6]))
            .align_y(Alignment::Center);

        fn nav_item<'a>(
            current: Route,
            p: theme::Palette,
            label: &'a str,
            route: Route,
            icon_el: Element<'a, Message>,
            badge: Option<usize>,
            update_dot: bool,
        ) -> Element<'a, Message> {
            let active = current == route;
            let mut content = row![icon_el, text(label).size(13)]
                .spacing(10)
                .align_y(Alignment::Center)
                .width(Length::Fill);

            if update_dot {
                content = content.push(space::horizontal()).push(
                    text("•").size(16.0).color(p.success),
                );
            } else if let Some(n) = badge.filter(|v| *v > 0) {
                content = content.push(space::horizontal()).push(
                    container(text(n.to_string()).size(11).color(p.muted))
                        .padding(Padding::from([1, 6]))
                        .style(theme::pill_style(p)),
                );
            }

            button(content)
                .on_press(Message::SelectRoute(route))
                .padding(Padding::from([9, 12]))
                .width(Length::Fill)
                .style(theme::nav_btn_style(p, active))
                .into()
        }

        let dl_icon = icons::download(
            15.0,
            if self.route == Route::Downloads {
                p.text
            } else {
                p.muted
            },
        )
        .into();
        let conv_icon = icons::convert(
            15.0,
            if self.route == Route::Converter {
                p.text
            } else {
                p.muted
            },
        )
        .into();
        let img_icon = icons::image_icon(
            15.0,
            if self.route == Route::Image {
                p.text
            } else {
                p.muted
            },
        )
        .into();
        let vid_icon = icons::video(
            15.0,
            if self.route == Route::Video {
                p.text
            } else {
                p.muted
            },
        )
        .into();
        let settings_icon = icons::settings(
            15.0,
            if self.route == Route::Settings {
                p.text
            } else {
                p.muted
            },
        )
        .into();

        let mut col = column![
            top_bar,
            space::vertical().height(12),
            nav_item(
                self.route,
                p,
                lang.pick("Download Manager", "Tải xuống"),
                Route::Downloads,
                dl_icon,
                Some(active_dl),
                false,
            ),
            nav_item(
                self.route,
                p,
                lang.pick("Convert", "Chuyển đổi"),
                Route::Converter,
                conv_icon,
                Some(job_count),
                false,
            ),
            nav_item(
                self.route,
                p,
                lang.pick("Image", "Ảnh"),
                Route::Image,
                img_icon,
                None,
                false,
            ),
            nav_item(
                self.route,
                p,
                lang.pick("Video", "Video"),
                Route::Video,
                vid_icon,
                None,
                false,
            ),
            space::vertical().height(Length::Fill),
        ]
        .spacing(4)
        .padding(Padding::from([18, 12]))
        .height(Length::Fill);

        let on_updates_tab =
            self.route == Route::Settings && self.settings_tab == SettingsTab::Updates;
        if !on_updates_tab {
        if let Some(pct) = self.update_installing {
            col = col.push(
                column![
                    row![
                        text(if self.update_cancelling {
                            lang.pick("Cancelling…", "Đang hủy…").into()
                        } else {
                            format!(
                                "{} {:.0}%",
                                lang.pick("Updating…", "Đang cập nhật…"),
                                pct.clamp(0.0, 100.0)
                            )
                        })
                        .size(11.0)
                        .color(p.muted)
                        .width(Length::Fill),
                        button(text(lang.pick("Cancel", "Hủy")).size(10.5))
                            .on_press_maybe((!self.update_cancelling).then_some(Message::CancelUpdateDownload))
                            .padding(Padding::from([2, 6]))
                            .style(theme::ghost_btn_style(p)),
                    ]
                    .align_y(Alignment::Center),
                    progress_bar(0.0..=100.0, pct.clamp(0.0, 100.0))
                        .girth(4.0)
                        .style(theme::progress_style(p)),
                ]
                .spacing(4)
                .width(Length::Fill),
            );
        } else if let Some(info) = self
            .update_available
            .as_ref()
            .filter(|i| self.update_dismissed_tag.as_deref() != Some(i.tag_name.as_str()))
        {
            let notes_snippet = format_update_notes_snippet(&info.release_notes);
            let mut upd_card = Column::new().spacing(6).width(Length::Fill);
            upd_card = upd_card.push(
                row![
                    text(format!("{} {}", lang.pick("New:", "Bản mới:"), info.tag_name))
                        .size(12.0)
                        .color(p.text)
                        .width(Length::Fill),
                    button(icons::close(10.0, p.muted))
                        .on_press(Message::DismissUpdate)
                        .padding(Padding::from([2, 4]))
                        .style(theme::ghost_btn_style(p)),
                ]
                .align_y(Alignment::Center),
            );
            if !notes_snippet.is_empty() && !self.update_confirm_active && self.win_height >= 600.0 {
                upd_card = upd_card.push(
                    container(
                        scrollable(text(notes_snippet).size(10.5).color(p.muted))
                            .direction(theme::hidden_scroll_dir())
                            .style(theme::scroll_style(p)),
                    )
                    .max_height(96.0),
                );
            }
            if self.update_confirm_active {
                upd_card = upd_card
                    .push(
                        text(lang.pick(
                            "Active tasks will be stopped.",
                            "Các tác vụ đang chạy sẽ tạm dừng.",
                        ))
                        .size(10.5)
                        .color(p.error_fg),
                    )
                    .push(
                        row![
                            button(text(lang.pick("Confirm", "Xác nhận")).size(11.5))
                                .on_press(Message::ConfirmInstallUpdate)
                                .padding(Padding::from([6, 10]))
                                .width(Length::Fill)
                                .style(theme::primary_btn_style(p)),
                            button(text(lang.pick("Cancel", "Hủy")).size(11.5))
                                .on_press(Message::CancelInstallUpdate)
                                .padding(Padding::from([6, 10]))
                                .style(theme::secondary_btn_style(p)),
                        ]
                        .spacing(6),
                    );
            } else {
                upd_card = upd_card.push(
                    button(
                        text(format!(
                            "{} {}",
                            lang.pick("Update to", "Cập nhật"),
                            info.tag_name
                        ))
                        .size(12.0),
                    )
                    .on_press(Message::InstallUpdate)
                    .padding(Padding::from([7, 12]))
                    .width(Length::Fill)
                    .style(theme::primary_btn_style(p)),
                );
            }
            col = col.push(
                container(upd_card)
                    .padding(Padding::from([10, 10]))
                    .width(Length::Fill)
                    .style(theme::card_style(p)),
            );
        }
        if let Some(err) = &self.update_error {
            col = col.push(
                container(
                    row![
                        text(hustfy_lib::i18n::friendly_error(lang, err))
                            .size(10.5)
                            .color(p.error_fg)
                            .width(Length::Fill),
                        button(icons::close(10.0, p.error_fg))
                            .on_press(Message::DismissUpdateError)
                            .padding(Padding::from([2, 4]))
                            .style(theme::ghost_btn_style(p)),
                    ]
                    .spacing(4)
                    .align_y(Alignment::Center),
                )
                .padding(Padding::from([6, 8]))
                .width(Length::Fill)
                .style(theme::error_box_style(p)),
            );
        }
        }

        col = col
            .push(
                container(space::horizontal())
                    .height(1)
                    .width(Length::Fill)
                    .style(theme::divider_style(p)),
            )
            .push(nav_item(
                self.route,
                p,
                lang.pick("Settings", "Cài đặt"),
                Route::Settings,
                settings_icon,
                None,
                self.update_available.is_some(),
            ));

        container(col)
            .width(232)
            .height(Length::Fill)
            .style(theme::sidebar_style(p))
            .into()
    }

    fn view_downloads(&self, p: theme::Palette, content_w: f32) -> Element<'_, Message> {
        let active_count = self.downloads.iter().filter(|d| d.status == "active").count();
        let active_tab_count = self
            .downloads
            .iter()
            .filter(|d| matches!(d.status.as_str(), "active" | "queued" | "paused" | "error"))
            .count();
        let total_speed: f64 = self
            .downloads
            .iter()
            .filter(|d| d.status == "active")
            .map(|d| d.speed_bps)
            .sum();
        let done_count = self.downloads.iter().filter(|d| d.status == "done").count();

        let lang = self.lang;
        let multi_count = downloader::extract_all_url_tokens(&self.dl_url).len();
        let preview_matches_url = self.dl_preview.as_ref().is_some_and(|pv| {
            let cur = downloader::normalize_download_url(&self.dl_url).ok();
            cur.as_deref() == Some(pv.url.as_str())
                || (!self.dl_preview_input_url.is_empty()
                    && cur.as_deref() == Some(self.dl_preview_input_url.as_str()))
        });
        let primary_label = if self.dl_multi_queueing {
            lang.pick("Queueing…", "Đang thêm…")
        } else if self.dl_inspecting {
            lang.pick("Checking…", "Đang kiểm tra…")
        } else if multi_count >= 2 {
            if lang == Lang::Vi {
                "Tải tất cả"
            } else {
                "Queue all"
            }
        } else if preview_matches_url {
            lang.pick("Download", "Tải ngay")
        } else {
            lang.pick("Check", "Kiểm tra")
        };
        let primary_text = if multi_count >= 2 && !self.dl_multi_queueing && !self.dl_inspecting {
            format!("{} ({})", primary_label, multi_count)
        } else {
            primary_label.to_string()
        };
        let mut input_bar = row![
            text_input(
                lang.pick(
                    "Paste any link and press Enter...",
                    "Dán link bất kỳ rồi nhấn Enter...",
                ),
                &self.dl_url
            )
            .on_input(Message::DownloadUrlChanged)
            .on_submit(Message::SubmitDownloadUrl)
            .id(iced::widget::Id::new("dm-url-input"))
            .padding(Padding::from([11, 14]))
            .size(13.0)
            .width(Length::Fill)
            .style(theme::input_style(p)),
        ]
        .spacing(8)
        .align_y(Alignment::Center);
        if !self.dl_url.is_empty() && !self.dl_inspecting && !self.dl_starting && !self.dl_multi_queueing {
            input_bar = input_bar.push(icon_tooltip(
                button(icons::close(12.0, p.muted))
                    .on_press(Message::DownloadUrlChanged(String::new()))
                    .padding(Padding::from([11, 10]))
                    .style(theme::ghost_btn_style(p)),
                lang.pick("Clear URL", "Xóa link"),
                p,
                tooltip::Position::Bottom,
            ));
        }
        input_bar = input_bar
            .push(
                button(text(lang.pick("Paste", "Dán")).size(12.5))
                    .on_press_maybe(
                        (!self.dl_inspecting && !self.dl_starting && !self.dl_multi_queueing)
                            .then_some(Message::PasteDownloadUrl),
                    )
                    .padding(Padding::from([11, 14]))
                    .style(theme::secondary_btn_style(p)),
            )
            .push(icon_tooltip(
                button(icons::folder(14.5, p.text))
                    .on_press(Message::OpenPath(self.download_dir.clone()))
                    .padding(Padding::from([11, 11]))
                    .style(theme::secondary_btn_style(p)),
                if lang == Lang::Vi {
                    "Mở thư mục tải về"
                } else {
                    "Open Downloads folder"
                },
                p,
                tooltip::Position::Bottom,
            ))
            .push(if self.dl_inspecting || self.dl_multi_queueing {
                button(text(lang.pick("Cancel", "Hủy")).size(13.0))
                    .on_press(Message::CancelDownloadInspect)
                    .padding(Padding::from([11, 18]))
                    .style(theme::danger_btn_style(p))
            } else {
                button(text(primary_text).size(13.0))
                    .on_press_maybe(
                        (!self.dl_url.trim().is_empty() && !self.dl_starting)
                            .then_some(Message::SubmitDownloadUrl),
                    )
                    .padding(Padding::from([11, 18]))
                    .style(theme::primary_btn_style(p))
            });

        let mut content = Column::new().spacing(14).width(Length::Fill);
        content = content.push(input_bar);

        if let Some(preview) = &self.dl_preview {
            content = content.push(self.view_download_preview(preview, p, content_w));
        }

        if let Some(err) = &self.dl_error {
            let needs_signin = downloader::error_needs_signin(err);
            let shown_err = hustfy_lib::i18n::friendly_error(lang, err);
            let target_url = self
                .dl_error_url
                .clone()
                .unwrap_or_else(|| self.dl_url.trim().to_string());
            let mut err_row = row![
                icons::alert(14.0, p.error_fg),
                text(shown_err)
                    .size(12.0)
                    .color(p.error_fg)
                    .wrapping(text::Wrapping::WordOrGlyph)
                    .width(Length::Fill),
            ]
            .spacing(8)
            .align_y(Alignment::Center);
            if needs_signin && !target_url.is_empty() {
                err_row = err_row.push(
                    button(
                        row![
                            icons::lock(12.0, p.text),
                            text(lang.pick("Sign in", "Đăng nhập")).size(11.5),
                        ]
                        .spacing(5)
                        .align_y(Alignment::Center),
                    )
                    .on_press_maybe(
                        (!self.signin_active).then_some(Message::OpenSignIn(target_url)),
                    )
                    .padding(Padding::from([5, 10]))
                    .style(theme::secondary_btn_style(p)),
                );
            }
            err_row = err_row.push(
                button(icons::close(11.0, p.error_fg))
                    .on_press(Message::DismissDlError)
                    .padding(Padding::from([2, 4]))
                    .style(theme::ghost_btn_style(p)),
            );
            content = content.push(
                container(err_row)
                    .padding(Padding::from([8, 12]))
                    .width(Length::Fill)
                    .style(theme::error_box_style(p)),
            );
        }

        let left_filters = row![
            button(text(format!("{} ({})", lang.pick("All", "Tất cả"), self.downloads.len())).size(12.0))
                .on_press(Message::SetDownloadFilter(DownloadFilter::All))
                .padding(Padding::from([5, 11]))
                .style(theme::filter_btn_style(
                    p,
                    self.dl_filter == DownloadFilter::All
                )),
            button(text(format!("{} ({})", lang.pick("In progress", "Chưa xong"), active_tab_count)).size(12.0))
                .on_press(Message::SetDownloadFilter(DownloadFilter::Active))
                .padding(Padding::from([5, 11]))
                .style(theme::filter_btn_style(
                    p,
                    self.dl_filter == DownloadFilter::Active,
                )),
            button(text(format!("{} ({})", lang.pick("Completed", "Xong"), done_count)).size(12.0))
                .on_press(Message::SetDownloadFilter(DownloadFilter::Completed))
                .padding(Padding::from([5, 11]))
                .style(theme::filter_btn_style(
                    p,
                    self.dl_filter == DownloadFilter::Completed,
                )),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        let mut right_filters = row![].spacing(6).align_y(Alignment::Center);
        let paused_count = self.downloads.iter().filter(|d| d.status == "paused").count();
        let error_count = self.downloads.iter().filter(|d| d.status == "error").count();
        if active_count > 0 && total_speed > 1.0 {
            right_filters = right_filters.push(text(format_speed(total_speed)).size(11.5).color(p.muted));
        }
        if active_count > 0 || self.downloads.iter().any(|d| d.status == "queued") {
            right_filters = right_filters.push(
                button(text(lang.pick("Pause all", "Tạm dừng tất cả")).size(11.5))
                    .on_press(Message::PauseAllDownloads)
                    .padding(Padding::from([5, 9]))
                    .style(theme::ghost_btn_style(p)),
            );
        }
        if paused_count > 0 {
            right_filters = right_filters.push(
                button(text(lang.pick("Resume all", "Tiếp tục tất cả")).size(11.5))
                    .on_press(Message::ResumeAllDownloads)
                    .padding(Padding::from([5, 9]))
                    .style(theme::ghost_btn_style(p)),
            );
        }
        if error_count > 0 {
            right_filters = right_filters.push(
                button(text(lang.pick("Retry failed", "Thử lại mục lỗi")).size(11.5))
                    .on_press(Message::RetryFailedDownloads)
                    .padding(Padding::from([5, 9]))
                    .style(theme::ghost_btn_style(p)),
            );
        }
        if done_count > 0 {
            right_filters = right_filters.push(
                button(text(lang.pick("Clear completed", "Dọn đã xong")).size(12.0))
                    .on_press(Message::ClearDoneDownloads)
                    .padding(Padding::from([5, 10]))
                    .style(theme::ghost_btn_style(p)),
            );
        }
        if !self.downloads.is_empty() {
            let filters = row![
                left_filters.width(Length::Fill).wrap().vertical_spacing(6),
                right_filters,
            ]
            .spacing(8)
            .align_y(Alignment::Center)
            .width(Length::Fill);
            content = content.push(filters);
        }

        let filtered: Vec<&DownloadItem> = self
            .downloads
            .iter()
            .filter(|d| match self.dl_filter {
                DownloadFilter::All => true,
                DownloadFilter::Active => matches!(
                    d.status.as_str(),
                    "active" | "queued" | "paused" | "error"
                ),
                DownloadFilter::Completed => d.status == "done",
            })
            .collect();

        let wrap_empty_scroll = filtered.is_empty() && self.dl_preview.is_some();
        if filtered.is_empty() {
            let (empty_title, empty_sub) = if self.downloads.is_empty() {
                (
                    lang.pick("No downloads yet", "Chưa có lượt tải nào"),
                    lang.pick(
                        "Paste a link above and press Enter to confirm format.",
                        "Dán link ở trên rồi nhấn Enter để chọn định dạng.",
                    ),
                )
            } else {
                match self.dl_filter {
                    DownloadFilter::Active => (
                        lang.pick("No active downloads", "Không có lượt đang tải"),
                        lang.pick(
                            "All queued or failed items appear here.",
                            "Các mục đang chờ hoặc lỗi sẽ hiện ở đây.",
                        ),
                    ),
                    DownloadFilter::Completed => (
                        lang.pick("No completed downloads", "Chưa có tệp tải xong"),
                        lang.pick(
                            "Finished downloads appear here.",
                            "Các tệp đã hoàn tất sẽ hiện ở đây.",
                        ),
                    ),
                    DownloadFilter::All => (
                        lang.pick("No downloads yet", "Chưa có lượt tải nào"),
                        lang.pick(
                            "Paste a link above and press Enter to confirm format.",
                            "Dán link ở trên rồi nhấn Enter để chọn định dạng.",
                        ),
                    ),
                }
            };
            let empty = container(
                column![
                    text(empty_title).size(13.5).color(p.text),
                    text(empty_sub)
                        .size(12.0)
                        .color(p.muted),
                ]
                .spacing(4)
                .align_x(Alignment::Center),
            )
            .width(Length::Fill)
            .padding(Padding::from([
                if self.dl_preview.is_some() { 18 } else { 48 },
                20,
            ]))
            .center_x(Length::Fill)
            .style(theme::card_style(p));
            content = content.push(empty);
        } else {
            let mut list = Column::new().spacing(10).width(Length::Fill);
            for item in filtered {
                list = list.push(self.view_download_card(item, p));
            }
            content = content.push(
                scrollable(list)
                    .height(Length::Fill)
                    .direction(theme::hidden_scroll_dir())
                    .style(theme::scroll_style(p)),
            );
        }

        if wrap_empty_scroll {
            scrollable(content)
                .height(Length::Fill)
                .direction(theme::hidden_scroll_dir())
                .style(theme::scroll_style(p))
                .into()
        } else {
            content.into()
        }
    }

    fn view_download_preview<'a>(
        &'a self,
        preview: &'a LinkPreview,
        p: theme::Palette,
        content_w: f32,
    ) -> Element<'a, Message> {
        let primary_opts = downloader::primary_options_for_preview(&preview.kind);
        let output_opts =
            downloader::output_options_for_preview(&preview.kind, &self.dl_preview_format);

        let (title, meta, _show_threads, show_playlist) = match &preview.kind {
            LinkKind::DirectFile {
                filename,
                total_bytes,
                accept_ranges,
                is_image,
            } => {
                let kind_label = if *is_image {
                    self.lang.pick("Image", "Ảnh")
                } else {
                    self.lang.pick("Direct file", "Tệp trực tiếp")
                };
                let meta = if *total_bytes > 0 {
                    format!("{} · {}", format_bytes(*total_bytes), kind_label)
                } else {
                    kind_label.into()
                };
                let can_thread = *accept_ranges && (*total_bytes == 0 || *total_bytes >= 1_048_576);
                (filename.as_str(), meta, can_thread, false)
            }
            LinkKind::Media {
                title,
                site,
                duration_secs,
                has_playlist,
                ..
            } => {
                let meta = match duration_secs {
                    Some(d) if *d > 0 => format!("{} · {}", site, format_duration(*d)),
                    _ => site.clone(),
                };
                let toggleable = *has_playlist && !downloader::is_pure_playlist_url(&preview.url);
                (title.as_str(), meta, true, toggleable)
            }
            LinkKind::ImageGallery {
                title,
                site,
                images,
            } => {
                let n = images.len();
                let meta = match self.lang {
                    hustfy_lib::i18n::Lang::Vi => format!("{} · {} ảnh", site, n),
                    hustfy_lib::i18n::Lang::En => {
                        format!("{} · {} image{}", site, n, if n == 1 { "" } else { "s" })
                    }
                };
                (title.as_str(), meta, false, false)
            }
            LinkKind::Ugoira {
                title,
                site,
                frames,
                ..
            } => {
                let meta = match self.lang {
                    hustfy_lib::i18n::Lang::Vi => {
                        format!("{} · Ảnh động ({} khung)", site, frames.len())
                    }
                    hustfy_lib::i18n::Lang::En => {
                        format!("{} · Animation ({} frames)", site, frames.len())
                    }
                };
                (title.as_str(), meta, false, false)
            }
        };

        let mut picker_row = row![].spacing(8).align_y(Alignment::Center);
        if !primary_opts.is_empty() {
            picker_row = picker_row.push(
                pick_list(
                    primary_opts,
                    Some(self.dl_preview_format.clone()),
                    Message::PreviewFormatChanged,
                )
                .text_size(12.0)
                .padding(Padding::from([7, 10]))
                .width(128)
                .style(theme::pick_style(p))
                .menu_style(theme::menu_style(p)),
            );
        }
        if !output_opts.is_empty() {
            picker_row = picker_row.push(
                pick_list(
                    output_opts,
                    Some(self.dl_preview_output.clone()),
                    Message::PreviewOutputChanged,
                )
                .text_size(12.0)
                .padding(Padding::from([7, 10]))
                .width(184)
                .style(theme::pick_style(p))
                .menu_style(theme::menu_style(p)),
            );
        }
        let (download_label, can_confirm_all) = match &preview.kind {
            LinkKind::ImageGallery { images, .. } if images.len() > 1 => {
                let skip_cnt = (0..images.len())
                    .filter(|idx| self.gallery_tile_skip_for_all(*idx))
                    .count();
                let rem = images.len().saturating_sub(skip_cnt);
                if rem == 0 {
                    (self.lang.pick("All handled", "Đã xử lý hết").into(), false)
                } else if skip_cnt > 0 {
                    (
                        format!(
                            "{} ({})",
                            self.lang.pick("Download remaining", "Tải phần còn lại"),
                            rem
                        ),
                        true,
                    )
                } else {
                    (
                        format!(
                            "{} ({})",
                            self.lang.pick("Download all", "Tải tất cả"),
                            images.len()
                        ),
                        true,
                    )
                }
            }
            _ => (self.lang.pick("Download", "Tải xuống").into(), true),
        };
        let mut btn_row = row![].spacing(8).align_y(Alignment::Center);
        if show_playlist {
            btn_row = btn_row.push(
                button(text(self.lang.pick("Playlist", "Danh sách phát")).size(12.0))
                    .on_press(Message::TogglePlaylist)
                    .padding(Padding::from([7, 11]))
                    .style(theme::filter_btn_style(p, self.dl_playlist)),
            );
        }
        btn_row = btn_row
            .push(
                button(text(download_label).size(12.5))
                    .on_press_maybe((can_confirm_all && !self.dl_starting).then_some(Message::ConfirmDownload))
                    .padding(Padding::from([8, 16]))
                    .style(theme::primary_btn_style(p)),
            )
            .push(
                button(icons::close(12.0, p.muted))
                    .on_press_maybe((!self.dl_starting).then_some(Message::ClearPreview))
                    .padding(Padding::from([7, 8]))
                    .style(theme::ghost_btn_style(p)),
            );

        let action_area: Element<'a, Message> = if content_w < 720.0 {
            column![picker_row, btn_row]
                .spacing(8)
                .width(Length::Fill)
                .into()
        } else {
            row![picker_row, btn_row]
                .spacing(8)
                .align_y(Alignment::Center)
                .into()
        };

        let title_col = column![
            text(title)
                .size(13.5)
                .color(p.text)
                .wrapping(text::Wrapping::WordOrGlyph),
            text(meta).size(11.5).color(p.muted),
        ]
        .spacing(3)
        .width(Length::Fill);

        let header: Element<'a, Message> = if content_w < 780.0 {
            column![title_col, action_area]
                .spacing(8)
                .width(Length::Fill)
                .into()
        } else {
            row![title_col, action_area]
                .spacing(8)
                .align_y(Alignment::Center)
                .into()
        };

        let body: Element<'a, Message> = match &preview.kind {
            LinkKind::ImageGallery { images, .. } if images.len() > 1 => {
                let cols: usize = if content_w >= 960.0 {
                    5
                } else if content_w >= 740.0 {
                    4
                } else {
                    3
                };
                let gap = 10.0_f32;
                let inner_w = (content_w - 28.0).max(240.0);
                let cell_w = ((inner_w - gap * (cols.saturating_sub(1) as f32)) / cols as f32)
                    .floor()
                    .max(96.0);
                let thumb_h = cell_w.clamp(96.0, 170.0);

                let mut grid = Column::new().spacing(gap).width(Length::Fill);
                let indices: Vec<usize> = (0..images.len()).collect();
                for chunk in indices.chunks(cols) {
                    let mut grid_row = row![].spacing(gap).width(Length::Fill);
                    for &idx in chunk {
                        let thumb_base: Element<'a, Message> = match self.dl_gallery_thumbs.get(idx)
                        {
                            Some(GalleryThumbState::Ready(handle)) => container(
                                iced_image::Image::new(handle.clone())
                                    .width(Length::Fill)
                                    .height(Length::Fixed(thumb_h))
                                    .content_fit(iced::ContentFit::Contain),
                            )
                            .width(Length::Fill)
                            .height(Length::Fixed(thumb_h))
                            .center_x(Length::Fill)
                            .center_y(Length::Fixed(thumb_h))
                            .style(theme::gallery_thumb_bg_style(p))
                            .into(),
                            _ => container(icons::image_icon(22.0, p.muted))
                                .width(Length::Fill)
                                .height(Length::Fixed(thumb_h))
                                .center_x(Length::Fill)
                                .center_y(Length::Fixed(thumb_h))
                                .style(theme::gallery_thumb_bg_style(p))
                                .into(),
                        };
                        let badge = container(
                            container(text(format!("{}", idx + 1)).size(11.0).color(iced::Color::WHITE))
                                .padding(Padding::from([2, 7]))
                                .style(theme::gallery_badge_style()),
                        )
                        .padding(Padding::new(6.0));
                        let thumb_box = stack![thumb_base, badge]
                            .width(Length::Fill)
                            .height(Length::Fixed(thumb_h));

                        let dl_item = self
                            .dl_gallery_started
                            .get(&idx)
                            .and_then(|id| self.downloads.iter().find(|d| &d.id == id));
                        let btn_el: Element<'a, Message> = if self.dl_gallery_starting.contains(&idx) {
                            button(
                                text(self.lang.pick("Downloading...", "Đang tải..."))
                                    .size(11.5)
                                    .color(p.muted)
                                    .align_x(Alignment::Center)
                                    .width(Length::Fill),
                            )
                            .padding(Padding::from([6, 8]))
                            .width(Length::Fill)
                            .style(theme::secondary_btn_style(p))
                            .into()
                        } else {
                            match dl_item {
                            Some(d) if matches!(d.status.as_str(), "active" | "queued") => button(
                                text(self.lang.pick("Downloading...", "Đang tải..."))
                                    .size(11.5)
                                    .color(p.muted)
                                    .align_x(Alignment::Center)
                                    .width(Length::Fill),
                            )
                            .padding(Padding::from([6, 8]))
                            .width(Length::Fill)
                            .style(theme::secondary_btn_style(p))
                            .into(),
                            Some(d)
                                if d.status == "done"
                                    && !d.file_path.is_empty()
                                    && self.missing_paths.contains(&d.file_path) =>
                            {
                                button(
                                    text(self.lang.pick("Deleted · Retry", "Đã xóa · Tải lại"))
                                        .size(11.5)
                                        .color(p.error_fg)
                                        .align_x(Alignment::Center)
                                        .width(Length::Fill),
                                )
                                .on_press_maybe((!self.dl_starting).then_some(Message::DownloadGalleryImage(idx)))
                                .padding(Padding::from([6, 8]))
                                .width(Length::Fill)
                                .style(theme::secondary_btn_style(p))
                                .into()
                            }
                            Some(d) if d.status == "done" && !d.file_path.is_empty() => button(
                                text(self.lang.pick("Saved", "Đã lưu"))
                                    .size(11.5)
                                    .color(p.success)
                                    .align_x(Alignment::Center)
                                    .width(Length::Fill),
                            )
                            .on_press(Message::OpenPath(d.file_path.clone()))
                            .padding(Padding::from([6, 8]))
                            .width(Length::Fill)
                            .style(theme::secondary_btn_style(p))
                            .into(),
                            Some(d) if d.status == "paused" => button(
                                text(self.lang.pick("Paused · Resume", "Tạm dừng · Tiếp tục"))
                                    .size(11.5)
                                    .color(p.text)
                                    .align_x(Alignment::Center)
                                    .width(Length::Fill),
                            )
                            .on_press_maybe((!self.dl_starting).then_some(Message::DownloadGalleryImage(idx)))
                            .padding(Padding::from([6, 8]))
                            .width(Length::Fill)
                            .style(theme::secondary_btn_style(p))
                            .into(),
                            Some(d) if d.status == "error" => button(
                                text(self.lang.pick("Retry", "Thử lại"))
                                    .size(11.5)
                                    .color(p.error_fg)
                                    .align_x(Alignment::Center)
                                    .width(Length::Fill),
                            )
                            .on_press_maybe((!self.dl_starting).then_some(Message::DownloadGalleryImage(idx)))
                            .padding(Padding::from([6, 8]))
                            .width(Length::Fill)
                            .style(theme::secondary_btn_style(p))
                            .into(),
                            _ => button(
                                text(self.lang.pick("Download", "Tải xuống"))
                                    .size(11.5)
                                    .align_x(Alignment::Center)
                                    .width(Length::Fill),
                            )
                            .on_press_maybe((!self.dl_starting).then_some(Message::DownloadGalleryImage(idx)))
                            .padding(Padding::from([6, 8]))
                            .width(Length::Fill)
                            .style(theme::primary_btn_style(p))
                            .into(),
                        }
                        };

                        let card = column![thumb_box, btn_el].spacing(6).width(Length::Fill);
                        grid_row = grid_row.push(card);
                    }
                    for _ in chunk.len()..cols {
                        grid_row = grid_row.push(space::horizontal().width(Length::Fill));
                    }
                    grid = grid.push(grid_row);
                }

                let header_est = if content_w < 780.0 { 136.0 } else { 88.0 };
                let err_est = if self.dl_error.is_some() { 68.0 } else { 0.0 };
                let max_grid_h = (self.viewport_height - 193.0 - header_est - err_est - 76.0)
                    .clamp(96.0, 380.0);
                let grid_scroll = container(
                    scrollable(grid)
                        .height(Length::Shrink)
                        .direction(scrollable::Direction::Vertical(
                            scrollable::Scrollbar::new().width(5).scroller_width(5),
                        ))
                        .style(theme::scroll_style(p)),
                )
                .max_height(max_grid_h)
                .width(Length::Fill);

                column![header, grid_scroll]
                    .spacing(12)
                    .width(Length::Fill)
                    .into()
            }
            _ => header,
        };

        container(body)
            .padding(Padding::from([12, 14]))
            .width(Length::Fill)
            .style(theme::card_style(p))
            .into()
    }

    fn view_download_card<'a>(
        &'a self,
        item: &'a DownloadItem,
        p: theme::Palette,
    ) -> Element<'a, Message> {
        let is_deleted = item.status == "done"
            && !item.file_path.is_empty()
            && self.missing_paths.contains(&item.file_path);
        let is_copied = self
            .copied_dl
            .as_ref()
            .map(|(cid, _)| cid == &item.id)
            .unwrap_or(false);
        let copy_btn = icon_tooltip(
            button(if is_copied {
                icons::check(13.0, p.success)
            } else {
                icons::copy(13.0, p.muted)
            })
            .on_press(Message::CopyDownloadUrl {
                id: item.id.clone(),
                url: item.url.clone(),
            })
            .padding(Padding::from([6, 8]))
            .style(theme::ghost_btn_style(p)),
            if is_copied {
                self.lang.pick("Copied!", "Đã chép!")
            } else {
                self.lang.pick("Copy URL", "Sao chép liên kết")
            },
            p,
            tooltip::Position::Top,
        );

        let mut actions = row![copy_btn].spacing(6).align_y(Alignment::Center);
        match item.status.as_str() {
            "active" | "queued" => {
                actions = actions.push(
                    button(
                        row![
                            icons::pause(12.0, p.text),
                            text(self.lang.pick("Pause", "Tạm dừng")).size(12.0)
                        ]
                            .spacing(4)
                            .align_y(Alignment::Center),
                    )
                    .on_press(Message::PauseDownload(item.id.clone()))
                    .padding(Padding::from([5, 10]))
                    .style(theme::secondary_btn_style(p)),
                );
            }
            "paused" => {
                actions = actions.push(
                    button(
                        row![
                            icons::play(12.0, p.text),
                            text(self.lang.pick("Resume", "Tiếp tục")).size(12.0)
                        ]
                            .spacing(4)
                            .align_y(Alignment::Center),
                    )
                    .on_press(Message::ResumeDownload(item.id.clone()))
                    .padding(Padding::from([5, 10]))
                    .style(theme::secondary_btn_style(p)),
                );
            }
            "error" => {
                actions = actions.push(
                    button(
                        row![
                            icons::refresh(12.0, p.text),
                            text(self.lang.pick("Retry", "Thử lại")).size(12.0)
                        ]
                            .spacing(4)
                            .align_y(Alignment::Center),
                    )
                    .on_press(Message::ResumeDownload(item.id.clone()))
                    .padding(Padding::from([5, 10]))
                    .style(theme::secondary_btn_style(p)),
                );
            }
            "done" if is_deleted => {
                actions = actions.push(icon_tooltip(
                    button(icons::refresh(13.0, p.text))
                        .on_press(Message::ResumeDownload(item.id.clone()))
                        .padding(Padding::from([6, 9]))
                        .style(theme::secondary_btn_style(p)),
                    self.lang.pick("Redownload file", "Tải lại tệp"),
                    p,
                    tooltip::Position::Top,
                ));
            }
            "done" if !item.file_path.is_empty() => {
                // Multi-image galleries open the folder cleanly rather than silently editing image #1.
                let is_gallery = item.engine.starts_with("Image Gallery");
                let is_file = !item.playlist && !is_gallery && !is_deleted;
                if is_file && Self::is_image_handoff_path(&item.file_path) {
                    actions = actions.push(icon_tooltip(
                        button(text(self.lang.pick("Edit", "Chỉnh sửa")).size(11.0))
                            .on_press(Message::HandoffToImage(item.file_path.clone()))
                            .padding(Padding::from([5, 8]))
                            .style(theme::secondary_btn_style(p)),
                        self.lang.pick("Open in Image tools", "Mở trong mục Ảnh"),
                        p,
                        tooltip::Position::Top,
                    ));
                } else if is_file && video_tools::is_video_path(std::path::Path::new(&item.file_path)) {
                    actions = actions.push(icon_tooltip(
                        button(text(self.lang.pick("Edit", "Chỉnh sửa")).size(11.0))
                            .on_press(Message::HandoffToVideo(item.file_path.clone()))
                            .padding(Padding::from([5, 8]))
                            .style(theme::secondary_btn_style(p)),
                        self.lang.pick("Open in Video Editor", "Mở trong mục Video"),
                        p,
                        tooltip::Position::Top,
                    ));
                }
                if is_file {
                    actions = actions.push(icon_tooltip(
                        button(text(self.lang.pick("Convert", "Chuyển")).size(11.0))
                            .on_press(Message::HandoffToConverter(item.file_path.clone()))
                            .padding(Padding::from([5, 8]))
                            .style(theme::secondary_btn_style(p)),
                        self.lang.pick("Send to Convert", "Gửi sang Chuyển đổi"),
                        p,
                        tooltip::Position::Top,
                    ));
                    if downloader::is_safe_direct_open_path(&item.file_path) {
                        actions = actions.push(icon_tooltip(
                            button(icons::external_link(13.5, p.text))
                                .on_press(Message::OpenFile(item.file_path.clone()))
                                .padding(Padding::from([6, 9]))
                                .style(theme::secondary_btn_style(p)),
                            self.lang.pick("Open file", "Mở tệp"),
                            p,
                            tooltip::Position::Top,
                        ));
                    }
                }
                actions = actions.push(icon_tooltip(
                    button(icons::folder(14.0, p.text))
                        .on_press(Message::OpenPath(item.file_path.clone()))
                        .padding(Padding::from([6, 9]))
                        .style(theme::secondary_btn_style(p)),
                    self.lang.pick("Open file location", "Mở thư mục"),
                    p,
                    tooltip::Position::Top,
                ));
            }
            _ => {}
        }
        let remove_tip = if matches!(item.status.as_str(), "active" | "queued" | "paused") {
            self.lang.pick("Cancel & remove", "Hủy & xóa")
        } else {
            self.lang.pick("Remove from list", "Xóa khỏi danh sách")
        };
        actions = actions.push(icon_tooltip(
            button(icons::close(12.0, p.muted))
                .on_press(Message::RemoveDownload(item.id.clone()))
                .padding(Padding::from([6, 8]))
                .style(theme::ghost_btn_style(p)),
            remove_tip,
            p,
            tooltip::Position::Top,
        ));

        if item.status == "done" {
            let size_bytes = if item.total_bytes > 0 {
                item.total_bytes
            } else {
                item.downloaded_bytes
            };
            let mut summary_row = row![].spacing(6).align_y(Alignment::Center);
            if !item.format.is_empty() && item.format != "Direct HTTP" {
                let clean_fmt = downloader::normalize_quality_pref(&item.format);
                let shown_fmt = if item.format.contains(" (~") {
                    item.format
                        .split(" (~")
                        .enumerate()
                        .map(|(i, s)| {
                            if i == 0 {
                                s.to_string()
                            } else {
                                s.split_once(')').map(|(_, r)| r.to_string()).unwrap_or_default()
                            }
                        })
                        .collect::<String>()
                } else {
                    clean_fmt
                };
                summary_row = summary_row.push(
                    container(text(shown_fmt).size(10.0).color(p.muted))
                        .padding(Padding::from([1, 6]))
                        .style(theme::pill_style(p)),
                );
            }
            if size_bytes > 0 {
                summary_row = summary_row.push(
                    text(format!("{} ·", format_bytes(size_bytes)))
                        .size(11.5)
                        .color(p.muted),
                );
            }
            summary_row = summary_row.push(if is_deleted {
                text(self.lang.pick("Deleted", "Đã xóa")).size(11.5).color(p.error_fg)
            } else {
                text(self.lang.pick("Completed", "Hoàn tất")).size(11.5).color(p.success)
            });
            let done_row = row![
                column![
                    text(item.title.as_str())
                        .size(13.5)
                        .color(if is_deleted { p.muted } else { p.text })
                        .wrapping(text::Wrapping::WordOrGlyph),
                    summary_row.wrap().vertical_spacing(4),
                ]
                .spacing(3)
                .width(Length::Fill),
                actions,
            ]
            .spacing(12)
            .align_y(Alignment::Center);

            return container(done_row)
                .padding(Padding::from([12, 14]))
                .width(Length::Fill)
                .style(theme::card_style(p))
                .into();
        }

        let top = row![
            text(item.title.as_str())
                .size(13.5)
                .color(p.text)
                .wrapping(text::Wrapping::WordOrGlyph)
                .width(Length::Fill),
            actions,
        ]
        .spacing(12)
        .align_y(Alignment::Center);

        let total_str = if item.total_bytes > 0 {
            format_bytes(item.total_bytes)
        } else {
            "—".into()
        };
        let status_label = match item.status.as_str() {
            "active" => {
                let speed = format_speed(item.speed_bps);
                let remaining = item.total_bytes.saturating_sub(item.downloaded_bytes);
                let speed_eta = match format_eta(remaining, item.speed_bps) {
                    Some(eta) if item.total_bytes > 0 => format!("{} · {}", speed, eta),
                    _ => speed,
                };
                match item.stage.as_deref() {
                    Some(st) if item.speed_bps <= 1.0 => {
                        hustfy_lib::i18n::localize_stage(self.lang, st)
                    }
                    Some(st) => format!(
                        "{} · {}",
                        hustfy_lib::i18n::localize_stage(self.lang, st),
                        speed_eta
                    ),
                    None => speed_eta,
                }
            }
            "queued" => self.lang.pick("Queued", "Đang chờ").into(),
            "paused" => self.lang.pick("Paused", "Đã tạm dừng").into(),
            "error" => self.lang.pick("Failed", "Thất bại").into(),
            other => other.to_string(),
        };

        let meta = row![
            text(format!(
                "{} / {} ({:.0}%)",
                format_bytes(item.downloaded_bytes),
                total_str,
                item.progress.clamp(0.0, 100.0)
            ))
            .size(11.5)
            .color(p.muted),
            space::horizontal(),
            text(status_label).size(11.5).color(if item.status == "error" {
                p.error_fg
            } else {
                p.muted
            }),
        ]
        .align_y(Alignment::Center);

        let bar_color = if item.status == "error" {
            p.error_fg
        } else if item.status == "paused" {
            p.muted
        } else {
            p.text
        };
        let mut card = column![
            top,
            progress_bar(0.0..=100.0, item.progress.clamp(0.0, 100.0) as f32)
                .girth(5.0)
                .style(theme::progress_color_style(p, bar_color)),
            meta,
        ]
        .spacing(8)
        .width(Length::Fill);

        if let Some(err) = &item.error {
            let needs_signin = downloader::error_needs_signin(err);
            let shown_err = hustfy_lib::i18n::friendly_error(self.lang, err);
            let mut er = row![text(shown_err)
                .size(11.5)
                .color(p.error_fg)
                .wrapping(text::Wrapping::WordOrGlyph)
                .width(Length::Fill)]
            .spacing(8)
            .align_y(Alignment::Center);
            if needs_signin {
                er = er.push(
                    button(
                        row![
                            icons::lock(11.5, p.text),
                            text(self.lang.pick("Sign in", "Đăng nhập")).size(11.0),
                        ]
                        .spacing(5)
                        .align_y(Alignment::Center),
                    )
                    .on_press_maybe((!self.signin_active).then_some(
                        Message::OpenSignInForDownload {
                            id: item.id.clone(),
                            url: item.url.clone(),
                        },
                    ))
                    .padding(Padding::from([4, 9]))
                    .style(theme::secondary_btn_style(p)),
                );
            }
            card = card.push(
                container(er)
                    .padding(Padding::from([6, 10]))
                    .width(Length::Fill)
                    .style(theme::error_box_style(p)),
            );
        }

        container(card)
            .padding(Padding::from([12, 14]))
            .width(Length::Fill)
            .style(theme::card_style(p))
            .into()
    }

    fn view_converter(&self, p: theme::Palette, content_w: f32) -> Element<'_, Message> {
        let lang = self.lang;
        let mut drop_col = column![
            icons::upload(20.0, if self.drag_hover { p.text } else { p.muted }),
            text(if self.drag_hover {
                lang.pick("Release to add files", "Thả để thêm tệp")
            } else {
                lang.pick("Drop files here to convert locally", "Kéo thả tệp vào đây để chuyển đổi")
            })
            .size(14.0)
            .color(p.text),
        ]
        .spacing(8)
        .align_x(Alignment::Center);
        if self.jobs.is_empty() && !self.drag_hover {
            drop_col = drop_col.push(
                text(lang.pick(
                    "Images · Video & Audio · PDF & Office · Data · Archives",
                    "Ảnh · Video & Âm thanh · PDF & Office · Dữ liệu · Tệp nén",
                ))
                    .size(11.5)
                    .color(p.muted),
            );
        }
        drop_col = drop_col.push(space::vertical().height(4)).push(
            button(text(lang.pick("Choose Files", "Chọn tệp")).size(12.5))
                .on_press_maybe((!self.conv_picking).then_some(Message::PickConverterFiles))
                .padding(Padding::from([8, 18]))
                .style(theme::primary_btn_style(p)),
        );

        let drop_zone: Element<'_, Message> = if self.jobs.is_empty() {
            let drop_box = container(drop_col)
                .padding(Padding::from([36, 24]))
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .style(theme::dropzone_style(p, self.drag_hover));
            if self.conv_picking {
                drop_box.into()
            } else {
                mouse_area(drop_box)
                    .on_press(Message::PickConverterFiles)
                    .interaction(iced::mouse::Interaction::Pointer)
                    .into()
            }
        } else {
            let strip = container(
                row![
                    icons::upload(15.0, if self.drag_hover { p.text } else { p.muted }),
                    text(if self.drag_hover {
                        lang.pick("Release to add files", "Thả để thêm tệp")
                    } else {
                        lang.pick("Drop more files anywhere to add", "Kéo thả thêm tệp vào bất kỳ đâu")
                    })
                    .size(12.0)
                    .color(p.muted)
                    .width(Length::Fill),
                    button(text(lang.pick("+ Add files", "+ Thêm tệp")).size(12.0))
                        .on_press_maybe((!self.conv_picking).then_some(Message::PickConverterFiles))
                        .padding(Padding::from([5, 12]))
                        .style(theme::secondary_btn_style(p)),
                ]
                .spacing(10)
                .align_y(Alignment::Center),
            )
            .padding(Padding::from([10, 14]))
            .width(Length::Fill)
            .style(theme::dropzone_style(p, self.drag_hover));
            strip.into()
        };

        let ready_count = self
            .jobs
            .iter()
            .filter(|j| j.status == "ready" && j.engine_ready)
            .count();
        let done_count = self.jobs.iter().filter(|j| j.status == "done").count();

        // Offer batch target picker when 2+ non-active jobs share a compatible target format.
        let mut target_counts: HashMap<&str, usize> = HashMap::new();
        let mut target_order: Vec<&str> = Vec::new();
        for job in &self.jobs {
            if matches!(job.status.as_str(), "converting" | "queued" | "done") {
                continue;
            }
            for t in &job.targets {
                let entry = target_counts.entry(t.as_str()).or_insert(0);
                if *entry == 0 {
                    target_order.push(t.as_str());
                }
                *entry += 1;
            }
        }
        let batch_targets: Vec<String> = target_order
            .into_iter()
            .filter(|t| target_counts.get(t).copied().unwrap_or(0) >= 2)
            .map(|t| t.to_uppercase())
            .collect();

        let conv_active_count = self
            .jobs
            .iter()
            .filter(|j| matches!(j.status.as_str(), "converting" | "queued"))
            .count();
        let conv_error_count = self.jobs.iter().filter(|j| j.status == "error").count();
        let mut count_parts = vec![format!(
            "{} {}",
            self.jobs.len(),
            if lang == Lang::Vi {
                "tệp"
            } else if self.jobs.len() == 1 {
                "file"
            } else {
                "files"
            }
        )];
        if ready_count > 0 {
            count_parts.push(format!("{} {}", ready_count, lang.pick("ready", "sẵn sàng")));
        }
        if done_count > 0 {
            count_parts.push(format!("{} {}", done_count, lang.pick("done", "xong")));
        }
        if conv_error_count > 0 {
            count_parts.push(format!("{} {}", conv_error_count, lang.pick("failed", "lỗi")));
        }
        let mut summary_bar = row![text(count_parts.join(" · ")).size(12.0).color(p.muted)]
            .spacing(8)
            .align_y(Alignment::Center);
        summary_bar = summary_bar.push(icon_tooltip(
            button(icons::folder(13.5, p.text))
                .on_press(Message::OpenPath(self.download_dir.clone()))
                .padding(Padding::from([5, 8]))
                .style(theme::secondary_btn_style(p)),
            lang.pick("Open output folder", "Mở thư mục lưu"),
            p,
            tooltip::Position::Bottom,
        ));
        if !batch_targets.is_empty() {
            summary_bar = summary_bar.push(
                pick_list(batch_targets, None::<String>, |upper| {
                    Message::SetAllConverterTargets(upper.to_ascii_lowercase())
                })
                .placeholder(lang.pick("All to…", "Tất cả sang…"))
                .text_size(12.0)
                .padding(Padding::from([5, 10]))
                .width(142)
                .style(theme::pick_style(p))
                .menu_style(theme::menu_style(p)),
            );
        }
        let has_preset_target = self.jobs.iter().any(|j| {
            matches!(
                j.to_ext.as_str(),
                "mp4" | "mkv" | "mov" | "webm" | "avi" | "mp3" | "aac" | "m4a" | "ogg" | "opus" | "jpg" | "webp" | "avif" | "gif"
            )
        });
        if has_preset_target {
            let preset_opts: Vec<String> = vec![
                lang.pick("Lossless", "Chất lượng gốc").to_string(),
                lang.pick("Balanced", "Cân bằng").to_string(),
                lang.pick("Small", "Nhỏ gọn").to_string(),
            ];
            let cur_preset = match self.conv_preset.as_str() {
                "balanced" => lang.pick("Balanced", "Cân bằng"),
                "small" => lang.pick("Small", "Nhỏ gọn"),
                _ => lang.pick("Lossless", "Chất lượng gốc"),
            };
            summary_bar = summary_bar.push(
                pick_list(
                    preset_opts,
                    Some(cur_preset.to_string()),
                    Message::ConvPresetChanged,
                )
                .text_size(12.0)
                .padding(Padding::from([5, 10]))
                .width(144)
                .style(theme::pick_style(p))
                .menu_style(theme::menu_style(p)),
            );
        }
        if conv_active_count > 0 {
            summary_bar = summary_bar.push(
                button(text(lang.pick("Cancel all", "Hủy tất cả")).size(12.0))
                    .on_press(Message::CancelAllConverterJobs)
                    .padding(Padding::from([6, 10]))
                    .style(theme::danger_btn_style(p)),
            );
        }
        if conv_error_count > 0 {
            summary_bar = summary_bar.push(
                button(text(lang.pick("Retry failed", "Thử lại mục lỗi")).size(12.0))
                    .on_press(Message::RetryFailedConverterJobs)
                    .padding(Padding::from([6, 10]))
                    .style(theme::ghost_btn_style(p)),
            );
        }
        if done_count > 0 && done_count < self.jobs.len() {
            summary_bar = summary_bar.push(
                button(text(lang.pick("Clear done", "Dọn đã xong")).size(12.0))
                    .on_press(Message::ClearDoneConverterJobs)
                    .padding(Padding::from([6, 10]))
                    .style(theme::ghost_btn_style(p)),
            );
        }
        summary_bar = summary_bar
            .push(
                button(text(lang.pick("Clear all", "Xóa tất cả")).size(12.0))
                    .on_press_maybe(
                        (!self.jobs.is_empty() && conv_active_count == 0)
                            .then_some(Message::ClearAllConverterJobs),
                    )
                    .padding(Padding::from([6, 10]))
                    .style(theme::ghost_btn_style(p)),
            )
            .push(
                button(text(lang.pick("Convert All", "Chuyển tất cả")).size(12.0))
                    .on_press_maybe((ready_count > 0).then_some(Message::ConvertAllJobs))
                    .padding(Padding::from([6, 12]))
                    .style(theme::primary_btn_style(p)),
            );

        let mut content = Column::new()
            .spacing(12)
            .width(Length::Fill)
            .height(Length::Fill);
        content = content.push(drop_zone);

        if let Some(err) = &self.conv_error {
            content = content.push(
                container(
                    row![
                        icons::alert(14.0, p.error_fg),
                        text(hustfy_lib::i18n::friendly_error(lang, err))
                            .size(12.0)
                            .color(p.error_fg)
                            .width(Length::Fill)
                            .wrapping(text::Wrapping::WordOrGlyph),
                        button(icons::close(11.0, p.error_fg))
                            .on_press(Message::DismissConvError)
                            .padding(Padding::from([2, 4]))
                            .style(theme::ghost_btn_style(p)),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                )
                .padding(Padding::from([8, 12]))
                .width(Length::Fill)
                .style(theme::error_box_style(p)),
            );
        }

        if !self.jobs.is_empty() {
            content = content.push(summary_bar.wrap().vertical_spacing(6));
        }
        if let Some(note) = &self.conv_drop_note {
            content = content.push(text(note.as_str()).size(11.5).color(p.muted));
        }

        if !self.jobs.is_empty() {
            let mut name_counts: HashMap<&str, usize> = HashMap::new();
            for j in &self.jobs {
                *name_counts.entry(j.name.as_str()).or_insert(0) += 1;
            }
            let narrow = content_w < 680.0;
            let mut list = Column::new().spacing(8).width(Length::Fill);
            for job in &self.jobs {
                let show_parent = name_counts.get(job.name.as_str()).copied().unwrap_or(0) > 1;
                list = list.push(self.view_converter_job(job, p, show_parent, narrow));
            }
            content = content.push(
                scrollable(list)
                    .height(Length::Fill)
                    .direction(theme::hidden_scroll_dir())
                    .style(theme::scroll_style(p)),
            );
        }

        // Show install progress for LibreOffice/FFmpeg with cancel button, or Office hint when missing.
        if let Some(ref tool) = self.installing_tool {
            let stg = hustfy_lib::i18n::localize_stage(lang, &self.tool_install_stage);
            let label = if self.tool_install_progress >= 0.0 {
                format!(
                    "{} · {} {:.0}%",
                    tool,
                    stg,
                    self.tool_install_progress.clamp(0.0, 100.0)
                )
            } else {
                format!("{} · {}", tool, stg)
            };
            let mut bar = row![space::horizontal(), text(label).size(11.0).color(p.muted)]
                .spacing(8)
                .align_y(Alignment::Center)
                .width(Length::Fill);
            if self.tool_install_progress >= 0.0 {
                bar = bar.push(
                    container(
                        progress_bar(0.0..=100.0, self.tool_install_progress.clamp(0.0, 100.0))
                            .girth(4)
                            .style(theme::progress_style(p)),
                    )
                    .width(106),
                );
            }
            let cancelling = self.tool_install_stage == "Cancelling...";
            bar = bar.push(
                button(text(lang.pick("Cancel", "Hủy")).size(11.0).color(p.muted))
                    .on_press_maybe((!cancelling).then_some(Message::CancelToolInstall))
                    .padding(Padding::from([2, 8]))
                    .style(theme::ghost_btn_style(p)),
            );
            content = content.push(bar);
        } else if self.jobs.iter().any(|j| j.engine == "Office" && !j.engine_ready) {
            if let Some(hint) = self.office_hint_label() {
                let shown_hint = if hint.contains("Some Office") {
                    lang.pick(
                        "Some Office apps missing · Install LibreOffice",
                        "Thiếu một số ứng dụng Office · Cài LibreOffice",
                    )
                } else {
                    lang.pick(
                        "MS Office not detected · Install LibreOffice",
                        "Chưa có MS Office · Cài LibreOffice",
                    )
                };
                let note = row![
                    space::horizontal(),
                    button(text(shown_hint).size(11.0).color(p.muted))
                        .on_press(Message::InstallEngine("Office".into()))
                        .padding(Padding::from([3, 8]))
                        .style(theme::ghost_btn_style(p)),
                ]
                .width(Length::Fill);
                content = content.push(note);
            }
        }

        content.into()
    }

    fn view_converter_job<'a>(
        &'a self,
        job: &'a ConverterJob,
        p: theme::Palette,
        show_parent: bool,
        narrow: bool,
    ) -> Element<'a, Message> {
        let id_for_pick = job.id.clone();
        let is_active = matches!(job.status.as_str(), "converting" | "queued");
        let is_deleted = job.status == "done"
            && !job.output_path.is_empty()
            && self.missing_paths.contains(&job.output_path);
        // User Decision A2: only show same-format targets (e.g. mp4->mp4) when preset != "lossless".
        let target_options: Vec<String> = job
            .targets
            .iter()
            .filter(|t| self.conv_preset != "lossless" || *t != &job.from_ext || *t == &job.to_ext)
            .map(|t| t.to_uppercase())
            .collect();
        let selected_target = Some(job.to_ext.to_uppercase());

        let action_btn: Element<'_, Message> = match job.status.as_str() {
            "converting" => {
                let label = match job.progress {
                    Some(pct) => format!(
                        "{} {:.0}%",
                        self.lang.pick("Converting...", "Đang chuyển..."),
                        pct.floor().clamp(0.0, 99.0)
                    ),
                    None => self.lang.pick("Converting...", "Đang chuyển...").into(),
                };
                row![
                    text(label).size(12.0).color(p.muted),
                    button(text(self.lang.pick("Cancel", "Hủy")).size(11.5))
                        .on_press(Message::CancelConvertJob(job.id.clone()))
                        .padding(Padding::from([5, 10]))
                        .style(theme::secondary_btn_style(p)),
                ]
                .spacing(8)
                .align_y(Alignment::Center)
                .into()
            }
            "queued" => row![
                text(self.lang.pick("Queued", "Đang chờ")).size(12.0).color(p.muted),
                button(text(self.lang.pick("Cancel", "Hủy")).size(11.5))
                    .on_press(Message::CancelConvertJob(job.id.clone()))
                    .padding(Padding::from([5, 10]))
                    .style(theme::secondary_btn_style(p)),
            ]
            .spacing(8)
            .align_y(Alignment::Center)
            .into(),
            "done" if is_deleted => row![
                text(self.lang.pick("Deleted", "Đã xóa")).size(12.0).color(p.error_fg),
                button(text(self.lang.pick("Retry", "Thử lại")).size(12.0))
                    .on_press(Message::StartConvertJob(job.id.clone()))
                    .padding(Padding::from([6, 12]))
                    .style(theme::secondary_btn_style(p)),
            ]
            .spacing(8)
            .align_y(Alignment::Center)
            .into(),
            "done" if !job.output_path.is_empty() => {
                let mut done_row = row![]
                    .spacing(6)
                    .align_y(Alignment::Center);
                done_row = done_row.push(icon_tooltip(
                    button(icons::refresh(13.0, p.text))
                        .on_press(Message::StartConvertJob(job.id.clone()))
                        .padding(Padding::from([6, 8]))
                        .style(theme::ghost_btn_style(p)),
                    self.lang.pick("Re-convert", "Chuyển lại"),
                    p,
                    tooltip::Position::Top,
                ));
                let out_ext_low = std::path::Path::new(&job.output_path)
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase())
                    .unwrap_or_default();
                let is_actual_image = out_ext_low != "pdf" && Self::is_image_handoff_path(&job.output_path);
                if !is_deleted && is_actual_image {
                    done_row = done_row.push(icon_tooltip(
                        button(text(self.lang.pick("Edit", "Chỉnh sửa")).size(11.0))
                            .on_press(Message::HandoffToImage(job.output_path.clone()))
                            .padding(Padding::from([5, 8]))
                            .style(theme::secondary_btn_style(p)),
                        self.lang.pick("Open in Image tools", "Mở trong mục Ảnh"),
                        p,
                        tooltip::Position::Top,
                    ));
                } else if !is_deleted
                    && video_tools::is_video_path(std::path::Path::new(&job.output_path))
                {
                    done_row = done_row.push(icon_tooltip(
                        button(text(self.lang.pick("Edit", "Chỉnh sửa")).size(11.0))
                            .on_press(Message::HandoffToVideo(job.output_path.clone()))
                            .padding(Padding::from([5, 8]))
                            .style(theme::secondary_btn_style(p)),
                        self.lang.pick("Open in Video Editor", "Mở trong mục Video"),
                        p,
                        tooltip::Position::Top,
                    ));
                }
                if !is_deleted {
                    done_row = done_row.push(icon_tooltip(
                        button(icons::external_link(13.5, p.text))
                            .on_press(Message::OpenFile(job.output_path.clone()))
                            .padding(Padding::from([6, 9]))
                            .style(theme::secondary_btn_style(p)),
                        self.lang.pick("Open file", "Mở tệp"),
                        p,
                        tooltip::Position::Top,
                    ));
                }
                done_row
                    .push(icon_tooltip(
                        button(icons::folder(14.0, p.text))
                            .on_press(Message::OpenPath(job.output_path.clone()))
                            .padding(Padding::from([6, 9]))
                            .style(theme::secondary_btn_style(p)),
                        self.lang.pick("Open file location", "Mở thư mục"),
                        p,
                        tooltip::Position::Top,
                    ))
                    .into()
            }
            "done" => text(self.lang.pick("Done", "Hoàn tất")).size(12.0).color(p.success).into(),
            "error" => row![
                text(self.lang.pick("Failed", "Thất bại")).size(12.0).color(p.error_fg),
                button(text(self.lang.pick("Retry", "Thử lại")).size(12.0))
                    .on_press(Message::StartConvertJob(job.id.clone()))
                    .padding(Padding::from([6, 12]))
                    .style(theme::secondary_btn_style(p)),
            ]
            .spacing(8)
            .align_y(Alignment::Center)
            .into(),
            _ if !job.engine_ready => {
                let is_this_installing = self.installing_tool.as_deref()
                    == Some(if job.engine == "Office" { "LibreOffice" } else { "FFmpeg" });
                let btn_lbl = if is_this_installing {
                    self.lang.pick("Installing…", "Đang cài…")
                } else if job.engine == "Office" {
                    self.lang.pick("Install LibreOffice", "Cài LibreOffice")
                } else {
                    self.lang.pick("Install FFmpeg", "Cài FFmpeg")
                };
                let tip = if job.engine == "Office" {
                    self.lang.pick("Download LibreOffice locally", "Tải LibreOffice cục bộ")
                } else {
                    self.lang.pick("Download FFmpeg locally", "Tải FFmpeg cục bộ")
                };
                icon_tooltip(
                    button(text(btn_lbl).size(11.5))
                        .on_press_maybe(
                            self.installing_tool
                                .is_none()
                                .then(|| Message::InstallEngine(job.engine.clone())),
                        )
                        .padding(Padding::from([6, 10]))
                        .style(theme::secondary_btn_style(p)),
                    tip,
                    p,
                    tooltip::Position::Top,
                )
            }
            _ => button(text(self.lang.pick("Convert", "Chuyển đổi")).size(12.0))
                .on_press(Message::StartConvertJob(job.id.clone()))
                .padding(Padding::from([6, 12]))
                .style(theme::primary_btn_style(p))
                .into(),
        };

        let cat_lbl = match (self.lang, job.category.as_str()) {
            (Lang::Vi, "Image") => "Ảnh",
            (Lang::Vi, "Video / Audio") => "Video / Âm thanh",
            (Lang::Vi, "Data") => "Dữ liệu",
            (Lang::Vi, "Spreadsheet") => "Bảng tính",
            (Lang::Vi, "Archive") => "Lưu trữ",
            (Lang::Vi, "Document") => "Tài liệu",
            (_, other) => other,
        };
        let size_summary = match job.output_size_bytes {
            Some(ob) if job.status == "done" && !is_deleted && job.size_bytes > 0 => {
                let pct = (ob as f64 - job.size_bytes as f64) / job.size_bytes as f64 * 100.0;
                if pct.abs() >= 1.0 {
                    format!("{} → {} ({:+.0}%)", format_bytes(job.size_bytes), format_bytes(ob), pct)
                } else {
                    format!("{} → {}", format_bytes(job.size_bytes), format_bytes(ob))
                }
            }
            _ => format_bytes(job.size_bytes),
        };
        let mut meta_parts = format!("{} · {}", size_summary, cat_lbl);
        if show_parent {
            if let Some(parent_name) = std::path::Path::new(&job.input_path)
                .parent()
                .and_then(|d| d.file_name())
                .and_then(|n| n.to_str())
            {
                meta_parts = format!("{} · {}", meta_parts, parent_name);
            }
        }
        if job.status == "done" && !is_deleted {
            if let Some(note) = &job.quality_note {
                if !note.is_empty() {
                    meta_parts = format!("{} · {}", meta_parts, note);
                }
            }
        }
        let meta_row = row![text(meta_parts)
            .size(11.5)
            .color(p.muted)
            .wrapping(text::Wrapping::WordOrGlyph)]
        .spacing(8)
        .align_y(Alignment::Center);

        let target_widget: Element<'_, Message> = if is_active {
            container(text(job.to_ext.to_uppercase()).size(12.0).color(p.muted))
                .padding(Padding::from([6, 10]))
                .width(92)
                .style(theme::card_style(p))
                .into()
        } else {
            pick_list(target_options, selected_target, move |upper| {
                Message::SetConverterTarget {
                    id: id_for_pick.clone(),
                    target: upper.to_ascii_lowercase(),
                }
            })
            .text_size(12.0)
            .padding(Padding::from([6, 10]))
            .width(92)
            .style(theme::pick_style(p))
            .menu_style(theme::menu_style(p))
            .into()
        };

        let remove_btn = icon_tooltip(
            button(icons::close(12.0, p.muted))
                .on_press(Message::RemoveConverterJob(job.id.clone()))
                .padding(Padding::from([6, 8]))
                .style(theme::ghost_btn_style(p)),
            if is_active {
                self.lang.pick("Cancel & remove", "Hủy & xóa")
            } else {
                self.lang.pick("Remove", "Xóa")
            },
            p,
            tooltip::Position::Top,
        );

        let info_col = column![
            text(job.name.as_str())
                .size(13.0)
                .color(if is_deleted { p.muted } else { p.text })
                .wrapping(text::Wrapping::WordOrGlyph),
            meta_row
        ]
        .spacing(3)
        .width(Length::Fill);

        let mut card = Column::new().spacing(8).width(Length::Fill);
        if narrow {
            card = card.push(
                row![info_col, remove_btn]
                    .spacing(10)
                    .align_y(Alignment::Center),
            );
            card = card.push(
                row![
                    text(self.lang.pick("to", "sang")).size(12.0).color(p.muted),
                    target_widget,
                    space::horizontal(),
                    action_btn,
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            );
        } else {
            card = card.push(
                row![
                    info_col,
                    text(self.lang.pick("to", "sang")).size(12.0).color(p.muted),
                    target_widget,
                    action_btn,
                    remove_btn,
                ]
                .spacing(10)
                .align_y(Alignment::Center),
            );
        }

        if !is_active && job.status != "done" && job.category == "Image" {
            if job.to_ext == "svg" {
                let presets: Vec<String> = hustfy_lib::image_tools::utilities::RasterSvgPreset::ALL
                    .iter()
                    .map(|pr| pr.label().to_string())
                    .collect();
                let cur_p = job
                    .svg_preset
                    .clone()
                    .unwrap_or_else(|| "Poster".into());
                let cur_d = job.svg_detail.unwrap_or(6);
                let id_p = job.id.clone();
                let id_d = job.id.clone();
                card = card.push(
                    row![
                        text(self.lang.pick("SVG trace", "Tạo SVG")).size(11.0).color(p.muted),
                        pick_list(presets, Some(cur_p), move |preset| {
                            Message::SetConverterJobSvgPreset {
                                id: id_p.clone(),
                                preset,
                            }
                        })
                        .text_size(11.0)
                        .padding(Padding::from([3, 8]))
                        .style(theme::pick_style(p))
                        .menu_style(theme::menu_style(p)),
                        text(format!("{} {}", self.lang.pick("Detail", "Chi tiết"), cur_d)).size(11.0).color(p.muted),
                        container(
                            slider(1..=10, cur_d, move |detail| {
                                Message::SetConverterJobSvgDetail {
                                    id: id_d.clone(),
                                    detail,
                                }
                            })
                            .style(theme::slider_style(p)),
                        )
                        .width(96),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                );
            } else if job.to_ext == "ico" {
                let id_i = job.id.clone();
                card = card.push(
                    checkbox(job.ico_web_pack)
                        .label(self.lang.pick(
                            "Include web icon pack ZIP (Apple/Android/manifest)",
                            "Kèm gói icon web ZIP (Apple/Android/manifest)",
                        ))
                        .on_toggle(move |pack| Message::ToggleConverterJobIcoPack {
                            id: id_i.clone(),
                            pack,
                        })
                        .style(theme::checkbox_style(p))
                        .text_size(11.0),
                );
            }
        }

        if job.status == "converting" {
            let pct = job.progress.unwrap_or(15.0).clamp(0.0, 99.0);
            card = card.push(
                progress_bar(0.0..=100.0, pct)
                    .girth(4.5)
                    .style(theme::progress_color_style(
                        p,
                        if job.progress.is_some() { p.text } else { p.muted },
                    )),
            );
        }
        if let Some(err) = &job.error {
            let shown_err = hustfy_lib::i18n::friendly_error(self.lang, err);
            card = card.push(
                container(
                    text(shown_err)
                        .size(11.5)
                        .color(p.error_fg)
                        .width(Length::Fill)
                        .wrapping(text::Wrapping::WordOrGlyph),
                )
                .padding(Padding::from([6, 10]))
                .width(Length::Fill)
                .style(theme::error_box_style(p)),
            );
        }

        container(card)
            .padding(Padding::from([12, 14]))
            .width(Length::Fill)
            .style(theme::card_style(p))
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::{format_eta, format_update_notes_snippet};

    #[test]
    fn formats_download_eta_concisely() {
        assert_eq!(format_eta(0, 1024.0), None);
        assert_eq!(format_eta(1024, 0.0), None);
        assert_eq!(format_eta(1024, f64::NAN), None);
        assert_eq!(format_eta(24_000, 1000.0), Some("~24s".into()));
        assert_eq!(format_eta(120_000, 1000.0), Some("~2m".into()));
        assert_eq!(format_eta(125_000, 1000.0), Some("~2m 5s".into()));
        assert_eq!(format_eta(3_900_000, 1000.0), Some("~1h 5m".into()));
    }

    #[test]
    fn formats_update_notes_concisely_without_markdown() {
        let raw = "\
## Hustfy v2.0.1
---
- **Fixed window** size `1040x680` (no resize)
* Added   compact   update card with a very long trailing explanation that should be truncated cleanly
• Third __clean__ bullet item
- Fourth bullet must be dropped
";
        let out = format_update_notes_snippet(raw);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "• Fixed window size 1040x680 (no resize)");
        assert!(lines[1].starts_with("• Added compact update card "));
        assert!(lines[1].ends_with('…'));
        assert!(lines[1].chars().count() <= 50); // "• " + 47 + "…"
        assert_eq!(lines[2], "• Third clean bullet item");
    }
}
