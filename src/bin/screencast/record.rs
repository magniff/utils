//! The recording itself: wf-recorder writing H.264 (and AAC, with sound,
//! see [`crate::audio`]) into an MP4, until we're
//! told to stop: SIGINT / SIGTERM (`--stop`, Ctrl+C) stop and notify;
//! SIGUSR1 (the stop panel) stops quietly, as the trimmer takes it from there.

use std::fs::{self, File};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

use crate::audio::{self, Capture};
use crate::baricon::{Bar, Icon};
use crate::encode;
use crate::monitors::Monitor;
use crate::runtime::{self, Lock};
use crate::settings::{self, Settings};
use utils::paths;
use utils::process::Notification;

/// Time for our window to leave the screen before the first frame.
const UNMAP: Duration = Duration::from_millis(300);
const TICK: Duration = Duration::from_millis(100);
const BLINK: Duration = Duration::from_secs(1);
/// How long wf-recorder may take to finish the file once asked to stop.
const FINISH: Duration = Duration::from_secs(20);
/// wf-recorder reads sound through a buffer of about 85 ms, and stamps it
/// by counting samples, so a stall longer than that (an encoder busy under
/// load) loses sound and puts the rest of it early: it drifts ahead of the
/// picture. With `PULSE_LATENCY_MSEC` set, libpulse asks for the largest
/// buffer the server allows (seconds) and only this much latency, so a stall
/// holds the sound back instead and nothing is lost.
const SOUND_LATENCY_MS: &str = "20";

pub struct Plan {
    pub output: Option<String>,
    pub height: Option<u32>,
    pub fps: u32,
    pub quality: encode::Quality,
    pub dir: PathBuf,
    /// ffmpeg encoder; `None` picks one.
    pub encoder: Option<String>,
    /// The size as people read it, "1920×1080".
    pub size: String,
    /// The sources to record sound from: none, one, or two to mix.
    pub audio: Vec<String>,
    /// What they are, "system + mic".
    pub audio_label: Option<String>,
}

/// The recording in progress, in `$XDG_RUNTIME_DIR/screencast/current`, for
/// the stop panel (which runs in another process).
pub struct Current {
    pub path: PathBuf,
    pub started: SystemTime,
    /// "DP-2 · 1920×1080 · 60 fps".
    pub summary: String,
}

impl Current {
    fn file() -> PathBuf {
        runtime::dir().join("current")
    }

    pub fn read() -> Option<Current> {
        let text = fs::read_to_string(Self::file()).ok()?;
        let (mut path, mut started, mut summary) = (None, None, String::new());
        for line in text.lines() {
            match line.split_once('=') {
                Some(("path", v)) => path = Some(PathBuf::from(v)),
                Some(("started", v)) => {
                    started = v.parse::<f64>().ok().map(|s| UNIX_EPOCH + Duration::from_secs_f64(s))
                }
                Some(("summary", v)) => summary = v.to_owned(),
                _ => {}
            }
        }
        Some(Current {
            path: path?,
            started: started.unwrap_or_else(SystemTime::now),
            summary,
        })
    }

    fn write(&self) -> std::io::Result<()> {
        let started = self
            .started
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        let text = format!(
            "path={}\nstarted={started:.3}\nsummary={}\n",
            self.path.display(),
            self.summary
        );
        fs::write(Self::file(), text)
    }
}

impl Plan {
    pub fn new(s: &Settings, monitors: &[Monitor], dir: PathBuf, encoder: Option<String>) -> Plan {
        // A saved output that's gone now (unplugged) falls back to the
        // focused one.
        let monitor = s
            .output
            .as_ref()
            .and_then(|name| monitors.iter().find(|m| &m.name == name))
            .or_else(|| monitors.iter().find(|m| m.focused))
            .or(monitors.first());
        // Scaling up isn't on offer, nor is "scaling" to the native height.
        let height = s.height.filter(|&h| monitor.is_none_or(|m| h < m.height));
        let size = settings::size_label(monitor, height);
        let (audio, audio_label) = sound(s);
        Plan {
            output: monitor.map(|m| m.name.clone()),
            height,
            fps: s.fps,
            quality: s.quality,
            dir,
            encoder,
            size,
            audio,
            audio_label,
        }
    }
}

/// The sources to record for the settings' sound picks, and what they are.
fn sound(s: &Settings) -> (Vec<String>, Option<String>) {
    if !s.system.is_on() && !s.mic.is_on() {
        return (Vec::new(), None);
    }
    let (outputs, inputs) = audio::devices();
    let picked = [
        ("system", audio::source(&s.system, &outputs)),
        ("mic", audio::source(&s.mic, &inputs)),
    ];
    let names: Vec<&str> = picked.iter().filter(|(_, s)| s.is_some()).map(|(n, _)| *n).collect();
    let sources = picked.into_iter().filter_map(|(_, s)| s).collect();
    (sources, (!names.is_empty()).then(|| names.join(" + ")))
}

static STOP: AtomicBool = AtomicBool::new(false);
/// Stopped by the stop panel: it reports the result, not us.
static HANDED_OFF: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(sig: libc::c_int) {
    if sig == libc::SIGUSR1 {
        HANDED_OFF.store(true, Ordering::SeqCst);
    }
    STOP.store(true, Ordering::SeqCst);
}

pub fn run(plan: Plan, bar: &Bar, _lock: Lock) -> Result<()> {
    let ready_at = Instant::now() + UNMAP;
    // Its own name, so `ps` tells the recorder from the window.
    // SAFETY: PR_SET_NAME reads a NUL-terminated string of ≤ 16 bytes.
    unsafe { libc::prctl(libc::PR_SET_NAME, c"screencastrec".as_ptr()) };
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGUSR1] {
        // SAFETY: the handler only stores to an atomic.
        unsafe { libc::signal(sig, on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t) };
    }

    fs::create_dir_all(&plan.dir).with_context(|| format!("cannot create {}", plan.dir.display()))?;
    let file = plan.dir.join(format!("screencast_{}.mp4", timestamp()));
    let encoder = encode::pick(plan.encoder.as_deref());
    let log_path = runtime::dir().join("wf-recorder.log");
    let log = File::create(&log_path).with_context(|| format!("cannot create {}", log_path.display()))?;

    let mut cmd = Command::new("wf-recorder");
    cmd.args(args(&plan, &encoder))
        .arg("-f")
        .arg(&file)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        // Its own process group: a Ctrl+C in the terminal reaches only us,
        // and we pass on exactly one SIGINT (a second makes it give up on
        // finishing the file).
        .process_group(0);

    if let Some(wait) = ready_at.checked_duration_since(Instant::now()) {
        std::thread::sleep(wait);
    }
    if STOP.load(Ordering::SeqCst) {
        return Ok(());
    }
    // The sound, set up for as long as the recording lasts (`_capture` goes
    // at the end of this function, after wf-recorder has finished).
    let _capture = match Capture::new(&plan.audio) {
        Ok(capture) => capture,
        Err(e) => {
            eprintln!("screencast: no sound: {e:#}");
            notify(true, "Recording without sound", &format!("{e:#}"));
            None
        }
    };
    if let Some(c) = &_capture {
        cmd.arg(format!("--audio={}", c.source()))
            .args(["-C", "aac"])
            .env("PULSE_LATENCY_MSEC", SOUND_LATENCY_MS);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            notify(true, "Recording failed", &format!("cannot run wf-recorder: {e}"));
            return Err(e).context("cannot run wf-recorder");
        }
    };
    eprintln!(
        "screencast: recording {} with {encoder} to {}",
        plan.output.as_deref().unwrap_or("the screen"),
        file.display()
    );

    let started = Instant::now();
    let mut summary = format!(
        "{} · {} · {} fps",
        plan.output.as_deref().unwrap_or("screen"),
        plan.size,
        plan.fps
    );
    if let (Some(label), Some(_)) = (&plan.audio_label, &_capture) {
        summary += &format!(" · {label}");
    }
    let current = Current {
        path: file.clone(),
        started: SystemTime::now(),
        summary,
    };
    if let Err(e) = current.write() {
        eprintln!("screencast: cannot write {}: {e}", Current::file().display());
    }
    let mut lit = true;
    bar.show(Icon::Recording {
        lit,
        elapsed: Duration::ZERO,
    });
    let mut next_blink = started + BLINK;
    let (status, stopped) = loop {
        if let Some(status) = child.try_wait()? {
            break (Some(status), false);
        }
        if STOP.load(Ordering::SeqCst) {
            // SAFETY: kill has no memory-safety preconditions.
            unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
            break (finish(&mut child), true);
        }
        if Instant::now() >= next_blink {
            lit = !lit;
            bar.show(Icon::Recording {
                lit,
                elapsed: started.elapsed(),
            });
            next_blink += BLINK;
        }
        std::thread::sleep(TICK);
    };
    let elapsed = started.elapsed();
    let _ = fs::remove_file(Current::file());
    bar.show(Icon::Idle);

    let size = fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
    let ok = status.is_some_and(|s| s.success()) || (stopped && size > 0);
    if ok && size > 0 {
        if !HANDED_OFF.load(Ordering::SeqCst) {
            notify_saved(&file, elapsed);
        }
        eprintln!("screencast: saved {} ({})", file.display(), duration(elapsed));
        Ok(())
    } else {
        let why = last_line(&log_path).unwrap_or_else(|| "wf-recorder stopped".into());
        if size == 0 {
            let _ = fs::remove_file(&file);
        }
        notify(true, "Recording failed", &why);
        anyhow::bail!("recording failed: {why} (see {})", log_path.display())
    }
}

/// wf-recorder's arguments, without the output file.
fn args(plan: &Plan, encoder: &str) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    if let Some(output) = &plan.output {
        a.extend(["-o".into(), output.clone()]);
    }
    a.extend(["-y".into(), "-r".into(), plan.fps.to_string()]);
    a.extend(["-c".into(), encoder.into(), "-x".into(), "yuv420p".into()]);
    // A keyframe every second.
    for (key, value) in encode::options(encoder, plan.fps, encode::Speed::Live, plan.quality) {
        a.extend(["-p".into(), format!("{key}={value}")]);
    }
    if let Some(h) = plan.height {
        // Keep the aspect ratio, with an even width.
        a.extend(["-F".into(), format!("scale=-2:{h}:flags=bicubic")]);
    }
    a
}

/// Wait for wf-recorder to finish the file; kill it if it hangs.
fn finish(child: &mut Child) -> Option<ExitStatus> {
    let deadline = Instant::now() + FINISH;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => std::thread::sleep(TICK),
            Err(_) => return None,
        }
    }
    let _ = child.kill();
    child.wait().ok()
}

/// "Recording saved": where, how long, how big. Clicking it shows the file
/// in the file manager, selected.
///
/// Waiting for the click is left to a detached shell: we may be the recorder,
/// whose lock has to go as soon as the file is done, not when (or whether)
/// the notification is clicked.
pub fn notify_saved(file: &std::path::Path, length: Duration) {
    let size = fs::metadata(file).map(|m| m.len()).unwrap_or(0);
    let body = format!("{}\n{} · {}", paths::tilde(file), duration(length), megabytes(size));
    // The file manager's standard "show these items" call (Nautilus, Dolphin,
    // Nemo, Thunar…); busctl takes the URI as a plain argument, no quoting.
    let script = concat!(
        "action=$(notify-send -a Screencast -i media-record -A default='Show in folder' \"$1\" \"$2\") || exit; ",
        "[ \"$action\" = default ] && busctl --user call org.freedesktop.FileManager1 ",
        "/org/freedesktop/FileManager1 org.freedesktop.FileManager1 ShowItems ass 1 \"$3\" ''"
    );
    let spawned = Command::new("sh")
        .args(["-c", script, "screencast", "Recording saved", &body, &file_uri(file)])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Its own process group, so it outlives a Ctrl+C on us.
        .process_group(0)
        .spawn();
    if spawned.is_err() {
        notify(false, "Recording saved", &body);
    }
}

/// `file:///home/you/Videos/a%20b.mp4`.
fn file_uri(path: &std::path::Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut uri = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            uri.push(b as char);
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    uri
}

pub fn notify(critical: bool, summary: &str, body: &str) {
    Notification {
        app: "Screencast",
        icon: Some("media-record"),
        critical,
        summary,
        body,
    }
    .send();
}

fn last_line(path: &std::path::Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    text.lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(200).collect())
}

/// Local time as `2026-12-05_14-03-22`.
fn timestamp() -> String {
    // SAFETY: time with a null pointer just returns the time; localtime_r
    // fills the struct we hand it.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        format!(
            "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

pub fn duration(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_000_000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(height: Option<u32>) -> Plan {
        Plan {
            output: Some("DP-2".into()),
            height,
            fps: 60,
            quality: encode::Quality::Balanced,
            dir: PathBuf::new(),
            encoder: None,
            size: String::new(),
            audio: Vec::new(),
            audio_label: None,
        }
    }

    #[test]
    fn builds_arguments() {
        let a = args(&plan(Some(1080)), "libx264").join(" ");
        assert_eq!(
            a,
            "-o DP-2 -y -r 60 -c libx264 -x yuv420p -p preset=veryfast -p crf=18 -p g=60 -F scale=-2:1080:flags=bicubic"
        );
        let a = args(&plan(None), "h264_nvenc").join(" ");
        assert!(
            a.contains("-c h264_nvenc -x yuv420p -p preset=p5 -p rc=vbr -p cq=30") && !a.contains("-F"),
            "{a}"
        );
        assert_eq!(duration(Duration::from_secs(62)), "1:02");
        assert_eq!(duration(Duration::from_secs(3723)), "1:02:03");
        assert_eq!(
            file_uri(std::path::Path::new("/home/me/Vids/a b'ü.mp4")),
            "file:///home/me/Vids/a%20b%27%C3%BC.mp4"
        );
    }

    #[test]
    fn falls_back_to_focused_output() {
        let m = |name: &str, focused| Monitor {
            name: name.into(),
            description: String::new(),
            width: 1920,
            height: 1080,
            refresh: 60.0,
            focused,
        };
        let monitors = [m("DP-1", false), m("DP-2", true)];
        let s = Settings {
            output: Some("HDMI-A-1".into()),
            height: Some(1080),
            fps: 30,
            ..Settings::default()
        };
        let p = Plan::new(&s, &monitors, PathBuf::new(), None);
        assert_eq!(p.output.as_deref(), Some("DP-2"));
        assert_eq!(p.height, None);
    }
}
