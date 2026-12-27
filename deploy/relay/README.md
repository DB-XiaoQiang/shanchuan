# 闪传 HTTPS 流式中继部署指南（109 反代 → Tailscale → 56 节点 → 10.10.18.5）

本方案用于**回家或在外网环境**向公司局域网 FTP（`10.10.18.5`）发送文件：

```text
家里 Mac（闪传.app）/ Windows（windows-rust）
   │  HTTPS (TLS) + Bearer Token
   │  PUT /v1/upload?dir=...&name=... （原始二进制流，无落盘）
   ▼
阿里云 109（公网 IP + Tailscale）
   │  Caddy 或 Nginx（关闭请求缓冲，0 字节落盘）
   │  通过 Tailscale WireGuard 加密隧道转发至 56 节点
   ▼
公司 56 服务器（Tailscale + 公司局域网）
   │  shanchuan-relay（仅绑定 Tailscale IP，64 KB 内存流式直写 FTP）
   │  FTP 账号密码仅保存在 56 节点，不经公网传输
   ▼
公司局域网 FTP（10.10.18.5:21）
   ▼
内网 Windows 接收端（协议完全不变，零改动）
```

### 安全与性能特性
- **零落盘**：阿里云 `109` 关闭请求体缓冲，`56` 节点的 `shanchuan-relay` 使用 64 KB 内存流直接转发到 `10.10.18.5` 的 FTP `STOR` 数据通道，大文件不占两台服务器的磁盘空间。
- **凭据不出公司**：`10.10.18.5` 的 FTP 用户名与密码仅配置在公司 `56` 服务器上；公网只传递 HTTPS + Bearer Token，且支持目录白名单（`SHANCHUAN_FTP_ALLOWED_DIRS`）。
- **直连 / 中继自动切换**：客户端选择「自动」模式后，在公司直接走局域网 FTP 全速上传，回家 2 秒探测直连不可达后自动切到 HTTPS 中继。

---

## 第一步：在公司 `56` 服务器部署 `shanchuan-relay`

1. 在 `56` 服务器（或同架构构建机）编译纯 Rust 二进制（无需 OpenSSL / GUI 依赖）：
   ```bash
   cd windows-rust
   cargo build --release -p shanchuan-relay
   # 产物路径：windows-rust/target/release/shanchuan-relay
   ```
2. 生成随机认证令牌（至少 32 字节）：
   ```bash
   openssl rand -hex 32
   ```
3. 查看 `56` 服务器的 Tailscale IP：
   ```bash
   tailscale ip -4
   # 例如输出 100.x.y.56
   ```
4. 复制并编辑环境配置 [shanchuan-relay.env.example](./shanchuan-relay.env.example)：
   ```bash
   sudo mkdir -p /etc/shanchuan-relay
   sudo cp shanchuan-relay.env.example /etc/shanchuan-relay/relay.env
   sudo chmod 600 /etc/shanchuan-relay/relay.env
   # 编辑填入：
   #   SHANCHUAN_RELAY_BIND=100.x.y.56:18443   （只监听 Tailscale 网卡，切勿暴露公网）
   #   SHANCHUAN_RELAY_TOKEN=<上面生成的随机令牌>
   #   SHANCHUAN_FTP_HOST=10.10.18.5
   #   SHANCHUAN_FTP_USER=...
   #   SHANCHUAN_FTP_PASSWORD=...
   #   SHANCHUAN_FTP_BASE_DIR=/share
   #   SHANCHUAN_FTP_ALLOWED_DIRS=/share,/jiemi
   ```
5. 安装并启动 systemd 服务（参考 [shanchuan-relay.service.example](./shanchuan-relay.service.example)）：
   ```bash
   sudo install -m 755 target/release/shanchuan-relay /usr/local/bin/shanchuan-relay
   sudo cp shanchuan-relay.service.example /etc/systemd/system/shanchuan-relay.service
   sudo systemctl daemon-reload
   sudo systemctl enable --now shanchuan-relay
   sudo systemctl status shanchuan-relay
   ```

---

## 第二步：在阿里云 `109` 配置 HTTPS 流式反代

> 阿里云安全组只需开放反代 HTTPS 端口（如 `443` 或自定义端口如 `8443`），**不要**开放 `18443` 或 FTP `21` 端口。

### 方式 A：Caddy（推荐，自带自动 HTTPS 且原生流式转发）
1. 参考 [Caddyfile.example](./Caddyfile.example)，将域名（如 `relay.example.com`）解析到 `109` 公网 IP，并将上游改为 `56` 的 Tailscale IP（如 `http://100.x.y.56:18443`）。
2. 重载 Caddy 即可自动申请 Let's Encrypt 证书。

### 方式 B：Nginx（必须关闭请求缓冲）
1. 参考 [nginx-relay.conf.example](./nginx-relay.conf.example)，**务必保留**以下 4 行以确保大文件不在 `109` 落盘：
   ```nginx
   client_max_body_size 0;
   proxy_http_version 1.1;
   proxy_request_buffering off;
   proxy_buffering off;
   ```
2. 重载 Nginx：`sudo nginx -t && sudo systemctl reload nginx`。

### 若暂无域名、仅用 `109` 公网 IP
- 客户端出于安全原因**强制公网中继使用 `https://`**（禁止明文 `http://` 传输令牌与源码）。
- 如果暂未绑定域名，可在 `109` 用自建 Root CA 签发带 IP SAN（`IP:<109公网IP>`）的 HTTPS 证书，并将该 Root CA 安装信任到家里 Mac 的「钥匙串访问」与 Windows 的「受信任的根证书颁发机构」中，客户端无需任何不安全开关即可原生校验通过。

---

## 第三步：验证链路（只读健康检查，不上传文件）

在家里电脑终端执行（替换域名、令牌和目标目录）：
```bash
curl -i -H "Authorization: Bearer <你的令牌>" \
  "https://relay.example.com/v1/health?dir=%2Fshare"
```
返回 `HTTP/2 200` 且内容为 `{"status":"ok","directory":"/share"}` 即表示 `家 → 109 → Tailscale → 56 → 10.10.18.5` 全链路已通。

---

## 第四步：客户端设置（macOS & Windows）

1. 打开 **macOS `闪传.app` → 配置中心 → 中继传输（回家 / 跨网段）**，或 **Windows `Shanchuan.exe` → 设置 → 中继传输**：
   - **发送通道**：推荐选 **「自动（优先直连，2 秒不可达切中继）」**（在家只想走中继也可选「仅通过 HTTPS 中继」）。
   - **中继地址（HTTPS）**：填写 `https://relay.example.com`（或带端口如 `https://relay.example.com:8443`）。
   - **中继令牌**：填入第一步生成的 `SHANCHUAN_RELAY_TOKEN`（分别保存在 macOS 钥匙串 / Windows 凭据管理器，不写明文配置）。
2. 点击 **「测试连接」**：
   - 在公司会提示直连成功；
   - 回家后会自动走中继并提示已通过中继连通目标 FTP 目录。
