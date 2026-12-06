//! A scripted stand-in for a Sonos player's HTTP control endpoint.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::sync::{Arc, Mutex};
use std::thread;

use super::Speaker;

#[derive(Clone, Debug)]
pub struct Recorded {
    pub request_line: String,
    pub soap_action: Option<String>,
    pub body: String,
}

pub struct MockSonos {
    pub speaker: Speaker,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

impl MockSonos {
    /// Answers one connection per scripted `(status, body)` pair, in order.
    pub fn start(script: Vec<(u16, String)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        thread::spawn(move || {
            for (status, body) in script {
                let Ok((stream, _)) = listener.accept() else { return };
                let mut reader = BufReader::new(stream);
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let mut soap_action = None;
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        match name.trim().to_ascii_lowercase().as_str() {
                            "content-length" => length = value.trim().parse().unwrap(),
                            "soapaction" => soap_action = Some(value.trim().to_string()),
                            _ => {}
                        }
                    }
                }
                let mut payload = vec![0; length];
                reader.read_exact(&mut payload).unwrap();
                log.lock().unwrap().push(Recorded {
                    request_line: request_line.trim_end().to_string(),
                    soap_action,
                    body: String::from_utf8(payload).unwrap(),
                });

                let reason = if status == 200 { "OK" } else { "Internal Server Error" };
                let mut stream = reader.into_inner();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: text/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        MockSonos {
            speaker: Speaker {
                name: "Mock".into(),
                ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port,
                uuid: "RINCON_MOCK01400".into(),
            },
            requests,
        }
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }
}
