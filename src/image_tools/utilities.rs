use super::edit::quantize_median_cut_kmeans;
use super::{
    check_cancel, encode_image_bytes, flatten_to_rgb, image_output_path, load_image_oriented,
    make_preview, parse_hex_color, resize_premultiplied, save_image_hq, source_stem,
    PreviewBitmap, CREATE_NO_WINDOW,
};
use base64::engine::general_purpose::{
    STANDARD as B64_STD, STANDARD_NO_PAD as B64_STD_NO_PAD, URL_SAFE as B64_URL,
    URL_SAFE_NO_PAD as B64_URL_NO_PAD,
};
use base64::Engine;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, Rgba, RgbaImage};
use krilla::color::rgb::Color as PdfRgb;
use krilla::geom::{PathBuilder, Rect, Size};
use krilla::image::Image as KrillaImage;
use krilla::page::PageSettings;
use krilla::paint::Fill;
use krilla::Document;
use qrcode::render::svg;
use qrcode::{Color as QrColor, EcLevel, QrCode};
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QrEcLevel {
    L,
    M,
    Q,
    H,
}

impl QrEcLevel {
    pub const ALL: &'static [QrEcLevel] = &[Self::L, Self::M, Self::Q, Self::H];

    pub fn label(self) -> &'static str {
        match self {
            Self::L => "L (7%)",
            Self::M => "M (15%)",
            Self::Q => "Q (25%)",
            Self::H => "H (30%)",
        }
    }

    fn to_qr(self) -> EcLevel {
        match self {
            Self::L => EcLevel::L,
            Self::M => EcLevel::M,
            Self::Q => EcLevel::Q,
            Self::H => EcLevel::H,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RasterSvgPreset {
    Poster,
    Photo,
    BwLineArt,
}

impl RasterSvgPreset {
    pub const ALL: &'static [RasterSvgPreset] = &[Self::Poster, Self::Photo, Self::BwLineArt];

    pub fn label(self) -> &'static str {
        match self {
            Self::Poster => "Poster / Logo",
            Self::Photo => "Photo",
            Self::BwLineArt => "B&W Line Art",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SampledColor {
    pub rgb: [u8; 3],
    pub alpha: u8,
    pub hex: String,
    pub hsl: (u16, u8, u8),
    pub contrast_white: f32,
    pub contrast_black: f32,
}

impl SampledColor {
    pub fn wcag_badge(ratio: f32) -> &'static str {
        if ratio >= 7.0 {
            "AAA"
        } else if ratio >= 4.5 {
            "AA"
        } else if ratio >= 3.0 {
            "AA Large"
        } else {
            "Fail"
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompareReport {
    pub diff_preview: PreviewBitmap,
    pub similarity_pct: f32,
    pub psnr_db: f32,
    pub ssim: f32,
}

static SYSTEM_FONTDB: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();

fn shared_system_fontdb() -> Arc<usvg::fontdb::Database> {
    SYSTEM_FONTDB
        .get_or_init(|| {
            let mut db = usvg::fontdb::Database::new();
            db.load_system_fonts();
            Arc::new(db)
        })
        .clone()
}

pub(crate) fn safe_usvg_options(load_fonts: bool) -> usvg::Options<'static> {
    let mut opt = usvg::Options::default();
    // Block local filesystem reads and SMB UNC probes while keeping embedded data: URIs.
    opt.image_href_resolver.resolve_string = Box::new(|_, _| None);
    if load_fonts {
        opt.fontdb = shared_system_fontdb();
    }
    opt
}

fn rasterize_svg_with_opts(
    svg_bytes: &[u8],
    min_edge: u32,
    load_fonts: bool,
) -> Result<DynamicImage, String> {
    let opt = safe_usvg_options(load_fonts);
    let tree = usvg::Tree::from_data(svg_bytes, &opt)
        .map_err(|e| format!("Failed to parse SVG: {}", e))?;
    let size = tree.size();
    let base_w = size.width().max(1.0);
    let base_h = size.height().max(1.0);
    let max_dim = base_w.max(base_h);
    let scale = if max_dim < min_edge as f32 {
        (min_edge as f32 / max_dim).clamp(1.0, 64.0)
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

fn ensure_svg_viewbox(svg_str: String, w: u32, h: u32) -> String {
    let low = svg_str.to_ascii_lowercase();
    let Some(start) = low.find("<svg") else {
        return svg_str;
    };
    let Some(gt_rel) = svg_str[start..].find('>') else {
        return svg_str;
    };
    let open_tag_low = &low[start..start + gt_rel];
    if open_tag_low.contains("viewbox=") {
        return svg_str;
    }
    let mut out = String::with_capacity(svg_str.len() + 32);
    out.push_str(&svg_str[..start + gt_rel]);
    out.push_str(&format!(" viewBox=\"0 0 {} {}\"", w, h));
    out.push_str(&svg_str[start + gt_rel..]);
    out
}

pub fn raster_to_svg_preset(
    input: &Path,
    out_dir: &Path,
    preset: RasterSvgPreset,
    detail: u8,
) -> Result<PathBuf, String> {
    let raw_img = load_image_oriented(input)?;
    let img = if raw_img.width().max(raw_img.height()) > 2048 {
        resize_premultiplied(&raw_img, {
            let s = 2048.0 / raw_img.width().max(raw_img.height()) as f32;
            (raw_img.width() as f32 * s).round().max(1.0) as u32
        }, {
            let s = 2048.0 / raw_img.width().max(raw_img.height()) as f32;
            (raw_img.height() as f32 * s).round().max(1.0) as u32
        }, FilterType::Lanczos3)
    } else {
        raw_img
    };
    let rgba = match preset {
        RasterSvgPreset::BwLineArt => DynamicImage::ImageRgb8(flatten_to_rgb(&img)).to_rgba8(),
        RasterSvgPreset::Poster | RasterSvgPreset::Photo => img.to_rgba8(),
    };
    let (w, h) = rgba.dimensions();
    let d = detail.clamp(1, 10);
    let mut cfg = match preset {
        RasterSvgPreset::BwLineArt => vtracer::Config {
            clustering: vtracer::Clustering::Binary,
            filter_speckle: (12 - d as usize).max(1),
            corner_threshold: 55,
            length_threshold: 3.5,
            splice_threshold: 45,
            ..Default::default()
        },
        RasterSvgPreset::Poster => vtracer::Config {
            filter_speckle: (12 - d as usize).max(1),
            corner_threshold: 60,
            length_threshold: 4.0,
            splice_threshold: 45,
            ..Default::default()
        },
        RasterSvgPreset::Photo => vtracer::Config {
            filter_speckle: (8 - (d / 2) as usize).max(2),
            corner_threshold: 75,
            length_threshold: 5.0,
            splice_threshold: 55,
            ..Default::default()
        },
    };
    if matches!(preset, RasterSvgPreset::Photo) {
        cfg.color_precision = (5 + (d / 3)).clamp(5, 8) as i32;
    }

    let color_img = vtracer::ColorImage {
        pixels: rgba.into_raw(),
        width: w as usize,
        height: h as usize,
    };
    let raw_svg = cfg
        .build()
        .map_err(|e| format!("SVG trace init failed: {}", e))?
        .to_svg(&color_img)
        .map_err(|e| format!("SVG trace failed: {}", e))?;
    let svg_str = ensure_svg_viewbox(raw_svg, w, h);
    let out_path = image_output_path(out_dir, &source_stem(input), "vector", "svg");
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    crate::state::write_file_atomic(&out_path, svg_str.as_bytes())?;
    Ok(out_path)
}

pub fn raster_to_svg(
    input: &Path,
    out_dir: &Path,
    color_mode: bool,
    detail: u8,
) -> Result<PathBuf, String> {
    let preset = if color_mode {
        RasterSvgPreset::Poster
    } else {
        RasterSvgPreset::BwLineArt
    };
    raster_to_svg_preset(input, out_dir, preset, detail)
}

fn composite_qr_logo(raster: &mut RgbaImage, logo: &DynamicImage, bg: [u8; 3]) {
    let (w, h) = raster.dimensions();
    let logo_box = ((w.min(h) as f32) * 0.22).round().max(16.0) as u32;
    let pad = ((logo_box as f32) * 0.14).round().max(4.0) as u32;
    let bg_side = (logo_box + pad * 2).min(w.min(h));
    let bx = (w.saturating_sub(bg_side)) / 2;
    let by = (h.saturating_sub(bg_side)) / 2;
    let radius = (bg_side as f32 * 0.18).max(3.0);
    for y in by..(by + bg_side).min(h) {
        for x in bx..(bx + bg_side).min(w) {
            let cx = x as f32 + 0.5 - (bx as f32 + bg_side as f32 * 0.5);
            let cy = y as f32 + 0.5 - (by as f32 + bg_side as f32 * 0.5);
            let hx = bg_side as f32 * 0.5 - radius;
            let hy = bg_side as f32 * 0.5 - radius;
            let qx = cx.abs() - hx;
            let qy = cy.abs() - hy;
            let dist = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius;
            if dist <= 0.5 {
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                let px = raster.get_pixel_mut(x, y);
                px[0] = (bg[0] as f32 * cov + px[0] as f32 * (1.0 - cov)).round() as u8;
                px[1] = (bg[1] as f32 * cov + px[1] as f32 * (1.0 - cov)).round() as u8;
                px[2] = (bg[2] as f32 * cov + px[2] as f32 * (1.0 - cov)).round() as u8;
                px[3] = 255;
            }
        }
    }
    let scale = (logo_box as f32 / logo.width().max(1) as f32)
        .min(logo_box as f32 / logo.height().max(1) as f32);
    let lw = (logo.width() as f32 * scale).round().max(1.0) as u32;
    let lh = (logo.height() as f32 * scale).round().max(1.0) as u32;
    let resized = resize_premultiplied(logo, lw, lh, FilterType::Lanczos3).to_rgba8();
    let ox = ((w.saturating_sub(lw)) / 2) as i64;
    let oy = ((h.saturating_sub(lh)) / 2) as i64;
    image::imageops::overlay(raster, &resized, ox, oy);
}

fn write_qr_vector_pdf(
    code: &QrCode,
    fg: [u8; 3],
    bg: [u8; 3],
    size_px: u32,
    logo: Option<&DynamicImage>,
    out_path: &Path,
) -> Result<(), String> {
    let quiet = 4usize;
    let mod_n = code.width();
    let total_mods = mod_n + quiet * 2;
    let page_side = (size_px as f32).clamp(128.0, 2048.0);
    let cell = page_side / total_mods as f32;

    let mut doc = Document::new();
    let mut page = doc.start_page_with(
        PageSettings::from_wh(page_side, page_side)
            .ok_or_else(|| "Invalid QR PDF page size".to_string())?,
    );
    let mut surface = page.surface();

    // Background rect.
    if let Some(rect) = Rect::from_xywh(0.0, 0.0, page_side, page_side) {
        let mut pb = PathBuilder::new();
        pb.push_rect(rect);
        if let Some(p) = pb.finish() {
            surface.set_fill(Some(Fill {
                paint: PdfRgb::new(bg[0], bg[1], bg[2]).into(),
                ..Default::default()
            }));
            surface.draw_path(&p);
        }
    }

    // Batch dark modules into a single vector path.
    let mut pb = PathBuilder::new();
    let colors = code.to_colors();
    for y in 0..mod_n {
        let mut x = 0usize;
        while x < mod_n {
            if colors[y * mod_n + x] == QrColor::Dark {
                let start_x = x;
                while x < mod_n && colors[y * mod_n + x] == QrColor::Dark {
                    x += 1;
                }
                let rx = (start_x + quiet) as f32 * cell;
                let ry = (y + quiet) as f32 * cell;
                let rw = (x - start_x) as f32 * cell;
                if let Some(rect) = Rect::from_xywh(rx, ry, rw, cell) {
                    pb.push_rect(rect);
                }
            } else {
                x += 1;
            }
        }
    }
    if let Some(p) = pb.finish() {
        surface.set_fill(Some(Fill {
            paint: PdfRgb::new(fg[0], fg[1], fg[2]).into(),
            ..Default::default()
        }));
        surface.draw_path(&p);
    }

    if let Some(logo_img) = logo {
        let logo_box = page_side * 0.22;
        let pad = logo_box * 0.14;
        let bg_side = logo_box + pad * 2.0;
        let bx = (page_side - bg_side) * 0.5;
        let by = (page_side - bg_side) * 0.5;
        if let Some(rect) = Rect::from_xywh(bx, by, bg_side, bg_side) {
            let mut lpb = PathBuilder::new();
            lpb.push_rect(rect);
            if let Some(lp) = lpb.finish() {
                surface.set_fill(Some(Fill {
                    paint: PdfRgb::new(bg[0], bg[1], bg[2]).into(),
                    ..Default::default()
                }));
                surface.draw_path(&lp);
            }
        }
        if let Ok(png_bytes) = encode_image_bytes(logo_img, "png", 100) {
            if let Ok(kimg) = KrillaImage::from_png(png_bytes.into(), true) {
                let s = (logo_box / logo_img.width().max(1) as f32)
                    .min(logo_box / logo_img.height().max(1) as f32);
                let dw = (logo_img.width() as f32 * s).max(1.0);
                let dh = (logo_img.height() as f32 * s).max(1.0);
                surface.push_transform(&krilla::geom::Transform::from_translate(
                    (page_side - dw) * 0.5,
                    (page_side - dh) * 0.5,
                ));
                if let Some(sz) = Size::from_wh(dw, dh) {
                    surface.draw_image(kimg, sz);
                }
                surface.pop();
            }
        }
    }

    surface.finish();
    page.finish();
    let pdf_bytes = doc
        .finish()
        .map_err(|e| format!("Failed to write QR PDF: {:?}", e))?;
    crate::state::write_file_atomic(out_path, &pdf_bytes)
}

pub fn render_qr_preview(content: &str, fg_hex: &str, bg_hex: &str) -> Result<PreviewBitmap, String> {
    render_qr_preview_ex(content, fg_hex, bg_hex, QrEcLevel::M, None)
}

pub fn render_qr_preview_ex(
    content: &str,
    fg_hex: &str,
    bg_hex: &str,
    ec_level: QrEcLevel,
    logo_path: Option<&Path>,
) -> Result<PreviewBitmap, String> {
    let data = content.trim();
    if data.is_empty() {
        return Err("Enter text or a URL for the QR code".into());
    }
    let effective_ec = if logo_path.is_some() {
        EcLevel::H
    } else {
        ec_level.to_qr()
    };
    let code = QrCode::with_error_correction_level(data.as_bytes(), effective_ec)
        .map_err(|e| format!("QR encoding failed: {}", e))?;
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
    let mut raster = rasterize_svg_no_fonts(svg_markup.as_bytes(), 384)?.to_rgba8();
    if let Some(lp) = logo_path {
        let logo = load_image_oriented(lp)?;
        composite_qr_logo(&mut raster, &logo, bg);
    }
    Ok(make_preview(&DynamicImage::ImageRgba8(raster), 512))
}

#[allow(clippy::too_many_arguments)]
pub fn generate_qr_code_ex(
    content: &str,
    out_dir: &Path,
    fg_hex: &str,
    bg_hex: &str,
    size_px: u32,
    out_ext: &str,
    ec_level: QrEcLevel,
    logo_path: Option<&Path>,
) -> Result<(PathBuf, Option<PreviewBitmap>), String> {
    let data = content.trim();
    if data.is_empty() {
        return Err("Enter text or a URL for the QR code".into());
    }
    let logo_img = match logo_path {
        Some(lp) => Some(load_image_oriented(lp)?),
        None => None,
    };
    let effective_ec = if logo_img.is_some() {
        EcLevel::H
    } else {
        ec_level.to_qr()
    };
    let code = QrCode::with_error_correction_level(data.as_bytes(), effective_ec)
        .map_err(|e| format!("QR encoding failed: {}", e))?;
    let fg = parse_hex_color(fg_hex, [17, 17, 17]);
    let bg = parse_hex_color(bg_hex, [255, 255, 255]);
    let fg_str = format!("#{:02x}{:02x}{:02x}", fg[0], fg[1], fg[2]);
    let bg_str = format!("#{:02x}{:02x}{:02x}", bg[0], bg[1], bg[2]);
    let target_px = size_px.clamp(128, 2048);

    let ext = out_ext.trim_start_matches('.').to_ascii_lowercase();
    let out_path = image_output_path(out_dir, "qrcode", "", &ext);
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;

    if ext == "svg" {
        let mut svg_markup = code
            .render::<svg::Color<'_>>()
            .min_dimensions(target_px, target_px)
            .dark_color(svg::Color(&fg_str))
            .light_color(svg::Color(&bg_str))
            .quiet_zone(true)
            .build();
        if let Some(ref logo) = logo_img {
            let png_bytes = encode_image_bytes(logo, "png", 100)?;
            let b64 = B64_STD.encode(&png_bytes);
            if let Some(end_idx) = svg_markup.rfind("</svg>") {
                let side = target_px as f32;
                let lb = side * 0.22;
                let pad = lb * 0.14;
                let bg_s = lb + pad * 2.0;
                let bx = (side - bg_s) * 0.5;
                let lx = (side - lb) * 0.5;
                let inject = format!(
                    "<rect x=\"{:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{:.1}\" rx=\"{:.1}\" fill=\"{}\"/><image href=\"data:image/png;base64,{}\" x=\"{:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{:.1}\" preserveAspectRatio=\"xMidYMid meet\"/>",
                    bx, bx, bg_s, bg_s, bg_s * 0.18, bg_str, b64, lx, lx, lb, lb
                );
                // Ensure viewBox matches target_px for embedded overlay alignment.
                let viewbox_ok = svg_markup.contains(&format!("viewBox=\"0 0 {} {}\"", target_px, target_px));
                if viewbox_ok {
                    svg_markup.insert_str(end_idx, &inject);
                } else {
                    // Use percentage coordinates so overlay stays centered in module-unit viewBox.
                    let pct_inject = format!(
                        "<rect x=\"36%\" y=\"36%\" width=\"28%\" height=\"28%\" rx=\"4%\" fill=\"{}\"/><image href=\"data:image/png;base64,{}\" x=\"39%\" y=\"39%\" width=\"22%\" height=\"22%\" preserveAspectRatio=\"xMidYMid meet\"/>",
                        bg_str, b64
                    );
                    svg_markup.insert_str(end_idx, &pct_inject);
                }
            }
        }
        crate::state::write_file_atomic(&out_path, svg_markup.as_bytes())?;
        return Ok((out_path, None));
    }

    if ext == "pdf" {
        write_qr_vector_pdf(&code, fg, bg, target_px, logo_img.as_ref(), &out_path)?;
        return Ok((out_path, None));
    }

    let svg_markup = code
        .render::<svg::Color<'_>>()
        .min_dimensions(target_px, target_px)
        .dark_color(svg::Color(&fg_str))
        .light_color(svg::Color(&bg_str))
        .quiet_zone(true)
        .build();
    let mut rgba = rasterize_svg_no_fonts(svg_markup.as_bytes(), target_px)?.to_rgba8();
    if let Some(ref logo) = logo_img {
        composite_qr_logo(&mut rgba, logo, bg);
    }
    let raster = DynamicImage::ImageRgba8(rgba);
    let preview = make_preview(&raster, 512);
    save_image_hq(&raster, &out_path, &ext, 95)?;
    Ok((out_path, Some(preview)))
}

pub fn generate_qr_code(
    content: &str,
    out_dir: &Path,
    fg_hex: &str,
    bg_hex: &str,
    size_px: u32,
    out_ext: &str,
) -> Result<(PathBuf, PreviewBitmap), String> {
    let (out_path, prev) = generate_qr_code_ex(
        content,
        out_dir,
        fg_hex,
        bg_hex,
        size_px,
        out_ext,
        QrEcLevel::M,
        None,
    )?;
    let preview = match prev {
        Some(p) => p,
        None => render_qr_preview(content, fg_hex, bg_hex)?,
    };
    Ok((out_path, preview))
}

fn is_avif_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= 12
        && &bytes[4..8] == b"ftyp"
        && matches!(&bytes[8..12], b"avif" | b"avis" | b"mif1" | b"miaf")
}

fn sniff_image_mime(bytes: &[u8], fallback_ext: &str) -> &'static str {
    if let Ok(fmt) = image::guess_format(bytes) {
        return match fmt {
            image::ImageFormat::Png => "image/png",
            image::ImageFormat::Jpeg => "image/jpeg",
            image::ImageFormat::WebP => "image/webp",
            image::ImageFormat::Gif => "image/gif",
            image::ImageFormat::Bmp => "image/bmp",
            image::ImageFormat::Ico => "image/x-icon",
            image::ImageFormat::Tiff => "image/tiff",
            _ => "application/octet-stream",
        };
    }
    if is_avif_bytes(bytes) {
        return "image/avif";
    }
    let head_low = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).to_ascii_lowercase();
    if head_low.contains("<svg") {
        return "image/svg+xml";
    }
    match fallback_ext {
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "avif" => "image/avif",
        "tiff" | "tif" => "image/tiff",
        _ => "image/png",
    }
}

pub fn encode_image_base64(input: &Path, fmt: Base64Format) -> Result<String, String> {
    const MAX_ENCODE_BYTES: u64 = 50 * 1024 * 1024;
    let meta = fs::metadata(input).map_err(|e| format!("Failed to read image: {}", e))?;
    if meta.len() > MAX_ENCODE_BYTES {
        return Err("Image exceeds the 50 MB Base64 encoding limit.".into());
    }
    let bytes = fs::read(input).map_err(|e| format!("Failed to read image: {}", e))?;
    let ext = input
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "png".into());
    let mime = sniff_image_mime(&bytes, &ext);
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
    // Parse <img ...> attributes quote-aware so `alt="my src='bad'"` and `data-src=` are skipped.
    if let Some(img_start) = low.find("<img") {
        let ab = s.as_bytes();
        let mut i = img_start + 4;
        while i < ab.len() {
            while i < ab.len() && ab[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= ab.len() || ab[i] == b'>' || (ab[i] == b'/' && ab.get(i + 1) == Some(&b'>')) {
                break;
            }
            let ns = i;
            while i < ab.len() && !ab[i].is_ascii_whitespace() && ab[i] != b'=' && ab[i] != b'>' {
                i += 1;
            }
            let attr_name = &low[ns..i];
            while i < ab.len() && ab[i].is_ascii_whitespace() {
                i += 1;
            }
            let mut val_inner: Option<&str> = None;
            if i < ab.len() && ab[i] == b'=' {
                i += 1;
                while i < ab.len() && ab[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i < ab.len() && (ab[i] == b'"' || ab[i] == b'\'') {
                    let q = ab[i];
                    i += 1;
                    let vs = i;
                    while i < ab.len() && ab[i] != q {
                        i += 1;
                    }
                    val_inner = Some(s[vs..i].trim());
                    if i < ab.len() {
                        i += 1;
                    }
                } else {
                    let vs = i;
                    while i < ab.len() && !ab[i].is_ascii_whitespace() && ab[i] != b'>' {
                        i += 1;
                    }
                    val_inner = Some(s[vs..i].trim());
                }
            }
            if attr_name == "src" {
                if let Some(val) = val_inner {
                    return val;
                }
            }
        }
    }
    // Unwrap CSS url(...)
    if let Some(url_pos) = low.find("url(") {
        let after = &s[url_pos + 4..];
        if let Some(end) = after.find(')') {
            let inner = after[..end].trim();
            return inner.trim_matches(|c| c == '"' || c == '\'').trim();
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
        } else if header.contains("image/avif") {
            Some("avif")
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
        .or_else(|_| B64_STD_NO_PAD.decode(clean.as_bytes()))
        .or_else(|_| B64_URL.decode(clean.as_bytes()))
        .or_else(|_| B64_URL_NO_PAD.decode(clean.as_bytes()))
        .map_err(|e| format!("Invalid Base64 data: {}", e))?;
    if bytes.is_empty() {
        return Err("Decoded Base64 data is empty".into());
    }
    if bytes.len() > MAX_DECODED_LEN {
        return Err("Decoded image exceeds the 32 MB safety limit".into());
    }

    // Detect binary raster magic bytes BEFORE checking `<svg` so XMP/EXIF strings don't misclassify JPEGs/PNGs.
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
    } else if is_avif_bytes(&bytes) {
        "avif"
    } else {
        let full_low = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
        if full_low.contains("<svg")
            && usvg::Tree::from_data(&bytes, &safe_usvg_options(false)).is_ok()
        {
            "svg"
        } else {
            return Err("Decoded bytes are not a recognized image format".into());
        }
    };

    let out_path = image_output_path(out_dir, "decoded", "", ext);
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    crate::state::write_file_atomic(&out_path, &bytes)?;
    Ok(out_path)
}

fn square_pad_image(img: &DynamicImage, side: u32, bg: Option<[u8; 3]>) -> RgbaImage {
    let base_px = match bg {
        Some(c) => Rgba([c[0], c[1], c[2], 255]),
        None => Rgba([0, 0, 0, 0]),
    };
    let mut canvas = RgbaImage::from_pixel(side, side, base_px);
    let s = (side as f32 / img.width().max(1) as f32)
        .min(side as f32 / img.height().max(1) as f32);
    let rw = (img.width() as f32 * s).round().clamp(1.0, side as f32) as u32;
    let rh = (img.height() as f32 * s).round().clamp(1.0, side as f32) as u32;
    let resized = resize_premultiplied(img, rw, rh, FilterType::Lanczos3).to_rgba8();
    let ox = ((side.saturating_sub(rw)) / 2) as i64;
    let oy = ((side.saturating_sub(rh)) / 2) as i64;
    image::imageops::overlay(&mut canvas, &resized, ox, oy);
    canvas
}

fn build_multi_res_ico(img: &DynamicImage, sizes: &[u32]) -> Result<Vec<u8>, String> {
    let mut png_blobs = Vec::with_capacity(sizes.len());
    for &s in sizes {
        let sq = DynamicImage::ImageRgba8(square_pad_image(img, s, None));
        let blob = encode_image_bytes(&sq, "png", 100)?;
        png_blobs.push((s, blob));
    }

    let mut ico = Vec::new();
    ico.extend_from_slice(&0u16.to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&(png_blobs.len() as u16).to_le_bytes());

    let mut offset = 6u32 + (png_blobs.len() as u32) * 16;
    for (s, blob) in &png_blobs {
        let dim_byte = if *s >= 256 { 0u8 } else { *s as u8 };
        ico.push(dim_byte);
        ico.push(dim_byte);
        ico.push(0);
        ico.push(0);
        ico.extend_from_slice(&1u16.to_le_bytes());
        ico.extend_from_slice(&32u16.to_le_bytes());
        ico.extend_from_slice(&(blob.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += blob.len() as u32;
    }
    for (_, blob) in png_blobs {
        ico.extend_from_slice(&blob);
    }
    Ok(ico)
}

pub fn generate_favicon_ico_ex(
    input: &Path,
    out_dir: &Path,
    include_web_pack: bool,
    apple_bg: [u8; 3],
) -> Result<PathBuf, String> {
    let img = load_image_oriented(input)?;
    let ico_bytes = build_multi_res_ico(&img, &[16, 32, 48, 64, 128, 256])?;
    if !include_web_pack {
        let out_path = image_output_path(out_dir, "favicon", "", "ico");
        fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
        crate::state::write_file_atomic(&out_path, &ico_bytes)?;
        return Ok(out_path);
    }

    let mut entries = vec![("favicon.ico".to_string(), ico_bytes)];
    for (name, sz, bg) in [
        ("favicon-16x16.png", 16, None),
        ("favicon-32x32.png", 32, None),
        // iOS replaces transparent pixels in apple-touch-icon with black.
        ("apple-touch-icon.png", 180, Some(apple_bg)),
        ("android-chrome-192x192.png", 192, None),
        ("android-chrome-512x512.png", 512, None),
    ] {
        let sq = DynamicImage::ImageRgba8(square_pad_image(&img, sz, bg));
        entries.push((name.into(), encode_image_bytes(&sq, "png", 100)?));
    }
    let hex_bg = format!("#{:02x}{:02x}{:02x}", apple_bg[0], apple_bg[1], apple_bg[2]);
    let manifest = format!(
        r#"{{
  "name": "App",
  "short_name": "App",
  "icons": [
    {{ "src": "/android-chrome-192x192.png", "sizes": "192x192", "type": "image/png" }},
    {{ "src": "/android-chrome-512x512.png", "sizes": "512x512", "type": "image/png" }}
  ],
  "theme_color": "{0}",
  "background_color": "{0}",
  "display": "standalone"
}}"#,
        hex_bg
    );
    entries.push(("site.webmanifest".into(), manifest.into_bytes()));
    let out_zip = image_output_path(out_dir, &source_stem(input), "favicons", "zip");
    super::create_zip_from_entries(&out_zip, entries)?;
    Ok(out_zip)
}

pub fn generate_favicon_ico(
    input: &Path,
    out_dir: &Path,
    include_web_pack: bool,
) -> Result<PathBuf, String> {
    generate_favicon_ico_ex(input, out_dir, include_web_pack, [255, 255, 255])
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
    let h_deg = (h.round() as i32).rem_euclid(360) as u16;
    (
        h_deg,
        (s * 100.0).round().clamp(0.0, 100.0) as u8,
        (l * 100.0).round().clamp(0.0, 100.0) as u8,
    )
}

fn relative_luminance(rgb: [u8; 3]) -> f32 {
    let lin = |c: u8| -> f32 {
        let s = c as f32 / 255.0;
        // WCAG 2.1 sRGB linearization threshold.
        if s <= 0.04045 {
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
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return SampledColor {
            rgb: [0, 0, 0],
            alpha: 255,
            hex: "#000000".into(),
            hsl: (0, 0, 0),
            contrast_white: 21.0,
            contrast_black: 1.0,
        };
    }
    let x = (norm_x.clamp(0.0, 1.0) * (w - 1) as f32).round() as u32;
    let y = (norm_y.clamp(0.0, 1.0) * (h - 1) as f32).round() as u32;
    let px = img.get_pixel(x.min(w - 1), y.min(h - 1));
    let rgb = [px[0], px[1], px[2]];
    SampledColor {
        rgb,
        alpha: px[3],
        hex: format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2]),
        hsl: rgb_to_hsl(rgb[0], rgb[1], rgb[2]),
        contrast_white: wcag_contrast(rgb, [255, 255, 255]),
        contrast_black: wcag_contrast(rgb, [0, 0, 0]),
    }
}

pub fn extract_dominant_palette_ex(img: &DynamicImage, count: usize) -> Vec<([u8; 3], f32)> {
    let thumb = resize_premultiplied(img, {
        let s = (128.0 / img.width().max(img.height()).max(1) as f32).min(1.0);
        (img.width() as f32 * s).round().max(1.0) as u32
    }, {
        let s = (128.0 / img.width().max(img.height()).max(1) as f32).min(1.0);
        (img.height() as f32 * s).round().max(1.0) as u32
    }, FilterType::Triangle).to_rgba8();

    let n = count.clamp(2, 12);
    let samples: Vec<[u8; 3]> = thumb
        .pixels()
        .filter(|p| p[3] >= 128)
        .map(|p| [p[0], p[1], p[2]])
        .collect();
    if samples.is_empty() {
        return Vec::new();
    }
    let palette = quantize_median_cut_kmeans(&samples, n);
    let mut counts = vec![0usize; palette.len()];
    for s in &samples {
        let mut best_i = 0usize;
        let mut best_d = u32::MAX;
        for (i, c) in palette.iter().enumerate() {
            let dr = s[0] as i32 - c[0] as i32;
            let dg = s[1] as i32 - c[1] as i32;
            let db = s[2] as i32 - c[2] as i32;
            let d = (dr * dr + dg * dg + db * db) as u32;
            if d < best_d {
                best_d = d;
                best_i = i;
            }
        }
        counts[best_i] += 1;
    }
    let total = samples.len().max(1) as f32;
    let mut swatches: Vec<([u8; 3], f32)> = palette
        .into_iter()
        .zip(counts)
        .filter(|(_, c)| *c > 0)
        .map(|(rgb, c)| (rgb, c as f32 * 100.0 / total))
        .collect();
    swatches.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    swatches
}

pub fn extract_dominant_palette(img: &DynamicImage, count: usize) -> Vec<[u8; 3]> {
    extract_dominant_palette_ex(img, count)
        .into_iter()
        .map(|(rgb, _)| rgb)
        .collect()
}

fn align_image_b_to_a(img_b: &DynamicImage, target_w: u32, target_h: u32) -> RgbaImage {
    if img_b.width() == target_w && img_b.height() == target_h {
        return img_b.to_rgba8();
    }
    let s = (target_w as f32 / img_b.width().max(1) as f32)
        .min(target_h as f32 / img_b.height().max(1) as f32);
    let rw = (img_b.width() as f32 * s).round().clamp(1.0, target_w as f32) as u32;
    let rh = (img_b.height() as f32 * s).round().clamp(1.0, target_h as f32) as u32;
    let fit_b = resize_premultiplied(img_b, rw, rh, FilterType::Lanczos3).to_rgba8();
    let mut canvas = RgbaImage::from_pixel(target_w, target_h, Rgba([0, 0, 0, 0]));
    let ox = ((target_w.saturating_sub(rw)) / 2) as i64;
    let oy = ((target_h.saturating_sub(rh)) / 2) as i64;
    image::imageops::replace(&mut canvas, &fit_b, ox, oy);
    canvas
}

fn premultiply_px(p: [u8; 4]) -> [f32; 4] {
    let a = p[3] as f32 / 255.0;
    [p[0] as f32 * a, p[1] as f32 * a, p[2] as f32 * a, p[3] as f32]
}

fn compute_ssim_blocks(a: &RgbaImage, b: &RgbaImage) -> f32 {
    let (w, h) = a.dimensions();
    if w == 0 || h == 0 {
        return 1.0;
    }
    let luma = |p: [u8; 4]| -> f64 {
        let af = p[3] as f64 / 255.0;
        (0.2126 * p[0] as f64 + 0.7152 * p[1] as f64 + 0.0722 * p[2] as f64) * af
    };
    const C1: f64 = (0.01 * 255.0) * (0.01 * 255.0);
    const C2: f64 = (0.03 * 255.0) * (0.03 * 255.0);
    let blk = 8u32;
    let mut sum_ssim = 0.0f64;
    let mut blocks = 0u64;
    let mut y = 0u32;
    while y < h {
        let bh = blk.min(h - y);
        let mut x = 0u32;
        while x < w {
            let bw = blk.min(w - x);
            let n = (bw * bh) as f64;
            let (mut ma, mut mb) = (0.0f64, 0.0f64);
            for dy in 0..bh {
                for dx in 0..bw {
                    ma += luma(a.get_pixel(x + dx, y + dy).0);
                    mb += luma(b.get_pixel(x + dx, y + dy).0);
                }
            }
            ma /= n;
            mb /= n;
            let (mut va, mut vb, mut cov) = (0.0f64, 0.0f64, 0.0f64);
            for dy in 0..bh {
                for dx in 0..bw {
                    let da = luma(a.get_pixel(x + dx, y + dy).0) - ma;
                    let db = luma(b.get_pixel(x + dx, y + dy).0) - mb;
                    va += da * da;
                    vb += db * db;
                    cov += da * db;
                }
            }
            va /= n;
            vb /= n;
            cov /= n;
            let num = (2.0 * ma * mb + C1) * (2.0 * cov + C2);
            let den = (ma * ma + mb * mb + C1) * (va + vb + C2);
            sum_ssim += if den > 0.0 { num / den } else { 1.0 };
            blocks += 1;
            x += blk;
        }
        y += blk;
    }
    if blocks == 0 {
        1.0
    } else {
        (sum_ssim / blocks as f64).clamp(-1.0, 1.0) as f32
    }
}

fn build_diff_heatmap(a: &RgbaImage, b: &RgbaImage) -> RgbaImage {
    let (w, h) = a.dimensions();
    let mut out = RgbaImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let pa = premultiply_px(a.get_pixel(x, y).0);
            let pb = premultiply_px(b.get_pixel(x, y).0);
            let mag = ((pa[0] - pb[0]).abs()
                + (pa[1] - pb[1]).abs()
                + (pa[2] - pb[2]).abs()
                + (pa[3] - pb[3]).abs())
                / (4.0 * 255.0);
            if mag < 0.02 {
                let l = ((0.2126 * pa[0] + 0.7152 * pa[1] + 0.0722 * pa[2]) * 0.35).round() as u8;
                out.put_pixel(x, y, Rgba([l, l, l, 255]));
            } else {
                let boost = (mag * 3.0).clamp(0.25, 1.0);
                out.put_pixel(
                    x,
                    y,
                    Rgba([
                        (255.0 * boost).round() as u8,
                        (140.0 * (1.0 - boost)).round() as u8,
                        30,
                        255,
                    ]),
                );
            }
        }
    }
    out
}

pub fn compare_images_metrics(img_a: &DynamicImage, img_b: &DynamicImage) -> CompareReport {
    let full_a = img_a.to_rgba8();
    let (fw, fh) = full_a.dimensions();
    let full_b = align_image_b_to_a(img_b, fw, fh);

    let mut sum_abs = 0.0f64;
    let mut sum_sq = 0.0f64;
    let raw_a = full_a.as_raw();
    let raw_b = full_b.as_raw();
    for (pa_raw, pb_raw) in raw_a.as_chunks::<4>().0.iter().zip(raw_b.as_chunks::<4>().0) {
        let pa = premultiply_px(*pa_raw);
        let pb = premultiply_px(*pb_raw);
        for c in 0..4 {
            let d = (pa[c] - pb[c]) as f64;
            sum_abs += d.abs() / 255.0;
            sum_sq += d * d;
        }
    }
    let samples = (fw as f64 * fh as f64 * 4.0).max(1.0);
    let similarity_pct = ((1.0 - (sum_abs / samples)) * 100.0).clamp(0.0, 100.0) as f32;
    let mse = sum_sq / samples;
    let psnr_db = if mse <= 1e-12 {
        f32::INFINITY
    } else {
        (10.0 * ((255.0f64 * 255.0) / mse).log10()) as f32
    };
    let ssim = compute_ssim_blocks(&full_a, &full_b);

    let pa_prev = resize_premultiplied(img_a, {
        let s = (640.0 / fw.max(fh).max(1) as f32).min(1.0);
        (fw as f32 * s).round().max(1.0) as u32
    }, {
        let s = (640.0 / fw.max(fh).max(1) as f32).min(1.0);
        (fh as f32 * s).round().max(1.0) as u32
    }, FilterType::Triangle).to_rgba8();
    let pb_prev = align_image_b_to_a(img_b, pa_prev.width(), pa_prev.height());
    let heat = build_diff_heatmap(&pa_prev, &pb_prev);
    let (hw, hh) = heat.dimensions();
    CompareReport {
        diff_preview: PreviewBitmap {
            width: hw,
            height: hh,
            orig_width: fw,
            orig_height: fh,
            rgba: heat.into_raw(),
        },
        similarity_pct,
        psnr_db,
        ssim,
    }
}

pub fn compare_images_diff(img_a: &DynamicImage, img_b: &DynamicImage) -> (PreviewBitmap, f32) {
    let rep = compare_images_metrics(img_a, img_b);
    (rep.diff_preview, rep.similarity_pct)
}

pub fn export_compare_image(
    img_a: &DynamicImage,
    img_b: &DynamicImage,
    out_dir: &Path,
    side_by_side: bool,
    out_ext: &str,
) -> Result<PathBuf, String> {
    let full_a = img_a.to_rgba8();
    let (w, h) = full_a.dimensions();
    let full_b = align_image_b_to_a(img_b, w, h);
    let (out_img, suffix) = if side_by_side {
        let gap = (w / 100).clamp(4, 16);
        let cw = w
            .checked_mul(2)
            .and_then(|v| v.checked_add(gap))
            .ok_or_else(|| "Combined comparison image too wide.".to_string())?;
        super::check_canvas_budget(cw, h)?;
        let mut canvas = RgbaImage::from_pixel(cw, h, Rgba([20, 20, 24, 255]));
        image::imageops::overlay(&mut canvas, &full_a, 0, 0);
        image::imageops::overlay(&mut canvas, &full_b, (w + gap) as i64, 0);
        (DynamicImage::ImageRgba8(canvas), "sidebyside")
    } else {
        let heat = build_diff_heatmap(&full_a, &full_b);
        (DynamicImage::ImageRgba8(heat), "diff")
    };
    let ext = out_ext.trim_start_matches('.').to_ascii_lowercase();
    let out_path = image_output_path(out_dir, "compare", suffix, &ext);
    save_image_hq(&out_img, &out_path, &ext, 95)?;
    Ok(out_path)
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

struct TempProfileGuard(Option<PathBuf>);
impl Drop for TempProfileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            for _ in 0..4 {
                if fs::remove_dir_all(&p).is_ok() || !p.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(150));
            }
        }
    }
}

struct ConnCountGuard(Arc<AtomicUsize>);
impl Drop for ConnCountGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Loopback-only RFC 1928 SOCKS5 CONNECT proxy blocking private/local IPs & DNS rebinding
/// across HTTP(S), WebSockets (ws:// / wss://), and Web Workers inside headless Chromium.
pub(crate) struct SsrSafeSocksProxy {
    port: u16,
    stop: Arc<AtomicBool>,
    accept_thread: Option<std::thread::JoinHandle<()>>,
}

impl SsrSafeSocksProxy {
    pub(crate) fn start() -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("Failed to start SSRF guard proxy: {}", e))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("Failed to read proxy port: {}", e))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("Failed to configure proxy socket: {}", e))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let active = Arc::new(AtomicUsize::new(0));
        let accept_thread = std::thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if active.load(Ordering::Acquire) >= 64 {
                            continue;
                        }
                        active.fetch_add(1, Ordering::AcqRel);
                        let cg = ConnCountGuard(Arc::clone(&active));
                        let stop_h = Arc::clone(&stop_c);
                        let _ = std::thread::spawn(move || {
                            let _cg = cg;
                            handle_socks5_conn(stream, stop_h);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            port,
            stop,
            accept_thread: Some(accept_thread),
        })
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for SsrSafeSocksProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

fn is_blocked_hostname(host_raw: &str) -> bool {
    let h = host_raw
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    h.is_empty()
        || h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
        || h == "metadata.google.internal"
}

fn socks5_reply(stream: &mut TcpStream, rep: u8) {
    let _ = stream.write_all(&[0x05, rep, 0x00, 0x01, 0, 0, 0, 0, 0, 0]);
}

pub(crate) fn relay_half(mut src: TcpStream, mut dst: TcpStream, stop: &AtomicBool, done: &AtomicBool) {
    let mut buf = [0u8; 16 * 1024];
    while !stop.load(Ordering::Acquire) && !done.load(Ordering::Acquire) {
        match src.read(&mut buf) {
            Ok(0) => {
                let _ = dst.shutdown(std::net::Shutdown::Write);
                return;
            }
            Ok(n) => {
                if dst.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
    done.store(true, Ordering::Release);
}

fn handle_socks5_conn(mut client: TcpStream, stop: Arc<AtomicBool>) {
    let _ = client.set_nonblocking(false);
    let _ = client.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = client.set_write_timeout(Some(Duration::from_secs(5)));

    let mut greeting = [0u8; 2];
    if client.read_exact(&mut greeting).is_err() || greeting[0] != 0x05 {
        return;
    }
    let mut methods = vec![0u8; greeting[1] as usize];
    if !methods.is_empty() && client.read_exact(&mut methods).is_err() {
        return;
    }
    if !methods.contains(&0x00) {
        let _ = client.write_all(&[0x05, 0xFF]);
        return;
    }
    if client.write_all(&[0x05, 0x00]).is_err() {
        return;
    }

    let mut req_hdr = [0u8; 4];
    if client.read_exact(&mut req_hdr).is_err() || req_hdr[0] != 0x05 {
        return;
    }
    if req_hdr[1] != 0x01 {
        socks5_reply(&mut client, 0x07); // Command not supported (CONNECT only).
        return;
    }

    let target_addr: SocketAddr = match req_hdr[3] {
        0x01 => {
            let mut b = [0u8; 6];
            if client.read_exact(&mut b).is_err() {
                return;
            }
            let ip = IpAddr::V4(std::net::Ipv4Addr::new(b[0], b[1], b[2], b[3]));
            let port = u16::from_be_bytes([b[4], b[5]]);
            if is_blocked_ip(ip) {
                socks5_reply(&mut client, 0x02);
                return;
            }
            SocketAddr::new(ip, port)
        }
        0x04 => {
            let mut b = [0u8; 18];
            if client.read_exact(&mut b).is_err() {
                return;
            }
            let mut ip_b = [0u8; 16];
            ip_b.copy_from_slice(&b[..16]);
            let ip = IpAddr::V6(std::net::Ipv6Addr::from(ip_b));
            let port = u16::from_be_bytes([b[16], b[17]]);
            if is_blocked_ip(ip) {
                socks5_reply(&mut client, 0x02);
                return;
            }
            SocketAddr::new(ip, port)
        }
        0x03 => {
            let mut len_b = [0u8; 1];
            if client.read_exact(&mut len_b).is_err() {
                return;
            }
            let mut rest = vec![0u8; len_b[0] as usize + 2];
            if client.read_exact(&mut rest).is_err() {
                return;
            }
            let Ok(host_str) = std::str::from_utf8(&rest[..len_b[0] as usize]) else {
                socks5_reply(&mut client, 0x02);
                return;
            };
            let port = u16::from_be_bytes([rest[len_b[0] as usize], rest[len_b[0] as usize + 1]]);
            if is_blocked_hostname(host_str) {
                socks5_reply(&mut client, 0x02);
                return;
            }
            let clean = host_str.trim_matches(['[', ']']).trim_end_matches('.');
            if let Ok(ip) = clean.parse::<IpAddr>() {
                if is_blocked_ip(ip) {
                    socks5_reply(&mut client, 0x02);
                    return;
                }
                SocketAddr::new(ip, port)
            } else {
                let Ok(iter) = (clean, port).to_socket_addrs() else {
                    socks5_reply(&mut client, 0x04);
                    return;
                };
                let addrs: Vec<SocketAddr> = iter.collect();
                if addrs.is_empty() || addrs.iter().any(|a| is_blocked_ip(a.ip())) {
                    socks5_reply(&mut client, 0x02);
                    return;
                }
                // Connect directly to the verified IP to eliminate DNS-rebinding TOCTOU.
                addrs[0]
            }
        }
        _ => {
            socks5_reply(&mut client, 0x08);
            return;
        }
    };

    let Ok(remote) = TcpStream::connect_timeout(&target_addr, Duration::from_secs(10)) else {
        socks5_reply(&mut client, 0x05);
        return;
    };
    socks5_reply(&mut client, 0x00);

    let _ = client.set_read_timeout(Some(Duration::from_millis(200)));
    let _ = remote.set_read_timeout(Some(Duration::from_millis(200)));
    let _ = remote.set_write_timeout(Some(Duration::from_secs(5)));
    let (Ok(c_clone), Ok(r_clone)) = (client.try_clone(), remote.try_clone()) else {
        return;
    };
    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let stop_bg = Arc::clone(&stop);
    let bg = std::thread::spawn(move || relay_half(r_clone, c_clone, &stop_bg, &done_bg));
    relay_half(client, remote, &stop, &done);
    let _ = bg.join();
}

struct BrowserGuard {
    child: std::process::Child,
    profile: PathBuf,
    _job: Option<crate::state::ScopedJob>,
    proxy: Option<SsrSafeSocksProxy>,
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
        self._job.take();
        self.proxy.take();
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
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<String, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    while Instant::now() < deadline {
        check_cancel(cancel)?;
        if let Ok(Some(st)) = child.try_wait() {
            return Err(format!("Headless browser exited early ({})", st));
        }
        if let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_secs(1)) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
            // Chromium DevTools rejects HTTP/1.0 with empty reply; use HTTP/1.1 with Content-Length framing.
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

pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let oct = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                || oct[0] == 0
                || (oct[0] == 100 && (64..=127).contains(&oct[1]))
                || (oct[0] == 192 && oct[1] == 0 && oct[2] == 0)
                || (oct[0] == 198 && (18..=19).contains(&oct[1]))
                || oct[0] >= 240
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_ip(IpAddr::V4(v4));
            }
            let segs = v6.segments();
            // NAT64 (64:ff9b::/96 & 64:ff9b:1::/48), 6to4 (2002::/16), Teredo (2001::/32), deprecated IPv4-compat (::/96), IPv4-translated (::ffff:0:0:0/96), site-local (fec0::/10).
            if (segs[0] == 0x0064 && segs[1] == 0xff9b && (segs[2..6] == [0; 4] || segs[2] == 0x0001))
                || segs[0] == 0x2002
                || (segs[0] == 0x2001 && segs[1] == 0x0000)
                || segs[0..6] == [0; 6]
                || (segs[0..4] == [0; 4] && segs[4] == 0xffff && segs[5] == 0)
                || (segs[0] & 0xffc0) == 0xfec0
            {
                return true;
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (segs[0] & 0xfe00) == 0xfc00
                || (segs[0] & 0xffc0) == 0xfe80
        }
    }
}

pub fn ensure_public_url(parsed: &Url) -> Result<(), String> {
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Only public http:// or https:// URLs are supported".into());
    }
    let raw_host = parsed
        .host_str()
        .ok_or_else(|| "URL must include a hostname".to_string())?
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if raw_host.is_empty()
        || raw_host == "localhost"
        || raw_host.ends_with(".localhost")
        || raw_host.ends_with(".local")
        || raw_host.ends_with(".internal")
        || raw_host == "metadata.google.internal"
    {
        return Err("Private or local network URLs cannot be captured".into());
    }
    if let Ok(ip) = raw_host.parse::<IpAddr>() {
        if is_blocked_ip(ip) {
            return Err("Private or local IP addresses cannot be captured".into());
        }
        return Ok(());
    }
    let port = parsed.port_or_known_default().unwrap_or(443);
    // Fail-closed DNS resolution: reject hostnames that fail to resolve or hit any private IP.
    let addrs = (raw_host.as_str(), port)
        .to_socket_addrs()
        .map_err(|_| "Failed to resolve hostname.".to_string())?;
    let mut saw_addr = false;
    for addr in addrs {
        saw_addr = true;
        if is_blocked_ip(addr.ip()) {
            return Err("URL resolves to a private or local IP address".into());
        }
    }
    if !saw_addr {
        return Err("Hostname resolved to no IP addresses.".into());
    }
    Ok(())
}

struct CdpClient {
    stream: TcpStream,
    next_id: u64,
    load_fired: bool,
    poisoned: bool,
    allow_loopback: bool,
    // shortcut: 2s DNS cache limits lookup latency, though Chromium's own resolver could still rebind inside the TTL without a local pinning proxy.
    host_cache: HashMap<String, (bool, Instant)>,
}

impl CdpClient {
    fn connect(port: u16, path: &str, allow_loopback: bool) -> Result<Self, String> {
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
            poisoned: false,
            allow_loopback,
            host_cache: HashMap::new(),
        })
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        if self.poisoned {
            return Err("CDP socket is closed".into());
        }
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
            .map_err(|e| {
                self.poisoned = true;
                format!("CDP frame send failed: {}", e)
            })?;
        self.stream.flush().map_err(|e| {
            self.poisoned = true;
            format!("CDP frame flush failed: {}", e)
        })
    }

    fn send_fire_and_forget(&mut self, method: &str, params: serde_json::Value) {
        self.next_id += 1;
        let id = self.next_id;
        let req = json!({ "id": id, "method": method, "params": params }).to_string();
        let _ = self.send_frame(0x1, req.as_bytes());
    }

    fn handle_event(&mut self, msg: &serde_json::Value) {
        match msg.get("method").and_then(|v| v.as_str()) {
            Some("Page.loadEventFired") => {
                self.load_fired = true;
            }
            Some("Page.javascriptDialogOpening") => {
                self.send_fire_and_forget("Page.handleJavaScriptDialog", json!({ "accept": false }));
            }
            Some("Fetch.requestPaused") => {
                let Some(params) = msg.get("params") else {
                    return;
                };
                let Some(req_id) = params.get("requestId").and_then(|v| v.as_str()) else {
                    return;
                };
                let url_str = params
                    .pointer("/request/url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let allowed = if url_str.starts_with("data:")
                    || url_str.starts_with("blob:")
                    || url_str == "about:blank"
                {
                    true
                } else if let Ok(u) = Url::parse(url_str) {
                    if self.allow_loopback {
                        matches!(u.scheme(), "http" | "https")
                    } else if !matches!(u.scheme(), "http" | "https") {
                        false
                    } else if let Some(host) = u.host_str() {
                        let key = format!(
                            "{}:{}",
                            host.trim_matches(['[', ']']).trim_end_matches('.').to_ascii_lowercase(),
                            u.port_or_known_default().unwrap_or(443)
                        );
                        if let Some(&(cached_ok, ts)) = self.host_cache.get(&key) {
                            if !cached_ok || ts.elapsed() < Duration::from_secs(2) {
                                cached_ok
                            } else {
                                let ok = ensure_public_url(&u).is_ok();
                                self.host_cache.insert(key, (ok, Instant::now()));
                                ok
                            }
                        } else {
                            let ok = ensure_public_url(&u).is_ok();
                            self.host_cache.insert(key, (ok, Instant::now()));
                            ok
                        }
                    } else {
                        false
                    }
                } else {
                    false
                };
                if allowed {
                    self.send_fire_and_forget("Fetch.continueRequest", json!({ "requestId": req_id }));
                } else {
                    self.send_fire_and_forget(
                        "Fetch.failRequest",
                        json!({ "requestId": req_id, "errorReason": "BlockedByClient" }),
                    );
                }
            }
            _ => {}
        }
    }

    fn read_exact_poll(
        &mut self,
        buf: &mut [u8],
        deadline: Instant,
        cancel: Option<&Arc<AtomicBool>>,
        allow_clean_timeout: bool,
    ) -> Result<(), String> {
        let mut read = 0usize;
        while read < buf.len() {
            check_cancel(cancel).inspect_err(|_| {
                self.poisoned = true;
            })?;
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                if !allow_clean_timeout || read > 0 {
                    self.poisoned = true;
                }
                return Err("Headless browser capture timed out".into());
            }
            let _ = self.stream.set_read_timeout(Some(rem.min(Duration::from_millis(500))));
            match self.stream.read(&mut buf[read..]) {
                Ok(0) => {
                    self.poisoned = true;
                    return Err("CDP WebSocket closed unexpectedly".into());
                }
                Ok(n) => read += n,
                Err(e) if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => {
                    continue;
                }
                Err(e) => {
                    self.poisoned = true;
                    return Err(format!("CDP frame read failed: {}", e));
                }
            }
        }
        Ok(())
    }

    fn recv_text(
        &mut self,
        deadline: Instant,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<String, String> {
        if self.poisoned {
            return Err("CDP socket is poisoned".into());
        }
        let mut accum = Vec::new();
        loop {
            let mut hdr = [0u8; 2];
            self.read_exact_poll(&mut hdr, deadline, cancel, accum.is_empty())?;
            let fin = (hdr[0] & 0x80) != 0;
            let opcode = hdr[0] & 0x0F;
            let masked = (hdr[1] & 0x80) != 0;
            let len7 = (hdr[1] & 0x7F) as u64;

            let payload_len = match len7 {
                0..=125 => len7,
                126 => {
                    let mut ext = [0u8; 2];
                    self.read_exact_poll(&mut ext, deadline, cancel, false)?;
                    u16::from_be_bytes(ext) as u64
                }
                _ => {
                    let mut ext = [0u8; 8];
                    self.read_exact_poll(&mut ext, deadline, cancel, false)?;
                    u64::from_be_bytes(ext)
                }
            };
            if payload_len > 64 * 1024 * 1024 {
                self.poisoned = true;
                return Err("CDP frame exceeds 64 MB limit".into());
            }
            let mask_key = if masked {
                let mut m = [0u8; 4];
                self.read_exact_poll(&mut m, deadline, cancel, false)?;
                Some(m)
            } else {
                None
            };
            let mut payload = vec![0u8; payload_len as usize];
            if !payload.is_empty() {
                self.read_exact_poll(&mut payload, deadline, cancel, false)?;
            }
            if let Some(m) = mask_key {
                for (i, byte) in payload.iter_mut().enumerate() {
                    *byte ^= m[i & 3];
                }
            }

            match opcode {
                0x8 => {
                    self.poisoned = true;
                    return Err("CDP WebSocket closed by browser".into());
                }
                0x9 => {
                    self.send_frame(0xA, &payload)?;
                }
                0xA => {}
                0x1 | 0x0 => {
                    accum.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(accum).map_err(|e| {
                            self.poisoned = true;
                            format!("CDP text decode failed: {}", e)
                        });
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
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<serde_json::Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let req = json!({ "id": id, "method": method, "params": params }).to_string();
        self.send_frame(0x1, req.as_bytes())?;
        loop {
            let txt = self.recv_text(deadline, cancel)?;
            let Ok(msg) = serde_json::from_str::<serde_json::Value>(&txt) else {
                continue;
            };
            if msg.get("id").is_none() {
                self.handle_event(&msg);
                continue;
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

    fn wait_for_load(&mut self, deadline: Instant, cancel: Option<&Arc<AtomicBool>>) {
        while !self.load_fired && !self.poisoned && Instant::now() < deadline {
            if check_cancel(cancel).is_err() {
                self.poisoned = true;
                break;
            }
            let Ok(txt) = self.recv_text(deadline, cancel) else {
                break;
            };
            if let Ok(msg) = serde_json::from_str::<serde_json::Value>(&txt) {
                if msg.get("id").is_none() {
                    self.handle_event(&msg);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn capture_url_to_image_inner(
    raw_url: &str,
    out_dir: &Path,
    width: u32,
    height: u32,
    full_page: bool,
    hidpi: bool,
    dark_mode: bool,
    out_ext: &str,
    cancel: Option<&Arc<AtomicBool>>,
    allow_loopback: bool,
) -> Result<PathBuf, String> {
    check_cancel(cancel)?;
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
    if !allow_loopback {
        ensure_public_url(&parsed)?;
    }
    let browser = find_chromium_browser()
        .ok_or_else(|| "No Chromium browser (Edge, Chrome, or Brave) found on this PC".to_string())?;

    let w = width.clamp(320, 3840);
    let h = height.clamp(240, 2160);
    let dpr = if hidpi { 2 } else { 1 };
    let ext = out_ext.trim_start_matches('.').to_ascii_lowercase();
    let host_stem: String = parsed
        .host_str()
        .unwrap_or("page")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let tmp_profile = std::env::temp_dir().join(format!("hustfy-shot-prof-{}", Uuid::new_v4()));
    let _ = fs::create_dir_all(&tmp_profile);

    let mut prof_guard = TempProfileGuard(Some(tmp_profile.clone()));

    let out_path = image_output_path(out_dir, &host_stem, "capture", &ext);
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;

    let proxy = if !allow_loopback {
        Some(SsrSafeSocksProxy::start()?)
    } else {
        None
    };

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
        "--disable-features=IsolateOrigins,site-per-process",
        "--webrtc-ip-handling-policy=disable_non_proxied_udp",
        "--hide-scrollbars",
        "--mute-audio",
    ]);
    if let Some(ref p) = proxy {
        // Route all TCP/HTTP(S)/WS(S)/Worker traffic through our IP-pinned SOCKS5 proxy, leaving only CDP loopback local.
        cmd.arg(format!("--proxy-server=socks5://127.0.0.1:{}", p.port()))
            .arg("--proxy-bypass-list=<-loopback>")
            .arg("--host-resolver-rules=MAP * ~NOTFOUND , EXCLUDE 127.0.0.1");
    }
    cmd.arg(format!("--remote-debugging-port={}", port))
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
        profile: prof_guard.0.take().unwrap(),
        _job: local_job,
        proxy,
    };

    let deadline = Instant::now() + Duration::from_secs(35);
    let discover_deadline = (Instant::now() + Duration::from_secs(10)).min(deadline);
    let ws_path = discover_cdp_page_path(port, &mut guard.child, discover_deadline, cancel)?;
    let mut cdp = CdpClient::connect(port, &ws_path, allow_loopback)?;

    cdp.call("Page.enable", json!({}), deadline, cancel)?;
    // Intercept redirects, iframes, and subresources so SSRF checks hold past initial DNS lookup.
    cdp.call(
        "Fetch.enable",
        json!({ "patterns": [{ "urlPattern": "*" }] }),
        deadline,
        cancel,
    )?;
    cdp.call(
        "Emulation.setDeviceMetricsOverride",
        json!({
            "width": w,
            "height": h,
            "deviceScaleFactor": dpr,
            "mobile": false
        }),
        deadline,
        cancel,
    )?;
    if dark_mode {
        let _ = cdp.call(
            "Emulation.setEmulatedMedia",
            json!({
                "features": [{ "name": "prefers-color-scheme", "value": "dark" }]
            }),
            deadline,
            cancel,
        );
    }
    cdp.load_fired = false;
    let nav = cdp.call(
        "Page.navigate",
        json!({ "url": parsed.as_str() }),
        deadline,
        cancel,
    )?;
    if let Some(err_text) = nav.get("errorText").and_then(|v| v.as_str()) {
        if !err_text.is_empty() {
            if !cdp.poisoned {
                let _ = cdp.call(
                    "Browser.close",
                    json!({}),
                    Instant::now() + Duration::from_secs(2),
                    None,
                );
            }
            return Err(format!("Page load failed: {}", err_text));
        }
    }

    let load_deadline = (Instant::now() + Duration::from_secs(15)).min(deadline);
    cdp.wait_for_load(load_deadline, cancel);
    check_cancel(cancel)?;

    // Wait for web fonts and trigger lazy-loaded assets on full-page captures.
    if !cdp.poisoned {
        let js = if full_page {
            "(async()=>{try{if(document.fonts&&document.fonts.ready)await Promise.race([document.fonts.ready,new Promise(r=>setTimeout(r,2000))]);const maxH=Math.min(document.body?document.body.scrollHeight:0,16000);for(let y=0;y<maxH;y+=Math.max(400,window.innerHeight)){window.scrollTo(0,y);await new Promise(r=>setTimeout(r,80));}window.scrollTo(0,0);await new Promise(r=>setTimeout(r,250));}catch(e){}return true;})()"
        } else {
            "(async()=>{try{if(document.fonts&&document.fonts.ready)await Promise.race([document.fonts.ready,new Promise(r=>setTimeout(r,2000))]);await new Promise(r=>setTimeout(r,250));}catch(e){}return true;})()"
        };
        let _ = cdp.call(
            "Runtime.evaluate",
            json!({ "expression": js, "awaitPromise": true, "returnByValue": true }),
            (Instant::now() + Duration::from_secs(6)).min(deadline),
            cancel,
        );
    }

    let capture_res: Result<(), String> = (|| {
        check_cancel(cancel)?;
        if ext == "pdf" {
            let res = cdp.call(
                "Page.printToPDF",
                json!({ "printBackground": true, "preferCSSPageSize": true }),
                deadline,
                cancel,
            )?;
            let data_b64 = res
                .get("data")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Browser did not return PDF data".to_string())?;
            let pdf_bytes = B64_STD
                .decode(data_b64.as_bytes())
                .map_err(|e| format!("Failed to decode PDF bytes: {}", e))?;
            crate::state::write_file_atomic(&out_path, &pdf_bytes)
        } else {
            let shot_params = if full_page {
                let metrics = cdp.call("Page.getLayoutMetrics", json!({}), deadline, cancel)?;
                let height_val = metrics
                    .pointer("/cssContentSize/height")
                    .or_else(|| metrics.pointer("/contentSize/height"))
                    .and_then(|v| v.as_f64())
                    .unwrap_or(h as f64);
                let max_css_h = (16_384 / dpr as u32).max(h);
                let full_h = (height_val.ceil() as u32).clamp(h, max_css_h);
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
            let res = cdp.call("Page.captureScreenshot", shot_params, deadline, cancel)?;
            let data_b64 = res
                .get("data")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Browser did not return screenshot data".to_string())?;
            let png_bytes = B64_STD
                .decode(data_b64.as_bytes())
                .map_err(|e| format!("Failed to decode screenshot bytes: {}", e))?;
            if ext == "png" {
                crate::state::write_file_atomic(&out_path, &png_bytes)
            } else {
                let img = image::load_from_memory(&png_bytes)
                    .map_err(|e| format!("Failed to decode screenshot image: {}", e))?;
                save_image_hq(&img, &out_path, &ext, 95)
            }
        }
    })();

    if !cdp.poisoned {
        let _ = cdp.call(
            "Browser.close",
            json!({}),
            Instant::now() + Duration::from_secs(2),
            None,
        );
    }
    drop(cdp);
    drop(guard);

    capture_res?;
    Ok(out_path)
}

#[allow(clippy::too_many_arguments)]
pub fn capture_url_to_image_ex(
    raw_url: &str,
    out_dir: &Path,
    width: u32,
    height: u32,
    full_page: bool,
    hidpi: bool,
    dark_mode: bool,
    out_ext: &str,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<PathBuf, String> {
    capture_url_to_image_inner(
        raw_url,
        out_dir,
        width,
        height,
        full_page,
        hidpi,
        dark_mode,
        out_ext,
        cancel,
        false,
    )
}

#[cfg(test)]
pub(crate) fn capture_url_to_image_for_test(
    raw_url: &str,
    out_dir: &Path,
    width: u32,
    height: u32,
    full_page: bool,
    out_ext: &str,
) -> Result<PathBuf, String> {
    capture_url_to_image_inner(
        raw_url,
        out_dir,
        width,
        height,
        full_page,
        false,
        false,
        out_ext,
        None,
        true,
    )
}

pub fn capture_url_to_image(
    raw_url: &str,
    out_dir: &Path,
    width: u32,
    height: u32,
    full_page: bool,
    out_ext: &str,
) -> Result<PathBuf, String> {
    capture_url_to_image_ex(
        raw_url,
        out_dir,
        width,
        height,
        full_page,
        false,
        false,
        out_ext,
        None,
    )
}
