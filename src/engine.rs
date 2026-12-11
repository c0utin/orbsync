//! The symmetric sync peer. `serve` and `connect` both run a [`Conn`].
//!
//! Each side remembers the last version of every file both sides agreed on (its base, kept
//! by [`State`] across sessions). Every update names the version it replaces, so the receiver
//! can tell a plain update from a conflict. On a conflict the server's version wins and the
//! other is kept next to it as `name.orbsync-conflict-<hash>.ext` on both sides, so no edit
//! is ever overwritten unseen. An edit always beats a delete. A file locked by one side
//! (see [`crate::lock`]) is that side's: the other holds back its edits, and loses conflicts.

use crate::lock::Locks;
use crate::proto::{self, FileMeta, Hash, MAX_FILE, Msg, PeerId};
use crate::state::{State, hex};
use anyhow::{Context, Result, bail};
use ignore::WalkBuilder;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use notify::event::{AccessKind, AccessMode};
use notify::{EventKind, RecursiveMode, Watcher};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{self, File, Metadata};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, UNIX_EPOCH};

const TMP_PREFIX: &str = ".orbsync.tmp.";
const CONFLICT_TAG: &str = ".orbsync-conflict-";
/// A batch closes after this much quiet time...
const DEBOUNCE: Duration = Duration::from_millis(15);
/// ...or after this long, even while events keep arriving.
const MAX_BATCH: Duration = Duration::from_millis(100);
/// An idle side sends a ping this often...
const PING_EVERY: Duration = Duration::from_secs(10);
/// ...and a side that hears nothing for this long drops the connection.
const DEAD_AFTER: Duration = Duration::from_secs(30);
/// File data queued for sending, at most (one file larger than this still goes alone).
const MAX_QUEUED: usize = 64 << 20;
const IO_BUF: usize = 1 << 20;

/// The synced root and its ignore rules (`.gitignore` and `.orbsyncignore` at the root).
struct Tree {
    root: PathBuf,
    ignore: Gitignore,
}

fn is_git(rel: &Path) -> bool {
    rel.components()
        .any(|c| c.as_os_str().eq_ignore_ascii_case(".git"))
}

/// A file name that is safe to create on this OS.
fn portable(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.starts_with(TMP_PREFIX) {
        return false;
    }
    if cfg!(windows) {
        let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
        let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || ((stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.len() == 4
                && stem.as_bytes()[3].is_ascii_digit());
        if reserved
            || name.ends_with(['.', ' '])
            || name.contains(['<', '>', ':', '"', '\\', '|', '?', '*'])
            || name.chars().any(|c| c.is_control())
        {
            return false;
        }
    }
    true
}

fn is_relative(p: &str) -> bool {
    !p.is_empty()
        && Path::new(p)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

impl Tree {
    fn open(root: &Path) -> Result<Self> {
        let root = fs::canonicalize(root).with_context(|| format!("open {}", root.display()))?;
        let mut b = GitignoreBuilder::new(&root);
        for name in [".gitignore", ".orbsyncignore"] {
            let p = root.join(name);
            if p.is_file()
                && let Some(e) = b.add(&p)
            {
                eprintln!("orbsync: {}: {e}", p.display());
            }
        }
        Ok(Tree {
            ignore: b.build()?,
            root,
        })
    }

    fn ignored(&self, rel: &Path, is_dir: bool) -> bool {
        is_git(rel)
            || rel
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(TMP_PREFIX))
            || self
                .ignore
                .matched_path_or_any_parents(rel, is_dir)
                .is_ignore()
    }

    /// The wire path of `abs`, or `None` when it is the root, outside it, or ignored.
    fn rel(&self, abs: &Path) -> Option<String> {
        let rel = abs.strip_prefix(&self.root).ok()?;
        if rel.as_os_str().is_empty() || self.ignored(rel, abs.is_dir()) {
            return None;
        }
        let parts: Option<Vec<&str>> = rel.components().map(|c| c.as_os_str().to_str()).collect();
        Some(parts?.join("/"))
    }

    /// Where a path from the peer goes here, or `None` when local ignore rules skip it.
    /// Refuses anything that could land outside the root or inside `.git`.
    fn local(&self, wire: &str) -> Result<Option<PathBuf>> {
        let rel = Path::new(wire);
        let parts: Vec<&str> = wire.split('/').collect();
        if !is_relative(wire)
            || rel.components().count() != parts.len()
            || !parts.iter().all(|p| portable(p))
        {
            bail!("refusing unsafe path {wire:?}");
        }
        if is_git(rel) {
            bail!("refusing path inside .git: {wire:?}");
        }
        if self.ignored(rel, false) {
            return Ok(None);
        }
        // Writes follow symlinks, so no part of the way may be one.
        let mut abs = self.root.clone();
        for (i, part) in parts.iter().enumerate() {
            abs.push(part);
            match fs::symlink_metadata(&abs) {
                Ok(md) if md.file_type().is_symlink() => {
                    bail!("refusing {wire:?}: it goes through a symlink")
                }
                Ok(md) if i + 1 < parts.len() && !md.is_dir() => {
                    bail!("refusing {wire:?}: a parent is not a directory")
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(Some(self.root.join(rel)))
    }

    fn walker(self: &Arc<Self>, start: &Path) -> WalkBuilder {
        let t = self.clone();
        let mut w = WalkBuilder::new(start);
        w.standard_filters(false)
            .follow_links(false)
            .filter_entry(move |e| match e.path().strip_prefix(&t.root) {
                Ok(r) => {
                    r.as_os_str().is_empty()
                        || !t.ignored(r, e.file_type().is_some_and(|f| f.is_dir()))
                }
                Err(_) => false,
            });
        w
    }

    /// Hashes every file under `start` on all cores, streaming each file through the hasher.
    /// Also returns the files too large to sync.
    fn scan(self: &Arc<Self>, start: &Path) -> (Vec<(FileMeta, Option<Stamp>)>, HashSet<String>) {
        let out = Mutex::new((Vec::new(), HashSet::new()));
        self.walker(start).build_parallel().run(|| {
            let out = &out;
            Box::new(move |entry| {
                if let Ok(e) = entry
                    && e.file_type().is_some_and(|f| f.is_file())
                    && let (Some(rel), Ok(md)) = (self.rel(e.path()), e.metadata())
                {
                    if md.len() > MAX_FILE {
                        out.lock().unwrap().1.insert(rel);
                    } else if let Ok(hash) = hash_file(e.path()) {
                        let meta = FileMeta {
                            path: rel,
                            hash,
                            size: md.len(),
                            mtime: mtime_ns(&md),
                            mode: mode(&md),
                        };
                        out.lock().unwrap().0.push((meta, Stamp::trusted(&md)));
                    }
                }
                ignore::WalkState::Continue
            })
        });
        out.into_inner().unwrap()
    }
}

fn hash_file(p: &Path) -> io::Result<Hash> {
    let mut h = blake3::Hasher::new();
    h.update_reader(File::open(p)?)?;
    Ok(*h.finalize().as_bytes())
}

fn write_file(path: &Path, data: &[u8], mtime: u64, mode: u32) -> io::Result<()> {
    let mut f = File::create(path)?;
    f.write_all(data)?;
    f.set_modified(UNIX_EPOCH + Duration::from_nanos(mtime))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    Ok(())
}

/// `dir/name.orbsync-conflict-<hash>.ext`. Named by content, so both sides pick the same name.
fn conflict_path(abs: &Path, hash: &Hash) -> PathBuf {
    let tag = format!("{CONFLICT_TAG}{}", hex(&hash[..4]));
    let name = abs.file_name().unwrap_or_default().to_string_lossy();
    let name = match name.rfind('.') {
        Some(i) if i > 0 => format!("{}{tag}{}", &name[..i], &name[i..]),
        _ => format!("{name}{tag}"),
    };
    abs.with_file_name(name)
}

/// Cheap change detector: if the stamp matches, the content is assumed unchanged.
#[derive(Clone, Copy, PartialEq)]
struct Stamp {
    size: u64,
    mtime: u64,
    ctime: u64,
}

/// A file changed less than this long ago may change again within the same clock tick
/// and keep its stamp (like git's "racy" index entries), so its stamp is not trusted.
const RACY: Duration = Duration::from_secs(2);

impl Stamp {
    fn of(md: &Metadata) -> Self {
        Stamp {
            size: md.len(),
            mtime: mtime_ns(md),
            ctime: ctime_ns(md),
        }
    }

    /// The stamp, when it is old enough to vouch for the content.
    fn trusted(md: &Metadata) -> Option<Self> {
        let now = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        let s = Self::of(md);
        (now.saturating_sub(s.ctime) > RACY.as_nanos() as u64).then_some(s)
    }

    fn trusted_at(abs: &Path) -> Option<Self> {
        fs::symlink_metadata(abs)
            .ok()
            .and_then(|m| Self::trusted(&m))
    }
}

/// The version of a file both sides last agreed on, and the local stamp of that version
/// when the file on disk still has it.
struct Known {
    hash: Hash,
    stamp: Option<Stamp>,
}

fn mtime_ns(md: &Metadata) -> u64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64)
}

/// Status-change time: unlike mtime, nothing can set it back.
#[cfg(unix)]
fn ctime_ns(md: &Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    (md.ctime() as u64).wrapping_mul(1_000_000_000) + md.ctime_nsec() as u64
}
#[cfg(not(unix))]
fn ctime_ns(md: &Metadata) -> u64 {
    mtime_ns(md)
}

#[cfg(unix)]
fn mode(md: &Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    md.permissions().mode() & 0o7777
}
#[cfg(not(unix))]
fn mode(_: &Metadata) -> u32 {
    0o644
}

enum Ev {
    Fs(Vec<PathBuf>),
    /// Locks changed: held-back changes may be free to send.
    Locks,
    Closed,
}

/// Messages waiting for the writer thread, bounded by the bytes of file data they hold.
#[derive(Default)]
struct Outbox {
    q: Mutex<OutQ>,
    cv: Condvar,
}

#[derive(Default)]
struct OutQ {
    items: VecDeque<(Msg, Vec<u8>)>,
    bytes: usize,
    closed: bool,
}

enum Pop {
    Items(Vec<(Msg, Vec<u8>)>),
    Idle,
    Closed,
}

impl Outbox {
    /// With `wait`, blocks while the queue is full. The receive side never waits, so the
    /// two peers can never block each other.
    fn push(&self, msg: Msg, payload: Vec<u8>, wait: bool) -> Result<()> {
        let mut q = self.q.lock().unwrap();
        while wait && !q.closed && q.bytes > 0 && q.bytes + payload.len() > MAX_QUEUED {
            q = self.cv.wait(q).unwrap();
        }
        if q.closed {
            bail!("connection closed");
        }
        q.bytes += payload.len();
        q.items.push_back((msg, payload));
        self.cv.notify_all();
        Ok(())
    }

    fn pop(&self, idle: Duration) -> Pop {
        let deadline = Instant::now() + idle;
        let mut q = self.q.lock().unwrap();
        while q.items.is_empty() && !q.closed {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Pop::Idle;
            }
            q = self.cv.wait_timeout(q, left).unwrap().0;
        }
        if q.closed {
            return Pop::Closed;
        }
        Pop::Items(q.items.drain(..).collect())
    }

    fn sent(&self, bytes: usize) {
        self.q.lock().unwrap().bytes -= bytes;
        self.cv.notify_all();
    }

    fn close(&self) {
        self.q.lock().unwrap().closed = true;
        self.cv.notify_all();
    }
}

fn spawn_writer(stream: TcpStream, out: Arc<Outbox>) -> JoinHandle<()> {
    thread::spawn(move || {
        let res = (|| -> io::Result<()> {
            let mut w = BufWriter::with_capacity(IO_BUF, &stream);
            loop {
                let batch = match out.pop(PING_EVERY) {
                    Pop::Items(b) => b,
                    Pop::Idle => vec![(Msg::Ping, Vec::new())],
                    Pop::Closed => return Ok(()),
                };
                for (m, p) in &batch {
                    proto::write_msg(&mut w, m, p)?;
                }
                w.flush()?;
                out.sent(batch.iter().map(|(_, p)| p.len()).sum());
            }
        })();
        if let Err(e) = res {
            eprintln!("orbsync: send: {e}");
        }
        out.close();
        let _ = stream.shutdown(Shutdown::Both);
    })
}

/// A connection that has exchanged peer IDs and not started syncing yet.
pub struct Conn {
    tree: Arc<Tree>,
    state: State,
    stream: TcpStream,
    reader: BufReader<TcpStream>,
    pub peer: PeerId,
}

impl Conn {
    pub fn handshake(root: &Path, stream: TcpStream) -> Result<Conn> {
        let tree = Arc::new(Tree::open(root)?);
        let state = State::open(&tree.root)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(DEAD_AFTER))?;
        let id = Msg::Id {
            version: proto::VERSION,
            id: state.id,
        };
        proto::write_msg(&mut &stream, &id, &[])?;
        let mut reader = BufReader::with_capacity(IO_BUF, stream.try_clone()?);
        let peer = match proto::read_msg(&mut reader)? {
            Some((Msg::Id { version, id }, _)) if version == proto::VERSION => id,
            Some((Msg::Id { version, .. }, _)) => bail!(
                "the other side runs orbsync protocol v{version}, this is v{}; update both",
                proto::VERSION
            ),
            None => bail!("the other side closed the connection"),
            Some(_) => bail!("the other side did not identify itself"),
        };
        if peer == state.id {
            bail!("refusing to sync a directory with itself");
        }
        Ok(Conn {
            tree,
            state,
            stream,
            reader,
            peer,
        })
    }

    pub fn stream(&self) -> &TcpStream {
        &self.stream
    }

    /// Turns the peer away with a reason it prints.
    pub fn refuse(self, reason: &str) {
        let bye = Msg::Bye {
            reason: reason.to_owned(),
        };
        let _ = proto::write_msg(&mut &self.stream, &bye, &[]);
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    /// Syncs until the connection drops. `is_server` decides which side wins conflicts on
    /// unlocked files. `locks` outlives the session, so agents keep one view of them.
    pub fn run(self, is_server: bool, locks: Arc<Locks>) -> Result<()> {
        let Conn {
            tree,
            state,
            stream,
            reader,
            peer,
        } = self;
        let out = Arc::new(Outbox::default());
        let writer = spawn_writer(stream.try_clone()?, out.clone());
        let p = Arc::new(Peer {
            tree,
            is_server,
            state,
            peer_id: peer,
            known: Mutex::default(),
            ready: AtomicBool::new(false),
            dirty: AtomicBool::new(true),
            out: out.clone(),
            locks,
            held: Mutex::default(),
        });
        let res = p.sync(&stream, reader);
        out.close();
        let _ = stream.shutdown(Shutdown::Both);
        let _ = writer.join();
        p.dirty.store(true, Relaxed);
        p.save();
        res
    }
}

/// Syncs `root` with the peer on `stream` until the connection drops.
pub fn run_session(root: &Path, stream: TcpStream, is_server: bool) -> Result<()> {
    Conn::handshake(root, stream)?.run(is_server, Locks::new(is_server))
}

struct Peer {
    tree: Arc<Tree>,
    is_server: bool,
    state: State,
    peer_id: PeerId,
    known: Mutex<BTreeMap<String, Known>>,
    /// The base is only saved once it was loaded and reconciled.
    ready: AtomicBool,
    dirty: AtomicBool,
    out: Arc<Outbox>,
    locks: Arc<Locks>,
    /// Paths changed here while the other side held their lock, to send once it is released.
    held: Mutex<BTreeSet<String>>,
}

impl Peer {
    fn sync(self: &Arc<Self>, stream: &TcpStream, mut reader: BufReader<TcpStream>) -> Result<()> {
        // Watch before scanning so nothing changed during the scan is missed.
        let (ev_tx, ev_rx) = mpsc::channel();
        let fs_tx = ev_tx.clone();
        let mut watcher = notify::recommended_watcher(move |r: notify::Result<notify::Event>| {
            if let Ok(e) = r {
                let relevant = match e.kind {
                    EventKind::Access(AccessKind::Close(AccessMode::Write)) => true,
                    EventKind::Access(_) => false,
                    _ => true,
                };
                if relevant {
                    let _ = fs_tx.send(Ev::Fs(e.paths));
                }
            }
        })?;
        watcher.watch(&self.tree.root, RecursiveMode::Recursive)?;

        let started = Instant::now();
        let (local, oversize) = self.tree.scan(&self.tree.root);
        for p in &oversize {
            eprintln!("orbsync: skipping {p}: larger than 2 GiB");
        }
        let base = self.state.load_base(&self.peer_id);
        let mine: HashMap<String, (Hash, Option<Stamp>)> = local
            .iter()
            .map(|(m, stamp)| (m.path.clone(), (m.hash, *stamp)))
            .collect();
        let count = local.len();
        let hello = Msg::Hello {
            files: local.into_iter().map(|(m, _)| m).collect(),
            base: base.iter().map(|(p, h)| (p.clone(), *h)).collect(),
        };
        self.out.push(hello, Vec::new(), true)?;
        let out = self.out.clone();
        let lock_tx = ev_tx.clone();
        self.locks.attach(
            Box::new(move |m| out.push(m, Vec::new(), false)),
            Box::new(move || {
                let _ = lock_tx.send(Ev::Locks);
            }),
        );

        let (theirs, their_base) = loop {
            match proto::read_msg(&mut reader)? {
                Some((Msg::Hello { files, base }, _)) => break (files, base),
                Some((Msg::Ping, _)) => {}
                Some((Msg::Bye { reason }, _)) => bail!("the other side refused: {reason}"),
                None => bail!("the other side closed the connection"),
                Some(_) => bail!("the other side did not send its file list"),
            }
        };
        let theirs: HashMap<String, Hash> = theirs
            .into_iter()
            .filter(|m| is_relative(&m.path))
            .map(|m| (m.path, m.hash))
            .collect();
        let their_base: HashMap<String, Hash> = their_base
            .into_iter()
            .filter(|(p, _)| is_relative(p))
            .collect();

        // Decide what this side sends. Each side sends what changed here since the base;
        // the receiver's conflict rules settle the rest, exactly as during live sync.
        let mut known = BTreeMap::new();
        let mut todo = Vec::new();
        let paths: BTreeSet<&String> = mine
            .keys()
            .chain(theirs.keys())
            .chain(base.keys())
            .collect();
        for p in paths {
            let b = base.get(p).copied();
            if oversize.contains(p) || self.tree.ignored(Path::new(p), false) {
                if let Some(hash) = b {
                    known.insert(p.clone(), Known { hash, stamp: None });
                }
                continue;
            }
            let l = mine.get(p);
            let lh = l.map(|x| x.0);
            let r = theirs.get(p).copied();
            if lh == r {
                if let Some(&(hash, stamp)) = l {
                    known.insert(p.clone(), Known { hash, stamp });
                }
                continue;
            }
            if let Some(hash) = b {
                let stamp = l.filter(|x| x.0 == hash).and_then(|x| x.1);
                known.insert(p.clone(), Known { hash, stamp });
            }
            if lh != b {
                todo.push(p.clone());
            } else if r == their_base.get(p).copied()
                && lh.is_some()
                && (self.is_server || r.is_none())
            {
                // Both sides think the other changed it (a base saved while an update was
                // still in flight). Send ours as new, so the other side keeps a conflict copy.
                known.remove(p);
                todo.push(p.clone());
            }
        }
        *self.known.lock().unwrap() = known;
        self.ready.store(true, Relaxed);

        let me = self.clone();
        let closed_tx = ev_tx.clone();
        let reader_thread = thread::spawn(move || {
            if let Err(e) = me.read_loop(&mut reader) {
                eprintln!("orbsync: receive: {e:#}");
            }
            let _ = closed_tx.send(Ev::Closed);
        });

        let res = (|| -> Result<()> {
            for p in &todo {
                self.sync_path(p, &self.tree.root.join(p), true)?;
            }
            eprintln!(
                "orbsync: connected, {count} local files, {} to send, ready in {:.0?}; watching {}",
                todo.len(),
                started.elapsed(),
                self.tree.root.display()
            );
            self.watch_loop(&ev_rx)
        })();
        // Stop the reader and wait for it, so nothing is written after the session ends.
        let _ = stream.shutdown(Shutdown::Both);
        let _ = reader_thread.join();
        self.locks.detach();
        drop(watcher);
        res
    }

    fn set_known(&self, rel: &str, k: Known) {
        self.known.lock().unwrap().insert(rel.to_owned(), k);
        self.dirty.store(true, Relaxed);
    }

    fn forget(&self, rel: &str) {
        self.known.lock().unwrap().remove(rel);
        self.dirty.store(true, Relaxed);
    }

    fn save(&self) {
        if !self.ready.load(Relaxed) || !self.dirty.swap(false, Relaxed) {
            return;
        }
        let base: BTreeMap<String, Hash> = self
            .known
            .lock()
            .unwrap()
            .iter()
            .map(|(p, k)| (p.clone(), k.hash))
            .collect();
        if let Err(e) = self.state.save_base(&self.peer_id, &base) {
            eprintln!("orbsync: saving sync state: {e:#}");
        }
    }

    fn watch_loop(&self, rx: &mpsc::Receiver<Ev>) -> Result<()> {
        let mut batch = HashSet::new();
        loop {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(Ev::Fs(paths)) => batch.extend(paths),
                Ok(Ev::Closed) | Err(RecvTimeoutError::Disconnected) => return Ok(()),
                Ok(Ev::Locks) | Err(RecvTimeoutError::Timeout) => {
                    // Locks change on request and also expire, so check on every tick.
                    self.release_held()?;
                    self.save();
                    continue;
                }
            }
            let deadline = Instant::now() + MAX_BATCH;
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                match rx.recv_timeout(DEBOUNCE.min(left)) {
                    Ok(Ev::Fs(paths)) => batch.extend(paths),
                    Ok(Ev::Locks) => self.release_held()?,
                    Ok(Ev::Closed) => return Ok(()),
                    Err(_) => break,
                }
            }
            let mut paths: Vec<PathBuf> = batch.drain().collect();
            paths.sort_unstable(); // parents before children
            for abs in paths {
                if let Some(rel) = self.tree.rel(&abs) {
                    self.sync_path(&rel, &abs, true)?;
                }
            }
        }
    }

    /// Sends the held-back changes whose lock the other side no longer holds.
    fn release_held(&self) -> Result<()> {
        let free: Vec<String> = {
            let mut held = self.held.lock().unwrap();
            let free = held
                .iter()
                .filter(|p| !self.locks.theirs(p))
                .cloned()
                .collect();
            held.retain(|p| self.locks.theirs(p));
            free
        };
        for rel in free {
            eprintln!("▶ {rel}: unlocked, sending");
            self.sync_path(&rel, &self.tree.root.join(&rel), true)?;
        }
        Ok(())
    }

    /// Holds back a change to `rel` while the other side holds its lock.
    fn hold(&self, rel: &str) -> bool {
        if !self.locks.theirs(rel) {
            return false;
        }
        if self.held.lock().unwrap().insert(rel.to_owned()) {
            eprintln!(
                "⏸ {rel}: locked by the other machine; holding this change until it is released"
            );
        }
        true
    }

    /// Sends whatever changed at `abs`: a file, a whole new directory, or a deletion.
    fn sync_path(&self, rel: &str, abs: &Path, wait: bool) -> Result<()> {
        let md = match fs::symlink_metadata(abs) {
            Ok(md) => md,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return self.deleted(rel, wait),
            Err(e) => return Err(e.into()),
        };
        if md.is_dir() {
            // New or renamed directory: files may have landed before the watch did.
            for e in self.tree.walker(abs).build().flatten() {
                if e.file_type().is_some_and(|f| f.is_file())
                    && let (Some(r), Ok(md)) = (self.tree.rel(e.path()), e.metadata())
                {
                    self.sync_file(&r, e.path(), &md, wait)?;
                }
            }
            Ok(())
        } else if md.is_file() {
            self.sync_file(rel, abs, &md, wait)
        } else {
            Ok(())
        }
    }

    fn sync_file(&self, rel: &str, abs: &Path, md: &Metadata, wait: bool) -> Result<()> {
        if self.hold(rel) {
            return Ok(());
        }
        let stamp = Stamp::of(md);
        if self
            .known
            .lock()
            .unwrap()
            .get(rel)
            .is_some_and(|k| k.stamp == Some(stamp))
        {
            return Ok(());
        }
        if md.len() > MAX_FILE {
            eprintln!("orbsync: skipping {rel}: larger than 2 GiB");
            return Ok(());
        }
        let data = match fs::read(abs) {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let hash = *blake3::hash(&data).as_bytes();
        let base = {
            let mut known = self.known.lock().unwrap();
            let base = known.get(rel).map(|k| k.hash);
            let trusted = Stamp::trusted(md);
            if base == Some(hash) {
                known.get_mut(rel).unwrap().stamp = trusted;
                return Ok(());
            }
            known.insert(
                rel.to_owned(),
                Known {
                    hash,
                    stamp: trusted,
                },
            );
            base
        };
        self.dirty.store(true, Relaxed);
        let meta = FileMeta {
            path: rel.to_owned(),
            hash,
            size: data.len() as u64,
            mtime: stamp.mtime,
            mode: mode(md),
        };
        let packed = lz4_flex::compress_prepend_size(&data);
        drop(data);
        self.out.push(Msg::Put { meta, base }, packed, wait)?;
        eprintln!("→ {rel}");
        Ok(())
    }

    fn deleted(&self, rel: &str, wait: bool) -> Result<()> {
        let gone: Vec<(String, Hash)> = {
            let mut known = self.known.lock().unwrap();
            let prefix = format!("{rel}/");
            let mut paths: Vec<String> = known
                .range(prefix.clone()..)
                .take_while(|(p, _)| p.starts_with(&prefix))
                .map(|(p, _)| p.clone())
                .collect();
            if known.contains_key(rel) {
                paths.push(rel.to_owned());
            }
            paths
                .into_iter()
                .filter(|p| !self.hold(p))
                .map(|p| {
                    let k = known.remove(&p).unwrap();
                    (p, k.hash)
                })
                .collect()
        };
        if !gone.is_empty() {
            self.dirty.store(true, Relaxed);
        }
        for (path, hash) in gone {
            eprintln!("✕ {path}");
            let base = Some(hash);
            self.out
                .push(Msg::Delete { path, base }, Vec::new(), wait)?;
        }
        Ok(())
    }

    fn read_loop<R: Read>(&self, r: &mut R) -> Result<()> {
        while let Some((msg, payload)) = proto::read_msg(r)? {
            let res = match msg {
                Msg::Put { meta, base } => self.apply_put(meta, base, &payload),
                Msg::Delete { path, base } => self.apply_delete(&path, base),
                Msg::Ping => Ok(()),
                Msg::LockReq {
                    id,
                    paths,
                    holder,
                    ttl_ms,
                    release,
                } if self.is_server => {
                    self.locks.handle_req(id, paths, holder, ttl_ms, release);
                    Ok(())
                }
                Msg::LockResp { id, error } => {
                    self.locks.resolve(id, error);
                    Ok(())
                }
                Msg::LockTable { leases } if !self.is_server => {
                    self.locks.set_table(leases);
                    Ok(())
                }
                Msg::LockReq { .. } | Msg::LockTable { .. } => Ok(()),
                Msg::Bye { reason } => bail!("the other side ended the session: {reason}"),
                Msg::Id { .. } | Msg::Hello { .. } => bail!("unexpected handshake message"),
            };
            if let Err(e) = res {
                eprintln!("orbsync: {e:#}");
            }
        }
        Ok(())
    }

    /// The local version of `rel`: its hash (None when missing) and stamp.
    fn current(&self, rel: &str, abs: &Path) -> Result<(Option<Hash>, Option<Stamp>)> {
        let md = match fs::symlink_metadata(abs) {
            Ok(md) => md,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((None, None)),
            Err(e) => return Err(e.into()),
        };
        if !md.is_file() {
            bail!("{rel}: something other than a file is in the way here");
        }
        let stamp = Stamp::of(&md);
        if let Some(k) = self.known.lock().unwrap().get(rel)
            && k.stamp == Some(stamp)
        {
            return Ok((Some(k.hash), Some(stamp)));
        }
        Ok((Some(hash_file(abs)?), Some(stamp)))
    }

    fn apply_put(&self, meta: FileMeta, base: Option<Hash>, packed: &[u8]) -> Result<()> {
        let rel = meta.path.as_str();
        let Some(abs) = self.tree.local(rel)? else {
            return Ok(());
        };
        let data = lz4_flex::decompress_size_prepended(packed).context("corrupt frame")?;
        if *blake3::hash(&data).as_bytes() != meta.hash {
            bail!("{rel}: hash mismatch");
        }
        let dir = abs.parent().context("no parent")?;
        fs::create_dir_all(dir)?;
        let tmp = dir.join(format!(
            "{TMP_PREFIX}{}",
            abs.file_name().unwrap().to_string_lossy()
        ));
        write_file(&tmp, &data, meta.mtime, meta.mode)?;
        drop(data);
        let res = (|| -> Result<()> {
            loop {
                let (cur, stamp) = self.current(rel, &abs)?;
                if cur == Some(meta.hash) {
                    let stamp = Stamp::trusted_at(&abs);
                    self.set_known(
                        rel,
                        Known {
                            hash: meta.hash,
                            stamp,
                        },
                    );
                    return Ok(());
                }
                // A missing file is never a conflict: an edit beats a delete. While this side
                // holds the lock, any change from the other side is a conflict it loses.
                let mine = self.locks.mine(rel);
                let wins = mine || (self.is_server && !self.locks.theirs(rel));
                if let Some(ours) = cur.filter(|_| cur != base || mine) {
                    if wins {
                        // Ours stays, theirs is kept next to it, and the peer gets ours.
                        fs::rename(&tmp, conflict_path(&abs, &meta.hash))?;
                        eprintln!(
                            "! {rel}: changed on both sides; kept the other version as a conflict copy"
                        );
                        let hash = meta.hash;
                        self.set_known(rel, Known { hash, stamp: None });
                        return self.sync_path(rel, &abs, false);
                    }
                    fs::rename(&abs, conflict_path(&abs, &ours))?;
                    eprintln!(
                        "! {rel}: changed on both sides; kept this version as a conflict copy"
                    );
                } else if fs::symlink_metadata(&abs).ok().map(|m| Stamp::of(&m)) != stamp {
                    continue; // edited while we looked: decide again
                }
                let hash = meta.hash;
                self.set_known(rel, Known { hash, stamp: None });
                fs::rename(&tmp, &abs).with_context(|| format!("write {rel}"))?;
                // Its watcher event is skipped by hash; the stamp is too new to vouch for it.
                self.set_known(
                    rel,
                    Known {
                        hash,
                        stamp: Stamp::trusted_at(&abs),
                    },
                );
                eprintln!("← {rel}");
                return Ok(());
            }
        })();
        let _ = fs::remove_file(&tmp);
        res
    }

    fn apply_delete(&self, rel: &str, base: Option<Hash>) -> Result<()> {
        let Some(abs) = self.tree.local(rel)? else {
            return Ok(());
        };
        let (cur, _) = self.current(rel, &abs)?;
        self.forget(rel);
        match cur {
            None => {}
            Some(c) if Some(c) == base => {
                match fs::remove_file(&abs) {
                    Ok(()) => eprintln!("✕ {rel} (remote)"),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e).with_context(|| format!("delete {rel}")),
                }
                // Remove directories the deletion emptied, so directory renames leave no husks.
                let mut dir = abs.parent();
                while let Some(d) = dir.filter(|d| *d != self.tree.root) {
                    if fs::remove_dir(d).is_err() {
                        break;
                    }
                    dir = d.parent();
                }
            }
            Some(_) => {
                eprintln!("! {rel}: deleted there but changed here; keeping it");
                self.sync_path(rel, &abs, false)?;
            }
        }
        Ok(())
    }
}
