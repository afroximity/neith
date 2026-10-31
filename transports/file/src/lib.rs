use anyhow::{ensure, Result};
use chrono::Utc;
use neith_contracts::*;
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

/// Simulator transport: publishes each job as an atomic artifact directory.
pub struct FileTransport {
    pub output: PathBuf,
}
fn write_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new().write(true).create_new(true).open(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}
/// Text payloads keep the M0 `print.txt` name; device bytes get `print.bin` plus a preview.
fn artifact_files(payload: &RenderedPayload) -> Vec<(&'static str, &[u8])> {
    if payload.media_type.starts_with("text/plain") {
        vec![("print.txt", &payload.body)]
    } else {
        vec![
            ("print.bin", &payload.body),
            ("preview.txt", payload.preview.as_bytes()),
        ]
    }
}
impl Transport for FileTransport {
    fn kind(&self) -> &'static str {
        "file"
    }
    fn max_bytes(&self) -> usize {
        65536
    }
    fn send(&self, job: Job<'_>, payload: &RenderedPayload) -> Result<DeliveryReceipt> {
        let request = job.request;
        ensure!(payload.body.len() <= self.max_bytes(), "payload too large");
        fs::create_dir_all(&self.output)?;
        // Core's claim gives each job to one worker. A deterministic name allows
        // recovery if publication succeeded but the database commit did not.
        let name = format!(
            "{}-{}",
            request.created_at.format("%Y%m%dT%H%M%S%.3fZ"),
            request.delivery_id
        );
        let files = artifact_files(payload);
        let dest = self.output.join(&name);
        if dest.exists() {
            let receipt: DeliveryReceipt =
                serde_json::from_slice(&fs::read(dest.join("receipt.json"))?)?;
            ensure!(
                receipt.event_id == request.event_id
                    && receipt.delivery_id == request.delivery_id
                    && receipt.adapter_id == job.instrument_id
                    && receipt.result == AckLevel::Stored,
                "receipt conflict"
            );
            for (file, bytes) in &files {
                ensure!(fs::read(dest.join(file))? == *bytes, "artifact conflict");
            }
            return Ok(receipt);
        }
        let staging = self.output.join(format!(".{name}.pending"));
        if staging.exists() {
            fs::remove_dir_all(&staging)?;
        }
        fs::create_dir(&staging)?;
        let started_at = Utc::now();
        for (file, bytes) in &files {
            write_synced(&staging.join(file), bytes)?;
        }
        let receipt = DeliveryReceipt {
            event_id: request.event_id,
            delivery_id: request.delivery_id,
            adapter_id: job.instrument_id.into(),
            started_at,
            completed_at: Utc::now(),
            result: AckLevel::Stored,
            artifact: Some(format!("{name}/{}", files[0].0)),
            detail: None,
        };
        write_synced(
            &staging.join("receipt.json"),
            &serde_json::to_vec_pretty(&receipt)?,
        )?;
        File::open(&staging)?.sync_all()?;
        fs::rename(&staging, &dest)?;
        File::open(&self.output)?.sync_all()?;
        Ok(receipt)
    }
    /// Ready iff the output directory exists and this process may create entries in
    /// it. Checked with `access(2)`; nothing is created.
    fn probe(&self) -> Result<DeviceStatus> {
        let dir = fs::metadata(&self.output).map(|m| m.is_dir());
        let writable = dir.as_ref().is_ok_and(|d| *d) && {
            use std::os::unix::ffi::OsStrExt;
            std::ffi::CString::new(self.output.as_os_str().as_bytes()).is_ok_and(|c| {
                // SAFETY: access only reads the NUL-terminated path we own.
                unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
            })
        };
        let check = match dir {
            Err(_) => Err("output_missing"),
            Ok(false) => Err("output_not_directory"),
            Ok(true) if !writable => Err("output_not_writable"),
            Ok(true) => Ok(()),
        };
        Ok(DeviceStatus::new(
            check,
            serde_json::json!({"exists": dir.is_ok(), "writable": writable}),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_checks_the_output_directory_without_creating_it() {
        let base = std::env::temp_dir().join(format!(
            "neith-file-probe-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let t = FileTransport {
            output: base.join("out"),
        };
        let s = t.probe().unwrap();
        assert!(!s.ready);
        assert_eq!(s.code, Some("output_missing"));
        assert!(!base.exists());

        fs::create_dir_all(&t.output).unwrap();
        let s = t.probe().unwrap();
        assert!(s.ready, "{s:?}");
        assert_eq!(s.code, None);
        assert_eq!(s.detail["writable"], true);
        assert_eq!(fs::read_dir(&t.output).unwrap().count(), 0);

        let file = base.join("file");
        fs::write(&file, b"").unwrap();
        let s = FileTransport { output: file }.probe().unwrap();
        assert_eq!(s.code, Some("output_not_directory"));
        fs::remove_dir_all(&base).unwrap();
    }
}
