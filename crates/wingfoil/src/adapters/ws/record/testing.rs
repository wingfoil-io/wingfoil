//! A temporary directory for unit tests that write a recording and read it back.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// A directory that removes itself, so a failing test leaves no litter.
#[derive(Debug)]
pub(super) struct TempDir(PathBuf);

impl TempDir {
    /// A path nothing else is using. The directory itself is *not* created:
    /// some of what is under test creates it.
    pub(super) fn new(name: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "wingfoil-ws-record-{name}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }

    /// As [`new`](Self::new), with the directory created.
    pub(super) fn created(name: &str) -> Self {
        let dir = Self::new(name);
        std::fs::create_dir_all(&dir.0).expect("mkdir");
        dir
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
