# HttpBroker

[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg)](https://github.com/the-shop/mitnc/blob/main/LICENSE)

**基于 HTTP 的轻量级 NAT 穿透和内网穿透解决方案**，让防火墙后、NAT 后或受限网络中的机器通过中间提供者访问资源。仅使用标准 HTTP/HTTPS 流量作为反向代理隧道 — 无需 VPN 客户端，无需修改防火墙配置。

## 核心特性

- 🌐 **NAT 穿透 / 内网穿透** — 访问 NAT、防火墙或私有网络后的服务，无需端口转发或 VPN 配置
- 🔒 **防火墙友好** — 使用看起来像普通 Web API 调用的标准 HTTP/HTTPS 流量 — 绕过严格的企业代理和防火墙
- 🚀 **零基础设施** — 无需 VPN 服务器设置，无需复杂路由，无需 iptables 规则 — 只需三个简单的二进制文件
- 🎯 **SOCKS5 代理** — 适用于任何支持 SOCKS5 的浏览器或应用程序（Chrome、Firefox、curl、SSH 等）
- 🔀 **反向代理隧道** — NAT 后的 Provider 机器可以暴露其网络，无需配置入站端口转发
- 📡 **HTTP 长轮询传输** — 使用 HTTP 长轮询维护持久隧道 — 兼容大多数企业代理服务器
- 🔐 **隐私保护** — DNS 查询在 Provider 端解析，向本地 DNS 隐藏你的浏览目的地
- 🔑 **SSH 隧道支持** — 通过代理隧道传输 SSH 连接，访问 NAT/防火墙后的远程服务器
- 🧩 **Go、Python、Rust** — Broker、Consumer、Provider 三个角色都有三种语言的实现，任意组合都能互通，见 [Python 与 Rust 实现](#python-与-rust-实现)

## 使用场景

- **远程访问私有网络** — 访问运行在 NAT 或企业防火墙后的内部服务（数据库、API、管理面板）
- **SSH 到内部服务器** — 无需端口转发或 VPN 设置即可 SSH 到 NAT/防火墙后的机器
- **绕过网络限制** — 通过限制较少的网络位置的 Provider 路由流量
- **开发与测试** — 针对本地机器上运行的服务测试 Webhook 和外部集成
- **物联网与家庭网络** — 访问家庭网络上的设备，无需将其直接暴露到互联网
- **VPN 替代方案** — 比传统 VPN 更简单的基于代理的流量路由设置

## 概述

HttpBroker 在三台机器之间创建 TCP 隧道：

- **机器 A（Broker）** — 中央中继服务器，可同时被 B 和 C 访问
- **机器 B（Consumer）** — 运行本地 SOCKS5 代理；你的浏览器连接到这里
- **机器 C（Provider）** — 在其本地网络上拨号目标主机并中继数据

```
┌─────────────┐            ┌─────────────┐            ┌─────────────┐
│  机器 B     │            │  机器 A     │            │  机器 C     │
│ (Consumer)  │◄──HTTP/S──►│  (Broker)   │◄──HTTP/S──►│ (Provider)  │
│             │            │             │            │             │
│ SOCKS5 :1080│            │ HTTP/S      │            │ 拨号目标    │
│ 浏览器 ──►  │ ─────────► │ :8080       │ ─────────► │ 主机:端口   │
│             │ ◄───────── │             │ ◄───────── │             │
└─────────────┘            └─────────────┘            └─────────────┘
```

**流量流向：**

```
浏览器 → SOCKS5 (B:1080) → Broker (A:8080) → Provider (C) → 目标网站
```

DNS 在机器 C（Provider）上解析，因此 VPN 内部或私有主机名可以正常工作。

## 工作原理

### 长轮询传输

Consumer 和 Provider 都维护对 Broker 的持续 HTTP POST 请求循环：

1. **POST 请求体**携带上行数据（从客户端到 broker）
2. **响应体**携带下行数据（从 broker 到客户端）
3. Broker 保持响应打开（长轮询），直到有数据可用或超时（30秒）
4. 客户端在收到响应后立即发送下一个 POST

对任何网络观察者来说，这看起来像一个 Web 应用程序发出常规 API 调用 — 没有持久连接，没有特殊协议。

### WebSocket 传输（可选）

在 Broker 上设置 `tunnel.enable_websocket: true`、在 Consumer/Provider 上设置 `transport.prefer_websocket: true` 时，双方会协商改用 WebSocket 连接代替上面的长轮询循环。默认关闭，且只有双方都开启时才生效，因此对未升级的部署完全透明。它解决的是长轮询模式的一个实际缺陷：某些反向代理/CDN（实测为 Cloudflare 标准套餐）会缓冲长生命周期的 chunked 请求体而不是实时转发，导致隧道直接挂起而不只是变慢 — WebSocket 走单条持久连接，这类中间设备通常能实时转发。详见 [pollmux 的 README](https://github.com/DiamondGo/pollmux#websocket)。

### 跨重连会话恢复（可选）

在 Broker 上设置 `tunnel.enable_resume: true`，并在 Consumer **和** Provider 上都设置 `transport.prefer_resume: true`，会话就能在底层 HTTP/WebSocket 传输断开后存活。不开启时，任何一次传输断开——最常见的是 Cloudflare 之类 CDN/反向代理无视流量、按约一小时的「最大连接存活时间」强制掐断——都会让客户端用全新会话重连，yamux 会话连同里面的所有 SSH/SOCKS 流一起被切断。开启后，客户端改为调用 `POST /tunnel/{id}/resume`，双方重放接缝处丢失的字节，流原样继续。Broker 会把脱离传输的会话保留 `tunnel.resume_grace`（默认 30s，上限 5m）等待恢复；平时在 5s 内淘汰「poll 连接掉线」会话的快速回收器对可恢复会话放行。

使用 pollmux v0.2.3 后，**WebSocket 和 HTTP 上下行的所有 batch／stream 组合均可恢复**，包括纯 batch，以及流式下载配合 batch 上传。涉及 batch 方向时，两端都需要支持新能力，由 pollmux 自动协商，不需要新增 HttpBroker 配置开关。老版本对端保留原有 WebSocket／双向流式恢复能力；不支持恢复的对端仍按原有方式工作。自动上传探测失败时，会重新协商 batch 上传；Broker 支持 batch 恢复时，仍保留恢复能力。对于已确认会缓冲上传的链路，可显式设置 `transport.upload_stream_preference: "batch"`，避免依赖探测；下载方向由 `transport.poll_mode` 独立选择。

两跳都必须可恢复：Consumer 或 Provider 任一侧未开启，那一跳断裂时流照样会死。同一 endpoint 上的 Consumer 与 Provider 对可恢复性不一致时，Broker 会记录一条警告日志，`/status` 也会按 endpoint 给出 `provider_resumable` 与 `resumable_consumer_count`，让「半可恢复」的隧道可见。纯 batch 模式下，`transport.poll_interval` 应远小于 `tunnel.resume_grace`：每次空闲 poll 之后，健康的会话也会脱离传输 `poll_interval` 加一次往返的时间，因此至少要留出一次往返再加几秒的余量。pollmux 只在 `poll_interval` 达到宽限期时拒绝连接，略小于宽限期的值能通过这项检查，却仍可能让健康会话过期。batch 吞吐仍受 RTT 限制；应按最慢支持链路设置 `tunnel.poll_buffer_size`，确保完整响应能在轮询期限内传完。恢复能力有时间边界且仅保存在进程内，Broker 重启或断线超过宽限期仍会终止会话。设计详见 [pollmux 的 README](https://github.com/DiamondGo/pollmux#resuming-the-same-session-after-transport-loss)。

### yamux 多路复用

多个浏览器连接（标签页、并发请求）通过 [hashicorp/yamux](https://github.com/hashicorp/yamux) 在单个逻辑 HTTP 会话上多路复用。每个浏览器连接成为一个 yamux 流，所有流共享同一个轮询循环。

### SOCKS5 代理

Consumer 运行本地 SOCKS5 服务器。当你的浏览器通过 SOCKS5 代理发出请求时，Consumer 打开一个新的 yamux 流，通过隧道发送 CONNECT 请求，Provider 在其网络上拨号目标主机。

### 请求头清理

Provider 可以选择性地从 HTTP 请求中去除显示代理的请求头（`X-Forwarded-For`、`Via`、`Proxy-Authorization` 等）后再转发它们。

### 线上协议

Consumer、Broker、Provider 之间的隧道协议见 [docs/PROTOCOL.md](docs/PROTOCOL.md)，测试向量在 [docs/vectors/](docs/vectors/)。它建立在 [pollmux 线上协议](https://github.com/DiamondGo/pollmux-spec) 之上，其他语言写的 Consumer 或 Provider 只要遵循这两份规范，就能与这里的程序互通。

本仓库还有三个角色的 Python 版（[clients/python](clients/python)）和 Rust 版（[clients/rust](clients/rust)）；任一语言的 Broker 都能与任一语言的 Consumer、Provider 配合，[interop/](interop/) 会测试所有组合。

## NAT 穿透与内网穿透

HttpBroker 在 **NAT 穿透**和**内网穿透**场景中表现出色，特别适用于传统 VPN 或直连不可行的情况：

### NAT 穿透工作原理

关键在于 **Provider 主动发起所有到 Broker 的连接**。这意味着：

- ✅ **无需在 Provider 网络上配置入站端口转发**
- ✅ **适用于运营商级 NAT (CGNAT)**，即使公共 IP 地址被共享
- ✅ **绕过严格防火墙**，仅需允许出站 HTTP/HTTPS 流量
- ✅ **穿透企业代理**，因为所有流量看起来像标准的 Web API 调用

### 与传统解决方案对比

| 功能 | HttpBroker | 传统 VPN | 端口转发 | 其他隧道 |
|------|------------|----------|----------|----------|
| **NAT 穿透** | ✅ 内置 | ⚠️ 需要配置 | ❌ 需要公网 IP | ✅ 视情况而定 |
| **防火墙友好** | ✅ 仅 HTTP/HTTPS | ❌ 特殊协议 | ❌ 需要入站流量 | ⚠️ 可能被阻止 |
| **设置复杂度** | ✅ 低（3个二进制） | ❌ 高（服务器设置、证书、路由） | ⚠️ 中（路由器配置） | ⚠️ 视情况而定 |
| **企业代理兼容** | ✅ 是 | ❌ 通常被阻止 | ❌ 不适用 | ❌ 通常被阻止 |
| **CGNAT 后工作** | ✅ 是 | ⚠️ 困难 | ❌ 否 | ✅ 通常可以 |
| **本地网络隐私** | ✅ DNS 在 Provider | ✅ 完全加密 | ❌ 本地 DNS | ⚠️ 视情况而定 |

### 实际应用场景

**场景 1：CGNAT 后的家庭网络**
```
问题：ISP 使用 CGNAT，你没有公网 IP 地址
解决方案：在家庭网络上部署 Provider，VPS 上部署 Broker，笔记本上部署 Consumer
结果：从任何地方访问家庭服务（NAS、物联网设备）
```

**场景 2：严格的企业网络**
```
问题：企业防火墙阻止 VPN 协议，仅允许 HTTP/HTTPS
解决方案：在个人服务器上部署 Provider，云端部署 Broker，工作笔记本上部署 Consumer
结果：使用看起来像网页浏览的流量绕过限制
```

**场景 3：开发测试**
```
问题：需要针对 localhost 上运行的服务测试 Webhook
解决方案：在开发机上部署 Provider，VPS 上部署 Broker，测试机上部署 Consumer
结果：外部服务可以通过隧道访问你的本地服务器
```

**场景 4：物联网设备管理**
```
问题：管理客户现场各种 NAT 配置后的物联网设备
解决方案：现场部署 Provider，云端部署 Broker，管理工作站部署 Consumer
结果：无论客户网络拓扑如何，都能获得一致的管理界面
```

**场景 5：SSH 访问家庭服务器**
```
问题：旅行时需要 SSH 到家庭服务器，但 ISP 使用 CGNAT
解决方案：在家庭服务器上部署 Provider，便宜的 VPS 上部署 Broker，笔记本上部署 Consumer
结果：ssh -o ProxyCommand='nc -x 127.0.0.1:1080 %h %p' user@homeserver.local
      从任何地方访问家庭服务器，无需将 SSH 端口暴露到互联网
```

## 快速开始

### 前置要求

- **Go 1.25+**
- 三台机器（或在一台机器上打开三个终端窗口进行测试）

### 构建

```bash
# 为当前平台构建所有三个二进制文件
make build-all

# 为树莓派交叉编译 broker（arm64）
make build-pi

# 为旧版树莓派交叉编译 broker（armv7）
make build-pi-armv7

# 为 linux/amd64 交叉编译所有二进制文件（VPS/服务器）
make build-linux

# 使用版本信息构建
make build-release VERSION=v1.0.0
```

二进制文件放置在 `bin/` 目录中。

### 机器 A — 启动 Broker

```bash
# 使用配置文件（默认：configs/broker.yaml）
./bin/httpbroker-broker --config configs/broker.yaml

# 或使用 CLI 标志
./bin/httpbroker-broker --listen :8080

# 使用 TLS
./bin/httpbroker-broker --listen :8443 --tls-cert server.crt --tls-key server.key
```

broker 默认监听 `:8080` 并等待 Consumer 和 Provider 连接。

**健康检查（需要 --enable-status 标志）：**

```bash
# 启用状态端点进行监控
./bin/httpbroker-broker --listen :8080 --enable-status

# 检查 broker 健康状态
curl http://BROKER_IP:8080/status
```

**注意：** `/status` 端点**默认禁用**以确保安全。使用 `--enable-status` 标志或在配置文件中设置 `status_endpoint_enabled: true` 来启用它。安全考虑请参见 [AUTHENTICATION.md](AUTHENTICATION.md#status-endpoint-security)。

#### 为 HTTPS 生成自签名证书

要在 Broker 上启用 TLS/HTTPS，你需要证书和私钥文件。对于测试或内部使用，可以使用 OpenSSL 生成自签名证书：

```bash
# 生成有效期为 365 天的自签名证书
openssl req -x509 -newkey rsa:4096 -keyout server.key -out server.crt -days 365 -nodes \
  -subj "/C=CN/ST=Province/L=City/O=Organization/CN=your-broker-hostname"

# 如果需要指定 IP 地址或多个主机名，使用 SAN（主题备用名称）
openssl req -x509 -newkey rsa:4096 -keyout server.key -out server.crt -days 365 -nodes \
  -subj "/C=CN/ST=Province/L=City/O=Organization/CN=your-broker-hostname" \
  -addext "subjectAltName=DNS:your-broker-hostname,DNS:localhost,IP:192.168.1.100"
```

将 `your-broker-hostname` 替换为你的 broker 主机名或域名，将 `192.168.1.100` 替换为你的 broker IP 地址。

**使用 TLS 启动 Broker：**

```bash
# 使用 CLI 标志
./bin/httpbroker-broker --listen :8443 --tls-cert server.crt --tls-key server.key

# 或更新 configs/broker.yaml：
# server:
#   listen: ":8443"
#   tls:
#     enabled: true
#     cert_file: "server.crt"
#     key_file: "server.key"
./bin/httpbroker-broker --config configs/broker.yaml
```

**更新 Consumer 和 Provider 使用 HTTPS：**

使用自签名证书时，你有两个选择：

**选项 1：跳过证书验证（仅用于测试）：**

```bash
# Consumer - 使用 CLI 标志
./bin/httpbroker-consumer --broker-url https://BROKER_IP:8443 --endpoint vpn1 --socks5-listen :1080 --insecure-skip-verify

# Provider - 使用 CLI 标志
./bin/httpbroker-provider --broker-url https://BROKER_IP:8443 --endpoint vpn1 --insecure-skip-verify

# 或更新 configs/consumer.yaml 和 configs/provider.yaml：
# broker:
#   url: "https://BROKER_IP:8443"
#   endpoint: "vpn1"
#   insecure_skip_verify: true  # 跳过 TLS 证书验证
```

使用 `insecure_skip_verify: true` 时，证书的 CN（通用名称）和其他字段不需要与实际的主机名或 IP 地址匹配。

**选项 2：使用正确配置的证书（用于生产环境）：**

生成具有匹配 CN/SAN 的证书，并在不跳过验证的情况下使用：

```bash
# Consumer
./bin/httpbroker-consumer --broker-url https://BROKER_IP:8443 --endpoint vpn1 --socks5-listen :1080

# Provider
./bin/httpbroker-provider --broker-url https://BROKER_IP:8443 --endpoint vpn1
```

**安全提示：** `insecure_skip_verify` 会禁用所有 TLS 证书验证，**仅应用于测试环境**。对于生产环境，应该：
- 使用来自可信证书颁发机构（CA）的证书，如 Let's Encrypt
- 生成具有正确配置的 CN/SAN 字段的证书，使其与 broker 的主机名/IP 匹配
- 将自签名 CA 证书导入系统的信任存储

### 机器 B — 启动 Consumer

```bash
# 使用配置文件
./bin/httpbroker-consumer --config configs/consumer.yaml

# 或使用 CLI 标志
./bin/httpbroker-consumer --broker-url http://BROKER_IP:8080 --endpoint vpn1 --socks5-listen :1080
```

这会在 `127.0.0.1:1080` 上启动一个 SOCKS5 代理。将你的浏览器指向此地址（参见下面的[浏览器配置](#浏览器配置)）。

### 机器 C — 启动 Provider

```bash
# 使用配置文件
./bin/httpbroker-provider --config configs/provider.yaml

# 或使用 CLI 标志
./bin/httpbroker-provider --broker-url http://BROKER_IP:8080 --endpoint vpn1 --scrub-headers
```

Provider 连接到 Broker 并等待隧道请求。它在其本地网络上拨号目标主机并通过 Broker 中继流量。

### 使用 curl 测试

一旦所有三个节点都在运行：

```bash
curl --socks5-hostname 127.0.0.1:1080 http://example.com
```

## 浏览器配置

**重要：** 你必须启用远程 DNS 解析，以便域名在 Provider（机器 C）上解析，而不是在你的本地机器上。

### Firefox

1. 打开 **设置** → **常规** → 滚动到 **网络设置** → 点击 **设置…**
2. 选择 **手动代理配置**
3. 设置 **SOCKS 主机**：`127.0.0.1`，**端口**：`1080`
4. 选择 **SOCKS v5**
5. ✅ 勾选 **使用 SOCKS v5 时代理 DNS**
6. 点击 **确定**

### Chrome / Chromium

使用代理标志启动 Chrome：

```bash
google-chrome \
  --proxy-server="socks5://127.0.0.1:1080" \
  --host-resolver-rules="MAP * ~NOTFOUND , EXCLUDE 127.0.0.1"
```

`--host-resolver-rules` 标志强制通过 SOCKS5 代理进行 DNS 解析。

### curl

```bash
# --socks5-hostname 在远程端（Provider）解析 DNS
curl --socks5-hostname 127.0.0.1:1080 http://example.com

# HTTPS 也可以工作
curl --socks5-hostname 127.0.0.1:1080 https://example.com
```

### 系统级代理（macOS）

1. 打开 **系统偏好设置** → **网络** → 选择你的连接 → **高级** → **代理**
2. 启用 **SOCKS 代理**
3. 将服务器设置为 `127.0.0.1`，端口设置为 `1080`

### SSH（远程服务器访问）

你可以通过 SOCKS5 代理隧道传输 SSH 连接，以访问 NAT 或防火墙后的远程服务器：

**方法 1：使用 ProxyCommand 和 netcat**
```bash
# 一次性连接
ssh -o ProxyCommand='nc -x 127.0.0.1:1080 %h %p' user@remote-server.internal

# HTTPS 连接
ssh -o ProxyCommand='nc -X connect -x 127.0.0.1:1080 %h %p' user@remote-server.internal
```

**方法 2：在 ~/.ssh/config 中配置**
```bash
# 编辑 ~/.ssh/config
Host remote-server.internal
    ProxyCommand nc -x 127.0.0.1:1080 %h %p
    User your-username

# 或为所有主机通过此代理
Host *.internal
    ProxyCommand nc -x 127.0.0.1:1080 %h %p

# 然后简单连接
ssh remote-server.internal
```

**方法 3：使用 SSH 原生 SOCKS 支持（OpenSSH 7.6+）**
```bash
# 一次性连接
ssh -o ProxyCommand='ssh -W %h:%p -o ProxyCommand="nc -x 127.0.0.1:1080 localhost 22" jumphost' user@remote-server

# 或使用 socat 更简单
ssh -o ProxyCommand='socat - SOCKS4A:127.0.0.1:%h:%p,socksport=1080' user@remote-server.internal
```

**方法 4：使用 ProxyJump（多跳）**
```bash
# 首先在 ~/.ssh/config 中配置代理
Host proxy-tunnel
    HostName 127.0.0.1
    Port 1080
    ProxyCommand nc -x 127.0.0.1:1080 %h %p

Host internal-server
    HostName remote-server.internal
    User your-username
    ProxyJump proxy-tunnel

# 然后连接
ssh internal-server
```

**SSH 隧道使用场景：**
- 访问 NAT 后的服务器，无需端口转发
- 从外部 SSH 到企业网络上的机器
- 管理防火墙后的物联网设备或嵌入式系统
- 旅行时访问家庭服务器
- 连接到受限网络中的开发机器
- 在企业环境中绕过 SSH 限制

## 配置

每个二进制文件都读取一个 YAML 配置文件并支持 CLI 标志覆盖。CLI 标志优先于配置文件值。**配置文件是可选的**：如果文件不存在（例如在别的目录下运行二进制），会使用内置默认值加上你的 CLI 标志；文件存在但解析失败才会报错。

### Broker（`configs/broker.yaml`）

```yaml
server:
  listen: ":8080"          # 监听地址
  tls:
    enabled: false         # 启用 TLS
    cert_file: ""          # TLS 证书路径
    key_file: ""           # TLS 私钥路径
  status_endpoint_enabled: false  # 公开 GET /status 端点（默认：false）
  unauthorized_redirect:
    enabled: false         # 重定向未授权请求而不是返回 401/404
    url: ""                # 重定向目标 URL（格式选项见下文）

tunnel:
  poll_timeout: "30s"      # 在返回空响应之前保持轮询请求多长时间
  session_timeout: "60s"   # 断开空闲时间超过此值的会话（必须 >= 2 倍 poll_timeout）
  # 高级传输调优（均可选，默认值见注释）：
  # coalesce_window: "2ms"   # 有数据可发后，长轮询响应最多再等多久凑更多数据
  # poll_buffer_size: 262144 # 单次长轮询响应最多携带的字节数（256KiB）
  # max_send_bytes: 1048576  # 单个请求体的上限（1MiB）
  # high_water_warn: 0       # 会话缓冲达到该字节数时告警一次（0 关闭）
  # poll_mode: "stream"      # "stream"（默认）或 "batch"（旧的离散请求/响应模式）
  # enable_websocket: false  # 向请求方提供 WebSocket 传输
  # enable_resume: false     # 允许请求方在传输断开后恢复同一会话
  # resume_grace: "30s"      # 脱离传输的可恢复会话等待 /resume 的最长时间（上限 5m）

auth:
  enabled: false           # 启用 Bearer Token 身份验证
  token: ""                # 共享密钥令牌（启用时必需）

logging:
  level: "info"            # 日志级别：debug、info、warn、error
```

**未授权重定向 URL 格式：**

`unauthorized_redirect.url` 字段支持三种格式：

1. **同站路径**：`/login` — 重定向到同一服务器上的路径
2. **仅域名**：`www.example.com` — 根据当前请求协议自动添加 `http://` 或 `https://` 前缀
3. **完整 URL**：`https://www.example.com` — 按原样使用，不考虑当前请求协议

启用后，未授权的请求（无效/缺少身份验证令牌或非隧道路径）将返回 `302 Found` 而不是 `401 Unauthorized` 或 `404 Not Found`。这可以防止向未授权方透露服务器是一个 broker。

### Consumer（`configs/consumer.yaml`）

```yaml
broker:
  url: "http://127.0.0.1:8080"     # Broker URL
  endpoint: "default"               # 端点名称（必须与 Provider 匹配）
  insecure_skip_verify: false       # 跳过 TLS 证书验证（仅用于测试）
  auth_token: ""                    # 身份验证令牌（必须与 Broker 的令牌匹配）

socks5:
  listen: ":1080"                   # 本地 SOCKS5 监听地址

transport:
  poll_interval: "50ms"             # 轮询请求之间的延迟
  retry_backoff: "5s"               # 出错时重新连接前的等待时间
  # 高级传输调优（均可选，默认值见注释）：
  # coalesce_window: "2ms"   # 突发数据首次发送前最多等多久以合并请求
  # poll_mode: "stream"      # "stream"（默认）或 "batch"；对旧版 Broker 自动回退
  # poll_grace: "10s"        # 为 Broker 前的代理/CDN 额外留出的响应头等待时间
  # upload_stream_preference: ""  # "" 自动探测（默认）；"stream" 强制；"batch" 禁用
  # upload_probe_timeout: "15s"   # 自动探测的最长耗时
  # prefer_websocket: false  # 请求使用 WebSocket 传输（还需 Broker 端 enable_websocket）
  # prefer_resume: false     # 传输断开后恢复同一会话（还需 Broker 端 enable_resume）

logging:
  level: "info"                     # 日志级别：debug、info、warn、error
```

### Provider（`configs/provider.yaml`）

```yaml
broker:
  url: "http://127.0.0.1:8080"     # Broker URL
  endpoint: "default"               # 端点名称（必须与 Consumer 匹配）
  insecure_skip_verify: false       # 跳过 TLS 证书验证（仅用于测试）
  auth_token: ""                    # 身份验证令牌（必须与 Broker 的令牌匹配）

provider:
  scrub_headers: true               # 清除显示代理的 HTTP 请求头
  dial_timeout: "10s"               # 拨号目标主机时的超时

transport:
  poll_interval: "50ms"             # 轮询请求之间的延迟
  retry_backoff: "5s"               # 出错时重新连接前的等待时间
  # 高级传输调优：与 Consumer 的 transport 配置块相同

logging:
  level: "info"                     # 日志级别：debug、info、warn、error
```

### 多个端点

你可以在不同的端点上运行多个 Provider 以访问不同的网络：

```yaml
# Provider 1 — configs/provider-vpn1.yaml
broker:
  url: "http://BROKER_IP:8080"
  endpoint: vpn1

# Provider 2 — configs/provider-office.yaml
broker:
  url: "http://BROKER_IP:8080"
  endpoint: office
```

然后为每个端点启动单独的 Consumer：

```bash
# 连接到 vpn1 的 Consumer
./bin/httpbroker-consumer --broker-url http://BROKER_IP:8080 --endpoint vpn1 --socks5-listen :1080

# 连接到 office 的 Consumer
./bin/httpbroker-consumer --broker-url http://BROKER_IP:8080 --endpoint office --socks5-listen :1081
```

每个 Consumer 获得自己的 SOCKS5 端口，你可以配置不同的浏览器或配置文件使用不同的代理。

### 备用 Provider

一个端点同一时间只有一个 Provider。为同一端点再启动的 Provider 会被拒绝（HTTP 409）并进入待命，每 5 秒重试一次，因此第一个 Provider 停止后几秒内就会接管。Provider 在网络故障后重连时，会替换自己之前的会话，而不会断开 Consumer。

## CLI 参考

### httpbroker-broker

```
运行 broker 服务器，在 consumer 和 provider 之间中继流量。

用法：
  httpbroker-broker [flags]

标志：
  -c, --config string        配置文件路径（默认 "configs/broker.yaml"）
      --enable-status        启用 GET /status 端点
      --listen string        覆盖监听地址（例如 :8080）
      --tls-cert string      TLS 证书文件
      --tls-key string       TLS 密钥文件
  -h, --help                 httpbroker-broker 的帮助
```

### httpbroker-consumer

```
运行 consumer SOCKS5 代理，通过 broker 隧道传输浏览器流量。

用法：
  httpbroker-consumer [flags]

标志：
  -c, --config string                 配置文件路径（默认 "configs/consumer.yaml"）
      --broker-url string             broker URL（例如 http://192.168.1.100:8080）
      --endpoint string               端点名称
      --insecure-skip-verify          跳过 TLS 证书验证（自签名证书）
      --socks5-listen string          SOCKS5 监听地址（例如 :1080）
  -h, --help                          httpbroker-consumer 的帮助
```

### httpbroker-provider

```
运行 provider，拨号目标主机并通过 broker 返回响应。

用法：
  httpbroker-provider [flags]

标志：
  -c, --config string             配置文件路径（默认 "configs/provider.yaml"）
      --broker-url string         broker URL
      --endpoint string           端点名称
      --insecure-skip-verify      跳过 TLS 证书验证（自签名证书）
      --scrub-headers             从 HTTP 请求中清除代理请求头（默认 false）
  -h, --help                      httpbroker-provider 的帮助
```

## Python 与 Rust 实现

除了 Go 程序，本仓库还有 Python 版（[clients/python](clients/python)，基于 [pollmux-py](https://github.com/DiamondGo/pollmux-py)）和 Rust 版（[clients/rust](clients/rust)，基于 [pollmux-rs](https://github.com/DiamondGo/pollmux-rs)）的 Broker、Consumer、Provider。它们都实现了 [docs/PROTOCOL.md](docs/PROTOCOL.md)，所以任一语言的 Broker 都能配合任一语言的 Consumer 和 Provider。两者参数相同：

```bash
# Python
pip install ./clients/python
python -m httpbroker broker --listen :8080 --token "$TOKEN" --status
python -m httpbroker provider --broker-url http://BROKER_IP:8080 --endpoint vpn1 --token "$TOKEN"
python -m httpbroker consumer --broker-url http://BROKER_IP:8080 --endpoint vpn1 --token "$TOKEN" \
    --socks5-listen 127.0.0.1:1080

# Rust
cargo install --path clients/rust
httpbroker-rs broker --listen :8080 --token "$TOKEN" --status
httpbroker-rs provider --broker-url http://BROKER_IP:8080 --endpoint vpn1 --token "$TOKEN"
httpbroker-rs consumer --broker-url http://BROKER_IP:8080 --endpoint vpn1 --token "$TOKEN" \
    --socks5-listen 127.0.0.1:1080
```

`--broker-url` 填 Broker 的基础地址，`/tunnel` 路径由客户端自动加上。Broker 还支持 `--batch`（只提供 batch 轮询）、`--poll-timeout`、`--session-timeout`、`--redirect-url`、`--tls-cert` 和 `--tls-key`；token 也可以通过 `HTTPBROKER_TOKEN` 环境变量提供。

两者也能用 `-c`/`--config` 读取 Go 程序的 YAML 配置文件，例如 `httpbroker-rs broker -c configs/broker.yaml`；和 Go 一样，命令行参数优先于配置文件（`--no-batch`、`--no-status`、`--no-insecure-skip-verify` 可以关掉配置文件里打开的选项）。它们没有默认配置路径：不加 `-c` 时只用命令行参数和内置默认值。Rust 版支持 Go 程序读取的全部配置项。Python 版对其不支持的功能（WebSocket、可恢复会话、合并发送、请求头清洗及其他 Go 传输调优项）对应的配置项会接受并忽略，已设置的会在日志中列出。两者遇到未知配置项都会记录警告。

Rust 版具备 Go 程序的全部功能——batch、流式和 WebSocket 传输、可恢复会话，以及 Provider 的请求头清洗——在任何角色上都能和 Go 程序混用。与 Go 程序相比，Python 版：

- 不提供也不请求 WebSocket 和可恢复会话，而是自动回退，所以配置了这两项的 Go 或 Rust 客户端照样能连 Python 的 Broker，反之亦然；
- 客户端使用 batch 上传，下载可以是 batch 或流式；Broker 端也支持流式上传；
- Provider 不做请求头清洗。

### 测试

```bash
go test ./...                                       # Go
cd clients/rust && cargo test                       # Rust
pip install -e './clients/python[test]'
pytest clients/python/tests                         # Python，以及 docs/vectors 中的测试向量
pytest interop                                      # 各语言互测（需要 Go 和 Rust）
```

[interop/](interop/) 会让每种 Broker（Go、Python、Rust）分别在 stream 和 batch 模式下，与所有语言的 Consumer 和 Provider 组合运行，并通过原始 HTTP 检查每种 Broker 的行为：鉴权、重定向、`/status`、Provider 替换、掉线客户端的清理，以及所有程序都从同样的 YAML 配置文件启动。由 Go 配置加载器生成的 [docs/vectors/config.json](docs/vectors/config.json) 规定了配置文件的读取方式。

## 架构

项目遵循清晰的 Go 包结构：

```
cmd/
  broker/       → httpbroker-broker 二进制文件
  consumer/     → httpbroker-consumer 二进制文件
  provider/     → httpbroker-provider 二进制文件
internal/
  broker/       → Broker 服务器、端点注册、中继逻辑
  consumer/     → SOCKS5 服务器、yamux 客户端、隧道拨号器
  provider/     → Provider 客户端、目标拨号器、请求头清理器
  config/       → YAML 配置加载、日志设置
configs/        → 示例 YAML 配置文件
scripts/        → 测速脚本（见 scripts/README.md）
test/           → 单元级认证测试（独立 Go 模块）
plans/          → 架构文档
Makefile        → 构建/测试目标；集成测试 integration_test.go 位于仓库根目录
```

HTTP 长轮询传输本身位于外部库
[pollmux](https://github.com/DiamondGo/pollmux)（迁移说明见
`MIGRATION_POLLMUX.md`）；上面的包只处理它的 `Conn`/`Session` 抽象及其之上的应用拓扑。

有关详细的技术设计，请参阅 [plans/architecture.md](plans/architecture.md)。

## 安全说明

- **HTTP vs HTTPS**：默认情况下，节点之间的流量使用纯 HTTP。对于生产使用，在 Broker 上启用 TLS（在 `broker.yaml` 中设置 `tls.enabled: true`）或将其放在带 TLS 终止的反向代理后面。没有 TLS，隧道流量对网络观察者是可见的。

- **身份验证**：HttpBroker 支持 Bearer Token 身份验证。启用后，所有 Consumer 和 Provider 连接都必须包含有效的身份验证令牌：

  ```yaml
  # Broker 配置
  auth:
    enabled: true
    token: "your-secret-token-here"

  # Consumer/Provider 配置
  broker:
    auth_token: "your-secret-token-here"  # 必须与 Broker 的令牌匹配
  ```

  **重要提示**：Bearer Token 通过 HTTP 请求头发送。如果启用身份验证，你**必须**同时启用 TLS（`tls.enabled: true`）以加密传输中的令牌。在纯 HTTP 上使用身份验证会将你的令牌暴露给网络观察者。

- **请求头清理**：Provider 可以去除显示代理使用的请求头，如 `X-Forwarded-For`、`Via` 和 `Proxy-Authorization`。在 Provider 配置中使用 `scrub_headers: true` 或在 CLI 上使用 `--scrub-headers` 启用。

- **DNS 隐私**：DNS 查询在 Provider（机器 C）上解析。这意味着你的本地 DNS 解析器永远看不到你通过隧道访问的域名，但 Provider 的 DNS 解析器可以看到。

- **端点命名**：端点名称有助于组织多个隧道。当身份验证被禁用时，任何知道 Broker URL 和端点名称的人都可以连接。启用身份验证以保护你的 Broker。

- **Provider 可达范围（设计上的 SSRF）**：Provider 会拨号 Consumer 请求的任意 host:port，位于 Provider 自己的网络上。因此任何能到达 Broker（未启用认证时）或持有令牌的人，都可以访问 Provider 能到达的所有主机（包括链路本地服务）。应把令牌视为授予了从 Provider 视角出发的完整网络访问权。

- **未认证 Broker 的加固**：即使未启用认证，broker 也会校验 `role`/`endpoint` 元数据、限制端点名称长度（128 字节）和端点总数（1024），并设置 30 秒的请求头读取超时，防止慢速连接长期占用协程。

## 树莓派部署

Broker 设计为在树莓派上作为轻量级中继运行：

```bash
# 为树莓派 3/4/5（64位操作系统）构建
make build-pi

# 为旧版树莓派（32位操作系统）构建
make build-pi-armv7

# 复制到树莓派
scp bin/httpbroker-broker-arm64 pi@raspberrypi:~/httpbroker-broker
scp configs/broker.yaml pi@raspberrypi:~/broker.yaml

# 在树莓派上运行
ssh pi@raspberrypi
./httpbroker-broker --config broker.yaml --listen :8080
```

## 许可证

采用 [MITNC-1.0](https://github.com/the-shop/mitnc)（`LicenseRef-MITNC-1.0`）—— 类 MIT 条款，适用于除 Anthropic, PBC 以外的所有人。

详情请参阅 [LICENSE](LICENSE)。
