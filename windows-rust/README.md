# 闪传 Windows Rust 原生版（`windows-rust`）

基于 Rust + `eframe`/`egui` 的轻量原生 Windows 实现，目标是 **零外部运行时依赖（无需 .NET 运行时，也无需 WebView2）**、极小单文件体积与低内存占用，同时保持与 macOS 版及 C# Windows 版完全一致的 FTP 传输协议与内外网安全策略。

> 本目录与现有 `windows/`（.NET 8 + WPF 版）及 macOS 版完全隔离，互不干扰。

## 目录结构

```text
windows-rust/
├── Cargo.toml                       # Cargo Workspace（已配置瘦身发布选项）
├── scripts/publish.ps1              # Windows 测试、单文件发布与便携 ZIP 打包
└── crates/
    ├── shanchuan-core/              # 跨平台核心库（macOS / Linux / Windows 均可运行全部测试）
    │   ├── locales/                 # 简体中文（默认）与英文双语资源（zh-Hans.json / en.json）
    │   ├── src/
    │   │   ├── i18n.rs              # 双语加载与占位符校验
    │   │   ├── models.rs            # 配置、快捷键、历史、日志、进度模型
    │   │   ├── network_policy.rs    # 显式内外网双层权限守卫
    │   │   ├── exclusions.rs        # 目录排除 glob 引擎（与双端规则完全兼容）
    │   │   ├── preparation.rs       # 单趟流式过滤压缩 + 边写边算 MD5 + 协议组装
    │   │   ├── safe_zip.rs          # 安全 ZIP 解压（拒绝对路径/穿越/符号链接/重名/保留名）
    │   │   ├── ftp_client.rs        # 轻量 RFC 959 被动模式 FTP 客户端（64KB 实时进度与即时取消）
    │   │   ├── transfer.rs          # 外网上传服务与只读连接测试（5s 读写、总限 10s）
    │   │   ├── receive.rs           # 内网轮询接收、MD5 校验、防覆盖提交与失败保留/重试清理
    │   │   ├── progress.rs          # 字节加权上传进度与准备子阶段进度
    │   │   ├── stores.rs            # 原子 JSON 持久化（%APPDATA%\ShanchuanRust）
    │   │   └── updater.rs           # ECDSA P-256 签名校验、内网只读 FTP 拉取、外网 GitHub/中继转发与原子自替换
    │   └── tests/
    │       ├── ftp_roundtrip.rs     # 127.0.0.1 回环模拟 FTP 端到端集成测试
    │       └── update_roundtrip.rs  # P-256 签名验证、外网转发、内网只读接收与自替换回环测试
    ├── shanchuan-relay/             # 公司 56 节点零落盘流式 HTTP→FTP 中继服务（支持 Linux/macOS/Windows）
    │   ├── src/lib.rs               # Bearer 鉴权、目录白名单、Expect 100-continue 与流式转写 FTP
    │   ├── src/main.rs              # 环境变量 / --env-file CLI 入口
    │   └── tests/relay_roundtrip.rs # 中继、自动回退、鉴权与分块流端到端集成测试
    └── shanchuan-win/               # Windows 原生桌面端（eframe/egui + Win32）
        ├── assets/                  # 闪传独立图标（app.ico / app.png）
        ├── build.rs                 # Windows 可执行文件图标与版本资源嵌入
        └── src/
            ├── main.rs              # 单实例检查与窗口启动
            ├── fonts.rs             # 系统中文无衬线字体自动加载（微软雅黑等，零字体包体积）
            ├── app.rs               # 队列调度、后台接收轮询、快捷键捕获与即时语言切换
            ├── overlay.rs           # 桌面进度通知卡片状态机（不抢焦点关闭、自动收起、预览与坐标计算）
            ├── ui.rs                # 主界面、配置中心、大规则编辑弹窗（非 Windows 回退卡片）
            └── platform/            # Win32 桌面悬浮进度窗、隐身托盘唤醒、凭据管理器、热键、剪贴板、托盘、自启
```

## 核心特性与性能优化

- **彻底消除大目录准备冗余开销**：
  - 现有目录打包改为**单趟流式过滤压缩**：遍历源目录并即时剪枝排除目录，直接流式写入 ZIP（不再先全量拷贝到临时目录）；
  - 写入 ZIP 时同步增量计算 MD5，省掉压缩后再全量回读数百 MB 压缩包的磁盘开销；
  - 默认开启极速压缩（DEFLATE Level 1），兼顾压缩率与大项目打包速度，并在悬浮进度卡片实时展示已处理文件数与字节数。
- **内网大文件实时接收进度、桌面右上角系统悬浮通知与原名落盘**：
  - 接收文件/文件夹时通过 FTP `SIZE` 查询实体大小，流式汇报下载字节进度、MD5 校验阶段与 ZIP 解压文件数进度（空轮询与纯文本接收不弹打扰）；每完成一条立即写入历史与剪贴板，支持随时取消并保留远端文件；
  - Windows 端使用独立原生 Win32 顶层非激活悬浮窗（`WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE` + 双缓冲 GDI 抗锯齿绘制 + Windows 11 原生圆角/阴影），与 macOS 版保持一致：**主窗口在后台、最小化或关闭隐藏到系统托盘时仍会实时弹出在当前屏幕工作区右上角**，且显示、拖动或点击均不抢占焦点、不占任务栏/Alt+Tab；点击 `×` 仅隐藏当前任务卡片而不中断收发，完成后 4 秒（取消后 3 秒）自动收起，失败保持可见；支持在配置中心点击「预览进度卡片」演示效果或从系统托盘菜单随时重新打开；
  - 同名文件处理默认采用**按批次时间戳子目录保存原名**（`<接收目录>\YYYYMMDD-HHMMSS\index.vue`），内网粘贴到项目永远保持原文件名且保留历史版本；配置中心可切换为**直接覆盖已有文件**（同盘两阶段原子替换，被其他程序占用时中止本次覆盖并保留远端文件）或**自动重命名保留**。
- **HTTPS 流式中继（回家 / 跨网段发送）**：
  - 外网发送端支持「直连 FTP / 自动（2 秒不可达切中继）/ 仅通过 HTTPS 中继」三种发送通道，中继令牌保存在系统凭据管理器（`ShanchuanRust/RelayToken`）；
  - 配合公司 `56` 节点部署的 `shanchuan-relay` 与阿里云 `109` 反代（关闭请求缓冲），文件全程 64 KB 流式转发直达公司局域网 FTP，不在 `109` 或 `56` 落盘，内网接收端零改动；详见 `../deploy/relay/README.md`。
- **与现有双端协议完全互通**：
  - 支持 UTF-8 文本控制文件、普通文件（去末位扩展名）、`877D1C` 标记 Office 文件路由、同名不同后缀自动合并文件夹、文件夹 ZIP 协议与 MD5 清单校验。
- **内外网显式权限与隔离数据**：
  - 内网只接收（禁止上传），外网只发送（禁止下载和删除），未配置时禁止收发；
  - 独立本机数据目录 `%APPDATA%\ShanchuanRust`（含 `settings.json`、`history.json`、`transfer-logs.json`、`receive-state.json`、`Media/`），FTP 密码写入独立凭据条目 `ShanchuanRust/FTP`，不干扰现有 C# 版数据。
- **简体中文与英文实时切换**：
  - 默认简体中文；在配置中心切换语言后立即刷新主界面、配置中心、进度卡片和托盘菜单，不重建窗口、不丢失输入草稿、不中断传输。
- **内网签名自动更新与原地原子自替换**：
  - 复用项目统一的 ECDSA P-256（SHA-256 / DER）公钥验签与 SHA-256 附件校验，拒绝篡改、重复 JSON 键、路径穿越、非 PE 文件与旧版本降级回放；
  - **内网模式**仅从 `<FTP目录>/shanchuan_updates/stable/win-rust-x64/` 只读轮询拉取已签名更新包（绝不联网，且永不删除共享目录内的更新文件，多台内网电脑可同时升级）；
  - **外网模式**每日 01:00（及手动点击检查）检查 GitHub 正式发行版，自动将 `Shanchuan-rust-win-x64.zip`、`update-manifest.json` 与 `update-manifest.sig`（签名最后上传作为提交栅栏）转发到内网 FTP（同时支持直连 FTP 与 `109 → 56` HTTPS 中继）；
  - 后台只下载并缓存，仅在用户点击「立即更新并重启」且当前无传输时原地原子替换 `Shanchuan.exe`（不启动 `cmd.exe` / PowerShell，避免内网杀软误报）并重启，下次启动自动清理旧备份文件。

## 本地构建与测试

### 1. 在 macOS / Linux / Windows 运行核心与回环 FTP 测试

```bash
cd windows-rust
cargo test --workspace
```

### 2. 在 Windows 10/11 构建单文件可执行程序与便携包

需要安装 Rust stable 工具链（MSVC 目标 `x86_64-pc-windows-msvc`）：

```powershell
powershell -ExecutionPolicy Bypass -File windows-rust/scripts/publish.ps1 -Target x86_64-pc-windows-msvc
```

构建产物位于：

```text
windows-rust/dist/x86_64-pc-windows-msvc/Shanchuan.exe
windows-rust/dist/Shanchuan-rust-win-x64.zip
```

也可以在 GitHub Actions 运行 **Windows Rust 构建与测试** 工作流下载 `Shanchuan-rust-windows-x64` 产物。

## 验收边界

核心协议、排除规则、流式 ZIP 与 MD5 一致性、安全解压、双语完整性、内外网权限守卫与回环 FTP 收发已覆盖自动化测试；Windows 全局热键、`SendInput` 模拟复制/粘贴、Windows 凭据管理器、系统托盘与真实内外网 FTP 权限仍需在目标 Windows 10/11 环境下真机验收。
