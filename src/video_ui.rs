use crate::icons;
use crate::theme;
use crate::video_player::VideoPlayer;
use crate::video_timeline::{self, TimelineEvent};
use crate::video_viewer::{self, ActiveOverlayTool, ViewerEvent, ViewerOverlays};
use hustfy_lib::downloader;
use hustfy_lib::i18n::Lang;
use hustfy_lib::state::AppCore;
use hustfy_lib::video_tools::{
    self, BlurRegion, ImageOverlay, TextOverlay, TrimMode, VideoEditState, VideoResolution,
    VideoSource,
};
use iced::widget::image as iced_image;
use iced::widget::{
    button, checkbox, column, container, pick_list, progress_bar, row, slider, space, text,
    text_input, tooltip,
};
use iced::{Alignment, Background, Border, Color, Element, Length, Padding, Task};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoTool {
    Trim,
    Crop,
    Transform,
    Resolution,
    Volume,
    Speed,
    Loop,
    Stabilize,
    AddImage,
    AddText,
    RemoveLogo,
}

impl VideoTool {
    const ALL: &'static [VideoTool] = &[
        Self::Trim,
        Self::Crop,
        Self::Transform,
        Self::Resolution,
        Self::Volume,
        Self::Speed,
        Self::Loop,
        Self::Stabilize,
        Self::AddImage,
        Self::AddText,
        Self::RemoveLogo,
    ];

    fn label(self, lang: Lang) -> &'static str {
        match self {
            Self::Trim => lang.pick("Trim", "Cắt tỉa"),
            Self::Crop => lang.pick("Crop", "Cắt xén"),
            Self::Transform => lang.pick("Transform", "Xoay & Lật"),
            Self::Resolution => lang.pick("Resolution", "Độ phân giải"),
            Self::Volume => lang.pick("Volume", "Âm lượng"),
            Self::Speed => lang.pick("Speed", "Tốc độ"),
            Self::Loop => lang.pick("Loop", "Lặp lại"),
            Self::Stabilize => lang.pick("Stabilize", "Khử rung"),
            Self::AddImage => lang.pick("Image", "Thêm ảnh"),
            Self::AddText => lang.pick("Text", "Thêm chữ"),
            Self::RemoveLogo => lang.pick("Remove logo", "Che logo"),
        }
    }

    fn is_dirty(self, edit: &VideoEditState, src_dur: f64) -> bool {
        match self {
            Self::Trim => edit.has_trim(src_dur),
            Self::Crop => edit.has_crop(),
            Self::Transform => edit.has_rotate() || edit.has_flip(),
            Self::Resolution => edit.has_resolution(),
            Self::Volume => edit.has_volume(),
            Self::Speed => edit.has_speed(),
            Self::Loop => edit.has_loop(),
            Self::Stabilize => edit.has_stabilize(),
            Self::AddImage => edit.has_image(),
            Self::AddText => edit.has_text(),
            Self::RemoveLogo => edit.has_blur(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum VideoMessage {
    PickVideo,
    VideoPicked(Option<PathBuf>),
    SourceProbed {
        seq: u64,
        res: Result<VideoSource, String>,
    },
    FilmstripLoaded {
        path: PathBuf,
        thumbs: Vec<(iced_image::Handle, u32, u32)>,
    },
    FrameLoaded {
        seq: u64,
        handle: iced_image::Handle,
        w: u32,
        h: u32,
    },
    SelectTool(VideoTool),
    Timeline(TimelineEvent),
    Viewer(ViewerEvent),
    TogglePlay,
    Nudge(f64),
    SetInAtPlayhead,
    SetOutAtPlayhead,
    UndoEdit,
    RedoEdit,
    ResetEdits,
    CloseVideo,

    // Trim
    TrimInInput(String),
    TrimOutInput(String),
    ApplyTrimInputs,
    ToggleTrimMode,

    // Crop
    SetCropAspect(String),

    // Rotate & Flip
    Rotate(i32),
    FlipH,
    FlipV,

    // Resolution
    SetResolution(VideoResolution),

    // Volume & Speed
    VolumeChanged(f32),
    ToggleMute,
    SpeedChanged(f32),

    // Loop
    SetLoopCount(u8),

    // Stabilize
    ToggleStabilize(bool),
    StabilizeStrength(f32),

    // Image overlay
    PickOverlayImage,
    OverlayImagePicked(Option<PathBuf>),
    OverlayImageLoaded(Result<(PathBuf, iced_image::Handle, u32, u32), String>),
    OverlayOpacity(f32),
    RemoveOverlayImage,

    // Text overlay
    TextChanged(String),
    TextSize(f32),
    TextColor([u8; 3]),
    ClearText,

    // Blur / Remove logo
    SetBlurDelogo(bool),
    RemoveLastBlur,
    ClearBlurs,

    // Export format & save
    FormatPicked(String),
    SaveVideo,
    CancelExport,
    DismissNotice,
    ExportFinished {
        session: u64,
        res: Result<PathBuf, String>,
    },
    OpenFile(String),
    OpenPath(String),
    NoOp,
}

const MAX_UNDO: usize = 20;

pub struct VideoWorkspace {
    core: Arc<AppCore>,
    source: Option<VideoSource>,
    edit: VideoEditState,
    active_tool: VideoTool,
    crop_aspect: String,
    blur_is_delogo: bool,

    filmstrip: Vec<(iced_image::Handle, u32, u32)>,
    preview_handle: Option<iced_image::Handle>,
    preview_size: (u32, u32),
    overlay_img_handle: Option<(iced_image::Handle, u32, u32)>,
    overlay_img_path: Option<PathBuf>,

    playhead: f64,
    player: VideoPlayer,
    frame_seq: u64,
    frame_latest: Arc<AtomicU64>,
    probe_seq: u64,

    trim_in_str: String,
    trim_out_str: String,

    undo_stack: Vec<VideoEditState>,
    redo_stack: Vec<VideoEditState>,
    last_undo_tag: Option<&'static str>,
    trim_undo_saved: bool,
    crop_undo_saved: bool,

    exporting: bool,
    export_session: u64,
    export_cancel: Option<Arc<AtomicBool>>,
    export_pct: f32,
    export_stage: String,
    export_started_at: Option<std::time::Instant>,
    ffmpeg_ready_cached: bool,
    last_output: Option<PathBuf>,
    notice: Option<(String, bool)>,
    picking: bool,
    #[cfg(debug_assertions)]
    qa_pending: Option<(String, bool)>,
}

impl VideoWorkspace {
    pub fn new(core: Arc<AppCore>) -> Self {
        Self {
            core,
            source: None,
            edit: VideoEditState::default(),
            active_tool: VideoTool::Trim,
            crop_aspect: "Original".into(),
            blur_is_delogo: false,

            filmstrip: Vec::new(),
            preview_handle: None,
            preview_size: (0, 0),
            overlay_img_handle: None,
            overlay_img_path: None,

            playhead: 0.0,
            player: VideoPlayer::new(),
            frame_seq: 0,
            frame_latest: Arc::new(AtomicU64::new(0)),
            probe_seq: 0,

            trim_in_str: String::new(),
            trim_out_str: String::new(),

            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            last_undo_tag: None,
            trim_undo_saved: false,
            crop_undo_saved: false,

            exporting: false,
            export_session: 0,
            export_cancel: None,
            export_pct: 0.0,
            export_stage: String::new(),
            export_started_at: None,
            ffmpeg_ready_cached: video_tools::ffmpeg_ready(),
            last_output: None,
            notice: None,
            picking: false,
            #[cfg(debug_assertions)]
            qa_pending: None,
        }
    }

    pub fn is_playing(&self) -> bool {
        self.player.has_active_session()
    }

    pub fn is_busy(&self) -> bool {
        self.exporting
    }

    pub fn stop_playback(&mut self) {
        self.player.stop();
    }

    pub fn cancel_export(&mut self) {
        if let Some(flag) = &self.export_cancel {
            flag.store(true, Ordering::Release);
        }
    }

    pub fn refresh_ffmpeg_ready(&mut self) {
        self.ffmpeg_ready_cached = video_tools::ffmpeg_ready();
    }

    pub fn release_memory(&mut self) {
        self.stop_playback();
        self.frame_seq = self.frame_seq.wrapping_add(1);
        self.frame_latest.store(self.frame_seq, Ordering::Release);
    }

    pub fn on_playback_tick(&mut self) -> Task<VideoMessage> {
        let (frame_opt, ended_t) = self.player.poll_frame();
        if let Some(fr) = frame_opt {
            self.playhead = fr.timeline_pos;
            self.preview_size = (fr.width, fr.height);
            self.preview_handle = Some(iced_image::Handle::from_rgba(fr.width, fr.height, fr.rgba));
        }
        if let Some(end_t) = ended_t {
            if let Some(ref src) = self.source {
                // In CutOut mode, auto-skip the cut range seamlessly during playback.
                if self.edit.trim_mode == TrimMode::CutOut
                    && (end_t - self.edit.trim_in).abs() <= 0.1
                    && src.duration - self.edit.trim_out > 0.1
                {
                    let jump_t = self.edit.trim_out;
                    self.playhead = jump_t;
                    let apply_crop = self.active_tool != VideoTool::Crop;
                    let _ = self.player.start(src, &self.edit, jump_t, apply_crop);
                    return Task::none();
                }
                self.playhead = end_t.min(src.duration);
                return self.schedule_frame_decode(0);
            }
        }
        Task::none()
    }

    pub fn on_export_progress(&mut self, session: u64, pct: f32, stage: String) {
        if self.exporting && session == self.export_session {
            self.export_pct = pct.clamp(0.0, 100.0);
            self.export_stage = stage;
        }
    }

    #[cfg(debug_assertions)]
    pub fn qa_configure(&mut self, tool: &str, demo: bool) {
        self.qa_pending = Some((tool.to_ascii_lowercase(), demo));
    }

    #[cfg(debug_assertions)]
    fn apply_qa_pending(&mut self) {
        let Some((tool, demo)) = self.qa_pending.take() else {
            return;
        };
        let dur = self.source.as_ref().map(|s| s.duration).unwrap_or(10.0);
        match tool.as_str() {
            "crop" => {
                self.active_tool = VideoTool::Crop;
                if demo {
                    self.edit.crop = Some([0.12, 0.12, 0.76, 0.76]);
                    self.crop_aspect = "Custom".into();
                }
            }
            "rotate" | "transform" => {
                self.active_tool = VideoTool::Transform;
            }
            "cutout" => {
                self.active_tool = VideoTool::Trim;
                self.edit.trim_mode = TrimMode::CutOut;
                if demo {
                    self.edit.trim_in = (dur * 0.25).max(0.5);
                    self.edit.trim_out = (dur * 0.65).min(dur - 0.5);
                    self.playhead = dur * 0.20;
                    self.sync_inputs();
                }
            }
            "text" => {
                self.active_tool = VideoTool::AddText;
                if demo {
                    self.edit.text_overlay = Some(TextOverlay {
                        text: "Xin chào Hustfy!".into(),
                        x: 0.5,
                        y: 0.80,
                        font_size: 46.0,
                        color: [250, 204, 21],
                    });
                }
            }
            "blur" => {
                self.active_tool = VideoTool::RemoveLogo;
                if demo {
                    self.edit.blurs.push(BlurRegion {
                        x: 0.15,
                        y: 0.1,
                        w: 0.35,
                        h: 0.12,
                        delogo: true,
                    });
                }
            }
            "resolution" => {
                self.active_tool = VideoTool::Resolution;
                if demo {
                    self.edit.resolution = VideoResolution::P1440;
                }
            }
            "settings" => {
                self.active_tool = VideoTool::Trim;
                if demo {
                    if let Some(ref src) = self.source {
                        self.last_output = Some(src.path.clone());
                        self.notice = Some((src.name.clone(), false));
                    }
                }
            }
            _ => {
                self.active_tool = VideoTool::Trim;
                if demo {
                    self.edit.trim_in = (dur * 0.15).max(0.5);
                    self.edit.trim_out = (dur * 0.85).min(dur - 0.5);
                    self.playhead = dur * 0.45;
                    self.sync_inputs();
                }
            }
        }
    }

    pub fn open_with_files(&mut self, paths: Vec<PathBuf>) -> Task<VideoMessage> {
        let Some(p) = paths
            .into_iter()
            .find(|p| p.is_file() && video_tools::is_video_path(p))
        else {
            return Task::none();
        };
        self.update(VideoMessage::VideoPicked(Some(p)))
    }

    pub fn handle_dropped_paths(&mut self, paths: Vec<PathBuf>) -> Task<VideoMessage> {
        if let Some(img) = paths
            .iter()
            .find(|p| p.is_file() && video_tools::is_image_path(p))
        {
            if self.source.is_some() {
                self.active_tool = VideoTool::AddImage;
                return self.update(VideoMessage::OverlayImagePicked(Some(img.clone())));
            }
        }
        self.open_with_files(paths)
    }

    pub fn shortcut_toggle_play(&mut self) -> Task<VideoMessage> {
        if self.source.is_none() || self.exporting {
            return Task::none();
        }
        self.update(VideoMessage::TogglePlay)
    }

    pub fn shortcut_nudge(&mut self, delta: f64) -> Task<VideoMessage> {
        if self.source.is_none() || self.exporting {
            return Task::none();
        }
        self.update(VideoMessage::Nudge(delta))
    }

    pub fn shortcut_set_in(&mut self) -> Task<VideoMessage> {
        if self.source.is_none() || self.exporting {
            return Task::none();
        }
        self.update(VideoMessage::SetInAtPlayhead)
    }

    pub fn shortcut_set_out(&mut self) -> Task<VideoMessage> {
        if self.source.is_none() || self.exporting {
            return Task::none();
        }
        self.update(VideoMessage::SetOutAtPlayhead)
    }

    pub fn shortcut_save(&mut self) -> Task<VideoMessage> {
        if self.source.is_none() || self.exporting {
            return Task::none();
        }
        self.update(VideoMessage::SaveVideo)
    }

    pub fn shortcut_undo(&mut self) -> Task<VideoMessage> {
        if self.exporting {
            return Task::none();
        }
        let Some(prev) = self.undo_stack.pop() else {
            return Task::none();
        };
        self.redo_stack.push(self.edit.clone());
        self.stop_playback();
        self.edit = prev;
        self.restore_after_history();
        self.schedule_frame_decode(0)
    }

    pub fn shortcut_redo(&mut self) -> Task<VideoMessage> {
        if self.exporting {
            return Task::none();
        }
        let Some(next) = self.redo_stack.pop() else {
            return Task::none();
        };
        self.undo_stack.push(self.edit.clone());
        self.stop_playback();
        self.edit = next;
        self.restore_after_history();
        self.schedule_frame_decode(0)
    }

    fn restore_after_history(&mut self) {
        if self.edit.crop.is_none() {
            self.crop_aspect = "Original".into();
        } else if self.crop_aspect == "Original" {
            self.crop_aspect = "Custom".into();
        }
        // Reload overlay image handle so Undo/Redo never leaves a stale or invisible logo!
        if let Some(ref ov) = self.edit.image_overlay {
            let needs_reload = self.overlay_img_handle.is_none()
                || self.overlay_img_path.as_ref() != Some(&ov.path);
            if needs_reload {
                if ov.path.is_file() {
                    if let Ok(im) = image::open(&ov.path) {
                        let scaled = if im.width().max(im.height()) > 1024 {
                            im.thumbnail(1024, 1024)
                        } else {
                            im
                        };
                        let rgba = scaled.to_rgba8();
                        let (w, h) = rgba.dimensions();
                        self.overlay_img_handle =
                            Some((iced_image::Handle::from_rgba(w, h, rgba.into_raw()), w, h));
                        self.overlay_img_path = Some(ov.path.clone());
                    }
                } else {
                    self.overlay_img_handle = None;
                    self.overlay_img_path = None;
                }
            }
        } else {
            self.overlay_img_handle = None;
            self.overlay_img_path = None;
        }
        self.sync_inputs();
    }

    fn commit_trim_inputs_inline(&mut self) {
        let Some(dur) = self.source.as_ref().map(|s| s.duration) else {
            return;
        };
        let mut next_in = self.edit.trim_in;
        let mut next_out = self.edit.trim_out;
        if let Some(v) = video_tools::parse_timecode(&self.trim_in_str) {
            next_in = v.clamp(0.0, (dur - 0.1).max(0.0));
            if next_out <= next_in + 0.05 {
                next_out = (next_in + 0.1).min(dur);
            }
        }
        if let Some(v) = video_tools::parse_timecode(&self.trim_out_str) {
            next_out = v.clamp((next_in + 0.1).min(dur), dur);
        }
        if (next_in - self.edit.trim_in).abs() > 1e-4
            || (next_out - self.edit.trim_out).abs() > 1e-4
        {
            self.push_undo();
            self.edit.trim_in = next_in;
            self.edit.trim_out = next_out;
        }
        self.sync_inputs();
    }

    fn output_dir(&self) -> PathBuf {
        PathBuf::from(
            hustfy_lib::state::lock_unpoison(&self.core.config)
                .download_dir
                .clone(),
        )
    }

    fn push_undo(&mut self) {
        self.last_undo_tag = None;
        self.redo_stack.clear();
        self.undo_stack.push(self.edit.clone());
        if self.undo_stack.len() > MAX_UNDO {
            self.undo_stack.remove(0);
        }
    }

    fn push_undo_coalesced(&mut self, tag: &'static str) {
        if self.last_undo_tag != Some(tag) {
            self.push_undo();
            self.last_undo_tag = Some(tag);
        }
    }

    fn sync_inputs(&mut self) {
        self.trim_in_str = video_tools::format_timecode(self.edit.trim_in);
        self.trim_out_str = video_tools::format_timecode(self.edit.trim_out);
    }

    fn schedule_frame_decode(&mut self, debounce_ms: u64) -> Task<VideoMessage> {
        let Some(src) = self.source.clone() else {
            return Task::none();
        };
        self.frame_seq = self.frame_seq.wrapping_add(1);
        self.frame_latest.store(self.frame_seq, Ordering::Release);
        let seq = self.frame_seq;
        let latest = Arc::clone(&self.frame_latest);
        let edit = self.edit.clone();
        let ts = self.playhead.clamp(0.0, (src.duration - 0.04).max(0.0));
        let apply_crop = self.active_tool != VideoTool::Crop;
        Task::perform(
            async move {
                if debounce_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(debounce_ms)).await;
                }
                if latest.load(Ordering::Acquire) != seq {
                    return None;
                }
                let res = tokio::task::spawn_blocking(move || {
                    if latest.load(Ordering::Acquire) != seq {
                        return None;
                    }
                    video_tools::extract_frame_rgba(&src, &edit, ts, apply_crop, 960).ok()
                })
                .await
                .ok()
                .flatten()?;
                Some((seq, res))
            },
            |opt| match opt {
                Some((seq, (rgba, w, h))) => VideoMessage::FrameLoaded {
                    seq,
                    handle: iced_image::Handle::from_rgba(w, h, rgba),
                    w,
                    h,
                },
                None => VideoMessage::NoOp,
            },
        )
    }

    pub fn update(&mut self, msg: VideoMessage) -> Task<VideoMessage> {
        // Lock all mutating/playback/drop interactions while an export is running,
        // while allowing in-flight async completions so UI state never gets stuck.
        if self.exporting
            && !matches!(
                msg,
                VideoMessage::CancelExport
                    | VideoMessage::ExportFinished { .. }
                    | VideoMessage::FilmstripLoaded { .. }
                    | VideoMessage::FrameLoaded { .. }
                    | VideoMessage::SourceProbed { .. }
                    | VideoMessage::VideoPicked(_)
                    | VideoMessage::OverlayImagePicked(_)
                    | VideoMessage::OverlayImageLoaded(_)
                    | VideoMessage::OpenFile(_)
                    | VideoMessage::OpenPath(_)
                    | VideoMessage::DismissNotice
                    | VideoMessage::NoOp
            )
        {
            return Task::none();
        }
        match msg {
            VideoMessage::PickVideo => {
                if self.picking {
                    return Task::none();
                }
                self.picking = true;
                Task::perform(
                    async move {
                        let res = rfd::AsyncFileDialog::new()
                            .add_filter("Video", video_tools::VIDEO_EXTENSIONS)
                            .pick_file()
                            .await;
                        res.map(|h| h.path().to_path_buf())
                    },
                    VideoMessage::VideoPicked,
                )
            }
            VideoMessage::VideoPicked(opt) => {
                self.picking = false;
                let Some(path) = opt else {
                    return Task::none();
                };
                self.notice = None;
                self.probe_seq = self.probe_seq.wrapping_add(1);
                let seq = self.probe_seq;
                Task::perform(
                    async move {
                        let res =
                            tokio::task::spawn_blocking(move || video_tools::probe_video(&path))
                                .await
                                .unwrap_or_else(|e| Err(e.to_string()));
                        (seq, res)
                    },
                    |(seq, res)| VideoMessage::SourceProbed { seq, res },
                )
            }
            VideoMessage::SourceProbed { seq, res } => {
                if seq != self.probe_seq {
                    return Task::none();
                }
                match res {
                    Ok(src) => {
                        self.stop_playback();
                        self.edit = VideoEditState::new_for_source(&src);
                        self.active_tool = VideoTool::Trim;
                        self.crop_aspect = "Original".into();
                        self.filmstrip.clear();
                        self.preview_handle = None;
                        self.overlay_img_handle = None;
                        self.overlay_img_path = None;
                        self.undo_stack.clear();
                        self.redo_stack.clear();
                        self.trim_undo_saved = false;
                        self.crop_undo_saved = false;
                        self.last_output = None;
                        self.notice = None;
                        self.playhead = 0.0;
                        self.sync_inputs();
                        let p = src.path.clone();
                        let d = src.duration;
                        let p_ret = p.clone();
                        self.source = Some(src);
                        #[cfg(debug_assertions)]
                        self.apply_qa_pending();
                        let strip_task = Task::perform(
                            async move {
                                let raw = tokio::task::spawn_blocking(move || {
                                    video_tools::extract_filmstrip(&p, d, 16).unwrap_or_default()
                                })
                                .await
                                .unwrap_or_default();
                                let thumbs = raw
                                    .into_iter()
                                    .map(|(rgba, w, h)| {
                                        (iced_image::Handle::from_rgba(w, h, rgba), w, h)
                                    })
                                    .collect();
                                (p_ret, thumbs)
                            },
                            |(path, thumbs)| VideoMessage::FilmstripLoaded { path, thumbs },
                        );
                        Task::batch([self.schedule_frame_decode(0), strip_task])
                    }
                    Err(e) => {
                        self.notice = Some((e, true));
                        Task::none()
                    }
                }
            }
            VideoMessage::FilmstripLoaded { path, thumbs } => {
                if self.source.as_ref().is_some_and(|s| s.path == path) {
                    self.filmstrip = thumbs;
                }
                Task::none()
            }
            VideoMessage::FrameLoaded { seq, handle, w, h } => {
                if seq == self.frame_seq && !self.player.is_playing() {
                    self.preview_handle = Some(handle);
                    self.preview_size = (w, h);
                }
                Task::none()
            }
            VideoMessage::SelectTool(tool) => {
                let prev = self.active_tool;
                self.active_tool = tool;
                // Do not pre-set edit.crop here so uncropped videos don't show a false dirty dot.
                if (prev == VideoTool::Crop) != (tool == VideoTool::Crop) {
                    self.stop_playback();
                    return self.schedule_frame_decode(0);
                }
                Task::none()
            }
            VideoMessage::Timeline(ev) => match ev {
                TimelineEvent::Seek(t) => {
                    self.stop_playback();
                    let dur = self.source.as_ref().map(|s| s.duration).unwrap_or(0.0);
                    self.playhead = t.clamp(0.0, dur);
                    self.schedule_frame_decode(35)
                }
                TimelineEvent::TrimInChanged(t) => {
                    self.stop_playback();
                    if !self.trim_undo_saved {
                        self.push_undo();
                        self.trim_undo_saved = true;
                    }
                    self.edit.trim_in = t;
                    self.playhead = t;
                    self.trim_in_str = video_tools::format_timecode(t);
                    self.schedule_frame_decode(45)
                }
                TimelineEvent::TrimOutChanged(t) => {
                    self.stop_playback();
                    if !self.trim_undo_saved {
                        self.push_undo();
                        self.trim_undo_saved = true;
                    }
                    self.edit.trim_out = t;
                    self.playhead = t;
                    self.trim_out_str = video_tools::format_timecode(t);
                    self.schedule_frame_decode(45)
                }
                TimelineEvent::TrimCommit => {
                    self.trim_undo_saved = false;
                    self.schedule_frame_decode(0)
                }
            },
            VideoMessage::Viewer(ev) => match ev {
                ViewerEvent::TogglePlay => {
                    self.update(VideoMessage::TogglePlay)
                }
                ViewerEvent::CropChanged(rect) if self.active_tool == VideoTool::Crop => {
                    if !self.crop_undo_saved {
                        self.push_undo();
                        self.crop_undo_saved = true;
                    }
                    let is_full = rect[0] < 0.005
                        && rect[1] < 0.005
                        && rect[2] > 0.99
                        && rect[3] > 0.99;
                    if is_full {
                        self.edit.crop = None;
                        self.crop_aspect = "Original".into();
                    } else {
                        self.edit.crop = Some(rect);
                        if self.crop_aspect == "Original" {
                            self.crop_aspect = "Custom".into();
                        }
                    }
                    Task::none()
                }
                ViewerEvent::CropCommit => {
                    self.crop_undo_saved = false;
                    Task::none()
                }
                ViewerEvent::ImageOverlayChanged(rect) => {
                    if let Some(ref mut ov) = self.edit.image_overlay {
                        ov.x = rect[0];
                        ov.y = rect[1];
                        ov.w = rect[2];
                        ov.h = rect[3];
                    }
                    Task::none()
                }
                ViewerEvent::TextPosChanged(pos) => {
                    if let Some(ref mut tx) = self.edit.text_overlay {
                        tx.x = pos[0];
                        tx.y = pos[1];
                    }
                    Task::none()
                }
                ViewerEvent::BlurBoxAdded(rect) if self.active_tool == VideoTool::RemoveLogo => {
                    self.push_undo();
                    self.edit.blurs.push(BlurRegion {
                        x: rect[0],
                        y: rect[1],
                        w: rect[2],
                        h: rect[3],
                        delogo: self.blur_is_delogo,
                    });
                    Task::none()
                }
                _ => Task::none(),
            },
            VideoMessage::TogglePlay => {
                self.commit_trim_inputs_inline();
                let Some(ref src) = self.source else {
                    return Task::none();
                };
                if self.player.is_playing() {
                    self.stop_playback();
                    return self.schedule_frame_decode(0);
                }
                let start_t = match self.edit.trim_mode {
                    TrimMode::Keep => {
                        if self.playhead < self.edit.trim_in || self.playhead >= self.edit.trim_out - 0.12 {
                            self.edit.trim_in
                        } else {
                            self.playhead
                        }
                    }
                    TrimMode::CutOut => {
                        if self.playhead >= src.duration - 0.12 {
                            0.0
                        } else if self.playhead >= self.edit.trim_in && self.playhead < self.edit.trim_out {
                            self.edit.trim_out
                        } else {
                            self.playhead
                        }
                    }
                };
                self.playhead = start_t;
                let apply_crop = self.active_tool != VideoTool::Crop;
                if let Err(e) = self.player.start(src, &self.edit, start_t, apply_crop) {
                    self.notice = Some((e, true));
                } else {
                    self.notice = None;
                }
                Task::none()
            }
            VideoMessage::Nudge(delta) => {
                let Some(dur) = self.source.as_ref().map(|s| s.duration) else {
                    return Task::none();
                };
                self.stop_playback();
                self.playhead = (self.playhead + delta).clamp(0.0, dur);
                self.schedule_frame_decode(25)
            }
            VideoMessage::SetInAtPlayhead => {
                let Some(dur) = self.source.as_ref().map(|s| s.duration) else {
                    return Task::none();
                };
                self.push_undo();
                let v = self.playhead.clamp(0.0, (dur - 0.1).max(0.0));
                self.edit.trim_in = v;
                if self.edit.trim_out <= v + 0.05 {
                    self.edit.trim_out = (v + 0.1).min(dur);
                }
                self.sync_inputs();
                Task::none()
            }
            VideoMessage::SetOutAtPlayhead => {
                let Some(dur) = self.source.as_ref().map(|s| s.duration) else {
                    return Task::none();
                };
                self.push_undo();
                let v = self.playhead.clamp(0.1_f64.min(dur), dur);
                self.edit.trim_out = v;
                if self.edit.trim_in >= v - 0.05 {
                    self.edit.trim_in = (v - 0.1).max(0.0);
                }
                self.sync_inputs();
                Task::none()
            }
            VideoMessage::UndoEdit => self.shortcut_undo(),
            VideoMessage::RedoEdit => self.shortcut_redo(),
            VideoMessage::ResetEdits => {
                let Some(src) = self.source.clone() else {
                    return Task::none();
                };
                self.stop_playback();
                self.push_undo();
                self.edit.reset(&src);
                self.crop_aspect = "Original".into();
                self.overlay_img_handle = None;
                self.playhead = 0.0;
                self.sync_inputs();
                self.notice = None;
                self.schedule_frame_decode(0)
            }
            VideoMessage::CloseVideo => {
                if self.exporting {
                    return Task::none();
                }
                self.stop_playback();
                self.source = None;
                self.filmstrip.clear();
                self.preview_handle = None;
                self.overlay_img_handle = None;
                self.overlay_img_path = None;
                self.undo_stack.clear();
                self.redo_stack.clear();
                self.trim_undo_saved = false;
                self.crop_undo_saved = false;
                self.last_output = None;
                self.notice = None;
                Task::none()
            }
            VideoMessage::TrimInInput(s) => {
                self.trim_in_str = s;
                Task::none()
            }
            VideoMessage::TrimOutInput(s) => {
                self.trim_out_str = s;
                Task::none()
            }
            VideoMessage::ApplyTrimInputs => {
                let Some(ref src) = self.source else {
                    return Task::none();
                };
                let dur = src.duration;
                let a = video_tools::parse_timecode(&self.trim_in_str).unwrap_or(self.edit.trim_in);
                let b = video_tools::parse_timecode(&self.trim_out_str).unwrap_or(self.edit.trim_out);
                self.stop_playback();
                self.push_undo();
                self.edit.trim_in = a.clamp(0.0, (dur - 0.1).max(0.0));
                self.edit.trim_out = b.clamp((self.edit.trim_in + 0.1).min(dur), dur);
                self.playhead = self.playhead.clamp(0.0, dur);
                self.sync_inputs();
                self.schedule_frame_decode(0)
            }
            VideoMessage::ToggleTrimMode => {
                self.stop_playback();
                self.push_undo();
                self.edit.trim_mode = match self.edit.trim_mode {
                    TrimMode::Keep => TrimMode::CutOut,
                    TrimMode::CutOut => TrimMode::Keep,
                };
                Task::none()
            }
            VideoMessage::SetCropAspect(label) => {
                self.crop_aspect = label.clone();
                let Some((sw, sh)) = self.source.as_ref().map(|s| (s.width, s.height)) else {
                    return Task::none();
                };
                self.push_undo();
                let (iw, ih) = video_tools::oriented_dims(sw, sh, self.edit.rotate_deg);
                match label.as_str() {
                    "Original" => {
                        self.edit.crop = None;
                    }
                    "Custom" => {
                        if self.edit.crop.is_none() {
                            self.edit.crop = Some([0.08, 0.08, 0.84, 0.84]);
                        }
                    }
                    _ => {
                        if let Some(ratio) = aspect_from_label(&label) {
                            let cur = self.edit.crop.unwrap_or([0.05, 0.05, 0.9, 0.9]);
                            self.edit.crop =
                                Some(video_viewer::snap_crop_to_aspect(cur, ratio, iw, ih));
                        }
                    }
                }
                Task::none()
            }
            VideoMessage::Rotate(deg) => {
                self.stop_playback();
                self.push_undo();
                self.edit.rotate_deg = ((self.edit.rotate_deg as i32 + deg).rem_euclid(360)) as u16;
                self.edit.crop = None;
                self.crop_aspect = "Original".into();
                self.edit.blurs.clear();
                self.schedule_frame_decode(0)
            }
            VideoMessage::FlipH => {
                self.stop_playback();
                self.push_undo();
                self.edit.flip_h = !self.edit.flip_h;
                self.schedule_frame_decode(0)
            }
            VideoMessage::FlipV => {
                self.stop_playback();
                self.push_undo();
                self.edit.flip_v = !self.edit.flip_v;
                self.schedule_frame_decode(0)
            }
            VideoMessage::SetResolution(res) => {
                self.push_undo();
                self.edit.resolution = res;
                Task::none()
            }
            VideoMessage::VolumeChanged(v) => {
                self.stop_playback();
                self.push_undo_coalesced("volume");
                self.edit.volume = v.clamp(0.0, 2.0);
                if self.edit.volume > 0.005 {
                    self.edit.muted = false;
                }
                Task::none()
            }
            VideoMessage::ToggleMute => {
                self.stop_playback();
                self.push_undo();
                self.edit.muted = !self.edit.muted;
                Task::none()
            }
            VideoMessage::SpeedChanged(v) => {
                self.stop_playback();
                self.push_undo_coalesced("speed");
                self.edit.speed = v.clamp(0.25, 4.0);
                Task::none()
            }
            VideoMessage::SetLoopCount(n) => {
                self.push_undo();
                self.edit.loop_count = n.clamp(1, 10);
                Task::none()
            }
            VideoMessage::ToggleStabilize(v) => {
                self.push_undo();
                self.edit.stabilize = v;
                Task::none()
            }
            VideoMessage::StabilizeStrength(v) => {
                self.push_undo_coalesced("stabilize");
                self.edit.stabilize_strength = v.clamp(0.1, 1.0);
                Task::none()
            }
            VideoMessage::PickOverlayImage => {
                if self.picking {
                    return Task::none();
                }
                self.picking = true;
                Task::perform(
                    async move {
                        let res = rfd::AsyncFileDialog::new()
                            .add_filter("Image", video_tools::IMAGE_EXTENSIONS)
                            .pick_file()
                            .await;
                        res.map(|h| h.path().to_path_buf())
                    },
                    VideoMessage::OverlayImagePicked,
                )
            }
            VideoMessage::OverlayImagePicked(opt) => {
                self.picking = false;
                let Some(path) = opt else {
                    return Task::none();
                };
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let loaded = image::open(&path)
                                .map_err(|e| format!("Failed to load image: {}", e))?;
                            let max_side = 1024u32;
                            let scaled = if loaded.width() > max_side || loaded.height() > max_side {
                                loaded.resize(max_side, max_side, image::imageops::FilterType::Triangle)
                            } else {
                                loaded
                            };
                            let img = scaled.to_rgba8();
                            let (w, h) = img.dimensions();
                            let handle = iced_image::Handle::from_rgba(w, h, img.into_raw());
                            Ok((path, handle, w, h))
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()))
                    },
                    VideoMessage::OverlayImageLoaded,
                )
            }
            VideoMessage::OverlayImageLoaded(res) => match res {
                Ok((path, handle, iw, ih)) => {
                    self.push_undo();
                    let (vw, vh) = self
                        .source
                        .as_ref()
                        .map(|s| self.edit.output_dims(s))
                        .unwrap_or((16, 9));
                    let w_norm = 0.28_f32;
                    let aspect = (iw as f32 / ih.max(1) as f32) / (vw as f32 / vh.max(1) as f32);
                    let h_norm = (w_norm / aspect.max(0.1)).clamp(0.08, 0.7);
                    self.edit.image_overlay = Some(ImageOverlay {
                        path: path.clone(),
                        x: 0.06,
                        y: 0.06,
                        w: w_norm,
                        h: h_norm,
                        opacity: 1.0,
                    });
                    self.overlay_img_handle = Some((handle, iw, ih));
                    self.overlay_img_path = Some(path);
                    self.active_tool = VideoTool::AddImage;
                    Task::none()
                }
                Err(e) => {
                    self.notice = Some((e, true));
                    Task::none()
                }
            },
            VideoMessage::OverlayOpacity(v) => {
                if self.edit.image_overlay.is_some() {
                    self.push_undo_coalesced("overlay_opacity");
                    if let Some(ref mut ov) = self.edit.image_overlay {
                        ov.opacity = v.clamp(0.05, 1.0);
                    }
                }
                Task::none()
            }
            VideoMessage::RemoveOverlayImage => {
                self.push_undo();
                self.edit.image_overlay = None;
                self.overlay_img_handle = None;
                Task::none()
            }
            VideoMessage::TextChanged(s) => {
                self.push_undo_coalesced("text");
                let mut tx = self.edit.text_overlay.clone().unwrap_or(TextOverlay {
                    text: String::new(),
                    x: 0.5,
                    y: 0.85,
                    font_size: 38.0,
                    color: [255, 255, 255],
                });
                tx.text = s;
                self.edit.text_overlay = Some(tx);
                Task::none()
            }
            VideoMessage::TextSize(sz) => {
                self.push_undo();
                if let Some(ref mut tx) = self.edit.text_overlay {
                    tx.font_size = sz.clamp(16.0, 120.0);
                } else {
                    self.edit.text_overlay = Some(TextOverlay {
                        text: String::new(),
                        x: 0.5,
                        y: 0.85,
                        font_size: sz.clamp(16.0, 120.0),
                        color: [255, 255, 255],
                    });
                }
                Task::none()
            }
            VideoMessage::TextColor(c) => {
                self.push_undo();
                if let Some(ref mut tx) = self.edit.text_overlay {
                    tx.color = c;
                } else {
                    self.edit.text_overlay = Some(TextOverlay {
                        text: String::new(),
                        x: 0.5,
                        y: 0.85,
                        font_size: 38.0,
                        color: c,
                    });
                }
                Task::none()
            }
            VideoMessage::ClearText => {
                self.push_undo();
                self.edit.text_overlay = None;
                Task::none()
            }
            VideoMessage::SetBlurDelogo(delogo) => {
                self.blur_is_delogo = delogo;
                if let Some(last) = self.edit.blurs.last_mut() {
                    if last.delogo != delogo {
                        let was_delogo = last.delogo;
                        let _ = was_delogo;
                        self.push_undo();
                        if let Some(b) = self.edit.blurs.last_mut() {
                            b.delogo = delogo;
                        }
                    }
                }
                Task::none()
            }
            VideoMessage::RemoveLastBlur => {
                if !self.edit.blurs.is_empty() {
                    self.push_undo();
                    self.edit.blurs.pop();
                }
                Task::none()
            }
            VideoMessage::ClearBlurs => {
                self.push_undo();
                self.edit.blurs.clear();
                Task::none()
            }
            VideoMessage::DismissNotice => {
                self.notice = None;
                Task::none()
            }
            VideoMessage::FormatPicked(fmt) => {
                self.edit.format = fmt.to_ascii_lowercase();
                Task::none()
            }
            VideoMessage::SaveVideo => {
                if self.exporting {
                    return Task::none();
                }
                self.commit_trim_inputs_inline();
                let Some(src) = self.source.clone() else {
                    return Task::none();
                };
                self.stop_playback();
                self.exporting = true;
                self.export_session = self.export_session.wrapping_add(1);
                let session = self.export_session;
                self.export_pct = 0.0;
                self.export_stage = "Starting…".into();
                self.export_started_at = Some(std::time::Instant::now());
                self.notice = None;
                let cancel = Arc::new(AtomicBool::new(false));
                self.export_cancel = Some(Arc::clone(&cancel));
                let core = Arc::clone(&self.core);
                let edit = self.edit.clone();
                let out_dir = self.output_dir();
                Task::perform(
                    async move {
                        let res = tokio::task::spawn_blocking(move || {
                            video_tools::export_video(&core, session, &src, &edit, &out_dir, &cancel)
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        (session, res)
                    },
                    |(session, res)| VideoMessage::ExportFinished { session, res },
                )
            }
            VideoMessage::CancelExport => {
                self.cancel_export();
                self.export_stage = "Cancelling…".into();
                Task::none()
            }
            VideoMessage::ExportFinished { session, res } => {
                if session != self.export_session {
                    return Task::none();
                }
                self.exporting = false;
                self.export_cancel = None;
                self.export_pct = 0.0;
                self.export_stage.clear();
                match res {
                    Ok(p) => {
                        self.last_output = Some(p.clone());
                        self.notice = Some((
                            p.file_name().unwrap_or_default().to_string_lossy().to_string(),
                            false,
                        ));
                    }
                    Err(e) if e == "Cancelled" => {}
                    Err(e) => self.notice = Some((e, true)),
                }
                Task::none()
            }
            VideoMessage::OpenFile(p) => {
                if let Err(e) = downloader::open_file_default(&p) {
                    self.notice = Some((e, true));
                }
                Task::none()
            }
            VideoMessage::OpenPath(p) => {
                if let Err(e) = downloader::open_path_in_explorer(&p) {
                    self.notice = Some((e, true));
                }
                Task::none()
            }
            VideoMessage::NoOp => Task::none(),
        }
    }

    pub fn view(
        &self,
        p: theme::Palette,
        dark: bool,
        drag_hover: bool,
        lang: Lang,
    ) -> Element<'_, VideoMessage> {
        let Some(ref src) = self.source else {
            let ready = self.ffmpeg_ready_cached;
            let mut drop_col = column![
                icons::video(30.0, p.muted),
                text(lang.pick(
                    "Drop a video here to edit",
                    "Kéo thả video vào đây để chỉnh sửa",
                ))
                .size(14.5)
                .color(p.text),
                text(lang.pick(
                    "Trim · Crop · Rotate · Flip · Resolution · Volume · Speed · Loop · Stabilize · Image · Text · Remove logo",
                    "Cắt tỉa · Cắt xén · Xoay · Lật · Độ phân giải · Âm lượng · Tốc độ · Lặp · Khử rung · Ảnh · Chữ · Che logo",
                ))
                .size(11.5)
                .color(p.muted),
                space::vertical().height(6),
                button(text(lang.pick("Choose Video", "Chọn video")).size(12.5))
                    .on_press_maybe(ready.then_some(VideoMessage::PickVideo))
                    .padding(Padding::from([8, 18]))
                    .style(theme::primary_btn_style(p)),
            ]
            .spacing(8)
            .align_x(Alignment::Center);
            if !ready {
                drop_col = drop_col.push(
                    text(lang.pick(
                        "FFmpeg is required. Install it in Settings → Updates.",
                        "Cần cài FFmpeg tại Cài đặt → Cập nhật.",
                    ))
                    .size(11.5)
                    .color(p.error_fg),
                );
            }
            if let Some((ref msg, true)) = self.notice {
                drop_col = drop_col.push(text(msg.as_str()).size(11.5).color(p.error_fg));
            }
            return container(drop_col)
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .style(theme::dropzone_style(p, drag_hover))
                .into();
        };

        // 1. Top 12-tool bar + Reset + Close (matches online-video-cutter.com)
        let mut tool_row = row![].spacing(3).align_y(Alignment::Center);
        for &tool in VideoTool::ALL {
            let active = self.active_tool == tool;
            let dirty = tool.is_dirty(&self.edit, src.duration);
            let fg = if active { p.primary_fg } else { p.text };
            let ic = tool_icon(tool, 14.5, fg);
            let mut btn_content = row![ic].spacing(5).align_y(Alignment::Center);
            if active {
                btn_content = btn_content.push(text(tool.label(lang)).size(11.5).color(fg));
            } else if dirty {
                btn_content = btn_content.push(
                    container(space::horizontal())
                        .width(5)
                        .height(5)
                        .style(move |_| container::Style {
                            background: Some(Background::Color(p.success)),
                            border: Border {
                                radius: 3.0.into(),
                                ..Default::default()
                            },
                            ..Default::default()
                        }),
                );
            }
            let b = button(btn_content)
                .on_press(VideoMessage::SelectTool(tool))
                .padding(Padding::from([6, if active { 11 } else { 8 }]))
                .style(theme::filter_btn_style(p, active));
            tool_row = tool_row.push(if active {
                b.into()
            } else {
                tip_btn(b, tool.label(lang), p)
            });
        }

        let top_bar = container(
            row![
                tool_row.width(Length::Fill).wrap().vertical_spacing(4),
                row![
                    tip_btn(
                        button(icons::undo(13.5, p.text))
                            .on_press_maybe((!self.undo_stack.is_empty() && !self.exporting).then_some(VideoMessage::UndoEdit))
                            .padding(Padding::from([5, 7]))
                            .style(theme::ghost_btn_style(p)),
                        lang.pick("Undo (Ctrl+Z)", "Hoàn tác (Ctrl+Z)"),
                        p,
                    ),
                    tip_btn(
                        button(icons::redo(13.5, p.text))
                            .on_press_maybe((!self.redo_stack.is_empty() && !self.exporting).then_some(VideoMessage::RedoEdit))
                            .padding(Padding::from([5, 7]))
                            .style(theme::ghost_btn_style(p)),
                        lang.pick("Redo (Ctrl+Y)", "Làm lại (Ctrl+Y)"),
                        p,
                    ),
                    button(
                        row![
                            icons::refresh(13.0, p.text),
                            text(lang.pick("Reset", "Đặt lại")).size(11.5),
                        ]
                        .spacing(5)
                        .align_y(Alignment::Center),
                    )
                    .on_press_maybe((!self.exporting).then_some(VideoMessage::ResetEdits))
                    .padding(Padding::from([5, 10]))
                    .style(theme::ghost_btn_style(p)),
                    tip_btn(
                        button(icons::close(14.0, p.text))
                            .on_press_maybe((!self.exporting).then_some(VideoMessage::CloseVideo))
                            .padding(Padding::from([6, 8]))
                            .style(theme::secondary_btn_style(p)),
                        lang.pick("Close video", "Đóng video"),
                        p,
                    ),
                ]
                .spacing(4)
                .align_y(Alignment::Center),
            ]
            .spacing(8)
            .align_y(Alignment::Center)
            .width(Length::Fill),
        )
        .padding(Padding::from([6, 10]))
        .width(Length::Fill)
        .style(theme::card_style(p));

        // 2. Centered Filename + compact video metadata chip (shows src → out dims when changed)
        let out_dur = self.edit.output_duration(src.duration);
        let (out_w, out_h) = self.edit.output_dims(src);
        let dims_txt = if out_w != src.width || out_h != src.height {
            format!("{}×{} → {}×{}", src.width, src.height, out_w, out_h)
        } else {
            format!("{}×{}", src.width, src.height)
        };
        let meta_txt = if src.has_audio {
            format!(
                "{} · {:.0}fps · {} → {}",
                dims_txt,
                src.fps.round().max(1.0),
                video_tools::format_timecode(src.duration),
                video_tools::format_timecode(out_dur),
            )
        } else {
            format!(
                "{} · {:.0}fps · {} → {} · {}",
                dims_txt,
                src.fps.round().max(1.0),
                video_tools::format_timecode(src.duration),
                video_tools::format_timecode(out_dur),
                lang.pick("No audio", "Không có tiếng"),
            )
        };
        let fname = row![
            text(&src.name).size(11.5).color(p.text),
            text(meta_txt).size(10.5).color(p.muted),
        ]
        .spacing(10)
        .align_y(Alignment::Center);

        let overlays = ViewerOverlays {
            tool: match self.active_tool {
                VideoTool::Crop => ActiveOverlayTool::Crop,
                VideoTool::AddImage => ActiveOverlayTool::Image,
                VideoTool::AddText => ActiveOverlayTool::Text,
                VideoTool::RemoveLogo => ActiveOverlayTool::Blur,
                _ => ActiveOverlayTool::None,
            },
            crop_rect: self.edit.crop.unwrap_or([0.0, 0.0, 1.0, 1.0]),
            crop_aspect: aspect_from_label(&self.crop_aspect),
            image_overlay: match (&self.edit.image_overlay, &self.overlay_img_handle) {
                (Some(ov), Some((h, _, _))) => {
                    Some((h.clone(), [ov.x, ov.y, ov.w, ov.h], ov.opacity))
                }
                _ => None,
            },
            text_overlay: self
                .edit
                .text_overlay
                .as_ref()
                .filter(|t| !t.text.trim().is_empty())
                .map(|t| (t.text.clone(), [t.x, t.y], t.font_size, t.color)),
            blur_boxes: self
                .edit
                .blurs
                .iter()
                .map(|b| ([b.x, b.y, b.w, b.h], b.delogo))
                .collect(),
        };

        let viewer_area: Element<'_, VideoMessage> = if let Some(ref handle) = self.preview_handle {
            let (pw, ph) = self.preview_size;
            container(
                video_viewer::program_monitor(handle.clone(), pw, ph, overlays)
                    .map(VideoMessage::Viewer),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .style(move |_| container::Style {
                background: Some(Background::Color(Color::BLACK)),
                border: Border {
                    color: p.border,
                    width: 1.0,
                    radius: 8.0.into(),
                },
                ..Default::default()
            })
            .into()
        } else {
            container(
                text(lang.pick("Loading frame…", "Đang tải khung hình…"))
                    .size(12.0)
                    .color(p.muted),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .style(move |_| container::Style {
                background: Some(Background::Color(Color::BLACK)),
                border: Border {
                    color: p.border,
                    width: 1.0,
                    radius: 8.0.into(),
                },
                ..Default::default()
            })
            .into()
        };

        // 3. Full-width zero-bleed trim timeline strip
        let tl = video_timeline::trim_timeline(
            src.duration,
            self.edit.trim_in,
            self.edit.trim_out,
            self.edit.trim_mode,
            self.playhead,
            &self.filmstrip,
            p,
            dark,
        )
        .map(VideoMessage::Timeline);

        // 4. Optional status notice bar (dismissible)
        let mut bottom_col = column![].spacing(6).width(Length::Fill);
        if let Some((ref msg, is_err)) = self.notice {
            let shown = if is_err {
                hustfy_lib::i18n::friendly_error(lang, msg)
            } else {
                msg.clone()
            };
            let mut notice_row = row![
                text(shown)
                    .size(11.0)
                    .color(if is_err { p.error_fg } else { p.success }),
                space::horizontal(),
            ]
            .spacing(8)
            .align_y(Alignment::Center);
            if !is_err {
                if let Some(ref out_p) = self.last_output {
                    let s_path = out_p.to_string_lossy().to_string();
                    notice_row = notice_row
                        .push(
                            button(text(lang.pick("Open file", "Mở tệp")).size(10.5))
                                .on_press(VideoMessage::OpenFile(s_path.clone()))
                                .padding(Padding::from([2, 8]))
                                .style(theme::secondary_btn_style(p)),
                        )
                        .push(
                            button(text(lang.pick("Open folder", "Mở thư mục")).size(10.5))
                                .on_press(VideoMessage::OpenPath(s_path))
                                .padding(Padding::from([2, 8]))
                                .style(theme::secondary_btn_style(p)),
                        );
                }
            }
            notice_row = notice_row.push(
                button(icons::close(11.0, p.muted))
                    .on_press(VideoMessage::DismissNotice)
                    .padding(Padding::from([2, 5]))
                    .style(theme::ghost_btn_style(p)),
            );
            bottom_col = bottom_col.push(notice_row);
        }

        // 5. Contextual Bottom Action Bar (Play | Active Tool Controls | Gear + Save)
        let playing = self.player.is_playing();
        let play_btn = button(if playing {
            icons::pause(15.0, p.text)
        } else {
            icons::play(15.0, p.text)
        })
        .on_press(VideoMessage::TogglePlay)
        .padding(Padding::from([9, 14]))
        .style(theme::secondary_btn_style(p));

        let tool_controls = self.view_tool_controls(src, p, lang);

        let right_actions: Element<'_, VideoMessage> = if self.exporting {
            let stage_txt = hustfy_lib::i18n::localize_stage(lang, &self.export_stage);
            let eta_txt = self
                .export_started_at
                .and_then(|st| {
                    if self.export_pct >= 5.0 && self.export_pct < 99.0 {
                        let elapsed = st.elapsed().as_secs_f32();
                        let rem = elapsed * (100.0 - self.export_pct) / self.export_pct;
                        if rem.is_finite() && rem >= 1.0 {
                            Some(format!(" · ~{}s", rem.ceil() as u64))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                })
                .unwrap_or_default();
            row![
                column![
                    text(format!("{} {:.0}%{}", stage_txt, self.export_pct, eta_txt))
                        .size(11.0)
                        .color(p.text),
                    progress_bar(0.0..=100.0, self.export_pct)
                        .girth(5.0)
                        .length(128)
                        .style(theme::progress_style(p)),
                ]
                .spacing(3),
                button(text(lang.pick("Cancel", "Hủy")).size(11.5))
                    .on_press(VideoMessage::CancelExport)
                    .padding(Padding::from([7, 12]))
                    .style(theme::danger_btn_style(p)),
            ]
            .spacing(8)
            .align_y(Alignment::Center)
            .into()
        } else {
            let fmts: Vec<String> = ["MP4", "MKV", "WebM", "MOV", "GIF", "MP3"]
                .iter()
                .map(|s| s.to_string())
                .collect();
            let selected_fmt = fmts
                .iter()
                .find(|f| f.eq_ignore_ascii_case(&self.edit.format))
                .cloned()
                .unwrap_or_else(|| "MP4".into());
            row![
                pick_list(fmts, Some(selected_fmt), VideoMessage::FormatPicked)
                    .text_size(11.5)
                    .padding(Padding::from([7, 8]))
                    .width(76)
                    .style(theme::pick_style(p))
                    .menu_style(theme::menu_style(p)),
                button(text(lang.pick("Save", "Lưu")).size(12.5))
                    .on_press(VideoMessage::SaveVideo)
                    .padding(Padding::from([8, 20]))
                    .style(theme::primary_btn_style(p)),
            ]
            .spacing(8)
            .align_y(Alignment::Center)
            .into()
        };

        let mute_btn = tip_btn(
            button(if self.edit.muted {
                icons::volume_off(14.0, p.error_fg)
            } else {
                icons::volume_on(14.0, p.text)
            })
            .on_press_maybe((src.has_audio && !self.exporting).then_some(VideoMessage::ToggleMute))
            .padding(Padding::from([9, 10]))
            .style(theme::secondary_btn_style(p)),
            lang.pick("Mute / Unmute", "Tắt / Bật tiếng"),
            p,
        );

        let bottom_bar = container(
            row![
                row![play_btn, mute_btn, container(tool_controls).width(Length::Fill)]
                    .spacing(6)
                    .align_y(Alignment::Center)
                    .width(Length::Fill),
                right_actions,
            ]
            .spacing(8)
            .align_y(Alignment::Center)
            .width(Length::Fill),
        )
        .padding(Padding::from([8, 10]))
        .width(Length::Fill)
        .style(theme::card_style(p));

        bottom_col = bottom_col.push(bottom_bar);

        column![
            top_bar,
            container(fname).width(Length::Fill).center_x(Length::Fill),
            viewer_area,
            tl,
            bottom_col,
        ]
        .spacing(6)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn view_tool_controls<'a>(
        &'a self,
        src: &'a VideoSource,
        p: theme::Palette,
        lang: Lang,
    ) -> Element<'a, VideoMessage> {
        match self.active_tool {
            VideoTool::Trim => {
                let is_cut = self.edit.trim_mode == TrimMode::CutOut;
                let frame_step = (1.0 / src.fps.max(1.0)).clamp(0.01, 0.25);
                let unlocked = !self.exporting;
                row![
                    tip_btn(
                        button(text("-1f").size(10.5))
                            .on_press_maybe(unlocked.then_some(VideoMessage::Nudge(-frame_step)))
                            .padding(Padding::from([5, 7]))
                            .style(theme::secondary_btn_style(p)),
                        lang.pick("Previous frame", "Frame trước"),
                        p,
                    ),
                    tip_btn(
                        button(text("+1f").size(10.5))
                            .on_press_maybe(unlocked.then_some(VideoMessage::Nudge(frame_step)))
                            .padding(Padding::from([5, 7]))
                            .style(theme::secondary_btn_style(p)),
                        lang.pick("Next frame", "Frame sau"),
                        p,
                    ),
                    tip_btn(
                        button(text("[I]").size(10.5))
                            .on_press_maybe(unlocked.then_some(VideoMessage::SetInAtPlayhead))
                            .padding(Padding::from([5, 7]))
                            .style(theme::secondary_btn_style(p)),
                        lang.pick("Set In at playhead (I)", "Đặt đầu tại con trỏ (I)"),
                        p,
                    ),
                    tip_btn(
                        button(text("[O]").size(10.5))
                            .on_press_maybe(unlocked.then_some(VideoMessage::SetOutAtPlayhead))
                            .padding(Padding::from([5, 7]))
                            .style(theme::secondary_btn_style(p)),
                        lang.pick("Set Out at playhead (O)", "Đặt cuối tại con trỏ (O)"),
                        p,
                    ),
                    text_input("00:00.0", &self.trim_in_str)
                        .on_input(VideoMessage::TrimInInput)
                        .on_submit(VideoMessage::ApplyTrimInputs)
                        .size(11.5)
                        .padding(Padding::from([6, 8]))
                        .width(68)
                        .style(theme::input_style(p)),
                    text("–").size(12.0).color(p.muted),
                    text_input("00:00.0", &self.trim_out_str)
                        .on_input(VideoMessage::TrimOutInput)
                        .on_submit(VideoMessage::ApplyTrimInputs)
                        .size(11.5)
                        .padding(Padding::from([6, 8]))
                        .width(68)
                        .style(theme::input_style(p)),
                    if is_cut {
                        button(text(lang.pick("Cut out", "Cắt bỏ")).size(11.5))
                            .on_press_maybe(unlocked.then_some(VideoMessage::ToggleTrimMode))
                            .padding(Padding::from([6, 10]))
                            .style(theme::danger_btn_style(p))
                    } else {
                        button(text(lang.pick("Keep", "Giữ đoạn")).size(11.5))
                            .on_press_maybe(unlocked.then_some(VideoMessage::ToggleTrimMode))
                            .padding(Padding::from([6, 10]))
                            .style(theme::filter_btn_style(p, false))
                    },
                ]
                .spacing(4)
                .align_y(Alignment::Center)
                .wrap()
                .vertical_spacing(4)
                .into()
            }
            VideoTool::Crop => {
                let (ow, oh) = self.edit.output_dims(src);
                let mut r = row![].spacing(5).align_y(Alignment::Center);
                for (key, lbl) in [
                    ("Original", lang.pick("Original", "Gốc")),
                    ("1:1", "1:1"),
                    ("16:9", "16:9"),
                    ("9:16", "9:16"),
                    ("4:3", "4:3"),
                    ("3:4", "3:4"),
                    ("Custom", lang.pick("Custom", "Tùy chỉnh")),
                ] {
                    let k = key.to_string();
                    r = r.push(
                        button(text(lbl).size(11.5))
                            .on_press(VideoMessage::SetCropAspect(k))
                            .padding(Padding::from([6, 10]))
                            .style(theme::filter_btn_style(p, self.crop_aspect == key)),
                    );
                }
                r.push(
                    text(format!("{} × {} px", ow, oh))
                        .size(11.5)
                        .color(p.muted),
                )
                .into()
            }
            VideoTool::Transform => row![
                button(
                    row![icons::rotate_ccw(13.5, p.text), text(lang.pick("Left", "Trái")).size(11.5)]
                        .spacing(5)
                        .align_y(Alignment::Center),
                )
                .on_press(VideoMessage::Rotate(-90))
                .padding(Padding::from([6, 10]))
                .style(theme::secondary_btn_style(p)),
                button(
                    row![icons::rotate_cw(13.5, p.text), text(lang.pick("Right", "Phải")).size(11.5)]
                        .spacing(5)
                        .align_y(Alignment::Center),
                )
                .on_press(VideoMessage::Rotate(90))
                .padding(Padding::from([6, 10]))
                .style(theme::secondary_btn_style(p)),
                text(format!("{}°", self.edit.rotate_deg % 360))
                    .size(11.5)
                    .color(p.muted),
                button(
                    row![
                        icons::flip_h(13.5, if self.edit.flip_h { p.primary_fg } else { p.text }),
                        text(lang.pick("Flip H", "Lật ngang")).size(11.5),
                    ]
                    .spacing(5)
                    .align_y(Alignment::Center),
                )
                .on_press(VideoMessage::FlipH)
                .padding(Padding::from([6, 10]))
                .style(theme::filter_btn_style(p, self.edit.flip_h)),
                button(
                    row![
                        icons::flip_v(13.5, if self.edit.flip_v { p.primary_fg } else { p.text }),
                        text(lang.pick("Flip V", "Lật dọc")).size(11.5),
                    ]
                    .spacing(5)
                    .align_y(Alignment::Center),
                )
                .on_press(VideoMessage::FlipV)
                .padding(Padding::from([6, 10]))
                .style(theme::filter_btn_style(p, self.edit.flip_v)),
            ]
            .spacing(6)
            .align_y(Alignment::Center)
            .wrap()
            .vertical_spacing(4)
            .into(),
            VideoTool::Resolution => {
                let (ow, oh) = self.edit.output_dims(src);
                let mut r = row![].spacing(5).align_y(Alignment::Center);
                for &res in VideoResolution::ALL {
                    let lbl = match lang {
                        Lang::Vi => res.label_vi(),
                        Lang::En => res.label_en(),
                    };
                    r = r.push(
                        button(text(lbl).size(11.0))
                            .on_press(VideoMessage::SetResolution(res))
                            .padding(Padding::from([6, 9]))
                            .style(theme::filter_btn_style(p, self.edit.resolution == res)),
                    );
                }
                r.push(text(format!("{}×{}", ow, oh)).size(11.0).color(p.muted))
                    .into()
            }
            VideoTool::Volume => {
                if !src.has_audio {
                    text(lang.pick("This video has no audio track", "Video không có âm thanh"))
                        .size(11.5)
                        .color(p.muted)
                        .into()
                } else {
                    row![
                        text(lang.pick("Volume", "Âm lượng")).size(11.0).color(p.muted),
                        slider(
                            0.0..=2.0,
                            if self.edit.muted { 0.0 } else { self.edit.volume },
                            VideoMessage::VolumeChanged,
                        )
                        .step(0.05_f32)
                        .width(140)
                        .style(theme::slider_style(p)),
                        text(format!(
                            "{:.0}%",
                            if self.edit.muted { 0.0 } else { self.edit.volume * 100.0 }
                        ))
                        .size(11.5)
                        .color(p.text)
                        .width(42),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center)
                    .wrap()
                    .vertical_spacing(4)
                    .into()
                }
            }
            VideoTool::Speed => {
                let mut r = row![
                    slider(0.25..=4.0, self.edit.speed, VideoMessage::SpeedChanged)
                        .step(0.25_f32)
                        .width(140)
                        .style(theme::slider_style(p)),
                    text(format_speed(self.edit.speed))
                        .size(12.0)
                        .color(p.success)
                        .width(40),
                ]
                .spacing(6)
                .align_y(Alignment::Center);
                for spd in [0.5_f32, 1.0, 1.5, 2.0] {
                    r = r.push(
                        button(text(format_speed(spd)).size(10.5))
                            .on_press(VideoMessage::SpeedChanged(spd))
                            .padding(Padding::from([4, 8]))
                            .style(theme::filter_btn_style(
                                p,
                                (self.edit.speed - spd).abs() < 0.05,
                            )),
                    );
                }
                r.wrap().vertical_spacing(4).into()
            }
            VideoTool::Loop => row![
                text(lang.pick("Loop count", "Số lần lặp")).size(11.0).color(p.muted),
                button(text("−").size(13.0))
                    .on_press_maybe(
                        (self.edit.loop_count > 1)
                            .then_some(VideoMessage::SetLoopCount(self.edit.loop_count.saturating_sub(1))),
                    )
                    .padding(Padding::from([4, 10]))
                    .style(theme::secondary_btn_style(p)),
                text(format!("{}×", self.edit.loop_count))
                    .size(12.5)
                    .color(p.text)
                    .width(28),
                button(text("+").size(13.0))
                    .on_press_maybe(
                        (self.edit.loop_count < 10)
                            .then_some(VideoMessage::SetLoopCount(self.edit.loop_count.saturating_add(1))),
                    )
                    .padding(Padding::from([4, 10]))
                    .style(theme::secondary_btn_style(p)),
            ]
            .spacing(6)
            .align_y(Alignment::Center)
            .wrap()
            .vertical_spacing(4)
            .into(),
            VideoTool::Stabilize => row![
                checkbox(self.edit.stabilize)
                    .label(lang.pick("Enable stabilization", "Bật khử rung"))
                    .on_toggle(VideoMessage::ToggleStabilize)
                    .style(theme::checkbox_style(p))
                    .text_size(11.5),
                slider(
                    0.1..=1.0,
                    self.edit.stabilize_strength,
                    VideoMessage::StabilizeStrength,
                )
                .step(0.05_f32)
                .width(140)
                .style(theme::slider_style(p)),
                text(format!("{:.0}%", self.edit.stabilize_strength * 100.0))
                    .size(11.5)
                    .color(p.muted),
            ]
            .spacing(8)
            .align_y(Alignment::Center)
            .wrap()
            .vertical_spacing(4)
            .into(),
            VideoTool::AddImage => {
                let mut r = row![
                    button(
                        row![icons::image_plus(13.5, p.text), text(lang.pick("Choose image", "Chọn ảnh")).size(11.5)]
                            .spacing(6)
                            .align_y(Alignment::Center),
                    )
                    .on_press(VideoMessage::PickOverlayImage)
                    .padding(Padding::from([6, 12]))
                    .style(theme::secondary_btn_style(p)),
                ]
                .spacing(8)
                .align_y(Alignment::Center);
                if let Some(ref ov) = self.edit.image_overlay {
                    r = r
                        .push(text(lang.pick("Opacity", "Độ mờ")).size(11.0).color(p.muted))
                        .push(
                            slider(0.05..=1.0, ov.opacity, VideoMessage::OverlayOpacity)
                                .step(0.05_f32)
                                .width(130)
                                .style(theme::slider_style(p)),
                        )
                        .push(
                            button(text(lang.pick("Remove", "Xóa ảnh")).size(11.0).color(p.error_fg))
                                .on_press(VideoMessage::RemoveOverlayImage)
                                .padding(Padding::from([5, 9]))
                                .style(theme::ghost_btn_style(p)),
                        );
                }
                r.into()
            }
            VideoTool::AddText => {
                let cur_txt = self
                    .edit
                    .text_overlay
                    .as_ref()
                    .map(|t| t.text.as_str())
                    .unwrap_or("");
                let cur_sz = self
                    .edit
                    .text_overlay
                    .as_ref()
                    .map(|t| t.font_size)
                    .unwrap_or(38.0);
                let cur_col = self
                    .edit
                    .text_overlay
                    .as_ref()
                    .map(|t| t.color)
                    .unwrap_or([255, 255, 255]);
                row![
                    text_input(
                        lang.pick("Type text…", "Nhập văn bản…"),
                        cur_txt,
                    )
                    .on_input(VideoMessage::TextChanged)
                    .size(11.5)
                    .padding(Padding::from([6, 10]))
                    .width(210)
                    .style(theme::input_style(p)),
                    button(text("S").size(11.0))
                        .on_press(VideoMessage::TextSize(26.0))
                        .padding(Padding::from([5, 8]))
                        .style(theme::filter_btn_style(p, cur_sz < 32.0)),
                    button(text("M").size(11.0))
                        .on_press(VideoMessage::TextSize(38.0))
                        .padding(Padding::from([5, 8]))
                        .style(theme::filter_btn_style(p, (32.0..=48.0).contains(&cur_sz))),
                    button(text("L").size(11.0))
                        .on_press(VideoMessage::TextSize(58.0))
                        .padding(Padding::from([5, 8]))
                        .style(theme::filter_btn_style(p, cur_sz > 48.0)),
                    swatch_btn([255, 255, 255], cur_col),
                    swatch_btn([0, 0, 0], cur_col),
                    swatch_btn([250, 204, 21], cur_col),
                    swatch_btn([239, 68, 68], cur_col),
                    button(text(lang.pick("Clear", "Xóa")).size(11.0).color(p.error_fg))
                        .on_press_maybe(self.edit.has_text().then_some(VideoMessage::ClearText))
                        .padding(Padding::from([5, 8]))
                        .style(theme::ghost_btn_style(p)),
                ]
                .spacing(5)
                .align_y(Alignment::Center)
                .into()
            }
            VideoTool::RemoveLogo => row![
                button(text(lang.pick("Blur", "Làm mờ")).size(11.5))
                    .on_press(VideoMessage::SetBlurDelogo(false))
                    .padding(Padding::from([6, 11]))
                    .style(theme::filter_btn_style(p, !self.blur_is_delogo)),
                button(text(lang.pick("Delogo", "Xóa logo")).size(11.5))
                    .on_press(VideoMessage::SetBlurDelogo(true))
                    .padding(Padding::from([6, 11]))
                    .style(theme::filter_btn_style(p, self.blur_is_delogo)),
                text(lang.pick("Drag a box on video", "Kéo khoanh vùng trên video"))
                    .size(11.0)
                    .color(p.muted),
                button(text(lang.pick("Undo box", "Xóa ô cuối")).size(11.0))
                    .on_press_maybe((!self.edit.blurs.is_empty()).then_some(VideoMessage::RemoveLastBlur))
                    .padding(Padding::from([5, 9]))
                    .style(theme::secondary_btn_style(p)),
                button(
                    text(format!("{} ({})", lang.pick("Clear", "Xóa"), self.edit.blurs.len()))
                        .size(11.0)
                        .color(p.error_fg),
                )
                .on_press_maybe((!self.edit.blurs.is_empty()).then_some(VideoMessage::ClearBlurs))
                .padding(Padding::from([5, 9]))
                .style(theme::ghost_btn_style(p)),
            ]
            .spacing(6)
            .align_y(Alignment::Center)
            .wrap()
            .vertical_spacing(4)
            .into(),
        }
    }
}

fn tool_icon<'a>(tool: VideoTool, size: f32, color: Color) -> Element<'a, VideoMessage> {
    match tool {
        VideoTool::Trim => icons::scissors(size, color).into(),
        VideoTool::Crop => icons::crop(size, color).into(),
        VideoTool::Transform => icons::rotate_cw(size, color).into(),
        VideoTool::Resolution => icons::resolution(size, color).into(),
        VideoTool::Volume => icons::volume_on(size, color).into(),
        VideoTool::Speed => icons::speed(size, color).into(),
        VideoTool::Loop => icons::repeat(size, color).into(),
        VideoTool::Stabilize => icons::stabilize(size, color).into(),
        VideoTool::AddImage => icons::image_plus(size, color).into(),
        VideoTool::AddText => icons::text_plus(size, color).into(),
        VideoTool::RemoveLogo => icons::eraser(size, color).into(),
    }
}

fn swatch_btn<'a>(rgb: [u8; 3], active_rgb: [u8; 3]) -> Element<'a, VideoMessage> {
    let selected = rgb == active_rgb;
    let c = Color::from_rgb8(rgb[0], rgb[1], rgb[2]);
    button(space::horizontal())
        .on_press(VideoMessage::TextColor(rgb))
        .width(20)
        .height(20)
        .style(move |_, _| button::Style {
            background: Some(Background::Color(c)),
            border: Border {
                color: if selected {
                    Color::from_rgb8(0x22, 0xD3, 0xEE)
                } else {
                    Color::from_rgb8(0x71, 0x71, 0x7A)
                },
                width: if selected { 2.0 } else { 1.0 },
                radius: 4.0.into(),
            },
            ..Default::default()
        })
        .into()
}

fn format_speed(spd: f32) -> String {
    if (spd - spd.round()).abs() < 0.01 {
        format!("{:.0}x", spd.round())
    } else if ((spd * 2.0) - (spd * 2.0).round()).abs() < 0.01 {
        format!("{:.1}x", spd)
    } else {
        format!("{:.2}x", spd)
    }
}

fn aspect_from_label(label: &str) -> Option<f32> {
    match label {
        "16:9" => Some(16.0 / 9.0),
        "9:16" => Some(9.0 / 16.0),
        "1:1" => Some(1.0),
        "4:3" => Some(4.0 / 3.0),
        "3:4" => Some(3.0 / 4.0),
        _ => None,
    }
}

fn tip_btn<'a>(
    btn: button::Button<'a, VideoMessage>,
    label: &'a str,
    p: theme::Palette,
) -> Element<'a, VideoMessage> {
    tooltip(
        btn,
        container(text(label).size(11.0).color(p.text))
            .padding(Padding::from([4, 8]))
            .style(theme::card_style(p)),
        tooltip::Position::Bottom,
    )
    .into()
}
