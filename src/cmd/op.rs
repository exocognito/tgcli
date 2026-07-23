//! Channel-adapter outbound command grammar (ADR 0001 §6).
//!
//! Accepts one JSON command (via `--json` or stdin), appends an `intent`
//! event, executes the verb, appends and prints a `result` event. Unsupported
//! verbs produce a typed `unsupported` result — never a silent no-op. If the
//! command carries an `idempotency_key` that already has an `ok:true` result
//! in the log, the recorded result is re-emitted without re-executing.
//!
//! Exit status: 0 whenever a result event was produced (even `ok:false` —
//! the outcome is in the line); non-zero only when the command itself is
//! unparseable and no result exists.

use crate::app::send::SendSplit;
use crate::app::App;
use crate::blobs::BlobStore;
use crate::eventlog::{self, EventLog};
use crate::Cli;
use anyhow::{Context, Result};
use clap::Args;
use fs2::FileExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::OpenOptions;
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Args, Debug, Clone)]
pub struct OpArgs {
    /// Command JSON (reads a single JSON object from stdin when omitted)
    #[arg(long)]
    pub json: Option<String>,
}

struct Outcome {
    ok: bool,
    native: Value,
    error: Option<Value>,
    blob: Option<Value>,
}

impl Outcome {
    fn ok(native: Value) -> Self {
        Self { ok: true, native, error: None, blob: None }
    }
    fn fail(code: &str, message: String) -> Self {
        Self {
            ok: false,
            native: json!({}),
            error: Some(json!({"code": code, "message": message})),
            blob: None,
        }
    }
}

pub async fn run(cli: &Cli, args: &OpArgs) -> Result<()> {
    let raw = match &args.json {
        Some(s) => s.clone(),
        None => {
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .context("Failed to read command from stdin")?;
            buf
        }
    };
    let mut cmd: Value =
        serde_json::from_str(raw.trim()).context("Command is not valid JSON")?;
    let verb = cmd
        .get("verb")
        .and_then(Value::as_str)
        .context("Command is missing \"verb\"")?
        .to_string();
    let to = cmd
        .get("to")
        .and_then(Value::as_str)
        .context("Command is missing \"to\"")?
        .to_string();
    if cmd.get("cmd_id").and_then(Value::as_str).is_none() {
        cmd["cmd_id"] = json!(format!("c-{:016x}", rand::random::<u64>()));
    }
    let cmd_id = cmd["cmd_id"].as_str().unwrap().to_string();
    let idempotency_key = cmd
        .get("idempotency_key")
        .and_then(Value::as_str)
        .map(str::to_string);
    // Absence of a result defaults to not-ok (ADR 0001 §2): every command has
    // a bounded lifetime, recorded as an absolute deadline on the intent.
    let timeout_ms = match cmd.get("timeout_ms") {
        None => Some(DEFAULT_TIMEOUT_MS),
        Some(v) => v.as_u64().filter(|ms| *ms > 0),
    };

    let store_dir = cli.store_dir();
    let log = EventLog::open(&store_dir)?;

    // De-risk #3, item 2b: hold a per-key lock across the whole
    // find→execute→append critical section. Without it, two processes with the
    // same idempotency_key both pass the find (no result yet) and both fire the
    // network send. The lock is cross-process (advisory flock on a per-key file)
    // and released when `_key_lock` drops at the end of `run`.
    let _key_lock = match &idempotency_key {
        Some(key) => Some(KeyLock::acquire(&store_dir, key)?),
        None => None,
    };

    // Idempotent replay: re-emit the recorded result, do not re-execute. Under
    // the key lock this recheck closes the TOCTOU — a concurrent sender that got
    // here first has already appended its result before releasing.
    if let Some(key) = &idempotency_key {
        if let Some(prior) = log.find_ok_result(key)? {
            println!("{}", serde_json::to_string(&prior)?);
            return Ok(());
        }
    }

    let chat = eventlog::parse_tg_address(&to).ok().map(|_| to.clone());

    // Intent first: the command is on record before any network attempt.
    let mut intent = eventlog::ev("out", "intent", chat.clone(), None, json!({}));
    intent.insert("cmd".into(), cmd.clone());
    intent.insert(
        "deadline".into(),
        timeout_ms
            .map(|ms| {
                json!((chrono::Utc::now() + chrono::Duration::milliseconds(ms as i64))
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            })
            .unwrap_or(Value::Null),
    );
    log.append(intent)?;

    let outcome = execute(cli, &store_dir, &verb, &to, &cmd, timeout_ms).await;

    let mut result = eventlog::ev("out", "result", chat, None, outcome.native);
    result.insert("cmd_id".into(), json!(cmd_id));
    result.insert(
        "idempotency_key".into(),
        idempotency_key.map(Value::from).unwrap_or(Value::Null),
    );
    result.insert("verb".into(), json!(verb));
    result.insert("ok".into(), json!(outcome.ok));
    result.insert(
        "error".into(),
        outcome.error.clone().unwrap_or(Value::Null),
    );
    if let Some(blob) = &outcome.blob {
        result.insert("blob".into(), blob.clone());
    }
    let result_event = log.append(result)?;
    println!("{}", serde_json::to_string(&result_event)?);

    // Outbound media: record the CAS reference in the blob index, keyed by the
    // result event that carries it.
    if let (Some(blob), true) = (&outcome.blob, outcome.ok) {
        if let (Some(sha), Some(event_id)) = (
            blob.get("sha256").and_then(Value::as_str),
            result_event.get("event_id").and_then(Value::as_str),
        ) {
            let blobs = BlobStore::open(&store_dir)?;
            blobs.append_index(
                sha,
                blob.get("bytes").and_then(Value::as_u64).unwrap_or(0),
                blob.get("mime").and_then(Value::as_str),
                json!({
                    "channel": "tg",
                    "native_media_id": format!(
                        "{}/{}",
                        result_event["native"]["chat_id"],
                        result_event["native"]["msg_id"].as_str().unwrap_or("")
                    ),
                    "filename": blob.get("filename").cloned().unwrap_or(Value::Null),
                    "event_id": event_id,
                }),
            )?;
        }
    }
    Ok(())
}

const DEFAULT_TIMEOUT_MS: u64 = 30_000;

async fn execute(
    cli: &Cli,
    store_dir: &str,
    verb: &str,
    to: &str,
    cmd: &Value,
    timeout_ms: Option<u64>,
) -> Outcome {
    let supported = matches!(
        verb,
        "send.text" | "send.media" | "react" | "edit" | "delete" | "read" | "typing"
    );
    if !supported {
        return Outcome::fail(
            "unsupported",
            format!("verb {:?} is not supported by tg in user mode", verb),
        );
    }

    let Some(timeout_ms) = timeout_ms else {
        return Outcome::fail(
            "bad_command",
            "timeout_ms must be a positive integer (milliseconds)".into(),
        );
    };

    let (_kind, chat_id) = match eventlog::parse_tg_address(to) {
        Ok(v) => v,
        Err(e) => return Outcome::fail("bad_address", format!("{e:#}")),
    };

    match tokio::time::timeout(
        std::time::Duration::from_millis(timeout_ms),
        run_verb(cli, store_dir, verb, chat_id, cmd),
    )
    .await
    {
        Err(_) => Outcome::fail(
            "timeout",
            format!("no outcome within {timeout_ms} ms — result unknown; the send may still land"),
        ),
        Ok(Ok(outcome)) => outcome,
        Ok(Err(e)) => Outcome::fail("send_failed", format!("{e:#}")),
    }
}

async fn run_verb(
    cli: &Cli,
    store_dir: &str,
    verb: &str,
    chat_id: i64,
    cmd: &Value,
) -> Result<Outcome> {
    let str_field = |k: &str| cmd.get(k).and_then(Value::as_str).map(str::to_string);
    let target_id = |k: &str| -> Result<i64> {
        str_field(k)
            .with_context(|| format!("verb requires {:?} (native message id)", k))?
            .parse::<i64>()
            .context("native message id must be numeric for tg")
    };
    let topic = cmd.get("topic").and_then(Value::as_i64).map(|t| t as i32);

    match verb {
        "send.text" => {
            let text = str_field("text").context("send.text requires \"text\"")?;
            let parse_mode = str_field("parse_mode").unwrap_or_else(|| "none".into());
            let reply_to = match str_field("reply_to") {
                Some(s) => Some(s.parse::<i32>().context("reply_to must be numeric for tg")?),
                None => None,
            };
            if reply_to.is_some() && topic.is_some() {
                return Ok(Outcome::fail(
                    "unsupported",
                    "reply_to combined with topic is not supported yet".into(),
                ));
            }
            let mut app = App::new(cli).await?;
            if let Some(t) = topic {
                let msg_id = app.send_text_to_topic(chat_id, t, &text, &parse_mode).await?;
                Ok(Outcome::ok(json!({"chat_id": chat_id, "msg_id": msg_id.to_string()})))
            } else if let Some(r) = reply_to {
                let msg_id = app.send_text_reply(chat_id, &text, r, &parse_mode).await?;
                Ok(Outcome::ok(json!({"chat_id": chat_id, "msg_id": msg_id.to_string()})))
            } else {
                // De-risk #3, item 2a: the split reports network success even if
                // the local store write fails, so a retry does not double-send.
                let split = app.send_text_split(chat_id, &text, &parse_mode).await?;
                Ok(send_text_split_outcome(chat_id, split))
            }
        }
        "send.media" => {
            let path = PathBuf::from(
                str_field("path").context("send.media requires \"path\"")?,
            );
            let media = str_field("media").unwrap_or_else(|| "document".into());
            let caption = str_field("caption").unwrap_or_default();
            // Hash + store in the CAS before sending (ADR 0001 §4): the
            // outbound blob ref is born materialized.
            let blobs = BlobStore::open(store_dir)?;
            let (sha256, bytes) = blobs.store_file(&path)?;
            let filename = path
                .file_name()
                .map(|f| f.to_string_lossy().to_string());
            let mut app = App::new(cli).await?;
            let msg_id = match media.as_str() {
                "photo" => app.send_photo(chat_id, &path, &caption).await?,
                "video" => app.send_video(chat_id, &path, &caption).await?,
                "voice" => app.send_voice(chat_id, &path, &caption).await?,
                "document" => app.send_file(chat_id, &path, &caption).await?,
                other => {
                    return Ok(Outcome::fail(
                        "bad_command",
                        format!("unknown media kind {:?} (photo|video|document|voice)", other),
                    ))
                }
            };
            let mut outcome =
                Outcome::ok(json!({"chat_id": chat_id, "msg_id": msg_id.to_string()}));
            outcome.blob = Some(json!({
                "state": "materialized",
                "kind": media,
                "sha256": sha256,
                "bytes": bytes,
                "mime": null,
                "filename": filename,
                "url": null,
            }));
            Ok(outcome)
        }
        "react" => {
            let target = target_id("target")?;
            let emoji = str_field("emoji").context("react requires \"emoji\"")?;
            let remove = cmd.get("remove").and_then(Value::as_bool).unwrap_or(false);
            let app = App::new(cli).await?;
            app.send_reaction(chat_id, target, &emoji, remove).await?;
            Ok(Outcome::ok(json!({"chat_id": chat_id, "msg_id": target.to_string()})))
        }
        "edit" => {
            let target = target_id("target")?;
            let text = str_field("text").context("edit requires \"text\"")?;
            let app = App::new(cli).await?;
            app.edit_message(chat_id, target, &text).await?;
            Ok(Outcome::ok(json!({"chat_id": chat_id, "msg_id": target.to_string()})))
        }
        "delete" => {
            let targets: Vec<i64> = cmd
                .get("targets")
                .and_then(Value::as_array)
                .context("delete requires \"targets\" (array of native ids)")?
                .iter()
                .map(|t| {
                    t.as_str()
                        .context("targets must be strings")?
                        .parse::<i64>()
                        .context("native message id must be numeric for tg")
                })
                .collect::<Result<_>>()?;
            let app = App::new(cli).await?;
            let deleted = app.delete_messages(chat_id, &targets).await?;
            Ok(Outcome::ok(json!({
                "chat_id": chat_id,
                "msg_ids": targets.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
                "deleted": deleted,
            })))
        }
        "read" => {
            let app = App::new(cli).await?;
            app.mark_read(chat_id, topic).await?;
            Ok(Outcome::ok(json!({"chat_id": chat_id})))
        }
        "typing" => {
            let app = App::new(cli).await?;
            app.set_typing(chat_id, topic).await?;
            Ok(Outcome::ok(json!({"chat_id": chat_id})))
        }
        _ => unreachable!("verb support checked by caller"),
    }
}

/// Build the `result` outcome for a split send (de-risk #3, item 2a): `ok:true`
/// rides on the network receipt; a persistence failure is surfaced as
/// `native.store_error` WITHOUT flipping `ok`, so the recorded idempotency
/// result later suppresses a double-send instead of inviting a retry.
fn send_text_split_outcome(chat_id: i64, split: SendSplit) -> Outcome {
    let mut native = json!({"chat_id": chat_id, "msg_id": split.msg_id.to_string()});
    if let Err(e) = &split.persist {
        native["store_error"] = json!(format!("{e:#}"));
    }
    Outcome::ok(native)
}

/// Cross-process advisory lock scoped to one idempotency key (de-risk #3, item
/// 2b). Held across the find→execute→append critical section so two processes
/// with the same key cannot both fire the network send. Released on drop when
/// the underlying file descriptor closes.
struct KeyLock {
    _file: std::fs::File,
}

impl KeyLock {
    fn acquire(store_dir: &str, key: &str) -> Result<Self> {
        let dir = Path::new(store_dir).join("locks");
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("Failed to create lock dir {}", dir.display()))?;
        // Hash the arbitrary key into a bounded, path-safe filename.
        let name = hex(&Sha256::digest(key.as_bytes()));
        let path = dir.join(format!("{name}.lock"));
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("Failed to open lock file {}", path.display()))?;
        file.lock_exclusive()
            .context("Failed to acquire idempotency-key lock")?;
        Ok(Self { _file: file })
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// De-risk #3, item 2a: a persistence failure must not flip `ok` — it is
    /// reported alongside a still-successful network receipt.
    #[test]
    fn split_outcome_reports_persist_failure_without_unsetting_ok() {
        let good = send_text_split_outcome(42, SendSplit { msg_id: 7, persist: Ok(()) });
        assert!(good.ok);
        assert_eq!(good.native["msg_id"], "7");
        assert!(good.native.get("store_error").is_none());

        let degraded = send_text_split_outcome(
            42,
            SendSplit { msg_id: 7, persist: Err(anyhow::anyhow!("disk full")) },
        );
        assert!(degraded.ok, "network succeeded — ok stays true so retry won't double-send");
        assert_eq!(degraded.native["msg_id"], "7");
        assert!(degraded.native["store_error"].as_str().unwrap().contains("disk full"));
    }

    /// De-risk #3, item 2b: the per-key lock is mutually exclusive across
    /// independent openers (i.e. across processes) and releases on drop. Two
    /// separate `flock`s on the same key file cannot be held at once; a
    /// different key never contends.
    #[test]
    fn key_lock_is_mutually_exclusive_across_openers() {
        let dir = std::env::temp_dir().join(format!(
            "tgcli-keylock-test-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let store = dir.to_string_lossy().to_string();

        let held = KeyLock::acquire(&store, "key-A").unwrap();

        // A second opener of the SAME key must fail a non-blocking acquire —
        // this is exactly what a second process would hit.
        let path = Path::new(&store)
            .join("locks")
            .join(format!("{}.lock", hex(&Sha256::digest(b"key-A"))));
        let contender = OpenOptions::new().read(true).write(true).open(&path).unwrap();
        assert!(
            contender.try_lock_exclusive().is_err(),
            "same key must be mutually exclusive across openers"
        );

        // A DIFFERENT key never contends.
        let _other = KeyLock::acquire(&store, "key-B").unwrap();

        // Release the first lock; the contender can now take it.
        drop(held);
        assert!(
            contender.try_lock_exclusive().is_ok(),
            "lock must be available once the holder drops"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
