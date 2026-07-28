use crate::security;
use anyhow::{Context, Result};
use grammers_client::Client;
use grammers_mtsender::SenderPool;
use grammers_session::storages::SqliteSession;
use grammers_session::updates::UpdatesLike;
use std::sync::Arc;
use tokio::sync::mpsc;

pub const API_ID_ENV: &str = "TELEGRAM_API_ID";
pub const API_HASH_ENV: &str = "TELEGRAM_API_HASH";
/// Name of the api id cache inside the store directory.
pub const API_ID_FILE: &str = "api_id";

/// Resolve the API id for a store: the environment wins, otherwise fall back to
/// the id cached when this store was authenticated. Telegram needs the id on
/// every connection, not just at login, so without the cache each new shell
/// would have to re-export it.
pub fn api_id(store_dir: &std::path::Path) -> Result<i32> {
    let env = std::env::var(API_ID_ENV).ok();
    let cached = std::fs::read_to_string(store_dir.join(API_ID_FILE)).ok();
    resolve_api_id(env.as_deref(), cached.as_deref())
}

/// Record the api id alongside the session so later commands need no environment.
/// The api hash is deliberately never written: it is the secret half, and it is
/// only needed while authenticating.
pub fn cache_api_id(store_dir: &std::path::Path, api_id: i32) -> Result<()> {
    let path = store_dir.join(API_ID_FILE);
    security::prepare_private_file(&path)?;
    std::fs::write(&path, api_id.to_string())
        .with_context(|| format!("Failed to cache the api id at '{}'", path.display()))
}

pub fn api_hash_from_env() -> Result<String> {
    parse_api_hash(std::env::var(API_HASH_ENV).ok().as_deref())
}

fn resolve_api_id(env: Option<&str>, cached: Option<&str>) -> Result<i32> {
    let env = env.map(str::trim).filter(|value| !value.is_empty());
    if let Some(value) = env {
        return parse_api_id(Some(value));
    }

    let Some(cached) = cached.map(str::trim).filter(|value| !value.is_empty()) else {
        anyhow::bail!(
            "{API_ID_ENV} is not set and this store has no saved api id. \
             Set {API_ID_ENV}, or run `tgcli auth` once to save it."
        );
    };

    // Point at the store rather than the environment: the bad value is on disk.
    parse_api_id(Some(cached))
        .context("The api id saved for this store is invalid; run `tgcli auth` again")
}

fn parse_api_id(value: Option<&str>) -> Result<i32> {
    let api_id = value
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("{API_ID_ENV} is required"))?
        .parse::<i32>()
        .map_err(|_| anyhow::anyhow!("{API_ID_ENV} must be a positive integer"))?;

    if api_id <= 0 {
        anyhow::bail!("{API_ID_ENV} must be a positive integer");
    }

    Ok(api_id)
}

fn parse_api_hash(value: Option<&str>) -> Result<String> {
    let api_hash = value
        .filter(|value| value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| anyhow::anyhow!("{API_HASH_ENV} must be 32 hexadecimal characters"))?;

    Ok(api_hash.to_string())
}

/// A connected Telegram client with its pool runner handle.
pub struct TgClient {
    pub client: Client,
    #[allow(dead_code)]
    pub session: Arc<SqliteSession>,
    pool_handle: tokio::task::JoinHandle<()>,
}

impl TgClient {
    /// Connect with updates support.
    /// Returns the client and an updates receiver.
    pub fn connect_with_updates(
        session_path: &str,
        api_id: i32,
    ) -> Result<(Self, mpsc::UnboundedReceiver<UpdatesLike>)> {
        security::prepare_private_file(std::path::Path::new(session_path))?;
        let session = Arc::new(SqliteSession::open(session_path).with_context(|| {
            format!(
                "Failed to open session database at '{}'. Check file permissions.",
                session_path
            )
        })?);

        let pool = SenderPool::new(Arc::clone(&session) as Arc<SqliteSession>, api_id);
        let client = Client::new(&pool);

        let SenderPool {
            runner, updates, ..
        } = pool;

        let pool_handle = tokio::spawn(async move {
            runner.run().await;
        });

        Ok((
            TgClient {
                client,
                session,
                pool_handle,
            },
            updates,
        ))
    }
}

impl Drop for TgClient {
    fn drop(&mut self) {
        self.client.disconnect();
        self.pool_handle.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_id_requires_a_positive_integer() {
        assert_eq!(parse_api_id(Some("12345")).unwrap(), 12345);

        for value in [None, Some(""), Some("abc"), Some("0"), Some("-1")] {
            let error = parse_api_id(value).unwrap_err().to_string();
            assert!(error.contains("TELEGRAM_API_ID"));
        }
    }

    #[test]
    fn api_id_falls_back_to_the_cached_value() {
        assert_eq!(resolve_api_id(Some("12345"), None).unwrap(), 12345);
        assert_eq!(resolve_api_id(None, Some("67890\n")).unwrap(), 67890);
        // The environment overrides a cached id, so a store can be pointed at a
        // different application without re-authenticating.
        assert_eq!(resolve_api_id(Some("12345"), Some("67890")).unwrap(), 12345);
        // An unset variable is not the same as an invalid one.
        assert_eq!(resolve_api_id(Some(""), Some("67890")).unwrap(), 67890);

        let error = resolve_api_id(None, None).unwrap_err().to_string();
        assert!(error.contains("tgcli auth"));
        // An invalid environment value is an error, not a reason to use the
        // saved id: silently connecting as a different application would be worse.
        assert!(resolve_api_id(Some("abc"), Some("67890")).is_err());
        // A corrupt saved id blames the store, not the environment.
        let error = resolve_api_id(None, Some("nonsense")).unwrap_err().to_string();
        assert!(error.contains("saved for this store"));
    }

    #[test]
    fn cached_api_ids_round_trip_through_the_store() {
        let dir = std::env::temp_dir().join(format!("tgcli-api-id-{}", rand::random::<u64>()));
        security::prepare_store_dir(&dir).unwrap();

        cache_api_id(&dir, 12345).unwrap();
        // Overwriting an existing cache must work; re-authenticating is normal.
        cache_api_id(&dir, 67890).unwrap();

        // Read the file directly rather than through `api_id`, which consults the
        // ambient environment and would make this test depend on the shell.
        let cached = std::fs::read_to_string(dir.join(API_ID_FILE)).unwrap();
        assert_eq!(resolve_api_id(None, Some(&cached)).unwrap(), 67890);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(API_ID_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn api_hash_requires_32_hexadecimal_characters_without_echoing_it() {
        let valid = "0123456789abcdef0123456789ABCDEF";
        assert_eq!(parse_api_hash(Some(valid)).unwrap(), valid);

        for value in [None, Some(""), Some("not-a-valid-secret")] {
            let error = parse_api_hash(value).unwrap_err().to_string();
            assert!(error.contains("TELEGRAM_API_HASH"));
            if let Some(secret) = value.filter(|secret| !secret.is_empty()) {
                assert!(!error.contains(secret));
            }
        }
    }
}
