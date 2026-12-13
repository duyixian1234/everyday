//! `todo` module: todo task management, local SQLite only
//! (Notion provider removed in v0.13.0 — [R019](../../../docs/adr/R019-remove-notion-provider.md)).
//!
//! Action dispatch reaches the local SQLite backend directly and renders the
//! returned domain struct. The [`TodoBackend`] trait this used to go through was
//! dropped once it had a single adapter
//! ([R025](../../../docs/adr/R025-drop-action-backend-trait.md)).
//!
//! Commands (actions):
//! - `list`     lists open tasks (by Due ascending); `--all` lists every task
//! - `add`      adds a task (`--title` required; `--due` / `--priority` optional)
//! - `start`    marks the task In Progress
//! - `complete` marks the task Done
//! - `delete`   physically deletes the local row

pub mod backend;
pub mod local;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::config::TodoModuleConfig;
use crate::error::{AgentError, Result};
use crate::modules::Executor;
use crate::modules::todo::backend::{
    STATUS_DONE, STATUS_IN_PROGRESS, TodoAdded, TodoDeleted, TodoItem, TodoStatusSet,
};
use crate::modules::todo::local::LocalTodoBackend;
use crate::output::Output;

/// Detect the current render mode. The JSON global flag is decided uniformly by the
/// process-level `--json` flag [R001](../../../docs/adr/R001-thread-local-json-mode.md).
fn mode_json() -> bool {
    crate::util::json_mode::is_json()
}

// ============ module ============

pub struct TodoModule {
    config: TodoModuleConfig,
}

impl TodoModule {
    pub fn new(config: TodoModuleConfig) -> Self {
        Self { config }
    }
}

#[async_trait]
impl Executor for TodoModule {
    fn description(&self) -> &'static str {
        "Todo tasks (local sqlite): list, add, start, complete, delete."
    }

    fn module_arg_spec(&self) -> crate::modules::ModuleArgSpec {
        use crate::modules::{ActionArgSpec, ModuleArgSpec, Positional};
        static ACTIONS: &[ActionArgSpec] = &[
            cli_action!(
                "list",
                "列出待办",
                "everyday todo list [--all] [--account NAME]",
                &[flag!("all", "列出全部（默认仅未完成）", Bool),]
            ),
            cli_action!(
                "add",
                "新增待办",
                "everyday todo add --title T [--due DATE] [--priority P] [--account NAME]",
                &[
                    flag!("title", "标题"),
                    flag!("due", "截止日期（如 2026-07-15）"),
                    flag!("priority", "优先级（如 P0/P1/P2）"),
                ]
            ),
            cli_action!(
                "start",
                "标记进行中",
                "everyday todo start <id> [--account NAME]",
                &[],
                Positional::Exactly(1)
            ),
            cli_action!(
                "complete",
                "标记完成",
                "everyday todo complete <id> [--account NAME]",
                &[],
                Positional::Exactly(1)
            ),
            cli_action!(
                "delete",
                "删除待办",
                "everyday todo delete <id> [--account NAME]",
                &[],
                Positional::Exactly(1)
            ),
        ];
        ModuleArgSpec {
            name: "todo",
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
        let flags = args.flags();
        let account = self
            .config
            .resolve_account(flags.get("account").map(|s| s.as_str()))?;
        let backend = LocalTodoBackend::new(account.clone());
        dispatch(&backend, action, args).await
    }

    /// P3 health: local-only since v0.13.0 — no credentials to check.
    async fn health_check(&self) -> Result<crate::modules::HealthStatus> {
        Ok(crate::modules::HealthStatus::healthy())
    }
}

/// Provider-agnostic action dispatch. Shared by `execute` (real backend) and the
/// It maps an action + parsed args onto a backend call and renders the
/// result.
pub(crate) async fn dispatch(
    backend: &LocalTodoBackend,
    action: &str,
    args: &crate::util::args::ParsedArgs,
) -> Result<Output> {
    let positional = args.positional();
    let flags = args.flags();
    match action {
        "list" => {
            let all = flags.contains_key("all");
            let items = backend.list(all).await?;
            Ok(render_list(items))
        }
        "add" => {
            let title = flags.get("title").ok_or_else(|| {
                AgentError::InvalidArgument("add requires --title <title>".into())
            })?;
            let due = flags.get("due").map(|s| s.as_str());
            let priority = flags.get("priority").map(|s| s.as_str());
            let r = backend.add(title, due, priority).await?;
            Ok(render_add(r))
        }
        "start" => {
            let id = positional
                .first()
                .ok_or_else(|| AgentError::InvalidArgument("`start` requires <id>".into()))?;
            let r = backend.set_status(id, STATUS_IN_PROGRESS).await?;
            Ok(render_status(r))
        }
        "complete" => {
            let id = positional
                .first()
                .ok_or_else(|| AgentError::InvalidArgument("`complete` requires <id>".into()))?;
            let r = backend.set_status(id, STATUS_DONE).await?;
            Ok(render_status(r))
        }
        "delete" => {
            let id = positional
                .first()
                .ok_or_else(|| AgentError::InvalidArgument("`delete` requires <id>".into()))?;
            let r = backend.delete(id).await?;
            Ok(render_delete(r))
        }
        other => Err(AgentError::UnknownAction(format!("todo {other}"))),
    }
}

// ============ Rendering ============

/// Render `list` result: a Records table (text) or a JSON array.
fn render_list(items: Vec<TodoItem>) -> Output {
    if mode_json() {
        let arr: Vec<Value> = items
            .iter()
            .map(|it| serde_json::to_value(it).unwrap_or(Value::Null))
            .collect();
        Output::Json(Value::Array(arr))
    } else {
        let rows = items
            .iter()
            .map(|it| {
                vec![
                    it.id.clone(),
                    it.title.clone(),
                    it.status.clone(),
                    it.due.clone().unwrap_or_default(),
                    it.priority.clone().unwrap_or_default(),
                ]
            })
            .collect();
        Output::records(
            vec![
                "id".into(),
                "title".into(),
                "status".into(),
                "due".into(),
                "priority".into(),
            ],
            rows,
        )
    }
}

/// Render `add` result. `url` is kept (always empty for local todos) for
/// `--json` consumers ([R019](../../../docs/adr/R019-remove-notion-provider.md)).
fn render_add(r: TodoAdded) -> Output {
    if mode_json() {
        return Output::Json(json!({
            "id": r.id,
            "url": "",
            "title": r.title,
        }));
    }
    Output::text(format!("added todo '{}' (id={})", r.title, r.id))
}

/// Render `start` / `complete` result.
fn render_status(r: TodoStatusSet) -> Output {
    if mode_json() {
        return Output::Json(json!({
            "id": r.id,
            "status": r.status,
            "url": "",
        }));
    }
    Output::text(format!("set todo {} -> status '{}'", r.id, r.status))
}

/// Render `delete` result.
fn render_delete(r: TodoDeleted) -> Output {
    if mode_json() {
        return Output::Json(json!({
            "id": r.id,
            "title": r.title,
            "status": r.status,
        }));
    }
    Output::text(format!("deleted todo '{}' (id={})", r.title, r.id))
}

// ============ Tests ============

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Build `ParsedArgs` from a flags map + positional list for a test.
    fn parsed_from(
        flags: &std::collections::HashMap<String, String>,
        positional: &[String],
    ) -> crate::util::args::ParsedArgs {
        crate::util::args::ParsedArgs::from_parts(flags.clone(), Vec::new(), positional.to_vec())
    }
    use crate::util::json_mode;

    fn sample_item() -> TodoItem {
        TodoItem {
            id: "t1".into(),
            title: "写文档".into(),
            status: "Todo".into(),
            due: Some("2026-07-15".into()),
            priority: Some("P0".into()),
        }
    }

    /// The full action path — parse → local backend → render — against a real
    /// in-memory SQLite database.
    ///
    /// This replaced a `MockTodoBackend` when the `TodoBackend` trait was dropped
    /// ([R025](../../../../docs/adr/R025-drop-action-backend-trait.md)). The real
    /// database is the stronger net: it covers the storage half the mock had to
    /// fake.
    #[tokio::test]
    async fn dispatch_list_runs_against_real_sqlite() {
        let db = crate::modules::local::TestDbPath::new("everyday-todo-dispatch").await;
        let account = crate::config::TodoAccount {
            name: "test".into(),
            provider: "local".into(),
            db_path: Some(db.as_str()),
        };
        let backend = LocalTodoBackend::new(account);
        backend
            .add("写文档", Some("2026-07-15"), Some("P0"))
            .await
            .unwrap();

        let mut flags = HashMap::new();
        flags.insert("all".into(), String::new());

        let out = dispatch(&backend, "list", &parsed_from(&flags, &[]))
            .await
            .unwrap();
        match out {
            Output::Records { headers, rows } => {
                assert_eq!(headers, vec!["id", "title", "status", "due", "priority"]);
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0][1], "写文档");
                assert_eq!(rows[0][2], "Todo");
                assert_eq!(rows[0][3], "2026-07-15");
                assert_eq!(rows[0][4], "P0");
            }
            other => panic!("expected Records, got {other:?}"),
        }
    }

    /// The render layer is independent of storage: the same domain data renders
    /// identically whether it came from SQLite or anywhere else.
    #[test]
    fn render_is_storage_agnostic_for_same_domain_data() {
        let item = sample_item();

        let text_out = render_list(vec![item.clone()]);
        match text_out {
            Output::Records { headers, rows } => {
                assert_eq!(headers, vec!["id", "title", "status", "due", "priority"]);
                assert_eq!(rows[0][0], "t1");
                assert_eq!(rows[0][2], "Todo");
            }
            other => panic!("expected Records, got {other:?}"),
        }

        json_mode::set_json_mode(true);
        let json_out = render_list(vec![item]);
        json_mode::set_json_mode(false);
        if let Output::Json(Value::Array(arr)) = json_out {
            assert_eq!(arr.len(), 1);
            assert_eq!(arr[0]["id"], json!("t1"));
            assert_eq!(arr[0]["title"], json!("写文档"));
            assert_eq!(arr[0]["status"], json!("Todo"));
            assert_eq!(arr[0]["due"], json!("2026-07-15"));
        } else {
            panic!("expected JSON array, got {json_out:?}");
        }
    }
    /// (b) The render layer is provider-agnostic: the same domain data renders identically
    /// regardless of the source backend. We render directly with
    /// MockTodoBackend-supplied data and assert both text (Records) and JSON shapes.
    #[test]
    fn render_is_provider_agnostic_for_same_domain_data() {
        let item = sample_item();

        // Text mode → table with stable columns (backend-independent).
        let text_out = render_list(vec![item.clone()]);
        match text_out {
            Output::Records { headers, rows } => {
                assert_eq!(headers, vec!["id", "title", "status", "due", "priority"]);
                assert_eq!(rows[0][0], "t1");
                assert_eq!(rows[0][2], "Todo");
            }
            other => panic!("expected Records, got {other:?}"),
        }

        // JSON mode → object with the same keys, regardless of source backend.
        json_mode::set_json_mode(true);
        let json_out = render_list(vec![item]);
        json_mode::set_json_mode(false);
        if let Output::Json(Value::Array(arr)) = json_out {
            assert_eq!(arr.len(), 1);
            assert_eq!(arr[0]["id"], json!("t1"));
            assert_eq!(arr[0]["title"], json!("写文档"));
            assert_eq!(arr[0]["status"], json!("Todo"));
            assert_eq!(arr[0]["due"], json!("2026-07-15"));
        } else {
            panic!("expected JSON array, got {json_out:?}");
        }
    }
}
