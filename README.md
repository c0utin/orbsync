# orbsync

Real-time, two-way directory sync between your machine and an [Amp](https://ampcode.com) orb (or any remote box).

Save a file on either side and it appears on the other in ~20 ms. No commits, no push, no manual copying.

```
your laptop                                                 orb
orbsync connect ══ wss:// private Amp portal (your Amp login) ══► orbsync serve
  watch · hash · send                                         watch · hash · send
```

## Why it's fast

- **Native file watching**: inotify on Linux, FSEvents on macOS. A 15 ms debounce merges bursts of saves.
- **Skips unchanged files cheaply**: a file is re-read only when its size or mtime changed, and sent only when its [BLAKE3](https://github.com/BLAKE3-team/BLAKE3) hash changed.
- **LZ4 compression** on the wire. Writes are atomic (temp file + rename), so readers never see half a file.
- **No echo loops**: a file received from the peer is recorded before it is written, so the watcher event it causes is dropped.
- **Parallel initial scan** on all cores, reusing ripgrep's directory walker. `.gitignore` and `.orbsyncignore` rules apply, and `.git/` is never synced.
- **Lightweight design**: plain threads, no async runtime, one TCP stream with length-prefixed frames.

Measured through a real Amp portal: one edit lands in ~20 ms, and a 100 MB file transfers in 0.75 s.

## Setup

**1. In the orb**, point it at the directory to sync:

```sh
curl -fsSL https://raw.githubusercontent.com/c0utin/orbsync/main/scripts/orb-up.sh | sh -s -- ~/workspace/repo
```

This installs orbsync, runs `orbsync serve` as a supervised service (it survives orb pause and resume), and prints the portal URL.

**2. On your machine**, with the [Amp CLI](https://ampcode.com) signed in:

```sh
cargo install --locked --git https://github.com/c0utin/orbsync
orbsync connect --portal https://<your-portal>.onamp.dev ~/code/myproject
```

That's it. Nothing else to install, no VPN, no open ports.

### How access works

- The portal is private: only you, signed in to Amp, can reach it.
- `orbsync connect` signs in with `amp portal login-url`, the same way your browser does, and then opens a WebSocket through the portal.
- `orbsync serve` also refuses any portal connection that Amp does not mark as the orb's owner, so it stays closed even if the portal is made public.
- It reconnects by itself after sleep or network drops, and wakes the orb if it was paused.
- While connected, the orb stays awake, so it keeps billing.

### Other transports

- **Rex**: `orbsync connect --rex HOST` tunnels through a [Rex](https://www.superlogical.com/rex) server with `rex forward`. This needs a route to that Rex server, such as SSH or Tailscale.
- **Any TCP path**: `orbsync connect --addr HOST:7878` works over anything you already have, such as `ssh -L`.

## How conflicts resolve

- **On connect:** a file that exists on only one side is copied to the other. If both sides have a different version, the one with the newer mtime wins.
- **While connected:** the last write wins.

## Limits (v1)

- Symlinks and empty directories are not synced.
- Deletes made while disconnected are not propagated; the file comes back from the other side.
- A changed file is resent whole (compressed). Block-level deltas are on the roadmap.
- Editors sync what they write to disk. Turn on auto-save for keystroke-level sync.

## Development

```sh
cargo test      # end-to-end: two peers over loopback
cargo clippy --all-targets
```

## License

MIT
