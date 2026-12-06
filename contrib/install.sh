#!/bin/sh
# Build the utilities and install them into ~/.local/bin, where the Hyprland
# and waybar configs run them from. Run from anywhere:
#
#   contrib/install.sh            # build (release) and install
#   contrib/install.sh --restart  # …and restart the soundmanager bar watcher
#
# The root helper airhub-iwd-secret is installed separately, with sudo:
# see contrib/install-iwd-helper.sh.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
dest=${DEST:-$HOME/.local/bin}

cargo build --release --manifest-path "$root/Cargo.toml" --bin airhub --bin soundmanager --bin screencast --bin calendar
mkdir -p "$dest"
for bin in airhub soundmanager screencast calendar; do
    # install writes a new file and renames it over the old one, so running
    # copies (the bar watcher, an open window) carry on undisturbed.
    install -m755 "$root/target/release/$bin" "$dest/$bin"
    echo "installed $dest/$bin"
done

if [ "${1:-}" = --restart ]; then
    # The watcher renames itself soundmanagerbar (see soundmanager --help).
    pkill -x soundmanagerbar || true
    if command -v hyprctl >/dev/null && [ -n "${HYPRLAND_INSTANCE_SIGNATURE:-}" ]; then
        # A child of Hyprland, like exec-once would start it. The Lua config
        # takes a Lua expression; hyprland.conf, `exec`.
        hyprctl dispatch "hl.dsp.exec_cmd(\"$dest/soundmanager --bar-icon\")" 2>/dev/null | grep -qx ok ||
            hyprctl dispatch exec "$dest/soundmanager --bar-icon" >/dev/null
    else
        setsid -f "$dest/soundmanager" --bar-icon >/dev/null 2>&1
    fi
    echo "restarted the soundmanager bar watcher"
fi
