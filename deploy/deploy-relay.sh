#!/usr/bin/env bash
set -euo pipefail

# FlashDesk Ubuntu Relay Server One-Click Deployment Script
# Installs static relay binary, applies BBR + 32MB TCP tuning, and configures systemd.

PORT=""
ROOT_PUBKEY=""
BINARY_PATH=""
UNINSTALL=0

usage() {
    cat <<EOF
用法: sudo bash $0 [选项]
选项:
  --port <端口>            监听 TCP 端口（默认 9442，推荐 443 可过企业防火墙）
  --root-pubkey <Base64>   从 Windows 客户端「设置与密钥」复制的个人根公钥
  --binary <路径>          flashdesk-relay Linux 二进制路径（默认自动查找同目录 flashdesk-relay-linux-x86_64）
  --uninstall              停止并卸载 flashdesk-relay 服务
  -h, --help               显示帮助
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --port)
            PORT="${2:-}"
            shift 2
            ;;
        --root-pubkey)
            ROOT_PUBKEY="${2:-}"
            shift 2
            ;;
        --binary)
            BINARY_PATH="${2:-}"
            shift 2
            ;;
        --uninstall)
            UNINSTALL=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "未知参数: $1"
            usage
            exit 1
            ;;
    esac
done

if [[ "${EUID}" -ne 0 ]]; then
    echo "❌ 请使用 root 或 sudo 运行此脚本（例如: sudo bash $0）"
    exit 1
fi

if [[ "${UNINSTALL}" -eq 1 ]]; then
    echo "正在停止并卸载 flashdesk-relay..."
    systemctl disable --now flashdesk-relay >/dev/null 2>&1 || true
    rm -f /etc/systemd/system/flashdesk-relay.service
    systemctl daemon-reload
    rm -rf /opt/flashdesk
    echo "✅ 已卸载服务（配置文件 /etc/flashdesk/relay.toml 已保留，如需清理请手动删除）。"
    exit 0
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if [[ -z "${BINARY_PATH}" ]]; then
    if [[ -f "${SCRIPT_DIR}/flashdesk-relay-linux-x86_64" ]]; then
        BINARY_PATH="${SCRIPT_DIR}/flashdesk-relay-linux-x86_64"
    elif [[ -f "${SCRIPT_DIR}/flashdesk-relay" ]]; then
        BINARY_PATH="${SCRIPT_DIR}/flashdesk-relay"
    fi
fi

# Interactive prompts if flags were omitted
if [[ -z "${PORT}" ]]; then
    read -r -p "请输入监听端口 [默认 9442，如需伪装 HTTPS 端口可填 443]: " input_port || true
    PORT="${input_port:-9442}"
fi

if ! [[ "${PORT}" =~ ^[0-9]+$ ]] || (( PORT < 1 || PORT > 65535 )); then
    echo "❌ 无效端口号: ${PORT}"
    exit 1
fi

if [[ -z "${ROOT_PUBKEY}" ]] && [[ -f /etc/flashdesk/relay.toml ]]; then
    existing_pk="$(grep -E '^root_pubkey_b64' /etc/flashdesk/relay.toml | head -n1 | sed -E 's/.*"([^"]+)".*/\1/' || true)"
    if [[ -n "${existing_pk}" ]]; then
        echo "检测到已有配置文件中的根公钥: ${existing_pk}"
        ROOT_PUBKEY="${existing_pk}"
    fi
fi

if [[ -z "${ROOT_PUBKEY}" ]]; then
    read -r -p "请粘贴客户端「设置与密钥」中的个人根公钥 (Base64): " ROOT_PUBKEY
fi

if [[ -z "${ROOT_PUBKEY}" ]]; then
    echo "❌ 根公钥不能为空！"
    exit 1
fi

echo "[1/5] 准备中转服务端二进制..."
mkdir -p /opt/flashdesk /etc/flashdesk

if [[ -n "${BINARY_PATH}" ]] && [[ -f "${BINARY_PATH}" ]]; then
    install -m 0755 "${BINARY_PATH}" /opt/flashdesk/flashdesk-relay
elif [[ -f "${SCRIPT_DIR}/../Cargo.toml" ]]; then
    echo "未找到预编译 Linux 二进制，尝试在当前 Ubuntu 上从源码编译..."
    if ! command -v cargo >/dev/null 2>&1; then
        apt-get update -y
        apt-get install -y curl build-essential pkg-config
        curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
        # shellcheck source=/dev/null
        source "${HOME}/.cargo/env"
    fi
    (cd "${SCRIPT_DIR}/.." && cargo build --release -p relay-server)
    BUILT_BIN="${SCRIPT_DIR}/../target/release/flashdesk-relay"
    if [[ ! -f "${BUILT_BIN}" ]]; then
        BUILT_BIN="$(find "${SCRIPT_DIR}/.." -name flashdesk-relay -type f -executable | head -n1 || true)"
    fi
    if [[ -z "${BUILT_BIN}" ]] || [[ ! -f "${BUILT_BIN}" ]]; then
        echo "❌ 源码编译后未找到 flashdesk-relay 二进制"
        exit 1
    fi
    install -m 0755 "${BUILT_BIN}" /opt/flashdesk/flashdesk-relay
else
    echo "❌ 未找到 flashdesk-relay-linux-x86_64，请将其与 deploy-relay.sh 放在同一目录或通过 --binary 指定。"
    exit 1
fi

echo "[2/5] 创建系统服务账号并写入 /etc/flashdesk/relay.toml..."
if ! id -u flashdesk >/dev/null 2>&1; then
    useradd --system --no-create-home --shell /usr/sbin/nologin flashdesk
fi

cat > /etc/flashdesk/relay.toml <<EOF
listen_addr = "0.0.0.0:${PORT}"
root_pubkey_b64 = "${ROOT_PUBKEY}"
revoked_device_ids = []
pending_timeout_secs = 15
EOF
chown -R flashdesk:flashdesk /opt/flashdesk /etc/flashdesk
chmod 0640 /etc/flashdesk/relay.toml

echo "[3/5] 开启内核 BBR 拥塞控制与大缓冲区优化..."
modprobe tcp_bbr >/dev/null 2>&1 || true
cat > /etc/sysctl.d/99-flashdesk-bbr.conf <<'EOF'
net.core.default_qdisc = fq
net.ipv4.tcp_congestion_control = bbr
net.core.rmem_max = 33554432
net.core.wmem_max = 33554432
net.ipv4.tcp_rmem = 4096 87380 33554432
net.ipv4.tcp_wmem = 4096 65536 33554432
net.ipv4.tcp_slow_start_after_idle = 0
net.ipv4.tcp_mtu_probing = 1
EOF
sysctl -p /etc/sysctl.d/99-flashdesk-bbr.conf >/dev/null 2>&1 || sysctl --system >/dev/null 2>&1 || true

echo "[4/5] 安装并启动 systemd 服务 flashdesk-relay..."
cat > /etc/systemd/system/flashdesk-relay.service <<'EOF'
[Unit]
Description=FlashDesk Encrypted Multi-Channel Relay Server
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=flashdesk
Group=flashdesk
StateDirectory=flashdesk
ExecStart=/opt/flashdesk/flashdesk-relay serve --config /etc/flashdesk/relay.toml --state-dir /var/lib/flashdesk
Restart=always
RestartSec=3
LimitNOFILE=65535
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
NoNewPrivileges=true
ProtectSystem=strict
ReadOnlyPaths=/etc/flashdesk
PrivateTmp=true

[Install]
WantedBy=multi-user.target
EOF

systemctl daemon-reload
systemctl enable flashdesk-relay >/dev/null
systemctl restart flashdesk-relay

# ---- 放行端口：主机防火墙登记 ----
# 是否存在主机防火墙以 `nft list ruleset` 为准：没装 ufw/firewalld ≠ 没有主机防火墙。
# 本段只输出指引并设置 FIREWALL_MANUAL_NEEDED 标志，不提前退出；
# [5/5] 服务校验照常执行，脚本末尾再按标志统一决定退出码。
PORT_OPENED=0
FIREWALL_MANUAL_NEEDED=0
if command -v ufw >/dev/null 2>&1 && ufw status | grep -q "Status: active"; then
    echo "检测到 UFW 防火墙已启用，正在放行 TCP ${PORT}..."
    ufw allow "${PORT}/tcp" >/dev/null
    PORT_OPENED=1
fi

NFT_RULESET=""
if command -v nft >/dev/null 2>&1; then
    NFT_RULESET="$(nft list ruleset 2>/dev/null || true)"
fi

# 只在"确实存在会拦入站的规则"时才要求手动登记：挂在 input hook 上的链，
# policy 为 drop，或链内有 reject/drop 规则。docker/nat 等表（FORWARD policy drop、
# nat 链、docker 隔离链 drop）不属于入站拦截，避免把这类机器误判为部署失败。
INPUT_BLOCKING=0
if [[ "${PORT_OPENED}" -eq 0 ]] && [[ -n "${NFT_RULESET}" ]] && awk '
    /^[ \t]*chain[ \t]/ { in_chain = 1; is_input = 0 }
    /hook input/ { if (in_chain) is_input = 1 }
    is_input && /policy drop/ { blocking = 1 }
    is_input && /(^|[ \t;])(reject|drop)([ \t;]|$)/ { blocking = 1 }
    /^[ \t]*}[ \t]*$/ { in_chain = 0; is_input = 0 }
    END { exit (blocking ? 0 : 1) }
' <<<"${NFT_RULESET}"; then
    INPUT_BLOCKING=1
fi

if [[ "${PORT_OPENED}" -eq 0 ]]; then
    if command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --state >/dev/null 2>&1; then
        # firewalld 统一管理 nftables 规则：手动 nft insert 会被其重载冲掉，必须走 firewall-cmd。
        FIREWALL_MANUAL_NEEDED=1
        cat <<EOF
❌ firewalld 正在运行，TCP ${PORT} 需通过 firewall-cmd 登记（手动 nft insert 会被 firewalld 重载冲掉）：
   1) 永久放行: sudo firewall-cmd --permanent --add-port=${PORT}/tcp
   2) 重载生效: sudo firewall-cmd --reload
   3) 确认登记: sudo firewall-cmd --list-ports 输出应包含 ${PORT}/tcp
   4) 云厂商安全组同步放行 TCP ${PORT}（主机防火墙 + 安全组两层登记，缺一不可）。
   5) 用白名单以外的出口（如手机关 Wi-Fi 走 4G/5G）验证外网可达。
   服务状态以 [5/5] 的实测结果为准。
EOF
    elif [[ "${INPUT_BLOCKING}" -eq 1 ]]; then
        # 脚本不自动修改生产防火墙，也不自动判定"已放行"：
        # output 链、docker 表或其它表里的 accept 并不能豁免 input 链的拦截规则。
        FIREWALL_MANUAL_NEEDED=1
        cat <<EOF
❌ 检测到主机 nftables 存在会拦截入站的规则（input hook 链 policy drop 或含 reject/drop），TCP ${PORT} 需手动登记！
   没装 ufw 不等于没有主机防火墙。本脚本不会自动修改或核验 nftables 规则，请按以下步骤登记：
   1) 查看 input 链与链尾兜底 reject 的 handle（常见为 table inet filter 的 input 链）:
      sudo nft -a list ruleset
   2) 在拦截规则之前插入放行规则（必须带 handle；裸 add 会追加到 reject 之后永远匹配不到，
      不带 handle 的 insert 会插到链首、绕过黑名单规则）:
      sudo nft insert rule inet filter input handle <reject的handle> tcp dport ${PORT} accept
      （table/chain 名以第 1 步实际输出为准；若链为 policy drop 且无显式 reject，
       accept 加在黑名单 drop 规则之前即可，policy 在链内所有规则之后才生效）
      插入后执行 sudo nft -a list chain inet filter input，确认新规则位于拦截规则之前、黑名单之后。
   3) 持久化（运行时规则重启即丢）: 先 sudo cp -p /etc/nftables.conf /etc/nftables.conf.bak 备份，
      再把 TCP ${PORT} 加进 /etc/nftables.conf 对应端口清单；
      只用 sudo nft -c -f /etc/nftables.conf 校验，切勿用 nft -f 直接加载
      （配置开头的 flush ruleset 会清掉 docker 经 iptables-nft 建的表，容器网络当场中断）。
   4) 云厂商安全组同步放行 TCP ${PORT}（主机防火墙 + 安全组两层登记，缺一不可）。
   5) 用白名单以外的出口（如手机关 Wi-Fi 走 4G/5G）验证外网可达。
   服务状态以 [5/5] 的实测结果为准。
EOF
    elif [[ -n "${NFT_RULESET}" ]]; then
        echo "ℹ️ 检测到 nftables 规则（如 docker/nat 表），未发现会拦截入站的 input 链规则；请自行确认 TCP ${PORT} 入站可达。"
    else
        echo "ℹ️ 未检测到生效的主机防火墙规则（ufw 未启用，nft 规则集为空或 nft 不可用）。"
    fi
fi

# 局限：共存警告只识别 inet 形态的手写表；自定义 ip/ip6 表不覆盖
# （ufw 自身经 iptables-nft 占用 ip filter 等表名，按表名区分需解析 ufw-* 链名，复杂度较高）。
if [[ "${PORT_OPENED}" -eq 1 ]] && grep -q "^table inet " <<<"${NFT_RULESET}"; then
    echo "⚠️ UFW 已放行端口，但主机上还存在手写 nftables 规则（table inet ...）："
    echo "   UFW 规则不影响其它表的兜底 reject，请用 sudo nft -a list ruleset 确认 TCP ${PORT} 在那些表里也被放行。"
fi

echo "[5/5] 校验服务运行状态..."
sleep 1
SERVICE_FAILED=0
if systemctl is-active --quiet flashdesk-relay; then
    echo "✅ FlashDesk 中转服务端已成功运行！"
    echo "   - 监听地址: 0.0.0.0:${PORT}"
    echo "   - 拥塞算法: $(sysctl -n net.ipv4.tcp_congestion_control 2>/dev/null || echo unknown)"
    ss -tlnp 2>/dev/null | grep ":${PORT} " || true
    echo ""
    echo "⚠️ 请确认云厂商控制台安全组已放行 TCP ${PORT} 端口！"
    echo "   查看实时日志: sudo journalctl -u flashdesk-relay -f"
else
    echo "❌ 服务启动失败，最近日志如下:"
    journalctl -u flashdesk-relay -n 30 --no-pager || true
    SERVICE_FAILED=1
fi

# 统一退出判定（不在防火墙段提前退出）：服务失败优先；其次防火墙需手动登记。
if [[ "${SERVICE_FAILED}" -eq 1 ]]; then
    exit 1
fi
if [[ "${FIREWALL_MANUAL_NEEDED}" -eq 1 ]]; then
    echo "❌ 部署未完成：TCP ${PORT} 的主机防火墙登记需按上方指引手动完成，完成后用白名单以外出口实测连通。"
    exit 1
fi
