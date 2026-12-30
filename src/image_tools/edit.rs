use super::optimize::read_exif_datetime;
use super::{
    blur_premultiplied_rgba, image_output_path, load_image_oriented, resize_premultiplied,
    save_image_format, save_image_hq, source_stem,
};
use ab_glyph::{Font, FontVec, PxScale, ScaleFont};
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
                for name in [
                    "segoeuib.ttf",
                    "segoeui.ttf",
                    "arialbd.ttf",
                    "arial.ttf",
                    "consolab.ttf",
                    "msyh.ttc",
                    "meiryo.ttc",
                ] {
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
                "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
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

fn normalize_text_lines(s: &str) -> String {
    normalize_vietnamese_nfc(&s.replace("\r\n", "\n").replace('\r', "\n"))
}

pub fn measure_text(text: &str, px_size: f32) -> (u32, u32) {
    let text = normalize_text_lines(text);
    let top_pad = (px_size * 0.2).ceil();
    let Some(font) = load_system_font() else {
        let lines = text.split('\n').count().max(1) as f32;
        let max_chars = text.split('\n').map(|l| l.chars().count()).max().unwrap_or(1) as f32;
        let w = (max_chars * px_size * 0.6).ceil().max(1.0) as u32;
        return (w, (top_pad * 2.0 + px_size * 1.2 * lines).ceil().max(1.0) as u32);
    };
    let scale = PxScale::from(px_size.max(1.0));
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
    let line_gap = scaled.line_gap().max(px_size * 0.14);
    let line_h = scaled.height().max(px_size) + line_gap;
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
    let text = normalize_text_lines(text);
    let top_pad = (px_size * 0.2).ceil();
    let (tw, th) = measure_text(&text, px_size);
    let cw = canvas.width() as i32;
    let ch_img = canvas.height() as i32;

    let Some(font) = load_system_font() else {
        // Skip solid-box fallback when no system font exists so images are never defaced.
        return;
    };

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

    let scale = PxScale::from(px_size.max(1.0));
    let scaled = font.as_scaled(scale);
    let ascent = scaled.ascent();
    let line_gap = scaled.line_gap().max(px_size * 0.14);
    let line_h = scaled.height().max(px_size) + line_gap;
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

fn rotate_patch_rgba(src: &RgbaImage, angle_deg: f32) -> RgbaImage {
    let clamped = if angle_deg.is_finite() {
        angle_deg.clamp(-180.0, 180.0)
    } else {
        0.0
    };
    if clamped.abs() < 0.25 {
        return src.clone();
    }
    let (w, h) = src.dimensions();
    let rad = clamped.to_radians();
    let cos_a = rad.cos();
    let sin_a = rad.sin();
    let dst_w = (w as f32 * cos_a.abs() + h as f32 * sin_a.abs()).ceil().max(1.0) as u32;
    let dst_h = (w as f32 * sin_a.abs() + h as f32 * cos_a.abs()).ceil().max(1.0) as u32;
    let cx = (w.saturating_sub(1)) as f32 * 0.5;
    let cy = (h.saturating_sub(1)) as f32 * 0.5;
    let dcx = (dst_w.saturating_sub(1)) as f32 * 0.5;
    let dcy = (dst_h.saturating_sub(1)) as f32 * 0.5;
    let mut out = RgbaImage::new(dst_w, dst_h);
    for (x, y, px) in out.enumerate_pixels_mut() {
        let dx = x as f32 - dcx;
        let dy = y as f32 - dcy;
        let sx = dx * cos_a + dy * sin_a + cx;
        let sy = -dx * sin_a + dy * cos_a + cy;
        if sx < -0.5 || sy < -0.5 || sx > w as f32 - 0.5 || sy > h as f32 - 0.5 {
            continue;
        }
        let x0 = sx.floor().clamp(0.0, w as f32 - 1.0) as u32;
        let y0 = sy.floor().clamp(0.0, h as f32 - 1.0) as u32;
        let x1 = (x0 + 1).min(w - 1);
        let y1 = (y0 + 1).min(h - 1);
        let fx = (sx - x0 as f32).clamp(0.0, 1.0);
        let fy = (sy - y0 as f32).clamp(0.0, 1.0);
        let mut prem = [0.0f32; 4];
        for (ix, iy, wt) in [
            (x0, y0, (1.0 - fx) * (1.0 - fy)),
            (x1, y0, fx * (1.0 - fy)),
            (x0, y1, (1.0 - fx) * fy),
            (x1, y1, fx * fy),
        ] {
            let p = src.get_pixel(ix, iy).0;
            let a = p[3] as f32 / 255.0;
            prem[0] += p[0] as f32 * a * wt;
            prem[1] += p[1] as f32 * a * wt;
            prem[2] += p[2] as f32 * a * wt;
            prem[3] += a * wt;
        }
        if prem[3] > 1e-4 {
            *px = Rgba([
                (prem[0] / prem[3]).round().clamp(0.0, 255.0) as u8,
                (prem[1] / prem[3]).round().clamp(0.0, 255.0) as u8,
                (prem[2] / prem[3]).round().clamp(0.0, 255.0) as u8,
                (prem[3] * 255.0).round().clamp(0.0, 255.0) as u8,
            ]);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn apply_watermark_img_ex(
    img: &DynamicImage,
    mode: &WatermarkMode,
    opacity: f32,
    scale_pct: f32,
    pos: WatermarkPos,
    color: [u8; 3],
    angle_deg: f32,
    custom_norm_pos: Option<(f32, f32)>,
) -> Result<DynamicImage, String> {
    let mut canvas = img.to_rgba8();
    let (iw, ih) = canvas.dimensions();
    let op = opacity.clamp(0.05, 1.0);
    // Fully proportional sizing so 760px preview matches 4K/banner exports 1:1.
    let margin = ((iw.min(ih) as f32) * 0.035).round().max(1.0) as i32;

    match mode {
        WatermarkMode::Text(txt) => {
            let clean = txt.trim();
            if clean.is_empty() {
                return Ok(DynamicImage::ImageRgba8(canvas));
            }
            if load_system_font().is_none() {
                return Err("No system font found for text watermark.".into());
            }
            let px_size = (iw.min(ih) as f32 * (scale_pct.clamp(2.0, 30.0) / 100.0)).max(2.0);
            let (tw, th) = measure_text(clean, px_size);
            let pad = (px_size * 0.15).ceil() as u32 + 2;
            let pw = tw.saturating_add(pad.saturating_mul(2));
            let ph = th.saturating_add(pad.saturating_mul(2));
            super::check_canvas_budget(pw, ph)
                .map_err(|_| "Watermark text is too large; shorten the text or reduce scale.".to_string())?;
            let clamped_ang = if angle_deg.is_finite() {
                angle_deg.clamp(-180.0, 180.0)
            } else {
                0.0
            };
            if clamped_ang.abs() >= 0.25 {
                let rad = clamped_ang.to_radians();
                let rw = (pw as f32 * rad.cos().abs() + ph as f32 * rad.sin().abs()).ceil().max(1.0) as u32;
                let rh = (pw as f32 * rad.sin().abs() + ph as f32 * rad.cos().abs()).ceil().max(1.0) as u32;
                super::check_canvas_budget(rw, rh)
                    .map_err(|_| "Rotated watermark text exceeds the safety limit; shorten text or reduce scale.".to_string())?;
            }
            let mut patch = RgbaImage::new(pw, ph);
            let col = [color[0], color[1], color[2], (op * 255.0).round() as u8];
            draw_text_rgba(&mut patch, clean, pad as i32, pad as i32, px_size, col, true, None);
            let stamp = rotate_patch_rgba(&patch, angle_deg);
            let (sw, sh) = stamp.dimensions();
            if pos == WatermarkPos::Tiled {
                let step_x = (sw as i32 + margin * 3).max(8);
                let step_y = (sh as i32 + margin * 3).max(8);
                let mut y = -(sh as i32 / 3);
                while y < ih as i32 {
                    let mut x = -(sw as i32 / 3);
                    while x < iw as i32 {
                        imageops::overlay(&mut canvas, &stamp, x as i64, y as i64);
                        x += step_x;
                    }
                    y += step_y;
                }
            } else if let Some((nx, ny)) = custom_norm_pos {
                let x = (nx.clamp(0.0, 1.0) * (iw as f32 - sw as f32)).round() as i64;
                let y = (ny.clamp(0.0, 1.0) * (ih as f32 - sh as f32)).round() as i64;
                imageops::overlay(&mut canvas, &stamp, x, y);
            } else {
                let (x, y) = anchor_origin(iw, ih, sw, sh, pos, margin);
                imageops::overlay(&mut canvas, &stamp, x as i64, y as i64);
            }
        }
        WatermarkMode::Logo(logo_path) => {
            let logo = load_image_oriented(logo_path)?;
            stamp_logo(&mut canvas, &logo, iw, ih, opacity, scale_pct, pos, margin, angle_deg, custom_norm_pos)?;
        }
        WatermarkMode::LogoImage(logo) => {
            stamp_logo(&mut canvas, logo, iw, ih, opacity, scale_pct, pos, margin, angle_deg, custom_norm_pos)?;
        }
    }
    Ok(DynamicImage::ImageRgba8(canvas))
}

pub fn apply_watermark_img(
    img: &DynamicImage,
    mode: &WatermarkMode,
    opacity: f32,
    scale_pct: f32,
    pos: WatermarkPos,
    color: [u8; 3],
) -> Result<DynamicImage, String> {
    apply_watermark_img_ex(img, mode, opacity, scale_pct, pos, color, 0.0, None)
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
    angle_deg: f32,
    custom_norm_pos: Option<(f32, f32)>,
) -> Result<(), String> {
    let op = opacity.clamp(0.05, 1.0);
    let max_w = ((iw as f32) * (scale_pct.clamp(5.0, 60.0) / 100.0))
        .round()
        .max(2.0) as u32;
    // Clamp logo height inside image bounds so tall/square logos never overflow wide banners.
    let max_h = ih.saturating_sub((margin * 2).max(0) as u32).max(2);
    let ls = (max_w as f64 / logo.width().max(1) as f64).min(max_h as f64 / logo.height().max(1) as f64);
    let dw = (logo.width() as f64 * ls).round().max(1.0) as u32;
    let dh = (logo.height() as f64 * ls).round().max(1.0) as u32;
    let clamped_ang = if angle_deg.is_finite() {
        angle_deg.clamp(-180.0, 180.0)
    } else {
        0.0
    };
    if clamped_ang.abs() >= 0.25 {
        let rad = clamped_ang.to_radians();
        let rw = (dw as f32 * rad.cos().abs() + dh as f32 * rad.sin().abs()).ceil().max(1.0) as u32;
        let rh = (dw as f32 * rad.sin().abs() + dh as f32 * rad.cos().abs()).ceil().max(1.0) as u32;
        super::check_canvas_budget(rw, rh)
            .map_err(|_| "Rotated logo watermark exceeds the safety limit; reduce logo scale.".to_string())?;
    }
    let mut lrgba = resize_premultiplied(logo, dw, dh, FilterType::Lanczos3).to_rgba8();
    for px in lrgba.pixels_mut() {
        px[3] = (px[3] as f32 * op).round().clamp(0.0, 255.0) as u8;
    }
    let stamp = rotate_patch_rgba(&lrgba, clamped_ang);
    let (lw, lh) = stamp.dimensions();
    if pos == WatermarkPos::Tiled {
        let step_x = (lw as i32 + margin * 2).max(8);
        let step_y = (lh as i32 + margin * 2).max(8);
        let mut y = margin;
        while y < ih as i32 {
            let mut x = margin;
            while x < iw as i32 {
                imageops::overlay(canvas, &stamp, x as i64, y as i64);
                x += step_x;
            }
            y += step_y;
        }
    } else if let Some((nx, ny)) = custom_norm_pos {
        let x = (nx.clamp(0.0, 1.0) * (iw as f32 - lw as f32)).round() as i64;
        let y = (ny.clamp(0.0, 1.0) * (ih as f32 - lh as f32)).round() as i64;
        imageops::overlay(canvas, &stamp, x, y);
    } else {
        let (x, y) = anchor_origin(iw, ih, lw, lh, pos, margin);
        imageops::overlay(canvas, &stamp, x as i64, y as i64);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn watermark_image_ex(
    input: &Path,
    out_dir: &Path,
    mode: &WatermarkMode,
    opacity: f32,
    scale_pct: f32,
    pos: WatermarkPos,
    color: [u8; 3],
    angle_deg: f32,
    custom_norm_pos: Option<(f32, f32)>,
    out_ext: &str,
) -> Result<PathBuf, String> {
    let img = load_image_oriented(input)?;
    let out = apply_watermark_img_ex(&img, mode, opacity, scale_pct, pos, color, angle_deg, custom_norm_pos)?;
    let ext = if out_ext.eq_ignore_ascii_case("original") || out_ext.is_empty() {
        input
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .filter(|e| matches!(e.as_str(), "jpg" | "jpeg" | "png" | "webp" | "bmp" | "tiff" | "tif"))
            .unwrap_or_else(|| "png".into())
    } else {
        out_ext.to_ascii_lowercase()
    };
    let out_path = image_output_path(out_dir, &source_stem(input), "watermark", &ext);
    save_image_hq(&out, &out_path, &ext, 95)?;
    Ok(out_path)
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
    watermark_image_ex(input, out_dir, mode, opacity, scale_pct, pos, color, 0.0, None, out_ext)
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
    let pad_x = if backdrop { (px_size * 0.35).round() as i32 } else { 0 };
    let pad_y = if backdrop { (px_size * 0.22).round() as i32 } else { 0 };
    let box_w = tw as i32 + pad_x * 2;
    let box_h = th as i32 + pad_y * 2;
    // Allow negative slack when text exceeds canvas width so the X/Y sliders stay responsive.
    let slack_x = canvas.width() as i32 - box_w;
    let slack_y = canvas.height() as i32 - box_h;
    let x = pad_x + (norm_x.clamp(0.0, 1.0) * slack_x as f32).round() as i32;
    let y = pad_y + (norm_y.clamp(0.0, 1.0) * slack_y as f32).round() as i32;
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
            let y_num = digits[0].parse::<u32>().unwrap_or(0);
            let m_num = digits[1].parse::<u32>().unwrap_or(0);
            let d_num = digits[2].parse::<u32>().unwrap_or(0);
            if y_num >= 1970 && (1..=12).contains(&m_num) && (1..=31).contains(&d_num) {
                if style == DateStampStyle::Film90s {
                    return format!("'{:02} {:02} {:02}", y_num % 100, m_num, d_num);
                }
                if digits.len() >= 5 {
                    let hh = digits[3].parse::<u32>().unwrap_or(0).min(23);
                    let mm = digits[4].parse::<u32>().unwrap_or(0).min(59);
                    return format!("{:04}-{:02}-{:02} {:02}:{:02}", y_num, m_num, d_num, hh, mm);
                }
                return format!("{:04}-{:02}-{:02}", y_num, m_num, d_num);
            }
        }
    }
    // Fallback to file modified timestamp in accurate historical local time on Windows, UTC elsewhere.
    let Some(secs) = fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
    else {
        return if style == DateStampStyle::Film90s {
            "'-- -- --".into()
        } else {
            "----/--/--".into()
        };
    };
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
        use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
        let ticks = (secs.saturating_add(11_644_473_600)).saturating_mul(10_000_000);
        let ft = FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        let mut utc_st = SYSTEMTIME::default();
        let mut loc_st = SYSTEMTIME::default();
        unsafe {
            if FileTimeToSystemTime(&ft, &mut utc_st).is_ok()
                && SystemTimeToTzSpecificLocalTime(None, &utc_st, &mut loc_st).is_ok()
            {
                return if style == DateStampStyle::Film90s {
                    format!("'{:02} {:02} {:02}", loc_st.wYear % 100, loc_st.wMonth, loc_st.wDay)
                } else {
                    format!(
                        "{:04}-{:02}-{:02} {:02}:{:02}",
                        loc_st.wYear, loc_st.wMonth, loc_st.wDay, loc_st.wHour, loc_st.wMinute
                    )
                };
            }
        }
    }
    let days = (secs / 86_400) as i64;
    let rem_secs = secs % 86_400;
    let hh = rem_secs / 3600;
    let mm = (rem_secs % 3600) / 60;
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
        format!("{:04}-{:02}-{:02} {:02}:{:02}", yr, m, d, hh, mm)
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
    let base_px = (iw.min(ih) as f32 * 0.042).max(2.0);
    let px_size = if style == DateStampStyle::CleanMinimal {
        base_px * 0.85
    } else {
        base_px
    };
    let margin = ((iw.min(ih) as f32) * 0.04).round().max(1.0) as i32;
    let (tw, th) = measure_text(&stamp, px_size);
    let (x, y) = anchor_origin(iw, ih, tw, th, pos, margin);

    match style {
        DateStampStyle::Film90s => {
            let glow = (px_size * 0.04).round().max(1.0) as i32;
            draw_text_rgba(&mut canvas, &stamp, x + glow, y + glow, px_size, [255, 80, 10, 110], false, None);
            draw_text_rgba(&mut canvas, &stamp, x - glow, y - glow, px_size, [255, 80, 10, 90], false, None);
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
    let ext = if out_ext.eq_ignore_ascii_case("original") || out_ext.is_empty() {
        input
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .filter(|e| matches!(e.as_str(), "jpg" | "jpeg" | "png" | "webp" | "bmp" | "tiff" | "tif"))
            .unwrap_or_else(|| "png".into())
    } else {
        out_ext.to_ascii_lowercase()
    };
    let out_path = image_output_path(out_dir, &source_stem(input), "dated", &ext);
    save_image_hq(&out, &out_path, &ext, 95)?;
    Ok(out_path)
}

#[allow(clippy::too_many_arguments)]
pub fn apply_contrast_duotone_img_ex(
    img: &DynamicImage,
    brightness: f32,
    contrast: f32,
    saturation: f32,
    exposure: f32,
    warmth: f32,
    sharpen: f32,
    invert: bool,
    duotone: Option<([u8; 3], [u8; 3])>,
) -> DynamicImage {
    let mut rgba = img.to_rgba8();
    let b = brightness.clamp(-1.0, 1.0) * 255.0;
    let c = (1.0 + contrast.clamp(-0.9, 1.5)).max(0.05);
    let s = (1.0 + saturation.clamp(-1.0, 1.5)).max(0.0);
    let exp_mult = 2.0f32.powf(exposure.clamp(-2.0, 2.0));
    let w_shift = warmth.clamp(-1.0, 1.0) * 28.0;

    for px in rgba.pixels_mut() {
        if px[3] == 0 {
            px.0 = [0, 0, 0, 0];
            continue;
        }
        // Apply exposure, warmth, brightness/contrast, and saturation before clamping to avoid clipping highlights.
        let mut r = px[0] as f32 * exp_mult + w_shift;
        let mut g = px[1] as f32 * exp_mult;
        let mut bl = px[2] as f32 * exp_mult - w_shift;

        r = (r - 128.0) * c + 128.0 + b;
        g = (g - 128.0) * c + 128.0 + b;
        bl = (bl - 128.0) * c + 128.0 + b;

        let luma = 0.2126 * r + 0.7152 * g + 0.0722 * bl;
        if (s - 1.0).abs() > 0.001 {
            r = luma + (r - luma) * s;
            g = luma + (g - luma) * s;
            bl = luma + (bl - luma) * s;
        }

        r = r.clamp(0.0, 255.0);
        g = g.clamp(0.0, 255.0);
        bl = bl.clamp(0.0, 255.0);

        if invert {
            r = 255.0 - r;
            g = 255.0 - g;
            bl = 255.0 - bl;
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

    let sh = sharpen.clamp(0.0, 2.0);
    if sh > 0.01 && rgba.width() >= 3 && rgba.height() >= 3 {
        let blurred = blur_premultiplied_rgba(&rgba, 1.0);
        for (px, bp) in rgba.pixels_mut().zip(blurred.pixels()) {
            if px[3] == 0 {
                continue;
            }
            for c_i in 0..3 {
                let v = px[c_i] as f32 + sh * (px[c_i] as f32 - bp[c_i] as f32);
                px[c_i] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    DynamicImage::ImageRgba8(rgba)
}

pub fn apply_contrast_duotone_img(
    img: &DynamicImage,
    brightness: f32,
    contrast: f32,
    saturation: f32,
    duotone: Option<([u8; 3], [u8; 3])>,
) -> DynamicImage {
    apply_contrast_duotone_img_ex(img, brightness, contrast, saturation, 0.0, 0.0, 0.0, false, duotone)
}

#[allow(clippy::too_many_arguments)]
pub fn adjust_contrast_duotone_ex(
    input: &Path,
    out_dir: &Path,
    brightness: f32,
    contrast: f32,
    saturation: f32,
    exposure: f32,
    warmth: f32,
    sharpen: f32,
    invert: bool,
    duotone: Option<([u8; 3], [u8; 3])>,
    out_ext: &str,
) -> Result<PathBuf, String> {
    let img = load_image_oriented(input)?;
    let out = apply_contrast_duotone_img_ex(
        &img, brightness, contrast, saturation, exposure, warmth, sharpen, invert, duotone,
    );
    let out_path = image_output_path(out_dir, &source_stem(input), "tuned", out_ext);
    save_image_hq(&out, &out_path, out_ext, 95)?;
    Ok(out_path)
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
    adjust_contrast_duotone_ex(
        input, out_dir, brightness, contrast, saturation, 0.0, 0.0, 0.0, false, duotone, out_ext,
    )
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
                // Scale proportionally with no small ceiling so 24-48MP redactions match preview.
                let scale = (iw.max(ih) as f32 / 760.0).max(1.0);
                let block = ((b.strength as f32 * scale).round() as u32).max(2);
                let mut by = y0;
                while by < y0 + rh {
                    let mut bx = x0;
                    let bh = block.min(y0 + rh - by);
                    while bx < x0 + rw {
                        let bw = block.min(x0 + rw - bx);
                        let mut sum_rgb = [0.0f64; 3];
                        let mut sum_a = 0.0f64;
                        let cnt = (bw as f64) * (bh as f64);
                        for py in by..(by + bh) {
                            for px in bx..(bx + bw) {
                                let p = canvas.get_pixel(px, py).0;
                                let a = p[3] as f64 / 255.0;
                                sum_rgb[0] += p[0] as f64 * a;
                                sum_rgb[1] += p[1] as f64 * a;
                                sum_rgb[2] += p[2] as f64 * a;
                                sum_a += a;
                            }
                        }
                        let avg = if sum_a <= 1e-6 {
                            Rgba([0, 0, 0, 0])
                        } else {
                            Rgba([
                                (sum_rgb[0] / sum_a).round().clamp(0.0, 255.0) as u8,
                                (sum_rgb[1] / sum_a).round().clamp(0.0, 255.0) as u8,
                                (sum_rgb[2] / sum_a).round().clamp(0.0, 255.0) as u8,
                                ((sum_a / cnt) * 255.0).round().clamp(0.0, 255.0) as u8,
                            ])
                        };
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
                // Downscale large-sigma ROIs so high-res exports keep exact preview blur strength fast.
                let scale = (iw.max(ih) as f32 / 760.0).max(1.0);
                let sigma = (b.strength as f32 * scale).max(1.0);
                let region = imageops::crop_imm(&canvas, x0, y0, rw, rh).to_image();
                let blurred = if sigma > 32.0 {
                    let factor = sigma / 16.0;
                    let sw = ((rw as f32 / factor).round().max(1.0)) as u32;
                    let sh = ((rh as f32 / factor).round().max(1.0)) as u32;
                    let small = resize_premultiplied(
                        &DynamicImage::ImageRgba8(region),
                        sw,
                        sh,
                        FilterType::Triangle,
                    )
                    .to_rgba8();
                    let small_blur = blur_premultiplied_rgba(&small, 16.0);
                    resize_premultiplied(
                        &DynamicImage::ImageRgba8(small_blur),
                        rw,
                        rh,
                        FilterType::Triangle,
                    )
                    .to_rgba8()
                } else {
                    blur_premultiplied_rgba(&region, sigma)
                };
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
    let s = ui_scale.clamp(0.05, 4.0);
    let pad = padding.clamp(1, 240);
    let bar_h = if window_dots {
        ((34.0 * s).round() as u32).max(1)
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
    // Exact signed distance to a rounded rectangle centered at (w/2, h/2).
    let sd_rounded_box = |x: f32, y: f32, w: f32, h: f32, r: f32| -> f32 {
        let hw = w * 0.5;
        let hh = h * 0.5;
        let qx = (x - hw).abs() - (hw - r);
        let qy = (y - hh).abs() - (hh - r);
        let ox = qx.max(0.0);
        let oy = qy.max(0.0);
        (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
    };
    let is_inside_rounded = |x: f32, y: f32, w: f32, h: f32, r: f32| -> f32 {
        if r <= 0.5 {
            return if x >= 0.0 && y >= 0.0 && x <= w && y <= h { 1.0 } else { 0.0 };
        }
        let sd = sd_rounded_box(x, y, w, h, r);
        (0.5 - sd).clamp(0.0, 1.0)
    };

    if shadow && pad >= 2 {
        let off_y = (pad as f32 * 0.22).round().max(1.0) as i32;
        let spread = (pad as f32 * 0.45).round().clamp(2.0, pad as f32);
        let sx0 = (pad as i32 - spread as i32).max(0) as u32;
        let sy0 = (pad as i32 + off_y - spread as i32).max(0) as u32;
        let sx1 = (pad + card_w + spread as u32).min(cw);
        let sy1 = ((pad + card_h) as i32 + off_y + spread as i32).clamp(0, ch as i32) as u32;
        let inner_x0 = pad + rad.ceil() as u32;
        let inner_x1 = (pad + card_w).saturating_sub(rad.ceil() as u32);
        let inner_y0 = pad + rad.ceil() as u32;
        let inner_y1 = (pad + card_h).saturating_sub(rad.ceil() as u32);
        for py in sy0..sy1 {
            let in_y = py >= inner_y0 && py < inner_y1;
            for px in sx0..sx1 {
                if in_y && px >= inner_x0 && px < inner_x1 {
                    continue;
                }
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
                // True rounded-rect SDF eliminates dark 90° square ears behind rounded corners.
                let sd = sd_rounded_box(
                    (px as i32 - pad as i32) as f32 + 0.5,
                    (py as i32 - (pad as i32 + off_y)) as f32 + 0.5,
                    card_w as f32,
                    card_h as f32,
                    rad,
                );
                if sd < spread {
                    let t = 1.0 - sd.max(0.0) / spread;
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
        let dot_r = (6.0 * s).max(0.8);
        let step_x = (20.0 * s).max(2.0);
        let start_x = (18.0 * s).max(2.0);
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

/// Deterministic median-cut + 4-iteration K-means++ RGB palette (works cleanly for 2..=64 colors).
pub(crate) fn quantize_median_cut_kmeans(samples: &[[u8; 3]], target_k: usize) -> Vec<[u8; 3]> {
    if samples.is_empty() || target_k == 0 {
        return Vec::new();
    }
    let mut boxes: Vec<Vec<[u8; 3]>> = vec![samples.to_vec()];
    while boxes.len() < target_k {
        let mut split_idx = None;
        let mut best_range = 0i32;
        let mut best_ch = 0usize;
        for (i, b) in boxes.iter().enumerate() {
            if b.len() < 2 {
                continue;
            }
            let (mut mn, mut mx) = ([255u8; 3], [0u8; 3]);
            for p in b {
                for c in 0..3 {
                    mn[c] = mn[c].min(p[c]);
                    mx[c] = mx[c].max(p[c]);
                }
            }
            for c in 0..3 {
                let r = mx[c] as i32 - mn[c] as i32;
                if r > best_range {
                    best_range = r;
                    best_ch = c;
                    split_idx = Some(i);
                }
            }
        }
        let Some(idx) = split_idx else { break };
        if best_range == 0 {
            break;
        }
        let mut b = boxes.swap_remove(idx);
        b.sort_unstable_by_key(|p| p[best_ch]);
        let mid = b.len() / 2;
        let right = b.split_off(mid);
        boxes.push(b);
        boxes.push(right);
    }

    let mut centroids: Vec<[f32; 3]> = boxes
        .iter()
        .filter(|b| !b.is_empty())
        .map(|b| {
            let (mut sr, mut sg, mut sb) = (0.0f64, 0.0f64, 0.0f64);
            for p in b {
                sr += p[0] as f64;
                sg += p[1] as f64;
                sb += p[2] as f64;
            }
            let n = b.len() as f64;
            [(sr / n) as f32, (sg / n) as f32, (sb / n) as f32]
        })
        .collect();

    // Refine with capped subset for speed while keeping palette faithful.
    let step = (samples.len() / 4096).max(1);
    for _ in 0..4 {
        let mut acc = vec![[0.0f64; 3]; centroids.len()];
        let mut cnt = vec![0usize; centroids.len()];
        let mut i = 0;
        while i < samples.len() {
            let p = samples[i];
            let (mut bi, mut bd) = (0usize, f32::INFINITY);
            for (ci, c) in centroids.iter().enumerate() {
                let dr = p[0] as f32 - c[0];
                let dg = p[1] as f32 - c[1];
                let db = p[2] as f32 - c[2];
                let d = dr * dr + dg * dg + db * db;
                if d < bd {
                    bd = d;
                    bi = ci;
                }
            }
            acc[bi][0] += p[0] as f64;
            acc[bi][1] += p[1] as f64;
            acc[bi][2] += p[2] as f64;
            cnt[bi] += 1;
            i += step;
        }
        for (ci, c) in centroids.iter_mut().enumerate() {
            if cnt[ci] > 0 {
                let n = cnt[ci] as f64;
                *c = [(acc[ci][0] / n) as f32, (acc[ci][1] / n) as f32, (acc[ci][2] / n) as f32];
            }
        }
    }

    centroids
        .into_iter()
        .map(|c| [c[0].round().clamp(0.0, 255.0) as u8, c[1].round().clamp(0.0, 255.0) as u8, c[2].round().clamp(0.0, 255.0) as u8])
        .collect()
}

fn nearest_palette_rgb(palette: &[[u8; 3]], r: f32, g: f32, b: f32) -> [u8; 3] {
    let mut best = palette[0];
    let mut best_d = f32::INFINITY;
    for &c in palette {
        let dr = r - c[0] as f32;
        let dg = g - c[1] as f32;
        let db = b - c[2] as f32;
        let d = dr * dr + dg * dg + db * db;
        if d < best_d {
            best_d = d;
            best = c;
        }
    }
    best
}

pub fn apply_pixel_art_img_ex(
    img: &DynamicImage,
    block_size: u32,
    palette_colors: usize,
    dither: bool,
    target_grid_override: Option<(u32, u32)>,
) -> (RgbaImage, u32, u32) {
    let block = block_size.clamp(2, 48);
    let (small_w, small_h) = target_grid_override.unwrap_or_else(|| {
        (
            ((img.width() as f32 / block as f32).round() as u32).max(1),
            ((img.height() as f32 / block as f32).round() as u32).max(1),
        )
    });
    let mut small = resize_premultiplied(img, small_w, small_h, FilterType::Triangle).to_rgba8();
    let colors = palette_colors.clamp(2, 64);
    let opaque_samples: Vec<[u8; 3]> = small
        .pixels()
        .filter(|px| px[3] >= 128)
        .map(|px| [px[0], px[1], px[2]])
        .collect();
    if opaque_samples.is_empty() {
        for px in small.pixels_mut() {
            px.0 = [0, 0, 0, 0];
        }
        return (small, small_w, small_h);
    }
    if opaque_samples.len() <= colors {
        for px in small.pixels_mut() {
            if px[3] < 128 {
                px.0 = [0, 0, 0, 0];
            }
        }
        return (small, small_w, small_h);
    }
    let palette = quantize_median_cut_kmeans(&opaque_samples, colors);
    const BAYER4: [[f32; 4]; 4] = [
        [0.0, 8.0, 2.0, 10.0],
        [12.0, 4.0, 14.0, 6.0],
        [3.0, 11.0, 1.0, 9.0],
        [15.0, 7.0, 13.0, 5.0],
    ];
    for (x, y, px) in small.enumerate_pixels_mut() {
        if px[3] < 128 {
            px.0 = [0, 0, 0, 0];
            continue;
        }
        let bias = if dither {
            (BAYER4[(y % 4) as usize][(x % 4) as usize] / 16.0 - 0.5) * 28.0
        } else {
            0.0
        };
        let q = nearest_palette_rgb(
            &palette,
            (px[0] as f32 + bias).clamp(0.0, 255.0),
            (px[1] as f32 + bias).clamp(0.0, 255.0),
            (px[2] as f32 + bias).clamp(0.0, 255.0),
        );
        px.0 = [q[0], q[1], q[2], px[3]];
    }
    (small, small_w, small_h)
}

pub fn apply_pixel_art_img(img: &DynamicImage, block_size: u32, palette_colors: usize) -> (RgbaImage, u32, u32) {
    apply_pixel_art_img_ex(img, block_size, palette_colors, false, None)
}

pub fn image_to_pixel_art_ex(
    input: &Path,
    out_dir: &Path,
    block_size: u32,
    palette_colors: usize,
    dither: bool,
    export_svg: bool,
) -> Result<PathBuf, String> {
    let img = load_image_oriented(input)?;
    let block = block_size.clamp(2, 48);
    let (small, sw, sh) = apply_pixel_art_img_ex(&img, block, palette_colors, dither, None);
    if export_svg {
        const MAX_SVG_RECTS: usize = 100_000;
        let mut rect_count = 0usize;
        let mut svg = format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {} {}\" width=\"{}\" height=\"{}\" shape-rendering=\"crispEdges\">",
            sw,
            sh,
            sw * block,
            sh * block
        );
        // Horizontal run-length merging shrinks SVGs 3-20x and avoids DOM bombs.
        for y in 0..sh {
            let mut x = 0u32;
            while x < sw {
                let px = small.get_pixel(x, y).0;
                if px[3] < 10 {
                    x += 1;
                    continue;
                }
                let mut run = 1u32;
                while x + run < sw && small.get_pixel(x + run, y).0 == px {
                    run += 1;
                }
                rect_count += 1;
                if rect_count > MAX_SVG_RECTS {
                    return Err("Pixel Art SVG would exceed 100,000 shapes; increase Block size or export as PNG.".into());
                }
                if px[3] < 255 {
                    svg.push_str(&format!(
                        "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"1\" fill=\"#{:02x}{:02x}{:02x}\" fill-opacity=\"{:.2}\"/>",
                        x, y, run, px[0], px[1], px[2], px[3] as f32 / 255.0
                    ));
                } else {
                    svg.push_str(&format!(
                        "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"1\" fill=\"#{:02x}{:02x}{:02x}\"/>",
                        x, y, run, px[0], px[1], px[2]
                    ));
                }
                x += run;
            }
        }
        svg.push_str("</svg>");
        let out_path = image_output_path(out_dir, &source_stem(input), "pixel", "svg");
        crate::state::write_file_atomic(&out_path, svg.as_bytes())?;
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

pub fn image_to_pixel_art(
    input: &Path,
    out_dir: &Path,
    block_size: u32,
    palette_colors: usize,
    export_svg: bool,
) -> Result<PathBuf, String> {
    image_to_pixel_art_ex(input, out_dir, block_size, palette_colors, false, export_svg)
}
