//! Lock files that say who's running.
//!
//! A lock is an flock on a file with the holder's pid inside, so whoever
//! finds it taken knows whom to signal, and it goes away with its process
//! however that ends.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::path::Path;

use anyhow::{Context, Result};

/// Held for as long as it lives.
pub struct Lock {
    _file: File,
}

pub enum Acquired {
    Mine(Lock),
    /// Someone else has it: their pid, if they wrote it down yet.
    Busy(Option<i32>),
}

/// Try to take the lock at `path` (creating it and its directory), without
/// waiting.
pub fn acquire(path: &Path) -> Result<Acquired> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    // SAFETY: flock on a file descriptor we own.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let mut pid = String::new();
        let _ = file.read_to_string(&mut pid);
        return Ok(Acquired::Busy(pid.trim().parse().ok()));
    }
    file.set_len(0)?;
    file.rewind()?;
    write!(file, "{}", std::process::id())?;
    Ok(Acquired::Mine(Lock { _file: file }))
}

/// Send `signal` to the holder of a busy lock. `false` if it didn't say who
/// it is.
pub fn signal(pid: Option<i32>, signal: i32) -> bool {
    match pid {
        // SAFETY: kill has no memory-safety preconditions.
        Some(pid) if pid > 0 => unsafe { libc::kill(pid, signal) == 0 },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{Acquired, acquire};

    #[test]
    fn second_taker_sees_the_holder() {
        let dir = std::env::temp_dir().join(format!("utils-lock-test-{}", std::process::id()));
        let path = dir.join("x.lock");
        let Acquired::Mine(lock) = acquire(&path).unwrap() else {
            panic!("fresh lock is busy")
        };
        match acquire(&path).unwrap() {
            Acquired::Busy(pid) => assert_eq!(pid, Some(std::process::id() as i32)),
            Acquired::Mine(_) => panic!("taken twice"),
        }
        drop(lock);
        assert!(matches!(acquire(&path).unwrap(), Acquired::Mine(_)));
        let _ = std::fs::remove_dir_all(dir);
    }
}
