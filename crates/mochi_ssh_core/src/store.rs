use crate::{agent::AgentSettings, Profile, Settings, Snippet};
use anyhow::{bail, Context, Result};
use directories::BaseDirs;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};
use zeroize::Zeroizing;

const KEYRING_MARKER: &str = "keyring:v1";
const AGENT_KEY: &str = "ai:provider-key";

pub trait Credentials: Send + Sync {
    fn available(&self) -> bool;
    fn get(&self, id: &str) -> Result<Option<String>>;
    fn set(&self, id: &str, secret: &str) -> Result<()>;
    fn delete(&self, id: &str) -> Result<()>;
}

#[cfg(not(target_os = "android"))]
struct NativeCredentials {
    service: String,
}
#[cfg(not(target_os = "android"))]
impl NativeCredentials {
    fn entry(&self, id: &str) -> Result<keyring::Entry> {
        Ok(keyring::Entry::new(&self.service, id)?)
    }
}
#[cfg(not(target_os = "android"))]
impl Credentials for NativeCredentials {
    fn available(&self) -> bool {
        matches!(
            self.entry("availability-probe").map(|e| e.get_password()),
            Ok(Ok(_)) | Ok(Err(keyring::Error::NoEntry))
        )
    }
    fn get(&self, id: &str) -> Result<Option<String>> {
        match self.entry(id)?.get_password() {
            Ok(s) => Ok(Some(s)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
    fn set(&self, id: &str, secret: &str) -> Result<()> {
        self.entry(id)?
            .set_password(secret)
            .context("系统凭据服务无法保存密码")
    }
    fn delete(&self, id: &str) -> Result<()> {
        match self.entry(id)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

/// Android 上没有系统凭据服务：密码只在本次运行中保留，不写入磁盘。
#[cfg(target_os = "android")]
struct NativeCredentials;

#[cfg(target_os = "android")]
impl Credentials for NativeCredentials {
    fn available(&self) -> bool {
        false
    }
    fn get(&self, _id: &str) -> Result<Option<String>> {
        Ok(None)
    }
    fn set(&self, _id: &str, _secret: &str) -> Result<()> {
        bail!("Android 版暂不支持系统凭据服务，密码只在本次运行中保留")
    }
    fn delete(&self, _id: &str) -> Result<()> {
        Ok(())
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Config {
    profiles: Vec<Value>,
    known_hosts: BTreeMap<String, String>,
    secrets: BTreeMap<String, String>,
    settings: Settings,
    snippets: Vec<Snippet>,
    history: Vec<String>,
    agent: AgentSettings,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

pub fn data_directory() -> Result<PathBuf> {
    if let Some(path) =
        std::env::var_os("MOCHI_SSH_DATA_DIR").or_else(|| std::env::var_os("MOCHI_DATA_DIR"))
    {
        return Ok(PathBuf::from(path));
    }
    if cfg!(debug_assertions) {
        return Ok(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data"));
    }
    // 便携模式：发布版可执行文件旁存在 portable-mode 文件时，数据保存在同目录的 data/。
    if let Ok(exe) = std::env::current_exe() {
        if let Some(directory) = exe.parent() {
            if directory.join("portable-mode").is_file() {
                return Ok(directory.join("data"));
            }
        }
    }
    let base = BaseDirs::new().context("无法确定用户配置目录")?;
    Ok(release_data_directory(base.config_dir()))
}

fn release_data_directory(base: &Path) -> PathBuf {
    let directory = base.join("Mochi_SSH");
    let legacy = base.join("Mochi SSH");
    // Credentials are scoped to the canonical data path. Reuse existing data in
    // place so a product rename does not orphan saved passwords or host keys.
    if !directory.join("config.json").exists() && legacy.join("config.json").exists() {
        legacy
    } else {
        directory
    }
}

pub struct Store {
    file: PathBuf,
    config: Config,
    credentials: Arc<dyn Credentials>,
    modified: Option<SystemTime>,
}
impl Store {
    pub fn open(directory: impl AsRef<Path>) -> Result<Self> {
        fs::create_dir_all(directory.as_ref())?;
        let canonical = fs::canonicalize(directory.as_ref())?;
        let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
        let service = format!("com.mochi.ssh.{}", &format!("{digest:x}")[..16]);
        #[cfg(not(target_os = "android"))]
        let credentials = Arc::new(NativeCredentials { service });
        #[cfg(target_os = "android")]
        let credentials = {
            let _ = service;
            Arc::new(NativeCredentials)
        };
        Self::with_credentials(directory, credentials)
    }
    pub fn with_credentials(
        directory: impl AsRef<Path>,
        credentials: Arc<dyn Credentials>,
    ) -> Result<Self> {
        fs::create_dir_all(directory.as_ref())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(directory.as_ref(), fs::Permissions::from_mode(0o700))?;
        }
        let file = directory.as_ref().join("config.json");
        // A corrupt file must stop startup; never replace it with an empty config.
        let config = match fs::read(&file) {
            Ok(data) => serde_json::from_slice::<Config>(&data)
                .context("config.json 已损坏，请备份并修复后重新启动")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(e.into()),
        };
        for profile in &config.profiles {
            Profile::validate(profile).context("连接配置无效")?;
        }
        let modified = fs::metadata(&file).and_then(|meta| meta.modified()).ok();
        Ok(Self {
            file,
            config,
            credentials,
            modified,
        })
    }
    /// 配置文件被其他进程（例如桌面端）修改后重新加载，与本进程内存保持一致。
    pub fn refresh_if_changed(&mut self) -> Result<bool> {
        let current = fs::metadata(&self.file)
            .and_then(|meta| meta.modified())
            .ok();
        if current == self.modified {
            return Ok(false);
        }
        let config = match fs::read(&self.file) {
            Ok(data) => serde_json::from_slice::<Config>(&data)
                .context("config.json 已损坏，请备份并修复后重新启动")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(e.into()),
        };
        for profile in &config.profiles {
            Profile::validate(profile).context("连接配置无效")?;
        }
        self.config = config;
        self.modified = current;
        Ok(true)
    }
    fn commit(&mut self, config: Config) -> Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(self.file.parent().unwrap())?;
        serde_json::to_writer_pretty(&mut temp, &config)?;
        temp.write_all(b"\n")?;
        temp.as_file().sync_all()?;
        temp.persist(&self.file).context("无法原子保存配置")?;
        self.config = config;
        self.modified = fs::metadata(&self.file)
            .and_then(|meta| meta.modified())
            .ok();
        Ok(())
    }
    pub fn public_state(&self) -> Value {
        let profiles: Vec<_> = self
            .config
            .profiles
            .iter()
            .map(|p| {
                let mut p = p.clone();
                p["hasSecret"] = json!(self
                    .config
                    .secrets
                    .get(p["id"].as_str().unwrap_or_default())
                    .is_some_and(|v| v == KEYRING_MARKER));
                p
            })
            .collect();
        json!({"profiles":profiles,"settings":self.config.settings,"snippets":self.config.snippets,
            "history":self.config.history,
            "encryptionAvailable":self.credentials.available(),
            "legacyCredentials":self.config.secrets.values().any(|v| v != KEYRING_MARKER)})
    }
    pub fn data_dir(&self) -> &Path {
        self.file.parent().unwrap_or_else(|| Path::new("."))
    }
    pub fn save_history(&mut self, input: &Value) -> Result<Vec<String>> {
        let values = input
            .as_array()
            .context("历史记录需要是字符串数组")?;
        let mut history: Vec<String> = Vec::new();
        for value in values {
            let Some(text) = value.as_str() else { continue };
            let text: String = text
                .chars()
                .filter(|c| *c == '\t' || !c.is_control())
                .take(2000)
                .collect();
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            if history.iter().any(|known| known == text) {
                continue;
            }
            history.push(text.to_owned());
            if history.len() >= 500 {
                break;
            }
        }
        let mut next = self.config.clone();
        next.history = history.clone();
        self.commit(next)?;
        Ok(history)
    }
    pub fn known_hosts(&self) -> Vec<Value> {
        self.config
            .known_hosts
            .iter()
            .map(|(host, fingerprint)| json!({"host": host, "fingerprint": fingerprint}))
            .collect()
    }
    pub fn forget_host(&mut self, host: &str) -> Result<bool> {
        if !self.config.known_hosts.contains_key(host) {
            return Ok(false);
        }
        let mut next = self.config.clone();
        next.known_hosts.remove(host);
        self.commit(next)?;
        Ok(true)
    }
    pub fn profile(&self, id: &str) -> Option<Profile> {
        self.config
            .profiles
            .iter()
            .find(|p| p["id"] == id)
            .and_then(|p| Profile::validate(p).ok())
    }
    pub fn agent_settings(&self) -> AgentSettings {
        self.config.agent.clone()
    }
    pub fn settings(&self) -> Settings {
        self.config.settings.clone()
    }
    pub fn has_agent_key(&self) -> bool {
        self.config
            .secrets
            .get(AGENT_KEY)
            .is_some_and(|v| v == KEYRING_MARKER)
    }
    pub fn agent_key(&self) -> Result<Zeroizing<String>> {
        self.secret(AGENT_KEY)
    }
    pub fn save_agent(&mut self, settings: AgentSettings, input: &Value) -> Result<()> {
        let previous = if self.has_agent_key() {
            self.credentials.get(AGENT_KEY)?.map(Zeroizing::new)
        } else {
            None
        };
        let mut next = self.config.clone();
        let key = input["apiKey"].as_str().unwrap_or_default();
        if input["remember"] == true && !key.is_empty() {
            if !self.credentials.available() {
                bail!("系统凭据服务不可用，请取消保存 API Key，仅在本次运行使用");
            }
            self.credentials.set(AGENT_KEY, key)?;
            next.secrets.insert(AGENT_KEY.into(), KEYRING_MARKER.into());
        } else {
            if self.has_agent_key() {
                self.credentials.delete(AGENT_KEY)?;
            }
            next.secrets.remove(AGENT_KEY);
        }
        next.agent = settings;
        if let Err(error) = self.commit(next) {
            match previous {
                Some(key) => {
                    let _ = self.credentials.set(AGENT_KEY, &key);
                }
                None => {
                    let _ = self.credentials.delete(AGENT_KEY);
                }
            }
            return Err(error);
        }
        Ok(())
    }
    pub fn put_profile(&mut self, input: &Value) -> Result<Profile> {
        let p = Profile::validate(input)?;
        if p.auth == "key" && p.key_path.is_empty() {
            bail!("请先选择私钥文件");
        }
        let mut next = self.config.clone();
        let changed = self.profile(&p.id).is_some_and(|old| {
            old.auth != p.auth
                || old.key_path != p.key_path
                || old.host != p.host
                || old.port != p.port
                || old.username != p.username
        });
        let secret = Zeroizing::new(input["secret"].as_str().unwrap_or_default().to_owned());
        let set = p.remember && !secret.is_empty() && p.auth != "agent";
        let delete = changed || !p.remember || p.auth == "agent";
        let has_native = self
            .config
            .secrets
            .get(&p.id)
            .is_some_and(|v| v == KEYRING_MARKER);
        let previous = if has_native && (set || delete) {
            self.credentials.get(&p.id)?.map(Zeroizing::new)
        } else {
            None
        };
        if set {
            if !self.credentials.available() {
                bail!("系统加密不可用，无法保存密码");
            }
            self.credentials.set(&p.id, &secret)?;
            next.secrets.insert(p.id.clone(), KEYRING_MARKER.into());
        } else if delete {
            if has_native {
                self.credentials.delete(&p.id)?;
            }
            next.secrets.remove(&p.id);
        }
        let value = serde_json::to_value(&p)?;
        if let Some(old) = next.profiles.iter_mut().find(|v| v["id"] == p.id) {
            *old = value;
        } else {
            next.profiles.push(value);
        }
        if let Err(e) = self.commit(next) {
            if set || (delete && has_native) {
                match previous {
                    Some(value) => {
                        let _ = self.credentials.set(&p.id, &value);
                    }
                    None => {
                        let _ = self.credentials.delete(&p.id);
                    }
                }
            }
            return Err(e);
        }
        Ok(p)
    }
    pub fn secret(&self, id: &str) -> Result<Zeroizing<String>> {
        if self
            .config
            .secrets
            .get(id)
            .is_some_and(|v| v == KEYRING_MARKER)
        {
            return Ok(Zeroizing::new(
                self.credentials
                    .get(id)?
                    .context("已保存的密码不可用，请重新输入")?,
            ));
        }
        // Electron safeStorage ciphertext is kept intact, never mistaken for a password.
        Ok(Zeroizing::new(String::new()))
    }
    pub fn remove(&mut self, id: &str) -> Result<()> {
        let mut next = self.config.clone();
        next.profiles.retain(|p| p["id"] != id);
        let has_native = next.secrets.remove(id).is_some_and(|v| v == KEYRING_MARKER);
        let previous = if has_native {
            self.credentials.get(id)?.map(Zeroizing::new)
        } else {
            None
        };
        if has_native {
            self.credentials.delete(id)?;
        }
        if let Err(e) = self.commit(next) {
            if let Some(secret) = previous {
                let _ = self.credentials.set(id, &secret);
            }
            return Err(e);
        }
        Ok(())
    }
    pub fn save_settings(&mut self, settings: Settings) -> Result<Settings> {
        let mut next = self.config.clone();
        next.settings = settings.clone();
        self.commit(next)?;
        Ok(settings)
    }
    pub fn save_snippets(&mut self, snippets: Vec<Snippet>) -> Result<Vec<Snippet>> {
        let mut next = self.config.clone();
        next.snippets = snippets.clone();
        self.commit(next)?;
        Ok(snippets)
    }
    pub fn known_host(&self, host: &str) -> Option<&str> {
        self.config.known_hosts.get(host).map(String::as_str)
    }
    pub fn trust_host(&mut self, host: &str, fingerprint: &str) -> Result<()> {
        if let Some(old) = self.known_host(host) {
            if old != fingerprint {
                bail!("主机指纹发生变化，已拒绝连接");
            }
            return Ok(());
        }
        let mut next = self.config.clone();
        next.known_hosts.insert(host.into(), fingerprint.into());
        self.commit(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn product_rename_keeps_existing_data_and_prefers_new_config() {
        let base = tempfile::tempdir().unwrap();
        let directory = base.path().join("Mochi_SSH");
        let legacy = base.path().join("Mochi SSH");
        assert_eq!(release_data_directory(base.path()), directory);

        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("config.json"), b"{broken").unwrap();
        fs::create_dir_all(&directory).unwrap();
        assert_eq!(release_data_directory(base.path()), legacy);

        fs::write(directory.join("config.json"), b"{}").unwrap();
        assert_eq!(release_data_directory(base.path()), directory);
        assert_eq!(fs::read(legacy.join("config.json")).unwrap(), b"{broken");
    }
    #[derive(Default)]
    struct MemoryCredentials(Mutex<BTreeMap<String, String>>);
    impl Credentials for MemoryCredentials {
        fn available(&self) -> bool {
            true
        }
        fn get(&self, id: &str) -> Result<Option<String>> {
            Ok(self.0.lock().unwrap().get(id).cloned())
        }
        fn set(&self, id: &str, s: &str) -> Result<()> {
            self.0.lock().unwrap().insert(id.into(), s.into());
            Ok(())
        }
        fn delete(&self, id: &str) -> Result<()> {
            self.0.lock().unwrap().remove(id);
            Ok(())
        }
    }
    #[test]
    fn profiles_work_without_a_system_keyring() {
        struct Unavailable;
        impl Credentials for Unavailable {
            fn available(&self) -> bool {
                false
            }
            fn get(&self, _: &str) -> Result<Option<String>> {
                bail!("no keyring")
            }
            fn set(&self, _: &str, _: &str) -> Result<()> {
                bail!("no keyring")
            }
            fn delete(&self, _: &str) -> Result<()> {
                bail!("no keyring")
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::with_credentials(dir.path(), Arc::new(Unavailable)).unwrap();
        let p = s
            .put_profile(&json!({"host":"localhost","username":"test","remember":false}))
            .unwrap();
        assert!(s.secret(&p.id).unwrap().is_empty());
        assert_eq!(s.public_state()["encryptionAvailable"], false);
        s.remove(&p.id).unwrap();
        assert!(s
            .put_profile(
                &json!({"host":"localhost","username":"test","remember":true,"secret":"private"})
            )
            .is_err());
    }
    #[test]
    fn credentials_are_private_and_endpoint_changes_clear_them() {
        let dir = tempfile::tempdir().unwrap();
        let mut s =
            Store::with_credentials(dir.path(), Arc::new(MemoryCredentials::default())).unwrap();
        let mut p = json!({"id":"test","host":"localhost","username":"test","remember":true,"secret":"very-private"});
        s.put_profile(&p).unwrap();
        assert_eq!(&*s.secret("test").unwrap(), "very-private");
        assert!(!fs::read_to_string(dir.path().join("config.json"))
            .unwrap()
            .contains("very-private"));
        assert!(s.public_state().get("secrets").is_none());
        p["host"] = json!("other");
        p["secret"] = json!("");
        s.put_profile(&p).unwrap();
        assert!(s.secret("test").unwrap().is_empty());
    }
    #[test]
    fn corrupt_config_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, b"{broken").unwrap();
        assert!(
            Store::with_credentials(dir.path(), Arc::new(MemoryCredentials::default())).is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), b"{broken");
    }
    #[test]
    fn model_key_is_private_and_can_be_removed() {
        let dir = tempfile::tempdir().unwrap();
        let credentials = Arc::new(MemoryCredentials::default());
        let mut store = Store::with_credentials(dir.path(), credentials.clone()).unwrap();
        let settings =
            AgentSettings::validate(&json!({"baseUrl":"https://example.com/v1","model":"test"}))
                .unwrap();
        store
            .save_agent(
                settings.clone(),
                &json!({"apiKey":"private-model-key","remember":true}),
            )
            .unwrap();
        assert_eq!(store.agent_key().unwrap().as_str(), "private-model-key");
        assert!(!store
            .public_state()
            .to_string()
            .contains("private-model-key"));
        let content = fs::read_to_string(dir.path().join("config.json")).unwrap();
        assert!(!content.contains("private-model-key"));
        assert!(!content.contains("apiKey"));
        drop(store);
        let mut store = Store::with_credentials(dir.path(), credentials).unwrap();
        assert_eq!(store.agent_settings().model, "test");
        assert!(store.has_agent_key());
        store
            .save_agent(settings, &json!({"remember":false}))
            .unwrap();
        assert!(!store.has_agent_key());
        assert!(store.agent_key().unwrap().is_empty());
    }
    #[test]
    fn legacy_ciphertext_is_preserved_and_not_advertised() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("config.json"),r#"{"profiles":[{"id":"test","host":"localhost","username":"test"}],"secrets":{"test":"old-electron-ciphertext"},"knownHosts":{"localhost:22":"SHA256:test"}}"#).unwrap();
        let mut s =
            Store::with_credentials(dir.path(), Arc::new(MemoryCredentials::default())).unwrap();
        assert_eq!(s.public_state()["profiles"][0]["hasSecret"], false);
        assert_eq!(s.public_state()["legacyCredentials"], true);
        assert!(s.secret("test").unwrap().is_empty());
        s.save_settings(Settings::default()).unwrap();
        assert!(fs::read_to_string(dir.path().join("config.json"))
            .unwrap()
            .contains("old-electron-ciphertext"));
        assert!(s.trust_host("localhost:22", "SHA256:changed").is_err());
    }
    #[test]
    fn history_and_known_hosts_are_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let credentials = Arc::new(MemoryCredentials::default());
        let mut store = Store::with_credentials(dir.path(), credentials.clone()).unwrap();
        let saved = store
            .save_history(&json!(["uptime", "df -h", "uptime", "", "ls\nrm"]))
            .unwrap();
        assert_eq!(saved, vec!["uptime", "df -h", "lsrm"]);
        store.trust_host("nas:22", "SHA256:abc").unwrap();
        assert_eq!(store.known_hosts()[0]["host"], "nas:22");
        assert!(store.forget_host("nas:22").unwrap());
        assert!(store.known_hosts().is_empty());
        assert!(!store.forget_host("nas:22").unwrap());
        drop(store);
        let store = Store::with_credentials(dir.path(), credentials).unwrap();
        assert_eq!(store.public_state()["history"][0], "uptime");
        assert!(store.known_hosts().is_empty());
    }
    #[test]
    fn refreshes_when_config_changes_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let credentials = Arc::new(MemoryCredentials::default());
        let mut store = Store::with_credentials(dir.path(), credentials.clone()).unwrap();
        store.save_settings(Settings::default()).unwrap();
        assert!(!store.refresh_if_changed().unwrap());
        let path = dir.path().join("config.json");
        let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["settings"]["mcpAllowWrite"] = json!(true);
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
        assert!(store.refresh_if_changed().unwrap());
        assert!(store.settings().mcp_allow_write);
        assert!(!store.refresh_if_changed().unwrap());
        fs::write(&path, b"{broken").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(store.refresh_if_changed().is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{broken");
    }
    #[test]
    fn workspace_survives_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let credentials = Arc::new(MemoryCredentials::default());
        let mut store = Store::with_credentials(dir.path(), credentials.clone()).unwrap();
        store.save_settings(Settings::validate(&json!({"theme":"mint","workspace":{"browserVisible":true,"placement":"bottom","ratio":62,"sidebarVisible":false,"agentWidth":460}}))).unwrap();
        drop(store);
        let store = Store::with_credentials(dir.path(), credentials).unwrap();
        let saved = store.public_state();
        assert_eq!(saved["settings"]["workspace"]["placement"], "bottom");
        assert_eq!(saved["settings"]["workspace"]["ratio"], 62);
        assert_eq!(saved["settings"]["workspace"]["agentWidth"], 460);
        assert_eq!(saved["settings"]["theme"], "mint");
    }
}
