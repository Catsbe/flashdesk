# FlashDesk 待办与可扩展方向（Backlog）

> 本文件是 FlashDesk 仓库内唯一的未完成项与待拍板清单（不在仓库外另建第二份），按需排期推进。

---

## 一、已知遗留与体验优化（待排期）

- [ ] **剪贴板大图片分片 / 独立通道传输**：当前剪贴板图片（≤ 8 MiB PNG）仍是控制通道上的单条消息，大截图传输期间会阻塞后续键鼠事件（帧确认已移到视频通道反向，不受影响）。可改为复用文件通道或分片交错发送。
- [ ] **目录树扫描条数 / 体积上限保护**：[crates/desk-app/src/transfer/mod.rs](../crates/desk-app/src/transfer/mod.rs) 当前只限制递归深度（`MAX_TRANSFER_DIR_DEPTH = 64`），未限制单次扫描总条数与响应大小；拖放数万文件目录时若 `ScanDirTreeResp` 超出 `MAX_FRAME_LEN`（16 MiB）会导致断流或队头阻塞。
- [ ] **停止服务超时返回判定**：[crates/desk-app/src/service/install.rs](../crates/desk-app/src/service/install.rs) 的 `try_stop_service_direct` 与 `stop_and_uninstall_service` 忽略了 `wait_for_service_stopped(..., 5s)` 返回值（同文件 `stop_service_elevated` 与 `restart_service` 的 `10s` 等待亦然），超时未停稳时可能误判成功。
- [ ] **文件窗本地地址栏无反斜杠盘符规范化**：本地地址栏手输 `"C:"`（不带 `\`）后点击「新建文件夹」时，统一经 `join_win_path` 规范化。
- [ ] **抓屏初始化失败同步落盘被控端日志**：[crates/desk-app/src/net/host_session.rs](../crates/desk-app/src/net/host_session.rs) 抓屏初始化失败目前仅通过 `ControlMsg::Notice` 推给主控端界面，未调用 `tracing::error!` 写入 `flashdesk-agent.log`，锁屏排障时易缺失直接日志线索。
- [ ] **`desk-app/build.rs` 去除 WinLibs GCC 版本目录硬编码**：[crates/desk-app/build.rs](../crates/desk-app/build.rs) 当前硬编码 `{mingw}\lib\gcc\x86_64-w64-mingw32\16.2.0`，换装其他版本 WinLibs 会链接失败；可改为动态扫描 `lib\gcc\x86_64-w64-mingw32\` 下实际版本目录。

---

## 二、中长期架构可扩展方向

- [ ] **ABR 与分辨率自动联动**：当自适应码率持续低于 ~2 Mbps 时自动降到 1080p/720p，带宽恢复后再平滑升回。
- [ ] **D3D11 GPU 零拷贝 `BGRA → NV12` 与硬编直通**：被控端用 `ID3D11VideoProcessor` / Compute Shader 将 D3D11 纹理直喂 MF 硬件编码器，主控端改 NV12 纹理 + 着色器转 RGB，进一步降低 2K/4K 下的 CPU 占用。**主人 11-27 定**：5 Mbps 中转下延迟已接近 TCP + 中转的下限（真机 HUD：RTT 18 ms、画面 25 ms），为提速做代码层优化不值得；零拷贝、关垂直同步、UDP/FEC 在主人重提之前不再提议。零代码建议：码率上限 ≤ 4000 kbps、主控端装 HEVC Video Extensions、加中转带宽或走直连（见 `docs/PITFALLS.md`「坑 #12 & #16」）。
- [ ] **音频转发通道**：`protocol::relay::ChannelKind::AudioReserved` 已在协议层与中转层预留，后续可接入 WASAPI Loopback + Opus 独立音频流。
