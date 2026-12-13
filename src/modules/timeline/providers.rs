//! TimelineProvider adapters for each source.
//!
//! Each source contributes a **fetch** function that pulls its native records
//! for a window and projects them into [`TimelineEvent`]s. [`Provider`] is the
//! single adapter that satisfies [`TimelineProvider`] for all of them; the
//! per-source differences (which fetch to call, whether it has an account) are
//! data, not six near-identical `impl` blocks.
//!
//! This shape was adopted after the six original structs (`MailProvider`,
//! `CalProvider`, ...) were found to have skeletons-identical bodies: a struct +
//! `new` + a literal `source()` + an `account()` getter + a `sync` that fetched,
//! iterated, and built events. The only genuine variation was the fetch call and
//! the ~10-line field mapping — so that is all that varies now.
//!
//! Dependency direction: timeline -> each module (one-way)
//! [L004](../../../docs/adr/L004-timeline-provider-pull-only.md).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::json;

use crate::config::{
    BookmarkAccount, CalendarAccount, Config, MailAccount, NoteAccount, TodoAccount,
};
use crate::error::Result;
use crate::modules::bookmark::local as bookmark_local;
use crate::modules::calendar;
use crate::modules::email;
use crate::modules::note::local as note_local;
use crate::modules::rss;
use crate::modules::timeline::{TimeWindow, TimelineEvent, TimelineProvider};
use crate::modules::todo::local as todo_local;

/// What a source's fetch produces: its events for one window.
type Fetched = Pin<Box<dyn Future<Output = Result<Vec<TimelineEvent>>> + Send + 'static>>;

/// The single [`TimelineProvider`] adapter. One instance per configured
/// (source, account).
///
/// `fetch` is a closure rather than a fn pointer because each one carries its own
/// account config and (for the remote sources) the shared `Config`.
pub struct Provider {
    source: &'static str,
    account: Option<String>,
    fetch: Box<dyn Fn(&TimeWindow) -> Fetched + Send + Sync>,
}

impl Provider {
    /// Build a provider for one account of `source`.
    fn new(
        source: &'static str,
        account: Option<String>,
        fetch: impl Fn(&TimeWindow) -> Fetched + Send + Sync + 'static,
    ) -> Self {
        Self {
            source,
            account,
            fetch: Box::new(fetch),
        }
    }
}

#[async_trait]
impl TimelineProvider for Provider {
    fn source(&self) -> &'static str {
        self.source
    }

    fn account(&self) -> Option<&str> {
        self.account.as_deref()
    }

    async fn sync(&self, window: &TimeWindow) -> Result<Vec<TimelineEvent>> {
        (self.fetch)(window).await
    }
}

// ============ Timestamp resolution ============

/// Resolve a provider-supplied timestamp string, or record why it could not be
/// resolved.
///
/// Every adapter used to end a parse with `.unwrap_or_else(Utc::now)`, which
/// turns an unparsable date into "this happened just now". That is not a
/// fallback, it is wrong information: it silently reorders the timeline and
/// makes a malformed source indistinguishable from a burst of fresh activity.
/// Skipping the event keeps the log honest — a missing event is visibly
/// missing, an invented timestamp is not
/// ([L001](../../../docs/adr/L001-append-only-event-log.md),
/// [L009](../../../docs/adr/L009-best-effort-sync.md)).
fn resolve_ts(
    source: &str,
    what: &str,
    raw: &str,
    parse: fn(&str) -> Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    let parsed = parse(raw);
    if parsed.is_none() {
        tracing::debug!(
            target: "everyday",
            source,
            field = what,
            value = raw,
            "timeline: unparsable timestamp; skipping the event rather than \
             stamping it with the current time",
        );
    }
    parsed
}

/// Parse an RFC3339 time string.
fn parse_rfc3339(s: &str) -> Option<DateTime<Utc>> {
    crate::util::datetime::parse_rfc3339(s)
}

/// Parse a calendar date-time string into UTC (RFC3339, or a floating value
/// read as local time).
fn parse_naive_dt(s: &str) -> Option<DateTime<Utc>> {
    crate::util::datetime::parse_floating(s)
}

// ============ per-source projections ============

/// Mail: one `received` event per message.
async fn fetch_mail(
    config: &Arc<Config>,
    account: &MailAccount,
    window: &TimeWindow,
) -> Result<Vec<TimelineEvent>> {
    let entries = email::fetch_for_timeline(config, account, window.from, window.to).await?;
    Ok(entries
        .iter()
        .filter_map(|e| {
            // A mail with an unparsable Date header is skipped rather than
            // stamped with the current time.
            let timestamp = resolve_ts("mail", "date", &e.date, parse_mail_date)?;
            let ref_id = format!("{}:{}", account.name, e.uid);
            let summary = format!("From: {}\nFolder: {}", e.from, e.folder);
            let metadata = json!({
                "from": e.from,
                "folder": e.folder,
            });
            Some(TimelineEvent::new(
                "mail",
                Some(&account.name),
                "received",
                timestamp,
                &e.subject,
                &summary,
                &ref_id,
                metadata,
            ))
        })
        .collect())
}

/// Cal: window-filtered `scheduled` events.
async fn fetch_cal(
    config: &Arc<Config>,
    account: &CalendarAccount,
    ignored: &[String],
    window: &TimeWindow,
) -> Result<Vec<TimelineEvent>> {
    let entries = calendar::fetch_for_timeline(config, account, ignored).await?;
    Ok(entries
        .iter()
        .filter_map(|e| {
            let timestamp = parse_naive_dt(&e.start)?;
            // CalDAV returns all calendar events at once, so they must be
            // trimmed to the window the orchestrator passed
            // ([watermark, now+lookahead]) to match WindowRefresh semantics: the
            // orchestrator deletes rows `BETWEEN window.from AND window.to`, so
            // events outside the window must not be written at all
            // [L002](../../../docs/adr/L002-calendar-window-refresh.md).
            if timestamp < window.from || timestamp > window.to {
                return None;
            }
            let summary = format!("{} - {}", e.start, e.end);
            let metadata = json!({
                "calendar": e.href,
                "location": e.location,
                "start": e.start,
                "end": e.end,
            });
            Some(TimelineEvent::new(
                "cal",
                Some(&account.name),
                "scheduled",
                timestamp,
                &e.summary,
                &summary,
                &e.uid,
                metadata,
            ))
        })
        .collect())
}

/// RSS: `published` events, no account.
async fn fetch_rss(config: &Arc<Config>, window: &TimeWindow) -> Result<Vec<TimelineEvent>> {
    let entries = rss::fetch_for_timeline(config, window.from, window.to).await?;
    Ok(entries
        .iter()
        .filter_map(|e| {
            let timestamp = e.published?;
            let ref_id = if e.guid.is_empty() {
                e.link.clone()
            } else {
                e.guid.clone()
            };
            let metadata = json!({
                "feed": e.feed_name,
                "url": e.feed_url,
                "link": e.link,
                "author": e.author,
            });
            Some(TimelineEvent::new(
                "rss",
                None,
                "published",
                timestamp,
                &e.title,
                &e.summary,
                &ref_id,
                metadata,
            ))
        })
        .collect())
}

/// Todo: `created` plus the current status event, and a `deleted` event per
/// soft-deleted row.
async fn fetch_todo(account: &TodoAccount, window: &TimeWindow) -> Result<Vec<TimelineEvent>> {
    let entries = todo_local::fetch_for_timeline(account, window.from, window.to).await?;
    let mut events = Vec::new();
    for e in &entries {
        // `created_at` is the baseline the status-change comparison below
        // depends on, so an unparsable one skips the whole row rather than
        // emitting a `created` event with an invented time.
        let Some(created_ts) = resolve_ts("todo", "created_at", &e.created_at, parse_rfc3339)
        else {
            continue;
        };
        events.push(TimelineEvent::new(
            "todo",
            Some(&account.name),
            "created",
            created_ts,
            &e.title,
            "",
            &e.id,
            json!({
                "status": e.status,
                "due": e.due,
                "priority": e.priority,
            }),
        ));
        // If updated_at is present and differs from created_at, emit a status-change event.
        if !e.updated_at.is_empty()
            && let Some(updated_ts) = parse_rfc3339(&e.updated_at)
            && updated_ts != created_ts
        {
            let event_type = match e.status.as_str() {
                "In Progress" => "started",
                "Done" => "completed",
                _ => "updated",
            };
            events.push(TimelineEvent::new(
                "todo",
                Some(&account.name),
                event_type,
                updated_ts,
                &e.title,
                "",
                &e.id,
                json!({
                    "status": e.status,
                    "due": e.due,
                    "priority": e.priority,
                }),
            ));
        }
    }

    // Deletions (R024): a soft-deleted todo is hidden from every read path,
    // including `fetch_for_timeline`, so without its own event the timeline
    // would freeze it at its last pre-deletion state — showing `In Progress`
    // for a task the user deleted. That is wrong information, not missing
    // data. `fetch_deletions_for_timeline` reads past the current-state view to
    // report it.
    let deletions =
        todo_local::fetch_deletions_for_timeline(account, window.from, window.to).await?;
    for d in &deletions {
        let Some(deleted_ts) = resolve_ts("todo", "deleted_at", &d.deleted_at, parse_rfc3339)
        else {
            continue;
        };
        events.push(TimelineEvent::new(
            "todo",
            Some(&account.name),
            "deleted",
            deleted_ts,
            &d.title,
            "",
            &d.id,
            json!({}),
        ));
    }
    Ok(events)
}

/// Note: `created` plus `updated` when it moved.
async fn fetch_note(account: &NoteAccount, window: &TimeWindow) -> Result<Vec<TimelineEvent>> {
    let entries = note_local::fetch_for_timeline(account, window.from, window.to).await?;
    let mut events = Vec::new();
    for e in &entries {
        let Some(created_ts) = resolve_ts("note", "created_at", &e.created_at, parse_rfc3339)
        else {
            continue;
        };
        events.push(TimelineEvent::new(
            "note",
            Some(&account.name),
            "created",
            created_ts,
            &e.title,
            "",
            &e.id,
            json!({}),
        ));
        if e.updated_at != e.created_at
            && let Some(updated_ts) = parse_rfc3339(&e.updated_at)
        {
            events.push(TimelineEvent::new(
                "note",
                Some(&account.name),
                "updated",
                updated_ts,
                &e.title,
                "",
                &e.id,
                json!({}),
            ));
        }
    }
    Ok(events)
}

/// Bookmark: one `added` event per bookmark.
async fn fetch_bookmark(
    account: &BookmarkAccount,
    window: &TimeWindow,
) -> Result<Vec<TimelineEvent>> {
    let entries = bookmark_local::fetch_for_timeline(account, window.from, window.to).await?;
    Ok(entries
        .iter()
        .filter_map(|e| {
            let timestamp = parse_rfc3339(&e.created_at)?;
            let metadata = json!({
                "url": e.url,
                "tags": e.tags,
            });
            Some(TimelineEvent::new(
                "bookmark",
                Some(&account.name),
                "added",
                timestamp,
                &e.title,
                &e.url,
                &e.id,
                metadata,
            ))
        })
        .collect())
}

/// Parse an RFC 2822 mail date.
fn parse_mail_date(s: &str) -> Option<DateTime<Utc>> {
    crate::util::datetime::parse_rfc2822(s).map(|dt| dt.with_timezone(&Utc))
}

// ============ Provider Registry ============

/// Build the TimelineProvider list (iterating over all configured accounts in config).
///
/// - Mail: one provider per mail account.
/// - Cal: one provider per calendar account.
/// - RSS: a single provider (no account concept).
/// - Todo/Note/Bookmark: one local provider per account (local-only since
///   v0.13.0 — the Notion `OpsLogProvider` and the `add_dual_providers!`
///   macro were removed with the provider, [R019](../../../docs/adr/R019-remove-notion-provider.md)).
pub fn build_providers(config: &Arc<Config>) -> Vec<Box<dyn TimelineProvider>> {
    let mut providers: Vec<Box<dyn TimelineProvider>> = Vec::new();

    for acc in &config.mail.accounts {
        let (cfg, account) = (config.clone(), acc.clone());
        providers.push(Box::new(Provider::new(
            "mail",
            Some(account.name.clone()),
            move |w| {
                let (cfg, account) = (cfg.clone(), account.clone());
                let window = *w;
                Box::pin(async move { fetch_mail(&cfg, &account, &window).await })
            },
        )));
    }

    for acc in &config.calendar.accounts {
        let (cfg, account) = (config.clone(), acc.clone());
        let ignored = acc.ignore_calendars.clone();
        providers.push(Box::new(Provider::new(
            "cal",
            Some(account.name.clone()),
            move |w| {
                let (cfg, account, ignored) = (cfg.clone(), account.clone(), ignored.clone());
                let window = *w;
                Box::pin(async move { fetch_cal(&cfg, &account, &ignored, &window).await })
            },
        )));
    }

    if !config.rss.feeds.is_empty() {
        let cfg = config.clone();
        providers.push(Box::new(Provider::new("rss", None, move |w| {
            let cfg = cfg.clone();
            let window = *w;
            Box::pin(async move { fetch_rss(&cfg, &window).await })
        })));
    }

    for acc in &config.todo.accounts {
        let account = acc.clone();
        providers.push(Box::new(Provider::new(
            "todo",
            Some(account.name.clone()),
            move |w| {
                let (account, window) = (account.clone(), *w);
                Box::pin(async move { fetch_todo(&account, &window).await })
            },
        )));
    }

    for acc in &config.note.accounts {
        let account = acc.clone();
        providers.push(Box::new(Provider::new(
            "note",
            Some(account.name.clone()),
            move |w| {
                let (account, window) = (account.clone(), *w);
                Box::pin(async move { fetch_note(&account, &window).await })
            },
        )));
    }

    for acc in &config.bookmark.accounts {
        let account = acc.clone();
        providers.push(Box::new(Provider::new(
            "bookmark",
            Some(account.name.clone()),
            move |w| {
                let (account, window) = (account.clone(), *w);
                Box::pin(async move { fetch_bookmark(&account, &window).await })
            },
        )));
    }

    providers
}

/// Filter providers by source (`--source mail,cal` keeps only mail and cal providers).
pub fn filter_providers(
    providers: Vec<Box<dyn TimelineProvider>>,
    sources: &[String],
) -> Vec<Box<dyn TimelineProvider>> {
    if sources.is_empty() {
        return providers;
    }
    providers
        .into_iter()
        .filter(|p| sources.iter().any(|s| s == p.source()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RssConfig;
    use crate::modules::todo::backend::TodoBackend;

    // ---- timestamp parsers ----

    #[test]
    fn parse_rfc3339_valid() {
        assert!(parse_rfc3339("2026-07-11T06:30:00+00:00").is_some());
    }

    #[test]
    fn parse_rfc3339_invalid() {
        assert!(parse_rfc3339("not a date").is_none());
    }

    #[test]
    fn parse_naive_dt_rfc3339() {
        assert!(parse_naive_dt("2026-07-11T14:00:00+08:00").is_some());
    }

    #[test]
    fn parse_naive_dt_simple() {
        assert!(parse_naive_dt("2026-07-11 14:00:00").is_some());
    }

    #[test]
    fn parse_naive_dt_date_only() {
        assert!(parse_naive_dt("2026-07-11").is_some());
    }

    #[test]
    fn parse_mail_date_rfc2822() {
        assert!(parse_mail_date("Sat, 11 Jul 2026 14:30:00 +0800").is_some());
    }

    // ---- registry ----

    #[test]
    fn build_providers_empty_config() {
        let config = Arc::new(Config::default());
        assert!(build_providers(&config).is_empty());
    }

    #[test]
    fn filter_providers_by_source() {
        let config = Arc::new(Config {
            rss: RssConfig {
                feeds: vec![crate::config::RssFeed {
                    name: "test".into(),
                    url: "https://example.com/feed".into(),
                    category: None,
                }],
            },
            ..Default::default()
        });
        let providers = build_providers(&config);
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].source(), "rss");

        let filtered = filter_providers(providers, &["mail".to_string()]);
        assert!(filtered.is_empty());
    }

    /// Every configured account yields exactly one provider, tagged with the
    /// right source — the property the six former structs each asserted
    /// implicitly by existing.
    #[test]
    fn build_providers_tags_each_source_and_account() {
        let mut config = Config::default();
        config.todo.accounts.push(crate::config::TodoAccount {
            name: "personal".into(),
            provider: "local".into(),
            db_path: None,
        });
        config.note.accounts.push(crate::config::NoteAccount {
            name: "work".into(),
            provider: "local".into(),
            default_page_id: None,
            db_path: None,
        });
        config
            .bookmark
            .accounts
            .push(crate::config::BookmarkAccount {
                name: "links".into(),
                provider: "local".into(),
                db_path: None,
            });
        let providers = build_providers(&Arc::new(config));

        let tags: Vec<(&str, Option<&str>)> = providers
            .iter()
            .map(|p| (p.source(), p.account()))
            .collect();
        assert_eq!(
            tags,
            vec![
                ("todo", Some("personal")),
                ("note", Some("work")),
                ("bookmark", Some("links")),
            ]
        );
    }

    // ---- todo: real SQLite, end to end ----

    /// A shared in-memory database: the backend and the provider each open their
    /// own pool, and both must see the same rows. A file would work too, but it
    /// would also leak (sqlx closes connections on a background task, so a
    /// synchronous cleanup cannot outrun it).
    ///
    /// The returned `TestDbPath` must stay alive for the test's duration — it
    /// holds the keepalive connection, without which the shared in-memory
    /// database is discarded as soon as the last pool closes.
    async fn seeded_todo_account(
        stem: &str,
    ) -> (
        crate::config::TodoAccount,
        crate::modules::local::TestDbPath,
    ) {
        let db = crate::modules::local::TestDbPath::new(stem).await;
        let account = crate::config::TodoAccount {
            name: "test".into(),
            provider: "local".into(),
            db_path: Some(db.as_str()),
        };
        (account, db)
    }

    fn todo_window() -> TimeWindow {
        TimeWindow {
            from: Utc::now() - chrono::Duration::hours(1),
            to: Utc::now() + chrono::Duration::hours(1),
        }
    }

    #[tokio::test]
    async fn todo_provider_emits_created_and_deleted_events() {
        // Seed through the real backend so the schema/migration path runs.
        let (account, _db) = seeded_todo_account("everyday-todo-provider-test").await;
        let backend = crate::modules::todo::local::LocalTodoBackend::new(account.clone());
        let keep = backend.add("保留的任务", None, None).await.unwrap();
        let doomed = backend.add("要删的任务", None, None).await.unwrap();
        backend.delete(&doomed.id).await.unwrap();

        let events = fetch_todo(&account, &todo_window()).await.unwrap();

        // The live todo yields `created`.
        assert!(
            events
                .iter()
                .any(|e| e.event_type == "created" && e.ref_id == keep.id),
            "a live todo must produce a created event"
        );

        // The deleted one yields `deleted`, and **not** a stale live event.
        let deleted: Vec<_> = events
            .iter()
            .filter(|e| e.ref_id == doomed.id && e.event_type == "deleted")
            .collect();
        assert_eq!(deleted.len(), 1, "the deletion must be reported");
        assert_eq!(deleted[0].title, "要删的任务");
        assert!(
            !events
                .iter()
                .any(|e| e.ref_id == doomed.id && e.event_type != "deleted"),
            "a soft-deleted todo must not still look live"
        );
    }

    #[tokio::test]
    async fn todo_provider_emits_no_deleted_event_without_a_deletion() {
        let (account, _db) = seeded_todo_account("everyday-todo-provider-test").await;
        let backend = crate::modules::todo::local::LocalTodoBackend::new(account.clone());
        backend.add("正常任务", None, None).await.unwrap();

        let events = fetch_todo(&account, &todo_window()).await.unwrap();
        assert!(
            events.iter().all(|e| e.event_type != "deleted"),
            "no deletion means no deleted event"
        );
    }
}
