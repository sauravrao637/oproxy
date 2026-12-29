//! Knows where oproxy itself listens, whatever name or address leads there.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

#[derive(Debug, Clone)]
pub(crate) struct OwnAddress {
    host: IpAddr,
    ports: Vec<u16>,
}

impl OwnAddress {
    /// `host` is an address as in the settings, where IPv6 has brackets.
    pub(super) fn new(host: &str, ports: Vec<u16>) -> Self {
        let host = host.trim().trim_matches(['[', ']']).parse::<IpAddr>();
        Self {
            host: host.map_or(Ipv4Addr::LOCALHOST.into(), |host| host.to_canonical()),
            ports,
        }
    }

    pub(super) fn uses_port(&self, port: u16) -> bool {
        self.ports.contains(&port)
    }

    /// Whether a connection to `address` arrives at oproxy.
    pub(crate) fn is_at(&self, address: SocketAddr) -> bool {
        let ip = address.ip().to_canonical();
        // Only the IPv6 wildcard may take in the other family too.
        let same_family = ip.is_ipv4() == self.host.is_ipv4();
        self.uses_port(address.port())
            && (same_family || self.host == Ipv6Addr::UNSPECIFIED)
            && if self.host.is_unspecified() {
                ip.is_loopback() || is_of_this_machine(ip)
            } else {
                // Systems connect to the unspecified address as to a loopback one.
                ip == self.host || (ip.is_unspecified() && self.host.is_loopback())
            }
    }
}

/// Only a machine's own addresses can be bound, unless Linux is told otherwise with
/// `ip_nonlocal_bind`.
fn is_of_this_machine(ip: IpAddr) -> bool {
    UdpSocket::bind((ip, 0)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oproxy_knows_where_it_listens() {
        for (host, address, expected) in [
            ("127.0.0.1", "127.0.0.1:80", true),
            ("127.0.0.1", "127.0.0.1:81", true),
            ("127.0.0.1", "127.0.0.1:82", false),
            ("127.0.0.1", "0.0.0.0:80", true),
            ("127.0.0.1", "127.0.0.2:80", false),
            ("127.0.0.1", "[::1]:80", false),
            ("127.0.0.1", "192.0.2.1:80", false),
            ("[::ffff:127.0.0.1]", "127.0.0.1:80", true),
            ("[::ffff:127.0.0.1]", "[::ffff:127.0.0.1]:80", true),
            ("0.0.0.0", "0.0.0.0:80", true),
            ("0.0.0.0", "127.0.0.2:80", true),
            ("0.0.0.0", "[::ffff:127.0.0.1]:80", true),
            ("0.0.0.0", "192.0.2.1:80", false),
            ("0.0.0.0", "[::1]:80", false),
            ("127.0.0.1", "[::]:80", false),
            ("[::]", "[::1]:80", true),
            ("[::]", "127.0.0.1:80", true),
            ("192.0.2.1", "192.0.2.1:80", true),
            ("192.0.2.1", "127.0.0.1:80", false),
        ] {
            let own = OwnAddress::new(host, vec![80, 81]);
            let actual = own.is_at(address.parse().unwrap());
            assert_eq!(actual, expected, "{address} for {host}");
        }
    }

    #[test]
    fn a_wildcard_covers_every_address_of_the_machine() {
        let Some(lan) = crate::setup::public_lan_ip_for_setup() else {
            return;
        };
        let address = SocketAddr::new(lan.parse().unwrap(), 80);
        assert!(OwnAddress::new("0.0.0.0", vec![80]).is_at(address));
        assert!(!OwnAddress::new("127.0.0.1", vec![80]).is_at(address));
    }
}
