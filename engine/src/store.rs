//! The state file: one JSON document, replaced atomically.

use crate::model::{Account, Record, Settings};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::path::Path;

#[derive(Serialize, Deserialize, Default)]
pub struct Doc {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub next_id: u64,
    #[serde(default)]
    pub settings: Settings,
    #[serde(default)]
    pub downloads: Vec<Record>,
    #[serde(default)]
    pub accounts: Vec<Account>,
}

/// Read the state file. A file that cannot be parsed is set aside, never deleted.
pub fn load(path: &Path) -> Result<Option<Doc>, String> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("can't read {}: {e}", path.display())),
    };
    match serde_json::from_slice::<Doc>(&bytes) {
        Ok(doc) => Ok(Some(doc)),
        Err(e) => {
            let aside = path.with_extension(format!("corrupt-{}.json", crate::engine::now()));
            let _ = fs::rename(path, &aside);
            eprintln!("haul: state file was unreadable ({e}); kept it as {}", aside.display());
            Ok(None)
        }
    }
}

/// Write a file only the user can read (replacing any earlier one).
pub fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let _ = fs::remove_file(path);
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(data)
}

/// Write to a temporary file, flush it to disk, then rename over the old one, so a crash
/// leaves either the old state or the new one and never half of each.
pub fn save(path: &Path, doc: &Doc) -> io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(doc).map_err(io::Error::other)?;
    {
        // Addresses and headers can hold secrets (cookies, tokens): keep the file private.
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut f = options.open(&tmp)?;
        f.write_all(&data)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}
