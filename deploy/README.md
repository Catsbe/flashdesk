# FlashDesk Ubuntu 中转服务器一键部署指南

支持同时部署多台自建节点（例如：**国内 5M 节点**用于低延迟控屏，**海外 1G 节点**用于大文件高速传输，两个节点填同一把个人根公钥即可全机互通）。

---

## 一、准备工作

1. 在任一台 Windows 电脑打开 `FlashDesk`：
   - 首次引导点击「**初始化主电脑（生成根密钥）**」（或进入「**设置 → 身份与设备绑定**」点击「**生成个人根密钥（主电脑）**」）。
   - 在「**设置 → 身份与设备绑定**」复制根公钥，或直接点「**复制一键部署命令**」。
2. 将以下两个文件上传到你的 Ubuntu 服务器同一目录（例如 `/tmp/flashdesk/`）：
   - `deploy-relay.sh`（仓库内）
   - `flashdesk-relay-linux-x86_64`（本地交叉编译产出的静态 Linux x86_64 二进制，已 gitignore 不入库；构建命令见 [../docs/TESTING.md](../docs/TESTING.md) §2）

---

## 二、一键部署命令

SSH 登录 Ubuntu 服务器后执行：

```bash
cd /tmp/flashdesk
sudo bash deploy-relay.sh --port 9442 --root-pubkey "粘贴你复制的根公钥"
```

> **穿透公司严格防火墙小技巧**：如果公司网络屏蔽非标端口，可以把 `--port 9442` 改为 `--port 443`（脚本已自动授予 `CAP_NET_BIND_SERVICE` 权限，安全监听 443 端口）。

部署脚本会自动完成：
1. 安装静态二进制至 `/opt/flashdesk/flashdesk-relay`
2. 创建配置文件 `/etc/flashdesk/relay.toml`
3. 开启内核 **BBR** + 32MB TCP 缓冲（显著提升海外高延迟链路的大文件吞吐）
4. 注册 `systemd` 后台服务（默认带 `--state-dir /var/lib/flashdesk`，开机自启、崩溃自动拉起）并验证运行状态
5. 防火墙处理与拦截检测：
   - 若启用了 `ufw`，自动执行 `ufw allow <端口>/tcp`（若同时检测到手写 `table inet` nftables 规则会额外打印核对提醒）；
   - 若未启用 `ufw`，脚本会以 `nft list ruleset` 为准扫描 `input` hook 链：
     - 检测到 `firewalld` 运行或手写 `nftables` 存在 `policy drop` / `reject` / `drop` 拦截规则时，**绝不自动改生产防火墙**，会在完成服务启动校验后输出分步手动登记指引并以非零退出码提醒；
     - 若宿主机仅存在 Docker 等 `nat`/`forward` 表而无 `input` 链拦截规则，会打印提示并正常退出成功。

> **提醒**：
> - 请同步在阿里云 / 腾讯云 / 海外云厂商控制台的**安全组 / 云防火墙**中放行对应 TCP 端口（`9442` 或 `443`）。
> - 手动在原生 `nftables` 热放行端口时，必须把规则插在链尾 `reject` / `drop` 之前（`sudo nft insert rule inet filter input handle <reject_handle> tcp dport <端口> accept`）；持久化改 `/etc/nftables.conf` 后**只用 `sudo nft -c -f /etc/nftables.conf` 校验**，若宿主机跑了 Docker，**切勿直接 `nft -f` / `flush ruleset` 或整表重启 `nftables`**，否则会清空 Docker 转发与 NAT 规则导致容器断网。

---

## 三、常用运维命令

```bash
# 查看运行状态
sudo systemctl status flashdesk-relay

# 查看实时日志（排查握手/接单超时需通过 systemd drop-in 临时设 RUST_LOG=debug）
sudo journalctl -u flashdesk-relay -f

# 吊销某台丢失设备的权限：在主电脑客户端「设置 → 已签发设备与远程吊销」直接点「吊销」即可实时生效
# （持久化在 /var/lib/flashdesk/revoked.json）；如需手工配置也可编辑 relay.toml 后重启
sudo nano /etc/flashdesk/relay.toml
sudo systemctl restart flashdesk-relay

# 卸载服务
sudo bash deploy-relay.sh --uninstall
```

---

## 四、升级中转二进制

当前中转端支持：
1. **控屏/视频通道低延迟**：32 KB 转发缓冲 + `TCP_NOTSENT_LOWAT`（File 隧道转发缓冲与 `UpdateChannel` 下载分块上限为 512 KB），配合客户端帧确认流控将 5M 小水管画面延迟压在 ~100 ms 量级。
2. **`UpdateChannel` 差量补丁分发与远程检查更新转发**（需保持 `--state-dir /var/lib/flashdesk`，[deploy-relay.sh](deploy-relay.sh) 已默认开启，更新包存放于 `/var/lib/flashdesk/updates/`，详见 [../docs/AUTO_UPDATE_AND_INSTALLER.md](../docs/AUTO_UPDATE_AND_INSTALLER.md)）。

只需替换二进制，配置与部署脚本不变：

```bash
sudo systemctl stop flashdesk-relay
sudo install -m 755 flashdesk-relay-linux-x86_64 /opt/flashdesk/flashdesk-relay
sudo systemctl start flashdesk-relay
```
