# ADR F021: `ParsedArgs` replaces the argv round-trip

**Status:** Accepted
**Date:** 2026-12-13
**Amends:** [F007](F007-clap-subcommand-tree.md), [R005](R005-parse-simple-args.md)

## Context

[F007](F007-clap-subcommand-tree.md) made each module declare its CLI surface
as data and had `cli.rs` build the clap tree from it. That part held up: the
spec is genuinely the single source of truth for `--help` and for the MCP tool
schema.

The *value* path did not. After clap parsed the arguments, `matches_to_args`
flattened `ArgMatches` back into a `Vec<String>` (`["--title", "x"]`) and each
module called `parse_simple_args` to rebuild the flag map clap had just built.
So a flag name existed in four places — the `ArgSpec`, the action's `usage`
prose, `matches_to_args`' `match a.kind`, and the module's
`flags.get("title")` — and the round-trip was lossy in two documented ways:

- a boolean switch came back as the string `"true"`, indistinguishable from a
  value flag set to that text;
- a value beginning with `-` (`--args "--release"`) collided with flag syntax
  and needed an `--k=v` escape to survive.

And the escape existed in only one of the two argv encoders: `cli.rs` emitted
`--args=…` for `allow_hyphen_values` flags, while MCP's `args_from_json` always
emitted two tokens. An MCP call passing `--args "--release"` therefore reached
the module re-parsed as a flag.

## Decision

Give the argument path **one representation** and one boundary conversion.

`util::args::ParsedArgs` is what `Executor::execute` receives:

```rust
pub struct ParsedArgs {
    flags: HashMap<String, String>,   // boolean switch => "true"
    multi: Vec<(String, String)>,     // repeatable flags, in order
    positional: Vec<String>,
}
```

It is produced at the boundary by exactly two readers, both driven by the same
`ActionArgSpec`:

- `cli::matches_to_parsed_args` — from clap's `ArgMatches` (the CLI path);
- `mcp::tool_registry::args_from_json` — from a tool call's JSON arguments.

No module sees argv, and `parse_simple_args` is gone: its grammar (single-dash
tokens are values, `--k=v`, bare `--k` is `"true"`) survives, but it now lives
in `ParsedArgs::parse`, used only by tests and the MCP echo path.

The `--k=v` escape disappears with the round-trip it compensated for. A
hyphen-leading value is simply a value in `flags`; there is no re-parse to
confuse it.

## Consequences

- `Executor::execute` takes `&ParsedArgs`. All 18 implementations migrated.
- One boundary per front-end instead of two encoders plus 15 parsers.
- The MCP hyphen bug is fixed by construction: both readers produce the same
  struct, so they cannot disagree about escapes or ordering.
- Module code reads `args.get_str("title")` / `args.positional_first()` instead
  of `flags.get("title")`. Where a function body genuinely needs a flag map
  (many do), it takes `args.flags()` — one local binding, not a parse.
- `note`'s private copy of the parser is deleted; `--prop` is declared
  repeatable in the note spec and collected by the shared implementation.
- [R005](R005-parse-simple-args.md)'s contract is preserved as behaviour but the
  function it described no longer exists; this ADR supersedes it as the
  description of the grammar.
- [F007](F007-clap-subcommand-tree.md)'s data-driven spec is unchanged and
  remains authoritative for `--help` and MCP schemas.

## Alternatives considered

### Keep the round-trip, document the escapes better

- Fixes nothing structural: the two encoders still exist, and every new flag
  still has to be spelled correctly in four places.
- **Rejected.**

### Pass `ArgMatches` itself into `execute`

- Modules would depend on clap, and MCP (which has no `ArgMatches`) would need a
  second trait or a fake.
- **Rejected** — the clap type is a CLI detail, not the module interface.

### Return a typed struct generated per action

- Would need a derive macro per action and a second definition of each flag's
  type; the spec already carries `ArgKind`.
- **Rejected** as more machinery than the problem needs.

## Cross-references

- Data-driven spec this keeps: [F007](F007-clap-subcommand-tree.md)
- Grammar now implemented by `ParsedArgs::parse`: [R005](R005-parse-simple-args.md)
- Thread-local JSON mode (the other half of the CLI contract): [R001](R001-thread-local-json-mode.md)
- MCP projection that shares the spec: [F014](F014-mcp-module.md)
- Context passed alongside args: [F013](F013-request-context-explicit-parameter.md)
