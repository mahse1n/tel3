use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
pub struct Config {
    pub api_id: i32,
    pub api_hash: String,
    /// Bot-API style chat ids (e.g. -1001234567890) of groups/channels the account is in.
    pub groups: Vec<i64>,
    #[serde(default = "default_part_size_mb")]
    pub part_size_mb: u64,
    #[serde(default = "default_level")]
    pub zstd_level: i32,
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    /// Optional SOCKS5 proxy, e.g. "socks5://127.0.0.1:2080". Env `TEL3_PROXY` overrides it.
    #[serde(default)]
    pub proxy: Option<String>,
}

fn default_part_size_mb() -> u64 {
    1900
}
fn default_level() -> i32 {
    3
}
fn default_data_dir() -> PathBuf {
    PathBuf::from("./data")
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&raw).context("parsing config")?;
        if let Ok(p) = std::env::var("TEL3_PROXY") {
            cfg.proxy = Some(p);
        }
        cfg.proxy = cfg.proxy.filter(|p| !p.trim().is_empty());
        if let Some(p) = &cfg.proxy {
            if !p.starts_with("socks5://") {
                bail!("proxy must be a socks5:// url (Telegram's MTProto can't go through an HTTP proxy), got {p}");
            }
        }
        if cfg.part_size_mb == 0 || cfg.part_size_mb > 2000 {
            bail!("config: part_size_mb must be in 1..=2000 (Telegram limit is 2 GB per file)");
        }
        std::fs::create_dir_all(&cfg.data_dir)?;
        Ok(cfg)
    }

    /// `store`/`get` need at least one group; `groups` (the helper) does not.
    pub fn require_groups(&self) -> Result<()> {
        if self.groups.is_empty() {
            bail!("config: `groups` must contain at least one chat id (run `tel3 groups` to list them)");
        }
        Ok(())
    }

    pub fn part_size_bytes(&self) -> u64 {
        self.part_size_mb * 1024 * 1024
    }
    pub fn session_path(&self) -> PathBuf {
        self.data_dir.join("tel3.session")
    }
    pub fn index_path(&self) -> PathBuf {
        self.data_dir.join("index.json")
    }
    pub fn tmp_dir(&self) -> PathBuf {
        self.data_dir.join("tmp")
    }
}
