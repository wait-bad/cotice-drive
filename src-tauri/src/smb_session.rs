use serde::Serialize;
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_ASSIGNED, ERROR_INVALID_PASSWORD,
    ERROR_SESSION_CREDENTIAL_CONFLICT, ERROR_SUCCESS, WIN32_ERROR,
};
use windows::Win32::NetworkManagement::NetManagement::NetApiBufferFree;
use windows::Win32::NetworkManagement::WNet::{
    CONNECT_TEMPORARY, NET_CONNECT_FLAGS, NETRESOURCEW, RESOURCETYPE_DISK, WNetAddConnection2W,
    WNetCancelConnection2W,
};
use windows::core::{PCWSTR, PWSTR};

const STYPE_DISKTREE: u32 = 0;
const STYPE_MASK: u32 = 0x0000_00FF;

#[repr(C)]
struct ShareInfo1 {
    shi1_netname: PWSTR,
    shi1_type: u32,
    shi1_remark: PWSTR,
}

#[link(name = "netapi32")]
unsafe extern "system" {
    fn NetShareEnum(
        servername: PCWSTR,
        level: u32,
        bufptr: *mut *mut u8,
        prefmaxlen: u32,
        entriesread: *mut u32,
        totalentries: *mut u32,
        resume_handle: *mut u32,
    ) -> u32;
}

pub fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn probe_tcp(ip: &str, port: u16, timeout_ms: u64) -> Option<u64> {
    let ip = ip.trim();
    if ip.is_empty() {
        return None;
    }
    let addr_str = format!("{ip}:{port}");
    let addr: SocketAddr = addr_str.parse().ok().or_else(|| {
        use std::net::ToSocketAddrs;
        addr_str.to_socket_addrs().ok()?.next()
    })?;
    let start = Instant::now();
    match TcpStream::connect_timeout(&addr, Duration::from_millis(timeout_ms)) {
        Ok(_) => Some(start.elapsed().as_millis().max(1) as u64),
        Err(_) => None,
    }
}

pub fn disconnect_unc(unc_path: &str) {
    let remote = to_wide_null(unc_path);
    unsafe {
        let _ = WNetCancelConnection2W(PCWSTR(remote.as_ptr()), NET_CONNECT_FLAGS(0), true);
    }
}

pub fn connect_unc(unc_root: &str, username: &str, password: &str, ip: &str) -> Result<(), String> {
    let unc_root = unc_root.trim();
    if unc_root.is_empty() {
        return Err("共享路径为空".to_string());
    }

    let remote_w = to_wide_null(unc_root);
    let user_formatted = if username.trim().is_empty() {
        String::new()
    } else if username.contains('\\') || username.contains('@') {
        username.trim().to_string()
    } else {
        format!("{}\\{}", ip.trim(), username.trim())
    };
    let user_w = if user_formatted.is_empty() {
        None
    } else {
        Some(to_wide_null(&user_formatted))
    };
    let pass_w = if password.is_empty() {
        None
    } else {
        Some(to_wide_null(password))
    };

    let nr = NETRESOURCEW {
        dwType: RESOURCETYPE_DISK,
        lpRemoteName: PWSTR(remote_w.as_ptr() as *mut u16),
        ..Default::default()
    };

    let user_ptr = user_w
        .as_ref()
        .map(|v| PCWSTR(v.as_ptr()))
        .unwrap_or(PCWSTR::null());
    let pass_ptr = pass_w
        .as_ref()
        .map(|v| PCWSTR(v.as_ptr()))
        .unwrap_or(PCWSTR::null());

    let mut code = unsafe { WNetAddConnection2W(&nr, pass_ptr, user_ptr, CONNECT_TEMPORARY) };
    if code == ERROR_SESSION_CREDENTIAL_CONFLICT || code == ERROR_ALREADY_ASSIGNED {
        disconnect_unc(unc_root);
        let ipc = format!(r"\\{}\IPC$", ip.trim());
        disconnect_unc(&ipc);
        let host_only = format!(r"\\{}", ip.trim());
        disconnect_unc(&host_only);
        code = unsafe { WNetAddConnection2W(&nr, pass_ptr, user_ptr, CONNECT_TEMPORARY) };
    }

    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format_win32_connect_err(code))
    }
}

fn format_win32_connect_err(code: WIN32_ERROR) -> String {
    if code == ERROR_ACCESS_DENIED || code == ERROR_INVALID_PASSWORD {
        format!("账号或密码验证失败 (Win32 {})", code.0)
    } else if code == ERROR_SESSION_CREDENTIAL_CONFLICT {
        "同一主机存在冲突的 SMB 会话凭据，请检查旧连接 (Win32 1219)".to_string()
    } else {
        format!("SMB 连接失败 (Win32 {})", code.0)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredShare {
    pub name: String,
    pub remark: String,
}

pub fn discover_shares(
    ip: &str,
    username: &str,
    password: &str,
) -> Result<Vec<DiscoveredShare>, String> {
    let ip_clean = ip.trim();
    if ip_clean.is_empty() {
        return Err("请先输入 IP 地址".to_string());
    }
    if probe_tcp(ip_clean, 445, 1200).is_none() {
        return Err(format!(
            "无法连接到 {ip_clean}:445，请检查设备是否开机及 IP 是否正确"
        ));
    }

    if !username.trim().is_empty() {
        let ipc = format!(r"\\{ip_clean}\IPC$");
        let _ = connect_unc(&ipc, username, password, ip_clean);
    }

    let server_w = to_wide_null(&format!(r"\\{ip_clean}"));
    let mut buf: *mut u8 = std::ptr::null_mut();
    let mut entries_read: u32 = 0;
    let mut total_entries: u32 = 0;
    let mut resume_handle: u32 = 0;

    let status = unsafe {
        NetShareEnum(
            PCWSTR(server_w.as_ptr()),
            1,
            &mut buf,
            u32::MAX,
            &mut entries_read,
            &mut total_entries,
            &mut resume_handle,
        )
    };

    if status != 0 {
        return Err(format!(
            "枚举共享列表失败 (Error {status})，请先确认账号密码有权限"
        ));
    }

    let mut shares = Vec::new();
    unsafe {
        if !buf.is_null() {
            let slice = std::slice::from_raw_parts(buf as *const ShareInfo1, entries_read as usize);
            for item in slice {
                let is_disk = (item.shi1_type & STYPE_MASK) == STYPE_DISKTREE;
                if !is_disk {
                    continue;
                }
                let name = pwstr_to_string(item.shi1_netname);
                if name.ends_with('$') {
                    continue;
                }
                let remark = pwstr_to_string(item.shi1_remark);
                shares.push(DiscoveredShare { name, remark });
            }
            let _ = NetApiBufferFree(Some(buf as *const _));
        }
    }

    Ok(shares)
}

unsafe fn pwstr_to_string(ptr: PWSTR) -> String {
    if ptr.is_null() {
        return String::new();
    }
    unsafe { ptr.to_string().unwrap_or_default() }
}

pub fn query_unc_space(unc_root: &str) -> Option<(u64, u64)> {
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut path = unc_root.trim_end_matches('\\').to_string();
    path.push('\\');
    let path_w = to_wide_null(&path);
    let mut free_avail: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_free: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(path_w.as_ptr()),
            Some(&mut free_avail),
            Some(&mut total_bytes),
            Some(&mut total_free),
        )
    };
    if ok.is_ok() && total_bytes > 0 {
        Some((total_bytes, free_avail))
    } else {
        None
    }
}
