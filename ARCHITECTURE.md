# Cotice Drive 技术架构与实现细节文档

本文档详细记录 **Cotice Drive** 的底层操作系统原理、WinFsp 内核回调设计、无盘符 SMB 会话机制、多共享虚拟聚合路由以及低功耗自愈策略。

---

## 一、 为什么原生 SMB 映射盘会频繁消失，而 Google Drive 不会？

在 Windows 中，`Win32_LogicalDisk.DriveType` 决定了资源管理器对磁盘的语义与生命周期策略：

| 属性 | Windows 原生网络映射 (`net use Z: \\IP\Share`) | Google Drive (`G:`) | Cotice Drive (`S:` / `N:`) |
| :--- | :--- | :--- | :--- |
| **`DriveType`** | `4` (`DRIVE_REMOTE` · 网络驱动器) | `3` (`DRIVE_FIXED` · 本地固定磁盘) | `3` (`DRIVE_FIXED` · 本地固定磁盘) |
| **底层内核驱动** | `mrxsmb20.sys` / `LanmanWorkstation` | `googledrivefs*.sys` | `winfsp-x64.sys` (`WinFsp.Disk`) |
| **断网/睡眠唤醒行为** | 会话状态置为 `Unavailable`，Explorer 直接隐藏盘符且不自动恢复 | 盘符始终作为本地卷存在，后台守护进程重连 | 盘符始终锁定存在，无缝降级为离线保护视图并后台自动恢复 |

Cotice Drive 通过 WinFsp 创建 **`WinFsp.Disk`** 设备（不设置 `VolumeParams.prefix`，从而走本地磁盘分支而非 `WinFsp.Net` 网络重定向器分支），使 Windows 内核与资源管理器将其视为物理固定硬盘，从根本上消除了盘符丢失问题。

---

## 二、 核心模块设计

### 1. 无盘符 UNC 会话与共享发现 (`smb_session.rs`)
- **无盘符鉴权连接 (`WNetAddConnection2W`)**：
  在调用 `WNetAddConnection2W` 时，`NETRESOURCEW.lpLocalName` 保持为 `NULL`（仅传递 `lpRemoteName = "\\\\IP\\Share"` 与 `CONNECT_TEMPORARY`）。
  - 这样做的核心优势：**Windows 系统内核会建立并持有 SMB 认证会话，但不会生成任何可见的 `DriveType=4` 网络盘符**。
  - 随后用户态引擎即可通过标准 Win32 文件 API（`CreateFileW` / `FindFirstFileW` / `ReadFile` / `WriteFile`）直接高速透传读写 `\\IP\Share\...`。
- **会话冲突自清理（Win32 Error 1219）**：
  当设备切换 IP 或更换账号导致 `ERROR_SESSION_CREDENTIAL_CONFLICT` / `ERROR_ALREADY_ASSIGNED` 时，自动调用 `WNetCancelConnection2W` 清理旧的 `\\IP\Share` 与 `\\IP\IPC$` 会话后重试连接。
- **共享自动枚举 (`NetShareEnum`)**：
  直接 FFI 链接 `netapi32.dll` 的 `NetShareEnum`（Level 1），过滤 `STYPE_DISKTREE` 并剔除 `$` 隐藏管理共享，实现局域网主机/NAS 共享目录一键发现。

### 2. WinFsp 虚拟文件系统引擎 (`vfs.rs`)
实现了 `winfsp::filesystem::FileSystemContext` trait，采用 **`FineGuard`** 细粒度并发守卫策略：
- WinFsp 对命名空间操作（如 `create` / `rename` / `cleanup(delete)`）施加排他锁，对只读元数据施加共享锁，而文件数据的并发 `read` / `write` 无全局锁阻塞，保证多任务传输吞吐。
- **`CoticeFileContext` 三态句柄封装**：
  1. `Win32(usize)`：直通远程 SMB 文件/目录的真实 Windows `HANDLE`（配合 `OVERLAPPED` 偏移量支持大文件随机读写与超过 4GB 的 64 位偏移）。
  2. `MultiRoot(Vec<ShareBinding>)`：多共享聚合模式下的虚拟根目录句柄，枚举时动态向 `DirBuffer` 写入各个共享名称作为只读入口目录。
  3. `VirtualRoot` / `VirtualNotice(Vec<u8>)`：离线保护态下的内存虚拟根目录与 `CoticeDrive_离线重连中.txt` 只读文件，确保即使网线拔掉，双击盘符也不会卡死 Explorer。

### 3. 单共享直通 vs 多共享虚拟聚合路由 (`resolve_path`)
根据 `BackendTarget.shares.len()` 动态决定路由策略：
- **单共享 (`shares.len() == 1`)**：
  `\docs\a.txt` ➔ `\\192.168.1.20\Share\docs\a.txt`（零开销直通）。
- **多共享 (`shares.len() > 1`)**：
  - `\` ➔ 返回 `ResolvedPath::MultiRoot`，列出所有已选共享目录名（大小写不敏感匹配）。
  - `\影视\电影\a.mkv` ➔ 剥离第一段虚拟目录 `影视`，映射至 `\\192.168.1.100\影视\电影\a.mkv`。
  - **边界保护**：多共享的虚拟根目录没有对应的 NAS 目录，直接新建文件或目录时返回 `ERROR_CANNOT_MAKE`，避免资源管理器误提示需要管理员权限。仍禁止重命名或删除顶层共享入口。

### 4. 热切换、健康守护与低功耗策略 (`manager.rs`)
- **热替换 (`hot_reload_target`)**：
  当用户修改已挂载盘的 IP、端口、共享列表或账号密码且**盘符未变更**时，不销毁 `FileSystemHost`，仅通过 `RwLock<BackendTarget>` 原子替换目标地址并清理失效的旧 UNC 会话。盘符在整个切换过程中保持在线不闪断。
- **低功耗心跳设计**：
  - WinFsp 回调线程在无 I/O 时完全阻塞等待内核 IOCTL，CPU 占用率为 0%。
  - 后台守护线程每 **3 秒**执行一次 600ms 超时的非阻塞 `TcpStream::connect_timeout`（445 端口），仅在设备从离线恢复为在线时触发一次 SMB 重连，每 15 秒刷新一次磁盘容量缓存；实测常驻内存 ~31 MB，空闲 CPU 占比 < 0.05%。

### 5. 延迟加载与跨机分发 (`build.rs` & `main.rs`)
- 通过 `winfsp` 的 `system` + `delayload` 特性在链接阶段写入 `/DELAYLOAD:winfsp-x64.dll`。
- 即使新电脑尚未安装 WinFsp，启动 `cotice-drive.exe` 也不会因找不到 DLL 而系统弹窗崩溃；`winfsp::winfsp_init()` 会优雅返回状态并在 UI 顶部展示 **「一键安装 WinFsp 驱动」** 引导按钮。

---

## 三、 关键参数调优记录

| `VolumeParams` 参数 | 设定值 | 作用说明 |
| :--- | :--- | :--- |
| `sector_size` / `sectors_per_allocation_unit` | `4096` / `1` | 匹配现代 NTFS/SMB 4KB 页对齐 |
| `file_info_timeout` / `dir_info_timeout` | `500 ms` | 平衡列表缓存速度与远程变更实时性 |
| `volume_info_timeout` | `3000 ms` | 减少频繁容量查询开销 |
| `persistent_acls` | `false` | 避免跨机 SID 差异导致 NAS 文件权限报错 |
| `post_cleanup_when_modified_only` | `true` | 减少只读打开后的无用内核通知 |
| `flush_and_purge_on_cleanup` | `true` | 确保写入关闭后立即刷盘，防止多端协同读到脏缓存 |
