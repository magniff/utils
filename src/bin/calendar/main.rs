mod date;
mod todo;
mod ui;

use std::process::ExitCode;

use utils::cli::Cli;
use utils::{Program, gui};

const PROGRAM: Program = Program {
    name: "calendar",
    css: include_str!("style.css"),
};

const USAGE: &str = "\
usage: calendar [--sunday] [--no-week-numbers] [--db <file>] [--style <file.css>] [--dump-css]

  A month view with todos: today and the time on top, the month below, the
  selected day's todos under it. Arrows move by a day or a week, PgUp/PgDn
  (or the wheel) by a month, Shift+PgUp/PgDn by a year, Home back to today;
  Esc or a click outside closes it.

  a (or Tab, Enter) goes to the todo entry: Enter adds a todo to the selected
  day; Up/Down pick one, then Space ticks it off, Enter or F2 edits it, Del
  removes it (once confirmed). Alt+arrows move the day, Esc comes back. A
  click on a todo ticks it, its pencil edits it, its x removes it.

      --sunday            start weeks on Sunday (default: Monday)
      --no-week-numbers   hide the ISO week numbers
      --db <file>         the todo database
                          (default: $XDG_DATA_HOME/calendar/todos.db)
  -s, --style <file>      stylesheet to load on top of the default theme
                          (default: $XDG_CONFIG_HOME/calendar/style.css)
      --dump-css          print the default theme and exit
  -h, --help              show this help";

fn main() -> anyhow::Result<ExitCode> {
    gui::use_renderer(gui::Renderer::Software);
    let mut cli = Cli::new(PROGRAM, USAGE);
    let mut first_weekday = date::MONDAY;
    let mut week_numbers = true;
    let mut db = todo::Store::default_path();
    while let Some(arg) = cli.arg()? {
        match arg.as_str() {
            "--sunday" => first_weekday = date::SUNDAY,
            "--monday" => first_weekday = date::MONDAY,
            "--no-week-numbers" => week_numbers = false,
            "--db" => db = cli.value("--db", "a file")?.into(),
            other => return Err(cli.unknown(other)),
        }
    }
    let code = ui::run(ui::Options {
        style: cli.style(),
        first_weekday,
        week_numbers,
        db,
    });
    Ok(ExitCode::from(code.value() as u8))
}
