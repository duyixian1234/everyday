//! Binary-level task module contracts (ADR F017).

mod common;

use common::{CONFIG_DIR_ENV, Fixture};

fn everyday_binary() -> String {
    assert_cmd::cargo::cargo_bin("everyday")
        .to_string_lossy()
        .into_owned()
}

/// The fixture hard-codes the variable name because integration tests cannot
/// import the binary crate. Assert it still matches production.
#[test]
fn the_fixture_env_var_matches_the_production_one() {
    let src = std::fs::read_to_string("src/util/db.rs").unwrap();
    assert!(
        src.contains(&format!("CONFIG_DIR_ENV: &str = \"{CONFIG_DIR_ENV}\"")),
        "`{CONFIG_DIR_ENV}` no longer matches util::db::CONFIG_DIR_ENV"
    );
}

#[test]
fn add_preserves_comments_and_list_remove_are_structured() {
    let fx = Fixture::new("task-config");
    let binary = everyday_binary();
    fx.write_config("# user comment\n[daemon]\nenabled = true # keep\n");

    let out = fx
        .cmd()
        .args(["task", "add", "version", "--command"])
        .arg(&binary)
        .args(["--args=--version", "--capture-output", "true", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let config = std::fs::read_to_string(fx.root().join("config.toml")).unwrap();
    assert!(config.contains("# user comment"));
    assert!(config.contains("enabled = true # keep"));
    assert!(config.contains("[tasks.version]"));

    let rows = fx.run_json(&["task", "list"]);
    assert_eq!(rows[0]["name"], "version");
    assert_eq!(rows[0]["capture_output"], true);

    let value = fx.run_json(&["task", "remove", "version"]);
    assert_eq!(value["history_retained"], true);
}

#[test]
fn run_json_keeps_stdout_clean_and_history_is_durable() {
    let fx = Fixture::new("task-run");
    fx.write_config(&format!(
        "[tasks.version]\ncommand = {}\nargs = \"--version\"\ncapture_output = true\n",
        toml::Value::String(everyday_binary())
    ));

    let out = fx
        .cmd()
        .args(["task", "run", "version", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let value: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("stdout must contain only JSON");
    assert_eq!(value["_result"]["status"], "success");
    assert!(
        String::from_utf8_lossy(&out.stderr).trim().is_empty(),
        "`--json` must not echo child output to stderr; stdout carries the sole _result envelope, got stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );

    let rows = fx.run_json(&["task", "history", "version"]);
    assert_eq!(rows.as_array().map(Vec::len), Some(1));
    assert_eq!(rows[0]["status"], "success");
    assert!(
        rows[0]["stdout"]
            .as_str()
            .is_some_and(|s| s.contains("everyday"))
    );
}

#[test]
fn run_mirrors_nonzero_child_exit() {
    let fx = Fixture::new("task-exit");
    fx.write_config(&format!(
        "[tasks.bad]\ncommand = {}\nargs = \"not-a-command\"\n",
        toml::Value::String(everyday_binary())
    ));

    let out = fx
        .cmd()
        .args(["task", "run", "bad", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["_result"]["status"], "failed");
    assert_eq!(value["_result"]["exit_code"], 2);
}
