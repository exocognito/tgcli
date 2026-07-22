//! Per-channel capability descriptor (ADR 0001 §3).
//!
//! Static for the Telegram user-account mode this spike builds. A future bot
//! mode ships a different descriptor from the same command (no auth needed —
//! capabilities are a property of the adapter mode, not the session).

use crate::Cli;
use anyhow::Result;
use serde_json::json;

pub fn descriptor() -> serde_json::Value {
    json!({
        "channel": "tg",
        "mode": "user",
        "verbs": {
            "send.text": {"supported": true, "parse_modes": ["none", "markdown", "html"]},
            "send.media": {"supported": true, "kinds": ["photo", "video", "document", "voice"]},
            "react": {"supported": true},
            "edit": {"supported": true, "constraint": "own messages only"},
            "delete": {"supported": true, "constraint": "own messages; revoke-for-all"},
            "read": {"supported": true},
            "typing": {"supported": true},
            "send.buttons": {"supported": false, "reason": "inline buttons are bot-only on Telegram"}
        },
        "features": {
            "reply": true,
            "topic": true,
            "initiate_dm": true,
            "read_history": true
        },
        "events": {
            "message": true,
            "edit": true,
            "delete": true,
            "reaction": true,
            "read-receipt": true,
            "typing": true
        }
    })
}

pub fn run(_cli: &Cli) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(&descriptor())?);
    Ok(())
}
