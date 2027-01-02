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

#[derive(Debug, Clone)]
pub struct VideoSource {
    pub path: PathBuf,
    pub name: String,
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub has_audio: bool,
    pub vcodec: String,
    pub acodec: String,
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
    pub src_in: f64,
    pub src_out: f64,
    pub speed: f32,
    pub volume: f32,
    pub muted: bool,
    pub rotate_deg: u16, // 0, 90, 180, 270
    pub flip_h: bool,
    pub flip_v: bool,
    pub crop: Option<[f32; 4]>, // normalized [x, y, w, h] on post-rotate/flip frame
    pub blurs: Vec<BlurRegion>,
}

impl VideoClip {
    pub fn has_visual_or_audio_edits(&self) -> bool {
        let speed_changed = (self.speed - 1.0).abs() > 0.005;
        let vol_changed = (self.volume - 1.0).abs() > 0.005;
        speed_changed
            || vol_changed
            || self.muted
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
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioClip {
    pub path: PathBuf,
    pub name: String,
    pub duration: f64,
    pub src_in: f64,
    pub src_out: f64,
    pub volume: f32,
    pub muted: bool,
    pub loop_to_fit: bool,
}

impl AudioClip {
    pub fn effective_duration(&self) -> f64 {
        (self.src_out - self.src_in).max(0.0)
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
    pub clips: Vec<VideoClip>,
    pub audio_track: Option<AudioClip>,
    pub next_clip_id: u64,
}

impl VideoTimeline {
    pub fn total_duration(&self) -> f64 {
        self.clips.iter().map(VideoClip::effective_duration).sum()
    }

    pub fn clip_timeline_span(&self, idx: usize) -> Option<(f64, f64)> {
        if idx >= self.clips.len() {
            return None;
        }
        let mut cursor = 0.0_f64;
        for (i, c) in self.clips.iter().enumerate() {
            let d = c.effective_duration();
            if i == idx {
                return Some((cursor, cursor + d));
            }
            cursor += d;
        }
        None
    }

    /// Returns `(clip_idx, source_time_secs)` for a timeline position `t`.
    pub fn locate_at(&self, t: f64) -> Option<(usize, f64)> {
        if self.clips.is_empty() {
            return None;
        }
        let total = self.total_duration();
        let tc = if t.is_finite() {
            t.clamp(0.0, total.max(0.0))
        } else {
            0.0
        };
        let mut cursor = 0.0_f64;
        for (i, c) in self.clips.iter().enumerate() {
            let d = c.effective_duration();
            if tc < cursor + d || i + 1 == self.clips.len() {
                let local = (tc - cursor).clamp(0.0, d);
                let spd = c.speed.clamp(0.25, 4.0) as f64;
                let src_t = (c.src_in + local * spd).clamp(c.src_in, c.src_out);
                return Some((i, src_t));
            }
            cursor += d;
        }
        None
    }

    pub fn add_source_clip(&mut self, src: VideoSource) -> usize {
        let existing = self.sources.iter().position(|s| s.path == src.path);
        let dur = src.duration.max(0.05);
        let source_idx = match existing {
            Some(i) => i,
            None => {
                let i = self.sources.len();
                self.sources.push(src);
                i
            }
        };
        let id = self.next_clip_id;
        self.next_clip_id = self.next_clip_id.wrapping_add(1);
        self.clips.push(VideoClip {
            id,
            source_idx,
            src_in: 0.0,
            src_out: dur,
            speed: 1.0,
            volume: 1.0,
            muted: false,
            rotate_deg: 0,
            flip_h: false,
            flip_v: false,
            crop: None,
            blurs: Vec::new(),
        });
        self.clips.len() - 1
    }

    /// Splits the clip under timeline position `t` if at least 0.08s from both clip edges.
    /// Returns index of the newly created right half clip.
    pub fn split_at(&mut self, t: f64) -> Option<usize> {
        let (idx, src_t) = self.locate_at(t)?;
        let clip = self.clips.get(idx)?.clone();
        let spd = clip.speed.clamp(0.25, 4.0) as f64;
        let min_src_gap = 0.08 * spd;
        if src_t - clip.src_in < min_src_gap || clip.src_out - src_t < min_src_gap {
            return None;
        }
        let right_id = self.next_clip_id;
        self.next_clip_id = self.next_clip_id.wrapping_add(1);
        let mut right = clip.clone();
        right.id = right_id;
        right.src_in = src_t;
        self.clips[idx].src_out = src_t;
        self.clips.insert(idx + 1, right);
        Some(idx + 1)
    }

    /// Ripple delete: removes clip `idx` and closes the gap automatically.
    pub fn delete_clip(&mut self, idx: usize) -> bool {
        if idx >= self.clips.len() {
            return false;
        }
        self.clips.remove(idx);
        true
    }

    pub fn move_clip(&mut self, idx: usize, delta: isize) -> Option<usize> {
        if idx >= self.clips.len() || delta == 0 {
            return None;
        }
        let target = idx as isize + delta;
        if target < 0 || target >= self.clips.len() as isize {
            return None;
        }
        let t = target as usize;
        self.clips.swap(idx, t);
        Some(t)
    }

    pub fn trim_clip_edges(&mut self, idx: usize, new_in: f64, new_out: f64) {
        let Some(clip) = self.clips.get_mut(idx) else {
            return;
        };
        let Some(src) = self.sources.get(clip.source_idx) else {
            return;
        };
        let max_d = src.duration.max(0.05);
        let min_len = 0.05_f64.min(max_d);
        let ni = if new_in.is_finite() { new_in } else { clip.src_in };
        let no = if new_out.is_finite() { new_out } else { clip.src_out };
        let clamped_in = ni.clamp(0.0, (max_d - min_len).max(0.0));
        let clamped_out = no.clamp(clamped_in + min_len, max_d);
        clip.src_in = clamped_in;
        clip.src_out = clamped_out;
    }

    pub fn has_any_audible_audio(&self) -> bool {
        let v1_audio = self.clips.iter().any(|c| {
            !c.muted
                && c.volume > 0.001
                && self
                    .sources
                    .get(c.source_idx)
                    .is_some_and(|s| s.has_audio)
        });
        let a2_audio = self
            .audio_track
            .as_ref()
            .is_some_and(|a| !a.muted && a.volume > 0.001 && a.effective_duration() > 0.05);
        v1_audio || a2_audio
    }

    pub fn can_fast_copy(&self, opts: &VideoExportOpts) -> bool {
        if self.clips.len() != 1
            || opts.frame_accurate
            || opts.loop_count > 1
            || opts.resolution != VideoResolution::Original
            || opts.target_mb.is_some_and(|mb| mb > 0.0)
            || self.audio_track.is_some()
        {
            return false;
        }
        let clip = &self.clips[0];
        let Some(src) = self.sources.get(clip.source_idx) else {
            return false;
        };
        if clip.has_visual_or_audio_edits() {
            return false;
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

pub fn probe_video(path: &Path) -> Result<VideoSource, String> {
    let ffprobe = find_binary("ffprobe").ok_or("ffprobe not found. Install FFmpeg in Settings → Updates.")?;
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
    let out = run_command_with_timeout(&mut cmd, Duration::from_secs(15), "ffprobe video")?;
    if !out.status.success() {
        return Err("Failed to inspect video file".into());
    }
    let val: Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("Invalid ffprobe JSON: {}", e))?;
    let mut duration = val
        .pointer("/format/duration")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    let mut width = 0u32;
    let mut height = 0u32;
    let mut fps = 30.0_f64;
    let mut has_audio = false;
    let mut vcodec = String::new();
    let mut acodec = String::new();
    if let Some(streams) = val.get("streams").and_then(|s| s.as_array()) {
        for st in streams {
            let st_type = st.get("codec_type").and_then(|s| s.as_str()).unwrap_or("");
            if st_type == "video" && vcodec.is_empty() {
                // Skip embedded cover art streams.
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
            } else if st_type == "audio" && !has_audio {
                has_audio = true;
                acodec = st
                    .get("codec_name")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
            }
        }
    }
    if vcodec.is_empty() || width == 0 || height == 0 {
        return Err("File contains no valid video stream".into());
    }
    if !duration.is_finite() || duration <= 0.0 {
        duration = 1.0;
    }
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
        vcodec,
        acodec,
    })
}

pub fn probe_audio(path: &Path) -> Result<AudioClip, String> {
    let ffprobe = find_binary("ffprobe").ok_or("ffprobe not found. Install FFmpeg in Settings → Updates.")?;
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
    let out = run_command_with_timeout(&mut cmd, Duration::from_secs(15), "ffprobe audio")?;
    if !out.status.success() {
        return Err("Failed to inspect audio file".into());
    }
    let val: Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("Invalid ffprobe JSON: {}", e))?;
    let has_audio = val
        .get("streams")
        .and_then(|s| s.as_array())
        .is_some_and(|arr| {
            arr.iter()
                .any(|st| st.get("codec_type").and_then(|t| t.as_str()) == Some("audio"))
        });
    if !has_audio {
        return Err("File contains no audio stream".into());
    }
    let duration = val
        .pointer("/format/duration")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d > 0.0)
        .unwrap_or(1.0);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("audio")
        .to_string();
    Ok(AudioClip {
        path: path.to_path_buf(),
        name,
        duration,
        src_in: 0.0,
        src_out: duration,
        volume: 0.5,
        muted: false,
        loop_to_fit: false,
    })
}

pub fn extract_frame_rgba(
    path: &Path,
    time_secs: f64,
    max_w: u32,
    rotate_deg: u16,
    flip_h: bool,
    flip_v: bool,
) -> Result<(Vec<u8>, u32, u32), String> {
    let ffmpeg = find_binary("ffmpeg").ok_or("FFmpeg not found")?;
    let ts = time_secs.max(0.0);
    let mut vf = Vec::new();
    push_orient_filters(&mut vf, rotate_deg, flip_h, flip_v);
    vf.push(format!("scale='min({},iw)':-2", max_w.max(64)));
    let vf_str = vf.join(",");

    let mut cmd = Command::new(ffmpeg);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["-hide_banner", "-loglevel", "error", "-ss"])
        .arg(format!("{:.3}", ts))
        .arg("-i")
        .arg(path)
        .args(["-frames:v", "1", "-vf", &vf_str, "-f", "image2pipe", "-vcodec", "png", "-"]);
    let out = run_command_with_timeout(&mut cmd, Duration::from_secs(12), "extract frame")?;
    if !out.status.success() || out.stdout.is_empty() {
        return Err("Could not decode video frame".into());
    }
    let img = image::load_from_memory(&out.stdout)
        .map_err(|e| format!("Failed to decode frame PNG: {}", e))?
        .to_rgba8();
    let (w, h) = img.dimensions();
    Ok((img.into_raw(), w, h))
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
    let vf = format!("fps={:.4},scale=96:-2", fps);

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
            let rgba = img.to_rgba8();
            let (w, h) = rgba.dimensions();
            frames.push((rgba.into_raw(), w, h));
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
    out_dir.join(format!("{}-{}-{}.{}", safe_stem, suffix, Uuid::new_v4().simple(), ext))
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

pub fn build_preview_args(
    timeline: &VideoTimeline,
    start_t: f64,
    max_w: u32,
    preview_fps: u32,
) -> Option<(Vec<String>, Vec<String>, u32, u32)> {
    if timeline.clips.is_empty() {
        return None;
    }
    let total = timeline.total_duration();
    let st = start_t.clamp(0.0, (total - 0.05).max(0.0));
    let first_clip = &timeline.clips[0];
    let first_src = timeline.sources.get(first_clip.source_idx)?;
    let (base_w, base_h) = clip_geometry_dims(first_src, first_clip);
    let scale = (max_w.max(160) as f64 / base_w.max(2) as f64).min(1.0);
    let out_w = even_dim(((base_w as f64) * scale).round() as u32);
    let out_h = even_dim(((base_h as f64) * scale).round() as u32);

    let mut inputs: Vec<String> = Vec::new();
    for s in &timeline.sources {
        inputs.push("-i".into());
        inputs.push(s.path.to_string_lossy().to_string());
    }
    let a2_idx = timeline.audio_track.as_ref().map(|a| {
        let idx = timeline.sources.len();
        inputs.push("-i".into());
        inputs.push(a.path.to_string_lossy().to_string());
        idx
    });

    let mut v_filters = Vec::new();
    let mut v_labels = Vec::new();
    let mut a_filters = Vec::new();
    let mut a_labels = Vec::new();

    for (ci, clip) in timeline.clips.iter().enumerate() {
        let src = timeline.sources.get(clip.source_idx)?;
        let eff_d = clip.effective_duration().max(0.05);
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
            "[{}]scale={}:{}:force_original_aspect_ratio=decrease,pad={}:{}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps={},format=rgba[{}]",
            post_lbl, out_w, out_h, out_w, out_h, preview_fps, out_lbl
        ));
        v_labels.push(format!("[{}]", out_lbl));

        let albl = format!("pa{}", ci);
        if src.has_audio && !clip.muted && clip.volume > 0.001 {
            let atempo = build_atempo_chain(spd);
            a_filters.push(format!(
                "[{}:a]atrim=start={:.4}:end={:.4},asetpts=PTS-STARTPTS,{},volume={:.3},aresample=48000,aformat=channel_layouts=stereo,apad=whole_dur={:.4},atrim=0:{:.4}[{}]",
                clip.source_idx, clip.src_in, clip.src_out, atempo, clip.volume.clamp(0.0, 2.0), eff_d, eff_d, albl
            ));
        } else {
            a_filters.push(format!(
                "anullsrc=r=48000:cl=stereo:d={:.4}[{}]",
                eff_d, albl
            ));
        }
        a_labels.push(format!("[{}]", albl));
    }

    let n = timeline.clips.len();
    let v_fc = if n == 1 {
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

    let mut v_args = vec!["-hide_banner".into(), "-loglevel".into(), "error".into()];
    v_args.extend(inputs.iter().take(timeline.sources.len() * 2).cloned());
    v_args.extend([
        "-filter_complex".into(),
        v_fc,
        "-map".into(),
        "[vout]".into(),
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "rgba".into(),
        "-".into(),
    ]);

    let a_cat = if n == 1 {
        format!(
            "{};{}atrim=start={:.4},asetpts=PTS-STARTPTS[acat]",
            a_filters.join(";"),
            a_labels[0],
            st
        )
    } else {
        format!(
            "{};{}concat=n={}:v=0:a=1,atrim=start={:.4},asetpts=PTS-STARTPTS[acat]",
            a_filters.join(";"),
            a_labels.join(""),
            n,
            st
        )
    };
    let rem = (total - st).max(0.05);
    let a_fc = if let (Some(a2), Some(idx)) = (&timeline.audio_track, a2_idx) {
        if !a2.muted && a2.volume > 0.001 && a2.effective_duration() > 0.05 {
            let loop_part = if a2.loop_to_fit {
                "aloop=loop=-1:size=2000000000,"
            } else {
                ""
            };
            format!(
                "{};[{}:a]atrim=start={:.4}:end={:.4},asetpts=PTS-STARTPTS,{}volume={:.3},aresample=48000,aformat=channel_layouts=stereo,apad=whole_dur={:.4},atrim=start={:.4}:end={:.4},asetpts=PTS-STARTPTS[a2];[acat][a2]amix=inputs=2:duration=first:dropout_transition=0:normalize=0[aout]",
                a_cat, idx, a2.src_in, a2.src_out, loop_part, a2.volume.clamp(0.0, 2.0), st + rem, st, st + rem
            )
        } else {
            format!("{};[acat]anull[aout]", a_cat)
        }
    } else {
        format!("{};[acat]anull[aout]", a_cat)
    };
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
    if timeline.clips.is_empty() {
        return Err("Add at least one video clip first".into());
    }
    let fmt = opts.format.to_ascii_lowercase();
    if !matches!(fmt.as_str(), "mp4" | "mkv" | "webm" | "mov") {
        return Err(format!("Unsupported export format: {}", fmt));
    }

    if timeline.can_fast_copy(opts) {
        let clip = &timeline.clips[0];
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
            "-c".into(),
            "copy".into(),
            "-avoid_negative_ts".into(),
            "make_zero".into(),
        ];
        if matches!(fmt.as_str(), "mp4" | "mov") {
            args.extend(["-movflags".into(), "+faststart".into()]);
        }
        args.push(out_path.to_string_lossy().to_string());
        return Ok(args);
    }

    let first_clip = &timeline.clips[0];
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
    let a2_idx = timeline.audio_track.as_ref().map(|a| {
        let idx = timeline.sources.len();
        args.push("-i".into());
        args.push(a.path.to_string_lossy().to_string());
        idx
    });

    let mut fc_parts = Vec::new();
    let mut concat_inputs = Vec::new();

    for (ci, clip) in timeline.clips.iter().enumerate() {
        let src = timeline
            .sources
            .get(clip.source_idx)
            .ok_or("Missing source clip")?;
        let eff_d = clip.effective_duration().max(0.05);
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

        let aout = format!("aseg{}", ci);
        if src.has_audio && !clip.muted && clip.volume > 0.001 {
            let atempo = build_atempo_chain(spd);
            fc_parts.push(format!(
                "[{}:a]atrim=start={:.4}:end={:.4},asetpts=PTS-STARTPTS,{},volume={:.3},aresample=48000,aformat=channel_layouts=stereo,apad=whole_dur={:.4},atrim=0:{:.4}[{}]",
                clip.source_idx, clip.src_in, clip.src_out, atempo, clip.volume.clamp(0.0, 2.0), eff_d, eff_d, aout
            ));
        } else {
            fc_parts.push(format!(
                "anullsrc=r=48000:cl=stereo:d={:.4}[{}]",
                eff_d, aout
            ));
        }
        concat_inputs.push(format!("[{}][{}]", vout, aout));
    }

    let n = timeline.clips.len();
    if n == 1 {
        fc_parts.push("[vseg0]null[vcat];[aseg0]anull[acat]".into());
    } else {
        fc_parts.push(format!(
            "{}concat=n={}:v=1:a=1[vcat][acat]",
            concat_inputs.join(""),
            n
        ));
    }

    let loop_n = opts.loop_count.clamp(1, 8) as usize;
    let total_dur = (timeline.total_duration() * loop_n as f64).max(0.05);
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
        fc_parts.push(format!("{}concat=n={}:v=1:a=1[vfin][aloop]", pairs, loop_n));
    } else {
        fc_parts.push("[vcat]null[vfin];[acat]anull[aloop]".into());
    }

    if let (Some(a2), Some(idx)) = (&timeline.audio_track, a2_idx) {
        if !a2.muted && a2.volume > 0.001 && a2.effective_duration() > 0.05 {
            let loop_part = if a2.loop_to_fit {
                "aloop=loop=-1:size=2000000000,"
            } else {
                ""
            };
            fc_parts.push(format!(
                "[{}:a]atrim=start={:.4}:end={:.4},asetpts=PTS-STARTPTS,{}volume={:.3},aresample=48000,aformat=channel_layouts=stereo,atrim=0:{:.4}[a2mix]",
                idx, a2.src_in, a2.src_out, loop_part, a2.volume.clamp(0.0, 2.0), total_dur
            ));
            fc_parts.push(
                "[aloop][a2mix]amix=inputs=2:duration=first:dropout_transition=0:normalize=0[afin]"
                    .into(),
            );
        } else {
            fc_parts.push("[aloop]anull[afin]".into());
        }
    } else {
        fc_parts.push("[aloop]anull[afin]".into());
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
    let target_v_kbps = opts.target_mb.filter(|mb| mb.is_finite() && *mb > 0.0).map(|mb| {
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
                    "h264_nvenc" => args.extend(["-preset".into(), "p4".into(), "-cq".into(), "21".into()]),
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
    let ffmpeg = find_binary("ffmpeg")
        .ok_or("FFmpeg not found. Install FFmpeg in Settings → Updates.")?;
    std::fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let first_clip = timeline.clips.first().ok_or("Add at least one video clip first")?;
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
    let total_dur = (timeline.total_duration() * opts.loop_count.clamp(1, 8) as f64).max(0.1);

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

    fn dummy_src(name: &str, dur: f64, w: u32, h: u32, has_audio: bool) -> VideoSource {
        VideoSource {
            path: PathBuf::from(name),
            name: name.into(),
            duration: dur,
            width: w,
            height: h,
            fps: 30.0,
            has_audio,
            vcodec: "h264".into(),
            acodec: if has_audio { "aac".into() } else { "".into() },
        }
    }

    #[test]
    fn timeline_split_delete_move_trim_and_locate() {
        let mut tl = VideoTimeline::default();
        assert!(tl.locate_at(0.0).is_none());
        tl.add_source_clip(dummy_src("a.mp4", 10.0, 1280, 720, true));
        assert_eq!(tl.total_duration(), 10.0);

        // Edge split refused
        assert!(tl.split_at(0.02).is_none());
        assert!(tl.split_at(9.98).is_none());

        // Middle split succeeds and keeps 2 halves
        let right = tl.split_at(4.0).unwrap();
        assert_eq!(right, 1);
        assert_eq!(tl.clips.len(), 2);
        assert!((tl.clips[0].src_out - 4.0).abs() < 1e-6);
        assert!((tl.clips[1].src_in - 4.0).abs() < 1e-6);

        // Move clip
        assert_eq!(tl.move_clip(0, 1), Some(1));
        assert!((tl.clips[0].src_in - 4.0).abs() < 1e-6);
        assert!(tl.move_clip(0, -1).is_none());

        // Trim edges clamped safely
        tl.trim_clip_edges(0, -2.0, 99.0);
        assert_eq!(tl.clips[0].src_in, 0.0);
        assert_eq!(tl.clips[0].src_out, 10.0);

        // Delete clip (ripple)
        assert!(tl.delete_clip(0));
        assert_eq!(tl.clips.len(), 1);
        assert!((tl.total_duration() - 4.0).abs() < 1e-6);

        // Timecode parse / format
        assert_eq!(format_timecode(65.4), "01:05.4");
        assert_eq!(format_timecode(3661.2), "01:01:01.2");
        assert!((parse_timecode("01:05.4").unwrap() - 65.4).abs() < 1e-6);
        assert!((parse_timecode("12.5").unwrap() - 12.5).abs() < 1e-6);
        assert!(parse_timecode("99:99").is_none());
    }

    #[test]
    fn fast_copy_atempo_and_filter_graph_builders() {
        let mut tl = VideoTimeline::default();
        tl.add_source_clip(dummy_src("clip.mp4", 12.0, 1920, 1080, true));
        let opts = VideoExportOpts::default();
        assert!(tl.can_fast_copy(&opts));

        let fast_args = build_export_args(&tl, &opts, Path::new("out.mp4"), None).unwrap();
        assert!(fast_args.contains(&"copy".to_string()));

        // Speed / crop / blur disable fast copy
        tl.clips[0].speed = 4.0;
        assert!(!tl.can_fast_copy(&opts));
        assert_eq!(build_atempo_chain(4.0), "atempo=2.0,atempo=2.0");
        assert_eq!(build_atempo_chain(0.25), "atempo=0.5,atempo=0.5");

        tl.clips[0].rotate_deg = 90;
        tl.clips[0].crop = Some([0.1, 0.1, 0.8, 0.8]);
        tl.clips[0].blurs.push(BlurRegion {
            x: 0.99,
            y: 0.99,
            w: 0.2,
            h: 0.2,
            delogo: true,
        });
        tl.clips[0].blurs.push(BlurRegion {
            x: 0.0,
            y: 0.0,
            w: 0.2,
            h: 0.2,
            delogo: false,
        });
        tl.audio_track = Some(AudioClip {
            path: PathBuf::from("bgm.mp3"),
            name: "bgm.mp3".into(),
            duration: 5.0,
            src_in: 0.0,
            src_out: 5.0,
            volume: 0.4,
            muted: false,
            loop_to_fit: true,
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
        assert!(fc.contains("amix=inputs=2"));
        assert!(fc.contains("normalize=0"));
        assert!(args.contains(&"-b:v".to_string()));
    }

    #[test]
    fn live_ffmpeg_video_toolkit_roundtrip() {
        let Some(ffmpeg) = find_binary("ffmpeg") else {
            return;
        };
        if find_binary("ffprobe").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let clip_a = dir.path().join("a.mp4");
        let clip_b = dir.path().join("b.mp4");
        let bgm = dir.path().join("bgm.wav");

        // Synthesize clip A (with audio), clip B (silent odd dims), and bgm.wav
        for args in [
            vec![
                "-y", "-hide_banner", "-loglevel", "error",
                "-f", "lavfi", "-i", "testsrc=duration=1.5:size=320x240:rate=24",
                "-f", "lavfi", "-i", "sine=frequency=440:duration=1.5",
                "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest",
                clip_a.to_str().unwrap(),
            ],
            vec![
                "-y", "-hide_banner", "-loglevel", "error",
                "-f", "lavfi", "-i", "color=c=blue:duration=1.0:size=240x320:rate=24",
                "-c:v", "libx264", "-pix_fmt", "yuv420p",
                clip_b.to_str().unwrap(),
            ],
            vec![
                "-y", "-hide_banner", "-loglevel", "error",
                "-f", "lavfi", "-i", "sine=frequency=220:duration=2.0",
                bgm.to_str().unwrap(),
            ],
        ] {
            let mut cmd = Command::new(&ffmpeg);
            #[cfg(windows)]
            cmd.creation_flags(CREATE_NO_WINDOW);
            cmd.args(args);
            let out = run_command_with_timeout(&mut cmd, Duration::from_secs(20), "synth").unwrap();
            assert!(out.status.success());
        }

        let src_a = probe_video(&clip_a).unwrap();
        assert!(src_a.has_audio);
        assert_eq!(src_a.width, 320);
        let src_b = probe_video(&clip_b).unwrap();
        assert!(!src_b.has_audio);
        let audio = probe_audio(&bgm).unwrap();

        let (rgba, fw, fh) = extract_frame_rgba(&clip_a, 0.3, 160, 0, false, false).unwrap();
        assert_eq!(rgba.len(), (fw * fh * 4) as usize);
        let thumbs = extract_filmstrip(&clip_a, src_a.duration, 6).unwrap();
        assert!(!thumbs.is_empty());

        let mut tl = VideoTimeline::default();
        tl.add_source_clip(src_a.clone());
        tl.add_source_clip(src_b);
        tl.clips[0].crop = Some([0.05, 0.05, 0.9, 0.9]);
        tl.clips[0].blurs.push(BlurRegion {
            x: 0.1,
            y: 0.1,
            w: 0.25,
            h: 0.25,
            delogo: true,
        });
        tl.clips[0].speed = 1.5;
        tl.clips[1].rotate_deg = 90;
        tl.audio_track = Some(audio);

        let grabbed = grab_frame_png(&src_a, &tl.clips[0], 0.2, dir.path()).unwrap();
        assert!(grabbed.is_file());

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(AppCore::load(tx));
        let cancel = Arc::new(AtomicBool::new(false));
        let opts = VideoExportOpts {
            format: "mp4".into(),
            resolution: VideoResolution::Original,
            target_mb: Some(2.0),
            loop_count: 1,
            frame_accurate: true,
        };
        let exported = export_timeline(&core, 1, &tl, &opts, dir.path(), &cancel).unwrap();
        assert!(exported.is_file());
        let probed_out = probe_video(&exported).unwrap();
        assert!(probed_out.duration > 1.0 && probed_out.duration < 3.0);
        assert!(probed_out.has_audio);

        // Fast-copy single trim check
        let mut fast_tl = VideoTimeline::default();
        fast_tl.add_source_clip(src_a);
        fast_tl.trim_clip_edges(0, 0.1, 1.2);
        let fast_out = export_timeline(
            &core,
            2,
            &fast_tl,
            &VideoExportOpts::default(),
            dir.path(),
            &cancel,
        )
        .unwrap();
        assert!(fast_out.is_file());
    }
}
