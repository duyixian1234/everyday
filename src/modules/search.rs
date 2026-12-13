//! `search` module: cross-module unified search aggregator.
//!
//! Phase 11 ([S001-S006](../../docs/adr/S001-search-architecture.md)).
//! CLI:
//! - `everyday search "<query>" [--module a,b,c] [--since 7d] [--limit N] [--json]`
//!
//! Implementation: build a [`SearchRegistry`] from the configured accounts,
//! call its `query`, and render the result. Module-level warnings (one
//! per failed provider) surface via stderr (text) or a structured
//! `_warning` line (`--json`) — consistent with the ops-log style
//! ([R001](../../docs/adr/R001-thread-local-json-mode.md)).

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::config::Config;
use crate::error::{AgentError, Result};
use crate::modules::bookmark::local as bookmark_local;
use crate::modules::note::local as note_local;
use crate::modules::timeline::parse_source_list;
use crate::modules::todo::local as todo_local;
use crate::modules::{Executor, calendar, email, rss_items};
use crate::output::Output;
use crate::search::{Hit, LocalSearchProvider, SearchOutcome, SearchQuery, SearchRegistry};
use crate::util::datetime::parse_since;

/// Default per-module hard cap (matches what each provider uses
/// internally). The aggregator's hard cap, [DEFAULT_GLOBAL_LIMIT], is
/// applied to the merged result.
const DEFAULT_GLOBAL_LIMIT: usize = 20;

/// Modules searchable (mail joined in v1.1, see ADR S007 — it queries the
/// local envelope cache rather than IMAP `SEARCH`).
/// See [S005](../../docs/adr/S005-time-semantics-scope.md).
///
/// `memory` was a member until v0.21.0 removed that module
/// ([K006](../../docs/adr/K006-remove-memory-module.md)).
pub const SEARCHABLE_MODULES: &[&str] = &["note", "todo", "bookmark", "rss", "cal", "mail"];

pub struct SearchModule {
    config: Arc<Config>,
}

impl SearchModule {
    pub fn new(config: Arc<Config>) -> Self {
        Self { config }
    }
}

// ============ service layer (P1 wiring, [F012](../../docs/adr/F012-architecture-deepening-phase.md)) ============

/// Search service trait: domain method, no `Output` in sight (P1).
///
/// `ConfigSearchBackend` builds the [`SearchRegistry`] from config and runs the
/// query; `testkit::MockSearchBackend` (tests) returns fixed data. `dispatch`
/// is the only place that maps CLI args → service call → `Output`.
#[async_trait]
pub trait SearchBackend: Send + Sync {
    /// Run a unified search against the registered providers.
    async fn query(
        &self,
        q: &SearchQuery,
        module_filter: &[String],
        global_limit: usize,
    ) -> Result<SearchOutcome>;
}

/// Real backend: holds the full `Config` (search is a cross-module
/// orchestrator, [F012 P2b](../../docs/adr/F012-architecture-deepening-phase.md)).
pub struct ConfigSearchBackend {
    config: Arc<Config>,
}

impl ConfigSearchBackend {
    /// Build the [`SearchRegistry`] for the current config.
    ///
    /// One provider per local account of note/todo/bookmark (local-only since
    /// v0.13.0, [R019](../../docs/adr/R019-remove-notion-provider.md)).
    /// RSS has no account concept, so a single `RssSearchProvider` is added
    /// when at least one feed is configured.
    pub fn build_registry(&self) -> SearchRegistry {
        let mut reg = SearchRegistry::new();

        // The three SQL-backed modules register through one adapter; only the
        // module id, the account and the entry point differ.
        for acc in &self.config.note.accounts {
            reg.register(Arc::new(LocalSearchProvider::new(
                "note",
                acc.clone(),
                note_local::search_for_search_boxed,
            )));
        }
        for acc in &self.config.todo.accounts {
            reg.register(Arc::new(LocalSearchProvider::new(
                "todo",
                acc.clone(),
                todo_local::search_for_search_boxed,
            )));
        }
        for acc in &self.config.bookmark.accounts {
            reg.register(Arc::new(LocalSearchProvider::new(
                "bookmark",
                acc.clone(),
                bookmark_local::search_for_search_boxed,
            )));
        }
        for acc in &self.config.calendar.accounts {
            reg.register(Arc::new(calendar::CalSearchProvider::new(
                acc.clone(),
                acc.ignore_calendars.clone(),
            )));
        }
        if !self.config.rss.feeds.is_empty() {
            reg.register(Arc::new(rss_items::RssSearchProvider::new()));
        }
        if !self.config.mail.accounts.is_empty() {
            // Single global provider: scans the whole envelope cache across
            // all accounts (local-first, see ADR S007).
            reg.register(Arc::new(email::MailSearchProvider::new()));
        }
        reg
    }
}

#[async_trait]
impl SearchBackend for ConfigSearchBackend {
    async fn query(
        &self,
        q: &SearchQuery,
        module_filter: &[String],
        global_limit: usize,
    ) -> Result<SearchOutcome> {
        let registry = self.build_registry();
        registry
            .query(q, &self.config, module_filter, global_limit)
            .await
    }
}

/// Build the search backend for the current config.
pub fn for_config(config: &Arc<Config>) -> Box<dyn SearchBackend> {
    Box::new(ConfigSearchBackend {
        config: config.clone(),
    })
}

#[async_trait]
impl Executor for SearchModule {
    fn description(&self) -> &'static str {
        "Cross-module unified search: query note / todo / bookmark / rss / cal / mail in one shot."
    }

    fn module_arg_spec(&self) -> crate::modules::ModuleArgSpec {
        use crate::modules::{ActionArgSpec, ArgSpec, ModuleArgSpec, Positional};
        static QUERY_ARGS: &[ArgSpec] = &[
            flag!(
                "module",
                "模块过滤：note,todo,bookmark,rss,cal,mail（逗号分隔）"
            ),
            flag!("since", "相对起点：YYYY-MM-DD 或 30m/2h/1d/7d"),
            flag!("limit", "全局条数上限（默认 20）"),
        ];
        static ACTIONS: &[ActionArgSpec] = &[cli_action!(
            "query",
            "跨模块统一搜索",
            "everyday search \"<query>\" [--module a,b,c] [--since 7d] [--limit N]",
            QUERY_ARGS,
            Positional::OptionalSingle
        )];
        ModuleArgSpec {
            name: "search",
            description: self.description(),
            actions: ACTIONS,
        }
    }

    async fn execute(
        &self,
        action: &str,
        args: &crate::util::args::ParsedArgs,
        _ctx: &crate::shared::request_context::RequestContext,
    ) -> Result<Output> {
        // search has only one action; the default positional arg carries
        // the query string.
        let backend = for_config(&self.config);
        dispatch(&*backend, action, args).await
    }
}

/// CLI dispatch: parse args → call the [`SearchBackend`] service method →
/// render to `Output` (P1 wiring, [F012](../../docs/adr/F012-architecture-deepening-phase.md)).
///
/// This is the only function in the search module that touches `Output`;
/// service methods are output-free and directly testable via
/// [`testkit::MockSearchBackend`].
async fn dispatch(
    backend: &dyn SearchBackend,
    action: &str,
    args: &crate::util::args::ParsedArgs,
) -> Result<Output> {
    let positional = args.positional();
    let flags = args.flags();
    let json_mode = crate::util::json_mode::is_json();

    match action {
        "" | "query" => {
            // The query string: positional[0] or an explicit --query flag.
            let query = flags
                .get("query")
                .cloned()
                .or_else(|| positional.first().cloned())
                .ok_or_else(|| {
                    AgentError::InvalidArgument(
                        "search requires a query string (positional arg or --query Q)".into(),
                    )
                })?;

            let mut sq = SearchQuery::new(query);
            if let Some(s) = flags.get("since") {
                sq.since = Some(parse_since(s)?);
            }
            if let Some(limit_str) = flags.get("limit") {
                let parsed: usize = limit_str.parse().map_err(|_| {
                    AgentError::InvalidArgument(format!(
                        "invalid --limit '{limit_str}', expected non-negative integer"
                    ))
                })?;
                sq.limit = Some(parsed);
            }

            // --module allow-list (validated against v1 search scope).
            let module_filter = parse_source_list(flags.get("module"), SEARCHABLE_MODULES)?;

            // Global limit: --limit overrides default; but --limit also
            // applies to per-module in sq.limit. The aggregator expects the
            // global limit as a separate argument (see SearchRegistry::query).
            let global_limit = sq.limit.unwrap_or(DEFAULT_GLOBAL_LIMIT);

            let outcome = backend.query(&sq, &module_filter, global_limit).await?;
            render_search(&outcome, &sq, json_mode)
        }
        other => Err(AgentError::UnknownAction(format!("search {other}"))),
    }
}

/// Render a `SearchOutcome` to the appropriate `Output` variant.
///
/// Text mode: a header line + a table (one row per hit).
/// `--json` mode: a flat JSON array of hit objects, identical in shape to
/// `Hit`'s `Serialize` impl. Warnings, if any, are emitted as `warn!`
/// tracing events (per [R001](../../docs/adr/R001-thread-local-json-mode.md)
/// — `--json` keeps stderr structured; the layer renders `_warning` shapes).
/// The columns `search` renders as text, and the JSON keys of one hit.
///
/// JSON is spelled from `Hit`'s own `Serialize` rather than re-listing the nine
/// fields by hand — the two used to be maintained separately, so adding a field
/// to `Hit` silently omitted it from `--json`.
///
/// One caveat keeps `ts` explicit: `Hit.ts` serialises through chrono as
/// `...Z`, while this command has always emitted `...+00:00`. The `ts` override
/// below preserves the existing wire format.
fn hit_to_json(h: &Hit) -> Value {
    let mut v = serde_json::to_value(h).unwrap_or(Value::Null);
    if let Some(obj) = v.as_object_mut() {
        obj.insert(
            "ts".to_string(),
            match h.ts {
                Some(t) => Value::String(t.to_rfc3339()),
                None => Value::Null,
            },
        );
    }
    v
}

/// Text-mode columns, in display order.
const HIT_COLUMNS: &[&str] = &["module", "account", "id", "title", "snippet", "ts"];

/// Render a `Hit` as a text row matching [`HIT_COLUMNS`].
fn hit_to_row(h: &Hit) -> Vec<String> {
    vec![
        h.module.to_string(),
        h.account.clone().unwrap_or_default(),
        h.id.clone(),
        h.title.clone(),
        h.snippet.clone(),
        h.ts.map(|t| t.to_rfc3339()).unwrap_or_default(),
    ]
}

fn render_search(outcome: &SearchOutcome, q: &SearchQuery, json_mode: bool) -> Result<Output> {
    // Surface warnings to stderr (both modes); in --json mode the
    // structured shape is preserved by keeping them off stdout. The layer
    // renders `{"_warning": "search_provider_failed", ...}` in JSON mode and
    // the `warning: ...` line in text mode, both from this single event
    // (serde_json escapes `message` correctly — no quote-munging needed).
    for w in &outcome.warnings {
        tracing::warn!(
            target: "everyday",
            _warning = "search_provider_failed",
            module = %w.module,
            message = %w.message,
            warning_text = %format!("warning: search provider '{}' failed: {}", w.module, w.message),
        );
    }

    if json_mode {
        let arr: Vec<Value> = outcome.hits.iter().map(hit_to_json).collect();
        Ok(Output::Json(Value::Array(arr)))
    } else {
        if outcome.hits.is_empty() {
            // Empty result, exit 0 (consistent with timeline's empty
            // result behavior; see [S004](../../docs/adr/S004-execution-model.md)).
            return Ok(Output::text(format!("no hits for \"{}\"", q.raw)));
        }
        let headers: Vec<String> = HIT_COLUMNS.iter().map(|c| c.to_string()).collect();
        let rows: Vec<Vec<String>> = outcome.hits.iter().map(hit_to_row).collect();
        Ok(Output::records(headers, rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build ParsedArgs from argv for a test, mirroring what the dispatcher
    /// would hand xecute.
    fn parsed(argv: &[&str]) -> crate::util::args::ParsedArgs {
        crate::util::args::ParsedArgs::from_argv(argv, &[])
    }

    /// An empty config registers no providers at all.
    ///
    /// Until v0.21.0 this asserted the opposite: `memory` was the only
    /// unconditionally-registered provider, so the registry was never empty
    /// under a default config ([K006](../../docs/adr/K006-remove-memory-module.md)).
    /// Now every provider is account- or feed-bound, so an empty config yields
    /// an empty registry — and `query` must handle that (a query with no
    /// providers returns no hits, not an error).
    #[test]
    fn build_registry_empty_config_has_no_providers() {
        let cfg = Arc::new(Config::default());
        let backend = ConfigSearchBackend { config: cfg };
        let reg = backend.build_registry();
        let mods = reg.modules();
        assert!(mods.is_empty(), "empty config yielded providers: {mods:?}");
    }

    /// A query against an empty registry returns zero hits rather than erroring:
    /// "no providers ran" must not be confused with "every provider failed".
    #[tokio::test]
    async fn query_with_no_providers_returns_no_hits() {
        let cfg = Config::default();
        let reg = SearchRegistry::new();
        let outcome = reg
            .query(&SearchQuery::new("anything"), &cfg, &[], 20)
            .await
            .expect("an empty registry is not an error");
        assert!(outcome.hits.is_empty());
        assert!(outcome.warnings.is_empty());
    }

    /// A configured local note account yields one note provider.
    #[test]
    fn build_registry_registers_local_providers() {
        let mut cfg = Config::default();
        cfg.note.accounts.push(crate::config::NoteAccount {
            name: "personal".into(),
            provider: "local".into(),
            default_page_id: None,
            db_path: None,
        });
        cfg.todo.accounts.push(crate::config::TodoAccount {
            name: "work".into(),
            provider: "local".into(),
            db_path: None,
        });
        let backend = ConfigSearchBackend {
            config: Arc::new(cfg),
        };
        let reg = backend.build_registry();
        let mods = reg.modules();
        assert!(mods.contains(&"note"));
        assert!(mods.contains(&"todo"));
    }

    /// RSS provider is registered when at least one feed is configured.
    #[test]
    fn build_registry_registers_rss_only_when_feeds_exist() {
        let mut cfg = Config::default();
        // Empty feeds list: no rss provider.
        let backend = ConfigSearchBackend {
            config: Arc::new(cfg.clone()),
        };
        let reg = backend.build_registry();
        assert!(!reg.modules().contains(&"rss"));

        // With one feed: rss provider appears.
        cfg.rss.feeds.push(crate::config::RssFeed {
            name: "hn".into(),
            url: "https://hnrss.org/frontpage".into(),
            category: None,
        });
        let backend = ConfigSearchBackend {
            config: Arc::new(cfg),
        };
        let reg = backend.build_registry();
        assert!(reg.modules().contains(&"rss"));
    }

    /// Mail provider is registered (single global instance) when at least one
    /// mail account is configured.
    #[test]
    fn build_registry_registers_mail_when_accounts_exist() {
        let mut cfg = Config::default();
        cfg.mail.accounts.push(crate::config::MailAccount {
            name: "work".into(),
            imap_host: "imap.example.com".into(),
            imap_port: 993,
            smtp_host: "smtp.example.com".into(),
            smtp_port: 465,
            username: "me@example.com".into(),
            tls: true,
        });
        let backend = ConfigSearchBackend {
            config: Arc::new(cfg),
        };
        let reg = backend.build_registry();
        assert!(reg.modules().contains(&"mail"));
    }

    /// Module spec exposes a single `query` action.
    #[test]
    fn module_arg_spec_has_query_action() {
        let m = SearchModule::new(Arc::new(Config::default()));
        let spec = m.module_arg_spec();
        assert_eq!(spec.name, "search");
        assert_eq!(spec.actions.len(), 1);
        assert_eq!(spec.actions[0].name, "query");
    }

    // ============ P1 dispatch tests (Mock backend) ============

    /// Test-only in-memory backend for dispatch tests.
    pub(crate) mod testkit {
        use super::super::*;
        use std::sync::Mutex;

        #[derive(Default)]
        pub struct MockSearchBackend {
            pub outcome: SearchOutcome,
            /// Query string of the last `query` call.
            pub last_raw: Mutex<Option<String>>,
            /// Module filter of the last call.
            pub last_filter: Mutex<Option<Vec<String>>>,
        }

        #[async_trait]
        impl SearchBackend for MockSearchBackend {
            async fn query(
                &self,
                q: &SearchQuery,
                module_filter: &[String],
                _global_limit: usize,
            ) -> Result<SearchOutcome> {
                *self.last_raw.lock().unwrap() = Some(q.raw.clone());
                *self.last_filter.lock().unwrap() = Some(module_filter.to_vec());
                Ok(self.outcome.clone())
            }
        }
    }

    use testkit::MockSearchBackend;

    #[tokio::test]
    async fn dispatch_query_forwards_query_and_filter() {
        let mock = MockSearchBackend::default();
        let out = dispatch(
            &mock,
            "query",
            &parsed(&["rust cli", "--module", "note,todo"]),
        )
        .await
        .unwrap();
        assert_eq!(mock.last_raw.lock().unwrap().as_deref(), Some("rust cli"));
        assert_eq!(
            mock.last_filter.lock().unwrap().as_deref(),
            Some(["note".to_string(), "todo".to_string()].as_slice())
        );
        // Empty outcome → text "no hits" (exit 0).
        if let Output::Text(s) = out {
            assert!(s.contains("no hits"));
        } else {
            panic!("expected Text output");
        }
    }

    #[tokio::test]
    async fn dispatch_query_requires_query_string() {
        let mock = MockSearchBackend::default();
        let err = dispatch(&mock, "query", &parsed(&[])).await.unwrap_err();
        assert_eq!(err.type_name(), "InvalidArgument");
    }

    #[tokio::test]
    async fn dispatch_query_invalid_limit_errors() {
        let mock = MockSearchBackend::default();
        let err = dispatch(&mock, "query", &parsed(&["x", "--limit", "-1"]))
            .await
            .unwrap_err();
        assert_eq!(err.type_name(), "InvalidArgument");
    }

    #[tokio::test]
    async fn dispatch_query_invalid_module_errors() {
        let mock = MockSearchBackend::default();
        let err = dispatch(&mock, "query", &parsed(&["x", "--module", "bogus"]))
            .await
            .unwrap_err();
        assert_eq!(err.type_name(), "InvalidArgument");
    }

    #[tokio::test]
    async fn dispatch_unknown_action_errors() {
        let mock = MockSearchBackend::default();
        let err = dispatch(&mock, "bogus", &parsed(&["x"])).await.unwrap_err();
        assert_eq!(err.type_name(), "UnknownAction");
    }
}
