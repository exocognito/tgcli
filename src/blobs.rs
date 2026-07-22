//! Content-addressed blob store (ADR 0001 §4).
//!
//! Local CAS staging at `<store>/blobs/sha256/<hex>` plus an append-only
//! sidecar index `<store>/blobs/index.jsonl` (last line wins per sha256).
//! Upload to the physical home (R2) is a separate uploader concern.

use anyhow::{Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};

pub struct BlobStore {
    root: PathBuf,
}

impl BlobStore {
    pub fn open(store_dir: &str) -> Result<Self> {
        let root = Path::new(store_dir).join("blobs");
        std::fs::create_dir_all(root.join("sha256"))
            .with_context(|| format!("Failed to create blob dir under {}", root.display()))?;
        Ok(Self { root })
    }

    pub fn cas_path(&self, sha256_hex: &str) -> PathBuf {
        self.root.join("sha256").join(sha256_hex)
    }

    /// Hash a file and copy it into the CAS (no-op if already present).
    /// Returns (sha256 hex, byte length).
    pub fn store_file(&self, path: &Path) -> Result<(String, u64)> {
        let bytes = std::fs::read(path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        let sha = hex(&Sha256::digest(&bytes));
        let dest = self.cas_path(&sha);
        if !dest.exists() {
            // Write via temp + rename so a crash never leaves a wrong-content
            // file at a content-addressed path.
            let tmp = dest.with_extension(format!("tmp-{}", std::process::id()));
            std::fs::write(&tmp, &bytes)
                .with_context(|| format!("Failed to write {}", tmp.display()))?;
            std::fs::rename(&tmp, &dest)?;
        }
        Ok((sha, bytes.len() as u64))
    }

    /// Append an index line for a sha256. `source` is one
    /// `{channel, native_media_id, filename, event_id}` reference; existing
    /// sources for the same sha are merged (same blob, many references).
    pub fn append_index(
        &self,
        sha256: &str,
        bytes: u64,
        mime: Option<&str>,
        source: Value,
    ) -> Result<Value> {
        let index_path = self.root.join("index.jsonl");
        let mut sources = self
            .lookup_index(sha256)?
            .and_then(|e| e.get("sources").cloned())
            .and_then(|s| s.as_array().cloned())
            .unwrap_or_default();
        if !sources.contains(&source) {
            sources.push(source);
        }
        let first_seen = self
            .lookup_index(sha256)?
            .and_then(|e| e.get("first_seen").cloned())
            .unwrap_or_else(|| {
                json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            });
        let entry = json!({
            "sha256": sha256,
            "bytes": bytes,
            "mime": mime,
            "first_seen": first_seen,
            "sources": sources,
        });
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&index_path)?;
        let mut line = serde_json::to_string(&entry)?;
        line.push('\n');
        file.write_all(line.as_bytes())?;
        Ok(entry)
    }

    /// Latest index entry for a sha256 (last line wins).
    pub fn lookup_index(&self, sha256: &str) -> Result<Option<Value>> {
        let index_path = self.root.join("index.jsonl");
        let content = match std::fs::read_to_string(&index_path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).context("Failed to read blob index"),
        };
        Ok(content
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|e| e.get("sha256").and_then(Value::as_str) == Some(sha256))
            .next_back())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> String {
        let dir = std::env::temp_dir().join(format!(
            "tgcli-blobs-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.to_string_lossy().to_string()
    }

    #[test]
    fn store_file_is_content_addressed_and_idempotent() {
        let store = temp_store();
        let blobs = BlobStore::open(&store).unwrap();
        let src = Path::new(&store).join("hello.txt");
        std::fs::write(&src, b"hello world").unwrap();
        let (sha, bytes) = blobs.store_file(&src).unwrap();
        assert_eq!(
            sha,
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
        assert_eq!(bytes, 11);
        assert!(blobs.cas_path(&sha).exists());
        let (sha2, _) = blobs.store_file(&src).unwrap();
        assert_eq!(sha, sha2);
    }

    #[test]
    fn index_merges_sources_per_sha() {
        let store = temp_store();
        let blobs = BlobStore::open(&store).unwrap();
        let s1 = json!({"channel":"tg","native_media_id":"1/2","filename":"a.pdf","event_id":"tg:1"});
        let s2 = json!({"channel":"tg","native_media_id":"3/4","filename":"a.pdf","event_id":"tg:9"});
        blobs.append_index("abc", 5, Some("application/pdf"), s1.clone()).unwrap();
        let merged = blobs.append_index("abc", 5, Some("application/pdf"), s2).unwrap();
        assert_eq!(merged["sources"].as_array().unwrap().len(), 2);
        // Re-adding the same source does not duplicate it.
        let again = blobs.append_index("abc", 5, Some("application/pdf"), s1).unwrap();
        assert_eq!(again["sources"].as_array().unwrap().len(), 2);
        let latest = blobs.lookup_index("abc").unwrap().unwrap();
        assert_eq!(latest["sources"].as_array().unwrap().len(), 2);
        assert!(blobs.lookup_index("nope").unwrap().is_none());
    }
}
