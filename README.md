# ⚡ FlashDesk

自建中转 · 不限速 · 60fps 的 Windows 远程桌面（Rust 全栈单文件客户端 + 零信任自建中转）。
目标是在无第三方限速、无账号体系的前提下替代向日葵 / ToDesk，适合自用及多台常用电脑之间长期互连（当前版本见 [Cargo.toml](Cargo.toml)）。

> 本仓库为个人自用项目。系统架构见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)，
> 安装包与热更新体系见 [docs/AUTO_UPDATE_AND_INSTALLER.md](docs/AUTO_UPDATE_AND_INSTALLER.md)，
> 历史踩坑与排错索引见 [docs/PITFALLS.md](docs/PITFALLS.md)，AI / 开发者接手薄入口见 [AGENTS.md](AGENTS.md)。

---

## 特性

- **图形化安装器（`FlashDesk-Setup.exe`）与稳定基座热更新**：纯 Rust 自解压单文件安装器（绝不默认安装 VDD），拆分轻量零网络依赖基座（`FlashDesk.exe` 启动器 + `bin\flashdesk-svc.exe` + `bin\flashdesk-uninstall.exe`）与可热替换版本槽 `versions\<ver>\flashdesk-core.exe`；复用中转端口的 `UpdateChannel` 获取根私钥验签的 `FLDP` 二进制差量补丁（未命中自动回退全量压缩包），配合 15 秒看门狗自动回滚。
- **单文件双形态、托盘单例与服务启停协同**：同时支持脱离安装器绿色单文件运行；关闭窗口 `X` 隐藏到托盘，GUI 单例防多开；从托盘右键「退出 FlashDesk」时自动停止 `FlashDeskService` 及其 `--agent`（通过 `IU` 交互用户启停权限免重复 UAC，下次启动 GUI 自动静默恢复服务；更新重启 GUI 时不误停服务）。
- **SYSTEM 后台服务与锁屏 / UAC 穿透**：支持注册 Windows `SYSTEM` 服务（Session 0 守护 + 交互会话 `--agent`），支持锁屏（`Winlogon`）与 UAC 安全桌面切换防黑屏/防粘键、真实 `Ctrl+Alt+Del`（`sas.dll SendSAS`）；以 `agent.status.json` 心跳 + `service_config_matches` 一致性校验决定让权，异常时桌面 GUI 自动兜底接管。
- **多节点自建中转 + 局域网直连自动放行**：支持多台自建低延迟/大带宽节点分流，默认端口 `9442`（`PairTunnel` 跨节点文件对接）；TCP `19444` 局域网 / IP 直连绕过中转并自动维护按端口放行的 Windows 防火墙规则（`FlashDesk Direct TCP`），OTA 升级换槽不失效。
- **零信任安全模型与极简绑定**：密钥固定存放在 `%USERPROFILE%\.flashdesk\`（`root.key` 与 `config.json` 分离，换用新版 exe 不丢失）；主电脑一键生成紧凑短码（`fdesk://v2/...`）、二维码及 `.fdesk` 文件（支持直接拖拽进窗口绑定）；内置已签发设备台账与根签名**远程吊销**（实时踢除并持久化至 `/var/lib/flashdesk/revoked.json`，支持从列表删除已吊销记录同时保留底层黑名单）。
- **低延迟 60fps 画面链路**：DXGI `DuplicateOutput1 → DuplicateOutput → GDI BitBlt` 三层抓屏降级；MF 硬件 HEVC / H.264 低延迟 CBR + OpenH264 软编回退（运行时热切换）；异步 MFT 超时轮询 + 常驻 rayon 像素转换线程池；视频通道反向 `FrameAck` 延迟闸门 + 自适应码率（ABR）+ 1080p/720p 分辨率上限，5M 小水管稳定 ~100 ms 量级；内置 `--link-bench` 端到端限速基准。
- **可拖动悬浮工具栏与独立文件传输窗口**：远控顶部悬浮工具栏支持自由拖动与双击复位、默认收起「详情」HUD；独立非置顶原生文件传输子窗支持 256 KiB 分块断点续传（`.fdesk.part/.fdesk.meta`）、SHA-256 校验、文件夹递归传输、本地↔远程双栏互拖、多选及新建目录。
- **双向剪贴板与按需虚拟屏**：双向剪贴板（文本 / 图片 ≤ 8 MiB，序列号防回环，单常驻重试 worker 兼容 UAC 切换）与按需虚拟显示器管理（Parsec VDD / OrayIddDriver 检测与开关）。
- **原生外观与零依赖**：`eframe + glow(OpenGL)` 渲染兼容独显 / 核显 / 虚拟机；Windows GUI / 基座 / 安装器 EXE 均嵌入多分辨率 [assets/flashdesk.ico](assets/flashdesk.ico)（16–256 px），全套发布产物全量静态链接零外部 MinGW DLL。

## 工作区结构

```text
assets/flashdesk.ico                 多分辨率 Windows 图标资源（16–256 px）
flashdesk-release.local.example.json 跨机免 GUI 配置发版配置模板
crates/protocol                      共享线协议、Ed25519 身份、Noise 加密流、FLDP 差量补丁与更新清单验签
crates/relay-server                  自建纯 TCP 中转（flashdesk-relay）：验签、Presence 路由、隧道配对、UpdateChannel 分发
crates/base-common                   轻量基座契约：state.json、看门狗状态机、ACL 与防火墙规则、安全 Win32 FFI、图标 RGBA
crates/base-runtime                  稳定基座程序集（flashdesk-launcher.exe → FlashDesk.exe、flashdesk-svc.exe、flashdesk-uninstall.exe）
crates/desk-app                      Windows 桌面端 + 被控核心（flashdesk.exe / flashdesk-core.exe）
crates/installer                     纯 Rust 图形化自解压安装程序（flashdesk-setup-stub.exe → FlashDesk-Setup.exe）
crates/release-tool                  发版工具 CLI（flashdesk-release.exe：pack / publish / build-setup，支持自动拉线上基线）
deploy/                              Ubuntu 一键部署脚本（含 ufw + nftables/firewalld 拦截检测）与运维指南
docs/                                架构、自动更新与安装器、测试指南、日志与日常维护、踩坑排错库与待办清单
```

## 快速开始

### 1. 编译（Windows GNU 工具链，硬约束见 [AGENTS.md](AGENTS.md)）

```powershell
$env:RUSTUP_HOME = "D:\Rust\rustup"; $env:CARGO_HOME = "D:\Rust\cargo"
$env:PATH = "D:\Rust\cargo\bin;D:\Rust\mingw64\bin;$env:PATH"
cargo test --workspace -- --test-threads=1
cargo build --release --workspace
cargo build --release -p relay-server --target x86_64-unknown-linux-musl
```

> 工具链与产物缓存固定于 `D:\Rust`（`.cargo/config.toml` 已映射 target-dir）；无 `D:` 盘机器用环境变量覆盖（见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) §四）。严禁写入 `~/.rustup` / `~/.cargo`，严禁切 MSVC，严禁把 target-dir 移回中文路径。

### 2. 运行、安装与跨机发版

- **安装版（推荐）**：运行 `FlashDesk-Setup.exe` 选择安装目录（自动部署轻量基座、系统服务、防火墙规则与快捷方式，支持后续免 UAC 差量更新）；
- **便携模式**：也可直接双击 `flashdesk.exe` 绿色运行；
- 主电脑填入中转地址并点击「**初始化主电脑（生成根密钥）**」，密钥固定保存到 `~/.flashdesk/root.key` 与 `config.json`；
- 在「**设置 → 身份与设备绑定**」点击「**复制一键部署命令**」在服务器安装中转，再生成绑定短码/二维码或 `.fdesk` 文件；
- 其它电脑直接把 `.fdesk` 拖入窗口（或粘贴 `fdesk://v2/...` 短码）即可绑定；
- 后续版本升级可在任意开发机配置 `flashdesk-release.local.json`（不入库）后运行 `flashdesk-release.exe publish --core <flashdesk.exe> --version <版本号>`，自动拉取线上基线算差量、根签名并直推中转节点（详见 [docs/AUTO_UPDATE_AND_INSTALLER.md](docs/AUTO_UPDATE_AND_INSTALLER.md) §七）。

### 3. 部署中转服务器

见 [deploy/README.md](deploy/README.md)：上传 `deploy-relay.sh` + 交叉编译产出的 `flashdesk-relay-linux-x86_64`，执行：
`sudo bash deploy-relay.sh --port 9442 --root-pubkey "<你的根公钥>"` 一键完成（BBR、systemd、`/var/lib/flashdesk` 状态目录，以及 `ufw` 放行 / `nftables` & `firewalld` 拦截检测）。

## 安全与隐私

- 仓库**不包含任何密钥与个人配置**：`*.fdesk`、`config.json`、`flashdesk.config.json`、`relay.toml`、`*.local.json`、`*.key`、`*.log`、`/releases/`、`/target` 与本地交叉编译二进制均已 gitignore；设备私钥仅存在于本机配置与 ProgramData 共享配置中。
- 中转服务器零信任：仅持根公钥与吊销列表，无法解密控制 / 画面 / 文件流量；更新清单强校验 Ed25519 签名与发布时间戳。
- 丢失设备可在主电脑「设置 → 已签发设备与远程吊销」中一键远程吊销并从列表删除，同时底层保留黑名单持续拦截旧凭证。

## 文档

- [AGENTS.md](AGENTS.md) — AI / 开发者薄入口（按需路由表、工具链硬约束、核心架构红线与最小验收入口）
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — 系统架构、工作区模块分工、网络拓扑与无 `D:` 盘工具链配置
- [docs/AUTO_UPDATE_AND_INSTALLER.md](docs/AUTO_UPDATE_AND_INSTALLER.md) — 安装包、轻量稳定基座、二进制差量自动更新与跨机发版 CLI
- [docs/TESTING.md](docs/TESTING.md) — 自动化测试、编译与打包审计、`--self-test`、`--link-bench` 基准解读与真机联调清单
- [docs/OPERATIONS.md](docs/OPERATIONS.md) — 日志设计、定期检查与备份
- [docs/PITFALLS.md](docs/PITFALLS.md) — 按领域/症状索引的历史踩坑与排错库（`#1–#29` + `#S1–#S11`）
- [docs/backlog.md](docs/backlog.md) — 已知遗留、可扩展方向与待拍板项
- [deploy/README.md](deploy/README.md) — Ubuntu 中转部署与运维
