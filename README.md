# utils

Rofi-style desktop utilities for Hyprland, written in Rust: several programs from one crate, sharing
one GTK shell and one look.

| program        | what it is                                                                  | docs                                         |
| -------------- | --------------------------------------------------------------------------- | -------------------------------------------- |
| `airhub`       | Wi-Fi + Bluetooth hub (iwd / NetworkManager, BlueZ), with QR-code sharing    | [docs/airhub.md](docs/airhub.md)             |
| `soundmanager` | sound devices, apps and cards (PipeWire / PulseAudio), with a waybar icon    | [docs/soundmanager.md](docs/soundmanager.md) |
| `screencast`   | screen recorder with a trimmer and a waybar icon                             | [docs/screencast.md](docs/screencast.md)     |
| `calendar`     | month view with per-day todos (SQLite), opened from the waybar clock         | [docs/calendar.md](docs/calendar.md)         |

`airhub-iwd-secret` is airhub's tiny root helper for reading saved iwd passphrases (see
[docs/airhub.md](docs/airhub.md#sharing-a-wi-fi-network)).

## Layout

```
src/
  lib.rs              the shared library (`utils`):
  gui.rs                the one-window GTK app, the layer-shell overlay, theme loading, widget helpers
  cli.rs                --style / --dump-css / --help, shared by every program
  bar.rs                waybar icons: writing them, signalling waybar, the icon palette
  meter.rs              live sound level meters (soundmanager's devices, screencast's sound)
  lock.rs paths.rs process.rs   lock files, XDG directories, child processes and notifications
  style/base.css      the shared theme: palette, panel, lists, entries, buttons, status line
  bin/
    airhub/           main.rs + its own modules + style.css (its own rules only)
    soundmanager/     …
    screencast/       …
    calendar/         …
    airhub-iwd-secret.rs
assets/               the programs' icons
contrib/              install scripts, airhub's polkit policy
```

Each program is a `Program { name, css }`. Its name is the binary, the window's CSS class, its
layer-shell namespace (for Hyprland layer rules) and its directory under `$XDG_CONFIG_HOME` and
`$XDG_RUNTIME_DIR`. `css` is its own stylesheet, loaded on top of `style/base.css`.

A panel's window is only the panel's size, centred by the compositor; a click outside it lands on a
second, transparent layer surface over the rest of the screen (namespace `<name>-catcher`), put up
just after the panel's first frame, so painting it doesn't hold the panel up. For the panels to
appear the moment they're clicked, leave both out of Hyprland's layer animations:

```ini
layerrule {
    name = utils_no_anim
    no_anim = on
    match:namespace = ^(airhub|soundmanager|calendar|screencast)(-catcher)?$
}
```

Only one panel is open at a time: opening one closes any other (each open panel holds a lock in
`$XDG_RUNTIME_DIR/utils`, and a new one sends the others the SIGTERM that closes them like Esc).

A new utility is a new `src/bin/<name>/main.rs` that declares its `Program` and calls `utils::gui::run`
with a builder that makes the window (`gui::window`) and sets its panel (`gui::set_content`).

## Build and install

```sh
contrib/install.sh             # cargo build --release, then install the programs into ~/.local/bin
contrib/install.sh --restart   # …and restart soundmanager's bar icon watcher on the new binary
sudo contrib/install-iwd-helper.sh   # once: airhub's root helper and polkit policy
```

`cargo test` runs the tests of the library and of every program.

## Theming

Every program loads the shared theme, then its own rules, then your stylesheet,
`~/.config/<program>/style.css` (or `--style <file>`), which is reloaded live whenever you save it. Colours
are defined once at the top of the shared theme, so overriding one there applies to the whole panel:

```css
@define-color accent #89b4fa;
```

`<program> --dump-css` prints the whole built-in theme, with the program's widget tree documented in it.
GTK's inspector helps too: `GTK_DEBUG=interactive <program>`.

## Requirements

GTK 4 (≥ 4.12) and gtk4-layer-shell (`pacman -S gtk4 gtk4-layer-shell`) on a Wayland compositor; each
program's own needs (iwd/NetworkManager/BlueZ, pactl, wf-recorder/ffmpeg, SQLite, …) are listed in its docs.

## License

MIT
