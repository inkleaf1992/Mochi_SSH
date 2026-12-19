//! OpenSSH 客户端配置（`~/.ssh/config`）子集的导入与导出。
//!
//! 支持 Host / HostName / User / Port / IdentityFile / ProxyJump / Include，
//! 忽略 Match 块与不认识的选项。仅作连接信息的便捷迁移。
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct SshHostConfig {
    pub alias: String,
    pub host_name: String,
    pub user: String,
    pub port: u16,
    pub identity_file: String,
    pub proxy_jump: String,
}

#[derive(Default)]
struct Block {
    patterns: Vec<String>,
    fields: BTreeMap<String, String>,
    ignored: bool,
}

fn tokens(rest: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    for c in rest.chars() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else {
                    current.push(c);
                }
            }
            None => match c {
                '"' | '\'' => {
                    quote = Some(c);
                    started = true;
                }
                '#' if current.is_empty() && !started => break,
                c if c.is_whitespace() => {
                    if started || !current.is_empty() {
                        out.push(std::mem::take(&mut current));
                        started = false;
                    }
                }
                c => current.push(c),
            },
        }
    }
    if started || !current.is_empty() {
        out.push(current);
    }
    out
}

fn parse_blocks(text: &str) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut current: Option<Block> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(split) = line.find(|c: char| c.is_whitespace() || c == '=') else {
            continue;
        };
        let key = line[..split].to_ascii_lowercase();
        let rest = line[split..]
            .trim_start()
            .trim_start_matches('=')
            .trim_start();
        let values = tokens(rest);
        if key == "host" {
            if let Some(block) = current.take() {
                blocks.push(block);
            }
            current = Some(Block {
                patterns: values,
                ..Block::default()
            });
        } else if key == "match" {
            if let Some(block) = current.take() {
                blocks.push(block);
            }
            current = Some(Block {
                ignored: true,
                ..Block::default()
            });
        } else if key != "include" {
            let block = current.get_or_insert_with(Block::default);
            if block.ignored {
                continue;
            }
            let value = values.join(" ");
            if !value.is_empty() {
                block.fields.entry(key).or_insert(value);
            }
        }
    }
    if let Some(block) = current {
        blocks.push(block);
    }
    blocks
}

fn is_pattern(pattern: &str) -> bool {
    pattern.contains('*') || pattern.contains('?') || pattern.starts_with('!')
}

/// 解析配置文本为具体主机条目（通配块如 `Host *` 作为默认值）。
pub fn parse_str(text: &str) -> Vec<SshHostConfig> {
    let blocks = parse_blocks(text);
    let mut defaults: BTreeMap<String, String> = BTreeMap::new();
    let mut concrete: Vec<&Block> = Vec::new();
    for block in &blocks {
        if block.ignored {
            continue;
        }
        if block.patterns.is_empty() || block.patterns.iter().all(|p| is_pattern(p)) {
            for (key, value) in &block.fields {
                defaults.entry(key.clone()).or_insert_with(|| value.clone());
            }
        } else {
            concrete.push(block);
        }
    }
    let mut hosts = Vec::new();
    for block in concrete {
        for alias in block.patterns.iter().filter(|pattern| !is_pattern(pattern)) {
            if alias.is_empty() || alias.len() > 80 {
                continue;
            }
            let field = |key: &str| {
                block
                    .fields
                    .get(key)
                    .or_else(|| defaults.get(key))
                    .cloned()
                    .unwrap_or_default()
            };
            let host_name = field("hostname");
            let host_name = if host_name.is_empty() || host_name.contains('%') {
                alias.clone()
            } else {
                host_name
            };
            let port = field("port")
                .parse::<u16>()
                .ok()
                .filter(|port| *port > 0)
                .unwrap_or(22);
            let proxy_jump = field("proxyjump");
            hosts.push(SshHostConfig {
                alias: alias.clone(),
                host_name,
                user: field("user"),
                port,
                identity_file: field("identityfile"),
                proxy_jump: if proxy_jump.eq_ignore_ascii_case("none") {
                    String::new()
                } else {
                    proxy_jump
                },
            });
        }
    }
    hosts
}

fn home_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|base| base.home_dir().to_path_buf())
}

/// 默认的 `~/.ssh/config` 路径。
pub fn default_config_path() -> Option<PathBuf> {
    home_dir().map(|home| home.join(".ssh").join("config"))
}

/// 读取配置文件（展开 Include）并解析。
pub fn import_file(path: &Path) -> Result<Vec<SshHostConfig>, String> {
    let mut budget = 20usize;
    let text = expand_file(path, 0, &mut budget)?;
    let mut hosts = parse_str(&text);
    if let Some(home) = home_dir() {
        let home = home.to_string_lossy().replace('\\', "/");
        for host in &mut hosts {
            if let Some(rest) = host.identity_file.strip_prefix("~/") {
                host.identity_file = format!("{home}/{rest}");
            }
        }
    }
    Ok(hosts)
}

fn expand_file(path: &Path, depth: usize, budget: &mut usize) -> Result<String, String> {
    if depth > 4 || *budget == 0 {
        return Ok(String::new());
    }
    *budget -= 1;
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("无法读取 {}：{error}", path.display()))?;
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    Ok(expand_text(&text, base, depth, budget))
}

fn expand_text(text: &str, base: &Path, depth: usize, budget: &mut usize) -> String {
    let mut out = String::with_capacity(text.len());
    for raw in text.lines() {
        let line = raw.trim();
        let rest = line
            .get(..7)
            .filter(|key| key.eq_ignore_ascii_case("include"))
            .and_then(|_| line[7..].strip_prefix(char::is_whitespace))
            .map(str::trim);
        if let Some(rest) = rest {
            if depth < 4 {
                for pattern in tokens(rest) {
                    let expanded = match pattern.strip_prefix("~/") {
                        Some(path) => home_dir()
                            .map(|home| home.join(path))
                            .unwrap_or_else(|| base.join(&pattern)),
                        None => PathBuf::from(&pattern),
                    };
                    let path = if expanded.is_absolute() {
                        expanded
                    } else {
                        base.join(expanded)
                    };
                    for file in glob_match(&path) {
                        if let Ok(child) = expand_file(&file, depth + 1, budget) {
                            out.push_str(&child);
                            out.push('\n');
                        }
                    }
                }
            }
        } else {
            out.push_str(raw);
            out.push('\n');
        }
    }
    out
}

fn glob_match(path: &Path) -> Vec<PathBuf> {
    let name = match path.file_name().and_then(|name| name.to_str()) {
        Some(name) => name.to_string(),
        None => return vec![path.to_path_buf()],
    };
    if !name.contains('*') && !name.contains('?') {
        return vec![path.to_path_buf()];
    }
    let Some(dir) = path.parent() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Some(candidate) = entry.file_name().to_str() {
                if wildcard(name.as_bytes(), candidate.as_bytes()) && entry.path().is_file() {
                    out.push(entry.path());
                }
            }
        }
    }
    out.sort();
    out.truncate(16);
    out
}

fn wildcard(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.first() {
        None => text.is_empty(),
        Some(b'*') => (0..=text.len()).any(|index| wildcard(&pattern[1..], &text[index..])),
        Some(b'?') => !text.is_empty() && wildcard(&pattern[1..], &text[1..]),
        Some(byte) => text.first() == Some(byte) && wildcard(&pattern[1..], &text[1..]),
    }
}

/// 导出为标准 OpenSSH Host 块文本（不直接改写用户的 `~/.ssh/config`）。
pub fn export(hosts: &[SshHostConfig]) -> String {
    let mut out = String::new();
    for host in hosts {
        let alias: String = host
            .alias
            .chars()
            .filter(|c| !c.is_whitespace() && !c.is_control())
            .collect();
        if alias.is_empty() {
            continue;
        }
        out.push_str(&format!("Host {alias}\n"));
        let host_name = if host.host_name.is_empty() {
            alias.as_str()
        } else {
            host.host_name.as_str()
        };
        out.push_str(&format!("  HostName {host_name}\n"));
        let user: String = host
            .user
            .chars()
            .filter(|c| !c.is_whitespace() && !c.is_control())
            .collect();
        if !user.is_empty() {
            out.push_str(&format!("  User {user}\n"));
        }
        out.push_str(&format!(
            "  Port {}\n",
            if host.port == 0 { 22 } else { host.port }
        ));
        if !host.identity_file.is_empty() {
            out.push_str(&format!("  IdentityFile {}\n", host.identity_file));
        }
        if !host.proxy_jump.is_empty() {
            out.push_str(&format!("  ProxyJump {}\n", host.proxy_jump));
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
# global comment
Host *
  User deploy
  IdentityFile ~/.ssh/id_ed25519
  Port 2222

Host web
  HostName 10.0.0.10
  # inline note
  ProxyJump bastion

Host "db prod" db-prod
  HostName=10.0.0.20
  User postgres
  Port 2200

Host bastion
  HostName "bastion.example.com"

Match exec "true"
  User ignored
"#;

    #[test]
    fn parses_hosts_defaults_and_ignores_match() {
        let hosts = parse_str(SAMPLE);
        let aliases: Vec<&str> = hosts.iter().map(|h| h.alias.as_str()).collect();
        assert_eq!(aliases, vec!["web", "db prod", "db-prod", "bastion"]);
        let web = &hosts[0];
        assert_eq!(web.host_name, "10.0.0.10");
        assert_eq!(web.user, "deploy");
        assert_eq!(web.port, 2222);
        assert_eq!(web.identity_file, "~/.ssh/id_ed25519");
        assert_eq!(web.proxy_jump, "bastion");
        let db = &hosts[1];
        assert_eq!(db.user, "postgres");
        assert_eq!(db.port, 2200);
        assert_eq!(hosts[3].host_name, "bastion.example.com");
    }

    #[test]
    fn include_is_expanded_relative_to_config() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("extra.conf"),
            "Host extra\n  HostName 192.168.1.9\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("config"),
            "Include extra.conf\nHost main\n  HostName 192.168.1.1\n",
        )
        .unwrap();
        let hosts = import_file(&dir.path().join("config")).unwrap();
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].alias, "extra");
        assert_eq!(hosts[1].alias, "main");
        assert!(import_file(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn export_round_trips() {
        let hosts = vec![
            SshHostConfig {
                alias: "web".into(),
                host_name: "10.0.0.10".into(),
                user: "root".into(),
                port: 2222,
                identity_file: "/home/me/.ssh/id_ed25519".into(),
                proxy_jump: "bastion".into(),
            },
            SshHostConfig {
                alias: "skip me".into(),
                host_name: "10.0.0.11".into(),
                user: String::new(),
                port: 0,
                identity_file: String::new(),
                proxy_jump: String::new(),
            },
        ];
        let text = export(&hosts);
        let parsed = parse_str(&text);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0], hosts[0]);
        assert_eq!(parsed[1].alias, "skipme");
        assert_eq!(parsed[1].port, 22);
    }
}
