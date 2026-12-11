#!/bin/sh
# Start orbsync inside your Amp orb and print the command to run on your machine.
# Run once; run again to upgrade or restart.
#
#   curl -fsSL https://raw.githubusercontent.com/c0utin/orbsync/main/scripts/orb-up.sh | sh -s -- ~/workspace/repo
set -eu

DIR=$(cd "${1:-.}" && pwd)
PORT=${ORBSYNC_PORT:-7878}
STATE="$HOME/.config/orbsync"
export PATH="$HOME/.cargo/bin:$PATH"
mkdir -p "$STATE"

command -v cargo >/dev/null || curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal
# Installs, or upgrades when main has moved on (a no-op when it has not).
[ -n "${ORBSYNC_BIN:-}" ] || cargo install --locked --git https://github.com/c0utin/orbsync
BIN=${ORBSYNC_BIN:-$(command -v orbsync)}

# Rex runs the terminals that your machine opens in the orb, and the orb's agents use it to
# reach your machine. orbsync serve starts its server; this installs the CLI and agent tools.
command -v rex >/dev/null ||
    curl -fsSL --compressed https://pkgs.superlogical.com/rex/install.sh | sh -s -- --tarball
"$BIN" agents

# Single-quote for the service's shell, escaping any single quotes inside.
q() { printf "'%s'" "$(printf %s "$1" | sed "s/'/'\\\\''/g")"; }

# A supervised service survives orb pause/resume. Its portal is private to the thread.
# Run from $STATE so the portal manifest stays out of the synced directory.
cd "$STATE"
amp orb service stop orbsync >/dev/null 2>&1 || true
OUT=$(amp orb service start orbsync --port "$PORT" --portal --title orbsync \
    --description "orbsync: sync endpoint for $DIR" \
    --command "$(q "$BIN") serve $(q "$DIR") --bind 127.0.0.1:$PORT")
URL=$(printf '%s\n' "$OUT" | grep -o 'https://[^ ]*' | tail -1)
if [ -z "$URL" ]; then
    printf '%s\n' "$OUT" >&2
    echo "orbsync: could not start the service or get its portal URL" >&2
    exit 1
fi

cat <<EOF
orbsync is serving $DIR

On your machine (macOS or Linux), run this; it installs what is missing (Rust, Amp, Rex,
orbsync), signs in to Amp, syncs into ~/orbsync/$(basename "$DIR"), and links the two machines
so agents on either side can run commands and harnesses on the other:
  curl -fsSL https://raw.githubusercontent.com/c0utin/orbsync/main/scripts/connect.sh | sh -s -- $URL ~/orbsync/$(basename "$DIR")
EOF
