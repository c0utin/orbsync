//! WebSocket transport, so the sync stream can pass through an HTTPS proxy such as an
//! Amp portal. The engine still sees a plain TCP stream: each WebSocket is bridged to one
//! end of a loopback socket pair, with one task per direction so neither can block the other.

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;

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

/// Amp's portal proxy sets `X-Amp-Authenticated` on every request it forwards. Requests
/// from inside the orb bypass the proxy and carry none; they could reach the port directly
/// anyway. Every value present must carry the exact `collaborator=yes` token.
fn collaborator(values: &[&str]) -> bool {
    values
        .iter()
        .all(|v| v.split(',').any(|t| t.trim() == "collaborator=yes"))
}

/// Serves one HTTP connection on the server: a WebSocket upgrade becomes a byte
/// stream, any other request gets a short status page (this also wakes a paused orb).
/// Returns the request path and the local end of the bridged stream.
pub fn accept(
    stream: TcpStream,
    require_collaborator: bool,
) -> Result<Option<(String, TcpStream)>> {
    let Some((len, head)) = peek_head(&stream)? else {
        return Ok(None);
    };
    let path = head.split(' ').nth(1).unwrap_or("/").to_owned();
    if !head.contains("upgrade: websocket") {
        let mut s = &stream;
        s.read_exact(&mut vec![0u8; len])?;
        let body = "orbsync is running\n";
        write!(
            s,
            "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )?;
        return Ok(None);
    }
    let check = move |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
        let values: Vec<&str> = req
            .headers()
            .get_all("x-amp-authenticated")
            .iter()
            .map(|v| v.to_str().unwrap_or(""))
            .collect();
        if require_collaborator && !collaborator(&values) {
            eprintln!("orbsync: refused a websocket from a non-collaborator ({values:?})");
            let mut e = ErrorResponse::new(Some(
                "only collaborators on the orb's thread can sync".into(),
            ));
            *e.status_mut() = StatusCode::FORBIDDEN;
            return Err(e);
        }
        Ok(resp)
    };
    let (engine, bridge) = socket_pair()?;
    thread::spawn(move || {
        let res = runtime().and_then(|rt| {
            rt.block_on(async move {
                stream.set_nonblocking(true)?;
                let tcp = tokio::net::TcpStream::from_std(stream)?;
                tcp.set_nodelay(true)?;
                let ws = tokio_tungstenite::accept_hdr_async(tcp, check)
                    .await
                    .map_err(|e| anyhow!("websocket handshake: {e}"))?;
                pump(ws, bridge).await
            })
        });
        if let Err(e) = res {
            eprintln!("orbsync: websocket: {e:#}");
        }
    });
    Ok(Some((path, engine)))
}

/// Connects to `orbsync serve` at a `ws://` or `wss://` URL. Returns the engine's end.
pub fn connect(url: &str, cookie: Option<&str>) -> Result<TcpStream> {
    let mut req = url.into_client_request()?;
    if let Some(c) = cookie.filter(|c| !c.is_empty()) {
        req.headers_mut().insert("cookie", c.parse()?);
    }
    let rt = runtime()?;
    let (ws, _) = rt
        .block_on(tokio_tungstenite::connect_async_with_config(
            req, None, true,
        ))
        .map_err(|e| anyhow!("connect {url}: {e}"))?;
    let (engine, bridge) = socket_pair()?;
    thread::spawn(move || {
        if let Err(e) = rt.block_on(pump(ws, bridge)) {
            eprintln!("orbsync: websocket: {e:#}");
        }
    });
    Ok(engine)
}

/// Dials WebSocket paths on `orbsync serve`: straight to an address (`ws://`), or behind an
/// Amp portal, signing in with the local `amp` CLI and reusing the cookie until it fails.
pub struct Dialer {
    portal: Option<String>,
    base: String,
    cookie: Mutex<Option<String>>,
}

impl Dialer {
    pub fn portal(url: &str) -> Dialer {
        let url = url.trim_end_matches('/').to_owned();
        let host = url
            .trim_start_matches("https://")
            .trim_start_matches("http://");
        Dialer {
            base: format!("wss://{host}"),
            portal: Some(url),
            cookie: Mutex::new(None),
        }
    }

    /// A server reached directly, such as `127.0.0.1:7878` at the end of a tunnel.
    pub fn addr(addr: &str) -> Dialer {
        Dialer {
            base: format!("ws://{addr}"),
            portal: None,
            cookie: Mutex::new(None),
        }
    }

    pub fn dial(&self, path: &str) -> Result<TcpStream> {
        let Some(portal) = &self.portal else {
            return connect(&format!("{}{path}", self.base), None);
        };
        let url = format!("{}{path}", self.base);
        let cached = self.cookie.lock().unwrap().clone();
        if let Some(c) = &cached
            && let Ok(s) = connect(&url, Some(c))
        {
            return Ok(s);
        }
        // Sign in once for everything dialing at the same moment, such as the sync and the
        // Rex control channel at startup: whoever waited reuses the fresh cookie.
        let mut slot = self.cookie.lock().unwrap();
        let c = match slot.clone() {
            Some(c) if Some(&c) != cached.as_ref() => c,
            _ => {
                let c = portal_cookie(portal)?;
                *slot = Some(c.clone());
                c
            }
        };
        drop(slot);
        connect(&url, Some(&c))
    }
}

/// Signs in to an Amp portal with the local `amp` CLI and returns its session cookie.
fn portal_cookie(portal: &str) -> Result<String> {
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
    // Fetching the single-use login URL sets the portal session cookie.
    let resp = agent.get(&login).call().context("sign in to portal")?;
    let cookie = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok()?.split(';').next())
        .collect::<Vec<_>>()
        .join("; ");
    // No cookie means the portal let us in without one (as it does from inside the orb);
    // if it really needs one, the WebSocket handshake fails with a clear status.
    // A plain page load wakes a paused orb; a WebSocket alone would not.
    let _ = agent.get(portal).header("cookie", &cookie).call();
    Ok(cookie)
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?)
}

/// Reads ahead, without consuming, until the HTTP request head is complete.
/// Returns its length in bytes and its text in lowercase.
fn peek_head(s: &TcpStream) -> io::Result<Option<(usize, String)>> {
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut buf = vec![0u8; 16 << 10];
    let end = Instant::now() + Duration::from_secs(10);
    let res = loop {
        let n = s.peek(&mut buf)?;
        if let Some(i) = buf[..n].windows(4).position(|w| w == b"\r\n\r\n") {
            let text = String::from_utf8_lossy(&buf[..i]).to_ascii_lowercase();
            break Some((i + 4, text));
        }
        if n == 0 || n == buf.len() || Instant::now() > end {
            break None;
        }
        thread::sleep(Duration::from_millis(1));
    };
    s.set_read_timeout(None)?;
    Ok(res)
}

/// A connected loopback pair: (engine end, bridge end).
fn socket_pair() -> io::Result<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let engine = TcpStream::connect(listener.local_addr()?)?;
    loop {
        // Only accept our own connection, not another local process that raced to the port.
        let (bridge, from) = listener.accept()?;
        if from == engine.local_addr()? {
            engine.set_nodelay(true)?;
            bridge.set_nodelay(true)?;
            return Ok((engine, bridge));
        }
    }
}

/// Moves bytes both ways between `ws` and the local socket until either side ends.
async fn pump<S>(ws: WebSocketStream<S>, local: TcpStream) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    local.set_nonblocking(true)?;
    let (mut lr, mut lw) = tokio::net::TcpStream::from_std(local)?.into_split();
    let (mut tx, mut rx) = ws.split();
    let up = async move {
        let mut buf = vec![0u8; 256 << 10];
        loop {
            let n = lr.read(&mut buf).await?;
            if n == 0 {
                let _ = tx.send(Message::Close(None)).await;
                return anyhow::Ok(());
            }
            tx.send(Message::binary(buf[..n].to_vec())).await?;
        }
    };
    let down = async move {
        while let Some(m) = rx.next().await {
            match m? {
                Message::Binary(d) => lw.write_all(&d).await?,
                Message::Close(_) => break,
                _ => {}
            }
        }
        let _ = lw.shutdown().await;
        anyhow::Ok(())
    };
    tokio::select! {
        r = up => r,
        r = down => r,
    }
}
