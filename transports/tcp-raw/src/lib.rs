//! LAN printer over raw TCP ("JetDirect", usually port 9100). Ported in spirit from
//! printatronics `prtx-transport/src/raw9100.rs`, synchronous with hard timeouts.
//! The protocol has no acknowledgement: success means the peer accepted the bytes.
//!
//! Pre-flight (ADR 004): the XPrinter LAN module accepts and buffers a job even when
//! the printer is offline, then prints it whenever it recovers. Before writing the
//! body, `send` asks `DLE EOT 1..4` on the same connection and refuses to send unless
//! the printer can print now. Every pre-flight failure happens before a payload byte.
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
    if r[0] & 0x08 != 0 {
        return Err("printer_offline");
    }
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
    Ok(())
}

fn preflight(stream: &mut TcpStream, timeout: Duration) -> Result<()> {
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|_| fail("device_unreachable"))?;
    let mut reply = [0u8; 4];
    for (n, slot) in (1u8..=4).zip(reply.iter_mut()) {
        stream
            .write_all(&[0x10, 0x04, n])
            .map_err(|_| fail("device_unreachable"))?;
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte).map_err(|e| match e.kind() {
            ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::UnexpectedEof => {
                fail("status_timeout")
            }
            _ => fail("device_unreachable"),
        })?;
        if !is_status_byte(byte[0]) {
            return Err(fail("status_invalid"));
        }
        *slot = byte[0];
    }
    decode_status(reply).map_err(fail)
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
        let addr = (self.host.as_str(), self.port)
            .to_socket_addrs()
            .map_err(|_| fail("host_unresolved"))?
            .next()
            .ok_or_else(|| fail("host_unresolved"))?;
        let mut stream = TcpStream::connect_timeout(&addr, self.connect_timeout).map_err(|e| {
            match e.kind() {
                ErrorKind::ConnectionRefused => fail("connection_refused"),
                ErrorKind::TimedOut | ErrorKind::WouldBlock => fail("connect_timeout"),
                _ => fail("device_unreachable"),
            }
        })?;
        stream
            .set_write_timeout(Some(self.write_timeout))
            .map_err(|_| fail("device_unreachable"))?;
        if self.preflight {
            preflight(&mut stream, self.status_timeout)?;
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
        })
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

    /// Answers each `DLE EOT n` with `reply[n-1]` (or stays silent for `None`) and
    /// returns every other byte it received, i.e. the job body.
    fn responder(reply: Option<[u8; 4]>) -> (u16, std::thread::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let (mut got, mut body) = (Vec::new(), Vec::new());
            let mut buf = [0u8; 4096];
            loop {
                let n = match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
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
            body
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
            ([0x00, 0x12, 0x12, 0x12], Some("status_invalid")),
        ] {
            let (port, server) = responder(Some(reply));
            let r = checked(port).send(job(&req), &payload(body.clone()));
            match expect {
                None => {
                    assert_eq!(r.unwrap().result, AckLevel::Submitted);
                    assert_eq!(server.join().unwrap(), body, "{reply:02x?}");
                }
                Some(c) => {
                    assert_eq!(code(r), c, "{reply:02x?}");
                    assert!(server.join().unwrap().is_empty(), "{reply:02x?}");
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
        assert!(server.join().unwrap().is_empty());

        // Without pre-flight, nothing but the body goes on the wire.
        let (port, server) = responder(None);
        transport(port, 1000)
            .send(job(&req), &payload(b"\x1b@x".to_vec()))
            .unwrap();
        assert_eq!(server.join().unwrap(), b"\x1b@x");
    }
}
