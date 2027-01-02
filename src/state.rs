use crate::converter::ConverterJob;
use crate::downloader::{load_persisted_downloads, DownloadItem, DownloadRuntime};
use crate::events::EventTx;
use directories::{ProjectDirs, UserDirs};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Win32 Job Object with `KILL_ON_JOB_CLOSE` so spawned child process trees die immediately
/// when dropped (cancel, timeout, or app exit) instead of leaving orphan zombies.
#[cfg(windows)]
pub struct ScopedJob(isize);

#[cfg(windows)]
impl ScopedJob {
    pub fn new() -> Option<Self> {
        use std::ffi::c_void;

        #[repr(C)]
        struct IoCounters {
            read_op_count: u64,
            write_op_count: u64,
            other_op_count: u64,
            read_transfer_count: u64,
            write_transfer_count: u64,
            other_transfer_count: u64,
        }
        #[repr(C)]
        struct JobObjectBasicLimitInformation {
            per_process_user_time_limit: i64,
            per_job_user_time_limit: i64,
            limit_flags: u32,
            minimum_working_set_size: usize,
            maximum_working_set_size: usize,
            active_process_limit: u32,
            affinity: usize,
            priority_class: u32,
            scheduling_class: u32,
        }
        #[repr(C)]
        struct JobObjectExtendedLimitInformation {
            basic: JobObjectBasicLimitInformation,
            io_info: IoCounters,
            process_memory_limit: usize,
            job_memory_limit: usize,
            peak_process_memory_used: usize,
            peak_job_memory_used: usize,
        }

        const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
        const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

        #[link(name = "kernel32")]
        extern "system" {
            fn CreateJobObjectW(attrs: *const c_void, name: *const u16) -> *mut c_void;
            fn SetInformationJobObject(
                job: *mut c_void,
                info_class: i32,
                info: *const c_void,
                info_len: u32,
            ) -> i32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }

        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info: JobObjectExtendedLimitInformation = std::mem::zeroed();
            info.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                &info as *const _ as *const c_void,
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            );
            if ok == 0 {
                let _ = CloseHandle(job);
                return None;
            }
            Some(Self(job as isize))
        }
    }

    pub fn assign_handle(&self, raw_handle: isize) -> bool {
        use std::ffi::c_void;
        #[link(name = "kernel32")]
        extern "system" {
            fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        }
        unsafe { AssignProcessToJobObject(self.0 as *mut c_void, raw_handle as *mut c_void) != 0 }
    }
}

#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn is_windows_reserved_name(stem: &str) -> bool {
    let base = stem.split('.').next().unwrap_or(stem).trim_end();
    let upper = base.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

pub fn sanitize_windows_stem(raw: &str, fallback: &str) -> String {
    let mut s: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    s = s.trim_matches([' ', '.']).to_string();
    if s.is_empty() || s.chars().all(|c| c == '_') {
        s = fallback.to_string();
    }
    if is_windows_reserved_name(&s) {
        s = format!("_{}", s);
    }
    s
}

#[cfg(windows)]
impl Drop for ScopedJob {
    fn drop(&mut self) {
        if self.0 != 0 {
            #[link(name = "kernel32")]
            extern "system" {
                fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
            }
            unsafe {
                let _ = CloseHandle(self.0 as *mut std::ffi::c_void);
            }
        }
    }
}

#[cfg(not(windows))]
pub struct ScopedJob;

#[cfg(not(windows))]
impl ScopedJob {
    pub fn new() -> Option<Self> {
        None
    }
    pub fn assign_handle(&self, _raw_handle: isize) -> bool {
        false
    }
}

#[cfg(windows)]
static APP_JOB: OnceLock<Option<ScopedJob>> = OnceLock::new();

#[cfg(windows)]
pub fn assign_to_app_job(raw_handle: isize) {
    if let Some(job) = APP_JOB.get_or_init(ScopedJob::new) {
        if job.0 != 0 {
            let _ = job.assign_handle(raw_handle);
        }
    }
}

#[cfg(not(windows))]
pub fn assign_to_app_job(_raw_handle: isize) {}

/// Attaches a `std::process::Child` to both the app-wide job and an optional local scoped job.
pub fn attach_child_jobs(child: &std::process::Child, local: Option<&ScopedJob>) {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let h = child.as_raw_handle() as isize;
        assign_to_app_job(h);
        if let Some(j) = local {
            let _ = j.assign_handle(h);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (child, local);
    }
}

/// Attaches a `tokio::process::Child` to both the app-wide job and an optional local scoped job.
pub fn attach_tokio_child_jobs(child: &tokio::process::Child, local: Option<&ScopedJob>) {
    #[cfg(windows)]
    {
        if let Some(h) = child.raw_handle() {
            assign_to_app_job(h as isize);
            if let Some(j) = local {
                let _ = j.assign_handle(h as isize);
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (child, local);
    }
}

#[cfg(windows)]
pub fn primary_work_area() -> Option<(f32, f32)> {
    use std::ffi::c_void;
    #[repr(C)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    const SPI_GETWORKAREA: u32 = 0x0030;
    #[link(name = "user32")]
    extern "system" {
        fn SystemParametersInfoW(
            ui_action: u32,
            ui_param: u32,
            pv_param: *mut c_void,
            f_win_ini: u32,
        ) -> i32;
        fn GetDpiForSystem() -> u32;
    }
    unsafe {
        let mut r = Rect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut r as *mut _ as *mut c_void, 0) != 0 {
            let dpi = GetDpiForSystem();
            let scale = if dpi >= 96 { dpi as f32 / 96.0 } else { 1.0 };
            let w = ((r.right - r.left) as f32) / scale;
            let h = ((r.bottom - r.top) as f32) / scale;
            if w >= 640.0 && h >= 480.0 {
                return Some((w, h));
            }
        }
        None
    }
}

#[cfg(not(windows))]
pub fn primary_work_area() -> Option<(f32, f32)> {
    None
}

#[cfg(windows)]
pub fn system_prefers_dark() -> bool {
    use std::ffi::c_void;
    const HKEY_CURRENT_USER: isize = -2147483647; // 0x80000001
    const KEY_READ: u32 = 0x20019;
    const REG_DWORD: u32 = 4;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(
            hkey: *mut c_void,
            sub_key: *const u16,
            options: u32,
            sam_desired: u32,
            result: *mut *mut c_void,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: *mut c_void,
            value_name: *const u16,
            reserved: *mut u32,
            value_type: *mut u32,
            data: *mut u8,
            data_len: *mut u32,
        ) -> i32;
        fn RegCloseKey(hkey: *mut c_void) -> i32;
    }

    let sub_key: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0"
        .encode_utf16()
        .collect();
    let val_name: Vec<u16> = "AppsUseLightTheme\0".encode_utf16().collect();
    let mut hkey: *mut c_void = std::ptr::null_mut();
    unsafe {
        if RegOpenKeyExW(
            HKEY_CURRENT_USER as *mut c_void,
            sub_key.as_ptr(),
            0,
            KEY_READ,
            &mut hkey,
        ) != 0
        {
            return true;
        }
        let mut val_type: u32 = 0;
        let mut data: u32 = 0;
        let mut data_len: u32 = std::mem::size_of::<u32>() as u32;
        let rc = RegQueryValueExW(
            hkey,
            val_name.as_ptr(),
            std::ptr::null_mut(),
            &mut val_type,
            (&mut data as *mut u32).cast::<u8>(),
            &mut data_len,
        );
        let _ = RegCloseKey(hkey);
        if rc == 0 && val_type == REG_DWORD && data_len == 4 {
            data == 0
        } else {
            true
        }
    }
}

#[cfg(not(windows))]
pub fn system_prefers_dark() -> bool {
    true
}

pub fn resolve_is_dark(theme_mode: &str) -> bool {
    match theme_mode {
        "light" => false,
        "system" => system_prefers_dark(),
        _ => true,
    }
}

/// RAII guard tracking active `yt-dlp` subprocesses so the updater never swaps the exe mid-run.
pub struct YtDlpUseGuard(Arc<AtomicUsize>);

impl YtDlpUseGuard {
    pub fn enter(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(counter))
    }
}

impl Drop for YtDlpUseGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Acquires a mutex while recovering from poisoned state instead of cascading panics.
pub fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn sha256_file_hex(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("Failed to open file for SHA-256: {}", e))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("Failed to read file for SHA-256: {}", e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{:02x}", b);
    }
    Ok(hex)
}

pub fn verify_sha256_file(path: &Path, expected: &str) -> Result<(), String> {
    let want = expected
        .trim()
        .strip_prefix("sha256:")
        .or_else(|| expected.trim().strip_prefix("SHA256:"))
        .unwrap_or(expected.trim())
        .to_ascii_lowercase();
    if want.len() != 64 || !want.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid expected SHA-256 digest format".into());
    }
    let actual = sha256_file_hex(path)?;
    if actual != want {
        return Err(format!(
            "SHA-256 mismatch (expected {}…, got {}…)",
            &want[..12],
            &actual[..12]
        ));
    }
    Ok(())
}

/// Copies stream bytes up to `*remaining` with optional cooperative cancel, rejecting oversized archives.
pub fn copy_bounded_cancel<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    remaining: &mut u64,
    limit_label: &str,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<u64, String> {
    let mut buf = [0u8; 65536];
    let mut copied = 0u64;
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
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

/// Copies stream bytes up to `*remaining`, rejecting oversized archives (Zip/Gzip bombs).
pub fn copy_bounded<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    remaining: &mut u64,
    limit_label: &str,
) -> Result<u64, String> {
    copy_bounded_cancel(reader, writer, remaining, limit_label, None)
}

/// Reads a subprocess stderr stream while retaining only the last `max_bytes` bytes.
pub fn read_stderr_tail<R: Read>(mut reader: R, max_bytes: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > max_bytes.saturating_mul(2) {
                    let keep_from = buf.len() - max_bytes;
                    buf.drain(..keep_from);
                }
            }
        }
    }
    if buf.len() > max_bytes {
        let keep_from = buf.len() - max_bytes;
        buf.drain(..keep_from);
    }
    buf
}

/// Runs a subprocess with a wall-clock timeout, optional cooperative cancel flag,
/// Win32 Job Object tree cleanup, and concurrent stdout/stderr draining.
pub fn run_command_with_timeout_cancel(
    cmd: &mut std::process::Command,
    timeout: Duration,
    label: &str,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<std::process::Output, String> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err("Cancelled".into());
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let local_job = ScopedJob::new();
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to start {}: {}", label, e))?;
    attach_child_jobs(&child, local_job.as_ref());

    let out_reader = child.stdout.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf);
            buf
        })
    });
    let err_reader = child
        .stderr
        .take()
        .map(|s| std::thread::spawn(move || read_stderr_tail(s, 65_536)));

    let deadline = Instant::now() + timeout;
    let status = loop {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            let _ = child.kill();
            let _ = child.wait();
            drop(local_job);
            drop(out_reader);
            drop(err_reader);
            return Err("Cancelled".into());
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    drop(local_job);
                    drop(out_reader);
                    drop(err_reader);
                    return Err(format!("{} timed out after {}s", label, timeout.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                drop(local_job);
                return Err(format!("{} wait error: {}", label, e));
            }
        }
    };

    drop(local_job);
    let stdout = out_reader
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = err_reader
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// Runs a subprocess with a wall-clock timeout and concurrent stdout/stderr draining.
pub fn run_command_with_timeout(
    cmd: &mut std::process::Command,
    timeout: Duration,
    label: &str,
) -> Result<std::process::Output, String> {
    run_command_with_timeout_cancel(cmd, timeout, label, None)
}

fn find_in_path(exe_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(exe_name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn find_in_winget_packages(exe_name: &str, needle: &str, depth: u8) -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    let pkg_root = PathBuf::from(local).join("Microsoft").join("WinGet").join("Packages");
    if !pkg_root.is_dir() {
        return None;
    }
    for entry in fs::read_dir(&pkg_root).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.contains(needle) {
            if let Some(found) = walk_for_file(&entry.path(), exe_name, depth) {
                return Some(found);
            }
        }
    }
    None
}

fn walk_for_file(dir: &Path, exe_name: &str, depth: u8) -> Option<PathBuf> {
    if depth == 0 || !dir.is_dir() {
        return None;
    }
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let p = entry.path();
        if p.is_file() {
            if let Some(n) = p.file_name().and_then(|s| s.to_str()) {
                if n.eq_ignore_ascii_case(exe_name) {
                    return Some(p);
                }
            }
        } else if p.is_dir() {
            if let Some(found) = walk_for_file(&p, exe_name, depth - 1) {
                return Some(found);
            }
        }
    }
    None
}

pub fn find_binary_in_roots(name: &str, roots: &[PathBuf]) -> Option<PathBuf> {
    let lower = name.to_ascii_lowercase();
    for root in roots {
        let candidates: Vec<PathBuf> = match lower.as_str() {
            "ffmpeg" => vec![
                root.join("ffmpeg").join("ffmpeg.exe"),
                root.join("ffmpeg").join("bin").join("ffmpeg.exe"),
                root.join("ffmpeg.exe"),
            ],
            "ffprobe" => vec![
                root.join("ffmpeg").join("ffprobe.exe"),
                root.join("ffmpeg").join("bin").join("ffprobe.exe"),
                root.join("ffprobe.exe"),
            ],
            "yt-dlp" => vec![
                root.join("yt-dlp").join("yt-dlp.exe"),
                root.join("yt-dlp.exe"),
            ],
            "libreoffice" | "soffice" => vec![
                root.join("libreoffice").join("program").join("soffice.exe"),
                root.join("libreoffice")
                    .join("PFiles64")
                    .join("LibreOffice")
                    .join("program")
                    .join("soffice.exe"),
                root.join("LibreOfficePortable")
                    .join("App")
                    .join("libreoffice")
                    .join("program")
                    .join("soffice.exe"),
            ],
            "pdfium" => vec![
                root.join("pdfium").join("pdfium.dll"),
                root.join("pdfium.dll"),
            ],
            _ => Vec::new(),
        };
        if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
            return Some(found);
        }
        if matches!(lower.as_str(), "libreoffice" | "soffice") {
            if let Some(found) = walk_for_file(&root.join("libreoffice"), "soffice.exe", 5) {
                return Some(found);
            }
        }
    }
    None
}

pub fn find_binary(name: &str) -> Option<PathBuf> {
    let lower = name.to_ascii_lowercase();
    let data_dir = resolve_data_dir();
    let tool_roots = bundled_tool_search_dirs(Some(&data_dir));
    if let Some(local) = find_binary_in_roots(&lower, &tool_roots) {
        return Some(local);
    }

    let exe = if cfg!(windows) && !lower.ends_with(".exe") {
        format!("{}.exe", lower)
    } else {
        lower.clone()
    };

    if let Some(p) = find_in_path(&exe) {
        return Some(p);
    }

    let mut extra: Vec<PathBuf> = Vec::new();
    let local_app = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    if let Some(ref la) = local_app {
        extra.push(la.join("Microsoft").join("WinGet").join("Links").join(&exe));
    }

    match lower.as_str() {
        "ffmpeg" => {
            extra.push(PathBuf::from(r"C:\ffmpeg\bin\ffmpeg.exe"));
            if let Some(p) = extra.into_iter().find(|p| p.is_file()) {
                return Some(p);
            }
            return find_in_winget_packages("ffmpeg.exe", "ffmpeg", 5);
        }
        "ffprobe" => {
            if let Some(ff) = find_binary("ffmpeg") {
                if let Some(parent) = ff.parent() {
                    let sib = parent.join(&exe);
                    if sib.is_file() {
                        return Some(sib);
                    }
                }
            }
            extra.push(PathBuf::from(r"C:\ffmpeg\bin\ffprobe.exe"));
            if let Some(p) = extra.into_iter().find(|p| p.is_file()) {
                return Some(p);
            }
            return find_in_winget_packages("ffprobe.exe", "ffmpeg", 5);
        }
        "libreoffice" | "soffice" => {
            extra.push(PathBuf::from(r"C:\Program Files\LibreOffice\program\soffice.exe"));
            extra.push(PathBuf::from(
                r"C:\Program Files (x86)\LibreOffice\program\soffice.exe",
            ));
            if let Some(p) = find_in_path("soffice.exe") {
                return Some(p);
            }
            return extra.into_iter().find(|p| p.is_file());
        }
        "yt-dlp" => {
            if let Some(p) = extra.into_iter().find(|p| p.is_file()) {
                return Some(p);
            }
            return find_in_winget_packages("yt-dlp.exe", "yt-dlp", 4);
        }
        _ => {}
    }

    extra.into_iter().find(|p| p.is_file())
}

pub fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
}

pub fn is_dev_target_dir(dir: &Path) -> bool {
    let comps: Vec<String> = dir
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect();
    comps.windows(2).any(|w| {
        w[0] == "target" && matches!(w[1].as_str(), "debug" | "release")
    })
}

pub fn dir_is_writable(dir: &Path) -> bool {
    static PROBE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(".hustfy-write-probe-{}-{}", std::process::id(), seq));
    let ok = File::create(&probe).is_ok();
    let _ = fs::remove_file(&probe);
    ok
}

pub fn resolve_data_dir() -> PathBuf {
    static CACHED_DATA_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    CACHED_DATA_DIR
        .get_or_init(|| {
            if let Some(dir) = exe_dir() {
                if !is_dev_target_dir(&dir)
                    && (dir.join("data").is_dir() || dir.join("hustfy.portable").is_file())
                {
                    let cand = dir.join("data");
                    if dir_is_writable(&cand) {
                        return cand;
                    }
                }
            }
            ProjectDirs::from("com", "hustfy", "desktop")
                .map(|p| p.data_dir().to_path_buf())
                .unwrap_or_else(|| PathBuf::from(".hustfy-data"))
        })
        .clone()
}

fn writable_exe_tools_dir() -> Option<PathBuf> {
    static CACHED_EXE_TOOLS: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    CACHED_EXE_TOOLS
        .get_or_init(|| {
            let dir = exe_dir()?;
            if is_dev_target_dir(&dir) {
                return None;
            }
            let cand = dir.join("tools");
            dir_is_writable(&cand).then_some(cand)
        })
        .clone()
}

pub fn resolve_tools_dir(app_data_dir: &Path) -> PathBuf {
    if let Some(cand) = writable_exe_tools_dir() {
        return cand;
    }
    app_data_dir.join("tools")
}

pub fn bundled_tool_search_dirs(app_data_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let exe_tools_writable = writable_exe_tools_dir();
    if let Some(ref w) = exe_tools_writable {
        dirs.push(w.clone());
    }
    // Prefer writable app_data_dir\tools ahead of read-only exe_dir\tools so updates aren't shadowed.
    if let Some(data) = app_data_dir {
        let cand = data.join("tools");
        if !dirs.contains(&cand) {
            dirs.push(cand);
        }
    }
    if exe_tools_writable.is_none() {
        if let Some(dir) = exe_dir() {
            if !is_dev_target_dir(&dir) {
                let cand = dir.join("tools");
                if !dirs.contains(&cand) {
                    dirs.push(cand);
                }
            }
        }
    }
    dirs
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default = "AppConfig::default_theme")]
    pub theme: String, // "system" | "dark" | "light"
    #[serde(default = "AppConfig::default_language")]
    pub language: String, // "en" | "vi"
    #[serde(default = "AppConfig::default_download_dir")]
    pub download_dir: String,
    #[serde(default = "AppConfig::default_last_route")]
    pub last_route: String,
    #[serde(default)]
    pub dl_threads: u8, // 0 = Auto, 8, 16, 32
    #[serde(default = "AppConfig::default_window_width")]
    pub window_width: f32,
    #[serde(default = "AppConfig::default_window_height")]
    pub window_height: f32,
    #[serde(default)]
    pub window_maximized: bool,
    #[serde(default)]
    pub update_etag: Option<String>,
    #[serde(default)]
    pub ytdlp_etag: Option<String>,
    #[serde(default)]
    pub last_update_check_epoch: u64,
    #[serde(default)]
    pub cookies_file: Option<String>,
    #[serde(default = "AppConfig::default_true")]
    pub startup_initialized: bool,
    #[serde(default = "AppConfig::default_true")]
    pub close_to_tray: bool,
    #[serde(default)]
    pub dl_speed_limit_kbs: u32, // 0 = Unlimited, 1024, 5120, 10240, 25600
    #[serde(default = "AppConfig::default_dl_max_concurrent")]
    pub dl_max_concurrent: u8,
    #[serde(default = "AppConfig::default_conv_max_concurrent")]
    pub conv_max_concurrent: u8,
    #[serde(default = "AppConfig::default_true")]
    pub dl_embed_metadata: bool,
    #[serde(default)]
    pub dl_embed_subs: bool,
    #[serde(default)]
    pub dl_last_media_format: Option<String>,
    #[serde(default)]
    pub dl_last_media_quality: Option<String>,
    #[serde(default = "AppConfig::default_conv_preset")]
    pub conv_preset: String, // "lossless" | "balanced" | "small"
    #[serde(default = "AppConfig::default_true")]
    pub conv_hw_accel: bool,
}

impl AppConfig {
    pub fn default_true() -> bool {
        true
    }

    pub fn default_dl_max_concurrent() -> u8 {
        3
    }

    pub fn default_conv_max_concurrent() -> u8 {
        2
    }

    pub fn default_conv_preset() -> String {
        "lossless".into()
    }

    pub fn default_theme() -> String {
        "system".into()
    }

    pub fn default_language() -> String {
        "en".into()
    }

    pub fn default_last_route() -> String {
        "downloads".into()
    }

    pub fn default_window_width() -> f32 {
        1040.0
    }

    pub fn default_window_height() -> f32 {
        680.0
    }

    pub fn default_download_dir() -> String {
        if let Some(user_dirs) = UserDirs::new() {
            if let Some(dl) = user_dirs.download_dir() {
                return dl.to_string_lossy().to_string();
            }
            return user_dirs
                .home_dir()
                .join("Downloads")
                .to_string_lossy()
                .to_string();
        }
        "Downloads".into()
    }

    pub fn normalize(mut self) -> Self {
        if !matches!(self.theme.as_str(), "system" | "dark" | "light") {
            self.theme = Self::default_theme();
        }
        if !matches!(self.language.as_str(), "en" | "vi") {
            self.language = Self::default_language();
        }
        self.last_route = match self.last_route.as_str() {
            "downloads" | "converter" | "image" | "video" => self.last_route,
            _ => Self::default_last_route(),
        };
        if self.download_dir.trim().is_empty() {
            self.download_dir = Self::default_download_dir();
        }
        self.dl_threads = match self.dl_threads {
            0 | 8 | 16 | 32 => self.dl_threads,
            _ => 0,
        };
        self.window_width = if self.window_width.is_finite() {
            self.window_width.clamp(820.0, 3840.0)
        } else {
            Self::default_window_width()
        };
        self.window_height = if self.window_height.is_finite() {
            self.window_height.clamp(520.0, 2160.0)
        } else {
            Self::default_window_height()
        };
        self.cookies_file = self
            .cookies_file
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self.dl_speed_limit_kbs = match self.dl_speed_limit_kbs {
            0 | 1024 | 5120 | 10240 | 25600 => self.dl_speed_limit_kbs,
            _ => 0,
        };
        self.dl_max_concurrent = self.dl_max_concurrent.clamp(1, 6);
        self.conv_max_concurrent = self.conv_max_concurrent.clamp(1, 4);
        self.conv_preset = match self.conv_preset.as_str() {
            "lossless" | "balanced" | "small" => self.conv_preset,
            _ => Self::default_conv_preset(),
        };
        self.dl_last_media_format = self
            .dl_last_media_format
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self.dl_last_media_quality = self
            .dl_last_media_quality
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            theme: Self::default_theme(),
            language: Self::default_language(),
            download_dir: Self::default_download_dir(),
            last_route: Self::default_last_route(),
            dl_threads: 0,
            window_width: Self::default_window_width(),
            window_height: Self::default_window_height(),
            window_maximized: false,
            update_etag: None,
            ytdlp_etag: None,
            last_update_check_epoch: 0,
            cookies_file: None,
            startup_initialized: false,
            close_to_tray: true,
            dl_speed_limit_kbs: 0,
            dl_max_concurrent: Self::default_dl_max_concurrent(),
            conv_max_concurrent: Self::default_conv_max_concurrent(),
            dl_embed_metadata: true,
            dl_embed_subs: false,
            dl_last_media_format: None,
            dl_last_media_quality: None,
            conv_preset: Self::default_conv_preset(),
            conv_hw_accel: true,
        }
    }
}

pub type DlCancelMap = Arc<Mutex<HashMap<String, (u64, watch::Sender<bool>)>>>;

pub struct AppCore {
    pub config: Mutex<AppConfig>,
    pub http_client: reqwest::Client,
    /// Dedicated HTTP client with auto-gzip disabled so `Range`, `Content-Length`, and `.gz` stay exact.
    pub download_client: reqwest::Client,
    /// Dedicated HTTP/1.1 client so every multipart range worker gets its own TCP socket (IDM-style).
    pub download_client_h1: reqwest::Client,
    pub downloads: Arc<Mutex<Vec<DownloadItem>>>,
    pub dl_cancels: DlCancelMap,
    pub dl_runtime: Arc<Mutex<HashMap<String, DownloadRuntime>>>,
    pub ytdlp_in_use: Arc<AtomicUsize>,
    pub persist_lock: Arc<Mutex<()>>,
    pub converter_jobs: Arc<Mutex<Vec<ConverterJob>>>,
    pub conv_cancels: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    pub app_data_dir: PathBuf,
    pub events: EventTx,
}

pub fn replace_file_atomic(tmp: &Path, dst: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(src: *const u16, dst: *const u16, flags: u32) -> i32;
        }
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        let src_w: Vec<u16> = tmp.as_os_str().encode_wide().chain(Some(0)).collect();
        let dst_w: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
        let backoffs_ms = [40u64, 80, 140, 220, 350];
        let mut last_err = None;
        for attempt in 0..=backoffs_ms.len() {
            let ok = unsafe {
                MoveFileExW(
                    src_w.as_ptr(),
                    dst_w.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            };
            if ok != 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            let transient = matches!(err.raw_os_error(), Some(5 | 32));
            last_err = Some(err);
            if !transient || attempt == backoffs_ms.len() {
                break;
            }
            std::thread::sleep(Duration::from_millis(backoffs_ms[attempt]));
        }
        let _ = fs::remove_file(tmp);
        Err(format!(
            "Atomic replace failed: {}",
            last_err.map(|e| e.to_string()).unwrap_or_else(|| "unknown error".into())
        ))
    }
    #[cfg(not(windows))]
    {
        if let Err(e) = fs::rename(tmp, dst) {
            let _ = fs::remove_file(tmp);
            return Err(e.to_string());
        }
        Ok(())
    }
}

pub fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = PathBuf::from(format!(
        "{}.{}.{}.tmp",
        path.display(),
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    {
        let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
        if let Err(e) = f.write_all(bytes).and_then(|_| f.sync_all()) {
            let _ = fs::remove_file(&tmp);
            return Err(e.to_string());
        }
    }
    replace_file_atomic(&tmp, path)
}

impl AppCore {
    pub fn load(events: EventTx) -> Self {
        let app_data_dir = resolve_data_dir();

        let _ = fs::create_dir_all(&app_data_dir);
        let config_path = app_data_dir.join("config.json");
        let mut config = fs::read_to_string(&config_path)
            .ok()
            .and_then(|s| serde_json::from_str::<AppConfig>(&s).ok())
            .map(AppConfig::normalize)
            .unwrap_or_default();

        let _ = fs::create_dir_all(&config.download_dir);
        let managed_cookies = app_data_dir.join("session_cookies.txt");
        let mut config_changed = false;
        match config.cookies_file.as_deref() {
            Some(p) if Path::new(p).is_file() => {}
            Some(_) => {
                if managed_cookies.is_file()
                    && crate::downloader::validate_cookies_file(&managed_cookies).is_ok()
                {
                    config.cookies_file = Some(managed_cookies.to_string_lossy().to_string());
                } else {
                    config.cookies_file = None;
                }
                config_changed = true;
            }
            None => {
                if managed_cookies.is_file()
                    && crate::downloader::validate_cookies_file(&managed_cookies).is_ok()
                {
                    config.cookies_file = Some(managed_cookies.to_string_lossy().to_string());
                    config_changed = true;
                }
            }
        }
        if config_changed {
            if let Ok(json) = serde_json::to_string_pretty(&config) {
                let _ = write_file_atomic(&config_path, json.as_bytes());
            }
        }
        crate::downloader::set_active_cookies_path(
            config.cookies_file.as_deref().map(PathBuf::from),
        );

        let http_client = reqwest::Client::builder()
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
            .tcp_nodelay(true)
            .pool_max_idle_per_host(32)
            .pool_idle_timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        let download_client = reqwest::Client::builder()
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
            .no_gzip()
            .tcp_nodelay(true)
            .pool_max_idle_per_host(32)
            .pool_idle_timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        let download_client_h1 = reqwest::Client::builder()
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
            .http1_only()
            .no_gzip()
            .tcp_nodelay(true)
            .tcp_keepalive(Duration::from_secs(15))
            .pool_max_idle_per_host(64)
            .pool_idle_timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(12))
            .read_timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        let (items, runtimes) = load_persisted_downloads(&app_data_dir);

        Self {
            config: Mutex::new(config),
            http_client,
            download_client,
            download_client_h1,
            downloads: Arc::new(Mutex::new(items)),
            dl_cancels: Arc::new(Mutex::new(HashMap::new())),
            dl_runtime: Arc::new(Mutex::new(runtimes)),
            ytdlp_in_use: Arc::new(AtomicUsize::new(0)),
            persist_lock: Arc::new(Mutex::new(())),
            converter_jobs: Arc::new(Mutex::new(Vec::new())),
            conv_cancels: Arc::new(Mutex::new(HashMap::new())),
            app_data_dir,
            events,
        }
    }

    pub fn save_config(&self, cfg: &AppConfig) -> Result<(), String> {
        let path = self.app_data_dir.join("config.json");
        let json = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
        write_file_atomic(&path, json.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_legacy_config_with_social_fields_cleanly() {
        let legacy = r#"{
            "theme": "light",
            "download_dir": "D:\\Downloads",
            "last_route": "social",
            "preferred_browser": "Brave",
            "social_apps": [{"id": "fb", "name": "Facebook", "url": "https://www.facebook.com", "builtin": true}]
        }"#;
        let parsed: AppConfig = serde_json::from_str(legacy).unwrap();
        let cfg = parsed.normalize();
        assert_eq!(cfg.theme, "light");
        assert_eq!(cfg.download_dir, r"D:\Downloads");
        assert_eq!(cfg.last_route, "downloads");
        assert_eq!(cfg.dl_threads, 0);
    }

    #[test]
    fn normalizes_routes_and_threads() {
        let cfg = AppConfig {
            theme: "invalid".into(),
            last_route: "library".into(),
            download_dir: "  ".into(),
            dl_threads: 12,
            window_width: f32::NAN,
            window_height: 99999.0,
            ..Default::default()
        }
        .normalize();
        assert_eq!(cfg.theme, "system");
        assert_eq!(cfg.last_route, "downloads");
        assert!(!cfg.download_dir.trim().is_empty());
        assert_eq!(cfg.dl_threads, 0);
        assert_eq!(cfg.window_width, 1040.0);
        assert_eq!(cfg.window_height, 2160.0);

        let cfg2 = AppConfig {
            last_route: "converter".into(),
            dl_threads: 16,
            window_width: 100.0,
            window_height: 100.0,
            ..Default::default()
        }
        .normalize();
        assert_eq!(cfg2.last_route, "converter");
        assert_eq!(cfg2.dl_threads, 16);
        assert_eq!(cfg2.window_width, 820.0);
        assert_eq!(cfg2.window_height, 520.0);
    }

    #[test]
    fn loads_v101_config_with_default_window_size() {
        let v101 = r#"{"theme":"dark","download_dir":"C:\\DL","last_route":"downloads","dl_threads":8}"#;
        let parsed: AppConfig = serde_json::from_str(v101).unwrap();
        let cfg = parsed.normalize();
        assert_eq!(cfg.window_width, 1040.0);
        assert_eq!(cfg.window_height, 680.0);
    }

    #[test]
    fn verifies_sha256_bounded_copy_and_command_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let sample = dir.path().join("hello.txt");
        fs::write(&sample, b"hello").unwrap();
        // Known SHA-256 of "hello".
        let expected = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert_eq!(sha256_file_hex(&sample).unwrap(), expected);
        assert!(verify_sha256_file(&sample, expected).is_ok());
        assert!(verify_sha256_file(&sample, &format!("sha256:{}", expected.to_ascii_uppercase())).is_ok());
        assert!(verify_sha256_file(&sample, &"0".repeat(64)).is_err());

        let mut rem = 5u64;
        let mut out = Vec::new();
        assert_eq!(copy_bounded(&mut io::Cursor::new(b"abc"), &mut out, &mut rem, "5 B").unwrap(), 3);
        assert_eq!(rem, 2);
        assert!(copy_bounded(&mut io::Cursor::new(b"xyz"), &mut out, &mut rem, "5 B").is_err());

        if cfg!(windows) {
            let mut ok_cmd = std::process::Command::new("cmd.exe");
            ok_cmd.args(["/C", "echo ok"]);
            let res = run_command_with_timeout(&mut ok_cmd, Duration::from_secs(5), "echo").unwrap();
            assert!(res.status.success());
            assert!(String::from_utf8_lossy(&res.stdout).contains("ok"));

            let mut slow_cmd = std::process::Command::new("powershell.exe");
            slow_cmd.args(["-NoProfile", "-NonInteractive", "-Command", "Start-Sleep -Seconds 10"]);
            let err = run_command_with_timeout(&mut slow_cmd, Duration::from_millis(500), "sleep").unwrap_err();
            assert!(err.contains("timed out"), "unexpected err: {}", err);
        }

        let target = dir.path().join("atomic.json");
        write_file_atomic(&target, b"{\"v\":1}").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "{\"v\":1}");
        write_file_atomic(&target, b"{\"v\":2}").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "{\"v\":2}");
        assert!(!PathBuf::from(format!("{}.tmp", target.display())).exists());
    }

    #[test]
    fn v200_sanitize_stem_tool_roots_and_config_defaults() {
        assert_eq!(sanitize_windows_stem("NUL", "out"), "_NUL");
        assert_eq!(sanitize_windows_stem("con.txt", "out"), "_con.txt");
        assert_eq!(sanitize_windows_stem("a:b*?c.. ", "out"), "a_b__c");
        assert_eq!(sanitize_windows_stem("...\x07 ", "fallback"), "fallback");

        assert!(is_dev_target_dir(Path::new(r"D:\repo\target\debug")));
        assert!(is_dev_target_dir(Path::new(r"D:\repo\target\release")));
        assert!(!is_dev_target_dir(Path::new(r"C:\Program Files\Hustfy")));

        let root_a = tempfile::tempdir().unwrap();
        let root_b = tempfile::tempdir().unwrap();
        let ff_a = root_a.path().join("ffmpeg").join("ffmpeg.exe");
        let ff_b = root_b.path().join("ffmpeg").join("ffmpeg.exe");
        fs::create_dir_all(ff_a.parent().unwrap()).unwrap();
        fs::create_dir_all(ff_b.parent().unwrap()).unwrap();
        fs::write(&ff_a, b"A").unwrap();
        fs::write(&ff_b, b"B").unwrap();
        assert_eq!(
            find_binary_in_roots("ffmpeg", &[root_a.path().to_path_buf(), root_b.path().to_path_buf()]),
            Some(ff_a)
        );
        let search = bundled_tool_search_dirs(Some(root_a.path()));
        assert!(search.contains(&root_a.path().join("tools")));

        let cfg = AppConfig {
            dl_speed_limit_kbs: 999,
            dl_max_concurrent: 99,
            conv_max_concurrent: 0,
            conv_preset: "ultra".into(),
            ..Default::default()
        }
        .normalize();
        assert!(!cfg.close_to_tray || cfg.close_to_tray);
        assert!(!cfg.startup_initialized);
        let def_dl = AppConfig::default_download_dir().to_ascii_lowercase();
        assert!(!def_dl.ends_with("\\hustfy") && !def_dl.ends_with("/hustfy"));
        assert!(cfg.close_to_tray);
        assert_eq!(cfg.dl_speed_limit_kbs, 0);
        assert_eq!(cfg.dl_max_concurrent, 6);
        assert_eq!(cfg.conv_max_concurrent, 1);
        assert_eq!(cfg.conv_preset, "lossless");
        assert!(cfg.dl_embed_metadata);
        assert!(!cfg.dl_embed_subs);
        assert!(cfg.conv_hw_accel);
        assert_eq!(cfg.language, "en");

        let sys_cfg = AppConfig {
            theme: "system".into(),
            language: "vi".into(),
            ..Default::default()
        }
        .normalize();
        assert_eq!(sys_cfg.theme, "system");
        assert_eq!(sys_cfg.language, "vi");

        let bad_cfg = AppConfig {
            theme: "neon".into(),
            language: "jp".into(),
            ..Default::default()
        }
        .normalize();
        assert_eq!(bad_cfg.theme, "system");
        assert_eq!(bad_cfg.language, "en");
    }
}
