//! Domain types for the `note` module.
//!
//! These are what storage returns and what `note/mod.rs` renders — never
//! `Output`, so rendering stays separable from persistence.
//!
//! The action layer used to sit behind a `NoteBackend` trait with a factory.
//! [R019](../../../docs/adr/R019-remove-notion-provider.md) removed the Notion
//! provider, leaving that trait with a single production adapter; it was dropped
//! as a pass-through ([R025](../../../docs/adr/R025-drop-action-backend-trait.md)).
//! The module now reaches the local backend directly.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

// ============ Domain types ============

/// A single search / list row. Local-only since v0.13.0
/// ([R019](../../../docs/adr/R019-remove-notion-provider.md)) — the Notion
/// object-type `kind` discriminator was removed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteSummary {
    pub id: String,
    pub title: String,
    pub updated: String,
}

/// A list row, carrying the page's simplified property map.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteListEntry {
    pub id: String,
    pub title: String,
    pub updated: String,
    pub properties: Map<String, Value>,
}

/// Result of `create` (local note).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteCreated {
    pub id: String,
    pub title: String,
    pub prop_count: usize,
}

/// Result of `read`: body aggregated into Markdown plus the simplified property map.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteRead {
    pub id: String,
    pub title: String,
    pub properties: Map<String, Value>,
    pub content: String,
}

/// Result of `append` (local note: appended line count).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteAppended {
    pub id: String,
    pub appended: usize,
}

/// Result of `update`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteUpdated {
    pub id: String,
    pub updated_count: usize,
}
