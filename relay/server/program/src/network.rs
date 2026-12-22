//! [`Network`]: an address and its prefix length, such as `10.0.0.0/8`, for the proxies the
//! program trusts; and [`address_block`], the addresses that a limit per address counts as one.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use cairndb_relay::address_key;

/// The block of addresses `address` counts under in a limit per address: an IPv6 address by its
/// first `prefix` bits, at most 64, an IPv4 address (also one written as IPv6) whole.
pub(crate) fn address_block(address: IpAddr, prefix: u32) -> IpAddr {
    match address_key(address) {
        IpAddr::V6(v6) => {
            let mask = u128::MAX.checked_shl(128 - prefix).unwrap_or(0);
            IpAddr::V6(Ipv6Addr::from(u128::from(v6) & mask))
        }
        v4 @ IpAddr::V4(_) => v4,
    }
}

/// An address and how many of its leading bits a network shares, such as `10.0.0.0/8`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Network {
    address: IpAddr,
    bits: u8,
}

impl Network {
    /// Whether `address` is in the network. An IPv4 address written as IPv6 counts as IPv4.
    #[must_use]
    pub(crate) fn contains(&self, address: IpAddr) -> bool {
        let address = match address {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(address, IpAddr::V4),
            IpAddr::V4(_) => address,
        };
        match (self.address, address) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = u32::MAX.checked_shl(32 - u32::from(self.bits)).unwrap_or(0);
                u32::from(net) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.bits))
                    .unwrap_or(0);
                u128::from(net) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }

    /// `10.0.0.0/8`, `fd00::/8`, or one address alone.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let (address, bits) = match text.split_once('/') {
            Some((address, bits)) => (address.parse().ok()?, Some(bits.parse().ok()?)),
            None => (text.parse().ok()?, None),
        };
        let most = if matches!(address, IpAddr::V4(_)) {
            32
        } else {
            128
        };
        let bits: u8 = bits.unwrap_or(most);
        if bits > most {
            return None;
        }
        // An IPv4 network written as IPv6 is matched as IPv4, as peers are.
        if let IpAddr::V6(v6) = address
            && let Some(v4) = v6.to_ipv4_mapped()
        {
            return bits.checked_sub(96).map(|bits| Self {
                address: IpAddr::V4(v4),
                bits,
            });
        }
        Some(Self { address, bits })
    }

    /// Whether every address is in it.
    pub(crate) fn is_everything(&self) -> bool {
        self.bits == 0
    }

    /// Whether it holds only loopback addresses.
    pub(crate) fn is_loopback(&self) -> bool {
        match self.address {
            IpAddr::V4(v4) => v4.is_loopback() && self.bits >= 8,
            IpAddr::V6(v6) => v6.is_loopback() && self.bits == 128,
        }
    }
}

/// This host's own addresses: the proxies trusted unless the operator names others.
pub(crate) const LOOPBACK: [Network; 2] = [
    Network {
        address: IpAddr::V4(Ipv4Addr::LOCALHOST),
        bits: 8,
    },
    Network {
        address: IpAddr::V6(Ipv6Addr::LOCALHOST),
        bits: 128,
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn networks_match_by_their_prefix() {
        let network = |text: &str| Network::parse(text).unwrap();
        let has = |net: &str, ip: &str| network(net).contains(ip.parse().unwrap());
        assert!(has("10.0.0.0/8", "10.200.3.4"));
        assert!(has("10.0.0.0/8", "::ffff:10.1.1.1"), "IPv4 written as IPv6");
        assert!(
            has("::ffff:10.0.0.0/104", "10.9.9.9"),
            "a network written as IPv6"
        );
        assert!(has("2001:db8::/32", "2001:db8:ffff::1"));
        assert!(has("192.0.2.7", "192.0.2.7"));
        assert!(!has("192.0.2.7", "192.0.2.8"));
        assert!(has("0.0.0.0/0", "203.0.113.9"));
        assert!(!has("10.0.0.0/8", "2001:db8::1"));
        assert!(Network::parse("10.0.0.0/33").is_none());
        assert!(Network::parse("::ffff:10.0.0.0/64").is_none());
        assert!(Network::parse("proxy.example.org").is_none());
    }
}
