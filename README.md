# rust-diskless

专为 **Alpine Linux** 设计的轻量级 **Rust 无盘系统服务端**，内置全功能 **WebUI**，支持 **UEFI 与 Legacy BIOS** 双启动、**ProxyDHCP（绝不干扰主路由 DHCP）**、直接导入 **VHDX / VMDK / QCOW2 / VDI / RAW / IMG / ISO** 等常用虚拟磁盘格式，并采用**临时差分层（CoW Overlay）**机制，让客户机**每次开机/重启都回到绝对干净的初始系统**。

## 核心特性

- **不干扰主路由 DHCP（ProxyDHCP 模式）**：监听 UDP `67` 与 `4011`，仅响应携带 `PXEClient` 标识的网络启动请求，响应包中 `yiaddr` 恒为 `0.0.0.0`，绝不分配 IP 地址，主路由继续正常负责整个局域网的 DHCP。
- **UEFI + Legacy BIOS 双启动支持**：自动解析 DHCP Option 93（客户端架构）与 Option 77（`iPXE` user-class），分别下发 `undionly.kpxe`（Legacy BIOS）、`ipxe.efi`（UEFI x64）、`ipxe-arm64.efi`（UEFI ARM64），也支持在 WebUI 中按客户机 MAC 强制覆盖。
- **内置纯 Rust TFTP 服务**：监听 UDP `69`，支持 RFC 2347/2348/2349（`blksize`、`tsize`、`timeout`）选项协商，无需额外安装 `dnsmasq` 或 `tftpd-hpa`。
- **直接导入常用虚拟磁盘格式**：支持 `.vhdx`、`.vhd`、`.vmdk`、`.qcow2`、`.vdi`、`.raw`、`.img`、`.iso`。支持填写服务器本地路径直接导入，也支持通过浏览器流式上传（大文件不占满内存）。
- **每次重启都是干净系统（无状态临时测试）**：每次客户机启动请求 `/boot/<mac>.ipxe` 时，服务端会自动销毁旧 iSCSI target、断开旧 NBD、删除旧差分层文件，并基于原盘新建一个干净的 `qcow2` 差分层（默认优先放在内存盘 `/dev/shm/rust-diskless`，速度极快且零磁盘磨损）。
- **专为小规模测试设计**：默认限制最多 `2` 台客户机（可在配置或 WebUI 中调整）。
- **全功能内置 WebUI**：单个静态二进制文件内嵌完整中文管理页面，**无任何外部 CDN 依赖**，纯离线内网也可正常访问：
  - 概览仪表盘（服务状态、活跃会话、`/dev/shm` 剩余空间、最近启动事件）
  - 镜像管理（本地路径导入、浏览器上传、设默认、一键转 QCOW2、移除）
  - 客户机管理（自动发现 / 手动添加、绑定镜像、固件模式覆盖、内存/磁盘差分层切换、**一键重置还原点**、**Wake-on-LAN 网络唤醒**）
  - 引导文件管理（检查、上传、删除 TFTP 引导文件）
  - 实时详细日志（默认不精简、不节流，支持关键词过滤与动态切换日志级别）
  - 系统体检（自动检测 `qemu-img`、`qemu-nbd`、`/dev/nbd0`、`tgtd`、`tgtadm`、引导文件及端口状态）
  - 系统设置（广播 IP、端口、IQN 前缀、最大客户机数、管理密码、日志级别开关）
- **静态 musl 编译**：GitHub Actions 每次推送代码自动编译发布 `x86_64-unknown-linux-musl` 和 `aarch64-unknown-linux-musl` 的 Alpha 预发布二进制包到 GitHub Releases。

---

## 目录结构

```text
rust-diskless/
├── .github/workflows/release-alpha.yml  # Push 自动编译发布 Alpine musl Alpha 二进制
├── Cargo.toml                           # 纯 Rust 依赖，零 OpenSSL/C 依赖
├── Dockerfile                           # Alpine Linux 多阶段容器构建
├── config.example.toml                  # 带中文注释的配置模板
├── openrc/rust-diskless                 # Alpine OpenRC 开机自启脚本
├── scripts/install-alpine.sh            # Alpine 一键安装依赖与服务脚本
└── src/
    ├── main.rs                          # 启动入口
    ├── config.rs                        # TOML 配置管理
    ├── logging.rs                       # 动态级别日志 + 文件日志 + 内存环形缓冲
    ├── network.rs                       # 本机 IP 自动探测与 MAC 规范化
    ├── wol.rs                           # Wake-on-LAN 魔术包
    ├── state.rs                         # 持久化状态与活跃会话管理
    ├── disk.rs                          # qemu-img 信息解析、格式转换、差分层创建
    ├── iscsi.rs                         # qemu-nbd + tgtd 临时 iSCSI Target 生命周期
    ├── proxydhcp.rs                     # ProxyDHCP (UDP 67) + PXE Boot (UDP 4011)
    ├── tftp.rs                          # 内置只读 TFTP (UDP 69)
    ├── web.rs                           # Axum REST API 与动态 iPXE 启动脚本
    └── webui.html                       # 内嵌单文件管理控制台
```

---

## 快速部署（Alpine Linux 裸机 / 虚拟机）

### 1. 下载 Alpha 二进制包

前往本仓库的 **Releases -> Alpha** 页面下载对应架构的压缩包：
- x86_64 设备：`rust-diskless-alpha-x86_64-linux-musl.tar.gz`
- ARM64 设备：`rust-diskless-alpha-aarch64-linux-musl.tar.gz`

解压并运行一键安装脚本：

```sh
tar -xzf rust-diskless-alpha-x86_64-linux-musl.tar.gz
cd rust-diskless-alpha-x86_64-linux-musl
chmod +x scripts/install-alpine.sh
./scripts/install-alpine.sh
```

安装脚本会自动完成：
1. `apk add qemu-img qemu-tools scsi-tgt scsi-tgt-openrc alpine-ipxe iproute2 ca-certificates util-linux`
2. 创建 `/etc/rust-diskless/config.toml` 与 `/var/lib/rust-diskless/{images,tftp,logs}`、`/dev/shm/rust-diskless`
3. 尝试从 `/usr/share/alpine-ipxe/` 等目录复制 `undionly.kpxe`、`ipxe.efi`、`snponly.efi`
4. 注册 OpenRC 服务 `tgtd` 和 `rust-diskless`
5. 加载 `nbd` 内核模块（`modprobe nbd max_part=16`）

### 2. 编辑配置文件

```sh
vi /etc/rust-diskless/config.toml
```

重点确认：
- `advertise_ip`：建议填写 Alpine 服务器的**固定局域网 IP**（留空会自动探测）
- `max_clients = 2`
- `overlay_dir = "/dev/shm/rust-diskless"`（若内存较小，可在 WebUI 中为客户机选择 `disk` 模式）
- `admin_password`：如需管理密码认证，请填写非空字符串

### 3. 启动服务

```sh
rc-service tgtd start
rc-service rust-diskless start
```

打开浏览器访问：

```text
http://<Alpine服务器IP>:8080
```

进入 **「系统体检」** 页面确认所有关键项均为绿色「通过」。

---

## Docker 部署（可选）

因需要监听 ProxyDHCP/TFTP 广播端口以及操作 `nbd` 设备与 `tgtd`，建议使用 `--network host --privileged`：

```sh
docker build -t rust-diskless:alpha .
docker run -d --name rust-diskless \
  --network host \
  --privileged \
  --shm-size=2g \
  -v /path/to/images:/var/lib/rust-diskless/images \
  -v /path/to/tftp:/var/lib/rust-diskless/tftp \
  -v /path/to/config.toml:/etc/rust-diskless/config.toml \
  rust-diskless:alpha
```

---

## 客户机与镜像使用说明

### 1. 准备引导文件（UEFI & Legacy BIOS）

进入 WebUI 的 **「引导文件」** 页面，确保 TFTP 目录中至少存在：
- **Legacy BIOS 客户机**：`undionly.kpxe`
- **UEFI x64 客户机**：`ipxe.efi`（部分主板网卡兼容性差异时，也可改用 `snponly.efi` 并在设置中调整文件名）
- **UEFI ARM64 客户机（可选）**：`ipxe-arm64.efi`

### 2. 导入虚拟磁盘文件（VHDX / VMDK / QCOW2 / VDI）

1. 将 `.vhdx`、`.vmdk`、`.qcow2`、`.vdi`、`.raw`、`.img` 镜像放到服务端任意目录（例如 `/var/lib/rust-diskless/images/`）。
2. 打开 WebUI **「镜像管理」** → **「从服务端本地路径直接导入」**，填入完整路径并点击「立即导入」。
3. 系统会自动调用 `qemu-img info --output=json` 读取虚拟大小、实际占用与格式，并保持原盘**只读不被修改**。
4. 也可直接通过网页上传（采用流式写盘，不会把整个大文件读进内存）。

> **重要提示（无盘镜像准备）**：
> - 如果是 **Linux** 镜像，确保镜像内核支持 `iscsi` / `open-iscsi` 根挂载，或引导时网络驱动正常。
> - 如果是 **Windows 10/11** 镜像，请确保镜像中已启用 iSCSI Initiator（`msiscsi` 服务设为自动启动）并安装了客户机物理网卡驱动。

### 3. 为什么不会影响主路由 DHCP？

传统 PXE 方案（如直接开 `dnsmasq` DHCP）会在局域网里跟主路由抢答分配 IP，导致手机/电脑断网。
`rust-diskless` 内置的是 **标准 ProxyDHCP**：
- 监听 UDP `67` 时，**直接丢弃所有不带 Option 60 (`PXEClient`) 的普通 DHCP 包**。
- 对 PXE 客户端响应时，**`yiaddr` 永远为 `0.0.0.0`**，只告知 TFTP 服务器 IP（Option 66）与引导文件名（Option 67）。
- 客户端的 IP、子网掩码、网关、DNS **全部仍由主路由分配**。

### 4. 客户机如何每次重启都恢复干净状态？

- 客户端开机从网卡 PXE 启动 → 收到 ProxyDHCP 指引 → 从 TFTP 下载 iPXE → iPXE 请求 `http://<server>:8080/boot/<mac>.ipxe`。
- 服务端收到该请求时，**自动执行以下原子流程**：
  1. 强制销毁该 MAC 上一次的 `tgtd` iSCSI target
  2. 断开上一次挂载的 `/dev/nbdX`
  3. 删除上一次的 `.cow.qcow2` 临时差分层
  4. 基于原始 VHDX/VMDK/QCOW2 新建干净的 `.cow.qcow2` 差分层
  5. 通过 `qemu-nbd` 挂载新差分层并暴露为 iSCSI target
  6. 返回 `sanboot --no-describe --drive 0x80 iscsi:...`
- 客户机所有测试写入只会落入临时差分层，**原始镜像永远零改动**。下次重启或点击 WebUI「立即重置」，所有测试痕迹瞬间清空。

---

## 端口与防火墙放行清单

| 端口 | 协议 | 用途 |
| :--- | :--- | :--- |
| `67` | UDP | ProxyDHCP（仅响应 PXEClient，不分配 IP） |
| `4011` | UDP | PXE Boot Server 响应 |
| `69` | UDP | 内置 TFTP 下载 `undionly.kpxe` / `ipxe.efi` |
| `8080` | TCP | WebUI 管理界面 + iPXE 动态引导脚本 |
| `3260` | TCP | `tgtd` iSCSI 虚拟磁盘数据通道 |

---

## 日志说明

- 程序遵循**不精简、不节流日志**的原则，默认级别为 `debug`，可完整追踪每个 ProxyDHCP 包、TFTP 传输、NBD 挂载与 `tgtadm` 命令输出。
- 如运行稳定后觉得日志量较大，可直接在 WebUI **「实时日志」** 或 **「系统设置」** 中手动将级别调整为 `info` / `warn`，或关闭文件日志 `log_to_file`。

---

## GitHub Actions 自动编译发布 Alpha

仓库内置 `.github/workflows/release-alpha.yml`：
- 每次推送到 `main` 或 `master` 分支（或手动触发 `workflow_dispatch`），自动使用 `cargo-zigbuild` 交叉编译静态链接的 musl 二进制：
  - `x86_64-unknown-linux-musl`
  - `aarch64-unknown-linux-musl`
- 自动打包 `.tar.gz` 与 `.sha256` 校验文件，并自动更新仓库的 **`alpha`** Pre-release。
- **无需修改仓库默认权限**：仓库保持默认的 `Read repository contents and packages permissions` 即可，工作流仅在 `publish-alpha` Job 内通过 `permissions: contents: write` 按需提权发布。

> **注意**：通过 GitHub 网页直接拖拽上传代码文件夹时，浏览器通常会忽略 `.github/` 隐藏目录。首次上传后，请在 GitHub 网页端手动创建 `.github/workflows/release-alpha.yml` 并粘贴内容即可。
