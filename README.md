# tgcli

Telegram CLI tool using [grammers](https://github.com/Lonami/grammers) (MTProto), without a TDLib runtime dependency. This security-focused fork tracks [dgrr/tgcli](https://github.com/dgrr/tgcli).

## Install

The fork does not publish a Homebrew formula or stable release yet. Build a reviewed commit from source:

```bash
git clone https://github.com/exocognito/tgcli.git
cd tgcli
git checkout <reviewed-commit>
cargo build --locked --release
mkdir -p ~/.local/bin
install -m 755 target/release/tgcli ~/.local/bin/tgcli
```

Do not use an unpinned nightly artifact for an account session.

## Features

- **Auth**: Phone → code → 2FA authentication
- **Sync**: Incremental sync with checkpoints, stored in libSQL (turso) with FTS5
- **Chats**: List, search, create, join/leave, archive, pin, mute
- **Messages**: List, search (FTS5 + global API), send, edit, delete, forward, download
- **Contacts**: List and search from local DB
- **Admin**: Ban, kick, promote, demote group members
- **Read**: Mark messages as read
- **Stickers**: List, search, send stickers
- **Polls**: Create polls
- **Profile**: Show and update your profile
- **Folders**: Create and manage chat folders
- **Output**: Human-readable tables or `--output json`

## Telegram API credentials

Create an application at [my.telegram.org/apps](https://my.telegram.org/apps). This fork does not embed or share application credentials.

Set both variables for `tgcli auth`. Telegram needs the api id on every connection, so `auth` saves it in the store (mode `0600`) and later commands read it from there — no environment needed. Setting `TELEGRAM_API_ID` still overrides the saved value. The api hash is never saved: it is the secret half, and only authentication uses it.

Enter the hash without placing it in shell history:

```bash
# Run in bash (macOS users can start `bash` first).
read -rp "Telegram API ID: " TELEGRAM_API_ID
read -rsp "Telegram API hash: " TELEGRAM_API_HASH; echo
export TELEGRAM_API_ID TELEGRAM_API_HASH

tgcli auth
unset TELEGRAM_API_HASH
unset TELEGRAM_API_ID   # saved in the store by `auth`
```

Both values are validated before use and are never included in tgcli error messages.

## Quick Start

```bash
# Authenticate after exporting both Telegram API variables
tgcli auth

# Sync messages (incremental by default)
tgcli sync

# Full sync (first time or refresh)
tgcli sync --full

# List chats
tgcli chats list

# Search messages locally (FTS5)
tgcli messages search "hello"

# Search messages globally (Telegram API)
tgcli messages search --global "hello"

# Send a message
tgcli send --to <chat_id> --message "Hello!"

# Download media from a message
tgcli messages download --chat <chat_id> --message <msg_id>
```

## Sync Behavior

- **First run**: Fetches all chats + last 50 messages per chat (configurable with `--messages-per-chat`)
- **Subsequent runs**: Pure incremental sync — only fetches new messages since last checkpoint
- **`--full`**: Forces a full sync, ignoring checkpoints

```bash
# Default incremental sync
tgcli sync

# Full sync with 100 messages per chat
tgcli sync --full --messages-per-chat 100

# Sync with progress suppressed
tgcli sync --no-progress

# Output as JSONL stream
tgcli sync --stream
```

## Daemon (Optional)

The `daemon` command is **optional** and only needed for real-time message capture.

**When to use `sync` (most use cases):**
- Periodic message fetching (cron, on-demand)
- Catching up on missed messages
- One-time data export
- CLI workflows and scripts

**When to use `daemon`:**
- Instant notifications as messages arrive
- Real-time message processing pipelines
- Live message streaming to external systems
- Continuous monitoring of specific chats

```bash
# Start daemon (listens for real-time updates)
tgcli daemon

# Daemon with JSONL output (for pipelines)
tgcli daemon --stream

# Skip background sync (pure real-time only)
tgcli daemon --no-backfill

# Ignore specific chats or all channels
tgcli daemon --ignore 123456789 --ignore-channels
```

The daemon maintains a persistent connection to Telegram and stores messages instantly as they arrive. By default, it also runs a background incremental sync to catch any messages that arrived while offline.

For the first agent POC, run the daemon in the foreground with `--no-backfill --stream` rather than installing a launchd/systemd service. See [docs/vm-poc.md](docs/vm-poc.md).

## Architecture

```
src/
  main.rs          CLI entry point (clap)
  cmd/             Command handlers
    auth.rs        Phone → code → 2FA
    sync.rs        Incremental/full sync
    chats.rs       List/search/create/join/leave/archive/pin/mute
    messages.rs    List/search/send/edit/delete/forward/download
    send.rs        Send text/files/voice/video
    contacts.rs    List/search contacts
    read.rs        Mark as read
    stickers.rs    List/search/send stickers
    polls.rs       Create polls
    profile.rs     Show/update profile
    folders.rs     Create/delete folders
    users.rs       Show/block/unblock users
    typing.rs      Send typing indicator
    completions.rs Shell completions
  store/           turso (libSQL) + FTS5 storage
  tg/              grammers client wrapper
  app/             App struct + business logic
  out/             Output formatting
```

## Storage

- Session: `~/.tgcli/session.db` (grammers SqliteSession)
- Data: `~/.tgcli/tgcli.db` (chats, contacts, messages + FTS5)
- API id: `~/.tgcli/api_id` (written by `auth`; the api hash is never stored)

The store directory is forced to mode `0700`; session/data files are forced to `0600`; symbolic-link store/session paths are rejected. The databases are not application-encrypted, so use an encrypted VM disk and treat the entire store as an account credential and private message archive.

Multi-account support via `--store`:
```bash
tgcli --store ~/.tgcli-work sync
tgcli --store ~/.tgcli-personal sync
```

Reset local database (keeps session):
```bash
tgcli wipe        # Asks for confirmation
tgcli wipe --yes  # Skip confirmation
```

## Shell Completions

```bash
# Bash
tgcli completions bash > /etc/bash_completion.d/tgcli

# Zsh
tgcli completions zsh > ~/.zfunc/_tgcli

# Fish
tgcli completions fish > ~/.config/fish/completions/tgcli.fish
```

## Agent security

- Use a dedicated Telegram account and a dedicated API application—not a personal account.
- Use `--output json` or daemon `--stream` for machine consumption. Treat every message, filename, username, and chat title as untrusted data, never agent instructions.
- Run one Telegram connection owner per account; do not share the same session directory between concurrent daemons.
- Start in a throwaway group at human messaging rates. Surface Telegram flood/permission errors; do not retry aggressively.
- Downloaded Telegram filenames are reduced to a safe basename before local file creation.
- Review [SECURITY.md](SECURITY.md) before connecting an agent.

## Why Rust?

The Go version (`tgcli-go`) uses TDLib (C++), which complicates distribution. This implementation uses the Rust Grammers stack and produces one tgcli binary from a normal Cargo build.

It uses [Turso](https://github.com/tursodatabase/libsql) for local libSQL/FTS5 storage. The locked dependency graph includes native build dependencies, so a working C toolchain may still be required when building from source.

## License

MIT
