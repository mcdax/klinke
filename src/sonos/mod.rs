//! Sonos discovery and control over UPnP.

pub mod control;
pub mod ssdp;
pub mod topology;

#[cfg(test)]
pub(crate) mod mock;

use std::net::IpAddr;
use std::time::Duration;

/// One Sonos player we can talk to over HTTP (port 1400 on real hardware).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Speaker {
    /// Room name when known, otherwise the device's friendly name.
    pub name: String,
    pub ip: IpAddr,
    pub port: u16,
    /// Player id without the `uuid:` prefix, e.g. `RINCON_000E58123456A01400`.
    pub uuid: String,
}

impl Speaker {
    pub fn url(&self, path: &str) -> String {
        format!("http://{}:{}{}", host(self.ip), self.port, path)
    }
}

/// Formats an address for the authority part of a URL (IPv6 needs brackets).
pub fn host(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    }
}

pub fn strip_uuid_prefix(udn: &str) -> &str {
    match udn.get(..5) {
        Some(prefix) if prefix.eq_ignore_ascii_case("uuid:") => &udn[5..],
        _ => udn,
    }
}

/// An HTTP client that reports error statuses as responses, so the caller
/// can read the UPnP fault in the body.
pub(crate) fn http_agent(timeout: Duration) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .build();
    ureq::Agent::new_with_config(config)
}

/// Text of the first element with this local name, entity-decoded.
pub(crate) fn element_text(xml: &str, local_name: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    doc.descendants()
        .find(|n| n.has_tag_name(local_name))
        .and_then(|n| n.text())
        .map(|t| t.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn hosts_are_bracketed_for_ipv6() {
        assert_eq!(host(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2))), "10.0.0.2");
        assert_eq!(host(IpAddr::V6(Ipv6Addr::LOCALHOST)), "[::1]");
    }

    #[test]
    fn uuid_prefix_is_removed_case_insensitively() {
        assert_eq!(strip_uuid_prefix("uuid:RINCON_1"), "RINCON_1");
        assert_eq!(strip_uuid_prefix("UUID:RINCON_1"), "RINCON_1");
        assert_eq!(strip_uuid_prefix("RINCON_1"), "RINCON_1");
        assert_eq!(strip_uuid_prefix("ü"), "ü");
    }

    #[test]
    fn element_text_decodes_entities() {
        let xml = "<a><b>x&amp;y</b></a>";
        assert_eq!(element_text(xml, "b").as_deref(), Some("x&y"));
        assert_eq!(element_text(xml, "c"), None);
    }
}
