use super::{
    check_cancel, encode_png_fast, flatten_to_rgb, has_transparency, image_output_path,
    load_image_oriented, source_stem, CREATE_NO_WINDOW,
};
use crate::events::CoreEvent;
use crate::state::AppCore;
use futures_util::StreamExt;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageReader, RgbaImage};
use ort::session::Session;
use ort::value::TensorRef;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;
use zip::ZipArchive;

// Official Microsoft.ML.OnnxRuntime.DirectML 1.20.1 NuGet package (win-x64 DirectML + CPU).
const ORT_DML_NUPKG_URL: &str =
    "https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime.directml/1.20.1/microsoft.ml.onnxruntime.directml.1.20.1.nupkg";
const ORT_DML_NUPKG_SHA256: &str =
    "6763468507b7cfc777b1334b3e174c11a540ddacb7bd4354bc2e0ec89e56eec2";
const SILUETA_URL: &str =
    "https://github.com/danielgatis/rembg/releases/download/v0.0.0/silueta.onnx";
const SILUETA_SHA256: &str =
    "75da6c8d2f8096ec743d071951be73b4a8bc7b3e51d9a6625d63644f90ffeedb";
const ISNET_HQ_URL: &str =
    "https://github.com/danielgatis/rembg/releases/download/v0.0.0/isnet-general-use.onnx";
const ISNET_HQ_SHA256: &str =
    "60920e99c45464f2ba57bee2ad08c919a52bbf852739e96947fbb4358c0d964a";
const REALESRGAN_URL: &str =
    "https://github.com/xinntao/Real-ESRGAN/releases/download/v0.2.5.0/realesrgan-ncnn-vulkan-20220424-windows.zip";
const REALESRGAN_SHA256: &str =
    "abc02804e17982a3be33675e4d471e91ea374e65b70167abc09e31acb412802d";

static AI_INSTALL_ACTIVE: AtomicBool = AtomicBool::new(false);
static AI_INSTALL_CANCEL: AtomicBool = AtomicBool::new(false);

pub fn is_ai_install_active() -> bool {
    AI_INSTALL_ACTIVE.load(Ordering::Acquire)
}

pub fn cancel_ai_install() {
    AI_INSTALL_CANCEL.store(true, Ordering::Release);
}

struct InstallGuard;
impl InstallGuard {
    fn acquire() -> Result<Self, String> {
        if AI_INSTALL_ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("Another AI model download is already running.".into());
        }
        AI_INSTALL_CANCEL.store(false, Ordering::Release);
        Ok(Self)
    }
}
impl Drop for InstallGuard {
    fn drop(&mut self) {
        AI_INSTALL_ACTIVE.store(false, Ordering::Release);
        AI_INSTALL_CANCEL.store(false, Ordering::Release);
    }
}

struct TempFileGuard(Option<PathBuf>);
impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }
    fn disarm(&mut self) {
        self.0 = None;
    }
}
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_file(p);
        }
    }
}

struct TempDirGuard(Option<PathBuf>);
impl TempDirGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }
    fn disarm(&mut self) {
        self.0 = None;
    }
}
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_dir_all(p);
        }
    }
}

fn verify_sha256_file_cancel(path: &Path, expected: &str) -> Result<(), String> {
    let want = expected
        .trim()
        .strip_prefix("sha256:")
        .or_else(|| expected.trim().strip_prefix("SHA256:"))
        .unwrap_or(expected.trim())
        .to_ascii_lowercase();
    if want.len() != 64 || !want.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid expected SHA-256 digest format".into());
    }
    let mut f = File::open(path).map_err(|e| format!("Failed to open downloaded file: {}", e))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        if AI_INSTALL_CANCEL.load(Ordering::Acquire) {
            return Err("Cancelled".into());
        }
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("Failed to hash downloaded file: {}", e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = format!("{:x}", hasher.finalize());
    if actual != want {
        return Err(format!(
            "SHA-256 mismatch (expected {}…, got {}…)",
            &want[..12],
            &actual[..12]
        ));
    }
    Ok(())
}

fn copy_bounded_ai_cancel<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    remaining: &mut u64,
    limit_label: &str,
) -> Result<u64, String> {
    let mut buf = [0u8; 65536];
    let mut copied = 0u64;
    loop {
        if AI_INSTALL_CANCEL.load(Ordering::Acquire) {
            return Err("Cancelled".into());
        }
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("Read error during extraction: {}", e))?;
        if n == 0 {
            break;
        }
        if n as u64 > *remaining {
            return Err(format!("Archive exceeded safety limit ({})", limit_label));
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("Write error during extraction: {}", e))?;
        *remaining -= n as u64;
        copied += n as u64;
    }
    Ok(copied)
}

pub(crate) fn join_ocr_words(words: &[String], lang_tag: &str) -> String {
    let l = lang_tag.to_ascii_lowercase();
    // Korean uses word spacing (띄어쓰기); only Japanese and Chinese omit spaces between ideographs.
    let is_no_space_cjk = l.starts_with("ja") || l.starts_with("zh");
    let mut text = String::new();
    for w in words {
        if w.is_empty() {
            continue;
        }
        if !text.is_empty() {
            let need_space = if !is_no_space_cjk {
                true
            } else {
                let prev_ascii = text.chars().last().is_some_and(|c| c.is_ascii_graphic());
                let next_ascii = w.chars().next().is_some_and(|c| c.is_ascii_graphic());
                prev_ascii && next_ascii
            };
            if need_space {
                text.push(' ');
            }
        }
        text.push_str(w);
    }
    text
}

pub(crate) fn compute_restore_blurry_prep_dims(orig_w: u32, orig_h: u32) -> (u32, u32) {
    let max_e = orig_w.max(orig_h);
    if max_e < 320 {
        return (orig_w.max(1), orig_h.max(1));
    }
    let target_max = if max_e >= 900 {
        600.0
    } else {
        max_e as f32 * 0.55
    };
    let mut f = (target_max / max_e as f32).clamp(0.25, 0.75);
    let min_e = orig_w.min(orig_h).max(1) as f32;
    if min_e * f < 32.0 {
        f = (32.0 / min_e).min(1.0);
    }
    let pw = ((orig_w as f32 * f).round() as u32).max(1);
    let ph = ((orig_h as f32 * f).round() as u32).max(1);
    (pw, ph)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpscaleMode {
    Photo,
    RestoreBlurry,
    Anime,
    Fast2x,
}

impl UpscaleMode {
    pub const ALL: &'static [UpscaleMode] = &[
        Self::Photo,
        Self::RestoreBlurry,
        Self::Anime,
        Self::Fast2x,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Photo => "Photo",
            Self::RestoreBlurry => "Restore Blurry",
            Self::Anime => "Anime / Art",
            Self::Fast2x => "Fast 2x",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RembgModel {
    Fast,
    HighQuality,
}

impl RembgModel {
    pub const ALL: &'static [RembgModel] = &[Self::Fast, Self::HighQuality];

    pub fn label(self) -> &'static str {
        match self {
            Self::Fast => "Fast (Silueta 320px)",
            Self::HighQuality => "HQ (ISNet 1024px)",
        }
    }

    fn filename(self) -> &'static str {
        match self {
            Self::Fast => "silueta.onnx",
            Self::HighQuality => "isnet-general-use.onnx",
        }
    }

    fn input_size(self) -> usize {
        match self {
            Self::Fast => 320,
            Self::HighQuality => 1024,
        }
    }

    fn norm_params(self) -> ([f32; 3], [f32; 3]) {
        match self {
            // ImageNet normalization for silueta.onnx.
            Self::Fast => ([0.485, 0.456, 0.406], [0.229, 0.224, 0.225]),
            // DIS/ISNet normalization from rembg dis_general_use.py.
            Self::HighQuality => ([0.5, 0.5, 0.5], [1.0, 1.0, 1.0]),
        }
    }
}

/* ---------- Native in-process WinRT OCR (no PowerShell!) ---------- */
#[cfg(windows)]
fn ensure_winrt_init() {
    thread_local! {
        static INIT: bool = {
            unsafe {
                let _ = windows::Win32::System::WinRT::RoInitialize(
                    windows::Win32::System::WinRT::RO_INIT_MULTITHREADED,
                );
            }
            true
        };
    }
    INIT.with(|_| ());
}

#[cfg(windows)]
pub fn list_windows_ocr_languages() -> Vec<(String, String)> {
    use windows::Media::Ocr::OcrEngine;
    ensure_winrt_init();
    let Ok(langs) = OcrEngine::AvailableRecognizerLanguages() else {
        return vec![("en-US".into(), "English (United States)".into())];
    };
    let mut out = Vec::new();
    let count = langs.Size().unwrap_or(0);
    for i in 0..count {
        if let Ok(lang) = langs.GetAt(i) {
            let tag = lang.LanguageTag().map(|h| h.to_string()).unwrap_or_default();
            let name = lang
                .DisplayName()
                .map(|h| h.to_string())
                .unwrap_or_else(|_| tag.clone());
            if !tag.is_empty() {
                out.push((tag, name));
            }
        }
    }
    if out.is_empty() {
        vec![("en-US".into(), "English (United States)".into())]
    } else {
        out
    }
}

#[cfg(not(windows))]
pub fn list_windows_ocr_languages() -> Vec<(String, String)> {
    vec![("en-US".into(), "English (United States)".into())]
}

/// Flattens images for OCR, choosing black matte when transparent PNG contains light/white text.
pub(crate) fn flatten_for_ocr(raw_img: &DynamicImage) -> image::RgbImage {
    if has_transparency(raw_img) {
        let rgba = raw_img.to_rgba8();
        let mut luma_sum = 0u64;
        let mut cnt = 0u64;
        for px in rgba.pixels() {
            if px[3] > 128 {
                let luma = (px[0] as u64 * 77 + px[1] as u64 * 150 + px[2] as u64 * 29) >> 8;
                luma_sum += luma;
                cnt += 1;
            }
        }
        if cnt > 0 && luma_sum / cnt > 160 {
            return super::flatten_to_rgb_with_bg(raw_img, [0, 0, 0]);
        }
    }
    flatten_to_rgb(raw_img)
}

#[cfg(windows)]
pub fn run_windows_ocr_ex(input: &Path, lang_tag: Option<&str>) -> Result<(String, String), String> {
    use windows::core::HSTRING;
    use windows::Globalization::Language;
    use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
    use windows::Media::Ocr::OcrEngine;
    use windows::Storage::Streams::DataWriter;

    ensure_winrt_init();

    let raw_img = load_image_oriented(input)?;
    let rgb = flatten_for_ocr(&raw_img);
    let mut img = DynamicImage::ImageRgb8(rgb);

    // 2x upscale small text screenshots for much higher WinRT OCR accuracy.
    let max_dim = OcrEngine::MaxImageDimension().unwrap_or(4096).max(512);
    let (cw, ch) = (img.width(), img.height());
    if cw.max(ch) < 1000 && cw.max(ch).saturating_mul(2) <= max_dim {
        img = img.resize_exact(cw * 2, ch * 2, FilterType::CatmullRom);
    } else if cw.max(ch) > max_dim {
        let s = max_dim as f32 / cw.max(ch) as f32;
        let nw = (cw as f32 * s).round().clamp(1.0, max_dim as f32) as u32;
        let nh = (ch as f32 * s).round().clamp(1.0, max_dim as f32) as u32;
        img = img.resize_exact(nw, nh, FilterType::Lanczos3);
    }

    let final_rgb = img.to_rgb8();
    let (w, h) = final_rgb.dimensions();
    let raw_rgb = final_rgb.as_raw();
    let mut bgra = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for px in raw_rgb.as_chunks::<3>().0 {
        bgra.push(px[2]);
        bgra.push(px[1]);
        bgra.push(px[0]);
        bgra.push(255);
    }

    let writer = DataWriter::new().map_err(|e| format!("WinRT buffer init failed: {}", e))?;
    writer
        .WriteBytes(&bgra)
        .map_err(|e| format!("WinRT buffer write failed: {}", e))?;
    let buf = writer
        .DetachBuffer()
        .map_err(|e| format!("WinRT buffer detach failed: {}", e))?;
    let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
        &buf,
        BitmapPixelFormat::Bgra8,
        w as i32,
        h as i32,
    )
    .map_err(|e| format!("Failed to create OCR bitmap: {}", e))?;

    let mut engine: Option<OcrEngine> = None;
    if let Some(tag) = lang_tag.map(str::trim).filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("auto")) {
        if let Ok(lang) = Language::CreateLanguage(&HSTRING::from(tag)) {
            engine = OcrEngine::TryCreateFromLanguage(&lang).ok();
        }
    }
    if engine.is_none() {
        engine = OcrEngine::TryCreateFromUserProfileLanguages().ok();
    }
    if engine.is_none() {
        if let Ok(avail) = OcrEngine::AvailableRecognizerLanguages() {
            if avail.Size().unwrap_or(0) > 0 {
                if let Ok(first) = avail.GetAt(0) {
                    engine = OcrEngine::TryCreateFromLanguage(&first).ok();
                }
            }
        }
    }
    let Some(engine) = engine else {
        return Err("No Windows OCR language pack installed. Add one in Windows Settings > Time & language.".into());
    };

    let actual_lang = engine
        .RecognizerLanguage()
        .and_then(|l| l.LanguageTag())
        .map(|h| h.to_string())
        .unwrap_or_else(|_| "en-US".into());

    let res = engine
        .RecognizeAsync(&bitmap)
        .map_err(|e| format!("Windows OCR failed to start: {}", e))?
        .get()
        .map_err(|e| format!("Windows OCR failed: {}", e))?;

    let lines_view = res
        .Lines()
        .map_err(|e| format!("Failed to read OCR lines: {}", e))?;
    let line_count = lines_view.Size().unwrap_or(0);
    let mut parsed_lines: Vec<(String, f32, f32, f32)> = Vec::with_capacity(line_count as usize);
    for i in 0..line_count {
        let Ok(line) = lines_view.GetAt(i) else {
            continue;
        };
        let mut word_texts: Vec<String> = Vec::new();
        let mut min_y = f32::INFINITY;
        let mut max_bottom = 0.0f32;
        if let Ok(words) = line.Words() {
            let wc = words.Size().unwrap_or(0);
            for wi in 0..wc {
                if let Ok(word) = words.GetAt(wi) {
                    if let Ok(wt) = word.Text() {
                        word_texts.push(wt.to_string());
                    }
                    if let Ok(rect) = word.BoundingRect() {
                        min_y = min_y.min(rect.Y);
                        max_bottom = max_bottom.max(rect.Y + rect.Height);
                    }
                }
            }
        }
        let mut text = join_ocr_words(&word_texts, &actual_lang);
        if text.is_empty() {
            if let Ok(lt) = line.Text() {
                text = lt.to_string();
            }
        }
        let h_line = if min_y.is_finite() && max_bottom > min_y {
            max_bottom - min_y
        } else {
            0.0
        };
        if !text.trim().is_empty() {
            parsed_lines.push((text, if min_y.is_finite() { min_y } else { 0.0 }, max_bottom, h_line));
        }
    }

    if parsed_lines.is_empty() {
        return Ok((String::new(), actual_lang));
    }

    let mut heights: Vec<f32> = parsed_lines
        .iter()
        .map(|(_, _, _, h)| *h)
        .filter(|h| *h > 1.0)
        .collect();
    heights.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median_h = if heights.is_empty() {
        20.0
    } else {
        heights[heights.len() / 2]
    };

    let mut out = String::new();
    for (idx, (txt, top, _, _)) in parsed_lines.iter().enumerate() {
        if idx > 0 {
            let prev_bottom = parsed_lines[idx - 1].2;
            let gap = *top - prev_bottom;
            if prev_bottom > 0.0 && gap > median_h * 0.75 {
                out.push_str("\n\n");
            } else {
                out.push('\n');
            }
        }
        out.push_str(txt);
    }
    Ok((out.trim().to_string(), actual_lang))
}

#[cfg(not(windows))]
pub fn run_windows_ocr_ex(_input: &Path, _lang_tag: Option<&str>) -> Result<(String, String), String> {
    Err("Windows OCR is only available on Windows.".into())
}

pub fn run_windows_ocr(input: &Path, lang_tag: Option<&str>) -> Result<String, String> {
    run_windows_ocr_ex(input, lang_tag).map(|(text, _)| text)
}

/* ---------- AI tool paths inside Hustfy's tools\ai\ ---------- */
pub fn rembg_paths_for(app_data_dir: &Path, model: RembgModel) -> (PathBuf, PathBuf) {
    let fname = model.filename();
    let dirs = crate::state::bundled_tool_search_dirs(Some(app_data_dir));
    // Search DLL and model independently so an HQ model in app_data_dir works with a bundled exe_dir DLL.
    let dll = dirs
        .iter()
        .map(|d| d.join("ai").join("onnxruntime.dll"))
        .find(|p| p.is_file())
        .unwrap_or_else(|| {
            crate::state::resolve_tools_dir(app_data_dir)
                .join("ai")
                .join("onnxruntime.dll")
        });
    let m = dirs
        .iter()
        .map(|d| d.join("ai").join(fname))
        .find(|p| p.is_file())
        .unwrap_or_else(|| {
            crate::state::resolve_tools_dir(app_data_dir)
                .join("ai")
                .join(fname)
        });
    (dll, m)
}

pub fn is_rembg_ready(app_data_dir: &Path) -> bool {
    let (dll, model) = rembg_paths_for(app_data_dir, RembgModel::Fast);
    dll.is_file() && model.is_file()
}

pub fn is_rembg_hq_ready(app_data_dir: &Path) -> bool {
    let (dll, model) = rembg_paths_for(app_data_dir, RembgModel::HighQuality);
    dll.is_file() && model.is_file()
}

pub fn upscale_paths(app_data_dir: &Path) -> (PathBuf, PathBuf) {
    for dir in crate::state::bundled_tool_search_dirs(Some(app_data_dir)) {
        let sub = dir.join("ai").join("realesrgan");
        let exe = sub.join("realesrgan-ncnn-vulkan.exe");
        let model = sub.join("models").join("realesrgan-x4plus.bin");
        if exe.is_file() && model.is_file() {
            return (exe, model);
        }
    }
    let fallback = crate::state::resolve_tools_dir(app_data_dir)
        .join("ai")
        .join("realesrgan");
    (
        fallback.join("realesrgan-ncnn-vulkan.exe"),
        fallback.join("models").join("realesrgan-x4plus.bin"),
    )
}

pub fn is_upscale_ready(app_data_dir: &Path) -> bool {
    let (exe, model) = upscale_paths(app_data_dir);
    exe.is_file() && model.is_file()
}

fn cleanup_stale_ai_files(ai_dir: &Path) {
    let Ok(entries) = fs::read_dir(ai_dir) else {
        return;
    };
    for ent in entries.flatten() {
        let name = ent.file_name().to_string_lossy().to_string();
        let p = ent.path();
        if p.is_dir() && (name.starts_with("realesrgan.staging.") || name.starts_with("realesrgan.bak.")) {
            let _ = fs::remove_dir_all(&p);
        } else if (name.starts_with(".stale-") && name.ends_with(".del")) || name.ends_with(".tmp") {
            let _ = fs::remove_file(&p);
        }
    }
}

pub fn cleanup_stale_ai_files_in(app_data_dir: &Path) {
    let ai_dir = crate::state::resolve_tools_dir(app_data_dir).join("ai");
    if ai_dir.is_dir() {
        cleanup_stale_ai_files(&ai_dir);
    }
}

fn backup_dll_file(ai_dir: &Path, dll_path: &Path) -> Result<Option<PathBuf>, String> {
    if !dll_path.is_file() {
        return Ok(None);
    }
    let stem = dll_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("runtime.dll");
    let stale = ai_dir.join(format!(".stale-{}-{}.del", stem, Uuid::new_v4()));
    fs::rename(dll_path, &stale).map_err(|e| {
        format!(
            "Failed to stage existing {} ({}). Close Hustfy and retry.",
            dll_path.display(),
            e
        )
    })?;
    Ok(Some(stale))
}

fn retire_dll_file(ai_dir: &Path, dll_path: &Path) -> Result<Option<PathBuf>, String> {
    if !dll_path.is_file() {
        return Ok(None);
    }
    if fs::remove_file(dll_path).is_ok() {
        return Ok(None);
    }
    // Windows keeps loaded DLLs mapped via ort's G_ORT_LIB, but allows renaming them on the same volume.
    let stem = dll_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("runtime.dll");
    let stale = ai_dir.join(format!(".stale-{}-{}.del", stem, Uuid::new_v4()));
    fs::rename(dll_path, &stale).map_err(|e| {
        format!(
            "Failed to remove or retire {} ({}). Close Hustfy and retry.",
            dll_path.display(),
            e
        )
    })?;
    Ok(Some(stale))
}

fn remove_ignore_not_found(path: &Path, is_dir: bool) -> Result<(), String> {
    let res = if is_dir {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    match res {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Failed to remove {} ({})", path.display(), e)),
    }
}

fn remove_rembg_files_in(ai_dir: &Path) -> Result<bool, String> {
    let mut deferred_dll = false;
    if let Ok(entries) = fs::read_dir(ai_dir) {
        for ent in entries.flatten() {
            let p = ent.path();
            if p.is_dir() {
                continue;
            }
            let name = ent.file_name().to_string_lossy().to_ascii_lowercase();
            if name.ends_with(".onnx") || name.ends_with(".tmp") {
                remove_ignore_not_found(&p, false)?;
            } else if name.starts_with(".stale-") && name.ends_with(".del") {
                if remove_ignore_not_found(&p, false).is_err() {
                    deferred_dll = true;
                }
            } else if name.ends_with(".del") {
                remove_ignore_not_found(&p, false)?;
            } else if name.ends_with(".dll") && retire_dll_file(ai_dir, &p)?.is_some() {
                deferred_dll = true;
            }
        }
    }
    Ok(deferred_dll)
}

pub fn uninstall_ai_rembg(app_data_dir: &Path) -> Result<String, String> {
    let _guard = InstallGuard::acquire()?;
    clear_rembg_session();
    let ai_dir = crate::state::resolve_tools_dir(app_data_dir).join("ai");
    if !ai_dir.exists() {
        return Ok("Uninstalled Remove BG AI.".into());
    }
    cleanup_stale_ai_files(&ai_dir);
    let deferred_dll = remove_rembg_files_in(&ai_dir)?;
    let _ = fs::remove_dir(&ai_dir);
    if deferred_dll {
        Ok("Remove BG AI removed. Active ONNX DLL will be cleaned up after restart.".into())
    } else {
        Ok("Uninstalled Remove BG AI.".into())
    }
}

pub fn uninstall_ai_upscale(app_data_dir: &Path) -> Result<String, String> {
    let _guard = InstallGuard::acquire()?;
    let ai_dir = crate::state::resolve_tools_dir(app_data_dir).join("ai");
    if !ai_dir.exists() {
        return Ok("Uninstalled Upscale AI.".into());
    }
    cleanup_stale_ai_files(&ai_dir);
    let esrgan_dir = ai_dir.join("realesrgan");
    if esrgan_dir.exists() {
        remove_ignore_not_found(&esrgan_dir, true)?;
    }
    let _ = fs::remove_dir(&ai_dir);
    Ok("Uninstalled Upscale AI.".into())
}

pub fn uninstall_ai_models(app_data_dir: &Path) -> Result<String, String> {
    let _guard = InstallGuard::acquire()?;
    clear_rembg_session();
    let ai_dir = crate::state::resolve_tools_dir(app_data_dir).join("ai");
    if !ai_dir.exists() {
        return Ok("Removed local AI models from tools\\ai.".into());
    }
    cleanup_stale_ai_files(&ai_dir);
    let esrgan_dir = ai_dir.join("realesrgan");
    if esrgan_dir.exists() {
        remove_ignore_not_found(&esrgan_dir, true)?;
    }
    if let Ok(entries) = fs::read_dir(&ai_dir) {
        for ent in entries.flatten() {
            let p = ent.path();
            if p.is_dir() {
                remove_ignore_not_found(&p, true)?;
            }
        }
    }
    let deferred_dll = remove_rembg_files_in(&ai_dir)?;
    let _ = fs::remove_dir(&ai_dir);
    if deferred_dll {
        Ok("AI models removed. Active ONNX DLL will be cleaned up after restart.".into())
    } else {
        Ok("Removed local AI models from tools\\ai.".into())
    }
}

async fn download_with_progress(
    core: &AppCore,
    url: &str,
    dst: &Path,
    tool_name: &str,
    stage: &str,
    base_pct: f32,
    span_pct: f32,
) -> Result<(), String> {
    if AI_INSTALL_CANCEL.load(Ordering::Acquire) {
        return Err("Cancelled".into());
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let resp = core
        .http_client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Download failed: {}", e))?;
    if !resp.status().is_success() {
        return Err(format!("Download returned HTTP {}", resp.status()));
    }
    let total = resp.content_length().unwrap_or(0);
    let mut file = tokio::fs::File::create(dst)
        .await
        .map_err(|e| e.to_string())?;
    let mut stream = resp.bytes_stream();
    let mut done = 0u64;
    let mut last_emit = Instant::now();
    let _ = core.events.send(CoreEvent::ToolInstallProgress {
        name: tool_name.into(),
        progress: base_pct,
        stage: stage.into(),
    });
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(45), stream.next())
        .await
        .map_err(|_| "Download timed out".to_string())?
    {
        if AI_INSTALL_CANCEL.load(Ordering::Acquire) {
            return Err("Cancelled".into());
        }
        let bytes = chunk.map_err(|e| e.to_string())?;
        file.write_all(&bytes).await.map_err(|e| e.to_string())?;
        done += bytes.len() as u64;
        if last_emit.elapsed() >= Duration::from_millis(120) {
            last_emit = Instant::now();
            if total > 0 {
                let pct = base_pct + (done as f32 / total as f32) * span_pct;
                let _ = core.events.send(CoreEvent::ToolInstallProgress {
                    name: tool_name.into(),
                    progress: pct.clamp(0.0, 99.0),
                    stage: format!(
                        "{} ({:.1}/{:.1} MB)",
                        stage,
                        done as f64 / 1_048_576.0,
                        total as f64 / 1_048_576.0
                    ),
                });
            } else {
                let _ = core.events.send(CoreEvent::ToolInstallProgress {
                    name: tool_name.into(),
                    progress: base_pct,
                    stage: format!("{} ({:.1} MB)", stage, done as f64 / 1_048_576.0),
                });
            }
        }
    }
    file.flush().await.map_err(|e| e.to_string())?;
    Ok(())
}

async fn install_ai_rembg_ex(
    core: Arc<AppCore>,
    hq: bool,
    force: bool,
    progress_name: &'static str,
) -> Result<String, String> {
    let _guard = InstallGuard::acquire()?;
    let ai_dir = crate::state::resolve_tools_dir(&core.app_data_dir).join("ai");
    fs::create_dir_all(&ai_dir).map_err(|e| e.to_string())?;
    cleanup_stale_ai_files(&ai_dir);
    let dll_dst = ai_dir.join("onnxruntime.dll");
    let silueta_dst = ai_dir.join("silueta.onnx");
    let isnet_dst = ai_dir.join("isnet-general-use.onnx");

    let need_dll = force || !rembg_paths_for(&core.app_data_dir, RembgModel::Fast).0.is_file();
    let need_silueta = force || !rembg_paths_for(&core.app_data_dir, RembgModel::Fast).1.is_file();
    let need_isnet = hq
        && (force || !rembg_paths_for(&core.app_data_dir, RembgModel::HighQuality).1.is_file())
        || (force && isnet_dst.is_file());

    let mut dll_deferred = false;
    // shortcut: ORT 1.20.1 loads DirectML.dll dynamically (verified via objdump), so we avoid bundling the 202 MB Microsoft.AI.DirectML NuGet; Win11/updated Win10 get GPU acceleration and older Win10 falls back to CPU.
    if need_dll {
        let zip_tmp = ai_dir.join(format!("ort-dml.{}.nupkg.tmp", Uuid::new_v4()));
        let _zip_guard = TempFileGuard::new(zip_tmp.clone());
        download_with_progress(
            &core,
            ORT_DML_NUPKG_URL,
            &zip_tmp,
            progress_name,
            "Downloading ONNX Runtime (DirectML)",
            0.0,
            if need_isnet { 25.0 } else { 50.0 },
        )
        .await?;
        let _ = core.events.send(CoreEvent::ToolInstallProgress {
            name: progress_name.into(),
            progress: if need_isnet { 27.0 } else { 52.0 },
            stage: "Verifying & extracting ONNX Runtime...".into(),
        });
        let zip_c = zip_tmp.clone();
        let dll_c = dll_dst.clone();
        let ai_dir_c = ai_dir.clone();
        dll_deferred = tokio::task::spawn_blocking(move || -> Result<bool, String> {
            verify_sha256_file_cancel(&zip_c, ORT_DML_NUPKG_SHA256)?;
            if AI_INSTALL_CANCEL.load(Ordering::Acquire) {
                return Err("Cancelled".into());
            }
            let f = File::open(&zip_c).map_err(|e| e.to_string())?;
            let mut archive = ZipArchive::new(f).map_err(|e| e.to_string())?;
            if archive.len() > 1_000 {
                return Err("ONNX archive contains too many entries".into());
            }
            let mut idx_main = None;
            let mut idx_shared = None;
            for i in 0..archive.len() {
                let entry = archive.by_index(i).map_err(|e| e.to_string())?;
                let norm = entry.name().replace('\\', "/").to_ascii_lowercase();
                if norm == "runtimes/win-x64/native/onnxruntime.dll" {
                    idx_main = Some(i);
                } else if norm == "runtimes/win-x64/native/onnxruntime_providers_shared.dll" {
                    idx_shared = Some(i);
                }
            }
            let Some(i) = idx_main else {
                return Err("onnxruntime.dll not found inside DirectML package".into());
            };
            let mut remaining = 512u64 * 1024 * 1024;
            let dll_tmp = ai_dir_c.join(format!("onnxruntime.dll.{}.tmp", Uuid::new_v4()));
            let mut dll_tmp_guard = TempFileGuard::new(dll_tmp.clone());
            let shared_tmp = ai_dir_c.join(format!(
                "onnxruntime_providers_shared.dll.{}.tmp",
                Uuid::new_v4()
            ));
            let mut shared_tmp_guard = TempFileGuard::new(shared_tmp.clone());
            {
                let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
                let mut out = File::create(&dll_tmp).map_err(|e| e.to_string())?;
                copy_bounded_ai_cancel(&mut entry, &mut out, &mut remaining, "512 MB")?;
                out.flush().map_err(|e| e.to_string())?;
            }
            if let Some(si) = idx_shared {
                let mut sentry = archive.by_index(si).map_err(|e| e.to_string())?;
                let mut sout = File::create(&shared_tmp).map_err(|e| e.to_string())?;
                copy_bounded_ai_cancel(&mut sentry, &mut sout, &mut remaining, "512 MB")?;
                sout.flush().map_err(|e| e.to_string())?;
            }
            clear_rembg_session();
            DML_DISABLED.store(false, Ordering::Release);
            let retired_main = backup_dll_file(&ai_dir_c, &dll_c)?;
            let shared_dst = ai_dir_c.join("onnxruntime_providers_shared.dll");
            let retired_shared = if idx_shared.is_some() {
                match backup_dll_file(&ai_dir_c, &shared_dst) {
                    Ok(r) => r,
                    Err(e) => {
                        if let Some(ref stale) = retired_main {
                            let _ = fs::rename(stale, &dll_c);
                        }
                        return Err(e);
                    }
                }
            } else {
                None
            };
            if let Err(e) = crate::state::replace_file_atomic(&dll_tmp, &dll_c) {
                if let Some(ref stale) = retired_shared {
                    let _ = fs::rename(stale, &shared_dst);
                }
                if let Some(ref stale) = retired_main {
                    let _ = fs::rename(stale, &dll_c);
                }
                return Err(e);
            }
            dll_tmp_guard.disarm();
            if idx_shared.is_some() {
                if let Err(e) = crate::state::replace_file_atomic(&shared_tmp, &shared_dst) {
                    let _ = fs::remove_file(&dll_c);
                    if let Some(ref stale) = retired_shared {
                        let _ = fs::rename(stale, &shared_dst);
                    }
                    if let Some(ref stale) = retired_main {
                        let _ = fs::rename(stale, &dll_c);
                    }
                    return Err(e);
                }
                shared_tmp_guard.disarm();
            }
            let mut deferred = false;
            for stale in [retired_main, retired_shared].into_iter().flatten() {
                match fs::remove_file(&stale) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => deferred = true,
                }
            }
            Ok(deferred)
        })
        .await
        .map_err(|e| e.to_string())??;
    }

    if need_silueta {
        let model_tmp = ai_dir.join(format!("silueta.{}.onnx.tmp", Uuid::new_v4()));
        let mut model_guard = TempFileGuard::new(model_tmp.clone());
        let (base, span) = if need_isnet { (28.0, 22.0) } else { (55.0, 40.0) };
        download_with_progress(
            &core,
            SILUETA_URL,
            &model_tmp,
            progress_name,
            "Downloading Silueta model",
            base,
            span,
        )
        .await?;
        let _ = core.events.send(CoreEvent::ToolInstallProgress {
            name: progress_name.into(),
            progress: base + span + 2.0,
            stage: "Verifying model checksum...".into(),
        });
        let check_tmp = model_tmp.clone();
        tokio::task::spawn_blocking(move || verify_sha256_file_cancel(&check_tmp, SILUETA_SHA256))
            .await
            .map_err(|e| e.to_string())??;
        clear_rembg_session();
        crate::state::replace_file_atomic(&model_tmp, &silueta_dst)?;
        model_guard.disarm();
    }

    if need_isnet {
        let model_tmp = ai_dir.join(format!("isnet.{}.onnx.tmp", Uuid::new_v4()));
        let mut model_guard = TempFileGuard::new(model_tmp.clone());
        let (base, span) = if need_dll || need_silueta {
            (52.0, 42.0)
        } else {
            (0.0, 92.0)
        };
        download_with_progress(
            &core,
            ISNET_HQ_URL,
            &model_tmp,
            progress_name,
            "Downloading ISNet 1024px model",
            base,
            span,
        )
        .await?;
        let _ = core.events.send(CoreEvent::ToolInstallProgress {
            name: progress_name.into(),
            progress: 96.0,
            stage: "Verifying ISNet checksum...".into(),
        });
        let check_tmp = model_tmp.clone();
        tokio::task::spawn_blocking(move || verify_sha256_file_cancel(&check_tmp, ISNET_HQ_SHA256))
            .await
            .map_err(|e| e.to_string())??;
        clear_rembg_session();
        crate::state::replace_file_atomic(&model_tmp, &isnet_dst)?;
        model_guard.disarm();
    }

    let _ = core.events.send(CoreEvent::ToolInstallProgress {
        name: progress_name.into(),
        progress: 100.0,
        stage: "Ready".into(),
    });
    let ort_env_live = ORT_ENV.lock().unwrap_or_else(|e| e.into_inner()).is_some();
    let restart_needed = need_dll && (dll_deferred || ort_env_live);
    if force && restart_needed {
        Ok("Repaired Remove Background AI (DirectML). Restart Hustfy to activate the updated runtime DLL.".into())
    } else if force {
        Ok("Repaired Remove Background AI (DirectML) in tools\\ai.".into())
    } else if restart_needed {
        Ok("Remove Background AI (DirectML) installed in tools\\ai. Restart Hustfy to activate the updated runtime DLL.".into())
    } else if hq {
        Ok("HQ Remove Background model (ISNet 1024px) installed in tools\\ai.".into())
    } else {
        Ok("Remove Background AI (DirectML) installed in tools\\ai.".into())
    }
}

pub async fn install_ai_rembg(core: Arc<AppCore>) -> Result<String, String> {
    install_ai_rembg_ex(core, false, false, "Remove Background").await
}

pub async fn install_ai_rembg_hq(core: Arc<AppCore>) -> Result<String, String> {
    install_ai_rembg_ex(core, true, false, "Remove Background HQ").await
}

pub async fn repair_ai_rembg(core: Arc<AppCore>) -> Result<String, String> {
    install_ai_rembg_ex(core, false, true, "Repair Remove Background").await
}

pub async fn install_ai_upscale(core: Arc<AppCore>) -> Result<String, String> {
    let _guard = InstallGuard::acquire()?;
    let ai_root = crate::state::resolve_tools_dir(&core.app_data_dir).join("ai");
    fs::create_dir_all(&ai_root).map_err(|e| e.to_string())?;
    cleanup_stale_ai_files(&ai_root);
    let dest = ai_root.join("realesrgan");
    let staging = ai_root.join(format!("realesrgan.staging.{}", Uuid::new_v4()));
    let zip_tmp = ai_root.join(format!("realesrgan.{}.zip.tmp", Uuid::new_v4()));
    let _zip_guard = TempFileGuard::new(zip_tmp.clone());
    let mut staging_guard = TempDirGuard::new(staging.clone());
    download_with_progress(
        &core,
        REALESRGAN_URL,
        &zip_tmp,
        "Upscale AI",
        "Downloading Real-ESRGAN",
        0.0,
        85.0,
    )
    .await?;
    let _ = core.events.send(CoreEvent::ToolInstallProgress {
        name: "Upscale AI".into(),
        progress: 90.0,
        stage: "Verifying & extracting Real-ESRGAN...".into(),
    });
    let zip_c = zip_tmp.clone();
    let staging_c = staging.clone();
    let dest_c = dest.clone();
    let ai_root_c = ai_root.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        verify_sha256_file_cancel(&zip_c, REALESRGAN_SHA256)?;
        if AI_INSTALL_CANCEL.load(Ordering::Acquire) {
            return Err("Cancelled".into());
        }
        fs::create_dir_all(&staging_c).map_err(|e| e.to_string())?;
        let f = File::open(&zip_c).map_err(|e| e.to_string())?;
        let mut archive = ZipArchive::new(f).map_err(|e| e.to_string())?;
        if archive.len() > 1_000 {
            return Err("Real-ESRGAN archive contains too many entries".into());
        }
        let mut remaining = 512u64 * 1024 * 1024;
        for i in 0..archive.len() {
            if AI_INSTALL_CANCEL.load(Ordering::Acquire) {
                return Err("Cancelled".into());
            }
            let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
            let Some(rel) = entry.enclosed_name().map(|p| p.to_path_buf()) else {
                continue;
            };
            let out_p = staging_c.join(rel);
            if entry.is_dir() {
                fs::create_dir_all(&out_p).map_err(|e| e.to_string())?;
            } else {
                if let Some(parent) = out_p.parent() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                let mut out = File::create(&out_p).map_err(|e| e.to_string())?;
                copy_bounded_ai_cancel(&mut entry, &mut out, &mut remaining, "512 MB")?;
            }
        }
        if !staging_c.join("realesrgan-ncnn-vulkan.exe").is_file()
            || !staging_c.join("models").join("realesrgan-x4plus.bin").is_file()
        {
            return Err("Real-ESRGAN archive is missing expected executable or model files".into());
        }
        let bak = ai_root_c.join(format!("realesrgan.bak.{}", Uuid::new_v4()));
        let had_dest = dest_c.exists();
        if had_dest {
            fs::rename(&dest_c, &bak).map_err(|e| e.to_string())?;
        }
        if let Err(e) = fs::rename(&staging_c, &dest_c) {
            if had_dest {
                let _ = fs::rename(&bak, &dest_c);
            }
            return Err(e.to_string());
        }
        if had_dest {
            let _ = fs::remove_dir_all(&bak);
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())??;
    staging_guard.disarm();

    let _ = core.events.send(CoreEvent::ToolInstallProgress {
        name: "Upscale AI".into(),
        progress: 100.0,
        stage: "Ready".into(),
    });
    Ok("Real-ESRGAN installed in tools\\ai\\realesrgan".into())
}

// Keep OrtEnv alive for the process lifetime because ort 2.0.0-rc.15's CURRENT_ENV OnceLock rejects rebuilds.
static ORT_ENV: Mutex<Option<ort::environment::Environment>> = Mutex::new(None);
static DML_DISABLED: AtomicBool = AtomicBool::new(false);

struct CachedRembg {
    model_path: PathBuf,
    using_dml: bool,
    session: Session,
}

static REMBG_SESSION: Mutex<Option<CachedRembg>> = Mutex::new(None);

pub fn clear_rembg_session() {
    *REMBG_SESSION.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

#[cfg(test)]
pub(crate) fn force_cpu_for_test() {
    DML_DISABLED.store(true, Ordering::Release);
    clear_rembg_session();
}

pub fn try_clear_rembg_session() {
    match REMBG_SESSION.try_lock() {
        Ok(mut g) => *g = None,
        Err(std::sync::TryLockError::Poisoned(p)) => *p.into_inner() = None,
        Err(std::sync::TryLockError::WouldBlock) => {}
    }
}

fn ensure_ort_env(dll: &Path) -> Result<ort::environment::Environment, String> {
    let mut env_guard = ORT_ENV.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(env) = env_guard.as_ref() {
        return Ok(env.clone());
    }
    let env = ort::init_from(dll)
        .map_err(|e| format!("Failed to init ONNX Runtime: {}", e))?
        .build()
        .map_err(|e| format!("Failed to build ONNX environment: {}", e))?;
    *env_guard = Some(env.clone());
    Ok(env)
}

fn build_rembg_session(
    env: &ort::environment::Environment,
    model: &Path,
    model_kind: RembgModel,
    allow_dml: bool,
) -> Result<(Session, bool), String> {
    let mut dml_failed = false;
    if allow_dml {
        // DirectML EP requires memory_pattern=false, parallel_execution=false, error_on_failure, and device_id(0) to avoid DML2 on ORT 1.20.1.
        let dml_res = Session::builder(env)
            .and_then(|b| {
                let b = b.with_memory_pattern(false)?;
                let b = b.with_parallel_execution(false)?;
                Ok(b.with_execution_providers([
                    ort::ep::DirectML::default()
                        .with_device_id(0)
                        .build()
                        .error_on_failure(),
                    ort::ep::CPU::default().build(),
                ])?)
            })
            .and_then(|mut b| b.commit_from_file(model));
        if let Ok(session) = dml_res {
            return Ok((session, true));
        }
        dml_failed = true;
    }
    let session = Session::builder(env)
        .and_then(|b| {
            let b = b.with_memory_pattern(true)?;
            let b = b.with_parallel_execution(true)?;
            Ok(b.with_execution_providers([ort::ep::CPU::default().build()])?)
        })
        .and_then(|mut b| b.commit_from_file(model))
        .map_err(|e| format!("Failed to load {}: {}", model_kind.filename(), e))?;
    if dml_failed {
        DML_DISABLED.store(true, Ordering::Release);
    }
    Ok((session, false))
}

fn with_rembg_session<R>(
    app_data_dir: &Path,
    model_kind: RembgModel,
    f: impl Fn(&mut Session) -> Result<R, String>,
) -> Result<R, String> {
    let (dll, model) = rembg_paths_for(app_data_dir, model_kind);
    if !dll.is_file() || !model.is_file() {
        return Err(match model_kind {
            RembgModel::Fast => "Background remover model is not installed yet".into(),
            RembgModel::HighQuality => "HQ model (isnet-general-use.onnx) is not installed yet".into(),
        });
    }
    let env = ensure_ort_env(&dll)?;
    let mut guard = REMBG_SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let need_reload = guard.as_ref().is_none_or(|c| c.model_path != model);
    if need_reload {
        *guard = None;
        let allow_dml = !DML_DISABLED.load(Ordering::Acquire);
        let (session, using_dml) = build_rembg_session(&env, &model, model_kind, allow_dml)?;
        *guard = Some(CachedRembg {
            model_path: model.clone(),
            using_dml,
            session,
        });
    }
    let res = f(&mut guard.as_mut().unwrap().session);
    if res.as_ref().is_err_and(|e| e.starts_with("ONNX inference error:"))
        && guard.as_ref().is_some_and(|c| c.using_dml)
    {
        // Retry once on pure CPU if DirectML fails mid-inference (TDR, VRAM exhaustion, old System32 DirectML.dll).
        DML_DISABLED.store(true, Ordering::Release);
        *guard = None;
        let (session, _) = build_rembg_session(&env, &model, model_kind, false)?;
        *guard = Some(CachedRembg {
            model_path: model,
            using_dml: false,
            session,
        });
        return f(&mut guard.as_mut().unwrap().session);
    }
    res
}

/// Fast box blur over an f32 plane using separable running sums (O(W*H)).
fn box_blur_f32(src: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    if r == 0 || w == 0 || h == 0 {
        return src.to_vec();
    }
    let mut tmp = vec![0.0f32; w * h];
    let mut dst = vec![0.0f32; w * h];
    for y in 0..h {
        let row = y * w;
        let mut sum = 0.0f32;
        let mut cnt = 0usize;
        for x in 0..=r.min(w - 1) {
            sum += src[row + x];
            cnt += 1;
        }
        for x in 0..w {
            tmp[row + x] = sum / cnt as f32;
            let add_x = x + r + 1;
            if add_x < w {
                sum += src[row + add_x];
                cnt += 1;
            }
            if x >= r {
                sum -= src[row + x - r];
                cnt -= 1;
            }
        }
    }
    for x in 0..w {
        let mut sum = 0.0f32;
        let mut cnt = 0usize;
        for y in 0..=r.min(h - 1) {
            sum += tmp[y * w + x];
            cnt += 1;
        }
        for y in 0..h {
            dst[y * w + x] = sum / cnt as f32;
            let add_y = y + r + 1;
            if add_y < h {
                sum += tmp[add_y * w + x];
                cnt += 1;
            }
            if y >= r {
                sum -= tmp[(y - r) * w + x];
                cnt -= 1;
            }
        }
    }
    dst
}

/// Fast Guided Filter refining an upsampled alpha matte along RGB guidance edges.
fn guided_filter_alpha(guide_luma: &[f32], alpha: &[f32], w: usize, h: usize, radius: usize, eps: f32) -> Vec<f32> {
    let mean_i = box_blur_f32(guide_luma, w, h, radius);
    let mean_p = box_blur_f32(alpha, w, h, radius);
    let ip: Vec<f32> = guide_luma.iter().zip(alpha).map(|(i, p)| i * p).collect();
    let mean_ip = box_blur_f32(&ip, w, h, radius);
    drop(ip);
    let ii: Vec<f32> = guide_luma.iter().map(|i| i * i).collect();
    let mean_ii = box_blur_f32(&ii, w, h, radius);
    drop(ii);

    let mut a = vec![0.0f32; w * h];
    let mut b = vec![0.0f32; w * h];
    for idx in 0..w * h {
        let cov_ip = mean_ip[idx] - mean_i[idx] * mean_p[idx];
        let var_i = (mean_ii[idx] - mean_i[idx] * mean_i[idx]).max(0.0);
        let ai = cov_ip / (var_i + eps);
        a[idx] = ai;
        b[idx] = mean_p[idx] - ai * mean_i[idx];
    }
    drop(mean_i);
    drop(mean_p);
    drop(mean_ip);
    drop(mean_ii);
    let mean_a = box_blur_f32(&a, w, h, radius);
    drop(a);
    let mean_b = box_blur_f32(&b, w, h, radius);
    drop(b);
    (0..w * h)
        .map(|idx| (mean_a[idx] * guide_luma[idx] + mean_b[idx]).clamp(0.0, 1.0))
        .collect()
}

/// Normalizes rembg sigmoid output probabilities with guarded min-max scaling and NaN/flat checks.
pub(crate) fn normalize_rembg_mask(mask: &[f32], src_is_flat: bool) -> Result<Vec<f32>, String> {
    let mut mi = f32::INFINITY;
    let mut ma = f32::NEG_INFINITY;
    for &v in mask {
        if !v.is_finite() {
            return Err("ONNX inference error: non-finite mask output".into());
        }
        if v < mi {
            mi = v;
        }
        if v > ma {
            ma = v;
        }
    }
    let span = ma - mi;
    if !src_is_flat && span < 1e-6 {
        return Err("ONNX inference error: degenerate constant mask output".into());
    }
    // Preserve empty/no-subject masks instead of amplifying background noise.
    if mi >= 0.0 && ma < 0.1 {
        return Ok(mask.iter().map(|&v| v.clamp(0.0, 1.0)).collect());
    }
    if span > 1e-6 {
        Ok(mask.iter().map(|&v| ((v - mi) / span).clamp(0.0, 1.0)).collect())
    } else {
        Ok(mask.iter().map(|&v| v.clamp(0.0, 1.0)).collect())
    }
}

/// Bleeds truly opaque foreground RGB outward across 3 edge rings to eliminate background halos.
pub(crate) fn decontaminate_foreground(rgba: &mut RgbaImage) {
    let (w, h) = rgba.dimensions();
    let wu = w as usize;
    let hu = h as usize;
    let orig_raw = rgba.as_raw().clone();
    let mut fg_rgb = orig_raw.clone();
    let mut work = orig_raw.clone();
    // Seed strictly from truly opaque pixels so 200..244 halo pixels get cleaned instead of bleeding tint.
    let mut known_fg: Vec<bool> = orig_raw
        .as_chunks::<4>()
        .0
        .iter()
        .map(|px| px[3] >= 245)
        .collect();

    for _pass in 0..3 {
        let mut next_fg = fg_rgb.clone();
        let mut next_known = known_fg.clone();
        let mut changed = false;
        for y in 0..hu {
            for x in 0..wu {
                let p = y * wu + x;
                let idx = p * 4;
                let orig_a = orig_raw[idx + 3];
                if orig_a == 0 || known_fg[p] {
                    continue;
                }
                let mut sum_r = 0.0f32;
                let mut sum_g = 0.0f32;
                let mut sum_b = 0.0f32;
                let mut sum_w = 0.0f32;
                for dy in -1isize..=1 {
                    let ny = y as isize + dy;
                    if ny < 0 || ny >= hu as isize {
                        continue;
                    }
                    for dx in -1isize..=1 {
                        let nx = x as isize + dx;
                        if nx < 0 || nx >= wu as isize || (dx == 0 && dy == 0) {
                            continue;
                        }
                        let np = ny as usize * wu + nx as usize;
                        if known_fg[np] {
                            let ni = np * 4;
                            let wt = if orig_raw[ni + 3] >= 245 {
                                orig_raw[ni + 3] as f32 / 255.0
                            } else {
                                1.0
                            };
                            sum_r += fg_rgb[ni] as f32 * wt;
                            sum_g += fg_rgb[ni + 1] as f32 * wt;
                            sum_b += fg_rgb[ni + 2] as f32 * wt;
                            sum_w += wt;
                        }
                    }
                }
                if sum_w > 0.0 {
                    let est_r = sum_r / sum_w;
                    let est_g = sum_g / sum_w;
                    let est_b = sum_b / sum_w;
                    next_fg[idx] = est_r.round().clamp(0.0, 255.0) as u8;
                    next_fg[idx + 1] = est_g.round().clamp(0.0, 255.0) as u8;
                    next_fg[idx + 2] = est_b.round().clamp(0.0, 255.0) as u8;
                    next_known[p] = true;
                    let mix = (1.0 - orig_a as f32 / 255.0).powf(1.5).clamp(0.0, 0.9);
                    work[idx] = (orig_raw[idx] as f32 * (1.0 - mix) + est_r * mix)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    work[idx + 1] = (orig_raw[idx + 1] as f32 * (1.0 - mix) + est_g * mix)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    work[idx + 2] = (orig_raw[idx + 2] as f32 * (1.0 - mix) + est_b * mix)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
        fg_rgb = next_fg;
        known_fg = next_known;
    }
    rgba.as_mut().copy_from_slice(&work);
}

pub fn remove_background_ai_ex(
    app_data_dir: &Path,
    input: &Path,
    out_dir: &Path,
    bg_color: Option<[u8; 3]>,
    out_ext: &str,
    model_kind: RembgModel,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<PathBuf, String> {
    check_cancel(cancel)?;
    let img = load_image_oriented(input)?;
    let (ow, oh) = (img.width(), img.height());
    super::check_canvas_budget(ow, oh)?;
    let src_is_flat = luma_span(&img) < 8;
    let model_in = model_kind.input_size();
    let guide_rgb = flatten_to_rgb(&img);
    let resized = image::imageops::resize(
        &guide_rgb,
        model_in as u32,
        model_in as u32,
        FilterType::Lanczos3,
    );

    let (mean, std) = model_kind.norm_params();
    // Silueta (rembg base.py) normalizes by max pixel value; ISNet (DIS Inference.py) divides by 255.
    let denom = match model_kind {
        RembgModel::Fast => resized.as_raw().iter().copied().max().unwrap_or(1).max(1) as f32,
        RembgModel::HighQuality => 255.0,
    };
    let mut tensor = vec![0.0f32; 3 * model_in * model_in];
    let plane = model_in * model_in;
    for y in 0..model_in {
        for x in 0..model_in {
            let px = resized.get_pixel(x as u32, y as u32).0;
            let idx = y * model_in + x;
            tensor[idx] = (px[0] as f32 / denom - mean[0]) / std[0];
            tensor[plane + idx] = (px[1] as f32 / denom - mean[1]) / std[1];
            tensor[2 * plane + idx] = (px[2] as f32 / denom - mean[2]) / std[2];
        }
    }

    check_cancel(cancel)?;
    let mask_u16 = with_rembg_session(app_data_dir, model_kind, |session| {
        let input_tensor =
            TensorRef::from_array_view(([1usize, 3, model_in, model_in], tensor.as_slice()))
                .map_err(|e| format!("Tensor error: {}", e))?;
        let input_name = session.inputs()[0].name().to_string();
        let outputs = session
            .run(ort::inputs![input_name => input_tensor])
            .map_err(|e| format!("ONNX inference error: {}", e))?;
        let (shape, mask_slice) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("Output tensor error: {}", e))?;
        let expected_h = shape.iter().rev().nth(1).copied().unwrap_or(0) as usize;
        let expected_w = shape.iter().next_back().copied().unwrap_or(0) as usize;
        if mask_slice.len() < plane || (expected_w > 0 && expected_h > 0 && (expected_w != model_in || expected_h != model_in)) {
            return Err("ONNX inference error: unexpected mask output shape".into());
        }
        let probs = normalize_rembg_mask(&mask_slice[..plane], src_is_flat)?;
        let mut mask_img = image::ImageBuffer::<image::Luma<u16>, Vec<u16>>::new(model_in as u32, model_in as u32);
        for (i, prob) in probs.into_iter().enumerate() {
            let x = (i % model_in) as u32;
            let y = (i / model_in) as u32;
            mask_img.put_pixel(x, y, image::Luma([(prob * 65535.0).round() as u16]));
        }
        Ok(mask_img)
    })?;

    check_cancel(cancel)?;
    let upsampled = image::imageops::resize(&mask_u16, ow, oh, FilterType::Triangle);
    let alpha_f: Vec<f32> = upsampled.pixels().map(|a| a[0] as f32 / 65535.0).collect();
    drop(upsampled);

    // ISNet 1024px already produces a native high-detail matte; only mildly refine upscaled Silueta 320px masks.
    let refined = if model_kind == RembgModel::Fast && ow.max(oh) > 320 {
        let guide: Vec<f32> = guide_rgb
            .pixels()
            .map(|p| (0.2126 * p[0] as f32 + 0.7152 * p[1] as f32 + 0.0722 * p[2] as f32) / 255.0)
            .collect();
        drop(guide_rgb);
        let radius = ((ow.max(oh) / 512) as usize).clamp(1, 3);
        let out = guided_filter_alpha(&guide, &alpha_f, ow as usize, oh as usize, radius, 1e-4);
        drop(guide);
        drop(alpha_f);
        out
    } else {
        drop(guide_rgb);
        alpha_f
    };

    let mut out_rgba: RgbaImage = match img {
        DynamicImage::ImageRgba8(b) => b,
        other => other.to_rgba8(),
    };
    for (idx, px) in out_rgba.pixels_mut().enumerate() {
        let raw_a = refined[idx];
        let alpha = if raw_a <= 0.03 {
            0
        } else if raw_a >= 0.97 {
            255
        } else {
            (((raw_a - 0.03) / 0.94) * 255.0).round().clamp(0.0, 255.0) as u8
        };
        let eff_a = ((px[3] as u16 * alpha as u16 + 127) / 255) as u8;
        px[3] = eff_a;
    }

    // Decontaminate straight-alpha foreground edges BEFORE solid-BG compositing so halos never bake in.
    check_cancel(cancel)?;
    decontaminate_foreground(&mut out_rgba);

    if let Some(bg) = bg_color {
        for px in out_rgba.pixels_mut() {
            let a = px[3] as f32 / 255.0;
            let inv = 1.0 - a;
            px[0] = (px[0] as f32 * a + bg[0] as f32 * inv).round().clamp(0.0, 255.0) as u8;
            px[1] = (px[1] as f32 * a + bg[1] as f32 * inv).round().clamp(0.0, 255.0) as u8;
            px[2] = (px[2] as f32 * a + bg[2] as f32 * inv).round().clamp(0.0, 255.0) as u8;
            px[3] = 255;
        }
    } else {
        for px in out_rgba.pixels_mut() {
            if px[3] == 0 {
                px[0] = 0;
                px[1] = 0;
                px[2] = 0;
            }
        }
    }

    let req_ext = out_ext.trim_start_matches('.').to_ascii_lowercase();
    let final_ext = if bg_color.is_some() {
        match req_ext.as_str() {
            "jpg" | "jpeg" => "jpg",
            "webp" => "webp",
            _ => "png",
        }
    } else if req_ext == "webp" {
        "webp"
    } else {
        "png"
    };
    let out_path = image_output_path(out_dir, &source_stem(input), "nobg", final_ext);
    super::save_image_hq_cancel(&DynamicImage::ImageRgba8(out_rgba), &out_path, final_ext, 98, cancel)?;
    Ok(out_path)
}

pub fn remove_background_ai(
    app_data_dir: &Path,
    input: &Path,
    out_dir: &Path,
    bg_color: Option<[u8; 3]>,
    out_ext: &str,
) -> Result<PathBuf, String> {
    remove_background_ai_ex(
        app_data_dir,
        input,
        out_dir,
        bg_color,
        out_ext,
        RembgModel::Fast,
        None,
    )
}

pub(crate) fn luma_span(img: &DynamicImage) -> u8 {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return 0;
    }
    // 2D stratified grid avoids linear-stride aliasing onto column x=0 on 1024-aligned widths.
    let cols = w.min(64);
    let rows = h.min(64);
    let mut min_v = 255u8;
    let mut max_v = 0u8;
    for ry in 0..rows {
        let y = ((ry as u64 * h as u64) / rows as u64) as u32;
        for rx in 0..cols {
            let x = ((rx as u64 * w as u64) / cols as u64) as u32;
            let p = img.get_pixel(x, y).0;
            let luma = ((p[0] as u16 * 77 + p[1] as u16 * 150 + p[2] as u16 * 29) >> 8) as u8;
            min_v = min_v.min(luma);
            max_v = max_v.max(luma);
        }
    }
    max_v.saturating_sub(min_v)
}

/// Dilates opaque RGB colors into transparent borders so Real-ESRGAN doesn't bake dark fringes.
pub(crate) fn dilate_transparent_rgb(rgba: &mut RgbaImage) {
    let (w, h) = rgba.dimensions();
    let wu = w as usize;
    let hu = h as usize;
    let mut buf = rgba.as_raw().clone();
    for _ in 0..4 {
        let mut next = buf.clone();
        let mut updated = false;
        for y in 0..hu {
            for x in 0..wu {
                let idx = (y * wu + x) * 4;
                if buf[idx + 3] > 16 {
                    continue;
                }
                let mut sr = 0u32;
                let mut sg = 0u32;
                let mut sb = 0u32;
                let mut cnt = 0u32;
                for dy in -1isize..=1 {
                    let ny = y as isize + dy;
                    if ny < 0 || ny >= hu as isize {
                        continue;
                    }
                    for dx in -1isize..=1 {
                        let nx = x as isize + dx;
                        if nx < 0 || nx >= wu as isize {
                            continue;
                        }
                        let ni = (ny as usize * wu + nx as usize) * 4;
                        if buf[ni + 3] > 16 {
                            sr += buf[ni] as u32;
                            sg += buf[ni + 1] as u32;
                            sb += buf[ni + 2] as u32;
                            cnt += 1;
                        }
                    }
                }
                if let (Some(r), Some(g), Some(b)) = (
                    sr.checked_div(cnt),
                    sg.checked_div(cnt),
                    sb.checked_div(cnt),
                ) {
                    next[idx] = r as u8;
                    next[idx + 1] = g as u8;
                    next[idx + 2] = b as u8;
                    next[idx + 3] = 255; // Mark filled in working buffer so subsequent passes expand outward.
                    updated = true;
                }
            }
        }
        buf = next;
        if !updated {
            break;
        }
    }
    // Restore original alpha channel while keeping dilated RGB edges.
    for (dst, src) in rgba.as_mut().as_chunks_mut::<4>().0.iter_mut().zip(buf.as_chunks::<4>().0) {
        dst[0] = src[0];
        dst[1] = src[1];
        dst[2] = src[2];
    }
}

fn open_image_large_limits(path: &Path) -> Result<DynamicImage, String> {
    let mut reader = ImageReader::open(path)
        .map_err(|e| format!("Failed to open upscaled output: {}", e))?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(2u64 * 1024 * 1024 * 1024); // 2 GiB for 4x large photos
    reader.limits(limits);
    reader
        .decode()
        .map_err(|e| format!("Upscaled output error: {}", e))
}

pub fn upscale_image_ai_ex(
    app_data_dir: &Path,
    input: &Path,
    out_dir: &Path,
    scale: u8,
    mode: UpscaleMode,
    out_ext: &str,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<PathBuf, String> {
    check_cancel(cancel)?;
    let (exe, _) = upscale_paths(app_data_dir);
    if !exe.is_file() {
        return Err("Real-ESRGAN AI is not installed yet".into());
    }
    let exe_dir = exe.parent().unwrap_or_else(|| Path::new("."));
    let src_img = load_image_oriented(input)?;
    let (orig_w, orig_h) = (src_img.width(), src_img.height());
    if orig_w.max(orig_h) > 4096 {
        return Err("Image exceeds 4096 px; resize below 4096 px before AI upscaling.".into());
    }
    let has_alpha = has_transparency(&src_img);
    let src_rgba = has_alpha.then(|| src_img.to_rgba8());
    let src_span = luma_span(&src_img);

    let req_scale = if scale <= 2 { 2u8 } else { 4u8 };
    let fast2x_model_exists = exe_dir
        .join("models")
        .join("realesr-animevideov3-x2.bin")
        .is_file();

    // Determine model, native scale factor, and optional RestoreBlurry pre-downscale.
    let (model_name, native_s, prep_img): (&str, u32, DynamicImage) = match mode {
        UpscaleMode::Fast2x if fast2x_model_exists => {
            ("realesr-animevideov3", 2, src_img.clone())
        }
        UpscaleMode::Anime => ("realesrgan-x4plus-anime", 4, src_img.clone()),
        UpscaleMode::RestoreBlurry => {
            // Pre-downscaling soft/blurry high-res images lets x4plus synthesize crisp edges.
            let (pw, ph) = compute_restore_blurry_prep_dims(orig_w, orig_h);
            let prep = if pw != orig_w || ph != orig_h {
                super::resize_premultiplied(&src_img, pw, ph, FilterType::Lanczos3)
            } else {
                src_img.clone()
            };
            ("realesrgan-x4plus", 4, prep)
        }
        _ => ("realesrgan-x4plus", 4, src_img.clone()),
    };
    let model_bin = exe_dir.join("models").join(format!("{}.bin", model_name));
    if model_name != "realesr-animevideov3" && !model_bin.is_file() {
        return Err(format!("Upscale model file is missing: {}.bin", model_name));
    }
    let (in_w, in_h) = (prep_img.width(), prep_img.height());
    let (target_w, target_h) = match mode {
        UpscaleMode::Fast2x => (orig_w.saturating_mul(2), orig_h.saturating_mul(2)),
        _ => (
            orig_w.saturating_mul(req_scale as u32),
            orig_h.saturating_mul(req_scale as u32),
        ),
    };
    let raw_out_px = (in_w as u64)
        .saturating_mul(native_s as u64)
        .saturating_mul(in_h as u64)
        .saturating_mul(native_s as u64);
    let target_out_px = (target_w as u64).saturating_mul(target_h as u64);
    const MAX_UPSCALE_PIXELS: u64 = 68_000_000;
    if raw_out_px.max(target_out_px) > MAX_UPSCALE_PIXELS {
        if native_s == 4 && req_scale == 2 && target_out_px <= MAX_UPSCALE_PIXELS {
            return Err(format!(
                "4× AI model intermediate ({}×{}) exceeds the 68 MP memory safety limit. Switch to Fast 2x or resize input below 2048 px.",
                in_w.saturating_mul(native_s),
                in_h.saturating_mul(native_s),
            ));
        }
        return Err(format!(
            "Upscaled output exceeds the 68 MP memory safety limit ({}×{} → {}×{}). Use 2x or resize the input first.",
            orig_w, orig_h, target_w, target_h
        ));
    }

    let mut prep_for_esrgan = prep_img;
    if has_alpha {
        let mut rgba = prep_for_esrgan.to_rgba8();
        dilate_transparent_rgb(&mut rgba);
        prep_for_esrgan = DynamicImage::ImageRgba8(rgba);
    }

    let tmp_in_path = std::env::temp_dir().join(format!("hustfy-up-in-{}.png", Uuid::new_v4()));
    let tmp_out_path = std::env::temp_dir().join(format!("hustfy-up-out-{}.png", Uuid::new_v4()));
    let _in_guard = TempFileGuard::new(tmp_in_path.clone());
    let _out_guard = TempFileGuard::new(tmp_out_path.clone());

    let png_bytes = encode_png_fast(&prep_for_esrgan)?;
    fs::write(&tmp_in_path, png_bytes).map_err(|e| e.to_string())?;

    let run_esrgan = |tile: Option<u32>| -> Result<std::process::Output, String> {
        let _ = fs::remove_file(&tmp_out_path);
        let mut cmd = std::process::Command::new(&exe);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.args(["-i"])
            .arg(&tmp_in_path)
            .args(["-o"])
            .arg(&tmp_out_path)
            .args(["-n", model_name, "-s", &native_s.to_string(), "-f", "png"]);
        if let Some(t) = tile {
            cmd.args(["-t", &t.to_string()]);
        }
        cmd.current_dir(exe_dir);
        crate::state::run_command_with_timeout_cancel(
            &mut cmd,
            Duration::from_secs(300),
            "Real-ESRGAN",
            cancel,
        )
    };

    let mut out = run_esrgan(None)?;
    if !out.status.success() || !tmp_out_path.is_file() {
        check_cancel(cancel)?;
        // Retry once with smaller VRAM tiles (-t 256) for 4 GB GPUs.
        out = run_esrgan(Some(256))?;
    }
    if !out.status.success() || !tmp_out_path.is_file() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let tail: String = stderr
            .lines()
            .rev()
            .take(6)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" | ");
        return Err(format!(
            "Real-ESRGAN failed: {}",
            if tail.is_empty() { "unknown error" } else { &tail }
        ));
    }

    let mut upscaled = open_image_large_limits(&tmp_out_path)?;
    let exp_w = in_w * native_s;
    let exp_h = in_h * native_s;
    if upscaled.width() != exp_w || upscaled.height() != exp_h {
        return Err(format!(
            "Real-ESRGAN returned unexpected size {}×{} (expected {}×{})",
            upscaled.width(),
            upscaled.height(),
            exp_w,
            exp_h
        ));
    }
    if src_span > 16 && luma_span(&upscaled) < 4 {
        return Err(
            "Real-ESRGAN produced a blank image (Vulkan GPU driver issue); try updating GPU drivers."
                .into(),
        );
    }

    if upscaled.width() != target_w || upscaled.height() != target_h {
        upscaled = super::resize_premultiplied(&upscaled, target_w, target_h, FilterType::Lanczos3);
    }

    if let Some(ref s_rgba) = src_rgba {
        let mut up_rgba = upscaled.to_rgba8();
        if mode == UpscaleMode::RestoreBlurry || !up_rgba.pixels().any(|p| p[3] < 255) {
            let src_alpha = image::GrayImage::from_fn(orig_w, orig_h, |x, y| {
                image::Luma([s_rgba.get_pixel(x, y).0[3]])
            });
            let up_alpha =
                image::imageops::resize(&src_alpha, target_w, target_h, FilterType::Triangle);
            for (x, y, px) in up_rgba.enumerate_pixels_mut() {
                px[3] = up_alpha.get_pixel(x, y).0[0];
            }
            upscaled = DynamicImage::ImageRgba8(up_rgba);
        }
    }

    let suffix = if mode == UpscaleMode::RestoreBlurry {
        format!("restored_{}x", req_scale)
    } else if mode == UpscaleMode::Fast2x {
        "2x".into()
    } else {
        format!("{}x", req_scale)
    };
    let clean_ext = out_ext.trim_start_matches('.').to_ascii_lowercase();
    let out_path = image_output_path(out_dir, &source_stem(input), &suffix, &clean_ext);
    super::save_image_hq_cancel(&upscaled, &out_path, &clean_ext, 98, cancel)?;
    Ok(out_path)
}

pub fn upscale_image_ai(
    app_data_dir: &Path,
    input: &Path,
    out_dir: &Path,
    scale: u8,
    anime: bool,
    out_ext: &str,
) -> Result<PathBuf, String> {
    let mode = if anime {
        UpscaleMode::Anime
    } else {
        UpscaleMode::Photo
    };
    upscale_image_ai_ex(app_data_dir, input, out_dir, scale, mode, out_ext, None)
}
