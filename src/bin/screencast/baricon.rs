//! What waybar shows: an icon (a screen with a record dot that turns red and
//! blinks while recording, and fills up like a pie while a trim is saved)
//! and, next to it, a little text: the time while recording, the percentage
//! while saving, nothing otherwise.
//!
//! Waybar's `image` module points at the SVG and a `custom` module runs
//! `screencast --bar-text`, which prints the text as JSON; both have
//! `"signal": N`. Whoever changes the state rewrites the files and sends
//! waybar `SIGRTMIN+N`, so nothing polls.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use utils::bar::{self, palette};

/// Next to soundmanager's 8.
pub const DEFAULT_SIGNAL: u32 = 9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Idle,
    /// The dot blinks: `lit` alternates every second.
    Recording {
        lit: bool,
        elapsed: Duration,
    },
    /// A trimmed recording is being written: 0 – 100.
    Saving {
        percent: u32,
    },
}

pub struct Bar {
    path: PathBuf,
    signal: u32,
}

impl Bar {
    pub fn new(path: PathBuf, signal: u32) -> Bar {
        Bar { path, signal }
    }

    /// Where the text for `--bar-text` goes: next to the icon.
    pub fn text_path(&self) -> PathBuf {
        self.path.with_extension("json")
    }

    /// Draw `icon`, unless it's already what the files show.
    pub fn show(&self, icon: Icon) {
        let mut changed = false;
        for (path, contents) in [(self.path.clone(), svg(icon)), (self.text_path(), text(icon))] {
            match bar::update(&path, &contents) {
                Ok(c) => changed |= c,
                Err(e) => eprintln!("screencast: cannot write {}: {e}", path.display()),
            }
        }
        if changed {
            bar::signal_waybar(self.signal);
        }
    }

    /// What `screencast --bar-text` prints.
    pub fn current_text(&self) -> String {
        fs::read_to_string(self.text_path()).unwrap_or_else(|_| text(Icon::Idle))
    }
}

/// Waybar custom-module JSON; empty text hides the module.
pub fn text(icon: Icon) -> String {
    let (text, class) = match icon {
        Icon::Idle => (String::new(), "idle"),
        Icon::Recording { elapsed, .. } => (crate::record::duration(elapsed), "recording"),
        Icon::Saving { percent } => (format!("{percent}%"), "saving"),
    };
    format!("{{\"text\":\"{text}\",\"class\":\"{class}\"}}\n")
}

use palette::{ACCENT, BAD as REC, FAINT as TRACK, FG};

/// The same screen as `assets/screencast.svg`: an outlined monitor on a
/// stand, with a dot in the middle — orange when idle, red while recording
/// (with the screen's frame tinted too) and dimming every other second, and
/// an orange pie filling a grey disc while saving.
pub fn svg(icon: Icon) -> String {
    let frame_color = match icon {
        Icon::Recording { .. } => REC,
        _ => FG,
    };
    let frame = format!(
        concat!(
            "<rect x=\"2.1\" y=\"3.6\" width=\"19.8\" height=\"13.8\" rx=\"2.4\" fill=\"none\" stroke=\"{c}\" stroke-width=\"2.2\"/>",
            "<path d=\"M8 21h8M12 17.5V21\" fill=\"none\" stroke=\"{c}\" stroke-width=\"2.2\" stroke-linecap=\"round\"/>"
        ),
        c = frame_color
    );
    let (cx, cy, r) = (12.0_f64, 10.5_f64, 3.4_f64);
    let dot = match icon {
        Icon::Idle => format!("<circle cx=\"{cx}\" cy=\"{cy}\" r=\"{r}\" fill=\"{ACCENT}\"/>"),
        Icon::Recording { lit, .. } => {
            let opacity = if lit { 1.0 } else { 0.35 };
            format!("<circle cx=\"{cx}\" cy=\"{cy}\" r=\"{r}\" fill=\"{REC}\" fill-opacity=\"{opacity}\"/>")
        }
        Icon::Saving { percent } => {
            let track = format!("<circle cx=\"{cx}\" cy=\"{cy}\" r=\"{r}\" fill=\"{TRACK}\"/>");
            let p = percent.min(100) as f64 / 100.0;
            let pie = if p >= 1.0 {
                format!("<circle cx=\"{cx}\" cy=\"{cy}\" r=\"{r}\" fill=\"{ACCENT}\"/>")
            } else if p > 0.0 {
                // Clockwise from the top.
                let a = p * std::f64::consts::TAU;
                let (x, y) = (cx + r * a.sin(), cy - r * a.cos());
                let large = if p > 0.5 { 1 } else { 0 };
                format!(
                    "<path d=\"M{cx} {cy}L{cx} {top:.2}A{r} {r} 0 {large} 1 {x:.2} {y:.2}Z\" fill=\"{ACCENT}\"/>",
                    top = cy - r
                )
            } else {
                String::new()
            };
            track + &pie
        }
    };
    bar::svg(&(frame + &dot))
}

#[cfg(test)]
mod tests {
    use super::{Icon, svg, text};
    use std::time::Duration;

    #[test]
    fn recording_is_red_and_blinks() {
        assert!(svg(Icon::Idle).contains("#f4800d"));
        assert!(!svg(Icon::Idle).contains("#ff5577"));
        let elapsed = Duration::from_secs(83);
        let on = svg(Icon::Recording { lit: true, elapsed });
        let off = svg(Icon::Recording { lit: false, elapsed });
        assert!(on.contains("#ff5577") && on.contains("fill-opacity=\"1\""));
        assert!(off.contains("fill-opacity=\"0.35\""));
        assert_eq!(
            text(Icon::Recording { lit: true, elapsed }),
            "{\"text\":\"1:23\",\"class\":\"recording\"}\n"
        );
    }

    #[test]
    fn saving_fills_up() {
        assert!(!svg(Icon::Saving { percent: 0 }).contains("<path d=\"M12"));
        assert!(svg(Icon::Saving { percent: 25 }).contains("A3.4 3.4 0 0 1 15.40 10.50Z"));
        assert!(svg(Icon::Saving { percent: 75 }).contains(" 0 1 1 "));
        assert_eq!(
            text(Icon::Saving { percent: 42 }),
            "{\"text\":\"42%\",\"class\":\"saving\"}\n"
        );
        assert_eq!(text(Icon::Idle), "{\"text\":\"\",\"class\":\"idle\"}\n");
    }
}
