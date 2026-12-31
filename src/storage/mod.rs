use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

use crate::config::{data_dir, ensure_dir};

/// Where sessions are saved. Tests have to name a directory of their own, so that they
/// can't touch the real one.
pub fn default_root() -> Option<PathBuf> {
    if cfg!(test) {
        None
    } else {
        data_dir()
    }
}

pub fn sessions_dir(root: &Path) -> PathBuf {
    root.join("sessions")
}

/// The sessions of the subagents that this session started. Outside `sessions_dir`, so
/// that they are never listed or resumed as ordinary ones.
pub fn subagents_dir(root: &Path, parent: &str) -> PathBuf {
    root.join("subagents").join(parent)
}

/// Replaces the file in one step, so that a crash can't leave half a session.
pub fn save(path: &Path, json: &str) -> Result<()> {
    let writing = || format!("writing session {}", path.display());
    if let Some(dir) = path.parent() {
        ensure_dir(dir)?;
    }
    let temporary = path.with_extension(format!("tmp{}", uuid::Uuid::new_v4().simple()));
    std::fs::write(&temporary, json)
        .and_then(|()| std::fs::rename(&temporary, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&temporary);
        })
        .with_context(writing)
}

pub fn load(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("reading session {}", path.display()))
}

/// The session files in a directory, in no particular order.
pub fn list(dir: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .collect()
}
