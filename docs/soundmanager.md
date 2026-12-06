# soundmanager

A small, rofi-style sound device manager for Hyprland (and other Wayland compositors), written in
Rust. The audio sibling of [airhub](airhub.md) and [screencast](screencast.md).

Type to filter, arrow keys to move and to change the volume, `Enter` to switch output. Works with
**PipeWire** (via `pipewire-pulse`) and plain **PulseAudio**.

```
 Sound                         Output  Input  Apps  Cards

 ┌────────────────────────────────────────────────────────┐
 │ Type to filter…                                        │
 └────────────────────────────────────────────────────────┘

   Blue Microphones Analog Stereo      speaker usb   ━━━━━━━━━─  95%
 ● JBL Flip 5            SBC  speaker  bluetooth     ━━━━━━━━━─  98%
   USB Audio Front Headphones       headphones usb   ━━━━━━━━━━ 100%
   USB Audio S/PDIF Output         speaker digital   ━━━━────── 40%

 out: JBL Flip 5 98%          Enter default · ←→ volume · ^M mute
```

## Features

- **Four tabs** — `Output` and `Input` devices, `Apps` (what's playing or recording right now)
  and `Cards` (hardware profiles). `Tab` / `Shift+Tab` switches between them.
- **Pick the default device** — `Enter` on an output or input makes it the system default (marked
  with a dot and a `default` tag; PipeWire remembers it across restarts) *and every running stream
  moves to it*, so "switch to headphones" really switches.
- **Per-app routing and card profiles** — `Enter` on an app opens a list of devices to move just
  that app to; on a card it opens the profile list (HDMI vs. analog, A2DP vs. headset mode, or a
  card that's turned off).
- **Volume from the keyboard** — `←` / `→` in 5% steps (`Shift` for 1%), up to 150%, for devices and
  individual apps alike. The mouse wheel over a volume meter works too.
- **Live signal meters** — a thin green bar under each device's volume shows its signal level right
  now, and a device that's playing or picking up sound lights up, so you can tell at a glance which
  output is outputting and which mic is hearing you. (This records a little from every device while
  the window is open, like pavucontrol does, so e.g. a webcam's mic-in-use light may come on;
  `--no-meters` turns it off.)
- **Live** — follows `pactl subscribe`, so headsets plugging in, other mixers and media keys show
  up instantly.
- **Useful tags** — Bluetooth codec, device kind (headphones, speaker, webcam, …) and how it's
  attached (usb, bluetooth, hdmi, digital).
- **Themeable with CSS** — every color, size and spacing comes from a GTK stylesheet you can
  override, with live reload.
- **Launcher-style overlay** — opens as a layer-shell surface (like rofi): a panel centred on the screen, grabbing the keyboard; Esc or a click outside the panel closes it.

| Key                 | Action                                                           |
|---------------------|------------------------------------------------------------------|
| `Enter`             | set as default device / move app / pick card profile (or double click) |
| `↑` / `↓`           | move the selection (`PgUp` / `PgDn` jump)                        |
| `←` / `→`           | volume −5% / +5% (`Shift`: 1%)                                   |
| `Ctrl+M`            | mute / unmute the selected device or app                         |
| `Ctrl+P`            | profiles of the selected device's card                           |
| `Tab` / `Shift+Tab` | next / previous tab                                              |
| `F5`                | refresh now                                                      |
| `Esc`               | back out of a list of choices, otherwise quit                    |

## Install

See the [top-level README](../README.md#build-and-install): `contrib/install.sh` builds all the
utilities and installs them into `~/.local/bin`.

## Usage

```sh
soundmanager            # opens on the Output tab
soundmanager --input    # or --apps, --cards
```

### Hyprland

soundmanager opens as a layer-shell overlay (namespace `soundmanager`), so it needs no window rules.
Bind it to a key in `hyprland.conf`:

```ini
bind = $mainMod, S, exec, soundmanager
```

Target it with `layerrule`s (e.g. blur behind a translucent theme) via the `soundmanager` namespace.

### Waybar

`soundmanager --bar-icon` keeps a speaker icon of the master volume up to date for the bar: its
waves light up with the volume, a level bar underneath shows the exact value (amber past 100%),
and it turns grey with a red cross when muted. It runs in the background without a window,
follows `pactl subscribe` (no polling), rewrites `$XDG_RUNTIME_DIR/soundmanager/volume.svg` on
every change and sends waybar `SIGRTMIN+8` to redraw it (`--icon <file>` and `--signal <n>`
change those). Only one watcher runs at a time. Start it with the session:

```ini
exec-once = soundmanager --bar-icon
```

Then, with waybar's `image` module, the icon follows the volume, a click toggles the manager and
the mouse wheel changes the default output's volume:

```jsonc
"modules-right": ["image#soundmanager", /* … */],

"image#soundmanager": {
  "path": "/run/user/1000/soundmanager/volume.svg",
  "signal": 8,
  "size": 16,
  "tooltip": false,
  "on-click": "pkill -x soundmanager || ~/.local/bin/soundmanager",
  "on-scroll-up": "wpctl set-volume -l 1.5 @DEFAULT_AUDIO_SINK@ 5%+",
  "on-scroll-down": "wpctl set-volume @DEFAULT_AUDIO_SINK@ 5%-"
}
```

To show the percentage next to the icon, group it with waybar's `pulseaudio` module:

```jsonc
"modules-right": ["group/sound", /* … */],

"group/sound": {
  "orientation": "horizontal",
  "modules": ["image#soundmanager", "pulseaudio"]
},

"pulseaudio": {
  "format": "{volume}%",
  "format-muted": "mute",
  "on-click": "pactl set-sink-mute @DEFAULT_SINK@ toggle",
  "on-click-right": "pkill -x soundmanager || ~/.local/bin/soundmanager"
}
```

(The watcher calls itself `soundmanagerbar`, so `pkill -x soundmanager` only closes the window.)

For a static icon instead, point `path` at [`assets/soundmanager.svg`](../assets/soundmanager.svg)
and drop `signal`. Or keep waybar's `pulseaudio` module and point its `on-click` at `soundmanager`.

On compositors without `wlr-layer-shell`, it falls back to a normal undecorated window with app id
`soundmanager`.

## Theming

The whole UI is styled with GTK CSS. soundmanager loads its built-in theme first, then
`~/.config/soundmanager/style.css` on top of it (or the file given with `--style <file>`).
The user stylesheet is **reloaded live** whenever you save it, and parse errors are printed to stderr.

Start from the default theme:

```sh
mkdir -p ~/.config/soundmanager
soundmanager --dump-css > ~/.config/soundmanager/style.css
```

or override only what you want, e.g.:

```css
@define-color accent #89b4fa;

.volume progressbar > trough > progress {
  background: @accent;
}
```

Useful selectors: `.root` (also `.output` / `.input` / `.apps` / `.cards`, `.picking`,
`.message`), `.tabs .tab` (`.active`), `entry.search`, `row.device` (`.default`, `.muted`,
`.running`, `.sounding`), `row.stream` (`.playback` / `.recording`, `.running` / `.paused`, `.muted`),
`row.card` (`.active` / `.off`), `row.choice` (`.current`, `.unavailable`), `.indicator`, `.name`,
`.tag.default`, `.tag.codec`, `.tag.kind`, `.tag.bus`, `.tag.target`, `.volume progressbar` and `.volume .percent`
(both also `.muted` / `.over`), `.volume .level .fill` (the live signal), `.footer .status` and `.footer .keys`. The full widget tree is
documented at the top of [`src/bin/soundmanager/style.css`](../src/bin/soundmanager/style.css). To explore it live, run
`GTK_DEBUG=interactive soundmanager`.

## Requirements

- **PipeWire** with `pipewire-pulse` (or PulseAudio).
- **`pactl`** (`pacman -S libpulse`), which soundmanager uses to talk to the sound server.
- **GTK 4** (≥ 4.12) and **gtk4-layer-shell** (`pacman -S gtk4 gtk4-layer-shell`).
- A Wayland compositor (with `wlr-layer-shell` for the overlay mode).
