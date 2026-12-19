//! 纯 Rust egui 桌面应用：状态、事件分发、会话管理和背景任务处理。
use crate::backend::{self, LocalPty, Task};
use crate::terminal::TerminalView;
use crate::theme::{self, Palette, ThemeKind};
use crossbeam_channel::{unbounded, Receiver, Sender};
use eframe::egui;
use mochi_ssh_core::agent::AgentService;
use mochi_ssh_core::model::ForwardRequest;
use mochi_ssh_core::ssh_config::SshHostConfig;
use mochi_ssh_core::{
    data_directory, ChatService, Interaction, MonitorCache, Prompt, Settings, Snippet, SshService,
    Store, TerminalSize,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

pub enum InteractionRequest {
    Confirm {
        host: String,
        fingerprint: String,
        reply: Sender<bool>,
    },
    Keyboard {
        session: String,
        name: String,
        instructions: String,
        prompts: Vec<Prompt>,
        reply: Sender<Option<Vec<String>>>,
    },
}

struct GuiInteraction {
    tx: Sender<InteractionRequest>,
}

impl Interaction for GuiInteraction {
    fn confirm_host(
        &self,
        host: &str,
        fingerprint: &str,
        cancelled: &AtomicBool,
    ) -> anyhow::Result<bool> {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let (tx, rx) = crossbeam_channel::bounded(1);
        let _ = self.tx.send(InteractionRequest::Confirm {
            host: host.to_owned(),
            fingerprint: fingerprint.to_owned(),
            reply: tx,
        });
        Ok(rx.recv_timeout(Duration::from_secs(120)).unwrap_or(false))
    }
    fn keyboard(
        &self,
        id: &str,
        name: &str,
        instructions: &str,
        prompts: Vec<Prompt>,
        cancelled: &AtomicBool,
    ) -> anyhow::Result<Option<Vec<String>>> {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let (tx, rx) = crossbeam_channel::bounded(1);
        let _ = self.tx.send(InteractionRequest::Keyboard {
            session: id.to_owned(),
            name: name.to_owned(),
            instructions: instructions.to_owned(),
            prompts,
            reply: tx,
        });
        Ok(rx.recv_timeout(Duration::from_secs(120)).unwrap_or(None))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TabStatus {
    Connecting,
    Connected,
    Closed,
    Error,
    Reconnecting,
}

impl TabStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Connecting => "正在连接",
            Self::Connected => "已连接",
            Self::Closed => "已断开",
            Self::Error => "连接失败",
            Self::Reconnecting => "等待重连",
        }
    }
}

pub struct Tab {
    pub id: String,
    pub profile: Value,
    pub title: String,
    pub status: TabStatus,
    pub terminal: TerminalView,
    pub forwards: Vec<Value>,
    pub pending_credential: String,
    pub credential: String,
    pub manual: bool,
    pub reconnect_at: Option<Instant>,
    pub reconnect_attempt: u32,
    pub reconnect_failures: u32,
    pub auto_unavailable: bool,
    pub recording: Option<String>,
    pub local: Option<LocalPty>,
    pub status_message: String,
    pub agent_last_cr: bool,
    pub line_buffer: String,
}

impl Tab {
    pub fn is_local(&self) -> bool {
        self.local.is_some()
    }
}

#[derive(Clone)]
pub struct AiMessage {
    pub role: String,
    pub text: String,
    pub result: Option<Value>,
    pub command: String,
    pub approval: String,
}

pub struct AiChat {
    pub messages: Vec<AiMessage>,
    pub draft: String,
    pub context: String,
    pub mode: String,
    pub pending: Option<Value>,
    pub busy: bool,
    pub status: String,
    pub skills: Vec<String>,
    pub model: String,
}

impl Default for AiChat {
    fn default() -> Self {
        Self::new()
    }
}

impl AiChat {
    pub fn new() -> Self {
        Self {
            messages: Vec::new(),
            draft: String::new(),
            context: String::new(),
            mode: "chat".into(),
            pending: None,
            busy: false,
            status: String::new(),
            skills: Vec::new(),
            model: String::new(),
        }
    }
}

#[derive(Clone)]
pub struct RoomMessage {
    pub kind: String,
    pub name: String,
    pub text: String,
    pub warn: bool,
    pub own: bool,
}

pub struct RoomUi {
    pub status: Value,
    pub messages: Vec<RoomMessage>,
    pub files: Vec<Value>,
    pub output: String,
    pub mode: String,
    pub input: String,
}

impl Default for RoomUi {
    fn default() -> Self {
        Self {
            status: json!({"role":"idle","members":[],"files":[],"allowUpload":true}),
            messages: Vec::new(),
            files: Vec::new(),
            output: String::new(),
            mode: "chat".into(),
            input: String::new(),
        }
    }
}

pub struct FileView {
    pub path: String,
    pub entries: Vec<Value>,
}

pub struct MonitorUi {
    pub in_flight: bool,
    pub last_poll: Instant,
    pub snapshot: Option<Value>,
    pub cpu: Vec<f32>,
    pub mem: Vec<f32>,
    pub rx: Vec<f32>,
    pub tx: Vec<f32>,
    pub error: String,
}

impl MonitorUi {
    pub fn new() -> Self {
        Self {
            in_flight: false,
            last_poll: Instant::now() - Duration::from_secs(5),
            snapshot: None,
            cpu: Vec::new(),
            mem: Vec::new(),
            rx: Vec::new(),
            tx: Vec::new(),
            error: String::new(),
        }
    }
}

// ---------- 对话框状态 ----------

pub struct ConnectionForm {
    pub editing: Option<String>,
    pub original: Value,
    pub name: String,
    pub host: String,
    pub port: String,
    pub username: String,
    pub auth: String,
    pub key_path: String,
    pub secret: String,
    pub group: String,
    pub color: String,
    pub terminal_type: String,
    pub remember: bool,
    pub jump: Vec<String>,
    pub error: String,
    pub generate_open: bool,
    pub gen_passphrase: String,
    pub gen_comment: String,
    pub gen_error: String,
    pub gen_result: Option<(String, String)>,
}

impl ConnectionForm {
    pub fn from_profile(profile: &Value) -> Self {
        let editing = profile["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        Self {
            editing,
            original: profile.clone(),
            name: profile["name"].as_str().unwrap_or_default().to_owned(),
            host: profile["host"].as_str().unwrap_or_default().to_owned(),
            port: profile["port"].as_u64().map(|p| p.to_string()).unwrap_or_else(|| "22".into()),
            username: profile["username"].as_str().unwrap_or_default().to_owned(),
            auth: profile["auth"].as_str().unwrap_or("password").to_owned(),
            key_path: profile["keyPath"].as_str().unwrap_or_default().to_owned(),
            secret: profile["secret"].as_str().unwrap_or_default().to_owned(),
            group: profile["group"].as_str().unwrap_or("我的服务器").to_owned(),
            color: profile["color"].as_str().unwrap_or("pink").to_owned(),
            terminal_type: profile["terminalType"].as_str().unwrap_or("xterm-256color").to_owned(),
            remember: profile["remember"].as_bool().unwrap_or(editing.is_none()),
            jump: profile["jump"].as_array().map(|items| items.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default(),
            error: String::new(),
            generate_open: false,
            gen_passphrase: String::new(),
            gen_comment: String::new(),
            gen_error: String::new(),
            gen_result: None,
        }
    }
}

pub struct LoginForm {
    pub profile: Value,
    pub secret: String,
    pub error: String,
}

pub struct KeyboardForm {
    pub name: String,
    pub instructions: String,
    pub prompts: Vec<Prompt>,
    pub answers: Vec<String>,
}

pub struct ForwardingForm {
    pub kind: String,
    pub local_port: String,
    pub remote_host: String,
    pub remote_port: String,
    pub bind_host: String,
    pub error: String,
}

pub struct SnippetsForm {
    pub name: String,
    pub command: String,
    pub error: String,
}

pub struct SettingsForm {
    pub theme: String,
    pub font_size: f32,
    pub auto_reconnect: bool,
    pub mcp_allow_write: bool,
    pub proxy_type: String,
    pub proxy_host: String,
    pub proxy_port: String,
}

pub struct AgentConfigForm {
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub remember: bool,
    pub clear_key: bool,
    pub models: Vec<String>,
    pub skills: Vec<(String, String)>,
    pub selected_model: String,
    pub fetching: bool,
    pub status: String,
    pub error: String,
}

pub struct HistoryForm {
    pub filter: String,
}

pub struct ReplayState {
    pub name: String,
    pub view: TerminalView,
    pub events: Vec<(f64, String)>,
    pub index: usize,
    pub playing: bool,
    pub speed: f64,
    pub anchor_time: f64,
    pub anchor_at: Option<Instant>,
    pub status: String,
}

pub struct SshConfigImportForm {
    pub path: String,
    pub hosts: Vec<SshHostConfig>,
    pub selected: Vec<bool>,
    pub error: String,
}

pub struct KeygenForm {
    pub passphrase: String,
    pub comment: String,
    pub error: String,
}

pub struct BatchForm {
    pub command: String,
    pub selected: HashMap<String, bool>,
    pub results: Vec<(String, Result<Value, String>)>,
    pub running: bool,
    pub error: String,
    pub summary: String,
}

pub struct EditorState {
    pub tab_id: String,
    pub path: String,
    pub name: String,
    pub text: String,
    pub saved: String,
    pub mtime: u64,
    pub size: u64,
    pub message: String,
    pub error: String,
    pub conflict: bool,
}

pub struct FolderPlan {
    pub tab_id: String,
    pub local_root: PathBuf,
    pub root_name: String,
    pub remote_base: String,
    pub files: Vec<(String, bool)>,
}

pub struct ToolsForm {
    pub tcp_host: String,
    pub tcp_port: String,
    pub tcp_result: String,
    pub http_method: String,
    pub http_url: String,
    pub http_headers: String,
    pub http_body: String,
    pub http_result: String,
    pub browser_url: String,
    pub tunnel_remote_host: String,
    pub tunnel_remote_port: String,
    pub tunnel_local_port: String,
    pub tunnel_path: String,
    pub tunnel_scheme: String,
    pub tunnel_error: String,
    pub running: bool,
}

impl Default for ToolsForm {
    fn default() -> Self {
        Self {
            tcp_host: "127.0.0.1".into(),
            tcp_port: "8080".into(),
            tcp_result: "尚未检测".into(),
            http_method: "GET".into(),
            http_url: String::new(),
            http_headers: "{}".into(),
            http_body: String::new(),
            http_result: "尚未请求".into(),
            browser_url: String::new(),
            tunnel_remote_host: "127.0.0.1".into(),
            tunnel_remote_port: String::new(),
            tunnel_local_port: "18080".into(),
            tunnel_path: "/".into(),
            tunnel_scheme: "http".into(),
            tunnel_error: String::new(),
            running: false,
        }
    }
}

pub enum Dialog {
    Connection(ConnectionForm),
    Login(LoginForm),
    Keyboard(KeyboardForm),
    Forwarding(ForwardingForm),
    Snippets(SnippetsForm),
    Settings(SettingsForm),
    AgentConfig(AgentConfigForm),
    History(HistoryForm),
    Recordings(Vec<Value>),
    Replay(ReplayState),
    SshConfigImport(SshConfigImportForm),
    KnownHosts(Vec<(String, String)>),
    Keygen(KeygenForm),
    KeygenResult { path: String, public_key: String },
    McpGuide,
    Batch(BatchForm),
    Editor(EditorState),
    FolderUpload(FolderPlan),
    Tools(ToolsForm),
}

pub struct MochiApp {
    pub store: Arc<Mutex<Store>>,
    pub ssh: Arc<SshService>,
    pub agent: Arc<AgentService>,
    pub monitor: Arc<MonitorCache>,
    pub events_tx: Sender<Value>,
    pub events_rx: Receiver<Value>,
    pub chat_tx: Sender<Value>,
    pub chat_rx: Receiver<Value>,
    pub interaction_rx: Receiver<InteractionRequest>,
    pub tasks_tx: Sender<Task>,
    pub task_rx: Receiver<Task>,
    pub ctx: egui::Context,
    pub theme: ThemeKind,
    pub palette: Palette,
    pub profiles: Vec<Value>,
    pub settings: Settings,
    pub snippets: Vec<Snippet>,
    pub history: Vec<String>,
    pub encryption_available: bool,
    pub legacy_credentials: bool,
    pub tabs: Vec<Tab>,
    pub active: Option<String>,
    pub sidebar_search: String,
    pub show_sidebar: bool,
    pub files_open: bool,
    pub files: HashMap<String, FileView>,
    pub monitor_ui: HashMap<String, MonitorUi>,
    pub show_monitor: bool,
    pub ai_open: bool,
    pub ai: HashMap<String, AiChat>,
    pub chat_open: bool,
    pub rooms: HashMap<String, RoomUi>,
    pub chats: HashMap<String, Arc<ChatService>>,
    pub broadcast: bool,
    pub dialog: Option<Dialog>,
    pub keyboard_reply: Option<Sender<Option<Vec<String>>>>,
    pub toasts: Vec<(String, Instant)>,
    pub status_text: String,
    pub last_history_save: Instant,
    pub pending_history: Vec<String>,
    pub guest_room: Option<String>,
    pub chat_host_port: String,
    pub chat_host_name: String,
    pub chat_join_address: String,
    pub chat_join_port: String,
    pub chat_join_name: String,
}

impl MochiApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_fonts(&cc.egui_ctx);
        let ctx = cc.egui_ctx.clone();
        let (events_tx, events_rx) = unbounded::<Value>();
        let (chat_tx, chat_rx) = unbounded::<Value>();
        let (interaction_tx, interaction_rx) = unbounded::<InteractionRequest>();
        let (tasks_tx, task_rx) = unbounded::<Task>();
        let directory = data_directory().unwrap_or_else(|_| PathBuf::from("data"));
        let store = match Store::open(&directory) {
            Ok(store) => Arc::new(Mutex::new(store)),
            Err(error) => {
                eprintln!("Mochi_SSH 配置加载失败：{error:#}");
                std::process::exit(1);
            }
        };
        let ssh_sink = {
            let tx = events_tx.clone();
            let ctx = ctx.clone();
            Arc::new(move |event: Value| {
                let _ = tx.send(event);
                ctx.request_repaint();
            })
        };
        let ssh = Arc::new(SshService::new(
            store.clone(),
            ssh_sink,
            Arc::new(GuiInteraction {
                tx: interaction_tx,
            }),
        ));
        let agent = match AgentService::new(store.clone(), ssh.clone()) {
            Ok(agent) => Arc::new(agent),
            Err(error) => {
                eprintln!("Mochi_SSH 初始化失败：{error:#}");
                std::process::exit(1);
            }
        };
        let mut app = Self {
            store,
            ssh,
            agent,
            monitor: Arc::new(MonitorCache::default()),
            events_tx,
            events_rx,
            chat_tx,
            chat_rx,
            interaction_rx,
            tasks_tx,
            task_rx,
            ctx: ctx.clone(),
            theme: ThemeKind::Mochi,
            palette: theme::palette(ThemeKind::Mochi),
            profiles: Vec::new(),
            settings: Settings::default(),
            snippets: Vec::new(),
            history: Vec::new(),
            encryption_available: false,
            legacy_credentials: false,
            tabs: Vec::new(),
            active: None,
            sidebar_search: String::new(),
            show_sidebar: true,
            files_open: false,
            files: HashMap::new(),
            monitor_ui: HashMap::new(),
            show_monitor: false,
            ai_open: false,
            ai: HashMap::new(),
            chat_open: false,
            rooms: HashMap::new(),
            chats: HashMap::new(),
            broadcast: false,
            dialog: None,
            keyboard_reply: None,
            toasts: Vec::new(),
            status_text: "准备就绪".into(),
            last_history_save: Instant::now(),
            pending_history: Vec::new(),
            guest_room: None,
            chat_host_port: "45873".into(),
            chat_host_name: String::new(),
            chat_join_address: String::new(),
            chat_join_port: "45873".into(),
            chat_join_name: String::new(),
        };
        app.reload_state();
        if app.legacy_credentials {
            app.toast("已读取旧版连接配置。旧版加密密码需要重新输入并保存，之后由系统凭据服务保管。");
        }
        app
    }

    pub fn reload_state(&mut self) {
        let state = self.store.lock().unwrap().public_state();
        self.profiles = state["profiles"].as_array().cloned().unwrap_or_default();
        self.settings = serde_json::from_value::<Settings>(state["settings"].clone()).unwrap_or_default();
        self.snippets = serde_json::from_value::<Vec<Snippet>>(state["snippets"].clone()).unwrap_or_default();
        self.history = state["history"]
            .as_array()
            .map(|items| items.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        self.encryption_available = state["encryptionAvailable"].as_bool().unwrap_or(false);
        self.legacy_credentials = state["legacyCredentials"].as_bool().unwrap_or(false);
        self.theme = ThemeKind::from_id(&self.settings.theme);
        self.palette = theme::palette(self.theme);
        theme::apply(&self.ctx, self.theme);
    }

    pub fn toast(&mut self, text: impl Into<String>) {
        let text = text.into();
        if text.is_empty() {
            return;
        }
        self.toasts.push((text, Instant::now() + Duration::from_secs(5)));
        if self.toasts.len() > 4 {
            self.toasts.remove(0);
        }
    }

    pub fn tab_index(&self, id: &str) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.id == id)
    }

    pub fn active_index(&self) -> Option<usize> {
        let id = self.active.as_deref()?;
        self.tab_index(id)
    }

    pub fn active_tab(&self) -> Option<&Tab> {
        self.active_index().map(|index| &self.tabs[index])
    }

    pub fn active_session_id(&self) -> Option<String> {
        let index = self.active_index()?;
        let tab = &self.tabs[index];
        if tab.status == TabStatus::Connected && !tab.is_local() {
            Some(tab.id.clone())
        } else {
            None
        }
    }

    // ---------- 会话操作 ----------

    pub fn connect_profile(&mut self, profile: &Value) {
        if profile["auth"] == "agent" || profile["hasSecret"] == true {
            self.open_tab(profile.clone(), String::new());
        } else {
            self.dialog = Some(Dialog::Login(LoginForm {
                profile: profile.clone(),
                secret: String::new(),
                error: String::new(),
            }));
        }
    }

    pub fn open_tab(&mut self, profile: Value, secret: String) {
        let has_secret = profile["hasSecret"].as_bool().unwrap_or(false);
        let pending_credential = if !secret.is_empty() && !has_secret {
            secret.clone()
        } else {
            String::new()
        };
        let title = profile["name"].as_str().unwrap_or("会话").to_owned();
        match self.ssh.connect(&profile, secret.clone(), TerminalSize::default()) {
            Ok(id) => {
                self.tabs.push(Tab {
                    id: id.clone(),
                    profile,
                    title,
                    status: TabStatus::Connecting,
                    terminal: TerminalView::new(100, 30),
                    forwards: Vec::new(),
                    pending_credential,
                    credential: secret,
                    manual: false,
                    reconnect_at: None,
                    reconnect_attempt: 0,
                    reconnect_failures: 0,
                    auto_unavailable: false,
                    recording: None,
                    local: None,
                    status_message: String::new(),
                    agent_last_cr: false,
                    line_buffer: String::new(),
                });
                self.active = Some(id);
            }
            Err(error) => self.toast(format!("无法连接：{error:#}")),
        }
    }

    pub fn open_local_tab(&mut self) {
        match LocalPty::spawn(self.ctx.clone(), self.events_tx.clone(), 100, 30) {
            Ok((id, pty)) => {
                self.tabs.push(Tab {
                    id: id.clone(),
                    profile: json!({"name":"本地终端","host":"","username":"","port":0,"forwards":[]}),
                    title: "本地终端".into(),
                    status: TabStatus::Connecting,
                    terminal: TerminalView::new(100, 30),
                    forwards: Vec::new(),
                    pending_credential: String::new(),
                    credential: String::new(),
                    manual: false,
                    reconnect_at: None,
                    reconnect_attempt: 0,
                    reconnect_failures: 0,
                    auto_unavailable: false,
                    recording: None,
                    local: Some(pty),
                    status_message: String::new(),
                    agent_last_cr: false,
                    line_buffer: String::new(),
                });
                self.active = Some(id);
            }
            Err(error) => self.toast(format!("无法打开本地终端：{error:#}")),
        }
    }

    pub fn manual_disconnect(&mut self, id: &str) {
        let Some(index) = self.tab_index(id) else {
            return;
        };
        self.tabs[index].manual = true;
        self.tabs[index].reconnect_at = None;
        self.tabs[index].forwards.clear();
        self.tabs[index].status = TabStatus::Closed;
        if let Some(pty) = &self.tabs[index].local {
            pty.close();
        } else {
            self.ssh.disconnect(id);
        }
    }

    pub fn close_tab(&mut self, id: &str) {
        let Some(index) = self.tab_index(id) else {
            return;
        };
        self.tabs[index].manual = true;
        self.tabs[index].reconnect_at = None;
        if let Some(pty) = self.tabs[index].local.take() {
            pty.close();
        } else {
            self.ssh.disconnect(id);
            self.agent.forget(id);
        }
        self.chats.remove(id);
        self.rooms.remove(id);
        self.ai.remove(id);
        self.monitor_ui.remove(id);
        self.files.remove(id);
        self.monitor.forget(id);
        self.tabs.remove(index);
        if self.active.as_deref() == Some(id) {
            self.active = self.tabs.last().map(|tab| tab.id.clone());
        }
    }

    pub fn reconnect_now(&mut self, index: usize) {
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        if tab.is_local() {
            return;
        }
        let profile = tab.profile.clone();
        let credential = tab.credential.clone();
        if credential.is_empty()
            && !profile["hasSecret"].as_bool().unwrap_or(false)
            && !matches!(profile["auth"].as_str(), Some("agent") | Some("key"))
        {
            self.toast("请重新输入密码后再连接");
            self.dialog = Some(Dialog::Login(LoginForm {
                profile,
                secret: String::new(),
                error: String::new(),
            }));
            return;
        }
        let old_id = self.tabs[index].id.clone();
        self.ssh.disconnect(&old_id);
        self.chats.remove(&old_id);
        self.tabs[index].manual = false;
        self.tabs[index].auto_unavailable = false;
        self.tabs[index].reconnect_failures = 0;
        self.tabs[index].reconnect_attempt = 0;
        self.tabs[index].reconnect_at = None;
        let size = TerminalSize {
            cols: self.tabs[index].terminal.cols as u32,
            rows: self.tabs[index].terminal.rows as u32,
        };
        match self.ssh.connect(&profile, credential, size) {
            Ok(new_id) => {
                self.tabs[index].id = new_id.clone();
                self.tabs[index].status = TabStatus::Connecting;
                self.tabs[index].status_message.clear();
                if self.active.as_deref() == Some(old_id.as_str()) {
                    self.active = Some(new_id);
                }
            }
            Err(error) => self.toast(format!("重连失败：{error:#}")),
        }
    }

    pub fn can_reconnect(&self, tab: &Tab) -> bool {
        if tab.is_local() || tab.manual || tab.auto_unavailable {
            return false;
        }
        if !self.settings.auto_reconnect {
            return false;
        }
        if !tab.credential.is_empty() || tab.profile["hasSecret"].as_bool().unwrap_or(false) {
            return true;
        }
        matches!(tab.profile["auth"].as_str(), Some("agent") | Some("key"))
    }

    pub fn maybe_schedule_reconnect(&mut self, index: usize) {
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        if tab.reconnect_at.is_some() || !self.can_reconnect(tab) {
            return;
        }
        if tab.reconnect_failures >= 3 {
            self.tabs[index].status = TabStatus::Error;
            self.tabs[index].auto_unavailable = true;
            self.toast("自动重连多次失败，已停止，请手动重新连接");
            return;
        }
        let delays = [2u64, 4, 8, 16, 30];
        let delay = delays[(self.tabs[index].reconnect_attempt as usize).min(delays.len() - 1)];
        self.tabs[index].reconnect_attempt += 1;
        self.tabs[index].reconnect_failures += 1;
        self.tabs[index].reconnect_at = Some(Instant::now() + Duration::from_secs(delay));
        self.tabs[index].status = TabStatus::Reconnecting;
        self.tabs[index].status_message = format!(
            "{delay} 秒后重连（第 {} 次）",
            self.tabs[index].reconnect_attempt
        );
    }

    fn process_due_reconnects(&mut self) {
        let due: Vec<usize> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| tab.reconnect_at.is_some_and(|at| at <= Instant::now()))
            .map(|(index, _)| index)
            .collect();
        for index in due {
            self.tabs[index].reconnect_at = None;
            if self.tabs[index].status == TabStatus::Connected || !self.can_reconnect(&self.tabs[index]) {
                continue;
            }
            let profile = self.tabs[index].profile.clone();
            let credential = self.tabs[index].credential.clone();
            let size = TerminalSize {
                cols: self.tabs[index].terminal.cols as u32,
                rows: self.tabs[index].terminal.rows as u32,
            };
            match self.ssh.connect(&profile, credential, size) {
                Ok(new_id) => {
                    let old_id = std::mem::replace(&mut self.tabs[index].id, new_id.clone());
                    self.tabs[index].status = TabStatus::Connecting;
                    self.tabs[index].status_message.clear();
                    self.tabs[index].agent_last_cr = false;
                    if self.active.as_deref() == Some(old_id.as_str()) {
                        self.active = Some(new_id);
                    }
                }
                Err(error) => {
                    self.tabs[index].status_message = format!("{error:#}");
                    self.maybe_schedule_reconnect(index);
                }
            }
        }
    }

    pub fn start_saved_forwards(&mut self, session_id: &str) {
        let Some(index) = self.tab_index(session_id) else {
            return;
        };
        let saved = self.tabs[index].profile["forwards"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut started = Vec::new();
        let mut errors = Vec::new();
        for value in saved {
            match ForwardRequest::validate(&value) {
                Ok(request) => match self.ssh.forward(session_id, request) {
                    Ok(result) => started.push(result),
                    Err(error) => errors.push(format!("{error:#}")),
                },
                Err(error) => errors.push(format!("{error:#}")),
            }
        }
        if let Some(tab) = self.tabs.get_mut(index) {
            for value in started {
                tab.forwards.push(value);
            }
        }
        if let Some(error) = errors.first() {
            self.toast(format!("自动启动转发失败：{error}"));
        }
    }

    pub fn remember_command(&mut self, command: &str) {
        let command = command.trim();
        if command.is_empty() || command.len() > 2000 {
            return;
        }
        if self.history.first().map(String::as_str) == Some(command) {
            return;
        }
        self.history.retain(|item| item != command);
        self.history.insert(0, command.to_owned());
        self.history.truncate(500);
        self.pending_history = self.history.clone();
        self.last_history_save = Instant::now();
    }

    fn process_history_save(&mut self) {
        if self.pending_history.is_empty() || self.last_history_save.elapsed() < Duration::from_millis(800) {
            return;
        }
        let history = std::mem::take(&mut self.pending_history);
        let _ = self.store.lock().unwrap().save_history(&json!(history));
    }

    // ---------- 聊天室 ----------

    pub fn chat_for(&mut self, session: &str) -> Arc<ChatService> {
        if let Some(service) = self.chats.get(session) {
            return service.clone();
        }
        let tx = self.chat_tx.clone();
        let ctx = self.ctx.clone();
        let key = session.to_owned();
        let service = Arc::new(ChatService::new(Arc::new(move |mut event: Value| {
            if let Value::Object(ref mut map) = event {
                map.insert("session".into(), json!(key));
            }
            let _ = tx.send(event);
            ctx.request_repaint();
        })));
        let ssh = self.ssh.clone();
        let target = session.to_owned();
        service.set_command_handler(Arc::new(move |command: &str| -> anyhow::Result<()> {
            ssh.input(&target, &format!("{command}\r"))
        }));
        self.chats.insert(session.to_owned(), service.clone());
        service
    }

    // ---------- 事件与任务 ----------

    fn drain_events(&mut self) {
        while let Ok(event) = self.events_rx.try_recv() {
            self.handle_event(event);
        }
        while let Ok(event) = self.chat_rx.try_recv() {
            self.handle_chat_event(event);
        }
        let mut interactions = Vec::new();
        while let Ok(request) = self.interaction_rx.try_recv() {
            interactions.push(request);
        }
        for request in interactions {
            self.handle_interaction(request);
        }
        while let Ok(task) = self.task_rx.try_recv() {
            self.handle_task(task);
        }
    }

    fn handle_interaction(&mut self, request: InteractionRequest) {
        match request {
            InteractionRequest::Confirm {
                host,
                fingerprint,
                reply,
            } => {
                let ok = backend::confirm(
                    "确认服务器身份",
                    &format!(
                        "首次连接 {host}\n\n请与服务器管理员提供的 SHA256 指纹核对：\n\n{fingerprint}\n\n确认后将保存指纹，后续变化会阻止连接。是否信任并连接？"
                    ),
                );
                let _ = reply.send(ok);
                if ok {
                    self.toast("已信任服务器指纹");
                }
            }
            InteractionRequest::Keyboard {
                session: _,
                name,
                instructions,
                prompts,
                reply,
            } => {
                self.keyboard_reply = Some(reply);
                self.dialog = Some(Dialog::Keyboard(KeyboardForm {
                    name,
                    instructions,
                    answers: vec![String::new(); prompts.len()],
                    prompts,
                }));
            }
        }
    }

    fn handle_event(&mut self, event: Value) {
        let kind = event["type"].as_str().unwrap_or_default().to_owned();
        let id = event["id"].as_str().unwrap_or_default().to_owned();
        match kind.as_str() {
            "notice" => self.toast(event["message"].as_str().unwrap_or_default()),
            "keyboard" => {
                let prompts: Vec<Prompt> = event["prompts"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .map(|p| Prompt {
                                prompt: p["prompt"].as_str().unwrap_or_default().to_owned(),
                                echo: p["echo"].as_bool().unwrap_or(false),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                self.dialog = Some(Dialog::Keyboard(KeyboardForm {
                    name: event["name"].as_str().unwrap_or_default().to_owned(),
                    instructions: event["instructions"].as_str().unwrap_or_default().to_owned(),
                    answers: vec![String::new(); prompts.len()],
                    prompts,
                }));
            }
            "transfer" => {
                let direction = if event["direction"] == "upload" { "上传" } else { "下载" };
                self.status_text = format!(
                    "{direction}中 · {} / {}",
                    format_size(event["transferred"].as_u64().unwrap_or(0)),
                    format_size(event["total"].as_u64().unwrap_or(0))
                );
            }
            "data" => {
                if let Some(index) = self.tab_index(&id) {
                    if let Some(data) = event["data"].as_str() {
                        self.tabs[index].terminal.process(data);
                    }
                    let share = self
                        .rooms
                        .get(&id)
                        .map(|room| room.status["role"] == "host" && room.status["sharing"] == true)
                        .unwrap_or(false);
                    if share {
                        if let (Some(service), Some(data)) = (
                            self.chats.get(&id).cloned(),
                            event["data"].as_str(),
                        ) {
                            let _ = service.output(data);
                        }
                    }
                }
            }
            "connected" => {
                let Some(index) = self.tab_index(&id) else {
                    return;
                };
                self.tabs[index].status = TabStatus::Connected;
                self.tabs[index].reconnect_attempt = 0;
                self.tabs[index].reconnect_failures = 0;
                self.tabs[index].auto_unavailable = false;
                self.tabs[index].reconnect_at = None;
                self.tabs[index].status_message.clear();
                let size = TerminalSize {
                    cols: self.tabs[index].terminal.cols as u32,
                    rows: self.tabs[index].terminal.rows as u32,
                };
                let local = self.tabs[index].is_local();
                if !local {
                    let _ = self.ssh.resize(&id, size);
                }
                let pending = std::mem::take(&mut self.tabs[index].pending_credential);
                if !local && !pending.is_empty() {
                    let mut input = self.tabs[index].profile.clone();
                    input["remember"] = json!(true);
                    input["secret"] = json!(pending);
                    match self.store.lock().unwrap().put_profile(&input) {
                        Ok(saved) => {
                            if let Some(tab) = self.tabs.get_mut(index) {
                                if let Ok(mut value) = serde_json::to_value(&saved) {
                                    value["hasSecret"] = json!(true);
                                    tab.profile = value;
                                }
                            }
                            self.reload_state();
                            self.toast("已连接，登录凭据已保存到系统凭据服务");
                        }
                        Err(error) => self.toast(format!("已连接，但凭据未能保存：{error:#}")),
                    }
                }
                if !local {
                    self.start_saved_forwards(&id);
                }
            }
            "error" => {
                let message = event["message"].as_str().unwrap_or("连接失败").to_owned();
                let Some(index) = self.tab_index(&id) else {
                    self.toast(format!("连接失败：{message}"));
                    return;
                };
                self.tabs[index].status = TabStatus::Error;
                self.tabs[index].forwards.clear();
                self.tabs[index].pending_credential.clear();
                self.tabs[index].status_message = message.clone();
                self.toast(format!("连接失败：{message}"));
                self.maybe_schedule_reconnect(index);
            }
            "closed" => {
                let Some(index) = self.tab_index(&id) else {
                    return;
                };
                let was_error = self.tabs[index].status == TabStatus::Error;
                let was_reconnecting = self.tabs[index].status == TabStatus::Reconnecting;
                self.tabs[index].pending_credential.clear();
                self.tabs[index].forwards.clear();
                self.tabs[index].recording = None;
                self.tabs[index].agent_last_cr = false;
                if self.tabs[index].is_local() {
                    self.tabs[index].local = None;
                }
                if !was_error && !was_reconnecting {
                    self.tabs[index].status = TabStatus::Closed;
                }
                if self.chats.remove(&id).is_some() {
                    self.rooms.remove(&id);
                }
                self.monitor.forget(&id);
                if !was_error && !was_reconnecting {
                    self.maybe_schedule_reconnect(index);
                }
            }
            "agent-start" => {
                let command = event["command"].as_str().unwrap_or_default();
                let clean: String = command.chars().filter(|c| !c.is_control() || *c == '\n' || *c == '\t').collect();
                let text = format!(
                    "\r\n\x1b[35m  Agent · 当前终端执行\x1b[0m\r\n  $ {}\r\n",
                    clean.replace('\n', "\r\n  > ")
                );
                if let Some(index) = self.tab_index(&id) {
                    self.tabs[index].terminal.process(&text);
                    self.tabs[index].agent_last_cr = false;
                }
            }
            "agent-data" => {
                if let Some(index) = self.tab_index(&id) {
                    if let Some(data) = event["data"].as_str() {
                        let mut last_cr = self.tabs[index].agent_last_cr;
                        let normalized = lf_to_crlf(data, &mut last_cr);
                        self.tabs[index].terminal.process(&normalized);
                        self.tabs[index].agent_last_cr = last_cr;
                    }
                }
            }
            "agent-end" => {
                let result = &event["result"];
                let status = if let Some(error) = event["error"].as_str() {
                    format!("执行失败：{}", error)
                } else if result["cancelled"].as_bool().unwrap_or(false) {
                    "已停止等待；请核实远程进程状态".to_owned()
                } else if result["timedOut"].as_bool().unwrap_or(false) {
                    "执行超时；请核实远程进程状态".to_owned()
                } else if result["truncated"].as_bool().unwrap_or(false) {
                    "输出已达上限，执行通道已关闭；请核实远程进程状态".to_owned()
                } else if result["sharedTerminal"].as_bool().unwrap_or(false) {
                    "命令已完成 · 当前终端".to_owned()
                } else if let Some(code) = result["exitCode"].as_i64() {
                    format!("执行结束 · 退出码 {code}")
                } else {
                    "执行状态未确认".to_owned()
                };
                let text = format!("\r\n\x1b[35m  Agent · {status}\x1b[0m\r\n");
                if let Some(index) = self.tab_index(&id) {
                    self.tabs[index].terminal.process(&text);
                    self.tabs[index].agent_last_cr = false;
                }
            }
            _ => {}
        }
    }

    fn handle_chat_event(&mut self, event: Value) {
        let Some(session) = event["session"].as_str().map(str::to_owned) else {
            return;
        };
        let kind = event["type"].as_str().unwrap_or_default().to_owned();
        match kind.as_str() {
            "status" => {
                if event["role"] == "idle" {
                    self.rooms.insert(session.clone(), RoomUi::default());
                } else {
                    let room = self.rooms.entry(session.clone()).or_default();
                    room.status = merge_objects(&room.status, &event);
                    if let Some(files) = event["files"].as_array() {
                        room.files = files.clone();
                    }
                }
            }
            "members" => {
                let room = self.rooms.entry(session.clone()).or_default();
                room.status["members"] = event["members"].clone();
                if event["role"] == "guest" {
                    if let Some(allowed) = event["allowed"].as_bool() {
                        room.status["allowed"] = json!(allowed);
                    }
                }
            }
            "say" => {
                let room = self.rooms.entry(session.clone()).or_default();
                room.messages.push(RoomMessage {
                    kind: "say".into(),
                    name: event["name"].as_str().unwrap_or("我").to_owned(),
                    text: event["text"].as_str().unwrap_or_default().to_owned(),
                    warn: false,
                    own: event["self"] == true,
                });
            }
            "system" => {
                let room = self.rooms.entry(session.clone()).or_default();
                room.messages.push(RoomMessage {
                    kind: "system".into(),
                    name: String::new(),
                    text: event["text"].as_str().unwrap_or_default().to_owned(),
                    warn: event["warn"] == true,
                    own: false,
                });
            }
            "command" => {
                let room = self.rooms.entry(session.clone()).or_default();
                room.messages.push(RoomMessage {
                    kind: "command".into(),
                    name: if event["self"] == true {
                        "我".into()
                    } else {
                        event["name"].as_str().unwrap_or_default().to_owned()
                    },
                    text: event["text"].as_str().unwrap_or_default().to_owned(),
                    warn: false,
                    own: event["self"] == true,
                });
            }
            "denied" => {
                let room = self.rooms.entry(session.clone()).or_default();
                room.messages.push(RoomMessage {
                    kind: "system".into(),
                    name: String::new(),
                    text: event["text"].as_str().unwrap_or_default().to_owned(),
                    warn: true,
                    own: false,
                });
            }
            "permission" => {
                let allowed = event["allowed"].as_bool().unwrap_or(false);
                let room = self.rooms.entry(session.clone()).or_default();
                room.status["allowed"] = json!(allowed);
                room.messages.push(RoomMessage {
                    kind: "system".into(),
                    name: String::new(),
                    text: if allowed {
                        "房主允许你输入命令".into()
                    } else {
                        "房主收回了输入权限".into()
                    },
                    warn: false,
                    own: false,
                });
            }
            "output" => {
                let room = self.rooms.entry(session.clone()).or_default();
                if let Some(text) = event["text"].as_str() {
                    room.output.push_str(text);
                    if room.output.len() > 48000 {
                        let mut cut = room.output.len() - 24000;
                        while cut < room.output.len() && !room.output.is_char_boundary(cut) {
                            cut += 1;
                        }
                        room.output.drain(..cut);
                    }
                }
            }
            "files" => {
                let room = self.rooms.entry(session.clone()).or_default();
                room.files = event["files"].as_array().cloned().unwrap_or_default();
                let files_clone = room.files.clone();
                room.status["files"] = json!(files_clone);
                if let Some(allow) = event["allowUpload"].as_bool() {
                    room.status["allowUpload"] = json!(allow);
                }
            }
            "transfer" => {
                if event["done"] == true {
                    let direction = if event["direction"] == "upload" {
                        "上传"
                    } else {
                        "下载"
                    };
                    if let Some(error) = event["error"].as_str() {
                        self.toast(format!("{direction}失败：{error}"));
                    } else {
                        self.status_text = format!(
                            "{direction}完成 · {}",
                            event["name"].as_str().unwrap_or("")
                        );
                    }
                } else {
                    self.status_text = format!(
                        "传输中 · {} / {}",
                        format_size(event["transferred"].as_u64().unwrap_or(0)),
                        format_size(event["total"].as_u64().unwrap_or(0))
                    );
                }
            }
            "closed" => {
                let reason = event["reason"].as_str().unwrap_or("聊天室已关闭").to_owned();
                self.toast(reason);
                self.rooms.insert(session.clone(), RoomUi::default());
            }
            _ => {}
        }
        if let Some(room) = self.rooms.get_mut(&session) {
            if room.messages.len() > 300 {
                let overflow = room.messages.len() - 300;
                room.messages.drain(..overflow);
            }
        }
    }

    fn handle_task(&mut self, task: Task) {
        match task {
            Task::Chat(id, responses) | Task::Resolve(id, responses) => {
                self.apply_ai_responses(&id, responses);
            }
            Task::Models(result) => {
                if let Some(Dialog::AgentConfig(form)) = self.dialog.as_mut() {
                    form.fetching = false;
                    match result {
                        Ok(value) => {
                            form.models = value["models"]
                                .as_array()
                                .map(|items| items.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                                .unwrap_or_default();
                            form.status = format!("已拉取 {} 个模型", form.models.len());
                            form.error.clear();
                        }
                        Err(error) => {
                            form.status.clear();
                            form.error = error;
                        }
                    }
                }
            }
            Task::Monitor(id, result) => {
                if let Some(ui) = self.monitor_ui.get_mut(&id) {
                    ui.in_flight = false;
                    match result {
                        Ok(snapshot) => {
                            if snapshot["supported"] != false {
                                let cpu = snapshot["cpu"].as_f64().unwrap_or(0.0) as f32;
                                let mem_total = snapshot["mem"]["total"].as_f64().unwrap_or(0.0);
                                let mem_used = snapshot["mem"]["used"].as_f64().unwrap_or(0.0);
                                let mem_percent = if mem_total > 0.0 { (mem_used / mem_total * 100.0) as f32 } else { 0.0 };
                                let rx = snapshot["net"]["rx"].as_f64().unwrap_or(0.0) as f32;
                                let tx = snapshot["net"]["tx"].as_f64().unwrap_or(0.0) as f32;
                                push_history(&mut ui.cpu, cpu);
                                push_history(&mut ui.mem, mem_percent);
                                push_history(&mut ui.rx, rx);
                                push_history(&mut ui.tx, tx);
                            }
                            ui.snapshot = Some(snapshot);
                            ui.error.clear();
                        }
                        Err(error) => ui.error = error,
                    }
                }
            }
            Task::Batch(results) => {
                if let Some(Dialog::Batch(form)) = self.dialog.as_mut() {
                    form.running = false;
                    form.summary = batch_summary(&form.command, &results, &self.tabs);
                    form.results = results;
                }
            }
            Task::Tcp(result) => {
                if let Some(Dialog::Tools(form)) = self.dialog.as_mut() {
                    form.running = false;
                    form.tcp_result = match result {
                        Ok(value) => {
                            if value["connected"] == true {
                                format!(
                                    "连接成功 · {}\n耗时 {} ms",
                                    value["address"].as_str().unwrap_or(""),
                                    value["elapsedMs"]
                                )
                            } else {
                                format!(
                                    "连接失败\n{}\n耗时 {} ms",
                                    value["error"].as_str().unwrap_or(""),
                                    value["elapsedMs"]
                                )
                            }
                        }
                        Err(error) => format!("检测失败：{error}"),
                    };
                }
            }
            Task::TransferDone(result) => match result {
                Ok(message) => {
                    self.status_text = message.clone();
                    self.toast(message);
                }
                Err(error) => self.toast(format!("传输失败：{error}")),
            },
            Task::FolderApplied(tab_id, result) => match result {
                Ok((uploaded, skipped)) => {
                    self.toast(format!("文件夹上传完成：上传 {uploaded} 个，跳过 {skipped} 个"));
                    self.status_text = format!("上传完成 · {uploaded} 个文件");
                    if self.files.contains_key(&tab_id) {
                        let path = self.files.get(&tab_id).map(|v| v.path.clone()).unwrap_or_default();
                        self.refresh_files(&tab_id, &path);
                    }
                }
                Err(error) => self.toast(format!("文件夹上传失败：{error}")),
            },
            Task::Http(result) => {
                if let Some(Dialog::Tools(form)) = self.dialog.as_mut() {
                    form.running = false;
                    form.http_result = match result {
                        Ok(response) => {
                            let headers: Vec<String> = response["headers"]
                                .as_array()
                                .map(|items| {
                                    items
                                        .iter()
                                        .map(|h| format!("{}: {}", h["name"].as_str().unwrap_or(""), h["value"].as_str().unwrap_or("")))
                                        .collect()
                                })
                                .unwrap_or_default();
                            format!(
                                "HTTP {} · {} ms · {} 字节\n{}\n\n{}\n\n{}{}",
                                response["status"],
                                response["elapsedMs"],
                                response["bytes"],
                                response["url"].as_str().unwrap_or(""),
                                headers.join("\n"),
                                response["body"].as_str().unwrap_or(""),
                                if response["truncated"] == true { "\n\n[响应正文仅显示前 64 KB]" } else { "" }
                            )
                        }
                        Err(error) => format!("请求失败：{error}"),
                    };
                }
            }
        }
    }

    pub fn apply_ai_responses(&mut self, id: &str, responses: Vec<Result<Value, String>>) {
        let chat = self.ai.entry(id.to_owned()).or_insert_with(AiChat::new);
        let mut pending_command = chat
            .pending
            .as_ref()
            .and_then(|p| p["command"].as_str())
            .unwrap_or_default()
            .to_owned();
        for response in responses {
            match response {
                Ok(value) => {
                    if let Some(result) = value.get("result") {
                        if !result.is_null() {
                            chat.messages.push(AiMessage {
                                role: "tool".into(),
                                text: pretty_json(result),
                                result: Some(result.clone()),
                                command: pending_command.clone(),
                                approval: value["approval"].as_str().unwrap_or_default().to_owned(),
                            });
                        }
                    }
                    let text = value["text"].as_str().unwrap_or_default();
                    if !text.is_empty() {
                        chat.messages.push(AiMessage {
                            role: "assistant".into(),
                            text: text.to_owned(),
                            result: None,
                            command: String::new(),
                            approval: String::new(),
                        });
                    }
                    chat.pending = if value["pending"].is_null() || value["pending"].is_object() && value["pending"].as_object().map(|o| o.is_empty()).unwrap_or(true) {
                        None
                    } else {
                        Some(value["pending"].clone())
                    };
                    if let Some(command) = chat.pending.as_ref().and_then(|p| p["command"].as_str()) {
                        pending_command = command.to_owned();
                    }
                }
                Err(error) => {
                    chat.messages.push(AiMessage {
                        role: "error".into(),
                        text: error,
                        result: None,
                        command: String::new(),
                        approval: String::new(),
                    });
                    chat.pending = None;
                    chat.status = "执行状态未确认，请核实服务器状态；清空对话后继续".into();
                }
            }
        }
        chat.busy = false;
        if !chat.status.contains("未确认") {
            chat.status.clear();
        }
    }

    fn process_monitor_poll(&mut self) {
        if !self.show_monitor {
            return;
        }
        let Some(id) = self.active_session_id() else {
            return;
        };
        let ui = self.monitor_ui.entry(id.clone()).or_insert_with(MonitorUi::new);
        if ui.in_flight || ui.last_poll.elapsed() < Duration::from_millis(1900) {
            return;
        }
        ui.in_flight = true;
        ui.last_poll = Instant::now();
        backend::spawn_monitor(
            self.monitor.clone(),
            self.ssh.clone(),
            id,
            self.tasks_tx.clone(),
            self.ctx.clone(),
        );
    }

    fn process_toasts(&mut self) {
        let now = Instant::now();
        self.toasts.retain(|(_, until)| *until > now);
    }
}

fn push_history(values: &mut Vec<f32>, value: f32) {
    values.push(value);
    if values.len() > 60 {
        values.remove(0);
    }
}

fn batch_summary(command: &str, results: &[(String, Result<Value, String>)], tabs: &[Tab]) -> String {
    let mut out = String::new();
    for (tab_id, result) in results {
        let tab = tabs.iter().find(|tab| &tab.id == tab_id);
        let target = tab
            .map(|tab| format!("{}@{}", tab.profile["username"].as_str().unwrap_or(""), tab.profile["host"].as_str().unwrap_or("")))
            .unwrap_or_else(|| tab_id.clone());
        out.push_str(&format!("### {target}\n$ {command}\n"));
        match result {
            Ok(value) => {
                out.push_str(&format!(
                    "[退出码 {}]\n{}{}\n\n",
                    value["exitCode"],
                    value["stdout"].as_str().unwrap_or(""),
                    if value["stderr"].as_str().unwrap_or("").is_empty() {
                        String::new()
                    } else {
                        format!("\n[stderr]\n{}", value["stderr"].as_str().unwrap_or(""))
                    }
                ));
            }
            Err(error) => out.push_str(&format!("[失败] {error}\n\n")),
        }
    }
    out
}

pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let value = bytes as f64;
    if value >= GB {
        format!("{:.1} GB", value / GB)
    } else if value >= MB {
        format!("{:.1} MB", value / MB)
    } else if value >= KB {
        format!("{:.1} KB", value / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn pretty_json(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

pub fn merge_objects(base: &Value, update: &Value) -> Value {
    let mut out = base.as_object().cloned().unwrap_or_default();
    if let Some(map) = update.as_object() {
        for (key, value) in map {
            if key != "type" && key != "session" {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    Value::Object(out)
}

pub fn lf_to_crlf(text: &str, last_cr: &mut bool) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for ch in text.chars() {
        if ch == '\n' && !*last_cr {
            out.push('\r');
        }
        out.push(ch);
        *last_cr = ch == '\r';
    }
    out
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let mono_candidates = [
        "C:/Windows/Fonts/consola.ttf",
        "C:/Windows/Fonts/lucon.ttf",
        "/System/Library/Fonts/Menlo.ttc",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
    ];
    let cjk_candidates = [
        "C:/Windows/Fonts/msyh.ttc",
        "C:/Windows/Fonts/simsun.ttc",
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/STHeiti Light.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
    ];
    if let Some((name, data)) = first_font(&mono_candidates, "mochi-mono") {
        fonts.font_data.insert(name.clone(), data.into());
        fonts
            .families
            .entry(egui::FontFamily::Monospace)
            .or_default()
            .insert(0, name);
    }
    if let Some((name, data)) = first_font(&cjk_candidates, "mochi-cjk") {
        fonts.font_data.insert(name.clone(), data.into());
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts.families.entry(family).or_default().push(name.clone());
        }
    }
    ctx.set_fonts(fonts);
}

fn first_font(candidates: &[&str], key: &str) -> Option<(String, egui::FontData)> {
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            return Some((key.to_owned(), egui::FontData::from_owned(bytes)));
        }
    }
    None
}

impl eframe::App for MochiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_events();
        self.process_due_reconnects();
        self.process_history_save();
        self.process_monitor_poll();
        self.process_toasts();
        self.show_top_bar(ctx);
        if self.show_sidebar {
            self.show_sidebar(ctx);
        }
        self.show_status_bar(ctx);
        if self.ai_open {
            self.show_ai_panel(ctx);
        }
        if self.chat_open {
            self.show_chat_panel(ctx);
        }
        if self.show_monitor {
            self.show_monitor_panel(ctx);
        }
        self.show_central(ctx);
        self.show_dialog(ctx);
        self.show_toasts(ctx);
        let mut wake: Option<Instant> = None;
        for tab in &self.tabs {
            if let Some(at) = tab.reconnect_at {
                wake = Some(wake.map_or(at, |current| current.min(at)));
            }
        }
        if let Some(at) = wake {
            let wait = at.saturating_duration_since(Instant::now()) + Duration::from_millis(20);
            ctx.request_repaint_after(wait);
        }
        if matches!(self.dialog, Some(Dialog::Replay(_))) {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        if self.show_monitor {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        if !self.toasts.is_empty() || !self.pending_history.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
}
