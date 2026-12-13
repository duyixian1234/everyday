//! The `~/.config/everyday` data directory and the SQLite pools that live in it.
//!
//! Every persistent store the CLI owns — `config.toml`, `timeline.db`,
//! `mail_cache.db`, `cal-cache.db`, `rss-items.db`, `memory.db`, `task.db`, the
//! per-account `note-*` / `todo-*` / `bookmark-*.db` files, and the two JSON
//! state files — sits in one directory. That location used to be spelled out at
//! each call site (`dirs::config_dir() … .join("everyday")`), ten times over,
//! and the "create the directory, open the pool, create the schema" rite was
//! written three more times. This module owns both.
//!
//! What it deliberately does **not** own: retention policy, upsert semantics, or
//! table shape. Those are real differences between the stores — `mail_cache.db`
//! is append-only ([M003](../../docs/adr/M003-envelope-cache.md)), `cal-cache.db`
//! replaces a calendar's rows wholesale ([C004](../../docs/adr/C004-cal-event-cache.md)),
//! `rss-items.db` upserts per guid — and each module still declares its own
//! schema constants. Only the plumbing is shared.
//!
//! ## One connection, or a few
//!
//! `max_connections` is a parameter rather than a constant because the answer is
//! genuinely per-store, but it is now stated explicitly at each call site
//! instead of being an accidental difference: a CLI invocation is short-lived,
//! so one connection is enough everywhere ([R024](../../docs/adr/R024-local-provider-soft-delete.md)),
//! and only the mail cache asks for more.

use std::path::{Path, PathBuf};

use sqlx::Executor;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

use crate::error::{AgentError, Result};

/// Environment variable that overrides [`everyday_dir`] entirely.
///
/// Exists so a caller — in practice the integration tests, and an operator
/// running several isolated instances — can point every store at a private
/// directory without touching the platform config location. Before this,
/// `dirs::config_dir()` was the only answer, and on Windows it reads the
/// known-folder API rather than `APPDATA`, so a subprocess could not be
/// isolated at all: the daemon and task integration suites were excluded from
/// Windows compilation as a result.
///
/// Unset (the production case) means "use the platform config directory", so
/// this changes nothing unless asked.
pub const CONFIG_DIR_ENV: &str = "EVERYDAY_CONFIG_DIR";

/// The `everyday` data directory, honouring [`CONFIG_DIR_ENV`].
///
/// Errors rather than falling back to a temp directory: a store that silently
/// relocates itself is impossible to find and impossible to clean up.
pub fn everyday_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os(CONFIG_DIR_ENV)
        && !dir.is_empty()
    {
        return Ok(PathBuf::from(dir));
    }
    let dir = dirs::config_dir()
        .ok_or_else(|| AgentError::Config("cannot determine config directory".into()))?;
    Ok(dir.join("everyday"))
}

/// `everyday_dir()/<name>` — the file path for one of the stores.
pub fn path_in_everyday_dir(name: &str) -> Result<PathBuf> {
    Ok(everyday_dir()?.join(name))
}

/// Open `<config_dir>/everyday/<name>`, creating the file if absent, then run
/// every statement in `schema`.
pub async fn open_in_everyday_dir(
    name: &str,
    schema: &[&'static str],
    max_connections: u32,
) -> Result<SqlitePool> {
    open_at(&path_in_everyday_dir(name)?, schema, max_connections).await
}

/// Open an explicit path, creating the file and its parent directory if absent,
/// then run every statement in `schema`.
pub async fn open_at(
    path: &Path,
    schema: &[&'static str],
    max_connections: u32,
) -> Result<SqlitePool> {
    let pool = connect(path, max_connections).await?;
    for statement in schema {
        pool.execute(*statement).await?;
    }
    Ok(pool)
}

/// Open a pool at `path` without touching the schema.
///
/// `path` may also be a SQLite **URI** (`file:...?mode=memory&cache=shared`),
/// which tests use to give several pools one shared in-memory database. A URI is
/// parsed rather than handed to `.filename()`, because `.filename()` treats the
/// whole string as a literal file name — every URI would collapse onto one
/// on-disk file called `file:...`.
pub async fn connect(path: &Path, max_connections: u32) -> Result<SqlitePool> {
    let raw = path.to_string_lossy();
    let opts = if raw.starts_with("file:") {
        use std::str::FromStr;
        SqliteConnectOptions::from_str(&raw)
            .map_err(|e| AgentError::Config(format!("invalid sqlite uri '{raw}': {e}")))?
            .create_if_missing(true)
    } else {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
    };
    let pool = SqlitePoolOptions::new()
        .max_connections(max_connections)
        .connect_with(opts)
        .await?;
    Ok(pool)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everyday_dir_ends_with_everyday() {
        let dir = everyday_dir().unwrap();
        assert_eq!(dir.file_name().unwrap(), "everyday");
    }

    /// The override is the whole point of `CONFIG_DIR_ENV`; it must win over the
    /// platform location and be used verbatim (no `everyday` appended).
    #[test]
    fn everyday_dir_honours_the_env_override() {
        let custom = std::env::temp_dir().join("everyday-env-override-probe");
        // SAFETY: this test does not run concurrently with other env mutations;
        // it is the only writer of this variable in the suite.
        unsafe { std::env::set_var(CONFIG_DIR_ENV, &custom) };
        let resolved = everyday_dir().unwrap();
        unsafe { std::env::remove_var(CONFIG_DIR_ENV) };
        assert_eq!(resolved, custom);
    }

    #[test]
    fn path_in_everyday_dir_appends_the_name() {
        let p = path_in_everyday_dir("timeline.db").unwrap();
        assert_eq!(p.file_name().unwrap(), "timeline.db");
        assert_eq!(p.parent().unwrap(), everyday_dir().unwrap());
    }

    #[tokio::test]
    async fn open_at_runs_every_schema_statement() {
        let pool = open_at(
            Path::new("file:schema-order?mode=memory&cache=shared"),
            &[
                "CREATE TABLE a (v TEXT)",
                "CREATE TABLE b (v TEXT)",
                "CREATE INDEX ix_a ON a(v)",
            ],
            1,
        )
        .await
        .unwrap();
        // Both tables exist and the index is attachable → all three ran.
        sqlx::query("INSERT INTO a (v) VALUES ('x')")
            .execute(&pool)
            .await
            .unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM b")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 0);
        pool.close().await;
    }

    #[tokio::test]
    async fn open_at_is_idempotent() {
        let uri = Path::new("file:reopen?mode=memory&cache=shared");
        let keepalive = connect(uri, 1).await.unwrap();
        let first = open_at(uri, &["CREATE TABLE IF NOT EXISTS t (v TEXT)"], 1)
            .await
            .unwrap();
        first.close().await;
        // Re-opening must not fail on the already-created table.
        let second = open_at(uri, &["CREATE TABLE IF NOT EXISTS t (v TEXT)"], 1)
            .await
            .unwrap();
        second.close().await;
        keepalive.close().await;
    }

    #[tokio::test]
    async fn connect_rejects_a_malformed_uri() {
        let err = connect(Path::new("file:bad?mode=nonsense"), 1)
            .await
            .unwrap_err();
        assert_eq!(err.type_name(), "ConfigError");
    }
}
