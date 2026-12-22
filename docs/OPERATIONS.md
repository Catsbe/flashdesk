# FlashDesk 日志设计与日常维护

> 日志文件的位置、轮转和内容规则以本文为准；测试与真机联调见 [TESTING.md](TESTING.md)，历史故障根因见 [PITFALLS.md](PITFALLS.md)，中转服务器命令见 [deploy/README.md](../deploy/README.md)。

---

## 一、日志设计

### 1. 写在哪

| 谁写的 | 文件 | 说明 |
| :--- | :--- | :--- |
| 主界面（主控端，或没装服务时的被控端） | `%USERPROFILE%\.flashdesk\flashdesk.log` | 传了 `--config <路径>` 时写在该配置文件同级 |
| 主界面启动失败或崩溃 | `%USERPROFILE%\.flashdesk\flashdesk-error.log` | 同时弹窗；**每次覆盖，只留最近一次** |
| 被控代理（装了服务的被控端） | `C:\ProgramData\FlashDesk\flashdesk-agent.log` | 被控端排障先看这份 |
| 系统服务 | `<安装目录>\logs\base-service.log` | 拉起代理、切换版本；行首时间是 Unix 秒 |
| 需要管理员权限的操作（装卸、启停服务，同步配置，应用更新，放行防火墙） | `C:\ProgramData\FlashDesk\flashdesk-elevated.log` | 目录写不了时改写到 `%TEMP%\flashdesk-elevated.log` |
| 旧便携版服务 | `C:\ProgramData\FlashDesk\flashdesk-service.log` | 仅兼容旧部署 |
| 中转服务器 | systemd 日志：`journalctl -u flashdesk-relay` | 不另写文件 |

`--self-test` 和 `--link-bench` 只输出到控制台。安装器和卸载程序目前没有日志文件（见 [backlog.md](backlog.md)）。

### 2. 轮转与级别

- Windows 端日志一律追加写。**程序启动时**若超过 8 MiB，就改名为 `<文件名>.old`（只留一份旧的）再写新文件；运行中途不切，所以长期不重启的进程可能超过 8 MiB，下次启动会自动处理。
- 默认级别 `info`，可用环境变量 `RUST_LOG` 调整（如 `RUST_LOG=debug`）；`base-service.log` 没有级别开关。
- 中转端的握手超时、接单超时在 `debug` 级别，默认看不到，临时打开的办法见 [deploy/README.md](../deploy/README.md) §三。

### 3. 记什么

- 会话开始与结束、通道异常、解码器选择、主控端内存。
- 抓屏切换桌面、降级和重建。
- **启动失败必须落盘**：抓屏或编码起不来时，被控端以 `ERROR` 写下完整原因，文字与主控端看到的提示一致（[host_session.rs](../crates/desk-app/src/net/host_session.rs) 的 `abort_stream`）。
- 文件传输失败（带路径）、目录过大无法列出。
- 剪贴板同步只记类型和字节数。
- 服务操作的参数与失败原因、版本切换。

### 4. 绝不记

- 根密钥 `root.key`、设备凭证（`fdesk://` 短码、`.fdesk` 文件）、`config.json` 的内容。
- 剪贴板内容、文件内容、按键。

新增日志时，不要用 `{:?}` 整个打印 `AppConfig`、`DeviceBundle`、`RootKeypair`、`ClipboardData`、`InputEvent`，只写需要的字段。现有一处例外待改，见 [backlog.md](backlog.md)「输入同步告警」。

日志里会有设备名、IP 和文件路径，发给外部前先遮掉。

### 5. 出了问题先看哪份

| 现象 | 先看 | 搜什么 |
| :--- | :--- | :--- |
| 一连上就断，或提示抓屏、编码失败 | 被控端 `flashdesk-agent.log` | `抓屏初始化失败`、`编码线程启动失败`、`编码器初始化失败` |
| 锁屏、解锁、UAC 弹窗后黑屏 | 被控端 `flashdesk-agent.log` | 关键字见 [TESTING.md](TESTING.md) §5.4 |
| 停止、重启、卸载服务提示失败 | `flashdesk-elevated.log` | `--stop-service failed`、`--restart-service failed`、`--uninstall-service failed`、`没有停止` |
| 退出托盘后被控服务还在 | `flashdesk.log` | `failed to stop FlashDeskService on app exit` |
| 被控端一直离线 | `base-service.log`，再看中转服务器日志 | 中转端搜 `device online`、`device offline`、`rejected unauthenticated client` |
| 文件夹下载不全 | 传输列表里的失败原因，再看被控端 `flashdesk-agent.log` | `host download failed`、`too large to send` |
| 剪贴板不同步 | 两端各自的日志 | `clipboard:` |
| 主界面打不开 | `flashdesk-error.log` | 全文 |

需要别人帮忙排查时，按 [TESTING.md](TESTING.md) §6 收集材料。

---

## 二、日常维护

### 1. 定期检查

每月登录中转服务器跑一遍：

```bash
sudo systemctl status flashdesk-relay
sudo journalctl -u flashdesk-relay --since "30 days ago" --all --no-pager | grep -E "WARN|ERROR"
timedatectl
df -h /var/lib/flashdesk
```

| 看哪条 | 正常的样子 | 不正常怎么办 |
| :--- | :--- | :--- |
| 服务状态 | `active (running)` | 看日志找原因，再 `sudo systemctl restart flashdesk-relay` |
| 告警 | 没有，或只有零星 `rejected unauthenticated client`（公网扫描） | 自己的设备被拒：查服务器时间和吊销名单 |
| 时间 | `System clock synchronized: yes` | 修好 NTP；服务器慢 5 分钟以上会拒绝新签发的设备 |
| 磁盘 | 有余量 | 旧更新包发版时自动清理，先查是不是别的程序占用 |

每次发版后，核对各被控端的版本号（主页，或 `C:\ProgramData\FlashDesk\agent.status.json` 的 `version`）与刚发布的一致。不一致就看 `base-service.log`；常驻托盘的主界面要点「立即重启更新」才换新版。

Windows 端日志自动轮转，不用手动清理。设备证书签发时有效期 10 年，不用定期续。

### 2. 要备份的东西

| 位置 | 文件 | 丢了会怎样 |
| :--- | :--- | :--- |
| 主电脑 `%USERPROFILE%\.flashdesk\` | `root.key` | **无法再签发或吊销设备、无法发版**，只能新建根密钥、重绑全部设备并重新部署中转端 |
| 主电脑 `%USERPROFILE%\.flashdesk\` | `config.json` | 丢失节点列表和已签发设备台账 |
| 中转服务器 | `/etc/flashdesk/relay.toml` | 要重新运行部署脚本 |
| 中转服务器 | `/var/lib/flashdesk/revoked.json` | 丢失远程吊销记录，已吊销的设备可能重新连上 |

首次部署、签发或吊销设备、换电脑前各备份一次。这些文件含密钥或安全名单，只存离线介质或加密存储，不进仓库、不发聊天工具。

### 3. 常见操作

| 要做什么 | 去哪看 |
| :--- | :--- |
| 设备丢失，立即吊销 | 主电脑「设置 → 已签发设备与远程吊销」点「吊销」 |
| 发新版本 | [AUTO_UPDATE_AND_INSTALLER.md](AUTO_UPDATE_AND_INSTALLER.md) §七 |
| 升级中转服务器程序 | [deploy/README.md](../deploy/README.md) §四 |
| 连不上、黑屏、卡顿 | 上面「出了问题先看哪份」，再查 [PITFALLS.md](PITFALLS.md) 顶部索引 |

改了代码或配置后要同步哪些文档，见 [AGENTS.md](../AGENTS.md) §5。
