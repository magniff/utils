# calendar

A month view with todos for the waybar clock: click the clock and it opens in the middle of the screen, in the same look
as [airhub](airhub.md), [soundmanager](soundmanager.md) and [screencast](screencast.md). It replaces
gsimplecal.

```
 ‹              December 2026              ›
     Sunday, 6 December 2026 · 14:51:07

        Mo  Tu  We  Th  Fr  Sa  Su
   49   30   1   2   3   4   5  [6]
   50    7   8   9  10  11  12  13
   …
 Todo · Sun 6 Dec · 2 open              ↶ open on Tue 1 Dec
 ▢ Buy milk                                              ✎ ×
 ▢ Call the plumber                                      ✎ ×
 ■ Renew passport                                  (done)
 [ Add a todo for Sun 6 Dec…                              ]
 week 49 · day 340 of 365 · today
```

## Features

- **Today and a live clock** on top; today is an orange pill in the grid.
- **Monday-first weeks** (`--sunday` for Sunday) with **ISO week numbers** (`--no-week-numbers` hides them).
  Days of the months around are dimmed, weekends brighter.
- **The selected day's details** at the bottom: week, day of the year, and how far it is from today
  ("in 9 days", "yesterday").
- **Keyboard**: ←→ a day, ↑↓ a week, PgUp/PgDn (or `[` `]`, or the wheel, or the ‹ › arrows) a month,
  Shift+PgUp/PgDn (or `{` `}`) a year, Home (or `t`, or a click on the month) back to today, Esc or a
  click outside to close. Following today carries on past midnight.
- **Todos for each day**, under the month. A dot under a day's number shows it has todos open (red once
  the day is past, faint when they're all done), and "↶ open on …" in the corner jumps to the last day
  before today with one left open. `a` (or Tab, Enter, or a click) goes to the entry: Enter adds a todo
  to the selected day; ↑↓ pick one, and then (with the entry empty) Space ticks it off, Enter or F2 edits
  it (its text goes into the entry: Enter saves, Esc cancels), Del removes it, once you've confirmed
  (Enter or `y` yes, Esc or `n` no). Alt+arrows still move the day, Esc clears the entry and then goes
  back to the grid. With the mouse, a click on a todo ticks it, its ✎ edits it and its × removes it
  (after the same confirmation).

  The todos are kept in a SQLite database, `$XDG_DATA_HOME/calendar/todos.db` (`~/.local/share/…`;
  `--db <file>` for another), one `todos` table (`id`, `day` as `2026-12-06`, `text`, `done`,
  `created`), so `sqlite3` reads and writes them too. The panel keeps one width whatever day is picked.

## Install

See the [top-level README](../README.md#build-and-install).

## Usage

### Waybar

Keep waybar's own `clock` module for the time in the bar, and open the calendar from it. The calendar
replaces the clock's tooltip, and a `format-alt` would also toggle on the same click, so leave both out:

```jsonc
"clock": {
  "format": "{:%a %b %d  %H:%M:%S}",
  "interval": 1,
  "tooltip": false,
  "on-click": "pkill -x calendar || ~/.local/bin/calendar"
}
```

### Hyprland

The window's layer-shell namespace is `calendar` (and `calendar-catcher` for the transparent
surface that takes the clicks outside it). For it to appear at once, like the other utilities,
leave both out of the layer animations; see the [README](../README.md).

## Theming

Shared with the other utilities (see the [top-level README](../README.md#theming)): your rules go in
`~/.config/calendar/style.css`. The widget tree is at the top of
[`src/bin/calendar/style.css`](../src/bin/calendar/style.css); `calendar --dump-css` prints the whole
theme.
