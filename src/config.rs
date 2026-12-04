use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// One Telegram login. `api_id` / `api_hash` stay on [`Config`]: they name the app, not the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub name: String,
    pub groups: Vec<i64>,
    pub session_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub api_id: i32,
    pub api_hash: String,
    pub accounts: Vec<Account>,
    pub part_size_mb: u64,
    pub zstd_level: i32,
    pub data_dir: PathBuf,
    /// Optional SOCKS5 proxy, e.g. "socks5://127.0.0.1:2080". Env `TEL3_PROXY` overrides it.
    pub proxy: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawConfig {
    api_id: i32,
    api_hash: String,
    /// Single-account form. Ignored when `accounts` is set, and an error if both are set.
    #[serde(default)]
    groups: Vec<i64>,
    #[serde(default)]
    accounts: Vec<RawAccount>,
    #[serde(default = "default_part_size_mb")]
    part_size_mb: u64,
    #[serde(default = "default_level")]
    zstd_level: i32,
    #[serde(default = "default_data_dir")]
    data_dir: PathBuf,
    #[serde(default)]
    proxy: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawAccount {
    name: String,
    #[serde(default)]
    groups: Vec<i64>,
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
        let raw_text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let mut raw: RawConfig = toml::from_str(&raw_text).context("parsing config")?;
        if let Ok(p) = std::env::var("TEL3_PROXY") {
            raw.proxy = Some(p);
        }
        raw.proxy = raw.proxy.filter(|p| !p.trim().is_empty());
        if let Some(p) = &raw.proxy {
            if !p.starts_with("socks5://") {
                bail!("proxy must be a socks5:// url (Telegram's MTProto can't go through an HTTP proxy), got {p}");
            }
        }
        if raw.part_size_mb == 0 || raw.part_size_mb > 2000 {
            bail!("config: part_size_mb must be in 1..=2000 (Telegram limit is 2 GB per file)");
        }

        let accounts = resolve_accounts(&raw.data_dir, &raw.groups, &raw.accounts)?;
        std::fs::create_dir_all(&raw.data_dir)?;
        for a in &accounts {
            if let Some(parent) = a.session_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
        }

        Ok(Config {
            api_id: raw.api_id,
            api_hash: raw.api_hash,
            accounts,
            part_size_mb: raw.part_size_mb,
            zstd_level: raw.zstd_level,
            data_dir: raw.data_dir,
            proxy: raw.proxy,
        })
    }

    /// `store`/`get` need at least one chat. `groups` does not.
    pub fn require_slots(&self) -> Result<()> {
        if self.slots().is_empty() {
            bail!("config: add at least one chat id (run `tel3 groups` to list them)");
        }
        Ok(())
    }

    /// Round-robin targets: every group of every account, in config order.
    pub fn slots(&self) -> Vec<(String, i64)> {
        self.accounts
            .iter()
            .flat_map(|a| a.groups.iter().map(|g| (a.name.clone(), *g)))
            .collect()
    }

    pub fn account(&self, name: &str) -> Result<&Account> {
        self.accounts
            .iter()
            .find(|a| a.name == name)
            .ok_or_else(|| anyhow!("no account {name} in config"))
    }

    pub fn part_size_bytes(&self) -> u64 {
        self.part_size_mb * 1024 * 1024
    }
    pub fn index_path(&self) -> PathBuf {
        self.data_dir.join("index.json")
    }
    pub fn tmp_dir(&self) -> PathBuf {
        self.data_dir.join("tmp")
    }
}

fn resolve_accounts(data_dir: &Path, groups: &[i64], accounts: &[RawAccount]) -> Result<Vec<Account>> {
    if accounts.is_empty() {
        return Ok(vec![Account {
            name: "default".into(),
            groups: groups.to_vec(),
            session_path: data_dir.join("tel3.session"),
        }]);
    }
    if !groups.is_empty() {
        bail!("config: `groups` is only for the single-account form. With [[accounts]], put chat ids under each account");
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(accounts.len());
    for a in accounts {
        if !valid_account_name(&a.name) {
            bail!("config: account name {:?} must be letters, digits, '-' or '_'", a.name);
        }
        if !seen.insert(a.name.clone()) {
            bail!("config: duplicate account name {}", a.name);
        }
        out.push(Account {
            name: a.name.clone(),
            groups: a.groups.clone(),
            session_path: data_dir.join("sessions").join(format!("{}.session", a.name)),
        });
    }
    Ok(out)
}

fn valid_account_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_cfg(dir: &Path, body: &str) -> PathBuf {
        let p = dir.join("tel3.toml");
        std::fs::write(&p, body).unwrap();
        p
    }

    #[test]
    fn legacy_config_is_one_default_account() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let p = write_cfg(
            dir.path(),
            &format!(
                r#"
api_id = 1
api_hash = "abc"
groups = [-100, -200]
data_dir = "{}"
"#,
                data.display()
            ),
        );
        let cfg = Config::load(&p).unwrap();
        assert_eq!(cfg.accounts.len(), 1);
        assert_eq!(cfg.accounts[0].name, "default");
        assert_eq!(cfg.accounts[0].groups, vec![-100, -200]);
        assert_eq!(cfg.accounts[0].session_path, data.join("tel3.session"));
        assert_eq!(cfg.slots(), vec![("default".into(), -100), ("default".into(), -200)]);
    }

    #[test]
    fn named_accounts_get_their_own_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let p = write_cfg(
            dir.path(),
            &format!(
                r#"
api_id = 1
api_hash = "abc"
data_dir = "{}"

[[accounts]]
name = "a"
groups = [-100]

[[accounts]]
name = "b"
groups = [-200, -300]
"#,
                data.display()
            ),
        );
        let cfg = Config::load(&p).unwrap();
        assert_eq!(
            cfg.slots(),
            vec![
                ("a".into(), -100),
                ("b".into(), -200),
                ("b".into(), -300),
            ]
        );
        assert_eq!(cfg.account("a").unwrap().session_path, data.join("sessions/a.session"));
        assert_eq!(cfg.account("b").unwrap().session_path, data.join("sessions/b.session"));
        assert!(data.join("sessions").is_dir());
    }

    #[test]
    fn accounts_and_top_level_groups_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_cfg(
            dir.path(),
            r#"
api_id = 1
api_hash = "abc"
groups = [-100]
data_dir = "data"

[[accounts]]
name = "a"
groups = [-200]
"#,
        );
        let err = Config::load(&p).unwrap_err().to_string();
        assert!(err.contains("single-account"), "{err}");
    }

    #[test]
    fn duplicate_account_name_fails() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_cfg(
            dir.path(),
            r#"
api_id = 1
api_hash = "abc"

[[accounts]]
name = "a"

[[accounts]]
name = "a"
"#,
        );
        let err = Config::load(&p).unwrap_err().to_string();
        assert!(err.contains("duplicate"), "{err}");
    }
}
