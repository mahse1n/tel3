mod chunk;
mod config;
mod index;
mod tg;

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
    /// Store this file. Prints its id.
    Store { path: PathBuf },
    /// Give me the file with this id.
    Get {
        id: String,
        /// Output path (default: original file name in current dir)
        #[arg(short, long)]
        output: Option<PathBuf>,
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

async fn store(cfg: &Config, path: PathBuf) -> Result<()> {
    if !path.is_file() {
        bail!("{} is not a file", path.display());
    }
    let size = std::fs::metadata(&path)?.len();
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
    let id = uuid::Uuid::new_v4().simple().to_string();
    let slots = cfg.slots();
    let names: Vec<String> = cfg
        .accounts
        .iter()
        .filter(|a| !a.groups.is_empty())
        .map(|a| a.name.clone())
        .collect();
    let pool = connect_pool(cfg, &names).await?;

    let work = cfg.tmp_dir().join(&id);
    // Compression runs on a blocking thread; each finished part is sent through a channel of
    // capacity 1, so at most ~2 parts exist on disk at once (one uploading, one being written).
    let (tx, mut rx) = tokio::sync::mpsc::channel::<chunk::LocalPart>(1);
    let (input, dir, prefix, part_size, level) = (path.clone(), work.clone(), id.clone(), cfg.part_size_bytes(), cfg.zstd_level);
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
    let mut index = Index::open(&cfg.index_path())?;
    index.insert(FileEntry { id: id.clone(), name, size, created_unix, parts })?;
    println!("{id}");
    Ok(())
}

async fn get(cfg: &Config, id: &str, output: Option<PathBuf>) -> Result<()> {
    let index = Index::open(&cfg.index_path())?;
    let entry = index.get(id).with_context(|| format!("no file with id {id}"))?.clone();
    let mut names = Vec::new();
    for p in &entry.parts {
        cfg.account(&p.account)
            .with_context(|| format!("part {} is on account {}, which is not in config", p.idx, p.account))?;
        if !names.iter().any(|n: &String| n == &p.account) {
            names.push(p.account.clone());
        }
    }
    let pool = connect_pool(cfg, &names).await?;

    let work = cfg.tmp_dir().join(format!("get-{id}"));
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

    let out = output.unwrap_or_else(|| PathBuf::from(&entry.name));
    let res = tokio::task::spawn_blocking({
        let out = out.clone();
        move || chunk::join_decompress(&local, &out)
    })
    .await?;
    std::fs::remove_dir_all(&work).ok();
    let n = res?;
    if n != entry.size {
        bail!("size mismatch: expected {}, got {n}", entry.size);
    }
    println!("{}", out.display());
    Ok(())
}
