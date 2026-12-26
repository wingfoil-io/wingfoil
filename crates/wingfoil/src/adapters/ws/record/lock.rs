//! One recorder per directory.

use std::fs::{File, OpenOptions};
use std::path::Path;

use super::error::ReplayError;

/// The file whose lock says a recorder is writing in a directory.
///
/// Two recorders into one directory would interleave hours that nothing orders
/// across segments. The file stays on disk, empty, and a replay passes over it.
pub const LOCK_NAME: &str = "recording.lock";

/// Held for as long as the file is open, so by the owner's `Drop` or its death.
#[derive(Debug)]
pub(super) struct DirLock {
    _file: File,
}

impl DirLock {
    /// Take [`LOCK_NAME`] in `dir`.
    ///
    /// # Errors
    ///
    /// [`ReplayError::Locked`] if somebody else has it, or an I/O error.
    pub(super) fn take(dir: &Path) -> Result<Self, ReplayError> {
        let path = dir.join(LOCK_NAME);
        let mut options = OpenOptions::new();
        options.create(true).truncate(false).write(true);
        match open_exclusive(&mut options, &path) {
            Ok(Some(file)) => Ok(Self { _file: file }),
            Ok(None) => Err(ReplayError::Locked {
                dir: dir.to_path_buf(),
            }),
            Err(e) => Err(ReplayError::io(format!("locking {}", path.display()), e)),
        }
    }
}

// `File::try_lock` is all of this in one call, but it is newer than the
// workspace's `rust-version`. Replace both when that moves past 1.89.

/// Open and lock, or `None` if somebody else holds the lock.
#[cfg(unix)]
fn open_exclusive(options: &mut OpenOptions, path: &Path) -> std::io::Result<Option<File>> {
    use std::os::fd::AsRawFd;

    let file = options.open(path)?;
    // SAFETY: `flock` takes a descriptor and flags and touches no memory of ours.
    // `file` is open for the whole call, so the descriptor is valid.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    match std::io::Error::last_os_error() {
        e if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        e => Err(e),
    }
}

/// Open without sharing, or `None` if somebody else has it open.
#[cfg(windows)]
fn open_exclusive(options: &mut OpenOptions, path: &Path) -> std::io::Result<Option<File>> {
    use std::os::windows::fs::OpenOptionsExt;

    /// `ERROR_SHARING_VIOLATION`.
    const SHARING_VIOLATION: i32 = 32;

    match options.share_mode(0).open(path) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.raw_os_error() == Some(SHARING_VIOLATION) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Nothing to lock with: one recorder per directory is up to the caller.
#[cfg(not(any(unix, windows)))]
fn open_exclusive(options: &mut OpenOptions, path: &Path) -> std::io::Result<Option<File>> {
    options.open(path).map(Some)
}
