//! 局域网聊天室：房主在 TCP 端口上开房，访客输入地址加入。
//!
//! 消息使用「一行一个 JSON」的文本协议，只会在局域网内传输。房主可以逐个
//! 允许访客把命令写进当前的 SSH 终端；命令通过回调交给桌面层注入，核心库
//! 本身不持有 SSH 会话。
//!
//! 文件共享是点对点（P2P）的：每个成员各自监听一个临时端口，房间只同步
//! 「谁共享了什么、在哪个地址」的索引，文件内容由共享者直接发给下载者，
//! 不经过房主中转，也不在房主磁盘上留副本。

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    net::{IpAddr, Ipv4Addr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub type EventSink = Arc<dyn Fn(Value) + Send + Sync>;
type CommandHandler = Arc<dyn Fn(&str) -> Result<()> + Send + Sync>;

/// 默认端口，界面上作为占位提示。
pub const DEFAULT_PORT: u16 = 45873;
const MAX_LINE: usize = 64 * 1024;
const MAX_TEXT: usize = 4000;
const MAX_NAME: usize = 24;
const MAX_MEMBERS: usize = 32;
const MAX_COMMAND: usize = 2000;
const MAX_OUTPUT: usize = 8000;
const READ_TIMEOUT: Duration = Duration::from_secs(75);
/// 点对点传输时的读写缓冲，也是进度刷新的大致间隔。
const CHUNK: usize = 32 * 1024;
const MAX_FILE: u64 = 200 * 1024 * 1024;
const MAX_FILES: usize = 50;
const MAX_FILE_NAME: usize = 120;
const FILE_REQUEST_LIMIT: u64 = 4096;
const FILE_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn clean_name(raw: &str) -> String {
    let name: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME)
        .collect();
    let name = name.trim();
    if name.is_empty() {
        "访客".to_string()
    } else {
        name.to_string()
    }
}

fn clean_text(raw: &str) -> String {
    let mut text = String::with_capacity(raw.len().min(MAX_TEXT));
    let mut count = 0usize;
    for c in raw.chars() {
        if count >= MAX_TEXT {
            break;
        }
        match c {
            '\r' => {}
            '\n' | '\t' => {
                text.push(c);
                count += 1;
            }
            c if c.is_control() => {}
            c => {
                text.push(c);
                count += 1;
            }
        }
    }
    text.trim_end().to_string()
}

fn clean_command(raw: &str) -> Result<String> {
    let trimmed = raw.trim_matches(|c| c == '\r' || c == '\n' || c == ' ' || c == '\t');
    if trimmed.is_empty() {
        bail!("命令不能为空");
    }
    if trimmed.chars().any(|c| c == '\r' || c == '\n') {
        bail!("一次只能发送一行命令");
    }
    let command: String = trimmed.chars().filter(|c| !c.is_control()).collect();
    if command.chars().count() > MAX_COMMAND {
        bail!("命令过长，最多 {MAX_COMMAND} 个字符");
    }
    Ok(command)
}

fn clean_output(raw: &str) -> String {
    let mut text = String::with_capacity(raw.len().min(MAX_OUTPUT));
    for c in raw.chars() {
        if text.len() >= MAX_OUTPUT {
            break;
        }
        match c {
            '\r' => {}
            '\n' | '\t' => text.push(c),
            c if c.is_control() => {}
            c => text.push(c),
        }
    }
    text
}

/// 接受 `1.2.3.4`、`1.2.3.4:45873`、主机名或 `[::1]` 形式的地址。
fn parse_target(address: &str, port: u16) -> Result<(String, u16)> {
    let address = address.trim();
    if address.is_empty() {
        bail!("请输入房主的 IP 地址");
    }
    if address.len() > 255 {
        bail!("地址过长");
    }
    let mut host = address.to_string();
    let mut port = port;
    let bracketed = address.starts_with('[');
    let split = if bracketed {
        address.rfind("]:").map(|index| {
            (
                address[1..index].to_string(),
                address[index + 2..].to_string(),
            )
        })
    } else if address.matches(':').count() == 1 {
        address
            .rsplit_once(':')
            .map(|(host, port)| (host.to_string(), port.to_string()))
    } else {
        None
    };
    if let Some((value, tail)) = split {
        if !tail.is_empty() {
            let parsed: u16 = tail.parse().with_context(|| "端口格式不正确")?;
            port = parsed;
            host = value;
        }
    }
    let host = host.trim().to_string();
    if host.is_empty() {
        bail!("请输入房主的 IP 地址");
    }
    let allowed = host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '_'));
    if !allowed {
        bail!("地址包含不支持的字符");
    }
    if port == 0 {
        bail!("端口需要在 1-65535 之间");
    }
    Ok((host, port))
}

/// 返回本机局域网地址及是否探测成功。UDP connect 只查询路由表，不发送数据。
fn local_address() -> (String, bool) {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok();
    let detected = socket.and_then(|socket| {
        socket.connect((Ipv4Addr::new(8, 8, 8, 8), 80)).ok()?;
        Some(socket.local_addr().ok()?.ip())
    });
    match detected {
        Some(ip) if !ip.is_unspecified() && !ip.is_loopback() => (format!("{ip}"), true),
        _ => (format!("{}", IpAddr::V4(Ipv4Addr::LOCALHOST)), false),
    }
}

fn write_json(stream: &mut TcpStream, value: &Value) -> io::Result<()> {
    let mut data =
        serde_json::to_vec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if data.len() > MAX_LINE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "消息过长"));
    }
    data.push(b'\n');
    stream.write_all(&data)?;
    stream.flush()
}

fn read_message(reader: &mut BufReader<TcpStream>) -> io::Result<Option<String>> {
    let mut buffer = Vec::new();
    let read = (&mut *reader)
        .take((MAX_LINE + 1) as u64)
        .read_until(b'\n', &mut buffer)?;
    if read == 0 {
        return Ok(None);
    }
    if !buffer.ends_with(b"\n") {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "消息过长"));
    }
    buffer.pop();
    if buffer.last() == Some(&b'\r') {
        buffer.pop();
    }
    String::from_utf8(buffer)
        .map(Some)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "消息编码无效"))
}

fn clean_file_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let name: String = base
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, ':' | '"' | '<' | '>' | '|' | '?' | '*'))
        .take(MAX_FILE_NAME)
        .collect();
    let name = name.trim().trim_start_matches('.').to_string();
    if name.is_empty() {
        "共享文件".to_string()
    } else {
        name
    }
}

fn pretty_error(error: impl std::fmt::Display) -> String {
    format!("{error:#}")
}

/// 房间索引里的一条共享记录。文件内容不在房主这里，只记录共享者的地址。
#[derive(Clone)]
struct SharedFile {
    id: String,
    name: String,
    size: u64,
    from: String,
    owner: String,
    address: String,
    port: u16,
    token: String,
    ts: u64,
}

fn file_json(file: &SharedFile) -> Value {
    json!({
        "id": file.id,
        "name": file.name,
        "size": file.size,
        "from": file.from,
        "owner": file.owner,
        "address": file.address,
        "port": file.port,
        "token": file.token,
        "ts": file.ts
    })
}

/// 每个成员自己的点对点文件服务：只提供自己共享的文件，别的成员直接连过来。
struct FileServer {
    port: u16,
    token: String,
    files: Arc<Mutex<HashMap<String, PathBuf>>>,
    running: Arc<AtomicBool>,
}

impl FileServer {
    fn start() -> Result<Self> {
        let listener = TcpListener::bind(("0.0.0.0", 0)).context("无法为文件共享监听端口")?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let token = Uuid::new_v4().to_string();
        let files = Arc::new(Mutex::new(HashMap::new()));
        let running = Arc::new(AtomicBool::new(true));
        let thread_files = files.clone();
        let thread_token = token.clone();
        let thread_running = running.clone();
        thread::Builder::new()
            .name("mochi-chat-files".into())
            .spawn(move || {
                file_server_loop(listener, thread_token, thread_files, thread_running)
            })?;
        Ok(Self {
            port,
            token,
            files,
            running,
        })
    }
    fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
    }
    fn add(&self, id: &str, path: PathBuf) -> bool {
        let mut files = self.files.lock().unwrap();
        if files.len() >= MAX_FILES {
            return false;
        }
        files.insert(id.to_string(), path);
        true
    }
    fn remove(&self, id: &str) {
        self.files.lock().unwrap().remove(id);
    }
}

fn file_server_loop(
    listener: TcpListener,
    token: String,
    files: Arc<Mutex<HashMap<String, PathBuf>>>,
    running: Arc<AtomicBool>,
) {
    while running.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let token = token.clone();
                let files = files.clone();
                let _ = thread::Builder::new()
                    .name("mochi-chat-serve".into())
                    .spawn(move || serve_file(stream, &token, &files));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(120));
            }
            Err(_) => break,
        }
    }
}

fn serve_file(mut stream: TcpStream, token: &str, files: &Arc<Mutex<HashMap<String, PathBuf>>>) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let Ok(reader_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(reader_stream);
    let mut request = Vec::new();
    let read = (&mut reader)
        .take(FILE_REQUEST_LIMIT)
        .read_until(b'\n', &mut request)
        .unwrap_or(0);
    let deny = |stream: &mut TcpStream, text: &str| {
        let _ = write_json(stream, &json!({"ok": false, "error": text}));
        let _ = stream.shutdown(std::net::Shutdown::Both);
    };
    if read == 0 {
        return;
    }
    let Ok(message) = serde_json::from_slice::<Value>(&request) else {
        deny(&mut stream, "请求格式不正确");
        return;
    };
    if message["token"].as_str() != Some(token) {
        deny(&mut stream, "共享口令不正确");
        return;
    }
    let id = message["id"].as_str().unwrap_or_default();
    let path = files.lock().unwrap().get(id).cloned();
    let Some(path) = path else {
        deny(&mut stream, "文件已取消共享");
        return;
    };
    let Ok(metadata) = fs::metadata(&path) else {
        deny(&mut stream, "无法读取共享文件");
        return;
    };
    let Ok(mut source) = File::open(&path) else {
        deny(&mut stream, "无法读取共享文件");
        return;
    };
    if write_json(
        &mut stream,
        &json!({"ok": true, "size": metadata.len(), "name": path.file_name().and_then(|name| name.to_str()).unwrap_or("共享文件")}),
    )
    .is_err()
    {
        return;
    }
    let mut buffer = vec![0u8; CHUNK];
    loop {
        match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                if stream.write_all(&buffer[..read]).is_err() {
                    return;
                }
            }
            Err(_) => break,
        }
    }
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

/// 直连共享者下载：请求行 + 原始字节流，全程不经过房主。
fn fetch_file(file: &SharedFile, target: &Path, sink: &EventSink) -> Result<()> {
    let address: std::net::SocketAddr = format!("{}:{}", file.address, file.port)
        .to_socket_addrs()
        .context("无法解析共享者地址")?
        .next()
        .context("无法解析共享者地址")?;
    let mut stream = TcpStream::connect_timeout(&address, FILE_CONNECT_TIMEOUT)
        .with_context(|| format!("无法连接到 {} 的文件共享端口", file.from))?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    write_json(&mut stream, &json!({"token": file.token, "id": file.id}))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut ahead = Vec::new();
    let read = (&mut reader)
        .take(FILE_REQUEST_LIMIT)
        .read_until(b'\n', &mut ahead)
        .context("共享者没有响应")?;
    if read == 0 {
        bail!("共享者没有响应");
    }
    let reply: Value = serde_json::from_slice(&ahead).context("共享者返回了无效响应")?;
    if reply["ok"] != true {
        bail!(
            "{}",
            reply["error"].as_str().unwrap_or("共享者拒绝了这次下载")
        );
    }
    let size = reply["size"].as_u64().unwrap_or(file.size);
    if let Some(parent) = target.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let part = part_path(target);
    let mut output = File::create(&part).context("无法创建下载文件")?;
    let mut buffer = vec![0u8; CHUNK];
    let mut received = 0u64;
    let mut reported = 0u64;
    while received < size {
        let want = ((size - received) as usize).min(buffer.len());
        let read = reader.read(&mut buffer[..want]).context("下载中断")?;
        if read == 0 {
            drop(output);
            let _ = fs::remove_file(&part);
            bail!("共享者提前断开了连接");
        }
        output.write_all(&buffer[..read])?;
        received += read as u64;
        if received - reported >= 1024 * 1024 || received == size {
            reported = received;
            send(
                sink,
                json!({"type": "transfer", "direction": "download", "id": file.id, "name": file.name, "transferred": received, "total": size, "done": false}),
            );
        }
    }
    output.flush()?;
    drop(output);
    fs::rename(&part, target).context("保存文件失败")?;
    send(
        sink,
        json!({"type": "transfer", "direction": "download", "id": file.id, "name": file.name, "transferred": size, "total": size, "done": true}),
    );
    Ok(())
}

fn timed_out(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn send(sink: &EventSink, value: Value) {
    sink(value);
}

struct Peer {
    id: String,
    name: String,
    allowed: AtomicBool,
    stream: Mutex<TcpStream>,
    address: String,
    joined: u64,
}

struct Host {
    name: String,
    ip: String,
    address: String,
    port: u16,
    running: Arc<AtomicBool>,
    peers: Mutex<Vec<Arc<Peer>>>,
    share: AtomicBool,
    sink: EventSink,
    handler: Arc<Mutex<Option<CommandHandler>>>,
    files: Mutex<Vec<SharedFile>>,
    server: Mutex<Option<Arc<FileServer>>>,
    allow_share: AtomicBool,
}

impl Host {
    fn members(&self) -> Vec<Value> {
        let mut members = vec![json!({
            "id": "host",
            "name": self.name,
            "host": true,
            "self": true,
            "allowed": true,
            "joined": now()
        })];
        for peer in self.peers.lock().unwrap().iter() {
            members.push(json!({
                "id": peer.id,
                "name": peer.name,
                "host": false,
                "self": false,
                "allowed": peer.allowed.load(Ordering::Relaxed),
                "joined": peer.joined
            }));
        }
        members
    }
    fn status(&self) -> Value {
        json!({
            "type": "status",
            "role": "host",
            "room": self.name,
            "name": self.name,
            "address": self.address,
            "port": self.port,
            "sharing": self.share.load(Ordering::Relaxed),
            "allowed": true,
            "allowUpload": self.allow_share.load(Ordering::Relaxed),
            "files": self.files_json(),
            "members": self.members()
        })
    }
    fn files_json(&self) -> Vec<Value> {
        self.files.lock().unwrap().iter().map(file_json).collect()
    }
    fn files_payload(&self) -> Value {
        json!({
            "t": "files",
            "files": self.files_json(),
            "allowUpload": self.allow_share.load(Ordering::Relaxed)
        })
    }
    fn emit_files(&self) {
        let payload = self.files_payload();
        self.broadcast(&payload);
        send(
            &self.sink,
            json!({
                "type": "files",
                "files": self.files_json(),
                "allowUpload": self.allow_share.load(Ordering::Relaxed)
            }),
        );
    }
    fn ensure_server(&self) -> Result<Arc<FileServer>> {
        let mut server = self.server.lock().unwrap();
        if let Some(server) = server.as_ref() {
            return Ok(server.clone());
        }
        let started = Arc::new(FileServer::start()?);
        *server = Some(started.clone());
        Ok(started)
    }
    fn drop_owner_files(&self, owner: &str) {
        let removed = {
            let mut files = self.files.lock().unwrap();
            let mut removed = Vec::new();
            files.retain(|file| {
                if file.owner == owner {
                    removed.push(file.clone());
                    false
                } else {
                    true
                }
            });
            removed
        };
        if !removed.is_empty() {
            self.emit_files();
        }
        for file in removed {
            self.system(format!("{} 不再共享 {}", file.from, file.name));
        }
    }
    fn broadcast(&self, value: &Value) {
        let peers: Vec<Arc<Peer>> = self.peers.lock().unwrap().clone();
        let mut closed = Vec::new();
        for peer in peers {
            let result = peer
                .stream
                .lock()
                .map_err(|_| io::Error::other("连接不可用"))
                .and_then(|mut stream| write_json(&mut stream, value));
            if result.is_err() {
                closed.push(peer.id.clone());
            }
        }
        if !closed.is_empty() {
            self.remove(&closed, false);
        }
    }
    fn emit_members(&self) {
        let members = self.members();
        self.broadcast(&json!({"t": "members", "members": members}));
        send(
            &self.sink,
            json!({"type": "members", "members": members, "role": "host"}),
        );
    }
    fn system(&self, text: impl Into<String>) {
        let text = text.into();
        let payload = json!({"t": "system", "text": text, "ts": now()});
        self.broadcast(&payload);
        send(
            &self.sink,
            json!({"type": "system", "text": text, "ts": now()}),
        );
    }
    fn system_to_peers(&self, text: impl Into<String>) {
        let text = text.into();
        self.broadcast(&json!({"t": "system", "text": text, "ts": now()}));
    }
    fn remove(&self, ids: &[String], announce: bool) {
        for id in ids {
            self.drop_owner_files(id);
        }
        let mut names = Vec::new();
        {
            let mut peers = self.peers.lock().unwrap();
            peers.retain(|peer| {
                if ids.iter().any(|id| id == &peer.id) {
                    names.push(peer.name.clone());
                    if let Ok(stream) = peer.stream.lock() {
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                    }
                    false
                } else {
                    true
                }
            });
        }
        if names.is_empty() {
            return;
        }
        self.emit_members();
        if announce {
            for name in names {
                self.system(format!("{name} 离开了房间"));
            }
        }
    }
    fn shared(&self, value: &Value) {
        if self.share.load(Ordering::Relaxed) {
            self.broadcast(value);
        }
    }
    fn shutdown(&self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(server) = self.server.lock().unwrap().as_ref() {
            server.stop();
        }
        let peers: Vec<Arc<Peer>> = {
            let mut peers = self.peers.lock().unwrap();
            std::mem::take(&mut *peers)
        };
        for peer in peers {
            if let Ok(mut stream) = peer.stream.lock() {
                let _ = write_json(
                    &mut stream,
                    &json!({"t": "closed", "reason": "房主关闭了房间"}),
                );
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        }
    }
}

fn human_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn reply(peer: &Peer, value: &Value) -> io::Result<()> {
    let mut stream = peer
        .stream
        .lock()
        .map_err(|_| io::Error::other("连接不可用"))?;
    write_json(&mut stream, value)
}

fn share_reject(peer: &Peer, id: &str, text: &str) {
    let _ = reply(peer, &json!({"t": "share-reject", "id": id, "text": text}));
}

/// 房主只做索引：登记共享者的地址与口令，文件内容不经过房主。
fn relay_share(host: &Arc<Host>, peer: &Arc<Peer>, message: &Value) {
    let file = &message["file"];
    let id = file["id"].as_str().unwrap_or_default().to_string();
    if id.is_empty() || id.len() > 64 || !id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        share_reject(peer, &id, "文件标识不正确");
        return;
    }
    if !host.allow_share.load(Ordering::Relaxed) {
        share_reject(peer, &id, "房主关闭了成员共享");
        return;
    }
    let name = clean_file_name(file["name"].as_str().unwrap_or_default());
    let size = file["size"].as_u64().unwrap_or(0);
    if size == 0 {
        share_reject(peer, &id, "不能共享空文件");
        return;
    }
    if size > MAX_FILE {
        share_reject(peer, &id, "单个文件不能超过 200 MB");
        return;
    }
    let port = file["port"].as_u64().unwrap_or(0);
    if port == 0 || port > u16::MAX as u64 {
        share_reject(peer, &id, "文件端口不正确");
        return;
    }
    let token = file["token"].as_str().unwrap_or_default();
    if token.len() < 8 || token.len() > 64 {
        share_reject(peer, &id, "文件口令不正确");
        return;
    }
    {
        let files = host.files.lock().unwrap();
        if files.iter().any(|file| file.id == id) {
            drop(files);
            share_reject(peer, &id, "文件标识重复");
            return;
        }
        if files.iter().filter(|file| file.owner == peer.id).count() >= MAX_FILES {
            drop(files);
            share_reject(peer, &id, "每人最多共享 50 个文件");
            return;
        }
    }
    host.files.lock().unwrap().push(SharedFile {
        id,
        name: name.clone(),
        size,
        from: peer.name.clone(),
        owner: peer.id.clone(),
        address: peer.address.clone(),
        port: port as u16,
        token: token.to_string(),
        ts: now(),
    });
    host.emit_files();
    host.system(format!(
        "{} 共享了 {}（{} · P2P 直连）",
        peer.name,
        name,
        human_size(size)
    ));
}

fn relay_unshare(host: &Arc<Host>, peer: &Arc<Peer>, message: &Value) {
    let id = message["id"].as_str().unwrap_or_default();
    let removed = {
        let mut files = host.files.lock().unwrap();
        files
            .iter()
            .position(|file| file.id == id && file.owner == peer.id)
            .map(|index| files.remove(index))
    };
    if let Some(file) = removed {
        host.emit_files();
        host.system(format!("{} 取消共享 {}", file.from, file.name));
    }
}

fn accept_loop(host: Arc<Host>, listener: TcpListener) {
    while host.running.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                if host.peers.lock().unwrap().len() >= MAX_MEMBERS {
                    let mut stream = stream;
                    let _ = write_json(
                        &mut stream,
                        &json!({"t": "closed", "reason": "房间人数已满"}),
                    );
                    continue;
                }
                let host = host.clone();
                let _ = thread::Builder::new()
                    .name("mochi-chat-peer".into())
                    .spawn(move || peer_session(host, stream));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(120));
            }
            Err(_) => break,
        }
    }
}

fn peer_session(host: Arc<Host>, mut stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let Ok(reader) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(reader);
    let join = match read_message(&mut reader) {
        Ok(Some(line)) => line,
        _ => return,
    };
    let Ok(value) = serde_json::from_str::<Value>(&join) else {
        return;
    };
    if value["t"] != "join" {
        let _ = write_json(
            &mut stream,
            &json!({"t": "closed", "reason": "握手格式不正确"}),
        );
        return;
    }
    let name = clean_name(value["name"].as_str().unwrap_or_default());
    let peer_address = stream
        .peer_addr()
        .map(|address| address.ip().to_string())
        .unwrap_or_default();
    let id = Uuid::new_v4().to_string();
    let peer = Arc::new(Peer {
        id: id.clone(),
        name: name.clone(),
        allowed: AtomicBool::new(false),
        stream: Mutex::new(stream),
        address: peer_address,
        joined: now(),
    });
    {
        let mut peers = host.peers.lock().unwrap();
        if peers.len() >= MAX_MEMBERS {
            drop(peers);
            return;
        }
        peers.push(peer.clone());
    }
    {
        let welcome = json!({
            "t": "welcome",
            "id": id,
            "room": host.name,
            "name": name,
            "address": host.address,
            "files": host.files_json(),
            "allowUpload": host.allow_share.load(Ordering::Relaxed)
        });
        if let Ok(mut stream) = peer.stream.lock() {
            if write_json(&mut stream, &welcome).is_err() {
                host.remove(&[id.clone()], false);
                return;
            }
        }
    }
    host.emit_members();
    host.emit_files();
    host.system(format!("{name} 加入了房间"));

    loop {
        if !host.running.load(Ordering::Relaxed) {
            break;
        }
        let line = match read_message(&mut reader) {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(error) if timed_out(&error) => continue,
            Err(_) => break,
        };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match message["t"].as_str().unwrap_or_default() {
            "say" => {
                let text = clean_text(message["text"].as_str().unwrap_or_default());
                if text.is_empty() {
                    continue;
                }
                let payload =
                    json!({"t": "say", "id": id, "name": name, "text": text, "ts": now()});
                host.broadcast(&payload);
                send(
                    &host.sink,
                    json!({"type": "say", "id": id, "name": name, "text": text, "self": false, "ts": now()}),
                );
            }
            "cmd" => {
                if !peer.allowed.load(Ordering::Relaxed) {
                    if let Ok(mut stream) = peer.stream.lock() {
                        let _ = write_json(
                            &mut stream,
                            &json!({"t": "denied", "text": "房主还没有允许你输入命令"}),
                        );
                    }
                    continue;
                }
                let command = match clean_command(message["text"].as_str().unwrap_or_default()) {
                    Ok(command) => command,
                    Err(error) => {
                        if let Ok(mut stream) = peer.stream.lock() {
                            let _ = write_json(
                                &mut stream,
                                &json!({"t": "denied", "text": error.to_string()}),
                            );
                        }
                        continue;
                    }
                };
                send(
                    &host.sink,
                    json!({"type": "command", "id": id, "name": name, "text": command, "ts": now()}),
                );
                host.system_to_peers(format!("{name} 发送命令：{command}"));
                let handler = host.handler.lock().unwrap().clone();
                let result = match handler {
                    Some(handler) => handler(&command),
                    None => Err(anyhow::anyhow!("没有可用的终端")),
                };
                if let Err(error) = result {
                    host.system(format!("命令没有写入终端：{error}"));
                }
            }
            "leave" => break,
            "share" => relay_share(&host, &peer, &message),
            "unshare" => relay_unshare(&host, &peer, &message),
            "ping" => {}
            _ => {}
        }
    }
    host.remove(&[id], true);
}

struct Guest {
    id: Mutex<String>,
    room: Mutex<String>,
    name: String,
    address: String,
    stream: Arc<Mutex<TcpStream>>,
    running: Arc<AtomicBool>,
    leaving: AtomicBool,
    allowed: AtomicBool,
    members: Mutex<Vec<Value>>,
    files: Mutex<Vec<Value>>,
    local: Mutex<HashMap<String, PathBuf>>,
    server: Mutex<Option<Arc<FileServer>>>,
    allow_share: AtomicBool,
    sink: EventSink,
}

impl Guest {
    fn status(&self) -> Value {
        json!({
            "type": "status",
            "role": "guest",
            "id": self.id.lock().unwrap().clone(),
            "room": self.room.lock().unwrap().clone(),
            "name": self.name,
            "address": self.address,
            "allowed": self.allowed.load(Ordering::Relaxed),
            "allowUpload": self.allow_share.load(Ordering::Relaxed),
            "sharing": false,
            "files": self.files.lock().unwrap().clone(),
            "members": self.members.lock().unwrap().clone()
        })
    }
    fn ensure_server(&self) -> Result<Arc<FileServer>> {
        let mut server = self.server.lock().unwrap();
        if let Some(server) = server.as_ref() {
            return Ok(server.clone());
        }
        let started = Arc::new(FileServer::start()?);
        *server = Some(started.clone());
        Ok(started)
    }
    fn shutdown(&self) {
        self.leaving.store(true, Ordering::Relaxed);
        self.running.store(false, Ordering::Relaxed);
        if let Some(server) = self.server.lock().unwrap().as_ref() {
            server.stop();
        }
        if let Ok(mut stream) = self.stream.lock() {
            let _ = write_json(&mut stream, &json!({"t": "leave"}));
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
    fn write(&self, value: &Value) -> Result<()> {
        let mut stream = self
            .stream
            .lock()
            .map_err(|_| anyhow::anyhow!("连接不可用"))?;
        write_json(&mut stream, value).context("无法发送消息")
    }
}

fn part_path(target: &Path) -> PathBuf {
    let mut part = target.to_path_buf().into_os_string();
    part.push(".part");
    PathBuf::from(part)
}

fn shared_from_value(value: &Value) -> Option<SharedFile> {
    Some(SharedFile {
        id: value["id"].as_str()?.to_string(),
        name: clean_file_name(value["name"].as_str().unwrap_or_default()),
        size: value["size"].as_u64()?,
        from: value["from"].as_str().unwrap_or_default().to_string(),
        owner: value["owner"].as_str().unwrap_or_default().to_string(),
        address: value["address"].as_str().unwrap_or_default().to_string(),
        port: value["port"].as_u64()? as u16,
        token: value["token"].as_str().unwrap_or_default().to_string(),
        ts: value["ts"].as_u64().unwrap_or(0),
    })
}

fn guest_share(guest: &Arc<Guest>, path: PathBuf) -> Result<Value> {
    if !guest.allow_share.load(Ordering::Relaxed) {
        bail!("房主关闭了成员共享");
    }
    if !path.is_file() {
        bail!("请选择一个文件");
    }
    let name = clean_file_name(
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default(),
    );
    let size = fs::metadata(&path)
        .map(|metadata| metadata.len())
        .context("无法读取文件")?;
    if size == 0 {
        bail!("不能共享空文件");
    }
    if size > MAX_FILE {
        bail!("单个文件不能超过 200 MB");
    }
    let server = guest.ensure_server()?;
    if guest.local.lock().unwrap().len() >= MAX_FILES {
        bail!("每人最多共享 50 个文件");
    }
    let id = Uuid::new_v4().to_string();
    if !server.add(&id, path.clone()) {
        bail!("共享的文件太多了");
    }
    guest.local.lock().unwrap().insert(id.clone(), path);
    let payload = json!({
        "id": id,
        "name": name,
        "size": size,
        "port": server.port,
        "token": server.token
    });
    if let Err(error) = guest.write(&json!({"t": "share", "file": payload})) {
        guest.local.lock().unwrap().remove(&id);
        server.remove(&id);
        return Err(error);
    }
    Ok(payload)
}

fn guest_unshare(guest: &Arc<Guest>, id: &str) -> Result<()> {
    guest.local.lock().unwrap().remove(id);
    if let Some(server) = guest.server.lock().unwrap().as_ref() {
        server.remove(id);
    }
    guest.write(&json!({"t": "unshare", "id": id}))?;
    Ok(())
}

fn guest_reader(guest: Arc<Guest>, stream: TcpStream, welcome: crossbeam_channel::Sender<Value>) {
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let mut reader = BufReader::new(stream);
    let mut welcomed = false;
    let mut remote_closed = false;
    while guest.running.load(Ordering::Relaxed) {
        let line = match read_message(&mut reader) {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(error) if timed_out(&error) => continue,
            Err(_) => break,
        };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match message["t"].as_str().unwrap_or_default() {
            "welcome" => {
                *guest.id.lock().unwrap() = message["id"].as_str().unwrap_or_default().to_string();
                *guest.room.lock().unwrap() =
                    message["room"].as_str().unwrap_or_default().to_string();
                if let Some(files) = message["files"].as_array() {
                    *guest.files.lock().unwrap() = files.clone();
                }
                if let Some(allow) = message["allowUpload"].as_bool() {
                    guest.allow_share.store(allow, Ordering::Relaxed);
                }
                if !welcomed {
                    welcomed = true;
                    let _ = welcome.try_send(guest.status());
                }
                send(&guest.sink, guest.status());
            }
            "files" => {
                let files = message["files"].as_array().cloned().unwrap_or_default();
                let allow = message["allowUpload"].as_bool().unwrap_or(true);
                *guest.files.lock().unwrap() = files.clone();
                guest.allow_share.store(allow, Ordering::Relaxed);
                send(
                    &guest.sink,
                    json!({"type": "files", "files": files, "allowUpload": allow}),
                );
            }
            "share-reject" => {
                let id = message["id"].as_str().unwrap_or_default();
                guest.local.lock().unwrap().remove(id);
                if let Some(server) = guest.server.lock().unwrap().as_ref() {
                    server.remove(id);
                }
                send(
                    &guest.sink,
                    json!({"type": "system", "text": message["text"], "warn": true, "ts": now()}),
                );
            }
            "unshare" => {
                // 房主把这条共享从索引里移除了：停止提供文件并释放本地名额。
                let id = message["id"].as_str().unwrap_or_default();
                guest.local.lock().unwrap().remove(id);
                if let Some(server) = guest.server.lock().unwrap().as_ref() {
                    server.remove(id);
                }
                guest
                    .files
                    .lock()
                    .unwrap()
                    .retain(|file| file["id"].as_str() != Some(id));
            }
            "members" => {
                let members = message["members"].as_array().cloned().unwrap_or_default();
                let id = guest.id.lock().unwrap().clone();
                let previous = guest.allowed.load(Ordering::Relaxed);
                let allowed = members
                    .iter()
                    .find(|member| member["id"].as_str() == Some(id.as_str()))
                    .and_then(|member| member["allowed"].as_bool())
                    .unwrap_or(false);
                guest.allowed.store(allowed, Ordering::Relaxed);
                *guest.members.lock().unwrap() = members.clone();
                send(
                    &guest.sink,
                    json!({"type": "members", "role": "guest", "members": members, "allowed": allowed}),
                );
                if allowed != previous {
                    send(
                        &guest.sink,
                        json!({"type": "permission", "allowed": allowed}),
                    );
                }
            }
            "say" => {
                let id = guest.id.lock().unwrap().clone();
                let sender = message["id"].as_str().unwrap_or_default().to_string();
                send(
                    &guest.sink,
                    json!({
                        "type": "say",
                        "id": sender,
                        "name": message["name"],
                        "text": message["text"],
                        "self": sender == id,
                        "ts": message["ts"]
                    }),
                );
            }
            "system" => send(
                &guest.sink,
                json!({"type": "system", "text": message["text"], "ts": message["ts"]}),
            ),
            "output" => send(
                &guest.sink,
                json!({"type": "output", "text": message["text"], "ts": message["ts"]}),
            ),
            "denied" => send(
                &guest.sink,
                json!({"type": "denied", "text": message["text"]}),
            ),
            "closed" => {
                send(
                    &guest.sink,
                    json!({"type": "closed", "reason": message["reason"]}),
                );
                remote_closed = true;
                break;
            }
            _ => {}
        }
    }
    guest.running.store(false, Ordering::Relaxed);
    if !welcomed {
        let _ = welcome.try_send(Value::Null);
    }
    if !guest.leaving.load(Ordering::Relaxed) {
        if !remote_closed {
            send(
                &guest.sink,
                json!({"type": "closed", "reason": "与房主的连接已断开"}),
            );
        }
        send(
            &guest.sink,
            json!({"type": "status", "role": "idle", "members": []}),
        );
    }
}

fn guest_ping(guest: Arc<Guest>) {
    while guest.running.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_secs(15));
        if !guest.running.load(Ordering::Relaxed) {
            break;
        }
        if guest.write(&json!({"t": "ping"})).is_err() {
            break;
        }
    }
}

enum Mode {
    Idle,
    Host(Arc<Host>),
    Guest(Arc<Guest>),
}

pub struct ChatService {
    sink: EventSink,
    handler: Arc<Mutex<Option<CommandHandler>>>,
    mode: Mutex<Mode>,
}

impl ChatService {
    pub fn new(sink: EventSink) -> Self {
        Self {
            sink,
            handler: Arc::new(Mutex::new(None)),
            mode: Mutex::new(Mode::Idle),
        }
    }

    pub fn set_command_handler(&self, handler: CommandHandler) {
        *self.handler.lock().unwrap() = Some(handler);
    }

    pub fn host(&self, port: u16, name: &str) -> Result<Value> {
        self.leave();
        let name = clean_name(name);
        let (local_ip, detected) = local_address();
        let listener = TcpListener::bind(("0.0.0.0", port))
            .with_context(|| format!("无法监听端口 {port}，可能已被占用"))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let address = format!("{local_ip}:{port}");
        let host = Arc::new(Host {
            name: name.clone(),
            ip: local_ip.clone(),
            address: address.clone(),
            port,
            running: Arc::new(AtomicBool::new(true)),
            peers: Mutex::new(Vec::new()),
            // 默认共享终端输出：加入房间的人要把左侧会话框映射到房主控制台。
            share: AtomicBool::new(true),
            sink: self.sink.clone(),
            handler: self.handler.clone(),
            files: Mutex::new(Vec::new()),
            server: Mutex::new(None),
            allow_share: AtomicBool::new(true),
        });
        *self.mode.lock().unwrap() = Mode::Host(host.clone());
        let thread_host = host.clone();
        thread::Builder::new()
            .name("mochi-chat-host".into())
            .spawn(move || accept_loop(thread_host, listener))?;
        send(&self.sink, host.status());
        host.system(if detected {
            format!("房间已开启，把地址发给朋友：{address}")
        } else {
            format!("房间已开启（本机地址 {address}），但未检测到局域网 IP，请让访客用本机局域网地址加入")
        });
        host.emit_members();
        host.emit_files();
        Ok(host.status())
    }

    pub fn join(&self, address: &str, port: u16, name: &str) -> Result<Value> {
        self.leave();
        let (host_name, port) = parse_target(address, port)?;
        let target = (host_name.as_str(), port)
            .to_socket_addrs()
            .with_context(|| format!("无法解析地址 {host_name}"))?
            .next()
            .with_context(|| format!("无法解析地址 {host_name}"))?;
        let stream = TcpStream::connect_timeout(&target, Duration::from_secs(6))
            .with_context(|| format!("无法连接到 {host_name}:{port}"))?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(READ_TIMEOUT))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        let reader = stream.try_clone()?;
        let name = clean_name(name);
        let guest = Arc::new(Guest {
            id: Mutex::new(String::new()),
            room: Mutex::new(String::new()),
            name: name.clone(),
            address: format!("{host_name}:{port}"),
            stream: Arc::new(Mutex::new(stream)),
            running: Arc::new(AtomicBool::new(true)),
            leaving: AtomicBool::new(false),
            allowed: AtomicBool::new(false),
            members: Mutex::new(Vec::new()),
            files: Mutex::new(Vec::new()),
            local: Mutex::new(HashMap::new()),
            server: Mutex::new(None),
            allow_share: AtomicBool::new(true),
            sink: self.sink.clone(),
        });
        guest.write(&json!({"t": "join", "name": name}))?;
        let (welcome_tx, welcome_rx) = crossbeam_channel::bounded(1);
        let reader_guest = guest.clone();
        thread::Builder::new()
            .name("mochi-chat-guest".into())
            .spawn(move || guest_reader(reader_guest, reader, welcome_tx))?;
        let ping_guest = guest.clone();
        thread::Builder::new()
            .name("mochi-chat-ping".into())
            .spawn(move || guest_ping(ping_guest))?;
        *self.mode.lock().unwrap() = Mode::Guest(guest.clone());
        match welcome_rx.recv_timeout(Duration::from_secs(6)) {
            Ok(status) if status.is_object() => Ok(status),
            Ok(_) => {
                guest.shutdown();
                *self.mode.lock().unwrap() = Mode::Idle;
                bail!("房主没有响应，请确认地址与端口");
            }
            Err(_) => {
                guest.shutdown();
                *self.mode.lock().unwrap() = Mode::Idle;
                bail!("连接超时，请确认房主已开启房间");
            }
        }
    }

    pub fn leave(&self) {
        let mode = {
            let mut mode = self.mode.lock().unwrap();
            std::mem::replace(&mut *mode, Mode::Idle)
        };
        match mode {
            Mode::Host(host) => host.shutdown(),
            Mode::Guest(guest) => guest.shutdown(),
            Mode::Idle => return,
        }
        send(
            &self.sink,
            json!({"type": "status", "role": "idle", "members": []}),
        );
    }

    pub fn status(&self) -> Value {
        match &*self.mode.lock().unwrap() {
            Mode::Host(host) => host.status(),
            Mode::Guest(guest) => guest.status(),
            Mode::Idle => json!({"role": "idle", "members": [], "files": [], "allowUpload": true}),
        }
    }

    pub fn say(&self, text: &str) -> Result<()> {
        let text = clean_text(text);
        if text.is_empty() {
            return Ok(());
        }
        let mode = self.mode.lock().unwrap();
        match &*mode {
            Mode::Host(host) => {
                let payload =
                    json!({"t": "say", "id": "host", "name": host.name, "text": text, "ts": now()});
                host.broadcast(&payload);
                send(
                    &self.sink,
                    json!({"type": "say", "id": "host", "name": host.name, "text": text, "self": true, "ts": now()}),
                );
                Ok(())
            }
            Mode::Guest(guest) => guest.write(&json!({"t": "say", "text": text})),
            Mode::Idle => bail!("还没有加入聊天室"),
        }
    }

    pub fn command(&self, text: &str) -> Result<()> {
        let command = clean_command(text)?;
        let mode = self.mode.lock().unwrap();
        match &*mode {
            Mode::Guest(guest) => {
                // 权限由房主判定：即使本地状态已过期，未授权命令也会被服务器拒绝。
                guest.write(&json!({"t": "cmd", "text": command}))?;
                send(
                    &self.sink,
                    json!({"type": "command", "text": command, "self": true, "ts": now()}),
                );
                Ok(())
            }
            Mode::Host(_) => bail!("房主直接在自己的终端输入即可"),
            Mode::Idle => bail!("还没有加入聊天室"),
        }
    }

    pub fn set_permission(&self, id: &str, allowed: bool) -> Result<()> {
        let mode = self.mode.lock().unwrap();
        let Mode::Host(host) = &*mode else {
            bail!("只有房主可以设置权限");
        };
        let peer = host
            .peers
            .lock()
            .unwrap()
            .iter()
            .find(|peer| peer.id == id)
            .cloned();
        let Some(peer) = peer else {
            bail!("这个成员已经离开房间");
        };
        peer.allowed.store(allowed, Ordering::Relaxed);
        host.emit_members();
        host.system(if allowed {
            format!("房主允许 {} 输入命令", peer.name)
        } else {
            format!("房主收回了 {} 的输入权限", peer.name)
        });
        Ok(())
    }

    pub fn set_all(&self, allowed: bool) -> Result<()> {
        let mode = self.mode.lock().unwrap();
        let Mode::Host(host) = &*mode else {
            bail!("只有房主可以设置权限");
        };
        for peer in host.peers.lock().unwrap().iter() {
            peer.allowed.store(allowed, Ordering::Relaxed);
        }
        host.emit_members();
        host.system(if allowed {
            "房主允许所有人输入命令"
        } else {
            "房主收回了所有人的输入权限"
        });
        Ok(())
    }

    pub fn kick(&self, id: &str) -> Result<()> {
        let mode = self.mode.lock().unwrap();
        let Mode::Host(host) = &*mode else {
            bail!("只有房主可以移出成员");
        };
        let peer = host
            .peers
            .lock()
            .unwrap()
            .iter()
            .find(|peer| peer.id == id)
            .cloned();
        let Some(peer) = peer else {
            bail!("这个成员已经离开房间");
        };
        if let Ok(mut stream) = peer.stream.lock() {
            let _ = write_json(
                &mut stream,
                &json!({"t": "closed", "reason": "你被房主移出了房间"}),
            );
        }
        host.remove(&[peer.id.clone()], true);
        Ok(())
    }

    pub fn share_output(&self, enabled: bool) -> Result<()> {
        let mode = self.mode.lock().unwrap();
        let Mode::Host(host) = &*mode else {
            bail!("只有房主可以共享终端输出");
        };
        host.share.store(enabled, Ordering::Relaxed);
        host.system(if enabled {
            "房主开始共享终端输出"
        } else {
            "房主停止共享终端输出"
        });
        Ok(())
    }

    pub fn output(&self, text: &str) -> Result<()> {
        let text = clean_output(text);
        if text.is_empty() {
            return Ok(());
        }
        let mode = self.mode.lock().unwrap();
        match &*mode {
            Mode::Host(host) => {
                host.shared(&json!({"t": "output", "text": text, "ts": now()}));
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub fn share_file(&self, path: PathBuf) -> Result<Value> {
        let mode = self.mode.lock().unwrap();
        match &*mode {
            Mode::Host(host) => host_share_file(host, &path),
            Mode::Guest(guest) => guest_share(guest, path),
            Mode::Idle => bail!("还没有加入聊天室"),
        }
    }

    pub fn download(&self, id: &str, target: PathBuf) -> Result<()> {
        let mode = self.mode.lock().unwrap();
        let (file, local) = match &*mode {
            Mode::Host(host) => {
                let file = host
                    .files
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|file| file.id == id)
                    .cloned()
                    .context("共享文件不存在")?;
                let local = host
                    .server
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|server| server.files.lock().unwrap().get(id).cloned());
                (file, local)
            }
            Mode::Guest(guest) => {
                let file = guest
                    .files
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|file| file["id"].as_str() == Some(id))
                    .and_then(shared_from_value)
                    .context("共享文件不存在")?;
                let local = guest.local.lock().unwrap().get(id).cloned();
                (file, local)
            }
            Mode::Idle => bail!("还没有加入聊天室"),
        };
        let sink = self.sink.clone();
        if let Some(source) = local {
            return copy_local(&source, &target, &sink, &file.id, &file.name, file.size);
        }
        if file.address.is_empty() || file.port == 0 {
            bail!("共享者地址不可用");
        }
        thread::Builder::new()
            .name("mochi-chat-fetch".into())
            .spawn(move || {
                if let Err(error) = fetch_file(&file, &target, &sink) {
                    let text = pretty_error(&error);
                    send(
                        &sink,
                        json!({"type": "transfer", "direction": "download", "id": file.id, "name": file.name, "transferred": 0, "total": file.size, "done": true, "error": text}),
                    );
                    send(
                        &sink,
                        json!({"type": "system", "text": format!("下载失败：{error}"), "warn": true, "ts": now()}),
                    );
                }
            })?;
        Ok(())
    }

    pub fn delete_file(&self, id: &str) -> Result<()> {
        let mode = self.mode.lock().unwrap();
        let Mode::Host(host) = &*mode else {
            bail!("只有房主可以删除共享文件");
        };
        let removed = {
            let mut files = host.files.lock().unwrap();
            files
                .iter()
                .position(|file| file.id == id)
                .map(|index| files.remove(index))
        };
        let Some(file) = removed else {
            bail!("共享文件不存在");
        };
        if file.owner == "host" {
            if let Some(server) = host.server.lock().unwrap().as_ref() {
                server.remove(id);
            }
        } else {
            // 让共享者停止提供这个文件，释放本地名额与文件端口。
            let peer = host
                .peers
                .lock()
                .unwrap()
                .iter()
                .find(|peer| peer.id == file.owner)
                .cloned();
            if let Some(peer) = peer {
                let _ = reply(peer.as_ref(), &json!({"t": "unshare", "id": id}));
            }
        }
        host.emit_files();
        host.system(format!("删除了共享 {}", file.name));
        Ok(())
    }

    pub fn unshare_file(&self, id: &str) -> Result<()> {
        let mode = self.mode.lock().unwrap();
        match &*mode {
            Mode::Host(host) => {
                let owned = host
                    .files
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|file| file.id == id && file.owner == "host");
                if !owned {
                    bail!("只能取消自己共享的文件");
                }
                let removed = {
                    let mut files = host.files.lock().unwrap();
                    files
                        .iter()
                        .position(|file| file.id == id)
                        .map(|index| files.remove(index))
                };
                let Some(file) = removed else {
                    bail!("共享文件不存在");
                };
                if let Some(server) = host.server.lock().unwrap().as_ref() {
                    server.remove(id);
                }
                host.emit_files();
                host.system(format!("{} 取消共享 {}", host.name, file.name));
                Ok(())
            }
            Mode::Guest(guest) => guest_unshare(guest, id),
            Mode::Idle => bail!("还没有加入聊天室"),
        }
    }

    pub fn set_allow_upload(&self, allow: bool) -> Result<()> {
        let mode = self.mode.lock().unwrap();
        let Mode::Host(host) = &*mode else {
            bail!("只有房主可以设置文件共享权限");
        };
        host.allow_share.store(allow, Ordering::Relaxed);
        host.emit_files();
        host.system(if allow {
            "房主允许成员共享文件"
        } else {
            "房主关闭了成员共享文件"
        });
        Ok(())
    }
}

fn copy_local(
    source: &Path,
    target: &Path,
    sink: &EventSink,
    id: &str,
    name: &str,
    size: u64,
) -> Result<()> {
    if let Some(parent) = target.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let part = part_path(target);
    fs::copy(source, &part).context("复制文件失败")?;
    fs::rename(&part, target).context("保存文件失败")?;
    send(
        sink,
        json!({"type": "transfer", "direction": "download", "id": id, "name": name, "transferred": size, "total": size, "done": true}),
    );
    Ok(())
}

fn host_share_file(host: &Arc<Host>, path: &Path) -> Result<Value> {
    if !path.is_file() {
        bail!("请选择一个文件");
    }
    let name = clean_file_name(
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default(),
    );
    let size = fs::metadata(path)
        .map(|metadata| metadata.len())
        .context("无法读取文件")?;
    if size == 0 {
        bail!("不能共享空文件");
    }
    if size > MAX_FILE {
        bail!("单个文件不能超过 200 MB");
    }
    if host
        .files
        .lock()
        .unwrap()
        .iter()
        .filter(|file| file.owner == "host")
        .count()
        >= MAX_FILES
    {
        bail!("每人最多共享 50 个文件");
    }
    let server = host.ensure_server()?;
    let id = Uuid::new_v4().to_string();
    if !server.add(&id, path.to_path_buf()) {
        bail!("共享的文件太多了");
    }
    let file = SharedFile {
        id: id.clone(),
        name: name.clone(),
        size,
        from: host.name.clone(),
        owner: "host".to_string(),
        address: host.ip.clone(),
        port: server.port,
        token: server.token.clone(),
        ts: now(),
    };
    let payload = file_json(&file);
    host.files.lock().unwrap().push(file);
    host.emit_files();
    host.system(format!(
        "{} 共享了 {}（{} · P2P 直连）",
        host.name,
        name,
        human_size(size)
    ));
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn collector() -> (EventSink, Arc<Mutex<Vec<Value>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink_events = events.clone();
        (
            Arc::new(move |value| sink_events.lock().unwrap().push(value)),
            events,
        )
    }

    fn wait_for(check: impl Fn() -> bool, timeout: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if check() {
                return true;
            }
            thread::sleep(Duration::from_millis(25));
        }
        false
    }

    fn test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mochi-chat-{tag}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validates_names_text_and_commands() {
        assert_eq!(clean_name("  "), "访客");
        assert_eq!(clean_name("  小 猫  "), "小 猫");
        assert!(clean_name(&"名".repeat(40)).chars().count() <= MAX_NAME);
        assert!(clean_text(&"字".repeat(MAX_TEXT + 50)).chars().count() <= MAX_TEXT);
        assert_eq!(clean_command("  uptime  ").unwrap(), "uptime");
        assert!(clean_command("ls\nrm -rf /").is_err());
        assert!(clean_command("   ").is_err());
        assert_eq!(clean_file_name("../../etc/passwd"), "passwd");
        assert_eq!(clean_file_name("a:b?.txt"), "ab.txt");
        assert_eq!(clean_file_name("   "), "共享文件");
        assert_eq!(
            parse_target("10.0.0.2", 45873).unwrap(),
            ("10.0.0.2".to_string(), 45873)
        );
        assert_eq!(
            parse_target("10.0.0.2:9000", 45873).unwrap(),
            ("10.0.0.2".to_string(), 9000)
        );
        assert!(parse_target("http://example.com", 1).is_err());
    }

    #[test]
    fn host_and_guest_exchange_messages_and_commands() {
        let (host_sink, host_events) = collector();
        let host = ChatService::new(host_sink);
        let ran = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = ran.clone();
        host.set_command_handler(Arc::new(move |command| {
            recorded.lock().unwrap().push(command.to_string());
            Ok(())
        }));
        let status = host.host(0, "房主").unwrap();
        let port = status["port"].as_u64().unwrap() as u16;

        let (guest_sink, guest_events) = collector();
        let guest = ChatService::new(guest_sink);
        let joined = guest.join("127.0.0.1", port, "访客").unwrap();
        assert_eq!(joined["role"], "guest");
        assert!(wait_for(
            || host.status()["members"]
                .as_array()
                .map(Vec::len)
                .unwrap_or(0)
                == 2,
            Duration::from_secs(4)
        ));

        guest.say("你好呀").unwrap();
        assert!(wait_for(
            || host_events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event["type"] == "say" && event["text"] == "你好呀"),
            Duration::from_secs(4)
        ));
        assert!(wait_for(
            || guest_events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event["type"] == "say" && event["self"] == true),
            Duration::from_secs(4)
        ));

        // 没有授权时命令会被拒绝，也不会触发回调。
        guest.command("rm -rf /tmp/demo").unwrap();
        assert!(wait_for(
            || guest_events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event["type"] == "denied"),
            Duration::from_secs(4)
        ));
        assert!(ran.lock().unwrap().is_empty());

        let peer_id = host.status()["members"].as_array().unwrap()[1]["id"]
            .as_str()
            .unwrap()
            .to_string();
        host.set_permission(&peer_id, true).unwrap();
        assert!(wait_for(
            || guest.status()["allowed"] == true,
            Duration::from_secs(4)
        ));
        guest.command("uptime").unwrap();
        assert!(wait_for(
            || ran
                .lock()
                .unwrap()
                .iter()
                .any(|command| command == "uptime"),
            Duration::from_secs(4)
        ));

        guest.leave();
        host.leave();
        assert_eq!(host.status()["role"], "idle");
    }

    #[test]
    fn shares_files_directly_between_members() {
        let (host_sink, _host_events) = collector();
        let host = ChatService::new(host_sink);
        let status = host.host(0, "房主").unwrap();
        let port = status["port"].as_u64().unwrap() as u16;

        let guest_dir = test_dir("guest-files");
        let (guest_sink, _guest_events) = collector();
        let guest = ChatService::new(guest_sink);
        guest.join("127.0.0.1", port, "访客").unwrap();
        assert!(wait_for(
            || host.status()["members"]
                .as_array()
                .map(Vec::len)
                .unwrap_or(0)
                == 2,
            Duration::from_secs(4)
        ));

        // 访客只把「文件索引」交给房间，内容仍留在访客电脑上。
        let payload: Vec<u8> = (0..200_000u32).map(|index| (index % 251) as u8).collect();
        let source = guest_dir.join("guest-note.bin");
        fs::write(&source, &payload).unwrap();
        guest.share_file(source.clone()).unwrap();
        assert!(wait_for(
            || host.status()["files"].as_array().map(Vec::len).unwrap_or(0) == 1,
            Duration::from_secs(8)
        ));
        let file = host.status()["files"][0].clone();
        assert_eq!(file["name"], "guest-note.bin");
        assert_eq!(file["size"], payload.len() as u64);
        assert_eq!(file["owner"], guest.status()["id"]);
        assert_eq!(file["address"], "127.0.0.1");
        assert!(file["port"].as_u64().unwrap() > 0);
        let id = file["id"].as_str().unwrap().to_string();

        // 房主直接连访客的文件端口下载，内容逐字节一致。
        let host_copy = guest_dir.join("host-downloaded.bin");
        host.download(&id, host_copy.clone()).unwrap();
        assert!(wait_for(
            || fs::metadata(&host_copy)
                .map(|metadata| metadata.len() == payload.len() as u64)
                .unwrap_or(false),
            Duration::from_secs(10)
        ));
        assert_eq!(fs::read(&host_copy).unwrap(), payload);

        // 反方向：房主共享，访客直连房主下载。
        let host_source = guest_dir.join("host-note.txt");
        fs::write(&host_source, b"host shares this file").unwrap();
        host.share_file(host_source.clone()).unwrap();
        assert!(wait_for(
            || guest.status()["files"]
                .as_array()
                .map(Vec::len)
                .unwrap_or(0)
                == 2,
            Duration::from_secs(8)
        ));
        let host_file = guest.status()["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["name"] == "host-note.txt")
            .cloned()
            .unwrap();
        let host_file_id = host_file["id"].as_str().unwrap().to_string();
        let guest_copy = guest_dir.join("guest-downloaded.txt");
        guest.download(&host_file_id, guest_copy.clone()).unwrap();
        assert!(wait_for(
            || fs::read(&guest_copy)
                .map(|bytes| bytes == b"host shares this file")
                .unwrap_or(false),
            Duration::from_secs(8)
        ));

        // 房主删除索引后，访客的列表同步减少。
        host.delete_file(&id).unwrap();
        assert!(wait_for(
            || guest.status()["files"]
                .as_array()
                .map(Vec::len)
                .unwrap_or(0)
                == 1,
            Duration::from_secs(5)
        ));
        // 被房主移除的共享文件：共享者也停止提供并释放本地名额。
        assert!(
            wait_for(
                || {
                    let mode = guest.mode.lock().unwrap();
                    let Mode::Guest(state) = &*mode else {
                        return false;
                    };
                    !state.local.lock().unwrap().contains_key(&id)
                        && state
                            .server
                            .lock()
                            .unwrap()
                            .as_ref()
                            .is_some_and(|server| !server.files.lock().unwrap().contains_key(&id))
                },
                Duration::from_secs(4)
            ),
            "owner must stop serving a file removed by the host"
        );

        // 房主关闭成员共享后，访客不能再登记新文件。
        host.set_allow_upload(false).unwrap();
        assert!(wait_for(
            || guest.status()["allowUpload"] == false,
            Duration::from_secs(5)
        ));
        let blocked = guest_dir.join("blocked.txt");
        fs::write(&blocked, b"blocked").unwrap();
        assert!(guest.share_file(blocked).is_err());

        guest.leave();
        host.leave();
    }
}
