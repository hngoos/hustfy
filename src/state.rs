use crate::converter::ConverterJob;
use crate::downloader::{load_persisted_downloads, DownloadItem, DownloadRuntime};
use crate::events::EventTx;
use directories::{ProjectDirs, UserDirs};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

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

pub fn resolve_data_dir() -> PathBuf {
    if let Some(dir) = exe_dir() {
        if !is_dev_target_dir(&dir)
            && (dir.join("data").is_dir() || dir.join("hustfy.portable").is_file())
        {
            return dir.join("data");
        }
    }
    ProjectDirs::from("com", "hustfy", "desktop")
        .map(|p| p.data_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".hustfy-data"))
}

pub fn resolve_tools_dir(app_data_dir: &Path) -> PathBuf {
    if let Some(dir) = exe_dir() {
        if !is_dev_target_dir(&dir) {
            let cand = dir.join("tools");
            if cand.is_dir() || fs::create_dir_all(&cand).is_ok() {
                return cand;
            }
        }
    }
    app_data_dir.join("tools")
}

pub fn bundled_tool_search_dirs(app_data_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dir) = exe_dir() {
        if !is_dev_target_dir(&dir) {
            dirs.push(dir.join("tools"));
        }
    }
    if let Some(data) = app_data_dir {
        let cand = data.join("tools");
        if !dirs.contains(&cand) {
            dirs.push(cand);
        }
    }
    dirs
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default = "AppConfig::default_theme")]
    pub theme: String,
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
}

impl AppConfig {
    pub fn default_theme() -> String {
        "dark".into()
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
                return dl.join("Hustfy").to_string_lossy().to_string();
            }
            return user_dirs
                .home_dir()
                .join("Downloads")
                .join("Hustfy")
                .to_string_lossy()
                .to_string();
        }
        "Downloads\\Hustfy".into()
    }

    pub fn normalize(mut self) -> Self {
        if self.theme != "light" && self.theme != "dark" {
            self.theme = Self::default_theme();
        }
        self.last_route = match self.last_route.as_str() {
            "downloads" | "converter" | "image" => self.last_route,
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
        self
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            theme: Self::default_theme(),
            download_dir: Self::default_download_dir(),
            last_route: Self::default_last_route(),
            dl_threads: 0,
            window_width: Self::default_window_width(),
            window_height: Self::default_window_height(),
        }
    }
}

pub struct AppCore {
    pub config: Mutex<AppConfig>,
    pub http_client: reqwest::Client,
    pub downloads: Arc<Mutex<Vec<DownloadItem>>>,
    pub dl_cancels: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    pub dl_runtime: Arc<Mutex<HashMap<String, DownloadRuntime>>>,
    pub converter_jobs: Arc<Mutex<Vec<ConverterJob>>>,
    pub conv_cancels: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    pub app_data_dir: PathBuf,
    pub events: EventTx,
}

impl AppCore {
    pub fn load(events: EventTx) -> Self {
        let app_data_dir = resolve_data_dir();

        let _ = fs::create_dir_all(&app_data_dir);
        let config_path = app_data_dir.join("config.json");
        let config = fs::read_to_string(&config_path)
            .ok()
            .and_then(|s| serde_json::from_str::<AppConfig>(&s).ok())
            .map(AppConfig::normalize)
            .unwrap_or_default();

        let _ = fs::create_dir_all(&config.download_dir);

        let http_client = reqwest::Client::builder()
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
            .tcp_nodelay(true)
            .pool_max_idle_per_host(32)
            .pool_idle_timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        let (items, runtimes) = load_persisted_downloads(&app_data_dir);

        Self {
            config: Mutex::new(config),
            http_client,
            downloads: Arc::new(Mutex::new(items)),
            dl_cancels: Arc::new(Mutex::new(HashMap::new())),
            dl_runtime: Arc::new(Mutex::new(runtimes)),
            converter_jobs: Arc::new(Mutex::new(Vec::new())),
            conv_cancels: Arc::new(Mutex::new(HashMap::new())),
            app_data_dir,
            events,
        }
    }

    pub fn save_config(&self, cfg: &AppConfig) -> Result<(), String> {
        fs::create_dir_all(&self.app_data_dir).map_err(|e| e.to_string())?;
        let path = self.app_data_dir.join("config.json");
        let tmp = path.with_extension("json.tmp");
        let json = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
        fs::write(&tmp, json).map_err(|e| e.to_string())?;
        if path.exists() {
            let _ = fs::remove_file(&path);
        }
        fs::rename(&tmp, &path).map_err(|e| e.to_string())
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
        }
        .normalize();
        assert_eq!(cfg.theme, "dark");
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
}
