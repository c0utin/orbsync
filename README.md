# orbsync

Real-time, two-way directory sync between your machine and an [Amp](https://ampcode.com) orb (or any remote box).

Save a file on either side and it appears on the other in ~20 ms. No commits, no push, no manual copying.

```
your laptop                                                 orb
orbsync connect ══ wss:// private Amp portal (your Amp login) ══► orbsync serve
  watch · hash · send                                         watch · hash · send
```

## Quick start

Paste this repository's link into an Amp thread that runs in an orb:

> set up https://github.com/c0utin/orbsync

The agent starts orbsync in the orb and replies with one command. Run it in a terminal on your machine (macOS, Linux, or WSL on Windows) and leave it running. It installs whatever is missing (Rust, the Amp CLI, orbsync), signs you in to Amp if needed, and syncs a local folder with the orb both ways. No VPN, no open ports.

## For AI agents

You are here because a user pasted this link and wants their orb synced with their machine. Do the whole setup yourself. Ask nothing unless a step below says to.

**1. Pick the directory.** Use the one the user named. Otherwise use the root of the thread's repository (`git rev-parse --show-toplevel`), or the current directory if there is none.

**2. Start the server in the orb.** This needs an Amp orb, which has the `amp orb` commands. Run it with a timeout of at least 5 minutes, because the first run installs Rust and compiles orbsync:

```sh
curl -fsSL https://raw.githubusercontent.com/c0utin/orbsync/main/scripts/orb-up.sh | sh -s -- "$DIR"
```

It runs `orbsync serve` as a supervised service named `orbsync`, which survives orb pause and resume, behind a portal that only the thread's collaborators can open. Running it again is safe: it upgrades and restarts the service, and the portal URL stays the same.

**3. Check it worked.** The output ends with `orbsync is serving <dir>` and a `curl … connect.sh | sh -s -- <portal> <folder>` line. The service commands only find it from its state folder:

```sh
cd ~/.config/orbsync && amp orb service status orbsync   # expect: active (running)
```

**4. Reply to the user** with the printed `curl … connect.sh …` line, unchanged, in a copyable shell block. Tell them:

- Run it in a terminal on their machine (macOS, Linux, or WSL on Windows) and keep it running. It reconnects by itself after sleep or network drops.
- The local folder, `~/orbsync/<name>` unless they change the last argument, starts as a copy of the orb's directory. Point it at an empty or new folder: on the first connect, every file that differs on both sides becomes a conflict copy.
- While it is connected, the orb stays awake and keeps billing.

Do not clone or build this repository, and do not make the portal public: the private portal is what keeps the directory private. Do not commit `.orbsync-conflict-*` files.

### When something fails

| Symptom | Fix |
|---|---|
| `could not start the service or get its portal URL` | Read `cd ~/.config/orbsync && amp orb service logs orbsync`. If port 7878 is taken, rerun with `ORBSYNC_PORT=7879`. |
| `amp: command not found` in step 2 | You are not in an Amp orb. Tell the user, and point them to the `--addr` transport below. |
| The user's `connect` fails with `only collaborators on the orb's thread can sync` | They are signed in to the Amp CLI with a different account. Have them run `amp login` with the account that owns the thread. |
| The user wants to stop syncing | `cd ~/.config/orbsync && amp orb service stop orbsync` in the orb, or Ctrl-C on their machine. |
| The user wants another directory | Rerun step 2 with the new directory, then send them the new command. One directory syncs at a time. |

## Setup by hand

**1. In the orb**, point it at the directory to sync:

```sh
curl -fsSL https://raw.githubusercontent.com/c0utin/orbsync/main/scripts/orb-up.sh | sh -s -- ~/workspace/repo
```

**2. On your machine**, run the command it prints, or do the same steps yourself with the [Amp CLI](https://ampcode.com) signed in:

```sh
cargo install --locked --git https://github.com/c0utin/orbsync
orbsync connect --portal https://<your-portal>.onamp.dev ~/code/myproject
```

## How access works

- The portal is private to the thread: you, and anyone who can contribute to the thread if you make it multiplayer.
- `orbsync connect` signs in with `amp portal login-url`, the same way your browser does, and then opens a WebSocket through the portal.
- `orbsync serve` also refuses any portal connection that Amp does not mark as a collaborator on the thread, so it stays closed to everyone else even if the portal is made public. (`--allow-any-websocket` turns this check off; with a public portal, anyone with the link could then read and write the directory.)
- One machine syncs at a time. The same machine reconnecting replaces its old connection; a different machine or directory is refused until the first one disconnects.
- It reconnects by itself after sleep or network drops, notices a dead connection within 30 seconds, and wakes the orb if it was paused. Amp may close portal connections when it deploys; orbsync just reconnects.
- While connected, the orb stays awake, so it keeps billing.

## Other transports

- **Rex**: `orbsync connect --rex HOST` tunnels through a [Rex](https://www.superlogical.com/rex) server with `rex forward`. This needs a route to that Rex server, such as SSH or Tailscale.
- **Any TCP path**: `orbsync connect --addr HOST:7878` works over anything you already have, such as `ssh -L`.

## Why it's fast

- **Native file watching**: inotify on Linux, FSEvents on macOS. A 15 ms debounce merges bursts of saves.
- **Skips unchanged files cheaply**: while connected, a file is re-read only when its size, mtime or ctime changed, and sent only when its [BLAKE3](https://github.com/BLAKE3-team/BLAKE3) hash changed. Each connect re-hashes the tree once, streaming files through the hasher.
- **LZ4 compression** on the wire, with file data kept out of the serializer. Received files are written atomically (temp file + rename), so readers never see half of a received file.
- **No echo loops**: a file received from the peer is recorded before it is written, so the watcher event it causes is dropped.
- **Parallel initial scan** on all cores, reusing ripgrep's directory walker. `.gitignore` and `.orbsyncignore` rules apply, and `.git/` is never synced.
- **Lightweight design**: plain threads and one TCP stream with length-prefixed frames. The send queue is capped at 64 MiB of file data. The WebSocket bridge runs one task per direction, so heavy traffic both ways never stalls.

Measured through a real Amp portal: one edit lands in ~20 ms, and a 100 MB file transfers in 0.75 s.

## How conflicts resolve

Each side remembers the last version of every file the two sides agreed on (in `~/.local/state/orbsync`, outside the synced directory). That is how orbsync tells "changed here" from "changed on both sides", even across disconnects:

- A file changed or deleted on one side only, while connected or not, gets the same change on the other side.
- A file changed on both sides is a conflict. The orb's version stays, and the other version is kept next to it on both sides as `name.orbsync-conflict-<hash>.ext`. Nothing is overwritten unseen.
- A file deleted on one side and edited on the other is kept: an edit beats a delete.

On the very first connect nothing is agreed yet, so every file that differs between the two sides is a conflict.

## Safety

The other side can only write inside the synced directory. orbsync refuses incoming paths that are absolute, contain `..`, go through a symlink, or point into `.git` (in any letter case).

## Limits

- Symlinks, empty directories and permission-only changes (`chmod`) are not synced.
- Files over 2 GiB are skipped, with a log line.
- Only the root `.gitignore` and `.orbsyncignore` are read; `.gitignore` files in subdirectories are not.
- A changed file is resent whole (compressed). Block-level deltas are on the roadmap.
- Editors sync what they write to disk. Turn on auto-save for keystroke-level sync.

## Development

```sh
cargo test      # end-to-end: two peers over loopback
cargo clippy --all-targets
```

## License

MIT
