//! 主界面各区域：顶部标签栏/工具栏、侧栏、欢迎页、会话区、SFTP、AI、聊天室、监控。
use crate::app::*;
use crate::backend;
use eframe::egui::{self, Align, Color32, Layout, RichText, ScrollArea};
use serde_json::{json, Value};

enum ChatAction {
    Host,
    Join,
    Leave,
    Say(String),
    Command(String),
    TogglePermission(String, bool),
    Kick(String),
    SetAll(bool),
    ShareOutput(bool),
    SetAllowUpload(bool),
    ShareFile,
    Download(String, String),
    DeleteFile(String),
    UnshareFile(String),
}

impl MochiApp {
    // ---------- 顶部栏 ----------

    pub fn show_top_bar(&mut self, ctx: &egui::Context) {
        let pal = self.palette.clone();
        egui::TopBottomPanel::top("tabs-bar")
            .exact_height(38.0)
            .frame(
                egui::Frame::none()
                    .fill(pal.surface)
                    .inner_margin(egui::Margin::symmetric(10.0, 4.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    if ui
                        .selectable_label(self.active.is_none(), RichText::new("开始").size(12.0))
                        .clicked()
                    {
                        self.active = None;
                    }
                    let tabs: Vec<(String, String, TabStatus)> = self
                        .tabs
                        .iter()
                        .map(|tab| (tab.id.clone(), tab.title.clone(), tab.status))
                        .collect();
                    let mut switch_to: Option<String> = None;
                    let mut close_id: Option<String> = None;
                    for (id, title, status) in &tabs {
                        let selected = self.active.as_deref() == Some(id.as_str());
                        let dot_color = match status {
                            TabStatus::Connected => Color32::from_rgb(0x6a, 0x9d, 0x84),
                            TabStatus::Connecting | TabStatus::Reconnecting => {
                                Color32::from_rgb(0xba, 0x8b, 0x9e)
                            }
                            _ => pal.muted,
                        };
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("●").color(dot_color).size(9.0));
                            if ui
                                .selectable_label(selected, RichText::new(title).size(12.0))
                                .clicked()
                            {
                                switch_to = Some(id.clone());
                            }
                            if ui.small_button("×").on_hover_text("关闭标签").clicked() {
                                close_id = Some(id.clone());
                            }
                        });
                    }
                    if let Some(target) = switch_to {
                        self.active = Some(target);
                    }
                    if let Some(id) = close_id {
                        self.request_close_tab(&id);
                    }
                    if ui
                        .button(RichText::new("＋").size(13.0))
                        .on_hover_text("新建连接")
                        .clicked()
                    {
                        self.dialog =
                            Some(Dialog::Connection(ConnectionForm::from_profile(&json!({}))));
                    }
                    if ui
                        .button("本地终端")
                        .on_hover_text("打开本机 Shell，不经过 SSH")
                        .clicked()
                    {
                        self.open_local_tab();
                    }
                });
            });

        egui::TopBottomPanel::top("toolbar")
            .exact_height(32.0)
            .frame(
                egui::Frame::none()
                    .fill(pal.surface)
                    .inner_margin(egui::Margin::symmetric(10.0, 3.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    if ui
                        .selectable_label(self.show_sidebar, RichText::new("侧栏").size(11.0))
                        .clicked()
                    {
                        self.show_sidebar = !self.show_sidebar;
                    }
                    if ui
                        .selectable_label(self.files_open, RichText::new("文件").size(11.0))
                        .clicked()
                    {
                        self.files_open = !self.files_open;
                    }
                    if ui.button(RichText::new("转发").size(11.0)).clicked() {
                        self.open_forwarding_dialog();
                    }
                    if ui
                        .selectable_label(self.show_monitor, RichText::new("监控").size(11.0))
                        .clicked()
                    {
                        self.show_monitor = !self.show_monitor;
                    }
                    if ui
                        .selectable_label(self.ai_open, RichText::new("AI").size(11.0))
                        .clicked()
                    {
                        self.ai_open = !self.ai_open;
                    }
                    if ui
                        .selectable_label(self.chat_open, RichText::new("聊天室").size(11.0))
                        .clicked()
                    {
                        self.chat_open = !self.chat_open;
                    }
                    if ui.button(RichText::new("批量").size(11.0)).clicked() {
                        self.open_batch_dialog();
                    }
                    if ui
                        .selectable_label(
                            self.broadcast,
                            RichText::new(if self.broadcast { "同步输入 · 开" } else { "同步输入" }).size(11.0),
                        )
                        .clicked()
                    {
                        self.toggle_broadcast();
                    }
                    if ui.button(RichText::new("录制").size(11.0)).clicked() {
                        if let Some(index) = self.active_index() {
                            self.toggle_recording(index);
                        } else {
                            self.toast("先打开一个 SSH 会话");
                        }
                    }
                    if ui.button(RichText::new("历史").size(11.0)).clicked() {
                        self.dialog = Some(Dialog::History(HistoryForm {
                            filter: String::new(),
                        }));
                    }
                    if ui.button(RichText::new("工具").size(11.0)).clicked() {
                        self.dialog = Some(Dialog::Tools(ToolsForm::default()));
                    }
                    if ui.button(RichText::new("设置").size(11.0)).clicked() {
                        self.open_settings_dialog();
                    }
                });
            });
    }

    pub fn request_close_tab(&mut self, id: &str) {
        let Some(index) = self.tab_index(id) else {
            return;
        };
        let needs_confirm = matches!(
            self.tabs[index].status,
            TabStatus::Connected | TabStatus::Connecting | TabStatus::Reconnecting
        ) && !self.tabs[index].is_local();
        if needs_confirm
            && !backend::confirm(
                "结束这段连接？",
                &format!("{} 的会话将断开。", self.tabs[index].title),
            )
        {
            return;
        }
        self.close_tab(id);
    }

    // ---------- 侧栏与状态栏 ----------

    pub fn show_sidebar(&mut self, ctx: &egui::Context) {
        let pal = self.palette.clone();
        egui::SidePanel::left("sidebar")
            .resizable(false)
            .exact_width(252.0)
            .frame(
                egui::Frame::none()
                    .fill(pal.sidebar)
                    .inner_margin(egui::Margin::symmetric(14.0, 14.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("连接空间").strong().size(17.0));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(self.profiles.len().to_string())
                                .size(11.0)
                                .color(pal.muted),
                        );
                    });
                });
                ui.add_space(8.0);
                ui.add(
                    egui::TextEdit::singleline(&mut self.sidebar_search)
                        .hint_text("寻找一个连接…")
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(8.0);
                let new_button = egui::Button::new(RichText::new("＋ 新建连接").strong().size(12.0));
                if ui
                    .add_sized([ui.available_width(), 32.0], new_button)
                    .on_hover_text("Ctrl+N")
                    .clicked()
                {
                    self.dialog = Some(Dialog::Connection(ConnectionForm::from_profile(&json!({}))));
                }
                ui.horizontal(|ui| {
                    if ui.small_button("导入 SSH config").clicked() {
                        self.open_sshconfig_import();
                    }
                    if ui.small_button("导出").clicked() {
                        self.export_ssh_config_now();
                    }
                    if ui.small_button("收藏").clicked() {
                        self.dialog = Some(Dialog::Snippets(SnippetsForm {
                            name: String::new(),
                            command: String::new(),
                            error: String::new(),
                        }));
                    }
                });
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!("我的服务器  {:02}", self.profiles.len()))
                        .size(10.0)
                        .color(pal.muted),
                );
                ui.add_space(4.0);
                let filter = self.sidebar_search.to_lowercase();
                let profiles = self.profiles.clone();
                let mut connect: Option<Value> = None;
                let mut edit: Option<Value> = None;
                ScrollArea::vertical()
                    .id_salt("profiles")
                    .auto_shrink([false; 2])
                    .show(ui, |ui| {
                        for profile in &profiles {
                            let haystack = format!(
                                "{} {} {} {}",
                                profile["name"].as_str().unwrap_or(""),
                                profile["host"].as_str().unwrap_or(""),
                                profile["username"].as_str().unwrap_or(""),
                                profile["group"].as_str().unwrap_or("")
                            )
                            .to_lowercase();
                            if !filter.is_empty() && !haystack.contains(&filter) {
                                continue;
                            }
                            let name = profile["name"].as_str().unwrap_or("未命名");
                            let endpoint = format!(
                                "{}@{}",
                                profile["username"].as_str().unwrap_or(""),
                                profile["host"].as_str().unwrap_or("")
                            );
                            let jumps = profile["jump"].as_array().map(Vec::len).unwrap_or(0);
                            let label = if jumps > 0 {
                                format!("{name}\n{endpoint} · 经{jumps}跳")
                            } else {
                                format!("{name}\n{endpoint}")
                            };
                            ui.horizontal(|ui| {
                                let width = (ui.available_width() - 34.0).max(80.0);
                                if ui
                                    .add_sized(
                                        [width, 42.0],
                                        egui::Button::new(RichText::new(label).size(12.0))
                                            .fill(pal.surface),
                                    )
                                    .clicked()
                                {
                                    connect = Some(profile.clone());
                                }
                                if ui.small_button("✎").on_hover_text("编辑连接").clicked() {
                                    edit = Some(profile.clone());
                                }
                            });
                            ui.add_space(3.0);
                        }
                    });
                if let Some(profile) = connect {
                    self.connect_profile(&profile);
                }
                if let Some(profile) = edit {
                    self.dialog = Some(Dialog::Connection(ConnectionForm::from_profile(&profile)));
                }
                ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
                    ui.label(RichText::new("Mochi_SSH · 纯 Rust GUI").size(10.0).color(pal.muted));
                    ui.label(RichText::new("本地存储 · 安心连接").size(10.0).color(pal.muted));
                });
            });
    }

    pub fn show_status_bar(&mut self, ctx: &egui::Context) {
        let pal = self.palette.clone();
        egui::TopBottomPanel::bottom("statusbar")
            .exact_height(24.0)
            .frame(
                egui::Frame::none()
                    .fill(pal.surface)
                    .inner_margin(egui::Margin::symmetric(12.0, 3.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.label(
                        RichText::new(format!("● {}", self.status_text))
                            .size(10.0)
                            .color(pal.muted),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let active = self
                            .tabs
                            .iter()
                            .filter(|tab| matches!(tab.status, TabStatus::Connected | TabStatus::Connecting))
                            .count();
                        ui.label(
                            RichText::new(format!("{active} 个活动会话 · UTF-8 · 纯 Rust"))
                                .size(10.0)
                                .color(pal.muted),
                        );
                    });
                });
            });
    }

    // ---------- 中央区域 ----------

    pub fn show_central(&mut self, ctx: &egui::Context) {
        let pal = self.palette.clone();
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(pal.bg))
            .show(ctx, |ui| {
                let Some(index) = self.active_index() else {
                    self.show_welcome(ui);
                    return;
                };
                self.show_session_toolbar(ui, index);
                let connected = self.tabs[index].status == TabStatus::Connected;
                let is_local = self.tabs[index].is_local();
                if self.files_open && connected && !is_local {
                    let tab_id = self.tabs[index].id.clone();
                    if !self.files.contains_key(&tab_id) {
                        self.refresh_files(&tab_id, "");
                    }
                    egui::SidePanel::right("file-panel")
                        .resizable(true)
                        .default_width(290.0)
                        .min_width(220.0)
                        .show_inside(ui, |ui| self.show_file_panel(ui, &tab_id));
                }
                let font_size = self.settings.font_size as f32;
                let (out, is_connected, is_local_tab, tab_id) = {
                    let tab = &mut self.tabs[index];
                    let allow = tab.status == TabStatus::Connected;
                    let out = tab.terminal.show(ui, &pal, font_size, allow);
                    (
                        out,
                        allow,
                        tab.is_local(),
                        tab.id.clone(),
                    )
                };
                if let Some((cols, rows)) = out.resized {
                    if is_connected {
                        if is_local_tab {
                            if let Some(tab) = self.tabs.get_mut(index) {
                                if let Some(pty) = &tab.local {
                                    let _ = pty.resize(cols, rows);
                                }
                            }
                        } else {
                            let _ = self.ssh.resize(
                                &tab_id,
                                mochi_ssh_core::TerminalSize {
                                    cols: cols as u32,
                                    rows: rows as u32,
                                },
                            );
                        }
                    }
                }
                if let Some(text) = out.copy {
                    if backend::copy_to_clipboard(&text) {
                        self.toast("已复制选中文本");
                    }
                }
                if out.paste {
                    let text = backend::read_clipboard();
                    if !text.is_empty() {
                        self.send_terminal_text(index, &text);
                    }
                }
                if !out.input.is_empty() {
                    let text = String::from_utf8_lossy(&out.input).into_owned();
                    self.send_terminal_text(index, &text);
                }
            });
    }

    fn show_welcome(&mut self, ui: &mut egui::Ui) {
        let pal = self.palette.clone();
        ui.add_space(40.0);
        ui.vertical_centered(|ui| {
            ui.label(RichText::new("YOUR COZY TERMINAL").size(10.0).color(pal.accent));
            ui.add_space(10.0);
            ui.label(RichText::new("你好，连接世界。").strong().size(30.0));
            ui.add_space(10.0);
            ui.label(
                RichText::new("把复杂交给终端，把轻松留给自己。")
                    .size(13.0)
                    .color(pal.muted),
            );
            ui.add_space(20.0);
            ui.horizontal(|ui| {
                if ui.button("＋ 创建连接").clicked() {
                    self.dialog = Some(Dialog::Connection(ConnectionForm::from_profile(&json!({}))));
                }
                if ui.button("本地终端").clicked() {
                    self.open_local_tab();
                }
                if ui.button("接入说明（MCP）").clicked() {
                    self.dialog = Some(Dialog::McpGuide);
                }
            });
            ui.add_space(28.0);
            ui.label(
                RichText::new("常用连接 · 点击直接连接")
                    .strong()
                    .size(14.0),
            );
            ui.add_space(8.0);
        });
        let profiles = self.profiles.clone();
        let mut connect: Option<Value> = None;
        ScrollArea::vertical()
            .id_salt("welcome-profiles")
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for profile in &profiles {
                        let name = profile["name"].as_str().unwrap_or("未命名");
                        let endpoint = format!(
                            "{}@{}",
                            profile["username"].as_str().unwrap_or(""),
                            profile["host"].as_str().unwrap_or("")
                        );
                        if ui
                            .add(
                                egui::Button::new(RichText::new(format!("{name}\n{endpoint}")).size(12.0))
                                    .min_size(egui::vec2(200.0, 56.0)),
                            )
                            .clicked()
                        {
                            connect = Some(profile.clone());
                        }
                    }
                });
            });
        if let Some(profile) = connect {
            self.connect_profile(&profile);
        }
    }

    fn show_session_toolbar(&mut self, ui: &mut egui::Ui, index: usize) {
        let pal = self.palette.clone();
        let (title, address, status, status_message, is_local, connected, recording) = {
            let tab = &self.tabs[index];
            (
                tab.title.clone(),
                if tab.is_local() {
                    "本机 Shell · 不经过 SSH".to_owned()
                } else {
                    format!(
                        "{}@{}:{}",
                        tab.profile["username"].as_str().unwrap_or(""),
                        tab.profile["host"].as_str().unwrap_or(""),
                        tab.profile["port"]
                    )
                },
                tab.status,
                tab.status_message.clone(),
                tab.is_local(),
                tab.status == TabStatus::Connected,
                tab.recording.is_some(),
            )
        };
        egui::Frame::none()
            .fill(pal.surface)
            .inner_margin(egui::Margin::symmetric(10.0, 5.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&title).strong().size(12.0));
                    ui.label(RichText::new(&address).color(pal.muted).size(11.0));
                    let state_text = if !status_message.is_empty() {
                        format!("{} · {}", status.label(), status_message)
                    } else {
                        status.label().to_owned()
                    };
                    ui.label(
                        RichText::new(state_text)
                            .color(if connected { pal.accent } else { pal.muted })
                            .size(10.0),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add_enabled(
                                status != TabStatus::Closed && status != TabStatus::Error,
                                egui::Button::new(if is_local { "关闭" } else { "断开" }),
                            )
                            .clicked()
                        {
                            let ok = backend::confirm(
                                if is_local { "关闭本地终端？" } else { "断开当前连接？" },
                                if is_local {
                                    "本地终端将被关闭。"
                                } else {
                                    "终端内容会保留，你随时可以重新连接。"
                                },
                            );
                            if ok {
                                let id = self.tabs[index].id.clone();
                                self.manual_disconnect(&id);
                            }
                        }
                        if ui
                            .add_enabled(
                                !is_local && status != TabStatus::Connecting,
                                egui::Button::new("重新连接"),
                            )
                            .clicked()
                        {
                            self.reconnect_now(index);
                        }
                        if ui
                            .add_enabled(connected, egui::Button::new("导出文本"))
                            .clicked()
                        {
                            let text = self.tabs[index].terminal.last_lines(2000);
                            if let Some(path) = backend::save_file("导出终端文本", "Mochi_SSH-terminal.txt") {
                                match std::fs::write(path, text) {
                                    Ok(()) => self.toast("终端文本已导出"),
                                    Err(error) => self.toast(format!("导出失败：{error}")),
                                }
                            }
                        }
                        if ui
                            .add_enabled(
                                connected && !is_local,
                                egui::Button::new(if recording { "停止录制" } else { "录制" }),
                            )
                            .clicked()
                        {
                            self.toggle_recording(index);
                        }
                    });
                });
            });
        ui.separator();
    }

    pub fn send_terminal_text(&mut self, index: usize, text: &str) {
        if self.broadcast && !self.tabs[index].is_local() {
            let targets: Vec<String> = self
                .tabs
                .iter()
                .filter(|tab| tab.status == TabStatus::Connected && !tab.is_local())
                .map(|tab| tab.id.clone())
                .collect();
            for target in &targets {
                let _ = self.ssh.input(target, text);
            }
            self.track_line(index, text);
            return;
        }
        if self.tabs[index].is_local() {
            if let Some(pty) = &self.tabs[index].local {
                if let Err(error) = pty.input(text) {
                    self.toast(format!("本地终端输入失败：{error:#}"));
                }
            }
        } else {
            let tab_id = self.tabs[index].id.clone();
            if let Err(error) = self.ssh.input(&tab_id, text) {
                self.toast(format!("{error:#}"));
            }
        }
        self.track_line(index, text);
    }

    fn track_line(&mut self, index: usize, text: &str) {
        if self.tabs[index].is_local() {
            return;
        }
        let mut command_to_remember: Option<String> = None;
        for ch in text.chars() {
            match ch {
                '\r' | '\n' => {
                    let command = self.tabs[index].line_buffer.trim().to_owned();
                    self.tabs[index].line_buffer.clear();
                    if !command.is_empty() && command.len() <= 2000 {
                        command_to_remember = Some(command);
                    }
                }
                '\x7f' | '\x08' => {
                    self.tabs[index].line_buffer.pop();
                }
                '\x03' | '\x15' => self.tabs[index].line_buffer.clear(),
                c if (c as u32) >= 0x20 && c != '\x7f' => {
                    if self.tabs[index].line_buffer.len() < 2000 {
                        self.tabs[index].line_buffer.push(c);
                    }
                }
                _ => {}
            }
        }
        if let Some(command) = command_to_remember {
            self.remember_command(&command);
        }
    }

    pub fn toggle_recording(&mut self, index: usize) {
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        let is_local = tab.is_local();
        let connected = tab.status == TabStatus::Connected;
        let id = tab.id.clone();
        let recording = tab.recording.is_some();
        let label = tab.profile["host"].as_str().unwrap_or("session").to_owned();
        if is_local || !connected {
            self.toast("连接建立后才能开始录制");
            return;
        }
        if recording {
            match self.ssh.record_stop(&id) {
                Ok(()) => {
                    self.tabs[index].recording = None;
                    self.toast("录制已停止并保存");
                }
                Err(error) => self.toast(format!("停止录制失败：{error:#}")),
            }
        } else {
            let path = {
                let store = self.store.lock().unwrap();
                backend::new_recording_path(&store, &label)
            };
            match self.ssh.record_start(&id, path.clone()) {
                Ok(()) => {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    self.tabs[index].recording = Some(path.to_string_lossy().into_owned());
                    self.toast(format!("开始录制：{name}"));
                }
                Err(error) => self.toast(format!("开始录制失败：{error:#}")),
            }
        }
    }

    pub fn toggle_broadcast(&mut self) {
        if self.broadcast {
            self.broadcast = false;
            self.toast("同步输入已关闭");
            return;
        }
        let targets: Vec<String> = self
            .tabs
            .iter()
            .filter(|tab| tab.status == TabStatus::Connected && !tab.is_local())
            .map(|tab| tab.title.clone())
            .collect();
        if targets.len() < 2 {
            self.toast("至少打开两个已连接的会话后再开启同步输入");
            return;
        }
        let ok = backend::confirm(
            "同步输入到多个会话？",
            &format!(
                "键盘输入会同时发送到 {} 个会话：{}。\n可能同时在多台服务器上执行命令。",
                targets.len(),
                targets.join("、")
            ),
        );
        if ok {
            self.broadcast = true;
            self.toast("同步输入已开启：键盘输入会发送到所有已连接的会话");
        }
    }

    // ---------- SFTP 文件面板 ----------

    pub fn refresh_files(&mut self, tab_id: &str, path: &str) {
        match self.ssh.list(tab_id, path) {
            Ok(result) => {
                let new_path = result["path"].as_str().unwrap_or(path).to_owned();
                let entries = result["entries"].as_array().cloned().unwrap_or_default();
                self.files.insert(
                    tab_id.to_owned(),
                    FileView {
                        path: new_path,
                        entries,
                    },
                );
            }
            Err(error) => self.toast(format!("无法打开目录：{error:#}")),
        }
    }

    fn upload_files(&mut self, tab_id: &str) {
        let Some(files) = backend::pick_files("上传到服务器") else {
            return;
        };
        let directory = self
            .files
            .get(tab_id)
            .map(|view| view.path.clone())
            .unwrap_or_else(|| "/".into());
        let ssh = self.ssh.clone();
        let tx = self.tasks_tx.clone();
        let ctx = self.ctx.clone();
        let mut queued = 0usize;
        for local in files {
            let Some(name) = local.file_name().map(|n| n.to_string_lossy().into_owned()) else {
                continue;
            };
            let remote = join_remote(&directory, &name);
            let exists = ssh.exists(tab_id, &remote).unwrap_or(false);
            if exists
                && !backend::confirm("远端文件已存在", &format!("是否覆盖 {remote}？"))
            {
                continue;
            }
            backend::spawn_transfer(
                ssh.clone(),
                tab_id.to_owned(),
                true,
                local,
                remote,
                format!("上传完成 · {name}"),
                tx.clone(),
                ctx.clone(),
            );
            queued += 1;
        }
        if queued > 0 {
            self.toast(format!("已开始上传 {queued} 个文件"));
        }
    }

    fn start_folder_upload(&mut self, tab_id: &str) {
        let Some(local_root) = backend::pick_folder("选择要上传的文件夹") else {
            return;
        };
        let root_name = local_root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "folder".into());
        let directory = self
            .files
            .get(tab_id)
            .map(|view| view.path.clone())
            .unwrap_or_else(|| "/".into());
        let remote_base = join_remote(&directory, &root_name);
        let mut files = Vec::new();
        for (relative, _path, _size) in backend::collect_upload_files(&local_root) {
            let remote = join_remote(&remote_base, &relative);
            let exists = self.ssh.exists(tab_id, &remote).unwrap_or(false);
            files.push((relative, exists));
        }
        if files.is_empty() {
            self.toast("文件夹里没有可上传的文件");
            return;
        }
        self.dialog = Some(Dialog::FolderUpload(FolderPlan {
            tab_id: tab_id.to_owned(),
            local_root,
            root_name,
            remote_base,
            files,
        }));
    }

    pub fn open_editor(&mut self, tab_id: &str, remote: &str, name: &str) {
        match self.ssh.read_file(tab_id, remote) {
            Ok(file) => {
                let content = file["content"].as_str().unwrap_or_default().to_owned();
                self.dialog = Some(Dialog::Editor(EditorState {
                    tab_id: tab_id.to_owned(),
                    path: remote.to_owned(),
                    name: name.to_owned(),
                    text: content.clone(),
                    saved: content,
                    mtime: file["mtime"].as_u64().unwrap_or(0),
                    size: file["size"].as_u64().unwrap_or(0),
                    message: String::new(),
                    error: String::new(),
                    conflict: false,
                }));
            }
            Err(error) => self.toast(format!("无法读取文件：{error:#}")),
        }
    }

    fn show_file_panel(&mut self, ui: &mut egui::Ui, tab_id: &str) {
        let pal = self.palette.clone();
        ui.horizontal(|ui| {
            ui.label(RichText::new("SFTP 文件").strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.small_button("×").clicked() {
                    self.files_open = false;
                }
            });
        });
        let current = self
            .files
            .get(tab_id)
            .map(|view| view.path.clone())
            .unwrap_or_default();
        let mut path_input = current.clone();
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 34.0).max(60.0);
            let response = ui.add(
                egui::TextEdit::singleline(&mut path_input)
                    .desired_width(width)
                    .hint_text("/"),
            );
            if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                self.refresh_files(tab_id, &path_input);
            }
            if ui.button("→").clicked() {
                self.refresh_files(tab_id, &path_input);
            }
        });
        ui.horizontal(|ui| {
            if ui.small_button("上一级").clicked() {
                let parent = parent_path(&current);
                self.refresh_files(tab_id, &parent);
            }
            if ui.small_button("刷新").clicked() {
                self.refresh_files(tab_id, &current);
            }
            if ui.small_button("上传").clicked() {
                self.upload_files(tab_id);
            }
            if ui.small_button("文件夹").clicked() {
                self.start_folder_upload(tab_id);
            }
        });
        ui.separator();
        let entries = self
            .files
            .get(tab_id)
            .map(|view| view.entries.clone())
            .unwrap_or_default();
        if entries.is_empty() && !self.files.contains_key(tab_id) {
            ui.label(RichText::new("正在读取远程目录…").color(pal.muted).size(11.0));
            return;
        }
        let mut open_dir: Option<String> = None;
        let mut download: Option<(String, String)> = None;
        let mut edit_file: Option<(String, String)> = None;
        ScrollArea::vertical()
            .id_salt("file-entries")
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                for entry in &entries {
                    let name = entry["name"].as_str().unwrap_or_default();
                    let directory = entry["directory"].as_bool().unwrap_or(false);
                    let size = entry["size"].as_u64().unwrap_or(0);
                    let remote = join_remote(&current, name);
                    ui.horizontal(|ui| {
                        if directory {
                            if ui
                                .button(RichText::new(format!("[目录] {name}")).size(11.0))
                                .clicked()
                            {
                                open_dir = Some(remote.clone());
                            }
                        } else {
                            ui.label(RichText::new(format!("[文件] {name}")).size(11.0));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.small_button("下载").clicked() {
                                    download = Some((remote.clone(), name.to_owned()));
                                }
                                if size <= 2 * 1024 * 1024 && ui.small_button("编辑").clicked() {
                                    edit_file = Some((remote.clone(), name.to_owned()));
                                }
                                ui.label(
                                    RichText::new(format_size(size))
                                        .size(10.0)
                                        .color(pal.muted),
                                );
                            });
                        }
                    });
                }
            });
        if let Some(directory) = open_dir {
            self.refresh_files(tab_id, &directory);
        }
        if let Some((remote, name)) = download {
            if let Some(local) = backend::save_file("保存远程文件", &name) {
                backend::spawn_transfer(
                    self.ssh.clone(),
                    tab_id.to_owned(),
                    false,
                    local,
                    remote,
                    format!("下载完成 · {name}"),
                    self.tasks_tx.clone(),
                    self.ctx.clone(),
                );
            }
        }
        if let Some((remote, name)) = edit_file {
            self.open_editor(tab_id, &remote, &name);
        }
    }

    // ---------- AI 助手面板 ----------

    pub fn show_ai_panel(&mut self, ctx: &egui::Context) {
        let pal = self.palette.clone();
        let ai_key = match self.active_tab() {
            Some(tab) if !tab.is_local() => tab.id.clone(),
            _ => "home".to_owned(),
        };
        let agent_settings = self.store.lock().unwrap().agent_settings();
        let mut send = false;
        let mut resolve: Option<bool> = None;
        let mut stop = false;
        let mut clear = false;
        let mut open_config = false;
        let mut attach = false;
        let mut remove_context = false;
        let mut close_panel = false;

        egui::SidePanel::right("ai-panel")
            .resizable(true)
            .default_width(380.0)
            .min_width(300.0)
            .max_width(640.0)
            .frame(
                egui::Frame::none()
                    .fill(pal.surface)
                    .inner_margin(egui::Margin::symmetric(10.0, 8.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Mochi Agent").color(pal.accent).strong());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("×").clicked() {
                            close_panel = true;
                        }
                        if ui.small_button("设置").clicked() {
                            open_config = true;
                        }
                        if ui.small_button("清空").clicked() {
                            clear = true;
                        }
                    });
                });
                ui.separator();
                let chat = self.ai.entry(ai_key.clone()).or_insert_with(AiChat::new);
                let messages_height = (ui.available_height() - 190.0).max(120.0);
                ScrollArea::vertical()
                    .id_salt("ai-messages")
                    .auto_shrink([false; 2])
                    .max_height(messages_height)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        if chat.messages.is_empty() {
                            ui.label(
                                RichText::new("今天，一起处理点什么？\n解释一条命令，分析一段报错，或为你的服务器想个好办法。")
                                    .color(pal.muted)
                                    .size(12.0),
                            );
                        }
                        for message in &chat.messages {
                            match message.role.as_str() {
                                "user" => {
                                    egui::Frame::none()
                                        .fill(pal.accent_soft)
                                        .rounding(8.0)
                                        .inner_margin(egui::Margin::same(8.0))
                                        .show(ui, |ui| {
                                            ui.label(RichText::new(&message.text).size(12.0));
                                        });
                                }
                                "assistant" => {
                                    egui::Frame::none()
                                        .fill(pal.bg)
                                        .rounding(8.0)
                                        .inner_margin(egui::Margin::same(8.0))
                                        .show(ui, |ui| {
                                            ui.label(RichText::new(&message.text).size(12.0));
                                        });
                                }
                                "error" => {
                                    ui.label(
                                        RichText::new(&message.text)
                                            .color(Color32::from_rgb(0xb1, 0x42, 0x61))
                                            .size(11.0),
                                    );
                                }
                                _ => {
                                    let title = if message.command.is_empty() {
                                        "SSH 执行结果".to_owned()
                                    } else {
                                        format!("SSH 执行结果 · {}", message.command)
                                    };
                                    egui::CollapsingHeader::new(RichText::new(title).size(11.0))
                                        .id_salt(format!("tool-{}", message.text.len()))
                                        .default_open(false)
                                        .show(ui, |ui| {
                                            if !message.approval.is_empty() {
                                                ui.label(
                                                    RichText::new(&message.approval)
                                                        .size(10.0)
                                                        .color(pal.muted),
                                                );
                                            }
                                            if let Some(result) = &message.result {
                                                let mut any = false;
                                                for (key, label) in [
                                                    ("stdout", "标准输出"),
                                                    ("stderr", "错误输出"),
                                                    ("error", "错误信息"),
                                                ] {
                                                    if let Some(text) = result[key].as_str() {
                                                        if !text.is_empty() {
                                                            any = true;
                                                            ui.label(
                                                                RichText::new(label)
                                                                    .size(10.0)
                                                                    .color(pal.muted),
                                                            );
                                                            ui.label(
                                                                RichText::new(text).monospace().size(11.0),
                                                            );
                                                        }
                                                    }
                                                }
                                                if !any {
                                                    ui.label(
                                                        RichText::new("命令未返回文本输出")
                                                            .size(10.0)
                                                            .color(pal.muted),
                                                    );
                                                }
                                                if result["truncated"] == true {
                                                    ui.label(
                                                        RichText::new("输出已截断")
                                                            .size(10.0)
                                                            .color(pal.muted),
                                                    );
                                                }
                                            }
                                        });
                                }
                            }
                            ui.add_space(4.0);
                        }
                        if chat.busy {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(
                                    RichText::new(if chat.status.is_empty() {
                                        "正在思考…"
                                    } else {
                                        chat.status.as_str()
                                    })
                                    .size(11.0)
                                    .color(pal.muted),
                                );
                            });
                        }
                    });
                ui.separator();
                if let Some(pending) = chat.pending.clone() {
                    let automatic = pending["automatic"].as_bool().unwrap_or(false);
                    egui::Frame::none()
                        .fill(pal.accent_soft)
                        .rounding(8.0)
                        .inner_margin(egui::Margin::same(8.0))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(if automatic {
                                    "自动执行的 SSH 命令"
                                } else {
                                    "待批准的 SSH 命令"
                                })
                                .strong()
                                .size(11.0),
                            );
                            ui.label(
                                RichText::new(pending["target"].as_str().unwrap_or(""))
                                    .color(pal.muted)
                                    .size(10.0),
                            );
                            ui.label(RichText::new(pending["reason"].as_str().unwrap_or("")).size(11.0));
                            ui.label(
                                RichText::new(pending["command"].as_str().unwrap_or(""))
                                    .monospace()
                                    .size(12.0),
                            );
                            if automatic {
                                ui.label(
                                    RichText::new(pending["approval"].as_str().unwrap_or(""))
                                        .size(10.0)
                                        .color(pal.muted),
                                );
                            } else {
                                ui.horizontal(|ui| {
                                    if ui
                                        .add_enabled(!chat.busy, egui::Button::new("确认并执行"))
                                        .clicked()
                                    {
                                        resolve = Some(true);
                                    }
                                    if ui
                                        .add_enabled(!chat.busy, egui::Button::new("拒绝"))
                                        .clicked()
                                    {
                                        resolve = Some(false);
                                    }
                                });
                            }
                        });
                }
                if !chat.context.trim().is_empty() {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("已附加终端内容").size(10.0).color(pal.muted));
                        if ui.small_button("移除").clicked() {
                            remove_context = true;
                        }
                    });
                    ui.label(RichText::new(truncate(&chat.context, 600)).monospace().size(10.0));
                }
                ui.horizontal(|ui| {
                    egui::ComboBox::from_id_salt("ai-mode")
                        .selected_text(match chat.mode.as_str() {
                            "approve" => "批准模式",
                            "assist" => "帮我批准",
                            "full" => "完全掌控",
                            _ => "聊天模式",
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut chat.mode, "chat".to_owned(), "聊天模式");
                            ui.selectable_value(&mut chat.mode, "approve".to_owned(), "批准模式");
                            ui.selectable_value(&mut chat.mode, "assist".to_owned(), "帮我批准");
                            ui.selectable_value(&mut chat.mode, "full".to_owned(), "完全掌控");
                        });
                    let mut models: Vec<String> = Vec::new();
                    if !agent_settings.model.is_empty() {
                        models.push(agent_settings.model.clone());
                    }
                    for model in &agent_settings.models {
                        if !models.contains(model) {
                            models.push(model.clone());
                        }
                    }
                    let current = if chat.model.is_empty() {
                        agent_settings.model.clone()
                    } else {
                        chat.model.clone()
                    };
                    egui::ComboBox::from_id_salt("ai-model")
                        .selected_text(if current.is_empty() {
                            "选择模型".to_owned()
                        } else {
                            current.clone()
                        })
                        // 选项文本使用 &str，避免依赖 &String 的转换实现
                        .show_ui(ui, |ui| {
                            for model in &models {
                                ui.selectable_value(&mut chat.model, model.clone(), model.as_str());
                            }
                        });
                    if !agent_settings.skills.is_empty() {
                        egui::ComboBox::from_id_salt("ai-skills")
                            .selected_text(format!("Skills ({})", chat.skills.len()))
                            .show_ui(ui, |ui| {
                                for skill in &agent_settings.skills {
                                    let mut checked = chat.skills.contains(&skill.name);
                                    if ui.checkbox(&mut checked, skill.name.as_str()).changed() {
                                        if checked {
                                            chat.skills.push(skill.name.clone());
                                        } else {
                                            chat.skills.retain(|name| name != &skill.name);
                                        }
                                    }
                                }
                            });
                    }
                    if ui.small_button("附加最近80行").clicked() {
                        attach = true;
                    }
                });
                let response = ui.add(
                    egui::TextEdit::multiline(&mut chat.draft)
                        .desired_rows(2)
                        .desired_width(f32::INFINITY)
                        .hint_text("提出问题，或描述你想处理的任务…（Enter 发送，Ctrl+Enter 换行）"),
                );
                if response.has_focus()
                    && ui.input(|i| {
                        i.key_pressed(egui::Key::Enter) && !i.modifiers.shift && !i.modifiers.ctrl
                    })
                {
                    chat.draft = chat.draft.trim_end_matches('\n').to_owned();
                    if !chat.draft.trim().is_empty() && !chat.busy && chat.pending.is_none() {
                        send = true;
                    }
                }
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(if chat.status.is_empty() {
                            if agent_settings.model.is_empty() {
                                "先设置模型，即可开始"
                            } else {
                                "仅发送主动附加的终端内容"
                            }
                        } else {
                            chat.status.as_str()
                        })
                        .size(10.0)
                        .color(pal.muted),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if chat.busy {
                            if ui.small_button("停止").clicked() {
                                stop = true;
                            }
                        } else if ui
                            .add_enabled(
                                !chat.draft.trim().is_empty() && chat.pending.is_none(),
                                egui::Button::new("发送"),
                            )
                            .clicked()
                        {
                            send = true;
                        }
                    });
                });
            });

        if close_panel {
            self.ai_open = false;
        }
        if remove_context {
            if let Some(chat) = self.ai.get_mut(&ai_key) {
                chat.context.clear();
            }
        }
        if attach {
            if let Some(index) = self.active_index() {
                let text = self.tabs[index].terminal.last_lines(80);
                if text.trim().is_empty() {
                    self.toast("终端还没有可附加的内容");
                } else {
                    let chat = self.ai.entry(ai_key.clone()).or_insert_with(AiChat::new);
                    chat.context = truncate(&text, 24_000);
                }
            } else {
                self.toast("先打开一个终端标签");
            }
        }
        if send {
            let model = self
                .ai
                .get(&ai_key)
                .and_then(|chat| {
                    if chat.model.is_empty() {
                        None
                    } else {
                        Some(chat.model.clone())
                    }
                })
                .unwrap_or_else(|| agent_settings.model.clone());
            if model.is_empty() {
                self.toast("请先设置模型");
                self.open_agent_config();
            } else {
                let (text, context, mode, skills) = {
                    let chat = self.ai.entry(ai_key.clone()).or_insert_with(AiChat::new);
                    (
                        chat.draft.trim().to_owned(),
                        chat.context.clone(),
                        chat.mode.clone(),
                        chat.skills.clone(),
                    )
                };
                if !text.is_empty() && text.len() <= 16_000 {
                    let chat = self.ai.entry(ai_key.clone()).or_insert_with(AiChat::new);
                    chat.messages.push(AiMessage {
                        role: "user".into(),
                        text: text.clone(),
                        result: None,
                        command: String::new(),
                        approval: String::new(),
                    });
                    chat.draft.clear();
                    chat.context.clear();
                    chat.busy = true;
                    chat.status = "正在思考…".into();
                    let input = json!({
                        "text": text,
                        "context": context,
                        "mode": mode,
                        "model": model,
                        "skills": skills
                    });
                    backend::spawn_chat(
                        self.agent.clone(),
                        ai_key.clone(),
                        input,
                        self.tasks_tx.clone(),
                        self.ctx.clone(),
                    );
                } else if text.len() > 16_000 {
                    self.toast("消息过长，请缩短后发送");
                }
            }
        }
        if let Some(approve) = resolve {
            let token = self
                .ai
                .get(&ai_key)
                .and_then(|chat| chat.pending.as_ref().and_then(|p| p["token"].as_str().map(str::to_owned)));
            if let Some(token) = token {
                if let Some(chat) = self.ai.get_mut(&ai_key) {
                    chat.busy = true;
                    chat.status = if approve {
                        "正在执行命令并分析…".into()
                    } else {
                        "正在拒绝命令…".into()
                    };
                }
                backend::spawn_resolve(
                    self.agent.clone(),
                    ai_key.clone(),
                    token,
                    approve,
                    self.tasks_tx.clone(),
                    self.ctx.clone(),
                );
            }
        }
        if stop {
            self.agent.stop(&ai_key);
            if let Some(chat) = self.ai.get_mut(&ai_key) {
                chat.status = "已请求停止，正在等待当前请求结束；远程进程可能仍在运行".into();
            }
        }
        if clear {
            let _ = self.agent.clear(&ai_key);
            self.ai.remove(&ai_key);
        }
        if open_config {
            self.open_agent_config();
        }
    }

    // ---------- 聊天室面板 ----------

    pub fn show_chat_panel(&mut self, ctx: &egui::Context) {
        let pal = self.palette.clone();
        let key = self
            .guest_room
            .clone()
            .or_else(|| self.active.clone());
        let active_ssh_connected = self
            .active_tab()
            .is_some_and(|tab| tab.status == TabStatus::Connected && !tab.is_local());
        let mut action: Option<ChatAction> = None;
        let mut close_panel = false;

        egui::SidePanel::right("chat-panel")
            .resizable(true)
            .default_width(340.0)
            .min_width(300.0)
            .max_width(560.0)
            .frame(
                egui::Frame::none()
                    .fill(pal.bg)
                    .inner_margin(egui::Margin::symmetric(12.0, 8.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("局域网聊天室").color(pal.accent).strong());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("×").clicked() {
                            close_panel = true;
                        }
                    });
                });
                ui.separator();
                let in_room = key
                    .as_deref()
                    .and_then(|key| self.rooms.get(key))
                    .is_some_and(|room| room.status["role"] == "host" || room.status["role"] == "guest");
                if !in_room {
                    ui.label(
                        RichText::new("为新 SSH 标签开一个房间，或输入房主地址加入。加入别人的房间不需要先连接服务器。")
                            .size(11.0)
                            .color(pal.muted),
                    );
                    ui.add_space(8.0);
                    ui.label(RichText::new("开一个房间").strong().size(12.0));
                    if !active_ssh_connected {
                        ui.label(
                            RichText::new("开房需要先连接一个 SSH 会话；加入别人的房间不需要。")
                                .size(10.0)
                                .color(pal.muted),
                        );
                    }
                    ui.add_enabled_ui(active_ssh_connected, |ui| {
                        ui.horizontal(|ui| {
                            ui.label("昵称");
                            ui.add(egui::TextEdit::singleline(&mut self.chat_host_name).desired_width(90.0));
                            ui.label("端口");
                            ui.add(egui::TextEdit::singleline(&mut self.chat_host_port).desired_width(70.0));
                            if ui.button("开启房间").clicked() {
                                action = Some(ChatAction::Host);
                            }
                        });
                    });
                    ui.add_space(10.0);
                    ui.separator();
                    ui.label(RichText::new("加入房间").strong().size(12.0));
                    ui.horizontal(|ui| {
                        ui.label("房主地址");
                        ui.add(egui::TextEdit::singleline(&mut self.chat_join_address).desired_width(130.0).hint_text("192.168.1.20"));
                    });
                    ui.horizontal(|ui| {
                        ui.label("端口");
                        ui.add(egui::TextEdit::singleline(&mut self.chat_join_port).desired_width(70.0));
                        ui.label("昵称");
                        ui.add(egui::TextEdit::singleline(&mut self.chat_join_name).desired_width(90.0));
                        if ui.button("加入").clicked() {
                            action = Some(ChatAction::Join);
                        }
                    });
                } else if let Some(room_key) = key.clone() {
                    if let Some(room) = self.rooms.get_mut(&room_key) {
                        let role = room.status["role"].as_str().unwrap_or("guest").to_owned();
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(room.status["room"].as_str().unwrap_or("房间"))
                                    .strong()
                                    .size(13.0),
                            );
                            ui.label(
                                RichText::new(room.status["address"].as_str().unwrap_or(""))
                                    .size(10.0)
                                    .color(pal.muted),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.small_button("离开").clicked() {
                                    action = Some(ChatAction::Leave);
                                }
                                ui.label(
                                    RichText::new(if role == "host" {
                                        "房主"
                                    } else if room.status["allowed"] == true {
                                        "可输入命令"
                                    } else {
                                        "访客"
                                    })
                                    .size(10.0)
                                    .color(pal.accent),
                                );
                            });
                        });
                        // 成员
                        if let Some(members) = room.status["members"].as_array().cloned() {
                            ScrollArea::vertical()
                                .id_salt("chat-members")
                                .max_height(96.0)
                                .show(ui, |ui| {
                                    for member in &members {
                                        let is_host = member["host"] == true;
                                        let name = member["name"].as_str().unwrap_or("访客");
                                        ui.horizontal(|ui| {
                                            ui.label(RichText::new(name).size(11.0));
                                            if role == "host" && !is_host {
                                                let id = member["id"].as_str().unwrap_or_default().to_owned();
                                                let mut allowed = member["allowed"] == true;
                                                if ui.checkbox(&mut allowed, "可输入").changed() {
                                                    action = Some(ChatAction::TogglePermission(id.clone(), allowed));
                                                }
                                                if ui.small_button("移出").clicked() {
                                                    action = Some(ChatAction::Kick(id));
                                                }
                                            } else if !is_host {
                                                ui.label(
                                                    RichText::new(if member["allowed"] == true { "可输入" } else { "只聊天" })
                                                        .size(10.0)
                                                        .color(pal.muted),
                                                );
                                            }
                                        });
                                    }
                                });
                        }
                        if role == "host" {
                            ui.horizontal(|ui| {
                                let mut sharing = room.status["sharing"] == true;
                                if ui.checkbox(&mut sharing, "共享我的终端输出").changed() {
                                    action = Some(ChatAction::ShareOutput(sharing));
                                }
                                if ui.small_button("全部允许").clicked() {
                                    action = Some(ChatAction::SetAll(true));
                                }
                                if ui.small_button("全部禁止").clicked() {
                                    action = Some(ChatAction::SetAll(false));
                                }
                            });
                        }
                        // 文件
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(format!("文件共享 {}", room.files.len())).size(11.0).strong());
                            if role == "host" {
                                let mut allow_upload = room.status["allowUpload"] != false;
                                if ui.checkbox(&mut allow_upload, "允许共享").changed() {
                                    action = Some(ChatAction::SetAllowUpload(allow_upload));
                                }
                            }
                            if role == "host" || room.status["allowUpload"] != false {
                                if ui.small_button("共享文件").clicked() {
                                    action = Some(ChatAction::ShareFile);
                                }
                            }
                        });
                        if !room.files.is_empty() {
                            ScrollArea::vertical()
                                .id_salt("chat-files")
                                .max_height(90.0)
                                .show(ui, |ui| {
                                    let my_id = room.status["id"].as_str().unwrap_or_default().to_owned();
                                    for file in &room.files {
                                        let id = file["id"].as_str().unwrap_or_default().to_owned();
                                        let name = file["name"].as_str().unwrap_or("文件").to_owned();
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new(format!(
                                                    "{name} · {} · {}",
                                                    file["from"].as_str().unwrap_or(""),
                                                    format_size(file["size"].as_u64().unwrap_or(0))
                                                ))
                                                .size(10.0),
                                            );
                                            if ui.small_button("下载").clicked() {
                                                action = Some(ChatAction::Download(id.clone(), name.clone()));
                                            }
                                            let mine = file["owner"].as_str() == Some(my_id.as_str());
                                            if role == "host" {
                                                if ui.small_button("移除").clicked() {
                                                    action = Some(ChatAction::DeleteFile(id.clone()));
                                                }
                                            } else if mine && ui.small_button("取消").clicked() {
                                                action = Some(ChatAction::UnshareFile(id.clone()));
                                            }
                                        });
                                    }
                                });
                        }
                        if !room.output.is_empty() {
                            egui::CollapsingHeader::new(RichText::new("终端镜像").size(11.0))
                                .id_salt("chat-output")
                                .default_open(role == "guest")
                                .show(ui, |ui| {
                                    let tail_text = truncate(&room.output, 4000);
                                    ui.label(RichText::new(tail_text).monospace().size(10.0));
                                });
                        }
                        ui.separator();
                        let messages_height = (ui.available_height() - 96.0).max(60.0);
                        let mut command_mode = room.mode == "command";
                        ScrollArea::vertical()
                            .id_salt("chat-messages")
                            .auto_shrink([false; 2])
                            .max_height(messages_height)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                for message in &room.messages {
                                    match message.kind.as_str() {
                                        "system" => {
                                            ui.label(
                                                RichText::new(&message.text)
                                                    .size(10.0)
                                                    .color(if message.warn { pal.accent } else { pal.muted }),
                                            );
                                        }
                                        "command" => {
                                            ui.label(
                                                RichText::new(format!("{}: {}", message.name, message.text))
                                                    .monospace()
                                                    .size(11.0)
                                                    .color(pal.accent),
                                            );
                                        }
                                        _ => {
                                            ui.label(
                                                RichText::new(format!("{}: {}", message.name, message.text))
                                                    .size(12.0)
                                                    .color(if message.own { pal.accent } else { pal.text }),
                                            );
                                        }
                                    }
                                    ui.add_space(2.0);
                                }
                            });
                        let can_command = role == "guest" && room.status["allowed"] == true;
                        if can_command {
                            ui.horizontal(|ui| {
                                if ui.selectable_label(!command_mode, "聊天").clicked() {
                                    room.mode = "chat".into();
                                    command_mode = false;
                                }
                                if ui.selectable_label(command_mode, "命令").clicked() {
                                    room.mode = "command".into();
                                    command_mode = true;
                                }
                            });
                        }
                        ui.horizontal(|ui| {
                            let response = ui.add(
                                egui::TextEdit::singleline(&mut room.input)
                                    .desired_width(ui.available_width() - 64.0)
                                    .hint_text(if command_mode {
                                        "输入要发给房主执行的命令…"
                                    } else {
                                        "说点什么…"
                                    }),
                            );
                            let submit = ui.button("发送").clicked()
                                || (response.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                            if submit {
                                let text = room.input.trim().to_owned();
                                if !text.is_empty() {
                                    room.input.clear();
                                    action = Some(if command_mode {
                                        ChatAction::Command(text)
                                    } else {
                                        ChatAction::Say(text)
                                    });
                                }
                            }
                        });
                    }
                }
            });

        if close_panel {
            self.chat_open = false;
        }
        let Some(action) = action else {
            return;
        };
        match action {
            ChatAction::Host => {
                if let Some(id) = self.active.clone() {
                    let port: u16 = self.chat_host_port.trim().parse().unwrap_or(45873);
                    let name = self.chat_host_name.trim().to_owned();
                    let service = self.chat_for(&id);
                    match service.host(port, &name) {
                        Ok(_) => self.toast("房间已开启，把地址发给朋友吧"),
                        Err(error) => self.toast(format!("开房失败：{error:#}")),
                    }
                }
            }
            ChatAction::Join => {
                let key = format!("shared-{}", uuid::Uuid::new_v4());
                let port: u16 = self.chat_join_port.trim().parse().unwrap_or(45873);
                let address = self.chat_join_address.trim().to_owned();
                let name = self.chat_join_name.trim().to_owned();
                let service = self.chat_for(&key);
                match service.join(&address, port, &name) {
                    Ok(status) => {
                        self.rooms.insert(
                            key.clone(),
                            RoomUi {
                                status,
                                ..RoomUi::default()
                            },
                        );
                        self.guest_room = Some(key);
                        self.toast("已加入房间");
                    }
                    Err(error) => {
                        self.chats.remove(&key);
                        self.toast(format!("加入失败：{error:#}"));
                    }
                }
            }
            ChatAction::Leave => {
                if let Some(key) = key {
                    if self.guest_room.as_deref() == Some(key.as_str()) {
                        if let Some(service) = self.chats.remove(&key) {
                            service.leave();
                        }
                        self.rooms.remove(&key);
                        self.guest_room = None;
                    } else if let Some(service) = self.chats.get(&key) {
                        service.leave();
                    }
                    self.toast("已离开房间");
                }
            }
            ChatAction::Say(text) => {
                if let Some(key) = key {
                    let service = self.chat_for(&key);
                    if let Err(error) = service.say(&text) {
                        self.toast(format!("发送失败：{error:#}"));
                    }
                }
            }
            ChatAction::Command(text) => {
                if let Some(key) = key {
                    let ok = backend::confirm(
                        "把命令发给房主执行？",
                        &format!("{text}\n\n命令会直接写入房主的终端，房主可能来不及确认。"),
                    );
                    if ok {
                        let service = self.chat_for(&key);
                        match service.command(&text) {
                            Ok(()) => self.toast("命令已发送"),
                            Err(error) => self.toast(format!("发送失败：{error:#}")),
                        }
                    }
                }
            }
            ChatAction::TogglePermission(id, allowed) => {
                if let Some(key) = key {
                    let service = self.chat_for(&key);
                    if let Err(error) = service.set_permission(&id, allowed) {
                        self.toast(format!("{error:#}"));
                    }
                }
            }
            ChatAction::Kick(id) => {
                if let Some(key) = key {
                    let ok = backend::confirm("把 TA 移出房间？", "移出后对方需要重新加入，权限也会重置。");
                    if ok {
                        let service = self.chat_for(&key);
                        if let Err(error) = service.kick(&id) {
                            self.toast(format!("{error:#}"));
                        }
                    }
                }
            }
            ChatAction::SetAll(allowed) => {
                if let Some(key) = key {
                    let service = self.chat_for(&key);
                    if let Err(error) = service.set_all(allowed) {
                        self.toast(format!("{error:#}"));
                    }
                }
            }
            ChatAction::ShareOutput(enabled) => {
                if let Some(key) = key {
                    let service = self.chat_for(&key);
                    if let Err(error) = service.share_output(enabled) {
                        self.toast(format!("{error:#}"));
                    }
                }
            }
            ChatAction::SetAllowUpload(allow) => {
                if let Some(key) = key {
                    let service = self.chat_for(&key);
                    if let Err(error) = service.set_allow_upload(allow) {
                        self.toast(format!("{error:#}"));
                    }
                }
            }
            ChatAction::ShareFile => {
                if let Some(key) = key {
                    if let Some(path) = backend::pick_file("选择要共享的文件") {
                        let service = self.chat_for(&key);
                        match service.share_file(path) {
                            Ok(_) => self.toast("文件已加入共享区"),
                            Err(error) => self.toast(format!("共享失败：{error:#}")),
                        }
                    }
                }
            }
            ChatAction::Download(id, name) => {
                if let Some(key) = key {
                    if let Some(path) = backend::save_file("保存共享文件", &name) {
                        let service = self.chat_for(&key);
                        match service.download(&id, path) {
                            Ok(()) => self.toast("开始下载共享文件"),
                            Err(error) => self.toast(format!("下载失败：{error:#}")),
                        }
                    }
                }
            }
            ChatAction::DeleteFile(id) => {
                if let Some(key) = key {
                    let ok = backend::confirm("从共享列表移除？", "只影响房间里的共享索引，不会删除任何人的本地文件。");
                    if ok {
                        let service = self.chat_for(&key);
                        if let Err(error) = service.delete_file(&id) {
                            self.toast(format!("{error:#}"));
                        }
                    }
                }
            }
            ChatAction::UnshareFile(id) => {
                if let Some(key) = key {
                    let service = self.chat_for(&key);
                    match service.unshare_file(&id) {
                        Ok(()) => self.toast("已取消共享"),
                        Err(error) => self.toast(format!("{error:#}")),
                    }
                }
            }
        }
    }

    // ---------- 监控面板 ----------

    pub fn show_monitor_panel(&mut self, ctx: &egui::Context) {
        let pal = self.palette.clone();
        egui::SidePanel::right("monitor-panel")
            .resizable(false)
            .exact_width(330.0)
            .frame(
                egui::Frame::none()
                    .fill(pal.surface)
                    .inner_margin(egui::Margin::symmetric(12.0, 10.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("服务器监控").color(pal.accent).strong());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("×").clicked() {
                            self.show_monitor = false;
                        }
                    });
                });
                ui.separator();
                let Some(id) = self.active_session_id() else {
                    ui.label(
                        RichText::new("打开一个已连接的 SSH 会话后查看实时监控。")
                            .size(11.0)
                            .color(pal.muted),
                    );
                    return;
                };
                let Some(ui_state) = self.monitor_ui.get(&id) else {
                    ui.label(RichText::new("等待采集…").size(11.0).color(pal.muted));
                    return;
                };
                if !ui_state.error.is_empty() {
                    ui.label(
                        RichText::new(&ui_state.error)
                            .size(11.0)
                            .color(Color32::from_rgb(0xb1, 0x42, 0x61)),
                    );
                }
                let Some(snapshot) = &ui_state.snapshot else {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new("正在采集服务器状态…").size(11.0).color(pal.muted));
                    });
                    return;
                };
                if snapshot["supported"] == false {
                    ui.label(
                        RichText::new(snapshot["reason"].as_str().unwrap_or("当前服务器不支持监控采集（需要 Linux /proc）"))
                            .size(11.0)
                            .color(pal.muted),
                    );
                    return;
                }
                ScrollArea::vertical()
                    .id_salt("monitor-scroll")
                    .auto_shrink([false; 2])
                    .show(ui, |ui| {
                        let cpu_text = snapshot["cpu"]
                            .as_f64()
                            .map(|value| format!("{value:.1}%"))
                            .unwrap_or_else(|| "采样中…".into());
                        ui.label(RichText::new(format!("CPU  {cpu_text}")).strong().size(12.0));
                        sparkline(ui, &ui_state.cpu, 100.0, Color32::from_rgb(0x25, 0x7d, 0xe0));
                        ui.label(
                            RichText::new(format!(
                                "{} 核 · 负载 {}",
                                snapshot["cores"],
                                snapshot["load"]
                                    .as_array()
                                    .map(|items| items
                                        .iter()
                                        .map(|v| format!("{:.2}", v.as_f64().unwrap_or(0.0)))
                                        .collect::<Vec<_>>()
                                        .join(" / "))
                                    .unwrap_or_default()
                            ))
                            .size(10.0)
                            .color(pal.muted),
                        );
                        ui.separator();
                        let mem_total = snapshot["mem"]["total"].as_f64().unwrap_or(0.0);
                        let mem_used = snapshot["mem"]["used"].as_f64().unwrap_or(0.0);
                        let mem_percent = if mem_total > 0.0 { mem_used / mem_total * 100.0 } else { 0.0 };
                        ui.label(RichText::new(format!("内存  {mem_percent:.0}%")).strong().size(12.0));
                        sparkline(ui, &ui_state.mem, 100.0, Color32::from_rgb(0x00, 0xb8, 0x94));
                        ui.label(
                            RichText::new(format!(
                                "{} / {}",
                                format_size(mem_used as u64),
                                format_size(mem_total as u64)
                            ))
                            .size(10.0)
                            .color(pal.muted),
                        );
                        ui.separator();
                        let rx = snapshot["net"]["rx"].as_f64();
                        let tx = snapshot["net"]["tx"].as_f64();
                        ui.label(
                            RichText::new(format!(
                                "网络  ↓ {}/s  ↑ {}/s",
                                rx.map(|v| format_size(v as u64)).unwrap_or_else(|| "—".into()),
                                tx.map(|v| format_size(v as u64)).unwrap_or_else(|| "—".into())
                            ))
                            .strong()
                            .size(12.0),
                        );
                        sparkline_dual(
                            ui,
                            &ui_state.rx,
                            &ui_state.tx,
                            Color32::from_rgb(0x25, 0x7d, 0xe0),
                            Color32::from_rgb(0xf4, 0x72, 0x30),
                        );
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("■ 接收 RX").size(10.0).color(Color32::from_rgb(0x25, 0x7d, 0xe0)));
                            ui.label(RichText::new("■ 发送 TX").size(10.0).color(Color32::from_rgb(0xf4, 0x72, 0x30)));
                        });
                        ui.separator();
                        ui.label(RichText::new("磁盘").strong().size(12.0));
                        if let Some(disks) = snapshot["disks"].as_array() {
                            for disk in disks {
                                let total = disk["total"].as_f64().unwrap_or(0.0);
                                let used = disk["used"].as_f64().unwrap_or(0.0);
                                let fraction = if total > 0.0 { (used / total) as f32 } else { 0.0 };
                                ui.label(
                                    RichText::new(format!(
                                        "{}  {} / {} · {:.0}%",
                                        disk["mount"].as_str().unwrap_or("/"),
                                        format_size(used as u64),
                                        format_size(total as u64),
                                        fraction * 100.0
                                    ))
                                    .size(10.0),
                                );
                                ui.add(egui::ProgressBar::new(fraction).desired_width(ui.available_width()));
                            }
                        }
                        ui.separator();
                        ui.label(RichText::new("进程 Top").strong().size(12.0));
                        if let Some(processes) = snapshot["processes"].as_array() {
                            for process in processes {
                                ui.label(
                                    RichText::new(format!(
                                        "{:>6}  {:<18} {:>5.1}%  {:>4.1}%",
                                        process["pid"],
                                        truncate(process["name"].as_str().unwrap_or(""), 18),
                                        process["cpu"].as_f64().unwrap_or(0.0),
                                        process["mem"].as_f64().unwrap_or(0.0)
                                    ))
                                    .monospace()
                                    .size(10.0),
                                );
                            }
                        }
                    });
            });
    }
}

pub fn join_remote(base: &str, name: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    if trimmed.is_empty() {
        format!("/{name}")
    } else {
        format!("{trimmed}/{name}")
    }
}

pub fn parent_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/".into(),
        Some(index) => trimmed[..index].to_owned(),
    }
}

pub fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

fn sparkline(ui: &mut egui::Ui, values: &[f32], max: f32, color: Color32) {
    let (response, painter) =
        ui.allocate_painter(egui::vec2(ui.available_width(), 44.0), egui::Sense::hover());
    let rect = response.rect;
    painter.rect_filled(rect, 4.0, ui.visuals().extreme_bg_color);
    if values.len() < 2 {
        return;
    }
    let points: Vec<egui::Pos2> = values
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let x = rect.left() + rect.width() * index as f32 / (values.len() - 1) as f32;
            let ratio = if max > 0.0 {
                (value / max).clamp(0.0, 1.0)
            } else {
                0.0
            };
            egui::pos2(x, rect.bottom() - 3.0 - ratio * (rect.height() - 6.0))
        })
        .collect();
    painter.add(egui::Shape::line(points, egui::Stroke::new(2.0, color)));
}

fn sparkline_dual(ui: &mut egui::Ui, first: &[f32], second: &[f32], color_a: Color32, color_b: Color32) {
    let (response, painter) =
        ui.allocate_painter(egui::vec2(ui.available_width(), 44.0), egui::Sense::hover());
    let rect = response.rect;
    painter.rect_filled(rect, 4.0, ui.visuals().extreme_bg_color);
    let max = first
        .iter()
        .chain(second.iter())
        .cloned()
        .fold(1024.0f32, f32::max);
    let draw = |values: &[f32], color: Color32| {
        if values.len() < 2 {
            return;
        }
        let points: Vec<egui::Pos2> = values
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let x = rect.left() + rect.width() * index as f32 / (values.len() - 1) as f32;
                let ratio = (value / max).clamp(0.0, 1.0);
                egui::pos2(x, rect.bottom() - 3.0 - ratio * (rect.height() - 6.0))
            })
            .collect();
        painter.add(egui::Shape::line(points, egui::Stroke::new(2.0, color)));
    };
    draw(first, color_a);
    draw(second, color_b);
}
