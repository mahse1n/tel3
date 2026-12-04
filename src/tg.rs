//! Thin wrapper over grammers (MTProto user account => 2 GB per file).

use anyhow::{anyhow, bail, Context, Result};
use grammers_client::media::Media;
use grammers_client::message::InputMessage;
use grammers_client::{Client, SenderPool, SignInError};
use grammers_mtsender::ConnectionParams;
use grammers_session::storages::SqliteSession;
use grammers_session::types::PeerRef;
use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::Arc;

#[derive(Clone)]
pub struct Tg {
    pub client: Client,
    /// Bot-API chat id -> peer reference (with access hash) for configured groups.
    peers: HashMap<i64, PeerRef>,
}

fn prompt(msg: &str) -> Result<String> {
    print!("{msg}");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

impl Tg {
    pub async fn connect(
        session_path: &Path,
        api_id: i32,
        api_hash: &str,
        groups: &[i64],
        proxy: Option<&str>,
    ) -> Result<Self> {
        let session = Arc::new(
            SqliteSession::open(session_path)
                .await
                .map_err(|e| anyhow!("opening session: {e}"))?,
        );
        let params = ConnectionParams { proxy_url: proxy.map(str::to_string), ..Default::default() };
        if let Some(p) = proxy {
            eprintln!("using proxy {p}");
        }
        let SenderPool { runner, handle, .. } =
            SenderPool::with_configuration(Arc::clone(&session), api_id, params);
        let client = Client::new(handle);
        tokio::spawn(runner.run());

        if !client.is_authorized().await? {
            eprintln!("Not logged in. Logging in with a user account (needed for 2 GB uploads).");
            let phone = prompt("Phone number (international format, e.g. +98912...): ")?;
            let token = client.request_login_code(&phone, api_hash).await?;
            let code = prompt("Login code sent by Telegram: ")?;
            match client.sign_in(&token, &code).await {
                Ok(_) => {}
                Err(SignInError::PasswordRequired(pt)) => {
                    let hint = pt.hint().unwrap_or("none").to_string();
                    let pw = prompt(&format!("2FA password (hint: {hint}): "))?;
                    client.check_password(pt, pw).await?;
                }
                Err(e) => bail!("sign in failed: {e}"),
            }
            eprintln!("Logged in. Session saved to {}", session_path.display());
        }

        // Resolve configured groups from the dialog list (gives us access hashes).
        let mut peers = HashMap::new();
        let mut dialogs = client.iter_dialogs();
        while let Some(d) = dialogs.next().await? {
            if let Some(id) = d.peer_id().bot_api_dialog_id() {
                if groups.contains(&id) {
                    peers.insert(id, d.peer_ref());
                }
            }
        }
        let missing: Vec<_> = groups.iter().filter(|g| !peers.contains_key(g)).collect();
        if !missing.is_empty() {
            bail!("these groups were not found in the account's chats: {missing:?} (run `tel3 groups` to list ids)");
        }
        Ok(Self { client, peers })
    }

    /// Print all chats (account, id, name) this login can see. Helper to fill `groups`.
    pub async fn list_dialogs(&self, account: &str) -> Result<()> {
        let mut dialogs = self.client.iter_dialogs();
        while let Some(d) = dialogs.next().await? {
            let id = d.peer_id().bot_api_dialog_id().unwrap_or_default();
            println!("{account:<16} {id:>16}  {}", d.peer().name().unwrap_or("<unnamed>"));
        }
        Ok(())
    }

    fn peer(&self, chat_id: i64) -> Result<PeerRef> {
        self.peers
            .get(&chat_id)
            .copied()
            .ok_or_else(|| anyhow!("chat {chat_id} is not in configured groups"))
    }

    /// Upload a local file as a document with `caption`. Returns the message id.
    pub async fn upload(&self, chat_id: i64, path: &Path, caption: &str) -> Result<i32> {
        let peer = self.peer(chat_id)?;
        let uploaded = self.client.upload_file(path).await.context("uploading part")?;
        let msg = self
            .client
            .send_message(peer, InputMessage::new().text(caption).document(uploaded))
            .await
            .context("sending part message")?;
        Ok(msg.id())
    }

    /// Download the document attached to message `msg_id` in `chat_id` into `dest`.
    pub async fn download(&self, chat_id: i64, msg_id: i32, dest: &Path) -> Result<()> {
        let peer = self.peer(chat_id)?;
        let msg = self
            .client
            .get_messages_by_id(peer, &[msg_id])
            .await?
            .into_iter()
            .next()
            .flatten()
            .ok_or_else(|| anyhow!("message {msg_id} in chat {chat_id} not found (deleted?)"))?;
        let media: Media = msg.media().ok_or_else(|| anyhow!("message {msg_id} has no file"))?;
        self.client.download_media(&media, dest).await.context("downloading part")?;
        Ok(())
    }

    /// Delete messages in one chat. Missing messages come back as an error from Telegram.
    pub async fn delete(&self, chat_id: i64, msg_ids: &[i32]) -> Result<()> {
        if msg_ids.is_empty() {
            return Ok(());
        }
        let peer = self.peer(chat_id)?;
        self.client.delete_messages(peer, msg_ids).await.context("deleting messages")?;
        Ok(())
    }
}
