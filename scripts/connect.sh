#!/bin/sh
# Run on your machine: install whatever is missing (Rust, the Amp CLI, orbsync), sign in
# to Amp if needed, then sync DIR with the orb behind PORTAL. Safe to run again.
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

mkdir -p "$DIR"
exec orbsync connect --portal "$PORTAL" "$DIR"
