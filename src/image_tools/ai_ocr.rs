use super::{
    image_output_path, load_image_oriented, save_image_format, save_image_hq, source_stem,
    CREATE_NO_WINDOW,
};
use crate::events::CoreEvent;
use crate::state::AppCore;
use futures_util::StreamExt;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::imageops::FilterType;
use image::{DynamicImage, ExtendedColorType, ImageEncoder, RgbaImage};
use ort::session::Session;
use ort::value::TensorRef;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;
use zip::ZipArchive;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const ORT_ZIP_URL: &str =
    "https://github.com/microsoft/onnxruntime/releases/download/v1.20.1/onnxruntime-win-x64-1.20.1.zip";
const ORT_ZIP_SHA256: &str = "78d447051e48bd2e1e778bba378bec4ece11191c9e538cf7b2c4a4565e8f5581";
const SILUETA_URL: &str =
    "https://github.com/danielgatis/rembg/releases/download/v0.0.0/silueta.onnx";
const SILUETA_SHA256: &str = "75da6c8d2f8096ec743d071951be73b4a8bc7b3e51d9a6625d63644f90ffeedb";
const REALESRGAN_URL: &str =
    "https://github.com/xinntao/Real-ESRGAN/releases/download/v0.2.5.0/realesrgan-ncnn-vulkan-20220424-windows.zip";
const REALESRGAN_SHA256: &str = "abc02804e17982a3be33675e4d471e91ea374e65b70167abc09e31acb412802d";

pub fn list_windows_ocr_languages() -> Vec<String> {
    let script = r#"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Add-Type -AssemblyName System.Runtime.WindowsRuntime
[void][Windows.Media.Ocr.OcrEngine, Windows.Foundation, ContentType=WindowsRuntime]
[Windows.Media.Ocr.OcrEngine]::AvailableRecognizerLanguages | ForEach-Object { $_.LanguageTag }
"#;
    let mut cmd = std::process::Command::new("powershell.exe");
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        script,
    ])
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::null());
    let Ok(out) = crate::state::run_command_with_timeout(
        &mut cmd,
        Duration::from_secs(15),
        "Windows OCR languages",
    ) else {
        return vec!["en-US".into()];
    };
    let langs: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    if langs.is_empty() {
        vec!["en-US".into()]
    } else {
        langs
    }
}

pub fn run_windows_ocr(input: &Path, lang_tag: Option<&str>) -> Result<String, String> {
    // Convert non-standard formats (HEIC/AVIF/SVG/WebP) to a temp PNG for WinRT BitmapDecoder.
    let ext = input
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let (ocr_path, cleanup_tmp) = if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "bmp" | "tiff" | "tif") {
        (input.to_path_buf(), None)
    } else {
        let img = load_image_oriented(input)?;
        let tmp = std::env::temp_dir().join(format!("hustfy-ocr-{}.png", Uuid::new_v4()));
        save_image_format(&img, &tmp, "png", 100)?;
        (tmp.clone(), Some(tmp))
    };

    let script = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Add-Type -AssemblyName System.Runtime.WindowsRuntime
[void][Windows.Storage.StorageFile, Windows.Storage, ContentType=WindowsRuntime]
[void][Windows.Graphics.Imaging.BitmapDecoder, Windows.Foundation, ContentType=WindowsRuntime]
[void][Windows.Graphics.Imaging.SoftwareBitmap, Windows.Foundation, ContentType=WindowsRuntime]
[void][Windows.Media.Ocr.OcrEngine, Windows.Foundation, ContentType=WindowsRuntime]
[void][Windows.Globalization.Language, Windows.Foundation, ContentType=WindowsRuntime]
[void][Windows.Graphics.Imaging.BitmapPixelFormat, Windows.Foundation, ContentType=WindowsRuntime]
[void][Windows.Graphics.Imaging.BitmapAlphaMode, Windows.Foundation, ContentType=WindowsRuntime]
[void][Windows.Graphics.Imaging.BitmapTransform, Windows.Foundation, ContentType=WindowsRuntime]

$asTaskGeneric = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {
    $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1'
})[0]
function Await($WinRtTask, $ResultType) {
    $asTask = $asTaskGeneric.MakeGenericMethod($ResultType)
    $netTask = $asTask.Invoke($null, @($WinRtTask))
    $netTask.Wait(-1) | Out-Null
    $netTask.Result
}

$imgPath = $env:HUSTFY_OCR_PATH
$langTag = $env:HUSTFY_OCR_LANG
$file = Await ([Windows.Storage.StorageFile]::GetFileFromPathAsync($imgPath)) ([Windows.Storage.StorageFile])
$stream = Await ($file.OpenAsync([Windows.Storage.FileAccessMode]::Read)) ([Windows.Storage.Streams.IRandomAccessStream])
$decoder = Await ([Windows.Graphics.Imaging.BitmapDecoder]::CreateAsync($stream)) ([Windows.Graphics.Imaging.BitmapDecoder])
$maxDim = [uint32][Windows.Media.Ocr.OcrEngine]::MaxImageDimension
$pxW = [uint32]$decoder.PixelWidth
$pxH = [uint32]$decoder.PixelHeight
$transform = New-Object Windows.Graphics.Imaging.BitmapTransform
if ($pxW -gt $maxDim -or $pxH -gt $maxDim) {
    $scale = [double]$maxDim / [double]([Math]::Max($pxW, $pxH))
    $transform.ScaledWidth = [uint32][Math]::Max(1, [Math]::Floor($pxW * $scale))
    $transform.ScaledHeight = [uint32][Math]::Max(1, [Math]::Floor($pxH * $scale))
}
$bitmap = Await ($decoder.GetSoftwareBitmapAsync([Windows.Graphics.Imaging.BitmapPixelFormat]::Bgra8, [Windows.Graphics.Imaging.BitmapAlphaMode]::Premultiplied, $transform, [Windows.Graphics.Imaging.ExifOrientationMode]::RespectExifOrientation, [Windows.Graphics.Imaging.ColorManagementMode]::DoNotColorManage)) ([Windows.Graphics.Imaging.SoftwareBitmap])
$stream.Dispose()

$engine = $null
if ($langTag -and $langTag -ne 'auto') {
    $lang = New-Object Windows.Globalization.Language($langTag)
    $engine = [Windows.Media.Ocr.OcrEngine]::TryCreateFromLanguage($lang)
}
if (-not $engine) {
    $engine = [Windows.Media.Ocr.OcrEngine]::TryCreateFromUserProfileLanguages()
}
if (-not $engine) {
    $langs = [Windows.Media.Ocr.OcrEngine]::AvailableRecognizerLanguages
    if ($langs.Count -gt 0) { $engine = [Windows.Media.Ocr.OcrEngine]::TryCreateFromLanguage($langs[0]) }
}
if (-not $engine) { throw 'No Windows OCR language pack installed.' }

$res = Await ($engine.RecognizeAsync($bitmap)) ([Windows.Media.Ocr.OcrResult])
($res.Lines | ForEach-Object { $_.Text }) -join "`n"
"#;

    let mut cmd = std::process::Command::new("powershell.exe");
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        script,
    ])
    .env("HUSTFY_OCR_PATH", ocr_path.to_string_lossy().to_string())
    .env("HUSTFY_OCR_LANG", lang_tag.unwrap_or("auto"))
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped());

    let output = crate::state::run_command_with_timeout(
        &mut cmd,
        Duration::from_secs(60),
        "Windows OCR",
    );
    if let Some(tmp) = cleanup_tmp {
        let _ = fs::remove_file(tmp);
    }
    let out = output?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "Windows OCR failed".into()
        } else {
            err
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/* ---------- AI tool paths inside Hustfy's tools\ai\ ---------- */
pub fn rembg_paths(app_data_dir: &Path) -> (PathBuf, PathBuf) {
    for dir in crate::state::bundled_tool_search_dirs(Some(app_data_dir)) {
        let root = dir.join("ai");
        let dll = root.join("onnxruntime.dll");
        let model = root.join("silueta.onnx");
        if dll.is_file() && model.is_file() {
            return (dll, model);
        }
    }
    let fallback = crate::state::resolve_tools_dir(app_data_dir).join("ai");
    (fallback.join("onnxruntime.dll"), fallback.join("silueta.onnx"))
}

pub fn is_rembg_ready(app_data_dir: &Path) -> bool {
    let (dll, model) = rembg_paths(app_data_dir);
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

async fn download_with_progress(
    core: &AppCore,
    url: &str,
    dst: &Path,
    tool_name: &str,
    stage: &str,
    base_pct: f32,
    span_pct: f32,
) -> Result<(), String> {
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
                    stage: stage.into(),
                });
            }
        }
    }
    file.flush().await.map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn install_ai_rembg(core: Arc<AppCore>) -> Result<String, String> {
    let ai_dir = crate::state::resolve_tools_dir(&core.app_data_dir).join("ai");
    fs::create_dir_all(&ai_dir).map_err(|e| e.to_string())?;
    let dll_dst = ai_dir.join("onnxruntime.dll");
    let model_dst = ai_dir.join("silueta.onnx");

    if !dll_dst.is_file() {
        let zip_tmp = ai_dir.join("ort.zip.tmp");
        let res = download_with_progress(
            &core,
            ORT_ZIP_URL,
            &zip_tmp,
            "Remove Background",
            "Downloading ONNX Runtime...",
            0.0,
            55.0,
        )
        .await;
        if let Err(e) = res {
            let _ = fs::remove_file(&zip_tmp);
            return Err(e);
        }
        let zip_c = zip_tmp.clone();
        let dll_c = dll_dst.clone();
        let ai_dir_c = ai_dir.clone();
        let extract_res = tokio::task::spawn_blocking(move || -> Result<(), String> {
            crate::state::verify_sha256_file(&zip_c, ORT_ZIP_SHA256)?;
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
                if norm.ends_with("/lib/onnxruntime.dll") {
                    idx_main = Some(i);
                } else if norm.ends_with("/lib/onnxruntime_providers_shared.dll") {
                    idx_shared = Some(i);
                }
            }
            let Some(i) = idx_main else {
                return Err("onnxruntime.dll not found inside archive".into());
            };
            let mut remaining = 512u64 * 1024 * 1024;
            let dll_tmp = ai_dir_c.join(format!("onnxruntime.dll.{}.tmp", Uuid::new_v4()));
            let shared_tmp = ai_dir_c.join(format!("onnxruntime_providers_shared.dll.{}.tmp", Uuid::new_v4()));
            let res = (|| -> Result<(), String> {
                {
                    let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
                    let mut out = File::create(&dll_tmp).map_err(|e| e.to_string())?;
                    crate::state::copy_bounded(&mut entry, &mut out, &mut remaining, "512 MB")?;
                    out.flush().map_err(|e| e.to_string())?;
                }
                if let Some(si) = idx_shared {
                    {
                        let mut sentry = archive.by_index(si).map_err(|e| e.to_string())?;
                        let mut sout = File::create(&shared_tmp).map_err(|e| e.to_string())?;
                        crate::state::copy_bounded(&mut sentry, &mut sout, &mut remaining, "512 MB")?;
                        sout.flush().map_err(|e| e.to_string())?;
                    }
                    let shared_dst = ai_dir_c.join("onnxruntime_providers_shared.dll");
                    if shared_dst.exists() {
                        let _ = fs::remove_file(&shared_dst);
                    }
                    fs::rename(&shared_tmp, &shared_dst).map_err(|e| e.to_string())?;
                }
                if dll_c.exists() {
                    let _ = fs::remove_file(&dll_c);
                }
                fs::rename(&dll_tmp, &dll_c).map_err(|e| e.to_string())?;
                Ok(())
            })();
            if res.is_err() {
                let _ = fs::remove_file(&dll_tmp);
                let _ = fs::remove_file(&shared_tmp);
            }
            res
        })
        .await
        .map_err(|e| e.to_string())?;
        let _ = fs::remove_file(&zip_tmp);
        extract_res?;
    }

    if !model_dst.is_file() {
        let model_tmp = ai_dir.join("silueta.onnx.tmp");
        let res = download_with_progress(
            &core,
            SILUETA_URL,
            &model_tmp,
            "Remove Background",
            "Downloading Silueta model...",
            55.0,
            43.0,
        )
        .await;
        if let Err(e) = res {
            let _ = fs::remove_file(&model_tmp);
            return Err(e);
        }
        let check_tmp = model_tmp.clone();
        let verify_res = tokio::task::spawn_blocking(move || {
            crate::state::verify_sha256_file(&check_tmp, SILUETA_SHA256)
        })
        .await
        .map_err(|e| e.to_string())?;
        if let Err(e) = verify_res {
            let _ = fs::remove_file(&model_tmp);
            return Err(e);
        }
        fs::rename(&model_tmp, &model_dst).map_err(|e| e.to_string())?;
    }

    let _ = core.events.send(CoreEvent::ToolInstallProgress {
        name: "Remove Background".into(),
        progress: 100.0,
        stage: "Ready".into(),
    });
    Ok("Remove Background AI installed in tools\\ai".into())
}

pub async fn install_ai_upscale(core: Arc<AppCore>) -> Result<String, String> {
    let ai_root = crate::state::resolve_tools_dir(&core.app_data_dir).join("ai");
    fs::create_dir_all(&ai_root).map_err(|e| e.to_string())?;
    let dest = ai_root.join("realesrgan");
    let staging = ai_root.join(format!("realesrgan.staging.{}", Uuid::new_v4()));
    let zip_tmp = ai_root.join(format!("realesrgan.{}.zip.tmp", Uuid::new_v4()));
    let res = download_with_progress(
        &core,
        REALESRGAN_URL,
        &zip_tmp,
        "Upscale AI",
        "Downloading Real-ESRGAN...",
        0.0,
        88.0,
    )
    .await;
    if let Err(e) = res {
        let _ = fs::remove_file(&zip_tmp);
        return Err(e);
    }
    let _ = core.events.send(CoreEvent::ToolInstallProgress {
        name: "Upscale AI".into(),
        progress: 92.0,
        stage: "Extracting Real-ESRGAN...".into(),
    });
    let zip_c = zip_tmp.clone();
    let staging_c = staging.clone();
    let dest_c = dest.clone();
    let ai_root_c = ai_root.clone();
    let extract_res = tokio::task::spawn_blocking(move || -> Result<(), String> {
        crate::state::verify_sha256_file(&zip_c, REALESRGAN_SHA256)?;
        fs::create_dir_all(&staging_c).map_err(|e| e.to_string())?;
        let f = File::open(&zip_c).map_err(|e| e.to_string())?;
        let mut archive = ZipArchive::new(f).map_err(|e| e.to_string())?;
        if archive.len() > 1_000 {
            return Err("Real-ESRGAN archive contains too many entries".into());
        }
        let mut remaining = 512u64 * 1024 * 1024;
        for i in 0..archive.len() {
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
                crate::state::copy_bounded(&mut entry, &mut out, &mut remaining, "512 MB")?;
            }
        }
        if !staging_c.join("realesrgan-ncnn-vulkan.exe").is_file()
            || !staging_c.join("models").join("realesrgan-x4plus.bin").is_file()
        {
            return Err("Real-ESRGAN archive is missing expected executable or model files".into());
        }
        // Swap staging folder atomically into place with backup rollback.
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
    .map_err(|e| e.to_string())?;
    let _ = fs::remove_file(&zip_tmp);
    if extract_res.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    extract_res?;

    Ok("Real-ESRGAN installed in tools\\ai\\realesrgan".into())
}

static REMBG_SESSION: Mutex<Option<(ort::environment::Environment, Session)>> = Mutex::new(None);

#[cfg(test)]
pub(crate) fn clear_rembg_session() {
    *REMBG_SESSION.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn with_rembg_session<R>(
    app_data_dir: &Path,
    f: impl FnOnce(&mut Session) -> Result<R, String>,
) -> Result<R, String> {
    let mut guard = REMBG_SESSION.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        let (dll, model) = rembg_paths(app_data_dir);
        if !dll.is_file() || !model.is_file() {
            return Err("Background remover model is not installed yet".into());
        }
        let env = ort::init_from(&dll)
            .map_err(|e| format!("Failed to init ONNX Runtime: {}", e))?
            .build()
            .map_err(|e| format!("Failed to build ONNX environment: {}", e))?;
        let session = Session::builder(&env)
            .map_err(|e| format!("ONNX session builder error: {}", e))?
            .commit_from_file(&model)
            .map_err(|e| format!("Failed to load silueta.onnx: {}", e))?;
        *guard = Some((env, session));
    }
    let (_, session) = guard.as_mut().unwrap();
    f(session)
}

pub fn remove_background_ai(
    app_data_dir: &Path,
    input: &Path,
    out_dir: &Path,
    bg_color: Option<[u8; 3]>,
    out_ext: &str,
) -> Result<PathBuf, String> {
    let img = load_image_oriented(input)?;
    let (ow, oh) = (img.width(), img.height());
    let model_in = 320usize;
    let resized = img
        .resize_exact(model_in as u32, model_in as u32, FilterType::Triangle)
        .to_rgb8();

    // NCHW tensor with ImageNet normalization.
    let mean = [0.485f32, 0.456f32, 0.406f32];
    let std = [0.229f32, 0.224f32, 0.225f32];
    let mut tensor = vec![0.0f32; 3 * model_in * model_in];
    let plane = model_in * model_in;
    for y in 0..model_in {
        for x in 0..model_in {
            let px = resized.get_pixel(x as u32, y as u32).0;
            let idx = y * model_in + x;
            tensor[idx] = (px[0] as f32 / 255.0 - mean[0]) / std[0];
            tensor[plane + idx] = (px[1] as f32 / 255.0 - mean[1]) / std[1];
            tensor[2 * plane + idx] = (px[2] as f32 / 255.0 - mean[2]) / std[2];
        }
    }

    let mask_img = with_rembg_session(app_data_dir, |session| {
        let input_tensor = TensorRef::from_array_view(([1usize, 3, model_in, model_in], tensor.as_slice()))
            .map_err(|e| format!("Tensor error: {}", e))?;
        let input_name = session.inputs()[0].name().to_string();
        let outputs = session
            .run(ort::inputs![input_name => input_tensor])
            .map_err(|e| format!("ONNX inference error: {}", e))?;
        let (_, mask_slice) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("Output tensor error: {}", e))?;
        if mask_slice.len() < plane {
            return Err("Unexpected mask output size".into());
        }

        let mut min_v = f32::INFINITY;
        let mut max_v = f32::NEG_INFINITY;
        for &v in &mask_slice[..plane] {
            min_v = min_v.min(v);
            max_v = max_v.max(v);
        }
        let span = (max_v - min_v).max(1e-6);
        let mut mask_img = image::GrayImage::new(model_in as u32, model_in as u32);
        for (i, &v) in mask_slice[..plane].iter().enumerate() {
            let norm = ((v - min_v) / span).clamp(0.0, 1.0);
            let x = (i % model_in) as u32;
            let y = (i / model_in) as u32;
            mask_img.put_pixel(x, y, image::Luma([(norm * 255.0).round() as u8]));
        }
        Ok(mask_img)
    })?;

    let full_mask = image::imageops::resize(&mask_img, ow, oh, FilterType::CatmullRom);
    let mut out_rgba: RgbaImage = img.to_rgba8();
    for (x, y, px) in out_rgba.enumerate_pixels_mut() {
        let raw_a = full_mask.get_pixel(x, y).0[0];
        let alpha = if raw_a <= 8 {
            0
        } else if raw_a >= 247 {
            255
        } else {
            (((raw_a - 8) as f32 / 239.0) * 255.0).round() as u8
        };
        let eff_a = ((px[3] as u16 * alpha as u16) / 255) as u8;
        if let Some(bg) = bg_color {
            let a = eff_a as f32 / 255.0;
            let inv = 1.0 - a;
            px[0] = (px[0] as f32 * a + bg[0] as f32 * inv).round().clamp(0.0, 255.0) as u8;
            px[1] = (px[1] as f32 * a + bg[1] as f32 * inv).round().clamp(0.0, 255.0) as u8;
            px[2] = (px[2] as f32 * a + bg[2] as f32 * inv).round().clamp(0.0, 255.0) as u8;
            px[3] = 255;
        } else {
            px[3] = eff_a;
        }
    }

    let final_ext = if bg_color.is_some() {
        match out_ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" => "jpg",
            "webp" => "webp",
            _ => "png",
        }
    } else {
        "png"
    };
    let out_path = image_output_path(out_dir, &source_stem(input), "nobg", final_ext);
    save_image_hq(&DynamicImage::ImageRgba8(out_rgba), &out_path, final_ext, 98)?;
    Ok(out_path)
}

fn luma_span(img: &DynamicImage) -> u8 {
    let rgb = img.to_rgb8();
    let total = (rgb.width() as usize) * (rgb.height() as usize);
    if total == 0 {
        return 0;
    }
    let step = (total / 4096).max(1);
    let raw = rgb.as_raw();
    let mut min_v = 255u8;
    let mut max_v = 0u8;
    let mut idx = 0usize;
    while idx < total {
        let base = idx * 3;
        let luma = ((raw[base] as u16 * 77 + raw[base + 1] as u16 * 150 + raw[base + 2] as u16 * 29)
            >> 8) as u8;
        min_v = min_v.min(luma);
        max_v = max_v.max(luma);
        idx += step;
    }
    max_v.saturating_sub(min_v)
}

pub fn upscale_image_ai(
    app_data_dir: &Path,
    input: &Path,
    out_dir: &Path,
    scale: u8,
    anime: bool,
    out_ext: &str,
) -> Result<PathBuf, String> {
    let (exe, _) = upscale_paths(app_data_dir);
    if !exe.is_file() {
        return Err("Real-ESRGAN AI is not installed yet".into());
    }
    let src_img = load_image_oriented(input)?;
    let (orig_w, orig_h) = (src_img.width(), src_img.height());
    if orig_w.max(orig_h) > 4096 {
        return Err("Image exceeds 4096 px; resize below 4096 px before AI upscaling.".into());
    }
    let src_rgba = src_img.to_rgba8();
    let has_alpha = src_rgba.pixels().any(|p| p[3] < 255);
    let src_span = luma_span(&src_img);

    let tmp_in = std::env::temp_dir().join(format!("hustfy-up-in-{}.png", Uuid::new_v4()));
    let tmp_out = std::env::temp_dir().join(format!("hustfy-up-out-{}.png", Uuid::new_v4()));
    if has_alpha {
        save_image_format(&src_img, &tmp_in, "png", 100)?;
    } else {
        let rgb = src_img.to_rgb8();
        let mut png_bytes = Vec::new();
        let enc = PngEncoder::new_with_quality(
            &mut png_bytes,
            CompressionType::Best,
            PngFilter::Adaptive,
        );
        enc.write_image(rgb.as_raw(), orig_w, orig_h, ExtendedColorType::Rgb8)
            .map_err(|e| format!("Failed to prepare RGB PNG for Real-ESRGAN: {}", e))?;
        fs::write(&tmp_in, png_bytes).map_err(|e| e.to_string())?;
    }

    let model_name = if anime {
        "realesrgan-x4plus-anime"
    } else {
        "realesrgan-x4plus"
    };
    let mut cmd = std::process::Command::new(&exe);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["-i"])
        .arg(&tmp_in)
        .args(["-o"])
        .arg(&tmp_out)
        .args(["-n", model_name, "-s", "4", "-f", "png"])
        .current_dir(exe.parent().unwrap_or_else(|| Path::new(".")))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let output = crate::state::run_command_with_timeout(
        &mut cmd,
        Duration::from_secs(300),
        "Real-ESRGAN",
    );
    let _ = fs::remove_file(&tmp_in);
    let out = output?;
    if !out.status.success() || !tmp_out.is_file() {
        let _ = fs::remove_file(&tmp_out);
        let tail = String::from_utf8_lossy(&out.stderr);
        return Err(format!("Real-ESRGAN failed: {}", tail.lines().last().unwrap_or("unknown error")));
    }

    let mut upscaled = image::open(&tmp_out).map_err(|e| format!("Upscaled output error: {}", e))?;
    let _ = fs::remove_file(&tmp_out);
    if upscaled.width() != orig_w * 4 || upscaled.height() != orig_h * 4 {
        return Err(format!(
            "Real-ESRGAN returned unexpected size {}×{} (expected {}×{})",
            upscaled.width(),
            upscaled.height(),
            orig_w * 4,
            orig_h * 4
        ));
    }
    if src_span > 16 && luma_span(&upscaled) < 4 {
        return Err(
            "Real-ESRGAN produced a blank image (Vulkan GPU driver issue); try updating GPU drivers."
                .into(),
        );
    }
    if has_alpha {
        let mut up_rgba = upscaled.to_rgba8();
        if !up_rgba.pixels().any(|p| p[3] < 255) {
            let src_alpha = image::GrayImage::from_fn(orig_w, orig_h, |x, y| {
                image::Luma([src_rgba.get_pixel(x, y).0[3]])
            });
            let up_alpha = image::imageops::resize(
                &src_alpha,
                orig_w * 4,
                orig_h * 4,
                FilterType::CatmullRom,
            );
            for (x, y, px) in up_rgba.enumerate_pixels_mut() {
                px[3] = up_alpha.get_pixel(x, y).0[0];
            }
            upscaled = DynamicImage::ImageRgba8(up_rgba);
        }
    }
    if scale == 2 {
        upscaled = upscaled.resize_exact(orig_w * 2, orig_h * 2, FilterType::Lanczos3);
    }
    let suffix = if scale == 2 { "2x" } else { "4x" };
    let out_path = image_output_path(out_dir, &source_stem(input), suffix, out_ext);
    save_image_hq(&upscaled, &out_path, out_ext, 98)?;
    Ok(out_path)
}
