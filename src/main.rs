use anyhow::{Context, Result};
use clap::Parser;
use orbsync::ws;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// Real-time two-way directory sync between your machine and a remote box (an Amp orb).
#[derive(Parser)]
#[command(version)]
enum Cli {
    /// Run on the remote box (the orb): sync DIR with whoever connects.
    Serve {
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// Address to listen on. Keep it on loopback: the portal or tunnel is the way in.
        #[arg(long, default_value = "127.0.0.1:7878")]
        bind: String,
        /// Accept WebSocket clients that the Amp portal did not mark as the orb's owner.
        #[arg(long)]
        allow_any_websocket: bool,
    },
    /// Run on your machine: sync DIR with the remote box, reconnecting forever.
    Connect {
        #[arg(default_value = ".")]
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
}

fn main() -> Result<()> {
    match Cli::parse() {
        Cli::Serve {
            dir,
            bind,
            allow_any_websocket,
        } => {
            let listener = TcpListener::bind(&bind).with_context(|| format!("listen on {bind}"))?;
            eprintln!("orbsync: serving {} on {bind}", dir.display());
            // One sync session at a time: a new one (say, after the laptop slept) replaces the old.
            let current: Arc<Mutex<Option<TcpStream>>> = Arc::default();
            for stream in listener.incoming() {
                let (stream, dir, current) = (stream?, dir.clone(), current.clone());
                thread::spawn(move || {
                    let res = (|| -> Result<()> {
                        let stream = match ws::classify(&stream)? {
                            ws::Kind::Raw => stream,
                            ws::Kind::Junk => return Ok(()),
                            ws::Kind::Http => match ws::accept(stream, !allow_any_websocket)? {
                                Some(s) => s,
                                None => return Ok(()), // a plain page load
                            },
                        };
                        if let Some(old) = current.lock().unwrap().replace(stream.try_clone()?) {
                            let _ = old.shutdown(Shutdown::Both);
                        }
                        eprintln!("orbsync: peer connected");
                        orbsync::run_session(&dir, stream, true)
                    })();
                    if let Err(e) = res {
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
            let mut backoff = Duration::from_millis(100);
            loop {
                tunnel.ensure()?;
                let stream = match &portal {
                    Some(url) => ws::connect_portal(url),
                    None => TcpStream::connect(&addr).map_err(Into::into),
                };
                match stream {
                    Ok(stream) => {
                        backoff = Duration::from_millis(100);
                        match orbsync::run_session(&dir, stream, false) {
                            Ok(()) => eprintln!("orbsync: disconnected, reconnecting"),
                            Err(e) => eprintln!("orbsync: {e:#}, reconnecting"),
                        }
                    }
                    Err(e) => {
                        if portal.is_some() {
                            eprintln!("orbsync: {e:#}");
                        }
                        backoff = (backoff * 2).min(Duration::from_secs(if portal.is_some() {
                            10
                        } else {
                            2
                        }));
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
