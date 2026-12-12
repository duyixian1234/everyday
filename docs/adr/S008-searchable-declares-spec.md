# ADR S008: `Searchable` providers declare a `LocalSearchSpec`; the matcher lives in one place

**Status**: Accepted

**Date**: 2026-12-12

**Deciders**: Everyday Architecture Review (improve-codebase-architecture session)

---

## Context

[S001](S001-search-architecture.md) gave every searchable module one trait:
`module_name()` plus `search(&SearchQuery, &Config)`. It is a genuinely deep
seam from the aggregator's side — seven very different providers (six SQLite
tables, one lazily-refreshed in-memory calendar cache) sit behind two methods,
and [`SearchRegistry`](../../src/search.rs) fans out, merges and caps without
knowing any of them.

From the **provider's** side the seam hid nothing. Because the trait declared
only "give me hits", every provider re-derived the whole contract:

- tokenising and the OR-of-tokens predicate, hand-built per module
  (`lower(col) GLOB ?N` written out inline in six places);
- the GLOB metacharacter guard (`* ? [ ]`), restated in each;
- `const SEARCH_PER_MODULE_CAP: usize = 50`, declared **six** times, plus a bare
  `50` literal in the mail provider;
- a SQL `ORDER BY` that pre-sorts what the aggregator sorts again;
- the entire `Hit` struct literal, field by field.

The cost is measurable and was paid twice in the recent history:

- [F020](F020-hit-staleness.md) added one boolean to `Hit` and had to touch
  **nine files**, six of them inserting a comment (`// This module's own SQLite
  DB is the source of truth (F020)`) that was byte-identical three times over.
- The helpers written to prevent exactly this drift — `glob_substring` and
  `build_glob_or` — were documented as "the GLOB builder … so every local
  provider can reuse it" and had **zero call sites**. A seam with no adapter is
  not a seam.

[`CalBackend::search`](../../src/modules/calendar.rs) already showed the shape
that works: a **default method** on the trait that owns matching, ranking and
capping, with the implementation supplying only the snapshot. Nothing about
`cal` is special except that it was the one module whose provider was written
after the lesson.

## Decision

**Split the provider contract into "what this module knows" and "how search
works".**

1. **`LocalSearchSpec`** — a declarative struct naming, per module: the `SELECT`
   list, the `FROM` clause (joins included), the matched `columns`, the
   `ORDER BY`, an optional `GROUP BY`, an optional `dedup_by` identity column,
   and the `module` / `kind` to stamp on hits. This is the whole interface a
   SQL-backed provider supplies.

2. **`LocalSearch::run(pool, spec, query, map)`** — one implementation of the
   shared contract. It tokenises, applies the metacharacter guard, numbers
   placeholders, applies the cap, and performs the `module` / `kind` / `stale`
   bookkeeping. The caller's closure supplies only what it alone knows:
   identity, title, snippet, time.

3. **`LocalSearch::where_clause(columns, tokens)`** — the predicate builder, made
   public so the [S003](S003-query-semantics.md) token contract can be asserted
   directly. **The metacharacter guard lives inside it**, not in a caller, so no
   path can hand a wildcard to `GLOB` and widen a user's match.

4. **`PER_MODULE_CAP` is defined once**, in the search module that applies the
   global limit — the module that owns the policy now owns its number.

5. **`HitDraft`** carries the per-entity half of a hit. `Hit` still has no
   `Default` and `stale` is still an explicit field: F020 chose compile failure
   over a silently-wrong provider, and that reasoning stands. Providers simply
   no longer restate a value they do not decide.

6. **Provider-specific recall stays declarative.** Mail matches
   `email_cache::SEARCH_COLUMNS` (subject/from/to — the envelope stores no body,
   the documented divergence in [M006](M006-mail-search-cached.md)); note
   matches title+content; bookmark matches title+url+tag through its join and
   therefore needs a `GROUP BY`. These are data, not code.

## Alternatives considered

### Leave the trait shallow and accept the boilerplate

Honest option: seven providers are not that many, and each is individually
readable. Rejected because the drift is asymmetric — the aggregator's policy
(the cap, the token rule, the staleness default) is what providers keep getting
wrong, and every future policy change pays the seven-file tax again. F020's
nine-file diff was not an anomaly; it was the third instance.

### Put the matcher in the trait as a default method, no spec struct

Closest to what `CalBackend` does, and smaller. Rejected because the providers
differ in *table shape*, not in *algorithm*: without a declarative spec each
module would still hand-write its SQL string, so the `SELECT`/`FROM`/`ORDER BY`
contract would stay duplicated even though the predicate moved. The spec is what
makes "what varies" visible in one screen.

### Keep `Hit` construction in the provider, share only the predicate

Half-measure. It would fix the predicate duplication but leave the
`module`/`kind`/`stale` literal in six places — which is precisely the field set
that F020 had to touch everywhere. Rejected.

### Generate the SQL from column metadata (`PRAGMA table_info`)

Would remove the `SELECT` list entirely. Rejected as speculative: the list is
stable, explicit and readable, and reflected SQL would break the compile-time
column/field correspondence that currently catches a typo in the `map` closure.

### Unify `cal` into the same path

Tempting for symmetry, and re-rejected here for the same reason
[F020](F020-hit-staleness.md) gives: `cal` reads an in-memory snapshot from a
lazily-refreshed cache and is the only provider that can report `stale = true`.
Forcing it through a SQL spec would mean pretending a `SqlitePool` it does not
use. The two paths stay separate, and the separation is the point.

## Consequences

- Adding a field to `Hit` is once again a one-file change for the six local
  providers; adding a provider is one `LocalSearchSpec` plus a four-line
  closure.
- The cap, the token rule and the metacharacter guard have exactly one
  definition each, and each is covered by tests in `search.rs` rather than
  re-derived per module.
- `email_cache::search_envelopes` (cross-account) is deleted — it existed only
  to serve the old mail provider and its behaviour is now the mail spec. Its
  tests were **kept** and re-pointed at `LocalSearch::where_clause` against the
  real envelope table, so the coverage asserts the shipping predicate instead of
  a copy of it. `search_envelopes_scoped` (the `mail search --cached` path) is
  untouched.
- Dedup moved from the cache layer's read-time filter into the spec
  (`dedup_by`), preserving [M008](M008-mail-folder-key-canonicalization.md)'s
  outcome: one physical mail in two folders is one hit, and blank identities
  never merge.
- `CalBackend` is unchanged. Its default `search` was the template for this
  decision, not a casualty of it.

## Cross-references

- [S001](S001-search-architecture.md): the trait and registry this deepens; the
  trait surface is unchanged, only what providers must supply.
- [S002](S002-hit-normalization.md): `Hit`'s field set, which `HitDraft` now
  fills in two halves.
- [S003](S003-query-semantics.md): the token/GLOB contract now implemented once.
- [S004](S004-execution-model.md): the per-module cap this centralises.
- [S005](S005-time-semantics-scope.md): the primary-time choice each spec's
  `ORDER BY` encodes.
- [M006](M006-mail-search-cached.md): the rule that a local search path must
  reuse the existing matcher — this ADR generalises it to every provider.
- [M008](M008-mail-folder-key-canonicalization.md): the reader's-view dedup now
  expressed as `dedup_by`.
- [K003](K003-memory-searchable.md): memory's triple-shaped matching, now a
  three-column spec.
- [F020](F020-hit-staleness.md): the nine-file change that motivated this;
  `Hit`'s no-`Default` discipline is preserved.
