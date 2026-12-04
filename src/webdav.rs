//! WebDAV on localhost so rclone can `copy` and `ls`.
//! One Telegram transfer at a time. Virtual folders are path prefixes, not chats.

use anyhow::{anyhow, Context, Result};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

use crate::config::Config;
use crate::index::{self, Index};
use crate::tg::Tg;

struct State {
    cfg: Config,
    /// Serializes store / get / rm. Listing does not take this.
    gate: Mutex<()>,
    pool: Mutex<Option<HashMap<String, Tg>>>,
}

pub async fn serve(cfg: Config, addr: &str) -> Result<()> {
    let listener = TcpListener::bind(addr).await.with_context(|| format!("binding {addr}"))?;
    let bound = listener.local_addr()?;
    eprintln!("webdav on http://{bound}/");
    eprintln!("rclone remote: type webdav, url http://{bound}/, vendor other");
    eprintln!("use --transfers 1");
    run(listener, Arc::new(State { cfg, gate: Mutex::new(()), pool: Mutex::new(None) })).await
}

async fn run(listener: TcpListener, state: Arc<State>) -> Result<()> {
    loop {
        let (sock, _) = listener.accept().await?;
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(e) = handle(sock, state).await {
                eprintln!("webdav: {e:#}");
            }
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Dir,
    File { size: u64, mtime: u64 },
}

struct Item {
    path: String,
    kind: Kind,
}

struct Head {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    rest: Vec<u8>,
}

async fn handle(mut sock: TcpStream, state: Arc<State>) -> Result<()> {
    let head = match read_head(&mut sock).await? {
        Some(h) => h,
        None => return Ok(()),
    };
    if header(&head, "expect").is_some_and(|v| v.to_ascii_lowercase().contains("100-continue")) {
        sock.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
    }
    let result = dispatch(&mut sock, &state, &head).await;
    if let Err(e) = result {
        eprintln!("webdav {}: {e:#}", head.target);
        let _ = write_bytes(&mut sock, 500, "text/plain", b"error\n").await;
    }
    Ok(())
}

async fn dispatch(sock: &mut TcpStream, state: &State, head: &Head) -> Result<()> {
    let method = head.method.as_str();
    if method == "OPTIONS" {
        return write_bytes(sock, 200, "text/plain", b"").await;
    }
    let path = match url_path(&head.target) {
        Ok(p) => p,
        Err(_) => return write_bytes(sock, 400, "text/plain", b"bad path\n").await,
    };
    let files = load_files(&state.cfg)?;
    match method {
        "PROPFIND" => {
            let depth = header(head, "depth").unwrap_or("1");
            let depth = if depth == "0" { 0 } else { 1 };
            match propfind_xml(&files, &path, depth) {
                Ok(body) => write_bytes(sock, 207, "application/xml; charset=utf-8", body.as_bytes()).await,
                Err(code) => write_bytes(sock, code, "text/plain", b"not found\n").await,
            }
        }
        "MKCOL" => {
            if path.is_empty() {
                return write_bytes(sock, 405, "text/plain", b"\n").await;
            }
            match stat(&files, &path) {
                Some(Item { kind: Kind::File { .. }, .. }) => write_bytes(sock, 409, "text/plain", b"file exists\n").await,
                _ => write_bytes(sock, 201, "text/plain", b"").await,
            }
        }
        "HEAD" | "GET" => match stat(&files, &path) {
            Some(Item { kind: Kind::File { size, mtime }, .. }) => {
                let headers = format!(
                    "Content-Type: application/octet-stream\r\nContent-Length: {size}\r\nLast-Modified: {}\r\n",
                    http_date(mtime)
                );
                if method == "GET" {
                    let _guard = state.gate.lock().await;
                    let pool = state.pool().await?;
                    let tmp = state.cfg.tmp_dir().join(format!("dav-get-{}", uuid::Uuid::new_v4().simple()));
                    std::fs::create_dir_all(state.cfg.tmp_dir())?;
                    if let Err(e) = crate::fetch_entry(&state.cfg, &pool, &path, &tmp).await {
                        let _ = tokio::fs::remove_file(&tmp).await;
                        return Err(e);
                    }
                    write_head(sock, 200, &headers).await?;
                    let mut file = tokio::fs::File::open(&tmp).await?;
                    let copy = tokio::io::copy(&mut file, sock).await;
                    let _ = tokio::fs::remove_file(&tmp).await;
                    copy?;
                } else {
                    write_head(sock, 200, &headers).await?;
                }
                Ok(())
            }
            Some(_) => write_bytes(sock, 405, "text/plain", b"directory\n").await,
            None => write_bytes(sock, 404, "text/plain", b"not found\n").await,
        },
        "PUT" => {
            if path.is_empty() {
                return write_bytes(sock, 405, "text/plain", b"\n").await;
            }
            if matches!(stat(&files, &path), Some(Item { kind: Kind::Dir, .. })) {
                return write_bytes(sock, 409, "text/plain", b"directory\n").await;
            }
            let len: u64 = header(head, "content-length")
                .ok_or_else(|| anyhow!("PUT needs Content-Length"))?
                .parse()
                .context("Content-Length")?;
            let tmp = state.cfg.tmp_dir().join(format!("dav-put-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(state.cfg.tmp_dir())?;
            let _guard = state.gate.lock().await;
            let write = write_body(sock, &head.rest, len, &tmp).await;
            if let Err(e) = write {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(e);
            }
            let pool = state.pool().await?;
            let stored = crate::store_file(&state.cfg, &pool, &tmp, &path).await;
            let _ = tokio::fs::remove_file(&tmp).await;
            stored?;
            write_bytes(sock, 201, "text/plain", b"").await
        }
        "DELETE" => {
            if path.is_empty() {
                return write_bytes(sock, 405, "text/plain", b"\n").await;
            }
            match stat(&files, &path) {
                Some(Item { kind: Kind::Dir, .. }) => {
                    if children(&files, &path).is_empty() {
                        write_bytes(sock, 204, "text/plain", b"").await
                    } else {
                        write_bytes(sock, 409, "text/plain", b"directory not empty\n").await
                    }
                }
                Some(_) => {
                    let _guard = state.gate.lock().await;
                    let pool = state.pool().await?;
                    crate::remove_file(&state.cfg, &pool, &path).await?;
                    write_bytes(sock, 204, "text/plain", b"").await
                }
                None => write_bytes(sock, 404, "text/plain", b"not found\n").await,
            }
        }
        _ => write_bytes(sock, 405, "text/plain", b"\n").await,
    }
}

impl State {
    async fn pool(&self) -> Result<HashMap<String, Tg>> {
        let mut guard = self.pool.lock().await;
        if guard.is_none() {
            let names: Vec<String> = self
                .cfg
                .accounts
                .iter()
                .filter(|a| !a.groups.is_empty())
                .map(|a| a.name.clone())
                .collect();
            *guard = Some(crate::connect_pool(&self.cfg, &names).await?);
        }
        Ok(guard.as_ref().unwrap().clone())
    }
}

fn load_files(cfg: &Config) -> Result<Vec<(String, u64, u64)>> {
    let index = Index::open(&cfg.index_path())?;
    Ok(index.list().into_iter().map(|e| (e.location(), e.size, e.created_unix)).collect())
}

fn stat(files: &[(String, u64, u64)], path: &str) -> Option<Item> {
    if path.is_empty() {
        return Some(Item { path: String::new(), kind: Kind::Dir });
    }
    if let Some((_, size, mtime)) = files.iter().find(|(loc, _, _)| loc == path) {
        return Some(Item { path: path.to_string(), kind: Kind::File { size: *size, mtime: *mtime } });
    }
    let prefix = format!("{path}/");
    if files.iter().any(|(loc, _, _)| loc.starts_with(&prefix)) {
        return Some(Item { path: path.to_string(), kind: Kind::Dir });
    }
    None
}

fn children(files: &[(String, u64, u64)], dir: &str) -> Vec<Item> {
    let prefix = if dir.is_empty() { String::new() } else { format!("{dir}/") };
    let mut dirs = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for (loc, size, mtime) in files {
        let Some(rest) = loc.strip_prefix(&prefix) else { continue };
        if rest.is_empty() {
            continue;
        }
        if let Some((name, _)) = rest.split_once('/') {
            if dirs.insert(name.to_string()) {
                let path = join(dir, name);
                out.push(Item { path, kind: Kind::Dir });
            }
        } else {
            out.push(Item { path: join(dir, rest), kind: Kind::File { size: *size, mtime: *mtime } });
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") }
}

fn propfind_xml(files: &[(String, u64, u64)], path: &str, depth: u8) -> Result<String, u16> {
    let Some(item) = stat(files, path) else { return Err(404) };
    let mut body = String::from(r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:">"#);
    push_response(&mut body, &item);
    if depth >= 1 {
        if matches!(item.kind, Kind::Dir) {
            for child in children(files, path) {
                push_response(&mut body, &child);
            }
        }
    }
    body.push_str("</D:multistatus>");
    Ok(body)
}

fn push_response(body: &mut String, item: &Item) {
    let is_dir = matches!(item.kind, Kind::Dir);
    body.push_str("<D:response><D:href>");
    body.push_str(&xml_escape(&href(&item.path, is_dir)));
    body.push_str("</D:href><D:propstat><D:prop>");
    if is_dir {
        body.push_str("<D:resourcetype><D:collection/></D:resourcetype>");
    } else {
        body.push_str("<D:resourcetype/>");
        if let Kind::File { size, mtime } = item.kind {
            body.push_str(&format!("<D:getcontentlength>{size}</D:getcontentlength><D:getlastmodified>{}</D:getlastmodified>", http_date(mtime)));
        }
    }
    body.push_str("</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>");
}

fn href(path: &str, is_dir: bool) -> String {
    if path.is_empty() {
        return "/".into();
    }
    let enc = path.split('/').map(encode_seg).collect::<Vec<_>>().join("/");
    if is_dir { format!("/{enc}/") } else { format!("/{enc}") }
}

fn encode_seg(seg: &str) -> String {
    let mut out = String::new();
    for b in seg.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn url_path(target: &str) -> Result<String> {
    let target = target.split('?').next().unwrap_or(target);
    if target == "*" {
        return Ok(String::new());
    }
    let decoded = percent_decode(target).ok_or_else(|| anyhow!("bad encoding"))?;
    let trimmed = decoded.trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    index::normalize_path(trimmed).map_err(|_| anyhow!("bad path"))
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let h = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn header<'a>(head: &'a Head, name: &str) -> Option<&'a str> {
    head.headers.get(name).map(String::as_str)
}

async fn read_head(sock: &mut TcpStream) -> Result<Option<Head>> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let end = loop {
        if buf.len() > 64 * 1024 {
            return Err(anyhow!("headers too large"));
        }
        let n = sock.read(&mut tmp).await?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(anyhow!("connection closed"));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
    };
    let text = std::str::from_utf8(&buf[..end]).context("headers are not utf-8")?;
    let mut lines = text.split("\r\n");
    let request = lines.next().ok_or_else(|| anyhow!("empty request"))?;
    let mut parts = request.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    if method.is_empty() {
        return Err(anyhow!("bad request line"));
    }
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok(Some(Head { method, target, headers, rest: buf[end + 4..].to_vec() }))
}

async fn write_body(sock: &mut TcpStream, rest: &[u8], len: u64, dest: &std::path::Path) -> Result<()> {
    let mut file = tokio::fs::File::create(dest).await?;
    let mut got = 0u64;
    let take = std::cmp::min(rest.len() as u64, len) as usize;
    if take > 0 {
        file.write_all(&rest[..take]).await?;
        got += take as u64;
    }
    let mut tmp = vec![0u8; 1024 * 1024];
    while got < len {
        let want = std::cmp::min(tmp.len() as u64, len - got) as usize;
        let n = sock.read(&mut tmp[..want]).await?;
        if n == 0 {
            return Err(anyhow!("truncated upload"));
        }
        file.write_all(&tmp[..n]).await?;
        got += n as u64;
    }
    file.flush().await?;
    Ok(())
}

async fn write_bytes(sock: &mut TcpStream, code: u16, content_type: &str, body: &[u8]) -> Result<()> {
    let headers = format!("Content-Type: {content_type}\r\nContent-Length: {}\r\n", body.len());
    write_head(sock, code, &headers).await?;
    sock.write_all(body).await?;
    Ok(())
}

async fn write_head(sock: &mut TcpStream, code: u16, extra: &str) -> Result<()> {
    let text = status_text(code);
    let head = format!(
        "HTTP/1.1 {code} {text}\r\nConnection: close\r\nDAV: 1, 2\r\nAllow: OPTIONS, HEAD, GET, PUT, DELETE, PROPFIND, MKCOL\r\n{extra}\r\n"
    );
    sock.write_all(head.as_bytes()).await?;
    Ok(())
}

fn status_text(code: u16) -> &'static str {
    match code {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        207 => "Multi-Status",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

fn http_date(unix: u64) -> String {
    let days = (unix / 86400) as i64;
    let tod = unix % 86400;
    let hour = tod / 3600;
    let min = (tod % 3600) / 60;
    let sec = tod % 60;
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"][(m as usize) - 1];
    let weekday = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][(days.rem_euclid(7)) as usize];
    format!("{weekday}, {d:02} {month} {y:04} {hour:02}:{min:02}:{sec:02} GMT")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files() -> Vec<(String, u64, u64)> {
        vec![
            ("a.bin".into(), 10, 0),
            ("dir/b.bin".into(), 20, 0),
            ("dir/sub/c.bin".into(), 30, 0),
        ]
    }

    #[test]
    fn listing_splits_prefixes() {
        let f = files();
        let root = children(&f, "");
        assert_eq!(root.len(), 2);
        assert!(matches!(root[0].kind, Kind::File { size: 10, .. }));
        assert_eq!(root[0].path, "a.bin");
        assert!(matches!(root[1].kind, Kind::Dir));
        assert_eq!(root[1].path, "dir");
        let dir = children(&f, "dir");
        assert_eq!(dir[0].path, "dir/b.bin");
        assert_eq!(dir[1].path, "dir/sub");
        assert!(stat(&f, "nope").is_none());
        assert!(matches!(stat(&f, "dir/sub"), Some(Item { kind: Kind::Dir, .. })));
    }

    #[test]
    fn propfind_lists_root() {
        let xml = propfind_xml(&files(), "", 1).unwrap();
        assert!(xml.contains("<D:href>/a.bin</D:href>"), "{xml}");
        assert!(xml.contains("<D:href>/dir/</D:href>"), "{xml}");
        assert!(xml.contains("<D:getcontentlength>10</D:getcontentlength>"), "{xml}");
        assert!(!xml.contains("b.bin"), "{xml}");
    }

    #[test]
    fn epoch_is_thursday() {
        assert_eq!(http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
    }

    #[tokio::test]
    async fn propfind_over_http() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let cfg_path = dir.path().join("tel3.toml");
        std::fs::write(
            &cfg_path,
            format!(
                "api_id = 1\napi_hash = \"abc\"\ngroups = [-100]\ndata_dir = \"{}\"\n",
                data.display()
            ),
        )
        .unwrap();
        let cfg = Config::load(&cfg_path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(State { cfg, gate: Mutex::new(()), pool: Mutex::new(None) });
        tokio::spawn(async move { run(listener, state).await.unwrap() });

        let mut sock = TcpStream::connect(addr).await.unwrap();
        sock.write_all(b"PROPFIND / HTTP/1.1\r\nHost: localhost\r\nDepth: 1\r\nContent-Length: 0\r\n\r\n").await.unwrap();
        let mut buf = Vec::new();
        sock.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.starts_with("HTTP/1.1 207 "), "{text}");
        assert!(text.contains("<D:href>/</D:href>"), "{text}");
    }
}
