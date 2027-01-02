pub mod ai_ocr;
pub mod edit;
pub mod geometry;
pub mod optimize;
pub mod pdf_gif;
pub mod utilities;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::codecs::webp::WebPEncoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{
    DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Rgb,
    RgbImage,
};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

pub const MAX_CANVAS_DIM: u32 = 16_384;
pub const MAX_CANVAS_PIXELS: u64 = 64_000_000;

pub fn check_canvas_budget(w: u32, h: u32) -> Result<(), String> {
    if w == 0 || h == 0 {
        return Err("Image dimensions must be greater than 0.".into());
    }
    if w > MAX_CANVAS_DIM || h > MAX_CANVAS_DIM {
        return Err(format!(
            "Canvas size {}×{} exceeds the {} px dimension limit.",
            w, h, MAX_CANVAS_DIM
        ));
    }
    let pixels = (w as u64).saturating_mul(h as u64);
    if pixels > MAX_CANVAS_PIXELS {
        return Err(format!(
            "Canvas size {}×{} ({:.1} MP) exceeds the {:.0} MP safety limit.",
            w,
            h,
            pixels as f64 / 1_000_000.0,
            MAX_CANVAS_PIXELS as f64 / 1_000_000.0
        ));
    }
    Ok(())
}

pub fn check_cancel(cancel: Option<&Arc<AtomicBool>>) -> Result<(), String> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        Err("Cancelled".into())
    } else {
        Ok(())
    }
}

pub fn has_transparency(img: &DynamicImage) -> bool {
    match img {
        DynamicImage::ImageLuma8(_)
        | DynamicImage::ImageRgb8(_)
        | DynamicImage::ImageLuma16(_)
        | DynamicImage::ImageRgb16(_)
        | DynamicImage::ImageRgb32F(_) => false,
        DynamicImage::ImageLumaA8(b) => b.pixels().any(|p| p[1] < 255),
        DynamicImage::ImageRgba8(b) => b.pixels().any(|p| p[3] < 255),
        DynamicImage::ImageLumaA16(b) => b.pixels().any(|p| p[1] < u16::MAX),
        DynamicImage::ImageRgba16(b) => b.pixels().any(|p| p[3] < u16::MAX),
        DynamicImage::ImageRgba32F(b) => b.pixels().any(|p| p[3] < 1.0 - 1e-4),
        _ => img.to_rgba8().pixels().any(|p| p[3] < 255),
    }
}

pub fn resize_premultiplied(
    img: &DynamicImage,
    nw: u32,
    nh: u32,
    filter: FilterType,
) -> DynamicImage {
    let tw = nw.max(1);
    let th = nh.max(1);
    if img.width() == tw && img.height() == th {
        return img.clone();
    }
    if !has_transparency(img) {
        return img.resize_exact(tw, th, filter);
    }
    let mut pre = img.to_rgba8();
    for px in pre.pixels_mut() {
        let a = px[3] as u32;
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else if a < 255 {
            px[0] = ((px[0] as u32 * a + 127) / 255) as u8;
            px[1] = ((px[1] as u32 * a + 127) / 255) as u8;
            px[2] = ((px[2] as u32 * a + 127) / 255) as u8;
        }
    }
    let mut out = DynamicImage::ImageRgba8(pre)
        .resize_exact(tw, th, filter)
        .to_rgba8();
    for px in out.pixels_mut() {
        let a = px[3] as u32;
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else if a < 255 {
            px[0] = ((px[0] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[1] = ((px[1] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[2] = ((px[2] as u32 * 255 + a / 2) / a).min(255) as u8;
        }
    }
    DynamicImage::ImageRgba8(out)
}

pub fn blur_premultiplied_rgba(src: &image::RgbaImage, sigma: f32) -> image::RgbaImage {
    let alpha_present = src.pixels().any(|p| p[3] < 255);
    if !alpha_present {
        return image::imageops::fast_blur(src, sigma);
    }
    let mut pre = src.clone();
    for px in pre.pixels_mut() {
        let a = px[3] as u32;
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else if a < 255 {
            px[0] = ((px[0] as u32 * a + 127) / 255) as u8;
            px[1] = ((px[1] as u32 * a + 127) / 255) as u8;
            px[2] = ((px[2] as u32 * a + 127) / 255) as u8;
        }
    }
    let mut out = image::imageops::fast_blur(&pre, sigma);
    for px in out.pixels_mut() {
        let a = px[3] as u32;
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else if a < 255 {
            px[0] = ((px[0] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[1] = ((px[1] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[2] = ((px[2] as u32 * 255 + a / 2) / a).min(255) as u8;
        }
    }
    out
}

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
pub use crate::state::CREATE_NO_WINDOW;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolCategory {
    All,
    Optimize,
    ResizeCrop,
    Edit,
    PdfGif,
    Utilities,
    AiOcr,
}

impl ToolCategory {
    pub const ALL: &'static [ToolCategory] = &[
        ToolCategory::All,
        ToolCategory::Optimize,
        ToolCategory::ResizeCrop,
        ToolCategory::Edit,
        ToolCategory::PdfGif,
        ToolCategory::Utilities,
        ToolCategory::AiOcr,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Optimize => "Optimize",
            Self::ResizeCrop => "Resize & Crop",
            Self::Edit => "Edit",
            Self::PdfGif => "PDF & GIF",
            Self::Utilities => "Utilities",
            Self::AiOcr => "AI & OCR",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolId {
    // Optimize (2)
    Compress,
    ExifMetadata,
    // Resize & Crop (4)
    Resize,
    Crop,
    RotateStraighten,
    Combine,
    // Edit (4)
    TextWatermark,
    ContrastDuotone,
    BlurRedact,
    ScreenshotBeautifier,
    // PDF & GIF (3)
    ImagesToPdf,
    PdfImages,
    GifStudio,
    // Utilities (4)
    QrCode,
    Base64,
    ColorPicker,
    Compare,
    // AI & OCR (3)
    Ocr,
    RemoveBg,
    Upscale,
}

#[derive(Debug, Clone, Copy)]
pub struct ToolMeta {
    pub id: ToolId,
    pub title: &'static str,
    pub subtitle: &'static str,
    pub category: ToolCategory,
    pub badge: Option<&'static str>,
}

pub fn all_tools() -> &'static [ToolMeta] {
    &[
        // Optimize (2)
        ToolMeta {
            id: ToolId::Compress,
            title: "Compress & Optimize",
            subtitle: "Shrink JPG, PNG, WebP, GIF & SVG by quality or KB",
            category: ToolCategory::Optimize,
            badge: Some("Batch"),
        },
        ToolMeta {
            id: ToolId::ExifMetadata,
            title: "EXIF Metadata",
            subtitle: "Inspect tags or strip camera/GPS data",
            category: ToolCategory::Optimize,
            badge: Some("Privacy"),
        },
        // Resize & Crop (4)
        ToolMeta {
            id: ToolId::Resize,
            title: "Resize Image",
            subtitle: "Exact pixels, percent or social presets",
            category: ToolCategory::ResizeCrop,
            badge: Some("Batch"),
        },
        ToolMeta {
            id: ToolId::Crop,
            title: "Crop Image",
            subtitle: "Drag box with aspect lock or circle cut",
            category: ToolCategory::ResizeCrop,
            badge: Some("Canvas"),
        },
        ToolMeta {
            id: ToolId::RotateStraighten,
            title: "Rotate & Straighten",
            subtitle: "90° turns, flips and fine horizon leveling",
            category: ToolCategory::ResizeCrop,
            badge: Some("Batch"),
        },
        ToolMeta {
            id: ToolId::Combine,
            title: "Combine Images",
            subtitle: "Join horizontally, vertically or in a grid",
            category: ToolCategory::ResizeCrop,
            badge: Some("Multi"),
        },
        // Edit (4)
        ToolMeta {
            id: ToolId::TextWatermark,
            title: "Text & Watermark",
            subtitle: "Text captions, logo stamp or 90s film date",
            category: ToolCategory::Edit,
            badge: Some("Batch"),
        },
        ToolMeta {
            id: ToolId::ContrastDuotone,
            title: "Contrast & Duotone",
            subtitle: "Brightness, contrast, saturation & tone",
            category: ToolCategory::Edit,
            badge: Some("Live"),
        },
        ToolMeta {
            id: ToolId::BlurRedact,
            title: "Blur / Redact",
            subtitle: "Draw boxes to blur, pixelate or black out",
            category: ToolCategory::Edit,
            badge: Some("Canvas"),
        },
        ToolMeta {
            id: ToolId::ScreenshotBeautifier,
            title: "Screenshot Frame",
            subtitle: "Gradients, shadow, padding & window dots",
            category: ToolCategory::Edit,
            badge: Some("Live"),
        },
        // PDF & GIF (3)
        ToolMeta {
            id: ToolId::ImagesToPdf,
            title: "Merge Images to PDF",
            subtitle: "Combine ordered images into one PDF",
            category: ToolCategory::PdfGif,
            badge: Some("Multi"),
        },
        ToolMeta {
            id: ToolId::PdfImages,
            title: "PDF Images",
            subtitle: "Render pages at 150–300 DPI or extract embedded",
            category: ToolCategory::PdfGif,
            badge: Some("PDFium"),
        },
        ToolMeta {
            id: ToolId::GifStudio,
            title: "GIF Studio",
            subtitle: "Create GIF from images/video or extract frames",
            category: ToolCategory::PdfGif,
            badge: Some("Multi"),
        },
        // Utilities (4)
        ToolMeta {
            id: ToolId::QrCode,
            title: "QR Code",
            subtitle: "Custom colors & export PNG/JPG/SVG/PDF",
            category: ToolCategory::Utilities,
            badge: None,
        },
        ToolMeta {
            id: ToolId::Base64,
            title: "Image ↔ Base64",
            subtitle: "Encode Data URL/HTML/CSS or decode back",
            category: ToolCategory::Utilities,
            badge: None,
        },
        ToolMeta {
            id: ToolId::ColorPicker,
            title: "Color Picker",
            subtitle: "HEX/RGB/HSL, palette & WCAG contrast",
            category: ToolCategory::Utilities,
            badge: Some("Canvas"),
        },
        ToolMeta {
            id: ToolId::Compare,
            title: "Compare Images",
            subtitle: "Split slider, overlay & diff heatmap",
            category: ToolCategory::Utilities,
            badge: Some("Canvas"),
        },
        // AI & OCR (3)
        ToolMeta {
            id: ToolId::Ocr,
            title: "Image to Text",
            subtitle: "Native offline Windows OCR (0 MB extra)",
            category: ToolCategory::AiOcr,
            badge: Some("OCR"),
        },
        ToolMeta {
            id: ToolId::RemoveBg,
            title: "Remove Background",
            subtitle: "AI cutout (Fast 320px / HQ 1024px)",
            category: ToolCategory::AiOcr,
            badge: Some("Batch"),
        },
        ToolMeta {
            id: ToolId::Upscale,
            title: "Upscale 2x / 4x",
            subtitle: "Real-ESRGAN Vulkan GPU upscaling",
            category: ToolCategory::AiOcr,
            badge: Some("Batch"),
        },
    ]
}

pub fn tool_meta(id: ToolId) -> ToolMeta {
    *all_tools()
        .iter()
        .find(|m| m.id == id)
        .expect("every ToolId has metadata")
}

#[derive(Debug, Clone)]
pub struct PreviewBitmap {
    pub width: u32,
    pub height: u32,
    pub orig_width: u32,
    pub orig_height: u32,
    pub rgba: Vec<u8>,
}

pub fn open_gif_decoder_bounded(
    path: &Path,
) -> Result<image::codecs::gif::GifDecoder<std::io::BufReader<File>>, String> {
    let file = File::open(path).map_err(|e| format!("Failed to open GIF: {}", e))?;
    let mut dec = image::codecs::gif::GifDecoder::new(std::io::BufReader::new(file))
        .map_err(|e| format!("Invalid GIF file: {}", e))?;
    let (w, h) = dec.dimensions();
    check_canvas_budget(w, h)?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_CANVAS_DIM);
    limits.max_image_height = Some(MAX_CANVAS_DIM);
    // 64 MP × 3 internal buffers in image 0.25.10 GifFrameIterator (non_disposed + frame + composite).
    limits.max_alloc = Some(768 * 1024 * 1024);
    dec.set_limits(limits)
        .map_err(|e| format!("GIF exceeds safety limits: {}", e))?;
    Ok(dec)
}

pub fn make_preview(img: &DynamicImage, max_edge: u32) -> PreviewBitmap {
    let orig_width = img.width();
    let orig_height = img.height();
    let scaled = if orig_width > max_edge || orig_height > max_edge {
        let s = (max_edge as f32 / orig_width.max(orig_height).max(1) as f32).min(1.0);
        let nw = (orig_width as f32 * s).round().clamp(1.0, max_edge as f32) as u32;
        let nh = (orig_height as f32 * s).round().clamp(1.0, max_edge as f32) as u32;
        resize_premultiplied(img, nw, nh, FilterType::Triangle)
    } else {
        img.clone()
    };
    let rgba = scaled.to_rgba8();
    let (width, height) = rgba.dimensions();
    PreviewBitmap {
        width,
        height,
        orig_width,
        orig_height,
        rgba: rgba.into_raw(),
    }
}

pub fn sniff_special_image_ext(path: &Path) -> Option<&'static str> {
    use std::io::Read;
    let mut f = File::open(path).ok()?;
    let mut buf = [0u8; 1024];
    let n = f.read(&mut buf).ok()?;
    let head = &buf[..n];
    if n >= 12 && &head[4..8] == b"ftyp" {
        let box_len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let scan_end = box_len.clamp(12, n).min(64);
        let major = &head[8..12];
        if matches!(major, b"avif" | b"avis") {
            return Some("avif");
        }
        // Scan compatible brands (starting at offset 16, 4 bytes each) for avif/avis before generic mif1.
        let mut off = 16;
        while off + 4 <= scan_end {
            let b = &head[off..off + 4];
            if matches!(b, b"avif" | b"avis") {
                return Some("avif");
            }
            off += 4;
        }
        if matches!(major, b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1") {
            return Some("heic");
        }
    }
    let trimmed = std::str::from_utf8(head)
        .unwrap_or("")
        .trim_start_matches('\u{feff}')
        .trim_start();
    if trimmed.starts_with("<svg") || (trimmed.starts_with("<?xml") && trimmed.contains("<svg")) {
        return Some("svg");
    }
    None
}

fn has_standard_raster_magic(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut b = [0u8; 12];
    let Ok(n) = f.read(&mut b) else {
        return false;
    };
    (n >= 8 && &b[..8] == b"\x89PNG\r\n\x1a\n")
        || (n >= 3 && &b[..3] == b"\xFF\xD8\xFF")
        || (n >= 6 && (&b[..6] == b"GIF87a" || &b[..6] == b"GIF89a"))
        || (n >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP")
        || (n >= 2 && &b[..2] == b"BM")
}

pub fn load_image_oriented(path: &Path) -> Result<DynamicImage, String> {
    let ext_raw = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let ext = if let Some(sniffed) = sniff_special_image_ext(path) {
        sniffed.to_string()
    } else if has_standard_raster_magic(path) {
        // Trust actual magic bytes over misnamed .heic/.avif/.svg extensions.
        String::new()
    } else {
        ext_raw
    };

    if ext == "svg" {
        let bytes = fs::read(path).map_err(|e| format!("Failed to read SVG: {}", e))?;
        return utilities::rasterize_svg_to_image(&bytes, 1024);
    }

    if matches!(ext.as_str(), "heic" | "heif" | "avif") {
        let ffmpeg = crate::state::find_binary("ffmpeg")
            .ok_or_else(|| format!("FFmpeg is required to decode .{} images", ext))?;
        let tmp_png = std::env::temp_dir().join(format!("hustfy-img-{}.png", Uuid::new_v4()));
        let mut cmd = std::process::Command::new(&ffmpeg);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.args(["-y", "-i"])
            .arg(path)
            .args(["-map", "0:v:0", "-frames:v", "1"])
            .arg(&tmp_png);
        let output = match crate::state::run_command_with_timeout(
            &mut cmd,
            std::time::Duration::from_secs(60),
            "FFmpeg image decode",
        ) {
            Ok(o) => o,
            Err(e) => {
                let _ = fs::remove_file(&tmp_png);
                return Err(e);
            }
        };
        if !output.status.success() || !tmp_png.is_file() {
            let _ = fs::remove_file(&tmp_png);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let tail: String = stderr
                .lines()
                .rev()
                .take(3)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join(" | ");
            return Err(format!("Failed to decode .{}: {}", ext, tail));
        }
        let img_res = image::open(&tmp_png).map_err(|e| format!("Decoded image unreadable: {}", e));
        let _ = fs::remove_file(&tmp_png);
        return img_res;
    }

    let reader = ImageReader::open(path)
        .map_err(|e| format!("Failed to open image: {}", e))?
        .with_guessed_format()
        .map_err(|e| format!("Failed to detect image format: {}", e))?;
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| format!("Failed to decode image: {}", e))?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img =
        DynamicImage::from_decoder(decoder).map_err(|e| format!("Failed to decode image: {}", e))?;
    img.apply_orientation(orientation);
    Ok(img)
}

pub fn flatten_to_rgb_with_bg(img: &DynamicImage, bg: [u8; 3]) -> RgbImage {
    if let DynamicImage::ImageRgb8(rgb) = img {
        return rgb.clone();
    }
    if let DynamicImage::ImageLuma8(luma) = img {
        return DynamicImage::ImageLuma8(luma.clone()).to_rgb8();
    }
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut rgb = RgbImage::new(w, h);
    for (x, y, px) in rgba.enumerate_pixels() {
        let a = px[3];
        if a == 255 {
            rgb.put_pixel(x, y, Rgb([px[0], px[1], px[2]]));
        } else if a == 0 {
            rgb.put_pixel(x, y, Rgb(bg));
        } else {
            let af = a as f32 / 255.0;
            let inv = 1.0 - af;
            let r = (px[0] as f32 * af + bg[0] as f32 * inv).round().clamp(0.0, 255.0) as u8;
            let g = (px[1] as f32 * af + bg[1] as f32 * inv).round().clamp(0.0, 255.0) as u8;
            let b = (px[2] as f32 * af + bg[2] as f32 * inv).round().clamp(0.0, 255.0) as u8;
            rgb.put_pixel(x, y, Rgb([r, g, b]));
        }
    }
    rgb
}

pub fn flatten_to_rgb(img: &DynamicImage) -> RgbImage {
    flatten_to_rgb_with_bg(img, [255, 255, 255])
}

fn encode_png_with_mode(
    img: &DynamicImage,
    compression: CompressionType,
    filter: PngFilter,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    if has_transparency(img) {
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        let enc = PngEncoder::new_with_quality(&mut buf, compression, filter);
        enc.write_image(rgba.as_raw(), w, h, ExtendedColorType::Rgba8)
            .map_err(|e| format!("PNG encode failed: {}", e))?;
    } else {
        let rgb = flatten_to_rgb(img);
        let (w, h) = rgb.dimensions();
        let enc = PngEncoder::new_with_quality(&mut buf, compression, filter);
        enc.write_image(rgb.as_raw(), w, h, ExtendedColorType::Rgb8)
            .map_err(|e| format!("PNG encode failed: {}", e))?;
    }
    Ok(buf)
}

pub fn encode_png_fast(img: &DynamicImage) -> Result<Vec<u8>, String> {
    encode_png_with_mode(img, CompressionType::Fast, PngFilter::NoFilter)
}

pub fn encode_png_best(img: &DynamicImage) -> Result<Vec<u8>, String> {
    encode_png_with_mode(img, CompressionType::Best, PngFilter::Adaptive)
}

pub fn encode_image_bytes(img: &DynamicImage, ext: &str, quality: u8) -> Result<Vec<u8>, String> {
    let q = quality.clamp(1, 100);
    let mut buf = Vec::new();
    match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => {
            let rgb = flatten_to_rgb(img);
            let (w, h) = rgb.dimensions();
            let mut enc = JpegEncoder::new_with_quality(&mut buf, q);
            enc.encode(rgb.as_raw(), w, h, ExtendedColorType::Rgb8)
                .map_err(|e| format!("JPEG encode failed: {}", e))?;
        }
        "png" => {
            return encode_png_with_mode(img, CompressionType::Default, PngFilter::Adaptive);
        }
        "webp" => {
            if has_transparency(img) {
                let rgba = img.to_rgba8();
                let (w, h) = rgba.dimensions();
                // image 0.25's built-in WebP encoder is lossless-only.
                let enc = WebPEncoder::new_lossless(&mut buf);
                enc.encode(rgba.as_raw(), w, h, ExtendedColorType::Rgba8)
                    .map_err(|e| format!("WebP encode failed: {}", e))?;
            } else {
                let rgb = flatten_to_rgb(img);
                let (w, h) = rgb.dimensions();
                let enc = WebPEncoder::new_lossless(&mut buf);
                enc.encode(rgb.as_raw(), w, h, ExtendedColorType::Rgb8)
                    .map_err(|e| format!("WebP encode failed: {}", e))?;
            }
        }
        "bmp" => {
            let rgb = flatten_to_rgb(img);
            let mut cur = std::io::Cursor::new(&mut buf);
            DynamicImage::ImageRgb8(rgb)
                .write_to(&mut cur, ImageFormat::Bmp)
                .map_err(|e| format!("BMP encode failed: {}", e))?;
        }
        "tiff" | "tif" => {
            let mut cur = std::io::Cursor::new(&mut buf);
            if has_transparency(img) {
                DynamicImage::ImageRgba8(img.to_rgba8())
                    .write_to(&mut cur, ImageFormat::Tiff)
                    .map_err(|e| format!("TIFF encode failed: {}", e))?;
            } else {
                DynamicImage::ImageRgb8(flatten_to_rgb(img))
                    .write_to(&mut cur, ImageFormat::Tiff)
                    .map_err(|e| format!("TIFF encode failed: {}", e))?;
            }
        }
        "gif" => {
            let mut rgba = img.to_rgba8();
            geometry::clamp_gif_frame_alpha(rgba.as_mut());
            let mut cur = std::io::Cursor::new(&mut buf);
            DynamicImage::ImageRgba8(rgba)
                .write_to(&mut cur, ImageFormat::Gif)
                .map_err(|e| format!("GIF encode failed: {}", e))?;
        }
        "ico" => {
            let resized = if img.width() > 256 || img.height() > 256 {
                let s = (256.0 / img.width().max(img.height()).max(1) as f32).min(1.0);
                let nw = (img.width() as f32 * s).round().clamp(1.0, 256.0) as u32;
                let nh = (img.height() as f32 * s).round().clamp(1.0, 256.0) as u32;
                resize_premultiplied(img, nw, nh, FilterType::Lanczos3)
            } else {
                img.clone()
            };
            let mut cur = std::io::Cursor::new(&mut buf);
            DynamicImage::ImageRgba8(resized.to_rgba8())
                .write_to(&mut cur, ImageFormat::Ico)
                .map_err(|e| format!("ICO encode failed: {}", e))?;
        }
        other => return Err(format!("Unsupported output image format: {}", other)),
    }
    Ok(buf)
}

pub fn save_image_format_cancel(
    img: &DynamicImage,
    out_path: &Path,
    ext: &str,
    quality: u8,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<(), String> {
    check_cancel(cancel)?;
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let ext_lower = ext.trim_start_matches('.').to_ascii_lowercase();
    if ext_lower == "webp" && quality < 100 {
        let ffmpeg = crate::state::find_binary("ffmpeg").ok_or_else(|| {
            "Lossy WebP encoding requires FFmpeg with libwebp. Install FFmpeg in Settings → Updates or set quality to 100 (lossless).".to_string()
        })?;
        let tmp_png = std::env::temp_dir().join(format!("hustfy-webp-{}.png", Uuid::new_v4()));
        let tmp_out = std::env::temp_dir().join(format!("hustfy-webp-out-{}.webp", Uuid::new_v4()));
        let png_bytes = encode_png_fast(img)?;
        if let Err(e) = fs::write(&tmp_png, png_bytes) {
            let _ = fs::remove_file(&tmp_png);
            return Err(e.to_string());
        }
        let q = quality.clamp(10, 99).to_string();
        let mut cmd = std::process::Command::new(&ffmpeg);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.args(["-y", "-i"])
            .arg(&tmp_png)
            .args(["-c:v", "libwebp", "-quality", &q])
            .arg(&tmp_out);
        let res = crate::state::run_command_with_timeout_cancel(
            &mut cmd,
            std::time::Duration::from_secs(60),
            "FFmpeg WebP",
            cancel,
        );
        let _ = fs::remove_file(&tmp_png);
        match res {
            Err(e) => {
                let _ = fs::remove_file(&tmp_out);
                return Err(e);
            }
            Ok(out) if out.status.success() && tmp_out.is_file() => {
                let bytes = fs::read(&tmp_out).map_err(|e| e.to_string())?;
                let _ = fs::remove_file(&tmp_out);
                if !bytes.is_empty() {
                    return crate::state::write_file_atomic(out_path, &bytes);
                }
                return Err("FFmpeg libwebp produced an empty WebP file.".into());
            }
            Ok(out) => {
                let _ = fs::remove_file(&tmp_out);
                let stderr = String::from_utf8_lossy(&out.stderr);
                let tail = stderr
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("libwebp encoding failed");
                return Err(format!("Lossy WebP failed: {}", tail.trim()));
            }
        }
    }
    check_cancel(cancel)?;
    let bytes = encode_image_bytes(img, &ext_lower, quality)?;
    crate::state::write_file_atomic(out_path, &bytes)
}

pub fn save_image_format(
    img: &DynamicImage,
    out_path: &Path,
    ext: &str,
    quality: u8,
) -> Result<(), String> {
    save_image_format_cancel(img, out_path, ext, quality, None)
}

/// Saves non-compression outputs losslessly for PNG/WebP/BMP/TIFF and at `jpg_quality` for JPEG.
pub fn save_image_hq_cancel(
    img: &DynamicImage,
    out_path: &Path,
    ext: &str,
    jpg_quality: u8,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<(), String> {
    let clean = ext.trim_start_matches('.').to_ascii_lowercase();
    let q = if clean == "webp" { 100 } else { jpg_quality };
    save_image_format_cancel(img, out_path, &clean, q, cancel)
}

pub fn save_image_hq(
    img: &DynamicImage,
    out_path: &Path,
    ext: &str,
    jpg_quality: u8,
) -> Result<(), String> {
    save_image_hq_cancel(img, out_path, ext, jpg_quality, None)
}

pub fn image_output_path(dir: &Path, stem: &str, suffix: &str, ext: &str) -> PathBuf {
    let clean_stem = crate::state::sanitize_windows_stem(stem, "image");
    let base = if suffix.is_empty() {
        clean_stem
    } else {
        crate::state::sanitize_windows_stem(&format!("{}_{}", clean_stem, suffix), "image")
    };
    let clean_ext = ext.trim_start_matches('.').to_ascii_lowercase();
    let mut candidate = dir.join(format!("{}.{}", base, clean_ext));
    if candidate.exists() {
        let mut found = None;
        for i in 1..1000 {
            let next = dir.join(format!("{} ({}).{}", base, i, clean_ext));
            if !next.exists() {
                found = Some(next);
                break;
            }
        }
        candidate = found.unwrap_or_else(|| {
            let short = &Uuid::new_v4().to_string()[..8];
            dir.join(format!("{} ({}).{}", base, short, clean_ext))
        });
    }
    candidate
}

pub fn source_stem(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("image")
        .to_string()
}

pub fn create_zip_from_entries(out_zip: &Path, entries: Vec<(String, Vec<u8>)>) -> Result<(), String> {
    if let Some(parent) = out_zip.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp_zip = out_zip
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".hustfy-{}.zip.tmp", Uuid::new_v4()));
    let write_res = (|| -> Result<(), String> {
        let file = File::create(&tmp_zip).map_err(|e| format!("Failed to create ZIP: {}", e))?;
        let mut zip = ZipWriter::new(file);
        for (name, data) in entries {
            let ext = Path::new(&name)
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let method = if matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp" | "gif") {
                CompressionMethod::Stored
            } else {
                CompressionMethod::Deflated
            };
            let opts = SimpleFileOptions::default().compression_method(method);
            zip.start_file(&name, opts).map_err(|e| e.to_string())?;
            zip.write_all(&data).map_err(|e| e.to_string())?;
        }
        zip.finish().map_err(|e| e.to_string())?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_zip);
        return Err(e);
    }
    crate::state::replace_file_atomic(&tmp_zip, out_zip)
}

#[cfg(windows)]
pub fn clipboard_has_image() -> bool {
    use windows::Win32::System::DataExchange::IsClipboardFormatAvailable;
    unsafe { IsClipboardFormatAvailable(17).is_ok() || IsClipboardFormatAvailable(8).is_ok() }
}

#[cfg(not(windows))]
pub fn clipboard_has_image() -> bool {
    false
}

#[cfg(windows)]
pub fn clipboard_has_text() -> bool {
    use windows::Win32::System::DataExchange::IsClipboardFormatAvailable;
    // CF_UNICODETEXT (13)
    unsafe { IsClipboardFormatAvailable(13).is_ok() }
}

#[cfg(not(windows))]
pub fn clipboard_has_text() -> bool {
    false
}

pub(crate) fn compute_dib_pixel_offset(hdr_size: u32, bpp: u16, compression: u32, clr_used: u32) -> u32 {
    // BI_BITFIELDS (3) = 3 DWORD masks (12B), BI_ALPHABITFIELDS (6) = 4 DWORD masks (16B) on 40-byte header.
    let mask_bytes = if hdr_size == 40 {
        match compression {
            3 => 12u32,
            6 => 16u32,
            _ => 0u32,
        }
    } else {
        0u32
    };
    let palette_bytes = if clr_used > 0 {
        clr_used.saturating_mul(4)
    } else if (1..=8).contains(&bpp) {
        (1u32 << bpp) * 4
    } else {
        0
    };
    14u32
        .saturating_add(hdr_size)
        .saturating_add(mask_bytes)
        .saturating_add(palette_bytes)
}

#[cfg(windows)]
pub fn read_clipboard_image() -> Result<DynamicImage, String> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    const CF_DIB: u32 = 8;
    const CF_DIBV5: u32 = 17;

    struct ClipGuard;
    impl Drop for ClipGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    unsafe {
        OpenClipboard(None).map_err(|_| "Clipboard is busy; try again.".to_string())?;
        let _guard = ClipGuard;
        let fmt = if IsClipboardFormatAvailable(CF_DIBV5).is_ok() {
            CF_DIBV5
        } else if IsClipboardFormatAvailable(CF_DIB).is_ok() {
            CF_DIB
        } else {
            return Err("Clipboard does not contain an image.".into());
        };
        let handle = GetClipboardData(fmt).map_err(|_| "Failed to read clipboard image.".to_string())?;
        let hmem = windows::Win32::Foundation::HGLOBAL(handle.0);
        let size = GlobalSize(hmem);
        if !(40..=128 * 1024 * 1024).contains(&size) {
            return Err("Clipboard image is invalid or too large.".into());
        }
        let ptr = GlobalLock(hmem) as *const u8;
        if ptr.is_null() {
            return Err("Failed to lock clipboard memory.".into());
        }
        let dib = std::slice::from_raw_parts(ptr, size).to_vec();
        let _ = GlobalUnlock(hmem);
        let _ = HANDLE(handle.0);

        // Wrap raw DIB inside a BMP file header so `image` decodes BITMAPINFOHEADER & BITMAPV5HEADER cleanly.
        let hdr_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]);
        if hdr_size < 40 || hdr_size as usize > dib.len() {
            return Err("Unsupported clipboard DIB header.".into());
        }
        let bpp = u16::from_le_bytes([dib[14], dib[15]]);
        let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);
        let clr_used = if dib.len() >= 36 {
            u32::from_le_bytes([dib[32], dib[33], dib[34], dib[35]])
        } else {
            0
        };
        let pixel_offset = compute_dib_pixel_offset(hdr_size, bpp, compression, clr_used);
        let file_size = 14u32.saturating_add(dib.len().min(u32::MAX as usize) as u32);
        let mut bmp = Vec::with_capacity(14 + dib.len());
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&file_size.to_le_bytes());
        bmp.extend_from_slice(&[0, 0, 0, 0]);
        bmp.extend_from_slice(&pixel_offset.to_le_bytes());
        bmp.extend_from_slice(&dib);
        image::load_from_memory_with_format(&bmp, ImageFormat::Bmp)
            .map_err(|e| format!("Failed to decode clipboard image: {}", e))
    }
}

#[cfg(not(windows))]
pub fn read_clipboard_image() -> Result<DynamicImage, String> {
    Err("Clipboard image paste is currently supported on Windows only.".into())
}

#[cfg(windows)]
pub fn write_clipboard_image(img: &DynamicImage) -> Result<(), String> {
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    const CF_DIB: u32 = 8;
    let rgb = flatten_to_rgb(img);
    let (w, h) = rgb.dimensions();
    if w == 0 || h == 0 {
        return Err("Cannot copy empty image.".into());
    }
    let stride = (w as usize * 3).div_ceil(4) * 4;
    let pixel_bytes = stride
        .checked_mul(h as usize)
        .ok_or_else(|| "Image too large for clipboard.".to_string())?;
    let total = 40usize
        .checked_add(pixel_bytes)
        .ok_or_else(|| "Image too large for clipboard.".to_string())?;
    if total > 128 * 1024 * 1024 {
        return Err("Image too large for clipboard (>128 MB).".into());
    }

    let mut dib = vec![0u8; total];
    dib[0..4].copy_from_slice(&40u32.to_le_bytes());
    dib[4..8].copy_from_slice(&(w as i32).to_le_bytes());
    dib[8..12].copy_from_slice(&(h as i32).to_le_bytes()); // bottom-up BGR
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&24u16.to_le_bytes());
    dib[20..24].copy_from_slice(&(pixel_bytes as u32).to_le_bytes());
    let raw = rgb.as_raw();
    for y in 0..h as usize {
        let src_y = h as usize - 1 - y;
        let dst_off = 40 + y * stride;
        let src_off = src_y * w as usize * 3;
        for x in 0..w as usize {
            dib[dst_off + x * 3] = raw[src_off + x * 3 + 2];
            dib[dst_off + x * 3 + 1] = raw[src_off + x * 3 + 1];
            dib[dst_off + x * 3 + 2] = raw[src_off + x * 3];
        }
    }

    struct ClipGuard;
    impl Drop for ClipGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    unsafe {
        let hmem: HGLOBAL =
            GlobalAlloc(GMEM_MOVEABLE, total).map_err(|e| format!("GlobalAlloc failed: {}", e))?;
        let ptr = GlobalLock(hmem) as *mut u8;
        if ptr.is_null() {
            let _ = GlobalFree(hmem);
            return Err("Failed to lock clipboard memory.".into());
        }
        std::ptr::copy_nonoverlapping(dib.as_ptr(), ptr, total);
        let _ = GlobalUnlock(hmem);
        if OpenClipboard(None).is_err() {
            let _ = GlobalFree(hmem);
            return Err("Clipboard is busy; try again.".into());
        }
        let _guard = ClipGuard;
        let _ = EmptyClipboard();
        if SetClipboardData(CF_DIB, HANDLE(hmem.0)).is_err() {
            let _ = GlobalFree(hmem);
            return Err("Failed to place image on clipboard.".into());
        }
        // Also place registered "PNG" format when transparent so alpha cutouts survive paste into Discord/Figma/etc.
        if has_transparency(img) {
            if let Ok(png_bytes) = encode_png_fast(img) {
                let fmt_name: Vec<u16> = "PNG\0".encode_utf16().collect();
                let png_fmt = windows::Win32::System::DataExchange::RegisterClipboardFormatW(
                    windows::core::PCWSTR(fmt_name.as_ptr()),
                );
                if png_fmt != 0 {
                    if let Ok(phmem) = GlobalAlloc(GMEM_MOVEABLE, png_bytes.len()) {
                        let pptr = GlobalLock(phmem) as *mut u8;
                        if !pptr.is_null() {
                            std::ptr::copy_nonoverlapping(png_bytes.as_ptr(), pptr, png_bytes.len());
                            let _ = GlobalUnlock(phmem);
                            if SetClipboardData(png_fmt, HANDLE(phmem.0)).is_err() {
                                let _ = GlobalFree(phmem);
                            }
                        } else {
                            let _ = GlobalFree(phmem);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn write_clipboard_image(_img: &DynamicImage) -> Result<(), String> {
    Err("Clipboard image copy is currently supported on Windows only.".into())
}

pub fn parse_hex_color(hex: &str, fallback: [u8; 3]) -> [u8; 3] {
    let s = hex.trim().trim_start_matches('#');
    if !s.is_ascii() {
        return fallback;
    }
    if s.len() == 6 {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&s[0..2], 16),
            u8::from_str_radix(&s[2..4], 16),
            u8::from_str_radix(&s[4..6], 16),
        ) {
            return [r, g, b];
        }
    } else if s.len() == 3 {
        let chars: Vec<char> = s.chars().collect();
        let expand = |c: char| format!("{}{}", c, c);
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&expand(chars[0]), 16),
            u8::from_str_radix(&expand(chars[1]), 16),
            u8::from_str_radix(&expand(chars[2]), 16),
        ) {
            return [r, g, b];
        }
    }
    fallback
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba, RgbaImage};
    use std::io::Read;
    use tempfile::tempdir;
    use zip::ZipArchive;

    fn make_sample_png(dir: &Path, name: &str, w: u32, h: u32) -> PathBuf {
        let path = dir.join(name);
        let img = ImageBuffer::from_fn(w, h, |x, y| {
            let r = ((x * 255) / w.max(1)) as u8;
            let g = ((y * 255) / h.max(1)) as u8;
            let b = (((x + y) * 127) / (w + h).max(1)) as u8;
            Rgba([r, g, b, 255])
        });
        img.save(&path).unwrap();
        path
    }

    fn make_sample_gif(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        let mut file = File::create(&path).unwrap();
        let mut enc = gif::Encoder::new(&mut file, 64, 64, &[]).unwrap();
        enc.set_repeat(gif::Repeat::Infinite).unwrap();
        for c in [[255u8, 40, 40, 255], [40, 200, 255, 255], [50, 220, 90, 255]] {
            let mut px = c.repeat(64 * 64);
            let mut fr = gif::Frame::from_rgba_speed(64, 64, &mut px, 10);
            fr.delay = 10;
            enc.write_frame(&fr).unwrap();
        }
        drop(enc);
        path
    }

    #[test]
    fn optimize_tools_compress_reduce_gif_svg_and_exif() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("out");
        let src_png = make_sample_png(dir.path(), "grad.png", 320, 240);
        let src_jpg = dir.path().join("photo.jpg");
        image::open(&src_png).unwrap().to_rgb8().save(&src_jpg).unwrap();

        let c_jpg = optimize::compress_image(&src_jpg, &out, Some("jpg"), 70).unwrap();
        assert!(c_jpg.output_path.is_file() && c_jpg.output_bytes > 0);
        let c_png = optimize::compress_image(&src_png, &out, Some("png"), 60).unwrap();
        assert!(c_png.output_path.is_file() && c_png.output_bytes > 0);
        let c_webp = optimize::compress_image(&src_png, &out, Some("webp"), 100).unwrap();
        assert!(c_webp.output_path.is_file() && c_webp.output_bytes > 0);

        let reduced = optimize::reduce_jpg_to_kb(&src_png, &out, 15).unwrap();
        assert!(reduced.output_bytes <= 15 * 1024 + 512, "got {} bytes", reduced.output_bytes);

        let src_gif = make_sample_gif(dir.path(), "anim.gif");
        let c_gif = optimize::compress_gif(&src_gif, &out, 64, 75).unwrap();
        assert!(
            c_gif.detail.starts_with("3 frames") || c_gif.detail.contains("64 colors"),
            "detail={}",
            c_gif.detail
        );
        let gif_dec = image::codecs::gif::GifDecoder::new(std::io::BufReader::new(
            File::open(&c_gif.output_path).unwrap(),
        ))
        .unwrap();
        let out_frames: Vec<_> =
            image::AnimationDecoder::into_frames(gif_dec).collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(out_frames.len(), 3, "compressed GIF must keep 3 frames");

        let svg_path = dir.path().join("raw.svg");
        fs::write(
            &svg_path,
            "<!-- comment -->\n<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\" inkscape:label=\"x\">\n  <metadata><foo/></metadata>\n  <rect width=\"10\" height=\"10\" fill=\"#000\"/>\n</svg>",
        )
        .unwrap();
        let c_svg = optimize::compress_svg(&svg_path, &out).unwrap();
        let min_txt = fs::read_to_string(&c_svg.output_path).unwrap();
        assert!(c_svg.output_bytes < c_svg.original_bytes);
        assert!(!min_txt.contains("comment") && !min_txt.contains("inkscape:"));

        let svg_text = dir.path().join("text.svg");
        fs::write(
            &svg_text,
            "<svg xmlns=\"http://www.w3.org/2000/svg\"><text>Hello <tspan>World</tspan></text></svg>",
        )
        .unwrap();
        let c_text = optimize::compress_svg(&svg_text, &out).unwrap();
        let min_text = fs::read_to_string(&c_text.output_path).unwrap();
        assert!(min_text.contains("Hello <tspan>"), "lost text space: {}", min_text);

        let meta_rows = optimize::read_exif_metadata(&src_png).unwrap();
        assert!(meta_rows.iter().any(|(k, _)| k == "Dimensions"));
        let stripped = optimize::strip_exif_metadata(&src_jpg, &out).unwrap();
        assert!(stripped.is_file());
    }

    #[test]
    fn geometry_tools_resize_crop_rotate_straighten_split_combine() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("out");
        let p1 = make_sample_png(dir.path(), "a.png", 200, 100);
        let p2 = make_sample_png(dir.path(), "b.png", 100, 100);

        let resized = geometry::resize_image(&p1, &out, Some(100), None, true, None, Some("png")).unwrap();
        let ri = image::open(&resized).unwrap();
        assert_eq!((ri.width(), ri.height()), (100, 50));

        let src_gif = make_sample_gif(dir.path(), "g.gif");
        let resized_gif = geometry::resize_image(&src_gif, &out, Some(32), Some(32), true, None, Some("gif")).unwrap();
        assert!(resized_gif.is_file());

        let circle = geometry::crop_image(&p2, &out, 0.0, 0.0, 1.0, 1.0, true, "png").unwrap();
        let ci = image::open(&circle).unwrap().to_rgba8();
        assert_eq!(ci.get_pixel(0, 0).0[3], 0, "circle corner must be transparent");
        assert!(ci.get_pixel(50, 50).0[3] > 200, "circle center must be opaque");

        let rot = geometry::rotate_flip_image(&p1, &out, 90, true, false, Some("png")).unwrap();
        let roti = image::open(&rot).unwrap();
        assert_eq!((roti.width(), roti.height()), (100, 200));

        let str_p = geometry::straighten_image(&p1, &out, 12.0, true, "png").unwrap();
        let stri = image::open(&str_p).unwrap();
        assert!(stri.width() > 50 && stri.height() > 20);

        let comb_h = geometry::combine_images(&[p1.clone(), p2.clone()], &out, geometry::CombineLayout::Horizontal, 10, [255, 255, 255, 255], "png").unwrap();
        let ch_img = image::open(&comb_h).unwrap();
        assert_eq!((ch_img.width(), ch_img.height()), (310, 100));

        let comb_v = geometry::combine_images(&[p1.clone(), p2.clone()], &out, geometry::CombineLayout::Vertical, 10, [255, 255, 255, 255], "png").unwrap();
        let cv_img = image::open(&comb_v).unwrap();
        assert_eq!((cv_img.width(), cv_img.height()), (200, 210));
    }

    #[test]
    fn edit_tools_watermark_text_date_tone_redact_beautify_pixel() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("out");
        let p = make_sample_png(dir.path(), "edit.png", 240, 180);
        let logo = make_sample_png(dir.path(), "logo.png", 40, 40);

        let wm_t = edit::watermark_image(
            &p,
            &out,
            &edit::WatermarkMode::Text("HUSTFY".into()),
            0.7,
            8.0,
            edit::WatermarkPos::BottomRight,
            [255, 255, 255],
            "png",
        )
        .unwrap();
        assert!(wm_t.is_file());

        let wm_l = edit::watermark_image(
            &p,
            &out,
            &edit::WatermarkMode::Logo(logo),
            0.8,
            15.0,
            edit::WatermarkPos::Tiled,
            [255, 255, 255],
            "png",
        )
        .unwrap();
        assert!(wm_l.is_file());

        let txt = edit::add_text_to_image(&p, &out, "Hello", 28.0, [255, 255, 255], 0.5, 0.5, true, "png").unwrap();
        assert!(txt.is_file());

        let dt = edit::add_date_stamp(&p, &out, None, edit::DateStampStyle::Film90s, edit::WatermarkPos::BottomRight, "png").unwrap();
        assert!(dt.is_file());

        let tone = edit::adjust_contrast_duotone(&p, &out, 0.1, 0.2, -0.3, Some(([10, 10, 20], [240, 230, 200])), "png").unwrap();
        assert!(tone.is_file());

        let orig_img = image::open(&p).unwrap().to_rgba8();
        let redacted = edit::apply_redactions(
            &p,
            &out,
            &[edit::RedactBox {
                x: 0.25,
                y: 0.25,
                w: 0.5,
                h: 0.5,
                kind: edit::RedactKind::BlackBox,
                strength: 12,
            }],
            "png",
        )
        .unwrap();
        let red_img = image::open(&redacted).unwrap().to_rgba8();
        assert_eq!(red_img.get_pixel(120, 90).0, [0, 0, 0, 255]);
        assert_eq!(red_img.get_pixel(0, 0).0, orig_img.get_pixel(0, 0).0);

        let framed = edit::beautify_screenshot(&p, &out, 32, 12, true, true, edit::BeautifyBg::Ocean, "png").unwrap();
        let fi = image::open(&framed).unwrap();
        assert_eq!((fi.width(), fi.height()), (240 + 64, 180 + 34 + 64));
    }

    #[test]
    fn pdf_gif_and_pdfium_roundtrip() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("out");
        let p1 = make_sample_png(dir.path(), "p1.png", 160, 120);
        let p2 = make_sample_png(dir.path(), "p2.png", 120, 160);

        let pdf = pdf_gif::images_to_pdf(&[p1.clone(), p2.clone()], &out, pdf_gif::PdfPageMode::A4, 24.0).unwrap();
        assert!(fs::read(&pdf).unwrap().starts_with(b"%PDF-"));

        let extracted_zip = pdf_gif::extract_images_from_pdf(&pdf, &out).unwrap();
        let za = ZipArchive::new(File::open(&extracted_zip).unwrap()).unwrap();
        assert_eq!(za.len(), 2, "expected 2 embedded images");

        let gif_out = pdf_gif::make_gif(&[p1, p2], &out, 5, 160).unwrap();
        let frames_zip = pdf_gif::extract_gif_frames(&gif_out, &out, "png").unwrap();
        let fza = ZipArchive::new(File::open(&frames_zip).unwrap()).unwrap();
        assert_eq!(fza.len(), 2);

        if pdf_gif::find_pdfium_dll().is_some() {
            let (pages, bmp) = pdf_gif::pdf_preview_page1(&pdf).unwrap();
            assert_eq!(pages, 2);
            assert!(bmp.width > 50 && bmp.height > 50 && !bmp.rgba.is_empty());

            let rendered = pdf_gif::pdf_to_images(&pdf, &out, "1-2", 100, "png", false).unwrap();
            assert_eq!(rendered.len(), 2);
            for rp in rendered {
                let im = image::open(&rp).unwrap();
                assert!(im.width() > 50 && im.height() > 50);
            }

            let zipped = pdf_gif::pdf_to_images(&pdf, &out, "1-2", 100, "png", true).unwrap();
            assert_eq!(zipped.len(), 1);
            let pza = ZipArchive::new(File::open(&zipped[0]).unwrap()).unwrap();
            assert_eq!(pza.len(), 2);
        }
    }

    #[test]
    fn rotate_flip_handles_svg_original_and_qr_preview_and_url_capture() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("out");

        let svg_in = dir.path().join("shape.svg");
        fs::write(
            &svg_in,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="80" height="40"><rect width="80" height="40" fill="#111111"/></svg>"##,
        )
        .unwrap();
        let rot = geometry::rotate_flip_image(&svg_in, &out, 90, false, false, Some("original")).unwrap();
        assert_eq!(rot.extension().and_then(|s| s.to_str()), Some("png"));
        let ri = image::open(&rot).unwrap();
        assert!(ri.height() > ri.width(), "90° rotation should swap orientation");

        let qr_bmp = utilities::render_qr_preview("hustfy-v113", "#111111", "#FFFFFF").unwrap();
        assert!(qr_bmp.width >= 300 && !qr_bmp.rgba.is_empty());
    }

    #[test]
    fn utilities_qr_b64_favicon_color_compare_svg() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("out");
        let p1 = make_sample_png(dir.path(), "u1.png", 128, 128);

        let (qr_png, bmp) = utilities::generate_qr_code("https://github.com/hngoos/hustfy", &out, "#111111", "#FFFFFF", 256, "png").unwrap();
        let (qr_svg, _) = utilities::generate_qr_code("hustfy", &out, "#000000", "#FFFFFF", 256, "svg").unwrap();
        let (qr_pdf, _) = utilities::generate_qr_code("hustfy", &out, "#000000", "#FFFFFF", 256, "pdf").unwrap();
        assert!(qr_png.is_file() && bmp.width >= 200);
        assert!(fs::read_to_string(&qr_svg).unwrap().contains("<svg"));
        assert!(fs::read(&qr_pdf).unwrap().starts_with(b"%PDF-"));

        let data_url = utilities::encode_image_base64(&p1, utilities::Base64Format::DataUrl).unwrap();
        assert!(data_url.starts_with("data:image/png;base64,"));
        let decoded = utilities::decode_base64_to_image(&data_url, &out).unwrap();
        assert_eq!(fs::read(&decoded).unwrap(), fs::read(&p1).unwrap());
        let huge = "A".repeat(44 * 1024 * 1024 + 8);
        assert!(utilities::decode_base64_to_image(&huge, &out).is_err());

        let ico = utilities::generate_favicon_ico(&p1, &out, false).unwrap();
        let ico_bytes = fs::read(&ico).unwrap();
        assert_eq!(u16::from_le_bytes([ico_bytes[4], ico_bytes[5]]), 6);
        let pack = utilities::generate_favicon_ico(&p1, &out, true).unwrap();
        let pza = ZipArchive::new(File::open(&pack).unwrap()).unwrap();
        assert!(pza.len() >= 6);

        let contrast = utilities::wcag_contrast([0, 0, 0], [255, 255, 255]);
        assert!((contrast - 21.0).abs() < 0.05, "contrast={}", contrast);
        let im = image::open(&p1).unwrap();
        let sample = utilities::sample_color_at(&im, 0.5, 0.5);
        assert!(sample.hex.starts_with('#') && sample.hex.len() == 7);
        assert!(!utilities::extract_dominant_palette(&im, 6).is_empty());

        let (_, sim_same) = utilities::compare_images_diff(&im, &im);
        assert!(sim_same > 99.9, "sim_same={}", sim_same);
        let white = DynamicImage::ImageRgba8(RgbaImage::from_pixel(128, 128, Rgba([255, 255, 255, 255])));
        let (_, sim_diff) = utilities::compare_images_diff(&im, &white);
        assert!(sim_diff < 90.0, "sim_diff={}", sim_diff);

        let traced = utilities::raster_to_svg(&p1, &out, true, 5).unwrap();
        let svg_bytes = fs::read(&traced).unwrap();
        assert!(String::from_utf8_lossy(&svg_bytes).contains("<svg"));
        let raster_back = utilities::rasterize_svg_to_image(&svg_bytes, 256).unwrap();
        assert!(raster_back.width() >= 128);

        let wide = make_sample_png(dir.path(), "wide.png", 2400, 600);
        let wide_svg = utilities::raster_to_svg(&wide, &out, false, 4).unwrap();
        let wide_txt = fs::read_to_string(&wide_svg).unwrap();
        assert!(wide_txt.contains("width=\"2048\""), "expected capped width 2048: {}", &wide_txt[..wide_txt.len().min(200)]);
    }

    #[test]
    fn windows_ocr_recognizes_clean_text_image() {
        if !cfg!(windows) {
            return;
        }
        let dir = tempdir().unwrap();
        let mut canvas = RgbaImage::from_pixel(520, 140, Rgba([255, 255, 255, 255]));
        edit::draw_text_rgba(&mut canvas, "HUSTFY", 60, 32, 84.0, [0, 0, 0, 255], false, None);
        let path = dir.path().join("ocr_test.png");
        canvas.save(&path).unwrap();

        let text = ai_ocr::run_windows_ocr(&path, Some("en-US")).unwrap();
        assert!(
            text.to_ascii_uppercase().contains("HUSTFY"),
            "OCR output did not contain HUSTFY: {:?}",
            text
        );
    }

    #[test]
    fn quality_lossless_webp_pdf_and_bicubic_straighten() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("out");
        let src_png = make_sample_png(dir.path(), "hq.png", 128, 96);
        let orig = image::open(&src_png).unwrap();

        // save_image_hq writes lossless WebP (bit-exact round-trip).
        let webp_out = out.join("lossless.webp");
        save_image_hq(&orig, &webp_out, "webp", 82).unwrap();
        assert_eq!(image::open(&webp_out).unwrap().to_rgba8(), orig.to_rgba8());

        // images_to_pdf embeds PNG losslessly (FlateDecode -> image_001.png).
        let pdf_png = pdf_gif::images_to_pdf(
            std::slice::from_ref(&src_png),
            &out,
            pdf_gif::PdfPageMode::Fit,
            0.0,
        )
        .unwrap();
        let zip_png = pdf_gif::extract_images_from_pdf(&pdf_png, &out).unwrap();
        let mut za_png = ZipArchive::new(File::open(&zip_png).unwrap()).unwrap();
        assert_eq!(za_png.len(), 1);
        let mut entry_png = za_png.by_index(0).unwrap();
        assert!(entry_png.name().ends_with(".png"), "name={}", entry_png.name());
        let mut extracted_png = Vec::new();
        entry_png.read_to_end(&mut extracted_png).unwrap();
        let decoded_pdf_png = image::load_from_memory(&extracted_png).unwrap().to_rgb8();
        assert_eq!(decoded_pdf_png, orig.to_rgb8());

        // images_to_pdf embeds unrotated JPG bit-exact (zero re-encode).
        let src_jpg = dir.path().join("raw.jpg");
        let mut jpg_bytes = Vec::new();
        let mut jenc = JpegEncoder::new_with_quality(&mut jpg_bytes, 90);
        let rgb = orig.to_rgb8();
        jenc.encode(rgb.as_raw(), rgb.width(), rgb.height(), ExtendedColorType::Rgb8)
            .unwrap();
        fs::write(&src_jpg, &jpg_bytes).unwrap();
        let pdf_jpg = pdf_gif::images_to_pdf(
            std::slice::from_ref(&src_jpg),
            &out,
            pdf_gif::PdfPageMode::Fit,
            0.0,
        )
        .unwrap();
        let zip_jpg = pdf_gif::extract_images_from_pdf(&pdf_jpg, &out).unwrap();
        let mut za_jpg = ZipArchive::new(File::open(&zip_jpg).unwrap()).unwrap();
        assert_eq!(za_jpg.len(), 1);
        let mut entry_jpg = za_jpg.by_index(0).unwrap();
        assert!(entry_jpg.name().ends_with(".jpg"), "name={}", entry_jpg.name());
        let mut extracted_jpg = Vec::new();
        entry_jpg.read_to_end(&mut extracted_jpg).unwrap();
        assert_eq!(extracted_jpg, jpg_bytes, "JPG inside PDF must be bit-exact");

        // Catmull-Rom bicubic straighten stays sharp on high-contrast stripes.
        let stripes = ImageBuffer::from_fn(96, 96, |x, _y| {
            if (x / 6) % 2 == 0 {
                Rgba([245, 245, 245, 255])
            } else {
                Rgba([15, 15, 15, 255])
            }
        });
        let straightened = geometry::apply_straighten_img(&DynamicImage::ImageRgba8(stripes), 7.5, true);
        assert!(straightened.width() > 60 && straightened.height() > 60);
        let s_rgb = straightened.to_rgb8();
        let min_l = s_rgb.pixels().map(|p| p[0]).min().unwrap();
        let max_l = s_rgb.pixels().map(|p| p[0]).max().unwrap();
        assert!(max_l.saturating_sub(min_l) > 200, "contrast lost: {}..{}", min_l, max_l);
    }

    #[test]
    #[ignore]
    fn ai_rembg_and_upscale_live_quality_verification() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        fn laplacian_sharpness(img: &DynamicImage) -> f64 {
            let g = img.to_luma8();
            let (w, h) = g.dimensions();
            if w < 3 || h < 3 {
                return 0.0;
            }
            let mut sum = 0.0f64;
            let mut cnt = 0u64;
            for y in 1..h - 1 {
                for x in 1..w - 1 {
                    let c = g.get_pixel(x, y).0[0] as f64;
                    let lap = -4.0 * c
                        + g.get_pixel(x - 1, y).0[0] as f64
                        + g.get_pixel(x + 1, y).0[0] as f64
                        + g.get_pixel(x, y - 1).0[0] as f64
                        + g.get_pixel(x, y + 1).0[0] as f64;
                    sum += lap * lap;
                    cnt += 1;
                }
            }
            sum / cnt.max(1) as f64
        }

        fn mean_abs_err(a: &DynamicImage, b: &DynamicImage) -> f64 {
            let ra = a.to_rgb8();
            let rb = b.to_rgb8();
            let (w, h) = ra.dimensions();
            assert_eq!((w, h), rb.dimensions());
            let mut sum = 0.0f64;
            for (pa, pb) in ra.as_raw().iter().zip(rb.as_raw().iter()) {
                sum += (*pa as f64 - *pb as f64).abs();
            }
            sum / ra.as_raw().len().max(1) as f64
        }

        let dir = tempdir().unwrap();
        let data_dir = dir.path().join("appdata");
        let out_dir = dir.path().join("out");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&out_dir).unwrap();

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(crate::state::AppCore {
            config: Mutex::new(crate::state::AppConfig::default()),
            http_client: reqwest::Client::builder()
                .user_agent("Hustfy-Live-AI-Test/1.2.0")
                .build()
                .unwrap(),
            download_client: reqwest::Client::builder()
                .user_agent("Hustfy-Live-AI-Test/1.2.0")
                .no_gzip()
                .build()
                .unwrap(),
            downloads: Arc::new(Mutex::new(Vec::new())),
            dl_cancels: Arc::new(Mutex::new(HashMap::new())),
            dl_runtime: Arc::new(Mutex::new(HashMap::new())),
            ytdlp_in_use: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            persist_lock: Arc::new(Mutex::new(())),
            converter_jobs: Arc::new(Mutex::new(Vec::new())),
            conv_cancels: Arc::new(Mutex::new(HashMap::new())),
            app_data_dir: data_dir.clone(),
            events: tx,
        });

        let rt = tokio::runtime::Runtime::new().unwrap();
        let msg_rembg = rt.block_on(ai_ocr::install_ai_rembg(Arc::clone(&core))).unwrap();
        println!("INSTALL rembg: {}", msg_rembg);
        let msg_up = rt.block_on(ai_ocr::install_ai_upscale(Arc::clone(&core))).unwrap();
        println!("INSTALL upscale: {}", msg_up);
        assert!(ai_ocr::is_rembg_ready(&data_dir));
        assert!(ai_ocr::is_upscale_ready(&data_dir));

        // 1) Remove Background: 256x256 bright subject circle on contrasting background.
        let subject_path = dir.path().join("subject.png");
        let subj = ImageBuffer::from_fn(256, 256, |x, y| {
            let dx = x as f32 - 128.0;
            let dy = y as f32 - 128.0;
            let d = (dx * dx + dy * dy).sqrt();
            if d < 72.0 {
                let shade = (220.0 - d * 1.1).clamp(90.0, 235.0) as u8;
                Rgba([shade, (shade as f32 * 0.72) as u8, 80, 255])
            } else {
                Rgba([22, 30, 44, 255])
            }
        });
        subj.save(&subject_path).unwrap();

        let nobg_png = ai_ocr::remove_background_ai(&data_dir, &subject_path, &out_dir, None, "png").unwrap();
        let nobg_img = image::open(&nobg_png).unwrap().to_rgba8();
        assert_eq!(nobg_img.dimensions(), (256, 256));
        let corner_a = nobg_img.get_pixel(8, 8).0[3];
        let center_a = nobg_img.get_pixel(128, 128).0[3];
        let transparent_px = nobg_img.pixels().filter(|p| p[3] < 16).count();
        let opaque_px = nobg_img.pixels().filter(|p| p[3] > 200).count();
        println!(
            "REMBG PNG: dims={}x{} corner_a={} center_a={} transparent={} opaque={}",
            nobg_img.width(),
            nobg_img.height(),
            corner_a,
            center_a,
            transparent_px,
            opaque_px
        );
        assert!(transparent_px > 1000 && opaque_px > 1000 && center_a > 200 && corner_a == 0);

        let nobg_jpg = ai_ocr::remove_background_ai(
            &data_dir,
            &subject_path,
            &out_dir,
            Some([255, 255, 255]),
            "jpg",
        )
        .unwrap();
        let nj = image::open(&nobg_jpg).unwrap().to_rgba8();
        assert_eq!(nj.dimensions(), (256, 256));
        assert!(nj.pixels().all(|p| p[3] == 255));
        println!("REMBG SOLID JPG: dims={}x{} ok", nj.width(), nj.height());

        // 2) Upscale AI 4x quality benchmark vs Triangle/Lanczos3.
        let mut gt = RgbaImage::from_fn(256, 256, |x, y| {
            let stripe = if (x as i32 - y as i32).abs() < 14 { 235 } else { 24 };
            let grad_b = ((x * 200) / 256) as u8;
            let grad_g = ((y * 180) / 256) as u8;
            if x > 24 && x < 232 && y > 16 && y < 100 {
                Rgba([248, 248, 248, 255])
            } else {
                Rgba([stripe, grad_g, grad_b, 255])
            }
        });
        edit::draw_text_rgba(&mut gt, "HUSTFY", 36, 34, 48.0, [16, 16, 20, 255], false, None);
        let gt_dyn = DynamicImage::ImageRgba8(gt);
        let low = gt_dyn.resize_exact(64, 64, FilterType::Triangle);
        let low_path = dir.path().join("low64.png");
        low.save(&low_path).unwrap();

        let naive_tri = low.resize_exact(256, 256, FilterType::Triangle);
        let naive_lan = low.resize_exact(256, 256, FilterType::Lanczos3);

        let up4_path = ai_ocr::upscale_image_ai(&data_dir, &low_path, &out_dir, 4, false, "png").unwrap();
        let up4 = image::open(&up4_path).unwrap();
        assert_eq!((up4.width(), up4.height()), (256, 256));

        let gt_sharp = laplacian_sharpness(&gt_dyn);
        let tri_sharp = laplacian_sharpness(&naive_tri);
        let lan_sharp = laplacian_sharpness(&naive_lan);
        let esr_sharp = laplacian_sharpness(&up4);
        let tri_mae = mean_abs_err(&gt_dyn, &naive_tri);
        let lan_mae = mean_abs_err(&gt_dyn, &naive_lan);
        let esr_mae = mean_abs_err(&gt_dyn, &up4);
        println!(
            "UPSCALE 4x SHARP (laplacian var): gt={:.1} tri={:.1} lanczos={:.1} realesrgan={:.1}",
            gt_sharp, tri_sharp, lan_sharp, esr_sharp
        );
        println!(
            "UPSCALE 4x MAE vs GT: tri={:.2} lanczos={:.2} realesrgan={:.2}",
            tri_mae, lan_mae, esr_mae
        );
        assert!(
            esr_sharp > tri_sharp && esr_sharp > lan_sharp,
            "expected Real-ESRGAN sharper than naive upscaling"
        );
        assert!(esr_mae < 45.0, "color/structure diverged too much: mae={}", esr_mae);

        // 3) Upscale 2x photo PNG + 2x anime WebP.
        let up2_path = ai_ocr::upscale_image_ai(&data_dir, &low_path, &out_dir, 2, false, "png").unwrap();
        let up2 = image::open(&up2_path).unwrap();
        assert_eq!((up2.width(), up2.height()), (128, 128));
        println!("UPSCALE 2x PHOTO PNG: {}x{} sharp={:.1}", up2.width(), up2.height(), laplacian_sharpness(&up2));

        let up2_anime = ai_ocr::upscale_image_ai(&data_dir, &low_path, &out_dir, 2, true, "webp").unwrap();
        let up2a = image::open(&up2_anime).unwrap();
        assert_eq!((up2a.width(), up2a.height()), (128, 128));
        println!("UPSCALE 2x ANIME WEBP: {}x{} bytes={}", up2a.width(), up2a.height(), fs::metadata(&up2_anime).unwrap().len());

        // 4) Upscale 2x transparent RGBA PNG preserves alpha cleanly.
        let alpha_path = dir.path().join("alpha128.png");
        let alpha_img = ImageBuffer::from_fn(128, 128, |x, y| {
            let dx = x as f32 - 64.0;
            let dy = y as f32 - 64.0;
            if dx * dx + dy * dy < 36.0 * 36.0 {
                Rgba([220u8, 90, 50, 255])
            } else {
                Rgba([0u8, 0, 0, 0])
            }
        });
        alpha_img.save(&alpha_path).unwrap();
        let up_alpha_path = ai_ocr::upscale_image_ai(&data_dir, &alpha_path, &out_dir, 2, false, "png").unwrap();
        let up_alpha = image::open(&up_alpha_path).unwrap().to_rgba8();
        assert_eq!(up_alpha.dimensions(), (256, 256));
        assert_eq!(up_alpha.get_pixel(4, 4).0[3], 0, "corner must remain transparent");
        assert!(up_alpha.get_pixel(128, 128).0[3] > 200, "center must remain opaque");
        println!(
            "UPSCALE 2x ALPHA PNG: {}x{} corner_a={} center_a={}",
            up_alpha.width(),
            up_alpha.height(),
            up_alpha.get_pixel(4, 4).0[3],
            up_alpha.get_pixel(128, 128).0[3]
        );

        ai_ocr::clear_rembg_session();
    }

    #[test]
    fn phase5_fixes_crop_redact_exif_nfc_base64_pdf_and_animated_gif() {
        use base64::Engine;
        use image::AnimationDecoder;

        // 1) Crop extreme edge inputs never panic.
        let tiny = DynamicImage::ImageRgba8(ImageBuffer::from_pixel(10, 10, Rgba([255, 0, 0, 255])));
        let c1 = geometry::apply_crop_img(&tiny, 0.999, 0.999, 0.001, 0.001, false);
        assert!(c1.width() >= 1 && c1.height() >= 1);
        let c2 = geometry::apply_crop_img(&tiny, 0.985, 0.985, 0.9, 0.9, true);
        assert!(c2.width() >= 1 && c2.height() >= 1);

        // 2) Blur/Redact scales with resolution and replaces alpha instead of overlaying.
        let hi_res = ImageBuffer::from_fn(1520, 400, |x, _y| {
            if (x / 10) % 2 == 0 {
                Rgba([255, 255, 255, 180])
            } else {
                Rgba([0, 0, 0, 180])
            }
        });
        let redacted = edit::apply_redactions_img(
            &DynamicImage::ImageRgba8(hi_res),
            &[edit::RedactBox {
                x: 0.1,
                y: 0.1,
                w: 0.4,
                h: 0.6,
                kind: edit::RedactKind::Blur,
                strength: 12,
            }],
        )
        .to_rgba8();
        let px_mid = redacted.get_pixel(450, 160).0;
        assert!(px_mid[3] < 200, "blur must replace alpha, not darken via overlay: a={}", px_mid[3]);

        // 3) Lossless JPEG EXIF strip drops APP1/COM/JFXX/non-ICC APP2/post-EOI while keeping JFIF, ICC_PROFILE, and progressive scans.
        let mut fake_jpg = Vec::new();
        fake_jpg.extend_from_slice(&[0xFF, 0xD8]); // SOI
        fake_jpg.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x07, b'J', b'F', b'I', b'F', 0x00]); // APP0 JFIF
        fake_jpg.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x07, b'J', b'F', b'X', b'X', 0x00]); // APP0 JFXX thumb
        fake_jpg.extend_from_slice(&[0xFF, 0xE1, 0x00, 0x06, b'E', b'x', b'i', b'f']); // APP1
        let icc_payload = b"ICC_PROFILE\0\x01\x01data";
        let icc_len = (icc_payload.len() + 2) as u16;
        fake_jpg.extend_from_slice(&[0xFF, 0xE2]);
        fake_jpg.extend_from_slice(&icc_len.to_be_bytes());
        fake_jpg.extend_from_slice(icc_payload);
        fake_jpg.extend_from_slice(&[0xFF, 0xE2, 0x00, 0x06, b'M', b'P', b'F', 0x00]); // APP2 non-ICC
        fake_jpg.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x04, b'H', b'i']); // COM
        let sos_part = [0xFF, 0xDA, 0x00, 0x04, 0x11, 0x22, 0xAA, 0xFF, 0x00, 0xBB];
        let sos2 = [0xFF, 0xDA, 0x00, 0x04, 0x33, 0x44, 0xCC, 0xFF, 0xD9];
        fake_jpg.extend_from_slice(&sos_part);
        fake_jpg.extend_from_slice(&sos2);
        fake_jpg.extend_from_slice(b"MOTION_PHOTO_MP4");
        let stripped = optimize::strip_jpeg_metadata_lossless(&fake_jpg).unwrap();
        assert!(!stripped.windows(4).any(|w| w == b"Exif"));
        assert!(!stripped.windows(4).any(|w| w == b"JFXX"));
        assert!(!stripped.windows(4).any(|w| w == b"MPF\0"));
        assert!(!stripped.windows(2).any(|w| w == b"Hi"));
        assert!(!stripped.windows(6).any(|w| w == b"MOTION"));
        assert!(stripped.windows(5).any(|w| w == b"JFIF\0"));
        assert!(stripped.windows(12).any(|w| w == b"ICC_PROFILE\0"));
        assert!(stripped.ends_with(&sos2));
        assert!(stripped.windows(sos_part.len()).any(|w| w == sos_part));

        // 4) Vietnamese NFD -> NFC normalization (including reversed mark order & double accents).
        let nfd = "E\u{0302}\u{0301} A\u{0301}\u{0302} O\u{0302}\u{0309} u\u{031B}\u{0323}";
        assert_eq!(edit::normalize_vietnamese_nfc(nfd), "Ế Ấ Ổ ự");

        // 5) Base64 HTML/CSS unwrap + rejects non-image payloads.
        let dir = tempdir().unwrap();
        let png_bytes = encode_image_bytes(&tiny, "png", 100).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
        let html_in = format!("<img src=\"data:image/png;base64,{}\" alt=\"x\" />", b64);
        let dec1 = utilities::decode_base64_to_image(&html_in, dir.path()).unwrap();
        assert!(dec1.is_file());
        let css_in = format!("background-image: url(\"data:image/png;base64,{}\");", b64);
        let dec2 = utilities::decode_base64_to_image(&css_in, dir.path()).unwrap();
        assert!(dec2.is_file());
        let bad_b64 = base64::engine::general_purpose::STANDARD.encode(b"not an image at all");
        assert!(utilities::decode_base64_to_image(&bad_b64, dir.path()).is_err());

        // 6) PDF render dimension clamp preserves aspect ratio under 8192px cap.
        let (pw, ph) = pdf_gif::clamp_pdf_render_dims(1000.0, 500.0, 20.0);
        assert_eq!(pw, 8192);
        assert_eq!(ph, 4096);

        // 7) RotateFlip preserves multi-frame animated GIF.
        let gif_in = dir.path().join("anim.gif");
        {
            let mut f = File::create(&gif_in).unwrap();
            let mut enc = gif::Encoder::new(&mut f, 8, 4, &[]).unwrap();
            enc.set_repeat(gif::Repeat::Infinite).unwrap();
            let mut f1 = [255u8, 0, 0, 255].repeat(32);
            let mut f2 = [0u8, 255, 0, 255].repeat(32);
            enc.write_frame(&gif::Frame::from_rgba_speed(8, 4, &mut f1, 10)).unwrap();
            enc.write_frame(&gif::Frame::from_rgba_speed(8, 4, &mut f2, 10)).unwrap();
        }
        let rot_gif = geometry::rotate_flip_image(&gif_in, dir.path(), 90, false, false, Some("original")).unwrap();
        let dec = image::codecs::gif::GifDecoder::new(std::io::BufReader::new(File::open(&rot_gif).unwrap())).unwrap();
        let frames: Vec<_> = dec.into_frames().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].buffer().dimensions(), (4, 8));
    }

    #[test]
    fn v130_image_edge_cases_utf8_app14_resize_cap_tiny_nq_png_svg_and_nfc() {
        use base64::Engine;

        // 1) parse_hex_color on multi-byte Vietnamese UTF-8 never panics and falls back.
        assert_eq!(parse_hex_color("#Tiếng", [10, 20, 30]), [10, 20, 30]);
        assert_eq!(parse_hex_color("đỏ", [11, 22, 33]), [11, 22, 33]);

        // 2) strip_jpeg_metadata_lossless preserves APP14 (0xEE) while dropping APP1 + COM.
        let mut fake_jpg = Vec::new();
        fake_jpg.extend_from_slice(&[0xFF, 0xD8]); // SOI
        fake_jpg.extend_from_slice(&[0xFF, 0xE1, 0x00, 0x06, b'E', b'x', b'i', b'f']); // APP1
        fake_jpg.extend_from_slice(&[0xFF, 0xEE, 0x00, 0x07, b'A', b'd', b'o', b'b', b'e']); // APP14
        fake_jpg.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x04, b'H', b'i']); // COM
        let sos_tail = [0xFF, 0xDA, 0x00, 0x04, 0x11, 0x22, 0xFF, 0xD9];
        fake_jpg.extend_from_slice(&sos_tail);
        let stripped = optimize::strip_jpeg_metadata_lossless(&fake_jpg).unwrap();
        assert!(!stripped.windows(4).any(|w| w == b"Exif"));
        assert!(!stripped.windows(2).any(|w| w == b"Hi"));
        assert!(stripped.windows(5).any(|w| w == b"Adobe"), "APP14 must be preserved");
        assert!(stripped.ends_with(&sos_tail));

        // 3) compute_resized_dims caps huge keep_aspect proportionally under both dim (16_384) and pixel (64 MP) budgets.
        let (rw, rh) = geometry::compute_resized_dims(100, 200, Some(50_000), None, true, None);
        assert!(rw <= MAX_CANVAS_DIM && rh <= MAX_CANVAS_DIM, "got {}x{}", rw, rh);
        assert!((rw as u64) * (rh as u64) <= MAX_CANVAS_PIXELS, "got {}x{}", rw, rh);
        assert!(((rh as f64 / rw.max(1) as f64) - 2.0).abs() < 0.01, "aspect skewed: {}x{}", rw, rh);

        // 4) extract_dominant_palette on tiny 3x3 colorful image preserves color.
        let tiny_rgb = ImageBuffer::from_fn(3, 3, |x, y| {
            let palette = [
                Rgba([255, 0, 0, 255]),
                Rgba([0, 255, 0, 255]),
                Rgba([0, 0, 255, 255]),
            ];
            palette[((x + y) % 3) as usize]
        });
        let tiny_dyn = DynamicImage::ImageRgba8(tiny_rgb);
        let dom = utilities::extract_dominant_palette(&tiny_dyn, 4);
        assert!(!dom.is_empty());
        assert!(dom.iter().any(|c| c[0] != c[1] || c[1] != c[2]));

        // 5) Valid PNG containing "<svg" inside a tEXt chunk must decode as PNG, not SVG.
        let dir = tempdir().unwrap();
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 2, 2);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.add_text_chunk("Comment".into(), "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".into()).unwrap();
            let mut writer = enc.write_header().unwrap();
            writer.write_image_data(&[255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255]).unwrap();
        }
        let b64_png = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
        let decoded = utilities::decode_base64_to_image(&b64_png, dir.path()).unwrap();
        assert_eq!(decoded.extension().and_then(|s| s.to_str()), Some("png"));
        assert_eq!(fs::read(&decoded).unwrap(), png_bytes);

        // 6) normalize_vietnamese_nfc decomposes precomposed toned vowel + combining mark.
        assert_eq!(edit::normalize_vietnamese_nfc("á\u{0302}"), "ấ");
    }

    #[test]
    fn v131_neuquant_small_vivid_sample_color_and_pdf_predictor_smask() {
        // 1) NeuQuant samplefac = 1 preserves vivid colors on small (<512px) images.
        let vivid_4 = ImageBuffer::from_fn(4, 4, |x, y| {
            match (x + y) % 4 {
                0 => Rgba([255, 0, 0, 255]),
                1 => Rgba([0, 255, 0, 255]),
                2 => Rgba([0, 0, 255, 255]),
                _ => Rgba([255, 255, 0, 255]),
            }
        });
        let vivid_dyn = DynamicImage::ImageRgba8(vivid_4);
        let dom = utilities::extract_dominant_palette(&vivid_dyn, 4);
        assert!(dom.len() >= 3, "expected vivid multi-color palette, got {:?}", dom);
        assert!(
            dom.iter().any(|c| c[1] > c[0] && c[1] > c[2]),
            "missing green-dominant color in {:?}",
            dom
        );
        assert!(
            dom.iter().any(|c| c[2] > c[0] && c[2] > c[1]),
            "missing blue-dominant color in {:?}",
            dom
        );
        assert!(
            dom.iter().all(|c| {
                let mx = c[0].max(c[1]).max(c[2]);
                let mn = c[0].min(c[1]).min(c[2]);
                mx - mn > 80
            }),
            "expected vivid non-gray colors, got {:?}",
            dom
        );

        let dir = tempdir().unwrap();
        let vivid_16: RgbaImage = ImageBuffer::from_fn(16, 16, |x, y| match (x >= 8, y >= 8) {
            (false, false) => Rgba([255u8, 0, 0, 255]),
            (true, false) => Rgba([0, 255, 0, 255]),
            (false, true) => Rgba([0, 0, 255, 255]),
            (true, true) => Rgba([255, 255, 0, 255]),
        });
        let vivid_path = dir.path().join("vivid.png");
        vivid_16.save(&vivid_path).unwrap();
        let comp = optimize::compress_image(&vivid_path, dir.path(), Some("png"), 60).unwrap();
        let comp_img = image::open(&comp.output_path).unwrap().to_rgba8();
        assert!(comp_img.pixels().any(|p| p[1] > 180 && p[0] < 80));
        assert!(comp_img.pixels().any(|p| p[2] > 180 && p[0] < 80));

        // 2) sample_color_at via GenericImageView::get_pixel matches exact RGB on RGB8 & RGBA8.
        let sc_rgba = utilities::sample_color_at(&vivid_dyn, 0.0, 0.0);
        assert_eq!(sc_rgba.rgb, [255, 0, 0]);
        let rgb_dyn = DynamicImage::ImageRgb8(vivid_dyn.to_rgb8());
        let sc_rgb = utilities::sample_color_at(&rgb_dyn, 0.25, 0.0);
        assert_eq!(sc_rgb.rgb, [0, 255, 0]);

        // 3) extract_images_from_pdf handles FlateDecode + TIFF Predictor 2 and rejects bad dims/SMask.
        use flate2::write::ZlibEncoder;
        use std::io::Write;
        let mut diff_rgb = Vec::new();
        // 2x1 RGB pixels: [10, 20, 30] and [15, 25, 40] -> Predictor 2 diff row [10,20,30, 5,5,10]
        let raw_row = [10u8, 20, 30, 5, 5, 10];
        let mut z = ZlibEncoder::new(&mut diff_rgb, flate2::Compression::default());
        z.write_all(&raw_row).unwrap();
        z.finish().unwrap();

        let mut doc = lopdf::Document::with_version("1.4");
        let mut dp = lopdf::Dictionary::new();
        dp.set("Predictor", 2);
        let mut bad_smask_dict = lopdf::Dictionary::new();
        bad_smask_dict.set("Type", "XObject");
        bad_smask_dict.set("Subtype", "Image");
        bad_smask_dict.set("Width", 2);
        bad_smask_dict.set("Height", 1);
        bad_smask_dict.set("ColorSpace", "DeviceGray");
        bad_smask_dict.set("BitsPerComponent", 4); // non-8-bit must be skipped cleanly
        let bad_smask_id = doc.add_object(lopdf::Stream::new(bad_smask_dict, vec![0xFFu8]));

        let mut img_dict = lopdf::Dictionary::new();
        img_dict.set("Type", "XObject");
        img_dict.set("Subtype", "Image");
        img_dict.set("Width", 2);
        img_dict.set("Height", 1);
        img_dict.set("ColorSpace", "DeviceRGB");
        img_dict.set("BitsPerComponent", 8);
        img_dict.set("Filter", "FlateDecode");
        img_dict.set("DecodeParms", lopdf::Object::Dictionary(dp));
        img_dict.set("SMask", lopdf::Object::Reference(bad_smask_id));
        doc.add_object(lopdf::Stream::new(img_dict, diff_rgb));

        let mut neg_dict = lopdf::Dictionary::new();
        neg_dict.set("Type", "XObject");
        neg_dict.set("Subtype", "Image");
        neg_dict.set("Width", -10);
        neg_dict.set("Height", 10);
        neg_dict.set("ColorSpace", "DeviceRGB");
        neg_dict.set("BitsPerComponent", 8);
        doc.add_object(lopdf::Stream::new(neg_dict, vec![0u8; 4]));

        let pdf_path = dir.path().join("pred2.pdf");
        doc.save(&pdf_path).unwrap();
        let zip_path = pdf_gif::extract_images_from_pdf(&pdf_path, dir.path()).unwrap();
        let mut za = ZipArchive::new(File::open(&zip_path).unwrap()).unwrap();
        assert_eq!(za.len(), 1);
        let mut extracted_png = Vec::new();
        za.by_index(0).unwrap().read_to_end(&mut extracted_png).unwrap();
        let decoded = image::load_from_memory(&extracted_png).unwrap().to_rgb8();
        assert_eq!(decoded.get_pixel(0, 0).0, [10, 20, 30]);
        assert_eq!(decoded.get_pixel(1, 0).0, [15, 25, 40]);

        // 4) sample_color_at on 0x0 image returns #000000 without panicking.
        let empty = DynamicImage::new_rgba8(0, 0);
        assert_eq!(utilities::sample_color_at(&empty, 0.5, 0.5).hex, "#000000");

        // 5) extract_images_from_pdf resolves indirect /Filter ref and explicit /DecodeParms (/Columns, /Colors).
        let mut ind_raw = Vec::new();
        // 4x1 RGB pixels: [10,20,30], [12,25,33], [15,20,40], [20,30,50]
        let row4 = [10u8, 20, 30, 2, 5, 3, 3, 251, 7, 5, 10, 10];
        let mut z2 = ZlibEncoder::new(&mut ind_raw, flate2::Compression::default());
        z2.write_all(&row4).unwrap();
        z2.finish().unwrap();

        let mut doc2 = lopdf::Document::with_version("1.4");
        let filter_id = doc2.add_object(lopdf::Object::Name(b"FlateDecode".to_vec()));
        let cols_id = doc2.add_object(lopdf::Object::Integer(4));
        let mut dp2 = lopdf::Dictionary::new();
        dp2.set("Predictor", 2);
        dp2.set("Columns", lopdf::Object::Reference(cols_id));
        dp2.set("Colors", 3);
        let dp2_id = doc2.add_object(lopdf::Object::Dictionary(dp2));
        let mut ind_dict = lopdf::Dictionary::new();
        ind_dict.set("Type", "XObject");
        ind_dict.set("Subtype", "Image");
        ind_dict.set("Width", 4);
        ind_dict.set("Height", 1);
        ind_dict.set("ColorSpace", "DeviceRGB");
        ind_dict.set("BitsPerComponent", 8);
        ind_dict.set("Filter", lopdf::Object::Reference(filter_id));
        ind_dict.set("DecodeParms", lopdf::Object::Reference(dp2_id));
        doc2.add_object(lopdf::Stream::new(ind_dict, ind_raw));

        let pdf_ind = dir.path().join("ind_pred2.pdf");
        doc2.save(&pdf_ind).unwrap();
        let zip_ind = pdf_gif::extract_images_from_pdf(&pdf_ind, dir.path()).unwrap();
        let mut za2 = ZipArchive::new(File::open(&zip_ind).unwrap()).unwrap();
        assert_eq!(za2.len(), 1);
        let mut ext_png2 = Vec::new();
        za2.by_index(0).unwrap().read_to_end(&mut ext_png2).unwrap();
        let dec2 = image::load_from_memory(&ext_png2).unwrap().to_rgb8();
        assert_eq!(dec2.get_pixel(0, 0).0, [10, 20, 30]);
        assert_eq!(dec2.get_pixel(1, 0).0, [12, 25, 33]);
        assert_eq!(dec2.get_pixel(2, 0).0, [15, 20, 40]);
        assert_eq!(dec2.get_pixel(3, 0).0, [20, 30, 50]);
    }

    #[test]
    fn v150_comprehensive_image_upgrades_and_regressions() {
        use base64::Engine;
        let dir = tempdir().unwrap();
        let out = dir.path().join("out");

        // 1) SVG minifier preserves quotes with '>', CDATA, <script>, <style>, xml:space="preserve", strips sodipodi:namedview.
        let svg_in = dir.path().join("complex.svg");
        fs::write(
            &svg_in,
            "<SVG xmlns=\"http://www.w3.org/2000/svg\" data-desc=\"a > b\"\n\tinkscape:label=\"x\"><sodipodi:namedview id=\"base\"/><style>/* keep */ .a { fill: red; }</style><script><![CDATA[if (a < b && c > d) {}]]></script><text xml:space=\"preserve\">a   b</text></SVG>",
        )
        .unwrap();
        let c_svg = optimize::compress_svg(&svg_in, &out).unwrap();
        let min = fs::read_to_string(&c_svg.output_path).unwrap();
        assert!(!min.contains("namedview"));
        assert!(!min.contains("inkscape:"));
        assert!(min.contains("data-desc=\"a > b\""));
        assert!(min.contains("if (a < b && c > d) {}"));
        assert!(min.contains("a   b"));

        // 2) Lossless PNG & GIF metadata stripping.
        let mut png_meta = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_meta, 2, 2);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.add_text_chunk("Author".into(), "SecretGPS".into()).unwrap();
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&[255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255]).unwrap();
        }
        let png_stripped = optimize::strip_png_metadata_lossless(&png_meta).unwrap();
        assert!(!png_stripped.windows(9).any(|w| w == b"SecretGPS"));
        assert!(image::load_from_memory(&png_stripped).is_ok());

        let gif_path = make_sample_gif(dir.path(), "commented.gif");
        let mut gif_bytes = fs::read(&gif_path).unwrap();
        let term = gif_bytes.pop().unwrap();
        assert_eq!(term, 0x3B);
        gif_bytes.extend_from_slice(&[0x21, 0xFE, 0x05, b'H', b'e', b'l', b'l', b'o', 0x00]);
        gif_bytes.extend_from_slice(&[0x21, 0xFF, 0x0B]);
        gif_bytes.extend_from_slice(b"XMP DataXMP");
        gif_bytes.extend_from_slice(&[0x03, b'x', b'm', b'p', 0x00, 0x3B]);
        let gif_stripped = optimize::strip_gif_metadata_lossless(&gif_bytes).unwrap();
        assert!(!gif_stripped.windows(5).any(|w| w == b"Hello"));
        assert!(!gif_stripped.windows(11).any(|w| w == b"XMP DataXMP"));
        assert!(gif_stripped.windows(11).any(|w| w == b"NETSCAPE2.0"));

        // 3) parse_page_spec_checked supports open ranges and rejects bad input.
        assert_eq!(pdf_gif::parse_page_spec_checked("3-", 5).unwrap(), vec![2, 3, 4]);
        assert_eq!(pdf_gif::parse_page_spec_checked("-2, 5", 5).unwrap(), vec![0, 1, 4]);
        assert!(pdf_gif::parse_page_spec_checked("abc", 5).is_err());
        assert!(pdf_gif::parse_page_spec_checked("99", 5).is_err());

        // 4) extract_images_from_pdf composites /SMask onto /DCTDecode JPEG -> PNG.
        let src_rgb = ImageBuffer::from_pixel(4, 4, Rgba([200u8, 50, 50, 255]));
        let mut raw_jpg = Vec::new();
        JpegEncoder::new_with_quality(&mut raw_jpg, 95)
            .encode(DynamicImage::ImageRgba8(src_rgb).to_rgb8().as_raw(), 4, 4, ExtendedColorType::Rgb8)
            .unwrap();
        let mut pdf_doc = lopdf::Document::with_version("1.4");
        let mut sm_dict = lopdf::Dictionary::new();
        sm_dict.set("Type", "XObject");
        sm_dict.set("Subtype", "Image");
        sm_dict.set("Width", 4);
        sm_dict.set("Height", 4);
        sm_dict.set("ColorSpace", "DeviceGray");
        sm_dict.set("BitsPerComponent", 8);
        let mut sm_bytes = vec![255u8; 16];
        sm_bytes[0] = 0; // transparent top-left corner
        let sm_id = pdf_doc.add_object(lopdf::Stream::new(sm_dict, sm_bytes));
        let mut j_dict = lopdf::Dictionary::new();
        j_dict.set("Type", "XObject");
        j_dict.set("Subtype", "Image");
        j_dict.set("Width", 4);
        j_dict.set("Height", 4);
        j_dict.set("ColorSpace", "DeviceRGB");
        j_dict.set("BitsPerComponent", 8);
        j_dict.set("Filter", "DCTDecode");
        j_dict.set("SMask", lopdf::Object::Reference(sm_id));
        pdf_doc.add_object(lopdf::Stream::new(j_dict, raw_jpg));
        let sm_pdf = dir.path().join("smask_jpg.pdf");
        pdf_doc.save(&sm_pdf).unwrap();
        let sm_zip = pdf_gif::extract_images_from_pdf(&sm_pdf, &out).unwrap();
        let mut sm_za = ZipArchive::new(File::open(&sm_zip).unwrap()).unwrap();
        assert_eq!(sm_za.len(), 1);
        let mut e = sm_za.by_index(0).unwrap();
        assert!(e.name().ends_with(".png"), "masked JPEG must extract as PNG: {}", e.name());
        let mut png_out = Vec::new();
        e.read_to_end(&mut png_out).unwrap();
        let dec = image::load_from_memory(&png_out).unwrap().to_rgba8();
        assert_eq!(dec.get_pixel(0, 0).0[3], 0);
        assert_eq!(dec.get_pixel(3, 3).0[3], 255);

        // 5) Base64 URL-safe unpadded, data-src ignored, non-SVG text rejected.
        let p_tiny = make_sample_png(dir.path(), "tiny_b64.png", 4, 4);
        let raw_p = fs::read(&p_tiny).unwrap();
        let b64_url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&raw_p);
        let html_ds = format!("<img data-src=\"junk\" src = \"data:image/png;base64,{}\">", b64_url);
        let dec_ds = utilities::decode_base64_to_image(&html_ds, &out).unwrap();
        assert_eq!(fs::read(&dec_ds).unwrap(), raw_p);
        let fake_svg = base64::engine::general_purpose::STANDARD.encode(b"hello <svg not xml");
        assert!(utilities::decode_base64_to_image(&fake_svg, &out).is_err());

        // 6) QR vector PDF + Favicon apple-touch-icon opaque background.
        let (qr_pdf, _) = utilities::generate_qr_code_ex(
            "https://github.com/hngoos/hustfy",
            &out,
            "#111111",
            "#FFFFFF",
            256,
            "pdf",
            utilities::QrEcLevel::H,
            Some(&p_tiny),
        )
        .unwrap();
        assert!(fs::read(&qr_pdf).unwrap().starts_with(b"%PDF-"));
        let fav_zip = utilities::generate_favicon_ico_ex(&p_tiny, &out, true, [10, 20, 30]).unwrap();
        let mut fza = ZipArchive::new(File::open(&fav_zip).unwrap()).unwrap();
        let mut apple_png = Vec::new();
        fza.by_name("apple-touch-icon.png").unwrap().read_to_end(&mut apple_png).unwrap();
        let apple_im = image::load_from_memory(&apple_png).unwrap().to_rgba8();
        assert!(apple_im.pixels().all(|p| p[3] == 255));

        // 7) Compare metrics: identical transparent PNGs score 100% / PSNR inf / SSIM 1.0.
        let trans_a = DynamicImage::ImageRgba8(ImageBuffer::from_fn(32, 32, |x, y| {
            if x < 16 { Rgba([0, 0, 0, 0]) } else { Rgba([100, (y * 7) as u8, 200, 255]) }
        }));
        let trans_b = DynamicImage::ImageRgba8(ImageBuffer::from_fn(32, 32, |x, y| {
            if x < 16 { Rgba([255, 10, 99, 0]) } else { Rgba([100, (y * 7) as u8, 200, 255]) }
        }));
        let rep = utilities::compare_images_metrics(&trans_a, &trans_b);
        assert!(rep.similarity_pct > 99.99, "sim={}", rep.similarity_pct);
        assert!(rep.psnr_db.is_infinite(), "psnr={}", rep.psnr_db);
        assert!((rep.ssim - 1.0).abs() < 1e-4, "ssim={}", rep.ssim);

        // 8) ResizeMode Fit / Fill / Stretch + no_upscale.
        let rect_p = make_sample_png(dir.path(), "rect.png", 200, 100);
        let fill_p = geometry::resize_image_ex(&rect_p, &out, Some(100), Some(100), geometry::ResizeMode::Fill, None, false, Some("png"), None).unwrap();
        assert_eq!(image::image_dimensions(&fill_p).unwrap(), (100, 100));
        let noup_p = geometry::resize_image_ex(&rect_p, &out, Some(500), Some(500), geometry::ResizeMode::Fit, None, true, Some("png"), None).unwrap();
        assert_eq!(image::image_dimensions(&noup_p).unwrap(), (200, 100));

        // 9) Tone exposure/warmth/sharpen/invert preserves alpha.
        let inv_im = edit::apply_contrast_duotone_img_ex(&trans_a, 0.0, 0.0, 0.0, 0.2, 0.3, 0.4, true, None).to_rgba8();
        assert_eq!(inv_im.get_pixel(0, 0).0[3], 0);
        assert_ne!(inv_im.get_pixel(20, 10).0[0], 100);

        // 10) Native WinRT OCR flattens transparent PNG black text onto white and upscales <1000px.
        if cfg!(windows) {
            let mut trans_txt = RgbaImage::from_pixel(360, 100, Rgba([0, 0, 0, 0]));
            edit::draw_text_rgba(&mut trans_txt, "HUSTFY", 40, 20, 60.0, [0, 0, 0, 255], false, None);
            let ocr_p = dir.path().join("ocr_trans.png");
            trans_txt.save(&ocr_p).unwrap();
            let (ocr_out, lang_used) = ai_ocr::run_windows_ocr_ex(&ocr_p, Some("en-US")).unwrap();
            assert!(!lang_used.is_empty());
            assert!(ocr_out.to_ascii_uppercase().contains("HUSTFY"), "trans OCR got: {:?}", ocr_out);
        }

        // 11) Reduce PNG/JPG to target KB respects proportional aspect.
        let big_p = make_sample_png(dir.path(), "big.png", 400, 200);
        let red_png = optimize::reduce_image_to_kb(&big_p, &out, 10, "png").unwrap();
        assert!(red_png.output_path.is_file());
        let (rw, rh) = image::image_dimensions(&red_png.output_path).unwrap();
        assert!((rw as f32 / rh.max(1) as f32 - 2.0).abs() < 0.2, "aspect skewed: {}x{}", rw, rh);
    }

    #[test]
    fn v150_round1_audit_regressions() {
        use base64::Engine as _;
        use lopdf::dictionary;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        fs::create_dir_all(&out).unwrap();

        // 1) read_gif_repeat returns None when no NETSCAPE2.0/ANIMEXTS1.0 block exists (play once), plus normalize_gif_delay_cs(10) == 10.
        let once_gif = dir.path().join("once.gif");
        {
            let mut f = File::create(&once_gif).unwrap();
            let mut enc = gif::Encoder::new(&mut f, 2, 2, &[]).unwrap();
            let mut px = vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255];
            let fr = gif::Frame::from_rgba_speed(2, 2, &mut px, 10);
            enc.write_frame(&fr).unwrap();
        }
        assert_eq!(geometry::read_gif_repeat(&once_gif), None);
        let loop_gif = dir.path().join("loop3.gif");
        {
            let mut f = File::create(&loop_gif).unwrap();
            let mut enc = gif::Encoder::new(&mut f, 2, 2, &[]).unwrap();
            enc.set_repeat(gif::Repeat::Finite(3)).unwrap();
            let mut px = vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255];
            enc.write_frame(&gif::Frame::from_rgba_speed(2, 2, &mut px, 10)).unwrap();
        }
        assert_eq!(geometry::read_gif_repeat(&loop_gif), Some(gif::Repeat::Finite(3)));
        let inf_gif = dir.path().join("inf.gif");
        {
            let mut f = File::create(&inf_gif).unwrap();
            let mut enc = gif::Encoder::new(&mut f, 2, 2, &[]).unwrap();
            enc.set_repeat(gif::Repeat::Infinite).unwrap();
            let mut px = vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255];
            enc.write_frame(&gif::Frame::from_rgba_speed(2, 2, &mut px, 10)).unwrap();
        }
        assert_eq!(geometry::read_gif_repeat(&inf_gif), Some(gif::Repeat::Infinite));
        assert_eq!(geometry::normalize_gif_delay_cs(10), 10);
        assert_eq!(geometry::normalize_gif_delay_cs(0), 10);
        assert_eq!(geometry::normalize_gif_delay_cs(20), 2);

        // 2) compute_dib_pixel_offset includes both BI_BITFIELDS 12-byte mask and palette bytes.
        assert_eq!(compute_dib_pixel_offset(40, 32, 3, 2), 14 + 40 + 12 + 8);
        assert_eq!(compute_dib_pixel_offset(40, 32, 3, 0), 14 + 40 + 12);

        // 3) apply_straighten_img_bg budget cap check + apply_watermark_img_ex oversized text patch rejection.
        let wide_img = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(400, 100, image::Rgba([20, 40, 80, 255])));
        let straight = geometry::apply_straighten_img_bg(&wide_img, 10.0, false, Some([255, 255, 255]));
        assert!(straight.width() > 400 && straight.height() > 100);
        let huge_txt = "W".repeat(500);
        let wm_target = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(2000, 2000, image::Rgba([10, 20, 30, 255])));
        let wm_res = edit::apply_watermark_img_ex(
            &wm_target,
            &edit::WatermarkMode::Text(huge_txt),
            0.5,
            30.0,
            edit::WatermarkPos::Center,
            [255, 255, 255],
            0.0,
            None,
        );
        assert!(wm_res.is_err(), "expected oversized watermark patch rejection");

        // 4) open_gif_decoder_bounded rejects crafted 20000x20000 GIF header without OOMing.
        let bomb_gif = dir.path().join("bomb.gif");
        let mut hdr = Vec::new();
        hdr.extend_from_slice(b"GIF89a");
        hdr.extend_from_slice(&20_000u16.to_le_bytes());
        hdr.extend_from_slice(&20_000u16.to_le_bytes());
        hdr.extend_from_slice(&[0x00, 0x00, 0x00, 0x3B]);
        fs::write(&bomb_gif, hdr).unwrap();
        assert!(open_gif_decoder_bounded(&bomb_gif).is_err());

        // 5) encode_quantized_png / reduce_image_to_kb preserves a single sparse opaque pixel at x=1.
        let mut sparse = image::RgbaImage::from_pixel(256, 256, image::Rgba([0, 0, 0, 0]));
        sparse.put_pixel(1, 0, image::Rgba([255, 0, 0, 255]));
        let sparse_p = dir.path().join("sparse.png");
        sparse.save(&sparse_p).unwrap();
        let red_sparse = optimize::reduce_image_to_kb(&sparse_p, &out, 5, "png").unwrap();
        let red_im = image::open(&red_sparse.output_path).unwrap().to_rgba8();
        assert!(red_im.pixels().any(|p| p[3] >= 128), "sparse opaque pixel vanished");

        // 6) minify_svg_markup (via compress_svg): CDATA </script>, nested xml:space="default", <svg:text>.
        let svg_p = dir.path().join("tricky.svg");
        fs::write(
            &svg_p,
            "<svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:svg=\"http://www.w3.org/2000/svg\">\
             <script><![CDATA[var s = \"</script>\"; var x = 1;]]></script>\
             <g xml:space=\"preserve\"><g xml:space=\"default\">   a   b   </g></g>\
             <svg:text>hello   world</svg:text></svg>",
        )
        .unwrap();
        let svg_res = optimize::compress_svg(&svg_p, &out).unwrap();
        let svg_out = fs::read_to_string(&svg_res.output_path).unwrap();
        assert!(svg_out.contains("var x = 1;"), "script truncated at CDATA </script>: {}", svg_out);
        assert!(svg_out.contains("a b"), "nested xml:space=default not applied: {}", svg_out);
        assert!(svg_out.contains("hello   world"), "svg:text whitespace collapsed: {}", svg_out);

        // 7) unwrap_embedded_base64 (via decode_base64_to_image) skips src= inside alt="..."
        let raw_p = fs::read(make_sample_png(dir.path(), "tiny_b64.png", 4, 4)).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&raw_p);
        let tricked = format!(
            "<img alt=\"my src='data:image/png;base64,AAAA'\" src=\"data:image/png;base64,{}\">",
            b64
        );
        let dec = utilities::decode_base64_to_image(&tricked, &out).unwrap();
        assert_eq!(fs::read(&dec).unwrap(), raw_p);

        // 8) safe_usvg_options blocks local file <image href="..."> while keeping data:image/png;base64,...
        let local_png = make_sample_png(dir.path(), "secret.png", 8, 8);
        let svg_local = format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"8\" height=\"8\"><image href=\"file:///{}\" width=\"8\" height=\"8\"/></svg>",
            local_png.to_string_lossy().replace('\\', "/")
        );
        let opts = utilities::safe_usvg_options(false);
        let mut pm_local = resvg::tiny_skia::Pixmap::new(8, 8).unwrap();
        let tree_local = resvg::usvg::Tree::from_data(svg_local.as_bytes(), &opts).unwrap();
        resvg::render(&tree_local, resvg::tiny_skia::Transform::default(), &mut pm_local.as_mut());
        assert!(pm_local.data().iter().all(|&b| b == 0), "local file image href was loaded!");
        let svg_data = format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"4\" height=\"4\"><image href=\"data:image/png;base64,{}\" width=\"4\" height=\"4\"/></svg>",
            b64
        );
        let mut pm_data = resvg::tiny_skia::Pixmap::new(4, 4).unwrap();
        let tree_data = resvg::usvg::Tree::from_data(svg_data.as_bytes(), &opts).unwrap();
        resvg::render(&tree_data, resvg::tiny_skia::Transform::default(), &mut pm_data.as_mut());
        assert!(pm_data.data().iter().any(|&b| b > 0), "embedded data URI image was blocked!");

        // 10) Bounded PDF filters: Flate bomb cap, PNG Avg predictor fix, LZW + /Indexed LUT, indirect /Resources.
        {
            use flate2::write::ZlibEncoder;
            use flate2::Compression;
            use std::io::Write as _;
            let mut z = ZlibEncoder::new(Vec::new(), Compression::best());
            z.write_all(&vec![0u8; 4096]).unwrap();
            let bomb = z.finish().unwrap();
            assert!(pdf_gif::decode_flate_bounded(&bomb, 1024).is_err());

            // PNG Avg filter row: row 0 = [100, 100], row 1 filter=3 raw=[10, 0] -> left=0,above=100 => 50+10=60; left=60,above=100 => (60+100)/2 + 0 = 80.
            // (lopdf 0.42.0 computes 60 + 100/2 = 110 instead of 80!)
            let png_pred = vec![0u8, 100, 100, 3u8, 10, 0];
            let unfilt = pdf_gif::unfilter_png_predictor_bounded(&png_pred, 2, 1, 8, 64).unwrap();
            assert_eq!(unfilt, vec![100, 100, 60, 80]);

            // LZW decode: Clear(256), 'A'(65), 'B'(66), 'A'(65), EOD(257) in 9-bit MSB-first.
            let codes = [256u32, 65, 66, 65, 257];
            let mut lzw_bytes = Vec::new();
            let mut acc = 0u32;
            let mut bits = 0u32;
            for c in codes {
                acc = (acc << 9) | c;
                bits += 9;
                while bits >= 8 {
                    bits -= 8;
                    lzw_bytes.push((acc >> bits) as u8);
                }
            }
            if bits > 0 {
                lzw_bytes.push((acc << (8 - bits)) as u8);
            }
            assert_eq!(pdf_gif::decode_lzw_bounded(&lzw_bytes, 1, 64).unwrap(), b"ABA");

            // PDF with indirect /Resources referencing a 2x2 /Indexed /LZWDecode image.
            let mut doc = lopdf::Document::with_version("1.5");
            let pages_id = doc.new_object_id();
            let img_dict = lopdf::dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2,
                "Height" => 2,
                "BitsPerComponent" => 8,
                "ColorSpace" => vec![
                    lopdf::Object::Name(b"Indexed".to_vec()),
                    lopdf::Object::Name(b"DeviceRGB".to_vec()),
                    lopdf::Object::Integer(1),
                    lopdf::Object::String(vec![255, 0, 0, 0, 0, 255], lopdf::StringFormat::Hexadecimal),
                ],
                "Filter" => "LZWDecode",
            };
            let img_codes = [256u32, 0, 1, 1, 0, 257];
            let mut img_lzw = Vec::new();
            let mut iacc = 0u32;
            let mut ibits = 0u32;
            for c in img_codes {
                iacc = (iacc << 9) | c;
                ibits += 9;
                while ibits >= 8 {
                    ibits -= 8;
                    img_lzw.push((iacc >> ibits) as u8);
                }
            }
            if ibits > 0 {
                img_lzw.push((iacc << (8 - ibits)) as u8);
            }
            let img_id = doc.add_object(lopdf::Stream::new(img_dict, img_lzw));
            let res_id = doc.add_object(lopdf::dictionary! {
                "XObject" => lopdf::dictionary! { "Im0" => img_id }
            });
            let content_id = doc.add_object(lopdf::Stream::new(lopdf::dictionary! {}, b"q 2 0 0 2 0 0 cm /Im0 Do Q".to_vec()));
            let page_id = doc.add_object(lopdf::dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "MediaBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                "Resources" => res_id,
                "Contents" => content_id,
            });
            doc.objects.insert(pages_id, lopdf::Object::Dictionary(lopdf::dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }));
            let catalog_id = doc.add_object(lopdf::dictionary! { "Type" => "Catalog", "Pages" => pages_id });
            doc.trailer.set("Root", catalog_id);
            let pdf_path = dir.path().join("indexed_lzw.pdf");
            doc.save(&pdf_path).unwrap();
            let zip_out = pdf_gif::extract_images_from_pdf(&pdf_path, &out).unwrap();
            let mut za = ZipArchive::new(File::open(&zip_out).unwrap()).unwrap();
            let mut extracted = Vec::new();
            za.by_name("image_001.png").unwrap().read_to_end(&mut extracted).unwrap();
            let ex_im = image::load_from_memory(&extracted).unwrap().to_rgb8();
            assert_eq!(ex_im.get_pixel(0, 0).0, [255, 0, 0]);
            assert_eq!(ex_im.get_pixel(1, 0).0, [0, 0, 255]);
        }

        // 11) luma_span detects interior contrast on a 1024x1024 image with uniform x=0 column.
        let img_1024 = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(1024, 1024, |x, _y| {
            if x == 0 {
                image::Rgba([0, 0, 0, 255])
            } else {
                image::Rgba([220, 220, 220, 255])
            }
        }));
        assert!(ai_ocr::luma_span(&img_1024) > 16);

        // 12) compute_restore_blurry_prep_dims preserves aspect ratio on wide banners.
        assert_eq!(ai_ocr::compute_restore_blurry_prep_dims(1000, 100), (600, 60));

        // 13) join_ocr_words preserves Korean word spacing and mixed Latin words inside Japanese.
        assert_eq!(
            ai_ocr::join_ocr_words(&["안녕".into(), "하세요".into()], "ko-KR"),
            "안녕 하세요"
        );
        assert_eq!(
            ai_ocr::join_ocr_words(
                &["日本".into(), "語".into(), "Hello".into(), "World".into()],
                "ja-JP"
            ),
            "日本語Hello World"
        );

        // 14) clamp_pdf_render_dims respects 64 MP cap as well as 8192 edge cap.
        let (pw, ph) = pdf_gif::clamp_pdf_render_dims(8192.0, 8192.0, 1.0);
        assert!((pw as u64) * (ph as u64) <= MAX_CANVAS_PIXELS);
    }

    #[test]
    fn v150_round2_audit_regressions() {
        use flate2::write::ZlibEncoder;
        use flate2::Compression;
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();

        // 1) dilate_transparent_rgb expands RGB outward across all 4 passes (distance 4).
        let mut dil = image::RgbaImage::from_pixel(10, 1, image::Rgba([0, 0, 0, 0]));
        dil.put_pixel(0, 0, image::Rgba([200, 100, 50, 255]));
        ai_ocr::dilate_transparent_rgb(&mut dil);
        assert_eq!(dil.get_pixel(4, 0).0, [200, 100, 50, 0]);
        assert_eq!(dil.get_pixel(5, 0).0, [0, 0, 0, 0]);

        // 2) decontaminate_foreground propagates foreground color across rings 1-3 without touching opaque pixels.
        let mut dec = image::RgbaImage::from_pixel(6, 1, image::Rgba([0, 0, 0, 128]));
        dec.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        ai_ocr::decontaminate_foreground(&mut dec);
        assert_eq!(dec.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert!(dec.get_pixel(1, 0).0[0] > 75, "ring 1 not decontaminated: {:?}", dec.get_pixel(1, 0).0);
        assert!(dec.get_pixel(3, 0).0[0] > 75, "ring 3 not decontaminated: {:?}", dec.get_pixel(3, 0).0);
        assert_eq!(dec.get_pixel(4, 0).0[0], 0);

        // 3) join_ocr_words preserves spaces around ASCII punctuation in ja/zh while leaving full-width CJK unspaced.
        assert_eq!(
            ai_ocr::join_ocr_words(&["Hello,".into(), "World".into()], "ja-JP"),
            "Hello, World"
        );
        assert_eq!(
            ai_ocr::join_ocr_words(&["v1.5".into(), "(beta)".into()], "zh-CN"),
            "v1.5 (beta)"
        );
        assert_eq!(
            ai_ocr::join_ocr_words(&["日本語。".into(), "次".into()], "ja-JP"),
            "日本語。次"
        );

        // 4) read_gif_repeat parses looping GIF after >64 KB comment extension and ignores fake NETSCAPE2.0 inside comment.
        let fake_gif = dir.path().join("fake_comment.gif");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"GIF89a");
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&[0x00, 0x00, 0x00]); // no GCT
        // Comment extension containing fake NETSCAPE2.0 bytes inside comment sub-block.
        bytes.extend_from_slice(&[0x21, 0xFE]);
        let fake_payload = b"\x21\xFF\x0BNETSCAPE2.0\x03\x01\x00\x00";
        bytes.push(fake_payload.len() as u8);
        bytes.extend_from_slice(fake_payload);
        bytes.push(0x00);
        bytes.push(0x3B);
        fs::write(&fake_gif, &bytes).unwrap();
        assert_eq!(geometry::read_gif_repeat(&fake_gif), None);

        let deep_gif = dir.path().join("deep_loop.gif");
        let mut dbytes = Vec::new();
        dbytes.extend_from_slice(b"GIF89a");
        dbytes.extend_from_slice(&1u16.to_le_bytes());
        dbytes.extend_from_slice(&1u16.to_le_bytes());
        dbytes.extend_from_slice(&[0x00, 0x00, 0x00]);
        dbytes.extend_from_slice(&[0x21, 0xFE]);
        for _ in 0..300 {
            dbytes.push(250);
            dbytes.extend_from_slice(&[b'A'; 250]);
        }
        dbytes.push(0x00);
        // Real NETSCAPE2.0 loop=5 after >75 KB of comments.
        dbytes.extend_from_slice(b"\x21\xFF\x0BNETSCAPE2.0\x03\x01\x05\x00\x00\x3B");
        fs::write(&deep_gif, &dbytes).unwrap();
        assert_eq!(geometry::read_gif_repeat(&deep_gif), Some(gif::Repeat::Finite(5)));

        // 5) NaN angles in straighten & watermark return valid non-zero images.
        let sample = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(32, 32, image::Rgba([10, 20, 30, 255])));
        let st_nan = geometry::apply_straighten_img_bg(&sample, f32::NAN, false, None);
        assert_eq!((st_nan.width(), st_nan.height()), (32, 32));
        let wm_nan = edit::apply_watermark_img_ex(
            &sample,
            &edit::WatermarkMode::Text("Hi".into()),
            0.5,
            20.0,
            edit::WatermarkPos::Center,
            [255, 255, 255],
            f32::NAN,
            None,
        )
        .unwrap();
        assert_eq!((wm_nan.width(), wm_nan.height()), (32, 32));

        // 6) decode_pdf_stream_bounded allows intermediate zlib expansion above final_max and rejects malformed /Filter array.
        let raw_8x8: Vec<u8> = (0u8..64).collect();
        let mut z = ZlibEncoder::new(Vec::new(), Compression::none());
        z.write_all(&raw_8x8).unwrap();
        let zlib_bytes = z.finish().unwrap();
        assert!(zlib_bytes.len() > 72); // larger than 64 + 8 final_max!
        let mut a85 = Vec::new();
        for chunk in zlib_bytes.chunks(4) {
            let mut buf = [0u8; 4];
            buf[..chunk.len()].copy_from_slice(chunk);
            let mut val = u32::from_be_bytes(buf);
            let mut digits = [0u8; 5];
            for d in digits.iter_mut().rev() {
                *d = (val % 85) as u8 + b'!';
                val /= 85;
            }
            let take = if chunk.len() == 4 { 5 } else { chunk.len() + 1 };
            a85.extend_from_slice(&digits[..take]);
        }
        a85.extend_from_slice(b"~>");
        let doc = lopdf::Document::with_version("1.5");
        let mut st_dict = lopdf::Dictionary::new();
        st_dict.set(
            "Filter",
            lopdf::Object::Array(vec![
                lopdf::Object::Name(b"ASCII85Decode".to_vec()),
                lopdf::Object::Name(b"FlateDecode".to_vec()),
            ]),
        );
        let st = lopdf::Stream::new(st_dict, a85);
        let decoded = pdf_gif::decode_pdf_stream_bounded(&doc, &st, 0, 8, 1, 8192, 72).unwrap();
        assert_eq!(decoded, raw_8x8);

        let mut bad_dict = lopdf::Dictionary::new();
        bad_dict.set(
            "Filter",
            lopdf::Object::Array(vec![
                lopdf::Object::Reference((999, 0)),
                lopdf::Object::Name(b"DCTDecode".to_vec()),
            ]),
        );
        let bad_st = lopdf::Stream::new(bad_dict, b"\xFF\xD8\xFF\xE0".to_vec());
        assert!(pdf_gif::decode_pdf_stream_bounded(&doc, &bad_st, 1, 1, 3, 1024, 1024).is_err());
    }

    #[test]
    fn v150_round3_audit_regressions() {
        // 1) Screenshot beautifier with pad=1 and shadow=true must not panic on clamp.
        let sample = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            16,
            16,
            image::Rgba([20, 40, 60, 255]),
        ));
        let out = edit::apply_beautify_img_scaled(
            &sample,
            1,
            4,
            true,
            false,
            edit::BeautifyBg::Midnight,
            1.0,
        );
        assert_eq!((out.width(), out.height()), (18, 18));
    }

    #[test]
    fn v150_round4_audit_regressions() {
        // 1) Screenshot beautifier shadow has no blank gap immediately beneath the card.
        let sample = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            60,
            40,
            image::Rgba([255, 255, 255, 255]),
        ));
        let no_shadow = edit::apply_beautify_img_scaled(
            &sample,
            40,
            8,
            false,
            false,
            edit::BeautifyBg::Midnight,
            1.0,
        )
        .to_rgba8();
        let with_shadow = edit::apply_beautify_img_scaled(
            &sample,
            40,
            8,
            true,
            false,
            edit::BeautifyBg::Midnight,
            1.0,
        )
        .to_rgba8();
        let px_no = no_shadow.get_pixel(70, 80); // directly below card bottom (pad=40, h=40)
        let px_yes = with_shadow.get_pixel(70, 80);
        let lum = |p: &image::Rgba<u8>| p[0] as u32 + p[1] as u32 + p[2] as u32;
        assert!(lum(px_yes) < lum(px_no), "expected shadow directly under card: {:?} vs {:?}", px_yes, px_no);

        // 2) decode_pdf_stream_bounded ignores non-integer indirect refs in /DecodeParms while resolving Predictor.
        let mut doc = lopdf::Document::with_version("1.5");
        let big_str_id = doc.add_object(lopdf::Object::String(
            vec![b'X'; 1024],
            lopdf::StringFormat::Literal,
        ));
        let pred_id = doc.add_object(lopdf::Object::Integer(1));
        let mut dp = lopdf::Dictionary::new();
        dp.set("Predictor", lopdf::Object::Reference(pred_id));
        dp.set("Junk", lopdf::Object::Reference(big_str_id));
        let mut dict = lopdf::Dictionary::new();
        dict.set("Filter", lopdf::Object::Name(b"ASCIIHexDecode".to_vec()));
        dict.set("DecodeParms", lopdf::Object::Dictionary(dp));
        let st = lopdf::Stream::new(dict, b"4142>".to_vec());
        let decoded = pdf_gif::decode_pdf_stream_bounded(&doc, &st, 0, 2, 1, 16, 16).unwrap();
        assert_eq!(decoded, b"AB");
    }

    #[test]
    fn v225_comprehensive_image_audit_regressions() {
        // 1) ai_ocr: normalize_rembg_mask rejects NaN & constant masks on non-flat input, stretches low-contrast [0.08..0.85], preserves empty <0.1
        assert!(ai_ocr::normalize_rembg_mask(&[0.2, f32::NAN, 0.8], false).is_err());
        assert!(ai_ocr::normalize_rembg_mask(&[0.5, 0.5, 0.5], false).is_err());
        assert!(ai_ocr::normalize_rembg_mask(&[0.5, 0.5, 0.5], true).is_ok());
        let stretched = ai_ocr::normalize_rembg_mask(&[0.08, 0.465, 0.85], false).unwrap();
        assert!(stretched[0].abs() < 1e-4 && (stretched[2] - 1.0).abs() < 1e-4);
        let empty = ai_ocr::normalize_rembg_mask(&[0.01, 0.05, 0.09], false).unwrap();
        assert!(empty[2] < 0.1, "empty mask must not amplify noise: {:?}", empty);

        // 2) ai_ocr: decontaminate_foreground cleans alpha=220 halo pixels from >=245 opaque neighbors
        let mut rgba = image::RgbaImage::from_pixel(5, 5, image::Rgba([0, 255, 0, 220]));
        for y in 0..5 {
            rgba.put_pixel(0, y, image::Rgba([250, 250, 250, 255]));
        }
        ai_ocr::decontaminate_foreground(&mut rgba);
        let cleaned = rgba.get_pixel(1, 2);
        assert!(cleaned[0] > 0 && cleaned[2] > 0, "alpha=220 halo should be decontaminated: {:?}", cleaned);

        // 3) ai_ocr: flatten_for_ocr flattens white-on-transparent PNG onto black matte
        let mut white_txt = image::RgbaImage::from_pixel(16, 16, image::Rgba([0, 0, 0, 0]));
        for x in 4..12 {
            white_txt.put_pixel(x, 8, image::Rgba([255, 255, 255, 255]));
        }
        let flat = ai_ocr::flatten_for_ocr(&DynamicImage::ImageRgba8(white_txt));
        assert_eq!(flat.get_pixel(0, 0).0, [0, 0, 0]);
        assert_eq!(flat.get_pixel(8, 8).0, [255, 255, 255]);

        // 4) geometry: Fill honors pct, Fit+no_upscale keeps 1000x607 exact, Fill panorama succeeds, combine transparent->white on JPG
        assert_eq!(
            geometry::compute_resized_dims_ex(
                2000,
                1000,
                Some(1080),
                Some(1080),
                geometry::ResizeMode::Fill,
                Some(50.0),
                false,
            ),
            (1000, 500)
        );
        assert_eq!(
            geometry::compute_resized_dims_ex(
                1000,
                607,
                Some(1080),
                Some(1080),
                geometry::ResizeMode::Fit,
                None,
                true,
            ),
            (1000, 607)
        );
        let dir = tempfile::tempdir().unwrap();
        let pano_in = dir.path().join("pano.png");
        let pano_img = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(9000, 1000, image::Rgb([30, 80, 180])));
        save_image_format(&pano_img, &pano_in, "png", 100).unwrap();
        let pano_out = geometry::resize_image_ex(
            &pano_in,
            dir.path(),
            Some(1080),
            Some(1920),
            geometry::ResizeMode::Fill,
            None,
            false,
            Some("png"),
            None,
        )
        .unwrap();
        assert_eq!(image::image_dimensions(&pano_out).unwrap(), (1080, 1920));

        let sq_in = dir.path().join("sq.png");
        save_image_format(
            &DynamicImage::ImageRgb8(image::RgbImage::from_pixel(40, 40, image::Rgb([200, 0, 0]))),
            &sq_in,
            "png",
            100,
        )
        .unwrap();
        let comb_jpg = geometry::combine_images_ex(
            &[sq_in.clone(), sq_in],
            dir.path(),
            geometry::CombineLayout::Horizontal,
            20,
            [0, 0, 0, 0],
            true,
            "jpg",
            None,
        )
        .unwrap();
        let cj = image::open(&comb_jpg).unwrap().to_rgb8();
        let gap_px = cj.get_pixel(50, 20);
        assert!(gap_px[0] > 235 && gap_px[1] > 235 && gap_px[2] > 235, "transparent gap on JPG should be white, got {:?}", gap_px);

        // 5) optimize: encode_quantized_png respects colors=16 on 64-color PNG; transparent PNG stays <= colors
        let mut img64 = image::RgbaImage::new(64, 16);
        for x in 0..64u32 {
            for y in 0..16u32 {
                img64.put_pixel(x, y, image::Rgba([(x * 4) as u8, (y * 16) as u8, ((x * 3) % 256) as u8, if x == 0 && y == 0 { 0 } else { 255 }]));
            }
        }
        let q16 = optimize::encode_quantized_png(&DynamicImage::ImageRgba8(img64), 16).unwrap();
        let dec = png::Decoder::new(std::io::Cursor::new(&q16));
        let info = dec.read_info().unwrap();
        let pal_len = info.info().palette.as_ref().map(|p| p.len() / 3).unwrap_or(0);
        assert!(pal_len > 0 && pal_len <= 16, "expected <=16 palette entries, got {}", pal_len);

        // 6) edit: rotate_patch_rgba smooth anti-aliased edge alpha; beautify runs cleanly
        let patch = image::RgbaImage::from_pixel(32, 32, image::Rgba([255, 255, 255, 255]));
        let rot = edit::rotate_patch_rgba(&patch, 25.0);
        assert!(rot.pixels().any(|p| p[3] > 0 && p[3] < 255), "rotated watermark should have anti-aliased edges");
        let b_out = edit::apply_beautify_img_scaled(
            &DynamicImage::ImageRgba8(patch),
            24,
            10,
            true,
            true,
            edit::BeautifyBg::Midnight,
            1.0,
        );
        assert!(b_out.width() > 32 && b_out.height() > 32);

        // 7) utilities & pdf_gif & mod: sample_color_at floor mapping, parse_page_spec_checked strict errors, DIB offset
        let mut two_px = image::RgbaImage::new(2, 1);
        two_px.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        two_px.put_pixel(1, 0, image::Rgba([0, 0, 255, 255]));
        let c_mid = utilities::sample_color_at(&DynamicImage::ImageRgba8(two_px.clone()), 0.49, 0.0);
        let c_hi = utilities::sample_color_at(&DynamicImage::ImageRgba8(two_px), 0.99, 0.0);
        assert_eq!(c_mid.rgb, [255, 0, 0]);
        assert_eq!(c_hi.rgb, [0, 0, 255]);
        assert!(pdf_gif::parse_page_spec_checked("0", 5).is_err());
        assert!(pdf_gif::parse_page_spec_checked("1, 9", 5).is_err());
        assert!(pdf_gif::parse_page_spec_checked("3-1", 5).is_err());
        assert_eq!(pdf_gif::parse_page_spec_checked("1-2, 4", 5).unwrap(), vec![0, 1, 3]);
        assert_eq!(compute_dib_pixel_offset(40, 32, 6, 0), 14 + 40 + 16);
        assert_eq!(compute_dib_pixel_offset(40, 0, 0, 0), 14 + 40);
    }

    #[test]
    #[ignore = "live read-only check using D:\\Tools\\Hustfy\\tools\\ai and user cat photo"]
    fn live_cat_rembg_qa_v225() {
        let ai_root = Path::new(r"D:\Tools\Hustfy");
        let cat = Path::new(
            r"C:\Users\congh\.gemini\antigravity\brain\28503b9a-a322-4e77-bd02-5c513cb7f710\.user_uploaded\media_1798866731061_34f1b136.jpg",
        );
        if !ai_ocr::is_rembg_ready(ai_root) || !cat.is_file() {
            return;
        }
        let out_dir = std::env::temp_dir().join("hustfy_qa");
        std::fs::create_dir_all(&out_dir).unwrap();
        let orig = image::open(cat).unwrap().to_rgb8();
        let (ow, oh) = orig.dimensions();
        println!("ORIG={}x{} muzzle={:?} sofa={:?}", ow, oh, orig.get_pixel(230, 440).0, orig.get_pixel(150, 560).0);

        let print_stats = |label: &str, path: &Path| {
            let im = image::open(path).unwrap().to_rgba8();
            let mut semi = 0usize;
            let mut zero = 0usize;
            let mut full = 0usize;
            for p in im.pixels() {
                if p[3] < 10 { zero += 1; } else if p[3] > 245 { full += 1; } else { semi += 1; }
            }
            println!(
                "{}: path={} alpha_muzzle={} alpha_sofa={} zero={} semi={} full={}",
                label,
                path.display(),
                im.get_pixel(230, 440)[3],
                im.get_pixel(150, 560)[3],
                zero,
                semi,
                full
            );
        };

        let hq_dml = ai_ocr::remove_background_ai_ex(
            ai_root, cat, &out_dir, None, "png", ai_ocr::RembgModel::HighQuality, None,
        ).unwrap();
        print_stats("HQ_DML", &hq_dml);
        let hq_dml_w = ai_ocr::remove_background_ai_ex(
            ai_root, cat, &out_dir, Some([255, 255, 255]), "png", ai_ocr::RembgModel::HighQuality, None,
        ).unwrap();
        println!("HQ_DML_WHITE={}", hq_dml_w.display());

        // Compare pure CPU execution on the exact same isnet-general-use.onnx model
        ai_ocr::force_cpu_for_test();
        let hq_cpu = ai_ocr::remove_background_ai_ex(
            ai_root, cat, &out_dir, None, "png", ai_ocr::RembgModel::HighQuality, None,
        ).unwrap();
        print_stats("HQ_CPU", &hq_cpu);
        let hq_cpu_w = ai_ocr::remove_background_ai_ex(
            ai_root, cat, &out_dir, Some([255, 255, 255]), "png", ai_ocr::RembgModel::HighQuality, None,
        ).unwrap();
        println!("HQ_CPU_WHITE={}", hq_cpu_w.display());

        // Diff DML vs CPU alpha
        let ad = image::open(&hq_dml).unwrap().to_rgba8();
        let ac = image::open(&hq_cpu).unwrap().to_rgba8();
        let max_diff = ad.pixels().zip(ac.pixels()).map(|(a, b)| (a[3] as i32 - b[3] as i32).abs()).max().unwrap_or(0);
        let avg_diff = ad.pixels().zip(ac.pixels()).map(|(a, b)| (a[3] as i32 - b[3] as i32).unsigned_abs() as u64).sum::<u64>() as f64 / (ow * oh) as f64;
        println!("DML_VS_CPU max_alpha_diff={} avg_alpha_diff={:.3}", max_diff, avg_diff);
    }
}
