//! The last choices, remembered in `$XDG_STATE_HOME/screencast/settings`.

use std::fs;
use std::path::PathBuf;

use crate::audio::Pick;
use crate::encode::Quality;
use crate::monitors::Monitor;

/// Frame rates on offer (those above the monitor's refresh rate are left out).
pub const FRAME_RATES: [u32; 3] = [30, 60, 120];
/// Heights to scale down to, besides the native one.
pub const HEIGHTS: [u32; 4] = [2160, 1440, 1080, 720];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Connector name, `None` to let wf-recorder pick.
    pub output: Option<String>,
    /// Height to scale to, keeping the aspect ratio; `None` for native.
    pub height: Option<u32>,
    pub fps: u32,
    pub quality: Quality,
    /// The system's sound: what an output plays.
    pub system: Pick,
    /// A microphone.
    pub mic: Pick,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            output: None,
            height: None,
            fps: 60,
            quality: Quality::default(),
            system: Pick::Off,
            mic: Pick::Off,
        }
    }
}

fn path() -> PathBuf {
    utils::paths::state_dir().join(crate::PROGRAM.name).join("settings")
}

impl Settings {
    pub fn load() -> Settings {
        fs::read_to_string(path())
            .map(|s| Settings::parse(&s))
            .unwrap_or_default()
    }

    fn parse(text: &str) -> Settings {
        let mut s = Settings::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "output" if !value.is_empty() => s.output = Some(value.to_owned()),
                "height" => s.height = value.parse().ok().filter(|h| *h > 0),
                "fps" => s.fps = value.parse().ok().filter(|f| *f > 0).unwrap_or(s.fps),
                "quality" => s.quality = Quality::from_name(value).unwrap_or(s.quality),
                "system" => s.system = Pick::from_name(value),
                "mic" => s.mic = Pick::from_name(value),
                _ => {}
            }
        }
        s
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = path();
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let text = format!(
            "output={}\nheight={}\nfps={}\nquality={}\nsystem={}\nmic={}\n",
            self.output.as_deref().unwrap_or(""),
            self.height.unwrap_or(0),
            self.fps,
            self.quality.name(),
            self.system.name(),
            self.mic.name()
        );
        fs::write(path, text)
    }
}

/// A resolution on offer for a monitor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolution {
    /// `None` for the monitor's own size.
    pub height: Option<u32>,
    pub label: String,
}

/// Native first, then the standard heights below it, as `W×H` (the width
/// follows the aspect ratio, rounded to even as H.264 wants).
pub fn resolutions(monitor: Option<&Monitor>) -> Vec<Resolution> {
    let Some(m) = monitor else {
        let mut out = vec![Resolution {
            height: None,
            label: "native".into(),
        }];
        out.extend(HEIGHTS.iter().map(|&h| Resolution {
            height: Some(h),
            label: format!("{h}p"),
        }));
        return out;
    };
    let mut out = vec![Resolution {
        height: None,
        label: format!("{}×{}", m.width, m.height),
    }];
    for &h in HEIGHTS.iter().filter(|&&h| h < m.height) {
        out.push(Resolution {
            height: Some(h),
            label: format!("{}×{h}", scaled_width(m.width, m.height, h)),
        });
    }
    out
}

/// The recorded size as people read it: "1920×1080", or "native" / "1080p"
/// when the monitor's size isn't known.
pub fn size_label(monitor: Option<&Monitor>, height: Option<u32>) -> String {
    match (height, monitor) {
        (Some(h), Some(m)) => format!("{}×{h}", scaled_width(m.width, m.height, h)),
        (Some(h), None) => format!("{h}p"),
        (None, Some(m)) => format!("{}×{}", m.width, m.height),
        (None, None) => "native".into(),
    }
}

pub fn scaled_width(width: u32, height: u32, to: u32) -> u32 {
    let w = (width as f64 * to as f64 / height as f64 / 2.0).round() as u32 * 2;
    w.max(2)
}

pub fn frame_rates(monitor: Option<&Monitor>) -> Vec<u32> {
    let refresh = monitor.map(|m| m.refresh).filter(|r| *r > 0.0);
    let rates: Vec<u32> = FRAME_RATES
        .iter()
        .copied()
        .filter(|&f| refresh.is_none_or(|r| f as f64 <= r + 1.0))
        .collect();
    if rates.is_empty() { vec![FRAME_RATES[0]] } else { rates }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(width: u32, height: u32, refresh: f64) -> Monitor {
        Monitor {
            name: "DP-1".into(),
            description: String::new(),
            width,
            height,
            refresh,
            focused: true,
        }
    }

    #[test]
    fn round_trips() {
        let s = Settings {
            output: Some("DP-2".into()),
            height: Some(1080),
            fps: 30,
            quality: Quality::Compact,
            system: Pick::Default,
            mic: Pick::Named("alsa_input.usb-mic".into()),
        };
        let text = "output=DP-2\nheight=1080\nfps=30\nquality=compact\nsystem=default\nmic=alsa_input.usb-mic\n";
        assert_eq!(Settings::parse(text), s);
        assert_eq!(Settings::parse("height=0\nfps=x\nquality=?\n"), Settings::default());
        // Settings saved before there was a quality setting.
        assert_eq!(Settings::parse("fps=30\n").quality, Quality::Balanced);
        // …or sound: none.
        assert_eq!(Settings::parse("fps=30\n").mic, Pick::Off);
    }

    #[test]
    fn offers_smaller_sizes() {
        let r = resolutions(Some(&monitor(3840, 2160, 240.0)));
        let labels: Vec<_> = r.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(labels, ["3840×2160", "2560×1440", "1920×1080", "1280×720"]);
        let r = resolutions(Some(&monitor(3440, 1440, 144.0)));
        assert_eq!(r[1].label, "2580×1080");
        assert_eq!(frame_rates(Some(&monitor(1920, 1080, 59.95))), [30, 60]);
        assert_eq!(frame_rates(None), FRAME_RATES);
    }
}
