use crate::events::CoreEvent;
use crate::state::{
    find_binary, replace_file_atomic, run_command_with_timeout, sanitize_windows_stem, AppCore,
    ScopedJob, CREATE_NO_WINDOW,
};
use ab_glyph::{Font, FontArc, PxScale, ScaleFont};
use image::{Rgba, RgbaImage};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

static ACTIVE_EXPORTS: AtomicUsize = AtomicUsize::new(0);

pub fn active_export_count() -> usize {
    ACTIVE_EXPORTS.load(Ordering::Acquire)
}

struct ExportCountGuard;
impl ExportCountGuard {
    fn new() -> Self {
        ACTIVE_EXPORTS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}
impl Drop for ExportCountGuard {
    fn drop(&mut self) {
        ACTIVE_EXPORTS.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(windows)]
use std::os::windows::process::CommandExt;

pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "webm", "mov", "avi", "flv", "wmv", "m4v", "ts", "mts", "m2ts", "mpg", "mpeg",
    "3gp", "ogv",
];

pub const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "bmp", "gif"];

pub fn is_video_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| VIDEO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

pub fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| IMAGE_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

pub fn ffmpeg_ready() -> bool {
    find_binary("ffmpeg").is_some() && find_binary("ffprobe").is_some()
}

pub fn probe_hw_h264_encoder(bin: &Path) -> Option<&'static str> {
    crate::converter::probe_hw_h264_encoder(bin)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrimMode {
    #[default]
    Keep,
    CutOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoResolution {
    #[default]
    Original,
    P1440,
    P1080,
    P720,
    P480,
    P360,
    P240,
}

impl VideoResolution {
    pub const ALL: &'static [VideoResolution] = &[
        VideoResolution::Original,
        VideoResolution::P1440,
        VideoResolution::P1080,
        VideoResolution::P720,
        VideoResolution::P480,
        VideoResolution::P360,
        VideoResolution::P240,
    ];

    pub fn max_short_side(self) -> Option<u32> {
        match self {
            Self::Original => None,
            Self::P1440 => Some(1440),
            Self::P1080 => Some(1080),
            Self::P720 => Some(720),
            Self::P480 => Some(480),
            Self::P360 => Some(360),
            Self::P240 => Some(240),
        }
    }

    pub fn label_en(self) -> &'static str {
        match self {
            Self::Original => "Original",
            Self::P1440 => "1440p (2K)",
            Self::P1080 => "1080p",
            Self::P720 => "720p",
            Self::P480 => "480p",
            Self::P360 => "360p",
            Self::P240 => "240p",
        }
    }

    pub fn label_vi(self) -> &'static str {
        match self {
            Self::Original => "Gốc",
            Self::P1440 => "1440p (2K)",
            Self::P1080 => "1080p",
            Self::P720 => "720p",
            Self::P480 => "480p",
            Self::P360 => "360p",
            Self::P240 => "240p",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImageOverlay {
    pub path: PathBuf,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub opacity: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TextOverlay {
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub font_size: f32,
    pub color: [u8; 3],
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
pub struct VideoEditState {
    pub trim_in: f64,
    pub trim_out: f64,
    pub trim_mode: TrimMode,
    pub crop: Option<[f32; 4]>,
    pub rotate_deg: u16, // 0, 90, 180, 270
    pub flip_h: bool,
    pub flip_v: bool,
    pub resolution: VideoResolution,
    pub volume: f32, // 0.0..=2.0
    pub muted: bool,
    pub speed: f32, // 0.25..=4.0
    pub loop_count: u8, // 1..=10
    pub stabilize: bool,
    pub stabilize_strength: f32, // 0.1..=1.0
    pub image_overlay: Option<ImageOverlay>,
    pub text_overlay: Option<TextOverlay>,
    pub blurs: Vec<BlurRegion>,
    pub format: String, // "mp4" | "mkv" | "webm" | "mov"
}

impl Default for VideoEditState {
    fn default() -> Self {
        Self {
            trim_in: 0.0,
            trim_out: 1.0,
            trim_mode: TrimMode::Keep,
            crop: None,
            rotate_deg: 0,
            flip_h: false,
            flip_v: false,
            resolution: VideoResolution::Original,
            volume: 1.0,
            muted: false,
            speed: 1.0,
            loop_count: 1,
            stabilize: false,
            stabilize_strength: 0.5,
            image_overlay: None,
            text_overlay: None,
            blurs: Vec::new(),
            format: "mp4".into(),
        }
    }
}

impl VideoEditState {
    pub fn new_for_source(src: &VideoSource) -> Self {
        Self {
            trim_in: 0.0,
            trim_out: src.duration.max(0.1),
            ..Self::default()
        }
    }

    pub fn reset(&mut self, src: &VideoSource) {
        let fmt = self.format.clone();
        *self = Self::new_for_source(src);
        self.format = fmt;
    }

    pub fn has_trim(&self, src_dur: f64) -> bool {
        self.trim_in > 0.05 || (src_dur - self.trim_out).abs() > 0.05 || self.trim_mode == TrimMode::CutOut
    }

    pub fn has_crop(&self) -> bool {
        self.crop.is_some()
    }

    pub fn has_rotate(&self) -> bool {
        (self.rotate_deg % 360) != 0
    }

    pub fn has_flip(&self) -> bool {
        self.flip_h || self.flip_v
    }

    pub fn has_resolution(&self) -> bool {
        self.resolution != VideoResolution::Original
    }

    pub fn has_volume(&self) -> bool {
        self.muted || (self.volume - 1.0).abs() > 0.01
    }

    pub fn has_speed(&self) -> bool {
        (self.speed - 1.0).abs() > 0.005
    }

    pub fn has_loop(&self) -> bool {
        self.loop_count > 1
    }

    pub fn has_stabilize(&self) -> bool {
        self.stabilize
    }

    pub fn has_image(&self) -> bool {
        self.image_overlay.is_some()
    }

    pub fn has_text(&self) -> bool {
        self.text_overlay
            .as_ref()
            .is_some_and(|t| !t.text.trim().is_empty())
    }

    pub fn has_blur(&self) -> bool {
        !self.blurs.is_empty()
    }

    pub fn trimmed_duration(&self, src_dur: f64) -> f64 {
        let dur = src_dur.max(0.05);
        let a = self.trim_in.clamp(0.0, dur);
        let b = self.trim_out.clamp(a, dur);
        match self.trim_mode {
            TrimMode::Keep => (b - a).max(0.05),
            TrimMode::CutOut => {
                let left = a;
                let right = (dur - b).max(0.0);
                left + right
            }
        }
    }

    pub fn output_duration(&self, src_dur: f64) -> f64 {
        let spd = if self.speed.is_finite() {
            self.speed.clamp(0.25, 4.0) as f64
        } else {
            1.0
        };
        // Animated GIF loops natively via `-loop 0`; do not multiply duration by loop_count.
        let loops = if self.format.eq_ignore_ascii_case("gif") {
            1.0
        } else {
            self.loop_count.clamp(1, 10) as f64
        };
        (self.trimmed_duration(src_dur) / spd) * loops
    }

    pub fn output_dims(&self, src: &VideoSource) -> (u32, u32) {
        let (ow, oh) = oriented_dims(src.width, src.height, self.rotate_deg);
        let (cw, ch) = if let Some([_, _, cw, ch]) = self.crop {
            (
                even_dim(((ow as f32) * cw.clamp(0.05, 1.0)).round() as u32),
                even_dim(((oh as f32) * ch.clamp(0.05, 1.0)).round() as u32),
            )
        } else {
            (even_dim(ow), even_dim(oh))
        };
        let Some(target_short) = self.resolution.max_short_side() else {
            return (cw, ch);
        };
        let short_side = cw.min(ch).max(2);
        if short_side == target_short {
            return (cw, ch);
        }
        let scale = target_short as f64 / short_side as f64;
        (
            even_dim(((cw as f64) * scale).round() as u32),
            even_dim(((ch as f64) * scale).round() as u32),
        )
    }

    /// Lossless stream copy is only used when the video is completely untouched (no trim or edits).
    /// Any trim or edit runs high-quality frame-accurate encoding by default.
    pub fn can_fast_copy(&self, src: &VideoSource) -> bool {
        if self.has_trim(src.duration)
            || self.has_crop()
            || self.has_rotate()
            || self.has_flip()
            || self.has_resolution()
            || self.has_volume()
            || self.has_speed()
            || self.has_loop()
            || self.has_stabilize()
            || self.has_image()
            || self.has_text()
            || self.has_blur()
        {
            return false;
        }
        let fmt = self.format.to_ascii_lowercase();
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
    v.max(2) & !1
}

pub fn oriented_dims(w: u32, h: u32, rotate_deg: u16) -> (u32, u32) {
    match rotate_deg % 360 {
        90 | 270 => (even_dim(h), even_dim(w)),
        _ => (even_dim(w), even_dim(h)),
    }
}

pub fn fit_max_side_even(w: u32, h: u32, max_side: u32) -> (u32, u32) {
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
            let x = ((((fw as f32) * reg.x.clamp(0.0, 1.0)).round() as u32) & !1)
                .min(fw.saturating_sub(w));
            let y = ((((fh as f32) * reg.y.clamp(0.0, 1.0)).round() as u32) & !1)
                .min(fh.saturating_sub(h));
            // FFmpeg boxblur requires radius strictly < plane_dim / 2 on BOTH luma & half-res chroma planes.
            let cw = (w / 2).max(1);
            let ch = (h / 2).max(1);
            let max_lr = (w.min(h).saturating_sub(1)) / 2;
            let max_cr = (cw.min(ch).saturating_sub(1)) / 2;
            let base_r = (w.min(h) / 4).clamp(1, 16);
            let lr = base_r.min(max_lr);
            let cr = base_r.min(8).min(max_cr);
            let base = format!("{}_base{}", prefix, bi);
            let patch = format!("{}_patch{}", prefix, bi);
            let blurred = format!("{}_blur{}", prefix, bi);
            parts.push(format!("[{}]split=2[{}][{}]", cur, base, patch));
            parts.push(format!(
                "[{}]crop={}:{}:{}:{},boxblur=luma_radius={}:chroma_radius={}[{}]",
                patch, w, h, x, y, lr, cr, blurred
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

fn stream_rotation_deg(st: &Value) -> i64 {
    if let Some(arr) = st.get("side_data_list").and_then(|v| v.as_array()) {
        for sd in arr {
            if let Some(rot) = sd.get("rotation").and_then(|v| v.as_i64()) {
                return rot;
            }
            if let Some(rot) = sd.get("rotation").and_then(|v| v.as_f64()) {
                return rot.round() as i64;
            }
        }
    }
    st.pointer("/tags/rotate")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0)
}

pub fn probe_video(path: &Path) -> Result<VideoSource, String> {
    if !path.is_file() {
        return Err("Source file no longer exists".into());
    }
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
                let rot = stream_rotation_deg(st).abs() % 360;
                if rot == 90 || rot == 270 {
                    std::mem::swap(&mut width, &mut height);
                }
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

/// Converts any decoded image into strictly opaque RGBA (`alpha == 255` for every pixel).
fn image_to_opaque_rgba(img: image::DynamicImage) -> (Vec<u8>, u32, u32) {
    let rgb = img.to_rgb8();
    let (w, h) = rgb.dimensions();
    let rgba = rgb24_to_opaque_rgba(rgb.as_raw());
    (rgba, w, h)
}

pub fn rgb24_to_opaque_rgba(rgb: &[u8]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((rgb.len() / 3) * 4);
    for px in rgb.as_chunks::<3>().0 {
        rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
    }
    rgba
}

/// Ultra-fast single-frame extractor using FFmpeg input fast-seek (`-ss` before `-i`)
/// and direct raw `rgb24` output (no PNG encode/decode overhead).
pub fn extract_frame_rgba(
    src: &VideoSource,
    edit: &VideoEditState,
    time_secs: f64,
    apply_crop: bool,
    max_side: u32,
) -> Result<(Vec<u8>, u32, u32), String> {
    let ffmpeg = find_binary("ffmpeg").ok_or("FFmpeg not found")?;
    let ts = time_secs.clamp(0.0, (src.duration - 0.04).max(0.0));
    let mut vf = Vec::new();
    push_orient_filters(&mut vf, edit.rotate_deg, edit.flip_h, edit.flip_v);
    let (ow, oh) = oriented_dims(src.width, src.height, edit.rotate_deg);
    let (cw, ch) = if apply_crop {
        push_crop_filter(&mut vf, ow, oh, edit.crop)
    } else {
        (ow, oh)
    };
    let (out_w, out_h) = fit_max_side_even(cw, ch, max_side.max(64));
    vf.push(format!("scale={}:{}:flags=bilinear", out_w, out_h));
    vf.push("format=rgb24".into());
    let vf_str = vf.join(",");
    let expected = (out_w as usize) * (out_h as usize) * 3;

    // Fast path: raw rgb24
    let mut cmd = Command::new(&ffmpeg);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["-hide_banner", "-loglevel", "error", "-ss"])
        .arg(format!("{:.3}", ts))
        .arg("-i")
        .arg(&src.path)
        .args([
            "-frames:v",
            "1",
            "-vf",
            &vf_str,
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-",
        ]);
    if let Ok(out) = run_command_with_timeout(&mut cmd, Duration::from_secs(10), "extract frame") {
        if out.status.success() && out.stdout.len() >= expected {
            return Ok((rgb24_to_opaque_rgba(&out.stdout[..expected]), out_w, out_h));
        }
    }

    // Fallback: PNG pipe for edge-case streams
    let mut fb = Command::new(ffmpeg);
    #[cfg(windows)]
    fb.creation_flags(CREATE_NO_WINDOW);
    fb.args(["-hide_banner", "-loglevel", "error", "-ss"])
        .arg(format!("{:.3}", ts))
        .arg("-i")
        .arg(&src.path)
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
    let out = run_command_with_timeout(&mut fb, Duration::from_secs(10), "extract frame png")?;
    if !out.status.success() || out.stdout.is_empty() {
        return Err("Could not decode video frame".into());
    }
    let img = image::load_from_memory(&out.stdout)
        .map_err(|e| format!("Failed to decode frame PNG: {}", e))?;
    Ok(image_to_opaque_rgba(img))
}

pub fn extract_filmstrip(
    path: &Path,
    duration: f64,
    count: usize,
) -> Result<Vec<(Vec<u8>, u32, u32)>, String> {
    if !path.is_file() {
        return Err("Source file no longer exists".into());
    }
    let ffmpeg = find_binary("ffmpeg").ok_or("FFmpeg not found")?;
    let n = count.clamp(6, 20);
    let dur = duration.max(0.2);
    // Fast evenly spaced -ss seeks across the FULL duration (works on 4K & 1-hour+ videos).
    let mut frames = Vec::with_capacity(n);
    let started = std::time::Instant::now();
    let mut consec_fail = 0u32;
    for i in 0..n {
        if started.elapsed() > Duration::from_secs(20) || consec_fail >= 3 {
            break;
        }
        let frac = (i as f64 + 0.5) / n as f64;
        let ts = (dur * frac).clamp(0.0, (dur - 0.05).max(0.0));
        let mut cmd = Command::new(&ffmpeg);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-ss",
            &format!("{:.3}", ts),
            "-i",
        ])
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "scale=96:-2:flags=fast_bilinear",
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "-",
        ]);
        let mut got = false;
        if let Ok(out) = run_command_with_timeout(&mut cmd, Duration::from_secs(6), "filmstrip frame") {
            if out.status.success() && !out.stdout.is_empty() {
                if let Ok(img) = image::load_from_memory(&out.stdout) {
                    frames.push(image_to_opaque_rgba(img));
                    got = true;
                }
            }
        }
        if got {
            consec_fail = 0;
        } else {
            consec_fail += 1;
        }
    }
    if frames.is_empty() {
        return Err("Failed to generate thumbnails".into());
    }
    Ok(frames)
}

pub struct PreviewArgs {
    pub v_args: Vec<String>,
    pub a_args: Vec<String>,
    pub out_w: u32,
    pub out_h: u32,
    pub start_src_t: f64,
    pub end_src_t: f64,
}

/// Builds fast-seek (`-ss` BEFORE `-i`) preview decoder args for BOTH video and audio.
pub fn build_preview_args(
    src: &VideoSource,
    edit: &VideoEditState,
    start_t: f64,
    apply_crop: bool,
    preview_fps: u32,
) -> Option<PreviewArgs> {
    let dur = src.duration.max(0.1);
    let (mut st, end_src_t) = match edit.trim_mode {
        TrimMode::Keep => {
            let a = edit.trim_in.clamp(0.0, (dur - 0.05).max(0.0));
            let b = edit.trim_out.clamp(a + 0.05, dur);
            let s = start_t.clamp(a, b);
            if s >= b - 0.04 {
                (a, b)
            } else {
                (s, b)
            }
        }
        TrimMode::CutOut => {
            let a = edit.trim_in.clamp(0.0, dur);
            let b = edit.trim_out.clamp(a, dur);
            if start_t < a - 0.04 {
                (start_t.max(0.0), a)
            } else if start_t < b {
                (b, dur)
            } else {
                (start_t.min((dur - 0.05).max(0.0)), dur)
            }
        }
    };
    st = st.clamp(0.0, (dur - 0.04).max(0.0));
    let rem_src = (end_src_t - st).max(0.05);
    let spd = if edit.speed.is_finite() {
        edit.speed.clamp(0.25, 4.0)
    } else {
        1.0
    };

    let mut vf = Vec::new();
    push_orient_filters(&mut vf, edit.rotate_deg, edit.flip_h, edit.flip_v);
    let (ow, oh) = oriented_dims(src.width, src.height, edit.rotate_deg);
    let (cw, ch) = if apply_crop {
        push_crop_filter(&mut vf, ow, oh, edit.crop)
    } else {
        (ow, oh)
    };
    let (out_w, out_h) = fit_max_side_even(cw, ch, 720);
    vf.push(format!("setpts=(PTS-STARTPTS)/{:.4}", spd));
    vf.push(format!("scale={}:{}:flags=bilinear", out_w, out_h));
    vf.push("setsar=1".into());
    vf.push(format!("fps={}", preview_fps.clamp(12, 30)));
    vf.push("format=rgb24".into());

    let path_str = src.path.to_string_lossy().to_string();
    // Place -t BEFORE -i so it limits SOURCE duration rather than speed-scaled output duration!
    let v_args = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-ss".into(),
        format!("{:.3}", st),
        "-t".into(),
        format!("{:.3}", rem_src),
        "-i".into(),
        path_str.clone(),
        "-an".into(),
        "-vf".into(),
        vf.join(","),
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "rgb24".into(),
        "-".into(),
    ];

    let vol = if edit.muted {
        0.0
    } else {
        edit.volume.clamp(0.0, 2.0)
    };
    let atempo = build_atempo_chain(spd);
    let af = if vol > 1.01 {
        format!(
            "{},volume={:.3},alimiter=limit=0.95,aresample=48000,aformat=channel_layouts=stereo",
            atempo, vol
        )
    } else {
        format!(
            "{},volume={:.3},aresample=48000,aformat=channel_layouts=stereo",
            atempo, vol
        )
    };
    let a_args = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-ss".into(),
        format!("{:.3}", st),
        "-t".into(),
        format!("{:.3}", rem_src),
        "-i".into(),
        path_str,
        "-vn".into(),
        "-af".into(),
        af,
        "-f".into(),
        "s16le".into(),
        "-ar".into(),
        "48000".into(),
        "-ac".into(),
        "2".into(),
        "-".into(),
    ];

    Some(PreviewArgs {
        v_args,
        a_args,
        out_w,
        out_h,
        start_src_t: st,
        end_src_t,
    })
}

fn load_system_font() -> Result<FontArc, String> {
    let candidates = [
        r"C:\Windows\Fonts\segoeuib.ttf",
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arialbd.ttf",
        r"C:\Windows\Fonts\arial.ttf",
    ];
    for p in candidates {
        if let Ok(bytes) = std::fs::read(p) {
            if let Ok(font) = FontArc::try_from_vec(bytes) {
                return Ok(font);
            }
        }
    }
    Err("No usable system TrueType font found for text overlay".into())
}

/// Renders UTF-8 text with soft drop shadow to a transparent RGBA PNG.
pub fn render_text_overlay_png(
    overlay: &TextOverlay,
    video_h: u32,
    out_path: &Path,
) -> Result<(u32, u32), String> {
    render_text_overlay_png_ex(overlay, 0, video_h, out_path)
}

/// Renders UTF-8 text wrapped to fit `video_w` (when > 0) and centered across lines.
pub fn render_text_overlay_png_ex(
    overlay: &TextOverlay,
    video_w: u32,
    video_h: u32,
    out_path: &Path,
) -> Result<(u32, u32), String> {
    let font = load_system_font()?;
    let px = (overlay.font_size.clamp(14.0, 140.0) * (video_h.max(360) as f32 / 720.0))
        .clamp(16.0, 220.0);
    let scale = PxScale::from(px);
    let sf = font.as_scaled(scale);
    let measure_w = |s: &str| -> f32 {
        let mut w = 0.0_f32;
        let mut prev = None;
        for ch in s.chars() {
            let gid = font.glyph_id(ch);
            if let Some(p) = prev {
                w += sf.kern(p, gid);
            }
            w += sf.h_advance(gid);
            prev = Some(gid);
        }
        w
    };
    let wrap_limit = if video_w > 64 {
        (video_w as f32 * 0.92) - px * 0.5
    } else {
        f32::INFINITY
    };
    let mut lines: Vec<String> = Vec::new();
    for raw_line in overlay.text.lines() {
        if raw_line.is_empty() || measure_w(raw_line) <= wrap_limit {
            lines.push(raw_line.to_string());
            continue;
        }
        let mut cur = String::new();
        for word in raw_line.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{} {}", cur, word)
            };
            if !cur.is_empty() && measure_w(&cand) > wrap_limit {
                lines.push(cur);
                cur = word.to_string();
            } else {
                cur = cand;
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
    }
    if lines.is_empty() {
        return Err("Text overlay is empty".into());
    }

    let line_h = sf.height() * 1.22;
    let line_widths: Vec<f32> = lines.iter().map(|l| measure_w(l)).collect();
    let max_w = line_widths.iter().copied().fold(10.0_f32, f32::max);

    let pad = (px * 0.25).ceil().max(8.0) as u32;
    let img_w = (max_w.ceil() as u32 + pad * 2 + 4).max(16);
    let img_h = ((line_h * lines.len() as f32).ceil() as u32 + pad * 2 + 4).max(16);
    let mut img = RgbaImage::from_pixel(img_w, img_h, Rgba([0, 0, 0, 0]));

    let draw_pass = |canvas: &mut RgbaImage, ox: f32, oy: f32, rgb: [u8; 3], alpha_mul: f32| {
        for (li, line) in lines.iter().enumerate() {
            let lw = line_widths[li];
            let baseline = pad as f32 + sf.ascent() + li as f32 * line_h + oy;
            let mut pen_x = pad as f32 + (max_w - lw) * 0.5 + ox;
            let mut prev = None;
            for ch in line.chars() {
                let gid = font.glyph_id(ch);
                if let Some(p) = prev {
                    pen_x += sf.kern(p, gid);
                }
                let glyph = gid.with_scale_and_position(scale, ab_glyph::point(pen_x, baseline));
                if let Some(outlined) = font.outline_glyph(glyph) {
                    let bb = outlined.px_bounds();
                    outlined.draw(|gx, gy, cov| {
                        let px_x = bb.min.x as i32 + gx as i32;
                        let px_y = bb.min.y as i32 + gy as i32;
                        if px_x < 0
                            || px_y < 0
                            || px_x >= canvas.width() as i32
                            || px_y >= canvas.height() as i32
                        {
                            return;
                        }
                        let sa = (cov * alpha_mul).clamp(0.0, 1.0);
                        if sa <= 0.001 {
                            return;
                        }
                        let dst = canvas.get_pixel_mut(px_x as u32, px_y as u32);
                        let da = dst[3] as f32 / 255.0;
                        let out_a = sa + da * (1.0 - sa);
                        if out_a > 0.0 {
                            for c in 0..3 {
                                let sc = rgb[c] as f32 / 255.0;
                                let dc = dst[c] as f32 / 255.0;
                                dst[c] = (((sc * sa + dc * da * (1.0 - sa)) / out_a) * 255.0)
                                    .round()
                                    .clamp(0.0, 255.0) as u8;
                            }
                            dst[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
                        }
                    });
                }
                pen_x += sf.h_advance(gid);
                prev = Some(gid);
            }
        }
    };

    let shadow_off = (px * 0.06).clamp(1.5, 5.0);
    draw_pass(&mut img, shadow_off, shadow_off, [0, 0, 0], 0.72);
    draw_pass(&mut img, 0.0, 0.0, overlay.color, 1.0);

    img.save(out_path)
        .map_err(|e| format!("Failed to save text overlay PNG: {}", e))?;
    Ok((img_w, img_h))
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

/// Builds FFmpeg export args supporting all 12 tools.
/// `stab_trf_name` (if `Some`) is a relative bare filename inside `cwd` for `vidstabtransform`.
/// If `edit.stabilize` is true and `stab_trf_name` is `None`, falls back to single-pass `deshake`.
#[allow(clippy::too_many_arguments)]
pub fn build_export_args(
    src: &VideoSource,
    edit: &VideoEditState,
    out_path: &Path,
    hw_h264: Option<&str>,
    text_png: Option<&Path>,
    stab_trf_name: Option<&str>,
) -> Result<Vec<String>, String> {
    let fmt = edit.format.to_ascii_lowercase();
    if !matches!(fmt.as_str(), "mp4" | "mkv" | "webm" | "mov" | "gif" | "mp3") {
        return Err(format!("Unsupported export format: {}", fmt));
    }
    let dur = src.duration.max(0.1);
    let a_in = edit.trim_in.clamp(0.0, (dur - 0.05).max(0.0));
    let b_out = edit.trim_out.clamp(a_in + 0.05, dur);

    if edit.can_fast_copy(src) {
        let mut args = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-ss".into(),
            format!("{:.4}", a_in),
            "-to".into(),
            format!("{:.4}", b_out),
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

    let (out_w, out_h) = edit.output_dims(src);
    let spd = edit.speed.clamp(0.25, 4.0);
    let vol = if edit.muted {
        0.0
    } else {
        edit.volume.clamp(0.0, 2.0)
    };
    let loop_n = edit.loop_count.clamp(1, 10) as usize;

    let mut args = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-i".into(),
        src.path.to_string_lossy().to_string(),
    ];
    let mut next_input_idx = 1usize;
    let is_mp3 = fmt == "mp3";
    let is_gif = fmt == "gif";
    let img_input_idx = if is_mp3 {
        None
    } else {
        edit.image_overlay.as_ref().and_then(|ov| {
            if ov.path.is_file() {
                let idx = next_input_idx;
                next_input_idx += 1;
                args.push("-i".into());
                args.push(ov.path.to_string_lossy().to_string());
                Some(idx)
            } else {
                None
            }
        })
    };
    let txt_input_idx = text_png.and_then(|p| {
        if p.is_file() {
            let idx = next_input_idx;
            args.push("-i".into());
            args.push(p.to_string_lossy().to_string());
            Some(idx)
        } else {
            None
        }
    });

    // Build trim segments (1 for Keep, 1-2 for CutOut)
    let segments: Vec<(f64, f64)> = match edit.trim_mode {
        TrimMode::Keep => vec![(a_in, b_out)],
        TrimMode::CutOut => {
            let mut segs = Vec::new();
            if a_in > 0.05 {
                segs.push((0.0, a_in));
            }
            if dur - b_out > 0.05 {
                segs.push((b_out, dur));
            }
            if segs.is_empty() {
                return Err("Cut-out removes the entire video. Leave at least 0.1s.".into());
            }
            segs
        }
    };

    let want_audio = src.has_audio && !edit.muted;
    if is_mp3 && !src.has_audio {
        return Err("This video has no audio track.".into());
    }
    let mp3_vol = edit.volume.clamp(0.0, 2.0);

    let mut fc_parts = Vec::new();
    let n_seg = segments.len();
    if is_mp3 {
        if n_seg == 1 {
            let (s0, e0) = segments[0];
            fc_parts.push(format!(
                "[0:a]atrim=start={:.4}:end={:.4},asetpts=PTS-STARTPTS[atrim]",
                s0, e0
            ));
        } else {
            let (s0, e0) = segments[0];
            let (s1, e1) = segments[1];
            fc_parts.push("[0:a]asplit=2[as0][as1]".into());
            fc_parts.push(format!(
                "[as0]atrim=start={:.4}:end={:.4},asetpts=PTS-STARTPTS[a0]",
                s0, e0
            ));
            fc_parts.push(format!(
                "[as1]atrim=start={:.4}:end={:.4},asetpts=PTS-STARTPTS[a1]",
                s1, e1
            ));
            fc_parts.push("[a0][a1]concat=n=2:v=0:a=1[atrim]".into());
        }
        let atempo = build_atempo_chain(spd);
        let lim = if mp3_vol > 1.01 { ",alimiter=limit=0.95" } else { "" };
        fc_parts.push(format!(
            "[atrim]{},volume={:.3}{},aresample=48000,aformat=channel_layouts=stereo[afin]",
            atempo, mp3_vol, lim
        ));
        args.extend([
            "-filter_complex".into(),
            fc_parts.join(";"),
            "-map".into(),
            "[afin]".into(),
            "-vn".into(),
            "-c:a".into(),
            "libmp3lame".into(),
            "-q:a".into(),
            "0".into(),
            out_path.to_string_lossy().to_string(),
        ]);
        return Ok(args);
    }

    let keep_audio = want_audio && !is_gif;
    if n_seg == 1 {
        let (s0, e0) = segments[0];
        fc_parts.push(format!(
            "[0:v]trim=start={:.4}:end={:.4},setpts=PTS-STARTPTS[vtrim]",
            s0, e0
        ));
        if keep_audio {
            fc_parts.push(format!(
                "[0:a]atrim=start={:.4}:end={:.4},asetpts=PTS-STARTPTS[atrim]",
                s0, e0
            ));
        }
    } else {
        let (s0, e0) = segments[0];
        let (s1, e1) = segments[1];
        fc_parts.push("[0:v]split=2[vs0][vs1]".into());
        fc_parts.push(format!(
            "[vs0]trim=start={:.4}:end={:.4},setpts=PTS-STARTPTS[v0]",
            s0, e0
        ));
        fc_parts.push(format!(
            "[vs1]trim=start={:.4}:end={:.4},setpts=PTS-STARTPTS[v1]",
            s1, e1
        ));
        if keep_audio {
            fc_parts.push("[0:a]asplit=2[as0][as1]".into());
            fc_parts.push(format!(
                "[as0]atrim=start={:.4}:end={:.4},asetpts=PTS-STARTPTS[a0]",
                s0, e0
            ));
            fc_parts.push(format!(
                "[as1]atrim=start={:.4}:end={:.4},asetpts=PTS-STARTPTS[a1]",
                s1, e1
            ));
            fc_parts.push("[v0][a0][v1][a1]concat=n=2:v=1:a=1[vtrim][atrim]".into());
        } else {
            fc_parts.push("[v0][v1]concat=n=2:v=1:a=0[vtrim]".into());
        }
    }

    // Stabilize -> Orient -> Crop -> Blur/Delogo -> Scale -> Overlays -> Speed
    let mut pre_vf = Vec::new();
    if edit.stabilize {
        let smooth = (edit.stabilize_strength.clamp(0.1, 1.0) * 30.0).round() as u32;
        if let Some(trf) = stab_trf_name {
            pre_vf.push(format!(
                "vidstabtransform=input={}:smoothing={}:optzoom=1:interpol=bilinear",
                trf,
                smooth.max(5)
            ));
        } else {
            pre_vf.push("deshake".into());
        }
    }
    push_orient_filters(&mut pre_vf, edit.rotate_deg, edit.flip_h, edit.flip_v);
    let (ow, oh) = oriented_dims(src.width, src.height, edit.rotate_deg);
    let (cw, ch) = push_crop_filter(&mut pre_vf, ow, oh, edit.crop);

    if pre_vf.is_empty() {
        fc_parts.push("[vtrim]null[vpre]".into());
    } else {
        fc_parts.push(format!("[vtrim]{}[vpre]", pre_vf.join(",")));
    }
    fc_parts.extend(build_blur_graph_segment(
        "vpre",
        "vblur",
        cw,
        ch,
        &edit.blurs,
        "eb",
    ));
    fc_parts.push(format!(
        "[vblur]scale={}:{}:flags=lanczos:force_original_aspect_ratio=decrease,pad={}:{}:(ow-iw)/2:(oh-ih)/2,setsar=1[vscaled]",
        out_w, out_h, out_w, out_h
    ));

    let mut cur_v = "vscaled".to_string();
    if let (Some(ov), Some(i_idx)) = (&edit.image_overlay, img_input_idx) {
        let ow_px = even_dim(((out_w as f32) * ov.w.clamp(0.05, 1.0)).round() as u32);
        let oh_px = even_dim(((out_h as f32) * ov.h.clamp(0.05, 1.0)).round() as u32);
        let ox = (((out_w as f32) * ov.x.clamp(0.0, 1.0)).round() as u32)
            .min(out_w.saturating_sub(ow_px));
        let oy = (((out_h as f32) * ov.y.clamp(0.0, 1.0)).round() as u32)
            .min(out_h.saturating_sub(oh_px));
        let op = ov.opacity.clamp(0.05, 1.0);
        fc_parts.push(format!(
            "[{}:v]format=rgba,scale={}:{},colorchannelmixer=aa={:.3}[imgov]",
            i_idx, ow_px, oh_px, op
        ));
        fc_parts.push(format!(
            "[{}][imgov]overlay={}:{}[vimg]",
            cur_v, ox, oy
        ));
        cur_v = "vimg".into();
    }

    if let (Some(tx), Some(t_idx)) = (&edit.text_overlay, txt_input_idx) {
        // Unified center-based overlay clamped inside canvas matching video_viewer preview!
        let tx_expr = format!("'max(0,min(W-w,W*{:.4}-w/2))'", tx.x.clamp(0.0, 1.0));
        let ty_expr = format!("'max(0,min(H-h,H*{:.4}-h/2))'", tx.y.clamp(0.0, 1.0));
        fc_parts.push(format!(
            "[{}][{}:v]overlay=x={}:y={}[vtxt]",
            cur_v, t_idx, tx_expr, ty_expr
        ));
        cur_v = "vtxt".into();
    }

    let fps_cap = if spd > 1.01 && src.fps * spd as f64 > 60.5 {
        ",fps=60"
    } else {
        ""
    };
    if is_gif {
        fc_parts.push(format!(
            "[{}]setpts=(PTS-STARTPTS)/{:.4},fps=15,scale='min(720,iw)':-2:flags=lanczos,split[gs0][gs1];[gs0]palettegen=stats_mode=diff[gp];[gs1][gp]paletteuse=dither=sierra2_4a[vfin]",
            cur_v, spd
        ));
        args.extend([
            "-filter_complex".into(),
            fc_parts.join(";"),
            "-map".into(),
            "[vfin]".into(),
            "-loop".into(),
            "0".into(),
            out_path.to_string_lossy().to_string(),
        ]);
        return Ok(args);
    }

    fc_parts.push(format!(
        "[{}]setpts=(PTS-STARTPTS)/{:.4}{},format=yuv420p[vfin]",
        cur_v, spd, fps_cap
    ));
    if keep_audio {
        let atempo = build_atempo_chain(spd);
        let lim = if vol > 1.01 { ",alimiter=limit=0.95" } else { "" };
        fc_parts.push(format!(
            "[atrim]{},volume={:.3}{},aresample=48000,aformat=channel_layouts=stereo[afin]",
            atempo, vol, lim
        ));
        args.extend([
            "-filter_complex".into(),
            fc_parts.join(";"),
            "-map".into(),
            "[vfin]".into(),
            "-map".into(),
            "[afin]".into(),
        ]);
    } else {
        args.extend([
            "-filter_complex".into(),
            fc_parts.join(";"),
            "-map".into(),
            "[vfin]".into(),
            "-an".into(),
        ]);
    }
    let _ = loop_n; // Loop is executed via streaming -stream_loop <N-1> -c copy in export_video() to avoid OOM!

    if fmt == "webm" {
        args.extend([
            "-c:v".into(),
            "libvpx-vp9".into(),
            "-deadline".into(),
            "good".into(),
            "-cpu-used".into(),
            "2".into(),
            "-row-mt".into(),
            "1".into(),
            "-crf".into(),
            "24".into(),
            "-b:v".into(),
            "0".into(),
        ]);
        if keep_audio {
            args.extend(["-c:a".into(), "libopus".into(), "-b:a".into(), "192k".into()]);
        }
    } else {
        if let Some(hw) = hw_h264 {
            args.extend(["-c:v".into(), hw.into()]);
            match hw {
                "h264_nvenc" => args.extend([
                    "-rc".into(),
                    "vbr".into(),
                    "-preset".into(),
                    "p4".into(),
                    "-cq".into(),
                    "18".into(),
                    "-b:v".into(),
                    "0".into(),
                ]),
                "h264_qsv" => args.extend(["-global_quality".into(), "18".into()]),
                _ => args.extend([
                    "-rc".into(),
                    "cqp".into(),
                    "-qp_i".into(),
                    "18".into(),
                    "-qp_p".into(),
                    "18".into(),
                ]),
            }
        } else {
            args.extend([
                "-c:v".into(),
                "libx264".into(),
                "-preset".into(),
                "medium".into(),
                "-crf".into(),
                "18".into(),
            ]);
        }
        args.extend(["-pix_fmt".into(), "yuv420p".into()]);
        if keep_audio {
            args.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "192k".into()]);
        }
        if matches!(fmt.as_str(), "mp4" | "mov") {
            args.extend(["-movflags".into(), "+faststart".into()]);
        }
    }

    args.push(out_path.to_string_lossy().to_string());
    Ok(args)
}

#[allow(clippy::too_many_arguments)]
fn run_ffmpeg_with_progress(
    ffmpeg: &Path,
    args: &[String],
    cwd: Option<&Path>,
    total_dur: f64,
    core: &AppCore,
    session: u64,
    stage: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<(), String> {
    let mut cmd = Command::new(ffmpeg);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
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

pub fn export_video(
    core: &Arc<AppCore>,
    session: u64,
    src: &VideoSource,
    edit: &VideoEditState,
    out_dir: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, String> {
    let _export_guard = ExportCountGuard::new();
    if !src.path.is_file() {
        return Err("Source file no longer exists".into());
    }
    let fmt = edit.format.to_ascii_lowercase();
    if fmt != "mp3" {
        if let Some(ref ov) = edit.image_overlay {
            if !ov.path.is_file() {
                return Err("Overlay image file is missing".into());
            }
        }
    }
    let ffmpeg =
        find_binary("ffmpeg").ok_or("FFmpeg not found. Install FFmpeg in Settings → Updates.")?;
    std::fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;

    let stem = src
        .path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("video");
    let final_path = unique_out_path(out_dir, stem, "edited", &fmt);
    let tmp_path = out_dir.join(format!(".hustfy-video-{}.{}", Uuid::new_v4().simple(), fmt));
    let loop_n = edit.loop_count.clamp(1, 10);
    let seg_dur = (edit.trimmed_duration(src.duration) / edit.speed.clamp(0.25, 4.0) as f64).max(0.1);
    let total_dur = edit.output_duration(src.duration).max(0.1);

    // Optional text PNG temp file
    let mut temp_files: Vec<PathBuf> = Vec::new();
    let text_png = if let Some(ref tx) = edit.text_overlay {
        if !tx.text.trim().is_empty() && fmt != "mp3" {
            let p = out_dir.join(format!(".hustfy-txt-{}.png", Uuid::new_v4().simple()));
            let (out_w, out_h) = edit.output_dims(src);
            render_text_overlay_png_ex(tx, out_w, out_h, &p)?;
            temp_files.push(p.clone());
            Some(p)
        } else {
            None
        }
    } else {
        None
    };

    // Optional vidstab pass 1 (only when untrimmed & video output).
    let stab_trf_name = if edit.stabilize && fmt != "mp3" && !edit.has_trim(src.duration) {
        let bare = format!(".hustfy-stab-{}.trf", Uuid::new_v4().simple());
        let trf_path = out_dir.join(&bare);
        let shakiness = (edit.stabilize_strength.clamp(0.1, 1.0) * 10.0)
            .round()
            .clamp(1.0, 10.0) as u32;
        let pass1_args = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-i".into(),
            src.path.to_string_lossy().to_string(),
            "-vf".into(),
            format!("vidstabdetect=shakiness={}:result={}", shakiness, bare),
            "-f".into(),
            "null".into(),
            "-".into(),
        ];
        let p1 = run_ffmpeg_with_progress(
            &ffmpeg,
            &pass1_args,
            Some(out_dir),
            src.duration,
            core,
            session,
            "Analyzing motion…",
            cancel,
        );
        match p1 {
            Ok(()) if trf_path.is_file() => {
                temp_files.push(trf_path);
                Some(bare)
            }
            Err(e) if e == "Cancelled" => {
                let _ = std::fs::remove_file(&trf_path);
                for f in temp_files {
                    let _ = std::fs::remove_file(f);
                }
                return Err(e);
            }
            _ => {
                let _ = std::fs::remove_file(&trf_path);
                None // fallback cleanly to single-pass deshake
            }
        }
    } else {
        None
    };

    let fast = edit.can_fast_copy(src) && loop_n == 1;
    let hw_enc = if !fast && !matches!(fmt.as_str(), "webm" | "gif" | "mp3") {
        probe_hw_h264_encoder(&ffmpeg)
    } else {
        None
    };
    let stage = if fmt == "gif" {
        "Exporting GIF…"
    } else if fmt == "mp3" {
        "Extracting MP3…"
    } else if fast {
        "Fast copy…"
    } else {
        "Exporting…"
    };
    let seg_path = if loop_n > 1 && fmt != "gif" {
        let sp = out_dir.join(format!(".hustfy-seg-{}.{}", Uuid::new_v4().simple(), fmt));
        temp_files.push(sp.clone());
        sp
    } else {
        tmp_path.clone()
    };
    let args = build_export_args(
        src,
        edit,
        &seg_path,
        hw_enc,
        text_png.as_deref(),
        stab_trf_name.as_deref(),
    )?;
    let cwd = stab_trf_name.as_ref().map(|_| out_dir);
    let pass_dur = if seg_path != tmp_path { seg_dur } else { total_dur };
    let res = run_ffmpeg_with_progress(&ffmpeg, &args, cwd, pass_dur, core, session, stage, cancel);

    match res {
        Ok(()) => {}
        Err(e) if e == "Cancelled" => {
            let _ = std::fs::remove_file(&tmp_path);
            for f in temp_files {
                let _ = std::fs::remove_file(f);
            }
            return Err(e);
        }
        Err(_gpu_err) if hw_enc.is_some() => {
            let _ = std::fs::remove_file(&seg_path);
            let cpu_args = build_export_args(
                src,
                edit,
                &seg_path,
                None,
                text_png.as_deref(),
                stab_trf_name.as_deref(),
            )?;
            if let Err(e2) = run_ffmpeg_with_progress(
                &ffmpeg,
                &cpu_args,
                cwd,
                pass_dur,
                core,
                session,
                "Exporting (CPU)…",
                cancel,
            ) {
                let _ = std::fs::remove_file(&tmp_path);
                for f in temp_files {
                    let _ = std::fs::remove_file(f);
                }
                return Err(e2);
            }
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            for f in temp_files {
                let _ = std::fs::remove_file(f);
            }
            return Err(e);
        }
    }

    // Constant-RAM streaming loop via -stream_loop <N-1> -c copy!
    if seg_path != tmp_path && loop_n > 1 {
        let mut loop_args = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-fflags".into(),
            "+genpts".into(),
            "-stream_loop".into(),
            (loop_n - 1).to_string(),
            "-i".into(),
            seg_path.to_string_lossy().to_string(),
            "-c".into(),
            "copy".into(),
        ];
        if matches!(fmt.as_str(), "mp4" | "mov") {
            loop_args.extend(["-movflags".into(), "+faststart".into()]);
        }
        loop_args.push(tmp_path.to_string_lossy().to_string());
        if let Err(e) = run_ffmpeg_with_progress(
            &ffmpeg,
            &loop_args,
            None,
            total_dur,
            core,
            session,
            "Exporting…",
            cancel,
        ) {
            let _ = std::fs::remove_file(&tmp_path);
            for f in temp_files {
                let _ = std::fs::remove_file(f);
            }
            return Err(e);
        }
    }

    for f in temp_files {
        let _ = std::fs::remove_file(f);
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

    fn dummy_src() -> VideoSource {
        VideoSource {
            path: PathBuf::from("sample.mp4"),
            name: "sample.mp4".into(),
            duration: 60.0,
            width: 1080,
            height: 1920,
            fps: 30.0,
            has_audio: true,
            vcodec: "h264".into(),
            acodec: "aac".into(),
        }
    }

    #[test]
    fn edit_state_fast_copy_cutout_and_preview_fast_seek() {
        let src = dummy_src();
        let mut edit = VideoEditState::new_for_source(&src);
        assert!(edit.can_fast_copy(&src));
        assert_eq!(edit.output_dims(&src), (1080, 1920));
        assert!((edit.output_duration(60.0) - 60.0).abs() < 1e-6);

        // Preview MUST pass -ss BEFORE -i for instant seek & A/V sync
        let pa = build_preview_args(&src, &edit, 25.0, false, 24).unwrap();
        let v_ss = pa.v_args.iter().position(|x| x == "-ss").unwrap();
        let v_i = pa.v_args.iter().position(|x| x == "-i").unwrap();
        let a_ss = pa.a_args.iter().position(|x| x == "-ss").unwrap();
        let a_i = pa.a_args.iter().position(|x| x == "-i").unwrap();
        assert!(v_ss < v_i);
        assert!(a_ss < a_i);
        assert_eq!((pa.out_w, pa.out_h), (404, 720));
        assert!((pa.end_src_t - 60.0).abs() < 1e-6);
        assert!(pa.v_args.contains(&"rgb24".to_string()));

        // CutOut mode duration and fast-copy disabled
        edit.trim_in = 10.0;
        edit.trim_out = 25.0;
        edit.trim_mode = TrimMode::CutOut;
        assert!(!edit.can_fast_copy(&src));
        assert!((edit.trimmed_duration(60.0) - 45.0).abs() < 1e-6);

        // Speed & loop duration math
        edit.speed = 2.0;
        edit.loop_count = 3;
        assert!((edit.output_duration(60.0) - 67.5).abs() < 1e-6);
        assert_eq!(build_atempo_chain(4.0), "atempo=2.0,atempo=2.0");
        assert_eq!(build_atempo_chain(0.25), "atempo=0.5,atempo=0.5");

        // Resolution cap
        edit.resolution = VideoResolution::P720;
        assert_eq!(edit.output_dims(&src), (720, 1280));

        // Timecode roundtrip
        assert_eq!(format_timecode(65.4), "01:05.4");
        assert_eq!(format_timecode(3661.2), "01:01:01.2");
        assert!((parse_timecode("01:05.4").unwrap() - 65.4).abs() < 1e-6);
        assert!(parse_timecode("99:99").is_none());
    }

    #[test]
    fn live_ffmpeg_online_cutter_all_tools_roundtrip() {
        let Some(ffmpeg) = find_binary("ffmpeg") else {
            return;
        };
        if find_binary("ffprobe").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.mp4");
        let logo = dir.path().join("logo.png");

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
            "testsrc=duration=2.5:size=320x240:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2.5",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
            input.to_str().unwrap(),
        ]);
        let out = run_command_with_timeout(&mut cmd, Duration::from_secs(20), "synth").unwrap();
        assert!(out.status.success());

        // Create tiny RGBA overlay image
        let img = RgbaImage::from_pixel(32, 32, Rgba([255, 0, 0, 200]));
        img.save(&logo).unwrap();

        let src = probe_video(&input).unwrap();
        assert!(src.has_audio);
        assert_eq!((src.width, src.height), (320, 240));

        // Raw rgb24 frame extract is opaque
        let base_edit = VideoEditState::new_for_source(&src);
        let (rgba, fw, fh) = extract_frame_rgba(&src, &base_edit, 0.5, false, 320).unwrap();
        assert_eq!(rgba.len(), (fw * fh * 4) as usize);
        assert!(rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255));

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(AppCore::load(tx));
        let cancel = Arc::new(AtomicBool::new(false));

        // Trimming always runs frame-accurate HQ re-encode by default
        let mut trim_edit = base_edit.clone();
        trim_edit.trim_in = 0.3;
        trim_edit.trim_out = 1.8;
        assert!(!trim_edit.can_fast_copy(&src));
        let fast_out = export_video(&core, 1, &src, &trim_edit, dir.path(), &cancel).unwrap();
        assert!(fast_out.is_file());

        // 2. Full tool pipeline: CutOut + Crop + Rotate + Flip + Speed + Volume + Loop + Image + Vietnamese Text + Blur + Stabilize
        let mut full_edit = base_edit;
        full_edit.trim_in = 0.6;
        full_edit.trim_out = 1.2;
        full_edit.trim_mode = TrimMode::CutOut;
        full_edit.rotate_deg = 90;
        full_edit.flip_h = true;
        full_edit.crop = Some([0.05, 0.05, 0.9, 0.9]);
        full_edit.resolution = VideoResolution::P240;
        full_edit.speed = 1.5;
        full_edit.volume = 0.8;
        full_edit.loop_count = 2;
        full_edit.stabilize = true;
        full_edit.image_overlay = Some(ImageOverlay {
            path: logo,
            x: 0.05,
            y: 0.05,
            w: 0.2,
            h: 0.2,
            opacity: 0.85,
        });
        full_edit.text_overlay = Some(TextOverlay {
            text: "Xin chào Việt Nam".into(),
            x: 0.5,
            y: 0.85,
            font_size: 28.0,
            color: [255, 255, 255],
        });
        full_edit.blurs.push(BlurRegion {
            x: 0.5,
            y: 0.1,
            w: 0.25,
            h: 0.25,
            delogo: true,
        });

        let full_out = export_video(&core, 2, &src, &full_edit, dir.path(), &cancel).unwrap();
        assert!(full_out.is_file());
        let probed = probe_video(&full_out).unwrap();
        assert!(probed.has_audio);
        assert!(probed.duration > 1.5 && probed.duration < 4.0);
    }

    fn probe_mean_volume_db(ffmpeg: &Path, path: &Path) -> f64 {
        let mut cmd = Command::new(ffmpeg);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.args([
            "-hide_banner",
            "-nostats",
            "-i",
            path.to_str().unwrap(),
            "-af",
            "volumedetect",
            "-vn",
            "-f",
            "null",
            "-",
        ]);
        let out = run_command_with_timeout(&mut cmd, Duration::from_secs(15), "volumedetect")
            .unwrap();
        assert!(out.status.success(), "volumedetect failed");
        let stderr = String::from_utf8_lossy(&out.stderr);
        for line in stderr.lines() {
            if let Some(rest) = line.split("mean_volume:").nth(1) {
                let tok = rest.split_whitespace().next().unwrap_or("");
                if tok == "-inf" {
                    return f64::NEG_INFINITY;
                }
                if let Ok(v) = tok.parse::<f64>() {
                    return v;
                }
            }
        }
        panic!("mean_volume not found in volumedetect output: {}", stderr);
    }

    fn frame_avg_abs_diff(a: &[u8], b: &[u8]) -> f64 {
        assert_eq!(a.len(), b.len());
        let mut sum = 0u64;
        for (x, y) in a.iter().zip(b.iter()) {
            sum += (*x as i32 - *y as i32).unsigned_abs() as u64;
        }
        sum as f64 / a.len().max(1) as f64
    }

    #[test]
    fn live_ffmpeg_every_video_tool_verified() {
        // 1. Unit resolution math (both upscale and downscale)
        let mut s1080 = dummy_src();
        s1080.width = 1920;
        s1080.height = 1080;
        let mut res_edit = VideoEditState::new_for_source(&s1080);
        assert_eq!(res_edit.output_dims(&s1080), (1920, 1080));
        res_edit.resolution = VideoResolution::P1440;
        assert_eq!(res_edit.output_dims(&s1080), (2560, 1440));
        res_edit.resolution = VideoResolution::P720;
        assert_eq!(res_edit.output_dims(&s1080), (1280, 720));

        let s_vert = dummy_src(); // 1080x1920
        let mut vert_edit = VideoEditState::new_for_source(&s_vert);
        vert_edit.resolution = VideoResolution::P1440;
        assert_eq!(vert_edit.output_dims(&s_vert), (1440, 2560));

        let Some(ffmpeg) = find_binary("ffmpeg") else {
            return;
        };
        if find_binary("ffprobe").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("base.mp4");
        let silent_in = dir.path().join("silent.mp4");
        let red_png = dir.path().join("red.png");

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
            "testsrc=duration=2.5:size=320x240:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2.5",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
            input.to_str().unwrap(),
        ]);
        assert!(run_command_with_timeout(&mut cmd, Duration::from_secs(20), "synth base")
            .unwrap()
            .status
            .success());

        let mut scmd = Command::new(&ffmpeg);
        #[cfg(windows)]
        scmd.creation_flags(CREATE_NO_WINDOW);
        scmd.args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1.0:size=320x240:rate=24",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-an",
            silent_in.to_str().unwrap(),
        ]);
        assert!(run_command_with_timeout(&mut scmd, Duration::from_secs(20), "synth silent")
            .unwrap()
            .status
            .success());

        RgbaImage::from_pixel(32, 32, Rgba([255, 0, 0, 255]))
            .save(&red_png)
            .unwrap();

        let src = probe_video(&input).unwrap();
        let base = VideoEditState::new_for_source(&src);
        let (base_frame, bw, bh) = extract_frame_rgba(&src, &base, 0.5, false, 320).unwrap();
        assert_eq!((bw, bh), (320, 240));

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(AppCore::load(tx));
        let cancel = Arc::new(AtomicBool::new(false));
        let mut sess = 100u64;
        let mut run = |edit: &VideoEditState, s: &VideoSource| -> PathBuf {
            sess += 1;
            export_video(&core, sess, s, edit, dir.path(), &cancel).unwrap()
        };

        // 2. Untouched fast-copy
        assert!(base.can_fast_copy(&src));
        let copy_out = run(&base, &src);
        let copy_p = probe_video(&copy_out).unwrap();
        assert_eq!((copy_p.width, copy_p.height), (320, 240));
        assert!((copy_p.duration - src.duration).abs() < 0.25);

        // 3. Tool 1a — Trim (Keep)
        let mut e = base.clone();
        e.trim_in = 0.5;
        e.trim_out = 1.7;
        assert!(!e.can_fast_copy(&src));
        let p = probe_video(&run(&e, &src)).unwrap();
        assert!((1.05..=1.35).contains(&p.duration), "trim keep dur={}", p.duration);

        // 4. Tool 1b — Trim (CutOut)
        let mut e = base.clone();
        e.trim_mode = TrimMode::CutOut;
        e.trim_in = 0.6;
        e.trim_out = 1.4;
        let p = probe_video(&run(&e, &src)).unwrap();
        assert!((1.55..=1.85).contains(&p.duration), "trim cutout dur={}", p.duration);

        // 5. Tool 2 — Crop
        let mut e = base.clone();
        e.crop = Some([0.1, 0.1, 0.5, 0.5]);
        let p = probe_video(&run(&e, &src)).unwrap();
        assert_eq!((p.width, p.height), (160, 120));

        // 6. Tool 3 — Rotate
        let mut e = base.clone();
        e.rotate_deg = 90;
        let p = probe_video(&run(&e, &src)).unwrap();
        assert_eq!((p.width, p.height), (240, 320));
        let mut e = base.clone();
        e.rotate_deg = 180;
        let p = probe_video(&run(&e, &src)).unwrap();
        assert_eq!((p.width, p.height), (320, 240));

        // 7. Tool 4 — Flip
        let mut e = base.clone();
        e.flip_h = true;
        e.flip_v = true;
        let flip_out = run(&e, &src);
        let flip_p = probe_video(&flip_out).unwrap();
        assert_eq!((flip_p.width, flip_p.height), (320, 240));
        let (flip_fr, _, _) = extract_frame_rgba(&flip_p, &VideoEditState::new_for_source(&flip_p), 0.5, false, 320).unwrap();
        assert!(frame_avg_abs_diff(&base_frame, &flip_fr) > 10.0, "flip did not change frame");

        // 8. Tool 5 — Resolution (live upscale 320x240 -> 960x720, then live downscale 960x720 -> 640x480)
        let mut e = base.clone();
        e.resolution = VideoResolution::P720;
        let up_out = run(&e, &src);
        let up_p = probe_video(&up_out).unwrap();
        assert_eq!((up_p.width, up_p.height), (960, 720));

        let mut e_down = VideoEditState::new_for_source(&up_p);
        e_down.resolution = VideoResolution::P480;
        let down_p = probe_video(&run(&e_down, &up_p)).unwrap();
        assert_eq!((down_p.width, down_p.height), (640, 480));

        // 9. Tool 6 — Volume & Mute
        let mut e = base.clone();
        e.muted = true;
        let mute_out = run(&e, &src);
        let mute_p = probe_video(&mute_out).unwrap();
        assert!(!mute_p.has_audio, "expected muted output to have no audio stream");

        let src_db = probe_mean_volume_db(&ffmpeg, &src.path);
        let mut e = base.clone();
        e.volume = 1.8;
        let loud_out = run(&e, &src);
        let loud_db = probe_mean_volume_db(&ffmpeg, &loud_out);
        assert!(loud_db > src_db + 2.0, "expected louder audio: loud={} src={}", loud_db, src_db);

        // 10. Tool 7 — Speed (2.0x and 0.5x)
        let mut e = base.clone();
        e.speed = 2.0;
        let p = probe_video(&run(&e, &src)).unwrap();
        assert!((1.10..=1.45).contains(&p.duration), "speed 2x dur={}", p.duration);

        let mut e = base.clone();
        e.trim_in = 0.0;
        e.trim_out = 1.0;
        e.speed = 0.5;
        let p = probe_video(&run(&e, &src)).unwrap();
        assert!((1.80..=2.25).contains(&p.duration), "speed 0.5x dur={}", p.duration);

        // 11. Tool 8 — Loop (3x on 0.8s)
        let mut e = base.clone();
        e.trim_in = 0.0;
        e.trim_out = 0.8;
        e.loop_count = 3;
        let p = probe_video(&run(&e, &src)).unwrap();
        assert!((2.20..=2.65).contains(&p.duration), "loop 3x dur={}", p.duration);

        // 12. Tool 9 — Stabilize (untrimmed vidstab 2-pass + trimmed deshake fallback)
        let mut e = base.clone();
        e.stabilize = true;
        let stab_p = probe_video(&run(&e, &src)).unwrap();
        assert_eq!((stab_p.width, stab_p.height), (320, 240));
        assert!(
            std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(Result::ok)
                .all(|f| f.path().extension().and_then(|x| x.to_str()) != Some("trf")),
            "leftover .trf file found"
        );

        let mut e = base.clone();
        e.trim_in = 0.3;
        e.trim_out = 1.8;
        e.stabilize = true;
        let stab_trim_p = probe_video(&run(&e, &src)).unwrap();
        assert!((1.3..=1.7).contains(&stab_trim_p.duration));

        // 13. Tool 10 — Add Image Overlay (solid red PNG at top-left)
        let mut e = base.clone();
        e.image_overlay = Some(ImageOverlay {
            path: red_png,
            x: 0.0,
            y: 0.0,
            w: 0.35,
            h: 0.35,
            opacity: 1.0,
        });
        let img_p = probe_video(&run(&e, &src)).unwrap();
        let (img_fr, _, _) = extract_frame_rgba(&img_p, &VideoEditState::new_for_source(&img_p), 0.5, false, 320).unwrap();
        let mut red_hits = 0usize;
        for y in 4..40u32 {
            for x in 4..40u32 {
                let idx = ((y * 320 + x) * 4) as usize;
                if img_fr[idx] > 200 && img_fr[idx + 1] < 50 && img_fr[idx + 2] < 50 {
                    red_hits += 1;
                }
            }
        }
        assert!(red_hits > 500, "image overlay did not render red pixels (hits={})", red_hits);

        // 14. Tool 11 — Add Text Overlay (Vietnamese UTF-8)
        let mut e = base.clone();
        e.text_overlay = Some(TextOverlay {
            text: "Tiếng Việt 100%".into(),
            x: 0.5,
            y: 0.5,
            font_size: 44.0,
            color: [255, 255, 255],
        });
        let txt_p = probe_video(&run(&e, &src)).unwrap();
        let (txt_fr, _, _) = extract_frame_rgba(&txt_p, &VideoEditState::new_for_source(&txt_p), 0.5, false, 320).unwrap();
        assert!(frame_avg_abs_diff(&base_frame, &txt_fr) > 1.0, "text overlay did not change frame");
        assert!(
            std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(Result::ok)
                .all(|f| !f.file_name().to_string_lossy().starts_with(".hustfy-txt-")),
            "leftover text overlay PNG found"
        );

        // 15. Tool 12 — Remove Logo (Blur AND Delogo, including small & edge boxes)
        let mut e = base.clone();
        e.blurs.push(BlurRegion { x: 0.0, y: 0.0, w: 0.04, h: 0.04, delogo: false });
        e.blurs.push(BlurRegion { x: 0.2, y: 0.2, w: 0.3, h: 0.3, delogo: false });
        let blur_p = probe_video(&run(&e, &src)).unwrap();
        let (blur_fr, _, _) = extract_frame_rgba(&blur_p, &VideoEditState::new_for_source(&blur_p), 0.5, false, 320).unwrap();
        let mut box_diff = 0u64;
        let mut box_n = 0u64;
        for y in 48..120u32 {
            for x in 64..160u32 {
                let idx = ((y * 320 + x) * 4) as usize;
                for c in 0..3 {
                    box_diff += (base_frame[idx + c] as i32 - blur_fr[idx + c] as i32).unsigned_abs() as u64;
                    box_n += 1;
                }
            }
        }
        assert!(box_diff as f64 / box_n as f64 > 1.0, "blur box did not affect pixels");

        let mut e = base.clone();
        e.blurs.push(BlurRegion { x: 0.0, y: 0.0, w: 0.25, h: 0.25, delogo: true });
        e.blurs.push(BlurRegion { x: 0.8, y: 0.8, w: 0.25, h: 0.25, delogo: true });
        let dl_p = probe_video(&run(&e, &src)).unwrap();
        assert_eq!((dl_p.width, dl_p.height), (320, 240));

        // 16. All 4 Export Formats (trimmed)
        for fmt in ["mp4", "mkv", "webm", "mov"] {
            let mut e = base.clone();
            e.trim_in = 0.2;
            e.trim_out = 1.2;
            e.format = fmt.into();
            let out_f = run(&e, &src);
            assert_eq!(out_f.extension().and_then(|x| x.to_str()), Some(fmt));
            let fp = probe_video(&out_f).unwrap();
            assert!((0.85..=1.20).contains(&fp.duration), "fmt={} dur={}", fmt, fp.duration);
        }

        // 17. Silent video (no audio stream) with trim + speed
        let ssrc = probe_video(&silent_in).unwrap();
        assert!(!ssrc.has_audio);
        let mut e = VideoEditState::new_for_source(&ssrc);
        e.trim_in = 0.1;
        e.trim_out = 0.9;
        e.speed = 2.0;
        let sp = probe_video(&run(&e, &ssrc)).unwrap();
        assert!((0.25..=0.60).contains(&sp.duration), "silent dur={}", sp.duration);
    }

    #[test]
    fn v230_boxblur_radii_and_preview_speed_and_cutout_zero() {
        // 1. build_preview_args must place `-t` before `-i`.
        let src_meta = dummy_src();
        let mut edit = VideoEditState::new_for_source(&src_meta);
        edit.speed = 2.0;
        let args = build_preview_args(&src_meta, &edit, 0.0, true, 24).unwrap();
        let v_t = args.v_args.iter().position(|a| a == "-t").unwrap();
        let v_i = args.v_args.iter().position(|a| a == "-i").unwrap();
        let a_t = args.a_args.iter().position(|a| a == "-t").unwrap();
        let a_i = args.a_args.iter().position(|a| a == "-i").unwrap();
        assert!(v_t < v_i, "video -t must precede -i: {:?}", args.v_args);
        assert!(a_t < a_i, "audio -t must precede -i: {:?}", args.a_args);

        // 2. CutOut covering entire clip (0s remaining) must return an error.
        let Some(ffmpeg) = find_binary("ffmpeg") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let in_mp4 = dir.path().join("blur_test.mp4");
        let mut gen = Command::new(&ffmpeg);
        #[cfg(windows)]
        gen.creation_flags(CREATE_NO_WINDOW);
        gen.args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=180x120:rate=24:duration=1.0",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&in_mp4);
        let gen_out = run_command_with_timeout(&mut gen, Duration::from_secs(20), "gen blur test").unwrap();
        assert!(gen_out.status.success(), "gen failed");
        let src = probe_video(&in_mp4).unwrap();

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(AppCore::load(tx));
        let cancel = Arc::new(AtomicBool::new(false));
        let mut zero_cut = VideoEditState::new_for_source(&src);
        zero_cut.trim_mode = TrimMode::CutOut;
        zero_cut.trim_in = 0.0;
        zero_cut.trim_out = src.duration;
        assert!(
            export_video(&core, 1, &src, &zero_cut, dir.path(), &cancel).is_err(),
            "CutOut covering full clip must fail"
        );

        // 3. Live FFmpeg boxblur across tiny-to-medium box pixel sizes [4..64] must never error.
        for px in [4u32, 8, 12, 16, 20, 24, 28, 32, 64] {
            let blurs = [BlurRegion {
                x: 0.1,
                y: 0.1,
                w: (px as f32 / src.width as f32).clamp(0.02, 1.0),
                h: (px as f32 / src.height as f32).clamp(0.02, 1.0),
                delogo: false,
            }];
            let fc = build_blur_graph_segment("0:v", "vout", src.width, src.height, &blurs, "t").join(";");
            let mut cmd = Command::new(&ffmpeg);
            #[cfg(windows)]
            cmd.creation_flags(CREATE_NO_WINDOW);
            let out_f = dir.path().join(format!("blur_{}.mp4", px));
            cmd.args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-i",
            ])
            .arg(&in_mp4)
            .args(["-filter_complex", &fc, "-map", "[vout]", "-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&out_f);
            let res = run_command_with_timeout(&mut cmd, Duration::from_secs(20), "boxblur test").unwrap();
            assert!(
                res.status.success(),
                "boxblur failed for px={} fc={}: {}",
                px,
                fc,
                String::from_utf8_lossy(&res.stderr)
            );
        }

        // 4. GIF & MP3 quick export must succeed (never fail with "Unsupported export format").
        let av_mp4 = dir.path().join("av_test.mp4");
        let mut gen_av = Command::new(&ffmpeg);
        #[cfg(windows)]
        gen_av.creation_flags(CREATE_NO_WINDOW);
        gen_av
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=15:duration=1.0",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1.0",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(&av_mp4);
        assert!(run_command_with_timeout(&mut gen_av, Duration::from_secs(20), "gen av test").unwrap().status.success());
        let av_src = probe_video(&av_mp4).unwrap();
        for fmt in ["gif", "mp3"] {
            let mut qe = VideoEditState::new_for_source(&av_src);
            qe.format = fmt.into();
            let qout = export_video(&core, 9, &av_src, &qe, dir.path(), &cancel).unwrap();
            assert_eq!(qout.extension().and_then(|x| x.to_str()), Some(fmt));
            assert!(std::fs::metadata(&qout).unwrap().len() > 0);
        }
        // Full-clip CutOut must display 0.0s, not 0.1s.
        assert!(zero_cut.trimmed_duration(src.duration) < 0.05);
    }

    #[test]
    fn v240_gif_and_mp3_loop_and_export_counter() {
        let before = active_export_count();
        {
            let _g = ExportCountGuard::new();
            assert!(active_export_count() >= before.min(1) + 1 || active_export_count() > 0);
        }
        let src = VideoSource {
            path: PathBuf::from("dummy.mp4"),
            name: "dummy.mp4".into(),
            duration: 4.0,
            width: 320,
            height: 240,
            fps: 30.0,
            has_audio: true,
            vcodec: "h264".into(),
            acodec: "aac".into(),
        };
        let mut gif_e = VideoEditState::new_for_source(&src);
        gif_e.format = "gif".into();
        gif_e.loop_count = 5;
        assert!((gif_e.output_duration(4.0) - 4.0).abs() < 1e-3);

        let mut mp3_e = VideoEditState::new_for_source(&src);
        mp3_e.format = "mp3".into();
        mp3_e.loop_count = 3;
        assert!((mp3_e.output_duration(4.0) - 12.0).abs() < 1e-3);
        let args = build_export_args(&src, &mp3_e, Path::new("out.mp3"), None, None, None).unwrap();
        assert!(!args.iter().any(|a| a.contains("aloop=")), "must stream-loop MP3 instead of RAM aloop");
    }
}
