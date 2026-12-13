# ADR R025: Drop the action-layer `Backend` trait from note/todo/bookmark

**Status:** Accepted
**Date:** 2026-12-13
**Supersedes:** [R016](R016-action-backend-di.md), [R018](R018-backend-domain-mocks.md)
**Narrows:** [R017](R017-backend-layout-scope.md)

## Context

[R016](R016-action-backend-di.md) introduced an action-layer `Backend` trait per
module for `note` / `todo` / `bookmark`, with a `for_account` factory that
branched on `account.provider` and returned `Box<dyn NoteBackend>` (etc.). The
motivation was concrete and correct at the time: each module had **two**
implementations — a Notion path that spoke the `notion_client` SDK directly
inside the action code, and a local SQLite path.

[R019](R019-remove-notion-provider.md) removed the Notion provider in v0.13.0.
That deleted one of the two implementations, and with it the reason the seam
existed:

- `for_account` is now literally `Ok(Box::new(LocalNoteBackend::new(account.clone())))`
  — it branches on nothing, reads no credential, and cannot return a second type;
- the only other implementation of each trait is a `#[cfg(test)]` mock;
- `NoteBackend`'s six methods are forwarded 1:1 by `LocalNoteBackend` to free
  functions of the same names in the same file, so the trait adds a layer
  without hiding anything.

Applying the **deletion test**: deleting the trait does not push complexity into
callers, because `execute` is the only caller. Complexity that vanishes on
deletion is a pass-through.

## Decision

Remove the action-layer `Backend` trait, its `for_account` factory, the
`Box<dyn …>` indirection, and the three `testkit` mocks from `note`, `todo` and
`bookmark`. `execute` constructs the local backend directly and calls it.

What is **kept**, because it was R016/R018's real payload and remains sound:

- the **domain structs** (`NoteCreated`, `TodoItem`, `BookmarkAdded`, …) that
  the backends return and the module renders — they are what keeps rendering
  separate from storage, and they carry no `Output`;
- the **`dispatch(backend, action, flags, positional)` shape**, which keeps
  action decoding out of `execute`;
- the **`local.rs` / `mod.rs` file split** from [R017](R017-backend-layout-scope.md).

Behavioural coverage moves from the mocks to real in-memory SQLite
(`local::TestDbPath`, which already existed and is what the module-level tests
use). A mock that asserts a render function's output is a test of the render
function; the real database is the stronger net for the storage half.

## Alternatives considered

### Keep the trait as a hypothetical seam

- "Two adapters justify a seam; one does not." With Notion gone there is one
  production adapter, so the seam is hypothetical. Keeping it costs a `Box<dyn>`
  per command and a mock per module to be maintained.
- **Rejected.**

### Keep the trait but drop the factory

- The factory is the cheapest part (a boxed clone). The cost is the trait's
  method-by-method forwarding and the mock that must implement all of it.
- **Rejected** — solves nothing.

### Keep the trait in case a second provider returns

- Speculative. If one is added, reintroducing a trait with two concrete
  implementations is a mechanical change and *then* it will be a real seam.
- **Rejected** ([YAGNI](../../.rules/02-coding-style.md)).

## Consequences

- ~370 fewer lines across the three modules (traits, factories, forwarding
  impls, three `testkit` modules).
- Adding a note/todo/bookmark action no longer requires editing a trait, its
  impl, and a mock.
- If a non-local provider is ever added, R016's reasoning becomes valid again
  and should be re-read rather than re-derived.
- [R018](R018-backend-domain-mocks.md)'s "in-memory mock implements the trait"
  pattern is retired for these three modules. It remains in force where a trait
  genuinely has multiple implementations or an external boundary (`WebdavClient`,
  `MailBackend`, `CalBackend`, `RssBackend`).

## Cross-references

- The provider removal that invalidated R016: [R019](R019-remove-notion-provider.md)
- File layout still followed: [R017](R017-backend-layout-scope.md)
- Retired mock guidance: [R018](R018-backend-domain-mocks.md)
- Domain-glossary note on Backend vs Provider: `CONTEXT.md` §"Action Backend"
