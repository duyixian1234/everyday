//! Note module: notes / knowledge-base management, local SQLite only
//! (Notion provider removed in v0.13.0 — [R019](../../../docs/adr/R019-remove-notion-provider.md)).
//!
//! Design goal: hide storage details and expose two high-level capabilities to the Agent:
//! **plain-text / Markdown append** and **simplified property operations**.
//!
//! Supported `action`s:
//! - `search`  search notes by title keyword
//! - `create`  create a note (with title and simplified properties)
//! - `read`    read note body, aggregated into Markdown (`--json` returns a structured object)
//! - `append`  append a text block to the end of a note (supports `--text` or piped stdin)
//! - `update`  modify note properties (meta info)
//! - `list`    list notes (title + properties)

pub mod backend;
pub mod local;

use std::io::{IsTerminal, Read};

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::config::{NoteAccount, NoteModuleConfig};
use crate::error::{AgentError, Result};
use crate::modules::Executor;
use crate::modules::note::backend::{
    NoteAppended, NoteCreated, NoteListEntry, NoteRead, NoteSummary, NoteUpdated,
};
use crate::modules::note::local::LocalNoteBackend;
use crate::output::Output;

pub struct NoteModule {
    config: NoteModuleConfig,
}

impl NoteModule {
    pub fn new(config: NoteModuleConfig) -> Self {
        Self { config }
    }
}

#[async_trait]
impl Executor for NoteModule {
    fn description(&self) -> &'static str {
        "Note & knowledge-base (local sqlite): search, list, create, read, append, update."
    }

    fn module_arg_spec(&self) -> crate::modules::ModuleArgSpec {
        use crate::modules::{ActionArgSpec, ModuleArgSpec, Positional};
        static ACTIONS: &[ActionArgSpec] = &[
            cli_action!(
                "search",
                "搜索页面",
                "everyday note search --query Q [--limit N] [--account NAME]",
                &[flag!("query", "搜索关键词"), flag!("limit", "条数上限"),]
            ),
            cli_action!(
                "create",
                "新建页面",
                "everyday note create --title T [--prop K:V ...] [--account NAME]",
                &[
                    flag!("title", "页面标题"),
                    flag!("prop", "属性 K:V（可重复）", Multi),
                ]
            ),
            cli_action!(
                "read",
                "读取页面内容（默认账户默认页）",
                "everyday note read [<id>] [--account NAME]",
                &[],
                Positional::OptionalSingle
            ),
            cli_action!(
                "append",
                "追加内容到页面（默认账户默认页，或从 stdin 读取）",
                "everyday note append [<id>] --text TEXT [--account NAME]",
                &[flag!("text", "追加文本（缺省从 stdin 读取）")],
                Positional::OptionalSingle
            ),
            cli_action!(
                "update",
                "更新页面属性",
                "everyday note update <id> --prop K:V ... [--account NAME]",
                &[flag!("prop", "属性 K:V（至少一个，可重复）", Multi)],
                Positional::OptionalSingle
            ),
            cli_action!(
                "list",
                "列出数据库中的页面",
                "everyday note list [--limit N] [--account NAME]",
                &[flag!("limit", "条数上限"),]
            ),
        ];
        ModuleArgSpec {
            name: "note",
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
        let account = self.config.resolve_account(args.get_str("account"))?;
        let backend = LocalNoteBackend::new(account.clone());
        dispatch(&backend, account, action, args).await
    }

    /// P3 health: local-only since v0.13.0 — no credentials to check, so the
    /// module is healthy whenever an account is resolvable (or none is configured).
    async fn health_check(&self) -> Result<crate::modules::HealthStatus> {
        Ok(crate::modules::HealthStatus::healthy())
    }
}

/// Core action dispatch over the concrete local backend.
///
/// Kept separate from `execute` so action decoding and rendering can be
/// exercised without a `Config`. The `NoteBackend` trait this used to take was
/// dropped once it had a single adapter
/// ([R025](../../../docs/adr/R025-drop-action-backend-trait.md)).
async fn dispatch(
    backend: &LocalNoteBackend,
    account: &NoteAccount,
    action: &str,
    args: &crate::util::args::ParsedArgs,
) -> Result<Output> {
    match action {
        "search" => {
            let query = args.get_str("query").ok_or_else(|| {
                AgentError::InvalidArgument("search requires --query <keyword>".into())
            })?;
            let limit = args.parse_flag::<usize>("limit").unwrap_or(10).min(100);
            let results = backend.search(query, limit).await?;
            Ok(render_search(results))
        }
        "list" => {
            let limit = args.parse_flag::<usize>("limit").unwrap_or(50).min(100);
            let rows = backend.list(limit).await?;
            Ok(render_list(rows))
        }
        "create" => {
            let title = args.get_str("title").ok_or_else(|| {
                AgentError::InvalidArgument("create requires --title <title>".into())
            })?;
            let props = split_props(args)?;
            let created = backend.create(title, &props).await?;
            Ok(render_create(created))
        }
        "read" => {
            let page_id = resolve_page_id(account, args.positional())?;
            let detail = backend.read(&page_id).await?;
            Ok(render_read(detail))
        }
        "append" => {
            let page_id = resolve_page_id(account, args.positional())?;
            let text = resolve_append_text(args)?;
            let appended = backend.append(&page_id, &text).await?;
            Ok(render_append(appended))
        }
        "update" => {
            let page_id = args
                .positional_first()
                .ok_or_else(|| AgentError::InvalidArgument("update requires <id>".into()))?
                .clone();
            let props = split_props(args)?;
            let updated = backend.update(&page_id, &props).await?;
            Ok(render_update(updated))
        }
        other => Err(AgentError::UnknownAction(format!("note {other}"))),
    }
}

// ============ Argument helpers ============
//
// Generic parsing (including repeatable flags such as `--prop`) lives in
// `util::args::ParsedArgs`; the module only decodes the K:V shape here.

/// Split a `("prop", "K:V")` list into `(K, V)` pairs (validates the `K:V` shape).
fn split_props(args: &crate::util::args::ParsedArgs) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for kv in args.multi("prop") {
        let (k, v) = kv
            .split_once(':')
            .ok_or_else(|| AgentError::InvalidArgument(format!("prop must be K:V, got '{kv}'")))?;
        out.push((k.to_string(), v.to_string()));
    }
    Ok(out)
}

/// Resolve page_id from positional args or the account default config.
fn resolve_page_id(account: &NoteAccount, positional: &[String]) -> Result<String> {
    if let Some(first) = positional.first() {
        return Ok(first.clone());
    }
    account.default_page_id.clone().ok_or_else(|| {
        AgentError::InvalidArgument(
            "no <id> given and no default_page_id set for this account".into(),
        )
    })
}

/// Resolve the `append` text source: `--text`, else piped stdin (error if stdin is a TTY).
fn resolve_append_text(args: &crate::util::args::ParsedArgs) -> Result<String> {
    match args.get("text") {
        Some(t) => Ok(t.clone()),
        None => {
            if std::io::stdin().is_terminal() {
                Err(AgentError::InvalidArgument(
                    "append requires --text TEXT or piped stdin".into(),
                ))
            } else {
                let mut buf = String::new();
                std::io::stdin()
                    .read_to_string(&mut buf)
                    .map_err(|e| AgentError::Io(e.to_string()))?;
                Ok(buf)
            }
        }
    }
}

// ============ Rendering (module owns Output; backends return domain structs) ============

/// Render `search` results (rows: id / title / last_edited; JSON: id / title / last_edited / url).
/// The Notion object-type `type` column was removed with the provider (v0.13.0);
/// `url` is kept (always empty for local notes) for `--json` consumers.
fn render_search(results: Vec<NoteSummary>) -> Output {
    if crate::util::json_mode::is_json() {
        let items: Vec<Value> = results
            .into_iter()
            .map(|s| {
                json!({
                    "id": s.id,
                    "title": s.title,
                    "last_edited": s.updated,
                    "url": "",
                })
            })
            .collect();
        Output::Json(Value::Array(items))
    } else {
        let rows: Vec<Vec<String>> = results
            .into_iter()
            .map(|s| vec![s.id, s.title, s.updated])
            .collect();
        Output::records(
            vec!["id".into(), "title".into(), "last_edited".into()],
            rows,
        )
    }
}

/// Render `list` results (rows: id / title / last_edited; JSON includes url + properties).
fn render_list(rows: Vec<NoteListEntry>) -> Output {
    if crate::util::json_mode::is_json() {
        let items: Vec<Value> = rows
            .into_iter()
            .map(|s| {
                json!({
                    "id": s.id,
                    "title": s.title,
                    "url": "",
                    "last_edited": s.updated,
                    "properties": Value::Object(s.properties),
                })
            })
            .collect();
        Output::Json(Value::Array(items))
    } else {
        let rows_t: Vec<Vec<String>> = rows
            .into_iter()
            .map(|s| vec![s.id, s.title, s.updated])
            .collect();
        Output::records(
            vec!["id".into(), "title".into(), "last_edited".into()],
            rows_t,
        )
    }
}

/// Render `create` result (local note record).
fn render_create(d: NoteCreated) -> Output {
    let json_out = json!({ "id": d.id, "title": d.title, "properties": d.prop_count });
    if crate::util::json_mode::is_json() {
        Output::Json(json_out)
    } else {
        Output::text(format!(
            "created note '{}' (id={}, props={})",
            d.title, d.id, d.prop_count
        ))
    }
}

/// Render `read` result: aggregated Markdown body + properties.
fn render_read(d: NoteRead) -> Output {
    let json_out = json!({
        "id": d.id,
        "title": d.title,
        "url": "",
        "properties": Value::Object(d.properties),
        "content": d.content,
    });
    if crate::util::json_mode::is_json() {
        Output::Json(json_out)
    } else {
        let mut text = String::new();
        if !d.title.is_empty() {
            text.push_str(&format!("# {}\n\n", d.title));
        }
        text.push_str(&d.content);
        Output::text(text)
    }
}

/// Render `append` result.
fn render_append(d: NoteAppended) -> Output {
    let json_out = json!({ "id": d.id, "url": "", "appended": d.appended });
    if crate::util::json_mode::is_json() {
        Output::Json(json_out)
    } else {
        Output::text(format!("appended {} line(s) to note {}", d.appended, d.id))
    }
}

/// Render `update` result.
fn render_update(d: NoteUpdated) -> Output {
    let json_out = json!({ "id": d.id, "url": "", "updated": d.updated_count });
    if crate::util::json_mode::is_json() {
        Output::Json(json_out)
    } else {
        Output::text(format!(
            "updated {} propert(ies) on note {}",
            d.updated_count, d.id
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build `ParsedArgs` from argv for a test.
    fn parsed(argv: &[&str]) -> crate::util::args::ParsedArgs {
        crate::util::args::ParsedArgs::from_argv(argv, &["prop"])
    }

    /// `--prop` is declared repeatable in the note spec, so `ParsedArgs` collects
    /// it into `multi` in order while the single-value flags land in `flags`.
    ///
    /// This replaces a test of the module's own parser, which is gone: generic
    /// parsing (including repeatable flags) lives in `util::args::ParsedArgs`.
    #[test]
    fn prop_is_collected_as_a_repeatable_flag() {
        let parsed = crate::util::args::ParsedArgs::from_argv(
            &[
                "--title",
                "Rust 异步",
                "--prop",
                "类型:文章",
                "--prop=状态:未读",
                "--prop",
                "URL:https://x",
                "page_id_here",
            ],
            &["prop"],
        );
        assert_eq!(parsed.get_str("title"), Some("Rust 异步"));
        assert_eq!(parsed.positional(), ["page_id_here"]);
        let props: Vec<&String> = parsed.multi("prop").collect();
        assert_eq!(
            props,
            vec![
                &"类型:文章".to_string(),
                &"状态:未读".to_string(),
                &"URL:https://x".to_string()
            ]
        );
    }
    #[test]
    fn split_props_parses_kv() {
        let parsed = crate::util::args::ParsedArgs::from_argv(
            &["--prop", "类型:文章", "--prop", "状态:未读"],
            &["prop"],
        );
        let out = split_props(&parsed).unwrap();
        assert_eq!(out[0], ("类型".to_string(), "文章".to_string()));
        assert_eq!(out[1], ("状态".to_string(), "未读".to_string()));
    }
    #[test]
    fn split_props_rejects_missing_colon() {
        let parsed = crate::util::args::ParsedArgs::from_argv(&["--prop", "invalid"], &["prop"]);
        assert!(split_props(&parsed).is_err());
    }
    /// The full action path — parse → local backend → render — against a real
    /// in-memory SQLite database.
    ///
    /// This replaced a `MockNoteBackend` when the `NoteBackend` trait was dropped
    /// ([R025](../../../../docs/adr/R025-drop-action-backend-trait.md)).
    #[tokio::test]
    async fn dispatch_search_runs_against_real_sqlite() {
        let db = crate::modules::local::TestDbPath::new("everyday-note-dispatch").await;
        let account = NoteAccount {
            name: "test".into(),
            provider: "local".into(),
            default_page_id: None,
            db_path: Some(db.as_str()),
        };
        let backend = LocalNoteBackend::new(account.clone());
        backend.create("Rust 笔记", &[]).await.unwrap();

        let args = parsed(&["--query", "rust"]);

        let out = dispatch(&backend, &account, "search", &args).await.unwrap();
        match out {
            Output::Records { headers, rows } => {
                assert_eq!(headers, vec!["id", "title", "last_edited"]);
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0][1], "Rust 笔记");
            }
            other => panic!("expected Records, got {other:?}"),
        }
    }

    /// (b) The render layer emits stable shapes for the local-only domain data.
    #[test]
    fn render_is_stable_for_domain_data() {
        let summary = NoteSummary {
            id: "p1".into(),
            title: "Rust 笔记".into(),
            updated: "2026-07-12".into(),
        };

        // Text mode → table with stable columns.
        let text_out = render_search(vec![summary.clone()]);
        match text_out {
            Output::Records { headers, rows } => {
                assert_eq!(headers, vec!["id", "title", "last_edited"]);
                assert_eq!(rows[0][0], "p1");
                assert_eq!(rows[0][1], "Rust 笔记");
            }
            other => panic!("expected Records, got {other:?}"),
        }

        // JSON mode → object with the stable keys.
        crate::util::json_mode::set_json_mode(true);
        let json_out = render_search(vec![summary]);
        crate::util::json_mode::set_json_mode(false);
        if let Output::Json(Value::Array(arr)) = json_out {
            assert_eq!(arr.len(), 1);
            assert_eq!(arr[0]["id"], json!("p1"));
            assert_eq!(arr[0]["title"], json!("Rust 笔记"));
            assert_eq!(arr[0]["last_edited"], json!("2026-07-12"));
        } else {
            panic!("expected Json array, got {json_out:?}");
        }
    }
}
