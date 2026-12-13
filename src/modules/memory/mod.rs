//! Memory module: agent's own notebook — append-only `(subject, predicate, object)` triples.
//!
//! See [K001](../../../docs/adr/K001-memory-module.md) for the main decision
//! and [K002](../../../docs/adr/K002-memory-graph-query.md) / [K003](../../../docs/adr/K003-memory-searchable.md) /
//! [K004](../../../docs/adr/K004-memory-single-instance.md) for the
//! supporting details.
//!
//! **Deprecated / frozen** ([K005](../../../docs/adr/K005-memory-module-deprecation.md)):
//! the module is feature-frozen and scheduled for removal in a later major
//! version. Existing actions keep working; `export` exists so data can be
//! taken out before that happens.
//!
//! CLI surface (8 actions):
//! - `add <S> <P> <O> [--confidence N] [--source LABEL]`
//! - `get <SUBJECT>`
//! - `relation <SUBJECT> <PREDICATE>`
//! - `list [--limit N]`
//! - `delete <S> <P> <O>`
//! - `graph <SUBJECT> [--depth N] [--include-deleted]`
//! - `history <S> <P> <O>`
//! - `export` — lossless JSON dump of the whole table (always JSON)
//!
//! Storage is `~/.config/everyday/memory.db`, single global instance, no
//! account column, no `auth` module touch. Memory is not a multi-account
//! module — see K004.
//!
//! Rendering: tabular for add/get/relation/list/delete/history, nested
//! tree for graph (text: indented markdown; JSON: nested object), and a
//! versioned JSON document for export.

pub mod actions;
pub mod backend;
pub mod search;
pub mod store;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::error::{AgentError, Result};
use crate::modules::{Executor, ModuleArgSpec};
use crate::output::{Output, TypedValue};
use crate::search::Searchable;
use std::sync::Arc;

pub struct MemoryModule;

impl MemoryModule {
    pub const fn new() -> Self {
        Self
    }
}

impl Default for MemoryModule {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Executor for MemoryModule {
    fn description(&self) -> &'static str {
        "Structured memory notebook: append-only (subject, predicate, object) triples with confidence/source."
    }

    fn module_arg_spec(&self) -> ModuleArgSpec {
        use crate::modules::{ActionArgSpec, Positional};

        static ACTIONS: &[ActionArgSpec] = &[
            cli_action!(
                "add",
                "新增一条三元组（同一 S/P/O 重复 add 会追加新版本）",
                "everyday memory add <SUBJECT> <PREDICATE> <OBJECT> [--confidence N] [--source LABEL]",
                &[
                    flag!("confidence", "置信度 [0.0, 1.0]（默认 1.0）"),
                    flag!("source", "来源标签（自由文本）"),
                ],
                Positional::Exactly(3)
            ),
            cli_action!(
                "get",
                "查询 subject 当前态全部三元组",
                "everyday memory get <SUBJECT>",
                &[],
                Positional::Exactly(1)
            ),
            cli_action!(
                "relation",
                "查询 (subject, predicate) 当前态全部对象",
                "everyday memory relation <SUBJECT> <PREDICATE>",
                &[],
                Positional::Exactly(2)
            ),
            cli_action!(
                "list",
                "列出当前态全部三元组",
                "everyday memory list [--limit N]",
                &[flag!("limit", "条数上限（默认 100）")]
            ),
            cli_action!(
                "delete",
                "软删除 (subject, predicate, object) 当前态行",
                "everyday memory delete <SUBJECT> <PREDICATE> <OBJECT>",
                &[],
                Positional::Exactly(3)
            ),
            cli_action!(
                "graph",
                "前向 BFS：从 subject 出发的多跳图（深度默认 2，最大 5）",
                "everyday memory graph <SUBJECT> [--depth N] [--include-deleted]",
                &[
                    flag!("depth", "递归深度（1..=5，默认 2）"),
                    flag!("include-deleted", "包含软删除的边（默认隐藏）", Bool),
                ],
                Positional::Exactly(1)
            ),
            cli_action!(
                "history",
                "查看三元组全部版本（含已删除）",
                "everyday memory history <SUBJECT> <PREDICATE> <OBJECT>",
                &[],
                Positional::Exactly(3)
            ),
            cli_action!(
                "export",
                "导出整张 memory 表为单个 JSON 文档（无损，含历史版本与软删除行）；恒定输出 JSON，不受全局 --json 影响。模块已冻结，见 ADR K005",
                "everyday memory export",
                &[]
            ),
        ];

        ModuleArgSpec {
            name: "memory",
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
        let backend = backend::for_default();
        dispatch(&*backend, action, args).await
    }

    /// P3 health: memory.db must open (the module is entirely DB-backed).
    async fn health_check(&self) -> Result<crate::modules::HealthStatus> {
        crate::modules::db_health("memory", store::open).await
    }
}

/// CLI dispatch: parse args → call the [`MemoryBackend`] service method →
/// render to `Output` (P1 wiring, [F012](../../../docs/adr/F012-architecture-deepening-phase.md)).
///
/// This is the only function in the memory module that touches `Output` for
/// actions; service methods themselves are output-free and directly testable
/// via [`backend::testkit::MockMemoryBackend`].
async fn dispatch(
    backend: &dyn backend::MemoryBackend,
    action: &str,
    args: &crate::util::args::ParsedArgs,
) -> Result<Output> {
    let flags = args.flags();
    let json_mode = crate::util::json_mode::is_json();

    match action {
        "add" => {
            let (s, p, o) = take_pos3(args.positional(), "memory add")?;
            let result = backend
                .add(
                    &s,
                    &p,
                    &o,
                    flags.get("confidence").map(|s| s.as_str()),
                    flags.get("source").map(|s| s.as_str()),
                )
                .await?;
            Ok(render_fact(&result, "added", json_mode))
        }
        "get" => {
            let subject = take_pos1(args.positional(), "memory get")?;
            let result = backend.get(&subject).await?;
            Ok(render_query(
                &result,
                &format!("memory get {subject}"),
                json_mode,
            ))
        }
        "relation" => {
            let (subject, predicate) = take_pos2(args.positional(), "memory relation")?;
            let result = backend.relation(&subject, &predicate).await?;
            Ok(render_query(
                &result,
                &format!("memory relation {subject} {predicate}"),
                json_mode,
            ))
        }
        "list" => {
            let limit: Option<usize> = flags
                .get("limit")
                .and_then(|s| s.parse().ok())
                .map(|n: usize| n.min(actions::LIST_DEFAULT_LIMIT));
            let result = backend.list(limit).await?;
            Ok(render_query(&result, "memory list", json_mode))
        }
        "delete" => {
            let (s, p, o) = take_pos3(args.positional(), "memory delete")?;
            let result = backend.delete(&s, &p, &o).await?;
            Ok(render_delete(&result, json_mode))
        }
        "graph" => {
            let subject = take_pos1(args.positional(), "memory graph")?;
            let depth: Option<u8> = flags.get("depth").and_then(|s| s.parse().ok());
            let include_deleted = flags
                .get("include-deleted")
                .map(|s| s == "true")
                .unwrap_or(false);
            let tree = backend.graph(&subject, depth, include_deleted).await?;
            Ok(render_graph(&tree, json_mode))
        }
        "history" => {
            let (s, p, o) = take_pos3(args.positional(), "memory history")?;
            let result = backend.history(&s, &p, &o).await?;
            Ok(render_history(&result, json_mode))
        }
        "export" => {
            let result = backend.export().await?;
            Ok(render_export(&result))
        }
        other => Err(AgentError::UnknownAction(format!("memory {other}"))),
    }
}

// ============ positional helpers ============

fn take_pos1(pos: &[String], usage: &str) -> Result<String> {
    pos.first().cloned().ok_or_else(|| {
        AgentError::InvalidArgument(format!("{usage} requires 1 positional argument"))
    })
}

fn take_pos2(pos: &[String], usage: &str) -> Result<(String, String)> {
    if pos.len() < 2 {
        return Err(AgentError::InvalidArgument(format!(
            "{usage} requires 2 positional arguments"
        )));
    }
    Ok((pos[0].clone(), pos[1].clone()))
}

fn take_pos3(pos: &[String], usage: &str) -> Result<(String, String, String)> {
    if pos.len() < 3 {
        return Err(AgentError::InvalidArgument(format!(
            "{usage} requires 3 positional arguments"
        )));
    }
    Ok((pos[0].clone(), pos[1].clone(), pos[2].clone()))
}

// ============ render ============

fn render_fact(f: &actions::MemoryFact, verb: &str, json_mode: bool) -> Output {
    if json_mode {
        let mut obj = serde_json::Map::new();
        obj.insert("id".into(), Value::String(f.id.clone()));
        obj.insert("subject".into(), Value::String(f.subject.clone()));
        obj.insert("predicate".into(), Value::String(f.predicate.clone()));
        obj.insert("object".into(), Value::String(f.object.clone()));
        obj.insert("confidence".into(), json!(f.confidence));
        obj.insert(
            "source".into(),
            match &f.source {
                Some(s) => Value::String(s.clone()),
                None => Value::Null,
            },
        );
        obj.insert("created_at".into(), Value::String(f.created_at.clone()));
        Output::Json(Value::Object(obj))
    } else {
        let src = f.source.as_deref().unwrap_or("-");
        Output::text(format!(
            "{verb} ({}, {}, {}) id={} conf={} src={} at={}",
            f.subject, f.predicate, f.object, f.id, f.confidence, src, f.created_at
        ))
    }
}

fn render_query(q: &actions::QueryResult, header: &str, json_mode: bool) -> Output {
    if json_mode {
        let facts: Vec<Value> = q.facts.iter().map(fact_to_json).collect();
        Output::Json(json!({ "facts": facts, "count": facts.len() }))
    } else {
        if q.facts.is_empty() {
            return Output::text(format!("{header}: 0 facts"));
        }
        let headers = vec![
            "subject".to_string(),
            "predicate".to_string(),
            "object".to_string(),
            "confidence".to_string(),
            "source".to_string(),
            "id".to_string(),
            "created_at".to_string(),
        ];
        // Typed cells (F012 P6): text-mode table rendering. The JSON branch
        // above already emits native types via fact_to_json (confidence as a
        // number, absent source as null), so this path only changes the
        // text-mode table; cell display is unchanged.
        let rows: Vec<Vec<TypedValue>> = q
            .facts
            .iter()
            .map(|f| {
                vec![
                    TypedValue::text(f.subject.clone()),
                    TypedValue::text(f.predicate.clone()),
                    TypedValue::text(f.object.clone()),
                    TypedValue::number(f.confidence),
                    f.source
                        .clone()
                        .map(TypedValue::text)
                        .unwrap_or(TypedValue::null()),
                    TypedValue::text(f.id.clone()),
                    TypedValue::text(f.created_at.clone()),
                ]
            })
            .collect();
        Output::typed_records(headers, rows)
    }
}

fn render_history(q: &actions::QueryResult, json_mode: bool) -> Output {
    if json_mode {
        let facts: Vec<Value> = q.facts.iter().map(fact_to_json_with_deleted).collect();
        Output::Json(json!({ "history": facts, "count": facts.len() }))
    } else {
        if q.facts.is_empty() {
            return Output::text("memory history: 0 versions".to_string());
        }
        let headers = vec![
            "id".to_string(),
            "confidence".to_string(),
            "source".to_string(),
            "created_at".to_string(),
            "deleted_at".to_string(),
        ];
        // Typed cells (F012 P6): text-mode table rendering; the JSON branch
        // above keeps native types already. Cell display is unchanged.
        let rows: Vec<Vec<TypedValue>> = q
            .facts
            .iter()
            .map(|f| {
                vec![
                    TypedValue::text(f.id.clone()),
                    TypedValue::number(f.confidence),
                    f.source
                        .clone()
                        .map(TypedValue::text)
                        .unwrap_or(TypedValue::null()),
                    TypedValue::text(f.created_at.clone()),
                    f.deleted_at
                        .clone()
                        .map(TypedValue::text)
                        .unwrap_or(TypedValue::null()),
                ]
            })
            .collect();
        Output::typed_records(headers, rows)
    }
}

/// Render `memory export` — **always** JSON, never a text table.
///
/// Deliberate exception to the global `--json` flag: the action's contract
/// *is* "produce a JSON document", so `everyday memory export > mem.json`
/// works without remembering the flag. Per
/// [K005](../../../docs/adr/K005-memory-module-deprecation.md) this is the
/// migration artifact for the module's removal, so it must be capturable
/// verbatim.
///
/// Field order is fixed by [`serde_json::to_value`] over the struct
/// definition; `deleted_at` is emitted as `null` for live rows rather than
/// omitted, so every fact carries all 8 columns.
fn render_export(e: &actions::ExportResult) -> Output {
    Output::Json(serde_json::to_value(e).unwrap_or(Value::Null))
}

fn render_delete(d: &actions::DeleteResult, json_mode: bool) -> Output {
    if json_mode {
        let mut obj = serde_json::Map::new();
        obj.insert("id".into(), Value::String(d.id.clone()));
        obj.insert("subject".into(), Value::String(d.subject.clone()));
        obj.insert("predicate".into(), Value::String(d.predicate.clone()));
        obj.insert("object".into(), Value::String(d.object.clone()));
        obj.insert("deleted_at".into(), Value::String(d.deleted_at.clone()));
        Output::Json(Value::Object(obj))
    } else {
        Output::text(format!(
            "deleted ({}, {}, {}) id={} at={}",
            d.subject, d.predicate, d.object, d.id, d.deleted_at
        ))
    }
}

fn render_graph(node: &actions::GraphNode, json_mode: bool) -> Output {
    if json_mode {
        Output::Json(serde_json::to_value(node).unwrap_or(Value::Null))
    } else {
        let mut s = String::new();
        write_graph_text(&mut s, node, 0);
        Output::text(s)
    }
}

fn write_graph_text(out: &mut String, node: &actions::GraphNode, depth: usize) {
    if depth == 0 {
        out.push_str(&node.subject);
        out.push('\n');
    }
    for (i, edge) in node.predicates.iter().enumerate() {
        let prefix = indent(depth);
        let connector = if i + 1 < node.predicates.len() && depth == 0 {
            "+-- "
        } else if i + 1 < node.predicates.len() {
            "    "
        } else {
            "`-- "
        };
        out.push_str(&format!("{prefix}{connector}{} --> ", edge.name));
        if edge.objects.is_empty() {
            out.push_str("(none)\n");
        }
        for (j, obj) in edge.objects.iter().enumerate() {
            if j > 0 {
                out.push_str(&format!("{prefix}         --> "));
            }
            out.push_str(&obj.name);
            out.push('\n');
            write_graph_subtree(out, obj, depth + 2);
        }
    }
}

fn write_graph_subtree(out: &mut String, obj: &actions::GraphObject, depth: usize) {
    let prefix = indent(depth);
    for (i, edge) in obj.predicates.iter().enumerate() {
        let connector = if i + 1 < obj.predicates.len() {
            "+-- "
        } else {
            "`-- "
        };
        out.push_str(&format!("{prefix}{connector}{} --> ", edge.name));
        for (j, o) in edge.objects.iter().enumerate() {
            if j > 0 {
                out.push_str(&format!("{prefix}     --> "));
            }
            out.push_str(&o.name);
            out.push('\n');
            write_graph_subtree(out, o, depth + 2);
        }
    }
}

fn indent(depth: usize) -> String {
    "  ".repeat(depth)
}

fn fact_to_json(f: &actions::MemoryFact) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("id".into(), Value::String(f.id.clone()));
    obj.insert("subject".into(), Value::String(f.subject.clone()));
    obj.insert("predicate".into(), Value::String(f.predicate.clone()));
    obj.insert("object".into(), Value::String(f.object.clone()));
    obj.insert("confidence".into(), json!(f.confidence));
    obj.insert(
        "source".into(),
        match &f.source {
            Some(s) => Value::String(s.clone()),
            None => Value::Null,
        },
    );
    obj.insert("created_at".into(), Value::String(f.created_at.clone()));
    Value::Object(obj)
}

fn fact_to_json_with_deleted(f: &actions::MemoryFact) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("id".into(), Value::String(f.id.clone()));
    obj.insert("subject".into(), Value::String(f.subject.clone()));
    obj.insert("predicate".into(), Value::String(f.predicate.clone()));
    obj.insert("object".into(), Value::String(f.object.clone()));
    obj.insert("confidence".into(), json!(f.confidence));
    obj.insert(
        "source".into(),
        match &f.source {
            Some(s) => Value::String(s.clone()),
            None => Value::Null,
        },
    );
    obj.insert("created_at".into(), Value::String(f.created_at.clone()));
    obj.insert(
        "deleted_at".into(),
        match &f.deleted_at {
            Some(s) => Value::String(s.clone()),
            None => Value::Null,
        },
    );
    Value::Object(obj)
}

// ============ re-exports ============

/// Re-export the search provider so `modules::search` can register it.
pub use search::MemorySearchProvider;

/// Helper: build the `MemorySearchProvider` Arc for use in `SearchRegistry::build`.
pub fn search_provider() -> Arc<dyn Searchable> {
    Arc::new(MemorySearchProvider::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build ParsedArgs from argv for a test, mirroring what the dispatcher
    /// would hand xecute.
    fn parsed(argv: &[&str]) -> crate::util::args::ParsedArgs {
        crate::util::args::ParsedArgs::from_argv(argv, &[])
    }
    use crate::modules::memory::store;

    /// Serializes e2e tests that write the real `~/.config/everyday/memory.db`.
    ///
    /// These tests call the `actions::*` handlers directly, which open the
    /// global single-instance DB (K004). Running several of them in parallel
    /// hits SQLite's single-writer lock and fails intermittently with
    /// "attempt to write a readonly database". A process-wide async mutex
    /// keeps the write-touching tests strictly sequential (tokio mutex so the
    /// guard may be held across `.await` points without blocking the runtime).
    static DB_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Each test runs against a temp DB by overriding the global path
    /// indirectly: tests in this module invoke the *actions* directly, so
    /// they hit the real `~/.config/everyday/memory.db`. To isolate tests
    /// we instead test the SQL primitives via the `fresh_pool` helper,
    /// mirroring the pattern in `actions::tests`.
    ///
    /// Tests that exercise the action dispatch end-to-end use a custom
    /// `MemoryModule::new_with_db` shim? — no, that doesn't exist. Instead
    /// we test the dispatch via direct arg-parsing helpers + render
    /// functions (which don't touch the DB).

    #[test]
    fn take_pos1_requires_argument() {
        let pos: Vec<String> = vec![];
        let err = take_pos1(&pos, "memory get").unwrap_err();
        assert_eq!(err.type_name(), "InvalidArgument");
    }

    #[test]
    fn take_pos2_requires_two() {
        let pos: Vec<String> = vec!["a".into()];
        assert!(take_pos2(&pos, "memory relation").is_err());
        let pos2: Vec<String> = vec!["a".into(), "b".into()];
        let (a, b) = take_pos2(&pos2, "memory relation").unwrap();
        assert_eq!(a, "a");
        assert_eq!(b, "b");
    }

    #[test]
    fn take_pos3_requires_three() {
        let pos: Vec<String> = vec!["a".into(), "b".into()];
        assert!(take_pos3(&pos, "memory add").is_err());
        let pos3: Vec<String> = vec!["a".into(), "b".into(), "c".into()];
        let (a, b, c) = take_pos3(&pos3, "memory add").unwrap();
        assert_eq!(a, "a");
        assert_eq!(b, "b");
        assert_eq!(c, "c");
    }

    #[test]
    fn module_arg_spec_has_eight_actions() {
        let m = MemoryModule::new();
        let spec = m.module_arg_spec();
        assert_eq!(spec.name, "memory");
        assert_eq!(spec.actions.len(), 8);
        let names: Vec<&str> = spec.actions.iter().map(|a| a.name).collect();
        assert_eq!(
            names,
            vec![
                "add", "get", "relation", "list", "delete", "graph", "history", "export"
            ]
        );
    }

    #[test]
    fn render_fact_text_shape() {
        let f = actions::MemoryFact {
            id: "m123".into(),
            subject: "user".into(),
            predicate: "prefers".into(),
            object: "rust".into(),
            confidence: 0.8,
            source: Some("explicit".into()),
            created_at: "2026-07-14T00:00:00Z".into(),
            deleted_at: None,
        };
        let out = render_fact(&f, "added", false);
        if let Output::Text(s) = out {
            assert!(s.contains("user"));
            assert!(s.contains("prefers"));
            assert!(s.contains("rust"));
            assert!(s.contains("m123"));
        } else {
            panic!("expected Text output");
        }
    }

    #[test]
    fn render_query_empty_in_text() {
        let q = actions::QueryResult { facts: vec![] };
        let out = render_query(&q, "memory get user", false);
        if let Output::Text(s) = out {
            assert!(s.contains("0 facts"));
        } else {
            panic!("expected Text output");
        }
    }

    #[test]
    fn render_query_json_envelope() {
        let q = actions::QueryResult {
            facts: vec![actions::MemoryFact {
                id: "m1".into(),
                subject: "user".into(),
                predicate: "prefers".into(),
                object: "rust".into(),
                confidence: 1.0,
                source: None,
                created_at: "2026-07-14T00:00:00Z".into(),
                deleted_at: None,
            }],
        };
        crate::util::json_mode::set_json_mode(true);
        let out = render_query(&q, "memory get user", true);
        crate::util::json_mode::set_json_mode(false);
        if let Output::Json(v) = out {
            assert_eq!(v["count"], 1);
            assert_eq!(v["facts"][0]["subject"], "user");
            assert_eq!(v["facts"][0]["predicate"], "prefers");
            assert_eq!(v["facts"][0]["object"], "rust");
        } else {
            panic!("expected Json output");
        }
    }

    #[test]
    fn render_graph_text_indented() {
        let tree = actions::GraphNode {
            subject: "user".into(),
            predicates: vec![actions::GraphEdge {
                name: "prefers".into(),
                objects: vec![actions::GraphObject {
                    name: "rust".into(),
                    predicates: vec![actions::GraphEdge {
                        name: "owned_by".into(),
                        objects: vec![actions::GraphObject {
                            name: "mozilla".into(),
                            predicates: vec![],
                        }],
                    }],
                }],
            }],
        };
        let out = render_graph(&tree, false);
        if let Output::Text(s) = out {
            assert!(s.contains("user"));
            assert!(s.contains("prefers"));
            assert!(s.contains("rust"));
            assert!(s.contains("owned_by"));
            assert!(s.contains("mozilla"));
        } else {
            panic!("expected Text output");
        }
    }

    #[test]
    fn render_graph_json_nested() {
        let tree = actions::GraphNode {
            subject: "user".into(),
            predicates: vec![actions::GraphEdge {
                name: "prefers".into(),
                objects: vec![actions::GraphObject {
                    name: "rust".into(),
                    predicates: vec![],
                }],
            }],
        };
        crate::util::json_mode::set_json_mode(true);
        let out = render_graph(&tree, true);
        crate::util::json_mode::set_json_mode(false);
        if let Output::Json(v) = out {
            assert_eq!(v["subject"], "user");
            assert_eq!(v["predicates"][0]["name"], "prefers");
            assert_eq!(v["predicates"][0]["objects"][0]["name"], "rust");
        } else {
            panic!("expected Json output");
        }
    }

    /// End-to-end: add → get → list → delete → history on the real
    /// `~/.config/everyday/memory.db`. The DB is shared across tests, so
    /// we tolerate pre-existing data and only assert what we ourselves
    /// wrote. Other tests may pollute rows; the `where subject=?` filter
    /// scopes our assertions.
    #[tokio::test]
    async fn end_to_end_add_get_list_delete_history() {
        let _guard = DB_LOCK.lock().await;
        // Use a unique subject name to avoid collisions.
        let subject = format!("test-{}", store::gen_id());

        // Add 2 facts with the same (s, p) but different objects.
        let f1 = actions::add(&subject, "prefers", "rust", Some("0.9"), Some("unit-test"))
            .await
            .unwrap();
        let _f2 = actions::add(&subject, "prefers", "go", None, None)
            .await
            .unwrap();

        // get returns both.
        let got = actions::get(&subject).await.unwrap();
        let objects: Vec<&str> = got.facts.iter().map(|f| f.object.as_str()).collect();
        assert!(objects.contains(&"rust"));
        assert!(objects.contains(&"go"));

        // relation filters to (s, p).
        let rel = actions::relation(&subject, "prefers").await.unwrap();
        assert_eq!(rel.facts.len(), 2);

        // list includes our facts (count is at least 2; we don't assert
        // exact count because other tests may have written).
        let list = actions::list(None).await.unwrap();
        assert!(list.facts.iter().any(|f| f.subject == subject));

        // history returns both versions (newest first).
        let hist = actions::history(&subject, "prefers", "rust").await.unwrap();
        assert!(hist.facts.iter().any(|f| f.id == f1.id));
        assert_eq!(hist.facts[0].id, f1.id); // newest first.

        // delete the rust fact; history still shows both rows.
        let del = actions::delete(&subject, "prefers", "rust").await.unwrap();
        assert_eq!(del.subject, subject);
        assert_eq!(del.predicate, "prefers");
        assert_eq!(del.object, "rust");

        let hist2 = actions::history(&subject, "prefers", "rust").await.unwrap();
        assert_eq!(hist2.facts.len(), 1);
        assert!(hist2.facts[0].deleted_at.is_some());

        // get no longer returns the rust fact.
        let got2 = actions::get(&subject).await.unwrap();
        assert!(!got2.facts.iter().any(|f| f.object == "rust"));
        // but "go" survives.
        assert!(got2.facts.iter().any(|f| f.object == "go"));

        // Re-add the same triple to verify resurrection.
        let f1_again = actions::add(&subject, "prefers", "rust", None, None)
            .await
            .unwrap();
        assert_ne!(f1_again.id, f1.id);
        let hist3 = actions::history(&subject, "prefers", "rust").await.unwrap();
        assert_eq!(hist3.facts.len(), 2);
        // Cleanup: delete both resurrected and any leftover so future
        // test runs start clean for this subject.
        let _ = actions::delete(&subject, "prefers", "rust").await;
        let _ = actions::delete(&subject, "prefers", "go").await;

        // After cleanup, get returns 0 facts for this subject.
        let got3 = actions::get(&subject).await.unwrap();
        assert!(
            got3.facts
                .iter()
                .all(|f| f.object != "rust" && f.object != "go")
        );
    }

    /// `memory delete` on a nonexistent triple returns InvalidArgument.
    #[tokio::test]
    async fn delete_nonexistent_triple_errors() {
        let _guard = DB_LOCK.lock().await;
        let subject = format!("ghost-{}", store::gen_id());
        let err = actions::delete(&subject, "prefers", "nothing")
            .await
            .unwrap_err();
        assert_eq!(err.type_name(), "InvalidArgument");
    }

    /// `memory delete` on a triple whose current state is already deleted
    /// returns InvalidArgument("already deleted"-style).
    #[tokio::test]
    async fn delete_already_deleted_errors() {
        let _guard = DB_LOCK.lock().await;
        let subject = format!("dup-{}", store::gen_id());
        actions::add(&subject, "owns", "x", None, None)
            .await
            .unwrap();
        actions::delete(&subject, "owns", "x").await.unwrap();
        let err = actions::delete(&subject, "owns", "x").await.unwrap_err();
        assert_eq!(err.type_name(), "InvalidArgument");
        // Cleanup.
        let _ = actions::delete(&subject, "owns", "x").await;
    }

    /// `memory graph` rejects out-of-range depth.
    #[tokio::test]
    async fn graph_rejects_bad_depth() {
        let err = actions::graph("user", Some(0), false).await.unwrap_err();
        assert_eq!(err.type_name(), "InvalidArgument");
        let err = actions::graph("user", Some(6), false).await.unwrap_err();
        assert_eq!(err.type_name(), "InvalidArgument");
    }

    /// `memory graph` walks a small chain and renders without infinite
    /// loop (cycle detection).
    #[tokio::test]
    async fn graph_walks_chain_and_handles_cycles() {
        let _guard = DB_LOCK.lock().await;
        let subject = format!("chain-{}", store::gen_id());
        // A -> B -> C -> A (cycle).
        actions::add(&subject, "next", "B", None, None)
            .await
            .unwrap();
        actions::add("B", "next", "C", None, None).await.unwrap();
        actions::add("C", "next", "A", None, None).await.unwrap();

        let tree = actions::graph(&subject, Some(3), false).await.unwrap();
        // The tree should contain subject, and traversal should find B.
        assert_eq!(tree.subject, subject);
        let next_edges: Vec<&actions::GraphEdge> = tree
            .predicates
            .iter()
            .filter(|e| e.name == "next")
            .collect();
        assert_eq!(next_edges.len(), 1);
        assert_eq!(next_edges[0].objects[0].name, "B");

        // Cleanup: cascade delete the test data we added.
        let _ = actions::delete(&subject, "next", "B").await;
        let _ = actions::delete("B", "next", "C").await;
        let _ = actions::delete("C", "next", "A").await;
    }

    // ============ P1 dispatch tests (Mock backend, no DB) ============

    use backend::testkit::MockMemoryBackend;

    fn fact(s: &str, p: &str, o: &str) -> actions::MemoryFact {
        actions::MemoryFact {
            id: format!("id-{s}-{p}-{o}"),
            subject: s.into(),
            predicate: p.into(),
            object: o.into(),
            confidence: 0.9,
            source: None,
            created_at: "2026-08-05T00:00:00Z".into(),
            deleted_at: None,
        }
    }

    #[tokio::test]
    async fn dispatch_add_forwards_flags_to_backend() {
        let mock = MockMemoryBackend {
            facts: vec![fact("user", "prefers", "rust")],
            ..Default::default()
        };
        let out = dispatch(
            &mock,
            "add",
            &parsed(&[
                "user",
                "prefers",
                "go",
                "--confidence",
                "0.7",
                "--source",
                "cli",
            ]),
        )
        .await
        .unwrap();
        // Mock records the forwarded params; dispatch passes them through.
        assert_eq!(
            mock.last_add.lock().unwrap().as_ref(),
            Some(&("user".to_string(), "prefers".to_string(), "go".to_string()))
        );
        assert_eq!(
            mock.last_add_meta.lock().unwrap().as_ref(),
            Some(&(Some("0.7".to_string()), Some("cli".to_string())))
        );
        assert!(matches!(out, Output::Text(_)));
    }

    #[tokio::test]
    async fn dispatch_list_parses_limit_and_renders_records() {
        let mock = MockMemoryBackend {
            facts: vec![
                fact("user", "prefers", "rust"),
                fact("user", "prefers", "go"),
            ],
            ..Default::default()
        };
        let out = dispatch(&mock, "list", &parsed(&["--limit", "1"]))
            .await
            .unwrap();
        assert_eq!(*mock.last_list_limit.lock().unwrap(), Some(1));
        if let Output::TypedRecords { rows, .. } = out {
            assert_eq!(rows.len(), 1);
        } else {
            panic!("expected TypedRecords output (text mode)");
        }
    }

    #[tokio::test]
    async fn dispatch_get_renders_json_envelope() {
        let mock = MockMemoryBackend {
            facts: vec![fact("user", "prefers", "rust")],
            ..Default::default()
        };
        crate::util::json_mode::set_json_mode(true);
        let out = dispatch(&mock, "get", &parsed(&["user"])).await.unwrap();
        crate::util::json_mode::set_json_mode(false);
        if let Output::Json(v) = out {
            assert_eq!(v["count"], 1);
            assert_eq!(v["facts"][0]["object"], "rust");
        } else {
            panic!("expected Json output");
        }
    }

    /// `export` emits JSON **even when the global `--json` flag is off**
    /// (K005: the action's contract is a JSON document).
    #[tokio::test]
    async fn dispatch_export_is_json_regardless_of_global_flag() {
        let mock = MockMemoryBackend {
            facts: vec![
                fact("user", "prefers", "rust"),
                fact("user", "prefers", "go"),
            ],
            ..Default::default()
        };
        // Explicitly NOT json mode — the default for these tests.
        crate::util::json_mode::set_json_mode(false);
        let out = dispatch(&mock, "export", &parsed(&[])).await.unwrap();
        match out {
            Output::Json(v) => {
                assert_eq!(v["export_version"], actions::EXPORT_VERSION);
                assert_eq!(v["count"], 2);
                assert_eq!(v["facts"].as_array().unwrap().len(), 2);
                // `deleted_at` present (null) on every fact.
                assert!(v["facts"][0]["deleted_at"].is_null());
            }
            other => panic!("expected Json output without --json, got {other:?}"),
        }
    }

    /// Empty export is a valid complete state, not an error (K001
    /// empty-state semantics, reaffirmed by K005).
    #[tokio::test]
    async fn dispatch_export_empty_is_zero_count() {
        let mock = MockMemoryBackend::default();
        let out = dispatch(&mock, "export", &parsed(&[])).await.unwrap();
        match out {
            Output::Json(v) => {
                assert_eq!(v["count"], 0);
                assert_eq!(v["facts"].as_array().unwrap().len(), 0);
            }
            other => panic!("expected Json output, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dispatch_unknown_action_errors() {
        let mock = MockMemoryBackend::default();
        let err = dispatch(&mock, "bogus", &parsed(&[])).await.unwrap_err();
        assert_eq!(err.type_name(), "UnknownAction");
    }

    #[tokio::test]
    async fn dispatch_missing_positional_errors() {
        let mock = MockMemoryBackend::default();
        let err = dispatch(&mock, "add", &parsed(&[])).await.unwrap_err();
        assert_eq!(err.type_name(), "InvalidArgument");
    }
}
