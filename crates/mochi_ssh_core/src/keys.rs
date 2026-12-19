//! SSH 密钥生成与公钥读取（OpenSSH 格式，Ed25519）。
use anyhow::{bail, Context, Result};
use ssh_key::{Algorithm, LineEnding, PrivateKey};

/// 生成 Ed25519 密钥，返回 (OpenSSH 私钥文本, OpenSSH 公钥行)。
pub fn generate(passphrase: &str, comment: &str) -> Result<(String, String)> {
    let mut rng = rand_core::OsRng;
    let mut key = PrivateKey::random(&mut rng, Algorithm::Ed25519).context("无法生成密钥")?;
    let comment: String = comment.trim().chars().take(200).collect();
    if !comment.is_empty() {
        key.set_comment(comment);
    }
    if !passphrase.is_empty() {
        key.encrypt(&mut rng, passphrase).context("无法加密私钥")?;
    }
    let private = key.to_openssh(LineEnding::LF).context("无法编码私钥")?;
    let public = key.public_key().to_openssh().context("无法编码公钥")?;
    Ok((private.as_str().to_owned(), public))
}

/// 从已保存的 OpenSSH 私钥文件推导公钥行。
pub fn public_from_file(path: &std::path::Path) -> Result<String> {
    let text = std::fs::read_to_string(path).context("无法读取私钥文件")?;
    if text.len() > 64 * 1024 {
        bail!("私钥文件过大");
    }
    let key = PrivateKey::from_openssh(&text).context("仅支持 OpenSSH 格式私钥")?;
    key.public_key().to_openssh().context("无法编码公钥")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_ed25519_and_reads_public_key() {
        let (private, public) = generate("", "mochi@test").unwrap();
        assert!(private.contains("BEGIN OPENSSH PRIVATE KEY"));
        assert!(public.starts_with("ssh-ed25519 "));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("id_ed25519");
        std::fs::write(&path, &private).unwrap();
        let derived = public_from_file(&path).unwrap();
        assert!(derived.starts_with("ssh-ed25519 "));
        assert_eq!(derived.split_whitespace().nth(1), public.split_whitespace().nth(1));
        let (encrypted, _) = generate("secret-pass", "").unwrap();
        let parsed = PrivateKey::from_openssh(&encrypted).unwrap();
        assert!(parsed.is_encrypted());
        assert!(public_from_file(std::path::Path::new("missing-key-file")).is_err());
    }
}
