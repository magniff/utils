//! Sound to record along with the screen: the system's (what an output
//! plays, through its monitor) and a microphone's, each off, following the
//! default device, or a device picked by name.
//!
//! One of them is recorded straight from its source. Both are mixed first,
//! through a sink of our own that nothing plays (a null sink, "Screencast
//! mix") with a loopback from each source into it, and its monitor is
//! recorded. The mix lives as long as the recording; one left behind by a
//! recorder that was killed is cleared away by the next.

use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde_json::Value;

/// The null sink the two sources are mixed in.
const MIX: &str = "screencast_mix";
/// Delay the loopbacks add: the default (200 ms) would put the sound late.
const MIX_LATENCY_MS: u32 = 20;

/// What to record for one of the two.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Pick {
    #[default]
    Off,
    /// Whatever device is the default when the recording starts.
    Default,
    /// This device (by its node name); the default if it's gone.
    Named(String),
}

impl Pick {
    /// As the settings file has it: `off`, `default` or the device name.
    pub fn name(&self) -> &str {
        match self {
            Pick::Off => "off",
            Pick::Default => "default",
            Pick::Named(n) => n,
        }
    }

    pub fn from_name(s: &str) -> Pick {
        match s.trim() {
            "" | "off" => Pick::Off,
            "default" => Pick::Default,
            name => Pick::Named(name.to_owned()),
        }
    }

    pub fn is_on(&self) -> bool {
        *self != Pick::Off
    }
}

/// An output (for system sound) or an input (a microphone).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// Node name, e.g. `alsa_output.usb-…analog-stereo`.
    pub name: String,
    pub description: String,
    pub default: bool,
    /// What to capture to hear it: an output's monitor, an input itself.
    pub source: String,
}

/// The outputs and the inputs (monitors left out), each sorted by
/// description; empty when there's no sound server.
pub fn devices() -> (Vec<Device>, Vec<Device>) {
    let info = pactl_json(&["info"]);
    let default = |key: &str| {
        info.as_ref()
            .and_then(|i| i.get(key))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let (default_sink, default_source) = (default("default_sink_name"), default("default_source_name"));
    let list = |what: &str, default: Option<String>, outputs: bool| {
        let mut out: Vec<Device> = pactl_json(&["list", what])
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|d| {
                let name = d.get("name")?.as_str()?.to_owned();
                let monitor = d.get("monitor_source").and_then(Value::as_str);
                // A sink's monitor isn't a microphone.
                let is_monitor = d
                    .pointer("/properties/device.class")
                    .and_then(Value::as_str)
                    .is_some_and(|c| c == "monitor")
                    || d.get("monitor_of_sink")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty() && s != "n/a");
                if !outputs && is_monitor {
                    return None;
                }
                let source = if outputs { monitor?.to_owned() } else { name.clone() };
                Some(Device {
                    default: default.as_deref() == Some(name.as_str()),
                    description: d
                        .get("description")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&name)
                        .to_owned(),
                    name,
                    source,
                })
            })
            // Our own mix isn't something to record from.
            .filter(|d| d.name != MIX)
            .collect();
        out.sort_by_key(|d| d.description.to_lowercase());
        out
    };
    (
        list("sinks", default_sink, true),
        list("sources", default_source, false),
    )
}

/// Short names for the devices, for a row of choices: the words at the
/// front that a device shares with another on the list go ("USB Audio
/// Speakers", "USB Audio Microphone": "Speakers", "Microphone"), as long as
/// something's left.
pub fn short_names(devices: &[Device]) -> Vec<String> {
    let words: Vec<Vec<&str>> = devices.iter().map(|d| d.description.split(' ').collect()).collect();
    words
        .iter()
        .enumerate()
        .map(|(i, w)| {
            let shared = words
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, other)| w.iter().zip(other).take_while(|(a, b)| a == b).count())
                .max()
                .unwrap_or(0)
                .min(w.len().saturating_sub(1));
            w[shared..].join(" ")
        })
        .collect()
}

/// The source to capture for `pick` among `devices`: the named one, else
/// the default one; `None` when it's off or there's nothing to capture.
pub fn source(pick: &Pick, devices: &[Device]) -> Option<String> {
    let default = || devices.iter().find(|d| d.default).or(devices.first());
    let device = match pick {
        Pick::Off => return None,
        Pick::Default => default(),
        Pick::Named(n) => devices.iter().find(|d| &d.name == n).or_else(default),
    };
    device.map(|d| d.source.clone())
}

/// What wf-recorder records sound from, while the recording lasts.
pub struct Capture {
    source: String,
    /// The mix of two sources, if that's what it is; it goes when this does.
    _mix: Option<Mix>,
}

impl Capture {
    /// For the sources given (none, one or two).
    pub fn new(sources: &[String]) -> Result<Option<Capture>> {
        Ok(match sources {
            [] => None,
            [one] => Some(Capture {
                source: one.clone(),
                _mix: None,
            }),
            many => Some(Capture {
                _mix: Some(Mix::new(many)?),
                source: format!("{MIX}.monitor"),
            }),
        })
    }

    /// The source to give wf-recorder.
    pub fn source(&self) -> &str {
        &self.source
    }
}

/// The null sink and the loopbacks into it, unloaded when dropped.
pub struct Mix {
    /// Module indices, in the order they were loaded.
    modules: Vec<u32>,
}

impl Mix {
    fn new(sources: &[String]) -> Result<Mix> {
        clear_stale();
        let mut mix = Mix { modules: Vec::new() };
        mix.modules.push(load(&[
            "module-null-sink",
            &format!("sink_name={MIX}"),
            "sink_properties=device.description=Screencast-mix",
            "rate=48000",
            "channels=2",
        ])?);
        for source in sources {
            mix.modules.push(load(&[
                "module-loopback",
                &format!("source={source}"),
                &format!("sink={MIX}"),
                &format!("latency_msec={MIX_LATENCY_MS}"),
                "source_dont_move=true",
                "sink_dont_move=true",
            ])?);
        }
        Ok(mix)
    }
}

impl Drop for Mix {
    fn drop(&mut self) {
        for module in self.modules.iter().rev() {
            let _ = pactl(&["unload-module", &module.to_string()]);
        }
    }
}

/// Unload a mix left behind (by a recorder killed outright).
fn clear_stale() {
    let Some(modules) = pactl_json(&["list", "modules"]).and_then(|v| v.as_array().cloned()) else {
        return;
    };
    let ours = |m: &Value| {
        let arg = m.get("argument").and_then(Value::as_str).unwrap_or("");
        arg.contains(&format!("sink_name={MIX}"))
            || arg.contains(&format!("sink={MIX} "))
            || arg.ends_with(&format!("sink={MIX}"))
    };
    // Loopbacks first, then the sink they feed.
    let mut stale: Vec<(bool, String)> = modules
        .iter()
        .filter(|m| ours(m))
        .filter_map(|m| {
            let index = m.get("index")?.as_u64()?.to_string();
            let sink = m.get("name").and_then(Value::as_str) == Some("module-null-sink");
            Some((sink, index))
        })
        .collect();
    stale.sort();
    for (_, index) in stale {
        let _ = pactl(&["unload-module", &index]);
    }
}

fn load(args: &[&str]) -> Result<u32> {
    let mut full = vec!["load-module"];
    full.extend_from_slice(args);
    let out = pactl(&full)?;
    out.trim()
        .parse()
        .with_context(|| format!("pactl load-module {} said {out:?}", args[0]))
}

fn pactl(args: &[&str]) -> Result<String> {
    let out = Command::new("pactl")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("cannot run pactl")?;
    if !out.status.success() {
        bail!(
            "pactl {}: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn pactl_json(args: &[&str]) -> Option<Value> {
    let mut full = vec!["-f", "json"];
    full.extend_from_slice(args);
    serde_json::from_str(&pactl(&full).ok()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(name: &str, default: bool) -> Device {
        Device {
            name: name.into(),
            description: name.into(),
            default,
            source: format!("{name}.src"),
        }
    }

    #[test]
    fn short_names_drop_shared_words() {
        let devs: Vec<Device> = [
            "USB Audio Front Headphones",
            "USB Audio Speakers",
            "Flock Safety",
            "USB Audio",
        ]
        .iter()
        .map(|d| Device {
            description: d.to_string(),
            ..dev("x", false)
        })
        .collect();
        assert_eq!(
            short_names(&devs),
            ["Front Headphones", "Speakers", "Flock Safety", "Audio"]
        );
        assert_eq!(short_names(&devs[2..3]), ["Flock Safety"]);
    }

    #[test]
    fn picks_round_trip() {
        for p in [Pick::Off, Pick::Default, Pick::Named("alsa_input.x".into())] {
            assert_eq!(Pick::from_name(p.name()), p);
        }
        assert_eq!(Pick::from_name(""), Pick::Off);
    }

    #[test]
    fn source_falls_back_to_the_default() {
        let devices = [dev("a", false), dev("b", true)];
        assert_eq!(source(&Pick::Off, &devices), None);
        assert_eq!(source(&Pick::Default, &devices).as_deref(), Some("b.src"));
        assert_eq!(source(&Pick::Named("a".into()), &devices).as_deref(), Some("a.src"));
        assert_eq!(source(&Pick::Named("gone".into()), &devices).as_deref(), Some("b.src"));
        assert_eq!(source(&Pick::Default, &[]), None);
    }
}
