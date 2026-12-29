use super::optimize::read_exif_datetime;
use super::{image_output_path, load_image_oriented, save_image_format, save_image_hq, source_stem};
use ab_glyph::{Font, FontVec, PxScale, ScaleFont};
use color_quant::NeuQuant;
use image::imageops::{self, FilterType};
use image::{DynamicImage, Rgba, RgbaImage};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatermarkPos {
    TopLeft,
    TopCenter,
    TopRight,
    CenterLeft,
    Center,
    CenterRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
    Tiled,
}

impl WatermarkPos {
    pub const ALL: &'static [WatermarkPos] = &[
        Self::BottomRight,
        Self::BottomLeft,
        Self::BottomCenter,
        Self::Center,
        Self::TopLeft,
        Self::TopRight,
        Self::TopCenter,
        Self::CenterLeft,
        Self::CenterRight,
        Self::Tiled,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::TopLeft => "Top Left",
            Self::TopCenter => "Top Center",
            Self::TopRight => "Top Right",
            Self::CenterLeft => "Middle Left",
            Self::Center => "Center",
            Self::CenterRight => "Middle Right",
            Self::BottomLeft => "Bottom Left",
            Self::BottomCenter => "Bottom Center",
            Self::BottomRight => "Bottom Right",
            Self::Tiled => "Tiled Grid",
        }
    }
}

#[derive(Debug, Clone)]
pub enum WatermarkMode {
    Text(String),
    Logo(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateStampStyle {
    Film90s,
    CleanMinimal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedactKind {
    Blur,
    Pixelate,
    BlackBox,
}

#[derive(Debug, Clone, Copy)]
pub struct RedactBox {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub kind: RedactKind,
    pub strength: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeautifyBg {
    Midnight,
    Slate,
    Ocean,
    Sunset,
    Emerald,
    Light,
    Dark,
}

impl BeautifyBg {
    pub const ALL: &'static [BeautifyBg] = &[
        Self::Midnight,
        Self::Slate,
        Self::Ocean,
        Self::Sunset,
        Self::Emerald,
        Self::Light,
        Self::Dark,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Midnight => "Midnight",
            Self::Slate => "Slate",
            Self::Ocean => "Ocean",
            Self::Sunset => "Sunset",
            Self::Emerald => "Emerald",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }

    pub fn stops(self) -> ([u8; 3], [u8; 3]) {
        match self {
            Self::Midnight => ([24, 24, 34], [58, 58, 82]),
            Self::Slate => ([51, 65, 85], [15, 23, 42]),
            Self::Ocean => ([14, 116, 144], [30, 58, 138]),
            Self::Sunset => ([234, 88, 12], [157, 23, 77]),
            Self::Emerald => ([5, 150, 105], [17, 94, 89]),
            Self::Light => ([241, 245, 249], [226, 232, 240]),
            Self::Dark => ([18, 18, 20], [32, 32, 36]),
        }
    }
}

static SYSTEM_FONT: OnceLock<Option<FontVec>> = OnceLock::new();

pub fn load_system_font() -> Option<&'static FontVec> {
    SYSTEM_FONT
        .get_or_init(|| {
            let candidates = [
                r"C:\Windows\Fonts\segoeuib.ttf",
                r"C:\Windows\Fonts\segoeui.ttf",
                r"C:\Windows\Fonts\arialbd.ttf",
                r"C:\Windows\Fonts\arial.ttf",
                r"C:\Windows\Fonts\consolab.ttf",
                "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
            ];
            for p in candidates {
                if let Ok(bytes) = fs::read(p) {
                    if let Ok(font) = FontVec::try_from_vec(bytes) {
                        return Some(font);
                    }
                }
            }
            None
        })
        .as_ref()
}

fn blend_pixel(dst: &mut Rgba<u8>, src_r: u8, src_g: u8, src_b: u8, alpha: f32) {
    let a = alpha.clamp(0.0, 1.0);
    if a <= 0.001 {
        return;
    }
    let da = dst[3] as f32 / 255.0;
    let out_a = a + da * (1.0 - a);
    if out_a <= 0.001 {
        return;
    }
    dst[0] = ((src_r as f32 * a + dst[0] as f32 * da * (1.0 - a)) / out_a)
        .round()
        .clamp(0.0, 255.0) as u8;
    dst[1] = ((src_g as f32 * a + dst[1] as f32 * da * (1.0 - a)) / out_a)
        .round()
        .clamp(0.0, 255.0) as u8;
    dst[2] = ((src_b as f32 * a + dst[2] as f32 * da * (1.0 - a)) / out_a)
        .round()
        .clamp(0.0, 255.0) as u8;
    dst[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

pub fn measure_text(text: &str, px_size: f32) -> (u32, u32) {
    let Some(font) = load_system_font() else {
        let w = (text.chars().count() as f32 * px_size * 0.6).ceil().max(1.0) as u32;
        return (w, px_size.ceil().max(1.0) as u32);
    };
    let scale = PxScale::from(px_size.max(8.0));
    let scaled = font.as_scaled(scale);
    let mut max_w = 0.0f32;
    let lines: Vec<&str> = text.split('\n').collect();
    for line in &lines {
        let mut w = 0.0f32;
        let mut prev = None;
        for ch in line.chars() {
            let gid = font.glyph_id(ch);
            if let Some(p) = prev {
                w += scaled.kern(p, gid);
            }
            w += scaled.h_advance(gid);
            prev = Some(gid);
        }
        max_w = max_w.max(w);
    }
    let line_h = scaled.height().max(px_size);
    (
        max_w.ceil().max(1.0) as u32,
        (line_h * lines.len().max(1) as f32).ceil().max(1.0) as u32,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn draw_text_rgba(
    canvas: &mut RgbaImage,
    text: &str,
    x: i32,
    y: i32,
    px_size: f32,
    color: [u8; 4],
    shadow: bool,
    pill_bg: Option<[u8; 4]>,
) {
    if text.is_empty() {
        return;
    }
    let (tw, th) = measure_text(text, px_size);
    let cw = canvas.width() as i32;
    let ch_img = canvas.height() as i32;

    if let Some(bg) = pill_bg {
        let pad_x = (px_size * 0.35).round() as i32;
        let pad_y = (px_size * 0.22).round() as i32;
        let x0 = (x - pad_x).max(0);
        let y0 = (y - pad_y).max(0);
        let x1 = (x + tw as i32 + pad_x).min(cw);
        let y1 = (y + th as i32 + pad_y).min(ch_img);
        let bg_a = bg[3] as f32 / 255.0;
        for py in y0..y1 {
            for px in x0..x1 {
                blend_pixel(canvas.get_pixel_mut(px as u32, py as u32), bg[0], bg[1], bg[2], bg_a);
            }
        }
    }

    let Some(font) = load_system_font() else {
        // Minimal solid fallback box if no system font exists.
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + tw as i32).min(cw);
        let y1 = (y + th as i32).min(ch_img);
        let a = color[3] as f32 / 255.0;
        for py in y0..y1 {
            for px in x0..x1 {
                blend_pixel(canvas.get_pixel_mut(px as u32, py as u32), color[0], color[1], color[2], a);
            }
        }
        return;
    };

    let scale = PxScale::from(px_size.max(8.0));
    let scaled = font.as_scaled(scale);
    let ascent = scaled.ascent();
    let line_h = scaled.height().max(px_size);
    let base_a = color[3] as f32 / 255.0;

    let render_pass = |canvas: &mut RgbaImage, ox: i32, oy: i32, rgb: [u8; 3], a_mult: f32| {
        for (li, line) in text.split('\n').enumerate() {
            let mut cursor_x = ox as f32;
            let baseline_y = oy as f32 + ascent + li as f32 * line_h;
            let mut prev = None;
            for ch in line.chars() {
                let gid = font.glyph_id(ch);
                if let Some(p) = prev {
                    cursor_x += scaled.kern(p, gid);
                }
                let glyph = gid.with_scale_and_position(scale, ab_glyph::point(cursor_x, baseline_y));
                if let Some(outlined) = font.outline_glyph(glyph) {
                    let bounds = outlined.px_bounds();
                    outlined.draw(|gx, gy, cov| {
                        let px = bounds.min.x as i32 + gx as i32;
                        let py = bounds.min.y as i32 + gy as i32;
                        if px >= 0 && py >= 0 && px < cw && py < ch_img {
                            blend_pixel(
                                canvas.get_pixel_mut(px as u32, py as u32),
                                rgb[0],
                                rgb[1],
                                rgb[2],
                                cov * a_mult,
                            );
                        }
                    });
                }
                cursor_x += scaled.h_advance(gid);
                prev = Some(gid);
            }
        }
    };

    if shadow {
        let off = (px_size * 0.06).round().max(1.0) as i32;
        render_pass(canvas, x + off, y + off, [0, 0, 0], base_a * 0.55);
    }
    render_pass(canvas, x, y, [color[0], color[1], color[2]], base_a);
}

fn anchor_origin(iw: u32, ih: u32, ow: u32, oh: u32, pos: WatermarkPos, margin: i32) -> (i32, i32) {
    let iw_i = iw as i32;
    let ih_i = ih as i32;
    let ow_i = ow as i32;
    let oh_i = oh as i32;
    let x = match pos {
        WatermarkPos::TopLeft | WatermarkPos::CenterLeft | WatermarkPos::BottomLeft => margin,
        WatermarkPos::TopCenter | WatermarkPos::Center | WatermarkPos::BottomCenter | WatermarkPos::Tiled => {
            (iw_i - ow_i) / 2
        }
        WatermarkPos::TopRight | WatermarkPos::CenterRight | WatermarkPos::BottomRight => {
            iw_i - ow_i - margin
        }
    };
    let y = match pos {
        WatermarkPos::TopLeft | WatermarkPos::TopCenter | WatermarkPos::TopRight => margin,
        WatermarkPos::CenterLeft | WatermarkPos::Center | WatermarkPos::CenterRight | WatermarkPos::Tiled => {
            (ih_i - oh_i) / 2
        }
        WatermarkPos::BottomLeft | WatermarkPos::BottomCenter | WatermarkPos::BottomRight => {
            ih_i - oh_i - margin
        }
    };
    (x, y)
}

pub fn apply_watermark_img(
    img: &DynamicImage,
    mode: &WatermarkMode,
    opacity: f32,
    scale_pct: f32,
    pos: WatermarkPos,
    color: [u8; 3],
) -> Result<DynamicImage, String> {
    let mut canvas = img.to_rgba8();
    let (iw, ih) = canvas.dimensions();
    let op = opacity.clamp(0.05, 1.0);
    let margin = ((iw.min(ih) as f32) * 0.035).round().max(12.0) as i32;

    match mode {
        WatermarkMode::Text(txt) => {
            let clean = txt.trim();
            if clean.is_empty() {
                return Ok(DynamicImage::ImageRgba8(canvas));
            }
            let px_size = (iw.min(ih) as f32 * (scale_pct.clamp(2.0, 30.0) / 100.0)).max(14.0);
            let (tw, th) = measure_text(clean, px_size);
            let col = [color[0], color[1], color[2], (op * 255.0).round() as u8];
            if pos == WatermarkPos::Tiled {
                let step_x = (tw as i32 + margin * 3).max(80);
                let step_y = (th as i32 + margin * 3).max(60);
                let mut y = margin;
                while y < ih as i32 {
                    let mut x = margin;
                    while x < iw as i32 {
                        draw_text_rgba(&mut canvas, clean, x, y, px_size, col, true, None);
                        x += step_x;
                    }
                    y += step_y;
                }
            } else {
                let (x, y) = anchor_origin(iw, ih, tw, th, pos, margin);
                draw_text_rgba(&mut canvas, clean, x, y, px_size, col, true, None);
            }
        }
        WatermarkMode::Logo(logo_path) => {
            let logo = load_image_oriented(logo_path)?;
            let target_w = ((iw as f32) * (scale_pct.clamp(5.0, 60.0) / 100.0)).round().max(16.0) as u32;
            let resized = logo.resize(target_w, iw.max(ih), FilterType::Lanczos3);
            let mut lrgba = resized.to_rgba8();
            for px in lrgba.pixels_mut() {
                px[3] = (px[3] as f32 * op).round().clamp(0.0, 255.0) as u8;
            }
            let (lw, lh) = lrgba.dimensions();
            if pos == WatermarkPos::Tiled {
                let step_x = (lw as i32 + margin * 2).max(64);
                let step_y = (lh as i32 + margin * 2).max(64);
                let mut y = margin;
                while y < ih as i32 {
                    let mut x = margin;
                    while x < iw as i32 {
                        imageops::overlay(&mut canvas, &lrgba, x as i64, y as i64);
                        x += step_x;
                    }
                    y += step_y;
                }
            } else {
                let (x, y) = anchor_origin(iw, ih, lw, lh, pos, margin);
                imageops::overlay(&mut canvas, &lrgba, x as i64, y as i64);
            }
        }
    }
    Ok(DynamicImage::ImageRgba8(canvas))
}

#[allow(clippy::too_many_arguments)]
pub fn watermark_image(
    input: &Path,
    out_dir: &Path,
    mode: &WatermarkMode,
    opacity: f32,
    scale_pct: f32,
    pos: WatermarkPos,
    color: [u8; 3],
    out_ext: &str,
) -> Result<PathBuf, String> {
    let img = load_image_oriented(input)?;
    let out = apply_watermark_img(&img, mode, opacity, scale_pct, pos, color)?;
    let out_path = image_output_path(out_dir, &source_stem(input), "watermark", out_ext);
    save_image_hq(&out, &out_path, out_ext, 95)?;
    Ok(out_path)
}

#[allow(clippy::too_many_arguments)]
pub fn apply_add_text_img(
    img: &DynamicImage,
    text: &str,
    px_size: f32,
    color: [u8; 3],
    norm_x: f32,
    norm_y: f32,
    backdrop: bool,
) -> DynamicImage {
    let mut canvas = img.to_rgba8();
    let (tw, th) = measure_text(text, px_size);
    let x = (norm_x.clamp(0.0, 1.0) * (canvas.width().saturating_sub(tw) as f32)).round() as i32;
    let y = (norm_y.clamp(0.0, 1.0) * (canvas.height().saturating_sub(th) as f32)).round() as i32;
    let bg = backdrop.then_some([0, 0, 0, 165]);
    draw_text_rgba(
        &mut canvas,
        text,
        x,
        y,
        px_size,
        [color[0], color[1], color[2], 255],
        !backdrop,
        bg,
    );
    DynamicImage::ImageRgba8(canvas)
}

#[allow(clippy::too_many_arguments)]
pub fn add_text_to_image(
    input: &Path,
    out_dir: &Path,
    text: &str,
    px_size: f32,
    color: [u8; 3],
    norm_x: f32,
    norm_y: f32,
    backdrop: bool,
    out_ext: &str,
) -> Result<PathBuf, String> {
    let img = load_image_oriented(input)?;
    let out = apply_add_text_img(&img, text, px_size, color, norm_x, norm_y, backdrop);
    let out_path = image_output_path(out_dir, &source_stem(input), "text", out_ext);
    save_image_hq(&out, &out_path, out_ext, 95)?;
    Ok(out_path)
}

fn format_date_from_exif_or_mtime(path: &Path, style: DateStampStyle) -> String {
    let raw = read_exif_datetime(path);
    if let Some(exif_dt) = raw {
        // Common EXIF format: "2026-12-28 14:30:00" or "2026:12:28 14:30:00"
        let norm = exif_dt.replace(':', "-");
        let digits: Vec<&str> = norm.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).collect();
        if digits.len() >= 3 {
            let y = digits[0];
            let m = digits[1];
            let d = digits[2];
            if style == DateStampStyle::Film90s {
                let yy = if y.len() >= 4 { &y[2..4] } else { y };
                return format!("'{} {} {}", yy, m, d);
            }
            if digits.len() >= 5 {
                return format!("{}-{}-{} {}:{}", y, m, d, digits[3], digits[4]);
            }
            return format!("{}-{}-{}", y, m, d);
        }
    }
    // Fallback to file modified timestamp in UTC-ish YYYY-MM-DD using civil conversion.
    let secs = fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if m <= 2 { y + 1 } else { y };
    if style == DateStampStyle::Film90s {
        format!("'{:02} {:02} {:02}", yr.rem_euclid(100), m, d)
    } else {
        format!("{:04}-{:02}-{:02}", yr, m, d)
    }
}

pub fn apply_date_stamp_img(
    img: &DynamicImage,
    input_path: Option<&Path>,
    custom_text: Option<&str>,
    style: DateStampStyle,
    pos: WatermarkPos,
) -> DynamicImage {
    let mut canvas = img.to_rgba8();
    let (iw, ih) = canvas.dimensions();
    let stamp = custom_text
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            input_path
                .map(|p| format_date_from_exif_or_mtime(p, style))
                .unwrap_or_else(|| {
                    if style == DateStampStyle::Film90s {
                        "'26 12 28".into()
                    } else {
                        "2026-12-28".into()
                    }
                })
        });
    let px_size = (iw.min(ih) as f32 * 0.045).clamp(16.0, 72.0);
    let margin = ((iw.min(ih) as f32) * 0.04).round().max(14.0) as i32;
    let (tw, th) = measure_text(&stamp, px_size);
    let (x, y) = anchor_origin(iw, ih, tw, th, pos, margin);

    match style {
        DateStampStyle::Film90s => {
            draw_text_rgba(&mut canvas, &stamp, x + 1, y + 1, px_size, [255, 80, 10, 110], false, None);
            draw_text_rgba(&mut canvas, &stamp, x - 1, y - 1, px_size, [255, 80, 10, 90], false, None);
            draw_text_rgba(&mut canvas, &stamp, x, y, px_size, [255, 162, 58, 245], false, None);
        }
        DateStampStyle::CleanMinimal => {
            draw_text_rgba(
                &mut canvas,
                &stamp,
                x,
                y,
                px_size * 0.85,
                [245, 245, 248, 245],
                false,
                Some([12, 12, 15, 165]),
            );
        }
    }
    DynamicImage::ImageRgba8(canvas)
}

pub fn add_date_stamp(
    input: &Path,
    out_dir: &Path,
    custom_text: Option<&str>,
    style: DateStampStyle,
    pos: WatermarkPos,
    out_ext: &str,
) -> Result<PathBuf, String> {
    let img = load_image_oriented(input)?;
    let out = apply_date_stamp_img(&img, Some(input), custom_text, style, pos);
    let out_path = image_output_path(out_dir, &source_stem(input), "dated", out_ext);
    save_image_hq(&out, &out_path, out_ext, 95)?;
    Ok(out_path)
}

pub fn apply_contrast_duotone_img(
    img: &DynamicImage,
    brightness: f32,
    contrast: f32,
    saturation: f32,
    duotone: Option<([u8; 3], [u8; 3])>,
) -> DynamicImage {
    let mut rgba = img.to_rgba8();
    let b = brightness.clamp(-1.0, 1.0) * 255.0;
    let c = (1.0 + contrast.clamp(-0.9, 1.5)).max(0.05);
    let s = (1.0 + saturation.clamp(-1.0, 1.5)).max(0.0);

    for px in rgba.pixels_mut() {
        let mut r = ((px[0] as f32 - 128.0) * c + 128.0 + b).clamp(0.0, 255.0);
        let mut g = ((px[1] as f32 - 128.0) * c + 128.0 + b).clamp(0.0, 255.0);
        let mut bl = ((px[2] as f32 - 128.0) * c + 128.0 + b).clamp(0.0, 255.0);

        let luma = 0.2126 * r + 0.7152 * g + 0.0722 * bl;
        if (s - 1.0).abs() > 0.001 {
            r = (luma + (r - luma) * s).clamp(0.0, 255.0);
            g = (luma + (g - luma) * s).clamp(0.0, 255.0);
            bl = (luma + (bl - luma) * s).clamp(0.0, 255.0);
        }

        if let Some((dark_c, light_c)) = duotone {
            let t = (0.2126 * r + 0.7152 * g + 0.0722 * bl) / 255.0;
            r = dark_c[0] as f32 * (1.0 - t) + light_c[0] as f32 * t;
            g = dark_c[1] as f32 * (1.0 - t) + light_c[1] as f32 * t;
            bl = dark_c[2] as f32 * (1.0 - t) + light_c[2] as f32 * t;
        }

        px[0] = r.round().clamp(0.0, 255.0) as u8;
        px[1] = g.round().clamp(0.0, 255.0) as u8;
        px[2] = bl.round().clamp(0.0, 255.0) as u8;
    }
    DynamicImage::ImageRgba8(rgba)
}

pub fn adjust_contrast_duotone(
    input: &Path,
    out_dir: &Path,
    brightness: f32,
    contrast: f32,
    saturation: f32,
    duotone: Option<([u8; 3], [u8; 3])>,
    out_ext: &str,
) -> Result<PathBuf, String> {
    let img = load_image_oriented(input)?;
    let out = apply_contrast_duotone_img(&img, brightness, contrast, saturation, duotone);
    let out_path = image_output_path(out_dir, &source_stem(input), "tuned", out_ext);
    save_image_hq(&out, &out_path, out_ext, 95)?;
    Ok(out_path)
}

pub fn apply_redactions_img(img: &DynamicImage, boxes: &[RedactBox]) -> DynamicImage {
    let mut canvas = img.to_rgba8();
    let iw = canvas.width();
    let ih = canvas.height();
    for b in boxes {
        let x0 = (b.x.clamp(0.0, 1.0) * iw as f32).floor() as u32;
        let y0 = (b.y.clamp(0.0, 1.0) * ih as f32).floor() as u32;
        let x1 = ((b.x + b.w).clamp(0.0, 1.0) * iw as f32).ceil() as u32;
        let y1 = ((b.y + b.h).clamp(0.0, 1.0) * ih as f32).ceil() as u32;
        let rw = x1.saturating_sub(x0).min(iw.saturating_sub(x0));
        let rh = y1.saturating_sub(y0).min(ih.saturating_sub(y0));
        if rw == 0 || rh == 0 {
            continue;
        }
        match b.kind {
            RedactKind::BlackBox => {
                for py in y0..(y0 + rh) {
                    for px in x0..(x0 + rw) {
                        canvas.put_pixel(px, py, Rgba([0, 0, 0, 255]));
                    }
                }
            }
            RedactKind::Pixelate => {
                let block = b.strength.clamp(4, 64);
                let mut by = y0;
                while by < y0 + rh {
                    let mut bx = x0;
                    let bh = block.min(y0 + rh - by);
                    while bx < x0 + rw {
                        let bw = block.min(x0 + rw - bx);
                        let mut sum = [0u64; 4];
                        let cnt = (bw as u64) * (bh as u64);
                        for py in by..(by + bh) {
                            for px in bx..(bx + bw) {
                                let p = canvas.get_pixel(px, py).0;
                                for c in 0..4 {
                                    sum[c] += p[c] as u64;
                                }
                            }
                        }
                        let avg = Rgba([
                            (sum[0] / cnt) as u8,
                            (sum[1] / cnt) as u8,
                            (sum[2] / cnt) as u8,
                            (sum[3] / cnt) as u8,
                        ]);
                        for py in by..(by + bh) {
                            for px in bx..(bx + bw) {
                                canvas.put_pixel(px, py, avg);
                            }
                        }
                        bx += bw;
                    }
                    by += bh;
                }
            }
            RedactKind::Blur => {
                let region = imageops::crop_imm(&canvas, x0, y0, rw, rh).to_image();
                let sigma = (b.strength as f32).clamp(2.0, 40.0);
                let blurred = imageops::blur(&region, sigma);
                imageops::overlay(&mut canvas, &blurred, x0 as i64, y0 as i64);
            }
        }
    }
    DynamicImage::ImageRgba8(canvas)
}

pub fn apply_redactions(
    input: &Path,
    out_dir: &Path,
    boxes: &[RedactBox],
    out_ext: &str,
) -> Result<PathBuf, String> {
    let img = load_image_oriented(input)?;
    let out = apply_redactions_img(&img, boxes);
    let out_path = image_output_path(out_dir, &source_stem(input), "redacted", out_ext);
    save_image_hq(&out, &out_path, out_ext, 95)?;
    Ok(out_path)
}

pub fn apply_beautify_img(
    img: &DynamicImage,
    padding: u32,
    radius: u32,
    shadow: bool,
    window_dots: bool,
    bg: BeautifyBg,
) -> DynamicImage {
    let shot = img.to_rgba8();
    let (sw, sh) = shot.dimensions();
    let pad = padding.clamp(12, 240);
    let bar_h = if window_dots { 34u32 } else { 0u32 };
    let card_w = sw;
    let card_h = sh + bar_h;
    let cw = card_w + pad * 2;
    let ch = card_h + pad * 2;
    let (c0, c1) = bg.stops();

    let mut canvas = RgbaImage::new(cw, ch);
    for (x, y, px) in canvas.enumerate_pixels_mut() {
        let t = ((x as f32 / cw.max(1) as f32) * 0.65 + (y as f32 / ch.max(1) as f32) * 0.35)
            .clamp(0.0, 1.0);
        px[0] = (c0[0] as f32 * (1.0 - t) + c1[0] as f32 * t).round() as u8;
        px[1] = (c0[1] as f32 * (1.0 - t) + c1[1] as f32 * t).round() as u8;
        px[2] = (c0[2] as f32 * (1.0 - t) + c1[2] as f32 * t).round() as u8;
        px[3] = 255;
    }

    let rad = radius.min(card_w.min(card_h) / 2) as f32;
    let is_inside_rounded = |x: f32, y: f32, w: f32, h: f32, r: f32| -> f32 {
        if r <= 0.5 {
            return if x >= 0.0 && y >= 0.0 && x < w && y < h { 1.0 } else { 0.0 };
        }
        let cx = if x < r {
            r
        } else if x > w - r {
            w - r
        } else {
            x
        };
        let cy = if y < r {
            r
        } else if y > h - r {
            h - r
        } else {
            y
        };
        let dist = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
        if (cx == x && cy == y) || dist <= r - 0.7 {
            1.0
        } else if dist >= r + 0.7 {
            0.0
        } else {
            ((r + 0.7) - dist) / 1.4
        }
    };

    if shadow {
        let off_y = (pad as f32 * 0.25).round().max(6.0) as i32;
        let spread = (pad as f32 * 0.45).round().max(12.0);
        let sx0 = (pad as i32 - spread as i32).max(0) as u32;
        let sy0 = (pad as i32 + off_y - spread as i32).max(0) as u32;
        let sx1 = (pad + card_w + spread as u32).min(cw);
        let sy1 = ((pad + card_h) as i32 + off_y + spread as i32).clamp(0, ch as i32) as u32;
        for py in sy0..sy1 {
            for px in sx0..sx1 {
                let lx = (px as f32 - pad as f32).clamp(0.0, card_w as f32);
                let ly = (py as f32 - (pad as i32 + off_y) as f32).clamp(0.0, card_h as f32);
                let dx = (px as f32 - pad as f32 - lx).abs();
                let dy = (py as f32 - (pad as i32 + off_y) as f32 - ly).abs();
                let dist = (dx * dx + dy * dy).sqrt();
                if dist < spread {
                    let t = 1.0 - dist / spread;
                    blend_pixel(canvas.get_pixel_mut(px, py), 0, 0, 0, t * t * 0.42);
                }
            }
        }
    }

    // Build rounded card (optional macOS-style window header + screenshot).
    for y in 0..card_h {
        for x in 0..card_w {
            let cov = is_inside_rounded(x as f32 + 0.5, y as f32 + 0.5, card_w as f32, card_h as f32, rad);
            if cov <= 0.001 {
                continue;
            }
            let src_px = if window_dots && y < bar_h {
                Rgba([30, 30, 34, 255])
            } else {
                *shot.get_pixel(x, y - bar_h)
            };
            blend_pixel(
                canvas.get_pixel_mut(pad + x, pad + y),
                src_px[0],
                src_px[1],
                src_px[2],
                cov * (src_px[3] as f32 / 255.0),
            );
        }
    }

    if window_dots {
        let dot_colors = [[255, 95, 86], [255, 189, 46], [39, 201, 63]];
        let cy = (pad + bar_h / 2) as f32;
        for (i, col) in dot_colors.iter().enumerate() {
            let cx = (pad + 18 + i as u32 * 20) as f32;
            for py in (cy as u32 - 7)..=(cy as u32 + 7) {
                for px in (cx as u32 - 7)..=(cx as u32 + 7) {
                    if px < cw && py < ch {
                        let d = ((px as f32 + 0.5 - cx).powi(2) + (py as f32 + 0.5 - cy).powi(2)).sqrt();
                        if d < 6.0 {
                            let cov = (6.0 - d).clamp(0.0, 1.0);
                            blend_pixel(canvas.get_pixel_mut(px, py), col[0], col[1], col[2], cov);
                        }
                    }
                }
            }
        }
    }

    DynamicImage::ImageRgba8(canvas)
}

#[allow(clippy::too_many_arguments)]
pub fn beautify_screenshot(
    input: &Path,
    out_dir: &Path,
    padding: u32,
    radius: u32,
    shadow: bool,
    window_dots: bool,
    bg: BeautifyBg,
    out_ext: &str,
) -> Result<PathBuf, String> {
    let img = load_image_oriented(input)?;
    let out = apply_beautify_img(&img, padding, radius, shadow, window_dots, bg);
    let out_path = image_output_path(out_dir, &source_stem(input), "framed", out_ext);
    save_image_hq(&out, &out_path, out_ext, 95)?;
    Ok(out_path)
}

pub fn apply_pixel_art_img(img: &DynamicImage, block_size: u32, palette_colors: usize) -> (RgbaImage, u32, u32) {
    let block = block_size.clamp(2, 48);
    let small_w = (img.width() / block).max(1);
    let small_h = (img.height() / block).max(1);
    let mut small = img
        .resize_exact(small_w, small_h, FilterType::Triangle)
        .to_rgba8();
    let colors = palette_colors.clamp(2, 64);
    let nq = NeuQuant::new(10, colors, small.as_raw());
    for px in small.pixels_mut() {
        if px[3] > 20 {
            nq.map_pixel(&mut px.0);
        }
    }
    (small, small_w, small_h)
}

pub fn image_to_pixel_art(
    input: &Path,
    out_dir: &Path,
    block_size: u32,
    palette_colors: usize,
    export_svg: bool,
) -> Result<PathBuf, String> {
    let img = load_image_oriented(input)?;
    let block = block_size.clamp(2, 48);
    let (small, sw, sh) = apply_pixel_art_img(&img, block, palette_colors);
    if export_svg {
        let mut svg = format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {} {}\" width=\"{}\" height=\"{}\" shape-rendering=\"crispEdges\">",
            sw,
            sh,
            sw * block,
            sh * block
        );
        for (x, y, px) in small.enumerate_pixels() {
            if px[3] < 10 {
                continue;
            }
            svg.push_str(&format!(
                "<rect x=\"{}\" y=\"{}\" width=\"1\" height=\"1\" fill=\"#{:02x}{:02x}{:02x}\"/>",
                x, y, px[0], px[1], px[2]
            ));
        }
        svg.push_str("</svg>");
        let out_path = image_output_path(out_dir, &source_stem(input), "pixel", "svg");
        fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
        fs::write(&out_path, svg).map_err(|e| e.to_string())?;
        Ok(out_path)
    } else {
        let up = DynamicImage::ImageRgba8(small).resize_exact(
            sw * block,
            sh * block,
            FilterType::Nearest,
        );
        let out_path = image_output_path(out_dir, &source_stem(input), "pixel", "png");
        save_image_format(&up, &out_path, "png", 100)?;
        Ok(out_path)
    }
}
