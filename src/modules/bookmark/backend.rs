//! Domain types for the `bookmark` module.
//!
//! These are what storage returns and what `bookmark/mod.rs` renders — never
//! `Output`, so rendering stays separable from persistence.
//!
//! The action layer used to sit behind a `BookmarkBackend` trait with a factory.
//! [R019](../../../docs/adr/R019-remove-notion-provider.md) removed the Notion
//! provider, leaving that trait with a single production adapter; it was dropped
//! as a pass-through ([R025](../../../docs/adr/R025-drop-action-backend-trait.md)).
//! The module now reaches the local backend directly.

use serde::{Deserialize, Serialize};

// ============ Domain types ============

/// Clean domain model (output to the Agent / terminal).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookmarkItem {
    pub id: String,
    pub url: String,
    pub title: String,
    pub tags: Vec<String>,
}

/// Result of `add` (local bookmark). `database_id` (Notion-only) was removed
/// in v0.13.0 ([R019](../../../docs/adr/R019-remove-notion-provider.md)).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookmarkAdded {
    pub id: String,
    pub url: String,
    pub title: String,
    pub tags: Vec<String>,
}
