//! Cutting a recording down to the chosen range with ffmpeg, into the file
//! the trimmer named (the original's place by default; under another name,
//! the original goes once the cut is there).
//!
//! By default the video is copied, not re-encoded, so it takes a moment
//! whatever the length. A copy can only begin at a keyframe (the recorder
//! puts one every second), so the file keeps the frames from the keyframe
//! before the start, and an MP4 edit list tells players to begin at the
//! chosen frame. mpv, browsers and most editors honour it; software that
//! doesn't shows up to a second more at the front. `exact` re-encodes
//! instead (NVENC where it works), which is frame-exact everywhere.
//!
//! It runs after the trimmer's window has closed, in the same process: a
//! notification when it starts and when it's done, and the progress on the
//! bar icon in between.

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::baricon::{Bar, Icon};
use crate::encode;
use crate::record;
use crate::runtime;
use utils::lock::Acquired;
use utils::paths;

/// How often the bar's percentage may change.
const REDRAW: Duration = Duration::from_millis(250);

/// What the trimmer asked for: `path` cut to `[start, end)` µs, saved as
/// `output` (which may be `path` itself).
pub struct Request {
    pub path: PathBuf,
    pub output: PathBuf,
    pub start: i64,
    pub end: i64,
}

/// How to cut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Method {
    /// Copy the video as it is, starting at the keyframe before `start`.
    Copy,
    /// Re-encode with this encoder (NVENC: decoding on the GPU too).
    Encode {
        encoder: String,
        gpu: bool,
        quality: encode::Quality,
    },
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

pub fn run(req: Request, exact: bool, encoder: Option<String>, quality: encode::Quality, bar: &Bar) {
    // SAFETY: PR_SET_NAME reads a NUL-terminated string of ≤ 16 bytes.
    unsafe { libc::prctl(libc::PR_SET_NAME, c"screencastcut".as_ptr()) };
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only stores to an atomic.
        unsafe { libc::signal(sig, on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t) };
    }
    // Tells others a cut is under way, so they leave its icon alone.
    let _lock = runtime::acquire("trim");

    let length = Duration::from_micros((req.end - req.start).max(0) as u64);
    record::notify(
        false,
        "Saving the trimmed recording",
        &format!(
            "{}\n{} · in the background",
            paths::tilde(&req.output),
            record::duration(length)
        ),
    );
    // A recording, if one has started meanwhile, has the icon to itself.
    let show = |icon| {
        if !matches!(runtime::acquire("record"), Ok(Acquired::Busy(_))) {
            bar.show(icon);
        }
    };
    show(Icon::Saving { percent: 0 });
    let result = cut(&req, exact, encoder, quality, |percent| show(Icon::Saving { percent }));
    show(Icon::Idle);
    match result {
        Ok(()) => {
            eprintln!(
                "screencast: trimmed {} into {}",
                req.path.display(),
                req.output.display()
            );
            record::notify_saved(&req.output, length);
        }
        Err(e) => {
            eprintln!("screencast: cannot trim {}: {e}", req.path.display());
            let body = format!("{e}\nThe whole recording is kept: {}", paths::tilde(&req.path));
            record::notify(true, "Couldn't trim the recording", &body);
        }
    }
}

fn cut(
    req: &Request,
    exact: bool,
    encoder: Option<String>,
    quality: encode::Quality,
    mut progress: impl FnMut(u32),
) -> Result<(), String> {
    if !exact {
        return cut_with(req, &Method::Copy, &mut progress);
    }
    let encoder = encode::pick(encoder.as_deref());
    // With NVENC, decode on the GPU too and keep the frames there; should
    // that not work here, the plain way still does.
    if encoder == "h264_nvenc" {
        let method = Method::Encode {
            encoder: encoder.clone(),
            gpu: true,
            quality,
        };
        match cut_with(req, &method, &mut progress) {
            Err(e) if !STOP.load(Ordering::SeqCst) => {
                eprintln!("screencast: GPU decoding failed ({e}); trying again without it");
            }
            done => return done,
        }
    }
    cut_with(
        req,
        &Method::Encode {
            encoder,
            gpu: false,
            quality,
        },
        &mut progress,
    )
}

fn cut_with(req: &Request, method: &Method, progress: &mut impl FnMut(u32)) -> Result<(), String> {
    let tmp = req.path.with_extension("trim.mp4");
    let mut child = Command::new("ffmpeg")
        .args(args(&req.path, &tmp, req.start, req.end, method))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run ffmpeg: {e}"))?;

    // Errors come on stderr, progress on stdout; read both alongside.
    let stderr = child.stderr.take();
    let errors = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut e) = stderr {
            let _ = e.read_to_string(&mut text);
        }
        text
    });
    let (tx, rx) = mpsc::channel();
    if let Some(stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(us) = line
                    .strip_prefix("out_time_us=")
                    .and_then(|v| v.trim().parse::<i64>().ok())
                    && tx.send(us).is_err()
                {
                    break;
                }
            }
        });
    }

    let length = (req.end - req.start).max(1) as f64;
    let (mut shown, mut last) = (0, Instant::now());
    loop {
        if STOP.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(&tmp);
            return Err("stopped before it was done".into());
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(us) => {
                let percent = ((us as f64 / length) * 100.0).clamp(0.0, 99.0) as u32;
                if percent != shown && last.elapsed() >= REDRAW {
                    shown = percent;
                    last = Instant::now();
                    progress(percent);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            // ffmpeg closed its output: it's finishing.
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let errors = errors.join().unwrap_or_default();
    if !status.success() {
        let _ = fs::remove_file(&tmp);
        let why = errors
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("ffmpeg failed");
        return Err(why.trim().to_owned());
    }
    progress(100);
    fs::rename(&tmp, &req.output).map_err(|e| format!("cannot write {}: {e}", req.output.display()))?;
    // Saved under another name: the whole recording isn't wanted any more.
    if req.output != req.path
        && let Err(e) = fs::remove_file(&req.path)
    {
        eprintln!("screencast: cannot remove {}: {e}", req.path.display());
    }
    Ok(())
}

fn args(input: &Path, output: &Path, start: i64, end: i64, method: &Method) -> Vec<String> {
    let secs = |us: i64| format!("{:.6}", us as f64 / 1e6);
    let mut a: Vec<String> = ["-nostdin", "-y", "-v", "error", "-progress", "pipe:1", "-nostats"]
        .map(String::from)
        .into();
    if let Method::Encode { gpu: true, .. } = method {
        // NVDEC decodes, and the frames go straight to NVENC (4:2:0 already).
        a.extend(["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"].map(String::from));
    }
    // -ss before -i seeks the input. Re-encoding, the cut is still exact;
    // copying, it starts at the keyframe before, with an edit list for the
    // rest.
    a.extend(["-ss".into(), secs(start), "-i".into(), input.display().to_string()]);
    // The video, and the sound if it has any.
    a.extend(["-t".into(), secs(end - start), "-map".into(), "0:v:0".into()]);
    a.extend(["-map", "0:a?"].map(String::from));
    match method {
        Method::Copy => a.extend(["-c", "copy"].map(String::from)),
        Method::Encode { encoder, gpu, quality } => {
            a.extend(encode::ffmpeg_flags(encoder, 60, encode::Speed::Fast, *quality));
            // Sound is cut finely enough as it is (an AAC frame is 21 ms).
            a.extend(["-c:a", "copy"].map(String::from));
            if !gpu {
                a.extend(["-pix_fmt", "yuv420p"].map(String::from));
            }
        }
    }
    a.extend(["-movflags", "+faststart"].map(String::from));
    a.push(output.display().to_string());
    a
}

#[cfg(test)]
mod tests {
    use super::Method;
    use crate::encode::Quality;
    use std::path::Path;

    fn args(start: i64, end: i64, method: Method) -> String {
        super::args(Path::new("/v/a.mp4"), Path::new("/v/a.trim.mp4"), start, end, &method).join(" ")
    }

    #[test]
    fn cuts_the_range() {
        let a = args(1_500_000, 4_250_000, Method::Copy);
        assert!(
            a.ends_with(
                "-ss 1.500000 -i /v/a.mp4 -t 2.750000 -map 0:v:0 -map 0:a? -c copy -movflags +faststart /v/a.trim.mp4"
            ),
            "{a}"
        );
        let a = args(
            1_500_000,
            4_250_000,
            Method::Encode {
                encoder: "libx264".into(),
                gpu: false,
                quality: Quality::Balanced,
            },
        );
        assert!(a.contains("-ss 1.500000 -i /v/a.mp4 -t 2.750000"), "{a}");
        assert!(
            a.ends_with("-c:a copy -pix_fmt yuv420p -movflags +faststart /v/a.trim.mp4"),
            "{a}"
        );
        let a = args(
            0,
            1,
            Method::Encode {
                encoder: "h264_nvenc".into(),
                gpu: true,
                quality: Quality::Balanced,
            },
        );
        assert!(a.contains("-hwaccel cuda -hwaccel_output_format cuda -ss"), "{a}");
        assert!(a.contains("-preset p1") && !a.contains("-pix_fmt"), "{a}");
    }
    /// Needs ffmpeg: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn cuts_a_real_file() {
        let dir = std::env::temp_dir().join(format!("screencast-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("clip.mp4");
        let made = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=1280x720:r=60:d=6",
                "-c:v",
                "libx264",
                "-g",
                "60",
            ])
            .arg(&path)
            .status()
            .unwrap();
        assert!(made.success());
        // A copy (keyframes every second, so starting at 1 s is clean), then
        // x264, then NVENC (GPU decoding) where this machine has it; each
        // cut takes another second off the front of the last one's result.
        let mut expected = 6.0;
        for encoder in ["copy", "libx264", "h264_nvenc"] {
            if encoder == "h264_nvenc" && !crate::encode::works(encoder) {
                continue;
            }
            let req = super::Request {
                path: path.clone(),
                output: path.clone(),
                start: 1_000_000,
                end: ((expected - 0.5) * 1e6) as i64,
            };
            let mut seen = Vec::new();
            let exact = encoder != "copy";
            super::cut(&req, exact, Some(encoder.into()), Quality::Balanced, |p| seen.push(p)).unwrap();
            expected -= 1.5;
            let out = std::process::Command::new("ffprobe")
                .args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"])
                .arg(&path)
                .output()
                .unwrap();
            let duration: f64 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
            assert!((duration - expected).abs() < 0.05, "{encoder}: {duration} ≠ {expected}");
            assert_eq!(seen.last(), Some(&100));
            assert!(!path.with_extension("trim.mp4").exists());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
