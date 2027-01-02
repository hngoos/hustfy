use crate::events::CoreEvent;
use crate::state::{
    find_binary, replace_file_atomic, run_command_with_timeout, sanitize_windows_stem, AppCore,
    ScopedJob, CREATE_NO_WINDOW,
};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use uuid::Uuid;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "webm", "mov", "avi", "flv", "wmv", "m4v", "ts", "mts", "m2ts", "mpg", "mpeg",
    "3gp", "ogv",
];

pub const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "wav", "m4a", "aac", "ogg", "flac", "opus", "wma",
];

pub fn is_video_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| VIDEO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

pub fn is_audio_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| AUDIO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

pub fn ffmpeg_ready() -> bool {
    find_binary("ffmpeg").is_some() && find_binary("ffprobe").is_some()
}

pub fn probe_hw_h264_encoder(bin: &Path) -> Option<&'static str> {
    static HW_ENC: OnceLock<Option<&'static str>> = OnceLock::new();
    *HW_ENC.get_or_init(|| {
        let mut cmd = Command::new(bin);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.args(["-hide_banner", "-encoders"]);
        let out = run_command_with_timeout(&mut cmd, Duration::from_secs(5), "FFmpeg encoders")
            .ok()?;
        let txt = String::from_utf8_lossy(&out.stdout);
        ["h264_nvenc", "h264_qsv", "h264_amf"]
            .into_iter()
            .find(|&c| txt.contains(c))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioStreamInfo {
    /// Relative index among audio streams (`0:a:<stream_index>`).
    pub stream_index: usize,
    pub codec: String,
    pub channels: u32,
    pub label: String,
}

#[derive(Debug, Clone)]
pub struct VideoSource {
    pub path: PathBuf,
    pub name: String,
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub has_audio: bool,
    pub audio_streams: Vec<AudioStreamInfo>,
    pub vcodec: String,
    pub acodec: String,
    pub is_audio_only: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BlurRegion {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub delogo: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoClip {
    pub id: u64,
    pub source_idx: usize,
    pub link_group: Option<u64>,
    pub timeline_start: f64,
    pub src_in: f64,
    pub src_out: f64,
    pub speed: f32,
    pub rotate_deg: u16, // 0, 90, 180, 270
    pub flip_h: bool,
    pub flip_v: bool,
    pub crop: Option<[f32; 4]>, // normalized [x, y, w, h] on post-rotate/flip frame
    pub blurs: Vec<BlurRegion>,
}

impl VideoClip {
    pub fn has_visual_edits(&self) -> bool {
        let speed_changed = (self.speed - 1.0).abs() > 0.005;
        speed_changed
            || (self.rotate_deg % 360) != 0
            || self.flip_h
            || self.flip_v
            || self.crop.is_some()
            || !self.blurs.is_empty()
    }

    pub fn effective_duration(&self) -> f64 {
        let raw = (self.src_out - self.src_in).max(0.0);
        let spd = if self.speed.is_finite() {
            self.speed.clamp(0.25, 4.0) as f64
        } else {
            1.0
        };
        raw / spd
    }

    pub fn timeline_end(&self) -> f64 {
        self.timeline_start + self.effective_duration()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioTrackClip {
    pub id: u64,
    pub track_idx: usize, // 0 = A1, 1 = A2, 2 = A3, ...
    pub source_idx: usize,
    pub audio_stream_idx: usize,
    pub link_group: Option<u64>,
    pub timeline_start: f64,
    pub src_in: f64,
    pub src_out: f64,
    pub speed: f32,
    pub volume: f32,
    pub muted: bool,
}

impl AudioTrackClip {
    pub fn effective_duration(&self) -> f64 {
        let raw = (self.src_out - self.src_in).max(0.0);
        let spd = if self.speed.is_finite() {
            self.speed.clamp(0.25, 4.0) as f64
        } else {
            1.0
        };
        raw / spd
    }

    pub fn timeline_end(&self) -> f64 {
        self.timeline_start + self.effective_duration()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioTrackMeta {
    pub muted: bool,
    pub solo: bool,
    pub volume: f32,
}

impl Default for AudioTrackMeta {
    fn default() -> Self {
        Self {
            muted: false,
            solo: false,
            volume: 1.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoResolution {
    #[default]
    Original,
    P1080,
    P720,
    P480,
}

impl VideoResolution {
    pub const ALL: &'static [VideoResolution] = &[
        VideoResolution::Original,
        VideoResolution::P1080,
        VideoResolution::P720,
        VideoResolution::P480,
    ];

    pub fn max_short_side(self) -> Option<u32> {
        match self {
            Self::Original => None,
            Self::P1080 => Some(1080),
            Self::P720 => Some(720),
            Self::P480 => Some(480),
        }
    }

    pub fn label_en(self) -> &'static str {
        match self {
            Self::Original => "Original",
            Self::P1080 => "1080p",
            Self::P720 => "720p",
            Self::P480 => "480p",
        }
    }

    pub fn label_vi(self) -> &'static str {
        match self {
            Self::Original => "Gốc",
            Self::P1080 => "1080p",
            Self::P720 => "720p",
            Self::P480 => "480p",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoExportOpts {
    pub format: String, // "mp4" | "mkv" | "webm" | "mov"
    pub resolution: VideoResolution,
    pub target_mb: Option<f32>,
    pub loop_count: u8, // 1..=8
    pub frame_accurate: bool,
}

impl Default for VideoExportOpts {
    fn default() -> Self {
        Self {
            format: "mp4".into(),
            resolution: VideoResolution::Original,
            target_mb: None,
            loop_count: 1,
            frame_accurate: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct VideoTimeline {
    pub sources: Vec<VideoSource>,
    pub video_clips: Vec<VideoClip>,
    pub audio_clips: Vec<AudioTrackClip>,
    pub audio_tracks: Vec<AudioTrackMeta>,
    pub video_muted: bool,
    pub next_id: u64,
}

impl VideoTimeline {
    fn alloc_id(&mut self) -> u64 {
        self.next_id = self.next_id.wrapping_add(1);
        self.next_id
    }

    pub fn ensure_audio_tracks(&mut self, count: usize) {
        while self.audio_tracks.len() < count {
            self.audio_tracks.push(AudioTrackMeta::default());
        }
    }

    /// Number of audio lanes to show in the timeline (always at least 2: A1, A2).
    pub fn visible_audio_track_count(&self) -> usize {
        let max_clip_track = self
            .audio_clips
            .iter()
            .map(|c| c.track_idx + 1)
            .max()
            .unwrap_or(0);
        max_clip_track.max(self.audio_tracks.len()).max(2)
    }

    pub fn video_duration(&self) -> f64 {
        self.video_clips
            .iter()
            .map(VideoClip::timeline_end)
            .fold(0.0_f64, f64::max)
    }

    pub fn total_duration(&self) -> f64 {
        let v_end = self.video_duration();
        let a_end = self
            .audio_clips
            .iter()
            .map(AudioTrackClip::timeline_end)
            .fold(0.0_f64, f64::max);
        v_end.max(a_end)
    }

    pub fn video_clip_span(&self, idx: usize) -> Option<(f64, f64)> {
        let c = self.video_clips.get(idx)?;
        Some((c.timeline_start, c.timeline_end()))
    }

    pub fn video_clip_idx_by_id(&self, id: u64) -> Option<usize> {
        self.video_clips.iter().position(|c| c.id == id)
    }

    pub fn audio_clip_idx_by_id(&self, id: u64) -> Option<usize> {
        self.audio_clips.iter().position(|c| c.id == id)
    }

    pub fn clip_exists(&self, id: u64) -> bool {
        self.video_clip_idx_by_id(id).is_some() || self.audio_clip_idx_by_id(id).is_some()
    }

    pub fn is_audio_track_audible(&self, track_idx: usize) -> bool {
        let Some(meta) = self.audio_tracks.get(track_idx) else {
            return true;
        };
        let any_solo = self.audio_tracks.iter().any(|t| t.solo);
        if any_solo {
            meta.solo && !meta.muted
        } else {
            !meta.muted
        }
    }

    pub fn toggle_audio_track_mute(&mut self, track_idx: usize) {
        self.ensure_audio_tracks(track_idx + 1);
        self.audio_tracks[track_idx].muted = !self.audio_tracks[track_idx].muted;
    }

    pub fn toggle_audio_track_solo(&mut self, track_idx: usize) {
        self.ensure_audio_tracks(track_idx + 1);
        self.audio_tracks[track_idx].solo = !self.audio_tracks[track_idx].solo;
    }

    /// Returns `(video_clip_idx, source_time_secs)` for a timeline position `t`.
    pub fn locate_video_at(&self, t: f64) -> Option<(usize, f64)> {
        if self.video_clips.is_empty() {
            return None;
        }
        let tc = if t.is_finite() { t.max(0.0) } else { 0.0 };
        for (i, c) in self.video_clips.iter().enumerate() {
            let s = c.timeline_start;
            let e = c.timeline_end();
            if tc >= s && (tc < e || i + 1 == self.video_clips.len()) {
                let local = (tc - s).clamp(0.0, c.effective_duration());
                let spd = c.speed.clamp(0.25, 4.0) as f64;
                let src_t = (c.src_in + local * spd).clamp(c.src_in, c.src_out);
                return Some((i, src_t));
            }
        }
        // Fallback to nearest clip if beyond or before range
        if tc < self.video_clips[0].timeline_start {
            return Some((0, self.video_clips[0].src_in));
        }
        let last = self.video_clips.len() - 1;
        Some((last, self.video_clips[last].src_out))
    }

    /// Imports a media source into the Media Pool (`self.sources`) without placing it on the timeline.
    pub fn import_source(&mut self, src: VideoSource) -> usize {
        if let Some(i) = self.sources.iter().position(|s| s.path == src.path) {
            return i;
        }
        let idx = self.sources.len();
        self.sources.push(src);
        idx
    }

    /// Appends a source from `self.sources` to the timeline.
    /// Video sources create V1 + linked A1, A2, ... for every audio stream.
    /// Audio-only sources are placed on the first lane after video-linked audio tracks (at least A2).
    pub fn append_source_to_timeline(&mut self, source_idx: usize) -> Option<u64> {
        let src = self.sources.get(source_idx)?.clone();
        let dur = src.duration.max(0.05);
        if src.is_audio_only {
            let max_linked_track = self
                .audio_clips
                .iter()
                .filter(|c| c.link_group.is_some())
                .map(|c| c.track_idx + 1)
                .max()
                .unwrap_or(0);
            let target_track = if self.video_clips.is_empty() {
                0
            } else {
                max_linked_track.max(1)
            };
            self.ensure_audio_tracks(target_track + 1);
            let start = self
                .audio_clips
                .iter()
                .filter(|c| c.track_idx == target_track)
                .map(AudioTrackClip::timeline_end)
                .fold(0.0_f64, f64::max);
            let id = self.alloc_id();
            self.audio_clips.push(AudioTrackClip {
                id,
                track_idx: target_track,
                source_idx,
                audio_stream_idx: src.audio_streams.first().map(|s| s.stream_index).unwrap_or(0),
                link_group: None,
                timeline_start: start,
                src_in: 0.0,
                src_out: dur,
                speed: 1.0,
                volume: 0.8,
                muted: false,
            });
            return Some(id);
        }

        let start = self.video_duration();
        let link_group = (!src.audio_streams.is_empty()).then(|| self.alloc_id());
        let vid_id = self.alloc_id();
        self.video_clips.push(VideoClip {
            id: vid_id,
            source_idx,
            link_group,
            timeline_start: start,
            src_in: 0.0,
            src_out: dur,
            speed: 1.0,
            rotate_deg: 0,
            flip_h: false,
            flip_v: false,
            crop: None,
            blurs: Vec::new(),
        });

        self.ensure_audio_tracks(src.audio_streams.len().max(2));
        for (track_idx, st) in src.audio_streams.iter().enumerate() {
            let aid = self.alloc_id();
            self.audio_clips.push(AudioTrackClip {
                id: aid,
                track_idx,
                source_idx,
                audio_stream_idx: st.stream_index,
                link_group,
                timeline_start: start,
                src_in: 0.0,
                src_out: dur,
                speed: 1.0,
                volume: 1.0,
                muted: false,
            });
        }
        Some(vid_id)
    }

    pub fn add_source_clip(&mut self, src: VideoSource) -> Option<u64> {
        let idx = self.import_source(src);
        self.append_source_to_timeline(idx)
    }

    /// Packs V1 clips contiguously from `t = 0.0`, shifting linked audio clips by the same delta.
    fn reflow_video_clips(&mut self) {
        let mut cursor = 0.0_f64;
        let mut shifts: Vec<(u64, f64)> = Vec::new();
        for vc in &mut self.video_clips {
            let delta = cursor - vc.timeline_start;
            vc.timeline_start = cursor;
            if let Some(lg) = vc.link_group {
                if delta.abs() > 1e-9 {
                    shifts.push((lg, delta));
                }
            }
            cursor += vc.effective_duration();
        }
        if !shifts.is_empty() {
            for ac in &mut self.audio_clips {
                if let Some(lg) = ac.link_group {
                    if let Some((_, d)) = shifts.iter().find(|(g, _)| *g == lg) {
                        ac.timeline_start = (ac.timeline_start + *d).max(0.0);
                    }
                }
            }
        }
    }

    pub fn clip_link_group(&self, clip_id: u64) -> Option<u64> {
        if let Some(v) = self.video_clips.iter().find(|c| c.id == clip_id) {
            return v.link_group;
        }
        self.audio_clips
            .iter()
            .find(|c| c.id == clip_id)
            .and_then(|c| c.link_group)
    }

    pub fn is_clip_linked(&self, clip_id: u64) -> bool {
        let Some(lg) = self.clip_link_group(clip_id) else {
            return false;
        };
        let v_cnt = self
            .video_clips
            .iter()
            .filter(|c| c.link_group == Some(lg))
            .count();
        let a_cnt = self
            .audio_clips
            .iter()
            .filter(|c| c.link_group == Some(lg))
            .count();
        v_cnt + a_cnt > 1
    }

    /// Unlinks the group containing `clip_id` so V1 / A1 / A2 can be edited or deleted separately.
    pub fn unlink_clip(&mut self, clip_id: u64) -> bool {
        let Some(lg) = self.clip_link_group(clip_id) else {
            return false;
        };
        let mut changed = false;
        for vc in &mut self.video_clips {
            if vc.link_group == Some(lg) {
                vc.link_group = None;
                changed = true;
            }
        }
        for ac in &mut self.audio_clips {
            if ac.link_group == Some(lg) {
                ac.link_group = None;
                changed = true;
            }
        }
        changed
    }

    pub fn remove_source(&mut self, s_idx: usize) {
        if s_idx >= self.sources.len() {
            return;
        }
        self.sources.remove(s_idx);
        let v_before = self.video_clips.len();
        self.video_clips.retain(|c| c.source_idx != s_idx);
        self.audio_clips.retain(|c| c.source_idx != s_idx);
        for c in &mut self.video_clips {
            if c.source_idx > s_idx {
                c.source_idx -= 1;
            }
        }
        for c in &mut self.audio_clips {
            if c.source_idx > s_idx {
                c.source_idx -= 1;
            }
        }
        if self.video_clips.len() < v_before {
            self.reflow_video_clips();
        }
    }

    /// Splits a clip (and its linked siblings if linked) at timeline position `t`.
    /// Returns the ID of the newly created right-half clip.
    pub fn split_at(&mut self, t: f64, only_clip_id: Option<u64>) -> Option<u64> {
        if !t.is_finite() {
            return None;
        }
        let target_id = if let Some(id) = only_clip_id {
            id
        } else if let Some(vc) = self
            .video_clips
            .iter()
            .find(|c| t > c.timeline_start && t < c.timeline_end())
        {
            vc.id
        } else {
            let ac = self
                .audio_clips
                .iter()
                .find(|c| t > c.timeline_start && t < c.timeline_end())?;
            ac.id
        };

        let link_group = self.clip_link_group(target_id);
        let group_v_ids: Vec<u64> = if let Some(lg) = link_group {
            self.video_clips
                .iter()
                .filter(|c| c.link_group == Some(lg))
                .map(|c| c.id)
                .collect()
        } else if self.video_clip_idx_by_id(target_id).is_some() {
            vec![target_id]
        } else {
            Vec::new()
        };
        let group_a_ids: Vec<u64> = if let Some(lg) = link_group {
            self.audio_clips
                .iter()
                .filter(|c| c.link_group == Some(lg))
                .map(|c| c.id)
                .collect()
        } else if self.audio_clip_idx_by_id(target_id).is_some() {
            vec![target_id]
        } else {
            Vec::new()
        };

        if group_v_ids.is_empty() && group_a_ids.is_empty() {
            return None;
        }

        // Validate every clip in the group has at least 0.08s timeline clearance on both sides.
        let min_tl_gap = 0.08_f64;
        for &vid in &group_v_ids {
            let c = self.video_clips.iter().find(|c| c.id == vid)?;
            if t - c.timeline_start < min_tl_gap || c.timeline_end() - t < min_tl_gap {
                return None;
            }
        }
        for &aid in &group_a_ids {
            let c = self.audio_clips.iter().find(|c| c.id == aid)?;
            if t - c.timeline_start < min_tl_gap || c.timeline_end() - t < min_tl_gap {
                return None;
            }
        }

        let right_lg = (group_v_ids.len() + group_a_ids.len() > 1).then(|| self.alloc_id());
        let mut return_id: Option<u64> = None;

        for vid in group_v_ids {
            if let Some(pos) = self.video_clip_idx_by_id(vid) {
                let spd = self.video_clips[pos].speed.clamp(0.25, 4.0) as f64;
                let src_t = self.video_clips[pos].src_in
                    + (t - self.video_clips[pos].timeline_start) * spd;
                let right_id = self.alloc_id();
                let mut right = self.video_clips[pos].clone();
                right.id = right_id;
                right.link_group = right_lg;
                right.timeline_start = t;
                right.src_in = src_t;
                self.video_clips[pos].src_out = src_t;
                self.video_clips.insert(pos + 1, right);
                if return_id.is_none() {
                    return_id = Some(right_id);
                }
            }
        }
        for aid in group_a_ids {
            if let Some(pos) = self.audio_clip_idx_by_id(aid) {
                let spd = self.audio_clips[pos].speed.clamp(0.25, 4.0) as f64;
                let src_t = self.audio_clips[pos].src_in
                    + (t - self.audio_clips[pos].timeline_start) * spd;
                let right_id = self.alloc_id();
                let mut right = self.audio_clips[pos].clone();
                right.id = right_id;
                right.link_group = right_lg;
                right.timeline_start = t;
                right.src_in = src_t;
                self.audio_clips[pos].src_out = src_t;
                self.audio_clips.insert(pos + 1, right);
                if return_id.is_none() {
                    return_id = Some(right_id);
                }
            }
        }
        self.reflow_video_clips();
        return_id
    }

    /// Deletes a clip. Linked clips are deleted together (rippling V1).
    /// Unlinked audio clips are deleted alone without touching V1 or other tracks.
    pub fn delete_clip(&mut self, clip_id: u64) -> bool {
        if !self.clip_exists(clip_id) {
            return false;
        }
        let lg = self.clip_link_group(clip_id);
        let had_video = if let Some(group) = lg {
            let v_before = self.video_clips.len();
            self.video_clips.retain(|c| c.link_group != Some(group));
            self.audio_clips.retain(|c| c.link_group != Some(group));
            self.video_clips.len() < v_before
        } else if let Some(pos) = self.video_clip_idx_by_id(clip_id) {
            self.video_clips.remove(pos);
            true
        } else if let Some(pos) = self.audio_clip_idx_by_id(clip_id) {
            self.audio_clips.remove(pos);
            false
        } else {
            return false;
        };
        if had_video {
            self.reflow_video_clips();
        }
        true
    }

    /// Trims a clip's `src_in`/`src_out`. Keeps linked siblings in lockstep and ripples V1.
    pub fn trim_clip_edges(&mut self, clip_id: u64, new_in: f64, new_out: f64) {
        let lg = self.clip_link_group(clip_id);
        let (orig_in, orig_out, max_d) = if let Some(pos) = self.video_clip_idx_by_id(clip_id) {
            let c = &self.video_clips[pos];
            let md = self
                .sources
                .get(c.source_idx)
                .map(|s| s.duration.max(0.05))
                .unwrap_or(c.src_out);
            (c.src_in, c.src_out, md)
        } else if let Some(pos) = self.audio_clip_idx_by_id(clip_id) {
            let c = &self.audio_clips[pos];
            let md = self
                .sources
                .get(c.source_idx)
                .map(|s| s.duration.max(0.05))
                .unwrap_or(c.src_out);
            (c.src_in, c.src_out, md)
        } else {
            return;
        };

        let min_len = 0.05_f64.min(max_d);
        let ni = if new_in.is_finite() { new_in } else { orig_in };
        let no = if new_out.is_finite() { new_out } else { orig_out };
        let clamped_in = ni.clamp(0.0, (max_d - min_len).max(0.0));
        let clamped_out = no.clamp(clamped_in + min_len, max_d);
        let d_in = clamped_in - orig_in;
        let d_out = clamped_out - orig_out;

        if let Some(group) = lg {
            let mut touched_video = false;
            for vc in &mut self.video_clips {
                if vc.link_group == Some(group) {
                    let md = self
                        .sources
                        .get(vc.source_idx)
                        .map(|s| s.duration.max(0.05))
                        .unwrap_or(vc.src_out);
                    let ml = 0.05_f64.min(md);
                    let a = (vc.src_in + d_in).clamp(0.0, (md - ml).max(0.0));
                    let b = (vc.src_out + d_out).clamp(a + ml, md);
                    vc.src_in = a;
                    vc.src_out = b;
                    touched_video = true;
                }
            }
            for ac in &mut self.audio_clips {
                if ac.link_group == Some(group) {
                    let md = self
                        .sources
                        .get(ac.source_idx)
                        .map(|s| s.duration.max(0.05))
                        .unwrap_or(ac.src_out);
                    let ml = 0.05_f64.min(md);
                    let a = (ac.src_in + d_in).clamp(0.0, (md - ml).max(0.0));
                    let b = (ac.src_out + d_out).clamp(a + ml, md);
                    ac.src_in = a;
                    ac.src_out = b;
                }
            }
            if touched_video {
                self.reflow_video_clips();
            }
        } else if let Some(pos) = self.video_clip_idx_by_id(clip_id) {
            self.video_clips[pos].src_in = clamped_in;
            self.video_clips[pos].src_out = clamped_out;
            self.reflow_video_clips();
        } else if let Some(pos) = self.audio_clip_idx_by_id(clip_id) {
            let old_in = self.audio_clips[pos].src_in;
            let spd = self.audio_clips[pos].speed.clamp(0.25, 4.0) as f64;
            self.audio_clips[pos].src_in = clamped_in;
            self.audio_clips[pos].src_out = clamped_out;
            // Shift timeline_start so trimming left edge keeps remaining audio anchored in place.
            let delta_t = (clamped_in - old_in) / spd;
            self.audio_clips[pos].timeline_start =
                (self.audio_clips[pos].timeline_start + delta_t).max(0.0);
        }
    }

    pub fn set_clip_speed(&mut self, clip_id: u64, speed: f32) {
        let spd = if speed.is_finite() {
            speed.clamp(0.25, 4.0)
        } else {
            1.0
        };
        let lg = self.clip_link_group(clip_id);
        if let Some(group) = lg {
            for vc in &mut self.video_clips {
                if vc.link_group == Some(group) {
                    vc.speed = spd;
                }
            }
            for ac in &mut self.audio_clips {
                if ac.link_group == Some(group) {
                    ac.speed = spd;
                }
            }
            self.reflow_video_clips();
        } else if let Some(pos) = self.video_clip_idx_by_id(clip_id) {
            self.video_clips[pos].speed = spd;
            self.reflow_video_clips();
        } else if let Some(pos) = self.audio_clip_idx_by_id(clip_id) {
            self.audio_clips[pos].speed = spd;
        }
    }

    pub fn move_video_clip(&mut self, clip_id: u64, delta: isize) -> Option<usize> {
        let idx = self.video_clip_idx_by_id(clip_id)?;
        if delta == 0 {
            return None;
        }
        let target = idx as isize + delta;
        if target < 0 || target >= self.video_clips.len() as isize {
            return None;
        }
        let t = target as usize;
        self.video_clips.swap(idx, t);
        self.reflow_video_clips();
        Some(t)
    }

    pub fn has_any_audible_audio(&self) -> bool {
        self.audio_clips.iter().any(|c| {
            let track_vol = self
                .audio_tracks
                .get(c.track_idx)
                .map(|t| t.volume)
                .unwrap_or(1.0);
            self.is_audio_track_audible(c.track_idx)
                && !c.muted
                && (c.volume * track_vol) > 0.001
                && c.effective_duration() > 0.05
        })
    }

    pub fn can_fast_copy(&self, opts: &VideoExportOpts) -> bool {
        if self.video_clips.len() != 1
            || self.video_muted
            || opts.frame_accurate
            || opts.loop_count > 1
            || opts.resolution != VideoResolution::Original
            || opts.target_mb.is_some_and(|mb| mb > 0.0)
        {
            return false;
        }
        let clip = &self.video_clips[0];
        let Some(src) = self.sources.get(clip.source_idx) else {
            return false;
        };
        if clip.has_visual_edits() {
            return false;
        }
        // Fast copy only if audio streams match the untouched original source streams exactly.
        if self.audio_clips.len() != src.audio_streams.len() {
            return false;
        }
        for ac in &self.audio_clips {
            let track_vol = self
                .audio_tracks
                .get(ac.track_idx)
                .map(|t| t.volume)
                .unwrap_or(1.0);
            if ac.source_idx != clip.source_idx
                || ac.link_group != clip.link_group
                || ac.muted
                || !self.is_audio_track_audible(ac.track_idx)
                || (ac.volume * track_vol - 1.0).abs() > 0.01
                || (ac.speed - 1.0).abs() > 0.005
                || (ac.timeline_start - clip.timeline_start).abs() > 0.01
                || (ac.src_in - clip.src_in).abs() > 0.01
                || (ac.src_out - clip.src_out).abs() > 0.01
            {
                return false;
            }
        }
        let fmt = opts.format.to_ascii_lowercase();
        let src_ext = src
            .path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        match fmt.as_str() {
            "mp4" | "mov" => {
                matches!(src.vcodec.as_str(), "h264" | "hevc" | "mpeg4")
                    && (src.acodec.is_empty()
                        || matches!(src.acodec.as_str(), "aac" | "mp3" | "alac"))
                    && matches!(src_ext.as_str(), "mp4" | "m4v" | "mov")
            }
            "mkv" => true,
            "webm" => {
                matches!(src.vcodec.as_str(), "vp8" | "vp9" | "av1")
                    && (src.acodec.is_empty() || matches!(src.acodec.as_str(), "opus" | "vorbis"))
            }
            _ => false,
        }
    }
}

pub fn format_timecode(secs: f64) -> String {
    let s = if secs.is_finite() { secs.max(0.0) } else { 0.0 };
    let total_tenths = (s * 10.0).round() as u64;
    let tenths = total_tenths % 10;
    let total_secs = total_tenths / 10;
    let sec = total_secs % 60;
    let min = (total_secs / 60) % 60;
    let hr = total_secs / 3600;
    if hr > 0 {
        format!("{:02}:{:02}:{:02}.{}", hr, min, sec, tenths)
    } else {
        format!("{:02}:{:02}.{}", min, sec, tenths)
    }
}

pub fn parse_timecode(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let parts: Vec<&str> = s.split(':').collect();
    match parts.len() {
        1 => {
            let v = parts[0].parse::<f64>().ok()?;
            (v.is_finite() && v >= 0.0).then_some(v)
        }
        2 => {
            let m = parts[0].parse::<f64>().ok()?;
            let sec = parts[1].parse::<f64>().ok()?;
            if m.is_finite() && sec.is_finite() && m >= 0.0 && (0.0..60.0).contains(&sec) {
                Some(m * 60.0 + sec)
            } else {
                None
            }
        }
        3 => {
            let h = parts[0].parse::<f64>().ok()?;
            let m = parts[1].parse::<f64>().ok()?;
            let sec = parts[2].parse::<f64>().ok()?;
            if h.is_finite()
                && m.is_finite()
                && sec.is_finite()
                && h >= 0.0
                && (0.0..60.0).contains(&m)
                && (0.0..60.0).contains(&sec)
            {
                Some(h * 3600.0 + m * 60.0 + sec)
            } else {
                None
            }
        }
        _ => None,
    }
}

pub fn build_atempo_chain(speed: f32) -> String {
    let mut rem = if speed.is_finite() {
        speed.clamp(0.25, 4.0) as f64
    } else {
        1.0
    };
    let mut filters = Vec::new();
    while rem > 2.0001 {
        filters.push("atempo=2.0".to_string());
        rem /= 2.0;
    }
    while rem < 0.4999 {
        filters.push("atempo=0.5".to_string());
        rem /= 0.5;
    }
    if (rem - 1.0).abs() > 0.001 || filters.is_empty() {
        let formatted = if (rem - 2.0).abs() < 0.001 {
            "atempo=2.0".to_string()
        } else if (rem - 0.5).abs() < 0.001 {
            "atempo=0.5".to_string()
        } else {
            format!("atempo={:.4}", rem)
        };
        filters.push(formatted);
    }
    filters.join(",")
}

fn parse_fps_str(raw: &str) -> f64 {
    if let Some((n, d)) = raw.split_once('/') {
        let num = n.parse::<f64>().unwrap_or(0.0);
        let den = d.parse::<f64>().unwrap_or(0.0);
        if den > 0.0 && num > 0.0 {
            let v = num / den;
            if v.is_finite() && (1.0..=240.0).contains(&v) {
                return v;
            }
        }
    } else if let Ok(v) = raw.parse::<f64>() {
        if v.is_finite() && (1.0..=240.0).contains(&v) {
            return v;
        }
    }
    30.0
}

fn even_dim(v: u32) -> u32 {
    let clamped = v.max(2);
    clamped & !1
}

pub fn oriented_dims(w: u32, h: u32, rotate_deg: u16) -> (u32, u32) {
    match rotate_deg % 360 {
        90 | 270 => (h.max(2), w.max(2)),
        _ => (w.max(2), h.max(2)),
    }
}

pub fn clip_geometry_dims(src: &VideoSource, clip: &VideoClip) -> (u32, u32) {
    let (ow, oh) = oriented_dims(src.width, src.height, clip.rotate_deg);
    if let Some([_, _, cw, ch]) = clip.crop {
        (
            even_dim(((ow as f32) * cw.clamp(0.05, 1.0)).round() as u32),
            even_dim(((oh as f32) * ch.clamp(0.05, 1.0)).round() as u32),
        )
    } else {
        (even_dim(ow), even_dim(oh))
    }
}

pub fn compute_output_dims(
    src: &VideoSource,
    clip: &VideoClip,
    res: VideoResolution,
) -> (u32, u32) {
    let (cw, ch) = clip_geometry_dims(src, clip);
    let Some(max_short) = res.max_short_side() else {
        return (even_dim(cw), even_dim(ch));
    };
    let short_side = cw.min(ch);
    if short_side <= max_short {
        return (even_dim(cw), even_dim(ch));
    }
    let scale = max_short as f64 / short_side as f64;
    let nw = ((cw as f64) * scale).round() as u32;
    let nh = ((ch as f64) * scale).round() as u32;
    (even_dim(nw), even_dim(nh))
}

/// Scales so the longest side is at most `max_side`, preserving exact aspect ratio without upscaling.
fn fit_max_side_even(w: u32, h: u32, max_side: u32) -> (u32, u32) {
    let w = w.max(2);
    let h = h.max(2);
    let long = w.max(h);
    if long <= max_side {
        return (even_dim(w), even_dim(h));
    }
    let scale = max_side as f64 / long as f64;
    (
        even_dim(((w as f64) * scale).round() as u32),
        even_dim(((h as f64) * scale).round() as u32),
    )
}

fn push_orient_filters(vf: &mut Vec<String>, rotate_deg: u16, flip_h: bool, flip_v: bool) {
    match rotate_deg % 360 {
        90 => vf.push("transpose=1".into()),
        180 => vf.push("transpose=1,transpose=1".into()),
        270 => vf.push("transpose=2".into()),
        _ => {}
    }
    if flip_h {
        vf.push("hflip".into());
    }
    if flip_v {
        vf.push("vflip".into());
    }
}

fn push_crop_filter(vf: &mut Vec<String>, ow: u32, oh: u32, crop: Option<[f32; 4]>) -> (u32, u32) {
    let Some([cx, cy, cw, ch]) = crop else {
        return (even_dim(ow), even_dim(oh));
    };
    let w = even_dim(((ow as f32) * cw.clamp(0.05, 1.0)).round() as u32).min(even_dim(ow));
    let h = even_dim(((oh as f32) * ch.clamp(0.05, 1.0)).round() as u32).min(even_dim(oh));
    let max_x = ow.saturating_sub(w);
    let max_y = oh.saturating_sub(h);
    let x = (((ow as f32) * cx.clamp(0.0, 1.0)).round() as u32).min(max_x) & !1;
    let y = (((oh as f32) * cy.clamp(0.0, 1.0)).round() as u32).min(max_y) & !1;
    vf.push(format!("crop={}:{}:{}:{}", w, h, x, y));
    (w, h)
}

fn build_blur_graph_segment(
    in_label: &str,
    out_label: &str,
    frame_w: u32,
    frame_h: u32,
    blurs: &[BlurRegion],
    prefix: &str,
) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = in_label.to_string();
    let fw = frame_w.max(8);
    let fh = frame_h.max(8);
    for (bi, reg) in blurs.iter().enumerate() {
        let next = if bi + 1 == blurs.len() {
            out_label.to_string()
        } else {
            format!("{}_b{}", prefix, bi)
        };
        let raw_w = ((fw as f32) * reg.w.clamp(0.02, 1.0)).round() as u32;
        let raw_h = ((fh as f32) * reg.h.clamp(0.02, 1.0)).round() as u32;
        if reg.delogo {
            // FFmpeg delogo requires x>=1, y>=1, x+w<=fw-1, y+h<=fh-1.
            let max_w = fw.saturating_sub(2).max(4);
            let max_h = fh.saturating_sub(2).max(4);
            let w = raw_w.clamp(4, max_w);
            let h = raw_h.clamp(4, max_h);
            let x = (((fw as f32) * reg.x.clamp(0.0, 1.0)).round() as u32)
                .clamp(1, fw.saturating_sub(w + 1).max(1));
            let y = (((fh as f32) * reg.y.clamp(0.0, 1.0)).round() as u32)
                .clamp(1, fh.saturating_sub(h + 1).max(1));
            parts.push(format!(
                "[{}]delogo=x={}:y={}:w={}:h={}[{}]",
                cur, x, y, w, h, next
            ));
        } else {
            let w = even_dim(raw_w.clamp(4, fw));
            let h = even_dim(raw_h.clamp(4, fh));
            let x = (((fw as f32) * reg.x.clamp(0.0, 1.0)).round() as u32)
                .min(fw.saturating_sub(w));
            let y = (((fh as f32) * reg.y.clamp(0.0, 1.0)).round() as u32)
                .min(fh.saturating_sub(h));
            let radius = (w.min(h) / 4).clamp(1, 16);
            let base = format!("{}_base{}", prefix, bi);
            let patch = format!("{}_patch{}", prefix, bi);
            let blurred = format!("{}_blur{}", prefix, bi);
            parts.push(format!("[{}]split=2[{}][{}]", cur, base, patch));
            parts.push(format!(
                "[{}]crop={}:{}:{}:{},boxblur=luma_radius={}:chroma_radius={}[{}]",
                patch, w, h, x, y, radius, radius.min(8), blurred
            ));
            parts.push(format!("[{}][{}]overlay={}:{}[{}]", base, blurred, x, y, next));
        }
        cur = next;
    }
    if blurs.is_empty() {
        parts.push(format!("[{}]null[{}]", cur, out_label));
    }
    parts
}

fn ffprobe_json(path: &Path) -> Result<Value, String> {
    let ffprobe =
        find_binary("ffprobe").ok_or("ffprobe not found. Install FFmpeg in Settings → Updates.")?;
    let mut cmd = Command::new(ffprobe);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args([
        "-v",
        "quiet",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
        "-i",
    ])
    .arg(path);
    let out = run_command_with_timeout(&mut cmd, Duration::from_secs(15), "ffprobe media")?;
    if !out.status.success() {
        return Err("Failed to inspect media file".into());
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("Invalid ffprobe JSON: {}", e))
}

fn parse_audio_streams(val: &Value) -> Vec<AudioStreamInfo> {
    let mut out = Vec::new();
    let Some(streams) = val.get("streams").and_then(|s| s.as_array()) else {
        return out;
    };
    let mut rel_idx = 0usize;
    for st in streams {
        let st_type = st.get("codec_type").and_then(|s| s.as_str()).unwrap_or("");
        if st_type != "audio" {
            continue;
        }
        let codec = st
            .get("codec_name")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let channels = st.get("channels").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
        let title = st
            .pointer("/tags/title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let lang = st
            .pointer("/tags/language")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("und"));
        let label = match (title, lang) {
            (Some(t), _) => t.to_string(),
            (None, Some(l)) => format!("A{} ({})", rel_idx + 1, l),
            (None, None) => format!("A{}", rel_idx + 1),
        };
        out.push(AudioStreamInfo {
            stream_index: rel_idx,
            codec,
            channels,
            label,
        });
        rel_idx += 1;
    }
    out
}

pub fn probe_video(path: &Path) -> Result<VideoSource, String> {
    let val = ffprobe_json(path)?;
    let mut duration = val
        .pointer("/format/duration")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    let mut width = 0u32;
    let mut height = 0u32;
    let mut fps = 30.0_f64;
    let mut vcodec = String::new();
    if let Some(streams) = val.get("streams").and_then(|s| s.as_array()) {
        for st in streams {
            let st_type = st.get("codec_type").and_then(|s| s.as_str()).unwrap_or("");
            if st_type == "video" && vcodec.is_empty() {
                let disp = st
                    .pointer("/disposition/attached_pic")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                if disp == 1 {
                    continue;
                }
                vcodec = st
                    .get("codec_name")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                width = st.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                height = st.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                let r_fps = st
                    .get("r_frame_rate")
                    .and_then(|s| s.as_str())
                    .unwrap_or("30/1");
                fps = parse_fps_str(r_fps);
                if duration <= 0.0 {
                    duration = st
                        .get("duration")
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(0.0);
                }
            }
        }
    }
    if vcodec.is_empty() || width == 0 || height == 0 {
        return Err("File contains no valid video stream".into());
    }
    if !duration.is_finite() || duration <= 0.0 {
        duration = 1.0;
    }
    let audio_streams = parse_audio_streams(&val);
    let has_audio = !audio_streams.is_empty();
    let acodec = audio_streams
        .first()
        .map(|s| s.codec.clone())
        .unwrap_or_default();
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("video")
        .to_string();
    Ok(VideoSource {
        path: path.to_path_buf(),
        name,
        duration,
        width,
        height,
        fps,
        has_audio,
        audio_streams,
        vcodec,
        acodec,
        is_audio_only: false,
    })
}

pub fn probe_audio(path: &Path) -> Result<VideoSource, String> {
    let val = ffprobe_json(path)?;
    let audio_streams = parse_audio_streams(&val);
    if audio_streams.is_empty() {
        return Err("File contains no audio stream".into());
    }
    let duration = val
        .pointer("/format/duration")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d > 0.0)
        .unwrap_or(1.0);
    let acodec = audio_streams[0].codec.clone();
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("audio")
        .to_string();
    Ok(VideoSource {
        path: path.to_path_buf(),
        name,
        duration,
        width: 0,
        height: 0,
        fps: 0.0,
        has_audio: true,
        audio_streams,
        vcodec: String::new(),
        acodec,
        is_audio_only: true,
    })
}

pub fn probe_media(path: &Path) -> Result<VideoSource, String> {
    if is_audio_path(path) {
        return probe_audio(path);
    }
    probe_video(path).or_else(|_| probe_audio(path))
}

/// Converts any decoded image into strictly opaque RGBA (`alpha == 255` for every pixel).
fn image_to_opaque_rgba(img: image::DynamicImage) -> (Vec<u8>, u32, u32) {
    let rgb = img.to_rgb8();
    let (w, h) = rgb.dimensions();
    let src = rgb.into_raw();
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for px in src.as_chunks::<3>().0 {
        rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
    }
    (rgba, w, h)
}

pub fn rgb24_to_opaque_rgba(rgb: &[u8]) -> Vec<u8> {
    let pixels = rgb.len() / 3;
    let mut rgba = Vec::with_capacity(pixels * 4);
    for px in rgb.as_chunks::<3>().0 {
        rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
    }
    rgba
}

pub fn extract_frame_rgba(
    path: &Path,
    time_secs: f64,
    max_side: u32,
    rotate_deg: u16,
    flip_h: bool,
    flip_v: bool,
) -> Result<(Vec<u8>, u32, u32), String> {
    let ffmpeg = find_binary("ffmpeg").ok_or("FFmpeg not found")?;
    let ts = time_secs.max(0.0);
    let m = max_side.max(64);
    let mut vf = Vec::new();
    push_orient_filters(&mut vf, rotate_deg, flip_h, flip_v);
    vf.push(format!(
        "scale='if(gte(iw,ih),min({},iw),-2)':'if(gte(iw,ih),-2,min({},ih))'",
        m, m
    ));
    vf.push("format=rgb24".into());
    let vf_str = vf.join(",");

    let mut cmd = Command::new(ffmpeg);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["-hide_banner", "-loglevel", "error", "-ss"])
        .arg(format!("{:.3}", ts))
        .arg("-i")
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-vf",
            &vf_str,
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "-",
        ]);
    let out = run_command_with_timeout(&mut cmd, Duration::from_secs(12), "extract frame")?;
    if !out.status.success() || out.stdout.is_empty() {
        return Err("Could not decode video frame".into());
    }
    let img = image::load_from_memory(&out.stdout)
        .map_err(|e| format!("Failed to decode frame PNG: {}", e))?;
    Ok(image_to_opaque_rgba(img))
}

fn split_png_stream(buf: &[u8]) -> Vec<&[u8]> {
    const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";
    let mut out = Vec::new();
    let mut pos = 0;
    while pos + PNG_MAGIC.len() <= buf.len() {
        let Some(rel_start) = buf[pos..]
            .windows(PNG_MAGIC.len())
            .position(|w| w == PNG_MAGIC)
        else {
            break;
        };
        let start = pos + rel_start;
        let next_search = start + PNG_MAGIC.len();
        let next_start = buf[next_search..]
            .windows(PNG_MAGIC.len())
            .position(|w| w == PNG_MAGIC)
            .map(|r| next_search + r)
            .unwrap_or(buf.len());
        out.push(&buf[start..next_start]);
        pos = next_start;
    }
    out
}

pub fn extract_filmstrip(
    path: &Path,
    duration: f64,
    max_thumbs: usize,
) -> Result<Vec<(Vec<u8>, u32, u32)>, String> {
    let ffmpeg = find_binary("ffmpeg").ok_or("FFmpeg not found")?;
    let count = max_thumbs.clamp(4, 14);
    let dur = duration.max(0.2);
    let fps = (count as f64 / dur).max(0.05);
    let vf = format!("fps={:.4},scale=96:-2,format=rgb24", fps);

    let mut cmd = Command::new(ffmpeg);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(path)
        .args([
            "-vf",
            &vf,
            "-frames:v",
            &count.to_string(),
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "-",
        ]);
    let out = run_command_with_timeout(&mut cmd, Duration::from_secs(20), "extract filmstrip")?;
    if !out.status.success() || out.stdout.is_empty() {
        return Err("Failed to generate thumbnails".into());
    }
    let mut frames = Vec::new();
    for chunk in split_png_stream(&out.stdout) {
        if let Ok(img) = image::load_from_memory(chunk) {
            frames.push(image_to_opaque_rgba(img));
        }
    }
    Ok(frames)
}

fn unique_out_path(out_dir: &Path, stem: &str, suffix: &str, ext: &str) -> PathBuf {
    let safe_stem = sanitize_windows_stem(stem, "video");
    let first = out_dir.join(format!("{}-{}.{}", safe_stem, suffix, ext));
    if !first.exists() {
        return first;
    }
    for n in 2..=9999 {
        let cand = out_dir.join(format!("{}-{}-{}.{}", safe_stem, suffix, n, ext));
        if !cand.exists() {
            return cand;
        }
    }
    out_dir.join(format!(
        "{}-{}-{}.{}",
        safe_stem,
        suffix,
        Uuid::new_v4().simple(),
        ext
    ))
}

pub fn grab_frame_png(
    source: &VideoSource,
    clip: &VideoClip,
    src_time: f64,
    out_dir: &Path,
) -> Result<PathBuf, String> {
    let ffmpeg = find_binary("ffmpeg").ok_or("FFmpeg not found")?;
    std::fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let stem = source
        .path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("video");
    let out_path = unique_out_path(out_dir, stem, "frame", "png");
    let tmp_path = out_dir.join(format!(".hustfy-frame-{}.png", Uuid::new_v4().simple()));

    let mut filter_parts = Vec::new();
    let mut pre = Vec::new();
    push_orient_filters(&mut pre, clip.rotate_deg, clip.flip_h, clip.flip_v);
    let (ow, oh) = oriented_dims(source.width, source.height, clip.rotate_deg);
    let (cw, ch) = push_crop_filter(&mut pre, ow, oh, clip.crop);
    if pre.is_empty() {
        filter_parts.push("[0:v]null[pre]".into());
    } else {
        filter_parts.push(format!("[0:v]{}[pre]", pre.join(",")));
    }
    filter_parts.extend(build_blur_graph_segment("pre", "vout", cw, ch, &clip.blurs, "gf"));
    let fc = filter_parts.join(";");

    let mut cmd = Command::new(ffmpeg);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-ss"])
        .arg(format!("{:.3}", src_time.clamp(0.0, source.duration)))
        .arg("-i")
        .arg(&source.path)
        .args(["-frames:v", "1", "-filter_complex", &fc, "-map", "[vout]"])
        .arg(&tmp_path);
    let out = run_command_with_timeout(&mut cmd, Duration::from_secs(20), "grab frame")?;
    if !out.status.success() || !tmp_path.is_file() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err("Failed to capture frame".into());
    }
    replace_file_atomic(&tmp_path, &out_path)?;
    Ok(out_path)
}

/// Shared multi-track audio filter graph builder for both preview and export.
fn build_audio_mix_graph(
    timeline: &VideoTimeline,
    start_t: f64,
    total_dur: f64,
    out_label: &str,
) -> Vec<String> {
    let mut parts = Vec::new();
    let mut labels = Vec::new();
    let st = start_t.clamp(0.0, (total_dur - 0.05).max(0.0));
    let mut k = 0usize;

    for ac in &timeline.audio_clips {
        let Some(src) = timeline.sources.get(ac.source_idx) else {
            continue;
        };
        if ac.audio_stream_idx >= src.audio_streams.len() {
            continue;
        }
        let track_vol = timeline
            .audio_tracks
            .get(ac.track_idx)
            .map(|t| t.volume)
            .unwrap_or(1.0);
        let eff_vol = (ac.volume * track_vol).clamp(0.0, 2.0);
        if !timeline.is_audio_track_audible(ac.track_idx)
            || ac.muted
            || eff_vol <= 0.001
            || ac.effective_duration() <= 0.05
        {
            continue;
        }
        let spd = ac.speed.clamp(0.25, 4.0);
        let atempo = build_atempo_chain(spd);
        let delay_ms = (ac.timeline_start.max(0.0) * 1000.0).round() as u64;
        let lbl = format!("ax{}", k);
        let delay_part = if delay_ms > 0 {
            format!(",adelay={}|{}", delay_ms, delay_ms)
        } else {
            String::new()
        };
        parts.push(format!(
            "[{}:a:{}]atrim=start={:.4}:end={:.4},asetpts=PTS-STARTPTS,{},volume={:.3},aresample=48000,aformat=channel_layouts=stereo{}[{}]",
            ac.source_idx, ac.audio_stream_idx, ac.src_in, ac.src_out, atempo, eff_vol, delay_part, lbl
        ));
        labels.push(format!("[{}]", lbl));
        k += 1;
    }

    if k == 0 {
        let dur = (total_dur - st).max(0.05);
        parts.push(format!("anullsrc=r=48000:cl=stereo:d={:.4}[{}]", dur, out_label));
    } else if k == 1 {
        parts.push(format!(
            "{}apad=whole_dur={:.4},atrim=start={:.4}:end={:.4},asetpts=PTS-STARTPTS[{}]",
            labels[0], total_dur, st, total_dur, out_label
        ));
    } else {
        parts.push(format!(
            "{}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0,apad=whole_dur={:.4},atrim=start={:.4}:end={:.4},asetpts=PTS-STARTPTS[{}]",
            labels.join(""),
            k,
            total_dur,
            st,
            total_dur,
            out_label
        ));
    }
    parts
}

/// Builds preview decoder FFmpeg args outputting opaque `rgb24` frames and mixed `s16le` stereo audio.
pub fn build_preview_args(
    timeline: &VideoTimeline,
    start_t: f64,
    half_res: bool,
    preview_fps: u32,
) -> Option<(Vec<String>, Vec<String>, u32, u32)> {
    if timeline.video_clips.is_empty() && timeline.audio_clips.is_empty() {
        return None;
    }
    let total = timeline.total_duration().max(0.05);
    let st = start_t.clamp(0.0, (total - 0.05).max(0.0));
    let max_side = if half_res { 640 } else { 1280 };

    let mut inputs: Vec<String> = Vec::new();
    for s in &timeline.sources {
        inputs.push("-i".into());
        inputs.push(s.path.to_string_lossy().to_string());
    }

    let (out_w, out_h, v_fc) = if let Some(first_clip) = timeline.video_clips.first() {
        let first_src = timeline.sources.get(first_clip.source_idx)?;
        let (base_w, base_h) = clip_geometry_dims(first_src, first_clip);
        let (ow_fit, oh_fit) = fit_max_side_even(base_w, base_h, max_side);
        let mut v_filters = Vec::new();
        let mut v_labels = Vec::new();
        for (ci, clip) in timeline.video_clips.iter().enumerate() {
            let src = timeline.sources.get(clip.source_idx)?;
            let spd = clip.speed.clamp(0.25, 4.0);
            let mut vf = vec![
                format!("trim=start={:.4}:end={:.4}", clip.src_in, clip.src_out),
                format!("setpts=(PTS-STARTPTS)/{:.4}", spd),
            ];
            push_orient_filters(&mut vf, clip.rotate_deg, clip.flip_h, clip.flip_v);
            let (ow, oh) = oriented_dims(src.width, src.height, clip.rotate_deg);
            let (cw, ch) = push_crop_filter(&mut vf, ow, oh, clip.crop);
            let pre_lbl = format!("pvpre{}", ci);
            let post_lbl = format!("pvpost{}", ci);
            let out_lbl = format!("pv{}", ci);
            v_filters.push(format!("[{}:v]{}[{}]", clip.source_idx, vf.join(","), pre_lbl));
            v_filters.extend(build_blur_graph_segment(
                &pre_lbl,
                &post_lbl,
                cw,
                ch,
                &clip.blurs,
                &format!("pb{}", ci),
            ));
            v_filters.push(format!(
                "[{}]scale={}:{}:force_original_aspect_ratio=decrease,pad={}:{}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps={},format=rgb24[{}]",
                post_lbl, ow_fit, oh_fit, ow_fit, oh_fit, preview_fps, out_lbl
            ));
            v_labels.push(format!("[{}]", out_lbl));
        }
        let n = timeline.video_clips.len();
        let fc = if n == 1 {
            format!(
                "{};{}trim=start={:.4},setpts=PTS-STARTPTS[vout]",
                v_filters.join(";"),
                v_labels[0],
                st
            )
        } else {
            format!(
                "{};{}concat=n={}:v=1:a=0,trim=start={:.4},setpts=PTS-STARTPTS[vout]",
                v_filters.join(";"),
                v_labels.join(""),
                n,
                st
            )
        };
        (ow_fit, oh_fit, fc)
    } else {
        let dur = (total - st).max(0.05);
        (
            640,
            360,
            format!(
                "color=c=black:s=640x360:r={}:d={:.4},format=rgb24[vout]",
                preview_fps, dur
            ),
        )
    };

    let mut v_args = vec!["-hide_banner".into(), "-loglevel".into(), "error".into()];
    if !timeline.video_clips.is_empty() {
        v_args.extend(inputs.iter().cloned());
    }
    v_args.extend([
        "-filter_complex".into(),
        v_fc,
        "-map".into(),
        "[vout]".into(),
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "rgb24".into(),
        "-".into(),
    ]);

    let a_fc = build_audio_mix_graph(timeline, st, total, "aout").join(";");
    let mut a_args = vec!["-hide_banner".into(), "-loglevel".into(), "error".into()];
    a_args.extend(inputs);
    a_args.extend([
        "-filter_complex".into(),
        a_fc,
        "-map".into(),
        "[aout]".into(),
        "-vn".into(),
        "-f".into(),
        "s16le".into(),
        "-ar".into(),
        "48000".into(),
        "-ac".into(),
        "2".into(),
        "-".into(),
    ]);

    Some((v_args, a_args, out_w, out_h))
}

pub fn build_export_args(
    timeline: &VideoTimeline,
    opts: &VideoExportOpts,
    out_path: &Path,
    hw_h264: Option<&str>,
) -> Result<Vec<String>, String> {
    if timeline.video_clips.is_empty() {
        return Err("Add at least one video clip first".into());
    }
    let fmt = opts.format.to_ascii_lowercase();
    if !matches!(fmt.as_str(), "mp4" | "mkv" | "webm" | "mov") {
        return Err(format!("Unsupported export format: {}", fmt));
    }

    if timeline.can_fast_copy(opts) {
        let clip = &timeline.video_clips[0];
        let src = timeline
            .sources
            .get(clip.source_idx)
            .ok_or("Missing source clip")?;
        let mut args = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-ss".into(),
            format!("{:.4}", clip.src_in),
            "-to".into(),
            format!("{:.4}", clip.src_out),
            "-i".into(),
            src.path.to_string_lossy().to_string(),
            "-map".into(),
            "0:v:0".into(),
        ];
        for k in 0..src.audio_streams.len() {
            args.extend(["-map".into(), format!("0:a:{}", k)]);
        }
        args.extend([
            "-c".into(),
            "copy".into(),
            "-avoid_negative_ts".into(),
            "make_zero".into(),
        ]);
        if matches!(fmt.as_str(), "mp4" | "mov") {
            args.extend(["-movflags".into(), "+faststart".into()]);
        }
        args.push(out_path.to_string_lossy().to_string());
        return Ok(args);
    }

    let first_clip = &timeline.video_clips[0];
    let first_src = timeline
        .sources
        .get(first_clip.source_idx)
        .ok_or("Missing source clip")?;
    let (out_w, out_h) = compute_output_dims(first_src, first_clip, opts.resolution);
    let target_fps = first_src.fps.clamp(12.0, 60.0);

    let mut args = vec!["-y".into(), "-hide_banner".into(), "-loglevel".into(), "error".into()];
    for s in &timeline.sources {
        args.push("-i".into());
        args.push(s.path.to_string_lossy().to_string());
    }

    let mut fc_parts = Vec::new();
    let mut v_labels = Vec::new();

    for (ci, clip) in timeline.video_clips.iter().enumerate() {
        let src = timeline
            .sources
            .get(clip.source_idx)
            .ok_or("Missing source clip")?;
        let spd = clip.speed.clamp(0.25, 4.0);
        let mut vf = vec![
            format!("trim=start={:.4}:end={:.4}", clip.src_in, clip.src_out),
            format!("setpts=(PTS-STARTPTS)/{:.4}", spd),
        ];
        push_orient_filters(&mut vf, clip.rotate_deg, clip.flip_h, clip.flip_v);
        let (ow, oh) = oriented_dims(src.width, src.height, clip.rotate_deg);
        let (cw, ch) = push_crop_filter(&mut vf, ow, oh, clip.crop);

        let vpre = format!("vpre{}", ci);
        let vpost = format!("vpost{}", ci);
        let vout = format!("vseg{}", ci);
        fc_parts.push(format!("[{}:v]{}[{}]", clip.source_idx, vf.join(","), vpre));
        fc_parts.extend(build_blur_graph_segment(
            &vpre,
            &vpost,
            cw,
            ch,
            &clip.blurs,
            &format!("vb{}", ci),
        ));
        fc_parts.push(format!(
            "[{}]scale={}:{}:force_original_aspect_ratio=decrease,pad={}:{}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps={:.3},format=yuv420p[{}]",
            vpost, out_w, out_h, out_w, out_h, target_fps, vout
        ));
        v_labels.push(format!("[{}]", vout));
    }

    let v_dur = timeline.video_duration().max(0.05);
    if timeline.video_clips.len() == 1 {
        fc_parts.push("[vseg0]null[vcat]".into());
    } else {
        fc_parts.push(format!(
            "{}concat=n={}:v=1:a=0[vcat]",
            v_labels.join(""),
            timeline.video_clips.len()
        ));
    }

    // Mix all audible audio tracks (A1, A2, A3...) over the video duration.
    fc_parts.extend(build_audio_mix_graph(timeline, 0.0, v_dur, "acat"));

    let loop_n = opts.loop_count.clamp(1, 8) as usize;
    let total_dur = (v_dur * loop_n as f64).max(0.05);
    if loop_n > 1 {
        let v_sp: Vec<String> = (0..loop_n).map(|i| format!("vl{}", i)).collect();
        let a_sp: Vec<String> = (0..loop_n).map(|i| format!("al{}", i)).collect();
        fc_parts.push(format!(
            "[vcat]split={}{}",
            loop_n,
            v_sp.iter().map(|s| format!("[{}]", s)).collect::<String>()
        ));
        fc_parts.push(format!(
            "[acat]asplit={}{}",
            loop_n,
            a_sp.iter().map(|s| format!("[{}]", s)).collect::<String>()
        ));
        let pairs: String = v_sp
            .iter()
            .zip(a_sp.iter())
            .map(|(v, a)| format!("[{}][{}]", v, a))
            .collect();
        fc_parts.push(format!("{}concat=n={}:v=1:a=1[vfin][afin]", pairs, loop_n));
    } else {
        fc_parts.push("[vcat]null[vfin];[acat]anull[afin]".into());
    }

    args.extend([
        "-filter_complex".into(),
        fc_parts.join(";"),
        "-map".into(),
        "[vfin]".into(),
        "-map".into(),
        "[afin]".into(),
    ]);

    let target_audio_kbps: f64 = match opts.target_mb {
        Some(mb) if mb > 0.0 && mb <= 10.0 => 96.0,
        _ => 128.0,
    };
    let target_v_kbps = opts
        .target_mb
        .filter(|mb| mb.is_finite() && *mb > 0.0)
        .map(|mb| {
            let total_bits = (mb as f64) * 8_388_608.0 * 0.94;
            let audio_bits = target_audio_kbps * 1000.0 * total_dur;
            let v_kbps = ((total_bits - audio_bits) / total_dur / 1000.0).max(150.0);
            v_kbps.round() as u32
        });

    if fmt == "webm" {
        args.extend(["-c:v".into(), "libvpx-vp9".into(), "-row-mt".into(), "1".into()]);
        if let Some(kbps) = target_v_kbps {
            args.extend([
                "-b:v".into(),
                format!("{}k", kbps),
                "-maxrate".into(),
                format!("{}k", kbps.saturating_mul(12) / 10),
                "-bufsize".into(),
                format!("{}k", kbps.saturating_mul(2)),
            ]);
        } else {
            args.extend(["-crf".into(), "30".into(), "-b:v".into(), "0".into()]);
        }
        args.extend([
            "-c:a".into(),
            "libopus".into(),
            "-b:a".into(),
            format!("{}k", target_audio_kbps as u32),
        ]);
    } else {
        if let Some(hw) = hw_h264 {
            args.extend(["-c:v".into(), hw.into()]);
            if let Some(kbps) = target_v_kbps {
                args.extend([
                    "-b:v".into(),
                    format!("{}k", kbps),
                    "-maxrate".into(),
                    format!("{}k", kbps.saturating_mul(12) / 10),
                    "-bufsize".into(),
                    format!("{}k", kbps.saturating_mul(2)),
                ]);
            } else {
                match hw {
                    "h264_nvenc" => {
                        args.extend(["-preset".into(), "p4".into(), "-cq".into(), "21".into()])
                    }
                    "h264_qsv" => args.extend(["-global_quality".into(), "21".into()]),
                    _ => args.extend(["-quality".into(), "balanced".into()]),
                }
            }
        } else {
            args.extend(["-c:v".into(), "libx264".into(), "-preset".into(), "medium".into()]);
            if let Some(kbps) = target_v_kbps {
                args.extend([
                    "-b:v".into(),
                    format!("{}k", kbps),
                    "-maxrate".into(),
                    format!("{}k", kbps.saturating_mul(12) / 10),
                    "-bufsize".into(),
                    format!("{}k", kbps.saturating_mul(2)),
                ]);
            } else {
                args.extend(["-crf".into(), "20".into()]);
            }
        }
        args.extend([
            "-pix_fmt".into(),
            "yuv420p".into(),
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            format!("{}k", target_audio_kbps as u32),
        ]);
        if matches!(fmt.as_str(), "mp4" | "mov") {
            args.extend(["-movflags".into(), "+faststart".into()]);
        }
    }

    args.push(out_path.to_string_lossy().to_string());
    Ok(args)
}

fn run_ffmpeg_with_progress(
    ffmpeg: &Path,
    args: &[String],
    total_dur: f64,
    core: &AppCore,
    session: u64,
    stage: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<(), String> {
    let mut cmd = Command::new(ffmpeg);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.arg("-progress").arg("pipe:1").arg("-nostats").args(args);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to start FFmpeg: {}", e))?;
    let job = ScopedJob::new();
    #[cfg(windows)]
    if let Some(ref j) = job {
        use std::os::windows::io::AsRawHandle;
        j.assign_handle(child.as_raw_handle() as isize);
    }
    let stderr_handle = child.stderr.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = s.read_to_string(&mut buf);
            buf
        })
    });
    let stdout = child.stdout.take();
    let cancel_poll = Arc::clone(cancel);
    let total_us = (total_dur.max(0.1) * 1_000_000.0).max(1.0);
    let stage_s = stage.to_string();
    let tx = core.events.clone();

    if let Some(out) = stdout {
        let reader = BufReader::new(out);
        for line in reader.lines().map_while(Result::ok) {
            if cancel_poll.load(Ordering::Acquire) {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Cancelled".into());
            }
            if let Some(raw) = line
                .strip_prefix("out_time_us=")
                .or_else(|| line.strip_prefix("out_time_ms="))
            {
                if let Ok(us) = raw.trim().parse::<f64>() {
                    let pct = ((us / total_us) * 100.0).clamp(0.0, 99.0) as f32;
                    let _ = tx.send(CoreEvent::VideoExportProgress {
                        session,
                        pct,
                        stage: stage_s.clone(),
                    });
                }
            }
        }
    }

    if cancel_poll.load(Ordering::Acquire) {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Cancelled".into());
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let stderr_txt = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    drop(job);
    if !status.success() {
        let line = stderr_txt
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("FFmpeg export failed");
        return Err(line.trim().to_string());
    }
    Ok(())
}

pub fn export_timeline(
    core: &Arc<AppCore>,
    session: u64,
    timeline: &VideoTimeline,
    opts: &VideoExportOpts,
    out_dir: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, String> {
    let ffmpeg =
        find_binary("ffmpeg").ok_or("FFmpeg not found. Install FFmpeg in Settings → Updates.")?;
    std::fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let first_clip = timeline
        .video_clips
        .first()
        .ok_or("Add at least one video clip first")?;
    let first_src = timeline
        .sources
        .get(first_clip.source_idx)
        .ok_or("Missing source clip")?;
    let stem = first_src
        .path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("video");
    let fmt = opts.format.to_ascii_lowercase();
    let final_path = unique_out_path(out_dir, stem, "edited", &fmt);
    let tmp_path = out_dir.join(format!(".hustfy-video-{}.{}", Uuid::new_v4().simple(), fmt));
    let total_dur = (timeline.video_duration() * opts.loop_count.clamp(1, 8) as f64).max(0.1);

    let fast = timeline.can_fast_copy(opts);
    let hw_enc = if !fast && fmt != "webm" {
        probe_hw_h264_encoder(&ffmpeg)
    } else {
        None
    };

    let stage = if fast { "Fast copy…" } else { "Exporting…" };
    let args = build_export_args(timeline, opts, &tmp_path, hw_enc)?;
    let res = run_ffmpeg_with_progress(&ffmpeg, &args, total_dur, core, session, stage, cancel);

    match res {
        Ok(()) => {}
        Err(e) if e == "Cancelled" => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
        Err(_gpu_err) if hw_enc.is_some() => {
            let _ = std::fs::remove_file(&tmp_path);
            let cpu_args = build_export_args(timeline, opts, &tmp_path, None)?;
            if let Err(e2) = run_ffmpeg_with_progress(
                &ffmpeg,
                &cpu_args,
                total_dur,
                core,
                session,
                "Exporting (CPU)…",
                cancel,
            ) {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(e2);
            }
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
    }

    if !tmp_path.is_file() || std::fs::metadata(&tmp_path).map(|m| m.len()).unwrap_or(0) == 0 {
        let _ = std::fs::remove_file(&tmp_path);
        return Err("Export produced an empty file".into());
    }
    replace_file_atomic(&tmp_path, &final_path)?;
    let _ = core.events.send(CoreEvent::VideoExportProgress {
        session,
        pct: 100.0,
        stage: "Done".into(),
    });
    Ok(final_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_src(name: &str, dur: f64, w: u32, h: u32, n_audio: usize) -> VideoSource {
        let audio_streams: Vec<AudioStreamInfo> = (0..n_audio)
            .map(|i| AudioStreamInfo {
                stream_index: i,
                codec: "aac".into(),
                channels: 2,
                label: format!("A{}", i + 1),
            })
            .collect();
        VideoSource {
            path: PathBuf::from(name),
            name: name.into(),
            duration: dur,
            width: w,
            height: h,
            fps: 30.0,
            has_audio: n_audio > 0,
            acodec: if n_audio > 0 { "aac".into() } else { "".into() },
            audio_streams,
            vcodec: "h264".into(),
            is_audio_only: false,
        }
    }

    #[test]
    fn linked_multi_audio_split_unlink_delete_and_trim() {
        let mut tl = VideoTimeline::default();
        assert!(tl.locate_video_at(0.0).is_none());

        let vid_id = tl.add_source_clip(dummy_src("obs.mkv", 10.0, 1920, 1080, 2)).unwrap();
        assert_eq!(tl.video_clips.len(), 1);
        assert_eq!(tl.audio_clips.len(), 2);
        assert!(tl.is_clip_linked(vid_id));
        assert_eq!(tl.audio_clips[0].track_idx, 0);
        assert_eq!(tl.audio_clips[1].track_idx, 1);

        // Edge split refused
        assert!(tl.split_at(0.02, None).is_none());
        assert!(tl.split_at(9.98, None).is_none());

        // Middle split splits V1 + A1 + A2 into two linked groups
        let right_id = tl.split_at(4.0, None).unwrap();
        assert_eq!(tl.video_clips.len(), 2);
        assert_eq!(tl.audio_clips.len(), 4);
        assert!(tl.is_clip_linked(vid_id));
        assert!(tl.is_clip_linked(right_id));
        assert!((tl.video_clips[0].src_out - 4.0).abs() < 1e-6);
        assert!((tl.video_clips[1].src_in - 4.0).abs() < 1e-6);
        assert_ne!(tl.video_clips[0].link_group, tl.video_clips[1].link_group);

        // Unlink left group and delete ONLY its A2 clip
        assert!(tl.unlink_clip(vid_id));
        assert!(!tl.is_clip_linked(vid_id));
        let left_a2_id = tl
            .audio_clips
            .iter()
            .find(|c| c.track_idx == 1 && c.timeline_start < 1.0)
            .unwrap()
            .id;
        assert!(tl.delete_clip(left_a2_id));
        assert_eq!(tl.video_clips.len(), 2);
        assert_eq!(tl.audio_clips.len(), 3);

        // Deleting right linked video clip deletes V1 + both linked audio halves
        assert!(tl.delete_clip(right_id));
        assert_eq!(tl.video_clips.len(), 1);
        assert_eq!(tl.audio_clips.len(), 1);
        assert!((tl.total_duration() - 4.0).abs() < 1e-6);

        // Mute / Solo rules
        tl.toggle_audio_track_solo(1);
        assert!(!tl.is_audio_track_audible(0));
        assert!(tl.is_audio_track_audible(1));
        tl.toggle_audio_track_mute(1);
        assert!(!tl.is_audio_track_audible(1));
        tl.toggle_audio_track_solo(1);
        tl.toggle_audio_track_mute(1);
        assert!(tl.is_audio_track_audible(0));

        // Timecode parse / format
        assert_eq!(format_timecode(65.4), "01:05.4");
        assert_eq!(format_timecode(3661.2), "01:01:01.2");
        assert!((parse_timecode("01:05.4").unwrap() - 65.4).abs() < 1e-6);
        assert!((parse_timecode("12.5").unwrap() - 12.5).abs() < 1e-6);
        assert!(parse_timecode("99:99").is_none());
    }

    #[test]
    fn fast_copy_atempo_and_rgb24_preview_args() {
        let mut tl = VideoTimeline::default();
        tl.add_source_clip(dummy_src("clip.mp4", 12.0, 1920, 1080, 1));
        let opts = VideoExportOpts::default();
        assert!(tl.can_fast_copy(&opts));

        let fast_args = build_export_args(&tl, &opts, Path::new("out.mp4"), None).unwrap();
        assert!(fast_args.contains(&"copy".to_string()));
        assert!(fast_args.contains(&"0:a:0".to_string()));

        // Preview uses opaque rgb24 capped at 1280 (Full) or 640 (Half)
        let (v_full, a_full, fw, fh) = build_preview_args(&tl, 0.0, false, 24).unwrap();
        assert_eq!((fw, fh), (1280, 720));
        assert!(v_full.contains(&"rgb24".to_string()));
        assert!(a_full.iter().any(|x| x.contains("0:a:0")));

        let (_, _, hw, hh) = build_preview_args(&tl, 0.0, true, 24).unwrap();
        assert_eq!((hw, hh), (640, 360));

        // Speed / crop / blur disable fast copy
        let vid_id = tl.video_clips[0].id;
        tl.set_clip_speed(vid_id, 4.0);
        assert!(!tl.can_fast_copy(&opts));
        assert_eq!(build_atempo_chain(4.0), "atempo=2.0,atempo=2.0");
        assert_eq!(build_atempo_chain(0.25), "atempo=0.5,atempo=0.5");

        tl.video_clips[0].rotate_deg = 90;
        tl.video_clips[0].crop = Some([0.1, 0.1, 0.8, 0.8]);
        tl.video_clips[0].blurs.push(BlurRegion {
            x: 0.99,
            y: 0.99,
            w: 0.2,
            h: 0.2,
            delogo: true,
        });
        tl.video_clips[0].blurs.push(BlurRegion {
            x: 0.0,
            y: 0.0,
            w: 0.2,
            h: 0.2,
            delogo: false,
        });
        let edit_opts = VideoExportOpts {
            format: "mp4".into(),
            resolution: VideoResolution::P720,
            target_mb: Some(10.0),
            loop_count: 2,
            frame_accurate: true,
        };
        let args = build_export_args(&tl, &edit_opts, Path::new("out.mp4"), None).unwrap();
        let fc = args.join(" ");
        assert!(fc.contains("transpose=1"));
        assert!(fc.contains("delogo="));
        assert!(fc.contains("boxblur="));
        assert!(args.contains(&"-b:v".to_string()));
    }

    #[test]
    fn live_ffmpeg_multi_audio_and_opaque_alpha_roundtrip() {
        let Some(ffmpeg) = find_binary("ffmpeg") else {
            return;
        };
        if find_binary("ffprobe").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let multi = dir.path().join("multi.mp4");

        // Synthesize 1 video + 2 distinct audio streams (440Hz + 880Hz)
        let mut cmd = Command::new(&ffmpeg);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=2.0:size=320x240:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2.0",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:duration=2.0",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-map",
            "2:a:0",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
            multi.to_str().unwrap(),
        ]);
        let out = run_command_with_timeout(&mut cmd, Duration::from_secs(20), "synth multi").unwrap();
        assert!(out.status.success());

        let src = probe_video(&multi).unwrap();
        assert_eq!(src.audio_streams.len(), 2);
        assert!(src.has_audio);

        // Verify extracted frame is strictly opaque (alpha == 255 on every pixel)
        let (rgba, fw, fh) = extract_frame_rgba(&multi, 0.3, 320, 0, false, false).unwrap();
        assert_eq!(rgba.len(), (fw * fh * 4) as usize);
        assert!(rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255));

        let mut tl = VideoTimeline::default();
        let vid_id = tl.add_source_clip(src.clone()).unwrap();
        assert_eq!(tl.video_clips.len(), 1);
        assert_eq!(tl.audio_clips.len(), 2);

        // Split linked -> 2 video + 4 audio
        let _right_id = tl.split_at(1.0, None).unwrap();
        assert_eq!(tl.video_clips.len(), 2);
        assert_eq!(tl.audio_clips.len(), 4);

        // Unlink left half and delete ONLY its A2 clip
        assert!(tl.unlink_clip(vid_id));
        let left_a2 = tl
            .audio_clips
            .iter()
            .find(|c| c.track_idx == 1 && c.timeline_start < 0.5)
            .unwrap()
            .id;
        assert!(tl.delete_clip(left_a2));
        assert_eq!(tl.audio_clips.len(), 3);

        // Export multi-audio timeline
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(AppCore::load(tx));
        let cancel = Arc::new(AtomicBool::new(false));
        let opts = VideoExportOpts {
            format: "mp4".into(),
            resolution: VideoResolution::Original,
            target_mb: None,
            loop_count: 1,
            frame_accurate: true,
        };
        let exported = export_timeline(&core, 1, &tl, &opts, dir.path(), &cancel).unwrap();
        assert!(exported.is_file());
        let probed_out = probe_video(&exported).unwrap();
        assert!(probed_out.duration > 1.2 && probed_out.duration < 2.8);
        assert!(probed_out.has_audio);

        // Verify grab_frame_png works
        let grabbed = grab_frame_png(&src, &tl.video_clips[0], 0.2, dir.path()).unwrap();
        assert!(grabbed.is_file());
    }
}
