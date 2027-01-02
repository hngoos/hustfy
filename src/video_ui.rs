use crate::icons;
use crate::theme;
use crate::video_player::VideoPlayer;
use crate::video_timeline::{self, TimelineEvent, TimelineTool};
use crate::video_viewer::{self, ViewerEvent, ViewerOverlay};
use hustfy_lib::downloader;
use hustfy_lib::i18n::Lang;
use hustfy_lib::state::AppCore;
use hustfy_lib::video_tools::{
    self, BlurRegion, VideoExportOpts, VideoResolution, VideoSource, VideoTimeline,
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
pub enum RightTab {
    Source,
    Properties,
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
    PickMedia,
    MediaPicked(Vec<PathBuf>),
    SourcesProbed {
        seq: u64,
        sources: Vec<VideoSource>,
        errors: Vec<String>,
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
    Viewer(ViewerEvent),

    // Top toolbar actions
    SetTool(TimelineTool),
    TogglePlay,
    Nudge(f64),
    SplitAtPlayhead,
    DeleteSelected,
    UnlinkSelected,
    MoveSelected(isize),
    Undo,
    Redo,
    ClearAll,
    GrabFrame,
    FrameGrabbed(Result<PathBuf, String>),
    TogglePreviewQuality,
    OpenExportTab,

    // Right panel & viewer mode
    SetRightTab(RightTab),
    SetViewerMode(ViewerMode),
    AppendSource(usize),
    RemoveSource(usize),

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
    AudioVolumeChanged(f32),
    ToggleAudioClipMute,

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
    NoOp,

    // Timeline zoom
    ZoomIn,
    ZoomOut,
    ZoomReset,
}

#[derive(Clone)]
struct UndoSnap {
    timeline: VideoTimeline,
    selected_clip_id: Option<u64>,
    playhead: f64,
}

const MAX_UNDO: usize = 30;

pub struct VideoWorkspace {
    core: Arc<AppCore>,
    timeline: VideoTimeline,
    filmstrips: Vec<Vec<(iced_image::Handle, u32, u32)>>,
    selected_clip_id: Option<u64>,
    tool: TimelineTool,
    playhead: f64,
    timeline_zoom: f32,
    timeline_scroll: f32,
    right_tab: RightTab,
    viewer_mode: ViewerMode,
    blur_is_delogo: bool,
    crop_aspect: String,
    half_res_preview: bool,

    preview_handle: Option<iced_image::Handle>,
    preview_size: (u32, u32),
    frame_seq: u64,
    frame_latest: Arc<AtomicU64>,
    probe_seq: u64,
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
    crop_undo_saved: bool,

    notice: Option<(String, bool)>,
    picking: bool,
}

impl VideoWorkspace {
    pub fn new(core: Arc<AppCore>) -> Self {
        Self {
            core,
            timeline: VideoTimeline::default(),
            filmstrips: Vec::new(),
            selected_clip_id: None,
            tool: TimelineTool::Select,
            playhead: 0.0,
            timeline_zoom: 1.0,
            timeline_scroll: 0.0,
            right_tab: RightTab::Source,
            viewer_mode: ViewerMode::Preview,
            blur_is_delogo: false,
            crop_aspect: "Free".into(),
            half_res_preview: false,

            preview_handle: None,
            preview_size: (0, 0),
            frame_seq: 0,
            frame_latest: Arc::new(AtomicU64::new(0)),
            probe_seq: 0,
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
            crop_undo_saved: false,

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
        let valid: Vec<PathBuf> = paths
            .into_iter()
            .filter(|p| p.is_file() && (video_tools::is_video_path(p) || video_tools::is_audio_path(p)))
            .collect();
        if valid.is_empty() {
            return Task::none();
        }
        self.update(VideoMessage::MediaPicked(valid))
    }

    pub fn handle_dropped_paths(&mut self, paths: Vec<PathBuf>) -> Task<VideoMessage> {
        self.open_with_files(paths)
    }

    pub fn shortcut_toggle_play(&mut self) -> Task<VideoMessage> {
        if self.timeline.video_clips.is_empty() && self.timeline.audio_clips.is_empty() {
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

    pub fn shortcut_select_tool(&mut self) -> Task<VideoMessage> {
        self.update(VideoMessage::SetTool(TimelineTool::Select))
    }

    pub fn shortcut_blade_tool(&mut self) -> Task<VideoMessage> {
        self.update(VideoMessage::SetTool(TimelineTool::Blade))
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
            selected_clip_id: self.selected_clip_id,
            playhead: self.playhead,
        });
        if self.undo_stack.len() > MAX_UNDO {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
    }

    fn selected_video_idx(&self) -> Option<usize> {
        let id = self.selected_clip_id?;
        self.timeline.video_clip_idx_by_id(id)
    }

    fn selected_audio_idx(&self) -> Option<usize> {
        let id = self.selected_clip_id?;
        self.timeline.audio_clip_idx_by_id(id)
    }

    fn sync_trim_inputs(&mut self) {
        if let Some(vi) = self.selected_video_idx() {
            let c = &self.timeline.video_clips[vi];
            self.in_str = video_tools::format_timecode(c.src_in);
            self.out_str = video_tools::format_timecode(c.src_out);
            return;
        }
        if let Some(ai) = self.selected_audio_idx() {
            let c = &self.timeline.audio_clips[ai];
            self.in_str = video_tools::format_timecode(c.src_in);
            self.out_str = video_tools::format_timecode(c.src_out);
            return;
        }
        self.in_str.clear();
        self.out_str.clear();
    }

    fn schedule_frame_decode(&mut self, debounce_ms: u64) -> Task<VideoMessage> {
        self.frame_seq = self.frame_seq.wrapping_add(1);
        self.frame_latest.store(self.frame_seq, Ordering::Release);
        let Some((idx, src_t)) = self.timeline.locate_video_at(self.playhead) else {
            self.preview_handle = None;
            self.preview_size = (0, 0);
            return Task::none();
        };
        let clip = &self.timeline.video_clips[idx];
        let Some(src) = self.timeline.sources.get(clip.source_idx) else {
            return Task::none();
        };
        let seq = self.frame_seq;
        let latest = Arc::clone(&self.frame_latest);
        let path = src.path.clone();
        let rot = clip.rotate_deg;
        let fh = clip.flip_h;
        let fv = clip.flip_v;
        let max_side = if self.half_res_preview { 960 } else { 1920 };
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
                    video_tools::extract_frame_rgba(&path, src_t, max_side, rot, fh, fv).ok()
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

    fn spawn_filmstrip_task(
        source_idx: usize,
        path: PathBuf,
        duration: f64,
    ) -> Task<VideoMessage> {
        let p_clone = path.clone();
        Task::perform(
            async move {
                let raw = tokio::task::spawn_blocking(move || {
                    video_tools::extract_filmstrip(&p_clone, duration, 10).unwrap_or_default()
                })
                .await
                .unwrap_or_default();
                let thumbs = raw
                    .into_iter()
                    .map(|(rgba, w, h)| (iced_image::Handle::from_rgba(w, h, rgba), w, h))
                    .collect();
                (source_idx, path, thumbs)
            },
            |(source_idx, path, thumbs)| VideoMessage::FilmstripLoaded {
                source_idx,
                path,
                thumbs,
            },
        )
    }

    pub fn update(&mut self, msg: VideoMessage) -> Task<VideoMessage> {
        match msg {
            VideoMessage::PickMedia => {
                if self.picking {
                    return Task::none();
                }
                self.picking = true;
                let mut exts: Vec<&str> = video_tools::VIDEO_EXTENSIONS.to_vec();
                exts.extend_from_slice(video_tools::AUDIO_EXTENSIONS);
                Task::perform(
                    async move {
                        let res = rfd::AsyncFileDialog::new()
                            .add_filter("Video & Audio", &exts)
                            .pick_files()
                            .await;
                        res.map(|list| list.into_iter().map(|h| h.path().to_path_buf()).collect())
                            .unwrap_or_default()
                    },
                    VideoMessage::MediaPicked,
                )
            }
            VideoMessage::MediaPicked(paths) => {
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
                                match video_tools::probe_media(&p) {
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
                    let s_idx = self.timeline.import_source(src.clone());
                    let created = self.timeline.append_source_to_timeline(s_idx);
                    if self.selected_clip_id.is_none() {
                        self.selected_clip_id = created;
                    }
                    if self.timeline.sources.len() > prev_len {
                        self.filmstrips.truncate(prev_len);
                        self.filmstrips.push(Vec::new());
                        if !src.is_audio_only {
                            strip_tasks.push(Self::spawn_filmstrip_task(
                                s_idx,
                                src.path,
                                src.duration,
                            ));
                        }
                    }
                }
                self.sync_trim_inputs();
                strip_tasks.push(self.schedule_frame_decode(0));
                Task::batch(strip_tasks)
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
                    self.schedule_frame_decode(40)
                }
                TimelineEvent::SelectClip { clip_id, seek_t } => {
                    self.stop_playback();
                    self.selected_clip_id = Some(clip_id);
                    self.playhead = seek_t.clamp(0.0, self.timeline.total_duration());
                    self.sync_trim_inputs();
                    self.schedule_frame_decode(35)
                }
                TimelineEvent::BladeSplit { clip_id, t } => {
                    self.stop_playback();
                    self.push_undo();
                    if let Some(right_id) = self.timeline.split_at(t, Some(clip_id)) {
                        self.selected_clip_id = Some(right_id);
                        self.playhead = t.clamp(0.0, self.timeline.total_duration());
                        self.sync_trim_inputs();
                        return self.schedule_frame_decode(0);
                    } else {
                        self.undo_stack.pop();
                    }
                    Task::none()
                }
                TimelineEvent::TrimClip {
                    clip_id,
                    new_in,
                    new_out,
                } => {
                    self.stop_playback();
                    if !self.trim_undo_saved {
                        self.push_undo();
                        self.trim_undo_saved = true;
                    }
                    self.timeline.trim_clip_edges(clip_id, new_in, new_out);
                    let total = self.timeline.total_duration();
                    self.playhead = self.playhead.clamp(0.0, total);
                    self.sync_trim_inputs();
                    self.schedule_frame_decode(55)
                }
                TimelineEvent::TrimCommit => {
                    self.trim_undo_saved = false;
                    self.schedule_frame_decode(0)
                }
                TimelineEvent::ToggleTrackMute(track_idx) => {
                    self.stop_playback();
                    self.timeline.toggle_audio_track_mute(track_idx);
                    Task::none()
                }
                TimelineEvent::ToggleTrackSolo(track_idx) => {
                    self.stop_playback();
                    self.timeline.toggle_audio_track_solo(track_idx);
                    Task::none()
                }
                TimelineEvent::ScrollBy(dx) => {
                    self.timeline_scroll = (self.timeline_scroll + dx).max(0.0);
                    Task::none()
                }
            },
            VideoMessage::Viewer(ev) => {
                let Some(vi) = self.selected_video_idx() else {
                    return Task::none();
                };
                match ev {
                    ViewerEvent::CropChanged(rect) if self.viewer_mode == ViewerMode::Crop => {
                        if !self.crop_undo_saved {
                            self.push_undo();
                            self.crop_undo_saved = true;
                        }
                        if let Some(c) = self.timeline.video_clips.get_mut(vi) {
                            c.crop = Some(rect);
                        }
                    }
                    ViewerEvent::CropCommit => {
                        self.crop_undo_saved = false;
                    }
                    ViewerEvent::BlurBoxAdded(rect) if self.viewer_mode == ViewerMode::Blur => {
                        self.push_undo();
                        if let Some(c) = self.timeline.video_clips.get_mut(vi) {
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
            VideoMessage::SetTool(t) => {
                self.tool = t;
                Task::none()
            }
            VideoMessage::TogglePlay => {
                if self.timeline.video_clips.is_empty() && self.timeline.audio_clips.is_empty() {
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
                if let Err(e) =
                    self.player
                        .start(&self.timeline, self.playhead, self.half_res_preview)
                {
                    self.notice = Some((e, true));
                } else {
                    self.notice = None;
                }
                Task::none()
            }
            VideoMessage::Nudge(delta) => {
                if self.timeline.video_clips.is_empty() && self.timeline.audio_clips.is_empty() {
                    return Task::none();
                }
                self.stop_playback();
                let total = self.timeline.total_duration();
                self.playhead = (self.playhead + delta).clamp(0.0, total);
                self.schedule_frame_decode(30)
            }
            VideoMessage::SplitAtPlayhead => {
                if self.timeline.video_clips.is_empty() && self.timeline.audio_clips.is_empty() {
                    return Task::none();
                }
                self.stop_playback();
                self.push_undo();
                if let Some(right_id) = self.timeline.split_at(self.playhead, None) {
                    self.selected_clip_id = Some(right_id);
                    self.sync_trim_inputs();
                } else {
                    self.undo_stack.pop();
                }
                Task::none()
            }
            VideoMessage::DeleteSelected => {
                let Some(cid) = self.selected_clip_id else {
                    return Task::none();
                };
                self.stop_playback();
                self.push_undo();
                if !self.timeline.delete_clip(cid) {
                    self.undo_stack.pop();
                    return Task::none();
                }
                self.selected_clip_id = self
                    .timeline
                    .video_clips
                    .first()
                    .map(|c| c.id)
                    .or_else(|| self.timeline.audio_clips.first().map(|c| c.id));
                let total = self.timeline.total_duration();
                self.playhead = self.playhead.clamp(0.0, total);
                self.sync_trim_inputs();
                self.schedule_frame_decode(0)
            }
            VideoMessage::UnlinkSelected => {
                let Some(cid) = self.selected_clip_id else {
                    return Task::none();
                };
                if self.timeline.is_clip_linked(cid) {
                    self.push_undo();
                    self.timeline.unlink_clip(cid);
                }
                Task::none()
            }
            VideoMessage::MoveSelected(delta) => {
                let Some(cid) = self.selected_clip_id else {
                    return Task::none();
                };
                self.stop_playback();
                self.push_undo();
                if self.timeline.move_video_clip(cid, delta).is_some() {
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
                    selected_clip_id: self.selected_clip_id,
                    playhead: self.playhead,
                });
                self.timeline = snap.timeline;
                self.selected_clip_id = snap.selected_clip_id;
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
                    selected_clip_id: self.selected_clip_id,
                    playhead: self.playhead,
                });
                self.timeline = snap.timeline;
                self.selected_clip_id = snap.selected_clip_id;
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
                self.selected_clip_id = None;
                self.playhead = 0.0;
                self.preview_handle = None;
                self.preview_size = (0, 0);
                self.undo_stack.clear();
                self.redo_stack.clear();
                self.last_output = None;
                self.notice = None;
                self.viewer_mode = ViewerMode::Preview;
                self.right_tab = RightTab::Source;
                self.sync_trim_inputs();
                Task::none()
            }
            VideoMessage::GrabFrame => {
                let Some((idx, src_t)) = self.timeline.locate_video_at(self.playhead) else {
                    return Task::none();
                };
                let clip = self.timeline.video_clips[idx].clone();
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
            VideoMessage::TogglePreviewQuality => {
                self.half_res_preview = !self.half_res_preview;
                if self.player.is_playing() {
                    let pos = self.playhead;
                    let _ = self.player.start(&self.timeline, pos, self.half_res_preview);
                    return Task::none();
                }
                self.schedule_frame_decode(0)
            }
            VideoMessage::OpenExportTab => {
                self.right_tab = RightTab::Export;
                Task::none()
            }
            VideoMessage::SetRightTab(tab) => {
                self.right_tab = tab;
                Task::none()
            }
            VideoMessage::SetViewerMode(mode) => {
                self.stop_playback();
                self.viewer_mode = mode;
                if mode == ViewerMode::Crop {
                    if let Some(vi) = self.selected_video_idx() {
                        if self.timeline.video_clips[vi].crop.is_none() {
                            self.timeline.video_clips[vi].crop = Some([0.05, 0.05, 0.9, 0.9]);
                        }
                    }
                }
                self.schedule_frame_decode(0)
            }
            VideoMessage::AppendSource(s_idx) => {
                if s_idx >= self.timeline.sources.len() {
                    return Task::none();
                }
                self.stop_playback();
                self.push_undo();
                if let Some(cid) = self.timeline.append_source_to_timeline(s_idx) {
                    self.selected_clip_id = Some(cid);
                    self.sync_trim_inputs();
                    return self.schedule_frame_decode(0);
                }
                Task::none()
            }
            VideoMessage::RemoveSource(s_idx) => {
                if s_idx >= self.timeline.sources.len() {
                    return Task::none();
                }
                self.stop_playback();
                self.push_undo();
                self.timeline.remove_source(s_idx);
                if s_idx < self.filmstrips.len() {
                    self.filmstrips.remove(s_idx);
                }
                if let Some(sel) = self.selected_clip_id {
                    if !self.timeline.clip_exists(sel) {
                        self.selected_clip_id = self
                            .timeline
                            .video_clips
                            .first()
                            .map(|c| c.id)
                            .or_else(|| self.timeline.audio_clips.first().map(|c| c.id));
                    }
                }
                self.playhead = self.playhead.clamp(0.0, self.timeline.total_duration());
                self.sync_trim_inputs();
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
                let Some(cid) = self.selected_clip_id else {
                    return Task::none();
                };
                if let (Some(a), Some(b)) = (
                    video_tools::parse_timecode(&self.in_str),
                    video_tools::parse_timecode(&self.out_str),
                ) {
                    self.stop_playback();
                    self.push_undo();
                    self.timeline.trim_clip_edges(cid, a, b);
                    self.playhead = self.playhead.clamp(0.0, self.timeline.total_duration());
                    self.sync_trim_inputs();
                    return self.schedule_frame_decode(0);
                }
                Task::none()
            }
            VideoMessage::RotateClip(deg) => {
                let Some(vi) = self.selected_video_idx() else {
                    return Task::none();
                };
                self.stop_playback();
                self.push_undo();
                let c = &mut self.timeline.video_clips[vi];
                c.rotate_deg = ((c.rotate_deg as i32 + deg).rem_euclid(360)) as u16;
                c.crop = None;
                c.blurs.clear();
                self.schedule_frame_decode(0)
            }
            VideoMessage::FlipH => {
                let Some(vi) = self.selected_video_idx() else {
                    return Task::none();
                };
                self.stop_playback();
                self.push_undo();
                self.timeline.video_clips[vi].flip_h = !self.timeline.video_clips[vi].flip_h;
                self.schedule_frame_decode(0)
            }
            VideoMessage::FlipV => {
                let Some(vi) = self.selected_video_idx() else {
                    return Task::none();
                };
                self.stop_playback();
                self.push_undo();
                self.timeline.video_clips[vi].flip_v = !self.timeline.video_clips[vi].flip_v;
                self.schedule_frame_decode(0)
            }
            VideoMessage::CropAspectPicked(label) => {
                self.crop_aspect = label.clone();
                if let Some(vi) = self.selected_video_idx() {
                    if let Some(ratio) = aspect_from_label(&label) {
                        let c = &mut self.timeline.video_clips[vi];
                        let (iw, ih) = self
                            .timeline
                            .sources
                            .get(c.source_idx)
                            .map(|s| video_tools::oriented_dims(s.width, s.height, c.rotate_deg))
                            .unwrap_or((16, 9));
                        let cur = c.crop.unwrap_or([0.05, 0.05, 0.9, 0.9]);
                        c.crop = Some(video_viewer::snap_crop_to_aspect(cur, ratio, iw, ih));
                    }
                }
                Task::none()
            }
            VideoMessage::ResetCrop => {
                if let Some(vi) = self.selected_video_idx() {
                    self.push_undo();
                    self.timeline.video_clips[vi].crop = None;
                }
                self.viewer_mode = ViewerMode::Preview;
                Task::none()
            }
            VideoMessage::SetBlurDelogo(delogo) => {
                self.blur_is_delogo = delogo;
                Task::none()
            }
            VideoMessage::ClearBlurs => {
                if let Some(vi) = self.selected_video_idx() {
                    self.push_undo();
                    self.timeline.video_clips[vi].blurs.clear();
                }
                Task::none()
            }
            VideoMessage::SpeedPicked(label) => {
                let Some(cid) = self.selected_clip_id else {
                    return Task::none();
                };
                let spd: f32 = label.trim_end_matches('x').parse().unwrap_or(1.0);
                self.stop_playback();
                self.push_undo();
                self.timeline.set_clip_speed(cid, spd);
                self.playhead = self.playhead.clamp(0.0, self.timeline.total_duration());
                Task::none()
            }
            VideoMessage::AudioVolumeChanged(v) => {
                if let Some(ai) = self.selected_audio_idx() {
                    self.timeline.audio_clips[ai].volume = v.clamp(0.0, 2.0);
                } else if let Some(vi) = self.selected_video_idx() {
                    if let Some(lg) = self.timeline.video_clips[vi].link_group {
                        for ac in &mut self.timeline.audio_clips {
                            if ac.link_group == Some(lg) {
                                ac.volume = v.clamp(0.0, 2.0);
                            }
                        }
                    }
                }
                Task::none()
            }
            VideoMessage::ToggleAudioClipMute => {
                if let Some(ai) = self.selected_audio_idx() {
                    self.push_undo();
                    self.timeline.audio_clips[ai].muted = !self.timeline.audio_clips[ai].muted;
                }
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
                    trimmed
                        .parse::<f32>()
                        .ok()
                        .filter(|v| v.is_finite() && *v > 0.0)
                };
                Task::none()
            }
            VideoMessage::ToggleFrameAccurate(v) => {
                self.export_opts.frame_accurate = v;
                Task::none()
            }
            VideoMessage::StartExport => {
                if self.exporting || self.timeline.video_clips.is_empty() {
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
            VideoMessage::NoOp => Task::none(),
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
        if self.timeline.sources.is_empty()
            && self.timeline.video_clips.is_empty()
            && self.timeline.audio_clips.is_empty()
        {
            let ready = video_tools::ffmpeg_ready();
            let mut drop_col = column![
                icons::video(28.0, p.muted),
                text(lang.pick(
                    "Drop videos or audio here to start editing",
                    "Kéo thả video hoặc âm thanh vào đây để bắt đầu",
                ))
                .size(14.5)
                .color(p.text),
                text(lang.pick(
                    "Multi-track timeline (V1, A1, A2...) · Linked edits · Crop · Blur/Logo · Fast copy",
                    "Timeline đa track (V1, A1, A2...) · Tách âm tự động · Crop · Che logo · Cắt nhanh",
                ))
                .size(11.5)
                .color(p.muted),
                space::vertical().height(6),
                button(text(lang.pick("Import Media", "Thêm tệp")).size(12.5))
                    .on_press_maybe(ready.then_some(VideoMessage::PickMedia))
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

        // 1. Single unified Top Toolbar
        let sel_linked = self
            .selected_clip_id
            .is_some_and(|id| self.timeline.is_clip_linked(id));
        let has_video_sel = self.selected_video_idx().is_some();
        let has_any_clip =
            !self.timeline.video_clips.is_empty() || !self.timeline.audio_clips.is_empty();

        let toolbar = container(
            row![
                tip_btn(
                    button(icons::pointer(13.5, if self.tool == TimelineTool::Select { p.primary_fg } else { p.text }))
                        .on_press(VideoMessage::SetTool(TimelineTool::Select))
                        .padding(Padding::from([5, 8]))
                        .style(theme::filter_btn_style(p, self.tool == TimelineTool::Select)),
                    lang.pick("Select (V)", "Chọn (V)"),
                    p,
                ),
                tip_btn(
                    button(icons::scissors(13.5, if self.tool == TimelineTool::Blade { p.primary_fg } else { p.text }))
                        .on_press(VideoMessage::SetTool(TimelineTool::Blade))
                        .padding(Padding::from([5, 8]))
                        .style(theme::filter_btn_style(p, self.tool == TimelineTool::Blade)),
                    lang.pick("Blade cut tool (B)", "Dao cắt trên timeline (B)"),
                    p,
                ),
                bar_sep(p),
                tip_btn(
                    button(text(lang.pick("Split", "Cắt đôi")).size(11.0))
                        .on_press_maybe(has_any_clip.then_some(VideoMessage::SplitAtPlayhead))
                        .padding(Padding::from([5, 9]))
                        .style(theme::secondary_btn_style(p)),
                    lang.pick("Split at playhead (S)", "Cắt đôi tại vạch đỏ (S)"),
                    p,
                ),
                tip_btn(
                    button(icons::trash(13.5, p.error_fg))
                        .on_press_maybe(self.selected_clip_id.is_some().then_some(VideoMessage::DeleteSelected))
                        .padding(Padding::from([5, 8]))
                        .style(theme::secondary_btn_style(p)),
                    lang.pick("Delete selected clip (Del)", "Xóa clip đã chọn (Del)"),
                    p,
                ),
                tip_btn(
                    button(
                        row![
                            icons::unlink(13.0, if sel_linked { p.text } else { p.muted }),
                            text(lang.pick("Unlink", "Tách")).size(11.0),
                        ]
                        .spacing(4)
                        .align_y(Alignment::Center),
                    )
                    .on_press_maybe(sel_linked.then_some(VideoMessage::UnlinkSelected))
                    .padding(Padding::from([5, 8]))
                    .style(theme::secondary_btn_style(p)),
                    lang.pick(
                        "Unlink video & audio tracks to edit separately",
                        "Tách liên kết hình và tiếng để sửa riêng từng track",
                    ),
                    p,
                ),
                bar_sep(p),
                button(text("Crop").size(11.0))
                    .on_press_maybe(has_video_sel.then_some(VideoMessage::SetViewerMode(
                        if self.viewer_mode == ViewerMode::Crop {
                            ViewerMode::Preview
                        } else {
                            ViewerMode::Crop
                        }
                    )))
                    .padding(Padding::from([5, 9]))
                    .style(theme::filter_btn_style(p, self.viewer_mode == ViewerMode::Crop)),
                button(text(lang.pick("Blur / Logo", "Che logo")).size(11.0))
                    .on_press_maybe(has_video_sel.then_some(VideoMessage::SetViewerMode(
                        if self.viewer_mode == ViewerMode::Blur {
                            ViewerMode::Preview
                        } else {
                            ViewerMode::Blur
                        }
                    )))
                    .padding(Padding::from([5, 9]))
                    .style(theme::filter_btn_style(p, self.viewer_mode == ViewerMode::Blur)),
                tip_btn(
                    button(icons::camera(13.5, p.text))
                        .on_press_maybe((!self.timeline.video_clips.is_empty()).then_some(VideoMessage::GrabFrame))
                        .padding(Padding::from([5, 8]))
                        .style(theme::secondary_btn_style(p)),
                    lang.pick("Save current frame (PNG)", "Chụp khung hình hiện tại (PNG)"),
                    p,
                ),
                bar_sep(p),
                tip_btn(
                    button(icons::undo(13.5, p.text))
                        .on_press_maybe((!self.undo_stack.is_empty()).then_some(VideoMessage::Undo))
                        .padding(Padding::from([5, 7]))
                        .style(theme::ghost_btn_style(p)),
                    lang.pick("Undo (Ctrl+Z)", "Hoàn tác (Ctrl+Z)"),
                    p,
                ),
                tip_btn(
                    button(icons::redo(13.5, p.text))
                        .on_press_maybe((!self.redo_stack.is_empty()).then_some(VideoMessage::Redo))
                        .padding(Padding::from([5, 7]))
                        .style(theme::ghost_btn_style(p)),
                    lang.pick("Redo", "Làm lại"),
                    p,
                ),
                space::horizontal(),
                tip_btn(
                    button(text(if self.half_res_preview { "1/2" } else { "Full" }).size(11.0))
                        .on_press(VideoMessage::TogglePreviewQuality)
                        .padding(Padding::from([5, 9]))
                        .style(theme::secondary_btn_style(p)),
                    lang.pick("Toggle preview resolution (Full / Half)", "Chuyển chất lượng xem trước (Full / 1/2)"),
                    p,
                ),
                button(text(lang.pick("Export", "Xuất")).size(11.5))
                    .on_press(VideoMessage::OpenExportTab)
                    .padding(Padding::from([5, 13]))
                    .style(theme::primary_btn_style(p)),
            ]
            .spacing(5)
            .align_y(Alignment::Center),
        )
        .padding(Padding::from([6, 8]))
        .width(Length::Fill)
        .style(theme::card_style(p));

        // 2. Center-Left: Pure-black Program Monitor + minimal transport strip
        let active_vc = self.selected_video_idx().map(|i| &self.timeline.video_clips[i]);
        let overlay = match (self.viewer_mode, active_vc) {
            (ViewerMode::Crop, Some(c)) => ViewerOverlay::Crop {
                rect: c.crop.unwrap_or([0.05, 0.05, 0.9, 0.9]),
                aspect: aspect_from_label(&self.crop_aspect),
            },
            (ViewerMode::Blur, Some(c)) => ViewerOverlay::Blur {
                boxes: c.blurs.iter().map(|b| ([b.x, b.y, b.w, b.h], b.delogo)).collect(),
            },
            _ => ViewerOverlay::None,
        };
        let viewer_area: Element<'_, VideoMessage> = if let Some(ref handle) = self.preview_handle {
            let (pw, ph) = self.preview_size;
            container(
                video_viewer::program_monitor(handle.clone(), pw, ph, overlay)
                    .map(VideoMessage::Viewer),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .style(move |_| container::Style {
                background: Some(iced::Background::Color(iced::Color::BLACK)),
                border: iced::Border {
                    color: p.border,
                    width: 1.0,
                    radius: 6.0.into(),
                },
                ..Default::default()
            })
            .into()
        } else {
            container(
                text(if self.timeline.video_clips.is_empty() {
                    lang.pick("No video clip on timeline", "Chưa có video trên timeline")
                } else {
                    lang.pick("Loading frame…", "Đang tải khung hình…")
                })
                .size(12.0)
                .color(p.muted),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .style(move |_| container::Style {
                background: Some(iced::Background::Color(iced::Color::BLACK)),
                border: iced::Border {
                    color: p.border,
                    width: 1.0,
                    radius: 6.0.into(),
                },
                ..Default::default()
            })
            .into()
        };

        let total = self.timeline.total_duration();
        let playing = self.player.is_playing();
        let meta_info = self
            .timeline
            .locate_video_at(self.playhead)
            .and_then(|(i, _)| self.timeline.sources.get(self.timeline.video_clips[i].source_idx))
            .map(|s| format!("{}×{} · {:.0}fps", s.width, s.height, s.fps))
            .unwrap_or_default();

        let transport = row![
            button(text("-0.5s").size(10.5))
                .on_press_maybe(has_any_clip.then_some(VideoMessage::Nudge(-0.5)))
                .padding(Padding::from([4, 7]))
                .style(theme::ghost_btn_style(p)),
            button(if playing {
                icons::pause(13.0, p.primary_fg)
            } else {
                icons::play(13.0, p.primary_fg)
            })
            .on_press_maybe(has_any_clip.then_some(VideoMessage::TogglePlay))
            .padding(Padding::from([5, 11]))
            .style(theme::primary_btn_style(p)),
            button(text("+0.5s").size(10.5))
                .on_press_maybe(has_any_clip.then_some(VideoMessage::Nudge(0.5)))
                .padding(Padding::from([4, 7]))
                .style(theme::ghost_btn_style(p)),
            text(format!(
                "{} / {}",
                video_tools::format_timecode(self.playhead),
                video_tools::format_timecode(total)
            ))
            .size(11.5)
            .color(p.text),
            space::horizontal(),
            text(meta_info).size(11.0).color(p.muted),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        let monitor_col = column![viewer_area, transport]
            .spacing(6)
            .width(Length::Fill)
            .height(Length::Fill);

        // 3. Right Panel (300px): Source (default) / Properties / Export
        let right_panel = self.view_right_panel(p, lang);

        let mid_row = row![monitor_col, right_panel]
            .spacing(10)
            .width(Length::Fill)
            .height(Length::Fill);

        // 4. Bottom: 2-layer scrollable multi-track Timeline (V1, A1, A2, A3...)
        let n_audio = self.timeline.visible_audio_track_count();
        let tl_header = row![
            text(format!(
                "V1 · {}",
                (0..n_audio)
                    .map(|i| format!("A{}", i + 1))
                    .collect::<Vec<_>>()
                    .join(" · ")
            ))
            .size(11.0)
            .color(p.muted),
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
            button(text(lang.pick("Clear", "Xóa hết")).size(11.0).color(p.error_fg))
                .on_press_maybe((!self.exporting).then_some(VideoMessage::ClearAll))
                .padding(Padding::from([2, 8]))
                .style(theme::ghost_btn_style(p)),
        ]
        .spacing(5)
        .align_y(Alignment::Center);

        let tl_canvas = video_timeline::timeline_canvas(
            &self.timeline,
            &self.filmstrips,
            self.playhead,
            self.selected_clip_id,
            self.tool,
            self.timeline_zoom,
            self.timeline_scroll,
            p,
            dark,
            lang,
        )
        .map(VideoMessage::Timeline);

        let tl_scroll = container(
            scrollable(tl_canvas)
                .width(Length::Fill)
                .direction(theme::hidden_scroll_dir())
                .style(theme::scroll_style(p)),
        )
        .width(Length::Fill)
        .max_height(210.0);

        let tl_box = container(column![tl_header, tl_scroll].spacing(5))
            .padding(8)
            .width(Length::Fill)
            .style(theme::card_style(p));

        column![toolbar, mid_row, tl_box]
            .spacing(8)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn view_right_panel(&self, p: theme::Palette, lang: Lang) -> Element<'_, VideoMessage> {
        let tabs = row![
            button(text(lang.pick("Source", "Nguồn")).size(11.0))
                .on_press(VideoMessage::SetRightTab(RightTab::Source))
                .padding(Padding::from([5, 6]))
                .width(Length::Fill)
                .style(theme::filter_btn_style(p, self.right_tab == RightTab::Source)),
            button(text(lang.pick("Props", "Thuộc tính")).size(11.0))
                .on_press(VideoMessage::SetRightTab(RightTab::Properties))
                .padding(Padding::from([5, 6]))
                .width(Length::Fill)
                .style(theme::filter_btn_style(p, self.right_tab == RightTab::Properties)),
            button(text(lang.pick("Export", "Xuất")).size(11.0))
                .on_press(VideoMessage::SetRightTab(RightTab::Export))
                .padding(Padding::from([5, 6]))
                .width(Length::Fill)
                .style(theme::filter_btn_style(p, self.right_tab == RightTab::Export)),
        ]
        .spacing(4);

        let mut body = Column::new().spacing(8).width(Length::Fill);

        match self.right_tab {
            RightTab::Source => {
                body = body.push(
                    button(
                        row![
                            icons::upload(12.5, p.primary_fg),
                            text(lang.pick("Add files", "Thêm tệp")).size(11.5),
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center),
                    )
                    .on_press(VideoMessage::PickMedia)
                    .padding(Padding::from([6, 12]))
                    .width(Length::Fill)
                    .style(theme::primary_btn_style(p)),
                );

                for (s_idx, src) in self.timeline.sources.iter().enumerate() {
                    let pill_txt = if src.is_audio_only {
                        format!("Audio · {}A", src.audio_streams.len())
                    } else if src.audio_streams.is_empty() {
                        "V".into()
                    } else {
                        format!("V+{}A", src.audio_streams.len())
                    };
                    let dim_txt = if src.is_audio_only {
                        video_tools::format_timecode(src.duration)
                    } else {
                        format!("{}×{} · {}", src.width, src.height, video_tools::format_timecode(src.duration))
                    };
                    let card = container(
                        column![
                            row![
                                if src.is_audio_only {
                                    icons::music(12.0, p.success)
                                } else {
                                    icons::video(12.0, p.muted)
                                },
                                text(&src.name).size(11.5).color(p.text).width(Length::Fill),
                                container(text(pill_txt).size(9.5).color(p.text))
                                    .padding(Padding::from([1, 5]))
                                    .style(theme::card_style(p)),
                            ]
                            .spacing(6)
                            .align_y(Alignment::Center),
                            row![
                                text(dim_txt).size(10.5).color(p.muted).width(Length::Fill),
                                button(text(lang.pick("+ Timeline", "+ Timeline")).size(10.0))
                                    .on_press(VideoMessage::AppendSource(s_idx))
                                    .padding(Padding::from([2, 7]))
                                    .style(theme::secondary_btn_style(p)),
                                button(icons::close(11.5, p.error_fg))
                                    .on_press(VideoMessage::RemoveSource(s_idx))
                                    .padding(Padding::from([2, 5]))
                                    .style(theme::ghost_btn_style(p)),
                            ]
                            .spacing(4)
                            .align_y(Alignment::Center),
                        ]
                        .spacing(5),
                    )
                    .padding(8)
                    .width(Length::Fill)
                    .style(theme::dropzone_style(p, false));
                    body = body.push(card);
                }
            }
            RightTab::Properties => {
                if let Some(vi) = self.selected_video_idx() {
                    let clip = &self.timeline.video_clips[vi];
                    let can_left = vi > 0;
                    let can_right = vi + 1 < self.timeline.video_clips.len();
                    let linked_vol = clip
                        .link_group
                        .and_then(|lg| {
                            self.timeline
                                .audio_clips
                                .iter()
                                .find(|a| a.link_group == Some(lg))
                                .map(|a| a.volume)
                        });
                    body = body
                        .push(
                            row![
                                text(lang.pick("Order (V1)", "Thứ tự (V1)")).size(11.5).color(p.muted).width(Length::Fill),
                                button(text("←").size(11.5))
                                    .on_press_maybe(can_left.then_some(VideoMessage::MoveSelected(-1)))
                                    .padding(Padding::from([3, 8]))
                                    .style(theme::secondary_btn_style(p)),
                                button(text("→").size(11.5))
                                    .on_press_maybe(can_right.then_some(VideoMessage::MoveSelected(1)))
                                    .padding(Padding::from([3, 8]))
                                    .style(theme::secondary_btn_style(p)),
                            ]
                            .spacing(5)
                            .align_y(Alignment::Center),
                        )
                        .push(text(lang.pick("Trim (MM:SS.d)", "Cắt mốc (MM:SS.d)")).size(11.0).color(p.muted))
                        .push(
                            row![
                                text_input("00:00.0", &self.in_str)
                                    .on_input(VideoMessage::InInputChanged)
                                    .on_submit(VideoMessage::ApplyTrimInputs)
                                    .size(11.0)
                                    .padding(Padding::from([4, 7]))
                                    .width(Length::Fill)
                                    .style(theme::input_style(p)),
                                text_input("00:00.0", &self.out_str)
                                    .on_input(VideoMessage::OutInputChanged)
                                    .on_submit(VideoMessage::ApplyTrimInputs)
                                    .size(11.0)
                                    .padding(Padding::from([4, 7]))
                                    .width(Length::Fill)
                                    .style(theme::input_style(p)),
                                button(text("OK").size(10.5))
                                    .on_press(VideoMessage::ApplyTrimInputs)
                                    .padding(Padding::from([4, 8]))
                                    .style(theme::secondary_btn_style(p)),
                            ]
                            .spacing(4),
                        )
                        .push(text(lang.pick("Transform", "Xoay & Lật")).size(11.0).color(p.muted))
                        .push(
                            row![
                                button(text("⟲ 90°").size(10.5))
                                    .on_press(VideoMessage::RotateClip(-90))
                                    .padding(Padding::from([4, 7]))
                                    .style(theme::secondary_btn_style(p)),
                                button(text("⟳ 90°").size(10.5))
                                    .on_press(VideoMessage::RotateClip(90))
                                    .padding(Padding::from([4, 7]))
                                    .style(theme::secondary_btn_style(p)),
                                button(text(lang.pick("Flip H", "Lật H")).size(10.5))
                                    .on_press(VideoMessage::FlipH)
                                    .padding(Padding::from([4, 7]))
                                    .style(theme::filter_btn_style(p, clip.flip_h)),
                                button(text(lang.pick("Flip V", "Lật V")).size(10.5))
                                    .on_press(VideoMessage::FlipV)
                                    .padding(Padding::from([4, 7]))
                                    .style(theme::filter_btn_style(p, clip.flip_v)),
                            ]
                            .spacing(4),
                        );

                    let aspects: Vec<String> = ["Free", "16:9", "9:16", "1:1", "4:3", "4:5"]
                        .iter()
                        .map(|s| s.to_string())
                        .collect();
                    body = body
                        .push(
                            row![
                                text("Crop").size(11.0).color(p.muted).width(Length::Fill),
                                pick_list(aspects, Some(self.crop_aspect.clone()), VideoMessage::CropAspectPicked)
                                    .text_size(11.0)
                                    .padding(Padding::from([4, 8]))
                                    .width(88)
                                    .style(theme::pick_style(p))
                                    .menu_style(theme::menu_style(p)),
                                button(text(lang.pick("Reset", "Bỏ")).size(10.5))
                                    .on_press_maybe(clip.crop.is_some().then_some(VideoMessage::ResetCrop))
                                    .padding(Padding::from([4, 7]))
                                    .style(theme::ghost_btn_style(p)),
                            ]
                            .spacing(5)
                            .align_y(Alignment::Center),
                        )
                        .push(
                            row![
                                button(text(lang.pick("Blur", "Làm mờ")).size(10.5))
                                    .on_press(VideoMessage::SetBlurDelogo(false))
                                    .padding(Padding::from([4, 7]))
                                    .style(theme::filter_btn_style(p, !self.blur_is_delogo)),
                                button(text(lang.pick("Delogo", "Xóa logo")).size(10.5))
                                    .on_press(VideoMessage::SetBlurDelogo(true))
                                    .padding(Padding::from([4, 7]))
                                    .style(theme::filter_btn_style(p, self.blur_is_delogo)),
                                space::horizontal(),
                                button(text(format!("{} ({})", lang.pick("Clear", "Xóa"), clip.blurs.len())).size(10.5))
                                    .on_press_maybe((!clip.blurs.is_empty()).then_some(VideoMessage::ClearBlurs))
                                    .padding(Padding::from([4, 7]))
                                    .style(theme::ghost_btn_style(p)),
                            ]
                            .spacing(4)
                            .align_y(Alignment::Center),
                        );

                    let speeds: Vec<String> = ["0.25x", "0.5x", "0.75x", "1x", "1.25x", "1.5x", "2x", "3x", "4x"]
                        .iter()
                        .map(|s| s.to_string())
                        .collect();
                    body = body.push(
                        row![
                            text(lang.pick("Speed", "Tốc độ")).size(11.0).color(p.muted).width(Length::Fill),
                            pick_list(speeds, Some(format_speed(clip.speed)), VideoMessage::SpeedPicked)
                                .text_size(11.0)
                                .padding(Padding::from([4, 8]))
                                .width(84)
                                .style(theme::pick_style(p))
                                .menu_style(theme::menu_style(p)),
                        ]
                        .align_y(Alignment::Center),
                    );
                    if let Some(lv) = linked_vol {
                        body = body.push(
                            row![
                                text(lang.pick("Linked vol", "Âm liên kết")).size(11.0).color(p.muted).width(70),
                                text(format!("{:.0}%", lv * 100.0)).size(11.0).color(p.text).width(38),
                                slider(0.0..=2.0, lv, VideoMessage::AudioVolumeChanged)
                                    .step(0.05_f32)
                                    .style(theme::slider_style(p)),
                            ]
                            .spacing(5)
                            .align_y(Alignment::Center),
                        );
                    }
                } else if let Some(ai) = self.selected_audio_idx() {
                    let ac = &self.timeline.audio_clips[ai];
                    let speeds: Vec<String> = ["0.25x", "0.5x", "0.75x", "1x", "1.25x", "1.5x", "2x", "3x", "4x"]
                        .iter()
                        .map(|s| s.to_string())
                        .collect();
                    body = body
                        .push(
                            text(format!(
                                "Track A{} · {}",
                                ac.track_idx + 1,
                                self.timeline
                                    .sources
                                    .get(ac.source_idx)
                                    .map(|s| s.name.as_str())
                                    .unwrap_or("audio")
                            ))
                            .size(11.5)
                            .color(p.text),
                        )
                        .push(text(lang.pick("Trim (MM:SS.d)", "Cắt mốc (MM:SS.d)")).size(11.0).color(p.muted))
                        .push(
                            row![
                                text_input("00:00.0", &self.in_str)
                                    .on_input(VideoMessage::InInputChanged)
                                    .on_submit(VideoMessage::ApplyTrimInputs)
                                    .size(11.0)
                                    .padding(Padding::from([4, 7]))
                                    .width(Length::Fill)
                                    .style(theme::input_style(p)),
                                text_input("00:00.0", &self.out_str)
                                    .on_input(VideoMessage::OutInputChanged)
                                    .on_submit(VideoMessage::ApplyTrimInputs)
                                    .size(11.0)
                                    .padding(Padding::from([4, 7]))
                                    .width(Length::Fill)
                                    .style(theme::input_style(p)),
                                button(text("OK").size(10.5))
                                    .on_press(VideoMessage::ApplyTrimInputs)
                                    .padding(Padding::from([4, 8]))
                                    .style(theme::secondary_btn_style(p)),
                            ]
                            .spacing(4),
                        )
                        .push(
                            row![
                                button(if ac.muted {
                                    icons::volume_off(13.0, p.error_fg)
                                } else {
                                    icons::volume_on(13.0, p.text)
                                })
                                .on_press(VideoMessage::ToggleAudioClipMute)
                                .padding(Padding::from([3, 6]))
                                .style(theme::ghost_btn_style(p)),
                                text(format!("{:.0}%", ac.volume * 100.0)).size(11.0).color(p.text).width(40),
                                slider(0.0..=2.0, ac.volume, VideoMessage::AudioVolumeChanged)
                                    .step(0.05_f32)
                                    .style(theme::slider_style(p)),
                            ]
                            .spacing(5)
                            .align_y(Alignment::Center),
                        )
                        .push(
                            row![
                                text(lang.pick("Speed", "Tốc độ")).size(11.0).color(p.muted).width(Length::Fill),
                                pick_list(speeds, Some(format_speed(ac.speed)), VideoMessage::SpeedPicked)
                                    .text_size(11.0)
                                    .padding(Padding::from([4, 8]))
                                    .width(84)
                                    .style(theme::pick_style(p))
                                    .menu_style(theme::menu_style(p)),
                            ]
                            .align_y(Alignment::Center),
                        );
                } else {
                    body = body.push(
                        text(lang.pick(
                            "Select a clip on the timeline to edit its properties.",
                            "Chọn một clip trên timeline để chỉnh thuộc tính.",
                        ))
                        .size(11.5)
                        .color(p.muted),
                    );
                }
            }
            RightTab::Export => {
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
                            pick_list(fmts, Some(self.export_opts.format.to_uppercase()), VideoMessage::FormatPicked)
                                .text_size(11.5)
                                .padding(Padding::from([4, 9]))
                                .width(104)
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
                                .width(104)
                                .style(theme::pick_style(p))
                                .menu_style(theme::menu_style(p)),
                        ]
                        .align_y(Alignment::Center),
                    )
                    .push(
                        row![
                            text(lang.pick("Loop", "Lặp video")).size(11.5).color(p.muted).width(Length::Fill),
                            pick_list(loops, Some(format!("{}x", self.export_opts.loop_count)), VideoMessage::LoopChanged)
                                .text_size(11.5)
                                .padding(Padding::from([4, 9]))
                                .width(72)
                                .style(theme::pick_style(p))
                                .menu_style(theme::menu_style(p)),
                        ]
                        .align_y(Alignment::Center),
                    )
                    .push(text(lang.pick("Target size (MB)", "Dung lượng mục tiêu (MB)")).size(11.0).color(p.muted))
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
                            .label(lang.pick("Frame-accurate cut", "Cắt chính xác từng frame"))
                            .on_toggle(VideoMessage::ToggleFrameAccurate)
                            .style(theme::checkbox_style(p))
                            .text_size(11.0),
                    )
                    .push(
                        text(if fast_copy {
                            lang.pick("Mode: Fast copy (lossless)", "Chế độ: Cắt nhanh nguyên bản")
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
                        button(text(lang.pick("Export Video", "Xuất video")).size(12.0))
                            .on_press_maybe((!self.timeline.video_clips.is_empty()).then_some(VideoMessage::StartExport))
                            .padding(Padding::from([8, 14]))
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
        .padding(10)
        .width(300)
        .height(Length::Fill)
        .style(theme::card_style(p))
        .into()
    }
}

fn bar_sep<'a>(p: theme::Palette) -> Element<'a, VideoMessage> {
    container(space::horizontal())
        .width(1)
        .height(18)
        .style(theme::divider_style(p))
        .into()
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
        tooltip::Position::Bottom,
    )
    .into()
}
