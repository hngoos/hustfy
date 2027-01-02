use crate::icons;
use crate::image_canvas::{self, CanvasEvent, CanvasMode};
use crate::theme;
use crate::video_player::VideoPlayer;
use crate::video_timeline::{self, TimelineEvent};
use hustfy_lib::downloader;
use hustfy_lib::i18n::Lang;
use hustfy_lib::state::AppCore;
use hustfy_lib::video_tools::{
    self, BlurRegion, VideoClip, VideoExportOpts, VideoResolution, VideoSource, VideoTimeline,
};
use iced::widget::image as iced_image;
use iced::widget::{
    button, checkbox, column, container, pick_list, progress_bar, row, scrollable, slider, space,
    text, text_input, tooltip, Column,
};
use iced::{Alignment, Element, Length, Padding, Task};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorTab {
    Clip,
    Export,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewerMode {
    Preview,
    Crop,
    Blur,
}

#[derive(Debug, Clone)]
pub enum VideoMessage {
    PickVideos,
    PickAudio,
    VideosPicked(Vec<PathBuf>),
    AudioPicked(Option<PathBuf>),
    SourcesProbed {
        seq: u64,
        sources: Vec<VideoSource>,
        errors: Vec<String>,
    },
    AudioProbed {
        seq: u64,
        res: Result<video_tools::AudioClip, String>,
    },
    FilmstripLoaded {
        source_idx: usize,
        path: PathBuf,
        thumbs: Vec<(iced_image::Handle, u32, u32)>,
    },
    FrameLoaded {
        seq: u64,
        handle: iced_image::Handle,
        w: u32,
        h: u32,
    },
    Timeline(TimelineEvent),
    Canvas(CanvasEvent),
    TogglePlay,
    Nudge(f64),
    SplitAtPlayhead,
    DeleteSelected,
    MoveSelected(isize),
    Undo,
    Redo,
    ClearAll,
    GrabFrame,
    FrameGrabbed(Result<PathBuf, String>),

    // Inspector tabs & viewer mode
    SetInspectorTab(InspectorTab),
    SetViewerMode(ViewerMode),

    // Clip edits
    InInputChanged(String),
    OutInputChanged(String),
    ApplyTrimInputs,
    RotateClip(i32),
    FlipH,
    FlipV,
    CropAspectPicked(String),
    ResetCrop,
    SetBlurDelogo(bool),
    ClearBlurs,
    SpeedPicked(String),
    VolumeChanged(f32),
    ToggleMute,

    // Audio Track A2 edits
    AudioVolumeChanged(f32),
    ToggleAudioMute,
    ToggleAudioLoop(bool),
    RemoveAudioTrack,

    // Export options
    FormatPicked(String),
    ResolutionPicked(String),
    LoopChanged(String),
    TargetMbPreset(Option<f32>),
    TargetMbInput(String),
    ToggleFrameAccurate(bool),
    StartExport,
    CancelExport,
    ExportFinished {
        session: u64,
        res: Result<PathBuf, String>,
    },
    OpenFile(String),
    OpenPath(String),
    DismissNotice,

    // Timeline zoom
    ZoomIn,
    ZoomOut,
    ZoomReset,
}

#[derive(Clone)]
struct UndoSnap {
    timeline: VideoTimeline,
    selected_clip: Option<usize>,
    playhead: f64,
}

const MAX_UNDO: usize = 30;

pub struct VideoWorkspace {
    core: Arc<AppCore>,
    timeline: VideoTimeline,
    filmstrips: Vec<Vec<(iced_image::Handle, u32, u32)>>,
    selected_clip: Option<usize>,
    audio_selected: bool,
    playhead: f64,
    timeline_zoom: f32,
    timeline_scroll: f32,
    inspector_tab: InspectorTab,
    viewer_mode: ViewerMode,
    blur_is_delogo: bool,
    crop_aspect: String,

    preview_handle: Option<iced_image::Handle>,
    preview_size: (u32, u32),
    frame_seq: u64,
    frame_latest: Arc<AtomicU64>,
    probe_seq: u64,
    audio_probe_seq: u64,
    player: VideoPlayer,

    in_str: String,
    out_str: String,
    target_mb_str: String,
    export_opts: VideoExportOpts,

    exporting: bool,
    export_session: u64,
    export_cancel: Option<Arc<AtomicBool>>,
    export_pct: f32,
    export_stage: String,
    last_output: Option<PathBuf>,

    undo_stack: Vec<UndoSnap>,
    redo_stack: Vec<UndoSnap>,
    trim_undo_saved: bool,

    notice: Option<(String, bool)>,
    picking: bool,
}

impl VideoWorkspace {
    pub fn new(core: Arc<AppCore>) -> Self {
        Self {
            core,
            timeline: VideoTimeline::default(),
            filmstrips: Vec::new(),
            selected_clip: None,
            audio_selected: false,
            playhead: 0.0,
            timeline_zoom: 1.0,
            timeline_scroll: 0.0,
            inspector_tab: InspectorTab::Clip,
            viewer_mode: ViewerMode::Preview,
            blur_is_delogo: false,
            crop_aspect: "Free".into(),

            preview_handle: None,
            preview_size: (0, 0),
            frame_seq: 0,
            frame_latest: Arc::new(AtomicU64::new(0)),
            probe_seq: 0,
            audio_probe_seq: 0,
            player: VideoPlayer::new(),

            in_str: String::new(),
            out_str: String::new(),
            target_mb_str: String::new(),
            export_opts: VideoExportOpts::default(),

            exporting: false,
            export_session: 0,
            export_cancel: None,
            export_pct: 0.0,
            export_stage: String::new(),
            last_output: None,

            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            trim_undo_saved: false,

            notice: None,
            picking: false,
        }
    }

    pub fn is_playing(&self) -> bool {
        self.player.is_playing()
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

    pub fn release_memory(&mut self) {
        self.stop_playback();
        self.frame_seq = self.frame_seq.wrapping_add(1);
        self.frame_latest.store(self.frame_seq, Ordering::Release);
    }

    pub fn on_playback_tick(&mut self) {
        let (frame_opt, ended) = self.player.poll_frame();
        if let Some(fr) = frame_opt {
            self.playhead = fr.timeline_pos;
            self.preview_size = (fr.width, fr.height);
            self.preview_handle = Some(iced_image::Handle::from_rgba(fr.width, fr.height, fr.rgba));
        }
        if ended {
            let total = self.timeline.total_duration();
            if self.playhead >= total - 0.15 {
                self.playhead = total;
            }
        }
    }

    pub fn on_export_progress(&mut self, session: u64, pct: f32, stage: String) {
        if self.exporting && session == self.export_session {
            self.export_pct = pct.clamp(0.0, 100.0);
            self.export_stage = stage;
        }
    }

    pub fn open_with_files(&mut self, paths: Vec<PathBuf>) -> Task<VideoMessage> {
        let vids: Vec<PathBuf> = paths
            .into_iter()
            .filter(|p| p.is_file() && video_tools::is_video_path(p))
            .collect();
        if vids.is_empty() {
            return Task::none();
        }
        self.update(VideoMessage::VideosPicked(vids))
    }

    pub fn handle_dropped_paths(&mut self, paths: Vec<PathBuf>) -> Task<VideoMessage> {
        let mut vids = Vec::new();
        let mut first_audio = None;
        for p in paths {
            if !p.is_file() {
                continue;
            }
            if video_tools::is_video_path(&p) {
                vids.push(p);
            } else if first_audio.is_none() && video_tools::is_audio_path(&p) {
                first_audio = Some(p);
            }
        }
        let mut tasks = Vec::new();
        if !vids.is_empty() {
            tasks.push(self.update(VideoMessage::VideosPicked(vids)));
        }
        if let Some(ap) = first_audio {
            tasks.push(self.update(VideoMessage::AudioPicked(Some(ap))));
        }
        Task::batch(tasks)
    }

    pub fn shortcut_toggle_play(&mut self) -> Task<VideoMessage> {
        if self.timeline.clips.is_empty() {
            return Task::none();
        }
        self.update(VideoMessage::TogglePlay)
    }

    pub fn shortcut_split(&mut self) -> Task<VideoMessage> {
        self.update(VideoMessage::SplitAtPlayhead)
    }

    pub fn shortcut_delete(&mut self) -> Task<VideoMessage> {
        self.update(VideoMessage::DeleteSelected)
    }

    pub fn shortcut_nudge(&mut self, delta: f64) -> Task<VideoMessage> {
        self.update(VideoMessage::Nudge(delta))
    }

    pub fn shortcut_undo(&mut self) -> Task<VideoMessage> {
        self.update(VideoMessage::Undo)
    }

    fn output_dir(&self) -> PathBuf {
        PathBuf::from(
            hustfy_lib::state::lock_unpoison(&self.core.config)
                .download_dir
                .clone(),
        )
    }

    fn push_undo(&mut self) {
        self.undo_stack.push(UndoSnap {
            timeline: self.timeline.clone(),
            selected_clip: self.selected_clip,
            playhead: self.playhead,
        });
        if self.undo_stack.len() > MAX_UNDO {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
    }

    fn sync_trim_inputs(&mut self) {
        if let Some(idx) = self.selected_clip {
            if let Some(c) = self.timeline.clips.get(idx) {
                self.in_str = video_tools::format_timecode(c.src_in);
                self.out_str = video_tools::format_timecode(c.src_out);
                return;
            }
        }
        self.in_str.clear();
        self.out_str.clear();
    }

    fn schedule_frame_decode(&mut self, debounce_ms: u64) -> Task<VideoMessage> {
        self.frame_seq = self.frame_seq.wrapping_add(1);
        self.frame_latest.store(self.frame_seq, Ordering::Release);
        let Some((idx, src_t)) = self.timeline.locate_at(self.playhead) else {
            self.preview_handle = None;
            self.preview_size = (0, 0);
            return Task::none();
        };
        let clip = &self.timeline.clips[idx];
        let Some(src) = self.timeline.sources.get(clip.source_idx) else {
            return Task::none();
        };
        let seq = self.frame_seq;
        let latest = Arc::clone(&self.frame_latest);
        let path = src.path.clone();
        let rot = clip.rotate_deg;
        let fh = clip.flip_h;
        let fv = clip.flip_v;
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
                    video_tools::extract_frame_rgba(&path, src_t, 860, rot, fh, fv).ok()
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
                None => VideoMessage::DismissNotice, // ignored below if no-op
            },
        )
    }

    pub fn update(&mut self, msg: VideoMessage) -> Task<VideoMessage> {
        match msg {
            VideoMessage::PickVideos => {
                if self.picking {
                    return Task::none();
                }
                self.picking = true;
                Task::perform(
                    async move {
                        let res = rfd::AsyncFileDialog::new()
                            .add_filter("Video", video_tools::VIDEO_EXTENSIONS)
                            .pick_files()
                            .await;
                        res.map(|list| list.into_iter().map(|h| h.path().to_path_buf()).collect())
                            .unwrap_or_default()
                    },
                    VideoMessage::VideosPicked,
                )
            }
            VideoMessage::PickAudio => {
                if self.picking {
                    return Task::none();
                }
                self.picking = true;
                Task::perform(
                    async move {
                        let res = rfd::AsyncFileDialog::new()
                            .add_filter("Audio", video_tools::AUDIO_EXTENSIONS)
                            .pick_file()
                            .await;
                        res.map(|h| h.path().to_path_buf())
                    },
                    VideoMessage::AudioPicked,
                )
            }
            VideoMessage::VideosPicked(paths) => {
                self.picking = false;
                if paths.is_empty() {
                    return Task::none();
                }
                self.notice = None;
                self.probe_seq = self.probe_seq.wrapping_add(1);
                let seq = self.probe_seq;
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let mut sources = Vec::new();
                            let mut errors = Vec::new();
                            for p in paths {
                                match video_tools::probe_video(&p) {
                                    Ok(s) => sources.push(s),
                                    Err(e) => errors.push(e),
                                }
                            }
                            (seq, sources, errors)
                        })
                        .await
                        .unwrap_or_else(|e| (seq, Vec::new(), vec![e.to_string()]))
                    },
                    |(seq, sources, errors)| VideoMessage::SourcesProbed {
                        seq,
                        sources,
                        errors,
                    },
                )
            }
            VideoMessage::AudioPicked(opt) => {
                self.picking = false;
                let Some(path) = opt else {
                    return Task::none();
                };
                self.audio_probe_seq = self.audio_probe_seq.wrapping_add(1);
                let seq = self.audio_probe_seq;
                Task::perform(
                    async move {
                        let res =
                            tokio::task::spawn_blocking(move || video_tools::probe_audio(&path))
                                .await
                                .unwrap_or_else(|e| Err(e.to_string()));
                        (seq, res)
                    },
                    |(seq, res)| VideoMessage::AudioProbed { seq, res },
                )
            }
            VideoMessage::SourcesProbed {
                seq,
                sources,
                errors,
            } => {
                if seq != self.probe_seq && sources.is_empty() {
                    return Task::none();
                }
                if !errors.is_empty() {
                    self.notice = Some((errors.join(" · "), true));
                }
                if sources.is_empty() {
                    return Task::none();
                }
                self.stop_playback();
                self.push_undo();
                let mut strip_tasks = Vec::new();
                for src in sources {
                    let prev_len = self.timeline.sources.len();
                    let idx = self.timeline.add_source_clip(src.clone());
                    if self.selected_clip.is_none() {
                        self.selected_clip = Some(idx);
                    }
                    if self.timeline.sources.len() > prev_len {
                        let s_idx = self.timeline.sources.len() - 1;
                        let p = src.path.clone();
                        let d = src.duration;
                        self.filmstrips.truncate(prev_len);
                        self.filmstrips.push(Vec::new());
                        strip_tasks.push(Task::perform(
                            async move {
                                let raw = tokio::task::spawn_blocking(move || {
                                    video_tools::extract_filmstrip(&p, d, 10).unwrap_or_default()
                                })
                                .await
                                .unwrap_or_default();
                                let thumbs = raw
                                    .into_iter()
                                    .map(|(rgba, w, h)| {
                                        (iced_image::Handle::from_rgba(w, h, rgba), w, h)
                                    })
                                    .collect();
                                (s_idx, src.path, thumbs)
                            },
                            |(source_idx, path, thumbs)| VideoMessage::FilmstripLoaded {
                                source_idx,
                                path,
                                thumbs,
                            },
                        ));
                    }
                }
                self.sync_trim_inputs();
                strip_tasks.push(self.schedule_frame_decode(0));
                Task::batch(strip_tasks)
            }
            VideoMessage::AudioProbed { seq, res } => {
                if seq != self.audio_probe_seq {
                    return Task::none();
                }
                match res {
                Ok(clip) => {
                    self.stop_playback();
                    self.push_undo();
                    self.timeline.audio_track = Some(clip);
                    self.audio_selected = true;
                    self.inspector_tab = InspectorTab::Clip;
                    self.notice = None;
                    Task::none()
                }
                Err(e) => {
                    self.notice = Some((e, true));
                    Task::none()
                }
                }
            }
            VideoMessage::FilmstripLoaded {
                source_idx,
                path,
                thumbs,
            } => {
                if self
                    .timeline
                    .sources
                    .get(source_idx)
                    .is_some_and(|s| s.path == path)
                {
                    if let Some(slot) = self.filmstrips.get_mut(source_idx) {
                        *slot = thumbs;
                    }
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
            VideoMessage::Timeline(ev) => match ev {
                TimelineEvent::Seek(t) => {
                    self.stop_playback();
                    let total = self.timeline.total_duration();
                    self.playhead = t.clamp(0.0, total);
                    self.schedule_frame_decode(45)
                }
                TimelineEvent::SelectClip { idx, seek_t } => {
                    self.stop_playback();
                    self.selected_clip = Some(idx);
                    self.audio_selected = false;
                    self.inspector_tab = InspectorTab::Clip;
                    self.playhead = seek_t.clamp(0.0, self.timeline.total_duration());
                    self.sync_trim_inputs();
                    self.schedule_frame_decode(40)
                }
                TimelineEvent::TrimClip {
                    idx,
                    new_in,
                    new_out,
                } => {
                    self.stop_playback();
                    if !self.trim_undo_saved {
                        self.push_undo();
                        self.trim_undo_saved = true;
                    }
                    self.timeline.trim_clip_edges(idx, new_in, new_out);
                    let total = self.timeline.total_duration();
                    self.playhead = self.playhead.clamp(0.0, total);
                    self.sync_trim_inputs();
                    self.schedule_frame_decode(60)
                }
                TimelineEvent::TrimCommit => {
                    self.trim_undo_saved = false;
                    self.schedule_frame_decode(0)
                }
                TimelineEvent::SelectAudioTrack => {
                    self.audio_selected = true;
                    self.inspector_tab = InspectorTab::Clip;
                    Task::none()
                }
                TimelineEvent::ScrollBy(dx) => {
                    self.timeline_scroll = (self.timeline_scroll + dx).max(0.0);
                    Task::none()
                }
            },
            VideoMessage::Canvas(ev) => {
                let Some(idx) = self.selected_clip else {
                    return Task::none();
                };
                match ev {
                    CanvasEvent::CropChanged(rect) if self.viewer_mode == ViewerMode::Crop => {
                        if let Some(c) = self.timeline.clips.get_mut(idx) {
                            c.crop = Some(rect);
                        }
                    }
                    CanvasEvent::RedactBoxAdded(rect) if self.viewer_mode == ViewerMode::Blur => {
                        self.push_undo();
                        if let Some(c) = self.timeline.clips.get_mut(idx) {
                            c.blurs.push(BlurRegion {
                                x: rect[0],
                                y: rect[1],
                                w: rect[2],
                                h: rect[3],
                                delogo: self.blur_is_delogo,
                            });
                        }
                    }
                    _ => {}
                }
                Task::none()
            }
            VideoMessage::TogglePlay => {
                if self.timeline.clips.is_empty() {
                    return Task::none();
                }
                if self.player.is_playing() {
                    self.stop_playback();
                    return self.schedule_frame_decode(0);
                }
                let total = self.timeline.total_duration();
                if self.playhead >= total - 0.12 {
                    self.playhead = 0.0;
                }
                if let Err(e) = self.player.start(&self.timeline, self.playhead) {
                    self.notice = Some((e, true));
                } else {
                    self.notice = None;
                }
                Task::none()
            }
            VideoMessage::Nudge(delta) => {
                if self.timeline.clips.is_empty() {
                    return Task::none();
                }
                self.stop_playback();
                let total = self.timeline.total_duration();
                self.playhead = (self.playhead + delta).clamp(0.0, total);
                self.schedule_frame_decode(30)
            }
            VideoMessage::SplitAtPlayhead => {
                if self.timeline.clips.is_empty() {
                    return Task::none();
                }
                self.stop_playback();
                self.push_undo();
                if let Some(right_idx) = self.timeline.split_at(self.playhead) {
                    self.selected_clip = Some(right_idx);
                    self.audio_selected = false;
                    self.sync_trim_inputs();
                } else {
                    self.undo_stack.pop();
                }
                Task::none()
            }
            VideoMessage::DeleteSelected => {
                let Some(idx) = self.selected_clip else {
                    return Task::none();
                };
                self.stop_playback();
                self.push_undo();
                self.timeline.delete_clip(idx);
                if self.timeline.clips.is_empty() {
                    self.selected_clip = None;
                    self.playhead = 0.0;
                    self.preview_handle = None;
                    self.preview_size = (0, 0);
                    self.sync_trim_inputs();
                    return Task::none();
                }
                let new_idx = idx.min(self.timeline.clips.len() - 1);
                self.selected_clip = Some(new_idx);
                self.playhead = self.playhead.clamp(0.0, self.timeline.total_duration());
                self.sync_trim_inputs();
                self.schedule_frame_decode(0)
            }
            VideoMessage::MoveSelected(delta) => {
                let Some(idx) = self.selected_clip else {
                    return Task::none();
                };
                self.stop_playback();
                self.push_undo();
                if let Some(new_idx) = self.timeline.move_clip(idx, delta) {
                    self.selected_clip = Some(new_idx);
                    return self.schedule_frame_decode(0);
                } else {
                    self.undo_stack.pop();
                }
                Task::none()
            }
            VideoMessage::Undo => {
                let Some(snap) = self.undo_stack.pop() else {
                    return Task::none();
                };
                self.stop_playback();
                self.redo_stack.push(UndoSnap {
                    timeline: self.timeline.clone(),
                    selected_clip: self.selected_clip,
                    playhead: self.playhead,
                });
                self.timeline = snap.timeline;
                self.selected_clip = snap.selected_clip;
                self.playhead = snap.playhead;
                self.sync_trim_inputs();
                self.schedule_frame_decode(0)
            }
            VideoMessage::Redo => {
                let Some(snap) = self.redo_stack.pop() else {
                    return Task::none();
                };
                self.stop_playback();
                self.undo_stack.push(UndoSnap {
                    timeline: self.timeline.clone(),
                    selected_clip: self.selected_clip,
                    playhead: self.playhead,
                });
                self.timeline = snap.timeline;
                self.selected_clip = snap.selected_clip;
                self.playhead = snap.playhead;
                self.sync_trim_inputs();
                self.schedule_frame_decode(0)
            }
            VideoMessage::ClearAll => {
                if self.exporting {
                    return Task::none();
                }
                self.stop_playback();
                self.timeline = VideoTimeline::default();
                self.filmstrips.clear();
                self.selected_clip = None;
                self.audio_selected = false;
                self.playhead = 0.0;
                self.preview_handle = None;
                self.preview_size = (0, 0);
                self.undo_stack.clear();
                self.redo_stack.clear();
                self.last_output = None;
                self.notice = None;
                self.sync_trim_inputs();
                Task::none()
            }
            VideoMessage::GrabFrame => {
                let Some((idx, src_t)) = self.timeline.locate_at(self.playhead) else {
                    return Task::none();
                };
                let clip = self.timeline.clips[idx].clone();
                let Some(src) = self.timeline.sources.get(clip.source_idx).cloned() else {
                    return Task::none();
                };
                let out_dir = self.output_dir();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            video_tools::grab_frame_png(&src, &clip, src_t, &out_dir)
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()))
                    },
                    VideoMessage::FrameGrabbed,
                )
            }
            VideoMessage::FrameGrabbed(res) => {
                match res {
                    Ok(p) => {
                        self.last_output = Some(p.clone());
                        self.notice = Some((
                            p.file_name().unwrap_or_default().to_string_lossy().to_string(),
                            false,
                        ));
                    }
                    Err(e) => self.notice = Some((e, true)),
                }
                Task::none()
            }
            VideoMessage::SetInspectorTab(tab) => {
                self.inspector_tab = tab;
                Task::none()
            }
            VideoMessage::SetViewerMode(mode) => {
                self.stop_playback();
                self.viewer_mode = mode;
                if mode == ViewerMode::Crop {
                    if let Some(idx) = self.selected_clip {
                        if let Some(c) = self.timeline.clips.get_mut(idx) {
                            if c.crop.is_none() {
                                c.crop = Some([0.05, 0.05, 0.9, 0.9]);
                            }
                        }
                    }
                }
                self.schedule_frame_decode(0)
            }
            VideoMessage::InInputChanged(s) => {
                self.in_str = s;
                Task::none()
            }
            VideoMessage::OutInputChanged(s) => {
                self.out_str = s;
                Task::none()
            }
            VideoMessage::ApplyTrimInputs => {
                let Some(idx) = self.selected_clip else {
                    return Task::none();
                };
                let ni = video_tools::parse_timecode(&self.in_str);
                let no = video_tools::parse_timecode(&self.out_str);
                if let (Some(a), Some(b)) = (ni, no) {
                    self.stop_playback();
                    self.push_undo();
                    self.timeline.trim_clip_edges(idx, a, b);
                    self.playhead = self.playhead.clamp(0.0, self.timeline.total_duration());
                    self.sync_trim_inputs();
                    return self.schedule_frame_decode(0);
                }
                Task::none()
            }
            VideoMessage::RotateClip(deg) => {
                let Some(idx) = self.selected_clip else {
                    return Task::none();
                };
                self.stop_playback();
                self.push_undo();
                if let Some(c) = self.timeline.clips.get_mut(idx) {
                    c.rotate_deg = ((c.rotate_deg as i32 + deg).rem_euclid(360)) as u16;
                    c.crop = None;
                    c.blurs.clear();
                }
                self.schedule_frame_decode(0)
            }
            VideoMessage::FlipH => {
                let Some(idx) = self.selected_clip else {
                    return Task::none();
                };
                self.stop_playback();
                self.push_undo();
                if let Some(c) = self.timeline.clips.get_mut(idx) {
                    c.flip_h = !c.flip_h;
                }
                self.schedule_frame_decode(0)
            }
            VideoMessage::FlipV => {
                let Some(idx) = self.selected_clip else {
                    return Task::none();
                };
                self.stop_playback();
                self.push_undo();
                if let Some(c) = self.timeline.clips.get_mut(idx) {
                    c.flip_v = !c.flip_v;
                }
                self.schedule_frame_decode(0)
            }
            VideoMessage::CropAspectPicked(label) => {
                self.crop_aspect = label.clone();
                if let Some(idx) = self.selected_clip {
                    if let Some(c) = self.timeline.clips.get_mut(idx) {
                        if let Some(ratio) = aspect_from_label(&label) {
                            let (iw, ih) = self
                                .timeline
                                .sources
                                .get(c.source_idx)
                                .map(|s| video_tools::oriented_dims(s.width, s.height, c.rotate_deg))
                                .unwrap_or((16, 9));
                            let cur = c.crop.unwrap_or([0.05, 0.05, 0.9, 0.9]);
                            c.crop = Some(image_canvas::snap_crop_to_aspect(cur, ratio, iw, ih));
                        }
                    }
                }
                Task::none()
            }
            VideoMessage::ResetCrop => {
                if let Some(idx) = self.selected_clip {
                    self.push_undo();
                    if let Some(c) = self.timeline.clips.get_mut(idx) {
                        c.crop = None;
                    }
                }
                self.viewer_mode = ViewerMode::Preview;
                Task::none()
            }
            VideoMessage::SetBlurDelogo(delogo) => {
                self.blur_is_delogo = delogo;
                Task::none()
            }
            VideoMessage::ClearBlurs => {
                if let Some(idx) = self.selected_clip {
                    self.push_undo();
                    if let Some(c) = self.timeline.clips.get_mut(idx) {
                        c.blurs.clear();
                    }
                }
                Task::none()
            }
            VideoMessage::SpeedPicked(label) => {
                let Some(idx) = self.selected_clip else {
                    return Task::none();
                };
                let spd: f32 = label.trim_end_matches('x').parse().unwrap_or(1.0);
                self.stop_playback();
                self.push_undo();
                if let Some(c) = self.timeline.clips.get_mut(idx) {
                    c.speed = spd.clamp(0.25, 4.0);
                }
                self.playhead = self.playhead.clamp(0.0, self.timeline.total_duration());
                Task::none()
            }
            VideoMessage::VolumeChanged(v) => {
                if let Some(idx) = self.selected_clip {
                    if let Some(c) = self.timeline.clips.get_mut(idx) {
                        c.volume = v.clamp(0.0, 2.0);
                    }
                }
                Task::none()
            }
            VideoMessage::ToggleMute => {
                if let Some(idx) = self.selected_clip {
                    self.push_undo();
                    if let Some(c) = self.timeline.clips.get_mut(idx) {
                        c.muted = !c.muted;
                    }
                }
                Task::none()
            }
            VideoMessage::AudioVolumeChanged(v) => {
                if let Some(ref mut a) = self.timeline.audio_track {
                    a.volume = v.clamp(0.0, 2.0);
                }
                Task::none()
            }
            VideoMessage::ToggleAudioMute => {
                if let Some(ref mut a) = self.timeline.audio_track {
                    a.muted = !a.muted;
                }
                Task::none()
            }
            VideoMessage::ToggleAudioLoop(v) => {
                if let Some(ref mut a) = self.timeline.audio_track {
                    a.loop_to_fit = v;
                }
                Task::none()
            }
            VideoMessage::RemoveAudioTrack => {
                self.stop_playback();
                self.push_undo();
                self.timeline.audio_track = None;
                self.audio_selected = false;
                Task::none()
            }
            VideoMessage::FormatPicked(fmt) => {
                self.export_opts.format = fmt.to_ascii_lowercase();
                Task::none()
            }
            VideoMessage::ResolutionPicked(label) => {
                self.export_opts.resolution = match label.as_str() {
                    "1080p" => VideoResolution::P1080,
                    "720p" => VideoResolution::P720,
                    "480p" => VideoResolution::P480,
                    _ => VideoResolution::Original,
                };
                Task::none()
            }
            VideoMessage::LoopChanged(s) => {
                let n = s.trim_end_matches('x').parse::<u8>().unwrap_or(1).clamp(1, 8);
                self.export_opts.loop_count = n;
                Task::none()
            }
            VideoMessage::TargetMbPreset(opt) => {
                self.export_opts.target_mb = opt;
                self.target_mb_str = opt.map(|v| format!("{:.0}", v)).unwrap_or_default();
                Task::none()
            }
            VideoMessage::TargetMbInput(s) => {
                self.target_mb_str = s.clone();
                let trimmed = s.trim();
                self.export_opts.target_mb = if trimmed.is_empty() {
                    None
                } else {
                    trimmed.parse::<f32>().ok().filter(|v| v.is_finite() && *v > 0.0)
                };
                Task::none()
            }
            VideoMessage::ToggleFrameAccurate(v) => {
                self.export_opts.frame_accurate = v;
                Task::none()
            }
            VideoMessage::StartExport => {
                if self.exporting || self.timeline.clips.is_empty() {
                    return Task::none();
                }
                self.stop_playback();
                self.exporting = true;
                self.export_session = self.export_session.wrapping_add(1);
                let session = self.export_session;
                self.export_pct = 0.0;
                self.export_stage = "Starting…".into();
                self.notice = None;
                let cancel = Arc::new(AtomicBool::new(false));
                self.export_cancel = Some(Arc::clone(&cancel));
                let core = Arc::clone(&self.core);
                let tl = self.timeline.clone();
                let opts = self.export_opts.clone();
                let out_dir = self.output_dir();
                Task::perform(
                    async move {
                        let res = tokio::task::spawn_blocking(move || {
                            video_tools::export_timeline(&core, session, &tl, &opts, &out_dir, &cancel)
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
            VideoMessage::DismissNotice => Task::none(),
            VideoMessage::ZoomIn => {
                self.timeline_zoom = (self.timeline_zoom * 1.4).min(10.0);
                Task::none()
            }
            VideoMessage::ZoomOut => {
                self.timeline_zoom = (self.timeline_zoom / 1.4).max(1.0);
                if self.timeline_zoom <= 1.01 {
                    self.timeline_scroll = 0.0;
                }
                Task::none()
            }
            VideoMessage::ZoomReset => {
                self.timeline_zoom = 1.0;
                self.timeline_scroll = 0.0;
                Task::none()
            }
        }
    }

    pub fn view(
        &self,
        p: theme::Palette,
        dark: bool,
        drag_hover: bool,
        lang: Lang,
    ) -> Element<'_, VideoMessage> {
        if self.timeline.clips.is_empty() {
            let ready = video_tools::ffmpeg_ready();
            let mut drop_col = column![
                icons::video(26.0, p.muted),
                text(lang.pick(
                    "Drop videos here to edit",
                    "Kéo thả video vào đây để chỉnh sửa",
                ))
                .size(14.5)
                .color(p.text),
                text(lang.pick(
                    "Timeline cut · Split & ripple delete · Crop · Rotate · Blur/Delogo · Speed · Audio A2 · Target MB",
                    "Timeline cắt đoạn · Dao cắt & xóa nối liền · Crop · Xoay · Che logo · Tốc độ · Nhạc nền A2 · Nén MB",
                ))
                .size(11.5)
                .color(p.muted),
                space::vertical().height(6),
                button(text(lang.pick("Choose Video", "Chọn video")).size(12.5))
                    .on_press_maybe(ready.then_some(VideoMessage::PickVideos))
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
            return container(drop_col)
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .style(theme::dropzone_style(p, drag_hover))
                .into();
        }

        // Top toolbar
        let top_bar = row![
            button(
                row![icons::video(13.0, p.text), text(lang.pick("Add Clip", "Thêm video")).size(11.5)]
                    .spacing(6)
                    .align_y(Alignment::Center)
            )
            .on_press(VideoMessage::PickVideos)
            .padding(Padding::from([5, 10]))
            .style(theme::secondary_btn_style(p)),
            button(
                row![icons::music(13.0, p.text), text(lang.pick("Audio (A2)", "Nhạc nền (A2)")).size(11.5)]
                    .spacing(6)
                    .align_y(Alignment::Center)
            )
            .on_press(VideoMessage::PickAudio)
            .padding(Padding::from([5, 10]))
            .style(theme::secondary_btn_style(p)),
            space::horizontal(),
            button(icons::undo(13.5, p.text))
                .on_press_maybe((!self.undo_stack.is_empty()).then_some(VideoMessage::Undo))
                .padding(Padding::from([5, 8]))
                .style(theme::ghost_btn_style(p)),
            button(icons::redo(13.5, p.text))
                .on_press_maybe((!self.redo_stack.is_empty()).then_some(VideoMessage::Redo))
                .padding(Padding::from([5, 8]))
                .style(theme::ghost_btn_style(p)),
            button(text(lang.pick("Clear", "Xóa hết")).size(11.5).color(p.error_fg))
                .on_press_maybe((!self.exporting).then_some(VideoMessage::ClearAll))
                .padding(Padding::from([5, 10]))
                .style(theme::ghost_btn_style(p)),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        // Viewer canvas
        let active_clip: Option<&VideoClip> =
            self.selected_clip.and_then(|i| self.timeline.clips.get(i));
        let canvas_mode = match (self.viewer_mode, active_clip) {
            (ViewerMode::Crop, Some(c)) => CanvasMode::Crop {
                rect: c.crop.unwrap_or([0.05, 0.05, 0.9, 0.9]),
                aspect: aspect_from_label(&self.crop_aspect),
                circle: false,
            },
            (ViewerMode::Blur, Some(c)) => CanvasMode::Redact {
                boxes: c.blurs.iter().map(|b| [b.x, b.y, b.w, b.h]).collect(),
            },
            _ => CanvasMode::Preview,
        };
        let viewer_area: Element<'_, VideoMessage> = if let Some(ref handle) = self.preview_handle {
            let (pw, ph) = self.preview_size;
            container(
                image_canvas::interactive_canvas_ex(
                    handle.clone(),
                    pw,
                    ph,
                    canvas_mode,
                    1.0,
                    [0.0, 0.0],
                    dark,
                )
                .map(VideoMessage::Canvas),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .style(theme::card_style(p))
            .into()
        } else {
            container(text(lang.pick("Loading frame…", "Đang tải khung hình…")).size(12.0).color(p.muted))
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .style(theme::card_style(p))
                .into()
        };

        // Viewer transport bar
        let total = self.timeline.total_duration();
        let playing = self.player.is_playing();
        let transport = row![
            button(if playing {
                icons::pause(13.5, p.primary_fg)
            } else {
                icons::play(13.5, p.primary_fg)
            })
            .on_press(VideoMessage::TogglePlay)
            .padding(Padding::from([6, 10]))
            .style(theme::primary_btn_style(p)),
            text(format!(
                "{} / {}",
                video_tools::format_timecode(self.playhead),
                video_tools::format_timecode(total)
            ))
            .size(11.5)
            .color(p.text),
            tip_btn(
                button(icons::scissors(13.5, p.text))
                    .on_press(VideoMessage::SplitAtPlayhead)
                    .padding(Padding::from([5, 8]))
                    .style(theme::secondary_btn_style(p)),
                lang.pick("Split at playhead (S)", "Cắt đôi tại vạch đỏ (S)"),
                p,
            ),
            tip_btn(
                button(icons::trash(13.5, p.error_fg))
                    .on_press_maybe(self.selected_clip.is_some().then_some(VideoMessage::DeleteSelected))
                    .padding(Padding::from([5, 8]))
                    .style(theme::secondary_btn_style(p)),
                lang.pick("Delete clip (Del)", "Xóa đoạn chọn (Del)"),
                p,
            ),
            tip_btn(
                button(icons::camera(13.5, p.text))
                    .on_press(VideoMessage::GrabFrame)
                    .padding(Padding::from([5, 8]))
                    .style(theme::secondary_btn_style(p)),
                lang.pick("Save current frame (PNG)", "Chụp khung hình hiện tại (PNG)"),
                p,
            ),
            space::horizontal(),
            button(text(lang.pick("View", "Xem")).size(11.0))
                .on_press(VideoMessage::SetViewerMode(ViewerMode::Preview))
                .padding(Padding::from([4, 8]))
                .style(theme::filter_btn_style(p, self.viewer_mode == ViewerMode::Preview)),
            button(text("Crop").size(11.0))
                .on_press(VideoMessage::SetViewerMode(ViewerMode::Crop))
                .padding(Padding::from([4, 8]))
                .style(theme::filter_btn_style(p, self.viewer_mode == ViewerMode::Crop)),
            button(text(lang.pick("Blur / Logo", "Che logo")).size(11.0))
                .on_press(VideoMessage::SetViewerMode(ViewerMode::Blur))
                .padding(Padding::from([4, 8]))
                .style(theme::filter_btn_style(p, self.viewer_mode == ViewerMode::Blur)),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        let viewer_col = column![viewer_area, transport].spacing(8).width(Length::FillPortion(3)).height(Length::Fill);

        // Inspector sidebar
        let inspector = self.view_inspector(p, lang);

        let mid_row = row![viewer_col, inspector]
            .spacing(12)
            .width(Length::Fill)
            .height(Length::Fill);

        // Timeline bar
        let tl_header = row![
            text(lang.pick("Timeline", "Dòng thời gian")).size(11.5).color(p.muted),
            space::horizontal(),
            button(text("-").size(11.5))
                .on_press(VideoMessage::ZoomOut)
                .padding(Padding::from([2, 8]))
                .style(theme::ghost_btn_style(p)),
            button(text(format!("{:.0}%", self.timeline_zoom * 100.0)).size(11.0))
                .on_press(VideoMessage::ZoomReset)
                .padding(Padding::from([2, 8]))
                .style(theme::ghost_btn_style(p)),
            button(text("+").size(11.5))
                .on_press(VideoMessage::ZoomIn)
                .padding(Padding::from([2, 8]))
                .style(theme::ghost_btn_style(p)),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        let tl_canvas = video_timeline::timeline_canvas(
            &self.timeline,
            &self.filmstrips,
            self.playhead,
            self.selected_clip,
            self.audio_selected,
            self.timeline_zoom,
            self.timeline_scroll,
            p,
            dark,
            lang,
        )
        .map(VideoMessage::Timeline);

        let tl_box = container(column![tl_header, tl_canvas].spacing(6))
            .padding(10)
            .width(Length::Fill)
            .style(theme::card_style(p));

        column![top_bar, mid_row, tl_box]
            .spacing(10)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn view_inspector(&self, p: theme::Palette, lang: Lang) -> Element<'_, VideoMessage> {
        let tabs = row![
            button(text("Clip").size(11.5))
                .on_press(VideoMessage::SetInspectorTab(InspectorTab::Clip))
                .padding(Padding::from([5, 12]))
                .width(Length::Fill)
                .style(theme::filter_btn_style(p, self.inspector_tab == InspectorTab::Clip)),
            button(text(lang.pick("Export", "Xuất tệp")).size(11.5))
                .on_press(VideoMessage::SetInspectorTab(InspectorTab::Export))
                .padding(Padding::from([5, 12]))
                .width(Length::Fill)
                .style(theme::filter_btn_style(p, self.inspector_tab == InspectorTab::Export)),
        ]
        .spacing(6);

        let mut body = Column::new().spacing(10).width(Length::Fill);

        match self.inspector_tab {
            InspectorTab::Clip => {
                if let Some(idx) = self.selected_clip {
                    if let Some(clip) = self.timeline.clips.get(idx) {
                        let can_left = idx > 0;
                        let can_right = idx + 1 < self.timeline.clips.len();
                        body = body
                            .push(
                                row![
                                    text(lang.pick("Order", "Thứ tự")).size(11.5).color(p.muted).width(Length::Fill),
                                    button(text("←").size(11.5))
                                        .on_press_maybe(can_left.then_some(VideoMessage::MoveSelected(-1)))
                                        .padding(Padding::from([3, 9]))
                                        .style(theme::secondary_btn_style(p)),
                                    button(text("→").size(11.5))
                                        .on_press_maybe(can_right.then_some(VideoMessage::MoveSelected(1)))
                                        .padding(Padding::from([3, 9]))
                                        .style(theme::secondary_btn_style(p)),
                                ]
                                .spacing(6)
                                .align_y(Alignment::Center),
                            )
                            .push(text(lang.pick("Trim (MM:SS.d)", "Cắt mốc (MM:SS.d)")).size(11.5).color(p.muted))
                            .push(
                                row![
                                    text_input("00:00.0", &self.in_str)
                                        .on_input(VideoMessage::InInputChanged)
                                        .on_submit(VideoMessage::ApplyTrimInputs)
                                        .size(11.5)
                                        .padding(Padding::from([5, 8]))
                                        .width(Length::Fill)
                                        .style(theme::input_style(p)),
                                    text_input("00:00.0", &self.out_str)
                                        .on_input(VideoMessage::OutInputChanged)
                                        .on_submit(VideoMessage::ApplyTrimInputs)
                                        .size(11.5)
                                        .padding(Padding::from([5, 8]))
                                        .width(Length::Fill)
                                        .style(theme::input_style(p)),
                                    button(text("OK").size(11.0))
                                        .on_press(VideoMessage::ApplyTrimInputs)
                                        .padding(Padding::from([5, 8]))
                                        .style(theme::secondary_btn_style(p)),
                                ]
                                .spacing(5),
                            )
                            .push(text(lang.pick("Transform", "Xoay & Lật")).size(11.5).color(p.muted))
                            .push(
                                row![
                                    button(text("⟲ 90°").size(11.0))
                                        .on_press(VideoMessage::RotateClip(-90))
                                        .padding(Padding::from([4, 8]))
                                        .style(theme::secondary_btn_style(p)),
                                    button(text("⟳ 90°").size(11.0))
                                        .on_press(VideoMessage::RotateClip(90))
                                        .padding(Padding::from([4, 8]))
                                        .style(theme::secondary_btn_style(p)),
                                    button(text(lang.pick("Flip H", "Lật ngang")).size(11.0))
                                        .on_press(VideoMessage::FlipH)
                                        .padding(Padding::from([4, 8]))
                                        .style(theme::filter_btn_style(p, clip.flip_h)),
                                    button(text(lang.pick("Flip V", "Lật dọc")).size(11.0))
                                        .on_press(VideoMessage::FlipV)
                                        .padding(Padding::from([4, 8]))
                                        .style(theme::filter_btn_style(p, clip.flip_v)),
                                ]
                                .spacing(5),
                            );

                        // Crop aspect controls
                        let aspects: Vec<String> = ["Free", "16:9", "9:16", "1:1", "4:3", "4:5"]
                            .iter()
                            .map(|s| s.to_string())
                            .collect();
                        body = body.push(
                            row![
                                text("Crop").size(11.5).color(p.muted).width(Length::Fill),
                                pick_list(aspects, Some(self.crop_aspect.clone()), VideoMessage::CropAspectPicked)
                                    .text_size(11.0)
                                    .padding(Padding::from([4, 8]))
                                    .width(92)
                                    .style(theme::pick_style(p))
                                    .menu_style(theme::menu_style(p)),
                                button(text(lang.pick("Reset", "Bỏ")).size(11.0))
                                    .on_press_maybe(clip.crop.is_some().then_some(VideoMessage::ResetCrop))
                                    .padding(Padding::from([4, 8]))
                                    .style(theme::ghost_btn_style(p)),
                            ]
                            .spacing(6)
                            .align_y(Alignment::Center),
                        );

                        // Blur / Remove Logo controls
                        body = body.push(
                            row![
                                button(text(lang.pick("Blur", "Làm mờ")).size(11.0))
                                    .on_press(VideoMessage::SetBlurDelogo(false))
                                    .padding(Padding::from([4, 8]))
                                    .style(theme::filter_btn_style(p, !self.blur_is_delogo)),
                                button(text(lang.pick("Delogo", "Xóa logo")).size(11.0))
                                    .on_press(VideoMessage::SetBlurDelogo(true))
                                    .padding(Padding::from([4, 8]))
                                    .style(theme::filter_btn_style(p, self.blur_is_delogo)),
                                space::horizontal(),
                                button(text(format!("{} ({})", lang.pick("Clear", "Xóa"), clip.blurs.len())).size(11.0))
                                    .on_press_maybe((!clip.blurs.is_empty()).then_some(VideoMessage::ClearBlurs))
                                    .padding(Padding::from([4, 8]))
                                    .style(theme::ghost_btn_style(p)),
                            ]
                            .spacing(5)
                            .align_y(Alignment::Center),
                        );

                        // Speed & Volume
                        let speeds: Vec<String> = ["0.25x", "0.5x", "0.75x", "1x", "1.25x", "1.5x", "2x", "3x", "4x"]
                            .iter()
                            .map(|s| s.to_string())
                            .collect();
                        let cur_spd = format_speed(clip.speed);
                        body = body
                            .push(
                                row![
                                    text(lang.pick("Speed", "Tốc độ")).size(11.5).color(p.muted).width(Length::Fill),
                                    pick_list(speeds, Some(cur_spd), VideoMessage::SpeedPicked)
                                        .text_size(11.0)
                                        .padding(Padding::from([4, 8]))
                                        .width(86)
                                        .style(theme::pick_style(p))
                                        .menu_style(theme::menu_style(p)),
                                ]
                                .align_y(Alignment::Center),
                            )
                            .push(
                                row![
                                    button(if clip.muted {
                                        icons::volume_off(13.5, p.error_fg)
                                    } else {
                                        icons::volume_on(13.5, p.text)
                                    })
                                    .on_press(VideoMessage::ToggleMute)
                                    .padding(Padding::from([3, 6]))
                                    .style(theme::ghost_btn_style(p)),
                                    text(format!("{:.0}%", clip.volume * 100.0)).size(11.5).color(p.text).width(42),
                                    slider(0.0..=2.0, clip.volume, VideoMessage::VolumeChanged)
                                        .step(0.05_f32)
                                        .style(theme::slider_style(p)),
                                ]
                                .spacing(6)
                                .align_y(Alignment::Center),
                            );
                    }
                }

                // Track A2 card section
                if let Some(ref a2) = self.timeline.audio_track {
                    body = body
                        .push(container(space::horizontal()).height(1).width(Length::Fill).style(theme::divider_style(p)))
                        .push(
                            row![
                                text(format!("A2 · {}", a2.name)).size(11.5).color(p.text).width(Length::Fill),
                                button(icons::close(12.0, p.error_fg))
                                    .on_press(VideoMessage::RemoveAudioTrack)
                                    .padding(Padding::from([3, 6]))
                                    .style(theme::ghost_btn_style(p)),
                            ]
                            .align_y(Alignment::Center),
                        )
                        .push(
                            row![
                                button(if a2.muted {
                                    icons::volume_off(13.0, p.error_fg)
                                } else {
                                    icons::volume_on(13.0, p.text)
                                })
                                .on_press(VideoMessage::ToggleAudioMute)
                                .padding(Padding::from([3, 6]))
                                .style(theme::ghost_btn_style(p)),
                                text(format!("{:.0}%", a2.volume * 100.0)).size(11.0).color(p.text).width(40),
                                slider(0.0..=2.0, a2.volume, VideoMessage::AudioVolumeChanged)
                                    .step(0.05_f32)
                                    .style(theme::slider_style(p)),
                            ]
                            .spacing(6)
                            .align_y(Alignment::Center),
                        )
                        .push(
                            checkbox(a2.loop_to_fit)
                                .label(lang.pick("Loop audio to fit video", "Lặp nhạc phủ hết video"))
                                .on_toggle(VideoMessage::ToggleAudioLoop)
                                .style(theme::checkbox_style(p))
                                .text_size(11.5),
                        );
                }
            }
            InspectorTab::Export => {
                let fmts: Vec<String> = ["MP4", "MKV", "WebM", "MOV"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect();
                let res_opts: Vec<String> = VideoResolution::ALL
                    .iter()
                    .map(|r| match lang {
                        Lang::Vi => r.label_vi().to_string(),
                        Lang::En => r.label_en().to_string(),
                    })
                    .collect();
                let cur_res = match lang {
                    Lang::Vi => self.export_opts.resolution.label_vi().to_string(),
                    Lang::En => self.export_opts.resolution.label_en().to_string(),
                };
                let loops: Vec<String> = (1..=8).map(|n| format!("{}x", n)).collect();
                let fast_copy = self.timeline.can_fast_copy(&self.export_opts);

                body = body
                    .push(
                        row![
                            text(lang.pick("Format", "Định dạng")).size(11.5).color(p.muted).width(Length::Fill),
                            pick_list(
                                fmts,
                                Some(self.export_opts.format.to_uppercase()),
                                VideoMessage::FormatPicked,
                            )
                            .text_size(11.5)
                            .padding(Padding::from([4, 9]))
                            .width(105)
                            .style(theme::pick_style(p))
                            .menu_style(theme::menu_style(p)),
                        ]
                        .align_y(Alignment::Center),
                    )
                    .push(
                        row![
                            text(lang.pick("Resolution", "Độ phân giải")).size(11.5).color(p.muted).width(Length::Fill),
                            pick_list(res_opts, Some(cur_res), VideoMessage::ResolutionPicked)
                                .text_size(11.5)
                                .padding(Padding::from([4, 9]))
                                .width(105)
                                .style(theme::pick_style(p))
                                .menu_style(theme::menu_style(p)),
                        ]
                        .align_y(Alignment::Center),
                    )
                    .push(
                        row![
                            text(lang.pick("Loop", "Lặp video")).size(11.5).color(p.muted).width(Length::Fill),
                            pick_list(
                                loops,
                                Some(format!("{}x", self.export_opts.loop_count)),
                                VideoMessage::LoopChanged,
                            )
                            .text_size(11.5)
                            .padding(Padding::from([4, 9]))
                            .width(74)
                            .style(theme::pick_style(p))
                            .menu_style(theme::menu_style(p)),
                        ]
                        .align_y(Alignment::Center),
                    )
                    .push(text(lang.pick("Target size (MB)", "Dung lượng mục tiêu (MB)")).size(11.5).color(p.muted))
                    .push(
                        row![
                            button(text(lang.pick("Off", "Tắt")).size(10.5))
                                .on_press(VideoMessage::TargetMbPreset(None))
                                .padding(Padding::from([3, 7]))
                                .style(theme::filter_btn_style(p, self.export_opts.target_mb.is_none())),
                            button(text("10").size(10.5))
                                .on_press(VideoMessage::TargetMbPreset(Some(10.0)))
                                .padding(Padding::from([3, 7]))
                                .style(theme::filter_btn_style(p, self.export_opts.target_mb == Some(10.0))),
                            button(text("25").size(10.5))
                                .on_press(VideoMessage::TargetMbPreset(Some(25.0)))
                                .padding(Padding::from([3, 7]))
                                .style(theme::filter_btn_style(p, self.export_opts.target_mb == Some(25.0))),
                            button(text("50").size(10.5))
                                .on_press(VideoMessage::TargetMbPreset(Some(50.0)))
                                .padding(Padding::from([3, 7]))
                                .style(theme::filter_btn_style(p, self.export_opts.target_mb == Some(50.0))),
                            text_input("MB", &self.target_mb_str)
                                .on_input(VideoMessage::TargetMbInput)
                                .size(11.0)
                                .padding(Padding::from([4, 6]))
                                .width(Length::Fill)
                                .style(theme::input_style(p)),
                        ]
                        .spacing(4)
                        .align_y(Alignment::Center),
                    )
                    .push(
                        checkbox(self.export_opts.frame_accurate)
                            .label(lang.pick(
                                "Frame-accurate cut (re-encode)",
                                "Cắt chính xác từng khung hình",
                            ))
                            .on_toggle(VideoMessage::ToggleFrameAccurate)
                            .style(theme::checkbox_style(p))
                            .text_size(11.5),
                    )
                    .push(
                        text(if fast_copy {
                            lang.pick("Mode: Fast copy (lossless, ~1s)", "Chế độ: Cắt nhanh nguyên bản (~1 giây)")
                        } else {
                            lang.pick("Mode: Smart re-encode (GPU/CPU)", "Chế độ: Render thông minh (GPU/CPU)")
                        })
                        .size(11.0)
                        .color(if fast_copy { p.success } else { p.muted }),
                    );

                if self.exporting {
                    body = body
                        .push(
                            row![
                                text(format!("{} {:.0}%", self.export_stage, self.export_pct))
                                    .size(11.5)
                                    .color(p.text)
                                    .width(Length::Fill),
                                button(text(lang.pick("Cancel", "Hủy")).size(11.0))
                                    .on_press(VideoMessage::CancelExport)
                                    .padding(Padding::from([4, 9]))
                                    .style(theme::secondary_btn_style(p)),
                            ]
                            .align_y(Alignment::Center),
                        )
                        .push(
                            progress_bar(0.0..=100.0, self.export_pct)
                                .girth(5.0)
                                .style(theme::progress_style(p)),
                        );
                } else {
                    body = body.push(
                        button(text(lang.pick("Export Video", "Xuất video")).size(12.5))
                            .on_press(VideoMessage::StartExport)
                            .padding(Padding::from([8, 16]))
                            .width(Length::Fill)
                            .style(theme::primary_btn_style(p)),
                    );
                }

                if let Some(ref out_p) = self.last_output {
                    let s_path = out_p.to_string_lossy().to_string();
                    body = body.push(
                        row![
                            button(text(lang.pick("Open file", "Mở tệp")).size(11.0))
                                .on_press(VideoMessage::OpenFile(s_path.clone()))
                                .padding(Padding::from([5, 9]))
                                .style(theme::secondary_btn_style(p)),
                            button(text(lang.pick("Open folder", "Mở thư mục")).size(11.0))
                                .on_press(VideoMessage::OpenPath(s_path))
                                .padding(Padding::from([5, 9]))
                                .style(theme::secondary_btn_style(p)),
                        ]
                        .spacing(6),
                    );
                }
            }
        }

        if let Some((ref msg, is_err)) = self.notice {
            body = body.push(
                text(msg.as_str())
                    .size(11.0)
                    .color(if is_err { p.error_fg } else { p.success }),
            );
        }

        container(
            column![
                tabs,
                scrollable(body)
                    .height(Length::Fill)
                    .direction(theme::hidden_scroll_dir())
                    .style(theme::scroll_style(p)),
            ]
            .spacing(10)
            .width(Length::Fill)
            .height(Length::Fill),
        )
        .padding(12)
        .width(292)
        .height(Length::Fill)
        .style(theme::card_style(p))
        .into()
    }
}

fn format_speed(spd: f32) -> String {
    if (spd - 1.0).abs() < 0.01 {
        "1x".into()
    } else if (spd - 2.0).abs() < 0.01 {
        "2x".into()
    } else if (spd - 3.0).abs() < 0.01 {
        "3x".into()
    } else if (spd - 4.0).abs() < 0.01 {
        "4x".into()
    } else if (spd - 0.5).abs() < 0.01 {
        "0.5x".into()
    } else if (spd - 0.25).abs() < 0.01 {
        "0.25x".into()
    } else if (spd - 0.75).abs() < 0.01 {
        "0.75x".into()
    } else if (spd - 1.25).abs() < 0.01 {
        "1.25x".into()
    } else if (spd - 1.5).abs() < 0.01 {
        "1.5x".into()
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
        "4:5" => Some(4.0 / 5.0),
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
        tooltip::Position::Top,
    )
    .into()
}
