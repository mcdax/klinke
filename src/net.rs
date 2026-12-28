//! Small helpers for picking local addresses.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};

use anyhow::{Context, Result};

/// The local address the kernel would use to reach `target`.
///
/// Connecting a UDP socket sends nothing; it only consults the routing table,
/// which is exactly the interface the speaker will see us on. The stream
/// server binds to this address instead of all interfaces.
pub fn local_ip_for(target: IpAddr) -> Result<IpAddr> {
    let any: IpAddr = if target.is_ipv6() {
        Ipv6Addr::UNSPECIFIED.into()
    } else {
        Ipv4Addr::UNSPECIFIED.into()
    };
    let socket = UdpSocket::bind((any, 0)).context("could not open a UDP socket")?;
    socket
        .connect((target, 1400))
        .with_context(|| format!("no network route to {target}"))?;
    Ok(socket.local_addr()?.ip())
}

/// The address of the interface that holds the default route, used to print
/// a reachable URL when the server listens on all interfaces.
pub fn primary_ip() -> Option<IpAddr> {
    // TEST-NET-1: never routed anywhere, but it selects the default route.
    local_ip_for(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))).ok()
}

/// This PC's IPv4 addresses with their interfaces, without loopback and
/// link-local ones, for choosing where the speakers fetch from.
pub fn local_addresses() -> Vec<(String, Ipv4Addr)> {
    let mut addresses: Vec<(String, Ipv4Addr)> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|interface| !interface.is_loopback())
        .filter_map(|interface| match interface.ip() {
            IpAddr::V4(v4) if !v4.is_link_local() => Some((interface.name, v4)),
            _ => None,
        })
        .collect();
    addresses.sort();
    addresses.dedup();
    addresses
}

pub fn is_wireless(interface: &str) -> bool {
    std::path::Path::new("/sys/class/net").join(interface).join("wireless").exists()
}

pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "Linux".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_routes_through_loopback() {
        let ip = local_ip_for(IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap();
        assert!(ip.is_loopback(), "{ip}");
    }
}
