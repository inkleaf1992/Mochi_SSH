use crate::record::Recorder;
use crate::{ForwardRequest, Profile, Prompt, Store, TerminalSize};
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine};
use crossbeam_channel::{bounded, Receiver, Sender};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use ssh2::{Channel, ErrorCode, KeyboardInteractivePrompt, Session, Sftp};
use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io::{self, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;
use zeroize::Zeroizing;

pub type EventSink = Arc<dyn Fn(Value) + Send + Sync>;
pub trait Interaction: Send + Sync {
    fn confirm_host(&self, host: &str, fingerprint: &str, cancelled: &AtomicBool) -> Result<bool>;
    fn keyboard(
        &self,
        id: &str,
        name: &str,
        instructions: &str,
        prompts: Vec<Prompt>,
        cancelled: &AtomicBool,
    ) -> Result<Option<Vec<String>>>;
}
type Reply = Sender<Result<Value, String>>;
enum Command {
    Input(Vec<u8>),
    Resize(TerminalSize),
    Exec(String, Arc<AtomicBool>, ExecutionTerminal, Reply),
    ShellExec(String, Arc<AtomicBool>, ExecutionTerminal, Reply),
    List(String, Reply),
    Stat(String, Reply),
    ReadFile(String, Reply),
    WriteFile {
        path: String,
        content: String,
        mtime: u64,
        size: u64,
        force: bool,
        reply: Reply,
    },
    Mkdir(String, Reply),
    Transfer {
        upload: bool,
        local: PathBuf,
        remote: String,
        reply: Reply,
    },
    Forward(ForwardRequest, Reply),
    StopForward(String, u16, Reply),
    Record(Option<PathBuf>, Reply),
}
struct Control {
    sender: Sender<Command>,
    cancelled: AtomicBool,
    sockets: Mutex<Vec<TcpStream>>,
    target: String,
    connected: AtomicBool,
}
impl Control {
    /// 记录每一跳底层 TCP socket 的克隆，取消/断开时统一关闭以唤醒阻塞读写。
    fn add_socket(&self, socket: &TcpStream) -> Result<()> {
        self.sockets.lock().unwrap().push(socket.try_clone()?);
        Ok(())
    }
    fn shutdown_sockets(&self) {
        for socket in self.sockets.lock().unwrap().iter() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}
struct Inner {
    store: Arc<Mutex<Store>>,
    emit: EventSink,
    interaction: Arc<dyn Interaction>,
    sessions: Mutex<HashMap<String, Arc<Control>>>,
}
pub struct SshService {
    inner: Arc<Inner>,
}
impl SshService {
    pub fn new(
        store: Arc<Mutex<Store>>,
        emit: EventSink,
        interaction: Arc<dyn Interaction>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                emit,
                interaction,
                sessions: Mutex::new(HashMap::new()),
            }),
        }
    }
    pub fn connect(&self, input: &Value, secret: String, size: TerminalSize) -> Result<String> {
        let profile = Profile::validate(input)?;
        let (profile, secret, settings, hops) = {
            let store = self
                .inner
                .store
                .lock()
                .map_err(|_| anyhow!("配置锁不可用"))?;
            let saved = store.profile(&profile.id);
            let secret = if secret.is_empty() && saved.is_some() {
                store.secret(&profile.id)?
            } else {
                Zeroizing::new(secret)
            };
            let profile = saved.unwrap_or(profile);
            let mut hops = Vec::new();
            for hop_id in profile.jump.iter().take(4) {
                let hop = store
                    .profile(hop_id)
                    .with_context(|| format!("跳板机连接 {hop_id} 不存在，请重新编辑跳板机设置"))?;
                if hop.auth == "key" && !Path::new(&hop.key_path).is_file() {
                    bail!("无法读取跳板机 {} 的私钥文件", hop.name);
                }
                let hop_secret = if hop.auth == "password" {
                    let value = store.secret(&hop.id)?;
                    if value.is_empty() {
                        bail!("跳板机 {} 缺少已保存的密码，请先连接并保存", hop.name);
                    }
                    value
                } else {
                    store
                        .secret(&hop.id)
                        .unwrap_or_else(|_| Zeroizing::new(String::new()))
                };
                hops.push((hop, hop_secret));
            }
            (profile, secret, store.settings(), hops)
        };
        if profile.auth == "key" && !Path::new(&profile.key_path).is_file() {
            bail!("无法读取私钥文件");
        }
        let id = Uuid::new_v4().to_string();
        let (sender, receiver) = bounded(128);
        let control = Arc::new(Control {
            sender,
            cancelled: AtomicBool::new(false),
            sockets: Mutex::new(Vec::new()),
            target: format!("{}@{}:{}", profile.username, profile.host, profile.port),
            connected: AtomicBool::new(false),
        });
        self.inner
            .sessions
            .lock()
            .unwrap()
            .insert(id.clone(), control.clone());
        let inner = self.inner.clone();
        let worker_id = id.clone();
        if let Err(e) = thread::Builder::new()
            .name(format!("ssh-{id}"))
            .spawn(move || {
                let result = run_session(
                    &inner,
                    &worker_id,
                    &profile,
                    settings,
                    secret,
                    size.clamped(),
                    control.clone(),
                    receiver,
                    hops,
                );
                if let Err(e) = result {
                    if !control.cancelled.load(Ordering::Relaxed) {
                        (inner.emit)(
                            json!({"id":worker_id,"type":"error","message":format!("{e:#}")}),
                        );
                    }
                }
                control.cancelled.store(true, Ordering::Relaxed);
                control.shutdown_sockets();
                inner.sessions.lock().unwrap().remove(&worker_id);
                (inner.emit)(json!({"id":worker_id,"type":"closed"}));
            })
        {
            self.inner.sessions.lock().unwrap().remove(&id);
            return Err(e.into());
        }
        Ok(id)
    }
    fn send(&self, id: &str, command: Command) -> Result<()> {
        let sessions = self.inner.sessions.lock().unwrap();
        let s = sessions.get(id).context("请先连接服务器")?;
        if s.cancelled.load(Ordering::Relaxed) {
            bail!("连接已断开");
        }
        s.sender
            .try_send(command)
            .map_err(|_| anyhow!("会话繁忙或已断开，请稍后重试"))
    }
    fn request(&self, id: &str, build: impl FnOnce(Reply) -> Command) -> Result<Value> {
        let (tx, rx) = bounded(1);
        self.send(id, build(tx))?;
        rx.recv().context("连接已断开")?.map_err(|e| anyhow!(e))
    }
    pub fn input(&self, id: &str, data: &str) -> Result<()> {
        if data.len() > 1_048_576 {
            bail!("输入内容过长");
        }
        self.send(id, Command::Input(data.as_bytes().to_vec()))
    }
    pub fn resize(&self, id: &str, size: TerminalSize) -> Result<()> {
        self.send(id, Command::Resize(size.clamped()))
    }
    pub fn target(&self, id: &str) -> Result<String> {
        let sessions = self.inner.sessions.lock().unwrap();
        let control = sessions.get(id).context("请先连接服务器")?;
        if control.cancelled.load(Ordering::Relaxed) || !control.connected.load(Ordering::Relaxed) {
            bail!("SSH 会话尚未连接或已断开");
        }
        Ok(control.target.clone())
    }
    pub fn exec(&self, id: &str, command: &str, cancelled: Arc<AtomicBool>) -> Result<Value> {
        crate::agent::validate_command(command)?;
        self.target(id)?;
        let terminal = ExecutionTerminal {
            emit: self.inner.emit.clone(),
            id: id.into(),
            execution: Uuid::new_v4().to_string(),
        };
        terminal.event(json!({"type":"agent-start","command":command}));
        let result = self.request(id, |reply| {
            Command::Exec(command.into(), cancelled, terminal.clone(), reply)
        });
        match &result {
            Ok(value) => terminal.event(json!({"type":"agent-end","result":{
                "exitCode":value["exitCode"],"cancelled":value["cancelled"],
                "timedOut":value["timedOut"],"truncated":value["truncated"]
            }})),
            Err(error) => terminal.event(json!({"type":"agent-end","error":format!("{error:#}")})),
        }
        result
    }
    pub fn exec_shell(&self, id: &str, command: &str, cancelled: Arc<AtomicBool>) -> Result<Value> {
        crate::agent::validate_command(command)?;
        self.target(id)?;
        let terminal = ExecutionTerminal {
            emit: self.inner.emit.clone(),
            id: id.into(),
            execution: Uuid::new_v4().to_string(),
        };
        terminal.event(json!({"type":"agent-start","command":command,"sharedTerminal":true}));
        let result = self.request(id, |reply| {
            Command::ShellExec(command.into(), cancelled, terminal.clone(), reply)
        });
        match &result {
            Ok(value) => terminal.event(json!({"type":"agent-end","result":value})),
            Err(error) => terminal.event(json!({"type":"agent-end","error":format!("{error:#}")})),
        }
        result
    }
    pub fn list(&self, id: &str, path: &str) -> Result<Value> {
        valid_path(path)?;
        self.request(id, |r| Command::List(path.into(), r))
    }
    pub fn exists(&self, id: &str, path: &str) -> Result<bool> {
        valid_path(path)?;
        Ok(self
            .request(id, |r| Command::Stat(path.into(), r))?
            .as_bool()
            .unwrap_or(false))
    }
    pub fn transfer(&self, id: &str, upload: bool, local: PathBuf, remote: String) -> Result<()> {
        valid_path(&remote)?;
        self.request(id, |reply| Command::Transfer {
            upload,
            local,
            remote,
            reply,
        })?;
        Ok(())
    }
    pub fn read_file(&self, id: &str, path: &str) -> Result<Value> {
        valid_path(path)?;
        self.request(id, |reply| Command::ReadFile(path.into(), reply))
    }
    pub fn write_file(
        &self,
        id: &str,
        path: &str,
        content: &str,
        mtime: u64,
        size: u64,
        force: bool,
    ) -> Result<Value> {
        valid_path(path)?;
        if content.len() > 2 * 1024 * 1024 {
            bail!("文件过大，最多编辑 2 MB 的内容");
        }
        self.request(id, |reply| Command::WriteFile {
            path: path.into(),
            content: content.into(),
            mtime,
            size,
            force,
            reply,
        })
    }
    pub fn mkdir(&self, id: &str, path: &str) -> Result<()> {
        valid_path(path)?;
        self.request(id, |reply| Command::Mkdir(path.into(), reply))?;
        Ok(())
    }
    pub fn forward(&self, id: &str, forward: ForwardRequest) -> Result<Value> {
        self.request(id, |r| Command::Forward(forward, r))
    }
    pub fn stop_forward(&self, id: &str, kind: &str, port: u16) -> Result<()> {
        self.request(id, |r| Command::StopForward(kind.into(), port, r))?;
        Ok(())
    }
    pub fn record_start(&self, id: &str, path: PathBuf) -> Result<()> {
        self.request(id, |r| Command::Record(Some(path), r))?;
        Ok(())
    }
    pub fn record_stop(&self, id: &str) -> Result<()> {
        self.request(id, |r| Command::Record(None, r))?;
        Ok(())
    }
    pub fn disconnect(&self, id: &str) {
        if let Some(s) = self.inner.sessions.lock().unwrap().get(id) {
            s.cancelled.store(true, Ordering::Relaxed);
            s.shutdown_sockets();
        }
    }
    pub fn active_count(&self) -> usize {
        self.inner.sessions.lock().unwrap().len()
    }
    pub fn destroy(&self) {
        let ids: Vec<_> = self
            .inner
            .sessions
            .lock()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        for id in ids {
            self.disconnect(&id);
        }
    }
}
impl Drop for SshService {
    fn drop(&mut self) {
        self.destroy();
    }
}

fn valid_path(path: &str) -> Result<()> {
    if path.contains('\0') || path.len() > 32768 {
        bail!("无效路径");
    }
    Ok(())
}
fn again(e: &ssh2::Error) -> bool {
    e.code() == ErrorCode::Session(-37)
}
fn would_block(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::WouldBlock
}
fn reply(tx: Reply, result: Result<Value>) {
    let _ = tx.send(result.map_err(|e| format!("{e:#}")));
}
fn check_cancel(control: &Control) -> Result<()> {
    if control.cancelled.load(Ordering::Relaxed) {
        bail!("连接已取消");
    }
    Ok(())
}

struct Keyboard<'a> {
    inner: &'a Inner,
    id: &'a str,
    control: &'a Control,
}
impl KeyboardInteractivePrompt for Keyboard<'_> {
    fn prompt<'a>(
        &mut self,
        name: &str,
        instructions: &str,
        prompts: &[ssh2::Prompt<'a>],
    ) -> Vec<String> {
        let prompts = prompts
            .iter()
            .map(|p| Prompt {
                prompt: p.text.to_string(),
                echo: p.echo,
            })
            .collect();
        match self.inner.interaction.keyboard(
            self.id,
            name,
            instructions,
            prompts,
            &self.control.cancelled,
        ) {
            Ok(Some(answers)) => answers,
            _ => {
                self.control.cancelled.store(true, Ordering::Relaxed);
                Vec::new()
            }
        }
    }
}

fn establish_session(
    inner: &Inner,
    id: &str,
    profile: &Profile,
    secret: Zeroizing<String>,
    control: &Control,
    transport: TcpStream,
) -> Result<Session> {
    check_cancel(control)?;
    transport.set_nodelay(true)?;
    control.add_socket(&transport)?;
    let mut session = Session::new()?;
    session.set_tcp_stream(transport);
    session.set_timeout(30_000);
    session.handshake().context("SSH 握手失败")?;
    let (key, _) = session.host_key().context("服务器没有提供主机密钥")?;
    let fingerprint = format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(key)));
    let host = format!("{}:{}", profile.host, profile.port);
    let known = inner
        .store
        .lock()
        .unwrap()
        .known_host(&host)
        .map(String::from);
    match known {
        Some(known) if known != fingerprint => {
            bail!("主机 {host} 的指纹发生变化，已拒绝连接。请向管理员核实。")
        }
        Some(_) => {}
        None => {
            if !inner
                .interaction
                .confirm_host(&host, &fingerprint, &control.cancelled)?
            {
                bail!("未信任服务器身份");
            }
            check_cancel(control)?;
            inner
                .store
                .lock()
                .unwrap()
                .trust_host(&host, &fingerprint)?;
        }
    }
    check_cancel(control)?;
    let methods = session
        .auth_methods(&profile.username)
        .unwrap_or_default()
        .to_owned();
    let authentication = match profile.auth.as_str() {
        "key" => session.userauth_pubkey_file(
            &profile.username,
            None,
            Path::new(&profile.key_path),
            if secret.is_empty() {
                None
            } else {
                Some(&secret)
            },
        ),
        "agent" => session.userauth_agent(&profile.username),
        _ => session.userauth_password(&profile.username, &secret),
    };
    // Only password logins fall back to keyboard-interactive (PAM/OTP servers).
    // Key or agent failures surface their own error instead of switching method.
    if profile.auth == "password"
        && !session.authenticated()
        && methods.split(',').any(|m| m == "keyboard-interactive")
    {
        session
            .userauth_keyboard_interactive(
                &profile.username,
                &mut Keyboard {
                    inner,
                    id,
                    control,
                },
            )
            .context("交互式认证失败")?;
    } else {
        authentication.context("SSH 认证失败")?;
    }
    if !session.authenticated() {
        bail!("SSH 认证失败");
    }
    drop(secret);
    check_cancel(control)?;
    Ok(session)
}

/// 通过上一跳的 direct-tcpip 通道建立到下一跳的本地中继，返回连接中继的本地 TCP 流。
fn hop_transport(
    outer: Session,
    host: &str,
    port: u16,
    control: &Arc<Control>,
) -> Result<TcpStream> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    let cancelled = control.clone();
    let target_host = host.to_owned();
    thread::Builder::new()
        .name("mochi-jump-relay".into())
        .spawn(move || {
            let started = Instant::now();
            let local = loop {
                if cancelled.cancelled.load(Ordering::Relaxed)
                    || started.elapsed() > Duration::from_secs(30)
                {
                    return;
                }
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(e) if would_block(&e) => thread::sleep(Duration::from_millis(4)),
                    Err(_) => return,
                }
            };
            let _ = relay_tunnel(local, outer, &target_host, port, &cancelled);
        })?;
    TcpStream::connect_timeout(&address, Duration::from_secs(10))
        .context("无法连接本地跳板机中继")
}

/// 把本地 stream 与上一跳的 direct-tcpip 通道双向转发，直到任一侧关闭或会话取消。
fn relay_tunnel(
    mut local: TcpStream,
    outer: Session,
    host: &str,
    port: u16,
    control: &Control,
) -> Result<()> {
    local.set_nonblocking(true)?;
    outer.set_blocking(false);
    let started = Instant::now();
    let mut channel = loop {
        if control.cancelled.load(Ordering::Relaxed) {
            bail!("连接已取消");
        }
        if started.elapsed() > Duration::from_secs(20) {
            bail!("跳板机建立转发通道超时");
        }
        match outer.channel_direct_tcpip(host, port, None) {
            Ok(channel) => break channel,
            Err(error) if again(&error) => thread::sleep(Duration::from_millis(5)),
            Err(error) => return Err(error.into()),
        }
    };
    let mut up = Pending::default();
    let mut down = Pending::default();
    let mut local_eof = false;
    let mut remote_eof = false;
    let mut sent_eof = false;
    let mut shutdown_write = false;
    let mut buffer = [0u8; 32768];
    let mut keepalive = Instant::now();
    while !control.cancelled.load(Ordering::Relaxed) {
        if keepalive.elapsed() >= Duration::from_secs(15) {
            match outer.keepalive_send() {
                Ok(_) => keepalive = Instant::now(),
                Err(error) if again(&error) => {}
                Err(_) => break,
            }
        }
        if !local_eof && up.len() < 262144 {
            match local.read(&mut buffer) {
                Ok(0) => local_eof = true,
                Ok(n) => up.push(&buffer[..n]),
                Err(e) if would_block(&e) => {}
                Err(_) => break,
            }
        }
        if up.write_to(&mut channel).is_err() {
            break;
        }
        if local_eof && up.len() == 0 && !sent_eof {
            match channel.send_eof() {
                Ok(()) => sent_eof = true,
                Err(e) if again(&e) => {}
                Err(_) => break,
            }
        }
        if !remote_eof && down.len() < 262144 {
            match channel.read(&mut buffer) {
                Ok(0) => remote_eof = channel.eof(),
                Ok(n) => down.push(&buffer[..n]),
                Err(e) if would_block(&e) => {}
                Err(_) => break,
            }
        }
        if down.write_to(&mut local).is_err() {
            break;
        }
        if remote_eof && down.len() == 0 && !shutdown_write {
            let _ = local.shutdown(Shutdown::Write);
            shutdown_write = true;
        }
        if local_eof && remote_eof && up.len() == 0 && down.len() == 0 {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    let _ = channel.close();
    let _ = local.shutdown(Shutdown::Both);
    Ok(())
}

fn run_session(
    inner: &Inner,
    id: &str,
    profile: &Profile,
    settings: crate::Settings,
    secret: Zeroizing<String>,
    size: TerminalSize,
    control: Arc<Control>,
    receiver: Receiver<Command>,
    hops: Vec<(Profile, Zeroizing<String>)>,
) -> Result<()> {
    check_cancel(&control)?;
    let mut stages: Vec<(Profile, Zeroizing<String>)> = hops;
    stages.push((profile.clone(), secret));
    let mut stages = stages.into_iter();
    let (first_profile, first_secret) = stages.next().context("缺少连接配置")?;
    let stream = connect_socket(&first_profile, &settings, &control)?;
    let mut session = establish_session(inner, id, &first_profile, first_secret, &control, stream)?;
    for (hop_profile, hop_secret) in stages {
        let stream = hop_transport(session, &hop_profile.host, hop_profile.port, &control)?;
        session = establish_session(inner, id, &hop_profile, hop_secret, &control, stream)?;
    }
    check_cancel(&control)?;
    let mut shell = session.channel_session()?;
    shell.request_pty(
        &profile.terminal_type,
        None,
        Some((size.cols, size.rows, 0, 0)),
    )?;
    shell.shell()?;
    session.set_keepalive(true, 15);
    session.set_blocking(false);
    control.connected.store(true, Ordering::Relaxed);
    (inner.emit)(json!({"id":id,"type":"connected"}));
    let mut state = Worker {
        sftp: None,
        listeners: HashMap::new(),
        remote: HashMap::new(),
        tunnels: Vec::new(),
        transfers: Vec::new(),
        input: Pending::default(),
        resize: None,
        deferred: VecDeque::new(),
        execution: None,
        shell_execution: None,
        shell_idle: false,
        recorder: None,
    };
    let mut stdout = Utf8Decoder::default();
    let mut stderr = Utf8Decoder::default();
    let mut keepalive = Instant::now();
    let mut resize_started = Instant::now();
    while !control.cancelled.load(Ordering::Relaxed) {
        // Each tick is bounded so terminal, transfer and tunnel I/O all make progress.
        if !state.opening_channel() {
            for _ in 0..32 {
                if matches!(state.deferred.front(), Some(Command::ShellExec(..)))
                    && !state.shell_idle
                {
                    if let Some(Command::ShellExec(_, cancelled, _, _)) = state.deferred.front() {
                        if cancelled.load(Ordering::SeqCst) {
                            if let Some(Command::ShellExec(_, _, _, tx)) =
                                state.deferred.pop_front()
                            {
                                reply(tx, Err(anyhow!("已停止，命令尚未写入终端")));
                            }
                            continue;
                        }
                    }
                    break;
                }
                let Some(command) = state.deferred.pop_front() else {
                    break;
                };
                state.command(command, &session, &mut shell, inner)?;
            }
        }
        for _ in 0..32 {
            if state.deferred.len() >= 128 {
                break;
            }
            let Ok(command) = receiver.try_recv() else {
                break;
            };
            if (state.opening_channel()
                && !matches!(command, Command::Input(_) | Command::Resize(_)))
                || (matches!(command, Command::ShellExec(..)) && !state.shell_idle)
            {
                state.deferred.push_back(command);
            } else {
                state.command(command, &session, &mut shell, inner)?;
            }
        }
        if let Some(execution) = state.shell_execution.as_mut() {
            if (execution.cancelled.load(Ordering::SeqCst)
                || execution.started.elapsed() >= Duration::from_secs(60))
                && !execution.interrupt_sent
            {
                state.input.push(&[3]);
                execution.interrupt_sent = true;
            }
        }
        state.input.write_to(&mut shell)?;
        if let Some(size) = state.resize {
            match shell.request_pty_size(size.cols, size.rows, None, None) {
                Ok(()) => {
                    state.resize = None;
                    resize_started = Instant::now();
                }
                Err(e) if again(&e) && resize_started.elapsed() < Duration::from_secs(30) => {}
                Err(e) => return Err(e.into()),
            }
        } else {
            resize_started = Instant::now();
        }
        let terminal_text =
            read_terminal(&mut shell, &mut stdout, inner, id, &mut state.recorder)?;
        let stderr_text = read_terminal(
            &mut shell.stderr(),
            &mut stderr,
            inner,
            id,
            &mut state.recorder,
        )?;
        if let Some(result) = state.observe_terminal(&terminal_text)? {
            reply(result.0, result.1);
            state.shell_execution = None;
        }
        if let Some(result) = state.observe_terminal(&stderr_text)? {
            reply(result.0, result.1);
            state.shell_execution = None;
        }
        state.pump(&session, inner, id)?;
        if let Some(execution) = state.execution.as_mut() {
            if let Some(result) = execution.pump() {
                reply(execution.reply.clone(), result);
                state.execution = None;
            }
        }
        if shell.eof() {
            break;
        }
        if keepalive.elapsed() >= Duration::from_secs(15) {
            match session.keepalive_send() {
                Ok(_) => keepalive = Instant::now(),
                Err(e) if again(&e) => {}
                Err(e) => return Err(e.into()),
            }
        }
        thread::sleep(Duration::from_millis(4));
    }
    for decoder in [&mut stdout, &mut stderr] {
        let text = decoder.finish();
        if !text.is_empty() {
            record_text(&mut state.recorder, &text, inner, id);
            (inner.emit)(json!({"id":id,"type":"data","data":text}));
        }
    }
    // Shut down every transport socket before dropping channels, including pending transfers.
    control.shutdown_sockets();
    if let Some(mut recorder) = state.recorder.take() {
        recorder.flush();
    }
    drop(state);
    Ok(())
}

fn connect_socket(
    profile: &Profile,
    settings: &crate::Settings,
    control: &Control,
) -> Result<TcpStream> {
    check_cancel(control)?;
    if settings.proxy_type == "none" || is_local_target(&profile.host) {
        let addresses: Vec<_> = (profile.host.as_str(), profile.port)
            .to_socket_addrs()
            .context("Unable to resolve SSH server address")?
            .collect();
        let mut last_error = None;
        for address in addresses {
            check_cancel(control)?;
            match TcpStream::connect_timeout(&address, Duration::from_secs(10)) {
                Ok(stream) => return Ok(stream),
                Err(error) => last_error = Some(error),
            }
        }
        return Err(anyhow!(
            "Unable to connect to SSH server: {}",
            last_error
                .map(|e| e.to_string())
                .unwrap_or_else(|| "no address available".into())
        ));
    }

    let addresses: Vec<_> = (settings.proxy_host.as_str(), settings.proxy_port)
        .to_socket_addrs()
        .context("Unable to resolve proxy address")?
        .collect();
    let mut proxy = None;
    for address in addresses {
        check_cancel(control)?;
        if let Ok(stream) = TcpStream::connect_timeout(&address, Duration::from_secs(10)) {
            proxy = Some(stream);
            break;
        }
    }
    let proxy = proxy.ok_or_else(|| anyhow!("Unable to connect to proxy server"))?;
    proxy.set_read_timeout(Some(Duration::from_secs(10)))?;
    proxy.set_write_timeout(Some(Duration::from_secs(10)))?;
    match settings.proxy_type.as_str() {
        "socks5" => socks5_connect(&proxy, &profile.host, profile.port)?,
        "http" => http_connect(&proxy, &profile.host, profile.port)?,
        _ => bail!("Unsupported proxy type"),
    }
    proxy.set_read_timeout(None)?;
    proxy.set_write_timeout(None)?;
    Ok(proxy)
}

fn is_local_target(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']);
    if ["localhost", ".localhost", ".local", ".home.arpa"]
        .iter()
        .any(|suffix| {
            if suffix.starts_with('.') {
                host.to_ascii_lowercase().ends_with(suffix)
            } else {
                host.eq_ignore_ascii_case(suffix)
            }
        })
    {
        return true;
    }

    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => {
            let octets = ip.octets();
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_unspecified()
                || octets[0] == 0
                || octets[0] >= 224
        }
        Ok(std::net::IpAddr::V6(ip)) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip
                    .to_ipv4()
                    .is_some_and(|v4| is_local_target(&v4.to_string()))
        }
        Err(_) => false,
    }
}

fn socks5_connect(proxy: &TcpStream, host: &str, port: u16) -> Result<()> {
    let mut stream = proxy;
    stream.write_all(&[5, 1, 0])?;
    let mut greeting = [0; 2];
    stream.read_exact(&mut greeting)?;
    if greeting != [5, 0] {
        bail!("SOCKS5 proxy requires authentication");
    }

    let mut request = vec![5, 1, 0];
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        match ip {
            std::net::IpAddr::V4(ip) => {
                request.push(1);
                request.extend_from_slice(&ip.octets());
            }
            std::net::IpAddr::V6(ip) => {
                request.push(4);
                request.extend_from_slice(&ip.octets());
            }
        }
    } else {
        let host = host.as_bytes();
        if host.len() > u8::MAX as usize {
            bail!("SSH hostname exceeds the SOCKS5 length limit");
        }
        request.push(3);
        request.push(host.len() as u8);
        request.extend_from_slice(host);
    }
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request)?;

    let mut response = [0; 4];
    stream.read_exact(&mut response)?;
    if response[0] != 5 || response[1] != 0 {
        bail!(
            "SOCKS5 proxy failed to connect to SSH server: {}",
            response[1]
        );
    }
    let address_len = match response[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut len = [0];
            stream.read_exact(&mut len)?;
            len[0] as usize
        }
        _ => bail!("SOCKS5 proxy returned an invalid address"),
    };
    let mut bound_address = vec![0; address_len + 2];
    stream.read_exact(&mut bound_address)?;
    Ok(())
}

fn http_connect(proxy: &TcpStream, host: &str, port: u16) -> Result<()> {
    let mut stream = proxy;
    let authority = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    write!(
        stream,
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: Keep-Alive\r\n\r\n"
    )?;
    let mut response = Vec::with_capacity(256);
    let mut byte = [0];
    while response.len() < 8192 && !response.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        response.push(byte[0]);
    }
    if !response.ends_with(b"\r\n\r\n") {
        bail!("HTTP proxy response is too long");
    }
    let headers = String::from_utf8_lossy(&response);
    let status = headers.lines().next().unwrap_or_default();
    if !status
        .split_whitespace()
        .nth(1)
        .is_some_and(|code| code == "200")
    {
        bail!("HTTP proxy failed to establish SSH tunnel: {status}");
    }
    Ok(())
}

#[derive(Default)]
struct Pending {
    chunks: VecDeque<Vec<u8>>,
    offset: usize,
    queued: usize,
}
impl Pending {
    fn len(&self) -> usize {
        self.queued
    }
    fn push(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            // A blocked libssh2 write must be retried with exactly the same
            // pointer and length. Appending input must not move that buffer.
            self.chunks.push_back(bytes.to_vec());
            self.queued += bytes.len();
        }
    }
    fn write_to(&mut self, writer: &mut impl Write) -> io::Result<()> {
        if self.len() == 0 {
            return Ok(());
        }
        let bytes = self.chunks.front().unwrap();
        match writer.write(&bytes[self.offset..]) {
            Ok(0) => Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                self.offset += n;
                self.queued -= n;
                if self.offset == bytes.len() {
                    self.chunks.pop_front();
                    self.offset = 0;
                }
                Ok(())
            }
            Err(e) if would_block(&e) => Ok(()),
            Err(e) => Err(e),
        }
    }
}
#[derive(Default)]
struct Utf8Decoder {
    pending: Vec<u8>,
}
impl Utf8Decoder {
    fn feed(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut output = String::new();
        let mut offset = 0;
        loop {
            match std::str::from_utf8(&self.pending[offset..]) {
                Ok(text) => {
                    output.push_str(text);
                    offset = self.pending.len();
                    break;
                }
                Err(e) => {
                    let valid = offset + e.valid_up_to();
                    output.push_str(std::str::from_utf8(&self.pending[offset..valid]).unwrap());
                    if let Some(length) = e.error_len() {
                        output.push('\u{fffd}');
                        offset = valid + length;
                    } else {
                        offset = valid;
                        break;
                    }
                }
            }
        }
        self.pending.drain(..offset);
        output
    }
    fn finish(&mut self) -> String {
        let text = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        text
    }
}
fn record_text(recorder: &mut Option<Recorder>, text: &str, inner: &Inner, id: &str) {
    let Some(record) = recorder.as_mut() else {
        return;
    };
    if !record.output(text) {
        record.flush();
        *recorder = None;
        (inner.emit)(
            json!({"id":id,"type":"notice","message":"录制已达 100 MB 上限或写入失败，已自动停止录制"}),
        );
    }
}
fn read_terminal(
    reader: &mut impl Read,
    decoder: &mut Utf8Decoder,
    inner: &Inner,
    id: &str,
    recorder: &mut Option<Recorder>,
) -> Result<String> {
    let mut buffer = [0; 32768];
    let mut output = String::new();
    for _ in 0..16 {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                let text = decoder.feed(&buffer[..n]);
                if !text.is_empty() {
                    record_text(recorder, &text, inner, id);
                    output.push_str(&text);
                    (inner.emit)(json!({"id":id,"type":"data","data":text}));
                }
            }
            Err(e) if would_block(&e) => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(output)
}

#[derive(Clone)]
struct ExecutionTerminal {
    emit: EventSink,
    id: String,
    execution: String,
}
impl ExecutionTerminal {
    fn event(&self, mut event: Value) {
        event["id"] = json!(self.id);
        event["execution"] = json!(self.execution);
        (self.emit)(event);
    }
    fn output(&self, stream: &str, text: String) {
        if !text.is_empty() {
            self.event(json!({"type":"agent-data","stream":stream,"data":text}));
        }
    }
}
struct Execution {
    channel: Channel,
    cancelled: Arc<AtomicBool>,
    reply: Reply,
    started: Instant,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_decoder: Utf8Decoder,
    stderr_decoder: Utf8Decoder,
    terminal: ExecutionTerminal,
    truncated: bool,
}

struct ShellExecution {
    command: String,
    cancelled: Arc<AtomicBool>,
    reply: Reply,
    started: Instant,
    captured: String,
    interrupt_sent: bool,
    truncated: bool,
}
impl ShellExecution {
    fn observe(&mut self, text: &str) -> Option<(Reply, Result<Value>)> {
        if !text.is_empty() {
            let remaining = 48_000usize.saturating_sub(self.captured.len());
            let mut end = text.len().min(remaining);
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            self.captured.push_str(&text[..end]);
            self.truncated |= end < text.len();
        }
        if looks_like_prompt(text) {
            let mut output = self.captured.clone();
            if let Some(echo) = output.find(&self.command) {
                if let Some(newline) = output[echo..].find('\n') {
                    output = output[echo + newline + 1..].to_string();
                }
            }
            let prompt = output
                .rfind(['\n', '\r'])
                .map(|at| at + 1)
                .unwrap_or(output.len());
            output.truncate(prompt);
            return Some((
                self.reply.clone(),
                Ok(json!({
                    "stdout": output,
                    "stderr": "",
                    "exitCode": null,
                    "cancelled": self.cancelled.load(Ordering::SeqCst),
                    "timedOut": self.started.elapsed() >= Duration::from_secs(60),
                    "truncated": self.truncated,
                    "sharedTerminal": true,
                    "note": "命令在当前交互终端运行；共享 PTY 不提供可靠的独立退出码或标准错误流"
                })),
            ));
        }
        None
    }
}
impl Execution {
    fn pump(&mut self) -> Option<Result<Value>> {
        let out_offset = self.stdout.len();
        let err_offset = self.stderr.len();
        let cancelled = self.cancelled.load(Ordering::SeqCst);
        let timed_out = self.started.elapsed() >= Duration::from_secs(60);
        let result = (|| -> Result<Option<Value>> {
            let out_drained = Self::read(&mut self.channel, &mut self.stdout, &mut self.truncated)?;
            let err_drained = Self::read(
                &mut self.channel.stderr(),
                &mut self.stderr,
                &mut self.truncated,
            )?;
            let stopped = cancelled || timed_out || self.truncated;
            if !stopped && !(self.channel.eof() && out_drained && err_drained) {
                return Ok(None);
            }
            let exit_code = if stopped {
                let _ = self.channel.close();
                None
            } else {
                match self.channel.wait_close() {
                    Ok(()) => Some(self.channel.exit_status()?),
                    Err(error) if again(&error) => return Ok(None),
                    Err(error) => return Err(error.into()),
                }
            };
            Ok(Some(
                json!({"stdout":String::from_utf8_lossy(&self.stdout),"stderr":String::from_utf8_lossy(&self.stderr),
                "exitCode":exit_code,"timedOut":timed_out,"cancelled":cancelled,"truncated":self.truncated,
                "note":if stopped {"执行通道已关闭，输出可能不完整；不保证远程进程已终止，请核实服务器状态"} else {"使用独立 exec 通道，不继承终端当前目录和环境"}}),
            ))
        })();
        self.terminal.output(
            "stdout",
            self.stdout_decoder.feed(&self.stdout[out_offset..]),
        );
        self.terminal.output(
            "stderr",
            self.stderr_decoder.feed(&self.stderr[err_offset..]),
        );
        if !matches!(result, Ok(None)) {
            self.terminal.output("stdout", self.stdout_decoder.finish());
            self.terminal.output("stderr", self.stderr_decoder.finish());
        }
        match result {
            Ok(Some(value)) => Some(Ok(value)),
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        }
    }
    fn read(reader: &mut impl Read, output: &mut Vec<u8>, truncated: &mut bool) -> Result<bool> {
        let mut buffer = [0u8; 8192];
        for _ in 0..4 {
            match reader.read(&mut buffer) {
                Ok(0) => return Ok(true),
                Ok(n) => {
                    let remaining = 48_000usize.saturating_sub(output.len());
                    output.extend_from_slice(&buffer[..n.min(remaining)]);
                    if n > remaining {
                        *truncated = true;
                        return Ok(true);
                    }
                }
                Err(error) if would_block(&error) => return Ok(true),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(false)
    }
}

struct Listener {
    listener: TcpListener,
    target: ForwardRequest,
}
struct RemoteListener {
    listener: ssh2::Listener,
    target: ForwardRequest,
}
struct Worker {
    sftp: Option<Sftp>,
    listeners: HashMap<u16, Listener>,
    remote: HashMap<u16, RemoteListener>,
    tunnels: Vec<Tunnel>,
    transfers: Vec<Transfer>,
    input: Pending,
    resize: Option<TerminalSize>,
    deferred: VecDeque<Command>,
    execution: Option<Execution>,
    shell_execution: Option<ShellExecution>,
    shell_idle: bool,
    recorder: Option<Recorder>,
}
impl Worker {
    fn observe_terminal(&mut self, text: &str) -> Result<Option<(Reply, Result<Value>)>> {
        if let Some(execution) = self.shell_execution.as_mut() {
            if let Some(result) = execution.observe(text) {
                self.shell_idle = true;
                return Ok(Some(result));
            }
        } else if looks_like_prompt(text) {
            self.shell_idle = true;
        }
        Ok(None)
    }
    fn opening_channel(&self) -> bool {
        self.tunnels
            .iter()
            .any(|t| t.channel.is_none() && t.open_started)
    }
    fn sftp(&mut self, session: &Session) -> Result<&Sftp> {
        if self.sftp.is_none() {
            self.sftp = Some(session.sftp()?);
        }
        Ok(self.sftp.as_ref().unwrap())
    }
    fn command(
        &mut self,
        command: Command,
        session: &Session,
        _shell: &mut Channel,
        inner: &Inner,
    ) -> Result<()> {
        match command {
            Command::Input(bytes) => {
                if self.input.len() + bytes.len() > 8 * 1024 * 1024 {
                    // Reject just this chunk; an overfull queue must not close the SSH session.
                    (inner.emit)(
                        json!({"type":"notice","message":"终端输入队列过长，已丢弃本次输入"}),
                    );
                } else {
                    if !bytes.is_empty() && self.shell_execution.is_none() {
                        self.shell_idle = false;
                    }
                    self.input.push(&bytes);
                }
            }
            Command::Resize(size) => self.resize = Some(size),
            command => {
                // Metadata/channel setup use libssh2's bounded blocking mode; bulk I/O stays nonblocking.
                session.set_blocking(true);
                match command {
                    Command::Exec(command, cancelled, terminal, tx) => {
                        let result = (|| {
                            if self.execution.is_some() {
                                bail!("当前服务器已有 Agent 命令在执行");
                            }
                            if cancelled.load(Ordering::SeqCst) {
                                bail!("已停止，命令未执行");
                            }
                            let mut channel = session.channel_session()?;
                            if cancelled.load(Ordering::SeqCst) {
                                bail!("已停止，命令未执行");
                            }
                            channel.exec(&command)?;
                            channel.send_eof()?;
                            Ok(Execution {
                                channel,
                                cancelled,
                                reply: tx.clone(),
                                started: Instant::now(),
                                stdout: Vec::new(),
                                stderr: Vec::new(),
                                stdout_decoder: Utf8Decoder::default(),
                                stderr_decoder: Utf8Decoder::default(),
                                terminal,
                                truncated: false,
                            })
                        })();
                        match result {
                            Ok(execution) => self.execution = Some(execution),
                            Err(error) => reply(tx, Err(error)),
                        }
                    }
                    Command::ShellExec(command, cancelled, _terminal, tx) => {
                        let result = (|| {
                            if self.execution.is_some() || self.shell_execution.is_some() {
                                bail!("当前服务器已有 Agent 命令在执行");
                            }
                            if !self.shell_idle {
                                bail!("当前终端正在执行命令，请等终端回到提示符后再试");
                            }
                            if cancelled.load(Ordering::SeqCst) {
                                bail!("已停止，命令未执行");
                            }
                            self.input.push(command.as_bytes());
                            self.input.push(b"\r");
                            self.shell_idle = false;
                            Ok(ShellExecution {
                                command,
                                cancelled,
                                reply: tx.clone(),
                                started: Instant::now(),
                                captured: String::new(),
                                interrupt_sent: false,
                                truncated: false,
                            })
                        })();
                        match result {
                            Ok(execution) => self.shell_execution = Some(execution),
                            Err(error) => reply(tx, Err(error)),
                        }
                    }
                    Command::List(path, tx) => reply(
                        tx,
                        (|| {
                            let sftp = self.sftp(session)?;
                            let path = if path.is_empty() {
                                sftp.realpath(Path::new("."))?
                                    .to_string_lossy()
                                    .into_owned()
                            } else {
                                path
                            };
                            let mut entries:Vec<_>=sftp.readdir(Path::new(&path))?.into_iter().filter_map(|(p,s)|{
                            let name=p.file_name()?.to_string_lossy().into_owned();if name=="."||name==".."{return None;}
                            Some(json!({"name":name,"directory":s.is_dir(),"size":s.size.unwrap_or(0),"modified":s.mtime.unwrap_or(0)}))
                        }).collect();
                            entries.sort_by(|a, b| {
                                b["directory"]
                                    .as_bool()
                                    .cmp(&a["directory"].as_bool())
                                    .then_with(|| a["name"].as_str().cmp(&b["name"].as_str()))
                            });
                            Ok(json!({"path":path,"entries":entries}))
                        })(),
                    ),
                    Command::Stat(path, tx) => reply(
                        tx,
                        (|| match self.sftp(session)?.stat(Path::new(&path)) {
                            Ok(_) => Ok(json!(true)),
                            Err(e) if e.code() == ErrorCode::SFTP(2) => Ok(json!(false)),
                            Err(e) => Err(e.into()),
                        })(),
                    ),
                    Command::ReadFile(path, tx) => reply(
                        tx,
                        (|| {
                            let sftp = self.sftp(session)?;
                            let stat = sftp.stat(Path::new(&path))?;
                            if stat.size.unwrap_or(0) > 2 * 1024 * 1024 {
                                bail!("文件超过 2 MB，请先下载后再编辑");
                            }
                            let mut file = sftp.open(Path::new(&path))?;
                            let mut bytes = Vec::new();
                            file.read_to_end(&mut bytes)?;
                            if bytes.len() > 2 * 1024 * 1024 {
                                bail!("文件超过 2 MB，请先下载后再编辑");
                            }
                            if bytes.contains(&0) {
                                bail!("这是二进制文件，无法在线编辑");
                            }
                            Ok(json!({
                                "path": path,
                                "content": String::from_utf8_lossy(&bytes),
                                "mtime": stat.mtime.unwrap_or(0),
                                "size": stat.size.unwrap_or(0)
                            }))
                        })(),
                    ),
                    Command::WriteFile {
                        path,
                        content,
                        mtime,
                        size,
                        force,
                        reply: tx,
                    } => reply(
                        tx,
                        (|| {
                            let sftp = self.sftp(session)?;
                            let target = Path::new(&path);
                            let mut existing_mtime = 0u64;
                            let mut existing_size = 0u64;
                            match sftp.stat(target) {
                                Ok(stat) => {
                                    existing_mtime = stat.mtime.unwrap_or(0);
                                    existing_size = stat.size.unwrap_or(0);
                                }
                                Err(e) if e.code() == ErrorCode::SFTP(2) => {}
                                Err(e) => return Err(e.into()),
                            }
                            if !force && (existing_mtime != mtime || existing_size != size) {
                                bail!("文件已被其他人修改，请重新加载后再保存");
                            }
                            let temp = format!("{path}.mochi-tmp-{}", short_id());
                            {
                                let mut file = sftp.create(Path::new(&temp))?;
                                file.write_all(content.as_bytes())?;
                                file.close()?;
                            }
                            if let Err(first) = sftp.rename(Path::new(&temp), target, None) {
                                // 某些服务器不能直接覆盖：先备份原文件再替换，失败则还原。
                                let backup = format!("{path}.mochi-bak-{}", short_id());
                                if sftp.rename(target, Path::new(&backup), None).is_err() {
                                    let _ = sftp.unlink(Path::new(&temp));
                                    return Err(anyhow!("无法替换远端文件：{first}"));
                                }
                                if let Err(second) = sftp.rename(Path::new(&temp), target, None) {
                                    let _ = sftp.rename(Path::new(&backup), target, None);
                                    let _ = sftp.unlink(Path::new(&temp));
                                    return Err(anyhow!("无法替换远端文件：{second}"));
                                }
                                let _ = sftp.unlink(Path::new(&backup));
                            }
                            let stat = sftp.stat(target).ok();
                            Ok(json!({
                                "path": path,
                                "mtime": stat.as_ref().and_then(|s| s.mtime).unwrap_or(0),
                                "size": stat.as_ref().and_then(|s| s.size).unwrap_or(content.len() as u64)
                            }))
                        })(),
                    ),
                    Command::Mkdir(path, tx) => reply(
                        tx,
                        (|| {
                            let sftp = self.sftp(session)?;
                            if sftp.stat(Path::new(&path)).is_ok() {
                                return Ok(Value::Null);
                            }
                            sftp.mkdir(Path::new(&path), 0o755)?;
                            Ok(Value::Null)
                        })(),
                    ),
                    Command::Transfer {
                        upload,
                        local,
                        remote,
                        reply: tx,
                    } => {
                        let result = (|| {
                            if self.transfers.len() >= 8 {
                                bail!("传输任务过多");
                            }
                            Transfer::new(self.sftp(session)?, upload, local, remote, tx.clone())
                        })();
                        match result {
                            Ok(t) => self.transfers.push(t),
                            Err(e) => reply(tx, Err(e)),
                        }
                    }
                    Command::Forward(target, tx) => reply(
                        tx,
                        (|| {
                            if target.kind == "remote" {
                                if self.remote.contains_key(&target.remote_port) {
                                    bail!("远程端口 {} 已在当前会话中使用", target.remote_port);
                                }
                                let bind_host: &str = if target.bind_host.is_empty() {
                                    "127.0.0.1"
                                } else {
                                    target.bind_host.as_str()
                                };
                                let (listener, bound) = session
                                    .channel_forward_listen(
                                        target.remote_port,
                                        Some(bind_host),
                                        Some(16),
                                    )
                                    .context("无法在服务器上监听远程转发端口")?;
                                let mut stored = target;
                                stored.remote_port = bound;
                                let value = serde_json::to_value(&stored)?;
                                self.remote.insert(
                                    bound,
                                    RemoteListener {
                                        listener,
                                        target: stored,
                                    },
                                );
                                return Ok(value);
                            }
                            if self.listeners.contains_key(&target.local_port) {
                                bail!("此端口已在当前会话中使用");
                            }
                            let listener = TcpListener::bind(("127.0.0.1", target.local_port))
                                .context("无法监听本地端口")?;
                            listener.set_nonblocking(true)?;
                            let value = serde_json::to_value(&target)?;
                            self.listeners
                                .insert(target.local_port, Listener { listener, target });
                            Ok(value)
                        })(),
                    ),
                    Command::StopForward(kind, port, tx) => {
                        let tag = if kind == "remote" {
                            2
                        } else if kind == "dynamic" {
                            1
                        } else {
                            0
                        };
                        if kind == "remote" {
                            self.remote.remove(&port);
                        } else {
                            self.listeners.remove(&port);
                        }
                        self.tunnels
                            .retain(|tunnel| !(tunnel.kind == tag && tunnel.port == port));
                        reply(tx, Ok(Value::Null));
                    }
                    Command::Record(path, tx) => reply(
                        tx,
                        (|| match path {
                            Some(path) => {
                                if self.recorder.is_some() {
                                    bail!("当前会话已在录制中");
                                }
                                let recorder =
                                    Recorder::create(&path, 100, 30, "Mochi_SSH 终端录制")?;
                                self.recorder = Some(recorder);
                                Ok(json!(path.to_string_lossy()))
                            }
                            None => {
                                if let Some(mut recorder) = self.recorder.take() {
                                    recorder.flush();
                                }
                                Ok(Value::Null)
                            }
                        })(),
                    ),
                    _ => unreachable!(),
                }
                session.set_blocking(false);
            }
        }
        Ok(())
    }
    fn pump(&mut self, session: &Session, inner: &Inner, id: &str) -> Result<()> {
        for listener in self.listeners.values() {
            // Opening a direct-tcpip channel is resumable on EAGAIN.
            for _ in 0..4 {
                match listener.listener.accept() {
                    Ok((socket, _)) => {
                        if self.tunnels.len() >= 64 {
                            let _ = socket.shutdown(Shutdown::Both);
                            continue;
                        }
                        if socket.set_nonblocking(true).is_ok() {
                            if listener.target.kind == "dynamic" {
                                self.tunnels
                                    .push(Tunnel::socks(socket, listener.target.local_port));
                            } else {
                                self.tunnels
                                    .push(Tunnel::new(socket, listener.target.clone()));
                            }
                        }
                    }
                    Err(e) if would_block(&e) => break,
                    Err(_) => break,
                }
            }
        }
        // 远程转发：接受服务器送来的 forwarded-tcpip 通道，接到本机目标端口。
        let remote_ports: Vec<u16> = self.remote.keys().copied().collect();
        for remote_port in remote_ports {
            let mut accepted = Vec::new();
            if let Some(entry) = self.remote.get_mut(&remote_port) {
                for _ in 0..4 {
                    match entry.listener.accept() {
                        Ok(channel) => accepted.push(channel),
                        Err(error) if again(&error) => break,
                        Err(error) => {
                            (inner.emit)(
                                json!({"type":"notice","message":format!("远程转发连接失败：{error}")}),
                            );
                            break;
                        }
                    }
                }
            }
            for mut channel in accepted {
                if self.tunnels.len() >= 64 {
                    let _ = channel.close();
                    continue;
                }
                let local_port = self
                    .remote
                    .get(&remote_port)
                    .map(|entry| entry.target.local_port)
                    .unwrap_or(0);
                let address = SocketAddr::from(([127, 0, 0, 1], local_port));
                match TcpStream::connect_timeout(&address, Duration::from_secs(3)) {
                    Ok(socket) => {
                        if socket.set_nonblocking(true).is_ok() {
                            self.tunnels.push(Tunnel::from_channel(
                                2,
                                remote_port,
                                channel,
                                socket,
                            ));
                        }
                    }
                    Err(error) => {
                        let _ = channel.close();
                        (inner.emit)(
                            json!({"type":"notice","message":format!("远程转发无法连接本机 127.0.0.1:{local_port}：{error}")}),
                        );
                    }
                }
            }
        }
        // libssh2 keeps channel-open state on the session, so channel creation
        // must finish before another tunnel or SFTP channel starts opening.
        let mut opening = false;
        let mut opening_timeout = false;
        self.tunnels.retain_mut(|t| {
            if t.channel.is_none() && opening {
                return true;
            }
            let result = t.pump(session);
            if t.channel.is_none() && t.open_started {
                opening = true;
                if t.opened.elapsed() > Duration::from_secs(30) {
                    opening_timeout = true;
                }
            }
            match result {
                Ok(done) => !done,
                Err(e) => {
                    (inner.emit)(json!({"type":"notice","message":format!("隧道连接结束：{e}")}));
                    false
                }
            }
        });
        if opening_timeout {
            bail!("创建隧道超时，SSH 会话已关闭");
        }
        let mut i = 0;
        while i < self.transfers.len() {
            match self.transfers[i].pump(inner, id) {
                Ok(false) => i += 1,
                result => {
                    let transfer = self.transfers.remove(i);
                    reply(transfer.reply.clone(), result.map(|_| Value::Null));
                }
            }
        }
        Ok(())
    }
}

fn looks_like_prompt(text: &str) -> bool {
    strip_terminal_controls(text)
        .rsplit(['\n', '\r'])
        .next()
        .map(str::trim_end)
        .is_some_and(|line| {
            line.ends_with('$')
                || line.ends_with('#')
                || line.ends_with('>')
                || line.ends_with('%')
                || line.ends_with('❯')
        })
}

fn strip_terminal_controls(text: &str) -> String {
    let mut chars = text.chars().peekable();
    let mut clean = String::new();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            clean.push(ch);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for control in chars.by_ref() {
                    if ('@'..='~').contains(&control) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(control) = chars.next() {
                    if control == '\x07' {
                        break;
                    }
                    if control == '\x1b' && chars.next() == Some('\\') {
                        break;
                    }
                }
            }
            Some(_) | None => {}
        }
    }
    clean
}

struct Transfer {
    upload: bool,
    remote: ssh2::File,
    local: File,
    temp: Option<tempfile::NamedTempFile>,
    destination: PathBuf,
    pending: Pending,
    transferred: u64,
    total: u64,
    eof: bool,
    reply: Reply,
    last_progress: Instant,
    last_activity: Instant,
}
// libssh2 splits SFTP I/O into 32 KiB requests. Give it a larger buffer so it
// can pipeline several requests per call instead of waiting on one RTT per
// chunk on high-latency links.
const TRANSFER_CHUNK_SIZE: usize = 256 * 1024;

impl Transfer {
    fn new(
        sftp: &Sftp,
        upload: bool,
        local: PathBuf,
        remote: String,
        reply: Reply,
    ) -> Result<Self> {
        let (remote, local_file, temp, total) = if upload {
            let file = File::open(&local)?;
            let total = file.metadata()?.len();
            (sftp.create(Path::new(&remote))?, file, None, total)
        } else {
            let mut remote = sftp.open(Path::new(&remote))?;
            let total = remote.stat()?.size.unwrap_or(0);
            let temp = tempfile::NamedTempFile::new_in(local.parent().context("无效的下载路径")?)?;
            let file = temp.reopen()?;
            (remote, file, Some(temp), total)
        };
        Ok(Self {
            upload,
            remote,
            local: local_file,
            temp,
            destination: local,
            pending: Pending::default(),
            transferred: 0,
            total,
            eof: false,
            reply,
            last_progress: Instant::now() - Duration::from_secs(1),
            last_activity: Instant::now(),
        })
    }
    fn pump(&mut self, inner: &Inner, id: &str) -> Result<bool> {
        let before = self.transferred;
        for _ in 0..16 {
            let mut bytes = [0; TRANSFER_CHUNK_SIZE];
            if self.upload {
                if self.pending.len() == 0 && !self.eof {
                    let n = self.local.read(&mut bytes)?;
                    if n == 0 {
                        self.eof = true;
                    } else {
                        self.pending.push(&bytes[..n]);
                    }
                }
                let old = self.pending.len();
                self.pending.write_to(&mut self.remote)?;
                self.transferred += (old - self.pending.len()) as u64;
            } else if !self.eof {
                match self.remote.read(&mut bytes) {
                    Ok(0) => self.eof = true,
                    Ok(n) => {
                        self.local.write_all(&bytes[..n])?;
                        self.transferred += n as u64;
                    }
                    Err(e) if would_block(&e) => break,
                    Err(e) => return Err(e.into()),
                }
            }
            if self.eof && self.pending.len() == 0 {
                match self.remote.close() {
                    Ok(()) => {}
                    Err(e) if again(&e) => break,
                    Err(e) => return Err(e.into()),
                }
                if let Some(temp) = self.temp.take() {
                    self.local.sync_all()?;
                    temp.persist(&self.destination)?;
                }
                self.progress(inner, id);
                return Ok(true);
            }
            if self.upload && self.pending.len() > 0 {
                break;
            }
        }
        if self.transferred != before {
            self.last_activity = Instant::now();
            if self.last_progress.elapsed() >= Duration::from_millis(100) {
                self.progress(inner, id);
            }
        }
        if self.last_activity.elapsed() > Duration::from_secs(30) {
            bail!("文件传输超时");
        }
        Ok(false)
    }
    fn progress(&mut self, inner: &Inner, id: &str) {
        self.last_progress = Instant::now();
        (inner.emit)(
            json!({"type":"transfer","id":id,"direction":if self.upload{"upload"}else{"download"},"transferred":self.transferred,"total":self.total}),
        );
    }
}
impl Drop for Transfer {
    fn drop(&mut self) {
        let _ = self
            .reply
            .try_send(Err("文件传输已结束或连接已断开".into()));
    }
}

fn short_id() -> String {
    Uuid::new_v4().to_string().chars().take(8).collect()
}

#[derive(PartialEq)]
enum SocksStage {
    Greeting,
    Request,
    Connecting,
    Ready,
    Closed,
}

struct Socks {
    stage: SocksStage,
    input: Vec<u8>,
    target: Option<(String, u16)>,
    opened: Instant,
}

enum SocksRequest {
    NeedMore,
    Invalid,
    Connect {
        consumed: usize,
        host: String,
        port: u16,
    },
}

fn parse_socks_request(buffer: &[u8]) -> SocksRequest {
    if buffer.len() < 4 {
        return SocksRequest::NeedMore;
    }
    if buffer[0] != 5 || buffer[2] != 0 {
        return SocksRequest::Invalid;
    }
    if buffer[1] != 1 {
        // 只支持 CONNECT
        return SocksRequest::Invalid;
    }
    let (host, end) = match buffer[3] {
        1 => {
            if buffer.len() < 10 {
                return SocksRequest::NeedMore;
            }
            let ip = std::net::Ipv4Addr::new(buffer[4], buffer[5], buffer[6], buffer[7]);
            (ip.to_string(), 8)
        }
        4 => {
            if buffer.len() < 22 {
                return SocksRequest::NeedMore;
            }
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&buffer[4..20]);
            (std::net::Ipv6Addr::from(octets).to_string(), 20)
        }
        3 => {
            if buffer.len() < 5 {
                return SocksRequest::NeedMore;
            }
            let len = buffer[4] as usize;
            if len == 0 {
                return SocksRequest::Invalid;
            }
            if buffer.len() < 5 + len + 2 {
                return SocksRequest::NeedMore;
            }
            match std::str::from_utf8(&buffer[5..5 + len]) {
                Ok(host)
                    if !host.is_empty()
                        && !host
                            .chars()
                            .any(|c| c.is_whitespace() || c.is_control()) =>
                {
                    (host.to_owned(), 5 + len)
                }
                _ => return SocksRequest::Invalid,
            }
        }
        _ => return SocksRequest::Invalid,
    };
    let port = u16::from_be_bytes([buffer[end], buffer[end + 1]]);
    if port == 0 {
        return SocksRequest::Invalid;
    }
    SocksRequest::Connect {
        consumed: end + 2,
        host,
        port,
    }
}

struct Tunnel {
    /// 0 本地转发，1 动态 SOCKS5，2 远程转发。
    kind: u8,
    port: u16,
    target: Option<(String, u16)>,
    socks: Option<Socks>,
    socket: TcpStream,
    channel: Option<Channel>,
    up: Pending,
    down: Pending,
    local_eof: bool,
    remote_eof: bool,
    sent_eof: bool,
    shutdown_write: bool,
    opened: Instant,
    open_started: bool,
}
impl Tunnel {
    fn new(socket: TcpStream, target: ForwardRequest) -> Self {
        Self {
            kind: 0,
            port: target.local_port,
            target: Some((target.remote_host, target.remote_port)),
            socks: None,
            socket,
            channel: None,
            up: Pending::default(),
            down: Pending::default(),
            local_eof: false,
            remote_eof: false,
            sent_eof: false,
            shutdown_write: false,
            opened: Instant::now(),
            open_started: false,
        }
    }
    fn socks(socket: TcpStream, port: u16) -> Self {
        Self {
            kind: 1,
            port,
            target: None,
            socks: Some(Socks {
                stage: SocksStage::Greeting,
                input: Vec::new(),
                target: None,
                opened: Instant::now(),
            }),
            socket,
            channel: None,
            up: Pending::default(),
            down: Pending::default(),
            local_eof: false,
            remote_eof: false,
            sent_eof: false,
            shutdown_write: false,
            opened: Instant::now(),
            open_started: false,
        }
    }
    /// 远程转发：服务器送入的通道连到本机服务。
    fn from_channel(kind: u8, port: u16, channel: Channel, socket: TcpStream) -> Self {
        Self {
            kind,
            port,
            target: None,
            socks: None,
            socket,
            channel: Some(channel),
            up: Pending::default(),
            down: Pending::default(),
            local_eof: false,
            remote_eof: false,
            sent_eof: false,
            shutdown_write: false,
            opened: Instant::now(),
            open_started: true,
        }
    }
    fn pump(&mut self, session: &Session) -> Result<bool> {
        if self.socks.is_some() && self.pump_socks(session)? {
            return Ok(true);
        }
        if self.channel.is_none() {
            let Some((host, port)) = self.target.clone() else {
                return Ok(false);
            };
            if !self.open_started {
                self.open_started = true;
                self.opened = Instant::now();
            }
            if self.opened.elapsed() > Duration::from_secs(30) {
                bail!("连接转发目标超时");
            }
            match session.channel_direct_tcpip(&host, port, None) {
                Ok(c) => self.channel = Some(c),
                Err(e) if again(&e) => {
                    return Ok(false);
                }
                Err(e) => return Err(e.into()),
            }
        }
        let channel = self.channel.as_mut().unwrap();
        let mut buffer = [0; 32768];
        if !self.local_eof && self.up.len() < 262144 {
            match self.socket.read(&mut buffer) {
                Ok(0) => self.local_eof = true,
                Ok(n) => self.up.push(&buffer[..n]),
                Err(e) if would_block(&e) => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.up.write_to(channel)?;
        if self.local_eof && self.up.len() == 0 && !self.sent_eof {
            match channel.send_eof() {
                Ok(()) => self.sent_eof = true,
                Err(e) if again(&e) => {}
                Err(e) => return Err(e.into()),
            }
        }
        if !self.remote_eof && self.down.len() < 262144 {
            match channel.read(&mut buffer) {
                Ok(0) => self.remote_eof = channel.eof(),
                Ok(n) => self.down.push(&buffer[..n]),
                Err(e) if would_block(&e) => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.down.write_to(&mut self.socket)?;
        if self.remote_eof && self.down.len() == 0 && !self.shutdown_write {
            let _ = self.socket.shutdown(Shutdown::Write);
            self.shutdown_write = true;
        }
        Ok(self.local_eof && self.remote_eof && self.up.len() == 0 && self.down.len() == 0)
    }
    /// SOCKS5（无认证 + CONNECT）握手；返回 true 表示连接应结束。
    fn pump_socks(&mut self, session: &Session) -> Result<bool> {
        let Some(mut socks) = self.socks.take() else {
            return Ok(false);
        };
        let mut finish = false;
        if !matches!(socks.stage, SocksStage::Ready | SocksStage::Closed)
            && socks.opened.elapsed() > Duration::from_secs(30)
        {
            socks.stage = SocksStage::Closed;
        }
        match socks.stage {
            SocksStage::Greeting => {
                let mut buffer = [0u8; 512];
                match self.socket.read(&mut buffer) {
                    Ok(0) => finish = true,
                    Ok(n) => socks.input.extend_from_slice(&buffer[..n]),
                    Err(e) if would_block(&e) => {}
                    Err(_) => finish = true,
                }
                if !finish && socks.input.len() >= 2 {
                    let count = socks.input[1] as usize;
                    if socks.input.len() >= 2 + count {
                        let acceptable =
                            socks.input[0] == 5 && socks.input[2..2 + count].contains(&0);
                        if acceptable {
                            self.down.push(&[5, 0]);
                            socks.input.drain(..2 + count);
                            socks.stage = SocksStage::Request;
                        } else {
                            self.down.push(&[5, 0xff]);
                            socks.stage = SocksStage::Closed;
                        }
                    }
                }
            }
            SocksStage::Request => {
                let mut buffer = [0u8; 512];
                match self.socket.read(&mut buffer) {
                    Ok(0) => finish = true,
                    Ok(n) => socks.input.extend_from_slice(&buffer[..n]),
                    Err(e) if would_block(&e) => {}
                    Err(_) => finish = true,
                }
                if !finish {
                    match parse_socks_request(&socks.input) {
                        SocksRequest::NeedMore => {}
                        SocksRequest::Invalid => {
                            self.down.push(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]);
                            socks.stage = SocksStage::Closed;
                        }
                        SocksRequest::Connect {
                            consumed,
                            host,
                            port,
                        } => {
                            socks.input.drain(..consumed);
                            socks.target = Some((host, port));
                            socks.opened = Instant::now();
                            socks.stage = SocksStage::Connecting;
                            self.open_started = true;
                            self.opened = Instant::now();
                        }
                    }
                }
            }
            SocksStage::Connecting => {
                let Some((host, port)) = socks.target.clone() else {
                    socks.stage = SocksStage::Closed;
                    self.socks = Some(socks);
                    return Ok(true);
                };
                match session.channel_direct_tcpip(&host, port, None) {
                    Ok(channel) => {
                        self.channel = Some(channel);
                        self.target = Some((host, port));
                        self.down.push(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
                        socks.stage = SocksStage::Ready;
                    }
                    Err(error) if again(&error) => {
                        if socks.opened.elapsed() > Duration::from_secs(15) {
                            self.down.push(&[5, 4, 0, 1, 0, 0, 0, 0, 0, 0]);
                            socks.stage = SocksStage::Closed;
                        }
                    }
                    Err(_) => {
                        self.down.push(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]);
                        socks.stage = SocksStage::Closed;
                    }
                }
            }
            SocksStage::Ready | SocksStage::Closed => {}
        }
        if socks.stage == SocksStage::Ready && !socks.input.is_empty() {
            // 客户端在握手后紧跟发送的数据，直接交给隧道。
            self.up.push(&socks.input);
            socks.input.clear();
        }
        if self.down.len() > 0 && self.down.write_to(&mut self.socket).is_err() {
            finish = true;
        }
        let closed = socks.stage == SocksStage::Closed;
        self.socks = Some(socks);
        Ok(finish || closed)
    }
}
impl Drop for Tunnel {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_targets_bypass_proxy_by_default() {
        for host in [
            "localhost",
            "nas.local",
            "printer.home.arpa",
            "127.0.0.1",
            "10.0.0.8",
            "172.20.1.5",
            "192.168.1.20",
            "169.254.10.2",
            "::1",
            "fd12::1",
            "fe80::1",
            "::ffff:192.168.1.4",
        ] {
            assert!(is_local_target(host), "expected local target: {host}");
        }
        for host in ["example.com", "8.8.8.8", "2001:4860:4860::8888"] {
            assert!(!is_local_target(host), "expected non-local target: {host}");
        }
    }

    #[test]
    fn socks5_proxy_connects_to_remote_hostname() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut greeting = [0; 3];
            stream.read_exact(&mut greeting).unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            stream.write_all(&[5, 0]).unwrap();

            let mut header = [0; 5];
            stream.read_exact(&mut header).unwrap();
            assert_eq!(&header[..4], &[5, 1, 0, 3]);
            let mut host_and_port = vec![0; header[4] as usize + 2];
            stream.read_exact(&mut host_and_port).unwrap();
            assert_eq!(&host_and_port[..11], b"example.com");
            assert_eq!(&host_and_port[11..], &[0, 22]);
            stream.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).unwrap();
        });
        let stream = TcpStream::connect(address).unwrap();
        socks5_connect(&stream, "example.com", 22).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn unicode_survives_arbitrary_packet_boundaries() {
        let expected = "hello，世界！🙂\x1b[31m";
        let mut decoder = Utf8Decoder::default();
        let mut actual = String::new();
        for byte in expected.as_bytes() {
            actual.push_str(&decoder.feed(&[*byte]));
        }
        actual.push_str(&decoder.finish());
        assert_eq!(actual, expected);
        assert_eq!(decoder.feed(&[255, b'a']), "\u{fffd}a");
        assert_eq!(decoder.feed(&[0xe4]), "");
        assert_eq!(decoder.finish(), "\u{fffd}");
    }

    #[test]
    fn recognizes_colored_shell_prompts() {
        for prompt in [
            "root@nas:~# ",
            "user@host:~$ ",
            "\x1b[32muser@host:~%\x1b[0m ",
            "\x1b]0;host title\x07user@host ~ ❯ ",
        ] {
            assert!(
                looks_like_prompt(prompt),
                "prompt not recognized: {prompt:?}"
            );
        }
        assert!(!looks_like_prompt("download 100% complete"));
    }

    #[test]
    fn parses_socks5_connect_requests() {
        // IPv4 1.2.3.4:443
        let ipv4 = [5, 1, 0, 1, 1, 2, 3, 4, 1, 187];
        match parse_socks_request(&ipv4) {
            SocksRequest::Connect { consumed, host, port } => {
                assert_eq!(consumed, 10);
                assert_eq!(host, "1.2.3.4");
                assert_eq!(port, 443);
            }
            _ => panic!("expected ipv4 connect"),
        }
        // 域名 example.com:22
        let mut domain = vec![5, 1, 0, 3, 11];
        domain.extend_from_slice(b"example.com");
        domain.extend_from_slice(&22u16.to_be_bytes());
        assert!(matches!(
            parse_socks_request(&domain),
            SocksRequest::Connect { consumed: 18, ref host, port: 22 } if host == "example.com"
        ));
        assert!(matches!(parse_socks_request(&domain[..5]), SocksRequest::NeedMore));
        assert!(matches!(parse_socks_request(&[5, 1, 0, 9]), SocksRequest::Invalid));
        assert!(matches!(parse_socks_request(&[5, 2, 0, 1]), SocksRequest::Invalid));
        assert!(matches!(parse_socks_request(&[4, 1, 0, 1]), SocksRequest::Invalid));
        let zero_port = [5, 1, 0, 1, 1, 2, 3, 4, 0, 0];
        assert!(matches!(parse_socks_request(&zero_port), SocksRequest::Invalid));
    }
}
