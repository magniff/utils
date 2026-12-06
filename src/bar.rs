//! Waybar icons: an SVG file that waybar's `image` module shows (and a JSON
//! file for a `custom` module's text), redrawn when waybar gets the module's
//! real-time signal. Whoever changes the state rewrites the file and sends
//! the signal, so nothing polls.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The palette of `style/base.css`, for icons drawn in code.
pub mod palette {
    pub const FG: &str = "#e6e6e6";
    pub const SUBTLE: &str = "#888888";
    pub const FAINT: &str = "#555555";
    pub const ACCENT: &str = "#f4800d";
    pub const WARN: &str = "#ffaa55";
    pub const BAD: &str = "#ff5577";
}

/// A 24×24 SVG icon around `body`.
pub fn svg(body: &str) -> String {
    format!("<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\" width=\"24\" height=\"24\">{body}</svg>\n")
}

/// Replace `path` with `contents` in one go (and create its directory), so
/// waybar never reads half a file.
pub fn write_atomically(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut f = fs::File::create(&tmp)?;
    f.write_all(contents.as_bytes())?;
    drop(f);
    fs::rename(tmp, path)
}

/// Write `contents` to `path` unless it's already there. `Ok(true)` if the
/// file changed.
pub fn update(path: &Path, contents: &str) -> std::io::Result<bool> {
    if fs::read_to_string(path).is_ok_and(|old| old == contents) {
        return Ok(false);
    }
    write_atomically(path, contents)?;
    Ok(true)
}

/// Tell waybar to redraw the modules with `"signal": n` (`SIGRTMIN+n`).
pub fn signal_waybar(n: u32) {
    // Only waybars that already handle the signal: an unhandled real-time
    // signal would kill one that's still starting up.
    let _ = Command::new("pkill")
        .args([&format!("--signal=RTMIN+{n}"), "--require-handler", "-x", "waybar"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::update;

    #[test]
    fn update_writes_only_changes() {
        let dir = std::env::temp_dir().join(format!("utils-bar-test-{}", std::process::id()));
        let path = dir.join("sub").join("icon.svg");
        assert!(update(&path, "a").unwrap());
        assert!(!update(&path, "a").unwrap());
        assert!(update(&path, "b").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "b");
        let _ = std::fs::remove_dir_all(dir);
    }
}
