mod audio;
mod baricon;
mod encode;
mod monitors;
mod record;
mod review;
mod runtime;
mod settings;
mod trim;
mod ui;

use std::path::PathBuf;
use std::process::ExitCode;

use utils::cli::Cli;
use utils::lock::Acquired;
use utils::{Program, gui, paths};

const PROGRAM: Program = Program {
    name: "screencast",
    css: include_str!("style.css"),
};

const USAGE: &str = "\
usage: screencast [--dir <dir>] [--encoder <name>] [--exact-trim] [--style <file.css>]
       screencast --record | --stop | --bar-icon | --bar-text | --dump-css

  With no action: close the window if it's open, otherwise open it. Pick
  the output, resolution and frame rate there; Enter starts recording.
  Running `screencast` again while recording (or clicking the bar icon)
  opens a panel to stop it, and then to trim the recording.

      --record        start recording right away, with the last settings
      --stop          stop the running recording now (no trimming)
      --bar-icon      write the waybar icon for the current state and exit
                      (for exec-once; the recorder keeps it up to date)
      --bar-text      print the text next to the icon (the time while
                      recording, the percentage while saving a trim) as
                      JSON for a waybar custom module
      --dump-css      print the default theme and exit

  -d, --dir <dir>     where recordings go (default: ~/Videos)
  -e, --encoder <e>   ffmpeg H.264 encoder, e.g. libx264 or h264_nvenc
                      (default: h264_nvenc if it works here, else libx264)
      --exact-trim    re-encode when trimming, so the clip starts on the
                      chosen frame everywhere; by default the video is
                      copied, which is instant but starts at the keyframe
                      before (up to 1 s), with an edit list that tells
                      players to skip to the chosen frame
  -s, --style <file>  stylesheet to load on top of the default theme
                      (default: $XDG_CONFIG_HOME/screencast/style.css)
      --icon <file>   where to write the bar icon
                      (default: $XDG_RUNTIME_DIR/screencast/icon.svg)
      --signal <n>    the waybar image module's signal (default: 9)
  -h, --help          show this help";

#[derive(Clone, Copy)]
enum Action {
    Toggle,
    Record,
    Stop,
    BarIcon,
    BarText,
}

fn main() -> anyhow::Result<ExitCode> {
    let mut cli = Cli::new(PROGRAM, USAGE);
    let mut action = Action::Toggle;
    let mut dir = None;
    let mut encoder = None;
    let mut exact_trim = false;
    let mut icon = None;
    let mut signal = baricon::DEFAULT_SIGNAL;
    while let Some(arg) = cli.arg()? {
        match arg.as_str() {
            "--record" => action = Action::Record,
            "--stop" => action = Action::Stop,
            "--bar-icon" => action = Action::BarIcon,
            "--bar-text" => action = Action::BarText,
            "-d" | "--dir" => dir = Some(PathBuf::from(cli.value(&arg, "a directory")?)),
            "-e" | "--encoder" => encoder = Some(cli.value(&arg, "an encoder")?),
            "--exact-trim" => exact_trim = true,
            "--icon" => icon = Some(PathBuf::from(cli.value(&arg, "a file")?)),
            "--signal" => signal = cli.parse(&arg, "a number")?,
            other => return Err(cli.unknown(other)),
        }
    }
    let style = cli.style();
    let bar = baricon::Bar::new(icon.unwrap_or_else(|| runtime::dir().join("icon.svg")), signal);
    let dir = dir.unwrap_or_else(|| paths::home().join("Videos"));

    if let Action::BarText = action {
        print!("{}", bar.current_text());
        return Ok(ExitCode::SUCCESS);
    }

    // Whoever holds the record lock is recording; its pid is in the file.
    let recording = match runtime::acquire("record")? {
        Acquired::Busy(pid) => Some(pid),
        Acquired::Mine(_) => None,
    };
    // A click while recording brings up the stop panel and then the
    // trimmer, which plays the recording back: video wants the GPU. The
    // settings panel doesn't, and software draws its first frame sooner.
    gui::use_renderer(match (action, recording) {
        (Action::Toggle, Some(_)) => gui::Renderer::Gpu,
        _ => gui::Renderer::Software,
    });
    match (action, recording) {
        (Action::Stop, Some(pid)) => {
            runtime::signal(pid, libc::SIGINT);
            return Ok(ExitCode::SUCCESS);
        }
        (Action::Toggle, Some(pid)) => {
            // The stop panel is a toggle too, and so is the trimmer after it.
            let ui_lock = match runtime::acquire("ui")? {
                Acquired::Busy(pid) => {
                    runtime::signal(pid, libc::SIGTERM);
                    return Ok(ExitCode::SUCCESS);
                }
                Acquired::Mine(lock) => lock,
            };
            let Some(current) = record::Current::read() else {
                // A recorder that doesn't say what it records (one started
                // by an older build) wouldn't survive the stop panel's
                // SIGUSR1: stop it the plain way.
                runtime::signal(pid, libc::SIGINT);
                return Ok(ExitCode::SUCCESS);
            };
            let current = Some(current);
            let request = review::run(review::Options {
                style,
                recorder: pid,
                current,
            });
            // The window's gone: let a click open a new one (rather than
            // stop this cut) while the trimmed file is written.
            drop(ui_lock);
            if let Some(request) = request {
                // Re-encoding (--exact-trim) at the quality last chosen,
                // which is most likely what this was recorded at.
                let quality = settings::Settings::load().quality;
                trim::run(request, exact_trim, encoder, quality, &bar);
            }
            return Ok(ExitCode::SUCCESS);
        }
        (Action::Stop, None) => {
            bar.show(baricon::Icon::Idle);
            eprintln!("screencast: not recording");
            return Ok(ExitCode::FAILURE);
        }
        (Action::Record, Some(_)) => {
            eprintln!("screencast: already recording");
            return Ok(ExitCode::FAILURE);
        }
        (Action::BarIcon, Some(_)) => return Ok(ExitCode::SUCCESS),
        (Action::BarIcon, None) => {
            if matches!(runtime::acquire("trim")?, Acquired::Mine(_)) {
                bar.show(baricon::Icon::Idle);
            }
            return Ok(ExitCode::SUCCESS);
        }
        (Action::BarText, _) => unreachable!(),
        // Nobody's recording or trimming, so an icon still saying otherwise
        // is stale (one that was killed outright).
        (Action::Record | Action::Toggle, None) => {
            if matches!(runtime::acquire("trim")?, Acquired::Mine(_)) {
                bar.show(baricon::Icon::Idle);
            }
        }
    }

    let monitors = monitors::list();
    let saved = settings::Settings::load();
    let mut ui_lock = None;
    let chosen = match action {
        Action::Record => saved,
        _ => {
            // The window is a toggle: a second `screencast` closes it.
            match runtime::acquire("ui")? {
                Acquired::Busy(pid) => {
                    runtime::signal(pid, libc::SIGTERM);
                    return Ok(ExitCode::SUCCESS);
                }
                Acquired::Mine(lock) => ui_lock = Some(lock),
            }
            let opts = ui::Options {
                style,
                monitors: monitors.clone(),
                settings: saved,
                dir: dir.clone(),
            };
            match ui::run(opts) {
                Some(chosen) => chosen,
                None => return Ok(ExitCode::SUCCESS),
            }
        }
    };
    if let Err(e) = chosen.save() {
        eprintln!("screencast: cannot save the settings: {e}");
    }

    // Take the record lock before letting go of the UI lock, so a toggle in
    // between can't open a second window.
    let lock = match runtime::acquire("record")? {
        Acquired::Mine(lock) => lock,
        Acquired::Busy(_) => {
            eprintln!("screencast: already recording");
            return Ok(ExitCode::FAILURE);
        }
    };
    drop(ui_lock);
    let plan = record::Plan::new(&chosen, &monitors, dir, encoder);
    record::run(plan, &bar, lock)?;
    Ok(ExitCode::SUCCESS)
}
