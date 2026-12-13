//! daemon module integration tests (v0.17.0, ADR F016, ticket t1).
//!
//! These lock the binary-level behaviour of the daemon gate, the state file,
//! anti-reentry, the file log, and graceful shutdown.
//!
//! Config isolation: every test gets a private data directory through
//! `EVERYDAY_CONFIG_DIR` (see `tests/common/mod.rs`). This previously used a
//! per-platform map (`HOME` on macOS, `XDG_CONFIG_HOME` elsewhere) and was
//! gated `#![cfg(not(target_os = "windows"))]`, because `dirs::config_dir()` on
//! Windows reads the known-folder API and ignored those variables — so the
//! daemon had no binary-level coverage on the primary development platform.

mod common;

use std::path::{Path, PathBuf};

use common::Fixture;

/// Path to the daemon state file inside a fixture.
fn state_path_in(root: &Path) -> PathBuf {
    root.join("daemon-state.json")
}

/// Path to daemon.log inside a fixture.
fn daemon_log_in(root: &Path) -> PathBuf {
    root.join("daemon.log")
}

/// Write a raw `daemon-state.json` claiming `pid` is running.
fn write_running_state(root: &Path, pid: u32) {
    std::fs::write(
        state_path_in(root),
        serde_json::json!({
            "pid": pid, "running": true, "enabled": true, "interval_seconds": 900,
            "started_at": "2026-08-13T23:00:00Z", "last_cycle_at": null,
            "cycles": 1, "last_cycle_ok": true, "exit_at": null, "exit_ok": null,
            "sources": {"timeline": null, "mail": null, "rss": null}
        })
        .to_string(),
    )
    .unwrap();
}

/// A long-lived child process whose pid can stand in for a live daemon.
fn spawn_live_child() -> std::process::Child {
    let (bin, args): (&str, &[&str]) = if cfg!(windows) {
        ("cmd", &["/C", "ping -n 60 127.0.0.1 >NUL"])
    } else {
        ("sleep", &["60"])
    };
    std::process::Command::new(bin)
        .args(args)
        .spawn()
        .expect("spawn helper child")
}

fn stop_child(mut child: std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

// ── t1: the `enabled` gate ──

#[test]
fn disabled_daemon_run_exits_1_with_clear_error() {
    let fx = Fixture::new("daemon-disabled");
    fx.write_config("[daemon]\nenabled = false\n");
    let out = fx.run(&["daemon", "run"]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("disabled"),
        "stdout should mention the disabled gate: {stdout}"
    );
}

#[test]
fn disabled_daemon_run_json_error_shape() {
    let fx = Fixture::new("daemon-json");
    fx.write_config("[daemon]\nenabled = false\n");
    let out = fx.run(&["daemon", "run", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    // AgentError JSON envelope (R002): {"error": "...", "message": "..."}.
    assert!(
        stdout.contains("\"error\":\"ConfigError\"") && stdout.contains("disabled"),
        "JSON error envelope expected, got: {stdout}"
    );
}

#[test]
fn disabled_daemon_run_ignores_once_flag() {
    // `--once` must not bypass the enabled gate.
    let fx = Fixture::new("daemon-once-gate");
    fx.write_config("[daemon]\nenabled = false\n");
    let out = fx.run(&["daemon", "run", "--once"]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("disabled"),
        "stdout should mention the disabled gate: {stdout}"
    );
}

// ── one cycle over an empty config ──

#[test]
fn daemon_run_once_empty_config_succeeds() {
    // Empty config → one cycle runs (timeline opens the isolated cache db,
    // no accounts/feeds → zero counters), exit 0, summary on stdout.
    let fx = Fixture::new("daemon-once-empty");
    fx.write_config("# empty config\n");
    let out = fx.run(&["daemon", "run", "--once"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("timeline:") && stdout.contains("mail:") && stdout.contains("rss:"),
        "one line per action expected: {stdout}"
    );
}

#[test]
fn daemon_run_once_json_shape() {
    let fx = Fixture::new("daemon-once-json");
    fx.write_config("# empty config\n");
    let v = fx.run_json(&["daemon", "run", "--once"]);
    assert!(v.get("ok").is_some(), "top-level ok: {v}");
    assert!(v.get("started_at").is_some(), "started_at: {v}");
    for key in ["timeline", "mail", "rss"] {
        let s = &v[key];
        assert!(s.get("ok").is_some(), "{key}.ok: {v}");
        assert!(s.get("error").is_some(), "{key}.error: {v}");
    }
    assert!(
        v["timeline"].get("events").is_some(),
        "timeline.events: {v}"
    );
    assert!(v["mail"].get("folders").is_some(), "mail.folders: {v}");
    assert!(v["mail"].get("envelopes").is_some(), "mail.envelopes: {v}");
    assert!(v["rss"].get("items").is_some(), "rss.items: {v}");
}

#[test]
fn daemon_run_once_executes_due_scheduled_task() {
    let fx = Fixture::new("daemon-once-task");
    fx.write_config(
        r#"
    [tasks.missing]
    command = "everyday-command-that-does-not-exist"
    schedule = "* * * * *"
    "#,
    );
    let out = fx.run(&["daemon", "run", "--once"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );

    let rows = fx.run_json(&["task", "history", "missing"]);
    assert_eq!(rows.as_array().map(Vec::len), Some(1));
    assert_eq!(rows[0]["status"], "failed");
    assert_eq!(rows[0]["capture_output"], true);
}

// ── t3: state file + status + anti-reentry ──

#[test]
fn daemon_run_once_writes_complete_final_state() {
    // After `--once`, the state file must hold the exit snapshot: running=false,
    // exit_ok=true, cycles=1, and per-source results.
    let fx = Fixture::new("daemon-state-once");
    fx.write_config("# empty config\n");
    let out = fx.run(&["daemon", "run", "--once"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );

    let text = std::fs::read_to_string(state_path_in(fx.root()))
        .expect("state file should exist after --once");
    let v: serde_json::Value = serde_json::from_str(&text).expect("state file must be JSON");
    assert_eq!(v["running"], serde_json::Value::Bool(false));
    assert_eq!(v["exit_ok"], serde_json::Value::Bool(true));
    assert_eq!(v["cycles"], serde_json::Value::from(1));
    for key in ["timeline", "mail", "rss"] {
        assert!(
            v["sources"][key].is_object(),
            "sources.{key} should be an object: {text}"
        );
    }
}

#[test]
fn daemon_status_no_state_file_reports_not_running() {
    let fx = Fixture::new("daemon-status-none");
    fx.write_config("# empty config\n");
    let out = fx.run(&["daemon", "status"]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("not running") || stdout.contains("stopped"),
        "stdout: {stdout}"
    );
}

#[test]
fn daemon_status_after_once_shows_stopped_with_cycle_info() {
    let fx = Fixture::new("daemon-status-once");
    fx.write_config("# empty config\n");
    fx.run(&["daemon", "run", "--once"]);
    let out = fx.run(&["daemon", "status"]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Status: stopped"), "stdout: {stdout}");
    assert!(stdout.contains("Cycles: 1"), "stdout: {stdout}");
    assert!(stdout.contains("timeline:"), "stdout: {stdout}");
}

#[test]
fn daemon_status_shows_running_for_live_pid() {
    // State claims running=true and the pid is a live child → running.
    let fx = Fixture::new("daemon-status-live");
    fx.write_config("# empty config\n");
    let child = spawn_live_child();
    write_running_state(fx.root(), child.id());

    let out = fx.run(&["daemon", "status"]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Status: running"), "stdout: {stdout}");
    stop_child(child);
}

#[test]
fn daemon_status_shows_stopped_for_dead_pid() {
    // State claims running=true but the pid is gone → stopped (stale state).
    let fx = Fixture::new("daemon-status-dead");
    fx.write_config("# empty config\n");
    write_running_state(fx.root(), 9_999_999);
    let out = fx.run(&["daemon", "status"]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Status: stopped"), "stdout: {stdout}");
}

#[test]
fn daemon_status_json_shape() {
    // `status --json` must emit the state object (R001: command result), with
    // the full ADR F016 schema, parseable as JSON.
    let fx = Fixture::new("daemon-status-json");
    fx.write_config("# empty config\n");
    fx.run(&["daemon", "run", "--once"]);
    let v = fx.run_json(&["daemon", "status"]);
    for key in [
        "pid",
        "running",
        "enabled",
        "interval_seconds",
        "started_at",
        "last_cycle_at",
        "cycles",
        "last_cycle_ok",
        "exit_at",
        "exit_ok",
        "sources",
    ] {
        assert!(v.get(key).is_some(), "missing {key}: {v}");
    }
    assert_eq!(v["running"], serde_json::Value::Bool(false));
    for key in ["timeline", "mail", "rss"] {
        assert!(v["sources"][key].is_object(), "sources.{key}: {v}");
    }
}

#[test]
fn daemon_run_refuses_when_another_instance_live() {
    // A state file claiming a live pid → `run` must exit 1 with a clear error
    // (anti-reentry, t3).
    let fx = Fixture::new("daemon-reentry");
    fx.write_config("# empty config\n");
    let child = spawn_live_child();
    write_running_state(fx.root(), child.id());

    let out = fx.run(&["daemon", "run", "--once"]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("already running"), "stdout: {stdout}");
    stop_child(child);
}

// ── t4: file log + --once output shape + resident silence ──

#[test]
fn daemon_run_once_writes_daemon_log() {
    // The file log (fixed INFO) must capture middleware + cycle records even
    // though stderr is WARN-silent at default `-v`.
    let fx = Fixture::new("daemon-t4-log");
    fx.write_config("# empty config\n");
    let out = fx.run(&["daemon", "run", "--once"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let log_path = daemon_log_in(fx.root());
    assert!(log_path.exists(), "daemon.log should be created");
    let log = std::fs::read_to_string(&log_path).unwrap();
    assert!(log.contains("daemon run start"), "log: {log}");
    assert!(log.contains("daemon: cycle ok"), "log: {log}");
    assert!(log.contains("daemon run ok in"), "log: {log}");
}

#[test]
fn daemon_run_once_v_shows_middleware_stderr() {
    // `-v` (INFO) restores middleware progress lines on stderr (F015);
    // without it they are WARN-silent (covered by the resident test).
    let fx = Fixture::new("daemon-t4-verbose");
    fx.write_config("# empty config\n");
    let out = fx.run(&["daemon", "run", "--once", "-v"]);
    assert_eq!(out.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("daemon run start"), "stderr: {stderr}");
    assert!(stderr.contains("daemon run ok in"), "stderr: {stderr}");
}

#[test]
fn daemon_run_resident_stderr_and_stdout_quiet_log_written() {
    // Resident daemon: stdout and stderr both silent at default `-v`
    // (WARN-quiet stderr, R001 silent stdout), while daemon.log accumulates
    // INFO cycle records. Spawn with a 1s interval, let ~2 cycles run, kill.
    let fx = Fixture::new("daemon-t4-resident");
    fx.write_config("[daemon]\nenabled = true\ninterval_seconds = 1\n");
    let mut child = fx
        .std_cmd()
        .args(["daemon", "run"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn daemon run");
    std::thread::sleep(std::time::Duration::from_millis(2500));
    child.kill().expect("kill daemon");
    let output = child.wait_with_output().expect("wait daemon");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty(),
        "resident stdout must be silent: {stdout}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.trim().is_empty(),
        "resident stderr must be WARN-quiet: {stderr}"
    );

    let log_path = daemon_log_in(fx.root());
    assert!(log_path.exists(), "daemon.log should be created");
    let log = std::fs::read_to_string(&log_path).unwrap();
    assert!(log.contains("daemon: cycle ok"), "log: {log}");
    let cycle_count = log.matches("daemon: cycle ok").count();
    assert!(
        cycle_count >= 2,
        "expected >=2 cycles in ~2.5s at 1s interval, got {cycle_count}: {log}"
    );
}

// ── t5: graceful shutdown ──

/// Ask a child to shut down gracefully, cross-platform.
///
/// The daemon installs a SIGTERM handler on Unix and `ctrl_c` everywhere, so the
/// two platforms need different signals for the same code path.
///
/// Unix: `kill -TERM`, the service-manager signal actually used in production.
///
/// Windows: deliberately **not** driven here. A console process has no SIGTERM;
/// the daemon's `ctrl_c` arm is reached through a console control event, which
/// only `GenerateConsoleCtrlEvent` can raise — and that targets the whole
/// console process group, so calling it from inside the test runner would signal
/// the runner itself. `taskkill` without `/F` posts WM_CLOSE, which a console
/// process does not handle, so it cannot stand in. The graceful-shutdown state
/// snapshot itself is covered on every platform by
/// `daemon_run_once_writes_complete_final_state`.
#[cfg(unix)]
fn request_graceful_stop(child: &std::process::Child) {
    let status = std::process::Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("kill -TERM");
    assert!(status.success(), "kill -TERM failed: {status:?}");
}

#[cfg(unix)]
#[test]
fn daemon_run_signal_writes_final_state() {
    // A graceful stop signal → complete final state: running=false, exit_ok=true,
    // sources preserved (ADR F016 t5).
    let fx = Fixture::new("daemon-t5-signal");
    fx.write_config("[daemon]\nenabled = true\ninterval_seconds = 1\n");
    let mut child = fx
        .std_cmd()
        .args(["daemon", "run"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn daemon run");
    // Let the first cycle finish, then request a graceful stop.
    std::thread::sleep(std::time::Duration::from_millis(1500));
    request_graceful_stop(&child);
    let exit = child.wait().expect("wait daemon");
    assert_eq!(
        exit.code(),
        Some(0),
        "graceful shutdown must exit 0, got {exit:?}"
    );

    let text = std::fs::read_to_string(state_path_in(fx.root())).expect("final state file");
    let v: serde_json::Value = serde_json::from_str(&text).expect("state must be JSON");
    assert_eq!(v["running"], serde_json::Value::Bool(false));
    assert_eq!(v["exit_ok"], serde_json::Value::Bool(true));
    assert!(v["exit_at"].is_string(), "exit_at must be set: {text}");
    assert!(
        v["sources"]["timeline"].is_object(),
        "last cycle sources preserved: {text}"
    );
}
