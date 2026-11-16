use crate::config::{AppConfig, DriveConfig, build_unc_root, load_config, normalize_drive_letter, save_config};
use crate::smb_session::{connect_unc, disconnect_unc, probe_tcp};
use crate::vfs::{BackendTarget, CoticeFs, ShareBinding, SharedDriveRuntime};
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;
use winfsp::host::{FileSystemHost, FineGuard, VolumeParams};

#[derive(Debug, Clone, Serialize)]
pub struct DriveStatus {
    pub id: String,
    pub name: String,
    pub drive_letter: String,
    pub ip: String,
    pub port: u16,
    pub share_name: String,
    pub share_names: Vec<String>,
    pub unc_root: String,
    pub enabled: bool,
    pub mounted: bool,
    pub online: bool,
    pub latency_ms: u64,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub last_error: Option<String>,
}

struct MountedInstance {
    host: FileSystemHost<CoticeFs, FineGuard>,
    runtime: Arc<SharedDriveRuntime>,
    drive_letter: String,
}

unsafe impl Send for MountedInstance {}

pub struct DriveManager {
    config: RwLock<AppConfig>,
    mounts: Mutex<HashMap<String, MountedInstance>>,
    stop_flag: AtomicBool,
}

fn build_bindings(drive: &DriveConfig) -> Vec<ShareBinding> {
    drive
        .normalized_shares()
        .into_iter()
        .map(|name| ShareBinding {
            unc_root: build_unc_root(&drive.ip, &name),
            name,
        })
        .collect()
}

impl DriveManager {
    pub fn new() -> Arc<Self> {
        let cfg = load_config();
        let mgr = Arc::new(Self {
            config: RwLock::new(cfg),
            mounts: Mutex::new(HashMap::new()),
            stop_flag: AtomicBool::new(false),
        });
        mgr.start_health_loop();
        mgr
    }

    pub fn mount_enabled_on_startup(&self) {
        let drives = self.config.read().drives.clone();
        for d in drives {
            if d.enabled && d.auto_mount && !d.ip.trim().is_empty() && !d.normalized_shares().is_empty() {
                let _ = self.mount_drive(&d.id);
            }
        }
    }

    pub fn get_config(&self) -> AppConfig {
        self.config.read().clone()
    }

    pub fn save_settings(
        &self,
        auto_start_windows: bool,
        minimize_to_tray: bool,
    ) -> Result<AppConfig, String> {
        {
            let mut cfg = self.config.write();
            cfg.settings.auto_start_windows = auto_start_windows;
            cfg.settings.minimize_to_tray = minimize_to_tray;
            save_config(&cfg)?;
        }
        set_windows_autostart(auto_start_windows)?;
        Ok(self.get_config())
    }

    pub fn upsert_drive(&self, mut drive: DriveConfig) -> Result<AppConfig, String> {
        drive.drive_letter = normalize_drive_letter(&drive.drive_letter);
        drive.ip = drive.ip.trim().to_string();
        drive.sync_share_fields();
        if drive.port == 0 {
            drive.port = 445;
        }
        if drive.id.trim().is_empty() {
            drive.id = format!(
                "drv-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(1)
            );
        }

        let (was_mounted, old_letter) = {
            let mounts = self.mounts.lock();
            if let Some(m) = mounts.get(&drive.id) {
                (true, Some(m.drive_letter.clone()))
            } else {
                (false, None)
            }
        };

        {
            let mut cfg = self.config.write();
            if let Some(existing) = cfg.drives.iter_mut().find(|d| d.id == drive.id) {
                *existing = drive.clone();
            } else {
                cfg.drives.push(drive.clone());
            }
            save_config(&cfg)?;
        }

        if was_mounted {
            if !drive.enabled || old_letter.as_deref() != Some(&drive.drive_letter) {
                let _ = self.unmount_drive(&drive.id);
                if drive.enabled && !drive.normalized_shares().is_empty() {
                    let _ = self.mount_drive(&drive.id);
                }
            } else {
                self.hot_reload_target(&drive)?;
            }
        } else if drive.enabled
            && drive.auto_mount
            && !drive.ip.is_empty()
            && !drive.normalized_shares().is_empty()
        {
            let _ = self.mount_drive(&drive.id);
        }

        Ok(self.get_config())
    }

    pub fn delete_drive(&self, id: &str) -> Result<AppConfig, String> {
        let _ = self.unmount_drive(id);
        let mut cfg = self.config.write();
        cfg.drives.retain(|d| d.id != id);
        save_config(&cfg)?;
        Ok(cfg.clone())
    }

    fn hot_reload_target(&self, drive: &DriveConfig) -> Result<(), String> {
        let new_bindings = build_bindings(drive);
        let runtime = {
            let mounts = self.mounts.lock();
            mounts.get(&drive.id).map(|m| m.runtime.clone())
        };
        if let Some(rt) = runtime {
            let old_bindings = rt.target.read().shares.clone();
            for old in &old_bindings {
                if !new_bindings.iter().any(|b| b.unc_root == old.unc_root) {
                    disconnect_unc(&old.unc_root);
                }
            }
            {
                let mut t = rt.target.write();
                t.label = drive.name.clone();
                t.ip = drive.ip.clone();
                t.port = drive.port;
                t.shares = new_bindings;
            }
            self.probe_and_connect(drive, &rt);
        }
        Ok(())
    }

    fn probe_and_connect(&self, drive: &DriveConfig, rt: &SharedDriveRuntime) {
        let bindings = build_bindings(drive);
        if bindings.is_empty() {
            rt.online.store(false, Ordering::SeqCst);
            *rt.last_error.write() = Some("尚未选择共享文件夹".to_string());
            return;
        }
        if let Some(ms) = probe_tcp(&drive.ip, drive.port, 700) {
            rt.latency_ms.store(ms, Ordering::Relaxed);
            let mut first_err: Option<String> = None;
            let mut any_ok = false;
            for b in &bindings {
                match connect_unc(&b.unc_root, &drive.username, &drive.password, &drive.ip) {
                    Ok(()) => any_ok = true,
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(format!("{} -> {}", b.name, e));
                        }
                    }
                }
            }
            if any_ok {
                rt.online.store(true, Ordering::SeqCst);
                *rt.last_error.write() = first_err;
                rt.refresh_space();
            } else {
                rt.online.store(false, Ordering::SeqCst);
                *rt.last_error.write() = first_err;
            }
        } else {
            rt.online.store(false, Ordering::SeqCst);
            rt.latency_ms.store(0, Ordering::Relaxed);
            *rt.last_error.write() = Some(format!("无法连接 {}:{}", drive.ip, drive.port));
        }
    }

    pub fn mount_drive(&self, id: &str) -> Result<DriveStatus, String> {
        let drive = self
            .config
            .read()
            .drives
            .iter()
            .find(|d| d.id == id)
            .cloned()
            .ok_or_else(|| "找不到该磁盘配置".to_string())?;

        let shares = build_bindings(&drive);
        if drive.ip.trim().is_empty() || shares.is_empty() {
            return Err("请先填写服务器 IP 并至少选择 1 个共享文件夹".to_string());
        }

        let letter = normalize_drive_letter(&drive.drive_letter);
        {
            let mounts = self.mounts.lock();
            if mounts.contains_key(id) {
                return self
                    .get_statuses()
                    .into_iter()
                    .find(|s| s.id == id)
                    .ok_or_else(|| "状态获取失败".to_string());
            }
            for m in mounts.values() {
                if m.drive_letter == letter {
                    return Err(format!("盘符 {letter} 已被 Cotice Drive 的其他挂载占用"));
                }
            }
        }

        let runtime = SharedDriveRuntime::new(BackendTarget {
            label: drive.name.clone(),
            ip: drive.ip.clone(),
            port: drive.port,
            shares,
        });

        self.probe_and_connect(&drive, &runtime);

        let mut vp = VolumeParams::new();
        vp.sector_size(4096)
            .sectors_per_allocation_unit(1)
            .max_component_length(255)
            .file_info_timeout(500)
            .dir_info_timeout(500)
            .volume_info_timeout(3000)
            .case_sensitive_search(false)
            .case_preserved_names(true)
            .unicode_on_disk(true)
            .persistent_acls(false)
            .post_cleanup_when_modified_only(true)
            .pass_query_directory_pattern(true)
            .flush_and_purge_on_cleanup(true)
            .filesystem_name("CoticeDrive");

        let fs_ctx = CoticeFs::new(runtime.clone());
        let mut host: FileSystemHost<CoticeFs, FineGuard> = FileSystemHost::new(vp, fs_ctx)
            .map_err(|e| format!("创建 WinFsp 文件系统失败 (请确认已安装 WinFsp): {e:?}"))?;

        host.mount(letter.as_str())
            .map_err(|e| format!("挂载盘符 {letter} 失败 (可能盘符已被系统占用): {e:?}"))?;
        host.start()
            .map_err(|e| format!("启动虚拟盘调度器失败: {e:?}"))?;

        {
            let mut cfg = self.config.write();
            if let Some(d) = cfg.drives.iter_mut().find(|d| d.id == id) {
                d.enabled = true;
                let _ = save_config(&cfg);
            }
        }

        self.mounts.lock().insert(
            id.to_string(),
            MountedInstance {
                host,
                runtime,
                drive_letter: letter,
            },
        );

        self.get_statuses()
            .into_iter()
            .find(|s| s.id == id)
            .ok_or_else(|| "挂载成功但状态读取失败".to_string())
    }

    pub fn unmount_drive(&self, id: &str) -> Result<(), String> {
        let removed = self.mounts.lock().remove(id);
        if let Some(mut inst) = removed {
            inst.host.stop();
            inst.host.unmount();
            let shares = inst.runtime.target.read().shares.clone();
            for s in shares {
                disconnect_unc(&s.unc_root);
            }
        }
        Ok(())
    }

    pub fn reconnect_drive(&self, id: &str) -> Result<DriveStatus, String> {
        let drive = self
            .config
            .read()
            .drives
            .iter()
            .find(|d| d.id == id)
            .cloned()
            .ok_or_else(|| "找不到该磁盘配置".to_string())?;
        let runtime = {
            let mounts = self.mounts.lock();
            mounts.get(id).map(|m| m.runtime.clone())
        };
        if let Some(rt) = runtime {
            for b in build_bindings(&drive) {
                disconnect_unc(&b.unc_root);
            }
            self.probe_and_connect(&drive, &rt);
            self.get_statuses()
                .into_iter()
                .find(|s| s.id == id)
                .ok_or_else(|| "状态获取失败".to_string())
        } else {
            self.mount_drive(id)
        }
    }

    pub fn unmount_all(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        let keys: Vec<String> = self.mounts.lock().keys().cloned().collect();
        for k in keys {
            let _ = self.unmount_drive(&k);
        }
    }

    pub fn get_statuses(&self) -> Vec<DriveStatus> {
        let cfg = self.config.read().clone();
        let mounts = self.mounts.lock();
        cfg.drives
            .into_iter()
            .map(|d| {
                let share_names = d.normalized_shares();
                let share_joined = share_names.join(", ");
                if let Some(inst) = mounts.get(&d.id) {
                    let t = inst.runtime.target.read().clone();
                    DriveStatus {
                        id: d.id,
                        name: d.name,
                        drive_letter: inst.drive_letter.clone(),
                        ip: t.ip.clone(),
                        port: t.port,
                        share_name: share_joined,
                        share_names: t.shares.iter().map(|s| s.name.clone()).collect(),
                        unc_root: t.display_root(),
                        enabled: d.enabled,
                        mounted: true,
                        online: inst.runtime.online.load(Ordering::Relaxed),
                        latency_ms: inst.runtime.latency_ms.load(Ordering::Relaxed),
                        total_bytes: inst.runtime.total_bytes.load(Ordering::Relaxed),
                        free_bytes: inst.runtime.free_bytes.load(Ordering::Relaxed),
                        bytes_read: inst.runtime.bytes_read.load(Ordering::Relaxed),
                        bytes_written: inst.runtime.bytes_written.load(Ordering::Relaxed),
                        last_error: inst.runtime.last_error.read().clone(),
                    }
                } else {
                    let display = if share_names.is_empty() {
                        format!(r"\\{}\(未选共享文件夹)", d.ip)
                    } else if share_names.len() == 1 {
                        build_unc_root(&d.ip, &share_names[0])
                    } else {
                        format!(r"\\{}\[{}]", d.ip, share_names.join(", "))
                    };
                    DriveStatus {
                        id: d.id,
                        name: d.name,
                        drive_letter: d.drive_letter,
                        ip: d.ip,
                        port: d.port,
                        share_name: share_joined,
                        share_names,
                        unc_root: display,
                        enabled: d.enabled,
                        mounted: false,
                        online: false,
                        latency_ms: 0,
                        total_bytes: 0,
                        free_bytes: 0,
                        bytes_read: 0,
                        bytes_written: 0,
                        last_error: None,
                    }
                }
            })
            .collect()
    }

    fn start_health_loop(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        thread::spawn(move || {
            let mut tick = 0u64;
            loop {
                thread::sleep(Duration::from_secs(3));
                let Some(mgr) = weak.upgrade() else { break };
                if mgr.stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                tick += 1;

                let items: Vec<(String, Arc<SharedDriveRuntime>)> = {
                    let mounts = mgr.mounts.lock();
                    mounts
                        .iter()
                        .map(|(id, m)| (id.clone(), m.runtime.clone()))
                        .collect()
                };

                let drives = mgr.config.read().drives.clone();
                for (id, rt) in items {
                    let Some(drive) = drives.iter().find(|d| d.id == id) else {
                        continue;
                    };
                    let was_online = rt.online.load(Ordering::Relaxed);
                    if let Some(ms) = probe_tcp(&drive.ip, drive.port, 600) {
                        rt.latency_ms.store(ms, Ordering::Relaxed);
                        if !was_online {
                            mgr.probe_and_connect(drive, &rt);
                        } else if tick % 5 == 0 {
                            rt.refresh_space();
                        }
                    } else {
                        rt.online.store(false, Ordering::SeqCst);
                        rt.latency_ms.store(0, Ordering::Relaxed);
                        *rt.last_error.write() =
                            Some(format!("目标 {}:{} 暂不可达，等待自动恢复", drive.ip, drive.port));
                    }
                }
            }
        });
    }
}

fn set_windows_autostart(enable: bool) -> Result<(), String> {
    use crate::smb_session::to_wide_null;
    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCreateKeyExW,
        RegDeleteValueW, RegSetValueExW,
    };
    use windows::core::PCWSTR;

    let subkey = to_wide_null(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let val_name = to_wide_null("CoticeDrive");
    unsafe {
        let mut hkey = Default::default();
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
        .ok()
        .map_err(|e| format!("打开启动项注册表失败: {e}"))?;

        if enable {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let cmd = format!("\"{}\" --minimized", exe.display());
            let cmd_w = to_wide_null(&cmd);
            let bytes = std::slice::from_raw_parts(cmd_w.as_ptr() as *const u8, cmd_w.len() * 2);
            RegSetValueExW(hkey, PCWSTR(val_name.as_ptr()), Some(0), REG_SZ, Some(bytes))
                .ok()
                .map_err(|e| format!("写入开机自启失败: {e}"))?;
        } else {
            let _ = RegDeleteValueW(hkey, PCWSTR(val_name.as_ptr()));
        }
    }
    Ok(())
}
