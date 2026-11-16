use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriveConfig {
    pub id: String,
    pub name: String,
    pub drive_letter: String,
    pub ip: String,
    pub port: u16,
    #[serde(default)]
    pub share_name: String,
    #[serde(default)]
    pub share_names: Vec<String>,
    pub username: String,
    pub password: String,
    pub enabled: bool,
    pub auto_mount: bool,
}

impl DriveConfig {
    pub fn normalized_shares(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for s in &self.share_names {
            for part in s.split([',', ';', '，']) {
                let cleaned = part.trim().trim_matches('\\').trim_matches('/').to_string();
                if !cleaned.is_empty() && !out.iter().any(|x| x.eq_ignore_ascii_case(&cleaned)) {
                    out.push(cleaned);
                }
            }
        }
        if out.is_empty() {
            for part in self.share_name.split([',', ';', '，']) {
                let cleaned = part.trim().trim_matches('\\').trim_matches('/').to_string();
                if !cleaned.is_empty() && !out.iter().any(|x| x.eq_ignore_ascii_case(&cleaned)) {
                    out.push(cleaned);
                }
            }
        }
        out
    }

    pub fn sync_share_fields(&mut self) {
        let list = self.normalized_shares();
        self.share_names = list.clone();
        self.share_name = list.join(", ");
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    pub auto_start_windows: bool,
    pub minimize_to_tray: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            auto_start_windows: false,
            minimize_to_tray: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub settings: AppSettings,
    pub drives: Vec<DriveConfig>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            settings: AppSettings::default(),
            drives: vec![
                DriveConfig {
                    id: "server-main".to_string(),
                    name: "Cotice Server".to_string(),
                    drive_letter: "S:".to_string(),
                    ip: "192.168.1.20".to_string(),
                    port: 445,
                    share_name: "Share".to_string(),
                    share_names: vec!["Share".to_string()],
                    username: "".to_string(),
                    password: "".to_string(),
                    enabled: true,
                    auto_mount: true,
                },
                DriveConfig {
                    id: "nas-main".to_string(),
                    name: "局域网 NAS".to_string(),
                    drive_letter: "N:".to_string(),
                    ip: "192.168.1.100".to_string(),
                    port: 445,
                    share_name: "".to_string(),
                    share_names: Vec::new(),
                    username: "".to_string(),
                    password: "".to_string(),
                    enabled: false,
                    auto_mount: true,
                },
            ],
        }
    }
}

pub fn config_file_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("CoticeDrive").join("config.json")
}

pub fn load_config() -> AppConfig {
    let path = config_file_path();
    if let Ok(raw) = fs::read_to_string(&path) {
        if let Ok(mut cfg) = serde_json::from_str::<AppConfig>(&raw) {
            for d in &mut cfg.drives {
                d.drive_letter = normalize_drive_letter(&d.drive_letter);
                if d.port == 0 {
                    d.port = 445;
                }
                d.sync_share_fields();
            }
            return cfg;
        }
    }
    let cfg = AppConfig::default();
    let _ = save_config(&cfg);
    cfg
}

pub fn save_config(cfg: &AppConfig) -> Result<(), String> {
    let path = config_file_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {e}"))?;
    }
    let json = serde_json::to_string_pretty(cfg).map_err(|e| format!("序列化配置失败: {e}"))?;
    fs::write(&path, json).map_err(|e| format!("写入配置失败: {e}"))?;
    Ok(())
}

pub fn normalize_drive_letter(input: &str) -> String {
    let ch = input
        .trim()
        .chars()
        .find(|c| c.is_ascii_alphabetic())
        .unwrap_or('S')
        .to_ascii_uppercase();
    format!("{ch}:")
}

pub fn build_unc_root(ip: &str, share_name: &str) -> String {
    let ip_clean = ip.trim().trim_start_matches('\\').trim_end_matches('\\');
    let share_clean = share_name.trim().trim_matches('\\').trim_matches('/');
    if share_clean.is_empty() {
        format!(r"\\{ip_clean}")
    } else {
        format!(r"\\{ip_clean}\{share_clean}")
    }
}
