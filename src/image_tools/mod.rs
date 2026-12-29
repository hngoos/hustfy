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
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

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
    // Optimize (5)
    Compress,
    JpgSizeReducer,
    GifCompress,
    SvgCompress,
    ExifMetadata,
    // Resize & Crop (6)
    Resize,
    Crop,
    RotateFlip,
    Straighten,
    SplitGrid,
    Combine,
    // Edit (7)
    Watermark,
    AddText,
    DateStamp,
    ContrastDuotone,
    BlurRedact,
    ScreenshotBeautifier,
    PixelArt,
    // PDF & GIF (5)
    ImagesToPdf,
    PdfToImages,
    ExtractPdfImages,
    GifMaker,
    GifFrameExtractor,
    // Utilities (7)
    QrCode,
    Base64,
    Favicon,
    ColorPicker,
    Compare,
    ImageToSvg,
    UrlToImage,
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
        // Optimize (5)
        ToolMeta {
            id: ToolId::Compress,
            title: "Compress Image",
            subtitle: "Shrink JPG, PNG & WebP with quality slider",
            category: ToolCategory::Optimize,
            badge: Some("Batch"),
        },
        ToolMeta {
            id: ToolId::JpgSizeReducer,
            title: "JPG Size Reducer",
            subtitle: "Hit an exact target KB limit for forms",
            category: ToolCategory::Optimize,
            badge: Some("Batch"),
        },
        ToolMeta {
            id: ToolId::GifCompress,
            title: "GIF Compressor",
            subtitle: "Reduce animated GIF colors & scale",
            category: ToolCategory::Optimize,
            badge: None,
        },
        ToolMeta {
            id: ToolId::SvgCompress,
            title: "SVG Compressor",
            subtitle: "Minify SVG markup & drop editor bloat",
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
        // Resize & Crop (6)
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
            id: ToolId::RotateFlip,
            title: "Rotate & Flip",
            subtitle: "90° / 180° turns and mirror flips",
            category: ToolCategory::ResizeCrop,
            badge: Some("Batch"),
        },
        ToolMeta {
            id: ToolId::Straighten,
            title: "Straighten",
            subtitle: "Level tilted scans with optional auto-crop",
            category: ToolCategory::ResizeCrop,
            badge: Some("Live"),
        },
        ToolMeta {
            id: ToolId::SplitGrid,
            title: "Image Splitter",
            subtitle: "Slice into 1..6 × 1..6 grid tiles (ZIP)",
            category: ToolCategory::ResizeCrop,
            badge: Some("Canvas"),
        },
        ToolMeta {
            id: ToolId::Combine,
            title: "Combine Images",
            subtitle: "Join horizontally, vertically or in a grid",
            category: ToolCategory::ResizeCrop,
            badge: Some("Multi"),
        },
        // Edit (7)
        ToolMeta {
            id: ToolId::Watermark,
            title: "Watermark",
            subtitle: "Stamp text or logo across images",
            category: ToolCategory::Edit,
            badge: Some("Batch"),
        },
        ToolMeta {
            id: ToolId::AddText,
            title: "Add Text",
            subtitle: "Place styled text caption with backdrop",
            category: ToolCategory::Edit,
            badge: Some("Live"),
        },
        ToolMeta {
            id: ToolId::DateStamp,
            title: "Date Stamp",
            subtitle: "90s film amber or clean EXIF timestamp",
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
        ToolMeta {
            id: ToolId::PixelArt,
            title: "Pixel Art",
            subtitle: "Retro block size & palette to PNG or SVG",
            category: ToolCategory::Edit,
            badge: Some("Live"),
        },
        // PDF & GIF (5)
        ToolMeta {
            id: ToolId::ImagesToPdf,
            title: "Images to PDF",
            subtitle: "Merge ordered images into one PDF",
            category: ToolCategory::PdfGif,
            badge: Some("Multi"),
        },
        ToolMeta {
            id: ToolId::PdfToImages,
            title: "PDF to Images",
            subtitle: "Render PDF pages at 150–300 DPI offline",
            category: ToolCategory::PdfGif,
            badge: Some("PDFium"),
        },
        ToolMeta {
            id: ToolId::ExtractPdfImages,
            title: "Extract PDF Images",
            subtitle: "Pull original embedded photos to ZIP",
            category: ToolCategory::PdfGif,
            badge: None,
        },
        ToolMeta {
            id: ToolId::GifMaker,
            title: "GIF Maker",
            subtitle: "Build animated GIF from images or video",
            category: ToolCategory::PdfGif,
            badge: Some("Multi"),
        },
        ToolMeta {
            id: ToolId::GifFrameExtractor,
            title: "GIF Frames",
            subtitle: "Export every GIF frame into a ZIP",
            category: ToolCategory::PdfGif,
            badge: None,
        },
        // Utilities (7)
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
            id: ToolId::Favicon,
            title: "Favicon / ICO",
            subtitle: "Multi-size ICO & optional web icon pack",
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
        ToolMeta {
            id: ToolId::ImageToSvg,
            title: "Image to SVG",
            subtitle: "Trace raster graphics into vector SVG",
            category: ToolCategory::Utilities,
            badge: None,
        },
        ToolMeta {
            id: ToolId::UrlToImage,
            title: "URL to Image",
            subtitle: "Capture public web page via local browser",
            category: ToolCategory::Utilities,
            badge: None,
        },
        // AI & OCR (3)
        ToolMeta {
            id: ToolId::Ocr,
            title: "Image to Text",
            subtitle: "Offline Windows OCR (0 MB extra)",
            category: ToolCategory::AiOcr,
            badge: Some("OCR"),
        },
        ToolMeta {
            id: ToolId::RemoveBg,
            title: "Remove Background",
            subtitle: "Offline Silueta AI cutout (tools\\ai)",
            category: ToolCategory::AiOcr,
            badge: Some("AI"),
        },
        ToolMeta {
            id: ToolId::Upscale,
            title: "Upscale 2x / 4x",
            subtitle: "Real-ESRGAN Vulkan GPU upscaling",
            category: ToolCategory::AiOcr,
            badge: Some("AI"),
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

pub fn make_preview(img: &DynamicImage, max_edge: u32) -> PreviewBitmap {
    let orig_width = img.width();
    let orig_height = img.height();
    let scaled = if orig_width > max_edge || orig_height > max_edge {
        img.resize(max_edge, max_edge, FilterType::Triangle)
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

pub fn load_image_oriented(path: &Path) -> Result<DynamicImage, String> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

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
            .args(["-frames:v", "1"])
            .arg(&tmp_png);
        let output = crate::state::run_command_with_timeout(
            &mut cmd,
            std::time::Duration::from_secs(60),
            "FFmpeg image decode",
        )?;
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
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut rgb = RgbImage::new(w, h);
    for (x, y, px) in rgba.enumerate_pixels() {
        let a = px[3] as f32 / 255.0;
        let inv = 1.0 - a;
        let r = (px[0] as f32 * a + bg[0] as f32 * inv).round().clamp(0.0, 255.0) as u8;
        let g = (px[1] as f32 * a + bg[1] as f32 * inv).round().clamp(0.0, 255.0) as u8;
        let b = (px[2] as f32 * a + bg[2] as f32 * inv).round().clamp(0.0, 255.0) as u8;
        rgb.put_pixel(x, y, Rgb([r, g, b]));
    }
    rgb
}

pub fn flatten_to_rgb(img: &DynamicImage) -> RgbImage {
    flatten_to_rgb_with_bg(img, [255, 255, 255])
}

pub fn encode_image_bytes(img: &DynamicImage, ext: &str, quality: u8) -> Result<Vec<u8>, String> {
    let q = quality.clamp(1, 100);
    let mut buf = Vec::new();
    match ext.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => {
            let rgb = flatten_to_rgb(img);
            let (w, h) = rgb.dimensions();
            let mut enc = JpegEncoder::new_with_quality(&mut buf, q);
            enc.encode(rgb.as_raw(), w, h, ExtendedColorType::Rgb8)
                .map_err(|e| format!("JPEG encode failed: {}", e))?;
        }
        "png" => {
            let rgba = img.to_rgba8();
            let (w, h) = rgba.dimensions();
            let enc = PngEncoder::new_with_quality(
                &mut buf,
                CompressionType::Best,
                PngFilter::Adaptive,
            );
            enc.write_image(rgba.as_raw(), w, h, ExtendedColorType::Rgba8)
                .map_err(|e| format!("PNG encode failed: {}", e))?;
        }
        "webp" => {
            let rgba = img.to_rgba8();
            let (w, h) = rgba.dimensions();
            // image 0.25's built-in WebP encoder is lossless-only.
            let enc = WebPEncoder::new_lossless(&mut buf);
            enc.encode(rgba.as_raw(), w, h, ExtendedColorType::Rgba8)
                .map_err(|e| format!("WebP encode failed: {}", e))?;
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
            DynamicImage::ImageRgba8(img.to_rgba8())
                .write_to(&mut cur, ImageFormat::Tiff)
                .map_err(|e| format!("TIFF encode failed: {}", e))?;
        }
        "gif" => {
            let mut cur = std::io::Cursor::new(&mut buf);
            DynamicImage::ImageRgba8(img.to_rgba8())
                .write_to(&mut cur, ImageFormat::Gif)
                .map_err(|e| format!("GIF encode failed: {}", e))?;
        }
        "ico" => {
            let resized = if img.width() > 256 || img.height() > 256 {
                img.resize(256, 256, FilterType::Lanczos3)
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

pub fn save_image_format(
    img: &DynamicImage,
    out_path: &Path,
    ext: &str,
    quality: u8,
) -> Result<(), String> {
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let ext_lower = ext.to_ascii_lowercase();
    if ext_lower == "webp" && quality < 100 {
        if let Some(ffmpeg) = crate::state::find_binary("ffmpeg") {
            let tmp_png = std::env::temp_dir().join(format!("hustfy-webp-{}.png", Uuid::new_v4()));
            let png_bytes = encode_image_bytes(img, "png", 100)?;
            fs::write(&tmp_png, png_bytes).map_err(|e| e.to_string())?;
            let q = quality.clamp(10, 99).to_string();
            let mut cmd = std::process::Command::new(&ffmpeg);
            #[cfg(windows)]
            cmd.creation_flags(CREATE_NO_WINDOW);
            cmd.args(["-y", "-i"])
                .arg(&tmp_png)
                .args(["-c:v", "libwebp", "-quality", &q])
                .arg(out_path);
            let ok = crate::state::run_command_with_timeout(
                &mut cmd,
                std::time::Duration::from_secs(60),
                "FFmpeg WebP",
            )
            .map(|out| out.status.success())
            .unwrap_or(false)
                && out_path.is_file();
            let _ = fs::remove_file(&tmp_png);
            if ok {
                return Ok(());
            }
        }
    }
    let bytes = encode_image_bytes(img, &ext_lower, quality)?;
    let mut f = BufWriter::new(File::create(out_path).map_err(|e| e.to_string())?);
    f.write_all(&bytes).map_err(|e| e.to_string())?;
    f.flush().map_err(|e| e.to_string())
}

/// Saves non-compression outputs losslessly for PNG/WebP/BMP/TIFF and at `jpg_quality` for JPEG.
pub fn save_image_hq(
    img: &DynamicImage,
    out_path: &Path,
    ext: &str,
    jpg_quality: u8,
) -> Result<(), String> {
    let q = if ext.eq_ignore_ascii_case("webp") {
        100
    } else {
        jpg_quality
    };
    save_image_format(img, out_path, ext, q)
}

pub fn image_output_path(dir: &Path, stem: &str, suffix: &str, ext: &str) -> PathBuf {
    let clean_stem: String = stem
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let base = if suffix.is_empty() {
        clean_stem.clone()
    } else {
        format!("{}_{}", clean_stem, suffix)
    };
    let clean_ext = ext.trim_start_matches('.').to_ascii_lowercase();
    let mut candidate = dir.join(format!("{}.{}", base, clean_ext));
    if candidate.exists() {
        for i in 1..1000 {
            let next = dir.join(format!("{} ({}).{}", base, i, clean_ext));
            if !next.exists() {
                candidate = next;
                break;
            }
        }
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
    if let Some(parent) = out_zip.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let file = File::create(out_zip).map_err(|e| format!("Failed to create ZIP: {}", e))?;
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, data) in entries {
        zip.start_file(&name, opts).map_err(|e| e.to_string())?;
        zip.write_all(&data).map_err(|e| e.to_string())?;
    }
    zip.finish().map_err(|e| e.to_string())?;
    Ok(())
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

        let grid_zip = geometry::split_image_grid(&p1, &out, 2, 3, "png").unwrap();
        let mut za = ZipArchive::new(File::open(&grid_zip).unwrap()).unwrap();
        assert_eq!(za.len(), 6);
        let mut buf = Vec::new();
        za.by_index(0).unwrap().read_to_end(&mut buf).unwrap();
        assert!(!buf.is_empty());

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

        let px_png = edit::image_to_pixel_art(&p, &out, 12, 8, false).unwrap();
        let px_svg = edit::image_to_pixel_art(&p, &out, 12, 8, true).unwrap();
        assert!(px_png.is_file());
        assert!(fs::read_to_string(&px_svg).unwrap().contains("<rect "));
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

        if utilities::find_chromium_browser().is_some() {
            use std::io::Write;
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten().take(8) {
                    let mut stream = stream;
                    let mut buf = [0u8; 2048];
                    let n = std::io::Read::read(&mut stream, &mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("GET /favicon.ico") {
                        let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
                    } else {
                        let html = "<!doctype html><html><body style='margin:0;min-height:1200px;background:#111;color:#fff'><h1>Hustfy</h1></body></html>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            html.len(),
                            html
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                }
            });
            let url = format!("http://{}/", addr);
            let shot = utilities::capture_url_to_image(&url, &out, 640, 480, true, "png").unwrap();
            let si = image::open(&shot).unwrap();
            assert_eq!(si.width(), 640, "expected viewport width 640");
            assert!(si.height() >= 1000, "expected full-page height >= 1000, got {}", si.height());

            let pdf = utilities::capture_url_to_image(&url, &out, 640, 480, false, "pdf").unwrap();
            assert!(fs::read(&pdf).unwrap().starts_with(b"%PDF-"));
        }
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

        // 3) Lossless JPEG EXIF strip drops APP1 + COM while keeping APP0, APP2 ICC, and SOS verbatim.
        let mut fake_jpg = Vec::new();
        fake_jpg.extend_from_slice(&[0xFF, 0xD8]); // SOI
        fake_jpg.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x04, 0x4A, 0x46]); // APP0
        fake_jpg.extend_from_slice(&[0xFF, 0xE1, 0x00, 0x06, b'E', b'x', b'i', b'f']); // APP1
        fake_jpg.extend_from_slice(&[0xFF, 0xE2, 0x00, 0x05, b'I', b'C', b'C']); // APP2
        fake_jpg.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x04, b'H', b'i']); // COM
        let sos_tail = [0xFF, 0xDA, 0x00, 0x04, 0x11, 0x22, 0xAA, 0xBB, 0xFF, 0xD9];
        fake_jpg.extend_from_slice(&sos_tail);
        let stripped = optimize::strip_jpeg_metadata_lossless(&fake_jpg).unwrap();
        assert!(!stripped.windows(4).any(|w| w == b"Exif"));
        assert!(!stripped.windows(2).any(|w| w == b"Hi"));
        assert!(stripped.windows(3).any(|w| w == b"ICC"));
        assert!(stripped.ends_with(&sos_tail));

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

        // 3) compute_resized_dims caps huge keep_aspect proportionally at <= 16_384.
        let (rw, rh) = geometry::compute_resized_dims(100, 200, Some(50_000), None, true, None);
        assert!(rw <= 16_384 && rh <= 16_384, "got {}x{}", rw, rh);
        assert_eq!(rh, 16_384);
        assert_eq!(rw, 8_192);

        // 4) apply_pixel_art_img & extract_dominant_palette on tiny 3x3 colorful image preserve color.
        let tiny_rgb = ImageBuffer::from_fn(3, 3, |x, y| {
            let palette = [
                Rgba([255, 0, 0, 255]),
                Rgba([0, 255, 0, 255]),
                Rgba([0, 0, 255, 255]),
            ];
            palette[((x + y) % 3) as usize]
        });
        let tiny_dyn = DynamicImage::ImageRgba8(tiny_rgb);
        let (px_out, pw, ph) = edit::apply_pixel_art_img(&tiny_dyn, 2, 8);
        assert!(pw >= 1 && ph >= 1);
        assert!(
            px_out.pixels().any(|p| p[0] != p[1] || p[1] != p[2]),
            "pixel art must not collapse to grayscale"
        );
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
}
