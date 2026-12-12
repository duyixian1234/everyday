# ADR L014: An unparsable source timestamp drops the event; the window end is enforced client-side

**Status:** Accepted
**Date:** 2026-12-13

## Context

Every timeline provider converts a module's own data into `TimelineEvent`s. The
timestamp it stamps comes from a *string* the module supplies — an RFC 2822
`Date:` header for mail, `created_at` / `updated_at` / `deleted_at` for the local
modules, a CalDAV local-time string for cal. Parsing can fail.

Four adapters handled that failure the same way:

```rust
let timestamp = parse_rfc3339(&e.created_at).unwrap_or_else(Utc::now);
```

This is not a fallback, it is a fabricated fact. The append-only log
([L001](L001-append-only-event-log.md)) is the system's record of *when things
happened*; stamping an unparsable record with `now()` means:

- the event sorts to the top of every query, so a corrupt or hostile source can
  push its rows into "today" indefinitely;
- a malformed source is indistinguishable from a burst of real activity, so the
  corruption is invisible;
- the same input produces a different stored timestamp on every sync, which
  undermines the natural-key idempotency in [L003](L003-account-first-class-column.md)
  (a re-sync can mint a second row for the same event).

The same review found a second, quieter gap in the same area:
`email::fetch_for_timeline` accepted a `_to: DateTime<Utc>` and **never read it**.
IMAP `SEARCH SINCE` is date-granular (`RFC 3501` §6.4.4 accepts a date, not a
time), so the server returns everything from midnight of the `from` day onward —
routinely past the upper bound the orchestrator computed. The function's
signature claimed a window; only one end of it existed.

## Decision

**1. A source that cannot state when something happened does not get a
timestamp invented for it.** The event is dropped.

`resolve_ts(source, field, raw, parse)` centralises this: it parses, and on
failure logs the offending value at `debug` and returns `None`. The call site
then skips the event (`filter_map` / `let Some(…) else { continue }`).

`debug` rather than `warn` is deliberate: a permanently broken feed would
otherwise emit a warning every sync cycle forever, which trains operators to
ignore the log. The count is observable through the provider's event total
dropping; the individual value is there when someone is already investigating.

**2. Local providers skip the whole row, not just the failing event.** For todo
and note, `created_at` is the baseline their status-change comparison uses
(`updated_at != created_at`). Emitting `created` with an invented time would make
that comparison — and therefore the derived `started` / `completed` / `updated`
event — meaningless too. Losing one row of a degraded local provider
([L008](L008-local-provider-degraded-granularity.md)) is better than emitting a
chain of wrong ones.

**3. The window's end is enforced by the caller of the server, not by the server.**
`fetch_for_timeline` filters the date-granular result against `[from, to]` before
returning. Comparison is on **instants**, so an `+0800` timestamp cannot survive
on its wall-clock date when its UTC instant is outside the window.

An entry whose date does not parse is **kept** by this filter and left for the
provider to judge — deciding what an unusable timestamp means is timeline
vocabulary, and rule 1 is where that decision lives. One policy, one place.

## Alternatives considered

### Keep `unwrap_or_else(Utc::now)` and warn instead

Cheapest change, and it does make the problem visible. Rejected because it still
writes a false timestamp: the warning is transient, the lie is permanent, and
the log is append-only by design — there is no later step that can correct it.

### Reject the whole sync when any timestamp fails

Strongest guarantee, but it contradicts [L009](L009-best-effort-sync.md): one
bad mail must not stop calendar/todo/rss from syncing. Dropping the single event
keeps the blast radius at one record.

### Stamp the event with the sync time but flag it in `metadata`

Preserves the row and makes the fabrication explicit. Rejected as a half-measure
that keeps the natural-key problem (the value changes every sync). If a source
later gains a reliable timestamp, the row would have to be deleted anyway.

### Widen the window type so `to` is optional, matching what the server can do

Honest about IMAP's granularity, and rejected for the opposite reason: `to` has
real meaning for the orchestrator (watermark advance, window-refresh deletes) and
for every other provider. Making it optional at the module boundary would push
IMAP's limitation into six signatures. Filter client-side instead.

### Fetch `SINCE` from a day earlier and let `to` do all the trimming

Would simplify the `from` side. Rejected: it trades a cheap client-side
comparison for extra network payload and extra UID fetches, and the date-granular
`SINCE` already over-includes at the start by at most one day.

## Consequences

- No provider can write an event with a timestamp it did not actually receive.
  A source with broken dates simply contributes fewer events, which is visible in
  `timeline sync`'s per-source count.
- `fetch_for_timeline`'s signature is now true: it returns exactly the events in
  `[from, to]`. Callers that pass a genuine upper bound (the orchestrator, and
  the daemon via it) get what they asked for.
- The drop is unit-tested at the helper level and end-to-end at the window level
  (three cases: inside/just-outside each bound, offset normalisation, unparsable
  kept). Removing the upper-bound comparison makes the boundary test fail with the
  out-of-window entry still present, so the trim is load-bearing rather than
  decorative.
- Known limitation: a source whose timestamps are *consistently* unparsable now
  contributes nothing, where previously it contributed rows with wrong times.
  That is the intended trade — silence is diagnosable, wrong data is not.

## Cross-references

- The append-only log this protects: [L001](L001-append-only-event-log.md).
- The natural key whose idempotency fabricated timestamps undermine:
  [L003](L003-account-first-class-column.md).
- The best-effort policy that forbids failing the whole sync for one record:
  [L009](L009-best-effort-sync.md).
- Local providers' degraded granularity, whose rows rule 2 protects:
  [L008](L008-local-provider-degraded-granularity.md).
- The same "no silent fallback" discipline on the query side:
  [L013](L013-from-explicit-error.md).
- The window the cal provider has always honoured, for contrast:
  [L002](L002-calendar-window-refresh.md).
