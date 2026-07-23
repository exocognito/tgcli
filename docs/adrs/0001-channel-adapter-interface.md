# ADR 0001: Channel-adapter interface (spike)

- **Status:** Spike — for review at the post-spike gate (§8)
- **Date:** 2026-07-22
- **Decider:** Sam
- **Scope:** Design covers three channels — WhatsApp (wacli), Telegram (tgcli), agent-mail (email). Only tgcli (Telegram user-account) is implemented in this spike; wa/email are analyzed against their known reality.
- **Visual companions:** [walkthrough](https://files.samcollins.blog/channel-interface-walkthrough.html) (section-by-section tour of this ADR) · [channel map](https://files.samcollins.blog/channel-map.html) (the whole machine: harness → log → adapters → wire → far end, plus the typed envelope). Stable URLs, overwritten in place on update; sources live in `docs/walkthroughs/`.

## Context

waxo (pi-waldorf) is hard-wired to wacli's unix-socket daemon contract (`whatsapp-core.ts`: events `chatJid/msgId/rowid/senderJid/fromMe/timestamp/text/displayText/mediaType/editTargetMsgId`; commands `send_text/send_edit/send_file/download_media/mark_read`). WhatsApp device-linking rate limits make Telegram attractive, and agent-mail is coming. We want one channel-agnostic interface so each channel CLI is an adapter and the consumer stops caring which channel it's on.

## 1. Addressing & identity

**Decision:** every address is channel-qualified: `<channel>:<native-address>`, where the native part is the channel's own identifier, verbatim, never normalized.

| channel | chat/sender address examples | notes |
|---|---|---|
| Telegram | `tg:user:5211979817`, `tg:chat:987654` (basic group), `tg:channel:112233` (channel *or* supergroup) | bare peer id; the kind prefix is required because Telegram bare ids are only unique within a peer namespace, and it must be the **namespace** (`user`/`chat`/`channel`, **verified**: grammers `PeerId::kind()`), not the cosmetic group/channel distinction — supergroups are channels under the hood and the megagroup flag isn't derivable from every update (bulk deletes, empty peer-map pushes), so a cosmetic kind would give one chat two addresses |
| WhatsApp | `wa:15551234567@s.whatsapp.net`, `wa:120363…@g.us`, `wa:…@lid` | JID verbatim; the same human appears under both `@s.whatsapp.net` and `@lid` forms (**verified**: `sameWhatsAppAccount`/`selectOwnerChatJids` in whatsapp-core.ts exist precisely because of this) — both forms are distinct addresses; equivalence lives in the contact map, not the address grammar |
| agent-mail | `mail:oscollins@gmail.com` | lowercased mailbox address |

Rules:

- An address identifies a **conversation scope** (a chat), not a sub-thread. Telegram forum topics and email threads are fields on events/commands (`topic`, `thread`), not part of the address. Rationale: threads come and go inside a stable relationship; putting them in the address would mint new conversation identities per thread.
- **Native message IDs are opaque strings, first-class, never normalized.** Their uniqueness scope differs by channel — Telegram msg ids are per-chat ints (**verified**), WhatsApp msgIds are per-chat strings, email Message-IDs are global (**assumed**, per RFC 5322 in practice). Therefore a full message reference is always the triple `(channel, chat, native_id)`.
- **Replies (`reply_to`) are optional metadata, first-class when present.** A message need not be a reply, so the interface never requires it; when present it is a bare native message id *within the same chat* (chat + channel come from the event/command context). Channels whose native quoting needs more than an id — WhatsApp group quotes require the quoted text and sender (**verified**: `quotedReplyParamError` in whatsapp-core.ts) — reconstruct those from their own store/log adapter-side. Consumers never supply channel-specific quoting fields.
- **Event id** (log-internal): `<channel>:<seq>` (e.g. `tg:412`) — stable, cheap to reference from the agent-sessions log (§5).

**Canonical contacts** ("this is Sam, everywhere"): a `contacts.json` owned by the consumer (not the adapters), mapping canonical handle → per-channel addresses:

```json
{
  "sam": {
    "name": "Sam Collins",
    "addresses": [
      "wa:15551234567@s.whatsapp.net",
      "wa:98765432101234@lid",
      "tg:user:5211979817",
      "mail:oscollins@gmail.com"
    ]
  }
}
```

Consumers resolve canonical → concrete address at send time and address → canonical on receive. Adapters never see canonical handles. (**Assumed** sufficient for v1: no automated identity discovery; the map is hand-maintained.)

## 2. Unified append-only event log

**Decision (Sam's):** one unified, direction-tagged log per channel — not split in/out. Location: `<adapter-store>/log/events.jsonl`. Append-only; never rewritten.

### Envelope

Every line carries:

| field | meaning |
|---|---|
| `v` | envelope schema version, `1` |
| `seq` | per-channel monotonic cursor, strictly increasing, assigned at append |
| `event_id` | `"<channel>:<seq>"` |
| `ts` | RFC3339 UTC at append time (native timestamps, when they differ, live under `native`) |
| `channel` | `tg` \| `wa` \| `mail` \| … |
| `dir` | `in` \| `out` |
| `type` | see below |
| `chat` | channel-qualified conversation address (null only where the channel genuinely can't say, e.g. Telegram non-channel bulk deletes) |
| `sender` | channel-qualified author address, or null |
| `native` | object of native identifiers — opaque, channel-shaped, never normalized |

Types: `message`, `edit`, `delete`, `reaction`, `read-receipt`, `typing`, `intent` (outbound, pre-send), `result` (outbound receipt), `blob-materialized`.

### Example lines, per type, across channels

```jsonl
{"v":1,"seq":101,"event_id":"tg:101","ts":"2026-07-22T09:14:07.221Z","channel":"tg","dir":"in","type":"message","chat":"tg:user:5211979817","sender":"tg:user:5211979817","native":{"chat_id":5211979817,"msg_id":"12873"},"text":"here's the doc","reply_to":null,"topic":null,"blob":{"state":"referenced","kind":"document","mime":"application/pdf","filename":"doc.pdf","bytes":48211,"native":{"chat_id":5211979817,"msg_id":"12873"}}}
{"v":1,"seq":88,"event_id":"wa:88","ts":"2026-07-22T09:14:07.221Z","channel":"wa","dir":"in","type":"message","chat":"wa:15551234567@s.whatsapp.net","sender":"wa:15551234567@s.whatsapp.net","native":{"msgId":"3EB0C8F7A1B2","rowid":9912},"text":"on my way","reply_to":null,"topic":null,"blob":null}
{"v":1,"seq":12,"event_id":"mail:12","ts":"2026-07-22T09:14:09.000Z","channel":"mail","dir":"in","type":"message","chat":"mail:oscollins@gmail.com","sender":"mail:oscollins@gmail.com","native":{"message_id":"<CAF+xyz@mail.gmail.com>","imap_uid":4417},"text":"Subject: doc\n\nAttached.","reply_to":"<CAF+abc@mail.gmail.com>","topic":"thread:<CAF+abc@mail.gmail.com>","blob":{"state":"referenced","kind":"attachment","mime":"application/pdf","filename":"doc.pdf","bytes":48211,"native":{"imap_uid":4417,"part":"2"}}}

{"v":1,"seq":102,"event_id":"tg:102","ts":"2026-07-22T09:15:02.100Z","channel":"tg","dir":"in","type":"edit","chat":"tg:user:5211979817","sender":"tg:user:5211979817","native":{"chat_id":5211979817,"msg_id":"12873"},"text":"here's the doc (v2)"}
{"v":1,"seq":103,"event_id":"tg:103","ts":"2026-07-22T09:15:40.000Z","channel":"tg","dir":"in","type":"delete","chat":null,"sender":null,"native":{"msg_ids":["12870","12871"]}}
{"v":1,"seq":89,"event_id":"wa:89","ts":"2026-07-22T09:15:41.000Z","channel":"wa","dir":"in","type":"reaction","chat":"wa:15551234567@s.whatsapp.net","sender":"wa:15551234567@s.whatsapp.net","native":{"targetMsgId":"3EB0AAA"},"emoji":"👍","removed":false}
{"v":1,"seq":104,"event_id":"tg:104","ts":"2026-07-22T09:16:00.000Z","channel":"tg","dir":"in","type":"read-receipt","chat":"tg:user:5211979817","sender":"tg:user:5211979817","native":{"max_id":"12880"},"through":"12880"}
{"v":1,"seq":105,"event_id":"tg:105","ts":"2026-07-22T09:16:10.000Z","channel":"tg","dir":"in","type":"typing","chat":"tg:user:5211979817","sender":"tg:user:5211979817","native":{"action":"typing"}}

{"v":1,"seq":106,"event_id":"tg:106","ts":"2026-07-22T09:16:30.000Z","channel":"tg","dir":"out","type":"intent","chat":"tg:user:5211979817","sender":null,"native":{},"deadline":"2026-07-22T09:17:00.000Z","cmd":{"cmd_id":"c-01J3QZ8","idempotency_key":"waxo-reply-8842","verb":"send.text","to":"tg:user:5211979817","text":"got it, reading now","reply_to":"12873","timeout_ms":30000}}
{"v":1,"seq":107,"event_id":"tg:107","ts":"2026-07-22T09:16:31.402Z","channel":"tg","dir":"out","type":"result","chat":"tg:user:5211979817","sender":null,"native":{"chat_id":5211979817,"msg_id":"12881"},"cmd_id":"c-01J3QZ8","idempotency_key":"waxo-reply-8842","verb":"send.text","ok":true,"error":null}
{"v":1,"seq":90,"event_id":"wa:90","ts":"2026-07-22T09:16:32.000Z","channel":"wa","dir":"out","type":"result","chat":"wa:15551234567@s.whatsapp.net","sender":null,"native":{},"cmd_id":"c-01J3QZ9","idempotency_key":null,"verb":"react","ok":false,"error":{"code":"send_failed","message":"socket timeout"}}

{"v":1,"seq":108,"event_id":"tg:108","ts":"2026-07-22T09:18:00.000Z","channel":"tg","dir":"in","type":"blob-materialized","chat":"tg:user:5211979817","sender":null,"native":{"chat_id":5211979817,"msg_id":"12873"},"blob":{"state":"materialized","sha256":"9f2b0c…64hex","bytes":48211,"mime":"application/pdf","filename":"doc.pdf","url":"https://files.samcollins.blog/blob/9f2b0c…"},"source_event":"tg:101"}
```

### Cursor / exactly-once catch-up

- `seq` is assigned under an exclusive file lock at append: `seq = last complete line's seq + 1`. Strictly monotonic per channel; safe across the daemon and one-shot CLI invocations appending concurrently.
- Consumers persist their last-processed `seq` per channel; catch-up = read lines with `seq > checkpoint`. This replaces wacli's sqlite `rowid` checkpointing with a channel-log-native equivalent.
- Torn final line after a crash: the appender ignores it when computing the next seq; consumers must skip unparseable lines. (Append-only + line-atomic writes make this the only corruption mode.)

### Outbound: intent + result + idempotency

Every outbound command produces **two** events: `intent` (before the network call, embeds the full command) and `result` (native id on success, typed error on failure). Commands carry a client-generated `cmd_id` and an optional `idempotency_key`. The adapter MUST NOT re-execute a command whose `idempotency_key` already has an `ok:true` result in the log — it re-emits the recorded result. This makes consumer retries safe.

**Timeouts — absence of a result defaults to not-ok.** Commands carry an optional `timeout_ms` (adapter default: 30 000). The intent event records the absolute `deadline` derived from it. Two enforcement layers:

1. The adapter bounds its own network call and, on expiry, appends `result` with `ok:false, error.code:"timeout"` — the outcome is genuinely unknown (the send may still land; if it does, the channel's echo of the sent message surfaces as an ordinary `dir:"out"` message event).
2. If the adapter itself died, the recorded `deadline` makes the rule mechanical for any reader: an intent past its deadline with no matching `result` **is** failed-unknown — no result needed to conclude it. A sweeper MAY materialize that conclusion as a timeout result (at most one result per `cmd_id`), but consumers must not require it. Limit (**stated, not solved**): a crash between the network call and the result append can still double-send on retry; channels with native dedup (email Message-ID) can close this, WhatsApp/Telegram cannot without server support.

Note on echoes: a send made through the adapter yields `intent` + `result`, and the channel may *also* push the sent message back as a `dir:"out"` `type:"message"` event (Telegram does; so does a send made from Sam's phone directly). This is intentional — the message event is the observation, the result is the receipt — and consumers dedup by `(chat, native msg id)`.

## 3. Capability model

Capabilities are **not uniform** and must never be silently faked. Each adapter ships a machine-readable descriptor (`<cli> capabilities --output json`) listing every interface verb with `supported: true/false` plus constraints (e.g. edit window). Invoking an unsupported verb returns a typed `result` with `error.code = "unsupported"` — never a silent no-op, never a crash.

Verb × channel matrix (✓ supported, ✗ unsupported; constraints noted). tg-bot column reflects the completed bot-API research; **verified** = confirmed in code/library, **a** = assumed from platform docs.

| verb | tg-user | tg-bot | wa | email |
|---|---|---|---|---|
| send text | ✓ verified | ✓ (only after user pressed Start) | ✓ verified | ✓ |
| send media | ✓ verified (photo/video/file/voice) | ✓ | ✓ verified (`send_file`) | ✓ (attachment) |
| reply (quoted) | ✓ verified (`reply_to`) | ✓ | ✓ verified | ✓ (In-Reply-To/References) |
| react | ✓ verified (`SendReaction`) | ✓ a (setMessageReaction) | ✓ verified | ✗ |
| edit | ✓ verified (`EditMessage`) | ✓ a (own msgs, ~48h) | ✓ verified (~15 min window) | ✗ (immutable; send correction) |
| delete | ✓ verified (`delete_messages`) | ✓ a (own msgs, ~48h) | ✓ a (revoke window ~2 days) | ✗ |
| typing (out) | ✓ verified (`SetTyping`) | ✓ a (sendChatAction) | ✓ a | ✗ |
| read-receipt (out: mark read) | ✓ verified (`ReadHistory`) | ✗ (bots have no read state) | ✓ verified (`mark_read`) | ✗ (MDNs unreliable → declared unsupported) |
| read-receipt (in: peer read ours) | ✓ verified (`updateReadHistoryOutbox` in TL schema) | ✗ (hard blocker per research) | ✓ | ✗ |
| inline buttons | ✗ | ✓ (bot superpower) | ✗ | ✗ |
| read-history / backfill | ✓ verified (`sync`) | ✗ (hard blocker: no history) | ✓ (from local store) | ✓ (IMAP) |
| initiate-DM | ✓ | ✗ (hard blocker: user must Start first) | ✓ | ✓ |

Bot mode is **deferred** (not built in this spike) but the matrix confirms the interface expresses it: same daemon loop (`stream_updates` works for bot sessions — per research, no getUpdates/webhook needed), different capability descriptor.

## 4. Blob store (content-addressed, immutable, two-phase)

Sam's proposed shape, adopted with one refinement (below).

- **Key:** `sha256:<hex>`. **Physical home:** existing R2/homebot — `https://files.samcollins.blog/blob/<sha256>`.
- **The log never holds bytes.** Media appears only as a blob-ref object: `{sha256?, mime?, bytes?, filename?, url?, state: "referenced"|"materialized", kind, native:{…}}`.
- **Two-phase:**
  1. Inbound media is logged immediately as `state:"referenced"` with the **native handle** (tg: `chat_id`+`msg_id`, wa: `msgId`, mail: `imap_uid`+MIME part). No sha256 yet — the hash is unknowable until fetched. Ingest never blocks on download.
  2. A resolver (separate invocation: `tgcli blobs resolve`) walks the log for unresolved refs, downloads via the channel's native fetch (tg: existing `messages download`; wa: `download_media`; mail: IMAP FETCH), hashes, stores content-addressed, and appends a `blob-materialized` event carrying the sha256 and `source_event` (the referenced event's `event_id`). Consumers join the two events; the original line is never rewritten (append-only holds).
- **Refinement vs original proposal:** the resolver materializes into a **local CAS staging dir** (`<store>/blobs/sha256/<hex>`) and the R2 upload is a separate uploader step (may run later/elsewhere). Rationale: adapters shouldn't need R2 credentials, and materialization must work offline. `url` is set on the materialized ref when the upload has happened; state stays two-valued.
- **Sidecar index** `<store>/blobs/index.jsonl` (append-only, last-line-wins per sha256):

```jsonl
{"sha256":"9f2b0c…","bytes":48211,"mime":"application/pdf","first_seen":"2026-07-22T09:18:00Z","sources":[{"channel":"tg","native_media_id":"5211979817/12873","filename":"doc.pdf","event_id":"tg:101"}]}
```

  Same blob arriving on another channel appends a new index line with the merged `sources` — many references, one blob.
- **Outbound** files are hashed + written to the CAS at send time; the `result` event's blob ref is born `materialized`.

## 5. Agent-sessions log (separate concern)

Fourth pillar, deliberately **not** part of the adapter contract. Append-only JSONL per session under the consumer's store (`sessions/<session>.jsonl`), whose entries **reference** comms events by `event_id` and never embed them:

```jsonl
{"ts":"2026-07-22T09:17:00Z","session":"waxo-2026-07-22a","kind":"handled","events":["tg:101","tg:107"],"note":"Sam sent doc; acked, reading"}
```

The reference is the design: `(channel:seq)` is stable, survives log rotation-by-copy, and lets a later miner join sessions ↔ comms without the adapters knowing sessions exist. The miner itself is out of scope.

## 6. Adapter contract

The minimal surface every channel CLI must implement:

1. **Append normalized events** to its `log/events.jsonl` (envelope of §2) for everything it observes, inbound and outbound.
2. **Accept the outbound command grammar**: JSON commands `{cmd_id, idempotency_key?, verb, to, …verb fields}` with verbs `send.text | send.media | react | edit | delete | read | typing | send.buttons`, and answer each with a `result` line (also appended to the log).
3. **Declare capabilities** (§3) via `capabilities` returning the descriptor.
4. **Resolve blobs** (§4): a resolver verb/command that flips `referenced → materialized`.

**Transport-agnostic by construction.** Today's reality: tgcli is stdout-JSONL streaming daemon + one-shot commands; wacli is a long-lived bidirectional unix-socket daemon. Both shapes satisfy the contract because the contract is *files + command JSON*, not a transport: the log file is the source of truth (a streaming daemon's stdout is just a mirror of appended lines), commands may arrive via one-shot argv, stdin, or a socket line. `seq` checkpointing works identically either way.

## 7. Stress tests — channels beyond messaging (analysis only)

Three deliberately hard cases, to check the abstraction before formalizing it. None are built here.

**Realtime audio (e.g. gpt-realtime duplex voice).** The address stays a stable peer endpoint (`voice:user:<device-or-account>` — resolved via contacts.json like any other); each call is a *thread* (`topic`/`thread` field carries the call/session id), exactly as forum topics and email threads do — calls never mint new conversation identities. What lands in the log: finalized utterances as ordinary `message` events (dir in = Sam speaks, out = agent speaks) tagged with the call thread; barge-in/speaking maps to `typing`. Partial/streaming transcripts stay out of the log — too chatty, no archival value. The critical boundary: **the duplex media plane (PCM/opus over websocket) never touches the log.** The log is the record and control plane, not the transport — the same split already made for blob bytes.

The log's one hook into the media plane is a new **`feed` event** (shape agreed with Sam, deferred to formalization): `{type:"feed", phase:"started"|"ended", url, thread}`, where the URL is the join/attach point. Rejoin-after-drop is then plain cursor mechanics: catch up the log, find a `started` feed with no matching `ended`, attach at the URL. Feed and blob split on **finality**: a live stream cannot be content-hashed, so its **URL is its identity** — mutable, joinable, dead when the feed ends; a finished artifact gets a sha256, so its **hash is its identity** and the URL is just a location. A progressively-written recording is served by the feed while growing and becomes `blob-materialized` (CAS/R2 `url`) once final — hash what's finished, stream what isn't. Also needed: a `call.start` verb. All additive (envelope `v` and typed-`unsupported` verbs exist precisely for this).

**Video call (Zoom / Meet).** Same shape as audio via a meeting-bot participant adapter: address `zoom:user:<email>`, meeting id as thread, join/leave as lifecycle events, in-call chat as ordinary `message` events, transcript segments as messages attributed per participant address, screen-share captures and recordings as blobs. Capabilities are sparse (no edit/delete/react/receipts) — the capability model absorbs that without special cases.

**First-party app (React Native thin client).** The degenerate — and ideal — case: when we own both endpoints, the "network" is ours, so native events *are* envelopes and the adapter approaches the identity function. The app renders a windowed tail of `events.jsonl` directly (thin client: UX and rendering only, no protocol translation) and sends by emitting the same command grammar. It is the first channel where the capability column is a product decision rather than a platform constraint (rich buttons, structured cards — all declarable). It also acts as a forcing function on the schema: if a chat UX can be rendered from envelopes alone, the envelope is complete; anything the app needs that isn't in an envelope is a schema gap surfaced early.

**Conclusion:** the four pillars hold for all three. What changes per channel is the capability descriptor and (for realtime) two additive vocabulary entries — not the architecture. (**Assumed** — this is paper analysis; the review gate below decides whether to prove any of it.)

## 8. Review gate (after this spike — Sam decides)

1. **Kill or rebuild tgcli** for permanent keeping (this spike deliberately does not decide).
2. **Formalize the spec** (extract from this ADR into a versioned schema), **retrofit wacli**, and **add agentmail** as the third adapter.

## Consequences

- waxo's channel coupling shrinks to: read `events.jsonl` from `seq` checkpoint, write command JSON, consult capabilities, resolve canonical contacts.
- Each adapter keeps its native store (tgcli sqlite, wacli sqlite, mail IMAP) — the log is the interface, not the database.
- Cost: double-write in adapters (native store + log), accepted for spike simplicity.
