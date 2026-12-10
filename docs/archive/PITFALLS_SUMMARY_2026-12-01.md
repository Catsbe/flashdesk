> **[历史冷归档 · 只读]** 本文为 `2026-12-01`（截至 `v0.1.8`）的阶段性全景踩坑汇总快照，已停止维护。现行工程排错与最新避坑记录请查阅 [../PITFALLS.md](../PITFALLS.md)，当前架构请查阅 [../ARCHITECTURE.md](../ARCHITECTURE.md)。

# FlashDesk 项目全景踩坑汇总（2026-11-22 ~ 2026-12-01）

> **整理日期**：2026-12-01  
> **适用版本**：`v0.1.0` → `v0.1.8`（基座 `v1.0.0`，最新主干 `216e8a6`）  
> **整理范围**：综合项目架构与排错文档（[ARCHITECTURE_AND_PITFALLS.md](ARCHITECTURE_AND_PITFALLS.md)、[AUTO_UPDATE_AND_INSTALLER.md](AUTO_UPDATE_AND_INSTALLER.md)、[TESTING.md](TESTING.md)）、主干全部 `24` 笔 Git 提交历史、本机 `9` 个核心开发/排障/发版会话，以及 `my-agent-brain/lessons/` 专题复盘。（注：`2026-11-29 ~ 11-30` 在其他主机/虚拟机完成的锁屏终修、UB 全仓扫描与内存泄漏定位，已依据 Git 提交明细与技术文档完整补齐。）

---

## 一、全景概览

**FlashDesk** 是一套自建不限速、60fps 的全栈 Rust Windows 远程桌面系统（含 `protocol`、`relay-server`、`base-common`、`base-runtime`、`desk-app`、`release-tool`、`installer` 共 7 个 workspace crate）。项目自 `2026-11-22` 立项起历时 10 天完成从原型开发、弱网流控重构、SYSTEM 服务与安装热更新体系建设，到 `v0.1.8` 稳定版 OTA 发版。

本次整理共归档 **36 项核心踩坑**，由两部分构成：
- **24 条正式编号工程坑（`#1`–`#24`）**：已沉淀在架构文档与红线中的系统性缺陷及根因方案；
- **12 项跨会话实战补坑（`#S1`–`#S12`）**：散落于多次真机排查、交互改版、运维排障、安全审计与 AI 协作方法论中的隐性陷阱。

### 1.1 踩坑分类分布统计

| 分类维度 | 正式 Pitfall 编号 | 跨会话实战补坑 | 核心痛点摘要 |
| :--- | :--- | :--- | :--- |
| **工具链、编译打包与编译器 UB** | `#1` `#2` `#3` `#4` `#13` `#23` | `#S1` `#S2` `#S3` | 无提权 MSVC 失败、中文路径报错、C++ 静态链接冲突、Release `.as_ptr()` LLVM UB、安装卸载归属与图标缓存、OTA 只重拉代理不重拉 GUI |
| **Windows GUI、渲染、内存与输入** | `#5` `#6` `#7` `#17` `#18` `#21` `#24` | `#S4` | COM 模型冲突闪退、Intel Vulkan 撕裂花屏、egui 布局/浅色主题陷阱、剪贴板快捷键按下被吞、特殊键与锁键丢失、每帧建线程导致 70 KB/线程泄漏闪退 |
| **抓屏、虚拟屏与编解码** | `#8` `#9` `#10` `#22` | `#S5` | 双显卡跨适配器与 HDR 失败、沙箱隔离桌面边界、MFT 憋帧与坏编码器、同线程切桌面致 DXGI 永久 `ACCESS_LOST`、折腾虚拟屏误伤同机向日葵 |
| **Windows SYSTEM 服务与权限隔离** | `#15` `#20` | `#S6` `#S7` `#S8` `#S9` | `SeTcbPrivilege`/`winlogon` 令牌回退与 DACL 阻断、配置不同步静默拒单、换目录运行丢身份、托盘退出不关服务、快速启动关机抢拉代理卡顿、`SYSTEM` 账户缺失个人快捷目录 |
| **网络中转、并发、流控与运维安全** | `#11` `#12` `#14` `#16` `#19` | `#S10` `#S11` | `tokio::select!` 取消安全破坏 Noise 流、半开死连接路由、5M 小水管关键帧风暴与深缓冲延迟、宿主机原生 `nftables` 白名单静默 RST、公开库硬编码泄露与历史重写 |
| **协议演进与工程验证方法论** | — | `#S12` | `bincode` 变体序号锁定、Debug 掩盖 Release UB、缺乏对照测试导致空转、交叉审查策略与 AI 协作规则迭代 |

---

### 1.2 版本与关键事件演进时间线（2026-11-22 ~ 12-01）

| 日期 | 版本 / 提交节点 | 核心交付与暴露的关键踩坑 |
| :--- | :--- | :--- |
| **11-22** | 立项与 M1–M3 原型 | 经 `/grill-me` 敲定纯自建中转（不做 P2P）+ Rust 全栈；踩坑 `#1`（改 GNU）、`#2`（`D:\Rust` 避中文路径）、`#3`（`openh264-sys2` 静态组链接）、`#4`（LF 脚本）、`#9`（沙箱桌面退回合成帧）。 |
| **11-23** | `v0.1.0` (`3736215` ~ `c7ea673`) | 解决双击闪退（`#5` `#6`）、双显卡 DXGI/GDI 三层降级（`#8`）、切 `glow` 救回 Vulkan 花屏（`#7`）、MFT 超时与首帧预热（`#10`）；揪出 Tokio `select!` 取消安全大坑（`#14`）、重连半开连接（`#11`）、SYSTEM 服务三层权限链（`#15`）及 5M 小水管流控重构（`#12` `#16`）。 |
| **11-24** | 界面重构与公网联调 (`aaec2e9` ~ `514e335`) | 修复浅色主题撞色与每帧查系统状态（`#17`）、1366×768 小屏与高 DPI 溢出（`#18`）；外机连不上排查出宿主机 `nftables` 白名单放行规则（`#19` `#S10`），默认端口改 `9442` 并移除默认海外节点。 |
| **11-25** | 体验打磨与安全体系 (`211e012` ~ `1bc6729`) | 修复折腾虚拟屏误伤同机向日葵与电源策略（`#S5`）；修复服务配置不同步静默拒单（`#S6`）；配置与 `root.key` 固定至 `%USERPROFILE%\.flashdesk\`，引入 `fdesk://v2/` 与二维码（`#S7`）；新增托盘驻留、GUI 单例互斥（`#S7`）及 HUD 收起；启动安装器与自动更新架构设计。 |
| **11-26** | `v0.1.1` (`1272832` ~ `31f141b`) | 落地单文件安装包、`base-runtime` 冻结基座、`FLDP` 差量热更新、PE `.rsrc` 图标与托盘退出免 UAC 停服（`#S1` `#S2` `#S8`）；发现并彻底修复笔记本快速启动关机极慢 Bug（`#20`）；排查发现公开库泄露公网 IP 与本地路径，执行历史重写抹除（`#S11`）。 |
| **11-27** | `v0.1.2` / `v0.1.3` (`d1e074c` ~ `defae84`) | 修复 `egui-winit` 吞掉 `Ctrl+C/V/X` 按下事件致剪贴板快捷键失效（`#21`）；修复 `SYSTEM` 服务账户找不到交互用户桌面/文档/下载目录及盘符卡顿（`#S9`）。 |
| **11-28** | `v0.1.4` → `v0.1.6` (`7a2e392` ~ `d569a14`) | 补齐锁键同步、7 个 Shift 符号与 `WH_GETMESSAGE` 钩子（`#S4`）；经历 `v0.1.4`/`v0.1.5` 开大写关不掉及完全失效，定位 `windows-0.58.0` `GetKeyboardState` `.as_ptr()` 触发 LLVM Release `readonly` UB（`#23`），同时踩中 OTA 未重启已开 GUI 的版本错配假象（`#S3`）；启动锁屏冻屏问题初查。 |
| **11-29** | 修复推进 (`768cd4e` ~ `db0562b`) | 彻底定位锁屏解锁冻屏：同一线程触碰 D3D 后 `SetThreadDesktop` 导致 DXGI 永久 `ACCESS_LOST`（`#22`）；全仓审计替换同类 `windows-rs` `.as_ptr()` UB 与结构体对齐 UB（`#23`）；定位主控端 1 小时内存暴涨至 43 GB 闪退元凶为每帧 `thread::scope` 泄漏 70 KB/线程，改常驻 rayon 池（`#24`）。 |
| **11-30** | `v0.1.8` (`6d4741d` ~ `216e8a6`) | 补全交叉审查建议（修复 launcher 继承句柄下日志轮转丢备份、并发真实性校验），升版 `0.1.8`，用户主控端真机 10 分钟实测内存稳定在 252–266 MB（`#24`）。 |
| **12-01** | `v0.1.8` 打包与 OTA 发版 | 清理本地遗留 `0.1.7` 版本号冲突，构建 `FlashDesk-Setup.exe` 并签名推送 `0.1.8` 差量补丁（`0.1.7 -> 0.1.8` 仅 455 KB）至中转节点，完成全项目踩坑总结文档。 |

---

### 1.3 最具代表性的 Top 6 硬核大坑

1. **Tokio `select!` 取消安全破坏把 Noise 加密流打坏（`#14`）**：`read_frame` 两次 `read_exact` 与 `NoiseReader::recv_msg` 的递进 `recv_nonce` 均非 cancel-safe，直接塞进 `tokio::select!` 后，只要主控一动鼠标就被 `cmd_rx` 抢先中断并丢弃半帧 TCP 字节，导致帧长度与加密 nonce 瞬间错位、键鼠失灵且静默假死。
2. **5M 小水管关键帧风暴 + 缓冲膨胀 + MFT 憋帧导致 2 秒延迟（`#16`）**：两头“编完/收完再丢、丢了补关键帧”在 5M 链路上引发 2K IDR 关键帧风暴；固定码率配合 512 KB 中转缓冲堆出 2 秒延迟；异步 MFT 提前返回憋帧等 1 秒保活、系统 15ms sleep tick 锁死 40fps。最终靠编码前背压、视频通道反向 `FrameAck` 流控与 ABR 压回 ~0.2 秒。
3. **每帧 `std::thread::scope` 建线程在 NVIDIA GUI 进程每个漏 70 KB，1 小时涨到 43 GB 静默闪退（`#24`）**：像素转换每帧创建最多 7 个短命线程（约 400 个/秒），在 RTX 5060 Ti 的 GUI 进程下每新建一个线程泄漏约 70 KB，55 分钟私有内存涨至 43 GB 后在 `rust_oom` 走 `__fastfail(7)`（`0xc0000409`）绕过 panic 钩子且因 GUI 无 stderr 静默退出。
4. **`windows-0.58.0` 用 `.as_ptr()` 传写入缓冲区触发 LLVM Release `readonly` UB，Debug 全绿 Release 恒读 0（`#23`）**：`windows` crate 封装把 `&mut [u8; 256]` 经 `.as_ptr()` 转 `*mut` 传给 `GetKeyboardState`，在 `opt-level = 3` 下 LLVM 将后续读取常量折叠为全 0，导致 Debug 单测全绿而生产包 `Caps Lock` 彻底失效，并顺带扫出全仓 4 处同类调用与对齐 UB。
5. **已碰 D3D/DXGI 的线程 `SetThreadDesktop` 换桌面后永远 `ACCESS_LOST`，锁屏解锁必冻屏（`#22`）**：Win32 限制同一线程在创建过 D3D/DXGI 对象后切换到其他桌面，即使重建复制对象也恒返 `0x887A0026`。必须通过 `DesktopBoundCapturer` 销毁旧线程、起新线程先挂桌面再碰 D3D，并做 `SwitchDesktop` 私有桌面端到端真测验证。
6. **Windows 混合快速启动不发 `SHUTDOWN`，Session 0 服务在注销阶段疯狂抢拉 `--agent` 拖慢关机（`#20`）**：笔记本混合关机先注销 Session 1 后直接休眠内核，根本不发 `SERVICE_CONTROL_SHUTDOWN`；服务忽略 `WTS_SESSION_LOGOFF` / `PBT_APMSUSPEND` 在 0–500ms 内反复重拉 `--agent` 触发硬件探测，同时 GUI/托盘不响应 `WM_ENDSESSION` 阻塞在退出钩子与停服等待上。

---

## 二、工具链、Rust 编译打包与编译器 UB 类

### 坑 #1（2026-11-22）：无管理员提权环境安装 VS Build Tools（MSVC）必败
- **现象**：尝试安装 `vs_BuildTools.exe` 获取 MSVC 链接器时，在非提权 UAC 环境下连续两次直接退出并返回错误码 `1602`（`0x80070642`）。
- **根因**：自动化/受限终端运行在无管理员提权环境，依赖 UAC 提权的系统级安装包无法完成部署。
- **方案**：全量切换至纯用户态工具链 `stable-x86_64-pc-windows-gnu` + 绿色便携版 WinLibs MinGW-w64，全部固定置于 `D:\Rust`（严禁写入系统盘 `~/.rustup` 或 `~/.cargo`），并在 [.cargo/config.toml](../.cargo/config.toml) 配置 GNU 链接器与 Linux `x86_64-unknown-linux-musl` 交叉链接器（`rust-lld.exe`）。无 `D:` 盘的机器使用纯 ASCII 目录（如 `C:\Rust`）配合环境变量覆盖，不改配置文件。

### 坑 #2（2026-11-22 & 11-26）：中文工作区路径导致 MinGW 工具链崩溃
- **现象**：仓库位于中文路径下时，MinGW `dlltool.exe` 构建原生导入库会崩溃；`objdump.exe` 传入带中文的绝对路径参数报 `No such file or directory`；`build.rs` 直接向 `windres.exe` 传中文路径的 `.ico` 同样失败。
- **根因**：WinLibs MinGW 部分 Binutils 工具在 Windows 多字节/宽字符路径解析上对非 ASCII 路径兼容性差。
- **方案**：
  - 在 [.cargo/config.toml](../.cargo/config.toml) 将 `target-dir` 强制映射到纯 ASCII 路径 `D:\Rust\target-flashdesk`，发布时再将产物复制回工作区 `target\release\`；
  - 审计 EXE 时先 `Push-Location` 进入输出目录再传相对路径（如 `.\flashdesk.exe`）；
  - 各 crate 的 `build.rs` 编译 PE 图标前，先将 [assets/flashdesk.ico](../assets/flashdesk.ico) 复制到纯 ASCII 的 `OUT_DIR` 再调用 `windres.exe`。

### 坑 #3（2026-11-22）：`openh264-sys2` 动态依赖 `libstdc++-6.dll` 且 `CXXSTDLIB_STATIC=1` 冲突
- **现象**：仅配 `-static-libgcc -static-libstdc++` 后产物依然动态依赖 `libstdc++-6.dll`，普通电脑双击报缺 DLL；强设 `CXXSTDLIB_STATIC="1"` 又因 `openh264-sys2` 内部调用了 4 次 `cc::Build::new()`，触发 rustc 报错 `overriding linking modifiers from command line is not supported`。
- **根因**：`cc` crate 自动发射的动态标准库链接参数无法被多个独立 `cc::Build` 共享静态修饰符覆盖。
- **方案**：在 [.cargo/config.toml](../.cargo/config.toml) 设置 `[env] CXXSTDLIB = ""` 禁止 `cc` 自动发射动态库链接参数，改由 [crates/desk-app/build.rs](../crates/desk-app/build.rs) 在 `windows + gnu` 下显式传递静态组链接（`-Wl,--start-group -l:libstdc++.a -l:libwinpthread.a -l:libgcc.a -l:libgcc_eh.a -lmingwex -lmsvcrt -lkernel32 -Wl,--end-group`）。每次改动 C/C++ 依赖后必须用 `objdump -p` 校验所有发布 EXE 零 MinGW DLL 依赖。

### 坑 #4（2026-11-22）：Linux 部署脚本混入 CRLF（`\r\n`）导致 Ubuntu 执行报错
- **现象**：Windows 编辑器改写 [deploy/deploy-relay.sh](../deploy/deploy-relay.sh) 若带入 `\r`，上传到 Ubuntu 运行报 `bash: $'\r': command not found`。
- **根因**：Windows 默认行尾 CRLF 被 Linux bash 解释为命令或参数的一部分。
- **方案**：在 [.gitattributes](../.gitattributes) 锁定部署脚本为 LF，并在每次修改后校验字节 `0x0D` 计数严格为 `0` 且通过 `D:\Git\bin\bash.exe -n` 静态语法检查。

### 坑 #13（2026-11-23）：发版时的进程文件锁与“只更新了一端”失效假象
- **现象**：直接复制覆盖 `target\release\flashdesk.exe` 时若程序或服务在运行，报「文件正被另一进程使用」；修复了抓屏、流控或路由后，若只更新主控端而漏掉被控端（或漏掉云端 `flashdesk-relay`），缺陷依旧复现。
- **方案**：更新前先关闭本机运行实例（服务模式下先改名为 `.running-old`、复制新文件再 `--restart-service`）；协议、抓屏与流控改动必须两端同步升级，中转路由与缓冲改动必须同步替换 `/opt/flashdesk/flashdesk-relay` 并重启 systemd 服务。

### 坑 #23（2026-11-28~29，v0.1.4~v0.1.6 & `4fc3f6d`）：`windows-0.58.0` 用只读指针传写入缓冲区引发 Release LLVM UB
- **现象**：`v0.1.4` 出现「开启 Caps Lock 有效、再按无法关闭」；`v0.1.5` 把主控端也改为调用 `windows::...::GetKeyboardState` 后，两侧锁键彻底失效，日志实测被控端硬件明明开着 `NumLock`，`GetKeyboardState` 却稳定读出 `(false, false, false)`。**最具迷惑性的是 Debug 模式单元测试全部通过。**
- **根因**：`windows-0.58.0` 生成的封装虽接受 `&mut [u8; 256]`，内部却写作 `core::mem::transmute(lpkeystate.as_ptr())`。`.as_ptr()` 来自共享借用（只读指针语义），传给操作系统写入栈缓冲区属于未定义行为（UB）。在 `opt-level = 3` 下，LLVM 认定栈数组 `[0u8; 256]` 未经任何可变指针写入，直接把后续读取常量折叠成 `0`；Debug（`opt-level = 0`）保留了真实内存读回，掩盖了问题。全仓排查还扫出 4 处同类 `.as_ptr()` 隐患：`GetVolumeInformationW`、`GetWindowTextW`、`QueryServiceStatusEx`、`SHGetFolderPathW`，以及将 `[u8; N]`（对齐 1）强转为 `&SERVICE_STATUS_PROCESS`（对齐 4）的独立对齐 UB。
- **方案**：
  - 在 [crates/desk-app/src/input/win_input.rs](../crates/desk-app/src/input/win_input.rs) 改用原生 `*mut u8` 声明的 `raw_get_keyboard_state` 并传 `as_mut_ptr()`，主控端 [remote_view.rs](../crates/desk-app/src/ui/remote_view.rs) 复用同一接口；
  - 新增 [crates/desk-app/src/win32_raw.rs](../crates/desk-app/src/win32_raw.rs) 统一接管核心程序里的 `GetVolumeInformationW`、`GetWindowTextW` 与 `QueryServiceStatusEx`（直接传入 `SERVICE_STATUS_PROCESS` 结构体，同步消除对齐 UB）；
  - 基座卸载器与安装器中当前实测可正常读回的同款两处调用按「基座几乎永不动」原则留作后续顺手替换，并在 [TESTING.md](TESTING.md) 与 [AGENTS.md](../AGENTS.md) 强制规定：涉及 Win32 FFI 缓冲区读写的测试必须加跑 `cargo test --release`。

### 会话实战补坑 #S1（2026-11-25，Session 04 `1272832`）：安装/卸载器服务归属误伤与延时自删参数转义
- **现象**：开发图形化安装器与独立卸载器时发现两点隐患：① 旧实现处理 `FlashDeskService` 时未严格核对服务镜像归属，可能误操作非当前安装路径的同名服务实例；② 卸载器在自身目录内删除自己时，延时清理命令行的路径引号/空格转义不当导致临时安装目录清理失败。
- **方案**：在 [crates/installer/src/main.rs](../crates/installer/src/main.rs) 与 [crates/base-runtime/src/bin/flashdesk_uninstall.rs](../crates/base-runtime/src/bin/flashdesk_uninstall.rs) 隔离服务归属校验，并修正命令行参数转义与直接目录清理，用 `--silent` 安装 → 启动器 `--self-test` → 静默卸载完整闭环验证安装目录清零。

### 会话实战补坑 #S2（2026-11-26，Session 05 `1272832`）：PE `.rsrc` 图标资源缺失与桌面快捷方式图标缓存不刷新
- **现象**：用户双击安装完成后反馈「快捷方式和任务管理器图标太难看，全是空白默认图标」。
- **根因**：此前各二进制未编译嵌入 Windows PE `.rsrc` `ICON` 资源段；创建 `.lnk` 快捷方式时也未指定图标索引与通知资源管理器刷新。
- **方案**：在 [crates/base-common/src/lib.rs](../crates/base-common/src/lib.rs) 用纯 Rust `build_app_icon_rgba`（4×4 超采样）统一生成图标并制作多分辨率 [assets/flashdesk.ico](../assets/flashdesk.ico)（16–256 px）；通过各 crate 的 `build.rs`（经纯 ASCII `OUT_DIR` 调 `windres.exe`）将图标链接进全部 7 个 EXE 与安装包；安装器创建 `.lnk` 时调用 `SetIconLocation(..., 0)` 并触发 `SHChangeNotify(SHCNE_ASSOCCHANGED, ...)` 立即刷新桌面图标。

### 会话实战补坑 #S3（2026-11-28 & 12-01，Session 07 / 09）：OTA 热更新只重启 `--agent` 不重启已开 GUI 的版本错配假象 + 多机版本号冲突
- **现象**：
  1. `2026-11-28` 排查 `v0.1.4` 大写锁问题时，受控端日志显示代理已经通过 OTA 切到了 `0.1.4`，但本地任务管理器里托盘常驻的 GUI 进程仍运行在 `versions\0.1.2\flashdesk-core.exe`（由于关窗口隐入托盘不会触发重启切换，且远端点击「更新」只让受控端拉包）。主/被控端任意一端没点横幅「立即重启更新」或彻底退出重开，就会产生「明明刚推完 OTA 却像完全没修」的假象。
  2. `2026-12-01` 拉取远端最新代码打包时，本地工作区存在未提交的 `0.1.7` 版本号改动与远端 `0c94520` 升版 `0.1.8` 发生冲突；且 [release-tool](../crates/release-tool/src/main.rs) 的 `build-setup --version` 不会自动读取 `Cargo.toml`，全靠命令行手填对齐。
- **方案与注意**：
  - 每次 OTA 升级涉及双端逻辑时，**主控与被控端都必须确认主页版本标签已切换到目标版本**（查看主控端本地是否还滞留在托盘旧版本槽）；
  - 打包前务必核对 [Cargo.toml](../Cargo.toml) 的 `workspace.package.version` 并将其同步传入 `build-setup --version` 与 `publish --version`；避免在本地未同步提交的前提下随手改版本号。

---

## 三、Windows GUI、图形渲染、内存泄漏与输入/剪贴板类

### 坑 #5（2026-11-23）：主线程提前初始化 Media Foundation 触发 `RPC_E_CHANGED_MODE` 双击闪退
- **现象**：首次双击 `flashdesk.exe` 窗口闪一下即关闭，stderr 抛出 `winit` panic：`OleInitialize failed! Result was: RPC_E_CHANGED_MODE`。
- **根因**：[main.rs](../crates/desk-app/src/main.rs) 在进入 `eframe::run_native` 前于主线程调用了 `probe_capabilities()`，触发 Media Foundation `CoInitializeEx(None, COINIT_MULTITHREADED)`（COM MTA）；而 `winit` 初始化窗口与拖拽支持时调用 `OleInitialize()` 强求主线程处于 COM STA，两者互斥。
- **方案**：在 [crates/desk-app/src/codec/mod.rs](../crates/desk-app/src/codec/mod.rs) 强制将 `probe_capabilities()` 隔离到独立短生命周期线程 `flashdesk-codec-probe` 中执行并 `join`。同类规则也适用于安装器使用 `IShellLinkW`（需隔离在短生命周期 STA 线程）。

### 坑 #6（2026-11-23）：`windows_subsystem` 切换后的黑框、CLI 输出丢失与静默崩溃
- **现象**：默认 `console` 子系统双击出现黑框 CMD；改为 `windows` 后，命令行跑 `--self-test` 看不到任何打印输出，GUI 启动异常也无任何提示。
- **方案**：在 [crates/desk-app/src/main.rs](../crates/desk-app/src/main.rs) 配置 Release 固定 `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]`；入口最早执行 `attach_parent_console_if_needed()`，仅在带 CLI 参数且 `GetStdHandle(STD_OUTPUT_HANDLE)` 无有效句柄时调用 `AttachConsole(ATTACH_PARENT_PROCESS)`（保护管道重定向不被破坏）；仅在纯 GUI 分支挂载 `report_gui_fatal()` 与 `MessageBoxW` 兜底（严禁挂到 `--service` / `--agent` / `--self-test`，避免无人值守后台弹窗死锁）。在 PowerShell 调用 GUI 子系统程序须配 `| Out-String` 或 `Start-Process -Wait` 获取同步输出。

### 坑 #7（2026-11-23）：`wgpu` + Intel 核显 Vulkan 引发整窗黑白色块撕裂与断开后持续闪烁
- **现象**：为规避双显卡 DXGI 冲突将 `eframe` 的 `wgpu` 切为 `PowerPreference::LowPower` 后，UI 选中了 Intel(R) Graphics Vulkan 驱动（日志报 `Unrecognized present mode 1000361000`），导致远控窗口与断开后的主界面均满屏黑白色块撕裂和剧烈闪烁，且主程序体积膨胀至约 12 MB。
- **方案**：在 [crates/desk-app/Cargo.toml](../crates/desk-app/Cargo.toml) 与 [crates/installer/Cargo.toml](../crates/installer/Cargo.toml) 将 `eframe` 后端从 `wgpu` 彻底切换为 **`glow`**（原生 Windows WGL OpenGL），消除交换链撕裂与现呈模式告警，程序体积顺带降回约 8.72 MB（含图标扩展前基线）。**严禁改回 `wgpu` 默认或强选 Intel Vulkan。**

### 坑 #17（2026-11-24）：界面撞色、每帧重绘同步查询系统与 `egui 0.31` 布局陷阱
- **现象**：Windows 浅色模式下界面背景浅灰而卡片写死深色，文字几乎不可见；设置页每输入一个字符就重写 `config.json` 并重连中转；界面操作时主页/设置页每秒几十次同步查 SCM、SetupAPI 与网卡导致卡顿；以及多项组件排版错位与字符方框。
- **方案**：
  - [crates/desk-app/src/ui/theme.rs](../crates/desk-app/src/ui/theme.rs)：强制暗色主题（Light 模式同覆写），统一色板、微软雅黑常规与粗体（`msyh.ttc` / `msyhbd.ttc`）、900px 居中列与基础控件；
  - [crates/desk-app/src/ui/sysinfo.rs](../crates/desk-app/src/ui/sysinfo.rs)：新增后台线程 `flashdesk-ui-status` 每 2 秒轮询系统状态快照，UI 线程禁止同步调用系统查询；文本框失焦/回车、滑块拖动结束后才持久化；
  - 规避 **6 个 `egui 0.31` 布局与渲染暗坑**：`popup_below_widget` 内部是 justified 布局须套 `ui.vertical`；自适应 `Area` 折行改 `Label::extend()`；`Grid` 中用 `add_sized` 代替 `desired_width`；`right_to_left` 中绘制固定徽标用 painter；顶层右对齐先套 `ui.horizontal`；微软雅黑缺少 `✕ ✓ ⬆` 符号改用 painter 自绘。

### 坑 #18（2026-11-24）：低分辨率与高 DPI 缩放下界面溢出、窗口被任务栏遮挡
- **现象**：在 1366×768 笔记本或 1080p 开 125–150% 缩放时，窗口底部被任务栏遮挡或伸出屏外，最小尺寸 `760×520` 超出小屏；单行控件比列宽时把整列所有卡片撑爆裁切；浮窗大于视口无法点到关闭按钮；1:1 模式无滚动条。
- **方案**：新增 [crates/desk-app/src/ui/screen.rs](../crates/desk-app/src/ui/screen.rs) 读取 `GetMonitorInfoW` 工作区 `rcWork` 换算后自动缩放到工作区内并居中，最小尺寸降至 `640×440` 并随小屏继续下调；卡片行改用右侧先排+左侧换行/省略号+悬停全文；标签改用定宽绘制 `chip` + `horizontal_wrapped`；浮窗用 `constrain_to` 避让顶部工具栏；1:1 模式增加常显平移滚动条（滚轮仍穿透给远端）。

### 坑 #21（2026-11-27）：`egui-winit` 吞掉剪贴板快捷键按下事件，导致远控 `Ctrl+C/V/X` 完全失效
- **现象**：远控中按 `Ctrl+A` 等快捷键正常，但 `Ctrl+C`、`Ctrl+V`、`Ctrl+X` 完全无效（既粘不出也复不到）。
- **根因**：
  1. `egui-winit 0.31` 在 `on_keyboard_input` 对 `Ctrl+C/X/V`（及 `Ctrl+Insert`、`Shift+Insert`、`Shift+Delete`）**吞掉 `Event::Key` 按下**，只发 `Event::Copy/Cut/Paste`；本地剪贴板无文字（例如刚截了图）时，按 `Ctrl+V` 连 `Paste` 都不发，而松开却照常发 `Event::Key`，导致远端永远只收到 `Ctrl↓ C↑ Ctrl↑`。
  2. 叠加问题：修饰键在帧末统一补发导致晚于字母到达；旧表达式 `prev.command && !cur.ctrl` 在 Windows 每次松开 Ctrl 都会多发一个 `LWin↑`；会话建立时已有剪贴板内容不主动同步；监视线程 `try_send` 队列满丢同步后仍记录哈希导致永久漏同步；大剪贴板单帧超 `MAX_FRAME_LEN`（16 MiB）直接打断会话。
- **方案**：在 [crates/desk-app/src/ui/remote_view.rs](../crates/desk-app/src/ui/remote_view.rs) 改造 `KeyForwarder`（结合 `GetKeyState` 与 `GetAsyncKeyState` 补回被吞按下，按单键修饰状态同步，失焦/浮窗弹出时强制释键，去掉误发 Win 键）；在 [crates/desk-app/src/clipboard/mod.rs](../crates/desk-app/src/clipboard/mod.rs) 改连接初仅主控单向推文字（≤ 256 KiB防双向互换及阻塞），会话中文字与图片统一限制 ≤ 8 MiB，改 `blocking_send` 与写入占用重试，日志仅记类型与字节数。同机端到端实测时，通过 0.7 秒延迟代理避免注入按键回灌主控窗形成死循环。

### 会话实战补坑 #S4（2026-11-27~28，Session 07 `7a2e392` `v0.1.4`）：`egui::Key` 缺失锁定键、7 个高频 Shift 符号被吞与系统特殊键丢失
- **现象**：`Caps Lock` 开启后在远端无效；代码里高频的 `! : | ? { } +` 敲不出来；`PrintScreen`、`Pause/Break`、`F13`–`F24` 无响应。
- **根因**：`egui::Key` 根本没有 `CapsLock / NumLock / ScrollLock / PrintScreen / Pause` 等枚举，直接被 `egui-winit` 丢弃；7 个 Shift 符号被 `egui-winit` 映射成 `Exclamationmark / Colon / Pipe / Questionmark / OpenCurlyBracket / CloseCurlyBracket / Plus`，而 [remote_view.rs](../crates/desk-app/src/ui/remote_view.rs) 的 `map_egui_key` 漏了这 7 个分支且未回退 `physical_key`。此外，`win_input.rs` 在无消息泵短生命周期线程里若调用 `GetKeyState` 会读到过期的客户端键盘缓存。
- **方案**：在 [crates/protocol/src/session.rs](../crates/protocol/src/session.rs) 末尾追加 `InputEvent::SyncLockKeys` 同步三大锁定键；补齐 7 个符号映射（区分主键盘 `Shift+=` 与小键盘 `+`）及 `F13`–`F24`、`physical_key` 回退与非快捷键过滤；挂载 `WH_GETMESSAGE` 钩子捕获特殊系统键并在工具栏补充常用系统组合键按钮；被控端统一改走直达内核的 `GetKeyboardState`（后续再于 `#23` 修复其 `.as_ptr()` Release UB）。

### 坑 #24（2026-11-29~30，v0.1.8）：每帧新建线程在 NVIDIA 机器 GUI 进程每线程漏 70 KB，1 小时涨到 43 GB 无提示闪退
- **现象**：`v0.1.1`–`v0.1.7` 远控 44～194 分钟后，主控端连托盘图标一起消失无任何弹窗，Windows 事件查看器报 `0xc0000409`（`flashdesk-core.exe`）；实测 55 分钟私有内存从 6 MB 飙升到 43 GB（13～29 MB/s），最后一条 OOM 信息为 `memory allocation of 8294400 bytes failed`（恰好 1 帧 1080p RGBA）。
- **根因**：[codec/mod.rs](../crates/desk-app/src/codec/mod.rs) 的像素转换 `run_jobs` 每帧用 `std::thread::scope` 新建最多 7 个线程（~400 个/秒）；在该台安装 RTX 5060 Ti 的主控端机器上，**仅在带界面的 GUI 进程中**每新建一个线程便泄漏约 70 KB TLS/驱动数据（推测为 GUI 进程加载的 OpenGL 驱动或输入法等注入 DLL 所致；不带界面的 `--link-bench` 进程、空转主页、纯解码皆不漏）。OOM 触发 `rust_oom` 走 `__fastfail(7)`（`0xc0000409`），绕过 Rust panic 钩子，且 GUI 进程无 stderr 导致报错信息无处写入。
- **排除与方案**：用对比测试「主页空转 + 每帧空建 1 线程」直接复现 70 KB/线程泄漏、单线程转换稳在 59 fps 锁定真因；在 [codec/mod.rs](../crates/desk-app/src/codec/mod.rs) 改为懒初始化常驻 `rayon` 线程池 `convert_pool()`（最多 8 个线程），建池失败则回退调用线程；在 [main.rs](../crates/desk-app/src/main.rs) 为无 stderr 进程将 stderr 重定向到日志文件，使 OOM 原话能落盘；每分钟输出 `viewer memory` 监控；顺带修复经 `launcher` 重启继承 stderr 句柄时日志轮转「先删 `.old` 再重命名失败导致丢备份」的小 Bug。真机 10 分钟复测内存稳定在 252–266 MB。

---

## 四、抓屏、虚拟屏与硬件/软件编解码类

### 坑 #8（2026-11-23）：双显卡跨适配器、HDR 10-bit 与虚拟屏下 `IDXGIOutput1::DuplicateOutput` 报错
- **现象**：中转与加密隧道已通，但远控屏幕始终提示 `抓屏初始化失败: IDXGIOutput1::DuplicateOutput failed`。
- **根因**：Windows 要求创建桌面复制的 D3D11 设备必须严格归属输出所在显卡适配器，且双显卡桌面路由、HDR / 10-bit、RDP 或 `OrayIddDriver` 虚拟屏场景常拒绝 `DuplicateOutput`。
- **方案**：在 [crates/desk-app/src/capture/dxgi.rs](../crates/desk-app/src/capture/dxgi.rs) 落地三层抓屏降级：`IDXGIOutput5::DuplicateOutput1`（显式请求 `BGRA8_UNORM` 兼容 HDR/10-bit）→ `IDXGIOutput1::DuplicateOutput` → `GdiSingleCapturer`（`BitBlt(SRCCOPY | CAPTUREBLT)` + `DrawIconEx` 光标叠绘）；切屏/重连分辨率变化时在 [host_session.rs](../crates/desk-app/src/net/host_session.rs) 自动重建编码器。

### 坑 #9（2026-11-22~23）：AI 沙箱隔离桌面（`exebox`）下 DXGI / GDI 抓屏被拒是正常安全边界
- **现象**：自动化命令在沙箱隔离桌面跑 `--self-test` 时，DXGI 返回 `0x80070005`（`E_ACCESSDENIED`），回退 GDI 后 `BitBlt` 返回 `0x80070006`（`ERROR_INVALID_HANDLE`）。
- **方案**：严禁在测试中尝试穿透或切换沙箱桌面。在 [main.rs](../crates/desk-app/src/main.rs) 的 `run_self_test()` 中，仅识别到上述两类权限句柄错误时切换至 8 帧 1920×1080 合成 `BGRA->NV12` 帧继续验证 HEVC HW / H.264 HW / OpenH264 SW 全编码解码往返；用户正常交互桌面仍跑真实屏幕抓取。

### 坑 #10（2026-11-23）：静止桌面永久黑屏、办公机坏 MFT 与异步 MFT 事件死等
- **现象**：连接显示已连上，但长期停留在 `0.0 FPS / 协商中...` 黑屏，或断开重连卡死工作线程。
- **根因**：① 异步硬件解码器（如 `HEVCVideoExtension`）会缓冲第 1 帧直到第 2 帧抵达才吐画，而静止桌面抓屏在首帧后持续返回 `Unchanged`；② 部分办公机核显 MFT 能被 `MFTEnumEx` 激活并通过配置，但在输入真实 CPU `NV12` 帧后零出帧甚至阻塞；③ 原 `mf_encoder.rs` / `mf_decoder.rs` 无超时调用 `event_gen.GetEvent(Default::default())` 造成永久死锁。
- **方案**：在 [crates/desk-app/src/codec/mf_common.rs](../crates/desk-app/src/codec/mf_common.rs) 抽取带截止期限的 `poll_event_until()` 严禁无限等待；在 [codec/mod.rs](../crates/desk-app/src/codec/mod.rs) 探活阶段以 640×360 真实帧试编码最多 3 帧验证确有码流输出；在 [host_session.rs](../crates/desk-app/src/net/host_session.rs) 启动/切屏/重请求关键帧后连续推多帧预热并每 1 秒保活刷新，H.264 硬编连续 3 次出错运行时热切 `OpenH264-SW`。

### 坑 #22（2026-11-28~29，`768cd4e`）：远控中锁屏解锁后画面永远冻住；锁屏熄屏偶发连不上
- **现象**：① 远控会话中被控端锁屏（`Default` → `Winlogon`），能看到锁屏并输密码，但解锁切回桌面后画面永久卡死在锁屏界面，必须断开重连；② 被控端处于锁屏状态时有时连接永远卡在「正在连接」。
- **根因**：
  1. **Win32 硬限制**：一个已经创建过 D3D/DXGI 对象的线程，只要调用 `SetThreadDesktop` 换了桌面，在该线程上哪怕销毁重建 DXGI 复制也永远无效，`AcquireNextFrame` 每次立刻返回 `DXGI_ERROR_ACCESS_LOST (0x887A0026)`。旧代码 `DxgiSingleCapturer::rebuild()` 与 GDI 回退恰恰在同一抓屏线程上先切换桌面再重建，导致锁屏和解锁均陷入死循环；而断开重连之所以恢复，正是因为新会话起了新线程。
  2. **推断根因（待真机熄屏复现）**：主控端在收到首帧前不结束「正在连接」也不转发键鼠，而锁屏 1 分钟后系统默认熄屏导致 DWM 停止合成、DXGI 不出首帧，造成无法远程敲键唤醒。
- **方案**：
  - 在 [crates/desk-app/src/capture/mod.rs](../crates/desk-app/src/capture/mod.rs) 新增 `DesktopBoundCapturer`（仅 agent 模式）：将抓屏器放入绑定单一桌面的工作线程（先挂输入桌面再碰 D3D），每 200ms 或遇桌面离开型 `Reacquired` 即结束旧线程（最多等 500ms 释放资源防复制冲突）并在新线程重建，随后强制关键帧；
  - [capture/dxgi.rs](../crates/desk-app/src/capture/dxgi.rs) 禁止在 DXGI/GDI 抓屏内部调用 `SetThreadDesktop`；单屏新建复制 500ms 无首帧则用一次 GDI 快照（或黑帧）垫底出首帧让主控端能转发键鼠唤醒屏幕；
  - 新增 `desktop_switch_e2e`（[desktop_switch_e2e.rs](../crates/desk-app/src/net/desktop_switch_e2e.rs)）用私有桌面 + `SwitchDesktop` 模拟锁/解锁 3 轮及锁屏新建连接，旧版 17/21 步失败，新版连跑 3 次 21/21 全部通过（注：真机 `Winlogon`、真实物理熄屏与多屏锁屏尚未在物理机完整覆盖）。

### 会话实战补坑 #S5（2026-11-23~25，Session 03）：测试虚拟屏误伤同机向日葵与系统电源策略
- **现象**：用户为开发 FlashDesk 折腾屏幕与虚拟屏后，不仅系统休眠异常，连同机用于兜底的向日葵在关闭显示器远程时也直接黑屏甚至客户端和 `dwm.exe` 崩溃（`0xc0000409`）。
- **根因（排查历史日志与驱动记录证实 3 处误改）**：
  1. 向日葵 `config.ini` 被强行写入 4 处 `enable_idd=1`，且中文日志路径 `logpath` 在改写时因编码错乱尾部变成非法字符 `?` 导致向日葵彻底停写日志；在 RTX + Intel 双显卡上强行拉起 `OrayIddDriver` 触发 `GetDisplayConfigBufferSizes empty`、DXGI 抓屏失败与 DWM 崩溃；
  2. 系统交流电源超时 `VIDEOIDLE` 在前次测试后未还原，被卡死在 `60 秒`，闲置 1 分钟即自动断信号；
  3. 手动安装并删节点后的 `Parsec Virtual Display Driver` 残留了驱动包 `oem60.inf` 与 3 个灰色幽灵显示器记录。
- **方案与沉淀**：精确按原混合编码剥离向日葵配置里的 `enable_idd=1` 与修复 `logpath`（保留用户登录态），恢复 `powercfg` 15 分钟超时，清理驱动残留，并正式将 **「安装器绝不默认安装虚拟显示器驱动（VDD）」** 和 **「测试绝不伤及用户既有软件与系统状态」** 写入红线。

---

## 五、Windows SYSTEM 服务、权限隔离与生命周期类

### 坑 #15（2026-11-23）：安装系统服务后反而连不上、锁屏/UAC 失效（三层叠加事故）
- **现象**：开启「安装系统服务」且界面显示「服务运行中」后，反而出现只能连一次或完全无法入站、IP 直连 19444 不通、UAC 仍然拦截的问题。
- **根因（三层机制共振）**：
  1. **未启用 `SeTcbPrivilege` 与内核策略拦截**：[win_service.rs](../crates/desk-app/src/service/win_service.rs) 直接复制 SYSTEM 令牌调 `SetTokenInformation(TokenSessionId)` 报 `0x80070005`，在域管机/EDR 环境下即便成功 `AdjustTokenPrivileges` 启用 `SeTcbPrivilege` 依然会被内核拦截，导致 `--agent` 从未成功拉起、日志每 500ms 刷屏报错；
  2. **GUI 盲信 SCM 状态误让权**：[relay_client.rs](../crates/desk-app/src/net/relay_client.rs) 看到服务 `Running` 就设 `accept_incoming = false`，[app.rs](../crates/desk-app/src/ui/app.rs) 服务 `Running` 时彻底不起 19444 直连监听，结果 agent 不存在、GUI 又拒接，双通道全断；
  3. **DACL 拦截 `OpenProcess` 判活**：加入 `winlogon.exe` 令牌兜底拉起后，agent 继承 `winlogon` 严格 DACL，标准用户 GUI 调 `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` 被拒绝，误判 agent 已死。
- **方案**：
  - `win_service.rs` 与基座 `flashdesk_svc.rs` 启动显式启用 `SeTcbPrivilege` 等特权，主路径失败自动降级复制目标会话 `winlogon.exe` 主令牌拉起 `--agent`，拉起失败指数退避防刷屏；
  - 新增 [crates/desk-app/src/service/health.rs](../crates/desk-app/src/service/health.rs) 通过 `agent.status.json`（3s 原子心跳、12s 新鲜度）+ `CreateToolhelp32Snapshot` 进程枚举（无需跨进程权限）判断存活，**作为 GUI 让权与 19444 端口归属的唯一依据**；
  - `direct.rs` 改为 3 秒端口抢占/让权循环；同时将 `local_lan_ip()` 改用 `GetAdaptersAddresses` 过滤 Clash fake-ip（`198.18.0.0/15`）与 CGNAT，日志改为 append + 共享写 + 8 MiB `.old` 轮转，服务/代理/GUI 分文件记日志。

### 会话实战补坑 #S6（2026-11-24~25，Session 02 `f6fc419`）：GUI 改配置未点「同步配置到服务」，造成“在线却超时连不上”
- **现象**：两端已连上新的 `9442` 端口并在在线设备列表互相可见，但主控端永远卡在「正在建立端到端加密通道」直到超时，服务端 debug 日志只有 1 条上线记录且 `timed out waiting for target ... to accept`。
- **根因**：用户在 GUI 改了中转端口/重新导入配置后，没有去设置页点「同步配置到服务」，`C:\ProgramData\FlashDesk\config.json` 仍存着旧端口 `19443`。结果 GUI 连上 `9442` 后检测到服务活着就主动让权拒单，而真正该接单的服务却还在连失效的 `19443`，两头互相推诿。
- **方案**：在 [config.rs](../crates/desk-app/src/config.rs) 新增 `service_config_matches` 校验 `allow_incoming / root_pubkey / device_id / 节点地址` 一致性，仅当服务与 GUI 配置完全匹配且健康时才让权；否则 GUI 自动兜底接管普通控屏并在主页亮橙灯提示同步，同时保存配置时若有写权限则自动静默同步，彻底告别“必须人工点同步”的反人类陷阱。

### 会话实战补坑 #S7（2026-11-25，Session 02 `a9ea951` & `211e012`）：exe 同目录存配置致换路径丢身份 + 空配置覆写服务 + 关窗与多开
- **现象**：用户把新编译出来的 `flashdesk.exe` 放到别处运行后发现身份和配置全丢了；点击 `×` 直接退出导致关窗掉线；重复双击图标开出多个互抢端口的进程。
- **根因**：原 `resolve_path` 优先读取 exe 同目录 `flashdesk.config.json`，换目录启动直接当成全新未初始化设备，还曾把空配置同步覆盖进了 `C:\ProgramData\FlashDesk\config.json`。
- **方案**：将个人根私钥 `root.key` 与配置 `config.json` 固定存放在 `%USERPROFILE%\.flashdesk\`（物理隔离 `root.key` 并校验公钥匹配）；`sync_config_file_to_program_data` 严禁写入 `bundle: None` 空配置；引入 `fdesk://v2/...` 紧凑凭证（~300 字符）+ 内置矢量二维码 + 拖拽 `.fdesk` 导入 + 远程吊销台账；新增 [ui/tray.rs](../crates/desk-app/src/ui/tray.rs) 实现点 `×` 隐入托盘与 `Local\FlashDeskGuiSingleInstance` 单例互斥唤醒主窗口。

### 会话实战补坑 #S8（2026-11-26，Session 05 `1272832`）：托盘退出程序后后台服务与 `--agent` 仍驻留，直接停服又弹 UAC
- **现象**：用户在任务栏托盘右键「退出 FlashDesk」后，任务管理器仍能看到 `flashdesk-svc.exe` 与无窗口的 `flashdesk-core.exe --agent` 继续跑；而如果普通权限直接去停系统服务每次都会弹 UAC。
- **方案**：在 [crates/base-common/src/lib.rs](../crates/base-common/src/lib.rs) 定义 `SERVICE_INTERACTIVE_CONTROL_SDDL`，在安装/升级/重启服务时仅向当前交互用户（`IU`）授予 `SERVICE_START` / `SERVICE_STOP` 权限（不授予改配置或删除权限），实现 **「托盘手动退出 → 免 UAC 同步停服」**，下次双击打开 GUI 时自动免弹窗恢复服务；同时严格将其与「OTA 点击立即重启更新」区分开，避免升级重启时误停负责切槽的服务。

### 坑 #20（2026-11-26，Session 06 `31f141b`）：Windows 关机与混合快速启动极慢（服务在注销阶段抢拉 `--agent`）
- **现象**：笔记本运行 FlashDesk 时点关机在「正在关机」画面卡住极久；如果在关机前先从托盘点「退出 FlashDesk」再关机，立刻秒关。
- **根因（四层叠加，笔记本快速启动下尤为严重）**：
  1. **混合快速启动根本不发 `SERVICE_CONTROL_SHUTDOWN`**：Windows 关机先注销 Session 1 再发 `SHUTDOWN`，而快速启动注销 Session 1 后直接休眠内核。原服务订阅了 `SERVICE_ACCEPT_SESSIONCHANGE` 却忽略通知内容（`SESSION_GEN` 递增后无人读取），未订阅 `POWEREVENT` / `PRESHUTDOWN`。当系统杀掉 Session 1 的 `--agent` 时，服务见 `WTSGetActiveConsoleSessionId()` 仍为 `1`，在 0–500ms 内疯狂抢拉新 `--agent` 并触发 Media Foundation / GPU 探测，与 DWM 退出死磕；
  2. 无头 `--agent`（`windows_subsystem = "windows"`）没有顶层窗口接收 `WM_QUERYENDSESSION` / `WM_ENDSESSION`；
  3. GUI 与隐藏托盘窗口将关机消息交给 `DefWindowProcW`，且 `on_exit()` 在系统退出时仍同步阻塞在 `Shell_NotifyIconW` 和最多等 5 秒的 `stop_service_for_app_exit()` 上；
  4. 服务 `sleep_interruptible` 靠 100ms 轮询无法秒醒，`terminate_child` 无条件硬等最长 3 秒且 `dwCheckPoint` 恒为 0。
- **方案**：
  - 在 [base-common](../crates/base-common/src/lib.rs) 抽取 `classify_session_change()`、`decide_console_agent_action()` 与 `AGENT_EXIT_CODE_SESSION_ENDING`（仅对注销/断开抑制拉起，**刻意放行 `WTS_SESSION_LOCK`** 保住锁屏远控）；
  - [flashdesk_svc.rs](../crates/base-runtime/src/bin/flashdesk_svc.rs) 与 [win_service.rs](../crates/desk-app/src/service/win_service.rs) 订阅 `PRESHUTDOWN | POWEREVENT | SESSIONCHANGE` 并以 Win32 `Event` 秒级唤醒；
  - `--agent` 在 [main.rs](../crates/desk-app/src/main.rs) 启动线程建隐藏顶层工具窗（`WS_EX_TOOLWINDOW | WS_POPUP`，不可用 `HWND_MESSAGE` 否则收不到广播）秒回关机并清理心跳退出；
  - GUI 与托盘收到 `WM_ENDSESSION` 置标志后跳过 `CancelClose`、`tray.shutdown()` 与停服调用，直接 `process::exit(0)` 秒退。

### 会话实战补坑 #S9（2026-11-27，Session 07 `defae84`）：SYSTEM 服务下缺失交互用户快捷目录、盘符卷标阻塞与 `egui` 下拉细节
- **现象**：被控端以 SYSTEM 服务运行后，远程文件传输窗口根目录只有 `C:` / `D:` 盘符，缺少「桌面 / 文档 / 下载」快捷项，拖拽接收也退回 `.`；另带出盘符卡顿与界面状态混淆隐患。
- **根因与方案**：
  1. `dirs::desktop_dir()` / `SHGetKnownFolderPath(..., HANDLE::default())` 对 `NT AUTHORITY\SYSTEM`（`S-1-5-18`）查询失败或落到 `systemprofile`。改为在 [transfer/mod.rs](../crates/desk-app/src/transfer/mod.rs) 检测 `WinLocalSystemSid` 后通过 `WTSQueryUserToken`（含 `SeTcbPrivilege` 重试）及同会话 `explorer.exe` 兜底取 `TokenImpersonation` 模拟令牌查询交互用户目录，明确屏蔽 `systemprofile`，并将接收端 `default_receive_dir()` 放进 `spawn_blocking`；
  2. 枚举卷标前开启 `SetThreadErrorMode(SEM_FAILCRITICALERRORS)` RAII 守卫，并跳过断开容易卡死的网络盘（`DRIVE_REMOTE`）、空光驱（`DRIVE_CDROM`）及 `A:`/`B:` 软驱；
  3. [remote_view.rs](../crates/desk-app/src/ui/remote_view.rs) 分离输入草稿 `local_dir_input` 与真实路径、移除每帧列表循环中同步调系统查目录、为 `egui::Id` 盐加上序号和名称防止用户把「下载」重定向到 `D:\` 根目录时触发控件 ID 冲突。

---

## 六、网络中转、异步并发、弱网流控与运维安全类

### 坑 #11（2026-11-23）：“只连上一次，之后再也连不上”的半开路由与阻塞退出 Bug
- **现象**：首次控制能通，断开再重连无限转圈或直接超时失败。
- **根因**：中转服务端 [state.rs](../crates/relay-server/src/state.rs) 从队列头正序查找 `accept_incoming`，被控端闪断重连时旧半开死连接在 `120s` 超时到期前占据队首，所有入站邀请全被发给死 socket；叠加客户端 `NoiseStream` 握手无超时、断开时主 loop 直接 `.join()` 阻塞 Tokio 工作线程及 `host_session` 退出未唤醒读取端。
- **方案**：中转端改 `.rev().find(|e| e.accept_incoming)` 优先投递给**最新活跃连接**，并将 `PRESENCE_IDLE_TIMEOUT` 从 `120s` 缩至 `25s`；客户端 Noise 握手统一加 `10s` 超时，收尾放进 `spawn_blocking`，[viewer_session.rs](../crates/desk-app/src/net/viewer_session.rs) 与 [host_session.rs](../crates/desk-app/src/net/host_session.rs) 通过 `.abort().await` 和 `Notify` 实现秒级退出。

### 坑 #14（2026-11-23）：`tokio::select!` 中直接等待非 Cancel-Safe 读取导致加密流破坏（键鼠全无反应且静默假死）
- **现象**：能建立画面，但鼠标移动/键盘敲击彻底没反应，画面很快卡住且不弹任何断开提示，断开后也无法再连。
- **根因**：[framing.rs](../crates/protocol/src/framing.rs) 的 `read_frame_with_limit()` 内部连续两次 `read_exact`，[noise.rs](../crates/protocol/src/noise.rs) 的 `NoiseReader::recv_msg()` 会在分片读包过程中递进 `recv_nonce`——**两者均非 cancel-safe**。早期代码把它们直接塞进 `tokio::select!` 与每次鼠标键盘都会触发的 `cmd_rx.recv()`、心跳定时器并发竞争。一旦 `cmd_rx` 先就绪，Tokio 直接 `drop` 正在读包的 Future 并扔掉半帧 TCP 字节，框架长与解密 nonce 当场失步，流彻底损坏（且退出时未填 `disconnected_reason` 造成无弹窗假死）。叠加被控端二次重连未立即抢占清理上一会话、`win_input` 强设 `wVk=0` + `KEYEVENTF_SCANCODE` 不兼容部分输入法且未检测 UIPI 拦截（`SendInput == 0`）。
- **方案**：严格将所有 `read_frame` / `recv_msg` 独占隔离在后台 reader task 中，通过取消安全的 `mpsc::channel` 向 `select!` 投递；`PendingHostChannels` 增加 `claim_next_session()` + `session_mutex` 抢占串行化；任何非主动退出强制写 `disconnected_reason`；修复 `wVk` 与鼠标抬起保底防止卡键，增 `DualWriter` 写诊断日志；在 [relay_e2e.rs](../crates/relay-server/tests/relay_e2e.rs) 补充 3 轮断线重连 × 150 条高频双向并发压测回归守护。

### 坑 #12 & 坑 #16（2026-11-23）：国内 5M 小水管“连上了但延迟 2 秒”——关键帧风暴、深缓冲膨胀与 MFT 憋帧
- **现象**：5M 国内中转建立连接后，滚动或拖窗口 FPS 跌至个位数，操作延迟一两秒，甚至静止桌面打字也要等半秒到一秒才显影；可 HUD 控制通道 RTT 却只有几十 ms。
- **根因（四层叠加）**：
  1. **丢帧补关键帧风暴**：主控解码队列满就丢帧并每丢 1 帧发 `RequestKeyframe`，被控发送队列满也把**已编码帧**丢掉再强制 IDR。1 个 2K IDR 重 100–300 KB，5M 下传输需 0.2–0.5s，越丢越发 IDR 直接雪崩；
  2. **固定码率 + 深缓冲膨胀**：原默认 4500 kbps 硬编超发，数据堆进 socket、中转 512 KB 拷缓冲与 TCP 发送队列里形成秒级排队；控制通道 Ping 量不到视频排队；
  3. **异步 MFT 提前返回憋帧**：编码/解码收到 `NeedInput` 就返回空，当帧要等“下一次调用”（静止桌面下即 1 秒保活）才吐出；
  4. **睡眠粒度与串行流水线**：部分 Windows/VM 上 `thread::sleep(1ms)` 实际按 10–15ms tick 取整把帧率死卡在 ~40 fps，串行抓屏+转换+编码在 2K 下超过 16.7ms 预算。
- **方案（全链路流控体系）**：
  - **编码前背压**：[host_session.rs](../crates/desk-app/src/net/host_session.rs) 先确认 `video_tx.try_reserve()` 与流控闸门放行再抓屏编码，已编码帧永不丢弃；两端关键帧请求限频 ≥ 1s；
  - **帧确认驱动流控 + ABR（[net/flow.rs](../crates/desk-app/src/net/flow.rs)）**：主控解码后经**视频通道反向**发累计 `FrameAck`（若走控制通道会被剪贴板大图挡死），以 AIMD 在途窗口与 ProbeRTT 把排队压在 100ms 预算内，按扣除解码耗时后的网络排队延迟动态调节 ABR（上限默认调至 `4000 kbps`，并支持设置 1080p/720p 分辨率上限 `SetResolutionCap`）；
  - **主控端解码不丢帧 + 批量出最新**：`send().await` 进解码队列，积压时全部解码但只把最新一帧并行转 `ColorImage` 供 UI 上传；
  - **排空憋帧与精准节拍**：每次真实变化/关键帧后补 3 个尾帧冲刷；MFT 循环排空就绪事件并自适应短等；进程启动开 `timeBeginPeriod(1)` 与禁计时器节流，用自学习等待 [timing.rs](../crates/desk-app/src/timing.rs) + 两级流水线（`flashdesk-host-encode`）；OpenH264 开启屏幕内容模式、禁跳帧（实测跳帧会误把滚动砍到 38fps）、禁传真实时间戳（防抖动误丢帧）；
  - **中转端小缓冲**：[relay-server](../crates/relay-server/src/server.rs) 将 Control/Video 双向转发缓冲改为 `32 KB` + Linux `TCP_NOTSENT_LOWAT = 16 KB`（仅 File/Update 保留 `512 KB`），配合 `--link-bench` 端到端测试在 3M 拥塞场景下将画面延迟从 ~2000 ms 压到 ~221 ms（打字从 2005 ms 压到 39 ms）。

### 坑 #19（2026-11-24，Session 02）：阿里云安全组已全放行，但宿主机 `nftables` 白名单致外机秒回 `RST`
- **现象**：办公有线主电脑连服务器全通，但笔记本换了出口网络后 `Test-NetConnection` 返回 `TcpTestSucceeded : False`；查看 `iptables -L INPUT` 没有任何拦截、系统也未装 `ufw`。在云服务器上 `tcpdump` 抓包发现外机的 TCP `[S]` 包已经抵达 `eth0`，但内核在约 40 µs 内立刻回 `[R.]`（TCP Reset）。
- **根因**：云服务器运行着原生 **`nftables`**（`/etc/nftables.conf` 中 `table inet filter`）。主电脑公网出口 IP 恰在 `whitelist_ipv4` 集合里所以所有端口都通；而外机出口 IP 不在白名单，除了规则硬编码放行的 `22 / 80 / 443 / 9443` 外，其余自定义端口（如 `9442`、`19443`）全部撞上链尾 `meta l4proto tcp reject with tcp reset`。且一键脚本只处理了 `ufw`。
- **方案**：热插规则必须插在 `reject with tcp reset` **之前**（`nft insert rule inet filter input handle "$H" tcp dport <端口> ct state new accept`），再写入 `/etc/nftables.conf` 并用 `sudo nft -c -f` 干跑校验语法；**若宿主机跑了 Docker，绝不能直接 `flush ruleset` 或整表重启 `nftables`，避免清空 Docker 的转发与 NAT 规则。**

### 会话实战补坑 #S10（2026-11-24~25，Session 02）：公网连接排障中的 3 个隐蔽运维暗坑
1. **新签发证书对时钟超前极其敏感**：[DeviceCert::verify](../crates/protocol/src/auth.rs) 限制 `issued_at <= now_unix + 300`。主电脑用旧证书能通过哪怕云服务器时钟慢十几分钟；但刚签发给新笔记本的证书带有当前最新时间戳，就会当场被拒（报 `issued_at is in the future`），需检查云服务器 NTP 校时。
2. **中转服务端默认 `info` 日志看不到握手与接单超时**：[relay-server/src/server.rs](../crates/relay-server/src/server.rs) 的认证握手超时、目标离线、`timed out waiting for target ... to accept` 全部打在 `debug!` 级别。排查“卡在正在连接”时，必须给 `flashdesk-relay` 加 systemd drop-in 临时设 `RUST_LOG=debug` 才能看见卡死环节。
3. **改用域名与出网路由的协议陷阱**：客户端直连 TCP 不会读取 Windows 的 HTTP/SOCKS 系统代理（仅 TUN 模式虚拟网卡可接管流量）；若用域名替代 IP，**DNS 切勿配置 `AAAA`（IPv6）记录**（服务端默认仅监听 IPv4 `0.0.0.0`，热点 IPv6 优先会导致拖慢或失败），且托管在 Cloudflare 等平台必须选**仅 DNS（灰云）**，开启橙云代理会直接中断自定义 TCP 加密协议；公司网段常见按“HTTP/HTTPS 常用端口白名单”（`80 / 443 / 8443 / 9443`）放行而非单纯卡端口号大小。

### 会话实战补坑 #S11（2026-11-26，Session 05）：公开 GitHub 仓库硬编码敏感信息泄露与历史清洗
- **现象**：项目初版推送至公开仓库后，安全扫描发现在单元测试夹具里硬编码了真实云服务器公网 IP，[ARCHITECTURE_AND_PITFALLS.md](ARCHITECTURE_AND_PITFALLS.md) 中写入了真实机器名和 34 处本机绝对路径链接，且这些内容已留存在早期 Git 提交历史中。
- **方案**：全仓将测试 IP 替换为 RFC 5737 专用测试网段 `203.0.113.10`，机器名脱敏，文档链接全部改相对路径；随后对全部历史执行 `git filter-branch --prune-empty`，清理 `refs/original/*`、过期 reflog 并 `git gc --prune=now --aggressive`，校验重写前后 `HEAD^{tree}` 零改动且全历史关键词与真实 IPv4 `0` 命中后强推覆盖远端。**教训：建公开库之初就应只用保留网段、相对路径和脱敏称呼，绝不把真机环境信息写入源码或文档。**

---

## 七、协议演进、工程验证与 AI 协作踩坑复盘

### 会话实战补坑 #S12（跨会话沉淀）：协议序列化红线与工程/AI 协作避坑

#### 7.1 协议演化：`bincode` 变体序号硬约束
- 整个项目的线协议（`ControlMsg`、`InputEvent`、`ConnectionPurpose`、`PresenceClientMsg`/`ServerMsg`）均基于 `bincode` 按枚举变体索引序列化。**任何新变体只能严格追加在枚举末尾**，绝对禁止在中间插入或调整既有变体顺序，并由 [crates/protocol](../crates/protocol/src/session.rs) 的 `control_msg_variant_indices_are_stable` 与 `relay_enum_variant_indices_are_stable` 单测锁死（见 [AGENTS.md](../AGENTS.md) 第 9 条），避免新旧版本混跑时发生静默反序列化错位。

#### 7.2 工程测试踩过的 4 个方法论坑
1. **Debug 全绿 ≠ Release 可用**：`windows-0.58.0` `.as_ptr()` 引发的 LLVM `readonly` UB（`#23`）和结构体对齐问题只在 `opt-level = 3` 暴露。凡涉及 Win32 缓冲区读写的测试必须跑 `cargo test --release`。
2. **只靠静态推理或假对照测试极易跑偏**：`11-28` 锁屏冻屏排查（Session 08）在分支草稿写了 1400+ 行改动仍未命中真实根因（直到 `11-29` 用私有桌面 + `SwitchDesktop` 搭出「旧版 17/21 必败、新版 21/21 必过」的可观测对照组才一锤定音）；`11-27` 剪贴板同机测试直接注入会形成自激回灌死循环，必须引入 `0.7s` 延迟代理并在注入前切焦点给记录窗口才成为真端到端证据。
3. **验证与安装动作绝不误伤宿主机环境**：向日葵黑屏事故（`#S5`）证实测试前未经备份修改外部配置、电源超时或残留驱动，代价远大于写代码本身。修改剪贴板、电源策略或系统服务前必须先备份/定范围，只按 PID 清理自己启动的进程。
4. **分清 AI 沙箱边界与真机问题**：沙箱内无 UAC 提权、抓屏返回 `0x80070005` / `0x80070006`、默认不可写 `.git` 与无外网拉取新 crate（如 `rayon`）属于工具沙箱安全边界，不能把沙箱拒绝误判成软件 Bug 或试图绕过边界。

#### 7.3 人机协同与 AI 流程演化（直接沉淀入 `my-agent-brain`）
1. **独立交叉审查防过度读盘烧额度 & 按需二轮**：早期交叉审查子代理无边界读盘曾一次跑超百步、消耗巨额额度；结合后续修复打磨，最终收口为 **「最多 2 轮且按需触发」**（1 轮过或仅小问题修完精确复测即交付，仅大 Bug 进第 2 轮）与 **「改后默认只测改动面」**（大范围改动除外）。
2. **二次修复直测原则**：同一个 Bug 修过 1 次未解决时，后续迭代不再走耗时的交叉审查循环，直接以最小改动修复 + 单测通过后询问用户更新并由用户直测反馈（出自 `v0.1.4 → v0.1.6` 大写锁排错复盘）。
3. **进程/子代理异常中断禁止静默**：Session 08 中子代理报错叠加后台服务重启导致会话静默中断，用户连催 3 次「继续」才推进。由此固化铁律：凡命令报错、超时或子代理异常中断，收到通知后必须第一时间主动向用户汇报。
4. **多电脑并行与记忆库冲突防护**：本项目经历了办公主电脑、笔记本及测试虚拟机多端协作（`11-24` 界面样式合并冲突、`12-01` 本地 `0.1.7` 与远端 `0.1.8` 冲突）。由此确立：**业务仓库与个人记忆库开工/落盘前必须先 `git fetch` 核对并快进拉取最新状态**，并在切换工作区分支后再改动。

---

## 八、后续项目可直接复用的高频避坑 Checklist

- **Rust + Windows GUI / FFI**
  - [ ] 使用 `eframe` 保持 `"glow"` OpenGL 后端，避开双显卡/核显 Vulkan 现呈模式与撕裂问题；
  - [ ] GUI 主线程保持 COM STA，严禁在主线程初始化 Media Foundation（COM MTA）；
  - [ ] 调用写调用方缓冲区的 `windows` crate API 前先核对源码，只要内部走 `.as_ptr()` 一律改用自定义 `*mut` FFI 声明，并加跑 `cargo test --release`；
  - [ ] 每帧 / 高频路径严禁 `std::thread::spawn` 或 `thread::scope` 临时建线程（改用常驻线程池），GUI 进程将 stderr 重定向至日志防 OOM `__fastfail` 静默消失；
  - [ ] 工作区路径含中文时，把 Cargo `target-dir` 映射到纯 ASCII 目录，调用 `windres` / `objdump` 时先拷贝资源或切换工作目录传相对路径，并把 `objdump -p` 零第三方 DLL 检查写入发版检查单。
- **Windows 系统服务 & 抓屏 & 输入**
  - [ ] Session 0 拉起交互代理必须启用 `SeTcbPrivilege`，准备同会话 `winlogon.exe` 令牌兜底，并以跨权限 `CreateToolhelp32Snapshot` + 原子心跳文件判断代理健康；
  - [ ] `NT AUTHORITY\SYSTEM` 下读取用户目录必须获取交互会话用户模拟令牌并拦截 `systemprofile`，枚举盘符加 `SetThreadErrorMode(SEM_FAILCRITICALERRORS)` 且跳过网络盘/光驱；
  - [ ] **抓屏线程绝不 `SetThreadDesktop` 原地切桌面再碰 D3D/DXGI**，切换桌面必在全新工作线程先绑定桌面再初始化 DXGI；
  - [ ] 响应关机与混合快速启动必须处理 `PRESHUTDOWN` / `POWEREVENT` (`PBT_APMSUSPEND`) / `SESSIONCHANGE` (`WTS_SESSION_LOGOFF`)，GUI 隐藏窗口与无头代理均须响应该 `WM_ENDSESSION` 秒退且不误停服务；
  - [ ] 使用 `egui-winit` 转发远程键盘时，必须主动补全被吞掉的 `Copy / Cut / Paste` 按下、无文字时的 `Ctrl+V`、锁定键同步及 `physical_key` 回退。
- **异步网络 & 中转流控 & 公开仓库运维**
  - [ ] **禁止把非 cancel-safe 的 `read_frame` / `NoiseReader::recv_msg` 直接放进 `tokio::select!`**，统一由独占后台读取协程经 `mpsc::channel` 转递；
  - [ ] 视频流背压必须发生在抓屏/编码之前，帧确认走视频通道反向，交互转发用小缓冲 + `TCP_NOTSENT_LOWAT` 防缓冲膨胀与关键帧风暴；
  - [ ] `bincode` 协议枚举只允许尾部追加变体并用单测锁死索引；
  - [ ] 部署脚本用 `.gitattributes` 锁死 LF；云服务器优先用 `tcpdump` + `nft list ruleset` 区分丢包与内核 `RST`；
  - [ ] 单测与文档从第一天起严禁写入真实公网 IP、机器名、本机绝对路径与私钥凭据，每次提交/发版前核对多端版本号与 OTA/GUI 双重启一致性。
