//! Shared fixture for the binary-level integration tests.
//!
//! Each test gets a private `everyday` data directory, pointed at through
//! `EVERYDAY_CONFIG_DIR`, so tests never see the developer's real config and
//! never collide with each other. Before this, `tests/daemon.rs` and
//! `tests/task.rs` each carried their own copy of a platform map (`HOME` on
//! macOS, `XDG_CONFIG_HOME` elsewhere), and both were excluded from Windows
//! compilation because `dirs::config_dir()` there reads the known-folder API and
//! ignores those variables — which left the daemon and task modules with no
//! binary-level coverage on the primary development platform.

#![allow(dead_code)] // each test file uses a subset

use std::path::{Path, PathBuf};

use assert_cmd::Command;

/// The env var that relocates `util::db::everyday_dir()`.
///
/// Integration tests cannot import from the binary crate, so this is duplicated
/// from `util::db::CONFIG_DIR_ENV`; `tests/task.rs` asserts the two still agree.
pub const CONFIG_DIR_ENV: &str = "EVERYDAY_CONFIG_DIR";

/// A private data directory for one test, removed on drop.
pub struct Fixture {
    root: PathBuf,
}

impl Fixture {
    /// Create a fixture whose data directory is unique to `test`.
    pub fn new(test: &str) -> Self {
        let root = std::env::current_dir()
            .unwrap()
            .join("target")
            .join("it")
            .join(format!("{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    /// The data directory itself (what `EVERYDAY_CONFIG_DIR` names).
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Write `config.toml` in the fixture's data directory.
    pub fn write_config(&self, content: &str) {
        std::fs::write(self.root.join("config.toml"), content).unwrap();
    }

    /// A command for the built binary, already pointed at this fixture.
    pub fn cmd(&self) -> Command {
        let mut cmd = Command::cargo_bin("everyday").unwrap();
        cmd.env(CONFIG_DIR_ENV, &self.root);
        cmd
    }

    /// A plain `std::process::Command` for the built binary, already pointed at
    /// this fixture. Used where a test needs to spawn a resident process and
    /// then inspect or signal it (`assert_cmd::Command` wraps its own child).
    pub fn std_cmd(&self) -> std::process::Command {
        let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin("everyday"));
        cmd.env(CONFIG_DIR_ENV, &self.root);
        cmd
    }

    /// Run the binary with `args` and return the raw output.
    pub fn run(&self, args: &[&str]) -> std::process::Output {
        self.cmd().args(args).output().unwrap()
    }

    /// Run the binary with `args` and require success, returning stdout.
    pub fn run_ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "expected success for {args:?}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Run with `--json` and parse stdout as JSON, requiring success.
    pub fn run_json(&self, args: &[&str]) -> serde_json::Value {
        let mut full = args.to_vec();
        full.push("--json");
        let stdout = self.run_ok(&full);
        serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("stdout was not JSON ({e}): {stdout}"))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
