use anyhow::{ensure, Result};
use chrono::Utc;
use neith_contracts::*;
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

pub struct SimulatedPrinter {
    pub output: PathBuf,
}
fn write_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new().write(true).create_new(true).open(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}
impl InstrumentAdapter for SimulatedPrinter {
    fn id(&self) -> &'static str {
        "simulated-printer-1"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            modality: "text",
            persistent: true,
            acknowledgement: true,
            private_suitable: false,
            max_bytes: 8192,
        }
    }
    fn deliver(
        &self,
        request: &DeliveryRequest,
        payload: &RenderedPayload,
    ) -> Result<DeliveryReceipt> {
        ensure!(
            request.intent.privacy == Privacy::Public,
            "private content is not supported"
        );
        ensure!(
            payload.text.len() <= self.capabilities().max_bytes,
            "payload too large"
        );
        fs::create_dir_all(&self.output)?;
        // Core serializes calls using a SQLite write transaction. A deterministic name
        // allows recovery if publication succeeded but the database commit did not.
        let name = format!(
            "{}-{}",
            request.created_at.format("%Y%m%dT%H%M%S%.3fZ"),
            request.delivery_id
        );
        let dest = self.output.join(&name);
        if dest.exists() {
            let receipt: DeliveryReceipt =
                serde_json::from_slice(&fs::read(dest.join("receipt.json"))?)?;
            ensure!(
                receipt.event_id == request.event_id
                    && receipt.delivery_id == request.delivery_id
                    && receipt.adapter_id == self.id()
                    && receipt.result == "delivered",
                "receipt conflict"
            );
            ensure!(
                fs::read_to_string(dest.join("print.txt"))? == payload.text,
                "artifact conflict"
            );
            return Ok(receipt);
        }
        let staging = self.output.join(format!(".{name}.pending"));
        if staging.exists() {
            fs::remove_dir_all(&staging)?;
        }
        fs::create_dir(&staging)?;
        let started_at = Utc::now();
        write_synced(&staging.join("print.txt"), payload.text.as_bytes())?;
        let receipt = DeliveryReceipt {
            event_id: request.event_id,
            delivery_id: request.delivery_id,
            adapter_id: self.id().into(),
            started_at,
            completed_at: Utc::now(),
            result: "delivered".into(),
            artifact: format!("{name}/print.txt"),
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
