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
    LogoImage(std::sync::Arc<DynamicImage>),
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
            let mut candidates = Vec::new();
            if let Some(windir) = std::env::var_os("WINDIR") {
                let fonts = PathBuf::from(windir).join("Fonts");
                for name in ["segoeuib.ttf", "segoeui.ttf", "arialbd.ttf", "arial.ttf", "consolab.ttf"] {
                    candidates.push(fonts.join(name));
                }
            }
            for p in [
                r"C:\Windows\Fonts\segoeuib.ttf",
                r"C:\Windows\Fonts\segoeui.ttf",
                r"C:\Windows\Fonts\arialbd.ttf",
                r"C:\Windows\Fonts\arial.ttf",
                r"C:\Windows\Fonts\consolab.ttf",
                "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
            ] {
                candidates.push(PathBuf::from(p));
            }
            for p in candidates {
                if let Ok(bytes) = fs::read(&p) {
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

/// Composes decomposed Vietnamese NFD vowel + shape/tone marks into NFC codepoints.
pub fn normalize_vietnamese_nfc(s: &str) -> String {
    fn compose_shape(base: char, mark: char) -> Option<char> {
        match (base, mark) {
            ('a', '\u{0302}') => Some('â'),
            ('A', '\u{0302}') => Some('Â'),
            ('a', '\u{0306}') => Some('ă'),
            ('A', '\u{0306}') => Some('Ă'),
            ('e', '\u{0302}') => Some('ê'),
            ('E', '\u{0302}') => Some('Ê'),
            ('o', '\u{0302}') => Some('ô'),
            ('O', '\u{0302}') => Some('Ô'),
            ('o', '\u{031B}') => Some('ơ'),
            ('O', '\u{031B}') => Some('Ơ'),
            ('u', '\u{031B}') => Some('ư'),
            ('U', '\u{031B}') => Some('Ư'),
            _ => None,
        }
    }

    fn compose_tone(base: char, mark: char) -> Option<char> {
        // Order: grave (0300), acute (0301), hook above (0309), tilde (0303), dot below (0323)
        let idx = match mark {
            '\u{0300}' => 0,
            '\u{0301}' => 1,
            '\u{0309}' => 2,
            '\u{0303}' => 3,
            '\u{0323}' => 4,
            _ => return None,
        };
        let row: [char; 5] = match base {
            'a' => ['à', 'á', 'ả', 'ã', 'ạ'],
            'A' => ['À', 'Á', 'Ả', 'Ã', 'Ạ'],
            'ă' => ['ằ', 'ắ', 'ẳ', 'ẵ', 'ặ'],
            'Ă' => ['Ằ', 'Ắ', 'Ẳ', 'Ẵ', 'Ặ'],
            'â' => ['ầ', 'ấ', 'ẩ', 'ẫ', 'ậ'],
            'Â' => ['Ầ', 'Ấ', 'Ẩ', 'Ẫ', 'Ậ'],
            'e' => ['è', 'é', 'ẻ', 'ẽ', 'ẹ'],
            'E' => ['È', 'É', 'Ẻ', 'Ẽ', 'Ẹ'],
            'ê' => ['ề', 'ế', 'ể', 'ễ', 'ệ'],
            'Ê' => ['Ề', 'Ế', 'Ể', 'Ễ', 'Ệ'],
            'i' => ['ì', 'í', 'ỉ', 'ĩ', 'ị'],
            'I' => ['Ì', 'Í', 'Ỉ', 'Ĩ', 'Ị'],
            'o' => ['ò', 'ó', 'ỏ', 'õ', 'ọ'],
            'O' => ['Ò', 'Ó', 'Ỏ', 'Õ', 'Ọ'],
            'ô' => ['ồ', 'ố', 'ổ', 'ỗ', 'ộ'],
            'Ô' => ['Ồ', 'Ố', 'Ổ', 'Ỗ', 'Ộ'],
            'ơ' => ['ờ', 'ớ', 'ở', 'ỡ', 'ợ'],
            'Ơ' => ['Ờ', 'Ớ', 'Ở', 'Ỡ', 'Ợ'],
            'u' => ['ù', 'ú', 'ủ', 'ũ', 'ụ'],
            'U' => ['Ù', 'Ú', 'Ủ', 'Ũ', 'Ụ'],
            'ư' => ['ừ', 'ứ', 'ử', 'ữ', 'ự'],
            'Ư' => ['Ừ', 'Ứ', 'Ử', 'Ữ', 'Ự'],
            'y' => ['ỳ', 'ý', 'ỷ', 'ỹ', 'ỵ'],
            'Y' => ['Ỳ', 'Ý', 'Ỷ', 'Ỹ', 'Ỵ'],
            _ => return None,
        };
        Some(row[idx])
    }

    fn is_vn_mark(c: char) -> bool {
        matches!(
            c,
            '\u{0300}'
                | '\u{0301}'
                | '\u{0302}'
                | '\u{0303}'
                | '\u{0306}'
                | '\u{0309}'
                | '\u{031B}'
                | '\u{0323}'
        )
    }

    fn decompose_toned(ch: char) -> Option<(char, char)> {
        let map: [(char, char, char); 60] = [
            ('à', 'a', '\u{0300}'), ('á', 'a', '\u{0301}'), ('ả', 'a', '\u{0309}'), ('ã', 'a', '\u{0303}'), ('ạ', 'a', '\u{0323}'),
            ('À', 'A', '\u{0300}'), ('Á', 'A', '\u{0301}'), ('Ả', 'A', '\u{0309}'), ('Ã', 'A', '\u{0303}'), ('Ạ', 'A', '\u{0323}'),
            ('è', 'e', '\u{0300}'), ('é', 'e', '\u{0301}'), ('ẻ', 'e', '\u{0309}'), ('ẽ', 'e', '\u{0303}'), ('ẹ', 'e', '\u{0323}'),
            ('È', 'E', '\u{0300}'), ('É', 'E', '\u{0301}'), ('Ẻ', 'E', '\u{0309}'), ('Ẽ', 'E', '\u{0303}'), ('Ẹ', 'E', '\u{0323}'),
            ('ì', 'i', '\u{0300}'), ('í', 'i', '\u{0301}'), ('ỉ', 'i', '\u{0309}'), ('ĩ', 'i', '\u{0303}'), ('ị', 'i', '\u{0323}'),
            ('Ì', 'I', '\u{0300}'), ('Í', 'I', '\u{0301}'), ('Ỉ', 'I', '\u{0309}'), ('Ĩ', 'I', '\u{0303}'), ('Ị', 'I', '\u{0323}'),
            ('ò', 'o', '\u{0300}'), ('ó', 'o', '\u{0301}'), ('ỏ', 'o', '\u{0309}'), ('õ', 'o', '\u{0303}'), ('ọ', 'o', '\u{0323}'),
            ('Ò', 'O', '\u{0300}'), ('Ó', 'O', '\u{0301}'), ('Ỏ', 'O', '\u{0309}'), ('Õ', 'O', '\u{0303}'), ('Ọ', 'O', '\u{0323}'),
            ('ù', 'u', '\u{0300}'), ('ú', 'u', '\u{0301}'), ('ủ', 'u', '\u{0309}'), ('ũ', 'u', '\u{0303}'), ('ụ', 'u', '\u{0323}'),
            ('Ù', 'U', '\u{0300}'), ('Ú', 'U', '\u{0301}'), ('Ủ', 'U', '\u{0309}'), ('Ũ', 'U', '\u{0303}'), ('Ụ', 'U', '\u{0323}'),
            ('ỳ', 'y', '\u{0300}'), ('ý', 'y', '\u{0301}'), ('ỷ', 'y', '\u{0309}'), ('ỹ', 'y', '\u{0303}'), ('ỵ', 'y', '\u{0323}'),
            ('Ỳ', 'Y', '\u{0300}'), ('Ý', 'Y', '\u{0301}'), ('Ỷ', 'Y', '\u{0309}'), ('Ỹ', 'Y', '\u{0303}'), ('Ỵ', 'Y', '\u{0323}'),
        ];
        map.iter().find(|(c, _, _)| *c == ch).map(|&(_, b, t)| (b, t))
    }

    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let mut cur = chars[i];
        i += 1;
        let mut shapes = Vec::new();
        let mut tones = Vec::new();
        while i < chars.len() && is_vn_mark(chars[i]) {
            let m = chars[i];
            if matches!(m, '\u{0302}' | '\u{0306}' | '\u{031B}') {
                shapes.push(m);
            } else {
                tones.push(m);
            }
            i += 1;
        }
        // Handle precomposed toned vowel followed by combining shape (e.g. `á\u{0302}` -> `ấ`).
        if !shapes.is_empty() {
            if let Some((base, tone)) = decompose_toned(cur) {
                cur = base;
                tones.insert(0, tone);
            }
        }
        let mut leftover = Vec::new();
        for m in shapes {
            if let Some(c) = compose_shape(cur, m) {
                cur = c;
            } else {
                leftover.push(m);
            }
        }
        for m in tones {
            if let Some(c) = compose_tone(cur, m) {
                cur = c;
            } else {
                leftover.push(m);
            }
        }
        out.push(cur);
        for m in leftover {
            out.push(m);
        }
    }
    out
}

pub fn measure_text(text: &str, px_size: f32) -> (u32, u32) {
    let text = normalize_vietnamese_nfc(text);
    let top_pad = (px_size * 0.28).ceil();
    let Some(font) = load_system_font() else {
        let w = (text.chars().count() as f32 * px_size * 0.6).ceil().max(1.0) as u32;
        return (w, (px_size + top_pad).ceil().max(1.0) as u32);
    };
    let scale = PxScale::from(px_size.max(4.0));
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
        (top_pad + line_h * lines.len().max(1) as f32).ceil().max(1.0) as u32,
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
    let text = normalize_vietnamese_nfc(text);
    let top_pad = (px_size * 0.28).ceil();
    let (tw, th) = measure_text(&text, px_size);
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

    let scale = PxScale::from(px_size.max(4.0));
    let scaled = font.as_scaled(scale);
    let ascent = scaled.ascent();
    let line_h = scaled.height().max(px_size);
    let base_a = color[3] as f32 / 255.0;

    let render_pass = |canvas: &mut RgbaImage, ox: i32, oy: i32, rgb: [u8; 3], a_mult: f32| {
        for (li, line) in text.split('\n').enumerate() {
            let mut cursor_x = ox as f32;
            let baseline_y = oy as f32 + top_pad + ascent + li as f32 * line_h;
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
            stamp_logo(&mut canvas, &logo, iw, ih, opacity, scale_pct, pos, margin);
        }
        WatermarkMode::LogoImage(logo) => {
            stamp_logo(&mut canvas, logo, iw, ih, opacity, scale_pct, pos, margin);
        }
    }
    Ok(DynamicImage::ImageRgba8(canvas))
}

#[allow(clippy::too_many_arguments)]
fn stamp_logo(
    canvas: &mut RgbaImage,
    logo: &DynamicImage,
    iw: u32,
    ih: u32,
    opacity: f32,
    scale_pct: f32,
    pos: WatermarkPos,
    margin: i32,
) {
    let op = opacity.clamp(0.05, 1.0);
    let target_w = ((iw as f32) * (scale_pct.clamp(5.0, 60.0) / 100.0))
        .round()
        .max(16.0) as u32;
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
                imageops::overlay(canvas, &lrgba, x as i64, y as i64);
                x += step_x;
            }
            y += step_y;
        }
    } else {
        let (x, y) = anchor_origin(iw, ih, lw, lh, pos, margin);
        imageops::overlay(canvas, &lrgba, x as i64, y as i64);
    }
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
    // Fallback to file modified timestamp in local time on Windows, UTC elsewhere.
    let secs = fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    #[cfg(windows)]
    {
        #[repr(C)]
        struct FileTime {
            low: u32,
            high: u32,
        }
        #[repr(C)]
        struct SystemTime {
            year: u16,
            month: u16,
            day_of_week: u16,
            day: u16,
            hour: u16,
            minute: u16,
            second: u16,
            milliseconds: u16,
        }
        extern "system" {
            fn FileTimeToLocalFileTime(src: *const FileTime, dst: *mut FileTime) -> i32;
            fn FileTimeToSystemTime(ft: *const FileTime, st: *mut SystemTime) -> i32;
        }
        let ticks = (secs.saturating_add(11_644_473_600)).saturating_mul(10_000_000);
        let ft = FileTime {
            low: ticks as u32,
            high: (ticks >> 32) as u32,
        };
        let mut local_ft = FileTime { low: 0, high: 0 };
        let mut st = SystemTime {
            year: 0,
            month: 0,
            day_of_week: 0,
            day: 0,
            hour: 0,
            minute: 0,
            second: 0,
            milliseconds: 0,
        };
        unsafe {
            if FileTimeToLocalFileTime(&ft, &mut local_ft) != 0
                && FileTimeToSystemTime(&local_ft, &mut st) != 0
            {
                return if style == DateStampStyle::Film90s {
                    format!("'{:02} {:02} {:02}", st.year % 100, st.month, st.day)
                } else {
                    format!("{:04}-{:02}-{:02}", st.year, st.month, st.day)
                };
            }
        }
    }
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
    let base_px = (iw.min(ih) as f32 * 0.042).clamp(16.0, 220.0);
    let px_size = if style == DateStampStyle::CleanMinimal {
        base_px * 0.85
    } else {
        base_px
    };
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
                px_size,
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
                // Scale strength against preview baseline so 4K redactions match what the user saw.
                let scale = (iw.max(ih) as f32 / 760.0).max(1.0);
                let block = ((b.strength as f32 * scale).round() as u32).clamp(4, 256);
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
                let scale = (iw.max(ih) as f32 / 760.0).max(1.0);
                let region = imageops::crop_imm(&canvas, x0, y0, rw, rh).to_image();
                let sigma = (b.strength as f32 * scale).clamp(2.0, 120.0);
                let blurred = imageops::fast_blur(&region, sigma);
                imageops::replace(&mut canvas, &blurred, x0 as i64, y0 as i64);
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

pub fn apply_beautify_img_scaled(
    img: &DynamicImage,
    padding: u32,
    radius: u32,
    shadow: bool,
    window_dots: bool,
    bg: BeautifyBg,
    ui_scale: f32,
) -> DynamicImage {
    let shot = img.to_rgba8();
    let (sw, sh) = shot.dimensions();
    let s = ui_scale.clamp(0.15, 2.0);
    let pad = padding.clamp(4, 240);
    let bar_h = if window_dots {
        ((34.0 * s).round() as u32).max(10)
    } else {
        0u32
    };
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
        let off_y = (pad as f32 * 0.22).round().max(2.0) as i32;
        let spread = (pad as f32 * 0.45).round().clamp(4.0, pad as f32);
        let sx0 = (pad as i32 - spread as i32).max(0) as u32;
        let sy0 = (pad as i32 + off_y - spread as i32).max(0) as u32;
        let sx1 = (pad + card_w + spread as u32).min(cw);
        let sy1 = ((pad + card_h) as i32 + off_y + spread as i32).clamp(0, ch as i32) as u32;
        for py in sy0..sy1 {
            for px in sx0..sx1 {
                // Skip pixels inside the rounded card so transparent screenshots aren't darkened.
                let inside = is_inside_rounded(
                    (px as i32 - pad as i32) as f32 + 0.5,
                    (py as i32 - pad as i32) as f32 + 0.5,
                    card_w as f32,
                    card_h as f32,
                    rad,
                );
                if inside >= 0.999 {
                    continue;
                }
                let lx = (px as f32 - pad as f32).clamp(0.0, card_w as f32);
                let ly = (py as f32 - (pad as i32 + off_y) as f32).clamp(0.0, card_h as f32);
                let dx = (px as f32 - pad as f32 - lx).abs();
                let dy = (py as f32 - (pad as i32 + off_y) as f32 - ly).abs();
                let dist = (dx * dx + dy * dy).sqrt();
                if dist < spread {
                    let t = 1.0 - dist / spread;
                    blend_pixel(canvas.get_pixel_mut(px, py), 0, 0, 0, t * t * 0.42 * (1.0 - inside));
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
        let dot_r = (6.0 * s).max(2.0);
        let step_x = (20.0 * s).max(6.0);
        let start_x = (18.0 * s).max(6.0);
        let box_r = dot_r.ceil() as i32 + 1;
        for (i, col) in dot_colors.iter().enumerate() {
            let cx = pad as f32 + start_x + i as f32 * step_x;
            let py0 = (cy.floor() as i32 - box_r).max(0) as u32;
            let py1 = (cy.ceil() as i32 + box_r).min(ch as i32 - 1) as u32;
            let px0 = (cx.floor() as i32 - box_r).max(0) as u32;
            let px1 = (cx.ceil() as i32 + box_r).min(cw as i32 - 1) as u32;
            for py in py0..=py1 {
                for px in px0..=px1 {
                    let d = ((px as f32 + 0.5 - cx).powi(2) + (py as f32 + 0.5 - cy).powi(2)).sqrt();
                    if d < dot_r {
                        let card_cov = is_inside_rounded(
                            (px as i32 - pad as i32) as f32 + 0.5,
                            (py as i32 - pad as i32) as f32 + 0.5,
                            card_w as f32,
                            card_h as f32,
                            rad,
                        );
                        let cov = (dot_r - d).clamp(0.0, 1.0) * card_cov;
                        if cov > 0.001 {
                            blend_pixel(canvas.get_pixel_mut(px, py), col[0], col[1], col[2], cov);
                        }
                    }
                }
            }
        }
    }

    DynamicImage::ImageRgba8(canvas)
}

pub fn apply_beautify_img(
    img: &DynamicImage,
    padding: u32,
    radius: u32,
    shadow: bool,
    window_dots: bool,
    bg: BeautifyBg,
) -> DynamicImage {
    apply_beautify_img_scaled(img, padding, radius, shadow, window_dots, bg, 1.0)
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
    let mut opaque_samples = Vec::new();
    for px in small.pixels() {
        if px[3] >= 128 {
            opaque_samples.extend_from_slice(&[px[0], px[1], px[2], 255]);
        }
    }
    if !opaque_samples.is_empty() {
        let opaque_count = opaque_samples.len() / 4;
        if opaque_count <= colors {
            for px in small.pixels_mut() {
                if px[3] < 128 {
                    px.0 = [0, 0, 0, 0];
                }
            }
        } else {
            let sample_fac = (opaque_count / 256).clamp(1, 10) as i32;
            let nq = NeuQuant::new(sample_fac, colors, &opaque_samples);
            for px in small.pixels_mut() {
                if px[3] < 128 {
                    px.0 = [0, 0, 0, 0];
                } else {
                    let a = px[3];
                    let mut rgb_px = [px[0], px[1], px[2], 255];
                    nq.map_pixel(&mut rgb_px);
                    px.0 = [rgb_px[0], rgb_px[1], rgb_px[2], a];
                }
            }
        }
    } else {
        for px in small.pixels_mut() {
            px.0 = [0, 0, 0, 0];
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
            if px[3] < 255 {
                svg.push_str(&format!(
                    "<rect x=\"{}\" y=\"{}\" width=\"1\" height=\"1\" fill=\"#{:02x}{:02x}{:02x}\" fill-opacity=\"{:.2}\"/>",
                    x,
                    y,
                    px[0],
                    px[1],
                    px[2],
                    px[3] as f32 / 255.0
                ));
            } else {
                svg.push_str(&format!(
                    "<rect x=\"{}\" y=\"{}\" width=\"1\" height=\"1\" fill=\"#{:02x}{:02x}{:02x}\"/>",
                    x, y, px[0], px[1], px[2]
                ));
            }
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
