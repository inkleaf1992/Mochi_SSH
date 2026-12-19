//! MCP（Model Context Protocol）stdio 服务器：把 Mochi_SSH 的 SSH 能力暴露给外部 Agent。
//!
//! 由 `Mochi_SSH --mcp` 启动，stdin/stdout 使用换行分隔的 JSON-RPC 2.0，日志只写 stderr。
//! 只读诊断命令自动执行；写入类操作需要用户在桌面端设置中开启“允许外部 Agent 写入”。
use crate::agent::{is_read_only_check, validate_command};
use crate::model::ForwardRequest;
use crate::monitor::MonitorCache;
use crate::{Interaction, Prompt, SshService, Store, TerminalSize};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{BufRead, Write},
    path::PathBuf,
    sync::{
        atomic::AtomicBool,
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const SUPPORTED_VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", "2025-06-18"];
const LATEST_VERSION: &str = "2025-06-18";
const TERMINAL_BUFFER_LIMIT: usize = 64 * 1024;
const WRITE_HINT: &str = "该操作需要写入权限，已被 MCP 权限策略拒绝。可在 Mochi_SSH 偏好设置 → 外部 Agent（MCP）中开启『允许外部 Agent 执行写入命令与文件修改』后重试。";
const COMMAND_HINT: &str = "该命令不在自动允许的只读范围内，已被 MCP 权限策略拒绝。可在 Mochi_SSH 偏好设置 → 外部 Agent（MCP）中开启『允许外部 Agent 执行写入命令与文件修改』后重试，或改用只读检查命令（如 uptime、df -h、systemctl status、tail /var/log/…）。";

/// 命令权限判断（纯函数，便于单元测试）。
#[derive(Debug, PartialEq, Eq)]
pub enum PolicyDecision {
    AllowReadOnly,
    AllowWrite,
    Deny,
}

pub fn command_policy(command: &str, allow_write: bool) -> PolicyDecision {
    if is_read_only_check(command) {
        PolicyDecision::AllowReadOnly
    } else if allow_write {
        PolicyDecision::AllowWrite
    } else {
        PolicyDecision::Deny
    }
}

#[derive(Default)]
struct EventState {
    /// 每个会话最近一次 connected / error / closed 事件。
    status: Mutex<HashMap<String, Value>>,
    /// 每个会话最近的终端输出（有界）。
    terminal: Mutex<HashMap<String, String>>,
    sessions: Mutex<HashMap<String, SessionInfo>>,
}

#[derive(Clone)]
struct SessionInfo {
    connection: String,
    target: String,
    status: String,
}

fn push_bounded(buffer: &mut String, text: &str) {
    if text.is_empty() {
        return;
    }
    buffer.push_str(text);
    if buffer.len() > TERMINAL_BUFFER_LIMIT * 2 {
        let mut cut = buffer.len() - TERMINAL_BUFFER_LIMIT;
        while cut < buffer.len() && !buffer.is_char_boundary(cut) {
            cut += 1;
        }
        buffer.drain(..cut);
    }
}

fn tail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut cut = text.len() - max_bytes;
    while cut < text.len() && !text.is_char_boundary(cut) {
        cut += 1;
    }
    text[cut..].to_owned()
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn error_response(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// stdio 模式下无法弹出主机指纹确认或交互式验证窗口。
struct HeadlessInteraction;
impl Interaction for HeadlessInteraction {
    fn confirm_host(
        &self,
        host: &str,
        fingerprint: &str,
        _cancelled: &AtomicBool,
    ) -> Result<bool> {
        eprintln!("[mochi-mcp] 需要确认主机指纹 {host} {fingerprint}，stdio 模式下不会自动信任");
        Ok(false)
    }
    fn keyboard(
        &self,
        _id: &str,
        _name: &str,
        _instructions: &str,
        prompts: Vec<Prompt>,
        _cancelled: &AtomicBool,
    ) -> Result<Option<Vec<String>>> {
        eprintln!(
            "[mochi-mcp] 服务器请求交互式验证（{} 个字段），stdio 模式不支持",
            prompts.len()
        );
        Ok(None)
    }
}

enum ToolFailure {
    Params(String),
    Runtime(anyhow::Error),
}
impl From<anyhow::Error> for ToolFailure {
    fn from(error: anyhow::Error) -> Self {
        ToolFailure::Runtime(error)
    }
}

fn arg_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, ToolFailure> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ToolFailure::Params(format!("缺少或无效的参数 {key}")))
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn valid_remote_path(path: &str) -> Result<(), ToolFailure> {
    if path.contains('\0') || path.len() > 32768 {
        return Err(ToolFailure::Params("无效的远端路径".into()));
    }
    Ok(())
}

pub struct McpServer {
    store: Arc<Mutex<Store>>,
    ssh: Arc<SshService>,
    monitor: MonitorCache,
    state: Arc<EventState>,
}

impl McpServer {
    pub fn new(store: Arc<Mutex<Store>>) -> Self {
        let state = Arc::new(EventState::default());
        let sink_state = state.clone();
        let ssh = Arc::new(SshService::new(
            store.clone(),
            Arc::new(move |event| {
                let Some(id) = event["id"].as_str().map(str::to_owned) else {
                    return;
                };
                match event["type"].as_str() {
                    Some("data") => {
                        if let Some(text) = event["data"].as_str() {
                            let mut buffers = sink_state.terminal.lock().unwrap();
                            push_bounded(buffers.entry(id).or_default(), text);
                        }
                    }
                    Some(kind @ ("connected" | "error" | "closed")) => {
                        {
                            let mut sessions = sink_state.sessions.lock().unwrap();
                            if let Some(info) = sessions.get_mut(&id) {
                                info.status = kind.to_owned();
                            }
                        }
                        sink_state.status.lock().unwrap().insert(id, event.clone());
                    }
                    _ => {}
                }
            }),
            Arc::new(HeadlessInteraction),
        ));
        Self {
            store,
            ssh,
            monitor: MonitorCache::default(),
            state,
        }
    }

    fn remove_session(&self, id: &str) {
        self.state.sessions.lock().unwrap().remove(id);
        self.state.terminal.lock().unwrap().remove(id);
        self.state.status.lock().unwrap().remove(id);
    }

    fn ensure_session(&self, id: &str) -> Result<(), ToolFailure> {
        if self.state.sessions.lock().unwrap().contains_key(id) {
            Ok(())
        } else {
            Err(ToolFailure::Runtime(anyhow!(
                "会话不存在或已断开：{id}。可调用 list_sessions 查看当前会话。"
            )))
        }
    }

    fn initialize(&self, params: &Value) -> Value {
        let requested = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or("");
        let version = if SUPPORTED_VERSIONS.contains(&requested) {
            requested
        } else {
            LATEST_VERSION
        };
        json!({
            "protocolVersion": version,
            "capabilities": {"tools": {"listChanged": false}},
            "serverInfo": {"name": "mochi-ssh", "title": "Mochi_SSH", "version": env!("CARGO_PKG_VERSION")},
            "instructions": "Mochi_SSH exposes saved SSH connections to this agent. Call list_connections first, then connect with a connection id or a unique name. Read-only diagnostic commands run automatically; write operations (non read-only exec, SFTP writes/uploads/downloads, port forwarding) are refused unless the user enables write access in Mochi_SSH settings. exec uses an independent non-interactive channel: no TTY and no shared working directory or environment."
        })
    }

    /// 处理一行 JSON-RPC 消息；请求返回响应行，通知返回 None。
    pub fn handle_line(&mut self, line: &str) -> Option<String> {
        let line = line.trim();
        if line.is_empty() {
            return None;
        }
        let message: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(_) => return Some(error_response(Value::Null, -32700, "Parse error").to_string()),
        };
        let Some(object) = message.as_object() else {
            return Some(error_response(Value::Null, -32600, "Invalid Request").to_string());
        };
        let id = object.get("id").cloned();
        let method = object.get("method").and_then(Value::as_str);
        let params = object.get("params").cloned().unwrap_or(Value::Null);
        let Some(method) = method else {
            // 没有 method 的带 id 消息是无效请求；通知类响应直接忽略。
            return id.map(|id| error_response(id, -32600, "Invalid Request").to_string());
        };
        // 通知（没有 id）不回复。
        let id = id?;
        let response = match method {
            "initialize" => Ok(self.initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": tool_definitions()})),
            "tools/call" => self.call_tool_request(&params),
            other => Err((-32601, format!("Method not found: {other}"))),
        };
        Some(
            match response {
                Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                Err((code, message)) => error_response(id, code, &message),
            }
            .to_string(),
        )
    }

    fn call_tool_request(&mut self, params: &Value) -> Result<Value, (i32, String)> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or((-32602, "缺少工具名称".to_owned()))?;
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !arguments.is_object() {
            return Err((-32602, "工具参数必须是 JSON 对象".to_owned()));
        }
        if !tool_definitions()
            .iter()
            .any(|tool| tool["name"].as_str() == Some(name))
        {
            return Err((-32602, format!("未知工具：{name}")));
        }
        // 配置可能被桌面端修改（例如开启“允许写入”），每次调用前热刷新。
        match self.store.lock().unwrap().refresh_if_changed() {
            Ok(_) => {}
            Err(error) => eprintln!("[mochi-mcp] 重新读取配置失败：{error:#}"),
        }
        let allow_write = self.store.lock().unwrap().settings().mcp_allow_write;
        match self.call_tool(name, &arguments, allow_write) {
            Ok(text) => Ok(json!({"content": [{"type": "text", "text": text}], "isError": false})),
            Err(ToolFailure::Params(message)) => Err((-32602, message)),
            Err(ToolFailure::Runtime(error)) => Ok(json!({
                "content": [{"type": "text", "text": format!("{error:#}")}],
                "isError": true
            })),
        }
    }

    fn call_tool(
        &mut self,
        name: &str,
        args: &Value,
        allow_write: bool,
    ) -> Result<String, ToolFailure> {
        match name {
            "list_connections" => self.list_connections(),
            "connect" => self.connect(args),
            "list_sessions" => self.list_sessions(),
            "disconnect" => self.disconnect(args),
            "exec" => self.exec(args, allow_write),
            "read_terminal" => self.read_terminal(args),
            "sftp_list" => self.sftp_list(args),
            "sftp_read" => self.sftp_read(args),
            "sftp_write" => self.sftp_write(args, allow_write),
            "sftp_upload" => self.sftp_upload(args, allow_write),
            "sftp_download" => self.sftp_download(args, allow_write),
            "forward_start" => self.forward_start(args, allow_write),
            "forward_stop" => self.forward_stop(args, allow_write),
            "monitor" => self.monitor(args),
            other => Err(ToolFailure::Params(format!("未知工具：{other}"))),
        }
    }

    fn list_connections(&self) -> Result<String, ToolFailure> {
        let state = {
            let store = self.store.lock().unwrap();
            store.public_state()
        };
        let profiles = state["profiles"].as_array().cloned().unwrap_or_default();
        let connections: Vec<Value> = profiles
            .iter()
            .map(|profile| {
                json!({
                    "id": profile["id"],
                    "name": profile["name"],
                    "host": profile["host"],
                    "port": profile["port"],
                    "username": profile["username"],
                    "auth": profile["auth"],
                    "group": profile["group"],
                    "hasSecret": profile["hasSecret"],
                    "jumpCount": profile["jump"].as_array().map(Vec::len).unwrap_or(0),
                    "forwardCount": profile["forwards"].as_array().map(Vec::len).unwrap_or(0),
                })
            })
            .collect();
        Ok(pretty(&json!({"connections": connections})))
    }

    fn connect(&mut self, args: &Value) -> Result<String, ToolFailure> {
        let requested = arg_str(args, "connection")?;
        let profile = {
            let mut store = self.store.lock().unwrap();
            let _ = store.refresh_if_changed();
            let state = store.public_state();
            let profiles = state["profiles"].as_array().cloned().unwrap_or_default();
            let matches: Vec<Value> = profiles
                .iter()
                .filter(|profile| {
                    profile["id"].as_str() == Some(requested)
                        || profile["name"]
                            .as_str()
                            .is_some_and(|name| name.eq_ignore_ascii_case(requested))
                })
                .cloned()
                .collect();
            match matches.len() {
                0 => {
                    return Err(ToolFailure::Runtime(anyhow!(
                        "找不到已保存的连接：{requested}。请先在 Mochi_SSH 中创建连接，或调用 list_connections 查看可用连接。"
                    )))
                }
                1 => matches[0].clone(),
                _ => {
                    return Err(ToolFailure::Runtime(anyhow!(
                        "存在多个同名连接“{requested}”，请改用连接 id。"
                    )))
                }
            }
        };
        let connection_name = profile["name"].as_str().unwrap_or_default().to_owned();
        let target = format!(
            "{}@{}:{}",
            profile["username"].as_str().unwrap_or_default(),
            profile["host"].as_str().unwrap_or_default(),
            profile["port"]
        );
        let session_id = self
            .ssh
            .connect(&profile, String::new(), TerminalSize::default())
            .map_err(|error| ToolFailure::Runtime(anyhow!("{error:#}")))?;
        self.state.sessions.lock().unwrap().insert(
            session_id.clone(),
            SessionInfo {
                connection: connection_name.clone(),
                target: target.clone(),
                status: "connecting".into(),
            },
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let event = self.state.status.lock().unwrap().get(&session_id).cloned();
            if let Some(event) = event {
                match event["type"].as_str() {
                    Some("connected") => break,
                    Some("error") => {
                        let message = event["message"]
                            .as_str()
                            .unwrap_or("连接失败")
                            .to_owned();
                        self.remove_session(&session_id);
                        return Err(ToolFailure::Runtime(anyhow!(format!(
                            "{message}{}",
                            connection_hint(&message)
                        ))));
                    }
                    Some("closed") => {
                        self.remove_session(&session_id);
                        return Err(ToolFailure::Runtime(anyhow!("连接已关闭：{target}")));
                    }
                    _ => {}
                }
            }
            if Instant::now() >= deadline {
                self.ssh.disconnect(&session_id);
                self.remove_session(&session_id);
                return Err(ToolFailure::Runtime(anyhow!("连接超时（30 秒）：{target}")));
            }
            thread::sleep(Duration::from_millis(20));
        }
        if let Some(info) = self
            .state
            .sessions
            .lock()
            .unwrap()
            .get_mut(&session_id)
        {
            info.status = "connected".into();
        }
        Ok(pretty(&json!({
            "session_id": session_id,
            "connection": connection_name,
            "target": target,
            "status": "connected"
        })))
    }

    fn list_sessions(&self) -> Result<String, ToolFailure> {
        let sessions = self.state.sessions.lock().unwrap();
        let list: Vec<Value> = sessions
            .iter()
            .map(|(id, info)| {
                json!({
                    "session_id": id,
                    "connection": info.connection,
                    "target": info.target,
                    "status": info.status,
                })
            })
            .collect();
        Ok(pretty(&json!({"sessions": list})))
    }

    fn disconnect(&mut self, args: &Value) -> Result<String, ToolFailure> {
        let session_id = arg_str(args, "session_id")?;
        if self.state.sessions.lock().unwrap().remove(session_id).is_none() {
            return Err(ToolFailure::Runtime(anyhow!(
                "会话不存在或已断开：{session_id}"
            )));
        }
        self.ssh.disconnect(session_id);
        self.state.terminal.lock().unwrap().remove(session_id);
        self.state.status.lock().unwrap().remove(session_id);
        Ok(pretty(&json!({"disconnected": true, "session_id": session_id})))
    }

    fn exec(&mut self, args: &Value, allow_write: bool) -> Result<String, ToolFailure> {
        let session_id = arg_str(args, "session_id")?;
        let command = arg_str(args, "command")?;
        self.ensure_session(session_id)?;
        validate_command(command).map_err(|error| ToolFailure::Runtime(anyhow!("{error:#}")))?;
        let decision = command_policy(command, allow_write);
        if decision == PolicyDecision::Deny {
            return Err(ToolFailure::Runtime(anyhow!(COMMAND_HINT)));
        }
        let result = self
            .ssh
            .exec(session_id, command, Arc::new(AtomicBool::new(false)))
            .map_err(|error| ToolFailure::Runtime(anyhow!("{error:#}")))?;
        Ok(pretty(&json!({
            "command": command,
            "approval": if decision == PolicyDecision::AllowReadOnly { "read-only-auto" } else { "write-enabled" },
            "stdout": result["stdout"],
            "stderr": result["stderr"],
            "exitCode": result["exitCode"],
            "timedOut": result["timedOut"],
            "truncated": result["truncated"],
            "note": result["note"],
        })))
    }

    fn read_terminal(&self, args: &Value) -> Result<String, ToolFailure> {
        let session_id = arg_str(args, "session_id")?;
        self.ensure_session(session_id)?;
        let max_bytes = args
            .get("max_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(16 * 1024)
            .min(TERMINAL_BUFFER_LIMIT as u64) as usize;
        let buffer = self
            .state
            .terminal
            .lock()
            .unwrap()
            .get(session_id)
            .cloned()
            .unwrap_or_default();
        let text = tail(&buffer, max_bytes);
        Ok(pretty(&json!({
            "session_id": session_id,
            "bytes": text.len(),
            "text": text,
            "note": "最近 64 KB 终端输出的末尾部分，包含 ANSI 控制序列"
        })))
    }

    fn sftp_list(&self, args: &Value) -> Result<String, ToolFailure> {
        let session_id = arg_str(args, "session_id")?;
        let path = opt_str(args, "path").unwrap_or("");
        self.ensure_session(session_id)?;
        valid_remote_path(path)?;
        let result = self
            .ssh
            .list(session_id, path)
            .map_err(|error| ToolFailure::Runtime(anyhow!("{error:#}")))?;
        Ok(pretty(&result))
    }

    fn sftp_read(&self, args: &Value) -> Result<String, ToolFailure> {
        let session_id = arg_str(args, "session_id")?;
        let path = arg_str(args, "path")?;
        self.ensure_session(session_id)?;
        valid_remote_path(path)?;
        let result = self
            .ssh
            .read_file(session_id, path)
            .map_err(|error| ToolFailure::Runtime(anyhow!("{error:#}")))?;
        Ok(pretty(&result))
    }

    fn sftp_write(&self, args: &Value, allow_write: bool) -> Result<String, ToolFailure> {
        if !allow_write {
            return Err(ToolFailure::Runtime(anyhow!(WRITE_HINT)));
        }
        let session_id = arg_str(args, "session_id")?;
        let path = arg_str(args, "path")?;
        let content = args
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolFailure::Params("缺少参数 content".into()))?;
        let overwrite = args
            .get("overwrite")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.ensure_session(session_id)?;
        valid_remote_path(path)?;
        let exists = self
            .ssh
            .exists(session_id, path)
            .map_err(|error| ToolFailure::Runtime(anyhow!("{error:#}")))?;
        if exists && !overwrite {
            return Err(ToolFailure::Runtime(anyhow!(
                "远端文件已存在：{path}。如需覆盖请将 overwrite 设为 true。"
            )));
        }
        let result = self
            .ssh
            .write_file(session_id, path, content, 0, 0, overwrite)
            .map_err(|error| ToolFailure::Runtime(anyhow!("{error:#}")))?;
        Ok(pretty(&result))
    }

    fn sftp_upload(&self, args: &Value, allow_write: bool) -> Result<String, ToolFailure> {
        if !allow_write {
            return Err(ToolFailure::Runtime(anyhow!(WRITE_HINT)));
        }
        let session_id = arg_str(args, "session_id")?;
        let local_path = PathBuf::from(arg_str(args, "local_path")?);
        let remote_path = arg_str(args, "remote_path")?;
        self.ensure_session(session_id)?;
        valid_remote_path(remote_path)?;
        if !local_path.is_file() {
            return Err(ToolFailure::Runtime(anyhow!(
                "本地文件不存在：{}",
                local_path.display()
            )));
        }
        self.ssh
            .transfer(session_id, true, local_path, remote_path.to_owned())
            .map_err(|error| ToolFailure::Runtime(anyhow!("{error:#}")))?;
        Ok(pretty(&json!({"uploaded": remote_path})))
    }

    fn sftp_download(&self, args: &Value, allow_write: bool) -> Result<String, ToolFailure> {
        if !allow_write {
            return Err(ToolFailure::Runtime(anyhow!(WRITE_HINT)));
        }
        let session_id = arg_str(args, "session_id")?;
        let remote_path = arg_str(args, "remote_path")?;
        let local_path = PathBuf::from(arg_str(args, "local_path")?);
        self.ensure_session(session_id)?;
        valid_remote_path(remote_path)?;
        self.ssh
            .transfer(session_id, false, local_path, remote_path.to_owned())
            .map_err(|error| ToolFailure::Runtime(anyhow!("{error:#}")))?;
        Ok(pretty(&json!({"downloaded": local_path.to_string_lossy()})))
    }

    fn forward_start(&self, args: &Value, allow_write: bool) -> Result<String, ToolFailure> {
        if !allow_write {
            return Err(ToolFailure::Runtime(anyhow!(WRITE_HINT)));
        }
        let session_id = arg_str(args, "session_id")?;
        self.ensure_session(session_id)?;
        let request = ForwardRequest::validate(&json!({
            "kind": args.get("kind").cloned().unwrap_or(Value::Null),
            "localPort": args.get("local_port").cloned().unwrap_or(Value::Null),
            "remoteHost": args.get("remote_host").cloned().unwrap_or(Value::Null),
            "remotePort": args.get("remote_port").cloned().unwrap_or(Value::Null),
            "bindHost": args.get("bind_host").cloned().unwrap_or(Value::Null),
        }))
        .map_err(|error| ToolFailure::Runtime(anyhow!("{error:#}")))?;
        let result = self
            .ssh
            .forward(session_id, request)
            .map_err(|error| ToolFailure::Runtime(anyhow!("{error:#}")))?;
        Ok(pretty(&result))
    }

    fn forward_stop(&self, args: &Value, allow_write: bool) -> Result<String, ToolFailure> {
        if !allow_write {
            return Err(ToolFailure::Runtime(anyhow!(WRITE_HINT)));
        }
        let session_id = arg_str(args, "session_id")?;
        let kind = opt_str(args, "kind").unwrap_or("local");
        let port = args
            .get("port")
            .and_then(Value::as_u64)
            .filter(|port| (1..=65535).contains(port))
            .ok_or_else(|| ToolFailure::Params("缺少或无效的参数 port".into()))?
            as u16;
        self.ensure_session(session_id)?;
        self.ssh
            .stop_forward(session_id, kind, port)
            .map_err(|error| ToolFailure::Runtime(anyhow!("{error:#}")))?;
        Ok(pretty(&json!({"stopped": true, "kind": kind, "port": port})))
    }

    fn monitor(&self, args: &Value) -> Result<String, ToolFailure> {
        let session_id = arg_str(args, "session_id")?;
        self.ensure_session(session_id)?;
        let result = self
            .monitor
            .collect(&self.ssh, session_id)
            .map_err(|error| ToolFailure::Runtime(anyhow!("{error:#}")))?;
        Ok(pretty(&result))
    }

    /// 运行 stdio 传输循环，返回进程退出码。
    pub fn run_stdio(&mut self) -> i32 {
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        let mut reader = stdin.lock();
        let mut writer = stdout.lock();
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) => {
                    eprintln!("[mochi-mcp] 读取 stdin 失败：{error}");
                    return 1;
                }
            }
            if let Some(response) = self.handle_line(&line) {
                if writeln!(writer, "{response}")
                    .and_then(|_| writer.flush())
                    .is_err()
                {
                    return 1;
                }
            }
        }
        self.ssh.destroy();
        0
    }
}

fn connection_hint(message: &str) -> &'static str {
    if message.contains("未信任服务器身份") || message.contains("主机密钥") {
        "。首次连接或服务器重装后，请先在 Mochi_SSH 桌面端连接并确认服务器指纹。"
    } else if message.contains("交互式认证") || message.contains("SSH 认证失败") {
        "。stdio 模式不支持交互式验证（OTP）；请使用已保存的密码/密钥，或先在桌面端完成认证并保存凭据。"
    } else {
        ""
    }
}

fn schema_object(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

/// MCP `tools/list` 返回的工具定义。
pub fn tool_definitions() -> Vec<Value> {
    let session_property = json!({"type": "string", "description": "Session id returned by connect"});
    let path_property = json!({"type": "string", "description": "Absolute remote path"});
    vec![
        json!({
            "name": "list_connections",
            "description": "List saved Mochi_SSH connections (id, name, host, port, username, auth type, group, whether a secret is stored, jump host count). Secrets are never returned. Call this before connect.",
            "inputSchema": schema_object(json!({}), &[]),
            "annotations": {"readOnlyHint": true, "destructiveHint": false, "openWorldHint": false}
        }),
        json!({
            "name": "connect",
            "description": "Open an SSH session using a saved connection (by id or unique name) and its stored credentials. The host key must already be trusted in the Mochi_SSH desktop app; interactive OTP prompts are not supported in stdio mode. Returns session_id.",
            "inputSchema": schema_object(json!({
                "connection": {"type": "string", "description": "Saved connection id or unique connection name", "minLength": 1, "maxLength": 80}
            }), &["connection"]),
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": true}
        }),
        json!({
            "name": "list_sessions",
            "description": "List SSH sessions currently held by this MCP server process.",
            "inputSchema": schema_object(json!({}), &[]),
            "annotations": {"readOnlyHint": true, "destructiveHint": false, "openWorldHint": false}
        }),
        json!({
            "name": "disconnect",
            "description": "Close an SSH session opened by this MCP server and release its resources.",
            "inputSchema": schema_object(json!({"session_id": session_property}), &["session_id"]),
            "annotations": {"readOnlyHint": false, "destructiveHint": true, "openWorldHint": false}
        }),
        json!({
            "name": "exec",
            "description": "Run a shell command on the remote server through an independent, non-interactive exec channel (no TTY; does not inherit the interactive terminal's working directory or environment; 60s timeout; about 48 KB output cap). Read-only diagnostics such as uptime, df -h, free -h, ps aux, systemctl status, journalctl, tail /var/log/... run automatically. Any other command (install, restart, rm, sudo, pipes, redirection, scripts) is rejected unless the user enabled write access in Mochi_SSH settings.",
            "inputSchema": schema_object(json!({
                "session_id": session_property,
                "command": {"type": "string", "description": "Command to execute", "minLength": 1, "maxLength": 16000}
            }), &["session_id", "command"]),
            "annotations": {"readOnlyHint": false, "destructiveHint": true, "openWorldHint": true}
        }),
        json!({
            "name": "read_terminal",
            "description": "Return the latest terminal output captured for a session (bounded to the last 64 KB, ANSI sequences included). Useful to read the login banner or asynchronous output.",
            "inputSchema": schema_object(json!({
                "session_id": session_property,
                "max_bytes": {"type": "integer", "minimum": 256, "maximum": TERMINAL_BUFFER_LIMIT, "description": "Maximum bytes from the end (default 16384)"}
            }), &["session_id"]),
            "annotations": {"readOnlyHint": true, "destructiveHint": false, "openWorldHint": false}
        }),
        json!({
            "name": "sftp_list",
            "description": "List a remote directory through SFTP. Omit path to start at the login directory.",
            "inputSchema": schema_object(json!({
                "session_id": session_property,
                "path": {"type": "string", "description": "Remote directory (optional)"}
            }), &["session_id"]),
            "annotations": {"readOnlyHint": true, "destructiveHint": false, "openWorldHint": true}
        }),
        json!({
            "name": "sftp_read",
            "description": "Read a remote text file (up to 2 MB) through SFTP. Binary files are rejected.",
            "inputSchema": schema_object(json!({"session_id": session_property, "path": path_property}), &["session_id", "path"]),
            "annotations": {"readOnlyHint": true, "destructiveHint": false, "openWorldHint": true}
        }),
        json!({
            "name": "monitor",
            "description": "Collect a read-only Linux server snapshot (CPU, memory, load, network rates, disks, top processes) using /proc, df and ps. Returns supported=false on unsupported systems.",
            "inputSchema": schema_object(json!({"session_id": session_property}), &["session_id"]),
            "annotations": {"readOnlyHint": true, "destructiveHint": false, "openWorldHint": true}
        }),
        json!({
            "name": "sftp_write",
            "description": "Create or overwrite a remote text file through SFTP. Requires write access enabled in Mochi_SSH settings. Existing files are only replaced when overwrite is true.",
            "inputSchema": schema_object(json!({
                "session_id": session_property,
                "path": path_property,
                "content": {"type": "string", "description": "Complete new file content (UTF-8, up to 2 MB)", "maxLength": 2097152},
                "overwrite": {"type": "boolean", "description": "Replace an existing file (default false)"}
            }), &["session_id", "path", "content"]),
            "annotations": {"readOnlyHint": false, "destructiveHint": true, "openWorldHint": true}
        }),
        json!({
            "name": "sftp_upload",
            "description": "Upload a local file to the remote server through SFTP. Requires write access enabled in Mochi_SSH settings.",
            "inputSchema": schema_object(json!({
                "session_id": session_property,
                "local_path": {"type": "string", "description": "Local file path on this computer"},
                "remote_path": path_property
            }), &["session_id", "local_path", "remote_path"]),
            "annotations": {"readOnlyHint": false, "destructiveHint": true, "openWorldHint": true}
        }),
        json!({
            "name": "sftp_download",
            "description": "Download a remote file to a local path (atomic replace). Requires write access enabled in Mochi_SSH settings.",
            "inputSchema": schema_object(json!({
                "session_id": session_property,
                "remote_path": path_property,
                "local_path": {"type": "string", "description": "Local destination file path on this computer"}
            }), &["session_id", "remote_path", "local_path"]),
            "annotations": {"readOnlyHint": false, "destructiveHint": true, "openWorldHint": true}
        }),
        json!({
            "name": "forward_start",
            "description": "Start an SSH port forward: kind=local (local_port -> remote_host:remote_port via server), kind=dynamic (SOCKS5 on 127.0.0.1:local_port), or kind=remote (server bind_host:remote_port -> local 127.0.0.1:local_port). Requires write access enabled in Mochi_SSH settings.",
            "inputSchema": schema_object(json!({
                "session_id": session_property,
                "kind": {"type": "string", "enum": ["local", "dynamic", "remote"], "description": "Forward kind (default local)"},
                "local_port": {"type": "integer", "minimum": 1, "maximum": 65535},
                "remote_host": {"type": "string", "description": "Target host for kind=local (default 127.0.0.1)"},
                "remote_port": {"type": "integer", "minimum": 1, "maximum": 65535, "description": "Target port for kind=local, or server listening port for kind=remote"},
                "bind_host": {"type": "string", "description": "Server bind address for kind=remote (default 127.0.0.1)"}
            }), &["session_id", "local_port"]),
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": true}
        }),
        json!({
            "name": "forward_stop",
            "description": "Stop a port forward previously started on this session. For kind=remote pass the server listening port; otherwise the local port. Requires write access enabled in Mochi_SSH settings.",
            "inputSchema": schema_object(json!({
                "session_id": session_property,
                "kind": {"type": "string", "enum": ["local", "dynamic", "remote"], "description": "Forward kind (default local)"},
                "port": {"type": "integer", "minimum": 1, "maximum": 65535}
            }), &["session_id", "port"]),
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false}
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Credentials;
    use anyhow::Result as AnyResult;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct MemoryCredentials(Mutex<BTreeMap<String, String>>);
    impl Credentials for MemoryCredentials {
        fn available(&self) -> bool {
            true
        }
        fn get(&self, id: &str) -> AnyResult<Option<String>> {
            Ok(self.0.lock().unwrap().get(id).cloned())
        }
        fn set(&self, id: &str, secret: &str) -> AnyResult<()> {
            self.0.lock().unwrap().insert(id.into(), secret.into());
            Ok(())
        }
        fn delete(&self, id: &str) -> AnyResult<()> {
            self.0.lock().unwrap().remove(id);
            Ok(())
        }
    }

    fn server() -> (tempfile::TempDir, McpServer) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::with_credentials(dir.path(), Arc::new(MemoryCredentials::default()))
            .unwrap();
        let server = McpServer::new(Arc::new(Mutex::new(store)));
        (dir, server)
    }

    fn request(server: &mut McpServer, message: Value) -> Value {
        let line = message.to_string();
        serde_json::from_str(&server.handle_line(&line).expect("expected a response")).unwrap()
    }

    fn tool_call(server: &mut McpServer, name: &str, arguments: Value) -> Value {
        request(
            server,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}}),
        )
    }

    #[test]
    fn initialize_negotiates_protocol_and_lists_tools() {
        let (_dir, mut server) = server();
        let response = request(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}}),
        );
        assert_eq!(response["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(response["result"]["capabilities"]["tools"]["listChanged"], false);
        assert_eq!(response["result"]["serverInfo"]["name"], "mochi-ssh");
        let fallback = request(
            &mut server,
            json!({"jsonrpc": "2.0", "id": "text-id", "method": "initialize", "params": {"protocolVersion": "1999-01-01"}}),
        );
        assert_eq!(fallback["id"], "text-id");
        assert_eq!(fallback["result"]["protocolVersion"], LATEST_VERSION);

        let list = request(&mut server, json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}));
        let tools = list["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().filter_map(|tool| tool["name"].as_str()).collect();
        for expected in [
            "list_connections",
            "connect",
            "list_sessions",
            "disconnect",
            "exec",
            "read_terminal",
            "sftp_list",
            "sftp_read",
            "monitor",
            "sftp_write",
            "sftp_upload",
            "sftp_download",
            "forward_start",
            "forward_stop",
        ] {
            assert!(names.contains(&expected), "missing tool {expected}");
        }
        for tool in tools {
            assert_eq!(tool["inputSchema"]["type"], "object");
            assert!(tool["inputSchema"]["properties"].is_object());
            assert!(tool["annotations"]["readOnlyHint"].is_boolean());
            assert!(!tool["description"].as_str().unwrap().is_empty());
        }
        let exec = tools.iter().find(|tool| tool["name"] == "exec").unwrap();
        assert_eq!(exec["inputSchema"]["required"], json!(["session_id", "command"]));
        let ping = request(&mut server, json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}));
        assert_eq!(ping["result"], json!({}));
    }

    #[test]
    fn handles_bad_requests_and_ignores_notifications() {
        let (_dir, mut server) = server();
        assert!(server.handle_line("not json").unwrap().contains("-32700"));
        assert!(server
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"nope"}"#)
            .unwrap()
            .contains("-32601"));
        assert!(server
            .handle_line(r#"{"jsonrpc":"2.0","id":1}"#)
            .unwrap()
            .contains("-32600"));
        assert!(server
            .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .is_none());
        assert!(server
            .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{}}"#)
            .is_none());
        assert!(server.handle_line("   ").is_none());
        let unknown = request(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": "nope", "arguments": {}}}),
        );
        assert_eq!(unknown["error"]["code"], -32602);
        let missing = request(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": {"name": "exec", "arguments": {"session_id": "x"}}}),
        );
        assert_eq!(missing["error"]["code"], -32602);
        let not_object = request(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": {"name": "exec", "arguments": []}}),
        );
        assert_eq!(not_object["error"]["code"], -32602);
        let bad_session = tool_call(
            &mut server,
            "exec",
            json!({"session_id": "missing", "command": "uptime"}),
        );
        assert_eq!(bad_session["result"]["isError"], true);
    }

    #[test]
    fn default_policy_allows_only_read_only_commands() {
        assert_eq!(command_policy("uptime", false), PolicyDecision::AllowReadOnly);
        assert_eq!(command_policy("df -h", false), PolicyDecision::AllowReadOnly);
        assert_eq!(command_policy("tail -n 20 /var/log/syslog", false), PolicyDecision::AllowReadOnly);
        assert_eq!(command_policy("uptime", true), PolicyDecision::AllowReadOnly);
        for command in [
            "rm /tmp/x",
            "apt update",
            "systemctl restart nginx",
            "uptime && reboot",
            "uptime; rm /tmp/x",
            "uptime | sh",
            "sudo uptime",
            "cat /var/log/x > /tmp/copy",
        ] {
            assert_eq!(command_policy(command, false), PolicyDecision::Deny, "{command}");
            assert_eq!(command_policy(command, true), PolicyDecision::AllowWrite, "{command}");
        }
    }

    #[test]
    fn list_connections_hides_secrets_and_write_tools_are_gated() {
        let (_dir, mut server) = server();
        let profile = server
            .store
            .lock()
            .unwrap()
            .put_profile(&json!({
                "id": "prod", "name": "Prod Web", "host": "10.0.0.5", "port": 22,
                "username": "deploy", "auth": "password", "remember": true,
                "secret": "super-secret-password", "jump": []
            }))
            .unwrap();
        assert_eq!(profile.id, "prod");
        let listed = tool_call(&mut server, "list_connections", json!({}));
        assert_eq!(listed["result"]["isError"], false);
        let text = listed["result"]["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("super-secret-password"));
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["connections"][0]["id"], "prod");
        assert_eq!(parsed["connections"][0]["hasSecret"], true);
        assert_eq!(parsed["connections"][0]["host"], "10.0.0.5");
        assert!(parsed["connections"][0].get("secret").is_none());
        assert!(parsed["connections"][0].get("keyPath").is_none());

        let write = tool_call(
            &mut server,
            "sftp_write",
            json!({"session_id": "missing", "path": "/tmp/a.txt", "content": "hi"}),
        );
        assert_eq!(write["result"]["isError"], true);
        assert!(write["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("写入权限"));
        let forward = tool_call(
            &mut server,
            "forward_start",
            json!({"session_id": "missing", "kind": "dynamic", "local_port": 1080}),
        );
        assert_eq!(forward["result"]["isError"], true);
        assert!(forward["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("写入权限"));
        let missing_content = request(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "sftp_write", "arguments": {"session_id": "x", "path": "/tmp/a"}}}),
        );
        // 未开启写入时先被权限拒绝；开启后缺 content 才属于参数错误。
        assert_eq!(missing_content["result"]["isError"], true);
    }

    #[test]
    fn headless_interaction_never_trusts_or_answers_prompts() {
        let interaction = HeadlessInteraction;
        let cancelled = AtomicBool::new(false);
        assert!(!interaction
            .confirm_host("host:22", "SHA256:abc", &cancelled)
            .unwrap());
        assert!(interaction
            .keyboard(
                "id",
                "OTP",
                "",
                vec![Prompt {
                    prompt: "code".into(),
                    echo: false
                }],
                &cancelled
            )
            .unwrap()
            .is_none());
    }

    #[test]
    fn connection_hints_explain_untrusted_hosts_and_otp() {
        assert!(connection_hint("未信任服务器身份").contains("桌面端"));
        assert!(connection_hint("交互式认证失败").contains("OTP"));
        assert_eq!(connection_hint("其他错误"), "");
        assert_eq!(tail("你好世界", 9), "好世界");
        let mut buffer = String::new();
        push_bounded(&mut buffer, &"x".repeat(200_000));
        assert!(buffer.len() <= TERMINAL_BUFFER_LIMIT * 2 + 4);
    }
}
