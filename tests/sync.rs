use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Once;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

type Session = JoinHandle<anyhow::Result<()>>;

fn setup() -> (PathBuf, PathBuf, tempfile::TempDir, tempfile::TempDir) {
    static STATE: Once = Once::new();
    STATE.call_once(|| {
        let dir = tempfile::tempdir().unwrap().keep();
        // SAFETY: set once, before any session of this test binary reads it.
        unsafe { std::env::set_var("ORBSYNC_STATE_DIR", dir) };
    });
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    (a.path().to_owned(), b.path().to_owned(), a, b)
}

/// Starts a server session on `a` and a client session on `b` over loopback TCP.
/// Shutting down the returned stream disconnects them.
fn connect(a: &Path, b: &Path) -> (TcpStream, Session, Session) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (sa, sb) = (a.to_owned(), b.to_owned());
    let server = thread::spawn(move || orbsync::run_session(&sa, listener.accept()?.0, true));
    let stream = TcpStream::connect(addr).unwrap();
    let kill = stream.try_clone().unwrap();
    let client = thread::spawn(move || orbsync::run_session(&sb, stream, false));
    (kill, server, client)
}

fn disconnect((kill, server, client): (TcpStream, Session, Session)) {
    kill.shutdown(Shutdown::Both).unwrap();
    server.join().unwrap().ok();
    client.join().unwrap().ok();
}

fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !ok() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn read(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok()
}

/// Contents of the conflict copies in `dir`, sorted.
fn conflicts(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .contains(".orbsync-conflict-")
        })
        .map(|e| fs::read_to_string(e.path()).unwrap())
        .collect();
    v.sort();
    v
}

#[test]
fn two_way_sync() {
    let (a, b, _ta, _tb) = setup();
    fs::write(a.join("only_a.txt"), "a").unwrap();
    fs::write(b.join("only_b.txt"), "b").unwrap();
    fs::write(a.join(".gitignore"), "target/\n").unwrap();
    fs::create_dir(a.join("target")).unwrap();
    fs::write(a.join("target/big.o"), "ignored").unwrap();
    let s = connect(&a, &b);

    wait_until("initial union", || {
        read(&b.join("only_a.txt")).as_deref() == Some("a")
            && read(&a.join("only_b.txt")).as_deref() == Some("b")
    });
    assert!(!b.join("target").exists(), "ignored directory was synced");

    // Live edits both ways, including a brand-new nested directory.
    fs::create_dir_all(a.join("src/deep")).unwrap();
    fs::write(a.join("src/deep/mod.rs"), "fn x() {}").unwrap();
    fs::write(b.join("only_a.txt"), "edited on b").unwrap();
    wait_until("live edits", || {
        read(&b.join("src/deep/mod.rs")).as_deref() == Some("fn x() {}")
            && read(&a.join("only_a.txt")).as_deref() == Some("edited on b")
    });

    // Rename and delete.
    fs::rename(a.join("src"), a.join("lib")).unwrap();
    fs::remove_file(b.join("only_b.txt")).unwrap();
    wait_until("rename and delete", || {
        read(&b.join("lib/deep/mod.rs")).is_some()
            && !b.join("src").exists()
            && !a.join("only_b.txt").exists()
    });

    // A burst of saves settles on the last one on both sides, with no echo flapping.
    for i in 0..50 {
        fs::write(a.join("hot.txt"), format!("v{i}")).unwrap();
    }
    wait_until("burst", || {
        read(&b.join("hot.txt")).as_deref() == Some("v49")
    });
    thread::sleep(Duration::from_millis(300));
    assert_eq!(read(&a.join("hot.txt")).as_deref(), Some("v49"));
    assert_eq!(read(&b.join("hot.txt")).as_deref(), Some("v49"));
    assert!(conflicts(&a).is_empty() && conflicts(&b).is_empty());
    disconnect(s);
}

/// A fresh orb clone is newer than the laptop's uncommitted edit; the edit must survive.
#[test]
fn first_connect_keeps_both_versions() {
    let (orb, laptop, _ta, _tb) = setup();
    fs::write(laptop.join("main.rs"), "LAPTOP WORK").unwrap();
    thread::sleep(Duration::from_millis(20));
    fs::write(orb.join("main.rs"), "FRESH CLONE").unwrap();
    let s = connect(&orb, &laptop);
    wait_until("conflict copies on both sides", || {
        conflicts(&orb) == ["LAPTOP WORK"] && conflicts(&laptop) == ["LAPTOP WORK"]
    });
    assert_eq!(read(&orb.join("main.rs")).as_deref(), Some("FRESH CLONE"));
    assert_eq!(
        read(&laptop.join("main.rs")).as_deref(),
        Some("FRESH CLONE")
    );
    disconnect(s);
}

/// Both sides save the same file at once: they must converge, keeping the loser.
#[test]
fn crossing_edits_converge() {
    let (a, b, _ta, _tb) = setup();
    let s = connect(&a, &b);
    fs::write(a.join("ready"), "").unwrap();
    wait_until("connected", || b.join("ready").exists());
    for i in 0..10 {
        let (fa, fb) = (format!("A{i}"), format!("B{i}"));
        let (pa, pb) = (a.join("x.txt"), b.join("x.txt"));
        let t = thread::spawn(move || fs::write(pa, fa).unwrap());
        fs::write(pb, &fb).unwrap();
        t.join().unwrap();
        wait_until("convergence", || {
            let (x, y) = (read(&a.join("x.txt")), read(&b.join("x.txt")));
            x.is_some() && x == y && conflicts(&a) == conflicts(&b)
        });
        // Nothing is lost: each version is the file or a conflict copy.
        let mut all = conflicts(&a);
        all.push(read(&a.join("x.txt")).unwrap());
        assert!(all.contains(&fb), "round {i}: lost {fb}: {all:?}");
    }
    disconnect(s);
}

/// An edit right after a received update, with the same size and mtime (as on a coarse
/// clock), must still be noticed.
#[test]
fn same_size_same_mtime_edit_syncs() {
    let (a, b, _ta, _tb) = setup();
    let s = connect(&a, &b);
    fs::write(a.join("f.txt"), "AA").unwrap();
    wait_until("first version", || {
        read(&b.join("f.txt")).as_deref() == Some("AA")
    });
    thread::sleep(Duration::from_millis(200));
    let mtime = fs::metadata(b.join("f.txt")).unwrap().modified().unwrap();
    fs::write(b.join("f.txt"), "BB").unwrap();
    fs::File::options()
        .write(true)
        .open(b.join("f.txt"))
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    wait_until("same-stamp edit", || {
        read(&a.join("f.txt")).as_deref() == Some("BB")
    });
    disconnect(s);
}

#[test]
fn deletes_while_disconnected_stick() {
    let (a, b, _ta, _tb) = setup();
    fs::write(a.join("gone.txt"), "x").unwrap();
    fs::write(a.join("kept.txt"), "y").unwrap();
    let s = connect(&a, &b);
    wait_until("first sync", || {
        b.join("gone.txt").exists() && b.join("kept.txt").exists()
    });
    disconnect(s);

    fs::remove_file(b.join("gone.txt")).unwrap();
    fs::write(a.join("kept.txt"), "edited offline").unwrap();
    let s = connect(&a, &b);
    wait_until("offline changes", || {
        !a.join("gone.txt").exists()
            && read(&b.join("kept.txt")).as_deref() == Some("edited offline")
    });
    thread::sleep(Duration::from_millis(300));
    assert!(!b.join("gone.txt").exists(), "deleted file came back");
    disconnect(s);
}

#[cfg(unix)]
#[test]
fn peer_cannot_write_through_symlinks_or_into_git() {
    let (a, b, _ta, _tb) = setup();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), b.join("shared")).unwrap();
    fs::create_dir(a.join("shared")).unwrap();
    fs::write(a.join("shared/pwn.txt"), "pwned").unwrap();
    fs::create_dir_all(a.join(".GIT/hooks")).unwrap();
    fs::write(a.join(".GIT/hooks/pre-commit"), "pwned").unwrap();
    fs::write(a.join("barrier.txt"), "").unwrap();
    let s = connect(&a, &b);
    wait_until("barrier", || b.join("barrier.txt").exists());
    thread::sleep(Duration::from_millis(200));
    assert_eq!(
        fs::read_dir(outside.path()).unwrap().count(),
        0,
        "wrote through a symlink"
    );
    assert!(!b.join(".GIT").exists(), "synced a .git directory");
    disconnect(s);
}

/// Both sides push lots of data at once through the WebSocket bridge.
#[test]
fn websocket_both_directions_at_once() {
    let (a, b, _ta, _tb) = setup();
    let mut x = 0x9E3779B97F4A7C15u64;
    let mut noise = |n: usize| -> Vec<u8> {
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    };
    for i in 0..12 {
        fs::write(a.join(format!("a{i}.bin")), noise(2 << 20)).unwrap();
        fs::write(b.join(format!("b{i}.bin")), noise(2 << 20)).unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}/", listener.local_addr().unwrap());
    let sa = a.clone();
    thread::spawn(move || {
        let stream = listener.accept()?.0;
        let Some((_, stream)) = orbsync::ws::accept(stream, true)? else {
            anyhow::bail!("not a websocket")
        };
        orbsync::run_session(&sa, stream, true)
    });
    let sb = b.clone();
    thread::spawn(move || orbsync::run_session(&sb, orbsync::ws::connect(&url, None)?, false));
    wait_until("all files both ways", || {
        (0..12).all(|i| {
            fs::read(b.join(format!("a{i}.bin"))).ok() == fs::read(a.join(format!("a{i}.bin"))).ok()
                && fs::read(a.join(format!("b{i}.bin"))).ok()
                    == fs::read(b.join(format!("b{i}.bin"))).ok()
        })
    });
}

/// A stand-in for a Rex server: answers each line with `name: line`.
fn fake_rex(path: &Path, name: &'static str) {
    let l = UnixListener::bind(path).unwrap();
    thread::spawn(move || {
        for s in l.incoming().flatten() {
            thread::spawn(move || {
                let mut w = s.try_clone().unwrap();
                for line in BufReader::new(s).lines().map_while(Result::ok) {
                    writeln!(w, "{name}: {line}").unwrap();
                }
            });
        }
    });
}

fn ask(sock: &Path, msg: &str) -> String {
    let mut s = UnixStream::connect(sock).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    writeln!(s, "{msg}").unwrap();
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).unwrap();
    line.trim_end().to_owned()
}

/// Each side's peer.sock reaches the other side's Rex, both ways at once, over WebSockets.
#[test]
fn rex_tunnel_both_ways() {
    let t = tempfile::tempdir().unwrap();
    let p = |n: &str| t.path().join(n);
    fake_rex(&p("orb-rex.sock"), "orb");
    fake_rex(&p("laptop-rex.sock"), "laptop");

    let orb_target = p("orb-rex.sock");
    let hub = orbsync::tunnel::Hub::new(Arc::new(move || Ok(orb_target.clone())));
    hub.listen(&p("orb-peer.sock")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let hub = hub.clone();
            thread::spawn(move || {
                if let Ok(Some((path, s))) = orbsync::ws::accept(stream, true) {
                    let _ = hub.handle(&path, s);
                }
            });
        }
    });

    let dialer = Arc::new(orbsync::ws::Dialer::addr(&addr));
    let laptop_target = p("laptop-rex.sock");
    orbsync::tunnel::client(
        Arc::new(move |path: &str| dialer.dial(path)),
        Arc::new(move || Ok(laptop_target.clone())),
        &p("laptop-peer.sock"),
    )
    .unwrap();

    // The laptop reaches the orb's Rex.
    assert_eq!(ask(&p("laptop-peer.sock"), "hi"), "orb: hi");
    // The orb reaches the laptop's Rex once the control channel is up.
    wait_until("control channel", || {
        UnixStream::connect(p("orb-peer.sock")).is_ok_and(|mut s| {
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            writeln!(s, "ping").is_ok() && {
                let mut l = String::new();
                BufReader::new(s).read_line(&mut l).is_ok() && l.trim_end() == "laptop: ping"
            }
        })
    });
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let (o, l) = (p("orb-peer.sock"), p("laptop-peer.sock"));
            thread::spawn(move || {
                assert_eq!(ask(&o, &format!("o{i}")), format!("laptop: o{i}"));
                assert_eq!(ask(&l, &format!("l{i}")), format!("orb: l{i}"));
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
}

/// Like `connect`, with lock tables the test can use: (server's, client's).
fn connect_locked(a: &Path, b: &Path) -> (Arc<orbsync::lock::Locks>, Arc<orbsync::lock::Locks>) {
    use orbsync::lock::Locks;
    let (la, lb) = (Locks::new(true), Locks::new(false));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (sa, sb, l) = (a.to_owned(), b.to_owned(), la.clone());
    thread::spawn(move || orbsync::Conn::handshake(&sa, listener.accept()?.0)?.run(true, l));
    let l = lb.clone();
    thread::spawn(move || orbsync::Conn::handshake(&sb, TcpStream::connect(addr)?)?.run(false, l));
    (la, lb)
}

/// While the client's agent holds a lock, the server's edit is held back, a second lock is
/// refused, and the holder's version wins with the held-back edit kept as a conflict copy.
#[test]
fn lock_holder_wins() {
    let (a, b, _ta, _tb) = setup();
    fs::write(a.join("f.txt"), "v0").unwrap();
    let (la, lb) = connect_locked(&a, &b);
    wait_until("first sync", || {
        read(&b.join("f.txt")).as_deref() == Some("v0")
    });

    let ttl = Duration::from_secs(60);
    lb.request(vec!["f.txt".into()], "claude", ttl, false)
        .unwrap();
    let refused = la
        .request(vec!["f.txt".into()], "amp", ttl, false)
        .unwrap_err();
    assert!(
        refused.to_string().contains("locked by claude"),
        "{refused}"
    );

    fs::write(a.join("f.txt"), "server edit").unwrap();
    thread::sleep(Duration::from_millis(600));
    assert_eq!(
        read(&b.join("f.txt")).as_deref(),
        Some("v0"),
        "edit was not held back"
    );
    assert!(
        conflicts(&b).is_empty(),
        "edit was sent instead of held back"
    );

    fs::write(b.join("f.txt"), "holder edit").unwrap();
    wait_until("holder's version and a conflict copy on both sides", || {
        read(&a.join("f.txt")).as_deref() == Some("holder edit")
            && conflicts(&a) == ["server edit"]
            && conflicts(&b) == ["server edit"]
    });
    lb.request(vec!["f.txt".into()], "claude", ttl, true)
        .unwrap();
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(read(&a.join("f.txt")).as_deref(), Some("holder edit"));
    assert_eq!(read(&b.join("f.txt")).as_deref(), Some("holder edit"));
}

/// A change held back under the other side's folder lock goes out once it is released.
#[test]
fn held_back_edit_is_sent_after_unlock() {
    let (a, b, _ta, _tb) = setup();
    fs::create_dir(a.join("src")).unwrap();
    fs::write(a.join("src/x.rs"), "v0").unwrap();
    let (_la, lb) = connect_locked(&a, &b);
    wait_until("first sync", || {
        read(&b.join("src/x.rs")).as_deref() == Some("v0")
    });

    let ttl = Duration::from_secs(60);
    lb.request(vec!["src".into()], "codex", ttl, false).unwrap();
    fs::write(a.join("src/x.rs"), "later").unwrap();
    fs::write(a.join("free.txt"), "not locked").unwrap();
    wait_until("unlocked file", || read(&b.join("free.txt")).is_some());
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        read(&b.join("src/x.rs")).as_deref(),
        Some("v0"),
        "edit was not held back"
    );

    lb.request(vec!["src".into()], "codex", ttl, true).unwrap();
    wait_until("held edit after unlock", || {
        read(&b.join("src/x.rs")).as_deref() == Some("later")
    });
    assert!(conflicts(&b.join("src")).is_empty());
}
