//! Wire protocol: length-prefixed bincode frames over one byte stream.

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

pub const VERSION: u32 = 1;
/// Refuse frames above 4 GiB so a corrupt length cannot exhaust memory.
const MAX_FRAME: u64 = 4 << 30;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FileMeta {
    /// Path relative to the synced root, `/`-separated.
    pub path: String,
    pub hash: [u8; 32],
    pub size: u64,
    /// Modification time in nanoseconds since the Unix epoch.
    pub mtime: u64,
    pub mode: u32,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum Msg {
    Hello {
        version: u32,
        files: Vec<FileMeta>,
    },
    /// `data` is LZ4-compressed with its size prepended.
    Put {
        meta: FileMeta,
        data: Vec<u8>,
    },
    Delete {
        path: String,
    },
}

pub fn write_msg<W: Write>(w: &mut W, msg: &Msg) -> io::Result<()> {
    let buf = bincode::serialize(msg).map_err(io::Error::other)?;
    w.write_all(&(buf.len() as u64).to_le_bytes())?;
    w.write_all(&buf)
}

/// Returns `Ok(None)` when the peer closed the stream cleanly between frames.
pub fn read_msg<R: Read>(r: &mut R) -> io::Result<Option<Msg>> {
    let mut len = [0u8; 8];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u64::from_le_bytes(len);
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut buf = vec![0u8; len as usize];
    r.read_exact(&mut buf)?;
    bincode::deserialize(&buf)
        .map(Some)
        .map_err(io::Error::other)
}
