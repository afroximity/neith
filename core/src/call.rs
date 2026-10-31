//! Telephone calls on the Core side (M4/M5, ADR 010): the `machinectl call`
//! arguments and event, the `telephone.unanswered` (voicemail) event recorded
//! when a call ends unanswered after its retries, and the redacted outcome
//! report. The spoken text never leaves the event row and the rendered payload.
use crate::{audit, policy, record_event, Claim, Core, Registry, RuntimeConfig};
use anyhow::{bail, ensure, Result};
use chrono::{DateTime, Utc};
use neith_contracts::*;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use uuid::Uuid;

/// Longest `--wait` in seconds.
pub const MAX_WAIT_S: u64 = 600;
/// Source of events created by `machinectl call`.
pub const CALL_SOURCE: &str = "machinectl";

/// `machinectl call <instrument-id> "<text>" [--urgent] [--wait N]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallArgs {
    pub instrument: String,
    pub text: String,
    pub urgent: bool,
    /// Seconds to wait for a settled outcome; `None` returns after intake.
    pub wait_s: Option<u64>,
}
const USAGE: &str =
    "usage: machinectl call <instrument-id> \"<text>\" [--urgent] [--wait <1..600>]";

/// Parses the arguments after `call`. Errors never echo the text.
pub fn parse_args(args: &[String]) -> Result<CallArgs> {
    let [instrument, text, flags @ ..] = args else {
        bail!(USAGE);
    };
    ensure!(!instrument.starts_with("--"), USAGE);
    let (mut urgent, mut wait_s) = (false, None);
    let mut rest = flags.iter();
    while let Some(flag) = rest.next() {
        match flag.as_str() {
            "--urgent" if !urgent => urgent = true,
            "--wait" if wait_s.is_none() => {
                wait_s = Some(
                    rest.next()
                        .and_then(|n| n.parse::<u64>().ok())
                        .filter(|n| (1..=MAX_WAIT_S).contains(n))
                        .ok_or_else(|| anyhow::anyhow!("--wait needs 1..=600 seconds"))?,
                );
            }
            _ => bail!(USAGE),
        }
    }
    validate_text(text)?;
    Ok(CallArgs {
        instrument: instrument.clone(),
        text: text.clone(),
        urgent,
        wait_s,
    })
}

/// 1..=1000 characters after trimming, no control characters but newline.
pub fn validate_text(text: &str) -> Result<()> {
    ensure!(!text.trim().is_empty(), "call text is empty");
    ensure!(
        text.trim().chars().count() <= CallIntent::MAX_TEXT_CHARS,
        "call text longer than 1000 characters"
    );
    ensure!(
        !text.chars().any(|c| c.is_control() && c != '\n'),
        "call text contains control characters"
    );
    Ok(())
}

/// The `owner.call` event `machinectl call` injects: public, `normal` or `urgent`.
pub fn call_event(text: &str, urgent: bool, now: DateTime<Utc>) -> Result<Event> {
    validate_text(text)?;
    let event = Event {
        event_id: Uuid::new_v4(),
        schema_version: 1,
        event_type: policy::OWNER_CALL.into(),
        created_at: now,
        source: CALL_SOURCE.into(),
        payload: Observation {
            message: text.trim().into(),
        },
        thread_id: None,
        privacy: Privacy::Public,
        urgency: if urgent {
            Urgency::Urgent
        } else {
            Urgency::Normal
        },
        delivery_state: DeliveryState::Pending,
    };
    event.validate()?;
    Ok(event)
}

/// Inside the completing transaction: records the `telephone.unanswered` event
/// of a call that ended with `code` (no answer or busy) and no retry left. It
/// is suppressed by policy (audit + episode, no output); `thread_id` is the
/// call's event ID. Returns its event ID.
pub(crate) fn record_unanswered(
    conn: &Connection,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
    claim: &Claim,
    code: &str,
) -> Result<String> {
    let facts = json!({"call_event_id": claim.event_id, "instrument": claim.instrument_id,
                       "code": code, "attempts": claim.attempt});
    let event = Event {
        event_id: Uuid::new_v4(),
        schema_version: 1,
        event_type: policy::TELEPHONE_UNANSWERED.into(),
        created_at: now,
        source: policy::TELEPHONY_SOURCE.into(),
        payload: Observation {
            message: facts.to_string(),
        },
        thread_id: Some(claim.request.event_id),
        privacy: Privacy::Public,
        urgency: Urgency::Normal,
        delivery_state: DeliveryState::Pending,
    };
    event.validate()?;
    record_event(conn, config, now, &event, &Registry::empty(), false, None)?;
    let id = event.event_id.to_string();
    for (event_id, detail) in [
        (
            claim.event_id.as_str(),
            json!({"voicemail_event": id, "code": code, "attempts": claim.attempt}),
        ),
        (id.as_str(), facts),
    ] {
        audit(
            conn,
            now,
            "telephone_unanswered",
            Some(event_id),
            Some(&claim.instrument_id),
            Some(&detail.to_string()),
        )?;
    }
    Ok(id)
}

/// `(state, decision, instrument, next_attempt_at, receipt, attempts, last_error)`.
type OutcomeRow = (
    String,
    String,
    Option<String>,
    Option<i64>,
    Option<String>,
    i64,
    Option<String>,
);

impl Core {
    /// The redacted outcome of one event, as `machinectl call --wait` reports it:
    /// state, decision, attempts, last error code, the acknowledgement, the call
    /// metadata of the receipt and the voicemail event, never the text. `None`
    /// for an unknown event.
    pub fn call_outcome(&self, event_id: &str) -> Result<Option<Value>> {
        let row: Option<OutcomeRow> = self
            .conn
            .query_row(
                "SELECT state,decision,instrument,next_attempt_at,receipt,\
                 (SELECT count(*) FROM attempts a WHERE a.event_id=e.event_id),\
                 (SELECT json_extract(body,'$.error_code') FROM attempts a WHERE a.event_id=e.event_id ORDER BY id DESC LIMIT 1) \
                 FROM events e WHERE event_id=?1",
                [event_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .optional()?;
        let Some((state, decision, instrument, next, receipt, attempts, last_error)) = row else {
            return Ok(None);
        };
        let receipt: Option<DeliveryReceipt> =
            receipt.map(|r| serde_json::from_str(&r)).transpose()?;
        let voicemail: Option<String> = self
            .conn
            .query_row(
                "SELECT event_id FROM events WHERE json_extract(body,'$.event_type')=?1 \
                 AND json_extract(body,'$.thread_id')=?2 ORDER BY rowid DESC LIMIT 1",
                [policy::TELEPHONE_UNANSWERED, event_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(Some(json!({
            "event_id": event_id, "state": state, "decision": decision, "instrument": instrument,
            "attempts": attempts, "last_error": last_error, "next_attempt_at": next,
            "ack": receipt.as_ref().map(|r| r.result),
            "call": receipt.and_then(|r| r.detail),
            "voicemail_event": voicemail,
            "settled": !matches!(state.as_str(), "pending" | "dispatching"),
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }
    #[test]
    fn parses_and_rejects_call_arguments() {
        assert_eq!(
            parse_args(&args(&["lab-1", "Merhaba"])).unwrap(),
            CallArgs {
                instrument: "lab-1".into(),
                text: "Merhaba".into(),
                urgent: false,
                wait_s: None
            }
        );
        let a = parse_args(&args(&["lab-1", "Merhaba", "--wait", "30", "--urgent"])).unwrap();
        assert!(a.urgent);
        assert_eq!(a.wait_s, Some(30));
        for bad in [
            &["lab-1"][..],
            &["lab-1", "SECRET", "--wait"],
            &["lab-1", "SECRET", "--wait", "0"],
            &["lab-1", "SECRET", "--wait", "601"],
            &["lab-1", "SECRET", "--urgent", "--urgent"],
            &["lab-1", "SECRET", "--loud"],
            &["--urgent", "SECRET"],
            &["lab-1", "   "],
            &["lab-1", "SECRET\u{7}"],
        ] {
            let e = parse_args(&args(bad)).unwrap_err().to_string();
            assert!(!e.contains("SECRET"), "{e}");
        }
        assert!(parse_args(&args(&["lab-1", &"a".repeat(1001)])).is_err());
        assert!(parse_args(&args(&["lab-1", &"ş".repeat(1000)])).is_ok());
        let e = call_event(" Merhaba ", true, Utc::now()).unwrap();
        assert_eq!(
            (e.event_type.as_str(), e.urgency, e.privacy),
            ("owner.call", Urgency::Urgent, Privacy::Public)
        );
        assert_eq!(e.payload.message, "Merhaba");
    }
}
