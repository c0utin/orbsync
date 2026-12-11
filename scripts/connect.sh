#!/bin/sh
# Run on your machine: install whatever is missing (Rust, the Amp CLI, orbsync), sign in
# to Amp if needed, then sync DIR with the orb behind PORTAL and link both machines' Rex
# servers, so agents on either side can drive the other. Safe to run again.
#
#   curl -fsSL https://raw.githubusercontent.com/c0utin/orbsync/main/scripts/connect.sh | sh -s -- PORTAL [DIR]
set -eu

PORTAL=${1:?usage: connect.sh PORTAL_URL [DIR]}
DIR=${2:-$HOME/orbsync}
export PATH="$HOME/.cargo/bin:$HOME/.amp/bin:$PATH"

# Piped through sh, stdin is this script, so prompts read from the terminal.
command -v cargo >/dev/null || curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal
command -v amp >/dev/null || curl -fsSL https://ampcode.com/install.sh | bash
# Signing in to the portal fails when the Amp CLI is not logged in.
amp portal login-url "$PORTAL" >/dev/null 2>&1 || amp login </dev/tty
# Installs, or upgrades when main has moved on (a no-op when it has not).
cargo install --locked --git https://github.com/c0utin/orbsync

# Rex runs the terminals that the orb's agents open on this machine. On macOS it is the Rex
# app, whose server also lets you watch them; on Linux, the server alone, without sudo.
APP=Rex.app/Contents/Helpers/"Rex Server.rex"/Contents/MacOS/rex
if ! command -v rex >/dev/null && [ ! -x "/Applications/$APP" ] &&
    [ ! -x "$HOME/Applications/$APP" ] && [ ! -x "$HOME/.local/bin/rex" ]; then
    if [ "$(uname -s)" = Darwin ]; then
        TMP=$(mktemp -d)
        curl -fsSL -o "$TMP/rex.dmg" https://blob.superlogical.com/download/rex-app/stable/latest.dmg
        hdiutil attach -nobrowse -quiet -mountpoint "$TMP/mnt" "$TMP/rex.dmg"
        ditto "$TMP/mnt/Rex.app" /Applications/Rex.app 2>/dev/null ||
            ditto "$TMP/mnt/Rex.app" "$HOME/Applications/Rex.app"
        hdiutil detach -quiet "$TMP/mnt"
        rm -rf "$TMP"
    else
        # Without systemd's user manager (containers, WSL1) the script installs rex and then
        # fails to register its service. orbsync starts the server itself, so that is fine.
        curl -fsSL --compressed https://pkgs.superlogical.com/rex/install.sh | sh -s -- --user ||
            [ -x "$HOME/.local/bin/rex" ]
    fi
fi
# Gives Amp, Claude Code, and Codex on this machine the tools to drive the orb.
orbsync agents

mkdir -p "$DIR"
exec orbsync connect --portal "$PORTAL" "$DIR"
