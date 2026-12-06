#!/bin/sh
# Install the root helper + polkit policy that let airhub share saved iwd
# networks as QR codes. Run from the repo root after `cargo build --release`:
#
#   sudo contrib/install-iwd-helper.sh          # install
#   sudo contrib/install-iwd-helper.sh remove   # uninstall
set -eu

HELPER=/usr/local/libexec/airhub-iwd-secret
POLICY=/usr/share/polkit-1/actions/org.airhub.iwd-secret.policy

if [ "${1:-}" = remove ]; then
    rm -f "$HELPER" "$POLICY"
    echo "removed $HELPER and $POLICY"
    exit 0
fi

here=$(dirname "$0")
install -Dm755 -o root -g root "$here/../target/release/airhub-iwd-secret" "$HELPER"
install -Dm644 -o root -g root "$here/org.airhub.iwd-secret.policy" "$POLICY"
echo "installed $HELPER and $POLICY"
