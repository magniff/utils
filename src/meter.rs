//! Live signal levels, for telling at a glance which device is playing or
//! picking up sound right now: the captures that measure them, the meter
//! scale, the smooth fall of a meter between peaks, and the meter widget.
//!
//! Each device gets a tiny `parec` capture (8 kHz mono float), of a sink's
//! monitor for an output or of the source itself for an input, reporting
//! the peak of every 25 ms block. Meter streams are tagged
//! `stream.monitor=true` (and named "Peak detect", like pavucontrol's), so
//! mixers can tell them from the apps' own streams.

use std::collections::HashMap;
use std::process::Stdio;
use std::time::{Duration, Instant};

use gtk::prelude::*;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// How often meters are redrawn.
pub const FRAME: Duration = Duration::from_millis(33);
/// How fast a meter falls back, in meter-widths per second.
const FALLOFF: f64 = 1.2;

const RATE: u32 = 8000;
/// Samples per reported peak: 25 ms.
const BLOCK: usize = (RATE as usize) / 40;

/// One peak reading: the key it was asked for under (a device name, say) and
/// the absolute sample peak (0.0 – 1.0, can exceed 1.0 when clipping).
pub type Reading = (String, f32);

/// Start metering `source` (a source or monitor name, or `@DEFAULT_SOURCE@`
/// / `@DEFAULT_MONITOR@`), reporting as `key`, as the client `client`.
/// Aborting the returned task kills the capture.
pub fn spawn(
    rt: &tokio::runtime::Handle,
    client: &str,
    key: String,
    source: String,
    tx: mpsc::UnboundedSender<Reading>,
) -> JoinHandle<()> {
    let client = format!("--client-name={client}");
    rt.spawn(async move {
        let Ok(mut child) = crate::process::die_with_parent(&mut Command::new("parec"))
            .arg(format!("--device={source}"))
            .args([
                "--raw",
                "--format=float32le",
                "--channels=1",
                &format!("--rate={RATE}"),
                "--latency-msec=25",
                &client,
                "--stream-name=Peak detect",
                "--property=stream.monitor=true",
                "--property=media.role=Production",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
        else {
            return;
        };
        let Some(mut out) = child.stdout.take() else {
            return;
        };
        let mut buf = vec![0u8; BLOCK * 4];
        while out.read_exact(&mut buf).await.is_ok() {
            let peak = buf
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b).abs())
                .fold(0.0f32, f32::max);
            if tx.send((key.clone(), peak)).is_err() {
                break;
            }
        }
        drop(child);
    })
}

/// Map a sample peak onto a 0 – 1 meter scale, linear in dB over −60…0 dBFS.
pub fn scale(peak: f32) -> f64 {
    if peak <= 0.0 {
        return 0.0;
    }
    let db = 20.0 * (peak as f64).log10();
    ((db + 60.0) / 60.0).clamp(0.0, 1.0)
}

/// What each meter shows: readings go in as they come, and once a frame
/// every meter jumps up to its newest peak or falls back gently.
pub struct Levels {
    /// The highest peak per key since the last frame.
    peaks: HashMap<String, f32>,
    /// What each meter shows now (0 – 1).
    shown: HashMap<String, f64>,
    last_frame: Instant,
}

impl Default for Levels {
    fn default() -> Self {
        Levels {
            peaks: HashMap::new(),
            shown: HashMap::new(),
            last_frame: Instant::now(),
        }
    }
}

impl Levels {
    pub fn add(&mut self, (key, peak): Reading) {
        let p = self.peaks.entry(key).or_insert(0.0);
        *p = p.max(peak);
    }

    /// Move every meter on to now.
    pub fn frame(&mut self) {
        let now = Instant::now();
        let dt = now
            .duration_since(std::mem::replace(&mut self.last_frame, now))
            .as_secs_f64();
        let peaks = std::mem::take(&mut self.peaks);
        for (key, level) in self.shown.iter_mut() {
            let fresh = peaks.get(key).map_or(0.0, |p| scale(*p));
            *level = fresh.max(*level - FALLOFF * dt).max(0.0);
        }
        for (key, peak) in peaks {
            self.shown.entry(key).or_insert_with(|| scale(peak));
        }
    }

    /// What `key`'s meter shows (0 – 1).
    pub fn get(&self, key: &str) -> f64 {
        self.shown.get(key).copied().unwrap_or(0.0)
    }

    /// Forget the meters `keep` says no to.
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.shown.retain(|k, _| keep(k));
        self.peaks.retain(|k, _| keep(k));
    }
}

/// A meter: a `.level` track with a `.fill` inside, sized in code
/// (everything else about it is CSS).
#[derive(Clone)]
pub struct LevelBar {
    pub track: gtk::Box,
    fill: gtk::Box,
}

impl Default for LevelBar {
    fn default() -> Self {
        let track = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        track.add_css_class("level");
        let fill = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        fill.add_css_class("fill");
        fill.set_halign(gtk::Align::Start);
        track.append(&fill);
        LevelBar { track, fill }
    }
}

impl LevelBar {
    /// Show `level` (0 – 1) of the track's width.
    pub fn set(&self, level: f64) {
        let width = match self.track.width() {
            0 => self.track.width_request().max(90), // not laid out yet
            w => w,
        };
        let px = (level * width as f64).round() as i32;
        if self.fill.width_request() != px {
            self.fill.set_size_request(px, -1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Levels, scale};

    #[test]
    fn scale_is_linear_in_db() {
        assert_eq!(scale(0.0), 0.0);
        assert_eq!(scale(1.0), 1.0);
        assert_eq!(scale(2.0), 1.0);
        assert!((scale(0.1) - 2.0 / 3.0).abs() < 1e-6); // −20 dB
        assert_eq!(scale(0.0001), 0.0); // −80 dB
    }

    #[test]
    fn levels_jump_up_and_fall_back() {
        let mut l = Levels::default();
        l.add(("a".into(), 0.1));
        l.add(("a".into(), 1.0));
        l.frame();
        assert_eq!(l.get("a"), 1.0);
        std::thread::sleep(std::time::Duration::from_millis(50));
        l.frame();
        let after = l.get("a");
        assert!(after < 1.0 && after > 0.8, "{after}");
        l.retain(|k| k != "a");
        assert_eq!(l.get("a"), 0.0);
    }
}
