# airhub

A small, rofi-style **Wi-Fi + Bluetooth** hub for Hyprland (and other Wayland compositors), written in Rust.
One overlay, two tabs: networks from **iwd** or **NetworkManager**, devices from **BlueZ**, all over D-Bus
(no shelling out to `iwctl`, `nmcli` or `bluetoothctl`).

```
 ┌───────────────────────┐
 │ ● Wi-Fi │ ● Bluetooth │                      iwd   on
 └───────────────────────┘
 ┌──────────────────────────────────────────────────────┐
 │ Type to filter networks…                             │
 └──────────────────────────────────────────────────────┘

   ● HomeNet                     saved  wpa  share  ████
     CoffeeShop                         wpa         ███░
     OpenGuest                                      █░░░

 connected: HomeNet
```

## Features

- **Two tabs, one set of keys** — `Tab` (or a click) switches between Wi-Fi and Bluetooth; a lit dot on
  each tab shows that radio has a connection.
- **One key does the right thing** — `Enter` (or a double click) disconnects what's connected and
  connects to anything else: Wi-Fi networks prompt for a passphrase if they aren't saved yet, new
  Bluetooth devices are paired and trusted on the spot. A single click only selects.
- **Never stuck waiting** — a connection attempt doesn't lock the UI: `Esc` cancels it, and picking
  another network or device cancels it and switches to that one instead.
- **Inline Bluetooth pairing** — a BlueZ pairing agent puts passkey confirmation, PIN entry and "type
  this code on your keyboard" in the same window.
- **Radio power** — `Ctrl+P` turns the visible tab's radio on or off.
- **Share Wi-Fi as a QR code** — saved networks get a share button (or `Ctrl+S`); a phone camera joins
  the network by scanning it.
- **Live lists** — Wi-Fi signal strength, saved/secured markers; Bluetooth device type, battery level
  and signal. Bluetooth scans only while its tab is visible (it slows Wi-Fi down on combo chips).
- **Stable order** — refreshes never reshuffle the list: networks and devices that go away are removed,
  new ones are added at the bottom, everything else stays put.
- **Manual rescan** — `F5`, `Ctrl+R` or the `↻` button rescans the visible tab (a full Wi-Fi scan, or a
  fresh Bluetooth discovery). Entries not seen again yet stay listed until the scan is over.
- **Themeable with CSS** — every color, size and spacing comes from a GTK stylesheet you can
  override, with live reload.
- **Launcher-style overlay** — opens as a layer-shell surface (like rofi): a panel centred on the screen, grabbing the keyboard; Esc or a click outside the panel closes it.
- **Desktop notification** on successful connect.

| Key        | Action                                                        |
|------------|---------------------------------------------------------------|
| `Enter`    | connect / disconnect the selected network or device (or double click) |
| `↑` / `↓`  | move the selection                                            |
| `Tab`      | switch between Wi-Fi and Bluetooth                            |
| `Ctrl+P`   | toggle the visible tab's radio                                |
| `Ctrl+S`   | share the selected saved Wi-Fi network as a QR code           |
| `Ctrl+D`   | forget (unpair) the selected Bluetooth device, after confirm  |
| `F5` / `Ctrl+R` | rescan the visible tab (also the `↻` button)             |
| `Esc`      | close the modal / prompt, cancel the connection attempt, otherwise quit |

Either radio may be missing (no Wi-Fi card, no Bluetooth adapter); its tab then says why.

## Install

See the [top-level README](../README.md#build-and-install): `contrib/install.sh` builds all the
utilities and installs them into `~/.local/bin`.

## Usage

```sh
airhub              # opens on the Wi-Fi tab
airhub bluetooth    # opens on the Bluetooth tab
airhub --share      # opens with a QR code for the connected Wi-Fi network
```

### Hyprland

airhub opens as a layer-shell overlay (namespace `airhub`), so it needs no window rules. Bind it to a key:

```ini
bind = $mainMod, W, exec, airhub
bind = $mainMod, B, exec, airhub bluetooth
```

Target it with `layerrule`s (e.g. blur behind a translucent theme) via the `airhub` namespace.

### Waybar

[`assets/airhub.svg`](../assets/airhub.svg) is a small Control-Center-style icon (two toggle switches) for the
bar. With waybar's `image` module, a click toggles the hub and a right click opens it on Bluetooth:

```jsonc
"modules-right": ["image#airhub", /* … */],

"image#airhub": {
  "path": "/home/you/.config/waybar/icons/airhub.svg",
  "size": 16,
  "tooltip": false,
  "on-click": "pkill -x airhub || ~/.local/bin/airhub",
  "on-click-right": "pkill -x airhub || ~/.local/bin/airhub bluetooth"
}
```

On compositors without `wlr-layer-shell`, it falls back to a normal undecorated window with app id `airhub`.

## Sharing a Wi-Fi network

Saved networks get a **share** button (or press `Ctrl+S` on the selected one). It opens a QR code that a
phone camera understands; scanning it joins the network.

With **NetworkManager** this works out of the box (the secret comes from NM over D-Bus).

With **iwd**, saved passphrases live root-only in `/var/lib/iwd` and iwd has no API to read them back, so
airhub uses a tiny helper (`airhub-iwd-secret`, run via `pkexec`) that prints the passphrase of exactly one
saved network. Install it together with its polkit policy once:

```sh
cargo build --release
sudo contrib/install-iwd-helper.sh          # `remove` to uninstall
```

The policy lets the user of an active local session run it without a password, the same trust
NetworkManager extends by default. If you'd rather be asked for your password, change `allow_active` to
`auth_admin_keep` in `/usr/share/polkit-1/actions/org.airhub.iwd-secret.policy` (this needs a running
polkit agent). An existing install of nwcli's identical helper (`/usr/local/libexec/nwcli-iwd-secret`) is
picked up too.

## Theming

The whole UI is styled with GTK CSS. airhub loads its built-in theme first, then
`~/.config/airhub/style.css` on top of it (or the file given with `--style <file>`).
The user stylesheet is **reloaded live** whenever you save it, and parse errors are printed to stderr.

Start from the default theme:

```sh
mkdir -p ~/.config/airhub
airhub --dump-css > ~/.config/airhub/style.css
```

or override only what you want, e.g.:

```css
@define-color accent #89b4fa;

row.item:selected {
  background: @accent;
  color: #11111b;
}
```

Useful selectors: `.root` (also `.busy`, `.prompting`, `.sharing`, `.off`), `button.tab` (also `.wifi`,
`.bluetooth`, `.active`, `.connected`, `.off`, `.unavailable`), `.header .detail`, `button.rescan`
(`.scanning`), `.header .power` (`.on` / `.off`), `entry.search`, `row.item` (also `:selected`, `:hover`, `.connecting`, `.connected`; Wi-Fi
rows are `.network` with `.saved`, `.secured`; Bluetooth rows are `.device` with `.paired`, `.trusted`),
`.item .indicator`, `.item .name`, `.tag.progress`, `.tag.saved`, `.tag.security`, `.tag.kind`,
`.tag.paired`, `.tag.battery` (`.low`), `.signal` with its `.bar` / `.bar.filled` children, `button.share`,
`.prompt .title`, `.prompt .code`, `entry.password`, `entry.pin`, `.prompt .error`, `.status`, and the
share modal's `.share-backdrop`, `.share-card`, `.qr` (drawn in its CSS `color` on its `background`) and
`.secret`. The full widget tree is documented at the top of [`src/bin/airhub/style.css`](../src/bin/airhub/style.css). To explore it
live, run `GTK_DEBUG=interactive airhub`.

## Requirements

- **iwd** (`net.connman.iwd`) or **NetworkManager** (`org.freedesktop.NetworkManager`) for Wi-Fi, and/or
  **BlueZ** (`systemctl enable --now bluetooth`) for Bluetooth, on the system bus.
- **GTK 4** (≥ 4.12) and **gtk4-layer-shell** (`pacman -S gtk4 gtk4-layer-shell`).
- A Wayland compositor (with `wlr-layer-shell` for the overlay mode).
- For Bluetooth audio, an audio server with Bluetooth support (PipeWire + `wireplumber`).
- `notify-send` (optional) for connect notifications.
- Bluetooth battery levels need BlueZ's battery reporting; some headsets only expose it with
  `Experimental = true` in `/etc/bluetooth/main.conf`.
