# Mochi_SSH

使用 **纯 Rust** 实现的桌面 SSH 客户端：业务核心在 `crates/mochi_ssh_core`，原生界面基于 **egui / eframe**（`src/gui`）。SSH、SFTP、端口转发、配置持久化、系统凭据、终端模拟、服务器监控、AI 助手、局域网聊天室和 MCP 服务器全部由 Rust 完成；运行时不依赖 Node.js、Electron、Tauri 或系统 WebView。

产品名称、窗口标题和可执行文件统一使用 `Mochi_SSH`；Cargo 包名采用小写 `mochi_ssh_core` / `mochi_ssh_gui`。Node.js 只用于可选的集成测试本地 fixture，与程序运行无关。

## 开发与构建

需要 Rust 1.100+ 以及对应平台的原生编译工具（首次构建会下载 Cargo 依赖并编译 OpenSSL，耗时较长）。

- Windows：Visual Studio Build Tools 的“使用 C++ 的桌面开发”和完整的原生 Windows Perl（如 Strawberry Perl，用于静态编译 OpenSSL）。`C:\Strawberry\perl\bin` 未在 PATH 时先将其加入 PATH。不需要为最终用户安装 OpenSSL DLL。
- Ubuntu / Debian：`build-essential pkg-config libssl-dev libdbus-1-dev libx11-dev libxcb1-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libgl1-mesa-dev libegl1-mesa-dev`。
- macOS：Xcode Command Line Tools，以及可供 pkg-config 找到的 OpenSSL（例如 Homebrew 的 `openssl@3`）。

```powershell
cargo run -p mochi_ssh_gui            # 开发运行（= npm start）
cargo build --release -p mochi_ssh_gui # 发布程序：target/release/Mochi_SSH.exe（= npm run build）
```

集成测试需要 Node.js 22.12+ 和本地 SSH fixture（`ssh2`）：

```powershell
npm ci --ignore-scripts
npm run test:integration
```

界面字体在启动时自动从系统加载：等宽字体优先 Consolas / Menlo / DejaVu Sans Mono，中文回退微软雅黑 / 苹方 / Noto Sans CJK；找不到时使用 egui 内置字体。终端字号、三套主题（樱花奶油 / 晚安芋泥 / 清新薄荷）在偏好设置中调整。

## 功能

- 连接认证：密码、OpenSSH / PEM 私钥、系统 SSH Agent 和交互式认证（OTP）。密码或私钥口令首次输入并成功登录后自动保存到系统凭据服务；后续连接自动读取并自动登录。凭据服务不可用时提示未保存，但本次登录仍可完成。
- 主机 SHA256 指纹首次连接时在原生对话框中确认并持久化；指纹变化时在认证前拒绝连接。
- 原生终端（`vt100` 解析 + egui 自绘）：UTF-8 / 中文宽字符、ANSI / 256 色、备用屏幕、TUI、5000 行回看（滚轮浏览）、鼠标拖选、`Ctrl+Shift+C` 复制 / `Ctrl+Shift+V` 粘贴、中文输入法组合输入。多标签页切换、本地终端标签。
- 跳板机：连接编辑框中按顺序勾选已保存连接（最多 4 级）。每一跳独立握手、主机指纹校验和认证；通过上一跳的 `direct-tcpip` 通道经本机临时中继连接下一跳。跳板机需事先保存密码/口令；暂不支持跳板机 OTP。
- 端口转发：本地转发（-L）、动态 SOCKS5（-D，仅监听 `127.0.0.1`，无认证，仅 CONNECT）、远程转发（-R，默认只绑定服务器 `127.0.0.1`）。每条转发可勾选“自动”，连接成功后自动启动并写入连接配置。
- 断线自动重连：意外断开后按 2/4/8/16/30 秒退避，连续 3 次失败停止；可在偏好设置关闭；手动断开不重连，重连后恢复自动转发。
- SFTP 文件面板：目录浏览、路径跳转、上传、下载（下载先写临时文件再原子替换）、文件夹递归上传（最多 2000 个文件，可选择覆盖或跳过已存在）、2 MB 以内文本文件在线编辑（保存前比对 mtime/大小，冲突可重新加载或覆盖保存）。
- 批量执行：向所选已连接会话并行执行命令（独立 exec 通道，不继承交互终端目录与环境，60 秒超时、约 48 KB 输出上限），结果可复制或导出。
- 同步输入：工具栏“同步输入”把键盘输入同时发送到所有已连接的 SSH 会话，开启前弹窗确认。
- 会话录制与回放：录制输出为 asciicast v2 文件，保存在数据目录的 `recordings/` 下（单文件上限 100 MB）；可回放并支持暂停、1x/2x/4x 与重播。
- 服务器监控：每 2 秒读取 Linux `/proc`、`df`、`ps`，显示 CPU、内存、负载、网络收发速率、磁盘占用与 Top 进程折线/进度条；非 Linux 给出不支持提示。
- 命令收藏、命令历史（按输入启发式记录在 SSH 终端中提交的命令，最多 500 条；在 vim/tmux 等交互程序中的按键可能被误记）。
- 服务工具面板：系统浏览器打开网页、TCP 端口测试、HTTP 测试（自定义方法/请求头/正文，不自动跟随重定向）、通过当前 SSH 会话建立本地转发并在系统浏览器打开内网服务。原内嵌网页视图已随 WebView 移除。
- SSH Agent 认证在连接编辑框的“认证方式”中选择，与 AI 助手配合使用。程序不会主动附加 SSH 登录密码或私钥。

SSH 协议使用 Rust `ssh2` 封装的 libssh2，并非自行实现密码学。

## 局域网聊天室

工具栏“聊天室”打开面板，聊天室绑定在当前标签的 SSH 会话上：

- **开房间**：填昵称和端口（默认 `45873`）为当前 SSH 会话开房，面板显示 `本机IP:端口`。房间监听本机所有网卡，首次使用需在系统防火墙中允许 Mochi_SSH 的入站连接；不连接任何外部服务器。
- **加入房间**：填房主地址（`192.168.1.20` 或 `192.168.1.20:45873`）、端口和昵称即可，**不需要先连接服务器**。加入后聊天面板显示房主的只读终端镜像和聊天内容，原 SSH 标签不受影响。
- **房主授权**：成员列表里逐个勾选“可输入”、“全部允许 / 全部禁止”或“移出”；只有被允许的访客能把命令写进房主终端；无权限时服务器拒绝并提示。
- **发送命令**：被允许的访客把输入框切到“命令”，一次一行（最多 2000 字符），确认后发送到房主会话的终端。
- **终端镜像**：房主开房时默认共享终端输出，可随时在面板取消；访客面板实时显示最近输出。
- **文件共享（点对点）**：点击“共享文件”只登记文件名、大小、临时端口和口令；下载者直接从共享者电脑取文件，不经过房主中转。单个文件最多 200 MB，每人最多 50 个；房主可移除任意条目并用“允许共享”控制登记权限。传输走明文 TCP，不支持断点续传，中断会留下 `.part` 文件。
- 聊天、命令和文件都是局域网明文 TCP，不加密；请只在可信局域网使用。聊天记录只保存在内存中。

## AI 助手

终端工具栏“AI”打开助手面板，右上角“设置”填写模型服务的 **Base URL、模型 ID、API Key**。接口使用 Chat Completions 协议，Base URL 后自动追加 `/chat/completions`；本机模型可使用 `http://localhost:端口/v1`，远程接口使用 HTTPS。三种执行权限模式均要求模型支持 `ssh_exec` 工具调用。

- **聊天模式**：解释命令、提供建议、分析你主动附加的终端选中文本或最近 80 行，不执行命令。
- **批准模式**：每条命令都显示命令、理由和服务器地址，点击“确认并执行”后才执行；只确认一次。
- **帮我批准**：后台按保守规则自动批准明确的只读检查（`uptime`、`free -h`、`systemctl status nginx --no-pager`、`journalctl -u nginx -n 30 --no-pager`、`tail -n 20 /var/log/app.log` 等）；安装、更新、删除、重启、sudo、管道、脚本、未知命令或无法判断影响的操作仍在卡片确认；模型声称“安全”不能绕过规则。规则是 SSH 场景的本地权限判断，不提供服务器文件系统沙箱。
- **完全掌控**：直接执行当前任务需要的命令，权限受当前 SSH 登录账户约束。
- 自动执行逐条显示实际命令、输出和批准来源；权限按会话隔离；命令绑定当前 SSH 目标和一次性令牌；执行后分析失败会保留输出，不会自动重试已执行命令。命令通过当前交互终端执行，聊天中保留可折叠结果。终端内容需手动附加；对话只保存在内存中。
- 支持“拉取模型”、按会话切换模型、批量导入 Markdown Skill（最多 50 个，单个 ≤ 32 KB，总计 ≤ 512 KB，仅启用的 Skill 加入请求）。API Key 由 Rust 后台使用，可选择存入系统凭据服务；配置 JSON 不保存明文密钥。

## 接入外部 Agent（MCP）

Mochi_SSH 可作为 **MCP（Model Context Protocol）stdio 服务器**被 Claude Desktop、Claude Code、Codex 或其他支持 stdio MCP 的 Agent 启动，由 Agent 复用桌面端保存的连接与系统凭据。

启动方式：`Mochi_SSH --mcp`（stdin/stdout 使用换行分隔的 JSON-RPC 2.0，日志只写 stderr，单线程顺序处理请求）。桌面端“设置 → 查看接入配置”会按当前程序路径生成以下配置并支持一键复制：

- **Claude Desktop**（`claude_desktop_config.json`）：
  ```json
  {"mcpServers": {"mochi": {"command": "C:\\Program Files\\Mochi_SSH\\Mochi_SSH.exe", "args": ["--mcp"]}}}
  ```
- **Claude Code**：`claude mcp add mochi -- "C:\Program Files\Mochi_SSH\Mochi_SSH.exe" --mcp`
- **Codex**（`~/.codex/config.toml`）：
  ```toml
  [mcp_servers.mochi]
  command = "C:\\Program Files\\Mochi_SSH\\Mochi_SSH.exe"
  args = ["--mcp"]
  ```

工具：`list_connections`、`connect`、`list_sessions`、`disconnect`、`exec`、`read_terminal`、`sftp_list`、`sftp_read`、`monitor`（只读/安全）；`sftp_write`、`sftp_upload`、`sftp_download`、`forward_start`、`forward_stop`（写入类）。

权限策略：默认仅只读检查命令（与 AI 助手相同的保守规则）自动执行，其他 `exec` 命令与所有写入、上传下载、端口转发都会被拒绝并说明原因。在桌面端“设置 → 外部 Agent（MCP）”勾选“允许外部 Agent 执行写入命令与文件修改”并保存后生效；运行中的 MCP 进程会在下一次工具调用时自动重新读取配置。

限制：stdio 模式没有界面，首次连接的服务器指纹需先在桌面端确认并信任；不支持 OTP 交互验证；`exec` 使用独立通道，每条命令互不共享工作目录与环境变量；与桌面端共用同一数据目录、`config.json` 和系统凭据。

## 其他工具与数据

- **SSH config**：侧栏“导入 SSH config”读取 `~/.ssh/config`（Host、HostName、User、Port、IdentityFile、ProxyJump、Include 与通配默认值），勾选后批量创建连接；“导出”生成 OpenSSH 格式文件（不直接改写你的 `~/.ssh/config`）。
- **密钥与主机指纹**：偏好设置中可生成 Ed25519 密钥（可选口令，OpenSSH 格式）并复制公钥；可查看并删除已记录的服务器指纹（服务器重装后删除旧指纹即可重新确认）。
- **代理**：偏好设置支持 SOCKS5 / HTTP CONNECT 代理；本地/局域网目标不使用代理。

开发模式使用本项目的 `data/`。发布版默认使用系统配置目录中的 `Mochi_SSH`：

| 平台 | 默认目录 |
| --- | --- |
| Windows | `%APPDATA%\Mochi_SSH` |
| macOS | `~/Library/Application Support/Mochi_SSH` |
| Linux | `$XDG_CONFIG_HOME/Mochi_SSH`，未设置时为 `~/.config/Mochi_SSH` |

可以用 `MOCHI_SSH_DATA_DIR` 显式指定数据目录，兼容旧的 `MOCHI_DATA_DIR`；同时设置时以新变量为准。便携使用时，在发布 EXE 旁建立名为 `portable-mode` 的空文件，数据将保存在旁边的 `data/`。

首次安装使用 `Mochi_SSH` 数据目录。如果新目录中没有 `config.json`，而系统配置目录下的旧 `Mochi SSH` 目录中已有该文件，程序会直接沿用旧目录，保留连接、主机指纹和按路径隔离的系统凭据。应用标识和系统凭据命名空间保持为 `com.mochi.ssh`。

原版 `config.json` 的连接、`knownHosts`、主题和命令收藏可继续读取。**旧 Electron safeStorage 密码需要重新输入并保存**：Rust 版保留旧密文但不会将其作为密码使用。配置 JSON 不含明文密码；配置损坏会报告启动错误并保留原文件。

## 验证

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
npm run test:integration
```

- `cargo test --workspace` 运行核心库单元测试：输入校验、配置保存与热刷新、凭据隔离、无凭据服务场景、旧密文保留、UTF-8 分包、跳过代理的本地目标、SOCKS5 握手解析、SSH config 解析/导出、监控解析、录制格式、密钥生成与 known_hosts、以及 MCP 协议/权限/参数校验；聊天室测试在本机回环地址上验证消息广播、未授权命令被拒绝、授权后命令进入回调、200 KB 文件点对点下载和共享权限；还包含 AI 助手的本地模拟模型协议与权限测试。
- `npm run test:integration`（`--ignored`）通过 Node.js `ssh2` 启动临时本地服务器，验证密码 / RSA / Ed25519 / OTP、主机指纹、终端输入输出与 PTY 大小、2 MB 二进制 SFTP 往返、失败下载不覆盖原文件、端口转发清理、动态/远程转发、远程文件编辑冲突、跳板机链路以及 MCP 工具端到端；不会连接真实服务器。
- `.github/workflows/desktop.yml` 配置 Windows / Linux / macOS 构建、测试与产物上传。仅本机实际执行过的检查可视为本机已验证。

## 代码布局

| 路径 | 职责 |
| --- | --- |
| `crates/mochi_ssh_core/` | 不依赖界面的 Rust 业务核心：SSH 会话、SFTP、转发、跳板机、凭据存储、监控、录制、AI 助手、聊天室、SSH config、密钥与 MCP 服务器 |
| `src/gui/src/main.rs` | 纯 Rust GUI 入口；`--mcp` 时进入 stdio MCP 模式 |
| `src/gui/src/app.rs` | 应用状态、会话事件分发、自动重连、后台任务结果处理 |
| `src/gui/src/panels.rs` | 标签栏/工具栏、侧栏、终端工作区、SFTP、AI、聊天室、监控面板 |
| `src/gui/src/dialogs.rs` | 连接编辑、设置、转发、批量、编辑器、回放、MCP 接入说明等对话框 |
| `src/gui/src/terminal.rs` | 基于 `vt100` 的终端解析、自绘网格与键盘/IME 输入编码 |
| `src/gui/src/backend.rs` | 任务线程、本地 PTY、SSH config 转换与系统对话框封装 |
| `src/gui/src/theme.rs` | 三套主题调色板与 egui 视觉样式 |
| `tests/fixture.js`、`tests/rust-fixture.js` | 集成测试使用的本地 SSH 服务器入口 |
