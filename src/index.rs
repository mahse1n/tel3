//! Local index: file id -> where its parts live on Telegram.
//! Stored as JSON, written atomically (tmp file + rename).

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PartEntry {
    /// Account name from config. Missing in old index files, which means `default`.
    #[serde(default = "default_account")]
    pub account: String,
    pub idx: u32,
    pub chat_id: i64,
    pub msg_id: i32,
    pub size: u64,
    pub sha256: String,
}

fn default_account() -> String {
    "default".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FileEntry {
    pub id: String,
    pub name: String,
    /// rclone path. Empty on rows written before paths existed; those show up as `<id>/<name>`.
    #[serde(default)]
    pub path: String,
    pub size: u64,
    pub created_unix: u64,
    pub parts: Vec<PartEntry>,
}

impl FileEntry {
    /// Path `ls`, `get`, `rm`, and WebDAV use.
    pub fn location(&self) -> String {
        if !self.path.is_empty() {
            return self.path.clone();
        }
        let name = if self.name.is_empty() { "file".to_string() } else { self.name.replace('/', "_") };
        format!("{}/{}", self.id, name)
    }
}

/// `dir/file.bin`, no leading slash, no `.` or `..` segments.
pub fn normalize_path(raw: &str) -> Result<String> {
    let raw = raw.trim().trim_start_matches('/');
    if raw.is_empty() || raw.len() > 1024 || raw.contains('\\') || raw.contains('\0') {
        bail!("bad path");
    }
    let mut parts = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.chars().any(|c| c.is_control()) {
            bail!("bad path");
        }
        parts.push(seg);
    }
    Ok(parts.join("/"))
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Index {
    pub files: BTreeMap<String, FileEntry>,
    #[serde(skip)]
    path: PathBuf,
}

impl Index {
    pub fn open(path: &Path) -> Result<Self> {
        let mut idx = if path.exists() {
            let raw = std::fs::read_to_string(path)?;
            serde_json::from_str::<Index>(&raw).context("parsing index")?
        } else {
            Index::default()
        };
        idx.path = path.to_path_buf();
        Ok(idx)
    }

    pub fn get(&self, id: &str) -> Option<&FileEntry> {
        self.files.get(id)
    }

    /// Id wins. Otherwise the key is a path (`name`, `dir/name`, or `<id>/<name>` for old rows).
    pub fn resolve(&self, key: &str) -> Option<&FileEntry> {
        if let Some(e) = self.files.get(key) {
            return Some(e);
        }
        let path = normalize_path(key).ok()?;
        self.files.values().find(|e| e.location() == path)
    }

    pub fn list(&self) -> Vec<FileEntry> {
        let mut v: Vec<_> = self.files.values().cloned().collect();
        v.sort_by(|a, b| a.location().cmp(&b.location()));
        v
    }

    /// Insert `entry`. Any other row with the same location is removed and returned so the caller can delete its messages.
    pub fn insert(&mut self, entry: FileEntry) -> Result<Vec<FileEntry>> {
        let loc = entry.location();
        let old_ids: Vec<_> = self
            .files
            .values()
            .filter(|e| e.id != entry.id && e.location() == loc)
            .map(|e| e.id.clone())
            .collect();
        let mut removed = Vec::new();
        for id in old_ids {
            if let Some(e) = self.files.remove(&id) {
                removed.push(e);
            }
        }
        self.files.insert(entry.id.clone(), entry);
        self.save()?;
        Ok(removed)
    }

    pub fn remove(&mut self, id: &str) -> Result<Option<FileEntry>> {
        let old = self.files.remove(id);
        if old.is_some() {
            self.save()?;
        }
        Ok(old)
    }

    fn save(&self) -> Result<()> {
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("index.json");
        let mut idx = Index::open(&p).unwrap();
        let e = FileEntry {
            id: "abc".into(),
            name: "f.bin".into(),
            path: "f.bin".into(),
            size: 10,
            created_unix: 1,
            parts: vec![PartEntry {
                account: "a".into(),
                idx: 0,
                chat_id: -100,
                msg_id: 5,
                size: 7,
                sha256: "x".into(),
            }],
        };
        idx.insert(e.clone()).unwrap();
        let idx2 = Index::open(&p).unwrap();
        assert_eq!(idx2.get("abc"), Some(&e));
    }

    #[test]
    fn old_index_without_account_is_default() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("index.json");
        std::fs::write(
            &p,
            r#"{"files":{"abc":{"id":"abc","name":"f.bin","size":10,"created_unix":1,"parts":[{"idx":0,"chat_id":-100,"msg_id":5,"size":7,"sha256":"x"}]}}}"#,
        )
        .unwrap();
        let idx = Index::open(&p).unwrap();
        assert_eq!(idx.get("abc").unwrap().parts[0].account, "default");
        assert_eq!(idx.get("abc").unwrap().location(), "abc/f.bin");
    }

    #[test]
    fn same_path_replaces_and_remove_drops_the_row() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("index.json");
        let mut idx = Index::open(&p).unwrap();
        let mut first = sample("id1", "a.bin");
        first.size = 1;
        let second = sample("id2", "a.bin");
        assert!(idx.insert(first).unwrap().is_empty());
        let removed = idx.insert(second).unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].id, "id1");
        assert!(idx.get("id1").is_none());
        assert_eq!(idx.resolve("a.bin").unwrap().id, "id2");
        idx.remove("id2").unwrap();
        assert!(idx.resolve("a.bin").is_none());
    }

    #[test]
    fn normalize_rejects_dotdot() {
        assert!(normalize_path("../x").is_err());
        assert!(normalize_path("a/../../b").is_err());
        assert_eq!(normalize_path("/dir/file.bin").unwrap(), "dir/file.bin");
    }

    fn sample(id: &str, path: &str) -> FileEntry {
        FileEntry {
            id: id.into(),
            name: path.rsplit('/').next().unwrap().into(),
            path: path.into(),
            size: 4,
            created_unix: 1,
            parts: vec![],
        }
    }
}
