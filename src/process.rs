//! Child processes and desktop notifications.

use std::process::{Command, Stdio};

/// Make a long-running helper die with us, even if we're killed outright
/// (SIGKILL, a crash) and never get to clean up.
pub fn die_with_parent(cmd: &mut tokio::process::Command) -> &mut tokio::process::Command {
    // SAFETY: prctl is async-signal-safe and touches no memory of ours.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        })
    }
}

/// Give the process another name (as `ps`, `pgrep -x` and `pkill -x` see
/// it), at most 15 bytes.
pub fn set_name(name: &std::ffi::CStr) {
    // SAFETY: PR_SET_NAME reads a NUL-terminated string (truncated to 16
    // bytes with the NUL).
    unsafe { libc::prctl(libc::PR_SET_NAME, name.as_ptr()) };
}

/// A desktop notification, through `notify-send`.
pub struct Notification<'a> {
    /// The app name the notification daemon shows.
    pub app: &'a str,
    pub icon: Option<&'a str>,
    pub critical: bool,
    pub summary: &'a str,
    pub body: &'a str,
}

impl Notification<'_> {
    /// Best effort: nothing happens without `notify-send`. Doesn't wait for
    /// it (it's reaped on a thread of its own).
    pub fn send(&self) {
        let mut cmd = Command::new("notify-send");
        cmd.args(["-a", self.app]);
        if let Some(icon) = self.icon {
            cmd.args(["-i", icon]);
        }
        if self.critical {
            cmd.args(["-u", "critical"]);
        }
        let child = cmd
            .args([self.summary, self.body])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(mut child) = child {
            std::thread::spawn(move || child.wait());
        }
    }
}
