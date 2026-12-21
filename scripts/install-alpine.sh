#!/bin/sh
set -eu

echo "=== rust-diskless Alpine Linux 安装脚本 ==="

if [ "$(id -u)" -ne 0 ]; then
  echo "请使用 root 权限运行本脚本。"
  exit 1
fi

echo "[1/5] 安装依赖包 (qemu-img, qemu-tools, tgt, ipxe)..."
apk add --no-cache qemu-img qemu-tools tgt ipxe iproute2 ca-certificates util-linux || \
  apk add --no-cache qemu-img tgt iproute2 ca-certificates util-linux

echo "[2/5] 创建目录结构..."
mkdir -p /etc/rust-diskless \
         /var/lib/rust-diskless/images \
         /var/lib/rust-diskless/tftp \
         /var/lib/rust-diskless/logs \
         /dev/shm/rust-diskless

echo "[3/5] 复制二进制与配置文件..."
SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
ROOT_DIR="$(dirname "$SCRIPT_DIR")"

if [ -f "${ROOT_DIR}/rust-diskless" ]; then
  cp "${ROOT_DIR}/rust-diskless" /usr/local/bin/rust-diskless
  chmod +x /usr/local/bin/rust-diskless
fi

if [ ! -f /etc/rust-diskless/config.toml ] && [ -f "${ROOT_DIR}/config.example.toml" ]; then
  cp "${ROOT_DIR}/config.example.toml" /etc/rust-diskless/config.toml
  sed -i 's|data_dir = "./data"|data_dir = "/var/lib/rust-diskless"|g' /etc/rust-diskless/config.toml
fi

echo "[4/5] 尝试复制系统自带的 iPXE 引导文件..."
for f in undionly.kpxe ipxe.efi snponly.efi; do
  for src in "/usr/share/ipxe/${f}" "/usr/lib/ipxe/${f}" "/usr/share/qemu/${f}"; do
    if [ -f "$src" ] && [ ! -f "/var/lib/rust-diskless/tftp/${f}" ]; then
      cp "$src" "/var/lib/rust-diskless/tftp/${f}"
      echo "  已复制 ${src} -> /var/lib/rust-diskless/tftp/${f}"
    fi
  done
done

echo "[5/5] 安装 OpenRC 服务并加载 nbd 模块..."
if [ -f "${ROOT_DIR}/openrc/rust-diskless" ]; then
  cp "${ROOT_DIR}/openrc/rust-diskless" /etc/init.d/rust-diskless
  chmod +x /etc/init.d/rust-diskless
  rc-update add tgtd default 2>/dev/null || true
  rc-update add rust-diskless default 2>/dev/null || true
fi

modprobe nbd max_part=16 2>/dev/null || echo "警告: 未能加载 nbd 内核模块（如仅使用 raw/img 文件或 mock 模式可忽略）"

echo ""
echo "安装完成！"
echo "1. 检查并编辑配置: /etc/rust-diskless/config.toml"
echo "2. 启动 tgtd 与服务: rc-service tgtd start && rc-service rust-diskless start"
echo "3. 打开 WebUI: http://<本机IP>:8080"
