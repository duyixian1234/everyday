# ADR K006: Remove the `memory` module

**Status:** Accepted
**Date:** 2026-12-13
**Supersedes:** [K001](K001-memory-module.md), [K002](K002-memory-graph-query.md),
[K003](K003-memory-searchable.md), [K004](K004-memory-single-instance.md)
**Executes:** [K005](K005-memory-module-deprecation.md)
**Shipped in:** v0.21.0

## Context

[K005](K005-memory-module-deprecation.md) froze the `memory` module in v0.19.0
and deferred its removal to "a later major version", deliberately without
committing to a number. It also shipped `memory export` as the data escape hatch
and left a tripwire table so this ADR would be a checklist rather than an
investigation.

Two things had to be true before removal could proceed:

1. **The escape hatch must have been used.** `memory.db` on the author's machine
   held **2,305 rows of which only 13 were live** — 99.4% soft-deleted, and
   therefore invisible to every current-state query. Deleting the module without
   exporting would have destroyed data that no other path could recover.
2. **The version question must be settled.** K005 refused to name a version;
   this ADR names one.

## Decision

### Removal

Delete `src/modules/memory/` (5 files, 2,196 lines) and every registration of it:

| Site | Change |
|---|---|
| `src/modules/mod.rs` | drop `pub mod memory;`, the registry `insert`, and the `"memory" => (2, name)` sort arm in `health_check_all` |
| `src/modules/search.rs` | drop the unconditional `reg.register(memory::search_provider())`; drop `"memory"` from `SEARCHABLE_MODULES` |
| `src/cli.rs` | drop `memory` from the `long_about` module list |
| `src/modules/sync/mod.rs` | drop `memory.db` from `manifest` and `resolve_remote_target`; drop `("memory", "add" \| "delete")` from `is_write_action` |
| `tests/cli_contract.rs` | drop `memory` from `TOP_LEVEL_COMMANDS` and `MODULE_ACTIONS` |
| `skills/everyday-cli/references/MEMORY.md` | deleted; unlinked from `SKILL.md` and `COMMANDS.md` |

The module's 8 actions (`add` / `get` / `relation` / `list` / `delete` / `graph`
/ `history` / `export`) and the MCP tools projected from them (`memory_*`) are
gone. `everyday memory <anything>` is now an unrecognised-subcommand error.

### Version: v0.21.0, not v1.0.0

This is a **breaking change**, and `tests/cli_contract.rs` says a module removal
requires a major bump. This ADR reads that rule as *"bump the first non-zero
component under the project's current versioning scheme"*, not *"bump the
leading digit"*:

- the project versions at `0.x`. Under semver, for `0.x.y` it is the **minor**
  that signals breakage — `0.21.0` is a breaking release relative to `0.20.3`;
- the repo's own precedent agrees: [R019](R019-remove-notion-provider.md) removed
  the Notion provider, which is the same shape of change, and shipped as
  **v0.13.0**, not v1.0.0;
- K005 explicitly weighed and rejected v1.0.0 as the trigger ("may be
  arbitrarily far away, which makes the number meaningless while still being a
  commitment").

`tests/cli_contract.rs`'s comment is updated in this change to say "bump minor
while below 1.0", so the rule and the practice no longer disagree.

### `memory.db`: export, then delete

K005 left `memory.db`'s fate open (orphan the file, or migrate-then-drop). This
ADR decides **export, verify, delete**:

1. `everyday memory export` → `memory-export-v1.0.0-backup.json` (680 KB,
   `export_version: 1`, `count: 2305`) written to the config directory before
   the module was removed;
2. the dump was read back and cross-checked: `count == facts.len() == 2305`, and
   re-deriving live-ness from `deleted_at` gave 13 live / 2292 deleted, which
   matches `memory list`'s own count of 13;
3. `memory.db` (1.1 MB) and `memory.conflict-*.db` are deleted.

Keeping the file was rejected: after removal nothing in the program can read it,
so it would be a permanently dead 1.1 MB that an operator has to reason about
every time they look at the config directory. R019's `ops-log.db` was left in
place as a harmless orphan, but that file is 16 KB and was already superseded;
this one is 70× larger and its data is now preserved in a portable, documented,
self-describing JSON form.

**Note the upgrade hazard for anyone else:** the export must happen **before**
upgrading. After v0.21.0 the `export` action is gone, and recovering a
`memory.db` requires opening it with `sqlite3` by hand.

### Search: an empty config now yields an empty registry

This is the one behaviour change beyond the removal itself.
`build_registry` previously always registered the memory provider, so a default
config produced a one-provider registry and `everyday search` had a non-empty
candidate set. With memory gone, every provider is account- or feed-bound, so:

- `build_registry_empty_config_has_no_providers` now asserts the registry is
  **empty** (it previously asserted the opposite);
- `query_with_no_providers_returns_no_hits` is new and pins the semantic that
  matters: a query with no providers returns zero hits and zero warnings, **not
  an error**. "No provider ran" must not be conflated with "every provider
  failed", which is the condition that errors
  ([S004](S004-execution-model.md)).

## Alternatives considered

### Keep the module as dead-but-compiled code

- Zero migration risk; `export` remains available indefinitely.
- Rejected: K005 already decided the module has no consumer. Keeping it means
  carrying 2,196 lines, a search provider, three MCP tools, a sync-namespace
  member and a glossary section for something nobody writes to. The whole point
  of the freeze was to reach this endpoint.

### Ship v1.0.0 to satisfy the "major bump" wording literally

- Would satisfy a literal reading of the contract-test comment.
- Rejected: it retires the 0.x scheme on a bookkeeping technicality, and K005
  explicitly declined to make 1.0.0 mean "memory removal". See the version
  section above.

### Orphan `memory.db` in place

- Fewest moving parts; no irreversible step.
- Rejected: an unreadable 1.1 MB file with no reader is worse than a documented,
  portable JSON dump. See the data section above.

### Keep the `memory` entry in the sync namespace for one release

- Would let a not-yet-upgraded peer device keep syncing its `memory.db`.
- Rejected: no such peer can exist in a useful sense — the module is gone, so
  there is nothing on the upgraded side that could incorporate the file. Syncing
  a file that is never read spreads bytes that nothing consumes.

### Keep `memory export` as a standalone top-level command

- Preserves the escape hatch past removal.
- Rejected: it would keep a module's worth of surface (schema, store, action)
  alive to serve one dump of a table that no longer receives writes. The export
  belongs to the module, and the upgrade note above is the honest answer.

## Consequences

- **Breaking**: 1 top-level module and 8 actions removed; 3 MCP tools removed;
  `everyday search --module memory` is now an invalid filter value. Version
  `0.20.3 → 0.21.0`.
- 2,196 lines of source and 37 tests removed; overall test count 659 → 622.
- The config directory loses `memory.db`; the data survives as
  `memory-export-v1.0.0-backup.json` (no `import`, as K005 recorded — recovery
  is manual).
- `sync` now covers four user data files instead of five. A remote directory may
  still contain a stale `memory.db`; it is never requested, because the pull set
  is derived from `resolve_remote_target`, which no longer knows that name.
- `everyday health` no longer has a memory row, and its ordering rule is now
  simply "config first, then alphabetical" — the special-cased last position
  existed only for memory.
- K001–K004 are **Superseded** rather than revised: they described live code,
  and that code is gone. They remain readable as the design record of a module
  that no longer exists.

## Cross-references

- The freeze this executes and its tripwire table: [K005](K005-memory-module-deprecation.md)
- The design record, now historical: [K001](K001-memory-module.md), [K002](K002-memory-graph-query.md), [K003](K003-memory-searchable.md), [K004](K004-memory-single-instance.md)
- Removal precedent and its versioning: [R019](R019-remove-notion-provider.md) (v0.13.0)
- Search execution model whose "all providers failed ⇒ error" rule the new test pins: [S004](S004-execution-model.md)
- Sync namespace from which `memory.db` is withdrawn: [D001](D001-webdav-file-sync.md)
