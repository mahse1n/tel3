mod chunk;
mod config;
mod index;
mod tg;
mod webdav;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use config::Config;
use index::{FileEntry, Index, PartEntry};
use tg::Tg;

#[derive(Parser)]
#[command(name = "tel3", about = "Telegram as cold storage")]
struct Cli {
    /// Path to config file
    #[arg(short, long, default_value = "tel3.toml")]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Store this file. Prints its id. The path is the file name.
    Store { path: PathBuf },
    /// Give me the file with this id or path.
    Get {
        id: String,
        /// Output path (default: the file name)
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// List stored files: path, size, id.
    Ls,
    /// Delete the file and its Telegram messages.
    Rm { id: String },
    /// WebDAV on 127.0.0.1:8787 for rclone. One transfer at a time.
    Serve {
        /// Listen address
        #[arg(long, default_value = "127.0.0.1:8787")]
        addr: String,
    },
    /// Log in and list chat ids, to fill `groups` in the config.
    Groups {
        /// Only this account. Default: every account, one login after another.
        #[arg(long)]
        account: Option<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = Config::load(&cli.config)?;
    match cli.cmd {
        Cmd::Store { path } => {
            cfg.require_slots()?;
            store(&cfg, path).await
        }
        Cmd::Get { id, output } => {
            cfg.require_slots()?;
            get(&cfg, &id, output).await
        }
        Cmd::Ls => ls(&cfg),
        Cmd::Rm { id } => {
            cfg.require_slots()?;
            rm(&cfg, &id).await
        }
        Cmd::Serve { addr } => {
            cfg.require_slots()?;
            webdav::serve(cfg, &addr).await
        }
        Cmd::Groups { account } => list_groups(&cfg, account.as_deref()).await,
    }
}

/// Connect the named accounts with their configured groups, so uploads and downloads can resolve peers.
async fn connect_pool(cfg: &Config, names: &[String]) -> Result<HashMap<String, Tg>> {
    let mut pool = HashMap::new();
    for name in names {
        let account = cfg.account(name)?;
        let tg = Tg::connect(
            &account.session_path,
            cfg.api_id,
            &cfg.api_hash,
            &account.groups,
            cfg.proxy.as_deref(),
        )
        .await?;
        pool.insert(account.name.clone(), tg);
    }
    Ok(pool)
}

async fn list_groups(cfg: &Config, only: Option<&str>) -> Result<()> {
    let accounts: Vec<_> = match only {
        Some(name) => vec![cfg.account(name)?],
        None => cfg.accounts.iter().collect(),
    };
    for account in accounts {
        // Empty group list: login and print chats without requiring `groups` to be filled in yet.
        let tg = Tg::connect(
            &account.session_path,
            cfg.api_id,
            &cfg.api_hash,
            &[],
            cfg.proxy.as_deref(),
        )
        .await?;
        tg.list_dialogs(&account.name).await?;
    }
    Ok(())
}

fn ls(cfg: &Config) -> Result<()> {
    let index = Index::open(&cfg.index_path())?;
    for e in index.list() {
        println!("{}\t{}\t{}", e.location(), e.size, e.id);
    }
    Ok(())
}

async fn store(cfg: &Config, path: PathBuf) -> Result<()> {
    if !path.is_file() {
        bail!("{} is not a file", path.display());
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
    let names: Vec<String> = cfg
        .accounts
        .iter()
        .filter(|a| !a.groups.is_empty())
        .map(|a| a.name.clone())
        .collect();
    let pool = connect_pool(cfg, &names).await?;
    let id = store_file(cfg, &pool, &path, &name).await?;
    println!("{id}");
    Ok(())
}

pub(crate) async fn store_file(cfg: &Config, pool: &HashMap<String, Tg>, src: &std::path::Path, remote: &str) -> Result<String> {
    let remote = index::normalize_path(remote)?;
    if !src.is_file() {
        bail!("{} is not a file", src.display());
    }
    let size = std::fs::metadata(src)?.len();
    let name = remote.rsplit('/').next().unwrap_or(&remote).to_string();
    let id = uuid::Uuid::new_v4().simple().to_string();
    let slots = cfg.slots();

    let work = cfg.tmp_dir().join(&id);
    // Compression runs on a blocking thread; each finished part is sent through a channel of
    // capacity 1, so at most ~2 parts exist on disk at once (one uploading, one being written).
    let (tx, mut rx) = tokio::sync::mpsc::channel::<chunk::LocalPart>(1);
    let (input, dir, prefix, part_size, level) = (src.to_path_buf(), work.clone(), id.clone(), cfg.part_size_bytes(), cfg.zstd_level);
    let producer = tokio::task::spawn_blocking(move || {
        chunk::compress_split(&input, &dir, &prefix, part_size, level, |p| {
            tx.blocking_send(p).map_err(|_| anyhow::anyhow!("uploader stopped"))
        })
    });

    let mut parts = Vec::new();
    let upload_result: Result<()> = async {
        while let Some(p) = rx.recv().await {
            let (account, chat_id) = &slots[p.idx as usize % slots.len()];
            // Total is unknown while streaming, so the caption carries the index; the index file holds the count.
            let caption = format!("tel3:{id}:{}:{}\nname: {name}", p.idx, p.sha256);
            eprintln!("uploading part {} ({} MB) -> {account} {chat_id}", p.idx, p.size / 1024 / 1024);
            let tg = pool.get(account).with_context(|| format!("account {account} is not connected"))?;
            let msg_id = tg.upload(*chat_id, &p.path, &caption).await?;
            std::fs::remove_file(&p.path).ok();
            parts.push(PartEntry {
                account: account.clone(),
                idx: p.idx,
                chat_id: *chat_id,
                msg_id,
                size: p.size,
                sha256: p.sha256,
            });
        }
        Ok(())
    }
    .await;
    drop(rx);
    let produced = producer.await.context("compressor panicked")?;
    std::fs::remove_dir_all(&work).ok();
    upload_result?;
    produced?;

    let created_unix = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let removed = {
        let mut index = Index::open(&cfg.index_path())?;
        index.insert(FileEntry { id: id.clone(), name, path: remote, size, created_unix, parts })?
    };
    for old in removed {
        eprintln!("replacing {}", old.location());
        delete_messages(pool, &old).await;
    }
    Ok(id)
}

async fn get(cfg: &Config, id: &str, output: Option<PathBuf>) -> Result<()> {
    let index = Index::open(&cfg.index_path())?;
    let entry = index.resolve(id).with_context(|| format!("no file {id}"))?.clone();
    let mut names = Vec::new();
    for p in &entry.parts {
        cfg.account(&p.account)
            .with_context(|| format!("part {} is on account {}, which is not in config", p.idx, p.account))?;
        if !names.iter().any(|n: &String| n == &p.account) {
            names.push(p.account.clone());
        }
    }
    let pool = connect_pool(cfg, &names).await?;
    let out = output.unwrap_or_else(|| PathBuf::from(&entry.name));
    fetch_entry(cfg, &pool, &entry.id, &out).await?;
    println!("{}", out.display());
    Ok(())
}

async fn rm(cfg: &Config, id: &str) -> Result<()> {
    let index = Index::open(&cfg.index_path())?;
    let entry = index.resolve(id).with_context(|| format!("no file {id}"))?.clone();
    let mut names = Vec::new();
    for p in &entry.parts {
        if !names.iter().any(|n| n == &p.account) {
            names.push(p.account.clone());
        }
    }
    let pool = connect_pool(cfg, &names).await?;
    remove_file(cfg, &pool, &entry.id).await
}

pub(crate) async fn fetch_entry(cfg: &Config, pool: &HashMap<String, Tg>, key: &str, output: &std::path::Path) -> Result<()> {
    let index = Index::open(&cfg.index_path())?;
    let entry = index.resolve(key).with_context(|| format!("no file {key}"))?.clone();

    let work = cfg.tmp_dir().join(format!("get-{}", entry.id));
    std::fs::create_dir_all(&work)?;
    let mut local = Vec::new();
    for p in &entry.parts {
        let dest = work.join(format!("part{:04}", p.idx));
        eprintln!(
            "downloading part {}/{} ({} MB) from {}",
            p.idx + 1,
            entry.parts.len(),
            p.size / 1024 / 1024,
            p.account
        );
        let tg = pool.get(&p.account).with_context(|| format!("account {} is not connected", p.account))?;
        tg.download(p.chat_id, p.msg_id, &dest).await?;
        local.push((dest, p.sha256.clone()));
    }

    let res = tokio::task::spawn_blocking({
        let out = output.to_path_buf();
        move || chunk::join_decompress(&local, &out)
    })
    .await?;
    std::fs::remove_dir_all(&work).ok();
    let n = res?;
    if n != entry.size {
        bail!("size mismatch: expected {}, got {n}", entry.size);
    }
    Ok(())
}

pub(crate) async fn remove_file(cfg: &Config, pool: &HashMap<String, Tg>, key: &str) -> Result<()> {
    let index = Index::open(&cfg.index_path())?;
    let entry = index.resolve(key).with_context(|| format!("no file {key}"))?.clone();
    delete_messages(pool, &entry).await;
    let mut index = Index::open(&cfg.index_path())?;
    index.remove(&entry.id)?;
    Ok(())
}

async fn delete_messages(pool: &HashMap<String, Tg>, entry: &FileEntry) {
    let mut groups: std::collections::BTreeMap<(String, i64), Vec<i32>> = Default::default();
    for p in &entry.parts {
        groups.entry((p.account.clone(), p.chat_id)).or_default().push(p.msg_id);
    }
    for ((account, chat_id), ids) in groups {
        let Some(tg) = pool.get(&account) else {
            eprintln!("warning: account {account} is not connected; left messages {ids:?} in {chat_id}");
            continue;
        };
        if let Err(e) = tg.delete(chat_id, &ids).await {
            eprintln!("warning: delete {ids:?} in {chat_id}: {e:#}");
        }
    }
}
