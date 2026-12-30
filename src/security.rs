use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Carries the admin token, so it never leaves oproxy, not even in a session.
pub(crate) const ADMIN_TOKEN_HEADER: &str = "x-oproxy-admin-token";

/// Where requests go that oproxy makes for admins: Compose, replays and webhooks.
///
/// Admins on other machines could use them to look around in the network of this
/// one, so those reach private addresses only if somebody allows it. Clones share
/// the choice, which can change at any time.
#[derive(Clone, Debug)]
pub struct AdminEgressPolicy {
    remote_admin: bool,
    allow_private_targets: Arc<AtomicBool>,
}

impl AdminEgressPolicy {
    pub fn new(remote_admin: bool, allow_private_targets: bool) -> Self {
        Self {
            remote_admin,
            allow_private_targets: Arc::new(allow_private_targets.into()),
        }
    }

    pub fn allows_private_targets(&self) -> bool {
        !self.remote_admin || self.allow_private_targets.load(Ordering::Relaxed)
    }

    pub fn allow_private_targets(&self, allow: bool) {
        self.allow_private_targets.store(allow, Ordering::Relaxed);
    }
}

pub async fn enforce_admin_egress_policy(
    url: &reqwest::Url,
    policy: &AdminEgressPolicy,
) -> Result<(), String> {
    if policy.allows_private_targets() {
        return Ok(());
    }

    let Some(host) = url.host_str() else {
        return Err("admin egress URL must include a host".to_string());
    };

    // URLs write IPv6 addresses in brackets.
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        if is_protected_admin_egress_ip(ip) {
            return Err(private_target(&ip.to_string()));
        }
        return Ok(());
    }

    let Some(port) = url.port_or_known_default() else {
        return Err("admin egress URL must include a resolvable port".to_string());
    };

    let resolved = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::net::lookup_host((host, port)),
    )
    .await;
    let addrs = match resolved {
        Ok(Ok(addrs)) => addrs,
        Ok(Err(_)) | Err(_) => return Ok(()),
    };
    for addr in addrs {
        let ip = addr.ip();
        if is_protected_admin_egress_ip(ip) {
            return Err(private_target(&format!("{host} ({ip})")));
        }
    }
    Ok(())
}

fn private_target(target: &str) -> String {
    format!(
        "{target} is on a private network, which Compose, replays and webhooks may not reach while \
         remote admin is on. Settings can allow it, and so can OPROXY_ALLOW_PRIVATE_ADMIN_EGRESS=true."
    )
}

pub fn is_protected_admin_egress_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let octets = ip.octets();
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_multicast()
                || ip.is_broadcast()
                || ip.is_unspecified()
                || (octets[0] == 100 && (64..=127).contains(&octets[1]))
        }
        IpAddr::V6(ip) => {
            // `::ffff:a.b.c.d`, `::a.b.c.d` and NAT64 `64:ff9b::a.b.c.d` all
            // reach the IPv4 host.
            let embedded = match ip.octets() {
                [0, 0x64, 0xff, 0x9b, 0, 0, 0, 0, 0, 0, 0, 0, a, b, c, d] => {
                    Some([a, b, c, d].into())
                }
                _ => ip.to_ipv4(),
            };
            embedded.is_some_and(|ip| is_protected_admin_egress_ip(IpAddr::V4(ip)))
                || ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.is_multicast()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn protected_admin_egress_ip_classification_covers_local_ranges() {
        assert!(is_protected_admin_egress_ip(IpAddr::V4(
            Ipv4Addr::LOCALHOST
        )));
        assert!(is_protected_admin_egress_ip(IpAddr::V6(
            Ipv6Addr::LOCALHOST
        )));
        assert!(is_protected_admin_egress_ip(IpAddr::V4(Ipv4Addr::new(
            169, 254, 169, 254
        ))));
        assert!(is_protected_admin_egress_ip(IpAddr::V4(Ipv4Addr::new(
            10, 0, 0, 1
        ))));
        assert!(!is_protected_admin_egress_ip(IpAddr::V4(Ipv4Addr::new(
            93, 184, 216, 34
        ))));
    }

    #[tokio::test]
    async fn ipv6_spellings_of_private_ipv4_addresses_are_blocked() {
        let policy = AdminEgressPolicy::new(true, false);
        for (host, allowed) in [
            ("[::1]", false),
            ("[::ffff:127.0.0.1]", false),
            ("[::ffff:a9fe:a9fe]", false),
            ("[::10.0.0.1]", false),
            ("[64:ff9b::192.168.0.1]", false),
            ("[::ffff:93.184.216.34]", true),
            ("[2606:4700::1111]", true),
        ] {
            let url = reqwest::Url::parse(&format!("http://{host}/")).unwrap();
            let result = enforce_admin_egress_policy(&url, &policy).await;
            assert_eq!(result.is_ok(), allowed, "{host}: {result:?}");
        }
    }

    #[tokio::test]
    async fn remote_admin_egress_policy_blocks_loopback_without_explicit_opt_in() {
        let policy = AdminEgressPolicy::new(true, false);
        let url = reqwest::Url::parse("http://127.0.0.1:8080/admin").unwrap();

        let shared = policy.clone();
        assert!(enforce_admin_egress_policy(&url, &shared).await.is_err());
        policy.allow_private_targets(true);
        assert!(enforce_admin_egress_policy(&url, &shared).await.is_ok());

        let local_only = AdminEgressPolicy::new(false, false);
        assert!(enforce_admin_egress_policy(&url, &local_only).await.is_ok());
    }
}
