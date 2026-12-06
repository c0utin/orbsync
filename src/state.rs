//! What each synced directory remembers between sessions, outside the directory itself:
//! its own peer ID, and per peer the last version of each file both sides agreed on.
//! That is what tells "changed here" from "changed on both sides" after a reconnect.

use crate::proto::{Hash, PeerId};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct State {
    dir: PathBuf,
    key: String,
    pub id: PeerId,
}

fn state_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("ORBSYNC_STATE_DIR") {
        return d.into();
    }
    if let Some(d) = std::env::var_os("XDG_STATE_HOME") {
        return Path::new(&d).join("orbsync");
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .unwrap_or_default();
    Path::new(&home).join(".local/state/orbsync")
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl State {
    pub fn open(root: &Path) -> Result<Self> {
        let dir = state_dir();
        fs::create_dir_all(&dir).with_context(|| format!("create state dir {}", dir.display()))?;
        let key = hex(&blake3::hash(root.as_os_str().as_encoded_bytes()).as_bytes()[..8]);
        let id_file = dir.join(format!("{key}.id"));
        let id = match fs::read(&id_file)
            .ok()
            .and_then(|b| PeerId::try_from(b.as_slice()).ok())
        {
            Some(id) => id,
            None => {
                let mut h = blake3::Hasher::new();
                h.update(root.as_os_str().as_encoded_bytes());
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default();
                h.update(&now.as_nanos().to_le_bytes());
                h.update(&std::process::id().to_le_bytes());
                let id: PeerId = h.finalize().as_bytes()[..16].try_into().unwrap();
                write_atomic(&id_file, &id)?;
                id
            }
        };
        Ok(State { dir, key, id })
    }

    fn base_file(&self, peer: &PeerId) -> PathBuf {
        self.dir.join(format!("{}-{}.base", self.key, hex(peer)))
    }

    /// An unreadable or missing base just means every difference counts as a conflict.
    pub fn load_base(&self, peer: &PeerId) -> BTreeMap<String, Hash> {
        fs::read(self.base_file(peer))
            .ok()
            .and_then(|b| bincode::deserialize(&b).ok())
            .unwrap_or_default()
    }

    pub fn save_base(&self, peer: &PeerId, base: &BTreeMap<String, Hash>) -> Result<()> {
        write_atomic(&self.base_file(peer), &bincode::serialize(base)?)
    }
}

fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, data)?;
    fs::rename(&tmp, path)?;
    Ok(())
}
