//! Daemon mode for persistent real-time message sync.
//!
//! This command starts a persistent Telegram client that:
//! 1. Immediately subscribes to real-time updates
//! 2. Saves incoming messages to the local database as they arrive
//! 3. Optionally runs background incremental sync to catch up on missed messages

use crate::app::App;
use crate::eventlog::{self, EventLog};
use crate::shutdown;
use crate::store::UpsertMessageParams;
use crate::Cli;
use anyhow::{Context, Result};
use clap::Args;
use grammers_client::types::Peer;
use grammers_client::{Update, UpdatesConfiguration};
use grammers_tl_types as tl;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

#[derive(Args, Debug, Clone)]
pub struct DaemonArgs {
    /// Don't run background sync (only listen for new updates)
    #[arg(long, default_value_t = true)] // Default to true to avoid lock conflicts on startup
    pub no_backfill: bool,

    /// Download media files for incoming messages
    #[arg(long, default_value_t = false)]
    pub download_media: bool,

    /// Chat IDs to ignore (skip during sync and updates)
    #[arg(long = "ignore", value_name = "CHAT_ID")]
    pub ignore_chat_ids: Vec<i64>,

    /// Skip all channel updates
    #[arg(long, default_value_t = false)]
    pub ignore_channels: bool,

    /// Suppress progress output
    #[arg(long, default_value_t = false)]
    pub quiet: bool,

    /// Output updates as JSONL stream to stdout
    #[arg(long, default_value_t = false)]
    pub stream: bool,

    /// Seed the realtime update stream from saved session state so new
    /// messages are actively fetched via updates.getDifference. This is
    /// independent of --no-backfill (which controls the heavy background
    /// sync task). Without it, grammers starts from a pristine, empty
    /// message box and only waits for pushed updates, which for a freshly
    /// authorized user session may never arrive.
    #[arg(long, default_value_t = true)]
    pub catch_up: bool,

    /// Interval (seconds) for a lightweight incremental poll that catches
    /// messages the realtime update stream can miss. This notably covers
    /// supergroup/channel messages: grammers' update stream starts with an
    /// empty peer-auth cache and cannot call getChannelDifference (missing
    /// access hash), so channel pushes are dropped. The poll reuses the
    /// daemon's existing connection (no second login) and emits any new
    /// messages on the same JSONL stream. Set to 0 to disable.
    #[arg(long, default_value_t = 15)]
    pub poll_interval: u64,
}

/// Extract chat_id from a Peer
fn extract_chat_id_from_peer(peer: &Peer) -> i64 {
    peer.id().bare_id()
}

/// Extract sender_id from a Message update
fn extract_sender_id(msg: &grammers_client::types::update::Message) -> i64 {
    msg.sender().map(|s| s.id().bare_id()).unwrap_or(0)
}

/// Extract topic_id from a raw update if present
fn extract_topic_id_from_raw(raw: &tl::enums::Update) -> Option<i32> {
    match raw {
        tl::enums::Update::NewChannelMessage(m) => extract_topic_from_message(&m.message),
        tl::enums::Update::EditChannelMessage(m) => extract_topic_from_message(&m.message),
        _ => None,
    }
}

fn extract_topic_from_message(msg: &tl::enums::Message) -> Option<i32> {
    if let tl::enums::Message::Message(m) = msg {
        if let Some(tl::enums::MessageReplyHeader::Header(header)) = &m.reply_to {
            if header.forum_topic {
                return header.reply_to_top_id.or(header.reply_to_msg_id);
            }
        }
    }
    None
}

/// Raw `from_id` (sender peer) from a message-bearing update. Pushed updates arrive with an empty
/// peer map, so `msg.sender()` is None; `from_id` still carries the sender, which owner-gating needs.
fn extract_from_id_from_raw(raw: &tl::enums::Update) -> Option<&tl::enums::Peer> {
    let msg = match raw {
        tl::enums::Update::NewMessage(m) => &m.message,
        tl::enums::Update::NewChannelMessage(m) => &m.message,
        tl::enums::Update::EditMessage(m) => &m.message,
        tl::enums::Update::EditChannelMessage(m) => &m.message,
        _ => return None,
    };
    match msg {
        tl::enums::Message::Message(m) => m.from_id.as_ref(),
        _ => None,
    }
}

/// Determine chat kind from a bare PeerId (used when the message peer-map is
/// empty, e.g. for pushed realtime updates). Note: Telegram supergroups are
/// channels under the hood, so a `Channel` PeerId is reported as "channel"
/// here; the richer `chat_kind_from_peer` distinguishes megagroups when a full
/// peer is available.
fn chat_kind_from_peer_id(pid: grammers_session::defs::PeerId) -> &'static str {
    use grammers_session::defs::PeerKind;
    match pid.kind() {
        PeerKind::User | PeerKind::UserSelf => "user",
        PeerKind::Chat => "group",
        PeerKind::Channel => "channel",
    }
}

/// Determine chat kind from peer
fn chat_kind_from_peer(peer: &Peer) -> &'static str {
    match peer {
        Peer::User(_) => "user",
        Peer::Group(_) => "group",
        Peer::Channel(c) => {
            // Channel.raw.megagroup indicates if this is actually a megagroup (supergroup)
            if c.raw.megagroup {
                "group"
            } else {
                "channel"
            }
        }
    }
}

/// Get chat name from Peer
fn chat_name_from_peer(peer: &Peer) -> String {
    match peer {
        Peer::User(u) => u
            .first_name()
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("User {}", u.bare_id())),
        Peer::Group(g) => g
            .title()
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("Group {}", g.id().bare_id())),
        Peer::Channel(c) => c.title().to_string(),
    }
}

/// Get username from Peer if available
fn username_from_peer(peer: &Peer) -> Option<String> {
    match peer {
        Peer::User(u) => u.username().map(|s| s.to_string()),
        Peer::Channel(c) => c.username().map(|s| s.to_string()),
        Peer::Group(_) => None,
    }
}

/// Check if Peer is a forum
fn is_forum_peer(peer: &Peer) -> bool {
    matches!(peer, Peer::Channel(c) if c.raw.forum)
}

/// Get access_hash from Peer
fn access_hash_from_peer(peer: &Peer) -> Option<i64> {
    match peer {
        Peer::User(u) => {
            // User.raw is tl::enums::User, need to match to get inner tl::types::User
            match &u.raw {
                tl::enums::User::User(user) => user.access_hash,
                tl::enums::User::Empty(_) => None,
            }
        }
        Peer::Channel(c) => c.raw.access_hash,
        Peer::Group(_) => None, // Basic groups don't have access_hash
    }
}

/// Append an envelope to the event log; mirror it on stdout when streaming.
fn emit(log: &EventLog, stream: bool, fields: serde_json::Map<String, Value>) {
    match log.append(fields) {
        Ok(event) => {
            if stream {
                use std::io::Write;
                println!("{}", serde_json::to_string(&event).unwrap_or_default());
                let _ = std::io::stdout().flush();
            }
        }
        Err(e) => log::error!("Failed to append event: {:#}", e),
    }
}

fn reaction_emoji(r: &tl::enums::Reaction) -> Option<String> {
    match r {
        tl::enums::Reaction::Emoji(e) => Some(e.emoticon.clone()),
        tl::enums::Reaction::CustomEmoji(c) => Some(format!("custom:{}", c.document_id)),
        _ => None,
    }
}

pub async fn run(cli: &Cli, args: &DaemonArgs) -> Result<()> {
    let mut app = App::new(cli).await?;

    // Unified channel event log (ADR 0001). The daemon appends every observed
    // event; --stream mirrors appended lines to stdout.
    let event_log = Arc::new(EventLog::open(&cli.store_dir())?);

    // Take ownership of the updates receiver
    let updates_rx = app
        .updates_rx
        .take()
        .context("Updates receiver not available")?;

    let ignore_set: HashSet<i64> = args.ignore_chat_ids.iter().copied().collect();
    let ignore_channels = args.ignore_channels;

    // Get global shutdown controller
    let shutdown_ctrl = shutdown::global();

    // Counters for statistics
    let messages_received = Arc::new(AtomicU64::new(0));
    let messages_stored = Arc::new(AtomicU64::new(0));
    let backfill_running = Arc::new(AtomicBool::new(false));

    if !args.quiet {
        eprintln!("Daemon starting...");
        eprintln!("  Listening for real-time updates");
        if !args.no_backfill {
            eprintln!("  Background sync will start after connection established");
        }
    }

    // Start the update stream - this subscribes to updates immediately.
    // catch_up seeds the message box from saved session state so new messages
    // are actively fetched via updates.getDifference. It is decoupled from
    // --no-backfill (the heavy background sync task) on purpose: realtime
    // delivery must not depend on running a second, lock-conflicting sync.
    let mut update_stream = app.tg.client.stream_updates(
        updates_rx,
        UpdatesConfiguration {
            catch_up: args.catch_up,
            ..Default::default()
        },
    );

    // Spawn background sync task if backfill is enabled
    let backfill_handle = if !args.no_backfill {
        let cli_clone = cli.clone();
        let ignore_ids = args.ignore_chat_ids.clone();
        let ignore_chans = args.ignore_channels;
        let backfill_running_clone = Arc::clone(&backfill_running);
        let shutdown_ctrl_clone = shutdown_ctrl.clone();
        let quiet = args.quiet;

        Some(tokio::spawn(async move {
            // Small delay to ensure update listener is fully established
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
                _ = shutdown_ctrl_clone.cancelled() => {
                    return Ok::<_, anyhow::Error>(());
                }
            }

            if shutdown_ctrl_clone.is_triggered() {
                return Ok::<_, anyhow::Error>(());
            }

            backfill_running_clone.store(true, Ordering::Relaxed);
            if !quiet {
                eprintln!("Background sync starting...");
            }

            // Create a separate App instance for backfill
            let mut backfill_app = App::new(&cli_clone).await?;

            let opts = crate::app::sync::SyncOptions {
                output: crate::app::sync::OutputMode::None,
                mark_read: false,
                download_media: false,
                ignore_chat_ids: ignore_ids,
                ignore_channels: ignore_chans,
                show_progress: !quiet,
                incremental: true,
                messages_per_chat: 50,
                concurrency: 4,
                chat_filter: None,
                prune_after: None,
                skip_archived: false,
                archived_only: false,
                // Backfill is a historical import into sqlite, not live
                // observation — it does not write the event log.
                event_log: None,
            };

            let result = backfill_app.sync(opts).await;
            backfill_running_clone.store(false, Ordering::Relaxed);

            match result {
                Ok(res) => {
                    if !quiet {
                        eprintln!(
                            "Background sync complete: {} chats, {} messages",
                            res.chats_stored, res.messages_stored
                        );
                    }
                }
                Err(e) => {
                    // Don't log error if we're shutting down
                    if !shutdown_ctrl_clone.is_triggered() {
                        log::error!("Background sync failed: {}", e);
                        if !quiet {
                            eprintln!("Background sync failed: {}", e);
                        }
                    }
                }
            }

            Ok(())
        }))
    } else {
        None
    };

    if !args.quiet {
        eprintln!("Daemon ready. Press Ctrl+C to stop.");
    }

    // Lightweight incremental poll to backstop the realtime update stream.
    // Reuses this same connection/session (no second login). Primarily covers
    // supergroup/channel messages that the update stream drops due to an empty
    // peer-auth cache (see --poll-interval docs). A far-future first tick when
    // disabled keeps the select arm valid without ever firing.
    let mut poll_interval = if args.poll_interval > 0 {
        tokio::time::interval(std::time::Duration::from_secs(args.poll_interval))
    } else {
        tokio::time::interval(std::time::Duration::from_secs(365 * 24 * 3600))
    };
    // The first tick fires immediately; consume it so we don't poll before the
    // stream has settled.
    poll_interval.tick().await;

    // Main update loop
    loop {
        tokio::select! {
            _ = shutdown_ctrl.cancelled() => {
                if !args.quiet {
                    eprintln!("\nShutting down gracefully...");
                }
                break;
            }
            _ = poll_interval.tick(), if args.poll_interval > 0 => {
                // Incremental, quiet poll. Emits new messages as JSONL when
                // streaming is enabled; incremental checkpoints prevent
                // re-emitting messages the realtime stream already delivered.
                let opts = crate::app::sync::SyncOptions {
                    output: if args.stream {
                        crate::app::sync::OutputMode::Stream
                    } else {
                        crate::app::sync::OutputMode::None
                    },
                    mark_read: false,
                    download_media: args.download_media,
                    ignore_chat_ids: args.ignore_chat_ids.clone(),
                    ignore_channels: args.ignore_channels,
                    show_progress: false,
                    incremental: true,
                    messages_per_chat: 50,
                    concurrency: 4,
                    chat_filter: None,
                    prune_after: None,
                    skip_archived: false,
                    archived_only: false,
                    event_log: Some(event_log.clone()),
                };
                if let Err(e) = app.sync_msgs(opts).await {
                    log::warn!("daemon poll sync failed: {}", e);
                }
            }
            update_result = update_stream.next() => {
                match update_result {
                    Ok(update) => {
                        messages_received.fetch_add(1, Ordering::Relaxed);

                        match update {
                            Update::NewMessage(msg) => {
                                // Resolve the peer (chat). For pushed realtime updates the
                                // per-message peer map is often empty, so `msg.peer()` fails.
                                // Fall back to `msg.peer_id()` (read straight from the raw
                                // message) so we still stream the message instead of silently
                                // dropping it; chat metadata is then best-effort.
                                let peer_opt: Option<Peer> = msg.peer().ok().cloned();
                                let (chat_id, chat_kind) = match &peer_opt {
                                    Some(p) => (extract_chat_id_from_peer(p), chat_kind_from_peer(p)),
                                    None => {
                                        let pid = msg.peer_id();
                                        (pid.bare_id(), chat_kind_from_peer_id(pid))
                                    }
                                };

                                // Check ignore filters
                                if ignore_set.contains(&chat_id) {
                                    continue;
                                }
                                if ignore_channels && chat_kind == "channel" {
                                    continue;
                                }

                                let sender_id = extract_sender_id(&msg);
                                let from_me = msg.outgoing();
                                let text = msg.text().to_string();
                                let ts = msg.date();
                                let reply_to_id = msg.reply_to_message_id().map(|id| id as i64);
                                let topic_id = extract_topic_id_from_raw(&msg.raw);
                                let media_type = msg.media().map(|_| "media".to_string());

                                // Normalized envelope (ADR 0001): append to the
                                // event log, mirror on stdout when streaming.
                                let chat_addr = match &peer_opt {
                                    Some(p) => eventlog::tg_address(p.id()),
                                    None => eventlog::tg_address(msg.peer_id()),
                                };
                                // Pushed updates often arrive with an empty peer map, so
                                // msg.sender() is None. Fall back to the raw message's from_id so
                                // group messages still carry a resolvable sender (owner-gating).
                                let sender_addr = msg
                                    .sender()
                                    .and_then(|s| eventlog::tg_address(s.id()))
                                    .or_else(|| {
                                        extract_from_id_from_raw(&msg.raw)
                                            .map(eventlog::tg_address_from_raw_peer)
                                    });
                                let mut fields = eventlog::ev(
                                    if from_me { "out" } else { "in" },
                                    "message",
                                    chat_addr,
                                    sender_addr,
                                    json!({"chat_id": chat_id, "msg_id": msg.id().to_string()}),
                                );
                                fields.insert("text".into(), json!(text));
                                fields.insert(
                                    "reply_to".into(),
                                    reply_to_id
                                        .map(|id| Value::from(id.to_string()))
                                        .unwrap_or(Value::Null),
                                );
                                fields.insert("topic".into(), json!(topic_id));
                                fields.insert(
                                    "blob".into(),
                                    msg.media()
                                        .map(|m| {
                                            eventlog::blob_ref_for_media(&m, chat_id, msg.id())
                                        })
                                        .unwrap_or(Value::Null),
                                );
                                emit(&event_log, args.stream, fields);

                                // Store message directly - get fresh store for each operation
                                if let Err(e) = app.get_store().await?.upsert_message(UpsertMessageParams {
                                    id: msg.id() as i64,
                                    chat_id,
                                    sender_id,
                                    ts,
                                    edit_ts: None,
                                    from_me,
                                    text,
                                    media_type,
                                    media_path: None, // TODO: download media if enabled
                                    reply_to_id,
                                    topic_id,
                                }).await {
                                    log::error!("Failed to store message: {}", e);
                                } else {
                                    messages_stored.fetch_add(1, Ordering::Relaxed);
                                }

                                // Update chat metadata (best-effort; only when we have a
                                // full peer from the message peer-map).
                                if let Some(peer) = &peer_opt {
                                    let chat_name = chat_name_from_peer(peer);
                                    let username = username_from_peer(peer);
                                    let is_forum = is_forum_peer(peer);
                                    let access_hash = access_hash_from_peer(peer);

                                    // Check existing chat's archived status, default to false for new chats
                                    let archived = app
                                        .get_store()
                                        .await?
                                        .get_chat(chat_id)
                                        .await
                                        .ok()
                                        .flatten()
                                        .map(|c| c.archived)
                                        .unwrap_or(false);

                                    if let Err(e) = app.get_store().await?.upsert_chat(
                                        chat_id,
                                        chat_kind,
                                        &chat_name,
                                        username.as_deref(),
                                        Some(ts),
                                        is_forum,
                                        access_hash,
                                        archived,
                                    ).await {
                                        log::error!("Failed to update chat metadata: {}", e);
                                    }
                                }

                                // Update last sync message ID
                                if let Err(e) = app.get_store().await?.update_last_sync_message_id(chat_id, msg.id() as i64).await {
                                    log::error!("Failed to update last_sync_message_id: {}", e);
                                }
                            }
                            Update::MessageEdited(msg) => {
                                // Get the peer (chat) from the message
                                let peer = match msg.peer() {
                                    Ok(p) => p,
                                    Err(_) => {
                                        log::warn!("Could not resolve peer for edited message {}", msg.id());
                                        continue;
                                    }
                                };

                                let chat_id = extract_chat_id_from_peer(peer);

                                // Check ignore filters
                                if ignore_set.contains(&chat_id) {
                                    continue;
                                }

                                let text = msg.text().to_string();

                                let mut fields = eventlog::ev(
                                    if msg.outgoing() { "out" } else { "in" },
                                    "edit",
                                    eventlog::tg_address(peer.id()),
                                    msg.sender().and_then(|s| eventlog::tg_address(s.id())),
                                    json!({"chat_id": chat_id, "msg_id": msg.id().to_string()}),
                                );
                                fields.insert("text".into(), json!(text));
                                emit(&event_log, args.stream, fields);

                                // Update message text - get fresh store for each operation
                                if let Err(e) = app.get_store().await?.update_message_text(chat_id, msg.id() as i64, &text).await {
                                    log::error!("Failed to update edited message: {}", e);
                                }
                            }
                            Update::MessageDeleted(deletion) => {
                                // Extract deleted message IDs from raw update
                                let (chat_id, msg_ids) = match &deletion.raw {
                                    tl::enums::Update::DeleteMessages(d) => {
                                        (None, d.messages.clone())
                                    }
                                    tl::enums::Update::DeleteChannelMessages(d) => {
                                        (Some(d.channel_id), d.messages.clone())
                                    }
                                    _ => continue,
                                };

                                // Non-channel deletes carry no chat id at all —
                                // the envelope's chat is null there (ADR 0001 §2).
                                let fields = eventlog::ev(
                                    "in",
                                    "delete",
                                    chat_id.map(|id| format!("tg:channel:{}", id)),
                                    None,
                                    json!({
                                        "msg_ids": msg_ids
                                            .iter()
                                            .map(|id| id.to_string())
                                            .collect::<Vec<_>>()
                                    }),
                                );
                                emit(&event_log, args.stream, fields);

                                // Note: We don't delete from local DB by default
                                // Messages remain for history. Add --delete-on-remote-delete flag if needed.
                            }
                            Update::Raw(raw) => match &raw.raw {
                                // Reaction snapshot on a message. Telegram sends
                                // the full current reaction state, not a delta —
                                // an empty snapshot means reactions were removed.
                                tl::enums::Update::MessageReactions(u) => {
                                    let chat = eventlog::tg_address_from_raw_peer(&u.peer);
                                    let tl::enums::MessageReactions::Reactions(r) = &u.reactions;
                                    let counts: Vec<Value> = r
                                        .results
                                        .iter()
                                        .map(|tl::enums::ReactionCount::Count(c)| {
                                            json!({
                                                "emoji": reaction_emoji(&c.reaction),
                                                "count": c.count,
                                            })
                                        })
                                        .collect();
                                    let recent = r
                                        .recent_reactions
                                        .as_ref()
                                        .and_then(|v| v.first())
                                        .map(|tl::enums::MessagePeerReaction::Reaction(pr)| pr);
                                    let emoji = recent
                                        .and_then(|pr| reaction_emoji(&pr.reaction))
                                        .or_else(|| {
                                            r.results.first().and_then(
                                                |tl::enums::ReactionCount::Count(c)| {
                                                    reaction_emoji(&c.reaction)
                                                },
                                            )
                                        });
                                    let sender = recent
                                        .map(|pr| eventlog::tg_address_from_raw_peer(&pr.peer_id));
                                    let mut fields = eventlog::ev(
                                        "in",
                                        "reaction",
                                        Some(chat),
                                        sender,
                                        json!({
                                            "msg_id": u.msg_id.to_string(),
                                            "reactions": counts,
                                        }),
                                    );
                                    fields.insert(
                                        "emoji".into(),
                                        emoji.map(Value::from).unwrap_or(Value::Null),
                                    );
                                    emit(&event_log, args.stream, fields);
                                }
                                // The peer read messages we sent (DMs / basic groups).
                                tl::enums::Update::ReadHistoryOutbox(u) => {
                                    let chat = eventlog::tg_address_from_raw_peer(&u.peer);
                                    let sender = if chat.starts_with("tg:user:") {
                                        Some(chat.clone())
                                    } else {
                                        None
                                    };
                                    let mut fields = eventlog::ev(
                                        "in",
                                        "read-receipt",
                                        Some(chat),
                                        sender,
                                        json!({"max_id": u.max_id.to_string()}),
                                    );
                                    fields.insert("through".into(), json!(u.max_id.to_string()));
                                    emit(&event_log, args.stream, fields);
                                }
                                // Our messages were read in a channel/supergroup.
                                tl::enums::Update::ReadChannelOutbox(u) => {
                                    let mut fields = eventlog::ev(
                                        "in",
                                        "read-receipt",
                                        Some(format!("tg:channel:{}", u.channel_id)),
                                        None,
                                        json!({"max_id": u.max_id.to_string()}),
                                    );
                                    fields.insert("through".into(), json!(u.max_id.to_string()));
                                    emit(&event_log, args.stream, fields);
                                }
                                tl::enums::Update::UserTyping(u) => {
                                    let addr = format!("tg:user:{}", u.user_id);
                                    let mut fields = eventlog::ev(
                                        "in",
                                        "typing",
                                        Some(addr.clone()),
                                        Some(addr),
                                        json!({"action": format!("{:?}", u.action)}),
                                    );
                                    fields.insert("topic".into(), json!(u.top_msg_id));
                                    emit(&event_log, args.stream, fields);
                                }
                                tl::enums::Update::ChatUserTyping(u) => {
                                    let fields = eventlog::ev(
                                        "in",
                                        "typing",
                                        Some(format!("tg:chat:{}", u.chat_id)),
                                        Some(eventlog::tg_address_from_raw_peer(&u.from_id)),
                                        json!({"action": format!("{:?}", u.action)}),
                                    );
                                    emit(&event_log, args.stream, fields);
                                }
                                tl::enums::Update::ChannelUserTyping(u) => {
                                    let mut fields = eventlog::ev(
                                        "in",
                                        "typing",
                                        Some(format!("tg:channel:{}", u.channel_id)),
                                        Some(eventlog::tg_address_from_raw_peer(&u.from_id)),
                                        json!({"action": format!("{:?}", u.action)}),
                                    );
                                    fields.insert("topic".into(), json!(u.top_msg_id));
                                    emit(&event_log, args.stream, fields);
                                }
                                // Own read state from other devices
                                // (ReadHistoryInbox/ReadChannelInbox) is skipped:
                                // it is not a counterparty receipt.
                                other => {
                                    log::debug!("Unhandled raw update: {:?}", other);
                                }
                            },
                            _ => {
                                // CallbackQuery, InlineQuery, etc. - not relevant for message sync
                            }
                        }
                    }
                    Err(e) => {
                        log::error!("Update stream error: {}", e);
                        if !args.quiet {
                            eprintln!("Update stream error: {}", e);
                        }
                        // For transient errors, continue. For fatal errors, break.
                        if e.to_string().contains("Dropped") {
                            break;
                        }
                    }
                }
            }
        }
    }

    // Wait for backfill to finish if running (with timeout)
    if let Some(handle) = backfill_handle {
        if backfill_running.load(Ordering::Relaxed) && !args.quiet {
            eprintln!("Waiting for background sync to complete...");
        }
        // Give backfill a chance to finish, but don't wait forever
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), handle).await;
    }

    // Sync update state to session before exit
    if !args.quiet {
        eprintln!("Syncing session state...");
    }
    update_stream.sync_update_state();

    if !args.quiet {
        eprintln!(
            "Daemon stopped. Updates received: {}, stored: {}",
            messages_received.load(Ordering::Relaxed),
            messages_stored.load(Ordering::Relaxed)
        );
    }

    Ok(())
}
