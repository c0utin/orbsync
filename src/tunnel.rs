//! Each side gets a Unix socket, `peer.sock`, that reaches the other side's Rex server,
//! so `rex -S unix://…/peer.sock` drives the other machine from either one.
//!
//! Every tunneled connection is its own WebSocket next to the sync stream, so a large file
//! never delays a keystroke. The client can dial the server but not the other way round:
//! - client → server: the client dials `/rex`, which the server joins to its Rex socket.
//! - server → client: the client keeps `/control` open. For each connection to the server's
//!   `peer.sock`, the server writes its number there, and the client dials `/reverse/N`
//!   and joins it to its own Rex socket.

use anyhow::{Context, Result, anyhow};
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// The local Rex server's socket, for the tunnel to connect to.
pub type Target = Arc<dyn Fn() -> Result<PathBuf> + Send + Sync>;
/// Opens a WebSocket to a path on `orbsync serve`.
pub type Dial = Arc<dyn Fn(&str) -> Result<TcpStream> + Send + Sync>;

const KEEPALIVE: Duration = Duration::from_secs(20);

/// `~/.orbsync`: the tunnel socket and the synced directory's path, for agents.
pub fn home() -> PathBuf {
    let home = std::env::var_os("HOME").unwrap_or_else(|| ".".into());
    PathBuf::from(home).join(".orbsync")
}

pub fn peer_socket() -> PathBuf {
    home().join("peer.sock")
}

/// Records the synced directory, so commands from the other side start there.
pub fn write_dir(dir: &Path) -> Result<()> {
    let h = home();
    fs::create_dir_all(&h)?;
    fs::set_permissions(&h, fs::Permissions::from_mode(0o700))?;
    let dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_owned());
    fs::write(h.join("dir"), format!("{}\n", dir.display()))?;
    Ok(())
}

/// This machine's Rex server socket. `rex server start` starts one if none is running,
/// and leaves a running one (such as Rex for Mac's) alone.
pub fn local_rex() -> Result<PathBuf> {
    let out = Command::new(rex_bin())
        .args(["server", "start"])
        .env_remove("REX_SERVER")
        .output()
        .context("run `rex server start` (is Rex installed?)")?;
    let text = String::from_utf8_lossy(&out.stdout);
    let addr = text
        .split_whitespace()
        .find_map(|w| w.strip_prefix("unix://"))
        .ok_or_else(|| {
            anyhow!(
                "rex server start: {}{}",
                text.trim(),
                String::from_utf8_lossy(&out.stderr).trim()
            )
        })?;
    Ok(PathBuf::from(percent_decode(addr)))
}

/// Rex prints socket addresses as URLs, so macOS's `Application Support` arrives as
/// `Application%20Support`.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = b
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok());
        match (b[i], hex.and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(v)) => {
                out.push(v);
                i += 3;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The `rex` CLI: `$ORBSYNC_REX`, else `rex` on PATH, else where Rex installs it. Agents
/// often start MCP servers without the user's shell PATH, so the fallbacks matter.
pub fn rex_bin() -> String {
    if let Ok(r) = std::env::var("ORBSYNC_REX") {
        return r;
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let on_path: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).map(|d| d.join("rex")).collect())
        .unwrap_or_default();
    let known = [
        "/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex".into(),
        format!("{home}/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex"),
        format!("{home}/.local/bin/rex"),
        "/usr/local/bin/rex".into(),
        "/usr/bin/rex".into(),
    ];
    on_path
        .into_iter()
        .chain(known.into_iter().map(PathBuf::from))
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "rex".into())
}

/// Copies bytes both ways until both directions end.
fn splice(unix: UnixStream, tcp: TcpStream) -> io::Result<()> {
    let (mut ur, mut tr) = (unix.try_clone()?, tcp.try_clone()?);
    let up = thread::spawn(move || {
        let _ = io::copy(&mut ur, &mut &tcp);
        let _ = tcp.shutdown(Shutdown::Write);
    });
    let _ = io::copy(&mut tr, &mut &unix);
    let _ = unix.shutdown(Shutdown::Write);
    let _ = up.join();
    Ok(())
}

/// Listens on `path`, owner-only, replacing a socket that nothing listens on any more.
pub(crate) fn listen(path: &Path) -> Result<UnixListener> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    if path.exists() && UnixStream::connect(path).is_err() {
        fs::remove_file(path)?;
    }
    let l = UnixListener::bind(path).with_context(|| format!("listen on {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(l)
}

/// The server side: serves the tunnel paths and the server's `peer.sock`.
pub struct Hub {
    target: Target,
    control: Mutex<Option<(u64, TcpStream)>>,
    pending: Mutex<HashMap<u64, (UnixStream, Instant)>>,
    next: AtomicU64,
}

impl Hub {
    pub fn new(target: Target) -> Arc<Hub> {
        Arc::new(Hub {
            target,
            control: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
        })
    }

    /// Accepts connections on `path` and passes each to the connected client's Rex server.
    pub fn listen(self: &Arc<Self>, path: &Path) -> Result<()> {
        let listener = listen(path)?;
        let hub = self.clone();
        thread::spawn(move || {
            for unix in listener.incoming().flatten() {
                if let Err(e) = hub.forward(unix) {
                    eprintln!("orbsync: tunnel: {e:#}");
                }
            }
        });
        Ok(())
    }

    fn forward(&self, unix: UnixStream) -> Result<()> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut control = self.control.lock().unwrap();
        let Some((_, ctl)) = control.as_mut() else {
            anyhow::bail!("the other machine is not connected");
        };
        {
            let mut pending = self.pending.lock().unwrap();
            pending.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(30));
            pending.insert(id, (unix, Instant::now()));
        }
        writeln!(ctl, "{id}")?;
        Ok(())
    }

    /// Serves a tunnel path. Returns the stream back when `path` is not one.
    pub fn handle(&self, path: &str, tcp: TcpStream) -> Result<Option<TcpStream>> {
        if path == "/rex" {
            let unix = UnixStream::connect((self.target)()?).context("connect to Rex")?;
            splice(unix, tcp)?;
        } else if path == "/control" {
            self.control(tcp)?;
        } else if let Some(n) = path.strip_prefix("/reverse/") {
            let n: u64 = n.parse()?;
            let Some((unix, _)) = self.pending.lock().unwrap().remove(&n) else {
                return Ok(None);
            };
            splice(unix, tcp)?;
        } else {
            return Ok(Some(tcp));
        }
        Ok(None)
    }

    /// Holds the client's control stream, the newest one winning, until it fails.
    fn control(&self, tcp: TcpStream) -> Result<()> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut ctl = tcp.try_clone()?;
        if let Some((_, old)) = self.control.lock().unwrap().replace((id, tcp)) {
            let _ = old.shutdown(Shutdown::Both);
        }
        eprintln!(
            "orbsync: the other machine's Rex is reachable at {}",
            peer_socket().display()
        );
        // An empty line keeps the stream alive. The client never writes, so a read ends
        // only by timing out (send the next keepalive) or because the client is gone.
        ctl.set_read_timeout(Some(KEEPALIVE))?;
        let mut byte = [0u8; 1];
        while ctl.write_all(b"\n").is_ok() {
            match ctl.read(&mut byte) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                _ => break,
            }
            if !self
                .control
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|c| c.0 == id)
            {
                return Ok(());
            }
        }
        let mut control = self.control.lock().unwrap();
        if control.as_ref().is_some_and(|c| c.0 == id) {
            *control = None;
        }
        Ok(())
    }
}

/// The client side: serves the client's `peer.sock` and answers the server's requests
/// for its Rex server, redialing forever.
pub fn client(dial: Dial, target: Target, path: &Path) -> Result<()> {
    let listener = listen(path)?;
    let d = dial.clone();
    thread::spawn(move || {
        for unix in listener.incoming().flatten() {
            let d = d.clone();
            thread::spawn(move || match d("/rex") {
                Ok(tcp) => drop(splice(unix, tcp)),
                Err(e) => eprintln!("orbsync: tunnel to the orb's Rex: {e:#}"),
            });
        }
    });
    thread::spawn(move || {
        let mut backoff = Duration::from_millis(200);
        loop {
            let started = Instant::now();
            if let Err(e) = control(&dial, &target) {
                eprintln!("orbsync: Rex control channel: {e:#}");
            }
            if started.elapsed() > Duration::from_secs(5) {
                backoff = Duration::from_millis(200);
            }
            thread::sleep(backoff);
            backoff = (backoff * 2).min(Duration::from_secs(10));
        }
    });
    Ok(())
}

fn control(dial: &Dial, target: &Target) -> Result<()> {
    let tcp = dial("/control")?;
    // Three missed keepalives mean the connection is dead.
    tcp.set_read_timeout(Some(KEEPALIVE * 3))?;
    for line in BufReader::new(tcp).lines() {
        let line = line?;
        let Ok(n) = line.trim().parse::<u64>() else {
            continue;
        };
        let (dial, target) = (dial.clone(), target.clone());
        thread::spawn(move || {
            let res = (|| -> Result<()> {
                let unix = UnixStream::connect(target()?).context("connect to Rex")?;
                splice(unix, dial(&format!("/reverse/{n}"))?)?;
                Ok(())
            })();
            if let Err(e) = res {
                eprintln!("orbsync: tunnel from the orb: {e:#}");
            }
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn decodes_rex_socket_urls() {
        assert_eq!(
            super::percent_decode("/Users/a/Library/Application%20Support/rex/server.sock"),
            "/Users/a/Library/Application Support/rex/server.sock"
        );
        assert_eq!(super::percent_decode("/run/100%/x%2"), "/run/100%/x%2");
    }
}
