//! Audio backend, driving the PulseAudio protocol through `pactl`.
//!
//! `pactl` speaks to PipeWire's pulse server and to plain PulseAudio alike, and
//! its `--format=json` output gives a full picture in a handful of calls. State
//! is re-read on every `pactl subscribe` event, so the UI follows changes made
//! anywhere else (a headset plugged in, another mixer, media keys).
//!
//! Changes are funnelled through a single worker that runs them in order, so a
//! held-down volume key can't race its own earlier steps.

use std::collections::HashMap;
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

/// Highest volume we'll set, in percent (PulseAudio's "boost" range).
pub const MAX_VOLUME: u32 = 150;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// Sinks and playback streams.
    Output,
    /// Sources and recording streams.
    Input,
}

impl Direction {
    fn device(self) -> &'static str {
        match self {
            Direction::Output => "sink",
            Direction::Input => "source",
        }
    }

    fn stream(self) -> &'static str {
        match self {
            Direction::Output => "sink-input",
            Direction::Input => "source-output",
        }
    }
}

/// A sink (output) or source (input) as presented to the UI.
#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub dir: Direction,
    pub index: u32,
    /// Stable node name, e.g. `alsa_output.usb-…analog-stereo`.
    pub name: String,
    pub description: String,
    /// Highest channel volume, in percent.
    pub volume: u32,
    pub muted: bool,
    pub default: bool,
    /// `RUNNING`, `IDLE` or `SUSPENDED`.
    pub running: bool,
    /// What it is: "headphones", "speaker", "microphone", …
    pub kind: Option<String>,
    /// How it's attached: "bluetooth", "usb", "hdmi", …
    pub bus: Option<String>,
    /// Bluetooth codec, e.g. "SBC", "AAC", "LDAC".
    pub codec: Option<String>,
    /// The card this device belongs to, if any.
    pub card: Option<String>,
    /// The source to record to see this device's signal: its monitor for an
    /// output, the device itself for an input.
    pub meter_source: String,
}

/// An application's playback or recording stream.
#[derive(Clone, Debug, PartialEq)]
pub struct Stream {
    pub dir: Direction,
    pub index: u32,
    pub app: String,
    /// What it's playing, when the app says ("Playback" is filtered out as noise).
    pub media: Option<String>,
    pub volume: u32,
    pub muted: bool,
    /// Paused (corked) streams.
    pub corked: bool,
    /// Index of the device it plays to / records from.
    pub device: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    pub name: String,
    pub description: String,
    pub available: bool,
    pub priority: u32,
}

/// A sound card with its selectable profiles (e.g. HDMI vs analog, A2DP vs HFP).
#[derive(Clone, Debug, PartialEq)]
pub struct Card {
    pub name: String,
    pub description: String,
    pub bus: Option<String>,
    pub active: String,
    /// Highest priority first; "off" last.
    pub profiles: Vec<Profile>,
}

impl Card {
    pub fn active_description(&self) -> &str {
        self.profiles
            .iter()
            .find(|p| p.name == self.active)
            .map_or(self.active.as_str(), |p| p.description.as_str())
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub server: String,
    /// Alphabetical, so rows don't jump around when the default changes.
    pub outputs: Vec<Device>,
    pub inputs: Vec<Device>,
    /// Playback streams first, then recording; alphabetical by app.
    pub streams: Vec<Stream>,
    pub cards: Vec<Card>,
}

impl Snapshot {
    pub fn devices(&self, dir: Direction) -> &[Device] {
        match dir {
            Direction::Output => &self.outputs,
            Direction::Input => &self.inputs,
        }
    }

    pub fn default_device(&self, dir: Direction) -> Option<&Device> {
        self.devices(dir).iter().find(|d| d.default)
    }

    pub fn device(&self, dir: Direction, index: u32) -> Option<&Device> {
        self.devices(dir).iter().find(|d| d.index == index)
    }
}

/// A change to make. Every variant is run by the worker in submission order.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Make a device the default and move every stream over to it.
    SetDefault {
        dir: Direction,
        name: String,
    },
    DeviceVolume {
        dir: Direction,
        name: String,
        percent: u32,
    },
    DeviceMute {
        dir: Direction,
        name: String,
        muted: bool,
    },
    StreamVolume {
        dir: Direction,
        index: u32,
        percent: u32,
    },
    StreamMute {
        dir: Direction,
        index: u32,
        muted: bool,
    },
    MoveStream {
        dir: Direction,
        index: u32,
        device: String,
    },
    SetProfile {
        card: String,
        profile: String,
    },
}

impl Action {
    /// Volume changes to the same target supersede each other.
    fn supersedes(&self, older: &Action) -> bool {
        use Action::*;
        match (self, older) {
            (DeviceVolume { dir: a, name: x, .. }, DeviceVolume { dir: b, name: y, .. }) => a == b && x == y,
            (StreamVolume { dir: a, index: x, .. }, StreamVolume { dir: b, index: y, .. }) => a == b && x == y,
            _ => false,
        }
    }
}

/// An action to run, and the status-line text to show once it succeeded.
pub struct Job {
    pub action: Action,
    pub done: Option<String>,
}

/// What came of a [`Job`]: its `done` text, or an error.
pub type Outcome = Result<Option<String>, String>;

/// Fails early with a clear message if `pactl` or the sound server is missing.
pub use utils::process::die_with_parent;

pub async fn check() -> Result<()> {
    let out = Command::new("pactl")
        .arg("info")
        .stdin(Stdio::null())
        .output()
        .await
        .context("cannot run pactl (install libpulse / pulseaudio-utils)")?;
    if !out.status.success() {
        bail!("no sound server: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Read the whole audio graph.
pub async fn snapshot() -> Result<Snapshot> {
    let (info, sinks, sources, cards, inputs, outputs) = tokio::try_join!(
        pactl_json::<ServerInfo>(&["info"]),
        pactl_json::<Vec<RawDevice>>(&["list", "sinks"]),
        pactl_json::<Vec<RawDevice>>(&["list", "sources"]),
        pactl_json::<Vec<RawCard>>(&["list", "cards"]),
        pactl_json::<Vec<RawStream>>(&["list", "sink-inputs"]),
        pactl_json::<Vec<RawStream>>(&["list", "source-outputs"]),
    )?;

    let mut snap = Snapshot {
        server: info.server_name.unwrap_or_default(),
        outputs: devices(sinks, Direction::Output, info.default_sink_name.as_deref()),
        inputs: devices(sources, Direction::Input, info.default_source_name.as_deref()),
        streams: Vec::new(),
        cards: cards.into_iter().map(card).collect(),
    };
    snap.cards
        .sort_by_key(|c| (c.active == "off", c.description.to_lowercase()));

    snap.streams = inputs
        .into_iter()
        .filter_map(|s| stream(s, Direction::Output))
        .chain(outputs.into_iter().filter_map(|s| stream(s, Direction::Input)))
        .collect();
    snap.streams.sort_by(|a, b| {
        (a.dir == Direction::Input)
            .cmp(&(b.dir == Direction::Input))
            .then_with(|| a.app.to_lowercase().cmp(&b.app.to_lowercase()))
            .then(a.index.cmp(&b.index))
    });
    Ok(snap)
}

/// Just the default output, for the bar icon: two pactl calls rather than a
/// whole snapshot. `None` when there's no output at all.
pub async fn default_output() -> Result<Option<Device>> {
    let (info, sinks) = tokio::try_join!(
        pactl_json::<ServerInfo>(&["info"]),
        pactl_json::<Vec<RawDevice>>(&["list", "sinks"]),
    )?;
    let default = info.default_sink_name.as_deref();
    Ok(devices(sinks, Direction::Output, default)
        .into_iter()
        .find(|d| d.default))
}

/// Spawn the worker that runs [`Job`]s one at a time and reports each outcome.
pub fn spawn_worker(
    rt: &tokio::runtime::Handle,
    outcomes: mpsc::UnboundedSender<Outcome>,
) -> mpsc::UnboundedSender<Job> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Job>();
    rt.spawn(async move {
        while let Some(mut job) = rx.recv().await {
            // Collapse a burst of volume steps into the last one; anything
            // else that was queued behind them still runs, in order.
            let mut later = Vec::new();
            while let Ok(next) = rx.try_recv() {
                if next.action.supersedes(&job.action) && later.is_empty() {
                    job = next;
                } else {
                    later.push(next);
                }
            }
            for job in std::iter::once(job).chain(later) {
                let res = run(&job.action).await.map(|()| job.done).map_err(|e| e.to_string());
                if outcomes.send(res).is_err() {
                    return;
                }
            }
        }
    });
    tx
}

/// Run `pactl subscribe` and send a tick whenever the graph changes. Client
/// and module events (including our own `pactl` calls) are ignored.
pub fn spawn_subscriber(rt: &tokio::runtime::Handle, ticks: mpsc::UnboundedSender<()>) {
    rt.spawn(async move {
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
            if line.contains(" on client ") || line.contains(" on module ") {
                continue;
            }
            if ticks.send(()).is_err() {
                break;
            }
        }
        // Keep `child` alive (and so the process running) until we're done.
        drop(child);
    });
}

async fn run(action: &Action) -> Result<()> {
    match action {
        Action::SetDefault { dir, name } => {
            pactl(&[&format!("set-default-{}", dir.device()), name]).await?;
            // Streams pinned to a device don't follow the default on their
            // own; move them all so "switch output" means what it says.
            let streams: Vec<RawStream> = pactl_json(&["list", &format!("{}s", dir.stream())]).await?;
            for s in streams {
                if s.is_peak_monitor() {
                    continue;
                }
                let index = s.index.to_string();
                // Some streams refuse to move (e.g. DONT_MOVE); not fatal.
                let _ = pactl(&[&format!("move-{}", dir.stream()), &index, name]).await;
            }
        }
        Action::DeviceVolume { dir, name, percent } => {
            pactl(&[&format!("set-{}-volume", dir.device()), name, &format!("{percent}%")]).await?
        }
        Action::DeviceMute { dir, name, muted } => {
            pactl(&[&format!("set-{}-mute", dir.device()), name, flag(*muted)]).await?
        }
        Action::StreamVolume { dir, index, percent } => {
            pactl(&[
                &format!("set-{}-volume", dir.stream()),
                &index.to_string(),
                &format!("{percent}%"),
            ])
            .await?
        }
        Action::StreamMute { dir, index, muted } => {
            pactl(&[&format!("set-{}-mute", dir.stream()), &index.to_string(), flag(*muted)]).await?
        }
        Action::MoveStream { dir, index, device } => {
            pactl(&[&format!("move-{}", dir.stream()), &index.to_string(), device]).await?
        }
        Action::SetProfile { card, profile } => pactl(&["set-card-profile", card, profile]).await?,
    }
    Ok(())
}

fn flag(on: bool) -> &'static str {
    if on { "1" } else { "0" }
}

async fn pactl_output(args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("pactl")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .context("cannot run pactl")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = err.trim().trim_start_matches("Failure: ");
        bail!("{}", if err.is_empty() { "pactl failed" } else { err });
    }
    Ok(out.stdout)
}

async fn pactl(args: &[&str]) -> Result<()> {
    pactl_output(args).await.map(drop)
}

async fn pactl_json<T: serde::de::DeserializeOwned>(args: &[&str]) -> Result<T> {
    let mut full = vec!["--format=json"];
    full.extend_from_slice(args);
    let out = pactl_output(&full).await?;
    serde_json::from_slice(&out).with_context(|| format!("unexpected output from pactl {}", args.join(" ")))
}

// ── raw pactl JSON ───────────────────────────────────────────────

#[derive(Deserialize)]
struct ServerInfo {
    server_name: Option<String>,
    default_sink_name: Option<String>,
    default_source_name: Option<String>,
}

#[derive(Deserialize)]
struct Channel {
    value: u32,
}

type Props = HashMap<String, Value>;

#[derive(Deserialize)]
struct RawDevice {
    index: u32,
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    mute: bool,
    #[serde(default)]
    volume: HashMap<String, Channel>,
    #[serde(default)]
    properties: Props,
    #[serde(default)]
    active_port: Option<String>,
    /// Present on sinks.
    #[serde(default)]
    monitor_source: Option<String>,
}

#[derive(Deserialize)]
struct RawProfile {
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    available: Option<bool>,
    #[serde(default)]
    priority: u32,
}

#[derive(Deserialize)]
struct RawCard {
    name: String,
    #[serde(default)]
    active_profile: Option<String>,
    #[serde(default)]
    profiles: HashMap<String, RawProfile>,
    #[serde(default)]
    properties: Props,
}

#[derive(Deserialize)]
struct RawStream {
    index: u32,
    /// Present on sink inputs.
    #[serde(default)]
    sink: Option<u32>,
    /// Present on source outputs.
    #[serde(default)]
    source: Option<u32>,
    #[serde(default)]
    mute: bool,
    #[serde(default)]
    corked: bool,
    #[serde(default)]
    volume: HashMap<String, Channel>,
    #[serde(default)]
    properties: Props,
}

impl RawStream {
    /// Level meters (pavucontrol's "Peak detect" and the like) aren't streams
    /// anyone wants to manage.
    fn is_peak_monitor(&self) -> bool {
        prop(&self.properties, "stream.monitor").as_deref() == Some("true")
            || prop(&self.properties, "media.name").as_deref() == Some("Peak detect")
    }
}

fn prop(props: &Props, key: &str) -> Option<String> {
    match props.get(key)? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Highest channel volume in percent (what most mixers show).
fn percent(volume: &HashMap<String, Channel>) -> u32 {
    let max = volume.values().map(|c| c.value).max().unwrap_or(0);
    ((max as f64) * 100.0 / 65536.0).round() as u32
}

fn devices(raw: Vec<RawDevice>, dir: Direction, default: Option<&str>) -> Vec<Device> {
    let mut list: Vec<Device> = raw
        .into_iter()
        // Monitors of outputs show up as sources; they aren't microphones.
        .filter(|d| prop(&d.properties, "device.class").as_deref() != Some("monitor"))
        .filter(|d| !d.name.ends_with(".monitor"))
        .map(|d| {
            let p = &d.properties;
            Device {
                dir,
                index: d.index,
                default: default == Some(d.name.as_str()),
                description: d
                    .description
                    .clone()
                    .or_else(|| prop(p, "device.description"))
                    .unwrap_or_else(|| d.name.clone()),
                volume: percent(&d.volume),
                muted: d.mute,
                running: d.state.as_deref() == Some("RUNNING"),
                kind: device_kind(p, d.active_port.as_deref(), dir),
                bus: device_bus(p, d.active_port.as_deref()),
                codec: prop(p, "api.bluez5.codec").map(|c| c.to_uppercase()),
                card: prop(p, "device.name"),
                meter_source: match dir {
                    Direction::Output => d
                        .monitor_source
                        .clone()
                        .unwrap_or_else(|| format!("{}.monitor", d.name)),
                    Direction::Input => d.name.clone(),
                },
                name: d.name,
            }
        })
        .collect();
    list.sort_by(|a, b| {
        a.description
            .to_lowercase()
            .cmp(&b.description.to_lowercase())
            .then(a.index.cmp(&b.index))
    });
    list
}

/// A short "what is it" tag from the form factor, icon or port name.
fn device_kind(p: &Props, port: Option<&str>, dir: Direction) -> Option<String> {
    let haystack = [
        prop(p, "device.form_factor"),
        prop(p, "device.icon_name"),
        port.map(str::to_owned),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ")
    .to_lowercase();
    let kinds: &[(&str, &str)] = &[
        ("headset", "headset"),
        ("headphone", "headphones"),
        ("hands-free", "headset"),
        ("handsfree", "headset"),
        // Before "mic": a line input has a microphone icon.
        ("line", "line"),
        ("webcam", "webcam"),
        ("camera", "webcam"),
        ("microphone", "microphone"),
        ("mic", "microphone"),
        ("speaker", "speaker"),
        ("tv", "tv"),
        ("car", "car"),
    ];
    for (needle, kind) in kinds {
        if haystack.contains(needle) {
            // A USB mic's *output* is its headphone jack, not a microphone.
            if *kind == "microphone" && dir == Direction::Output {
                continue;
            }
            return Some((*kind).to_owned());
        }
    }
    None
}

/// How the device is attached, with HDMI and S/PDIF called out.
fn device_bus(p: &Props, port: Option<&str>) -> Option<String> {
    let port = port.unwrap_or("").to_lowercase();
    let profile = prop(p, "device.profile.name").unwrap_or_default().to_lowercase();
    if port.contains("hdmi") || profile.contains("hdmi") {
        return Some("hdmi".into());
    }
    if port.contains("displayport") || profile.contains("displayport") {
        return Some("displayport".into());
    }
    if port.contains("spdif") || port.contains("iec958") || profile.contains("iec958") {
        return Some("digital".into());
    }
    match prop(p, "device.bus").as_deref() {
        Some("bluetooth") => Some("bluetooth".into()),
        Some("usb") => Some("usb".into()),
        _ if prop(p, "factory.name").is_some_and(|f| f.contains("null")) => Some("virtual".into()),
        _ if prop(p, "device.api").is_none() && prop(p, "api.bluez5.address").is_none() => Some("virtual".into()),
        _ => None,
    }
}

fn card(c: RawCard) -> Card {
    let p = &c.properties;
    let mut profiles: Vec<Profile> = c
        .profiles
        .into_iter()
        .map(|(name, raw)| Profile {
            description: raw.description.unwrap_or_else(|| name.clone()),
            available: raw.available.unwrap_or(true),
            priority: raw.priority,
            name,
        })
        .collect();
    profiles.sort_by(|a, b| {
        (a.name == "off")
            .cmp(&(b.name == "off"))
            .then(b.available.cmp(&a.available))
            .then(b.priority.cmp(&a.priority))
            .then_with(|| a.name.cmp(&b.name))
    });
    Card {
        description: prop(p, "device.description").unwrap_or_else(|| c.name.clone()),
        bus: prop(p, "device.bus"),
        active: c.active_profile.unwrap_or_else(|| "off".into()),
        profiles,
        name: c.name,
    }
}

fn stream(s: RawStream, dir: Direction) -> Option<Stream> {
    if s.is_peak_monitor() {
        return None;
    }
    let p = &s.properties;
    let app = prop(p, "application.name")
        .or_else(|| prop(p, "node.description"))
        .or_else(|| prop(p, "node.name"))
        .or_else(|| prop(p, "application.process.binary"))
        .unwrap_or_else(|| format!("stream #{}", s.index));
    let media = prop(p, "media.name").filter(|m| {
        let generic = ["playback", "record", "audio stream", "audiostream", "output", "input"];
        !generic.contains(&m.to_lowercase().as_str()) && *m != app
    });
    Some(Stream {
        dir,
        index: s.index,
        media,
        volume: percent(&s.volume),
        muted: s.mute,
        corked: s.corked,
        device: s.sink.or(s.source)?,
        app,
    })
}

#[cfg(test)]
mod tests {
    /// Needs a running sound server: `cargo test -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_snapshot() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let snap = rt.block_on(super::snapshot()).unwrap();
        for d in snap.outputs.iter().chain(&snap.inputs) {
            println!(
                "{:?} {}{} {:3}%{} kind={:?} bus={:?} codec={:?} card={:?}",
                d.dir,
                if d.default { "* " } else { "  " },
                d.description,
                d.volume,
                if d.muted { " muted" } else { "" },
                d.kind,
                d.bus,
                d.codec,
                d.card,
            );
        }
        for s in &snap.streams {
            println!(
                "{:?} {} [{:?}] {}% corked={} → #{}",
                s.dir, s.app, s.media, s.volume, s.corked, s.device
            );
        }
        for c in &snap.cards {
            println!(
                "card {} [{}] {} profiles",
                c.description,
                c.active_description(),
                c.profiles.len()
            );
        }
        assert!(!snap.server.is_empty());
    }
}

#[cfg(test)]
mod live_actions {
    use super::*;
    use std::time::Duration;

    /// Switches the default input to another device through the worker, checks
    /// it took, then restores it. Touches real state:
    /// `cargo test live_set_default -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_set_default() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let before = snapshot().await.unwrap();
            let original = before.default_device(Direction::Input).unwrap().name.clone();
            let other = before.inputs.iter().find(|d| !d.default).unwrap().name.clone();
            for target in [&other, &original] {
                run(&Action::SetDefault {
                    dir: Direction::Input,
                    name: target.clone(),
                })
                .await
                .unwrap();
                let now = snapshot().await.unwrap();
                let def = now.default_device(Direction::Input).unwrap();
                println!("default input → {}", def.description);
                assert_eq!(&def.name, target);
            }
        });
    }

    /// Sends a burst of 5% steps through the worker to an idle output, checks
    /// the last one wins, then restores the volume. Touches real state:
    /// `cargo test live_volume -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_volume() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let snap = snapshot().await.unwrap();
            let dev = snap
                .outputs
                .iter()
                .find(|d| !d.default && !d.running && d.volume <= 120)
                .expect("an idle output to test on")
                .clone();
            println!("testing on {} at {}%", dev.description, dev.volume);
            let (otx, mut orx) = mpsc::unbounded_channel();
            let jobs = spawn_worker(&tokio::runtime::Handle::current(), otx);
            let steps: Vec<u32> = (1..=6).map(|i| dev.volume + i * 5).collect();
            for &percent in &steps {
                let action = Action::DeviceVolume {
                    dir: Direction::Output,
                    name: dev.name.clone(),
                    percent,
                };
                jobs.send(Job { action, done: None }).unwrap();
            }
            // Coalescing may skip steps; wait until the queue is drained.
            let mut outcomes = 0;
            while let Ok(Some(res)) = tokio::time::timeout(Duration::from_millis(500), orx.recv()).await {
                res.unwrap();
                outcomes += 1;
            }
            let after = snapshot().await.unwrap();
            let now = after.outputs.iter().find(|d| d.name == dev.name).unwrap().volume;
            println!("{} steps sent, {outcomes} applied, now {now}%", steps.len());
            run(&Action::DeviceVolume {
                dir: Direction::Output,
                name: dev.name.clone(),
                percent: dev.volume,
            })
            .await
            .unwrap();
            let restored = snapshot().await.unwrap();
            let back = restored.outputs.iter().find(|d| d.name == dev.name).unwrap().volume;
            println!("restored to {back}%");
            assert_eq!(now, *steps.last().unwrap());
            assert_eq!(back, dev.volume);
        });
    }
}
