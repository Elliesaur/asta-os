//! A minimal HTTP/1.1 client for plain HTTP to keyproxy.
//!
//! Only what the agent needs: one request per connection (`Connection:
//! close`), and response bodies sent with `Content-Length`, chunked transfer
//! encoding, or delimited by the connection closing. Bodies are handed to a
//! callback as they arrive, so streamed replies print immediately.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Send one request to `addr` ("host:port") and stream the body to `on_body`.
pub fn request(
    addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    timeout: Duration,
    mut on_body: impl FnMut(&[u8]),
) -> Result<Response, String> {
    let target = addr
        .to_socket_addrs()
        .map_err(|e| format!("resolve {}: {}", addr, e))?
        .next()
        .ok_or_else(|| format!("{} has no address", addr))?;
    let mut stream = TcpStream::connect_timeout(&target, timeout).map_err(|e| format!("connect {}: {}", addr, e))?;
    stream.set_read_timeout(Some(timeout)).map_err(|e| format!("set timeout: {}", e))?;
    stream.set_write_timeout(Some(timeout)).map_err(|e| format!("set timeout: {}", e))?;

    let host = addr.split(':').next().unwrap_or(addr);
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\n",
        method,
        path,
        host,
        body.len()
    );
    for (k, v) in headers {
        if k.contains(['\r', '\n']) || v.contains(['\r', '\n']) {
            return Err("header contains a line break".into());
        }
        head.push_str(&format!("{}: {}\r\n", k, v));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).map_err(|e| format!("send: {}", e))?;
    stream.write_all(body).map_err(|e| format!("send: {}", e))?;

    let mut reader = BufReader::new(stream);
    let status_line = read_line_limited(&mut reader, "status line")?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("bad status line: {:?}", status_line.trim_end()))?;

    let mut resp = Response { status, headers: Vec::new() };
    loop {
        let line = read_line_limited(&mut reader, "header")?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if resp.headers.len() >= MAX_HEADERS {
            return Err("too many response headers".into());
        }
        if let Some((k, v)) = line.split_once(':') {
            resp.headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }

    let chunked = resp
        .header("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);
    // A Content-Length that is present but not a number is an error, never
    // "no length": guessing where a body ends is how responses get confused.
    let length: Option<usize> = match resp.header("content-length") {
        None => None,
        Some(v) => Some(v.trim().parse().map_err(|e| format!("bad Content-Length {:?}: {}", v, e))?),
    };
    if chunked && length.is_some() {
        return Err("response has both Content-Length and chunked encoding".into());
    }

    if chunked {
        loop {
            let size_line = read_line_limited(&mut reader, "chunk size")?;
            let size_hex = size_line.trim().split(';').next().unwrap_or("");
            let size = usize::from_str_radix(size_hex, 16)
                .map_err(|e| format!("bad chunk size {:?}: {}", size_line.trim(), e))?;
            if size > MAX_CHUNK {
                return Err(format!("chunk of {} bytes is too big", size));
            }
            if size == 0 {
                break;
            }
            let mut buf = vec![0u8; size];
            reader.read_exact(&mut buf).map_err(|e| format!("read chunk: {}", e))?;
            on_body(&buf);
            let crlf = read_line_limited(&mut reader, "chunk end")?;
            if !crlf.trim_end_matches(['\r', '\n']).is_empty() {
                return Err("chunk not followed by CRLF".into());
            }
        }
    } else {
        let mut remaining = length;
        let mut buf = [0u8; 16 * 1024];
        loop {
            let want = match remaining {
                Some(0) => break,
                Some(n) => n.min(buf.len()),
                None => buf.len(),
            };
            let slot = buf.get_mut(..want).ok_or("read buffer too small")?;
            let n = reader.read(slot).map_err(|e| format!("read body: {}", e))?;
            if n == 0 {
                break;
            }
            on_body(buf.get(..n).ok_or("read past the buffer")?);
            if let Some(r) = remaining.as_mut() {
                *r = r.checked_sub(n).ok_or("read more than Content-Length")?;
            }
        }
    }
    Ok(resp)
}

const MAX_LINE: u64 = 8 * 1024;
const MAX_HEADERS: usize = 100;
const MAX_CHUNK: usize = 16 * 1024 * 1024;

/// Read one line of at most MAX_LINE bytes, so a misbehaving peer can't make
/// us buffer without end.
fn read_line_limited(reader: &mut BufReader<TcpStream>, what: &str) -> Result<String, String> {
    let mut line = String::new();
    let n = reader.by_ref().take(MAX_LINE).read_line(&mut line).map_err(|e| format!("read {}: {}", what, e))?;
    if n == 0 {
        return Err(format!("connection closed before the {}", what));
    }
    if !line.ends_with('\n') {
        return Err(format!("{} too long or cut off", what));
    }
    Ok(line)
}

/// Convenience wrapper that collects the whole body.
pub fn request_full(
    addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    timeout: Duration,
) -> Result<(Response, Vec<u8>), String> {
    const MAX_FULL_BODY: usize = 4 * 1024 * 1024;
    let mut out = Vec::new();
    let mut too_big = false;
    let resp = request(addr, method, path, headers, body, timeout, |b| {
        if out.len().saturating_add(b.len()) > MAX_FULL_BODY {
            too_big = true;
        } else {
            out.extend_from_slice(b);
        }
    })?;
    if too_big {
        return Err(format!("response body over {} bytes", MAX_FULL_BODY));
    }
    Ok((resp, out))
}
