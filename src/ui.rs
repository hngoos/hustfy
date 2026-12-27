use crate::icons;
use crate::theme;
use crate::tray;
use futures_util::stream;
use hustfy_lib::converter::{self, ConverterJob, EngineStatus};
use hustfy_lib::downloader::{self, DlToolStatus, DownloadItem};
use hustfy_lib::events::CoreEvent;
use hustfy_lib::state::AppCore;
use hustfy_lib::updater::{self, UpdateInfo};
use iced::widget::{
    button, column, container, pick_list, progress_bar, row, scrollable, space, text, text_input,
    Column,
};
use iced::{window, Alignment, Element, Length, Padding, Size, Subscription, Task, Theme};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::mpsc::UnboundedReceiver;

static INIT_RX: OnceLock<Mutex<Option<UnboundedReceiver<CoreEvent>>>> = OnceLock::new();
static INIT_CORE: OnceLock<Arc<AppCore>> = OnceLock::new();

pub fn set_bootstrap(core: Arc<AppCore>, rx: UnboundedReceiver<CoreEvent>) {
    let _ = INIT_CORE.set(core);
    let _ = INIT_RX.set(Mutex::new(Some(rx)));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Downloads,
    Converter,
}

impl Route {
    fn from_str(s: &str) -> Self {
        match s {
            "converter" => Self::Converter,
            _ => Self::Downloads,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Downloads => "downloads",
            Self::Converter => "converter",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadFilter {
    All,
    Active,
    Completed,
}

const DOWNLOAD_FORMATS: &[&str] = &[
    "Auto",
    "Video · Best MP4",
    "Video · 1080p",
    "Video · 720p",
    "Audio · MP3",
    "Audio · M4A",
    "Direct HTTP",
];

const THREAD_OPTIONS: &[&str] = &["Auto", "8 thr", "16 thr", "32 thr"];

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

#[derive(Debug, Clone)]
pub enum Message {
    WindowOpened(window::Id),
    WindowCloseRequested(window::Id),
    FileHovered,
    FileHoverLeft,
    FileDropped(PathBuf),
    Core(CoreEvent),

    SelectRoute(Route),
    ToggleTheme,

    // Downloads
    DownloadUrlChanged(String),
    DownloadFormatChanged(String),
    DownloadThreadsChanged(String),
    TogglePlaylist,
    DlToolsDetected(Result<Vec<DlToolStatus>, String>),
    StartDownload,
    DownloadStarted(Result<DownloadItem, String>),
    PauseDownload(String),
    ResumeDownload(String),
    ResumeFinished(Result<(), String>),
    RemoveDownload(String),
    ClearDoneDownloads,
    SetDownloadFilter(DownloadFilter),
    PickDownloadDir,
    DownloadDirPicked(Result<Option<String>, String>),
    OpenPath(String),

    // Shared tool installation
    RefreshEngines,
    EnginesDetected(Result<Vec<EngineStatus>, String>),
    InstallEngine(String),
    ToolInstalled(Result<String, String>),
    DismissToolNotice,

    // Converter
    PickConvertOutputDir,
    ConvertOutputDirPicked(Result<Option<String>, String>),
    ResetConvertOutputDir,
    PickConverterFiles,
    ConverterFilesAdded(Result<Vec<ConverterJob>, String>),
    SetConverterTarget { id: String, target: String },
    ConverterTargetUpdated(Result<ConverterJob, String>),
    StartConvertJob(String),
    ConvertJobStarted(Result<(), String>),
    ConvertAllJobs,
    ConvertAllStarted(Result<usize, String>),
    RemoveConverterJob(String),
    ClearDoneConverterJobs,

    // Auto-updater
    CheckForUpdate,
    UpdateChecked(Result<Option<UpdateInfo>, String>),
    InstallUpdate,
    UpdateLaunched(Result<PathBuf, String>),
}

pub struct App {
    core: Arc<AppCore>,
    main_window: Option<window::Id>,
    route: Route,
    dark: bool,

    // Download Manager state
    download_dir: String,
    dl_url: String,
    dl_format: String,
    dl_threads: u8,
    dl_playlist: bool,
    dl_filter: DownloadFilter,
    dl_tools: Vec<DlToolStatus>,
    downloads: Vec<DownloadItem>,
    dl_error: Option<String>,

    // Shared tool install feedback
    installing_tool: Option<String>,
    tool_notice: Option<String>,

    // Converter state
    engines: Vec<EngineStatus>,
    jobs: Vec<ConverterJob>,
    convert_output_dir: Option<String>,
    drag_hover: bool,
    conv_error: Option<String>,

    // Auto-updater state
    update_checking: bool,
    update_manual: bool,
    update_available: Option<UpdateInfo>,
    update_installing: Option<f32>,
    update_status: Option<String>,
}

fn load_window_icon() -> Option<window::Icon> {
    let bytes = include_bytes!("../assets/icon-32.png");
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    window::icon::from_rgba(img.into_raw(), w, h).ok()
}

fn open_main_window() -> Task<Message> {
    let settings = window::Settings {
        size: Size::new(1040.0, 690.0),
        min_size: Some(Size::new(820.0, 540.0)),
        exit_on_close_request: false,
        icon: load_window_icon(),
        ..Default::default()
    };
    let (_id, task) = window::open(settings);
    task.map(Message::WindowOpened)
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

        let cfg = core.config.lock().unwrap().clone();
        let persisted_downloads = downloader::list_downloads(&core);

        let client_for_update = core.http_client.clone();
        let app = Self {
            core,
            main_window: None,
            route: Route::from_str(&cfg.last_route),
            dark: cfg.theme != "light",
            download_dir: cfg.download_dir,
            dl_url: String::new(),
            dl_format: "Auto".into(),
            dl_threads: cfg.dl_threads,
            dl_playlist: false,
            dl_filter: DownloadFilter::All,
            dl_tools: Vec::new(),
            downloads: persisted_downloads,
            dl_error: None,
            installing_tool: None,
            tool_notice: None,
            engines: Vec::new(),
            jobs: Vec::new(),
            convert_output_dir: cfg.convert_output_dir,
            drag_hover: false,
            conv_error: None,
            update_checking: true,
            update_manual: false,
            update_available: None,
            update_installing: None,
            update_status: None,
        };

        let init_task = Task::batch([
            open_main_window(),
            Task::perform(converter::detect_engines(), Message::EnginesDetected),
            Task::perform(downloader::detect_dl_tools(), Message::DlToolsDetected),
            Task::perform(
                updater::check_for_update(client_for_update),
                Message::UpdateChecked,
            ),
        ]);
        (app, init_task)
    }

    pub fn title(&self, _id: window::Id) -> String {
        "Hustfy".into()
    }

    pub fn theme(&self, _id: window::Id) -> Theme {
        theme::iced_theme(self.dark)
    }

    pub fn subscription(&self) -> Subscription<Message> {
        let close_sub = window::close_requests().map(Message::WindowCloseRequested);
        let win_events = window::events().filter_map(|(_id, event)| match event {
            window::Event::FileHovered(_) => Some(Message::FileHovered),
            window::Event::FilesHoveredLeft => Some(Message::FileHoverLeft),
            window::Event::FileDropped(path) => Some(Message::FileDropped(path)),
            _ => None,
        });
        let core_sub = Subscription::run(core_event_stream).map(Message::Core);
        Subscription::batch([close_sub, win_events, core_sub])
    }

    fn save_config(&self) {
        let mut cfg = self.core.config.lock().unwrap();
        cfg.theme = if self.dark { "dark" } else { "light" }.into();
        cfg.last_route = self.route.as_str().into();
        cfg.download_dir = self.download_dir.clone();
        cfg.dl_threads = self.dl_threads;
        cfg.convert_output_dir = self.convert_output_dir.clone();
        let _ = self.core.save_config(&cfg);
    }

    fn engine_display_name(&self, engine_key: &str) -> String {
        self.engines
            .iter()
            .find(|e| e.name == engine_key)
            .map(|e| e.display_name.clone())
            .unwrap_or_else(|| engine_key.to_string())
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
                Task::none()
            }
            Message::WindowCloseRequested(id) => {
                if self.main_window == Some(id) {
                    self.main_window = None;
                }
                self.drag_hover = false;
                let close_task = window::close(id);
                tray::trim_working_set();
                close_task
            }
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
                self.route = Route::Converter;
                self.save_config();
                let core = Arc::clone(&self.core);
                let paths = vec![path.to_string_lossy().to_string()];
                Task::perform(
                    converter::add_converter_files(core, paths),
                    Message::ConverterFilesAdded,
                )
            }
            Message::Core(ev) => match ev {
                CoreEvent::DownloadUpdated(item) => {
                    self.upsert_download(item);
                    Task::none()
                }
                CoreEvent::ConverterUpdated(job) => {
                    self.upsert_job(job);
                    Task::none()
                }
                CoreEvent::UpdateProgress(pct) => {
                    self.update_installing = Some(pct);
                    Task::none()
                }
                CoreEvent::TrayShowWindow => {
                    if let Some(id) = self.main_window {
                        Task::batch([window::minimize(id, false), window::gain_focus(id)])
                    } else {
                        open_main_window()
                    }
                }
                CoreEvent::TrayQuit => {
                    downloader::cancel_all_downloads(&self.core);
                    iced::exit()
                }
            },

            Message::SelectRoute(route) => {
                self.route = route;
                self.save_config();
                if route == Route::Converter && self.engines.is_empty() {
                    return Task::perform(converter::detect_engines(), Message::EnginesDetected);
                }
                Task::none()
            }
            Message::ToggleTheme => {
                self.dark = !self.dark;
                self.save_config();
                Task::none()
            }

            // Downloads
            Message::DownloadUrlChanged(val) => {
                self.dl_url = val;
                Task::none()
            }
            Message::DownloadFormatChanged(val) => {
                self.dl_format = val;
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
            Message::DlToolsDetected(res) => {
                if let Ok(list) = res {
                    self.dl_tools = list;
                }
                Task::none()
            }
            Message::StartDownload => {
                let url = self.dl_url.trim().to_string();
                if url.is_empty() {
                    self.dl_error = Some("Paste a URL first".into());
                    return Task::none();
                }
                self.dl_error = None;
                let format = self.dl_format.clone();
                let playlist = self.dl_playlist;
                let threads = self.dl_threads;
                let core = Arc::clone(&self.core);
                Task::perform(
                    downloader::start_download(core, url, format, playlist, threads),
                    Message::DownloadStarted,
                )
            }
            Message::DownloadStarted(res) => match res {
                Ok(item) => {
                    self.dl_url.clear();
                    self.dl_error = None;
                    self.upsert_download(item);
                    Task::none()
                }
                Err(e) => {
                    self.dl_error = Some(e);
                    Task::none()
                }
            },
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
            Message::DownloadDirPicked(res) => {
                match res {
                    Ok(Some(dir)) => {
                        self.download_dir = dir;
                        self.dl_error = None;
                    }
                    Ok(None) => {}
                    Err(e) => self.dl_error = Some(e),
                }
                Task::none()
            }
            Message::OpenPath(path) => {
                if let Err(e) = downloader::open_path_in_explorer(&path) {
                    if self.route == Route::Converter {
                        self.conv_error = Some(e);
                    } else {
                        self.dl_error = Some(e);
                    }
                }
                Task::none()
            }

            // Shared tools
            Message::RefreshEngines => Task::batch([
                Task::perform(converter::detect_engines(), Message::EnginesDetected),
                Task::perform(downloader::detect_dl_tools(), Message::DlToolsDetected),
            ]),
            Message::EnginesDetected(res) => match res {
                Ok(list) => {
                    self.engines = list;
                    for job in &mut self.jobs {
                        job.engine_ready = self
                            .engines
                            .iter()
                            .find(|e| e.name == job.engine)
                            .map(|e| e.ready)
                            .unwrap_or(job.engine == "Rust Native");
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
                self.installing_tool = Some(name.clone());
                self.tool_notice = Some(format!("Downloading {} into Hustfy folder...", name));
                if self.route == Route::Converter {
                    self.conv_error = None;
                } else {
                    self.dl_error = None;
                }
                let core = Arc::clone(&self.core);
                Task::perform(
                    converter::install_tool_local(core, name),
                    Message::ToolInstalled,
                )
            }
            Message::ToolInstalled(res) => {
                self.installing_tool = None;
                match res {
                    Ok(msg) => {
                        self.tool_notice = Some(msg);
                    }
                    Err(e) => {
                        self.tool_notice = None;
                        if self.route == Route::Converter {
                            self.conv_error = Some(e);
                        } else {
                            self.dl_error = Some(e);
                        }
                    }
                }
                Task::batch([
                    Task::perform(converter::detect_engines(), Message::EnginesDetected),
                    Task::perform(downloader::detect_dl_tools(), Message::DlToolsDetected),
                ])
            }
            Message::DismissToolNotice => {
                self.tool_notice = None;
                Task::none()
            }

            // Converter
            Message::PickConvertOutputDir => {
                let core = Arc::clone(&self.core);
                Task::perform(
                    converter::pick_convert_output_dir(core),
                    Message::ConvertOutputDirPicked,
                )
            }
            Message::ConvertOutputDirPicked(res) => {
                match res {
                    Ok(Some(dir)) => {
                        self.convert_output_dir = Some(dir);
                        self.conv_error = None;
                    }
                    Ok(None) => {}
                    Err(e) => self.conv_error = Some(e),
                }
                Task::none()
            }
            Message::ResetConvertOutputDir => {
                if let Err(e) = converter::reset_convert_output_dir(&self.core) {
                    self.conv_error = Some(e);
                } else {
                    self.convert_output_dir = None;
                }
                Task::none()
            }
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

            // Auto-updater
            Message::CheckForUpdate => {
                if self.update_checking || self.update_installing.is_some() {
                    return Task::none();
                }
                self.update_checking = true;
                self.update_manual = true;
                self.update_status = None;
                let client = self.core.http_client.clone();
                Task::perform(updater::check_for_update(client), Message::UpdateChecked)
            }
            Message::UpdateChecked(res) => {
                let manual = self.update_manual;
                self.update_checking = false;
                self.update_manual = false;
                match res {
                    Ok(Some(info)) => {
                        self.update_available = Some(info);
                        self.update_status = None;
                    }
                    Ok(None) => {
                        self.update_available = None;
                        if manual {
                            self.update_status = Some("Up to date".into());
                        }
                    }
                    Err(e) => {
                        if manual {
                            self.update_status = Some(e);
                        }
                    }
                }
                Task::none()
            }
            Message::InstallUpdate => {
                if self.update_installing.is_some() {
                    return Task::none();
                }
                let Some(info) = self.update_available.clone() else {
                    return Task::none();
                };
                self.update_installing = Some(0.0);
                self.update_status = None;
                let core = Arc::clone(&self.core);
                Task::perform(
                    updater::download_and_launch_update(core, info),
                    Message::UpdateLaunched,
                )
            }
            Message::UpdateLaunched(res) => match res {
                Ok(_) => {
                    downloader::cancel_all_downloads(&self.core);
                    iced::exit()
                }
                Err(e) => {
                    self.update_installing = None;
                    self.update_status = Some(e);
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

        let main_content = match self.route {
            Route::Downloads => self.view_downloads(p),
            Route::Converter => self.view_converter(p),
        };

        let body = container(main_content)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(Padding::from([24, 28]))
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

        let brand = row![
            container(text("H").size(13).color(p.primary_fg))
                .width(24)
                .height(24)
                .center_x(24)
                .center_y(24)
                .style(move |_| container::Style {
                    background: Some(iced::Background::Color(p.primary_bg)),
                    border: iced::Border {
                        radius: 6.0.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                }),
            text("Hustfy").size(15).color(p.text),
        ]
        .spacing(10)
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

        let theme_btn = button(
            row![
                if self.dark {
                    icons::sun(14.0, p.muted)
                } else {
                    icons::moon(14.0, p.muted)
                },
                text(if self.dark { "Light mode" } else { "Dark mode" }).size(12.5),
            ]
            .spacing(9)
            .align_y(Alignment::Center),
        )
        .on_press(Message::ToggleTheme)
        .padding(Padding::from([8, 12]))
        .width(Length::Fill)
        .style(theme::ghost_btn_style(p));

        let updater_el: Element<'_, Message> = if let Some(pct) = self.update_installing {
            column![
                text(format!("Updating... {:.0}%", pct.clamp(0.0, 100.0)))
                    .size(11.0)
                    .color(p.muted),
                progress_bar(0.0..=100.0, pct.clamp(0.0, 100.0))
                    .girth(4.0)
                    .style(theme::progress_style(p)),
            ]
            .spacing(5)
            .width(Length::Fill)
            .into()
        } else if let Some(info) = &self.update_available {
            button(
                text(format!("Update to {}", info.tag_name))
                    .size(12.0),
            )
            .on_press(Message::InstallUpdate)
            .padding(Padding::from([8, 12]))
            .width(Length::Fill)
            .style(theme::primary_btn_style(p))
            .into()
        } else {
            let label = if self.update_checking {
                "Checking updates...".to_string()
            } else {
                format!("v{} · Check update", updater::CURRENT_VERSION)
            };
            let mut ucol = column![button(text(label).size(11.5))
                .on_press_maybe((!self.update_checking).then_some(Message::CheckForUpdate))
                .padding(Padding::from([6, 10]))
                .width(Length::Fill)
                .style(theme::ghost_btn_style(p))]
            .spacing(3)
            .width(Length::Fill);
            if let Some(st) = &self.update_status {
                ucol = ucol.push(text(st.as_str()).size(10.5).color(p.muted));
            }
            ucol.into()
        };

        let col = column![
            brand,
            space::vertical().height(20),
            text("WORKSPACE").size(10.5).color(p.muted),
            space::vertical().height(6),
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
            space::vertical().height(Length::Fill),
            updater_el,
            space::vertical().height(4),
            text("Closes to System Tray").size(11).color(p.muted),
            space::vertical().height(8),
            theme_btn,
        ]
        .spacing(4)
        .padding(Padding::from([20, 14]))
        .height(Length::Fill);

        container(col)
            .width(214)
            .height(Length::Fill)
            .style(theme::sidebar_style(p))
            .into()
    }

    fn view_tool_notice(&self, p: theme::Palette) -> Option<Element<'_, Message>> {
        let msg = self.tool_notice.as_deref()?;
        Some(
            container(
                row![
                    text(msg).size(12.0).color(p.text).width(Length::Fill),
                    button(icons::close(11.0, p.muted))
                        .on_press(Message::DismissToolNotice)
                        .padding(Padding::from([2, 6]))
                        .style(theme::ghost_btn_style(p)),
                ]
                .align_y(Alignment::Center),
            )
            .padding(Padding::from([8, 12]))
            .width(Length::Fill)
            .style(theme::card_style(p))
            .into(),
        )
    }

    fn view_downloads(&self, p: theme::Palette) -> Element<'_, Message> {
        let active_count = self.downloads.iter().filter(|d| d.status == "active").count();
        let queued_count = self.downloads.iter().filter(|d| d.status == "queued").count();
        let total_speed: f64 = self
            .downloads
            .iter()
            .filter(|d| d.status == "active")
            .map(|d| d.speed_bps)
            .sum();
        let done_count = self.downloads.iter().filter(|d| d.status == "done").count();

        let mut title_row = row![text("Download Manager").size(20).color(p.text)]
            .spacing(8)
            .align_y(Alignment::Center);

        for tool in &self.dl_tools {
            let dot = if tool.ready { "●" } else { "○" };
            let is_installing = self.installing_tool.as_deref() == Some(tool.name.as_str());
            if tool.ready || !tool.installable {
                title_row = title_row.push(
                    container(
                        text(format!("{} {}", dot, tool.name))
                            .size(11.0)
                            .color(if tool.ready { p.text } else { p.muted }),
                    )
                    .padding(Padding::from([3, 9]))
                    .style(theme::pill_style(p, tool.ready)),
                );
            } else {
                let label = if is_installing {
                    format!("Installing {}...", tool.name)
                } else {
                    format!("{} {} · Install", dot, tool.name)
                };
                title_row = title_row.push(
                    button(text(label).size(11.0))
                        .on_press_maybe(
                            self.installing_tool
                                .is_none()
                                .then(|| Message::InstallEngine(tool.name.clone())),
                        )
                        .padding(Padding::from([3, 9]))
                        .style(theme::secondary_btn_style(p)),
                );
            }
        }

        let subtitle = if queued_count > 0 {
            format!(
                "{} active · {} queued · {} · {}",
                active_count,
                queued_count,
                format_speed(total_speed),
                self.download_dir
            )
        } else {
            format!(
                "{} active · {} · {}",
                active_count,
                format_speed(total_speed),
                self.download_dir
            )
        };

        let header = row![
            column![title_row, text(subtitle).size(12.0).color(p.muted)]
                .spacing(3)
                .width(Length::Fill),
            button(
                row![icons::folder(13.0, p.text), text("Folder").size(12.0)]
                    .spacing(6)
                    .align_y(Alignment::Center),
            )
            .on_press(Message::PickDownloadDir)
            .padding(Padding::from([7, 12]))
            .style(theme::secondary_btn_style(p)),
            button(text("Open Folder").size(12.0))
                .on_press(Message::OpenPath(self.download_dir.clone()))
                .padding(Padding::from([7, 12]))
                .style(theme::secondary_btn_style(p)),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let formats: Vec<String> = DOWNLOAD_FORMATS.iter().map(|s| s.to_string()).collect();
        let threads: Vec<String> = THREAD_OPTIONS.iter().map(|s| s.to_string()).collect();
        let input_bar = row![
            text_input(
                "Paste any public file, video, audio, or cloud share link...",
                &self.dl_url
            )
            .on_input(Message::DownloadUrlChanged)
            .on_submit(Message::StartDownload)
            .padding(Padding::from([10, 12]))
            .size(13.0)
            .width(Length::Fill)
            .style(theme::input_style(p)),
            pick_list(
                formats,
                Some(self.dl_format.clone()),
                Message::DownloadFormatChanged
            )
            .text_size(12.5)
            .padding(Padding::from([10, 10]))
            .width(142)
            .style(theme::pick_style(p))
            .menu_style(theme::menu_style(p)),
            pick_list(
                threads,
                Some(threads_to_label(self.dl_threads)),
                Message::DownloadThreadsChanged
            )
            .text_size(12.5)
            .padding(Padding::from([10, 10]))
            .width(86)
            .style(theme::pick_style(p))
            .menu_style(theme::menu_style(p)),
            button(text("Playlist").size(12.0))
                .on_press(Message::TogglePlaylist)
                .padding(Padding::from([10, 11]))
                .style(theme::filter_btn_style(p, self.dl_playlist)),
            button(text("Download").size(13.0))
                .on_press(Message::StartDownload)
                .padding(Padding::from([10, 16]))
                .style(theme::primary_btn_style(p)),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let filters = row![
            button(text(format!("All ({})", self.downloads.len())).size(12.0))
                .on_press(Message::SetDownloadFilter(DownloadFilter::All))
                .padding(Padding::from([5, 11]))
                .style(theme::filter_btn_style(
                    p,
                    self.dl_filter == DownloadFilter::All
                )),
            button(text(format!("Active ({})", active_count + queued_count)).size(12.0))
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
            button(text("Clear completed").size(12.0))
                .on_press(Message::ClearDoneDownloads)
                .padding(Padding::from([5, 10]))
                .style(theme::ghost_btn_style(p)),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        let mut content = Column::new().spacing(14).width(Length::Fill);
        content = content.push(header).push(input_bar);

        if let Some(notice) = self.view_tool_notice(p) {
            content = content.push(notice);
        }

        if let Some(err) = &self.dl_error {
            content = content.push(
                container(text(err.as_str()).size(12.0).color(p.error_fg))
                    .padding(Padding::from([8, 12]))
                    .width(Length::Fill)
                    .style(theme::error_box_style(p)),
            );
        }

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
                    text("Paste any public file URL, cloud share link, or video/audio link above to start.")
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
                    .style(theme::scroll_style(p)),
            );
        }

        content.into()
    }

    fn view_download_card<'a>(
        &'a self,
        item: &'a DownloadItem,
        p: theme::Palette,
    ) -> Element<'a, Message> {
        let mut actions = row![].spacing(6).align_y(Alignment::Center);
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
            "done" if !item.file_path.is_empty() => {
                actions = actions.push(
                    button(text("Open").size(12.0))
                        .on_press(Message::OpenPath(item.file_path.clone()))
                        .padding(Padding::from([5, 10]))
                        .style(theme::secondary_btn_style(p)),
                );
            }
            _ => {}
        }
        actions = actions.push(
            button(icons::close(12.0, p.muted))
                .on_press(Message::RemoveDownload(item.id.clone()))
                .padding(Padding::from([6, 8]))
                .style(theme::ghost_btn_style(p)),
        );

        let top = row![
            column![
                row![
                    text(item.title.as_str()).size(13.5).color(p.text),
                    container(text(item.engine.as_str()).size(10.5).color(p.muted))
                        .padding(Padding::from([1, 7]))
                        .style(theme::pill_style(p, false)),
                    text(item.format.as_str()).size(11.5).color(p.muted),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
                text(item.url.as_str()).size(11.5).color(p.muted),
            ]
            .spacing(3)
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
            "active" => format_speed(item.speed_bps),
            "queued" => "Queued".into(),
            "paused" => "Paused".into(),
            "done" => "Completed".into(),
            "error" => "Error".into(),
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
        let mut engine_row = row![text("Convert").size(20).color(p.text)]
            .spacing(8)
            .align_y(Alignment::Center);

        for eng in &self.engines {
            let dot = if eng.ready { "●" } else { "○" };
            let is_installing = self.installing_tool.as_deref() == Some(eng.name.as_str());
            if eng.ready || !eng.installable {
                engine_row = engine_row.push(
                    container(
                        text(format!("{} {}", dot, eng.display_name))
                            .size(11.0)
                            .color(if eng.ready { p.text } else { p.muted }),
                    )
                    .padding(Padding::from([3, 9]))
                    .style(theme::pill_style(p, eng.ready)),
                );
            } else {
                let label = if is_installing {
                    format!("Installing {}...", eng.display_name)
                } else {
                    format!("{} {} · Install", dot, eng.display_name)
                };
                engine_row = engine_row.push(
                    button(text(label).size(11.0))
                        .on_press_maybe(
                            self.installing_tool
                                .is_none()
                                .then(|| Message::InstallEngine(eng.name.clone())),
                        )
                        .padding(Padding::from([3, 9]))
                        .style(theme::secondary_btn_style(p)),
                );
            }
        }

        let header = row![
            engine_row,
            space::horizontal(),
            button(
                row![icons::refresh(12.0, p.text), text("Refresh").size(12.0)]
                    .spacing(5)
                    .align_y(Alignment::Center),
            )
            .on_press(Message::RefreshEngines)
            .padding(Padding::from([6, 11]))
            .style(theme::secondary_btn_style(p)),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let output_label = match &self.convert_output_dir {
            Some(dir) => format!("Output: {}", dir),
            None => "Output: Same as source".into(),
        };
        let mut output_bar = row![
            icons::folder(13.0, p.muted),
            text(output_label).size(12.0).color(p.muted).width(Length::Fill),
            button(text("Output Folder").size(12.0))
                .on_press(Message::PickConvertOutputDir)
                .padding(Padding::from([6, 11]))
                .style(theme::secondary_btn_style(p)),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        if let Some(dir) = &self.convert_output_dir {
            output_bar = output_bar
                .push(
                    button(text("Same as Source").size(12.0))
                        .on_press(Message::ResetConvertOutputDir)
                        .padding(Padding::from([6, 11]))
                        .style(theme::ghost_btn_style(p)),
                )
                .push(
                    button(text("Open").size(12.0))
                        .on_press(Message::OpenPath(dir.clone()))
                        .padding(Padding::from([6, 11]))
                        .style(theme::secondary_btn_style(p)),
                );
        }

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
                text("Documents (DOC/DOCX/PDF/PPTX/TXT), Audio, Video, Images, Data/Spreadsheets, Archives")
                    .size(12.0)
                    .color(p.muted),
                space::vertical().height(4),
                button(text("Choose Files").size(12.5))
                    .on_press(Message::PickConverterFiles)
                    .padding(Padding::from([8, 16]))
                    .style(theme::primary_btn_style(p)),
            ]
            .spacing(6)
            .align_x(Alignment::Center),
        )
        .padding(Padding::from([24, 20]))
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

        let mut content = Column::new().spacing(14).width(Length::Fill);
        content = content
            .push(header)
            .push(container(output_bar).padding(Padding::from([8, 12])).width(Length::Fill).style(theme::card_style(p)))
            .push(drop_zone);

        if let Some(notice) = self.view_tool_notice(p) {
            content = content.push(notice);
        }

        if let Some(err) = &self.conv_error {
            content = content.push(
                container(text(err.as_str()).size(12.0).color(p.error_fg))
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
                    .style(theme::scroll_style(p)),
            );
        }

        content.into()
    }

    fn view_converter_job<'a>(
        &'a self,
        job: &'a ConverterJob,
        p: theme::Palette,
    ) -> Element<'a, Message> {
        let id_for_pick = job.id.clone();
        let target_options: Vec<String> = job.targets.iter().map(|t| t.to_uppercase()).collect();
        let selected_target = Some(job.to_ext.to_uppercase());
        let engine_label = self.engine_display_name(&job.engine);

        let action_btn: Element<'_, Message> = match job.status.as_str() {
            "converting" => text("Converting...").size(12.0).color(p.muted).into(),
            "done" if !job.output_path.is_empty() => button(text("Open").size(12.0))
                .on_press(Message::OpenPath(job.output_path.clone()))
                .padding(Padding::from([6, 12]))
                .style(theme::secondary_btn_style(p))
                .into(),
            "error" => button(text("Retry").size(12.0))
                .on_press(Message::StartConvertJob(job.id.clone()))
                .padding(Padding::from([6, 12]))
                .style(theme::secondary_btn_style(p))
                .into(),
            _ if !job.engine_ready => button(text("Install Engine").size(12.0))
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

        let mut meta_row = row![text(format!(
            "{} · {}",
            format_bytes(job.size_bytes),
            job.category
        ))
        .size(11.5)
        .color(p.muted)]
        .spacing(8)
        .align_y(Alignment::Center);

        if job.status == "done" {
            if let Some(note) = &job.quality_note {
                meta_row = meta_row.push(
                    container(text(note.as_str()).size(10.5).color(p.text))
                        .padding(Padding::from([1, 7]))
                        .style(theme::pill_style(p, true)),
                );
            }
        }

        let main_row = row![
            column![text(job.name.as_str()).size(13.0).color(p.text), meta_row]
                .spacing(3)
                .width(Length::Fill),
            text("to").size(12.0).color(p.muted),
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
            .menu_style(theme::menu_style(p)),
            container(
                text(format!(
                    "{} {}",
                    if job.engine_ready { "●" } else { "○" },
                    engine_label
                ))
                .size(11.0)
                .color(if job.engine_ready { p.text } else { p.muted }),
            )
            .padding(Padding::from([3, 9]))
            .style(theme::pill_style(p, job.engine_ready)),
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
