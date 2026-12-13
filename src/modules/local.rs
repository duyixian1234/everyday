//! Shared infrastructure for the local SQLite provider.
//!
//! The `local` (alias `sqlite`) providers of the `note` / `todo` / `bookmark`
//! modules reuse the connection setup, db-path resolution, and provider
//! discrimination logic defined here, so each module does not re-implement
//! them. See [R009](../../docs/adr/R009-notion-common-local-module.md).
//!
//! Design notes:
//! - Use [`sqlx`]'s `SqliteConnectOptions` (not a URL string) to avoid the
//!   Windows backslash escaping problem in `sqlite://` URLs.
//! - `create_if_missing(true)`: the file is created on demand, combined with
//!   each module's table creation to achieve "works on first use".
//! - Single-connection pool: each CLI invocation is a short-lived process, so
//!   one connection suffices and avoids SQLite write-concurrency locks.

use std::path::{Path, PathBuf};

use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

use crate::error::{AgentError, Result};

/// Resolve the local SQLite database file path.
///
/// - `override_path`: the account config's `db_path`; used directly if present.
/// - otherwise falls back to `~/.config/everyday/<module>-<account>.db`.
pub fn resolve_db_path(
    module: &str,
    account_name: &str,
    override_path: Option<&str>,
) -> Result<PathBuf> {
    if let Some(p) = override_path {
        return Ok(PathBuf::from(p));
    }
    let dir = dirs::config_dir()
        .ok_or_else(|| AgentError::Config("cannot determine config directory".into()))?;
    Ok(dir
        .join("everyday")
        .join(format!("{module}-{account_name}.db")))
}

/// Open (creating if needed) the SQLite connection pool.
///
/// Creates the parent directory automatically; creates the db file if absent.
///
/// `path` may also be a SQLite **URI** (`file:...?mode=memory&cache=shared`),
/// which tests use to give several pools one shared in-memory database. A URI is
/// parsed rather than handed to `.filename()`, because `.filename()` treats the
/// whole string as a literal file name — every URI would collapse onto one
/// on-disk file called `file:...`.
pub async fn connect(path: &Path) -> Result<SqlitePool> {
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
        .max_connections(1)
        .connect_with(opts)
        .await?;
    Ok(pool)
}

/// Open a private in-memory SQLite pool for tests.
///
/// SQLite logic under test does not need a file: it needs a database. Writing a
/// temp file made every test depend on the filesystem, and — because the names
/// were built from `gen_id`, whose per-process sequence restarts at `001` — it
/// made two runs on the same day collide whenever the OS recycled a PID. The
/// second run then reopened the first run's leftovers via `create_if_missing`
/// and asserted against accumulated rows. The cleanup was equally fragile: a
/// `SqlitePool` that is merely dropped (rather than `close()`d) keeps the file
/// handle alive for a moment, so `let _ = remove_file(..)` silently failed and
/// the leftovers survived to poison the next run.
///
/// An in-memory database has no file, so none of that can happen. `max_connections(1)`
/// matches production and matters here: without shared cache each pooled
/// connection would see its *own* empty database.
///
/// Requires `#[cfg(test)]` callers only.
#[cfg(test)]
pub async fn open_memory_pool() -> SqlitePool {
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(SqliteConnectOptions::new().in_memory(true))
        .await
        .expect("open in-memory sqlite pool")
}

/// A throwaway database for the account-backed modules
/// (`note` / `todo` / `bookmark`) — **in memory, not on disk**.
///
/// These tests look like they need a file: they drive a `*Backend` whose methods
/// each open and close their own pool internally, then open a *second* pool to
/// assert on what the first wrote. Two independent pools sharing one database is
/// exactly what SQLite's shared-cache in-memory mode provides, so no file is
/// required at all — verified before adopting it: a writer pool created the
/// schema and inserted a row, closed completely, and a later reader pool still
/// saw the row.
///
/// That removes the entire class of bugs this used to have:
///
/// - the name came from `gen_id`, whose per-process sequence restarts at `001`,
///   so a recycled PID on the same day reproduced the same path and the next run
///   reopened the previous run's database through `create_if_missing`, asserting
///   against accumulated rows (observed: 4 rows where 2 were expected);
/// - cleanup could not be made reliable, because sqlx closes connections on a
///   background task: an in-`Drop` removal retried 20 times and still failed with
///   `os error 32` (file in use). With no file there is nothing to clean up.
///
/// The struct holds the keepalive pool: shared-cache in-memory databases exist
/// only while at least one connection is open, so without it the database would
/// vanish when the backend's own pool closes mid-test.
#[cfg(test)]
pub struct TestDbPath {
    uri: String,
    /// Keeps the shared in-memory database alive for the test's duration.
    _keepalive: sqlx::SqlitePool,
}

#[cfg(test)]
impl TestDbPath {
    /// Create a uniquely-named shared in-memory database and hold it open.
    ///
    /// Async because it opens the keepalive pool; call it from a `#[tokio::test]`.
    pub async fn new(stem: &str) -> Self {
        let uri = format!(
            "file:{stem}-{}?mode=memory&cache=shared",
            crate::util::id::unique_test_token()
        );
        let keepalive = Self::connect(&uri).await;
        Self {
            uri,
            _keepalive: keepalive,
        }
    }

    /// The connection URI, which is what the account configs store as `db_path`.
    pub fn as_str(&self) -> String {
        self.uri.clone()
    }

    /// Open an independent pool onto this same in-memory database.
    async fn connect(uri: &str) -> sqlx::SqlitePool {
        crate::modules::local::connect(std::path::Path::new(uri))
            .await
            .expect("open shared in-memory sqlite pool")
    }
}

/// Parse a comma-separated tag string into a cleaned `Vec<String>`.
///
/// - trims leading/trailing whitespace per item;
/// - drops empty items (so `"rust, ,cli"` yields no empty tag);
/// - `None` input returns an empty `Vec`.
///
/// Previously `bookmark.rs` and `bookmark_local.rs` each had an identical
/// copy (`parse_tags` / `parse_tags_local_splits`); consolidated here. See
/// [R009](../../docs/adr/R009-notion-common-local-module.md).
pub fn parse_tags(raw: Option<&String>) -> Vec<String> {
    match raw {
        None => Vec::new(),
        Some(s) => s
            .split(',')
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_db_path_prefers_override() {
        let p = resolve_db_path("note", "x", Some("/tmp/custom.db")).unwrap();
        assert_eq!(p, PathBuf::from("/tmp/custom.db"));
    }

    #[test]
    fn resolve_db_path_default_contains_module_and_account() {
        let p = resolve_db_path("todo", "work", None).unwrap();
        let s = p.to_string_lossy();
        assert!(s.contains("todo-work.db"));
        assert!(s.contains("everyday"));
    }

    #[test]
    fn parse_tags_none_is_empty() {
        assert!(parse_tags(None).is_empty());
    }

    /// The isolation guarantee, stated as a test.
    ///
    /// Two databases created here must not share state — that is the property
    /// whose absence let a previous run's rows leak into the next one. Each
    /// `TestDbPath` opens its own database, so a row written through one is
    /// invisible through the other.
    #[tokio::test]
    async fn two_test_databases_do_not_share_rows() {
        let first = TestDbPath::new("isolation-probe").await;
        let second = TestDbPath::new("isolation-probe").await;

        assert_ne!(
            first.as_str(),
            second.as_str(),
            "each test gets its own database"
        );

        for db in [&first, &second] {
            let pool = TestDbPath::connect(&db.as_str()).await;
            sqlx::query("CREATE TABLE IF NOT EXISTS probe (v TEXT)")
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
        }

        let pool = TestDbPath::connect(&first.as_str()).await;
        sqlx::query("INSERT INTO probe (v) VALUES ('only-in-first')")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        // The other database must still be empty.
        let pool = TestDbPath::connect(&second.as_str()).await;
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM probe")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 0, "databases must not share state");
        pool.close().await;
    }

    /// A `TestDbPath` survives independent pool opens *within* itself — the
    /// backend-then-assert pattern the account modules rely on.
    #[tokio::test]
    async fn a_test_database_is_visible_to_later_pools() {
        let db = TestDbPath::new("shared-probe").await;

        let writer = TestDbPath::connect(&db.as_str()).await;
        sqlx::query("CREATE TABLE IF NOT EXISTS probe (v TEXT)")
            .execute(&writer)
            .await
            .unwrap();
        sqlx::query("INSERT INTO probe (v) VALUES ('written')")
            .execute(&writer)
            .await
            .unwrap();
        // Close completely, exactly as a backend method does.
        writer.close().await;

        let reader = TestDbPath::connect(&db.as_str()).await;
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM probe")
            .fetch_one(&reader)
            .await
            .unwrap();
        assert_eq!(n, 1, "the keepalive pool must hold the database open");
        reader.close().await;
    }

    #[test]
    fn parse_tags_splits_trims_drops_empty() {
        let raw = "  rust , cli , ,  timeline  ".to_string();
        assert_eq!(parse_tags(Some(&raw)), vec!["rust", "cli", "timeline"]);
    }

    #[test]
    fn parse_tags_single_token() {
        let raw = "rust".to_string();
        assert_eq!(parse_tags(Some(&raw)), vec!["rust"]);
    }
}
