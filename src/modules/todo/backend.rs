//! Domain types for the `todo` module.
//!
//! These are what storage returns and what `todo/mod.rs` renders — never
//! `Output`, so rendering stays separable from persistence.
//!
//! The action layer used to sit behind a `TodoBackend` trait with a factory.
//! [R019](../../../docs/adr/R019-remove-notion-provider.md) removed the Notion
//! provider, leaving that trait with a single production adapter; it was dropped
//! as a pass-through ([R025](../../../docs/adr/R025-drop-action-backend-trait.md)).
//! The module now reaches the local backend directly.

use serde::{Deserialize, Serialize};

// ============ Status constants ============

/// Status option names (must match the schema created on first use).
pub const STATUS_TODO: &str = "Todo";
pub const STATUS_IN_PROGRESS: &str = "In Progress";
pub const STATUS_DONE: &str = "Done";

// ============ Domain types ============

/// Clean domain model (output to the Agent / terminal).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TodoItem {
    pub id: String,
    pub title: String,
    pub status: String,
    pub due: Option<String>,
    pub priority: Option<String>,
}

/// Result of `add` (local todo). `url` / `database_id` (Notion-only) were
/// removed in v0.13.0 ([R019](../../../docs/adr/R019-remove-notion-provider.md)).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TodoAdded {
    pub id: String,
    pub title: String,
}

/// Result of `start` / `complete`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TodoStatusSet {
    pub id: String,
    pub status: String,
}

/// Result of `delete` (local physical delete; the Notion `archived` flag was removed).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TodoDeleted {
    pub id: String,
    pub title: String,
    pub status: String,
}
