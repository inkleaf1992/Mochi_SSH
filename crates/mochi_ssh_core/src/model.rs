use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: String,
    pub key_path: String,
    pub group: String,
    pub color: String,
    pub remember: bool,
    pub terminal_type: String,
    /// 跳板机连接 id，按跳数顺序，最多 4 级。
    #[serde(default)]
    pub jump: Vec<String>,
    /// 连接成功后自动启动的端口转发。
    #[serde(default)]
    pub forwards: Vec<ForwardRequest>,
}

fn text(input: &Value, key: &str, max: usize) -> String {
    input[key]
        .as_str()
        .unwrap_or_default()
        .trim()
        .chars()
        .take(max)
        .collect()
}

pub fn port(value: &Value, default: u16) -> Result<u16> {
    if value.is_null() || value == "" {
        return Ok(default);
    }
    let n = value.as_u64().or_else(|| value.as_str()?.parse().ok());
    match n {
        Some(1..=65535) => Ok(n.unwrap() as u16),
        _ => bail!("端口范围是 1–65535"),
    }
}

impl Profile {
    pub fn validate(input: &Value) -> Result<Self> {
        let host = text(input, "host", 256);
        let username = text(input, "username", 256);
        if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
            bail!("请输入有效的主机名或 IP 地址");
        }
        if username.is_empty() || username.chars().any(char::is_control) {
            bail!("请输入有效的用户名");
        }
        let id = text(input, "id", 81);
        let id = if !id.is_empty()
            && id.len() <= 80
            && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        {
            id
        } else {
            Uuid::new_v4().to_string()
        };
        let jump = input["jump"]
            .as_array()
            .map(|values| {
                let mut hops: Vec<String> = Vec::new();
                for value in values {
                    if hops.len() >= 4 {
                        break;
                    }
                    let Some(value) = value.as_str() else {
                        continue;
                    };
                    let hop = value.trim();
                    if hop.is_empty()
                        || hop.len() > 80
                        || hop == id
                        || !hop.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                        || hops.iter().any(|known| known == hop)
                    {
                        continue;
                    }
                    hops.push(hop.to_owned());
                }
                hops
            })
            .unwrap_or_default();
        let forwards = input["forwards"]
            .as_array()
            .map(|values| {
                values
                    .iter()
                    .take(16)
                    .filter_map(|value| ForwardRequest::validate(value).ok())
                    .collect()
            })
            .unwrap_or_default();
        let choice = |key: &str, choices: &[&str], default: &str| {
            let value = text(input, key, 80);
            if choices.contains(&value.as_str()) {
                value
            } else {
                default.to_owned()
            }
        };
        let name = text(input, "name", 80);
        let group = text(input, "group", 40);
        Ok(Self {
            id,
            name: if name.is_empty() { host.clone() } else { name },
            host,
            port: port(&input["port"], 22)?,
            username,
            auth: choice("auth", &["password", "key", "agent"], "password"),
            key_path: text(input, "keyPath", 4096),
            group: if group.is_empty() {
                "我的服务器".into()
            } else {
                group
            },
            color: choice("color", &["pink", "mint", "lavender", "peach"], "pink"),
            remember: input["remember"].as_bool().unwrap_or(false),
            terminal_type: choice(
                "terminalType",
                &["xterm-256color", "xterm", "vt100"],
                "xterm-256color",
            ),
            jump,
            forwards,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct ForwardRequest {
    /// "local"（默认）| "dynamic" | "remote"
    pub kind: String,
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
    pub bind_host: String,
}
impl ForwardRequest {
    pub fn validate(v: &Value) -> Result<Self> {
        let kind = match v["kind"].as_str().unwrap_or("local") {
            "" | "local" => "local",
            "dynamic" => "dynamic",
            "remote" => "remote",
            _ => bail!("不支持的转发类型"),
        };
        let host_text = |key: &str, default: &str| -> Result<String> {
            let host = v[key].as_str().unwrap_or(default).trim();
            if host.is_empty()
                || host.len() > 253
                || host.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                bail!("请输入有效的转发地址");
            }
            Ok(host.to_owned())
        };
        match kind {
            "dynamic" => {
                let local_port = port(&v["localPort"], 0)?;
                if local_port == 0 {
                    bail!("请输入转发端口");
                }
                Ok(Self {
                    kind: kind.into(),
                    local_port,
                    ..Self::default()
                })
            }
            "remote" => {
                let bind_host = host_text("bindHost", "127.0.0.1")?;
                let local_port = port(&v["localPort"], 0)?;
                let remote_port = port(&v["remotePort"], 0)?;
                if local_port == 0 || remote_port == 0 {
                    bail!("请输入转发端口");
                }
                Ok(Self {
                    kind: kind.into(),
                    local_port,
                    remote_host: bind_host.clone(),
                    remote_port,
                    bind_host,
                })
            }
            _ => {
                if v["localPort"].is_null() || v["remotePort"].is_null() {
                    bail!("请输入转发端口");
                }
                let local_port = port(&v["localPort"], 0)?;
                let remote_port = port(&v["remotePort"], 0)?;
                if local_port == 0 || remote_port == 0 {
                    bail!("请输入转发端口");
                }
                Ok(Self {
                    kind: kind.into(),
                    local_port,
                    remote_host: host_text("remoteHost", "127.0.0.1")?,
                    remote_port,
                    bind_host: "127.0.0.1".into(),
                })
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub theme: String,
    pub font_size: u8,
    pub workspace: WorkspaceLayout,
    pub proxy_type: String,
    pub proxy_host: String,
    pub proxy_port: u16,
    pub auto_reconnect: bool,
    /// 允许通过 MCP 的外部 Agent 执行写入类命令与文件修改。
    pub mcp_allow_write: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WorkspaceLayout {
    pub browser_visible: bool,
    pub placement: String,
    pub ratio: u8,
    pub sidebar_visible: bool,
    pub agent_width: u16,
}
impl Default for WorkspaceLayout {
    fn default() -> Self {
        Self {
            browser_visible: false,
            placement: "right".into(),
            ratio: 50,
            sidebar_visible: true,
            agent_width: 390,
        }
    }
}
impl WorkspaceLayout {
    fn validate(v: &Value) -> Self {
        let default = Self::default();
        Self {
            browser_visible: v["browserVisible"].as_bool().unwrap_or(false),
            placement: match v["placement"].as_str() {
                Some("left") => "left",
                Some("top") => "top",
                Some("bottom") => "bottom",
                _ => "right",
            }
            .into(),
            ratio: v["ratio"].as_u64().unwrap_or(50).clamp(20, 80) as u8,
            sidebar_visible: v["sidebarVisible"].as_bool().unwrap_or(true),
            agent_width: v["agentWidth"]
                .as_u64()
                .unwrap_or(default.agent_width.into())
                .clamp(300, 700) as u16,
        }
    }
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: "mochi".into(),
            font_size: 16,
            workspace: WorkspaceLayout::default(),
            proxy_type: "none".into(),
            proxy_host: String::new(),
            proxy_port: 1080,
            auto_reconnect: true,
            mcp_allow_write: false,
        }
    }
}
impl Settings {
    pub fn validate(input: &Value) -> Self {
        let proxy_host: String = input["proxyHost"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .chars()
            .take(256)
            .collect();
        let proxy_type = match input["proxyType"].as_str() {
            Some("socks5")
                if !proxy_host.is_empty()
                    && !proxy_host
                        .chars()
                        .any(|c| c.is_whitespace() || c.is_control()) =>
            {
                "socks5"
            }
            Some("http")
                if !proxy_host.is_empty()
                    && !proxy_host
                        .chars()
                        .any(|c| c.is_whitespace() || c.is_control()) =>
            {
                "http"
            }
            _ => "none",
        };
        Self {
            theme: match input["theme"].as_str() {
                Some("night") => "night",
                Some("mint") => "mint",
                _ => "mochi",
            }
            .into(),
            font_size: input["fontSize"]
                .as_f64()
                .filter(|n| n.is_finite())
                .unwrap_or(16.0)
                .clamp(12.0, 28.0) as u8,
            workspace: WorkspaceLayout::validate(&input["workspace"]),
            proxy_type: proxy_type.into(),
            proxy_host,
            proxy_port: input["proxyPort"]
                .as_u64()
                .filter(|port| (1..=65535).contains(port))
                .unwrap_or(if proxy_type == "http" { 8080 } else { 1080 })
                as u16,
            auto_reconnect: input["autoReconnect"].as_bool().unwrap_or(true),
            mcp_allow_write: input["mcpAllowWrite"].as_bool().unwrap_or(false),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snippet {
    pub name: String,
    pub command: String,
}
pub fn snippets(input: &Value) -> Result<Vec<Snippet>> {
    let values = input
        .as_array()
        .filter(|v| v.len() <= 100)
        .ok_or_else(|| anyhow::anyhow!("最多保存 100 条命令"))?;
    Ok(values
        .iter()
        .map(|v| Snippet {
            name: text(v, "name", 80),
            command: v["command"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(10000)
                .collect(),
        })
        .collect())
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default)]
pub struct TerminalSize {
    pub cols: u32,
    pub rows: u32,
}
impl Default for TerminalSize {
    fn default() -> Self {
        Self {
            cols: 100,
            rows: 30,
        }
    }
}
impl TerminalSize {
    pub fn clamped(self) -> Self {
        Self {
            cols: self.cols.clamp(10, 500),
            rows: self.rows.clamp(5, 200),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Forward {
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
}
impl Forward {
    pub fn validate(v: &Value) -> Result<Self> {
        let host = v["remoteHost"].as_str().unwrap_or("127.0.0.1").trim();
        if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
            bail!("请输入有效的转发地址");
        }
        if v["localPort"].is_null() || v["remotePort"].is_null() {
            bail!("请输入转发端口");
        }
        Ok(Self {
            local_port: port(&v["localPort"], 0)?,
            remote_port: port(&v["remotePort"], 0)?,
            remote_host: host.into(),
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Prompt {
    pub prompt: String,
    pub echo: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn profile_validation() {
        let p = Profile::validate(
            &json!({"host":" ::1 ","username":"test","port":"22","id":"../escape"}),
        )
        .unwrap();
        assert_eq!(p.host, "::1");
        assert_eq!(p.port, 22);
        assert!(!p.id.contains('/'));
        for bad in [json!(0), json!(65536), json!(22.5), json!("oops")] {
            assert!(
                Profile::validate(&json!({"host":"localhost","username":"test","port":bad}))
                    .is_err()
            );
        }
        assert!(Profile::validate(&json!({"host":"bad\nhost","username":"test"})).is_err());
    }
    #[test]
    fn bounds_and_forward_validation() {
        let settings = Settings::validate(
            &json!({"theme":"invalid","fontSize":999,"proxyType":"http","proxyHost":"127.0.0.1"}),
        );
        assert_eq!(settings.font_size, 28);
        assert_eq!(settings.proxy_port, 8080);
        assert_eq!(settings.proxy_host, "127.0.0.1");
        assert!(
            Forward::validate(&json!({"localPort":8080,"remoteHost":"a b","remotePort":22}))
                .is_err()
        );
        assert!(Forward::validate(&json!({"localPort":8080})).is_err());
        assert!(snippets(&json!(vec![json!({}); 101])).is_err());
    }
    #[test]
    fn jump_forwards_and_reconnect_settings_validate() {
        let p = Profile::validate(&json!({
            "id":"target","host":"10.0.0.2","username":"root",
            "jump":["bad id","a","a","target","b","c","d","e"],
            "forwards":[
                {"kind":"local","localPort":8080,"remoteHost":"127.0.0.1","remotePort":80},
                {"kind":"dynamic","localPort":1080},
                {"kind":"remote","localPort":3000,"remotePort":9000,"bindHost":"127.0.0.1"},
                {"kind":"bogus","localPort":1,"remotePort":2}
            ]
        }))
        .unwrap();
        assert_eq!(p.jump, vec!["a", "b", "c", "d"]);
        assert_eq!(p.forwards.len(), 3);
        assert_eq!(p.forwards[1].kind, "dynamic");
        assert_eq!(p.forwards[2].remote_port, 9000);
        let old: Settings = serde_json::from_value(json!({"theme":"mint"})).unwrap();
        assert!(old.auto_reconnect);
        assert!(!old.mcp_allow_write);
        assert!(!Settings::validate(&json!({"autoReconnect":false})).auto_reconnect);
        assert!(Settings::validate(&json!({"mcpAllowWrite":true})).mcp_allow_write);
        assert!(!Settings::validate(&json!({})).mcp_allow_write);
        assert!(ForwardRequest::validate(&json!({"kind":"dynamic"})).is_err());
        assert!(ForwardRequest::validate(&json!({"kind":"remote","localPort":1})).is_err());
        assert!(ForwardRequest::validate(&json!({"kind":"weird","localPort":1,"remotePort":2})).is_err());
    }
    #[test]
    fn workspace_layout_is_bounded_and_backwards_compatible() {
        let old: Settings = serde_json::from_value(json!({"theme":"mint","fontSize":18})).unwrap();
        assert_eq!(old.workspace.ratio, 50);
        assert!(!old.workspace.browser_visible);
        let settings = Settings::validate(
            &json!({"workspace":{"placement":"invalid","ratio":999,"agentWidth":100,"browserVisible":true,"sidebarVisible":false}}),
        );
        assert_eq!(settings.workspace.placement, "right");
        assert_eq!(settings.workspace.ratio, 80);
        assert_eq!(settings.workspace.agent_width, 300);
        assert!(settings.workspace.browser_visible);
        assert!(!settings.workspace.sidebar_visible);
    }
}
