# Realtime updates vs. polling — problem statement & repro

This documents *why* `tgcli daemon --stream` needs a polling backstop today,
exactly when the pure-realtime path works vs. fails, and where the real fix
has to live. It is intended to hand to an engineer/agent to explore the
solution space for removing the poll.

## TL;DR

| Message source                     | Realtime `--stream` (catch_up on) | 15s poll |
|------------------------------------|-----------------------------------|----------|
| DM (user↔user), text               | ✅ works                          | ✅ (backstop) |
| DM media / edits / deletes         | ✅ works (via getDifference)      | ✅ |
| **Supergroup / channel messages**  | **❌ dropped**                    | ✅ |

The realtime path works for the "common" update box (DMs and account-level
updates). It fails for **channel/supergroup** messages because of how the
grammers update stream is initialized. The poll (`--poll-interval`, default
15s) exists purely to cover that gap.

## Background: how grammers surfaces new messages

`tgcli` uses grammers 0.8 (`grammers-client`, `grammers-session`,
`grammers-mtsender`). The daemon:

1. Opens a `SenderPool`, spawns its `runner`, and takes the `updates`
   receiver (`src/tg/mod.rs::connect_with_updates`).
2. Calls `client.stream_updates(updates_rx, UpdatesConfiguration { catch_up })`.
3. Loops on `update_stream.next()` and serializes each `Update::NewMessage`
   to JSONL (`src/cmd/daemon.rs`).

Internally grammers keeps a `MessageBoxes` state machine with separate
"boxes": `Common` (pts/qts for users + basic groups) and one per `Channel`.
New messages are delivered either by:
- **pushed** updates arriving on the socket, or
- **pulled** `updates.getDifference` (Common) / `updates.getChannelDifference`
  (per channel), triggered when the box detects a gap or a deadline.

## Failure 1 (fixed): stream never armed

`--no-backfill` defaulted true and was the ONLY gate for `catch_up`. With
`catch_up=false`, `stream_updates` builds an **empty** `MessageBoxes`
(`MessageBoxes::new()`), so no getDifference is ever issued and pushed
updates for a fresh session never materialize. Nothing streams at all.

Fixed by decoupling: new `--catch-up` flag (default true) seeds the box from
saved session state (`MessageBoxes::load(session.updates_state())`),
independent of the background-sync task that `--no-backfill` controls.

## Failure 2 (fixed): pushed messages dropped on empty peer map

Handler did `let peer = msg.peer()?; ... continue on Err`. For pushed
updates the message's peer map is often empty, so this dropped the message.
Fixed with a `msg.peer_id()` fallback.

## Failure 3 (OPEN — needs a real fix): channel messages dropped

Even with catch_up on and the peer_id fallback, **supergroup/channel
messages still never reach the stream**. Root cause, straight from the logs:

```
requesting GetChannelDifference {
    channel: InputChannel { channel_id: 4300963934, access_hash: 0 },
    ...
}
WARN grammers_client::client::updates] cannot getChannelDifference for
     PeerId(-1004300963934) as we're missing its hash
TRACE grammers_session::message_box] ending channel difference for
     4300963934 because Banned
```

Mechanism:
- A new channel message triggers `UpdateChannelTooLong` (see the account
  `getDifference` response: `other_updates: [... ChannelTooLong(...) ...]`).
- To resolve it, the stream must call `updates.getChannelDifference`, which
  requires the channel's `access_hash`.
- `UpdateStream` is constructed with an **empty** peer-auth cache:
  `grammers-client-0.8.1/src/client/updates.rs`:
    `peer_auths: PeerAuthCache::new(None)`
- `prepare_channel_difference()` looks up the hash in that cache, doesn't
  find it, logs "missing its hash", and calls
  `message_box.end_channel_difference(PrematureEndReason::Banned)` —
  effectively discarding the channel's updates.
- The access_hash IS known to us (it's in the session `peer_info` table and
  in `~/.tgcli-poc/tgcli.db` chats.access_hash), but the update stream has
  no public API to seed its `PeerAuthCache` from the session, so it can't
  use it.

So this is fundamentally an **upstream grammers limitation** (or a missing
integration point), not tgcli business logic. tgcli cannot fix it without
either changing how grammers is used/patched, or working around it.

### Current workaround (this PR)

`--poll-interval <secs>` (default 15): the daemon runs a lightweight
incremental `sync_msgs` on its EXISTING connection every N seconds and emits
new messages on the same JSONL stream. `messages.getHistory` per-chat does
NOT need the update-stream peer cache (it resolves peers from the session /
local DB), so it retrieves channel messages fine. Incremental checkpoints
dedupe against anything realtime already delivered.

## Reproduction

Prereqs: authenticated store at `~/.tgcli-poc`, `TELEGRAM_API_ID` exported.
Have a second Telegram account (your personal one) that shares a DM with the
agent account and can post in a test supergroup.

### A. Show DM realtime works
```bash
# poll OFF so we isolate the realtime path
tgcli --store ~/.tgcli-poc daemon --no-backfill --stream --poll-interval 0 \
  | tee /tmp/stream.jsonl
# From your personal account, send a DM to the agent.
# EXPECT: a {"type":"new_message", ...} line appears within a few seconds.
```

### B. Show supergroup realtime FAILS (the bug)
```bash
# Create a supergroup and add your personal account (mutual contact):
tgcli --store ~/.tgcli-poc chats create --name "rt-repro" --type group
#   -> note chat_id, e.g. 4300963934
tgcli --store ~/.tgcli-poc chats add --chat <chat_id> --user <your_user_id>

# Run with poll OFF and grammers debug logging:
RUST_LOG=grammers_client=debug,grammers_session=debug,warn \
  tgcli --store ~/.tgcli-poc daemon --no-backfill --stream --poll-interval 0 \
  2>/tmp/daemon.err | tee /tmp/stream.jsonl

# From your personal account, post a message in "rt-repro".
# OBSERVE in /tmp/daemon.err:
#   "cannot getChannelDifference for PeerId(...) as we're missing its hash"
#   "ending channel difference ... because Banned"
# RESULT: NO new_message line for the group appears in /tmp/stream.jsonl.
```

### C. Show the poll backstop fixes delivery
```bash
# Same as B but with the default 15s poll:
tgcli --store ~/.tgcli-poc daemon --no-backfill --stream --poll-interval 15 \
  | tee /tmp/stream.jsonl
# Post again in "rt-repro".
# EXPECT: within ~15s a {"type":"message", "chat_id":<group>, "from_me":false}
# line appears (emitted by the incremental poll).
```

## Solution space to explore (for the fresh agent)

The goal: make channel/supergroup messages arrive via the realtime stream so
the poll can be reduced/removed (or kept only as a slow safety net).

1. **Seed the peer-auth cache into the update stream.** grammers'
   `UpdateStream` hardcodes `PeerAuthCache::new(None)` and exposes no setter.
   Options:
   - Upstream PR to grammers: let `stream_updates` accept / preload a
     `PeerAuthCache` from `session.peer(...)`, or have
     `prepare_channel_difference` fall back to the session for the hash
     before giving up.
   - Vendor/patch grammers (a `[patch.crates-io]` git fork) that adds this.
     NOTE: this changes the audited/locked dependency tree — must go through
     the same security review as the original fork (see SECURITY.md TG-05,
     TG-09). Prefer an upstream fix + version bump if possible.
2. **Pre-warm via `iter_dialogs()` at daemon start** so the client learns
   channel access_hashes, and confirm whether that populates the stream's
   PeerAuthCache (it likely does NOT, since the cache is internal to the
   UpdateStream — worth verifying empirically).
3. **Handle `UpdateChannelTooLong` explicitly in tgcli** by issuing our own
   `getChannelDifference` with the session-known access_hash and feeding the
   results to the stream/store. This keeps deps locked but partially
   reimplements grammers' gap logic.
4. **Keep the poll but make it adaptive** (e.g. only poll channels, longer
   interval, backoff) if a clean realtime fix isn't feasible on 0.8.

Key source references:
- `grammers-client-0.8.1/src/client/updates.rs`
  (`stream_updates`, `prepare_channel_difference`, `PeerAuthCache::new(None)`)
- `grammers-session-0.8.0/src/message_box/mod.rs`
  (`MessageBoxes::new` vs `::load`, `get_channel_difference`,
  `end_channel_difference`)
- `tgcli` `src/cmd/daemon.rs` (stream loop + poll), `src/tg/mod.rs`
  (`connect_with_updates`), `src/app/sync.rs` (`resolve_peer_from_session`,
  `sync_msgs`).
