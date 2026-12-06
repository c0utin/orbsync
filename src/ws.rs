//! WebSocket transport, so the sync stream can pass through an HTTPS proxy
//! such as an Amp portal. The engine still sees a plain TCP stream: each
//! WebSocket is bridged to one end of a loopback socket pair.

use anyhow::{Context, Result, bail};
use std::io::{self, Cursor, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::thread;
use std::time::Duration;
use tungstenite::client::IntoClientRequest;
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

/// How long a WebSocket read waits before the bridge checks the local side.
const POLL: Duration = Duration::from_millis(2);

pub enum Kind {
    Http,
    Raw,
    /// Neither, such as a TLS probe from the portal checking for HTTPS.
    Junk,
}

/// Tells an HTTP request from a raw sync stream by its first 8 bytes. A raw
/// stream opens with a little-endian frame length, whose top 4 bytes are zero.
pub fn classify(s: &TcpStream) -> io::Result<Kind> {
    let mut head = [0u8; 8];
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut n = 0;
    for _ in 0..1000 {
        n = s.peek(&mut head)?;
        if n == 0 || n == head.len() || (n >= 4 && head.starts_with(b"GET ")) {
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
    s.set_read_timeout(None)?;
    Ok(if head[..n].starts_with(b"GET ") {
        Kind::Http
    } else if n == head.len() && head[4..] == [0; 4] {
        Kind::Raw
    } else {
        Kind::Junk
    })
}

/// Serves one HTTP connection on the server: a WebSocket upgrade becomes a sync
/// stream, any other request gets a short status page (this also wakes a paused orb).
/// Returns the engine's end of the bridged stream.
pub fn accept(stream: TcpStream, require_amp_auth: bool) -> Result<Option<TcpStream>> {
    // Read the request head ourselves so plain GETs can be answered without tungstenite.
    let mut head = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    let mut s = &stream;
    while !head.ends_with(b"\r\n\r\n") {
        if s.read(&mut byte)? == 0 || head.len() > 64 * 1024 {
            return Ok(None);
        }
        head.push(byte[0]);
    }
    let text = String::from_utf8_lossy(&head).to_ascii_lowercase();
    if !text.contains("upgrade: websocket") {
        let body = "orbsync is running\n";
        write!(
            s,
            "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )?;
        return Ok(None);
    }
    let check = |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
        let auth = req
            .headers()
            .get("x-amp-authenticated")
            .and_then(|v| v.to_str().ok());
        // Amp's external portal proxy sets this header on every request. Requests from
        // inside the orb skip that proxy and carry none; they could reach the port directly anyway.
        if require_amp_auth && auth.is_some_and(|v| !v.contains("collaborator=yes")) {
            eprintln!("orbsync: refused websocket (x-amp-authenticated: {auth:?})");
            let mut e = ErrorResponse::new(Some("only the orb's owner can sync".into()));
            *e.status_mut() = tungstenite::http::StatusCode::FORBIDDEN;
            return Err(e);
        }
        Ok(resp)
    };
    let replay = Replay {
        head: Cursor::new(head),
        stream: stream.try_clone()?,
    };
    let ws = tungstenite::accept_hdr(replay, check)
        .map_err(|e| anyhow::anyhow!("websocket handshake: {e}"))?;
    stream.set_read_timeout(Some(POLL))?;
    Ok(Some(spawn_bridge(ws)?))
}

/// Connects to `orbsync serve` behind an Amp portal, signing in with the local
/// `amp` CLI. Returns the engine's end of the bridged stream.
pub fn connect_portal(portal: &str) -> Result<TcpStream> {
    let portal = portal.trim_end_matches('/');
    let out = Command::new("amp")
        .args(["portal", "login-url", portal])
        .output()
        .context("run `amp portal login-url` (is the Amp CLI installed and signed in?)")?;
    if !out.status.success() {
        bail!(
            "amp portal login-url: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let login = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .find(|w| w.starts_with("https://"))
        .context("amp portal login-url printed no URL")?
        .to_owned();

    // Fetching the single-use login URL sets the portal session cookie.
    // Trust the OS certificate store, like a browser (and like proxies that add their own CA).
    let tls = ureq::tls::TlsConfig::builder()
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(tls)
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .into();
    let resp = agent.get(&login).call().context("sign in to portal")?;
    let cookie = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok()?.split(';').next())
        .collect::<Vec<_>>()
        .join("; ");
    // No cookie means the portal let us in without one (as it does from inside the orb);
    // if it really needs one, the WebSocket handshake below fails with a clear status.
    // A plain page load wakes a paused orb; a WebSocket alone would not.
    let _ = agent.get(portal).header("cookie", &cookie).call();

    let ws_url = format!(
        "wss://{}/",
        portal
            .trim_start_matches("https://")
            .trim_start_matches("http://")
    );
    let mut req = ws_url.into_client_request()?;
    if !cookie.is_empty() {
        req.headers_mut().insert("cookie", cookie.parse()?);
    }
    let (ws, resp) =
        tungstenite::connect(req).map_err(|e| anyhow::anyhow!("connect {portal}: {e}"))?;
    if resp.status() != tungstenite::http::StatusCode::SWITCHING_PROTOCOLS {
        bail!("portal answered {}", resp.status());
    }
    let tcp = match ws.get_ref() {
        MaybeTlsStream::Plain(s) => s,
        MaybeTlsStream::Rustls(s) => s.get_ref(),
        _ => bail!("unsupported TLS stream"),
    };
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(POLL))?;
    spawn_bridge(ws)
}

/// Pumps bytes between `ws` and a fresh loopback pair, and returns the other end.
fn spawn_bridge<S: Read + Write + Send + 'static>(mut ws: WebSocket<S>) -> Result<TcpStream> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let engine_end = TcpStream::connect(listener.local_addr()?)?;
    let (mut local, _) = listener.accept()?;
    local.set_nodelay(true)?;
    local.set_nonblocking(true)?;
    thread::spawn(move || {
        let mut buf = vec![0u8; 1 << 20];
        let res = (|| -> Result<()> {
            loop {
                // Peer → engine. Reads time out after POLL so the local side is serviced too.
                match ws.read() {
                    Ok(Message::Binary(d)) => write_all_blocking(&mut local, &d)?,
                    Ok(Message::Close(_)) => return Ok(()),
                    Ok(_) => {}
                    Err(tungstenite::Error::Io(e))
                        if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                    Err(e) => return Err(e.into()),
                }
                // Engine → peer: drain everything queued without blocking.
                loop {
                    match local.read(&mut buf) {
                        Ok(0) => {
                            let _ = ws.close(None);
                            let _ = ws.flush();
                            return Ok(());
                        }
                        Ok(n) => ws.send(Message::binary(buf[..n].to_vec()))?,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(e) => return Err(e.into()),
                    }
                }
            }
        })();
        if let Err(e) = res {
            eprintln!("orbsync: websocket: {e}");
        }
        let _ = local.shutdown(std::net::Shutdown::Both);
    });
    Ok(engine_end)
}

fn write_all_blocking(s: &mut TcpStream, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        match s.write(data) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_micros(200))
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Replays the already-read request head to the handshake, then reads the socket.
struct Replay {
    head: Cursor<Vec<u8>>,
    stream: TcpStream,
}

impl Read for Replay {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.head.read(buf)? {
            0 => self.stream.read(buf),
            n => Ok(n),
        }
    }
}

impl Write for Replay {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}
