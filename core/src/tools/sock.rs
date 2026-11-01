//! One NDJSON request per connection over a Unix socket (spec interfaces 3
//! and 4): the search/fetch service and the media clip service. Errors are
//! short codes; nothing here logs a query, a URL or a result.
use serde_json::Value;
use std::{
    io::{ErrorKind, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, Instant},
};

/// Largest response line accepted from a tool service.
pub const MAX_RESPONSE_BYTES: usize = 256 * 1024;

/// Sends `request` as one line and reads one JSON object line before `timeout`.
/// Codes: `<service>_unavailable`, `<service>_timeout`, `<service>_protocol`.
pub fn exchange(
    socket: &Path,
    service: Service,
    request: &Value,
    timeout: Duration,
) -> Result<Value, &'static str> {
    let deadline = Instant::now() + timeout;
    let left = || {
        let d = deadline.saturating_duration_since(Instant::now());
        if d.is_zero() {
            Err(service.timeout())
        } else {
            Ok(d)
        }
    };
    let mut stream = UnixStream::connect(socket).map_err(|_| service.unavailable())?;
    let mut line = serde_json::to_vec(request).map_err(|_| service.protocol())?;
    line.push(b'\n');
    stream
        .set_write_timeout(Some(left()?))
        .map_err(|_| service.unavailable())?;
    stream.write_all(&line).map_err(|_| service.unavailable())?;
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 8192];
    loop {
        stream
            .set_read_timeout(Some(left()?))
            .map_err(|_| service.protocol())?;
        let n = match stream.read(&mut chunk) {
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err(service.timeout())
            }
            Err(_) => return Err(service.protocol()),
        };
        if n == 0 {
            return Err(service.protocol());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            buf.truncate(pos);
            let value: Value = serde_json::from_slice(&buf).map_err(|_| service.protocol())?;
            return if value.is_object() {
                Ok(value)
            } else {
                Err(service.protocol())
            };
        }
        if buf.len() >= MAX_RESPONSE_BYTES {
            return Err(service.protocol());
        }
    }
}

/// Which service a code names.
#[derive(Debug, Clone, Copy)]
pub enum Service {
    Search,
    Media,
}
impl Service {
    fn unavailable(self) -> &'static str {
        match self {
            Self::Search => "search_unavailable",
            Self::Media => "media_unavailable",
        }
    }
    fn timeout(self) -> &'static str {
        match self {
            Self::Search => "search_timeout",
            Self::Media => "media_timeout",
        }
    }
    fn protocol(self) -> &'static str {
        match self {
            Self::Search => "search_protocol",
            Self::Media => "media_protocol",
        }
    }
}

/// A service error code from a response: `[a-z0-9_]{1,40}`, else `error`.
pub fn error_code(v: &Value) -> String {
    v["error"]
        .as_str()
        .filter(|e| {
            !e.is_empty()
                && e.len() <= 40
                && e.bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
        })
        .unwrap_or("error")
        .to_owned()
}

/// `text` cut to `max` characters.
pub fn cut(text: &str, max: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(max)
        .collect()
}
