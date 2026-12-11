//! File locks shared by both sides of a sync, so two agents never write one file at once.
//!
//! The server (the orb) holds the only lock table and decides every request, so two
//! requests for the same path can never both win; it sends the client the table whenever
//! it changes. A lock covers a path and everything under it, and expires unless renewed.
//!
//! The engine enforces them: while the other side holds a path, edits to it here are held
//! back instead of sent, and if the holder changes it the holder's version wins, keeping the
//! held-back edit as a conflict copy. Agents reach the locks through `~/.orbsync/locks.sock`
//! (the `orbsync lock` commands and the MCP `sync_*` tools).

use crate::proto::{Lease, Msg};
use crate::tunnel;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

type Link = Box<dyn Fn(Msg) -> Result<()> + Send + Sync>;
type Notify = Box<dyn Fn() + Send + Sync>;

struct Entry {
    server_side: bool,
    holder: String,
    until: Instant,
}

pub struct Locks {
    is_server: bool,
    /// Authoritative on the server, a copy on the client.
    table: Mutex<BTreeMap<String, Entry>>,
    /// Sends to the peer while a session runs.
    link: Mutex<Option<Link>>,
    /// Client requests waiting for the server's answer.
    pending: Mutex<HashMap<u64, mpsc::Sender<Option<String>>>>,
    next: AtomicU64,
    /// Tells the running session that locks changed.
    notify: Mutex<Option<Notify>>,
}

/// Whether locks on `a` and `b` cover a common path. `""` is the whole folder.
fn overlaps(a: &str, b: &str) -> bool {
    a == b
        || a.is_empty()
        || b.is_empty()
        || b.starts_with(&format!("{a}/"))
        || a.starts_with(&format!("{b}/"))
}

fn side(server_side: bool, me: bool) -> &'static str {
    if server_side == me {
        "this machine"
    } else {
        "the other machine"
    }
}

impl Locks {
    pub fn new(is_server: bool) -> Arc<Locks> {
        Arc::new(Locks {
            is_server,
            table: Mutex::new(BTreeMap::new()),
            link: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            notify: Mutex::new(None),
        })
    }

    /// The side holding a live lock that covers `rel`: `Some(true)` for the server's.
    fn held_by(&self, rel: &str) -> Option<bool> {
        let now = Instant::now();
        self.table
            .lock()
            .unwrap()
            .iter()
            .find(|(p, e)| e.until > now && overlaps(p, rel))
            .map(|(_, e)| e.server_side)
    }

    /// This side holds a lock covering `rel`.
    pub fn mine(&self, rel: &str) -> bool {
        self.held_by(rel) == Some(self.is_server)
    }

    /// The other side holds a lock covering `rel`.
    pub fn theirs(&self, rel: &str) -> bool {
        self.held_by(rel) == Some(!self.is_server)
    }

    /// Every live lock, as this side sees it.
    pub fn list(&self) -> Vec<Lease> {
        let now = Instant::now();
        self.table
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, e)| e.until > now)
            .map(|(p, e)| Lease {
                path: p.clone(),
                server_side: e.server_side,
                holder: e.holder.clone(),
                ttl_ms: (e.until - now).as_millis() as u64,
            })
            .collect()
    }

    /// Takes or releases locks for this side. On the client this asks the server.
    pub fn request(
        &self,
        paths: Vec<String>,
        holder: &str,
        ttl: Duration,
        release: bool,
    ) -> Result<()> {
        if self.is_server {
            return self
                .decide(&paths, holder, ttl, release, true)
                .map_err(|e| anyhow!(e));
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let msg = Msg::LockReq {
            id,
            paths,
            holder: holder.to_owned(),
            ttl_ms: ttl.as_millis() as u64,
            release,
        };
        let sent = match &*self.link.lock().unwrap() {
            Some(send) => send(msg),
            None => Err(anyhow!("not connected to the other machine")),
        };
        let res = sent.and_then(|()| match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(None) => Ok(()),
            Ok(Some(e)) => Err(anyhow!(e)),
            Err(_) => Err(anyhow!("the other machine did not answer the lock request")),
        });
        self.pending.lock().unwrap().remove(&id);
        res
    }

    /// The server's decision on a request from `server_side`'s side. All paths or none.
    fn decide(
        &self,
        paths: &[String],
        holder: &str,
        ttl: Duration,
        release: bool,
        server_side: bool,
    ) -> Result<(), String> {
        {
            let now = Instant::now();
            let mut table = self.table.lock().unwrap();
            table.retain(|_, e| e.until > now);
            if release {
                table.retain(|p, e| {
                    !(e.server_side == server_side
                        && (holder.is_empty() || e.holder == holder)
                        && paths.iter().any(|q| overlaps(p, q)))
                });
            } else {
                for q in paths {
                    if let Some((p, e)) = table.iter().find(|(p, e)| {
                        overlaps(p, q) && !(e.server_side == server_side && e.holder == holder)
                    }) {
                        let left = (e.until - now).as_secs();
                        return Err(format!(
                            "{} is locked by {} on {} for up to {left}s more",
                            if p.is_empty() {
                                "the whole folder"
                            } else {
                                p.as_str()
                            },
                            e.holder,
                            side(e.server_side, server_side)
                        ));
                    }
                }
                for q in paths {
                    table.insert(
                        q.clone(),
                        Entry {
                            server_side,
                            holder: holder.to_owned(),
                            until: now + ttl,
                        },
                    );
                }
            }
        }
        self.changed();
        Ok(())
    }

    /// Server: answers a client's request.
    pub fn handle_req(
        &self,
        id: u64,
        paths: Vec<String>,
        holder: String,
        ttl_ms: u64,
        release: bool,
    ) {
        let paths: Vec<String> = paths.into_iter().filter_map(|p| clean(&p)).collect();
        let error = self
            .decide(
                &paths,
                &holder,
                Duration::from_millis(ttl_ms),
                release,
                false,
            )
            .err();
        self.send(Msg::LockResp { id, error });
    }

    /// Client: the server answered a request.
    pub fn resolve(&self, id: u64, error: Option<String>) {
        if let Some(tx) = self.pending.lock().unwrap().remove(&id) {
            let _ = tx.send(error);
        }
    }

    /// Client: the server's current table.
    pub fn set_table(&self, leases: Vec<Lease>) {
        let now = Instant::now();
        *self.table.lock().unwrap() = leases
            .into_iter()
            .filter_map(|l| {
                Some((
                    clean(&l.path)?,
                    Entry {
                        server_side: l.server_side,
                        holder: l.holder,
                        until: now + Duration::from_millis(l.ttl_ms),
                    },
                ))
            })
            .collect();
        self.changed();
    }

    /// A session started: `send` reaches the peer, `notify` the engine.
    pub fn attach(&self, send: Link, notify: Notify) {
        *self.link.lock().unwrap() = Some(send);
        *self.notify.lock().unwrap() = Some(notify);
        if self.is_server {
            self.changed();
        }
    }

    /// The session ended. The server drops the client's locks, since it can no longer
    /// enforce them; the client forgets the server's until it hears them again.
    pub fn detach(&self) {
        *self.link.lock().unwrap() = None;
        *self.notify.lock().unwrap() = None;
        let server = self.is_server;
        self.table
            .lock()
            .unwrap()
            .retain(|_, e| server && e.server_side);
        for (_, tx) in self.pending.lock().unwrap().drain() {
            let _ = tx.send(Some("the connection to the other machine dropped".into()));
        }
    }

    fn send(&self, msg: Msg) {
        if let Some(send) = &*self.link.lock().unwrap() {
            let _ = send(msg);
        }
    }

    fn changed(&self) {
        if self.is_server {
            self.send(Msg::LockTable {
                leases: self.list(),
            });
        }
        if let Some(n) = &*self.notify.lock().unwrap() {
            n();
        }
    }
}

/// A `/`-separated path relative to the synced folder, `""` for all of it.
fn clean(p: &str) -> Option<String> {
    let p = p.trim_matches('/');
    let parts: Vec<&str> = p
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    if parts.contains(&"..") {
        return None;
    }
    Some(parts.join("/"))
}

pub fn control_socket() -> PathBuf {
    tunnel::home().join("locks.sock")
}

/// Serves lock requests from agents on this machine on `~/.orbsync/locks.sock`.
pub fn serve_control(locks: Arc<Locks>, root: &Path) -> Result<()> {
    let path = control_socket();
    let listener = tunnel::listen(&path)?;
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_owned());
    thread::spawn(move || {
        for s in listener.incoming().flatten() {
            let (locks, root) = (locks.clone(), root.clone());
            thread::spawn(move || {
                let _ = answer(&locks, &root, s);
            });
        }
    });
    Ok(())
}

fn answer(locks: &Locks, root: &Path, s: UnixStream) -> Result<()> {
    let mut line = String::new();
    BufReader::new(&s).read_line(&mut line)?;
    let req: Value = serde_json::from_str(&line)?;
    let res = (|| -> Result<Value> {
        let paths = req["paths"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|p| relative(root, p))
                    .collect()
            })
            .unwrap_or_else(|| Ok(Vec::new()))?;
        let holder = req["holder"].as_str().unwrap_or("");
        let ttl = Duration::from_secs(req["ttl"].as_u64().unwrap_or(600).max(1));
        match req["op"].as_str() {
            Some("lock") => locks.request(paths.clone(), holder, ttl, false)?,
            Some("unlock") => locks.request(paths.clone(), holder, ttl, true)?,
            Some("list") => {}
            _ => bail!("unknown op"),
        }
        let me = locks.is_server;
        let leases = locks.list();
        // The other machine's locks on the requested paths (on anything, if none).
        let blocking: Vec<&str> = leases
            .iter()
            .filter(|l| {
                l.server_side != me
                    && (paths.is_empty() || paths.iter().any(|p| overlaps(&l.path, p)))
            })
            .map(|l| {
                if l.path.is_empty() {
                    "."
                } else {
                    l.path.as_str()
                }
            })
            .collect();
        let list: Vec<Value> = leases
            .iter()
            .map(|l| {
                json!({
                    "path": if l.path.is_empty() { "." } else { &l.path },
                    "side": side(l.server_side, me),
                    "holder": l.holder,
                    "seconds_left": l.ttl_ms / 1000,
                })
            })
            .collect();
        Ok(json!({"ok": true, "locks": list, "blocking": blocking}))
    })();
    let out = res.unwrap_or_else(|e| json!({"ok": false, "error": format!("{e:#}")}));
    writeln!(&s, "{out}")?;
    Ok(())
}

/// `p` relative to the synced folder: absolute paths must be inside it.
fn relative(root: &Path, p: &str) -> Result<String> {
    let path = Path::new(p);
    if !path.is_absolute() {
        return clean(p).ok_or_else(|| anyhow!("{p}: must not contain .."));
    }
    // A path to lock may not exist yet: resolve its parent instead.
    let abs = fs::canonicalize(path).or_else(|_| {
        let parent = path.parent().context("no parent")?;
        Ok::<_, anyhow::Error>(fs::canonicalize(parent)?.join(path.file_name().context("no name")?))
    })?;
    let rel = abs
        .strip_prefix(root)
        .map_err(|_| anyhow!("{p} is outside the synced folder {}", root.display()))?;
    clean(&rel.to_string_lossy()).context("bad path")
}

/// Sends one request to this machine's running `orbsync serve` or `connect`.
pub fn call(req: Value) -> Result<Value> {
    let path = control_socket();
    let s = UnixStream::connect(&path).map_err(|e| {
        anyhow!(
            "orbsync is not running on this machine ({}: {e})",
            path.display()
        )
    })?;
    s.set_read_timeout(Some(Duration::from_secs(30)))?;
    writeln!(&s, "{req}")?;
    let mut line = String::new();
    BufReader::new(&s).read_line(&mut line)?;
    let v: Value = serde_json::from_str(&line)?;
    if v["ok"] != true {
        bail!("{}", v["error"].as_str().unwrap_or("lock request failed"));
    }
    Ok(v)
}

/// Locks `paths`, retrying while another holder has them, for up to `wait`.
pub fn lock_waiting(paths: &[String], holder: &str, ttl: u64, wait: Duration) -> Result<Value> {
    let end = Instant::now() + wait;
    loop {
        match call(json!({"op": "lock", "paths": paths, "holder": holder, "ttl": ttl})) {
            Err(e) if e.to_string().contains("is locked by") && Instant::now() < end => {
                thread::sleep(Duration::from_millis(300));
            }
            r => return r,
        }
    }
}

/// Waits until the other machine holds no lock covering `paths` (any path, if empty).
/// Returns the paths it still holds when `wait` ran out.
pub fn wait_free(paths: &[String], wait: Duration) -> Result<Value> {
    let end = Instant::now() + wait;
    loop {
        let v = call(json!({"op": "list", "paths": paths}))?;
        if v["blocking"].as_array().is_none_or(|b| b.is_empty()) || Instant::now() >= end {
            return Ok(v);
        }
        thread::sleep(Duration::from_millis(300));
    }
}
