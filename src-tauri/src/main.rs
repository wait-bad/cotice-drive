#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod manager;
mod smb_session;
mod vfs;

use config::{AppConfig, DriveConfig};
use manager::{DriveManager, DriveStatus};
use serde::Serialize;
use smb_session::{DiscoveredShare, discover_shares, probe_tcp};
use std::process::Command;
use std::sync::Arc;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Manager, State, WindowEvent};
use winfsp::FspInit;

struct AppState {
    manager: Arc<DriveManager>,
    _fsp_init: Option<FspInit>,
    winfsp_ready: bool,
    winfsp_error: Option<String>,
}

#[derive(Serialize)]
struct FullAppState {
    config: AppConfig,
    statuses: Vec<DriveStatus>,
    winfsp_ready: bool,
    winfsp_error: Option<String>,
}

#[tauri::command]
fn get_app_state(state: State<'_, AppState>) -> FullAppState {
    FullAppState {
        config: state.manager.get_config(),
        statuses: state.manager.get_statuses(),
        winfsp_ready: state.winfsp_ready,
        winfsp_error: state.winfsp_error.clone(),
    }
}

#[tauri::command]
fn get_statuses(state: State<'_, AppState>) -> Vec<DriveStatus> {
    state.manager.get_statuses()
}

#[tauri::command]
fn upsert_drive(state: State<'_, AppState>, drive: DriveConfig) -> Result<FullAppState, String> {
    let config = state.manager.upsert_drive(drive)?;
    Ok(FullAppState {
        config,
        statuses: state.manager.get_statuses(),
        winfsp_ready: state.winfsp_ready,
        winfsp_error: state.winfsp_error.clone(),
    })
}

#[tauri::command]
fn delete_drive(state: State<'_, AppState>, id: String) -> Result<FullAppState, String> {
    let config = state.manager.delete_drive(&id)?;
    Ok(FullAppState {
        config,
        statuses: state.manager.get_statuses(),
        winfsp_ready: state.winfsp_ready,
        winfsp_error: state.winfsp_error.clone(),
    })
}

#[tauri::command]
fn mount_drive(state: State<'_, AppState>, id: String) -> Result<DriveStatus, String> {
    if !state.winfsp_ready {
        return Err(state
            .winfsp_error
            .clone()
            .unwrap_or_else(|| "WinFsp 驱动未就绪".to_string()));
    }
    state.manager.mount_drive(&id)
}

#[tauri::command]
fn unmount_drive(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.manager.unmount_drive(&id)
}

#[tauri::command]
fn reconnect_drive(state: State<'_, AppState>, id: String) -> Result<DriveStatus, String> {
    state.manager.reconnect_drive(&id)
}

#[tauri::command]
fn discover_shares_cmd(
    ip: String,
    username: String,
    password: String,
) -> Result<Vec<DiscoveredShare>, String> {
    discover_shares(&ip, &username, &password)
}

#[tauri::command]
fn test_tcp_probe(ip: String, port: u16) -> Option<u64> {
    probe_tcp(&ip, if port == 0 { 445 } else { port }, 1000)
}

#[tauri::command]
fn save_settings(
    state: State<'_, AppState>,
    auto_start_windows: bool,
    minimize_to_tray: bool,
) -> Result<AppConfig, String> {
    state
        .manager
        .save_settings(auto_start_windows, minimize_to_tray)
}

#[tauri::command]
fn open_drive_in_explorer(drive_letter: String) -> Result<(), String> {
    let letter = config::normalize_drive_letter(&drive_letter);
    let target = format!("{letter}\\");
    Command::new("explorer.exe")
        .arg(&target)
        .spawn()
        .map_err(|e| format!("打开资源管理器失败: {e}"))?;
    Ok(())
}

#[tauri::command]
fn install_winfsp_driver() -> Result<String, String> {
    let out = Command::new("winget")
        .args([
            "install",
            "--id",
            "WinFsp.WinFsp",
            "--exact",
            "--accept-package-agreements",
            "--accept-source-agreements",
        ])
        .output();

    match out {
        Ok(res) if res.status.success() => {
            Ok("WinFsp 驱动安装成功！请重启一次 Cotice Drive 即可挂载虚拟盘。".to_string())
        }
        _ => {
            let _ = Command::new("cmd")
                .args(["/c", "start", "https://winfsp.dev/rel/"])
                .spawn();
            Err("已为你打开 WinFsp 官方下载页，安装后重启 Cotice Drive 即可使用！".to_string())
        }
    }
}

fn main() {
    let (fsp_init, winfsp_ready, winfsp_error) = match winfsp::winfsp_init() {
        Ok(token) => (Some(token), true, None),
        Err(e) => (
            None,
            false,
            Some(format!("WinFsp 驱动加载失败，请确认已安装 WinFsp 2025: {e:?}")),
        ),
    };

    let manager = DriveManager::new();
    if winfsp_ready {
        manager.mount_enabled_on_startup();
    }

    let start_minimized = std::env::args().any(|a| a == "--minimized");

    let app_state = AppState {
        manager: manager.clone(),
        _fsp_init: fsp_init,
        winfsp_ready,
        winfsp_error,
    };

    let mgr_for_exit = manager.clone();

    tauri::Builder::default()
        .manage(app_state)
        .setup(move |app| {
            if start_minimized {
                if let Some(win) = app.get_webview_window("main") {
                    let _ = win.hide();
                }
            }

            let show_item = MenuItem::with_id(app, "show", "显示 Cotice Drive 控制台", true, None::<&str>)?;
            let reconnect_item = MenuItem::with_id(app, "reconnect_all", "刷新并重连所有磁盘", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "退出并卸载虚拟盘", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &reconnect_item, &quit_item])?;

            let mut tray_builder = TrayIconBuilder::new()
                .menu(&menu)
                .tooltip("Cotice Drive · 永不掉线虚拟盘");

            if let Some(icon) = app.default_window_icon() {
                tray_builder = tray_builder.icon(icon.clone());
            }

            let mgr_menu = manager.clone();
            tray_builder
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(win) = app.get_webview_window("main") {
                            let _ = win.show();
                            let _ = win.unminimize();
                            let _ = win.set_focus();
                        }
                    }
                    "reconnect_all" => {
                        let statuses = mgr_menu.get_statuses();
                        for s in statuses {
                            if s.mounted || s.enabled {
                                let _ = mgr_menu.reconnect_drive(&s.id);
                            }
                        }
                    }
                    "quit" => {
                        mgr_menu.unmount_all();
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(win) = app.get_webview_window("main") {
                            let _ = win.show();
                            let _ = win.unminimize();
                            let _ = win.set_focus();
                        }
                    }
                })
                .build(app)?;

            Ok(())
        })
        .on_window_event(move |window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let state = window.state::<AppState>();
                let minimize = state.manager.get_config().settings.minimize_to_tray;
                if minimize {
                    api.prevent_close();
                    let _ = window.hide();
                } else {
                    mgr_for_exit.unmount_all();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_app_state,
            get_statuses,
            upsert_drive,
            delete_drive,
            mount_drive,
            unmount_drive,
            reconnect_drive,
            discover_shares_cmd,
            test_tcp_probe,
            save_settings,
            open_drive_in_explorer,
            install_winfsp_driver,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Cotice Drive");
}
