//! Device home: `config.json`, `secret.key` and path helpers.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use synth_core::DeviceId;
use synth_engine::ShareConfig;
use synth_transport::PeerAddr;

/// The `--home` default shared by the CLI and the tray.
pub const DEFAULT_HOME: &str = "~/.synth-sync";

/// `config.json` in a device home.
#[derive(Clone, Serialize, Deserialize)]
pub struct FileConfig {
    pub name: String,
    pub device_id: DeviceId,
    pub listen: Vec<SocketAddr>,
    #[serde(default)]
    pub relays: Vec<String>,
    pub shares: Vec<ShareConfig>,
    pub peers: Vec<PeerAddr>,
    #[serde(default = "default_scan")]
    pub scan_interval_secs: f64,
}
pub fn default_scan() -> f64 {
    10.0
}

pub fn home_dir(s: &str) -> PathBuf {
    // Windows has no HOME unless a POSIX shell set one; USERPROFILE is the equivalent.
    if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\"))
        && let Some(h) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return PathBuf::from(h).join(rest);
    }
    PathBuf::from(s)
}

/// `canonicalize` on Windows returns verbatim paths (`\\?\D:\x`, `\\?\UNC\srv\x`). They work,
/// but they are surprising in config and logs, so store the ordinary spelling when it is
/// equivalent: a drive or UNC path whose components need no verbatim escape.
pub fn plain_path(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\")
        && rest.as_bytes().get(1) == Some(&b':')
        && rest.len() < 260
    {
        return PathBuf::from(rest);
    }
    p
}

pub fn load(home: &Path) -> Result<FileConfig> {
    let p = home.join("config.json");
    let s = std::fs::read_to_string(&p)
        .with_context(|| format!("read {} (run `synth-sync init`)", p.display()))?;
    Ok(serde_json::from_str(&s)?)
}

pub fn save(home: &Path, c: &FileConfig) -> Result<()> {
    let tmp = home.join("config.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(c)?)?;
    std::fs::rename(tmp, home.join("config.json"))?;
    Ok(())
}

pub fn load_secret(home: &Path) -> Result<[u8; 32]> {
    let s = std::fs::read_to_string(home.join("secret.key"))?;
    let v = hex::decode(s.trim())?;
    v.try_into().map_err(|_| anyhow::anyhow!("bad secret.key"))
}

pub fn abs(p: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(p)?;
    Ok(plain_path(std::fs::canonicalize(p)?))
}
