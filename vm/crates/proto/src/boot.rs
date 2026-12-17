//! `guest/boot.json`: what the daemon tells the guest agent at boot. The guest directory is
//! shared read-only with the VM (virtio-fs tag [`GUEST_TAG`], mounted at [`GUEST_MOUNT`]).

use serde::{Deserialize, Serialize};

use crate::config::EngineConfig;
use crate::wire::GATEWAY_IP;

/// virtio-fs tag of the engine's guest directory.
pub const GUEST_TAG: &str = "ccguest";
/// Where the guest directory is mounted in the VM.
pub const GUEST_MOUNT: &str = "/opt/codecraft";
/// Block device of the data disk (the system disk is `/dev/vda`).
pub const DATA_DEVICE: &str = "/dev/vdb";
/// Version of the system image layout. Bump to make the daemon re-provision `system.img`
/// (the data disk is kept).
pub const SYSTEM_IMAGE_VERSION: u32 = 1;

/// A virtio-fs share as the guest mounts it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestMount {
    pub tag: String,
    pub path: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub read_only: bool,
}

/// Boot configuration for the guest agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BootConfig {
    pub engine_version: String,
    pub hostname: String,
    pub mounts: Vec<GuestMount>,
    /// The complete dockerd `daemon.json`.
    pub dockerd: serde_json::Map<String, serde_json::Value>,
}

/// dockerd settings the engine needs: the nftables firewall (the libkrunfw kernel has no
/// `xt_addrtype`, which the iptables backend requires), `host-gateway` meaning the Mac/Linux host,
/// and bounded container logs.
pub fn default_dockerd() -> serde_json::Map<String, serde_json::Value> {
    let v = serde_json::json!({
        "firewall-backend": "nftables",
        "host-gateway-ips": [GATEWAY_IP],
        "log-driver": "json-file",
        "log-opts": { "max-size": "10m", "max-file": "3" },
    });
    match v {
        serde_json::Value::Object(m) => m,
        _ => serde_json::Map::new(),
    }
}

impl BootConfig {
    /// Boot config for `config`; shares get tags `share0`, `share1`, … in order.
    pub fn from_config(config: &EngineConfig) -> Self {
        let mut dockerd = default_dockerd();
        for (k, v) in &config.dockerd {
            dockerd.insert(k.clone(), v.clone());
        }
        let mounts = config
            .shares
            .iter()
            .enumerate()
            .map(|(i, s)| GuestMount {
                tag: share_tag(i),
                path: s.guest_path().to_string(),
                aliases: s.aliases.clone(),
                read_only: s.read_only,
            })
            .collect();
        Self { engine_version: crate::ENGINE_VERSION.to_string(), hostname: "codecraft".into(), mounts, dockerd }
    }
}

/// virtio-fs tag of the `i`-th share.
pub fn share_tag(i: usize) -> String {
    format!("share{i}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Share;

    #[test]
    fn user_dockerd_settings_override_defaults() {
        let mut config = EngineConfig { shares: vec![Share::new("/Users/me")], ..EngineConfig::default() };
        config.dockerd.insert("log-driver".into(), serde_json::json!("local"));
        config.dockerd.insert("debug".into(), serde_json::json!(true));
        let boot = BootConfig::from_config(&config);
        assert_eq!(boot.dockerd.get("log-driver"), Some(&serde_json::json!("local")));
        assert_eq!(boot.dockerd.get("debug"), Some(&serde_json::json!(true)));
        assert_eq!(boot.dockerd.get("firewall-backend"), Some(&serde_json::json!("nftables")));
        assert_eq!(
            boot.mounts,
            vec![GuestMount { tag: "share0".into(), path: "/Users/me".into(), aliases: vec![], read_only: false }]
        );
        let back: BootConfig = serde_json::from_str(&serde_json::to_string(&boot).unwrap()).unwrap();
        assert_eq!(back, boot);
    }
}
