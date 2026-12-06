mod date;
mod ui;

use std::process::ExitCode;

use utils::cli::Cli;
use utils::{Program, gui};

const PROGRAM: Program = Program {
    name: "calendar",
    css: include_str!("style.css"),
};

const USAGE: &str = "\
usage: calendar [--sunday] [--no-week-numbers] [--style <file.css>] [--dump-css]

  A month view that drops down from the bar's clock: today and the time on
  top, the month below. Arrows move by a day or a week, PgUp/PgDn (or the
  wheel) by a month, Shift+PgUp/PgDn by a year, Home back to today; Esc or a
  click outside closes it.

      --sunday            start weeks on Sunday (default: Monday)
      --no-week-numbers   hide the ISO week numbers
  -s, --style <file>      stylesheet to load on top of the default theme
                          (default: $XDG_CONFIG_HOME/calendar/style.css)
      --dump-css          print the default theme and exit
  -h, --help              show this help";

fn main() -> anyhow::Result<ExitCode> {
    gui::use_renderer(gui::Renderer::Software);
    let mut cli = Cli::new(PROGRAM, USAGE);
    let mut first_weekday = date::MONDAY;
    let mut week_numbers = true;
    while let Some(arg) = cli.arg()? {
        match arg.as_str() {
            "--sunday" => first_weekday = date::SUNDAY,
            "--monday" => first_weekday = date::MONDAY,
            "--no-week-numbers" => week_numbers = false,
            other => return Err(cli.unknown(other)),
        }
    }
    let code = ui::run(ui::Options {
        style: cli.style(),
        first_weekday,
        week_numbers,
    });
    Ok(ExitCode::from(code.value() as u8))
}
