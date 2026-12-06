//! `$XDG_RUNTIME_DIR/screencast`: lock files that say who's running.
//!
//! The window holds `ui.lock` while it's open and the recorder holds
//! `record.lock` while it records, each with its pid inside, so a second
//! `screencast` (the bar icon's click) knows what to stop or close.

use std::path::PathBuf;

use anyhow::Result;
use utils::lock::{self, Acquired};

pub use utils::lock::Lock;

pub fn dir() -> PathBuf {
    crate::PROGRAM.runtime_dir()
}

pub fn acquire(name: &str) -> Result<Acquired> {
    lock::acquire(&dir().join(format!("{name}.lock")))
}

pub fn signal(pid: Option<i32>, signal: i32) {
    if !lock::signal(pid, signal) {
        eprintln!("screencast: it's busy, but I can't tell who with");
    }
}
