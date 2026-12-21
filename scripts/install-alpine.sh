#!/bin/sh
set -eu

echo "=== rust-diskless Alpine Linux 安装脚本 ==="

if [ "$(id -u)" -ne 0 ]; then
  echo "请使用 root 权限运行本脚本。"
  exit 1
fi

echo "[1/5] 安装依赖包 (qemu-img, qemu-tools, scsi-tgt, scsi-tgt-openrc, curl)..."
if ! apk add --no-cache qemu-img qemu-tools scsi-tgt scsi-tgt-openrc iproute2 ca-certificates util-linux curl; then
  echo "提示: 若提示找不到 scsi-tgt，请确认 /etc/apk/repositories 已取消注释 community 源并执行 apk update。"
  apk add --no-cache qemu-img qemu-tools scsi-tgt iproute2 ca-certificates util-linux curl || \
    apk add --no-cache qemu-img scsi-tgt iproute2 ca-certificates util-linux curl
fi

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

echo "[4/5] 准备 iPXE 引导文件（本地不存在时从 boot.ipxe.org 下载）..."
download_ipxe() {
  name="$1"
  url="$2"
  dst="/var/lib/rust-diskless/tftp/${name}"
  if [ -f "$dst" ]; then
    echo "  已存在: ${dst}"
    return 0
  fi
  if curl -fsSL --connect-timeout 15 --max-time 60 "$url" -o "$dst"; then
    echo "  已下载: ${name} -> ${dst}"
  else
    rm -f "$dst"
    echo "  警告: 下载 ${name} 失败 (${url})，可稍后在 WebUI「引导文件」页面手动上传"
  fi
}

download_ipxe "undionly.kpxe" "https://boot.ipxe.org/undionly.kpxe"
download_ipxe "ipxe.efi" "https://boot.ipxe.org/x86_64-efi/ipxe.efi"
download_ipxe "snponly.efi" "https://boot.ipxe.org/x86_64-efi/snponly.efi"
download_ipxe "ipxe-arm64.efi" "https://boot.ipxe.org/arm64-efi/ipxe.efi"


if [ ! -f /var/lib/rust-diskless/tftp/autoexec.ipxe ]; then
  LOCAL_IP="$(ip route get 223.5.5.5 2>/dev/null | awk '{for(i=1;i<=NF;i++) if($i=="src") print $(i+1)}' | head -n1 || true)"
  [ -z "$LOCAL_IP" ] && LOCAL_IP="192.168.1.10"
  cat > /var/lib/rust-diskless/tftp/autoexec.ipxe <<IPXE_EOF
#!ipxe
echo === rust-diskless autoexec ===
dhcp || echo DHCP failed
chain --replace --autofree http://${LOCAL_IP}:8080/boot/\${net0/mac}.ipxe || echo Boot failed && sleep 5 && shell
IPXE_EOF
  echo "  已生成默认 /var/lib/rust-diskless/tftp/autoexec.ipxe (Server IP: ${LOCAL_IP}，如不对请手动修改)"
fi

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
