//! USB printer through the Linux kernel `usblp` driver (`/dev/usb/lpN`), ADR 002.
//!
//! Checks the port status first (offline / paper out / error), then writes
//! non-blocking with a deadline so a stalled printer cannot hold Core's transaction
//! forever. Success means the kernel accepted every byte; paper output is not
//! confirmed. `probe` opens the node and reads the status without writing (M1-08).
use anyhow::Result;
use chrono::Utc;
use neith_contracts::*;
use std::{
    fs::{File, OpenOptions},
    io::{ErrorKind, Write},
    os::unix::{
        fs::{FileTypeExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// `LPGETSTATUS` and the port status bits from `<linux/lp.h>`.
const LPGETSTATUS: libc::c_ulong = 0x060b;
const LP_SELEC: libc::c_int = 0x10;
const LP_NOPA: libc::c_int = 0x20;
const LP_PERRORP: libc::c_int = 0x08;

pub struct UsbLp {
    pub path: PathBuf,
    pub write_timeout: Duration,
}

fn fail(code: &'static str) -> anyhow::Error {
    DeviceError(code).into()
}

/// Decodes the `LPGETSTATUS` port status in a fixed order; the first match wins.
pub fn decode_lp_status(status: i32) -> Result<(), &'static str> {
    if status & LP_SELEC == 0 {
        return Err("printer_offline");
    }
    if status & LP_NOPA != 0 {
        return Err("paper_out");
    }
    if status & LP_PERRORP == 0 {
        return Err("printer_error");
    }
    Ok(())
}

/// `Ok(None)` when the node is not a character device (a test file or FIFO): no
/// ioctl. A character device whose `LPGETSTATUS` fails is `status_invalid`.
fn port_status(file: &File) -> Result<Option<libc::c_int>, &'static str> {
    let meta = file.metadata().map_err(|_| "status_invalid")?;
    if !meta.file_type().is_char_device() {
        return Ok(None);
    }
    let mut status: libc::c_int = 0;
    // SAFETY: LPGETSTATUS writes one c_int through the pointer we own.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), LPGETSTATUS as _, &mut status) };
    if rc == 0 {
        Ok(Some(status))
    } else {
        Err("status_invalid")
    }
}

fn open_port(path: &Path) -> Result<File, &'static str> {
    OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| match e.kind() {
            ErrorKind::NotFound => "device_missing",
            ErrorKind::PermissionDenied => "device_permission_denied",
            _ if e.raw_os_error() == Some(libc::ENODEV) => "device_missing",
            _ => "device_open_failed",
        })
}

impl Transport for UsbLp {
    fn kind(&self) -> &'static str {
        "usb-lp"
    }
    fn max_bytes(&self) -> usize {
        65536
    }
    fn send(&self, job: Job<'_>, payload: &RenderedPayload) -> Result<DeliveryReceipt> {
        let started_at = Utc::now();
        let mut file = open_port(&self.path).map_err(fail)?;
        if let Some(status) = port_status(&file).map_err(fail)? {
            decode_lp_status(status).map_err(fail)?;
        }
        let deadline = Instant::now() + self.write_timeout;
        let mut rest = &payload.body[..];
        while !rest.is_empty() {
            match file.write(rest) {
                Ok(0) => return Err(fail("short_write")),
                Ok(n) => rest = &rest[n..],
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                    if Instant::now() >= deadline {
                        let sent = rest.len() < payload.body.len();
                        return Err(fail(if sent {
                            "write_timeout_partial"
                        } else {
                            "write_timeout"
                        }));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) if e.raw_os_error() == Some(libc::ENODEV) => {
                    return Err(fail("device_disconnected"))
                }
                Err(_) => return Err(fail("write_failed")),
            }
        }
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
    fn probe(&self) -> Result<DeviceStatus> {
        let file = match open_port(&self.path) {
            Ok(f) => f,
            Err(code) => return Ok(DeviceStatus::new(Err(code), serde_json::Value::Null)),
        };
        let (check, status) = match port_status(&file) {
            Err(code) => (Err(code), None),
            Ok(None) => (Ok(()), None),
            Ok(Some(s)) => (decode_lp_status(s), Some(s)),
        };
        let flags = status.map(|s| {
            serde_json::json!({
                "selected": s & LP_SELEC != 0,
                "paper_out": s & LP_NOPA != 0,
                "error": s & LP_PERRORP == 0,
            })
        });
        Ok(DeviceStatus::new(
            check,
            serde_json::json!({"status": status, "flags": flags}),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn payload() -> RenderedPayload {
        RenderedPayload {
            media_type: "application/vnd.escpos".into(),
            preview: "x\n".into(),
            body: b"\x1b@x\n".to_vec(),
        }
    }
    fn code(r: Result<DeliveryReceipt>) -> &'static str {
        r.unwrap_err().downcast_ref::<DeviceError>().unwrap().0
    }

    #[test]
    fn writes_all_bytes_and_reports_submitted() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("lp0");
        std::fs::write(&path, b"").unwrap();
        let t = UsbLp {
            path: path.clone(),
            write_timeout: Duration::from_secs(1),
        };
        let req = request();
        let job = Job {
            instrument_id: "printer-1",
            request: &req,
        };
        let receipt = t.send(job, &payload()).unwrap();
        assert_eq!(receipt.result, AckLevel::Submitted);
        assert_eq!(receipt.adapter_id, "printer-1");
        assert_eq!(std::fs::read(&path).unwrap(), payload().body);
    }

    #[test]
    fn missing_device_and_permission_are_classified() {
        let dir = tempfile::TempDir::new().unwrap();
        let req = request();
        let job = Job {
            instrument_id: "p",
            request: &req,
        };
        let t = UsbLp {
            path: dir.path().join("absent"),
            write_timeout: Duration::from_secs(1),
        };
        assert_eq!(code(t.send(job, &payload())), "device_missing");
        // /dev/full is a character device without LPGETSTATUS: refused before any
        // write (it used to reach the write and fail with ENOSPC, `write_failed`).
        let t = UsbLp {
            path: "/dev/full".into(),
            write_timeout: Duration::from_secs(1),
        };
        assert_eq!(code(t.send(job, &payload())), "status_invalid");
    }

    #[test]
    fn lp_status_decodes_offline_paper_and_error_in_order() {
        const OK: i32 = LP_SELEC | LP_PERRORP; // 0x18: selected, no error, paper
        for (status, expect) in [
            (OK, Ok(())),
            (OK | 0x40 | 0x80, Ok(())), // ack/busy bits are ignored
            (LP_PERRORP, Err("printer_offline")),
            (LP_PERRORP | LP_NOPA, Err("printer_offline")), // offline wins
            (OK | LP_NOPA, Err("paper_out")),
            (LP_SELEC | LP_NOPA, Err("paper_out")), // paper wins over error
            (LP_SELEC, Err("printer_error")),
            (0, Err("printer_offline")),
        ] {
            assert_eq!(decode_lp_status(status), expect, "{status:#04x}");
        }
    }

    #[test]
    fn probe_reports_without_writing() {
        let dir = tempfile::TempDir::new().unwrap();
        let t = |path: PathBuf| UsbLp {
            path,
            write_timeout: Duration::from_secs(1),
        };
        let s = t(dir.path().join("absent")).probe().unwrap();
        assert!(!s.ready);
        assert_eq!(s.code, Some("device_missing"));
        assert!(s.detail.is_null());

        let path = dir.path().join("lp0");
        std::fs::write(&path, b"untouched").unwrap();
        let s = t(path.clone()).probe().unwrap();
        assert!(s.ready);
        assert_eq!(s.code, None);
        assert!(s.detail["status"].is_null());
        assert_eq!(std::fs::read(&path).unwrap(), b"untouched");

        let s = t("/dev/full".into()).probe().unwrap();
        assert_eq!(s.code, Some("status_invalid"));
        assert!(s.detail["status"].is_null());
    }

    #[test]
    fn stalled_device_times_out_instead_of_blocking() {
        let dir = tempfile::TempDir::new().unwrap();
        let fifo = dir.path().join("fifo");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: plain mkfifo on a path we own.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        // Hold a reader that never reads, so the pipe fills and writes would block.
        let _reader = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap();
        let mut big = payload();
        big.body = vec![b'x'; 1 << 20];
        let t = UsbLp {
            path: fifo,
            write_timeout: Duration::from_millis(200),
        };
        let req = request();
        let started = Instant::now();
        let r = t.send(
            Job {
                instrument_id: "p",
                request: &req,
            },
            &big,
        );
        assert_eq!(code(r), "write_timeout_partial");
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
