//! Sync cycle engine (ADR F016, ticket t2).
//!
//! One cycle runs three actions **sequentially**:
//! 1. timeline event pull (`orchestrator::run_sync` — providers filtered by
//!    the daemon whitelist),
//! 2. mail envelope-cache sync (**all server folders**, per configured
//!    account — [`email::sync_all_folders`]),
//! 3. rss cache pull (every feed into `rss-items.db`).
//!
//! Failures are recorded per action, never fatal (best-effort, L009 spirit);
//! the next cycle retries. The scheduler sleeps *after* a cycle completes
//! (sleep-after-completion), so a slow cycle never triggers catch-up ticks.
//!
//! `run_cycles` takes the per-cycle work as an injected closure so tests can
//! substitute a counter and assert cadence without touching the network; the
//! cancellation token is the shutdown channel (Ctrl+C / signals, t5).

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::modules::rss::RssBackend;

/// The counters one source reports. Each variant carries exactly the fields
/// that source's JSON object exposes, so the state file and `--json` output
/// keep their per-source shapes (`events` / `folders`+`envelopes` / `items`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceCount {
    Timeline { events: usize },
    Mail { folders: usize, envelopes: usize },
    Rss { items: usize },
}

impl SourceCount {
    /// Human detail, e.g. `12 events` / `3 folders, 40 envelopes` / `9 items`.
    pub fn summary(&self) -> String {
        match self {
            Self::Timeline { events } => format!("{events} events"),
            Self::Mail { folders, envelopes } => {
                format!("{folders} folders, {envelopes} envelopes")
            }
            Self::Rss { items } => format!("{items} items"),
        }
    }
}

/// Outcome of a single sync action within a cycle.
///
/// The state file and both renderers used to consume two parallel schemas for
/// this — `ActionResult` (a union of every source's counters) in the cycle
/// engine and `TimelineSourceState`/`MailSourceState`/`RssSourceState` in the
/// state file — with `DaemonSources::from_cycle` copying field by field between
/// them. One type now serves both; [`ActionResult`] serialises to a per-source
/// object whose extra keys come from its [`SourceCount`] variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionResult {
    pub ok: bool,
    pub counts: SourceCount,
    /// Aggregated error messages (None when ok).
    pub error: Option<String>,
}

impl ActionResult {
    pub fn timeline_ok(events: usize) -> Self {
        Self {
            ok: true,
            counts: SourceCount::Timeline { events },
            error: None,
        }
    }

    pub fn mail_ok(folders: usize, envelopes: usize) -> Self {
        Self {
            ok: true,
            counts: SourceCount::Mail { folders, envelopes },
            error: None,
        }
    }

    pub fn rss_ok(items: usize) -> Self {
        Self {
            ok: true,
            counts: SourceCount::Rss { items },
            error: None,
        }
    }

    /// A failed action of the given shape, with its counters preserved (a mail
    /// sync can fail after syncing some folders).
    pub fn failed(counts: SourceCount, err: impl Into<String>) -> Self {
        Self {
            ok: false,
            counts,
            error: Some(err.into()),
        }
    }

    /// Human detail for the `ok` case.
    pub fn summary(&self) -> String {
        self.counts.summary()
    }
}

// The wire shape is one object per source: `ok`, the variant's counters, and
// `error`. Serialising here rather than deriving keeps the three public JSON
// contracts (t4) in exactly one place.
impl serde::Serialize for ActionResult {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("ok", &self.ok)?;
        match &self.counts {
            SourceCount::Timeline { events } => map.serialize_entry("events", events)?,
            SourceCount::Mail { folders, envelopes } => {
                map.serialize_entry("folders", folders)?;
                map.serialize_entry("envelopes", envelopes)?;
            }
            SourceCount::Rss { items } => map.serialize_entry("items", items)?,
        }
        map.serialize_entry("error", &self.error)?;
        map.end()
    }
}

// Reading the state file back needs the inverse. Which variant it was is
// recoverable from the keys present, which is exactly how the three JSON shapes
// differ.
impl<'de> serde::Deserialize<'de> for ActionResult {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        struct Raw {
            ok: bool,
            error: Option<String>,
            events: Option<usize>,
            folders: Option<usize>,
            envelopes: Option<usize>,
            items: Option<usize>,
        }
        let raw = Raw::deserialize(deserializer)?;
        let counts = match (raw.events, raw.folders, raw.envelopes, raw.items) {
            (Some(events), None, None, None) => SourceCount::Timeline { events },
            (None, folders, envelopes, None) => SourceCount::Mail {
                folders: folders.unwrap_or(0),
                envelopes: envelopes.unwrap_or(0),
            },
            (None, None, None, Some(items)) => SourceCount::Rss { items },
            // Ambiguous or absent counters: treat as an empty timeline result,
            // which is what a state file written by an older version degrades to.
            _ => SourceCount::Timeline { events: 0 },
        };
        Ok(Self {
            ok: raw.ok,
            counts,
            error: raw.error,
        })
    }
}

/// Result of one full sync cycle (three actions, sequential). An action is
/// `None` when it was skipped by the sources whitelist.
#[derive(Debug, Clone, Default)]
pub struct CycleResult {
    pub started_at: DateTime<Utc>,
    pub timeline: Option<ActionResult>,
    pub mail: Option<ActionResult>,
    pub rss: Option<ActionResult>,
}

impl CycleResult {
    /// True when every *executed* action succeeded (skipped actions don't count).
    pub fn ok(&self) -> bool {
        all_ok([
            self.timeline.as_ref().map(|a| a.ok),
            self.mail.as_ref().map(|a| a.ok),
            self.rss.as_ref().map(|a| a.ok),
        ])
    }

    /// Events written by the timeline pull (0 when skipped).
    pub fn timeline_events(&self) -> usize {
        match self.timeline.as_ref().map(|a| &a.counts) {
            Some(SourceCount::Timeline { events }) => *events,
            _ => 0,
        }
    }

    /// Folders synced by the mail action (0 when skipped).
    pub fn mail_folders(&self) -> usize {
        match self.mail.as_ref().map(|a| &a.counts) {
            Some(SourceCount::Mail { folders, .. }) => *folders,
            _ => 0,
        }
    }

    /// Envelopes added by the mail action (0 when skipped).
    pub fn mail_envelopes(&self) -> usize {
        match self.mail.as_ref().map(|a| &a.counts) {
            Some(SourceCount::Mail { envelopes, .. }) => *envelopes,
            _ => 0,
        }
    }

    /// Items pulled by the rss action (0 when skipped).
    pub fn rss_items(&self) -> usize {
        match self.rss.as_ref().map(|a| &a.counts) {
            Some(SourceCount::Rss { items }) => *items,
            _ => 0,
        }
    }
}

/// "Did every action that actually ran succeed?" — the one definition.
///
/// `None` means the action was skipped (filtered out by the sources whitelist)
/// and does not count as failure; only `Some(false)` does.
///
/// The question was previously answered in two places with different code:
/// [`CycleResult::ok`] here and `DaemonState::update_cycle` in `daemon::state`,
/// which is how the state file and the cycle's own verdict could drift apart.
pub fn all_ok(actions: [Option<bool>; 3]) -> bool {
    actions.into_iter().flatten().all(|ok| ok)
}

fn extend_mail_errors(errors: &mut Vec<String>, folder_errors: Vec<(String, String)>) {
    errors.extend(
        folder_errors
            .into_iter()
            .map(|(folder, message)| format!("mail {folder}: {message}")),
    );
}

/// Run one sync cycle.
///
/// `sources` is the daemon whitelist (empty = all). Semantics (ADR F016): a
/// whitelisted source turns on both its timeline provider *and* its cache
/// action. The timeline pull always runs (its providers are filtered by
/// `run_sync`); the mail/rss cache actions run when `sources` is empty or
/// contains the matching name.
pub async fn run_cycle(config: &Arc<Config>, sources: &[String]) -> CycleResult {
    let started_at = Utc::now();
    let mut result = CycleResult {
        started_at,
        ..CycleResult::default()
    };

    // 1. timeline event pull (reuses the orchestrator; providers filtered by `sources`).
    result.timeline = Some(
        match crate::modules::timeline::orchestrator::run_sync(config, sources, None).await {
            Ok(out) => {
                use crate::modules::timeline::ProviderStatus;
                let events: usize = out.results.iter().map(|r| r.events_count).sum();
                let failed: Vec<String> = out
                    .results
                    .iter()
                    .filter_map(|r| match &r.status {
                        ProviderStatus::Failed(m) => Some(format!("{}: {m}", r.source)),
                        _ => None,
                    })
                    .collect();
                if failed.is_empty() {
                    ActionResult::timeline_ok(events)
                } else {
                    ActionResult::failed(SourceCount::Timeline { events }, failed.join("; "))
                }
            }
            Err(e) => ActionResult::failed(
                SourceCount::Timeline { events: 0 },
                format!("timeline: {e}"),
            ),
        },
    );

    // 2. mail cache: all server folders for every configured account.
    if sources.is_empty() || sources.iter().any(|s| s == "mail") {
        let mut folders = 0usize;
        let mut envelopes = 0usize;
        let mut errors = Vec::new();
        for account in &config.mail.accounts {
            match crate::modules::email::sync_all_folders(account).await {
                Ok(stats) => {
                    folders += stats.folders_synced;
                    envelopes += stats.envelopes_added;
                    extend_mail_errors(&mut errors, stats.errors);
                }
                Err(e) => {
                    errors.push(format!("mail {}: {e}", account.name));
                }
            }
        }
        let counts = SourceCount::Mail { folders, envelopes };
        result.mail = Some(if errors.is_empty() {
            ActionResult::mail_ok(folders, envelopes)
        } else {
            ActionResult::failed(counts, errors.join("; "))
        });
    }

    // 3. rss cache: pull every feed into rss-items.db.
    if sources.is_empty() || sources.iter().any(|s| s == "rss") {
        let backend = crate::modules::rss::RealRssBackend::new(config.rss_module_config());
        let mut items = 0usize;
        let mut first_err: Option<String> = None;
        for feed in &config.rss.feeds {
            match backend.fetch(&feed.name, 100).await {
                Ok(entries) => items += entries.len(),
                Err(e) => {
                    first_err.get_or_insert_with(|| format!("rss {}: {e}", feed.name));
                }
            }
        }
        result.rss = Some(match first_err {
            Some(err) => ActionResult::failed(SourceCount::Rss { items }, err),
            None => ActionResult::rss_ok(items),
        });
    }

    result
}

/// Scheduler options for [`run_cycles`].
pub struct CycleLoopOptions {
    /// Run exactly one cycle then return (`daemon run --once`).
    pub once: bool,
    /// Sleep between cycles (sleep-after-completion; ignored when `once`).
    pub interval: Duration,
    /// Cancels the loop (Ctrl+C / signals, t5).
    pub shutdown: CancellationToken,
}

/// Number of completed cycles in the last run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CycleLoopStats {
    pub cycles: u64,
}

/// Sleep for `interval`, or stop when `shutdown` fires — whichever comes first.
///
/// Returns `true` when the loop should continue.
///
/// This is the resident-loop tail shared by the sync cycle ([`run_cycles`]) and
/// the task scheduler ([`crate::modules::task::scheduler::run_loop`]). Both had
/// their own hand-written `tokio::select! { sleep => {}, cancelled => break }` —
/// the kind of duplication that quietly diverges: one of the two loops had
/// cadence tests and the other had none.
///
/// The wait happens **after** a pass completes, never concurrently with it, so a
/// slow pass cannot accumulate a backlog of catch-up ticks.
pub async fn wait_or_stop(interval: Duration, shutdown: &CancellationToken) -> bool {
    if shutdown.is_cancelled() {
        return false;
    }
    tokio::select! {
        _ = tokio::time::sleep(interval) => true,
        _ = shutdown.cancelled() => false,
    }
}

/// Run the cycle loop with sleep-after-completion semantics.
///
/// `run_one(cycle_index)` is injected so tests can substitute a counter and
/// assert cadence without touching the network. The loop:
/// 1. runs one cycle,
/// 2. returns immediately when `opts.once`,
/// 3. otherwise waits `opts.interval` **or** until `opts.shutdown` is
///    cancelled — whichever comes first — then loops.
pub async fn run_cycles<F, Fut>(mut run_one: F, opts: CycleLoopOptions) -> CycleLoopStats
where
    F: FnMut(u64) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut cycles = 0u64;
    loop {
        run_one(cycles).await;
        cycles += 1;
        if opts.once {
            break;
        }
        if !wait_or_stop(opts.interval, &opts.shutdown).await {
            break;
        }
    }
    CycleLoopStats { cycles }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[tokio::test]
    async fn once_runs_single_cycle() {
        let counter = StdArc::new(AtomicU64::new(0));
        let c = counter.clone();
        let stats = run_cycles(
            move |_| {
                let c = c.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                }
            },
            CycleLoopOptions {
                once: true,
                interval: Duration::from_millis(10),
                shutdown: CancellationToken::new(),
            },
        )
        .await;
        assert_eq!(stats.cycles, 1);
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn resident_loop_runs_until_cancelled() {
        let counter = StdArc::new(AtomicU64::new(0));
        let c = counter.clone();
        let shutdown = CancellationToken::new();
        let cancel = shutdown.clone();
        let task = tokio::spawn(async move {
            run_cycles(
                move |_| {
                    let c = c.clone();
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                    }
                },
                CycleLoopOptions {
                    once: false,
                    interval: Duration::from_millis(20),
                    shutdown,
                },
            )
            .await
        });
        // Let at least two cycles complete, then cancel.
        tokio::time::sleep(Duration::from_millis(55)).await;
        cancel.cancel();
        let stats = task.await.unwrap();
        assert!(stats.cycles >= 2, "cycles: {}", stats.cycles);
        assert!(counter.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn resident_loop_sleeps_after_completion() {
        // A slow cycle (10ms work) + 30ms interval must yield ~2 cycles in
        // ~90ms — the interval is added *after* the cycle, never caught up.
        let started = std::time::Instant::now();
        let counter = StdArc::new(AtomicU64::new(0));
        let c = counter.clone();
        let shutdown = CancellationToken::new();
        let cancel = shutdown.clone();
        let task = tokio::spawn(async move {
            run_cycles(
                move |_| {
                    let c = c.clone();
                    async move {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        c.fetch_add(1, Ordering::SeqCst);
                    }
                },
                CycleLoopOptions {
                    once: false,
                    interval: Duration::from_millis(30),
                    shutdown,
                },
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(90)).await;
        cancel.cancel();
        let stats = task.await.unwrap();
        let elapsed = started.elapsed();
        assert!(
            stats.cycles >= 1 && stats.cycles <= 3,
            "cycles: {} in {elapsed:?}",
            stats.cycles
        );
    }

    #[tokio::test]
    async fn cancel_during_sleep_prevents_next_cycle() {
        // t5: a stop arriving in the sleep gap must break the loop — the
        // current cycle already ran, the next one must never start.
        let counter = StdArc::new(AtomicU64::new(0));
        let c = counter.clone();
        let shutdown = CancellationToken::new();
        let cancel = shutdown.clone();
        let task = tokio::spawn(async move {
            run_cycles(
                move |_| {
                    let c = c.clone();
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                    }
                },
                CycleLoopOptions {
                    once: false,
                    // Long sleep so the cancel lands squarely inside it.
                    interval: Duration::from_secs(3600),
                    shutdown,
                },
            )
            .await
        });
        // Wait for cycle 1 to finish, then cancel during the sleep.
        while counter.load(Ordering::SeqCst) < 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        cancel.cancel();
        let stats = task.await.unwrap();
        assert_eq!(stats.cycles, 1, "no next cycle after cancel in sleep");
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn sources_whitelist_gates_cache_actions() {
        // Pure whitelist logic: empty = all, otherwise exact match.
        assert!(sources_include(&[], "mail"));
        assert!(sources_include(&["mail".into(), "rss".into()], "rss"));
        assert!(!sources_include(&["mail".into()], "cal"));
    }

    #[test]
    fn mail_errors_include_every_failed_folder() {
        let mut errors = Vec::new();
        extend_mail_errors(
            &mut errors,
            vec![
                ("Junk".into(), "select failed".into()),
                ("Sent".into(), "fetch failed".into()),
            ],
        );
        assert_eq!(
            errors.join("; "),
            "mail Junk: select failed; mail Sent: fetch failed"
        );
    }

    fn sources_include(sources: &[String], name: &str) -> bool {
        sources.is_empty() || sources.iter().any(|s| s == name)
    }

    // ---- the shared "did this cycle succeed?" rule ----

    #[test]
    fn all_ok_ignores_skipped_actions() {
        // A source filtered out by the whitelist (`None`) is not a failure.
        assert!(all_ok([Some(true), None, Some(true)]));
        assert!(all_ok([None, None, None]));
    }

    #[test]
    fn all_ok_is_false_when_any_executed_action_failed() {
        assert!(!all_ok([Some(true), Some(false), None]));
        assert!(!all_ok([Some(false), Some(false), Some(false)]));
    }

    #[test]
    fn cycle_result_ok_agrees_with_all_ok() {
        let mut result = CycleResult {
            timeline: Some(ActionResult::timeline_ok(3)),
            // mail skipped, rss succeeded
            rss: Some(ActionResult::rss_ok(1)),
            ..CycleResult::default()
        };
        assert!(result.ok());
        result.mail = Some(ActionResult::failed(
            SourceCount::Mail {
                folders: 0,
                envelopes: 0,
            },
            "boom",
        ));
        assert!(!result.ok(), "an executed failure flips the verdict");
    }

    // ---- the shared wait-or-stop tail ----

    #[tokio::test]
    async fn wait_or_stop_returns_true_after_the_interval() {
        let shutdown = CancellationToken::new();
        let continued = wait_or_stop(Duration::from_millis(10), &shutdown).await;
        assert!(continued);
    }

    #[tokio::test]
    async fn wait_or_stop_returns_false_when_already_cancelled() {
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        // Must not wait the interval at all.
        let started = std::time::Instant::now();
        let continued = wait_or_stop(Duration::from_secs(3600), &shutdown).await;
        assert!(!continued);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "a pre-cancelled loop must not sleep first"
        );
    }

    #[tokio::test]
    async fn wait_or_stop_returns_false_when_cancelled_during_the_wait() {
        let shutdown = CancellationToken::new();
        let cancel = shutdown.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            cancel.cancel();
        });
        let continued = wait_or_stop(Duration::from_secs(3600), &shutdown).await;
        assert!(!continued);
    }
}
