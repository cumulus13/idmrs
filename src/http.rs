// File        : idmrs/src/http.rs
// Author      : Hadi Cahyadi <cumulus13@gmail.com>
// Description : The small HTTP/1.1 subset the agent server needs (std only):
//               request head parsing with limits, keep-alive, responses.

use std::io::{self, BufRead, Read, Write};
use std::net::TcpStream;

const MAX_HEAD: u64 = 64 * 1024;
const MAX_HEADERS: usize = 100;

pub(crate) struct Head {
    pub method: String,
    pub target: String,
    pub version: String,
    headers: Vec<(String, String)>,
}

impl Head {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn keep_alive(&self) -> bool {
        let conn = self.header("Connection").unwrap_or("").to_ascii_lowercase();
        if self.version == "HTTP/1.1" {
            !conn.contains("close")
        } else {
            conn.contains("keep-alive")
        }
    }

    pub fn has_body(&self) -> bool {
        self.header("Transfer-Encoding").is_some() || self.header("Content-Length").is_some_and(|v| v.trim() != "0")
    }

    /// Path without query/fragment (also accepts the absolute-form target).
    pub fn path(&self) -> &str {
        let mut t = self.target.as_str();
        if let Some((_, rest)) = t.split_once("://") {
            t = rest.find('/').map_or("/", |i| &rest[i..]);
        }
        t.split(['?', '#']).next().unwrap_or("/")
    }
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

/// Ok(None) = the peer closed the connection between requests.
pub(crate) fn read_head(reader: &mut impl BufRead) -> io::Result<Option<Head>> {
    let mut limited = reader.take(MAX_HEAD);
    let mut line = |first: bool| -> io::Result<Option<String>> {
        let mut buf = Vec::new();
        if limited.read_until(b'\n', &mut buf)? == 0 && first {
            return Ok(None);
        }
        if buf.pop() != Some(b'\n') {
            return Err(bad("truncated or oversized request head"));
        }
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
        Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
    };
    let Some(request) = line(true)? else { return Ok(None) };
    let mut parts = request.split_whitespace();
    let (Some(method), Some(target), Some(version), None) = (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(bad("bad request line"));
    };
    let mut head = Head { method: method.into(), target: target.into(), version: version.into(), headers: Vec::new() };
    loop {
        let l = line(false)?.unwrap_or_default();
        if l.is_empty() {
            return Ok(Some(head));
        }
        if head.headers.len() == MAX_HEADERS {
            return Err(bad("too many headers"));
        }
        let (k, v) = l.split_once(':').ok_or_else(|| bad("bad header"))?;
        head.headers.push((k.trim().to_string(), v.trim().to_string()));
    }
}

pub(crate) struct Response {
    pub code: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
    pub html: bool,
    pub headers: Vec<(&'static str, String)>,
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        409 => "Conflict",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        404 => "Not Found",
        411 => "Length Required",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
                   img-src data:; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

impl Response {
    pub fn write(&self, stream: &mut TcpStream, keep_alive: bool) -> io::Result<()> {
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nServer: idmrs-agent\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
             Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: {}\r\n",
            self.code,
            reason(self.code),
            self.content_type,
            self.body.len(),
            if keep_alive { "keep-alive" } else { "close" },
        );
        if self.html {
            head.push_str("X-Frame-Options: DENY\r\nContent-Security-Policy: ");
            head.push_str(CSP);
            head.push_str("\r\n");
        }
        for (k, v) in &self.headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        let mut out = head.into_bytes();
        out.extend_from_slice(&self.body);
        stream.write_all(&out)?;
        stream.flush()
    }
}
