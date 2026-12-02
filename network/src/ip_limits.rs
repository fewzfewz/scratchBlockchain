//! Inbound connection caps per IP address and per subnet.
//!
//! libp2p's connection limits are global and per peer id, and a peer id is
//! free to create, so one host could fill all inbound slots. These caps
//! bound how many inbound connections one IP (and one /24 or /48 subnet)
//! may hold. Loopback is exempt (local devnets).

use std::collections::HashMap;
use std::net::IpAddr;

pub const MAX_INBOUND_PER_IP: usize = 4;
pub const MAX_INBOUND_PER_SUBNET: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Subnet {
    V4([u8; 3]),
    V6([u8; 6]),
}

fn subnet(ip: &IpAddr) -> Subnet {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            Subnet::V4([o[0], o[1], o[2]])
        }
        IpAddr::V6(v6) => {
            let o = v6.octets();
            Subnet::V6([o[0], o[1], o[2], o[3], o[4], o[5]])
        }
    }
}

#[derive(Debug)]
pub struct IpLimits {
    per_ip: HashMap<IpAddr, usize>,
    per_subnet: HashMap<Subnet, usize>,
    max_per_ip: usize,
    max_per_subnet: usize,
}

impl Default for IpLimits {
    fn default() -> Self {
        Self::new(MAX_INBOUND_PER_IP, MAX_INBOUND_PER_SUBNET)
    }
}

impl IpLimits {
    pub fn new(max_per_ip: usize, max_per_subnet: usize) -> Self {
        Self {
            per_ip: HashMap::new(),
            per_subnet: HashMap::new(),
            max_per_ip,
            max_per_subnet,
        }
    }

    /// Count a new inbound connection from `ip`; false (and nothing counted)
    /// if it would exceed a cap.
    pub fn try_add(&mut self, ip: IpAddr) -> bool {
        if ip.is_loopback() {
            return true;
        }
        let net = subnet(&ip);
        if self.per_ip.get(&ip).copied().unwrap_or(0) >= self.max_per_ip
            || self.per_subnet.get(&net).copied().unwrap_or(0) >= self.max_per_subnet
        {
            return false;
        }
        *self.per_ip.entry(ip).or_default() += 1;
        *self.per_subnet.entry(net).or_default() += 1;
        true
    }

    /// Forget a connection previously counted by `try_add`.
    pub fn remove(&mut self, ip: IpAddr) {
        if ip.is_loopback() {
            return;
        }
        let net = subnet(&ip);
        if let Some(n) = self.per_ip.get_mut(&ip) {
            *n -= 1;
            if *n == 0 {
                self.per_ip.remove(&ip);
            }
        }
        if let Some(n) = self.per_subnet.get_mut(&net) {
            *n -= 1;
            if *n == 0 {
                self.per_subnet.remove(&net);
            }
        }
    }
}

/// The IP of a multiaddr (`/ip4/…` or `/ip6/…`), if it has one.
pub fn ip_of(addr: &libp2p::Multiaddr) -> Option<IpAddr> {
    use libp2p::multiaddr::Protocol;
    addr.iter().find_map(|p| match p {
        Protocol::Ip4(ip) => Some(IpAddr::V4(ip)),
        Protocol::Ip6(ip) => Some(IpAddr::V6(ip)),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_per_ip_and_subnet() {
        let mut l = IpLimits::new(2, 3);
        let a: IpAddr = "10.0.0.1".parse().unwrap();
        let b: IpAddr = "10.0.0.2".parse().unwrap();
        let c: IpAddr = "10.0.1.1".parse().unwrap();
        assert!(l.try_add(a));
        assert!(l.try_add(a));
        assert!(!l.try_add(a), "per-IP cap");
        assert!(l.try_add(b));
        assert!(!l.try_add(b), "per-subnet cap");
        assert!(l.try_add(c), "another subnet");
        l.remove(a);
        assert!(l.try_add(b));
        // Loopback is never limited.
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        for _ in 0..10 {
            assert!(l.try_add(lo));
        }
    }

    #[test]
    fn ip_from_multiaddr() {
        let addr: libp2p::Multiaddr = "/ip4/1.2.3.4/tcp/30333".parse().unwrap();
        assert_eq!(ip_of(&addr), Some("1.2.3.4".parse().unwrap()));
    }
}
