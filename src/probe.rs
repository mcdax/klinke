//! Checks whether the network to a speaker could carry a stream, with pings.
//!
//! A Sonos takes no data it did not ask for (a POST to its port 1400 is
//! refused at once), but it answers pings. Large pings at a little more than
//! the stream's rate, for a few seconds, cross the network both ways; if
//! nearly all come back in good time, the stream fits. It is a hint, not a
//! promise: the fallback watches the real stream anyway.
//!
//! Linux lets ordinary users send pings through "ping sockets" when
//! `net.ipv4.ping_group_range` includes them, which is the default on most
//! distributions. Where it does not, `run` fails and the caller goes without.

use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::thread;
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};

/// Bytes of ICMP per ping, header included. With the IP header that is a
/// little under one Ethernet frame.
const PING_BYTES: usize = 1400;
/// Pings are sent this much faster than the stream needs.
const HEADROOM: f64 = 1.25;
/// A ping that takes longer than this would have made the speaker wait.
pub const LATE: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Probe {
    pub sent: u32,
    pub answered: u32,
    /// Answered, but later than `LATE`.
    pub late: u32,
}

impl Probe {
    /// At most 2 % lost or late.
    pub fn passed(&self) -> bool {
        self.sent > 0 && (self.sent - self.answered + self.late) * 50 <= self.sent
    }
}

/// Pings `ip` for `duration` at the rate a stream of `bytes_per_second`
/// needs, with some headroom, and counts the answers.
pub fn run(ip: IpAddr, bytes_per_second: u64, duration: Duration) -> io::Result<Probe> {
    let IpAddr::V4(_) = ip else {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "only IPv4 speakers can be checked"));
    };
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::ICMPV4))?;
    socket.connect(&SocketAddr::new(ip, 0).into())?;
    socket.set_read_timeout(Some(Duration::from_millis(200)))?;
    let mut receiver = socket.try_clone()?;

    let per_second = (bytes_per_second as f64 * HEADROOM / PING_BYTES as f64).max(1.0);
    let interval = Duration::from_secs_f64(1.0 / per_second);
    let start = Instant::now();
    let listen_until = start + duration + Duration::from_secs(1);
    let listener = thread::Builder::new().name("probe".into()).spawn(move || {
        let (mut answered, mut late) = (0u32, 0u32);
        let mut buffer = [0u8; PING_BYTES + 64];
        while Instant::now() < listen_until {
            match receiver.read(&mut buffer) {
                // Ping sockets hand over the ICMP message without the IP header.
                Ok(n) if n >= 16 && buffer[0] == 0 => {
                    let stamp = u64::from_be_bytes(buffer[8..16].try_into().unwrap());
                    let rtt = start.elapsed().saturating_sub(Duration::from_micros(stamp));
                    answered += 1;
                    if rtt > LATE {
                        late += 1;
                    }
                }
                Ok(_) => {}
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
                Err(_) => break,
            }
        }
        (answered, late)
    })?;

    let mut sent = 0u32;
    let mut socket = socket;
    while start.elapsed() < duration {
        let packet = echo_request(sent as u16, start.elapsed());
        // A full send queue is a result too: it counts as lost.
        if socket.write(&packet).is_ok() {
            sent += 1;
        }
        let next = interval * (sent + 1);
        if let Some(wait) = next.checked_sub(start.elapsed()) {
            thread::sleep(wait);
        }
    }
    let (answered, late) = listener.join().unwrap_or((0, 0));
    Ok(Probe { sent, answered: answered.min(sent), late })
}

/// An ICMP echo request carrying the time it was sent. The kernel fills in
/// the identifier of a ping socket.
fn echo_request(sequence: u16, sent_at: Duration) -> Vec<u8> {
    let mut packet = vec![0u8; PING_BYTES];
    packet[0] = 8; // echo request
    packet[6..8].copy_from_slice(&sequence.to_be_bytes());
    packet[8..16].copy_from_slice(&(sent_at.as_micros() as u64).to_be_bytes());
    let sum = checksum(&packet);
    packet[2..4].copy_from_slice(&sum.to_be_bytes());
    packet
}

fn checksum(data: &[u8]) -> u16 {
    let mut sum = data.chunks(2).map(|pair| u32::from(u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)]))).sum::<u32>();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_with_at_most_two_percent_lost_or_late() {
        assert!(Probe { sent: 100, answered: 100, late: 0 }.passed());
        assert!(Probe { sent: 100, answered: 99, late: 1 }.passed());
        assert!(!Probe { sent: 100, answered: 97, late: 0 }.passed());
        assert!(!Probe { sent: 100, answered: 100, late: 3 }.passed());
        assert!(!Probe::default().passed(), "nothing sent proves nothing");
    }

    #[test]
    fn echo_requests_carry_a_valid_checksum() {
        let packet = echo_request(7, Duration::from_micros(1234));
        assert_eq!((packet[0], packet.len()), (8, PING_BYTES));
        assert_eq!(checksum(&packet), 0, "a correct checksum sums to zero");
        assert_eq!(u64::from_be_bytes(packet[8..16].try_into().unwrap()), 1234);
    }

    /// `KLINKE_PROBE_IP=192.168.1.20 cargo test real_speaker -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a speaker on the network"]
    fn a_real_speaker() {
        let ip = std::env::var("KLINKE_PROBE_IP").expect("KLINKE_PROBE_IP").parse().unwrap();
        let wav = crate::format::Encoding::of(crate::format::Format::Wav);
        let probe = run(ip, wav.bytes_per_second(), Duration::from_secs(3)).unwrap();
        println!("{probe:?} passed={}", probe.passed());
    }

    #[test]
    fn the_local_machine_answers_when_pings_are_allowed() {
        // Ping sockets may be off on the machine running the tests.
        let Ok(probe) = run(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 50_000, Duration::from_millis(300)) else {
            return;
        };
        assert!(probe.sent > 5, "{probe:?}");
        assert!(probe.passed(), "{probe:?}");
    }
}
