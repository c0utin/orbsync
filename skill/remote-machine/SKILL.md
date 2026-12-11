---
name: remote-machine
description: "Uses the other machine linked by orbsync: the user's own computer (macOS or Linux) when you run in an Amp orb, or the orb when you run on the user's computer. Use it to run commands or other agent harnesses there (Claude Code, Codex, Gemini CLI, Amp, Antigravity), to use that machine's logins, browser, network, GUI apps, or hardware, or when the user says \"on my machine\", \"on my laptop\", \"on my Mac\", \"locally\", \"in the orb\", or \"the other side\"."
---

# The other machine

orbsync links two machines: an Amp orb and the user's computer. They share one synced
folder, where a file saved on either side appears on the other within about 20 ms. Each
side runs a Rex server, and orbsync tunnels each one to the other side, so either side can
run terminals on the other. The tools below are the `orbsync-remote` MCP server.

From an orb, "the other machine" is the user's computer: it has their accounts and
sign-ins, their browser, paid tools, GUI apps such as Antigravity, and their network. From
the user's computer, it is the orb: a Linux sandbox with the thread's repository.

## Tools

| Tool | Use it to |
|---|---|
| `remote_status` | Check the link first: OS, user, synced folder, installed harnesses |
| `remote_run` | Run a command in the synced folder; returns output and exit code, or a terminal ID if still running |
| `remote_agent` | Start `claude`, `codex`, `gemini`, or `amp` there, headless with a prompt or interactive without one |
| `remote_read` | Read a terminal's screen; `wait_exit` waits for it to finish |
| `remote_send` | Type text or press keys (`enter`, `ctrl+c`) in a terminal |
| `remote_open` | Open a URL or file in that machine's browser or app |
| `remote_list` / `remote_stop` | See and close the terminals you opened |

## How to work

- Call `remote_status` once before anything else. If it says the other machine is not
  reachable, tell the user to start `orbsync connect` on their computer (the command the
  orbsync setup printed) and stop; do not try to fix the tunnel yourself.
- Hand work over through the synced folder. Write the task, inputs, or a plan into a file
  there, start the other harness pointing at it, and read its results from files it writes.
  Do not paste large content through `remote_send`.
- For another harness, prefer headless: `remote_agent` with a `prompt`, then `remote_read`
  with `wait_exit` and a generous `wait_seconds`, polling again while it says still running.
  Tell it in the prompt which files to read and write.
- For an interactive harness or a GUI tool such as Antigravity, start it, then alternate
  `remote_read` and `remote_send`. Read the screen before typing.
- For anything else on that machine, use `remote_run`; long builds return a terminal ID to
  read later instead of blocking.
- Every terminal you start lives in the `orbsync` Rex session there, so the user can watch it
  live in the Rex app. Close what you opened with `remote_stop` when you finish.
- Treat the user's computer with care: it is their real machine and accounts. Ask before
  deleting files outside the synced folder, installing software, or spending money.
