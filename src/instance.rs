//! One Klinke at a time, and how to find the one that is running.
//!
//! A second instance would take the first one's virtual outputs for
//! leftovers from a crash and remove them. `stream`, `speakers`, `calibrate`
//! and `restore` therefore hold a lock for as long as they run. The lock goes
//! away with the process, even on a crash. The background service also
//! leaves a note saying where its control panel is.

use std::fs::{File, TryLockError};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// What the running service says about itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Running {
    pub pid: u32,
    /// The control panel's address, if it is on.
    pub panel: Option<String>,
}

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from)
}

fn lock_path() -> PathBuf {
    runtime_dir().join("klinke.lock")
}

fn note_path() -> PathBuf {
    runtime_dir().join("klinke.json")
}

fn open_lock() -> Result<File> {
    let path = lock_path();
    File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("could not open {}", path.display()))
}

/// Takes the lock, or explains what is holding it.
pub fn lock() -> Result<File> {
    let file = open_lock()?;
    match file.try_lock() {
        Ok(()) => {
            // A note from a service that was killed is out of date.
            let _ = std::fs::remove_file(note_path());
            Ok(file)
        }
        Err(TryLockError::WouldBlock) => match running() {
            Some(_) => bail!(
                "Klinke is already running in the background. Pick a room as the sound output instead, \
                 or stop it first (`klinke stop`)"
            ),
            None => bail!("Klinke is already streaming in another terminal; stop it there first (Ctrl+C)"),
        },
        Err(TryLockError::Error(e)) => Err(e).with_context(|| format!("could not lock {}", lock_path().display())),
    }
}

/// Whether some Klinke holds the lock right now.
pub fn is_locked() -> bool {
    match open_lock() {
        Ok(file) => matches!(file.try_lock(), Err(TryLockError::WouldBlock)),
        Err(_) => false,
    }
}

/// The background service, if it is running.
pub fn running() -> Option<Running> {
    if !is_locked() {
        return None;
    }
    serde_json::from_str(&std::fs::read_to_string(note_path()).ok()?).ok()
}

/// Leaves the note for `running`. Call with the lock held.
pub fn announce(panel: Option<String>) {
    let note = Running { pid: std::process::id(), panel };
    if let Ok(text) = serde_json::to_string(&note) {
        let _ = std::fs::write(note_path(), text);
    }
}

/// Whether this is the Flatpak. There every `flatpak run` counts its processes
/// on its own, so the note's process id means nothing to another one, and
/// there is no systemd to start the service with.
pub fn in_flatpak() -> bool {
    std::path::Path::new("/.flatpak-info").exists()
}

pub fn withdraw() {
    let _ = std::fs::remove_file(note_path());
}
