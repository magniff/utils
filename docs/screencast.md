# screencast

A small, rofi-style screen recorder for Hyprland (and other wlroots compositors), written in Rust.
A sibling of [airhub](airhub.md) and [soundmanager](soundmanager.md).

Pick an output, a resolution, a frame rate, a quality and the sound to record along (the system's,
a microphone's, both or none), press `Enter`, and it records the screen to an H.264 MP4 in `~/Videos`. Run it again (or click the bar icon) to stop.

```
 Screencast                                   H.264 · MP4
 Dell Inc. AW3225QF · 3840×2160 @ 240 Hz

   Output       [DP-2]
   Resolution   [3840×2160]  2560×1440  1920×1080  1280×720
   Frame rate    30 fps  [60 fps]  120 fps
   Quality       compact  [balanced]  high
   System sound  off  [default]  Flock Safety  Speakers  Front Headphones   ▬▬▬▬───
   Microphone    off  default  [Microphone]  Line Input  Flock Safety      ▬───────

 ┌────────────────────────────────────────────────────────┐
 │ ●  Start recording                               Enter │
 └────────────────────────────────────────────────────────┘
 3840×2160 · 60 fps · balanced · system + mic → ~/Videos   ↑↓ select · ←→ change
```

## Features

- **Six settings, remembered:** the output, the resolution (native or scaled down to
  1440p / 1080p / 720p, keeping the aspect ratio), the frame rate (30 / 60 / 120 fps, up to the
  monitor's refresh rate), the quality, and the sound. The last choices are kept in
  `~/.local/state/screencast/settings`.
- **Sound, optional:** *System sound* records what an output plays (through its monitor), and
  *Microphone* an input; each is off, *default* (whatever the default device is when the recording
  starts) or a device by name (the default, should it be gone). Device names drop the words they
  share with another device on the list ("USB Audio Speakers" shows as "Speakers"); the full name is
  the tooltip. Each row has a live meter of what it would record, the same meter as
  [soundmanager](soundmanager.md)'s. Sound is AAC, in the same MP4. One source is recorded
  straight; both are mixed first, in a sink of screencast's own that nothing plays ("Screencast-mix",
  a null sink with a loopback from each into it), which is there only while the recording lasts.
  The trimmer plays the sound along and keeps it in the cut. The sound stays in step with the
  picture when the machine is busy: wf-recorder is given a buffer of seconds, not its usual 85 ms,
  so a stall delays the sound instead of losing some of it (which would put the rest early).
- **Quality:** constant quality, so a still desktop takes little and motion takes what it needs.
  Measured on busy 4K 60 fps footage (a game video playing on the desktop):

  | quality            | NVENC | x264 CRF | 4K60, busy | VMAF |
  |--------------------|-------|----------|------------|------|
  | compact            | cq 34 | 22       | ~12.5 Mbps | 93.4 |
  | balanced (default) | cq 30 | 18       | ~18 Mbps   | 95.8 |
  | high               | cq 24 | 16       | ~31 Mbps   | 97.4 |

  Balanced looks like high at a little over half the size. Compact softens fine detail in
  motion; text stays sharp.
- **H.264 in MP4,** with a constant frame rate. It uses NVENC when the machine has an NVIDIA GPU,
  which keeps up with 4K at 60 fps and more, and falls back to x264 otherwise. Files are named
  `screencast_2026-12-05_14-03-22.mp4`.
- **One command toggles:** `screencast` stops the running recording if there is one, closes
  the window if it's open, and otherwise opens it. That's all a key binding or a bar click needs.
- **Stop, then trim:** clicking the bar icon while recording opens a small panel with the time
  so far and a Stop button (Esc leaves it recording). Once stopped, the same window shows the
  recording with a timeline: drag the start and end handles (the preview follows the handle),
  `Space` plays the selection in a loop. Next to **Save** is the name to save it as, the
  recording's own to begin with; change it there (`.mp4` is added). **Save** (`Enter`) keeps what's
  selected under that name: with nothing cut off, the file is only renamed; with something cut,
  the window closes right away and the file is cut in the background, under the new name (the
  original goes once the cut is there). You get a notification when it starts and another when
  it's done. The video is copied, not re-encoded, so even long recordings take
  a moment with no loss of quality. A copy can only begin at a keyframe (there's one every
  second), so the file keeps up to a second before the start, and an MP4 edit list tells players
  to skip it. mpv, browsers and most editors do; with `--exact-trim` the cut is re-encoded
  instead, frame-exact everywhere. `Esc` leaves the file as it was, under its own name, and
  **Discard** (`Del`, twice) deletes it.
- **Waybar icon:** a screen with an orange dot. While it records, the screen turns red, the dot
  blinks and the time shows next to it. While a trim is saved, the dot fills up like a pie, with
  the percentage next to it.
- **A notification when it's done,** with the file, its length and its size, or with
  wf-recorder's error if the recording failed.

| Key                   | Action                           |
|-----------------------|----------------------------------|
| `Enter` / `Space`     | start recording                  |
| `↑` / `↓` (`Tab`)     | pick a setting                   |
| `←` / `→`             | change it                        |
| `Esc` / `q`           | quit                             |

Clicking works too: a choice selects it, and the button starts recording.

## Install

See the [top-level README](../README.md#build-and-install): `contrib/install.sh` builds all the
utilities and installs them into `~/.local/bin`.

## Usage

```sh
screencast            # open / close the window; while recording, the stop panel
screencast --record   # start right away with the last settings
screencast --stop     # stop the recording now, without trimming
screencast --dir ~/Screencasts --encoder libx264
screencast --exact-trim   # re-encode trims, so they start on the exact frame everywhere
```

Stopping sends the recorder `SIGINT`, so `pkill -INT screencastrec` works as well, and so does
`Ctrl+C` when it was started from a terminal. wf-recorder's output from the last recording is in
`$XDG_RUNTIME_DIR/screencast/wf-recorder.log`.

### Hyprland

The window is a layer-shell overlay (namespace `screencast`), so it needs no window rules. It
closes before recording starts, so it isn't in the video:

```ini
bind = $mainMod SHIFT, P, exec, ~/.local/bin/screencast
exec-once = ~/.local/bin/screencast --bar-icon
```

For it to appear at once, like the other panels, leave it (and `screencast-catcher`, the
transparent surface that takes the clicks outside it) out of the layer animations; see the
[README](../README.md). The blur behind it comes from the app's CSS, `backdrop-filter` on `.root`.

The settings panel is drawn in software, which puts it up sooner; the stop panel and the trimmer
after it use the GPU, for the video.

### Waybar

The recorder rewrites `$XDG_RUNTIME_DIR/screencast/icon.svg` when it starts and stops, and
once a second while it records (to blink the dot). Each time, it sends waybar `SIGRTMIN+9` to
redraw (`--icon <file>` and `--signal <n>` change those). `screencast --bar-icon` writes the
idle icon once, so the file exists from the start of the session:

```jsonc
"modules-right": ["group/screencast", /* … */],

"group/screencast": {
  "orientation": "horizontal",
  "modules": ["image#screencast", "custom/screencast"]
},

// The time while recording, the percentage while saving; hidden otherwise.
// Its class is recording / saving / idle, for #custom-screencast.recording etc.
"custom/screencast": {
  "exec": "~/.local/bin/screencast --bar-text",
  "return-type": "json",
  "interval": "once",
  "signal": 9,
  "tooltip": false,
  "on-click": "~/.local/bin/screencast"
},

"image#screencast": {
  "path": "/run/user/1000/screencast/icon.svg",
  "signal": 9,
  "size": 16,
  "tooltip": false,
  "on-click": "~/.local/bin/screencast",
  "on-click-right": "~/.local/bin/screencast --stop"
}
```

For a static icon instead, point `path` at [`assets/screencast.svg`](../assets/screencast.svg) and
drop `signal`.

## Theming

It works like soundmanager. The built-in theme loads first, then `~/.config/screencast/style.css`
on top of it (or the file given with `--style`), and that file is reloaded live when it changes.
`screencast --dump-css` prints the default theme, and the widget tree is documented at the top of
[`src/bin/screencast/style.css`](../src/bin/screencast/style.css).

## Requirements

- **wf-recorder** (`pacman -S wf-recorder`), which does the capturing, and **ffmpeg**.
- **GTK 4** (≥ 4.12) and **gtk4-layer-shell**.
- **hyprctl**, to list the monitors. Without it, wf-recorder picks the output.
- For sound: **pactl** and **parec** (`pacman -S libpulse`) on PulseAudio or PipeWire's
  pipewire-pulse, to list the devices, meter them and mix two of them.
- **notify-send** (optional), for the notifications.
