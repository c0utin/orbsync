#!/bin/sh
# Start orbsync inside your orb (or any Linux box). Run once; safe to run again.
#
#   curl -fsSL https://raw.githubusercontent.com/c0utin/orbsync/main/scripts/orb-up.sh | TS_AUTHKEY=tskey-... sh -s -- ~/workspace/repo
#
# Env: TS_AUTHKEY  Tailscale auth key, needed only the first time Rex joins your tailnet.
#      ORB_NAME    tailnet device name for this box (default: orb).
set -eu

DIR=$(cd "${1:-.}" && pwd)
NAME=${ORB_NAME:-orb}
STATE="$HOME/.config/orbsync"
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:/usr/local/bin:$PATH"
mkdir -p "$STATE"

command -v rex >/dev/null || curl -fsSL https://pkgs.superlogical.com/rex/install.sh | sh -s -- --tarball
command -v cargo >/dev/null || curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal
command -v orbsync >/dev/null || cargo install --locked --git https://github.com/c0utin/orbsync

# 1. Rex server, joined to your tailnet as its own device. Only you can reach it.
if ! rex --autostart=false server status >/dev/null 2>&1; then
    REX="rex server run --tailscale --tailscale-hostname $NAME"
    if [ -n "${TS_AUTHKEY:-}" ]; then
        (umask 077 && printf %s "$TS_AUTHKEY" >"$STATE/ts-authkey")
    fi
    [ -f "$STATE/ts-authkey" ] && REX="$REX --tailscale-auth-key-file $STATE/ts-authkey"
    if command -v amp >/dev/null && [ -n "${AMP_THREAD_ID:-}" ]; then
        # Supervised: survives orb pause/resume and Amp CLI restarts.
        (cd "$STATE" && amp orb service start rex --command "$REX" >/dev/null)
    else
        rex server start --tailscale --tailscale-hostname "$NAME" \
            $([ -f "$STATE/ts-authkey" ] && echo --tailscale-auth-key-file "$STATE/ts-authkey")
    fi
    i=0
    until rex --autostart=false server status >/dev/null 2>&1; do
        i=$((i + 1)); [ $i -gt 50 ] && { echo "Rex server did not start" >&2; exit 1; }
        sleep 0.2
    done
fi

# 2. orbsync serve, running in a Rex session so `rex attach orbsync` shows its log.
rex --autostart=false session kill orbsync >/dev/null 2>&1 || true
rex --autostart=false session new orbsync --cwd "$DIR" --keep-open --shell none -- "$(command -v orbsync)" serve "$DIR" >/dev/null

echo "orbsync is serving $DIR"
rex --autostart=false server status 2>/dev/null | grep -iE "tailscale|https://|login" || true
cat <<EOF

On your machine:
  rex hosts add $NAME https://$NAME.<your-tailnet>.ts.net
  orbsync connect --rex $NAME /path/to/local/copy
EOF
