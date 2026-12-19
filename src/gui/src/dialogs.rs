//! 各类对话框：连接编辑、登录、验证码、转发、设置、AI 配置、历史、录制/回放、
//! SSH config 导入、known_hosts、密钥生成、MCP 接入说明、批量执行、在线编辑、文件夹上传、工具。
use crate::app::*;
use crate::backend;
use crate::terminal::TerminalView;
use eframe::egui::{self, Align, Color32, Layout, RichText, ScrollArea};
use mochi_ssh_core::model::ForwardRequest;
use mochi_ssh_core::Settings;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Instant;

fn centered(ctx: &egui::Context, title: &str, width: f32, add: impl FnOnce(&mut egui::Ui)) {
    egui::Window::new(title)
        .id(egui::Id::new(title))
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .default_width(width)
        .show(ctx, |ui| {
            add(ui);
        });
}

impl MochiApp {
    pub fn show_toasts(&self, ctx: &egui::Context) {
        if let Some((text, _)) = self.toasts.last() {
            egui::Area::new(egui::Id::new("mochi-toast"))
                .anchor(egui::Align2::CENTER_BOTTOM, [0.0, -40.0])
                .show(ctx, |ui| {
                    egui::Frame::none()
                        .fill(self.palette.text)
                        .rounding(8.0)
                        .inner_margin(egui::Margin::symmetric(14.0, 8.0))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(text)
                                    .color(self.palette.surface)
                                    .size(12.0),
                            );
                        });
                });
        }
    }

    pub fn open_settings_dialog(&mut self) {
        self.dialog = Some(Dialog::Settings(SettingsForm {
            theme: self.settings.theme.clone(),
            font_size: self.settings.font_size as f32,
            auto_reconnect: self.settings.auto_reconnect,
            mcp_allow_write: self.settings.mcp_allow_write,
            proxy_type: self.settings.proxy_type.clone(),
            proxy_host: self.settings.proxy_host.clone(),
            proxy_port: self.settings.proxy_port.to_string(),
        }));
    }

    pub fn open_forwarding_dialog(&mut self) {
        let ok = self
            .active_tab()
            .is_some_and(|tab| tab.status == TabStatus::Connected && !tab.is_local());
        if !ok {
            self.toast("连接服务器后即可创建端口转发");
            return;
        }
        self.dialog = Some(Dialog::Forwarding(ForwardingForm {
            kind: "local".into(),
            local_port: "8080".into(),
            remote_host: "127.0.0.1".into(),
            remote_port: "80".into(),
            bind_host: "127.0.0.1".into(),
            error: String::new(),
        }));
    }

    pub fn open_batch_dialog(&mut self) {
        let targets: Vec<String> = self
            .tabs
            .iter()
            .filter(|tab| tab.status == TabStatus::Connected && !tab.is_local())
            .map(|tab| tab.id.clone())
            .collect();
        if targets.is_empty() {
            self.toast("先连接至少一台服务器，再使用批量执行");
            return;
        }
        let mut selected = std::collections::HashMap::new();
        for id in targets {
            selected.insert(id, true);
        }
        self.dialog = Some(Dialog::Batch(BatchForm {
            command: String::new(),
            selected,
            results: Vec::new(),
            running: false,
            error: String::new(),
            summary: String::new(),
        }));
    }

    pub fn open_agent_config(&mut self) {
        let (settings, has_key) = {
            let store = self.store.lock().unwrap();
            (store.agent_settings(), store.has_agent_key())
        };
        self.dialog = Some(Dialog::AgentConfig(AgentConfigForm {
            base_url: settings.base_url.clone(),
            model: settings.model.clone(),
            api_key: String::new(),
            remember: has_key,
            clear_key: false,
            models: settings.models.clone(),
            skills: settings
                .skills
                .iter()
                .map(|skill| (skill.name.clone(), skill.content.clone()))
                .collect(),
            selected_model: settings.model.clone(),
            fetching: false,
            status: String::new(),
            error: String::new(),
        }));
    }

    pub fn open_sshconfig_import(&mut self) {
        let Some(path) = mochi_ssh_core::ssh_config::default_config_path() else {
            self.toast("无法确定用户主目录");
            return;
        };
        match mochi_ssh_core::ssh_config::import_file(&path) {
            Ok(hosts) => {
                if hosts.is_empty() {
                    self.toast("SSH config 里没有可导入的主机");
                    return;
                }
                let selected = vec![true; hosts.len()];
                self.dialog = Some(Dialog::SshConfigImport(SshConfigImportForm {
                    path: path.to_string_lossy().into_owned(),
                    hosts,
                    selected,
                    error: String::new(),
                }));
            }
            Err(error) => self.toast(format!("读取 SSH config 失败：{error}")),
        }
    }

    pub fn export_ssh_config_now(&mut self) {
        let Some(path) = backend::save_file("导出 SSH config", "config") else {
            return;
        };
        let text = backend::export_ssh_config(&self.store.lock().unwrap());
        match std::fs::write(&path, text) {
            Ok(()) => self.toast("SSH config 已导出"),
            Err(error) => self.toast(format!("导出失败：{error}")),
        }
    }

    pub fn show_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.dialog.take() else {
            return;
        };
        let keep = match &mut dialog {
            Dialog::Connection(form) => self.dialog_connection(ctx, form),
            Dialog::Login(form) => self.dialog_login(ctx, form),
            Dialog::Keyboard(form) => self.dialog_keyboard(ctx, form),
            Dialog::Forwarding(form) => self.dialog_forwarding(ctx, form),
            Dialog::Snippets(form) => self.dialog_snippets(ctx, form),
            Dialog::Settings(form) => self.dialog_settings(ctx, form),
            Dialog::AgentConfig(form) => self.dialog_agent_config(ctx, form),
            Dialog::History(form) => self.dialog_history(ctx, form),
            Dialog::Recordings(list) => self.dialog_recordings(ctx, list),
            Dialog::Replay(state) => self.dialog_replay(ctx, state),
            Dialog::SshConfigImport(form) => self.dialog_sshconfig(ctx, form),
            Dialog::KnownHosts(list) => self.dialog_known_hosts(ctx, list),
            Dialog::Keygen(form) => self.dialog_keygen(ctx, form),
            Dialog::KeygenResult { path, public_key } => {
                self.dialog_keygen_result(ctx, path, public_key)
            }
            Dialog::McpGuide => self.dialog_mcp_guide(ctx),
            Dialog::Batch(form) => self.dialog_batch(ctx, form),
            Dialog::Editor(state) => self.dialog_editor(ctx, state),
            Dialog::FolderUpload(plan) => self.dialog_folder_upload(ctx, plan),
            Dialog::Tools(form) => self.dialog_tools(ctx, form),
        };
        if keep && self.dialog.is_none() {
            self.dialog = Some(dialog);
        }
    }

    // ---------- 连接 / 登录 / 验证码 ----------

    fn save_connection(&mut self, form: &ConnectionForm) -> Result<Value, String> {
        let data = json!({
            "id": form.editing.clone().unwrap_or_default(),
            "name": form.name.clone(),
            "host": form.host.clone(),
            "port": form.port.clone(),
            "username": form.username.clone(),
            "auth": form.auth.clone(),
            "keyPath": form.key_path.clone(),
            "secret": form.secret.clone(),
            "group": form.group.clone(),
            "color": form.color.clone(),
            "terminalType": form.terminal_type.clone(),
            "remember": form.remember,
            "jump": form.jump.clone(),
            "forwards": form.original["forwards"].clone()
        });
        let saved = self
            .store
            .lock()
            .unwrap()
            .put_profile(&data)
            .map_err(|error| format!("{error:#}"))?;
        self.reload_state();
        let mut value = serde_json::to_value(&saved).map_err(|error| format!("{error:#}"))?;
        value["hasSecret"] = json!(
            self.profiles
                .iter()
                .find(|profile| profile["id"].as_str() == Some(saved.id.as_str()))
                .and_then(|profile| profile["hasSecret"].as_bool())
                .unwrap_or(false)
        );
        Ok(value)
    }

    fn dialog_connection(&mut self, ctx: &egui::Context, form: &mut ConnectionForm) -> bool {
        let pal = self.palette.clone();
        let profiles = self.profiles.clone();
        let encryption = self.encryption_available;
        let mut keep = true;
        let title = if form.editing.is_some() {
            "编辑连接"
        } else {
            "认识一台新服务器"
        };
        centered(ctx, title, 540.0, |ui| {
            ui.label("连接名称");
            ui.add(
                egui::TextEdit::singleline(&mut form.name)
                    .hint_text("例如：我的云上小屋")
                    .desired_width(f32::INFINITY),
            );
            ui.horizontal(|ui| {
                ui.label("主机");
                ui.add(
                    egui::TextEdit::singleline(&mut form.host)
                        .hint_text("192.168.1.100")
                        .desired_width(230.0),
                );
                ui.label("端口");
                ui.add(
                    egui::TextEdit::singleline(&mut form.port)
                        .desired_width(56.0),
                );
            });
            ui.horizontal(|ui| {
                ui.label("用户名");
                ui.add(
                    egui::TextEdit::singleline(&mut form.username)
                        .hint_text("root")
                        .desired_width(200.0),
                );
            });
            ui.horizontal(|ui| {
                ui.label("认证方式");
                egui::ComboBox::from_id_salt("conn-auth")
                    .selected_text(match form.auth.as_str() {
                        "key" => "私钥文件",
                        "agent" => "系统 SSH Agent",
                        _ => "密码",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut form.auth, "password".to_owned(), "密码");
                        ui.selectable_value(&mut form.auth, "key".to_owned(), "私钥文件");
                        ui.selectable_value(&mut form.auth, "agent".to_owned(), "系统 SSH Agent");
                    });
            });
            if form.auth == "key" {
                ui.horizontal(|ui| {
                    ui.label("私钥文件");
                    let width = (ui.available_width() - 150.0).max(80.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut form.key_path).desired_width(width),
                    );
                    if ui.button("选择文件").clicked() {
                        if let Some(path) = backend::pick_file("选择 SSH 私钥") {
                            form.key_path = path.to_string_lossy().into_owned();
                        }
                    }
                    if ui.button("生成密钥").clicked() {
                        form.generate_open = !form.generate_open;
                    }
                });
                if form.generate_open {
                    egui::Frame::none()
                        .fill(pal.bg)
                        .rounding(6.0)
                        .inner_margin(egui::Margin::same(8.0))
                        .show(ui, |ui| {
                            ui.label(RichText::new("生成 Ed25519 密钥（OpenSSH 格式）").strong().size(11.0));
                            ui.horizontal(|ui| {
                                ui.label("口令");
                                ui.add(
                                    egui::TextEdit::singleline(&mut form.gen_passphrase)
                                        .password(true)
                                        .desired_width(110.0),
                                );
                                ui.label("注释");
                                ui.add(
                                    egui::TextEdit::singleline(&mut form.gen_comment)
                                        .desired_width(120.0),
                                );
                                if ui.button("生成并保存").clicked() {
                                    form.gen_error.clear();
                                    form.gen_result = None;
                                    if let Some(path) =
                                        backend::save_file("保存 SSH 私钥", "mochi_ed25519")
                                    {
                                        match mochi_ssh_core::keys::generate(
                                            &form.gen_passphrase,
                                            &form.gen_comment,
                                        ) {
                                            Ok((private, public)) => {
                                                match std::fs::write(&path, private) {
                                                    Ok(()) => {
                                                        form.key_path =
                                                            path.to_string_lossy().into_owned();
                                                        form.gen_result =
                                                            Some((form.key_path.clone(), public));
                                                    }
                                                    Err(error) => {
                                                        form.gen_error =
                                                            format!("写入私钥失败：{error}");
                                                    }
                                                }
                                            }
                                            Err(error) => {
                                                form.gen_error = format!("生成密钥失败：{error:#}");
                                            }
                                        }
                                    }
                                }
                            });
                            if !form.gen_error.is_empty() {
                                ui.label(RichText::new(&form.gen_error).color(pal.accent).size(11.0));
                            }
                            if let Some((path, public)) = &form.gen_result {
                                ui.label(
                                    RichText::new(format!(
                                        "已保存到 {path}。公钥（加入服务器 ~/.ssh/authorized_keys）："
                                    ))
                                    .size(10.0)
                                    .color(pal.muted),
                                );
                                ui.label(RichText::new(public).monospace().size(10.0));
                                if ui.small_button("复制公钥").clicked()
                                    && backend::copy_to_clipboard(public)
                                {
                                    self.toast("公钥已复制");
                                }
                            }
                        });
                }
            }
            if form.auth != "agent" {
                ui.horizontal(|ui| {
                    ui.label(if form.auth == "key" {
                        "私钥口令（未加密可留空）"
                    } else {
                        "密码"
                    });
                    ui.add(
                        egui::TextEdit::singleline(&mut form.secret)
                            .password(true)
                            .desired_width(220.0),
                    );
                });
            }
            ui.label(
                RichText::new("跳板机（可选，按顺序勾选，最多 4 级；需事先保存跳板机凭据）")
                    .size(11.0)
                    .color(pal.muted),
            );
            ui.horizontal_wrapped(|ui| {
                for profile in &profiles {
                    let id = profile["id"].as_str().unwrap_or_default();
                    if Some(id) == form.editing.as_deref() {
                        continue;
                    }
                    let mut checked = form.jump.iter().any(|jump| jump == id);
                    let label = profile["name"].as_str().unwrap_or(id);
                    if ui.checkbox(&mut checked, label).changed() {
                        if checked {
                            if form.jump.len() < 4 {
                                form.jump.push(id.to_owned());
                            }
                        } else {
                            form.jump.retain(|jump| jump != id);
                        }
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label("分组");
                ui.add(
                    egui::TextEdit::singleline(&mut form.group).desired_width(110.0),
                );
                ui.label("颜色");
                egui::ComboBox::from_id_salt("conn-color")
                    .selected_text(match form.color.as_str() {
                        "mint" => "薄荷绿",
                        "lavender" => "芋泥紫",
                        "peach" => "奶杏橙",
                        _ => "樱花粉",
                    })
                    .show_ui(ui, |ui| {
                        for (value, label) in [
                            ("pink", "樱花粉"),
                            ("mint", "薄荷绿"),
                            ("lavender", "芋泥紫"),
                            ("peach", "奶杏橙"),
                        ] {
                            ui.selectable_value(&mut form.color, value.to_owned(), label);
                        }
                    });
                ui.label("终端");
                egui::ComboBox::from_id_salt("conn-term")
                    .selected_text(form.terminal_type.clone())
                    .show_ui(ui, |ui| {
                        for value in ["xterm-256color", "xterm", "vt100"] {
                            ui.selectable_value(&mut form.terminal_type, value.to_owned(), value);
                        }
                    });
            });
            ui.add_enabled_ui(encryption, |ui| {
                ui.checkbox(&mut form.remember, "用系统加密保存密码 / 私钥口令");
            });
            if !form.error.is_empty() {
                ui.label(RichText::new(&form.error).color(pal.accent).size(11.0));
            }
            ui.separator();
            ui.horizontal(|ui| {
                if form.editing.is_some() && ui.button("删除").clicked() {
                    let confirmed = backend::confirm(
                        "删除这个连接？",
                        "连接配置与已保存密码将被删除。",
                    );
                    if confirmed {
                        let id = form.editing.clone().unwrap_or_default();
                        match self.store.lock().unwrap().remove(&id) {
                            Ok(()) => {
                                self.reload_state();
                                keep = false;
                                self.toast("连接已删除");
                            }
                            Err(error) => form.error = format!("{error:#}"),
                        }
                    }
                }
                if ui.button("取消").clicked() {
                    keep = false;
                }
                if ui.button("仅保存").clicked() {
                    match self.save_connection(form) {
                        Ok(_) => {
                            keep = false;
                            self.toast("连接已收进你的空间");
                        }
                        Err(error) => form.error = error,
                    }
                }
                if ui.add(egui::Button::new("保存并连接")).clicked() {
                    match self.save_connection(form) {
                        Ok(saved) => {
                            let secret = form.secret.clone();
                            keep = false;
                            self.open_tab(saved, secret);
                        }
                        Err(error) => form.error = error,
                    }
                }
            });
        });
        keep
    }

    fn dialog_login(&mut self, ctx: &egui::Context, form: &mut LoginForm) -> bool {
        let pal = self.palette.clone();
        let mut keep = true;
        let mut connect_now = false;
        let title = format!(
            "连接 {}",
            form.profile["name"].as_str().unwrap_or("服务器")
        );
        centered(ctx, &title, 420.0, |ui| {
            ui.label(RichText::new(format!(
                "{}@{}",
                form.profile["username"].as_str().unwrap_or(""),
                form.profile["host"].as_str().unwrap_or("")
            ))
            .color(pal.muted)
            .size(11.0));
            ui.label(if form.profile["auth"] == "key" {
                "私钥口令（未加密的私钥请留空）"
            } else {
                "SSH 密码"
            });
            let response = ui.add(
                egui::TextEdit::singleline(&mut form.secret)
                    .password(true)
                    .desired_width(f32::INFINITY),
            );
            if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                connect_now = true;
            }
            if !form.error.is_empty() {
                ui.label(RichText::new(&form.error).color(pal.accent).size(11.0));
            }
            ui.horizontal(|ui| {
                if ui.button("取消").clicked() {
                    keep = false;
                }
                if ui.add(egui::Button::new("连接")).clicked() {
                    connect_now = true;
                }
            });
        });
        if connect_now {
            let profile = form.profile.clone();
            let secret = form.secret.clone();
            keep = false;
            self.open_tab(profile, secret);
        }
        keep
    }

    fn dialog_keyboard(&mut self, ctx: &egui::Context, form: &mut KeyboardForm) -> bool {
        let pal = self.palette.clone();
        let mut keep = true;
        let mut submit: Option<Option<Vec<String>>> = None;
        centered(ctx, "服务器需要验证", 420.0, |ui| {
            ui.label(RichText::new(&form.name).strong().size(12.0));
            if !form.instructions.is_empty() {
                ui.label(RichText::new(&form.instructions).size(11.0).color(pal.muted));
            }
            for (index, prompt_item) in form.prompts.iter().enumerate() {
                ui.label(RichText::new(&prompt_item.prompt).size(11.0));
                let answer = form.answers.get_mut(index);
                if let Some(answer) = answer {
                    ui.add(
                        egui::TextEdit::singleline(answer)
                            .password(!prompt_item.echo)
                            .desired_width(f32::INFINITY),
                    );
                }
            }
            ui.horizontal(|ui| {
                if ui.button("取消").clicked() {
                    submit = Some(None);
                    keep = false;
                }
                if ui.add(egui::Button::new("提交验证")).clicked() {
                    submit = Some(Some(form.answers.clone()));
                    keep = false;
                }
            });
        });
        if let Some(answer) = submit {
            if let Some(reply) = self.keyboard_reply.take() {
                let _ = reply.send(answer);
            }
        }
        keep
    }

    // ---------- 端口转发 ----------

    fn dialog_forwarding(&mut self, ctx: &egui::Context, form: &mut ForwardingForm) -> bool {
        let pal = self.palette.clone();
        let Some(index) = self.active_index() else {
            return false;
        };
        let tab_id = self.tabs[index].id.clone();
        let mut keep = true;
        let mut stop: Option<(String, u16)> = None;
        let mut auto_change: Option<(Value, bool)> = None;
        let forwards: Vec<Value> = self.tabs[index].forwards.clone();
        let profile_forwards: Vec<Value> = self.tabs[index].profile["forwards"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        centered(ctx, "端口转发", 520.0, |ui| {
            if forwards.is_empty() {
                ui.label(RichText::new("当前会话还没有转发。").size(11.0).color(pal.muted));
            }
            for forward in &forwards {
                let kind = forward["kind"].as_str().unwrap_or("local").to_owned();
                let summary = match kind.as_str() {
                    "dynamic" => format!("SOCKS5 127.0.0.1:{}", forward["localPort"]),
                    "remote" => format!(
                        "远程 {}:{} → 本机 127.0.0.1:{}",
                        forward["bindHost"].as_str().unwrap_or("127.0.0.1"),
                        forward["remotePort"],
                        forward["localPort"]
                    ),
                    _ => format!(
                        "本地 127.0.0.1:{} → {}:{}",
                        forward["localPort"],
                        forward["remoteHost"].as_str().unwrap_or("127.0.0.1"),
                        forward["remotePort"]
                    ),
                };
                let port = if kind == "remote" {
                    forward["remotePort"].as_u64().unwrap_or(0) as u16
                } else {
                    forward["localPort"].as_u64().unwrap_or(0) as u16
                };
                let mut auto = profile_forwards.iter().any(|saved| same_forward(saved, forward));
                ui.horizontal(|ui| {
                    ui.label(RichText::new(summary).size(11.0));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("停止").clicked() {
                            stop = Some((kind.clone(), port));
                        }
                        if ui.checkbox(&mut auto, "自动").changed() {
                            auto_change = Some((forward.clone(), auto));
                        }
                    });
                });
            }
            ui.separator();
            ui.horizontal(|ui| {
                ui.label("类型");
                egui::ComboBox::from_id_salt("fwd-kind")
                    .selected_text(match form.kind.as_str() {
                        "dynamic" => "动态 SOCKS5 (-D)",
                        "remote" => "远程转发 (-R)",
                        _ => "本地转发 (-L)",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut form.kind, "local".to_owned(), "本地转发 (-L)");
                        ui.selectable_value(&mut form.kind, "dynamic".to_owned(), "动态 SOCKS5 (-D)");
                        ui.selectable_value(&mut form.kind, "remote".to_owned(), "远程转发 (-R)");
                    });
            });
            ui.horizontal(|ui| {
                ui.label(if form.kind == "remote" {
                    "本机目标端口"
                } else {
                    "本地监听端口"
                });
                ui.add(egui::TextEdit::singleline(&mut form.local_port).desired_width(70.0));
                if form.kind != "dynamic" {
                    ui.label(if form.kind == "remote" {
                        "服务器监听端口"
                    } else {
                        "目标端口"
                    });
                    ui.add(egui::TextEdit::singleline(&mut form.remote_port).desired_width(70.0));
                }
            });
            if form.kind == "local" {
                ui.horizontal(|ui| {
                    ui.label("目标主机（从服务器访问）");
                    ui.add(egui::TextEdit::singleline(&mut form.remote_host).desired_width(180.0));
                });
            }
            if form.kind == "remote" {
                ui.horizontal(|ui| {
                    ui.label("服务器监听地址");
                    ui.add(egui::TextEdit::singleline(&mut form.bind_host).desired_width(180.0));
                });
            }
            if !form.error.is_empty() {
                ui.label(RichText::new(&form.error).color(pal.accent).size(11.0));
            }
            ui.horizontal(|ui| {
                if ui.button("关闭").clicked() {
                    keep = false;
                }
                if ui.add(egui::Button::new("创建安全隧道")).clicked() {
                    form.error.clear();
                    let request = ForwardRequest::validate(&json!({
                        "kind": form.kind.clone(),
                        "localPort": form.local_port.clone(),
                        "remoteHost": form.remote_host.clone(),
                        "remotePort": form.remote_port.clone(),
                        "bindHost": form.bind_host.clone()
                    }));
                    match request {
                        Ok(request) => match self.ssh.forward(&tab_id, request) {
                            Ok(result) => {
                                if let Some(tab) = self.tabs.get_mut(index) {
                                    tab.forwards.push(result);
                                }
                                form.error.clear();
                            }
                            Err(error) => form.error = format!("{error:#}"),
                        },
                        Err(error) => form.error = format!("{error:#}"),
                    }
                }
            });
        });
        if let Some((kind, port)) = stop {
            match self.ssh.stop_forward(&tab_id, &kind, port) {
                Ok(()) => {
                    if let Some(tab) = self.tabs.get_mut(index) {
                        tab.forwards.retain(|forward| {
                            let f_kind = forward["kind"].as_str().unwrap_or("local");
                            let f_port = if f_kind == "remote" {
                                forward["remotePort"].as_u64().unwrap_or(0) as u16
                            } else {
                                forward["localPort"].as_u64().unwrap_or(0) as u16
                            };
                            !(f_kind == kind && f_port == port)
                        });
                    }
                }
                Err(error) => self.toast(format!("停止转发失败：{error:#}")),
            }
        }
        if let Some((forward, auto)) = auto_change {
            self.set_forward_auto(index, &forward, auto);
        }
        keep
    }

    fn set_forward_auto(&mut self, index: usize, forward: &Value, auto: bool) {
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        let mut list: Vec<Value> = tab.profile["forwards"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        list.retain(|saved| !same_forward(saved, forward));
        if auto {
            list.push(json!({
                "kind": forward["kind"].as_str().unwrap_or("local"),
                "localPort": forward["localPort"].as_u64().unwrap_or(0),
                "remoteHost": forward["remoteHost"].as_str().unwrap_or("127.0.0.1"),
                "remotePort": forward["remotePort"].as_u64().unwrap_or(0),
                "bindHost": forward["bindHost"].as_str().unwrap_or("127.0.0.1")
            }));
        }
        let mut input = tab.profile.clone();
        input["forwards"] = json!(list);
        match self.store.lock().unwrap().put_profile(&input) {
            Ok(saved) => {
                if let Some(tab) = self.tabs.get_mut(index) {
                    if let Ok(mut value) = serde_json::to_value(&saved) {
                        value["hasSecret"] = tab.profile["hasSecret"].clone();
                        tab.profile = value;
                    }
                }
                self.reload_state();
                self.toast(if auto {
                    "连接时会自动启动此转发"
                } else {
                    "已取消自动启动"
                });
            }
            Err(error) => self.toast(format!("保存失败：{error:#}")),
        }
    }

    // ---------- 命令收藏 / 历史 / 设置 ----------

    fn dialog_snippets(&mut self, ctx: &egui::Context, form: &mut SnippetsForm) -> bool {
        let pal = self.palette.clone();
        let snippets = self.snippets.clone();
        let mut keep = true;
        let mut insert: Option<String> = None;
        let mut remove: Option<usize> = None;
        let mut add: Option<String> = None;
        centered(ctx, "命令收藏", 500.0, |ui| {
            if snippets.is_empty() {
                ui.label(RichText::new("暂时没有收藏。把常用命令写在下面吧。").size(11.0).color(pal.muted));
            }
            ScrollArea::vertical().id_salt("snippets").max_height(220.0).show(ui, |ui| {
                for (index, snippet) in snippets.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("{}：", snippet.name)).strong().size(11.0));
                        ui.label(RichText::new(&snippet.command).monospace().size(11.0));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.small_button("删除").clicked() {
                                remove = Some(index);
                            }
                            if ui.small_button("填入").clicked() {
                                insert = Some(snippet.command.clone());
                            }
                        });
                    });
                }
            });
            ui.separator();
            ui.horizontal(|ui| {
                ui.label("名称");
                ui.add(egui::TextEdit::singleline(&mut form.name).desired_width(130.0));
                ui.label("命令");
                ui.add(egui::TextEdit::singleline(&mut form.command).desired_width(200.0));
                if ui.button("收藏").clicked() {
                    let name = form.name.trim().to_owned();
                    let command = form.command.trim().to_owned();
                    if !name.is_empty() && !command.is_empty() {
                        add = Some(name);
                        // command 通过 form.command 保留，在闭包外统一保存
                    } else {
                        form.error = "请填写命令名称和内容".into();
                    }
                }
            });
            if !form.error.is_empty() {
                ui.label(RichText::new(&form.error).color(pal.accent).size(11.0));
            }
            ui.horizontal(|ui| {
                if ui.button("关闭").clicked() {
                    keep = false;
                }
            });
        });
        if let Some(command) = insert {
            if let Some(index) = self.active_index() {
                self.send_terminal_text(index, &command);
            } else {
                self.toast("先连接一个终端，再使用收藏命令");
            }
        }
        if let Some(index) = remove {
            let mut list = self.snippets.clone();
            list.remove(index);
            match self.store.lock().unwrap().save_snippets(list) {
                Ok(saved) => {
                    self.snippets = saved;
                    if let Some(Dialog::Snippets(form)) = self.dialog.as_mut() {
                        form.error.clear();
                    }
                }
                Err(error) => form.error = format!("保存失败：{error:#}"),
            }
            // 刷新对话框保持显示
            self.dialog = Some(Dialog::Snippets(SnippetsForm {
                name: form.name.clone(),
                command: form.command.clone(),
                error: form.error.clone(),
            }));
            keep = false;
        }
        if add.is_some() {
            let mut list = self.snippets.clone();
            list.push(mochi_ssh_core::Snippet {
                name: form.name.trim().to_owned(),
                command: form.command.clone(),
            });
            match self.store.lock().unwrap().save_snippets(list) {
                Ok(saved) => {
                    self.snippets = saved;
                    self.toast("命令已收藏");
                    self.dialog = Some(Dialog::Snippets(SnippetsForm {
                        name: String::new(),
                        command: String::new(),
                        error: String::new(),
                    }));
                    keep = false;
                }
                Err(error) => form.error = format!("保存失败：{error:#}"),
            }
        }
        keep
    }

    fn dialog_history(&mut self, ctx: &egui::Context, form: &mut HistoryForm) -> bool {
        let pal = self.palette.clone();
        let history = self.history.clone();
        let mut keep = true;
        let mut insert: Option<String> = None;
        let mut forget: Option<String> = None;
        centered(ctx, "命令历史", 460.0, |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut form.filter)
                    .hint_text("搜索命令…")
                    .desired_width(f32::INFINITY),
            );
            let filter = form.filter.trim().to_lowercase();
            ScrollArea::vertical().id_salt("history").max_height(320.0).show(ui, |ui| {
                let mut shown = 0;
                for command in &history {
                    if !filter.is_empty() && !command.to_lowercase().contains(&filter) {
                        continue;
                    }
                    shown += 1;
                    ui.horizontal(|ui| {
                        if ui
                            .button(RichText::new(command).monospace().size(11.0))
                            .clicked()
                        {
                            insert = Some(command.clone());
                        }
                        if ui.small_button("×").on_hover_text("删除这条历史").clicked() {
                            forget = Some(command.clone());
                        }
                    });
                }
                if shown == 0 {
                    ui.label(RichText::new("没有匹配的命令。").size(11.0).color(pal.muted));
                }
            });
            ui.horizontal(|ui| {
                if ui.button("关闭").clicked() {
                    keep = false;
                }
            });
        });
        if let Some(command) = insert {
            if let Some(index) = self.active_index() {
                self.send_terminal_text(index, &command);
                keep = false;
            } else {
                self.toast("先连接一个终端，再使用历史命令");
            }
        }
        if let Some(command) = forget {
            let list: Vec<String> = self
                .history
                .iter()
                .filter(|item| *item != &command)
                .cloned()
                .collect();
            match self.store.lock().unwrap().save_history(&json!(list)) {
                Ok(saved) => self.history = saved,
                Err(error) => self.toast(format!("保存失败：{error:#}")),
            }
        }
        keep
    }

    fn dialog_settings(&mut self, ctx: &egui::Context, form: &mut SettingsForm) -> bool {
        let pal = self.palette.clone();
        let encryption = self.encryption_available;
        let mut keep = true;
        let mut open_dialog: Option<Dialog> = None;
        let mut save = false;
        centered(ctx, "偏好设置", 520.0, |ui| {
            ui.label(RichText::new("工作台主题").size(11.0));
            ui.horizontal(|ui| {
                for (id, label) in [("mochi", "樱花奶油"), ("night", "晚安芋泥"), ("mint", "清新薄荷")] {
                    if ui.selectable_label(form.theme == id, label).clicked() {
                        form.theme = id.to_owned();
                    }
                }
            });
            ui.label(RichText::new(format!("终端字号 · {:.0} px", form.font_size)).size(11.0));
            ui.add(egui::Slider::new(&mut form.font_size, 12.0..=28.0));
            ui.checkbox(&mut form.auto_reconnect, "断线后自动重连（指数退避，最多尝试 3 次）");
            ui.separator();
            ui.label(RichText::new("外部 Agent（MCP）").strong().size(12.0));
            ui.label(
                RichText::new("在 Claude Desktop、Claude Code、Codex 等 Agent 中把 Mochi_SSH 添加为 MCP 服务器（Mochi_SSH --mcp），即可让它们使用这里保存的连接执行 SSH 操作。")
                    .size(10.0)
                    .color(pal.muted),
            );
            ui.checkbox(
                &mut form.mcp_allow_write,
                "允许外部 Agent 执行写入命令与文件修改（默认仅允许只读检查）",
            );
            ui.horizontal(|ui| {
                if ui.button("查看接入配置").clicked() {
                    open_dialog = Some(Dialog::McpGuide);
                }
                if ui.button("已知主机指纹").clicked() {
                    let hosts = self
                        .store
                        .lock()
                        .unwrap()
                        .known_hosts()
                        .iter()
                        .map(|entry| {
                            (
                                entry["host"].as_str().unwrap_or_default().to_owned(),
                                entry["fingerprint"].as_str().unwrap_or_default().to_owned(),
                            )
                        })
                        .collect();
                    open_dialog = Some(Dialog::KnownHosts(hosts));
                }
                if ui.button("生成 SSH 密钥").clicked() {
                    open_dialog = Some(Dialog::Keygen(KeygenForm {
                        passphrase: String::new(),
                        comment: String::new(),
                        error: String::new(),
                    }));
                }
                if ui.button("导入 SSH config").clicked() {
                    self.open_sshconfig_import();
                }
            });
            ui.separator();
            ui.label(RichText::new("代理设置").size(11.0));
            ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt("proxy-type")
                    .selected_text(match form.proxy_type.as_str() {
                        "socks5" => "SOCKS5",
                        "http" => "HTTP CONNECT",
                        _ => "不使用代理",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut form.proxy_type, "none".to_owned(), "不使用代理");
                        ui.selectable_value(&mut form.proxy_type, "socks5".to_owned(), "SOCKS5");
                        ui.selectable_value(&mut form.proxy_type, "http".to_owned(), "HTTP CONNECT");
                    });
                if form.proxy_type != "none" {
                    ui.label("主机");
                    ui.add(egui::TextEdit::singleline(&mut form.proxy_host).desired_width(130.0));
                    ui.label("端口");
                    ui.add(egui::TextEdit::singleline(&mut form.proxy_port).desired_width(60.0));
                }
            });
            ui.label(
                RichText::new(format!("系统凭据服务：{}", if encryption { "可用" } else { "不可用" }))
                    .size(10.0)
                    .color(pal.muted),
            );
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("取消").clicked() {
                    keep = false;
                }
                if ui.add(egui::Button::new("保存偏好")).clicked() {
                    save = true;
                }
            });
        });
        if let Some(dialog) = open_dialog {
            self.dialog = Some(dialog);
            keep = false;
        }
        if save {
            let value = json!({
                "theme": form.theme.clone(),
                "fontSize": form.font_size,
                "autoReconnect": form.auto_reconnect,
                "mcpAllowWrite": form.mcp_allow_write,
                "proxyType": form.proxy_type.clone(),
                "proxyHost": form.proxy_host.clone(),
                "proxyPort": form.proxy_port.clone(),
                "workspace": self.settings.workspace
            });
            let validated = Settings::validate(&value);
            match self.store.lock().unwrap().save_settings(validated) {
                Ok(_) => {
                    self.reload_state();
                    keep = false;
                    self.toast("偏好已保存，舒服最重要");
                }
                Err(error) => self.toast(format!("保存失败：{error:#}")),
            }
        }
        keep
    }

    // ---------- AI 模型配置 ----------

    fn dialog_agent_config(&mut self, ctx: &egui::Context, form: &mut AgentConfigForm) -> bool {
        let pal = self.palette.clone();
        let encryption = self.encryption_available;
        let mut keep = true;
        let mut fetch_models = false;
        let mut import = false;
        let mut save = false;
        let mut remove_skill: Option<usize> = None;
        centered(ctx, "模型设置与 Skill 导入", 540.0, |ui| {
            ui.label("接口 Base URL");
            ui.add(
                egui::TextEdit::singleline(&mut form.base_url)
                    .hint_text("https://api.openai.com/v1")
                    .desired_width(f32::INFINITY),
            );
            ui.label(RichText::new("填写接口根地址，程序会追加 /chat/completions；本机模型可使用 http://localhost。").size(10.0).color(pal.muted));
            ui.label("API Key（本机模型可留空；留空沿用已保存密钥）");
            ui.add(
                egui::TextEdit::singleline(&mut form.api_key)
                    .password(true)
                    .desired_width(f32::INFINITY),
            );
            ui.horizontal(|ui| {
                let options: Vec<String> = {
                    let mut list = form.models.clone();
                    if !form.model.is_empty() && !list.contains(&form.model) {
                        list.push(form.model.clone());
                    }
                    list
                };
                let selected_text = if form.selected_model.is_empty() {
                    "手动填写模型 ID…".to_owned()
                } else {
                    form.selected_model.clone()
                };
                egui::ComboBox::from_id_salt("agent-model-pick")
                    .selected_text(selected_text)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut form.selected_model, String::new(), "手动填写模型 ID…");
                        for model in &options {
                            ui.selectable_value(&mut form.selected_model, model.clone(), model.as_str());
                        }
                    });
                if ui
                    .add_enabled(!form.fetching, egui::Button::new(if form.fetching { "正在拉取…" } else { "拉取模型" }))
                    .clicked()
                {
                    fetch_models = true;
                }
            });
            if form.selected_model.is_empty() {
                ui.label("手动填写模型 ID");
                ui.add(
                    egui::TextEdit::singleline(&mut form.model)
                        .hint_text("例如服务商提供的模型 ID")
                        .desired_width(f32::INFINITY),
                );
            }
            if !form.status.is_empty() {
                ui.label(RichText::new(&form.status).size(10.0).color(pal.muted));
            }
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("已导入 {} 个 Skill", form.skills.len())).size(11.0));
                if ui.button("选择文件").clicked() {
                    import = true;
                }
            });
            ScrollArea::vertical().id_salt("agent-skills").max_height(110.0).show(ui, |ui| {
                for (index, (name, _content)) in form.skills.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(name).size(11.0));
                        if ui.small_button("移除").clicked() {
                            remove_skill = Some(index);
                        }
                    });
                }
            });
            ui.label(RichText::new("支持多选 Markdown 文件（最多 50 个，每个 ≤ 32 KB，总计 ≤ 512 KB）。").size(10.0).color(pal.muted));
            ui.separator();
            ui.add_enabled_ui(encryption, |ui| {
                ui.checkbox(&mut form.remember, "通过系统凭据服务保存密钥");
            });
            ui.checkbox(&mut form.clear_key, "清除已有密钥");
            if !form.error.is_empty() {
                ui.label(RichText::new(&form.error).color(pal.accent).size(11.0));
            }
            ui.horizontal(|ui| {
                if ui.button("取消").clicked() {
                    keep = false;
                }
                if ui.add(egui::Button::new("保存设置")).clicked() {
                    save = true;
                }
            });
        });
        if let Some(index) = remove_skill {
            if index < form.skills.len() {
                form.skills.remove(index);
            }
        }
        if import {
            if let Some(paths) = backend::pick_files("选择 Skill 文件") {
                match import_skill_paths(&paths, &mut form.skills) {
                    Ok(()) => form.error.clear(),
                    Err(error) => form.error = error,
                }
            }
        }
        if fetch_models {
            form.fetching = true;
            form.status = "正在请求模型服务…".into();
            form.error.clear();
            backend::spawn_models(
                self.agent.clone(),
                json!({"baseUrl": form.base_url.clone(), "apiKey": form.api_key.clone()}),
                self.tasks_tx.clone(),
                self.ctx.clone(),
            );
        }
        if save {
            let model = if form.selected_model.is_empty() {
                form.model.trim().to_owned()
            } else {
                form.selected_model.clone()
            };
            let skills: Vec<Value> = form
                .skills
                .iter()
                .map(|(name, content)| json!({"name": name, "content": content}))
                .collect();
            let input = json!({
                "baseUrl": form.base_url.clone(),
                "model": model,
                "models": form.models.clone(),
                "skills": skills,
                "apiKey": form.api_key.clone(),
                "remember": form.remember,
                "clearKey": form.clear_key
            });
            match self.agent.configure(&input) {
                Ok(_) => {
                    form.api_key.clear();
                    keep = false;
                    self.toast("模型设置已保存");
                }
                Err(error) => form.error = format!("{error:#}"),
            }
        }
        keep
    }

    // ---------- 录制与回放 ----------

    fn dialog_recordings(&mut self, ctx: &egui::Context, list: &mut Vec<Value>) -> bool {
        let pal = self.palette.clone();
        let mut keep = true;
        let mut play: Option<String> = None;
        centered(ctx, "会话录制", 480.0, |ui| {
            if list.is_empty() {
                ui.label(RichText::new("还没有录制文件。连接 SSH 后点击工具栏“录制”开始录制。").size(11.0).color(pal.muted));
            }
            ScrollArea::vertical().id_salt("recordings").max_height(300.0).show(ui, |ui| {
                for file in list.iter() {
                    let name = file["name"].as_str().unwrap_or_default().to_owned();
                    let size = file["size"].as_u64().unwrap_or(0);
                    let modified = file["modified"].as_u64().unwrap_or(0);
                    if ui
                        .button(RichText::new(format!(
                            "{name}  ·  {}  ·  {}",
                            format_size(size),
                            format_timestamp(modified)
                        ))
                        .size(11.0))
                        .clicked()
                    {
                        play = Some(name);
                    }
                }
            });
            ui.horizontal(|ui| {
                if ui.button("关闭").clicked() {
                    keep = false;
                }
            });
        });
        if let Some(name) = play {
            match backend::read_recording(&self.store.lock().unwrap(), &name) {
                Ok(data) => {
                    let events: Vec<(f64, String)> = data["events"]
                        .as_array()
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|event| {
                                    let array = event.as_array()?;
                                    let time = array.first()?.as_f64()?;
                                    let kind = array.get(1)?.as_str()?;
                                    let text = array.get(2)?.as_str()?;
                                    if kind != "o" {
                                        return None;
                                    }
                                    Some((time, text.to_owned()))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    self.dialog = Some(Dialog::Replay(ReplayState {
                        name,
                        view: TerminalView::new(80, 24),
                        events,
                        index: 0,
                        playing: true,
                        speed: 1.0,
                        anchor_time: 0.0,
                        anchor_at: None,
                        status: String::new(),
                    }));
                    keep = false;
                }
                Err(error) => self.toast(format!("读取录制失败：{error:#}")),
            }
        }
        keep
    }

    fn dialog_replay(&mut self, ctx: &egui::Context, state: &mut ReplayState) -> bool {
        let pal = self.palette.clone();
        // 推进回放
        if state.playing && !state.events.is_empty() {
            if state.anchor_at.is_none() {
                state.anchor_time = state.events[state.index.min(state.events.len() - 1)].0;
                state.anchor_at = Some(Instant::now());
            }
            if let Some(anchor_at) = state.anchor_at {
                let due = state.anchor_time + anchor_at.elapsed().as_secs_f64() * state.speed;
                while state.index < state.events.len() && state.events[state.index].0 <= due {
                    let text = state.events[state.index].1.clone();
                    state.view.process(&text);
                    state.index += 1;
                }
                if state.index >= state.events.len() {
                    state.playing = false;
                    state.status = "回放结束".into();
                }
            }
        }
        let mut keep = true;
        let title = format!("回放录制 · {}", state.name);
        centered(ctx, &title, 820.0, |ui| {
            let size = egui::vec2(780.0, 340.0);
            ui.allocate_ui_with_layout(
                size,
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    let _ = state.view.show(ui, &pal, 13.0, false);
                },
            );
            ui.horizontal(|ui| {
                if ui
                    .button(if state.playing { "暂停" } else { "继续" })
                    .clicked()
                {
                    state.playing = !state.playing;
                    state.status.clear();
                    if state.playing && state.index < state.events.len() {
                        state.anchor_time = state.events[state.index].0;
                        state.anchor_at = Some(Instant::now());
                    }
                }
                egui::ComboBox::from_id_salt("replay-speed")
                    .selected_text(format!("{}x", state.speed as i32))
                    .show_ui(ui, |ui| {
                        for speed in [1.0, 2.0, 4.0] {
                            if ui
                                .selectable_value(&mut state.speed, speed, format!("{}x", speed as i32))
                                .changed()
                            {
                                if state.index < state.events.len() {
                                    state.anchor_time = state.events[state.index].0;
                                    state.anchor_at = Some(Instant::now());
                                }
                            }
                        }
                    });
                if ui.button("重播").clicked() {
                    state.index = 0;
                    state.playing = true;
                    state.anchor_at = None;
                    state.status.clear();
                    state.view = TerminalView::new(80, 24);
                }
                ui.label(RichText::new(if state.status.is_empty() {
                    format!("{} / {} 段输出", state.index, state.events.len())
                } else {
                    state.status.clone()
                })
                .size(10.0)
                .color(pal.muted));
            });
            ui.horizontal(|ui| {
                if ui.button("关闭").clicked() {
                    keep = false;
                }
            });
        });
        keep
    }

    // ---------- SSH config / known_hosts / 密钥生成 / MCP ----------

    fn dialog_sshconfig(&mut self, ctx: &egui::Context, form: &mut SshConfigImportForm) -> bool {
        let pal = self.palette.clone();
        let mut keep = true;
        let mut apply = false;
        centered(ctx, "从 SSH config 导入", 520.0, |ui| {
            ui.label(RichText::new(&form.path).size(10.0).color(pal.muted));
            ScrollArea::vertical().id_salt("sshconfig-hosts").max_height(320.0).show(ui, |ui| {
                for (index, host) in form.hosts.iter().enumerate() {
                    if let Some(selected) = form.selected.get_mut(index) {
                        let mut label = format!(
                            "{} · {}@{}:{}",
                            host.alias,
                            host.user,
                            if host.host_name.is_empty() { &host.alias } else { &host.host_name },
                            if host.port == 0 { 22 } else { host.port }
                        );
                        if !host.identity_file.is_empty() {
                            label.push_str(" · 密钥");
                        }
                        if !host.proxy_jump.is_empty() {
                            label.push_str(&format!(" · 经 {}", host.proxy_jump));
                        }
                        ui.checkbox(selected, label);
                    }
                }
            });
            if !form.error.is_empty() {
                ui.label(RichText::new(&form.error).color(pal.accent).size(11.0));
            }
            ui.horizontal(|ui| {
                if ui.button("取消").clicked() {
                    keep = false;
                }
                if ui.add(egui::Button::new("导入所选")).clicked() {
                    apply = true;
                }
            });
        });
        if apply {
            let chosen: Vec<mochi_ssh_core::ssh_config::SshHostConfig> = form
                .hosts
                .iter()
                .enumerate()
                .filter(|(index, _)| form.selected.get(*index).copied().unwrap_or(false))
                .map(|(_, host)| host.clone())
                .collect();
            if chosen.is_empty() {
                form.error = "请至少选择一台主机".into();
            } else {
                let (added, skipped, warnings) = {
                    let mut store = self.store.lock().unwrap();
                    backend::apply_ssh_config(&mut store, &chosen)
                };
                self.reload_state();
                keep = false;
                self.toast(format!(
                    "已导入 {added} 个连接，跳过 {skipped} 个{}",
                    warnings.first().map(|w| format!("；{w}")).unwrap_or_default()
                ));
            }
        }
        keep
    }

    fn dialog_known_hosts(&mut self, ctx: &egui::Context, list: &mut Vec<(String, String)>) -> bool {
        let pal = self.palette.clone();
        let mut keep = true;
        let mut forget: Option<String> = None;
        centered(ctx, "已知主机指纹", 520.0, |ui| {
            if list.is_empty() {
                ui.label(RichText::new("还没有记录过任何服务器指纹。").size(11.0).color(pal.muted));
            }
            ScrollArea::vertical().id_salt("known-hosts").max_height(300.0).show(ui, |ui| {
                for (host, fingerprint) in list.iter() {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("{host}\n{fingerprint}")).size(10.0).monospace());
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.small_button("删除").clicked() {
                                forget = Some(host.clone());
                            }
                        });
                    });
                }
            });
            ui.label(RichText::new("删除后下次连接会重新确认服务器身份。").size(10.0).color(pal.muted));
            if ui.button("关闭").clicked() {
                keep = false;
            }
        });
        if let Some(host) = forget {
            let _ = self.store.lock().unwrap().forget_host(&host);
            let updated: Vec<(String, String)> = self
                .store
                .lock()
                .unwrap()
                .known_hosts()
                .iter()
                .map(|entry| {
                    (
                        entry["host"].as_str().unwrap_or_default().to_owned(),
                        entry["fingerprint"].as_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect();
            *list = updated;
            self.toast("已删除指纹");
        }
        keep
    }

    fn dialog_keygen(&mut self, ctx: &egui::Context, form: &mut KeygenForm) -> bool {
        let pal = self.palette.clone();
        let mut keep = true;
        let mut generate = false;
        centered(ctx, "生成新的 SSH 密钥", 460.0, |ui| {
            ui.label(RichText::new("Ed25519 · OpenSSH 格式，保存在你选择的位置。").size(11.0).color(pal.muted));
            ui.label("口令（可留空）");
            ui.add(egui::TextEdit::singleline(&mut form.passphrase).password(true).desired_width(f32::INFINITY));
            ui.label("注释（可选）");
            ui.add(egui::TextEdit::singleline(&mut form.comment).desired_width(f32::INFINITY));
            if !form.error.is_empty() {
                ui.label(RichText::new(&form.error).color(pal.accent).size(11.0));
            }
            ui.horizontal(|ui| {
                if ui.button("取消").clicked() {
                    keep = false;
                }
                if ui.add(egui::Button::new("生成并保存")).clicked() {
                    generate = true;
                }
            });
        });
        if generate {
            match mochi_ssh_core::keys::generate(&form.passphrase, &form.comment) {
                Ok((private, public)) => {
                    if let Some(path) = backend::save_file("保存 SSH 私钥", "mochi_ed25519") {
                        match std::fs::write(&path, private) {
                            Ok(()) => {
                                #[cfg(unix)]
                                {
                                    use std::os::unix::fs::PermissionsExt;
                                    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
                                }
                                self.dialog = Some(Dialog::KeygenResult {
                                    path: path.to_string_lossy().into_owned(),
                                    public_key: public,
                                });
                                keep = false;
                            }
                            Err(error) => form.error = format!("写入失败：{error}"),
                        }
                    } else {
                        keep = false;
                    }
                }
                Err(error) => form.error = format!("{error:#}"),
            }
        }
        keep
    }

    fn dialog_keygen_result(&mut self, ctx: &egui::Context, path: &mut String, public_key: &mut String) -> bool {
        let pal = self.palette.clone();
        let mut keep = true;
        centered(ctx, "密钥已生成", 520.0, |ui| {
            ui.label(RichText::new(format!("私钥已保存到：{path}")).size(11.0).color(pal.muted));
            ui.label("公钥（添加到服务器的 ~/.ssh/authorized_keys）");
            ui.label(RichText::new(public_key.as_str()).monospace().size(11.0));
            ui.horizontal(|ui| {
                if ui.button("复制公钥").clicked() && backend::copy_to_clipboard(public_key) {
                    self.toast("公钥已复制");
                }
                if ui.button("关闭").clicked() {
                    keep = false;
                }
            });
        });
        keep
    }

    fn dialog_mcp_guide(&mut self, ctx: &egui::Context) -> bool {
        let pal = self.palette.clone();
        let exe = std::env::current_exe()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "Mochi_SSH.exe".into());
        let desktop = serde_json::to_string_pretty(&json!({
            "mcpServers": {"mochi": {"command": exe.clone(), "args": ["--mcp"]}}
        }))
        .unwrap_or_default();
        let codex = format!(
            "[mcp_servers.mochi]\ncommand = {}\nargs = [\"--mcp\"]",
            serde_json::to_string(&exe).unwrap_or_else(|_| "\"Mochi_SSH.exe\"".into())
        );
        let quoted = if exe.contains(char::is_whitespace) || exe.contains('"') {
            format!("\"{}\"", exe.replace('"', "\\\""))
        } else {
            exe.clone()
        };
        let claude_cmd = format!("claude mcp add mochi -- {quoted} --mcp");
        let allow = self.settings.mcp_allow_write;
        let mut keep = true;
        let mut copy_text: Option<String> = None;
        centered(ctx, "接入外部 Agent（MCP）", 620.0, |ui| {
            ui.label(RichText::new(format!("启动方式：{exe} --mcp")).size(11.0).color(pal.muted));
            ui.label(
                RichText::new(if allow {
                    "当前权限：只读命令自动执行，写入命令与文件修改已允许"
                } else {
                    "当前权限：仅只读检查命令自动执行，写入操作会被拒绝（可在偏好设置中修改）"
                })
                .size(11.0)
                .color(pal.accent),
            );
            ui.label(
                RichText::new("首次连接某台服务器前，请先在 Mochi_SSH 桌面端确认主机指纹；stdio 模式不支持 OTP 交互验证。")
                    .size(10.0)
                    .color(pal.muted),
            );
            ui.separator();
            for (title, text) in [
                ("Claude Desktop（claude_desktop_config.json）", desktop),
                ("Claude Code 命令", claude_cmd),
                ("Codex（~/.codex/config.toml）", codex),
            ] {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(title).strong().size(11.0));
                    if ui.small_button("复制").clicked() {
                        copy_text = Some(text.clone());
                    }
                });
                ui.label(RichText::new(text).monospace().size(10.0));
                ui.separator();
            }
            ui.label(
                RichText::new("可用工具：list_connections、connect、list_sessions、disconnect、exec、read_terminal、sftp_list、sftp_read、monitor；开启写入后还包括 sftp_write、sftp_upload、sftp_download、forward_start、forward_stop。")
                    .size(10.0)
                    .color(pal.muted),
            );
            if ui.button("关闭").clicked() {
                keep = false;
            }
        });
        if let Some(text) = copy_text {
            if backend::copy_to_clipboard(&text) {
                self.toast("已复制配置");
            }
        }
        keep
    }

    // ---------- 批量执行 / 在线编辑 / 文件夹上传 / 工具 ----------

    fn dialog_batch(&mut self, ctx: &egui::Context, form: &mut BatchForm) -> bool {
        let pal = self.palette.clone();
        let targets: Vec<(String, String)> = self
            .tabs
            .iter()
            .filter(|tab| !tab.is_local() && matches!(tab.status, TabStatus::Connected | TabStatus::Connecting))
            .map(|tab| {
                (
                    tab.id.clone(),
                    format!(
                        "{} · {}@{}",
                        tab.title,
                        tab.profile["username"].as_str().unwrap_or(""),
                        tab.profile["host"].as_str().unwrap_or("")
                    ),
                )
            })
            .collect();
        let mut keep = true;
        let mut run = false;
        let mut copy_text: Option<String> = None;
        let mut export_text: Option<String> = None;
        centered(ctx, "批量执行", 620.0, |ui| {
            ui.label(RichText::new("命令通过独立通道发送，不继承交互终端的目录与环境。").size(10.0).color(pal.muted));
            ScrollArea::vertical().id_salt("batch-targets").max_height(130.0).show(ui, |ui| {
                for (id, label) in &targets {
                    let checked = form.selected.entry(id.clone()).or_insert(false);
                    ui.checkbox(checked, label);
                }
            });
            ui.label("要执行的命令");
            ui.add(
                egui::TextEdit::multiline(&mut form.command)
                    .desired_rows(3)
                    .desired_width(f32::INFINITY)
                    .hint_text("例如：uptime && df -h"),
            );
            if !form.error.is_empty() {
                ui.label(RichText::new(&form.error).color(pal.accent).size(11.0));
            }
            ui.horizontal(|ui| {
                if ui.button("关闭").clicked() {
                    keep = false;
                }
                if ui
                    .add_enabled(!form.running, egui::Button::new(if form.running { "执行中…" } else { "在所选主机执行" }))
                    .clicked()
                {
                    run = true;
                }
                if !form.summary.is_empty() {
                    if ui.button("复制全部结果").clicked() {
                        copy_text = Some(form.summary.clone());
                    }
                    if ui.button("导出文本").clicked() {
                        export_text = Some(form.summary.clone());
                    }
                }
            });
            if !form.results.is_empty() {
                ui.separator();
                ScrollArea::vertical().id_salt("batch-results").max_height(220.0).show(ui, |ui| {
                    for (tab_id, result) in &form.results {
                        let name = self
                            .tabs
                            .iter()
                            .find(|tab| &tab.id == tab_id)
                            .map(|tab| tab.title.clone())
                            .unwrap_or_else(|| tab_id.clone());
                        ui.label(RichText::new(name).strong().size(11.0));
                        match result {
                            Ok(value) => {
                                let code = value["exitCode"].as_i64();
                                let failed = value["timedOut"] == true
                                    || value["cancelled"] == true
                                    || code.is_some_and(|code| code != 0);
                                let status = if value["timedOut"] == true {
                                    "超时".to_owned()
                                } else if value["cancelled"] == true {
                                    "已取消".to_owned()
                                } else if let Some(code) = code {
                                    format!("退出码 {code}")
                                } else {
                                    "完成（无退出码）".to_owned()
                                };
                                ui.label(
                                    RichText::new(format!("{status}{}", if value["truncated"] == true { " · 输出已截断" } else { "" }))
                                        .size(10.0)
                                        .color(if failed { Color32::from_rgb(0xb1, 0x42, 0x61) } else { pal.muted }),
                                );
                                let output = format!(
                                    "{}{}",
                                    value["stdout"].as_str().unwrap_or(""),
                                    if value["stderr"].as_str().unwrap_or("").is_empty() {
                                        String::new()
                                    } else {
                                        format!("\n[stderr]\n{}", value["stderr"].as_str().unwrap_or(""))
                                    }
                                );
                                ui.label(
                                    RichText::new(if output.is_empty() { "(无输出)" } else { output.as_str() })
                                        .monospace()
                                        .size(10.0),
                                );
                            }
                            Err(error) => {
                                ui.label(
                                    RichText::new(format!("失败：{error}"))
                                        .size(10.0)
                                        .color(Color32::from_rgb(0xb1, 0x42, 0x61)),
                                );
                            }
                        }
                        ui.separator();
                    }
                });
            }
        });
        if run {
            let command = form.command.trim().to_owned();
            let selected: Vec<String> = targets
                .iter()
                .filter(|(id, _)| form.selected.get(id).copied().unwrap_or(false))
                .map(|(id, _)| id.clone())
                .collect();
            if selected.is_empty() {
                form.error = "至少选择一台已连接的主机".into();
            } else if command.is_empty() {
                form.error = "请输入要执行的命令".into();
            } else {
                form.error.clear();
                form.running = true;
                form.results.clear();
                form.summary.clear();
                backend::spawn_batch(
                    self.ssh.clone(),
                    selected,
                    command,
                    self.tasks_tx.clone(),
                    self.ctx.clone(),
                );
            }
        }
        if let Some(text) = copy_text {
            if backend::copy_to_clipboard(&text) {
                self.toast("已复制批量执行结果");
            }
        }
        if let Some(text) = export_text {
            if let Some(path) = backend::save_file("导出批量执行结果", "Mochi_SSH-batch.txt") {
                match std::fs::write(path, text) {
                    Ok(()) => self.toast("批量执行结果已导出"),
                    Err(error) => self.toast(format!("导出失败：{error}")),
                }
            }
        }
        keep
    }

    fn dialog_editor(&mut self, ctx: &egui::Context, state: &mut EditorState) -> bool {
        let pal = self.palette.clone();
        let mut keep = true;
        let mut save: Option<bool> = None;
        let mut reload = false;
        let title = format!("编辑 {}", state.name);
        centered(ctx, &title, 760.0, |ui| {
            ui.label(RichText::new(&state.path).size(10.0).color(pal.muted));
            ScrollArea::vertical().id_salt("editor-scroll").max_height(380.0).show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut state.text)
                        .code_editor()
                        .desired_rows(18)
                        .desired_width(f32::INFINITY),
                );
            });
            let dirty = state.text != state.saved;
            ui.label(
                RichText::new(format!(
                    "{} 字节{}",
                    state.text.len(),
                    if dirty { " · 已修改" } else { "" }
                ))
                .size(10.0)
                .color(pal.muted),
            );
            if !state.message.is_empty() {
                ui.label(RichText::new(&state.message).size(10.0).color(pal.accent));
            }
            if !state.error.is_empty() {
                ui.label(RichText::new(&state.error).size(11.0).color(Color32::from_rgb(0xb1, 0x42, 0x61)));
            }
            ui.horizontal(|ui| {
                if ui.button("关闭").clicked() {
                    let ok = !(state.text != state.saved)
                        || backend::confirm("内容尚未保存", "确定关闭并放弃修改吗？");
                    if ok {
                        keep = false;
                    }
                }
                if ui.button("重新加载").clicked() {
                    reload = true;
                }
                if ui.add(egui::Button::new("保存")).clicked() {
                    save = Some(false);
                }
                if state.conflict && ui.button("覆盖保存").clicked() {
                    save = Some(true);
                }
            });
        });
        if reload {
            match self.ssh.read_file(&state.tab_id, &state.path) {
                Ok(file) => {
                    let content = file["content"].as_str().unwrap_or_default().to_owned();
                    state.text = content.clone();
                    state.saved = content;
                    state.mtime = file["mtime"].as_u64().unwrap_or(0);
                    state.size = file["size"].as_u64().unwrap_or(0);
                    state.error.clear();
                    state.message = "已重新加载".into();
                    state.conflict = false;
                }
                Err(error) => state.error = format!("{error:#}"),
            }
        }
        if let Some(force) = save {
            state.error.clear();
            state.message.clear();
            if state.text.len() > 2 * 1024 * 1024 {
                state.error = "内容超过 2 MB，无法在线保存".into();
            } else {
                match self.ssh.write_file(
                    &state.tab_id,
                    &state.path,
                    &state.text,
                    state.mtime,
                    state.size,
                    force,
                ) {
                    Ok(result) => {
                        state.saved = state.text.clone();
                        state.mtime = result["mtime"].as_u64().unwrap_or(0);
                        state.size = result["size"].as_u64().unwrap_or(state.text.len() as u64);
                        state.message = "已保存".into();
                        state.conflict = false;
                        self.toast(format!("{} 已保存", state.name));
                    }
                    Err(error) => {
                        let text = format!("{error:#}");
                        if text.contains("已被其他人修改") {
                            state.conflict = true;
                        }
                        state.error = text;
                    }
                }
            }
        }
        keep
    }

    fn dialog_folder_upload(&mut self, ctx: &egui::Context, plan: &mut FolderPlan) -> bool {
        let conflicts = plan.files.iter().filter(|(_, exists)| *exists).count();
        let total: u64 = plan.files.len() as u64;
        let mut choice: Option<bool> = None;
        let mut cancel = false;
        centered(ctx, "上传文件夹", 460.0, |ui| {
            ui.label(
                RichText::new(format!(
                    "将上传文件夹 {} 的 {total} 个文件到 {}，其中 {conflicts} 个已存在。",
                    plan.root_name, plan.remote_base
                ))
                .size(11.0),
            );
            ui.horizontal(|ui| {
                if ui.button("取消").clicked() {
                    cancel = true;
                }
                if conflicts > 0 {
                    if ui.button("跳过已存在的").clicked() {
                        choice = Some(false);
                    }
                    if ui.add(egui::Button::new("全部覆盖")).clicked() {
                        choice = Some(true);
                    }
                } else if ui.add(egui::Button::new("开始上传")).clicked() {
                    choice = Some(true);
                }
            });
        });
        if cancel {
            return false;
        }
        if let Some(overwrite) = choice {
            backend::spawn_folder_upload(
                self.ssh.clone(),
                plan.tab_id.clone(),
                plan.local_root.clone(),
                plan.remote_base.clone(),
                overwrite,
                self.tasks_tx.clone(),
                self.ctx.clone(),
            );
            self.toast("已开始上传文件夹");
            return false;
        }
        true
    }

    fn dialog_tools(&mut self, ctx: &egui::Context, form: &mut ToolsForm) -> bool {
        let pal = self.palette.clone();
        let mut keep = true;
        let mut run_tcp = false;
        let mut run_http = false;
        let mut open_url: Option<String> = None;
        let mut start_tunnel = false;
        centered(ctx, "浏览器与服务测试", 640.0, |ui| {
            ScrollArea::vertical().id_salt("tools").max_height(520.0).show(ui, |ui| {
                ui.label(RichText::new("打开网页（系统浏览器）").strong().size(12.0));
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut form.browser_url)
                            .hint_text("https://example.com 或 1Panel 完整地址")
                            .desired_width(420.0),
                    );
                    if ui.button("打开").clicked() {
                        open_url = Some(form.browser_url.trim().to_owned());
                    }
                });
                ui.label(RichText::new("内嵌网页已移除：网页在系统浏览器中打开；内网服务可先通过下方 SSH 转发访问 127.0.0.1。").size(10.0).color(pal.muted));
                ui.separator();
                ui.label(RichText::new("端口测试").strong().size(12.0));
                ui.horizontal(|ui| {
                    ui.label("主机");
                    ui.add(egui::TextEdit::singleline(&mut form.tcp_host).desired_width(160.0));
                    ui.label("端口");
                    ui.add(egui::TextEdit::singleline(&mut form.tcp_port).desired_width(70.0));
                    if ui.add_enabled(!form.running, egui::Button::new("检测端口")).clicked() {
                        run_tcp = true;
                    }
                });
                ui.label(RichText::new(&form.tcp_result).monospace().size(11.0));
                ui.separator();
                ui.label(RichText::new("HTTP 测试").strong().size(12.0));
                ui.horizontal(|ui| {
                    egui::ComboBox::from_id_salt("http-method")
                        .selected_text(form.http_method.clone())
                        .show_ui(ui, |ui| {
                            for method in ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"] {
                                ui.selectable_value(&mut form.http_method, method.to_owned(), method);
                            }
                        });
                    ui.add(
                        egui::TextEdit::singleline(&mut form.http_url)
                            .hint_text("http://服务器:端口/api/health")
                            .desired_width(420.0),
                    );
                });
                ui.label("请求头（JSON 对象）");
                ui.add(egui::TextEdit::multiline(&mut form.http_headers).desired_rows(2).desired_width(f32::INFINITY));
                ui.label("请求正文");
                ui.add(egui::TextEdit::multiline(&mut form.http_body).desired_rows(3).desired_width(f32::INFINITY));
                if ui.add_enabled(!form.running, egui::Button::new("发送请求")).clicked() {
                    run_http = true;
                }
                ScrollArea::vertical().id_salt("http-result").max_height(120.0).show(ui, |ui| {
                    ui.label(RichText::new(&form.http_result).monospace().size(10.0));
                });
                ui.separator();
                ui.label(RichText::new("SSH 转发访问内网服务").strong().size(12.0));
                ui.label(RichText::new("通过当前已连接会话建立本地转发，并在系统浏览器打开。转发可稍后在“转发”中停止，随会话关闭而结束。").size(10.0).color(pal.muted));
                ui.horizontal(|ui| {
                    ui.label("服务地址");
                    ui.add(egui::TextEdit::singleline(&mut form.tunnel_remote_host).desired_width(130.0));
                    ui.label("服务端口");
                    ui.add(egui::TextEdit::singleline(&mut form.tunnel_remote_port).desired_width(60.0));
                    ui.label("本地端口");
                    ui.add(egui::TextEdit::singleline(&mut form.tunnel_local_port).desired_width(60.0));
                });
                ui.horizontal(|ui| {
                    ui.label("协议");
                    egui::ComboBox::from_id_salt("tunnel-scheme").selected_text(form.tunnel_scheme.clone()).show_ui(ui, |ui| {
                        ui.selectable_value(&mut form.tunnel_scheme, "http".to_owned(), "HTTP");
                        ui.selectable_value(&mut form.tunnel_scheme, "https".to_owned(), "HTTPS");
                    });
                    ui.label("路径");
                    ui.add(egui::TextEdit::singleline(&mut form.tunnel_path).desired_width(260.0));
                    if ui.button("建立转发并打开").clicked() {
                        start_tunnel = true;
                    }
                });
                if !form.tunnel_error.is_empty() {
                    ui.label(RichText::new(&form.tunnel_error).color(pal.accent).size(11.0));
                }
            });
            ui.separator();
            if ui.button("关闭").clicked() {
                keep = false;
            }
        });
        if run_tcp {
            form.running = true;
            form.tcp_result = "正在检测…".into();
            backend::spawn_tcp_test(
                json!({"host": form.tcp_host.clone(), "port": form.tcp_port.clone()}),
                self.tasks_tx.clone(),
                self.ctx.clone(),
            );
        }
        if run_http {
            match serde_json::from_str::<Value>(if form.http_headers.trim().is_empty() { "{}" } else { form.http_headers.trim() }) {
                Ok(headers) if headers.is_object() => {
                    form.running = true;
                    form.http_result = "请求中…".into();
                    backend::spawn_http_test(
                        json!({
                            "url": form.http_url.clone(),
                            "method": form.http_method.clone(),
                            "headers": headers,
                            "body": form.http_body.clone()
                        }),
                        self.tasks_tx.clone(),
                        self.ctx.clone(),
                    );
                }
                _ => {
                    form.http_result = "请求失败：请求头需要有效的 JSON 对象".into();
                }
            }
        }
        if let Some(url) = open_url {
            match mochi_ssh_core::network::web_url(&url) {
                Ok(parsed) => {
                    if let Err(error) = open::that_detached(parsed.as_str()) {
                        self.toast(format!("无法打开浏览器：{error}"));
                    }
                }
                Err(error) => self.toast(format!("{error:#}")),
            }
        }
        if start_tunnel {
            form.tunnel_error.clear();
            let remote_port: u16 = form.tunnel_remote_port.trim().parse().unwrap_or(0);
            let local_port: u16 = form.tunnel_local_port.trim().parse().unwrap_or(0);
            let path = form.tunnel_path.trim().to_owned();
            if remote_port == 0 || local_port == 0 {
                form.tunnel_error = "请填写有效的端口".into();
            } else if !path.starts_with('/') || path.contains("://") || path.contains(char::is_whitespace) {
                form.tunnel_error = "路径必须以 / 开头，不能包含其他主机地址".into();
            } else {
                match self.active_session_id() {
                    None => form.tunnel_error = "先连接一个 SSH 会话，再通过该服务器转发访问内网服务".into(),
                    Some(tab_id) => {
                        let request = ForwardRequest::validate(&json!({
                            "kind": "local",
                            "localPort": local_port,
                            "remoteHost": form.tunnel_remote_host.trim(),
                            "remotePort": remote_port
                        }));
                        match request {
                            Ok(request) => match self.ssh.forward(&tab_id, request) {
                                Ok(result) => {
                                    if let Some(index) = self.tab_index(&tab_id) {
                                        self.tabs[index].forwards.push(result);
                                    }
                                    let url = format!("{}://127.0.0.1:{local_port}{path}", form.tunnel_scheme);
                                    match mochi_ssh_core::network::web_url(&url) {
                                        Ok(parsed) => {
                                            if let Err(error) = open::that_detached(parsed.as_str()) {
                                                form.tunnel_error = format!("转发已建立，但无法打开浏览器：{error}");
                                            } else {
                                                self.toast("转发已建立并在浏览器中打开");
                                            }
                                        }
                                        Err(error) => form.tunnel_error = format!("{error:#}"),
                                    }
                                }
                                Err(error) => form.tunnel_error = format!("{error:#}"),
                            },
                            Err(error) => form.tunnel_error = format!("{error:#}"),
                        }
                    }
                }
            }
        }
        keep
    }
}

fn same_forward(a: &Value, b: &Value) -> bool {
    let kind = |value: &Value| value["kind"].as_str().unwrap_or("local").to_owned();
    if kind(a) != kind(b) {
        return false;
    }
    let local_a = a["localPort"].as_u64();
    let local_b = b["localPort"].as_u64();
    if kind(a) == "dynamic" {
        return local_a == local_b;
    }
    local_a == local_b
        && a["remotePort"].as_u64() == b["remotePort"].as_u64()
        && (kind(a) == "remote" || a["remoteHost"].as_str() == b["remoteHost"].as_str())
}

fn format_timestamp(seconds: u64) -> String {
    // 简易时间显示：转换为 UTC 日期字符串取决于系统库，这里显示本地日期时间。
    let days_since_epoch = seconds / 86_400;
    let seconds_of_day = seconds % 86_400;
    // 从 1970-01-01 起按公历换算（足够录制列表使用）。
    let mut year = 1970i64;
    let mut days = days_since_epoch as i64;
    loop {
        let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
        let year_days = if leap { 366 } else { 365 };
        if days < year_days {
            break;
        }
        days -= year_days;
        year += 1;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let month_days = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let mut month = 1;
    for (index, length) in month_days.iter().enumerate() {
        if days < *length {
            month = index + 1;
            break;
        }
        days -= length;
    }
    format!(
        "{year}-{month:02}-{:02} {:02}:{:02} UTC",
        days + 1,
        seconds_of_day / 3600,
        (seconds_of_day % 3600) / 60
    )
}

fn import_skill_paths(paths: &[PathBuf], skills: &mut Vec<(String, String)>) -> Result<(), String> {
    for path in paths {
        if path.is_dir() {
            let mut added = false;
            if let Ok(entries) = std::fs::read_dir(path) {
                for entry in entries.flatten() {
                    let child = entry.path();
                    if child.is_file() {
                        import_skill_file(&child, Some(path), skills)?;
                        added = true;
                    }
                }
            }
            if !added {
                return Err(format!("文件夹 {} 中没有 Skill 文件", path.display()));
            }
        } else {
            import_skill_file(path, None, skills)?;
        }
    }
    if skills.len() > 50 {
        return Err("最多导入 50 个 Skill".into());
    }
    if skills.iter().map(|(_, content)| content.len()).sum::<usize>() > 512_000 {
        return Err("Skill 总内容不能超过 512 KB".into());
    }
    Ok(())
}

fn import_skill_file(
    path: &Path,
    folder: Option<&Path>,
    skills: &mut Vec<(String, String)>,
) -> Result<(), String> {
    let metadata = std::fs::metadata(path).map_err(|error| error.to_string())?;
    let leaf = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if metadata.len() > 32_000 {
        return Err(format!("{leaf} 超过 32 KB"));
    }
    let content = std::fs::read_to_string(path).map_err(|error| format!("{leaf}：{error}"))?;
    if content.trim().is_empty() {
        return Ok(());
    }
    let name = if leaf.eq_ignore_ascii_case("skill.md") {
        folder
            .and_then(|dir| dir.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| leaf.clone())
    } else {
        let lower = leaf.to_lowercase();
        let mut stem = leaf.clone();
        for extension in [".markdown", ".md", ".txt"] {
            if lower.ends_with(extension) {
                stem = leaf[..leaf.len() - extension.len()].to_owned();
                break;
            }
        }
        stem
    };
    if let Some(existing) = skills.iter_mut().find(|(known, _)| known == &name) {
        existing.1 = content;
    } else {
        skills.push((name, content));
    }
    Ok(())
}
