# FlashDesk 架构设计与工作区总览

> 本文档只记录**当前生效的系统架构、模块职责、网络拓扑与工具链约束**（当前版本见 [Cargo.toml](../Cargo.toml)）。
> - 安装包、基座隔离与 OTA 差量更新详述见 [AUTO_UPDATE_AND_INSTALLER.md](AUTO_UPDATE_AND_INSTALLER.md)
> - 历史排错与避坑记录见 [PITFALLS.md](PITFALLS.md)（按症状查索引，不必通读）
> - 测试、打包审计与真机联调见 [TESTING.md](TESTING.md)
> - 已知遗留与待拍板事项见 [backlog.md](backlog.md)

---

## 一、核心设计决策

1. **技术栈**：Rust Workspace（7 个 crate：`protocol`、`relay-server`、`base-common`、`base-runtime`、`desk-app`、`release-tool`、`installer`）+ 原生 GPU GUI（`eframe` 0.31 / `egui`，强制 **`glow` OpenGL 后端**，禁用 `wgpu` Vulkan）+ Windows SDK（`windows` 0.58：`DXGI` / `D3D11` / `GDI` / `Media Foundation` / Win32 Services & SetupAPI）。
2. **双形态部署（安装版稳定基座热更新 + 便携单文件兼容）**：
   - 图形化单文件安装器 `FlashDesk-Setup.exe`（默认 `C:\Program Files\FlashDesk`，绝不默认安装 VDD）拆分轻量零网络依赖基座（`FlashDesk.exe` 启动器 + `bin\flashdesk-svc.exe` + `bin\flashdesk-uninstall.exe`）与可热替换版本槽 `versions\<ver>\flashdesk-core.exe`，通过中转 `UpdateChannel` 走根签 `FLDP` 差量补丁免 UAC 自动更新与 15 秒看门狗回滚（详见 [AUTO_UPDATE_AND_INSTALLER.md](AUTO_UPDATE_AND_INSTALLER.md)）。
   - 同时保留单文件 `flashdesk.exe` 便携运行能力；用户身份与配置固定存放于 `%USERPROFILE%\.flashdesk\`（`root.key` 与 `config.json` 物理分离，换目录不丢身份），服务共享配置位于 `C:\ProgramData\FlashDesk\config.json`（含交互用户写权限 ACL，且严禁写入空配置）。
   - 支持注册 Windows `SYSTEM` 服务 `FlashDeskService`（Session 0 守护 + 交互会话 `--agent`），穿透锁屏（`Winlogon`）与 UAC 安全桌面，并通过 `sas.dll` 发送真实 `Ctrl+Alt+Del`。GUI 是否让权以 `agent.status.json` 心跳 + `service_config_matches()` 一致性校验为唯一依据。
3. **网络拓扑（多节点纯自建中转 + 局域网直连）**：
   - 不做 P2P 打洞、不依赖额外组网软件；支持同时挂载多台自建中转节点（典型分工：国内 5M 低延迟节点作 `PrimaryControl`，海外 1G 节点作 `FilePreferred`），跨节点文件传输走 `PairTunnel` 无 Presence 临时对接，互不抢占控屏带宽。
   - 同步提供局域网 / IP 直连（默认 TCP `19444`，绕过中转服，保留同等端到端加密与文件分流能力）；安装器、服务、更新与 GUI 设置页自动维护按端口放行的 Windows 入站防火墙规则（`FlashDesk Direct TCP`），避免 OTA 换版本路径后旧路径规则失效。
4. **零信任安全模型（Ed25519 Root CA + Noise_XX 端到端加密）**：
   - 主电脑生成个人 Ed25519 根密钥 `root.key`，为每台设备签发 `DeviceCert`（导出 `fdesk://v2/...` 短码、二维码或 `.fdesk` 文件）并支持根签名实时远程吊销（持久化至中转端 `/var/lib/flashdesk/revoked.json`）。
   - 中转服务器仅持 `root_pubkey` 与吊销名单，无法解密控制、画面与文件流量。
   - 端到端会话全部执行 `Noise_XX_25519_ChaChaPoly_BLAKE2s` 握手，以跨域签名 `FLASHDESK-NOISE-BIND-V1` 密码学绑定设备证书与握手哈希。

---

## 二、工作区结构与模块职责

```text
flashdesk/
├── AGENTS.md                           # AI 薄入口：环境约束、核心红线与按需文档路由
├── README.md                           # 项目简介与快速开始
├── Cargo.toml                          # Workspace 根配置（release: opt-level=3, thin LTO, strip="symbols"）
├── .cargo/config.toml                  # target-dir 映射至 D:\Rust\target-flashdesk、GNU 链接及 Linux musl 交叉配置
├── assets/flashdesk.ico                # 多分辨率 Windows PE 图标资源（16–256 px）
├── flashdesk-release.local.example.json # 跨机免 GUI 配置发版模板（实际本地配置已 gitignore）
├── deploy/
│   ├── deploy-relay.sh                 # Ubuntu 一键部署脚本（强制 LF、BBR、systemd、ufw + nftables/firewalld 拦截检测）
│   └── README.md                       # Ubuntu 中转部署与运维命令
├── docs/
│   ├── ARCHITECTURE.md                 # 本文档（当前架构与工具链）
│   ├── AUTO_UPDATE_AND_INSTALLER.md    # 安装包、轻量基座、OTA 差量更新与跨机发版 CLI
│   ├── TESTING.md                      # 自动化测试、编译审计、--self-test、--link-bench 与真机联调
│   ├── OPERATIONS.md                   # 日志设计、定期检查与备份
│   ├── PITFALLS.md                     # 按领域索引的历史踩坑与排错库（#1–#29 + #S1–#S11）
│   ├── backlog.md                      # 未实现扩展方向与待拍板项
│   └── archive/                        # 冷归档历史快照（不常驻、不维护）
└── crates/
    ├── base-common/                    # 基座与核心共享契约（零网络/UI 依赖）：state.json、看门狗/切槽状态机、
    │                                   #   服务交互启停 ACL、共享配置/公共桌面上传文件 ACL、Windows 防火墙规则管理、
    │                                   #   安全 *mut Win32 FFI（QueryServiceStatusEx/SHGetFolderPathW）、图标 RGBA
    ├── base-runtime/                   # 稳定基座程序集（build.rs 嵌图标）：
    │                                   #   flashdesk-svc.exe（含 OTA 切槽防火墙同步）、flashdesk-launcher.exe → FlashDesk.exe、flashdesk-uninstall.exe
    ├── installer/                      # 图形化自解压安装器（flashdesk-setup-stub.exe → FlashDesk-Setup.exe，eframe glow 后端，内嵌 FLDSKSTP 载荷与防火墙初始化）
    ├── release-tool/                   # 发版 CLI（pack / publish / build-setup，支持独立本地配置与自动拉取线上基线算差量）
    ├── protocol/src/                   # 共享线协议与密码学（bincode 枚举严格尾部追加，4 个索引守护单测）
    │   ├── lib.rs                      # 公共导出与 ProtocolError
    │   ├── auth.rs                     # Ed25519 RootKeypair、DeviceCert、DeviceBundle (fdesk://v2/)、RevocationCommand
    │   ├── framing.rs                  # 4 字节大端长度前缀帧读写（MAX_FRAME_LEN = 16 MiB，非 cancel-safe）
    │   ├── noise.rs                    # Noise_XX_25519_ChaChaPoly_BLAKE2s + 分片 Reader/Writer（非 cancel-safe）
    │   ├── patch.rs                    # 纯 Rust FLDP v1 二进制差量编码/应用与 deflate 全量压缩
    │   ├── relay.rs                    # 中转握手、ConnectionPurpose（含 UpdateChannel）、Presence*（索引单测守护）
    │   ├── session.rs                  # VideoCodec、MonitorInfo、InputEvent、ClipboardData、ControlMsg（索引单测守护）
    │   ├── transfer.rs                 # FileEntry、FileMsg（含目录递归扫描与建目录 11..=14，索引单测守护）
    │   └── update.rs                   # SignedUpdateManifest 与 UpdateChannel 线协议
    ├── relay-server/                   # 纯 TCP 零信任中转服务器（flashdesk-relay）
    │   ├── src/main.rs                 # CLI: serve (--state-dir) / init-root / issue-bundle
    │   ├── src/config.rs               # relay.toml 解析
    │   ├── src/state.rs                # PeerEntry 路由（.rev() 优先最新连接）、PendingTunnel 配对、吊销持久化
    │   ├── src/server.rs               # 认证、25s Presence 超时、Control/Video 32KB+LOWAT、File 隧道 512KB
    │   ├── src/updates.rs              # 根签更新清单校验落盘与按偏移分块分发（512KB 下载分块上限，/var/lib/flashdesk/updates/）
    │   └── tests/relay_e2e.rs          # 中转端端到端集成测试
    └── desk-app/                       # Windows 桌面端 + 被控核心（flashdesk.exe / flashdesk-core.exe）
        ├── build.rs                    # GNU 静态组链接（零 MinGW DLL）+ 纯 ASCII OUT_DIR 调 windres 嵌图标
        └── src/
            ├── main.rs                 # CLI 路由（含 --open-firewall / --apply-staged-update / --self-test / --link-bench）、
            │                           #   GUI 单例、timeBeginPeriod(1)、Per-Monitor DPI v2、无 stderr 重定向落盘、--agent 关机监听窗
            ├── config.rs               # AppConfig（~/.flashdesk/）、root.key 分离、service_config_matches 服务关键字段一致性校验
            ├── timing.rs               # 自学习节拍等待（sleep_until）
            ├── win32_raw.rs            # 绕开 windows 0.58 只读指针 UB 的原生 *mut FFI 声明
            ├── update/mod.rs           # 中转 UpdateChannel 查更/差量合成/全量回退、24h 定时与 IPC/远程触发、IPC 防火墙刷新触发与处理
            ├── capture/
            │   ├── mod.rs              # FrameSource + DesktopBoundCapturer（agent 随输入桌面换新线程，防 DXGI ACCESS_LOST）
            │   ├── monitors.rs         # DXGI 适配器/输出枚举 + 各屏有效 DPI 查询（GetDpiForMonitor）
            │   └── dxgi.rs             # 三层单屏抓屏（DuplicateOutput1 → DuplicateOutput → GDI）、首帧垫底与全景合成、UAC 防黑屏
            ├── codec/
            │   ├── mod.rs              # 独立线程 probe_capabilities（防 COM 冲突）、常驻 rayon 池 convert_pool() 像素转换
            │   ├── mf_common.rs        # MFStartup、COM MTA、poll_event_until 超时轮询、Annex-B 提取
            │   ├── mf_encoder.rs       # Media Foundation 硬件 HEVC / H.264 低延迟 CBR 编码器
            │   ├── mf_decoder.rs       # Media Foundation HEVC / H.264 解码器
            │   └── openh264_codec.rs   # 静态编译 OpenH264 软编解码回退
            ├── input/win_input.rs      # 虚拟桌面归一化坐标、SendInput、切桌面锁键重同步与防粘键
            ├── clipboard/mod.rs        # 防回环双向剪贴板（文字/图 ≤ 8 MiB）、单常驻重试 worker（60s UAC 窗口，防并发覆盖）
            ├── transfer/
            │   ├── mod.rs              # 256 KiB 分块断点续传、SHA-256、递归目录树扫描（深 ≤ 64、跳 Junction、单条响应 ≤ 16 MiB，超限改为逐个目录列出）、SYSTEM 用户目录模拟
            │   ├── host_handler.rs     # 被控端文件/目录扫描/建目录请求处理（读失败即时回错不静默挂起）
            │   └── client_manager.rs   # 主控端队列、SafeFileReader 隔离取消/超时、海外节点 PairTunnel 分流与兼容降级
            ├── service/
            │   ├── desktop.rs          # 输入桌面查询、切桌面句柄安全释放（不泄漏 HDESK）、sas.dll SendSAS
            │   ├── health.rs           # agent.status.json 心跳 + ToolHelp 跨权限判活（GUI 让权依据）
            │   ├── install.rs          # SCM 启停/安装/卸载、IU 启停授权、提权 CLI 日志与退出码检查、ProgramData 同步
            │   └── win_service.rs      # Session 0 守护（SeTcbPrivilege + winlogon 令牌回退 + 关机/休眠抑制）
            ├── vdd/mod.rs              # Parsec VDD / OrayIddDriver 检测与按需管理（安装器绝不默认装）
            ├── net/
            │   ├── mod.rs              # 中转认证握手、local_lan_ip()（过滤 Clash fake-ip 198.18.0.0/15 与 CGNAT）
            │   ├── relay_client.rs     # Presence 保活、10s Noise 握手超时、独占 reader task
            │   ├── host_session.rs     # 编码前背压、两级流水线、关键帧限频、尾帧冲刷、UIPI 提示防误报
            │   ├── flow.rs             # 帧确认延迟闸门（AIMD + ProbeRTT）与 ABR，含 5M 仿真单测
            │   ├── viewer_session.rs   # 解码不丢帧、批量解码只转最新帧、视频通道反向 FrameAck
            │   ├── bench.rs            # --link-bench 端到端限速基准
            │   ├── direct.rs           # TCP 19444 直连监听守护（随 agent 健康与配置同步自动抢占/让权）
            │   └── desktop_switch_e2e.rs # （ignored 测试）私有桌面 SwitchDesktop 锁屏/解锁端到端验证
            └── ui/
                ├── theme.rs            # 强制暗色主题、微软雅黑常规/粗体、基础组件（painter 自绘图标）
                ├── sysinfo.rs          # 后台 2s 轮询系统/服务/防火墙/VDD/LAN IP 快照（UI 线程禁直接查系统）
                ├── screen.rs           # 小屏与高 DPI 工作区（rcWork）自适应缩放与居中
                ├── tray.rs             # 系统托盘、GUI 单例互斥（含高完整性防护）、WM_ENDSESSION 秒退
                ├── app.rs              # 顶栏导航、.fdesk 拖拽导入、配置保存自动同步服务与防火墙、热切节点
                ├── home.rs             # 引导初始化、身份/服务/防火墙状态展示、在线设备与 IP 直连
                ├── settings.rs         # root.key、二维码 & fdesk://v2/ 签发、已签发台账与吊销、节点/防火墙/VDD/画质设置
                └── remote_view.rs      # 远控画面、WH_GETMESSAGE 特殊系统键捕获、可自由拖动悬浮工具栏（含「画质/工具/文件传输/详情」HUD）、
                                        #   独立非置顶原生文件传输子窗（递归双栏互拖/多选/建目录）、虚拟屏浮窗
```

---

## 三、核心会话与分流拓扑

```mermaid
flowchart LR
    Viewer["主控端 (desk-app GUI)"] -->|"1. Presence / OpenSession (Control + Video)"| CN["国内 5M 节点 (PrimaryControl)"]
    CN -->|"IncomingChannel 优先投递给最新 accept_incoming=true"| Host["被控端 (SYSTEM --agent 或 GUI)"]
    Host -->|"2. AcceptSession (Control + Video)"| CN
    Viewer -->|"3. OpenFileChannel (指定 FilePreferred 节点)"| Host
    Viewer <-->|"4. PairTunnel (Noise E2E, File 256KiB 断点续传)"| US["海外 1G 节点 (FilePreferred)"]
    US <-->|"4. PairTunnel"| Host
    Viewer -.->|"可选: 局域网直连 TCP:19444 (Bypass Relay)"| Host
```

---

## 四、工具链与环境约束（唯一真相源）

1. **严禁写入系统盘用户目录（`~/.rustup` / `~/.cargo`）**，严禁切回 MSVC（受限环境无提权），严禁把 `target-dir` 放回含中文字符路径（MinGW `dlltool`/`objdump`/`windres` 不兼容中文路径）。
2. **标准环境（有 `D:` 盘，与 [.cargo/config.toml](../.cargo/config.toml) 一致）**：
   - 工具链：`D:\Rust\rustup`（`stable-x86_64-pc-windows-gnu` + `x86_64-unknown-linux-musl`）、`D:\Rust\cargo`、WinLibs MinGW-w64 `D:\Rust\mingw64\bin`
   - 编译输出：`D:\Rust\target-flashdesk`（不在仓库内；仓库 `target\release\` 仅为发布副本）
   ```powershell
   $env:RUSTUP_HOME = "D:\Rust\rustup"
   $env:CARGO_HOME  = "D:\Rust\cargo"
   $env:PATH = "D:\Rust\cargo\bin;D:\Rust\mingw64\bin;$env:PATH"
   ```
3. **无 `D:` 盘机器（如装在 `C:\Rust`）**：**不要修改 `.cargo/config.toml`**，用环境变量覆盖全部路径：
   ```powershell
   $env:RUSTUP_HOME = "C:\Rust\rustup"; $env:CARGO_HOME = "C:\Rust\cargo"
   $env:PATH = "C:\Rust\cargo\bin;C:\Rust\mingw64\bin;$env:PATH"
   $env:CARGO_TARGET_DIR = "C:\Rust\target-flashdesk"
   $env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = "C:\Rust\mingw64\bin\x86_64-w64-mingw32-g++.exe"
   $env:CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = "C:\Rust\rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\bin\rust-lld.exe"
   $env:FLASHDESK_MINGW_DIR = "C:\Rust\mingw64"
   ```
   > 注意：[crates/desk-app/build.rs](../crates/desk-app/build.rs) 第 13 行指定了 `{mingw}\lib\gcc\x86_64-w64-mingw32\16.2.0` 搜索路径，`FLASHDESK_MINGW_DIR` 需指向同版 WinLibs GCC `16.2.0`（若换用其他 GCC 版本需同步调整该行）。
4. **多工作区共享 `target-dir` 提醒**：若本机存在多个 checkout/worktree 共用同一个 `CARGO_TARGET_DIR`，切换工作区后可能因源文件 mtime 较旧被 Cargo 跳过重编；遇到测试数量或行为异常时，先执行 `cargo clean -p desk-app -p base-common -p base-runtime -p protocol -p relay-server -p release-tool -p installer` 再测。
