use crate::events::{CoreEvent, EventTx};
use crate::state::{find_binary, is_windows_reserved_name, AppCore};
#[cfg(windows)]
use crate::state::CREATE_NO_WINDOW;
use futures_util::StreamExt;
use reqwest::header::{
    ACCEPT_ENCODING, ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_TYPE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE, REFERER, USER_AGENT,
};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;
use url::Url;
use uuid::Uuid;

const MIN_MULTIPART_BYTES: u64 = 1_048_576; // 1 MB

static CANCEL_GEN: AtomicU64 = AtomicU64::new(1);
static DL_ACTIVE_WORKERS: AtomicUsize = AtomicUsize::new(0);
static DL_SPEED_LIMIT_KBS: AtomicU64 = AtomicU64::new(0);
static DL_TOKEN_BUCKET: OnceLock<Mutex<(f64, Instant)>> = OnceLock::new();
static SHUTDOWN_AUTO_RESUME_IDS: OnceLock<Mutex<HashMap<PathBuf, Vec<String>>>> = OnceLock::new();
static PENDING_AUTO_RESUME_IDS: OnceLock<Mutex<HashMap<PathBuf, Vec<String>>>> = OnceLock::new();

pub fn set_dl_speed_limit_kbs(kbs: u32) {
    let prev = DL_SPEED_LIMIT_KBS.swap(kbs as u64, Ordering::AcqRel);
    if prev != kbs as u64 {
        if let Some(bucket) = DL_TOKEN_BUCKET.get() {
            let mut guard = crate::state::lock_unpoison(bucket);
            let burst = if kbs == 0 {
                0.0
            } else {
                ((kbs as f64) * 1024.0).max(65_536.0)
            };
            *guard = (burst, Instant::now());
        }
    }
}

fn max_concurrent_downloads(core: &AppCore) -> usize {
    let n = crate::state::lock_unpoison(&core.config).dl_max_concurrent;
    (n as usize).clamp(1, 6)
}

async fn throttle_http_bytes(bytes: usize) {
    let limit_kbs = DL_SPEED_LIMIT_KBS.load(Ordering::Acquire);
    if limit_kbs == 0 || bytes == 0 {
        return;
    }
    let rate_bps = (limit_kbs as f64) * 1024.0;
    let sleep_dur = {
        let bucket = DL_TOKEN_BUCKET.get_or_init(|| Mutex::new((rate_bps, Instant::now())));
        let mut guard = crate::state::lock_unpoison(bucket);
        let now = Instant::now();
        let elapsed = now.duration_since(guard.1).as_secs_f64();
        guard.1 = now;
        let max_burst = rate_bps.max(65_536.0);
        guard.0 = (guard.0 + elapsed * rate_bps).min(max_burst) - (bytes as f64);
        if guard.0 < 0.0 {
            let wait_secs = -guard.0 / rate_bps;
            Duration::from_secs_f64(wait_secs)
        } else {
            Duration::ZERO
        }
    };
    if !sleep_dur.is_zero() {
        tokio::time::sleep(sleep_dur).await;
    }
}

#[cfg(windows)]
fn send_wm_close_to_pid(pid: u32) {
    use std::ffi::c_void;
    type EnumProc = unsafe extern "system" fn(isize, isize) -> i32;
    const WM_CLOSE: u32 = 0x0010;
    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(cb: EnumProc, lparam: isize) -> i32;
        fn GetWindowThreadProcessId(hwnd: isize, lpdw_process_id: *mut u32) -> u32;
        fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
    }
    unsafe extern "system" fn enum_cb(hwnd: isize, target_pid: isize) -> i32 {
        let mut wpid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut wpid);
        if wpid == target_pid as u32 {
            let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
        let _ = std::ptr::null::<c_void>();
        1
    }
    unsafe {
        let _ = EnumWindows(enum_cb, pid as isize);
    }
}

struct ActiveDlGuard;

impl ActiveDlGuard {
    fn enter() -> Self {
        DL_ACTIVE_WORKERS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for ActiveDlGuard {
    fn drop(&mut self) {
        DL_ACTIVE_WORKERS.fetch_sub(1, Ordering::AcqRel);
    }
}

pub fn active_worker_count() -> usize {
    DL_ACTIVE_WORKERS.load(Ordering::Acquire)
}

fn merge_shutdown_auto_resume_ids(app_data_dir: &Path, ids: Vec<String>) {
    if ids.is_empty() {
        return;
    }
    let mut map = crate::state::lock_unpoison(
        SHUTDOWN_AUTO_RESUME_IDS.get_or_init(|| Mutex::new(HashMap::new())),
    );
    let entry = map.entry(app_data_dir.to_path_buf()).or_default();
    for id in ids {
        if !entry.iter().any(|existing| existing == &id) {
            entry.push(id);
        }
    }
}

fn set_shutdown_auto_resume_ids(app_data_dir: &Path, ids: Vec<String>) {
    let mut map = crate::state::lock_unpoison(
        SHUTDOWN_AUTO_RESUME_IDS.get_or_init(|| Mutex::new(HashMap::new())),
    );
    if ids.is_empty() {
        map.remove(app_data_dir);
    } else {
        map.insert(app_data_dir.to_path_buf(), ids);
    }
}

fn remove_shutdown_auto_resume_id(app_data_dir: &Path, id: &str) {
    if let Some(m) = SHUTDOWN_AUTO_RESUME_IDS.get() {
        let mut map = crate::state::lock_unpoison(m);
        if let Some(list) = map.get_mut(app_data_dir) {
            list.retain(|x| x != id);
            if list.is_empty() {
                map.remove(app_data_dir);
            }
        }
    }
}

fn get_shutdown_auto_resume_ids(app_data_dir: &Path) -> Vec<String> {
    SHUTDOWN_AUTO_RESUME_IDS
        .get()
        .and_then(|m| crate::state::lock_unpoison(m).get(app_data_dir).cloned())
        .unwrap_or_default()
}

pub fn take_pending_auto_resume_ids(app_data_dir: &Path) -> Vec<String> {
    PENDING_AUTO_RESUME_IDS
        .get()
        .and_then(|m| crate::state::lock_unpoison(m).remove(app_data_dir))
        .unwrap_or_default()
}

struct WorkerWaitGuard {
    active: Arc<AtomicUsize>,
    waiting: Arc<AtomicUsize>,
    is_waiting: bool,
}

impl WorkerWaitGuard {
    fn adopted(active: Arc<AtomicUsize>, waiting: Arc<AtomicUsize>) -> Self {
        Self {
            active,
            waiting,
            is_waiting: false,
        }
    }

    fn set_waiting(&mut self, wait: bool) {
        if self.is_waiting == wait {
            return;
        }
        self.is_waiting = wait;
        if wait {
            self.waiting.fetch_add(1, Ordering::AcqRel);
        } else {
            self.waiting.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl Drop for WorkerWaitGuard {
    fn drop(&mut self) {
        if self.is_waiting {
            self.waiting.fetch_sub(1, Ordering::AcqRel);
        }
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

const MAX_NETWORK_WAIT_SECS: u64 = 600;

fn strip_url_suffix(lower: &str) -> &str {
    match lower.rfind(" for url (") {
        Some(idx) => &lower[..idx],
        None => lower,
    }
}

fn error_chain_lower(err: &(dyn std::error::Error + 'static)) -> String {
    let first = err.to_string().to_ascii_lowercase();
    let mut out = strip_url_suffix(&first).to_string();
    let mut cur = err.source();
    while let Some(src) = cur {
        let seg = src.to_string().to_ascii_lowercase();
        out.push_str(" | ");
        out.push_str(strip_url_suffix(&seg));
        cur = src.source();
    }
    out
}

fn is_permanent_tls_or_url_message(lower: &str) -> bool {
    lower.contains("certificate")
        || lower.contains("unknown issuer")
        || lower.contains("unknownca")
        || lower.contains("invalid peer")
        || lower.contains("not valid for name")
        || lower.contains("self signed")
        || lower.contains("invalid url")
        || lower.contains("builder error")
        || lower.contains("bad header")
        || lower.contains("invalid header")
        || lower.contains("unsupported scheme")
        || lower.contains("invalid dns name")
}

fn is_transient_network_message(msg: &str) -> bool {
    let raw = msg.to_ascii_lowercase();
    let l = strip_url_suffix(&raw);
    if is_permanent_tls_or_url_message(l) {
        return false;
    }
    l.contains("connection stalled")
        || l.contains("timed out")
        || l.contains("timeout")
        || l.contains("connection reset")
        || l.contains("connection aborted")
        || l.contains("broken pipe")
        || l.contains("network is unreachable")
        || l.contains("host unreachable")
        || l.contains("failed to lookup address")
        || l.contains("dns")
        || l.contains("error reading a body")
        || l.contains("request or response body error")
        || l.contains("end of file before message length")
        || l.contains("incomplete message")
        || l.contains("incompletebody")
        || l.contains("connection closed before message completed")
        || l.contains("unexpected end of file")
        || l.contains("unexpected eof")
        || l.contains("unexpectedeof")
        || l.contains("closed prematurely")
        || l.contains("incomplete range response")
        || l.contains("connection refused")
        || l.contains("no such host")
        || l.contains("10051")
        || l.contains("10053")
        || l.contains("10054")
        || l.contains("10060")
        || l.contains("10065")
        || l.contains("11001")
        || l.contains("11002")
}

fn is_transient_network_error(err: &reqwest::Error) -> bool {
    let chain = error_chain_lower(err);
    if is_permanent_tls_or_url_message(&chain) {
        return false;
    }
    err.is_connect() || err.is_timeout() || err.is_body() || is_transient_network_message(&chain)
}

fn network_backoff(wait_attempt: u32) -> Duration {
    let exp = wait_attempt.saturating_sub(1).min(4);
    Duration::from_secs((1u64 << exp).min(15))
}

static DL_WORKER_LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    OnceLock::new();

fn get_dl_worker_lock(id: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut map = crate::state::lock_unpoison(DL_WORKER_LOCKS.get_or_init(|| Mutex::new(HashMap::new())));
    Arc::clone(
        map.entry(id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

fn take_dl_worker_lock(id: &str) -> Option<Arc<tokio::sync::Mutex<()>>> {
    DL_WORKER_LOCKS
        .get()
        .and_then(|m| crate::state::lock_unpoison(m).remove(id))
}

struct WorkerLockGuard {
    id: String,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for WorkerLockGuard {
    fn drop(&mut self) {
        drop(self.guard.take());
        if let Some(m) = DL_WORKER_LOCKS.get() {
            let mut map = crate::state::lock_unpoison(m);
            if map.get(&self.id).is_some_and(|a| Arc::strong_count(a) == 1) {
                map.remove(&self.id);
            }
        }
    }
}

type CancelMap = HashMap<String, (u64, watch::Sender<bool>)>;

fn insert_cancel_entry(cancels: &Mutex<CancelMap>, id: String) -> (u64, watch::Receiver<bool>) {
    let gen = CANCEL_GEN.fetch_add(1, Ordering::AcqRel);
    let (tx, rx) = watch::channel(false);
    let mut guard = crate::state::lock_unpoison(cancels);
    if let Some((_, old_tx)) = guard.insert(id, (gen, tx)) {
        let _ = old_tx.send(true);
    }
    (gen, rx)
}

fn remove_cancel_if_gen(cancels: &Mutex<CancelMap>, id: &str, gen: u64) -> bool {
    let mut guard = crate::state::lock_unpoison(cancels);
    if guard.get(id).is_some_and(|(g, _)| *g == gen) {
        guard.remove(id);
        true
    } else {
        false
    }
}

fn is_download_present(downloads: &Mutex<Vec<DownloadItem>>, id: &str) -> bool {
    crate::state::lock_unpoison(downloads)
        .iter()
        .any(|d| d.id == id)
}
const MIN_CHUNK_BYTES: u64 = 262_144; // 256 KB
const MIN_STEAL_BYTES: u64 = 2 * 1024 * 1024; // 2 MB
const WRITE_CHUNK_BYTES: usize = 65_536; // 64 KB
const FILE_BUFFER_BYTES: usize = 512 * 1024; // 512 KB
const MAX_RETRIES: u32 = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadItem {
    pub id: String,
    pub title: String,
    pub url: String,
    pub engine: String,
    pub format: String,
    pub status: String, // "queued" | "active" | "paused" | "done" | "error"
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub progress: f64,
    pub speed_bps: f64,
    pub file_path: String,
    pub error: Option<String>,
    #[serde(default)]
    pub playlist: bool,
    #[serde(default)]
    pub threads: u8, // 0 = Auto, 8, 16, 32
    #[serde(skip)]
    pub stage: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkState {
    pub start: u64,
    pub end: u64,
    pub current: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadRuntime {
    pub part_path: PathBuf,
    pub chunks: Option<Vec<ChunkState>>,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
    #[serde(default)]
    pub gallery_done: Vec<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PersistedDownloads {
    #[serde(default)]
    items: Vec<DownloadItem>,
    #[serde(default)]
    runtimes: HashMap<String, DownloadRuntime>,
    #[serde(default)]
    auto_resume_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DlToolStatus {
    pub name: String,
    pub ready: bool,
    pub installable: bool,
}

#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub final_url: String,
    pub status: u16,
    pub content_type: String,
    pub content_disposition: Option<String>,
    pub total_bytes: u64,
    pub accept_ranges: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

struct AtomicSlot {
    start: u64,
    end: AtomicU64,
    current: AtomicU64,
    active: AtomicBool,
    retired: AtomicBool,
}

impl AtomicSlot {
    fn from_chunk(c: &ChunkState) -> Self {
        Self {
            start: c.start,
            end: AtomicU64::new(c.end),
            current: AtomicU64::new(c.current),
            active: AtomicBool::new(c.current <= c.end),
            retired: AtomicBool::new(false),
        }
    }

    fn snapshot(&self) -> Option<ChunkState> {
        if self.retired.load(Ordering::Acquire) {
            return None;
        }
        Some(ChunkState {
            start: self.start,
            end: self.end.load(Ordering::Acquire),
            current: self.current.load(Ordering::Acquire),
        })
    }
}

pub fn load_persisted_downloads(
    app_data_dir: &Path,
) -> (Vec<DownloadItem>, HashMap<String, DownloadRuntime>) {
    set_shutdown_auto_resume_ids(app_data_dir, Vec::new());
    let path = app_data_dir.join("downloads.json");
    let Ok(raw) = fs::read_to_string(&path) else {
        if let Some(m) = PENDING_AUTO_RESUME_IDS.get() {
            crate::state::lock_unpoison(m).remove(app_data_dir);
        }
        return (Vec::new(), HashMap::new());
    };
    let Ok(mut persisted) = serde_json::from_str::<PersistedDownloads>(&raw) else {
        if let Some(m) = PENDING_AUTO_RESUME_IDS.get() {
            crate::state::lock_unpoison(m).remove(app_data_dir);
        }
        return (Vec::new(), HashMap::new());
    };
    let shutdown_set: std::collections::HashSet<String> =
        persisted.auto_resume_ids.iter().cloned().collect();
    let mut resume_ids = Vec::new();
    let mut resume_seen = std::collections::HashSet::new();
    // Reverse scan preserves FIFO order since new items are inserted at index 0.
    for item in persisted.items.iter().rev() {
        let interrupted = item.status == "active" || item.status == "queued";
        let from_shutdown = shutdown_set.contains(&item.id)
            && !matches!(item.status.as_str(), "done" | "error");
        if (interrupted || from_shutdown) && resume_seen.insert(item.id.clone()) {
            resume_ids.push(item.id.clone());
        }
    }
    for item in &mut persisted.items {
        if item.status == "active" || item.status == "queued" {
            item.status = "paused".into();
            item.speed_bps = 0.0;
        }
        item.stage = None;
        if item.engine.starts_with("Encoding ") {
            item.engine = "Pixiv Ugoira".into();
        } else if item.engine.starts_with("Converting to ") {
            if item.playlist
                || item.format.starts_with("Video")
                || item.format.starts_with("Audio")
            {
                item.engine = "yt-dlp".into();
            } else {
                item.engine = "Rust HTTP".into();
            }
        }
    }
    let valid_ids: std::collections::HashSet<String> =
        persisted.items.iter().map(|i| i.id.clone()).collect();
    persisted.runtimes.retain(|id, rt| {
        valid_ids.contains(id) && (rt.part_path.exists() || !rt.gallery_done.is_empty())
    });
    for item in &mut persisted.items {
        if item.status == "paused" && item.engine.starts_with("Rust HTTP") {
            match persisted.runtimes.get(&item.id) {
                None if item.downloaded_bytes > 0 => {
                    item.downloaded_bytes = 0;
                    item.progress = 0.0;
                }
                Some(rt) if rt.chunks.is_none() && rt.part_path.is_file() => {
                    if let Ok(len) = fs::metadata(&rt.part_path).map(|m| m.len()) {
                        item.downloaded_bytes = len;
                        item.progress = if item.total_bytes > 0 {
                            (len as f64 / item.total_bytes as f64 * 100.0).clamp(0.0, 100.0)
                        } else {
                            0.0
                        };
                    }
                }
                _ => {}
            }
        }
    }
    {
        let mut map = crate::state::lock_unpoison(
            PENDING_AUTO_RESUME_IDS.get_or_init(|| Mutex::new(HashMap::new())),
        );
        if resume_ids.is_empty() {
            map.remove(app_data_dir);
        } else {
            map.insert(app_data_dir.to_path_buf(), resume_ids);
        }
    }
    (persisted.items, persisted.runtimes)
}

pub fn ytdlp_video_sort_spec(target_height: Option<u32>, out_ext: &str) -> String {
    if out_ext.eq_ignore_ascii_case("webm") {
        return match target_height {
            Some(h) => format!("res:{},ext:webm,fps,tbr", h),
            None => "res,ext:webm,fps,tbr".to_string(),
        };
    }
    match target_height {
        Some(h) => format!("res:{},fps,ext:mp4:m4a,tbr", h),
        None => "res,fps,ext:mp4:m4a,tbr".to_string(),
    }
}

fn smooth_ema_speed(prev: f64, inst: f64) -> f64 {
    if !inst.is_finite() || inst < 0.0 {
        return prev.max(0.0);
    }
    if prev <= 0.0 || !prev.is_finite() {
        inst
    } else {
        prev * 0.8 + inst * 0.2
    }
}

#[cfg(windows)]
fn set_file_sparse(file: &fs::File, sparse: bool) -> bool {
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    struct FileSetSparseBuffer {
        set_sparse: u8,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(
            h_device: *mut std::ffi::c_void,
            dw_io_control_code: u32,
            lp_in_buffer: *const std::ffi::c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut std::ffi::c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut std::ffi::c_void,
        ) -> i32;
    }

    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
    let buf = FileSetSparseBuffer {
        set_sparse: if sparse { 1 } else { 0 },
    };
    let mut returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            (&buf as *const FileSetSparseBuffer) as *const std::ffi::c_void,
            std::mem::size_of::<FileSetSparseBuffer>() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    ok != 0
}

#[cfg(not(windows))]
fn set_file_sparse(_file: &fs::File, _sparse: bool) -> bool {
    false
}

fn extra_referer_for_url(url: &str) -> Option<&'static str> {
    let u = Url::parse(url).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    if host == "i.pximg.net" || host.ends_with(".pximg.net") {
        Some("https://www.pixiv.net/")
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetscapeCookie {
    pub domain: String,
    pub include_subdomains: bool,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    pub expires: i64,
    pub name: String,
    pub value: String,
}

pub fn parse_netscape_cookies(raw: &str) -> Vec<NetscapeCookie> {
    let mut out = Vec::new();
    for raw_line in raw.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let (http_only, body) = if let Some(stripped) = line.strip_prefix("#HttpOnly_") {
            (true, stripped)
        } else if line.starts_with('#') {
            continue;
        } else {
            (false, line)
        };
        let cols: Vec<&str> = body.split('\t').collect();
        if cols.len() != 7 {
            continue;
        }
        let raw_domain = cols[0].trim();
        let name = cols[5];
        let value = cols[6];
        if raw_domain.is_empty()
            || name.is_empty()
            || name
                .bytes()
                .any(|b| matches!(b, b'=' | b';' | b'\r' | b'\n' | 0) || b.is_ascii_whitespace())
            || value.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0))
        {
            continue;
        }
        let include_subdomains =
            cols[1].trim().eq_ignore_ascii_case("TRUE") || raw_domain.starts_with('.');
        let domain = raw_domain.trim_start_matches('.').to_ascii_lowercase();
        if domain.is_empty() {
            continue;
        }
        let path = if cols[2].is_empty() {
            "/".to_string()
        } else {
            cols[2].to_string()
        };
        let secure = cols[3].trim().eq_ignore_ascii_case("TRUE");
        let expires = cols[4].trim().parse::<i64>().unwrap_or(0);
        out.push(NetscapeCookie {
            domain,
            include_subdomains,
            path,
            secure,
            http_only,
            expires,
            name: name.to_string(),
            value: value.to_string(),
        });
    }
    out
}

pub fn format_netscape_cookies(cookies: &[NetscapeCookie]) -> String {
    let mut out = String::from("# Netscape HTTP Cookie File\n");
    for c in cookies {
        let domain = c.domain.trim_start_matches('.').to_ascii_lowercase();
        if domain.is_empty()
            || c.name.is_empty()
            || c.name
                .bytes()
                .any(|b| matches!(b, b'=' | b';' | b'\r' | b'\n' | 0) || b.is_ascii_whitespace())
            || c.value.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0))
        {
            continue;
        }
        let prefix = if c.http_only { "#HttpOnly_" } else { "" };
        let dom_col = if c.include_subdomains {
            format!(".{}", domain)
        } else {
            domain
        };
        let sub_col = if c.include_subdomains { "TRUE" } else { "FALSE" };
        let path_col = if c.path.is_empty() { "/" } else { &c.path };
        let sec_col = if c.secure { "TRUE" } else { "FALSE" };
        let exp_col = c.expires.max(0);
        out.push_str(&format!(
            "{}{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            prefix, dom_col, sub_col, path_col, sec_col, exp_col, c.name, c.value
        ));
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedInSite {
    pub key: String,
    pub label: String,
    pub domains: Vec<String>,
}

const KNOWN_SITE_AUTHS: &[(&str, &str, &[&str], &[&str])] = &[
    ("pixiv", "Pixiv", &["pixiv.net"], &["PHPSESSID"]),
    ("x", "X", &["x.com", "twitter.com"], &["auth_token"]),
    (
        "tiktok",
        "TikTok",
        &["tiktok.com"],
        &["sessionid", "sid_tt", "sessionid_ss"],
    ),
    (
        "google",
        "Google (YouTube & Drive)",
        &[
            "youtube.com",
            "drive.google.com",
            "docs.google.com",
            "accounts.google.com",
            "google.com",
        ],
        &["LOGIN_INFO", "SID", "__Secure-3PSID", "SAPISID", "__Secure-3PAPISID"],
    ),
    ("instagram", "Instagram", &["instagram.com"], &["sessionid"]),
    (
        "reddit",
        "Reddit",
        &["reddit.com"],
        &["reddit_session", "token_v2"],
    ),
    (
        "onedrive",
        "OneDrive",
        &[
            "onedrive.live.com",
            "1drv.ms",
            "sharepoint.com",
            "live.com",
            "microsoftonline.com",
        ],
        &[
            "FedAuth",
            "rtFa",
            "WLSSC",
            "__Host-MSAAUTH",
            "RPSSecAuth",
            "NAP",
        ],
    ),
];

const IGNORED_COOKIE_DOMAINS: &[&str] = &[
    "doubleclick.net",
    "googlesyndication.com",
    "googleadservices.com",
    "googletagmanager.com",
    "google-analytics.com",
    "gstatic.com",
    "googleapis.com",
    "cloudflare.com",
    "challenges.cloudflare.com",
    "hcaptcha.com",
    "recaptcha.net",
    "sentry.io",
    "datadoghq.com",
    "facebook.net",
    "fbcdn.net",
    "twimg.com",
    "pximg.net",
    "tiktokcdn.com",
    "ytimg.com",
    "ggpht.com",
    "akamaized.net",
    "cloudfront.net",
    "fastly.net",
    "stripe.com",
    "appleid.apple.com",
    "apple.com",
    "bing.com",
    "yahoo.com",
    "youtu.be",
];

fn domain_matches_suffix(domain: &str, suffix: &str) -> bool {
    let d = domain.trim_start_matches('.').to_ascii_lowercase();
    let s = suffix.trim_start_matches('.').to_ascii_lowercase();
    d == s || (d.len() > s.len() && d.ends_with(&s) && d.as_bytes()[d.len() - s.len() - 1] == b'.')
}

pub fn registrable_host(domain: &str) -> String {
    let clean = domain
        .trim_start_matches('.')
        .trim_start_matches("www.")
        .to_ascii_lowercase();
    let parts: Vec<&str> = clean.split('.').filter(|p| !p.is_empty()).collect();
    if parts.len() <= 2 {
        return clean;
    }
    let last2 = format!("{}.{}", parts[parts.len() - 2], parts[parts.len() - 1]);
    if matches!(
        last2.as_str(),
        "co.jp" | "ne.jp" | "or.jp" | "co.uk" | "org.uk" | "ac.uk" | "com.vn" | "net.vn" | "com.au"
    ) && parts.len() >= 3
    {
        format!("{}.{}", parts[parts.len() - 3], last2)
    } else {
        last2
    }
}

fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn cookie_is_live(c: &NetscapeCookie, now_unix: i64) -> bool {
    !c.value.is_empty() && (c.expires == 0 || c.expires >= now_unix)
}

pub fn list_signed_in_sites_from_cookies(
    cookies: &[NetscapeCookie],
    now_unix: i64,
) -> Vec<SignedInSite> {
    let mut sites = Vec::new();
    let has_cookie = |dom_suffix: &str, names: &[&str]| -> bool {
        cookies.iter().any(|c| {
            cookie_is_live(c, now_unix)
                && domain_matches_suffix(&c.domain, dom_suffix)
                && names.iter().any(|n| c.name == *n)
        })
    };
    let has_drive_domain = cookies
        .iter()
        .any(|c| {
            cookie_is_live(c, now_unix)
                && (domain_matches_suffix(&c.domain, "drive.google.com")
                    || domain_matches_suffix(&c.domain, "docs.google.com"))
        });

    for &(key, label, domains, auth_names) in KNOWN_SITE_AUTHS {
        let matched = match key {
            "google" => {
                has_cookie("youtube.com", &["LOGIN_INFO", "SAPISID", "__Secure-3PAPISID"])
                    || (has_drive_domain
                        && (has_cookie("google.com", &["SID", "__Secure-3PSID", "SAPISID"])
                            || has_cookie("drive.google.com", &["SID", "__Secure-3PSID", "SAPISID"])))
                    || has_cookie("google.com", &["SAPISID", "__Secure-3PAPISID"])
            }
            "onedrive" => domains.iter().any(|d| has_cookie(d, auth_names)),
            _ => domains.iter().any(|d| has_cookie(d, auth_names)),
        };
        if matched {
            sites.push(SignedInSite {
                key: key.to_string(),
                label: label.to_string(),
                domains: domains.iter().map(|s| (*s).to_string()).collect(),
            });
        }
    }

    let mut custom_seen = std::collections::BTreeSet::new();
    for c in cookies {
        if !cookie_is_live(c, now_unix) {
            continue;
        }
        let known = KNOWN_SITE_AUTHS
            .iter()
            .any(|(_, _, doms, _)| doms.iter().any(|d| domain_matches_suffix(&c.domain, d)));
        if known
            || IGNORED_COOKIE_DOMAINS
                .iter()
                .any(|d| domain_matches_suffix(&c.domain, d))
        {
            continue;
        }
        let name_l = c.name.to_ascii_lowercase();
        let looks_auth = c.http_only
            || name_l.contains("sess")
            || name_l.contains("sid")
            || name_l.contains("token")
            || name_l.contains("auth")
            || name_l.contains("login")
            || name_l.contains("user");
        if looks_auth {
            let root = registrable_host(&c.domain);
            if !root.is_empty() && root.contains('.') {
                custom_seen.insert(root);
            }
        }
    }
    for dom in custom_seen {
        sites.push(SignedInSite {
            key: format!("host:{}", dom),
            label: dom.clone(),
            domains: vec![dom],
        });
    }
    sites
}

fn list_signed_in_sites_unlocked(core: &AppCore) -> Vec<SignedInSite> {
    let Some(path) = configured_cookies_path(core) else {
        return Vec::new();
    };
    let Ok(meta) = fs::metadata(&path) else {
        return Vec::new();
    };
    if !meta.is_file() || meta.len() > MAX_COOKIES_FILE_BYTES {
        return Vec::new();
    }
    let Ok(raw) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let parsed = parse_netscape_cookies(&raw);
    list_signed_in_sites_from_cookies(&parsed, now_unix_secs())
}

pub fn list_signed_in_sites(core: &AppCore) -> Vec<SignedInSite> {
    let _op = crate::state::lock_unpoison(&COOKIE_OP_LOCK);
    list_signed_in_sites_unlocked(core)
}

static COOKIE_OP_LOCK: std::sync::LazyLock<Mutex<()>> =
    std::sync::LazyLock::new(|| Mutex::new(()));

pub fn pending_clear_domains_path(core: &AppCore) -> PathBuf {
    core.app_data_dir.join("pending_clear_domains.json")
}

fn append_pending_clear_domains(core: &AppCore, domains: &[String]) {
    let path = pending_clear_domains_path(core);
    let mut list: Vec<String> = fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    for d in domains {
        if !list.iter().any(|x| x.eq_ignore_ascii_case(d)) {
            list.push(d.clone());
        }
    }
    if let Ok(json) = serde_json::to_string(&list) {
        let _ = crate::state::write_file_atomic(&path, json.as_bytes());
    }
}

pub fn sign_out_site(core: &AppCore, site_key: &str) -> Vec<SignedInSite> {
    let _op = crate::state::lock_unpoison(&COOKIE_OP_LOCK);
    let domains: Vec<String> = if let Some(host) = site_key.strip_prefix("host:") {
        vec![host.to_ascii_lowercase()]
    } else if let Some((_, _, doms, _)) = KNOWN_SITE_AUTHS.iter().find(|(k, _, _, _)| *k == site_key)
    {
        doms.iter().map(|s| (*s).to_string()).collect()
    } else {
        return list_signed_in_sites_unlocked(core);
    };

    let managed = session_cookies_path(core);
    if let Some(path) = configured_cookies_path(core) {
        if let Ok(raw) = fs::read_to_string(&path) {
            let mut cookies = parse_netscape_cookies(&raw);
            cookies.retain(|c| !domains.iter().any(|d| domain_matches_suffix(&c.domain, d)));
            if cookies.is_empty() {
                if path == managed {
                    let _ = fs::remove_file(&path);
                }
                clear_cookies_file(core);
            } else {
                let target = if path == managed { path } else { managed };
                let formatted = format_netscape_cookies(&cookies);
                if crate::state::write_file_atomic(&target, formatted.as_bytes()).is_ok() {
                    let target_str = target.to_string_lossy().to_string();
                    let mut cfg = crate::state::lock_unpoison(&core.config);
                    cfg.cookies_file = Some(target_str);
                    let _ = core.save_config(&cfg);
                    drop(cfg);
                    set_active_cookies_path(Some(target));
                }
            }
        }
    }
    append_pending_clear_domains(core, &domains);
    list_signed_in_sites_unlocked(core)
}

pub fn has_auth_cookie_in_header(url: &str, cookie_header: &str) -> bool {
    let parsed = Url::parse(url).or_else(|_| Url::parse(&format!("https://{}", url)));
    let Ok(u) = parsed else {
        return false;
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    let has_non_empty = |names: &[&str]| -> bool {
        cookie_header.split(';').any(|part| {
            let t = part.trim();
            names.iter().any(|name| {
                t.strip_prefix(name)
                    .and_then(|r| r.strip_prefix('='))
                    .is_some_and(|v| !v.is_empty())
            })
        })
    };
    if domain_matches_suffix(&host, "pixiv.net") {
        has_non_empty(&["PHPSESSID"])
    } else if domain_matches_suffix(&host, "x.com") || domain_matches_suffix(&host, "twitter.com") {
        has_non_empty(&["auth_token"])
    } else if domain_matches_suffix(&host, "tiktok.com") {
        has_non_empty(&["sessionid", "sid_tt", "sessionid_ss"])
    } else if domain_matches_suffix(&host, "instagram.com") {
        has_non_empty(&["sessionid"])
    } else if domain_matches_suffix(&host, "reddit.com") {
        has_non_empty(&["reddit_session", "token_v2"])
    } else if domain_matches_suffix(&host, "youtube.com")
        || host == "youtu.be"
        || domain_matches_suffix(&host, "drive.google.com")
        || domain_matches_suffix(&host, "drive.usercontent.google.com")
        || domain_matches_suffix(&host, "docs.google.com")
    {
        has_non_empty(&[
            "SAPISID",
            "__Secure-3PAPISID",
            "SID",
            "__Secure-3PSID",
            "LOGIN_INFO",
        ])
    } else if domain_matches_suffix(&host, "onedrive.live.com")
        || domain_matches_suffix(&host, "1drv.ms")
        || domain_matches_suffix(&host, "sharepoint.com")
        || domain_matches_suffix(&host, "live.com")
    {
        has_non_empty(&[
            "FedAuth",
            "rtFa",
            "WLSSC",
            "__Host-MSAAUTH",
            "RPSSecAuth",
            "NAP",
        ])
    } else {
        !cookie_header.trim().is_empty()
    }
}

static LAST_PREVIEWS: OnceLock<Mutex<Vec<(String, Instant, LinkPreview)>>> = OnceLock::new();
const PREVIEW_CACHE_TTL_SECS: u64 = 300;
const PREVIEW_CACHE_MAX: usize = 8;

pub fn invalidate_preview_cache() {
    if let Some(m) = LAST_PREVIEWS.get() {
        crate::state::lock_unpoison(m).clear();
    }
}

fn cached_preview_get(url: &str) -> Option<LinkPreview> {
    let m = LAST_PREVIEWS.get()?;
    let mut g = crate::state::lock_unpoison(m);
    let now = Instant::now();
    g.retain(|(_, ts, _)| now.duration_since(*ts).as_secs() < PREVIEW_CACHE_TTL_SECS);
    g.iter().find(|(u, _, _)| u == url).map(|(_, _, p)| p.clone())
}

fn cached_preview_put(url: String, preview: LinkPreview) {
    let m = LAST_PREVIEWS.get_or_init(|| Mutex::new(Vec::new()));
    let mut g = crate::state::lock_unpoison(m);
    g.retain(|(u, _, _)| u != &url);
    g.push((url, Instant::now(), preview));
    while g.len() > PREVIEW_CACHE_MAX {
        g.remove(0);
    }
}

/// Known video/social media hosts always require yt-dlp; skipping HEAD/GET saves 1–4s per link check.
pub fn is_known_media_host(raw: &str) -> bool {
    let Ok(u) = Url::parse(raw) else {
        return false;
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    const HOSTS: &[&str] = &[
        "youtube.com",
        "youtu.be",
        "tiktok.com",
        "x.com",
        "twitter.com",
        "instagram.com",
        "facebook.com",
        "fb.watch",
        "reddit.com",
        "twitch.tv",
        "bilibili.com",
        "vimeo.com",
        "soundcloud.com",
        "dailymotion.com",
        "douyin.com",
        "threads.net",
        "pinterest.com",
    ];
    HOSTS.iter().any(|h| host == *h || host.ends_with(&format!(".{}", h)))
}

pub fn has_auth_cookie_for_url(cookies_path: &Path, target_url: &str) -> bool {
    let host = Url::parse(target_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default();
    let check_url = if host == "youtu.be" {
        "https://www.youtube.com/"
    } else if host == "1drv.ms" {
        "https://onedrive.live.com/"
    } else {
        target_url
    };
    cookie_header_for_url(cookies_path, check_url)
        .is_some_and(|hdr| has_auth_cookie_in_header(check_url, &hdr))
}

pub fn site_display_name(raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return "This site".into();
    }
    let parsed = Url::parse(trimmed).or_else(|_| Url::parse(&format!("https://{}", trimmed)));
    let Ok(u) = parsed else {
        return "This site".into();
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    if host.is_empty() {
        return "This site".into();
    }
    if host == "pixiv.net" || host.ends_with(".pixiv.net") {
        "Pixiv".into()
    } else if host == "x.com"
        || host.ends_with(".x.com")
        || host == "twitter.com"
        || host.ends_with(".twitter.com")
    {
        "X".into()
    } else if host == "tiktok.com" || host.ends_with(".tiktok.com") {
        "TikTok".into()
    } else if host == "youtube.com" || host.ends_with(".youtube.com") || host == "youtu.be" {
        "YouTube".into()
    } else if host == "instagram.com" || host.ends_with(".instagram.com") {
        "Instagram".into()
    } else if host == "reddit.com" || host.ends_with(".reddit.com") {
        "Reddit".into()
    } else if host == "drive.google.com"
        || host == "drive.usercontent.google.com"
        || host == "docs.google.com"
    {
        "Google Drive".into()
    } else if host == "onedrive.live.com" || host == "1drv.ms" {
        "OneDrive".into()
    } else if host == "mediafire.com" || host.ends_with(".mediafire.com") {
        "MediaFire".into()
    } else if host == "facebook.com" || host.ends_with(".facebook.com") || host == "fb.watch" {
        "Facebook".into()
    } else if host == "bilibili.com" || host.ends_with(".bilibili.com") {
        "Bilibili".into()
    } else {
        host.strip_prefix("www.").unwrap_or(&host).to_string()
    }
}

pub fn error_needs_signin(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("requires sign-in")
        || low.contains("requires signing in")
        || low.contains("yêu cầu đăng nhập")
        || low.contains("cần đăng nhập lại")
}

pub fn signin_required_message(url: &str, expired: bool) -> String {
    let site = site_display_name(url);
    if expired {
        format!("{} requires signing in again to download this link.", site)
    } else {
        format!("{} requires sign-in to download this link.", site)
    }
}

pub fn signin_url_for_link(raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let parsed = Url::parse(trimmed).or_else(|_| Url::parse(&format!("https://{}", trimmed)));
    let Ok(u) = parsed else {
        return String::new();
    };
    if !matches!(u.scheme(), "http" | "https") {
        return String::new();
    }
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    if host == "pixiv.net" || host.ends_with(".pixiv.net") {
        "https://accounts.pixiv.net/login".into()
    } else if host == "x.com"
        || host.ends_with(".x.com")
        || host == "twitter.com"
        || host.ends_with(".twitter.com")
    {
        "https://x.com/i/flow/login".into()
    } else if host == "tiktok.com" || host.ends_with(".tiktok.com") {
        "https://www.tiktok.com/login".into()
    } else if host == "instagram.com" || host.ends_with(".instagram.com") {
        "https://www.instagram.com/accounts/login/".into()
    } else if host == "youtube.com" || host.ends_with(".youtube.com") || host == "youtu.be" {
        "https://accounts.google.com/ServiceLogin?service=youtube&continue=https://www.youtube.com/".into()
    } else if host == "drive.google.com"
        || host == "drive.usercontent.google.com"
        || host == "docs.google.com"
    {
        "https://accounts.google.com/ServiceLogin?service=wise&continue=https://drive.google.com/"
            .into()
    } else if host == "onedrive.live.com" || host == "1drv.ms" {
        "https://login.live.com/login.srf?wa=wsignin1.0&rpsnv=13&wreply=https%3A%2F%2Fonedrive.live.com%2F".into()
    } else if host.ends_with(".sharepoint.com") || host == "sharepoint.com" {
        u.to_string()
    } else if host == "reddit.com" || host.ends_with(".reddit.com") {
        "https://www.reddit.com/login/".into()
    } else {
        u.to_string()
    }
}

pub fn build_cookie_header_from_list(
    cookies: &[NetscapeCookie],
    url: &str,
    now_unix: i64,
) -> Option<String> {
    let u = Url::parse(url).ok()?;
    let scheme = u.scheme();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host = u.host_str()?.to_ascii_lowercase();
    let req_path = if u.path().is_empty() { "/" } else { u.path() };

    let mut matched: Vec<&NetscapeCookie> = cookies
        .iter()
        .filter(|c| {
            if c.secure && scheme != "https" {
                return false;
            }
            if c.expires > 0 && c.expires < now_unix {
                return false;
            }
            let domain_ok = host == c.domain
                || (c.include_subdomains
                    && host.len() > c.domain.len()
                    && host.ends_with(&c.domain)
                    && host.as_bytes()[host.len() - c.domain.len() - 1] == b'.');
            if !domain_ok {
                return false;
            }
            req_path == c.path
                || (req_path.starts_with(&c.path)
                    && (c.path.ends_with('/')
                        || req_path.as_bytes().get(c.path.len()) == Some(&b'/')))
        })
        .collect();

    if matched.is_empty() {
        return None;
    }
    matched.sort_by_key(|a| std::cmp::Reverse(a.path.len()));
    let mut seen = std::collections::HashSet::new();
    let mut pairs = Vec::with_capacity(matched.len());
    for c in matched {
        if seen.insert(c.name.as_str()) {
            pairs.push(format!("{}={}", c.name, c.value));
        }
    }
    (!pairs.is_empty()).then(|| pairs.join("; "))
}

#[derive(Default)]
struct CookieJarCache {
    active_path: Option<PathBuf>,
    cached: Option<(PathBuf, Option<std::time::SystemTime>, u64, Vec<NetscapeCookie>)>,
}

static ACTIVE_COOKIE_JAR: std::sync::LazyLock<Mutex<CookieJarCache>> =
    std::sync::LazyLock::new(|| Mutex::new(CookieJarCache::default()));

const MAX_COOKIES_FILE_BYTES: u64 = 10 * 1024 * 1024;

pub fn set_active_cookies_path(path: Option<PathBuf>) {
    let mut jar = crate::state::lock_unpoison(&ACTIVE_COOKIE_JAR);
    jar.active_path = path;
    jar.cached = None;
}

fn active_cookies_path_existing() -> Option<PathBuf> {
    let jar = crate::state::lock_unpoison(&ACTIVE_COOKIE_JAR);
    jar.active_path.clone().filter(|p| p.is_file())
}

fn configured_cookies_path(core: &AppCore) -> Option<PathBuf> {
    let p_opt = crate::state::lock_unpoison(&core.config)
        .cookies_file
        .clone();
    p_opt.map(PathBuf::from).filter(|p| p.is_file())
}

pub fn validate_cookies_file(path: &Path) -> Result<usize, String> {
    let meta = fs::metadata(path).map_err(|e| format!("Cannot read cookies file: {}", e))?;
    if !meta.is_file() {
        return Err("Selected cookies path is not a file.".into());
    }
    if meta.len() > MAX_COOKIES_FILE_BYTES {
        return Err("Cookies file is too large (max 10 MB).".into());
    }
    let raw = fs::read_to_string(path)
        .map_err(|_| "Cookies file must be UTF-8 text in Netscape cookies.txt format.".to_string())?;
    let parsed = parse_netscape_cookies(&raw);
    if parsed.is_empty() {
        return Err("No valid Netscape cookies found in file. Export cookies.txt in Netscape format.".into());
    }
    Ok(parsed.len())
}

pub fn cookie_header_for_url(path: &Path, url: &str) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_COOKIES_FILE_BYTES {
        return None;
    }
    let mtime = meta.modified().ok();
    let len = meta.len();
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let mut jar = crate::state::lock_unpoison(&ACTIVE_COOKIE_JAR);
    let cache_hit = jar
        .cached
        .as_ref()
        .is_some_and(|(p, mt, sz, _)| p == path && *mt == mtime && *sz == len);
    if !cache_hit {
        let raw = fs::read_to_string(path).ok()?;
        let parsed = parse_netscape_cookies(&raw);
        jar.cached = Some((path.to_path_buf(), mtime, len, parsed));
    }
    let (_, _, _, ref cookies) = jar.cached.as_ref()?;
    build_cookie_header_from_list(cookies, url, now_unix)
}

fn active_cookie_header_for_url(url: &str) -> Option<String> {
    let path = active_cookies_path_existing()?;
    cookie_header_for_url(&path, url)
}

fn apply_extra_headers(mut req: reqwest::RequestBuilder, url: &str, referer: Option<&str>) -> reqwest::RequestBuilder {
    if let Some(r) = referer.or_else(|| extra_referer_for_url(url)) {
        req = req.header(REFERER, r);
    }
    if let Some(hdr) = active_cookie_header_for_url(url) {
        req = req.header(reqwest::header::COOKIE, hdr);
    }
    req
}

fn mime_to_ext(content_type: &str) -> Option<&'static str> {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match mime.as_str() {
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        "image/avif" => Some("avif"),
        "image/bmp" => Some("bmp"),
        "image/tiff" => Some("tiff"),
        "image/svg+xml" => Some("svg"),
        "image/x-icon" | "image/vnd.microsoft.icon" => Some("ico"),
        "video/mp4" => Some("mp4"),
        "video/webm" => Some("webm"),
        "video/quicktime" => Some("mov"),
        "video/x-matroska" => Some("mkv"),
        "audio/mpeg" => Some("mp3"),
        "audio/mp4" | "audio/x-m4a" => Some("m4a"),
        "audio/wav" | "audio/x-wav" | "audio/wave" => Some("wav"),
        "audio/flac" => Some("flac"),
        "audio/ogg" => Some("ogg"),
        "application/pdf" => Some("pdf"),
        "application/zip" | "application/x-zip-compressed" => Some("zip"),
        "application/x-rar-compressed" | "application/vnd.rar" => Some("rar"),
        "application/x-7z-compressed" => Some("7z"),
        "application/gzip" | "application/x-gzip" => Some("gz"),
        "application/json" => Some("json"),
        "text/plain" => Some("txt"),
        "text/csv" => Some("csv"),
        _ => None,
    }
}

fn query_format_ext(raw_url: &str) -> Option<&'static str> {
    let u = Url::parse(raw_url).ok()?;
    for (k, v) in u.query_pairs() {
        if k.eq_ignore_ascii_case("format") || k.eq_ignore_ascii_case("fm") {
            return match v.trim().to_ascii_lowercase().as_str() {
                "jpg" | "jpeg" => Some("jpg"),
                "png" => Some("png"),
                "webp" => Some("webp"),
                "gif" => Some("gif"),
                "avif" => Some("avif"),
                "bmp" => Some("bmp"),
                "mp4" => Some("mp4"),
                "webm" => Some("webm"),
                "mp3" => Some("mp3"),
                "wav" => Some("wav"),
                "pdf" => Some("pdf"),
                "zip" => Some("zip"),
                _ => None,
            };
        }
    }
    None
}

pub fn ensure_filename_ext(fname: String, content_type: &str, url: &str) -> String {
    let has_ext = Path::new(&fname)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| !e.is_empty());
    let is_placeholder = fname == "download" || fname == "cloud-file" || fname == "download.bin";
    if has_ext && !is_placeholder {
        return fname;
    }
    if let Some(ext) = mime_to_ext(content_type).or_else(|| query_format_ext(url)) {
        if is_placeholder {
            let stem = Path::new(&fname)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("download");
            return format!("{}.{}", stem, ext);
        }
        return format!("{}.{}", fname.trim_end_matches('.'), ext);
    }
    fname
}

fn is_convertible_image(filename: &str, content_type: &str) -> bool {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if matches!(
        mime.as_str(),
        "image/jpeg" | "image/jpg" | "image/png" | "image/webp" | "image/bmp" | "image/tiff"
    ) {
        return true;
    }
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp" | "bmp" | "tiff" | "tif")
}

fn persist_downloads_state_locked(
    app_data_dir: &Path,
    downloads: &Arc<Mutex<Vec<DownloadItem>>>,
    runtime: &Arc<Mutex<HashMap<String, DownloadRuntime>>>,
    persist_lock: Option<&Arc<Mutex<()>>>,
) {
    let _guard = persist_lock.map(|m| crate::state::lock_unpoison(m));
    let items = crate::state::lock_unpoison(downloads).clone();
    let runtimes = crate::state::lock_unpoison(runtime).clone();
    let persisted = PersistedDownloads {
        items,
        runtimes,
        auto_resume_ids: get_shutdown_auto_resume_ids(app_data_dir),
    };
    let Ok(json) = serde_json::to_string_pretty(&persisted) else {
        return;
    };
    let path = app_data_dir.join("downloads.json");
    let _ = crate::state::write_file_atomic(&path, json.as_bytes());
}

fn persist_downloads(core: &AppCore) {
    persist_downloads_state_locked(
        &core.app_data_dir,
        &core.downloads,
        &core.dl_runtime,
        Some(&core.persist_lock),
    );
}

pub fn detect_dl_tools_sync() -> Vec<DlToolStatus> {
    let ytdlp = find_binary("yt-dlp");
    let ffmpeg = find_binary("ffmpeg");
    vec![
        DlToolStatus {
            name: "yt-dlp".into(),
            ready: ytdlp.is_some(),
            installable: ytdlp.is_none(),
        },
        DlToolStatus {
            name: "FFmpeg".into(),
            ready: ffmpeg.is_some(),
            installable: ffmpeg.is_none(),
        },
    ]
}

pub fn extract_all_url_tokens(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for tok in raw.split_whitespace() {
        let cleaned = tok
            .trim_matches(|c: char| matches!(c, ',' | ';' | '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>'));
        if !(cleaned.starts_with("http://") || cleaned.starts_with("https://")) {
            continue;
        }
        let candidate: String = cleaned.chars().take(2048).collect();
        if Url::parse(&candidate).is_ok() && seen.insert(candidate.clone()) {
            out.push(candidate);
            if out.len() >= 50 {
                break;
            }
        }
    }
    out
}

pub fn extract_first_url_token(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(tok) = trimmed
        .split_whitespace()
        .find(|s| s.starts_with("http://") || s.starts_with("https://"))
    {
        return tok.chars().take(2048).collect();
    }
    trimmed
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .take(2048)
        .collect()
}

pub fn normalize_download_url(raw: &str) -> Result<String, String> {
    let extracted = extract_first_url_token(raw);
    let trimmed = extracted.trim();
    if trimmed.is_empty() {
        return Err("Enter a URL".into());
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else if let Some(colon) = trimmed.find(':') {
        let before = &trimmed[..colon];
        let after = &trimmed[colon + 1..];
        let looks_like_host_port = !before.is_empty()
            && (before.contains('.') || before.eq_ignore_ascii_case("localhost"))
            && after.chars().next().is_some_and(|c| c.is_ascii_digit());
        if looks_like_host_port {
            format!("http://{}", trimmed)
        } else if before
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.')
        {
            if before.eq_ignore_ascii_case("http") || before.eq_ignore_ascii_case("https") {
                trimmed.to_string()
            } else {
                return Err("Only http:// and https:// URLs are supported".into());
            }
        } else {
            format!("https://{}", trimmed)
        }
    } else {
        format!("https://{}", trimmed)
    };

    let mut parsed =
        Url::parse(&with_scheme).map_err(|_| "Enter a valid URL (http/https)".to_string())?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err("Only http:// and https:// URLs are supported".into());
    }
    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        return Err("URL must include a domain name".into());
    };
    if host.is_empty() || (!host.contains('.') && host != "localhost") {
        return Err("Enter a valid domain URL".into());
    }

    // Rewrite common public cloud share links to direct download endpoints.
    if host == "dropbox.com" || host.ends_with(".dropbox.com") {
        let mut pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .filter(|(k, _)| k != "dl")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        pairs.push(("dl".into(), "1".into()));
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in pairs {
            ser.append_pair(&k, &v);
        }
        parsed.set_query(Some(&ser.finish()));
        return Ok(parsed.to_string());
    }

    if host == "drive.google.com" || host == "drive.usercontent.google.com" {
        let raw_path = parsed.path().to_string();
        let path = strip_google_account_prefix(&raw_path);
        let file_id = if let Some(rest) = path.strip_prefix("/file/d/") {
            rest.split('/').next().filter(|s| !s.is_empty()).map(str::to_string)
        } else {
            parsed
                .query_pairs()
                .find(|(k, _)| k == "id")
                .map(|(_, v)| v.into_owned())
                .filter(|s| !s.is_empty())
        };
        let resource_key = parsed
            .query_pairs()
            .find(|(k, _)| k.eq_ignore_ascii_case("resourcekey"))
            .map(|(_, v)| v.into_owned())
            .filter(|s| !s.is_empty());
        if let Some(id) = file_id {
            let mut out = Url::parse("https://drive.usercontent.google.com/download").unwrap();
            {
                let mut qp = out.query_pairs_mut();
                qp.append_pair("id", &id)
                    .append_pair("export", "download")
                    .append_pair("confirm", "t");
                if let Some(rk) = resource_key {
                    qp.append_pair("resourcekey", &rk);
                }
            }
            return Ok(out.to_string());
        }
    }

    if host == "github.com" {
        let segs: Vec<&str> = parsed.path().trim_start_matches('/').split('/').collect();
        if segs.len() >= 5 && segs[2] == "blob" && !segs.last().copied().unwrap_or("").is_empty() {
            let mut raw = Url::parse("https://raw.githubusercontent.com").unwrap();
            // set_path preserves already percent-encoded segments without turning %20 into %2520.
            raw.set_path(&format!("/{}/{}/{}", segs[0], segs[1], segs[3..].join("/")));
            return Ok(raw.to_string());
        }
    }

    if host == "docs.google.com" {
        let path = strip_google_account_prefix(parsed.path());
        // Preserve explicit /export?format=... links as requested by the user.
        if path.contains("/export")
            && parsed.query_pairs().any(|(k, v)| k == "format" && !v.is_empty())
        {
            return Ok(parsed.to_string());
        }
        fn strip_mid_u(rest: &str) -> &str {
            if let Some(after_u) = rest.strip_prefix("u/") {
                if let Some(slash) = after_u.find('/') {
                    if !after_u[..slash].is_empty()
                        && after_u[..slash].bytes().all(|b| b.is_ascii_digit())
                    {
                        return &after_u[slash + 1..];
                    }
                }
            }
            rest
        }
        let export = if let Some(rest) = path.strip_prefix("/document/") {
            strip_mid_u(rest)
                .strip_prefix("d/")
                .and_then(|r| r.split('/').next())
                .filter(|s| !s.is_empty() && *s != "e")
                .map(|id| format!("https://docs.google.com/document/d/{}/export?format=docx", id))
        } else if let Some(rest) = path.strip_prefix("/spreadsheets/") {
            strip_mid_u(rest)
                .strip_prefix("d/")
                .and_then(|r| r.split('/').next())
                .filter(|s| !s.is_empty() && *s != "e")
                .map(|id| {
                    format!(
                        "https://docs.google.com/spreadsheets/d/{}/export?format=xlsx",
                        id
                    )
                })
        } else if let Some(rest) = path.strip_prefix("/presentation/") {
            strip_mid_u(rest)
                .strip_prefix("d/")
                .and_then(|r| r.split('/').next())
                .filter(|s| !s.is_empty() && *s != "e")
                .map(|id| {
                    format!(
                        "https://docs.google.com/presentation/d/{}/export?format=pptx",
                        id
                    )
                })
        } else {
            None
        };
        if let Some(url) = export {
            return Ok(url);
        }
    }

    Ok(parsed.to_string())
}

fn strip_google_account_prefix(path: &str) -> &str {
    if let Some(rest) = path.strip_prefix("/u/") {
        if let Some(slash) = rest.find('/') {
            if !rest[..slash].is_empty() && rest[..slash].bytes().all(|b| b.is_ascii_digit()) {
                return &rest[slash..];
            }
        }
    }
    path
}

pub fn is_gdrive_url(raw: &str) -> bool {
    Url::parse(raw)
        .ok()
        .and_then(|u| {
            u.host_str().map(|h| {
                let h = h.to_ascii_lowercase();
                h == "drive.google.com" || h == "drive.usercontent.google.com"
            })
        })
        .unwrap_or(false)
}

fn extract_html_attr(tag: &str, attr_name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{}=", attr_name.to_ascii_lowercase());
    let mut search = 0usize;
    while let Some(rel) = lower[search..].find(&needle) {
        let idx = search + rel;
        let prev_ok = idx == 0
            || !tag[..idx]
                .chars()
                .next_back()
                .map(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                .unwrap_or(false);
        if !prev_ok {
            search = idx + needle.len();
            continue;
        }
        let val_start = idx + needle.len();
        let rest = &tag[val_start..];
        let val = if let Some(after_q) = rest.strip_prefix('"') {
            after_q.split('"').next().unwrap_or("")
        } else if let Some(after_q) = rest.strip_prefix('\'') {
            after_q.split('\'').next().unwrap_or("")
        } else {
            rest.split(|c: char| c.is_ascii_whitespace() || c == '>')
                .next()
                .unwrap_or("")
        };
        return Some(val.replace("&amp;", "&").to_string());
    }
    None
}

pub fn parse_gdrive_confirm_form(html: &str) -> Result<Option<String>, String> {
    let lower = html.to_ascii_lowercase();
    const AUTH_MARKERS: &[&str] = &[
        "accounts.google.com/servicelogin",
        "accounts.google.com/v3/signin",
        "you need access",
        "request access",
    ];
    if AUTH_MARKERS.iter().any(|m| lower.contains(m)) {
        return Err(
            "Private or login-required Google Drive link — Hustfy only downloads public links."
                .into(),
        );
    }

    let mut pos = 0usize;
    while let Some(f_rel) = lower[pos..].find("<form") {
        let f_start = pos + f_rel;
        let f_end = lower[f_start..]
            .find("</form>")
            .map(|e| f_start + e)
            .unwrap_or(html.len());
        let form_html = &html[f_start..f_end];
        let form_lower = &lower[f_start..f_end];
        pos = f_end;

        if !form_lower.contains("download-form")
            && !form_lower.contains("drive.usercontent.google.com/download")
        {
            continue;
        }

        let mut pairs: Vec<(String, String)> = Vec::new();
        let mut ip = 0usize;
        while let Some(i_rel) = form_lower[ip..].find("<input") {
            let i_start = ip + i_rel;
            let Some(gt_rel) = form_html[i_start..].find('>') else {
                break;
            };
            let tag = &form_html[i_start..=i_start + gt_rel];
            ip = i_start + gt_rel + 1;
            if let Some(name) = extract_html_attr(tag, "name") {
                if name.eq_ignore_ascii_case("authuser") {
                    continue;
                }
                if let Some(val) = extract_html_attr(tag, "value") {
                    pairs.push((name, val));
                }
            }
        }

        if pairs.iter().any(|(k, v)| k == "id" && !v.is_empty()) {
            let has_export = pairs.iter().any(|(k, _)| k == "export");
            let has_confirm = pairs.iter().any(|(k, _)| k == "confirm");
            if !has_export {
                pairs.push(("export".into(), "download".into()));
            }
            if !has_confirm {
                pairs.push(("confirm".into(), "t".into()));
            }
            let mut out = Url::parse("https://drive.usercontent.google.com/download").unwrap();
            {
                let mut q = out.query_pairs_mut();
                for (k, v) in pairs {
                    q.append_pair(&k, &v);
                }
            }
            return Ok(Some(out.to_string()));
        }
    }

    Ok(None)
}

#[derive(Debug, Clone)]
pub struct GalleryImage {
    pub url: String,
    pub thumb_url: Option<String>,
    pub filename: String,
    pub referer: Option<String>,
}

#[derive(Debug, Clone)]
pub struct UgoiraFrame {
    pub file: String,
    pub delay_ms: u32,
}

#[derive(Debug, Clone)]
pub enum LinkKind {
    DirectFile {
        filename: String,
        total_bytes: u64,
        accept_ranges: bool,
        is_image: bool,
    },
    Media {
        title: String,
        site: String,
        duration_secs: Option<u64>,
        video_formats: Vec<String>,
        qualities_by_format: HashMap<String, Vec<String>>,
        has_playlist: bool,
        has_video: bool,
    },
    ImageGallery {
        title: String,
        site: String,
        images: Vec<GalleryImage>,
    },
    Ugoira {
        title: String,
        site: String,
        zip_url: String,
        referer: Option<String>,
        frames: Vec<UgoiraFrame>,
    },
}

#[derive(Debug, Clone)]
pub struct LinkPreview {
    pub url: String,
    pub kind: LinkKind,
    pub probe: Option<ProbeResult>,
}

pub fn url_looks_like_playlist(raw: &str) -> bool {
    if let Ok(u) = Url::parse(raw) {
        if u.query_pairs().any(|(k, _)| k == "list") {
            return true;
        }
        let p = u.path().to_ascii_lowercase();
        return p.contains("/playlist") || p.contains("/sets/") || p.contains("/album/");
    }
    false
}

pub fn bucket_video_height(eff_height: u64) -> Option<u32> {
    if eff_height >= 4000 {
        Some(4320)
    } else if eff_height >= 2000 {
        Some(2160)
    } else if eff_height >= 1350 {
        Some(1440)
    } else if eff_height >= 1000 {
        Some(1080)
    } else if eff_height >= 680 {
        Some(720)
    } else if eff_height >= 450 {
        Some(480)
    } else if eff_height >= 320 {
        Some(360)
    } else if eff_height >= 210 {
        Some(240)
    } else if eff_height >= 120 {
        Some(144)
    } else {
        None
    }
}

pub fn build_video_quality_labels(entries: &[(u64, f64)]) -> Vec<String> {
    let expanded: Vec<(u64, f64, u64)> = entries.iter().map(|&(h, fps)| (h, fps, 0)).collect();
    build_video_quality_labels_with_sizes(&expanded)
}

fn format_approx_size(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("~{:.2} GB", b / GB)
    } else if b >= MB {
        format!("~{:.0} MB", b / MB)
    } else if b >= 1024.0 {
        format!("~{:.0} KB", b / 1024.0)
    } else {
        format!("~{} B", bytes)
    }
}

pub fn build_video_quality_labels_with_sizes(entries: &[(u64, f64, u64)]) -> Vec<String> {
    let mut tiers: std::collections::BTreeMap<u32, (f64, u64)> = std::collections::BTreeMap::new();
    for &(eff_h, fps, est_bytes) in entries {
        if let Some(tier) = bucket_video_height(eff_h) {
            let safe_fps = if fps.is_finite() && fps > 0.0 { fps } else { 0.0 };
            let slot = tiers.entry(tier).or_insert((0.0, 0));
            if safe_fps > slot.0 {
                slot.0 = safe_fps;
            }
            if est_bytes > slot.1 {
                slot.1 = est_bytes;
            }
        }
    }
    if tiers.is_empty() {
        return vec!["Best".into()];
    }
    tiers
        .into_iter()
        .rev()
        .map(|(tier, (fps, est_bytes))| {
            let base = if fps >= 48.0 {
                format!("{}p{}", tier, fps.round() as u32)
            } else {
                format!("{}p", tier)
            };
            if est_bytes > 0 {
                format!("{} ({})", base, format_approx_size(est_bytes))
            } else {
                base
            }
        })
        .collect()
}

pub fn primary_options_for_preview(kind: &LinkKind) -> Vec<String> {
    match kind {
        LinkKind::Media {
            video_formats,
            has_video,
            ..
        } => {
            let mut out = Vec::new();
            if *has_video {
                if video_formats.is_empty() {
                    out.push("MP4".into());
                } else {
                    out.extend(video_formats.iter().cloned());
                }
            }
            for a in ["MP3", "M4A", "WAV", "FLAC"] {
                out.push(a.into());
            }
            out
        }
        LinkKind::DirectFile { is_image: true, .. } | LinkKind::ImageGallery { .. } => {
            ["Original", "PNG", "JPG", "WebP"]
                .iter()
                .map(|s| s.to_string())
                .collect()
        }
        LinkKind::Ugoira { .. } => ["MP4", "GIF", "WebP", "ZIP (Frames)"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        LinkKind::DirectFile { is_image: false, .. } => Vec::new(),
    }
}

pub fn output_options_for_preview(kind: &LinkKind, primary: &str) -> Vec<String> {
    match kind {
        LinkKind::Media {
            qualities_by_format,
            ..
        } => match primary {
            "MP3" => ["320 kbps", "192 kbps", "128 kbps"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            "M4A" => ["Best", "192 kbps", "128 kbps"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            "WAV" | "FLAC" => vec!["Lossless".into()],
            _ => qualities_by_format
                .get(primary)
                .or_else(|| qualities_by_format.get("ALL"))
                .filter(|v| !v.is_empty())
                .cloned()
                .unwrap_or_else(|| vec!["Best".into()]),
        },
        LinkKind::DirectFile { is_image: true, .. } | LinkKind::ImageGallery { .. } => {
            if matches!(primary, "JPG" | "WebP") {
                ["High (92%)", "Balanced (82%)", "Compact (70%)"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            } else {
                Vec::new()
            }
        }
        LinkKind::Ugoira { .. } => {
            if matches!(primary, "MP4" | "WebP") {
                ["High", "Balanced"].iter().map(|s| s.to_string()).collect()
            } else {
                Vec::new()
            }
        }
        LinkKind::DirectFile { is_image: false, .. } => Vec::new(),
    }
}

pub fn compose_preview_format(kind: &LinkKind, primary: &str, secondary: &str) -> String {
    match kind {
        LinkKind::Media { .. } => {
            if matches!(primary, "MP3" | "M4A" | "WAV" | "FLAC") {
                let sec = if secondary.is_empty() { "Best" } else { secondary };
                format!("Audio · {} · {}", primary, sec)
            } else {
                let q = normalize_quality_pref(if secondary.is_empty() { "Best" } else { secondary });
                let fmt = if primary.is_empty() { "MP4" } else { primary };
                format!("Video · {} · {}", q, fmt)
            }
        }
        LinkKind::DirectFile { is_image: true, .. } | LinkKind::ImageGallery { .. } => {
            match primary {
                "PNG" => "Image · PNG".into(),
                "JPG" | "WebP" => {
                    let q = if secondary.contains("70") {
                        "70"
                    } else if secondary.contains("82") {
                        "82"
                    } else {
                        "92"
                    };
                    format!("Image · {} · {}", primary, q)
                }
                _ => "Image · Original".into(),
            }
        }
        LinkKind::Ugoira { .. } => match primary {
            "GIF" => "Ugoira · GIF".into(),
            "ZIP (Frames)" => "Ugoira · ZIP".into(),
            "WebP" => {
                let q = if secondary == "Balanced" {
                    "Balanced"
                } else {
                    "High"
                };
                format!("Ugoira · WebP · {}", q)
            }
            _ => {
                let q = if secondary == "Balanced" {
                    "Balanced"
                } else {
                    "High"
                };
                format!("Ugoira · MP4 · {}", q)
            }
        },
        LinkKind::DirectFile { is_image: false, .. } => "Direct HTTP".into(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedMediaFormat {
    Audio {
        ext: &'static str,
        bitrate: Option<&'static str>,
    },
    Video {
        height: Option<u32>,
        out_ext: &'static str,
    },
}

fn strip_parenthetical_notes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0usize;
    for ch in s.chars() {
        match ch {
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn parse_media_format(fmt: &str) -> ParsedMediaFormat {
    let stripped = strip_parenthetical_notes(fmt);
    let upper = stripped.to_ascii_uppercase();
    if upper.starts_with("AUDIO") {
        if upper.contains("FLAC") {
            return ParsedMediaFormat::Audio {
                ext: "flac",
                bitrate: None,
            };
        }
        if upper.contains("WAV") {
            return ParsedMediaFormat::Audio {
                ext: "wav",
                bitrate: None,
            };
        }
        if upper.contains("M4A") {
            let br = if upper.contains("128") {
                Some("128K")
            } else if upper.contains("192") {
                Some("192K")
            } else {
                None
            };
            return ParsedMediaFormat::Audio {
                ext: "m4a",
                bitrate: br,
            };
        }
        let br = if upper.contains("128") {
            "128K"
        } else if upper.contains("192") {
            "192K"
        } else {
            "320K"
        };
        return ParsedMediaFormat::Audio {
            ext: "mp3",
            bitrate: Some(br),
        };
    }

    let out_ext = if upper.ends_with("MKV") {
        "mkv"
    } else if upper.ends_with("MOV") {
        "mov"
    } else if upper.ends_with("WEBM") {
        "webm"
    } else if upper.ends_with("GIF") {
        "gif"
    } else {
        "mp4"
    };
    ParsedMediaFormat::Video {
        height: parse_target_video_height(&stripped),
        out_ext,
    }
}

pub fn parse_image_format(fmt: &str) -> Option<(&'static str, u8)> {
    let upper = fmt.to_ascii_uppercase();
    if !upper.starts_with("IMAGE ·") || upper.contains("ORIGINAL") {
        return None;
    }
    if upper.contains("PNG") {
        return Some(("png", 100));
    }
    let q = if upper.contains("70") {
        70
    } else if upper.contains("82") {
        82
    } else {
        92
    };
    if upper.contains("JPG") || upper.contains("JPEG") {
        Some(("jpg", q))
    } else if upper.contains("WEBP") {
        Some(("webp", q))
    } else {
        None
    }
}

pub fn parse_ugoira_format(fmt: &str) -> (&'static str, bool) {
    let upper = fmt.to_ascii_uppercase();
    let high = !upper.contains("BALANCED");
    if upper.contains("ZIP") {
        ("zip", true)
    } else if upper.contains("GIF") {
        ("gif", high)
    } else if upper.contains("WEBP") {
        ("webp", high)
    } else {
        ("mp4", high)
    }
}

pub fn parse_target_video_height(format: &str) -> Option<u32> {
    let clean = strip_parenthetical_notes(format).to_ascii_uppercase();
    for (needle, h) in [
        ("4320", 4320),
        ("8K", 4320),
        ("2160", 2160),
        ("4K", 2160),
        ("1440", 1440),
        ("1080", 1080),
        ("720", 720),
        ("480", 480),
        ("360", 360),
        ("240", 240),
        ("144", 144),
    ] {
        if clean.contains(needle) {
            return Some(h);
        }
    }
    None
}

async fn resolve_gdrive_direct(
    client: &reqwest::Client,
    url: &str,
) -> Result<Option<ProbeResult>, String> {
    let resp = apply_extra_headers(
        client.get(url).timeout(Duration::from_secs(15)),
        url,
        None,
    )
    .send()
    .await
    .map_err(|e| format!("Failed to reach Google Drive: {}", e))?;

    let status = resp.status();
    let has_ck = active_cookies_path_existing()
        .as_deref()
        .is_some_and(|ck| has_auth_cookie_for_url(ck, url));
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Err(signin_required_message(url, has_ck));
    }
    if !status.is_success() {
        return Err(format!("Google Drive returned HTTP {}", status));
    }

    let final_host = resp.url().host_str().unwrap_or("").to_ascii_lowercase();
    if final_host == "accounts.google.com" || resp.url().as_str().contains("ServiceLogin") {
        return Err(signin_required_message(url, has_ck));
    }
    let initial_probe = probe_from_response(&resp);
    let ct = initial_probe.content_type.to_ascii_lowercase();
    let is_html = ct.contains("text/html") || ct.contains("xhtml");
    let has_attachment = initial_probe
        .content_disposition
        .as_deref()
        .map(|cd| cd.to_ascii_lowercase().contains("attachment"))
        .unwrap_or(false);

    if has_attachment || (!is_html && !ct.is_empty()) {
        drop(resp);
        return Ok(Some(initial_probe));
    }

    // Read up to 128 KB of HTML confirmation page (large-file virus scan warning or login prompt).
    let mut html_bytes = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let Ok(b) = chunk else { break };
        let take = b.len().min(131_072usize.saturating_sub(html_bytes.len()));
        html_bytes.extend_from_slice(&b[..take]);
        if html_bytes.len() >= 131_072 {
            break;
        }
    }
    let html = String::from_utf8_lossy(&html_bytes);
    let confirm_url = parse_gdrive_confirm_form(&html)
        .map_err(|e| {
            let l = e.to_ascii_lowercase();
            if l.contains("login-required") || l.contains("access") || l.contains("private") {
                signin_required_message(url, has_ck)
            } else {
                e
            }
        })?
        .ok_or_else(|| "Google Drive file is not publicly downloadable.".to_string())?;

    let confirmed_probe = probe_url(client, &confirm_url).await.unwrap_or(ProbeResult {
        final_url: confirm_url,
        status: 200,
        content_type: "application/octet-stream".into(),
        content_disposition: None,
        total_bytes: 0,
        accept_ranges: true,
        etag: None,
        last_modified: None,
    });
    Ok(Some(confirmed_probe))
}

pub fn is_mediafire_url(raw: &str) -> bool {
    let Ok(u) = Url::parse(raw) else {
        return false;
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    (host == "mediafire.com" || host.ends_with(".mediafire.com"))
        && u.path().to_ascii_lowercase().contains("/file")
}

pub fn is_onedrive_url(raw: &str) -> bool {
    let Ok(u) = Url::parse(raw) else {
        return false;
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    host == "1drv.ms"
        || host == "onedrive.live.com"
        || host.ends_with(".onedrive.live.com")
        || host == "sharepoint.com"
        || host.ends_with(".sharepoint.com")
}

fn extract_mediafire_direct_url(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    for needle in [
        "id=\"downloadbutton\"",
        "id='downloadbutton'",
        "aria-label=\"download file\"",
    ] {
        let mut search = 0usize;
        while let Some(rel) = lower[search..].find(needle) {
            let anchor_pos = search + rel;
            search = anchor_pos + needle.len();
            let Some(tag_start) = html[..anchor_pos].rfind('<') else {
                continue;
            };
            let Some(gt_rel) = html[anchor_pos..].find('>') else {
                break;
            };
            let tag = &html[tag_start..=anchor_pos + gt_rel];
            if !tag.to_ascii_lowercase().starts_with("<a") {
                continue;
            }
            if let Some(href) = extract_html_attr(tag, "href") {
                let val = href.trim().replace("&amp;", "&");
                if val.starts_with("http://") || val.starts_with("https://") {
                    return Some(val);
                }
            }
        }
    }
    None
}

fn is_valid_cloud_file_probe(p: &ProbeResult) -> bool {
    if !(200..300).contains(&p.status) {
        return false;
    }
    let ct = p.content_type.to_ascii_lowercase();
    let is_attachment = p
        .content_disposition
        .as_deref()
        .is_some_and(|cd| cd.to_ascii_lowercase().contains("attachment"));
    if ct.contains("text/html") && !is_attachment {
        return false;
    }
    let ph = Url::parse(&p.final_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default();
    !(ph.contains("login.live.com")
        || ph.contains("login.microsoftonline.com")
        || ph.contains("accounts.google.com"))
}

async fn resolve_mediafire_direct(
    client: &reqwest::Client,
    url: &str,
) -> Result<Option<ProbeResult>, String> {
    let resp = apply_extra_headers(
        client
            .get(url)
            .header(ACCEPT_ENCODING, "identity")
            .timeout(Duration::from_secs(15)),
        url,
        None,
    )
    .send()
    .await
    .map_err(|e| format!("Failed to reach MediaFire: {}", e))?;
    let status = resp.status();
    let has_ck = active_cookies_path_existing()
        .as_deref()
        .is_some_and(|ck| has_auth_cookie_for_url(ck, url));
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Err(signin_required_message(url, has_ck));
    }
    if !status.is_success() {
        return Err(format!("MediaFire returned HTTP {}", status));
    }
    let ct = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !ct.contains("text/html") && !ct.is_empty() {
        return Ok(Some(probe_from_response(&resp)));
    }
    let mut stream = resp.bytes_stream();
    let mut body = Vec::with_capacity(64 * 1024);
    const MAX_HTML: usize = 512 * 1024;
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| format!("Failed to read MediaFire page: {}", e))?;
        let take = bytes.len().min(MAX_HTML.saturating_sub(body.len()));
        body.extend_from_slice(&bytes[..take]);
        if body.len() >= MAX_HTML {
            break;
        }
    }
    let html = String::from_utf8_lossy(&body);
    let direct = extract_mediafire_direct_url(&html).ok_or_else(|| {
        "Could not locate public download button on MediaFire page (may be removed or password-protected).".to_string()
    })?;
    let probe = probe_url(client, &direct).await;
    if let Some(p) = probe {
        if !is_valid_cloud_file_probe(&p) {
            return Err("MediaFire link resolved to a blocked or non-file page.".into());
        }
        return Ok(Some(p));
    }
    Ok(Some(ProbeResult {
        final_url: direct,
        status: 200,
        content_type: "application/octet-stream".into(),
        content_disposition: None,
        total_bytes: 0,
        accept_ranges: true,
        etag: None,
        last_modified: None,
    }))
}

async fn resolve_onedrive_direct(
    client: &reqwest::Client,
    url: &str,
) -> Result<Option<ProbeResult>, String> {
    use base64::Engine;

    // Primary: OneDrive Shares API works for modern 1drv.ms & onedrive.live.com public links.
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(url.as_bytes());
    let shares_api = format!(
        "https://api.onedrive.com/v1.0/shares/u!{}/root/content",
        encoded
    );
    if let Some(p) = probe_url(client, &shares_api).await {
        if is_valid_cloud_file_probe(&p) {
            return Ok(Some(p));
        }
        // Do NOT early-return on unauthenticated 401 from Shares API; fall through to cookie-authenticated web URL below!
    }

    // Fallback: expand 1drv.ms redirect (HEAD -> GET Range: bytes=0-0) and append download=1.
    let mut candidate = Url::parse(url).map_err(|e| format!("Invalid OneDrive URL: {}", e))?;
    let host = candidate.host_str().unwrap_or("").to_ascii_lowercase();
    if host == "1drv.ms" {
        let mut expanded = None;
        if let Ok(resp) = apply_extra_headers(
            client
                .head(url)
                .header(ACCEPT_ENCODING, "identity")
                .timeout(Duration::from_secs(12)),
            url,
            None,
        )
        .send()
        .await
        {
            let h = resp.url().host_str().unwrap_or("").to_ascii_lowercase();
            if !h.is_empty() && h != "1drv.ms" {
                expanded = Some(resp.url().clone());
            }
        }
        if expanded.is_none() {
            if let Ok(resp) = apply_extra_headers(
                client
                    .get(url)
                    .header(ACCEPT_ENCODING, "identity")
                    .header(RANGE, "bytes=0-0")
                    .timeout(Duration::from_secs(12)),
                url,
                None,
            )
            .send()
            .await
            {
                let h = resp.url().host_str().unwrap_or("").to_ascii_lowercase();
                if !h.is_empty() && h != "1drv.ms" {
                    expanded = Some(resp.url().clone());
                }
            }
        }
        if let Some(u) = expanded {
            candidate = u;
        }
    }
    let resolved_host = candidate.host_str().unwrap_or("").to_ascii_lowercase();
    if resolved_host.contains("login.live.com") || resolved_host.contains("login.microsoftonline.com") {
        let has_ck = active_cookies_path_existing()
            .as_deref()
            .is_some_and(|ck| has_auth_cookie_for_url(ck, url));
        return Err(signin_required_message(url, has_ck));
    }
    if resolved_host.contains("onedrive.live.com") {
        let mut pairs: Vec<(String, String)> = candidate
            .query_pairs()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("download"))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        pairs.push(("download".into(), "1".into()));
        let mut qp = candidate.query_pairs_mut();
        qp.clear();
        for (k, v) in pairs {
            qp.append_pair(&k, &v);
        }
    }
    let final_url = candidate.to_string();
    let probe = probe_url(client, &final_url).await;
    if let Some(p) = probe {
        if is_valid_cloud_file_probe(&p) {
            return Ok(Some(p));
        }
        let ph = Url::parse(&p.final_url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
            .unwrap_or_default();
        if p.status == 401
            || ph.contains("login.live.com")
            || ph.contains("login.microsoftonline.com")
        {
            let has_ck = active_cookies_path_existing()
                .as_deref()
                .is_some_and(|ck| has_auth_cookie_for_url(ck, url));
            return Err(signin_required_message(url, has_ck));
        }
        return Err("Private, expired, or unsupported OneDrive link — Hustfy only downloads direct public files.".into());
    }
    Err("Private, expired, or unsupported OneDrive link — Hustfy only downloads direct public files.".into())
}

pub fn is_pure_playlist_url(raw: &str) -> bool {
    let Ok(u) = Url::parse(raw) else {
        return false;
    };
    let path = u.path().to_ascii_lowercase();
    path == "/playlist"
        || path.ends_with("/playlist")
        || path.contains("/sets/")
        || path.contains("/album/")
}

pub fn parse_pixiv_artwork_id(raw: &str) -> Option<String> {
    let u = Url::parse(raw.trim()).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    if host != "pixiv.net" && host != "www.pixiv.net" {
        return None;
    }
    let segs: Vec<&str> = u.path_segments()?.filter(|s| !s.is_empty()).collect();
    if let Some(pos) = segs.iter().position(|&s| s.eq_ignore_ascii_case("artworks")) {
        let id = segs.get(pos + 1)?;
        if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
            return Some((*id).to_string());
        }
    }
    if u.path().to_ascii_lowercase().ends_with("/member_illust.php") {
        for (k, v) in u.query_pairs() {
            if k == "illust_id" && !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
                return Some(v.into_owned());
            }
        }
    }
    None
}

async fn resolve_pixiv_artwork(
    client: &reqwest::Client,
    url: &str,
    cookies_path: Option<&Path>,
) -> Result<LinkPreview, String> {
    let id = parse_pixiv_artwork_id(url)
        .ok_or_else(|| "Invalid Pixiv artwork URL.".to_string())?;
    let referer = format!("https://www.pixiv.net/en/artworks/{}", id);
    let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

    let build_req = |target_url: &str| {
        let mut req = client
            .get(target_url)
            .header(USER_AGENT, ua)
            .header(REFERER, &referer)
            .timeout(Duration::from_secs(12));
        if let Some(hdr) = cookies_path.and_then(|cp| cookie_header_for_url(cp, target_url)) {
            req = req.header(reqwest::header::COOKIE, hdr);
        }
        req
    };

    let meta_url = format!("https://www.pixiv.net/ajax/illust/{}", id);
    let has_pixiv_cookie = cookies_path
        .and_then(|cp| cookie_header_for_url(cp, &meta_url))
        .is_some_and(|hdr| {
            hdr.split(';').any(|p| {
                p.trim()
                    .strip_prefix("PHPSESSID=")
                    .is_some_and(|v| !v.is_empty())
            })
        });
    let meta_resp = build_req(&meta_url)
        .send()
        .await
        .map_err(|e| format!("Failed to reach Pixiv: {}", e))?;
    if meta_resp.status() == StatusCode::NOT_FOUND {
        return Err("Pixiv artwork not found or deleted.".into());
    }
    if meta_resp.status() == StatusCode::UNAUTHORIZED || meta_resp.status() == StatusCode::FORBIDDEN {
        return Err(signin_required_message(url, has_pixiv_cookie));
    }
    let meta_bytes = meta_resp
        .bytes()
        .await
        .map_err(|_| "Could not read Pixiv artwork metadata.".to_string())?;
    let meta_val: serde_json::Value = serde_json::from_slice(&meta_bytes)
        .map_err(|_| "Could not read Pixiv artwork metadata.".to_string())?;
    if meta_val.get("error").and_then(|v| v.as_bool()).unwrap_or(true) {
        return Err(signin_required_message(url, has_pixiv_cookie));
    }
    let body = meta_val
        .get("body")
        .ok_or_else(|| signin_required_message(url, has_pixiv_cookie))?;
    let x_restrict = body.get("xRestrict").and_then(|v| v.as_u64()).unwrap_or(0);
    if x_restrict > 0 && !has_pixiv_cookie {
        return Err(signin_required_message(url, false));
    }
    let title = body
        .get("title")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&id)
        .to_string();
    let illust_type = body.get("illustType").and_then(|v| v.as_u64()).unwrap_or(0);

    if illust_type == 2 {
        let ugoira_url = format!("https://www.pixiv.net/ajax/illust/{}/ugoira_meta", id);
        let u_resp = build_req(&ugoira_url)
            .send()
            .await
            .map_err(|e| format!("Failed to fetch Pixiv animation metadata: {}", e))?;
        if !u_resp.status().is_success() {
            return Err(signin_required_message(url, x_restrict > 0 && has_pixiv_cookie));
        }
        let u_bytes = u_resp
            .bytes()
            .await
            .map_err(|_| "Could not read Pixiv Ugoira metadata.".to_string())?;
        let u_val: serde_json::Value = serde_json::from_slice(&u_bytes)
            .map_err(|_| "Could not read Pixiv Ugoira metadata.".to_string())?;
        if u_val.get("error").and_then(|v| v.as_bool()).unwrap_or(true) {
            return Err(signin_required_message(url, x_restrict > 0 && has_pixiv_cookie));
        }
        let u_body = u_val
            .get("body")
            .ok_or_else(|| "Missing Pixiv Ugoira metadata.".to_string())?;
        let zip_url = u_body
            .get("originalSrc")
            .or_else(|| u_body.get("src"))
            .and_then(|v| v.as_str())
            .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
            .ok_or_else(|| "Pixiv Ugoira archive URL missing.".to_string())?
            .to_string();
        let mut frames = Vec::new();
        if let Some(arr) = u_body.get("frames").and_then(|v| v.as_array()) {
            for f in arr.iter().take(5000) {
                let Some(file) = f.get("file").and_then(|v| v.as_str()) else {
                    continue;
                };
                if file.contains("..") || file.contains('/') || file.contains('\\') {
                    continue;
                }
                let delay_ms = f.get("delay").and_then(|v| v.as_u64()).unwrap_or(100).clamp(10, 60_000) as u32;
                frames.push(UgoiraFrame {
                    file: file.to_string(),
                    delay_ms,
                });
            }
        }
        if frames.is_empty() {
            return Err("Pixiv Ugoira has no frame timing data.".into());
        }
        return Ok(LinkPreview {
            url: url.to_string(),
            kind: LinkKind::Ugoira {
                title: format!("{} [{}]", title, id),
                site: "Pixiv".into(),
                zip_url,
                referer: Some("https://www.pixiv.net/".into()),
                frames,
            },
            probe: None,
        });
    }

    let pages_url = format!("https://www.pixiv.net/ajax/illust/{}/pages", id);
    let p_resp = build_req(&pages_url)
        .send()
        .await
        .map_err(|e| format!("Failed to fetch Pixiv artwork pages: {}", e))?;
    if !p_resp.status().is_success() {
        return Err(signin_required_message(url, x_restrict > 0 && has_pixiv_cookie));
    }
    let p_bytes = p_resp
        .bytes()
        .await
        .map_err(|_| "Could not read Pixiv artwork pages.".to_string())?;
    let p_val: serde_json::Value = serde_json::from_slice(&p_bytes)
        .map_err(|_| "Could not read Pixiv artwork pages.".to_string())?;
    let mut images = Vec::new();
    if let Some(arr) = p_val.get("body").and_then(|v| v.as_array()) {
        for (idx, item) in arr.iter().enumerate() {
            let img_url = item
                .get("urls")
                .and_then(|u| u.get("original").or_else(|| u.get("regular")))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !img_url.starts_with("https://") && !img_url.starts_with("http://") {
                continue;
            }
            let raw_name = filename_from_url(img_url);
            let filename = if raw_name == "download.bin" {
                format!("{}_p{}.png", id, idx)
            } else {
                ensure_filename_ext(raw_name, "", img_url)
            };
            let thumb_url = item
                .get("urls")
                .and_then(|u| u.get("small").or_else(|| u.get("thumb_mini")).or_else(|| u.get("regular")))
                .and_then(|v| v.as_str())
                .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
                .map(str::to_string);
            images.push(GalleryImage {
                url: img_url.to_string(),
                thumb_url,
                filename,
                referer: Some("https://www.pixiv.net/".into()),
            });
        }
    }
    if images.is_empty() {
        return Err(signin_required_message(url, x_restrict > 0 && has_pixiv_cookie));
    }
    Ok(LinkPreview {
        url: url.to_string(),
        kind: LinkKind::ImageGallery {
            title: format!("{} [{}]", title, id),
            site: "Pixiv".into(),
            images,
        },
        probe: None,
    })
}

pub fn parse_x_status(raw: &str) -> Option<(String, String, bool)> {
    let u = Url::parse(raw.trim()).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    if !matches!(
        host.as_str(),
        "x.com" | "www.x.com" | "mobile.x.com" | "twitter.com" | "www.twitter.com" | "mobile.twitter.com"
    ) {
        return None;
    }
    let segs: Vec<&str> = u.path_segments()?.filter(|s| !s.is_empty()).collect();
    let status_pos = segs.iter().position(|&s| s.eq_ignore_ascii_case("status"))?;
    if status_pos == 0 {
        return None;
    }
    let user = segs[status_pos - 1];
    let id = segs.get(status_pos + 1)?;
    if user.is_empty() || id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let explicit_photo = segs
        .iter()
        .skip(status_pos + 2)
        .any(|s| s.eq_ignore_ascii_case("photo"));
    Some((user.to_string(), (*id).to_string(), explicit_photo))
}

fn set_twimg_name(raw_url: &str, name: &str) -> String {
    let Ok(mut u) = Url::parse(raw_url) else {
        return raw_url.to_string();
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    if host != "pbs.twimg.com" {
        return raw_url.to_string();
    }
    let mut pairs: Vec<(String, String)> = u
        .query_pairs()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("name"))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    pairs.push(("name".into(), name.into()));
    let mut qp = u.query_pairs_mut();
    qp.clear();
    for (k, v) in pairs {
        qp.append_pair(&k, &v);
    }
    drop(qp);
    u.to_string()
}

fn upgrade_twimg_orig(raw_url: &str) -> String {
    set_twimg_name(raw_url, "orig")
}

async fn resolve_x_photos(
    client: &reqwest::Client,
    url: &str,
) -> Result<Option<LinkPreview>, String> {
    let Some((user, id, _)) = parse_x_status(url) else {
        return Ok(None);
    };
    let api_url = format!("https://api.fxtwitter.com/{}/status/{}", user, id);
    let resp = client
        .get(&api_url)
        .header(USER_AGENT, "Hustfy")
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| format!("Failed to fetch X post metadata: {}", e))?;
    if !resp.status().is_success() {
        return Ok(None);
    }
    let resp_bytes = resp
        .bytes()
        .await
        .map_err(|_| "Could not read X post metadata.".to_string())?;
    let val: serde_json::Value = serde_json::from_slice(&resp_bytes)
        .map_err(|_| "Could not read X post metadata.".to_string())?;
    if val.get("code").and_then(|v| v.as_u64()) != Some(200) {
        return Ok(None);
    }
    let Some(tweet) = val.get("tweet") else {
        return Ok(None);
    };
    let Some(photos) = tweet
        .get("media")
        .and_then(|m| m.get("photos"))
        .and_then(|v| v.as_array())
    else {
        return Ok(None);
    };
    if photos.is_empty() {
        return Ok(None);
    }
    let author = tweet
        .get("author")
        .and_then(|a| a.get("screen_name"))
        .and_then(|v| v.as_str())
        .unwrap_or(&user);
    let snippet: String = tweet
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(48)
        .collect();
    let title = if snippet.trim().is_empty() {
        format!("@{} [{}]", author, id)
    } else {
        format!("@{} - {} [{}]", author, snippet.trim(), id)
    };
    let multi = photos.len() > 1;
    let mut images = Vec::with_capacity(photos.len());
    for (idx, ph) in photos.iter().enumerate() {
        let Some(raw_u) = ph.get("url").and_then(|v| v.as_str()) else {
            continue;
        };
        if !raw_u.starts_with("https://") && !raw_u.starts_with("http://") {
            continue;
        }
        let img_url = upgrade_twimg_orig(raw_u);
        let base_name = ensure_filename_ext(filename_from_url(&img_url), "", &img_url);
        let ext = Path::new(&base_name)
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| !e.is_empty())
            .unwrap_or("jpg");
        let filename = if multi {
            format!("{}_p{}.{}", id, idx + 1, ext)
        } else {
            base_name
        };
        images.push(GalleryImage {
            url: img_url,
            thumb_url: Some(set_twimg_name(raw_u, "small")),
            filename,
            referer: None,
        });
    }
    if images.is_empty() {
        return Ok(None);
    }
    Ok(Some(LinkPreview {
        url: url.to_string(),
        kind: LinkKind::ImageGallery {
            title,
            site: "X / Twitter".into(),
            images,
        },
        probe: None,
    }))
}

pub fn parse_tiktok_url(raw: &str) -> Option<bool> {
    let u = Url::parse(raw.trim()).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    if !matches!(
        host.as_str(),
        "tiktok.com" | "www.tiktok.com" | "m.tiktok.com" | "vt.tiktok.com" | "vm.tiktok.com"
    ) {
        return None;
    }
    let is_photo = u.path().to_ascii_lowercase().contains("/photo/");
    Some(is_photo)
}

async fn resolve_tiktok_photos(
    client: &reqwest::Client,
    url: &str,
) -> Result<Option<LinkPreview>, String> {
    if parse_tiktok_url(url).is_none() {
        return Ok(None);
    }
    let api_url = Url::parse_with_params(
        "https://www.tikwm.com/api/",
        &[("url", url), ("hd", "1")],
    )
    .map_err(|e| format!("Invalid TikTok URL: {}", e))?;
    let resp = client
        .get(api_url)
        .header(USER_AGENT, "Hustfy")
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .map_err(|e| format!("Failed to fetch TikTok post metadata: {}", e))?;
    if !resp.status().is_success() {
        return Ok(None);
    }
    let body_bytes = resp
        .bytes()
        .await
        .map_err(|_| "Could not read TikTok post metadata.".to_string())?;
    let val: serde_json::Value = serde_json::from_slice(&body_bytes)
        .map_err(|_| "Could not read TikTok post metadata.".to_string())?;
    if val.get("code").and_then(|v| v.as_i64()) != Some(0) {
        return Ok(None);
    }
    let Some(data) = val.get("data") else {
        return Ok(None);
    };
    let Some(arr) = data.get("images").and_then(|v| v.as_array()) else {
        return Ok(None);
    };
    let urls: Vec<&str> = arr
        .iter()
        .filter_map(|v| v.as_str())
        .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
        .collect();
    if urls.is_empty() {
        return Ok(None);
    }

    let post_id = data
        .get("id")
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        })
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let u = Url::parse(url).ok()?;
            let segs: Vec<&str> = u.path_segments()?.collect();
            let pos = segs.iter().position(|&s| s.eq_ignore_ascii_case("photo"))?;
            let id = segs.get(pos + 1)?;
            (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then(|| (*id).to_string())
        })
        .unwrap_or_else(|| "tiktok".into());
    let author = data
        .get("author")
        .and_then(|a| a.get("unique_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let snippet: String = data
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(48)
        .collect();
    let title = if !author.is_empty() && !snippet.trim().is_empty() {
        format!("@{} - {} [{}]", author, snippet.trim(), post_id)
    } else if !author.is_empty() {
        format!("@{} [{}]", author, post_id)
    } else {
        format!("TikTok [{}]", post_id)
    };

    let multi = urls.len() > 1;
    let images: Vec<GalleryImage> = urls
        .into_iter()
        .enumerate()
        .map(|(idx, img_url)| {
            let path_lower = Url::parse(img_url)
                .map(|u| u.path().to_ascii_lowercase())
                .unwrap_or_default();
            let ext = if path_lower.ends_with(".webp") {
                Some("webp")
            } else if path_lower.ends_with(".png") {
                Some("png")
            } else if path_lower.ends_with(".jpg") || path_lower.ends_with(".jpeg") {
                Some("jpg")
            } else {
                None
            };
            let filename = match (multi, ext) {
                (true, Some(e)) => format!("tiktok_{}_p{}.{}", post_id, idx + 1, e),
                (false, Some(e)) => format!("tiktok_{}.{}", post_id, e),
                (true, None) => format!("tiktok_{}_p{}", post_id, idx + 1),
                (false, None) => format!("tiktok_{}", post_id),
            };
            GalleryImage {
                url: img_url.to_string(),
                thumb_url: None,
                filename,
                referer: None,
            }
        })
        .collect();

    Ok(Some(LinkPreview {
        url: url.to_string(),
        kind: LinkKind::ImageGallery {
            title,
            site: "TikTok".into(),
            images,
        },
        probe: None,
    }))
}

async fn resolve_cloud_preview(core: &Arc<AppCore>, normalized: String) -> Result<LinkPreview, String> {
    let probe = if is_gdrive_url(&normalized) {
        resolve_gdrive_direct(&core.download_client, &normalized).await?
    } else if is_mediafire_url(&normalized) {
        resolve_mediafire_direct(&core.download_client, &normalized).await?
    } else {
        resolve_onedrive_direct(&core.download_client, &normalized).await?
    };
    let p = probe
        .as_ref()
        .ok_or_else(|| "Cloud share link could not be resolved to a direct public file.".to_string())?;
    if !is_valid_cloud_file_probe(p) {
        return Err(
            "Cloud share link returned an HTML/error page or login prompt instead of a public file.".into(),
        );
    }
    let raw_fname = p
        .content_disposition
        .as_deref()
        .and_then(parse_content_disposition_filename)
        .unwrap_or_else(|| {
            let f = filename_from_url(&p.final_url);
            if f == "download" || f == "download.bin" {
                "cloud-file".into()
            } else {
                f
            }
        });
    let fname = ensure_filename_ext(raw_fname, &p.content_type, &p.final_url);
    let is_image = is_convertible_image(&fname, &p.content_type);
    Ok(LinkPreview {
        url: normalized,
        kind: LinkKind::DirectFile {
            filename: fname,
            total_bytes: p.total_bytes,
            accept_ranges: p.accept_ranges,
            is_image,
        },
        probe,
    })
}

pub async fn inspect_download_url(
    core: Arc<AppCore>,
    raw_url: String,
) -> Result<LinkPreview, String> {
    let (_tx, rx) = watch::channel(false);
    inspect_download_url_cancel(core, raw_url, rx).await
}

pub async fn inspect_download_url_cancel(
    core: Arc<AppCore>,
    raw_url: String,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<LinkPreview, String> {
    if *cancel_rx.borrow() {
        return Err("Cancelled".into());
    }
    let mut normalized = normalize_download_url(&raw_url)?;
    if let Some(cached) = cached_preview_get(&normalized) {
        return Ok(cached);
    }

    if parse_pixiv_artwork_id(&normalized).is_some() {
        let ck = configured_cookies_path(&core);
        let res = resolve_pixiv_artwork(&core.download_client, &normalized, ck.as_deref()).await;
        if let Ok(ref p) = res {
            cached_preview_put(normalized, p.clone());
        }
        return res;
    }
    if let Some((_, _, true)) = parse_x_status(&normalized) {
        if let Ok(Some(preview)) = resolve_x_photos(&core.download_client, &normalized).await {
            cached_preview_put(normalized, preview.clone());
            return Ok(preview);
        }
    }
    if parse_tiktok_url(&normalized) == Some(true) {
        if let Ok(Some(preview)) = resolve_tiktok_photos(&core.download_client, &normalized).await {
            cached_preview_put(normalized, preview.clone());
            return Ok(preview);
        }
    }

    // Always resolve Google Drive / MediaFire / OneDrive directly as files (never send to yt-dlp).
    if is_gdrive_url(&normalized) || is_mediafire_url(&normalized) || is_onedrive_url(&normalized) {
        let res = resolve_cloud_preview(&core, normalized.clone()).await;
        if let Ok(ref p) = res {
            cached_preview_put(normalized, p.clone());
        }
        return res;
    }

    // Skip HEAD/GET probe on known video/social hosts (saves 1–4s of wasted round trips per link!).
    if !is_manifest_url(&normalized) && !is_known_media_host(&normalized) {
        if let Some(p) = probe_url(&core.download_client, &normalized).await {
            if !p.final_url.is_empty() && p.final_url != normalized {
                if parse_pixiv_artwork_id(&p.final_url).is_some() {
                    let ck = configured_cookies_path(&core);
                    return resolve_pixiv_artwork(
                        &core.download_client,
                        &p.final_url,
                        ck.as_deref(),
                    )
                    .await;
                }
                if let Some((_, _, true)) = parse_x_status(&p.final_url) {
                    if let Ok(Some(preview)) =
                        resolve_x_photos(&core.download_client, &p.final_url).await
                    {
                        return Ok(preview);
                    }
                }
                if parse_tiktok_url(&p.final_url) == Some(true) {
                    if let Ok(Some(preview)) =
                        resolve_tiktok_photos(&core.download_client, &p.final_url).await
                    {
                        return Ok(preview);
                    }
                }
                if is_gdrive_url(&p.final_url)
                    || is_mediafire_url(&p.final_url)
                    || is_onedrive_url(&p.final_url)
                {
                    let cloud_url = normalize_download_url(&p.final_url)
                        .unwrap_or_else(|_| p.final_url.clone());
                    return resolve_cloud_preview(&core, cloud_url).await;
                }
                if parse_x_status(&p.final_url).is_some()
                    || parse_tiktok_url(&p.final_url).is_some()
                {
                    normalized = p.final_url.clone();
                }
            }
            let final_host = Url::parse(&p.final_url)
                .ok()
                .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
                .unwrap_or_default();
            if p.status == 401
                || final_host == "accounts.google.com"
                || p.final_url.contains("ServiceLogin")
            {
                let has_ck = configured_cookies_path(&core)
                    .as_deref()
                    .is_some_and(|ck| has_auth_cookie_for_url(ck, &normalized));
                return Err(signin_required_message(&normalized, has_ck));
            }
            let ct = p.content_type.to_ascii_lowercase();
            let is_attachment = p
                .content_disposition
                .as_deref()
                .map(|cd| cd.to_ascii_lowercase().contains("attachment"))
                .unwrap_or(false);
            let is_manifest = ct.contains("mpegurl") || ct.contains("dash+xml");
            let is_html = ct.contains("text/html") || ct.contains("xhtml");
            let is_direct = !is_manifest
                && (is_attachment || ((200..300).contains(&p.status) && !ct.is_empty() && !is_html));
            if is_direct {
                let raw_fname = p
                    .content_disposition
                    .as_deref()
                    .and_then(parse_content_disposition_filename)
                    .unwrap_or_else(|| filename_from_url(&p.final_url));
                let fname = ensure_filename_ext(raw_fname, &p.content_type, &p.final_url);
                let is_image = is_convertible_image(&fname, &p.content_type);
                let total_bytes = p.total_bytes;
                let accept_ranges = p.accept_ranges;
                return Ok(LinkPreview {
                    url: normalized,
                    kind: LinkKind::DirectFile {
                        filename: fname,
                        total_bytes,
                        accept_ranges,
                        is_image,
                    },
                    probe: Some(p),
                });
            }
        }
    }

    let ytdlp_path = find_binary("yt-dlp")
        .ok_or_else(|| "yt-dlp not found inside Hustfy tools folder.".to_string())?;
    let has_ffmpeg = find_binary("ffmpeg").is_some();
    let _ytdlp_guard = crate::state::YtDlpUseGuard::enter(&core.ytdlp_in_use);

    let pure_playlist = is_pure_playlist_url(&normalized);
    let cookies_file = configured_cookies_path(&core);
    let mut cmd = Command::new(&ytdlp_path);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8:replace")
        .arg("--no-config")
        .arg("--socket-timeout")
        .arg("10")
        .arg("--dump-single-json")
        .arg("--no-warnings")
        .arg(if pure_playlist { "--flat-playlist" } else { "--no-playlist" })
        .args(["--encoding", "utf-8"]);
    if let Some(ref ck) = cookies_file {
        cmd.arg("--cookies").arg(ck);
    }
    cmd.arg("--")
        .arg(&normalized)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let local_job = crate::state::ScopedJob::new();
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to run yt-dlp: {}", e))?;
    crate::state::attach_tokio_child_jobs(&child, local_job.as_ref());

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stdout_pipe {
            let _ = tokio::io::AsyncReadExt::read_to_end(r, &mut buf).await;
        }
        buf
    });
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stderr_pipe {
            let _ = tokio::io::AsyncReadExt::read_to_end(r, &mut buf).await;
        }
        buf
    });

    let status = tokio::select! {
        res = cancel_rx.changed(), if !*cancel_rx.borrow() => {
            if res.is_ok() {
                let _ = child.kill().await;
                stdout_task.abort();
                stderr_task.abort();
                drop(local_job);
                return Err("Cancelled".into());
            }
            match tokio::time::timeout(Duration::from_secs(25), child.wait()).await {
                Ok(Ok(st)) => st,
                Ok(Err(e)) => {
                    stdout_task.abort();
                    stderr_task.abort();
                    drop(local_job);
                    return Err(format!("Failed to run yt-dlp: {}", e));
                }
                Err(_) => {
                    let _ = child.kill().await;
                    stdout_task.abort();
                    stderr_task.abort();
                    drop(local_job);
                    return Err("Timed out while checking link metadata.".to_string());
                }
            }
        }
        res = tokio::time::timeout(Duration::from_secs(25), child.wait()) => {
            match res {
                Ok(Ok(st)) => st,
                Ok(Err(e)) => {
                    stdout_task.abort();
                    stderr_task.abort();
                    drop(local_job);
                    return Err(format!("Failed to run yt-dlp: {}", e));
                }
                Err(_) => {
                    let _ = child.kill().await;
                    stdout_task.abort();
                    stderr_task.abort();
                    drop(local_job);
                    return Err("Timed out while checking link metadata.".to_string());
                }
            }
        }
    };
    let stdout_bytes = stdout_task.await.unwrap_or_default();
    let stderr_bytes = stderr_task.await.unwrap_or_default();
    let output = std::process::Output {
        status,
        stdout: stdout_bytes,
        stderr: stderr_bytes,
    };
    drop(local_job);

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let raw_err = stderr
            .lines()
            .rev()
            .find(|l| l.contains("ERROR:"))
            .or_else(|| stderr.lines().rev().find(|l| !l.trim().is_empty()))
            .unwrap_or("");
        if parse_x_status(&normalized).is_some() {
            if let Ok(Some(preview)) = resolve_x_photos(&core.download_client, &normalized).await {
                return Ok(preview);
            }
        }
        if parse_tiktok_url(&normalized).is_some() {
            if let Ok(Some(preview)) = resolve_tiktok_photos(&core.download_client, &normalized).await {
                return Ok(preview);
            }
        }
        let has_domain_ck = cookies_file
            .as_deref()
            .is_some_and(|ck| has_auth_cookie_for_url(ck, &normalized));
        return Err(classify_ytdlp_error_for_url(
            &normalized,
            raw_err,
            has_ffmpeg,
            has_domain_ck,
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let json_val: serde_json::Value = serde_json::from_str(&stdout)
        .map_err(|_| "Could not read media info from this link.".to_string())?;

    let title = json_val
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("Media")
        .to_string();
    let site = json_val
        .get("extractor_key")
        .or_else(|| json_val.get("extractor"))
        .and_then(|v| v.as_str())
        .unwrap_or("Web")
        .to_string();
    let duration_secs = json_val
        .get("duration")
        .and_then(|v| v.as_f64())
        .map(|d| d.max(0.0) as u64);

    let json_size_bytes = |v: &serde_json::Value| -> u64 {
        v.get("filesize")
            .and_then(|x| x.as_u64().or_else(|| x.as_f64().map(|f| f.max(0.0) as u64)))
            .or_else(|| {
                v.get("filesize_approx")
                    .and_then(|x| x.as_u64().or_else(|| x.as_f64().map(|f| f.max(0.0) as u64)))
            })
            .unwrap_or(0)
    };
    let is_playlist_type = json_val.get("_type").and_then(|v| v.as_str()) == Some("playlist");
    let mut best_audio_bytes: u64 = 0;
    if let Some(arr) = json_val.get("formats").and_then(|v| v.as_array()) {
        for f in arr {
            let vcodec = f.get("vcodec").and_then(|v| v.as_str());
            let acodec = f.get("acodec").and_then(|v| v.as_str());
            if vcodec == Some("none") && acodec.is_some() && acodec != Some("none") {
                let sz = json_size_bytes(f);
                if sz > best_audio_bytes {
                    best_audio_bytes = sz;
                }
            }
        }
    }
    let mut all_video_entries: Vec<(u64, f64, u64)> = Vec::new();
    let mut per_ext_entries: HashMap<&'static str, Vec<(u64, f64, u64)>> = HashMap::new();
    let mut has_video = false;
    let mut is_playlist_default = false;
    if let Some(arr) = json_val.get("formats").and_then(|v| v.as_array()) {
        for f in arr {
            let vcodec_opt = f.get("vcodec").and_then(|v| v.as_str());
            if vcodec_opt == Some("none") {
                continue;
            }
            let ext_lower = f
                .get("ext")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(
                ext_lower.as_str(),
                "mhtml" | "jpg" | "jpeg" | "png" | "webp"
            ) {
                continue;
            }
            let h = f.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
            let w = f.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
            if vcodec_opt.is_none() && h == 0 && w == 0 {
                continue;
            }
            has_video = true;
            let raw_sz = json_size_bytes(f);
            let acodec_opt = f.get("acodec").and_then(|v| v.as_str());
            let est_bytes = if raw_sz > 0 && acodec_opt == Some("none") {
                raw_sz.saturating_add(best_audio_bytes)
            } else {
                raw_sz
            };
            // Use short edge so vertical 1080×1920 Shorts/Reels classify as 1080p.
            let eff = if w > 0 && h > 0 { w.min(h) } else { h.max(w) };
            let fps = f.get("fps").and_then(|v| v.as_f64()).unwrap_or(0.0);
            if eff > 0 {
                all_video_entries.push((eff, fps, est_bytes));
            }
            let container = match ext_lower.as_str() {
                "mp4" | "m4v" => Some("MP4"),
                "webm" => Some("WebM"),
                "mkv" => Some("MKV"),
                "mov" => Some("MOV"),
                _ => None,
            };
            if let Some(c) = container {
                let bucket = per_ext_entries.entry(c).or_default();
                if eff > 0 {
                    bucket.push((eff, fps, est_bytes));
                }
            }
        }
    } else if let Some(h) = json_val.get("height").and_then(|v| v.as_u64()).filter(|&h| h > 0) {
        has_video = true;
        let w = json_val.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
        let eff = if w > 0 { w.min(h) } else { h };
        let fps = json_val.get("fps").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let est_bytes = json_size_bytes(&json_val);
        all_video_entries.push((eff, fps, est_bytes));
        per_ext_entries.entry("MP4").or_default().push((eff, fps, est_bytes));
    } else if is_playlist_type {
        has_video = true;
        is_playlist_default = true;
    }

    let mut video_formats = Vec::new();
    let mut qualities_by_format: HashMap<String, Vec<String>> = HashMap::new();
    if has_video {
        if is_playlist_default {
            let defaults: Vec<String> = ["2160p", "1440p", "1080p", "720p", "480p", "360p"]
                .iter()
                .map(|s| s.to_string())
                .collect();
            video_formats.push("MP4".into());
            qualities_by_format.insert("ALL".into(), defaults.clone());
            qualities_by_format.insert("MP4".into(), defaults);
        } else {
            for &c in &["MP4", "WebM", "MKV", "MOV"] {
                if per_ext_entries.contains_key(c) {
                    video_formats.push(c.to_string());
                }
            }
            if video_formats.is_empty() {
                video_formats.push("MP4".into());
            }
            let all_labels = build_video_quality_labels_with_sizes(&all_video_entries);
            qualities_by_format.insert("ALL".into(), all_labels.clone());
            for c in &video_formats {
                if c == "MP4" {
                    qualities_by_format.insert(c.clone(), all_labels.clone());
                } else {
                    let labels = per_ext_entries
                        .get(c.as_str())
                        .filter(|v| !v.is_empty())
                        .map(|v| build_video_quality_labels_with_sizes(v))
                        .unwrap_or_else(|| all_labels.clone());
                    qualities_by_format.insert(c.clone(), labels);
                }
            }
        }
    }
    let has_playlist = url_looks_like_playlist(&normalized) || is_playlist_type;

    let preview = LinkPreview {
        url: normalized.clone(),
        kind: LinkKind::Media {
            title,
            site,
            duration_secs,
            video_formats,
            qualities_by_format,
            has_playlist,
            has_video,
        },
        probe: None,
    };
    cached_preview_put(normalized, preview.clone());
    Ok(preview)
}

#[cfg(windows)]
pub fn available_disk_bytes(dir: &Path) -> Option<u64> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            directory_name: *const u16,
            free_bytes_available: *mut u64,
            total_number_of_bytes: *mut u64,
            total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }

    let mut cur = dir;
    while !cur.exists() {
        cur = cur.parent()?;
    }
    let wide: Vec<u16> = cur
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free_avail: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_avail,
            std::ptr::null_mut(),
            std::ptr::null_mut::<c_void>() as *mut u64,
        )
    };
    (ok != 0).then_some(free_avail)
}

#[cfg(not(windows))]
pub fn available_disk_bytes(_dir: &Path) -> Option<u64> {
    None
}

fn has_active_download_for_url(core: &AppCore, url: &str) -> bool {
    crate::state::lock_unpoison(&core.downloads)
        .iter()
        .any(|d| d.url == url && matches!(d.status.as_str(), "active" | "queued"))
}

pub async fn start_download_from_preview(
    core: Arc<AppCore>,
    preview: LinkPreview,
    format: String,
    playlist: bool,
    threads: u8,
) -> Result<DownloadItem, String> {
    start_download_from_preview_with_skip(core, preview, format, playlist, threads, Vec::new()).await
}

pub async fn start_download_from_preview_with_skip(
    core: Arc<AppCore>,
    preview: LinkPreview,
    format: String,
    playlist: bool,
    threads: u8,
    pre_done_indices: Vec<usize>,
) -> Result<DownloadItem, String> {
    if has_active_download_for_url(&core, &preview.url) {
        return Err("This link is already downloading.".into());
    }
    let dl_dir = PathBuf::from(crate::state::lock_unpoison(&core.config).download_dir.clone());
    fs::create_dir_all(&dl_dir).map_err(|e| format!("Failed to create download folder: {}", e))?;

    let (engine, initial_title, total_bytes, resolved_format, resolved_playlist) =
        match &preview.kind {
            LinkKind::DirectFile {
                filename,
                total_bytes,
                is_image,
                ..
            } => (
                "Rust HTTP".to_string(),
                filename.clone(),
                *total_bytes,
                if *is_image && format.starts_with("Image ·") {
                    format
                } else {
                    "Direct HTTP".to_string()
                },
                false,
            ),
            LinkKind::Media { title, .. } => {
                ("yt-dlp".to_string(), title.clone(), 0, format, playlist)
            }
            LinkKind::ImageGallery { title, images, .. } => (
                "Image Gallery".to_string(),
                if images.len() == 1 {
                    title.clone()
                } else {
                    format!("{} ({} images)", title, images.len())
                },
                0,
                if format.starts_with("Image ·") {
                    format
                } else {
                    "Image · Original".to_string()
                },
                false,
            ),
            LinkKind::Ugoira { title, .. } => (
                "Pixiv Ugoira".to_string(),
                title.clone(),
                0,
                if format.starts_with("Ugoira ·") {
                    format
                } else {
                    "Ugoira · MP4 · High".to_string()
                },
                false,
            ),
        };

    let id = Uuid::new_v4().to_string();
    let (item, cancel_rx_opt) = {
        let mut guard = crate::state::lock_unpoison(&core.downloads);
        if guard
            .iter()
            .any(|d| d.url == preview.url && matches!(d.status.as_str(), "active" | "queued"))
        {
            return Err("This link is already downloading.".into());
        }
        let can_start = guard.iter().filter(|d| d.status == "active").count()
            < max_concurrent_downloads(&core);
        let item = DownloadItem {
            id: id.clone(),
            title: initial_title,
            url: preview.url,
            engine: engine.clone(),
            format: resolved_format,
            status: if can_start { "active" } else { "queued" }.into(),
            downloaded_bytes: 0,
            total_bytes,
            progress: 0.0,
            speed_bps: 0.0,
            file_path: String::new(),
            error: None,
            playlist: resolved_playlist,
            threads: match threads {
                8 | 16 | 32 => threads,
                _ => 0,
            },
            stage: None,
        };
        if !pre_done_indices.is_empty() {
            crate::state::lock_unpoison(&core.dl_runtime).insert(
                id.clone(),
                DownloadRuntime {
                    part_path: PathBuf::new(),
                    chunks: None,
                    etag: None,
                    last_modified: None,
                    gallery_done: pre_done_indices,
                },
            );
        }
        let rx = if can_start {
            Some(insert_cancel_entry(&core.dl_cancels, id.clone()))
        } else {
            None
        };
        guard.insert(0, item.clone());
        (item, rx)
    };
    emit_update(&core.events, &item);
    persist_downloads(&core);

    if let Some((run_gen, cancel_rx)) = cancel_rx_opt {
        let active_guard = ActiveDlGuard::enter();
        let core_clone = Arc::clone(&core);
        let item_clone = item.clone();
        let known_probe = preview.probe;
        let preview_kind = preview.kind;
        tokio::spawn(async move {
            let _active_guard = active_guard;
            let _worker_guard = WorkerLockGuard {
                id: item_clone.id.clone(),
                guard: Some(get_dl_worker_lock(&item_clone.id).lock_owned().await),
            };
            if *cancel_rx.borrow() || !is_download_present(&core_clone.downloads, &item_clone.id) {
                let _ = remove_cancel_if_gen(&core_clone.dl_cancels, &item_clone.id, run_gen);
                return;
            }
            match preview_kind {
                LinkKind::ImageGallery { images, .. } => {
                    run_gallery_download(
                        &core_clone,
                        item_clone,
                        dl_dir,
                        Some(images),
                        run_gen,
                        cancel_rx,
                    )
                    .await;
                }
                LinkKind::Ugoira {
                    zip_url,
                    referer,
                    frames,
                    ..
                } => {
                    run_ugoira_download(
                        &core_clone,
                        item_clone,
                        dl_dir,
                        Some((zip_url, referer, frames)),
                        run_gen,
                        cancel_rx,
                    )
                    .await;
                }
                _ if engine == "Rust HTTP" => {
                    set_dl_speed_limit_kbs(crate::state::lock_unpoison(&core_clone.config).dl_speed_limit_kbs);
                    run_http_download(
                        core_clone.events.clone(),
                        core_clone.download_client_h1.clone(),
                        Arc::clone(&core_clone.downloads),
                        Arc::clone(&core_clone.dl_cancels),
                        Arc::clone(&core_clone.dl_runtime),
                        Arc::clone(&core_clone.persist_lock),
                        core_clone.app_data_dir.clone(),
                        item_clone,
                        dl_dir,
                        false,
                        known_probe,
                        run_gen,
                        cancel_rx,
                    )
                    .await;
                }
                _ => {
                    run_ytdlp_download(&core_clone, item_clone, dl_dir, run_gen, cancel_rx).await;
                }
            }
            persist_downloads(&core_clone);
            pump_download_queue(&core_clone);
        });
    }

    Ok(item)
}

fn is_manifest_url(raw: &str) -> bool {
    if let Ok(u) = Url::parse(raw) {
        let p = u.path().to_ascii_lowercase();
        return p.ends_with(".m3u8") || p.ends_with(".mpd");
    }
    let lower = raw.to_ascii_lowercase();
    lower.contains(".m3u8") || lower.contains(".mpd")
}

pub fn decide_engine_from_probe(
    url: &str,
    format: &str,
    playlist: bool,
    probe: Option<&ProbeResult>,
) -> Result<&'static str, String> {
    if format == "Direct HTTP" || format.starts_with("Image ·") {
        return Ok("Rust HTTP");
    }
    if format.starts_with("Ugoira ·") {
        return Ok("Pixiv Ugoira");
    }
    if playlist || format.starts_with("Video") || format.starts_with("Audio") {
        return Ok("yt-dlp");
    }
    if is_manifest_url(url) {
        return Ok("yt-dlp");
    }
    if let Some(p) = probe {
        if p.status == 401 {
            let has_ck = active_cookies_path_existing()
                .as_deref()
                .is_some_and(|ck| has_auth_cookie_for_url(ck, url));
            return Err(signin_required_message(url, has_ck));
        }
        let ct = p.content_type.to_ascii_lowercase();
        if ct.contains("mpegurl") || ct.contains("dash+xml") {
            return Ok("yt-dlp");
        }
        if p.content_disposition
            .as_deref()
            .map(|cd| cd.to_ascii_lowercase().contains("attachment"))
            .unwrap_or(false)
        {
            return Ok("Rust HTTP");
        }
        if (200..300).contains(&p.status)
            && !ct.is_empty()
            && !ct.contains("text/html")
            && !ct.contains("xhtml")
        {
            return Ok("Rust HTTP");
        }
    }
    Ok("yt-dlp")
}

/// Strips the per-video ` (~142 MB)` size estimate so saved quality preferences
/// match across videos and container switches.
pub fn normalize_quality_pref(label: &str) -> String {
    match label.find(" (~") {
        Some(idx) => label[..idx].trim().to_string(),
        None => label.trim().to_string(),
    }
}

/// Finds the best matching quality option in `opts` for a saved preference string.
pub fn match_quality_pref(opts: &[String], saved: &str) -> Option<String> {
    if opts.is_empty() {
        return None;
    }
    let want = normalize_quality_pref(saved);
    if want.is_empty() {
        return None;
    }
    // 1) Exact match (ignoring size suffix)
    if let Some(m) = opts.iter().find(|o| normalize_quality_pref(o).eq_ignore_ascii_case(&want)) {
        return Some(m.clone());
    }
    // 2) Match height (e.g. "1080p60" matches "1080p (~42 MB)" or highest <= wanted height)
    let parse_h = |s: &str| -> Option<u32> {
        let base = normalize_quality_pref(s);
        let digits: String = base.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse::<u32>().ok().filter(|&h| h >= 144)
    };
    if let Some(want_h) = parse_h(&want) {
        if let Some(m) = opts.iter().find(|o| parse_h(o) == Some(want_h)) {
            return Some(m.clone());
        }
        if let Some(m) = opts
            .iter()
            .filter_map(|o| parse_h(o).filter(|&h| h <= want_h).map(|h| (h, o)))
            .max_by_key(|(h, _)| *h)
            .map(|(_, o)| o.clone())
        {
            return Some(m);
        }
    }
    None
}

/// Removes raw query-string URLs (signed CDN tokens) from error messages before surfacing to UI.
fn strip_url_tokens(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for word in raw.split_whitespace() {
        if word.contains("http://") || word.contains("https://") {
            if let Some(q) = word.find('?') {
                out.push_str(&word[..q]);
                out.push_str("?...");
            } else {
                out.push_str(word);
            }
        } else {
            out.push_str(word);
        }
        out.push(' ');
    }
    out.trim_end().to_string()
}

pub fn classify_ytdlp_error_for_url(
    url: &str,
    raw: &str,
    has_ffmpeg: bool,
    has_cookies: bool,
) -> String {
    let lower = raw.to_ascii_lowercase();
    const PRIVATE_MARKERS: &[&str] = &[
        "private video",
        "sign in",
        "login required",
        "cookies",
        "members-only",
        "http error 401",
        "account is private",
        "age-restricted",
        "drm",
        "subscribers only",
        "only available for registered",
    ];
    if PRIVATE_MARKERS.iter().any(|m| lower.contains(m)) {
        return signin_required_message(url, has_cookies);
    }
    if lower.contains("is not a video") || lower.contains("no video could be found") {
        return "This post contains images rather than a video (could not fetch photo metadata).".into();
    }
    if lower.contains("unsupported url")
        || lower.contains("no video formats found")
        || lower.contains("unable to extract")
    {
        return "No downloadable file or media found at this URL.".into();
    }
    if !has_ffmpeg && lower.contains("requested format is not available") {
        return "Video requires FFmpeg to merge video+audio. Install FFmpeg to enable.".into();
    }
    if raw.trim().is_empty() {
        "yt-dlp download failed".into()
    } else {
        strip_url_tokens(raw)
    }
}

pub fn classify_ytdlp_error_with_auth(raw: &str, has_ffmpeg: bool, has_cookies: bool) -> String {
    classify_ytdlp_error_for_url("", raw, has_ffmpeg, has_cookies)
}

pub fn classify_ytdlp_error(raw: &str, has_ffmpeg: bool) -> String {
    classify_ytdlp_error_with_auth(raw, has_ffmpeg, false)
}

pub fn choose_http_conns(total_bytes: u64, requested_threads: u8) -> usize {
    let max_by_size = (total_bytes / MIN_CHUNK_BYTES).max(1) as usize;
    let target = match requested_threads {
        8 | 16 | 32 => requested_threads as usize,
        _ => {
            if total_bytes < MIN_MULTIPART_BYTES {
                1
            } else if total_bytes < 4 * 1024 * 1024 {
                4
            } else if total_bytes < 16 * 1024 * 1024 {
                8
            } else if total_bytes < 128 * 1024 * 1024 {
                16
            } else {
                24
            }
        }
    };
    target.min(max_by_size).max(1)
}

pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').to_string();
    if trimmed.is_empty() {
        return "download.bin".into();
    }
    let (raw_stem, ext) = match trimmed.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() && e.len() < 12 => (s, Some(e)),
        _ => (trimmed.as_str(), None),
    };
    let mut stem = if raw_stem.len() > 120 || trimmed.len() > 140 {
        let max_bytes = 120usize;
        let mut out = String::new();
        for ch in raw_stem.chars() {
            if out.len() + ch.len_utf8() > max_bytes {
                break;
            }
            out.push(ch);
        }
        out.trim().trim_matches('.').to_string()
    } else {
        raw_stem.to_string()
    };
    if stem.is_empty() {
        stem = "download".into();
    }
    if is_windows_reserved_name(&stem) {
        stem = format!("_{}", stem);
    }
    match ext {
        Some(e) => format!("{}.{}", stem, e),
        None => stem,
    }
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(val) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(val);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn filename_from_url(raw: &str) -> String {
    if let Ok(u) = Url::parse(raw) {
        if let Some(seg) = u.path_segments().and_then(|mut s| s.rfind(|p| !p.is_empty())) {
            let decoded = percent_decode_utf8(seg);
            let clean = sanitize_filename(&decoded);
            if !clean.is_empty() && clean != "download.bin" {
                return clean;
            }
        }
    }
    "download.bin".into()
}

fn split_cd_params(header_val: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, ch) in header_val.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ';' if !in_quotes => {
                parts.push(&header_val[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&header_val[start..]);
    parts
}

fn parse_content_disposition_filename(header_val: &str) -> Option<String> {
    let mut star_name: Option<String> = None;
    let mut plain_name: Option<String> = None;
    for part in split_cd_params(header_val) {
        let trimmed = part.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("filename*=") {
            let val = trimmed[10..].trim().trim_matches('"');
            let encoded = val
                .find('\'')
                .and_then(|first| val[first + 1..].find('\'').map(|second| &val[first + 1 + second + 1..]))
                .unwrap_or(val);
            let decoded = percent_decode_utf8(encoded);
            if !decoded.trim().is_empty() {
                star_name = Some(sanitize_filename(&decoded));
            }
        } else if lower.starts_with("filename=") && plain_name.is_none() {
            let val = trimmed[9..].trim().trim_matches('"');
            if !val.trim().is_empty() {
                plain_name = Some(sanitize_filename(val));
            }
        }
    }
    star_name.or(plain_name)
}

static RESERVED_DL_PATHS: std::sync::LazyLock<Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

struct DlPathReservation(String);

impl Drop for DlPathReservation {
    fn drop(&mut self) {
        crate::state::lock_unpoison(&RESERVED_DL_PATHS).remove(&self.0);
    }
}

fn dl_path_key(p: &Path) -> String {
    p.to_string_lossy().to_ascii_lowercase()
}

fn unique_path_reserved(dir: &Path, filename: &str) -> (PathBuf, DlPathReservation) {
    let mut reserved = crate::state::lock_unpoison(&RESERVED_DL_PATHS);
    let is_free = |cand: &Path| {
        let key = dl_path_key(cand);
        !reserved.contains(&key)
            && !cand.exists()
            && !PathBuf::from(format!("{}.part", cand.display())).exists()
    };
    let candidate = dir.join(filename);
    if is_free(&candidate) {
        let key = dl_path_key(&candidate);
        reserved.insert(key.clone());
        return (candidate, DlPathReservation(key));
    }
    let p = Path::new(filename);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("download");
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
    for i in 1..1000 {
        let next = if ext.is_empty() {
            dir.join(format!("{} ({})", stem, i))
        } else {
            dir.join(format!("{} ({}).{}", stem, i, ext))
        };
        if is_free(&next) {
            let key = dl_path_key(&next);
            reserved.insert(key.clone());
            return (next, DlPathReservation(key));
        }
    }
    let fallback = dir.join(format!("{}_{}", Uuid::new_v4(), filename));
    let key = dl_path_key(&fallback);
    reserved.insert(key.clone());
    (fallback, DlPathReservation(key))
}

fn is_ytdlp_temp_track(name_lower: &str, stem_lower: Option<&str>) -> bool {
    if let Some(stem) = stem_lower {
        if !name_lower
            .strip_prefix(stem)
            .is_some_and(|rest| rest.starts_with('.'))
        {
            return false;
        }
    }
    if name_lower.contains(".part") || name_lower.ends_with(".ytdl") || name_lower.contains(".temp.") {
        return true;
    }
    // Only match yt-dlp sidecar extensions when there is a format/lang middle tag (e.g. `video.en.vtt` or `video.f137.mp4`),
    // never bare `<stem>.jpg` / `<stem>.png` / `<stem>.srt` that may be an unrelated user file in the same folder.
    let mut parts = name_lower.rsplit('.');
    let Some(ext) = parts.next() else {
        return false;
    };
    let Some(penult) = parts.next() else {
        return false;
    };
    if ext.is_empty() || parts.next().is_none() {
        return false;
    }
    let _ = stem_lower;
    if let Some(rest) = penult.strip_prefix('f') {
        let ok_len = (1..=24).contains(&rest.len());
        let ok_chars = rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        let ok_prefix = rest.bytes().next().is_some_and(|b| b.is_ascii_digit())
            || rest.starts_with("hls")
            || rest.starts_with("dash");
        return ok_len && ok_chars && ok_prefix;
    }
    false
}

/// Returns a strong validator suitable for RFC 9110 `If-Range` (skips weak `W/"..."` ETags).
fn strong_if_range(etag: Option<&str>, last_modified: Option<&str>) -> Option<String> {
    if let Some(tag) = etag.map(str::trim).filter(|s| !s.is_empty()) {
        if !tag.starts_with("W/") && !tag.starts_with("w/") {
            return Some(tag.to_string());
        }
    }
    last_modified
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

fn emit_update(app: &EventTx, item: &DownloadItem) {
    let _ = app.send(CoreEvent::DownloadUpdated(item.clone()));
}

fn update_item_and_emit(
    app: &EventTx,
    downloads: &Arc<Mutex<Vec<DownloadItem>>>,
    id: &str,
    mutate: impl FnOnce(&mut DownloadItem),
) {
    let snapshot = {
        let mut guard = crate::state::lock_unpoison(downloads);
        if let Some(item) = guard.iter_mut().find(|d| d.id == id) {
            mutate(item);
            Some(item.clone())
        } else {
            None
        }
    };
    if let Some(item) = snapshot {
        emit_update(app, &item);
    }
}

#[cfg(test)]
fn parse_human_size(raw: &str) -> Option<u64> {
    let s = raw.trim().replace('~', "");
    let s = s.trim().trim_end_matches("/s").trim();
    if s.is_empty() || s == "N/A" || s == "Unknown" {
        return None;
    }
    let split = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let num: f64 = s[..split].trim().parse().ok()?;
    let unit = s[split..].trim().to_ascii_lowercase();
    let mult = match unit.as_str() {
        "b" | "" => 1.0,
        "kb" => 1_000.0,
        "kib" => 1_024.0,
        "mb" => 1_000_000.0,
        "mib" => 1_048_576.0,
        "gb" => 1_000_000_000.0,
        "gib" => 1_073_741_824.0,
        _ => 1.0,
    };
    Some((num * mult) as u64)
}

pub fn list_downloads(core: &Arc<AppCore>) -> Vec<DownloadItem> {
    crate::state::lock_unpoison(&core.downloads).clone()
}

pub fn pump_download_queue(core: &Arc<AppCore>) {
    let to_start: Vec<(DownloadItem, u64, watch::Receiver<bool>)> = {
        let mut started = Vec::new();
        let mut guard = crate::state::lock_unpoison(&core.downloads);
        let max_conc = max_concurrent_downloads(core);
        let mut active = guard.iter().filter(|d| d.status == "active").count();
        if active >= max_conc {
            return;
        }
        // New items are inserted at index 0, so scan in reverse for FIFO order.
        for item in guard.iter_mut().rev() {
            if active >= max_conc {
                break;
            }
            if item.status == "queued" {
                item.status = "active".into();
                item.error = None;
                let (run_gen, cancel_rx) = insert_cancel_entry(&core.dl_cancels, item.id.clone());
                emit_update(&core.events, item);
                started.push((item.clone(), run_gen, cancel_rx));
                active += 1;
            }
        }
        started
    };

    if !to_start.is_empty() {
        persist_downloads(core);
        for (item, run_gen, cancel_rx) in to_start {
            let is_resume = crate::state::lock_unpoison(&core.dl_runtime).contains_key(&item.id)
                || !item.file_path.is_empty();
            let active_guard = ActiveDlGuard::enter();
            let core_clone = Arc::clone(core);
            tokio::spawn(run_download_dispatch(
                core_clone,
                item,
                is_resume,
                run_gen,
                cancel_rx,
                active_guard,
            ));
        }
    }
}

pub fn pause_all_downloads(core: &Arc<AppCore>) {
    let (to_pause, txs) = {
        let mut guard = crate::state::lock_unpoison(&core.downloads);
        let mut paused = Vec::new();
        for item in guard.iter_mut() {
            if item.status == "active" || item.status == "queued" {
                item.status = "paused".into();
                item.speed_bps = 0.0;
                item.stage = None;
                paused.push(item.clone());
            }
        }
        let txs: Vec<_> = crate::state::lock_unpoison(&core.dl_cancels)
            .values()
            .map(|(_, tx)| tx.clone())
            .collect();
        (paused, txs)
    };
    for tx in txs {
        let _ = tx.send(true);
    }
    for item in &to_pause {
        remove_shutdown_auto_resume_id(&core.app_data_dir, &item.id);
        emit_update(&core.events, item);
    }
    if !to_pause.is_empty() {
        persist_downloads(core);
    }
}

pub fn resume_all_downloads(core: &Arc<AppCore>) {
    let changed = {
        let mut guard = crate::state::lock_unpoison(&core.downloads);
        let mut items = Vec::new();
        for item in guard.iter_mut() {
            if item.status == "paused" {
                item.status = "queued".into();
                item.error = None;
                item.speed_bps = 0.0;
                item.stage = None;
                items.push(item.clone());
            }
        }
        items
    };
    for item in &changed {
        remove_shutdown_auto_resume_id(&core.app_data_dir, &item.id);
        emit_update(&core.events, item);
    }
    if !changed.is_empty() {
        persist_downloads(core);
        pump_download_queue(core);
    }
}

pub fn retry_failed_downloads(core: &Arc<AppCore>) {
    let changed = {
        let mut guard = crate::state::lock_unpoison(&core.downloads);
        let mut items = Vec::new();
        for item in guard.iter_mut() {
            if item.status == "error" {
                item.status = "queued".into();
                item.error = None;
                item.speed_bps = 0.0;
                item.stage = None;
                items.push(item.clone());
            }
        }
        items
    };
    for item in &changed {
        emit_update(&core.events, item);
    }
    if !changed.is_empty() {
        persist_downloads(core);
        pump_download_queue(core);
    }
}

pub fn pause_download(core: &Arc<AppCore>, id: &str) -> Result<(), String> {
    remove_shutdown_auto_resume_id(&core.app_data_dir, id);
    // Signal without removing so the exiting worker owns cleanup and persists final state.
    if let Some((_, tx)) = crate::state::lock_unpoison(&core.dl_cancels).get(id) {
        let _ = tx.send(true);
    }
    let snapshot = {
        let mut guard = crate::state::lock_unpoison(&core.downloads);
        guard.iter_mut().find(|d| d.id == id).and_then(|item| {
            if item.status == "active" || item.status == "queued" {
                item.status = "paused".into();
                item.speed_bps = 0.0;
                item.stage = None;
                Some(item.clone())
            } else {
                None
            }
        })
    };
    if let Some(item) = snapshot {
        emit_update(&core.events, &item);
        persist_downloads(core);
        pump_download_queue(core);
    }
    Ok(())
}

pub fn decode_square_thumbnail(bytes: &[u8], side: u32) -> Result<(u32, u32, Vec<u8>), String> {
    let img = image::load_from_memory(bytes).map_err(|e| format!("Invalid thumbnail image: {}", e))?;
    let rgba = img
        .resize_to_fill(side.max(1), side.max(1), image::imageops::FilterType::Triangle)
        .to_rgba8();
    Ok((rgba.width(), rgba.height(), rgba.into_raw()))
}

pub async fn fetch_gallery_thumbnail(
    client: reqwest::Client,
    url: String,
    referer: Option<String>,
    cancel: Arc<AtomicBool>,
) -> Result<(u32, u32, Vec<u8>), String> {
    if cancel.load(std::sync::atomic::Ordering::Acquire) {
        return Err("Cancelled".into());
    }
    let req = apply_extra_headers(
        client.get(&url).timeout(Duration::from_secs(12)),
        &url,
        referer.as_deref(),
    );
    let resp = req
        .send()
        .await
        .map_err(|e| format!("Thumbnail request failed: {}", e))?;
    if !resp.status().is_success() {
        return Err(format!("Thumbnail HTTP {}", resp.status()));
    }
    const MAX_THUMB_BYTES: usize = 12 * 1024 * 1024;
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Err("Cancelled".into());
        }
        let bytes = chunk.map_err(|e| format!("Thumbnail stream failed: {}", e))?;
        if buf.len() + bytes.len() > MAX_THUMB_BYTES {
            return Err("Thumbnail too large".into());
        }
        buf.extend_from_slice(&bytes);
    }
    if cancel.load(std::sync::atomic::Ordering::Acquire) {
        return Err("Cancelled".into());
    }
    tokio::task::spawn_blocking(move || decode_square_thumbnail(&buf, 260))
        .await
        .map_err(|e| e.to_string())?
}

pub async fn start_single_gallery_image_download(
    core: Arc<AppCore>,
    img: GalleryImage,
    format: String,
) -> Result<DownloadItem, String> {
    let clean_name = sanitize_filename(&img.filename);
    let probe = ProbeResult {
        final_url: img.url.clone(),
        status: 200,
        content_type: String::new(),
        content_disposition: Some(format!("attachment; filename=\"{}\"", clean_name)),
        total_bytes: 0,
        accept_ranges: false,
        etag: None,
        last_modified: None,
    };
    start_download_from_preview(
        core,
        LinkPreview {
            url: img.url,
            kind: LinkKind::DirectFile {
                filename: clean_name,
                total_bytes: 0,
                accept_ranges: false,
                is_image: true,
            },
            probe: Some(probe),
        },
        format,
        false,
        0,
    )
    .await
}

pub async fn resume_download(core: Arc<AppCore>, id: String) -> Result<(), String> {
    remove_shutdown_auto_resume_id(&core.app_data_dir, &id);
    let (item, is_resume, cancel_rx_opt) = {
        let mut guard = crate::state::lock_unpoison(&core.downloads);
        let can_start = guard.iter().filter(|d| d.status == "active").count()
            < max_concurrent_downloads(&core);
        let Some(found) = guard.iter_mut().find(|d| d.id == id) else {
            return Err("Download item not found".into());
        };
        if found.status == "active" {
            return Ok(());
        }
        let mut resume_mode = true;
        if found.status == "done" {
            let missing_on_disk = !found.file_path.is_empty() && !Path::new(&found.file_path).exists();
            if !missing_on_disk {
                return Ok(());
            }
            found.downloaded_bytes = 0;
            found.total_bytes = 0;
            found.progress = 0.0;
            found.file_path.clear();
            resume_mode = false;
        }
        found.status = if can_start { "active" } else { "queued" }.into();
        found.error = None;
        found.speed_bps = 0.0;
        found.stage = None;
        let rx = if can_start {
            Some(insert_cancel_entry(&core.dl_cancels, id.clone()))
        } else {
            None
        };
        (found.clone(), resume_mode, rx)
    };

    emit_update(&core.events, &item);
    persist_downloads(&core);
    if let Some((run_gen, cancel_rx)) = cancel_rx_opt {
        let active_guard = ActiveDlGuard::enter();
        let core_clone = Arc::clone(&core);
        tokio::spawn(run_download_dispatch(
            core_clone,
            item,
            is_resume,
            run_gen,
            cancel_rx,
            active_guard,
        ));
    }
    Ok(())
}

pub fn remove_download(core: &Arc<AppCore>, id: &str) -> Result<(), String> {
    remove_shutdown_auto_resume_id(&core.app_data_dir, id);
    if let Some((_, tx)) = crate::state::lock_unpoison(&core.dl_cancels).remove(id) {
        let _ = tx.send(true);
    }
    let old_lock = take_dl_worker_lock(id);
    let rt_part = crate::state::lock_unpoison(&core.dl_runtime).remove(id).map(|rt| rt.part_path);
    let removed_item = {
        let mut guard = crate::state::lock_unpoison(&core.downloads);
        let pos = guard.iter().position(|d| d.id == id);
        pos.map(|idx| guard.remove(idx))
    };
    let cleanup_info = removed_item.map(|item| {
        let is_ytdlp = item.engine.starts_with("yt-dlp")
            || item.playlist
            || item.format.starts_with("Video")
            || item.format.starts_with("Audio");
        let is_done = item.status == "done";
        (is_ytdlp, item.playlist, is_done, item.file_path)
    });
    let fallback_dir = PathBuf::from(crate::state::lock_unpoison(&core.config).download_dir.clone());
    if rt_part.is_some()
        || old_lock.is_some()
        || cleanup_info
            .as_ref()
            .map(|(_, _, _, fp)| !fp.is_empty())
            .unwrap_or(false)
    {
        std::thread::spawn(move || {
            // Wait for any active worker for this ID to release file handles before cleanup.
            let _guard = old_lock.as_ref().map(|l| l.blocking_lock());
            for attempt in 0..3 {
                if attempt > 0 {
                    std::thread::sleep(Duration::from_millis(400));
                }
                if let Some(ref p) = rt_part {
                    let _ = fs::remove_file(p);
                }
                if let Some((is_ytdlp, is_playlist, is_done, ref fp)) = cleanup_info {
                    if is_ytdlp && !is_done && !fp.is_empty() && fp != "NA" {
                        let dest = PathBuf::from(fp);
                        if is_playlist || dest.is_dir() {
                            if let Ok(entries) = fs::read_dir(&dest) {
                                for entry in entries.flatten() {
                                    let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                                    if is_ytdlp_temp_track(&name, None) {
                                        let _ = fs::remove_file(entry.path());
                                    }
                                }
                            }
                        } else {
                            let parent = dest.parent().unwrap_or(fallback_dir.as_path());
                            if let Some(stem) = dest.file_stem().and_then(|s| s.to_str()) {
                                let stem_lower = stem.to_ascii_lowercase();
                                if !stem_lower.is_empty() {
                                    if let Ok(entries) = fs::read_dir(parent) {
                                        for entry in entries.flatten() {
                                            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                                            if is_ytdlp_temp_track(&name, Some(&stem_lower)) {
                                                let _ = fs::remove_file(entry.path());
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });
    }
    persist_downloads(core);
    pump_download_queue(core);
    Ok(())
}

pub fn clear_done_downloads(core: &Arc<AppCore>) {
    crate::state::lock_unpoison(&core.downloads).retain(|d| d.status != "done");
    persist_downloads(core);
}

pub fn cancel_all_downloads(core: &Arc<AppCore>) {
    // Hold downloads -> dl_cancels together (same order as spawn sites) so no promoted worker escapes cancel.
    let (auto_resume_ids, senders) = {
        let mut guard = crate::state::lock_unpoison(&core.downloads);
        let ids: Vec<String> = guard
            .iter()
            .rev()
            .filter(|item| item.status == "active" || item.status == "queued")
            .map(|item| item.id.clone())
            .collect();
        for item in guard.iter_mut() {
            if item.status == "active" || item.status == "queued" {
                item.status = "paused".into();
                item.speed_bps = 0.0;
                item.stage = None;
            }
        }
        // Signal without draining so exiting HTTP workers still pass remove_cancel_if_gen and persist state.
        let txs: Vec<_> = crate::state::lock_unpoison(&core.dl_cancels)
            .values()
            .map(|(_, tx)| tx.clone())
            .collect();
        (ids, txs)
    };
    merge_shutdown_auto_resume_ids(&core.app_data_dir, auto_resume_ids);
    for tx in senders {
        let _ = tx.send(true);
    }
    persist_downloads(core);
}

pub fn session_cookies_path(core: &AppCore) -> PathBuf {
    core.app_data_dir.join("session_cookies.txt")
}

pub fn webview_profile_dir(core: &AppCore) -> PathBuf {
    core.app_data_dir.join("webview_profile")
}

#[derive(Debug, Clone)]
pub enum SignInOutcome {
    Saved { path: String, count: usize },
    Closed,
}

pub async fn launch_signin_window(
    core: Arc<AppCore>,
    target_url: String,
    dark: bool,
    owner_hwnd: u64,
    lang: String,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<SignInOutcome, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("Failed to locate Hustfy executable: {}", e))?;
    let profile_dir = webview_profile_dir(&core);
    let out_cookies = session_cookies_path(&core);
    let clear_domains_path = pending_clear_domains_path(&core);
    fs::create_dir_all(&profile_dir)
        .map_err(|e| format!("Failed to prepare sign-in profile: {}", e))?;
    let start_url = signin_url_for_link(&target_url);
    if start_url.is_empty() {
        return Err("Invalid sign-in URL.".into());
    }
    let site_name = site_display_name(&target_url);

    let mut cmd = Command::new(&exe);
    cmd.arg("--sign-in")
        .arg(&start_url)
        .arg(&profile_dir)
        .arg(&out_cookies)
        .arg(if dark { "dark" } else { "light" })
        .arg(owner_hwnd.to_string())
        .arg(&site_name)
        .arg(&clear_domains_path)
        .arg(&lang)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());

    let local_job = crate::state::ScopedJob::new();
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to open sign-in popup: {}", e))?;
    crate::state::attach_tokio_child_jobs(&child, local_job.as_ref());

    let stderr_task = child.stderr.take().map(|mut se| {
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut buf = Vec::new();
            let _ = se.read_to_end(&mut buf).await;
            buf
        })
    });
    let wait_res = tokio::select! {
        res = child.wait() => Some(res),
        _ = cancel_rx.changed() => {
            if *cancel_rx.borrow() {
                #[cfg(windows)]
                if let Some(pid) = child.id() {
                    send_wm_close_to_pid(pid);
                }
                if tokio::time::timeout(Duration::from_millis(1500), child.wait())
                    .await
                    .is_err()
                {
                    let _ = child.kill().await;
                }
                if let Some(t) = stderr_task {
                    t.abort();
                }
                drop(local_job);
                return Ok(SignInOutcome::Closed);
            }
            Some(child.wait().await)
        }
    };
    let status = wait_res
        .unwrap()
        .map_err(|e| format!("Sign-in popup failed: {}", e))?;
    let stderr_buf = match stderr_task {
        Some(t) => tokio::time::timeout(Duration::from_secs(2), t)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default(),
        None => Vec::new(),
    };
    drop(local_job);

    match status.code() {
        Some(2) => {
            sign_out_session(&core);
            return Ok(SignInOutcome::Closed);
        }
        Some(3) => {
            return Ok(SignInOutcome::Closed);
        }
        Some(0) => {}
        _ => {
            let stderr = String::from_utf8_lossy(&stderr_buf);
            let msg = stderr
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("Sign-in popup could not start (make sure Microsoft Edge WebView2 Runtime is installed).");
            return Err(msg.trim().to_string());
        }
    }

    if out_cookies.is_file() {
        let core_c = Arc::clone(&core);
        let out_c = out_cookies.clone();
        let val_res = tokio::task::spawn_blocking(move || -> Result<Option<(String, usize)>, String> {
            let _op = crate::state::lock_unpoison(&COOKIE_OP_LOCK);
            let Ok(count) = validate_cookies_file(&out_c) else {
                return Ok(None);
            };
            let out_str = out_c.to_string_lossy().to_string();
            let mut cfg = crate::state::lock_unpoison(&core_c.config);
            cfg.cookies_file = Some(out_str.clone());
            core_c.save_config(&cfg)?;
            drop(cfg);
            set_active_cookies_path(Some(out_c));
            Ok(Some((out_str, count)))
        })
        .await
        .map_err(|e| e.to_string())??;
        if let Some((path, count)) = val_res {
            return Ok(SignInOutcome::Saved { path, count });
        }
    }
    Ok(SignInOutcome::Closed)
}

pub fn sign_out_session(core: &AppCore) {
    let _op = crate::state::lock_unpoison(&COOKIE_OP_LOCK);
    clear_cookies_file(core);
    let _ = fs::remove_file(session_cookies_path(core));
    let profile = webview_profile_dir(core);
    let mut removed = !profile.exists();
    for attempt in 0..6 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(120));
        }
        if !profile.exists() || fs::remove_dir_all(&profile).is_ok() {
            removed = true;
            break;
        }
    }
    if !removed {
        append_pending_clear_domains(core, &["*".to_string()]);
    } else {
        let _ = fs::remove_file(pending_clear_domains_path(core));
    }
}

pub fn clear_cookies_file(core: &AppCore) {
    let mut cfg = crate::state::lock_unpoison(&core.config);
    cfg.cookies_file = None;
    let _ = core.save_config(&cfg);
    drop(cfg);
    set_active_cookies_path(None);
}

pub async fn pick_download_dir(core: Arc<AppCore>) -> Result<Option<String>, String> {
    let picked = tokio::task::spawn_blocking(|| {
        rfd::FileDialog::new()
            .set_title("Choose download folder")
            .pick_folder()
    })
    .await
    .map_err(|e| e.to_string())?;

    let Some(folder) = picked else {
        return Ok(None);
    };
    let path_str = folder.to_string_lossy().to_string();
    let mut cfg = crate::state::lock_unpoison(&core.config);
    cfg.download_dir = path_str.clone();
    core.save_config(&cfg)?;
    Ok(Some(path_str))
}

pub fn open_path_in_explorer(path: &str) -> Result<(), String> {
    let p = PathBuf::from(path);
    if p.is_file() {
        let mut cmd = std::process::Command::new("explorer.exe");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let clean = p.to_string_lossy().replace('"', "");
            cmd.raw_arg(format!("/select,\"{}\"", clean));
        }
        #[cfg(not(windows))]
        cmd.arg("/select,").arg(&p);
        cmd.spawn().map_err(|e| e.to_string())?;
        return Ok(());
    }
    if p.is_dir() {
        let mut cmd = std::process::Command::new("explorer.exe");
        cmd.arg(&p);
        cmd.spawn().map_err(|e| e.to_string())?;
        return Ok(());
    }
    if let Some(parent) = p.parent().filter(|d| d.is_dir()) {
        let mut cmd = std::process::Command::new("explorer.exe");
        cmd.arg(parent);
        cmd.spawn().map_err(|e| e.to_string())?;
        return Ok(());
    }
    Err("File was moved or deleted".into())
}

pub fn is_safe_direct_open_path(path: &str) -> bool {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    !matches!(
        ext.as_deref(),
        Some(
            "exe"
                | "msi"
                | "msp"
                | "bat"
                | "cmd"
                | "ps1"
                | "psm1"
                | "psd1"
                | "vbs"
                | "vbe"
                | "js"
                | "jse"
                | "wsf"
                | "wsh"
                | "scr"
                | "com"
                | "pif"
                | "hta"
                | "cpl"
                | "msc"
                | "reg"
                | "lnk"
                | "inf"
                | "dll"
                | "sys"
                | "drv"
                | "ocx"
                | "jar"
                | "sh"
        )
    )
}

pub fn open_file_default(path: &str) -> Result<(), String> {
    let p = Path::new(path);
    if !p.is_file() {
        return Err("File was moved or deleted".into());
    }
    if !is_safe_direct_open_path(path) {
        return open_path_in_explorer(path);
    }
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        const SW_SHOWNORMAL: i32 = 1;
        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(
                hwnd: *mut c_void,
                lp_operation: *const u16,
                lp_file: *const u16,
                lp_parameters: *const u16,
                lp_directory: *const u16,
                n_show_cmd: i32,
            ) -> isize;
        }
        let op: Vec<u16> = "open\0".encode_utf16().collect();
        let file: Vec<u16> = p
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let ret = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if ret <= 32 {
            return Err(format!("Failed to open file (code {})", ret));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open")
            .arg(p)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

fn decode_lossy_line(buf: &[u8]) -> String {
    let s = String::from_utf8_lossy(buf);
    s.trim_end_matches(&['\r', '\n'][..]).to_string()
}

fn probe_from_response(resp: &reqwest::Response) -> ProbeResult {
    let headers = resp.headers();
    let status = resp.status().as_u16();
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let content_disposition = headers
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let mut accept_ranges = headers
        .get(ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.eq_ignore_ascii_case("bytes"))
        .unwrap_or(false);
    let mut total_bytes = 0u64;
    if resp.status() == StatusCode::PARTIAL_CONTENT {
        accept_ranges = true;
        if let Some(cr) = headers.get(CONTENT_RANGE).and_then(|v| v.to_str().ok()) {
            if let Some(total_str) = cr.split('/').nth(1) {
                total_bytes = total_str.trim().parse().unwrap_or(0);
            }
        }
    } else if let Some(len) = headers.get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()) {
        total_bytes = len.parse().unwrap_or(0);
    }

    let etag = headers
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let last_modified = headers
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    ProbeResult {
        final_url: resp.url().to_string(),
        status,
        content_type,
        content_disposition,
        total_bytes,
        accept_ranges,
        etag,
        last_modified,
    }
}

async fn probe_url(client: &reqwest::Client, url: &str) -> Option<ProbeResult> {
    let mut head_res = None;
    let head_req = apply_extra_headers(
        client
            .head(url)
            .header(ACCEPT_ENCODING, "identity")
            .timeout(Duration::from_secs(6)),
        url,
        None,
    );
    if let Ok(resp) = head_req.send().await {
        let p = probe_from_response(&resp);
        let ct = p.content_type.to_ascii_lowercase();
        let is_attachment = p
            .content_disposition
            .as_deref()
            .is_some_and(|cd| cd.to_ascii_lowercase().contains("attachment"));
        if (200..300).contains(&p.status)
            && !ct.is_empty()
            && ((ct.contains("text/html") && !is_attachment)
                || (p.total_bytes > 0
                    && (p.accept_ranges || p.total_bytes < MIN_MULTIPART_BYTES)))
        {
            return Some(p);
        }
        if (200..300).contains(&p.status) {
            head_res = Some(p);
        }
    }

    let get_req = apply_extra_headers(
        client
            .get(url)
            .header(ACCEPT_ENCODING, "identity")
            .header(RANGE, "bytes=0-0")
            .timeout(Duration::from_secs(6)),
        url,
        None,
    );
    if let Ok(resp) = get_req.send().await {
        let p = probe_from_response(&resp);
        drop(resp);
        if (200..300).contains(&p.status) || p.status == 401 || head_res.is_none() {
            return Some(p);
        }
    }

    head_res
}

fn dispatch_engine_shortcut(item: &DownloadItem) -> Option<&'static str> {
    if item.engine.starts_with("Image Gallery") || parse_tiktok_url(&item.url) == Some(true) {
        Some("Image Gallery")
    } else if item.engine == "Pixiv Ugoira"
        || item.engine.starts_with("Encoding ")
        || item.format.starts_with("Ugoira ·")
    {
        Some("Pixiv Ugoira")
    } else if parse_pixiv_artwork_id(&item.url).is_some() {
        Some("Pixiv Auto")
    } else {
        None
    }
}

async fn run_download_dispatch(
    core: Arc<AppCore>,
    mut item: DownloadItem,
    is_resume: bool,
    run_gen: u64,
    mut cancel_rx: watch::Receiver<bool>,
    _active_guard: ActiveDlGuard,
) {
    // Serialize lifecycle per download ID so Pause -> immediate Resume never races on .part files.
    let _worker_guard = WorkerLockGuard {
        id: item.id.clone(),
        guard: Some(get_dl_worker_lock(&item.id).lock_owned().await),
    };
    if *cancel_rx.borrow() || !is_download_present(&core.downloads, &item.id) {
        let _ = remove_cancel_if_gen(&core.dl_cancels, &item.id, run_gen);
        return;
    }

    let dl_dir = PathBuf::from(crate::state::lock_unpoison(&core.config).download_dir.clone());
    let mut initial_probe = None;

    let engine = if let Some(shortcut) = dispatch_engine_shortcut(&item) {
        shortcut
    } else if is_gdrive_url(&item.url) || is_mediafire_url(&item.url) || is_onedrive_url(&item.url) {
        if *cancel_rx.borrow() || !is_download_present(&core.downloads, &item.id) {
            if remove_cancel_if_gen(&core.dl_cancels, &item.id, run_gen)
                && is_download_present(&core.downloads, &item.id)
            {
                update_item_and_emit(&core.events, &core.downloads, &item.id, |d| {
                    d.status = "paused".into();
                    d.speed_bps = 0.0;
                });
                persist_downloads(&core);
            }
            pump_download_queue(&core);
            return;
        }
        let cloud_fut = async {
            if is_gdrive_url(&item.url) {
                resolve_gdrive_direct(&core.download_client, &item.url).await
            } else if is_mediafire_url(&item.url) {
                resolve_mediafire_direct(&core.download_client, &item.url).await
            } else {
                resolve_onedrive_direct(&core.download_client, &item.url).await
            }
        };
        let cloud_res = tokio::select! {
            _ = cancel_rx.changed() => {
                if remove_cancel_if_gen(&core.dl_cancels, &item.id, run_gen) && is_download_present(&core.downloads, &item.id) {
                    update_item_and_emit(&core.events, &core.downloads, &item.id, |d| {
                        d.status = "paused".into();
                        d.speed_bps = 0.0;
                    });
                    persist_downloads(&core);
                }
                pump_download_queue(&core);
                return;
            }
            r = cloud_fut => r,
        };
        match cloud_res {
            Ok(Some(p)) if is_valid_cloud_file_probe(&p) => initial_probe = Some(p),
            Ok(Some(_)) => {
                if remove_cancel_if_gen(&core.dl_cancels, &item.id, run_gen) {
                    update_item_and_emit(&core.events, &core.downloads, &item.id, |d| {
                        d.status = "error".into();
                        d.speed_bps = 0.0;
                        d.error = Some("Cloud share link returned an HTML/error page or login prompt instead of a public file.".into());
                    });
                    persist_downloads(&core);
                }
                pump_download_queue(&core);
                return;
            }
            Ok(None) => {
                if remove_cancel_if_gen(&core.dl_cancels, &item.id, run_gen) {
                    update_item_and_emit(&core.events, &core.downloads, &item.id, |d| {
                        d.status = "error".into();
                        d.speed_bps = 0.0;
                        d.error = Some("Cloud share link could not be resolved to a direct public file.".into());
                    });
                    persist_downloads(&core);
                }
                pump_download_queue(&core);
                return;
            }
            Err(err) => {
                if remove_cancel_if_gen(&core.dl_cancels, &item.id, run_gen) {
                    update_item_and_emit(&core.events, &core.downloads, &item.id, |d| {
                        d.status = "error".into();
                        d.speed_bps = 0.0;
                        d.error = Some(err);
                    });
                    persist_downloads(&core);
                }
                pump_download_queue(&core);
                return;
            }
        }
        "Rust HTTP"
    } else if item.engine.starts_with("Rust HTTP")
        || item.format == "Direct HTTP"
        || item.format.starts_with("Image ·")
    {
        "Rust HTTP"
    } else if item.playlist || item.format.starts_with("Video") || item.format.starts_with("Audio") {
        "yt-dlp"
    } else if is_resume && item.engine != "Auto" {
        if item.engine.starts_with("yt-dlp") {
            "yt-dlp"
        } else {
            "Rust HTTP"
        }
    } else {
        if *cancel_rx.borrow() || !is_download_present(&core.downloads, &item.id) {
            if remove_cancel_if_gen(&core.dl_cancels, &item.id, run_gen)
                && is_download_present(&core.downloads, &item.id)
            {
                update_item_and_emit(&core.events, &core.downloads, &item.id, |d| {
                    d.status = "paused".into();
                    d.speed_bps = 0.0;
                });
                persist_downloads(&core);
            }
            pump_download_queue(&core);
            return;
        }
        initial_probe = tokio::select! {
            _ = cancel_rx.changed() => {
                if remove_cancel_if_gen(&core.dl_cancels, &item.id, run_gen) && is_download_present(&core.downloads, &item.id) {
                    update_item_and_emit(&core.events, &core.downloads, &item.id, |d| {
                        d.status = "paused".into();
                        d.speed_bps = 0.0;
                    });
                    persist_downloads(&core);
                }
                pump_download_queue(&core);
                return;
            }
            r = probe_url(&core.download_client, &item.url) => r,
        };
        match decide_engine_from_probe(&item.url, &item.format, item.playlist, initial_probe.as_ref()) {
            Ok(eng) => eng,
            Err(err) => {
                if remove_cancel_if_gen(&core.dl_cancels, &item.id, run_gen) {
                    update_item_and_emit(&core.events, &core.downloads, &item.id, |d| {
                        d.status = "error".into();
                        d.speed_bps = 0.0;
                        d.error = Some(err);
                    });
                    persist_downloads(&core);
                }
                pump_download_queue(&core);
                return;
            }
        }
    };

    if *cancel_rx.borrow() {
        if remove_cancel_if_gen(&core.dl_cancels, &item.id, run_gen) {
            update_item_and_emit(&core.events, &core.downloads, &item.id, |d| {
                d.status = "paused".into();
                d.speed_bps = 0.0;
            });
            persist_downloads(&core);
        }
        pump_download_queue(&core);
        return;
    }

    if engine == "Image Gallery" {
        run_gallery_download(&core, item, dl_dir, None, run_gen, cancel_rx).await;
    } else if engine == "Pixiv Ugoira" {
        run_ugoira_download(&core, item, dl_dir, None, run_gen, cancel_rx).await;
    } else if engine == "Pixiv Auto" {
        let ck = configured_cookies_path(core.as_ref());
        match resolve_pixiv_artwork(&core.download_client, &item.url, ck.as_deref()).await {
            Ok(preview) => match preview.kind {
                LinkKind::ImageGallery { images, .. } => {
                    run_gallery_download(&core, item, dl_dir, Some(images), run_gen, cancel_rx).await;
                }
                LinkKind::Ugoira { zip_url, referer, frames, .. } => {
                    run_ugoira_download(
                        &core,
                        item,
                        dl_dir,
                        Some((zip_url, referer, frames)),
                        run_gen,
                        cancel_rx,
                    )
                    .await;
                }
                _ => {}
            },
            Err(err) => {
                if remove_cancel_if_gen(&core.dl_cancels, &item.id, run_gen) {
                    update_item_and_emit(&core.events, &core.downloads, &item.id, |d| {
                        d.status = "error".into();
                        d.speed_bps = 0.0;
                        d.error = Some(err);
                    });
                }
            }
        }
    } else if engine == "yt-dlp" {
        if item.format == "Auto" {
            item.format = "Video · Best · MP4".into();
            update_item_and_emit(&core.events, &core.downloads, &item.id, |d| {
                d.format = item.format.clone();
            });
        }
        run_ytdlp_download(&core, item, dl_dir, run_gen, cancel_rx).await;
    } else {
        if item.format == "Auto" {
            item.format = "Direct HTTP".into();
            update_item_and_emit(&core.events, &core.downloads, &item.id, |d| {
                d.format = item.format.clone();
            });
        }
        set_dl_speed_limit_kbs(crate::state::lock_unpoison(&core.config).dl_speed_limit_kbs);
        run_http_download(
            core.events.clone(),
            core.download_client_h1.clone(),
            Arc::clone(&core.downloads),
            Arc::clone(&core.dl_cancels),
            Arc::clone(&core.dl_runtime),
            Arc::clone(&core.persist_lock),
            core.app_data_dir.clone(),
            item,
            dl_dir,
            is_resume,
            initial_probe,
            run_gen,
            cancel_rx,
        )
        .await;
    }

    persist_downloads(&core);
    pump_download_queue(&core);
}

async fn run_ytdlp_download(
    core: &Arc<AppCore>,
    item: DownloadItem,
    dl_dir: PathBuf,
    run_gen: u64,
    cancel_rx: watch::Receiver<bool>,
) {
    run_ytdlp_download_inner(core, item, dl_dir, run_gen, cancel_rx, true).await;
}

async fn run_ytdlp_download_inner(
    core: &Arc<AppCore>,
    item: DownloadItem,
    dl_dir: PathBuf,
    run_gen: u64,
    mut cancel_rx: watch::Receiver<bool>,
    allow_subs: bool,
) {
    let app = &core.events;
    let downloads = &core.downloads;
    let cancels = &core.dl_cancels;

    let Some(ytdlp_path) = find_binary("yt-dlp") else {
        if remove_cancel_if_gen(cancels, &item.id, run_gen) {
            update_item_and_emit(app, downloads, &item.id, |d| {
                d.status = "error".into();
                d.error = Some("yt-dlp is missing from Hustfy's tools folder; reinstall Hustfy.".into());
            });
        }
        return;
    };

    let frags = if item.threads == 0 {
        16
    } else {
        item.threads.clamp(4, 32)
    };
    let ffmpeg_path = find_binary("ffmpeg");
    let has_ffmpeg = ffmpeg_path.is_some();
    let parsed_fmt = parse_media_format(&item.format);

    if !has_ffmpeg
        && match parsed_fmt {
            ParsedMediaFormat::Audio { ext, .. } => matches!(ext, "mp3" | "wav" | "flac"),
            ParsedMediaFormat::Video { out_ext, .. } => {
                matches!(out_ext, "mkv" | "mov" | "webm" | "gif")
            }
        }
    {
        if remove_cancel_if_gen(cancels, &item.id, run_gen) {
            update_item_and_emit(app, downloads, &item.id, |d| {
                d.status = "error".into();
                d.error = Some("FFmpeg is required for this format. Install it in Settings → Updates.".into());
            });
        }
        return;
    }

    let _ytdlp_guard = crate::state::YtDlpUseGuard::enter(&core.ytdlp_in_use);
    let base_engine_label = format!("yt-dlp · {} frag", frags);

    update_item_and_emit(app, downloads, &item.id, |d| {
        d.engine = format!("yt-dlp · {} frag", frags);
        if d.title.trim().is_empty() || d.title.starts_with("Preparing ") {
            d.title = format!(
                "Preparing {}",
                Url::parse(&item.url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string))
                    .unwrap_or_else(|| "media".into())
            );
        }
    });
    persist_downloads(core);

    let (speed_limit_kbs, embed_meta, embed_subs) = {
        let cfg = crate::state::lock_unpoison(&core.config);
        (
            cfg.dl_speed_limit_kbs,
            cfg.dl_embed_metadata,
            cfg.dl_embed_subs,
        )
    };
    set_dl_speed_limit_kbs(speed_limit_kbs);
    let cookies_file = configured_cookies_path(core);
    let mut cmd = Command::new(&ytdlp_path);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    cmd.env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8:replace")
        .arg("--encoding")
        .arg("utf-8")
        .arg("--newline")
        .arg("--windows-filenames")
        .arg("--continue")
        .arg("--concurrent-fragments")
        .arg(frags.to_string())
        .arg("--http-chunk-size")
        .arg("10M")
        .arg("--buffer-size")
        .arg("1M")
        .arg("--socket-timeout")
        .arg("15")
        .arg("--file-access-retries")
        .arg("5")
        .arg("--retries")
        .arg("20")
        .arg("--fragment-retries")
        .arg("20")
        .arg("--retry-sleep")
        .arg("exp=1:15")
        .arg("--retry-sleep")
        .arg("fragment:exp=1:15")
        .arg("--retry-sleep")
        .arg("extractor:exp=1:15")
        .arg("-P")
        .arg(&dl_dir);
    if speed_limit_kbs > 0 {
        cmd.arg("--limit-rate").arg(format!("{}K", speed_limit_kbs));
    }
    if ffmpeg_path.is_some() && embed_meta {
        cmd.arg("--embed-metadata");
        let thumb_ok = match parsed_fmt {
            ParsedMediaFormat::Audio { ext, .. } => matches!(ext, "mp3" | "m4a" | "flac"),
            ParsedMediaFormat::Video { out_ext, .. } => matches!(out_ext, "mp4" | "mkv"),
        };
        if thumb_ok {
            cmd.arg("--embed-thumbnail");
        }
    }
    let subs_requested = ffmpeg_path.is_some()
        && embed_subs
        && allow_subs
        && matches!(
            parsed_fmt,
            ParsedMediaFormat::Video {
                out_ext: "mp4" | "mkv" | "webm",
                ..
            }
        );
    if subs_requested {
        cmd.args([
            "--write-subs",
            "--sub-langs",
            "en,vi",
            "--embed-subs",
        ]);
    }
    if let Some(ref ck) = cookies_file {
        cmd.arg("--cookies").arg(ck);
    }
    cmd.arg("--progress")
        .arg("--progress-template")
        .arg("download:HUSTFY|%(progress.downloaded_bytes)s|%(progress.total_bytes,progress.total_bytes_estimate)s|%(progress.speed)s|%(progress.eta)s")
        .arg("--progress-template")
        .arg("postprocess:HUSTFY_PP|%(progress.status)s|%(progress.postprocessor)s")
        .arg("--print")
        .arg("before_dl:HUSTFY_TITLE|%(title)s")
        .arg("--print")
        .arg("before_dl:HUSTFY_DEST|%(filename)s")
        .arg("--print")
        .arg("before_dl:HUSTFY_ITEM|%(playlist_autonumber)s|%(n_entries)s")
        .arg("--print")
        .arg("after_move:HUSTFY_FILE|%(filepath)s");

    if item.playlist {
        cmd.arg("--yes-playlist")
            .arg("--ignore-errors")
            .arg("-o")
            .arg("%(playlist_title,channel|Playlist).40s/%(playlist_index&{} - |)s%(title).72s [%(id)s].%(ext)s");
    } else {
        cmd.arg("--no-playlist")
            .arg("-o")
            .arg("%(title).88s [%(id)s].%(ext)s");
    }

    if let Some(ref ff) = ffmpeg_path {
        if let Some(parent) = ff.parent() {
            cmd.arg("--ffmpeg-location").arg(parent);
        }
        match parsed_fmt {
            ParsedMediaFormat::Audio { ext: "mp3", bitrate } => {
                cmd.args([
                    "-f",
                    "ba/b",
                    "-x",
                    "--audio-format",
                    "mp3",
                    "--audio-quality",
                    bitrate.unwrap_or("320K"),
                ]);
            }
            ParsedMediaFormat::Audio { ext: "m4a", bitrate } => {
                cmd.args([
                    "-f",
                    "ba[ext=m4a]/ba/b",
                    "-x",
                    "--audio-format",
                    "m4a",
                    "--audio-quality",
                    bitrate.unwrap_or("0"),
                ]);
            }
            ParsedMediaFormat::Audio { ext: "wav", .. } => {
                cmd.args([
                    "-f",
                    "ba/b",
                    "-x",
                    "--audio-format",
                    "wav",
                    "--audio-quality",
                    "0",
                ]);
            }
            ParsedMediaFormat::Audio { ext: "flac", .. } => {
                cmd.args([
                    "-f",
                    "ba/b",
                    "-x",
                    "--audio-format",
                    "flac",
                    "--audio-quality",
                    "0",
                ]);
            }
            ParsedMediaFormat::Audio { .. } => {
                cmd.args(["-f", "ba/b", "-x", "--audio-format", "mp3", "--audio-quality", "320K"]);
            }
            ParsedMediaFormat::Video { height, out_ext } => {
                let sort_spec = ytdlp_video_sort_spec(height, out_ext);
                match out_ext {
                    "mkv" => {
                        cmd.args([
                            "-S",
                            &sort_spec,
                            "-f",
                            "bv*+ba/b",
                            "--merge-output-format",
                            "mkv",
                            "--remux-video",
                            "mkv",
                        ]);
                    }
                    "webm" => {
                        cmd.args([
                            "-S",
                            &sort_spec,
                            "-f",
                            "bv*[ext=webm]+ba[ext=webm]/bv*[vcodec~='^(vp0?8|vp0?9|av01)']+ba[acodec~='^(opus|vorbis)']/bv*+ba/b",
                            "--merge-output-format",
                            "webm",
                        ]);
                    }
                    _ => {
                        // Force MP4 container (and use MP4 as clean staging for MOV/GIF post-convert).
                        cmd.args([
                            "-S",
                            &sort_spec,
                            "-f",
                            "bv*+ba/b",
                            "--merge-output-format",
                            "mp4",
                        ]);
                    }
                }
            }
        }
    } else if matches!(parsed_fmt, ParsedMediaFormat::Audio { ext: "m4a", .. }) {
        cmd.args(["-f", "ba[ext=m4a]/ba/b"]);
    } else {
        let sort_spec = match parsed_fmt {
            ParsedMediaFormat::Video { height: Some(h), .. } => {
                format!("res:{},vcodec:h264,ext:mp4,tbr", h)
            }
            _ => "vcodec:h264,ext:mp4,tbr".to_string(),
        };
        cmd.args([
            "-S",
            &sort_spec,
            "-f",
            "b[ext=mp4]/b/bv*[ext=mp4]/bv*",
        ]);
    }

    cmd.arg("--")
        .arg(&item.url)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let local_job = crate::state::ScopedJob::new();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            if remove_cancel_if_gen(cancels, &item.id, run_gen) {
                update_item_and_emit(app, downloads, &item.id, |d| {
                    d.status = "error".into();
                    d.error = Some(format!("Failed to launch yt-dlp: {}", e));
                });
            }
            return;
        }
    };
    crate::state::attach_tokio_child_jobs(&child, local_job.as_ref());

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let last_err = Arc::new(Mutex::new(String::new()));
    let last_err_line = Arc::new(Mutex::new(String::new()));
    let err_clone = Arc::clone(&last_err);
    let err_pref_clone = Arc::clone(&last_err_line);

    let stderr_task = stderr.map(|err_stream| {
        tokio::spawn(async move {
            let mut reader = BufReader::new(err_stream);
            let mut buf = Vec::with_capacity(512);
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let line = decode_lossy_line(&buf);
                        let t = line.trim();
                        if t.is_empty() {
                            continue;
                        }
                        if t.contains("ERROR:") {
                            *crate::state::lock_unpoison(&err_pref_clone) = t.to_string();
                        }
                        *crate::state::lock_unpoison(&err_clone) = t.to_string();
                    }
                }
            }
        })
    });

    let mut out_path = String::new();
    let mut downloaded_files: Vec<PathBuf> = Vec::new();
    let mut playlist_folder: Option<PathBuf> = None;
    let mut playlist_done_bytes: u64 = 0;
    let mut playlist_count: usize = 0;
    let mut playlist_expected: usize = 0;
    let mut playlist_stage_prefix: Option<String> = None;
    let mut cancelled = false;
    let mut last_persist = Instant::now();

    if let Some(out_stream) = stdout {
        let mut reader = BufReader::new(out_stream);
        let mut buf = Vec::with_capacity(512);
        loop {
            buf.clear();
            tokio::select! {
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() {
                        cancelled = true;
                        let _ = child.kill().await;
                        drop(local_job);
                        break;
                    }
                }
                read_res = tokio::time::timeout(Duration::from_secs(8), reader.read_until(b'\n', &mut buf)) => {
                    match read_res {
                        Err(_) => {
                            update_item_and_emit(app, downloads, &item.id, |d| {
                                let in_post = d.stage.as_deref().is_some_and(|st| {
                                    let sl = st.to_ascii_lowercase();
                                    sl.contains("merging")
                                        || sl.contains("extracting")
                                        || sl.contains("converting")
                                        || sl.contains("embedding")
                                });
                                if !in_post && (d.speed_bps > 0.0 || d.stage.is_none()) {
                                    d.speed_bps = 0.0;
                                    d.stage = Some("Waiting for network...".into());
                                }
                            });
                            continue;
                        }
                        Ok(Ok(0)) | Ok(Err(_)) => break,
                        Ok(Ok(_)) => {
                            let line = decode_lossy_line(&buf);
                            if let Some(item_rest) = line.strip_prefix("HUSTFY_ITEM|") {
                                let parts: Vec<&str> = item_rest.split('|').collect();
                                if parts.len() >= 2 {
                                    let idx_s = parts[0].trim();
                                    let total_s = parts[1].trim();
                                    if let Ok(tot) = total_s.parse::<usize>() {
                                        playlist_expected = tot;
                                    }
                                    if idx_s != "NA" && !idx_s.is_empty() && total_s != "NA" && !total_s.is_empty() {
                                        let prefix = format!("[{}/{}]", idx_s, total_s);
                                        playlist_stage_prefix = Some(prefix.clone());
                                        update_item_and_emit(app, downloads, &item.id, |d| {
                                            d.stage = Some(prefix);
                                        });
                                    }
                                }
                            } else if let Some(pp_rest) = line.strip_prefix("HUSTFY_PP|") {
                                let parts: Vec<&str> = pp_rest.split('|').collect();
                                let st_s = parts.first().copied().unwrap_or("").trim();
                                let pp_name = parts.get(1).copied().unwrap_or("").trim();
                                if st_s == "started" || st_s == "processing" {
                                    let ppl = pp_name.to_ascii_lowercase();
                                    let phase = if ppl.contains("audio") {
                                        "Extracting audio..."
                                    } else if ppl.contains("subtitle") {
                                        "Embedding subtitles..."
                                    } else if ppl.contains("thumbnail") {
                                        "Embedding thumbnail..."
                                    } else if ppl.contains("metadata") {
                                        "Embedding metadata..."
                                    } else {
                                        "Merging..."
                                    };
                                    let stage_lbl = match &playlist_stage_prefix {
                                        Some(p) => format!("{} {}", p, phase),
                                        None => phase.to_string(),
                                    };
                                    update_item_and_emit(app, downloads, &item.id, |d| {
                                        d.speed_bps = 0.0;
                                        d.stage = Some(stage_lbl);
                                    });
                                } else if st_s == "finished" {
                                    let next_stage = playlist_stage_prefix.clone();
                                    update_item_and_emit(app, downloads, &item.id, |d| {
                                        d.stage = next_stage;
                                    });
                                }
                            } else if let Some(title) = line.strip_prefix("HUSTFY_TITLE|") {
                                let clean = title.trim().to_string();
                                if !clean.is_empty() && !item.playlist {
                                    update_item_and_emit(app, downloads, &item.id, |d| {
                                        d.title = clean;
                                    });
                                    persist_downloads(core);
                                }
                            } else if let Some(dest) = line.strip_prefix("HUSTFY_DEST|") {
                                let dest_trimmed = dest.trim().to_string();
                                if !dest_trimmed.is_empty() && dest_trimmed != "NA" {
                                    let part = PathBuf::from(format!("{}.part", dest_trimmed));
                                    if is_download_present(downloads, &item.id) {
                                        crate::state::lock_unpoison(&core.dl_runtime).insert(
                                            item.id.clone(),
                                            DownloadRuntime {
                                                part_path: part,
                                                chunks: None,
                                                etag: None,
                                                last_modified: None,
                                                gallery_done: Vec::new(),
                                            },
                                        );
                                    }
                                    if item.playlist && playlist_folder.is_none() {
                                        if let Some(parent) = Path::new(&dest_trimmed).parent() {
                                            playlist_folder = Some(parent.to_path_buf());
                                        }
                                    }
                                    update_item_and_emit(app, downloads, &item.id, |d| {
                                        if d.file_path.is_empty() {
                                            d.file_path = playlist_folder
                                                .as_ref()
                                                .map(|p| p.to_string_lossy().to_string())
                                                .unwrap_or_else(|| dest_trimmed.clone());
                                        }
                                    });
                                    persist_downloads(core);
                                }
                            } else if let Some(fp) = line.strip_prefix("HUSTFY_FILE|") {
                                out_path = fp.trim().to_string();
                                if !out_path.is_empty() && out_path != "NA" {
                                    downloaded_files.push(PathBuf::from(&out_path));
                                }
                                if item.playlist {
                                    playlist_count += 1;
                                    playlist_done_bytes +=
                                        fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
                                    if let Some(parent) = Path::new(&out_path).parent() {
                                        playlist_folder = Some(parent.to_path_buf());
                                    }
                                    let folder_name = playlist_folder
                                        .as_ref()
                                        .and_then(|p| p.file_name())
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("Playlist")
                                        .to_string();
                                    let folder_str = playlist_folder
                                        .as_ref()
                                        .map(|p| p.to_string_lossy().to_string())
                                        .unwrap_or_else(|| out_path.clone());
                                    update_item_and_emit(app, downloads, &item.id, |d| {
                                        d.file_path = folder_str;
                                        d.title = format!("{} ({} items)", folder_name, playlist_count);
                                    });
                                } else {
                                    let fname = Path::new(&out_path)
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("")
                                        .to_string();
                                    update_item_and_emit(app, downloads, &item.id, |d| {
                                        d.file_path = out_path.clone();
                                        if !fname.is_empty() {
                                            d.title = fname;
                                        }
                                    });
                                }
                                persist_downloads(core);
                            } else if let Some(rest) = line.strip_prefix("HUSTFY|") {
                                let fields: Vec<&str> = rest.split('|').collect();
                                if fields.len() >= 4 {
                                    let parse_num = |s: &str| -> Option<f64> {
                                        let t = s.trim();
                                        if t.is_empty() || t == "NA" || t == "None" {
                                            None
                                        } else {
                                            t.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0)
                                        }
                                    };
                                    let dl = parse_num(fields[0]).unwrap_or(0.0) as u64;
                                    let total = parse_num(fields[1]).unwrap_or(0.0) as u64;
                                    let speed = parse_num(fields[2]).unwrap_or(0.0);
                                    let item_frac = (total > 0)
                                        .then(|| (dl as f64 / total as f64).clamp(0.0, 1.0));
                                    let pct = if item.playlist && playlist_expected > 0 {
                                        let f = item_frac.unwrap_or(0.0);
                                        Some(
                                            ((playlist_count as f64 + f)
                                                / playlist_expected as f64
                                                * 100.0)
                                                .clamp(0.0, 100.0),
                                        )
                                    } else {
                                        item_frac.map(|f| (f * 100.0).clamp(0.0, 100.0))
                                    };
                                    if dl > 0 || total > 0 || pct.is_some() {
                                        update_item_and_emit(app, downloads, &item.id, |d| {
                                            if d.stage.as_deref() == Some("Waiting for network...") {
                                                d.stage = playlist_stage_prefix.clone();
                                            }
                                            if let Some(p) = pct {
                                                d.progress = p;
                                            } else if d.progress >= 99.9 && total == 0 {
                                                d.progress = 0.0;
                                            }
                                            d.speed_bps = speed;
                                            if total > 0 {
                                                d.total_bytes = total;
                                            }
                                            if dl > 0 {
                                                d.downloaded_bytes = dl;
                                            }
                                        });
                                        if last_persist.elapsed() >= Duration::from_secs(3) {
                                            last_persist = Instant::now();
                                            persist_downloads(core);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let status = child.wait().await;
    if !cancelled {
        if let Some(h) = stderr_task {
            let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
        }
    }
    if cancelled {
        if !remove_cancel_if_gen(cancels, &item.id, run_gen) || !is_download_present(downloads, &item.id) {
            return;
        }
        update_item_and_emit(app, downloads, &item.id, |d| {
            d.status = "paused".into();
            d.speed_bps = 0.0;
            d.stage = None;
        });
        persist_downloads(core);
        return;
    }

    match status {
        Ok(st) if st.success() || (item.playlist && playlist_count > 0) => {
            if let (ParsedMediaFormat::Video { out_ext, .. }, Some(ff)) =
                (&parsed_fmt, ffmpeg_path.as_ref())
            {
                let target_ext = *out_ext;
                let files_to_convert: Vec<PathBuf> = downloaded_files
                    .into_iter()
                    .filter(|p| {
                        p.is_file()
                            && !p
                                .extension()
                                .and_then(|e| e.to_str())
                                .is_some_and(|e| e.eq_ignore_ascii_case(target_ext))
                    })
                    .collect();
                if !files_to_convert.is_empty() {
                    let cancel_flag = Arc::new(AtomicBool::new(false));
                    let flag_fwd = Arc::clone(&cancel_flag);
                    let mut c_rx = cancel_rx.clone();
                    let fwd = tokio::spawn(async move {
                        while c_rx.changed().await.is_ok() {
                            if *c_rx.borrow() {
                                flag_fwd.store(true, Ordering::Release);
                                break;
                            }
                        }
                    });
                    let conv_total = files_to_convert.len();
                    let mut conv_err: Option<String> = None;
                    for (idx, src_file) in files_to_convert.into_iter().enumerate() {
                        if *cancel_rx.borrow() || !is_download_present(downloads, &item.id) {
                            cancel_flag.store(true, Ordering::Release);
                            break;
                        }
                        let parent = src_file.parent().unwrap_or(dl_dir.as_path()).to_path_buf();
                        let stem = src_file
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("video");
                        let (dst_file, _resv) =
                            unique_path_reserved(&parent, &format!("{}.{}", stem, target_ext));
                        let stage_label = format!("Converting to {}...", target_ext.to_uppercase());
                        let base_pct = (idx as f64 / conv_total.max(1) as f64) * 100.0;
                        update_item_and_emit(app, downloads, &item.id, |d| {
                            d.stage = Some(stage_label);
                            d.progress = base_pct;
                            d.speed_bps = 0.0;
                        });
                        let ff_c = ff.clone();
                        let src_c = src_file.clone();
                        let dst_c = dst_file.clone();
                        let cf = Arc::clone(&cancel_flag);
                        let app_c = app.clone();
                        let dl_c = Arc::clone(downloads);
                        let id_c = item.id.clone();
                        let conv_res = tokio::task::spawn_blocking(move || {
                            let mut last_pct = -1i32;
                            crate::converter::convert_ffmpeg(
                                &ff_c,
                                &src_c,
                                &dst_c,
                                target_ext,
                                &cf,
                                &mut |p| {
                                    let overall = ((idx as f32 + p / 100.0) / conv_total.max(1) as f32 * 100.0)
                                        .clamp(0.0, 100.0);
                                    let bucket = overall as i32;
                                    if bucket > last_pct {
                                        last_pct = bucket;
                                        update_item_and_emit(&app_c, &dl_c, &id_c, |d| {
                                            d.progress = overall as f64;
                                            d.speed_bps = 0.0;
                                        });
                                    }
                                },
                            )
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        match conv_res {
                            Ok(_) => {
                                let src_size = fs::metadata(&src_file).map(|m| m.len()).unwrap_or(0);
                                let _ = fs::remove_file(&src_file);
                                if !item.playlist {
                                    out_path = dst_file.to_string_lossy().to_string();
                                } else {
                                    let dst_size = fs::metadata(&dst_file).map(|m| m.len()).unwrap_or(0);
                                    playlist_done_bytes = playlist_done_bytes
                                        .saturating_sub(src_size)
                                        .saturating_add(dst_size);
                                }
                            }
                            Err(e) if e == "Cancelled" => {
                                let _ = fs::remove_file(&dst_file);
                                if !is_download_present(downloads, &item.id) {
                                    let _ = fs::remove_file(&src_file);
                                }
                                break;
                            }
                            Err(e) => {
                                let _ = fs::remove_file(&dst_file);
                                conv_err = Some(e);
                                break;
                            }
                        }
                    }
                    fwd.abort();
                    if cancel_flag.load(Ordering::Acquire) || *cancel_rx.borrow() {
                        if remove_cancel_if_gen(cancels, &item.id, run_gen)
                            && is_download_present(downloads, &item.id)
                        {
                            update_item_and_emit(app, downloads, &item.id, |d| {
                                d.status = "paused".into();
                                d.speed_bps = 0.0;
                                d.stage = None;
                                d.engine = base_engine_label.clone();
                            });
                            persist_downloads(core);
                        }
                        return;
                    }
                    if let Some(err) = conv_err {
                        if remove_cancel_if_gen(cancels, &item.id, run_gen)
                            && is_download_present(downloads, &item.id)
                        {
                            update_item_and_emit(app, downloads, &item.id, |d| {
                                d.status = "error".into();
                                d.speed_bps = 0.0;
                                d.stage = None;
                                d.engine = base_engine_label.clone();
                                d.error = Some(err);
                            });
                            persist_downloads(core);
                        }
                        return;
                    }
                }
            }

            let skipped = if item.playlist && playlist_expected > playlist_count {
                playlist_expected - playlist_count
            } else {
                0
            };
            let final_size = if item.playlist {
                playlist_done_bytes
            } else if !out_path.is_empty() {
                fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0)
            } else {
                0
            };
            let final_path_opt = if item.playlist {
                playlist_folder.map(|p| p.to_string_lossy().to_string())
            } else {
                (!out_path.is_empty()).then_some(out_path)
            };
            if !remove_cancel_if_gen(cancels, &item.id, run_gen)
                || !is_download_present(downloads, &item.id)
            {
                return;
            }
            crate::state::lock_unpoison(&core.dl_runtime).remove(&item.id);
            update_item_and_emit(app, downloads, &item.id, |d| {
                d.status = "done".into();
                d.progress = 100.0;
                d.speed_bps = 0.0;
                d.stage = None;
                d.engine = base_engine_label.clone();
                if let Some(fp) = final_path_opt {
                    if !item.playlist {
                        if let Some(name) = Path::new(&fp).file_name().and_then(|s| s.to_str()) {
                            if !name.is_empty() {
                                d.title = name.to_string();
                            }
                        }
                    }
                    d.file_path = fp;
                }
                if skipped > 0 {
                    d.title = format!("{} ({} skipped)", d.title, skipped);
                }
                if final_size > 0 {
                    d.total_bytes = final_size;
                    d.downloaded_bytes = final_size;
                }
            });
            persist_downloads(core);
        }
        _ => {
            let pref = crate::state::lock_unpoison(&last_err_line).clone();
            let raw_err = if !pref.is_empty() {
                pref
            } else {
                crate::state::lock_unpoison(&last_err).clone()
            };
            let raw_lower = raw_err.to_ascii_lowercase();
            let sub_failed = subs_requested
                && (raw_lower.contains("subtitle")
                    || raw_lower.contains("timedtext")
                    || (raw_lower.contains("429") && raw_lower.contains("sub")));
            if sub_failed {
                return Box::pin(run_ytdlp_download_inner(
                    core,
                    item,
                    dl_dir,
                    run_gen,
                    cancel_rx,
                    false,
                ))
                .await;
            }
            if !remove_cancel_if_gen(cancels, &item.id, run_gen)
                || !is_download_present(downloads, &item.id)
            {
                return;
            }
            let has_domain_ck = cookies_file
                .as_deref()
                .is_some_and(|ck| has_auth_cookie_for_url(ck, &item.url));
            let friendly = classify_ytdlp_error_for_url(
                &item.url,
                &raw_err,
                has_ffmpeg,
                has_domain_ck,
            );
            update_item_and_emit(app, downloads, &item.id, |d| {
                d.status = "error".into();
                d.speed_bps = 0.0;
                d.stage = None;
                d.engine = base_engine_label.clone();
                d.error = Some(friendly);
            });
            persist_downloads(core);
        }
    }
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_ugoira_zip_to_file(
    ffmpeg_bin: &Path,
    zip_path: &Path,
    frames: &[UgoiraFrame],
    dst: &Path,
    out_ext: &str,
    high_quality: bool,
    cancel: &Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(f64),
) -> Result<(), String> {
    if frames.is_empty() {
        return Err("Pixiv Ugoira has no frames".into());
    }
    let work_dir = std::env::temp_dir().join(format!("hustfy-ugoira-{}", Uuid::new_v4()));
    fs::create_dir_all(&work_dir).map_err(|e| format!("Failed to create temp folder: {}", e))?;
    let _cleanup = TempDirGuard(work_dir.clone());

    {
        let file = fs::File::open(zip_path).map_err(|e| format!("Failed to open Ugoira ZIP: {}", e))?;
        let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("Invalid Ugoira ZIP: {}", e))?;
        if archive.len() > 5_000 {
            return Err("Ugoira archive contains too many entries".into());
        }
        let mut remaining = 256u64 * 1024 * 1024;
        for i in 0..archive.len() {
            if cancel.load(Ordering::Acquire) {
                return Err("Cancelled".into());
            }
            let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
            if entry.is_dir() {
                continue;
            }
            let name = entry.name().replace('\\', "/");
            if name.contains("..") || name.starts_with('/') || name.contains(':') {
                continue;
            }
            let Some(base_name) = Path::new(&name).file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let dest = work_dir.join(base_name);
            let mut out = fs::File::create(&dest).map_err(|e| e.to_string())?;
            crate::state::copy_bounded(&mut entry, &mut out, &mut remaining, "256 MB")?;
            out.flush().map_err(|e| e.to_string())?;
        }
    }

    let mut concat = String::new();
    let mut last_file_line = None::<String>;
    for fr in frames {
        if fr.file.contains("..") || fr.file.contains('/') || fr.file.contains('\\') {
            continue;
        }
        let frame_path = work_dir.join(&fr.file);
        if !frame_path.is_file() {
            continue;
        }
        let escaped = frame_path.to_string_lossy().replace('\\', "/").replace('\'', "'\\''");
        let dur_s = (fr.delay_ms.max(10) as f64) / 1000.0;
        let line = format!("file '{}'\n", escaped);
        concat.push_str(&line);
        concat.push_str(&format!("duration {:.6}\n", dur_s));
        last_file_line = Some(line);
    }
    let Some(last) = last_file_line else {
        return Err("No valid frame images found inside Ugoira archive".into());
    };
    // Repeat final frame path so FFmpeg concat demuxer respects the last frame's duration.
    concat.push_str(&last);
    let concat_path = work_dir.join("frames.txt");
    fs::write(&concat_path, concat).map_err(|e| e.to_string())?;

    let mut cmd = std::process::Command::new(ffmpeg_bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.args(["-y", "-f", "concat", "-safe", "0", "-i"])
        .arg(&concat_path);
    match out_ext {
        "gif" => {
            cmd.args([
                "-vf",
                "split[s0][s1];[s0]palettegen=stats_mode=diff[p];[s1][p]paletteuse=dither=sierra2_4a",
                "-loop",
                "0",
            ]);
        }
        "webp" => {
            let q = if high_quality { "90" } else { "75" };
            cmd.args([
                "-c:v",
                "libwebp_anim",
                "-lossless",
                "0",
                "-quality",
                q,
                "-loop",
                "0",
                "-preset",
                "default",
                "-an",
            ]);
        }
        _ => {
            let crf = if high_quality { "16" } else { "22" };
            cmd.args([
                "-vf",
                "scale=trunc(iw/2)*2:trunc(ih/2)*2",
                "-fps_mode",
                "vfr",
                "-c:v",
                "libx264",
                "-crf",
                crf,
                "-preset",
                "medium",
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+faststart",
            ]);
        }
    }
    let total_ms: u64 = frames.iter().map(|f| f.delay_ms.max(10) as u64).sum();
    let total_us = (total_ms.max(1) as f64) * 1000.0;
    cmd.args(["-nostats", "-progress", "pipe:1"]).arg(dst);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let local_job = crate::state::ScopedJob::new();
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to start FFmpeg Ugoira: {}", e))?;
    crate::state::attach_child_jobs(&child, local_job.as_ref());
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let stderr_handle = stderr.map(|err_pipe| {
        std::thread::spawn(move || {
            use std::io::Read;
            let mut r = err_pipe;
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            if buf.len() > 65_536 {
                buf.drain(..buf.len() - 65_536);
            }
            buf
        })
    });

    let (line_tx, line_rx) = std::sync::mpsc::channel::<String>();
    let stdout_handle = stdout.map(|out_pipe| {
        std::thread::spawn(move || {
            use std::io::BufRead;
            let reader = std::io::BufReader::new(out_pipe);
            for line in reader.lines().map_while(Result::ok) {
                if line_tx.send(line).is_err() {
                    break;
                }
            }
        })
    });

    let start = Instant::now();
    let timeout = Duration::from_secs(180);
    let mut last_bucket = -1i32;
    let mut killed_reason: Option<&'static str> = None;
    loop {
        if cancel.load(Ordering::Acquire) {
            let _ = child.kill();
            killed_reason = Some("Cancelled");
            break;
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            killed_reason = Some("FFmpeg Ugoira timed out");
            break;
        }
        match line_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => {
                if let Some(us) = crate::converter::parse_ffmpeg_out_time_us(&line) {
                    let frac = (us as f64 / total_us).clamp(0.0, 1.0);
                    let bucket = (frac * 100.0) as i32;
                    if bucket != last_bucket {
                        last_bucket = bucket;
                        on_progress(frac);
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let status = child
        .wait()
        .map_err(|e| format!("Failed waiting for FFmpeg Ugoira: {}", e))?;
    if let Some(h) = stdout_handle {
        let _ = h.join();
    }
    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    if let Some(reason) = killed_reason {
        let _ = fs::remove_file(dst);
        return Err(reason.into());
    }
    if !status.success() {
        let _ = fs::remove_file(dst);
        let stderr_txt = String::from_utf8_lossy(&stderr_bytes);
        let msg = stderr_txt
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("Ugoira encoding failed");
        return Err(format!("FFmpeg Ugoira: {}", msg.trim()));
    }
    on_progress(1.0);
    Ok(())
}

async fn run_gallery_download(
    core: &Arc<AppCore>,
    item: DownloadItem,
    dl_dir: PathBuf,
    pre_resolved: Option<Vec<GalleryImage>>,
    run_gen: u64,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let app = &core.events;
    let downloads = &core.downloads;
    let cancels = &core.dl_cancels;

    let images = if let Some(imgs) = pre_resolved {
        imgs
    } else if parse_pixiv_artwork_id(&item.url).is_some() {
        let ck = configured_cookies_path(core.as_ref());
        match resolve_pixiv_artwork(&core.download_client, &item.url, ck.as_deref()).await {
            Ok(p) => match p.kind {
                LinkKind::ImageGallery { images, .. } => images,
                _ => {
                    if remove_cancel_if_gen(cancels, &item.id, run_gen) {
                        update_item_and_emit(app, downloads, &item.id, |d| {
                            d.status = "error".into();
                            d.error = Some("Artwork is no longer an image gallery.".into());
                        });
                    }
                    return;
                }
            },
            Err(e) => {
                if remove_cancel_if_gen(cancels, &item.id, run_gen) {
                    update_item_and_emit(app, downloads, &item.id, |d| {
                        d.status = "error".into();
                        d.error = Some(e);
                    });
                }
                return;
            }
        }
    } else if parse_tiktok_url(&item.url).is_some() {
        match resolve_tiktok_photos(&core.download_client, &item.url).await {
            Ok(Some(p)) => match p.kind {
                LinkKind::ImageGallery { images, .. } => images,
                _ => Vec::new(),
            },
            Ok(None) => Vec::new(),
            Err(e) => {
                if remove_cancel_if_gen(cancels, &item.id, run_gen) {
                    update_item_and_emit(app, downloads, &item.id, |d| {
                        d.status = "error".into();
                        d.error = Some(e);
                    });
                }
                return;
            }
        }
    } else {
        match resolve_x_photos(&core.download_client, &item.url).await {
            Ok(Some(p)) => match p.kind {
                LinkKind::ImageGallery { images, .. } => images,
                _ => Vec::new(),
            },
            Ok(None) => Vec::new(),
            Err(e) => {
                if remove_cancel_if_gen(cancels, &item.id, run_gen) {
                    update_item_and_emit(app, downloads, &item.id, |d| {
                        d.status = "error".into();
                        d.error = Some(e);
                    });
                }
                return;
            }
        }
    };

    if images.is_empty() {
        if remove_cancel_if_gen(cancels, &item.id, run_gen) {
            update_item_and_emit(app, downloads, &item.id, |d| {
                d.status = "error".into();
                d.error = Some("No public images found at this link.".into());
            });
        }
        return;
    }

    let img_conv = parse_image_format(&item.format);
    let total_imgs = images.len();
    let mut done_set: std::collections::HashSet<usize> =
        crate::state::lock_unpoison(&core.dl_runtime)
            .get(&item.id)
            .map(|rt| rt.gallery_done.iter().copied().collect())
            .unwrap_or_default();
    let mut first_saved: Option<PathBuf> = (!item.file_path.is_empty())
        .then(|| PathBuf::from(&item.file_path))
        .filter(|p| p.is_file());
    let mut total_downloaded: u64 = if done_set.is_empty() {
        0
    } else {
        item.downloaded_bytes
    };
    let mut last_bytes = total_downloaded;
    let mut last_emit = Instant::now();
    let mut ema_speed = 0.0f64;
    let mut cancelled = false;
    let mut last_err: Option<String> = None;

    for (idx, img) in images.into_iter().enumerate() {
        if done_set.contains(&idx) {
            continue;
        }
        if *cancel_rx.borrow() || !is_download_present(downloads, &item.id) {
            cancelled = true;
            break;
        }
        let stage_label = format!("[{}/{}]", idx + 1, total_imgs);
        update_item_and_emit(app, downloads, &item.id, |d| {
            d.engine = "Image Gallery".into();
            d.stage = Some(stage_label);
        });

        let mut attempt = 0u32;
        let resp = loop {
            let req = apply_extra_headers(
                core.download_client
                    .get(&img.url)
                    .header(ACCEPT_ENCODING, "identity")
                    .timeout(Duration::from_secs(60)),
                &img.url,
                img.referer.as_deref(),
            );
            let send_res = tokio::select! {
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() || !is_download_present(downloads, &item.id) {
                        cancelled = true;
                        break None;
                    }
                    continue;
                }
                r = req.send() => r,
            };
            match send_res {
                Ok(r) if r.status().is_success() => break Some(r),
                Ok(r) if r.status().is_server_error() || r.status() == reqwest::StatusCode::TOO_MANY_REQUESTS => {
                    if attempt < 2 {
                        attempt += 1;
                        tokio::time::sleep(Duration::from_millis(600 * attempt as u64)).await;
                        continue;
                    }
                    last_err = Some(format!("Image {} failed (HTTP {})", idx + 1, r.status().as_u16()));
                    break None;
                }
                Ok(r) => {
                    last_err = Some(format!("Image {} failed (HTTP {})", idx + 1, r.status().as_u16()));
                    break None;
                }
                Err(_) => {
                    if attempt < 2 {
                        attempt += 1;
                        tokio::time::sleep(Duration::from_millis(600 * attempt as u64)).await;
                        continue;
                    }
                    last_err = Some(format!("Network error downloading image {}.", idx + 1));
                    break None;
                }
            }
        };
        let Some(resp) = resp else {
            break;
        };
        let resp_ct = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let mut resolved_name = ensure_filename_ext(img.filename, resp_ct, &img.url);
        if Path::new(&resolved_name)
            .extension()
            .and_then(|e| e.to_str())
            .is_none_or(|e| e.is_empty())
        {
            resolved_name = format!("{}.jpg", resolved_name.trim_end_matches('.'));
        }
        let final_target_name = if let Some((target_ext, _)) = img_conv {
            let stem = Path::new(&resolved_name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("image");
            format!("{}.{}", stem, target_ext)
        } else {
            resolved_name
        };
        let (reserved_final, _resv) = unique_path_reserved(&dl_dir, &final_target_name);
        let part_path = PathBuf::from(format!("{}.part", reserved_final.display()));
        let img_total = resp.content_length().unwrap_or(0);
        let file = match OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&part_path)
        {
            Ok(f) => f,
            Err(e) => {
                last_err = Some(e.to_string());
                break;
            }
        };
        let mut writer = BufWriter::with_capacity(FILE_BUFFER_BYTES, file);
        let mut stream = resp.bytes_stream();
        let mut img_done = 0u64;
        let mut stream_err = None;

        loop {
            tokio::select! {
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() || !is_download_present(downloads, &item.id) {
                        cancelled = true;
                        break;
                    }
                }
                next = tokio::time::timeout(Duration::from_secs(30), stream.next()) => {
                    match next {
                        Ok(Some(Ok(bytes))) => {
                            throttle_http_bytes(bytes.len()).await;
                            if let Err(e) = writer.write_all(&bytes) {
                                stream_err = Some(e.to_string());
                                break;
                            }
                            let n = bytes.len() as u64;
                            img_done += n;
                            total_downloaded += n;
                            if last_emit.elapsed() >= Duration::from_millis(200) {
                                let dt = last_emit.elapsed().as_secs_f64().max(0.001);
                                let inst = (total_downloaded.saturating_sub(last_bytes)) as f64 / dt;
                                ema_speed = smooth_ema_speed(ema_speed, inst);
                                last_bytes = total_downloaded;
                                last_emit = Instant::now();
                                let img_frac = if img_total > 0 {
                                    (img_done as f64 / img_total as f64).clamp(0.0, 1.0)
                                } else {
                                    0.0
                                };
                                let pct = ((done_set.len() as f64 + img_frac) / total_imgs as f64 * 100.0).clamp(0.0, 100.0);
                                update_item_and_emit(app, downloads, &item.id, |d| {
                                    d.downloaded_bytes = total_downloaded;
                                    d.progress = pct;
                                    d.speed_bps = ema_speed;
                                });
                            }
                        }
                        Ok(Some(Err(e))) => {
                            stream_err = Some(e.to_string());
                            break;
                        }
                        Err(_) => {
                            stream_err = Some("Connection stalled (timeout)".into());
                            break;
                        }
                        Ok(None) => break,
                    }
                }
            }
        }
        if !cancelled && stream_err.is_none() {
            if let Err(e) = writer.flush() {
                stream_err = Some(e.to_string());
            }
        } else {
            let _ = writer.flush();
        }
        drop(writer);

        if cancelled {
            let _ = fs::remove_file(&part_path);
            break;
        }
        if let Some(e) = stream_err {
            let _ = fs::remove_file(&part_path);
            last_err = Some(e);
            break;
        }

        let final_path = if let Some((target_ext, quality)) = img_conv {
            let part_c = part_path.clone();
            let out_c = reserved_final.clone();
            let conv_res = tokio::task::spawn_blocking(move || {
                let loaded = crate::image_tools::load_image_oriented(&part_c)?;
                crate::image_tools::save_image_format(&loaded, &out_c, target_ext, quality)
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            let _ = fs::remove_file(&part_path);
            if let Err(e) = conv_res {
                let _ = fs::remove_file(&reserved_final);
                last_err = Some(e);
                break;
            }
            reserved_final
        } else {
            if let Err(e) = crate::state::replace_file_atomic(&part_path, &reserved_final) {
                let _ = fs::remove_file(&part_path);
                last_err = Some(format!("Failed to save image: {}", e));
                break;
            }
            reserved_final
        };

        if first_saved.is_none() {
            first_saved = Some(final_path);
        }
        done_set.insert(idx);
        let mut done_vec: Vec<usize> = done_set.iter().copied().collect();
        done_vec.sort_unstable();
        if is_download_present(downloads, &item.id) {
            crate::state::lock_unpoison(&core.dl_runtime).insert(
                item.id.clone(),
                DownloadRuntime {
                    part_path: PathBuf::new(),
                    chunks: None,
                    etag: None,
                    last_modified: None,
                    gallery_done: done_vec,
                },
            );
        }
        let dt = last_emit.elapsed().as_secs_f64();
        if dt >= 0.05 && total_downloaded > last_bytes {
            let inst = (total_downloaded - last_bytes) as f64 / dt;
            ema_speed = smooth_ema_speed(ema_speed, inst);
            last_bytes = total_downloaded;
            last_emit = Instant::now();
        }
        let done_pct = (done_set.len() as f64 / total_imgs as f64 * 100.0).clamp(0.0, 100.0);
        update_item_and_emit(app, downloads, &item.id, |d| {
            d.downloaded_bytes = total_downloaded;
            d.progress = done_pct;
            d.speed_bps = ema_speed;
            if let Some(ref fp) = first_saved {
                d.file_path = fp.to_string_lossy().to_string();
            }
        });
        persist_downloads(core);
    }

    if !remove_cancel_if_gen(cancels, &item.id, run_gen) || !is_download_present(downloads, &item.id) {
        return;
    }
    if cancelled {
        update_item_and_emit(app, downloads, &item.id, |d| {
            d.status = "paused".into();
            d.speed_bps = 0.0;
            d.stage = None;
        });
        persist_downloads(core);
        return;
    }
    if let Some(err) = last_err {
        update_item_and_emit(app, downloads, &item.id, |d| {
            d.status = "error".into();
            d.speed_bps = 0.0;
            d.stage = None;
            d.error = Some(err);
        });
        persist_downloads(core);
        return;
    }
    crate::state::lock_unpoison(&core.dl_runtime).remove(&item.id);
    update_item_and_emit(app, downloads, &item.id, |d| {
        d.status = "done".into();
        d.downloaded_bytes = total_downloaded;
        d.total_bytes = total_downloaded;
        d.progress = 100.0;
        d.speed_bps = 0.0;
        d.stage = None;
        d.engine = "Image Gallery".into();
        if let Some(fp) = first_saved {
            d.file_path = fp.to_string_lossy().to_string();
        }
    });
}

async fn run_ugoira_download(
    core: &Arc<AppCore>,
    item: DownloadItem,
    dl_dir: PathBuf,
    pre_resolved: Option<(String, Option<String>, Vec<UgoiraFrame>)>,
    run_gen: u64,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let app = &core.events;
    let downloads = &core.downloads;
    let cancels = &core.dl_cancels;

    let (zip_url, referer, frames) = if let Some(data) = pre_resolved {
        data
    } else {
        let ck = configured_cookies_path(core.as_ref());
        match resolve_pixiv_artwork(&core.download_client, &item.url, ck.as_deref()).await {
            Ok(p) => match p.kind {
                LinkKind::Ugoira { zip_url, referer, frames, .. } => (zip_url, referer, frames),
                _ => {
                    if remove_cancel_if_gen(cancels, &item.id, run_gen) {
                        update_item_and_emit(app, downloads, &item.id, |d| {
                            d.status = "error".into();
                            d.error = Some("Artwork is not a Pixiv Ugoira animation.".into());
                        });
                    }
                    return;
                }
            },
            Err(e) => {
                if remove_cancel_if_gen(cancels, &item.id, run_gen) {
                    update_item_and_emit(app, downloads, &item.id, |d| {
                        d.status = "error".into();
                        d.error = Some(e);
                    });
                }
                return;
            }
        }
    };

    let (out_ext, high_q) = parse_ugoira_format(&item.format);
    let ffmpeg_opt = if out_ext == "zip" {
        None
    } else {
        let Some(ff) = find_binary("ffmpeg") else {
            if remove_cancel_if_gen(cancels, &item.id, run_gen) {
                update_item_and_emit(app, downloads, &item.id, |d| {
                    d.status = "error".into();
                    d.error = Some("FFmpeg is required to encode Pixiv Ugoira animations.".into());
                });
            }
            return;
        };
        Some(ff)
    };

    let clean_base = sanitize_filename(&item.title);
    let stem = Path::new(&clean_base)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("ugoira");
    let (dst_path, _resv) = unique_path_reserved(&dl_dir, &format!("{}.{}", stem, out_ext));
    let tmp_zip = if out_ext == "zip" {
        PathBuf::from(format!("{}.part", dst_path.display()))
    } else {
        std::env::temp_dir().join(format!("hustfy-ugoira-{}.zip", Uuid::new_v4()))
    };

    if *cancel_rx.borrow() || !is_download_present(downloads, &item.id) {
        if remove_cancel_if_gen(cancels, &item.id, run_gen)
            && is_download_present(downloads, &item.id)
        {
            update_item_and_emit(app, downloads, &item.id, |d| {
                d.status = "paused".into();
                d.speed_bps = 0.0;
            });
        }
        return;
    }
    let req = apply_extra_headers(
        core.download_client
            .get(&zip_url)
            .header(ACCEPT_ENCODING, "identity")
            .timeout(Duration::from_secs(60)),
        &zip_url,
        referer.as_deref(),
    );
    let send_res = tokio::select! {
        _ = cancel_rx.changed() => {
            if remove_cancel_if_gen(cancels, &item.id, run_gen) && is_download_present(downloads, &item.id) {
                update_item_and_emit(app, downloads, &item.id, |d| {
                    d.status = "paused".into();
                    d.speed_bps = 0.0;
                });
            }
            return;
        }
        r = req.send() => r,
    };
    let resp = match send_res {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            if remove_cancel_if_gen(cancels, &item.id, run_gen) {
                update_item_and_emit(app, downloads, &item.id, |d| {
                    d.status = "error".into();
                    d.error = Some(format!("Failed to download Ugoira frames: HTTP {}", r.status()));
                });
            }
            return;
        }
        Err(e) => {
            if remove_cancel_if_gen(cancels, &item.id, run_gen) {
                update_item_and_emit(app, downloads, &item.id, |d| {
                    d.status = "error".into();
                    d.error = Some(format!("Failed to download Ugoira frames: {}", e));
                });
            }
            return;
        }
    };
    let zip_total = resp.content_length().unwrap_or(0);
    let mut writer = match OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp_zip)
    {
        Ok(f) => BufWriter::with_capacity(FILE_BUFFER_BYTES, f),
        Err(e) => {
            if remove_cancel_if_gen(cancels, &item.id, run_gen) {
                update_item_and_emit(app, downloads, &item.id, |d| {
                    d.status = "error".into();
                    d.error = Some(e.to_string());
                });
            }
            return;
        }
    };
    let mut stream = resp.bytes_stream();
    let mut dl_bytes = 0u64;
    let mut last_bytes = 0u64;
    let mut last_emit = Instant::now();
    let mut ema_speed = 0.0f64;
    let mut cancelled = false;
    let mut dl_err = None;
    loop {
        tokio::select! {
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() || !is_download_present(downloads, &item.id) {
                    cancelled = true;
                    break;
                }
            }
            next = tokio::time::timeout(Duration::from_secs(30), stream.next()) => {
                match next {
                    Ok(Some(Ok(bytes))) => {
                        if let Err(e) = writer.write_all(&bytes) {
                            dl_err = Some(e.to_string());
                            break;
                        }
                        throttle_http_bytes(bytes.len()).await;
                        dl_bytes += bytes.len() as u64;
                        if last_emit.elapsed() >= Duration::from_millis(200) {
                            let dt = last_emit.elapsed().as_secs_f64().max(0.001);
                            let inst = (dl_bytes.saturating_sub(last_bytes)) as f64 / dt;
                            ema_speed = smooth_ema_speed(ema_speed, inst);
                            last_bytes = dl_bytes;
                            last_emit = Instant::now();
                            let scale = if out_ext == "zip" { 100.0 } else { 55.0 };
                            let pct = if zip_total > 0 {
                                (dl_bytes as f64 / zip_total as f64 * scale).clamp(0.0, scale)
                            } else {
                                0.0
                            };
                            update_item_and_emit(app, downloads, &item.id, |d| {
                                d.downloaded_bytes = dl_bytes;
                                d.total_bytes = zip_total;
                                d.progress = pct;
                                d.speed_bps = ema_speed;
                            });
                        }
                    }
                    Ok(Some(Err(e))) => {
                        dl_err = Some(e.to_string());
                        break;
                    }
                    Err(_) => {
                        dl_err = Some("Connection stalled (timeout)".into());
                        break;
                    }
                    Ok(None) => break,
                }
            }
        }
    }
    if !cancelled && dl_err.is_none() {
        if let Err(e) = writer.flush() {
            dl_err = Some(e.to_string());
        }
    } else {
        let _ = writer.flush();
    }
    drop(writer);

    if cancelled {
        let _ = fs::remove_file(&tmp_zip);
        if remove_cancel_if_gen(cancels, &item.id, run_gen) && is_download_present(downloads, &item.id) {
            update_item_and_emit(app, downloads, &item.id, |d| {
                d.status = "paused".into();
                d.speed_bps = 0.0;
                d.stage = None;
            });
        }
        return;
    }
    if let Some(err) = dl_err {
        let _ = fs::remove_file(&tmp_zip);
        if remove_cancel_if_gen(cancels, &item.id, run_gen) {
            update_item_and_emit(app, downloads, &item.id, |d| {
                d.status = "error".into();
                d.speed_bps = 0.0;
                d.stage = None;
                d.error = Some(err);
            });
        }
        return;
    }

    let final_dl_total = dl_bytes.max(zip_total);
    let post_dl_pct = if ffmpeg_opt.is_some() { 55.0 } else { 100.0 };
    update_item_and_emit(app, downloads, &item.id, |d| {
        d.downloaded_bytes = dl_bytes;
        d.total_bytes = final_dl_total;
        d.progress = post_dl_pct;
        d.speed_bps = 0.0;
    });

    if let Some(ff) = ffmpeg_opt {
        let stage_label = format!("Encoding {}...", out_ext.to_uppercase());
        update_item_and_emit(app, downloads, &item.id, |d| {
            d.engine = "Pixiv Ugoira".into();
            d.stage = Some(stage_label);
            d.progress = 55.0;
            d.speed_bps = 0.0;
        });
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let flag_fwd = Arc::clone(&cancel_flag);
        let mut c_rx = cancel_rx.clone();
        let fwd = tokio::spawn(async move {
            while c_rx.changed().await.is_ok() {
                if *c_rx.borrow() {
                    flag_fwd.store(true, Ordering::Release);
                    break;
                }
            }
        });
        let tmp_zip_c = tmp_zip.clone();
        let dst_c = dst_path.clone();
        let cf = Arc::clone(&cancel_flag);
        let app_c = app.clone();
        let dl_c = Arc::clone(downloads);
        let id_c = item.id.clone();
        let enc_res = tokio::task::spawn_blocking(move || {
            encode_ugoira_zip_to_file(
                &ff,
                &tmp_zip_c,
                &frames,
                &dst_c,
                out_ext,
                high_q,
                &cf,
                &mut |frac| {
                    let pct = (55.0 + frac * 44.0).clamp(55.0, 99.0);
                    update_item_and_emit(&app_c, &dl_c, &id_c, |d| {
                        d.progress = pct;
                        d.speed_bps = 0.0;
                    });
                },
            )
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        fwd.abort();
        let _ = fs::remove_file(&tmp_zip);
        if !remove_cancel_if_gen(cancels, &item.id, run_gen) || !is_download_present(downloads, &item.id) {
            let _ = fs::remove_file(&dst_path);
            return;
        }
        match enc_res {
            Ok(()) => {}
            Err(e) if e == "Cancelled" => {
                let _ = fs::remove_file(&dst_path);
                update_item_and_emit(app, downloads, &item.id, |d| {
                    d.status = "paused".into();
                    d.speed_bps = 0.0;
                    d.stage = None;
                });
                return;
            }
            Err(e) => {
                let _ = fs::remove_file(&dst_path);
                update_item_and_emit(app, downloads, &item.id, |d| {
                    d.status = "error".into();
                    d.speed_bps = 0.0;
                    d.error = Some(e);
                    d.stage = None;
                });
                return;
            }
        }
    } else {
        if !remove_cancel_if_gen(cancels, &item.id, run_gen) || !is_download_present(downloads, &item.id) {
            let _ = fs::remove_file(&tmp_zip);
            return;
        }
        if let Err(e) = crate::state::replace_file_atomic(&tmp_zip, &dst_path) {
            let _ = fs::remove_file(&tmp_zip);
            update_item_and_emit(app, downloads, &item.id, |d| {
                d.status = "error".into();
                d.speed_bps = 0.0;
                d.error = Some(format!("Failed to save Ugoira archive: {}", e));
            });
            return;
        }
    }

    let final_size = fs::metadata(&dst_path).map(|m| m.len()).unwrap_or(dl_bytes);
    let fname = dst_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("ugoira")
        .to_string();
    crate::state::lock_unpoison(&core.dl_runtime).remove(&item.id);
    update_item_and_emit(app, downloads, &item.id, |d| {
        d.status = "done".into();
        d.title = fname;
        d.file_path = dst_path.to_string_lossy().to_string();
        d.downloaded_bytes = final_size;
        d.total_bytes = final_size;
        d.progress = 100.0;
        d.speed_bps = 0.0;
        d.stage = None;
        d.engine = "Pixiv Ugoira".into();
    });
}

#[allow(clippy::too_many_arguments)]
async fn finalize_http_download(
    app: &EventTx,
    downloads: &Arc<Mutex<Vec<DownloadItem>>>,
    runtime: &Arc<Mutex<HashMap<String, DownloadRuntime>>>,
    item: &DownloadItem,
    dl_dir: &Path,
    part_path: &Path,
    final_path: &Path,
    downloaded: u64,
    clear_sparse: bool,
) {
    if clear_sparse {
        if let Ok(f) = OpenOptions::new().write(true).open(part_path) {
            let _ = set_file_sparse(&f, false);
        }
    }
    if let Some((target_ext, quality)) = parse_image_format(&item.format) {
        let same_ext = final_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case(target_ext));
        let (conv_dst, _resv_opt) = if same_ext {
            (final_path.to_path_buf(), None)
        } else {
            let stem = final_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("image");
            let (p, r) = unique_path_reserved(dl_dir, &format!("{}.{}", stem, target_ext));
            (p, Some(r))
        };
        let stage = format!("Converting to {}...", target_ext.to_uppercase());
        update_item_and_emit(app, downloads, &item.id, |d| {
            d.downloaded_bytes = downloaded;
            d.total_bytes = d.total_bytes.max(downloaded);
            d.progress = if d.total_bytes > 0 {
                (downloaded as f64 / d.total_bytes as f64 * 100.0).clamp(0.0, 100.0)
            } else {
                100.0
            };
            d.stage = Some(stage);
            d.speed_bps = 0.0;
        });
        let pp = part_path.to_path_buf();
        let dst_c = conv_dst.clone();
        let conv_res = tokio::task::spawn_blocking(move || {
            let loaded = crate::image_tools::load_image_oriented(&pp)?;
            crate::image_tools::save_image_format(&loaded, &dst_c, target_ext, quality)
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        match conv_res {
            Ok(()) => {
                let _ = fs::remove_file(part_path);
                let out_size = fs::metadata(&conv_dst).map(|m| m.len()).unwrap_or(downloaded);
                let out_name = conv_dst
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("image")
                    .to_string();
                crate::state::lock_unpoison(runtime).remove(&item.id);
                update_item_and_emit(app, downloads, &item.id, |d| {
                    d.status = "done".into();
                    d.title = out_name;
                    d.file_path = conv_dst.to_string_lossy().to_string();
                    d.downloaded_bytes = out_size;
                    d.total_bytes = out_size;
                    d.progress = 100.0;
                    d.speed_bps = 0.0;
                    d.stage = None;
                });
                return;
            }
            Err(e) => {
                let _ = fs::remove_file(&conv_dst);
                update_item_and_emit(app, downloads, &item.id, |d| {
                    d.status = "error".into();
                    d.speed_bps = 0.0;
                    d.stage = None;
                    d.error = Some(format!("Image conversion failed: {}", e));
                });
                return;
            }
        }
    }

    if let Err(e) = crate::state::replace_file_atomic(part_path, final_path) {
        update_item_and_emit(app, downloads, &item.id, |d| {
            d.status = "error".into();
            d.speed_bps = 0.0;
            d.stage = None;
            d.error = Some(format!("Failed to finalize file: {}", e));
        });
        return;
    }
    crate::state::lock_unpoison(runtime).remove(&item.id);
    update_item_and_emit(app, downloads, &item.id, |d| {
        d.status = "done".into();
        d.downloaded_bytes = downloaded;
        d.total_bytes = downloaded;
        d.progress = 100.0;
        d.speed_bps = 0.0;
        d.stage = None;
    });
}

fn claim_or_steal_work(
    slots: &Arc<Mutex<Vec<Arc<AtomicSlot>>>>,
    pending: &Arc<Mutex<Vec<ChunkState>>>,
) -> Option<Arc<AtomicSlot>> {
    if let Some(chunk) = crate::state::lock_unpoison(pending).pop() {
        let slot = Arc::new(AtomicSlot::from_chunk(&chunk));
        crate::state::lock_unpoison(slots).push(Arc::clone(&slot));
        return Some(slot);
    }

    let mut guard = crate::state::lock_unpoison(slots);
    let mut best_idx = None;
    let mut best_rem = 0u64;
    let mut best_cur = 0u64;
    let mut best_end = 0u64;

    for (idx, s) in guard.iter().enumerate() {
        if !s.active.load(Ordering::Acquire) || s.retired.load(Ordering::Acquire) {
            continue;
        }
        let end = s.end.load(Ordering::Acquire);
        let cur = s.current.load(Ordering::Acquire);
        if cur > end {
            continue;
        }
        let rem = end.saturating_sub(cur) + 1;
        if rem >= MIN_STEAL_BYTES && rem > best_rem {
            best_rem = rem;
            best_idx = Some(idx);
            best_cur = cur;
            best_end = end;
        }
    }

    if let Some(idx) = best_idx {
        let new_end = best_cur + best_rem / 2;
        if new_end < best_end
            && guard[idx]
                .end
                .compare_exchange(best_end, new_end, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            // Re-read victim progress after CAS so the stolen range never overlaps written bytes.
            let actual_cur = guard[idx].current.load(Ordering::Acquire);
            let new_start = (new_end + 1).max(actual_cur);
            if new_start > best_end {
                return None;
            }
            let stolen = Arc::new(AtomicSlot {
                start: new_start,
                end: AtomicU64::new(best_end),
                current: AtomicU64::new(new_start),
                active: AtomicBool::new(true),
                retired: AtomicBool::new(false),
            });
            guard.push(Arc::clone(&stolen));
            return Some(stolen);
        }
    }

    None
}

fn snapshot_chunks(
    slots: &Arc<Mutex<Vec<Arc<AtomicSlot>>>>,
    pending: &Arc<Mutex<Vec<ChunkState>>>,
) -> Vec<ChunkState> {
    let mut out: Vec<ChunkState> = crate::state::lock_unpoison(slots)
        .iter()
        .filter_map(|s| s.snapshot())
        .collect();
    out.extend(crate::state::lock_unpoison(pending).iter().cloned());
    out
}

async fn sleep_or_cancel(dur: Duration, cancel_rx: &mut watch::Receiver<bool>) -> bool {
    if *cancel_rx.borrow() {
        return true;
    }
    tokio::select! {
        _ = cancel_rx.changed() => *cancel_rx.borrow(),
        _ = tokio::time::sleep(dur) => false,
    }
}

fn parse_content_range_start(header_val: &str) -> Option<u64> {
    let spec = header_val.trim().strip_prefix("bytes ")?;
    let range_part = spec.split('/').next()?.trim();
    let start_str = range_part.split('-').next()?.trim();
    start_str.parse::<u64>().ok()
}

#[allow(clippy::too_many_arguments)]
async fn download_range_sequential(
    client: &reqwest::Client,
    url: &str,
    part_path: &Path,
    mut chunk: ChunkState,
    total_done: &AtomicU64,
    if_range_val: Option<&str>,
    range_rejected: &AtomicBool,
    cancel_rx: &mut watch::Receiver<bool>,
    can_wait_initial: bool,
    wait_tracker: Option<(&Arc<AtomicUsize>, &Arc<AtomicUsize>)>,
) -> (Result<bool, String>, ChunkState) {
    let mut wait_guard = wait_tracker.map(|(active, waiting)| {
        WorkerWaitGuard::adopted(Arc::clone(active), Arc::clone(waiting))
    });
    let end = chunk.end;
    let mut attempt = 0u32;
    let mut wait_started: Option<Instant> = None;
    let mut wait_attempt = 0u32;

    while chunk.current <= end {
        if *cancel_rx.borrow() {
            return (Ok(true), chunk);
        }
        let range_header = format!("bytes={}-{}", chunk.current, end);
        let mut req = apply_extra_headers(
            client
                .get(url)
                .header(ACCEPT_ENCODING, "identity")
                .header(RANGE, range_header),
            url,
            None,
        );
        if let Some(ir) = if_range_val {
            req = req.header(IF_RANGE, ir);
        }
        let send_res = tokio::select! {
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() {
                    return (Ok(true), chunk);
                }
                continue;
            }
            r = req.send() => r,
        };
        let resp = match send_res {
            Ok(r) if r.status() == StatusCode::PARTIAL_CONTENT => {
                if let Some(cr) = r.headers().get(CONTENT_RANGE).and_then(|v| v.to_str().ok()) {
                    if parse_content_range_start(cr).is_some_and(|s| s != chunk.current) {
                        range_rejected.store(true, Ordering::Release);
                        return (Ok(false), chunk);
                    }
                }
                r
            }
            Ok(r) if r.status() == StatusCode::OK => {
                range_rejected.store(true, Ordering::Release);
                return (Ok(false), chunk);
            }
            Ok(r) => {
                if let Some(g) = wait_guard.as_mut() {
                    g.set_waiting(false);
                }
                attempt += 1;
                if attempt > MAX_RETRIES {
                    return (Err(format!("HTTP {}", r.status())), chunk);
                }
                if sleep_or_cancel(Duration::from_millis(500 * (1u64 << (attempt - 1))), cancel_rx).await {
                    return (Ok(true), chunk);
                }
                continue;
            }
            Err(e) => {
                let can_wait = (can_wait_initial || total_done.load(Ordering::Relaxed) > 0)
                    && is_transient_network_error(&e);
                if can_wait {
                    let started = wait_started.get_or_insert_with(Instant::now);
                    if started.elapsed() >= Duration::from_secs(MAX_NETWORK_WAIT_SECS) {
                        return (Err(e.to_string()), chunk);
                    }
                    wait_attempt += 1;
                    if let Some(g) = wait_guard.as_mut() {
                        g.set_waiting(true);
                    }
                    if sleep_or_cancel(network_backoff(wait_attempt), cancel_rx).await {
                        return (Ok(true), chunk);
                    }
                    continue;
                }
                if let Some(g) = wait_guard.as_mut() {
                    g.set_waiting(false);
                }
                attempt += 1;
                if attempt > MAX_RETRIES {
                    return (Err(e.to_string()), chunk);
                }
                if sleep_or_cancel(Duration::from_millis(500 * (1u64 << (attempt - 1))), cancel_rx).await {
                    return (Ok(true), chunk);
                }
                continue;
            }
        };

        let mut file = match OpenOptions::new().write(true).open(part_path) {
            Ok(f) => f,
            Err(e) => return (Err(e.to_string()), chunk),
        };
        if let Err(e) = file.seek(SeekFrom::Start(chunk.current)) {
            return (Err(e.to_string()), chunk);
        }

        let mut stream = resp.bytes_stream();
        let mut stream_err = None;
        let mut stream_err_transient = false;
        let mut made_progress = false;
        loop {
            tokio::select! {
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() {
                        return (Ok(true), chunk);
                    }
                }
                next = tokio::time::timeout(Duration::from_secs(30), stream.next()) => {
                    match next {
                        Ok(Some(Ok(bytes))) => {
                            throttle_http_bytes(bytes.len()).await;
                            for piece in bytes.chunks(WRITE_CHUNK_BYTES) {
                                if chunk.current > end {
                                    break;
                                }
                                let max_write = (end - chunk.current + 1) as usize;
                                let take = piece.len().min(max_write);
                                // Write straight to File before advancing offset to avoid zero-filled holes.
                                if let Err(e) = file.write_all(&piece[..take]) {
                                    return (Err(e.to_string()), chunk);
                                }
                                chunk.current += take as u64;
                                total_done.fetch_add(take as u64, Ordering::Relaxed);
                                if take > 0 {
                                    made_progress = true;
                                    wait_started = None;
                                    wait_attempt = 0;
                                    if let Some(g) = wait_guard.as_mut() {
                                        g.set_waiting(false);
                                    }
                                }
                            }
                            if chunk.current > end {
                                break;
                            }
                        }
                        Ok(Some(Err(e))) => {
                            stream_err_transient = is_transient_network_error(&e);
                            stream_err = Some(e.to_string());
                            break;
                        }
                        Err(_) => {
                            stream_err_transient = true;
                            stream_err = Some("Connection stalled (timeout)".into());
                            break;
                        }
                        Ok(None) => break,
                    }
                }
            }
        }
        if chunk.current > end {
            return (Ok(false), chunk);
        }
        if made_progress {
            attempt = 0;
            wait_started = None;
            wait_attempt = 0;
        }
        if stream_err_transient && (can_wait_initial || total_done.load(Ordering::Relaxed) > 0) {
            let started = wait_started.get_or_insert_with(Instant::now);
            if started.elapsed() >= Duration::from_secs(MAX_NETWORK_WAIT_SECS) {
                return (
                    Err(stream_err.unwrap_or_else(|| "Incomplete range response".into())),
                    chunk,
                );
            }
            wait_attempt += 1;
            if let Some(g) = wait_guard.as_mut() {
                g.set_waiting(true);
            }
            if sleep_or_cancel(network_backoff(wait_attempt), cancel_rx).await {
                return (Ok(true), chunk);
            }
            continue;
        }
        if let Some(g) = wait_guard.as_mut() {
            g.set_waiting(false);
        }
        if !made_progress {
            attempt += 1;
        }
        if attempt > MAX_RETRIES {
            return (
                Err(stream_err.unwrap_or_else(|| "Incomplete range response".into())),
                chunk,
            );
        }
        if sleep_or_cancel(Duration::from_millis(500 * (1u64 << attempt.saturating_sub(1))), cancel_rx).await {
            return (Ok(true), chunk);
        }
    }
    (Ok(false), chunk)
}

#[allow(clippy::too_many_arguments)]
async fn run_http_download(
    app: EventTx,
    client: reqwest::Client,
    downloads: Arc<Mutex<Vec<DownloadItem>>>,
    cancels: Arc<Mutex<CancelMap>>,
    runtime: Arc<Mutex<HashMap<String, DownloadRuntime>>>,
    persist_lock: Arc<Mutex<()>>,
    app_data_dir: PathBuf,
    item: DownloadItem,
    dl_dir: PathBuf,
    is_resume: bool,
    initial_probe: Option<ProbeResult>,
    run_gen: u64,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let mut active_url = initial_probe
        .as_ref()
        .map(|p| p.final_url.clone())
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| item.url.clone());
    if is_resume && is_gdrive_url(&item.url) && initial_probe.is_none() {
        if let Ok(Some(fresh)) = resolve_gdrive_direct(&client, &item.url).await {
            active_url = fresh.final_url;
        }
    }

    let existing_rt = if is_resume {
        crate::state::lock_unpoison(&runtime).get(&item.id).cloned()
    } else {
        None
    };

    let (final_path, _dl_reservation, part_path, total_bytes, accept_ranges, mut resume_chunks, mut saved_etag, mut saved_lm, restarted_clean) =
        if let Some(rt) = existing_rt {
            let fp = PathBuf::from(&item.file_path);
            let total = item.total_bytes;
            let chunks_valid = rt.chunks.as_ref().is_some()
                && rt.part_path.is_file()
                && total > 0
                && fs::metadata(&rt.part_path)
                    .map(|m| m.len() >= total)
                    .unwrap_or(false);
            let restarted_clean = rt.chunks.is_some() && !chunks_valid;
            let chunks_opt = if restarted_clean {
                // .part vanished or shrunk — discard stale chunk offsets and restart clean.
                let _ = fs::remove_file(&rt.part_path);
                None
            } else {
                rt.chunks
            };
            let resv = {
                let key = dl_path_key(&fp);
                crate::state::lock_unpoison(&RESERVED_DL_PATHS).insert(key.clone());
                DlPathReservation(key)
            };
            (
                fp,
                Some(resv),
                rt.part_path,
                total,
                chunks_opt.is_some(),
                chunks_opt,
                rt.etag,
                rt.last_modified,
                restarted_clean,
            )
        } else {
            let mut total = initial_probe.as_ref().map(|p| p.total_bytes).unwrap_or(0);
            let mut ranges = initial_probe.as_ref().map(|p| p.accept_ranges).unwrap_or(false);
            let mut etag = initial_probe.as_ref().and_then(|p| p.etag.clone());
            let mut lm = initial_probe.as_ref().and_then(|p| p.last_modified.clone());
            let mut ct = initial_probe
                .as_ref()
                .map(|p| p.content_type.clone())
                .unwrap_or_default();
            let mut has_cd_name = initial_probe
                .as_ref()
                .and_then(|p| p.content_disposition.as_deref())
                .and_then(parse_content_disposition_filename)
                .is_some();
            let mut fname = initial_probe
                .as_ref()
                .and_then(|p| p.content_disposition.as_deref())
                .and_then(parse_content_disposition_filename)
                .unwrap_or_else(|| filename_from_url(&active_url));
            if !has_cd_name
                && item.format.starts_with("Image ·")
                && !item.title.is_empty()
                && Path::new(&item.title).extension().is_some()
            {
                has_cd_name = true;
                fname = sanitize_filename(&item.title);
            }

            if total == 0 {
                if *cancel_rx.borrow() || !is_download_present(&downloads, &item.id) {
                    if remove_cancel_if_gen(&cancels, &item.id, run_gen)
                        && is_download_present(&downloads, &item.id)
                    {
                        update_item_and_emit(&app, &downloads, &item.id, |d| {
                            d.status = "paused".into();
                            d.speed_bps = 0.0;
                        });
                    }
                    return;
                }
                let head_res = tokio::select! {
                    _ = cancel_rx.changed() => {
                        if *cancel_rx.borrow() || !is_download_present(&downloads, &item.id) {
                            if remove_cancel_if_gen(&cancels, &item.id, run_gen) && is_download_present(&downloads, &item.id) {
                                update_item_and_emit(&app, &downloads, &item.id, |d| {
                                    d.status = "paused".into();
                                    d.speed_bps = 0.0;
                                });
                            }
                            return;
                        }
                        Err(())
                    }
                    r = apply_extra_headers(
                        client
                            .head(&active_url)
                            .header(ACCEPT_ENCODING, "identity"),
                        &active_url,
                        None,
                    )
                    .send() => r.map_err(|_| ()),
                };
                if let Ok(head) = head_res {
                    if head.status().is_success() {
                        let redir_url = head.url().to_string();
                        if !redir_url.is_empty() {
                            active_url = redir_url;
                            if !has_cd_name {
                                fname = filename_from_url(&active_url);
                            }
                        }
                        if let Some(cd) = head
                            .headers()
                            .get(CONTENT_DISPOSITION)
                            .and_then(|v| v.to_str().ok())
                        {
                            if let Some(parsed_name) = parse_content_disposition_filename(cd) {
                                fname = parsed_name;
                                has_cd_name = true;
                            }
                        }
                        if let Some(len) = head
                            .headers()
                            .get(CONTENT_LENGTH)
                            .and_then(|v| v.to_str().ok())
                        {
                            total = len.parse().unwrap_or(0);
                        }
                        if let Some(ar) = head
                            .headers()
                            .get(ACCEPT_RANGES)
                            .and_then(|v| v.to_str().ok())
                        {
                            ranges = ar.eq_ignore_ascii_case("bytes");
                        }
                        if let Some(hdr_ct) = head
                            .headers()
                            .get(CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                        {
                            if !hdr_ct.is_empty() {
                                ct = hdr_ct.to_string();
                            }
                        }
                        if etag.is_none() {
                            etag = head.headers().get(ETAG).and_then(|v| v.to_str().ok()).map(|s| s.to_string());
                        }
                        if lm.is_none() {
                            lm = head.headers().get(LAST_MODIFIED).and_then(|v| v.to_str().ok()).map(|s| s.to_string());
                        }
                    }
                }
            }

            if total == 0 || (!ranges && total >= MIN_MULTIPART_BYTES) {
                if *cancel_rx.borrow() || !is_download_present(&downloads, &item.id) {
                    if remove_cancel_if_gen(&cancels, &item.id, run_gen)
                        && is_download_present(&downloads, &item.id)
                    {
                        update_item_and_emit(&app, &downloads, &item.id, |d| {
                            d.status = "paused".into();
                            d.speed_bps = 0.0;
                        });
                    }
                    return;
                }
                let probe_res = tokio::select! {
                    _ = cancel_rx.changed() => {
                        if *cancel_rx.borrow() || !is_download_present(&downloads, &item.id) {
                            if remove_cancel_if_gen(&cancels, &item.id, run_gen) && is_download_present(&downloads, &item.id) {
                                update_item_and_emit(&app, &downloads, &item.id, |d| {
                                    d.status = "paused".into();
                                    d.speed_bps = 0.0;
                                });
                            }
                            return;
                        }
                        Err(())
                    }
                    r = apply_extra_headers(
                        client
                            .get(&active_url)
                            .header(ACCEPT_ENCODING, "identity")
                            .header(RANGE, "bytes=0-0"),
                        &active_url,
                        None,
                    )
                    .send() => r.map_err(|_| ()),
                };
                if let Ok(probe) = probe_res {
                    let redir_url = probe.url().to_string();
                    if probe.status().is_success() && !redir_url.is_empty() && initial_probe.is_none() {
                        active_url = redir_url;
                        if !has_cd_name {
                            fname = filename_from_url(&active_url);
                        }
                    }
                    if probe.status() == StatusCode::PARTIAL_CONTENT {
                        ranges = true;
                        if let Some(cr) = probe
                            .headers()
                            .get(CONTENT_RANGE)
                            .and_then(|v| v.to_str().ok())
                        {
                            if let Some(total_str) = cr.split('/').nth(1) {
                                total = total_str.trim().parse().unwrap_or(total);
                            }
                        }
                    } else if probe.status().is_success() && total == 0 {
                        if let Some(len) = probe
                            .headers()
                            .get(CONTENT_LENGTH)
                            .and_then(|v| v.to_str().ok())
                        {
                            total = len.parse().unwrap_or(0);
                        }
                    }
                    if probe.status().is_success() {
                        if let Some(cd) = probe
                            .headers()
                            .get(CONTENT_DISPOSITION)
                            .and_then(|v| v.to_str().ok())
                        {
                            if let Some(parsed_name) = parse_content_disposition_filename(cd) {
                                fname = parsed_name;
                            }
                        }
                        if let Some(hdr_ct) = probe
                            .headers()
                            .get(CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                        {
                            if !hdr_ct.is_empty() {
                                ct = hdr_ct.to_string();
                            }
                        }
                        if etag.is_none() {
                            etag = probe.headers().get(ETAG).and_then(|v| v.to_str().ok()).map(|s| s.to_string());
                        }
                        if lm.is_none() {
                            lm = probe.headers().get(LAST_MODIFIED).and_then(|v| v.to_str().ok()).map(|s| s.to_string());
                        }
                    }
                }
            }

            fname = ensure_filename_ext(fname, &ct, &active_url);
            let (fp, resv) = unique_path_reserved(&dl_dir, &fname);
            let pp = PathBuf::from(format!("{}.part", fp.display()));
            (fp, Some(resv), pp, total, ranges, None, etag, lm, false)
        };

    let mut fallback_to_single = restarted_clean;
    let use_multipart = accept_ranges && total_bytes >= MIN_MULTIPART_BYTES;
    let conn_count = if use_multipart {
        choose_http_conns(total_bytes, item.threads)
    } else {
        1
    };
    let engine_label = if use_multipart && conn_count > 1 {
        format!("Rust HTTP {}-conn", conn_count)
    } else {
        "Rust HTTP".to_string()
    };
    let title = final_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("download.bin")
        .to_string();

    update_item_and_emit(&app, &downloads, &item.id, |d| {
        d.title = title;
        d.engine = engine_label;
        d.total_bytes = total_bytes;
        d.file_path = final_path.to_string_lossy().to_string();
    });

    if total_bytes > 0 {
        let existing = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
        let needed = total_bytes
            .saturating_sub(existing)
            .saturating_add(16 * 1024 * 1024);
        if let Some(avail) = available_disk_bytes(&dl_dir) {
            if avail < needed {
                if remove_cancel_if_gen(&cancels, &item.id, run_gen) {
                    let msg = format!(
                        "Not enough free disk space in save folder (need {:.1} MB, {:.1} MB available)",
                        needed as f64 / (1024.0 * 1024.0),
                        avail as f64 / (1024.0 * 1024.0)
                    );
                    update_item_and_emit(&app, &downloads, &item.id, |d| {
                        d.status = "error".into();
                        d.speed_bps = 0.0;
                        d.error = Some(msg);
                    });
                    persist_downloads_state_locked(&app_data_dir, &downloads, &runtime, Some(&persist_lock));
                }
                return;
            }
        }
    }

    if *cancel_rx.borrow() || !is_download_present(&downloads, &item.id) {
        if remove_cancel_if_gen(&cancels, &item.id, run_gen) && is_download_present(&downloads, &item.id) {
            update_item_and_emit(&app, &downloads, &item.id, |d| {
                d.status = "paused".into();
                d.speed_bps = 0.0;
            });
        }
        return;
    }

    if use_multipart && conn_count > 1 {
        let initial_chunks = resume_chunks.take().unwrap_or_else(|| {
            let chunk_size = total_bytes.div_ceil(conn_count as u64);
            let mut v = Vec::with_capacity(conn_count);
            let mut start = 0u64;
            while start < total_bytes {
                let end = (start + chunk_size - 1).min(total_bytes - 1);
                v.push(ChunkState {
                    start,
                    end,
                    current: start,
                });
                start = end + 1;
            }
            v
        });

        let init_file = OpenOptions::new().create(true).write(true).truncate(false).open(&part_path);
        match init_file {
            Ok(f) => {
                let cur_len = f.metadata().map(|m| m.len()).unwrap_or(0);
                if cur_len < total_bytes {
                    // Mark sparse before pre-allocating so NTFS skips zero-filling gaps between range workers.
                    let _ = set_file_sparse(&f, true);
                    if let Err(e) = f.set_len(total_bytes) {
                        if remove_cancel_if_gen(&cancels, &item.id, run_gen) {
                            update_item_and_emit(&app, &downloads, &item.id, |d| {
                                d.status = "error".into();
                                d.error = Some(format!("Disk pre-allocation failed: {}", e));
                            });
                        }
                        return;
                    }
                }
            }
            Err(e) => {
                if remove_cancel_if_gen(&cancels, &item.id, run_gen) {
                    update_item_and_emit(&app, &downloads, &item.id, |d| {
                        d.status = "error".into();
                        d.error = Some(format!("Failed to create .part file: {}", e));
                    });
                }
                return;
            }
        }

        let already_done: u64 = initial_chunks
            .iter()
            .map(|c| c.current.saturating_sub(c.start))
            .sum();
        let total_done = Arc::new(AtomicU64::new(already_done));

        let slot_arcs: Vec<Arc<AtomicSlot>> = initial_chunks
            .iter()
            .map(|c| Arc::new(AtomicSlot::from_chunk(c)))
            .collect();
        let slots = Arc::new(Mutex::new(slot_arcs.clone()));
        let pending = Arc::new(Mutex::new(Vec::<ChunkState>::new()));

        if is_download_present(&downloads, &item.id) {
            crate::state::lock_unpoison(&runtime).insert(
                item.id.clone(),
                DownloadRuntime {
                    part_path: part_path.clone(),
                    chunks: Some(initial_chunks),
                    etag: saved_etag.clone(),
                    last_modified: saved_lm.clone(),
                    gallery_done: Vec::new(),
                },
            );
            persist_downloads_state_locked(&app_data_dir, &downloads, &runtime, Some(&persist_lock));
        }

        let (abort_tx, _) = watch::channel(false);
        let mut worker_cancel_tx = cancel_rx.clone();
        let fwd_abort_tx = abort_tx.clone();
        let cancel_forwarder = tokio::spawn(async move {
            loop {
                if worker_cancel_tx.changed().await.is_err() {
                    break;
                }
                if *worker_cancel_tx.borrow() {
                    let _ = fwd_abort_tx.send(true);
                    break;
                }
            }
        });

        let shared_url = Arc::new(tokio::sync::RwLock::new(active_url.clone()));
        let gdrive_origin = is_gdrive_url(&item.url).then(|| item.url.clone());
        let range_rejected = Arc::new(AtomicBool::new(false));
        let if_range_val = strong_if_range(saved_etag.as_deref(), saved_lm.as_deref());
        let active_worker_tasks = Arc::new(AtomicUsize::new(0));
        let waiting_workers = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for initial_slot in slot_arcs {
            if initial_slot.current.load(Ordering::Acquire) > initial_slot.end.load(Ordering::Acquire)
            {
                initial_slot.active.store(false, Ordering::Release);
                continue;
            }
            active_worker_tasks.fetch_add(1, Ordering::AcqRel);
            let client = client.clone();
            let shared_url = Arc::clone(&shared_url);
            let worker_item_url = item.url.clone();
            let gdrive_origin = gdrive_origin.clone();
            let part_path = part_path.clone();
            let slots = Arc::clone(&slots);
            let pending = Arc::clone(&pending);
            let total_done = Arc::clone(&total_done);
            let range_rejected = Arc::clone(&range_rejected);
            let if_range_val = if_range_val.clone();
            let worker_active_tasks = Arc::clone(&active_worker_tasks);
            let worker_waiting = Arc::clone(&waiting_workers);
            let mut rx = abort_tx.subscribe();
            let worker_abort = abort_tx.clone();

            handles.push(tokio::spawn(async move {
                let mut wait_guard = WorkerWaitGuard::adopted(worker_active_tasks, worker_waiting);
                let mut current_slot = Some(initial_slot);
                let mut gdrive_refreshed = false;
                while let Some(slot) = current_slot.take() {
                    let mut offset = slot.current.load(Ordering::Acquire);
                    let mut retries = 0u32;
                    let mut rl_hits = 0u32;
                    let mut wait_started: Option<Instant> = None;
                    let mut wait_attempt = 0u32;

                    loop {
                        let cur_end = slot.end.load(Ordering::Acquire);
                        if offset > cur_end {
                            wait_guard.set_waiting(false);
                            slot.active.store(false, Ordering::Release);
                            break;
                        }
                        if *rx.borrow() {
                            return Ok::<bool, String>(true);
                        }

                        let req_url = shared_url.read().await.clone();
                        let range_header = format!("bytes={}-{}", offset, cur_end);
                        let mut req = apply_extra_headers(
                            client
                                .get(&req_url)
                                .header(ACCEPT_ENCODING, "identity")
                                .header(RANGE, range_header),
                            &req_url,
                            None,
                        );
                        if let Some(ref ir) = if_range_val {
                            req = req.header(IF_RANGE, ir);
                        }
                        let send_res = tokio::select! {
                            _ = rx.changed() => {
                                if *rx.borrow() {
                                    return Ok::<bool, String>(true);
                                }
                                continue;
                            }
                            r = req.send() => r,
                        };
                        let resp = match send_res {
                            Ok(r) => r,
                            Err(e) => {
                                let can_wait = (is_resume || total_done.load(Ordering::Relaxed) > 0)
                                    && is_transient_network_error(&e);
                                if can_wait {
                                    let started = wait_started.get_or_insert_with(Instant::now);
                                    if started.elapsed() >= Duration::from_secs(MAX_NETWORK_WAIT_SECS)
                                    {
                                        let _ = worker_abort.send(true);
                                        return Err(e.to_string());
                                    }
                                    wait_attempt += 1;
                                    wait_guard.set_waiting(true);
                                    if sleep_or_cancel(network_backoff(wait_attempt), &mut rx).await
                                    {
                                        return Ok(true);
                                    }
                                    continue;
                                }
                                wait_guard.set_waiting(false);
                                retries += 1;
                                if retries > MAX_RETRIES {
                                    let _ = worker_abort.send(true);
                                    return Err(e.to_string());
                                }
                                if sleep_or_cancel(
                                    Duration::from_millis(500 * (1u64 << (retries - 1))),
                                    &mut rx,
                                )
                                .await
                                {
                                    return Ok(true);
                                }
                                continue;
                            }
                        };

                        let status = resp.status();
                        let is_html = resp
                            .headers()
                            .get(CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .map(|ct| ct.to_ascii_lowercase().contains("text/html"))
                            .unwrap_or(false);
                        if (status == StatusCode::FORBIDDEN || status == StatusCode::GONE || is_html)
                            && !gdrive_refreshed
                        {
                            if let Some(ref origin) = gdrive_origin {
                                gdrive_refreshed = true;
                                if let Ok(Some(fresh)) = resolve_gdrive_direct(&client, origin).await {
                                    *shared_url.write().await = fresh.final_url;
                                    continue;
                                }
                            }
                        }
                        if is_html && gdrive_origin.is_some() {
                            let _ = worker_abort.send(true);
                            return Err("Google Drive returned an HTML error or quota page instead of the file.".into());
                        }
                        if status == StatusCode::TOO_MANY_REQUESTS
                            || status == StatusCode::SERVICE_UNAVAILABLE
                        {
                            wait_guard.set_waiting(false);
                            rl_hits += 1;
                            if rl_hits <= 2 {
                                if sleep_or_cancel(
                                    Duration::from_secs(1u64 << (rl_hits - 1)),
                                    &mut rx,
                                )
                                .await
                                {
                                    return Ok(true);
                                }
                                continue;
                            }
                            let handed_off = {
                                let guard = crate::state::lock_unpoison(&slots);
                                let other_active = guard.iter().any(|s| {
                                    !Arc::ptr_eq(s, &slot)
                                        && s.active.load(Ordering::Acquire)
                                        && !s.retired.load(Ordering::Acquire)
                                });
                                if other_active {
                                    let rem_end = slot.end.load(Ordering::Acquire);
                                    if offset <= rem_end {
                                        crate::state::lock_unpoison(&pending).push(ChunkState {
                                            start: offset,
                                            end: rem_end,
                                            current: offset,
                                        });
                                    }
                                    if offset == slot.start {
                                        slot.retired.store(true, Ordering::Release);
                                    } else {
                                        slot.end.store(offset.saturating_sub(1), Ordering::Release);
                                        slot.current.store(offset, Ordering::Release);
                                    }
                                    slot.active.store(false, Ordering::Release);
                                    true
                                } else {
                                    false
                                }
                            };
                            if handed_off {
                                return Ok(false);
                            }
                            retries += 1;
                            if retries > MAX_RETRIES {
                                let _ = worker_abort.send(true);
                                return Err(format!("HTTP {}", status));
                            }
                            if sleep_or_cancel(Duration::from_secs(2), &mut rx).await {
                                return Ok(true);
                            }
                            continue;
                        }

                        // Server ignored Range or file changed (If-Range -> 200 OK): fall back to single-stream.
                        if status == StatusCode::UNAUTHORIZED {
                            let has_ck = active_cookies_path_existing()
                                .as_deref()
                                .is_some_and(|ck| has_auth_cookie_for_url(ck, &worker_item_url));
                            let _ = worker_abort.send(true);
                            return Err(signin_required_message(&worker_item_url, has_ck));
                        }
                        if status == StatusCode::OK {
                            range_rejected.store(true, Ordering::Release);
                            let _ = worker_abort.send(true);
                            return Ok(false);
                        }
                        if status.is_server_error() {
                            wait_guard.set_waiting(false);
                            retries += 1;
                            if retries > MAX_RETRIES {
                                let _ = worker_abort.send(true);
                                return Err(format!("HTTP {}", status));
                            }
                            if sleep_or_cancel(
                                Duration::from_millis(300 * (1u64 << retries.saturating_sub(1))),
                                &mut rx,
                            )
                            .await
                            {
                                return Ok(true);
                            }
                            continue;
                        }
                        if status != StatusCode::PARTIAL_CONTENT {
                            let _ = worker_abort.send(true);
                            return Err(format!("HTTP {}", status));
                        }
                        if let Some(cr) = resp.headers().get(CONTENT_RANGE).and_then(|v| v.to_str().ok()) {
                            if parse_content_range_start(cr).is_some_and(|s| s != offset) {
                                range_rejected.store(true, Ordering::Release);
                                let _ = worker_abort.send(true);
                                return Ok(false);
                            }
                        }

                        let mut file = OpenOptions::new()
                            .write(true)
                            .open(&part_path)
                            .map_err(|e| {
                                let _ = worker_abort.send(true);
                                e.to_string()
                            })?;
                        file.seek(SeekFrom::Start(offset)).map_err(|e| {
                            let _ = worker_abort.send(true);
                            e.to_string()
                        })?;

                        let mut stream = resp.bytes_stream();
                        let mut stream_err = None;
                        let mut stream_err_transient = false;
                        let mut hit_stolen_end = false;
                        let mut made_progress = false;
                        loop {
                            tokio::select! {
                                _ = rx.changed() => {
                                    if *rx.borrow() {
                                        if let Err(e) = file.flush() {
                                            return Err(e.to_string());
                                        }
                                        return Ok(true);
                                    }
                                }
                                next = tokio::time::timeout(Duration::from_secs(12), stream.next()) => {
                                    match next {
                                        Ok(Some(Ok(bytes))) => {
                                            throttle_http_bytes(bytes.len()).await;
                                            for piece in bytes.chunks(WRITE_CHUNK_BYTES) {
                                                let limit = slot.end.load(Ordering::Acquire);
                                                if offset > limit {
                                                    hit_stolen_end = true;
                                                    break;
                                                }
                                                let max_write = (limit - offset + 1) as usize;
                                                let take = piece.len().min(max_write);
                                                if let Err(e) = file.write_all(&piece[..take]) {
                                                    let _ = worker_abort.send(true);
                                                    return Err(e.to_string());
                                                }
                                                // Re-check stolen end so overlap isn't double-counted.
                                                let prev_offset = offset;
                                                offset += take as u64;
                                                let post_limit = slot.end.load(Ordering::Acquire);
                                                let effective_end = offset.min(post_limit.saturating_add(1));
                                                let counted = effective_end.saturating_sub(prev_offset);
                                                slot.current.store(effective_end, Ordering::Release);
                                                total_done.fetch_add(counted, Ordering::Relaxed);
                                                if take > 0 {
                                                    made_progress = true;
                                                    wait_started = None;
                                                    wait_attempt = 0;
                                                    wait_guard.set_waiting(false);
                                                }
                                                if offset > post_limit {
                                                    hit_stolen_end = true;
                                                    break;
                                                }
                                            }
                                            if hit_stolen_end {
                                                break;
                                            }
                                        }
                                        Ok(Some(Err(e))) => {
                                            stream_err_transient = is_transient_network_error(&e);
                                            stream_err = Some(e.to_string());
                                            break;
                                        }
                                        Err(_) => {
                                            stream_err_transient = true;
                                            stream_err = Some("Connection stalled (timeout)".into());
                                            break;
                                        }
                                        Ok(None) => break,
                                    }
                                }
                            }
                        }

                        if let Err(e) = file.flush() {
                            let _ = worker_abort.send(true);
                            return Err(e.to_string());
                        }
                        drop(file);
                        if hit_stolen_end || offset > slot.end.load(Ordering::Acquire) {
                            wait_guard.set_waiting(false);
                            slot.active.store(false, Ordering::Release);
                            break;
                        }

                        if made_progress {
                            retries = 0;
                            wait_started = None;
                            wait_attempt = 0;
                        }
                        if stream_err_transient && (is_resume || total_done.load(Ordering::Relaxed) > 0) {
                            let started = wait_started.get_or_insert_with(Instant::now);
                            if started.elapsed() >= Duration::from_secs(MAX_NETWORK_WAIT_SECS) {
                                let _ = worker_abort.send(true);
                                return Err(stream_err
                                    .unwrap_or_else(|| "Connection closed prematurely".into()));
                            }
                            wait_attempt += 1;
                            wait_guard.set_waiting(true);
                            if sleep_or_cancel(network_backoff(wait_attempt), &mut rx).await {
                                return Ok(true);
                            }
                            continue;
                        }
                        wait_guard.set_waiting(false);
                        if !made_progress {
                            retries += 1;
                        }
                        if retries > MAX_RETRIES {
                            let _ = worker_abort.send(true);
                            return Err(stream_err
                                .unwrap_or_else(|| "Connection closed prematurely".into()));
                        }
                        if sleep_or_cancel(
                            Duration::from_millis(500 * (1u64 << retries.saturating_sub(1))),
                            &mut rx,
                        )
                        .await
                        {
                            return Ok(true);
                        }
                    }

                    current_slot = claim_or_steal_work(&slots, &pending);
                }
                Ok(false)
            }));
        }

        let rep_app = app.clone();
        let rep_downloads = Arc::clone(&downloads);
        let rep_cancels = Arc::clone(&cancels);
        let rep_done = Arc::clone(&total_done);
        let rep_slots = Arc::clone(&slots);
        let rep_pending = Arc::clone(&pending);
        let rep_runtime = Arc::clone(&runtime);
        let rep_persist = Arc::clone(&persist_lock);
        let rep_active_tasks = Arc::clone(&active_worker_tasks);
        let rep_waiting = Arc::clone(&waiting_workers);
        let rep_data_dir = app_data_dir.clone();
        let rep_part = part_path.clone();
        let rep_etag = saved_etag.clone();
        let rep_lm = saved_lm.clone();
        let rep_id = item.id.clone();
        let (rep_stop_tx, mut rep_stop_rx) = watch::channel(false);
        let mut rep_cancel_rx = cancel_rx.clone();
        let reporter = tokio::spawn(async move {
            let mut last_bytes = rep_done.load(Ordering::Relaxed);
            let mut last_time = Instant::now();
            let mut last_snapshot = Instant::now();
            let mut ema_speed = 0.0f64;
            let mut was_all_waiting = false;
            loop {
                tokio::select! {
                    _ = rep_stop_rx.changed() => break,
                    _ = rep_cancel_rx.changed() => {
                        if *rep_cancel_rx.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(200)) => {
                        let gen_ok = crate::state::lock_unpoison(&rep_cancels)
                            .get(&rep_id)
                            .is_some_and(|(g, _)| *g == run_gen);
                        if !gen_ok {
                            break;
                        }
                        let active_cnt = rep_active_tasks.load(Ordering::Acquire);
                        let waiting_cnt = rep_waiting.load(Ordering::Acquire);
                        let all_waiting = active_cnt > 0 && waiting_cnt >= active_cnt;
                        let now_bytes = rep_done.load(Ordering::Relaxed);
                        let dt = last_time.elapsed().as_secs_f64().max(0.001);
                        let inst = (now_bytes.saturating_sub(last_bytes)) as f64 / dt;
                        ema_speed = if all_waiting {
                            0.0
                        } else {
                            smooth_ema_speed(ema_speed, inst)
                        };
                        last_bytes = now_bytes;
                        last_time = Instant::now();
                        let pct = if total_bytes > 0 {
                            (now_bytes as f64 / total_bytes as f64 * 100.0).clamp(0.0, 100.0)
                        } else {
                            0.0
                        };
                        update_item_and_emit(&rep_app, &rep_downloads, &rep_id, |d| {
                            d.downloaded_bytes = now_bytes;
                            d.progress = pct;
                            d.speed_bps = ema_speed;
                            d.stage = all_waiting.then(|| "Waiting for network...".into());
                        });
                        let entering_wait = all_waiting && !was_all_waiting;
                        was_all_waiting = all_waiting;
                        if (entering_wait || last_snapshot.elapsed() >= Duration::from_secs(2))
                            && is_download_present(&rep_downloads, &rep_id)
                        {
                            last_snapshot = Instant::now();
                            let snap = snapshot_chunks(&rep_slots, &rep_pending);
                            crate::state::lock_unpoison(&rep_runtime).insert(
                                rep_id.clone(),
                                DownloadRuntime {
                                    part_path: rep_part.clone(),
                                    chunks: Some(snap),
                                    etag: rep_etag.clone(),
                                    last_modified: rep_lm.clone(),
                                    gallery_done: Vec::new(),
                                },
                            );
                            persist_downloads_state_locked(
                                &rep_data_dir,
                                &rep_downloads,
                                &rep_runtime,
                                Some(&rep_persist),
                            );
                        }
                    }
                }
            }
        });

        let mut cancelled = false;
        let mut first_err: Option<String> = None;
        for h in handles {
            match h.await {
                Ok(Ok(true)) => cancelled = true,
                Ok(Ok(false)) => {}
                Ok(Err(e)) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e.to_string());
                    }
                }
            }
        }
        cancel_forwarder.abort();

        // Finish any pending ranges left by rate-limited workers before stopping the reporter.
        if !range_rejected.load(Ordering::Acquire)
            && !cancelled
            && first_err.is_none()
            && !*cancel_rx.borrow()
        {
            loop {
                let next_chunk = crate::state::lock_unpoison(&pending).pop();
                let Some(chunk) = next_chunk else {
                    break;
                };
                let seq_url = shared_url.read().await.clone();
                let seq_if_range = strong_if_range(saved_etag.as_deref(), saved_lm.as_deref());
                active_worker_tasks.fetch_add(1, Ordering::AcqRel);
                let seq_can_wait = is_resume || total_done.load(Ordering::Relaxed) > 0;
                let (seq_res, updated_chunk) = download_range_sequential(
                    &client,
                    &seq_url,
                    &part_path,
                    chunk,
                    &total_done,
                    seq_if_range.as_deref(),
                    &range_rejected,
                    &mut cancel_rx,
                    seq_can_wait,
                    Some((&active_worker_tasks, &waiting_workers)),
                )
                .await;
                if range_rejected.load(Ordering::Acquire) {
                    break;
                }
                match seq_res {
                    Ok(true) => {
                        if updated_chunk.current <= updated_chunk.end {
                            crate::state::lock_unpoison(&pending).push(updated_chunk);
                        }
                        cancelled = true;
                        break;
                    }
                    Ok(false) => {
                        crate::state::lock_unpoison(&slots)
                            .push(Arc::new(AtomicSlot::from_chunk(&updated_chunk)));
                    }
                    Err(e) => {
                        if updated_chunk.current <= updated_chunk.end {
                            crate::state::lock_unpoison(&pending).push(updated_chunk);
                        }
                        first_err = Some(e);
                        break;
                    }
                }
            }
        }
        let _ = rep_stop_tx.send(true);
        let _ = reporter.await;

        if range_rejected.load(Ordering::Acquire) && !*cancel_rx.borrow() {
            let _ = fs::remove_file(&part_path);
            saved_etag = None;
            saved_lm = None;
            fallback_to_single = true;
            update_item_and_emit(&app, &downloads, &item.id, |d| {
                d.stage = None;
            });
        } else {
            let present = is_download_present(&downloads, &item.id);
            if !present {
                let _ = remove_cancel_if_gen(&cancels, &item.id, run_gen);
                let _ = fs::remove_file(&part_path);
                return;
            }
            if cancelled || *cancel_rx.borrow() || first_err.is_some() {
                // Persist exact offsets BEFORE remove_cancel_if_gen so an immediate Resume inherits them.
                let saved = snapshot_chunks(&slots, &pending);
                crate::state::lock_unpoison(&runtime).insert(
                    item.id.clone(),
                    DownloadRuntime {
                        part_path: part_path.clone(),
                        chunks: Some(saved),
                        etag: saved_etag.clone(),
                        last_modified: saved_lm.clone(),
                        gallery_done: Vec::new(),
                    },
                );
                persist_downloads_state_locked(&app_data_dir, &downloads, &runtime, Some(&persist_lock));
            }
            if !remove_cancel_if_gen(&cancels, &item.id, run_gen) {
                return;
            }

            if *cancel_rx.borrow() || (cancelled && first_err.is_none()) {
                let done_now: u64 = total_done.load(Ordering::Relaxed);
                update_item_and_emit(&app, &downloads, &item.id, |d| {
                    d.status = "paused".into();
                    d.downloaded_bytes = done_now;
                    d.progress = if total_bytes > 0 {
                        (done_now as f64 / total_bytes as f64 * 100.0).clamp(0.0, 100.0)
                    } else {
                        0.0
                    };
                    d.speed_bps = 0.0;
                    d.stage = None;
                });
                return;
            }

            if let Some(err) = first_err {
                let done_now = total_done.load(Ordering::Relaxed);
                update_item_and_emit(&app, &downloads, &item.id, |d| {
                    d.status = "error".into();
                    d.downloaded_bytes = done_now;
                    d.progress = if total_bytes > 0 {
                        (done_now as f64 / total_bytes as f64 * 100.0).clamp(0.0, 100.0)
                    } else {
                        0.0
                    };
                    d.speed_bps = 0.0;
                    d.stage = None;
                    d.error = Some(err);
                });
                return;
            }

            let all_complete = crate::state::lock_unpoison(&pending).is_empty()
                && crate::state::lock_unpoison(&slots).iter().all(|s| {
                    s.retired.load(Ordering::Acquire)
                        || s.current.load(Ordering::Acquire) > s.end.load(Ordering::Acquire)
                });
            if !all_complete {
                let saved = snapshot_chunks(&slots, &pending);
                crate::state::lock_unpoison(&runtime).insert(
                    item.id.clone(),
                    DownloadRuntime {
                        part_path,
                        chunks: Some(saved),
                        etag: saved_etag,
                        last_modified: saved_lm,
                        gallery_done: Vec::new(),
                    },
                );
                update_item_and_emit(&app, &downloads, &item.id, |d| {
                    d.status = "error".into();
                    d.speed_bps = 0.0;
                    d.stage = None;
                    d.error = Some("Some byte ranges did not finish; click Resume to retry.".into());
                });
                return;
            }

            finalize_http_download(
                &app,
                &downloads,
                &runtime,
                &item,
                &dl_dir,
                &part_path,
                &final_path,
                total_bytes,
                true,
            )
            .await;
            return;
        }
    }

    // Single-stream fallback (servers without Range support, rejected Range, or files < 1 MB) with auto-retry
    if is_download_present(&downloads, &item.id) {
        crate::state::lock_unpoison(&runtime).insert(
            item.id.clone(),
            DownloadRuntime {
                part_path: part_path.clone(),
                chunks: None,
                etag: saved_etag.clone(),
                last_modified: saved_lm.clone(),
                gallery_done: Vec::new(),
            },
        );
    }

    let mut total = total_bytes;
    let mut has_started = is_resume && !fallback_to_single;
    let mut downloaded = if has_started {
        fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0)
    } else {
        0
    };
    let mut high_water = downloaded;
    let mut zero_restarts = 0u32;
    let mut attempt = 0u32;
    let mut wait_started: Option<Instant> = None;
    let mut wait_attempt = 0u32;
    let mut waiting_net = false;
    let mut reset_416_once = false;
    let mut gdrive_refreshed = false;
    let mut cancelled = false;
    let mut last_err: Option<String> = None;

    loop {
        if *cancel_rx.borrow() {
            cancelled = true;
            break;
        }
        let mut existing_len = if !fallback_to_single && has_started {
            fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0)
        } else {
            0
        };
        let mut req = apply_extra_headers(
            client.get(&active_url).header(ACCEPT_ENCODING, "identity"),
            &active_url,
            None,
        );
        if existing_len > 0 {
            req = req.header(RANGE, format!("bytes={}-", existing_len));
            if let Some(ir) = strong_if_range(saved_etag.as_deref(), saved_lm.as_deref()) {
                req = req.header(IF_RANGE, ir);
            }
        }

        let send_res = tokio::select! {
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() {
                    cancelled = true;
                    break;
                }
                continue;
            }
            r = req.send() => r,
        };
        let resp = match send_res {
            Ok(r) => r,
            Err(e) => {
                let can_wait = (is_resume || has_started || downloaded > 0)
                    && is_transient_network_error(&e);
                if can_wait {
                    let started = wait_started.get_or_insert_with(Instant::now);
                    if started.elapsed() >= Duration::from_secs(MAX_NETWORK_WAIT_SECS) {
                        last_err = Some(e.to_string());
                        break;
                    }
                    wait_attempt += 1;
                    if !waiting_net {
                        waiting_net = true;
                        let pct = if total > 0 {
                            (downloaded as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
                        } else {
                            0.0
                        };
                        update_item_and_emit(&app, &downloads, &item.id, |d| {
                            d.downloaded_bytes = downloaded;
                            d.total_bytes = total;
                            d.progress = pct;
                            d.speed_bps = 0.0;
                            d.stage = Some("Waiting for network...".into());
                        });
                        if is_download_present(&downloads, &item.id) {
                            crate::state::lock_unpoison(&runtime).insert(
                                item.id.clone(),
                                DownloadRuntime {
                                    part_path: part_path.clone(),
                                    chunks: None,
                                    etag: saved_etag.clone(),
                                    last_modified: saved_lm.clone(),
                                    gallery_done: Vec::new(),
                                },
                            );
                            persist_downloads_state_locked(
                                &app_data_dir,
                                &downloads,
                                &runtime,
                                Some(&persist_lock),
                            );
                        }
                    }
                    if sleep_or_cancel(network_backoff(wait_attempt), &mut cancel_rx).await {
                        cancelled = true;
                        break;
                    }
                    continue;
                }
                if waiting_net {
                    waiting_net = false;
                    update_item_and_emit(&app, &downloads, &item.id, |d| {
                        d.stage = None;
                    });
                }
                attempt += 1;
                if attempt > MAX_RETRIES {
                    last_err = Some(e.to_string());
                    break;
                }
                if sleep_or_cancel(Duration::from_secs(1u64 << (attempt - 1)), &mut cancel_rx).await {
                    cancelled = true;
                    break;
                }
                continue;
            }
        };

        let status = resp.status();
        if status == StatusCode::RANGE_NOT_SATISFIABLE {
            if total > 0 && existing_len >= total {
                downloaded = existing_len;
                last_err = None;
                break;
            }
            if !reset_416_once {
                reset_416_once = true;
                let _ = fs::remove_file(&part_path);
                downloaded = 0;
                continue;
            }
            last_err = Some("HTTP 416 Range Not Satisfiable".into());
            break;
        }

        let is_html = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|ct| ct.to_ascii_lowercase().contains("text/html"))
            .unwrap_or(false);
        if (status == StatusCode::FORBIDDEN || status == StatusCode::GONE || is_html)
            && is_gdrive_url(&item.url)
            && !gdrive_refreshed
        {
            gdrive_refreshed = true;
            if let Ok(Some(fresh)) = resolve_gdrive_direct(&client, &item.url).await {
                active_url = fresh.final_url;
                continue;
            }
        }
        if is_html && is_gdrive_url(&item.url) {
            last_err = Some("Google Drive returned an HTML error or quota page instead of the file.".into());
            break;
        }

        if status == StatusCode::UNAUTHORIZED {
            let has_ck = active_cookies_path_existing()
                .as_deref()
                .is_some_and(|ck| has_auth_cookie_for_url(ck, &item.url));
            last_err = Some(signin_required_message(&item.url, has_ck));
            break;
        }
        if !status.is_success() {
            if (status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS)
                && attempt < MAX_RETRIES
            {
                if waiting_net {
                    waiting_net = false;
                    update_item_and_emit(&app, &downloads, &item.id, |d| {
                        d.stage = None;
                    });
                }
                attempt += 1;
                if sleep_or_cancel(Duration::from_secs(1u64 << (attempt - 1)), &mut cancel_rx).await {
                    cancelled = true;
                    break;
                }
                continue;
            }
            last_err = Some(format!("HTTP {}", status));
            break;
        }

        if let Some(new_etag) = resp.headers().get(ETAG).and_then(|v| v.to_str().ok()) {
            saved_etag = Some(new_etag.to_string());
        }
        if let Some(new_lm) = resp.headers().get(LAST_MODIFIED).and_then(|v| v.to_str().ok()) {
            saved_lm = Some(new_lm.to_string());
        }
        if is_download_present(&downloads, &item.id) {
            crate::state::lock_unpoison(&runtime).insert(
                item.id.clone(),
                DownloadRuntime {
                    part_path: part_path.clone(),
                    chunks: None,
                    etag: saved_etag.clone(),
                    last_modified: saved_lm.clone(),
                    gallery_done: Vec::new(),
                },
            );
        }

        if status == StatusCode::PARTIAL_CONTENT {
            if let Some(cr) = resp.headers().get(CONTENT_RANGE).and_then(|v| v.to_str().ok()) {
                if let Some(start) = parse_content_range_start(cr) {
                    if start != existing_len && !(start == 0 && existing_len > 0) {
                        // Never write non-zero Content-Range offset bytes at file offset 0.
                        if waiting_net {
                            waiting_net = false;
                            update_item_and_emit(&app, &downloads, &item.id, |d| {
                                d.stage = None;
                            });
                        }
                        attempt += 1;
                        if attempt > MAX_RETRIES {
                            last_err = Some("Server returned mismatched Content-Range offset".into());
                            break;
                        }
                        fallback_to_single = true;
                        if sleep_or_cancel(Duration::from_secs(1u64 << (attempt - 1)), &mut cancel_rx).await {
                            cancelled = true;
                            break;
                        }
                        continue;
                    }
                }
            }
        }
        let mut append_mode = existing_len > 0 && status == StatusCode::PARTIAL_CONTENT;
        if append_mode {
            if let Some(cr) = resp.headers().get(CONTENT_RANGE).and_then(|v| v.to_str().ok()) {
                if parse_content_range_start(cr) == Some(0) {
                    append_mode = false;
                }
            }
        }
        if !append_mode {
            if has_started {
                zero_restarts += 1;
                if zero_restarts > MAX_RETRIES {
                    last_err = Some("Server repeatedly restarted download from byte 0".into());
                    break;
                }
            }
            existing_len = 0;
            // Always refresh total on 200 OK so a shrunk file never loops forever or hits 416.
            total = resp.content_length().unwrap_or(0);
            update_item_and_emit(&app, &downloads, &item.id, |d| {
                d.total_bytes = total;
                d.downloaded_bytes = 0;
                d.progress = 0.0;
            });
        } else if total == 0 {
            total = resp.content_length().map(|l| l + existing_len).unwrap_or(0);
        }

        let file_res = if append_mode {
            OpenOptions::new().create(true).append(true).open(&part_path)
        } else {
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&part_path)
        };
        let file = match file_res {
            Ok(f) => f,
            Err(e) => {
                last_err = Some(e.to_string());
                break;
            }
        };
        let mut writer = BufWriter::with_capacity(FILE_BUFFER_BYTES, file);

        downloaded = existing_len;
        let mut last_bytes = downloaded;
        let mut last_emit = Instant::now();
        let mut last_persist = Instant::now();
        let mut ema_speed = 0.0f64;
        let mut stream = resp.bytes_stream();
        let mut stream_err: Option<String> = None;
        let mut stream_err_transient = false;

        loop {
            tokio::select! {
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() {
                        cancelled = true;
                        break;
                    }
                }
                next = tokio::time::timeout(Duration::from_secs(30), stream.next()) => {
                    match next {
                        Ok(Some(Ok(bytes))) => {
                            throttle_http_bytes(bytes.len()).await;
                            if let Err(e) = writer.write_all(&bytes) {
                                last_err = Some(e.to_string());
                                let _ = writer.flush();
                                if remove_cancel_if_gen(&cancels, &item.id, run_gen) {
                                    update_item_and_emit(&app, &downloads, &item.id, |d| {
                                        d.status = "error".into();
                                        d.speed_bps = 0.0;
                                        d.stage = None;
                                        d.error = last_err.clone();
                                    });
                                }
                                return;
                            }
                            if !bytes.is_empty() {
                                has_started = true;
                                fallback_to_single = false;
                                wait_started = None;
                                wait_attempt = 0;
                                if waiting_net {
                                    waiting_net = false;
                                    update_item_and_emit(&app, &downloads, &item.id, |d| {
                                        d.stage = None;
                                    });
                                }
                            }
                            downloaded += bytes.len() as u64;
                            if last_emit.elapsed() >= Duration::from_millis(200) {
                                let dt = last_emit.elapsed().as_secs_f64().max(0.001);
                                let inst = (downloaded.saturating_sub(last_bytes)) as f64 / dt;
                                ema_speed = smooth_ema_speed(ema_speed, inst);
                                last_bytes = downloaded;
                                last_emit = Instant::now();
                                let pct = if total > 0 {
                                    (downloaded as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
                                } else {
                                    0.0
                                };
                                update_item_and_emit(&app, &downloads, &item.id, |d| {
                                    d.downloaded_bytes = downloaded;
                                    d.total_bytes = total;
                                    d.progress = pct;
                                    d.speed_bps = ema_speed;
                                    d.stage = None;
                                });
                            }
                            if last_persist.elapsed() >= Duration::from_secs(2)
                                && is_download_present(&downloads, &item.id)
                            {
                                last_persist = Instant::now();
                                if let Err(e) = writer.flush() {
                                    stream_err = Some(e.to_string());
                                    stream_err_transient = false;
                                    break;
                                }
                                let pct = if total > 0 {
                                    (downloaded as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
                                } else {
                                    0.0
                                };
                                update_item_and_emit(&app, &downloads, &item.id, |d| {
                                    d.downloaded_bytes = downloaded;
                                    d.total_bytes = total;
                                    d.progress = pct;
                                });
                                persist_downloads_state_locked(
                                    &app_data_dir,
                                    &downloads,
                                    &runtime,
                                    Some(&persist_lock),
                                );
                            }
                        }
                        Ok(Some(Err(e))) => {
                            stream_err_transient = is_transient_network_error(&e);
                            stream_err = Some(e.to_string());
                            break;
                        }
                        Err(_) => {
                            stream_err_transient = true;
                            stream_err = Some("Connection stalled (timeout)".into());
                            break;
                        }
                        Ok(None) => break,
                    }
                }
            }
        }

        if !cancelled && stream_err.is_none() {
            if let Err(e) = writer.flush() {
                stream_err = Some(e.to_string());
                stream_err_transient = false;
            }
        } else {
            let _ = writer.flush();
        }
        drop(writer);

        if cancelled {
            break;
        }
        let incomplete = total > 0 && downloaded < total;
        if stream_err.is_none() && !incomplete {
            last_err = None;
            break;
        }
        let made_progress = downloaded > high_water;
        if made_progress {
            high_water = downloaded;
            attempt = 0;
            wait_started = None;
            wait_attempt = 0;
        }
        if stream_err_transient && (is_resume || has_started || downloaded > 0) {
            let started = wait_started.get_or_insert_with(Instant::now);
            if started.elapsed() >= Duration::from_secs(MAX_NETWORK_WAIT_SECS) {
                last_err = Some(
                    stream_err.unwrap_or_else(|| "Connection closed prematurely".into()),
                );
                break;
            }
            wait_attempt += 1;
            if !waiting_net {
                waiting_net = true;
                let pct = if total > 0 {
                    (downloaded as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
                } else {
                    0.0
                };
                update_item_and_emit(&app, &downloads, &item.id, |d| {
                    d.downloaded_bytes = downloaded;
                    d.total_bytes = total;
                    d.progress = pct;
                    d.speed_bps = 0.0;
                    d.stage = Some("Waiting for network...".into());
                });
                if is_download_present(&downloads, &item.id) {
                    crate::state::lock_unpoison(&runtime).insert(
                        item.id.clone(),
                        DownloadRuntime {
                            part_path: part_path.clone(),
                            chunks: None,
                            etag: saved_etag.clone(),
                            last_modified: saved_lm.clone(),
                            gallery_done: Vec::new(),
                        },
                    );
                    persist_downloads_state_locked(
                        &app_data_dir,
                        &downloads,
                        &runtime,
                        Some(&persist_lock),
                    );
                }
            }
            if sleep_or_cancel(network_backoff(wait_attempt), &mut cancel_rx).await {
                cancelled = true;
                break;
            }
            continue;
        }
        if waiting_net {
            waiting_net = false;
            update_item_and_emit(&app, &downloads, &item.id, |d| {
                d.stage = None;
            });
        }
        if !made_progress {
            attempt += 1;
        }
        if attempt > MAX_RETRIES {
            last_err = Some(
                stream_err.unwrap_or_else(|| "Connection closed prematurely".into()),
            );
            break;
        }
        if sleep_or_cancel(Duration::from_secs(1u64 << attempt.saturating_sub(1)), &mut cancel_rx).await {
            cancelled = true;
            break;
        }
    }

    let present = is_download_present(&downloads, &item.id);
    if !present {
        let _ = remove_cancel_if_gen(&cancels, &item.id, run_gen);
        let _ = fs::remove_file(&part_path);
        return;
    }
    if cancelled || last_err.is_some() {
        crate::state::lock_unpoison(&runtime).insert(
            item.id.clone(),
            DownloadRuntime {
                part_path: part_path.clone(),
                chunks: None,
                etag: saved_etag.clone(),
                last_modified: saved_lm.clone(),
                gallery_done: Vec::new(),
            },
        );
        persist_downloads_state_locked(&app_data_dir, &downloads, &runtime, Some(&persist_lock));
    }
    if !remove_cancel_if_gen(&cancels, &item.id, run_gen) {
        return;
    }

    if cancelled {
        update_item_and_emit(&app, &downloads, &item.id, |d| {
            d.status = "paused".into();
            d.downloaded_bytes = downloaded;
            d.progress = if total > 0 {
                (downloaded as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            d.speed_bps = 0.0;
            d.stage = None;
        });
        return;
    }

    if let Some(err) = last_err {
        update_item_and_emit(&app, &downloads, &item.id, |d| {
            d.status = "error".into();
            d.downloaded_bytes = downloaded;
            d.progress = if total > 0 {
                (downloaded as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            d.speed_bps = 0.0;
            d.stage = None;
            d.error = Some(err);
        });
        return;
    }

    finalize_http_download(
        &app,
        &downloads,
        &runtime,
        &item,
        &dl_dir,
        &part_path,
        &final_path,
        downloaded,
        false,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn normalizes_public_urls_and_cloud_shares() {
        assert_eq!(
            normalize_download_url("https://www.dropbox.com/s/abc123/file.zip?dl=0").unwrap(),
            "https://www.dropbox.com/s/abc123/file.zip?dl=1"
        );
        assert_eq!(
            normalize_download_url("https://www.dropbox.com/s/abc123/file.zip").unwrap(),
            "https://www.dropbox.com/s/abc123/file.zip?dl=1"
        );
        assert_eq!(
            normalize_download_url(
                "https://drive.google.com/file/d/1AbCdEfGhIjKl/view?usp=sharing"
            )
            .unwrap(),
            "https://drive.usercontent.google.com/download?id=1AbCdEfGhIjKl&export=download&confirm=t"
        );
        assert_eq!(
            normalize_download_url("https://drive.google.com/open?id=XYZ999").unwrap(),
            "https://drive.usercontent.google.com/download?id=XYZ999&export=download&confirm=t"
        );
        assert_eq!(
            normalize_download_url(
                "https://drive.usercontent.google.com/download?id=1_jGkogfEF0usLwtosEN6hbArtCAC3qYJ&authuser=0"
            )
            .unwrap(),
            "https://drive.usercontent.google.com/download?id=1_jGkogfEF0usLwtosEN6hbArtCAC3qYJ&export=download&confirm=t"
        );
        assert!(is_gdrive_url(
            "https://drive.usercontent.google.com/download?id=abc&export=download&confirm=t"
        ));
        assert_eq!(
            normalize_download_url("example.com/archive.tar.gz").unwrap(),
            "https://example.com/archive.tar.gz"
        );
        assert!(normalize_download_url("").is_err());
        assert!(normalize_download_url("javascript:alert(1)").is_err());
        assert!(normalize_download_url("file:///C:/Windows/win.ini").is_err());
        assert!(normalize_download_url("data:text/html,hi").is_err());
    }

    #[test]
    fn parses_gdrive_virus_scan_form_and_rejects_private_login() {
        let scan_html = r#"<html><body><form id="download-form" action="https://drive.usercontent.google.com/download" method="get"><input type="hidden" name="id" value="1_jGkogfEF0us"><input type="hidden" name="export" value="download"><input type="hidden" name="confirm" value="t"><input type="hidden" name="uuid" value="abcd-1234"></form></body></html>"#;
        let resolved = parse_gdrive_confirm_form(scan_html).unwrap().unwrap();
        assert!(resolved.starts_with("https://drive.usercontent.google.com/download?"));
        assert!(resolved.contains("id=1_jGkogfEF0us"));
        assert!(resolved.contains("uuid=abcd-1234"));
        assert!(resolved.contains("confirm=t"));

        let login_html = r#"<html><a href="https://accounts.google.com/ServiceLogin?continue=...">Sign in</a></html>"#;
        assert!(parse_gdrive_confirm_form(login_html).is_err());
    }

    #[test]
    fn builds_curated_media_formats_and_parses_heights() {
        let labels = build_video_quality_labels(&[
            (1440, 60.0),
            (1080, 60.0),
            (720, 60.0),
            (480, 30.0),
            (360, 30.0),
            (240, 30.0),
            (144, 30.0),
        ]);
        assert_eq!(
            labels,
            vec!["1440p60", "1080p60", "720p60", "480p", "360p", "240p", "144p"]
        );
        assert_eq!(build_video_quality_labels(&[]), vec!["Best"]);
        assert_eq!(parse_target_video_height("Video · 4320p · MP4"), Some(4320));
        assert_eq!(parse_target_video_height("Video · 4K (2160p)"), Some(2160));
        assert_eq!(parse_target_video_height("Video · 1440p60 · MP4"), Some(1440));
        assert_eq!(parse_target_video_height("Video · 360p"), Some(360));
        assert_eq!(parse_target_video_height("Video · 240p · MP4"), Some(240));
        assert_eq!(parse_target_video_height("Video · 144p · MP4"), Some(144));
        assert_eq!(parse_target_video_height("Video · Best MP4"), None);
    }

    #[test]
    fn decides_engine_from_probe_headers_and_mode() {
        let zip_probe = ProbeResult {
            final_url: "https://example.com/file.zip".into(),
            status: 200,
            content_type: "application/zip".into(),
            content_disposition: Some("attachment; filename=\"file.zip\"".into()),
            total_bytes: 1024,
            accept_ranges: true,
            etag: None,
            last_modified: None,
        };
        assert_eq!(
            decide_engine_from_probe("https://example.com/file.zip", "Auto", false, Some(&zip_probe))
                .unwrap(),
            "Rust HTTP"
        );

        let html_probe = ProbeResult {
            final_url: "https://site.example/watch".into(),
            status: 200,
            content_type: "text/html; charset=utf-8".into(),
            content_disposition: None,
            total_bytes: 0,
            accept_ranges: false,
            etag: None,
            last_modified: None,
        };
        assert_eq!(
            decide_engine_from_probe("https://site.example/watch", "Auto", false, Some(&html_probe))
                .unwrap(),
            "yt-dlp"
        );
        assert_eq!(
            decide_engine_from_probe("https://cdn.example/live/master.m3u8", "Auto", false, None)
                .unwrap(),
            "yt-dlp"
        );
        assert_eq!(
            decide_engine_from_probe("https://example.com/file.zip", "Auto", true, Some(&zip_probe))
                .unwrap(),
            "yt-dlp"
        );

        let private_probe = ProbeResult {
            final_url: "https://example.com/secret.zip".into(),
            status: 401,
            content_type: "text/html".into(),
            content_disposition: None,
            total_bytes: 0,
            accept_ranges: false,
            etag: None,
            last_modified: None,
        };
        assert!(decide_engine_from_probe(
            "https://example.com/secret.zip",
            "Auto",
            false,
            Some(&private_probe)
        )
        .is_err());
    }

    #[test]
    fn classifies_ytdlp_errors_clearly() {
        assert_eq!(
            classify_ytdlp_error("ERROR: Private video. Sign in if you've been granted access", true),
            "This site requires sign-in to download this link."
        );
        assert_eq!(
            classify_ytdlp_error("ERROR: Use --cookies-from-browser for authentication", true),
            "This site requires sign-in to download this link."
        );
        assert_eq!(
            classify_ytdlp_error_for_url(
                "https://www.youtube.com/watch?v=abc",
                "ERROR: Private video. Sign in",
                true,
                false
            ),
            "YouTube requires sign-in to download this link."
        );
        assert_eq!(
            classify_ytdlp_error_for_url(
                "https://www.youtube.com/watch?v=abc",
                "ERROR: Private video. Sign in",
                true,
                true
            ),
            "YouTube requires signing in again to download this link."
        );
        assert!(classify_ytdlp_error("ERROR: Unsupported URL: https://example.com/about", true)
            .contains("No downloadable file or media"));
        assert!(classify_ytdlp_error("ERROR: Requested format is not available", false)
            .contains("FFmpeg"));
    }

    #[test]
    fn parses_netscape_cookies_and_enforces_domain_path_secure_expiry_and_crlf() {
        let sample = concat!(
            "# Netscape HTTP Cookie File\r\n",
            "\r\n",
            "#HttpOnly_.pixiv.net\tTRUE\t/\tTRUE\t0\tPHPSESSID\tabc123\r\n",
            "www.pixiv.net\tFALSE\t/en/\tTRUE\t0\tlang_en\t1\r\n",
            ".pixiv.net\tTRUE\t/\tFALSE\t1000\texpired_tok\told\r\n",
            ".youtube.com\tTRUE\t/\tTRUE\t0\tSID\tyt_val\r\n",
            ".pixiv.net\tTRUE\t/\tTRUE\t0\tbad;name\tval\r\n",
            ".pixiv.net\tTRUE\t/\tTRUE\t0\tbad_val\tfoo\r\n",
        );
        let parsed = parse_netscape_cookies(sample);
        assert_eq!(parsed.len(), 5);
        assert!(parsed.iter().all(|c| c.name != "bad;name"));

        let now = 1_800_000_000i64;
        let pixiv_en = build_cookie_header_from_list(
            &parsed,
            "https://www.pixiv.net/en/artworks/153837058",
            now,
        )
        .expect("expected pixiv cookies");
        assert!(pixiv_en.contains("PHPSESSID=abc123"));
        assert!(pixiv_en.contains("lang_en=1"));
        assert!(!pixiv_en.contains("expired_tok"));
        assert!(!pixiv_en.contains("yt_val"));

        // Secure cookies must NOT be sent over plain HTTP.
        assert_eq!(
            build_cookie_header_from_list(
                &parsed,
                "http://www.pixiv.net/en/artworks/153837058",
                now
            ),
            None
        );
        // Suffix-spoofed domain and unrelated hosts must NEVER receive Pixiv cookies.
        assert_eq!(
            build_cookie_header_from_list(&parsed, "https://evilpixiv.net/en/", now),
            None
        );
        assert_eq!(
            build_cookie_header_from_list(&parsed, "https://example.com/", now),
            None
        );

        let dir = tempfile::tempdir().unwrap();
        let valid_file = dir.path().join("cookies.txt");
        fs::write(&valid_file, sample).unwrap();
        assert_eq!(validate_cookies_file(&valid_file).unwrap(), 5);

        let bad_file = dir.path().join("empty.txt");
        fs::write(&bad_file, "# just comments\nnot a cookie line\n").unwrap();
        assert!(validate_cookies_file(&bad_file).is_err());

        // format_netscape_cookies -> parse_netscape_cookies round-trip preserves flags
        let formatted = format_netscape_cookies(&parsed);
        let reparsed = parse_netscape_cookies(&formatted);
        assert_eq!(reparsed, parsed);

        // signin_url_for_link maps major platforms cleanly
        assert_eq!(
            signin_url_for_link("https://www.pixiv.net/en/artworks/153837058"),
            "https://accounts.pixiv.net/login"
        );
        assert_eq!(
            signin_url_for_link("https://x.com/user/status/123"),
            "https://x.com/i/flow/login"
        );
        assert_eq!(
            signin_url_for_link("https://www.tiktok.com/@a/photo/1"),
            "https://www.tiktok.com/login"
        );
        assert_eq!(
            signin_url_for_link("https://www.instagram.com/p/abc/"),
            "https://www.instagram.com/accounts/login/"
        );
        assert_eq!(
            signin_url_for_link("https://www.reddit.com/r/rust/"),
            "https://www.reddit.com/login/"
        );
        assert!(signin_url_for_link("https://youtu.be/abc").contains("service=youtube"));
        assert_eq!(
            signin_url_for_link("https://example.org/file"),
            "https://example.org/file"
        );
        assert_eq!(signin_url_for_link(""), "");

        // site_display_name & signin_required_message
        assert_eq!(site_display_name("https://www.pixiv.net/en/artworks/153837058"), "Pixiv");
        assert_eq!(site_display_name("https://x.com/user/status/123"), "X");
        assert_eq!(site_display_name("https://www.tiktok.com/@a/photo/1"), "TikTok");
        assert_eq!(site_display_name("https://youtu.be/abc"), "YouTube");
        assert_eq!(site_display_name("https://www.instagram.com/p/abc/"), "Instagram");
        assert_eq!(site_display_name("https://www.reddit.com/r/rust/"), "Reddit");
        assert_eq!(site_display_name("https://drive.google.com/file/d/1/view"), "Google Drive");
        assert_eq!(site_display_name("https://www.example.org/file"), "example.org");
        assert_eq!(
            signin_required_message("https://www.pixiv.net/en/artworks/153837058", false),
            "Pixiv requires sign-in to download this link."
        );
        assert_eq!(
            signin_required_message("https://www.pixiv.net/en/artworks/153837058", true),
            "Pixiv requires signing in again to download this link."
        );
    }

    #[test]
    fn chooses_adaptive_connection_counts() {
        assert_eq!(choose_http_conns(500_000, 0), 1);
        assert_eq!(choose_http_conns(4 * 1024 * 1024, 0), 8);
        assert_eq!(choose_http_conns(16 * 1024 * 1024, 0), 16);
        assert_eq!(choose_http_conns(128 * 1024 * 1024, 0), 24);
        assert_eq!(choose_http_conns(512 * 1024 * 1024, 0), 24);
        assert_eq!(choose_http_conns(10 * 1024 * 1024, 32), 32);
        assert_eq!(choose_http_conns(1024 * 1024, 32), 4);
    }

    #[test]
    fn v240_known_media_hosts_fast_path() {
        assert!(is_known_media_host("https://www.youtube.com/watch?v=abc"));
        assert!(is_known_media_host("https://youtu.be/abc"));
        assert!(is_known_media_host("https://www.tiktok.com/@u/video/123"));
        assert!(is_known_media_host("https://x.com/u/status/123"));
        assert!(!is_known_media_host("https://example.com/file.zip"));
    }

    #[test]
    fn sanitizes_windows_filenames() {
        assert_eq!(sanitize_filename("my:bad*file?.mp4"), "my_bad_file_.mp4");
        assert_eq!(sanitize_filename("   ...  "), "download.bin");
        assert_eq!(
            parse_content_disposition_filename("attachment; filename=\"report 2026.pdf\""),
            Some("report 2026.pdf".into())
        );
        assert_eq!(
            parse_content_disposition_filename("attachment; filename*=UTF-8''C++_Guide.pdf"),
            Some("C++_Guide.pdf".into())
        );
        assert_eq!(
            parse_content_disposition_filename(
                "attachment; filename*=UTF-8''B%C3%A1o%20c%C3%A1o+1.docx"
            ),
            Some("Báo cáo+1.docx".into())
        );
    }

    #[test]
    fn rewrites_google_workspace_public_export_urls() {
        assert_eq!(
            normalize_download_url("https://docs.google.com/document/d/abc123/edit?usp=sharing")
                .unwrap(),
            "https://docs.google.com/document/d/abc123/export?format=docx"
        );
        assert_eq!(
            normalize_download_url("https://docs.google.com/spreadsheets/d/xyz789/view").unwrap(),
            "https://docs.google.com/spreadsheets/d/xyz789/export?format=xlsx"
        );
        assert_eq!(
            normalize_download_url("https://docs.google.com/presentation/d/ppt456/edit").unwrap(),
            "https://docs.google.com/presentation/d/ppt456/export?format=pptx"
        );
    }

    #[test]
    fn checks_disk_space_and_blocks_duplicate_active_urls() {
        let avail = available_disk_bytes(&std::env::temp_dir());
        #[cfg(windows)]
        assert!(avail.unwrap_or(0) > 0);
        let _ = avail;

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = AppCore::load(tx);
        let make = |status: &str| DownloadItem {
            id: Uuid::new_v4().to_string(),
            title: "t".into(),
            url: "https://example.com/same.zip".into(),
            engine: "Rust HTTP".into(),
            format: "Direct HTTP".into(),
            status: status.into(),
            downloaded_bytes: 0,
            total_bytes: 0,
            progress: 0.0,
            speed_bps: 0.0,
            file_path: String::new(),
            error: None,
            playlist: false,
            threads: 0,
            stage: None,
        };
        core.downloads.lock().unwrap().push(make("done"));
        assert!(!has_active_download_for_url(&core, "https://example.com/same.zip"));
        core.downloads.lock().unwrap().push(make("queued"));
        assert!(has_active_download_for_url(&core, "https://example.com/same.zip"));
    }

    #[tokio::test]
    async fn single_stream_drop_auto_retries_byte_exact() {
        let payload: Arc<Vec<u8>> = Arc::new(
            (0..200_000usize)
                .map(|i| ((i.wrapping_mul(13) ^ (i >> 4)) & 0xFF) as u8)
                .collect(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let data = Arc::clone(&payload);
        let server = tokio::spawn(async move {
            let mut hit = 0usize;
            while let Ok((mut socket, _)) = listener.accept().await {
                hit += 1;
                let mut buf = vec![0u8; 2048];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("HEAD ") {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                        data.len()
                    );
                    let _ = socket.write_all(hdr.as_bytes()).await;
                    continue;
                }
                if hit <= 2 {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                        data.len()
                    );
                    let _ = socket.write_all(hdr.as_bytes()).await;
                    let _ = socket.write_all(&data[..50_000]).await;
                    drop(socket);
                } else {
                    let start = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split('=').nth(1))
                        .and_then(|r| r.split('-').next())
                        .and_then(|s| s.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    let slice = &data[start..];
                    let hdr = if start > 0 {
                        format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                            slice.len(),
                            start,
                            data.len() - 1,
                            data.len()
                        )
                    } else {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                            slice.len()
                        )
                    };
                    let _ = socket.write_all(hdr.as_bytes()).await;
                    let _ = socket.write_all(slice).await;
                    break;
                }
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let dl_dir = dir.path().join("dl");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&dl_dir).unwrap();

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let client = reqwest::Client::builder().tcp_nodelay(true).build().unwrap();
        let downloads = Arc::new(Mutex::new(Vec::new()));
        let cancels = Arc::new(Mutex::new(HashMap::new()));
        let runtime = Arc::new(Mutex::new(HashMap::new()));
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let item = DownloadItem {
            id: "ss-retry".into(),
            title: "small.bin".into(),
            url: format!("http://{}/small.bin", addr),
            engine: "Rust HTTP".into(),
            format: "Direct HTTP".into(),
            status: "active".into(),
            downloaded_bytes: 0,
            total_bytes: 0,
            progress: 0.0,
            speed_bps: 0.0,
            file_path: String::new(),
            error: None,
            playlist: false,
            threads: 1,
            stage: None,
        };
        downloads.lock().unwrap().push(item.clone());
        cancels.lock().unwrap().insert(item.id.clone(), (1u64, cancel_tx));

        run_http_download(
            tx,
            client,
            Arc::clone(&downloads),
            cancels,
            runtime,
            Arc::new(Mutex::new(())),
            data_dir,
            item,
            dl_dir.clone(),
            false,
            None,
            1u64,
            cancel_rx,
        )
        .await;
        server.abort();

        let done_item = downloads.lock().unwrap()[0].clone();
        assert_eq!(done_item.status, "done", "error={:?}", done_item.error);
        let got = fs::read(&done_item.file_path).unwrap();
        assert_eq!(got, *payload);
    }

    #[test]
    fn parses_ytdlp_sizes_and_utf8_lines() {
        assert_eq!(parse_human_size("10.00MiB/s"), Some(10_485_760));
        assert_eq!(parse_human_size("~42.5MB"), Some(42_500_000));
        assert_eq!(parse_human_size("N/A"), None);
        let non_utf8 = b"HUSTFY_TITLE|Ki\xeap n\xb9n\r\n";
        let decoded = decode_lossy_line(non_utf8);
        assert!(decoded.starts_with("HUSTFY_TITLE|Ki"));
    }

    async fn spawn_range_server(
        payload: Arc<Vec<u8>>,
        throttle_first_range: bool,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let data = Arc::clone(&payload);
                tokio::spawn(async move {
                    loop {
                        let mut buf = vec![0u8; 4096];
                        let n = match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let first_line = req.lines().next().unwrap_or("");
                        let is_head = first_line.starts_with("HEAD ");
                        let range_line = req
                            .lines()
                            .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                            .map(|l| l.split_once(':').unwrap().1.trim().to_string());

                        if is_head {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nAccept-Ranges: bytes\r\nConnection: keep-alive\r\n\r\n",
                                data.len()
                            );
                            if socket.write_all(hdr.as_bytes()).await.is_err() {
                                break;
                            }
                            continue;
                        }

                        if let Some(rl) = range_line {
                            let spec = rl.trim_start_matches("bytes=");
                            let (s_str, e_str) = spec.split_once('-').unwrap_or(("0", ""));
                            let start: usize = s_str.parse().unwrap_or(0);
                            let end: usize = e_str
                                .parse()
                                .unwrap_or(data.len().saturating_sub(1))
                                .min(data.len().saturating_sub(1));
                            if start > end || start >= data.len() {
                                let _ = socket
                                    .write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n")
                                    .await;
                                continue;
                            }
                            let slice = &data[start..=end];
                            let hdr = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                                slice.len(),
                                start,
                                end,
                                data.len()
                            );
                            if socket.write_all(hdr.as_bytes()).await.is_err() {
                                break;
                            }
                            let slow = throttle_first_range && start == 0 && slice.len() > 100;
                            if slow {
                                for chunk in slice.chunks(64 * 1024) {
                                    if socket.write_all(chunk).await.is_err() {
                                        break;
                                    }
                                    tokio::time::sleep(Duration::from_millis(8)).await;
                                }
                            } else {
                                let _ = socket.write_all(slice).await;
                            }
                            break;
                        } else {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                                data.len()
                            );
                            let _ = socket.write_all(hdr.as_bytes()).await;
                            let _ = socket.write_all(&data).await;
                            break;
                        }
                    }
                });
            }
        });
        (format!("http://{}/blob.bin", addr), handle)
    }

    #[tokio::test]
    async fn work_stealing_multipart_download_is_byte_exact() {
        let len = 6 * 1024 * 1024usize;
        let payload: Arc<Vec<u8>> = Arc::new(
            (0..len)
                .map(|i| ((i.wrapping_mul(31) ^ (i >> 8)) & 0xFF) as u8)
                .collect(),
        );
        let (url, server) = spawn_range_server(Arc::clone(&payload), true).await;

        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let dl_dir = dir.path().join("dl");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&dl_dir).unwrap();

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let client = reqwest::Client::builder().tcp_nodelay(true).build().unwrap();
        let downloads = Arc::new(Mutex::new(Vec::new()));
        let cancels = Arc::new(Mutex::new(HashMap::new()));
        let runtime = Arc::new(Mutex::new(HashMap::new()));
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let item = DownloadItem {
            id: "ws-test".into(),
            title: "blob.bin".into(),
            url,
            engine: "Rust HTTP".into(),
            format: "Direct HTTP".into(),
            status: "active".into(),
            downloaded_bytes: 0,
            total_bytes: 0,
            progress: 0.0,
            speed_bps: 0.0,
            file_path: String::new(),
            error: None,
            playlist: false,
            threads: 8,
            stage: None,
        };
        downloads.lock().unwrap().push(item.clone());
        cancels.lock().unwrap().insert(item.id.clone(), (1u64, cancel_tx));

        run_http_download(
            tx,
            client,
            Arc::clone(&downloads),
            cancels,
            runtime,
            Arc::new(Mutex::new(())),
            data_dir,
            item,
            dl_dir.clone(),
            false,
            None,
            1u64,
            cancel_rx,
        )
        .await;
        server.abort();

        let done_item = downloads.lock().unwrap()[0].clone();
        assert_eq!(done_item.status, "done", "error={:?}", done_item.error);
        let got = fs::read(&done_item.file_path).unwrap();
        assert_eq!(got.len(), payload.len());
        assert_eq!(got, *payload);
    }

    #[tokio::test]
    async fn pause_persist_reload_and_resume_completes_byte_exact() {
        let len = 4 * 1024 * 1024usize;
        let payload: Arc<Vec<u8>> = Arc::new(
            (0..len)
                .map(|i| ((i.wrapping_mul(17) ^ (i >> 5)) & 0xFF) as u8)
                .collect(),
        );
        let (url, server) = spawn_range_server(Arc::clone(&payload), true).await;

        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let dl_dir = dir.path().join("dl");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&dl_dir).unwrap();

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let client = reqwest::Client::builder().tcp_nodelay(true).build().unwrap();
        let downloads = Arc::new(Mutex::new(Vec::new()));
        let cancels = Arc::new(Mutex::new(HashMap::new()));
        let runtime = Arc::new(Mutex::new(HashMap::new()));
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let item = DownloadItem {
            id: "resume-test".into(),
            title: "blob.bin".into(),
            url: url.clone(),
            engine: "Rust HTTP".into(),
            format: "Direct HTTP".into(),
            status: "active".into(),
            downloaded_bytes: 0,
            total_bytes: 0,
            progress: 0.0,
            speed_bps: 0.0,
            file_path: String::new(),
            error: None,
            playlist: false,
            threads: 8,
            stage: None,
        };
        downloads.lock().unwrap().push(item.clone());
        cancels.lock().unwrap().insert(item.id.clone(), (1u64, cancel_tx.clone()));

        let tx2 = tx.clone();
        let client2 = client.clone();
        let dl2 = Arc::clone(&downloads);
        let c2 = Arc::clone(&cancels);
        let rt2 = Arc::clone(&runtime);
        let pl2 = Arc::new(Mutex::new(()));
        let dd2 = data_dir.clone();
        let dldir2 = dl_dir.clone();
        let handle = tokio::spawn(async move {
            run_http_download(
                tx2, client2, dl2, c2, rt2, pl2, dd2, item, dldir2, false, None, 1u64, cancel_rx,
            )
            .await;
        });

        tokio::time::sleep(Duration::from_millis(60)).await;
        let _ = cancel_tx.send(true);
        handle.await.unwrap();
        persist_downloads_state_locked(&data_dir, &downloads, &runtime, None);

        // Simulate app restart
        let (loaded_items, loaded_rts) = load_persisted_downloads(&data_dir);
        assert_eq!(loaded_items.len(), 1);
        assert_eq!(loaded_items[0].status, "paused");
        let resumed_item = loaded_items[0].clone();
        assert!(loaded_rts.contains_key(&resumed_item.id));

        let downloads2 = Arc::new(Mutex::new(loaded_items));
        let cancels2 = Arc::new(Mutex::new(HashMap::new()));
        let runtime2 = Arc::new(Mutex::new(loaded_rts));
        let (cancel_tx2, cancel_rx2) = watch::channel(false);
        cancels2.lock().unwrap().insert(resumed_item.id.clone(), (2u64, cancel_tx2));

        run_http_download(
            tx,
            client,
            Arc::clone(&downloads2),
            cancels2,
            runtime2,
            Arc::new(Mutex::new(())),
            data_dir,
            resumed_item,
            dl_dir,
            true,
            None,
            2u64,
            cancel_rx2,
        )
        .await;
        server.abort();

        let done_item = downloads2.lock().unwrap()[0].clone();
        assert_eq!(done_item.status, "done", "error={:?}", done_item.error);
        let got = fs::read(&done_item.file_path).unwrap();
        assert_eq!(got.len(), payload.len());
        assert_eq!(got, *payload);
    }

    #[test]
    fn handles_rfc5987_vietnamese_filenames_reserved_names_and_host_port() {
        assert_eq!(
            parse_content_disposition_filename(
                r#"attachment; filename="fallback.pdf"; filename*=UTF-8'vi'B%C3%A1o%20c%C3%A1o.pdf"#
            )
            .as_deref(),
            Some("Báo cáo.pdf")
        );
        assert_eq!(
            parse_content_disposition_filename(r#"attachment; filename="a;b.txt""#).as_deref(),
            Some("a;b.txt")
        );
        let long_vn = format!("{}.pdf", "TiếngViệt".repeat(15));
        let san = sanitize_filename(&long_vn);
        assert!(san.ends_with(".pdf") && !san.ends_with(".pdf.pdf"), "san={}", san);
        assert_eq!(sanitize_filename("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_filename("NUL"), "_NUL");

        assert_eq!(
            normalize_download_url("localhost:3000/file.zip").unwrap(),
            "http://localhost:3000/file.zip"
        );
        assert_eq!(
            normalize_download_url("https://drive.google.com/u/0/file/d/ABC123/view?resourcekey=0-XYZ").unwrap(),
            "https://drive.usercontent.google.com/download?id=ABC123&export=download&confirm=t&resourcekey=0-XYZ"
        );
        assert_eq!(
            normalize_download_url("https://docs.google.com/u/1/document/d/DOC99/edit").unwrap(),
            "https://docs.google.com/document/d/DOC99/export?format=docx"
        );
    }

    #[tokio::test]
    async fn multipart_falls_back_on_http_200_and_missing_part_restarts_clean() {
        let len = 2 * 1024 * 1024usize;
        let payload: Arc<Vec<u8>> = Arc::new((0..len).map(|i| (i % 251) as u8).collect());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let data = Arc::clone(&payload);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let d = Arc::clone(&data);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("HEAD ") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                            d.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                    } else {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                            d.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                        let _ = s.write_all(&d).await;
                    }
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let dl_dir = dir.path().join("dl");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&dl_dir).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let client = reqwest::Client::builder().no_gzip().build().unwrap();
        let downloads = Arc::new(Mutex::new(Vec::new()));
        let cancels = Arc::new(Mutex::new(HashMap::new()));
        let runtime = Arc::new(Mutex::new(HashMap::new()));
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let item = DownloadItem {
            id: "fb-200".into(),
            title: "f.bin".into(),
            url: format!("http://{}/f.bin", addr),
            engine: "Rust HTTP".into(),
            format: "Direct HTTP".into(),
            status: "active".into(),
            downloaded_bytes: 0,
            total_bytes: len as u64,
            progress: 0.0,
            speed_bps: 0.0,
            file_path: dl_dir.join("f.bin").to_string_lossy().to_string(),
            error: None,
            playlist: false,
            threads: 4,
            stage: None,
        };
        downloads.lock().unwrap().push(item.clone());
        cancels.lock().unwrap().insert(item.id.clone(), (1u64, cancel_tx));
        // Simulate stale resume metadata with a deleted .part file.
        runtime.lock().unwrap().insert(
            item.id.clone(),
            DownloadRuntime {
                part_path: dl_dir.join("f.bin.part"),
                chunks: Some(vec![ChunkState {
                    start: 0,
                    end: len as u64 - 1,
                    current: len as u64,
                }]),
                etag: None,
                last_modified: None,
                gallery_done: Vec::new(),
            },
        );

        run_http_download(
            tx,
            client,
            Arc::clone(&downloads),
            cancels,
            runtime,
            Arc::new(Mutex::new(())),
            data_dir,
            item,
            dl_dir,
            true,
            None,
            1u64,
            cancel_rx,
        )
        .await;
        server.abort();

        let done = downloads.lock().unwrap()[0].clone();
        assert_eq!(done.status, "done", "error={:?}", done.error);
        assert_eq!(fs::read(&done.file_path).unwrap(), *payload);
    }

    #[test]
    fn ytdlp_sort_spec_prioritizes_resolution_and_fps() {
        for target in [None, Some(2160), Some(1440), Some(1080), Some(720)] {
            let spec = ytdlp_video_sort_spec(target, "mp4");
            assert!(spec.starts_with("res"), "spec={}", spec);
            assert!(spec.contains(",fps"), "spec={}", spec);
            assert!(spec.contains(",ext:mp4:m4a,tbr"), "spec={}", spec);
        }
        assert_eq!(ytdlp_video_sort_spec(Some(1080), "webm"), "res:1080,ext:webm,fps,tbr");
        assert_eq!(ytdlp_video_sort_spec(None, "webm"), "res,ext:webm,fps,tbr");
    }

    #[test]
    fn runs_ytdlp_with_utf8_env_and_null_stdin() {
        if find_binary("yt-dlp").is_none() || find_binary("ffmpeg").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let ff_dir = find_binary("ffmpeg").unwrap().parent().unwrap().to_path_buf();
        let mut cmd = std::process::Command::new(find_binary("yt-dlp").unwrap());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.env("PYTHONUTF8", "1")
            .env("PYTHONIOENCODING", "utf-8:replace")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .args([
                "--encoding", "utf-8",
                "--newline",
                "--no-playlist",
                "--windows-filenames",
                "--concurrent-fragments", "16",
                "-P", &dir.path().to_string_lossy(),
                "-o", "%(title).100s [%(id)s].%(ext)s",
                "--ffmpeg-location", &ff_dir.to_string_lossy(),
                "-S", "vcodec:h264,acodec:m4a",
                "-f", "bv*+ba/b",
                "--merge-output-format", "mp4",
                "--print", "before_dl:HUSTFY_TITLE|%(title)s",
                "--print", "after_move:HUSTFY_FILE|%(filepath)s",
                "--test",
                "https://www.youtube.com/watch?v=gDYrvdtoCG8",
            ]);
        let out = cmd.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "yt-dlp failed: status={:?}\nstdout={}\nstderr={}",
            out.status,
            stdout,
            stderr
        );
        assert!(stdout.contains("HUSTFY_TITLE|Kiếp nạn"), "stdout={}", stdout);
        assert!(stdout.contains("HUSTFY_FILE|"), "stdout={}", stdout);
    }

    #[test]
    fn v130_helpers_if_range_urls_temp_tracks_and_mediafire() {
        // strong_if_range rejects weak W/ ETags and falls back to Last-Modified.
        assert_eq!(
            strong_if_range(Some("W/\"abc\""), Some("Wed, 21 Oct 2026 07:28:00 GMT")).as_deref(),
            Some("Wed, 21 Oct 2026 07:28:00 GMT")
        );
        assert_eq!(strong_if_range(Some("w/\"abc\""), None), None);
        assert_eq!(
            strong_if_range(Some("\"strong-1\""), Some("Wed, 21 Oct 2026 07:28:00 GMT")).as_deref(),
            Some("\"strong-1\"")
        );

        // GitHub /blob/ rewrite & explicit Google Docs export preservation.
        assert_eq!(
            normalize_download_url("https://github.com/hngoos/hustfy/blob/main/README.md").unwrap(),
            "https://raw.githubusercontent.com/hngoos/hustfy/main/README.md"
        );
        assert_eq!(
            normalize_download_url(
                "https://docs.google.com/document/d/abc123/export?format=pdf"
            )
            .unwrap(),
            "https://docs.google.com/document/d/abc123/export?format=pdf"
        );

        // yt-dlp intermediate temp track detection.
        assert!(is_ytdlp_temp_track("video.mp4.part", Some("video")));
        assert!(is_ytdlp_temp_track("video.mp4.ytdl", Some("video")));
        assert!(is_ytdlp_temp_track("video.f137.mp4", Some("video")));
        assert!(is_ytdlp_temp_track("video.f251.webm", Some("video")));
        assert!(!is_ytdlp_temp_track("video.mp4", Some("video")));
        assert!(!is_ytdlp_temp_track("other.f137.mp4", Some("video")));

        // MediaFire direct link extraction.
        let html = r#"<a class="input" id="downloadButton" href="https://download1234.mediafire.com/tok/file.zip">Download</a>"#;
        assert_eq!(
            extract_mediafire_direct_url(html).as_deref(),
            Some("https://download1234.mediafire.com/tok/file.zip")
        );
        assert!(extract_mediafire_direct_url("<html>no button</html>").is_none());
    }

    #[tokio::test]
    async fn pause_download_persists_runtime_chunks_and_etag() {
        let len = 4 * 1024 * 1024usize;
        let payload: Arc<Vec<u8>> = Arc::new((0..len).map(|i| (i % 241) as u8).collect());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let data = Arc::clone(&payload);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let d = Arc::clone(&data);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("HEAD ") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"v130\"\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                            d.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                    } else {
                        let spec = req
                            .lines()
                            .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                            .and_then(|l| l.split('=').nth(1))
                            .unwrap_or("0-");
                        let (st_s, en_s) = spec.trim().split_once('-').unwrap_or(("0", ""));
                        let st: usize = st_s.parse().unwrap_or(0);
                        let en: usize = en_s.parse().unwrap_or(d.len() - 1).min(d.len() - 1);
                        let slice = &d[st..=en];
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nETag: \"v130\"\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                            slice.len(),
                            st,
                            en,
                            d.len()
                        );
                        if s.write_all(hdr.as_bytes()).await.is_err() {
                            return;
                        }
                        for chunk in slice.chunks(32 * 1024) {
                            if s.write_all(chunk).await.is_err() {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(12)).await;
                        }
                    }
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let dl_dir = dir.path().join("dl");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&dl_dir).unwrap();

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(AppCore {
            config: Mutex::new(crate::state::AppConfig {
                download_dir: dl_dir.to_string_lossy().to_string(),
                ..Default::default()
            }),
            http_client: reqwest::Client::new(),
            download_client: reqwest::Client::builder().tcp_nodelay(true).build().unwrap(),
            download_client_h1: reqwest::Client::builder().http1_only().tcp_nodelay(true).build().unwrap(),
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

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let item = DownloadItem {
            id: "pause-etag-130".into(),
            title: "paused.bin".into(),
            url: format!("http://{}/paused.bin", addr),
            engine: "Rust HTTP".into(),
            format: "Direct HTTP".into(),
            status: "active".into(),
            downloaded_bytes: 0,
            total_bytes: 0,
            progress: 0.0,
            speed_bps: 0.0,
            file_path: String::new(),
            error: None,
            playlist: false,
            threads: 4,
            stage: None,
        };
        core.downloads.lock().unwrap().push(item.clone());
        core.dl_cancels
            .lock()
            .unwrap()
            .insert(item.id.clone(), (1u64, cancel_tx));

        let core_w = Arc::clone(&core);
        let item_w = item.clone();
        let handle = tokio::spawn(async move {
            run_http_download(
                core_w.events.clone(),
                core_w.download_client.clone(),
                Arc::clone(&core_w.downloads),
                Arc::clone(&core_w.dl_cancels),
                Arc::clone(&core_w.dl_runtime),
                Arc::clone(&core_w.persist_lock),
                core_w.app_data_dir.clone(),
                item_w,
                dl_dir,
                false,
                None,
                1u64,
                cancel_rx,
            )
            .await;
        });

        tokio::time::sleep(Duration::from_millis(80)).await;
        pause_download(&core, &item.id).unwrap();
        // Cancel entry stays until worker exits so it can pass remove_cancel_if_gen and persist.
        handle.await.unwrap();
        server.abort();

        let rt = core.dl_runtime.lock().unwrap();
        let saved = rt.get(&item.id).expect("dl_runtime entry must be persisted on pause");
        assert_eq!(saved.etag.as_deref(), Some("\"v130\""));
        assert!(saved.chunks.is_some(), "expected chunk offsets saved on pause");
    }

    #[tokio::test]
    async fn single_stream_resume_shrunk_file_200_ok_completes_cleanly() {
        let shrunk: Arc<Vec<u8>> = Arc::new((0..30_000usize).map(|i| (i % 199) as u8).collect());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let data = Arc::clone(&shrunk);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let d = Arc::clone(&data);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("HEAD ") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                            d.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                    } else {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                            d.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                        let _ = s.write_all(&d).await;
                    }
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let dl_dir = dir.path().join("dl");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&dl_dir).unwrap();
        let part = dl_dir.join("shrunk.bin.part");
        fs::write(&part, vec![0xAAu8; 50_000]).unwrap();

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let client = reqwest::Client::builder().no_gzip().build().unwrap();
        let downloads = Arc::new(Mutex::new(Vec::new()));
        let cancels = Arc::new(Mutex::new(HashMap::new()));
        let runtime = Arc::new(Mutex::new(HashMap::new()));
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let item = DownloadItem {
            id: "shrunk-200".into(),
            title: "shrunk.bin".into(),
            url: format!("http://{}/shrunk.bin", addr),
            engine: "Rust HTTP".into(),
            format: "Direct HTTP".into(),
            status: "active".into(),
            downloaded_bytes: 50_000,
            total_bytes: 100_000,
            progress: 50.0,
            speed_bps: 0.0,
            file_path: dl_dir.join("shrunk.bin").to_string_lossy().to_string(),
            error: None,
            playlist: false,
            threads: 1,
            stage: None,
        };
        downloads.lock().unwrap().push(item.clone());
        cancels.lock().unwrap().insert(item.id.clone(), (1u64, cancel_tx));
        runtime.lock().unwrap().insert(
            item.id.clone(),
            DownloadRuntime {
                part_path: part,
                chunks: None,
                etag: Some("\"old\"".into()),
                last_modified: None,
                gallery_done: Vec::new(),
            },
        );

        run_http_download(
            tx,
            client,
            Arc::clone(&downloads),
            cancels,
            runtime,
            Arc::new(Mutex::new(())),
            data_dir,
            item,
            dl_dir,
            true,
            None,
            1u64,
            cancel_rx,
        )
        .await;
        server.abort();

        let done = downloads.lock().unwrap()[0].clone();
        assert_eq!(done.status, "done", "error={:?}", done.error);
        assert_eq!(done.total_bytes, shrunk.len() as u64);
        assert_eq!(done.downloaded_bytes, shrunk.len() as u64);
        assert_eq!(fs::read(&done.file_path).unwrap(), *shrunk);
    }

    #[test]
    fn v131_url_mediafire_and_ytdlp_temp_track_regressions() {
        // GitHub /blob/ preserves existing percent-encoding and ignores directory URLs.
        assert_eq!(
            normalize_download_url("https://github.com/owner/repo/blob/main/My%20File.pdf").unwrap(),
            "https://raw.githubusercontent.com/owner/repo/main/My%20File.pdf"
        );
        let dir_url = "https://github.com/owner/repo/blob/main/";
        assert_eq!(normalize_download_url(dir_url).unwrap(), dir_url);
        let vn_raw = normalize_download_url("https://github.com/owner/repo/blob/main/Báo cáo.pdf").unwrap();
        assert!(vn_raw.starts_with("https://raw.githubusercontent.com/owner/repo/main/"));
        assert!(!vn_raw.contains("%25"), "must not double-encode: {}", vn_raw);

        // Google Docs /document/u/0/d/<id>/edit and /d/e/<pub>/pub handling.
        assert_eq!(
            normalize_download_url("https://docs.google.com/document/u/0/d/DOC1/edit").unwrap(),
            "https://docs.google.com/document/d/DOC1/export?format=docx"
        );
        let pub_url = "https://docs.google.com/document/d/e/2PACX-abc/pub";
        assert_eq!(normalize_download_url(pub_url).unwrap(), pub_url);

        // MediaFire skips script references & data-href to locate real <a id="downloadButton" href=...>.
        let mf_html = r#"
            <script>var x = 'id="downloadButton"';</script>
            <a id="downloadButton" data-href="https://evil.example/fake" href="https://download99.mediafire.com/tok/real.zip">Go</a>
        "#;
        assert_eq!(
            extract_mediafire_direct_url(mf_html).as_deref(),
            Some("https://download99.mediafire.com/tok/real.zip")
        );

        // yt-dlp temp track rejects mid-name .F1. and mismatched stem prefixes.
        assert!(!is_ytdlp_temp_track("01 - clip.f1.race [id].mp4", None));
        assert!(!is_ytdlp_temp_track("video_extra.mp4.part", Some("video")));
        assert!(is_ytdlp_temp_track("video.f137.mp4", Some("video")));
        assert!(is_ytdlp_temp_track("video.mp4.part", Some("video")));
        assert!(is_ytdlp_temp_track("video.f251.webm", None));
    }

    #[tokio::test]
    async fn v131_rejects_mismatched_206_resumes_fresh_drop_and_rejects_cloud_html() {
        // 1) Cloud probe validation rejects text/html and non-2xx.
        let html_probe = ProbeResult {
            final_url: "https://onedrive.live.com/?id=123".into(),
            status: 200,
            content_type: "text/html; charset=utf-8".into(),
            content_disposition: None,
            total_bytes: 1000,
            accept_ranges: false,
            etag: None,
            last_modified: None,
        };
        assert!(!is_valid_cloud_file_probe(&html_probe));
        let err_probe = ProbeResult {
            status: 403,
            content_type: "application/octet-stream".into(),
            ..html_probe.clone()
        };
        assert!(!is_valid_cloud_file_probe(&err_probe));
        let ok_probe = ProbeResult {
            status: 200,
            content_type: "application/zip".into(),
            ..html_probe
        };
        assert!(is_valid_cloud_file_probe(&ok_probe));

        // 2) Single-stream 206 with non-zero mismatched Content-Range must NOT mark corrupt file done.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let bad_srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("HEAD ") {
                    let _ = s
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\nConnection: close\r\n\r\n")
                        .await;
                } else {
                    let body = vec![0x55u8; 90_000];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes 10000-99999/100000\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = s.write_all(hdr.as_bytes()).await;
                    let _ = s.write_all(&body).await;
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let dl_dir = dir.path().join("dl");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&dl_dir).unwrap();
        let part = dl_dir.join("bad206.bin.part");
        fs::write(&part, vec![0x11u8; 50_000]).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let client = reqwest::Client::builder().no_gzip().build().unwrap();
        let downloads = Arc::new(Mutex::new(Vec::new()));
        let cancels = Arc::new(Mutex::new(HashMap::new()));
        let runtime = Arc::new(Mutex::new(HashMap::new()));
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let item = DownloadItem {
            id: "bad-206".into(),
            title: "bad206.bin".into(),
            url: format!("http://{}/bad206.bin", addr),
            engine: "Rust HTTP".into(),
            format: "Direct HTTP".into(),
            status: "active".into(),
            downloaded_bytes: 50_000,
            total_bytes: 100_000,
            progress: 50.0,
            speed_bps: 0.0,
            file_path: dl_dir.join("bad206.bin").to_string_lossy().to_string(),
            error: None,
            playlist: false,
            threads: 1,
            stage: None,
        };
        downloads.lock().unwrap().push(item.clone());
        cancels.lock().unwrap().insert(item.id.clone(), (1u64, cancel_tx));
        runtime.lock().unwrap().insert(
            item.id.clone(),
            DownloadRuntime {
                part_path: part,
                chunks: None,
                etag: None,
                last_modified: None,
                gallery_done: Vec::new(),
            },
        );
        run_http_download(
            tx.clone(),
            client.clone(),
            Arc::clone(&downloads),
            cancels,
            runtime,
            Arc::new(Mutex::new(())),
            data_dir.clone(),
            item,
            dl_dir.clone(),
            true,
            None,
            1u64,
            cancel_rx,
        )
        .await;
        bad_srv.abort();
        let st = downloads.lock().unwrap()[0].clone();
        // Wait: mismatched 206 switches to fallback_to_single=true and retries without Range;
        // because the mock server keeps replying 206 bytes 10000-..., verify it never silently marks corrupt 90KB done.
        assert!(
            st.status != "done" || fs::metadata(&st.file_path).map(|m| m.len()).unwrap_or(0) == 100_000,
            "mismatched 206 marked corrupt file done: {:?}",
            st
        );

        // 3) Fresh single-stream drop resumes via Range instead of truncating to byte 0.
        let payload: Arc<Vec<u8>> = Arc::new((0..120_000usize).map(|i| (i % 233) as u8).collect());
        let seen_range = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sr_clone = Arc::clone(&seen_range);
        let p_clone = Arc::clone(&payload);
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let drop_srv = tokio::spawn(async move {
            let mut hit = 0usize;
            while let Ok((mut s, _)) = listener2.accept().await {
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("HEAD ") {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        p_clone.len()
                    );
                    let _ = s.write_all(hdr.as_bytes()).await;
                    continue;
                }
                hit += 1;
                if hit == 1 {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        p_clone.len()
                    );
                    let _ = s.write_all(hdr.as_bytes()).await;
                    let _ = s.write_all(&p_clone[..40_000]).await;
                    drop(s);
                } else {
                    if let Some(rl) = req.lines().find(|l| l.to_ascii_lowercase().starts_with("range:")) {
                        if rl.contains("40000-") {
                            sr_clone.store(true, Ordering::Release);
                        }
                        let slice = &p_clone[40_000..];
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes 40000-{}/{}\r\nConnection: close\r\n\r\n",
                            slice.len(),
                            p_clone.len() - 1,
                            p_clone.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                        let _ = s.write_all(slice).await;
                    } else {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            p_clone.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                        let _ = s.write_all(&p_clone).await;
                    }
                    break;
                }
            }
        });
        let downloads2 = Arc::new(Mutex::new(Vec::new()));
        let cancels2 = Arc::new(Mutex::new(HashMap::new()));
        let runtime2 = Arc::new(Mutex::new(HashMap::new()));
        let (ctx2, crx2) = watch::channel(false);
        let item2 = DownloadItem {
            id: "fresh-drop".into(),
            title: "fresh.bin".into(),
            url: format!("http://{}/fresh.bin", addr2),
            engine: "Rust HTTP".into(),
            format: "Direct HTTP".into(),
            status: "active".into(),
            downloaded_bytes: 0,
            total_bytes: 0,
            progress: 0.0,
            speed_bps: 0.0,
            file_path: String::new(),
            error: None,
            playlist: false,
            threads: 1,
            stage: None,
        };
        downloads2.lock().unwrap().push(item2.clone());
        cancels2.lock().unwrap().insert(item2.id.clone(), (1u64, ctx2));
        run_http_download(
            tx,
            client,
            Arc::clone(&downloads2),
            cancels2,
            runtime2,
            Arc::new(Mutex::new(())),
            data_dir,
            item2,
            dl_dir,
            false,
            None,
            1u64,
            crx2,
        )
        .await;
        drop_srv.abort();
        let done2 = downloads2.lock().unwrap()[0].clone();
        assert_eq!(done2.status, "done", "error={:?}", done2.error);
        assert!(seen_range.load(Ordering::Acquire), "expected Range: bytes=40000- on fresh drop retry");
        assert_eq!(fs::read(&done2.file_path).unwrap(), *payload);
    }

    #[tokio::test]
    async fn worker_lock_guard_prunes_uncontended_entries() {
        let id = format!("test-lock-guard-{}", Uuid::new_v4());
        let l1 = get_dl_worker_lock(&id);
        let l2 = get_dl_worker_lock(&id);
        {
            let _g = WorkerLockGuard {
                id: id.clone(),
                guard: Some(l1.lock_owned().await),
            };
        }
        assert!(
            DL_WORKER_LOCKS
                .get()
                .is_some_and(|m| crate::state::lock_unpoison(m).contains_key(&id)),
            "entry must remain while another Arc clone is held"
        );
        {
            let _g = WorkerLockGuard {
                id: id.clone(),
                guard: Some(l2.lock_owned().await),
            };
        }
        assert!(
            DL_WORKER_LOCKS
                .get()
                .is_some_and(|m| !crate::state::lock_unpoison(m).contains_key(&id)),
            "entry must be pruned once the last holder drops"
        );
    }

    #[test]
    fn universal_dm_ext_resolvers_formats_ema_sparse_and_ugoira() {
        // 1) ensure_filename_ext
        assert_eq!(
            ensure_filename_ext(
                "Hatxy5AaMAEMQ-I".into(),
                "image/jpeg",
                "https://pbs.twimg.com/media/Hatxy5AaMAEMQ-I?format=jpg&name=large"
            ),
            "Hatxy5AaMAEMQ-I.jpg"
        );
        assert_eq!(
            ensure_filename_ext(
                "Hatxy5AaMAEMQ-I".into(),
                "application/octet-stream",
                "https://pbs.twimg.com/media/Hatxy5AaMAEMQ-I?format=png&name=large"
            ),
            "Hatxy5AaMAEMQ-I.png"
        );
        assert_eq!(
            ensure_filename_ext("blob".into(), "application/octet-stream", "https://example.com/blob"),
            "blob"
        );
        assert_eq!(
            ensure_filename_ext("photo.png".into(), "image/jpeg", "https://example.com/photo.png"),
            "photo.png"
        );

        // 2) Pixiv & X URL parsers
        assert_eq!(
            parse_pixiv_artwork_id("https://www.pixiv.net/en/artworks/153874255").as_deref(),
            Some("153874255")
        );
        assert_eq!(
            parse_pixiv_artwork_id("https://www.pixiv.net/artworks/152099089").as_deref(),
            Some("152099089")
        );
        assert_eq!(
            parse_pixiv_artwork_id("https://www.pixiv.net/member_illust.php?mode=medium&illust_id=987654")
                .as_deref(),
            Some("987654")
        );
        assert!(parse_pixiv_artwork_id("https://example.com/artworks/123").is_none());
        assert_eq!(
            parse_x_status("https://x.com/AniiiAniiiAniii/status/2137759231008981380/photo/1"),
            Some(("AniiiAniiiAniii".into(), "2137759231008981380".into(), true))
        );
        assert_eq!(
            parse_x_status("https://twitter.com/hellslaven/status/2137665475781984592/video/1"),
            Some(("hellslaven".into(), "2137665475781984592".into(), false))
        );
        assert_eq!(
            parse_tiktok_url("https://www.tiktok.com/@bunny.wzw/photo/7704626652537523462"),
            Some(true)
        );
        assert_eq!(
            parse_tiktok_url("https://vt.tiktok.com/ZS12345/"),
            Some(false)
        );
        assert_eq!(
            decide_engine_from_probe("https://pbs.twimg.com/media/abc", "Image · JPG · 92", false, None)
                .unwrap(),
            "Rust HTTP"
        );
        let paused_gallery = DownloadItem {
            id: "g".into(),
            title: "g".into(),
            url: "https://x.com/u/status/123".into(),
            engine: "Image Gallery · [1/4]".into(),
            format: "Image · Original".into(),
            status: "paused".into(),
            downloaded_bytes: 0,
            total_bytes: 0,
            progress: 25.0,
            speed_bps: 0.0,
            file_path: String::new(),
            error: None,
            playlist: false,
            threads: 0,
            stage: None,
        };
        assert_eq!(dispatch_engine_shortcut(&paused_gallery), Some("Image Gallery"));
        let cloud_item = DownloadItem {
            engine: "Rust HTTP".into(),
            format: "Direct HTTP".into(),
            url: "https://drive.google.com/file/d/abc/view".into(),
            ..paused_gallery
        };
        assert_eq!(dispatch_engine_shortcut(&cloud_item), None);
        assert_eq!(
            upgrade_twimg_orig("https://pbs.twimg.com/media/AbCd.jpg?name=large"),
            "https://pbs.twimg.com/media/AbCd.jpg?name=orig"
        );
        assert_eq!(
            set_twimg_name("https://pbs.twimg.com/media/AbCd.jpg?name=large", "small"),
            "https://pbs.twimg.com/media/AbCd.jpg?name=small"
        );

        // 3) y2mate [Format] [Quality] compose + parse round-trips (including legacy formats)
        let mut qmap = HashMap::new();
        qmap.insert(
            "ALL".into(),
            vec!["1440p60".into(), "720p60".into(), "144p".into()],
        );
        qmap.insert(
            "MP4".into(),
            vec!["1440p60".into(), "720p60".into(), "144p".into()],
        );
        qmap.insert("WebM".into(), vec!["1440p60".into(), "720p".into()]);
        let media = LinkKind::Media {
            title: "t".into(),
            site: "s".into(),
            duration_secs: None,
            video_formats: vec!["MP4".into(), "WebM".into()],
            qualities_by_format: qmap,
            has_playlist: false,
            has_video: true,
        };
        assert_eq!(
            primary_options_for_preview(&media),
            vec!["MP4", "WebM", "MP3", "M4A", "WAV", "FLAC"]
        );
        assert_eq!(
            output_options_for_preview(&media, "MP4"),
            vec!["1440p60", "720p60", "144p"]
        );
        assert_eq!(
            output_options_for_preview(&media, "WebM"),
            vec!["1440p60", "720p"]
        );
        assert_eq!(
            output_options_for_preview(&media, "MP3"),
            vec!["320 kbps", "192 kbps", "128 kbps"]
        );
        assert_eq!(
            output_options_for_preview(&media, "M4A"),
            vec!["Best", "192 kbps", "128 kbps"]
        );
        assert_eq!(output_options_for_preview(&media, "WAV"), vec!["Lossless"]);
        assert_eq!(output_options_for_preview(&media, "FLAC"), vec!["Lossless"]);
        assert_eq!(compose_preview_format(&media, "MP4", "144p"), "Video · 144p · MP4");
        assert_eq!(
            compose_preview_format(&media, "WebM", "1440p60"),
            "Video · 1440p60 · WebM"
        );
        assert_eq!(
            compose_preview_format(&media, "M4A", "192 kbps"),
            "Audio · M4A · 192 kbps"
        );
        assert_eq!(
            parse_media_format("Video · 144p · MP4"),
            ParsedMediaFormat::Video { height: Some(144), out_ext: "mp4" }
        );
        assert_eq!(
            parse_media_format("Video · 1440p60 · WebM"),
            ParsedMediaFormat::Video { height: Some(1440), out_ext: "webm" }
        );
        assert_eq!(
            parse_media_format("Video · 720p · MOV"),
            ParsedMediaFormat::Video { height: Some(720), out_ext: "mov" }
        );
        assert_eq!(
            parse_media_format("Audio · MP3 · 192 kbps"),
            ParsedMediaFormat::Audio { ext: "mp3", bitrate: Some("192K") }
        );
        assert_eq!(
            parse_media_format("Audio · M4A · 192 kbps"),
            ParsedMediaFormat::Audio { ext: "m4a", bitrate: Some("192K") }
        );
        assert_eq!(
            parse_media_format("Audio · FLAC · Lossless"),
            ParsedMediaFormat::Audio { ext: "flac", bitrate: None }
        );
        assert_eq!(
            parse_media_format("Video · Best MP4"),
            ParsedMediaFormat::Video { height: None, out_ext: "mp4" }
        );
        assert_eq!(
            parse_media_format("Audio · WAV"),
            ParsedMediaFormat::Audio { ext: "wav", bitrate: None }
        );

        // 3b) Square thumbnail decode produces exact RGBA buffer
        let thumb_src = image::RgbImage::from_pixel(100, 50, image::Rgb([12, 180, 90]));
        let mut thumb_png = Vec::new();
        image::DynamicImage::ImageRgb8(thumb_src)
            .write_to(&mut std::io::Cursor::new(&mut thumb_png), image::ImageFormat::Png)
            .unwrap();
        let (tw, th, rgba) = decode_square_thumbnail(&thumb_png, 260).unwrap();
        assert_eq!((tw, th, rgba.len()), (260, 260, 260 * 260 * 4));
        let img_kind = LinkKind::DirectFile {
            filename: "a.png".into(),
            total_bytes: 100,
            accept_ranges: false,
            is_image: true,
        };
        assert_eq!(compose_preview_format(&img_kind, "JPG", "Balanced (82%)"), "Image · JPG · 82");
        assert_eq!(parse_image_format("Image · JPG · 82"), Some(("jpg", 82)));
        assert_eq!(parse_image_format("Image · Original"), None);
        assert_eq!(parse_image_format("Image · PNG"), Some(("png", 100)));
        assert_eq!(parse_ugoira_format("Ugoira · WebP · Balanced"), ("webp", false));
        assert_eq!(parse_ugoira_format("Ugoira · ZIP"), ("zip", true));
        assert_eq!(parse_ugoira_format("Ugoira · GIF"), ("gif", true));

        // 4) EMA speed smoothing resists single dip ticks
        let s1 = smooth_ema_speed(100_000_000.0, 7_700_000.0);
        assert!(s1 > 80_000_000.0, "EMA collapsed too sharply: {}", s1);

        // 5) Windows FSCTL_SET_SPARSE round-trip (best-effort; succeeds on NTFS)
        let dir = tempfile::tempdir().unwrap();
        let sp = dir.path().join("sparse.part");
        let f = OpenOptions::new().create(true).write(true).truncate(true).open(&sp).unwrap();
        let _ = set_file_sparse(&f, true);
        f.set_len(2 * 1024 * 1024).unwrap();
        let _ = set_file_sparse(&f, false);

        // 6) Ugoira ZIP -> MP4 / GIF / WebP encoding via bundled FFmpeg
        let Some(ff) = find_binary("ffmpeg") else {
            return;
        };
        let zip_path = dir.path().join("ugoira.zip");
        {
            let zf = fs::File::create(&zip_path).unwrap();
            let mut z = zip::ZipWriter::new(zf);
            let opts = zip::write::SimpleFileOptions::default();
            for (i, rgb) in [[220u8, 40, 40], [40, 200, 80], [40, 80, 220]].into_iter().enumerate() {
                let img = image::RgbImage::from_pixel(64, 64, image::Rgb(rgb));
                let mut png_bytes = Vec::new();
                image::DynamicImage::ImageRgb8(img)
                    .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
                    .unwrap();
                z.start_file(format!("{:06}.png", i), opts).unwrap();
                z.write_all(&png_bytes).unwrap();
            }
            z.finish().unwrap();
        }
        let frames = vec![
            UgoiraFrame { file: "000000.png".into(), delay_ms: 80 },
            UgoiraFrame { file: "000001.png".into(), delay_ms: 80 },
            UgoiraFrame { file: "000002.png".into(), delay_ms: 120 },
        ];
        let cancel = Arc::new(AtomicBool::new(false));
        for ext in ["mp4", "gif", "webp"] {
            let out = dir.path().join(format!("out.{}", ext));
            let mut progress_hits = 0usize;
            encode_ugoira_zip_to_file(&ff, &zip_path, &frames, &out, ext, true, &cancel, &mut |p| {
                if p > 0.0 {
                    progress_hits += 1;
                }
            })
            .unwrap();
            assert!(progress_hits > 0, "expected progress updates for {}", ext);
            assert!(fs::metadata(&out).unwrap().len() > 200, "empty {}", ext);
        }
    }

    #[tokio::test]
    #[ignore]
    async fn live_universal_dm_smoke_check() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let dl_dir = dir.path().join("dl");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&dl_dir).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cfg = crate::state::AppConfig {
            download_dir: dl_dir.to_string_lossy().to_string(),
            ..Default::default()
        };
        let core = Arc::new(crate::state::AppCore {
            config: Mutex::new(cfg),
            http_client: reqwest::Client::builder().user_agent("Hustfy").build().unwrap(),
            download_client: reqwest::Client::builder().user_agent("Hustfy").no_gzip().build().unwrap(),
            download_client_h1: reqwest::Client::builder().user_agent("Hustfy").http1_only().no_gzip().build().unwrap(),
            downloads: Arc::new(Mutex::new(Vec::new())),
            dl_cancels: Arc::new(Mutex::new(HashMap::new())),
            dl_runtime: Arc::new(Mutex::new(HashMap::new())),
            ytdlp_in_use: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            persist_lock: Arc::new(Mutex::new(())),
            converter_jobs: Arc::new(Mutex::new(Vec::new())),
            conv_cancels: Arc::new(Mutex::new(HashMap::new())),
            app_data_dir: data_dir,
            events: tx,
        });

        // 1) X photo post -> ImageGallery
        let p_x_photo = inspect_download_url(
            Arc::clone(&core),
            "https://x.com/AniiiAniiiAniii/status/2137759231008981380/photo/1".into(),
        )
        .await
        .unwrap();
        match p_x_photo.kind {
            LinkKind::ImageGallery { images, .. } => {
                assert!(!images.is_empty());
                println!("X PHOTO OK: {} image(s), first={}", images.len(), images[0].filename);
            }
            other => panic!("expected ImageGallery, got {:?}", other),
        }

        // 2) Direct twimg ?format=jpg&name=large -> .jpg + is_image=true
        let p_twimg = inspect_download_url(
            Arc::clone(&core),
            "https://pbs.twimg.com/media/Hatxy5AaMAEMQ-I?format=jpg&name=large".into(),
        )
        .await
        .unwrap();
        match p_twimg.kind {
            LinkKind::DirectFile { filename, is_image, .. } => {
                assert!(filename.ends_with(".jpg"), "filename={}", filename);
                assert!(is_image);
                println!("TWIMG DIRECT OK: {}", filename);
            }
            other => panic!("expected DirectFile, got {:?}", other),
        }

        // 3) Pixiv 4-page artwork -> ImageGallery
        let p_pixiv = inspect_download_url(
            Arc::clone(&core),
            "https://www.pixiv.net/en/artworks/153874255".into(),
        )
        .await
        .unwrap();
        match p_pixiv.kind {
            LinkKind::ImageGallery { images, .. } => {
                assert_eq!(images.len(), 4);
                println!("PIXIV GALLERY OK: {} images, first={}", images.len(), images[0].filename);
            }
            other => panic!("expected ImageGallery, got {:?}", other),
        }

        // 4) Pixiv Ugoira -> Ugoira 8 frames -> download & encode MP4 + GIF
        let p_ugoira = inspect_download_url(
            Arc::clone(&core),
            "https://www.pixiv.net/en/artworks/152099089".into(),
        )
        .await
        .unwrap();
        match &p_ugoira.kind {
            LinkKind::Ugoira { frames, .. } => {
                assert!(!frames.is_empty());
                println!("PIXIV UGOIRA INSPECT OK: {} frames", frames.len());
            }
            other => panic!("expected Ugoira, got {:?}", other),
        }
        let item = start_download_from_preview(
            Arc::clone(&core),
            p_ugoira,
            "Ugoira · MP4 · High".into(),
            false,
            0,
        )
        .await
        .unwrap();
        for _ in 0..120 {
            let st = core.downloads.lock().unwrap().iter().find(|d| d.id == item.id).cloned().unwrap();
            if st.status == "done" {
                assert!(st.file_path.ends_with(".mp4"), "path={}", st.file_path);
                assert!(fs::metadata(&st.file_path).unwrap().len() > 1000);
                println!("PIXIV UGOIRA MP4 OK: {} ({} bytes)", st.file_path, st.total_bytes);
                break;
            }
            if st.status == "error" {
                panic!("ugoira mp4 failed: {:?}", st.error);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }

        // 5) TikTok 2-photo slideshow -> downloads ALL 2 JPG images directly into dl_dir
        let p_tt = inspect_download_url(
            Arc::clone(&core),
            "https://www.tiktok.com/@bunny.wzw/photo/7704626652537523462".into(),
        )
        .await
        .unwrap();
        match &p_tt.kind {
            LinkKind::ImageGallery { site, images, .. } => {
                assert_eq!(site, "TikTok");
                assert_eq!(images.len(), 2, "expected 2 TikTok photos");
                println!("TIKTOK PHOTO INSPECT OK: {} images, first={}", images.len(), images[0].filename);
            }
            other => panic!("expected TikTok ImageGallery, got {:?}", other),
        }
        let tt_item = start_download_from_preview(
            Arc::clone(&core),
            p_tt,
            "Image · Original".into(),
            false,
            0,
        )
        .await
        .unwrap();
        let mut tt_done = false;
        for _ in 0..120 {
            let st = core.downloads.lock().unwrap().iter().find(|d| d.id == tt_item.id).cloned().unwrap();
            if st.status == "done" {
                tt_done = true;
                break;
            }
            if st.status == "error" {
                panic!("tiktok gallery failed: {:?}", st.error);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        assert!(tt_done, "tiktok download timed out");
        let tt_files: Vec<PathBuf> = fs::read_dir(&dl_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("tiktok_7704626652537523462_p"))
            })
            .collect();
        assert_eq!(tt_files.len(), 2, "expected 2 saved TikTok JPGs, got {:?}", tt_files);
        for f in &tt_files {
            let bytes = fs::read(f).unwrap();
            assert!(bytes.starts_with(b"\xFF\xD8\xFF"), "not a valid JPEG: {:?}", f);
            println!("TIKTOK JPG OK: {:?} ({} bytes)", f.file_name().unwrap(), bytes.len());
        }

        // 6) X video native formats & real qualities
        let p_x_vid = inspect_download_url(
            Arc::clone(&core),
            "https://x.com/hellslaven/status/2137665475781984592/video/1".into(),
        )
        .await
        .unwrap();
        match &p_x_vid.kind {
            LinkKind::Media {
                video_formats,
                qualities_by_format,
                ..
            } => {
                assert_eq!(video_formats, &vec!["MP4".to_string()]);
                let mp4_q = qualities_by_format.get("MP4").expect("missing MP4 qualities");
                assert!(
                    mp4_q.first().is_some_and(|s| s.starts_with("720p")),
                    "expected first MP4 quality to start with 720p, got {:?}",
                    mp4_q
                );
                assert!(
                    mp4_q.iter().any(|s| s == "480p"),
                    "expected MP4 qualities to contain 480p, got {:?}",
                    mp4_q
                );
                println!("X VIDEO OK: formats={:?} mp4_q={:?}", video_formats, mp4_q);
            }
            other => panic!("expected X video Media, got {:?}", other),
        }

        // 7) TikTok 19-photo slideshow + thumbnail fetch + single image download
        let p_tt19 = inspect_download_url(
            Arc::clone(&core),
            "https://www.tiktok.com/@in.m.hay.ngi/photo/7712102920539344149".into(),
        )
        .await
        .unwrap();
        let imgs19 = match &p_tt19.kind {
            LinkKind::ImageGallery { site, images, .. } => {
                assert_eq!(site, "TikTok");
                assert_eq!(images.len(), 19, "expected 19 TikTok photos, got {}", images.len());
                images.clone()
            }
            other => panic!("expected TikTok 19-photo ImageGallery, got {:?}", other),
        };
        let cancel_thumb = Arc::new(AtomicBool::new(false));
        let (tw, th, rgba) = fetch_gallery_thumbnail(
            core.download_client.clone(),
            imgs19[0].url.clone(),
            imgs19[0].referer.clone(),
            cancel_thumb,
        )
        .await
        .unwrap();
        assert_eq!((tw, th, rgba.len()), (260, 260, 260 * 260 * 4));
        println!("TIKTOK 19 THUMB OK: {}x{} ({} bytes)", tw, th, rgba.len());
        let single_item = start_single_gallery_image_download(
            Arc::clone(&core),
            imgs19[1].clone(),
            "Image · Original".into(),
        )
        .await
        .unwrap();
        let mut single_done = false;
        for _ in 0..120 {
            let st = core.downloads.lock().unwrap().iter().find(|d| d.id == single_item.id).cloned().unwrap();
            if st.status == "done" {
                assert!(
                    st.file_path.ends_with("tiktok_7712102920539344149_p2.jpg"),
                    "unexpected filename: {}",
                    st.file_path
                );
                let bytes = fs::read(&st.file_path).unwrap();
                assert!(bytes.starts_with(b"\xFF\xD8\xFF"), "not a valid JPEG: {}", st.file_path);
                println!("TIKTOK 19 SINGLE OK: {} ({} bytes)", st.file_path, bytes.len());
                single_done = true;
                break;
            }
            if st.status == "error" {
                panic!("tiktok single image failed: {:?}", st.error);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        assert!(single_done, "tiktok single image download timed out");

        // 8) Pixiv R-18 artworks clearly report R-18 gate
        for r18_url in [
            "https://www.pixiv.net/en/artworks/153109105",
            "https://www.pixiv.net/en/artworks/153837058",
        ] {
            let err = inspect_download_url(Arc::clone(&core), r18_url.into())
                .await
                .expect_err("expected R-18 Pixiv error");
            assert_eq!(
                err,
                "Pixiv requires sign-in to download this link.",
                "unexpected error for {}: {}",
                r18_url,
                err
            );
            println!("PIXIV R-18 GATE OK: {} -> {}", r18_url, err);
        }
    }

    #[test]
    fn v146_dm_fixes_stage_cookies_urls_temp_tracks_and_webm() {
        // 1) Multi-line clipboard URL extraction & WHATWG concat prevention
        assert_eq!(
            extract_first_url_token("Check this:\nhttps://www.pixiv.net/en/artworks/12345\nhttps://other.com/b"),
            "https://www.pixiv.net/en/artworks/12345"
        );
        assert_eq!(
            normalize_download_url("https://example.com/a\nhttps://example.com/b").unwrap(),
            "https://example.com/a"
        );

        // 2) download.bin placeholder replaced by MIME extension
        assert_eq!(
            ensure_filename_ext("download.bin".into(), "application/pdf", "https://example.com/?id=1"),
            "download.pdf"
        );

        // 3) Extended yt-dlp temp track patterns
        assert!(is_ytdlp_temp_track("video.f251-drc.webm", Some("video")));
        assert!(is_ytdlp_temp_track("video.f140-1.m4a", Some("video")));
        assert!(is_ytdlp_temp_track("video.f100026.mp4", Some("video")));
        assert!(is_ytdlp_temp_track("video.fhls-2500.mp4", Some("video")));
        assert!(!is_ytdlp_temp_track("01 - clip.f1.race [id].mp4", None));

        // 4) Per-domain auth cookie detection (no cross-site false expired prompt)
        let dir = tempfile::tempdir().unwrap();
        let ck_path = dir.path().join("session_cookies.txt");
        let future = now_unix_secs() + 3600;
        let cookies = vec![
            NetscapeCookie {
                domain: "pixiv.net".into(),
                include_subdomains: true,
                path: "/".into(),
                secure: true,
                http_only: true,
                expires: future,
                name: "PHPSESSID".into(),
                value: "pix_tok_123".into(),
            },
            NetscapeCookie {
                domain: "pixiv.net".into(),
                include_subdomains: true,
                path: "/".into(),
                secure: true,
                http_only: false,
                expires: future,
                name: "p_ab_id".into(),
                value: "anon".into(),
            },
            NetscapeCookie {
                domain: "doubleclick.net".into(),
                include_subdomains: true,
                path: "/".into(),
                secure: true,
                http_only: true,
                expires: future,
                name: "IDE".into(),
                value: "tracker".into(),
            },
            NetscapeCookie {
                domain: "x.com".into(),
                include_subdomains: true,
                path: "/".into(),
                secure: true,
                http_only: true,
                expires: future,
                name: "guest_id".into(),
                value: "anon_x".into(),
            },
            NetscapeCookie {
                domain: "fanbox.cc".into(),
                include_subdomains: true,
                path: "/".into(),
                secure: true,
                http_only: true,
                expires: future,
                name: "FANBOXSESSID".into(),
                value: "fb_tok".into(),
            },
        ];
        fs::write(&ck_path, format_netscape_cookies(&cookies)).unwrap();
        assert!(has_auth_cookie_for_url(&ck_path, "https://www.pixiv.net/en/artworks/1"));
        assert!(!has_auth_cookie_for_url(&ck_path, "https://www.youtube.com/watch?v=abc"));
        assert!(!has_auth_cookie_for_url(&ck_path, "https://x.com/user/status/1"));

        // 5) list_signed_in_sites filters trackers/guests and sign_out_site removes only chosen site
        let listed = list_signed_in_sites_from_cookies(&cookies, now_unix_secs());
        let keys: Vec<&str> = listed.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(keys, vec!["pixiv", "host:fanbox.cc"]);

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cfg = crate::state::AppConfig {
            cookies_file: Some(ck_path.to_string_lossy().to_string()),
            download_dir: dir.path().to_string_lossy().to_string(),
            ..Default::default()
        };
        let core = crate::state::AppCore {
            config: Mutex::new(cfg),
            http_client: reqwest::Client::builder().user_agent("Hustfy").build().unwrap(),
            download_client: reqwest::Client::builder()
                .user_agent("Hustfy")
                .no_gzip()
                .build()
                .unwrap(),
            download_client_h1: reqwest::Client::builder()
                .user_agent("Hustfy")
                .http1_only()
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
            app_data_dir: dir.path().to_path_buf(),
            events: tx,
        };
        let remaining = sign_out_site(&core, "pixiv");
        let rem_keys: Vec<&str> = remaining.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(rem_keys, vec!["host:fanbox.cc"]);
        let pending_raw = fs::read_to_string(pending_clear_domains_path(&core)).unwrap();
        assert!(pending_raw.contains("pixiv.net"));

        // 6) load_persisted_downloads normalizes legacy engine strings & drops orphan runtimes
        let legacy_json = serde_json::json!({
            "items": [
                {
                    "id": "yt1",
                    "title": "v",
                    "url": "https://www.youtube.com/watch?v=abc",
                    "engine": "Converting to MOV...",
                    "format": "Video · 1080p · MOV",
                    "status": "active",
                    "downloaded_bytes": 100,
                    "total_bytes": 200,
                    "progress": 50.0,
                    "speed_bps": 10.0,
                    "file_path": "",
                    "error": null,
                    "playlist": false,
                    "threads": 0
                },
                {
                    "id": "ht1",
                    "title": "f",
                    "url": "https://example.com/f.zip",
                    "engine": "Rust HTTP",
                    "format": "Direct HTTP",
                    "status": "paused",
                    "downloaded_bytes": 150,
                    "total_bytes": 200,
                    "progress": 75.0,
                    "speed_bps": 0.0,
                    "file_path": "",
                    "error": null,
                    "playlist": false,
                    "threads": 0
                }
            ],
            "runtimes": {
                "orphan": { "part_path": "Z:/does_not_exist.part", "chunks": null }
            }
        });
        fs::write(dir.path().join("downloads.json"), legacy_json.to_string()).unwrap();
        let (items, rts) = load_persisted_downloads(dir.path());
        assert_eq!(items[0].engine, "yt-dlp");
        assert_eq!(items[0].status, "paused");
        assert_eq!(items[1].downloaded_bytes, 0);
        assert_eq!(items[1].progress, 0.0);
        assert!(rts.is_empty());

        // 7) Round 1 audit regressions: Google Drive sign-in URL, registrable_host, external cookies.txt protection
        assert_eq!(
            signin_url_for_link("https://drive.usercontent.google.com/download?id=abc&export=download&confirm=t"),
            "https://accounts.google.com/ServiceLogin?service=wise&continue=https://drive.google.com/"
        );
        assert_eq!(registrable_host("files.example.com"), "example.com");
        assert_eq!(registrable_host("cdn.site.co.jp"), "site.co.jp");
        let ext_ck = dir.path().join("external_cookies.txt");
        let ext_cookies = vec![
            NetscapeCookie {
                domain: "pixiv.net".into(),
                include_subdomains: true,
                path: "/".into(),
                secure: true,
                http_only: true,
                expires: future,
                name: "PHPSESSID".into(),
                value: "ext_pix".into(),
            },
            NetscapeCookie {
                domain: "x.com".into(),
                include_subdomains: true,
                path: "/".into(),
                secure: true,
                http_only: true,
                expires: future,
                name: "auth_token".into(),
                value: "ext_x".into(),
            },
        ];
        let ext_raw = format_netscape_cookies(&ext_cookies);
        fs::write(&ext_ck, &ext_raw).unwrap();
        let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
        let cfg2 = crate::state::AppConfig {
            cookies_file: Some(ext_ck.to_string_lossy().to_string()),
            download_dir: dir.path().to_string_lossy().to_string(),
            ..Default::default()
        };
        let core2 = crate::state::AppCore {
            config: Mutex::new(cfg2),
            http_client: reqwest::Client::builder().user_agent("Hustfy").build().unwrap(),
            download_client: reqwest::Client::builder().user_agent("Hustfy").no_gzip().build().unwrap(),
            download_client_h1: reqwest::Client::builder().user_agent("Hustfy").http1_only().no_gzip().build().unwrap(),
            downloads: Arc::new(Mutex::new(Vec::new())),
            dl_cancels: Arc::new(Mutex::new(HashMap::new())),
            dl_runtime: Arc::new(Mutex::new(HashMap::new())),
            ytdlp_in_use: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            persist_lock: Arc::new(Mutex::new(())),
            converter_jobs: Arc::new(Mutex::new(Vec::new())),
            conv_cancels: Arc::new(Mutex::new(HashMap::new())),
            app_data_dir: dir.path().join("data2"),
            events: tx2,
        };
        fs::create_dir_all(&core2.app_data_dir).unwrap();
        let after = sign_out_site(&core2, "pixiv");
        assert_eq!(after.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(), vec!["x"]);
        assert_eq!(fs::read_to_string(&ext_ck).unwrap(), ext_raw);
        assert_eq!(
            site_display_name("https://drive.usercontent.google.com/download?id=1"),
            "Google Drive"
        );
        assert!(!has_auth_cookie_in_header(
            "https://drive.usercontent.google.com/download?id=1",
            "NID=abc; AEC=xyz"
        ));
    }

    #[tokio::test]
    async fn v148_single_stream_periodic_persist_and_crash_reload_reconciles_part() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let dl_dir = dir.path().join("dl");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&dl_dir).unwrap();

        let part_f = dl_dir.join("single.bin.part");
        fs::write(&part_f, vec![7u8; 42]).unwrap();

        let mk_item = |id: &str, status: &str, engine: &str, dl: u64, total: u64| {
            serde_json::json!({
                "id": id,
                "title": id,
                "url": format!("https://example.com/{}.bin", id),
                "engine": engine,
                "format": "Direct HTTP",
                "status": status,
                "downloaded_bytes": dl,
                "total_bytes": total,
                "progress": if total > 0 { dl as f64 / total as f64 * 100.0 } else { 0.0 },
                "speed_bps": 100.0,
                "file_path": dl_dir.join(format!("{}.bin", id)).to_string_lossy().to_string(),
                "error": null,
                "playlist": false,
                "threads": 0
            })
        };
        let persisted = serde_json::json!({
            "items": [
                mk_item("hard_active", "active", "Rust HTTP", 10, 100),
                mk_item("shutdown_paused", "paused", "Rust HTTP", 42, 100),
                mk_item("manual_paused", "paused", "Rust HTTP", 0, 100),
                mk_item("done_item", "done", "Rust HTTP", 100, 100),
                mk_item("err_item", "error", "Rust HTTP", 10, 100)
            ],
            "runtimes": {
                "shutdown_paused": {
                    "part_path": part_f.to_string_lossy().to_string(),
                    "chunks": null
                }
            },
            "auto_resume_ids": ["shutdown_paused", "done_item", "err_item"]
        });
        fs::write(data_dir.join("downloads.json"), persisted.to_string()).unwrap();

        let (loaded, _rts) = load_persisted_downloads(&data_dir);
        let pending = take_pending_auto_resume_ids(&data_dir);
        // Reverse scan keeps FIFO order: shutdown_paused (older) before hard_active (newer).
        assert_eq!(pending, vec!["shutdown_paused", "hard_active"]);
        let sp = loaded.iter().find(|i| i.id == "shutdown_paused").unwrap();
        assert_eq!(sp.downloaded_bytes, 42);
        assert!((sp.progress - 42.0).abs() < 0.001);
        let mp = loaded.iter().find(|i| i.id == "manual_paused").unwrap();
        assert_eq!(mp.status, "paused");
        assert!(take_pending_auto_resume_ids(&data_dir).is_empty());

        // cancel_all_downloads records active/queued only; pause_download removes manual pause.
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(crate::state::AppCore {
            config: Mutex::new(crate::state::AppConfig {
                download_dir: dl_dir.to_string_lossy().to_string(),
                ..Default::default()
            }),
            http_client: reqwest::Client::builder().user_agent("Hustfy").build().unwrap(),
            download_client: reqwest::Client::builder().user_agent("Hustfy").no_gzip().build().unwrap(),
            download_client_h1: reqwest::Client::builder().user_agent("Hustfy").http1_only().no_gzip().build().unwrap(),
            downloads: Arc::new(Mutex::new(vec![
                DownloadItem {
                    id: "newer_q".into(),
                    title: "q".into(),
                    url: "https://example.com/q".into(),
                    engine: "Rust HTTP".into(),
                    format: "Direct HTTP".into(),
                    status: "queued".into(),
                    downloaded_bytes: 0,
                    total_bytes: 100,
                    progress: 0.0,
                    speed_bps: 0.0,
                    file_path: String::new(),
                    error: None,
                    playlist: false,
                    threads: 0,
                    stage: None,
                },
                DownloadItem {
                    id: "older_a".into(),
                    title: "a".into(),
                    url: "https://example.com/a".into(),
                    engine: "Rust HTTP".into(),
                    format: "Direct HTTP".into(),
                    status: "active".into(),
                    downloaded_bytes: 5,
                    total_bytes: 100,
                    progress: 5.0,
                    speed_bps: 10.0,
                    file_path: String::new(),
                    error: None,
                    playlist: false,
                    threads: 0,
                    stage: Some("Waiting for network...".into()),
                },
                DownloadItem {
                    id: "stay_paused".into(),
                    title: "p".into(),
                    url: "https://example.com/p".into(),
                    engine: "Rust HTTP".into(),
                    format: "Direct HTTP".into(),
                    status: "paused".into(),
                    downloaded_bytes: 0,
                    total_bytes: 100,
                    progress: 0.0,
                    speed_bps: 0.0,
                    file_path: String::new(),
                    error: None,
                    playlist: false,
                    threads: 0,
                    stage: None,
                },
            ])),
            dl_cancels: Arc::new(Mutex::new(HashMap::new())),
            dl_runtime: Arc::new(Mutex::new(HashMap::new())),
            ytdlp_in_use: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            persist_lock: Arc::new(Mutex::new(())),
            converter_jobs: Arc::new(Mutex::new(Vec::new())),
            conv_cancels: Arc::new(Mutex::new(HashMap::new())),
            app_data_dir: data_dir.clone(),
            events: tx.clone(),
        });
        cancel_all_downloads(&core);
        // Second call during double shutdown must NOT wipe recorded auto_resume_ids.
        cancel_all_downloads(&core);
        assert_eq!(get_shutdown_auto_resume_ids(&data_dir), vec!["older_a", "newer_q"]);
        persist_downloads(&core);
        let raw_after = fs::read_to_string(data_dir.join("downloads.json")).unwrap();
        let parsed_after: PersistedDownloads = serde_json::from_str(&raw_after).unwrap();
        assert_eq!(parsed_after.auto_resume_ids, vec!["older_a", "newer_q"]);
        assert!(parsed_after.items.iter().all(|i| i.status == "paused" && i.stage.is_none()));
        pause_download(&core, "older_a").unwrap();
        assert_eq!(get_shutdown_auto_resume_ids(&data_dir), vec!["newer_q"]);
        set_shutdown_auto_resume_ids(&data_dir, Vec::new());

        // Live single-stream periodic persist writes non-zero downloaded_bytes mid-transfer (>2s).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let chunk1 = vec![0x41u8; 4096];
        let chunk2 = vec![0x42u8; 4096];
        let total_len = chunk1.len() + chunk2.len();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                total_len
            );
            sock.write_all(hdr.as_bytes()).await.unwrap();
            sock.write_all(&chunk1).await.unwrap();
            let _ = sock.flush().await;
            tokio::time::sleep(Duration::from_millis(2300)).await;
            sock.write_all(&chunk2).await.unwrap();
            let _ = sock.flush().await;
        });

        let item_id = "periodic_single".to_string();
        let dl_item = DownloadItem {
            id: item_id.clone(),
            title: "periodic.bin".into(),
            url: format!("http://{}/periodic.bin", addr),
            engine: "Rust HTTP".into(),
            format: "Direct HTTP".into(),
            status: "active".into(),
            downloaded_bytes: 0,
            total_bytes: total_len as u64,
            progress: 0.0,
            speed_bps: 0.0,
            file_path: dl_dir.join("periodic.bin").to_string_lossy().to_string(),
            error: None,
            playlist: false,
            threads: 1,
            stage: None,
        };
        let dls = Arc::new(Mutex::new(vec![dl_item.clone()]));
        let cancels = Arc::new(Mutex::new(HashMap::new()));
        let rts = Arc::new(Mutex::new(HashMap::new()));
        let plock = Arc::new(Mutex::new(()));
        let (ctx, crx) = watch::channel(false);
        cancels.lock().unwrap().insert(item_id.clone(), (1u64, ctx));
        let client = reqwest::Client::builder().user_agent("Hustfy").no_gzip().build().unwrap();
        let p_data = data_dir.clone();
        let task = tokio::spawn(run_http_download(
            tx,
            client,
            Arc::clone(&dls),
            cancels,
            rts,
            plock,
            p_data.clone(),
            dl_item,
            dl_dir.clone(),
            false,
            Some(ProbeResult {
                final_url: format!("http://{}/periodic.bin", addr),
                status: 200,
                content_type: "application/octet-stream".into(),
                content_disposition: None,
                total_bytes: total_len as u64,
                accept_ranges: false,
                etag: None,
                last_modified: None,
            }),
            1u64,
            crx,
        ));
        tokio::time::sleep(Duration::from_millis(2600)).await;
        let mid_json = fs::read_to_string(p_data.join("downloads.json")).unwrap_or_default();
        assert!(
            mid_json.contains(&format!("\"downloaded_bytes\": {}", total_len))
                || mid_json.contains("\"downloaded_bytes\": 4096"),
            "expected mid-stream persist of >=4096 bytes, got: {}",
            mid_json
        );
        task.await.unwrap();
        srv.await.unwrap();
        let final_item = dls.lock().unwrap()[0].clone();
        assert_eq!(final_item.status, "done");
        assert!(final_item.stage.is_none());
    }

    #[tokio::test]
    async fn v148_transient_network_backoff_and_active_worker_guard() {
        assert_eq!(network_backoff(1), Duration::from_secs(1));
        assert_eq!(network_backoff(2), Duration::from_secs(2));
        assert_eq!(network_backoff(3), Duration::from_secs(4));
        assert_eq!(network_backoff(4), Duration::from_secs(8));
        assert_eq!(network_backoff(5), Duration::from_secs(15));
        assert_eq!(network_backoff(20), Duration::from_secs(15));

        assert!(is_transient_network_message("Connection stalled (timeout)"));
        assert!(is_transient_network_message("os error 10054: connection reset"));
        assert!(is_transient_network_message("failed to lookup address information (11001)"));
        assert!(!is_transient_network_message("invalid certificate: expired"));
        assert!(!is_transient_network_message("unknown issuer"));
        assert!(!is_transient_network_message("received fatal alert: UnknownCA"));
        assert!(!is_transient_network_message("error sending request for url (https://example.com/dns-backup.zip)"));
        assert!(is_transient_network_message("connection closed before message completed for url (https://example.com/ssl-certificate-guide.pdf)"));
        assert!(is_transient_network_message("unexpected end of file"));
        assert!(is_transient_network_message("request or response body error for url (https://example.com)"));
        assert!(!is_transient_network_message("invalid URL"));

        // Verify real reqwest 0.12 Kind::Body truncated-body error is classified as transient.
        let body_srv = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let body_addr = body_srv.local_addr().unwrap();
        let body_task = tokio::spawn(async move {
            let (mut s, _) = body_srv.accept().await.unwrap();
            let mut b = [0u8; 1024];
            let _ = s.read(&mut b).await;
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5000\r\nConnection: close\r\n\r\nhi")
                .await
                .unwrap();
        });
        let test_client = reqwest::Client::builder().no_gzip().build().unwrap();
        let resp = test_client
            .get(format!("http://{}/trunc", body_addr))
            .send()
            .await
            .unwrap();
        let body_err = resp.bytes().await.unwrap_err();
        let body_chain = error_chain_lower(&body_err);
        assert!(
            body_err.is_body() || body_err.is_decode(),
            "expected body/decode error, got {:?} ({})",
            body_err,
            body_chain
        );
        assert!(
            is_transient_network_error(&body_err),
            "truncated body error must be transient: {:?} ({})",
            body_err,
            body_chain
        );
        body_task.await.unwrap();

        // Verify start_download_from_preview tracks active_worker_count while running.
        let prev_srv = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let prev_addr = prev_srv.local_addr().unwrap();
        let prev_srv_task = tokio::spawn(async move {
            let (mut s, _) = prev_srv.accept().await.unwrap();
            let mut b = [0u8; 1024];
            let _ = s.read(&mut b).await;
            tokio::time::sleep(Duration::from_millis(250)).await;
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone")
                .await
                .unwrap();
        });
        let pdir = tempfile::tempdir().unwrap();
        let (ptx, _prx) = tokio::sync::mpsc::unbounded_channel();
        let pcore = Arc::new(crate::state::AppCore {
            config: Mutex::new(crate::state::AppConfig {
                download_dir: pdir.path().to_string_lossy().to_string(),
                ..Default::default()
            }),
            http_client: test_client.clone(),
            download_client: test_client.clone(),
            download_client_h1: reqwest::Client::builder().http1_only().tcp_nodelay(true).build().unwrap(),
            downloads: Arc::new(Mutex::new(Vec::new())),
            dl_cancels: Arc::new(Mutex::new(HashMap::new())),
            dl_runtime: Arc::new(Mutex::new(HashMap::new())),
            ytdlp_in_use: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            persist_lock: Arc::new(Mutex::new(())),
            converter_jobs: Arc::new(Mutex::new(Vec::new())),
            conv_cancels: Arc::new(Mutex::new(HashMap::new())),
            app_data_dir: pdir.path().join("pdata"),
            events: ptx,
        });
        fs::create_dir_all(&pcore.app_data_dir).unwrap();
        let before_prev = active_worker_count();
        let started_prev = start_download_from_preview(
            Arc::clone(&pcore),
            LinkPreview {
                url: format!("http://{}/prev.bin", prev_addr),
                kind: LinkKind::DirectFile {
                    filename: "prev.bin".into(),
                    total_bytes: 4,
                    accept_ranges: false,
                    is_image: false,
                },
                probe: Some(ProbeResult {
                    final_url: format!("http://{}/prev.bin", prev_addr),
                    status: 200,
                    content_type: "application/octet-stream".into(),
                    content_disposition: None,
                    total_bytes: 4,
                    accept_ranges: false,
                    etag: None,
                    last_modified: None,
                }),
            },
            "Direct HTTP".into(),
            false,
            1,
        )
        .await
        .unwrap();
        assert!(active_worker_count() > before_prev, "start_download_from_preview must enter ActiveDlGuard");
        prev_srv_task.await.unwrap();
        let wait_done = Instant::now() + Duration::from_secs(5);
        while Instant::now() < wait_done {
            let st = pcore.downloads.lock().unwrap().iter().find(|d| d.id == started_prev.id).map(|d| d.status.clone());
            if st.as_deref() == Some("done") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            pcore.downloads.lock().unwrap()[0].status,
            "done"
        );

        let before = active_worker_count();
        {
            let _g = ActiveDlGuard::enter();
            assert_eq!(active_worker_count(), before + 1);
        }
        assert_eq!(active_worker_count(), before);

        let act = Arc::new(AtomicUsize::new(1));
        let wait = Arc::new(AtomicUsize::new(0));
        {
            let mut wg = WorkerWaitGuard::adopted(Arc::clone(&act), Arc::clone(&wait));
            wg.set_waiting(true);
            wg.set_waiting(true); // idempotent
            assert_eq!(wait.load(Ordering::Acquire), 1);
            assert_eq!(act.load(Ordering::Acquire), 1);
        }
        assert_eq!(wait.load(Ordering::Acquire), 0);
        assert_eq!(act.load(Ordering::Acquire), 0);

        // Single-stream mid-transfer drop waits, reconnects via Range, and completes byte-exact.
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let dl_dir = dir.path().join("dl");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&dl_dir).unwrap();
        let payload: Vec<u8> = (0..16_384).map(|i| (i % 251) as u8).collect();
        let split = 8192usize;
        let payload_srv = payload.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            // Request 1: send half then abruptly drop connection.
            let (mut s1, _) = listener.accept().await.unwrap();
            let mut b1 = [0u8; 2048];
            let _ = s1.read(&mut b1).await;
            let hdr1 = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                payload_srv.len()
            );
            s1.write_all(hdr1.as_bytes()).await.unwrap();
            s1.write_all(&payload_srv[..split]).await.unwrap();
            drop(s1);
            // Request 2: serve remaining range cleanly.
            let (mut s2, _) = listener.accept().await.unwrap();
            let mut b2 = [0u8; 2048];
            let n = s2.read(&mut b2).await.unwrap();
            let req = String::from_utf8_lossy(&b2[..n]);
            let start = req
                .lines()
                .find_map(|l| l.to_ascii_lowercase().strip_prefix("range: bytes=").map(str::to_string))
                .and_then(|v| v.split('-').next().and_then(|s| s.parse::<usize>().ok()))
                .unwrap_or(0);
            let hdr2 = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                start,
                payload_srv.len() - 1,
                payload_srv.len(),
                payload_srv.len() - start
            );
            s2.write_all(hdr2.as_bytes()).await.unwrap();
            s2.write_all(&payload_srv[start..]).await.unwrap();
            let _ = s2.flush().await;
        });

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let item = DownloadItem {
            id: "drop_wait".into(),
            title: "drop.bin".into(),
            url: format!("http://{}/drop.bin", addr),
            engine: "Rust HTTP".into(),
            format: "Direct HTTP".into(),
            status: "active".into(),
            downloaded_bytes: 0,
            total_bytes: payload.len() as u64,
            progress: 0.0,
            speed_bps: 0.0,
            file_path: dl_dir.join("drop.bin").to_string_lossy().to_string(),
            error: None,
            playlist: false,
            threads: 1,
            stage: None,
        };
        let dls = Arc::new(Mutex::new(vec![item.clone()]));
        let cancels = Arc::new(Mutex::new(HashMap::new()));
        let rts = Arc::new(Mutex::new(HashMap::new()));
        let (ctx, crx) = watch::channel(false);
        cancels.lock().unwrap().insert(item.id.clone(), (1u64, ctx));
        let client = reqwest::Client::builder().user_agent("Hustfy").no_gzip().build().unwrap();
        run_http_download(
            tx,
            client,
            Arc::clone(&dls),
            cancels,
            rts,
            Arc::new(Mutex::new(())),
            data_dir,
            item,
            dl_dir.clone(),
            false,
            Some(ProbeResult {
                final_url: format!("http://{}/drop.bin", addr),
                status: 200,
                content_type: "application/octet-stream".into(),
                content_disposition: None,
                total_bytes: payload.len() as u64,
                accept_ranges: false,
                etag: None,
                last_modified: None,
            }),
            1u64,
            crx,
        )
        .await;
        srv.await.unwrap();
        let done = dls.lock().unwrap()[0].clone();
        assert_eq!(done.status, "done", "error={:?}", done.error);
        assert!(done.stage.is_none());
        assert_eq!(fs::read(&done.file_path).unwrap(), payload);

        // Clean 0-byte truncated 206 EOF must fail via MAX_RETRIES, NOT hang 600s in outage wait.
        let eof_srv = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let eof_addr = eof_srv.local_addr().unwrap();
        let eof_task = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut s, _)) = eof_srv.accept().await else {
                    break;
                };
                let mut b = [0u8; 1024];
                let _ = s.read(&mut b).await;
                let _ = s
                    .write_all(
                        b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-99/100\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
        });
        let eof_part = dl_dir.join("eof.bin.part");
        fs::write(&eof_part, vec![0u8; 100]).unwrap();
        let eof_done = AtomicU64::new(10); // >0 so outage-wait would activate if EOF were misclassified
        let eof_rejected = AtomicBool::new(false);
        let (_etx, mut erx) = watch::channel(false);
        let eof_start = Instant::now();
        let (eof_res, _) = tokio::time::timeout(
            Duration::from_secs(20),
            download_range_sequential(
                &test_client,
                &format!("http://{}/eof", eof_addr),
                &eof_part,
                ChunkState {
                    start: 0,
                    end: 99,
                    current: 0,
                },
                &eof_done,
                None,
                &eof_rejected,
                &mut erx,
                true,
                None,
            ),
        )
        .await
        .expect("clean truncated 206 EOF must not hang in 600s wait");
        assert!(eof_res.is_err(), "expected error on clean truncated 206 EOF, got {:?}", eof_res);
        assert!(eof_start.elapsed() < Duration::from_secs(15));
        eof_task.abort();
    }

    #[test]
    fn v200_extract_all_urls_and_size_label_parsing() {
        let raw = "check https://example.com/a.mp4, (https://example.com/b.png) https://example.com/a.mp4 ftp://ignored http://127.0.0.1:8080/c";
        let got = extract_all_url_tokens(raw);
        assert_eq!(
            got,
            vec![
                "https://example.com/a.mp4",
                "https://example.com/b.png",
                "http://127.0.0.1:8080/c",
            ]
        );
        let many = (0..60)
            .map(|i| format!("https://example.com/f{}", i))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(extract_all_url_tokens(&many).len(), 50);

        assert_eq!(
            parse_media_format("Video · 1080p · MP4 (~84 MB)"),
            ParsedMediaFormat::Video {
                height: Some(1080),
                out_ext: "mp4"
            }
        );
        assert_eq!(
            parse_media_format("Video · 720p60 · WebM (~42 MB)"),
            ParsedMediaFormat::Video {
                height: Some(720),
                out_ext: "webm"
            }
        );
        // Middle (~size) must NOT be misparsed as video height.
        assert_eq!(
            parse_media_format("Video · Best (~480 MB) · MP4"),
            ParsedMediaFormat::Video {
                height: None,
                out_ext: "mp4"
            }
        );
        assert_eq!(
            parse_media_format("Video · 360p (~720 MB) · MP4"),
            ParsedMediaFormat::Video {
                height: Some(360),
                out_ext: "mp4"
            }
        );
        let labels = build_video_quality_labels_with_sizes(&[
            (1080, 60.0, 84 * 1024 * 1024),
            (720, 30.0, 0),
        ]);
        assert_eq!(labels, vec!["1080p60 (~84 MB)", "720p"]);
    }

    #[test]
    fn v213_safe_direct_open_path_blocks_executables() {
        for blocked in [
            "setup.exe",
            "install.MSI",
            "script.bat",
            "run.ps1",
            "shortcut.lnk",
            "evil.cmd",
            "lib.dll",
            "macro.vbs",
            "app.jar",
            "dropper.hta",
        ] {
            assert!(
                !is_safe_direct_open_path(blocked),
                "expected blocked: {}",
                blocked
            );
        }
        for allowed in [
            "video.mp4",
            "photo.png",
            "doc.pdf",
            "audio.mp3",
            "archive.zip",
            "notes.docx",
            "song.wav",
        ] {
            assert!(
                is_safe_direct_open_path(allowed),
                "expected allowed: {}",
                allowed
            );
        }
    }

    #[test]
    fn v230_unified_google_onedrive_and_quality_pref() {
        assert!(signin_url_for_link("https://www.youtube.com/watch?v=dQw4w9WgXcQ").contains("accounts.google.com"));
        assert!(signin_url_for_link("https://drive.google.com/file/d/abc/view").contains("accounts.google.com"));
        assert!(signin_url_for_link("https://1drv.ms/u/s!abc").contains("login.live.com"));
        assert!(signin_url_for_link("https://onedrive.live.com/?id=abc").contains("login.live.com"));
        assert!(KNOWN_SITE_AUTHS.iter().any(|(k, lbl, _, _)| *k == "google" && lbl.contains("YouTube") && lbl.contains("Drive")));
        assert!(KNOWN_SITE_AUTHS.iter().any(|(k, _, _, _)| *k == "onedrive"));

        let opts = vec![
            "Best".to_string(),
            "1080p (~120 MB)".to_string(),
            "720p (~60 MB)".to_string(),
        ];
        assert_eq!(normalize_quality_pref("1080p (~120 MB)"), "1080p");
        assert_eq!(
            match_quality_pref(&opts, "1080p (~999 MB)"),
            Some("1080p (~120 MB)".to_string())
        );
        assert_eq!(
            match_quality_pref(&opts, "720p"),
            Some("720p (~60 MB)".to_string())
        );
    }
}
