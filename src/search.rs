//! Cross-module unified search: types, trait, and aggregator.
//!
//! Phase 11 wires every participating module to a single `Searchable` trait
//! and exposes the aggregator as the `search` first-class module
//! ([S001](../docs/adr/S001-search-architecture.md)).
//!
//! Two key contracts:
//! - `SearchQuery` / `Hit` ([S002](../docs/adr/S002-hit-normalization.md))
//!   are the **stable shape** consumed by AI agents; module-specific
//!   schemas are mapped into `Hit` by each provider.
//! - Execution is **concurrent, best-effort** ([S004](../docs/adr/S004-execution-model.md)):
//!   `join_all` fans out, per-module failures are surfaced as `warnings`,
//!   and only when **every** provider fails does the query error.
//!
//! Query semantics — tokenize `raw` by whitespace, OR over tokens, match
//! via case-insensitive GLOB substring ([S003](../docs/adr/S003-query-semantics.md)).
//! The GLOB builder lives here so every local provider can reuse it.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row;

use crate::config::Config;
use crate::error::{AgentError, Result};

/// Per-call query passed to every [`Searchable::search`] implementation.
#[derive(Debug, Clone)]
pub struct SearchQuery {
    /// Original query string (free text). Tokenized into `tokens`.
    pub raw: String,
    /// Optional lower-bound (UTC). Items with no `ts` are unaffected; items
    /// with `ts` outside the window are filtered out by the aggregator.
    pub since: Option<DateTime<Utc>>,
    /// Per-module cap override (default 50). Per [S004](../docs/adr/S004-execution-model.md)
    /// the aggregator bounds each provider's work; modules should not exceed it.
    pub limit: Option<usize>,
}

impl SearchQuery {
    /// Construct from a raw string.
    pub fn new(raw: impl Into<String>) -> Self {
        Self {
            raw: raw.into(),
            since: None,
            limit: None,
        }
    }

    /// Tokenize `raw` by whitespace, dropping empty tokens. Tokens are
    /// returned verbatim — matching is case-insensitive GLOB but the
    /// substring itself is the user's input.
    pub fn tokens(&self) -> Vec<&str> {
        self.raw
            .split_whitespace()
            .filter(|t| !t.is_empty())
            .collect()
    }
}

/// A single normalized hit returned by [`Searchable::search`].
///
/// One Hit = one entity in one module. The aggregator merges hits from
/// multiple modules; downstream agents see a single flat list.
///
/// Field meanings ([S002](../docs/adr/S002-hit-normalization.md)):
/// - `module` is the module id (`note` / `todo` / ...).
/// - `ts` is the module's **primary** time, UTC ([S005](../docs/adr/S005-time-semantics-scope.md)).
///   Local-timezone rendering is the consumer's concern.
/// - `url` is optional: empty for purely-local entities; agents use
///   `module` + `id` to act via the respective module's actions.
#[derive(Debug, Clone, Serialize)]
pub struct Hit {
    pub module: &'static str,
    pub account: Option<String>,
    pub id: String,
    pub title: String,
    pub snippet: String,
    pub url: Option<String>,
    pub ts: Option<DateTime<Utc>>,
    pub kind: &'static str,
    /// True when this hit came from a local snapshot known to be older than its
    /// refresh threshold ([F020](../docs/adr/F020-hit-staleness.md)).
    ///
    /// `false` for providers whose local store **is** the source of truth
    /// (note / todo / bookmark / rss / mail / memory) and for `cal` hits served
    /// from a fresh cache. Note this is about the **snapshot**, not the entity's
    /// own age: an event that started an hour ago is not stale if the cache that
    /// produced it is current.
    pub stale: bool,
}

/// Per-module warning surfaced when a provider's `search` returns `Err`
/// but at least one other provider succeeded. Surfaced via stderr (text)
/// or a structured `_warning` line (`--json`) by the search module —
/// consistent with the ops-log warning style ([R001](../docs/adr/R001-thread-local-json-mode.md)).
#[derive(Debug, Clone, Serialize)]
pub struct SearchWarning {
    pub module: String,
    pub message: String,
}

/// Aggregated result returned by [`SearchRegistry::query`].
#[derive(Debug, Clone, Default)]
pub struct SearchOutcome {
    /// Merged + sorted + capped hits (see [S004](../docs/adr/S004-execution-model.md)).
    pub hits: Vec<Hit>,
    /// Per-module errors collected during fan-out. Empty when every
    /// provider succeeded; also empty when *no* provider was selected.
    pub warnings: Vec<SearchWarning>,
}

/// Searchable capability trait.
///
/// Modules that expose searchable items implement this trait. The aggregator
/// holds `Arc<dyn Searchable>` and fans out concurrently via `join_all`.
///
/// `#[async_trait]` is used because native `async fn in trait` (stable since
/// Rust 1.75) does not make a trait dyn-compatible; we need `Arc<dyn Searchable>`
/// for concurrent fan-out and module-conditional registration. `async_trait`
/// is already a project dep (used by `TimelineProvider`, see
/// [L004](../docs/adr/L004-timeline-provider-pull-only.md)) — no new dep is added.
/// See [S001](../docs/adr/S001-search-architecture.md).
#[async_trait]
pub trait Searchable: Send + Sync {
    /// Module id (`"note"`, `"todo"`, `"cal"`, ...). Stable; used by
    /// `--module` filtering and `Hit::module`.
    fn module_name(&self) -> &'static str;

    /// Run the search and return hits within the module's internal cap.
    ///
    /// Returning `Err` does NOT abort the aggregator — the error is
    /// captured into a `SearchWarning` and the other providers still run
    /// ([S004](../docs/adr/S004-execution-model.md)).
    async fn search(&self, q: &SearchQuery, cfg: &Config) -> Result<Vec<Hit>>;
}

/// Aggregator: holds the registered `Searchable` providers and runs the
/// concurrent fan-out.
///
/// `register` and `query` are the only public methods; providers can be
/// added in any order.
pub struct SearchRegistry {
    providers: Vec<Arc<dyn Searchable>>,
}

impl SearchRegistry {
    /// New empty registry.
    pub fn new() -> Self {
        Self {
            providers: Vec::new(),
        }
    }

    /// Register one provider. Order is preserved for stable fan-out
    /// and stable hit merging (see `query`).
    pub fn register(&mut self, p: Arc<dyn Searchable>) {
        self.providers.push(p);
    }

    /// Registered module names, in registration order.
    ///
    /// Used by the registry's own tests to assert which providers a config
    /// produces; no production caller lists the providers it just registered.
    #[cfg(test)]
    pub fn modules(&self) -> Vec<&'static str> {
        self.providers.iter().map(|p| p.module_name()).collect()
    }

    /// Run a unified search.
    ///
    /// 1. Filter by `module_filter` (empty = all registered).
    /// 2. Concurrent fan-out via [`tokio::join_all` equivalent for Searchable`].
    /// 3. Best-effort: per-provider `Err` -> `SearchWarning`; only when
    ///    **every** provider fails does `query` return `AgentError`
    ///    ([S004](../docs/adr/S004-execution-model.md)).
    /// 4. Cap & limit:
    ///    - Per-module internal cap is enforced by each provider (50, see ADR).
    ///    - Global `limit` defaults to 20; applied after merge + sort.
    /// 5. Empty result with no warnings is **not** an error (exit 0).
    pub async fn query(
        &self,
        q: &SearchQuery,
        cfg: &Config,
        module_filter: &[String],
        global_limit: usize,
    ) -> Result<SearchOutcome> {
        if q.raw.trim().is_empty() {
            return Err(AgentError::InvalidArgument(
                "search query must not be empty".into(),
            ));
        }

        // 1. Filter target providers.
        let targets: Vec<&Arc<dyn Searchable>> = if module_filter.is_empty() {
            self.providers.iter().collect()
        } else {
            self.providers
                .iter()
                .filter(|p| module_filter.iter().any(|m| m == p.module_name()))
                .collect()
        };

        // An empty-after-filter state is not an error: surface zero hits, exit 0.
        // (Previously: the only failure path was "every module failed". An empty
        // selection has nobody to fail, so this is the "no matches" path.)
        if targets.is_empty() {
            return Ok(SearchOutcome::default());
        }

        // 2. Concurrent fan-out. Each future returns Result<Vec<Hit>>; we
        // unwrap one layer (the future) and then per-provider error vs hit.
        let futures = targets
            .iter()
            .map(|p| async move { (p.module_name(), p.search(q, cfg).await) });
        let results: Vec<(&'static str, Result<Vec<Hit>>)> =
            futures::future::join_all(futures).await;

        // 3. Best-effort: aggregate hits + warnings.
        let mut hits = Vec::new();
        let mut warnings = Vec::new();
        for (module, res) in results {
            match res {
                Ok(items) => hits.extend(items),
                Err(e) => warnings.push(SearchWarning {
                    module: module.to_string(),
                    message: e.message(),
                }),
            }
        }

        // If every provider failed -> error. We pick the last warning's message
        // to surface root cause, but include the count for context.
        if hits.is_empty() && !warnings.is_empty() {
            let summary = warnings
                .iter()
                .map(|w| format!("{}: {}", w.module, w.message))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(AgentError::Other(format!(
                "all {} search providers failed: {}",
                warnings.len(),
                summary
            )));
        }

        // 4. Global `since` filter (per-module ts in window or None).
        if let Some(since) = q.since {
            hits.retain(|h| h.ts.is_none_or(|ts| ts >= since));
        }

        // 5. Sort by ts desc (None sorts last). Stable order preserves registration
        // order among ties, so identical timestamps don't shuffle.
        hits.sort_by(|a, b| match (a.ts, b.ts) {
            (Some(x), Some(y)) => y.cmp(&x),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        });

        // 6. Global limit.
        if hits.len() > global_limit {
            hits.truncate(global_limit);
        }

        Ok(SearchOutcome { hits, warnings })
    }
}

impl Default for SearchRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Build a case-insensitive GLOB substring pattern from a token.
///
/// Returns `None` for tokens containing GLOB metacharacters (`*`, `?`, `[`).
/// Callers should treat `None` as "token can't be safely turned into GLOB;
/// skip this token to avoid injection". This is the conservative path:
/// user-supplied tokens are NEVER wrapped into a GLOB that would match
/// arbitrary text.
pub fn glob_substring(token: &str) -> Option<String> {
    if token.is_empty() {
        return None;
    }
    if token.contains(['*', '?', '[', ']']) {
        return None;
    }
    Some(format!("*{}*", token.to_ascii_lowercase()))
}

/// Per-module result cap applied by every provider
/// ([S004](../docs/adr/S004-execution-model.md)).
///
/// One definition, because it used to be six copies of
/// `const SEARCH_PER_MODULE_CAP: usize = 50` plus a bare literal in the mail
/// provider — six places to change for a policy the aggregator owns.
pub const PER_MODULE_CAP: usize = 50;

/// The provider-supplied half of a hit: everything a module knows, with none of
/// the cross-module bookkeeping.
///
/// Providers fill this instead of a `Hit`. `module`, `kind` and `stale` are
/// supplied by [`LocalSearchSpec`] / [`LocalSearch`] on the way out, so a new
/// field of that kind costs one place rather than one per provider — the F020
/// change (`stale`) had to touch seven.
///
/// (`stale` itself stays explicit in [`Hit`] with no `Default`: F020 chose
/// compile failure over silently-wrong providers, and that reasoning still
/// holds. Providers simply no longer each spell it out.)
#[derive(Debug, Clone)]
pub struct HitDraft {
    pub account: Option<String>,
    pub id: String,
    pub title: String,
    pub snippet: String,
    pub url: Option<String>,
    pub ts: Option<DateTime<Utc>>,
}

/// How a local module searches: given its account and a query, box a future.
///
/// Declared as a higher-ranked fn pointer rather than a generic `F: Fn`, so one
/// definition serves every account type. Without the explicit `for<'a, 'b>` the
/// compiler infers two unrelated lifetimes and rejects the returned future.
pub type LocalSearchFn<A> =
    for<'a> fn(
        &'a A,
        &'a SearchQuery,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Hit>>> + Send + 'a>>;

/// A [`Searchable`] adapter for one local SQLite account.
///
/// The three SQL-backed modules (note / todo / bookmark) each used to declare
/// their own `XSearchProvider` struct, a `new`, and a `Searchable` impl whose
/// body was the same four lines: reject an empty query, then delegate to that
/// module's `search_for_search`. Only the module id and the account type varied,
/// so those are constructor arguments now.
pub struct LocalSearchProvider<A> {
    module: &'static str,
    account: A,
    search: LocalSearchFn<A>,
}

impl<A> LocalSearchProvider<A> {
    /// Build a provider for one account of `module`.
    pub fn new(module: &'static str, account: A, search: LocalSearchFn<A>) -> Self {
        Self {
            module,
            account,
            search,
        }
    }
}

#[async_trait]
impl<A: Send + Sync> Searchable for LocalSearchProvider<A> {
    fn module_name(&self) -> &'static str {
        self.module
    }

    async fn search(&self, q: &SearchQuery, _cfg: &Config) -> Result<Vec<Hit>> {
        // Every local provider refuses an empty query rather than running a
        // match-everything scan; kept in one place so it cannot be forgotten.
        if q.raw.trim().is_empty() {
            return Ok(Vec::new());
        }
        (self.search)(&self.account, q).await
    }
}

/// Declarative description of one module's local SQLite search.
///
/// This is the whole interface a SQL-backed provider supplies: where to look,
/// which columns match, how to order. The matching itself (tokenising, the
/// GLOB predicate, the metacharacter guard, the cap) lives in
/// [`LocalSearch::run`] so it cannot drift per module.
#[derive(Debug, Clone, Copy)]
pub struct LocalSearchSpec {
    /// `module` stamped onto every hit; also the `--module` filter key.
    pub module: &'static str,
    /// `kind` stamped onto every hit.
    pub kind: &'static str,
    /// `SELECT` list, verbatim.
    pub select: &'static str,
    /// `FROM` clause including any joins, verbatim.
    pub from: &'static str,
    /// Columns matched with `lower(col) GLOB ?`, OR'd across tokens and columns.
    pub columns: &'static [&'static str],
    /// `ORDER BY` body, verbatim.
    pub order_by: &'static str,
    /// Optional `GROUP BY` body (bookmark joins its tag table and needs one).
    pub group_by: Option<&'static str>,
    /// Optional dedup identity column, used when one physical entity can appear
    /// as several rows (a mail filed in two folders, a message left behind by a
    /// pre-canonicalisation cache). Rows repeating an already-seen non-empty
    /// value are dropped; empty values never merge, because two distinct
    /// entities may both lack the field.
    ///
    /// Dedup happens **after** the cap is applied, matching the reader's view
    /// the cache already served ([M008](../docs/adr/M008-mail-folder-key-canonicalization.md)):
    /// the alternative would let one duplicated message crowd out a distinct
    /// one.
    pub dedup_by: Option<&'static str>,
}

/// Run a local SQLite search described by a [`LocalSearchSpec`].
///
/// Implements the whole per-module contract once
/// ([S003](../docs/adr/S003-query-semantics.md) token semantics,
/// [R008](../docs/adr/R008-sql-glob-not-like.md) GLOB-not-LIKE,
/// [S004](../docs/adr/S004-execution-model.md) cap):
///
/// 1. tokens come from the query; a token carrying GLOB metacharacters is
///    dropped rather than sanitised, so a user can never widen the match;
/// 2. no usable token → no rows, without touching the database;
/// 3. `LIMIT` is the per-call `limit` or [`PER_MODULE_CAP`];
/// 4. each row is turned into a [`HitDraft`] by the caller's closure, and the
///    module/kind/staleness bookkeeping is filled in here.
///
/// `stale` is always `false`: the local store **is** the source of truth for
/// every provider that uses this. The one module that can be behind (`cal`)
/// serves an in-memory snapshot and does not go through this path
/// ([F020](../docs/adr/F020-hit-staleness.md)).
pub struct LocalSearch;

impl LocalSearch {
    /// Build the `WHERE` fragment and its bind list for `q` over `columns`.
    ///
    /// Exposed because the token/GLOB contract
    /// ([S003](../docs/adr/S003-query-semantics.md)) is worth asserting directly,
    /// not only through a table: a test that re-implements this predicate proves
    /// nothing about the predicate that ships.
    ///
    /// The metacharacter guard lives **here**, not in a caller: a token
    /// containing `* ? [ ]` is dropped rather than escaped, so no caller can
    /// accidentally hand a wildcard to `GLOB` and widen the match.
    ///
    /// Returns `None` when no token survives the guard — callers must treat that
    /// as "no rows" without querying.
    pub fn where_clause(columns: &[&str], tokens: &[&str]) -> Option<(String, Vec<String>)> {
        let mut params: Vec<String> = Vec::new();
        let mut conds: Vec<String> = Vec::new();
        for token in tokens {
            let Some(pattern) = glob_substring(token) else {
                continue;
            };
            for col in columns {
                params.push(pattern.clone());
                let idx = params.len();
                conds.push(format!("lower({col}) GLOB ?{idx}"));
            }
        }
        if conds.is_empty() {
            return None;
        }
        Some((conds.join(" OR "), params))
    }

    /// Execute `spec` against `pool` under `q`, mapping rows with `map`.
    pub async fn run<F>(
        pool: &sqlx::SqlitePool,
        spec: &LocalSearchSpec,
        q: &SearchQuery,
        map: F,
    ) -> Result<Vec<Hit>>
    where
        F: Fn(&sqlx::sqlite::SqliteRow) -> Option<HitDraft>,
    {
        // 1. Tokenise, dropping anything that cannot safely become a GLOB.
        let tokens: Vec<&str> = q
            .tokens()
            .into_iter()
            .filter(|t| glob_substring(t).is_some())
            .collect();
        let Some((where_clause, params)) = Self::where_clause(spec.columns, &tokens) else {
            return Ok(Vec::new());
        };

        // 3. Cap. The value is inlined rather than bound: sqlx does not accept a
        //    placeholder in LIMIT across every backend this runs on.
        let cap = q.limit.unwrap_or(PER_MODULE_CAP);
        let mut sql = format!(
            "SELECT {} FROM {} WHERE {}",
            spec.select, spec.from, where_clause
        );
        if let Some(group_by) = spec.group_by {
            sql.push_str(&format!(" GROUP BY {group_by}"));
        }
        sql.push_str(&format!(" ORDER BY {} LIMIT {cap}", spec.order_by));

        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for p in &params {
            query = query.bind(p);
        }
        let rows = query.fetch_all(pool).await?;

        // 4. Project. The closure owns only what it alone knows (identity,
        //    title, snippet, time); the bookkeeping is applied here.
        let mut hits = Vec::with_capacity(rows.len());
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for row in &rows {
            let Some(draft) = map(row) else { continue };
            if let Some(column) = spec.dedup_by {
                let key: Option<String> = row.try_get(column).ok();
                // Only a non-empty value identifies a row; a missing/blank one
                // is a distinct entity, not a duplicate of the previous blank.
                if let Some(key) = key.filter(|k| !k.trim().is_empty())
                    && !seen.insert(key)
                {
                    continue;
                }
            }
            hits.push(Hit {
                module: spec.module,
                account: draft.account,
                id: draft.id,
                title: draft.title,
                snippet: draft.snippet,
                url: draft.url,
                ts: draft.ts,
                kind: spec.kind,
                stale: false,
            });
        }
        Ok(hits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_query_tokens_splits_whitespace() {
        let q = SearchQuery::new("rust  cli   timeline");
        assert_eq!(q.tokens(), vec!["rust", "cli", "timeline"]);
    }

    #[test]
    fn search_query_tokens_skips_empty() {
        let q = SearchQuery::new("  rust  ");
        assert_eq!(q.tokens(), vec!["rust"]);
    }

    #[test]
    fn glob_substring_lowercases_and_wraps() {
        assert_eq!(glob_substring("Rust").as_deref(), Some("*rust*"));
        assert_eq!(glob_substring("cli").as_deref(), Some("*cli*"));
    }

    #[test]
    fn glob_substring_rejects_glob_metachars() {
        // Conservative: user tokens must never be wrapped into a wildcard
        // GLOB. Reject *, ?, [, ] to avoid injection.
        assert!(glob_substring("*").is_none());
        assert!(glob_substring("a?b").is_none());
        assert!(glob_substring("[abc]").is_none());
        assert!(glob_substring("").is_none());
    }

    #[test]
    fn where_clause_emits_one_placeholder_per_column() {
        let (sql, params) = LocalSearch::where_clause(&["title"], &["Rust", "CLI"]).unwrap();
        assert_eq!(sql, "lower(title) GLOB ?1 OR lower(title) GLOB ?2");
        assert_eq!(params, vec!["*rust*", "*cli*"]);
    }

    #[test]
    fn where_clause_ors_every_column_for_each_token() {
        // title+content: two tokens -> four placeholders, OR'd flat.
        let (sql, params) = LocalSearch::where_clause(&["title", "content"], &["a"]).unwrap();
        assert_eq!(sql, "lower(title) GLOB ?1 OR lower(content) GLOB ?2");
        assert_eq!(params, vec!["*a*", "*a*"]);
    }

    #[test]
    fn where_clause_returns_none_without_tokens() {
        // No usable token means no rows, without touching the database.
        assert!(LocalSearch::where_clause(&["title"], &[]).is_none());
    }

    #[test]
    fn where_clause_drops_metacharacter_tokens() {
        // A wildcard token is never handed to GLOB — the guard is inside the
        // builder, so no caller can bypass it.
        assert!(LocalSearch::where_clause(&["title"], &["*"]).is_none());
        assert!(LocalSearch::where_clause(&["title"], &["a?b"]).is_none());
        // A usable token next to an unusable one still yields a predicate for
        // the usable one only.
        let (sql, params) = LocalSearch::where_clause(&["title"], &["ok", "*"]).unwrap();
        assert_eq!(sql, "lower(title) GLOB ?1");
        assert_eq!(params, vec!["*ok*"]);
    }

    // ---- LocalSearch: cap, projection and dedup ----

    fn local_spec(dedup_by: Option<&'static str>) -> LocalSearchSpec {
        LocalSearchSpec {
            module: "t",
            kind: "thing",
            select: "id, title, ident",
            from: "things",
            columns: &["title"],
            order_by: "id ASC",
            group_by: None,
            dedup_by,
        }
    }

    async fn local_pool(rows: &[(&str, &str, &str)]) -> sqlx::SqlitePool {
        let opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(":memory:")
            .create_if_missing(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE things (id TEXT, title TEXT, ident TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        for (id, title, ident) in rows {
            sqlx::query("INSERT INTO things (id, title, ident) VALUES (?, ?, ?)")
                .bind(id)
                .bind(title)
                .bind(ident)
                .execute(&pool)
                .await
                .unwrap();
        }
        pool
    }

    fn map_row(r: &sqlx::sqlite::SqliteRow) -> Option<HitDraft> {
        Some(HitDraft {
            account: None,
            id: r.get("id"),
            title: r.get("title"),
            snippet: String::new(),
            url: None,
            ts: None,
        })
    }

    #[tokio::test]
    async fn local_search_stamps_module_kind_and_never_stale() {
        let pool = local_pool(&[("a", "match", "x")]).await;
        let hits = LocalSearch::run(
            &pool,
            &local_spec(None),
            &SearchQuery::new("match"),
            map_row,
        )
        .await
        .unwrap();
        assert_eq!(hits.len(), 1);
        // Bookkeeping the provider no longer spells out per module.
        assert_eq!(hits[0].module, "t");
        assert_eq!(hits[0].kind, "thing");
        assert!(!hits[0].stale, "local store is the source of truth (F020)");
    }

    #[tokio::test]
    async fn local_search_applies_per_module_cap() {
        let rows: Vec<(String, String, String)> = (0..PER_MODULE_CAP + 10)
            .map(|i| (format!("id{i:03}"), "match".to_string(), "x".to_string()))
            .collect();
        let borrowed: Vec<(&str, &str, &str)> = rows
            .iter()
            .map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_str()))
            .collect();
        let pool = local_pool(&borrowed).await;
        let hits = LocalSearch::run(
            &pool,
            &local_spec(None),
            &SearchQuery::new("match"),
            map_row,
        )
        .await
        .unwrap();
        assert_eq!(hits.len(), PER_MODULE_CAP, "cap comes from the aggregator");
    }

    #[tokio::test]
    async fn local_search_per_call_limit_overrides_the_cap() {
        let pool = local_pool(&[
            ("a", "match", "x"),
            ("b", "match", "y"),
            ("c", "match", "z"),
        ])
        .await;
        let mut q = SearchQuery::new("match");
        q.limit = Some(2);
        let hits = LocalSearch::run(&pool, &local_spec(None), &q, map_row)
            .await
            .unwrap();
        assert_eq!(hits.len(), 2);
    }

    #[tokio::test]
    async fn local_search_dedups_by_identity_column() {
        // One physical mail, two folder placements: one hit for a reader.
        let pool = local_pool(&[
            ("a", "match", "msg-1"),
            ("b", "match", "msg-1"),
            ("c", "match", "msg-2"),
        ])
        .await;
        let hits = LocalSearch::run(
            &pool,
            &local_spec(Some("ident")),
            &SearchQuery::new("match"),
            map_row,
        )
        .await
        .unwrap();
        assert_eq!(hits.len(), 2, "the repeated identity is dropped once");
    }

    #[tokio::test]
    async fn local_search_never_merges_blank_identities() {
        // Two distinct entities may both lack the field; neither is a duplicate.
        let pool = local_pool(&[("a", "match", ""), ("b", "match", "")]).await;
        let hits = LocalSearch::run(
            &pool,
            &local_spec(Some("ident")),
            &SearchQuery::new("match"),
            map_row,
        )
        .await
        .unwrap();
        assert_eq!(hits.len(), 2);
    }

    #[tokio::test]
    async fn local_search_with_no_usable_token_skips_the_database() {
        // A dropped table proves the query never ran.
        let pool = local_pool(&[]).await;
        sqlx::query("DROP TABLE things")
            .execute(&pool)
            .await
            .unwrap();
        let hits = LocalSearch::run(&pool, &local_spec(None), &SearchQuery::new("  "), map_row)
            .await
            .unwrap();
        assert!(hits.is_empty());
    }

    /// Provider that returns Ok with a fixed list of hits, used to verify
    /// the aggregator's fan-out + cap path.
    struct FixedProvider {
        module: &'static str,
        hits: Vec<Hit>,
    }
    #[async_trait]
    impl Searchable for FixedProvider {
        fn module_name(&self) -> &'static str {
            self.module
        }
        async fn search(&self, _q: &SearchQuery, _cfg: &Config) -> Result<Vec<Hit>> {
            Ok(self.hits.clone())
        }
    }

    /// Provider that always errors.
    struct ErrorProvider {
        module: &'static str,
    }
    #[async_trait]
    impl Searchable for ErrorProvider {
        fn module_name(&self) -> &'static str {
            self.module
        }
        async fn search(&self, _q: &SearchQuery, _cfg: &Config) -> Result<Vec<Hit>> {
            Err(AgentError::Network("boom".into()))
        }
    }

    fn hit(module: &'static str, id: &str, ts_secs: i64) -> Hit {
        Hit {
            module,
            account: None,
            id: id.to_string(),
            title: format!("title-{id}"),
            snippet: String::new(),
            url: None,
            ts: DateTime::<Utc>::from_timestamp(ts_secs, 0),
            kind: "item",
            stale: false,
        }
    }

    #[tokio::test]
    async fn registry_empty_query_is_invalid() {
        let mut reg = SearchRegistry::new();
        reg.register(Arc::new(FixedProvider {
            module: "note",
            hits: vec![],
        }));
        let cfg = Config::default();
        let err = reg
            .query(&SearchQuery::new("   "), &cfg, &[], 20)
            .await
            .unwrap_err();
        assert_eq!(err.type_name(), "InvalidArgument");
    }

    #[tokio::test]
    async fn registry_empty_when_filter_excludes_everything() {
        let mut reg = SearchRegistry::new();
        reg.register(Arc::new(FixedProvider {
            module: "note",
            hits: vec![hit("note", "n1", 100)],
        }));
        let cfg = Config::default();
        let out = reg
            .query(&SearchQuery::new("rust"), &cfg, &["todo".to_string()], 20)
            .await
            .unwrap();
        assert!(out.hits.is_empty());
        assert!(out.warnings.is_empty());
    }

    #[tokio::test]
    async fn registry_fans_out_and_merges() {
        let mut reg = SearchRegistry::new();
        reg.register(Arc::new(FixedProvider {
            module: "note",
            hits: vec![hit("note", "n1", 200), hit("note", "n2", 100)],
        }));
        reg.register(Arc::new(FixedProvider {
            module: "todo",
            hits: vec![hit("todo", "t1", 300)],
        }));
        let cfg = Config::default();
        let out = reg
            .query(&SearchQuery::new("rust"), &cfg, &[], 20)
            .await
            .unwrap();
        assert_eq!(out.hits.len(), 3);
        // Sorted ts desc: 300, 200, 100.
        assert_eq!(out.hits[0].id, "t1");
        assert_eq!(out.hits[1].id, "n1");
        assert_eq!(out.hits[2].id, "n2");
        assert!(out.warnings.is_empty());
    }

    #[tokio::test]
    async fn registry_caps_global_limit_after_merge() {
        let mut reg = SearchRegistry::new();
        let hits: Vec<Hit> = (0..10)
            .map(|i| hit("note", &format!("n{i}"), 100 + i as i64))
            .collect();
        reg.register(Arc::new(FixedProvider {
            module: "note",
            hits,
        }));
        let cfg = Config::default();
        let out = reg
            .query(&SearchQuery::new("x"), &cfg, &[], 3)
            .await
            .unwrap();
        assert_eq!(out.hits.len(), 3);
        // 109 (newest) comes first.
        assert_eq!(out.hits[0].id, "n9");
    }

    #[tokio::test]
    async fn registry_best_effort_partial_failure() {
        let mut reg = SearchRegistry::new();
        reg.register(Arc::new(FixedProvider {
            module: "note",
            hits: vec![hit("note", "n1", 100)],
        }));
        reg.register(Arc::new(ErrorProvider { module: "todo" }));
        let cfg = Config::default();
        let out = reg
            .query(&SearchQuery::new("x"), &cfg, &[], 20)
            .await
            .unwrap();
        // The successful module's hit is preserved; the failing module's
        // error is captured as a warning (not bubbled up).
        assert_eq!(out.hits.len(), 1);
        assert_eq!(out.warnings.len(), 1);
        assert_eq!(out.warnings[0].module, "todo");
        assert!(out.warnings[0].message.contains("boom"));
    }

    #[tokio::test]
    async fn registry_total_failure_returns_error() {
        let mut reg = SearchRegistry::new();
        reg.register(Arc::new(ErrorProvider { module: "note" }));
        reg.register(Arc::new(ErrorProvider { module: "todo" }));
        let cfg = Config::default();
        let err = reg
            .query(&SearchQuery::new("x"), &cfg, &[], 20)
            .await
            .unwrap_err();
        // When every module fails, surface an `Other` with module summary.
        assert_eq!(err.type_name(), "Other");
        assert!(err.message().contains("note"));
        assert!(err.message().contains("todo"));
    }

    #[tokio::test]
    async fn registry_since_filter_drops_out_of_window() {
        let mut reg = SearchRegistry::new();
        reg.register(Arc::new(FixedProvider {
            module: "note",
            hits: vec![hit("note", "old", 100), hit("note", "new", 500)],
        }));
        let cfg = Config::default();
        let mut q = SearchQuery::new("x");
        q.since = DateTime::<Utc>::from_timestamp(200, 0);
        let out = reg.query(&q, &cfg, &[], 20).await.unwrap();
        assert_eq!(out.hits.len(), 1);
        assert_eq!(out.hits[0].id, "new");
    }

    #[tokio::test]
    async fn registry_filter_by_module_subset() {
        let mut reg = SearchRegistry::new();
        reg.register(Arc::new(FixedProvider {
            module: "note",
            hits: vec![hit("note", "n1", 100)],
        }));
        reg.register(Arc::new(FixedProvider {
            module: "todo",
            hits: vec![hit("todo", "t1", 200)],
        }));
        let cfg = Config::default();
        let out = reg
            .query(&SearchQuery::new("x"), &cfg, &["note".to_string()], 20)
            .await
            .unwrap();
        assert_eq!(out.hits.len(), 1);
        assert_eq!(out.hits[0].module, "note");
    }

    #[test]
    fn registry_modules_lists_in_order() {
        let mut reg = SearchRegistry::new();
        reg.register(Arc::new(FixedProvider {
            module: "note",
            hits: vec![],
        }));
        reg.register(Arc::new(FixedProvider {
            module: "todo",
            hits: vec![],
        }));
        assert_eq!(reg.modules(), vec!["note", "todo"]);
    }
}
