//! Unified append-only channel event log (ADR 0001, docs/adrs/0001-channel-adapter-interface.md).
//!
//! One JSONL file per channel store: `<store>/log/events.jsonl`. Every line is
//! an envelope carrying `v`, `seq` (per-channel monotonic cursor), `event_id`
//! (`tg:<seq>`), `ts`, `channel`, `dir`, `type`, `chat`, `sender`, `native`.
//! Appends are serialized with an exclusive file lock so the daemon and
//! one-shot commands can write concurrently; `seq` is derived from the last
//! complete line, so a torn final line after a crash is skipped by both the
//! appender and consumers.

use anyhow::{Context, Result};
use fs2::FileExt;
use grammers_session::defs::{PeerId, PeerKind};
use serde_json::{json, Map, Value};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const CHANNEL: &str = "tg";

/// Bytes of tail to scan for the last complete line's `seq`.
const TAIL_SCAN_BYTES: u64 = 64 * 1024;

pub struct EventLog {
    path: PathBuf,
}

impl EventLog {
    pub fn open(store_dir: &str) -> Result<Self> {
        let dir = Path::new(store_dir).join("log");
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("Failed to create log dir {}", dir.display()))?;
        Ok(Self {
            path: dir.join("events.jsonl"),
        })
    }

    #[allow(dead_code)] // used by tests and the e2e harness docs
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one event, filling `v`/`seq`/`event_id`/`ts`/`channel`.
    /// `fields` must provide `dir`, `type`, `chat`, `sender`, `native` and any
    /// type-specific extras. Returns the full event as appended.
    pub fn append(&self, mut fields: Map<String, Value>) -> Result<Value> {
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&self.path)
            .with_context(|| format!("Failed to open {}", self.path.display()))?;
        file.lock_exclusive()
            .context("Failed to lock event log")?;
        let result = (|| {
            let (last, terminated) = last_seq(&mut file)?;
            if !terminated {
                // Heal a torn final line (crash mid-append) by terminating it,
                // so the new event doesn't concatenate into the garbage.
                file.write_all(b"\n")?;
            }
            let seq = last + 1;
            fields.insert("v".into(), json!(1));
            fields.insert("seq".into(), json!(seq));
            fields.insert("event_id".into(), json!(format!("{}:{}", CHANNEL, seq)));
            fields.insert(
                "ts".into(),
                json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
            );
            fields.insert("channel".into(), json!(CHANNEL));
            let event = Value::Object(fields);
            let mut line = serde_json::to_string(&event)?;
            line.push('\n');
            file.write_all(line.as_bytes())?;
            file.flush()?;
            Ok(event)
        })();
        let _ = FileExt::unlock(&file);
        result
    }

    /// All parseable events in order. Torn/corrupt lines are skipped.
    pub fn read_all(&self) -> Result<Vec<Value>> {
        let content = match std::fs::read(&self.path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).context("Failed to read event log"),
        };
        Ok(String::from_utf8_lossy(&content)
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .collect())
    }

    /// The recorded `ok:true` result for an idempotency key, if any.
    pub fn find_ok_result(&self, idempotency_key: &str) -> Result<Option<Value>> {
        Ok(self.read_all()?.into_iter().rev().find(|e| {
            e.get("type").and_then(Value::as_str) == Some("result")
                && e.get("ok").and_then(Value::as_bool) == Some(true)
                && e.get("idempotency_key").and_then(Value::as_str) == Some(idempotency_key)
        }))
    }
}

/// Last committed seq in the log tail, plus whether the file currently ends
/// with a newline (false means a torn final line from a crashed append).
fn last_seq(file: &mut File) -> Result<(u64, bool)> {
    let len = file.seek(SeekFrom::End(0))?;
    let start = len.saturating_sub(TAIL_SCAN_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut buf)?;
    let terminated = len == 0 || buf.last() == Some(&b'\n');
    let tail = String::from_utf8_lossy(&buf);
    for line in tail.lines().rev() {
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            if let Some(seq) = v.get("seq").and_then(Value::as_u64) {
                return Ok((seq, terminated));
            }
        }
    }
    Ok((0, terminated))
}

/// Envelope field builder: the caller-supplied portion of an event.
pub fn ev(
    dir: &str,
    event_type: &str,
    chat: Option<String>,
    sender: Option<String>,
    native: Value,
) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("dir".into(), json!(dir));
    m.insert("type".into(), json!(event_type));
    m.insert("chat".into(), chat.map(Value::from).unwrap_or(Value::Null));
    m.insert(
        "sender".into(),
        sender.map(Value::from).unwrap_or(Value::Null),
    );
    m.insert("native".into(), native);
    m
}

/// Channel-qualified address from a grammers PeerId. Uses the peer *namespace*
/// (user/chat/channel) per ADR 0001 — never the cosmetic group/channel
/// distinction, which is not derivable from every update.
pub fn tg_address(pid: PeerId) -> Option<String> {
    match pid.kind() {
        PeerKind::User => Some(format!("tg:user:{}", pid.bare_id())),
        PeerKind::UserSelf => None, // sentinel; bare_id() would panic
        PeerKind::Chat => Some(format!("tg:chat:{}", pid.bare_id())),
        PeerKind::Channel => Some(format!("tg:channel:{}", pid.bare_id())),
    }
}

/// Address from a raw TL peer (reactions, read receipts, typing updates).
pub fn tg_address_from_raw_peer(peer: &grammers_tl_types::enums::Peer) -> String {
    use grammers_tl_types::enums::Peer;
    match peer {
        Peer::User(u) => format!("tg:user:{}", u.user_id),
        Peer::Chat(c) => format!("tg:chat:{}", c.chat_id),
        Peer::Channel(c) => format!("tg:channel:{}", c.channel_id),
    }
}

/// Parse a `tg:<kind>:<id>` address into (kind, bare id).
pub fn parse_tg_address(addr: &str) -> Result<(&str, i64)> {
    let mut parts = addr.splitn(3, ':');
    let channel = parts.next().unwrap_or_default();
    let kind = parts.next().unwrap_or_default();
    let id = parts.next().unwrap_or_default();
    if channel != CHANNEL {
        anyhow::bail!("Address {:?} is not a tg: address", addr);
    }
    if !matches!(kind, "user" | "chat" | "channel") {
        anyhow::bail!(
            "Address {:?} has unknown kind {:?} (expected user|chat|channel)",
            addr,
            kind
        );
    }
    let id: i64 = id
        .parse()
        .with_context(|| format!("Address {:?} has a non-numeric id", addr))?;
    Ok((match kind {
        "user" => "user",
        "chat" => "chat",
        _ => "channel",
    }, id))
}

/// Blob-ref (state "referenced") for inbound media, per ADR 0001 §4. The
/// native handle (chat_id + msg_id) is what the resolver needs to re-fetch;
/// mime/filename/bytes are best-effort hints.
pub fn blob_ref_for_media(
    media: &grammers_client::types::Media,
    chat_id: i64,
    msg_id: i32,
) -> Value {
    use grammers_client::types::Media;
    let (kind, mime, filename, bytes) = match media {
        Media::Photo(_) => ("photo", None, None, None),
        Media::Document(doc) => (
            if doc.duration().is_some() {
                if doc.resolution().is_some() {
                    "video"
                } else {
                    "audio"
                }
            } else {
                "document"
            },
            doc.mime_type().map(str::to_string),
            if doc.name().is_empty() {
                None
            } else {
                Some(doc.name().to_string())
            },
            Some(doc.size()),
        ),
        Media::Sticker(_) => ("sticker", None, None, None),
        Media::Contact(_) => ("contact", None, None, None),
        Media::Geo(_) | Media::GeoLive(_) | Media::Venue(_) => ("geo", None, None, None),
        Media::Poll(_) => ("poll", None, None, None),
        Media::Dice(_) => ("dice", None, None, None),
        Media::WebPage(_) => ("webpage", None, None, None),
        _ => ("media", None, None, None),
    };
    json!({
        "state": "referenced",
        "kind": kind,
        "mime": mime,
        "filename": filename,
        "bytes": bytes,
        "sha256": null,
        "url": null,
        "native": {"chat_id": chat_id, "msg_id": msg_id.to_string()},
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> String {
        let dir = std::env::temp_dir().join(format!(
            "tgcli-eventlog-test-{}-{}",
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
    fn seq_is_monotonic_and_envelope_filled() {
        let store = temp_store();
        let log = EventLog::open(&store).unwrap();
        let e1 = log
            .append(ev("in", "message", Some("tg:user:1".into()), None, json!({})))
            .unwrap();
        let e2 = log
            .append(ev("out", "result", Some("tg:user:1".into()), None, json!({})))
            .unwrap();
        assert_eq!(e1["seq"], 1);
        assert_eq!(e2["seq"], 2);
        assert_eq!(e1["event_id"], "tg:1");
        assert_eq!(e1["v"], 1);
        assert_eq!(e1["channel"], "tg");
        assert_eq!(e1["dir"], "in");
        assert_eq!(e2["type"], "result");
        assert!(e1["ts"].as_str().unwrap().ends_with('Z'));
    }

    #[test]
    fn torn_final_line_is_skipped_for_seq_and_reads() {
        let store = temp_store();
        let log = EventLog::open(&store).unwrap();
        log.append(ev("in", "message", None, None, json!({}))).unwrap();
        // Simulate a crash mid-append: partial JSON with no trailing newline.
        let mut f = OpenOptions::new().append(true).open(log.path()).unwrap();
        f.write_all(b"{\"v\":1,\"seq\":2,\"typ").unwrap();
        drop(f);
        let e = log.append(ev("in", "message", None, None, json!({}))).unwrap();
        assert_eq!(e["seq"], 2); // torn line never committed seq 2
        assert_eq!(log.read_all().unwrap().len(), 2);
    }

    #[test]
    fn idempotency_lookup_finds_only_ok_results() {
        let store = temp_store();
        let log = EventLog::open(&store).unwrap();
        let mut fail = ev("out", "result", None, None, json!({}));
        fail.insert("ok".into(), json!(false));
        fail.insert("idempotency_key".into(), json!("k1"));
        log.append(fail).unwrap();
        assert!(log.find_ok_result("k1").unwrap().is_none());

        let mut ok = ev("out", "result", None, None, json!({"msg_id": "5"}));
        ok.insert("ok".into(), json!(true));
        ok.insert("idempotency_key".into(), json!("k1"));
        log.append(ok).unwrap();
        let found = log.find_ok_result("k1").unwrap().unwrap();
        assert_eq!(found["native"]["msg_id"], "5");
        assert!(log.find_ok_result("other").unwrap().is_none());
    }

    #[test]
    fn address_parse_roundtrip() {
        assert_eq!(parse_tg_address("tg:user:5211979817").unwrap(), ("user", 5211979817));
        assert_eq!(parse_tg_address("tg:chat:987").unwrap(), ("chat", 987));
        assert_eq!(parse_tg_address("tg:channel:112233").unwrap(), ("channel", 112233));
        assert!(parse_tg_address("wa:123@s.whatsapp.net").is_err());
        assert!(parse_tg_address("tg:group:1").is_err());
        assert!(parse_tg_address("tg:user:abc").is_err());
    }
}
