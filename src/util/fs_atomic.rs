//! Atomic file replacement: write a sibling temp file, then rename over the
//! destination.
//!
//! Four places persist state this way — `daemon-state.json`, `sync-state.json`,
//! `config.toml`, and sync's local file replacement — and each used to carry its
//! own copy of the ritual with a doc comment pointing at the others. The copies
//! had already drifted: three built a nanosecond-suffixed temp name, so two
//! concurrent writers could not collide, but `sync::state::save` used the fixed
//! name `<path>.json.tmp`, where a second run could rename a half-written file
//! into place.
//!
//! The temp name rule lives here once: `<stem>.tmp<pid>-<nanos>`. Rename is
//! atomic within a filesystem on every platform we target, so a reader observes
//! either the old contents or the new ones, never a partial write.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::error::Result;

/// A sibling temp path for `path`, unique across processes and invocations.
///
/// `with_extension` is not used because it would clobber a multi-part extension
/// (`a.tar.gz` → `a.tar.tmp…`); the suffix is appended to the file name instead.
fn temp_sibling(path: &Path) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let stamp = format!("tmp{}-{nanos}", std::process::id());
    match path.file_name() {
        Some(name) => path.with_file_name(format!("{}.{stamp}", name.to_string_lossy())),
        // No file name (e.g. a bare root): fall back to appending to the path.
        None => PathBuf::from(format!("{}.{stamp}", path.display())),
    }
}

/// Atomically replace `path` with `bytes`, creating parent directories.
pub fn write_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = temp_sibling(path);
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Atomically replace `path` with `text`.
pub fn write_str(path: &Path, text: &str) -> Result<()> {
    write_bytes(path, text.as_bytes())
}

/// Atomically replace `path` with `value` serialized as pretty JSON.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    write_str(path, &serde_json::to_string_pretty(value)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(stem: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "everyday-atomic-{stem}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_bytes_creates_parent_dirs_and_replaces() {
        let dir = tmp_dir("bytes");
        let target = dir.join("nested/deep/file.txt");
        write_bytes(&target, b"first").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"first");
        write_bytes(&target, b"second").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"second");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_json_round_trips() {
        let dir = tmp_dir("json");
        let target = dir.join("state.json");
        write_json(&target, &serde_json::json!({"a": 1, "b": [2, 3]})).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(v["a"], 1);
        assert_eq!(v["b"][1], 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The regression this module exists for: two writers targeting the same
    /// path must not share a temp file. Each write leaves no `.tmp` residue.
    #[test]
    fn temp_names_are_unique_per_call_and_cleaned_up() {
        let dir = tmp_dir("temp-names");
        let target = dir.join("state.json");
        let a = temp_sibling(&target);
        let b = temp_sibling(&target);
        assert_ne!(a, b, "concurrent writers must not share a temp path");
        assert_ne!(a, target);

        write_json(&target, &serde_json::json!({"n": 1})).unwrap();
        // Only the destination remains: the temp name was renamed away.
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_part_extension_is_preserved() {
        let p = temp_sibling(Path::new("/tmp/archive.tar.gz"));
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("archive.tar.gz.tmp"),
            "unexpected temp name: {name}"
        );
    }
}
