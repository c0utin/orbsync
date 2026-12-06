# orbsync

Real-time, two-way directory sync between your machine and a remote box (like an [Amp](https://ampcode.com) orb), tunneled over [Rex](https://www.superlogical.com/rex).

Save a file on either side and it appears on the other in ~20 ms. No commits, no push, no manual copying.

```
your laptop                                             remote box (orb)
orbsync connect ──► rex forward ══ Rex over Tailscale ══► orbsync serve
  watch · hash · send                                      watch · hash · send
```

## Why it's fast

- **Native file watching**: inotify on Linux, FSEvents on macOS. A 15 ms debounce merges bursts of saves.
- **Skips unchanged files cheaply**: a file is re-read only when its size or mtime changed, and sent only when its [BLAKE3](https://github.com/BLAKE3-team/BLAKE3) hash changed.
- **LZ4 compression** on the wire. Writes are atomic (temp file + rename), so readers never see half a file.
- **No echo loops**: a file received from the peer is recorded before it is written, so the watcher event it causes is dropped.
- **Parallel initial scan** on all cores, reusing ripgrep's directory walker. `.gitignore` and `.orbsyncignore` rules apply, and `.git/` is never synced.
- **Lightweight design**: plain threads, no async runtime, one TCP stream with length-prefixed frames.

Measured through a real Rex tunnel: one edit lands in ~21 ms, and a 100 MB file transfers in 0.56 s.

## Setup

**1. On the remote box**, point it at the directory to sync:

```sh
curl -fsSL https://raw.githubusercontent.com/c0utin/orbsync/main/scripts/orb-up.sh \
  | TS_AUTHKEY=tskey-auth-... sh -s -- ~/workspace/repo
```

This script:
- installs Rex and orbsync if they're missing
- starts a Rex server that joins your tailnet as the device `orb` (set `ORB_NAME` to change it)
- runs `orbsync serve` inside a Rex session called `orbsync`

Get the one-time auth key at https://login.tailscale.com/admin/settings/keys. Your tailnet needs MagicDNS and HTTPS certificates turned on.

**2. On your machine** (with [Rex](https://www.superlogical.com/rex/docs) and Tailscale):

```sh
cargo install --locked --git https://github.com/c0utin/orbsync
rex hosts add orb https://orb.<your-tailnet>.ts.net
orbsync connect --rex orb ~/code/myproject
```

That's it. `orbsync connect` opens the Rex tunnel, syncs both directories, and then follows changes live. It reconnects by itself after sleep or network drops. To watch the server's log, run `rex attach orbsync`.

### Without Rex

`orbsync serve --bind 127.0.0.1:7878 DIR` and `orbsync connect --addr HOST:7878 DIR` work over any TCP path you already have, such as `ssh -L`. The server has no authentication of its own, so keep it on loopback and let the tunnel handle access.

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
