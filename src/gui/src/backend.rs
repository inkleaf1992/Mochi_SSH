//! 桌面后端胶水：任务线程、本地 PTY、SSH config 转换与系统对话框封装。
use anyhow::{Context, Result};
use crossbeam_channel::Sender;
use eframe::egui::Context;
use mochi_ssh_core::agent::AgentService;
use mochi_ssh_core::{monitor::MonitorCache, network, record, ssh_config, SshService, Store};
use portable_pty::{Child, ChildKiller, MasterPty, SlavePty};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub enum Task {
    Chat(String, Vec<Result<Value, String>>),
    Resolve(String, Vec<Result<Value, String>>),
    Models(Result<Value, String>),
    Monitor(String, Result<Value, String>),
    Batch(Vec<(String, Result<Value, String>)>),
    Tcp(Result<Value, String>),
    Http(Result<Value, String>),
    TransferDone(Result<String, String>),
    FolderApplied(String, Result<(usize, usize), String>),
}

pub fn current_username() -> String {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "root".into())
}

pub fn safe_label(raw: &str, fallback: &str) -> String {
    let label: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    if label.trim_matches('_').is_empty() {
        fallback.to_string()
    } else {
        label
    }
}

pub fn jump_tokens(proxy_jump: &str) -> Vec<String> {
    proxy_jump
        .split(',')
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(|token| {
            let host = token.rsplit_once('@').map(|(_, host)| host).unwrap_or(token);
            if host.starts_with('[') {
                host.trim_start_matches('[')
                    .split(']')
                    .next()
                    .unwrap_or(host)
                    .to_string()
            } else {
                host.split(':').next().unwrap_or(host).to_string()
            }
        })
        .filter(|token| !token.is_empty())
        .take(4)
        .collect()
}

pub fn collect_upload_files(root: &Path) -> Vec<(String, PathBuf, u64)> {
    fn walk(dir: &Path, prefix: &str, depth: usize, out: &mut Vec<(String, PathBuf, u64)>) {
        if out.len() >= 2000 || depth > 32 {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.contains('/') || name.contains('\\') || name == "." || name == ".." {
                continue;
            }
            let relative = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if file_type.is_dir() {
                walk(&entry.path(), &relative, depth + 1, out);
            } else if file_type.is_file() && out.len() < 2000 {
                let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
                out.push((relative, entry.path(), size));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, "", 0, &mut out);
    out
}

pub fn recordings_dir(store: &Store) -> PathBuf {
    store.data_dir().join("recordings")
}

pub fn new_recording_path(store: &Store, label: &str) -> PathBuf {
    let dir = recordings_dir(store);
    let _ = fs::create_dir_all(&dir);
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    dir.join(format!("{seconds}-{}.cast", safe_label(label, "session")))
}

pub fn list_recordings(store: &Store) -> Vec<Value> {
    record::list(&recordings_dir(store))
}

pub fn read_recording(store: &Store, name: &str) -> Result<Value> {
    if !record::valid_name(name) {
        anyhow::bail!("录制文件名无效");
    }
    let path = recordings_dir(store).join(name);
    let metadata = fs::metadata(&path).context("录制文件不存在")?;
    if metadata.len() > record::MAX_RECORDING_BYTES + 1024 * 1024 {
        anyhow::bail!("录制文件过大");
    }
    let bytes = fs::read(&path)?;
    let text = String::from_utf8_lossy(&bytes);
    record::parse(&text)
}

pub fn apply_ssh_config(
    store: &mut Store,
    hosts: &[ssh_config::SshHostConfig],
) -> (usize, usize, Vec<String>) {
    let existing = store.public_state()["profiles"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut alias_ids: HashMap<String, String> = HashMap::new();
    for profile in &existing {
        if let (Some(id), Some(name)) = (profile["id"].as_str(), profile["name"].as_str()) {
            alias_ids
                .entry(name.to_lowercase())
                .or_insert_with(|| id.to_string());
        }
    }
    let mut warnings = Vec::new();
    let mut added = 0usize;
    let mut skipped = 0usize;
    let mut created: Vec<(String, String, String)> = Vec::new();
    for host_config in hosts.iter().take(500) {
        let alias = host_config.alias.trim();
        if alias.is_empty() || alias.len() > 80 {
            continue;
        }
        let host = if host_config.host_name.trim().is_empty() {
            alias
        } else {
            host_config.host_name.trim()
        };
        let username = if host_config.user.trim().is_empty() {
            current_username()
        } else {
            host_config.user.trim().to_string()
        };
        let port = if host_config.port == 0 {
            22
        } else {
            host_config.port
        };
        let identity = host_config.identity_file.trim();
        let proxy_jump = host_config.proxy_jump.trim().to_string();
        let key = alias.to_lowercase();
        if let Some(id) = alias_ids.get(&key) {
            skipped += 1;
            created.push((key, proxy_jump, id.clone()));
            continue;
        }
        let duplicate = existing.iter().any(|profile| {
            profile["host"].as_str() == Some(host)
                && profile["username"].as_str() == Some(username.as_str())
                && profile["port"].as_u64() == Some(port as u64)
        });
        if duplicate {
            skipped += 1;
            continue;
        }
        let input = json!({
            "name": alias, "host": host, "port": port, "username": username,
            "auth": if identity.is_empty() { "password" } else { "key" },
            "keyPath": identity, "group": "SSH Config", "color": "lavender",
            "remember": false, "terminalType": "xterm-256color", "jump": []
        });
        match store.put_profile(&input) {
            Ok(profile) => {
                alias_ids.insert(key.clone(), profile.id.clone());
                created.push((key, proxy_jump, profile.id));
                added += 1;
            }
            Err(error) => warnings.push(format!("{alias}：{error:#}")),
        }
    }
    for (_, proxy_jump, id) in &created {
        if proxy_jump.is_empty() {
            continue;
        }
        let mut hops: Vec<String> = Vec::new();
        let mut missing = false;
        for token in jump_tokens(proxy_jump) {
            let resolved = alias_ids.get(&token.to_lowercase()).cloned().or_else(|| {
                existing
                    .iter()
                    .find(|profile| {
                        profile["name"]
                            .as_str()
                            .is_some_and(|name| name.eq_ignore_ascii_case(&token))
                            || profile["host"]
                                .as_str()
                                .is_some_and(|host| host.eq_ignore_ascii_case(&token))
                    })
                    .and_then(|profile| profile["id"].as_str())
                    .map(str::to_owned)
            });
            match resolved {
                Some(hop) if &hop != id && !hops.contains(&hop) => hops.push(hop),
                _ => {
                    missing = true;
                    break;
                }
            }
        }
        if missing {
            warnings.push(format!("未找到跳板机 {proxy_jump}，已忽略跳板机设置"));
            continue;
        }
        hops.truncate(4);
        let current = store.public_state()["profiles"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .find(|profile| profile["id"].as_str() == Some(id.as_str()));
        if let Some(mut profile) = current {
            profile["jump"] = json!(hops);
            if let Err(error) = store.put_profile(&profile) {
                warnings.push(format!("保存跳板机失败：{error:#}"));
            }
        }
    }
    (added, skipped, warnings)
}

pub fn export_ssh_config(store: &Store) -> String {
    let profiles = store.public_state()["profiles"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut alias_by_id: HashMap<String, String> = HashMap::new();
    for profile in &profiles {
        let id = profile["id"].as_str().unwrap_or_default().to_string();
        let raw_name = profile["name"].as_str().unwrap_or_default();
        let base: String = raw_name
            .chars()
            .filter(|c| !c.is_whitespace() && !c.is_control())
            .collect();
        let base = if base.is_empty() { id.clone() } else { base };
        let mut alias = base.clone();
        let mut suffix = 2;
        while alias_by_id.values().any(|known| known == &alias) {
            alias = format!("{base}-{suffix}");
            suffix += 1;
        }
        alias_by_id.insert(id, alias);
    }
    let entries: Vec<ssh_config::SshHostConfig> = profiles
        .iter()
        .filter_map(|profile| {
            let id = profile["id"].as_str()?;
            let alias = alias_by_id.get(id)?.clone();
            let jumps: Vec<String> = profile["jump"]
                .as_array()
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|value| value.as_str().and_then(|hop| alias_by_id.get(hop).cloned()))
                        .collect()
                })
                .unwrap_or_default();
            let auth_key = profile["auth"].as_str() == Some("key");
            Some(ssh_config::SshHostConfig {
                alias,
                host_name: profile["host"].as_str().unwrap_or_default().to_string(),
                user: profile["username"].as_str().unwrap_or_default().to_string(),
                port: profile["port"].as_u64().unwrap_or(22) as u16,
                identity_file: if auth_key {
                    profile["keyPath"].as_str().unwrap_or_default().to_string()
                } else {
                    String::new()
                },
                proxy_jump: jumps.join(","),
            })
        })
        .collect();
    ssh_config::export(&entries)
}

pub fn copy_to_clipboard(text: &str) -> bool {
    arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.set_text(text.to_owned()))
        .is_ok()
}

pub fn read_clipboard() -> String {
    arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.get_text())
        .unwrap_or_default()
}

pub fn pick_file(title: &str) -> Option<PathBuf> {
    rfd::FileDialog::new().set_title(title).pick_file()
}

pub fn pick_files(title: &str) -> Option<Vec<PathBuf>> {
    rfd::FileDialog::new().set_title(title).pick_files()
}

pub fn pick_folder(title: &str) -> Option<PathBuf> {
    rfd::FileDialog::new().set_title(title).pick_folder()
}

pub fn save_file(title: &str, name: &str) -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title(title)
        .set_file_name(name)
        .save_file()
}

pub fn confirm(title: &str, detail: &str) -> bool {
    rfd::MessageDialog::new()
        .set_title(title)
        .set_description(detail)
        .set_level(rfd::MessageLevel::Warning)
        .set_buttons(rfd::MessageButtons::YesNo)
        .show()
        == rfd::MessageDialogResult::Yes
}

#[cfg(windows)]
fn default_shell() -> String {
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    let powershell = Path::new(&system_root)
        .join("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
    if powershell.is_file() {
        powershell.to_string_lossy().into_owned()
    } else {
        std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".into())
    }
}

#[cfg(not(windows))]
fn default_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|shell| !shell.trim().is_empty())
        .unwrap_or_else(|| "/bin/sh".into())
}

/// 本地终端 PTY：读线程把输出写进与 SSH 会话相同的事件通道。
pub struct LocalPty {
    writer: Mutex<Box<dyn Write + Send>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    child: Arc<Mutex<Box<dyn Child + Send + Sync>>>,
}

impl LocalPty {
    pub fn spawn(ctx: Context, events: Sender<Value>, cols: u16, rows: u16) -> Result<(String, Self)> {
        let id = format!("local-{}", uuid::Uuid::new_v4());
        let size = portable_pty::PtySize {
            rows: rows.clamp(5, 200),
            cols: cols.clamp(10, 500),
            pixel_width: 0,
            pixel_height: 0,
        };
        let pair = portable_pty::native_pty_system()
            .openpty(size)
            .context("无法创建本地终端 PTY")?;
        let command = portable_pty::CommandBuilder::new(default_shell());
        let child = pair
            .slave
            .spawn_command(command)
            .context("无法启动本地 Shell")?;
        drop(pair.slave);
        let reader = pair.master.try_clone_reader().context("无法读取本地终端")?;
        let writer = pair.master.take_writer().context("无法写入本地终端")?;
        let child = Arc::new(Mutex::new(child));
        let running = Arc::new(AtomicBool::new(true));

        {
            let read_id = id.clone();
            let read_events = events.clone();
            let read_ctx = ctx.clone();
            let read_running = running.clone();
            thread::Builder::new()
                .name("mochi-local-read".into())
                .spawn(move || {
                    let mut reader = reader;
                    let mut buffer = [0u8; 8192];
                    loop {
                        match reader.read(&mut buffer) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                let text = String::from_utf8_lossy(&buffer[..n]).into_owned();
                                let _ = read_events.send(
                                    json!({"id": read_id, "type": "data", "data": text, "local": true}),
                                );
                                read_ctx.request_repaint();
                            }
                        }
                    }
                    read_running.store(false, Ordering::Relaxed);
                    let _ = read_events.send(
                        json!({"id": read_id, "type": "closed", "local": true}),
                    );
                    read_ctx.request_repaint();
                })?;
        }
        {
            let wait_child = child.clone();
            let wait_running = running.clone();
            thread::Builder::new()
                .name("mochi-local-wait".into())
                .spawn(move || loop {
                    let exited = {
                        let Ok(mut guard) = wait_child.lock() else {
                            break;
                        };
                        !matches!(guard.try_wait(), Ok(None))
                    };
                    if exited {
                        wait_running.store(false, Ordering::Relaxed);
                        break;
                    }
                    thread::sleep(Duration::from_millis(120));
                })
                .ok();
        }
        let pty = Self {
            writer: Mutex::new(writer),
            master: Mutex::new(pair.master),
            child,
        };
        let _ = events.send(json!({"id": id, "type": "connected", "local": true}));
        ctx.request_repaint();
        Ok((id, pty))
    }

    pub fn input(&self, data: &str) -> Result<()> {
        let mut writer = self.writer.lock().unwrap();
        writer.write_all(data.as_bytes())?;
        writer.flush()?;
        Ok(())
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        self.master
            .lock()
            .unwrap()
            .resize(portable_pty::PtySize {
                rows: rows.clamp(5, 200),
                cols: cols.clamp(10, 500),
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("无法调整本地终端大小")?;
        Ok(())
    }

    pub fn close(&self) {
        self.running.store(false, Ordering::Relaxed);
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
        }
    }
}

fn run_flow(
    agent: &AgentService,
    id: &str,
    first: anyhow::Result<Value>,
) -> Vec<Result<Value, String>> {
    let mut responses = Vec::new();
    let mut current = match first {
        Ok(value) => value,
        Err(error) => {
            responses.push(Err(format!("{error:#}")));
            return responses;
        }
    };
    loop {
        let automatic = current["pending"]["automatic"].as_bool().unwrap_or(false);
        let token = current["pending"]["token"].as_str().map(str::to_owned);
        responses.push(Ok(current.clone()));
        if !automatic {
            break;
        }
        let Some(token) = token else {
            break;
        };
        match agent.advance(id, &token) {
            Ok(next) => current = next,
            Err(error) => {
                responses.push(Err(format!("{error:#}")));
                break;
            }
        }
    }
    responses
}

pub fn spawn_chat(
    agent: Arc<AgentService>,
    id: String,
    input: Value,
    tx: Sender<Task>,
    ctx: Context,
) {
    thread::spawn(move || {
        let first = agent.chat(&id, &input);
        let responses = run_flow(&agent, &id, first);
        let _ = tx.send(Task::Chat(id, responses));
        ctx.request_repaint();
    });
}

pub fn spawn_resolve(
    agent: Arc<AgentService>,
    id: String,
    token: String,
    approve: bool,
    tx: Sender<Task>,
    ctx: Context,
) {
    thread::spawn(move || {
        let first = agent.resolve(&id, &token, approve);
        let responses = run_flow(&agent, &id, first);
        let _ = tx.send(Task::Resolve(id, responses));
        ctx.request_repaint();
    });
}

pub fn spawn_models(agent: Arc<AgentService>, input: Value, tx: Sender<Task>, ctx: Context) {
    thread::spawn(move || {
        let result = agent.models(&input).map_err(|error| format!("{error:#}"));
        let _ = tx.send(Task::Models(result));
        ctx.request_repaint();
    });
}

pub fn spawn_monitor(
    monitor: Arc<MonitorCache>,
    ssh: Arc<SshService>,
    id: String,
    tx: Sender<Task>,
    ctx: Context,
) {
    thread::spawn(move || {
        let result = monitor
            .collect(&ssh, &id)
            .map_err(|error| format!("{error:#}"));
        let _ = tx.send(Task::Monitor(id, result));
        ctx.request_repaint();
    });
}

pub fn spawn_batch(
    ssh: Arc<SshService>,
    targets: Vec<String>,
    command: String,
    tx: Sender<Task>,
    ctx: Context,
) {
    thread::spawn(move || {
        let mut handles = Vec::new();
        for tab_id in targets {
            let ssh = ssh.clone();
            let command = command.clone();
            handles.push(thread::spawn(move || {
                let result = ssh
                    .exec(&tab_id, &command, Arc::new(AtomicBool::new(false)))
                    .map_err(|error| format!("{error:#}"));
                (tab_id, result)
            }));
        }
        let results: Vec<(String, Result<Value, String>)> = handles
            .into_iter()
            .filter_map(|handle| handle.join().ok())
            .collect();
        let _ = tx.send(Task::Batch(results));
        ctx.request_repaint();
    });
}

pub fn spawn_tcp_test(input: Value, tx: Sender<Task>, ctx: Context) {
    thread::spawn(move || {
        let result = network::tcp_test(&input).map_err(|error| format!("{error:#}"));
        let _ = tx.send(Task::Tcp(result));
        ctx.request_repaint();
    });
}

pub fn spawn_http_test(input: Value, tx: Sender<Task>, ctx: Context) {
    thread::spawn(move || {
        let result = network::http_test(&input).map_err(|error| format!("{error:#}"));
        let _ = tx.send(Task::Http(result));
        ctx.request_repaint();
    });
}

pub fn spawn_transfer(
    ssh: Arc<SshService>,
    tab_id: String,
    upload: bool,
    local: PathBuf,
    remote: String,
    label: String,
    tx: Sender<Task>,
    ctx: Context,
) {
    thread::spawn(move || {
        let result = ssh
            .transfer(&tab_id, upload, local, remote)
            .map(|_| label)
            .map_err(|error| format!("{error:#}"));
        let _ = tx.send(Task::TransferDone(result));
        ctx.request_repaint();
    });
}

pub fn spawn_folder_upload(
    ssh: Arc<SshService>,
    tab_id: String,
    local_root: PathBuf,
    remote_base: String,
    overwrite: bool,
    tx: Sender<Task>,
    ctx: Context,
) {
    thread::spawn(move || {
        let result = (|| -> Result<(usize, usize), String> {
            ssh.mkdir(&tab_id, &remote_base).map_err(|error| format!("{error:#}"))?;
            let files = collect_upload_files(&local_root);
            let mut created_dirs: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut uploaded = 0usize;
            let mut skipped = 0usize;
            for (relative, path, _size) in &files {
                if let Some((parent, _)) = relative.rsplit_once('/') {
                    let mut prefix = String::new();
                    for part in parent.split('/') {
                        prefix.push('/');
                        prefix.push_str(part);
                        let remote_dir = format!("{remote_base}{prefix}");
                        if created_dirs.insert(remote_dir.clone()) {
                            ssh.mkdir(&tab_id, &remote_dir).map_err(|error| format!("{error:#}"))?;
                        }
                    }
                }
                let remote = format!("{remote_base}/{relative}");
                if !overwrite {
                    let exists = ssh.exists(&tab_id, &remote).map_err(|error| format!("{error:#}"))?;
                    if exists {
                        skipped += 1;
                        continue;
                    }
                }
                ssh.transfer(&tab_id, true, path.clone(), remote)
                    .map_err(|error| format!("{error:#}"))?;
                uploaded += 1;
            }
            Ok((uploaded, skipped))
        })();
        let _ = tx.send(Task::FolderApplied(tab_id, result));
        ctx.request_repaint();
    });
}
