//! The symmetric sync peer. Both `serve` and `connect` run [`run_session`].

use crate::proto::{self, FileMeta, Msg};
use anyhow::{Context, Result, bail};
use ignore::WalkBuilder;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use notify::event::{AccessKind, AccessMode};
use notify::{EventKind, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, Metadata};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

const TMP_PREFIX: &str = ".orbsync.tmp.";
/// A batch closes after this much quiet time...
const DEBOUNCE: Duration = Duration::from_millis(15);
/// ...or after this long, even while events keep arriving.
const MAX_BATCH: Duration = Duration::from_millis(100);
const IO_BUF: usize = 1 << 20;

/// The synced root and its ignore rules (`.gitignore` and `.orbsyncignore` at the root).
struct Tree {
    root: PathBuf,
    ignore: Gitignore,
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
        rel.components().any(|c| c.as_os_str() == ".git")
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

    /// Validates a path from the peer: relative, no `..`, not ignored-by-design.
    fn local(&self, wire: &str) -> Result<PathBuf> {
        let rel = Path::new(wire);
        if wire.is_empty() || !rel.components().all(|c| matches!(c, Component::Normal(_))) {
            bail!("refusing unsafe path {wire:?}");
        }
        if rel.components().any(|c| c.as_os_str() == ".git") {
            bail!("refusing path inside .git: {wire:?}");
        }
        Ok(self.root.join(rel))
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

    /// Hashes every file under `start` on all cores.
    fn scan(self: &Arc<Self>, start: &Path) -> Vec<FileMeta> {
        let out = Mutex::new(Vec::new());
        self.walker(start).build_parallel().run(|| {
            let out = &out;
            Box::new(move |entry| {
                if let Ok(e) = entry
                    && e.file_type().is_some_and(|f| f.is_file())
                    && let (Some(rel), Ok(md), Ok(data)) =
                        (self.rel(e.path()), e.metadata(), fs::read(e.path()))
                {
                    out.lock().unwrap().push(FileMeta {
                        path: rel,
                        hash: *blake3::hash(&data).as_bytes(),
                        size: data.len() as u64,
                        mtime: mtime_ns(&md),
                        mode: mode(&md),
                    });
                }
                ignore::WalkState::Continue
            })
        });
        out.into_inner().unwrap()
    }
}

/// Cheap change detector: if size and mtime match the last synced state, skip hashing.
#[derive(Clone, Copy, PartialEq)]
struct Stamp {
    size: u64,
    mtime: u64,
}

impl Stamp {
    fn of(md: &Metadata) -> Self {
        Stamp {
            size: md.len(),
            mtime: mtime_ns(md),
        }
    }
}

/// What both sides last agreed a file contains. A watcher event whose file
/// still matches this is our own write (or a no-op) and is not sent back.
struct Known {
    hash: [u8; 32],
    stamp: Stamp,
}

fn mtime_ns(md: &Metadata) -> u64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64)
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
    Closed,
}

struct Peer {
    tree: Arc<Tree>,
    known: Mutex<HashMap<String, Known>>,
    tx: mpsc::SyncSender<Msg>,
}

/// Syncs `root` with the peer on `stream` until the connection drops.
/// `is_server` breaks ties when both sides changed a file at the same instant.
pub fn run_session(root: &Path, stream: TcpStream, is_server: bool) -> Result<()> {
    let tree = Arc::new(Tree::open(root)?);
    stream.set_nodelay(true)?;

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
    watcher.watch(&tree.root, RecursiveMode::Recursive)?;

    let started = Instant::now();
    let local = tree.scan(&tree.root);

    let (tx, rx) = mpsc::sync_channel::<Msg>(256);
    let wstream = stream.try_clone()?;
    thread::spawn(move || {
        let mut w = BufWriter::with_capacity(IO_BUF, &wstream);
        let res = (|| -> io::Result<()> {
            while let Ok(m) = rx.recv() {
                proto::write_msg(&mut w, &m)?;
                while let Ok(m) = rx.try_recv() {
                    proto::write_msg(&mut w, &m)?;
                }
                w.flush()?;
            }
            Ok(())
        })();
        if let Err(e) = res {
            eprintln!("orbsync: send: {e}");
        }
        let _ = wstream.shutdown(Shutdown::Both);
    });

    tx.send(Msg::Hello {
        version: proto::VERSION,
        files: local.clone(),
    })?;
    let mut reader = BufReader::with_capacity(IO_BUF, stream.try_clone()?);
    let remote = match proto::read_msg(&mut reader)? {
        Some(Msg::Hello { version, files }) if version == proto::VERSION => files,
        Some(Msg::Hello { version, .. }) => bail!(
            "peer speaks protocol v{version}, we speak v{}",
            proto::VERSION
        ),
        _ => bail!("peer did not say hello"),
    };

    let peer = Arc::new(Peer {
        known: Mutex::new(
            local
                .iter()
                .map(|m| {
                    (
                        m.path.clone(),
                        Known {
                            hash: m.hash,
                            stamp: Stamp {
                                size: m.size,
                                mtime: m.mtime,
                            },
                        },
                    )
                })
                .collect(),
        ),
        tree,
        tx,
    });

    let p = peer.clone();
    let closed_tx = ev_tx.clone();
    thread::spawn(move || {
        if let Err(e) = p.read_loop(&mut reader) {
            eprintln!("orbsync: receive: {e:#}");
        }
        let _ = closed_tx.send(Ev::Closed);
    });

    // Initial reconcile: each side sends what it wins; both apply the same rule.
    let remote: HashMap<&str, &FileMeta> = remote.iter().map(|m| (m.path.as_str(), m)).collect();
    let mut sent = 0usize;
    for m in &local {
        let ours = match remote.get(m.path.as_str()) {
            None => true,
            Some(r) => r.hash != m.hash && (m.mtime > r.mtime || (m.mtime == r.mtime && is_server)),
        };
        if ours {
            peer.forget(&m.path);
            peer.sync_path(&m.path, &peer.tree.root.join(&m.path))?;
            sent += 1;
        }
    }
    eprintln!(
        "orbsync: connected, {} local files, sent {sent} in {:.0?}; watching {}",
        local.len(),
        started.elapsed(),
        peer.tree.root.display()
    );

    let res = peer.watch_loop(&ev_rx);
    let _ = stream.shutdown(Shutdown::Both);
    drop(watcher);
    res
}

impl Peer {
    /// Drops the known state so the next sync of `rel` always sends it.
    fn forget(&self, rel: &str) {
        self.known.lock().unwrap().remove(rel);
    }

    fn watch_loop(&self, rx: &mpsc::Receiver<Ev>) -> Result<()> {
        let mut batch = HashSet::new();
        loop {
            let Ok(Ev::Fs(paths)) = rx.recv() else {
                return Ok(());
            };
            batch.extend(paths);
            let deadline = Instant::now() + MAX_BATCH;
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                match rx.recv_timeout(DEBOUNCE.min(left)) {
                    Ok(Ev::Fs(paths)) => batch.extend(paths),
                    Ok(Ev::Closed) => return Ok(()),
                    Err(_) => break,
                }
            }
            let mut paths: Vec<PathBuf> = batch.drain().collect();
            paths.sort_unstable(); // parents before children
            for abs in paths {
                if let Some(rel) = self.tree.rel(&abs) {
                    self.sync_path(&rel, &abs)?;
                }
            }
        }
    }

    /// Sends whatever changed at `abs`: a file, a whole new directory, or a deletion.
    fn sync_path(&self, rel: &str, abs: &Path) -> Result<()> {
        let md = match fs::symlink_metadata(abs) {
            Ok(md) => md,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return self.deleted(rel),
            Err(e) => return Err(e.into()),
        };
        if md.is_dir() {
            // New or renamed directory: files may have landed before the watch did.
            for e in self.tree.walker(abs).build().flatten() {
                if e.file_type().is_some_and(|f| f.is_file())
                    && let (Some(r), Ok(md)) = (self.tree.rel(e.path()), e.metadata())
                {
                    self.sync_file(&r, e.path(), &md)?;
                }
            }
            Ok(())
        } else if md.is_file() {
            self.sync_file(rel, abs, &md)
        } else {
            Ok(())
        }
    }

    fn sync_file(&self, rel: &str, abs: &Path, md: &Metadata) -> Result<()> {
        let stamp = Stamp::of(md);
        if self
            .known
            .lock()
            .unwrap()
            .get(rel)
            .is_some_and(|k| k.stamp == stamp)
        {
            return Ok(());
        }
        let data = match fs::read(abs) {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let hash = *blake3::hash(&data).as_bytes();
        {
            let mut known = self.known.lock().unwrap();
            if let Some(k) = known.get_mut(rel)
                && k.hash == hash
            {
                k.stamp = stamp;
                return Ok(());
            }
            known.insert(rel.to_owned(), Known { hash, stamp });
        }
        let meta = FileMeta {
            path: rel.to_owned(),
            hash,
            size: data.len() as u64,
            mtime: stamp.mtime,
            mode: mode(md),
        };
        self.tx.send(Msg::Put {
            meta,
            data: lz4_flex::compress_prepend_size(&data),
        })?;
        eprintln!("→ {rel}");
        Ok(())
    }

    fn deleted(&self, rel: &str) -> Result<()> {
        let gone: Vec<String> = {
            let mut known = self.known.lock().unwrap();
            let dir = format!("{rel}/");
            let gone: Vec<String> = known
                .keys()
                .filter(|p| *p == rel || p.starts_with(&dir))
                .cloned()
                .collect();
            for p in &gone {
                known.remove(p);
            }
            gone
        };
        for path in gone {
            eprintln!("✕ {path}");
            self.tx.send(Msg::Delete { path })?;
        }
        Ok(())
    }

    fn read_loop<R: Read>(&self, r: &mut R) -> Result<()> {
        while let Some(msg) = proto::read_msg(r)? {
            let res = match msg {
                Msg::Put { meta, data } => self.apply_put(meta, &data),
                Msg::Delete { path } => self.apply_delete(&path),
                Msg::Hello { .. } => bail!("unexpected hello"),
            };
            if let Err(e) = res {
                eprintln!("orbsync: {e:#}");
            }
        }
        Ok(())
    }

    fn apply_put(&self, meta: FileMeta, packed: &[u8]) -> Result<()> {
        let abs = self.tree.local(&meta.path)?;
        let data = lz4_flex::decompress_size_prepended(packed).context("corrupt frame")?;
        if blake3::hash(&data).as_bytes() != &meta.hash {
            bail!("{}: hash mismatch", meta.path);
        }
        // Record first: the watcher event for our own write must find a match.
        self.known.lock().unwrap().insert(
            meta.path.clone(),
            Known {
                hash: meta.hash,
                stamp: Stamp {
                    size: meta.size,
                    mtime: meta.mtime,
                },
            },
        );
        let dir = abs.parent().context("no parent")?;
        fs::create_dir_all(dir)?;
        let tmp = dir.join(format!(
            "{TMP_PREFIX}{}",
            abs.file_name().unwrap().to_string_lossy()
        ));
        {
            let mut f = File::create(&tmp)?;
            f.write_all(&data)?;
            f.set_modified(UNIX_EPOCH + Duration::from_nanos(meta.mtime))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(fs::Permissions::from_mode(meta.mode))?;
            }
        }
        if let Err(e) = fs::rename(&tmp, &abs) {
            let _ = fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("write {}", meta.path));
        }
        // The filesystem may round the mtime; keep the stamp exact so later events skip hashing.
        if let Ok(md) = fs::metadata(&abs)
            && let Some(k) = self.known.lock().unwrap().get_mut(&meta.path)
            && k.hash == meta.hash
        {
            k.stamp = Stamp::of(&md);
        }
        eprintln!("← {}", meta.path);
        Ok(())
    }

    fn apply_delete(&self, wire: &str) -> Result<()> {
        let abs = self.tree.local(wire)?;
        self.forget(wire);
        match fs::remove_file(&abs) {
            Ok(()) => eprintln!("✕ {wire} (remote)"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("delete {wire}")),
        }
        // Remove directories the deletion emptied, so directory renames do not leave husks.
        let mut dir = abs.parent();
        while let Some(d) = dir.filter(|d| *d != self.tree.root) {
            if fs::remove_dir(d).is_err() {
                break;
            }
            dir = d.parent();
        }
        Ok(())
    }
}
