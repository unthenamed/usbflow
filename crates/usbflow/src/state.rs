//! Persistent bookkeeping of exported devices.
//!
//! When usbflow unbinds a device from its normal driver, it remembers which
//! driver to restore. The state file lives in `/run` by default, so it is
//! cleared on reboot; the daemon re-binds what is still valid on startup.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::system;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportRecord {
    /// Driver that was bound before usbflow took the device.
    #[serde(default)]
    pub original_driver: Option<String>,
    /// True when usbflow itself bound the device (and may unbind it again).
    #[serde(default)]
    pub managed: bool,
    #[serde(default)]
    pub exported_at: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StateFile {
    #[serde(default)]
    exports: BTreeMap<String, ExportRecord>,
}

#[derive(Debug)]
pub struct StateStore {
    path: Option<PathBuf>,
    data: StateFile,
}

impl StateStore {
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let mut store = Self {
            path: path.map(Path::to_path_buf),
            data: StateFile::default(),
        };
        let Some(path) = path else {
            return Ok(store);
        };
        match fs::read_to_string(path) {
            Ok(raw) => {
                store.data = serde_json::from_str(&raw)
                    .with_context(|| format!("invalid state file {}", path.display()))?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("cannot read state {}", path.display()))
            }
        }
        Ok(store)
    }

    pub fn entries(&self) -> impl Iterator<Item = (&String, &ExportRecord)> {
        self.data.exports.iter()
    }

    pub fn get(&self, busid: &str) -> Option<&ExportRecord> {
        self.data.exports.get(busid)
    }

    pub fn insert(&mut self, busid: impl Into<String>, record: ExportRecord) -> Result<()> {
        self.data.exports.insert(busid.into(), record);
        self.save()
    }

    pub fn remove(&mut self, busid: &str) -> Result<()> {
        if self.data.exports.remove(busid).is_some() {
            self.save()?;
        }
        Ok(())
    }

    pub fn save(&self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let body = serde_json::to_vec_pretty(&self.data)?;
        system::write_file_atomic(path, &body, 0o600)
    }
}

pub fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
