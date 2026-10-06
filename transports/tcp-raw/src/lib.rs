//! LAN printer over raw TCP ("JetDirect", usually port 9100). Ported in spirit from
//! printatronics `prtx-transport/src/raw9100.rs`, synchronous with hard timeouts.
//! The protocol has no acknowledgement: success means the peer accepted the bytes.
use anyhow::Result;
use chrono::Utc;
use neith_contracts::*;
use std::{
    io::{ErrorKind, Write},
    net::{Shutdown, TcpStream, ToSocketAddrs},
    time::Duration,
};

pub struct TcpRaw {
    pub host: String,
    pub port: u16,
    pub connect_timeout: Duration,
    pub write_timeout: Duration,
}

fn fail(code: &'static str) -> anyhow::Error {
    DeviceError(code).into()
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
        stream.set_write_timeout(Some(self.write_timeout))?;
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
    use std::{io::Read, net::TcpListener};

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
}
