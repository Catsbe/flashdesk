# FlashDesk 测试指南

改动抓屏、编解码、传输、流控或安装基座之后，按本文对应环节验收（无需每次全量重跑，非跨模块改动默认只测改动面）：

1. 自动化测试
2. Release 编译、打包与 PE/零 DLL 审计
3. `--self-test` 与安装器静默闭环
4. `--link-bench` 端到端基准
5. 真机联调

核心架构与工具链见 [ARCHITECTURE.md](ARCHITECTURE.md)，历史排错见 [PITFALLS.md](PITFALLS.md)，核心红线见 [AGENTS.md](../AGENTS.md)。

---

## 0. 先分清两个目录（重要）

| 目录 | 放什么 | 本文变量 |
|---|---|---|
| **项目目录** | 源码 + git 仓库，可在任意位置（例如 `C:\Projects\flashdesk`） | `$Proj` |
| **Rust 工具链** | `D:\Rust\rustup`、`D:\Rust\cargo`、`D:\Rust\mingw64` | — |
| **编译输出** | `D:\Rust\target-flashdesk`，由 `.cargo\config.toml` 的 `target-dir` 指定，**不在项目目录里** | `$Out` |

- 刚编译出来的程序在 `$Out\release\`：`flashdesk.exe`、`flashdesk-relay.exe`、`flashdesk-release.exe` 及基座/安装器 stub。Linux 中转端在 `$Out\x86_64-unknown-linux-musl\release\flashdesk-relay`。
- 项目里的 `target\release\` 和 `deploy\flashdesk-relay-linux-x86_64` 只放**复制过去**的发布副本（已 gitignore，不入库；`deploy\` 内的脚本与指南受 git 跟踪）。
- `objdump` / `dlltool` / `windres` 不认中文路径：审计直接对 `$Out\release\`（或 `Push-Location` 后传相对路径）执行。
- 机器没有 `D:` 盘时，工具链可装到纯 ASCII 目录（如 `C:\Rust`），用环境变量覆盖，**不要改 `.cargo\config.toml`**（完整覆盖命令见 [ARCHITECTURE.md](ARCHITECTURE.md) §四）。

### 每次打开 PowerShell 先执行

```powershell
$Proj = "<你的项目路径>"   # 例如 C:\Projects\flashdesk
$Out  = "D:\Rust\target-flashdesk"
$env:RUSTUP_HOME = "D:\Rust\rustup"
$env:CARGO_HOME  = "D:\Rust\cargo"
$env:PATH = "D:\Rust\cargo\bin;D:\Rust\mingw64\bin;$env:PATH"
Set-Location $Proj
```

> - `cargo` 必须在项目目录里运行，才能读到项目的 `.cargo\config.toml`。
> - 若本机有多个 checkout/worktree 共用同一 `CARGO_TARGET_DIR`，切换工作区发现测试数或行为异常时，先 `cargo clean -p desk-app -p base-common -p base-runtime -p protocol -p relay-server -p release-tool -p installer` 防 mtime 假缓存（见 [PITFALLS.md](PITFALLS.md) 坑 #28）。

---

## 1. 自动化测试

```powershell
# 务必带 --test-threads=1，避免 win32_raw 内存增长单测与 Noise 大缓冲测试并发释放引发偶发假失败
# 勿单独执行 cargo test -p protocol（其测试依赖 workspace 注入的 tokio 特性）
cargo test --workspace -- --test-threads=1
```

改动 Win32 FFI（缓冲区读写、`unsafe` 状态探测）或抓屏/输入后，必须再跑一遍 Release 单测——Debug 会掩盖 `.as_ptr()` 只读指针 UB（[PITFALLS.md](PITFALLS.md) 坑 #23）：

```powershell
cargo test -p desk-app --release -- --test-threads=1
```

各 crate 测试覆盖重点（随迭代增长，不写死固定总数，预期全部 `ok`，硬件、桌面切换和超大目录测试默认 `ignored`）：

| 测试集 | 覆盖内容 |
|---|---|
| `desk-app` | `net::flow` 5M 链路仿真；颜色转换与标量一致性、常驻 rayon 线程池复用；缩放与分辨率上限；精确等待；基准标记块；文件传输（断点续传、文件夹递归扫描、锁定文件读错不挂起、旧版降级）；剪贴板（单常驻重试 worker、大小上限）；远控键盘快捷键转发与锁定键同步；可拖动工具栏与独立文件传输子窗焦点隔离；托盘与单实例；UAC 切换防黑屏/防粘键/句柄释放/服务关键配置比对；`win32_raw` 真实值读回 |
| `protocol` | `relay` / `InputEvent` / `ControlMsg` / `FileMsg` 4 组枚举索引稳定性守护；`FLDP` 二进制差量与压缩往返；更新清单 Ed25519 验签与 semver |
| `base-common` | 安装布局探测；原子 JSON 写；`SwitchRequest` 与 15s 看门狗转正/回滚拉黑；旧版本槽清理；会话/电源生命周期决策；服务/共享配置 ACL；Windows 防火墙规则参数与解析；安全 `*mut` Win32 FFI；图标 RGBA 绘制 |
| `base-runtime` | 卸载辅助逻辑（跨用户 UAC 清理配置路径校验） |
| `relay-server` (`relay_e2e`) | 中转端端到端（含多轮断线重连并发、最新连接优先路由、`UpdateChannel` 根签发布/分块下载与 `CheckUpdateNow` 远程触发） |
| `release-tool` | `pack` 差量生成/清单签名、`build-setup` 载荷提取校验、独立本地配置与跨节点自动拉取线上基线算增量 |

### 超大目录下载（改动目录扫描或文件通道后必跑，坑 #29）

在临时目录建约 1.7 万个空文件，走真实文件通道下载，确认清单完整且通道不断；结束后自动清理，约 15 秒：

```powershell
cargo test -p desk-app oversized_real_tree -- --ignored --nocapture --test-threads=1
```

### 锁屏 / 解锁端到端（改动抓屏或桌面切换后必跑，坑 #22）

用私有桌面 + `SwitchDesktop` 模拟锁屏（`Default` → `Winlogon`）与解锁，驱动真实 agent 模式会话（DXGI 抓屏 → 编码 → Noise → 解码）。**会真实切换桌面约 20 秒**：屏幕几次变成全屏洋红/蓝色、正中出现一个变色方块，期间键鼠落在测试桌面，结束自动切回。只能在普通交互桌面运行，不能在沙箱桌面里跑（坑 #9）。

```powershell
$env:FLASHDESK_DESKTOP_SWITCH_E2E = "1"
cargo test -p desk-app --release desktop_switch_host_session -- --ignored --nocapture --test-threads=1
```

预期输出含 `[switch-e2e] PASS`，21 个步骤全部 ok（含 `live while locked` 与 `live after unlock`）。

> 测试进程如果被强杀，屏幕可能停在洋红色的测试桌面上：按 `Ctrl+Alt+Del` 再点「取消」即可回到原桌面。

`FLASHDESK_DISPLAY_OFF_E2E=1` + `display_off` 过滤会关显示器 3 秒后再连接（结束时注入一次鼠标移动唤醒）；仅在真机有意义。两个开关同时打开时务必加 `--test-threads=1`。

---

## 2. Release 编译并同步产物

```powershell
cargo build --release --workspace
# 若改动中转端，额外交叉编译静态 Linux 中转端：
cargo build --release -p relay-server --target x86_64-unknown-linux-musl
```

打包独立安装器 `FlashDesk-Setup.exe` 并把产物从 `$Out` 复制回项目（先关掉正在运行的旧 `target\release\flashdesk.exe`，将 `<ver>` 替换为 [Cargo.toml](../Cargo.toml) 的 `workspace.package.version`）：

```powershell
$Ver = "<ver>"   # 与 Cargo.toml 的 workspace.package.version 保持一致
New-Item -ItemType Directory -Force "$Proj\target\release" | Out-Null
& "$Out\release\flashdesk-release.exe" build-setup `
  --stub "$Out\release\flashdesk-setup-stub.exe" `
  --svc "$Out\release\flashdesk-svc.exe" `
  --launcher "$Out\release\flashdesk-launcher.exe" `
  --uninstall "$Out\release\flashdesk-uninstall.exe" `
  --core "$Out\release\flashdesk.exe" `
  --version $Ver `
  --out "$Proj\target\release\FlashDesk-Setup.exe"

Copy-Item "$Out\release\flashdesk.exe"         "$Proj\target\release\flashdesk.exe" -Force
Copy-Item "$Out\release\flashdesk-relay.exe"   "$Proj\target\release\flashdesk-relay.exe" -Force
Copy-Item "$Out\release\flashdesk-release.exe" "$Proj\target\release\flashdesk-release.exe" -Force
# 改动中转端时同步 Linux 二进制：
Copy-Item "$Out\x86_64-unknown-linux-musl\release\flashdesk-relay" "$Proj\deploy\flashdesk-relay-linux-x86_64" -Force
Copy-Item "$Out\x86_64-unknown-linux-musl\release\flashdesk-relay" "$Proj\target\release\flashdesk-relay-linux-x86_64" -Force
```

### 打包审计（零 MinGW DLL 与 `.rsrc` 图标资源）

```powershell
Push-Location "$Out\release"
foreach ($bin in @("flashdesk.exe", "flashdesk-svc.exe", "flashdesk-launcher.exe", "flashdesk-uninstall.exe", "flashdesk-setup-stub.exe", "flashdesk-release.exe", "flashdesk-relay.exe")) {
    Write-Host "=== $bin ==="
    D:\Rust\mingw64\bin\objdump.exe -p ".\$bin" | Select-String "Subsystem|DLL Name"
    D:\Rust\mingw64\bin\objdump.exe -h ".\$bin" | Select-String "\.rsrc"
}
Pop-Location
Push-Location "$Proj\target\release"
D:\Rust\mingw64\bin\objdump.exe -p .\FlashDesk-Setup.exe | Select-String "Subsystem|DLL Name"
D:\Rust\mingw64\bin\objdump.exe -h .\FlashDesk-Setup.exe | Select-String "\.rsrc"
Pop-Location
```

- GUI/基座程序（`flashdesk.exe`、`flashdesk-svc.exe`、`flashdesk-launcher.exe`、`flashdesk-uninstall.exe`、`flashdesk-setup-stub.exe`、`FlashDesk-Setup.exe`）的 `Subsystem` 必须是 `00000002 (Windows GUI)`，且 `objdump -h` 均需包含含图标的 `.rsrc` 节（约 56 KB；两个 CLI 程序 `flashdesk-release.exe` / `flashdesk-relay.exe` 为 `00000003 (Windows CUI)`，其小体积 `.rsrc` 仅含默认清单而非图标）。无 `D:` 盘机器将上方 `D:\Rust\mingw64\bin\objdump.exe` 替换为对应 `$env:FLASHDESK_MINGW_DIR\bin\objdump.exe`。
- **所有二进制均不能出现** `libstdc++-6.dll`、`libwinpthread-1.dll`、`libgcc_s_seh-1.dll`。
- `winmm.dll` 是系统库（1 ms 计时精度用），属于正常。

---

## 3. 自检 `--self-test` 与安装器静默联调（洁净 PATH）

下面第一行会把 MinGW 和 cargo 从**当前会话**的 PATH 里去掉，用来证明程序不依赖它们。之后要再编译，请重开 PowerShell。

```powershell
$env:PATH = ($env:PATH -split ';' | Where-Object { $_ -and ($_ -notmatch 'mingw') -and ($_ -notmatch 'Rust\\cargo') }) -join ';'
& "$Out\release\flashdesk.exe" --self-test | Out-String

# 安装器与启动器端到端闭环验证（非提权临时目录模式；改动 installer / base-runtime 后必跑）
$tmpInst = Join-Path $env:TEMP "flashdesk-setup-verify"
Remove-Item -Recurse -Force $tmpInst -ErrorAction SilentlyContinue
Start-Process -FilePath "$Proj\target\release\FlashDesk-Setup.exe" -ArgumentList "--silent --no-service --no-shortcuts --dir `"$tmpInst`"" -Wait -PassThru
& "$tmpInst\FlashDesk.exe" --self-test | Out-String
Start-Process -FilePath "$tmpInst\bin\flashdesk-uninstall.exe" -ArgumentList "--silent --dir `"$tmpInst`"" -Wait -PassThru
```

预期如下：

- 最后一行是 `=== All Self-Tests PASSED ===`。
- 普通交互桌面第 `[5/5]` 步打开实时抓屏（`[DXGI]`），然后完成编码、解码往返；AI 沙箱桌面退回 1080p 合成帧属正常安全边界（坑 #9）。
- 在 NVIDIA 机器上，`Encode backends` 应出现 `MF-Hevc-HW (NVIDIA ...)` 和/或 `MF-H264-HW (...)`。

> `flashdesk.exe` 是 GUI 子系统程序，在 PowerShell 里必须加 `| Out-String` 才会等它结束并显示输出。

---

## 4. 端到端基准 `--link-bench`（改动抓屏/编解码/传输/流控必跑）

### 它测什么

单机运行，**不需要第二台电脑，也不需要中转服务器**。同一个进程里会跑起：

- 真实的被控端会话：BGRA→NV12、硬件或软件编码、帧确认流控与自适应码率、Noise 加密。
- 一个模拟国内 5M 中转的限速代理：共享瓶颈、单向延迟、1 秒深缓冲。
- 真实的主控端会话：解密、解码、转 RGBA。

只有“屏幕”是合成的：一个 60Hz 桌面，依次经过三个阶段。

| 阶段 | 默认时长（前若干秒为热身，不计入结果） | 模拟什么 |
|---|---|---|
| `scroll` | 12 s（前 3 s 热身） | 连续滚动的文字页面 |
| `video` | 10 s（前 2 s 热身） | 屏幕中间一大块全动态画面，会打满链路，相当于看视频或玩游戏 |
| `typing` | 8 s（前 1 s 热身） | 每 150 ms 打一个字，其余静止 |

每帧左上角画有编号标记块，主控端解码后读回编号，就能精确算出**“屏幕出新画面 → 主控端解码完成”**的延迟。建议在带硬件编码器的真机上复测。

### 命令

```powershell
# 默认：1080p60、5 Mbps、码率上限 4000 kbps
& "$Out\release\flashdesk.exe" --link-bench | Out-String; "exit=$LASTEXITCODE"

# 2K 原生
& "$Out\release\flashdesk.exe" --link-bench --bench-res 2560x1440 | Out-String; "exit=$LASTEXITCODE"

# 2K 屏 + 1080p 分辨率上限（走 5M 中转的推荐设置）
& "$Out\release\flashdesk.exe" --link-bench --bench-res 2560x1440 --bench-cap 1080 | Out-String; "exit=$LASTEXITCODE"
```

**新旧对比（可选）**：3 Mbps 拥塞链路、8 Mbps 码率上限：

```powershell
# 关闭帧确认 = 旧传输行为（预期延迟堆到 ~2 秒）
& "$Out\release\flashdesk.exe" --link-bench --bench-mbps 3 --bench-max-kbps 8000 --bench-no-ack | Out-String
# 新流控（预期 ~0.2 秒）
& "$Out\release\flashdesk.exe" --link-bench --bench-mbps 3 --bench-max-kbps 8000 | Out-String
```

在这个对比场景里，`video` 阶段的帧率判定出现 FAIL 是正常的，**看的是两次延迟差了多少**。

### 怎么看输出

- 开头的 `encoders:` 行列出实际用到的编码器。在 NVIDIA 机器上应出现 `MF-Hevc-HW (NVIDIA …)` 之类。
- 夹在中间的 `[OpenH264] … Warning …` 是软件编码器自带提示，可忽略。

每秒一行的表格：

| 列 | 含义 | 期望 |
|---|---|---|
| `fps` | 主控端每秒解码帧数 | 接近 60；`typing` 阶段约 26（每个字后补 3 个冲刷帧） |
| `cap/sent` | 被控端每秒抓到的帧 / 发出的帧 | 两数接近，说明编码器没有吞帧 |
| `recv` | 主控端实际收到的码率 | `video` 阶段接近但不超过链路带宽 |
| `ABR sent/tgt` | 被控端实际编码码率 / 自适应码率目标 | 硬件编码器应基本跟随目标 |
| `frame delay` | 被控端测得的“发出 → 主控解码完成”，平均/最大 | 稳定，不随时间增长 |
| `gate/busy` | 被流控闸门跳过的帧 / 因网络写入忙跳过的帧 | 拥塞时出现属正常；一直很大说明链路或解码跟不上 |
| `capture` | 抓一帧的耗时，含等待画面更新和颜色转换/缩放 | `typing` 阶段偏大是因为在等画面变化 |
| `encode` | 编码一帧耗时 | 硬件编码一般只有几 ms，软件编码 10–15 ms |
| `decode` | 主控端解码 + 转 RGBA 耗时 | 应明显小于 16.7 ms |
| `latency avg/p95` | 标记块测得的“出画 → 解码完成” | 见下方判定标准 |

末尾的 `=== Results ===` 汇总三个阶段的帧率和延迟，**退出码 0 即 PASS**。默认参数（单向延迟 15 ms）下的标准：

| 阶段 | 帧率要求 | p95 延迟要求 |
|---|---|---|
| scroll | ≥ 54 fps（0.9 × 目标帧率） | ≤ 150 ms（2 × 单向延迟 + 120 ms） |
| video | ≥ 45 fps（0.75 × 目标帧率） | ≤ 230 ms（再放宽 80 ms） |
| typing | — | ≤ 150 ms |

### 参考数据（4 vCPU 虚拟机，OpenH264 软编 + MS H.264 软解，host/viewer/代理同机）

| 场景 | 滚动 fps / p95 | 视频 fps / p95 | 打字 p95 |
|---|---|---|---|
| 1080p60，5 Mbps | 56–60 / 61 ms | 58 / 83 ms | 44 ms |
| 2560×1440 + 1080p 上限，5 Mbps | 59.7 / 74 ms | 54 / 118 ms | 51 ms |
| 3 Mbps 拥塞，关闭帧确认（旧） | 56 / 65 ms | 23 / **1983 ms** | **2005 ms** |
| 3 Mbps 拥塞，新流控 | 56 / 63 ms | 28.5 / **221 ms** | **39 ms** |

### 参数

| 参数 | 默认 | 说明 |
|---|---|---|
| `--bench-mbps` | 5.0 | 瓶颈带宽（Mbps） |
| `--bench-delay-ms` | 15 | 单向延迟（RTT = 2 倍） |
| `--bench-queue-ms` | 1000 | 中转缓冲深度，超过后链路才开始反压 |
| `--bench-res` | 1920x1080 | 合成桌面分辨率 |
| `--bench-fps` | 60 | 目标帧率 |
| `--bench-max-kbps` | 4000 | 码率上限，相当于工具栏滑块 |
| `--bench-cap` | 0 | 分辨率上限：0 = 原始，1080，720 |
| `--bench-scroll-secs` / `--bench-video-secs` / `--bench-typing-secs` | 12 / 10 / 8 | 各阶段时长，设为 0 跳过视频阶段 |
| `--bench-no-ack` | 关 | 关闭帧确认，模拟旧传输行为，用来对比 |

---

## 5. 真机联调

### 5.1 更新程序

- **常规核心改动（仅改 `desk-app` / `protocol`）**：使用 `flashdesk-release.exe publish` 推送 OTA（见 [AUTO_UPDATE_AND_INSTALLER.md](AUTO_UPDATE_AND_INSTALLER.md) §七），客户端点击「检查更新」或由主控远程触发更新。**注意**：OTA 切槽重启 `--agent` 后，常驻托盘的旧版 GUI 仍需点顶栏「立即重启更新」或彻底退出重开，双端主页版本号都切到新版才算升级到位（坑 #S3）。
- **改动基座或安装器（`base-common` / `base-runtime` / `installer`）**：重打 `FlashDesk-Setup.exe` 并在目标机覆盖运行一次安装包。
- **改动中转服务器（`relay-server`）**：上传 `$Proj\deploy\flashdesk-relay-linux-x86_64` 到服务器并替换重启：
  ```bash
  sudo systemctl stop flashdesk-relay
  sudo install -m 755 flashdesk-relay-linux-x86_64 /opt/flashdesk/flashdesk-relay
  sudo systemctl start flashdesk-relay
  ```
- **仅便携模式（未用安装器部署）**：未装服务直接退出并覆盖 `flashdesk.exe`；若以旧便携方式装过服务，在管理员 PowerShell 中将正在运行的 `flashdesk.exe` 改名为 `.running-old`，复制新版后执行 `.\flashdesk.exe --restart-service | Out-String`。

### 5.2 设置建议

- **码率上限**：建议在「设置 → 画面与传输」或远控工具栏「画质」里把「码率上限」调到 **4.0 Mbps** 左右（对应配置值 4000 kbps，有 ABR 兜底不会造成排队）。
- **分辨率上限**：2K/4K 屏走 5M 中转时，可在工具栏「画质」或设置里选 **1080p**。

### 5.3 看 HUD

默认收起以保持画面简洁，点击悬浮工具栏「文件传输」右侧的「**详情**」按钮展开统计面板：

- **第一行**：`fps · ms 延迟 · Mbps`（其中「延迟」是控制通道 RTT，量不到视频排队）。
- **第二行**（双端新版出现）：`画面 X ms（峰值 Y）· 码率 实际/目标 M · 解码 Z ms · 限流 N 帧`——**真正的画面延迟看「画面」**。
- **最后一行**：远程分辨率 · 编码器 · 编码耗时 · 中转节点。

### 5.4 场景清单

| 操作 | 预期 |
|---|---|
| 滚动长网页、拖动窗口 10 秒以上 | FPS 约 55–60；「画面」约等于「延迟」+ 30–80 ms，**不随时间增长** |
| 窗口里播放视频 | ABR 稳定在链路以下（5M 中转约 4–4.5 Mbps）；允许降画质，不出现秒级延迟 |
| 记事本打字、点菜单 | 立刻响应（< 0.1 s） |
| 拖动顶部悬浮工具栏到任意位置 / 双击手柄 | 工具栏平滑移动且不向远端泄漏点击；弹框与 HUD 自动防遮挡翻转；双击手柄复位 |
| 打开「文件传输」独立窗口，切到主窗或桌面再切回 | 非置顶普通窗口（点桌面可退后）；子窗激活时不向远端泄漏按键；支持本地↔远程文件夹递归互拖、Ctrl/Shift 多选、新建目录；下载被占用/不可读文件时及时报错且可继续传输其他文件 |
| 工具栏「画质」里切换 1080p / 原始分辨率 | 短暂刷新后恢复流畅 |
| 远端 `Ctrl+C` / 本机 `Ctrl+V` 双向复制文字与小图片 | 双向粘贴正常；**连接前**复制的文字（≤ 256 KiB）连上后可直接粘贴 |
| 复制一张大截图（剪贴板图片） | 键鼠可能短暂卡顿，**属已知架构遗留**（见 [backlog.md](backlog.md)） |
| 会话中按 `Win+L`（或发 `Ctrl+Alt+Del`）锁屏再输入密码解锁（SYSTEM 服务） | 锁屏与解锁画面均 < 1 s 跟随，**不需要断开重连**（坑 #22）。重复 3 次 |
| 触发被控端 UAC 弹窗（如管理员打开 PowerShell）并关闭 | 切入安全桌面可点「是/否」，切回 `Default` 桌面**不黑屏**、不卡键/粘左键、不常驻黄色 UIPI 误报横幅，UAC 期间复制的剪贴板切回后正常送达（坑 #27） |
| 被控端锁屏熄屏 2 分钟后再发起连接 | 能连上（可能先黑屏或旧锁屏），动鼠标后唤醒显示锁屏并可解锁 |
| 局域网直连（TCP `19444` 或改端口）及 OTA 升级后直连 | 开启直连或改端口自动放行防火墙规则 `FlashDesk Direct TCP`，OTA 切槽后局域网直连仍通（坑 #28） |

> 排障日志线索：
> - 剪贴板：查 `clipboard: sending local …` / `clipboard: applied …` / `local clipboard busy/locked`（只记类型与字节数，不记内容）。
> - 锁屏/UAC 切桌面：查被控端 `C:\ProgramData\FlashDesk\flashdesk-agent.log` 中的 `input desktop changed`、`capture worker started on desktop`、`DXGI duplication of … lost`。

---

## 6. 出问题时请收集

> 各日志文件的完整路径见 [OPERATIONS.md](OPERATIONS.md) §一。

1. **HUD 截图**：点击工具栏「详情」展开的全部统计行。
2. **主控端日志**：`flashdesk.log`；主界面打不开时另附 `flashdesk-error.log`。
3. **被控端日志**：装了服务的取 `flashdesk-agent.log` 和 `base-service.log`，提权操作报错另取 `flashdesk-elevated.log`；没装服务的取 `flashdesk.log`。
4. **基准输出**：被控端机器第 4 步 `--link-bench` 完整输出。
5. **锁屏连不上**：记录连接时间、锁屏时长与显示器是否熄灭，在 `flashdesk-agent.log` 按时间定位是否出现 `host session started`、`capture worker started on desktop 'Winlogon'`、`no DXGI frame … after 500ms`、`capture worker cannot attach to the input desktop` 或 `capture re-open failed`或 `抓屏初始化失败`。

---

## 7. AI 在虚拟机上单机自测 GUI（2026-11-27 实测，v0.1.1；版本变了以实测为准）

> 用户的服务器不参与时，AI 在开发虚拟机（4 vCPU、无硬件编码、屏幕 1918×918，Claude 桌面版占右半屏）上同时起被控端和主控端做端到端。

### 7.1 起被控端和主控端
- GUI 从 v0.1.1 起单实例（`Local\FlashDeskGuiSingleInstance`），同机开不了两个 GUI。被控端用无界面模式：`flashdesk.exe --agent --config host.json`（心跳写到 `C:\ProgramData\FlashDesk\agent.status.json`）；主控端用普通 GUI：`--config viewer.json`。
- 身份：`flashdesk-relay init-root` + `issue-bundle`（不用 `--relay`）；配置 JSON 为 `{bundle, selected_relay_id: null, allow_incoming, direct_listen_port, ...}`。
- 连接：首页「局域网 / IP 直连」输入框（窗口在 0,0,1100,870 时约在客户区 340,607）。虚拟机装了中文拼音输入法，地址先放剪贴板，再 Ctrl+A / Ctrl+V / Enter，不要逐字输入。
- 只从 `C:\Rust\target-flashdesk\release\flashdesk.exe`（或项目 `target\release\`）运行：旧版虚拟机上只有这两个路径有 Windows 防火墙放行规则，换新路径监听 0.0.0.0 会弹防火墙对话框（注：v0.1.12 起已改按端口放行规则 `FlashDesk Direct TCP`，若环境尚未添加该规则仍适用此路径限制）。

### 7.2 截图与点击
- glow 窗口用 `PrintWindow` 截出来是空白，改用 `Graphics.CopyFromScreen`。egui 没有 UIA 树，只能按屏幕坐标用 `SendInput` 点击，点完把光标移出窗口。
- Claude 桌面版在右半屏，注入的输入可能落进它：测试目标窗口设 TopMost，先空跑一次确认落点。
- 用 `-WindowStyle Hidden` 起的 WinForms 辅助窗会一直隐藏（第一次 `ShowWindow` 用的是 SW_HIDE），要 `ShowWindow(h, 5)`。PowerShell 调 `FindWindow` 传 `[NullString]::Value`，不要传 `$null`（会变成空字符串）。PowerShell 变量不分大小写：带 `$H` 参数的函数里别再起局部变量 `$h`。
- 低分辨率检查：把客户区缩到 640×440（`MoveWindow` 会无视最小尺寸）。

### 7.3 同机回环的坑
- 主控端转发的每个点击、按键都会注回真实桌面。键盘端到端要在被控端直连端口前加一个延迟代理（Python asyncio，主控→被控延迟 0.7 秒）：在远程画面里点目标窗口的图像，在延迟内按完键，让被控端注入到已获焦的目标窗口而不是主控端。用目标窗口自己的按键日志核对，并用旧版本跑一次基线对比。
- 远程虚拟显示器浮窗打开时，或文件窗口处于嵌入模式 / 前台获焦时输入转发会暂停（v0.1.9 起独立文件传输子窗打开但未获焦时不暂停主窗转发）；`mouse_event` 的滚轮只送达有焦点的窗口。
- 结束测试实例按记下的 PID 结束，不要按进程名 `Stop-Process`（会误杀，自动模式也会拦）。
