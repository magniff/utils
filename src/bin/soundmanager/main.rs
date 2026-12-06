mod baricon;
mod meter;
mod pulse;
mod ui;

use std::path::PathBuf;
use std::process::ExitCode;

use utils::cli::Cli;
use utils::{Program, gui, process};

const PROGRAM: Program = Program {
    name: "soundmanager",
    css: include_str!("style.css"),
};

const USAGE: &str = "\
usage: soundmanager [--style <file.css>] [--no-meters] [--dump-css] [--input | --apps | --cards]
       soundmanager --bar-icon [--icon <file.svg>] [--signal <n>]

  -s, --style <file>  stylesheet to load on top of the default theme
                      (default: $XDG_CONFIG_HOME/soundmanager/style.css)
      --input         open on the Input tab
      --apps          open on the Apps tab
      --cards         open on the Cards tab
      --no-meters     don't show live signal levels (which keep every device
                      open, e.g. webcam microphones, while the window is up)
      --dump-css      print the default theme and exit

      --bar-icon      don't open a window: keep an SVG icon of the master
                      volume up to date for waybar's image module, and send
                      waybar SIGRTMIN+<n> whenever it changes
      --icon <file>   where to write it
                      (default: $XDG_RUNTIME_DIR/soundmanager/volume.svg)
      --signal <n>    the image module's signal (default: 8)
  -h, --help          show this help";

fn main() -> anyhow::Result<ExitCode> {
    gui::use_renderer(gui::Renderer::Software);
    let mut cli = Cli::new(PROGRAM, USAGE);
    let mut tab = ui::Tab::Output;
    let mut meters = true;
    let mut bar_icon = false;
    let mut icon = None;
    let mut signal = baricon::DEFAULT_SIGNAL;
    while let Some(arg) = cli.arg()? {
        match arg.as_str() {
            "--no-meters" => meters = false,
            "--bar-icon" => bar_icon = true,
            "--icon" => icon = Some(PathBuf::from(cli.value(&arg, "a file")?)),
            "--signal" => signal = cli.parse(&arg, "a number")?,
            "--output" => tab = ui::Tab::Output,
            "--input" => tab = ui::Tab::Input,
            "--apps" => tab = ui::Tab::Apps,
            "--cards" => tab = ui::Tab::Cards,
            other => return Err(cli.unknown(other)),
        }
    }

    // GTK owns the main thread; pactl calls run on this runtime and their
    // results are handed back to the GTK loop.
    let runtime = tokio::runtime::Runtime::new()?;
    if bar_icon {
        // A different process name, so the bar's window toggle
        // (`pkill -x soundmanager`) doesn't take the watcher down with it.
        process::set_name(c"soundmanagerbar");
        // Runs for the whole session and rides out sound server restarts,
        // so no up-front check.
        let path = icon.unwrap_or_else(baricon::default_path);
        runtime.block_on(baricon::run(path, signal))?;
        return Ok(ExitCode::SUCCESS);
    }
    runtime.block_on(pulse::check())?;

    // Keep the runtime alive (and entered) for the duration of the app: the
    // action worker and the `pactl subscribe` listener live on it.
    let _guard = runtime.enter();
    let code = ui::run(ui::Options {
        style: cli.style(),
        tab,
        meters,
    });
    Ok(ExitCode::from(code.value() as u8))
}
