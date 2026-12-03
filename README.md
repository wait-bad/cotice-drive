# Cotice Drive

**永不掉盘符的 Windows 局域网虚拟本地磁盘引擎**（借鉴 Google Drive 本地磁盘伪装原理，基于 **Tauri v2 + Rust + WinFsp 2025** 构建）。

彻底解决 Windows 原生 SMB 网络驱动器（`DriveType = 4`）在开机网络延迟、睡眠唤醒、代理切换或短暂断网时变为 `Unavailable` 僵尸盘符并被资源管理器隐藏的问题。

---

## ✨ 核心特性

1. **Google Drive 同款「本地固定磁盘」伪装（`DriveType = 3`）**
   - 通过 WinFsp 内核文件系统驱动（`WinFsp.Disk`）向系统注册本地磁盘设备，而非传统 SMB 网络盘。
   - 无论休眠唤醒、Wi-Fi 重连还是代理切换，**盘符永远稳稳留在「此电脑」中**，绝不消失。
2. **断线保护模式与毫秒级自动自愈**
   - 后端独立心跳线程每 3 秒执行轻量 TCP 探测；一旦目标服务器或 NAS 离线，虚拟盘立即平滑降级为离线保护视图（根目录保留 `CoticeDrive_离线重连中.txt` 状态说明，卷标追加 `(离线)`），避免资源管理器卡死或未响应。
   - 网络恢复后自动重建无盘符 UNC 会话，无需重新挂载即可无缝恢复文件读写。
3. **单盘智能切换：单选直通 / 多选聚合**
   - **单共享直通模式**：只选 1 个共享目录时，`S:\` 直接映射该共享内容，零路径嵌套。
   - **多共享聚合模式**：在 NAS 等设备上勾选多个共享文件夹（如 `资料, 影视, 备份`）时，自动在同一盘符（如 `N:\`）根目录下生成各共享目录的虚拟入口，省去占用大量盘符的烦恼。
  聚合盘符的根目录只列出共享，不是保存位置。请打开具体共享（如 `N:\资料`）再粘贴或新建；如果希望直接写入盘符根目录，请只选择一个共享。
4. **随时改 IP 热切换，盘符不闪不掉**
   - 支持在运行期间动态修改服务器/NAS 的 IP、端口、共享列表和凭据；若盘符未变，引擎会在后台直接热替换路由与 SMB 会话，资源管理器盘符零中断。
5. **一键共享探测 + 极低功耗常驻托盘**
   - 通过 Win32 `NetShareEnum` 自动枚举局域网设备共享列表并支持点击多选。
   - 事件驱动型 WinFsp 内核回调：静默期 CPU 近乎 0%，常驻内存约 ~31 MB；支持开机自启动与关闭最小化到系统托盘。
6. **跨机零环境运行与 WinFsp 一键补装**
   - 打包后的安装包（`.exe` / `.msi`）无需任何 Rust/Node 环境；新电脑若尚未安装 WinFsp 驱动，顶部会自动提示 **「一键安装 WinFsp 驱动」**（调用 `winget install WinFsp.WinFsp`）。

---

## 🏗️ 架构总览

```text
+-------------------------------------------------------------------+
|                   Windows 资源管理器 / 任意应用                     |
|         访问 S:\ (DriveType=3) / N:\ (DriveType=3)                 |
+---------------------------------+---------------------------------+
                                  | IRP / Win32 File I/O
                                  v
+-------------------------------------------------------------------+
|               WinFsp 内核驱动 (winfsp-x64.sys / .dll)               |
+---------------------------------+---------------------------------+
                                  | FFI (winfsp-rs, FineGuard)
                                  v
+-------------------------------------------------------------------+
|                 Cotice Drive Core (Rust + Tauri v2)               |
|  - vfs.rs        : FileSystemContext 实现（直通 / 多共享聚合 / 离线）|
|  - manager.rs    : 多盘生命周期管理、IP热切换、3秒TCP健康自愈循环     |
|  - smb_session.rs: 无盘符 WNetAddConnection2W 会话与 NetShareEnum   |
|  - config.rs     : %APPDATA%\CoticeDrive\config.json 持久化         |
|  - main.rs       : Tauri 指令桥接、系统托盘与 WinFsp 驱动初始化       |
+---------------------------------+---------------------------------+
                                  | 无盘符 UNC 会话 (\\IP\Share)
                                  v
+-------------------------------------------------------------------+
|            局域网设备 (Windows/Linux SMB Server / NAS)             |
+-------------------------------------------------------------------+
```

> 更深入的内核原理、多共享路径路由设计、WinFsp 延迟加载与防卡死设计请查阅 👉 [`ARCHITECTURE.md`](./ARCHITECTURE.md)

---

## 🚀 使用方法

### 1. 直接安装使用（推荐）
1. 在目标 Windows 10/11 (x64) 电脑上安装 **WinFsp 2025+**（或安装后在 Cotice Drive 顶部点击「一键安装 WinFsp 驱动」）。
2. 运行打包好的 `Cotice Drive_x64-setup.exe` 或 `.msi` 安装包。
3. 打开 **Cotice Drive**：
   - 点击 **「✏️ 改IP / 选文件夹」** 配置目标 IP、端口、账密；
   - 点击 **「🔍 探测共享列表」** 一键多选共享文件夹；
   - 点击 **「💾 保存并应用」** 即可在「此电脑」中看到全新的本地磁盘！

### 2. 从源码构建

#### 环境依赖
- **Rust**（1.85+，MSVC 工具链）
- **Node.js**（20+）
- **WinFsp 2025 Developer SDK**（安装时确保包含 Developer `inc` & `lib` 组件：`winget install --id WinFsp.WinFsp --override "/qn ADDLOCAL=ALL"`）
- **libclang.dll**（`winfsp-sys` 使用 `bindgen` 生成绑定时需要，如安装 LLVM 或 `pip install libclang`，并设置环境变量 `LIBCLANG_PATH`）

#### 构建命令
```powershell
# 1. 设置 libclang 路径（示例）
$env:LIBCLANG_PATH = "C:\Program Files\LLVM\bin"

# 2. 安装前端/CLI 依赖
npm install

# 3. 运行单元测试
cargo test --manifest-path src-tauri/Cargo.toml

# 4. 构建 Release 可执行文件与安装包 (MSI / NSIS)
npm run build
```

---

## 📂 目录结构

```text
CoticeDrive/
├── package.json                 # Tauri CLI 脚本与依赖
├── src/                         # Tauri 前端控制台（原生 HTML/CSS/JS）
│   ├── index.html               # 主界面与编辑弹窗布局
│   ├── styles.css               # 暗色玻璃拟态主题与多选标签样式
│   └── app.js                   # 状态轮询、共享探测多选、Tauri IPC 调用
└── src-tauri/                   # Rust 后端与 WinFsp 虚拟盘引擎
    ├── build.rs                 # 配置 WinFsp 延迟加载 (/DELAYLOAD:winfsp-x64.dll)
    ├── Cargo.toml               # Rust 依赖与 Release 优化配置
    ├── tauri.conf.json          # Tauri v2 窗口与打包配置
    ├── capabilities/default.json# 窗口控制权限声明
    └── src/
        ├── main.rs              # 程序入口、WinFsp 初始化、托盘菜单与 IPC 命令
        ├── config.rs            # 配置加载/保存、单多共享字段兼容与 UNC 拼接
        ├── smb_session.rs       # TCP 探活、无盘符 SMB 会话连接与 NetShareEnum 枚举
        ├── vfs.rs               # WinFsp FileSystemContext 核心实现与单元测试
        └── manager.rs           # 多挂载点管理、IP 热切换、健康守护线程与开机自启
```

---

## 📄 开源协议

本项目基于 **GPL-3.0** 协议开源（与所依赖的 `winfsp-rs` 保持一致）。
