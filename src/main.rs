use anyhow::{Context, Result};
use clap::Parser;
use orbsync::lock::{self, Locks};
use orbsync::{Conn, PeerId, agents, mcp, tunnel, ws};
use serde_json::json;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// Real-time two-way directory sync between your machine and a remote box (an Amp orb).
#[derive(Parser)]
#[command(version)]
enum Cli {
    /// Run on the remote box (the orb): sync DIR with the machine that connects.
    Serve {
        dir: PathBuf,
        /// Address to listen on. Keep it on loopback: the portal or tunnel is the way in.
        #[arg(long, default_value = "127.0.0.1:7878")]
        bind: String,
        /// Also accept WebSocket clients that Amp did not mark as collaborators on the orb's
        /// thread. With a public portal, this lets anyone with the link read and write DIR.
        #[arg(long)]
        allow_any_websocket: bool,
    },
    /// Run on your machine: sync DIR with the remote box, reconnecting forever.
    Connect {
        dir: PathBuf,
        /// Amp portal URL of `orbsync serve` (https://….onamp.dev). Signs in with your `amp` CLI.
        #[arg(long, conflicts_with_all = ["rex", "addr"])]
        portal: Option<String>,
        /// Rex server to tunnel through (a `rex -S` value such as a host label
        /// or ssh:// address).
        #[arg(long)]
        rex: Option<String>,
        /// Port orbsync serve listens on, on the remote box (with --rex).
        #[arg(long, default_value_t = 7878)]
        port: u16,
        /// Local end of the Rex tunnel (defaults to --port).
        #[arg(long)]
        local_port: Option<u16>,
        /// Rex session on the remote box that holds the tunnel.
        #[arg(long, default_value = "orbsync")]
        session: String,
        /// Connect straight to this address (for example through `ssh -L`).
        #[arg(long, conflicts_with = "rex")]
        addr: Option<String>,
    },
    /// Serve the other machine as MCP tools over stdio, through the Rex tunnel that
    /// `serve` or `connect` keeps open on this machine.
    Mcp,
    /// Install the `remote-machine` skill and register `orbsync mcp` with the agents
    /// on this machine (Amp, Claude Code, Codex). Safe to run again.
    Agents,
    /// Lock files or folders in the synced folder for both machines, until `unlock` or the
    /// time limit. While locked, the other machine's edits to them are held back.
    Lock {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Who holds the lock, shown to the other side.
        #[arg(long, default_value = "you")]
        holder: String,
        /// Seconds until the lock expires unless taken again.
        #[arg(long, default_value_t = 600)]
        ttl: u64,
        /// Seconds to wait while someone else holds them.
        #[arg(long, default_value_t = 0)]
        wait: u64,
    },
    /// Release locks this machine holds on PATHS.
    Unlock {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Release only this holder's locks.
        #[arg(long, default_value = "")]
        holder: String,
    },
    /// List the locks on the synced folder.
    Locks,
    /// Wait until the other machine holds no lock on PATHS (on anything, without PATHS).
    Wait {
        paths: Vec<PathBuf>,
        /// Give up after this many seconds.
        #[arg(long, default_value_t = 600)]
        timeout: u64,
    },
}

/// Paths from the command line, made absolute so the running orbsync can place them.
fn abs_paths(paths: &[PathBuf]) -> Result<Vec<String>> {
    let cwd = std::env::current_dir()?;
    Ok(paths
        .iter()
        .map(|p| cwd.join(p).to_string_lossy().into_owned())
        .collect())
}

fn print_locks(v: &serde_json::Value) {
    for l in v["locks"].as_array().into_iter().flatten() {
        println!(
            "{}  {} on {}  {}s left",
            l["path"].as_str().unwrap_or(""),
            l["holder"].as_str().unwrap_or(""),
            l["side"].as_str().unwrap_or(""),
            l["seconds_left"]
        );
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The machine currently syncing with this server.
struct Active {
    peer: PeerId,
    id: u64,
    stream: TcpStream,
}

struct Server {
    locks: Arc<Locks>,
    active: Mutex<Option<Active>>,
    /// Held for a whole session, so a replacement starts only after the old one fully stopped.
    session: Mutex<()>,
    next_id: AtomicU64,
}

impl Server {
    fn handle(
        &self,
        dir: &Path,
        stream: TcpStream,
        allow_any_websocket: bool,
        hub: &tunnel::Hub,
    ) -> Result<()> {
        let stream = match ws::classify(&stream)? {
            ws::Kind::Raw => stream,
            ws::Kind::Junk => return Ok(()),
            ws::Kind::Http => match ws::accept(stream, !allow_any_websocket)? {
                Some((path, s)) => match hub.handle(&path, s)? {
                    Some(s) => s,
                    None => return Ok(()), // a Rex tunnel, already served
                },
                None => return Ok(()), // a plain page load
            },
        };
        let conn = Conn::handshake(dir, stream)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut active = lock(&self.active);
            if let Some(cur) = active.as_ref() {
                if cur.peer != conn.peer {
                    eprintln!("orbsync: refused a second machine while another is syncing");
                    conn.refuse("another machine (or directory) is already syncing with this one");
                    return Ok(());
                }
                // The same machine reconnecting, say after sleep: the new connection wins.
                let _ = cur.stream.shutdown(Shutdown::Both);
            }
            let stream = conn.stream().try_clone()?;
            *active = Some(Active {
                peer: conn.peer,
                id,
                stream,
            });
        }
        let _session = lock(&self.session);
        let mine = |a: &Option<Active>| a.as_ref().is_some_and(|a| a.id == id);
        if !mine(&lock(&self.active)) {
            return Ok(()); // replaced by a newer connection while waiting
        }
        eprintln!("orbsync: peer connected");
        let res = conn.run(true, self.locks.clone());
        let mut active = lock(&self.active);
        if mine(&active) {
            *active = None;
        }
        eprintln!("orbsync: peer disconnected");
        res
    }
}

fn main() -> Result<()> {
    match Cli::parse() {
        Cli::Mcp => mcp::serve(),
        Cli::Agents => agents::install(),
        Cli::Lock {
            paths,
            holder,
            ttl,
            wait,
        } => {
            let v =
                lock::lock_waiting(&abs_paths(&paths)?, &holder, ttl, Duration::from_secs(wait))?;
            print_locks(&v);
            Ok(())
        }
        Cli::Unlock { paths, holder } => {
            lock::call(json!({"op": "unlock", "paths": abs_paths(&paths)?, "holder": holder}))?;
            Ok(())
        }
        Cli::Locks => {
            print_locks(&lock::call(json!({"op": "list"}))?);
            Ok(())
        }
        Cli::Wait { paths, timeout } => {
            let v = lock::wait_free(&abs_paths(&paths)?, Duration::from_secs(timeout))?;
            if v["blocking"].as_array().is_some_and(|b| !b.is_empty()) {
                anyhow::bail!("still locked by the other machine: {}", v["blocking"]);
            }
            Ok(())
        }
        Cli::Serve {
            dir,
            bind,
            allow_any_websocket,
        } => {
            let listener = TcpListener::bind(&bind).with_context(|| format!("listen on {bind}"))?;
            eprintln!("orbsync: serving {} on {bind}", dir.display());
            let hub = tunnel::Hub::new(Arc::new(tunnel::local_rex));
            if let Err(e) =
                tunnel::write_dir(&dir).and_then(|()| hub.listen(&tunnel::peer_socket()))
            {
                eprintln!("orbsync: Rex tunnel off: {e:#}");
            }
            let locks = Locks::new(true);
            if let Err(e) = lock::serve_control(locks.clone(), &dir) {
                eprintln!("orbsync: file locks off: {e:#}");
            }
            let server = Arc::new(Server {
                locks,
                active: Mutex::default(),
                session: Mutex::default(),
                next_id: AtomicU64::default(),
            });
            for stream in listener.incoming() {
                let stream = match stream {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("orbsync: accept: {e}");
                        continue;
                    }
                };
                let (server, dir, hub) = (server.clone(), dir.clone(), hub.clone());
                thread::spawn(move || {
                    if let Err(e) = server.handle(&dir, stream, allow_any_websocket, &hub) {
                        eprintln!("orbsync: {e:#}");
                    }
                });
            }
            Ok(())
        }
        Cli::Connect {
            dir,
            portal,
            rex,
            port,
            local_port,
            session,
            addr,
        } => {
            let local_port = local_port.unwrap_or(port);
            let mut tunnel = Tunnel {
                rex,
                port,
                local_port,
                session,
                child: None,
            };
            let addr = addr.unwrap_or_else(|| format!("127.0.0.1:{local_port}"));
            let dialer = Arc::new(match &portal {
                Some(url) => ws::Dialer::portal(url),
                None => ws::Dialer::addr(&addr),
            });
            let d = dialer.clone();
            let res = tunnel::write_dir(&dir).and_then(|()| {
                tunnel::client(
                    Arc::new(move |path: &str| d.dial(path)),
                    Arc::new(tunnel::local_rex),
                    &tunnel::peer_socket(),
                )
            });
            if let Err(e) = res {
                eprintln!("orbsync: Rex tunnel off: {e:#}");
            }
            let locks = Locks::new(false);
            if let Err(e) = lock::serve_control(locks.clone(), &dir) {
                eprintln!("orbsync: file locks off: {e:#}");
            }
            let mut backoff = Duration::from_millis(100);
            loop {
                tunnel.ensure()?;
                let stream = match &portal {
                    Some(_) => dialer.dial("/"),
                    None => TcpStream::connect(&addr).map_err(Into::into),
                };
                match stream {
                    Ok(stream) => {
                        let started = Instant::now();
                        match Conn::handshake(&dir, stream)
                            .and_then(|c| c.run(false, locks.clone()))
                        {
                            Ok(()) => eprintln!("orbsync: disconnected, reconnecting"),
                            Err(e) => eprintln!("orbsync: {e:#}"),
                        }
                        // A session that ends at once (say, refused) must not retry in a tight loop.
                        if started.elapsed() > Duration::from_secs(5) {
                            backoff = Duration::from_millis(100);
                        } else {
                            backoff = (backoff * 2).min(Duration::from_secs(10));
                        }
                    }
                    Err(e) => {
                        if portal.is_some() {
                            eprintln!("orbsync: {e:#}");
                        }
                        backoff = (backoff * 2).min(Duration::from_secs(10));
                    }
                }
                thread::sleep(backoff);
            }
        }
    }
}

/// Keeps a `rex forward new -L` process alive. Rex reconnects the tunnel by itself;
/// this only restarts the process if it exits.
struct Tunnel {
    rex: Option<String>,
    port: u16,
    local_port: u16,
    session: String,
    child: Option<Child>,
}

impl Tunnel {
    fn ensure(&mut self) -> Result<()> {
        let Some(server) = &self.rex else {
            return Ok(());
        };
        if let Some(c) = &mut self.child {
            match c.try_wait()? {
                None => return Ok(()),
                Some(s) if s.code() == Some(3) => eprintln!(
                    "orbsync: Rex session {:?} not found on {server}; create it there with `rex new orbsync -- orbsync serve DIR`",
                    self.session
                ),
                Some(s) => eprintln!("orbsync: rex forward exited ({s}), restarting"),
            }
        }
        let spec = format!("127.0.0.1:{}:127.0.0.1:{}", self.local_port, self.port);
        eprintln!(
            "orbsync: tunnel localhost:{} → {server}:{} via rex",
            self.local_port, self.port
        );
        let child = Command::new("rex")
            .args([
                "-S",
                server,
                "forward",
                "new",
                "--session",
                &self.session,
                "-L",
                &spec,
            ])
            .spawn()
            .context("start `rex forward` (is the Rex CLI installed and on PATH?)")?;
        self.child = Some(child);
        Ok(())
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        if let Some(c) = &mut self.child {
            let _ = c.kill();
        }
    }
}
