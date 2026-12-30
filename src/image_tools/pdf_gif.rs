use super::{
    create_zip_from_entries, encode_image_bytes, flatten_to_rgb, image_output_path,
    load_image_oriented, make_preview, source_stem, PreviewBitmap, CREATE_NO_WINDOW,
};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use image::codecs::gif::GifDecoder;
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
use lopdf::{Document as LopdfDoc, Object};
use std::collections::HashSet;
use std::ffi::{c_char, c_int, c_void};
use std::fs::{self, File};
use std::io::{BufReader, Cursor};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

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

pub fn write_images_to_pdf_path(
    inputs: &[PathBuf],
    dst: &Path,
    page_mode: PdfPageMode,
    margin_pt: f32,
) -> Result<(), String> {
    if inputs.is_empty() {
        return Err("Select at least one image to merge into PDF".into());
    }
    let margin = margin_pt.clamp(0.0, 96.0);
    let mut doc = Document::new();

    for path in inputs {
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
                fs::read(path).ok().and_then(|raw| {
                    KrillaImage::from_jpeg(raw.into(), false).ok()
                })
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
        };
        let (w, h) = krilla_img.size();

        let (page_w, page_h, draw_w, draw_h, ox, oy) = match page_mode {
            PdfPageMode::Fit => {
                let pw = (w as f32 + margin * 2.0).max(16.0);
                let ph = (h as f32 + margin * 2.0).max(16.0);
                (pw, ph, w as f32, h as f32, margin, margin)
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
    if let Some(parent) = dst.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(dst, bytes).map_err(|e| e.to_string())
}

pub fn images_to_pdf(
    inputs: &[PathBuf],
    out_dir: &Path,
    page_mode: PdfPageMode,
    margin_pt: f32,
) -> Result<PathBuf, String> {
    if inputs.is_empty() {
        return Err("Select at least one image to merge into PDF".into());
    }
    let stem = source_stem(&inputs[0]);
    let out_path = image_output_path(out_dir, &stem, "merged", "pdf");
    write_images_to_pdf_path(inputs, &out_path, page_mode, margin_pt)?;
    Ok(out_path)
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
    let data_dir = crate::state::resolve_data_dir();
    let mut roots = crate::state::bundled_tool_search_dirs(Some(&data_dir));
    if let Some(exe_dir) = crate::state::exe_dir() {
        roots.push(exe_dir.join("pdfium"));
        roots.push(exe_dir);
    }
    for r in roots {
        for cand in [r.join("pdfium").join("pdfium.dll"), r.join("pdfium.dll")] {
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
    use std::io::Read as _;
    const MAX_PDF_BYTES: u64 = 256 * 1024 * 1024;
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
        let pw = (api.get_page_width)(page).max(1.0);
        let ph = (api.get_page_height)(page).max(1.0);
        let scale = (760.0 / pw.max(ph)).clamp(0.25, 3.0);
        let px_w = (pw * scale).round().clamp(1.0, 1200.0) as c_int;
        let px_h = (ph * scale).round().clamp(1.0, 1200.0) as c_int;

        let bitmap = (api.bitmap_create)(px_w, px_h, 0);
        let rendered_res = if !bitmap.is_null() {
            (api.bitmap_fill_rect)(bitmap, 0, 0, px_w, px_h, 0xFFFF_FFFF);
            (api.render_page_bitmap)(bitmap, page, 0, 0, px_w, px_h, 0, 0x01 | 0x800);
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
            RgbaImage::from_raw(px_w as u32, px_h as u32, rgba)
                .map(|im| make_preview(&DynamicImage::ImageRgba8(im), 760))
                .ok_or_else(|| "Bitmap buffer mismatch".to_string())
        } else {
            Err("Failed to allocate PDF preview bitmap".into())
        };
        (api.close_page)(page);
        (api.close_doc)(doc);
        Ok((total, rendered_res?))
    })
}

pub fn parse_page_spec(spec: &str, total_pages: usize) -> Vec<usize> {
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
        return (0..total_pages).collect();
    }
    let mut set = HashSet::new();
    for part in trimmed.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if let Some((a, b)) = p.split_once('-') {
            if let (Ok(start), Ok(end)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>()) {
                let lo = start.min(end).max(1);
                let hi = start.max(end).min(total_pages);
                for n in lo..=hi {
                    set.insert(n - 1);
                }
            }
        } else if let Ok(n) = p.parse::<usize>() {
            if n >= 1 && n <= total_pages {
                set.insert(n - 1);
            }
        }
    }
    let mut pages: Vec<usize> = set.into_iter().collect();
    pages.sort();
    pages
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
    (
        w.round().clamp(1.0, 8192.0) as u32,
        h.round().clamp(1.0, 8192.0) as u32,
    )
}

pub fn pdf_render_pages_with_callback(
    input: &Path,
    dpi: u32,
    out_ext: &str,
    cancel: Option<&std::sync::atomic::AtomicBool>,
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
                continue;
            }
            let pw = (api.get_page_width)(page).max(1.0);
            let ph = (api.get_page_height)(page).max(1.0);
            let (rw, rh) = clamp_pdf_render_dims(pw, ph, scale);
            let px_w = rw as c_int;
            let px_h = rh as c_int;

            let bitmap = (api.bitmap_create)(px_w, px_h, 0);
            if bitmap.is_null() {
                (api.close_page)(page);
                (api.close_doc)(doc);
                return Err("Failed to allocate PDF page bitmap".into());
            }
            (api.bitmap_fill_rect)(bitmap, 0, 0, px_w, px_h, 0xFFFF_FFFF);
            (api.render_page_bitmap)(bitmap, page, 0, 0, px_w, px_h, 0, 0x01 | 0x800);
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
            let encoded = match encode_image_bytes(&DynamicImage::ImageRgba8(rgba_img), &ext, 95) {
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

pub fn pdf_to_images(
    input: &Path,
    out_dir: &Path,
    pages_spec: &str,
    dpi: u32,
    out_ext: &str,
    zip_output: bool,
) -> Result<Vec<PathBuf>, String> {
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    let pdf_bytes = read_pdf_bounded(input)?;
    let scale = (dpi.clamp(72, 600) as f64) / 72.0;
    let ext = out_ext.trim_start_matches('.').to_ascii_lowercase();
    let stem = source_stem(input);

    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let mut outs: Vec<PathBuf> = Vec::new();
    let mut zip_writer: Option<(PathBuf, ZipWriter<File>)> = None;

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
        let pages = parse_page_spec(pages_spec, total);
        if pages.is_empty() {
            (api.close_doc)(doc);
            return Err("No valid PDF pages matched the page range".into());
        }

        if zip_output && pages.len() > 1 {
            let out_zip = image_output_path(out_dir, &stem, "pages", "zip");
            let file = match File::create(&out_zip) {
                Ok(f) => f,
                Err(e) => {
                    (api.close_doc)(doc);
                    return Err(format!("Failed to create ZIP: {}", e));
                }
            };
            zip_writer = Some((out_zip, ZipWriter::new(file)));
        }

        let zip_opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        let mut rendered_count = 0usize;

        for page_idx in pages {
            let page = (api.load_page)(doc, page_idx as c_int);
            if page.is_null() {
                continue;
            }
            let pw = (api.get_page_width)(page).max(1.0);
            let ph = (api.get_page_height)(page).max(1.0);
            let (rw, rh) = clamp_pdf_render_dims(pw, ph, scale);
            let px_w = rw as c_int;
            let px_h = rh as c_int;

            let bitmap = (api.bitmap_create)(px_w, px_h, 0);
            if !bitmap.is_null() {
                // Fill white background (ARGB 0xFFFFFFFF) before rendering.
                (api.bitmap_fill_rect)(bitmap, 0, 0, px_w, px_h, 0xFFFF_FFFF);
                // FPDF_ANNOT (0x01) | FPDF_PRINTING (0x800)
                (api.render_page_bitmap)(bitmap, page, 0, 0, px_w, px_h, 0, 0x01 | 0x800);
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
                        // PDFium BGRx -> RGBA
                        dst_row[si] = row[si + 2];
                        dst_row[si + 1] = row[si + 1];
                        dst_row[si + 2] = row[si];
                        dst_row[si + 3] = 255;
                    }
                }
                (api.bitmap_destroy)(bitmap);
                let Some(rgba_img) = RgbaImage::from_raw(px_w as u32, px_h as u32, rgba) else {
                    (api.close_page)(page);
                    (api.close_doc)(doc);
                    return Err("Bitmap buffer mismatch".to_string());
                };
                let img = DynamicImage::ImageRgba8(rgba_img);
                let encoded = match encode_image_bytes(&img, &ext, 95) {
                    Ok(b) => b,
                    Err(e) => {
                        (api.close_page)(page);
                        (api.close_doc)(doc);
                        return Err(e);
                    }
                };
                if let Some((_, zw)) = zip_writer.as_mut() {
                    let entry_name = format!("{}_page_{:03}.{}", stem, page_idx + 1, ext);
                    if let Err(e) = zw
                        .start_file(entry_name, zip_opts)
                        .map_err(|e| e.to_string())
                        .and_then(|_| zw.write_all(&encoded).map_err(|e| e.to_string()))
                    {
                        (api.close_page)(page);
                        (api.close_doc)(doc);
                        return Err(e.to_string());
                    }
                } else {
                    let page_stem = format!("{}_page_{:03}", stem, page_idx + 1);
                    let path = image_output_path(out_dir, &page_stem, "", &ext);
                    if let Err(e) = fs::write(&path, encoded) {
                        (api.close_page)(page);
                        (api.close_doc)(doc);
                        return Err(e.to_string());
                    }
                    outs.push(path);
                }
                rendered_count += 1;
            }
            (api.close_page)(page);
        }
        (api.close_doc)(doc);
        if rendered_count == 0 {
            return Err("PDFium rendered no pages".into());
        }
        Ok(())
    });

    if let Err(e) = res {
        if let Some((zip_path, zw)) = zip_writer.take() {
            drop(zw);
            let _ = fs::remove_file(zip_path);
        }
        return Err(e);
    }

    if let Some((zip_path, zw)) = zip_writer {
        zw.finish().map_err(|e| e.to_string())?;
        return Ok(vec![zip_path]);
    }
    Ok(outs)
}

pub fn extract_images_from_pdf(input: &Path, out_dir: &Path) -> Result<PathBuf, String> {
    let doc = LopdfDoc::load(input).map_err(|e| format!("Failed to read PDF: {}", e))?;
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    let mut idx = 1usize;
    let mut seen_ids = HashSet::new();

    // Collect /SMask object references first so alpha masks aren't emitted as standalone images.
    let mut smask_ids = HashSet::new();
    for object in doc.objects.values() {
        let Ok(stream) = object.as_stream() else {
            continue;
        };
        if let Ok(Object::Reference(sm_id)) = stream.dict.get(b"SMask") {
            smask_ids.insert(*sm_id);
        }
    }

    fn resolve_obj<'a>(doc: &'a LopdfDoc, obj: &'a Object) -> Option<&'a Object> {
        match obj {
            Object::Reference(id) => doc.get_object(*id).ok(),
            other => Some(other),
        }
    }

    for (obj_id, object) in doc.objects.iter() {
        if !seen_ids.insert(*obj_id) || smask_ids.contains(obj_id) {
            continue;
        }
        let Ok(stream) = object.as_stream() else {
            continue;
        };
        let is_image = stream
            .dict
            .get(b"Subtype")
            .ok()
            .and_then(|o| o.as_name().ok())
            .map(|n| n == b"Image")
            .unwrap_or(false);
        if !is_image {
            continue;
        }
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
        let Ok(width) = u32::try_from(width_i) else { continue };
        let Ok(height) = u32::try_from(height_i) else { continue };

        let filter_names: Vec<&[u8]> = stream
            .dict
            .get(b"Filter")
            .ok()
            .and_then(|o| resolve_obj(&doc, o))
            .map(|o| match o {
                Object::Name(n) => vec![n.as_slice()],
                Object::Array(arr) => arr
                    .iter()
                    .filter_map(|x| resolve_obj(&doc, x).and_then(|v| v.as_name().ok()))
                    .collect(),
                _ => Vec::new(),
            })
            .unwrap_or_default();

        // Sole DCTDecode streams are native JPEGs — extract bit-exact with zero re-encoding.
        if filter_names.as_slice() == [b"DCTDecode".as_slice()] {
            entries.push((format!("image_{:03}.jpg", idx), stream.content.clone()));
            idx += 1;
            continue;
        }
        // Handle [/FlateDecode /DCTDecode] by inflating Flate first.
        if filter_names.as_slice() == [b"FlateDecode".as_slice(), b"DCTDecode".as_slice()] {
            use std::io::Read;
            let mut dec = flate2::read::ZlibDecoder::new(stream.content.as_slice());
            let mut jpeg = Vec::new();
            if dec.read_to_end(&mut jpeg).is_ok() && jpeg.starts_with(b"\xFF\xD8\xFF") {
                entries.push((format!("image_{:03}.jpg", idx), jpeg));
                idx += 1;
                continue;
            }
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
                            let bt = ba.first().and_then(|o| resolve_obj(&doc, o)).and_then(|o| o.as_name().ok());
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
                        Some(Object::Stream(ls)) => ls.decompressed_content().unwrap_or_else(|_| ls.content.clone()),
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
        if bpc != 8 {
            continue;
        }

        let decode_pdf_stream = |st: &lopdf::Stream, w_px: u32, ch_count: usize| -> Result<Vec<u8>, ()> {
            let mut st_owned = st.clone();
            if let Ok(f_obj) = st.dict.get(b"Filter") {
                if let Some(resolved_f) = resolve_obj(&doc, f_obj) {
                    match resolved_f {
                        Object::Name(n) => {
                            st_owned.dict.set("Filter", Object::Name(n.clone()));
                        }
                        Object::Array(arr) => {
                            let resolved_arr: Vec<Object> = arr
                                .iter()
                                .filter_map(|x| resolve_obj(&doc, x).cloned())
                                .collect();
                            st_owned.dict.set("Filter", Object::Array(resolved_arr));
                        }
                        _ => {}
                    }
                }
            }
            let inline_dp_dict = |d: &lopdf::Dictionary| -> lopdf::Dictionary {
                let mut out = d.clone();
                for (k, v) in d.iter() {
                    if let Some(rv) = resolve_obj(&doc, v) {
                        out.set(k.clone(), rv.clone());
                    }
                }
                out
            };
            let mut predictor_dp: Option<lopdf::Dictionary> = None;
            if let Ok(dp_ref) = st.dict.get(b"DecodeParms") {
                if let Some(resolved_dp) = resolve_obj(&doc, dp_ref) {
                    match resolved_dp {
                        Object::Dictionary(d) => {
                            let inlined = inline_dp_dict(d);
                            predictor_dp = Some(inlined);
                        }
                        Object::Array(a) => {
                            for item in a {
                                if let Some(d) = resolve_obj(&doc, item).and_then(|o| o.as_dict().ok()) {
                                    let inlined = inline_dp_dict(d);
                                    if predictor_dp.is_none()
                                        || predictor_dp
                                            .as_ref()
                                            .is_some_and(|p| p.get(b"Predictor").is_err() && inlined.get(b"Predictor").is_ok())
                                    {
                                        predictor_dp = Some(inlined);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    // lopdf::Stream::decompressed_content reads DecodeParms only as a Dictionary.
                    if let Some(ref d) = predictor_dp {
                        st_owned.dict.set("DecodeParms", Object::Dictionary(d.clone()));
                    }
                }
            }
            let predictor = predictor_dp
                .as_ref()
                .and_then(|d| d.get(b"Predictor").ok())
                .and_then(|o| o.as_i64().ok())
                .unwrap_or(1);
            // Decompress via lopdf first so ASCII85/LZW/Flate chains work before Predictor 2 undo.
            let mut raw = st_owned.decompressed_content().map_err(|_| ())?;
            if predictor == 2 {
                let dp_cols = predictor_dp
                    .as_ref()
                    .and_then(|d| d.get(b"Columns").ok())
                    .and_then(|o| o.as_i64().ok())
                    .unwrap_or(w_px as i64);
                let dp_colors = predictor_dp
                    .as_ref()
                    .and_then(|d| d.get(b"Colors").ok())
                    .and_then(|o| o.as_i64().ok())
                    .unwrap_or(ch_count as i64);
                let dp_bpc = predictor_dp
                    .as_ref()
                    .and_then(|d| d.get(b"BitsPerComponent").ok())
                    .and_then(|o| o.as_i64().ok())
                    .unwrap_or(8);
                if dp_bpc != 8 || !(1..=32_768).contains(&dp_cols) || !(1..=4).contains(&dp_colors) {
                    return Err(());
                }
                let colors = dp_colors as usize;
                let stride = (dp_cols as usize).checked_mul(colors).ok_or(())?;
                if stride > 0 {
                    for row in raw.chunks_mut(stride) {
                        for x in colors..row.len() {
                            row[x] = row[x].wrapping_add(row[x - colors]);
                        }
                    }
                }
            }
            Ok(raw)
        };

        let ch_count = match pdf_cs {
            PdfColorSpace::Gray | PdfColorSpace::Indexed { .. } => 1,
            PdfColorSpace::Rgb => 3,
            PdfColorSpace::Cmyk => 4,
        };

        let Some(expected_px) = (width as usize).checked_mul(height as usize) else {
            continue;
        };
        if let Ok(decoded) = decode_pdf_stream(stream, width, ch_count) {
            let rgb_bytes_opt: Option<Vec<u8>> = match pdf_cs {
                PdfColorSpace::Gray if decoded.len() >= expected_px => {
                    let mut rgb = Vec::with_capacity(expected_px * 3);
                    for &g in &decoded[..expected_px] {
                        rgb.extend_from_slice(&[g, g, g]);
                    }
                    Some(rgb)
                }
                PdfColorSpace::Rgb if decoded.len() >= expected_px * 3 => {
                    Some(decoded[..expected_px * 3].to_vec())
                }
                PdfColorSpace::Cmyk if decoded.len() >= expected_px * 4 => {
                    let mut rgb = Vec::with_capacity(expected_px * 3);
                    for px in decoded[..expected_px * 4].as_chunks::<4>().0 {
                        let c = px[0] as f32 / 255.0;
                        let m = px[1] as f32 / 255.0;
                        let y = px[2] as f32 / 255.0;
                        let k = px[3] as f32 / 255.0;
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

            let mut png_bytes = Vec::new();
            let converted = if let Some(rgb) = rgb_bytes_opt {
                // Composite /SMask alpha stream when present so transparent PDF images stay transparent.
                let smask_img = stream
                    .dict
                    .get(b"SMask")
                    .ok()
                    .and_then(|o| resolve_obj(&doc, o))
                    .and_then(|o| o.as_stream().ok())
                    .and_then(|sm| {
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
                        let alpha_raw = decode_pdf_stream(sm, sw, 1).ok()?;
                        if alpha_raw.len() < need {
                            return None;
                        }
                        let g = image::GrayImage::from_raw(sw, sh, alpha_raw[..need].to_vec())?;
                        if sw != width || sh != height {
                            Some(image::imageops::resize(&g, width, height, FilterType::Triangle))
                        } else {
                            Some(g)
                        }
                    });
                let mut cur = Cursor::new(&mut png_bytes);
                if let Some(alpha) = smask_img {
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
                }
            } else {
                false
            };

            if converted && !png_bytes.is_empty() {
                entries.push((format!("image_{:03}.png", idx), png_bytes));
                idx += 1;
            }
        }
    }

    if entries.is_empty() {
        return Err("No embedded raster images found in this PDF".into());
    }
    let out_zip = image_output_path(out_dir, &source_stem(input), "images", "zip");
    create_zip_from_entries(&out_zip, entries)?;
    Ok(out_zip)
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

pub fn make_gif(
    inputs: &[PathBuf],
    out_dir: &Path,
    fps: u8,
    max_width: u32,
) -> Result<PathBuf, String> {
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

    if all_video {
        let ffmpeg = crate::state::find_binary("ffmpeg")
            .ok_or_else(|| "FFmpeg is required to turn video into GIF".to_string())?;
        let vf = format!(
            "fps={},scale='min({},iw)':-1:flags=lanczos,split[s0][s1];[s0]palettegen=stats_mode=diff[p];[s1][p]paletteuse=dither=sierra2_4a",
            safe_fps, safe_w
        );
        let mut cmd = std::process::Command::new(&ffmpeg);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.args(["-y", "-i"])
            .arg(&inputs[0])
            .args(["-vf", &vf])
            .arg(&out_path);
        let out = crate::state::run_command_with_timeout(
            &mut cmd,
            std::time::Duration::from_secs(180),
            "FFmpeg GIF",
        )?;
        if !out.status.success() || !out_path.is_file() {
            let _ = fs::remove_file(&out_path);
            return Err("FFmpeg failed to convert video into GIF".into());
        }
        return Ok(out_path);
    }

    let first = load_image_oriented(&inputs[0])?;
    let aspect = first.height() as f32 / first.width().max(1) as f32;
    let target_w = first.width().min(safe_w).max(1);
    let target_h = (target_w as f32 * aspect).round().clamp(1.0, 1920.0) as u32;
    let w_u16 = target_w.min(u16::MAX as u32) as u16;
    let h_u16 = target_h.min(u16::MAX as u32) as u16;
    let delay_cs = (100.0 / safe_fps as f32).round().max(2.0) as u16;

    let mut file = File::create(&out_path).map_err(|e| e.to_string())?;
    let mut encoder = gif::Encoder::new(&mut file, w_u16, h_u16, &[])
        .map_err(|e| format!("Failed to init GIF encoder: {}", e))?;
    let write_res = (|| -> Result<(), String> {
        encoder
            .set_repeat(gif::Repeat::Infinite)
            .map_err(|e| e.to_string())?;
        for path in inputs {
            let img = load_image_oriented(path)?;
            // Letterbox/contain mismatched aspect ratios instead of stretching.
            let resized = img.resize(target_w, target_h, FilterType::Lanczos3).to_rgba8();
            let mut canvas = RgbaImage::from_pixel(target_w, target_h, image::Rgba([0, 0, 0, 0]));
            let ox = ((target_w.saturating_sub(resized.width())) / 2) as i64;
            let oy = ((target_h.saturating_sub(resized.height())) / 2) as i64;
            image::imageops::replace(&mut canvas, &resized, ox, oy);
            let mut rgba = canvas.into_raw();
            let mut frame = gif::Frame::from_rgba_speed(w_u16, h_u16, &mut rgba, 10);
            frame.delay = delay_cs;
            frame.dispose = gif::DisposalMethod::Background;
            encoder
                .write_frame(&frame)
                .map_err(|e| format!("Failed to write GIF frame: {}", e))?;
        }
        Ok(())
    })();
    drop(encoder);
    if let Err(e) = write_res {
        let _ = fs::remove_file(&out_path);
        return Err(e);
    }
    Ok(out_path)
}

pub fn extract_gif_frames(
    input: &Path,
    out_dir: &Path,
    frame_ext: &str,
) -> Result<PathBuf, String> {
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    let file = File::open(input).map_err(|e| format!("Failed to open GIF: {}", e))?;
    let decoder = GifDecoder::new(BufReader::new(file))
        .map_err(|e| format!("Invalid GIF file: {}", e))?;
    let ext = frame_ext.trim_start_matches('.').to_ascii_lowercase();
    let out_zip = image_output_path(out_dir, &source_stem(input), "frames", "zip");
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let zip_file = File::create(&out_zip).map_err(|e| format!("Failed to create ZIP: {}", e))?;
    let mut zip = ZipWriter::new(zip_file);
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

    let mut count = 0usize;
    let stream_res = (|| -> Result<(), String> {
        for frame_res in decoder.into_frames() {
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
        let _ = fs::remove_file(&out_zip);
        return Err(e);
    }
    zip.finish().map_err(|e| e.to_string())?;
    Ok(out_zip)
}
