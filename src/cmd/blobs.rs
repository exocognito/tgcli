//! Two-phase blob resolution (ADR 0001 §4).
//!
//! `tgcli blobs resolve` walks the event log for `referenced` blob refs that
//! have no `blob-materialized` event yet, fetches each via the existing media
//! download path, hashes into the local CAS, appends the sidecar index entry,
//! and appends a `blob-materialized` event linking back to the source event.

use crate::app::App;
use crate::blobs::BlobStore;
use crate::eventlog::{self, EventLog};
use crate::Cli;
use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use std::collections::HashSet;

#[derive(Args, Debug, Clone)]
pub struct BlobsArgs {
    #[command(subcommand)]
    pub cmd: BlobsCommand,
}

#[derive(Subcommand, Debug, Clone)]
pub enum BlobsCommand {
    /// Materialize referenced blobs from the event log
    Resolve {
        /// Maximum number of blobs to resolve in this run
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
}

pub async fn run(cli: &Cli, args: &BlobsArgs) -> Result<()> {
    match &args.cmd {
        BlobsCommand::Resolve { limit } => resolve(cli, *limit).await,
    }
}

async fn resolve(cli: &Cli, limit: usize) -> Result<()> {
    let store_dir = cli.store_dir();
    let log = EventLog::open(&store_dir)?;
    let events = log.read_all()?;

    let materialized: HashSet<String> = events
        .iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("blob-materialized"))
        .filter_map(|e| e.get("source_event").and_then(Value::as_str))
        .map(str::to_string)
        .collect();

    let pending: Vec<&Value> = events
        .iter()
        .filter(|e| {
            e.get("blob")
                .and_then(|b| b.get("state"))
                .and_then(Value::as_str)
                == Some("referenced")
                && e.get("event_id")
                    .and_then(Value::as_str)
                    .map(|id| !materialized.contains(id))
                    .unwrap_or(false)
        })
        .take(limit)
        .collect();

    if pending.is_empty() {
        eprintln!("No referenced blobs to resolve.");
        return Ok(());
    }

    let blobs = BlobStore::open(&store_dir)?;
    let app = App::new(cli).await?;
    let tmp_dir = std::path::Path::new(&store_dir).join("blobs").join("tmp");
    std::fs::create_dir_all(&tmp_dir)?;

    let mut resolved = 0usize;
    for event in pending {
        let event_id = event["event_id"].as_str().unwrap_or_default().to_string();
        let blob = &event["blob"];
        let chat_id = blob["native"]["chat_id"]
            .as_i64()
            .context("blob ref is missing native.chat_id")?;
        let msg_id: i64 = blob["native"]["msg_id"]
            .as_str()
            .context("blob ref is missing native.msg_id")?
            .parse()
            .context("native msg_id must be numeric for tg")?;

        let tmp_path = tmp_dir.join(format!("{}-{}-{}", std::process::id(), chat_id, msg_id));
        let download = match app
            .download_media(chat_id, msg_id, Some(&tmp_path.to_string_lossy()))
            .await
        {
            Ok(d) => d,
            Err(e) => {
                eprintln!("Failed to resolve {} ({}:{}): {:#}", event_id, chat_id, msg_id, e);
                continue;
            }
        };

        let (sha256, bytes) = blobs.store_file(std::path::Path::new(&download.path))?;
        let _ = std::fs::remove_file(&download.path);

        let filename = blob
            .get("filename")
            .cloned()
            .filter(|f| !f.is_null())
            .unwrap_or(Value::Null);
        let mime = blob.get("mime").and_then(Value::as_str).map(str::to_string);

        blobs.append_index(
            &sha256,
            bytes,
            mime.as_deref(),
            json!({
                "channel": "tg",
                "native_media_id": format!("{}/{}", chat_id, msg_id),
                "filename": filename.clone(),
                "event_id": event_id.clone(),
            }),
        )?;

        let mut fields = eventlog::ev(
            event["dir"].as_str().unwrap_or("in"),
            "blob-materialized",
            event.get("chat").and_then(Value::as_str).map(str::to_string),
            None,
            json!({"chat_id": chat_id, "msg_id": msg_id.to_string()}),
        );
        fields.insert(
            "blob".into(),
            json!({
                "state": "materialized",
                "kind": blob.get("kind").cloned().unwrap_or(Value::Null),
                "sha256": sha256,
                "bytes": bytes,
                "mime": mime,
                "filename": filename,
                "url": null,
            }),
        );
        fields.insert("source_event".into(), json!(event_id));
        let appended = log.append(fields)?;
        println!("{}", serde_json::to_string(&appended)?);
        resolved += 1;
    }

    eprintln!("Resolved {} blob(s).", resolved);
    Ok(())
}
