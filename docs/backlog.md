# FlashDesk 待办与可扩展方向（Backlog）

> 本文件是 FlashDesk 仓库内唯一的未完成项与待拍板清单（不在仓库外另建第二份），按需排期推进。

---

## 一、已知遗留与体验优化（待排期）

- [ ] **剪贴板大图片分片 / 独立通道传输**：当前剪贴板图片（≤ 8 MiB PNG）仍是控制通道上的单条消息，大截图传输期间会阻塞后续键鼠事件（帧确认已移到视频通道反向，不受影响）。可改为复用文件通道或分片交错发送。
- [ ] **超大文件夹里的目录联接会计为失败项**：文件夹清单超过 16 MiB 时改为逐个目录列出，这条路径把目录联接（junction）当成普通文件，下载时各报一项失败（其余文件正常）；清单不超限时会直接跳过它们。可在 `list_local_dir_inner` 的条目里区分后跳过。
- [ ] **输入同步告警可能带出按键码**：[crates/desk-app/src/input/win_input.rs](../crates/desk-app/src/input/win_input.rs) 切换桌面失败时用 `{event:?}` 打印整个输入事件，每 5 秒最多一条，可能含单个按键码。应只记事件类型。
- [ ] **安装器与卸载程序没有落盘日志**：`FlashDesk-Setup.exe`、`flashdesk-uninstall.exe` 的失败只弹窗或写控制台，事后查不到。改动后需重打安装包。
- [ ] **`desk-app/build.rs` 去除 WinLibs GCC 版本目录硬编码**：[crates/desk-app/build.rs](../crates/desk-app/build.rs) 当前硬编码 `{mingw}\lib\gcc\x86_64-w64-mingw32\16.2.0`，换装其他版本 WinLibs 会链接失败；可改为动态扫描 `lib\gcc\x86_64-w64-mingw32\` 下实际版本目录。

---

## 二、中长期架构可扩展方向

- [ ] **ABR 与分辨率自动联动**：当自适应码率持续低于 ~2 Mbps 时自动降到 1080p/720p，带宽恢复后再平滑升回。
- [ ] **D3D11 GPU 零拷贝 `BGRA → NV12` 与硬编直通**：被控端用 `ID3D11VideoProcessor` / Compute Shader 将 D3D11 纹理直喂 MF 硬件编码器，主控端改 NV12 纹理 + 着色器转 RGB，进一步降低 2K/4K 下的 CPU 占用。**主人 11-27 定**：5 Mbps 中转下延迟已接近 TCP + 中转的下限（真机 HUD：RTT 18 ms、画面 25 ms），为提速做代码层优化不值得；零拷贝、关垂直同步、UDP/FEC 在主人重提之前不再提议。零代码建议：码率上限 ≤ 4000 kbps、主控端装 HEVC Video Extensions、加中转带宽或走直连（见 `docs/PITFALLS.md`「坑 #12 & #16」）。
- [ ] **音频转发通道**：`protocol::relay::ChannelKind::AudioReserved` 已在协议层与中转层预留，后续可接入 WASAPI Loopback + Opus 独立音频流。
