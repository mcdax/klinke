//! Just enough HTTP for the control panel: one request per connection, with
//! a body of limited size, answered with `Connection: close`.

use std::io::{self, ErrorKind, Read, Write};

use serde_json::{Value, json};

const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 256 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

pub fn read_request(stream: &mut impl Read) -> io::Result<Request> {
    let mut data = Vec::with_capacity(2048);
    let mut buf = [0u8; 2048];
    let head_end = loop {
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break end;
        }
        if data.len() > MAX_HEAD {
            return Err(invalid("request header too large"));
        }
        let n = stream.read(&mut buf)?;
        if n == 0 {
            return Err(io::Error::new(ErrorKind::UnexpectedEof, "connection closed before the request"));
        }
        data.extend_from_slice(&buf[..n]);
    };
    let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap_or_default().split_whitespace();
    let method = request_line.next().ok_or_else(|| invalid("no method"))?.to_string();
    let path = request_line.next().ok_or_else(|| invalid("no path"))?.to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_string(), v.trim().to_string()))
        .collect();

    let length = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("Content-Length"))
        .map(|(_, v)| v.parse::<usize>().map_err(|_| invalid("bad Content-Length")))
        .transpose()?
        .unwrap_or(0);
    if length > MAX_BODY {
        return Err(invalid("request body too large"));
    }
    let mut body = data[head_end + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            return Err(io::Error::new(ErrorKind::UnexpectedEof, "connection closed inside the request"));
        }
        body.extend_from_slice(&buf[..n]);
    }
    body.truncate(length);
    Ok(Request { method, path, headers, body })
}

pub struct Response {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
}

impl Response {
    pub fn with_type(status: u16, content_type: &'static str, body: Vec<u8>) -> Self {
        Response { status, content_type, body }
    }

    pub fn html(page: &str) -> Self {
        Self::with_type(200, "text/html; charset=utf-8", page.as_bytes().to_vec())
    }

    pub fn json(status: u16, value: &Value) -> Self {
        Self::with_type(status, "application/json", value.to_string().into_bytes())
    }

    pub fn error(status: u16, message: &str) -> Self {
        Self::json(status, &json!({ "error": message }))
    }

    pub fn write_to(&self, stream: &mut impl Write) -> io::Result<()> {
        let reason = match self.status {
            200 => "OK",
            400 => "Bad Request",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            415 => "Unsupported Media Type",
            _ => "Error",
        };
        // The page is one file with its style and script inline, and talks
        // to nobody but this server.
        let head = format!(
            "HTTP/1.1 {} {reason}\r\n\
             Content-Type: {}\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\
             Cache-Control: no-store\r\n\
             X-Content-Type-Options: nosniff\r\n\
             X-Frame-Options: DENY\r\n\
             Referrer-Policy: no-referrer\r\n\
             Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; \
             connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'\r\n\r\n",
            self.status,
            self.content_type,
            self.body.len()
        );
        stream.write_all(head.as_bytes())?;
        stream.write_all(&self.body)?;
        stream.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hands the request over in small pieces, as a network would.
    struct Pieces<'a>(&'a [u8]);

    impl Read for Pieces<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.0.len().min(7).min(buf.len());
            buf[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }

    #[test]
    fn reads_a_request_with_its_body() {
        let raw = b"POST /api/room HTTP/1.1\r\nHost: 127.0.0.1:8008\r\ncontent-length: 14\r\n\r\n{\"room\":\"Bad\"}extra";
        let request = read_request(&mut Pieces(raw)).unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/api/room");
        assert_eq!(request.header("host"), Some("127.0.0.1:8008"));
        assert_eq!(request.body, b"{\"room\":\"Bad\"}");
    }

    #[test]
    fn refuses_what_is_too_large_or_cut_off() {
        let huge = format!("POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n", MAX_BODY + 1);
        assert!(read_request(&mut Pieces(huge.as_bytes())).is_err());
        assert!(read_request(&mut Pieces(b"POST / HTTP/1.1\r\nContent-Length: 10\r\n\r\nabc")).is_err());
        assert!(read_request(&mut Pieces(b"GET / HTTP/1.1\r\nHost: x")).is_err());
        let endless = vec![b'a'; MAX_HEAD + 4096];
        assert!(read_request(&mut Pieces(&endless)).is_err());
    }

    #[test]
    fn answers_carry_their_length_and_no_caching() {
        let mut out = Vec::new();
        Response::error(404, "not found").write_to(&mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 404 Not Found\r\n"), "{text}");
        assert!(text.contains("Content-Length: 21\r\n"), "{text}");
        assert!(text.contains("Cache-Control: no-store\r\n"));
        assert!(text.ends_with("\r\n\r\n{\"error\":\"not found\"}"));
    }
}
