# FlashDesk 工程踩坑与排错库

> 本文档是按需检索的排错参考库（当前版本见 [Cargo.toml](../Cargo.toml)，整合原 Pitfalls `#1–#24`、跨会话工程补坑 `#S1–#S11` 及后续新增踩坑 `#25–#29`）。
> **请先通过下方索引表定位对应编号，无需通读全文。** 2026-12-01 的早期阶段全景快照已冷归档于 [archive/PITFALLS_SUMMARY_2026-12-01.md](archive/PITFALLS_SUMMARY_2026-12-01.md)。

---

## 快速索引（按症状/领域定位）

| 领域 | 编号 | 核心症状 / 一句话结论 |
| :--- | :--- | :--- |
| **工具链与打包** | `#1` `#2` `#3` `#4` | 无提权装 MSVC 失败；中文路径炸 `dlltool`/`objdump`/`windres`；`openh264` 动态依赖 `libstdc++`；`deploy-relay.sh` 混入 CRLF |
| **发版与 UB** | `#13` `#23` `#28` | 多端未同步/文件占用；`windows 0.58` `.as_ptr()` 触发 Release LLVM `readonly` UB（已全仓清零）；共享 `CARGO_TARGET_DIR` 跨工作区 mtime 假缓存 |
| **安装与 OTA** | `#S1` `#S2` `#S3` | 卸载服务归属与自删转义；PE `.rsrc` 图标缺失与缓存刷新；OTA 切槽重启 `--agent` 但未重启已开托盘 GUI |
| **GUI/渲染/布局** | `#5` `#6` `#7` `#17` `#18` | 主线程 COM MTA 冲突 `RPC_E_CHANGED_MODE`；GUI 子系统黑框与输出捕获；Intel Vulkan `wgpu` 花屏撕裂；浅色主题与 egui 布局暗坑；小屏/高 DPI 溢出 |
| **输入/剪贴板/内存/窗** | `#21` `#S4` `#24` `#25` | `egui-winit` 吞 `Ctrl+C/V/X` 按下；锁键/7 个 Shift 符号/系统键缺失；每帧 `thread::scope` 致 NVIDIA GUI 进程 70KB/线程 OOM 闪退；工具栏拖动泄漏点击 & 子窗标题勿含 `"FlashDesk"` |
| **抓屏与编解码** | `#8` `#9` `#10` `#22` `#S5` | 双显卡/HDR DXGI 报错三层降级；沙箱隔离桌面 `0x80070005/6` 边界；静止黑屏/坏 MFT/异步死等；同线程碰 D3D 后 `SetThreadDesktop` 永久 `ACCESS_LOST`；测试虚拟屏误伤同机向日葵 |
| **服务与 UAC** | `#15` `#20` `#27` `#S6–#S9` | `SeTcbPrivilege`/`winlogon` 回退与 ToolHelp 判活；快速启动注销抢拉 `--agent` 拖慢关机；UAC 全链路切换防黑屏/粘键/`HDESK` 泄漏/假 UIPI 横幅；配置同步/固定目录/托盘免 UAC 停服/SYSTEM 用户目录 |
| **网络/流控/运维** | `#11` `#12` `#14` `#16` `#19` `#26` `#28` `#29` `#S10` `#S11` | 半开死连接路由；`tokio::select!` 取消安全破坏 Noise 流；5M 小水管关键帧风暴与 2s 排队；宿主机 `nftables`/`firewalld` 拦截；下载失败宿主静默丢错卡死 `DownloadMeta`；超大文件夹报 `early eof` 断开文件通道；OTA 切槽致 Windows 防火墙拦截 19444；时钟超前/debug 日志/IPv6；公开库敏感信息脱敏 |

---

## 一、工具链、编译打包、发版与编译器 UB

### 坑 #1：无管理员提权环境安装 VS Build Tools 必败
- **根因**：受限/自动化终端无 UAC 提权，`vs_BuildTools.exe` 退出码 `1602` (`0x80070642`)。
- **方案**：全量使用纯用户态 `stable-x86_64-pc-windows-gnu` + WinLibs 便携 MinGW-w64（放 `D:\Rust` 或无 `D:` 盘时用环境变量指向 `C:\Rust`，见 [ARCHITECTURE.md](ARCHITECTURE.md) §四）。**禁止改回 MSVC。**

### 坑 #2：中文工作区路径导致 MinGW `dlltool`/`objdump`/`windres` 报错
- **根因**：WinLibs MinGW 部分 Binutils 工具在 Windows 多字节路径下不兼容中文。
- **方案**：
  - [.cargo/config.toml](../.cargo/config.toml) 将 `target-dir` 映射至纯 ASCII 路径 `D:\Rust\target-flashdesk`；
  - 跑 `objdump.exe` 先 `Push-Location` 进输出目录再传相对路径 `.\flashdesk.exe`；
  - 各 crate 的 `build.rs` 先将 [assets/flashdesk.ico](../assets/flashdesk.ico) 复制到纯 ASCII 的 `OUT_DIR` 再调 `windres.exe`。

### 坑 #3：`openh264-sys2` 动态依赖 `libstdc++-6.dll` 且 `CXXSTDLIB_STATIC=1` 冲突
- **根因**：`openh264-sys2` 多次调用 `cc::Build::new()`，命令行静态修饰符覆盖冲突。
- **方案**：[.cargo/config.toml](../.cargo/config.toml) 设 `[env] CXXSTDLIB = ""`，由 [crates/desk-app/build.rs](../crates/desk-app/build.rs) 显式静态组链接 `-Wl,--start-group -l:libstdc++.a -l:libwinpthread.a -l:libgcc.a -l:libgcc_eh.a -lmingwex -lmsvcrt -lkernel32 -Wl,--end-group`。增删 C/C++ 依赖后必跑 `objdump -p` 确认零 MinGW DLL。

### 坑 #4：`deploy/deploy-relay.sh` 混入 CRLF (`\r\n`) 致 Ubuntu 报错
- **方案**：[.gitattributes](../.gitattributes) 锁定为 LF；每次改动后确认 `0x0D` 字节数为 `0` 并用 `bash -n` 校验。

### 坑 #13：发版文件占用锁与“只更新了一端”失效假象
- **现象**：覆盖运行中的 `flashdesk.exe` 报文件被占用；或只升级主控端漏升级被控端/中转端导致协议、抓屏、流控修复不生效。
- **方案**：安装版统一走 `flashdesk-release publish` OTA 切槽（自动避开远控并免重装服务）；便携模式更新前先彻底退出旧进程（或改名 `.running-old` 再 `--restart-service`）。中转端路由/缓冲改动须同步更新 Ubuntu `/opt/flashdesk/flashdesk-relay` 并重启 systemd。

### 坑 #23：`windows` 0.58 用 `.as_ptr()` 传写入缓冲区引发 Release LLVM `readonly` UB
- **现象**：Debug 单测全绿，但 Release (`opt-level = 3`) 下 `GetKeyboardState` 恒读回 `(false, false, false)`。
- **根因**：`windows` 0.58 部分封装拿 `&mut` 缓冲区，却把只读 `.as_ptr()` `transmute` 成 `*mut` 传给 Win32 写入，LLVM 认定栈缓冲区未被写入而常量折叠为 0；另发现 `[u8; N]`（对齐 1）强转 `&SERVICE_STATUS_PROCESS`（对齐 4）的对齐 UB。
- **方案（已全仓清零）**：
  - `desk-app`：`GetKeyboardState`（[input/win_input.rs](../crates/desk-app/src/input/win_input.rs)）及 `GetVolumeInformationW` / `GetWindowTextW` / `QueryServiceStatusEx`（[win32_raw.rs](../crates/desk-app/src/win32_raw.rs)）改自定义 `*mut` FFI；
  - `installer` 与 `flashdesk-uninstall`（`1e5e580` 补齐）：`QueryServiceStatusEx` 与 `SHGetFolderPathW` 已统一抽入 [crates/base-common/src/lib.rs](../crates/base-common/src/lib.rs) 的 `query_service_current_state` 与 `shell_folder_path` 用 `*mut` 声明修复。
- **红线**：调用写调用方缓冲区的 Win32 API 前先查 `windows` crate 源码，凡用 `.as_ptr()` 的一律手写 `*mut` FFI，且 FFI 缓冲区测试必跑 `cargo test --release`。

### 坑 #S1–#S3：安装卸载归属、PE 图标缓存与 OTA 双端版本错配
- **#S1（安装/卸载服务归属与延时自删）**：卸载器必须校验 `FlashDeskService` 镜像路径归属防误伤异路径服务（安装器按目录精准结束进程，仅在勾选安装服务时接管全局服务），延时清理自删命令须严格转义含空格路径。
- **#S2（PE `.rsrc` 图标与桌面刷新）**：5 个 Windows GUI/基座发布 EXE（`flashdesk.exe`、`flashdesk-svc.exe`、`flashdesk-launcher.exe`、`flashdesk-uninstall.exe`、`flashdesk-setup-stub.exe`/`FlashDesk-Setup.exe`）需通过对应 crate 的 `build.rs` 嵌入 `.rsrc` 图标（`flashdesk-release.exe` 与 `flashdesk-relay.exe` 为 CLI 程序，无 `build.rs`，只审计零 MinGW DLL）；创建 `.lnk` 后调 `SetIconLocation(..., 0)` + `SHChangeNotify(SHCNE_ASSOCCHANGED)` 刷新缓存。
- **#S3（OTA 切槽不自动强杀已开托盘 GUI & 版本号对齐）**：系统服务 OTA 切槽只自动重启 `--agent`，常驻托盘的旧版 GUI 仍停留在旧版本槽，直到用户点「立即重启更新」或彻底退出重开；排查双端问题先核对主页「本机」卡片的「软件版本」（或设置页「核心版本」）。`build-setup --version` 与 `publish --version` 须手动与 [Cargo.toml](../Cargo.toml) 对齐。

---

## 二、Windows GUI、渲染、输入、剪贴板与内存

### 坑 #5：主线程初始化 Media Foundation 触发 `OleInitialize failed (RPC_E_CHANGED_MODE)`
- **根因**：`winit` 要求主线程 COM STA，而 Media Foundation 设 COM MTA。
- **方案**：[codec/mod.rs](../crates/desk-app/src/codec/mod.rs) 的 `probe_capabilities()` 强制在独立短线程 `flashdesk-codec-probe` 执行；安装器 `IShellLinkW` 同样隔离到短生命周期 STA 线程。

### 坑 #6：`windows_subsystem = "windows"` 下的 CLI 输出与崩溃兜底
- **方案**（[main.rs](../crates/desk-app/src/main.rs)）：入口先判断带 CLI 参数且 `STD_OUTPUT_HANDLE` 无有效句柄才 `AttachConsole`（保护管道）；仅纯 GUI 分支挂 `MessageBoxW` 兜底（严禁挂 `--service`/`--agent`/`--self-test`）。PowerShell 调用 GUI 程序须加 `| Out-String` 或 `Start-Process -Wait`。

### 坑 #7：`wgpu` + Intel 核显 Vulkan 整窗黑白色块撕裂与断开后闪烁
- **根因**：Intel Vulkan 驱动报 `Unrecognized present mode 1000361000`。
- **方案**：`desk-app` 与 `installer` 的 `eframe` 固定 `features = ["default_fonts", "glow"]`（OpenGL），**严禁切回 `wgpu`**。

### 坑 #17：浅色主题撞色、每帧查系统状态与 `egui 0.31` 布局暗坑
- **方案**：[ui/theme.rs](../crates/desk-app/src/ui/theme.rs) 强制暗色主题（Light 同覆写）+ 微软雅黑常规/粗体；[ui/sysinfo.rs](../crates/desk-app/src/ui/sysinfo.rs) 后台线程每 2s 刷新系统/服务/VDD/IP 快照（防火墙状态节流为每 20s 复查并支持操作后即时唤醒），**UI 线程禁止同步调用 SCM/SetupAPI/网卡枚举**；文本框失焦或回车才落盘。
- **`egui 0.31` 避坑**：`popup_below_widget` 需套 `ui.vertical`；自适应 `Area` 折行用 `Label::extend()`；`Grid` 用 `add_sized`；`right_to_left` 固定徽标与 `✕ ✓ ⬆` 符号（微软雅黑缺字）用 painter 绘制；顶层右对齐先套 `ui.horizontal`。

### 坑 #18：低分辨率（1366×768）与高 DPI 缩放下窗口伸出屏幕、列撑爆
- **方案**：[ui/screen.rs](../crates/desk-app/src/ui/screen.rs) 读显示器工作区 `rcWork` 缩放居中，最小尺寸降至 `640×440`；行内控件先排右侧再让左侧换行/省略；浮窗用 `constrain_to` 避让顶部工具栏；1:1 模式配常显滚动条。新增控件须在 640×440 下检查勿撑爆列宽。

### 坑 #21 & #S4：`egui-winit` 吞掉剪贴板快捷键按下 & 缺失锁键/Shift 符号/系统键
- **根因**：`egui-winit 0.31` 对 `Ctrl+C/X/V`（及 `Ctrl/Shift+Insert`、`Shift+Delete`）吞掉 `Event::Key` 按下只发 `Copy/Cut/Paste`（无文字图片粘贴时连 `Paste` 都不发），松开却照发 `Event::Key`；且 `egui::Key` 缺 `CapsLock/NumLock/ScrollLock/PrintScreen/Pause` 及 7 个 Shift 符号分支。
- **方案**：[ui/remote_view.rs](../crates/desk-app/src/ui/remote_view.rs) `KeyForwarder` 结合 `GetKeyState` + `GetAsyncKeyState` 补发被吞按下、补齐 7 个 Shift 符号与 `physical_key` 回退、用 `WH_GETMESSAGE` 捕获特殊系统键；[protocol/src/session.rs](../crates/protocol/src/session.rs) 末尾追加 `InputEvent::SyncLockKeys`；升级 `egui`/`eframe` 后必核对 `egui_swallows_press` 并跑 `ui::remote_view::tests`。

### 坑 #24：远控约 1 小时主控端静默闪退（每帧建线程在 NVIDIA GUI 进程漏 ~70 KB/线程）
- **根因**：像素转换每帧 `std::thread::scope` 建最多 7 个线程（~400/s），在 NVIDIA GUI 进程中每线程泄漏 ~70 KB，55 分钟涨至 43 GB 后 `rust_oom` 调 `__fastfail(7)`（`0xc0000409`）绕过 panic 钩子且 GUI 无 stderr 静默消失。
- **方案**：[codec/mod.rs](../crates/desk-app/src/codec/mod.rs) 改为常驻 `rayon` 线程池 `convert_pool()`；[main.rs](../crates/desk-app/src/main.rs) 无 stderr 时重定向至日志文件；日志每分钟记录 `viewer memory`，且轮转改为不先删 `.old` 防 launcher 继承句柄丢备份。**红线：每帧/高频路径严禁新建线程。**

### 坑 #25（v0.1.9，`8ccb590`）：悬浮工具栏拖动泄漏点击 & 独立文件传输子窗标题/图标/超时污染
- **要点**：
  1. 独立非置顶原生文件传输窗口标题为 `"文件传输 — {peer_name}"`，**严禁包含 `"FlashDesk"`**，否则 `tray::find_main_window_hwnd` 会误把子窗当主窗唤起；子窗图标必须用 `OnceLock<Arc<IconData>>` 复用，禁止每帧重建。
  2. 通过 Win32 `foreground_window_kind()`（走 `win32_raw::window_text`）消除切子窗时的 1 帧键盘泄漏；`render_toolbar_area` 须先于 `CentralPanel` 执行并用 `remote_buttons_down` 位图阻断拖动泄漏与卡左键（含 `WindowFocused(false)` 失焦自动释键，见 `91247c1`）。
  3. [client_manager.rs](../crates/desk-app/src/transfer/client_manager.rs) 用独立读协程 `SafeFileReader` 包装 `NoiseReader`，**禁止把 `NoiseReader::recv_msg()` 放进 `tokio::time::timeout`**；`CreateDirReq`/`ScanDirTreeReq` 3 秒超时后必须直接丢弃旧隧道重连干净通道并缓存旧版兼容标志。

---

## 三、抓屏、虚拟屏与编解码

### 坑 #8：双显卡、HDR 与虚拟屏下 `IDXGIOutput1::DuplicateOutput` 报错
- **方案**（[capture/dxgi.rs](../crates/desk-app/src/capture/dxgi.rs)）：三层降级 `IDXGIOutput5::DuplicateOutput1 (BGRA8_UNORM)` → `IDXGIOutput1::DuplicateOutput` → `GdiSingleCapturer`（`BitBlt(SRCCOPY | CAPTUREBLT)` + 光标叠绘）；分辨率变化自动重建编码器。

### 坑 #9：AI 沙箱隔离桌面抓屏返回 `0x80070005` / `0x80070006` 是正常安全边界
- **方案**：严禁尝试穿透沙箱桌面。[main.rs](../crates/desk-app/src/main.rs) `--self-test` 遇上述错误自动退回 1080p 合成帧测编解码闭环；`desktop_switch_e2e` 只能在普通交互桌面运行。

### 坑 #10：静止桌面永久黑屏、坏 MFT 与异步 Media Foundation 死等
- **方案**：[mf_common.rs](../crates/desk-app/src/codec/mf_common.rs) 统一带超时的 `poll_event_until`（禁无超时 `GetEvent`）；[codec/mod.rs](../crates/desk-app/src/codec/mod.rs) 用 640×360 真实帧试编出流探活；[host_session.rs](../crates/desk-app/src/net/host_session.rs) 启动/切屏预热多帧 + 1s 保活刷新，H.264 连续 3 次报错运行时热切 `OpenH264-SW`。

### 坑 #22：已碰 D3D/DXGI 的线程 `SetThreadDesktop` 换桌面后永远 `ACCESS_LOST`（锁屏解锁冻屏）
- **根因**：同一线程创建过 D3D/DXGI 后切桌面，哪怕原地销毁重建 DXGI 也恒返 `0x887A0026`。
- **方案**：agent 模式通过 [capture/mod.rs](../crates/desk-app/src/capture/mod.rs) `DesktopBoundCapturer` 检测输入桌面变化，**彻底销毁旧抓屏线程、起新线程先 `SetThreadDesktop` 再碰 D3D**；`DxgiSingleCapturer::rebuild()` 禁止切桌面；单屏 500ms 无首帧用 GDI 快照/黑帧垫底防熄屏无限「正在连接」。改动后必在交互桌面跑 `desktop_switch_e2e`（见 [TESTING.md](TESTING.md) §1）。

### 坑 #S5：测试虚拟屏误伤同机向日葵与系统电源策略
- **教训**：曾因未备份改写外部软件配置、未还原 `powercfg` 熄屏超时、残留 `Parsec VDD` 驱动包引发同机向日葵黑屏与 DWM 崩溃。**红线：安装器绝不默认装 VDD；测试不修改或测完即还原宿主机状态。**

---

## 四、Windows SYSTEM 服务、权限隔离与 UAC 切换

### 坑 #15：安装服务后反而连不上 / 锁屏 UAC 无效（三层叠加）
- **根因**：① 未启 `SeTcbPrivilege` 且域管/EDR 拦截 `SetTokenInformation(TokenSessionId)` 报 `0x80070005`，`--agent` 从未拉起；② GUI 盲信 SCM `Running` 拒接入站且不绑 19444；③ `winlogon` 令牌拉起的 agent 继承严格 DACL，标准用户 `OpenProcess` 判活失败。
- **方案**：`win_service.rs` 与 `flashdesk_svc.rs` 显式启 `SeTcbPrivilege` 并提供同会话 `winlogon.exe` 主令牌回退；[service/health.rs](../crates/desk-app/src/service/health.rs) 用 `agent.status.json` 3s 心跳 + `CreateToolhelp32Snapshot` 判活，作为 GUI 让权与 19444 端口归属唯一依据；`local_lan_ip()` 改 `GetAdaptersAddresses` 过滤 Clash fake-ip `198.18.0.0/15`；日志改 append + 共享写 + 8 MiB `.old` 轮转。

### 坑 #20：Windows 混合快速启动关机极慢（服务在注销阶段抢拉 `--agent`）
- **根因**：混合快速启动注销 Session 1 后直接休眠内核，不发 `SERVICE_CONTROL_SHUTDOWN`；服务忽略 `WTS_SESSION_LOGOFF`/`PBT_APMSUSPEND` 反复抢拉 `--agent`，GUI/托盘未处理 `WM_ENDSESSION` 阻塞于停服等待。
- **方案**：[base-common](../crates/base-common/src/lib.rs) 抽取纯状态机 `classify_session_change` / `decide_console_agent_action`（刻意放行 `WTS_SESSION_LOCK`）；服务订阅 `PRESHUTDOWN | POWEREVENT | SESSIONCHANGE` + Win32 Event 秒醒；`--agent` 建隐藏顶层工具窗（非 `HWND_MESSAGE`）监听 `WM_ENDSESSION`；GUI/托盘收 `WM_ENDSESSION` 直接 `process::exit(0)`，严禁在关机路径调 `stop_service_for_app_exit()`。

### 坑 #27（v0.1.10–v0.1.11，`912b80d` / `91247c1` / `1e5e580`）：UAC `Default ↔ Winlogon` 全链路切换隐患（黑屏、粘键、`HDESK` 泄漏与配置不同步）
- **集中根治的典型坑点**：
  1. **黑屏与静默降级 GDI**：`Winlogon → Default` 切换期 DXGI 瞬时失败时直接穿透进 `SingleCapturer` 永久降级 GDI，或 `rebuild()` 不清 `last_bgra` 吐旧帧、多屏 `CompositeCapturer` 吞 `Reacquired` / 发黑画布、`host_session` 重建先新建再 Drop 旧 capturer 致 DXGI 重叠 → 已全面修正重试、释放顺序与首帧宽限。
  2. **输入粘键与 `HDESK` 泄漏**：`sync_thread_to_input_desktop()` 吞错无重试致 UAC 切换期丢 `KEYUP`/`MOUSEUP`；切桌面后不重同步锁键；`service/desktop.rs` 在 `SetThreadDesktop(h)` 后立刻 `CloseDesktop(h)` 必报 `ERROR_BUSY` 导致每次切桌面泄漏 `HDESK` → 改为保存旧句柄、切走后再关，且切换期重同步锁键与失败重试。
  3. **假 UIPI 横幅与剪贴板游离线程**：SYSTEM 模式 UAC 50ms 切换期单次 `SendInput == 0` 曾永久挂黄色 UIPI 警告；收到远程剪贴板每次 `thread::spawn` 且 UAC 停留 >0.5s 丢弃 → 已改单常驻重试 worker（60s 窗口 + 最新一代覆盖）与 UIPI 瞬态过滤/清除。
  4. **权限与配置同步盲区**：`service_config_matches` 漏比对 `revoked_device_ids` / `direct_listen_port` / `auto_vdd_on_headless`，且普通 GUI 无法写 UAC 创建的 `ProgramData\config.json` 静默吞错 → 通过 `SHARED_CONFIG_WRITABLE_SDDL` 授交互用户写权并补全比对、提权 CLI 落盘日志与退出码校验（`interpret_elevated_exit_code`）。

### 坑 #S6–#S9：配置同步、身份目录、托盘停服与 SYSTEM 用户快捷目录
- **#S6（配置不同步致在线超时）**：仅当 `service_config_matches()` 与 `agent_healthy()` 同为真时 GUI 才让权；保存配置自动静默同步。
- **#S7（固定配置路径与托盘单例）**：配置与 `root.key` 固定存 `%USERPROFILE%\.flashdesk\`，严禁空配置覆写 `ProgramData`；`Local\FlashDeskGuiSingleInstance` 单例互斥并兼容高完整性防护。
- **#S8（托盘退出免 UAC 停服）**：通过 `SERVICE_INTERACTIVE_CONTROL_SDDL` 仅授交互用户（`IU`）启停权，区分「手动退出停服」与「OTA 重启不停服」。
- **#S9（SYSTEM 下快捷目录与盘符卡顿）**：[transfer/mod.rs](../crates/desk-app/src/transfer/mod.rs) 遇 `WinLocalSystemSid` 通过 `WTSQueryUserToken` / `explorer.exe` 模拟令牌查交互用户桌面/文档/下载（屏蔽 `systemprofile`），枚举盘符启 `SEM_FAILCRITICALERRORS`，并对网络盘/光驱/`A:`/`B:` 软驱跳过 `GetVolumeInformationW` 卷标查询；`egui::Id` 加序号与名称盐防路径重定向冲突。

---

## 五、网络中转、并发、流控、传输与运维防火墙

### 坑 #11：半开死连接路由与阻塞退出（只能连一次）
- **方案**：中转端 [state.rs](../crates/relay-server/src/state.rs) 必须 `.rev().find(|e| e.accept_incoming)` 路由给最新连接，`PRESENCE_IDLE_TIMEOUT = 25s`；客户端 Noise 握手统一 `10s` 超时，退出用 `spawn_blocking` + `Notify` + `abort()` 并等待关键任务退出。

### 坑 #14：`tokio::select!` 中直接等待 `read_frame`/`NoiseReader::recv_msg` 破坏加密流
- **根因**：`read_frame` 两次 `read_exact`、`NoiseReader::recv_msg` 递进 `recv_nonce`，**均非 cancel-safe**；在 `select!` 中被键鼠/心跳抢占 drop 后半帧字节丢失、nonce 永久错位。
- **红线**：复用连接的循环中所有 `read_frame` / `recv_msg` 必须独占放入后台 reader task 经 `mpsc::channel` 转递，严禁直接塞进 `tokio::select!` 或 `tokio::time::timeout`（一次性握手或单次请求用 `timeout` 时，超时后须立即丢弃连接不得复用）。

### 坑 #12 & #16：国内 5M 小水管 2 秒延迟（关键帧风暴 + 深缓冲 + MFT 憋帧）
- **方案**：抓屏前背压（`video_tx.capacity() == 0` + `FlowController::can_send`，编码阶段 `blocking_send` 保证已编码帧永不丢）+ 视频连接反向 `FrameAck`（AIMD 100ms 排队预算 + ABR，新默认上限 `4000 kbps`，支持 1080p/720p 分辨率上限）+ 主控解码不丢帧且批量只转最新帧 + 变化后补 3 个冲刷帧 + `timing.rs` 自学习等待 + 两级流水线 + 中转交互隧道 `32 KB` + `TCP_NOTSENT_LOWAT = 16 KB`（File 隧道拷贝缓冲与 `UpdateChannel` 下载分块上限为 512 KB）。改动后必跑 `--link-bench`。

### 坑 #26（v0.1.9，`41ea2ba`）：下载被独占锁定的文件时宿主静默丢错，客户端永久卡死在 `DownloadMeta`
- **根因**：宿主打开/读取待下载文件失败时未向客户端回传错误帧，客户端无限阻塞等待 `DownloadMeta` 且取消按钮失效。
- **方案**：[host_handler.rs](../crates/desk-app/src/transfer/host_handler.rs) 任何打开/中途读错误即时回错并保持通道干净可复用；[client_manager.rs](../crates/desk-app/src/transfer/client_manager.rs) 在等待 `DownloadMeta` 时响应取消与超时。

### 坑 #19（已同步 `1ee13ae`/`1c2b656`）：云服务器原生 `nftables` / `firewalld` 拦截中转端口
- **现象**：云安全组已放行、未装 `ufw`，但外机连中转秒回 TCP `RST`（仅白名单 IP 可通）。
- **现状与方案**：[deploy/deploy-relay.sh](../deploy/deploy-relay.sh) 已内置 `nft list ruleset` 检测（按链扫描 `input` hook 的 `policy drop` 或 `reject`/`drop` 规则，不会因仅含 Docker `nat`/`forward` 规则误报）：若检测到 `firewalld` 或手写 `nftables` 拦截，脚本会在确认服务后输出精准手动登记命令并以非零退出码提醒；热插规则必在 `reject` 之前，持久化改 `/etc/nftables.conf` 后只用 `sudo nft -c -f` 校验，**严禁在跑 Docker 的宿主机上 `flush ruleset` 或整表重载 `nftables`**。

### 坑 #28（v0.1.11–v0.1.12，`1e5e580`/`652cca1`）：OTA 切槽换路径后 Windows 防火墙拦截 TCP 19444 直连 & 多工作区 `CARGO_TARGET_DIR` mtime 假缓存
- **Windows 防火墙**：旧规则绑死具体 `versions\<old>\flashdesk-core.exe` 路径，OTA 升版换槽后局域网直连失效。现已通过 [base-common](../crates/base-common/src/lib.rs) 统一维护按端口放行的入站规则 `FlashDesk Direct TCP`，安装器、服务、切槽更新以及 GUI 开启直连/改端口时自动幂等重写规则（详见 [AUTO_UPDATE_AND_INSTALLER.md](AUTO_UPDATE_AND_INSTALLER.md)）。
- **共享 `CARGO_TARGET_DIR` 假缓存**：同机多个 checkout 共用 `target-flashdesk` 时，Cargo 可能因另一目录编译时间戳更新而跳过重编导致测试跑出旧二进制。切换工作区发现异样时先 `cargo clean -p <workspace crates>`。

### 坑 #29：下载几万个文件的文件夹，文件通道直接断开（`early eof`）
- **根因**：目录清单作为一条消息发送，超过 `MAX_FRAME_LEN`（16 MiB）时 `send_msg` 报错，被控端随即结束整个文件会话。中文名每字占 3 字节，路径又重复三次，实测 1.7 万个长中文名文件就会触发。
- **方案**：[transfer/mod.rs](../crates/desk-app/src/transfer/mod.rs) 扫描时累计消息体积，超限立即返回 `DIR_TREE_TOO_LARGE`；主控端收到后在同一条通道上改为逐个目录列出。单个目录自身超限则只报错，不断通道。
- **注意**：主控端按这段文字识别超限，两端必须共用 `DIR_TREE_TOO_LARGE` 常量，改了文字，新旧版本之间就不会自动改用逐个目录列出。

### 坑 #S10 & #S11：公网运维 3 暗坑 & 公开库防泄露红线
- **#S10（运维排查）**：① `DeviceCert::verify` 校验 `issued_at <= now + 300`，云服时钟慢会拒新签证书（先查 NTP）；② 中转服握手超时/接单超时打在 `debug!` 级别，排障需临时给 systemd 设 `RUST_LOG=debug`；③ 中转走纯 TCP 不读系统 HTTP/SOCKS 代理，配域名勿加 `AAAA`（IPv6）且 Cloudflare 必开灰云（仅 DNS）。
- **#S11（公开仓库红线）**：单测夹具与文档严禁写入真实公网 IP（一律用 RFC 5737 `203.0.113.10`）、真实机器名、本机绝对路径与私钥凭据；发版前 `flashdesk-release.local.json` 保持 gitignored 且 `relays` 只能写 `host:port`（禁带 `http://`）。
