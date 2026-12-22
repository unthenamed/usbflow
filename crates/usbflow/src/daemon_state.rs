//! Persistent state for the node and client daemons.
//!
//! Unlike [`crate::state::StateStore`] (which tracks kernel export records),
//! these files describe the user's selections and survive reboots:
//!
//! * node: which ports are armed, which clients to register with;
//! * client: which nodes are approved, which ports are enabled, and which
//!   vhci ports currently belong to which remote device.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeState {
    #[serde(default)]
    pub enabled_ports: BTreeSet<String>,
    #[serde(default)]
    pub clients: Vec<String>,
}

/// Identity of a vhci attachment owned by the daemon. Persisted so a restart
/// can detach devices left behind by a previous run without touching vhci
/// ports that belong to someone else.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentRecord {
    pub vhci_port: u32,
    #[serde(default)]
    pub busid: String,
    #[serde(default)]
    pub devid: u32,
    #[serde(default)]
    pub sockfd: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientState {
    /// Overrides the config default once the user toggles it in the UI.
    #[serde(default)]
    pub auto_approve: Option<bool>,
    #[serde(default)]
    pub approved: BTreeSet<String>,
    #[serde(default)]
    pub rejected: BTreeSet<String>,
    #[serde(default)]
    pub enabled_nodes: BTreeMap<String, bool>,
    /// node_id -> busid -> enabled
    #[serde(default)]
    pub enabled_ports: BTreeMap<String, BTreeMap<String, bool>>,
    /// attachment key (`node_id/busid`) -> vhci attachment owned by us
    #[serde(default)]
    pub attachments: BTreeMap<String, AttachmentRecord>,
}

impl ClientState {
    pub fn attachment_key(node_id: &str, busid: &str) -> String {
        format!("{node_id}/{busid}")
    }

    pub fn node_enabled(&self, node_id: &str) -> bool {
        self.enabled_nodes.get(node_id).copied().unwrap_or(true)
    }

    pub fn port_enabled(&self, node_id: &str, busid: &str) -> bool {
        self.enabled_ports
            .get(node_id)
            .and_then(|ports| ports.get(busid))
            .copied()
            .unwrap_or(true)
    }

    pub fn set_port_enabled(&mut self, node_id: &str, busid: &str, enabled: bool) {
        self.enabled_ports
            .entry(node_id.to_string())
            .or_default()
            .insert(busid.to_string(), enabled);
    }
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn load_or_default<T>(path: &Path) -> Result<T>
where
    T: DeserializeOwned + Default,
{
    match fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str(&raw)
            .with_context(|| format!("invalid state file {}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(err) => Err(err).with_context(|| format!("cannot read state {}", path.display())),
    }
}

pub fn save<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let body = serde_json::to_vec_pretty(value)?;
    let tmp = path.with_extension("json.tmp");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("cannot write {}", tmp.display()))?;
    file.write_all(&body)?;
    file.sync_all().ok();
    fs::rename(&tmp, path).with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_state_defaults_to_enabled() {
        let mut state = ClientState::default();
        assert!(state.node_enabled("rumah"));
        assert!(state.port_enabled("rumah", "1-2"));
        state.set_port_enabled("rumah", "1-2", false);
        assert!(!state.port_enabled("rumah", "1-2"));
        assert!(state.port_enabled("rumah", "1-3"));
    }

    #[test]
    fn attachment_records_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.json");
        let mut state = ClientState::default();
        state.attachments.insert(
            "rumah/1-2".into(),
            AttachmentRecord {
                vhci_port: 3,
                busid: "1-2".into(),
                devid: 0x0001_0007,
                sockfd: 12,
            },
        );
        save(&path, &state).unwrap();
        let loaded: ClientState = load_or_default(&path).unwrap();
        let record = &loaded.attachments["rumah/1-2"];
        assert_eq!(record.vhci_port, 3);
        assert_eq!(record.devid, 0x0001_0007);
    }

    #[test]
    fn node_state_roundtrips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.json");
        let mut state = NodeState::default();
        state.enabled_ports.insert("1-2".into());
        state.clients.push("10.8.0.2:3241".into());
        save(&path, &state).unwrap();
        let loaded: NodeState = load_or_default(&path).unwrap();
        assert_eq!(
            loaded.enabled_ports.into_iter().collect::<Vec<_>>(),
            ["1-2"]
        );
        assert_eq!(loaded.clients, ["10.8.0.2:3241"]);
    }
}
