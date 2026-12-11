//! Wire protocol: frames of `[header len u64][payload len u64][bincode header][payload]`.
//! File contents travel as the raw payload, so they are never copied through serde.

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

pub const VERSION: u32 = 3;
/// Larger files are skipped: the LZ4 block format stores sizes as u32.
pub const MAX_FILE: u64 = 2 << 30;
const MAX_HEADER: u64 = 1 << 30;
const MAX_PAYLOAD: u64 = MAX_FILE + (MAX_FILE >> 6) + 64;

pub type Hash = [u8; 32];
pub type PeerId = [u8; 16];

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FileMeta {
    /// Path relative to the synced root, `/`-separated.
    pub path: String,
    pub hash: Hash,
    pub size: u64,
    /// Modification time in nanoseconds since the Unix epoch.
    pub mtime: u64,
    pub mode: u32,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum Msg {
    /// First message each way.
    Id {
        version: u32,
        id: PeerId,
    },
    /// The sender's files, and `base`: the version of each path it last agreed on with this peer.
    Hello {
        files: Vec<FileMeta>,
        base: Vec<(String, Hash)>,
    },
    /// The payload is the LZ4-compressed file. `base` is the version this one replaces.
    Put {
        meta: FileMeta,
        base: Option<Hash>,
    },
    Delete {
        path: String,
        base: Option<Hash>,
    },
    Ping,
    /// The server turned this client away.
    Bye {
        reason: String,
    },
    /// Client to server: take (or, with `release`, give up) locks on paths for `holder`.
    LockReq {
        id: u64,
        paths: Vec<String>,
        holder: String,
        ttl_ms: u64,
        release: bool,
    },
    /// Server to client: the answer to a `LockReq`, `None` when granted.
    LockResp {
        id: u64,
        error: Option<String>,
    },
    /// Server to client: every lock now held, sent whenever it changes.
    LockTable {
        leases: Vec<Lease>,
    },
}

/// A lock on a path (and everything under it) held by one side for one holder.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Lease {
    pub path: String,
    /// Held by the server's side (the orb) rather than the client's.
    pub server_side: bool,
    pub holder: String,
    /// Time left, in milliseconds.
    pub ttl_ms: u64,
}

pub fn write_msg<W: Write>(w: &mut W, msg: &Msg, payload: &[u8]) -> io::Result<()> {
    let head = bincode::serialize(msg).map_err(io::Error::other)?;
    w.write_all(&(head.len() as u64).to_le_bytes())?;
    w.write_all(&(payload.len() as u64).to_le_bytes())?;
    w.write_all(&head)?;
    w.write_all(payload)
}

/// Returns `Ok(None)` when the peer closed the stream cleanly between frames.
pub fn read_msg<R: Read>(r: &mut R) -> io::Result<Option<(Msg, Vec<u8>)>> {
    let mut lens = [0u8; 16];
    match r.read_exact(&mut lens) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let head_len = u64::from_le_bytes(lens[..8].try_into().unwrap());
    let payload_len = u64::from_le_bytes(lens[8..].try_into().unwrap());
    if head_len > MAX_HEADER || payload_len > MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut head = vec![0u8; head_len as usize];
    r.read_exact(&mut head)?;
    let mut payload = vec![0u8; payload_len as usize];
    r.read_exact(&mut payload)?;
    let msg = bincode::deserialize(&head).map_err(io::Error::other)?;
    Ok(Some((msg, payload)))
}
