//! `orbsync mcp`: a stdio MCP server that gives an agent the other machine as tools.
//! It drives the other side's Rex server through `~/.orbsync/peer.sock`, so the same
//! binary works in the orb (reaching your machine) and on your machine (reaching the orb).

use crate::lock;
use crate::tunnel::{peer_socket, rex_bin};
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

/// Who this agent is, for its locks: the MCP client's name and this machine's.
static HOLDER: OnceLock<String> = OnceLock::new();

fn holder() -> &'static str {
    HOLDER.get().map(String::as_str).unwrap_or("agent")
}

/// Rex session on the other side that holds everything these tools start.
const SESSION: &str = "orbsync";
/// Output returned to the agent is cut to its last this many bytes.
const MAX_OUTPUT: usize = 30_000;

pub fn serve() -> Result<()> {
    let stdin = io::stdin();
    let mut out = io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = req.get("id").cloned() else {
            continue; // a notification
        };
        let method = req["method"].as_str().unwrap_or("");
        let resp = match method {
            "initialize" => {
                let client = req["params"]["clientInfo"]["name"]
                    .as_str()
                    .unwrap_or("agent");
                let host = Command::new("uname")
                    .arg("-n")
                    .output()
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                    .unwrap_or_default();
                let _ = HOLDER.set(format!("{client} on {host}"));
                json!({"jsonrpc": "2.0", "id": id, "result": {
                    "protocolVersion": req["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "orbsync-remote", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": INSTRUCTIONS,
                }})
            }
            "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
            "tools/list" => json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools()}}),
            "tools/call" => {
                let name = req["params"]["name"].as_str().unwrap_or("");
                let args = &req["params"]["arguments"];
                let (text, is_error) = match call(name, args) {
                    Ok(t) => (t, false),
                    Err(e) => (format!("{e:#}"), true),
                };
                json!({"jsonrpc": "2.0", "id": id, "result": {
                    "content": [{"type": "text", "text": text}],
                    "isError": is_error,
                }})
            }
            _ => json!({"jsonrpc": "2.0", "id": id,
                "error": {"code": -32601, "message": format!("unknown method {method}")}}),
        };
        writeln!(out, "{resp}")?;
        out.flush()?;
    }
    Ok(())
}

const INSTRUCTIONS: &str = "Tools for the other machine linked by orbsync: the user's computer when you run in an Amp orb, the orb when you run on the user's computer. Both machines share one synced folder; a file saved there appears on the other side within about 20 ms. Commands start in that folder. Before editing files another agent on the other machine may also edit, lock them with sync_lock and unlock them when done; if the other machine holds them, sync_lock waits on standby until they are free.";

fn tools() -> Value {
    json!([
        {
            "name": "remote_status",
            "description": "Check that the other machine is reachable and report its OS, user, synced folder, and which agent harnesses (claude, codex, gemini, amp, antigravity) and browsers it has. Call this first.",
            "inputSchema": {"type": "object", "properties": {}},
        },
        {
            "name": "remote_run",
            "description": "Run a shell command on the other machine, in the synced folder, in its own terminal. Waits up to wait_seconds and returns the exit code and output. If it is still running then, returns its terminal ID for remote_read, remote_send, and remote_stop. Use it for things only that machine has: its logins, tools, network, GPU, or GUI.",
            "inputSchema": {"type": "object", "required": ["command"], "properties": {
                "command": {"type": "string", "description": "Shell command, run with sh -c from the synced folder."},
                "wait_seconds": {"type": "number", "description": "How long to wait for it to finish. Default 60, at most 600. 0 returns at once."},
                "label": {"type": "string", "description": "Name for the terminal, shown in Rex."},
            }},
        },
        {
            "name": "remote_agent",
            "description": "Start an agent harness on the other machine in the synced folder, in its own terminal, and return the terminal ID. With a prompt it runs headless (claude -p, codex exec, gemini -p, amp -x) and exits when done; follow it with remote_read wait_exit. Without a prompt it opens the interactive harness, which you drive with remote_send and remote_read. Any other harness: use remote_run with its command.",
            "inputSchema": {"type": "object", "required": ["harness"], "properties": {
                "harness": {"type": "string", "enum": ["claude", "codex", "gemini", "amp"]},
                "prompt": {"type": "string", "description": "Task for the harness. Omit to open it interactively."},
                "label": {"type": "string"},
                "lock": {"type": "array", "items": {"type": "string"}, "description": "Files or folders in the synced folder the harness will write. It locks them on its machine before starting and unlocks them when it exits, so this side waits instead of colliding."},
            }},
        },
        {
            "name": "remote_read",
            "description": "Read a terminal's screen and scrollback on the other machine. With wait_exit, first waits up to wait_seconds for its program to exit and reports the exit code.",
            "inputSchema": {"type": "object", "required": ["terminal"], "properties": {
                "terminal": {"type": "string", "description": "Terminal ID or label from remote_run or remote_agent."},
                "wait_exit": {"type": "boolean"},
                "wait_seconds": {"type": "number", "description": "Default 60, at most 600."},
            }},
        },
        {
            "name": "remote_send",
            "description": "Type into a terminal on the other machine, such as answering a harness's question. text is typed exactly; keys are pressed after it, such as [\"enter\"] or [\"ctrl+c\"].",
            "inputSchema": {"type": "object", "required": ["terminal"], "properties": {
                "terminal": {"type": "string"},
                "text": {"type": "string"},
                "keys": {"type": "array", "items": {"type": "string"}},
            }},
        },
        {
            "name": "remote_open",
            "description": "Open a URL or file in the other machine's default browser or app, for example a sign-in page or a site that only that machine can reach.",
            "inputSchema": {"type": "object", "required": ["target"], "properties": {
                "target": {"type": "string"},
            }},
        },
        {
            "name": "sync_lock",
            "description": "Lock files or folders in the synced folder for both machines before writing them. While you hold the lock, the other machine's edits to them are held back, and if both of you change a file, your version stays and theirs becomes a conflict copy. Held-back edits are sent when you unlock, as ordinary later edits, so finish writing before you unlock. If the other machine holds them, waits on standby up to wait_seconds for its agent to finish. Renew by locking again; release with sync_unlock as soon as you are done.",
            "inputSchema": {"type": "object", "required": ["paths"], "properties": {
                "paths": {"type": "array", "items": {"type": "string"}, "description": "Paths relative to the synced folder, or absolute inside it. A folder covers everything under it; \".\" is the whole folder."},
                "ttl_seconds": {"type": "number", "description": "Expires after this long unless renewed. Default 600."},
                "wait_seconds": {"type": "number", "description": "Standby time while another holder has them. Default 120, at most 600."},
            }},
        },
        {
            "name": "sync_unlock",
            "description": "Release locks you took with sync_lock, letting the other machine's held-back edits through.",
            "inputSchema": {"type": "object", "required": ["paths"], "properties": {
                "paths": {"type": "array", "items": {"type": "string"}},
            }},
        },
        {
            "name": "sync_wait",
            "description": "Stand by until the other machine's agent releases its locks on paths (any of its locks, if paths is empty), for example before reading files it is writing. Returns what is still locked if wait_seconds runs out.",
            "inputSchema": {"type": "object", "properties": {
                "paths": {"type": "array", "items": {"type": "string"}},
                "wait_seconds": {"type": "number", "description": "Default 300, at most 3600."},
            }},
        },
        {
            "name": "sync_locks",
            "description": "List the locks on the synced folder: path, holder, which machine, and time left.",
            "inputSchema": {"type": "object", "properties": {}},
        },
        {
            "name": "remote_list",
            "description": "List the terminals these tools opened on the other machine.",
            "inputSchema": {"type": "object", "properties": {}},
        },
        {
            "name": "remote_stop",
            "description": "Close terminals on the other machine that these tools opened, ending their programs. Pass all to close every one.",
            "inputSchema": {"type": "object", "properties": {
                "terminals": {"type": "array", "items": {"type": "string"}},
                "all": {"type": "boolean"},
            }},
        },
    ])
}

fn call(name: &str, a: &Value) -> Result<String> {
    let s = |k: &str| a[k].as_str().filter(|v| !v.is_empty());
    let secs = |k: &str, d: f64| a[k].as_f64().unwrap_or(d).clamp(0.0, 600.0) as u64;
    match name {
        "remote_status" => {
            let probe = r#"echo "os: $(uname -s) $(uname -m)"; echo "user: $(id -un)"; echo "synced folder: $(pwd)"; for h in claude codex gemini amp antigravity agy open xdg-open; do p=$(command -v $h 2>/dev/null) && echo "has $h: $p"; done; [ -d /Applications/Antigravity.app ] && echo "has Antigravity.app"; true"#;
            let (code, out, _) = run_wait(probe, Some("status"), 30)?;
            Ok(format!("{}exit {}", out, code.unwrap_or(-1)))
        }
        "remote_run" => {
            let cmd = s("command").ok_or_else(|| anyhow!("command is required"))?;
            let (code, out, id) = run_wait(cmd, s("label"), secs("wait_seconds", 60.0))?;
            Ok(match code {
                Some(c) => format!("{out}exit {c}"),
                None => format!("{out}still running in terminal {id}"),
            })
        }
        "remote_agent" => {
            let h = s("harness").ok_or_else(|| anyhow!("harness is required"))?;
            let cmd = match (h, s("prompt")) {
                ("claude", Some(p)) => format!("claude -p {}", q(p)),
                ("codex", Some(p)) => format!("codex exec {}", q(p)),
                ("gemini", Some(p)) => format!("gemini -p {}", q(p)),
                ("amp", Some(p)) => format!("amp -x {}", q(p)),
                ("claude" | "codex" | "gemini" | "amp", None) => h.to_owned(),
                _ => bail!("unknown harness {h}"),
            };
            let locked = strings(&a["lock"]);
            let cmd = if locked.is_empty() {
                cmd
            } else {
                // Locks on the harness's machine, so this side is the one that waits.
                let paths: Vec<String> = locked.iter().map(|p| q(p)).collect();
                let paths = paths.join(" ");
                format!(
                    "o=$(command -v orbsync || echo \"$HOME/.cargo/bin/orbsync\"); \"$o\" lock --wait 300 --holder {holder} -- {paths} || exit 75; {cmd}; s=$?; \"$o\" unlock --holder {holder} -- {paths}; exit $s",
                    holder = format!("\"{h} on $(uname -n)\""),
                )
            };
            let id = start(&cmd, Some(s("label").unwrap_or(h)), true)?;
            Ok(format!(
                "started {h} in terminal {id}; read it with remote_read{}",
                if s("prompt").is_some() {
                    " wait_exit"
                } else {
                    ", type with remote_send"
                }
            ))
        }
        "remote_read" => {
            let t = s("terminal").ok_or_else(|| anyhow!("terminal is required"))?;
            let mut head = String::new();
            if a["wait_exit"].as_bool().unwrap_or(false) {
                head = match wait(t, secs("wait_seconds", 60.0))? {
                    Some(c) => format!("exited {c}\n"),
                    None => "still running\n".into(),
                };
            }
            Ok(format!("{head}{}", capture(t)?))
        }
        "remote_send" => {
            let t = s("terminal").ok_or_else(|| anyhow!("terminal is required"))?;
            if let Some(text) = s("text") {
                rex(&["send", "-b", t, text])?;
            }
            let keys: Vec<&str> = a["keys"]
                .as_array()
                .map(|k| k.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if !keys.is_empty() {
                let mut args = vec!["send-key", "-b", t];
                args.extend(keys);
                rex(&args)?;
            }
            Ok("sent".into())
        }
        "remote_open" => {
            let t = s("target").ok_or_else(|| anyhow!("target is required"))?;
            let cmd = format!(
                "if [ \"$(uname -s)\" = Darwin ]; then open {0}; else xdg-open {0}; fi",
                q(t)
            );
            let (code, out, _) = run_wait(&cmd, Some("open"), 20)?;
            Ok(format!("{out}exit {}", code.unwrap_or(-1)))
        }
        "sync_lock" => {
            let paths = strings(&a["paths"]);
            if paths.is_empty() {
                bail!("paths is required");
            }
            let ttl = a["ttl_seconds"].as_f64().unwrap_or(600.0).max(1.0) as u64;
            let v = lock::lock_waiting(
                &paths,
                holder(),
                ttl,
                Duration::from_secs(secs("wait_seconds", 120.0)),
            )?;
            Ok(format!(
                "locked for {ttl}s as {}\n{}",
                holder(),
                locks_text(&v)
            ))
        }
        "sync_unlock" => {
            let v = lock::call(
                json!({"op": "unlock", "paths": strings(&a["paths"]), "holder": holder()}),
            )?;
            Ok(format!("unlocked\n{}", locks_text(&v)))
        }
        "sync_wait" => {
            let wait = a["wait_seconds"]
                .as_f64()
                .unwrap_or(300.0)
                .clamp(0.0, 3600.0) as u64;
            let v = lock::wait_free(&strings(&a["paths"]), Duration::from_secs(wait))?;
            Ok(if v["blocking"].as_array().is_none_or(|b| b.is_empty()) {
                "free: the other machine holds no lock on them".to_owned()
            } else {
                format!("still locked after {wait}s\n{}", locks_text(&v))
            })
        }
        "sync_locks" => Ok(locks_text(&lock::call(json!({"op": "list"}))?)),
        "remote_list" => rex(&["block", "ls", "-s", SESSION]),
        "remote_stop" => {
            if a["all"].as_bool().unwrap_or(false) {
                rex(&["kill", SESSION])?;
                return Ok("closed every terminal".into());
            }
            let ts: Vec<&str> = a["terminals"]
                .as_array()
                .map(|k| k.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if ts.is_empty() {
                bail!("pass terminals or all");
            }
            let mut args = vec!["block", "close"];
            args.extend(ts);
            rex(&args)?;
            Ok("closed".into())
        }
        _ => bail!("unknown tool {name}"),
    }
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn locks_text(v: &Value) -> String {
    let lines: Vec<String> = v["locks"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|l| {
            format!(
                "{}: locked by {} on {}, {}s left",
                l["path"].as_str().unwrap_or(""),
                l["holder"].as_str().unwrap_or(""),
                l["side"].as_str().unwrap_or(""),
                l["seconds_left"]
            )
        })
        .collect();
    if lines.is_empty() {
        "no locks".into()
    } else {
        lines.join("\n")
    }
}

/// Single-quotes for sh.
fn q(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Runs `rex` against the other machine and returns its stdout.
fn rex(args: &[&str]) -> Result<String> {
    let (ok, out, err) = rex_raw(args)?;
    if !ok {
        bail!("{}", explain(&err));
    }
    Ok(out)
}

fn rex_raw(args: &[&str]) -> Result<(bool, String, String)> {
    let sock = peer_socket();
    let out = Command::new(rex_bin())
        .arg("-S")
        .arg(format!("unix://{}", sock.display()))
        .arg("--autostart=false")
        .args(args)
        .output()
        .map_err(|e| anyhow!("run rex: {e} (is Rex installed and on PATH?)"))?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).trim().to_owned(),
    ))
}

fn explain(err: &str) -> String {
    let down = [
        "connection refused",
        "EOF",
        "timed out",
        "no Rex server",
        "reset by peer",
    ];
    if !peer_socket().exists() || down.iter().any(|d| err.contains(d)) {
        format!(
            "the other machine is not reachable: is `orbsync connect` running there and in the orb? ({err})"
        )
    } else {
        err.to_owned()
    }
}

/// Starts `cmd` in a new terminal in the synced folder and returns its block ID.
fn start(cmd: &str, label: Option<&str>, interactive: bool) -> Result<String> {
    ensure_session()?;
    // Start in the synced folder, which the other side recorded in ~/.orbsync/dir.
    let script = format!("d=$(cat \"$HOME/.orbsync/dir\" 2>/dev/null) && cd \"$d\"; {cmd}");
    let mut args = vec![
        "run",
        "-s",
        SESSION,
        "--focus=false",
        "--keep-open",
        "--json",
    ];
    if interactive {
        args.push("--interactive");
    }
    if let Some(l) = label {
        args.extend(["--label", l]);
    }
    args.extend(["--", "sh", "-c", &script]);
    let out = rex(&args)?;
    let v: Value = serde_json::from_str(&out)?;
    v["block_ids"][0]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("rex run returned no terminal: {out}"))
}

fn ensure_session() -> Result<()> {
    let v: Value = serde_json::from_str(&rex(&["ls", "--json"])?)?;
    let exists = v["sessions"]
        .as_array()
        .is_some_and(|s| s.iter().any(|s| s["label"] == SESSION));
    if !exists {
        rex(&["new", SESSION, "--json"])?;
    }
    Ok(())
}

/// Waits up to `secs` for the terminal's program to exit; `None` if it is still running.
fn wait(block: &str, secs: u64) -> Result<Option<i64>> {
    if secs == 0 {
        return Ok(None);
    }
    let dur = format!("{secs}s");
    let (_, out, err) = rex_raw(&["wait", block, "--for", &dur, "--json"])?;
    if let Ok(v) = serde_json::from_str::<Value>(out.trim()) {
        return Ok(v["exit_code"].as_i64().or(Some(-1)));
    }
    if err.contains("timed out") {
        return Ok(None);
    }
    bail!("{}", explain(&err))
}

fn capture(block: &str) -> Result<String> {
    let mut out = rex(&["capture", "-b", block, "--trim", "--unwrap"])?;
    if out.len() > MAX_OUTPUT {
        let mut cut = out.len() - MAX_OUTPUT;
        while !out.is_char_boundary(cut) {
            cut += 1;
        }
        out = format!("[… earlier output cut …]\n{}", &out[cut..]);
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

/// Starts `cmd`, waits up to `secs`, and returns (exit code, output, terminal ID).
fn run_wait(cmd: &str, label: Option<&str>, secs: u64) -> Result<(Option<i64>, String, String)> {
    let id = start(cmd, label, false)?;
    let code = wait(&id, secs)?;
    let out = capture(&id)?;
    if code.is_some() {
        let _ = rex(&["block", "close", &id]);
    }
    Ok((code, out, id))
}
