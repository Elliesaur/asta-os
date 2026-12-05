//! The Wayland wire format, for Asta's compositor and its apps.
//!
//! A message is: object id (u32), then size << 16 | opcode (u32), then the
//! arguments, each padded to 4 bytes. File descriptors travel next to the
//! bytes (SCM_RIGHTS), in the order the arguments name them.
//!
//! Everything read from a peer is bounds-checked: a short or malformed
//! message is an error, never a panic.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;

/// Largest message we accept or send (the protocol allows 4096 bytes).
pub const MAX_MESSAGE: usize = 4096;

#[derive(Debug)]
pub enum WireError {
    Truncated,
    BadString,
    MissingFd,
    TooBig,
    Io(String),
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WireError::Truncated => write!(f, "message ends early"),
            WireError::BadString => write!(f, "bad string"),
            WireError::MissingFd => write!(f, "file descriptor missing"),
            WireError::TooBig => write!(f, "message too big"),
            WireError::Io(e) => write!(f, "{}", e),
        }
    }
}

impl std::error::Error for WireError {}

/// Fixed-point 24.8 numbers, as Wayland sends coordinates.
pub fn to_fixed(v: f64) -> i32 {
    let scaled = (v * 256.0).round();
    if scaled.is_finite() && scaled > f64::from(i32::MIN) && scaled < f64::from(i32::MAX) {
        #[allow(clippy::cast_possible_truncation, reason = "range checked just above")]
        let r = scaled as i32;
        r
    } else {
        0
    }
}

pub fn from_fixed(v: i32) -> f64 {
    f64::from(v) / 256.0
}

/// One incoming message.
pub struct Message {
    pub object: u32,
    pub opcode: u16,
    body: Vec<u8>,
    at: usize,
}

impl Message {
    fn word(&mut self) -> Result<[u8; 4], WireError> {
        let end = self.at.checked_add(4).ok_or(WireError::Truncated)?;
        let w = self.body.get(self.at..end).ok_or(WireError::Truncated)?;
        self.at = end;
        w.try_into().map_err(|_len| WireError::Truncated)
    }
    pub fn uint(&mut self) -> Result<u32, WireError> {
        Ok(u32::from_ne_bytes(self.word()?))
    }
    pub fn int(&mut self) -> Result<i32, WireError> {
        Ok(i32::from_ne_bytes(self.word()?))
    }
    pub fn fixed(&mut self) -> Result<f64, WireError> {
        Ok(from_fixed(self.int()?))
    }
    pub fn object(&mut self) -> Result<u32, WireError> {
        self.uint()
    }
    fn bytes(&mut self) -> Result<Vec<u8>, WireError> {
        let len = usize::try_from(self.uint()?).map_err(|_big| WireError::Truncated)?;
        let padded = len.checked_add(3).ok_or(WireError::Truncated)? & !3;
        let end = self.at.checked_add(padded).ok_or(WireError::Truncated)?;
        let data = self.body.get(self.at..self.at.checked_add(len).ok_or(WireError::Truncated)?).ok_or(WireError::Truncated)?.to_vec();
        if end > self.body.len() {
            return Err(WireError::Truncated);
        }
        self.at = end;
        Ok(data)
    }
    /// A string (sent with its NUL); None for a null string.
    pub fn string(&mut self) -> Result<Option<String>, WireError> {
        let raw = self.bytes()?;
        match raw.split_last() {
            None => Ok(None),
            Some((0, text)) => String::from_utf8(text.to_vec()).map(Some).map_err(|_utf8| WireError::BadString),
            Some(_) => Err(WireError::BadString),
        }
    }
    pub fn array(&mut self) -> Result<Vec<u8>, WireError> {
        self.bytes()
    }
}

/// Builds an outgoing message.
pub struct Out {
    buf: Vec<u8>,
}

impl Out {
    pub fn new(object: u32, opcode: u16) -> Out {
        let mut buf = Vec::with_capacity(32);
        buf.extend_from_slice(&object.to_ne_bytes());
        buf.extend_from_slice(&u32::from(opcode).to_ne_bytes());
        Out { buf }
    }
    pub fn uint(mut self, v: u32) -> Out {
        self.buf.extend_from_slice(&v.to_ne_bytes());
        self
    }
    pub fn int(mut self, v: i32) -> Out {
        self.buf.extend_from_slice(&v.to_ne_bytes());
        self
    }
    pub fn fixed(self, v: f64) -> Out {
        self.int(to_fixed(v))
    }
    pub fn object(self, id: u32) -> Out {
        self.uint(id)
    }
    fn bytes(mut self, data: &[u8]) -> Out {
        self.buf.extend_from_slice(&u32::try_from(data.len()).unwrap_or(0).to_ne_bytes());
        self.buf.extend_from_slice(data);
        while !self.buf.len().is_multiple_of(4) {
            self.buf.push(0);
        }
        self
    }
    pub fn string(self, s: &str) -> Out {
        let mut v = s.as_bytes().to_vec();
        v.push(0);
        self.bytes(&v)
    }
    pub fn array(self, data: &[u8]) -> Out {
        self.bytes(data)
    }
    /// The finished message, with its size filled in.
    pub fn finish(mut self) -> Result<Vec<u8>, WireError> {
        let size = u32::try_from(self.buf.len()).map_err(|_big| WireError::TooBig)?;
        if self.buf.len() > MAX_MESSAGE {
            return Err(WireError::TooBig);
        }
        let word = self.buf.get(4..8).map(|w| u32::from_ne_bytes(w.try_into().unwrap_or([0; 4]))).unwrap_or(0);
        let header = (size << 16) | (word & 0xffff);
        for (dst, src) in self.buf.iter_mut().skip(4).zip(header.to_ne_bytes()) {
            *dst = src;
        }
        Ok(self.buf)
    }
}

/// One end of a Wayland connection: buffered reading of whole messages
/// (with their file descriptors) and writing.
pub struct Connection {
    pub stream: UnixStream,
    inbuf: Vec<u8>,
    fds: VecDeque<OwnedFd>,
    out: Vec<u8>,
    out_fds: Vec<OwnedFd>,
}

impl Connection {
    pub fn new(stream: UnixStream) -> Connection {
        Connection { stream, inbuf: Vec::new(), fds: VecDeque::new(), out: Vec::new(), out_fds: Vec::new() }
    }

    /// Read what's available. Ok(false) when the peer has closed. On a
    /// non-blocking socket with nothing to read, Ok(true) and nothing new.
    pub fn fill(&mut self) -> Result<bool, WireError> {
        let mut buf = [0u8; 4096];
        let (n, fds) = match asta_sys::drm::recv_with_fds(self.stream.as_fd(), &mut buf) {
            Ok(r) => r,
            Err(asta_sys::Errno(11)) => return Ok(true), // EAGAIN
            Err(e) => return Err(WireError::Io(e.to_string())),
        };
        if self.fds.len().saturating_add(fds.len()) > 64 {
            return Err(WireError::TooBig);
        }
        self.fds.extend(fds);
        if n == 0 {
            return Ok(false);
        }
        self.inbuf.extend_from_slice(buf.get(..n).unwrap_or(&[]));
        if self.inbuf.len() > 64 * MAX_MESSAGE {
            return Err(WireError::TooBig);
        }
        Ok(true)
    }

    /// The next complete message, if one has arrived.
    pub fn next_message(&mut self) -> Result<Option<Message>, WireError> {
        let Some(header) = self.inbuf.get(..8) else { return Ok(None) };
        let object = u32::from_ne_bytes(header.get(..4).and_then(|h| h.try_into().ok()).ok_or(WireError::Truncated)?);
        let word = u32::from_ne_bytes(header.get(4..8).and_then(|h| h.try_into().ok()).ok_or(WireError::Truncated)?);
        let size = usize::try_from(word >> 16).map_err(|_big| WireError::TooBig)?;
        if size < 8 || size % 4 != 0 {
            return Err(WireError::Truncated);
        }
        if self.inbuf.len() < size {
            return Ok(None);
        }
        let body = self.inbuf.get(8..size).ok_or(WireError::Truncated)?.to_vec();
        self.inbuf.drain(..size);
        let opcode = u16::try_from(word & 0xffff).unwrap_or(u16::MAX);
        Ok(Some(Message { object, opcode, body, at: 0 }))
    }

    /// The next file descriptor that arrived (for an `fd` argument).
    pub fn take_fd(&mut self) -> Result<OwnedFd, WireError> {
        self.fds.pop_front().ok_or(WireError::MissingFd)
    }

    pub fn send(&mut self, msg: Out) -> Result<(), WireError> {
        let bytes = msg.finish()?;
        if self.out.len().saturating_add(bytes.len()) > 1024 * 1024 {
            return Err(WireError::TooBig); // the peer stopped reading: queue no more
        }
        self.out.extend_from_slice(&bytes);
        Ok(())
    }

    /// Queue a message with a file descriptor. The descriptor goes out with
    /// the next bytes written, which is no later than the message itself
    /// (receivers keep descriptors in order until a message names them).
    pub fn send_with_fd(&mut self, msg: Out, fd: OwnedFd) -> Result<(), WireError> {
        if self.out_fds.len() >= 28 {
            self.flush()?;
            if self.out_fds.len() >= 28 {
                return Err(WireError::TooBig);
            }
        }
        self.out_fds.push(fd);
        self.send(msg)?;
        self.flush()
    }

    /// True if output is waiting for the peer to read.
    pub fn pending(&self) -> bool {
        !self.out.is_empty()
    }

    /// Write what the socket takes now. On a non-blocking socket, whatever
    /// doesn't fit stays queued (send() caps the queue at 1 MB).
    pub fn flush(&mut self) -> Result<(), WireError> {
        while !self.out.is_empty() {
            let fds: Vec<BorrowedFd<'_>> = self.out_fds.iter().map(|f| f.as_fd()).collect();
            let n = match asta_sys::drm::send_with_fds(self.stream.as_fd(), &self.out, &fds) {
                Ok(n) => n,
                Err(asta_sys::Errno(11)) => return Ok(()), // EAGAIN: try again when writable
                Err(e) => return Err(WireError::Io(e.to_string())),
            };
            self.out_fds.clear();
            self.out.drain(..n.min(self.out.len()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_round_trip() -> Result<(), Box<dyn std::error::Error>> {
        let (a, b) = UnixStream::pair()?;
        let (mut ca, mut cb) = (Connection::new(a), Connection::new(b));
        ca.send(Out::new(3, 1).uint(7).int(-2).string("wl_compositor").fixed(1.5).array(&[1, 2, 3]))?;
        ca.flush()?;
        cb.fill()?;
        let mut m = cb.next_message()?.ok_or("no message")?;
        assert_eq!((m.object, m.opcode), (3, 1));
        assert_eq!(m.uint()?, 7);
        assert_eq!(m.int()?, -2);
        assert_eq!(m.string()?.as_deref(), Some("wl_compositor"));
        assert!((m.fixed()? - 1.5).abs() < 1e-9);
        assert_eq!(m.array()?, vec![1, 2, 3]);
        assert!(m.uint().is_err(), "nothing left");
        Ok(())
    }

    #[test]
    fn malformed_input_is_an_error() -> Result<(), Box<dyn std::error::Error>> {
        let (a, b) = UnixStream::pair()?;
        let mut cb = Connection::new(b);
        use std::io::Write;
        let mut a = a;
        // Size field 4: smaller than the header itself.
        a.write_all(&[1, 0, 0, 0, 0, 0, 4, 0])?;
        cb.fill()?;
        assert!(cb.next_message().is_err());
        // A string claiming more bytes than the message has.
        let mut m = Message { object: 1, opcode: 0, body: vec![200, 0, 0, 0, b'a', 0, 0, 0], at: 0 };
        assert!(m.string().is_err());
        Ok(())
    }
}
