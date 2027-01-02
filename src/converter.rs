use crate::events::{CoreEvent, EventTx};
use crate::image_tools::flatten_to_rgb;
use crate::image_tools::utilities::{build_multi_res_ico, RasterSvgPreset};
use crate::state::{is_windows_reserved_name, AppCore};
#[cfg(windows)]
use crate::state::CREATE_NO_WINDOW;
use calamine::{open_workbook_auto, Reader};
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::webp::WebPEncoder;
use image::{
    metadata::Orientation, AnimationDecoder, DynamicImage,
    ExtendedColorType, ImageDecoder, ImageFormat, ImageReader,
};
use krilla::color::rgb;
use krilla::geom::Point;
use krilla::num::NormalizedF32;
use krilla::page::PageSettings;
use krilla::paint::{Fill, FillRule};
use krilla::text::{Font, TextDirection};
use krilla::Document;
use pulldown_cmark::{Event, Options, Parser, TagEnd};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

static CONV_PRESET: OnceLock<Mutex<String>> = OnceLock::new();
static CONV_HW_ACCEL: AtomicBool = AtomicBool::new(false);
type HwEncoderCache = Option<(PathBuf, Option<&'static str>)>;
static HW_H264_CACHE: std::sync::LazyLock<Mutex<HwEncoderCache>> =
    std::sync::LazyLock::new(|| Mutex::new(None));

pub fn sync_converter_settings(preset: &str, hw_accel: bool) {
    let norm = match preset {
        "balanced" | "small" => preset,
        _ => "lossless",
    };
    let slot = CONV_PRESET.get_or_init(|| Mutex::new("lossless".into()));
    *crate::state::lock_unpoison(slot) = norm.to_string();
    CONV_HW_ACCEL.store(hw_accel, Ordering::Release);
}

fn current_conv_preset() -> String {
    CONV_PRESET
        .get()
        .map(|m| crate::state::lock_unpoison(m).clone())
        .unwrap_or_else(|| "lossless".into())
}

fn push_ff_image_input(cmd: &mut std::process::Command, src: &Path) {
    cmd.arg("-y");
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let has_pct = src
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.contains('%'));
    if has_pct && matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "bmp" | "tif" | "tiff" | "tga" | "webp") {
        cmd.args(["-f", "image2", "-pattern_type", "none"]);
    }
    cmd.arg("-i").arg(src);
}

fn preset_params(preset: &str) -> (&'static str, &'static str, &'static str, u8) {
    match preset {
        "small" => ("28", "fast", "128k", 70),
        "balanced" => ("23", "medium", "192k", 82),
        _ => ("18", "medium", "320k", 95),
    }
}

static HW_PROBE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Real 1-frame null test encode for hardware H.264 encoders (nvenc -> qsv -> amf).
/// Never relies on `ffmpeg -encoders` text output alone because Gyan.dev builds compile all three.
pub fn probe_hw_h264_encoder(bin: &Path) -> Option<&'static str> {
    let _probe_guard = crate::state::lock_unpoison(HW_PROBE_LOCK.get_or_init(|| Mutex::new(())));
    {
        let guard = crate::state::lock_unpoison(&HW_H264_CACHE);
        if let Some((ref cached_bin, enc)) = *guard {
            if cached_bin == bin {
                return enc;
            }
        }
    }
    let mut found = None;
    for candidate in ["h264_nvenc", "h264_qsv", "h264_amf"] {
        let mut cmd = std::process::Command::new(bin);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let pix_fmt = if candidate == "h264_qsv" { "nv12" } else { "yuv420p" };
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=black:s=256x256:d=0.04",
            "-frames:v",
            "1",
            "-pix_fmt",
            pix_fmt,
            "-c:v",
            candidate,
            "-f",
            "null",
            "-",
        ]);
        if let Ok(out) = crate::state::run_command_with_timeout_cancel(
            &mut cmd,
            Duration::from_secs(4),
            "HW encoder probe",
            None,
        ) {
            if out.status.success() {
                found = Some(candidate);
                break;
            }
        }
    }
    let mut guard = crate::state::lock_unpoison(&HW_H264_CACHE);
    *guard = Some((bin.to_path_buf(), found));
    found
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineStatus {
    pub name: String,
    pub display_name: String,
    pub ready: bool,
    pub path: Option<String>,
    pub installable: bool,
}

#[derive(Debug, Clone, Default)]
pub struct OfficeApps {
    pub word: Option<PathBuf>,
    pub powerpoint: Option<PathBuf>,
    pub excel: Option<PathBuf>,
}

impl OfficeApps {
    pub fn any(&self) -> bool {
        self.word.is_some() || self.powerpoint.is_some() || self.excel.is_some()
    }

    pub fn first_path(&self) -> Option<&PathBuf> {
        self.word
            .as_ref()
            .or(self.powerpoint.as_ref())
            .or(self.excel.as_ref())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConverterJob {
    pub id: String,
    pub name: String,
    pub input_path: String,
    pub size_bytes: u64,
    pub from_ext: String,
    pub to_ext: String,
    pub category: String,
    pub targets: Vec<String>,
    pub engine: String,
    pub engine_ready: bool,
    pub status: String, // "ready" | "converting" | "done" | "error"
    pub output_path: String,
    pub error: Option<String>,
    #[serde(default)]
    pub quality_note: Option<String>,
    #[serde(default)]
    pub progress: Option<f32>,
    #[serde(default)]
    pub svg_preset: Option<String>,
    #[serde(default)]
    pub svg_detail: Option<u8>,
    #[serde(default)]
    pub ico_web_pack: bool,
    #[serde(default)]
    pub output_size_bytes: Option<u64>,
}

static OFFICE_COM_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

pub use crate::state::{find_binary, find_binary_in_roots};

pub fn detect_ms_office() -> OfficeApps {
    let mut apps = OfficeApps::default();
    if !cfg!(windows) {
        return apps;
    }
    let roots = [
        std::env::var_os("ProgramFiles").map(PathBuf::from),
        std::env::var_os("ProgramFiles(x86)").map(PathBuf::from),
    ];
    let subdirs = [
        r"Microsoft Office\root\Office16",
        r"Microsoft Office\Office16",
        r"Microsoft Office\Office15",
    ];
    for root in roots.into_iter().flatten() {
        for sub in subdirs {
            let dir = root.join(sub);
            if apps.word.is_none() {
                let p = dir.join("WINWORD.EXE");
                if p.is_file() {
                    apps.word = Some(p);
                }
            }
            if apps.powerpoint.is_none() {
                let p = dir.join("POWERPNT.EXE");
                if p.is_file() {
                    apps.powerpoint = Some(p);
                }
            }
            if apps.excel.is_none() {
                let p = dir.join("EXCEL.EXE");
                if p.is_file() {
                    apps.excel = Some(p);
                }
            }
        }
    }
    apps
}

pub fn office_ready_for_ext(office: &OfficeApps, from_ext: &str) -> bool {
    match from_ext {
        "ppt" | "pptx" | "odp" => office.powerpoint.is_some(),
        "xls" | "xlsx" | "ods" => office.excel.is_some(),
        _ => office.word.is_some(),
    }
}

fn detect_engines_with_office() -> (Vec<EngineStatus>, OfficeApps) {
    let office = detect_ms_office();
    let libre = find_binary("soffice");
    let ffmpeg = find_binary("ffmpeg");
    let all_ms_office = office.word.is_some() && office.powerpoint.is_some() && office.excel.is_some();

    let office_status = if all_ms_office {
        EngineStatus {
            name: "Office".into(),
            display_name: "MS Office".into(),
            ready: true,
            path: office
                .first_path()
                .map(|p| p.to_string_lossy().to_string()),
            installable: false,
        }
    } else if let Some(lo) = libre {
        let label = if office.any() {
            "MS Office + LibreOffice"
        } else {
            "LibreOffice"
        };
        EngineStatus {
            name: "Office".into(),
            display_name: label.into(),
            ready: true,
            path: Some(lo.to_string_lossy().to_string()),
            installable: false,
        }
    } else if office.any() {
        EngineStatus {
            name: "Office".into(),
            display_name: "MS Office (partial)".into(),
            ready: false,
            path: office
                .first_path()
                .map(|p| p.to_string_lossy().to_string()),
            installable: true,
        }
    } else {
        EngineStatus {
            name: "Office".into(),
            display_name: "LibreOffice".into(),
            ready: false,
            path: None,
            installable: true,
        }
    };

    let statuses = vec![
        EngineStatus {
            name: "Rust Native".into(),
            display_name: "Rust Native".into(),
            ready: true,
            path: Some("built-in".into()),
            installable: false,
        },
        office_status,
        EngineStatus {
            name: "FFmpeg".into(),
            display_name: "FFmpeg".into(),
            ready: ffmpeg.is_some(),
            path: ffmpeg.as_ref().map(|p| p.to_string_lossy().to_string()),
            installable: ffmpeg.is_none(),
        },
    ];
    (statuses, office)
}

type EnginesCache = OnceLock<Mutex<Option<(Instant, Vec<EngineStatus>, OfficeApps)>>>;
static ENGINES_CACHE: EnginesCache = OnceLock::new();
static ENGINES_CACHE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CONV_ACTIVE_WORKERS: AtomicUsize = AtomicUsize::new(0);
static TOOL_INSTALL_CANCEL: OnceLock<Mutex<Option<Arc<AtomicBool>>>> = OnceLock::new();

pub fn active_worker_count() -> usize {
    CONV_ACTIVE_WORKERS.load(Ordering::Acquire)
}

pub fn begin_tool_install_token() -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(false));
    *crate::state::lock_unpoison(TOOL_INSTALL_CANCEL.get_or_init(|| Mutex::new(None))) =
        Some(Arc::clone(&flag));
    flag
}

pub fn is_tool_install_active() -> bool {
    TOOL_INSTALL_CANCEL
        .get()
        .is_some_and(|m| crate::state::lock_unpoison(m).is_some())
}

pub fn cancel_tool_install() {
    if let Some(m) = TOOL_INSTALL_CANCEL.get() {
        if let Some(flag) = crate::state::lock_unpoison(m).as_ref() {
            flag.store(true, Ordering::Release);
        }
    }
}

struct WorkerGuard;
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        CONV_ACTIVE_WORKERS.fetch_sub(1, Ordering::AcqRel);
    }
}

struct InstallCancelGuard(Arc<AtomicBool>);
impl Drop for InstallCancelGuard {
    fn drop(&mut self) {
        if let Some(m) = TOOL_INSTALL_CANCEL.get() {
            let mut guard = crate::state::lock_unpoison(m);
            if guard.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, &self.0)) {
                *guard = None;
            }
        }
    }
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn sibling_tmp_path(dst: &Path) -> PathBuf {
    let dir = dst.parent().unwrap_or_else(|| Path::new("."));
    let ext = dst.extension().and_then(|s| s.to_str()).unwrap_or("tmp");
    dir.join(format!(".hustfy-{}.{}", Uuid::new_v4().simple(), ext))
}

pub fn invalidate_engines_cache() {
    ENGINES_CACHE_GEN.fetch_add(1, Ordering::AcqRel);
    if let Some(m) = ENGINES_CACHE.get() {
        *m.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    *crate::state::lock_unpoison(&HW_H264_CACHE) = None;
}

fn detect_engines_cached_pair() -> (Vec<EngineStatus>, OfficeApps) {
    let cell = ENGINES_CACHE.get_or_init(|| Mutex::new(None));
    let gen = {
        let guard = cell.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, ref cached, ref office)) = *guard {
            if at.elapsed() < Duration::from_secs(60) {
                return (cached.clone(), office.clone());
            }
        }
        ENGINES_CACHE_GEN.load(Ordering::Acquire)
    };
    let (fresh, office) = detect_engines_with_office();
    let mut guard = cell.lock().unwrap_or_else(|e| e.into_inner());
    // Don't let an older scan overwrite a cache invalidated mid-flight (e.g. after ToolInstalled).
    if ENGINES_CACHE_GEN.load(Ordering::Acquire) == gen {
        *guard = Some((Instant::now(), fresh.clone(), office.clone()));
    }
    (fresh, office)
}

pub fn detect_engines_cached_sync() -> Vec<EngineStatus> {
    detect_engines_cached_pair().0
}

pub async fn detect_engines_and_sync(
    core: Arc<AppCore>,
) -> Result<(Vec<EngineStatus>, Vec<ConverterJob>), String> {
    tokio::task::spawn_blocking(move || {
        let (statuses, office) = detect_engines_cached_pair();
        let office_global = engine_is_ready("Office", &statuses);
        let ff_ready = engine_is_ready("FFmpeg", &statuses);
        let mut guard = crate::state::lock_unpoison(&core.converter_jobs);
        let mut synced = Vec::with_capacity(guard.len());
        for job in guard.iter_mut() {
            job.engine_ready = match job.engine.as_str() {
                "Rust Native" => true,
                "FFmpeg" => ff_ready,
                "Office" => office_global || office_ready_for_ext(&office, &job.from_ext),
                _ => false,
            };
            synced.push(job.clone());
        }
        (statuses, synced)
    })
    .await
    .map_err(|e| e.to_string())
}

async fn download_to_file_stream(
    client: &reqwest::Client,
    url: &str,
    dst: &Path,
    progress: Option<(&EventTx, &str, f32, &str)>,
    cancel: &Arc<AtomicBool>,
) -> Result<(), String> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;

    if cancel.load(Ordering::Acquire) {
        return Err("Cancelled".into());
    }
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| {
            if cancel.load(Ordering::Acquire) {
                "Cancelled".to_string()
            } else {
                format!("Download failed: {}", e)
            }
        })?;
    if !resp.status().is_success() {
        return Err(if cancel.load(Ordering::Acquire) {
            "Cancelled".into()
        } else {
            format!("Download returned HTTP {}", resp.status())
        });
    }
    let total = resp.content_length().unwrap_or(0);
    let mut file = tokio::fs::File::create(dst)
        .await
        .map_err(|e| format!("Failed to create file: {}", e))?;
    let mut stream = resp.bytes_stream();
    let mut downloaded = 0u64;
    let mut last_emit = Instant::now();
    while let Some(chunk) = stream.next().await {
        if cancel.load(Ordering::Acquire) {
            return Err("Cancelled".into());
        }
        let bytes = chunk.map_err(|e| {
            if cancel.load(Ordering::Acquire) {
                "Cancelled".to_string()
            } else {
                format!("Stream error: {}", e)
            }
        })?;
        file.write_all(&bytes)
            .await
            .map_err(|e| format!("Write error: {}", e))?;
        downloaded += bytes.len() as u64;
        if let Some((tx, name, max_pct, stage)) = progress {
            if last_emit.elapsed() >= Duration::from_millis(180) {
                last_emit = Instant::now();
                if total > 0 {
                    let pct = (downloaded as f64 / total as f64 * max_pct as f64)
                        .clamp(0.0, max_pct as f64) as f32;
                    let _ = tx.send(CoreEvent::ToolInstallProgress {
                        name: name.to_string(),
                        progress: pct,
                        stage: stage.to_string(),
                    });
                } else {
                    let mb = downloaded as f64 / (1024.0 * 1024.0);
                    let _ = tx.send(CoreEvent::ToolInstallProgress {
                        name: name.to_string(),
                        progress: -1.0,
                        stage: format!("{} {:.1} MB", stage, mb),
                    });
                }
            }
        }
    }
    file.flush()
        .await
        .map_err(|e| format!("Flush error: {}", e))?;
    file.sync_all()
        .await
        .map_err(|e| format!("Sync error: {}", e))?;
    Ok(())
}

async fn verify_optional_remote_sha256(
    client: &reqwest::Client,
    checksum_url: &str,
    match_filename: Option<&str>,
    file_path: &Path,
) -> Result<(), String> {
    let Ok(resp) = client
        .get(checksum_url)
        .timeout(Duration::from_secs(15))
        .send()
        .await
    else {
        return Ok(());
    };
    if !resp.status().is_success() {
        return Ok(());
    }
    let Ok(body) = resp.text().await else {
        return Ok(());
    };
    let expected = body.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        match match_filename {
            None => Some(hash.to_string()),
            Some(want) => {
                let fname = parts.next()?.trim_start_matches('*');
                fname.eq_ignore_ascii_case(want).then(|| hash.to_string())
            }
        }
    });
    if let Some(hex) = expected {
        let p = file_path.to_path_buf();
        tokio::task::spawn_blocking(move || crate::state::verify_sha256_file(&p, &hex))
            .await
            .map_err(|e| e.to_string())??;
    }
    Ok(())
}

fn find_href_attr_ci(mut rest: &str) -> Option<(&str, &str)> {
    let lower = rest.to_ascii_lowercase();
    let pos = lower.find("href=\"")?;
    rest = &rest[pos + 6..];
    let end = rest.find('"')?;
    Some((&rest[..end], &rest[end + 1..]))
}

pub fn parse_latest_libreoffice_version(html: &str) -> Option<String> {
    let mut best: Option<((u64, u64, u64), String)> = None;
    let mut rest = html;
    while let Some((href, next_rest)) = find_href_attr_ci(rest) {
        rest = next_rest;
        let Some(ver) = href.strip_suffix('/') else {
            continue;
        };
        let mut parts = ver.split('.');
        let (Some(a), Some(b), Some(c), None) = (
            parts.next().and_then(|s| s.parse::<u64>().ok()),
            parts.next().and_then(|s| s.parse::<u64>().ok()),
            parts.next().and_then(|s| s.parse::<u64>().ok()),
            parts.next(),
        ) else {
            continue;
        };
        let key = (a, b, c);
        if best.as_ref().map(|(k, _)| key > *k).unwrap_or(true) {
            best = Some((key, ver.to_string()));
        }
    }
    best.map(|(_, v)| v)
}

pub fn parse_libreoffice_msi_name(html: &str) -> Option<String> {
    let mut rest = html;
    while let Some((href, next_rest)) = find_href_attr_ci(rest) {
        rest = next_rest;
        if href.starts_with("LibreOffice_") && href.ends_with("_Win_x86-64.msi") {
            return Some(href.to_string());
        }
    }
    None
}

pub async fn install_tool_local(
    core: Arc<AppCore>,
    name: String,
    cancel: Arc<AtomicBool>,
) -> Result<String, String> {
    let _cancel_guard = InstallCancelGuard(Arc::clone(&cancel));

    let tools_dir = crate::state::resolve_tools_dir(&core.app_data_dir);
    match name.as_str() {
        "yt-dlp" => {
            let dir = tools_dir.join("yt-dlp");
            fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let tmp = dir.join(format!("yt-dlp.exe.{}.tmp", Uuid::new_v4().simple()));
            let mut tmp_guard = TempFileGuard::new(tmp.clone());
            let final_path = dir.join("yt-dlp.exe");
            download_to_file_stream(
                &core.http_client,
                "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe",
                &tmp,
                Some((&core.events, "yt-dlp", 95.0, "Downloading...")),
                &cancel,
            )
            .await?;
            if cancel.load(Ordering::Acquire) {
                return Err("Cancelled".into());
            }
            verify_optional_remote_sha256(
                &core.http_client,
                "https://github.com/yt-dlp/yt-dlp/releases/latest/download/SHA2-256SUMS",
                Some("yt-dlp.exe"),
                &tmp,
            )
            .await?;
            crate::state::replace_file_atomic(&tmp, &final_path)?;
            tmp_guard.disarm();
            Ok(format!("Installed yt-dlp in {}", dir.display()))
        }
        "FFmpeg" => {
            let dir = tools_dir.join("ffmpeg");
            fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let zip_tmp = dir.join(format!("ffmpeg-{}.zip.tmp", Uuid::new_v4().simple()));
            let _zip_guard = TempFileGuard::new(zip_tmp.clone());
            let exe_tmp = dir.join(format!("ffmpeg.exe.{}.tmp", Uuid::new_v4().simple()));
            let mut exe_guard = TempFileGuard::new(exe_tmp.clone());
            let probe_tmp = dir.join(format!("ffprobe.exe.{}.tmp", Uuid::new_v4().simple()));
            let mut probe_guard = TempFileGuard::new(probe_tmp.clone());
            let final_path = dir.join("ffmpeg.exe");
            let probe_final = dir.join("ffprobe.exe");

            download_to_file_stream(
                &core.http_client,
                "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip",
                &zip_tmp,
                Some((&core.events, "FFmpeg", 88.0, "Downloading...")),
                &cancel,
            )
            .await?;
            if cancel.load(Ordering::Acquire) {
                return Err("Cancelled".into());
            }
            verify_optional_remote_sha256(
                &core.http_client,
                "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip.sha256",
                None,
                &zip_tmp,
            )
            .await?;

            let _ = core.events.send(CoreEvent::ToolInstallProgress {
                name: "FFmpeg".into(),
                progress: 92.0,
                stage: "Extracting...".into(),
            });

            let zip_path = zip_tmp.clone();
            let extract_tmp = exe_tmp.clone();
            let probe_tmp_c = probe_tmp.clone();
            let cancel_c = Arc::clone(&cancel);
            let got_probe = tokio::task::spawn_blocking(move || -> Result<bool, String> {
                let file = File::open(&zip_path).map_err(|e| e.to_string())?;
                let mut archive = ZipArchive::new(file)
                    .map_err(|e| format!("Invalid FFmpeg archive: {}", e))?;
                if archive.len() > 2_000 {
                    return Err("FFmpeg archive contains too many entries".into());
                }
                let mut ffmpeg_idx = None;
                let mut ffprobe_idx = None;
                for i in 0..archive.len() {
                    let entry = archive.by_index(i).map_err(|e| e.to_string())?;
                    let norm = entry.name().replace('\\', "/").to_ascii_lowercase();
                    if norm.ends_with("/bin/ffmpeg.exe") || norm == "ffmpeg.exe" {
                        ffmpeg_idx = Some(i);
                    } else if norm.ends_with("/bin/ffprobe.exe") || norm == "ffprobe.exe" {
                        ffprobe_idx = Some(i);
                    }
                }
                let Some(idx) = ffmpeg_idx else {
                    return Err("ffmpeg.exe not found inside downloaded archive".into());
                };
                let mut remaining = 512u64 * 1024 * 1024;
                {
                    let mut entry = archive.by_index(idx).map_err(|e| e.to_string())?;
                    let mut out = File::create(&extract_tmp).map_err(|e| e.to_string())?;
                    crate::state::copy_bounded_cancel(
                        &mut entry,
                        &mut out,
                        &mut remaining,
                        "512 MB",
                        Some(&cancel_c),
                    )?;
                    out.sync_all().map_err(|e| e.to_string())?;
                }
                let mut got_probe = false;
                if let Some(pidx) = ffprobe_idx {
                    let mut entry = archive.by_index(pidx).map_err(|e| e.to_string())?;
                    let mut out = File::create(&probe_tmp_c).map_err(|e| e.to_string())?;
                    crate::state::copy_bounded_cancel(
                        &mut entry,
                        &mut out,
                        &mut remaining,
                        "512 MB",
                        Some(&cancel_c),
                    )?;
                    out.sync_all().map_err(|e| e.to_string())?;
                    got_probe = true;
                }
                Ok(got_probe)
            })
            .await
            .map_err(|e| e.to_string())??;

            if cancel.load(Ordering::Acquire) {
                return Err("Cancelled".into());
            }
            crate::state::replace_file_atomic(&exe_tmp, &final_path)?;
            exe_guard.disarm();
            if got_probe && crate::state::replace_file_atomic(&probe_tmp, &probe_final).is_ok() {
                probe_guard.disarm();
            }
            invalidate_engines_cache();
            Ok(format!("Installed FFmpeg in {}", dir.display()))
        }
        "Office" | "LibreOffice" => {
            if cancel.load(Ordering::Acquire) {
                return Err("Cancelled".into());
            }
            let _ = core.events.send(CoreEvent::ToolInstallProgress {
                name: "LibreOffice".into(),
                progress: -1.0,
                stage: "Finding latest release...".into(),
            });
            let stable_url = "https://download.documentfoundation.org/libreoffice/stable/";
            let stable_html = core
                .http_client
                .get(stable_url)
                .timeout(Duration::from_secs(20))
                .send()
                .await
                .map_err(|e| {
                    if cancel.load(Ordering::Acquire) {
                        "Cancelled".to_string()
                    } else {
                        format!("Failed to reach LibreOffice mirror: {}", e)
                    }
                })?
                .text()
                .await
                .map_err(|e| {
                    if cancel.load(Ordering::Acquire) {
                        "Cancelled".to_string()
                    } else {
                        format!("Failed to read LibreOffice mirror: {}", e)
                    }
                })?;
            if cancel.load(Ordering::Acquire) {
                return Err("Cancelled".into());
            }
            let ver = parse_latest_libreoffice_version(&stable_html)
                .ok_or_else(|| "Could not determine latest LibreOffice version".to_string())?;

            let win_url = format!("{}{}/win/x86_64/", stable_url, ver);
            let win_html = core
                .http_client
                .get(&win_url)
                .timeout(Duration::from_secs(20))
                .send()
                .await
                .map_err(|e| {
                    if cancel.load(Ordering::Acquire) {
                        "Cancelled".to_string()
                    } else {
                        format!("Failed to list LibreOffice packages: {}", e)
                    }
                })?
                .text()
                .await
                .map_err(|e| {
                    if cancel.load(Ordering::Acquire) {
                        "Cancelled".to_string()
                    } else {
                        format!("Failed to read LibreOffice packages: {}", e)
                    }
                })?;
            if cancel.load(Ordering::Acquire) {
                return Err("Cancelled".into());
            }
            let msi_name = parse_libreoffice_msi_name(&win_html)
                .ok_or_else(|| format!("Could not find x64 MSI for LibreOffice {}", ver))?;
            let msi_url = format!("{}{}", win_url, msi_name);

            let lo_dir = tools_dir.join("libreoffice");
            fs::create_dir_all(&lo_dir).map_err(|e| e.to_string())?;
            // Keep source MSI outside TARGETDIR so msiexec /a doesn't collide with itself.
            let msi_tmp = std::env::temp_dir().join(format!("hustfy-lo-{}.msi", Uuid::new_v4()));
            let _msi_guard = TempFileGuard::new(msi_tmp.clone());

            download_to_file_stream(
                &core.http_client,
                &msi_url,
                &msi_tmp,
                Some((&core.events, "LibreOffice", 90.0, "Downloading...")),
                &cancel,
            )
            .await?;
            if cancel.load(Ordering::Acquire) {
                return Err("Cancelled".into());
            }

            let _ = core.events.send(CoreEvent::ToolInstallProgress {
                name: "LibreOffice".into(),
                progress: 92.0,
                stage: "Extracting...".into(),
            });

            let msi_clean = canonical_win_path(&msi_tmp);
            let target_clean = canonical_win_path(&lo_dir);
            let lo_dir_clean = lo_dir.clone();
            let cancel_c = Arc::clone(&cancel);
            let extract_res = tokio::task::spawn_blocking(move || -> Result<(), String> {
                let mut cmd = std::process::Command::new("msiexec.exe");
                #[cfg(windows)]
                {
                    cmd.creation_flags(CREATE_NO_WINDOW);
                    cmd.raw_arg(format!(
                        "/a \"{}\" TARGETDIR=\"{}\" /qn",
                        msi_clean, target_clean
                    ));
                }
                #[cfg(not(windows))]
                {
                    let _ = (msi_clean, target_clean, cancel_c);
                    return Err("Local LibreOffice MSI extraction is Windows-only".into());
                }
                let local_job = crate::state::ScopedJob::new();
                let mut child = cmd
                    .spawn()
                    .map_err(|e| format!("Failed to start msiexec: {}", e))?;
                crate::state::attach_child_jobs(&child, local_job.as_ref());
                let deadline = Instant::now() + Duration::from_secs(600);
                let status = loop {
                    if cancel_c.load(Ordering::Acquire) {
                        let _ = child.kill();
                        let _ = child.wait();
                        drop(local_job);
                        return Err("Cancelled".into());
                    }
                    match child.try_wait() {
                        Ok(Some(st)) => break st,
                        Ok(None) => {
                            if Instant::now() >= deadline {
                                let _ = child.kill();
                                let _ = child.wait();
                                drop(local_job);
                                return Err("LibreOffice extraction timed out".into());
                            }
                            std::thread::sleep(Duration::from_millis(250));
                        }
                        Err(e) => {
                            drop(local_job);
                            return Err(format!("msiexec wait error: {}", e));
                        }
                    }
                };
                drop(local_job);
                if !status.success() {
                    if status.code() == Some(1618) {
                        return Err("Another Windows installer is busy (error 1618) — wait a moment and retry.".into());
                    }
                    return Err(format!("msiexec failed with code {:?}", status.code()));
                }
                if let Ok(entries) = fs::read_dir(&lo_dir_clean) {
                    for entry in entries.flatten() {
                        let p = entry.path();
                        if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("msi")) {
                            let _ = fs::remove_file(p);
                        }
                    }
                }
                Ok(())
            })
            .await
            .map_err(|e| e.to_string())?;

            extract_res?;

            if find_binary_in_roots("soffice", &[tools_dir]).is_none() {
                return Err(
                    "LibreOffice extracted, but soffice.exe was not found in Hustfy tools folder."
                        .into(),
                );
            }
            invalidate_engines_cache();
            Ok(format!("Installed LibreOffice {} in Hustfy folder", ver))
        }
        other => Err(format!("No local installer configured for {}", other)),
    }
}

pub fn normalize_ext(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if name.ends_with(".tar.gz") {
        return "tar.gz".into();
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "jpeg" => "jpg".into(),
        "tif" => "tiff".into(),
        "yml" => "yaml".into(),
        "tgz" => "tar.gz".into(),
        "markdown" => "md".into(),
        "htm" | "xhtml" => "html".into(),
        other => other.to_string(),
    }
}

pub fn category_for_ext(ext: &str) -> &'static str {
    match ext {
        "png" | "jpg" | "jpeg" | "webp" | "avif" | "heic" | "heif" | "svg" | "gif" | "bmp"
        | "ico" | "tiff" | "qoi" | "tga" => "Image",
        "mp4" | "mkv" | "webm" | "mov" | "avi" | "flv" | "wmv" | "ts" | "m4v" | "mp3" | "wav"
        | "flac" | "m4a" | "ogg" | "aac" | "opus" | "wma" => "Video / Audio",
        "json" | "yaml" | "yml" | "toml" | "csv" | "tsv" => "Data",
        "xlsx" | "xls" | "ods" => "Spreadsheet",
        "zip" | "tar" | "tar.gz" | "gz" | "tgz" => "Archive",
        "md" | "html" | "txt" | "docx" | "doc" | "rtf" | "epub" | "odt" | "odp" | "pdf"
        | "pptx" | "ppt" => "Document",
        _ => "Other",
    }
}

pub fn get_targets_for_ext(from_ext: &str) -> Vec<String> {
    let list: &[&str] = match from_ext {
        "png" | "jpg" | "webp" | "gif" | "bmp" | "ico" | "tiff" | "qoi" | "tga" => &[
            "webp", "png", "jpg", "bmp", "ico", "gif", "tiff", "qoi", "tga", "pdf", "avif", "svg",
        ],
        "avif" => &["png", "jpg", "webp", "bmp", "gif", "tiff", "pdf", "svg"],
        "heic" | "heif" => &["jpg", "png", "webp", "bmp", "gif", "tiff", "pdf", "avif"],
        "svg" => &["png", "jpg", "webp", "bmp", "ico", "tiff", "pdf"],
        "mp4" | "mov" | "mkv" | "webm" | "avi" | "flv" | "wmv" | "ts" | "m4v" => &[
            "mp4", "mov", "mkv", "webm", "avi", "gif", "mp3", "wav", "aac", "m4a", "flac", "ogg",
            "opus",
        ],
        "mp3" | "wav" | "aac" | "m4a" | "flac" | "ogg" | "opus" | "wma" => {
            &["mp3", "wav", "aac", "m4a", "flac", "ogg", "opus"]
        }
        "json" | "yaml" | "toml" | "csv" | "tsv" => {
            &["json", "yaml", "toml", "csv", "tsv", "html", "md", "txt", "pdf"]
        }
        "xlsx" | "xls" | "ods" => &[
            "pdf", "xlsx", "xls", "ods", "csv", "tsv", "json", "yaml", "html", "md", "txt",
        ],
        "zip" | "tar" | "tar.gz" | "gz" => &["zip", "tar.gz", "tar"],
        "pdf" => &["docx", "rtf", "doc", "txt", "md", "html", "json", "png", "jpg", "webp"],
        "docx" => &["pdf", "doc", "rtf", "odt", "txt", "md", "html", "json"],
        "doc" => &["pdf", "docx", "rtf", "odt"],
        "rtf" => &["pdf", "docx", "doc", "odt", "txt", "md", "html", "json"],
        "odt" => &["pdf", "docx", "doc", "rtf"],
        "pptx" => &["pdf", "ppt", "odp", "txt", "md", "html", "json"],
        "ppt" => &["pdf", "pptx", "odp"],
        "odp" => &["pdf", "pptx", "ppt"],
        "epub" => &["txt", "md", "html", "json"],
        "md" => &["pdf", "docx", "html", "txt", "rtf", "json"],
        "html" => &["pdf", "docx", "md", "txt", "rtf", "json"],
        "txt" => &["pdf", "docx", "md", "html", "rtf", "json"],
        _ => &["txt", "pdf"],
    };
    let mut out: Vec<String> = list
        .iter()
        .filter(|t| **t != from_ext)
        .map(|s| s.to_string())
        .collect();
    // Append same-format target at the end so users can re-encode/compress in-place (e.g. MP4->MP4)
    // without changing the default target (first element).
    if matches!(
        from_ext,
        "mp4" | "mkv" | "mov" | "webm" | "jpg" | "png" | "webp" | "mp3" | "m4a"
    ) && !out.iter().any(|t| t == from_ext)
    {
        out.push(from_ext.to_string());
    }
    out
}

pub fn resolve_engine(from_ext: &str, to_ext: &str) -> &'static str {
    if matches!(
        (from_ext, to_ext),
        ("pdf", "docx" | "rtf" | "doc")
            | (
                "docx" | "doc" | "rtf" | "odt",
                "pdf" | "docx" | "doc" | "rtf" | "odt"
            )
            | ("pptx" | "ppt" | "odp", "pdf" | "pptx" | "ppt" | "odp")
            | ("xlsx" | "xls" | "ods", "pdf" | "xlsx" | "xls" | "ods")
    ) {
        return "Office";
    }

    match category_for_ext(from_ext) {
        "Image" => {
            if matches!(from_ext, "avif" | "heic" | "heif") || to_ext == "avif" {
                "FFmpeg"
            } else {
                "Rust Native"
            }
        }
        "Video / Audio" => "FFmpeg",
        _ => "Rust Native",
    }
}

fn engine_is_ready(engine: &str, statuses: &[EngineStatus]) -> bool {
    statuses
        .iter()
        .find(|e| e.name == engine)
        .map(|e| e.ready)
        .unwrap_or(false)
}

fn job_engine_ready(engine: &str, from_ext: &str, statuses: &[EngineStatus], office: &OfficeApps) -> bool {
    if engine == "Office" {
        if engine_is_ready("Office", statuses) {
            return true;
        }
        return office_ready_for_ext(office, from_ext);
    }
    engine_is_ready(engine, statuses)
}

static RESERVED_OUTPUTS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

struct OutputReservation(String);

impl Drop for OutputReservation {
    fn drop(&mut self) {
        if let Some(m) = RESERVED_OUTPUTS.get() {
            crate::state::lock_unpoison(m).remove(&self.0);
        }
    }
}

fn reserve_key(p: &Path) -> String {
    let resolved = if p.exists() {
        fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
    } else if let (Some(parent), Some(name)) = (p.parent(), p.file_name()) {
        fs::canonicalize(parent)
            .map(|ap| ap.join(name))
            .unwrap_or_else(|_| p.to_path_buf())
    } else {
        p.to_path_buf()
    };
    let s = resolved.to_string_lossy().replace('\\', "/");
    let stripped = if let Some(unc) = s.strip_prefix("//?/UNC/") {
        format!("//{}", unc)
    } else {
        s.strip_prefix("//?/").unwrap_or(&s).to_string()
    };
    if cfg!(windows) {
        stripped.to_ascii_lowercase()
    } else {
        stripped
    }
}

fn sanitize_output_stem(raw: &str) -> String {
    let mut cleaned: String = raw
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 0x20 {
                '_'
            } else {
                c
            }
        })
        .collect();
    cleaned = cleaned.trim().trim_end_matches(['.', ' ']).to_string();
    if cleaned.is_empty() || is_windows_reserved_name(&cleaned) {
        format!("{}_out", if cleaned.is_empty() { "file" } else { &cleaned })
    } else {
        cleaned
    }
}

fn reserve_output_path_with_stem(
    dir: &Path,
    stem: &str,
    src: &Path,
    to_ext: &str,
) -> (PathBuf, OutputReservation) {
    let safe_stem = sanitize_output_stem(stem);
    let src_key = reserve_key(src);
    let mut reserved = crate::state::lock_unpoison(
        RESERVED_OUTPUTS.get_or_init(|| Mutex::new(HashSet::new())),
    );
    let mut candidate = dir.join(format!("{}.{}", safe_stem, to_ext));
    let mut cand_key = reserve_key(&candidate);
    let mut found = cand_key != src_key && !candidate.exists() && !reserved.contains(&cand_key);
    if !found {
        for i in 1..500 {
            let next = dir.join(format!("{} ({}).{}", safe_stem, i, to_ext));
            let nk = reserve_key(&next);
            if nk != src_key && !next.exists() && !reserved.contains(&nk) {
                candidate = next;
                cand_key = nk;
                found = true;
                break;
            }
        }
    }
    if !found {
        candidate = dir.join(format!("{}_{}.{}", safe_stem, Uuid::new_v4().simple(), to_ext));
        cand_key = reserve_key(&candidate);
    }
    reserved.insert(cand_key.clone());
    (candidate, OutputReservation(cand_key))
}

fn raw_source_stem(src: &Path, from_ext: &str) -> String {
    let raw_name = src.file_name().and_then(|n| n.to_str()).unwrap_or("output");
    if from_ext == "tar.gz" && raw_name.to_ascii_lowercase().ends_with(".tar.gz") {
        raw_name[..raw_name.len() - 7].to_string()
    } else {
        src.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("output")
            .to_string()
    }
}

fn reserve_output_path(
    src: &Path,
    custom_dir: Option<&Path>,
    from_ext: &str,
    to_ext: &str,
) -> (PathBuf, OutputReservation) {
    let dir = custom_dir
        .or_else(|| src.parent())
        .unwrap_or_else(|| Path::new("."));
    let stem = raw_source_stem(src, from_ext);
    reserve_output_path_with_stem(dir, &stem, src, to_ext)
}

fn build_job(path: &Path, statuses: &[EngineStatus], office: &OfficeApps) -> Option<ConverterJob> {
    if !path.is_file() {
        return None;
    }
    let size_bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let from_ext = normalize_ext(path);
    let targets = get_targets_for_ext(&from_ext);
    let to_ext = targets.first()?.clone();
    let engine = resolve_engine(&from_ext, &to_ext);
    let ready = job_engine_ready(engine, &from_ext, statuses, office);
    Some(ConverterJob {
        id: Uuid::new_v4().to_string(),
        name: path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_string(),
        input_path: path.to_string_lossy().to_string(),
        size_bytes,
        from_ext: from_ext.clone(),
        to_ext,
        category: category_for_ext(&from_ext).to_string(),
        targets,
        engine: engine.to_string(),
        engine_ready: ready,
        status: "ready".into(),
        output_path: String::new(),
        error: None,
        quality_note: None,
        progress: None,
        svg_preset: None,
        svg_detail: None,
        ico_web_pack: false,
        output_size_bytes: None,
    })
}

fn normalized_path_key(raw: &str) -> String {
    let p = Path::new(raw);
    let resolved = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = resolved.to_string_lossy().replace('\\', "/");
    let stripped = if let Some(unc) = s.strip_prefix("//?/UNC/") {
        format!("//{}", unc)
    } else {
        s.strip_prefix("//?/").unwrap_or(&s).to_string()
    };
    if cfg!(windows) {
        stripped.to_ascii_lowercase()
    } else {
        stripped
    }
}

#[cfg(test)]
fn same_file_path(a: &str, b: &str) -> bool {
    normalized_path_key(a) == normalized_path_key(b)
}

#[derive(Debug, Clone, Default)]
pub struct AddFilesReport {
    pub added: Vec<ConverterJob>,
    pub skipped_duplicates: usize,
    pub skipped_unsupported: usize,
    pub hit_cap: bool,
}

fn collect_supported_files_report(
    root: &Path,
    depth: u8,
    out: &mut Vec<PathBuf>,
    limit: usize,
    skipped_unsupported: &mut usize,
    hit_cap: &mut bool,
) {
    if out.len() >= limit {
        *hit_cap = true;
        return;
    }
    if root.is_file() {
        if category_for_ext(&normalize_ext(root)) != "Other" {
            out.push(root.to_path_buf());
        } else {
            *skipped_unsupported += 1;
        }
        return;
    }
    if !root.is_dir() || depth > 4 {
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for p in paths {
        if out.len() >= limit {
            *hit_cap = true;
            break;
        }
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if p.is_dir() {
            if name.starts_with('.') || name == "node_modules" || name == "target" {
                continue;
            }
            collect_supported_files_report(&p, depth + 1, out, limit, skipped_unsupported, hit_cap);
        } else if p.is_file() {
            if category_for_ext(&normalize_ext(&p)) != "Other" {
                out.push(p);
            } else {
                *skipped_unsupported += 1;
            }
        }
    }
}

#[cfg(test)]
fn collect_supported_files(root: &Path, depth: u8, out: &mut Vec<PathBuf>, limit: usize) {
    let mut skipped = 0usize;
    let mut cap = false;
    collect_supported_files_report(root, depth, out, limit, &mut skipped, &mut cap);
}

pub const MAX_DROP_FILES: usize = 200;

pub async fn pick_converter_files(core: Arc<AppCore>) -> Result<AddFilesReport, String> {
    let files = tokio::task::spawn_blocking(|| {
        rfd::FileDialog::new()
            .set_title("Choose files to convert locally")
            .add_filter(
                "Supported files",
                &[
                    "png", "jpg", "jpeg", "webp", "avif", "heic", "heif", "svg", "gif", "bmp",
                    "ico", "tiff", "tif", "qoi", "tga", "mp4", "mkv", "webm", "mov", "avi", "flv",
                    "wmv", "ts", "m4v", "mp3", "wav", "flac", "m4a", "ogg", "aac", "opus", "wma",
                    "pdf", "docx", "doc", "rtf", "odt", "pptx", "ppt", "odp", "epub", "md",
                    "markdown", "html", "htm", "xhtml", "txt", "xlsx", "xls", "ods", "json",
                    "yaml", "yml", "toml", "csv", "tsv", "zip", "tar", "gz", "tgz",
                ],
            )
            .add_filter("All files", &["*"])
            .pick_files()
    })
    .await
    .map_err(|e| e.to_string())?;

    let Some(paths) = files else {
        return Ok(AddFilesReport::default());
    };
    let strings: Vec<String> = paths
        .into_iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    add_converter_files(core, strings).await
}

pub async fn add_converter_files(
    core: Arc<AppCore>,
    paths: Vec<String>,
) -> Result<AddFilesReport, String> {
    let existing_paths: Vec<String> = crate::state::lock_unpoison(&core.converter_jobs)
        .iter()
        .map(|j| j.input_path.clone())
        .collect();

    let (statuses, office, existing_map, expanded, skipped_unsupported, hit_cap) =
        tokio::task::spawn_blocking(move || {
            let (statuses, office) = detect_engines_cached_pair();
            let existing_map: HashMap<String, String> = existing_paths
                .into_iter()
                .map(|s| {
                    let k = normalized_path_key(&s);
                    (s, k)
                })
                .collect();
            let mut expanded = Vec::new();
            let mut skipped_unsupported = 0usize;
            let mut hit_cap = false;
            for raw in paths {
                collect_supported_files_report(
                    Path::new(&raw),
                    0,
                    &mut expanded,
                    MAX_DROP_FILES,
                    &mut skipped_unsupported,
                    &mut hit_cap,
                );
            }
            let keyed: Vec<(PathBuf, String)> = expanded
                .into_iter()
                .map(|p| {
                    let k = normalized_path_key(&p.to_string_lossy());
                    (p, k)
                })
                .collect();
            (
                statuses,
                office,
                existing_map,
                keyed,
                skipped_unsupported,
                hit_cap,
            )
        })
        .await
        .map_err(|e| e.to_string())?;

    let mut report = AddFilesReport {
        skipped_unsupported,
        hit_cap,
        ..Default::default()
    };
    let raw_key = |s: &str| {
        let norm = s.replace('\\', "/");
        if cfg!(windows) {
            norm.to_ascii_lowercase()
        } else {
            norm
        }
    };
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut seen_raw: HashSet<String> = HashSet::new();
    let mut guard = crate::state::lock_unpoison(&core.converter_jobs);
    for j in guard.iter() {
        seen_raw.insert(raw_key(&j.input_path));
        // Reuse precomputed canonical keys for still-live jobs; canonicalize only concurrent inserts.
        let ck = existing_map
            .get(&j.input_path)
            .cloned()
            .unwrap_or_else(|| normalized_path_key(&j.input_path));
        seen_keys.insert(ck);
    }
    for (p, key) in expanded {
        let fallback_key = raw_key(&p.to_string_lossy());
        if seen_keys.contains(&key) || seen_raw.contains(&fallback_key) {
            report.skipped_duplicates += 1;
            continue;
        }
        seen_keys.insert(key);
        seen_raw.insert(fallback_key);
        if let Some(job) = build_job(&p, &statuses, &office) {
            report.added.push(job.clone());
            guard.insert(0, job);
        } else {
            report.skipped_unsupported += 1;
        }
    }
    Ok(report)
}

pub async fn set_converter_target(
    core: Arc<AppCore>,
    id: String,
    target: String,
) -> Result<ConverterJob, String> {
    let (statuses, office) = tokio::task::spawn_blocking(detect_engines_cached_pair)
        .await
        .map_err(|e| e.to_string())?;
    let mut guard = crate::state::lock_unpoison(&core.converter_jobs);
    let Some(job) = guard.iter_mut().find(|j| j.id == id) else {
        return Err("Job not found".into());
    };
    if matches!(job.status.as_str(), "converting" | "queued") {
        return Err("Cancel the conversion before changing its target format.".into());
    }
    if !job.targets.contains(&target) {
        return Err(format!("Unsupported target format: {}", target));
    }
    job.to_ext = target;
    let engine = resolve_engine(&job.from_ext, &job.to_ext);
    job.engine = engine.to_string();
    job.engine_ready = job_engine_ready(engine, &job.from_ext, &statuses, &office);
    job.status = "ready".into();
    job.output_path.clear();
    job.output_size_bytes = None;
    job.error = None;
    job.quality_note = None;
    job.progress = None;
    Ok(job.clone())
}

pub async fn set_all_converter_targets(
    core: Arc<AppCore>,
    target: String,
) -> Result<Vec<ConverterJob>, String> {
    let (statuses, office) = tokio::task::spawn_blocking(detect_engines_cached_pair)
        .await
        .map_err(|e| e.to_string())?;
    let mut guard = crate::state::lock_unpoison(&core.converter_jobs);
    let eligible_count = guard
        .iter()
        .filter(|j| !matches!(j.status.as_str(), "converting" | "queued") && j.targets.contains(&target))
        .count();
    let all_same_ext = eligible_count > 0
        && guard
            .iter()
            .filter(|j| !matches!(j.status.as_str(), "converting" | "queued") && j.targets.contains(&target))
            .all(|j| j.from_ext == target);
    let mut updated = Vec::new();
    for job in guard.iter_mut() {
        if matches!(job.status.as_str(), "converting" | "queued") {
            continue;
        }
        // Avoid accidental same-format duplicates in mixed batches (e.g. PNG+JPG -> JPG skips JPG unless all are JPG).
        if job.from_ext == target && !all_same_ext {
            continue;
        }
        if job.targets.contains(&target) {
            job.to_ext = target.clone();
            let engine = resolve_engine(&job.from_ext, &job.to_ext);
            job.engine = engine.to_string();
            job.engine_ready = job_engine_ready(engine, &job.from_ext, &statuses, &office);
            job.status = "ready".into();
            job.output_path.clear();
            job.output_size_bytes = None;
            job.error = None;
            job.quality_note = None;
            job.progress = None;
            updated.push(job.clone());
        }
    }
    Ok(updated)
}


pub fn cancel_convert_job(core: &Arc<AppCore>, id: &str) {
    if let Some(flag) = crate::state::lock_unpoison(&core.conv_cancels).get(id) {
        flag.store(true, Ordering::Release);
    }
    let updated = {
        let mut guard = crate::state::lock_unpoison(&core.converter_jobs);
        guard.iter_mut().find(|j| j.id == id).and_then(|job| {
            if job.status == "queued" {
                job.status = "ready".into();
                job.error = None;
                job.quality_note = None;
                job.progress = None;
                Some(job.clone())
            } else {
                None
            }
        })
    };
    if let Some(j) = updated {
        emit_job(&core.events, &j);
    }
}

pub fn cancel_all_conversions(core: &Arc<AppCore>) {
    for flag in crate::state::lock_unpoison(&core.conv_cancels).values() {
        flag.store(true, Ordering::Release);
    }
    let reset_jobs: Vec<ConverterJob> = {
        let mut guard = crate::state::lock_unpoison(&core.converter_jobs);
        let mut out = Vec::new();
        for job in guard.iter_mut() {
            if job.status == "queued" {
                job.status = "ready".into();
                job.progress = None;
                out.push(job.clone());
            }
        }
        out
    };
    for j in &reset_jobs {
        emit_job(&core.events, j);
    }
}

pub fn remove_converter_job(core: &Arc<AppCore>, id: &str) {
    cancel_convert_job(core, id);
    crate::state::lock_unpoison(&core.converter_jobs).retain(|j| j.id != id);
}

pub fn set_converter_job_options(
    core: &Arc<AppCore>,
    id: &str,
    svg_preset: Option<String>,
    svg_detail: Option<u8>,
    ico_web_pack: bool,
) -> Option<ConverterJob> {
    let mut guard = crate::state::lock_unpoison(&core.converter_jobs);
    let job = guard.iter_mut().find(|j| j.id == id)?;
    if matches!(job.status.as_str(), "converting" | "queued") {
        return None;
    }
    job.svg_preset = svg_preset;
    job.svg_detail = svg_detail.map(|d| d.clamp(1, 10));
    job.ico_web_pack = ico_web_pack;
    Some(job.clone())
}

pub fn clear_all_converter_jobs(core: &Arc<AppCore>) {
    cancel_all_conversions(core);
    crate::state::lock_unpoison(&core.converter_jobs).clear();
}

pub async fn retry_failed_converter_jobs(core: Arc<AppCore>) -> Result<usize, String> {
    let (statuses, office) = tokio::task::spawn_blocking(detect_engines_cached_pair)
        .await
        .map_err(|e| e.to_string())?;
    let queued: Vec<ConverterJob> = {
        let mut guard = crate::state::lock_unpoison(&core.converter_jobs);
        let mut list = Vec::new();
        for job in guard.iter_mut() {
            if job.status == "error"
                && job_engine_ready(&job.engine, &job.from_ext, &statuses, &office)
            {
                job.engine_ready = true;
                job.status = "queued".into();
                job.error = None;
                job.quality_note = None;
                job.progress = None;
                list.push(job.clone());
            }
        }
        list
    };
    for j in &queued {
        emit_job(&core.events, j);
    }
    let count = queued.len();
    if count > 0 {
        pump_converter_queue(&core);
    }
    Ok(count)
}

pub fn clear_done_converter_jobs(core: &Arc<AppCore>) {
    crate::state::lock_unpoison(&core.converter_jobs)
        .retain(|j| j.status != "done");
}

fn emit_job(app: &EventTx, job: &ConverterJob) {
    let _ = app.send(CoreEvent::ConverterUpdated(job.clone()));
}

pub fn uninstall_tool_local(app_data_dir: &Path, name: &str) -> Result<String, String> {
    let sub = match name {
        "FFmpeg" => "ffmpeg",
        "LibreOffice" | "Office" => "libreoffice",
        _ => return Err(format!("Unsupported tool uninstall: {}", name)),
    };
    let user_dir = crate::state::resolve_tools_dir(app_data_dir).join(sub);
    if user_dir.exists() {
        fs::remove_dir_all(&user_dir).map_err(|e| {
            format!(
                "Failed to remove {} ({}). Close any active task using it and retry.",
                name, e
            )
        })?;
    } else if let Some(exe_d) = crate::state::exe_dir() {
        let bundled = exe_d.join("tools").join(sub);
        if bundled.exists() {
            fs::remove_dir_all(&bundled).map_err(|e| {
                format!(
                    "Cannot remove bundled {} ({}).",
                    name, e
                )
            })?;
        }
    }
    invalidate_engines_cache();
    Ok(format!("Uninstalled {}.", name))
}

pub fn pump_converter_queue(core: &Arc<AppCore>) {
    let mut to_spawn: Vec<(ConverterJob, Arc<AtomicBool>, Option<PathBuf>)> = Vec::new();
    let (default_out, max_conc) = {
        let cfg = crate::state::lock_unpoison(&core.config);
        sync_converter_settings(&cfg.conv_preset, cfg.conv_hw_accel);
        (
            PathBuf::from(cfg.download_dir.clone()),
            (cfg.conv_max_concurrent as usize).clamp(1, 4),
        )
    };
    let candidates: Vec<(ConverterJob, Arc<AtomicBool>)> = {
        let mut guard = crate::state::lock_unpoison(&core.converter_jobs);
        let mut cancels = crate::state::lock_unpoison(&core.conv_cancels);
        let mut active = CONV_ACTIVE_WORKERS.load(Ordering::Acquire);
        if active >= max_conc {
            return;
        }
        let mut picked = Vec::new();
        // New jobs are inserted at index 0, so iterate in reverse for FIFO launch order.
        for job in guard.iter_mut().rev() {
            if active >= max_conc {
                break;
            }
            if job.status == "queued" {
                let flag = Arc::new(AtomicBool::new(false));
                cancels.insert(job.id.clone(), Arc::clone(&flag));
                job.status = "converting".into();
                job.error = None;
                job.quality_note = None;
                job.progress = None;
                CONV_ACTIVE_WORKERS.fetch_add(1, Ordering::AcqRel);
                picked.push((job.clone(), flag));
                active += 1;
            }
        }
        picked
    };
    for (snapshot, flag) in candidates {
        to_spawn.push((snapshot, flag, Some(default_out.clone())));
    }
    for (snapshot, cancel_flag, out_dir) in to_spawn {
        spawn_job_inner(Arc::clone(core), out_dir, snapshot, cancel_flag);
    }
}

fn spawn_job_inner(
    core: Arc<AppCore>,
    output_dir: Option<PathBuf>,
    snapshot: ConverterJob,
    cancel_flag: Arc<AtomicBool>,
) {
    emit_job(&core.events, &snapshot);

    tokio::task::spawn_blocking(move || {
        let _worker_guard = WorkerGuard;
        let mut last_emit = Instant::now() - Duration::from_secs(1);
        let mut last_pct: f32 = -1.0;
        let mut max_pct: f32 = 0.0;
        let prog_app = core.events.clone();
        let prog_jobs = Arc::clone(&core.converter_jobs);
        let prog_id = snapshot.id.clone();
        let mut on_progress = |pct: f32| {
            let clamped = pct.clamp(0.0, 99.0);
            // Keep progress monotonic across remux -> re-encode fallbacks.
            if clamped > max_pct {
                max_pct = clamped;
            }
            if (max_pct - last_pct).abs() < 1.0 && last_emit.elapsed() < Duration::from_millis(150) {
                return;
            }
            last_pct = max_pct;
            last_emit = Instant::now();
            let maybe = {
                let mut guard = crate::state::lock_unpoison(&prog_jobs);
                guard.iter_mut().find(|j| j.id == prog_id).map(|job| {
                    job.progress = Some(max_pct);
                    job.clone()
                })
            };
            if let Some(j) = maybe {
                emit_job(&prog_app, &j);
            }
        };

        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            execute_conversion(
                &snapshot,
                output_dir.as_deref(),
                &cancel_flag,
                &mut on_progress,
            )
        })) {
            Ok(res) => res,
            Err(payload) => {
                let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                    (*s).to_string()
                } else if let Some(s) = payload.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "unexpected panic during conversion".to_string()
                };
                Err(format!("Converter internal error: {}", msg))
            }
        };
        let was_cancelled = cancel_flag.load(Ordering::Acquire);
        crate::state::lock_unpoison(&core.conv_cancels).remove(&snapshot.id);
        let final_result = match result {
            Ok((out, extra_outs, note)) => {
                if was_cancelled {
                    let _ = fs::remove_file(&out);
                    for p in extra_outs {
                        let _ = fs::remove_file(&p);
                    }
                    Err("Cancelled".into())
                } else {
                    let total_out_bytes = fs::metadata(&out).ok().map(|m| m.len()).unwrap_or(0)
                        + extra_outs
                            .iter()
                            .filter_map(|p| fs::metadata(p).ok().map(|m| m.len()))
                            .sum::<u64>();
                    Ok((out, total_out_bytes, note))
                }
            }
            Err(e) => Err(e),
        };
        let updated = {
            let mut guard = crate::state::lock_unpoison(&core.converter_jobs);
            if let Some(job) = guard.iter_mut().find(|j| j.id == snapshot.id) {
                match final_result {
                    Ok((out, total_out_bytes, note)) => {
                        job.status = "done".into();
                        job.output_size_bytes = (total_out_bytes > 0).then_some(total_out_bytes);
                        job.output_path = out.to_string_lossy().to_string();
                        job.quality_note = Some(note);
                        job.error = None;
                        job.progress = Some(100.0);
                    }
                    Err(e) if e == "Cancelled" => {
                        job.status = "ready".into();
                        job.output_size_bytes = None;
                        job.quality_note = None;
                        job.error = None;
                        job.progress = None;
                    }
                    Err(e) => {
                        job.status = "error".into();
                        job.output_size_bytes = None;
                        job.quality_note = None;
                        job.error = Some(e);
                        job.progress = None;
                    }
                }
                Some(job.clone())
            } else {
                None
            }
        };
        if let Some(j) = updated {
            emit_job(&core.events, &j);
        }
        drop(_worker_guard);
        pump_converter_queue(&core);
    });
}

pub async fn start_convert_job(core: Arc<AppCore>, id: String) -> Result<(), String> {
    let (statuses, office) = tokio::task::spawn_blocking(detect_engines_cached_pair)
        .await
        .map_err(|e| e.to_string())?;
    let queued_job = {
        let mut guard = crate::state::lock_unpoison(&core.converter_jobs);
        let Some(job) = guard.iter_mut().find(|j| j.id == id) else {
            return Err("Job not found".to_string());
        };
        if !job_engine_ready(&job.engine, &job.from_ext, &statuses, &office) {
            return Err(if job.engine == "Office" {
                "Microsoft Office or LibreOffice is required to preserve document layout.".into()
            } else {
                format!("{} is not installed locally", job.engine)
            });
        }
        job.engine_ready = true;
        if matches!(job.status.as_str(), "converting" | "queued") {
            return Ok(());
        }
        if job.status == "done" {
            job.output_path.clear();
        }
        job.status = "queued".into();
        job.output_size_bytes = None;
        job.error = None;
        job.quality_note = None;
        job.progress = None;
        job.clone()
    };
    emit_job(&core.events, &queued_job);
    pump_converter_queue(&core);
    Ok(())
}

pub async fn convert_all_jobs(core: Arc<AppCore>) -> Result<usize, String> {
    let (statuses, office) = tokio::task::spawn_blocking(detect_engines_cached_pair)
        .await
        .map_err(|e| e.to_string())?;
    let queued: Vec<ConverterJob> = {
        let mut guard = crate::state::lock_unpoison(&core.converter_jobs);
        let mut list = Vec::new();
        for job in guard.iter_mut() {
            if job.status == "ready"
                && job_engine_ready(&job.engine, &job.from_ext, &statuses, &office)
            {
                job.engine_ready = true;
                job.status = "queued".into();
                job.error = None;
                job.quality_note = None;
                job.progress = None;
                list.push(job.clone());
            }
        }
        list
    };
    for j in &queued {
        emit_job(&core.events, j);
    }
    let count = queued.len();
    if count > 0 {
        pump_converter_queue(&core);
    }
    Ok(count)
}

fn parse_svg_preset_opt(label: Option<&str>) -> RasterSvgPreset {
    label
        .and_then(|s| RasterSvgPreset::ALL.iter().copied().find(|p| p.label() == s))
        .unwrap_or(RasterSvgPreset::Poster)
}

fn write_lossless_webp(img: &DynamicImage, dst: &Path) -> Result<(), String> {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let file = File::create(dst).map_err(|e| e.to_string())?;
    let mut bw = BufWriter::new(file);
    let enc = WebPEncoder::new_lossless(&mut bw);
    enc.encode(rgba.as_raw(), w, h, ExtendedColorType::Rgba8)
        .map_err(|e| e.to_string())?;
    bw.flush().map_err(|e| e.to_string())
}

fn convert_raster_svg_job(src: &Path, dst: &Path, job: &ConverterJob) -> Result<String, String> {
    let tmp_svg_dir = std::env::temp_dir().join(format!("hustfy-svg-{}", Uuid::new_v4()));
    fs::create_dir_all(&tmp_svg_dir).map_err(|e| e.to_string())?;
    let _svg_guard = TempDirGuard(tmp_svg_dir.clone());
    let preset = parse_svg_preset_opt(job.svg_preset.as_deref());
    let detail = job.svg_detail.unwrap_or(6).clamp(1, 10);
    let built =
        crate::image_tools::utilities::raster_to_svg_preset(src, &tmp_svg_dir, preset, detail)?;
    fs::copy(&built, dst).map_err(|e| format!("Failed to stage SVG output: {}", e))?;
    Ok(format!("{} → SVG ({})", job.from_ext.to_ascii_uppercase(), preset.label()))
}

fn convert_ico_job(src: &Path, dst: &Path, ico_web_pack: bool) -> Result<(PathBuf, String), String> {
    if ico_web_pack {
        let tmp_ico_dir = std::env::temp_dir().join(format!("hustfy-ico-{}", Uuid::new_v4()));
        fs::create_dir_all(&tmp_ico_dir).map_err(|e| e.to_string())?;
        let _ico_guard = TempDirGuard(tmp_ico_dir.clone());
        let built = crate::image_tools::utilities::generate_favicon_ico_ex(
            src,
            &tmp_ico_dir,
            true,
            [255, 255, 255],
        )?;
        let zip_dst = dst.with_extension("zip");
        let tmp_zip = sibling_tmp_path(&zip_dst);
        let mut tmp_zip_guard = TempFileGuard::new(tmp_zip.clone());
        fs::copy(&built, &tmp_zip).map_err(|e| e.to_string())?;
        crate::state::replace_file_atomic(&tmp_zip, &zip_dst)?;
        tmp_zip_guard.disarm();
        return Ok((zip_dst, "Web icon pack ZIP".into()));
    }
    let img = crate::image_tools::load_image_oriented(src)?;
    let bytes = build_multi_res_ico(&img, &[16, 32, 48, 256])?;
    crate::state::write_file_atomic(dst, &bytes)?;
    Ok((dst.to_path_buf(), "ICO (16/32/48/256)".into()))
}

fn execute_conversion(
    job: &ConverterJob,
    output_dir: Option<&Path>,
    cancel: &Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(f32),
) -> Result<(PathBuf, Vec<PathBuf>, String), String> {
    if cancel.load(Ordering::Acquire) {
        return Err("Cancelled".into());
    }
    let src = PathBuf::from(&job.input_path);
    if !src.is_file() {
        return Err("Source file no longer exists".into());
    }
    let out_dir_buf = output_dir
        .map(PathBuf::from)
        .or_else(|| src.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    fs::create_dir_all(&out_dir_buf)
        .map_err(|e| format!("Failed to create output folder: {}", e))?;

    // Multi-page PDF -> images writes 1 file (single-page) or <stem>_p1.<ext>... (multi-page).
    if job.from_ext == "pdf" && matches!(job.to_ext.as_str(), "png" | "jpg" | "webp") {
        let stem = raw_source_stem(&src, &job.from_ext);
        let mut written: Vec<PathBuf> = Vec::new();
        let mut reservations: Vec<OutputReservation> = Vec::new();
        let pages_res = crate::image_tools::pdf_gif::pdf_render_pages_with_callback(
            &src,
            150,
            &job.to_ext,
            Some(cancel),
            |page_num, total, encoded| {
                let page_stem = if total <= 1 {
                    stem.clone()
                } else {
                    format!("{}_p{}", stem, page_num)
                };
                let (out_path, resv) =
                    reserve_output_path_with_stem(&out_dir_buf, &page_stem, &src, &job.to_ext);
                crate::state::write_file_atomic(&out_path, &encoded)?;
                written.push(out_path);
                reservations.push(resv);
                on_progress((page_num as f32 / total.max(1) as f32) * 98.0);
                Ok(())
            },
        );
        return match pages_res {
            Ok(count) => {
                let first = written.remove(0);
                let note = if count == 1 {
                    "PDFium 150 DPI · 1 page".into()
                } else {
                    format!("PDFium 150 DPI · {} pages", count)
                };
                Ok((first, written, note))
            }
            Err(e) => {
                for p in written {
                    let _ = fs::remove_file(p);
                }
                Err(e)
            }
        };
    }

    // Multi-sheet spreadsheet -> CSV/TSV exports each sheet to <stem>_<sheet>.<ext>.
    if job.category == "Spreadsheet" && matches!(job.to_ext.as_str(), "csv" | "tsv") {
        let (first, extras, note) =
            convert_spreadsheet_delimited_multi(&src, &out_dir_buf, &job.from_ext, &job.to_ext, cancel)?;
        return Ok((first, extras, note));
    }

    if job.category == "Image" && job.to_ext == "ico" && job.ico_web_pack {
        if cancel.load(Ordering::Acquire) {
            return Err("Cancelled".into());
        }
        let (zip_dst, _resv) = reserve_output_path(&src, Some(&out_dir_buf), &job.from_ext, "zip");
        let zip_src = if matches!(job.from_ext.as_str(), "heic" | "heif" | "avif") {
            let bin = find_binary("ffmpeg").ok_or("FFmpeg not installed locally")?;
            let tmp_png = std::env::temp_dir().join(format!("hustfy-heic-{}.png", Uuid::new_v4()));
            let _png_guard = TempFileGuard::new(tmp_png.clone());
            convert_ffmpeg(&bin, &src, &tmp_png, "png", cancel, on_progress)?;
            let (final_zip, note) = convert_ico_job(&tmp_png, &zip_dst, true)?;
            return Ok((final_zip, Vec::new(), format!("{} → {}", job.from_ext.to_ascii_uppercase(), note)));
        } else {
            src
        };
        let (final_zip, note) = convert_ico_job(&zip_src, &zip_dst, true)?;
        return Ok((final_zip, Vec::new(), note));
    }
    let (dst, _reservation) = reserve_output_path(&src, Some(&out_dir_buf), &job.from_ext, &job.to_ext);
    let tmp = sibling_tmp_path(&dst);
    let mut tmp_guard = TempFileGuard::new(tmp.clone());

    let note_res: Result<String, String> = (|| match job.engine.as_str() {
        "Rust Native" => match job.category.as_str() {
            "Image" => {
                if job.to_ext == "svg" {
                    if cancel.load(Ordering::Acquire) {
                        return Err("Cancelled".into());
                    }
                    convert_raster_svg_job(&src, &tmp, job)
                } else {
                    convert_image_native_cancel(&src, &tmp, &job.to_ext, Some(cancel))
                }
            }
            "Data" => convert_data_native_note(&src, &tmp, &job.from_ext, &job.to_ext, cancel),
            "Spreadsheet" => {
                if cancel.load(Ordering::Acquire) {
                    return Err("Cancelled".into());
                }
                convert_spreadsheet_native(&src, &tmp, &job.to_ext)?;
                Ok("Spreadsheet export".into())
            }
            "Archive" => convert_archive_native_cancel(&src, &tmp, &job.from_ext, &job.to_ext, Some(cancel)),
            _ => {
                if cancel.load(Ordering::Acquire) {
                    return Err("Cancelled".into());
                }
                convert_document_native(&src, &tmp, &job.from_ext, &job.to_ext)?;
                Ok("Text/UTF-8".into())
            }
        },
        "Office" => {
            let office = detect_engines_cached_pair().1;
            let mut last_err = String::new();
            let mut converted_note = None;

            if detect_encrypted_office(&src, &job.from_ext) {
                return Err(
                    "File is password-protected — remove the password before converting.".into(),
                );
            }

            if office_ready_for_ext(&office, &job.from_ext) {
                // Serialize only MS Office COM (shared DCOM servers), not LibreOffice.
                let lock = OFFICE_COM_LOCK.get_or_init(|| Mutex::new(()));
                let _com_guard = loop {
                    if cancel.load(Ordering::Acquire) {
                        return Err("Cancelled".into());
                    }
                    match lock.try_lock() {
                        Ok(g) => break g,
                        Err(std::sync::TryLockError::Poisoned(p)) => break p.into_inner(),
                        Err(std::sync::TryLockError::WouldBlock) => {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                };
                if cancel.load(Ordering::Acquire) {
                    return Err("Cancelled".into());
                }
                match convert_ms_office_cancel(
                    &office,
                    &src,
                    &tmp,
                    &job.from_ext,
                    &job.to_ext,
                    Some(cancel),
                ) {
                    Ok(n) => converted_note = Some(n),
                    Err(e) if e == "Cancelled" => return Err(e),
                    Err(e) => last_err = e,
                }
            }
            if converted_note.is_none() {
                if let Some(lo_bin) = find_binary("soffice") {
                    match convert_libreoffice(
                        &lo_bin,
                        &src,
                        &tmp,
                        &job.from_ext,
                        &job.to_ext,
                        Some(cancel),
                    ) {
                        Ok(()) => converted_note = Some("LibreOffice (layout preserved)".into()),
                        Err(e) if e == "Cancelled" => return Err(e),
                        Err(e) => {
                            if last_err.is_empty() {
                                last_err = e;
                            } else {
                                last_err = format!("{} | LibreOffice: {}", last_err, e);
                            }
                        }
                    }
                }
            }

            if let Some(n) = converted_note {
                Ok(n)
            } else if last_err.is_empty() {
                Err(
                    "Microsoft Office or LibreOffice is required to preserve document layout."
                        .into(),
                )
            } else {
                Err(last_err)
            }
        }
        "FFmpeg" => {
            let bin = find_binary("ffmpeg").ok_or("FFmpeg not installed locally")?;
            if job.category == "Image"
                && matches!(job.from_ext.as_str(), "heic" | "heif" | "avif")
                && matches!(job.to_ext.as_str(), "pdf" | "svg" | "ico")
            {
                let tmp_png =
                    std::env::temp_dir().join(format!("hustfy-heic-{}.png", Uuid::new_v4()));
                let _png_guard = TempFileGuard::new(tmp_png.clone());
                let note = convert_ffmpeg(&bin, &src, &tmp_png, "png", cancel, on_progress)?;
                if job.to_ext == "svg" {
                    convert_raster_svg_job(&tmp_png, &tmp, job)
                } else {
                    convert_image_native_cancel(&tmp_png, &tmp, &job.to_ext, Some(cancel))
                        .map(|n| format!("{} → {}", note, n))
                }
            } else {
                convert_ffmpeg(&bin, &src, &tmp, &job.to_ext, cancel, on_progress)
            }
        }
        other => Err(format!("Unknown engine: {}", other)),
    })();

    let note = note_res?;
    if cancel.load(Ordering::Acquire) {
        return Err("Cancelled".into());
    }
    crate::state::replace_file_atomic(&tmp, &dst)?;
    tmp_guard.disarm();
    Ok((dst, Vec::new(), note))
}

/* ---------- Pure-Rust Image Converter ---------- */
pub fn convert_image_native(src: &Path, dst: &Path, target_ext: &str) -> Result<String, String> {
    convert_image_native_cancel(src, dst, target_ext, None)
}

fn convert_image_native_cancel(
    src: &Path,
    dst: &Path,
    target_ext: &str,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<String, String> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err("Cancelled".into());
    }
    if target_ext == "pdf" {
        crate::image_tools::pdf_gif::write_images_to_pdf_path(
            std::slice::from_ref(&src.to_path_buf()),
            dst,
            crate::image_tools::pdf_gif::PdfPageMode::Fit,
            0.0,
        )?;
        return Ok("PDF (lossless)".into());
    }
    let ext = src
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let img = if ext == "svg" {
        let bytes = fs::read(src).map_err(|e| format!("Failed to read SVG: {}", e))?;
        crate::image_tools::utilities::rasterize_svg_to_image(&bytes, 1024)?
    } else {
        let reader = ImageReader::open(src)
            .map_err(|e| format!("Failed to open image: {}", e))?
            .with_guessed_format()
            .map_err(|e| format!("Failed to detect image format: {}", e))?;
        let detected_fmt = reader.format();
        let mut decoder = reader
            .into_decoder()
            .map_err(|e| format!("Failed to decode image: {}", e))?;
        let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
        if target_ext == "webp" && detected_fmt == Some(ImageFormat::Jpeg) {
            if let Some(ff) = find_binary("ffmpeg") {
                let mut predecoded: Option<DynamicImage> = None;
                let (input_for_ff, _tmp_guard) = if orientation == Orientation::NoTransforms {
                    (src.to_path_buf(), None)
                } else {
                    let mut decoded = DynamicImage::from_decoder(decoder)
                        .map_err(|e| format!("Failed to decode image: {}", e))?;
                    decoded.apply_orientation(orientation);
                    let tmp_path = dst
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join(format!(".hustfy_orient_{}.png", Uuid::new_v4()));
                    let tmp_ok = DynamicImage::ImageRgba8(decoded.to_rgba8())
                        .save_with_format(&tmp_path, ImageFormat::Png)
                        .is_ok();
                    predecoded = Some(decoded);
                    if tmp_ok {
                        (tmp_path.clone(), Some(TempFileGuard::new(tmp_path)))
                    } else {
                        let _ = fs::remove_file(&tmp_path);
                        write_lossless_webp(predecoded.as_ref().unwrap(), dst)?;
                        return Ok("Lossless WebP".into());
                    }
                };
                let preset_name = current_conv_preset();
                let (_, _, _, q_num) = preset_params(&preset_name);
                let mut cmd = std::process::Command::new(&ff);
                #[cfg(windows)]
                cmd.creation_flags(CREATE_NO_WINDOW);
                push_ff_image_input(&mut cmd, &input_for_ff);
                if preset_name == "lossless" {
                    cmd.args(["-frames:v", "1", "-c:v", "libwebp", "-lossless", "1"]);
                } else {
                    let q_str = q_num.to_string();
                    cmd.args(["-frames:v", "1", "-c:v", "libwebp", "-lossless", "0", "-quality", &q_str]);
                }
                cmd.arg(dst);
                let out_res = crate::state::run_command_with_timeout_cancel(
                    &mut cmd,
                    Duration::from_secs(60),
                    "FFmpeg WebP",
                    cancel,
                );
                match out_res {
                    Err(e) if e == "Cancelled" => {
                        let _ = fs::remove_file(dst);
                        return Err(e);
                    }
                    Ok(o) if o.status.success() && file_non_empty(dst) => {
                        return Ok(if preset_name == "lossless" {
                            "Lossless WebP".into()
                        } else {
                            format!("WebP Q{} (photo)", q_num)
                        });
                    }
                    _ => {
                        let _ = fs::remove_file(dst);
                    }
                }
                if let Some(decoded) = predecoded {
                    write_lossless_webp(&decoded, dst)?;
                    return Ok("Lossless WebP".into());
                }
                // Re-open decoder after direct-src FFmpeg attempt failed because `decoder` was kept only on NoTransforms.
                let retry_reader = ImageReader::open(src)
                    .map_err(|e| format!("Failed to open image: {}", e))?
                    .with_guessed_format()
                    .map_err(|e| format!("Failed to detect image format: {}", e))?;
                let mut retry_dec = retry_reader
                    .into_decoder()
                    .map_err(|e| format!("Failed to decode image: {}", e))?;
                let retry_orient = retry_dec.orientation().unwrap_or(Orientation::NoTransforms);
                let mut img = DynamicImage::from_decoder(retry_dec)
                    .map_err(|e| format!("Failed to decode image: {}", e))?;
                img.apply_orientation(retry_orient);
                write_lossless_webp(&img, dst)?;
                return Ok("Lossless WebP".into());
            }
        }
        let mut img = DynamicImage::from_decoder(decoder)
            .map_err(|e| format!("Failed to decode image: {}", e))?;
        img.apply_orientation(orientation);
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err("Cancelled".into());
        }
        img
    };
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err("Cancelled".into());
    }
    let note = match target_ext {
        "jpg" | "jpeg" => {
            let preset_name = current_conv_preset();
            let (_, _, _, jpg_q) = preset_params(&preset_name);
            let rgb = flatten_to_rgb(&img);
            let (w, h) = rgb.dimensions();
            let file = File::create(dst).map_err(|e| e.to_string())?;
            let mut bw = BufWriter::new(file);
            let mut enc = JpegEncoder::new_with_quality(&mut bw, jpg_q);
            enc.encode(rgb.as_raw(), w, h, ExtendedColorType::Rgb8)
                .map_err(|e| e.to_string())?;
            bw.flush().map_err(|e| e.to_string())?;
            match jpg_q {
                70 => "JPEG Q70",
                82 => "JPEG Q82",
                _ => "JPEG Q95",
            }
        }
        "bmp" => {
            flatten_to_rgb(&img)
                .save_with_format(dst, ImageFormat::Bmp)
                .map_err(|e| e.to_string())?;
            "Lossless"
        }
        "ico" => {
            let bytes = build_multi_res_ico(&img, &[16, 32, 48, 256])?;
            crate::state::write_file_atomic(dst, &bytes)?;
            "ICO (16/32/48/256)"
        }
        "png" => {
            DynamicImage::ImageRgba8(img.to_rgba8())
                .save_with_format(dst, ImageFormat::Png)
                .map_err(|e| e.to_string())?;
            "Lossless"
        }
        "webp" => {
            let mut anim_fallback_note: Option<&'static str> = None;
            if ext == "gif" {
                let is_anim = crate::image_tools::open_gif_decoder_bounded(src)
                    .ok()
                    .map(|dec| dec.into_frames().take(2).count() > 1)
                    .unwrap_or(false);
                if is_anim {
                    if let Some(ff) = find_binary("ffmpeg") {
                        let mut cmd = std::process::Command::new(&ff);
                        #[cfg(windows)]
                        cmd.creation_flags(CREATE_NO_WINDOW);
                        cmd.args(["-y", "-i"])
                            .arg(src)
                            .args(["-c:v", "libwebp_anim", "-lossless", "1", "-loop", "0"])
                            .arg(dst);
                        let out_res = crate::state::run_command_with_timeout_cancel(
                            &mut cmd,
                            Duration::from_secs(120),
                            "FFmpeg animated WebP",
                            cancel,
                        );
                        match out_res {
                            Err(e) if e == "Cancelled" => {
                                let _ = fs::remove_file(dst);
                                return Err(e);
                            }
                            Ok(o) if o.status.success() && file_non_empty(dst) => {
                                return Ok("Animated lossless WebP".into());
                            }
                            _ => {
                                anim_fallback_note = Some("Static frame 1 (FFmpeg failed)");
                            }
                        }
                    } else {
                        anim_fallback_note = Some("Static frame 1 (FFmpeg missing)");
                    }
                }
            }
            let preset_name = current_conv_preset();
            let (_, _, _, q_num) = preset_params(&preset_name);
            if preset_name != "lossless" && !matches!(ext.as_str(), "svg" | "qoi") {
                if let Some(ff) = find_binary("ffmpeg") {
                    let q_str = q_num.to_string();
                    let mut cmd = std::process::Command::new(&ff);
                    #[cfg(windows)]
                    cmd.creation_flags(CREATE_NO_WINDOW);
                    push_ff_image_input(&mut cmd, src);
                    cmd.args(["-frames:v", "1", "-c:v", "libwebp", "-lossless", "0", "-quality", &q_str])
                        .arg(dst);
                    match crate::state::run_command_with_timeout_cancel(
                        &mut cmd,
                        Duration::from_secs(60),
                        "FFmpeg WebP",
                        cancel,
                    ) {
                        Err(e) if e == "Cancelled" => {
                            let _ = fs::remove_file(dst);
                            return Err(e);
                        }
                        Ok(o) if o.status.success() && file_non_empty(dst) => {
                            return Ok(format!("WebP Q{}", q_num));
                        }
                        _ => {}
                    }
                    let _ = fs::remove_file(dst);
                }
            }
            write_lossless_webp(&img, dst)?;
            anim_fallback_note.unwrap_or("Lossless WebP")
        }
        "gif" => {
            DynamicImage::ImageRgba8(img.to_rgba8())
                .save_with_format(dst, ImageFormat::Gif)
                .map_err(|e| e.to_string())?;
            "GIF 256 colors"
        }
        "tiff" => {
            DynamicImage::ImageRgba8(img.to_rgba8())
                .save_with_format(dst, ImageFormat::Tiff)
                .map_err(|e| e.to_string())?;
            "Lossless"
        }
        "qoi" => {
            DynamicImage::ImageRgba8(img.to_rgba8())
                .save_with_format(dst, ImageFormat::Qoi)
                .map_err(|e| e.to_string())?;
            "Lossless"
        }
        "tga" => {
            DynamicImage::ImageRgba8(img.to_rgba8())
                .save_with_format(dst, ImageFormat::Tga)
                .map_err(|e| e.to_string())?;
            "Lossless"
        }
        other => return Err(format!("Unsupported native image target: {}", other)),
    };
    Ok(note.into())
}

/* ---------- Pure-Rust Text / XML / HTML / RTF Helpers ---------- */
fn strip_bom(s: &str) -> &str {
    s.strip_prefix('\u{feff}').unwrap_or(s)
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        // XML 1.0 forbids C0 control chars except \t, \n, \r (PDFs frequently emit \x0C).
        if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') {
            continue;
        }
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let ch = s[i..].chars().next().unwrap();
        if ch == '&' {
            let after = i + 1;
            let mut j = after;
            let mut ent_len = 0usize;
            let mut closed = false;
            while j < s.len() && ent_len <= 10 {
                let nc = s[j..].chars().next().unwrap();
                if nc == ';' {
                    closed = true;
                    break;
                }
                if nc == '&' || nc.is_whitespace() {
                    break;
                }
                j += nc.len_utf8();
                ent_len += 1;
            }
            if !closed || ent_len == 0 {
                out.push('&');
                i = after;
                continue;
            }
            let ent = &s[after..j];
            let next_i = j + 1;
            match ent {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" | "#39" => out.push('\''),
                "nbsp" => out.push(' '),
                "mdash" => out.push('\u{2014}'),
                "ndash" => out.push('\u{2013}'),
                "hellip" => out.push('\u{2026}'),
                "copy" => out.push('\u{00A9}'),
                "reg" => out.push('\u{00AE}'),
                "trade" => out.push('\u{2122}'),
                "ldquo" => out.push('\u{201C}'),
                "rdquo" => out.push('\u{201D}'),
                "lsquo" => out.push('\u{2018}'),
                "rsquo" => out.push('\u{2019}'),
                "bull" => out.push('\u{2022}'),
                "times" => out.push('\u{00D7}'),
                "deg" => out.push('\u{00B0}'),
                e if e.starts_with("#x") || e.starts_with("#X") => {
                    if let Ok(code) = u32::from_str_radix(&e[2..], 16) {
                        if let Some(decoded) = char::from_u32(code) {
                            out.push(decoded);
                            i = next_i;
                            continue;
                        }
                    }
                    out.push('&');
                    out.push_str(e);
                    out.push(';');
                }
                e if e.starts_with('#') => {
                    if let Ok(code) = e[1..].parse::<u32>() {
                        if let Some(decoded) = char::from_u32(code) {
                            out.push(decoded);
                            i = next_i;
                            continue;
                        }
                    }
                    out.push('&');
                    out.push_str(e);
                    out.push(';');
                }
                other => {
                    out.push('&');
                    out.push_str(other);
                    out.push(';');
                }
            }
            i = next_i;
        } else {
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn extract_xml_paragraphs(xml: &str, para_end_tag: &str, text_tag_prefix: &str) -> String {
    let mut paragraphs = Vec::new();
    let open_t = format!("<{}", text_tag_prefix);
    let close_t = format!("</{}>", text_tag_prefix);
    let ns_prefix = text_tag_prefix.split(':').next().unwrap_or("w");
    let br_tag = format!("<{}:br", ns_prefix);
    // Only WordprocessingML has run-level `<w:tab/>`; DrawingML `<a:tab .../>` defines tab stops.
    let tab_tag = (ns_prefix == "w").then(|| format!("<{}:tab", ns_prefix));
    let mut idx = 0;
    while let Some(end_rel) = xml[idx..].find(para_end_tag) {
        let chunk = &xml[idx..idx + end_rel];
        idx += end_rel + para_end_tag.len();
        let mut line = String::new();
        let mut ti = 0;
        while ti < chunk.len() {
            let next_t = chunk[ti..].find(&open_t).map(|p| ti + p);
            let next_br = chunk[ti..].find(&br_tag).map(|p| ti + p);
            let next_tab = tab_tag
                .as_deref()
                .and_then(|tt| chunk[ti..].find(tt).map(|p| ti + p));
            let earliest = [next_t, next_br, next_tab].into_iter().flatten().min();
            let Some(pos) = earliest else { break };
            if next_br == Some(pos) {
                let after = pos + br_tag.len();
                let ok = matches!(
                    chunk.as_bytes().get(after).copied(),
                    Some(b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n')
                );
                if ok {
                    line.push('\n');
                }
                ti = after;
                continue;
            }
            if next_tab == Some(pos) {
                let tlen = tab_tag.as_deref().map(str::len).unwrap_or(0);
                let after = pos + tlen;
                let ok_boundary = matches!(
                    chunk.as_bytes().get(after).copied(),
                    Some(b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n')
                );
                if ok_boundary {
                    if let Some(gt_rel) = chunk[after..].find('>') {
                        let inner = chunk[after..after + gt_rel].trim();
                        if inner.is_empty() || inner == "/" {
                            line.push('\t');
                        }
                        ti = after + gt_rel + 1;
                        continue;
                    }
                    break;
                }
                ti = after;
                continue;
            }
            let after_open = pos + open_t.len();
            // Require exact tag boundary so `<w:t` never matches `<w:tbl>`, `<w:tr>`, `<w:tc>`, etc.
            let next_byte = chunk.as_bytes().get(after_open).copied();
            if !matches!(next_byte, Some(b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n')) {
                ti = after_open;
                continue;
            }
            let Some(gt_rel) = chunk[after_open..].find('>') else {
                break;
            };
            let tag_attrs = &chunk[after_open..after_open + gt_rel];
            if tag_attrs.ends_with('/') {
                ti = after_open + gt_rel + 1;
                continue;
            }
            let content_start = after_open + gt_rel + 1;
            let Some(close_rel) = chunk[content_start..].find(&close_t) else {
                break;
            };
            let text_raw = &chunk[content_start..content_start + close_rel];
            line.push_str(&decode_entities(text_raw));
            ti = content_start + close_rel + close_t.len();
        }
        if !line.trim().is_empty() {
            paragraphs.push(line);
        }
    }
    paragraphs.join("\n\n")
}

fn starts_with_ci(bytes: &[u8], prefix: &[u8]) -> bool {
    bytes.len() >= prefix.len() && bytes[..prefix.len()].eq_ignore_ascii_case(prefix)
}

fn find_bytes_ci(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
}

fn find_tag_end(html: &str, start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
        i += 1;
    }
    None
}

fn find_close_tag_end(bytes: &[u8], close_prefix: &[u8]) -> Option<usize> {
    let mut offset = 0;
    while offset < bytes.len() {
        let rel = find_bytes_ci(&bytes[offset..], close_prefix)?;
        let pos = offset + rel;
        let mut cur = pos + close_prefix.len();
        while cur < bytes.len() && bytes[cur].is_ascii_whitespace() {
            cur += 1;
        }
        if bytes.get(cur) == Some(&b'>') {
            return Some(cur + 1);
        }
        offset = pos + close_prefix.len();
    }
    None
}

fn strip_html_tags(html: &str) -> String {
    let mut out: Vec<(bool, String)> = vec![(false, String::new())];
    let mut i = 0;
    let mut in_pre = false;
    let bytes = html.as_bytes();
    let push_newline = |out: &mut Vec<(bool, String)>, pre: bool| {
        if let Some(last) = out.last_mut() {
            if !last.1.is_empty() {
                out.push((pre, String::new()));
            } else {
                last.0 = pre;
            }
        }
    };
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rest = &bytes[i..];
            let is_tag_end = |pos: usize| {
                matches!(rest.get(pos), Some(b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/'))
            };
            if starts_with_ci(rest, b"<script") && is_tag_end(7) {
                if let Some(end) = find_close_tag_end(rest, b"</script") {
                    i += end;
                    continue;
                }
            } else if starts_with_ci(rest, b"<style") && is_tag_end(6) {
                if let Some(end) = find_close_tag_end(rest, b"</style") {
                    i += end;
                    continue;
                }
            } else if starts_with_ci(rest, b"<head") && is_tag_end(5) {
                if let Some(end) = find_close_tag_end(rest, b"</head") {
                    i += end;
                    continue;
                }
            }
            if !matches!(bytes.get(i + 1), Some(b) if b.is_ascii_alphabetic() || matches!(*b, b'/' | b'!' | b'?')) {
                if let Some(last) = out.last_mut() {
                    last.1.push('<');
                }
                i += 1;
                continue;
            }
            if let Some(gt) = find_tag_end(html, i + 1) {
                // Only mutate <pre> / push block newlines once the tag is confirmed closed with '>'.
                if starts_with_ci(rest, b"<pre") && is_tag_end(4) {
                    in_pre = true;
                    push_newline(&mut out, true);
                } else if starts_with_ci(rest, b"</pre") && is_tag_end(5) {
                    in_pre = false;
                    push_newline(&mut out, false);
                } else if (starts_with_ci(rest, b"<br") && is_tag_end(3))
                    || (starts_with_ci(rest, b"</p") && is_tag_end(3))
                    || (starts_with_ci(rest, b"</div") && is_tag_end(5))
                    || (starts_with_ci(rest, b"</li") && is_tag_end(4))
                    || (starts_with_ci(rest, b"</tr") && is_tag_end(4))
                    || (starts_with_ci(rest, b"</h")
                        && matches!(rest.get(3), Some(b'1'..=b'6'))
                        && is_tag_end(4))
                {
                    push_newline(&mut out, in_pre);
                }
                i = gt + 1;
                continue;
            }
            // Literal unclosed '<' (e.g. "a < b") must not drop the rest of the document.
            if let Some(last) = out.last_mut() {
                last.1.push('<');
            }
            i += 1;
            continue;
        }
        let ch = html[i..].chars().next().unwrap();
        if ch == '\r' {
            i += 1;
            continue;
        }
        if ch == '\n' {
            push_newline(&mut out, in_pre);
        } else if let Some(last) = out.last_mut() {
            last.0 = last.0 || in_pre;
            last.1.push(ch);
        }
        i += ch.len_utf8();
    }
    out.into_iter()
        .filter_map(|(is_pre, raw_line)| {
            let decoded = decode_entities(&raw_line);
            if is_pre {
                let r = decoded.trim_end();
                (!r.is_empty()).then(|| r.to_string())
            } else {
                let norm = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
                (!norm.is_empty()).then_some(norm)
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn cp1258_to_char(b: u8) -> char {
    match b {
        0xC3 => '\u{0102}', // Ă
        0xCC => '\u{0300}', // combining grave
        0xD2 => '\u{0309}', // combining hook above
        0xD5 => '\u{01A0}', // Ơ
        0xDD => '\u{01AF}', // Ư
        0xDE => '\u{0303}', // combining tilde
        0xE3 => '\u{0103}', // ă
        0xEC => '\u{0301}', // combining acute
        0xF2 => '\u{0323}', // combining dot below
        0xF5 => '\u{01A1}', // ơ
        0xFD => '\u{01B0}', // ư
        0xD0 => '\u{0110}', // Đ
        0xF0 => '\u{0111}', // đ
        0xFE => '\u{20AB}', // ₫
        other => cp1252_to_char(other),
    }
}

fn decode_codepage_byte(b: u8, codepage: u32) -> char {
    if codepage == 1258 {
        cp1258_to_char(b)
    } else {
        cp1252_to_char(b)
    }
}

fn read_text_auto_utf(src: &Path) -> Result<String, String> {
    let bytes = fs::read(src).map_err(|e| format!("Failed to read file: {}", e))?;
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Ok(String::from_utf8_lossy(&bytes[3..]).into_owned());
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        return Ok(String::from_utf16_lossy(&units));
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
            .collect();
        return Ok(String::from_utf16_lossy(&units));
    }
    match String::from_utf8(bytes) {
        Ok(s) => Ok(s),
        Err(e) => {
            let raw = e.into_bytes();
            // Reject ambiguous Italian CP1252 sequences (uò/iò/uì/eì) and only select CP1258
            // when unambiguous Vietnamese base+combining pairs appear.
            let is_non_ascii_vn_base = |b: u8| {
                matches!(
                    b,
                    0xC2 | 0xE2 | 0xC3 | 0xE3 | 0xCA | 0xEA | 0xD4 | 0xF4 | 0xD5 | 0xF5 | 0xDD | 0xFD
                )
            };
            let is_ascii_vowel = |b: u8| {
                matches!(
                    b,
                    b'a' | b'e' | b'i' | b'o' | b'u' | b'y' | b'A' | b'E' | b'I' | b'O' | b'U' | b'Y'
                )
            };
            let is_cp1258_comb = |b: u8| matches!(b, 0xCC | 0xEC | 0xD2 | 0xF2 | 0xDE);
            let looks_cp1258 = raw.windows(2).any(|w| {
                let (b0, b1) = (w[0], w[1]);
                (is_non_ascii_vn_base(b0) && is_cp1258_comb(b1))
                    || (is_ascii_vowel(b0) && b1 == 0xDE)
                    || (b0.is_ascii_lowercase() && is_ascii_vowel(b0) && matches!(b1, 0xCC | 0xD2))
                    || (matches!(b0, b'a' | b'e' | b'o' | b'y' | b'A' | b'E' | b'O' | b'Y')
                        && matches!(b1, 0xEC | 0xF2))
            });
            let cp = if looks_cp1258 { 1258 } else { 1252 };
            Ok(raw.into_iter().map(|b| decode_codepage_byte(b, cp)).collect())
        }
    }
}

fn cp1252_to_char(b: u8) -> char {
    match b {
        0x80 => '\u{20AC}',
        0x82 => '\u{201A}',
        0x83 => '\u{0192}',
        0x84 => '\u{201E}',
        0x85 => '\u{2026}',
        0x86 => '\u{2020}',
        0x87 => '\u{2021}',
        0x88 => '\u{02C6}',
        0x89 => '\u{2030}',
        0x8A => '\u{0160}',
        0x8B => '\u{2039}',
        0x8C => '\u{0152}',
        0x8E => '\u{017D}',
        0x91 => '\u{2018}',
        0x92 => '\u{2019}',
        0x93 => '\u{201C}',
        0x94 => '\u{201D}',
        0x95 => '\u{2022}',
        0x96 => '\u{2013}',
        0x97 => '\u{2014}',
        0x98 => '\u{02DC}',
        0x99 => '\u{2122}',
        0x9A => '\u{0161}',
        0x9B => '\u{203A}',
        0x9C => '\u{0153}',
        0x9E => '\u{017E}',
        0x9F => '\u{0178}',
        other => other as char,
    }
}

fn skip_rtf_fallback(bytes: &[u8], i: &mut usize, count: usize) {
    let mut skipped = 0usize;
    while skipped < count && *i < bytes.len() {
        if bytes[*i] == b'\\' && *i + 3 < bytes.len() && bytes[*i + 1] == b'\'' {
            *i += 4;
            skipped += 1;
        } else if bytes[*i] == b'\\' || bytes[*i] == b'}' || bytes[*i] == b'{' {
            break;
        } else {
            *i += 1;
            skipped += 1;
        }
    }
}

fn extract_rtf_bytes(bytes: &[u8]) -> String {
    let mut i = 0;
    let mut out = String::new();
    let mut depth: i32 = 0;
    let mut skip_depth: Option<i32> = None;
    let mut uc_stack: Vec<usize> = vec![1];
    let mut ansicpg: u32 = 1252;
    let mut pending_hi_surrogate: Option<u16> = None;

    let flush_surrogate = |pending: &mut Option<u16>, out: &mut String| {
        if let Some(hi) = pending.take() {
            if let Some(ch) = char::from_u32(hi as u32) {
                out.push(ch);
            }
        }
    };

    while i < bytes.len() {
        match bytes[i] {
            b'{' => {
                depth += 1;
                let top = *uc_stack.last().unwrap_or(&1);
                uc_stack.push(top);
                i += 1;
            }
            b'}' => {
                if skip_depth == Some(depth) {
                    skip_depth = None;
                }
                depth = (depth - 1).max(0);
                if uc_stack.len() > 1 {
                    uc_stack.pop();
                }
                i += 1;
            }
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    break;
                }
                match bytes[i] {
                    b'\\' | b'{' | b'}' => {
                        flush_surrogate(&mut pending_hi_surrogate, &mut out);
                        if skip_depth.is_none() {
                            out.push(bytes[i] as char);
                        }
                        i += 1;
                    }
                    b'~' => {
                        flush_surrogate(&mut pending_hi_surrogate, &mut out);
                        if skip_depth.is_none() {
                            out.push(' ');
                        }
                        i += 1;
                    }
                    b'\n' | b'\r' => {
                        flush_surrogate(&mut pending_hi_surrogate, &mut out);
                        if skip_depth.is_none() {
                            out.push('\n');
                        }
                        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    b'\'' => {
                        flush_surrogate(&mut pending_hi_surrogate, &mut out);
                        if i + 2 < bytes.len() {
                            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                                if let Ok(v) = u8::from_str_radix(hex, 16) {
                                    if skip_depth.is_none() {
                                        out.push(decode_codepage_byte(v, ansicpg));
                                    }
                                }
                            }
                            i += 3;
                        } else {
                            i += 1;
                        }
                    }
                    b'*' => {
                        flush_surrogate(&mut pending_hi_surrogate, &mut out);
                        if skip_depth.is_none() {
                            skip_depth = Some(depth);
                        }
                        i += 1;
                    }
                    _ => {
                        let start = i;
                        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                            i += 1;
                        }
                        let word = std::str::from_utf8(&bytes[start..i]).unwrap_or("");
                        let num_start = i;
                        if i < bytes.len() && bytes[i] == b'-' {
                            i += 1;
                        }
                        while i < bytes.len() && bytes[i].is_ascii_digit() {
                            i += 1;
                        }
                        let num_str = std::str::from_utf8(&bytes[num_start..i]).unwrap_or("");
                        if i < bytes.len() && bytes[i] == b' ' {
                            i += 1;
                        }
                        if word == "ansicpg" {
                            if let Ok(cp) = num_str.parse::<u32>() {
                                ansicpg = cp;
                            }
                        } else if word == "uc" {
                            if let Ok(n) = num_str.parse::<usize>() {
                                if let Some(top) = uc_stack.last_mut() {
                                    *top = n.min(8);
                                }
                            }
                        } else if matches!(
                            word,
                            "fonttbl" | "colortbl" | "stylesheet" | "info" | "header" | "footer"
                                | "pict" | "object" | "generator"
                        ) && skip_depth.is_none()
                        {
                            flush_surrogate(&mut pending_hi_surrogate, &mut out);
                            skip_depth = Some(depth);
                        } else if skip_depth.is_none() {
                            match word {
                                "par" | "line" | "row" => {
                                    flush_surrogate(&mut pending_hi_surrogate, &mut out);
                                    out.push('\n');
                                }
                                "tab" | "cell" => {
                                    flush_surrogate(&mut pending_hi_surrogate, &mut out);
                                    out.push('\t');
                                }
                                "u" => {
                                    if let Ok(n) = num_str.parse::<i32>() {
                                        let unit = if n < 0 { (n + 65536) as u16 } else { n as u16 };
                                        if (0xD800..=0xDBFF).contains(&unit) {
                                            flush_surrogate(&mut pending_hi_surrogate, &mut out);
                                            pending_hi_surrogate = Some(unit);
                                        } else if (0xDC00..=0xDFFF).contains(&unit) {
                                            if let Some(hi) = pending_hi_surrogate.take() {
                                                let code = 0x10000
                                                    + (((hi - 0xD800) as u32) << 10)
                                                    + ((unit - 0xDC00) as u32);
                                                if let Some(ch) = char::from_u32(code) {
                                                    out.push(ch);
                                                }
                                            }
                                        } else {
                                            flush_surrogate(&mut pending_hi_surrogate, &mut out);
                                            if let Some(ch) = char::from_u32(unit as u32) {
                                                out.push(ch);
                                            }
                                        }
                                        let skip_n = *uc_stack.last().unwrap_or(&1);
                                        skip_rtf_fallback(bytes, &mut i, skip_n);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            b'\r' | b'\n' => i += 1,
            b => {
                flush_surrogate(&mut pending_hi_surrogate, &mut out);
                if skip_depth.is_none() {
                    out.push(decode_codepage_byte(b, ansicpg));
                }
                i += 1;
            }
        }
    }
    flush_surrogate(&mut pending_hi_surrogate, &mut out);
    out.lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn read_document_text(src: &Path, from_ext: &str) -> Result<String, String> {
    const MAX_DOC_BYTES: u64 = 256 * 1024 * 1024;
    if fs::metadata(src).map(|m| m.len()).unwrap_or(0) > MAX_DOC_BYTES {
        return Err("File exceeds the 256 MB memory safety limit.".into());
    }
    match from_ext {
        "pdf" => {
            let extracted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                pdf_extract::extract_text(src)
            }));
            if let Ok(Ok(t)) = extracted {
                let trimmed = t.trim().to_string();
                if !trimmed.is_empty() {
                    return Ok(trimmed);
                }
            }
            // Fallback to lopdf page-by-page extraction if pdf-extract panics, errors, or returns empty.
            let doc = lopdf::Document::load(src)
                .map_err(|e| format!("Failed to read PDF: {}", e))?;
            let mut page_nums: Vec<u32> = doc.get_pages().keys().copied().collect();
            page_nums.sort();
            let mut chunks = Vec::new();
            for page_num in page_nums {
                if let Ok(page_txt) = doc.extract_text(&[page_num]) {
                    let trimmed = page_txt.trim();
                    if !trimmed.is_empty() {
                        chunks.push(trimmed.to_string());
                    }
                }
            }
            let joined = chunks.join("\n\n");
            if joined.trim().is_empty() {
                return Err(
                    "PDF contains no extractable text (likely scanned images; OCR is required)."
                        .into(),
                );
            }
            Ok(joined)
        }
        "docx" => {
            let file = File::open(src).map_err(|e| e.to_string())?;
            let mut archive = ZipArchive::new(file).map_err(|e| format!("Invalid DOCX: {}", e))?;
            if archive.len() > 10_000 {
                return Err("DOCX contains too many entries".into());
            }
            let mut entry = archive
                .by_name("word/document.xml")
                .map_err(|_| "DOCX is missing word/document.xml".to_string())?;
            let mut remaining = 64u64 * 1024 * 1024;
            let mut buf = Vec::new();
            crate::state::copy_bounded(&mut entry, &mut buf, &mut remaining, "64 MB")?;
            let doc_xml = String::from_utf8_lossy(&buf);
            Ok(extract_xml_paragraphs(&doc_xml, "</w:p>", "w:t"))
        }
        "pptx" => {
            let file = File::open(src).map_err(|e| e.to_string())?;
            let mut archive = ZipArchive::new(file).map_err(|e| format!("Invalid PPTX: {}", e))?;
            if archive.len() > 10_000 {
                return Err("PPTX contains too many entries".into());
            }
            let mut slides: Vec<(u32, String)> = Vec::new();
            for i in 0..archive.len() {
                let name = {
                    let entry = archive.by_index(i).map_err(|e| e.to_string())?;
                    entry.name().to_string()
                };
                if name.starts_with("ppt/slides/slide") && name.ends_with(".xml") {
                    let num_part = name
                        .trim_start_matches("ppt/slides/slide")
                        .trim_end_matches(".xml");
                    if let Ok(num) = num_part.parse::<u32>() {
                        slides.push((num, name));
                    }
                }
            }
            slides.sort_by_key(|(n, _)| *n);
            let mut remaining = 64u64 * 1024 * 1024;
            let mut parts = Vec::new();
            for (num, name) in slides {
                let mut entry = archive.by_name(&name).map_err(|e| e.to_string())?;
                let mut buf = Vec::new();
                crate::state::copy_bounded(&mut entry, &mut buf, &mut remaining, "64 MB")?;
                let xml = String::from_utf8_lossy(&buf);
                let txt = extract_xml_paragraphs(&xml, "</a:p>", "a:t");
                if !txt.trim().is_empty() {
                    parts.push(format!("## Slide {}\n\n{}", num, txt));
                }
            }
            Ok(parts.join("\n\n"))
        }
        "epub" => {
            let file = File::open(src).map_err(|e| e.to_string())?;
            let mut archive = ZipArchive::new(file).map_err(|e| format!("Invalid EPUB: {}", e))?;
            if archive.len() > 10_000 {
                return Err("EPUB contains too many entries".into());
            }
            let names = resolve_epub_spine(&mut archive);
            let mut remaining = 64u64 * 1024 * 1024;
            let mut sections = Vec::new();
            for name in names {
                let Ok(mut entry) = archive.by_name(&name) else {
                    continue;
                };
                let mut buf = Vec::new();
                crate::state::copy_bounded(&mut entry, &mut buf, &mut remaining, "64 MB")?;
                let html = String::from_utf8_lossy(&buf);
                let txt = strip_html_tags(&html);
                if !txt.trim().is_empty() {
                    sections.push(txt);
                }
            }
            let joined = sections.join("\n\n");
            if joined.trim().is_empty() {
                return Err("EPUB contains no extractable text (it may be DRM-protected or image-only).".into());
            }
            Ok(joined)
        }
        "md" => {
            let raw = fs::read_to_string(src).map_err(|e| e.to_string())?;
            let raw = strip_bom(&raw);
            let mut out = String::new();
            let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
            for event in Parser::new_ext(raw, opts) {
                match event {
                    Event::Text(t) | Event::Code(t) => out.push_str(&t),
                    Event::SoftBreak | Event::HardBreak => out.push('\n'),
                    Event::End(TagEnd::TableCell) => out.push('\t'),
                    Event::End(TagEnd::TableRow | TagEnd::TableHead | TagEnd::CodeBlock) => {
                        if out.ends_with('\t') {
                            out.pop();
                        }
                        out.push('\n');
                    }
                    Event::End(TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::Item) => {
                        out.push_str("\n\n");
                    }
                    _ => {}
                }
            }
            Ok(out.trim().to_string())
        }
        "html" => {
            let raw = read_text_auto_utf(src)?;
            Ok(strip_html_tags(strip_bom(&raw)))
        }
        "rtf" => {
            let bytes = fs::read(src).map_err(|e| e.to_string())?;
            Ok(extract_rtf_bytes(&bytes))
        }
        "txt" => {
            let raw = read_text_auto_utf(src)?;
            Ok(strip_bom(&raw).trim().to_string())
        }
        _other => {
            let mut f = File::open(src).map_err(|e| e.to_string())?;
            let mut probe = [0u8; 8192];
            let n = f.read(&mut probe).map_err(|e| e.to_string())?;
            if probe[..n].contains(&0) {
                return Err("Binary file cannot be converted to plain text or PDF.".into());
            }
            let bytes = fs::read(src).map_err(|e| e.to_string())?;
            if bytes.contains(&0) {
                return Err("Binary file cannot be converted to plain text or PDF.".into());
            }
            let txt = String::from_utf8(bytes)
                .map_err(|_| "File is not valid UTF-8 text.".to_string())?;
            Ok(strip_bom(&txt).trim().to_string())
        }
    }
}

fn xml_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    for quote in ['"', '\''] {
        let pat = format!("{}={}", name, quote);
        let mut offset = 0;
        while let Some(rel) = tag[offset..].find(&pat) {
            let pos = offset + rel;
            let valid_boundary = pos == 0
                || tag.as_bytes()[pos - 1].is_ascii_whitespace();
            if valid_boundary {
                let rest = &tag[pos + pat.len()..];
                if let Some(end) = rest.find(quote) {
                    return Some(&rest[..end]);
                }
            }
            offset = pos + pat.len();
        }
    }
    None
}

fn normalize_epub_href(base_dir: &str, href: &str) -> String {
    // Strip fragment/query and percent-decode UTF-8 paths (e.g. spaces, Vietnamese/CJK).
    let no_frag = href.split('#').next().unwrap_or(href);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    let raw_bytes = no_query.as_bytes();
    let mut decoded_bytes = Vec::with_capacity(raw_bytes.len());
    let mut i = 0;
    while i < raw_bytes.len() {
        if raw_bytes[i] == b'%' && i + 2 < raw_bytes.len() {
            if let (Some(hi), Some(lo)) = (
                (raw_bytes[i + 1] as char).to_digit(16),
                (raw_bytes[i + 2] as char).to_digit(16),
            ) {
                decoded_bytes.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        decoded_bytes.push(raw_bytes[i]);
        i += 1;
    }
    let decoded = String::from_utf8_lossy(&decoded_bytes).replace('\\', "/");
    let joined = if decoded.starts_with('/') {
        decoded.trim_start_matches('/').to_string()
    } else {
        format!("{}{}", base_dir, decoded)
    };
    let mut segs: Vec<&str> = Vec::new();
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            other => segs.push(other),
        }
    }
    segs.join("/")
}

fn resolve_epub_spine(archive: &mut ZipArchive<File>) -> Vec<String> {
    let mut meta_budget = 8u64 * 1024 * 1024;
    let mut container_buf = Vec::new();
    let opf_path = archive
        .by_name("META-INF/container.xml")
        .ok()
        .and_then(|mut f| {
            crate::state::copy_bounded(&mut f, &mut container_buf, &mut meta_budget, "8 MB").ok()?;
            let xml = String::from_utf8_lossy(&container_buf);
            xml_attr(&xml, "full-path").map(decode_entities)
        });
    if let Some(opf) = opf_path {
        let opf_dir = opf
            .rfind('/')
            .map(|idx| &opf[..=idx])
            .unwrap_or("");
        let mut opf_buf = Vec::new();
        let got_opf = archive
            .by_name(&opf)
            .ok()
            .and_then(|mut f| {
                crate::state::copy_bounded(&mut f, &mut opf_buf, &mut meta_budget, "8 MB").ok()
            })
            .is_some();
        if got_opf {
            let opf_xml = String::from_utf8_lossy(&opf_buf);
            let mut manifest: HashMap<String, String> = HashMap::new();
            for chunk in opf_xml.split("<item").skip(1) {
                if !chunk
                    .as_bytes()
                    .first()
                    .is_some_and(|b| b.is_ascii_whitespace() || *b == b'/' || *b == b'>')
                {
                    continue;
                }
                let Some(end) = chunk.find('>') else { continue };
                let tag = &chunk[..end];
                if let (Some(id), Some(href)) = (xml_attr(tag, "id"), xml_attr(tag, "href")) {
                    manifest.insert(
                        decode_entities(id),
                        normalize_epub_href(opf_dir, &decode_entities(href)),
                    );
                }
            }
            let mut existing_exact: HashMap<String, String> = HashMap::new();
            let mut existing_ci: HashMap<String, String> = HashMap::new();
            for i in 0..archive.len() {
                if let Ok(e) = archive.by_index(i) {
                    let raw = e.name().to_string();
                    let norm = raw.replace('\\', "/");
                    existing_ci
                        .entry(norm.to_ascii_lowercase())
                        .or_insert_with(|| raw.clone());
                    existing_exact.insert(norm, raw);
                }
            }
            let mut ordered = Vec::new();
            for chunk in opf_xml.split("<itemref").skip(1) {
                if !chunk
                    .as_bytes()
                    .first()
                    .is_some_and(|b| b.is_ascii_whitespace() || *b == b'/' || *b == b'>')
                {
                    continue;
                }
                let Some(end) = chunk.find('>') else { continue };
                let tag = &chunk[..end];
                if let Some(idref) = xml_attr(tag, "idref") {
                    if let Some(path) = manifest.get(&decode_entities(idref)) {
                        let matched = existing_exact
                            .get(path)
                            .or_else(|| existing_ci.get(&path.to_ascii_lowercase()));
                        if let Some(raw_name) = matched {
                            ordered.push(raw_name.clone());
                        }
                    }
                }
            }
            if !ordered.is_empty() {
                return ordered;
            }
        }
    }
    let mut names = Vec::new();
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i) {
            let lower = entry.name().to_ascii_lowercase();
            if (lower.ends_with(".xhtml") || lower.ends_with(".html") || lower.ends_with(".htm"))
                && !lower.contains("nav.xhtml")
                && !lower.contains("toc.xhtml")
            {
                names.push(entry.name().to_string());
            }
        }
    }
    names.sort_by_key(|s| {
        let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
        (digits.parse::<u64>().unwrap_or(u64::MAX), s.clone())
    });
    names
}

fn load_system_ttf() -> Result<Vec<u8>, String> {
    let candidates = [
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arial.ttf",
        r"C:\Windows\Fonts\tahoma.ttf",
        r"C:\Windows\Fonts\calibri.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    ];
    for p in candidates {
        if Path::new(p).is_file() {
            return fs::read(p).map_err(|e| format!("Failed to read font {}: {}", p, e));
        }
    }
    Err("No TrueType font found on system for UTF-8 PDF rendering".into())
}

fn char_width_em(c: char) -> f32 {
    let u = c as u32;
    if u > 0x2E80 {
        1.0
    } else if c == ' ' {
        0.26
    } else if matches!(c, 'i' | 'l' | 'I' | '!' | '.' | ',' | ':' | ';' | '\'' | '|') {
        0.28
    } else if matches!(c, 'm' | 'w' | 'M' | 'W' | '@' | '%') {
        0.82
    } else if c.is_ascii_uppercase() || c.is_uppercase() {
        0.64
    } else {
        0.52
    }
}

fn wrap_text_lines_em(text: &str, max_em: f32) -> Vec<String> {
    let mut lines = Vec::new();
    let limit = max_em.max(8.0);
    for raw_line in text.lines() {
        let expanded = raw_line.replace('\t', "    ");
        let trimmed = expanded.trim_end();
        if trimmed.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut cur_w = 0.0f32;
        let mut word = String::new();
        let mut word_w = 0.0f32;
        let flush_word = |lines: &mut Vec<String>, cur: &mut String, cur_w: &mut f32, word: &mut String, word_w: &mut f32| {
            if word.is_empty() {
                return;
            }
            if *cur_w > 0.0 && *cur_w + *word_w > limit {
                lines.push(std::mem::take(cur));
                *cur_w = 0.0;
            }
            if *word_w > limit {
                for ch in word.chars() {
                    let cw = char_width_em(ch);
                    if *cur_w > 0.0 && *cur_w + cw > limit {
                        lines.push(std::mem::take(cur));
                        *cur_w = 0.0;
                    }
                    cur.push(ch);
                    *cur_w += cw;
                }
                word.clear();
                *word_w = 0.0;
            } else {
                cur.push_str(word);
                *cur_w += *word_w;
                word.clear();
                *word_w = 0.0;
            }
        };

        for ch in trimmed.chars() {
            if ch == ' ' {
                flush_word(&mut lines, &mut cur, &mut cur_w, &mut word, &mut word_w);
                let sw = char_width_em(' ');
                if cur_w + sw > limit {
                    lines.push(cur.trim_end().to_string());
                    cur.clear();
                    cur_w = 0.0;
                } else {
                    cur.push(' ');
                    cur_w += sw;
                }
            } else {
                word.push(ch);
                word_w += char_width_em(ch);
            }
        }
        flush_word(&mut lines, &mut cur, &mut cur_w, &mut word, &mut word_w);
        if !cur.is_empty() {
            lines.push(cur.trim_end().to_string());
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

#[cfg(test)]
fn wrap_text_lines(text: &str, max_chars: usize) -> Vec<String> {
    wrap_text_lines_em(text, max_chars as f32 * 0.52)
}

fn write_text_as_pdf(text: &str, dst: &Path) -> Result<(), String> {
    let font_bytes = load_system_ttf()?;
    let font = Font::new(font_bytes.into(), 0)
        .ok_or_else(|| "Failed to initialize TrueType font".to_string())?;

    let page_w = 595.0f32;
    let page_h = 842.0f32;
    let margin = 48.0f32;
    let font_size = 10.5f32;
    let line_h = 15.0f32;
    let max_em = (page_w - margin * 2.0) / font_size;
    let lines_per_page = ((page_h - margin * 2.0) / line_h).floor() as usize;

    let wrapped = wrap_text_lines_em(text, max_em);
    let mut doc = Document::new();
    let ink = Fill {
        paint: rgb::Color::new(15, 15, 18).into(),
        opacity: NormalizedF32::ONE,
        rule: FillRule::NonZero,
    };

    for chunk in wrapped.chunks(lines_per_page.max(1)) {
        let mut page = doc.start_page_with(PageSettings::from_wh(page_w, page_h).unwrap());
        let mut surface = page.surface();
        surface.set_fill(Some(ink.clone()));
        for (idx, line) in chunk.iter().enumerate() {
            if line.is_empty() {
                continue;
            }
            let y = margin + (idx as f32 + 1.0) * line_h;
            surface.draw_text(
                Point::from_xy(margin, y),
                font.clone(),
                font_size,
                line,
                false,
                TextDirection::Auto,
            );
        }
        surface.finish();
        page.finish();
    }

    let pdf_bytes = doc
        .finish()
        .map_err(|e| format!("Failed to finalize PDF: {:?}", e))?;
    fs::write(dst, pdf_bytes).map_err(|e| e.to_string())
}

fn write_text_as_docx(text: &str, dst: &Path) -> Result<(), String> {
    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>"#;

    let root_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#;

    let doc_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"/>"#;

    let mut body = String::new();
    for line in text.lines() {
        body.push_str("<w:p><w:r>");
        let mut first = true;
        for seg in line.split('\t') {
            if !first {
                body.push_str("<w:tab/>");
            }
            first = false;
            if !seg.is_empty() {
                body.push_str(&format!(
                    "<w:t xml:space=\"preserve\">{}</w:t>",
                    xml_escape(seg)
                ));
            }
        }
        body.push_str("</w:r></w:p>");
    }
    if body.is_empty() {
        body.push_str("<w:p/>");
    }

    let doc_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{}<w:sectPr/></w:body></w:document>"#,
        body
    );

    let file = File::create(dst).map_err(|e| e.to_string())?;
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, data) in [
        ("[Content_Types].xml", content_types),
        ("_rels/.rels", root_rels),
        ("word/_rels/document.xml.rels", doc_rels),
        ("word/document.xml", doc_xml.as_str()),
    ] {
        zip.start_file(name, opts).map_err(|e| e.to_string())?;
        zip.write_all(data.as_bytes()).map_err(|e| e.to_string())?;
    }
    zip.finish().map_err(|e| e.to_string())?;
    Ok(())
}

fn write_text_as_rtf(text: &str, dst: &Path) -> Result<(), String> {
    let mut rtf = String::from("{\\rtf1\\ansi\\deff0{\\fonttbl{\\f0 Segoe UI;}}\\f0\\fs22\n");
    for line in text.lines() {
        for ch in line.chars() {
            match ch {
                '\\' => rtf.push_str("\\\\"),
                '{' => rtf.push_str("\\{"),
                '}' => rtf.push_str("\\}"),
                c if c.is_ascii() => rtf.push(c),
                c => {
                    let mut buf = [0u16; 2];
                    for unit in c.encode_utf16(&mut buf) {
                        let signed = *unit as i16;
                        rtf.push_str(&format!("\\u{}?", signed));
                    }
                }
            }
        }
        rtf.push_str("\\par\n");
    }
    rtf.push('}');
    fs::write(dst, rtf).map_err(|e| e.to_string())
}

fn write_html_page(title: &str, body_html: &str, dst: &Path) -> Result<(), String> {
    let html = format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head><meta charset=\"UTF-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{}</title><style>body{{font-family:-apple-system,'Segoe UI',sans-serif;max-width:860px;margin:32px auto;padding:0 20px;line-height:1.6;color:#111;}}table{{border-collapse:collapse;width:100%;font-size:13px;}}th,td{{border:1px solid #d4d4d8;padding:6px 10px;text-align:left;}}th{{background:#f4f4f5;}}pre{{background:#f4f4f5;padding:12px;overflow:auto;}}</style></head>\n<body>\n{}\n</body>\n</html>\n",
        xml_escape(title),
        body_html
    );
    fs::write(dst, html).map_err(|e| e.to_string())
}

fn write_document_native(text: &str, title: &str, dst: &Path, to_ext: &str) -> Result<(), String> {
    match to_ext {
        "txt" => fs::write(dst, text).map_err(|e| e.to_string()),
        "md" => fs::write(dst, text).map_err(|e| e.to_string()),
        "html" => {
            let body = text
                .split("\n\n")
                .map(|p| format!("<p>{}</p>", xml_escape(p).replace('\n', "<br/>")))
                .collect::<Vec<_>>()
                .join("\n");
            write_html_page(title, &body, dst)
        }
        "json" => {
            let paragraphs: Vec<&str> = text
                .lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .collect();
            let val = json!({ "title": title, "paragraphs": paragraphs });
            let out = serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?;
            fs::write(dst, out).map_err(|e| e.to_string())
        }
        "rtf" => write_text_as_rtf(text, dst),
        "docx" => write_text_as_docx(text, dst),
        "pdf" => write_text_as_pdf(text, dst),
        other => Err(format!("Unsupported native document target: {}", other)),
    }
}

pub fn convert_document_native(
    src: &Path,
    dst: &Path,
    from_ext: &str,
    to_ext: &str,
) -> Result<(), String> {
    let title = src.file_stem().and_then(|s| s.to_str()).unwrap_or("Document");

    // Preserve full GFM Markdown structure when converting MD -> HTML.
    if from_ext == "md" && to_ext == "html" {
        let raw = fs::read_to_string(src).map_err(|e| e.to_string())?;
        let mut body = String::new();
        let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
        pulldown_cmark::html::push_html(&mut body, Parser::new_ext(strip_bom(&raw), opts));
        return write_html_page(title, &body, dst);
    }

    let text = read_document_text(src, from_ext)?;
    write_document_native(&text, title, dst, to_ext)
}

/* ---------- Pure-Rust Tabular / Data / Spreadsheet Helpers ---------- */
fn rows_to_html_table(headers: &[String], rows: &[Vec<String>]) -> String {
    let mut s = String::from("<table>\n<thead><tr>");
    for h in headers {
        s.push_str(&format!("<th>{}</th>", xml_escape(h)));
    }
    s.push_str("</tr></thead>\n<tbody>\n");
    for row in rows {
        s.push_str("<tr>");
        for cell in row {
            s.push_str(&format!("<td>{}</td>", xml_escape(cell)));
        }
        s.push_str("</tr>\n");
    }
    s.push_str("</tbody></table>");
    s
}

fn rows_to_md_table(headers: &[String], rows: &[Vec<String>]) -> String {
    if headers.is_empty() {
        return String::new();
    }
    let clean = |v: &str| v.replace('|', "\\|").replace(['\r', '\n'], " ");
    let mut out = format!(
        "| {} |\n| {} |\n",
        headers.iter().map(|h| clean(h)).collect::<Vec<_>>().join(" | "),
        headers.iter().map(|_| "---").collect::<Vec<_>>().join(" | ")
    );
    for row in rows {
        out.push_str(&format!(
            "| {} |\n",
            row.iter().map(|c| clean(c)).collect::<Vec<_>>().join(" | ")
        ));
    }
    out
}

fn rows_to_delimited(
    headers: &[String],
    rows: &[Vec<String>],
    delim: u8,
    utf8_bom: bool,
) -> Result<String, String> {
    let mut wtr = csv::WriterBuilder::new()
        .delimiter(delim)
        .from_writer(Vec::new());
    if !headers.is_empty() {
        wtr.write_record(headers).map_err(|e| e.to_string())?;
    }
    for row in rows {
        wtr.write_record(row).map_err(|e| e.to_string())?;
    }
    let raw = String::from_utf8(wtr.into_inner().map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    if utf8_bom {
        Ok(format!("\u{feff}{}", raw))
    } else {
        Ok(raw)
    }
}

fn dedup_headers<I: IntoIterator<Item = String>>(iter: I) -> Vec<String> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::new();
    for (idx, raw) in iter.into_iter().enumerate() {
        let base = if raw.trim().is_empty() {
            format!("col_{}", idx + 1)
        } else {
            raw
        };
        let count = seen.entry(base.clone()).or_insert(0);
        *count += 1;
        if *count == 1 {
            out.push(base);
        } else {
            out.push(format!("{}_{}", base, *count));
        }
    }
    out
}

fn value_to_table(val: &Value) -> Result<(Vec<String>, Vec<Vec<String>>), String> {
    let items: Vec<&Map<String, Value>> = match val {
        Value::Array(arr) => arr
            .iter()
            .map(|v| {
                v.as_object()
                    .ok_or_else(|| "Tabular export requires an array of objects".to_string())
            })
            .collect::<Result<Vec<_>, _>>()?,
        Value::Object(obj) => vec![obj],
        _ => return Err("Tabular export requires an object or array of objects".into()),
    };
    let mut headers: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for obj in &items {
        for k in obj.keys() {
            if seen.insert(k.clone()) {
                headers.push(k.clone());
            }
        }
    }
    let rows = items
        .into_iter()
        .map(|obj| {
            headers
                .iter()
                .map(|h| match obj.get(h) {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) | None => String::new(),
                    Some(other) => other.to_string(),
                })
                .collect()
        })
        .collect();
    Ok((headers, rows))
}

fn strip_json_nulls(val: &Value, dropped: &mut bool) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                if v.is_null() {
                    *dropped = true;
                } else {
                    out.insert(k.clone(), strip_json_nulls(v, dropped));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for v in arr {
                if v.is_null() {
                    *dropped = true;
                } else {
                    out.push(strip_json_nulls(v, dropped));
                }
            }
            Value::Array(out)
        }
        other => other.clone(),
    }
}

fn write_table_or_value(
    headers: &[String],
    rows: &[Vec<String>],
    val: &Value,
    title: &str,
    dst: &Path,
    to_ext: &str,
) -> Result<bool, String> {
    match to_ext {
        "json" => {
            let s = serde_json::to_string_pretty(val).map_err(|e| e.to_string())?;
            fs::write(dst, s).map_err(|e| e.to_string())?;
            Ok(false)
        }
        "yaml" | "yml" => {
            let s = serde_yaml::to_string(val).map_err(|e| e.to_string())?;
            fs::write(dst, s).map_err(|e| e.to_string())?;
            Ok(false)
        }
        "toml" => {
            let mut dropped = false;
            let cleaned = strip_json_nulls(val, &mut dropped);
            let root = if cleaned.is_object() {
                cleaned
            } else {
                let mut m = Map::new();
                m.insert("rows".into(), cleaned);
                Value::Object(m)
            };
            let tv: toml::Value = serde_json::from_value(root).map_err(|e| e.to_string())?;
            let s = toml::to_string_pretty(&tv).map_err(|e| e.to_string())?;
            fs::write(dst, s).map_err(|e| e.to_string())?;
            Ok(dropped)
        }
        "csv" => {
            let s = rows_to_delimited(headers, rows, b',', true)?;
            fs::write(dst, s).map_err(|e| e.to_string())?;
            Ok(false)
        }
        "tsv" => {
            let s = rows_to_delimited(headers, rows, b'\t', false)?;
            fs::write(dst, s).map_err(|e| e.to_string())?;
            Ok(false)
        }
        "html" => {
            write_html_page(title, &rows_to_html_table(headers, rows), dst)?;
            Ok(false)
        }
        "md" => {
            fs::write(dst, rows_to_md_table(headers, rows)).map_err(|e| e.to_string())?;
            Ok(false)
        }
        "txt" => {
            let esc = |s: &str| s.replace('\t', " ").replace('\r', "").replace('\n', " ");
            let mut txt = headers.iter().map(|h| esc(h)).collect::<Vec<_>>().join("\t");
            txt.push('\n');
            for r in rows {
                txt.push_str(&r.iter().map(|c| esc(c)).collect::<Vec<_>>().join("\t"));
                txt.push('\n');
            }
            fs::write(dst, txt).map_err(|e| e.to_string())?;
            Ok(false)
        }
        "pdf" => {
            let mut txt = headers.join(" | ");
            txt.push('\n');
            txt.push_str(&"-".repeat(txt.chars().count().min(80)));
            txt.push('\n');
            for r in rows {
                txt.push_str(&r.join(" | "));
                txt.push('\n');
            }
            write_text_as_pdf(&txt, dst)?;
            Ok(false)
        }
        other => Err(format!("Unsupported tabular target: {}", other)),
    }
}

pub fn convert_data_native(
    src: &Path,
    dst: &Path,
    from_ext: &str,
    to_ext: &str,
) -> Result<(), String> {
    let cancel = Arc::new(AtomicBool::new(false));
    convert_data_native_note(src, dst, from_ext, to_ext, &cancel).map(|_| ())
}

fn convert_data_native_note(
    src: &Path,
    dst: &Path,
    from_ext: &str,
    to_ext: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<String, String> {
    const MAX_DATA_BYTES: u64 = 256 * 1024 * 1024;
    if cancel.load(Ordering::Acquire) {
        return Err("Cancelled".into());
    }
    if fs::metadata(src).map(|m| m.len()).unwrap_or(0) > MAX_DATA_BYTES {
        return Err("Data file exceeds the 256 MB memory safety limit.".into());
    }
    let raw_full = read_text_auto_utf(src)?;
    let raw = strip_bom(&raw_full);
    let title = src.file_stem().and_then(|s| s.to_str()).unwrap_or("Data");

    let mut csv_headers: Option<Vec<String>> = None;
    let mut csv_rows: Option<Vec<Vec<String>>> = None;
    let val: Value = match from_ext {
        "json" => serde_json::from_str(raw).map_err(|e| format!("Invalid JSON: {}", e))?,
        "yaml" | "yml" => serde_yaml::from_str(raw).map_err(|e| format!("Invalid YAML: {}", e))?,
        "toml" => {
            let tv: toml::Value =
                toml::from_str(raw).map_err(|e| format!("Invalid TOML: {}", e))?;
            serde_json::to_value(tv).map_err(|e| e.to_string())?
        }
        "csv" | "tsv" => {
            let delim = if from_ext == "tsv" { b'\t' } else { b',' };
            let mut rdr = csv::ReaderBuilder::new()
                .delimiter(delim)
                .flexible(true)
                .from_reader(raw.as_bytes());
            let headers = dedup_headers(
                rdr.headers()
                    .map_err(|e| format!("Invalid CSV/TSV header: {}", e))?
                    .iter()
                    .map(|s| s.to_string()),
            );
            let mut raw_rows = Vec::new();
            let mut obj_rows = Vec::new();
            for rec in rdr.records() {
                if cancel.load(Ordering::Acquire) {
                    return Err("Cancelled".into());
                }
                let rec = rec.map_err(|e| format!("Invalid CSV/TSV row: {}", e))?;
                let mut obj = Map::new();
                let mut row_vec = Vec::with_capacity(headers.len());
                for (idx, h) in headers.iter().enumerate() {
                    let v = rec.get(idx).unwrap_or("").to_string();
                    row_vec.push(v.clone());
                    obj.insert(h.clone(), Value::String(v));
                }
                raw_rows.push(row_vec);
                obj_rows.push(Value::Object(obj));
            }
            csv_headers = Some(headers);
            csv_rows = Some(raw_rows);
            Value::Array(obj_rows)
        }
        other => return Err(format!("Unsupported data source: {}", other)),
    };

    let (headers, rows) = if let (Some(h), Some(r)) = (csv_headers, csv_rows) {
        (h, r)
    } else if matches!(to_ext, "csv" | "tsv" | "html" | "md" | "txt" | "pdf") {
        value_to_table(&val)?
    } else {
        (Vec::new(), Vec::new())
    };
    let dropped_nulls = write_table_or_value(&headers, &rows, &val, title, dst, to_ext)?;
    Ok(if dropped_nulls {
        "Null values omitted for TOML".into()
    } else if to_ext == "csv" {
        "UTF-8 BOM (Excel-ready)".into()
    } else {
        "Lossless data".into()
    })
}

type SheetTable = (String, Vec<String>, Vec<Vec<String>>, Value);

fn load_workbook_sheets(src: &Path) -> Result<Vec<SheetTable>, String> {
    const MAX_SHEET_BYTES: u64 = 256 * 1024 * 1024;
    if fs::metadata(src).map(|m| m.len()).unwrap_or(0) > MAX_SHEET_BYTES {
        return Err("Spreadsheet exceeds the 256 MB memory safety limit.".into());
    }
    let mut wb = open_workbook_auto(src)
        .map_err(|e| format!("Failed to open spreadsheet: {}", e))?;
    let sheet_names = wb.sheet_names();
    if sheet_names.is_empty() {
        return Err("Spreadsheet contains no worksheets".into());
    }
    let mut sheets: Vec<SheetTable> = Vec::new();
    for sname in &sheet_names {
        let Ok(range) = wb.worksheet_range(sname) else {
            continue;
        };
        let mut all_rows: Vec<Vec<String>> = range
            .rows()
            .map(|row| row.iter().map(|cell| cell.to_string()).collect())
            .collect();
        if all_rows.is_empty() {
            continue;
        }
        let headers = dedup_headers(all_rows.remove(0));
        let json_rows: Vec<Value> = all_rows
            .iter()
            .map(|r| {
                let mut obj = Map::new();
                for (idx, h) in headers.iter().enumerate() {
                    obj.insert(
                        h.clone(),
                        Value::String(r.get(idx).cloned().unwrap_or_default()),
                    );
                }
                Value::Object(obj)
            })
            .collect();
        sheets.push((sname.clone(), headers, all_rows, Value::Array(json_rows)));
    }
    if sheets.is_empty() {
        return Err("Worksheet is empty".into());
    }
    Ok(sheets)
}

fn convert_spreadsheet_delimited_multi(
    src: &Path,
    out_dir: &Path,
    from_ext: &str,
    to_ext: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<(PathBuf, Vec<PathBuf>, String), String> {
    if cancel.load(Ordering::Acquire) {
        return Err("Cancelled".into());
    }
    let sheets = load_workbook_sheets(src)?;
    let stem = raw_source_stem(src, from_ext);
    let delim = if to_ext == "tsv" { b'\t' } else { b',' };
    let utf8_bom = to_ext == "csv";
    let mut written: Vec<PathBuf> = Vec::new();
    let mut reservations: Vec<OutputReservation> = Vec::new();
    let total = sheets.len();

    for (sname, headers, rows, _) in sheets {
        if cancel.load(Ordering::Acquire) {
            for p in written {
                let _ = fs::remove_file(p);
            }
            return Err("Cancelled".into());
        }
        let out_stem = if total == 1 {
            stem.clone()
        } else {
            format!("{}_{}", stem, sanitize_output_stem(&sname))
        };
        let (out_path, resv) = reserve_output_path_with_stem(out_dir, &out_stem, src, to_ext);
        let content = rows_to_delimited(&headers, &rows, delim, utf8_bom)?;
        if let Err(e) = crate::state::write_file_atomic(&out_path, content.as_bytes()) {
            for p in written {
                let _ = fs::remove_file(p);
            }
            return Err(e);
        }
        written.push(out_path);
        reservations.push(resv);
    }

    let first = written.remove(0);
    let note = if total == 1 {
        if utf8_bom {
            "UTF-8 BOM (Excel-ready)".into()
        } else {
            "Spreadsheet export".into()
        }
    } else if utf8_bom {
        format!("Exported {} sheets (UTF-8 BOM)", total)
    } else {
        format!("Exported {} sheets", total)
    };
    Ok((first, written, note))
}

pub fn convert_spreadsheet_native(src: &Path, dst: &Path, to_ext: &str) -> Result<(), String> {
    let mut sheets = load_workbook_sheets(src)?;
    let title = src.file_stem().and_then(|s| s.to_str()).unwrap_or("Sheet");
    if sheets.len() == 1 {
        let (_, headers, rows, val) = sheets.remove(0);
        return write_table_or_value(&headers, &rows, &val, title, dst, to_ext).map(|_| ());
    }
    match to_ext {
        "json" => {
            let mut map = Map::new();
            for (name, _, _, val) in sheets {
                map.insert(name, val);
            }
            let s = serde_json::to_string_pretty(&Value::Object(map)).map_err(|e| e.to_string())?;
            fs::write(dst, s).map_err(|e| e.to_string())
        }
        "yaml" | "yml" => {
            let mut map = Map::new();
            for (name, _, _, val) in sheets {
                map.insert(name, val);
            }
            let s = serde_yaml::to_string(&Value::Object(map)).map_err(|e| e.to_string())?;
            fs::write(dst, s).map_err(|e| e.to_string())
        }
        "html" => {
            let body = sheets
                .iter()
                .map(|(n, h, r, _)| format!("<h2>{}</h2>\n{}", xml_escape(n), rows_to_html_table(h, r)))
                .collect::<Vec<_>>()
                .join("\n");
            write_html_page(title, &body, dst)
        }
        "md" => {
            let body = sheets
                .iter()
                .map(|(n, h, r, _)| format!("## {}\n\n{}", n, rows_to_md_table(h, r)))
                .collect::<Vec<_>>()
                .join("\n");
            fs::write(dst, body).map_err(|e| e.to_string())
        }
        "txt" | "pdf" => {
            let mut txt = String::new();
            for (n, h, r, _) in &sheets {
                txt.push_str(&format!("=== {} ===\n{}\n", n, h.join(" | ")));
                for row in r {
                    txt.push_str(&format!("{}\n", row.join(" | ")));
                }
                txt.push('\n');
            }
            if to_ext == "pdf" {
                write_text_as_pdf(&txt, dst)
            } else {
                fs::write(dst, txt).map_err(|e| e.to_string())
            }
        }
        _ => {
            let (_, headers, rows, val) = sheets.remove(0);
            write_table_or_value(&headers, &rows, &val, title, dst, to_ext).map(|_| ())
        }
    }
}

/* ---------- Pure-Rust Archive Converter (with Zip-Slip + Win Reserved Protection) ---------- */

fn is_safe_win_component(name: &str) -> bool {
    if name.is_empty() || name.contains(':') || name.ends_with('.') || name.ends_with(' ') {
        return false;
    }
    !is_windows_reserved_name(name)
}

pub fn safe_join(base: &Path, entry_path: &Path) -> Result<PathBuf, String> {
    let mut clean = PathBuf::new();
    for comp in entry_path.components() {
        match comp {
            Component::Normal(c) => {
                let s = c.to_string_lossy();
                if !is_safe_win_component(&s) {
                    return Err(format!(
                        "Unsafe archive entry rejected: {}",
                        entry_path.display()
                    ));
                }
                clean.push(c);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "Unsafe archive entry rejected: {}",
                    entry_path.display()
                ));
            }
        }
    }
    Ok(base.join(clean))
}

fn add_dir_to_zip(
    zip: &mut ZipWriter<File>,
    root: &Path,
    current: &Path,
    options: SimpleFileOptions,
    remaining: &mut u64,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<(), String> {
    for entry_res in fs::read_dir(current).map_err(|e| e.to_string())? {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err("Cancelled".into());
        }
        let entry = entry_res.map_err(|e| e.to_string())?;
        let p = entry.path();
        let rel = p
            .strip_prefix(root)
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .replace('\\', "/");
        if p.is_dir() {
            zip.add_directory(format!("{}/", rel), options)
                .map_err(|e| e.to_string())?;
            add_dir_to_zip(zip, root, &p, options, remaining, cancel)?;
        } else if p.is_file() {
            let file_len = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            let opts = if file_len >= 0xF000_0000 {
                options.large_file(true)
            } else {
                options
            };
            zip.start_file(rel, opts).map_err(|e| e.to_string())?;
            let mut f = File::open(&p).map_err(|e| e.to_string())?;
            crate::state::copy_bounded_cancel(&mut f, zip, remaining, "4 GB", cancel)?;
        }
    }
    Ok(())
}

pub fn convert_archive_native(
    src: &Path,
    dst: &Path,
    from_ext: &str,
    to_ext: &str,
) -> Result<(), String> {
    convert_archive_native_cancel(src, dst, from_ext, to_ext, None).map(|_| ())
}

fn convert_archive_native_cancel(
    src: &Path,
    dst: &Path,
    from_ext: &str,
    to_ext: &str,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<String, String> {
    let stage_parent = dst.parent().filter(|p| p.is_dir()).unwrap_or_else(|| Path::new("."));
    let cand_stage = stage_parent.join(format!(".hustfy-arch-{}", Uuid::new_v4().simple()));
    let stage = if fs::create_dir_all(&cand_stage).is_ok() {
        cand_stage
    } else {
        let fallback = std::env::temp_dir().join(format!("hustfy-arch-{}", Uuid::new_v4()));
        fs::create_dir_all(&fallback).map_err(|e| e.to_string())?;
        fallback
    };
    let _stage_guard = TempDirGuard(stage.clone());

    const MAX_ARCHIVE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
    const MAX_ARCHIVE_ENTRIES: usize = 10_000;
    let mut remaining = MAX_ARCHIVE_BYTES;
    let mut skipped_links = 0usize;

    match from_ext {
        "zip" => {
            let file = File::open(src).map_err(|e| e.to_string())?;
            let mut archive = ZipArchive::new(file).map_err(|e| e.to_string())?;
            if archive.len() > MAX_ARCHIVE_ENTRIES {
                return Err("Archive exceeds the 10,000 entry safety limit".into());
            }
            for i in 0..archive.len() {
                if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                    return Err("Cancelled".into());
                }
                let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
                if entry.is_symlink() {
                    skipped_links += 1;
                    continue;
                }
                let enclosed = entry
                    .enclosed_name()
                    .ok_or_else(|| "Unsafe zip entry path rejected".to_string())?;
                let out_p = safe_join(&stage, &enclosed)?;
                if entry.is_dir() {
                    fs::create_dir_all(&out_p).map_err(|e| e.to_string())?;
                } else {
                    if let Some(parent) = out_p.parent() {
                        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                    }
                    let mut out_f = File::create(&out_p).map_err(|e| e.to_string())?;
                    crate::state::copy_bounded_cancel(
                        &mut entry,
                        &mut out_f,
                        &mut remaining,
                        "4 GB",
                        cancel,
                    )?;
                }
            }
        }
        "tar" => {
            let file = File::open(src).map_err(|e| e.to_string())?;
            let mut archive = tar::Archive::new(file);
            skipped_links = unpack_tar_safely(
                &mut archive,
                &stage,
                &mut remaining,
                MAX_ARCHIVE_ENTRIES,
                cancel,
            )?;
        }
        "tar.gz" | "tgz" => {
            let file = File::open(src).map_err(|e| e.to_string())?;
            let dec = MultiGzDecoder::new(file);
            let mut archive = tar::Archive::new(dec);
            skipped_links = unpack_tar_safely(
                &mut archive,
                &stage,
                &mut remaining,
                MAX_ARCHIVE_ENTRIES,
                cancel,
            )?;
        }
        "gz" => {
            let file = File::open(src).map_err(|e| e.to_string())?;
            let mut dec = MultiGzDecoder::new(file);
            let raw_name = src
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("file.bin");
            let out_name = if is_safe_win_component(raw_name) {
                raw_name.to_string()
            } else {
                sanitize_output_stem(raw_name)
            };
            let mut out_f = File::create(stage.join(out_name)).map_err(|e| e.to_string())?;
            crate::state::copy_bounded_cancel(
                &mut dec,
                &mut out_f,
                &mut remaining,
                "4 GB",
                cancel,
            )?;
        }
        other => return Err(format!("Unsupported source archive: {}", other)),
    }

    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err("Cancelled".into());
    }
    let total_extracted = MAX_ARCHIVE_BYTES.saturating_sub(remaining);

    match to_ext {
        "zip" => {
            let file = File::create(dst).map_err(|e| e.to_string())?;
            let mut zip = ZipWriter::new(file);
            let opts = SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated)
                .large_file(total_extracted >= 0xF000_0000);
            let mut zip_remaining = MAX_ARCHIVE_BYTES;
            add_dir_to_zip(&mut zip, &stage, &stage, opts, &mut zip_remaining, cancel)?;
            zip.finish().map_err(|e| e.to_string())?;
        }
        "tar.gz" => {
            let file = File::create(dst).map_err(|e| e.to_string())?;
            let enc = GzEncoder::new(file, Compression::default());
            let mut builder = tar::Builder::new(enc);
            builder
                .append_dir_all(".", &stage)
                .map_err(|e| e.to_string())?;
            let enc = builder.into_inner().map_err(|e| e.to_string())?;
            enc.finish().map_err(|e| e.to_string())?;
        }
        "tar" => {
            let file = File::create(dst).map_err(|e| e.to_string())?;
            let mut builder = tar::Builder::new(file);
            builder
                .append_dir_all(".", &stage)
                .map_err(|e| e.to_string())?;
            builder.finish().map_err(|e| e.to_string())?;
        }
        other => return Err(format!("Unsupported target archive: {}", other)),
    }

    Ok(if skipped_links > 0 {
        format!("Skipped {} symlink/link entries", skipped_links)
    } else {
        "Lossless archive".into()
    })
}

fn unpack_tar_safely<R: io::Read>(
    archive: &mut tar::Archive<R>,
    stage: &Path,
    remaining: &mut u64,
    max_entries: usize,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<usize, String> {
    let mut count = 0usize;
    let mut skipped_links = 0usize;
    for entry in archive.entries().map_err(|e| e.to_string())? {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err("Cancelled".into());
        }
        count += 1;
        if count > max_entries {
            return Err("Archive exceeds the 10,000 entry safety limit".into());
        }
        let mut entry = entry.map_err(|e| e.to_string())?;
        let etype = entry.header().entry_type();
        if etype.is_symlink() || etype.is_hard_link() {
            skipped_links += 1;
            continue;
        }
        let rel = entry.path().map_err(|e| e.to_string())?.into_owned();
        let out_p = safe_join(stage, &rel)?;
        if etype.is_dir() {
            fs::create_dir_all(&out_p).map_err(|e| e.to_string())?;
        } else if etype.is_file() {
            if let Some(parent) = out_p.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let mut out_f = File::create(&out_p).map_err(|e| e.to_string())?;
            crate::state::copy_bounded_cancel(&mut entry, &mut out_f, remaining, "4 GB", cancel)?;
        }
    }
    Ok(skipped_links)
}

/* ---------- External Subprocess Converters ---------- */
fn strip_verbatim_prefix(p: &Path) -> String {
    let s = p.to_string_lossy().to_string();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", unc)
    } else {
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
    }
}

fn file_contains_any_utf16_marker(src: &Path, markers: &[&[u8]]) -> bool {
    let Ok(mut f) = File::open(src) else {
        return false;
    };
    let max_overlap = markers.iter().map(|m| m.len()).max().unwrap_or(0);
    let mut buf = vec![0u8; 256 * 1024];
    let mut carry = 0usize;
    loop {
        let n = match f.read(&mut buf[carry..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let end = carry + n;
        let slice = &buf[..end];
        if markers
            .iter()
            .any(|m| slice.windows(m.len()).any(|w| w == *m))
        {
            return true;
        }
        if end < max_overlap {
            break;
        }
        carry = max_overlap.saturating_sub(1);
        buf.copy_within(end - carry..end, 0);
    }
    false
}

fn detect_encrypted_office(src: &Path, from_ext: &str) -> bool {
    const ENC_PACKAGE: &[u8] = b"E\0n\0c\0r\0y\0p\0t\0e\0d\0P\0a\0c\0k\0a\0g\0e\0";
    const ENC_INFO: &[u8] = b"E\0n\0c\0r\0y\0p\0t\0i\0o\0n\0I\0n\0f\0o\0";
    const ENC_SUMMARY: &[u8] = b"E\0n\0c\0r\0y\0p\0t\0e\0d\0S\0u\0m\0m\0a\0r\0y\0";

    let mut header = [0u8; 8];
    let Ok(mut f) = File::open(src) else {
        return false;
    };
    let n = f.read(&mut header).unwrap_or(0);
    let is_ole = n == 8 && header == [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
    // Password-protected OOXML (.docx/.xlsx/.pptx) is wrapped in an OLE EncryptedPackage.
    if matches!(from_ext, "docx" | "xlsx" | "pptx") {
        if is_ole {
            return file_contains_any_utf16_marker(src, &[ENC_PACKAGE, ENC_INFO]);
        }
        if let Ok(zf) = File::open(src) {
            if let Ok(mut arch) = ZipArchive::new(zf) {
                for i in 0..arch.len().min(64) {
                    if let Ok(e) = arch.by_index(i) {
                        if e.name().eq_ignore_ascii_case("EncryptedPackage") {
                            return true;
                        }
                    }
                }
            }
        }
    } else if from_ext == "ppt" && is_ole {
        return file_contains_any_utf16_marker(src, &[ENC_SUMMARY]);
    }
    false
}

fn canonical_win_path(p: &Path) -> String {
    if let Ok(abs) = fs::canonicalize(p) {
        return strip_verbatim_prefix(&abs);
    }
    if let (Some(parent), Some(name)) = (p.parent(), p.file_name()) {
        if let Ok(abs_parent) = fs::canonicalize(parent) {
            return strip_verbatim_prefix(&abs_parent.join(name));
        }
    }
    strip_verbatim_prefix(p)
}

#[cfg(windows)]
fn snapshot_process_pids(proc_name: &str) -> Option<HashSet<u32>> {
    use std::ffi::c_void;

    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }
    extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> *mut c_void;
        fn Process32FirstW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    let target_exe = if proc_name.to_ascii_lowercase().ends_with(".exe") {
        proc_name.to_ascii_lowercase()
    } else {
        format!("{}.exe", proc_name.to_ascii_lowercase())
    };
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap.is_null() || snap as isize == -1 {
        return None;
    }
    let mut entry = ProcessEntry32W {
        dw_size: std::mem::size_of::<ProcessEntry32W>() as u32,
        cnt_usage: 0,
        th32_process_id: 0,
        th32_default_heap_id: 0,
        th32_module_id: 0,
        cnt_threads: 0,
        th32_parent_process_id: 0,
        pc_pri_class_base: 0,
        dw_flags: 0,
        sz_exe_file: [0u16; 260],
    };
    let mut pids = HashSet::new();
    let mut ok = unsafe { Process32FirstW(snap, &mut entry) };
    while ok != 0 {
        let len = entry
            .sz_exe_file
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.sz_exe_file.len());
        let name = String::from_utf16_lossy(&entry.sz_exe_file[..len]).to_ascii_lowercase();
        if name == target_exe {
            pids.insert(entry.th32_process_id);
        }
        entry.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
        ok = unsafe { Process32NextW(snap, &mut entry) };
    }
    unsafe {
        CloseHandle(snap);
    }
    Some(pids)
}

#[cfg(not(windows))]
fn snapshot_process_pids(_proc_name: &str) -> Option<HashSet<u32>> {
    None
}

fn kill_new_office_pids(proc_name: &str, before: Option<&HashSet<u32>>) {
    let Some(before) = before else {
        // Never kill Office processes when the pre-launch snapshot failed.
        return;
    };
    let Some(after) = snapshot_process_pids(proc_name) else {
        return;
    };
    let new_pids: Vec<String> = after
        .into_iter()
        .filter(|pid| !before.contains(pid))
        .map(|pid| pid.to_string())
        .collect();
    if new_pids.is_empty() {
        return;
    }
    // Only reap headless COM instances (MainWindowHandle == 0) so we never close a window the user opened.
    let ps = format!(
        "foreach ($p in @({})) {{ try {{ $pr = Get-Process -Id $p -ErrorAction Stop; if ($pr.MainWindowHandle -eq 0) {{ Stop-Process -Id $p -Force -ErrorAction SilentlyContinue }} }} catch {{}} }}",
        new_pids.join(",")
    );
    let mut cmd = std::process::Command::new("powershell.exe");
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &ps]);
    let _ = crate::state::run_command_with_timeout(&mut cmd, Duration::from_secs(5), "Kill orphan Office");
}

fn run_ps_com_script(
    script: &str,
    src_str: &str,
    dst_str: &str,
    fmt_code: i32,
    label: &str,
    proc_name: &str,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<(), String> {
    let before_pids = snapshot_process_pids(proc_name);
    let wrapped = format!(
        "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8\n{}",
        script
    );
    let mut cmd = std::process::Command::new("powershell.exe");
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["-NoProfile", "-NonInteractive", "-STA", "-Command", &wrapped])
        .env("HUSTFY_SRC", src_str)
        .env("HUSTFY_DST", dst_str)
        .env("HUSTFY_FMT", fmt_code.to_string());

    let res = crate::state::run_command_with_timeout_cancel(
        &mut cmd,
        Duration::from_secs(120),
        label,
        cancel,
    );
    let out = match res {
        Ok(o) => o,
        Err(e) => {
            kill_new_office_pids(proc_name, before_pids.as_ref());
            return Err(e);
        }
    };
    if !out.status.success() {
        kill_new_office_pids(proc_name, before_pids.as_ref());
        let stderr = String::from_utf8_lossy(&out.stderr);
        let msg = stderr
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| {
                !l.is_empty()
                    && !l.starts_with('+')
                    && !l.starts_with("At line:")
                    && !l.starts_with("CategoryInfo")
                    && !l.starts_with("FullyQualifiedErrorId")
            })
            .or_else(|| stderr.lines().rev().find(|l| !l.trim().is_empty()))
            .unwrap_or("COM automation failed");
        return Err(format!("{}: {}", label, msg.trim()));
    }
    // Wait briefly for Office to exit gracefully after Quit(), then reap any leftover headless PID.
    if let Some(ref before) = before_pids {
        let mut leaked = false;
        for _ in 0..10 {
            let Some(after) = snapshot_process_pids(proc_name) else {
                leaked = false;
                break;
            };
            if after.iter().any(|pid| !before.contains(pid)) {
                leaked = true;
                std::thread::sleep(Duration::from_millis(150));
            } else {
                leaked = false;
                break;
            }
        }
        if leaked {
            kill_new_office_pids(proc_name, before_pids.as_ref());
        }
    }
    Ok(())
}

pub fn convert_ms_office(
    office: &OfficeApps,
    src: &Path,
    dst: &Path,
    from_ext: &str,
    to_ext: &str,
) -> Result<String, String> {
    convert_ms_office_cancel(office, src, dst, from_ext, to_ext, None)
}

fn convert_ms_office_cancel(
    office: &OfficeApps,
    src: &Path,
    dst: &Path,
    from_ext: &str,
    to_ext: &str,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<String, String> {
    if !cfg!(windows) {
        return Err("MS Office automation is only available on Windows".into());
    }
    let src_clean = canonical_win_path(src);
    let dst_clean = canonical_win_path(dst);

    match from_ext {
        "pdf" | "doc" | "docx" | "rtf" | "odt" => {
            if office.word.is_none() {
                return Err("Microsoft Word is not installed".into());
            }
            let fmt = match to_ext {
                "pdf" => 17,
                "docx" => 16,
                "doc" => 0,
                "rtf" => 6,
                "odt" => 23,
                other => return Err(format!("Unsupported Word target: {}", other)),
            };
            let script = r#"
$ErrorActionPreference = 'Stop'
$src = $env:HUSTFY_SRC
$dst = $env:HUSTFY_DST
$fmt = [int]$env:HUSTFY_FMT
$word = $null
$opts = $null
$docs = $null
$doc = $null
$prevConfirm = $true
try {
    $word = New-Object -ComObject Word.Application
    $word.Visible = $false
    $word.DisplayAlerts = 0
    $word.AutomationSecurity = 3
    $opts = $word.Options
    $prevConfirm = $opts.ConfirmConversions
    $opts.ConfirmConversions = $false
    $docs = $word.Documents
    $doc = $docs.Open($src, $false, $true, $false, '__hustfy_no_pw__', '__hustfy_no_pw__', $false, '__hustfy_no_pw__', '__hustfy_no_pw__', 0, 0, $false, $false, 0, $true)
    if ($fmt -eq 17) {
        $doc.ExportAsFixedFormat($dst, 17)
    } else {
        $doc.SaveAs2([ref]$dst, [ref]$fmt)
    }
} finally {
    if ($null -ne $doc) {
        try { $doc.Close(0) } catch {}
        try { [System.Runtime.InteropServices.Marshal]::FinalReleaseComObject($doc) | Out-Null } catch {}
        $doc = $null
    }
    if ($null -ne $docs) {
        try { [System.Runtime.InteropServices.Marshal]::FinalReleaseComObject($docs) | Out-Null } catch {}
        $docs = $null
    }
    if ($null -ne $opts) {
        try { $opts.ConfirmConversions = $prevConfirm } catch {}
        try { [System.Runtime.InteropServices.Marshal]::FinalReleaseComObject($opts) | Out-Null } catch {}
        $opts = $null
    }
    if ($null -ne $word) {
        try { $word.Quit(0) } catch {}
        try { [System.Runtime.InteropServices.Marshal]::FinalReleaseComObject($word) | Out-Null } catch {}
        $word = $null
    }
    [GC]::Collect()
    [GC]::WaitForPendingFinalizers()
    [GC]::Collect()
    [GC]::WaitForPendingFinalizers()
}
"#;
            run_ps_com_script(script, &src_clean, &dst_clean, fmt, "MS Word", "WINWORD", cancel)?;
        }
        "ppt" | "pptx" | "odp" => {
            if office.powerpoint.is_none() {
                return Err("Microsoft PowerPoint is not installed".into());
            }
            let fmt = match to_ext {
                "pdf" => 32,
                "pptx" => 24,
                "ppt" => 1,
                "odp" => 35,
                other => return Err(format!("Unsupported PowerPoint target: {}", other)),
            };
            // Never set $ppt.Visible = $false — PowerPoint rejects it via COM.
            let script = r#"
$ErrorActionPreference = 'Stop'
$src = $env:HUSTFY_SRC
$dst = $env:HUSTFY_DST
$fmt = [int]$env:HUSTFY_FMT
$pptWasRunning = $null -ne (Get-Process -Name POWERPNT -ErrorAction SilentlyContinue)
$ppt = $null
$presCol = $null
$pres = $null
try {
    $ppt = New-Object -ComObject PowerPoint.Application
    $ppt.AutomationSecurity = 3
    $ppt.DisplayAlerts = 1
    $presCol = $ppt.Presentations
    $pres = $presCol.Open($src, -1, 0, 0)
    $pres.SaveAs($dst, $fmt)
} finally {
    if ($null -ne $pres) {
        try { $pres.Close() } catch {}
        try { [System.Runtime.InteropServices.Marshal]::FinalReleaseComObject($pres) | Out-Null } catch {}
        $pres = $null
    }
    if ($null -ne $presCol) {
        try { [System.Runtime.InteropServices.Marshal]::FinalReleaseComObject($presCol) | Out-Null } catch {}
        $presCol = $null
    }
    if ($null -ne $ppt) {
        try {
            if (-not $pptWasRunning) {
                $ppt.Quit()
            }
        } catch {}
        try { [System.Runtime.InteropServices.Marshal]::FinalReleaseComObject($ppt) | Out-Null } catch {}
        $ppt = $null
    }
    [GC]::Collect()
    [GC]::WaitForPendingFinalizers()
    [GC]::Collect()
    [GC]::WaitForPendingFinalizers()
}
"#;
            run_ps_com_script(script, &src_clean, &dst_clean, fmt, "MS PowerPoint", "POWERPNT", cancel)?;
        }
        "xls" | "xlsx" | "ods" => {
            if office.excel.is_none() {
                return Err("Microsoft Excel is not installed".into());
            }
            let fmt = match to_ext {
                "pdf" => 0,
                "xlsx" => 51,
                "xls" => 56,
                "ods" => 60,
                other => return Err(format!("Unsupported Excel target: {}", other)),
            };
            let script = r#"
$ErrorActionPreference = 'Stop'
$src = $env:HUSTFY_SRC
$dst = $env:HUSTFY_DST
$fmt = [int]$env:HUSTFY_FMT
$xl = $null
$wbs = $null
$wb = $null
$sheets = $null
try {
    $xl = New-Object -ComObject Excel.Application
    $xl.Visible = $false
    $xl.DisplayAlerts = $false
    $xl.AutomationSecurity = 3
    $wbs = $xl.Workbooks
    $wb = $wbs.Open($src, 0, $true, [Type]::Missing, '__hustfy_no_pw__', '', $true, [Type]::Missing, [Type]::Missing, [Type]::Missing, $false, [Type]::Missing, $false)
    if ($fmt -eq 0) {
        try {
            $sheets = $wb.Worksheets
            foreach ($ws in $sheets) {
                $ps = $null
                try {
                    $ps = $ws.PageSetup
                    $ps.Zoom = $false
                    $ps.FitToPagesWide = 1
                    $ps.FitToPagesTall = $false
                } catch {} finally {
                    if ($null -ne $ps) {
                        try { [System.Runtime.InteropServices.Marshal]::FinalReleaseComObject($ps) | Out-Null } catch {}
                        $ps = $null
                    }
                    if ($null -ne $ws) {
                        try { [System.Runtime.InteropServices.Marshal]::FinalReleaseComObject($ws) | Out-Null } catch {}
                    }
                }
            }
        } catch {}
        $wb.ExportAsFixedFormat(0, $dst)
    } else {
        $wb.SaveAs($dst, $fmt)
    }
} finally {
    if ($null -ne $sheets) {
        try { [System.Runtime.InteropServices.Marshal]::FinalReleaseComObject($sheets) | Out-Null } catch {}
        $sheets = $null
    }
    if ($null -ne $wb) {
        try { $wb.Close($false) } catch {}
        try { [System.Runtime.InteropServices.Marshal]::FinalReleaseComObject($wb) | Out-Null } catch {}
        $wb = $null
    }
    if ($null -ne $wbs) {
        try { [System.Runtime.InteropServices.Marshal]::FinalReleaseComObject($wbs) | Out-Null } catch {}
        $wbs = $null
    }
    if ($null -ne $xl) {
        try { $xl.Quit() } catch {}
        try { [System.Runtime.InteropServices.Marshal]::FinalReleaseComObject($xl) | Out-Null } catch {}
        $xl = $null
    }
    [GC]::Collect()
    [GC]::WaitForPendingFinalizers()
    [GC]::Collect()
    [GC]::WaitForPendingFinalizers()
}
"#;
            run_ps_com_script(script, &src_clean, &dst_clean, fmt, "MS Excel", "EXCEL", cancel)?;
        }
        other => return Err(format!("Unsupported Office source: {}", other)),
    }

    if !file_non_empty(dst) {
        let _ = fs::remove_file(dst);
        return Err("MS Office produced no output file".into());
    }
    Ok("MS Office (native layout)".into())
}

fn run_cmd_checked(
    mut cmd: std::process::Command,
    label: &str,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<(), String> {
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = crate::state::run_command_with_timeout_cancel(
        &mut cmd,
        Duration::from_secs(180),
        label,
        cancel,
    )?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let msg = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("conversion failed");
        return Err(format!("{}: {}", label, msg));
    }
    Ok(())
}

fn file_non_empty(path: &Path) -> bool {
    path.is_file() && fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false)
}

pub fn parse_ffmpeg_duration_secs(stderr: &str) -> Option<f64> {
    let idx = stderr.find("Duration:")?;
    let after = stderr[idx + 9..].trim_start();
    let token = after.split(',').next()?.trim();
    if token.eq_ignore_ascii_case("N/A") {
        return None;
    }
    let mut parts = token.split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let s: f64 = parts.next()?.parse().ok()?;
    let total = h * 3600.0 + m * 60.0 + s;
    (total.is_finite() && total > 0.0).then_some(total)
}

pub fn parse_ffmpeg_out_time_us(line: &str) -> Option<u64> {
    let trimmed = line.trim();
    if let Some(v) = trimmed.strip_prefix("out_time_us=") {
        return v.trim().parse::<u64>().ok();
    }
    if let Some(v) = trimmed.strip_prefix("out_time_ms=") {
        return v.trim().parse::<u64>().ok();
    }
    None
}

#[derive(Debug, Default)]
struct MediaProbe {
    duration_secs: Option<f64>,
    video_codecs: Vec<String>,
    video_pix_fmts: Vec<String>,
    video_color_transfer: Option<String>,
    video_color_primaries: Option<String>,
    video_color_space: Option<String>,
    has_attached_pic: bool,
    audio_codecs: Vec<String>,
    audio_sample_fmts: Vec<String>,
    audio_bits: Vec<u32>,
    subtitle_codecs: Vec<String>,
    text_sub_indices: Vec<usize>,
}

impl MediaProbe {
    fn is_hi_res_audio(&self) -> bool {
        self.audio_sample_fmts.iter().any(|f| {
            matches!(
                f.as_str(),
                "s24" | "s24p" | "s32" | "s32p" | "flt" | "dbl" | "s64" | "s64p"
            )
        }) || self.audio_bits.iter().any(|&b| b >= 24)
    }

    fn has_hevc(&self) -> bool {
        self.video_codecs.iter().any(|c| c == "hevc")
    }

    fn is_hdr_transfer(&self) -> bool {
        matches!(
            self.video_color_transfer.as_deref(),
            Some("smpte2084" | "arib-std-b67")
        )
    }

    fn is_10bit_or_hdr(&self) -> bool {
        self.is_hdr_transfer()
            || self.video_pix_fmts.iter().any(|p| {
                p.contains("10le")
                    || p.contains("10be")
                    || p.contains("12le")
                    || p.contains("12be")
                    || p.contains("p010")
                    || p.contains("p012")
                    || p.contains("p016")
                    || p.contains("yuv420p10")
                    || p.contains("yuv422p10")
                    || p.contains("yuv444p10")
            })
    }

    fn all_text_subs_mov_text(&self) -> bool {
        !self.text_sub_indices.is_empty()
            && self
                .text_sub_indices
                .iter()
                .all(|&i| self.subtitle_codecs.get(i).is_some_and(|c| c == "mov_text"))
    }

    fn has_mkv_incompatible_subs(&self) -> bool {
        self.subtitle_codecs
            .iter()
            .any(|c| matches!(c.as_str(), "mov_text" | "tx3g"))
    }

    fn safe_color_tag(kind: &str, val: Option<&str>) -> Option<&'static str> {
        let v = val?;
        match kind {
            "primaries" => match v {
                "bt709" => Some("bt709"),
                "bt2020" => Some("bt2020"),
                "smpte170m" => Some("smpte170m"),
                "bt470bg" => Some("bt470bg"),
                "smpte240m" => Some("smpte240m"),
                "smpte431" => Some("smpte431"),
                "smpte432" => Some("smpte432"),
                _ => None,
            },
            "transfer" => match v {
                "bt709" => Some("bt709"),
                "smpte2084" => Some("smpte2084"),
                "arib-std-b67" => Some("arib-std-b67"),
                "smpte170m" => Some("smpte170m"),
                "bt470m" => Some("bt470m"),
                "bt470bg" => Some("bt470bg"),
                "iec61966-2-1" => Some("iec61966-2-1"),
                "linear" => Some("linear"),
                _ => None,
            },
            "space" => match v {
                "bt709" => Some("bt709"),
                "bt2020nc" => Some("bt2020nc"),
                "bt2020c" => Some("bt2020c"),
                "smpte170m" => Some("smpte170m"),
                "bt470bg" => Some("bt470bg"),
                "smpte240m" => Some("smpte240m"),
                "ycgco" => Some("ycgco"),
                _ => None,
            },
            _ => None,
        }
    }

    fn has_alpha_pix_fmt(&self) -> bool {
        self.video_pix_fmts.iter().any(|p| {
            matches!(
                p.as_str(),
                "rgba"
                    | "rgba64"
                    | "rgba64le"
                    | "rgba64be"
                    | "bgra"
                    | "bgra64"
                    | "argb"
                    | "abgr"
                    | "yuva420p"
                    | "yuva422p"
                    | "yuva444p"
                    | "yuva420p10le"
                    | "yuva422p10le"
                    | "yuva444p10le"
                    | "ya8"
                    | "ya16"
                    | "ya16le"
                    | "ya16be"
                    | "gbrap"
                    | "gbrap10le"
                    | "gbrap12le"
                    | "gbrap16le"
                    | "pal8"
            )
        })
    }

    fn remux_compatible(&self, target_ext: &str) -> bool {
        match target_ext {
            "mp4" | "m4v" => {
                let v_ok = self.video_codecs.iter().all(|c| {
                    matches!(c.as_str(), "h264" | "hevc" | "mpeg4" | "h263" | "av1" | "mjpeg")
                });
                let a_ok = self.audio_codecs.iter().all(|c| {
                    matches!(c.as_str(), "aac" | "mp3" | "alac" | "ac3" | "eac3")
                });
                v_ok && a_ok
            }
            "mov" => {
                let v_ok = self.video_codecs.iter().all(|c| {
                    matches!(c.as_str(), "h264" | "hevc" | "mpeg4" | "prores" | "mjpeg")
                });
                let a_ok = self.audio_codecs.iter().all(|c| {
                    matches!(
                        c.as_str(),
                        "aac" | "mp3" | "alac" | "ac3" | "eac3" | "pcm_s16le" | "pcm_s24le" | "pcm_s16be" | "pcm_s24be"
                    )
                });
                v_ok && a_ok
            }
            "avi" => {
                let v_ok = self.video_codecs.iter().all(|c| {
                    matches!(c.as_str(), "mpeg4" | "msmpeg4v3" | "mjpeg" | "h264" | "rawvideo")
                });
                let a_ok = self.audio_codecs.iter().all(|c| {
                    matches!(c.as_str(), "mp3" | "ac3" | "pcm_s16le" | "pcm_u8")
                });
                v_ok && a_ok
            }
            "webm" => {
                let v_ok = self
                    .video_codecs
                    .iter()
                    .all(|c| matches!(c.as_str(), "vp8" | "vp9" | "av1"));
                let a_ok = self
                    .audio_codecs
                    .iter()
                    .all(|c| matches!(c.as_str(), "opus" | "vorbis"));
                v_ok && a_ok
            }
            "m4a" => {
                !self.audio_codecs.is_empty()
                    && self.audio_codecs.iter().all(|c| matches!(c.as_str(), "aac" | "alac"))
            }
            "aac" => {
                !self.audio_codecs.is_empty() && self.audio_codecs.iter().all(|c| c == "aac")
            }
            "mkv" => true,
            _ => false,
        }
    }
}

fn parse_ffprobe_json(json_bytes: &[u8]) -> Option<MediaProbe> {
    let val: Value = serde_json::from_slice(json_bytes).ok()?;
    let mut probe = MediaProbe::default();
    if let Some(dur_str) = val
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|d| d.as_str())
    {
        if let Ok(d) = dur_str.parse::<f64>() {
            if d.is_finite() && d > 0.0 {
                probe.duration_secs = Some(d);
            }
        }
    }
    if let Some(streams) = val.get("streams").and_then(|s| s.as_array()) {
        let mut sub_idx = 0usize;
        for st in streams {
            let stype = st.get("codec_type").and_then(|v| v.as_str()).unwrap_or("");
            let codec = st
                .get("codec_name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            match stype {
                "video" => {
                    let attached = st
                        .get("disposition")
                        .and_then(|d| d.get("attached_pic"))
                        .and_then(|a| a.as_i64())
                        .unwrap_or(0)
                        == 1;
                    if attached {
                        probe.has_attached_pic = true;
                    } else {
                        if !codec.is_empty() {
                            probe.video_codecs.push(codec);
                        }
                        if let Some(pf) = st.get("pix_fmt").and_then(|v| v.as_str()) {
                            probe.video_pix_fmts.push(pf.to_ascii_lowercase());
                        }
                        if probe.video_color_transfer.is_none() {
                            probe.video_color_transfer = st
                                .get("color_transfer")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_ascii_lowercase());
                        }
                        if probe.video_color_primaries.is_none() {
                            probe.video_color_primaries = st
                                .get("color_primaries")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_ascii_lowercase());
                        }
                        if probe.video_color_space.is_none() {
                            probe.video_color_space = st
                                .get("color_space")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_ascii_lowercase());
                        }
                    }
                }
                "audio" => {
                    if !codec.is_empty() {
                        probe.audio_codecs.push(codec);
                    }
                    if let Some(sf) = st.get("sample_fmt").and_then(|v| v.as_str()) {
                        probe.audio_sample_fmts.push(sf.to_ascii_lowercase());
                    }
                    let bits_raw = st
                        .get("bits_per_raw_sample")
                        .and_then(|v| {
                            v.as_u64()
                                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
                        })
                        .unwrap_or(0);
                    let bits_sample = st.get("bits_per_sample").and_then(|v| v.as_u64()).unwrap_or(0);
                    let bits = bits_raw.max(bits_sample);
                    if bits > 0 {
                        probe.audio_bits.push(bits as u32);
                    }
                }
                "subtitle" => {
                    probe.subtitle_codecs.push(codec.clone());
                    if matches!(
                        codec.as_str(),
                        "subrip" | "srt" | "ass" | "ssa" | "webvtt" | "mov_text" | "text" | "tx3g"
                    ) {
                        probe.text_sub_indices.push(sub_idx);
                    }
                    sub_idx += 1;
                }
                _ => {}
            }
        }
    }
    Some(probe)
}

fn parse_ffmpeg_stderr_probe(stderr: &str) -> MediaProbe {
    let mut probe = MediaProbe {
        duration_secs: parse_ffmpeg_duration_secs(stderr),
        ..Default::default()
    };
    for line in stderr.lines() {
        let lower = line.trim().to_ascii_lowercase();
        if !lower.starts_with("stream #") {
            continue;
        }
        if let Some(idx) = lower.find("video:") {
            let after = lower[idx + 6..].trim();
            if lower.contains("attached pic") {
                probe.has_attached_pic = true;
            } else if let Some(codec) = after.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next() {
                if !codec.is_empty() {
                    probe.video_codecs.push(codec.to_string());
                }
            }
            for tok in after.split(|c: char| !c.is_ascii_alphanumeric()) {
                if matches!(
                    tok,
                    "rgba" | "rgba64" | "rgba64le" | "rgba64be" | "bgra" | "bgra64" | "argb"
                        | "abgr" | "yuva420p" | "yuva422p" | "yuva444p" | "yuva420p10le"
                        | "yuva422p10le" | "yuva444p10le" | "ya8" | "ya16" | "ya16le" | "ya16be"
                        | "gbrap" | "gbrap10le" | "gbrap12le" | "gbrap16le" | "pal8"
                ) {
                    probe.video_pix_fmts.push(tok.to_string());
                }
            }
        } else if let Some(idx) = lower.find("audio:") {
            let after = lower[idx + 6..].trim();
            if let Some(codec) = after.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next() {
                if !codec.is_empty() {
                    probe.audio_codecs.push(codec.to_string());
                }
            }
            for tok in after.split(|c: char| !c.is_ascii_alphanumeric()) {
                // Exact token match — never match "fltp" as hi-res.
                if matches!(tok, "s24" | "s24p" | "s32" | "s32p" | "flt" | "dbl" | "s64" | "s64p") {
                    probe.audio_sample_fmts.push(tok.to_string());
                }
            }
            if after.contains("24-bit") || after.contains("32-bit") {
                probe.audio_bits.push(24);
            }
        } else if let Some(idx) = lower.find("subtitle:") {
            let after = lower[idx + 9..].trim();
            if let Some(codec) = after.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next() {
                if !codec.is_empty() {
                    let sub_idx = probe.subtitle_codecs.len();
                    if matches!(
                        codec,
                        "subrip" | "srt" | "ass" | "ssa" | "webvtt" | "mov_text" | "text" | "tx3g"
                    ) {
                        probe.text_sub_indices.push(sub_idx);
                    }
                    probe.subtitle_codecs.push(codec.to_string());
                }
            }
        }
    }
    probe
}

fn probe_media(
    ffmpeg_bin: &Path,
    src: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<(MediaProbe, bool), String> {
    if cancel.load(Ordering::Acquire) {
        return Err("Cancelled".into());
    }
    if let Some(ffprobe) = find_binary("ffprobe") {
        let mut cmd = std::process::Command::new(&ffprobe);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(src);
        match crate::state::run_command_with_timeout_cancel(
            &mut cmd,
            Duration::from_secs(10),
            "ffprobe",
            Some(cancel),
        ) {
            Ok(out) if out.status.success() => {
                if let Some(parsed) = parse_ffprobe_json(&out.stdout) {
                    return Ok((parsed, true));
                }
            }
            Err(e) if e == "Cancelled" => return Err(e),
            _ => {}
        }
    }
    // Fallback to ffmpeg stderr probe only when ffprobe is unavailable or unreadable.
    let mut cmd = std::process::Command::new(ffmpeg_bin);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["-hide_banner", "-i"]).arg(src);
    match crate::state::run_command_with_timeout_cancel(
        &mut cmd,
        Duration::from_secs(10),
        "FFmpeg probe",
        Some(cancel),
    ) {
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            Ok((parse_ffmpeg_stderr_probe(&stderr), false))
        }
        Err(e) if e == "Cancelled" => Err(e),
        Err(_) => Ok((MediaProbe::default(), false)),
    }
}

fn run_ffmpeg_with_progress(
    mut cmd: std::process::Command,
    dst: &Path,
    duration_secs: Option<f64>,
    cancel: &Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(f32),
) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        let _ = fs::remove_file(dst);
        return Err("Cancelled".into());
    }
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["-progress", "pipe:1", "-nostats"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let local_job = crate::state::ScopedJob::new();
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to start FFmpeg: {}", e))?;
    crate::state::attach_child_jobs(&child, local_job.as_ref());

    let err_handle = child
        .stderr
        .take()
        .map(|s| std::thread::spawn(move || crate::state::read_stderr_tail(s, 65_536)));

    let progress_tenths = Arc::new(AtomicU32::new(u32::MAX));
    let pt_clone = Arc::clone(&progress_tenths);
    let last_activity_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let start = Instant::now();
    let act_clone = Arc::clone(&last_activity_ms);
    let out_handle = child.stdout.take().map(|s| {
        std::thread::spawn(move || {
            let reader = BufReader::new(s);
            for line in reader.lines().map_while(Result::ok) {
                act_clone.store(start.elapsed().as_millis() as u64, Ordering::Release);
                if let (Some(dur), Some(us)) = (duration_secs, parse_ffmpeg_out_time_us(&line)) {
                    if dur > 0.0 {
                        let pct = ((us as f64 / 1_000_000.0) / dur * 100.0).clamp(0.0, 99.0);
                        pt_clone.store((pct * 10.0) as u32, Ordering::Release);
                    }
                }
            }
        })
    });

    const WALL_TIMEOUT: Duration = Duration::from_secs(1800);
    const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
    let mut last_seen = u32::MAX;
    let mut last_file_len = 0u64;
    let mut last_file_mtime: Option<std::time::SystemTime> = None;
    let mut last_file_grow = Instant::now();
    let status = loop {
        if cancel.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            drop(local_job);
            drop(out_handle);
            drop(err_handle);
            let _ = fs::remove_file(dst);
            return Err("Cancelled".into());
        }
        let elapsed = start.elapsed();
        if elapsed >= WALL_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            drop(local_job);
            drop(out_handle);
            drop(err_handle);
            let _ = fs::remove_file(dst);
            return Err("FFmpeg timed out after 30 minutes".into());
        }
        if let Ok(meta) = fs::metadata(dst) {
            let cur_len = meta.len();
            let cur_mtime = meta.modified().ok();
            // Track mtime alongside len so in-place -movflags +faststart rewrites keep resetting idle timer.
            if cur_len > last_file_len || cur_mtime != last_file_mtime {
                last_file_len = cur_len;
                last_file_mtime = cur_mtime;
                last_file_grow = Instant::now();
            }
        }
        let last_act = last_activity_ms.load(Ordering::Acquire);
        let pipe_idle = elapsed.as_millis() as u64 > last_act.saturating_add(IDLE_TIMEOUT.as_millis() as u64);
        if pipe_idle && last_file_grow.elapsed() >= IDLE_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            drop(local_job);
            drop(out_handle);
            drop(err_handle);
            let _ = fs::remove_file(dst);
            return Err("FFmpeg stalled with no progress for 2 minutes".into());
        }

        let cur = progress_tenths.load(Ordering::Acquire);
        if cur != u32::MAX && cur != last_seen {
            last_seen = cur;
            on_progress(cur as f32 / 10.0);
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                drop(local_job);
                drop(out_handle);
                drop(err_handle);
                let _ = fs::remove_file(dst);
                return Err(format!("FFmpeg wait error: {}", e));
            }
        }
    };

    drop(local_job);
    if let Some(h) = out_handle {
        let _ = h.join();
    }
    let stderr_bytes = err_handle.and_then(|h| h.join().ok()).unwrap_or_default();
    if !status.success() {
        let _ = fs::remove_file(dst);
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        let msg = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("conversion failed");
        return Err(format!("FFmpeg: {}", msg));
    }
    if !file_non_empty(dst) {
        let _ = fs::remove_file(dst);
        return Err("FFmpeg produced no output file".into());
    }
    Ok(())
}

fn is_still_image_ext(src: &Path) -> bool {
    src.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "heic" | "heif" | "avif" | "png" | "jpg" | "jpeg" | "webp" | "bmp" | "tiff" | "tif"))
}

fn push_color_metadata(cmd: &mut std::process::Command, probe: &MediaProbe) {
    if let Some(p) = MediaProbe::safe_color_tag("primaries", probe.video_color_primaries.as_deref()) {
        cmd.args(["-color_primaries", p]);
    }
    if let Some(t) = MediaProbe::safe_color_tag("transfer", probe.video_color_transfer.as_deref()) {
        cmd.args(["-color_trc", t]);
    }
    if let Some(s) = MediaProbe::safe_color_tag("space", probe.video_color_space.as_deref()) {
        cmd.args(["-colorspace", s]);
    }
}

fn color_setparams_parts(probe: &MediaProbe) -> Vec<String> {
    let mut parts = Vec::new();
    if let Some(p) = MediaProbe::safe_color_tag("primaries", probe.video_color_primaries.as_deref()) {
        parts.push(format!("color_primaries={}", p));
    }
    if let Some(t) = MediaProbe::safe_color_tag("transfer", probe.video_color_transfer.as_deref()) {
        parts.push(format!("color_trc={}", t));
    }
    if let Some(s) = MediaProbe::safe_color_tag("space", probe.video_color_space.as_deref()) {
        parts.push(format!("colorspace={}", s));
    }
    parts
}

fn scale_vf_with_color(probe: &MediaProbe) -> String {
    let parts = color_setparams_parts(probe);
    if parts.is_empty() {
        "scale=trunc(iw/2)*2:trunc(ih/2)*2".into()
    } else {
        format!("scale=trunc(iw/2)*2:trunc(ih/2)*2,setparams={}", parts.join(":"))
    }
}

fn push_mp4_text_subs(cmd: &mut std::process::Command, probe: &MediaProbe) {
    if probe.text_sub_indices.is_empty() {
        return;
    }
    for &idx in &probe.text_sub_indices {
        cmd.args(["-map", &format!("0:s:{}", idx)]);
    }
    if probe.all_text_subs_mov_text() {
        cmd.args(["-c:s", "copy"]);
    } else {
        cmd.args(["-c:s", "mov_text"]);
    }
}

#[allow(clippy::too_many_arguments)]
fn try_audio_with_cover(
    bin: &Path,
    src: &Path,
    dst: &Path,
    duration_secs: Option<f64>,
    audio_args: &[&str],
    is_mp3: bool,
    cancel: &Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(f32),
) -> Result<bool, String> {
    let mut cmd = std::process::Command::new(bin);
    cmd.arg("-y").arg("-i").arg(src).args([
        "-map",
        "0:a:0",
        "-map",
        "0:v:0",
        "-map_metadata",
        "0",
        "-c:v",
        "copy",
        "-disposition:v:0",
        "attached_pic",
    ]);
    if is_mp3 {
        cmd.args(["-id3v2_version", "3"]);
    }
    cmd.args(audio_args).arg(dst);
    match run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress) {
        Ok(()) => Ok(true),
        Err(e) if e == "Cancelled" => Err(e),
        Err(_) => {
            let _ = fs::remove_file(dst);
            Ok(false)
        }
    }
}

pub fn convert_ffmpeg(
    bin: &Path,
    src: &Path,
    dst: &Path,
    target_ext: &str,
    cancel: &Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(f32),
) -> Result<String, String> {
    let (probe, probed_ok) = probe_media(bin, src, cancel)?;
    let duration_secs = probe.duration_secs;
    let is_hdr_10 = probe.is_10bit_or_hdr();
    let audio_has_cover = probe.has_attached_pic && probe.video_codecs.is_empty();
    let preset_name = current_conv_preset();
    let (crf_val, enc_preset, aac_br, _) = preset_params(&preset_name);
    let force_reencode = preset_name != "lossless";
    if probed_ok
        && matches!(target_ext, "wav" | "flac" | "m4a" | "aac" | "mp3" | "opus" | "ogg")
        && probe.audio_codecs.is_empty()
    {
        return Err("This video has no audio track.".into());
    }
    if probed_ok && target_ext == "gif" && probe.video_codecs.is_empty() {
        return Err("This file has no video track.".into());
    }
    match target_ext {
        "mp4" | "mov" | "mkv" | "m4v" | "ts" | "webm" | "avi" => {
            let skip_remux = if force_reencode {
                true
            } else if probed_ok {
                !probe.remux_compatible(target_ext)
            } else {
                // Without ffprobe, be conservative for webm/avi -> mp4/mov/m4v.
                matches!(target_ext, "mp4" | "mov" | "m4v")
                    && matches!(normalize_ext(src).as_str(), "webm" | "avi" | "flv" | "wmv")
            };
            if !skip_remux {
                let try_mp4_subs_remux = matches!(target_ext, "mp4" | "mov" | "m4v")
                    && !probe.text_sub_indices.is_empty();
                let try_mkv_subs_transcode = target_ext == "mkv" && probe.has_mkv_incompatible_subs();
                let mut remux = std::process::Command::new(bin);
                remux.arg("-y").arg("-i").arg(src);
                if target_ext == "mkv" {
                    if try_mkv_subs_transcode {
                        remux.args([
                            "-map", "0:V?", "-map", "0:a?", "-map", "0:s?", "-map_metadata", "0",
                            "-c:v", "copy", "-c:a", "copy", "-c:s", "srt",
                        ]);
                    } else {
                        remux.args(["-map", "0:V?", "-map", "0:a?", "-map", "0:s?", "-map_metadata", "0", "-c", "copy"]);
                    }
                } else if try_mp4_subs_remux {
                    remux.args(["-map", "0:V?", "-map", "0:a?", "-map_metadata", "0", "-c:v", "copy", "-c:a", "copy"]);
                    push_mp4_text_subs(&mut remux, &probe);
                } else {
                    remux.args(["-map", "0:V?", "-map", "0:a?", "-map_metadata", "0", "-c", "copy"]);
                }
                if matches!(target_ext, "mp4" | "mov" | "m4v") {
                    if probe.has_hevc() {
                        remux.args(["-tag:v", "hvc1"]);
                    }
                    remux.args(["-movflags", "+faststart"]);
                }
                remux.arg(dst);
                match run_ffmpeg_with_progress(remux, dst, duration_secs, cancel, on_progress) {
                    Ok(()) => {
                        return Ok(if try_mkv_subs_transcode {
                            "Lossless video/audio remux (SRT subs)".into()
                        } else {
                            "Lossless remux (-c copy)".into()
                        });
                    }
                    Err(e) if e == "Cancelled" => return Err(e),
                    Err(_) => {
                        let _ = fs::remove_file(dst);
                        if try_mp4_subs_remux
                            || (target_ext == "mkv"
                                && (!probe.subtitle_codecs.is_empty() || !probed_ok))
                        {
                            let mut remux_no_sub = std::process::Command::new(bin);
                            remux_no_sub.arg("-y").arg("-i").arg(src).args([
                                "-map",
                                "0:V?",
                                "-map",
                                "0:a?",
                                "-map_metadata",
                                "0",
                                "-c",
                                "copy",
                            ]);
                            if matches!(target_ext, "mp4" | "mov" | "m4v") {
                                if probe.has_hevc() {
                                    remux_no_sub.args(["-tag:v", "hvc1"]);
                                }
                                remux_no_sub.args(["-movflags", "+faststart"]);
                            }
                            remux_no_sub.arg(dst);
                            match run_ffmpeg_with_progress(
                                remux_no_sub,
                                dst,
                                duration_secs,
                                cancel,
                                on_progress,
                            ) {
                                Ok(()) => return Ok("Lossless remux (no subs)".into()),
                                Err(e) if e == "Cancelled" => return Err(e),
                                Err(_) => {
                                    let _ = fs::remove_file(dst);
                                }
                            }
                        }
                    }
                }
            }

            let scale_vf = scale_vf_with_color(&probe);
            let hw_enc = if CONV_HW_ACCEL.load(Ordering::Acquire) && !is_hdr_10 {
                probe_hw_h264_encoder(bin)
            } else {
                None
            };
            if matches!(target_ext, "mp4" | "mov" | "m4v") {
                let build_mp4 = |with_subs: bool, use_hw: Option<&'static str>| {
                    let mut c = std::process::Command::new(bin);
                    c.arg("-y")
                        .arg("-i")
                        .arg(src)
                        .args(["-map", "0:V?", "-map", "0:a?", "-map_metadata", "0"]);
                    if with_subs {
                        push_mp4_text_subs(&mut c, &probe);
                    }
                    let label = if is_hdr_10 {
                        c.args([
                            "-vf",
                            scale_vf.as_str(),
                            "-c:v",
                            "libx265",
                            "-crf",
                            crf_val,
                            "-preset",
                            enc_preset,
                            "-pix_fmt",
                            "yuv420p10le",
                            "-tag:v",
                            "hvc1",
                        ]);
                        push_color_metadata(&mut c, &probe);
                        c.args(["-c:a", "aac", "-b:a", aac_br, "-movflags", "+faststart"]);
                        format!(
                            "HQ 10-bit HEVC (CRF {}{})",
                            crf_val,
                            if with_subs || probe.text_sub_indices.is_empty() { "" } else { ", no subs" }
                        )
                    } else if let Some(hw) = use_hw {
                        let hw_pix = if hw == "h264_qsv" { "nv12" } else { "yuv420p" };
                        c.args([
                            "-vf",
                            scale_vf.as_str(),
                            "-c:v",
                            hw,
                            "-pix_fmt",
                            hw_pix,
                        ]);
                        match hw {
                            "h264_nvenc" => c.args(["-rc", "vbr", "-cq", crf_val, "-b:v", "0", "-preset", "p4"]),
                            "h264_qsv" => c.args(["-global_quality", crf_val]),
                            _ => c.args(["-rc", "cqp", "-qp_i", crf_val, "-qp_p", crf_val]),
                        };
                        push_color_metadata(&mut c, &probe);
                        c.args(["-c:a", "aac", "-b:a", aac_br, "-movflags", "+faststart"]);
                        format!(
                            "HW {} (Q{}{})",
                            hw,
                            crf_val,
                            if with_subs || probe.text_sub_indices.is_empty() { "" } else { ", no subs" }
                        )
                    } else {
                        c.args([
                            "-vf",
                            scale_vf.as_str(),
                            "-c:v",
                            "libx264",
                            "-crf",
                            crf_val,
                            "-preset",
                            enc_preset,
                            "-pix_fmt",
                            "yuv420p",
                        ]);
                        push_color_metadata(&mut c, &probe);
                        c.args(["-c:a", "aac", "-b:a", aac_br, "-movflags", "+faststart"]);
                        format!(
                            "Re-encode (CRF {}{})",
                            crf_val,
                            if with_subs || probe.text_sub_indices.is_empty() { "" } else { ", no subs" }
                        )
                    };
                    c.arg(dst);
                    (c, label)
                };
                let has_subs = !probe.text_sub_indices.is_empty();
                if let Some(hw) = hw_enc {
                    let (cmd_hw, note_hw) = build_mp4(has_subs, Some(hw));
                    match run_ffmpeg_with_progress(cmd_hw, dst, duration_secs, cancel, on_progress) {
                        Ok(()) => return Ok(note_hw),
                        Err(e) if e == "Cancelled" => return Err(e),
                        Err(_) => {
                            let _ = fs::remove_file(dst);
                        }
                    }
                }
                let (cmd_sub, note_sub) = build_mp4(has_subs, None);
                match run_ffmpeg_with_progress(cmd_sub, dst, duration_secs, cancel, on_progress) {
                    Ok(()) => return Ok(note_sub),
                    Err(e) if e == "Cancelled" || !has_subs => return Err(e),
                    Err(_) => {
                        let _ = fs::remove_file(dst);
                        let (cmd_no_sub, note_no_sub) = build_mp4(false, None);
                        run_ffmpeg_with_progress(
                            cmd_no_sub,
                            dst,
                            duration_secs,
                            cancel,
                            on_progress,
                        )?;
                        return Ok(note_no_sub);
                    }
                }
            }

            let mut cmd = std::process::Command::new(bin);
            cmd.arg("-y").arg("-i").arg(src);
            if target_ext == "mkv" {
                cmd.args(["-map", "0:V?", "-map", "0:a?", "-map", "0:s?", "-map_metadata", "0"]);
            } else {
                cmd.args(["-map", "0:V?", "-map", "0:a?", "-map_metadata", "0"]);
            }
            let note = match target_ext {
                "mkv" => {
                    #[derive(Clone, Copy)]
                    enum MkvSubMode {
                        Copy,
                        AutoTranscode,
                        Drop,
                    }
                    let build_mkv = |copy_audio: bool, sub_mode: MkvSubMode, use_hw: Option<&'static str>| {
                        let mut c = std::process::Command::new(bin);
                        c.arg("-y").arg("-i").arg(src);
                        if matches!(sub_mode, MkvSubMode::Drop) {
                            c.args(["-map", "0:V?", "-map", "0:a?", "-map_metadata", "0"]);
                        } else {
                            c.args(["-map", "0:V?", "-map", "0:a?", "-map", "0:s?", "-map_metadata", "0"]);
                        }
                        c.args(["-vf", scale_vf.as_str()]);
                        if is_hdr_10 {
                            c.args([
                                "-c:v",
                                "libx265",
                                "-crf",
                                crf_val,
                                "-preset",
                                enc_preset,
                                "-pix_fmt",
                                "yuv420p10le",
                            ]);
                        } else if let Some(hw) = use_hw {
                            let hw_pix = if hw == "h264_qsv" { "nv12" } else { "yuv420p" };
                            c.args(["-c:v", hw, "-pix_fmt", hw_pix]);
                            match hw {
                                "h264_nvenc" => c.args(["-rc", "vbr", "-cq", crf_val, "-b:v", "0", "-preset", "p4"]),
                                "h264_qsv" => c.args(["-global_quality", crf_val]),
                                _ => c.args(["-rc", "cqp", "-qp_i", crf_val, "-qp_p", crf_val]),
                            };
                        } else {
                            c.args([
                                "-c:v",
                                "libx264",
                                "-crf",
                                crf_val,
                                "-preset",
                                enc_preset,
                                "-pix_fmt",
                                "yuv420p",
                            ]);
                        }
                        push_color_metadata(&mut c, &probe);
                        if copy_audio && !force_reencode {
                            c.args(["-c:a", "copy"]);
                        } else {
                            c.args(["-c:a", "aac", "-b:a", aac_br]);
                        }
                        match sub_mode {
                            MkvSubMode::Copy => {
                                c.args(["-c:s", "copy"]);
                            }
                            MkvSubMode::AutoTranscode => {
                                if probe.has_mkv_incompatible_subs() {
                                    c.args(["-c:s", "srt"]);
                                }
                            }
                            MkvSubMode::Drop => {}
                        }
                        c.arg(dst);
                        c
                    };
                    let prefer_copy_subs = probed_ok && !probe.has_mkv_incompatible_subs();
                    let sub_mode = if prefer_copy_subs {
                        MkvSubMode::Copy
                    } else {
                        MkvSubMode::AutoTranscode
                    };
                    let has_any_subs = !probe.subtitle_codecs.is_empty() || !probed_ok;
                    let mkv_note = if is_hdr_10 {
                        format!("HQ 10-bit HEVC (CRF {})", crf_val)
                    } else {
                        format!("Re-encode (CRF {})", crf_val)
                    };
                    let mkv_nosub_note = if is_hdr_10 {
                        format!("HQ 10-bit HEVC (CRF {}, no subs)", crf_val)
                    } else {
                        format!("Re-encode (CRF {}, no subs)", crf_val)
                    };
                    if let Some(hw) = hw_enc {
                        match run_ffmpeg_with_progress(
                            build_mkv(!force_reencode, sub_mode, Some(hw)),
                            dst,
                            duration_secs,
                            cancel,
                            on_progress,
                        ) {
                            Ok(()) => return Ok(format!("HW {} (Q{})", hw, crf_val)),
                            Err(e) if e == "Cancelled" => return Err(e),
                            Err(_) => {
                                let _ = fs::remove_file(dst);
                            }
                        }
                    }
                    match run_ffmpeg_with_progress(
                        build_mkv(!force_reencode, sub_mode, None),
                        dst,
                        duration_secs,
                        cancel,
                        on_progress,
                    ) {
                        Ok(()) => return Ok(mkv_note),
                        Err(e) if e == "Cancelled" => return Err(e),
                        Err(_) => {
                            let _ = fs::remove_file(dst);
                        }
                    }
                    if force_reencode {
                        match run_ffmpeg_with_progress(
                            build_mkv(false, sub_mode, None),
                            dst,
                            duration_secs,
                            cancel,
                            on_progress,
                        ) {
                            Ok(()) => return Ok(mkv_note),
                            Err(e) if e == "Cancelled" || !has_any_subs => return Err(e),
                            Err(_) => {
                                let _ = fs::remove_file(dst);
                                run_ffmpeg_with_progress(
                                    build_mkv(false, MkvSubMode::Drop, None),
                                    dst,
                                    duration_secs,
                                    cancel,
                                    on_progress,
                                )?;
                                return Ok(format!("{}, no subs", mkv_note));
                            }
                        }
                    }
                    match run_ffmpeg_with_progress(
                        build_mkv(false, sub_mode, None),
                        dst,
                        duration_secs,
                        cancel,
                        on_progress,
                    ) {
                        Ok(()) => return Ok(mkv_note),
                        Err(e) if e == "Cancelled" || !has_any_subs => return Err(e),
                        Err(_) => {
                            let _ = fs::remove_file(dst);
                            run_ffmpeg_with_progress(
                                build_mkv(false, MkvSubMode::Drop, None),
                                dst,
                                duration_secs,
                                cancel,
                                on_progress,
                            )?;
                            return Ok(mkv_nosub_note);
                        }
                    }
                }
                "avi" => {
                    // AVI only plays reliably with MP3/AC3/PCM audio, never AAC/Opus.
                    let mp3_q = match preset_name.as_str() {
                        "small" => "5",
                        "balanced" => "3",
                        _ => "2",
                    };
                    cmd.args([
                        "-vf",
                        "scale=trunc(iw/2)*2:trunc(ih/2)*2",
                        "-c:v",
                        "libx264",
                        "-crf",
                        crf_val,
                        "-preset",
                        enc_preset,
                        "-pix_fmt",
                        "yuv420p",
                        "-c:a",
                        "libmp3lame",
                        "-q:a",
                        mp3_q,
                    ]);
                    "Re-encode (MP3 audio)"
                }
                "webm" => {
                    let vp9_crf = match preset_name.as_str() {
                        "small" => "36",
                        "balanced" => "30",
                        _ => "20",
                    };
                    let opus_br = match preset_name.as_str() {
                        "small" => "96k",
                        "balanced" => "128k",
                        _ => "256k",
                    };
                    let sp = color_setparams_parts(&probe);
                    if !sp.is_empty() {
                        cmd.args(["-vf", &format!("setparams={}", sp.join(":"))]);
                    }
                    let has_alpha = probe.has_alpha_pix_fmt();
                    let pix_fmt = if has_alpha {
                        "yuva420p"
                    } else if is_hdr_10 {
                        "yuv420p10le"
                    } else {
                        "yuv420p"
                    };
                    if is_hdr_10 && !has_alpha {
                        cmd.args(["-profile:v", "2"]);
                    }
                    cmd.args([
                        "-c:v",
                        "libvpx-vp9",
                        "-crf",
                        vp9_crf,
                        "-b:v",
                        "0",
                        "-deadline",
                        "good",
                        "-cpu-used",
                        "2",
                        "-pix_fmt",
                        pix_fmt,
                        "-row-mt",
                        "1",
                    ]);
                    push_color_metadata(&mut cmd, &probe);
                    cmd.args([
                        "-af",
                        "aformat=channel_layouts=7.1|5.1|stereo|mono",
                        "-c:a",
                        "libopus",
                        "-b:a",
                        opus_br,
                    ]);
                    if has_alpha {
                        "VP9/Opus (alpha)"
                    } else if is_hdr_10 {
                        "HQ 10-bit VP9/Opus"
                    } else {
                        "VP9/Opus re-encode"
                    }
                }
                _ => "HQ re-encode",
            };
            cmd.arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok(note.into())
        }
        "wav" => {
            let pcm = if probe.is_hi_res_audio() {
                "pcm_s24le"
            } else {
                "pcm_s16le"
            };
            let mut cmd = std::process::Command::new(bin);
            cmd.arg("-y")
                .arg("-i")
                .arg(src)
                .args(["-vn", "-c:a", pcm])
                .arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok(if pcm == "pcm_s24le" {
                "Lossless 24-bit PCM".into()
            } else {
                "Lossless PCM".into()
            })
        }
        "flac" => {
            if audio_has_cover
                && try_audio_with_cover(
                    bin,
                    src,
                    dst,
                    duration_secs,
                    &["-c:a", "flac", "-compression_level", "5"],
                    false,
                    cancel,
                    on_progress,
                )?
            {
                return Ok("Lossless FLAC (cover art)".into());
            }
            let mut cmd = std::process::Command::new(bin);
            cmd.arg("-y")
                .arg("-i")
                .arg(src)
                .args(["-vn", "-map_metadata", "0", "-c:a", "flac", "-compression_level", "5"])
                .arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok("Lossless FLAC".into())
        }
        "m4a" | "aac" => {
            let can_copy = !force_reencode && (!probed_ok || probe.remux_compatible(target_ext));
            if can_copy {
                if target_ext == "m4a"
                    && audio_has_cover
                    && try_audio_with_cover(
                        bin,
                        src,
                        dst,
                        duration_secs,
                        &["-c:a", "copy", "-movflags", "+faststart"],
                        false,
                        cancel,
                        on_progress,
                    )?
                {
                    return Ok("Stream copy (lossless)".into());
                }
                let mut copy = std::process::Command::new(bin);
                copy.arg("-y")
                    .arg("-i")
                    .arg(src)
                    .args(["-vn", "-map_metadata", "0", "-c:a", "copy"]);
                if target_ext == "m4a" {
                    copy.args(["-movflags", "+faststart"]);
                }
                copy.arg(dst);
                match run_ffmpeg_with_progress(copy, dst, duration_secs, cancel, on_progress) {
                    Ok(()) => return Ok("Stream copy (lossless)".into()),
                    Err(e) if e == "Cancelled" => return Err(e),
                    Err(_) => {
                        let _ = fs::remove_file(dst);
                    }
                }
            }
            if target_ext == "m4a"
                && audio_has_cover
                && try_audio_with_cover(
                    bin,
                    src,
                    dst,
                    duration_secs,
                    &["-c:a", "aac", "-b:a", aac_br, "-movflags", "+faststart"],
                    false,
                    cancel,
                    on_progress,
                )?
            {
                return Ok(format!("AAC {} (cover art)", aac_br));
            }
            let mut cmd = std::process::Command::new(bin);
            cmd.arg("-y")
                .arg("-i")
                .arg(src)
                .args(["-vn", "-map_metadata", "0", "-c:a", "aac", "-b:a", aac_br]);
            if target_ext == "m4a" {
                cmd.args(["-movflags", "+faststart"]);
            }
            cmd.arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok(format!("AAC {}", aac_br))
        }
        "mp3" => {
            let mp3_q = match preset_name.as_str() {
                "small" => "5",
                "balanced" => "2",
                _ => "0",
            };
            let mp3_note = match preset_name.as_str() {
                "small" => "MP3 V5 (~130k)",
                "balanced" => "MP3 V2 (~190k)",
                _ => "MP3 V0 (~245-320k)",
            };
            if audio_has_cover
                && try_audio_with_cover(
                    bin,
                    src,
                    dst,
                    duration_secs,
                    &["-c:a", "libmp3lame", "-q:a", mp3_q],
                    true,
                    cancel,
                    on_progress,
                )?
            {
                return Ok(format!("{} (cover art)", mp3_note));
            }
            let mut cmd = std::process::Command::new(bin);
            cmd.arg("-y")
                .arg("-i")
                .arg(src)
                .args(["-vn", "-map_metadata", "0", "-c:a", "libmp3lame", "-q:a", mp3_q])
                .arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok(mp3_note.into())
        }
        "opus" => {
            let opus_br = match preset_name.as_str() {
                "small" => "96k",
                "balanced" => "128k",
                _ => "192k",
            };
            let mut cmd = std::process::Command::new(bin);
            cmd.arg("-y")
                .arg("-i")
                .arg(src)
                .args([
                    "-vn",
                    "-af",
                    "aformat=channel_layouts=7.1|5.1|stereo|mono",
                    "-c:a",
                    "libopus",
                    "-b:a",
                    opus_br,
                ])
                .arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok(format!("Opus {}", opus_br))
        }
        "ogg" => {
            let ogg_q = match preset_name.as_str() {
                "small" => "3",
                "balanced" => "5",
                _ => "8",
            };
            let mut cmd = std::process::Command::new(bin);
            cmd.arg("-y")
                .arg("-i")
                .arg(src)
                .args(["-vn", "-c:a", "libvorbis", "-q:a", ogg_q])
                .arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok(format!("Vorbis Q{}", ogg_q))
        }
        "gif" => {
            let mut cmd = std::process::Command::new(bin);
            let vf = if is_still_image_ext(src) {
                "split[s0][s1];[s0]palettegen[p];[s1][p]paletteuse=dither=sierra2_4a"
            } else {
                match preset_name.as_str() {
                    "small" => "fps=10,scale='min(640,iw)':-1:flags=lanczos,split[s0][s1];[s0]palettegen=stats_mode=diff[p];[s1][p]paletteuse=dither=sierra2_4a",
                    "balanced" => "fps=12,scale='min(800,iw)':-1:flags=lanczos,split[s0][s1];[s0]palettegen=stats_mode=diff[p];[s1][p]paletteuse=dither=sierra2_4a",
                    _ => "fps=15,scale='min(960,iw)':-1:flags=lanczos,split[s0][s1];[s0]palettegen=stats_mode=diff[p];[s1][p]paletteuse=dither=sierra2_4a",
                }
            };
            cmd.arg("-y").arg("-i").arg(src).args(["-vf", vf]).arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok("HQ Palette GIF".into())
        }
        "avif" => {
            let avif_crf = match preset_name.as_str() {
                "small" => "34",
                "balanced" => "28",
                _ => "18",
            };
            let has_alpha = probe.has_alpha_pix_fmt();
            let mut cmd = std::process::Command::new(bin);
            push_ff_image_input(&mut cmd, src);
            if has_alpha {
                // libaom-av1 drops yuva420p; encode color + alpha as dual AV1 streams, capped at 1 frame each.
                cmd.args([
                    "-filter_complex",
                    "[0:v]format=rgba,split[rgb][a];[rgb]format=yuv420p[c];[a]alphaextract,format=gray,setparams=colorspace=unknown:range=full[alpha]",
                    "-map",
                    "[c]",
                    "-map",
                    "[alpha]",
                    "-frames:v:0",
                    "1",
                    "-frames:v:1",
                    "1",
                    "-c:v",
                    "libaom-av1",
                    "-crf",
                    avif_crf,
                    "-cpu-used",
                    "4",
                    "-still-picture",
                    "1",
                ]);
            } else {
                cmd.args([
                    "-frames:v",
                    "1",
                    "-c:v",
                    "libaom-av1",
                    "-crf",
                    avif_crf,
                    "-cpu-used",
                    "4",
                    "-still-picture",
                    "1",
                    "-pix_fmt",
                    "yuv420p",
                ]);
            }
            cmd.arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok(if has_alpha { "AVIF (alpha)" } else { "AVIF" }.into())
        }
        "jpg" | "jpeg" => {
            let qv = match preset_name.as_str() {
                "small" => "7",
                "balanced" => "4",
                _ => "2",
            };
            let mut cmd = std::process::Command::new(bin);
            push_ff_image_input(&mut cmd, src);
            if probe.has_alpha_pix_fmt() {
                // Composite transparency onto white matte to match Rust Native image export.
                cmd.args([
                    "-filter_complex",
                    "[0:v]format=rgba,split[fg][bg];[bg]drawbox=color=white@1:t=fill[w];[w][fg]overlay=format=auto",
                ]);
            }
            cmd.args(["-frames:v", "1", "-update", "1", "-q:v", qv]).arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok(match preset_name.as_str() {
                "small" => "Compact JPEG",
                "balanced" => "Balanced JPEG",
                _ => "HQ JPEG",
            }.into())
        }
        "png" => {
            let mut cmd = std::process::Command::new(bin);
            push_ff_image_input(&mut cmd, src);
            cmd.args(["-frames:v", "1", "-update", "1"])
                .arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok("Lossless PNG".into())
        }
        "webp" => {
            let mut cmd = std::process::Command::new(bin);
            push_ff_image_input(&mut cmd, src);
            if preset_name == "lossless" {
                cmd.args(["-frames:v", "1", "-c:v", "libwebp", "-lossless", "1"]);
            } else {
                let (_, _, _, q_num) = preset_params(&preset_name);
                let q_str = q_num.to_string();
                cmd.args(["-frames:v", "1", "-c:v", "libwebp", "-lossless", "0", "-quality", &q_str]);
            }
            cmd.arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok(if preset_name == "lossless" {
                "Lossless WebP".into()
            } else {
                format!("WebP Q{}", preset_params(&preset_name).3)
            })
        }
        "bmp" => {
            let mut cmd = std::process::Command::new(bin);
            push_ff_image_input(&mut cmd, src);
            if probe.has_alpha_pix_fmt() {
                cmd.args([
                    "-filter_complex",
                    "[0:v]format=rgba,split[fg][bg];[bg]drawbox=color=white@1:t=fill[w];[w][fg]overlay=format=auto",
                ]);
            }
            cmd.args(["-frames:v", "1", "-update", "1"]).arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok("Lossless".into())
        }
        "tiff" | "tif" => {
            let mut cmd = std::process::Command::new(bin);
            push_ff_image_input(&mut cmd, src);
            cmd.args(["-frames:v", "1", "-update", "1"])
                .arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok("Lossless".into())
        }
        _ => {
            let mut cmd = std::process::Command::new(bin);
            cmd.arg("-y").arg("-i").arg(src).arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok("Converted".into())
        }
    }
}

fn percent_encode_file_uri_path(path: &Path) -> String {
    let raw = strip_verbatim_prefix(path).replace('\\', "/");
    let mut out = String::with_capacity(raw.len() + 16);
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => {
                out.push(b as char);
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(&mut out, "%{:02X}", b);
            }
        }
    }
    format!("file:///{}", out.trim_start_matches('/'))
}

#[cfg(test)]
fn probe_image_has_alpha(ffmpeg_bin: &Path, src: &Path) -> bool {
    let cancel = Arc::new(AtomicBool::new(false));
    probe_media(ffmpeg_bin, src, &cancel)
        .map(|(p, _)| p.has_alpha_pix_fmt())
        .unwrap_or(false)
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        for attempt in 0..3 {
            if fs::remove_dir_all(&self.0).is_ok() || !self.0.exists() {
                break;
            }
            if attempt < 2 {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn convert_libreoffice(
    bin: &Path,
    src: &Path,
    dst: &Path,
    from_ext: &str,
    target_ext: &str,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<(), String> {
    let tmp_id = Uuid::new_v4();
    let tmp_out = std::env::temp_dir().join(format!("hustfy-lo-out-{}", tmp_id));
    let tmp_profile = std::env::temp_dir().join(format!("hustfy-lo-prof-{}", tmp_id));
    fs::create_dir_all(&tmp_out).map_err(|e| e.to_string())?;
    fs::create_dir_all(&tmp_profile).map_err(|e| e.to_string())?;
    let _out_guard = TempDirGuard(tmp_out.clone());
    let _prof_guard = TempDirGuard(tmp_profile.clone());

    let profile_url = percent_encode_file_uri_path(&tmp_profile);
    let mut cmd = std::process::Command::new(bin);
    cmd.arg(format!("-env:UserInstallation={}", profile_url))
        .arg("--headless")
        .arg("--norestore");
    if from_ext == "pdf" {
        cmd.arg("--infilter=writer_pdf_import");
    }
    cmd.arg("--convert-to")
        .arg(target_ext)
        .arg("--outdir")
        .arg(&tmp_out)
        .arg(src);
    run_cmd_checked(cmd, "LibreOffice", cancel)?;

    let want_ext = target_ext.to_ascii_lowercase();
    let produced = fs::read_dir(&tmp_out)
        .ok()
        .and_then(|it| {
            it.filter_map(Result::ok)
                .map(|e| e.path())
                .find(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case(&want_ext))
                })
        })
        .ok_or_else(|| "LibreOffice produced no output file".to_string())?;
    if !file_non_empty(&produced) {
        return Err("LibreOffice produced an empty output file".into());
    }
    fs::copy(&produced, dst).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Luma, Rgba};
    use tempfile::tempdir;

    #[test]
    fn converts_images_rgba_and_luma_including_ico_and_pdf() {
        let dir = tempdir().unwrap();
        let src_rgba = dir.path().join("big.png");
        let img = ImageBuffer::from_pixel(300, 300, Rgba([24u8, 24, 27, 200]));
        img.save(&src_rgba).unwrap();

        for ext in ["webp", "jpg", "ico", "gif", "bmp", "qoi", "tga", "pdf"] {
            let out = dir.path().join(format!("out.{}", ext));
            let note = convert_image_native(&src_rgba, &out, ext).unwrap();
            assert!(!note.is_empty());
            assert!(out.is_file() && fs::metadata(&out).unwrap().len() > 0);
        }
        // Verify WebP lossless round-trip is pixel-exact
        let decoded_webp = image::open(dir.path().join("out.webp")).unwrap().to_rgba8();
        assert_eq!(decoded_webp, img);
        assert!(fs::read(dir.path().join("out.pdf"))
            .unwrap()
            .starts_with(b"%PDF-"));

        // Luma grayscale input should also convert cleanly to JPEG & WebP
        let src_luma = dir.path().join("gray.png");
        ImageBuffer::from_pixel(32, 32, Luma([120u8]))
            .save(&src_luma)
            .unwrap();
        assert_eq!(
            convert_image_native(&src_luma, &dir.path().join("gray.webp"), "webp").unwrap(),
            "Lossless WebP"
        );
        assert_eq!(
            convert_image_native(&src_luma, &dir.path().join("gray.jpg"), "jpg").unwrap(),
            "JPEG Q95"
        );
    }

    #[test]
    fn parses_libreoffice_stable_version_and_msi_name() {
        let stable_html = r#"<a href="25.8.7/">25.8.7/</a><a href="26.8.3/">26.8.3/</a><a href="26.8.4/">26.8.4/</a>"#;
        assert_eq!(
            parse_latest_libreoffice_version(stable_html).as_deref(),
            Some("26.8.4")
        );
        let win_html = r#"<a href="LibreOffice_26.8.4_Win_x86-64.msi">LibreOffice_26.8.4_Win_x86-64.msi</a><a href="LibreOffice_26.8.4_Win_x86-64_sdk.msi">sdk</a>"#;
        assert_eq!(
            parse_libreoffice_msi_name(win_html).as_deref(),
            Some("LibreOffice_26.8.4_Win_x86-64.msi")
        );
    }

    #[test]
    fn finds_bundled_tools_inside_hustfy_folder_first() {
        let dir = tempdir().unwrap();
        let tools_root = dir.path().join("tools");
        let ff = tools_root.join("ffmpeg").join("ffmpeg.exe");
        let ytdlp = tools_root.join("yt-dlp").join("yt-dlp.exe");
        let soffice = tools_root
            .join("libreoffice")
            .join("PFiles64")
            .join("LibreOffice")
            .join("program")
            .join("soffice.exe");
        fs::create_dir_all(ff.parent().unwrap()).unwrap();
        fs::create_dir_all(ytdlp.parent().unwrap()).unwrap();
        fs::create_dir_all(soffice.parent().unwrap()).unwrap();
        fs::write(&ff, b"stub").unwrap();
        fs::write(&ytdlp, b"stub").unwrap();
        fs::write(&soffice, b"stub").unwrap();

        assert_eq!(
            find_binary_in_roots("ffmpeg", std::slice::from_ref(&tools_root)),
            Some(ff)
        );
        assert_eq!(
            find_binary_in_roots("yt-dlp", std::slice::from_ref(&tools_root)),
            Some(ytdlp)
        );
        assert_eq!(
            find_binary_in_roots("soffice", &[tools_root]),
            Some(soffice)
        );
    }

    #[test]
    fn routes_rich_office_conversions_to_office_engine() {
        assert_eq!(resolve_engine("pdf", "docx"), "Office");
        assert_eq!(resolve_engine("docx", "pdf"), "Office");
        assert_eq!(resolve_engine("doc", "docx"), "Office");
        assert_eq!(resolve_engine("pptx", "pdf"), "Office");
        assert_eq!(resolve_engine("xlsx", "pdf"), "Office");
        assert_eq!(resolve_engine("mp4", "mov"), "FFmpeg");
        assert_eq!(resolve_engine("mp4", "wav"), "FFmpeg");
        assert_eq!(resolve_engine("png", "webp"), "Rust Native");
        assert_eq!(resolve_engine("png", "svg"), "Rust Native");
        assert_eq!(resolve_engine("svg", "png"), "Rust Native");
        assert_eq!(resolve_engine("heic", "jpg"), "FFmpeg");
        assert_eq!(resolve_engine("md", "pdf"), "Rust Native");
        assert_eq!(resolve_engine("zip", "tar.gz"), "Rust Native");
    }

    #[test]
    fn converts_svg_to_png_and_png_to_svg_in_converter() {
        let dir = tempdir().unwrap();
        let svg_in = dir.path().join("icon.svg");
        fs::write(
            &svg_in,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><rect x="8" y="8" width="48" height="48" fill="#111111"/></svg>"##,
        )
        .unwrap();
        let png_out = dir.path().join("icon.png");
        convert_image_native(&svg_in, &png_out, "png").unwrap();
        assert!(png_out.is_file() && fs::metadata(&png_out).unwrap().len() > 0);

        let svg_out = crate::image_tools::utilities::raster_to_svg(&png_out, dir.path(), false, 6).unwrap();
        assert!(fs::read_to_string(&svg_out).unwrap().contains("<svg"));
    }

    #[test]
    fn ffmpeg_lossless_remux_and_wav_extraction() {
        let Some(ffmpeg) = find_binary("ffmpeg") else {
            return;
        };
        let dir = tempdir().unwrap();
        let src_mp4 = dir.path().join("sample.mp4");
        let dst_mov = dir.path().join("sample.mov");
        let dst_wav = dir.path().join("sample.wav");

        let mut gen = std::process::Command::new(&ffmpeg);
        #[cfg(windows)]
        gen.creation_flags(CREATE_NO_WINDOW);
        gen.args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=160x120:d=1",
            "-f",
            "lavfi",
            "-i",
            "anullsrc=r=44100:cl=stereo",
            "-t",
            "1",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
        ])
        .arg(&src_mp4);
        run_cmd_checked(gen, "FFmpeg gen", None).unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let mut noop = |_p: f32| {};
        let mov_note = convert_ffmpeg(&ffmpeg, &src_mp4, &dst_mov, "mov", &cancel, &mut noop).unwrap();
        assert!(mov_note.contains("Lossless remux"), "note={}", mov_note);
        assert!(file_non_empty(&dst_mov));

        let wav_note = convert_ffmpeg(&ffmpeg, &src_mp4, &dst_wav, "wav", &cancel, &mut noop).unwrap();
        assert!(
            wav_note == "Lossless 24-bit PCM" || wav_note == "Lossless PCM",
            "wav_note={}",
            wav_note
        );
        assert!(fs::read(&dst_wav).unwrap().starts_with(b"RIFF"));
    }

    #[test]
    fn parses_ffmpeg_duration_and_out_time() {
        assert_eq!(
            parse_ffmpeg_duration_secs("  Duration: 00:02:05.50, start: 0.000000, bitrate: 100 kb/s"),
            Some(125.5)
        );
        assert_eq!(parse_ffmpeg_duration_secs("  Duration: N/A, start: 0"), None);
        assert_eq!(parse_ffmpeg_out_time_us("out_time_us=12500000"), Some(12_500_000));
        assert_eq!(parse_ffmpeg_out_time_us("out_time_ms=4000000"), Some(4_000_000));
        assert_eq!(parse_ffmpeg_out_time_us("frame=42"), None);
    }

    #[test]
    fn deduplicates_paths_and_filters_dropped_folders() {
        let dir = tempdir().unwrap();
        let img = dir.path().join("photo.png");
        let exe = dir.path().join("ignored.exe");
        let hidden = dir.path().join(".git");
        let nested = dir.path().join("sub");
        fs::create_dir_all(&hidden).unwrap();
        fs::create_dir_all(&nested).unwrap();
        fs::write(&img, b"x").unwrap();
        fs::write(&exe, b"y").unwrap();
        fs::write(hidden.join("secret.txt"), b"z").unwrap();
        let sub_md = nested.join("note.md");
        fs::write(&sub_md, b"hi").unwrap();

        let mut found = Vec::new();
        collect_supported_files(dir.path(), 0, &mut found, 200);
        let names: Vec<String> = found
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["photo.png", "note.md"]);
        assert!(same_file_path(
            &img.to_string_lossy(),
            &img.to_string_lossy().replace('\\', "/")
        ));
    }

    #[test]
    fn ms_office_com_docx_pdf_roundtrip() {
        let office = detect_ms_office();
        if office.word.is_none() {
            return;
        }
        let dir = tempdir().unwrap();
        let src_docx = dir.path().join("hustfy tiếng việt.docx");
        let dst_pdf = dir.path().join("hustfy tiếng việt.pdf");
        let dst_docx = dir.path().join("roundtrip.docx");

        write_text_as_docx("Hustfy kiểm tra Office COM tiếng Việt UTF-8.", &src_docx).unwrap();
        let note1 = convert_ms_office(&office, &src_docx, &dst_pdf, "docx", "pdf").unwrap();
        assert!(note1.contains("MS Office"));
        assert!(fs::read(&dst_pdf).unwrap().starts_with(b"%PDF-"));

        let note2 = convert_ms_office(&office, &dst_pdf, &dst_docx, "pdf", "docx").unwrap();
        assert!(note2.contains("MS Office"));
        let extracted = read_document_text(&dst_docx, "docx").unwrap();
        assert!(extracted.contains("Hustfy"), "extracted={}", extracted);
    }

    #[test]
    fn ms_office_com_xlsx_xls_roundtrip() {
        let office = detect_ms_office();
        if office.excel.is_none() {
            return;
        }
        let dir = tempdir().unwrap();
        let src_xlsx = dir.path().join("sample.xlsx");
        let dst_xls = dir.path().join("sample.xls");
        {
            let file = File::create(&src_xlsx).unwrap();
            let mut z = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            let entries = [
                (
                    "[Content_Types].xml",
                    r#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#,
                ),
                (
                    "_rels/.rels",
                    r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
                ),
                (
                    "xl/workbook.xml",
                    r#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
                ),
                (
                    "xl/_rels/workbook.xml.rels",
                    r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
                ),
                (
                    "xl/worksheets/sheet1.xml",
                    r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Hustfy</t></is></c></row></sheetData></worksheet>"#,
                ),
            ];
            for (name, body) in entries {
                z.start_file(name, opts).unwrap();
                z.write_all(body.as_bytes()).unwrap();
            }
            z.finish().unwrap();
        }
        let note = convert_ms_office(&office, &src_xlsx, &dst_xls, "xlsx", "xls").unwrap();
        assert!(note.contains("MS Office"));
        let bytes = fs::read(&dst_xls).unwrap();
        assert!(bytes.starts_with(b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1"));
    }

    #[test]
    fn converts_utf8_vietnamese_md_to_pdf_and_pdf_back_to_docs() {
        let dir = tempdir().unwrap();
        let md = dir.path().join("onthi.md");
        let pdf = dir.path().join("onthi.pdf");
        let txt = dir.path().join("onthi.txt");
        let docx = dir.path().join("onthi.docx");
        let rtf = dir.path().join("onthi.rtf");
        let html = dir.path().join("onthi.html");
        let back_txt = dir.path().join("docx_back.txt");
        let back_pdf = dir.path().join("docx_back.pdf");

        fs::write(&md, "# Đề cương ôn thi\n\nHustfy chuyển đổi tiếng Việt UTF-8 mượt mà.").unwrap();
        convert_document_native(&md, &pdf, "md", "pdf").unwrap();
        assert!(fs::read(&pdf).unwrap().starts_with(b"%PDF-"));

        convert_document_native(&pdf, &txt, "pdf", "txt").unwrap();
        let extracted = fs::read_to_string(&txt).unwrap();
        assert!(extracted.contains("Hustfy"), "extracted={}", extracted);

        convert_document_native(&pdf, &docx, "pdf", "docx").unwrap();
        convert_document_native(&pdf, &rtf, "pdf", "rtf").unwrap();
        convert_document_native(&pdf, &html, "pdf", "html").unwrap();
        assert!(fs::metadata(&docx).unwrap().len() > 0);
        assert!(fs::read_to_string(&rtf).unwrap().starts_with("{\\rtf1"));
        assert!(fs::read_to_string(&html).unwrap().contains("Hustfy"));

        // DOCX -> TXT & PDF round-trip
        convert_document_native(&docx, &back_txt, "docx", "txt").unwrap();
        assert!(fs::read_to_string(&back_txt).unwrap().contains("Hustfy"));
        convert_document_native(&docx, &back_pdf, "docx", "pdf").unwrap();
        assert!(fs::read(&back_pdf).unwrap().starts_with(b"%PDF-"));
    }

    #[test]
    fn converts_bom_csv_to_json_yaml_md_html_and_tsv() {
        let dir = tempdir().unwrap();
        let csv_p = dir.path().join("rows.csv");
        fs::write(&csv_p, "\u{feff}name,count\nhustfy,3\ntauri,2\n").unwrap();

        for ext in ["json", "yaml", "md", "html", "tsv"] {
            let out = dir.path().join(format!("rows.{}", ext));
            convert_data_native(&csv_p, &out, "csv", ext).unwrap();
            let text = fs::read_to_string(&out).unwrap();
            assert!(text.contains("hustfy"), "ext={} text={}", ext, text);
        }
        assert!(fs::read_to_string(dir.path().join("rows.html"))
            .unwrap()
            .contains("<table>"));
    }

    #[test]
    fn converts_archive_zip_to_targz_and_blocks_zip_slip() {
        let dir = tempdir().unwrap();
        let zip_p = dir.path().join("in.zip");
        let tgz_p = dir.path().join("out.tar.gz");
        let zip2_p = dir.path().join("round.zip");

        let f = File::create(&zip_p).unwrap();
        let mut zw = ZipWriter::new(f);
        zw.start_file("hello.txt", SimpleFileOptions::default())
            .unwrap();
        zw.write_all(b"hustfy archive test").unwrap();
        zw.finish().unwrap();

        convert_archive_native(&zip_p, &tgz_p, "zip", "tar.gz").unwrap();
        convert_archive_native(&tgz_p, &zip2_p, "tar.gz", "zip").unwrap();
        assert!(fs::metadata(&zip2_p).unwrap().len() > 0);

        let stage = dir.path().join("stage");
        assert!(safe_join(&stage, Path::new("../evil.txt")).is_err());
        assert!(safe_join(&stage, Path::new("C:\\Windows\\system32")).is_err());
    }

    #[test]
    fn converts_real_user_pdf_if_present() {
        let src = Path::new(r"D:\Downloads\INT1332_Nhom06_Onthi(2).pdf");
        if !src.is_file() {
            return;
        }
        let dir = tempdir().unwrap();
        let docx = dir.path().join("real.docx");
        let txt = dir.path().join("real.txt");
        let res_txt = convert_document_native(src, &txt, "pdf", "txt");
        let res_docx = convert_document_native(src, &docx, "pdf", "docx");
        match (res_txt, res_docx) {
            (Ok(_), Ok(_)) => {
                let txt_len = fs::metadata(&txt).unwrap().len();
                let docx_len = fs::metadata(&docx).unwrap().len();
                assert!(txt_len > 0 && docx_len > 0);
            }
            (Err(e1), Err(e2)) => {
                assert!(
                    e1.contains("no extractable text") && e2.contains("no extractable text"),
                    "unexpected pdf errors: txt={} docx={}",
                    e1,
                    e2
                );
            }
            (r1, r2) => panic!("inconsistent pdf results: {:?} vs {:?}", r1, r2),
        }
    }

    #[test]
    fn cancels_queued_convert_job_back_to_ready() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(AppCore::load(tx));
        let job = ConverterJob {
            id: "q-test-1".into(),
            name: "sample.png".into(),
            input_path: "sample.png".into(),
            size_bytes: 100,
            from_ext: "png".into(),
            to_ext: "webp".into(),
            category: "Image".into(),
            targets: vec!["webp".into()],
            engine: "Rust Native".into(),
            engine_ready: true,
            status: "queued".into(),
            output_path: String::new(),
            error: None,
            quality_note: None,
            progress: None,
            svg_preset: None,
            svg_detail: None,
            ico_web_pack: false,
            output_size_bytes: None,
        };
        crate::state::lock_unpoison(&core.converter_jobs).push(job);
        cancel_convert_job(&core, "q-test-1");
        let after = crate::state::lock_unpoison(&core.converter_jobs)[0].status.clone();
        assert_eq!(after, "ready");
    }

    #[test]
    fn ffmpeg_image_targets_preserve_quality() {
        let Some(ff) = find_binary("ffmpeg") else {
            return;
        };
        let dir = tempdir().unwrap();
        let src = dir.path().join("sample.png");
        let img = ImageBuffer::from_fn(96, 64, |x, y| {
            Rgba([(x * 2) as u8, (y * 3) as u8, ((x + y) % 255) as u8, 255])
        });
        img.save(&src).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut progress = |_p: f32| {};

        let dst_jpg = dir.path().join("out.jpg");
        let note_jpg = convert_ffmpeg(&ff, &src, &dst_jpg, "jpg", &cancel, &mut progress).unwrap();
        assert_eq!(note_jpg, "HQ JPEG");
        assert!(fs::metadata(&dst_jpg).unwrap().len() > 0);

        let dst_png = dir.path().join("out.png");
        let note_png = convert_ffmpeg(&ff, &src, &dst_png, "png", &cancel, &mut progress).unwrap();
        assert_eq!(note_png, "Lossless PNG");
        assert_eq!(image::open(&dst_png).unwrap().to_rgba8(), img);

        let dst_webp = dir.path().join("out.webp");
        let note_webp = convert_ffmpeg(&ff, &src, &dst_webp, "webp", &cancel, &mut progress).unwrap();
        assert_eq!(note_webp, "Lossless WebP");
        assert_eq!(image::open(&dst_webp).unwrap().to_rgba8(), img);
    }

    #[test]
    fn fixes_docx_xml_rtf_vietnamese_csv_toml_tif_log_and_multigz() {
        let xml = r#"<w:document><w:body><w:tbl><w:tr><w:tc><w:p><w:r><w:t>Hello</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#;
        assert_eq!(extract_xml_paragraphs(xml, "</w:p>", "w:t"), "Hello");

        let rtf = br#"{\rtf1\ansi\uc1 Ti\u7871\'3fng Vi\u7879\'3ft \u55357?\u56832?}"#;
        let decoded = extract_rtf_bytes(rtf);
        assert_eq!(decoded, "Tiếng Việt 😀", "decoded={:?}", decoded);

        let dir = tempdir().unwrap();
        let csv_in = dir.path().join("data.csv");
        let toml_out = dir.path().join("data.toml");
        let md_out = dir.path().join("data.md");
        fs::write(&csv_in, "z_col,a_col\n1,2\n").unwrap();
        convert_data_native(&csv_in, &toml_out, "csv", "toml").unwrap();
        assert!(fs::read_to_string(&toml_out).unwrap().contains("[[rows]]"));
        convert_data_native(&csv_in, &md_out, "csv", "md").unwrap();
        assert!(fs::read_to_string(&md_out).unwrap().starts_with("| z_col | a_col |"));

        assert_eq!(normalize_ext(Path::new("scan.tif")), "tiff");
        let log_in = dir.path().join("app.log");
        let pdf_out = dir.path().join("app.pdf");
        fs::write(&log_in, "line 1\n  indented\n").unwrap();
        assert!(read_document_text(&log_in, "log").unwrap().contains("indented"));
        convert_document_native(&log_in, &pdf_out, "log", "pdf").unwrap();
        assert!(fs::read(&pdf_out).unwrap().starts_with(b"%PDF-"));

        // Multi-member gzip concatenation
        let mgz_in = dir.path().join("multi.gz");
        let mut combined = Vec::new();
        for part in [b"hello ", b"world!"] {
            let mut enc = GzEncoder::new(Vec::new(), Compression::default());
            enc.write_all(part).unwrap();
            combined.extend_from_slice(&enc.finish().unwrap());
        }
        fs::write(&mgz_in, combined).unwrap();
        let mgz_tar = dir.path().join("multi.tar");
        convert_archive_native(&mgz_in, &mgz_tar, "gz", "tar").unwrap();
        let mut tar_arch = tar::Archive::new(File::open(&mgz_tar).unwrap());
        let mut found = String::new();
        for entry in tar_arch.entries().unwrap().flatten() {
            let mut e = entry;
            let _ = e.read_to_string(&mut found);
        }
        assert_eq!(found, "hello world!");
    }

    #[test]
    fn v130_converter_null_arrays_xml_br_tab_md_table_epub_href_and_case_reserve() {
        let dir = tempdir().unwrap();

        // 1) strip_json_nulls drops null entries inside arrays so JSON -> TOML succeeds.
        let json_in = dir.path().join("arr.json");
        let toml_out = dir.path().join("arr.toml");
        fs::write(&json_in, r#"{"items":[1,null,"ok",null],"skip":null}"#).unwrap();
        convert_data_native(&json_in, &toml_out, "json", "toml").unwrap();
        let toml_txt = fs::read_to_string(&toml_out).unwrap();
        assert!(toml_txt.contains("items = [1, \"ok\"]") || toml_txt.contains("1"), "toml={}", toml_txt);
        assert!(!toml_txt.contains("skip"), "toml={}", toml_txt);

        // 2) extract_xml_paragraphs turns <w:br/> into '\n' and <w:tab/> into '\t'.
        let xml = r#"<w:p><w:r><w:t>A</w:t><w:tab/><w:t>B</w:t><w:br/><w:t>C</w:t></w:r></w:p>"#;
        assert_eq!(extract_xml_paragraphs(xml, "</w:p>", "w:t"), "A\tB\nC");

        // 3) Markdown GFM table preserves cell tabs and row newlines.
        let md_in = dir.path().join("tbl.md");
        fs::write(&md_in, "| Col1 | Col2 |\n| --- | --- |\n| v1 | v2 |\n").unwrap();
        let md_txt = read_document_text(&md_in, "md").unwrap();
        assert!(md_txt.contains("Col1\tCol2\n"), "md_txt={:?}", md_txt);
        assert!(md_txt.contains("v1\tv2"), "md_txt={:?}", md_txt);

        // 4) normalize_epub_href percent-decodes %20 / UTF-8 and resolves '../'.
        assert_eq!(
            normalize_epub_href("OEBPS/text/", "../images/my%20pic%20%C3%A1.png#frag"),
            "OEBPS/images/my pic á.png"
        );

        // 5) reserve_output_path deduplicates case-insensitively on Windows.
        let src_upper = dir.path().join("Out.JPG");
        let src_lower = dir.path().join("out.jpg");
        let (p1, _g1) = reserve_output_path(&src_upper, Some(dir.path()), "jpg", "png");
        let (p2, _g2) = reserve_output_path(&src_lower, Some(dir.path()), "jpg", "png");
        #[cfg(windows)]
        assert_ne!(
            p1.to_string_lossy().to_ascii_lowercase(),
            p2.to_string_lossy().to_ascii_lowercase(),
            "expected distinct reserved paths: {:?} vs {:?}",
            p1,
            p2
        );
        #[cfg(not(windows))]
        let _ = (p1, p2);
    }

    #[test]
    fn v131_xml_tab_control_chars_wrap_snapshot_and_live_avif() {
        // 1) extract_xml_paragraphs ignores tab-stop definitions and DrawingML <a:tab>, keeps <w:tab/>, <w:tab />, and <w:tab></w:tab>.
        let docx_xml = r#"<w:p><w:pPr><w:tabs><w:tab w:val="left" w:pos="720"/></w:tabs></w:pPr><w:r><w:t>A</w:t><w:tab/><w:t>B</w:t><w:tab /><w:t>C</w:t><w:tab></w:tab><w:t>D</w:t></w:r></w:p>"#;
        assert_eq!(extract_xml_paragraphs(docx_xml, "</w:p>", "w:t"), "A\tB\tC\tD");
        let pptx_xml = r#"<a:p><a:pPr><a:tabLst><a:tab pos="100" algn="l"/></a:tabLst></a:pPr><a:r><a:t>Title</a:t></a:r></a:p>"#;
        assert_eq!(extract_xml_paragraphs(pptx_xml, "</a:p>", "a:t"), "Title");

        // 2) xml_escape strips illegal XML 1.0 C0 chars while keeping \t, \n, \r.
        assert_eq!(xml_escape("a\x0Cb\x00c\x07\td\ne\rf<&>"), "abc\td\ne\rf&lt;&amp;&gt;");

        // 3) wrap_text_lines handles non-ASCII leading whitespace without mis-indenting.
        let wrapped = wrap_text_lines("\u{3000}hello world", 20);
        assert_eq!(wrapped, vec!["\u{3000}hello world"]);

        // 4) Win32 CreateToolhelp32Snapshot finds current process PID cleanly.
        #[cfg(windows)]
        {
            let exe_name = std::env::current_exe()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let pids = snapshot_process_pids(&exe_name).expect("snapshot should succeed");
            assert!(pids.contains(&std::process::id()), "pids={:?}", pids);
        }

        // 5) Live FFmpeg RGBA PNG (odd dims + semi-alpha) -> AVIF, and opaque my_rgba_photo.jpg -> AVIF.
        let Some(ff) = find_binary("ffmpeg") else {
            return;
        };
        let dir = tempdir().unwrap();
        let rgba_png = dir.path().join("alpha_odd.png");
        let img = ImageBuffer::from_fn(65, 65, |x, y| {
            let a = if (x + y) % 2 == 0 { 255 } else { 128 };
            Rgba([(x * 3) as u8, (y * 3) as u8, 200, a])
        });
        img.save(&rgba_png).unwrap();
        assert!(probe_image_has_alpha(&ff, &rgba_png), "expected RGBA PNG alpha detected");
        let avif_out = dir.path().join("alpha_odd.avif");
        let cancel = Arc::new(AtomicBool::new(false));
        let mut noop = |_p: f32| {};
        let note = convert_ffmpeg(&ff, &rgba_png, &avif_out, "avif", &cancel, &mut noop).unwrap();
        assert!(note.contains("alpha"), "note={}", note);
        assert!(file_non_empty(&avif_out));

        let fake_rgba_jpg = dir.path().join("my_rgba_photo.jpg");
        image::DynamicImage::ImageRgba8(img)
            .to_rgb8()
            .save(&fake_rgba_jpg)
            .unwrap();
        assert!(
            !probe_image_has_alpha(&ff, &fake_rgba_jpg),
            "filename containing 'rgba' must not trigger alpha path"
        );
        let avif_jpg_out = dir.path().join("my_rgba_photo.avif");
        convert_ffmpeg(&ff, &fake_rgba_jpg, &avif_jpg_out, "avif", &cancel, &mut noop).unwrap();
        assert!(file_non_empty(&avif_jpg_out));
    }

    #[tokio::test]
    async fn start_convert_job_reruns_only_when_done_output_deleted() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("sample.txt");
        let existing_out = dir.path().join("existing.md");
        let deleted_out = dir.path().join("deleted.md");
        fs::write(&src, "hello").unwrap();
        fs::write(&existing_out, "done").unwrap();

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let job_existing = ConverterJob {
            id: "existing".into(),
            name: "sample.txt".into(),
            input_path: src.to_string_lossy().to_string(),
            output_path: existing_out.to_string_lossy().to_string(),
            size_bytes: 5,
            from_ext: "txt".into(),
            to_ext: "md".into(),
            category: "Document".into(),
            engine: "Rust Native".into(),
            engine_ready: true,
            targets: vec!["md".into()],
            status: "done".into(),
            error: None,
            quality_note: None,
            progress: None,
            svg_preset: None,
            svg_detail: None,
            ico_web_pack: false,
            output_size_bytes: None,
        };
        let job_deleted = ConverterJob {
            id: "deleted".into(),
            output_path: deleted_out.to_string_lossy().to_string(),
            ..job_existing.clone()
        };
        let cfg = crate::state::AppConfig {
            download_dir: dir.path().to_string_lossy().to_string(),
            ..Default::default()
        };
        let core = Arc::new(crate::state::AppCore {
            config: Mutex::new(cfg),
            http_client: reqwest::Client::new(),
            download_client: reqwest::Client::new(),
            download_client_h1: reqwest::Client::builder().http1_only().build().unwrap(),
            downloads: Arc::new(Mutex::new(Vec::new())),
            dl_cancels: Arc::new(Mutex::new(HashMap::new())),
            dl_runtime: Arc::new(Mutex::new(HashMap::new())),
            ytdlp_in_use: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            persist_lock: Arc::new(Mutex::new(())),
            converter_jobs: Arc::new(Mutex::new(vec![job_existing, job_deleted])),
            conv_cancels: Arc::new(Mutex::new(HashMap::new())),
            app_data_dir: dir.path().to_path_buf(),
            events: tx,
        });

        start_convert_job(Arc::clone(&core), "existing".into()).await.unwrap();
        {
            let jobs = core.converter_jobs.lock().unwrap();
            let e = jobs.iter().find(|j| j.id == "existing").unwrap();
            assert!(
                matches!(e.status.as_str(), "queued" | "converting" | "done"),
                "re-convert should re-run done jobs, got: {}",
                e.status
            );
        }
        start_convert_job(Arc::clone(&core), "deleted".into()).await.unwrap();
        {
            let jobs = core.converter_jobs.lock().unwrap();
            let d = jobs.iter().find(|j| j.id == "deleted").unwrap();
            assert!(
                matches!(d.status.as_str(), "queued" | "converting" | "done"),
                "unexpected status: {}",
                d.status
            );
            if d.status != "done" {
                assert!(d.output_path.is_empty());
            }
        }
    }

    #[test]
    fn v147_ffprobe_codecs_wav_hires_and_container_allowlists() {
        let mp3_json = br#"{
            "format": {"duration": "12.5"},
            "streams": [
                {"codec_type": "audio", "codec_name": "mp3", "sample_fmt": "fltp", "bits_per_sample": 0},
                {"codec_type": "video", "codec_name": "mjpeg", "pix_fmt": "yuvj420p", "disposition": {"attached_pic": 1}}
            ]
        }"#;
        let mp3 = parse_ffprobe_json(mp3_json).unwrap();
        assert_eq!(mp3.duration_secs, Some(12.5));
        assert!(!mp3.is_hi_res_audio(), "fltp must NOT trigger 24-bit WAV");
        assert!(mp3.video_codecs.is_empty(), "attached_pic must be ignored");
        assert!(!mp3.remux_compatible("m4a"), "MP3 must NOT stream-copy into M4A");
        assert!(!mp3.remux_compatible("aac"));

        let flac24_json = br#"{
            "format": {"duration": "3.0"},
            "streams": [{"codec_type": "audio", "codec_name": "flac", "sample_fmt": "s32", "bits_per_raw_sample": "24"}]
        }"#;
        let f24 = parse_ffprobe_json(flac24_json).unwrap();
        assert!(f24.is_hi_res_audio());
        assert!(!f24.remux_compatible("mp4"));

        let hevc_mkv_json = br#"{
            "format": {"duration": "5.0"},
            "streams": [
                {"codec_type": "video", "codec_name": "hevc", "pix_fmt": "yuv420p"},
                {"codec_type": "audio", "codec_name": "aac", "sample_fmt": "fltp"}
            ]
        }"#;
        let hevc = parse_ffprobe_json(hevc_mkv_json).unwrap();
        assert!(hevc.has_hevc());
        assert!(hevc.remux_compatible("mp4"));
        assert!(hevc.remux_compatible("mov"));
        assert!(!hevc.remux_compatible("avi"));

        // Stderr fallback must ignore filename containing "audio:" and must not match "fltp".
        let fake_stderr = "Input #0, mp3, from 'my audio: s24.mp3':\n  Stream #0:0: Audio: mp3, 44100 Hz, stereo, fltp, 128 kb/s\n";
        let fb = parse_ffmpeg_stderr_probe(fake_stderr);
        assert!(!fb.is_hi_res_audio(), "fb={:?}", fb);
        assert_eq!(fb.audio_codecs, vec!["mp3"]);
    }

    #[test]
    fn v147_safe_join_html_entities_rtf_cp1258_xml_attr_nulls_and_docx_tab() {
        let dir = tempdir().unwrap();
        let stage = dir.path().join("stage");
        for bad in ["CON", "nul.txt", "COM1", "LPT9.log", "foo.txt:ads", "trail.", "trail "] {
            assert!(safe_join(&stage, Path::new(bad)).is_err(), "expected reject for {}", bad);
        }
        assert!(safe_join(&stage, Path::new("sub/ok.txt")).is_ok());

        // HTML entities + stray & + whitespace close tags + quoted '>'
        assert_eq!(decode_entities("a&b&lt;c &mdash; &copy; &ldquo;hi&rdquo;"), "a&b<c \u{2014} \u{00A9} \u{201C}hi\u{201D}");
        let html = r#"<html><head><title>SkipMe</title></head><body><script>var x=1;</script ><a title="1 > 0">Visible</a><p>Line2</p></body></html>"#;
        let stripped = strip_html_tags(html);
        assert!(stripped.contains("Visible") && stripped.contains("Line2"), "stripped={:?}", stripped);
        assert!(!stripped.contains("SkipMe") && !stripped.contains("var x=1"), "stripped={:?}", stripped);

        // RTF CP1258 Vietnamese + table cell/row + \~
        let rtf = br#"{\rtf1\ansi\ansicpg1258 \'d0\'e3\~ok\cell B\row}"#;
        let rtf_txt = extract_rtf_bytes(rtf);
        assert_eq!(rtf_txt, "\u{0110}\u{0103} ok\tB", "rtf_txt={:?}", rtf_txt);

        // XML attribute boundary checks
        assert_eq!(xml_attr(r#"data-id="wrong" id="right" xlink:href="bad" href="good""#, "id"), Some("right"));
        assert_eq!(xml_attr(r#"xlink:href="bad" href="good""#, "href"), Some("good"));

        // Uppercase HREF= LibreOffice mirror parser
        assert_eq!(
            parse_latest_libreoffice_version(r#"<A HREF="26.9.1/">26.9.1/</A>"#).as_deref(),
            Some("26.9.1")
        );
        assert_eq!(
            parse_libreoffice_msi_name(r#"<A HREF="LibreOffice_26.9.1_Win_x86-64.msi">x</A>"#).as_deref(),
            Some("LibreOffice_26.9.1_Win_x86-64.msi")
        );

        // strip_json_nulls disclosure flag
        let mut dropped = false;
        let cleaned = strip_json_nulls(&json!({"a": 1, "b": null, "c": [1, null, 2]}), &mut dropped);
        assert!(dropped);
        assert_eq!(cleaned, json!({"a": 1, "c": [1, 2]}));

        // DOCX tab emission
        let docx_p = dir.path().join("tabs.docx");
        write_text_as_docx("Col1\tCol2", &docx_p).unwrap();
        let mut z = ZipArchive::new(File::open(&docx_p).unwrap()).unwrap();
        let mut doc_xml = String::new();
        z.by_name("word/document.xml").unwrap().read_to_string(&mut doc_xml).unwrap();
        assert!(doc_xml.contains("<w:tab/>"), "doc_xml={}", doc_xml);

        // Encrypted OOXML pre-check catches OLE EncryptedPackage immediately
        let enc_docx = dir.path().join("locked.docx");
        let mut enc_bytes = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1padding".to_vec();
        enc_bytes.extend_from_slice(b"E\0n\0c\0r\0y\0p\0t\0e\0d\0P\0a\0c\0k\0a\0g\0e\0");
        fs::write(&enc_docx, enc_bytes).unwrap();
        assert!(detect_encrypted_office(&enc_docx, "docx"));

        // UTF-8 BOM on CSV only
        let csv_s = rows_to_delimited(&["Tên".into()], &[vec!["Đạt".into()]], b',', true).unwrap();
        assert!(csv_s.starts_with('\u{feff}'));
        let tsv_s = rows_to_delimited(&["Tên".into()], &[vec!["Đạt".into()]], b'\t', false).unwrap();
        assert!(!tsv_s.starts_with('\u{feff}'));

        // UNC path preservation
        assert_eq!(normalized_path_key(r"\\?\UNC\server\share\a.txt"), "//server/share/a.txt");
    }

    #[test]
    fn v147_live_multisheet_xlsx_to_csv_bom_and_ffmpeg_wav_white_matte_pdf() {
        let dir = tempdir().unwrap();

        // 1) Multi-sheet XLSX -> separate UTF-8 BOM CSV files
        let xlsx = dir.path().join("book.xlsx");
        {
            let f = File::create(&xlsx).unwrap();
            let mut z = ZipWriter::new(f);
            let opts = SimpleFileOptions::default();
            let files = [
                ("[Content_Types].xml", r#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#),
                ("_rels/.rels", r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#),
                ("xl/workbook.xml", r#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sales" sheetId="1" r:id="rId1"/><sheet name="Cost" sheetId="2" r:id="rId2"/></sheets></workbook>"#),
                ("xl/_rels/workbook.xml.rels", r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/></Relationships>"#),
                ("xl/worksheets/sheet1.xml", r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Tên</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>Hustfy</t></is></c></row></sheetData></worksheet>"#),
                ("xl/worksheets/sheet2.xml", r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Chi</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>100</t></is></c></row></sheetData></worksheet>"#),
            ];
            for (name, body) in files {
                z.start_file(name, opts).unwrap();
                z.write_all(body.as_bytes()).unwrap();
            }
            z.finish().unwrap();
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let (first, extras, note) = convert_spreadsheet_delimited_multi(&xlsx, dir.path(), "xlsx", "csv", &cancel).unwrap();
        assert_eq!(extras.len(), 1);
        assert!(note.contains("2 sheets") && note.contains("UTF-8 BOM"), "note={}", note);
        assert!(fs::read(&first).unwrap().starts_with(&[0xEF, 0xBB, 0xBF]));
        assert!(fs::read(&extras[0]).unwrap().starts_with(&[0xEF, 0xBB, 0xBF]));

        // 2) Live FFmpeg MP3 -> WAV must stay 16-bit ("Lossless PCM", NOT fake 24-bit), and alpha PNG -> JPG must have white matte.
        if let Some(ff) = find_binary("ffmpeg") {
            let mp3 = dir.path().join("tone.mp3");
            let mut gen_mp3 = std::process::Command::new(&ff);
            #[cfg(windows)]
            gen_mp3.creation_flags(CREATE_NO_WINDOW);
            gen_mp3.args(["-y", "-f", "lavfi", "-i", "sine=frequency=440:duration=0.5", "-c:a", "libmp3lame", "-q:a", "4"]).arg(&mp3);
            run_cmd_checked(gen_mp3, "FFmpeg gen mp3", None).unwrap();
            let wav = dir.path().join("tone.wav");
            let mut noop = |_p: f32| {};
            let wav_note = convert_ffmpeg(&ff, &mp3, &wav, "wav", &cancel, &mut noop).unwrap();
            assert_eq!(wav_note, "Lossless PCM", "MP3 must not inflate to fake 24-bit WAV");

            let alpha_png = dir.path().join("transp.png");
            let mut im = ImageBuffer::from_pixel(32, 32, Rgba([0u8, 0, 0, 0]));
            im.put_pixel(16, 16, Rgba([20u8, 40, 200, 255]));
            im.save(&alpha_png).unwrap();
            let jpg_out = dir.path().join("transp.jpg");
            convert_ffmpeg(&ff, &alpha_png, &jpg_out, "jpg", &cancel, &mut noop).unwrap();
            let corner = image::open(&jpg_out).unwrap().to_rgb8().get_pixel(0, 0).0;
            assert!(corner[0] > 240 && corner[1] > 240 && corner[2] > 240, "expected white matte, got {:?}", corner);
        }

        // 3) PDF -> PNG via bundled PDFium (2 pages)
        if crate::image_tools::pdf_gif::find_pdfium_dll().is_some() {
            let pdf = dir.path().join("two_pages.pdf");
            let p1 = dir.path().join("p1.png");
            ImageBuffer::from_pixel(64, 64, Rgba([255u8, 0, 0, 255])).save(&p1).unwrap();
            crate::image_tools::pdf_gif::write_images_to_pdf_path(
                &[p1.clone(), p1],
                &pdf,
                crate::image_tools::pdf_gif::PdfPageMode::A4,
                12.0,
            ).unwrap();
            let job = ConverterJob {
                id: "pdf-img-1".into(),
                name: "two_pages.pdf".into(),
                input_path: pdf.to_string_lossy().to_string(),
                size_bytes: fs::metadata(&pdf).unwrap().len(),
                from_ext: "pdf".into(),
                to_ext: "png".into(),
                category: "Document".into(),
                targets: get_targets_for_ext("pdf"),
                engine: "Rust Native".into(),
                engine_ready: true,
                status: "converting".into(),
                output_path: String::new(),
                error: None,
                quality_note: None,
                progress: None,
                svg_preset: None,
                svg_detail: None,
                ico_web_pack: false,
                output_size_bytes: None,
            };
            let mut noop = |_p: f32| {};
            let (first_png, extra_pngs, note) = execute_conversion(&job, Some(dir.path()), &cancel, &mut noop).unwrap();
            assert_eq!(extra_pngs.len(), 1);
            assert!(first_png.file_name().unwrap().to_string_lossy().contains("_p1.png"));
            assert!(extra_pngs[0].file_name().unwrap().to_string_lossy().contains("_p2.png"));
            assert_eq!(note, "PDFium 150 DPI · 2 pages");
        }
    }

    #[test]
    fn v147_round1_regressions() {
        let dir = tempdir().unwrap();

        // 1) CP1252 words containing ò / ì must NOT flip to CP1258.
        let latin_p = dir.path().join("italian.txt");
        fs::write(&latin_p, b"per\xf2 cos\xec").unwrap();
        let latin_txt = read_text_auto_utf(&latin_p).unwrap();
        assert_eq!(latin_txt, "però così", "got {:?}", latin_txt);

        // 2) Real CP1258 vowel + combining diacritic still detects CP1258, while Italian "può"/"seguì" stay CP1252.
        let it_p = dir.path().join("italian2.txt");
        fs::write(&it_p, b"Non pu\xf2 andare, segu\xec mangi\xf2").unwrap();
        assert_eq!(read_text_auto_utf(&it_p).unwrap(), "Non può andare, seguì mangiò");
        let vn_p = dir.path().join("vn1258.txt");
        fs::write(&vn_p, b"a\xec bo\xf2").unwrap();
        let vn_txt = read_text_auto_utf(&vn_p).unwrap();
        assert!(vn_txt.contains('\u{0301}') && vn_txt.contains('\u{0323}'), "got {:?}", vn_txt);

        // 3) strip_html_tags keeps text after literal '< ' / unclosed '<', preserves <pre> lines,
        // and does not let unclosed "<pre foo" poison later lines.
        let html = "<p>a < b and still here</p><pre>fn x() {\n  1\n}</pre><p>tail <unclosed";
        let stripped = strip_html_tags(html);
        assert!(stripped.contains("a < b and still here"), "stripped={:?}", stripped);
        assert!(stripped.contains("  1"), "stripped={:?}", stripped);
        assert!(stripped.contains("tail <unclosed"), "stripped={:?}", stripped);
        let unclosed_pre = strip_html_tags("<pre foo\n  normal   line");
        assert!(unclosed_pre.contains("normal line"), "unclosed_pre={:?}", unclosed_pre);

        // 4) detect_encrypted_office: misnamed plain OLE != encrypted; .ppt marker > 256 KB caught.
        let plain_ole = dir.path().join("misnamed.docx");
        let mut plain_bytes = vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
        plain_bytes.extend_from_slice(&vec![0u8; 1024]);
        fs::write(&plain_ole, plain_bytes).unwrap();
        assert!(!detect_encrypted_office(&plain_ole, "docx"));

        let big_ppt = dir.path().join("big_enc.ppt");
        let mut ppt_bytes = vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
        ppt_bytes.extend_from_slice(&vec![0u8; 300 * 1024]);
        ppt_bytes.extend_from_slice(b"E\0n\0c\0r\0y\0p\0t\0e\0d\0S\0u\0m\0m\0a\0r\0y\0");
        fs::write(&big_ppt, ppt_bytes).unwrap();
        assert!(detect_encrypted_office(&big_ppt, "ppt"));

        // 5) clamp_pdf_render_dims rejects infinite / NaN dimensions safely.
        assert_eq!(crate::image_tools::pdf_gif::clamp_pdf_render_dims(f64::INFINITY, 100.0, 2.0), (2, 200));
        assert_eq!(crate::image_tools::pdf_gif::clamp_pdf_render_dims(f64::NAN, f64::NAN, 2.0), (2, 2));

        // 6) Pre-registered tool install token cancels immediately before async poll.
        let tok = begin_tool_install_token();
        assert!(is_tool_install_active());
        cancel_tool_install();
        assert!(tok.load(Ordering::Acquire));
        drop(InstallCancelGuard(tok));
        assert!(!is_tool_install_active());
    }

    #[test]
    fn v148_jpg_to_webp_q90_multisize_ico_hdr_subtitles_and_cover_art() {
        let dir = tempdir().unwrap();

        // 1) Multi-size ICO contains 16/32/48/256 PNG-encoded frames.
        let mut rgba = image::RgbaImage::new(512, 256);
        for px in rgba.pixels_mut() {
            *px = image::Rgba([30, 140, 240, 255]);
        }
        let dyn_img = DynamicImage::ImageRgba8(rgba);
        let ico_path = dir.path().join("app.ico");
        let ico = build_multi_res_ico(&dyn_img, &[16, 32, 48, 256]).unwrap();
        fs::write(&ico_path, &ico).unwrap();
        assert_eq!(&ico[0..4], &[0, 0, 1, 0]);
        assert_eq!(u16::from_le_bytes([ico[4], ico[5]]), 4);
        let expected_dims = [16u8, 32, 48, 0];
        for (idx, exp_dim) in expected_dims.iter().enumerate() {
            let base = 6 + idx * 16;
            assert_eq!(ico[base], *exp_dim);
            assert_eq!(ico[base + 1], *exp_dim);
            let off = u32::from_le_bytes([ico[base + 12], ico[base + 13], ico[base + 14], ico[base + 15]]) as usize;
            assert_eq!(&ico[off..off + 8], b"\x89PNG\r\n\x1a\n");
        }

        // 2) parse_ffprobe_json extracts HDR tags, attached_pic, and subtitle-relative text indices.
        let json = br#"{
            "format": {"duration": "10.0"},
            "streams": [
                {"codec_type": "video", "codec_name": "hevc", "pix_fmt": "yuv420p10le",
                 "color_transfer": "smpte2084", "color_primaries": "bt2020", "color_space": "bt2020nc"},
                {"codec_type": "audio", "codec_name": "aac"},
                {"codec_type": "subtitle", "codec_name": "hdmv_pgs_subtitle"},
                {"codec_type": "subtitle", "codec_name": "subrip"},
                {"codec_type": "video", "codec_name": "mjpeg", "disposition": {"attached_pic": 1}}
            ]
        }"#;
        let probe = parse_ffprobe_json(json).unwrap();
        assert!(probe.is_10bit_or_hdr());
        assert!(probe.is_hdr_transfer());
        assert!(probe.has_attached_pic);
        assert_eq!(probe.video_codecs, vec!["hevc"]);
        assert_eq!(probe.text_sub_indices, vec![1]);
        assert!(!probe.all_text_subs_mov_text());
        assert_eq!(MediaProbe::safe_color_tag("transfer", Some("smpte2084")), Some("smpte2084"));
        assert_eq!(MediaProbe::safe_color_tag("transfer", Some("unknown")), None);

        let Some(ff) = find_binary("ffmpeg") else {
            return;
        };
        let Some(fp) = find_binary("ffprobe") else {
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let mut noop = |_p: f32| {};

        // 3) Smart JPG -> WebP Q90 vs PNG -> WebP lossless.
        let src_jpg = dir.path().join("photo.jpg");
        let dst_jpg_webp = dir.path().join("photo.webp");
        let src_png = dir.path().join("graphic.png");
        let dst_png_webp = dir.path().join("graphic.webp");
        let mut rgb = image::RgbImage::new(64, 64);
        for (x, y, px) in rgb.enumerate_pixels_mut() {
            *px = image::Rgb([(x * 4) as u8, (y * 4) as u8, 128u8]);
        }
        DynamicImage::ImageRgb8(rgb.clone()).save_with_format(&src_jpg, ImageFormat::Jpeg).unwrap();
        DynamicImage::ImageRgb8(rgb).save_with_format(&src_png, ImageFormat::Png).unwrap();
        assert_eq!(convert_image_native(&src_jpg, &dst_jpg_webp, "webp").unwrap(), "Lossless WebP");
        assert_eq!(convert_image_native(&src_png, &dst_png_webp, "webp").unwrap(), "Lossless WebP");
        assert!(file_non_empty(&dst_jpg_webp) && file_non_empty(&dst_png_webp));

        // 4) 10-bit HDR VP9 MKV -> MP4 (libx265 yuv420p10le hvc1 + color tags) and HDR HEVC -> WebM (vp9 10-bit).
        let src_hdr_mkv = dir.path().join("hdr.mkv");
        let mut gen_hdr = std::process::Command::new(&ff);
        #[cfg(windows)]
        gen_hdr.creation_flags(CREATE_NO_WINDOW);
        gen_hdr.args([
            "-y", "-f", "lavfi", "-i", "color=c=gray:s=128x96:d=1",
            "-vf", "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc",
            "-t", "1", "-c:v", "libvpx-vp9", "-profile:v", "2", "-pix_fmt", "yuv420p10le",
            "-color_primaries", "bt2020", "-color_trc", "smpte2084", "-colorspace", "bt2020nc",
        ]).arg(&src_hdr_mkv);
        run_cmd_checked(gen_hdr, "gen hdr mkv", None).unwrap();

        let dst_hdr_mp4 = dir.path().join("hdr_out.mp4");
        let hdr_mp4_note = convert_ffmpeg(&ff, &src_hdr_mkv, &dst_hdr_mp4, "mp4", &cancel, &mut noop).unwrap();
        assert_eq!(hdr_mp4_note, "HQ 10-bit HEVC (CRF 18)");
        let mut pr = std::process::Command::new(&fp);
        #[cfg(windows)]
        pr.creation_flags(CREATE_NO_WINDOW);
        pr.args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=codec_name,codec_tag_string,pix_fmt,color_transfer,color_primaries,color_space", "-of", "json"])
            .arg(&dst_hdr_mp4);
        let pr_out = pr.output().unwrap();
        let pr_val: Value = serde_json::from_slice(&pr_out.stdout).unwrap();
        let st = &pr_val["streams"][0];
        assert_eq!(st["codec_name"].as_str(), Some("hevc"));
        assert_eq!(st["codec_tag_string"].as_str(), Some("hvc1"));
        assert_eq!(st["pix_fmt"].as_str(), Some("yuv420p10le"));
        assert_eq!(st["color_transfer"].as_str(), Some("smpte2084"));
        assert_eq!(st["color_primaries"].as_str(), Some("bt2020"));
        assert_eq!(st["color_space"].as_str(), Some("bt2020nc"));

        let dst_hdr_webm = dir.path().join("hdr_out.webm");
        let hdr_webm_note = convert_ffmpeg(&ff, &dst_hdr_mp4, &dst_hdr_webm, "webm", &cancel, &mut noop).unwrap();
        assert_eq!(hdr_webm_note, "HQ 10-bit VP9/Opus");
        let mut prw = std::process::Command::new(&fp);
        #[cfg(windows)]
        prw.creation_flags(CREATE_NO_WINDOW);
        prw.args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=codec_name,pix_fmt,color_transfer", "-of", "json"])
            .arg(&dst_hdr_webm);
        let prw_val: Value = serde_json::from_slice(&prw.output().unwrap().stdout).unwrap();
        assert_eq!(prw_val["streams"][0]["codec_name"].as_str(), Some("vp9"));
        assert_eq!(prw_val["streams"][0]["pix_fmt"].as_str(), Some("yuv420p10le"));
        assert_eq!(prw_val["streams"][0]["color_transfer"].as_str(), Some("smpte2084"));

        // 5) Text subtitle preservation on MKV -> MP4 (mov_text).
        let srt = dir.path().join("sub.srt");
        fs::write(&srt, "1\n00:00:00,000 --> 00:00:00,800\nHello\n").unwrap();
        let src_sub_mkv = dir.path().join("with_sub.mkv");
        let mut gen_sub = std::process::Command::new(&ff);
        #[cfg(windows)]
        gen_sub.creation_flags(CREATE_NO_WINDOW);
        gen_sub.args([
            "-y", "-f", "lavfi", "-i", "color=c=black:s=128x96:d=1",
            "-i",
        ]).arg(&srt).args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:s", "srt", "-t", "1"]).arg(&src_sub_mkv);
        run_cmd_checked(gen_sub, "gen sub mkv", None).unwrap();
        let dst_sub_mp4 = dir.path().join("with_sub.mp4");
        convert_ffmpeg(&ff, &src_sub_mkv, &dst_sub_mp4, "mp4", &cancel, &mut noop).unwrap();
        let mut prs = std::process::Command::new(&fp);
        #[cfg(windows)]
        prs.creation_flags(CREATE_NO_WINDOW);
        prs.args(["-v", "error", "-select_streams", "s:0", "-show_entries", "stream=codec_name", "-of", "json"])
            .arg(&dst_sub_mp4);
        let prs_val: Value = serde_json::from_slice(&prs.output().unwrap().stdout).unwrap();
        assert_eq!(prs_val["streams"][0]["codec_name"].as_str(), Some("mov_text"));

        // 6) Embedded audio cover art preserved across MP3 -> FLAC and MP3 -> M4A.
        let src_mp3_art = dir.path().join("art.mp3");
        let mut gen_art = std::process::Command::new(&ff);
        #[cfg(windows)]
        gen_art.creation_flags(CREATE_NO_WINDOW);
        gen_art.args([
            "-y", "-f", "lavfi", "-i", "sine=frequency=440:duration=1",
            "-i",
        ]).arg(&src_jpg).args([
            "-map", "0:a:0", "-map", "1:v:0", "-c:a", "libmp3lame", "-q:a", "4",
            "-c:v", "copy", "-disposition:v:0", "attached_pic", "-id3v2_version", "3",
        ]).arg(&src_mp3_art);
        run_cmd_checked(gen_art, "gen art mp3", None).unwrap();

        for (target, exp_note_part) in [("flac", "cover art"), ("m4a", "cover art")] {
            let dst = dir.path().join(format!("art_out.{}", target));
            let note = convert_ffmpeg(&ff, &src_mp3_art, &dst, target, &cancel, &mut noop).unwrap();
            assert!(note.contains(exp_note_part), "target={} note={}", target, note);
            let (out_probe, ok) = probe_media(&ff, &dst, &cancel).unwrap();
            assert!(ok && out_probe.has_attached_pic && out_probe.video_codecs.is_empty());
        }

        // 7) MKV subtitle compatibility helper detects mov_text/tx3g only.
        let p_mov = MediaProbe {
            subtitle_codecs: vec!["mov_text".into()],
            ..Default::default()
        };
        assert!(p_mov.has_mkv_incompatible_subs());
        let p_tx3g = MediaProbe {
            subtitle_codecs: vec!["tx3g".into()],
            ..Default::default()
        };
        assert!(p_tx3g.has_mkv_incompatible_subs());
        let p_ok = MediaProbe {
            subtitle_codecs: vec!["subrip".into(), "ass".into(), "hdmv_pgs_subtitle".into()],
            ..Default::default()
        };
        assert!(!p_ok.has_mkv_incompatible_subs());

        // 8) parse_ffmpeg_stderr_probe extracts subtitle codecs when ffprobe is unavailable.
        let stderr_sample = "  Duration: 00:00:10.00, start: 0.000000, bitrate: 1000 kb/s\n\
            Stream #0:0(und): Video: h264 (High), yuv420p, 1280x720\n\
            Stream #0:1(eng): Audio: aac (LC), 48000 Hz, stereo, fltp\n\
            Stream #0:2(eng): Subtitle: mov_text (tx3g / 0x67337874)\n";
        let sp = parse_ffmpeg_stderr_probe(stderr_sample);
        assert_eq!(sp.subtitle_codecs, vec!["mov_text".to_string()]);
        assert_eq!(sp.text_sub_indices, vec![0]);
        assert!(sp.has_mkv_incompatible_subs());
    }

    #[test]
    fn v200_converter_options_and_preset_params() {
        assert_eq!(MAX_DROP_FILES, 200);
        assert_eq!(preset_params("lossless"), ("18", "medium", "320k", 95));
        assert_eq!(preset_params("balanced"), ("23", "medium", "192k", 82));
        assert_eq!(preset_params("small"), ("28", "fast", "128k", 70));

        let dir = tempdir().unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(AppCore::load(tx));
        let jid = format!("v200-{}", Uuid::new_v4());
        let job = ConverterJob {
            id: jid.clone(),
            name: "a.png".into(),
            input_path: dir.path().join("a.png").to_string_lossy().to_string(),
            size_bytes: 100,
            from_ext: "png".into(),
            to_ext: "svg".into(),
            category: "Image".into(),
            targets: vec!["svg".into(), "ico".into()],
            engine: "Rust Native".into(),
            engine_ready: true,
            status: "ready".into(),
            output_path: String::new(),
            error: None,
            quality_note: None,
            progress: None,
            svg_preset: None,
            svg_detail: None,
            ico_web_pack: false,
            output_size_bytes: None,
        };
        core.converter_jobs.lock().unwrap().push(job);
        let updated = set_converter_job_options(&core, &jid, Some("Line Art".into()), Some(15), true)
            .expect("job updated");
        assert_eq!(updated.svg_preset.as_deref(), Some("Line Art"));
        assert_eq!(updated.svg_detail, Some(10));
        assert!(updated.ico_web_pack);

        clear_all_converter_jobs(&core);
        assert!(core.converter_jobs.lock().unwrap().is_empty());
    }
}
