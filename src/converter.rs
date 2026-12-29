use crate::events::{CoreEvent, EventTx};
use crate::state::AppCore;
use calamine::{open_workbook_auto, Reader};
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use image::codecs::gif::GifDecoder;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::webp::WebPEncoder;
use image::{
    imageops::FilterType, metadata::Orientation, AnimationDecoder, DynamicImage,
    ExtendedColorType, ImageDecoder, ImageFormat, ImageReader, Rgb, RgbImage,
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
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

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
        r"Microsoft Office\Office14",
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

pub fn detect_engines_sync() -> Vec<EngineStatus> {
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
        EngineStatus {
            name: "Office".into(),
            display_name: "LibreOffice".into(),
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

    vec![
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
    ]
}

type EnginesCache = OnceLock<Mutex<Option<(Instant, Vec<EngineStatus>)>>>;
static ENGINES_CACHE: EnginesCache = OnceLock::new();

pub fn invalidate_engines_cache() {
    if let Some(m) = ENGINES_CACHE.get() {
        *m.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

pub fn detect_engines_cached_sync() -> Vec<EngineStatus> {
    let cell = ENGINES_CACHE.get_or_init(|| Mutex::new(None));
    {
        let guard = cell.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, ref cached)) = *guard {
            if at.elapsed() < Duration::from_secs(60) {
                return cached.clone();
            }
        }
    }
    let fresh = detect_engines_sync();
    *cell.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), fresh.clone()));
    fresh
}

pub async fn detect_engines() -> Result<Vec<EngineStatus>, String> {
    tokio::task::spawn_blocking(detect_engines_cached_sync)
        .await
        .map_err(|e| e.to_string())
}

pub async fn detect_engines_and_sync(
    core: Arc<AppCore>,
) -> Result<(Vec<EngineStatus>, Vec<ConverterJob>), String> {
    tokio::task::spawn_blocking(move || {
        let statuses = detect_engines_cached_sync();
        let office = detect_ms_office();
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
) -> Result<(), String> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;

    let resp = client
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
        .map_err(|e| format!("Failed to create file: {}", e))?;
    let mut stream = resp.bytes_stream();
    let mut downloaded = 0u64;
    let mut last_emit = Instant::now();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| format!("Stream error: {}", e))?;
        file.write_all(&bytes)
            .await
            .map_err(|e| format!("Write error: {}", e))?;
        downloaded += bytes.len() as u64;
        if let Some((tx, name, max_pct, stage)) = progress {
            if last_emit.elapsed() >= Duration::from_millis(180) && total > 0 {
                last_emit = Instant::now();
                let pct = (downloaded as f64 / total as f64 * max_pct as f64)
                    .clamp(0.0, max_pct as f64) as f32;
                let _ = tx.send(CoreEvent::ToolInstallProgress {
                    name: name.to_string(),
                    progress: pct,
                    stage: stage.to_string(),
                });
            }
        }
    }
    file.flush()
        .await
        .map_err(|e| format!("Flush error: {}", e))?;
    Ok(())
}

pub fn parse_latest_libreoffice_version(html: &str) -> Option<String> {
    let mut best: Option<((u64, u64, u64), String)> = None;
    let mut rest = html;
    while let Some(pos) = rest.find("href=\"") {
        rest = &rest[pos + 6..];
        let Some(end) = rest.find('"') else {
            break;
        };
        let href = &rest[..end];
        rest = &rest[end + 1..];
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
    while let Some(pos) = rest.find("href=\"") {
        rest = &rest[pos + 6..];
        let Some(end) = rest.find('"') else {
            break;
        };
        let href = &rest[..end];
        rest = &rest[end + 1..];
        if href.starts_with("LibreOffice_") && href.ends_with("_Win_x86-64.msi") {
            return Some(href.to_string());
        }
    }
    None
}

pub async fn install_tool_local(core: Arc<AppCore>, name: String) -> Result<String, String> {
    let tools_dir = crate::state::resolve_tools_dir(&core.app_data_dir);
    match name.as_str() {
        "yt-dlp" => {
            let dir = tools_dir.join("yt-dlp");
            fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let tmp = dir.join("yt-dlp.exe.tmp");
            let final_path = dir.join("yt-dlp.exe");
            let res = download_to_file_stream(
                &core.http_client,
                "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe",
                &tmp,
                Some((&core.events, "yt-dlp", 100.0, "Downloading yt-dlp...")),
            )
            .await;
            if let Err(e) = res {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
            if final_path.exists() {
                let _ = fs::remove_file(&final_path);
            }
            fs::rename(&tmp, &final_path).map_err(|e| e.to_string())?;
            Ok(format!("Installed yt-dlp in {}", dir.display()))
        }
        "FFmpeg" => {
            let dir = tools_dir.join("ffmpeg");
            fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let zip_tmp = dir.join("ffmpeg-essentials.zip.tmp");
            let exe_tmp = dir.join("ffmpeg.exe.tmp");
            let final_path = dir.join("ffmpeg.exe");
            let res = download_to_file_stream(
                &core.http_client,
                "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip",
                &zip_tmp,
                Some((&core.events, "FFmpeg", 90.0, "Downloading FFmpeg...")),
            )
            .await;
            if let Err(e) = res {
                let _ = fs::remove_file(&zip_tmp);
                return Err(e);
            }

            let zip_path = zip_tmp.clone();
            let extract_tmp = exe_tmp.clone();
            let probe_tmp = dir.join(format!("ffprobe.exe.{}.tmp", Uuid::new_v4()));
            let probe_final = dir.join("ffprobe.exe");
            let probe_tmp_c = probe_tmp.clone();
            let extract_res = tokio::task::spawn_blocking(move || -> Result<bool, String> {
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
                    crate::state::copy_bounded(&mut entry, &mut out, &mut remaining, "512 MB")?;
                    out.flush().map_err(|e| e.to_string())?;
                }
                let mut got_probe = false;
                if let Some(pidx) = ffprobe_idx {
                    let mut entry = archive.by_index(pidx).map_err(|e| e.to_string())?;
                    let mut out = File::create(&probe_tmp_c).map_err(|e| e.to_string())?;
                    crate::state::copy_bounded(&mut entry, &mut out, &mut remaining, "512 MB")?;
                    out.flush().map_err(|e| e.to_string())?;
                    got_probe = true;
                }
                Ok(got_probe)
            })
            .await
            .map_err(|e| e.to_string())?;

            let _ = fs::remove_file(&zip_tmp);
            let got_probe = match extract_res {
                Ok(v) => v,
                Err(e) => {
                    let _ = fs::remove_file(&exe_tmp);
                    let _ = fs::remove_file(&probe_tmp);
                    return Err(e);
                }
            };
            if final_path.exists() {
                let _ = fs::remove_file(&final_path);
            }
            if let Err(e) = fs::rename(&exe_tmp, &final_path) {
                let _ = fs::remove_file(&exe_tmp);
                let _ = fs::remove_file(&probe_tmp);
                return Err(e.to_string());
            }
            if got_probe {
                if probe_final.exists() {
                    let _ = fs::remove_file(&probe_final);
                }
                if fs::rename(&probe_tmp, &probe_final).is_err() {
                    let _ = fs::remove_file(&probe_tmp);
                }
            }
            invalidate_engines_cache();
            Ok(format!("Installed FFmpeg in {}", dir.display()))
        }
        "Office" | "LibreOffice" => {
            let _ = core.events.send(CoreEvent::ToolInstallProgress {
                name: "LibreOffice".into(),
                progress: 0.0,
                stage: "Finding latest LibreOffice...".into(),
            });
            let stable_url = "https://download.documentfoundation.org/libreoffice/stable/";
            let stable_html = core
                .http_client
                .get(stable_url)
                .timeout(Duration::from_secs(20))
                .send()
                .await
                .map_err(|e| format!("Failed to reach LibreOffice mirror: {}", e))?
                .text()
                .await
                .map_err(|e| format!("Failed to read LibreOffice mirror: {}", e))?;
            let ver = parse_latest_libreoffice_version(&stable_html)
                .ok_or_else(|| "Could not determine latest LibreOffice version".to_string())?;

            let win_url = format!("{}{}/win/x86_64/", stable_url, ver);
            let win_html = core
                .http_client
                .get(&win_url)
                .timeout(Duration::from_secs(20))
                .send()
                .await
                .map_err(|e| format!("Failed to list LibreOffice packages: {}", e))?
                .text()
                .await
                .map_err(|e| format!("Failed to read LibreOffice packages: {}", e))?;
            let msi_name = parse_libreoffice_msi_name(&win_html)
                .ok_or_else(|| format!("Could not find x64 MSI for LibreOffice {}", ver))?;
            let msi_url = format!("{}{}", win_url, msi_name);

            let lo_dir = tools_dir.join("libreoffice");
            fs::create_dir_all(&lo_dir).map_err(|e| e.to_string())?;
            // Keep source MSI outside TARGETDIR so msiexec /a doesn't collide with itself.
            let msi_tmp = std::env::temp_dir().join(format!("hustfy-lo-{}.msi", Uuid::new_v4()));

            let dl_res = download_to_file_stream(
                &core.http_client,
                &msi_url,
                &msi_tmp,
                Some((
                    &core.events,
                    "LibreOffice",
                    90.0,
                    "Downloading LibreOffice...",
                )),
            )
            .await;
            if let Err(e) = dl_res {
                let _ = fs::remove_file(&msi_tmp);
                return Err(e);
            }

            let _ = core.events.send(CoreEvent::ToolInstallProgress {
                name: "LibreOffice".into(),
                progress: 92.0,
                stage: "Extracting into Hustfy folder...".into(),
            });

            let msi_clean = canonical_win_path(&msi_tmp);
            let target_clean = canonical_win_path(&lo_dir);
            let lo_dir_clean = lo_dir.clone();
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
                    let _ = (msi_clean, target_clean);
                    return Err("Local LibreOffice MSI extraction is Windows-only".into());
                }
                let local_job = crate::state::ScopedJob::new();
                let mut child = cmd
                    .spawn()
                    .map_err(|e| format!("Failed to start msiexec: {}", e))?;
                crate::state::attach_child_jobs(&child, local_job.as_ref());
                let deadline = Instant::now() + Duration::from_secs(600);
                let status = loop {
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
                        Err(e) => return Err(format!("msiexec wait error: {}", e)),
                    }
                };
                drop(local_job);
                if !status.success() {
                    return Err(format!("msiexec failed with code {:?}", status.code()));
                }
                // Remove the administrative copy of the .msi written inside TARGETDIR.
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

            let _ = fs::remove_file(&msi_tmp);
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
        "pdf" => &["docx", "rtf", "doc", "txt", "md", "html", "json"],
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
    list.iter()
        .filter(|t| **t != from_ext)
        .map(|s| s.to_string())
        .collect()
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

fn job_engine_ready(engine: &str, from_ext: &str, statuses: &[EngineStatus]) -> bool {
    if engine == "Office" {
        if engine_is_ready("Office", statuses) {
            return true;
        }
        return office_ready_for_ext(&detect_ms_office(), from_ext);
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
    let s = p.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s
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
    let raw_name = src.file_name().and_then(|n| n.to_str()).unwrap_or("output");
    let stem = if from_ext == "tar.gz" && raw_name.to_ascii_lowercase().ends_with(".tar.gz") {
        &raw_name[..raw_name.len() - 7]
    } else {
        src.file_stem().and_then(|s| s.to_str()).unwrap_or("output")
    };
    let mut reserved = crate::state::lock_unpoison(RESERVED_OUTPUTS.get_or_init(|| Mutex::new(HashSet::new())));
    let mut candidate = dir.join(format!("{}.{}", stem, to_ext));
    let mut found = candidate != src && !candidate.exists() && !reserved.contains(&reserve_key(&candidate));
    if !found {
        for i in 1..500 {
            let next = dir.join(format!("{} ({}).{}", stem, i, to_ext));
            if next != src && !next.exists() && !reserved.contains(&reserve_key(&next)) {
                candidate = next;
                found = true;
                break;
            }
        }
    }
    if !found {
        candidate = dir.join(format!("{}_{}.{}", stem, Uuid::new_v4().simple(), to_ext));
    }
    let key = reserve_key(&candidate);
    reserved.insert(key.clone());
    (candidate, OutputReservation(key))
}

fn build_job(path: &Path, statuses: &[EngineStatus]) -> Option<ConverterJob> {
    if !path.is_file() {
        return None;
    }
    let size_bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let from_ext = normalize_ext(path);
    let targets = get_targets_for_ext(&from_ext);
    let to_ext = targets.first()?.clone();
    let engine = resolve_engine(&from_ext, &to_ext);
    let ready = job_engine_ready(engine, &from_ext, statuses);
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
    })
}

fn normalized_path_key(raw: &str) -> String {
    let p = Path::new(raw);
    let resolved = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = resolved.to_string_lossy().replace('\\', "/");
    let stripped = s.strip_prefix("//?/").unwrap_or(&s);
    if cfg!(windows) {
        stripped.to_ascii_lowercase()
    } else {
        stripped.to_string()
    }
}

fn same_file_path(a: &str, b: &str) -> bool {
    normalized_path_key(a) == normalized_path_key(b)
}

fn collect_supported_files(root: &Path, depth: u8, out: &mut Vec<PathBuf>, limit: usize) {
    if out.len() >= limit {
        return;
    }
    if root.is_file() {
        out.push(root.to_path_buf());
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
            collect_supported_files(&p, depth + 1, out, limit);
        } else if p.is_file() && category_for_ext(&normalize_ext(&p)) != "Other" {
            out.push(p);
        }
    }
}

pub async fn list_converter_jobs(core: Arc<AppCore>) -> Result<Vec<ConverterJob>, String> {
    let statuses = tokio::task::spawn_blocking(detect_engines_cached_sync)
        .await
        .map_err(|e| e.to_string())?;
    let mut guard = crate::state::lock_unpoison(&core.converter_jobs);
    for job in guard.iter_mut() {
        job.engine_ready = job_engine_ready(&job.engine, &job.from_ext, &statuses);
    }
    Ok(guard.clone())
}

pub async fn pick_converter_files(core: Arc<AppCore>) -> Result<Vec<ConverterJob>, String> {
    let files = tokio::task::spawn_blocking(|| {
        rfd::FileDialog::new()
            .set_title("Choose files to convert locally")
            .pick_files()
    })
    .await
    .map_err(|e| e.to_string())?;

    let Some(paths) = files else {
        return Ok(Vec::new());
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
) -> Result<Vec<ConverterJob>, String> {
    let statuses = tokio::task::spawn_blocking(detect_engines_cached_sync)
        .await
        .map_err(|e| e.to_string())?;
    let mut expanded = Vec::new();
    for raw in paths {
        collect_supported_files(Path::new(&raw), 0, &mut expanded, 200);
    }
    let mut added = Vec::new();
    let mut guard = crate::state::lock_unpoison(&core.converter_jobs);
    for p in expanded {
        let p_str = p.to_string_lossy().to_string();
        if guard.iter().any(|j| same_file_path(&j.input_path, &p_str)) {
            continue;
        }
        if let Some(job) = build_job(&p, &statuses) {
            added.push(job.clone());
            guard.insert(0, job);
        }
    }
    Ok(added)
}

pub async fn set_converter_target(
    core: Arc<AppCore>,
    id: String,
    target: String,
) -> Result<ConverterJob, String> {
    let statuses = tokio::task::spawn_blocking(detect_engines_cached_sync)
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
    job.engine_ready = job_engine_ready(engine, &job.from_ext, &statuses);
    job.status = "ready".into();
    job.output_path.clear();
    job.error = None;
    job.quality_note = None;
    job.progress = None;
    Ok(job.clone())
}

pub const MAX_CONCURRENT_CONVERSIONS: usize = 2;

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
    let mut guard = crate::state::lock_unpoison(&core.converter_jobs);
    for job in guard.iter_mut() {
        if job.status == "queued" {
            job.status = "ready".into();
            job.progress = None;
        }
    }
}

pub fn remove_converter_job(core: &Arc<AppCore>, id: &str) {
    cancel_convert_job(core, id);
    crate::state::lock_unpoison(&core.converter_jobs).retain(|j| j.id != id);
}

pub fn clear_done_converter_jobs(core: &Arc<AppCore>) {
    crate::state::lock_unpoison(&core.converter_jobs)
        .retain(|j| j.status != "done");
}

fn emit_job(app: &EventTx, job: &ConverterJob) {
    let _ = app.send(CoreEvent::ConverterUpdated(job.clone()));
}

fn pump_converter_queue(
    app: EventTx,
    jobs: Arc<Mutex<Vec<ConverterJob>>>,
    cancels: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    output_dir: Option<PathBuf>,
) {
    let mut to_spawn: Vec<ConverterJob> = Vec::new();
    {
        let mut guard = crate::state::lock_unpoison(&jobs);
        let mut active = guard.iter().filter(|j| j.status == "converting").count();
        if active >= MAX_CONCURRENT_CONVERSIONS {
            return;
        }
        // New jobs are inserted at index 0, so iterate in reverse for FIFO launch order.
        for job in guard.iter_mut().rev() {
            if active >= MAX_CONCURRENT_CONVERSIONS {
                break;
            }
            if job.status == "queued" {
                job.status = "converting".into();
                job.error = None;
                job.quality_note = None;
                job.progress = None;
                to_spawn.push(job.clone());
                active += 1;
            }
        }
    }
    for snapshot in to_spawn {
        spawn_job_inner(
            app.clone(),
            Arc::clone(&jobs),
            Arc::clone(&cancels),
            output_dir.clone(),
            snapshot,
        );
    }
}

fn spawn_job_inner(
    app: EventTx,
    jobs: Arc<Mutex<Vec<ConverterJob>>>,
    cancels: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    output_dir: Option<PathBuf>,
    snapshot: ConverterJob,
) {
    let cancel_flag = Arc::new(AtomicBool::new(false));
    crate::state::lock_unpoison(&cancels)
        .insert(snapshot.id.clone(), Arc::clone(&cancel_flag));
    emit_job(&app, &snapshot);

    tokio::task::spawn_blocking(move || {
        let mut last_emit = Instant::now() - Duration::from_secs(1);
        let mut last_pct: f32 = -1.0;
        let prog_app = app.clone();
        let prog_jobs = Arc::clone(&jobs);
        let prog_id = snapshot.id.clone();
        let mut on_progress = |pct: f32| {
            let clamped = pct.clamp(0.0, 99.9);
            if (clamped - last_pct).abs() < 1.0 && last_emit.elapsed() < Duration::from_millis(150) {
                return;
            }
            last_pct = clamped;
            last_emit = Instant::now();
            let maybe = {
                let mut guard = crate::state::lock_unpoison(&prog_jobs);
                guard.iter_mut().find(|j| j.id == prog_id).map(|job| {
                    job.progress = Some(clamped);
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
        crate::state::lock_unpoison(&cancels).remove(&snapshot.id);
        let updated = {
            let mut guard = crate::state::lock_unpoison(&jobs);
            if let Some(job) = guard.iter_mut().find(|j| j.id == snapshot.id) {
                match result {
                    Ok((out, note)) => {
                        job.status = "done".into();
                        job.output_path = out.to_string_lossy().to_string();
                        job.quality_note = Some(note);
                        job.error = None;
                        job.progress = Some(100.0);
                    }
                    Err(e) if e == "Cancelled" => {
                        job.status = "ready".into();
                        job.quality_note = None;
                        job.error = None;
                        job.progress = None;
                    }
                    Err(e) => {
                        job.status = "error".into();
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
            emit_job(&app, &j);
        }
        pump_converter_queue(app, jobs, cancels, output_dir);
    });
}

pub async fn start_convert_job(core: Arc<AppCore>, id: String) -> Result<(), String> {
    let statuses = tokio::task::spawn_blocking(detect_engines_cached_sync)
        .await
        .map_err(|e| e.to_string())?;
    let queued_job = {
        let mut guard = crate::state::lock_unpoison(&core.converter_jobs);
        let Some(job) = guard.iter_mut().find(|j| j.id == id) else {
            return Err("Job not found".to_string());
        };
        if !job_engine_ready(&job.engine, &job.from_ext, &statuses) {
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
            if job.output_path.is_empty() || Path::new(&job.output_path).exists() {
                return Ok(());
            }
            job.output_path.clear();
        }
        job.status = "queued".into();
        job.error = None;
        job.quality_note = None;
        job.progress = None;
        job.clone()
    };
    emit_job(&core.events, &queued_job);
    let output_dir = Some(PathBuf::from(
        crate::state::lock_unpoison(&core.config).download_dir.clone(),
    ));
    pump_converter_queue(
        core.events.clone(),
        Arc::clone(&core.converter_jobs),
        Arc::clone(&core.conv_cancels),
        output_dir,
    );
    Ok(())
}

pub async fn convert_all_jobs(core: Arc<AppCore>) -> Result<usize, String> {
    let statuses = tokio::task::spawn_blocking(detect_engines_cached_sync)
        .await
        .map_err(|e| e.to_string())?;
    let queued: Vec<ConverterJob> = {
        let mut guard = crate::state::lock_unpoison(&core.converter_jobs);
        let mut list = Vec::new();
        for job in guard.iter_mut() {
            if job.status == "ready" && job_engine_ready(&job.engine, &job.from_ext, &statuses) {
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
        let output_dir = Some(PathBuf::from(
            crate::state::lock_unpoison(&core.config).download_dir.clone(),
        ));
        pump_converter_queue(
            core.events.clone(),
            Arc::clone(&core.converter_jobs),
            Arc::clone(&core.conv_cancels),
            output_dir,
        );
    }
    Ok(count)
}

fn execute_conversion(
    job: &ConverterJob,
    output_dir: Option<&Path>,
    cancel: &Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(f32),
) -> Result<(PathBuf, String), String> {
    if cancel.load(Ordering::Acquire) {
        return Err("Cancelled".into());
    }
    let src = PathBuf::from(&job.input_path);
    if !src.is_file() {
        return Err("Source file no longer exists".into());
    }
    if let Some(dir) = output_dir {
        fs::create_dir_all(dir)
            .map_err(|e| format!("Failed to create output folder: {}", e))?;
    }
    let (dst, _reservation) = reserve_output_path(&src, output_dir, &job.from_ext, &job.to_ext);
    let dst_existed = dst.exists();

    let note_res: Result<String, String> = (|| match job.engine.as_str() {
        "Rust Native" => match job.category.as_str() {
            "Image" => {
                if job.to_ext == "svg" {
                    let tmp_svg_dir = std::env::temp_dir().join(format!("hustfy-svg-{}", Uuid::new_v4()));
                    fs::create_dir_all(&tmp_svg_dir).map_err(|e| e.to_string())?;
                    let built = crate::image_tools::utilities::raster_to_svg(&src, &tmp_svg_dir, true, 6);
                    let move_res = built.and_then(|built_path| {
                        fs::rename(&built_path, &dst)
                            .or_else(|_| {
                                fs::copy(&built_path, &dst).map(|_| {
                                    let _ = fs::remove_file(&built_path);
                                })
                            })
                            .map_err(|e| format!("Failed to save SVG output: {}", e))
                    });
                    let _ = fs::remove_dir_all(&tmp_svg_dir);
                    move_res?;
                    Ok("Vector SVG".into())
                } else {
                    convert_image_native_cancel(&src, &dst, &job.to_ext, Some(cancel))
                }
            }
            "Data" => {
                convert_data_native(&src, &dst, &job.from_ext, &job.to_ext)?;
                Ok("Lossless data".into())
            }
            "Spreadsheet" => {
                convert_spreadsheet_native(&src, &dst, &job.to_ext)?;
                Ok("Spreadsheet export".into())
            }
            "Archive" => {
                convert_archive_native(&src, &dst, &job.from_ext, &job.to_ext)?;
                Ok("Lossless archive".into())
            }
            _ => {
                convert_document_native(&src, &dst, &job.from_ext, &job.to_ext)?;
                Ok("Text/UTF-8".into())
            }
        },
        "Office" => {
            // Poll OFFICE_COM_LOCK cooperatively so queued jobs cancel immediately.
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
            let office = detect_ms_office();
            let mut last_err = String::new();
            let mut converted_note = None;

            if office_ready_for_ext(&office, &job.from_ext) {
                match convert_ms_office_cancel(
                    &office,
                    &src,
                    &dst,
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
                        &dst,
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
                let tmp_png = std::env::temp_dir().join(format!("hustfy-heic-{}.png", Uuid::new_v4()));
                let note = convert_ffmpeg(&bin, &src, &tmp_png, "png", cancel, on_progress)?;
                let res = if job.to_ext == "svg" {
                    let tmp_svg_dir = std::env::temp_dir().join(format!("hustfy-svg-{}", Uuid::new_v4()));
                    let _ = fs::create_dir_all(&tmp_svg_dir);
                    let r = crate::image_tools::utilities::raster_to_svg(&tmp_png, &tmp_svg_dir, true, 6)
                        .and_then(|built| {
                            fs::rename(&built, &dst)
                                .or_else(|_| {
                                    fs::copy(&built, &dst).map(|_| {
                                        let _ = fs::remove_file(&built);
                                    })
                                })
                                .map_err(|e| e.to_string())?;
                            Ok::<_, String>("HEIC → SVG".into())
                        });
                    let _ = fs::remove_dir_all(&tmp_svg_dir);
                    r
                } else {
                    convert_image_native_cancel(&tmp_png, &dst, &job.to_ext, Some(cancel))
                        .map(|n| format!("{} → {}", note, n))
                };
                let _ = fs::remove_file(&tmp_png);
                res
            } else {
                convert_ffmpeg(&bin, &src, &dst, &job.to_ext, cancel, on_progress)
            }
        }
        other => Err(format!("Unknown engine: {}", other)),
    })();
    match note_res {
        Ok(note) => Ok((dst, note)),
        Err(e) => {
            if !dst_existed {
                let _ = fs::remove_file(&dst);
            }
            Err(e)
        }
    }
}

/* ---------- Pure-Rust Image Converter ---------- */
fn flatten_to_rgb(img: &DynamicImage) -> RgbImage {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut rgb = RgbImage::new(w, h);
    for (x, y, px) in rgba.enumerate_pixels() {
        let a = px[3] as f32 / 255.0;
        let inv = 1.0 - a;
        let r = (px[0] as f32 * a + 255.0 * inv).round().clamp(0.0, 255.0) as u8;
        let g = (px[1] as f32 * a + 255.0 * inv).round().clamp(0.0, 255.0) as u8;
        let b = (px[2] as f32 * a + 255.0 * inv).round().clamp(0.0, 255.0) as u8;
        rgb.put_pixel(x, y, Rgb([r, g, b]));
    }
    rgb
}

pub fn convert_image_native(src: &Path, dst: &Path, target_ext: &str) -> Result<String, String> {
    convert_image_native_cancel(src, dst, target_ext, None)
}

fn convert_image_native_cancel(
    src: &Path,
    dst: &Path,
    target_ext: &str,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<String, String> {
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
        let mut decoder = reader
            .into_decoder()
            .map_err(|e| format!("Failed to decode image: {}", e))?;
        let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
        let mut img = DynamicImage::from_decoder(decoder)
            .map_err(|e| format!("Failed to decode image: {}", e))?;
        img.apply_orientation(orientation);
        img
    };
    let note = match target_ext {
        "jpg" | "jpeg" => {
            let rgb = flatten_to_rgb(&img);
            let (w, h) = rgb.dimensions();
            let file = File::create(dst).map_err(|e| e.to_string())?;
            let mut enc = JpegEncoder::new_with_quality(BufWriter::new(file), 95);
            enc.encode(rgb.as_raw(), w, h, ExtendedColorType::Rgb8)
                .map_err(|e| e.to_string())?;
            "JPEG Q95"
        }
        "bmp" => {
            flatten_to_rgb(&img)
                .save_with_format(dst, ImageFormat::Bmp)
                .map_err(|e| e.to_string())?;
            "Lossless"
        }
        "ico" => {
            let resized = if img.width() > 256 || img.height() > 256 {
                img.resize(256, 256, FilterType::Lanczos3)
            } else {
                img
            };
            DynamicImage::ImageRgba8(resized.to_rgba8())
                .save_with_format(dst, ImageFormat::Ico)
                .map_err(|e| e.to_string())?;
            "Lossless"
        }
        "png" => {
            DynamicImage::ImageRgba8(img.to_rgba8())
                .save_with_format(dst, ImageFormat::Png)
                .map_err(|e| e.to_string())?;
            "Lossless"
        }
        "webp" => {
            if ext == "gif" {
                let is_anim = File::open(src)
                    .ok()
                    .and_then(|f| GifDecoder::new(BufReader::new(f)).ok())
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
                        if let Err(e) = out_res {
                            if e == "Cancelled" {
                                let _ = fs::remove_file(dst);
                                return Err(e);
                            }
                        } else if out_res.is_ok_and(|o| o.status.success()) && file_non_empty(dst) {
                            return Ok("Animated lossless WebP".into());
                        }
                    }
                }
            }
            let rgba = img.to_rgba8();
            let (w, h) = rgba.dimensions();
            let file = File::create(dst).map_err(|e| e.to_string())?;
            let enc = WebPEncoder::new_lossless(BufWriter::new(file));
            enc.encode(rgba.as_raw(), w, h, ExtendedColorType::Rgba8)
                .map_err(|e| e.to_string())?;
            "Lossless WebP"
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
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '&' {
            let mut ent = String::new();
            let mut closed = false;
            for next in chars.by_ref() {
                if next == ';' {
                    closed = true;
                    break;
                }
                if ent.len() > 10 {
                    break;
                }
                ent.push(next);
            }
            if !closed {
                out.push('&');
                out.push_str(&ent);
                continue;
            }
            match ent.as_str() {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" | "#39" => out.push('\''),
                "nbsp" => out.push(' '),
                e if e.starts_with("#x") || e.starts_with("#X") => {
                    if let Ok(code) = u32::from_str_radix(&e[2..], 16) {
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                            continue;
                        }
                    }
                    out.push('&');
                    out.push_str(e);
                    out.push(';');
                }
                e if e.starts_with('#') => {
                    if let Ok(code) = e[1..].parse::<u32>() {
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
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
        } else {
            out.push(c);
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

fn strip_html_tags(html: &str) -> String {
    let mut out = String::new();
    let mut i = 0;
    let bytes = html.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rest = &bytes[i..];
            if starts_with_ci(rest, b"<script") {
                if let Some(end) = find_bytes_ci(rest, b"</script>") {
                    i += end + 9;
                    continue;
                }
            } else if starts_with_ci(rest, b"<style") {
                if let Some(end) = find_bytes_ci(rest, b"</style>") {
                    i += end + 8;
                    continue;
                }
            } else if starts_with_ci(rest, b"<br")
                || starts_with_ci(rest, b"</p")
                || starts_with_ci(rest, b"</div")
                || starts_with_ci(rest, b"</h")
                || starts_with_ci(rest, b"</li")
                || starts_with_ci(rest, b"</tr")
            {
                out.push('\n');
            }
            if let Some(gt) = html[i..].find('>') {
                i += gt + 1;
                continue;
            }
            break;
        }
        let ch = html[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    let decoded = decode_entities(&out);
    decoded
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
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
                    b'\'' => {
                        flush_surrogate(&mut pending_hi_surrogate, &mut out);
                        if i + 2 < bytes.len() {
                            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                                if let Ok(v) = u8::from_str_radix(hex, 16) {
                                    if skip_depth.is_none() {
                                        out.push(cp1252_to_char(v));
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
                        if word == "uc" {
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
                                "par" | "line" => {
                                    flush_surrogate(&mut pending_hi_surrogate, &mut out);
                                    out.push('\n');
                                }
                                "tab" => {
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
                    out.push(cp1252_to_char(b));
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
            let raw = fs::read_to_string(src).map_err(|e| e.to_string())?;
            Ok(strip_html_tags(strip_bom(&raw)))
        }
        "rtf" => {
            let bytes = fs::read(src).map_err(|e| e.to_string())?;
            Ok(extract_rtf_bytes(&bytes))
        }
        "txt" => {
            let raw = fs::read_to_string(src).map_err(|e| e.to_string())?;
            Ok(strip_bom(&raw).trim().to_string())
        }
        _other => {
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
        if let Some(pos) = tag.find(&pat) {
            let rest = &tag[pos + pat.len()..];
            if let Some(end) = rest.find(quote) {
                return Some(&rest[..end]);
            }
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
            xml_attr(&xml, "full-path").map(|s| s.to_string())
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
                if chunk.starts_with("ref") {
                    continue;
                }
                let Some(end) = chunk.find('>') else { continue };
                let tag = &chunk[..end];
                if let (Some(id), Some(href)) = (xml_attr(tag, "id"), xml_attr(tag, "href")) {
                    manifest.insert(id.to_string(), normalize_epub_href(opf_dir, href));
                }
            }
            let mut ordered = Vec::new();
            for chunk in opf_xml.split("<itemref").skip(1) {
                let Some(end) = chunk.find('>') else { continue };
                let tag = &chunk[..end];
                if let Some(idref) = xml_attr(tag, "idref") {
                    if let Some(path) = manifest.get(idref) {
                        ordered.push(path.clone());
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

fn wrap_text_lines(text: &str, max_chars: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let max_c = max_chars.max(10);
    for raw_line in text.lines() {
        let expanded = raw_line.replace('\t', "    ");
        let trimmed = expanded.trim_end();
        if trimmed.is_empty() {
            lines.push(String::new());
            continue;
        }
        let indent_len = trimmed.len() - trimmed.trim_start().len();
        let indent = &trimmed[..indent_len];
        let indent_chars = indent.chars().count();
        let mut cur = indent.to_string();
        for word in trimmed.split_whitespace() {
            let wlen = word.chars().count();
            let clen = cur.chars().count();
            if clen == indent_chars {
                if wlen <= max_c {
                    cur.push_str(word);
                } else {
                    let chars: Vec<char> = word.chars().collect();
                    for chunk in chars.chunks(max_c) {
                        lines.push(chunk.iter().collect());
                    }
                    cur = indent.to_string();
                }
            } else if clen + 1 + wlen <= max_c {
                cur.push(' ');
                cur.push_str(word);
            } else {
                lines.push(cur);
                if wlen <= max_c {
                    cur = format!("{}{}", indent, word);
                } else {
                    let chars: Vec<char> = word.chars().collect();
                    for chunk in chars.chunks(max_c) {
                        lines.push(chunk.iter().collect());
                    }
                    cur = indent.to_string();
                }
            }
        }
        if cur.chars().count() > indent_chars {
            lines.push(cur);
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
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
    let has_wide = text.chars().any(|c| c as u32 > 0x2E80);
    let avg_w = if has_wide { font_size * 0.60 } else { font_size * 0.52 };
    let max_chars = ((page_w - margin * 2.0) / avg_w) as usize;
    let lines_per_page = ((page_h - margin * 2.0) / line_h).floor() as usize;

    let wrapped = wrap_text_lines(text, max_chars.max(40));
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
        let escaped = xml_escape(line);
        body.push_str(&format!(
            "<w:p><w:r><w:t xml:space=\"preserve\">{}</w:t></w:r></w:p>",
            escaped
        ));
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
    let clean = |v: &str| v.replace('|', "\\|").replace('\n', " ");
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

fn rows_to_delimited(headers: &[String], rows: &[Vec<String>], delim: u8) -> Result<String, String> {
    let mut wtr = csv::WriterBuilder::new()
        .delimiter(delim)
        .from_writer(Vec::new());
    if !headers.is_empty() {
        wtr.write_record(headers).map_err(|e| e.to_string())?;
    }
    for row in rows {
        wtr.write_record(row).map_err(|e| e.to_string())?;
    }
    String::from_utf8(wtr.into_inner().map_err(|e| e.to_string())?).map_err(|e| e.to_string())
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

fn strip_json_nulls(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                if !v.is_null() {
                    out.insert(k.clone(), strip_json_nulls(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .filter(|v| !v.is_null())
                .map(strip_json_nulls)
                .collect(),
        ),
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
) -> Result<(), String> {
    match to_ext {
        "json" => {
            let s = serde_json::to_string_pretty(val).map_err(|e| e.to_string())?;
            fs::write(dst, s).map_err(|e| e.to_string())
        }
        "yaml" | "yml" => {
            let s = serde_yaml::to_string(val).map_err(|e| e.to_string())?;
            fs::write(dst, s).map_err(|e| e.to_string())
        }
        "toml" => {
            let cleaned = strip_json_nulls(val);
            let root = if cleaned.is_object() {
                cleaned
            } else {
                let mut m = Map::new();
                m.insert("rows".into(), cleaned);
                Value::Object(m)
            };
            let tv: toml::Value = serde_json::from_value(root).map_err(|e| e.to_string())?;
            let s = toml::to_string_pretty(&tv).map_err(|e| e.to_string())?;
            fs::write(dst, s).map_err(|e| e.to_string())
        }
        "csv" => {
            let s = rows_to_delimited(headers, rows, b',')?;
            fs::write(dst, s).map_err(|e| e.to_string())
        }
        "tsv" => {
            let s = rows_to_delimited(headers, rows, b'\t')?;
            fs::write(dst, s).map_err(|e| e.to_string())
        }
        "html" => write_html_page(title, &rows_to_html_table(headers, rows), dst),
        "md" => fs::write(dst, rows_to_md_table(headers, rows)).map_err(|e| e.to_string()),
        "txt" => {
            let mut txt = headers.join("\t");
            txt.push('\n');
            for r in rows {
                txt.push_str(&r.join("\t"));
                txt.push('\n');
            }
            fs::write(dst, txt).map_err(|e| e.to_string())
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
            write_text_as_pdf(&txt, dst)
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
    let raw_full = fs::read_to_string(src).map_err(|e| format!("Failed to read file: {}", e))?;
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
    write_table_or_value(&headers, &rows, &val, title, dst, to_ext)
}

pub fn convert_spreadsheet_native(src: &Path, dst: &Path, to_ext: &str) -> Result<(), String> {
    let mut wb = open_workbook_auto(src)
        .map_err(|e| format!("Failed to open spreadsheet: {}", e))?;
    let sheet_names = wb.sheet_names();
    if sheet_names.is_empty() {
        return Err("Spreadsheet contains no worksheets".into());
    }
    type SheetTable = (String, Vec<String>, Vec<Vec<String>>, Value);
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
    let title = src.file_stem().and_then(|s| s.to_str()).unwrap_or("Sheet");
    if sheets.len() == 1 {
        let (_, headers, rows, val) = sheets.remove(0);
        return write_table_or_value(&headers, &rows, &val, title, dst, to_ext);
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
            write_table_or_value(&headers, &rows, &val, title, dst, to_ext)
        }
    }
}

/* ---------- Pure-Rust Archive Converter (with Zip-Slip Protection) ---------- */
pub fn safe_join(base: &Path, entry_path: &Path) -> Result<PathBuf, String> {
    let mut clean = PathBuf::new();
    for comp in entry_path.components() {
        match comp {
            Component::Normal(c) => clean.push(c),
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
) -> Result<(), String> {
    for entry in fs::read_dir(current).map_err(|e| e.to_string())?.flatten() {
        let p = entry.path();
        let rel = p
            .strip_prefix(root)
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .replace('\\', "/");
        if p.is_dir() {
            zip.add_directory(format!("{}/", rel), options)
                .map_err(|e| e.to_string())?;
            add_dir_to_zip(zip, root, &p, options)?;
        } else if p.is_file() {
            zip.start_file(rel, options).map_err(|e| e.to_string())?;
            let mut f = File::open(&p).map_err(|e| e.to_string())?;
            io::copy(&mut f, zip).map_err(|e| e.to_string())?;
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
    let stage = std::env::temp_dir().join(format!("hustfy-arch-{}", Uuid::new_v4()));
    fs::create_dir_all(&stage).map_err(|e| e.to_string())?;

    let result = (|| -> Result<(), String> {
        const MAX_ARCHIVE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
        const MAX_ARCHIVE_ENTRIES: usize = 10_000;
        let mut remaining = MAX_ARCHIVE_BYTES;
        match from_ext {
            "zip" => {
                let file = File::open(src).map_err(|e| e.to_string())?;
                let mut archive = ZipArchive::new(file).map_err(|e| e.to_string())?;
                if archive.len() > MAX_ARCHIVE_ENTRIES {
                    return Err("Archive exceeds the 10,000 entry safety limit".into());
                }
                for i in 0..archive.len() {
                    let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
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
                        crate::state::copy_bounded(&mut entry, &mut out_f, &mut remaining, "4 GB")?;
                    }
                }
            }
            "tar" => {
                let file = File::open(src).map_err(|e| e.to_string())?;
                let mut archive = tar::Archive::new(file);
                unpack_tar_safely(&mut archive, &stage, &mut remaining, MAX_ARCHIVE_ENTRIES)?;
            }
            "tar.gz" | "tgz" => {
                let file = File::open(src).map_err(|e| e.to_string())?;
                let dec = MultiGzDecoder::new(file);
                let mut archive = tar::Archive::new(dec);
                unpack_tar_safely(&mut archive, &stage, &mut remaining, MAX_ARCHIVE_ENTRIES)?;
            }
            "gz" => {
                let file = File::open(src).map_err(|e| e.to_string())?;
                let mut dec = MultiGzDecoder::new(file);
                let out_name = src
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("file.bin");
                let mut out_f = File::create(stage.join(out_name)).map_err(|e| e.to_string())?;
                crate::state::copy_bounded(&mut dec, &mut out_f, &mut remaining, "4 GB")?;
            }
            other => return Err(format!("Unsupported source archive: {}", other)),
        }

        match to_ext {
            "zip" => {
                let file = File::create(dst).map_err(|e| e.to_string())?;
                let mut zip = ZipWriter::new(file);
                let opts =
                    SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
                add_dir_to_zip(&mut zip, &stage, &stage, opts)?;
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
        Ok(())
    })();

    let _ = fs::remove_dir_all(&stage);
    if result.is_err() {
        let _ = fs::remove_file(dst);
    }
    result
}

fn unpack_tar_safely<R: io::Read>(
    archive: &mut tar::Archive<R>,
    stage: &Path,
    remaining: &mut u64,
    max_entries: usize,
) -> Result<(), String> {
    let mut count = 0usize;
    for entry in archive.entries().map_err(|e| e.to_string())? {
        count += 1;
        if count > max_entries {
            return Err("Archive exceeds the 10,000 entry safety limit".into());
        }
        let mut entry = entry.map_err(|e| e.to_string())?;
        let rel = entry.path().map_err(|e| e.to_string())?.into_owned();
        let out_p = safe_join(stage, &rel)?;
        if entry.header().entry_type().is_dir() {
            fs::create_dir_all(&out_p).map_err(|e| e.to_string())?;
        } else if entry.header().entry_type().is_file() {
            if let Some(parent) = out_p.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let mut out_f = File::create(&out_p).map_err(|e| e.to_string())?;
            crate::state::copy_bounded(&mut entry, &mut out_f, remaining, "4 GB")?;
        }
    }
    Ok(())
}

/* ---------- External Subprocess Converters ---------- */
fn strip_verbatim_prefix(p: &Path) -> String {
    let s = p.to_string_lossy().to_string();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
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
    for pid in after {
        if !before.contains(&pid) {
            let mut cmd = std::process::Command::new("taskkill.exe");
            #[cfg(windows)]
            cmd.creation_flags(CREATE_NO_WINDOW);
            cmd.args(["/F", "/PID", &pid.to_string()]);
            let _ = crate::state::run_command_with_timeout(&mut cmd, Duration::from_secs(5), "Kill orphan Office");
        }
    }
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
    // COM servers launch under DcomLaunch, not powershell.exe — snapshot PIDs to reap orphans on cancel/timeout.
    let before_pids = snapshot_process_pids(proc_name);
    let mut cmd = std::process::Command::new("powershell.exe");
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["-NoProfile", "-NonInteractive", "-STA", "-Command", script])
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
        let stderr = String::from_utf8_lossy(&out.stderr);
        let msg = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("COM automation failed");
        return Err(format!("{}: {}", label, msg.trim()));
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
$doc = $null
$prevConfirm = $true
try {
    $word = New-Object -ComObject Word.Application
    $word.Visible = $false
    $word.DisplayAlerts = 0
    $word.AutomationSecurity = 3
    $prevConfirm = $word.Options.ConfirmConversions
    $word.Options.ConfirmConversions = $false
    $doc = $word.Documents.Open($src, $false, $true, $false, '__hustfy_no_pw__', '__hustfy_no_pw__', $false, '__hustfy_no_pw__', '__hustfy_no_pw__', 0, 0, $false, $false, 0, $true)
    if ($fmt -eq 17) {
        $doc.ExportAsFixedFormat($dst, 17)
    } else {
        $doc.SaveAs2([ref]$dst, [ref]$fmt)
    }
} finally {
    if ($null -ne $doc) {
        try { $doc.Close(0) } catch {}
        [System.Runtime.InteropServices.Marshal]::ReleaseComObject($doc) | Out-Null
    }
    if ($null -ne $word) {
        try { $word.Options.ConfirmConversions = $prevConfirm } catch {}
        try { $word.Quit(0) } catch {}
        [System.Runtime.InteropServices.Marshal]::ReleaseComObject($word) | Out-Null
    }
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
$pres = $null
try {
    $ppt = New-Object -ComObject PowerPoint.Application
    $ppt.AutomationSecurity = 3
    $ppt.DisplayAlerts = 1
    $pres = $ppt.Presentations.Open($src, -1, 0, 0)
    $pres.SaveAs($dst, $fmt)
} finally {
    if ($null -ne $pres) {
        try { $pres.Close() } catch {}
        [System.Runtime.InteropServices.Marshal]::ReleaseComObject($pres) | Out-Null
    }
    if ($null -ne $ppt) {
        try {
            if (-not $pptWasRunning -and $ppt.Presentations.Count -eq 0) {
                $ppt.Quit()
            }
        } catch {}
        [System.Runtime.InteropServices.Marshal]::ReleaseComObject($ppt) | Out-Null
    }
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
$wb = $null
try {
    $xl = New-Object -ComObject Excel.Application
    $xl.Visible = $false
    $xl.DisplayAlerts = $false
    $xl.AutomationSecurity = 3
    $wb = $xl.Workbooks.Open($src, 0, $true, [Type]::Missing, '__hustfy_no_pw__')
    if ($fmt -eq 0) {
        $wb.ExportAsFixedFormat(0, $dst)
    } else {
        $wb.SaveAs($dst, $fmt)
    }
} finally {
    if ($null -ne $wb) {
        try { $wb.Close($false) } catch {}
        [System.Runtime.InteropServices.Marshal]::ReleaseComObject($wb) | Out-Null
    }
    if ($null -ne $xl) {
        try { $xl.Quit() } catch {}
        [System.Runtime.InteropServices.Marshal]::ReleaseComObject($xl) | Out-Null
    }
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

fn probe_media_duration_secs(bin: &Path, src: &Path) -> Option<f64> {
    let mut cmd = std::process::Command::new(bin);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["-hide_banner", "-i"])
        .arg(src)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    let stderr = child.stderr.take()?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let mut r = BufReader::new(stderr);
        let _ = r.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }
    let text = reader.join().ok()?;
    parse_ffmpeg_duration_secs(&text)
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

    let err_handle = child.stderr.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf);
            buf
        })
    });

    let progress_tenths = Arc::new(AtomicU32::new(u32::MAX));
    let pt_clone = Arc::clone(&progress_tenths);
    let out_handle = child.stdout.take().map(|s| {
        std::thread::spawn(move || {
            let reader = BufReader::new(s);
            for line in reader.lines().map_while(Result::ok) {
                if let (Some(dur), Some(us)) = (duration_secs, parse_ffmpeg_out_time_us(&line)) {
                    if dur > 0.0 {
                        let pct = ((us as f64 / 1_000_000.0) / dur * 100.0).clamp(0.0, 99.9);
                        pt_clone.store((pct * 10.0) as u32, Ordering::Release);
                    }
                }
            }
        })
    });

    let mut last_seen = u32::MAX;
    let status = loop {
        if cancel.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(h) = out_handle {
                let _ = h.join();
            }
            if let Some(h) = err_handle {
                let _ = h.join();
            }
            let _ = fs::remove_file(dst);
            return Err("Cancelled".into());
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
                let _ = fs::remove_file(dst);
                return Err(format!("FFmpeg wait error: {}", e));
            }
        }
    };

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

fn probe_audio_sample_fmt_hi_res(bin: &Path, src: &Path) -> bool {
    let mut cmd = std::process::Command::new(bin);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["-hide_banner", "-i"]).arg(src);
    let out = crate::state::run_command_with_timeout(&mut cmd, Duration::from_secs(5), "FFmpeg probe");
    if let Ok(o) = out {
        let stderr = String::from_utf8_lossy(&o.stderr).to_ascii_lowercase();
        if let Some(idx) = stderr.find("audio:") {
            let line = stderr[idx..].lines().next().unwrap_or("");
            return line.contains("s24")
                || line.contains("s32")
                || line.contains("flt")
                || line.contains("24-bit")
                || line.contains("32-bit");
        }
    }
    false
}

fn is_still_image_ext(src: &Path) -> bool {
    src.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "heic" | "heif" | "avif" | "png" | "jpg" | "jpeg" | "webp" | "bmp" | "tiff" | "tif"))
}

pub fn convert_ffmpeg(
    bin: &Path,
    src: &Path,
    dst: &Path,
    target_ext: &str,
    cancel: &Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(f32),
) -> Result<String, String> {
    let duration_secs = probe_media_duration_secs(bin, src);
    let src_ext = normalize_ext(src);
    match target_ext {
        "mp4" | "mov" | "mkv" | "m4v" | "ts" | "webm" | "avi" => {
            // Avoid copying VP8/VP9/AV1/Opus/Vorbis from WebM or MKV into MP4/MOV/M4V.
            let skip_remux = if matches!(target_ext, "mp4" | "mov" | "m4v") {
                if src_ext == "webm" {
                    true
                } else if src_ext == "mkv" {
                    mkv_has_incompatible_mp4_codecs(bin, src)
                } else {
                    false
                }
            } else {
                false
            };
            if !skip_remux {
                let mut remux = std::process::Command::new(bin);
                remux.arg("-y").arg("-i").arg(src);
                if target_ext == "mkv" {
                    remux.args(["-map", "0:V?", "-map", "0:a?", "-map", "0:s?"]);
                } else {
                    remux.args(["-map", "0:V?", "-map", "0:a?"]);
                }
                remux.args(["-map_metadata", "0", "-c", "copy"]);
                if matches!(target_ext, "mp4" | "mov" | "m4v") {
                    remux.args(["-movflags", "+faststart"]);
                }
                remux.arg(dst);
                match run_ffmpeg_with_progress(remux, dst, duration_secs, cancel, on_progress) {
                    Ok(()) => return Ok("Lossless remux (-c copy)".into()),
                    Err(e) if e == "Cancelled" => return Err(e),
                    Err(_) => {
                        let _ = fs::remove_file(dst);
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
                "mp4" | "mov" | "m4v" => {
                    cmd.args([
                        "-vf",
                        "scale=trunc(iw/2)*2:trunc(ih/2)*2",
                        "-c:v",
                        "libx264",
                        "-crf",
                        "18",
                        "-preset",
                        "medium",
                        "-pix_fmt",
                        "yuv420p",
                        "-c:a",
                        "aac",
                        "-b:a",
                        "320k",
                        "-movflags",
                        "+faststart",
                    ]);
                    "HQ re-encode (CRF 18)"
                }
                "mkv" | "avi" => {
                    let mut copy_audio = std::process::Command::new(bin);
                    copy_audio.arg("-y").arg("-i").arg(src);
                    if target_ext == "mkv" {
                        copy_audio.args(["-map", "0:V?", "-map", "0:a?", "-map", "0:s?"]);
                    } else {
                        copy_audio.args(["-map", "0:V?", "-map", "0:a?"]);
                    }
                    copy_audio.args([
                        "-map_metadata",
                        "0",
                        "-vf",
                        "scale=trunc(iw/2)*2:trunc(ih/2)*2",
                        "-c:v",
                        "libx264",
                        "-crf",
                        "18",
                        "-preset",
                        "medium",
                        "-pix_fmt",
                        "yuv420p",
                        "-c:a",
                        "copy",
                    ]);
                    copy_audio.arg(dst);
                    match run_ffmpeg_with_progress(
                        copy_audio,
                        dst,
                        duration_secs,
                        cancel,
                        on_progress,
                    ) {
                        Ok(()) => return Ok("HQ re-encode (CRF 18)".into()),
                        Err(e) if e == "Cancelled" => return Err(e),
                        Err(_) => {
                            let _ = fs::remove_file(dst);
                        }
                    }
                    cmd.args([
                        "-vf",
                        "scale=trunc(iw/2)*2:trunc(ih/2)*2",
                        "-c:v",
                        "libx264",
                        "-crf",
                        "18",
                        "-preset",
                        "medium",
                        "-pix_fmt",
                        "yuv420p",
                        "-c:a",
                        "aac",
                        "-b:a",
                        "320k",
                    ]);
                    "HQ re-encode (CRF 18)"
                }
                "webm" => {
                    cmd.args([
                        "-c:v",
                        "libvpx-vp9",
                        "-crf",
                        "20",
                        "-b:v",
                        "0",
                        "-row-mt",
                        "1",
                        "-af",
                        "aformat=channel_layouts=7.1|5.1|stereo|mono",
                        "-c:a",
                        "libopus",
                        "-b:a",
                        "256k",
                    ]);
                    "HQ re-encode (VP9/Opus)"
                }
                _ => "HQ re-encode",
            };
            cmd.arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok(note.into())
        }
        "wav" => {
            let pcm = if probe_audio_sample_fmt_hi_res(bin, src) {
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
            let mut cmd = std::process::Command::new(bin);
            cmd.arg("-y")
                .arg("-i")
                .arg(src)
                .args(["-vn", "-c:a", "flac", "-compression_level", "5"])
                .arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok("Lossless FLAC".into())
        }
        "m4a" | "aac" => {
            let mut copy = std::process::Command::new(bin);
            copy.arg("-y")
                .arg("-i")
                .arg(src)
                .args(["-vn", "-c:a", "copy"]);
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
            let mut cmd = std::process::Command::new(bin);
            cmd.arg("-y")
                .arg("-i")
                .arg(src)
                .args(["-vn", "-c:a", "aac", "-b:a", "320k"]);
            if target_ext == "m4a" {
                cmd.args(["-movflags", "+faststart"]);
            }
            cmd.arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok("AAC 320k".into())
        }
        "mp3" => {
            let mut cmd = std::process::Command::new(bin);
            cmd.arg("-y")
                .arg("-i")
                .arg(src)
                .args(["-vn", "-c:a", "libmp3lame", "-q:a", "0"])
                .arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok("MP3 V0 (~245-320k)".into())
        }
        "opus" => {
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
                    "192k",
                ])
                .arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok("Opus 192k".into())
        }
        "ogg" => {
            let mut cmd = std::process::Command::new(bin);
            cmd.arg("-y")
                .arg("-i")
                .arg(src)
                .args(["-vn", "-c:a", "libvorbis", "-q:a", "8"])
                .arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok("Vorbis Q8".into())
        }
        "gif" => {
            let mut cmd = std::process::Command::new(bin);
            let vf = if is_still_image_ext(src) {
                "split[s0][s1];[s0]palettegen[p];[s1][p]paletteuse=dither=sierra2_4a"
            } else {
                "fps=15,scale='min(960,iw)':-1:flags=lanczos,split[s0][s1];[s0]palettegen=stats_mode=diff[p];[s1][p]paletteuse=dither=sierra2_4a"
            };
            cmd.arg("-y").arg("-i").arg(src).args(["-vf", vf]).arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok("HQ Palette GIF".into())
        }
        "avif" => {
            let has_alpha = probe_image_has_alpha(bin, src);
            let mut cmd = std::process::Command::new(bin);
            cmd.arg("-y").arg("-i").arg(src);
            if has_alpha {
                // libaom-av1 drops yuva420p; encode color + alpha as dual AV1 streams.
                cmd.args([
                    "-filter_complex",
                    "[0:v]format=rgba,split[rgb][a];[rgb]format=yuv420p[c];[a]alphaextract,format=gray,setparams=colorspace=unknown:range=full[alpha]",
                    "-map",
                    "[c]",
                    "-map",
                    "[alpha]",
                    "-frames:v",
                    "1",
                    "-c:v",
                    "libaom-av1",
                    "-crf",
                    "18",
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
                    "18",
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
            Ok(if has_alpha { "AVIF HQ (alpha)" } else { "AVIF HQ" }.into())
        }
        "jpg" | "jpeg" => {
            let mut cmd = std::process::Command::new(bin);
            cmd.arg("-y")
                .arg("-i")
                .arg(src)
                .args(["-frames:v", "1", "-q:v", "2"])
                .arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok("HQ JPEG".into())
        }
        "png" => {
            let mut cmd = std::process::Command::new(bin);
            cmd.arg("-y")
                .arg("-i")
                .arg(src)
                .args(["-frames:v", "1"])
                .arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok("Lossless PNG".into())
        }
        "webp" => {
            let mut cmd = std::process::Command::new(bin);
            cmd.arg("-y")
                .arg("-i")
                .arg(src)
                .args(["-frames:v", "1", "-c:v", "libwebp", "-lossless", "1"])
                .arg(dst);
            run_ffmpeg_with_progress(cmd, dst, duration_secs, cancel, on_progress)?;
            Ok("Lossless WebP".into())
        }
        "bmp" | "tiff" | "tif" => {
            let mut cmd = std::process::Command::new(bin);
            cmd.arg("-y")
                .arg("-i")
                .arg(src)
                .args(["-frames:v", "1"])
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

fn mkv_has_incompatible_mp4_codecs(ffmpeg_bin: &Path, src: &Path) -> bool {
    let mut cmd = std::process::Command::new(ffmpeg_bin);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["-hide_banner", "-i"]).arg(src);
    let Ok(out) = crate::state::run_command_with_timeout(&mut cmd, Duration::from_secs(10), "Probe MKV") else {
        return false;
    };
    let info = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
    info.contains("video: vp9")
        || info.contains("video: vp8")
        || info.contains("video: av1")
        || info.contains("audio: opus")
        || info.contains("audio: vorbis")
}

fn probe_image_has_alpha(ffmpeg_bin: &Path, src: &Path) -> bool {
    let mut cmd = std::process::Command::new(ffmpeg_bin);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["-hide_banner", "-i"]).arg(src);
    if let Ok(out) = crate::state::run_command_with_timeout(&mut cmd, Duration::from_secs(10), "Probe alpha") {
        let info = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
        for line in info.lines() {
            let trimmed = line.trim();
            if !(trimmed.starts_with("stream #") && trimmed.contains("video:")) {
                continue;
            }
            for tok in trimmed.split(|c: char| !c.is_ascii_alphanumeric()) {
                if matches!(
                    tok,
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
                ) {
                    return true;
                }
            }
        }
    }
    false
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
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
        .arg("--headless");
    if from_ext == "pdf" {
        cmd.arg("--infilter=writer_pdf_import");
    }
    cmd.arg("--convert-to")
        .arg(target_ext)
        .arg("--outdir")
        .arg(&tmp_out)
        .arg(src);
    run_cmd_checked(cmd, "LibreOffice", cancel)?;

    let produced = fs::read_dir(&tmp_out)
        .ok()
        .and_then(|mut it| it.find_map(|e| e.ok().map(|x| x.path())))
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
            assert_eq!(jobs.iter().find(|j| j.id == "existing").unwrap().status, "done");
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
}
