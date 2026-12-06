//! SSDP discovery of Sonos players and their device descriptions.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use log::debug;
use socket2::{Domain, Protocol, Socket, Type};

use super::{Speaker, http_agent, strip_uuid_prefix};

const SSDP_ADDR: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const SSDP_PORT: u16 = 1900;
const SONOS_SEARCH_TARGET: &str = "urn:schemas-upnp-org:device:ZonePlayer:1";
const DESCRIPTION_TIMEOUT: Duration = Duration::from_secs(3);

pub fn build_msearch(mx: u64) -> String {
    format!(
        "M-SEARCH * HTTP/1.1\r\n\
         HOST: {SSDP_ADDR}:{SSDP_PORT}\r\n\
         MAN: \"ssdp:discover\"\r\n\
         MX: {mx}\r\n\
         ST: {SONOS_SEARCH_TARGET}\r\n\r\n"
    )
}

/// Parses an SSDP search response into upper-cased header names.
pub fn parse_response(text: &str) -> Option<HashMap<String, String>> {
    let mut lines = text.split("\r\n");
    let status = lines.next()?.trim().to_ascii_uppercase();
    if !(status.starts_with("HTTP/1.1 200") || status.starts_with("HTTP/1.0 200")) {
        return None;
    }
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_uppercase(), v.trim().to_string()))
        .collect();
    Some(headers)
}

/// Extracts address and port from a LOCATION URL such as
/// `http://192.168.1.20:1400/xml/device_description.xml`.
pub fn parse_location(location: &str) -> Option<(IpAddr, u16)> {
    let rest = match location.get(..7) {
        Some(scheme) if scheme.eq_ignore_ascii_case("http://") => &location[7..],
        _ => return None,
    };
    let authority = rest.split('/').next()?;
    if let Some(v6) = authority.strip_prefix('[') {
        let (ip, port) = v6.split_once("]:")?;
        return Some((ip.parse().ok()?, port.parse().ok()?));
    }
    let (ip, port) = authority.split_once(':')?;
    Some((IpAddr::V4(ip.parse().ok()?), port.parse().ok()?))
}

#[derive(Debug, PartialEq, Eq)]
pub struct Description {
    pub udn: String,
    pub friendly_name: String,
    pub room_name: Option<String>,
    pub model_name: Option<String>,
}

pub fn parse_device_description(xml: &str) -> Option<Description> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    // Only the root device counts. The embedded MediaServer and MediaRenderer
    // devices further down carry their own UDNs with suffixes.
    let device = doc.root_element().children().find(|n| n.has_tag_name("device"))?;
    let field = |name: &str| {
        device
            .children()
            .find(|n| n.has_tag_name(name))
            .and_then(|n| n.text())
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
    };
    Some(Description {
        udn: field("UDN")?,
        friendly_name: field("friendlyName")?,
        room_name: field("roomName"),
        model_name: field("modelName"),
    })
}

fn speaker_from(desc: Description, ip: IpAddr, port: u16) -> Option<Speaker> {
    let uuid = strip_uuid_prefix(&desc.udn).to_string();
    // Hue bridges, TVs and routers answer UPnP searches too. Only Sonos
    // players have RINCON_ ids.
    if !uuid.to_ascii_uppercase().starts_with("RINCON_") {
        return None;
    }
    Some(Speaker {
        name: desc.room_name.unwrap_or(desc.friendly_name),
        ip,
        port,
        uuid,
    })
}

/// Reads one player's description directly, for when discovery cannot see it.
pub fn lookup(ip: IpAddr, port: u16) -> Result<Speaker> {
    let url = format!("http://{}:{port}/xml/device_description.xml", super::host(ip));
    let xml = fetch(&url)?;
    let desc = parse_device_description(&xml)
        .with_context(|| format!("{ip} did not return a UPnP device description"))?;
    let udn = desc.udn.clone();
    speaker_from(desc, ip, port).with_context(|| format!("{ip} is not a Sonos player (UDN {udn})"))
}

fn fetch(url: &str) -> Result<String> {
    let mut response = http_agent(DESCRIPTION_TIMEOUT)
        .get(url)
        .call()
        .with_context(|| format!("could not reach {url}"))?;
    if !response.status().is_success() {
        bail!("{url} answered HTTP {}", response.status().as_u16());
    }
    Ok(response.body_mut().read_to_string()?)
}

/// Searches every IPv4 interface for Sonos players.
///
/// Each interface gets its own socket and receive loop. Waiting on them one
/// after another would stall on the first interface that never hears back
/// (VPNs, container bridges), which is the bug the Windows app hit.
pub fn scan(timeout: Duration) -> Result<Vec<Speaker>> {
    let message = build_msearch(timeout.as_secs().clamp(1, 5));
    let sockets: Vec<(Ipv4Addr, UdpSocket)> = candidate_interfaces()
        .into_iter()
        .filter_map(|ip| match open_socket(ip) {
            Ok(socket) => Some((ip, socket)),
            Err(e) => {
                debug!("SSDP: cannot use {ip}: {e}");
                None
            }
        })
        .collect();
    if sockets.is_empty() {
        bail!("no network interface is available for discovery");
    }

    let deadline = Instant::now() + timeout;
    let locations: Mutex<HashMap<String, (IpAddr, u16)>> = Mutex::new(HashMap::new());
    thread::scope(|scope| {
        for (ip, socket) in &sockets {
            let (message, locations) = (&message, &locations);
            scope.spawn(move || search(*ip, socket, message, deadline, locations));
        }
    });
    let locations = locations.into_inner().unwrap_or_else(|e| e.into_inner());
    debug!("SSDP: {} location(s) answered", locations.len());

    // Descriptions are fetched in parallel so one slow player cannot hold up the rest.
    let found: Mutex<Vec<Speaker>> = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for (url, &(ip, port)) in &locations {
            let found = &found;
            scope.spawn(move || match fetch(url).map(|xml| parse_device_description(&xml)) {
                Ok(Some(desc)) => {
                    if let Some(speaker) = speaker_from(desc, ip, port) {
                        found.lock().unwrap_or_else(|e| e.into_inner()).push(speaker);
                    }
                }
                Ok(None) => debug!("{url}: not a device description"),
                Err(e) => debug!("{url}: {e:#}"),
            });
        }
    });
    let mut speakers = found.into_inner().unwrap_or_else(|e| e.into_inner());
    speakers.sort_by(|a, b| a.uuid.cmp(&b.uuid));
    speakers.dedup_by(|a, b| a.uuid == b.uuid);
    Ok(speakers)
}

fn search(
    ip: Ipv4Addr,
    socket: &UdpSocket,
    message: &str,
    deadline: Instant,
    locations: &Mutex<HashMap<String, (IpAddr, u16)>>,
) {
    let target = SocketAddr::from((SSDP_ADDR, SSDP_PORT));
    // Multicast UDP gets lost now and then, so ask twice.
    for _ in 0..2 {
        if let Err(e) = socket.send_to(message.as_bytes(), target) {
            debug!("SSDP send on {ip} failed: {e}");
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }

    let mut buf = [0u8; 2048];
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let _ = socket.set_read_timeout(Some((deadline - now).min(Duration::from_millis(250))));
        match socket.recv_from(&mut buf) {
            Ok((n, from)) => {
                let text = String::from_utf8_lossy(&buf[..n]);
                let Some(location) = parse_response(&text).and_then(|h| h.get("LOCATION").cloned()) else {
                    continue;
                };
                match parse_location(&location) {
                    Some(parsed) => {
                        locations.lock().unwrap_or_else(|e| e.into_inner()).entry(location).or_insert(parsed);
                    }
                    None => debug!("SSDP: unusable LOCATION {location} from {from}"),
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => {
                debug!("SSDP receive on {ip} failed: {e}");
                break;
            }
        }
    }
}

fn candidate_interfaces() -> Vec<Ipv4Addr> {
    let mut ips: Vec<Ipv4Addr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|iface| !iface.is_loopback())
        .filter_map(|iface| match iface.ip() {
            IpAddr::V4(v4) if !v4.is_link_local() => Some(v4),
            _ => None,
        })
        .collect();
    ips.sort();
    ips.dedup();
    if ips.is_empty() {
        ips.push(Ipv4Addr::UNSPECIFIED);
    }
    ips
}

fn open_socket(ip: Ipv4Addr) -> std::io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.bind(&SocketAddr::from((ip, 0)).into())?;
    if !ip.is_unspecified() {
        // Without this Linux sends every search out of the default-route interface.
        socket.set_multicast_if_v4(&ip)?;
    }
    socket.set_multicast_ttl_v4(2)?;
    Ok(socket.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    #[test]
    fn msearch_asks_for_zone_players() {
        let msg = build_msearch(2);
        assert!(msg.starts_with("M-SEARCH * HTTP/1.1\r\n"));
        assert!(msg.contains("HOST: 239.255.255.250:1900\r\n"));
        assert!(msg.contains("MAN: \"ssdp:discover\"\r\n"));
        assert!(msg.contains("ST: urn:schemas-upnp-org:device:ZonePlayer:1\r\n"));
        assert!(msg.ends_with("\r\n\r\n"));
    }

    #[test]
    fn parses_a_search_response() {
        let text = "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age = 1800\r\n\
                    location: http://192.168.1.20:1400/xml/device_description.xml\r\n\
                    ST: urn:schemas-upnp-org:device:ZonePlayer:1\r\n\r\n";
        let headers = parse_response(text).unwrap();
        assert_eq!(headers["LOCATION"], "http://192.168.1.20:1400/xml/device_description.xml");
        assert!(parse_response("NOTIFY * HTTP/1.1\r\n\r\n").is_none());
    }

    #[test]
    fn parses_locations() {
        assert_eq!(
            parse_location("http://192.168.1.20:1400/xml/device_description.xml"),
            Some((IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)), 1400))
        );
        assert_eq!(
            parse_location("HTTP://[fe80::1]:1400/xml"),
            Some((IpAddr::V6("fe80::1".parse::<Ipv6Addr>().unwrap()), 1400))
        );
        assert_eq!(parse_location("http://192.168.1.20/xml"), None);
        assert_eq!(parse_location("https://192.168.1.20:1400/"), None);
        assert_eq!(parse_location("http://speaker.local:1400/"), None);
    }

    const DESCRIPTION: &str = r#"<?xml version="1.0" encoding="utf-8" ?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <specVersion><major>1</major><minor>0</minor></specVersion>
  <device>
    <deviceType>urn:schemas-upnp-org:device:ZonePlayer:1</deviceType>
    <friendlyName>192.168.1.20 - Sonos One - RINCON_ABC01400</friendlyName>
    <modelName>Sonos One</modelName>
    <UDN>uuid:RINCON_ABC01400</UDN>
    <roomName>Living Room</roomName>
    <deviceList>
      <device>
        <deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>
        <friendlyName>Living Room - Sonos One Media Renderer</friendlyName>
        <UDN>uuid:RINCON_ABC01400_MR</UDN>
      </device>
    </deviceList>
  </device>
</root>"#;

    #[test]
    fn description_uses_the_root_device() {
        let desc = parse_device_description(DESCRIPTION).unwrap();
        assert_eq!(desc.udn, "uuid:RINCON_ABC01400");
        assert_eq!(desc.room_name.as_deref(), Some("Living Room"));
        assert_eq!(desc.model_name.as_deref(), Some("Sonos One"));

        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20));
        let speaker = speaker_from(desc, ip, 1400).unwrap();
        assert_eq!(speaker.name, "Living Room");
        assert_eq!(speaker.uuid, "RINCON_ABC01400");
    }

    #[test]
    fn non_sonos_devices_are_rejected() {
        let desc = Description {
            udn: "uuid:2f402f80-da50-11e1-9b23-001788abcdef".into(),
            friendly_name: "Philips hue".into(),
            room_name: None,
            model_name: None,
        };
        assert!(speaker_from(desc, IpAddr::V4(Ipv4Addr::LOCALHOST), 80).is_none());
    }
}
