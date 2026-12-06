use anyhow::{Context, Result};
use clap::Parser;
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::thread;
use std::time::Duration;

/// Real-time two-way directory sync between your machine and a remote box, tunneled over Rex.
#[derive(Parser)]
#[command(version)]
enum Cli {
    /// Run on the remote box (the orb): sync DIR with whoever connects.
    Serve {
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// Address to listen on. Keep it on loopback: Rex is the way in.
        #[arg(long, default_value = "127.0.0.1:7878")]
        bind: String,
    },
    /// Run on your machine: sync DIR with the remote box, reconnecting forever.
    Connect {
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// Rex server to tunnel through (a `rex -S` value such as a host label,
        /// tailnet name or ssh:// address). Without it, connect to --addr directly.
        #[arg(long)]
        rex: Option<String>,
        /// Port orbsync serve listens on, on the remote box.
        #[arg(long, default_value_t = 7878)]
        port: u16,
        /// Local end of the Rex tunnel (defaults to --port).
        #[arg(long)]
        local_port: Option<u16>,
        /// Rex session on the remote box that runs `orbsync serve` and holds the tunnel.
        #[arg(long, default_value = "orbsync")]
        session: String,
        /// Connect straight to this address instead of using Rex.
        #[arg(long, conflicts_with = "rex")]
        addr: Option<String>,
    },
}

fn main() -> Result<()> {
    match Cli::parse() {
        Cli::Serve { dir, bind } => {
            let listener = TcpListener::bind(&bind).with_context(|| format!("listen on {bind}"))?;
            eprintln!("orbsync: serving {} on {bind}", dir.display());
            for stream in listener.incoming() {
                let stream = stream?;
                eprintln!("orbsync: peer {} connected", stream.peer_addr()?);
                if let Err(e) = orbsync::run_session(&dir, stream, true) {
                    eprintln!("orbsync: session ended: {e:#}");
                }
                eprintln!("orbsync: peer disconnected");
            }
            Ok(())
        }
        Cli::Connect {
            dir,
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
                match TcpStream::connect(&addr) {
                    Ok(stream) => {
                        backoff = Duration::from_millis(100);
                        match orbsync::run_session(&dir, stream, false) {
                            Ok(()) => eprintln!("orbsync: disconnected, reconnecting"),
                            Err(e) => eprintln!("orbsync: {e:#}, reconnecting"),
                        }
                    }
                    Err(_) => backoff = (backoff * 2).min(Duration::from_secs(2)),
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
                    "orbsync: Rex session {:?} not found on {server}; start the server with scripts/orb-up.sh",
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
