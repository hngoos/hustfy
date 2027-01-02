use crate::events::CoreEvent;
use crate::state::AppCore;
use futures_util::StreamExt;
use serde::Deserialize;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;
use url::Url;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const GITHUB_REPO: &str = "hngoos/hustfy";

static ACTIVE_UPDATE_CANCEL: OnceLock<Mutex<Option<watch::Sender<bool>>>> = OnceLock::new();
static UPDATE_ACTIVE_FLAG: AtomicBool = AtomicBool::new(false);

fn active_cancel_slot() -> &'static Mutex<Option<watch::Sender<bool>>> {
    ACTIVE_UPDATE_CANCEL.get_or_init(|| Mutex::new(None))
}

pub fn cancel_update_download() {
    if let Some(tx) = crate::state::lock_unpoison(active_cancel_slot()).as_ref() {
        let _ = tx.send(true);
    }
}

pub fn is_update_download_active() -> bool {
    UPDATE_ACTIVE_FLAG.load(Ordering::Acquire)
}

struct UpdateActiveGuard(watch::Sender<bool>);
impl Drop for UpdateActiveGuard {
    fn drop(&mut self) {
        let mut slot = crate::state::lock_unpoison(active_cancel_slot());
        if slot.as_ref().is_some_and(|s| s.same_channel(&self.0)) {
            *slot = None;
            UPDATE_ACTIVE_FLAG.store(false, Ordering::Release);
        }
    }
}

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub tag_name: String,
    pub download_url: String,
    pub asset_name: String,
    pub asset_size: u64,
    pub release_notes: String,
    pub html_url: String,
    pub sha256: Option<String>,
    pub checksums_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct UpdateCheckResult {
    pub info: Option<UpdateInfo>,
    pub etag: Option<String>,
    pub not_modified: bool,
}

#[derive(Debug, Clone)]
pub struct YtDlpUpdateResult {
    pub updated_tag: Option<String>,
    pub etag: Option<String>,
    pub not_modified: bool,
}

pub fn parse_checksums_txt(body: &str, asset_name: &str) -> Option<String> {
    let want = asset_name.trim().to_ascii_lowercase();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let (Some(raw_hash), Some(raw_rest)) = (parts.next(), parts.next()) else {
            continue;
        };
        let hash = raw_hash.trim();
        let rest = raw_rest.trim().trim_start_matches('*').trim();
        let file_part = rest.rsplit(['/', '\\']).next().unwrap_or(rest);
        if file_part.to_ascii_lowercase() == want
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(format!("sha256:{}", hash.to_ascii_lowercase()));
        }
    }
    None
}

async fn resolve_asset_sha256(
    client: &reqwest::Client,
    inline_digest: Option<&str>,
    checksums_url: Option<&str>,
    asset_name: &str,
    download_url: &str,
) -> Result<String, String> {
    if let Some(d) = inline_digest {
        let trimmed = d.trim();
        if trimmed.to_ascii_lowercase().starts_with("sha256:") {
            return Ok(trimmed.to_string());
        }
    }
    if let Some(url) = checksums_url {
        if !is_trusted_download_url(url) {
            return Err("Untrusted checksum URL rejected".into());
        }
        let resp = client
            .get(url)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| format!("Failed to fetch SHA-256 checksums: {}", e))?;
        if !is_trusted_download_url(resp.url().as_str()) {
            return Err("Untrusted checksum redirect URL rejected".into());
        }
        if !resp.status().is_success() {
            return Err(format!("Failed to fetch SHA-256 checksums (HTTP {})", resp.status()));
        }
        let txt = resp
            .text()
            .await
            .map_err(|e| format!("Failed to read SHA-256 checksums: {}", e))?;
        if let Some(found) = parse_checksums_txt(&txt, asset_name) {
            return Ok(found);
        }
    }
    #[cfg(test)]
    if download_url.starts_with("http://127.0.0.1:") {
        return Ok(String::new());
    }
    let _ = download_url;
    Err("Release missing SHA-256 checksum; refusing unverified update".into())
}

fn find_checksums_url(assets: &[GhAsset]) -> Option<String> {
    assets
        .iter()
        .find(|a| {
            let lower = a.name.to_ascii_lowercase();
            lower == "sha256sums.txt" || lower == "sha2-256sums" || lower == "sha256sums"
        })
        .map(|a| a.browser_download_url.clone())
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw
        .trim()
        .strip_prefix('v')
        .or_else(|| raw.trim().strip_prefix('V'))
        .unwrap_or(raw.trim());
    let core = trimmed.split(['-', '+']).next()?.trim();
    if core.is_empty() {
        return None;
    }
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

pub fn is_trusted_download_url(raw: &str) -> bool {
    #[cfg(test)]
    if raw.starts_with("http://127.0.0.1:") {
        return true;
    }
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    matches!(
        host.as_str(),
        "github.com" | "objects.githubusercontent.com" | "release-assets.githubusercontent.com"
    )
}

fn sanitize_tag(tag: &str) -> String {
    let s: String = tag
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() {
        "latest".into()
    } else {
        s
    }
}

pub fn is_portable_install() -> bool {
    crate::state::exe_dir()
        .map(|d| !crate::state::is_dev_target_dir(&d) && !d.join("unins000.exe").is_file())
        .unwrap_or(false)
}

fn select_release_asset(assets: &[GhAsset], prefer_portable: bool) -> Option<&GhAsset> {
    if prefer_portable {
        let zip_assets: Vec<&GhAsset> = assets
            .iter()
            .filter(|a| a.name.to_ascii_lowercase().ends_with(".zip"))
            .collect();
        if let Some(asset) = zip_assets
            .iter()
            .copied()
            .find(|a| a.name.to_ascii_lowercase().contains("portable"))
            .or_else(|| zip_assets.first().copied())
        {
            return Some(asset);
        }
    }
    let exe_assets: Vec<&GhAsset> = assets
        .iter()
        .filter(|a| a.name.to_ascii_lowercase().ends_with(".exe"))
        .collect();
    exe_assets
        .iter()
        .copied()
        .find(|a| a.name.to_ascii_lowercase().contains("setup"))
        .or_else(|| exe_assets.first().copied())
}

pub async fn check_for_update_from_url_with_mode_cached(
    client: reqwest::Client,
    api_url: &str,
    prefer_portable: bool,
    etag: Option<&str>,
) -> Result<UpdateCheckResult, String> {
    let mut req = client
        .get(api_url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .timeout(Duration::from_secs(15));
    if let Some(tag) = etag.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.header("If-None-Match", tag);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("Update check failed: {}", e))?;

    if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(UpdateCheckResult {
            info: None,
            etag: etag.map(|s| s.to_string()),
            not_modified: true,
        });
    }
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(UpdateCheckResult {
            info: None,
            etag: None,
            not_modified: false,
        });
    }
    if resp.status() == reqwest::StatusCode::FORBIDDEN
        || resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        return Err("GitHub API rate limit reached — please retry later.".into());
    }
    if !resp.status().is_success() {
        return Err(format!("Update check returned HTTP {}", resp.status()));
    }

    let new_etag = resp
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let body = resp
        .text()
        .await
        .map_err(|e| format!("Failed to read update response: {}", e))?;
    let release: GhRelease =
        serde_json::from_str(&body).map_err(|e| format!("Invalid update response: {}", e))?;

    if !is_newer_version(CURRENT_VERSION, &release.tag_name) {
        return Ok(UpdateCheckResult {
            info: None,
            etag: new_etag,
            not_modified: false,
        });
    }

    let asset = select_release_asset(&release.assets, prefer_portable)
        .ok_or_else(|| "Release contains no Windows installer (.exe) or portable (.zip) asset".to_string())?;

    if !is_trusted_download_url(&asset.browser_download_url) {
        return Err("Untrusted update download URL rejected".into());
    }

    let latest_version = release
        .tag_name
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_string();
    let checksums_url = find_checksums_url(&release.assets);

    Ok(UpdateCheckResult {
        info: Some(UpdateInfo {
            current_version: CURRENT_VERSION.to_string(),
            latest_version,
            tag_name: release.tag_name,
            download_url: asset.browser_download_url.clone(),
            asset_name: asset.name.clone(),
            asset_size: asset.size,
            release_notes: release.body,
            html_url: release.html_url,
            sha256: asset
                .digest
                .as_deref()
                .filter(|d| d.trim().to_ascii_lowercase().starts_with("sha256:"))
                .map(|d| d.trim().to_string()),
            checksums_url,
        }),
        etag: new_etag,
        not_modified: false,
    })
}

#[cfg(test)]
pub async fn check_for_update_from_url_with_mode(
    client: reqwest::Client,
    api_url: &str,
    prefer_portable: bool,
) -> Result<Option<UpdateInfo>, String> {
    Ok(check_for_update_from_url_with_mode_cached(client, api_url, prefer_portable, None)
        .await?
        .info)
}

#[cfg(test)]
pub async fn check_for_update_from_url(
    client: reqwest::Client,
    api_url: &str,
) -> Result<Option<UpdateInfo>, String> {
    check_for_update_from_url_with_mode(client, api_url, false).await
}

pub async fn check_for_update_cached(
    client: reqwest::Client,
    etag: Option<String>,
) -> Result<UpdateCheckResult, String> {
    let url = format!(
        "https://api.github.com/repos/{}/releases/latest",
        GITHUB_REPO
    );
    check_for_update_from_url_with_mode_cached(client, &url, is_portable_install(), etag.as_deref())
        .await
}

fn extract_zip_safely(zip_path: &Path, dst_dir: &Path) -> Result<PathBuf, String> {
    const MAX_ENTRIES: usize = 2_000;
    const MAX_UNCOMPRESSED: u64 = 512 * 1024 * 1024;
    let file = File::open(zip_path).map_err(|e| format!("Failed to open update archive: {}", e))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| format!("Invalid portable update archive: {}", e))?;
    if archive.len() > MAX_ENTRIES {
        return Err("Portable archive contains too many entries".into());
    }
    fs::create_dir_all(dst_dir).map_err(|e| format!("Failed to create extract dir: {}", e))?;

    let mut remaining = MAX_UNCOMPRESSED;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        let Some(rel) = entry.enclosed_name().map(|p| p.to_path_buf()) else {
            return Err("Portable archive contained an unsafe path".into());
        };
        let out_path = dst_dir.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&out_path).map_err(|e| e.to_string())?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let mut out = File::create(&out_path).map_err(|e| e.to_string())?;
            crate::state::copy_bounded(&mut entry, &mut out, &mut remaining, "512 MB")?;
        }
    }

    if dst_dir.join("Hustfy").join("hustfy.exe").is_file() {
        Ok(dst_dir.join("Hustfy"))
    } else if dst_dir.join("hustfy.exe").is_file() {
        Ok(dst_dir.to_path_buf())
    } else {
        Err("Portable archive did not contain hustfy.exe".into())
    }
}

pub async fn download_and_launch_update(
    core: Arc<AppCore>,
    info: UpdateInfo,
) -> Result<PathBuf, String> {
    let (cancel_tx, cancel_rx) = watch::channel(false);
    download_and_launch_update_with_cancel(core, info, cancel_tx, cancel_rx).await
}

pub async fn download_and_launch_update_with_cancel(
    core: Arc<AppCore>,
    info: UpdateInfo,
    cancel_tx: watch::Sender<bool>,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<PathBuf, String> {
    {
        let mut slot = crate::state::lock_unpoison(active_cancel_slot());
        if let Some(prev) = slot.replace(cancel_tx.clone()) {
            let _ = prev.send(true);
        }
        UPDATE_ACTIVE_FLAG.store(true, Ordering::Release);
    }
    let _active_guard = UpdateActiveGuard(cancel_tx);
    if *cancel_rx.borrow() {
        return Err("Cancelled".into());
    }

    if !is_trusted_download_url(&info.download_url) {
        return Err("Untrusted update download URL rejected".into());
    }

    let is_zip = info.asset_name.to_ascii_lowercase().ends_with(".zip");
    let dir = std::env::temp_dir().join(format!("hustfy-update-{}", sanitize_tag(&info.tag_name)));
    fs::create_dir_all(&dir).map_err(|e| format!("Failed to create update folder: {}", e))?;
    let final_name = if is_zip {
        "Hustfy-Portable.zip"
    } else {
        "Hustfy-Setup.exe"
    };
    let tmp_path = dir.join(format!("{}.tmp", final_name));
    let final_path = dir.join(final_name);

    let portable_target_dir = if is_zip {
        let target_dir = crate::state::exe_dir()
            .filter(|d| !crate::state::is_dev_target_dir(d))
            .ok_or_else(|| "Cannot determine portable install directory".to_string())?;
        if !crate::state::dir_is_writable(&target_dir) {
            return Err(format!(
                "Portable folder is read-only ({}); move Hustfy to a writable folder to update.",
                target_dir.display()
            ));
        }
        Some(target_dir)
    } else {
        None
    };

    let expected_sha256 = tokio::select! {
        _ = cancel_rx.changed() => return Err("Cancelled".into()),
        res = resolve_asset_sha256(
            &core.http_client,
            info.sha256.as_deref(),
            info.checksums_url.as_deref(),
            &info.asset_name,
            &info.download_url,
        ) => res?,
    };
    if *cancel_rx.borrow() {
        return Err("Cancelled".into());
    }

    let resp = tokio::select! {
        _ = cancel_rx.changed() => return Err("Cancelled".into()),
        res = core.http_client.get(&info.download_url).send() => {
            res.map_err(|e| format!("Failed to download update: {}", e))?
        }
    };
    if !is_trusted_download_url(resp.url().as_str()) {
        return Err("Untrusted update redirect URL rejected".into());
    }
    if !resp.status().is_success() {
        return Err(format!("Update download returned HTTP {}", resp.status()));
    }

    let total = resp.content_length().unwrap_or(info.asset_size);
    let mut file = tokio::fs::File::create(&tmp_path)
        .await
        .map_err(|e| format!("Failed to create update file: {}", e))?;

    let mut stream = resp.bytes_stream();
    let mut downloaded = 0u64;
    let mut last_emit = Instant::now();
    let _ = core.events.send(CoreEvent::UpdateProgress(0.0));

    loop {
        let next_chunk = tokio::select! {
            _ = cancel_rx.changed() => {
                drop(file);
                let _ = fs::remove_file(&tmp_path);
                return Err("Cancelled".into());
            }
            c = stream.next() => c,
        };
        let Some(chunk) = next_chunk else {
            break;
        };
        let bytes = match chunk {
            Ok(b) => b,
            Err(e) => {
                drop(file);
                let _ = fs::remove_file(&tmp_path);
                return Err(format!("Update stream error: {}", e));
            }
        };
        if let Err(e) = file.write_all(&bytes).await {
            drop(file);
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("Failed to write update: {}", e));
        }
        downloaded += bytes.len() as u64;
        if last_emit.elapsed() >= Duration::from_millis(150) {
            last_emit = Instant::now();
            if total > 0 {
                let pct = (downloaded as f64 / total as f64 * 100.0).clamp(0.0, 100.0) as f32;
                let _ = core.events.send(CoreEvent::UpdateProgress(pct));
            }
        }
    }
    file.flush()
        .await
        .map_err(|e| format!("Failed to flush update: {}", e))?;
    drop(file);
    if *cancel_rx.borrow() {
        let _ = fs::remove_file(&tmp_path);
        return Err("Cancelled".into());
    }

    // Sanity-check downloaded archive/executable header.
    let mut magic = [0u8; 2];
    let mut check_f = File::open(&tmp_path).map_err(|e| e.to_string())?;
    let meta_len = check_f.metadata().map(|m| m.len()).unwrap_or(0);
    let expected_magic = if is_zip { b"PK" } else { b"MZ" };
    let min_len = if is_zip { 4 } else { 2 };
    if meta_len < min_len || check_f.read_exact(&mut magic).is_err() || &magic != expected_magic {
        let _ = fs::remove_file(&tmp_path);
        return Err(if is_zip {
            "Downloaded portable update is not a valid ZIP archive".into()
        } else {
            "Downloaded update is not a valid Windows executable".into()
        });
    }
    drop(check_f);

    if !expected_sha256.is_empty() {
        let tmp_check = tmp_path.clone();
        let digest_c = expected_sha256;
        let verify_res = tokio::task::spawn_blocking(move || {
            crate::state::verify_sha256_file(&tmp_check, &digest_c)
        })
        .await
        .map_err(|e| e.to_string())?;
        if let Err(e) = verify_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("Update integrity check failed: {}", e));
        }
    }
    if *cancel_rx.borrow() {
        let _ = fs::remove_file(&tmp_path);
        return Err("Cancelled".into());
    }

    if final_path.exists() {
        let _ = fs::remove_file(&final_path);
    }
    fs::rename(&tmp_path, &final_path).map_err(|e| e.to_string())?;
    let _ = core.events.send(CoreEvent::UpdateProgress(100.0));

    if is_zip {
        let target_dir = portable_target_dir
            .ok_or_else(|| "Cannot determine portable install directory".to_string())?;
        let extract_root = dir.join("extracted");
        if extract_root.exists() {
            let _ = fs::remove_dir_all(&extract_root);
        }
        let zip_clone = final_path.clone();
        let src_dir = tokio::task::spawn_blocking(move || extract_zip_safely(&zip_clone, &extract_root))
            .await
            .map_err(|e| e.to_string())??;
        if *cancel_rx.borrow() {
            let _ = fs::remove_dir_all(&dir);
            return Err("Cancelled".into());
        }

        let script = r#"
$pidWait = [int]$env:HUSTFY_PID
for ($i = 0; $i -lt 30; $i++) {
    if (-not (Get-Process -Id $pidWait -ErrorAction SilentlyContinue)) { break }
    Start-Sleep -Milliseconds 500
}
$src = $env:HUSTFY_SRC_DIR
$dst = $env:HUSTFY_DST_DIR
$dstPrefix = ($dst.TrimEnd('\', '/')) + '\'
foreach ($n in @('hustfy','ffmpeg','ffprobe','yt-dlp','soffice','soffice.bin','realesrgan-ncnn-vulkan')) {
    $procs = Get-Process -Name $n -ErrorAction SilentlyContinue | Where-Object {
        $_.Path -and $_.Path.StartsWith($dstPrefix, [System.StringComparison]::OrdinalIgnoreCase)
    }
    if ($procs) {
        $procs | Stop-Process -Force -ErrorAction SilentlyContinue
        $procs | Wait-Process -Timeout 5 -ErrorAction SilentlyContinue
    }
}
New-Item -ItemType Directory -Path $dst -Force | Out-Null
$failed = $false
$errs = @()
$exeDst = Join-Path $dst 'hustfy.exe'
$exeBak = Join-Path $dst 'hustfy.exe.bak'
$exeNew = Join-Path $dst 'hustfy.exe.new'
$backedUp = $false
$swapped = $false
# Copy tools first so hustfy.exe is never swapped onto broken/partial tools.
$srcTools = Join-Path $src 'tools'
$dstTools = Join-Path $dst 'tools'
if (Test-Path -LiteralPath $srcTools) {
    New-Item -ItemType Directory -Path $dstTools -Force | Out-Null
    $ok = $false
    $lastErr = ''
    for ($try = 0; $try -lt 10; $try++) {
        try {
            Get-ChildItem -LiteralPath $srcTools -Force -ErrorAction Stop | ForEach-Object {
                Copy-Item -LiteralPath $_.FullName -Destination $dstTools -Recurse -Force -ErrorAction Stop
            }
            $ok = $true
            break
        } catch { $lastErr = "$_"; Start-Sleep -Milliseconds 500 }
    }
    if (-not $ok) { $failed = $true; $errs += "copy tools failed: $lastErr" }
}
if (-not $failed) {
    foreach ($item in (Get-ChildItem -LiteralPath $src -File -ErrorAction SilentlyContinue)) {
        $isMainExe = ($item.Name -ieq 'hustfy.exe')
        $df = if ($isMainExe) { $exeNew } else { Join-Path $dst $item.Name }
        $ok = $false
        $lastErr = ''
        for ($try = 0; $try -lt 10; $try++) {
            try { Copy-Item -LiteralPath $item.FullName -Destination $df -Force -ErrorAction Stop; $ok = $true; break }
            catch { $lastErr = "$_"; Start-Sleep -Milliseconds 500 }
        }
        if (-not $ok) {
            $failed = $true
            $errs += "copy $($item.Name) failed: $lastErr"
        }
    }
}
if (-not $failed -and (Test-Path -LiteralPath $exeNew) -and ((Get-Item -LiteralPath $exeNew).Length -gt 0)) {
    try {
        if (Test-Path -LiteralPath $exeDst) {
            if (Test-Path -LiteralPath $exeBak) { Remove-Item -LiteralPath $exeBak -Force -ErrorAction SilentlyContinue }
            Move-Item -LiteralPath $exeDst -Destination $exeBak -Force -ErrorAction Stop
            $backedUp = $true
        }
        Move-Item -LiteralPath $exeNew -Destination $exeDst -Force -ErrorAction Stop
        $swapped = $true
    } catch {
        $failed = $true
        $errs += "swap hustfy.exe failed: $_"
    }
} elseif (Test-Path -LiteralPath $exeNew) {
    Remove-Item -LiteralPath $exeNew -Force -ErrorAction SilentlyContinue
}
if ($failed -and $backedUp -and (Test-Path -LiteralPath $exeBak)) {
    try {
        if (Test-Path -LiteralPath $exeDst) { Remove-Item -LiteralPath $exeDst -Force -ErrorAction SilentlyContinue }
        Move-Item -LiteralPath $exeBak -Destination $exeDst -Force -ErrorAction Stop
        $swapped = $false
    } catch { $errs += "rollback hustfy.exe failed: $_" }
}
if (-not $failed -and $swapped -and $backedUp -and (Test-Path -LiteralPath $exeBak) -and (Test-Path -LiteralPath $exeDst) -and ((Get-Item -LiteralPath $exeDst).Length -gt 0)) {
    Remove-Item -LiteralPath $exeBak -Force -ErrorAction SilentlyContinue
}
if ($failed -and $env:HUSTFY_TMP_ROOT) {
    $log = Join-Path $env:HUSTFY_TMP_ROOT 'FAILED.log'
    ($errs -join "`n") | Set-Content -LiteralPath $log -Encoding UTF8 -ErrorAction SilentlyContinue
} elseif (-not $failed -and $env:HUSTFY_TMP_ROOT -and (Test-Path -LiteralPath $env:HUSTFY_TMP_ROOT)) {
    Remove-Item -LiteralPath $env:HUSTFY_TMP_ROOT -Recurse -Force -ErrorAction SilentlyContinue
}
if (Test-Path -LiteralPath $exeDst) { Start-Process -FilePath $exeDst -WorkingDirectory $dst }
"#;
        let mut cmd = std::process::Command::new("powershell.exe");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script,
        ])
        .env("HUSTFY_PID", std::process::id().to_string())
        .env("HUSTFY_SRC_DIR", &src_dir)
        .env("HUSTFY_DST_DIR", &target_dir)
        .env("HUSTFY_TMP_ROOT", &dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
        if *cancel_rx.borrow() {
            return Err("Cancelled".into());
        }
        cmd.spawn()
            .map_err(|e| format!("Failed to launch portable updater: {}", e))?;
        return Ok(final_path);
    }

    if *cancel_rx.borrow() {
        return Err("Cancelled".into());
    }
    let mut cmd = std::process::Command::new(&final_path);
    cmd.args([
        "/SILENT",
        "/SUPPRESSMSGBOXES",
        "/NORESTART",
        "/CLOSEAPPLICATIONS",
        "/relaunch=1",
    ]);
    cmd.arg(format!("/waitpid={}", std::process::id()));
    if let Some(exe_dir) = crate::state::exe_dir() {
        if !crate::state::is_dev_target_dir(&exe_dir) {
            cmd.arg(format!("/DIR={}", exe_dir.display()));
        }
    }
    cmd.spawn()
        .map_err(|e| format!("Failed to launch updater: {}", e))?;

    Ok(final_path)
}

pub fn is_newer_ytdlp_version(current: &str, latest: &str) -> bool {
    let parse_parts = |s: &str| -> Option<Vec<u64>> {
        let trimmed = s
            .trim()
            .trim_start_matches(['v', 'V'])
            .split(['-', '+'])
            .next()?
            .trim();
        if trimmed.is_empty() {
            return None;
        }
        let mut out = Vec::new();
        for p in trimmed.split('.') {
            out.push(p.parse::<u64>().ok()?);
        }
        Some(out)
    };
    let (Some(cur), Some(lat)) = (parse_parts(current), parse_parts(latest)) else {
        return false;
    };
    let max_len = cur.len().max(lat.len());
    for i in 0..max_len {
        let c = *cur.get(i).unwrap_or(&0);
        let l = *lat.get(i).unwrap_or(&0);
        if l != c {
            return l > c;
        }
    }
    false
}

fn is_ytdlp_busy(core: &AppCore) -> bool {
    core.ytdlp_in_use.load(std::sync::atomic::Ordering::Acquire) > 0
        || crate::state::lock_unpoison(&core.downloads)
            .iter()
            .any(|d| d.status == "active" && d.engine.starts_with("yt-dlp"))
}

pub async fn check_and_update_ytdlp_cached(
    core: Arc<AppCore>,
    etag: Option<String>,
) -> Result<YtDlpUpdateResult, String> {
    if is_ytdlp_busy(&core) {
        return Ok(YtDlpUpdateResult {
            updated_tag: None,
            etag,
            not_modified: false,
        });
    }
    let ytdlp_dir = crate::state::resolve_tools_dir(&core.app_data_dir).join("yt-dlp");
    let _ = fs::create_dir_all(&ytdlp_dir);
    let ytdlp_path = ytdlp_dir.join("yt-dlp.exe");

    let current_ver = if let Some(current_ytdlp) = crate::state::find_binary("yt-dlp") {
        let ver_job = crate::state::ScopedJob::new();
        let mut ver_cmd = tokio::process::Command::new(&current_ytdlp);
        #[cfg(windows)]
        ver_cmd.creation_flags(0x0800_0000);
        ver_cmd
            .arg("--version")
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let ver_child = ver_cmd
            .spawn()
            .map_err(|e| format!("Failed to run yt-dlp: {}", e))?;
        crate::state::attach_tokio_child_jobs(&ver_child, ver_job.as_ref());
        let ver_out = tokio::time::timeout(Duration::from_secs(15), ver_child.wait_with_output())
            .await
            .map_err(|_| "Timed out reading yt-dlp version".to_string())?
            .map_err(|e| format!("Failed to run yt-dlp: {}", e))?;
        drop(ver_job);
        if !ver_out.status.success() {
            String::new()
        } else {
            String::from_utf8_lossy(&ver_out.stdout).trim().to_string()
        }
    } else {
        // Missing yt-dlp: treat as empty version so Check updates downloads the latest verified binary.
        String::new()
    };
    let stored_etag = if current_ver.is_empty() {
        None
    } else {
        parse_version_bound_etag(etag.as_deref(), &current_ver)
    };
    let bind_etag = |raw: Option<String>| raw.map(|t| format!("{}|{}", current_ver, t));

    let mut req = core
        .http_client
        .get("https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest")
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .timeout(Duration::from_secs(15));
    if let Some(tag) = stored_etag {
        req = req.header("If-None-Match", tag);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("yt-dlp update check failed: {}", e))?;
    if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(YtDlpUpdateResult {
            updated_tag: None,
            etag,
            not_modified: true,
        });
    }
    if resp.status() == reqwest::StatusCode::FORBIDDEN
        || resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        return Err("GitHub API rate limit reached — please retry later.".into());
    }
    if !resp.status().is_success() {
        return Err(format!("yt-dlp update check returned HTTP {}", resp.status()));
    }
    let new_etag = resp
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let body = resp
        .text()
        .await
        .map_err(|e| format!("Failed to read yt-dlp release info: {}", e))?;
    let release: GhRelease =
        serde_json::from_str(&body).map_err(|e| format!("Invalid yt-dlp release JSON: {}", e))?;

    if !current_ver.is_empty() && !is_newer_ytdlp_version(&current_ver, &release.tag_name) {
        return Ok(YtDlpUpdateResult {
            updated_tag: None,
            etag: bind_etag(new_etag),
            not_modified: false,
        });
    }

    let asset = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("yt-dlp.exe"))
        .ok_or_else(|| "yt-dlp release missing yt-dlp.exe asset".to_string())?;
    if !is_trusted_download_url(&asset.browser_download_url) {
        return Err("Untrusted yt-dlp download URL rejected".into());
    }
    let checksums_url = find_checksums_url(&release.assets);

    let expected_sha256 = resolve_asset_sha256(
        &core.http_client,
        asset.digest.as_deref(),
        checksums_url.as_deref(),
        &asset.name,
        &asset.browser_download_url,
    )
    .await?;

    let new_path = ytdlp_path.with_file_name(format!("yt-dlp.{}.tmp", uuid::Uuid::new_v4().simple()));
    let dl_resp = core
        .http_client
        .get(&asset.browser_download_url)
        .send()
        .await
        .map_err(|e| format!("Failed to download yt-dlp: {}", e))?;
    if !is_trusted_download_url(dl_resp.url().as_str()) {
        return Err("Untrusted yt-dlp redirect URL rejected".into());
    }
    if !dl_resp.status().is_success() {
        return Err(format!("yt-dlp download returned HTTP {}", dl_resp.status()));
    }

    let mut file = tokio::fs::File::create(&new_path)
        .await
        .map_err(|e| format!("Failed to write yt-dlp.exe.new: {}", e))?;
    let mut stream = dl_resp.bytes_stream();
    let mut total = 0u64;
    loop {
        let next = match tokio::time::timeout(Duration::from_secs(30), stream.next()).await {
            Ok(n) => n,
            Err(_) => {
                drop(file);
                let _ = fs::remove_file(&new_path);
                return Err("yt-dlp download timed out".to_string());
            }
        };
        let Some(chunk) = next else {
            break;
        };
        let bytes = match chunk {
            Ok(b) => b,
            Err(e) => {
                drop(file);
                let _ = fs::remove_file(&new_path);
                return Err(format!("yt-dlp stream error: {}", e));
            }
        };
        if let Err(e) = file.write_all(&bytes).await {
            drop(file);
            let _ = fs::remove_file(&new_path);
            return Err(format!("Failed to write yt-dlp update: {}", e));
        }
        total += bytes.len() as u64;
    }
    file.flush()
        .await
        .map_err(|e| format!("Failed to flush yt-dlp update: {}", e))?;
    drop(file);

    let mut magic = [0u8; 2];
    let ok_pe = total >= 1_000_000
        && File::open(&new_path)
            .and_then(|mut f| f.read_exact(&mut magic))
            .is_ok()
        && &magic == b"MZ";
    if !ok_pe {
        let _ = fs::remove_file(&new_path);
        return Err("Downloaded yt-dlp.exe failed validation".into());
    }

    if !expected_sha256.is_empty() {
        let new_c = new_path.clone();
        let digest_c = expected_sha256;
        let verify_res = tokio::task::spawn_blocking(move || {
            crate::state::verify_sha256_file(&new_c, &digest_c)
        })
        .await
        .map_err(|e| e.to_string())?;
        if let Err(e) = verify_res {
            let _ = fs::remove_file(&new_path);
            return Err(format!("yt-dlp integrity check failed: {}", e));
        }
    }

    if is_ytdlp_busy(&core) {
        let _ = fs::remove_file(&new_path);
        // Preserve previous ETag so the next check retries the skipped yt-dlp update.
        return Ok(YtDlpUpdateResult {
            updated_tag: None,
            etag,
            not_modified: false,
        });
    }

    crate::state::replace_file_atomic(&new_path, &ytdlp_path)
        .map_err(|e| format!("Failed to activate new yt-dlp.exe: {}", e))?;
    let bound_etag = new_etag.map(|t| format!("{}|{}", release.tag_name, t));
    Ok(YtDlpUpdateResult {
        updated_tag: Some(release.tag_name),
        etag: bound_etag,
        not_modified: false,
    })
}

fn parse_version_bound_etag<'a>(stored: Option<&'a str>, current_ver: &str) -> Option<&'a str> {
    let raw = stored?.trim();
    let (ver, tag) = raw.split_once('|')?;
    let tag = tag.trim();
    if ver.trim() == current_ver.trim() && !tag.is_empty() {
        Some(tag)
    } else {
        None
    }
}

pub fn cleanup_stale_temp_dir(temp_root: &Path, now: std::time::SystemTime) {
    let Ok(entries) = fs::read_dir(temp_root) else {
        return;
    };
    let stale_age = Duration::from_secs(12 * 3600);
    for entry in entries.flatten() {
        let p = entry.path();
        // Never recurse into symlinks or junctions inside %TEMP%.
        if fs::symlink_metadata(&p)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(true)
        {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        let remove = if name.starts_with("hustfy-update-") {
            if is_update_download_active() {
                false
            } else if p.join("FAILED.log").is_file() || p.join("FAILED.shown.log").is_file() {
                fs::symlink_metadata(&p)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|mtime| now.duration_since(mtime).ok())
                    .map(|age| age >= stale_age)
                    .unwrap_or(false)
            } else {
                let current_dir_v = format!(
                    "hustfy-update-{}",
                    sanitize_tag(&format!("v{}", CURRENT_VERSION))
                )
                .to_ascii_lowercase();
                let current_dir_plain =
                    format!("hustfy-update-{}", sanitize_tag(CURRENT_VERSION)).to_ascii_lowercase();
                if name == current_dir_v || name == current_dir_plain {
                    true
                } else {
                    fs::symlink_metadata(&p)
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|mtime| now.duration_since(mtime).ok())
                        .map(|age| age >= Duration::from_secs(30 * 60))
                        .unwrap_or(false)
                }
            }
        } else if name.starts_with("hustfy-") {
            fs::symlink_metadata(&p)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|mtime| now.duration_since(mtime).ok())
                .map(|age| age >= stale_age)
                .unwrap_or(false)
        } else {
            false
        };
        if remove {
            if p.is_dir() {
                let _ = fs::remove_dir_all(&p);
            } else {
                let _ = fs::remove_file(&p);
            }
        }
    }
}

/// Reads and marks-shown the newest unread portable-update `FAILED.log` under `temp_root`.
pub fn take_recent_portable_update_failure(temp_root: &Path) -> Option<String> {
    let entries = fs::read_dir(temp_root).ok()?;
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let p = entry.path();
        if fs::symlink_metadata(&p)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(true)
        {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if !name.starts_with("hustfy-update-") {
            continue;
        }
        let log = p.join("FAILED.log");
        if !log.is_file() {
            continue;
        }
        let mtime = fs::metadata(&log)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        if best.as_ref().map(|(t, _)| mtime > *t).unwrap_or(true) {
            best = Some((mtime, log));
        }
    }
    let (_, log_path) = best?;
    let raw = fs::read_to_string(&log_path).ok()?;
    let shown = log_path.with_file_name("FAILED.shown.log");
    let _ = fs::remove_file(&shown);
    let _ = fs::rename(&log_path, &shown);
    let summary: String = raw
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    (!summary.is_empty()).then_some(summary)
}

pub fn spawn_startup_temp_cleanup() {
    std::thread::spawn(|| {
        // Let any self-updating installer process exit before deleting its temp dir.
        std::thread::sleep(Duration::from_secs(4));
        cleanup_stale_temp_dir(&std::env::temp_dir(), std::time::SystemTime::now());
        if let Some(dir) = crate::state::exe_dir() {
            let bak = dir.join("hustfy.exe.bak");
            if bak.is_file() && dir.join("hustfy.exe").is_file() {
                let _ = fs::remove_file(&bak);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn compares_semver_tags_correctly() {
        assert_eq!(parse_semver("v1.0.0"), Some((1, 0, 0)));
        assert_eq!(parse_semver("V1.2"), Some((1, 2, 0)));
        assert_eq!(parse_semver("2.0.0-beta.1"), Some((2, 0, 0)));
        assert_eq!(parse_semver("invalid"), None);
        assert!(!is_newer_version("1.0.0", "v1.0.0"));
        assert!(is_newer_version("1.0.0", "v1.0.1"));
        assert!(is_newer_version("1.2.0", "v1.10.0"));
        assert!(!is_newer_version("1.0.0", "v0.9.9"));
        assert!(is_newer_version("1.0.0", "v2.0.0-beta.1"));
    }

    #[test]
    fn compares_ytdlp_date_versions_correctly() {
        assert!(is_newer_ytdlp_version("2026.03.17", "2026.04.01"));
        assert!(is_newer_ytdlp_version("2026.03.17", "v2026.03.18"));
        assert!(!is_newer_ytdlp_version("2026.03.17", "2026.03.17"));
        assert!(!is_newer_ytdlp_version("2026.10.01", "2026.09.30"));
        assert!(!is_newer_ytdlp_version("invalid", "2026.04.01"));
        assert!(is_newer_ytdlp_version("2026.03.17", "2026.03.17.1"));
    }

    #[test]
    fn validates_trusted_github_release_urls() {
        assert!(is_trusted_download_url(
            "https://github.com/hngoos/hustfy/releases/download/v1.1.0/Hustfy-Setup.exe"
        ));
        assert!(is_trusted_download_url(
            "https://objects.githubusercontent.com/github-production-release-asset/123"
        ));
        assert!(is_trusted_download_url(
            "https://release-assets.githubusercontent.com/abc"
        ));
        assert!(!is_trusted_download_url("http://github.com/hngoos/hustfy/releases/a.exe"));
        assert!(!is_trusted_download_url("https://evil.example.com/Hustfy-Setup.exe"));
    }

    #[test]
    fn selects_portable_or_installer_asset_accurately() {
        let both = vec![
            GhAsset {
                name: "Hustfy-Setup.exe".into(),
                browser_download_url: "https://github.com/hngoos/hustfy/releases/download/v1.0.3/Hustfy-Setup.exe".into(),
                size: 100,
                digest: None,
            },
            GhAsset {
                name: "Hustfy-Portable.zip".into(),
                browser_download_url: "https://github.com/hngoos/hustfy/releases/download/v1.0.3/Hustfy-Portable.zip".into(),
                size: 100,
                digest: None,
            },
        ];
        assert_eq!(select_release_asset(&both, true).unwrap().name, "Hustfy-Portable.zip");
        assert_eq!(select_release_asset(&both, false).unwrap().name, "Hustfy-Setup.exe");

        let exe_only = vec![both[0].clone()];
        assert_eq!(select_release_asset(&exe_only, true).unwrap().name, "Hustfy-Setup.exe");
    }

    async fn spawn_mock_api(status_line: &'static str, body: String) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status_line,
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{}/repos/hngoos/hustfy/releases/latest", addr)
    }

    #[tokio::test]
    async fn checks_update_from_mock_release_api() {
        let client = reqwest::Client::new();

        let newer_body = r#"{
            "tag_name": "v2.9.0",
            "body": "Bug fixes and speed improvements",
            "html_url": "https://github.com/hngoos/hustfy/releases/tag/v2.9.0",
            "assets": [
                {"name": "checksums.txt", "browser_download_url": "https://github.com/hngoos/hustfy/releases/download/v2.9.0/checksums.txt", "size": 100},
                {"name": "Hustfy-Setup.exe", "browser_download_url": "https://github.com/hngoos/hustfy/releases/download/v2.9.0/Hustfy-Setup.exe", "size": 61000000, "digest": "sha256:2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"}
            ]
        }"#.to_string();
        let url_newer = spawn_mock_api("200 OK", newer_body).await;
        let info = check_for_update_from_url(client.clone(), &url_newer)
            .await
            .unwrap()
            .expect("expected update info");
        assert_eq!(info.tag_name, "v2.9.0");
        assert_eq!(info.latest_version, "2.9.0");
        assert_eq!(info.asset_name, "Hustfy-Setup.exe");
        assert_eq!(info.sha256.as_deref(), Some("sha256:2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"));
        let sums = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824 *Hustfy-Setup.exe\n";
        assert_eq!(
            parse_checksums_txt(sums, "hustfy-setup.exe").as_deref(),
            Some("sha256:2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824")
        );
        assert!(parse_checksums_txt("invalid line", "Hustfy-Setup.exe").is_none());
        let sums_with_header = "header_no_space\n2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824  Hustfy-Setup.exe\n";
        assert_eq!(
            parse_checksums_txt(sums_with_header, "Hustfy-Setup.exe").as_deref(),
            Some("sha256:2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824")
        );

        let same_body = r#"{"tag_name": "v1.0.0", "assets": []}"#.to_string();
        let url_same = spawn_mock_api("200 OK", same_body).await;
        assert!(check_for_update_from_url(client.clone(), &url_same)
            .await
            .unwrap()
            .is_none());

        let url_404 = spawn_mock_api("404 Not Found", "{}".to_string()).await;
        assert!(check_for_update_from_url(client, &url_404)
            .await
            .unwrap()
            .is_none());
    }

    #[test]
    fn cleans_stale_update_temp_dirs_without_touching_unrelated_files() {
        let dir = tempfile::tempdir().unwrap();
        let upd = dir.path().join("hustfy-update-v1.0.3");
        let ocr = dir.path().join("hustfy-ocr-abc.png");
        let img_tmp = dir.path().join("hustfy-img-abc.png");
        let webp_tmp = dir.path().join("hustfy-webp-abc.png");
        let heic_tmp = dir.path().join("hustfy-heic-abc.png");
        let shot = dir.path().join("hustfy-shot-prof-1");
        let keep = dir.path().join("other-app-temp");
        fs::create_dir_all(&upd).unwrap();
        fs::write(upd.join("Hustfy-Setup.exe"), b"MZ").unwrap();
        fs::write(&ocr, b"png").unwrap();
        fs::write(&img_tmp, b"png").unwrap();
        fs::write(&webp_tmp, b"png").unwrap();
        fs::write(&heic_tmp, b"png").unwrap();
        fs::create_dir_all(&shot).unwrap();
        fs::create_dir_all(&keep).unwrap();
        fs::write(keep.join("keep.txt"), b"ok").unwrap();

        let future = std::time::SystemTime::now() + Duration::from_secs(13 * 3600);
        cleanup_stale_temp_dir(dir.path(), future);
        assert!(!upd.exists());
        assert!(!ocr.exists());
        assert!(!img_tmp.exists());
        assert!(!webp_tmp.exists());
        assert!(!heic_tmp.exists());
        assert!(!shot.exists());
        assert!(keep.join("keep.txt").is_file());

        // Keep hustfy-update-* containing FAILED.log for 12h; clean dirs retained 30m so active downloads survive startup cleanup;
        // current version's installer temp dir is cleaned immediately on startup once that version is running.
        let upd_failed = dir.path().join("hustfy-update-failed");
        let upd_clean = dir.path().join("hustfy-update-clean");
        let upd_current = dir
            .path()
            .join(format!("hustfy-update-v{}", CURRENT_VERSION));
        fs::create_dir_all(&upd_failed).unwrap();
        fs::write(upd_failed.join("FAILED.log"), b"copy failed").unwrap();
        fs::create_dir_all(&upd_clean).unwrap();
        fs::create_dir_all(&upd_current).unwrap();
        cleanup_stale_temp_dir(dir.path(), std::time::SystemTime::now());
        assert!(!upd_current.exists(), "current version update dir should be removed immediately");
        assert!(upd_failed.exists(), "FAILED.log dir should be retained under 12h");
        assert!(upd_clean.exists(), "fresh update dir should be retained under 30m");
        let after_31m = std::time::SystemTime::now() + Duration::from_secs(31 * 60);
        cleanup_stale_temp_dir(dir.path(), after_31m);
        assert!(upd_failed.exists(), "FAILED.log dir should still be retained under 12h");
        assert!(!upd_clean.exists(), "stale clean update dir should be removed after 30m");
        cleanup_stale_temp_dir(dir.path(), future);
        assert!(!upd_failed.exists(), "FAILED.log dir should be removed after 12h");

        // hustfy-svg-* temp dirs are cleaned after 12h.
        let svg_tmp = dir.path().join("hustfy-svg-test1");
        fs::create_dir_all(&svg_tmp).unwrap();
        cleanup_stale_temp_dir(dir.path(), future);
        assert!(!svg_tmp.exists(), "hustfy-svg-* dir should be removed after 12h");
    }

    #[test]
    fn reads_portable_update_failure_once() {
        let dir = tempfile::tempdir().unwrap();
        assert!(take_recent_portable_update_failure(dir.path()).is_none());
        let upd = dir.path().join("hustfy-update-v1.3.1");
        fs::create_dir_all(&upd).unwrap();
        fs::write(upd.join("FAILED.log"), "\u{feff}copy hustfy.exe failed: locked\n").unwrap();
        assert_eq!(
            take_recent_portable_update_failure(dir.path()).as_deref(),
            Some("copy hustfy.exe failed: locked")
        );
        assert!(take_recent_portable_update_failure(dir.path()).is_none());
        assert!(upd.join("FAILED.shown.log").is_file());
        cleanup_stale_temp_dir(dir.path(), std::time::SystemTime::now());
        assert!(upd.exists(), "FAILED.shown.log dir should be retained under 12h");
        let future = std::time::SystemTime::now() + Duration::from_secs(13 * 3600);
        cleanup_stale_temp_dir(dir.path(), future);
        assert!(!upd.exists(), "FAILED.shown.log dir should be removed after 12h");
    }

    #[test]
    fn v200_zip_slip_version_etag_and_new_temp_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let bad_zip = dir.path().join("slip.zip");
        {
            use std::io::Write;
            let f = File::create(&bad_zip).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("../evil.exe", opts).unwrap();
            zw.write_all(b"MZ").unwrap();
            zw.finish().unwrap();
        }
        let dst = dir.path().join("out");
        assert!(extract_zip_safely(&bad_zip, &dst).is_err());

        let good_zip = dir.path().join("good.zip");
        {
            use std::io::Write;
            let f = File::create(&good_zip).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file(r"Hustfy\hustfy.exe", opts).unwrap();
            zw.write_all(b"MZ").unwrap();
            zw.finish().unwrap();
        }
        let extracted = extract_zip_safely(&good_zip, &dst).unwrap();
        assert!(extracted.join("hustfy.exe").is_file());

        assert_eq!(parse_version_bound_etag(Some("2026.05.01|\"abc\""), "2026.05.01"), Some("\"abc\""));
        assert_eq!(parse_version_bound_etag(Some("2026.05.01|\"abc\""), "2026.03.17"), None);
        assert_eq!(parse_version_bound_etag(Some("\"legacy\""), "2026.05.01"), None);

        for name in ["hustfy-clip-1.png", "hustfy-kb-1.webp", "hustfy-pdfpage-1.webp"] {
            fs::write(dir.path().join(name), b"x").unwrap();
        }
        let gifseq = dir.path().join("hustfy-gifseq-1");
        fs::create_dir_all(&gifseq).unwrap();
        let future = std::time::SystemTime::now() + Duration::from_secs(13 * 3600);
        cleanup_stale_temp_dir(dir.path(), future);
        assert!(!dir.path().join("hustfy-clip-1.png").exists());
        assert!(!dir.path().join("hustfy-kb-1.webp").exists());
        assert!(!dir.path().join("hustfy-pdfpage-1.webp").exists());
        assert!(!gifseq.exists());
    }
}
