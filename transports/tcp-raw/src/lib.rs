//! LAN printer over raw TCP ("JetDirect", usually port 9100). Ported in spirit from
//! printatronics `prtx-transport/src/raw9100.rs`, synchronous with hard timeouts.
//! The protocol has no acknowledgement: success means the peer accepted the bytes.
//!
//! Pre-flight (ADR 004): the XPrinter LAN module accepts and buffers a job even when
//! the printer is offline, then prints it whenever it recovers. Before writing the
//! body, `send` asks `DLE EOT 1..4` on the same connection and refuses to send unless
//! the printer can print now. Every pre-flight failure happens before a payload byte.
//! `probe` runs the same queries and decode and never sends a payload (M1-08).
use anyhow::Result;
use chrono::Utc;
use neith_contracts::*;
use std::{
    io::{ErrorKind, Read, Write},
    net::{Shutdown, TcpStream, ToSocketAddrs},
    time::Duration,
};

pub struct TcpRaw {
    pub host: String,
    pub port: u16,
    pub connect_timeout: Duration,
    pub write_timeout: Duration,
    /// Query `DLE EOT 1..4` before sending the body.
    pub preflight: bool,
    pub status_timeout: Duration,
}

fn fail(code: &'static str) -> anyhow::Error {
    DeviceError(code).into()
}

/// ESC/POS real-time status bytes have bits 1 and 4 fixed to 1 and bits 0 and 7 to 0.
fn is_status_byte(b: u8) -> bool {
    b & 0x93 == 0x12
}

/// Decodes `DLE EOT 1..4` replies in a fixed order; the first match wins.
fn decode_status(r: [u8; 4]) -> Result<(), &'static str> {
    // Most specific cause first: an open cover also reads as paper out and offline,
    // and paper out also sets offline (XPrinter, 2026-10-31 drills: `1e 36 12 72`,
    // `1e 32 12 72`). Offline alone comes last.
    if r[1] & 0x04 != 0 {
        return Err("cover_open");
    }
    // 0x0c is "paper near end" and does not block printing.
    if r[3] & 0x60 != 0 {
        return Err("paper_out");
    }
    if r[2] & 0x6c != 0 {
        return Err("printer_error");
    }
    if r[0] & 0x08 != 0 {
        return Err("printer_offline");
    }
    Ok(())
}

/// Decoded `DLE EOT 1..4` bits for `probe`'s detail (ESC/POS real-time status).
fn status_flags(r: [u8; 4]) -> serde_json::Value {
    let bit = |i: usize, mask: u8| r[i] & mask != 0;
    serde_json::json!({
        "offline": bit(0, 0x08),
        "cover_open": bit(1, 0x04),
        "paper_feed_button": bit(1, 0x08),
        "stopped_by_paper_end": bit(1, 0x20),
        "error_occurred": bit(1, 0x40),
        "recoverable_error": bit(2, 0x04),
        "autocutter_error": bit(2, 0x08),
        "unrecoverable_error": bit(2, 0x20),
        "auto_recoverable_error": bit(2, 0x40),
        "error": bit(2, 0x6c),
        "paper_near_end": bit(3, 0x0c),
        "paper_out": bit(3, 0x60),
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Asks `DLE EOT 1..4` and reads one byte each; writes nothing else. Every byte read
/// is appended to `seen`, so a failed exchange can still be reported.
fn query_status(
    stream: &mut TcpStream,
    timeout: Duration,
    seen: &mut Vec<u8>,
) -> Result<[u8; 4], &'static str> {
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|_| "device_unreachable")?;
    let mut reply = [0u8; 4];
    for (n, slot) in (1u8..=4).zip(reply.iter_mut()) {
        stream
            .write_all(&[0x10, 0x04, n])
            .map_err(|_| "device_unreachable")?;
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte).map_err(|e| match e.kind() {
            ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::UnexpectedEof => {
                "status_timeout"
            }
            _ => "device_unreachable",
        })?;
        seen.push(byte[0]);
        if !is_status_byte(byte[0]) {
            return Err("status_invalid");
        }
        *slot = byte[0];
    }
    Ok(reply)
}

impl TcpRaw {
    fn connect(&self) -> Result<TcpStream, &'static str> {
        let addr = (self.host.as_str(), self.port)
            .to_socket_addrs()
            .map_err(|_| "host_unresolved")?
            .next()
            .ok_or("host_unresolved")?;
        let stream =
            TcpStream::connect_timeout(&addr, self.connect_timeout).map_err(|e| {
                match e.kind() {
                    ErrorKind::ConnectionRefused => "connection_refused",
                    ErrorKind::TimedOut | ErrorKind::WouldBlock => "connect_timeout",
                    _ => "device_unreachable",
                }
            })?;
        stream
            .set_write_timeout(Some(self.write_timeout))
            .map_err(|_| "device_unreachable")?;
        Ok(stream)
    }
}

impl Transport for TcpRaw {
    fn kind(&self) -> &'static str {
        "tcp-raw"
    }
    fn max_bytes(&self) -> usize {
        65536
    }
    fn send(&self, job: Job<'_>, payload: &RenderedPayload) -> Result<DeliveryReceipt> {
        let started_at = Utc::now();
        let mut stream = self.connect().map_err(fail)?;
        if self.preflight {
            let reply = query_status(&mut stream, self.status_timeout, &mut Vec::new());
            reply.and_then(decode_status).map_err(fail)?;
        }
        stream
            .write_all(&payload.body)
            .map_err(|e| match e.kind() {
                ErrorKind::TimedOut | ErrorKind::WouldBlock => fail("write_timeout"),
                _ => fail("write_failed"),
            })?;
        stream.flush().map_err(|_| fail("write_failed"))?;
        // Half-close so the printer sees end of job.
        stream
            .shutdown(Shutdown::Write)
            .map_err(|_| fail("write_failed"))?;
        Ok(DeliveryReceipt {
            event_id: job.request.event_id,
            delivery_id: job.request.delivery_id,
            adapter_id: job.instrument_id.into(),
            started_at,
            completed_at: Utc::now(),
            result: AckLevel::Submitted,
            artifact: None,
            detail: None,
        })
    }
    /// The pre-flight alone (also when `preflight = false`): the four `DLE EOT n`
    /// queries, then the connection is dropped without a payload or half-close.
    fn probe(&self) -> Result<DeviceStatus> {
        let mut stream = match self.connect() {
            Ok(s) => s,
            Err(code) => return Ok(DeviceStatus::new(Err(code), serde_json::Value::Null)),
        };
        let mut seen = Vec::new();
        let reply = query_status(&mut stream, self.status_timeout, &mut seen);
        drop(stream);
        let flags = reply.map_or(serde_json::Value::Null, status_flags);
        Ok(DeviceStatus::new(
            reply.and_then(decode_status),
            serde_json::json!({"bytes": hex(&seen), "flags": flags}),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpListener, time::Instant};

    fn request() -> DeliveryRequest {
        let id = "ce011e12-3fe1-46a2-9684-2fbc72684b81".parse().unwrap();
        DeliveryRequest {
            delivery_id: id,
            event_id: id,
            created_at: Utc::now(),
            intent: MessageIntent {
                text: "x".into(),
                privacy: Privacy::Public,
                segments: None,
            },
        }
    }
    fn payload(body: Vec<u8>) -> RenderedPayload {
        RenderedPayload {
            media_type: "application/vnd.escpos".into(),
            preview: String::new(),
            body,
        }
    }
    fn transport(port: u16, write_ms: u64) -> TcpRaw {
        TcpRaw {
            host: "127.0.0.1".into(),
            port,
            connect_timeout: Duration::from_secs(1),
            write_timeout: Duration::from_millis(write_ms),
            preflight: false,
            status_timeout: Duration::from_millis(300),
        }
    }
    fn checked(port: u16) -> TcpRaw {
        TcpRaw {
            preflight: true,
            ..transport(port, 1000)
        }
    }

    /// `(every byte received, every non-query byte i.e. the job body)`.
    type Received = std::thread::JoinHandle<(Vec<u8>, Vec<u8>)>;

    /// Answers each `DLE EOT n` with `reply[n-1]` (or stays silent for `None`).
    fn responder(reply: Option<[u8; 4]>) -> (u16, Received) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let (mut raw, mut got, mut body) = (Vec::new(), Vec::new(), Vec::new());
            let mut buf = [0u8; 4096];
            loop {
                let n = match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                raw.extend_from_slice(&buf[..n]);
                got.extend_from_slice(&buf[..n]);
                while !got.is_empty() {
                    if got[0] == 0x10 && got.len() >= 3 && got[1] == 0x04 {
                        let n = got[2];
                        got.drain(..3);
                        match reply {
                            Some(r) => s.write_all(&[r[n as usize - 1]]).unwrap(),
                            None => std::thread::sleep(Duration::from_secs(2)),
                        }
                    } else if got[0] == 0x10 && got.len() < 3 {
                        break;
                    } else {
                        body.push(got.remove(0));
                    }
                }
            }
            body.extend(got);
            (raw, body)
        });
        (port, server)
    }
    fn job(req: &DeliveryRequest) -> Job<'_> {
        Job {
            instrument_id: "lan-1",
            request: req,
        }
    }
    fn code(r: Result<DeliveryReceipt>) -> &'static str {
        r.unwrap_err().downcast_ref::<DeviceError>().unwrap().0
    }

    #[test]
    fn sends_job_and_half_closes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut got = Vec::new();
            s.read_to_end(&mut got).unwrap(); // returns only after the half-close
            got
        });
        let req = request();
        let r = transport(port, 1000)
            .send(
                Job {
                    instrument_id: "lan-1",
                    request: &req,
                },
                &payload(b"\x1b@hi\n".to_vec()),
            )
            .unwrap();
        assert_eq!(r.result, AckLevel::Submitted);
        assert_eq!(server.join().unwrap(), b"\x1b@hi\n");
    }

    #[test]
    fn refused_and_stalled_peers_fail_with_codes() {
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        }; // listener dropped: connection refused
        let req = request();
        let job = Job {
            instrument_id: "lan-1",
            request: &req,
        };
        assert_eq!(
            code(transport(port, 100).send(job, &payload(vec![0]))),
            "connection_refused"
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let _hold = std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_secs(3)); // never reads
            drop(s);
        });
        let r = transport(port, 200).send(job, &payload(vec![b'x'; 64 << 20]));
        assert_eq!(code(r), "write_timeout");
        let mut t = transport(9100, 100);
        t.host = "no-such-printer.invalid".into();
        assert_eq!(code(t.send(job, &payload(vec![0]))), "host_unresolved");
    }

    #[test]
    fn preflight_sends_only_when_the_printer_can_print() {
        let req = request();
        let body = b"\x1b@hi\n".to_vec();
        for (reply, expect) in [
            ([0x16, 0x12, 0x12, 0x12], None),
            ([0x16, 0x12, 0x12, 0x1e], None), // paper near end only
            ([0x1e, 0x12, 0x12, 0x12], Some("printer_offline")),
            ([0x16, 0x16, 0x12, 0x12], Some("cover_open")),
            ([0x16, 0x12, 0x12, 0x72], Some("paper_out")),
            ([0x16, 0x12, 0x52, 0x12], Some("printer_error")),
            ([0x1e, 0x32, 0x12, 0x72], Some("paper_out")), // live: paper removed
            ([0x1e, 0x36, 0x12, 0x72], Some("cover_open")), // live: cover open
            ([0x00, 0x12, 0x12, 0x12], Some("status_invalid")),
        ] {
            let (port, server) = responder(Some(reply));
            let r = checked(port).send(job(&req), &payload(body.clone()));
            match expect {
                None => {
                    assert_eq!(r.unwrap().result, AckLevel::Submitted);
                    assert_eq!(server.join().unwrap().1, body, "{reply:02x?}");
                }
                Some(c) => {
                    assert_eq!(code(r), c, "{reply:02x?}");
                    assert!(server.join().unwrap().1.is_empty(), "{reply:02x?}");
                }
            }
        }
    }

    #[test]
    fn silent_peer_times_out_and_preflight_can_be_disabled() {
        let req = request();
        let (port, server) = responder(None);
        let start = Instant::now();
        let r = checked(port).send(job(&req), &payload(vec![b'x']));
        assert_eq!(code(r), "status_timeout");
        assert!(start.elapsed() < Duration::from_millis(1500));
        assert!(server.join().unwrap().1.is_empty());

        // Without pre-flight, nothing but the body goes on the wire.
        let (port, server) = responder(None);
        transport(port, 1000)
            .send(job(&req), &payload(b"\x1b@x".to_vec()))
            .unwrap();
        assert_eq!(server.join().unwrap().1, b"\x1b@x");
    }

    const QUERIES: [u8; 12] = [0x10, 0x04, 1, 0x10, 0x04, 2, 0x10, 0x04, 3, 0x10, 0x04, 4];

    #[test]
    fn probe_reports_status_and_sends_only_the_queries() {
        for (reply, expect, flag) in [
            ([0x16, 0x12, 0x12, 0x12], None, None),
            ([0x16, 0x12, 0x12, 0x1e], None, Some("paper_near_end")),
            (
                [0x1e, 0x12, 0x12, 0x12],
                Some("printer_offline"),
                Some("offline"),
            ),
            (
                [0x16, 0x16, 0x12, 0x12],
                Some("cover_open"),
                Some("cover_open"),
            ),
            (
                [0x16, 0x12, 0x12, 0x72],
                Some("paper_out"),
                Some("paper_out"),
            ),
            (
                [0x16, 0x12, 0x52, 0x12],
                Some("printer_error"),
                Some("error"),
            ),
        ] {
            let (port, server) = responder(Some(reply));
            // Pre-flight off in the config does not disable the probe.
            let s = transport(port, 1000).probe().unwrap();
            assert_eq!(s.ready, expect.is_none(), "{reply:02x?}");
            assert_eq!(s.code, expect, "{reply:02x?}");
            assert_eq!(s.detail["bytes"], hex(&reply));
            let flags = s.detail["flags"].as_object().unwrap();
            let set: Vec<&str> = flags
                .iter()
                .filter(|(_, v)| v.as_bool().unwrap())
                .map(|(k, _)| k.as_str())
                .collect();
            match flag {
                None => assert!(set.is_empty(), "{set:?}"),
                Some(f) => assert!(set.contains(&f), "{reply:02x?} {set:?}"),
            }
            let (raw, body) = server.join().unwrap();
            assert_eq!(raw, QUERIES, "{reply:02x?}");
            assert!(body.is_empty());
        }

        let (port, server) = responder(Some([0x00, 0x12, 0x12, 0x12]));
        let s = checked(port).probe().unwrap();
        assert_eq!(s.code, Some("status_invalid"));
        assert_eq!(s.detail["bytes"], "00");
        assert!(s.detail["flags"].is_null());
        assert_eq!(server.join().unwrap().0, QUERIES[..3]);

        let (port, server) = responder(None);
        let start = Instant::now();
        let s = checked(port).probe().unwrap();
        assert!(!s.ready);
        assert_eq!(s.code, Some("status_timeout"));
        assert!(start.elapsed() < Duration::from_millis(1500));
        assert_eq!(server.join().unwrap().0, QUERIES[..3]);

        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let s = checked(port).probe().unwrap();
        assert_eq!(s.code, Some("connection_refused"));
        assert!(s.detail.is_null());
    }
}
