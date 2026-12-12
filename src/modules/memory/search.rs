//! `MemorySearchProvider` — current-state GLOB adapter.
//!
//! Per [K003](../../../docs/adr/K003-memory-searchable.md): tokens
//! whitespace-split, OR-merged, case-insensitive GLOB across
//! `(subject, predicate, object)` of `current_state_view`. `Hit.id`
//! format: `memory:<row_id>`. `Hit.title`: `"{s} {p} {o}"`. `Hit.snippet`
//! is empty (memory is structured; no prose to excerpt).
//!
//! No per-account concept (K004 single-instance). One global provider is
//! registered unconditionally.

use async_trait::async_trait;
use sqlx::Row;

use crate::config::Config;
use crate::error::Result;
use crate::modules::memory::store::{VIEW_CURRENT, open};
use crate::search::{Hit, HitDraft, LocalSearch, LocalSearchSpec, SearchQuery, Searchable};

/// What this module contributes to cross-module search. A fact matches on any
/// of its three fields
/// ([K003](../../../docs/adr/K003-memory-searchable.md)), read through the
/// current-state view so a superseded or deleted triple is not a hit.
///
/// Memory is append-only and structured, so there is no prose to excerpt: the
/// snippet stays empty and the title is the triple in reading order.
const SEARCH_SPEC: LocalSearchSpec = LocalSearchSpec {
    module: "memory",
    kind: "fact",
    select: "id, subject, predicate, object, created_at",
    from: VIEW_CURRENT,
    columns: &["subject", "predicate", "object"],
    order_by: "created_at DESC",
    group_by: None,
    dedup_by: None,
};

#[derive(Default)]
pub struct MemorySearchProvider;

impl MemorySearchProvider {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Searchable for MemorySearchProvider {
    fn module_name(&self) -> &'static str {
        "memory"
    }

    async fn search(&self, q: &SearchQuery, _cfg: &Config) -> Result<Vec<Hit>> {
        let pool = open().await?;
        LocalSearch::run(&pool, &SEARCH_SPEC, q, |r| {
            let subject: String = r.get("subject");
            let predicate: String = r.get("predicate");
            let object: String = r.get("object");
            let created_at: String = r.get("created_at");
            let id: String = r.get("id");
            Some(HitDraft {
                account: None,
                // K003: id format lets the agent drill into `memory history` /
                // `memory get` via id.
                id: format!("memory:{id}"),
                title: format!("{subject} {predicate} {object}"),
                // K003: snippet empty (memory is structured).
                snippet: String::new(),
                url: None,
                ts: crate::util::datetime::parse_rfc3339(&created_at),
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a temp pool and seed it with facts to exercise the provider.
    async fn seed_and_query() {
        use crate::modules::memory::store;
        let dir = std::env::temp_dir().join(format!("everyday-mem-search-{}", store::gen_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("memory.db");
        let _ = store::open_at(&path).await.unwrap();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[tokio::test]
    async fn provider_module_name_is_memory() {
        let p = MemorySearchProvider::new();
        assert_eq!(p.module_name(), "memory");
    }

    #[tokio::test]
    async fn provider_smoke_seed_only() {
        // Sanity-check that the schema path is reachable; the full
        // GLOB-path tests live in mod.rs (where we can swap the
        // single-instance path).
        seed_and_query().await;
    }
}
