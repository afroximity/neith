//! Policy v2 (M2-02, ADR 006): a pipeline of named checks that decides whether an
//! event speaks, on which semantic channel, or why not. Never names a device;
//! routing to an instrument happens after the verdict. Details are machine codes
//! and numbers, never message content.
use crate::config::RuntimeConfig;
use anyhow::Result;
use chrono::{DateTime, Utc};
use neith_contracts::*;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

pub const OBSERVATION: &str = "observation.manual";
pub const OWNER_MESSAGE: &str = "owner.message";
pub const HEARTBEAT: &str = "heartbeat.tick";
/// An owner request to speak `message` on the call channel (M4, ADR 010):
/// spoken verbatim, never worded by a provider, never deferred.
pub const OWNER_CALL: &str = "owner.call";
/// Internal record of a call that ended unanswered or busy after its retries
/// (the roadmap's voicemail event). Never speaks.
pub const TELEPHONE_UNANSWERED: &str = "telephone.unanswered";
/// Source of `telephone.unanswered` events.
pub const TELEPHONY_SOURCE: &str = "neith.telephony";
/// `events.decision` of a `pending` row waiting for quiet hours to end.
pub const DEFERRED: &str = "deferred_quiet_hours";
/// Source of events the core's behaviours create (ADR 008). Behaviour event
/// types from any other source are unsupported.
pub const BEHAVIOUR_SOURCE: &str = "neith.behaviour";
pub const DAILY_SUMMARY: &str = "behaviour.daily_summary";
pub const PATTERN_NOTICE: &str = "behaviour.pattern_notice";
/// A candidate alert of the proactive heartbeat check (ADR 016), source
/// `BEHAVIOUR_SOURCE`; autonomous and budgeted.
pub const PROACTIVE_ALERT: &str = "proactive.alert";
/// A job firing (interface 2, ADR 016). Only from `JOBS_SOURCE`; its payload
/// holds the facts, with `created_by` and the resolved `channel`.
pub const JOB_FIRE: &str = "job.fire";
pub const JOBS_SOURCE: &str = "neith.jobs";

/// A field of a `job.fire` payload (facts JSON written by the core).
fn job_fact(event: &Event, key: &str) -> Option<String> {
    if event.event_type != JOB_FIRE || event.source != JOBS_SOURCE {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(&event.payload.message)
        .ok()?
        .get(key)?
        .as_str()
        .map(str::to_owned)
}

/// Whether the owner asked for `event` (it bypasses novelty and the budget):
/// owner messages and calls, and firings of jobs the owner created.
pub fn is_owner(event: &Event) -> bool {
    matches!(event.event_type.as_str(), OWNER_MESSAGE | OWNER_CALL)
        || job_fact(event, "created_by").as_deref() == Some("owner")
}
/// Whether `event` was created by one of the core's behaviours or jobs.
pub fn is_behaviour(event: &Event) -> bool {
    (event.source == BEHAVIOUR_SOURCE
        && matches!(
            event.event_type.as_str(),
            DAILY_SUMMARY | PATTERN_NOTICE | PROACTIVE_ALERT
        ))
        || (event.source == JOBS_SOURCE && event.event_type == JOB_FIRE)
}
/// Whether a `job.fire` event speaks on the call channel.
fn job_call(event: &Event) -> bool {
    job_fact(event, "channel").as_deref() == Some("call")
}
/// The behaviour that words `event` before delivery (`None`: the message is
/// printed as given, the M0/M1 path).
pub fn behaviour_of(event: &Event) -> Option<&'static str> {
    if event.event_type == OWNER_MESSAGE {
        Some("owner_reply")
    } else if !is_behaviour(event) {
        None
    } else {
        Some(match event.event_type.as_str() {
            DAILY_SUMMARY => "daily_summary",
            PROACTIVE_ALERT => "proactive_alert",
            JOB_FIRE => "job_fire",
            _ => "pattern_notice",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    Speak { channel_class: ChannelClass },
    Suppress { reason: &'static str },
    Defer { until: DateTime<Utc> },
}
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub passed: bool,
    pub detail: String,
}
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PolicyDecision {
    pub at: DateTime<Utc>,
    #[serde(flatten)]
    pub verdict: Verdict,
    pub checks: Vec<Check>,
}
impl PolicyDecision {
    /// The code stored in `events.decision` for a non-speaking verdict.
    pub fn code(&self) -> Option<&'static str> {
        match self.verdict {
            Verdict::Speak { .. } => None,
            Verdict::Suppress { reason } => Some(reason),
            Verdict::Defer { .. } => Some(DEFERRED),
        }
    }
    fn push(&mut self, name: &'static str, passed: bool, detail: impl Into<String>) {
        self.checks.push(Check {
            name,
            passed,
            detail: detail.into(),
        });
    }
}

/// SHA-256 (hex) of the event type and the normalized message: lowercased,
/// Turkish dotted/dotless i folded (`I`/`ı`/`İ` all become `i`, so "AÇILDI" and
/// "açıldı" match), whitespace collapsed.
pub fn fingerprint(event: &Event) -> String {
    let normalized = event
        .payload
        .message
        .to_lowercase()
        .replace('ı', "i")
        .replace('\u{307}', "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    crate::demo::sha256_hex(format!("{}\n{normalized}", event.event_type).as_bytes())
}

pub fn channel_for(privacy: Privacy) -> ChannelClass {
    match privacy {
        Privacy::Public => ChannelClass::PrintPublic,
        Privacy::Private => ChannelClass::PrintPrivate,
    }
}

/// Runs the checks in order and stops at the first that fails. `history` is the
/// database for the novelty and budget checks; `None` (preview) skips them.
pub fn evaluate(
    event: &Event,
    config: &RuntimeConfig,
    now: DateTime<Utc>,
    history: Option<&Connection>,
) -> Result<PolicyDecision> {
    let mut d = PolicyDecision {
        at: now,
        verdict: Verdict::Suppress { reason: "" },
        checks: Vec::new(),
    };
    let owner = is_owner(event);
    let call = event.event_type == OWNER_CALL;
    let behaviour = is_behaviour(event);
    // 1. Event type.
    let allowed = behaviour
        || matches!(
            event.event_type.as_str(),
            OBSERVATION | OWNER_MESSAGE | OWNER_CALL
        );
    let detail = if event.event_type == HEARTBEAT {
        "heartbeat_never_speaks"
    } else if event.event_type == TELEPHONE_UNANSWERED {
        "internal_never_speaks"
    } else if behaviour {
        "behaviour"
    } else if allowed {
        "allowed"
    } else {
        "not_allowed"
    };
    d.push("event_type", allowed, detail);
    if !allowed {
        d.verdict = Verdict::Suppress {
            reason: if event.event_type == HEARTBEAT {
                "heartbeat"
            } else if event.event_type == TELEPHONE_UNANSWERED {
                "telephone_unanswered"
            } else {
                "unsupported_event_type"
            },
        };
        return Ok(d);
    }
    // 1b. Channel request: calls carry public content only until M6.
    if call {
        let public = event.privacy == Privacy::Public;
        d.push(
            "channel",
            public,
            if public { "call" } else { "call_public_only" },
        );
        if !public {
            d.verdict = Verdict::Suppress {
                reason: "private_call_unsupported",
            };
            return Ok(d);
        }
    }
    // 2. Urgency.
    let urgency = match event.urgency {
        Urgency::Low => "low",
        Urgency::Normal => "normal",
        Urgency::Urgent => "urgent",
    };
    d.push("urgency", event.urgency != Urgency::Low, urgency);
    if event.urgency == Urgency::Low {
        d.verdict = Verdict::Suppress {
            reason: "low_urgency",
        };
        return Ok(d);
    }
    // 3. Quiet hours: only `urgent` passes.
    let local = now.with_timezone(&config.timezone).format("%H:%M");
    if !config.quiet_hours_enabled() {
        d.push("quiet_hours", true, "disabled");
    } else if !config.is_quiet(now) {
        d.push("quiet_hours", true, format!("outside local={local}"));
    } else if event.urgency == Urgency::Urgent {
        d.push("quiet_hours", true, format!("urgent_passes local={local}"));
    } else if call {
        // No deferral to the morning for calls (M4): a stale call is worse than none.
        d.push("quiet_hours", false, format!("call_quiet local={local}"));
        d.verdict = Verdict::Suppress {
            reason: "quiet_hours_call",
        };
        return Ok(d);
    } else if owner || behaviour {
        let until = config.quiet_ends_after(now);
        d.push(
            "quiet_hours",
            false,
            format!("deferred local={local} until={}", until.to_rfc3339()),
        );
        d.verdict = Verdict::Defer { until };
        return Ok(d);
    } else {
        d.push("quiet_hours", false, format!("quiet local={local}"));
        d.verdict = Verdict::Suppress {
            reason: "quiet_hours",
        };
        return Ok(d);
    }
    let class = if call || (job_call(event) && event.privacy == Privacy::Public) {
        ChannelClass::Call
    } else {
        channel_for(event.privacy)
    };
    // 4. Novelty.
    if owner {
        d.push("novelty", true, "owner_bypass");
    } else if behaviour {
        d.push("novelty", true, "behaviour_cooldown");
    } else if config.novelty_window_hours == 0 {
        d.push("novelty", true, "disabled");
    } else if let Some(conn) = history {
        let since = now.timestamp() - i64::from(config.novelty_window_hours) * 3_600;
        let last: Option<i64> = conn
            .query_row(
                "SELECT max(spoken_at) FROM fingerprints WHERE fingerprint=?1 AND spoken_at>?2",
                params![fingerprint(event), since],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        match last {
            Some(t) => {
                d.push(
                    "novelty",
                    false,
                    format!(
                        "last_spoken_at={} window_hours={}",
                        DateTime::from_timestamp(t, 0)
                            .unwrap_or_default()
                            .to_rfc3339(),
                        config.novelty_window_hours
                    ),
                );
                d.verdict = Verdict::Suppress {
                    reason: "repeated_within_window",
                };
                return Ok(d);
            }
            None => d.push(
                "novelty",
                true,
                format!("new window_hours={}", config.novelty_window_hours),
            ),
        }
    } else {
        d.push("novelty", true, "not_evaluated_preview");
    }
    // 5. Communication budget per channel class per local day.
    if owner {
        d.push("communication_budget", true, "owner_bypass");
    } else if config.autonomous_per_day == u32::MAX {
        d.push("communication_budget", true, "unlimited");
    } else if let Some(conn) = history {
        let (date, start, end) = config.local_day(now);
        let used: u32 = conn.query_row(
            "SELECT count(*) FROM fingerprints WHERE autonomous=1 AND channel_class=?1 AND spoken_at>=?2 AND spoken_at<?3",
            params![class.as_str(), start.timestamp(), end.timestamp()],
            |r| r.get(0),
        )?;
        let passed = used < config.autonomous_per_day;
        d.push(
            "communication_budget",
            passed,
            format!(
                "{} used={used}/{} day={date}",
                class.as_str(),
                config.autonomous_per_day
            ),
        );
        if !passed {
            d.verdict = Verdict::Suppress {
                reason: "communication_budget",
            };
            return Ok(d);
        }
    } else {
        d.push("communication_budget", true, "not_evaluated_preview");
    }
    d.verdict = Verdict::Speak {
        channel_class: class,
    };
    Ok(d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveTime;
    fn t(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }
    #[test]
    fn quiet_boundaries_wrap_midnight() {
        let c = RuntimeConfig::default();
        assert!(!c.is_quiet_time(t(22, 59)));
        assert!(c.is_quiet_time(t(23, 0)));
        assert!(c.is_quiet_time(t(0, 0)));
        assert!(c.is_quiet_time(t(7, 59)));
        assert!(!c.is_quiet_time(t(8, 0)));
        let mut day = c.clone();
        day.quiet_start = t(13, 0);
        day.quiet_end = t(14, 0);
        assert!(!day.is_quiet_time(t(12, 59)));
        assert!(day.is_quiet_time(t(13, 30)));
        assert!(!day.is_quiet_time(t(14, 0)));
        let mut off = c;
        off.quiet_end = off.quiet_start;
        assert!(!off.quiet_hours_enabled());
        assert!((0..24).all(|h| !off.is_quiet_time(t(h, 0))));
    }
    #[test]
    fn fingerprint_normalizes_case_and_whitespace() {
        let mut e: Event =
            serde_json::from_str(include_str!("../../patterns/manual-observation/event.json"))
                .unwrap();
        e.payload.message = "Kapı  açıldı\n".into();
        let a = fingerprint(&e);
        e.payload.message = " kapı açıldı".into();
        assert_eq!(a, fingerprint(&e));
        e.payload.message = "KAPI AÇILDI".into();
        assert_eq!(a, fingerprint(&e));
        e.payload.message = "kapi acildi".into();
        assert_ne!(a, fingerprint(&e));
        e.event_type = OWNER_MESSAGE.into();
        assert_ne!(a, fingerprint(&e));
        assert_eq!(a.len(), 64);
    }
}
