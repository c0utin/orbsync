#!/bin/sh
# Start orbsync inside your Amp orb and print the command to run on your machine.
# Run once; safe to run again.
#
#   curl -fsSL https://raw.githubusercontent.com/c0utin/orbsync/main/scripts/orb-up.sh | sh -s -- ~/workspace/repo
set -eu

DIR=$(cd "${1:-.}" && pwd)
PORT=${ORBSYNC_PORT:-7878}
STATE="$HOME/.config/orbsync"
export PATH="$HOME/.cargo/bin:$PATH"
mkdir -p "$STATE"

command -v cargo >/dev/null || curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal
command -v orbsync >/dev/null || cargo install --locked --git https://github.com/c0utin/orbsync
BIN=$(command -v orbsync)

# A supervised service survives orb pause/resume. Its portal is private: only you
# (signed in to Amp) can reach it. Run from $STATE so the portal manifest stays
# out of the synced directory.
cd "$STATE"
URL=$(amp orb service start orbsync --port "$PORT" --portal --title orbsync \
    --description "orbsync: sync endpoint for $DIR" \
    --command "'$BIN' serve '$DIR' --bind 127.0.0.1:$PORT" | grep -o 'https://[^ ]*' | tail -1)

cat <<EOF
orbsync is serving $DIR

On your machine (with the Amp CLI signed in):
  orbsync connect --portal $URL /path/to/local/copy
EOF
