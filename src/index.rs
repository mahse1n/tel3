//! Local index: file id -> where its parts live on Telegram.
//! Stored as JSON, written atomically (tmp file + rename).

use anyhow::{Context, Result};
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
    pub size: u64,
    pub created_unix: u64,
    pub parts: Vec<PartEntry>,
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

    pub fn insert(&mut self, entry: FileEntry) -> Result<()> {
        self.files.insert(entry.id.clone(), entry);
        self.save()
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
    }
}
