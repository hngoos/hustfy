use super::{
    encode_image_bytes, image_output_path, load_image_oriented, make_preview, parse_hex_color,
    pdf_gif, pdf_gif::PdfPageMode, save_image_format, save_image_hq, source_stem,
    PreviewBitmap, CREATE_NO_WINDOW,
};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use base64::engine::general_purpose::STANDARD as B64_STD;
use base64::Engine;
use color_quant::NeuQuant;
use image::imageops::FilterType;
use image::{DynamicImage, Rgba, RgbaImage};
use qrcode::render::svg;
use qrcode::QrCode;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use serde_json::json;
use url::Url;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Base64Format {
    Raw,
    DataUrl,
    HtmlImg,
    CssBg,
}

impl Base64Format {
    pub const ALL: &'static [Base64Format] = &[
        Self::DataUrl,
        Self::Raw,
        Self::HtmlImg,
        Self::CssBg,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Raw => "Raw Base64",
            Self::DataUrl => "Data URL",
            Self::HtmlImg => "HTML <img>",
            Self::CssBg => "CSS background-image",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SampledColor {
    pub rgb: [u8; 3],
    pub hex: String,
    pub hsl: (u16, u8, u8),
    pub contrast_white: f32,
    pub contrast_black: f32,
}

fn rasterize_svg_with_opts(
    svg_bytes: &[u8],
    min_edge: u32,
    load_fonts: bool,
) -> Result<DynamicImage, String> {
    let mut opt = usvg::Options::default();
    if load_fonts {
        opt.fontdb_mut().load_system_fonts();
    }
    let tree = usvg::Tree::from_data(svg_bytes, &opt)
        .map_err(|e| format!("Failed to parse SVG: {}", e))?;
    let size = tree.size();
    let base_w = size.width().max(1.0);
    let base_h = size.height().max(1.0);
    let max_dim = base_w.max(base_h);
    let scale = if max_dim < min_edge as f32 {
        (min_edge as f32 / max_dim).clamp(1.0, 16.0)
    } else if max_dim > 4096.0 {
        4096.0 / max_dim
    } else {
        1.0
    };
    let px_w = (base_w * scale).round().clamp(1.0, 4096.0) as u32;
    let px_h = (base_h * scale).round().clamp(1.0, 4096.0) as u32;

    let mut pixmap = tiny_skia::Pixmap::new(px_w, px_h)
        .ok_or_else(|| "Failed to allocate SVG raster buffer".to_string())?;
    let transform = tiny_skia::Transform::from_scale(scale, scale);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // tiny-skia outputs premultiplied RGBA; convert back to straight RGBA.
    let mut raw = pixmap.take();
    for px in raw.as_chunks_mut::<4>().0 {
        let a = px[3];
        if a > 0 && a < 255 {
            let af = a as f32 / 255.0;
            px[0] = (px[0] as f32 / af).round().clamp(0.0, 255.0) as u8;
            px[1] = (px[1] as f32 / af).round().clamp(0.0, 255.0) as u8;
            px[2] = (px[2] as f32 / af).round().clamp(0.0, 255.0) as u8;
        }
    }
    let img = RgbaImage::from_raw(px_w, px_h, raw)
        .ok_or_else(|| "SVG raster buffer mismatch".to_string())?;
    Ok(DynamicImage::ImageRgba8(img))
}

pub fn rasterize_svg_no_fonts(svg_bytes: &[u8], min_edge: u32) -> Result<DynamicImage, String> {
    rasterize_svg_with_opts(svg_bytes, min_edge, false)
}

pub fn rasterize_svg_to_image(svg_bytes: &[u8], min_edge: u32) -> Result<DynamicImage, String> {
    rasterize_svg_with_opts(svg_bytes, min_edge, true)
}

pub fn raster_to_svg(
    input: &Path,
    out_dir: &Path,
    color_mode: bool,
    detail: u8,
) -> Result<PathBuf, String> {
    let raw_img = load_image_oriented(input)?;
    let img = if raw_img.width().max(raw_img.height()) > 2048 {
        raw_img.resize(2048, 2048, FilterType::Lanczos3)
    } else {
        raw_img
    };
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut cfg = if color_mode {
        vtracer::Config::default()
    } else {
        vtracer::Config {
            clustering: vtracer::Clustering::Binary,
            ..Default::default()
        }
    };
    cfg.filter_speckle = (12 - detail.clamp(1, 10) as usize).max(1);
    cfg.corner_threshold = 60;
    cfg.length_threshold = 4.0;
    cfg.splice_threshold = 45;

    let color_img = vtracer::ColorImage {
        pixels: rgba.into_raw(),
        width: w as usize,
        height: h as usize,
    };
    let svg_str = cfg
        .build()
        .map_err(|e| format!("SVG trace init failed: {}", e))?
        .to_svg(&color_img)
        .map_err(|e| format!("SVG trace failed: {}", e))?;
    let out_path = image_output_path(out_dir, &source_stem(input), "vector", "svg");
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    fs::write(&out_path, svg_str).map_err(|e| e.to_string())?;
    Ok(out_path)
}

pub fn render_qr_preview(content: &str, fg_hex: &str, bg_hex: &str) -> Result<PreviewBitmap, String> {
    let data = content.trim();
    if data.is_empty() {
        return Err("Enter text or a URL for the QR code".into());
    }
    let code = QrCode::new(data.as_bytes()).map_err(|e| format!("QR encoding failed: {}", e))?;
    let fg = parse_hex_color(fg_hex, [17, 17, 17]);
    let bg = parse_hex_color(bg_hex, [255, 255, 255]);
    let fg_str = format!("#{:02x}{:02x}{:02x}", fg[0], fg[1], fg[2]);
    let bg_str = format!("#{:02x}{:02x}{:02x}", bg[0], bg[1], bg[2]);
    let svg_markup = code
        .render::<svg::Color<'_>>()
        .min_dimensions(384, 384)
        .dark_color(svg::Color(&fg_str))
        .light_color(svg::Color(&bg_str))
        .quiet_zone(true)
        .build();
    let raster = rasterize_svg_no_fonts(svg_markup.as_bytes(), 384)?;
    Ok(make_preview(&raster, 512))
}

pub fn generate_qr_code(
    content: &str,
    out_dir: &Path,
    fg_hex: &str,
    bg_hex: &str,
    size_px: u32,
    out_ext: &str,
) -> Result<(PathBuf, PreviewBitmap), String> {
    let data = content.trim();
    if data.is_empty() {
        return Err("Enter text or a URL for the QR code".into());
    }
    let code = QrCode::new(data.as_bytes()).map_err(|e| format!("QR encoding failed: {}", e))?;
    let fg = parse_hex_color(fg_hex, [17, 17, 17]);
    let bg = parse_hex_color(bg_hex, [255, 255, 255]);
    let fg_str = format!("#{:02x}{:02x}{:02x}", fg[0], fg[1], fg[2]);
    let bg_str = format!("#{:02x}{:02x}{:02x}", bg[0], bg[1], bg[2]);
    let target_px = size_px.clamp(128, 2048);

    let svg_markup = code
        .render::<svg::Color<'_>>()
        .min_dimensions(target_px, target_px)
        .dark_color(svg::Color(&fg_str))
        .light_color(svg::Color(&bg_str))
        .quiet_zone(true)
        .build();

    let raster = rasterize_svg_no_fonts(svg_markup.as_bytes(), target_px)?;
    let preview = make_preview(&raster, 512);
    let ext = out_ext.trim_start_matches('.').to_ascii_lowercase();
    let out_path = image_output_path(out_dir, "qrcode", "", &ext);
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;

    match ext.as_str() {
        "svg" => {
            fs::write(&out_path, svg_markup.as_bytes()).map_err(|e| e.to_string())?;
        }
        "pdf" => {
            let tmp_png = std::env::temp_dir().join(format!("hustfy-qr-{}.png", Uuid::new_v4()));
            save_image_format(&raster, &tmp_png, "png", 100)?;
            let pdf_res = pdf_gif::write_images_to_pdf_path(
                std::slice::from_ref(&tmp_png),
                &out_path,
                PdfPageMode::Fit,
                24.0,
            );
            let _ = fs::remove_file(&tmp_png);
            pdf_res?;
        }
        _ => {
            save_image_hq(&raster, &out_path, &ext, 95)?;
        }
    }
    Ok((out_path, preview))
}

pub fn encode_image_base64(input: &Path, fmt: Base64Format) -> Result<String, String> {
    let bytes = fs::read(input).map_err(|e| format!("Failed to read image: {}", e))?;
    let ext = input
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "png".into());
    let mime = match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "avif" => "image/avif",
        "tiff" | "tif" => "image/tiff",
        _ => "image/png",
    };
    let b64 = B64_STD.encode(&bytes);
    Ok(match fmt {
        Base64Format::Raw => b64,
        Base64Format::DataUrl => format!("data:{};base64,{}", mime, b64),
        Base64Format::HtmlImg => format!("<img src=\"data:{};base64,{}\" alt=\"image\" />", mime, b64),
        Base64Format::CssBg => format!("background-image: url(\"data:{};base64,{}\");", mime, b64),
    })
}

fn unwrap_embedded_base64(input: &str) -> &str {
    let s = input.trim();
    let low = s.to_ascii_lowercase();
    // Unwrap HTML <img ... src="...">
    if low.contains("<img") {
        if let Some(src_pos) = low.find("src=") {
            let after = s[src_pos + 4..].trim_start();
            if let Some(q) = after.chars().next().filter(|&c| c == '"' || c == '\'') {
                let inner = &after[1..];
                if let Some(end) = inner.find(q) {
                    return inner[..end].trim();
                }
            }
        }
    }
    // Unwrap CSS url(...)
    if let Some(url_pos) = low.find("url(") {
        let after = &s[url_pos + 4..];
        if let Some(end) = after.find(')') {
            let inner = after[..end].trim();
            return inner
                .trim_matches(|c| c == '"' || c == '\'')
                .trim();
        }
    }
    s
}

pub fn decode_base64_to_image(raw: &str, out_dir: &Path) -> Result<PathBuf, String> {
    const MAX_RAW_LEN: usize = 44 * 1024 * 1024;
    const MAX_DECODED_LEN: usize = 32 * 1024 * 1024;
    let trimmed = unwrap_embedded_base64(raw);
    if trimmed.is_empty() {
        return Err("Paste a Base64 string or data URL first".into());
    }
    if trimmed.len() > MAX_RAW_LEN {
        return Err("Base64 input exceeds the 32 MB image safety limit".into());
    }
    let (hint_ext, payload) = if let Some(comma) = trimmed.find(',') {
        let header = trimmed[..comma].to_ascii_lowercase();
        let ext = if header.contains("image/jpeg") || header.contains("image/jpg") {
            Some("jpg")
        } else if header.contains("image/webp") {
            Some("webp")
        } else if header.contains("image/svg+xml") {
            Some("svg")
        } else if header.contains("image/gif") {
            Some("gif")
        } else if header.contains("image/bmp") {
            Some("bmp")
        } else if header.contains("image/png") {
            Some("png")
        } else {
            None
        };
        (ext, &trimmed[comma + 1..])
    } else {
        (None, trimmed)
    };

    let clean: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = B64_STD
        .decode(clean.as_bytes())
        .map_err(|e| format!("Invalid Base64 data: {}", e))?;
    if bytes.is_empty() {
        return Err("Decoded Base64 data is empty".into());
    }
    if bytes.len() > MAX_DECODED_LEN {
        return Err("Decoded image exceeds the 32 MB safety limit".into());
    }

    // Detect binary raster magic bytes BEFORE scanning for `<svg` so XMP/EXIF strings don't misclassify JPEGs/PNGs.
    let ext = if let Ok(fmt) = image::guess_format(&bytes) {
        match fmt {
            image::ImageFormat::Png => "png",
            image::ImageFormat::Jpeg => "jpg",
            image::ImageFormat::Gif => "gif",
            image::ImageFormat::WebP => "webp",
            image::ImageFormat::Bmp => "bmp",
            image::ImageFormat::Tiff => "tiff",
            image::ImageFormat::Ico => "ico",
            image::ImageFormat::Qoi => "qoi",
            image::ImageFormat::Tga => "tga",
            _ => hint_ext.ok_or_else(|| "Unsupported decoded image format".to_string())?,
        }
    } else {
        let head_len = bytes.len().min(1024);
        let head_low = String::from_utf8_lossy(&bytes[..head_len]).to_ascii_lowercase();
        if head_low.contains("<svg") || (hint_ext == Some("svg") && head_low.contains('<')) {
            "svg"
        } else {
            return Err("Decoded bytes are not a recognized image format".into());
        }
    };

    let out_path = image_output_path(out_dir, "decoded", "", ext);
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    fs::write(&out_path, &bytes).map_err(|e| e.to_string())?;
    Ok(out_path)
}

fn square_pad_image(img: &DynamicImage, side: u32) -> RgbaImage {
    let mut canvas = RgbaImage::from_pixel(side, side, Rgba([0, 0, 0, 0]));
    let resized = img.resize(side, side, FilterType::Lanczos3).to_rgba8();
    let ox = ((side - resized.width()) / 2) as i64;
    let oy = ((side - resized.height()) / 2) as i64;
    image::imageops::overlay(&mut canvas, &resized, ox, oy);
    canvas
}

fn build_multi_res_ico(img: &DynamicImage, sizes: &[u32]) -> Result<Vec<u8>, String> {
    let mut png_blobs = Vec::with_capacity(sizes.len());
    for &s in sizes {
        let sq = DynamicImage::ImageRgba8(square_pad_image(img, s));
        let blob = encode_image_bytes(&sq, "png", 100)?;
        png_blobs.push((s, blob));
    }

    let mut ico = Vec::new();
    // ICONDIR header: reserved=0, type=1 (ICO), count
    ico.extend_from_slice(&0u16.to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&(png_blobs.len() as u16).to_le_bytes());

    let mut offset = 6u32 + (png_blobs.len() as u32) * 16;
    for (s, blob) in &png_blobs {
        let dim_byte = if *s >= 256 { 0u8 } else { *s as u8 };
        ico.push(dim_byte);
        ico.push(dim_byte);
        ico.push(0); // color count
        ico.push(0); // reserved
        ico.extend_from_slice(&1u16.to_le_bytes()); // planes
        ico.extend_from_slice(&32u16.to_le_bytes()); // bpp
        ico.extend_from_slice(&(blob.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += blob.len() as u32;
    }
    for (_, blob) in png_blobs {
        ico.extend_from_slice(&blob);
    }
    Ok(ico)
}

pub fn generate_favicon_ico(
    input: &Path,
    out_dir: &Path,
    include_web_pack: bool,
) -> Result<PathBuf, String> {
    let img = load_image_oriented(input)?;
    let ico_bytes = build_multi_res_ico(&img, &[16, 32, 48, 64, 128, 256])?;
    if !include_web_pack {
        let out_path = image_output_path(out_dir, "favicon", "", "ico");
        fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
        fs::write(&out_path, ico_bytes).map_err(|e| e.to_string())?;
        return Ok(out_path);
    }

    let mut entries = vec![("favicon.ico".to_string(), ico_bytes)];
    for (name, sz) in [
        ("favicon-16x16.png", 16),
        ("favicon-32x32.png", 32),
        ("apple-touch-icon.png", 180),
        ("android-chrome-192x192.png", 192),
        ("android-chrome-512x512.png", 512),
    ] {
        let sq = DynamicImage::ImageRgba8(square_pad_image(&img, sz));
        entries.push((name.into(), encode_image_bytes(&sq, "png", 100)?));
    }
    let manifest = r##"{
  "name": "App",
  "short_name": "App",
  "icons": [
    { "src": "/android-chrome-192x192.png", "sizes": "192x192", "type": "image/png" },
    { "src": "/android-chrome-512x512.png", "sizes": "512x512", "type": "image/png" }
  ],
  "theme_color": "#ffffff",
  "background_color": "#ffffff",
  "display": "standalone"
}"##;
    entries.push(("site.webmanifest".into(), manifest.as_bytes().to_vec()));
    let out_zip = image_output_path(out_dir, &source_stem(input), "favicons", "zip");
    super::create_zip_from_entries(&out_zip, entries)?;
    Ok(out_zip)
}

fn rgb_to_hsl(r: u8, g: u8, b: u8) -> (u16, u8, u8) {
    let rf = r as f32 / 255.0;
    let gf = g as f32 / 255.0;
    let bf = b as f32 / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let d = max - min;
    let l = (max + min) / 2.0;
    let (h, s) = if d < 1e-5 {
        (0.0, 0.0)
    } else {
        let s = if l > 0.5 { d / (2.0 - max - min) } else { d / (max + min) };
        let h = if (max - rf).abs() < 1e-5 {
            ((gf - bf) / d + if gf < bf { 6.0 } else { 0.0 }) * 60.0
        } else if (max - gf).abs() < 1e-5 {
            ((bf - rf) / d + 2.0) * 60.0
        } else {
            ((rf - gf) / d + 4.0) * 60.0
        };
        (h, s)
    };
    (
        h.round().clamp(0.0, 360.0) as u16,
        (s * 100.0).round().clamp(0.0, 100.0) as u8,
        (l * 100.0).round().clamp(0.0, 100.0) as u8,
    )
}

fn relative_luminance(rgb: [u8; 3]) -> f32 {
    let lin = |c: u8| -> f32 {
        let s = c as f32 / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(rgb[0]) + 0.7152 * lin(rgb[1]) + 0.0722 * lin(rgb[2])
}

pub fn wcag_contrast(a: [u8; 3], b: [u8; 3]) -> f32 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

pub fn sample_color_at(img: &DynamicImage, norm_x: f32, norm_y: f32) -> SampledColor {
    use image::GenericImageView;
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return SampledColor {
            rgb: [0, 0, 0],
            hex: "#000000".into(),
            hsl: (0, 0, 0),
            contrast_white: 21.0,
            contrast_black: 1.0,
        };
    }
    let x = ((norm_x.clamp(0.0, 0.9999)) * w as f32) as u32;
    let y = ((norm_y.clamp(0.0, 0.9999)) * h as f32) as u32;
    let px = img.get_pixel(x.min(w.saturating_sub(1)), y.min(h.saturating_sub(1)));
    let rgb = [px[0], px[1], px[2]];
    SampledColor {
        rgb,
        hex: format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2]),
        hsl: rgb_to_hsl(rgb[0], rgb[1], rgb[2]),
        contrast_white: wcag_contrast(rgb, [255, 255, 255]),
        contrast_black: wcag_contrast(rgb, [0, 0, 0]),
    }
}

pub fn extract_dominant_palette(img: &DynamicImage, count: usize) -> Vec<[u8; 3]> {
    let thumb = img.resize(128, 128, FilterType::Triangle).to_rgba8();
    let n = count.clamp(2, 12);
    let px_count = (thumb.width() as usize) * (thumb.height() as usize);
    // NeuQuant samplefac is a stride divisor; use 1 on small images so every pixel is sampled.
    let sample_fac = (px_count / 256).clamp(1, 10) as i32;
    let nq = NeuQuant::new(sample_fac, n, thumb.as_raw());
    let map = nq.color_map_rgba();
    let mut out = Vec::new();
    for c in map.as_chunks::<4>().0 {
        let rgb = [c[0], c[1], c[2]];
        if !out.contains(&rgb) {
            out.push(rgb);
        }
    }
    out
}

pub fn compare_images_diff(img_a: &DynamicImage, img_b: &DynamicImage) -> (PreviewBitmap, f32) {
    let preview_a = img_a.resize(640, 640, FilterType::Triangle).to_rgba8();
    let (w, h) = preview_a.dimensions();
    // Fit-contain Image B preserving aspect ratio so aspect differences don't distort.
    let fit_b = img_b.resize(w, h, FilterType::Triangle).to_rgba8();
    let mut preview_b = RgbaImage::from_pixel(w, h, Rgba([0, 0, 0, 0]));
    let ox = ((w.saturating_sub(fit_b.width())) / 2) as i64;
    let oy = ((h.saturating_sub(fit_b.height())) / 2) as i64;
    image::imageops::replace(&mut preview_b, &fit_b, ox, oy);

    let mut diff_rgba = vec![0u8; (w * h * 4) as usize];
    let mut sum_err = 0.0f64;
    for y in 0..h {
        for x in 0..w {
            let pa = preview_a.get_pixel(x, y).0;
            let pb = preview_b.get_pixel(x, y).0;
            let dr = (pa[0] as i32 - pb[0] as i32).abs() as f32;
            let dg = (pa[1] as i32 - pb[1] as i32).abs() as f32;
            let db = (pa[2] as i32 - pb[2] as i32).abs() as f32;
            let da = (pa[3] as i32 - pb[3] as i32).abs() as f32;
            let mag = (dr + dg + db + da) / (4.0 * 255.0);
            sum_err += mag as f64;
            let idx = ((y * w + x) * 4) as usize;
            if mag < 0.02 {
                // Dim grayscale for matching pixels.
                let l = ((0.2126 * pa[0] as f32 + 0.7152 * pa[1] as f32 + 0.0722 * pa[2] as f32)
                    * 0.35)
                    .round() as u8;
                diff_rgba[idx] = l;
                diff_rgba[idx + 1] = l;
                diff_rgba[idx + 2] = l;
            } else {
                // Red-orange intensity heatmap for differing pixels.
                let boost = (mag * 3.0).clamp(0.25, 1.0);
                diff_rgba[idx] = (255.0 * boost).round() as u8;
                diff_rgba[idx + 1] = (140.0 * (1.0 - boost)).round() as u8;
                diff_rgba[idx + 2] = 30;
            }
            diff_rgba[idx + 3] = 255;
        }
    }
    let total = (w as f64) * (h as f64);
    let similarity = ((1.0 - (sum_err / total.max(1.0))) * 100.0).clamp(0.0, 100.0) as f32;
    (
        PreviewBitmap {
            width: w,
            height: h,
            orig_width: img_a.width(),
            orig_height: img_a.height(),
            rgba: diff_rgba,
        },
        similarity,
    )
}

pub fn find_chromium_browser() -> Option<PathBuf> {
    let mut candidates = vec![
        PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
        PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
        PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
        PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
        PathBuf::from(r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe"),
        PathBuf::from(r"C:\Program Files\Vivaldi\Application\vivaldi.exe"),
        PathBuf::from(r"C:\Program Files\Chromium\Application\chrome.exe"),
    ];
    if let Some(la) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        candidates.push(la.join(r"Google\Chrome\Application\chrome.exe"));
        candidates.push(la.join(r"Microsoft\Edge\Application\msedge.exe"));
        candidates.push(la.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"));
        candidates.push(la.join(r"Vivaldi\Application\vivaldi.exe"));
        candidates.push(la.join(r"Chromium\Application\chrome.exe"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

struct BrowserGuard {
    child: std::process::Child,
    profile: PathBuf,
    _job: Option<crate::state::ScopedJob>,
}

impl Drop for BrowserGuard {
    fn drop(&mut self) {
        let wait_until = Instant::now() + Duration::from_millis(2500);
        let mut exited = false;
        while Instant::now() < wait_until {
            match self.child.try_wait() {
                Ok(Some(_)) => {
                    exited = true;
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(_) => break,
            }
        }
        if !exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        // Drop Job Object before profile cleanup so child renderer/GPU processes release locks.
        self._job.take();
        for _ in 0..4 {
            if fs::remove_dir_all(&self.profile).is_ok() || !self.profile.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    }
}

fn discover_cdp_page_path(
    port: u16,
    child: &mut std::process::Child,
    deadline: Instant,
) -> Result<String, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    while Instant::now() < deadline {
        if let Ok(Some(st)) = child.try_wait() {
            return Err(format!("Headless browser exited early ({})", st));
        }
        if let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_secs(1)) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
            let req = format!(
                "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
                port
            );
            if stream.write_all(req.as_bytes()).is_ok() {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut header_end: Option<usize> = None;
                let mut content_len: Option<usize> = None;
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if header_end.is_none() {
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    let hdr_txt = String::from_utf8_lossy(&buf[..pos]);
                                    for line in hdr_txt.lines() {
                                        if let Some((k, v)) = line.split_once(':') {
                                            if k.trim().eq_ignore_ascii_case("content-length") {
                                                content_len = v.trim().parse::<usize>().ok();
                                            }
                                        }
                                    }
                                    header_end = Some(pos + 4);
                                }
                            }
                            if let (Some(h_end), Some(cl)) = (header_end, content_len) {
                                if buf.len() >= h_end + cl {
                                    break;
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
                if let Some(h_end) = header_end {
                    let body = if let Some(cl) = content_len {
                        let end = (h_end + cl).min(buf.len());
                        &buf[h_end..end]
                    } else {
                        &buf[h_end..]
                    };
                    if let Ok(serde_json::Value::Array(items)) = serde_json::from_slice(body) {
                        for item in items {
                            if item.get("type").and_then(|v| v.as_str()) != Some("page") {
                                continue;
                            }
                            if let Some(ws_url) =
                                item.get("webSocketDebuggerUrl").and_then(|v| v.as_str())
                            {
                                if let Some(idx) = ws_url.find("/devtools/") {
                                    return Ok(ws_url[idx..].to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Err("Timed out waiting for headless browser DevTools port".into())
}

struct CdpClient {
    stream: TcpStream,
    next_id: u64,
    load_fired: bool,
}

impl CdpClient {
    fn connect(port: u16, path: &str) -> Result<Self, String> {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
            .map_err(|e| format!("Failed to connect to CDP socket: {}", e))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let req = format!(
            "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
            path, port
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("CDP handshake write failed: {}", e))?;

        let mut hdr = Vec::with_capacity(512);
        let mut b = [0u8; 1];
        loop {
            stream
                .read_exact(&mut b)
                .map_err(|e| format!("CDP handshake read failed: {}", e))?;
            hdr.push(b[0]);
            if hdr.len() >= 4 && &hdr[hdr.len() - 4..] == b"\r\n\r\n" {
                break;
            }
            if hdr.len() > 16 * 1024 {
                return Err("CDP handshake header too large".into());
            }
        }
        let status_line = String::from_utf8_lossy(&hdr)
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        if !status_line.contains("101") {
            return Err(format!("CDP WebSocket upgrade failed: {}", status_line));
        }
        Ok(Self {
            stream,
            next_id: 0,
            load_fired: false,
        })
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.push(0x80 | opcode);
        let len = payload.len();
        if len <= 125 {
            frame.push(0x80 | len as u8);
        } else if len <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mask = [0x37u8, 0xFA, 0x21, 0x3D];
        frame.extend_from_slice(&mask);
        for (i, byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask[i & 3]);
        }
        self.stream
            .write_all(&frame)
            .map_err(|e| format!("CDP frame send failed: {}", e))?;
        self.stream
            .flush()
            .map_err(|e| format!("CDP frame flush failed: {}", e))
    }

    fn recv_text(&mut self, deadline: Instant) -> Result<String, String> {
        let mut accum = Vec::new();
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("Headless browser capture timed out".into());
            }
            let _ = self.stream.set_read_timeout(Some(rem));

            let mut hdr = [0u8; 2];
            self.stream
                .read_exact(&mut hdr)
                .map_err(|e| format!("CDP frame read failed: {}", e))?;
            let fin = (hdr[0] & 0x80) != 0;
            let opcode = hdr[0] & 0x0F;
            let masked = (hdr[1] & 0x80) != 0;
            let len7 = (hdr[1] & 0x7F) as u64;

            let payload_len = match len7 {
                0..=125 => len7,
                126 => {
                    let mut ext = [0u8; 2];
                    self.stream
                        .read_exact(&mut ext)
                        .map_err(|e| format!("CDP len16 read failed: {}", e))?;
                    u16::from_be_bytes(ext) as u64
                }
                _ => {
                    let mut ext = [0u8; 8];
                    self.stream
                        .read_exact(&mut ext)
                        .map_err(|e| format!("CDP len64 read failed: {}", e))?;
                    u64::from_be_bytes(ext)
                }
            };
            if payload_len > 64 * 1024 * 1024 {
                return Err("CDP frame exceeds 64 MB limit".into());
            }
            let mask_key = if masked {
                let mut m = [0u8; 4];
                self.stream
                    .read_exact(&mut m)
                    .map_err(|e| format!("CDP mask read failed: {}", e))?;
                Some(m)
            } else {
                None
            };
            let mut payload = vec![0u8; payload_len as usize];
            if !payload.is_empty() {
                self.stream
                    .read_exact(&mut payload)
                    .map_err(|e| format!("CDP payload read failed: {}", e))?;
            }
            if let Some(m) = mask_key {
                for (i, byte) in payload.iter_mut().enumerate() {
                    *byte ^= m[i & 3];
                }
            }

            match opcode {
                0x8 => return Err("CDP WebSocket closed by browser".into()),
                0x9 => {
                    self.send_frame(0xA, &payload)?;
                }
                0xA => {}
                0x1 | 0x0 => {
                    accum.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(accum)
                            .map_err(|e| format!("CDP text decode failed: {}", e));
                    }
                }
                _ => {}
            }
        }
    }

    fn call(
        &mut self,
        method: &str,
        params: serde_json::Value,
        deadline: Instant,
    ) -> Result<serde_json::Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let req = json!({ "id": id, "method": method, "params": params }).to_string();
        self.send_frame(0x1, req.as_bytes())?;
        loop {
            let txt = self.recv_text(deadline)?;
            let Ok(msg) = serde_json::from_str::<serde_json::Value>(&txt) else {
                continue;
            };
            if msg.get("method").and_then(|v| v.as_str()) == Some("Page.loadEventFired") {
                self.load_fired = true;
            }
            if msg.get("id").and_then(|v| v.as_u64()) != Some(id) {
                continue;
            }
            if let Some(err) = msg.get("error") {
                return Err(format!("CDP {} error: {}", method, err));
            }
            return Ok(msg.get("result").cloned().unwrap_or(serde_json::Value::Null));
        }
    }

    fn wait_for_load(&mut self, deadline: Instant) {
        if self.load_fired {
            return;
        }
        while Instant::now() < deadline {
            let Ok(txt) = self.recv_text(deadline) else {
                break;
            };
            if let Ok(msg) = serde_json::from_str::<serde_json::Value>(&txt) {
                if msg.get("method").and_then(|v| v.as_str()) == Some("Page.loadEventFired") {
                    self.load_fired = true;
                    break;
                }
            }
        }
    }
}

#[cfg(not(test))]
fn is_blocked_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let oct = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                || (oct[0] == 100 && (64..=127).contains(&oct[1]))
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_ip(std::net::IpAddr::V4(v4));
            }
            let seg0 = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00
                || (seg0 & 0xffc0) == 0xfe80
        }
    }
}

#[cfg(not(test))]
fn ensure_public_url(parsed: &Url) -> Result<(), String> {
    use std::net::ToSocketAddrs;
    let host = parsed
        .host_str()
        .ok_or_else(|| "URL must include a hostname".to_string())?
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host == "metadata.google.internal"
    {
        return Err("Private or local network URLs cannot be captured".into());
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        if is_blocked_ip(ip) {
            return Err("Private or local IP addresses cannot be captured".into());
        }
        return Ok(());
    }
    let port = parsed.port_or_known_default().unwrap_or(443);
    if let Ok(addrs) = (host.as_str(), port).to_socket_addrs() {
        for addr in addrs {
            if is_blocked_ip(addr.ip()) {
                return Err("URL resolves to a private or local IP address".into());
            }
        }
    }
    Ok(())
}

pub fn capture_url_to_image(
    raw_url: &str,
    out_dir: &Path,
    width: u32,
    height: u32,
    full_page: bool,
    out_ext: &str,
) -> Result<PathBuf, String> {
    let trimmed = raw_url.trim();
    let low = trimmed.to_ascii_lowercase();
    let normalized = if low.starts_with("http://") || low.starts_with("https://") {
        trimmed.to_string()
    } else if low.contains("://") {
        return Err("Only public http:// or https:// URLs are supported".into());
    } else {
        format!("https://{}", trimmed)
    };
    let parsed = Url::parse(&normalized).map_err(|e| format!("Invalid URL: {}", e))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Only public http:// or https:// URLs are supported".into());
    }
    #[cfg(not(test))]
    ensure_public_url(&parsed)?;
    let browser = find_chromium_browser()
        .ok_or_else(|| "No Chromium browser (Edge, Chrome, or Brave) found on this PC".to_string())?;

    let w = width.clamp(320, 3840);
    let h = height.clamp(240, 2160);
    let ext = out_ext.trim_start_matches('.').to_ascii_lowercase();
    let host_stem: String = parsed
        .host_str()
        .unwrap_or("page")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '_' })
        .collect();
    let tmp_profile = std::env::temp_dir().join(format!("hustfy-shot-prof-{}", Uuid::new_v4()));
    let _ = fs::create_dir_all(&tmp_profile);

    let out_path = image_output_path(out_dir, &host_stem, "capture", &ext);
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;

    let port = {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("Failed to reserve local CDP port: {}", e))?;
        listener
            .local_addr()
            .map_err(|e| format!("Failed to read CDP port: {}", e))?
            .port()
    };

    let mut cmd = std::process::Command::new(&browser);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args([
        "--headless=new",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-extensions",
        "--disable-background-networking",
        "--disable-sync",
        "--hide-scrollbars",
        "--mute-audio",
    ])
    .arg(format!("--remote-debugging-port={}", port))
    .arg(format!("--user-data-dir={}", tmp_profile.display()))
    .arg(format!("--window-size={},{}", w, h))
    .arg("about:blank")
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null());

    let local_job = crate::state::ScopedJob::new();
    let child = cmd
        .spawn()
        .map_err(|e| format!("Failed to start headless browser: {}", e))?;
    crate::state::attach_child_jobs(&child, local_job.as_ref());
    let mut guard = BrowserGuard {
        child,
        profile: tmp_profile,
        _job: local_job,
    };

    let deadline = Instant::now() + Duration::from_secs(30);
    let discover_deadline = (Instant::now() + Duration::from_secs(10)).min(deadline);
    let ws_path = discover_cdp_page_path(port, &mut guard.child, discover_deadline)?;
    let mut cdp = CdpClient::connect(port, &ws_path)?;

    cdp.call("Page.enable", json!({}), deadline)?;
    cdp.call(
        "Emulation.setDeviceMetricsOverride",
        json!({
            "width": w,
            "height": h,
            "deviceScaleFactor": 1,
            "mobile": false
        }),
        deadline,
    )?;
    cdp.load_fired = false;
    let nav = cdp.call("Page.navigate", json!({ "url": parsed.as_str() }), deadline)?;
    if let Some(err_text) = nav.get("errorText").and_then(|v| v.as_str()) {
        if !err_text.is_empty() {
            let _ = cdp.call(
                "Browser.close",
                json!({}),
                Instant::now() + Duration::from_secs(2),
            );
            return Err(format!("Page load failed: {}", err_text));
        }
    }

    let load_deadline = (Instant::now() + Duration::from_secs(15)).min(deadline);
    cdp.wait_for_load(load_deadline);
    std::thread::sleep(Duration::from_millis(350));

    let capture_res: Result<(), String> = (|| {
        if ext == "pdf" {
            let res = cdp.call(
                "Page.printToPDF",
                json!({ "printBackground": true, "preferCSSPageSize": true }),
                deadline,
            )?;
            let data_b64 = res
                .get("data")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Browser did not return PDF data".to_string())?;
            let pdf_bytes = B64_STD
                .decode(data_b64.as_bytes())
                .map_err(|e| format!("Failed to decode PDF bytes: {}", e))?;
            fs::write(&out_path, &pdf_bytes).map_err(|e| e.to_string())
        } else {
            let shot_params = if full_page {
                let metrics = cdp.call("Page.getLayoutMetrics", json!({}), deadline)?;
                let height_val = metrics
                    .pointer("/cssContentSize/height")
                    .or_else(|| metrics.pointer("/contentSize/height"))
                    .and_then(|v| v.as_f64())
                    .unwrap_or(h as f64);
                let full_h = (height_val.ceil() as u32).clamp(h, 16384);
                json!({
                    "format": "png",
                    "captureBeyondViewport": true,
                    "clip": {
                        "x": 0,
                        "y": 0,
                        "width": w,
                        "height": full_h,
                        "scale": 1
                    }
                })
            } else {
                json!({ "format": "png" })
            };
            let res = cdp.call("Page.captureScreenshot", shot_params, deadline)?;
            let data_b64 = res
                .get("data")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Browser did not return screenshot data".to_string())?;
            let png_bytes = B64_STD
                .decode(data_b64.as_bytes())
                .map_err(|e| format!("Failed to decode screenshot bytes: {}", e))?;
            if ext == "png" {
                fs::write(&out_path, &png_bytes).map_err(|e| e.to_string())
            } else {
                let img = image::load_from_memory(&png_bytes)
                    .map_err(|e| format!("Failed to decode screenshot image: {}", e))?;
                save_image_hq(&img, &out_path, &ext, 95)
            }
        }
    })();

    let _ = cdp.call(
        "Browser.close",
        json!({}),
        Instant::now() + Duration::from_secs(2),
    );
    drop(cdp);
    drop(guard);

    capture_res?;
    Ok(out_path)
}
