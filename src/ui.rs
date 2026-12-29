use crate::icons;
use crate::image_ui::{ImageMessage, ImageWorkspace};
use crate::notify;
use crate::theme;
use crate::tray;
use futures_util::stream;
use hustfy_lib::converter::{self, ConverterJob, EngineStatus};
use hustfy_lib::downloader::{self, DownloadItem, LinkKind, LinkPreview};
use hustfy_lib::events::CoreEvent;
use hustfy_lib::state::AppCore;
use hustfy_lib::updater::{self, UpdateInfo};
use iced::widget::{
    button, column, container, image as iced_image, pick_list, progress_bar, row, scrollable,
    space, stack, text, text_input, tooltip, Column,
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
}

impl Route {
    fn from_str(s: &str) -> Self {
        match s {
            "converter" => Self::Converter,
            "image" => Self::Image,
            _ => Self::Downloads,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Downloads => "downloads",
            Self::Converter => "converter",
            Self::Image => "image",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadFilter {
    All,
    Active,
    Completed,
}

const THREAD_OPTIONS: &[&str] = &["Auto", "8 thr", "16 thr", "32 thr"];
const MAX_GALLERY_THUMBNAILS: usize = 60;

enum GalleryThumbState {
    Loading,
    Ready(iced_image::Handle),
    Failed,
}

fn threads_to_label(t: u8) -> String {
    match t {
        8 => "8 thr".into(),
        16 => "16 thr".into(),
        32 => "32 thr".into(),
        _ => "Auto".into(),
    }
}

fn label_to_threads(label: &str) -> u8 {
    match label {
        "8 thr" => 8,
        "16 thr" => 16,
        "32 thr" => 32,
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
        .style(theme::card_style(p))
        .into()
}

#[derive(Debug, Clone)]
pub enum Message {
    WindowOpened(window::Id),
    WindowOpenedSize(Size),
    WindowRawHandle(u64),
    WindowResized(Size),
    WindowFocused,
    WindowMaximizedChecked(bool, Size),
    FlushWindowSize(u64),
    MissingFilesChecked(HashSet<String>),
    PortableUpdateFailure(Option<String>),
    WindowCloseRequested(window::Id),
    FinishExit,
    FileHovered,
    FileHoverLeft,
    FileDropped(PathBuf),
    Core(CoreEvent),

    SelectRoute(Route),
    ToggleTheme,
    EscapePressed,
    DismissDlError,
    DismissConvError,

    // Downloads (2-step: inspect -> confirm)
    DownloadUrlChanged(String),
    PasteDownloadUrl,
    DownloadUrlPasted(Option<String>),
    InspectDownloadUrl,
    LinkInspected(Result<LinkPreview, String>),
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
    OpenPath(String),

    // Shared tool detection & local install
    EnginesDetected(Result<(Vec<EngineStatus>, Vec<ConverterJob>), String>),
    InstallEngine(String),
    ToolInstalled(Result<String, String>),

    // Converter
    PickConverterFiles,
    ConverterFilesAdded(Result<Vec<ConverterJob>, String>),
    SetConverterTarget { id: String, target: String },
    ConverterTargetUpdated(Result<ConverterJob, String>),
    StartConvertJob(String),
    CancelConvertJob(String),
    ConvertJobStarted(Result<(), String>),
    ConvertAllJobs,
    ConvertAllStarted(Result<usize, String>),
    RemoveConverterJob(String),
    ClearDoneConverterJobs,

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
    UpdateLaunched(Result<PathBuf, String>),
    OpenSignIn,
    SignInFinished(Result<Option<(String, usize)>, String>),
    CookiesBootChecked(Option<usize>),
    SignOut,
}

pub struct App {
    core: Arc<AppCore>,
    main_window: Option<window::Id>,
    tray_ready: bool,
    win_width: f32,
    win_height: f32,
    viewport_width: f32,
    window_maximized: bool,
    resize_save_seq: u64,
    route: Route,
    dark: bool,

    // Shared output folder & Download Manager state
    download_dir: String,
    cookies_file: Option<String>,
    cookies_count: Option<usize>,
    signin_active: bool,
    dl_url: String,
    dl_inspecting: bool,
    dl_preview: Option<LinkPreview>,
    dl_preview_seq: u64,
    dl_preview_format: String,
    dl_preview_output: String,
    dl_gallery_thumbs: Vec<GalleryThumbState>,
    dl_gallery_started: HashMap<usize, String>,
    dl_thumb_cancel: Option<Arc<AtomicBool>>,
    dl_threads: u8,
    dl_playlist: bool,
    dl_filter: DownloadFilter,
    downloads: Vec<DownloadItem>,
    missing_paths: HashSet<String>,
    dl_error: Option<String>,
    copied_dl: Option<(String, u64)>,
    copy_seq: u64,

    // Local tool install state (LibreOffice 1-click)
    installing_tool: Option<String>,
    tool_install_progress: f32,
    tool_install_stage: String,

    // Converter state
    engines: Vec<EngineStatus>,
    jobs: Vec<ConverterJob>,
    drag_hover: bool,
    conv_error: Option<String>,

    // Image toolkit state
    image_ws: ImageWorkspace,

    // Auto-updater state
    update_checking: bool,
    update_manual: bool,
    update_available: Option<UpdateInfo>,
    update_dismissed_tag: Option<String>,
    update_confirm_active: bool,
    update_installing: Option<f32>,
    update_error: Option<String>,
    update_etag: Option<String>,
    ytdlp_etag: Option<String>,
    last_update_check_epoch: u64,
    update_flash: Option<(String, u64)>,
    update_flash_seq: u64,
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
        maximized,
        exit_on_close_request: false,
        icon: load_window_icon(),
        ..Default::default()
    };
    let (id, task) = window::open(settings);
    (id, task.map(Message::WindowOpened))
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

        let image_ws = ImageWorkspace::new(Arc::clone(&core));
        let mut app = Self {
            core,
            main_window: None,
            tray_ready,
            win_width: init_w,
            win_height: init_h,
            viewport_width: init_w,
            window_maximized: cfg.window_maximized,
            resize_save_seq: 0,
            route,
            dark: cfg.theme != "light",
            download_dir: cfg.download_dir,
            cookies_file: cfg.cookies_file.clone(),
            cookies_count: None,
            signin_active: false,
            dl_url: String::new(),
            dl_inspecting: false,
            dl_preview: None,
            dl_preview_seq: 0,
            dl_preview_format: String::new(),
            dl_preview_output: String::new(),
            dl_gallery_thumbs: Vec::new(),
            dl_gallery_started: HashMap::new(),
            dl_thumb_cancel: None,
            dl_threads: cfg.dl_threads,
            dl_playlist: false,
            dl_filter: DownloadFilter::All,
            downloads: persisted_downloads,
            missing_paths: HashSet::new(),
            dl_error: None,
            copied_dl: None,
            copy_seq: 0,
            installing_tool: None,
            tool_install_progress: 0.0,
            tool_install_stage: String::new(),
            engines: Vec::new(),
            jobs: Vec::new(),
            drag_hover: false,
            conv_error: None,
            image_ws,
            update_checking: false,
            update_manual: false,
            update_available: None,
            update_dismissed_tag: None,
            update_confirm_active: false,
            update_installing: None,
            update_error: None,
            update_etag: cfg.update_etag,
            ytdlp_etag: cfg.ytdlp_etag,
            last_update_check_epoch: cfg.last_update_check_epoch,
            update_flash: None,
            update_flash_seq: 0,
        };

        let mut tasks: Vec<Task<Message>> = Vec::new();
        if start_hidden && tray_ready {
            tray::trim_working_set();
        } else {
            let (id, open_task) = open_main_window(init_w, init_h, cfg.window_maximized);
            app.main_window = Some(id);
            tasks.push(open_task);
            if route == Route::Converter {
                let core = Arc::clone(&app.core);
                tasks.push(Task::perform(
                    converter::detect_engines_and_sync(core),
                    Message::EnginesDetected,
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
        if let Some(ck_path) = app.cookies_file.clone() {
            tasks.push(Task::perform(
                async move {
                    tokio::task::spawn_blocking(move || {
                        downloader::validate_cookies_file(std::path::Path::new(&ck_path)).ok()
                    })
                    .await
                    .ok()
                    .flatten()
                },
                Message::CookiesBootChecked,
            ));
        }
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
            window::Event::FileHovered(_) => Some(Message::FileHovered),
            window::Event::FilesHoveredLeft => Some(Message::FileHoverLeft),
            window::Event::FileDropped(path) => Some(Message::FileDropped(path)),
            _ => None,
        });
        let key_sub = keyboard::listen().filter_map(|ev| match ev {
            keyboard::Event::KeyPressed {
                key: keyboard::Key::Character(ref c),
                modifiers,
                ..
            } if modifiers.control() && !modifiers.alt() && !modifiers.shift() => match c.as_str() {
                "1" => Some(Message::SelectRoute(Route::Downloads)),
                "2" => Some(Message::SelectRoute(Route::Converter)),
                "3" => Some(Message::SelectRoute(Route::Image)),
                _ => None,
            },
            keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Escape),
                ..
            } => Some(Message::EscapePressed),
            _ => None,
        });
        let core_sub = Subscription::run(core_event_stream).map(Message::Core);
        Subscription::batch([close_sub, resize_sub, win_events, key_sub, core_sub])
    }

    fn save_config(&self) {
        let mut cfg = hustfy_lib::state::lock_unpoison(&self.core.config);
        cfg.theme = if self.dark { "dark" } else { "light" }.into();
        cfg.last_route = self.route.as_str().into();
        cfg.download_dir = self.download_dir.clone();
        cfg.dl_threads = self.dl_threads;
        cfg.window_width = self.win_width;
        cfg.window_height = self.win_height;
        cfg.window_maximized = self.window_maximized;
        cfg.update_etag = self.update_etag.clone();
        cfg.ytdlp_etag = self.ytdlp_etag.clone();
        cfg.last_update_check_epoch = self.last_update_check_epoch;
        cfg.cookies_file = self.cookies_file.clone();
        let _ = self.core.save_config(&cfg);
    }

    fn clear_download_preview(&mut self) {
        if let Some(cancel) = self.dl_thumb_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.dl_preview_seq = self.dl_preview_seq.wrapping_add(1);
        self.dl_preview = None;
        self.dl_preview_output.clear();
        self.dl_playlist = false;
        self.dl_gallery_thumbs.clear();
        self.dl_gallery_started.clear();
    }

    fn refresh_missing_files_task(&self) -> Task<Message> {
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
            Message::MissingFilesChecked,
        )
    }

    fn begin_graceful_exit(&self) -> Task<Message> {
        if let Some(cancel) = &self.dl_thumb_cancel {
            cancel.store(true, Ordering::Release);
        }
        self.save_config();
        downloader::cancel_all_downloads(&self.core);
        converter::cancel_all_conversions(&self.core);
        Task::perform(
            async {
                tokio::time::sleep(Duration::from_millis(200)).await;
            },
            |_| Message::FinishExit,
        )
    }

    fn has_active_work(&self) -> bool {
        self.installing_tool.is_some()
            || self.image_ws.is_installing_ai()
            || self.image_ws.is_busy()
            || self
                .downloads
                .iter()
                .any(|d| matches!(d.status.as_str(), "active" | "queued"))
            || self
                .jobs
                .iter()
                .any(|j| matches!(j.status.as_str(), "converting" | "queued"))
    }

    fn office_ready(&self) -> bool {
        // Don't flash the reminder before initial detection completes.
        if self.engines.is_empty() {
            return true;
        }
        self.engines
            .iter()
            .find(|e| e.name == "Office")
            .map(|e| e.ready)
            .unwrap_or(false)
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
        match message {
            Message::WindowOpened(id) => {
                self.main_window = Some(id);
                let mut tasks = vec![
                    window::raw_id::<Message>(id).map(Message::WindowRawHandle),
                    window::size(id).map(Message::WindowOpenedSize),
                    window::gain_focus(id),
                ];
                if self.route == Route::Converter && self.engines.is_empty() {
                    let core = Arc::clone(&self.core);
                    tasks.push(Task::perform(
                        converter::detect_engines_and_sync(core),
                        Message::EnginesDetected,
                    ));
                }
                if self.image_ws.has_active_tool() {
                    tasks.push(self.image_ws.reload_active_previews().map(Message::Image));
                }
                Task::batch(tasks)
            }
            Message::WindowOpenedSize(size) => {
                if size.width >= 320.0 {
                    self.viewport_width = size.width;
                }
                Task::none()
            }
            Message::WindowRawHandle(raw) => {
                tray::apply_window_taskbar_icon(raw);
                Task::none()
            }
            Message::WindowResized(size) => {
                if size.width < 320.0 || size.height < 200.0 {
                    // Ignore SIZE_MINIMIZED (0, 0) so minimizing never clears window_maximized.
                    return Task::none();
                }
                self.viewport_width = size.width;
                if let Some(id) = self.main_window {
                    return window::is_maximized(id)
                        .map(move |is_max| Message::WindowMaximizedChecked(is_max, size));
                }
                Task::none()
            }
            Message::PortableUpdateFailure(msg) => {
                if let Some(err) = msg {
                    self.update_error = Some(format!("Previous portable update failed: {}", err));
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
            Message::WindowCloseRequested(id) => {
                if !self.tray_ready {
                    return self.begin_graceful_exit();
                }
                if self.main_window == Some(id) {
                    self.main_window = None;
                }
                self.drag_hover = false;
                self.image_ws.release_memory();
                self.save_config();
                let close_task = window::close(id);
                tray::trim_working_set();
                close_task
            }
            Message::FinishExit => iced::exit(),
            Message::FileHovered => {
                self.drag_hover = true;
                Task::none()
            }
            Message::FileHoverLeft => {
                self.drag_hover = false;
                Task::none()
            }
            Message::FileDropped(path) => {
                self.drag_hover = false;
                if self.route == Route::Image {
                    return self.image_ws.handle_file_dropped(path).map(Message::Image);
                }
                self.route = Route::Converter;
                self.save_config();
                let core = Arc::clone(&self.core);
                let paths = vec![path.to_string_lossy().to_string()];
                let add_task = Task::perform(
                    converter::add_converter_files(core, paths),
                    Message::ConverterFilesAdded,
                );
                if self.engines.is_empty() {
                    let core = Arc::clone(&self.core);
                    Task::batch([
                        add_task,
                        Task::perform(
                            converter::detect_engines_and_sync(core),
                            Message::EnginesDetected,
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
                    let finished_title = (prev_status.as_deref() != Some("done")
                        && item.status == "done"
                        && self.main_window.is_none())
                    .then(|| item.title.clone());
                    if item.status == "done" && !item.file_path.is_empty() {
                        self.missing_paths.remove(&item.file_path);
                    }
                    self.upsert_download(item);
                    if let Some(title) = finished_title {
                        notify::show_background_toast("Hustfy · Download complete", &title);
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
                    }
                    self.upsert_job(job);
                    if just_done
                        && self.main_window.is_none()
                        && !self
                            .jobs
                            .iter()
                            .any(|j| matches!(j.status.as_str(), "converting" | "queued"))
                    {
                        notify::show_background_toast("Hustfy · Conversion complete", &done_name);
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
                    if matches!(name.as_str(), "Remove Background" | "Upscale AI") {
                        self.image_ws
                            .on_tool_install_progress(name, progress, stage);
                    } else if self.installing_tool.as_deref() == Some(name.as_str()) {
                        self.tool_install_progress = progress;
                        self.tool_install_stage = stage;
                    }
                    Task::none()
                }
                CoreEvent::TrayShowWindow => {
                    if let Some(id) = self.main_window {
                        window::minimize(id, false).chain(window::gain_focus(id))
                    } else {
                        let (id, open_task) =
                            open_main_window(self.win_width, self.win_height, self.window_maximized);
                        self.main_window = Some(id);
                        open_task
                    }
                }
                CoreEvent::TrayOpenFolder => {
                    let _ = std::fs::create_dir_all(&self.download_dir);
                    if let Err(e) = downloader::open_path_in_explorer(&self.download_dir) {
                        self.dl_error = Some(e);
                    }
                    Task::none()
                }
                CoreEvent::TrayToggleStartup(_enabled) => Task::none(),
                CoreEvent::TrayQuit => self.begin_graceful_exit(),
            },

            Message::SelectRoute(route) => {
                self.route = route;
                self.save_config();
                let missing_task = self.refresh_missing_files_task();
                if route == Route::Converter && self.engines.is_empty() {
                    let core = Arc::clone(&self.core);
                    return Task::batch([
                        missing_task,
                        Task::perform(
                            converter::detect_engines_and_sync(core),
                            Message::EnginesDetected,
                        ),
                    ]);
                }
                missing_task
            }
            Message::WindowFocused => self.refresh_missing_files_task(),
            Message::MissingFilesChecked(set) => {
                self.missing_paths = set.clone();
                self.image_ws.set_missing_paths(set);
                Task::none()
            }
            Message::ToggleTheme => {
                self.dark = !self.dark;
                self.save_config();
                Task::none()
            }
            Message::EscapePressed => {
                if self.update_confirm_active {
                    self.update_confirm_active = false;
                    return Task::none();
                }
                if self.route == Route::Image
                    && self.image_ws.has_active_tool()
                    && !self.image_ws.is_busy()
                {
                    return self.image_ws.update(ImageMessage::BackToHub).map(Message::Image);
                }
                if self.route == Route::Downloads && self.dl_preview.is_some() {
                    self.clear_download_preview();
                    self.dl_error = None;
                }
                Task::none()
            }
            Message::DismissDlError => {
                self.dl_error = None;
                Task::none()
            }
            Message::DismissConvError => {
                self.conv_error = None;
                Task::none()
            }

            // Downloads (2-step)
            Message::DownloadUrlChanged(val) => {
                self.dl_url = val;
                Task::none()
            }
            Message::PasteDownloadUrl => clipboard::read().map(Message::DownloadUrlPasted),
            Message::DownloadUrlPasted(opt) => {
                if let Some(txt) = opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
                    self.dl_url = txt;
                    if !self.dl_inspecting {
                        return self.update(Message::InspectDownloadUrl);
                    }
                }
                Task::none()
            }
            Message::InspectDownloadUrl => {
                if self.dl_inspecting {
                    return Task::none();
                }
                let url = self.dl_url.trim().to_string();
                if url.is_empty() {
                    self.dl_error = Some("Paste a URL first".into());
                    return Task::none();
                }
                self.dl_inspecting = true;
                self.dl_error = None;
                self.clear_download_preview();
                let core = Arc::clone(&self.core);
                Task::perform(
                    downloader::inspect_download_url(core, url),
                    Message::LinkInspected,
                )
            }
            Message::LinkInspected(res) => {
                self.dl_inspecting = false;
                match res {
                    Ok(preview) => {
                        self.dl_error = None;
                        self.clear_download_preview();
                        self.dl_playlist = downloader::is_pure_playlist_url(&preview.url);
                        let primary_opts = downloader::primary_options_for_preview(&preview.kind);
                        self.dl_preview_format = primary_opts
                            .into_iter()
                            .next()
                            .unwrap_or_else(|| "Direct HTTP".into());
                        let out_opts = downloader::output_options_for_preview(
                            &preview.kind,
                            &self.dl_preview_format,
                        );
                        self.dl_preview_output = out_opts.into_iter().next().unwrap_or_default();
                        let thumb_task = match &preview.kind {
                            LinkKind::ImageGallery { images, .. } if images.len() > 1 => {
                                let cancel = Arc::new(AtomicBool::new(false));
                                self.dl_thumb_cancel = Some(Arc::clone(&cancel));
                                let seq = self.dl_preview_seq;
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
                        };
                        self.dl_preview = Some(preview);
                        thumb_task
                    }
                    Err(e) => {
                        self.clear_download_preview();
                        self.dl_error = Some(e);
                        Task::none()
                    }
                }
            }
            Message::PreviewFormatChanged(fmt) => {
                self.dl_preview_format = fmt;
                if let Some(ref preview) = self.dl_preview {
                    let opts = downloader::output_options_for_preview(
                        &preview.kind,
                        &self.dl_preview_format,
                    );
                    if !opts.contains(&self.dl_preview_output) {
                        self.dl_preview_output = opts.into_iter().next().unwrap_or_default();
                    }
                } else {
                    self.dl_preview_output.clear();
                }
                Task::none()
            }
            Message::PreviewOutputChanged(out) => {
                self.dl_preview_output = out;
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
                self.clear_download_preview();
                Task::none()
            }
            Message::ConfirmDownload => {
                let Some(preview) = self.dl_preview.clone() else {
                    return Task::none();
                };
                self.dl_error = None;
                let fmt = downloader::compose_preview_format(
                    &preview.kind,
                    &self.dl_preview_format,
                    &self.dl_preview_output,
                );
                let playlist = self.dl_playlist;
                let threads = self.dl_threads;
                let core = Arc::clone(&self.core);
                Task::perform(
                    downloader::start_download_from_preview(core, preview, fmt, playlist, threads),
                    Message::DownloadStarted,
                )
            }
            Message::DownloadStarted(res) => match res {
                Ok(item) => {
                    self.dl_url.clear();
                    self.clear_download_preview();
                    self.dl_error = None;
                    let already_finished = self
                        .downloads
                        .iter()
                        .find(|d| d.id == item.id)
                        .is_some_and(|d| matches!(d.status.as_str(), "done" | "error"));
                    if !already_finished {
                        self.upsert_download(item);
                    }
                    Task::none()
                }
                Err(e) => {
                    self.dl_error = Some(e);
                    Task::none()
                }
            },
            Message::GalleryThumbLoaded { seq, index, result } => {
                if seq != self.dl_preview_seq {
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
                if let Some(dl_id) = self.dl_gallery_started.get(&idx) {
                    if self
                        .downloads
                        .iter()
                        .any(|d| &d.id == dl_id && matches!(d.status.as_str(), "active" | "queued"))
                    {
                        return Task::none();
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
                let fmt = downloader::compose_preview_format(
                    &preview.kind,
                    &self.dl_preview_format,
                    &self.dl_preview_output,
                );
                let seq = self.dl_preview_seq;
                let core = Arc::clone(&self.core);
                self.dl_error = None;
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
                match res {
                    Ok(item) => {
                        if seq == self.dl_preview_seq {
                            self.dl_gallery_started.insert(index, item.id.clone());
                        }
                        if !item.file_path.is_empty() {
                            self.missing_paths.remove(&item.file_path);
                        }
                        let already_finished = self
                            .downloads
                            .iter()
                            .find(|d| d.id == item.id)
                            .is_some_and(|d| matches!(d.status.as_str(), "done" | "error"));
                        if !already_finished {
                            self.upsert_download(item);
                        }
                    }
                    Err(e) => {
                        self.dl_error = Some(e);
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
                self.downloads.retain(|d| d.status != "done");
                Task::none()
            }
            Message::SetDownloadFilter(f) => {
                self.dl_filter = f;
                Task::none()
            }
            Message::PickDownloadDir => {
                let core = Arc::clone(&self.core);
                Task::perform(
                    downloader::pick_download_dir(core),
                    Message::DownloadDirPicked,
                )
            }
            Message::OpenSignIn => {
                if self.signin_active {
                    return Task::none();
                }
                self.signin_active = true;
                self.dl_error = None;
                let core = Arc::clone(&self.core);
                let target_url = self.dl_url.trim().to_string();
                let dark = self.dark;
                Task::perform(
                    downloader::launch_signin_window(core, target_url, dark),
                    Message::SignInFinished,
                )
            }
            Message::SignInFinished(res) => {
                self.signin_active = false;
                match res {
                    Ok(Some((path, count))) => {
                        self.cookies_file = Some(path);
                        self.cookies_count = Some(count);
                        self.dl_error = None;
                        if !self.dl_url.trim().is_empty()
                            && self.dl_preview.is_none()
                            && !self.dl_inspecting
                        {
                            return self.update(Message::InspectDownloadUrl);
                        }
                        Task::none()
                    }
                    Ok(None) => Task::none(),
                    Err(e) => {
                        self.dl_error = Some(e);
                        Task::none()
                    }
                }
            }
            Message::CookiesBootChecked(cnt) => {
                self.cookies_count = cnt;
                Task::none()
            }
            Message::SignOut => {
                downloader::sign_out_session(&self.core);
                self.cookies_file = None;
                self.cookies_count = None;
                Task::none()
            }
            Message::DownloadDirPicked(res) => {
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
                        Route::Downloads => self.dl_error = Some(e),
                    },
                }
                Task::none()
            }
            Message::OpenPath(path) => {
                if !std::path::Path::new(&path).exists() {
                    self.missing_paths.insert(path);
                    self.image_ws.set_missing_paths(self.missing_paths.clone());
                    return Task::none();
                }
                if let Err(e) = downloader::open_path_in_explorer(&path) {
                    match self.route {
                        Route::Converter => self.conv_error = Some(e),
                        Route::Image => self.image_ws.set_error(e),
                        Route::Downloads => self.dl_error = Some(e),
                    }
                }
                Task::none()
            }

            // Shared tools
            Message::EnginesDetected(res) => match res {
                Ok((list, synced_jobs)) => {
                    self.engines = list;
                    for sj in synced_jobs {
                        if let Some(local) = self.jobs.iter_mut().find(|j| j.id == sj.id) {
                            local.engine_ready = sj.engine_ready;
                        }
                    }
                    Task::none()
                }
                Err(e) => {
                    self.conv_error = Some(e);
                    Task::none()
                }
            },
            Message::InstallEngine(name) => {
                if self.installing_tool.is_some() {
                    return Task::none();
                }
                let canonical = if name == "Office" {
                    "LibreOffice".to_string()
                } else {
                    name
                };
                self.installing_tool = Some(canonical.clone());
                self.tool_install_progress = 0.0;
                self.tool_install_stage = format!("Preparing {}...", canonical);
                self.conv_error = None;
                let core = Arc::clone(&self.core);
                Task::perform(
                    converter::install_tool_local(core, canonical),
                    Message::ToolInstalled,
                )
            }
            Message::ToolInstalled(res) => {
                self.installing_tool = None;
                self.tool_install_progress = 0.0;
                self.tool_install_stage.clear();
                if let Err(e) = res {
                    self.conv_error = Some(e);
                }
                let core = Arc::clone(&self.core);
                Task::perform(
                    converter::detect_engines_and_sync(core),
                    Message::EnginesDetected,
                )
            }

            // Converter
            Message::PickConverterFiles => {
                let core = Arc::clone(&self.core);
                Task::perform(
                    converter::pick_converter_files(core),
                    Message::ConverterFilesAdded,
                )
            }
            Message::ConverterFilesAdded(res) => match res {
                Ok(added) => {
                    self.conv_error = None;
                    for job in added.into_iter().rev() {
                        self.upsert_job(job);
                    }
                    Task::none()
                }
                Err(e) => {
                    self.conv_error = Some(e);
                    Task::none()
                }
            },
            Message::SetConverterTarget { id, target } => {
                let core = Arc::clone(&self.core);
                Task::perform(
                    converter::set_converter_target(core, id, target),
                    Message::ConverterTargetUpdated,
                )
            }
            Message::ConverterTargetUpdated(res) => match res {
                Ok(job) => {
                    self.conv_error = None;
                    self.upsert_job(job);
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
                    self.conv_error = Some(e);
                }
                Task::none()
            }
            Message::ConvertAllJobs => {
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
                converter::clear_done_converter_jobs(&self.core);
                self.jobs.retain(|j| j.status != "done");
                Task::none()
            }

            // Image toolkit
            Message::Image(im) => self.image_ws.update(im).map(Message::Image),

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
                if let Ok(ref yr) = res {
                    if yr.etag.is_some() {
                        self.ytdlp_etag = yr.etag.clone();
                        self.save_config();
                    }
                }
                if manual {
                    let tip = match res {
                        Ok(yr) if yr.updated_tag.is_some() => format!(
                            "Up to date · v{} (yt-dlp {})",
                            updater::CURRENT_VERSION,
                            yr.updated_tag.unwrap_or_default()
                        ),
                        _ => format!("Up to date · v{}", updater::CURRENT_VERSION),
                    };
                    self.update_flash_seq = self.update_flash_seq.wrapping_add(1);
                    let seq = self.update_flash_seq;
                    self.update_flash = Some((tip, seq));
                    return Task::perform(
                        async move {
                            tokio::time::sleep(Duration::from_secs(3)).await;
                            seq
                        },
                        Message::ClearUpdateFlash,
                    );
                }
                Task::none()
            }
            Message::ClearUpdateFlash(seq) => {
                if self.update_flash.as_ref().map(|(_, s)| *s) == Some(seq) {
                    self.update_flash = None;
                }
                Task::none()
            }
            Message::DismissUpdate => {
                if let Some(info) = self.update_available.take() {
                    self.update_dismissed_tag = Some(info.tag_name);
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
                self.update_error = None;
                let core = Arc::clone(&self.core);
                Task::perform(
                    updater::download_and_launch_update(core, info),
                    Message::UpdateLaunched,
                )
            }
            Message::CancelConvertJob(id) => {
                converter::cancel_convert_job(&self.core, &id);
                Task::none()
            }
            Message::UpdateLaunched(res) => match res {
                Ok(_) => self.begin_graceful_exit(),
                Err(e) => {
                    self.update_installing = None;
                    self.update_error = Some(e);
                    Task::none()
                }
            },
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
            Route::Converter => self.view_converter(p),
            Route::Image => self.image_ws.view(p, self.dark, content_w).map(Message::Image),
        };

        let body = container(main_content)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(Padding::from([22, 26]))
            .style(theme::content_style(p));

        row![sidebar, divider, body]
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn view_sidebar(&self, p: theme::Palette) -> Element<'_, Message> {
        let active_dl = self
            .downloads
            .iter()
            .filter(|d| d.status == "active" || d.status == "queued")
            .count();
        let job_count = self.jobs.len();

        // 3 compact utility icons beside the logo: Theme, Check Update, Shared Folder
        let theme_icon_btn = icon_tooltip(
            button(if self.dark {
                icons::sun(14.0, p.muted)
            } else {
                icons::moon(14.0, p.muted)
            })
            .on_press(Message::ToggleTheme)
            .padding(Padding::from([6, 6]))
            .style(theme::ghost_btn_style(p)),
            if self.dark {
                "Light mode"
            } else {
                "Dark mode"
            },
            p,
            tooltip::Position::Bottom,
        );

        let update_has_new = self.update_available.is_some();
        let update_flashing = !update_has_new && self.update_flash.is_some();
        let update_tip = if let Some(info) = &self.update_available {
            format!("Update to {}", info.tag_name)
        } else if let Some((tip, _)) = &self.update_flash {
            tip.clone()
        } else if self.update_checking {
            "Checking for updates...".into()
        } else {
            format!("Check update (v{})", updater::CURRENT_VERSION)
        };
        let update_icon = if update_flashing {
            icons::check(14.0, p.success)
        } else {
            icons::refresh(
                14.0,
                if update_has_new {
                    p.primary_fg
                } else {
                    p.muted
                },
            )
        };
        let update_btn_el = button(update_icon)
            .on_press_maybe(if self.update_installing.is_some() || self.update_checking {
                None
            } else if update_has_new {
                Some(Message::InstallUpdate)
            } else {
                Some(Message::CheckForUpdate)
            })
            .padding(Padding::from([6, 6]));
        let update_btn_styled: Element<'_, Message> = if update_has_new {
            update_btn_el.style(theme::primary_btn_style(p)).into()
        } else {
            update_btn_el.style(theme::ghost_btn_style(p)).into()
        };
        let update_icon_btn = icon_tooltip(update_btn_styled, update_tip, p, tooltip::Position::Bottom);

        let folder_icon_btn = icon_tooltip(
            button(icons::folder(14.0, p.muted))
                .on_press(Message::PickDownloadDir)
                .padding(Padding::from([6, 6]))
                .style(theme::ghost_btn_style(p)),
            format!("Save folder: {}", self.download_dir),
            p,
            tooltip::Position::Bottom,
        );

        let top_bar = row![
            text("WORKSPACE").size(11.5).color(p.muted),
            space::horizontal(),
            theme_icon_btn,
            update_icon_btn,
            folder_icon_btn,
        ]
        .spacing(4)
        .align_y(Alignment::Center);

        fn nav_item<'a>(
            current: Route,
            p: theme::Palette,
            label: &'static str,
            route: Route,
            icon_el: Element<'a, Message>,
            badge: Option<usize>,
        ) -> Element<'a, Message> {
            let active = current == route;
            let mut content = row![icon_el, text(label).size(13)]
                .spacing(10)
                .align_y(Alignment::Center)
                .width(Length::Fill);

            if let Some(n) = badge.filter(|v| *v > 0) {
                content = content.push(space::horizontal()).push(
                    container(text(n.to_string()).size(11).color(p.muted))
                        .padding(Padding::from([1, 6]))
                        .style(theme::pill_style(p, false)),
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

        let mut col = column![
            top_bar,
            space::vertical().height(12),
            nav_item(
                self.route,
                p,
                "Download Manager",
                Route::Downloads,
                dl_icon,
                Some(active_dl)
            ),
            nav_item(
                self.route,
                p,
                "Convert",
                Route::Converter,
                conv_icon,
                Some(job_count)
            ),
            nav_item(
                self.route,
                p,
                "Image",
                Route::Image,
                img_icon,
                None
            ),
            space::vertical().height(Length::Fill),
        ]
        .spacing(4)
        .padding(Padding::from([18, 12]))
        .height(Length::Fill);

        if let Some(pct) = self.update_installing {
            col = col.push(
                column![
                    text(format!("Updating... {:.0}%", pct.clamp(0.0, 100.0)))
                        .size(11.0)
                        .color(p.muted),
                    progress_bar(0.0..=100.0, pct.clamp(0.0, 100.0))
                        .girth(4.0)
                        .style(theme::progress_style(p)),
                ]
                .spacing(4)
                .width(Length::Fill),
            );
        } else if let Some(info) = &self.update_available {
            let notes_snippet: String = info
                .release_notes
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .take(3)
                .collect::<Vec<_>>()
                .join("\n");
            let mut upd_card = Column::new().spacing(6).width(Length::Fill);
            upd_card = upd_card.push(
                row![
                    text(format!("New: {}", info.tag_name))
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
            if !notes_snippet.is_empty() {
                upd_card = upd_card.push(text(notes_snippet).size(10.5).color(p.muted));
            }
            if self.update_confirm_active {
                upd_card = upd_card
                    .push(text("Active tasks will be stopped.").size(10.5).color(p.error_fg))
                    .push(
                        row![
                            button(text("Confirm").size(11.5))
                                .on_press(Message::ConfirmInstallUpdate)
                                .padding(Padding::from([6, 10]))
                                .width(Length::Fill)
                                .style(theme::primary_btn_style(p)),
                            button(text("Cancel").size(11.5))
                                .on_press(Message::CancelInstallUpdate)
                                .padding(Padding::from([6, 10]))
                                .style(theme::secondary_btn_style(p)),
                        ]
                        .spacing(6),
                    );
            } else {
                upd_card = upd_card.push(
                    button(text(format!("Update to {}", info.tag_name)).size(12.0))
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
                        text(err.as_str()).size(10.5).color(p.error_fg).width(Length::Fill),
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
            .filter(|d| matches!(d.status.as_str(), "active" | "queued" | "paused"))
            .count();
        let total_speed: f64 = self
            .downloads
            .iter()
            .filter(|d| d.status == "active")
            .map(|d| d.speed_bps)
            .sum();
        let done_count = self.downloads.iter().filter(|d| d.status == "done").count();

        let input_bar = row![
            text_input(
                "Paste any link and press Enter...",
                &self.dl_url
            )
            .on_input(Message::DownloadUrlChanged)
            .on_submit(Message::InspectDownloadUrl)
            .padding(Padding::from([11, 14]))
            .size(13.0)
            .width(Length::Fill)
            .style(theme::input_style(p)),
            button(text("Paste").size(12.5))
                .on_press_maybe((!self.dl_inspecting).then_some(Message::PasteDownloadUrl))
                .padding(Padding::from([11, 14]))
                .style(theme::secondary_btn_style(p)),
            button(
                text(if self.dl_inspecting {
                    "Checking..."
                } else {
                    "Check"
                })
                .size(13.0),
            )
            .on_press_maybe((!self.dl_inspecting).then_some(Message::InspectDownloadUrl))
            .padding(Padding::from([11, 18]))
            .style(theme::primary_btn_style(p)),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let mut content = Column::new().spacing(14).width(Length::Fill);
        content = content.push(input_bar);

        if let Some(preview) = &self.dl_preview {
            content = content.push(self.view_download_preview(preview, p, content_w));
        }

        if let Some(err) = &self.dl_error {
            let needs_signin = err.contains("Sign in")
                || err.contains("advanced links")
                || err.contains("R-18")
                || err.contains("cookies.txt");
            let mut err_row = row![
                icons::alert(14.0, p.error_fg),
                text(err.as_str()).size(12.0).color(p.error_fg).width(Length::Fill),
            ]
            .spacing(8)
            .align_y(Alignment::Center);
            if needs_signin {
                err_row = err_row.push(
                    button(
                        text(if self.signin_active {
                            "Signing in..."
                        } else {
                            "Sign in"
                        })
                        .size(11.5),
                    )
                    .on_press_maybe((!self.signin_active).then_some(Message::OpenSignIn))
                    .padding(Padding::from([4, 10]))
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

        let mut filters = row![
            button(text(format!("All ({})", self.downloads.len())).size(12.0))
                .on_press(Message::SetDownloadFilter(DownloadFilter::All))
                .padding(Padding::from([5, 11]))
                .style(theme::filter_btn_style(
                    p,
                    self.dl_filter == DownloadFilter::All
                )),
            button(text(format!("Active ({})", active_tab_count)).size(12.0))
                .on_press(Message::SetDownloadFilter(DownloadFilter::Active))
                .padding(Padding::from([5, 11]))
                .style(theme::filter_btn_style(
                    p,
                    self.dl_filter == DownloadFilter::Active,
                )),
            button(text(format!("Completed ({})", done_count)).size(12.0))
                .on_press(Message::SetDownloadFilter(DownloadFilter::Completed))
                .padding(Padding::from([5, 11]))
                .style(theme::filter_btn_style(
                    p,
                    self.dl_filter == DownloadFilter::Completed,
                )),
            space::horizontal(),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        if active_count > 0 {
            filters = filters.push(text(format_speed(total_speed)).size(11.5).color(p.muted));
        }
        if self.signin_active {
            filters = filters.push(
                button(
                    row![
                        icons::key(13.0, p.muted),
                        text("Signing in...").size(12.0).color(p.muted),
                    ]
                    .spacing(5)
                    .align_y(Alignment::Center),
                )
                .padding(Padding::from([5, 9]))
                .style(theme::ghost_btn_style(p)),
            );
        } else if self.cookies_file.is_some() {
            let valid = self.cookies_count.is_some();
            let col = if valid { p.success } else { p.error_fg };
            let label = if valid { "Signed in" } else { "Sign in" };
            let tip = match self.cookies_count {
                Some(n) => format!("Signed in ({} cookies saved) — click to sign in to another site", n),
                None => "Saved session missing — click to sign in again".into(),
            };
            let out_tip = if valid {
                "Sign out & clear saved session"
            } else {
                "Clear saved session"
            };
            filters = filters.push(icon_tooltip(
                button(
                    row![icons::key(13.0, col), text(label).size(12.0).color(col)]
                        .spacing(5)
                        .align_y(Alignment::Center),
                )
                .on_press(Message::OpenSignIn)
                .padding(Padding::from([5, 9]))
                .style(theme::ghost_btn_style(p)),
                tip,
                p,
                tooltip::Position::Top,
            ));
            filters = filters.push(icon_tooltip(
                button(icons::close(11.0, p.muted))
                    .on_press(Message::SignOut)
                    .padding(Padding::from([5, 5]))
                    .style(theme::ghost_btn_style(p)),
                out_tip,
                p,
                tooltip::Position::Top,
            ));
        } else {
            filters = filters.push(icon_tooltip(
                button(
                    row![icons::key(13.0, p.muted), text("Sign in").size(12.0).color(p.muted)]
                        .spacing(5)
                        .align_y(Alignment::Center),
                )
                .on_press(Message::OpenSignIn)
                .padding(Padding::from([5, 9]))
                .style(theme::ghost_btn_style(p)),
                "Sign in to download advanced links",
                p,
                tooltip::Position::Top,
            ));
        }
        filters = filters.push(
            button(text("Clear completed").size(12.0))
                .on_press(Message::ClearDoneDownloads)
                .padding(Padding::from([5, 10]))
                .style(theme::ghost_btn_style(p)),
        );

        content = content.push(filters);

        let filtered: Vec<&DownloadItem> = self
            .downloads
            .iter()
            .filter(|d| match self.dl_filter {
                DownloadFilter::All => true,
                DownloadFilter::Active => {
                    d.status == "active" || d.status == "queued" || d.status == "paused"
                }
                DownloadFilter::Completed => d.status == "done",
            })
            .collect();

        if filtered.is_empty() {
            let empty = container(
                column![
                    text("No downloads yet").size(13.5).color(p.text),
                    text("Paste a link above and press Enter to confirm format.")
                        .size(12.0)
                        .color(p.muted),
                ]
                .spacing(4)
                .align_x(Alignment::Center),
            )
            .width(Length::Fill)
            .padding(Padding::from([48, 20]))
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

        content.into()
    }

    fn view_download_preview<'a>(
        &'a self,
        preview: &'a LinkPreview,
        p: theme::Palette,
        content_w: f32,
    ) -> Element<'a, Message> {
        let threads: Vec<String> = THREAD_OPTIONS.iter().map(|s| s.to_string()).collect();

        let primary_opts = downloader::primary_options_for_preview(&preview.kind);
        let output_opts =
            downloader::output_options_for_preview(&preview.kind, &self.dl_preview_format);

        let (title, meta, show_threads, show_playlist) = match &preview.kind {
            LinkKind::DirectFile {
                filename,
                total_bytes,
                is_image,
                ..
            } => {
                let kind_label = if *is_image { "Image" } else { "Direct file" };
                let meta = if *total_bytes > 0 {
                    format!("{} · {}", format_bytes(*total_bytes), kind_label)
                } else {
                    kind_label.into()
                };
                (filename.as_str(), meta, true, false)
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
                (title.as_str(), meta, true, *has_playlist)
            }
            LinkKind::ImageGallery {
                title,
                site,
                images,
            } => {
                let n = images.len();
                let meta = format!(
                    "{} · {} image{}",
                    site,
                    n,
                    if n == 1 { "" } else { "s" }
                );
                (title.as_str(), meta, false, false)
            }
            LinkKind::Ugoira {
                title,
                site,
                frames,
                ..
            } => {
                let meta = format!("{} · Animation ({} frames)", site, frames.len());
                (title.as_str(), meta, false, false)
            }
        };

        let mut action_row = row![].spacing(8).align_y(Alignment::Center);
        if !primary_opts.is_empty() {
            action_row = action_row.push(
                pick_list(
                    primary_opts,
                    Some(self.dl_preview_format.clone()),
                    Message::PreviewFormatChanged,
                )
                .text_size(12.0)
                .padding(Padding::from([7, 10]))
                .width(108)
                .style(theme::pick_style(p))
                .menu_style(theme::menu_style(p)),
            );
        }
        if !output_opts.is_empty() {
            action_row = action_row.push(
                pick_list(
                    output_opts,
                    Some(self.dl_preview_output.clone()),
                    Message::PreviewOutputChanged,
                )
                .text_size(12.0)
                .padding(Padding::from([7, 10]))
                .width(124)
                .style(theme::pick_style(p))
                .menu_style(theme::menu_style(p)),
            );
        }
        if show_threads {
            action_row = action_row.push(
                pick_list(
                    threads,
                    Some(threads_to_label(self.dl_threads)),
                    Message::DownloadThreadsChanged,
                )
                .text_size(12.0)
                .padding(Padding::from([7, 10]))
                .width(86)
                .style(theme::pick_style(p))
                .menu_style(theme::menu_style(p)),
            );
        }
        if show_playlist {
            action_row = action_row.push(
                button(text("Playlist").size(12.0))
                    .on_press(Message::TogglePlaylist)
                    .padding(Padding::from([7, 11]))
                    .style(theme::filter_btn_style(p, self.dl_playlist)),
            );
        }
        let download_label = match &preview.kind {
            LinkKind::ImageGallery { images, .. } if images.len() > 1 => {
                format!("Download all ({})", images.len())
            }
            _ => "Download".into(),
        };
        action_row = action_row
            .push(
                button(text(download_label).size(12.5))
                    .on_press(Message::ConfirmDownload)
                    .padding(Padding::from([8, 16]))
                    .style(theme::primary_btn_style(p)),
            )
            .push(
                button(icons::close(12.0, p.muted))
                    .on_press(Message::ClearPreview)
                    .padding(Padding::from([7, 8]))
                    .style(theme::ghost_btn_style(p)),
            );

        let title_col = column![
            text(title)
                .size(13.5)
                .color(p.text)
                .wrapping(text::Wrapping::WordOrGlyph),
            text(meta).size(11.5).color(p.muted),
        ]
        .spacing(3)
        .width(Length::Fill);

        let header: Element<'a, Message> = if self.viewport_width < 1040.0 {
            column![title_col, action_row]
                .spacing(8)
                .width(Length::Fill)
                .into()
        } else {
            row![title_col, action_row]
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
                        let btn_el: Element<'a, Message> = match dl_item {
                            Some(d) if matches!(d.status.as_str(), "active" | "queued") => button(
                                text("Downloading...")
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
                                    text("Deleted · Retry")
                                        .size(11.5)
                                        .color(p.error_fg)
                                        .align_x(Alignment::Center)
                                        .width(Length::Fill),
                                )
                                .on_press(Message::DownloadGalleryImage(idx))
                                .padding(Padding::from([6, 8]))
                                .width(Length::Fill)
                                .style(theme::secondary_btn_style(p))
                                .into()
                            }
                            Some(d) if d.status == "done" && !d.file_path.is_empty() => button(
                                text("Saved")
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
                            Some(d) if d.status == "error" => button(
                                text("Retry")
                                    .size(11.5)
                                    .color(p.error_fg)
                                    .align_x(Alignment::Center)
                                    .width(Length::Fill),
                            )
                            .on_press(Message::DownloadGalleryImage(idx))
                            .padding(Padding::from([6, 8]))
                            .width(Length::Fill)
                            .style(theme::secondary_btn_style(p))
                            .into(),
                            _ => button(
                                text("Download")
                                    .size(11.5)
                                    .align_x(Alignment::Center)
                                    .width(Length::Fill),
                            )
                            .on_press(Message::DownloadGalleryImage(idx))
                            .padding(Padding::from([6, 8]))
                            .width(Length::Fill)
                            .style(theme::primary_btn_style(p))
                            .into(),
                        };

                        let card = column![thumb_box, btn_el].spacing(6).width(Length::Fill);
                        grid_row = grid_row.push(card);
                    }
                    for _ in chunk.len()..cols {
                        grid_row = grid_row.push(space::horizontal().width(Length::Fill));
                    }
                    grid = grid.push(grid_row);
                }

                let grid_scroll = container(
                    scrollable(grid)
                        .height(Length::Shrink)
                        .direction(theme::hidden_scroll_dir())
                        .style(theme::scroll_style(p)),
                )
                .max_height((self.win_height * 0.46).clamp(220.0, 420.0))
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
            if is_copied { "Copied!" } else { "Copy URL" },
            p,
            tooltip::Position::Top,
        );

        let mut actions = row![copy_btn].spacing(6).align_y(Alignment::Center);
        match item.status.as_str() {
            "active" | "queued" => {
                actions = actions.push(
                    button(
                        row![icons::pause(12.0, p.text), text("Pause").size(12.0)]
                            .spacing(4)
                            .align_y(Alignment::Center),
                    )
                    .on_press(Message::PauseDownload(item.id.clone()))
                    .padding(Padding::from([5, 10]))
                    .style(theme::secondary_btn_style(p)),
                );
            }
            "paused" | "error" => {
                actions = actions.push(
                    button(
                        row![icons::play(12.0, p.text), text("Resume").size(12.0)]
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
                    "Redownload file",
                    p,
                    tooltip::Position::Top,
                ));
            }
            "done" if !item.file_path.is_empty() => {
                actions = actions.push(icon_tooltip(
                    button(icons::folder(14.0, p.text))
                        .on_press(Message::OpenPath(item.file_path.clone()))
                        .padding(Padding::from([6, 9]))
                        .style(theme::secondary_btn_style(p)),
                    "Open file location",
                    p,
                    tooltip::Position::Top,
                ));
            }
            _ => {}
        }
        actions = actions.push(
            button(icons::close(12.0, p.muted))
                .on_press(Message::RemoveDownload(item.id.clone()))
                .padding(Padding::from([6, 8]))
                .style(theme::ghost_btn_style(p)),
        );

        if item.status == "done" {
            let size_bytes = if item.total_bytes > 0 {
                item.total_bytes
            } else {
                item.downloaded_bytes
            };
            let mut summary_row = row![].align_y(Alignment::Center);
            if size_bytes > 0 {
                summary_row = summary_row.push(
                    text(format!("{} · ", format_bytes(size_bytes)))
                        .size(11.5)
                        .color(p.muted),
                );
            }
            summary_row = summary_row.push(if is_deleted {
                text("Deleted").size(11.5).color(p.error_fg)
            } else {
                text("Done").size(11.5).color(p.success)
            });
            let done_row = row![
                column![
                    text(item.title.as_str())
                        .size(13.5)
                        .color(if is_deleted { p.muted } else { p.text })
                        .wrapping(text::Wrapping::WordOrGlyph),
                    summary_row,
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
                match format_eta(remaining, item.speed_bps) {
                    Some(eta) if item.total_bytes > 0 => format!("{} · {}", speed, eta),
                    _ => speed,
                }
            }
            "queued" => "Queued".into(),
            "paused" => "Paused".into(),
            "error" => "Failed".into(),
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

        let mut card = column![
            top,
            progress_bar(0.0..=100.0, item.progress.clamp(0.0, 100.0) as f32)
                .girth(5.0)
                .style(theme::progress_style(p)),
            meta,
        ]
        .spacing(8)
        .width(Length::Fill);

        if let Some(err) = &item.error {
            card = card.push(
                container(text(err.as_str()).size(11.5).color(p.error_fg))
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

    fn view_converter(&self, p: theme::Palette) -> Element<'_, Message> {
        let drop_zone = container(
            column![
                icons::upload(20.0, if self.drag_hover { p.text } else { p.muted }),
                text(if self.drag_hover {
                    "Release to add files"
                } else {
                    "Drop files here to convert locally"
                })
                .size(14.0)
                .color(p.text),
                space::vertical().height(4),
                button(text("Choose Files").size(12.5))
                    .on_press(Message::PickConverterFiles)
                    .padding(Padding::from([8, 18]))
                    .style(theme::primary_btn_style(p)),
            ]
            .spacing(8)
            .align_x(Alignment::Center),
        )
        .padding(Padding::from([28, 20]))
        .width(Length::Fill)
        .center_x(Length::Fill)
        .style(theme::dropzone_style(p, self.drag_hover));

        let ready_count = self
            .jobs
            .iter()
            .filter(|j| j.status == "ready" && j.engine_ready)
            .count();

        let summary_bar = row![
            text(format!(
                "{} file{} · {} ready",
                self.jobs.len(),
                if self.jobs.len() == 1 { "" } else { "s" },
                ready_count
            ))
            .size(12.0)
            .color(p.muted),
            space::horizontal(),
            button(text("Clear done").size(12.0))
                .on_press(Message::ClearDoneConverterJobs)
                .padding(Padding::from([6, 10]))
                .style(theme::ghost_btn_style(p)),
            button(text("Convert All").size(12.5))
                .on_press_maybe((ready_count > 0).then_some(Message::ConvertAllJobs))
                .padding(Padding::from([7, 14]))
                .style(theme::primary_btn_style(p)),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let mut content = Column::new()
            .spacing(14)
            .width(Length::Fill)
            .height(Length::Fill);
        content = content.push(drop_zone);

        if let Some(err) = &self.conv_error {
            content = content.push(
                container(
                    row![
                        icons::alert(14.0, p.error_fg),
                        text(err.as_str()).size(12.0).color(p.error_fg).width(Length::Fill),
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

        content = content.push(summary_bar);

        if !self.jobs.is_empty() {
            let mut list = Column::new().spacing(8).width(Length::Fill);
            for job in &self.jobs {
                list = list.push(self.view_converter_job(job, p));
            }
            content = content.push(
                scrollable(list)
                    .height(Length::Fill)
                    .direction(theme::hidden_scroll_dir())
                    .style(theme::scroll_style(p)),
            );
        } else {
            content = content.push(space::vertical().height(Length::Fill));
        }

        // Show install progress for Office/LibreOffice/FFmpeg; show LibreOffice hint when Office is missing.
        if let Some(ref tool) = self.installing_tool {
            let note = row![
                space::horizontal(),
                text(format!(
                    "{} · {} {:.0}%",
                    tool,
                    self.tool_install_stage,
                    self.tool_install_progress.clamp(0.0, 100.0)
                ))
                .size(11.0)
                .color(p.muted),
            ]
            .width(Length::Fill);
            content = content.push(note);
        } else if !self.office_ready() {
            let note = row![
                space::horizontal(),
                button(
                    text("MS Office not detected · Install LibreOffice")
                        .size(11.0)
                        .color(p.muted),
                )
                .on_press_maybe(
                    self.installing_tool
                        .is_none()
                        .then(|| Message::InstallEngine("Office".into())),
                )
                .padding(Padding::from([3, 8]))
                .style(theme::ghost_btn_style(p)),
            ]
            .width(Length::Fill);
            content = content.push(note);
        }

        content.into()
    }

    fn view_converter_job<'a>(
        &'a self,
        job: &'a ConverterJob,
        p: theme::Palette,
    ) -> Element<'a, Message> {
        let id_for_pick = job.id.clone();
        let is_deleted = job.status == "done"
            && !job.output_path.is_empty()
            && self.missing_paths.contains(&job.output_path);
        let target_options: Vec<String> = job.targets.iter().map(|t| t.to_uppercase()).collect();
        let selected_target = Some(job.to_ext.to_uppercase());

        let action_btn: Element<'_, Message> = match job.status.as_str() {
            "converting" => {
                let label = match job.progress {
                    Some(pct) => format!("Converting... {:.0}%", pct.clamp(0.0, 99.9)),
                    None => "Converting...".into(),
                };
                row![
                    text(label).size(12.0).color(p.muted),
                    button(text("Cancel").size(11.5))
                        .on_press(Message::CancelConvertJob(job.id.clone()))
                        .padding(Padding::from([5, 10]))
                        .style(theme::secondary_btn_style(p)),
                ]
                .spacing(8)
                .align_y(Alignment::Center)
                .into()
            }
            "queued" => row![
                text("Queued").size(12.0).color(p.muted),
                button(text("Cancel").size(11.5))
                    .on_press(Message::CancelConvertJob(job.id.clone()))
                    .padding(Padding::from([5, 10]))
                    .style(theme::secondary_btn_style(p)),
            ]
            .spacing(8)
            .align_y(Alignment::Center)
            .into(),
            "done" if is_deleted => row![
                text("Deleted").size(12.0).color(p.error_fg),
                button(text("Retry").size(12.0))
                    .on_press(Message::StartConvertJob(job.id.clone()))
                    .padding(Padding::from([6, 12]))
                    .style(theme::secondary_btn_style(p)),
            ]
            .spacing(8)
            .align_y(Alignment::Center)
            .into(),
            "done" if !job.output_path.is_empty() => row![
                text("Done").size(12.0).color(p.success),
                icon_tooltip(
                    button(icons::folder(14.0, p.text))
                        .on_press(Message::OpenPath(job.output_path.clone()))
                        .padding(Padding::from([6, 9]))
                        .style(theme::secondary_btn_style(p)),
                    "Open file location",
                    p,
                    tooltip::Position::Top,
                ),
            ]
            .spacing(8)
            .align_y(Alignment::Center)
            .into(),
            "done" => text("Done").size(12.0).color(p.success).into(),
            "error" => row![
                text("Failed").size(12.0).color(p.error_fg),
                button(text("Retry").size(12.0))
                    .on_press(Message::StartConvertJob(job.id.clone()))
                    .padding(Padding::from([6, 12]))
                    .style(theme::secondary_btn_style(p)),
            ]
            .spacing(8)
            .align_y(Alignment::Center)
            .into(),
            _ if !job.engine_ready => button(text("Install").size(12.0))
                .on_press_maybe(
                    self.installing_tool
                        .is_none()
                        .then(|| Message::InstallEngine(job.engine.clone())),
                )
                .padding(Padding::from([6, 12]))
                .style(theme::secondary_btn_style(p))
                .into(),
            _ => button(text("Convert").size(12.0))
                .on_press(Message::StartConvertJob(job.id.clone()))
                .padding(Padding::from([6, 12]))
                .style(theme::primary_btn_style(p))
                .into(),
        };

        let meta_row = row![text(format!(
            "{} · {}",
            format_bytes(job.size_bytes),
            job.category
        ))
        .size(11.5)
        .color(p.muted)]
        .spacing(8)
        .align_y(Alignment::Center);

        let target_widget: Element<'_, Message> =
            if matches!(job.status.as_str(), "converting" | "queued") {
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

        let main_row = row![
            column![
                text(job.name.as_str())
                    .size(13.0)
                    .color(if is_deleted { p.muted } else { p.text })
                    .wrapping(text::Wrapping::WordOrGlyph),
                meta_row
            ]
            .spacing(3)
            .width(Length::Fill),
            text("to").size(12.0).color(p.muted),
            target_widget,
            action_btn,
            button(icons::close(12.0, p.muted))
                .on_press(Message::RemoveConverterJob(job.id.clone()))
                .padding(Padding::from([6, 8]))
                .style(theme::ghost_btn_style(p)),
        ]
        .spacing(10)
        .align_y(Alignment::Center);

        let mut card = column![main_row].spacing(8).width(Length::Fill);
        if let Some(err) = &job.error {
            card = card.push(
                container(text(err.as_str()).size(11.5).color(p.error_fg))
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
    use super::format_eta;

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
}
