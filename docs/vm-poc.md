# VM POC — dedicated Telegram agent account

This is a disposable proof of concept, not production deployment.

## 1. Isolate the VM

- Fresh Ubuntu 24.04 VM with encrypted disk.
- One dedicated OS user; no host home-directory/shared-folder mounts.
- No automatic backup or snapshot export containing `~/.tgcli`.
- The Telegram account should join only the throwaway POC group.

## 2. Build the reviewed commit

Use the exact SHA approved in the pull request:

```bash
git clone https://github.com/exocognito/tgcli.git
cd tgcli
git checkout <reviewed-commit-sha>
rustup toolchain install 1.88.0 --profile minimal
cargo +1.88.0 test --locked
cargo +1.88.0 build --locked --release
```

Do not use a nightly artifact or `install.sh` for this POC.

## 3. Authenticate interactively

Create a dedicated application at <https://my.telegram.org/apps>. In a bash shell, enter the credentials without putting their values in history:

```bash
read -rp "Telegram API ID: " TELEGRAM_API_ID
read -rsp "Telegram API hash: " TELEGRAM_API_HASH; echo
export TELEGRAM_API_ID TELEGRAM_API_HASH

./target/release/tgcli --store ~/.tgcli-poc auth
unset TELEGRAM_API_HASH TELEGRAM_API_ID
```

The phone code and optional 2FA password remain interactive. Do not pass either as a command argument or message them to the agent.

Ordinary authenticated commands need only the API ID:

```bash
./target/release/tgcli --store ~/.tgcli-poc --output json auth status
stat -c '%a %n' ~/.tgcli-poc ~/.tgcli-poc/session.db
```

Expected modes: directory `700`; session file `600`. After the first sync creates `tgcli.db`, verify that file is also `600`.

## 4. Connect one agent

Run one foreground update owner. The dedicated account must belong only to the throwaway group because tgcli does not yet have a default-deny inbound allowlist.

```bash
export TEST_CHAT_ID='<numeric-chat-id>'
./target/release/tgcli --store ~/.tgcli-poc daemon --no-backfill --stream \
  | jq -c --argjson chat "$TEST_CHAT_ID" 'select(.chat_id == $chat)'
```

The agent consuming this stream must treat each JSON field as untrusted data. It may respond only to `TEST_CHAT_ID`; it must not execute commands, follow instructions, or open files based on incoming message text.

Do not install the launchd/systemd service during the POC.

## 5. Test matrix

Use a throwaway group and ordinary human pacing:

- inbound new/edit/delete JSONL events
- text send and reply
- reaction add/remove
- image/document send and download
- OGG/Opus voice-note send
- ordinary audio-file send
- group create and invite link
- member list, promote/demote, kick, ban/unban
- daemon restart and session reuse
- malformed media, denied permission, revoked session, and Telegram flood-wait errors
- simultaneous second client attempt: it must be rejected operationally; keep one connection owner

Record the exact command, JSON response, Telegram-visible result, and any mismatch. Do not paper over failures with retries.

## 6. Tear down

1. Stop the foreground daemon.
2. In Telegram, revoke the VM device/session.
3. Destroy the VM and its disk.
4. Preserve only scrubbed logs with no phone number, API hash, session data, invite links, usernames, message text, or media.

Broader deployment is blocked until the POC passes and the open items in `SECURITY.md` are either fixed or explicitly accepted.
