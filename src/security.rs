use std::net::IpAddr;
use std::time::Duration;

/// Carries the admin token, so it never leaves oproxy, not even in a session.
pub(crate) const ADMIN_TOKEN_HEADER: &str = "x-oproxy-admin-token";

#[derive(Clone, Copy, Debug, Default)]
pub struct AdminEgressPolicy {
    pub block_private_targets: bool,
}

impl AdminEgressPolicy {
    pub fn from_config(config: &crate::config::Config) -> Self {
        Self {
            block_private_targets: config.allow_remote_admin && !config.allow_private_admin_egress,
        }
    }
}

pub async fn enforce_admin_egress_policy(
    url: &reqwest::Url,
    policy: AdminEgressPolicy,
) -> Result<(), String> {
    if !policy.block_private_targets {
        return Ok(());
    }

    let Some(host) = url.host_str() else {
        return Err("admin egress URL must include a host".to_string());
    };

    // URLs write IPv6 addresses in brackets.
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        if is_protected_admin_egress_ip(ip) {
            return Err(format!(
                "admin egress to protected address {ip} is blocked while remote admin is enabled"
            ));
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
            return Err(format!(
                "admin egress target {host} resolved to protected address {ip}"
            ));
        }
    }
    Ok(())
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
        let policy = AdminEgressPolicy {
            block_private_targets: true,
        };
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
            let result = enforce_admin_egress_policy(&url, policy).await;
            assert_eq!(result.is_ok(), allowed, "{host}: {result:?}");
        }
    }

    #[tokio::test]
    async fn remote_admin_egress_policy_blocks_loopback_without_explicit_opt_in() {
        let policy = AdminEgressPolicy {
            block_private_targets: true,
        };
        let url = reqwest::Url::parse("http://127.0.0.1:8080/admin").unwrap();

        assert!(enforce_admin_egress_policy(&url, policy).await.is_err());

        let local_only_policy = AdminEgressPolicy {
            block_private_targets: false,
        };
        assert!(
            enforce_admin_egress_policy(&url, local_only_policy)
                .await
                .is_ok()
        );
    }
}
