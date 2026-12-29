//! Addresses to use for chosen hostnames instead of asking DNS.
//!
//! Like an entry in a hosts file, an override only changes the address that
//! oproxy connects to. The URL, `Host` header and TLS name keep the hostname.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// A DNS override entry. Supports backward-compat deserialization from the old plain-string format.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DnsValue {
    /// Legacy storage format: just an IP string.
    Legacy(String),
    /// Current format with an enabled toggle.
    Entry(DnsEntry),
}

impl DnsValue {
    pub fn into_entry(self) -> DnsEntry {
        match self {
            DnsValue::Legacy(ip) => DnsEntry { ip, enabled: true },
            DnsValue::Entry(e) => e,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DnsEntry {
    pub ip: String,
    #[serde(default = "enabled_default")]
    pub enabled: bool,
}

fn enabled_default() -> bool {
    true
}

pub type DnsOverrides = HashMap<String, DnsEntry>;

/// Overrides by host name, which has one spelling however it was typed.
pub fn by_host(entries: impl IntoIterator<Item = (String, DnsEntry)>) -> DnsOverrides {
    let entries = entries.into_iter();
    entries
        .map(|(host, entry)| (host.to_ascii_lowercase(), entry))
        .collect()
}

pub type SharedDnsOverrides = Arc<RwLock<DnsOverrides>>;

/// The address to use for `host`, if an enabled override names one.
pub async fn overridden(overrides: &RwLock<DnsOverrides>, host: &str) -> Option<String> {
    let overrides = overrides.read().await;
    let entry = overrides.get(&host.to_ascii_lowercase())?;
    entry.enabled.then(|| entry.ip.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_enabled_overrides_apply_whatever_their_case() {
        let entry = |ip: &str, enabled| DnsEntry {
            ip: ip.into(),
            enabled,
        };
        let overrides = RwLock::new(by_host([
            ("Shop.Example".into(), entry("10.0.0.1", true)),
            ("off.example".into(), entry("10.0.0.2", false)),
        ]));
        let address = overridden(&overrides, "shop.example").await;
        assert_eq!(address.as_deref(), Some("10.0.0.1"));
        assert_eq!(overridden(&overrides, "off.example").await, None);
        assert_eq!(overridden(&overrides, "other.example").await, None);
    }
}
