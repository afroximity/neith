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
        // Core serializes calls using a SQLite write transaction. A deterministic name
        // allows recovery if publication succeeded but the database commit did not.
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
}
