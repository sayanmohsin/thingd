//! Address policy for network-facing SQL connectors.

use ipnet::IpNet;
use std::net::IpAddr;

fn normalize(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

const fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_unique_local() || v6.is_loopback(),
    }
}

/// Only whole private or loopback networks may be configured as exceptions.
pub(crate) fn private_network(value: &str) -> Option<IpNet> {
    let net = value.parse::<IpNet>().ok()?;
    (is_private(net.network())
        && is_private(net.broadcast())
        && normalize(net.network()) == net.network())
    .then_some(net)
}

/// Reject the entire answer if any address is outside policy, then pin one.
pub(crate) fn select_address(addresses: &[IpAddr], exceptions: &[String]) -> Option<IpAddr> {
    let networks: Vec<_> = exceptions
        .iter()
        .filter_map(|s| private_network(s))
        .collect();
    let allowed = |ip: IpAddr| {
        let ip = normalize(ip);
        connector_public_ip(ip) || (is_private(ip) && networks.iter().any(|net| net.contains(&ip)))
    };
    addresses
        .iter()
        .all(|ip| allowed(*ip))
        .then(|| addresses.first().copied().map(normalize))
        .flatten()
}

pub(crate) fn connector_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(a == 0
                || a == 10
                || a == 127
                || a >= 224
                || (a == 100 && (64..=127).contains(&b))
                || (a == 169 && b == 254)
                || (a == 172 && (16..=31).contains(&b))
                || (a == 192 && (b == 168 || (b == 0 && (c == 0 || c == 2))))
                || (a == 192 && b == 88 && c == 99)
                || (a == 198 && (b == 18 || b == 19 || (b == 51 && c == 100)))
                || (a == 203 && b == 0 && c == 113))
        },
        std::net::IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return connector_public_ip(v4.into());
            }
            // Restrict remote connector destinations to global unicast addresses.
            let segments = ip.segments();
            (segments[0] & 0xe000) == 0x2000
                && segments[0] != 0x2002
                && !(segments[0] == 0x2001 && (segments[1] < 0x0200 || segments[1] == 0x0db8))
                && !(segments[0] == 0x3fff && segments[1] < 0x1000)
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(value: &str) -> IpAddr {
        value.parse().unwrap()
    }

    #[test]
    fn private_exceptions_are_narrow_and_fail_closed() {
        for value in ["10.0.0.0/8", "127.0.0.1/32", "fd00::/8", "::1/128"] {
            assert!(private_network(value).is_some(), "{value}");
        }
        for value in ["0.0.0.0/0", "::/0", "169.254.0.0/16", "192.0.2.0/24", "bad"] {
            assert!(private_network(value).is_none(), "{value}");
        }
        let exceptions = vec!["10.0.0.0/8".into(), "127.0.0.1/32".into()];
        assert_eq!(
            select_address(&[ip("10.1.2.3")], &exceptions),
            Some(ip("10.1.2.3"))
        );
        assert_eq!(
            select_address(&[ip("::ffff:127.0.0.1")], &exceptions),
            Some(ip("127.0.0.1"))
        );
        assert!(select_address(&[ip("8.8.8.8"), ip("192.168.1.1")], &exceptions).is_none());
        assert!(select_address(&[ip("169.254.169.254")], &exceptions).is_none());
        assert!(select_address(&[], &exceptions).is_none());
        assert_eq!(select_address(&[ip("8.8.8.8")], &[]), Some(ip("8.8.8.8")));
    }
}
