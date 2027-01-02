use super::{
    check_cancel, encode_image_bytes, flatten_to_rgb, has_transparency, image_output_path,
    load_image_oriented, make_preview, resize_premultiplied, save_image_format_cancel, source_stem,
    PreviewBitmap, CREATE_NO_WINDOW,
};
use super::geometry::clamp_gif_frame_alpha;
use color_quant::NeuQuant;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{
    AnimationDecoder, DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageFormat,
    ImageReader, RgbaImage,
};
use krilla::geom::Size;
use krilla::image::Image as KrillaImage;
use krilla::page::PageSettings;
use krilla::Document;
use libloading::Library;
use lopdf::{Document as LopdfDoc, Object, ObjectId};
use std::collections::{BTreeMap, HashSet};
use std::ffi::{c_char, c_int, c_void};
use std::fs::{self, File};
use std::io::{Cursor, Read as _, Write as _};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

const MAX_PDF_BYTES: u64 = 256 * 1024 * 1024;
const MAX_PDF_TOTAL_DECODED: usize = 256 * 1024 * 1024;
const MAX_PDF_FIT_PT: f32 = 14_400.0;
const MAX_GIF_EXTRACT_FRAMES: usize = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PdfPageMode {
    Fit,
    A4,
    Letter,
}

impl PdfPageMode {
    pub const ALL: &'static [PdfPageMode] = &[Self::Fit, Self::A4, Self::Letter];

    pub fn label(self) -> &'static str {
        match self {
            Self::Fit => "Fit to image",
            Self::A4 => "A4 (210×297 mm)",
            Self::Letter => "Letter (8.5×11 in)",
        }
    }
}

pub fn write_images_to_pdf_path_cancel(
    inputs: &[PathBuf],
    dst: &Path,
    page_mode: PdfPageMode,
    margin_pt: f32,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<(), String> {
    if inputs.is_empty() {
        return Err("Select at least one image to merge into PDF".into());
    }
    let margin = margin_pt.clamp(0.0, 96.0);
    let mut doc = Document::new();

    for path in inputs {
        check_cancel(cancel)?;
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        let unrotated_jpg = if matches!(ext.as_str(), "jpg" | "jpeg") {
            let orient = ImageReader::open(path)
                .ok()
                .and_then(|r| r.with_guessed_format().ok())
                .and_then(|r| r.into_decoder().ok())
                .and_then(|mut d| d.orientation().ok())
                .unwrap_or(Orientation::NoTransforms);
            if orient == Orientation::NoTransforms {
                fs::read(path)
                    .ok()
                    .and_then(|raw| KrillaImage::from_jpeg(raw.into(), false).ok())
            } else {
                None
            }
        } else {
            None
        };

        let krilla_img = if let Some(jimg) = unrotated_jpg {
            jimg
        } else {
            let img = load_image_oriented(path)?;
            let opaque = !has_transparency(&img);
            let prefer_jpeg = opaque && matches!(ext.as_str(), "jpg" | "jpeg" | "webp" | "heic" | "heif" | "avif");
            if prefer_jpeg {
                let rgb = flatten_to_rgb(&img);
                let (w, h) = rgb.dimensions();
                let mut jpg_buf = Vec::new();
                let mut enc = JpegEncoder::new_with_quality(&mut jpg_buf, 92);
                enc.encode(rgb.as_raw(), w, h, ExtendedColorType::Rgb8)
                    .map_err(|e| format!("Failed to encode JPEG for PDF: {}", e))?;
                KrillaImage::from_jpeg(jpg_buf.into(), false)
                    .map_err(|e| format!("Failed to embed image into PDF: {:?}", e))?
            } else {
                let rgb = flatten_to_rgb(&img);
                let (w, h) = rgb.dimensions();
                let mut png_buf = Vec::new();
                let enc = PngEncoder::new_with_quality(
                    &mut png_buf,
                    CompressionType::Default,
                    PngFilter::Adaptive,
                );
                enc.write_image(rgb.as_raw(), w, h, ExtendedColorType::Rgb8)
                    .map_err(|e| format!("Failed to encode image for PDF: {}", e))?;
                KrillaImage::from_png(png_buf.into(), false)
                    .map_err(|e| format!("Failed to embed image into PDF: {:?}", e))?
            }
        };
        let (w, h) = krilla_img.size();

        let (page_w, page_h, draw_w, draw_h, ox, oy) = match page_mode {
            PdfPageMode::Fit => {
                let raw_pw = (w as f32 + margin * 2.0).max(16.0);
                let raw_ph = (h as f32 + margin * 2.0).max(16.0);
                if raw_pw > MAX_PDF_FIT_PT || raw_ph > MAX_PDF_FIT_PT {
                    let s = MAX_PDF_FIT_PT / raw_pw.max(raw_ph);
                    let pw = (raw_pw * s).max(16.0);
                    let ph = (raw_ph * s).max(16.0);
                    let dw = (w as f32 * s).max(1.0);
                    let dh = (h as f32 * s).max(1.0);
                    (pw, ph, dw, dh, (pw - dw) / 2.0, (ph - dh) / 2.0)
                } else {
                    (raw_pw, raw_ph, w as f32, h as f32, margin, margin)
                }
            }
            PdfPageMode::A4 | PdfPageMode::Letter => {
                let (base_w, base_h) = if page_mode == PdfPageMode::A4 {
                    (595.28f32, 841.89f32)
                } else {
                    (612.0f32, 792.0f32)
                };
                // Auto-match orientation to the image so wide images fill landscape pages cleanly.
                let (pw, ph) = if w > h { (base_h, base_w) } else { (base_w, base_h) };
                let avail_w = (pw - margin * 2.0).max(16.0);
                let avail_h = (ph - margin * 2.0).max(16.0);
                let scale = (avail_w / w.max(1) as f32).min(avail_h / h.max(1) as f32);
                let dw = w as f32 * scale;
                let dh = h as f32 * scale;
                (pw, ph, dw, dh, (pw - dw) / 2.0, (ph - dh) / 2.0)
            }
        };

        let mut page = doc.start_page_with(
            PageSettings::from_wh(page_w, page_h)
                .ok_or_else(|| "Invalid PDF page dimensions".to_string())?,
        );
        let mut surface = page.surface();
        surface.push_transform(&krilla::geom::Transform::from_translate(ox, oy));
        surface.draw_image(
            krilla_img,
            Size::from_wh(draw_w, draw_h).ok_or_else(|| "Invalid draw size".to_string())?,
        );
        surface.pop();
        surface.finish();
        page.finish();
    }

    let bytes = doc
        .finish()
        .map_err(|e| format!("Failed to write PDF document: {:?}", e))?;
    crate::state::write_file_atomic(dst, &bytes)
}

pub fn write_images_to_pdf_path(
    inputs: &[PathBuf],
    dst: &Path,
    page_mode: PdfPageMode,
    margin_pt: f32,
) -> Result<(), String> {
    write_images_to_pdf_path_cancel(inputs, dst, page_mode, margin_pt, None)
}

pub fn images_to_pdf_cancel(
    inputs: &[PathBuf],
    out_dir: &Path,
    page_mode: PdfPageMode,
    margin_pt: f32,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<PathBuf, String> {
    if inputs.is_empty() {
        return Err("Select at least one image to merge into PDF".into());
    }
    let stem = source_stem(&inputs[0]);
    let out_path = image_output_path(out_dir, &stem, "merged", "pdf");
    write_images_to_pdf_path_cancel(inputs, &out_path, page_mode, margin_pt, cancel)?;
    Ok(out_path)
}

pub fn images_to_pdf(
    inputs: &[PathBuf],
    out_dir: &Path,
    page_mode: PdfPageMode,
    margin_pt: f32,
) -> Result<PathBuf, String> {
    images_to_pdf_cancel(inputs, out_dir, page_mode, margin_pt, None)
}

/* ---------- PDFium dynamic loader for PDF -> Images ---------- */
struct PdfiumApi {
    _lib: Library,
    load_mem_doc: unsafe extern "C" fn(*const c_void, c_int, *const c_char) -> *mut c_void,
    close_doc: unsafe extern "C" fn(*mut c_void),
    get_page_count: unsafe extern "C" fn(*mut c_void) -> c_int,
    load_page: unsafe extern "C" fn(*mut c_void, c_int) -> *mut c_void,
    close_page: unsafe extern "C" fn(*mut c_void),
    get_page_width: unsafe extern "C" fn(*mut c_void) -> f64,
    get_page_height: unsafe extern "C" fn(*mut c_void) -> f64,
    bitmap_create: unsafe extern "C" fn(c_int, c_int, c_int) -> *mut c_void,
    bitmap_fill_rect: unsafe extern "C" fn(*mut c_void, c_int, c_int, c_int, c_int, u32),
    render_page_bitmap:
        unsafe extern "C" fn(*mut c_void, *mut c_void, c_int, c_int, c_int, c_int, c_int, c_int),
    bitmap_get_buffer: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    bitmap_get_stride: unsafe extern "C" fn(*mut c_void) -> c_int,
    bitmap_destroy: unsafe extern "C" fn(*mut c_void),
}

unsafe impl Send for PdfiumApi {}

static PDFIUM_API: Mutex<Option<PdfiumApi>> = Mutex::new(None);

pub fn find_pdfium_dll() -> Option<PathBuf> {
    if let Some(p) = crate::state::find_binary("pdfium") {
        return Some(p);
    }
    if let Some(exe_dir) = crate::state::exe_dir() {
        for cand in [
            exe_dir.join("pdfium").join("pdfium.dll"),
            exe_dir.join("pdfium.dll"),
        ] {
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let dev_cache = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("tool-cache")
        .join("pdfium.dll");
    dev_cache.is_file().then_some(dev_cache)
}

fn with_pdfium<R>(f: impl FnOnce(&PdfiumApi) -> Result<R, String>) -> Result<R, String> {
    let mut guard = PDFIUM_API.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        let dll = find_pdfium_dll()
            .ok_or_else(|| "pdfium.dll not found in Hustfy tools\\pdfium folder".to_string())?;
        let api = unsafe {
            let lib = Library::new(&dll)
                .map_err(|e| format!("Failed to load pdfium.dll ({}): {}", dll.display(), e))?;
            let init: unsafe extern "C" fn() = *lib
                .get::<unsafe extern "C" fn()>(b"FPDF_InitLibrary\0")
                .map_err(|e| format!("Missing FPDF_InitLibrary: {}", e))?;
            let load_mem_doc = *lib
                .get(b"FPDF_LoadMemDocument\0")
                .map_err(|e| format!("Missing FPDF_LoadMemDocument: {}", e))?;
            let close_doc = *lib
                .get(b"FPDF_CloseDocument\0")
                .map_err(|e| format!("Missing FPDF_CloseDocument: {}", e))?;
            let get_page_count = *lib
                .get(b"FPDF_GetPageCount\0")
                .map_err(|e| format!("Missing FPDF_GetPageCount: {}", e))?;
            let load_page = *lib
                .get(b"FPDF_LoadPage\0")
                .map_err(|e| format!("Missing FPDF_LoadPage: {}", e))?;
            let close_page = *lib
                .get(b"FPDF_ClosePage\0")
                .map_err(|e| format!("Missing FPDF_ClosePage: {}", e))?;
            let get_page_width = *lib
                .get(b"FPDF_GetPageWidth\0")
                .map_err(|e| format!("Missing FPDF_GetPageWidth: {}", e))?;
            let get_page_height = *lib
                .get(b"FPDF_GetPageHeight\0")
                .map_err(|e| format!("Missing FPDF_GetPageHeight: {}", e))?;
            let bitmap_create = *lib
                .get(b"FPDFBitmap_Create\0")
                .map_err(|e| format!("Missing FPDFBitmap_Create: {}", e))?;
            let bitmap_fill_rect = *lib
                .get(b"FPDFBitmap_FillRect\0")
                .map_err(|e| format!("Missing FPDFBitmap_FillRect: {}", e))?;
            let render_page_bitmap = *lib
                .get(b"FPDF_RenderPageBitmap\0")
                .map_err(|e| format!("Missing FPDF_RenderPageBitmap: {}", e))?;
            let bitmap_get_buffer = *lib
                .get(b"FPDFBitmap_GetBuffer\0")
                .map_err(|e| format!("Missing FPDFBitmap_GetBuffer: {}", e))?;
            let bitmap_get_stride = *lib
                .get(b"FPDFBitmap_GetStride\0")
                .map_err(|e| format!("Missing FPDFBitmap_GetStride: {}", e))?;
            let bitmap_destroy = *lib
                .get(b"FPDFBitmap_Destroy\0")
                .map_err(|e| format!("Missing FPDFBitmap_Destroy: {}", e))?;
            init();
            PdfiumApi {
                _lib: lib,
                load_mem_doc,
                close_doc,
                get_page_count,
                load_page,
                close_page,
                get_page_width,
                get_page_height,
                bitmap_create,
                bitmap_fill_rect,
                render_page_bitmap,
                bitmap_get_buffer,
                bitmap_get_stride,
                bitmap_destroy,
            }
        };
        *guard = Some(api);
    }
    f(guard.as_ref().unwrap())
}

fn read_pdf_bounded(input: &Path) -> Result<Vec<u8>, String> {
    let file = File::open(input).map_err(|e| format!("Failed to read PDF: {}", e))?;
    let mut pdf_bytes = Vec::new();
    file.take(MAX_PDF_BYTES + 1)
        .read_to_end(&mut pdf_bytes)
        .map_err(|e| format!("Failed to read PDF: {}", e))?;
    if pdf_bytes.len() as u64 > MAX_PDF_BYTES {
        return Err("PDF exceeds the 256 MB memory safety limit.".into());
    }
    Ok(pdf_bytes)
}

fn encode_page_image(
    img: &DynamicImage,
    ext: &str,
    quality: u8,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<Vec<u8>, String> {
    if ext == "webp" && quality < 100 && crate::state::find_binary("ffmpeg").is_some() {
        let tmp = std::env::temp_dir().join(format!("hustfy-pdfpage-{}.webp", Uuid::new_v4()));
        save_image_format_cancel(img, &tmp, "webp", quality, cancel)?;
        let bytes = fs::read(&tmp).map_err(|e| e.to_string());
        let _ = fs::remove_file(&tmp);
        return bytes;
    }
    encode_image_bytes(img, ext, quality)
}

pub(crate) fn clamp_pdf_render_dims(pw: f64, ph: f64, scale: f64) -> (u32, u32) {
    let safe_pw = if pw.is_finite() && pw > 0.0 { pw } else { 1.0 };
    let safe_ph = if ph.is_finite() && ph > 0.0 { ph } else { 1.0 };
    let safe_scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let mut w = (safe_pw.max(1.0) * safe_scale).max(1.0);
    let mut h = (safe_ph.max(1.0) * safe_scale).max(1.0);
    if !w.is_finite() || !h.is_finite() {
        return (1, 1);
    }
    let max_edge = w.max(h);
    if max_edge > 8192.0 {
        let s = 8192.0 / max_edge;
        w *= s;
        h *= s;
    }
    let pixels = w * h;
    if pixels > super::MAX_CANVAS_PIXELS as f64 {
        let s = (super::MAX_CANVAS_PIXELS as f64 / pixels).sqrt();
        w *= s;
        h *= s;
    }
    (
        w.floor().clamp(1.0, 8192.0) as u32,
        h.floor().clamp(1.0, 8192.0) as u32,
    )
}

pub fn pdf_preview_page1(input: &Path) -> Result<(usize, PreviewBitmap), String> {
    let pdf_bytes = read_pdf_bounded(input)?;
    with_pdfium(|api| unsafe {
        let doc = (api.load_mem_doc)(
            pdf_bytes.as_ptr() as *const c_void,
            pdf_bytes.len() as c_int,
            std::ptr::null(),
        );
        if doc.is_null() {
            return Err("Failed to open PDF (file may be corrupted or password-protected)".into());
        }
        let total = (api.get_page_count)(doc).max(0) as usize;
        if total == 0 {
            (api.close_doc)(doc);
            return Err("PDF contains no pages".into());
        }
        let page = (api.load_page)(doc, 0);
        if page.is_null() {
            (api.close_doc)(doc);
            return Err("Failed to load first PDF page".into());
        }
        let raw_pw = (api.get_page_width)(page);
        let raw_ph = (api.get_page_height)(page);
        let pw = if raw_pw.is_finite() && raw_pw > 0.0 { raw_pw } else { 1.0 };
        let ph = if raw_ph.is_finite() && raw_ph > 0.0 { raw_ph } else { 1.0 };
        let scale = (760.0 / pw.max(ph)).clamp(0.25, 3.0);
        let (rw, rh) = clamp_pdf_render_dims(pw, ph, scale);
        let (px_w, px_h) = (rw.min(1200) as c_int, rh.min(1200) as c_int);
        let (px_w, px_h) = if rw > 1200 || rh > 1200 {
            let s = 1200.0 / (rw.max(rh) as f64);
            (
                ((rw as f64 * s).round().clamp(1.0, 1200.0)) as c_int,
                ((rh as f64 * s).round().clamp(1.0, 1200.0)) as c_int,
            )
        } else {
            (px_w, px_h)
        };

        let bitmap = (api.bitmap_create)(px_w, px_h, 0);
        if bitmap.is_null() {
            (api.close_page)(page);
            (api.close_doc)(doc);
            return Err("Failed to allocate PDF preview bitmap".into());
        }
        (api.bitmap_fill_rect)(bitmap, 0, 0, px_w, px_h, 0xFFFF_FFFF);
        // FPDF_ANNOT (0x01) only — omit FPDF_PRINTING so screen annotations & colors match viewers.
        (api.render_page_bitmap)(bitmap, page, 0, 0, px_w, px_h, 0, 0x01);
        let buf = (api.bitmap_get_buffer)(bitmap) as *const u8;
        let raw_stride = (api.bitmap_get_stride)(bitmap);
        let w = px_w as usize;
        let h = px_h as usize;
        if buf.is_null() || raw_stride < 0 || (raw_stride as usize) < w.saturating_mul(4) {
            (api.bitmap_destroy)(bitmap);
            (api.close_page)(page);
            (api.close_doc)(doc);
            return Err("PDFium returned an invalid bitmap buffer".into());
        }
        let stride = raw_stride as usize;
        let mut rgba = vec![255u8; w * h * 4];
        for y in 0..h {
            let row = std::slice::from_raw_parts(buf.add(y * stride), w * 4);
            let dst_row = &mut rgba[y * w * 4..(y + 1) * w * 4];
            for x in 0..w {
                let si = x * 4;
                dst_row[si] = row[si + 2];
                dst_row[si + 1] = row[si + 1];
                dst_row[si + 2] = row[si];
                dst_row[si + 3] = 255;
            }
        }
        (api.bitmap_destroy)(bitmap);
        (api.close_page)(page);
        (api.close_doc)(doc);
        let rendered = RgbaImage::from_raw(px_w as u32, px_h as u32, rgba)
            .map(|im| make_preview(&DynamicImage::ImageRgba8(im), 760))
            .ok_or_else(|| "Bitmap buffer mismatch".to_string())?;
        Ok((total, rendered))
    })
}

pub fn parse_page_spec_checked(spec: &str, total_pages: usize) -> Result<Vec<usize>, String> {
    if total_pages == 0 {
        return Err("PDF contains no pages.".into());
    }
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
        return Ok((0..total_pages).collect());
    }
    let mut set = HashSet::new();
    for part in trimmed.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if let Some((a, b)) = p.split_once('-') {
            let a_t = a.trim();
            let b_t = b.trim();
            if a_t.is_empty() && b_t.is_empty() {
                return Err(format!("Invalid page range: '{}'", p));
            }
            let start = if a_t.is_empty() {
                1usize
            } else {
                a_t.parse::<usize>()
                    .map_err(|_| format!("Invalid page number: '{}'", a_t))?
            };
            let end = if b_t.is_empty() {
                total_pages
            } else {
                b_t.parse::<usize>()
                    .map_err(|_| format!("Invalid page number: '{}'", b_t))?
            };
            if start == 0 || end == 0 || start > total_pages || end > total_pages {
                return Err(format!(
                    "Page range '{}' is out of bounds (document has {} pages).",
                    p, total_pages
                ));
            }
            if start > end {
                return Err(format!("Invalid page range '{}' (start > end).", p));
            }
            for n in start..=end {
                set.insert(n - 1);
            }
        } else {
            let n = p
                .parse::<usize>()
                .map_err(|_| format!("Invalid page number: '{}'", p))?;
            if n < 1 || n > total_pages {
                return Err(format!(
                    "Page {} is out of bounds (document has {} pages).",
                    n, total_pages
                ));
            }
            set.insert(n - 1);
        }
    }
    if set.is_empty() {
        return Err(format!(
            "No valid PDF pages in '{}' (document has {} pages).",
            trimmed, total_pages
        ));
    }
    let mut pages: Vec<usize> = set.into_iter().collect();
    pages.sort();
    Ok(pages)
}

pub fn pdf_render_pages_with_callback(
    input: &Path,
    dpi: u32,
    out_ext: &str,
    cancel: Option<&Arc<AtomicBool>>,
    mut on_page: impl FnMut(usize, usize, Vec<u8>) -> Result<(), String>,
) -> Result<usize, String> {
    if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
        return Err("Cancelled".into());
    }
    let pdf_bytes = read_pdf_bounded(input)?;
    let scale = (dpi.clamp(72, 600) as f64) / 72.0;
    let ext = out_ext.trim_start_matches('.').to_ascii_lowercase();

    with_pdfium(|api| unsafe {
        let doc = (api.load_mem_doc)(
            pdf_bytes.as_ptr() as *const c_void,
            pdf_bytes.len() as c_int,
            std::ptr::null(),
        );
        if doc.is_null() {
            return Err("Failed to open PDF (file may be corrupted or password-protected)".into());
        }
        let total = (api.get_page_count)(doc).max(0) as usize;
        if total == 0 {
            (api.close_doc)(doc);
            return Err("PDF contains no pages".into());
        }

        let mut rendered = 0usize;
        for page_idx in 0..total {
            if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
                (api.close_doc)(doc);
                return Err("Cancelled".into());
            }
            let page = (api.load_page)(doc, page_idx as c_int);
            if page.is_null() {
                (api.close_doc)(doc);
                return Err(format!("Failed to load PDF page {}", page_idx + 1));
            }
            let raw_pw = (api.get_page_width)(page);
            let raw_ph = (api.get_page_height)(page);
            let (rw, rh) = clamp_pdf_render_dims(raw_pw, raw_ph, scale);
            let px_w = rw as c_int;
            let px_h = rh as c_int;

            let bitmap = (api.bitmap_create)(px_w, px_h, 0);
            if bitmap.is_null() {
                (api.close_page)(page);
                (api.close_doc)(doc);
                return Err("Failed to allocate PDF page bitmap".into());
            }
            (api.bitmap_fill_rect)(bitmap, 0, 0, px_w, px_h, 0xFFFF_FFFF);
            (api.render_page_bitmap)(bitmap, page, 0, 0, px_w, px_h, 0, 0x01);
            let buf = (api.bitmap_get_buffer)(bitmap) as *const u8;
            let raw_stride = (api.bitmap_get_stride)(bitmap);
            let w = px_w as usize;
            let h = px_h as usize;
            if buf.is_null() || raw_stride < 0 || (raw_stride as usize) < w.saturating_mul(4) {
                (api.bitmap_destroy)(bitmap);
                (api.close_page)(page);
                (api.close_doc)(doc);
                return Err("PDFium returned an invalid bitmap buffer".into());
            }
            let stride = raw_stride as usize;
            let mut rgba = vec![255u8; w * h * 4];
            for y in 0..h {
                let row = std::slice::from_raw_parts(buf.add(y * stride), w * 4);
                let dst_row = &mut rgba[y * w * 4..(y + 1) * w * 4];
                for x in 0..w {
                    let si = x * 4;
                    dst_row[si] = row[si + 2];
                    dst_row[si + 1] = row[si + 1];
                    dst_row[si + 2] = row[si];
                    dst_row[si + 3] = 255;
                }
            }
            (api.bitmap_destroy)(bitmap);
            (api.close_page)(page);

            let Some(rgba_img) = RgbaImage::from_raw(px_w as u32, px_h as u32, rgba) else {
                (api.close_doc)(doc);
                return Err("Bitmap buffer mismatch".into());
            };
            let encoded = match encode_page_image(&DynamicImage::ImageRgba8(rgba_img), &ext, 95, cancel) {
                Ok(b) => b,
                Err(e) => {
                    (api.close_doc)(doc);
                    return Err(e);
                }
            };
            if let Err(e) = on_page(page_idx + 1, total, encoded) {
                (api.close_doc)(doc);
                return Err(e);
            }
            rendered += 1;
        }
        (api.close_doc)(doc);
        if rendered == 0 {
            return Err("PDFium rendered no pages".into());
        }
        Ok(rendered)
    })
}

pub fn pdf_to_images_cancel(
    input: &Path,
    out_dir: &Path,
    pages_spec: &str,
    dpi: u32,
    out_ext: &str,
    zip_output: bool,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<Vec<PathBuf>, String> {
    check_cancel(cancel)?;
    let pdf_bytes = read_pdf_bounded(input)?;
    let scale = (dpi.clamp(72, 600) as f64) / 72.0;
    let ext = out_ext.trim_start_matches('.').to_ascii_lowercase();
    let stem = source_stem(input);

    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let mut outs: Vec<PathBuf> = Vec::new();
    let mut zip_state: Option<(PathBuf, PathBuf, ZipWriter<File>)> = None;

    let res = with_pdfium(|api| unsafe {
        let doc = (api.load_mem_doc)(
            pdf_bytes.as_ptr() as *const c_void,
            pdf_bytes.len() as c_int,
            std::ptr::null(),
        );
        if doc.is_null() {
            return Err("Failed to open PDF (file may be corrupted or password-protected)".into());
        }

        let total = (api.get_page_count)(doc).max(0) as usize;
        let pages = match parse_page_spec_checked(pages_spec, total) {
            Ok(p) => p,
            Err(e) => {
                (api.close_doc)(doc);
                return Err(e);
            }
        };

        if zip_output && pages.len() > 1 {
            let out_zip = image_output_path(out_dir, &stem, "pages", "zip");
            let tmp_zip = out_dir.join(format!(".hustfy-{}.zip.tmp", Uuid::new_v4()));
            let file = match File::create(&tmp_zip) {
                Ok(f) => f,
                Err(e) => {
                    (api.close_doc)(doc);
                    return Err(format!("Failed to create ZIP: {}", e));
                }
            };
            zip_state = Some((tmp_zip, out_zip, ZipWriter::new(file)));
        }

        let zip_method = if matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp" | "gif") {
            CompressionMethod::Stored
        } else {
            CompressionMethod::Deflated
        };
        let zip_opts = SimpleFileOptions::default().compression_method(zip_method);
        let mut rendered_count = 0usize;

        for page_idx in pages {
            if let Err(e) = check_cancel(cancel) {
                (api.close_doc)(doc);
                return Err(e);
            }
            let page = (api.load_page)(doc, page_idx as c_int);
            if page.is_null() {
                (api.close_doc)(doc);
                return Err(format!("Failed to load PDF page {}", page_idx + 1));
            }
            let raw_pw = (api.get_page_width)(page);
            let raw_ph = (api.get_page_height)(page);
            let (rw, rh) = clamp_pdf_render_dims(raw_pw, raw_ph, scale);
            let px_w = rw as c_int;
            let px_h = rh as c_int;

            let bitmap = (api.bitmap_create)(px_w, px_h, 0);
            if bitmap.is_null() {
                (api.close_page)(page);
                (api.close_doc)(doc);
                return Err(format!("Failed to allocate bitmap for PDF page {}", page_idx + 1));
            }
            (api.bitmap_fill_rect)(bitmap, 0, 0, px_w, px_h, 0xFFFF_FFFF);
            (api.render_page_bitmap)(bitmap, page, 0, 0, px_w, px_h, 0, 0x01);
            let buf = (api.bitmap_get_buffer)(bitmap) as *const u8;
            let raw_stride = (api.bitmap_get_stride)(bitmap);
            let w = px_w as usize;
            let h = px_h as usize;
            if buf.is_null() || raw_stride < 0 || (raw_stride as usize) < w.saturating_mul(4) {
                (api.bitmap_destroy)(bitmap);
                (api.close_page)(page);
                (api.close_doc)(doc);
                return Err("PDFium returned an invalid bitmap buffer".into());
            }
            let stride = raw_stride as usize;
            let mut rgba = vec![255u8; w * h * 4];
            for y in 0..h {
                let row = std::slice::from_raw_parts(buf.add(y * stride), w * 4);
                let dst_row = &mut rgba[y * w * 4..(y + 1) * w * 4];
                for x in 0..w {
                    let si = x * 4;
                    dst_row[si] = row[si + 2];
                    dst_row[si + 1] = row[si + 1];
                    dst_row[si + 2] = row[si];
                    dst_row[si + 3] = 255;
                }
            }
            (api.bitmap_destroy)(bitmap);
            (api.close_page)(page);

            let Some(rgba_img) = RgbaImage::from_raw(px_w as u32, px_h as u32, rgba) else {
                (api.close_doc)(doc);
                return Err("Bitmap buffer mismatch".to_string());
            };
            let img = DynamicImage::ImageRgba8(rgba_img);
            let encoded = match encode_page_image(&img, &ext, 95, cancel) {
                Ok(b) => b,
                Err(e) => {
                    (api.close_doc)(doc);
                    return Err(e);
                }
            };
            if let Some((_, _, zw)) = zip_state.as_mut() {
                let entry_name = format!("{}_page_{:03}.{}", stem, page_idx + 1, ext);
                if let Err(e) = zw
                    .start_file(entry_name, zip_opts)
                    .map_err(|e| e.to_string())
                    .and_then(|_| zw.write_all(&encoded).map_err(|e| e.to_string()))
                {
                    (api.close_doc)(doc);
                    return Err(e);
                }
            } else {
                let page_stem = format!("{}_page_{:03}", stem, page_idx + 1);
                let path = image_output_path(out_dir, &page_stem, "", &ext);
                if let Err(e) = crate::state::write_file_atomic(&path, &encoded) {
                    (api.close_doc)(doc);
                    return Err(e);
                }
                outs.push(path);
            }
            rendered_count += 1;
        }
        (api.close_doc)(doc);
        if rendered_count == 0 {
            return Err("PDFium rendered no pages".into());
        }
        Ok(())
    });

    if let Err(e) = res {
        if let Some((tmp_zip, _, zw)) = zip_state.take() {
            drop(zw);
            let _ = fs::remove_file(tmp_zip);
        }
        return Err(e);
    }

    if let Some((tmp_zip, out_zip, zw)) = zip_state {
        if let Err(e) = zw.finish() {
            let _ = fs::remove_file(&tmp_zip);
            return Err(e.to_string());
        }
        crate::state::replace_file_atomic(&tmp_zip, &out_zip)?;
        return Ok(vec![out_zip]);
    }
    Ok(outs)
}

pub fn pdf_to_images(
    input: &Path,
    out_dir: &Path,
    pages_spec: &str,
    dpi: u32,
    out_ext: &str,
    zip_output: bool,
) -> Result<Vec<PathBuf>, String> {
    pdf_to_images_cancel(input, out_dir, pages_spec, dpi, out_ext, zip_output, None)
}

fn resolve_obj<'a>(doc: &'a LopdfDoc, obj: &'a Object) -> Option<&'a Object> {
    match obj {
        Object::Reference(id) => doc.get_object(*id).ok(),
        other => Some(other),
    }
}

fn collect_ordered_image_ids(doc: &LopdfDoc) -> Vec<ObjectId> {
    let mut order = Vec::new();
    let mut seen_imgs = HashSet::new();
    let mut seen_forms = HashSet::new();

    fn walk_resources(
        doc: &LopdfDoc,
        res_obj: &Object,
        order: &mut Vec<ObjectId>,
        seen_imgs: &mut HashSet<ObjectId>,
        seen_forms: &mut HashSet<ObjectId>,
        depth: usize,
    ) {
        if depth >= 64 {
            return;
        }
        let Some(res_dict) = resolve_obj(doc, res_obj).and_then(|o| o.as_dict().ok()) else {
            return;
        };
        let Ok(xobj_raw) = res_dict.get(b"XObject") else {
            return;
        };
        let Some(xobj_dict) = resolve_obj(doc, xobj_raw).and_then(|o| o.as_dict().ok()) else {
            return;
        };
        let mut keys: Vec<(&Vec<u8>, &Object)> = xobj_dict.iter().collect();
        keys.sort_by_key(|(k, _)| *k);
        for (_, val) in keys {
            let Object::Reference(oid) = val else {
                continue;
            };
            let Ok(obj) = doc.get_object(*oid) else {
                continue;
            };
            let Ok(stream) = obj.as_stream() else {
                continue;
            };
            let subtype = stream
                .dict
                .get(b"Subtype")
                .ok()
                .and_then(|o| o.as_name().ok());
            if subtype == Some(b"Image") {
                if seen_imgs.insert(*oid) {
                    order.push(*oid);
                }
            } else if subtype == Some(b"Form") && seen_forms.insert(*oid) {
                if let Ok(sub_res) = stream.dict.get(b"Resources") {
                    walk_resources(doc, sub_res, order, seen_imgs, seen_forms, depth + 1);
                }
            }
        }
    }

    let pages: BTreeMap<u32, ObjectId> = doc.get_pages();
    for (_num, page_id) in pages {
        if let Ok((res_dict_opt, res_ids)) = doc.get_page_resources(page_id) {
            if let Some(res_dict) = res_dict_opt {
                walk_resources(
                    doc,
                    &Object::Dictionary(res_dict.clone()),
                    &mut order,
                    &mut seen_imgs,
                    &mut seen_forms,
                    0,
                );
            }
            for rid in res_ids {
                walk_resources(
                    doc,
                    &Object::Reference(rid),
                    &mut order,
                    &mut seen_imgs,
                    &mut seen_forms,
                    0,
                );
            }
        }
    }
    // Include any unreferenced Image XObjects so nothing is missed.
    for oid in doc.objects.keys() {
        if !seen_imgs.contains(oid) {
            if let Ok(st) = doc.get_object(*oid).and_then(|o| o.as_stream()) {
                let is_img = st
                    .dict
                    .get(b"Subtype")
                    .ok()
                    .and_then(|o| o.as_name().ok())
                    == Some(b"Image");
                if is_img && seen_imgs.insert(*oid) {
                    order.push(*oid);
                }
            }
        }
    }
    order
}

fn read_decode_array(doc: &LopdfDoc, dict: &lopdf::Dictionary, expected: usize) -> Option<Vec<f32>> {
    let arr = dict
        .get(b"Decode")
        .ok()
        .and_then(|o| resolve_obj(doc, o))
        .and_then(|o| o.as_array().ok())?;
    if arr.len() != expected {
        return None;
    }
    let mut vals = Vec::with_capacity(expected);
    for item in arr {
        let v = match resolve_obj(doc, item)? {
            Object::Real(f) => *f,
            Object::Integer(i) => *i as f32,
            _ => return None,
        };
        if !v.is_finite() {
            return None;
        }
        vals.push(v);
    }
    Some(vals)
}

fn apply_decode_byte(sample_01: f32, dmin: f32, dmax: f32) -> f32 {
    (dmin + sample_01 * (dmax - dmin)).clamp(0.0, 1.0)
}

fn paeth_predict(left: u8, above: u8, upper_left: u8) -> u8 {
    let l = i16::from(left);
    let a = i16::from(above);
    let ul = i16::from(upper_left);
    let p = l + a - ul;
    let dl = (p - l).abs();
    let da = (p - a).abs();
    let dul = (p - ul).abs();
    if dl <= da && dl <= dul {
        left
    } else if da <= dul {
        above
    } else {
        upper_left
    }
}

pub(crate) fn decode_flate_bounded(data: &[u8], max_out: usize) -> Result<Vec<u8>, ()> {
    let limit = (max_out as u64).saturating_add(1);
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(data)
        .take(limit)
        .read_to_end(&mut out)
        .map_err(|_| ())?;
    if out.len() > max_out {
        return Err(());
    }
    Ok(out)
}

fn decode_ascii_hex_bounded(data: &[u8], max_out: usize) -> Result<Vec<u8>, ()> {
    let mut out = Vec::new();
    let mut high: Option<u8> = None;
    for &b in data {
        if b == b'>' {
            break;
        }
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c | 0x00) {
            continue;
        }
        let val = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => return Err(()),
        };
        if let Some(h) = high.take() {
            if out.len() >= max_out {
                return Err(());
            }
            out.push((h << 4) | val);
        } else {
            high = Some(val);
        }
    }
    if let Some(h) = high {
        if out.len() >= max_out {
            return Err(());
        }
        out.push(h << 4);
    }
    Ok(out)
}

fn decode_ascii85_bounded(data: &[u8], max_out: usize) -> Result<Vec<u8>, ()> {
    let mut out = Vec::new();
    let mut group = [0u32; 5];
    let mut count = 0usize;
    let mut i = 0usize;
    while i < data.len() {
        let b = data[i];
        i += 1;
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c | 0x00) {
            continue;
        }
        if b == b'~' {
            break;
        }
        if b == b'z' {
            if count != 0 || out.len().saturating_add(4) > max_out {
                return Err(());
            }
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        if !(b'!'..=b'u').contains(&b) {
            return Err(());
        }
        group[count] = (b - b'!') as u32;
        count += 1;
        if count == 5 {
            let mut val = 0u64;
            for &g in &group {
                val = val * 85 + g as u64;
            }
            if val > u32::MAX as u64 || out.len().saturating_add(4) > max_out {
                return Err(());
            }
            out.extend_from_slice(&(val as u32).to_be_bytes());
            count = 0;
        }
    }
    if count > 0 {
        if count == 1 {
            return Err(());
        }
        for g in &mut group[count..5] {
            *g = 84;
        }
        let mut val = 0u64;
        for &g in &group {
            val = val * 85 + g as u64;
        }
        if val > u32::MAX as u64 {
            return Err(());
        }
        let take_n = count - 1;
        if out.len().saturating_add(take_n) > max_out {
            return Err(());
        }
        out.extend_from_slice(&(val as u32).to_be_bytes()[..take_n]);
    }
    Ok(out)
}

fn decode_run_length_bounded(data: &[u8], max_out: usize) -> Result<Vec<u8>, ()> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < data.len() {
        let len = data[i];
        i += 1;
        if len == 128 {
            break;
        } else if len < 128 {
            let n = len as usize + 1;
            if i + n > data.len() || out.len().saturating_add(n) > max_out {
                return Err(());
            }
            out.extend_from_slice(&data[i..i + n]);
            i += n;
        } else {
            let n = 257 - len as usize;
            if i >= data.len() || out.len().saturating_add(n) > max_out {
                return Err(());
            }
            let val = data[i];
            i += 1;
            out.resize(out.len() + n, val);
        }
    }
    Ok(out)
}

pub(crate) fn decode_lzw_bounded(
    data: &[u8],
    early_change: i64,
    max_out: usize,
) -> Result<Vec<u8>, ()> {
    let ec = if early_change == 0 { 0usize } else { 1usize };
    let mut bit_pos = 0usize;
    let total_bits = data.len().saturating_mul(8);
    let read_code = |bit_pos: &mut usize, bits: usize| -> Option<u32> {
        if *bit_pos + bits > total_bits {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..bits {
            let byte = data[*bit_pos / 8];
            let bit = (byte >> (7 - (*bit_pos % 8))) & 1;
            val = (val << 1) | bit as u32;
            *bit_pos += 1;
        }
        Some(val)
    };

    let init_table = || -> Vec<Vec<u8>> {
        let mut t = Vec::with_capacity(512);
        for b in 0u8..=255 {
            t.push(vec![b]);
        }
        t.push(Vec::new()); // 256 Clear
        t.push(Vec::new()); // 257 EOD
        t
    };

    let mut table = init_table();
    let mut code_bits = 9usize;
    let mut prev: Option<Vec<u8>> = None;
    let mut out = Vec::new();

    while let Some(code) = read_code(&mut bit_pos, code_bits) {
        let c = code as usize;
        if c == 257 {
            break;
        }
        if c == 256 {
            table = init_table();
            code_bits = 9;
            prev = None;
            continue;
        }
        let entry = if c < table.len() {
            table[c].clone()
        } else if c == table.len() {
            let Some(ref p) = prev else {
                return Err(());
            };
            let mut e = p.clone();
            e.push(p[0]);
            e
        } else {
            return Err(());
        };
        if out.len().saturating_add(entry.len()) > max_out {
            return Err(());
        }
        out.extend_from_slice(&entry);
        if let Some(p) = prev.take() {
            if table.len() < 4096 {
                let mut combined = p;
                combined.push(entry[0]);
                table.push(combined);
                if code_bits < 12 && table.len() + ec == (1usize << code_bits) {
                    code_bits += 1;
                }
            }
        }
        prev = Some(entry);
    }
    Ok(out)
}

pub(crate) fn unfilter_png_predictor_bounded(
    data: &[u8],
    cols: usize,
    colors: usize,
    bpc: i64,
    max_out: usize,
) -> Result<Vec<u8>, ()> {
    if bpc != 8 || !(1..=32_768).contains(&cols) || !(1..=4).contains(&colors) {
        return Err(());
    }
    let bpp = colors;
    let row_bytes = cols.checked_mul(colors).ok_or(())?;
    let src_stride = row_bytes.checked_add(1).ok_or(())?;
    let mut prev = vec![0u8; row_bytes];
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + src_stride <= data.len() {
        if out.len().saturating_add(row_bytes) > max_out {
            return Err(());
        }
        let ftype = data[pos];
        let mut cur = data[pos + 1..pos + src_stride].to_vec();
        match ftype {
            0 => {}
            1 => {
                for i in bpp..row_bytes {
                    cur[i] = cur[i].wrapping_add(cur[i - bpp]);
                }
            }
            2 => {
                for i in 0..row_bytes {
                    cur[i] = cur[i].wrapping_add(prev[i]);
                }
            }
            3 => {
                // Correct PNG Avg predictor: floor((left + above) / 2), fixing lopdf 0.42.0's bug.
                for i in 0..bpp.min(row_bytes) {
                    cur[i] = cur[i].wrapping_add(prev[i] / 2);
                }
                for i in bpp..row_bytes {
                    let avg = ((u16::from(cur[i - bpp]) + u16::from(prev[i])) / 2) as u8;
                    cur[i] = cur[i].wrapping_add(avg);
                }
            }
            4 => {
                for i in 0..bpp.min(row_bytes) {
                    cur[i] = cur[i].wrapping_add(paeth_predict(0, prev[i], 0));
                }
                for i in bpp..row_bytes {
                    cur[i] = cur[i].wrapping_add(paeth_predict(cur[i - bpp], prev[i], prev[i - bpp]));
                }
            }
            _ => return Err(()),
        }
        out.extend_from_slice(&cur);
        prev = cur;
        pos += src_stride;
    }
    Ok(out)
}

fn apply_predictor_bounded(
    mut raw: Vec<u8>,
    dp: Option<&lopdf::Dictionary>,
    w_px: u32,
    ch_count: usize,
    max_out: usize,
) -> Result<Vec<u8>, ()> {
    let Some(dp) = dp else {
        return Ok(raw);
    };
    let predictor = dp
        .get(b"Predictor")
        .ok()
        .and_then(|o| o.as_i64().ok())
        .unwrap_or(1);
    if predictor <= 1 {
        return Ok(raw);
    }
    let dp_cols = dp
        .get(b"Columns")
        .ok()
        .and_then(|o| o.as_i64().ok())
        .unwrap_or(w_px as i64);
    let dp_colors = dp
        .get(b"Colors")
        .ok()
        .and_then(|o| o.as_i64().ok())
        .unwrap_or(ch_count as i64);
    let dp_bpc = dp
        .get(b"BitsPerComponent")
        .ok()
        .and_then(|o| o.as_i64().ok())
        .unwrap_or(8);
    if dp_bpc != 8 || !(1..=32_768).contains(&dp_cols) || !(1..=4).contains(&dp_colors) {
        return Err(());
    }
    if predictor == 2 {
        let colors = dp_colors as usize;
        let stride = (dp_cols as usize).checked_mul(colors).ok_or(())?;
        if stride > 0 {
            for row in raw.chunks_mut(stride) {
                for x in colors..row.len() {
                    row[x] = row[x].wrapping_add(row[x - colors]);
                }
            }
        }
        return Ok(raw);
    }
    if (10..=15).contains(&predictor) {
        return unfilter_png_predictor_bounded(&raw, dp_cols as usize, dp_colors as usize, dp_bpc, max_out);
    }
    Err(())
}

fn parse_pdf_filters_strict(doc: &LopdfDoc, dict: &lopdf::Dictionary) -> Result<Vec<Vec<u8>>, ()> {
    let Ok(raw) = dict.get(b"Filter") else {
        return Ok(Vec::new());
    };
    let Some(resolved) = resolve_obj(doc, raw) else {
        return Err(());
    };
    match resolved {
        Object::Name(n) => Ok(vec![n.clone()]),
        Object::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let name = resolve_obj(doc, item)
                    .and_then(|v| v.as_name().ok())
                    .ok_or(())?;
                out.push(name.to_vec());
            }
            Ok(out)
        }
        _ => Err(()),
    }
}

pub(crate) fn decode_pdf_stream_bounded(
    doc: &LopdfDoc,
    st: &lopdf::Stream,
    skip_trailing: usize,
    w_px: u32,
    ch_count: usize,
    intermediate_max: usize,
    final_max: usize,
) -> Result<Vec<u8>, ()> {
    let filters = parse_pdf_filters_strict(doc, &st.dict)?;
    let count = filters.len().saturating_sub(skip_trailing);
    if count == 0 {
        return if st.content.len() <= final_max {
            Ok(st.content.clone())
        } else {
            Err(())
        };
    }
    let inline_dp = |d: &lopdf::Dictionary| -> lopdf::Dictionary {
        let mut out = lopdf::Dictionary::new();
        for key in [
            b"Predictor".as_slice(),
            b"Columns".as_slice(),
            b"Colors".as_slice(),
            b"BitsPerComponent".as_slice(),
            b"EarlyChange".as_slice(),
        ] {
            if let Some(Object::Integer(n)) = d.get(key).ok().and_then(|v| resolve_obj(doc, v)) {
                out.set(key.to_vec(), Object::Integer(*n));
            }
        }
        out
    };
    let dp_list: Vec<Option<lopdf::Dictionary>> = st
        .dict
        .get(b"DecodeParms")
        .ok()
        .and_then(|o| resolve_obj(doc, o))
        .map(|o| match o {
            Object::Dictionary(d) => vec![Some(inline_dp(d))],
            Object::Array(arr) => arr
                .iter()
                .take(count)
                .map(|x| resolve_obj(doc, x).and_then(|v| v.as_dict().ok()).map(inline_dp))
                .collect(),
            _ => Vec::new(),
        })
        .unwrap_or_default();
    let mut data: std::borrow::Cow<'_, [u8]> = std::borrow::Cow::Borrowed(&st.content);
    for (idx, fname) in filters.iter().take(count).enumerate() {
        let stage_max = if idx + 1 == count {
            final_max
        } else {
            intermediate_max
        };
        let dp = if dp_list.len() == 1 && count == 1 {
            dp_list[0].as_ref()
        } else {
            dp_list.get(idx).and_then(|x| x.as_ref())
        };
        data = std::borrow::Cow::Owned(match fname.as_slice() {
            b"FlateDecode" | b"Fl" => {
                let raw = decode_flate_bounded(&data, stage_max)?;
                apply_predictor_bounded(raw, dp, w_px, ch_count, stage_max)?
            }
            b"LZWDecode" | b"LZW" => {
                let ec = dp
                    .and_then(|d| d.get(b"EarlyChange").ok())
                    .and_then(|o| o.as_i64().ok())
                    .unwrap_or(1);
                let raw = decode_lzw_bounded(&data, ec, stage_max)?;
                apply_predictor_bounded(raw, dp, w_px, ch_count, stage_max)?
            }
            b"ASCIIHexDecode" | b"AHx" => decode_ascii_hex_bounded(&data, stage_max)?,
            b"ASCII85Decode" | b"A85" => decode_ascii85_bounded(&data, stage_max)?,
            b"RunLengthDecode" | b"RL" => decode_run_length_bounded(&data, stage_max)?,
            _ => return Err(()),
        });
    }
    Ok(data.into_owned())
}

pub fn extract_images_from_pdf_cancel(
    input: &Path,
    out_dir: &Path,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<PathBuf, String> {
    check_cancel(cancel)?;
    let pdf_bytes = read_pdf_bounded(input)?;
    let doc = LopdfDoc::load_mem(&pdf_bytes).map_err(|e| format!("Failed to read PDF: {}", e))?;

    // Collect /SMask and explicit /Mask XObject references so alpha masks aren't emitted as standalone images.
    let mut smask_ids = HashSet::new();
    for object in doc.objects.values() {
        let Ok(stream) = object.as_stream() else {
            continue;
        };
        if let Ok(Object::Reference(sm_id)) = stream.dict.get(b"SMask") {
            smask_ids.insert(*sm_id);
        }
        if let Ok(Object::Reference(m_id)) = stream.dict.get(b"Mask") {
            smask_ids.insert(*m_id);
        }
    }

    let ordered_ids = collect_ordered_image_ids(&doc);
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let out_zip = image_output_path(out_dir, &source_stem(input), "images", "zip");
    let tmp_zip = out_dir.join(format!(".hustfy-{}.zip.tmp", Uuid::new_v4()));
    let zip_file = File::create(&tmp_zip).map_err(|e| format!("Failed to create ZIP: {}", e))?;
    let mut zip = ZipWriter::new(zip_file);
    let zip_opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

    let decode_smask = |stream: &lopdf::Stream,
                        width: u32,
                        height: u32,
                        rem_budget: usize|
     -> Option<(image::GrayImage, usize)> {
        let sm = stream
            .dict
            .get(b"SMask")
            .ok()
            .and_then(|o| resolve_obj(&doc, o))
            .and_then(|o| o.as_stream().ok())?;
        let sw_i = resolve_obj(&doc, sm.dict.get(b"Width").ok()?)?.as_i64().ok()?;
        let sh_i = resolve_obj(&doc, sm.dict.get(b"Height").ok()?)?.as_i64().ok()?;
        if sw_i <= 0 || sh_i <= 0 || sw_i > 32_768 || sh_i > 32_768 {
            return None;
        }
        let bpc = sm
            .dict
            .get(b"BitsPerComponent")
            .ok()
            .and_then(|o| resolve_obj(&doc, o))
            .and_then(|o| o.as_i64().ok())
            .unwrap_or(8);
        if bpc != 8 {
            return None;
        }
        let sw = u32::try_from(sw_i).ok()?;
        let sh = u32::try_from(sh_i).ok()?;
        let need = (sw as usize).checked_mul(sh as usize)?;
        let expected_px = (width as usize).checked_mul(height as usize)?;
        let smask_mem = need.saturating_add(if sw != width || sh != height {
            expected_px
        } else {
            0
        });
        if smask_mem > rem_budget {
            return None;
        }
        let max_stream = need.saturating_add(sh as usize).min(rem_budget);
        let inter_stream = max_stream.saturating_mul(2).saturating_add(4096).min(rem_budget);
        let sm_filters = parse_pdf_filters_strict(&doc, &sm.dict).unwrap_or_default();
        let mut g = if sm_filters.len() == 1 && sm_filters[0].as_slice() == b"DCTDecode" {
            let mut r = ImageReader::with_format(Cursor::new(&sm.content), ImageFormat::Jpeg);
            let mut lim = image::Limits::default();
            lim.max_image_width = Some(sw);
            lim.max_image_height = Some(sh);
            lim.max_alloc = Some((smask_mem as u64).saturating_mul(2).min(rem_budget as u64));
            r.limits(lim);
            r.decode().ok()?.into_luma8()
        } else {
            let alpha_raw = decode_pdf_stream_bounded(&doc, sm, 0, sw, 1, inter_stream, max_stream).ok()?;
            if alpha_raw.len() < need {
                return None;
            }
            image::GrayImage::from_raw(sw, sh, alpha_raw[..need].to_vec())?
        };
        if let Some(dec) = read_decode_array(&doc, &sm.dict, 2) {
            for px in g.pixels_mut() {
                let v = apply_decode_byte(px[0] as f32 / 255.0, dec[0], dec[1]);
                px[0] = (v * 255.0).round() as u8;
            }
        }
        let final_g = if sw != width || sh != height {
            image::imageops::resize(&g, width, height, FilterType::Triangle)
        } else {
            g
        };
        Some((final_g, smask_mem))
    };

    let mut idx = 1usize;
    let mut total_decoded_bytes = 0usize;

    let run_res: Result<(), String> = (|| {
        for obj_id in ordered_ids {
            check_cancel(cancel)?;
            if smask_ids.contains(&obj_id) {
                continue;
            }
            let Ok(object) = doc.get_object(obj_id) else {
                continue;
            };
            let Ok(stream) = object.as_stream() else {
                continue;
            };
            let width_i = stream
                .dict
                .get(b"Width")
                .ok()
                .and_then(|o| resolve_obj(&doc, o))
                .and_then(|o| o.as_i64().ok())
                .unwrap_or(0);
            let height_i = stream
                .dict
                .get(b"Height")
                .ok()
                .and_then(|o| resolve_obj(&doc, o))
                .and_then(|o| o.as_i64().ok())
                .unwrap_or(0);
            if width_i <= 0 || height_i <= 0 || width_i > 32_768 || height_i > 32_768 {
                continue;
            }
            let (Ok(width), Ok(height)) = (u32::try_from(width_i), u32::try_from(height_i)) else {
                continue;
            };
            let Some(expected_px) = (width as usize).checked_mul(height as usize) else {
                continue;
            };
            let img_mem_est = expected_px.saturating_mul(4);

            let Ok(filter_names) = parse_pdf_filters_strict(&doc, &stream.dict) else {
                continue;
            };

            // Check JPEG streams (raw DCTDecode, or wrapped in Flate/LZW/ASCII85/ASCIIHex).
            let rem_budget = MAX_PDF_TOTAL_DECODED.saturating_sub(total_decoded_bytes);
            let jpeg_bytes_opt: Option<Vec<u8>> = if filter_names.len() == 1 && filter_names[0].as_slice() == b"DCTDecode" {
                if stream.content.len() <= rem_budget {
                    Some(stream.content.clone())
                } else {
                    break;
                }
            } else if filter_names.len() == 2 && filter_names[1].as_slice() == b"DCTDecode" {
                decode_pdf_stream_bounded(&doc, stream, 1, width, 3, rem_budget, rem_budget)
                    .ok()
                    .filter(|b| b.starts_with(b"\xFF\xD8\xFF"))
            } else {
                None
            };

            if let Some(jpeg_bytes) = jpeg_bytes_opt {
                if total_decoded_bytes.saturating_add(img_mem_est) <= MAX_PDF_TOTAL_DECODED {
                    let sm_rem = MAX_PDF_TOTAL_DECODED
                        .saturating_sub(total_decoded_bytes.saturating_add(img_mem_est));
                    if let Some((smask, sm_mem)) = decode_smask(stream, width, height, sm_rem) {
                        let mut reader = ImageReader::with_format(Cursor::new(&jpeg_bytes), ImageFormat::Jpeg);
                        let mut limits = image::Limits::default();
                        limits.max_image_width = Some(width);
                        limits.max_image_height = Some(height);
                        limits.max_alloc = Some((img_mem_est as u64).saturating_mul(2).min(rem_budget as u64));
                        reader.limits(limits);
                        if let Ok(decoded_img) = reader.decode() {
                            let mut rgba = decoded_img.to_rgba8();
                            if rgba.dimensions() == (width, height) {
                                for (px_i, px) in rgba.pixels_mut().enumerate() {
                                    px[3] = smask.as_raw()[px_i];
                                }
                                let mut png_bytes = Vec::new();
                                let mut cur = Cursor::new(&mut png_bytes);
                                if DynamicImage::ImageRgba8(rgba).write_to(&mut cur, ImageFormat::Png).is_ok() {
                                    total_decoded_bytes = total_decoded_bytes
                                        .saturating_add(img_mem_est)
                                        .saturating_add(sm_mem);
                                    zip.start_file(format!("image_{:03}.png", idx), zip_opts)
                                        .map_err(|e| e.to_string())?;
                                    zip.write_all(&png_bytes).map_err(|e| e.to_string())?;
                                    idx += 1;
                                    continue;
                                }
                            }
                        }
                    }
                }
                if total_decoded_bytes.saturating_add(jpeg_bytes.len()) > MAX_PDF_TOTAL_DECODED {
                    break;
                }
                total_decoded_bytes = total_decoded_bytes.saturating_add(jpeg_bytes.len());
                zip.start_file(format!("image_{:03}.jpg", idx), zip_opts)
                    .map_err(|e| e.to_string())?;
                zip.write_all(&jpeg_bytes).map_err(|e| e.to_string())?;
                idx += 1;
                continue;
            }

            if total_decoded_bytes.saturating_add(img_mem_est) > MAX_PDF_TOTAL_DECODED {
                break;
            }

            // Handle 1-bpc stencil /ImageMask true (no required /BitsPerComponent or /ColorSpace).
            let is_image_mask = stream
                .dict
                .get(b"ImageMask")
                .ok()
                .and_then(|o| resolve_obj(&doc, o))
                .and_then(|o| o.as_bool().ok())
                .unwrap_or(false);
            if is_image_mask {
                let row_bytes = (width as usize).div_ceil(8);
                let need = row_bytes.saturating_mul(height as usize);
                let max_stream = need.saturating_add(height as usize).min(rem_budget);
                let inter_stream = max_stream.saturating_mul(2).saturating_add(4096).min(rem_budget);
                if let Ok(raw) = decode_pdf_stream_bounded(&doc, stream, 0, width, 1, inter_stream, max_stream) {
                    if raw.len() >= need {
                        let dec = read_decode_array(&doc, &stream.dict, 2).unwrap_or(vec![0.0, 1.0]);
                        let invert = dec[0] > dec[1];
                        let mut gray = Vec::with_capacity(expected_px);
                        for y in 0..height as usize {
                            let row = &raw[y * row_bytes..(y + 1) * row_bytes];
                            for x in 0..width as usize {
                                let bit = (row[x / 8] >> (7 - (x % 8))) & 1;
                                let val = if invert { 1 - bit } else { bit };
                                gray.push(if val == 0 { 0u8 } else { 255u8 });
                            }
                        }
                        if let Some(im) = image::GrayImage::from_raw(width, height, gray) {
                            let mut png_bytes = Vec::new();
                            let mut cur = Cursor::new(&mut png_bytes);
                            if DynamicImage::ImageLuma8(im).write_to(&mut cur, ImageFormat::Png).is_ok() {
                                total_decoded_bytes = total_decoded_bytes.saturating_add(img_mem_est);
                                zip.start_file(format!("image_{:03}.png", idx), zip_opts)
                                    .map_err(|e| e.to_string())?;
                                zip.write_all(&png_bytes).map_err(|e| e.to_string())?;
                                idx += 1;
                            }
                        }
                    }
                }
                continue;
            }

            let cs_obj = stream
                .dict
                .get(b"ColorSpace")
                .ok()
                .and_then(|o| resolve_obj(&doc, o));
            enum PdfColorSpace {
                Gray,
                Rgb,
                Cmyk,
                Indexed { hival: usize, lut: Vec<u8>, base_ch: usize },
            }
            let pdf_cs = match cs_obj {
                Some(Object::Name(n)) if n.as_slice() == b"DeviceGray" => PdfColorSpace::Gray,
                Some(Object::Name(n)) if n.as_slice() == b"DeviceCMYK" => PdfColorSpace::Cmyk,
                Some(Object::Array(arr)) => {
                    let tag = arr
                        .first()
                        .and_then(|o| resolve_obj(&doc, o))
                        .and_then(|o| o.as_name().ok());
                    if tag == Some(b"CalGray") {
                        PdfColorSpace::Gray
                    } else if tag == Some(b"ICCBased") {
                        let n_ch = arr
                            .get(1)
                            .and_then(|o| resolve_obj(&doc, o))
                            .and_then(|o| o.as_stream().ok())
                            .and_then(|s| s.dict.get(b"N").ok())
                            .and_then(|o| o.as_i64().ok());
                        match n_ch {
                            Some(1) => PdfColorSpace::Gray,
                            Some(4) => PdfColorSpace::Cmyk,
                            _ => PdfColorSpace::Rgb,
                        }
                    } else if tag == Some(b"Indexed") && arr.len() >= 4 {
                        let base_ch = match arr.get(1).and_then(|o| resolve_obj(&doc, o)) {
                            Some(Object::Name(n)) if n.as_slice() == b"DeviceGray" => 1,
                            Some(Object::Name(n)) if n.as_slice() == b"DeviceCMYK" => 4,
                            Some(Object::Array(ba)) => {
                                let bt = ba
                                    .first()
                                    .and_then(|o| resolve_obj(&doc, o))
                                    .and_then(|o| o.as_name().ok());
                                if bt == Some(b"CalGray") {
                                    1
                                } else if bt == Some(b"ICCBased") {
                                    ba.get(1)
                                        .and_then(|o| resolve_obj(&doc, o))
                                        .and_then(|o| o.as_stream().ok())
                                        .and_then(|s| s.dict.get(b"N").ok())
                                        .and_then(|o| o.as_i64().ok())
                                        .map(|n| if n == 1 { 1 } else if n == 4 { 4 } else { 3 })
                                        .unwrap_or(3)
                                } else {
                                    3
                                }
                            }
                            _ => 3,
                        };
                        let hival = arr
                            .get(2)
                            .and_then(|o| resolve_obj(&doc, o))
                            .and_then(|o| o.as_i64().ok())
                            .unwrap_or(255)
                            .clamp(0, 255) as usize;
                        let lut = match arr.get(3).and_then(|o| resolve_obj(&doc, o)) {
                            Some(Object::String(bytes, _)) => bytes.clone(),
                            Some(Object::Stream(ls)) => {
                                decode_pdf_stream_bounded(&doc, ls, 0, 256, base_ch, 16_384, 4096)
                                    .unwrap_or_default()
                            }
                            _ => Vec::new(),
                        };
                        if lut.len() >= base_ch {
                            PdfColorSpace::Indexed { hival, lut, base_ch }
                        } else {
                            PdfColorSpace::Rgb
                        }
                    } else {
                        PdfColorSpace::Rgb
                    }
                }
                _ => PdfColorSpace::Rgb,
            };
            let bpc = stream
                .dict
                .get(b"BitsPerComponent")
                .ok()
                .and_then(|o| resolve_obj(&doc, o))
                .and_then(|o| o.as_i64().ok())
                .unwrap_or(8);
            if bpc == 1 && matches!(pdf_cs, PdfColorSpace::Gray) {
                let row_bytes = (width as usize).div_ceil(8);
                let max_raw = row_bytes.saturating_mul(height as usize).min(rem_budget);
                let inter_raw = max_raw.saturating_mul(2).saturating_add(4096).min(rem_budget);
                if let Ok(decoded) = decode_pdf_stream_bounded(&doc, stream, 0, width, 1, inter_raw, max_raw) {
                    if decoded.len() >= row_bytes.saturating_mul(height as usize) {
                        let dec = read_decode_array(&doc, &stream.dict, 2);
                        let invert = dec.as_ref().is_some_and(|d| d[0] > d[1]);
                        let mut rgb = Vec::with_capacity(expected_px * 3);
                        for y in 0..height as usize {
                            let row = &decoded[y * row_bytes..(y + 1) * row_bytes];
                            for x in 0..width as usize {
                                let bit = (row[x / 8] >> (7 - (x % 8))) & 1;
                                let v = if (bit == 1) ^ invert { 255u8 } else { 0u8 };
                                rgb.extend_from_slice(&[v, v, v]);
                            }
                        }
                        if let Some(im) = image::RgbImage::from_raw(width, height, rgb) {
                            let mut png_bytes = Vec::new();
                            let mut cur = Cursor::new(&mut png_bytes);
                            if DynamicImage::ImageRgb8(im).write_to(&mut cur, ImageFormat::Png).is_ok()
                                && !png_bytes.is_empty()
                            {
                                total_decoded_bytes = total_decoded_bytes.saturating_add(img_mem_est);
                                zip.start_file(format!("image_{:03}.png", idx), zip_opts)
                                    .map_err(|e| e.to_string())?;
                                zip.write_all(&png_bytes).map_err(|e| e.to_string())?;
                                idx += 1;
                            }
                        }
                    }
                }
                continue;
            }
            if bpc != 8 {
                continue;
            }
            let ch_count = match pdf_cs {
                PdfColorSpace::Gray | PdfColorSpace::Indexed { .. } => 1,
                PdfColorSpace::Rgb => 3,
                PdfColorSpace::Cmyk => 4,
            };
            let max_raw = expected_px
                .saturating_mul(ch_count)
                .saturating_add(height as usize)
                .min(rem_budget);
            let inter_raw = max_raw.saturating_mul(2).saturating_add(4096).min(rem_budget);
            let Ok(decoded) = decode_pdf_stream_bounded(&doc, stream, 0, width, ch_count, inter_raw, max_raw) else {
                continue;
            };
            let rgb_bytes_opt: Option<Vec<u8>> = match pdf_cs {
                PdfColorSpace::Gray if decoded.len() >= expected_px => {
                    let dec = read_decode_array(&doc, &stream.dict, 2);
                    let mut rgb = Vec::with_capacity(expected_px * 3);
                    for &g in &decoded[..expected_px] {
                        let v = if let Some(ref d) = dec {
                            (apply_decode_byte(g as f32 / 255.0, d[0], d[1]) * 255.0).round() as u8
                        } else {
                            g
                        };
                        rgb.extend_from_slice(&[v, v, v]);
                    }
                    Some(rgb)
                }
                PdfColorSpace::Rgb if decoded.len() >= expected_px * 3 => {
                    let dec = read_decode_array(&doc, &stream.dict, 6);
                    if let Some(ref d) = dec {
                        let mut rgb = Vec::with_capacity(expected_px * 3);
                        for px in decoded[..expected_px * 3].as_chunks::<3>().0 {
                            rgb.push((apply_decode_byte(px[0] as f32 / 255.0, d[0], d[1]) * 255.0).round() as u8);
                            rgb.push((apply_decode_byte(px[1] as f32 / 255.0, d[2], d[3]) * 255.0).round() as u8);
                            rgb.push((apply_decode_byte(px[2] as f32 / 255.0, d[4], d[5]) * 255.0).round() as u8);
                        }
                        Some(rgb)
                    } else {
                        Some(decoded[..expected_px * 3].to_vec())
                    }
                }
                PdfColorSpace::Cmyk if decoded.len() >= expected_px * 4 => {
                    let dec = read_decode_array(&doc, &stream.dict, 8);
                    let mut rgb = Vec::with_capacity(expected_px * 3);
                    for px in decoded[..expected_px * 4].as_chunks::<4>().0 {
                        let (c, m, y, k) = if let Some(ref d) = dec {
                            (
                                apply_decode_byte(px[0] as f32 / 255.0, d[0], d[1]),
                                apply_decode_byte(px[1] as f32 / 255.0, d[2], d[3]),
                                apply_decode_byte(px[2] as f32 / 255.0, d[4], d[5]),
                                apply_decode_byte(px[3] as f32 / 255.0, d[6], d[7]),
                            )
                        } else {
                            (
                                px[0] as f32 / 255.0,
                                px[1] as f32 / 255.0,
                                px[2] as f32 / 255.0,
                                px[3] as f32 / 255.0,
                            )
                        };
                        rgb.push((255.0 * (1.0 - c) * (1.0 - k)).round() as u8);
                        rgb.push((255.0 * (1.0 - m) * (1.0 - k)).round() as u8);
                        rgb.push((255.0 * (1.0 - y) * (1.0 - k)).round() as u8);
                    }
                    Some(rgb)
                }
                PdfColorSpace::Indexed { hival, ref lut, base_ch } if decoded.len() >= expected_px => {
                    let mut rgb = Vec::with_capacity(expected_px * 3);
                    for &raw_idx in &decoded[..expected_px] {
                        let ci = (raw_idx as usize).min(hival);
                        let off = ci.saturating_mul(base_ch);
                        if off + base_ch <= lut.len() {
                            match base_ch {
                                1 => {
                                    let g = lut[off];
                                    rgb.extend_from_slice(&[g, g, g]);
                                }
                                4 => {
                                    let c = lut[off] as f32 / 255.0;
                                    let m = lut[off + 1] as f32 / 255.0;
                                    let y = lut[off + 2] as f32 / 255.0;
                                    let k = lut[off + 3] as f32 / 255.0;
                                    rgb.push((255.0 * (1.0 - c) * (1.0 - k)).round() as u8);
                                    rgb.push((255.0 * (1.0 - m) * (1.0 - k)).round() as u8);
                                    rgb.push((255.0 * (1.0 - y) * (1.0 - k)).round() as u8);
                                }
                                _ => rgb.extend_from_slice(&lut[off..off + 3]),
                            }
                        } else {
                            rgb.extend_from_slice(&[0, 0, 0]);
                        }
                    }
                    Some(rgb)
                }
                _ => None,
            };

            if let Some(rgb) = rgb_bytes_opt {
                let mut png_bytes = Vec::new();
                let mut cur = Cursor::new(&mut png_bytes);
                let sm_rem = MAX_PDF_TOTAL_DECODED
                    .saturating_sub(total_decoded_bytes.saturating_add(img_mem_est));
                let mut sm_mem_used = 0usize;
                let ok = if let Some((alpha, sm_mem)) = decode_smask(stream, width, height, sm_rem) {
                    sm_mem_used = sm_mem;
                    let mut rgba = Vec::with_capacity(expected_px * 4);
                    for (px_i, rgb_px) in rgb.as_chunks::<3>().0.iter().enumerate() {
                        rgba.push(rgb_px[0]);
                        rgba.push(rgb_px[1]);
                        rgba.push(rgb_px[2]);
                        rgba.push(alpha.as_raw()[px_i]);
                    }
                    image::RgbaImage::from_raw(width, height, rgba)
                        .map(|im| DynamicImage::ImageRgba8(im).write_to(&mut cur, ImageFormat::Png).is_ok())
                        .unwrap_or(false)
                } else {
                    image::RgbImage::from_raw(width, height, rgb)
                        .map(|r| DynamicImage::ImageRgb8(r).write_to(&mut cur, ImageFormat::Png).is_ok())
                        .unwrap_or(false)
                };
                if ok && !png_bytes.is_empty() {
                    total_decoded_bytes = total_decoded_bytes
                        .saturating_add(img_mem_est)
                        .saturating_add(sm_mem_used);
                    zip.start_file(format!("image_{:03}.png", idx), zip_opts)
                        .map_err(|e| e.to_string())?;
                    zip.write_all(&png_bytes).map_err(|e| e.to_string())?;
                    idx += 1;
                }
            }
        }
        Ok(())
    })();

    if let Err(e) = run_res {
        drop(zip);
        let _ = fs::remove_file(&tmp_zip);
        return Err(e);
    }
    if idx == 1 {
        drop(zip);
        let _ = fs::remove_file(&tmp_zip);
        return Err("No embedded raster images found in this PDF".into());
    }
    if let Err(e) = zip.finish() {
        let _ = fs::remove_file(&tmp_zip);
        return Err(e.to_string());
    }
    crate::state::replace_file_atomic(&tmp_zip, &out_zip)?;
    Ok(out_zip)
}

pub fn extract_images_from_pdf(input: &Path, out_dir: &Path) -> Result<PathBuf, String> {
    extract_images_from_pdf_cancel(input, out_dir, None)
}

fn is_video_ext(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "mp4" | "mov" | "mkv" | "webm" | "avi" | "flv" | "wmv" | "m4v"
    )
}

pub fn make_gif_cancel(
    inputs: &[PathBuf],
    out_dir: &Path,
    fps: u8,
    max_width: u32,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<PathBuf, String> {
    check_cancel(cancel)?;
    if inputs.is_empty() {
        return Err("Select images or a video clip to create a GIF".into());
    }
    let any_video = inputs.iter().any(|p| is_video_ext(p));
    let all_video = inputs.iter().all(|p| is_video_ext(p));
    if any_video && !all_video {
        return Err("Cannot mix video and image files in GIF Maker.".into());
    }
    if all_video && inputs.len() > 1 {
        return Err("Select a single video clip to convert into a GIF.".into());
    }
    let safe_fps = fps.clamp(1, 30);
    let safe_w = max_width.clamp(120, 1920);
    let out_path = image_output_path(out_dir, &source_stem(&inputs[0]), "anim", "gif");
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let tmp_gif = out_dir.join(format!(".hustfy-makegif-{}.tmp.gif", Uuid::new_v4()));

    if all_video {
        let ffmpeg = crate::state::find_binary("ffmpeg")
            .ok_or_else(|| "FFmpeg is required to turn video into GIF".to_string())?;
        let vf = format!(
            "fps={},scale='min({},iw)':'min(1920,ih)':force_original_aspect_ratio=decrease:flags=lanczos,split[s0][s1];[s0]palettegen=stats_mode=diff[p];[s1][p]paletteuse=dither=sierra2_4a",
            safe_fps, safe_w
        );
        let mut cmd = std::process::Command::new(&ffmpeg);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.args(["-y", "-i"])
            .arg(&inputs[0])
            .args(["-vf", &vf, "-loop", "0"])
            .arg(&tmp_gif);
        let out = match crate::state::run_command_with_timeout_cancel(
            &mut cmd,
            std::time::Duration::from_secs(180),
            "FFmpeg GIF",
            cancel,
        ) {
            Ok(o) => o,
            Err(e) => {
                let _ = fs::remove_file(&tmp_gif);
                return Err(e);
            }
        };
        if !out.status.success() || !tmp_gif.is_file() {
            let _ = fs::remove_file(&tmp_gif);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let tail: String = stderr
                .lines()
                .rev()
                .take(4)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join(" | ");
            return Err(format!("FFmpeg failed to convert video into GIF: {}", tail));
        }
        crate::state::replace_file_atomic(&tmp_gif, &out_path)?;
        return Ok(out_path);
    }

    // Load first frame once so it isn't double-decoded.
    let first = load_image_oriented(&inputs[0])?;
    let iw = first.width().max(1) as f32;
    let ih = first.height().max(1) as f32;
    let scale = (safe_w as f32 / iw).min(1920.0 / ih).min(1.0);
    let target_w = (iw * scale).round().clamp(1.0, 1920.0) as u32;
    let target_h = (ih * scale).round().clamp(1.0, 1920.0) as u32;
    let w_u16 = target_w.min(u16::MAX as u32) as u16;
    let h_u16 = target_h.min(u16::MAX as u32) as u16;

    let build_letterboxed = |img: DynamicImage| -> RgbaImage {
        let s = (target_w as f32 / img.width().max(1) as f32)
            .min(target_h as f32 / img.height().max(1) as f32);
        let rw = (img.width() as f32 * s).round().clamp(1.0, target_w as f32) as u32;
        let rh = (img.height() as f32 * s).round().clamp(1.0, target_h as f32) as u32;
        let resized = resize_premultiplied(&img, rw, rh, FilterType::Lanczos3).to_rgba8();
        let mut canvas = RgbaImage::from_pixel(target_w, target_h, image::Rgba([0, 0, 0, 0]));
        let ox = ((target_w.saturating_sub(rw)) / 2) as i64;
        let oy = ((target_h.saturating_sub(rh)) / 2) as i64;
        image::imageops::replace(&mut canvas, &resized, ox, oy);
        clamp_gif_frame_alpha(canvas.as_mut());
        canvas
    };

    // Prefer FFmpeg palettegen/paletteuse when available for clean dithering across sequences.
    if let Some(ffmpeg) = crate::state::find_binary("ffmpeg") {
        let frame_dir = std::env::temp_dir().join(format!("hustfy-gifseq-{}", Uuid::new_v4()));
        let seq_res = (|| -> Result<bool, String> {
            fs::create_dir_all(&frame_dir).map_err(|e| e.to_string())?;
            for (idx, path) in inputs.iter().enumerate() {
                check_cancel(cancel)?;
                let img = if idx == 0 {
                    first.clone()
                } else {
                    load_image_oriented(path)?
                };
                let canvas = build_letterboxed(img);
                // Always write uniform RGBA8 PNGs so FFmpeg image2 never stops on rgb24 -> rgba format switches.
                let mut png_bytes = Vec::new();
                let enc = PngEncoder::new_with_quality(
                    &mut png_bytes,
                    CompressionType::Fast,
                    PngFilter::NoFilter,
                );
                enc.write_image(
                    canvas.as_raw(),
                    target_w,
                    target_h,
                    ExtendedColorType::Rgba8,
                )
                .map_err(|e| format!("Failed to encode GIF frame PNG: {}", e))?;
                fs::write(frame_dir.join(format!("frame_{:06}.png", idx)), png_bytes)
                    .map_err(|e| e.to_string())?;
            }
            let stats_mode = if inputs.len() <= 1 { "full" } else { "diff" };
            let vf = format!(
                "format=rgba,split[s0][s1];[s0]palettegen=max_colors=256:stats_mode={}:reserve_transparent=1[p];[s1][p]paletteuse=dither=sierra2_4a:alpha_threshold=128",
                stats_mode
            );
            let mut cmd = std::process::Command::new(&ffmpeg);
            #[cfg(windows)]
            cmd.creation_flags(CREATE_NO_WINDOW);
            cmd.args(["-y", "-framerate", &safe_fps.to_string(), "-start_number", "0", "-i"])
                .arg(frame_dir.join("frame_%06d.png"))
                .args(["-vf", &vf, "-loop", "0"])
                .arg(&tmp_gif);
            let out = crate::state::run_command_with_timeout_cancel(
                &mut cmd,
                std::time::Duration::from_secs(180),
                "FFmpeg GIF sequence",
                cancel,
            )?;
            if out.status.success() && tmp_gif.is_file() {
                Ok(true)
            } else {
                let _ = fs::remove_file(&tmp_gif);
                Ok(false)
            }
        })();
        let _ = fs::remove_dir_all(&frame_dir);
        match seq_res {
            Err(e) if e == "Cancelled" => {
                let _ = fs::remove_file(&tmp_gif);
                return Err(e);
            }
            Ok(true) => {
                crate::state::replace_file_atomic(&tmp_gif, &out_path)?;
                return Ok(out_path);
            }
            _ => {}
        }
    }

    // Pure-Rust fallback with reserved transparent palette index & fractional centisecond accumulator.
    let file = File::create(&tmp_gif).map_err(|e| e.to_string())?;
    let mut encoder = match gif::Encoder::new(file, w_u16, h_u16, &[]) {
        Ok(e) => e,
        Err(e) => {
            let _ = fs::remove_file(&tmp_gif);
            return Err(format!("Failed to init GIF encoder: {}", e));
        }
    };
    let step_cs = 100.0 / safe_fps as f64;
    let mut acc_cs = 0.0f64;
    let write_res = (|| -> Result<(), String> {
        encoder
            .set_repeat(gif::Repeat::Infinite)
            .map_err(|e| e.to_string())?;
        for (idx, path) in inputs.iter().enumerate() {
            check_cancel(cancel)?;
            let img = if idx == 0 {
                first.clone()
            } else {
                load_image_oriented(path)?
            };
            let canvas = build_letterboxed(img);
            let has_alpha = canvas.pixels().any(|p| p[3] < 128);
            let mut opaque_rgba = Vec::new();
            for px in canvas.pixels() {
                if px[3] >= 128 {
                    opaque_rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
            }
            let max_opaque = if has_alpha { 255 } else { 256 };
            let mut frame = if opaque_rgba.is_empty() {
                let indices = vec![0u8; (w_u16 as usize) * (h_u16 as usize)];
                gif::Frame::from_palette_pixels(w_u16, h_u16, indices, vec![0, 0, 0], Some(0))
            } else {
                let opaque_count = opaque_rgba.len() / 4;
                let sample_fac = (opaque_count / 256).clamp(1, 10) as i32;
                let nq = NeuQuant::new(sample_fac, max_opaque, &opaque_rgba);
                let pal_rgba = nq.color_map_rgba();
                let mut pal_rgb = Vec::with_capacity(pal_rgba.len() / 4 * 3 + 3);
                for c in pal_rgba.as_chunks::<4>().0 {
                    pal_rgb.extend_from_slice(&c[..3]);
                }
                let trans_idx = if has_alpha {
                    let ti = (pal_rgb.len() / 3) as u8;
                    pal_rgb.extend_from_slice(&[0, 0, 0]);
                    Some(ti)
                } else {
                    None
                };
                let mut indices = Vec::with_capacity((w_u16 as usize) * (h_u16 as usize));
                for px in canvas.pixels() {
                    if let Some(ti) = trans_idx {
                        if px[3] < 128 {
                            indices.push(ti);
                            continue;
                        }
                    }
                    indices.push(nq.index_of(&[px[0], px[1], px[2], 255]) as u8);
                }
                gif::Frame::from_palette_pixels(w_u16, h_u16, indices, pal_rgb, trans_idx)
            };
            acc_cs += step_cs;
            let delay_cs = acc_cs.round().clamp(2.0, u16::MAX as f64) as u16;
            acc_cs -= delay_cs as f64;
            frame.delay = delay_cs;
            frame.dispose = gif::DisposalMethod::Background;
            encoder
                .write_frame(&frame)
                .map_err(|e| format!("Failed to write GIF frame: {}", e))?;
        }
        Ok(())
    })();
    let finish_res = encoder
        .into_inner()
        .map(drop)
        .map_err(|e| format!("Failed to finalize GIF: {}", e));
    if let Err(e) = write_res.and(finish_res) {
        let _ = fs::remove_file(&tmp_gif);
        return Err(e);
    }
    crate::state::replace_file_atomic(&tmp_gif, &out_path)?;
    Ok(out_path)
}

pub fn make_gif(
    inputs: &[PathBuf],
    out_dir: &Path,
    fps: u8,
    max_width: u32,
) -> Result<PathBuf, String> {
    make_gif_cancel(inputs, out_dir, fps, max_width, None)
}

pub fn extract_gif_frames_cancel(
    input: &Path,
    out_dir: &Path,
    frame_ext: &str,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<PathBuf, String> {
    check_cancel(cancel)?;
    let decoder = super::open_gif_decoder_bounded(input)?;
    let ext = frame_ext.trim_start_matches('.').to_ascii_lowercase();
    let out_zip = image_output_path(out_dir, &source_stem(input), "frames", "zip");
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let tmp_zip = out_dir.join(format!(".hustfy-{}.zip.tmp", Uuid::new_v4()));
    let zip_file = File::create(&tmp_zip).map_err(|e| format!("Failed to create ZIP: {}", e))?;
    let mut zip = ZipWriter::new(zip_file);
    let method = if matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp" | "gif") {
        CompressionMethod::Stored
    } else {
        CompressionMethod::Deflated
    };
    let opts = SimpleFileOptions::default().compression_method(method);

    let mut count = 0usize;
    let stream_res = (|| -> Result<(), String> {
        for frame_res in decoder.into_frames() {
            check_cancel(cancel)?;
            if count >= MAX_GIF_EXTRACT_FRAMES {
                return Err(format!(
                    "GIF exceeds the {} frame safety limit.",
                    MAX_GIF_EXTRACT_FRAMES
                ));
            }
            let frame = frame_res.map_err(|e| format!("Failed to decode GIF frame: {}", e))?;
            let img = DynamicImage::ImageRgba8(frame.into_buffer());
            let bytes = encode_image_bytes(&img, &ext, 95)?;
            count += 1;
            zip.start_file(format!("frame_{:04}.{}", count, ext), opts)
                .map_err(|e| e.to_string())?;
            zip.write_all(&bytes).map_err(|e| e.to_string())?;
        }
        if count == 0 {
            return Err("GIF contains no frames".into());
        }
        Ok(())
    })();

    if let Err(e) = stream_res {
        drop(zip);
        let _ = fs::remove_file(&tmp_zip);
        return Err(e);
    }
    if let Err(e) = zip.finish() {
        let _ = fs::remove_file(&tmp_zip);
        return Err(e.to_string());
    }
    crate::state::replace_file_atomic(&tmp_zip, &out_zip)?;
    Ok(out_zip)
}

pub fn extract_gif_frames(
    input: &Path,
    out_dir: &Path,
    frame_ext: &str,
) -> Result<PathBuf, String> {
    extract_gif_frames_cancel(input, out_dir, frame_ext, None)
}
