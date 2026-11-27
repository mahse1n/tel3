mod chunk;
mod config;
mod index;
mod tg;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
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
    /// (helper) Log in and list chat ids, to fill `groups` in the config.
    Groups,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = Config::load(&cli.config)?;
    match cli.cmd {
        Cmd::Store { path } => {
            cfg.require_groups()?;
            store(&cfg, path).await
        }
        Cmd::Get { id, output } => {
            cfg.require_groups()?;
            get(&cfg, &id, output).await
        }
        Cmd::Groups => {
            // Connect without group validation, then list.
            let tg = Tg::connect(&cfg.session_path(), cfg.api_id, &cfg.api_hash, &[], cfg.proxy.as_deref()).await?;
            tg.list_dialogs().await
        }
    }
}

async fn store(cfg: &Config, path: PathBuf) -> Result<()> {
    if !path.is_file() {
        bail!("{} is not a file", path.display());
    }
    let size = std::fs::metadata(&path)?.len();
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
    let id = uuid::Uuid::new_v4().simple().to_string();
    let tg = Tg::connect(&cfg.session_path(), cfg.api_id, &cfg.api_hash, &cfg.groups, cfg.proxy.as_deref()).await?;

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
            let chat_id = cfg.groups[p.idx as usize % cfg.groups.len()];
            // Total is unknown while streaming, so the caption carries the index; the index file holds the count.
            let caption = format!("tel3:{id}:{}:{}\nname: {name}", p.idx, p.sha256);
            eprintln!("uploading part {} ({} MB) -> {chat_id}", p.idx, p.size / 1024 / 1024);
            let msg_id = tg.upload(chat_id, &p.path, &caption).await?;
            std::fs::remove_file(&p.path).ok();
            parts.push(PartEntry { idx: p.idx, chat_id, msg_id, size: p.size, sha256: p.sha256 });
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
    let tg = Tg::connect(&cfg.session_path(), cfg.api_id, &cfg.api_hash, &cfg.groups, cfg.proxy.as_deref()).await?;

    let work = cfg.tmp_dir().join(format!("get-{id}"));
    std::fs::create_dir_all(&work)?;
    let mut local = Vec::new();
    for p in &entry.parts {
        let dest = work.join(format!("part{:04}", p.idx));
        eprintln!("downloading part {}/{} ({} MB)", p.idx + 1, entry.parts.len(), p.size / 1024 / 1024);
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
