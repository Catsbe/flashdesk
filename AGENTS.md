# AGENTS.md — FlashDesk 开发接手薄入口

> **上次文档体检**：2026-12-22（基线 `89f0205`）

自建不限速 60fps Windows 远程桌面（Rust workspace：`protocol` + `relay-server` + `base-common` + `base-runtime` + `desk-app` + `release-tool` + `installer`，当前版本号见 [Cargo.toml](Cargo.toml)）。

---

## 1. 按需文档路由（不必通读全部文档）

| 你的任务 | 只读对应文档 |
| :--- | :--- |
| 了解模块分工、网络拓扑、无 `D:` 盘工具链覆盖 | [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) |
| 改动安装包、轻量基座、OTA 差量更新、跨机发版 CLI | [docs/AUTO_UPDATE_AND_INSTALLER.md](docs/AUTO_UPDATE_AND_INSTALLER.md) |
| 运行测试、编译打包、PE 审计、`--self-test`、`--link-bench`、真机联调 | [docs/TESTING.md](docs/TESTING.md) |
| 查日志在哪、该看哪份、哪些内容不能记；定期检查与备份 | [docs/OPERATIONS.md](docs/OPERATIONS.md) |
| 排查具体故障、核查历史踩坑根因（先看顶部索引表） | [docs/PITFALLS.md](docs/PITFALLS.md) |
| 部署或升级 Linux 中转服、`nftables` / `firewalld` 防火墙 | [deploy/README.md](deploy/README.md) |
| 查看未做扩展方向与待拍板项 | [docs/backlog.md](docs/backlog.md) |

> `docs/archive/` 为历史冷归档快照，日常开发不要读取或维护。

---

## 2. 硬性环境与工具链约束

- **严禁写入 `~/.rustup` 或 `~/.cargo`**，严禁切回 MSVC，严禁把 `target-dir` 移回中文路径（MinGW `dlltool`/`objdump`/`windres` 不兼容中文）。
- 标准 `D:\Rust` 环境头（每次 `cargo` / `rustup` 必带；无 `D:` 盘机器用环境变量覆盖到如 `C:\Rust`，**不要改 [.cargo/config.toml](.cargo/config.toml)**，完整覆盖命令见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) §四）：
  ```powershell
  $env:RUSTUP_HOME = "D:\Rust\rustup"; $env:CARGO_HOME = "D:\Rust\cargo"
  $env:PATH = "D:\Rust\cargo\bin;D:\Rust\mingw64\bin;$env:PATH"
  ```
- **多工作区共享 `CARGO_TARGET_DIR` 防旧缓存**：本机有多个 checkout 共用 `target-flashdesk` 时，切换工作区若发现测试数或行为异常，先 `cargo clean -p desk-app -p base-common -p base-runtime -p protocol -p relay-server -p release-tool -p installer`。

---

## 3. 不可打破的核心架构红线

1. **禁止在 GUI 主线程初始化 COM MTA / Media Foundation**：`winit` 依赖 COM STA，冲突必 panic `RPC_E_CHANGED_MODE`。保留 [codec/mod.rs](crates/desk-app/src/codec/mod.rs) 独立线程 `flashdesk-codec-probe` 与安装器短生命周期 STA 线程（`IShellLinkW`）。
2. **禁止切回 `eframe` 的 `wgpu` Vulkan 后端**：必须保留 `desk-app` 与 `installer` 的 `features = ["default_fonts", "glow"]`，防止双显卡 / Intel 核显撕裂闪烁。
3. **保持单文件零外部 MinGW DLL 与 `.rsrc` 图标**：保留 `.cargo/config.toml` `CXXSTDLIB = ""`、`build.rs` 静态组链接及纯 ASCII `OUT_DIR` 调 `windres`；改依赖或打包后必用 `objdump -p/-h` 审计所有发布 EXE。
4. **保留三层抓屏降级与异步 MFT 超时保护**：`DuplicateOutput1 → DuplicateOutput → GdiSingleCapturer`；异步 MFT 只走带超时 `poll_event_until`，禁无超时 `GetEvent`；沙箱 `0x80070005/6` 属于正常安全边界，`--self-test` 自动退回 1080p 合成帧，严禁绕出沙箱。
5. **中转端路由与缓冲不可倒退**：[relay-server/src/state.rs](crates/relay-server/src/state.rs) 必须 `.rev().find(|e| e.accept_incoming)` 优先投最新连接；交互隧道（Control/Video）保持 32 KB + Linux `TCP_NOTSENT_LOWAT` 16 KB，隧道转发仅 File 用 512 KB（`UpdateChannel` 由 `updates.rs` 以 512 KB 下载分块上限直接分发）；改中转端需重编 Linux 静态产物并提醒升级服务器。
6. **`deploy/deploy-relay.sh` 严格保持 LF（0 个 `\r`）**，改后用 `bash -n` 校验；绝不自动修改生产宿主机 `nftables`（检测到拦截仅输出手动登记指引并返回非零）。
7. **严禁在复用连接的循环中把 `read_frame` / `NoiseReader::recv_msg` 直接放进 `tokio::select!` 或 `tokio::time::timeout`**：均非 cancel-safe，取消会丢半帧并破坏 Noise nonce；长连接须由独占后台 reader task（如 `SafeFileReader`）经 `mpsc::channel` 转递，一次性握手或单次请求若用 `timeout`，超时后必须立即丢弃连接重连、不得复用。
8. **视频背压只能在抓屏/编码前发生**：抓屏前先检查 `video_tx.capacity() == 0` + `FlowController::can_send()`，编码阶段以 `video_tx.blocking_send()` 保证已编码帧永不丢；主控解码队列不丢帧（积压时批量解码只转最新帧）；关键帧请求两端限频 ≥ 1s。
9. **帧确认走视频反向 & 协议枚举只允许尾部追加**：`FrameAck` 必须走视频连接反向；`bincode` 协议枚举（`ControlMsg` / `InputEvent` / `FileMsg` / `relay` 枚举）**只能尾部追加**，受 4 个 `*_variant_indices_are_stable` 单测守护。
10. **保持轻量基座隔离与零默认 VDD**：`base-common` / `base-runtime` 严禁引入 `tokio`、`snow`、`ed25519-dalek`、`eframe`、`openh264` 或 `protocol`；若改动 `base-common` / `base-runtime` / `installer`，需同步重打 `FlashDesk-Setup.exe`；安装器绝不默认装 VDD。
11. **严禁在已创建 D3D/DXGI 对象的线程上 `SetThreadDesktop`**：agent 模式抓屏跟随 `Default ↔ Winlogon` 只能靠 [capture/mod.rs](crates/desk-app/src/capture/mod.rs) `DesktopBoundCapturer` 换新线程；`SetThreadDesktop(h)` 后切勿立刻 `CloseDesktop(h)`（必报 `ERROR_BUSY` 泄漏句柄，须切走后再关旧句柄）。改抓屏/桌面切换后须在普通交互桌面跑 `desktop_switch_e2e`。
12. **禁用 `windows` 0.58 只读 `.as_ptr()` 写入缓冲区封装**：写调用方缓冲区的 Win32 API 须先查封装源码，改走 [win32_raw.rs](crates/desk-app/src/win32_raw.rs) 或 [base-common](crates/base-common/src/lib.rs) 的 `*mut` 声明，并加跑 `cargo test -p desk-app --release`。
13. **高频/每帧路径禁止新建线程**：并行转换走 [codec/mod.rs](crates/desk-app/src/codec/mod.rs) 常驻 `convert_pool()`，剪贴板走单常驻重试 worker，严禁每帧 `thread::scope` / `thread::spawn`（NVIDIA GUI 进程每线程漏 ~70 KB）。
14. **GUI 与托盘/服务契约**：UI 线程禁直接查 SCM/SetupAPI/防火墙/网卡（走 [ui/sysinfo.rs](crates/desk-app/src/ui/sysinfo.rs) 快照）；GUI 是否让权以 `agent_healthy()` + `service_config_matches()` 为唯一依据；独立文件传输子窗标题**严禁包含 `"FlashDesk"`**（防命中 `tray::find_main_window_hwnd`）；关机 `WM_ENDSESSION` 路径禁调 `stop_service_for_app_exit()`。

---

## 4. 最小验收入口

> 完整构建产物同步、`build-setup`、`objdump` 零 DLL/`.rsrc` 审计、`--link-bench` 指标解读与真机清单见 [docs/TESTING.md](docs/TESTING.md)；跨机 OTA 发版见 [docs/AUTO_UPDATE_AND_INSTALLER.md](docs/AUTO_UPDATE_AND_INSTALLER.md) §七。

```powershell
# 全量单测（务必带 --test-threads=1 防内存测试并发假失败；勿单独跑 cargo test -p protocol）
cargo test --workspace -- --test-threads=1

# 涉及 Win32 FFI / 抓屏 / 编解码时必加跑 Release 单测
cargo test -p desk-app --release -- --test-threads=1

# Release 构建 + Linux 静态中转（改中转时）
cargo build --release --workspace
cargo build --release -p relay-server --target x86_64-unknown-linux-musl
```

---

## 5. 改了什么，同步哪篇

> 纯内部调整、用法和规则都没变的，不必改文档。

| 改动 | 同步 |
| :--- | :--- |
| 模块分工、协议、连接方式、工具链 | [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) |
| 安装目录、更新流程、发版命令 | [docs/AUTO_UPDATE_AND_INSTALLER.md](docs/AUTO_UPDATE_AND_INSTALLER.md) |
| 测试命令、自检与基准开关、真机场景 | [docs/TESTING.md](docs/TESTING.md) |
| 日志的位置、轮转、关键字，维护与备份步骤 | [docs/OPERATIONS.md](docs/OPERATIONS.md) |
| 中转部署参数、服务器路径、防火墙处理 | [deploy/README.md](deploy/README.md) |
| 新踩的坑 | [docs/PITFALLS.md](docs/PITFALLS.md)（顶部索引表也加编号） |
| 做完或新发现的待办 | [docs/backlog.md](docs/backlog.md) |
| 新增、移动、归档 `docs/` 文档 | 本文 §1、[README.md](README.md)「文档」、[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) §二目录树 |
