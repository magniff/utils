# calendar

A month view for the waybar clock: click the clock and it opens in the middle of the screen, in the same look
as [airhub](airhub.md), [soundmanager](soundmanager.md) and [screencast](screencast.md). It replaces
gsimplecal.

```
 ‹              December 2026              ›
     Sunday, 6 December 2026 · 14:51:07

        Mo  Tu  We  Th  Fr  Sa  Su
   49   30   1   2   3   4   5  [6]
   50    7   8   9  10  11  12  13
   …
 Sun 6 Dec · week 49 · day 340 of 365 · today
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

The window's layer-shell namespace is `calendar`; it pops in like the other utilities:

```lua
hl.layer_rule({ name = "calendar", match = { namespace = "calendar" }, animation = "popin 90%" })
```

## Theming

Shared with the other utilities (see the [top-level README](../README.md#theming)): your rules go in
`~/.config/calendar/style.css`. The widget tree is at the top of
[`src/bin/calendar/style.css`](../src/bin/calendar/style.css); `calendar --dump-css` prints the whole
theme.
