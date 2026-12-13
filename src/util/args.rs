//! CLI argument parsing utilities.
//!
//! [`ParsedArgs`] is the interface modules consume. It used to be produced by
//! flattening clap's `ArgMatches` back into a `Vec<String>` and re-parsing it
//! here, which meant every flag name existed twice (once in the spec, once in a
//! `flags.get("...")` call) and the round-trip was lossy: booleans came back as
//! the string `"true"`, and a value starting with `-` needed an `--k=v` escape
//! to survive.
//!
//! It is now built at the boundary by two readers, both driven by the same
//! `ActionArgSpec` that built the clap tree: `cli::matches_to_parsed_args` reads
//! clap's result, and `mcp::tool_registry::args_from_json` reads a tool call's
//! JSON. Both produce this one type, so a module cannot tell them apart.
//! See [F021](../../docs/adr/F021-parsed-args.md).

use std::collections::HashMap;

/// Arguments for one action, already separated by role.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedArgs {
    /// Single-value flags. A boolean switch is present with the value `"true"`.
    flags: HashMap<String, String>,
    /// Repeatable flags, in the order given (`--prop a:B --prop c:D`).
    multi: Vec<(String, String)>,
    /// Positional arguments, in order.
    positional: Vec<String>,
}

impl ParsedArgs {
    /// Build from already-separated parts. Used by the clap and JSON readers.
    pub fn from_parts(
        flags: HashMap<String, String>,
        multi: Vec<(String, String)>,
        positional: Vec<String>,
    ) -> Self {
        Self {
            flags,
            multi,
            positional,
        }
    }

    /// Build from `--flag value` argv, for tests and the MCP echo path.
    ///
    /// Production never needs this: the CLI reads clap's `ArgMatches` and MCP
    /// reads its JSON arguments, both producing this type directly.
    #[cfg(test)]
    pub fn from_argv(args: &[&str], repeatable: &[&str]) -> Self {
        let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        Self::parse(&owned, repeatable)
    }

    /// Parse `--flag value` style arguments.
    ///
    /// Key contract: a token following `--flag` is that flag's value only when
    /// it does not itself start with `--`. See
    /// [R005](../../docs/adr/R005-parse-simple-args.md).
    ///
    /// - `--limit 10`      → limit=10, because "10" does not start with `--`
    /// - `--limit --other` → limit=true (boolean), because "--other" is a flag
    /// - `--limit -1`      → limit="-1", single-dash tokens are values
    ///
    /// `repeatable` names the flags allowed to appear more than once; their
    /// occurrences are collected into [`ParsedArgs::multi`] in order. Note's
    /// `--prop` needs this, and it was the only reason that module carried a
    /// private copy of this parser.
    #[cfg(test)]
    pub fn parse(args: &[String], repeatable: &[&str]) -> Self {
        let mut flags = HashMap::new();
        let mut multi = Vec::new();
        let mut positional = Vec::new();
        let mut i = 0;
        while i < args.len() {
            let a = &args[i];
            if let Some(stripped) = a.strip_prefix("--") {
                let (key, value) = if let Some((k, v)) = stripped.split_once('=') {
                    (k.to_string(), v.to_string())
                } else if i + 1 < args.len() && !args[i + 1].starts_with("--") {
                    i += 1;
                    (stripped.to_string(), args[i].clone())
                } else {
                    (stripped.to_string(), "true".to_string())
                };
                if repeatable.contains(&key.as_str()) {
                    multi.push((key.clone(), value.clone()));
                }
                flags.insert(key, value);
            } else {
                positional.push(a.clone());
            }
            i += 1;
        }
        Self {
            flags,
            multi,
            positional,
        }
    }

    // ---- readers ----

    /// The raw value of a flag, if present.
    pub fn get(&self, name: &str) -> Option<&String> {
        self.flags.get(name)
    }

    /// The flag's value as a `&str`.
    pub fn get_str(&self, name: &str) -> Option<&str> {
        self.flags.get(name).map(|s| s.as_str())
    }

    /// A flag's value parsed into `T`, or `None` when absent.
    pub fn parse_flag<T: std::str::FromStr>(&self, name: &str) -> Option<T> {
        self.flags.get(name).and_then(|v| v.parse().ok())
    }

    /// Insert or overwrite a flag value. Used by the dispatcher to inject a
    /// global flag (--account) after the action's own flags are read.
    pub fn set_flag(&mut self, name: &str, value: String) {
        self.flags.insert(name.to_string(), value);
    }

    /// Whether a flag is present at all (booleans land here).
    #[cfg(test)]
    pub fn has(&self, name: &str) -> bool {
        self.flags.contains_key(name)
    }

    /// The positional arguments, in order.
    pub fn positional(&self) -> &[String] {
        &self.positional
    }

    /// The first positional argument, if any.
    pub fn positional_first(&self) -> Option<&String> {
        self.positional.first()
    }

    /// Every occurrence of a repeatable flag, in order.
    pub fn multi(&self, name: &str) -> impl Iterator<Item = &String> {
        self.multi
            .iter()
            .filter(move |(k, _)| k == name)
            .map(|(_, v)| v)
    }

    /// Iterate every single-value flag (used by tests and the MCP echo path).
    pub fn flags(&self) -> &HashMap<String, String> {
        &self.flags
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    // ---- ParsedArgs: the repeatable-flag support note needed ----

    #[test]
    fn repeatable_flags_are_collected_in_order() {
        let parsed = ParsedArgs::parse(
            &argv(&[
                "--title",
                "T",
                "--prop",
                "a:1",
                "--prop=b:2",
                "--prop",
                "c:3",
            ]),
            &["prop"],
        );
        assert_eq!(parsed.get_str("title"), Some("T"));
        let props: Vec<&String> = parsed.multi("prop").collect();
        assert_eq!(props, vec!["a:1", "b:2", "c:3"]);
    }

    #[test]
    fn non_repeatable_flags_do_not_fill_multi() {
        let parsed = ParsedArgs::parse(&argv(&["--title", "T"]), &["prop"]);
        assert_eq!(parsed.multi("prop").count(), 0);
        assert_eq!(parsed.get_str("title"), Some("T"));
    }

    #[test]
    fn has_distinguishes_absent_from_empty() {
        let parsed = ParsedArgs::parse(&argv(&["--all", "--name", ""]), &[]);
        assert!(parsed.has("all"));
        assert!(parsed.has("name"));
        assert!(!parsed.has("missing"));
        assert_eq!(parsed.get_str("name"), Some(""));
    }

    #[test]
    fn parse_flag_converts_and_rejects() {
        let parsed = ParsedArgs::parse(&argv(&["--limit", "10", "--bad", "abc"]), &[]);
        assert_eq!(parsed.parse_flag::<usize>("limit"), Some(10));
        assert_eq!(parsed.parse_flag::<usize>("bad"), None);
        assert_eq!(parsed.parse_flag::<usize>("absent"), None);
    }

    #[test]
    fn positional_helpers() {
        let parsed = ParsedArgs::parse(&argv(&["one", "two"]), &[]);
        assert_eq!(parsed.positional(), ["one", "two"]);
        assert_eq!(parsed.positional_first().map(String::as_str), Some("one"));

        let empty = ParsedArgs::parse(&[], &[]);
        assert!(empty.positional().is_empty());
        assert!(empty.positional_first().is_none());
    }
}
