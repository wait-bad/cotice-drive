use crate::smb_session::{probe_tcp, query_unc_space, to_wide_null};
use parking_lot::{Mutex, RwLock};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use widestring::U16CStr;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_BAD_NETPATH, ERROR_BAD_NET_NAME, ERROR_CANNOT_MAKE,
    ERROR_CONNECTION_ABORTED, ERROR_DEVICE_NOT_CONNECTED, ERROR_FILE_NOT_FOUND,
    ERROR_HOST_UNREACHABLE, ERROR_INVALID_HANDLE, ERROR_INVALID_NAME, ERROR_NETNAME_DELETED,
    ERROR_NETWORK_UNREACHABLE, ERROR_NOT_READY, ERROR_PATH_NOT_FOUND, ERROR_SEM_TIMEOUT,
    FILETIME, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateFileW, FILE_ALLOCATION_INFO,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY, FILE_BASIC_INFO,
    FILE_DISPOSITION_INFO, FILE_END_OF_FILE_INFO, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_POSIX_SEMANTICS,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FindClose, FindFirstFileW,
    FindNextFileW, FileAllocationInfo, FileBasicInfo, FileDispositionInfo, FileEndOfFileInfo,
    FlushFileBuffers, GetFileAttributesW, GetFileInformationByHandle, GetFileSizeEx,
    INVALID_FILE_ATTRIBUTES, MOVEFILE_REPLACE_EXISTING, MOVE_FILE_FLAGS, MoveFileExW,
    OPEN_EXISTING, ReadFile, SetFileInformationByHandle, WIN32_FIND_DATAW, WriteFile,
};
use windows::Win32::System::IO::OVERLAPPED;
use windows::core::PCWSTR;
use winfsp::constants::FspCleanupFlags;
use winfsp::filesystem::{
    DirBuffer, DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, OpenFileInfo,
    VolumeInfo, WideNameInfo,
};
use winfsp::{FspError, Result};

const ALLOCATION_UNIT: u64 = 4096;
const FILE_DIRECTORY_FILE_OPT: u32 = 0x0000_0001;
const FILE_DELETE_ON_CLOSE_OPT: u32 = 0x0000_1000;
const OFFLINE_NOTICE_NAME: &str = "CoticeDrive_离线重连中.txt";
const OFFLINE_NOTICE_PATH: &str = "\\CoticeDrive_离线重连中.txt";

#[derive(Debug, Clone)]
pub struct ShareBinding {
    pub name: String,
    pub unc_root: String,
}

#[derive(Debug, Clone)]
pub struct BackendTarget {
    pub label: String,
    pub ip: String,
    pub port: u16,
    pub shares: Vec<ShareBinding>,
}

impl BackendTarget {
    pub fn is_multi(&self) -> bool {
        self.shares.len() > 1
    }

    pub fn display_root(&self) -> String {
        if self.shares.is_empty() {
            format!(r"\\{}\(未配置共享)", self.ip)
        } else if self.shares.len() == 1 {
            self.shares[0].unc_root.clone()
        } else {
            let names: Vec<&str> = self.shares.iter().map(|s| s.name.as_str()).collect();
            format!(r"\\{}\[{}]", self.ip, names.join(", "))
        }
    }
}

pub struct SharedDriveRuntime {
    pub target: RwLock<BackendTarget>,
    pub online: AtomicBool,
    pub total_bytes: AtomicU64,
    pub free_bytes: AtomicU64,
    pub bytes_read: AtomicU64,
    pub bytes_written: AtomicU64,
    pub last_error: RwLock<Option<String>>,
    pub latency_ms: AtomicU64,
}

impl SharedDriveRuntime {
    pub fn new(target: BackendTarget) -> Arc<Self> {
        Arc::new(Self {
            target: RwLock::new(target),
            online: AtomicBool::new(false),
            total_bytes: AtomicU64::new(500 * 1024 * 1024 * 1024),
            free_bytes: AtomicU64::new(250 * 1024 * 1024 * 1024),
            bytes_read: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
            last_error: RwLock::new(None),
            latency_ms: AtomicU64::new(0),
        })
    }

    pub fn refresh_space(&self) {
        let shares = self.target.read().shares.clone();
        if let Some(first) = shares.first() {
            if let Some((total, free)) = query_unc_space(&first.unc_root) {
                self.total_bytes.store(total, Ordering::Relaxed);
                self.free_bytes.store(free, Ordering::Relaxed);
            }
        }
    }

    pub fn offline_notice_bytes(&self) -> Vec<u8> {
        let t = self.target.read().clone();
        let err = self
            .last_error
            .read()
            .clone()
            .unwrap_or_else(|| "目标设备当前不可达".to_string());
        let text = format!(
            "=== Cotice Drive 断线保护模式 ===\r\n\
             磁盘名称: {}\r\n\
             目标地址: {}:{}\r\n\
             共享路径: {}\r\n\
             当前状态: 离线自动重连中（盘符保持固定不丢失）\r\n\
             原因说明: {}\r\n\r\n\
             提示: 只要服务器/NAS 恢复开机或网络连通，Cotice Drive 会在几秒内自动恢复文件访问，无需重启资源管理器！\r\n",
            t.label,
            t.ip,
            t.port,
            t.display_root(),
            err
        );
        text.into_bytes()
    }
}

pub enum HandleInner {
    Win32(usize),
    VirtualRoot,
    VirtualNotice(Vec<u8>),
    MultiRoot(Vec<ShareBinding>),
}

pub struct CoticeFileContext {
    pub inner: Mutex<HandleInner>,
    pub dir_buffer: DirBuffer,
}

impl CoticeFileContext {
    fn from_handle(h: HANDLE) -> Self {
        Self {
            inner: Mutex::new(HandleInner::Win32(h.0 as usize)),
            dir_buffer: DirBuffer::new(),
        }
    }

    fn virtual_root() -> Self {
        Self {
            inner: Mutex::new(HandleInner::VirtualRoot),
            dir_buffer: DirBuffer::new(),
        }
    }

    fn virtual_notice(data: Vec<u8>) -> Self {
        Self {
            inner: Mutex::new(HandleInner::VirtualNotice(data)),
            dir_buffer: DirBuffer::new(),
        }
    }

    fn multi_root(shares: Vec<ShareBinding>) -> Self {
        Self {
            inner: Mutex::new(HandleInner::MultiRoot(shares)),
            dir_buffer: DirBuffer::new(),
        }
    }

    fn raw_handle(&self) -> Result<HANDLE> {
        let guard = self.inner.lock();
        match &*guard {
            HandleInner::Win32(raw) => {
                let h = HANDLE(*raw as *mut c_void);
                if h.is_invalid() {
                    Err(FspError::WIN32(ERROR_INVALID_HANDLE.0))
                } else {
                    Ok(h)
                }
            }
            _ => Err(FspError::WIN32(ERROR_INVALID_HANDLE.0)),
        }
    }
}

enum ResolvedPath {
    MultiRoot(Vec<ShareBinding>),
    Remote(String),
    NotFound,
}

pub struct CoticeFs {
    pub runtime: Arc<SharedDriveRuntime>,
}

impl CoticeFs {
    pub fn new(runtime: Arc<SharedDriveRuntime>) -> Self {
        Self { runtime }
    }

    fn resolve_path(&self, file_name: &U16CStr) -> ResolvedPath {
        let rel = file_name.to_string_lossy();
        let target = self.runtime.target.read();
        if target.shares.is_empty() {
            return ResolvedPath::NotFound;
        }
        if !target.is_multi() {
            let unc = &target.shares[0].unc_root;
            let full = if rel.is_empty() || rel == "\\" {
                unc.clone()
            } else if rel.starts_with('\\') {
                format!("{unc}{rel}")
            } else {
                format!(r"{unc}\{rel}")
            };
            return ResolvedPath::Remote(full);
        }

        let trimmed = rel.trim_start_matches('\\');
        if trimmed.is_empty() {
            return ResolvedPath::MultiRoot(target.shares.clone());
        }

        let (head, rest) = match trimmed.split_once('\\') {
            Some((h, r)) => (h, Some(r)),
            None => (trimmed, None),
        };

        if let Some(binding) = target
            .shares
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(head))
        {
            let full = match rest {
                Some(r) if !r.is_empty() => format!(r"{}\{r}", binding.unc_root),
                _ => binding.unc_root.clone(),
            };
            ResolvedPath::Remote(full)
        } else {
            ResolvedPath::NotFound
        }
    }

    fn resolve_create_path(&self, file_name: &U16CStr) -> Result<String> {
        match self.resolve_path(file_name) {
            ResolvedPath::Remote(path) => Ok(path),
            ResolvedPath::NotFound
                if file_name.to_string_lossy().trim_matches('\\').contains('\\') =>
            {
                Err(ERROR_PATH_NOT_FOUND.into())
            }
            // The aggregate root is a list of shares, not a backing directory.
            // ACCESS_DENIED makes Explorer ask for elevation, which cannot help here.
            ResolvedPath::MultiRoot(_) | ResolvedPath::NotFound => Err(ERROR_CANNOT_MAKE.into()),
        }
    }

    fn map_win32_err(&self, code: u32) -> FspError {
        let is_net_err = matches!(
            code,
            x if x == ERROR_BAD_NETPATH.0
                || x == ERROR_NETNAME_DELETED.0
                || x == ERROR_NETWORK_UNREACHABLE.0
                || x == ERROR_HOST_UNREACHABLE.0
                || x == ERROR_SEM_TIMEOUT.0
                || x == ERROR_CONNECTION_ABORTED.0
                || x == ERROR_BAD_NET_NAME.0
                || x == ERROR_NOT_READY.0
        );
        if is_net_err {
            let t = self.runtime.target.read().clone();
            if probe_tcp(&t.ip, t.port, 350).is_none() {
                self.runtime.online.store(false, Ordering::SeqCst);
                *self.runtime.last_error.write() =
                    Some(format!("网络中断或设备离线 (Win32 {code})"));
            }
        }
        FspError::WIN32(code)
    }

    fn last_win32_err(&self) -> FspError {
        let code = unsafe { GetLastError().0 };
        self.map_win32_err(code)
    }

    fn fill_file_info_from_handle(&self, handle: HANDLE, out: &mut FileInfo) -> Result<()> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe {
            GetFileInformationByHandle(handle, &mut info).map_err(|_| self.last_win32_err())?;
        }
        out.file_attributes = info.dwFileAttributes;
        out.reparse_tag = 0;
        out.file_size = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
        out.allocation_size =
            (out.file_size + ALLOCATION_UNIT - 1) / ALLOCATION_UNIT * ALLOCATION_UNIT;
        out.creation_time = filetime_to_u64(info.ftCreationTime);
        out.last_access_time = filetime_to_u64(info.ftLastAccessTime);
        out.last_write_time = filetime_to_u64(info.ftLastWriteTime);
        out.change_time = out.last_write_time;
        out.index_number = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
        out.hard_links = 0;
        out.ea_size = 0;
        Ok(())
    }
}

#[inline]
fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn fill_virtual_root_info(out: &mut FileInfo, index: u64) {
    out.file_attributes = FILE_ATTRIBUTE_DIRECTORY.0;
    out.reparse_tag = 0;
    out.file_size = 0;
    out.allocation_size = 0;
    out.creation_time = 133_800_000_000_000_000;
    out.last_access_time = out.creation_time;
    out.last_write_time = out.creation_time;
    out.change_time = out.creation_time;
    out.index_number = index;
    out.hard_links = 0;
    out.ea_size = 0;
}

fn fill_virtual_notice_info(len: u64, out: &mut FileInfo) {
    out.file_attributes = FILE_ATTRIBUTE_READONLY.0;
    out.reparse_tag = 0;
    out.file_size = len;
    out.allocation_size = (len + ALLOCATION_UNIT - 1) / ALLOCATION_UNIT * ALLOCATION_UNIT;
    out.creation_time = 133_800_000_000_000_000;
    out.last_access_time = out.creation_time;
    out.last_write_time = out.creation_time;
    out.change_time = out.creation_time;
    out.index_number = 2;
    out.hard_links = 0;
    out.ea_size = 0;
}

impl FileSystemContext for CoticeFs {
    type FileContext = CoticeFileContext;

    fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> Result<()> {
        let online = self.runtime.online.load(Ordering::Relaxed);
        let label = self.runtime.target.read().label.clone();
        out_volume_info.total_size = self.runtime.total_bytes.load(Ordering::Relaxed);
        out_volume_info.free_size = self.runtime.free_bytes.load(Ordering::Relaxed);
        let display_label = if online {
            label
        } else {
            format!("{label} (离线)")
        };
        out_volume_info.set_volume_label(&display_label);
        Ok(())
    }

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _security_descriptor: Option<&mut [c_void]>,
        _reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> Result<FileSecurity> {
        let rel = file_name.to_string_lossy();
        if !self.runtime.online.load(Ordering::Relaxed) {
            if rel.is_empty() || rel == "\\" {
                return Ok(FileSecurity {
                    reparse: false,
                    sz_security_descriptor: 0,
                    attributes: FILE_ATTRIBUTE_DIRECTORY.0,
                });
            }
            if rel.eq_ignore_ascii_case(OFFLINE_NOTICE_PATH) {
                return Ok(FileSecurity {
                    reparse: false,
                    sz_security_descriptor: 0,
                    attributes: FILE_ATTRIBUTE_READONLY.0,
                });
            }
            return Err(FspError::WIN32(ERROR_FILE_NOT_FOUND.0));
        }

        let full = match self.resolve_path(file_name) {
            ResolvedPath::MultiRoot(_) => {
                return Ok(FileSecurity {
                    reparse: false,
                    sz_security_descriptor: 0,
                    attributes: FILE_ATTRIBUTE_DIRECTORY.0,
                });
            }
            ResolvedPath::NotFound => return Err(FspError::WIN32(ERROR_FILE_NOT_FOUND.0)),
            ResolvedPath::Remote(p) => p,
        };

        let full_w = to_wide_null(&full);
        let attrs = unsafe { GetFileAttributesW(PCWSTR(full_w.as_ptr())) };
        if attrs == INVALID_FILE_ATTRIBUTES {
            return Err(self.last_win32_err());
        }
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: 0,
            attributes: attrs,
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        granted_access: u32,
        file_info: &mut OpenFileInfo,
    ) -> Result<Self::FileContext> {
        let rel = file_name.to_string_lossy();
        if !self.runtime.online.load(Ordering::Relaxed) {
            if rel.is_empty() || rel == "\\" {
                fill_virtual_root_info(file_info.as_mut(), 1);
                return Ok(CoticeFileContext::virtual_root());
            }
            if rel.eq_ignore_ascii_case(OFFLINE_NOTICE_PATH) {
                let data = self.runtime.offline_notice_bytes();
                fill_virtual_notice_info(data.len() as u64, file_info.as_mut());
                return Ok(CoticeFileContext::virtual_notice(data));
            }
            return Err(FspError::WIN32(ERROR_DEVICE_NOT_CONNECTED.0));
        }

        let full = match self.resolve_path(file_name) {
            ResolvedPath::MultiRoot(shares) => {
                fill_virtual_root_info(file_info.as_mut(), 1);
                return Ok(CoticeFileContext::multi_root(shares));
            }
            ResolvedPath::NotFound => return Err(FspError::WIN32(ERROR_FILE_NOT_FOUND.0)),
            ResolvedPath::Remote(p) => p,
        };

        let full_w = to_wide_null(&full);
        let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
        if (create_options & FILE_DELETE_ON_CLOSE_OPT) != 0 {
            flags |= FILE_FLAG_DELETE_ON_CLOSE;
        }
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
        let handle = unsafe {
            CreateFileW(
                PCWSTR(full_w.as_ptr()),
                granted_access,
                share,
                None,
                OPEN_EXISTING,
                flags,
                None,
            )
            .map_err(|_| self.last_win32_err())?
        };
        if let Err(e) = self.fill_file_info_from_handle(handle, file_info.as_mut()) {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(e);
        }
        Ok(CoticeFileContext::from_handle(handle))
    }

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        granted_access: u32,
        file_attributes: u32,
        _security_descriptor: Option<&[c_void]>,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        _extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> Result<Self::FileContext> {
        if !self.runtime.online.load(Ordering::Relaxed) {
            return Err(FspError::WIN32(ERROR_DEVICE_NOT_CONNECTED.0));
        }

        let full = self.resolve_create_path(file_name)?;
        let full_w = to_wide_null(&full);
        let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
        if (create_options & FILE_DELETE_ON_CLOSE_OPT) != 0 {
            flags |= FILE_FLAG_DELETE_ON_CLOSE;
        }
        let mut attrs = FILE_FLAGS_AND_ATTRIBUTES(file_attributes);
        if (create_options & FILE_DIRECTORY_FILE_OPT) != 0 {
            flags |= FILE_FLAG_POSIX_SEMANTICS;
            attrs |= FILE_ATTRIBUTE_DIRECTORY;
        } else {
            attrs = FILE_FLAGS_AND_ATTRIBUTES(attrs.0 & !FILE_ATTRIBUTE_DIRECTORY.0);
        }
        if attrs.0 == 0 {
            attrs = FILE_ATTRIBUTE_NORMAL;
        }

        let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
        let handle = unsafe {
            CreateFileW(
                PCWSTR(full_w.as_ptr()),
                granted_access,
                share,
                None,
                CREATE_NEW,
                flags | attrs,
                None,
            )
            .map_err(|_| self.last_win32_err())?
        };
        if let Err(e) = self.fill_file_info_from_handle(handle, file_info.as_mut()) {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(e);
        }
        Ok(CoticeFileContext::from_handle(handle))
    }

    fn overwrite(
        &self,
        context: &Self::FileContext,
        file_attributes: u32,
        replace_file_attributes: bool,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> Result<()> {
        let handle = context.raw_handle()?;
        if replace_file_attributes {
            let mut basic = FILE_BASIC_INFO::default();
            basic.FileAttributes = if file_attributes == 0 {
                FILE_ATTRIBUTE_NORMAL.0
            } else {
                file_attributes
            };
            unsafe {
                SetFileInformationByHandle(
                    handle,
                    FileBasicInfo,
                    (&basic as *const FILE_BASIC_INFO).cast(),
                    std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                )
                .map_err(|_| self.last_win32_err())?;
            }
        } else if file_attributes != 0 {
            let mut cur = BY_HANDLE_FILE_INFORMATION::default();
            unsafe {
                GetFileInformationByHandle(handle, &mut cur).map_err(|_| self.last_win32_err())?;
            }
            let merged = cur.dwFileAttributes | file_attributes;
            if merged != cur.dwFileAttributes {
                let mut basic = FILE_BASIC_INFO::default();
                basic.FileAttributes = merged;
                unsafe {
                    SetFileInformationByHandle(
                        handle,
                        FileBasicInfo,
                        (&basic as *const FILE_BASIC_INFO).cast(),
                        std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                    )
                    .map_err(|_| self.last_win32_err())?;
                }
            }
        }

        let alloc = FILE_ALLOCATION_INFO { AllocationSize: 0 };
        unsafe {
            SetFileInformationByHandle(
                handle,
                FileAllocationInfo,
                (&alloc as *const FILE_ALLOCATION_INFO).cast(),
                std::mem::size_of::<FILE_ALLOCATION_INFO>() as u32,
            )
            .map_err(|_| self.last_win32_err())?;
        }

        self.fill_file_info_from_handle(handle, file_info)
    }

    fn cleanup(&self, context: &Self::FileContext, _file_name: Option<&U16CStr>, flags: u32) {
        if FspCleanupFlags::FspCleanupDelete.is_flagged(flags) {
            let mut guard = context.inner.lock();
            if let HandleInner::Win32(raw) = *guard {
                let h = HANDLE(raw as *mut c_void);
                if !h.is_invalid() {
                    unsafe {
                        let _ = CloseHandle(h);
                    }
                }
                *guard = HandleInner::Win32(INVALID_HANDLE_VALUE.0 as usize);
            }
        }
    }

    fn close(&self, context: Self::FileContext) {
        let mut guard = context.inner.lock();
        if let HandleInner::Win32(raw) = *guard {
            let h = HANDLE(raw as *mut c_void);
            if !h.is_invalid() {
                unsafe {
                    let _ = CloseHandle(h);
                }
            }
            *guard = HandleInner::Win32(INVALID_HANDLE_VALUE.0 as usize);
        }
    }

    fn read(&self, context: &Self::FileContext, buffer: &mut [u8], offset: u64) -> Result<u32> {
        let handle = {
            let guard = context.inner.lock();
            match &*guard {
                HandleInner::Win32(raw) => {
                    let h = HANDLE(*raw as *mut c_void);
                    if h.is_invalid() {
                        return Err(FspError::WIN32(ERROR_INVALID_HANDLE.0));
                    }
                    h
                }
                HandleInner::VirtualNotice(data) => {
                    let off = offset as usize;
                    if off >= data.len() {
                        return Ok(0);
                    }
                    let count = (data.len() - off).min(buffer.len());
                    buffer[..count].copy_from_slice(&data[off..off + count]);
                    return Ok(count as u32);
                }
                HandleInner::VirtualRoot | HandleInner::MultiRoot(_) => {
                    return Err(FspError::WIN32(ERROR_INVALID_HANDLE.0));
                }
            }
        };

        let mut overlapped = OVERLAPPED::default();
        overlapped.Anonymous.Anonymous.Offset = offset as u32;
        overlapped.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;

        let mut read_len = 0u32;
        unsafe {
            ReadFile(handle, Some(buffer), Some(&mut read_len), Some(&mut overlapped))
                .map_err(|_| self.last_win32_err())?;
        }
        self.runtime
            .bytes_read
            .fetch_add(read_len as u64, Ordering::Relaxed);
        Ok(read_len)
    }

    fn write(
        &self,
        context: &Self::FileContext,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> Result<u32> {
        let handle = context.raw_handle()?;
        let mut actual_offset = offset;
        let mut actual_slice = buffer;

        if write_to_eof || constrained_io {
            let mut file_size: i64 = 0;
            unsafe {
                GetFileSizeEx(handle, &mut file_size).map_err(|_| self.last_win32_err())?;
            }
            let sz = file_size.max(0) as u64;
            if write_to_eof {
                actual_offset = sz;
            } else if constrained_io {
                if offset >= sz {
                    return Ok(0);
                }
                let max_len = (sz - offset) as usize;
                if actual_slice.len() > max_len {
                    actual_slice = &actual_slice[..max_len];
                }
            }
        }

        let mut overlapped = OVERLAPPED::default();
        overlapped.Anonymous.Anonymous.Offset = actual_offset as u32;
        overlapped.Anonymous.Anonymous.OffsetHigh = (actual_offset >> 32) as u32;

        let mut written = 0u32;
        unsafe {
            WriteFile(
                handle,
                Some(actual_slice),
                Some(&mut written),
                Some(&mut overlapped),
            )
            .map_err(|_| self.last_win32_err())?;
        }
        self.runtime
            .bytes_written
            .fetch_add(written as u64, Ordering::Relaxed);
        self.fill_file_info_from_handle(handle, file_info)?;
        Ok(written)
    }

    fn flush(&self, context: Option<&Self::FileContext>, file_info: &mut FileInfo) -> Result<()> {
        let Some(ctx) = context else {
            return Ok(());
        };
        let handle = {
            let guard = ctx.inner.lock();
            match &*guard {
                HandleInner::Win32(raw) => {
                    let h = HANDLE(*raw as *mut c_void);
                    if h.is_invalid() {
                        return Ok(());
                    }
                    h
                }
                _ => return Ok(()),
            }
        };
        unsafe {
            FlushFileBuffers(handle).map_err(|_| self.last_win32_err())?;
        }
        self.fill_file_info_from_handle(handle, file_info)
    }

    fn get_file_info(&self, context: &Self::FileContext, file_info: &mut FileInfo) -> Result<()> {
        let guard = context.inner.lock();
        match &*guard {
            HandleInner::Win32(raw) => {
                let h = HANDLE(*raw as *mut c_void);
                if h.is_invalid() {
                    return Err(FspError::WIN32(ERROR_INVALID_HANDLE.0));
                }
                drop(guard);
                self.fill_file_info_from_handle(h, file_info)
            }
            HandleInner::VirtualRoot | HandleInner::MultiRoot(_) => {
                fill_virtual_root_info(file_info, 1);
                Ok(())
            }
            HandleInner::VirtualNotice(data) => {
                fill_virtual_notice_info(data.len() as u64, file_info);
                Ok(())
            }
        }
    }

    fn set_basic_info(
        &self,
        context: &Self::FileContext,
        file_attributes: u32,
        creation_time: u64,
        last_access_time: u64,
        last_write_time: u64,
        _last_change_time: u64,
        file_info: &mut FileInfo,
    ) -> Result<()> {
        let handle = context.raw_handle()?;
        let attrs = if file_attributes == INVALID_FILE_ATTRIBUTES {
            0
        } else if file_attributes == 0 {
            FILE_ATTRIBUTE_NORMAL.0
        } else {
            file_attributes
        };
        let basic = FILE_BASIC_INFO {
            CreationTime: creation_time as i64,
            LastAccessTime: last_access_time as i64,
            LastWriteTime: last_write_time as i64,
            ChangeTime: 0,
            FileAttributes: attrs,
        };
        unsafe {
            SetFileInformationByHandle(
                handle,
                FileBasicInfo,
                (&basic as *const FILE_BASIC_INFO).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
            .map_err(|_| self.last_win32_err())?;
        }
        self.fill_file_info_from_handle(handle, file_info)
    }

    fn set_file_size(
        &self,
        context: &Self::FileContext,
        new_size: u64,
        set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> Result<()> {
        let handle = context.raw_handle()?;
        if set_allocation_size {
            let alloc = FILE_ALLOCATION_INFO {
                AllocationSize: new_size as i64,
            };
            unsafe {
                SetFileInformationByHandle(
                    handle,
                    FileAllocationInfo,
                    (&alloc as *const FILE_ALLOCATION_INFO).cast(),
                    std::mem::size_of::<FILE_ALLOCATION_INFO>() as u32,
                )
                .map_err(|_| self.last_win32_err())?;
            }
        } else {
            let eof = FILE_END_OF_FILE_INFO {
                EndOfFile: new_size as i64,
            };
            unsafe {
                SetFileInformationByHandle(
                    handle,
                    FileEndOfFileInfo,
                    (&eof as *const FILE_END_OF_FILE_INFO).cast(),
                    std::mem::size_of::<FILE_END_OF_FILE_INFO>() as u32,
                )
                .map_err(|_| self.last_win32_err())?;
            }
        }
        self.fill_file_info_from_handle(handle, file_info)
    }

    fn rename(
        &self,
        _context: &Self::FileContext,
        file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> Result<()> {
        if !self.runtime.online.load(Ordering::Relaxed) {
            return Err(FspError::WIN32(ERROR_DEVICE_NOT_CONNECTED.0));
        }

        // Prevent renaming a top-level virtual share mount folder itself in multi-share mode.
        if self.runtime.target.read().is_multi() {
            let old_trimmed = file_name.to_string_lossy();
            let old_parts = old_trimmed.trim_matches('\\');
            if !old_parts.contains('\\') {
                return Err(FspError::WIN32(ERROR_ACCESS_DENIED.0));
            }
        }

        let old_p = match self.resolve_path(file_name) {
            ResolvedPath::Remote(p) => p,
            _ => return Err(FspError::WIN32(ERROR_FILE_NOT_FOUND.0)),
        };
        let new_p = match self.resolve_path(new_file_name) {
            ResolvedPath::Remote(p) => p,
            ResolvedPath::MultiRoot(_) | ResolvedPath::NotFound => {
                return Err(FspError::WIN32(ERROR_INVALID_NAME.0));
            }
        };

        let old_full = to_wide_null(&old_p);
        let new_full = to_wide_null(&new_p);
        let flags = if replace_if_exists {
            MOVEFILE_REPLACE_EXISTING
        } else {
            MOVE_FILE_FLAGS(0)
        };
        unsafe {
            MoveFileExW(PCWSTR(old_full.as_ptr()), PCWSTR(new_full.as_ptr()), flags)
                .map_err(|_| self.last_win32_err())?;
        }
        Ok(())
    }

    fn set_delete(
        &self,
        context: &Self::FileContext,
        file_name: &U16CStr,
        delete_file: bool,
    ) -> Result<()> {
        if self.runtime.target.read().is_multi() {
            let rel = file_name.to_string_lossy();
            if !rel.trim_matches('\\').contains('\\') {
                return Err(FspError::WIN32(ERROR_ACCESS_DENIED.0));
            }
        }

        let handle = context.raw_handle()?;
        let disp = FILE_DISPOSITION_INFO {
            DeleteFile: delete_file,
        };
        unsafe {
            SetFileInformationByHandle(
                handle,
                FileDispositionInfo,
                (&disp as *const FILE_DISPOSITION_INFO).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
            .map_err(|_| self.last_win32_err())?;
        }
        Ok(())
    }

    fn read_directory(
        &self,
        context: &Self::FileContext,
        pattern: Option<&U16CStr>,
        marker: DirMarker,
        buffer: &mut [u8],
    ) -> Result<u32> {
        let virtual_mode = {
            let guard = context.inner.lock();
            match &*guard {
                HandleInner::VirtualRoot => Some(None),
                HandleInner::MultiRoot(shares) => Some(Some(shares.clone())),
                _ => None,
            }
        };

        if let Some(maybe_shares) = virtual_mode {
            if let Ok(lock) = context.dir_buffer.acquire(marker.is_none(), None) {
                let mut d_dot = DirInfo::<255>::new();
                let _ = d_dot.set_name(".");
                fill_virtual_root_info(d_dot.file_info_mut(), 1);
                let _ = lock.write(&mut d_dot);

                let mut d_parent = DirInfo::<255>::new();
                let _ = d_parent.set_name("..");
                fill_virtual_root_info(d_parent.file_info_mut(), 1);
                let _ = lock.write(&mut d_parent);

                if let Some(shares) = maybe_shares {
                    for (idx, sh) in shares.iter().enumerate() {
                        let mut d_share = DirInfo::<255>::new();
                        if d_share.set_name(&sh.name).is_ok() {
                            fill_virtual_root_info(d_share.file_info_mut(), 100 + idx as u64);
                            let _ = lock.write(&mut d_share);
                        }
                    }
                } else {
                    let data_len = self.runtime.offline_notice_bytes().len() as u64;
                    let mut d_notice = DirInfo::<255>::new();
                    let _ = d_notice.set_name(OFFLINE_NOTICE_NAME);
                    fill_virtual_notice_info(data_len, d_notice.file_info_mut());
                    let _ = lock.write(&mut d_notice);
                }
            }
            return Ok(context.dir_buffer.read(marker, buffer));
        }

        let handle = context.raw_handle()?;
        if let Ok(lock) = context.dir_buffer.acquire(marker.is_none(), None) {
            let mut dir_path = get_handle_final_path(handle).map_err(|c| self.map_win32_err(c))?;
            if !dir_path.ends_with('\\') {
                dir_path.push('\\');
            }
            let pat = pattern
                .map(|p| p.to_string_lossy())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "*".to_string());
            dir_path.push_str(&pat);
            let search_w = to_wide_null(&dir_path);

            let mut find_data = WIN32_FIND_DATAW::default();
            if let Ok(find_handle) =
                unsafe { FindFirstFileW(PCWSTR(search_w.as_ptr()), &mut find_data) }
            {
                loop {
                    let name_len = find_data
                        .cFileName
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(find_data.cFileName.len());
                    if name_len > 0 && name_len <= 255 {
                        let mut dir_info = DirInfo::<255>::new();
                        if dir_info.set_name_raw(&find_data.cFileName[..name_len]).is_ok() {
                            let fi = dir_info.file_info_mut();
                            fi.file_attributes = find_data.dwFileAttributes;
                            fi.reparse_tag = 0;
                            fi.file_size = ((find_data.nFileSizeHigh as u64) << 32)
                                | (find_data.nFileSizeLow as u64);
                            fi.allocation_size = (fi.file_size + ALLOCATION_UNIT - 1)
                                / ALLOCATION_UNIT
                                * ALLOCATION_UNIT;
                            fi.creation_time = filetime_to_u64(find_data.ftCreationTime);
                            fi.last_access_time = filetime_to_u64(find_data.ftLastAccessTime);
                            fi.last_write_time = filetime_to_u64(find_data.ftLastWriteTime);
                            fi.change_time = fi.last_write_time;
                            fi.index_number = 0;
                            fi.hard_links = 0;
                            if lock.write(&mut dir_info).is_err() {
                                break;
                            }
                        }
                    }
                    if unsafe { FindNextFileW(find_handle, &mut find_data) }.is_err() {
                        break;
                    }
                }
                unsafe {
                    let _ = FindClose(find_handle);
                }
            }
        }

        Ok(context.dir_buffer.read(marker, buffer))
    }
}

fn get_handle_final_path(handle: HANDLE) -> std::result::Result<String, u32> {
    use windows::Win32::Storage::FileSystem::{FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW};
    let mut buf = vec![0u16; 1024];
    let len = unsafe { GetFinalPathNameByHandleW(handle, &mut buf, FILE_NAME_NORMALIZED) };
    if len == 0 {
        return Err(unsafe { GetLastError().0 });
    }
    if len as usize >= buf.len() {
        buf.resize((len + 1) as usize, 0);
        let len2 = unsafe { GetFinalPathNameByHandleW(handle, &mut buf, FILE_NAME_NORMALIZED) };
        if len2 == 0 {
            return Err(unsafe { GetLastError().0 });
        }
        return Ok(String::from_utf16_lossy(&buf[..len2 as usize]));
    }
    Ok(String::from_utf16_lossy(&buf[..len as usize]))
}
#[cfg(test)]
mod tests {
    use super::*;
    use widestring::U16CString;

    #[test]
    fn test_single_share_passthrough_and_multi_share_routing() {
        let single_rt = SharedDriveRuntime::new(BackendTarget {
            label: "Server".into(),
            ip: "192.168.1.20".into(),
            port: 445,
            shares: vec![ShareBinding {
                name: "Share".into(),
                unc_root: r"\\192.168.1.20\Share".into(),
            }],
        });
        let single_fs = CoticeFs::new(single_rt);
        let p_root = U16CString::from_str("\\").unwrap();
        assert!(matches!(
            single_fs.resolve_path(&p_root),
            ResolvedPath::Remote(ref s) if s == r"\\192.168.1.20\Share"
        ));
        let new_file = U16CString::from_str(r"\new.txt").unwrap();
        assert_eq!(
            single_fs.resolve_create_path(&new_file).unwrap(),
            r"\\192.168.1.20\Share\new.txt"
        );
        let p_sub = U16CString::from_str(r"\docs\a.txt").unwrap();
        assert!(matches!(
            single_fs.resolve_path(&p_sub),
            ResolvedPath::Remote(ref s) if s == r"\\192.168.1.20\Share\docs\a.txt"
        ));

        let multi_rt = SharedDriveRuntime::new(BackendTarget {
            label: "NAS".into(),
            ip: "192.168.1.100".into(),
            port: 445,
            shares: vec![
                ShareBinding {
                    name: "Movies".into(),
                    unc_root: r"\\192.168.1.100\Movies".into(),
                },
                ShareBinding {
                    name: "Docs".into(),
                    unc_root: r"\\192.168.1.100\Docs".into(),
                },
            ],
        });
        let multi_fs = CoticeFs::new(multi_rt);
        assert!(matches!(
            multi_fs.resolve_path(&p_root),
            ResolvedPath::MultiRoot(ref list) if list.len() == 2
        ));
        let p_share_dir = U16CString::from_str(r"\movies").unwrap();
        assert!(matches!(
            multi_fs.resolve_path(&p_share_dir),
            ResolvedPath::Remote(ref s) if s == r"\\192.168.1.100\Movies"
        ));
        let p_share_file = U16CString::from_str(r"\Docs\work\plan.md").unwrap();
        assert!(matches!(
            multi_fs.resolve_path(&p_share_file),
            ResolvedPath::Remote(ref s) if s == r"\\192.168.1.100\Docs\work\plan.md"
        ));
        let p_missing = U16CString::from_str(r"\Unknown\x.txt").unwrap();
        assert!(matches!(
            multi_fs.resolve_path(&p_missing),
            ResolvedPath::NotFound
        ));
        for path in [&p_root, &new_file] {
            assert!(matches!(
                multi_fs.resolve_create_path(path),
                Err(FspError::WIN32(code)) if code == ERROR_CANNOT_MAKE.0
            ));
        }
        assert!(matches!(
            multi_fs.resolve_create_path(&p_missing),
            Err(FspError::WIN32(code)) if code == ERROR_PATH_NOT_FOUND.0
        ));
        assert_eq!(
            multi_fs.resolve_create_path(&p_share_file).unwrap(),
            r"\\192.168.1.100\Docs\work\plan.md"
        );
    }
}
