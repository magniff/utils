//! `soundmanager --bar-icon`: keep a bar icon in step with the master volume.
//!
//! Follows `pactl subscribe` and, whenever the default output's volume, mute
//! or the default itself changes, rewrites a small SVG (a speaker whose waves
//! and level bar show the volume) and tells waybar to redraw it with a
//! real-time signal. Waybar's `image` module points at the file with
//! `"signal": N`, so there's no polling anywhere.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use utils::bar::{self, palette};
use utils::lock::{self, Acquired};

use crate::pulse::{self, die_with_parent};

/// Signal waybar's image module listens on by default (`SIGRTMIN+8`).
pub const DEFAULT_SIGNAL: u32 = 8;
const DEBOUNCE: Duration = Duration::from_millis(50);
const RECONNECT: Duration = Duration::from_secs(1);

/// What the icon shows: volume percent and mute, or `None` without an output.
type Level = Option<(u32, bool)>;

/// Where the icon is written: `$XDG_RUNTIME_DIR/soundmanager/volume.svg`.
pub fn default_path() -> PathBuf {
    crate::PROGRAM.runtime_dir().join("volume.svg")
}

pub async fn run(path: PathBuf, signal: u32) -> Result<()> {
    let dir = path.parent().context("icon path has no directory")?;
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    // One watcher is enough; a second one (exec-once plus a manual run, say)
    // just leaves quietly.
    let Acquired::Mine(_lock) = lock::acquire(&path.with_extension("lock"))? else {
        eprintln!("soundmanager: a bar icon watcher is already running");
        return Ok(());
    };
    eprintln!("soundmanager: writing the bar icon to {}", path.display());

    let mut shown: Option<Level> = None;
    loop {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let subscriber = tokio::spawn(subscribe(tx));
        // (Re)connected: draw the current state, then follow changes.
        update(&path, signal, &mut shown).await;
        while rx.recv().await.is_some() {
            tokio::time::sleep(DEBOUNCE).await;
            while rx.try_recv().is_ok() {}
            update(&path, signal, &mut shown).await;
        }
        // The sound server went away (restart, logout): wait and reconnect.
        subscriber.abort();
        tokio::time::sleep(RECONNECT).await;
    }
}

/// Forward the events that can change the master volume.
async fn subscribe(ticks: mpsc::UnboundedSender<()>) {
    let Ok(mut child) = die_with_parent(&mut Command::new("pactl"))
        .arg("subscribe")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return;
    };
    let Some(stdout) = child.stdout.take() else {
        return;
    };
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        // "on sink #N" (not "sink-input") and "on server" (the default moved).
        if (line.contains(" on sink #") || line.contains(" on server")) && ticks.send(()).is_err() {
            break;
        }
    }
    drop(child);
}

async fn update(path: &Path, signal: u32, shown: &mut Option<Level>) {
    let level = match pulse::default_output().await {
        Ok(dev) => dev.map(|d| (d.volume, d.muted)),
        // No server right now: keep what's shown until it's back.
        Err(_) => return,
    };
    if *shown == Some(level) {
        return;
    }
    if let Err(e) = bar::write_atomically(path, &svg(level)) {
        eprintln!("soundmanager: cannot write {}: {e}", path.display());
        return;
    }
    *shown = Some(level);
    bar::signal_waybar(signal);
}

use palette::{ACCENT, BAD, FAINT, FG, SUBTLE, WARN};

/// The icon: the speaker from `assets/soundmanager.svg`, its two waves lit by
/// volume (one up to 50%, both above), and a level bar underneath that shows
/// the exact volume (turning amber past 100%). Muted: a grey speaker with a
/// red cross. No output: just a dim speaker.
pub fn svg(level: Level) -> String {
    let speaker = |color: &str| {
        format!(
            r#"<path d="M3.5 7.5h3.5l5-4v13l-5-4H3.5z" fill="none" stroke="{color}" stroke-width="2.2" stroke-linejoin="round"/>"#
        )
    };
    let track = r##"<rect x="3" y="20.5" width="18" height="2.5" rx="1.25" fill="#ffffff" fill-opacity="0.18"/>"##;
    let mut body = String::new();
    match level {
        None => body.push_str(&speaker(FAINT)),
        Some((_, true)) => {
            body.push_str(&speaker(SUBTLE));
            body.push_str(&format!(
                r#"<path d="M15.5 7.5l5 5M20.5 7.5l-5 5" stroke="{BAD}" stroke-width="2.2" stroke-linecap="round"/>"#
            ));
            body.push_str(track);
        }
        Some((volume, false)) => {
            body.push_str(&speaker(FG));
            let waves = [(1, "M15.5 7a4 4 0 0 1 0 6"), (51, "M18.5 4a8 8 0 0 1 0 12")];
            for (from, d) in waves {
                let lit = volume >= from;
                let (color, opacity) = if lit { (ACCENT, 1.0) } else { (FG, 0.2) };
                body.push_str(&format!(
                    r#"<path d="{d}" fill="none" stroke="{color}" stroke-opacity="{opacity}" stroke-width="2.2" stroke-linecap="round"/>"#
                ));
            }
            body.push_str(track);
            let width = 18.0 * volume.min(100) as f64 / 100.0;
            if width > 0.0 {
                let color = if volume > 100 { WARN } else { ACCENT };
                body.push_str(&format!(
                    r#"<rect x="3" y="20.5" width="{width:.2}" height="2.5" rx="1.25" fill="{color}"/>"#
                ));
            }
        }
    }
    bar::svg(&body)
}

#[cfg(test)]
mod tests {
    use super::svg;

    #[test]
    fn icon_follows_the_volume() {
        let quiet = svg(Some((20, false)));
        let loud = svg(Some((80, false)));
        assert_eq!(quiet.matches("stroke-opacity=\"1\"").count(), 1);
        assert_eq!(loud.matches("stroke-opacity=\"1\"").count(), 2);
        assert!(svg(Some((50, false))).contains(r#"width="9.00""#));
        assert!(svg(Some((0, false))).matches("stroke-opacity=\"0.2\"").count() == 2);
        assert!(svg(Some((130, false))).contains("#ffaa55"));
        assert!(svg(Some((40, true))).contains("#ff5577"));
        assert!(!svg(None).contains("<rect"));
    }
}
