//! Reminders and jobs as tools (spec interface 2), through the [`JobStore`]
//! seam. Core validates the job spec the model wrote (title, a future local
//! time or a 5-field cron, leads, hints) before anything is stored; the store
//! (agent R's `core/src/jobs.rs` at integration) schedules and fires them.
//!
//! Until the integrator binds the real store, `impl JobStore for Core` below is
//! a stub that keeps jobs in `behaviour_state('job_stub', id)`: they are listed
//! and cancelled but never fire.
use crate::{behaviour, Core, RuntimeConfig};
use anyhow::Result;
use chrono::{DateTime, Datelike, NaiveDateTime, Utc};
use serde_json::{json, Value};
use uuid::Uuid;

/// The jobs side of spec interface 2, as the tools need it.
///
/// * `kind`: `reminder`, `recurring` or `check`.
/// * `spec`: a validated spec object `{title, at | cron, lead?, channel_hint?,
///   urgency?, note?}` (see [`validate_spec`]).
/// * `created_by`: `owner` (counts as owner traffic) or `model` (autonomous,
///   budgeted); `config` is not used by tools.
/// * `event_id`: the event whose loop created the job.
pub trait JobStore {
    fn job_create(
        &mut self,
        kind: &str,
        spec: &Value,
        created_by: &str,
        event_id: Option<&str>,
    ) -> Result<String>;
    /// Jobs as `{id, kind, created_by, state, spec}` objects, newest first;
    /// only `active` ones when `active_only`.
    fn job_list(&self, active_only: bool) -> Result<Vec<Value>>;
    /// `true` when an active job was cancelled.
    fn job_cancel(&mut self, id: &str) -> Result<bool>;
}

/// `behaviour_state` namespace of the stub store.
const STUB: &str = "job_stub";

/// STUB (replace at integration with `Core::create_job`, `Core::jobs` and
/// `Core::cancel_job` from `core/src/jobs.rs`).
impl JobStore for Core {
    fn job_create(
        &mut self,
        kind: &str,
        spec: &Value,
        created_by: &str,
        event_id: Option<&str>,
    ) -> Result<String> {
        let id = Uuid::new_v4().to_string();
        let row = json!({"id": id, "kind": kind, "created_by": created_by, "state": "active",
                         "spec": spec, "event_id": event_id,
                         "created_at": self.clock.now().timestamp()});
        behaviour::state_set(&self.conn, STUB, &id, &row.to_string())?;
        Ok(id)
    }
    fn job_list(&self, active_only: bool) -> Result<Vec<Value>> {
        let rows: Vec<String> = self
            .conn
            .prepare("SELECT value FROM behaviour_state WHERE behaviour=?1")?
            .query_map([STUB], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut jobs: Vec<Value> = rows
            .iter()
            .filter_map(|r| serde_json::from_str::<Value>(r).ok())
            .filter(|j| !active_only || j["state"] == "active")
            .collect();
        jobs.sort_by_key(|j| std::cmp::Reverse(j["created_at"].as_i64().unwrap_or(0)));
        Ok(jobs)
    }
    fn job_cancel(&mut self, id: &str) -> Result<bool> {
        let Some(row) = behaviour::state_get(&self.conn, STUB, id)? else {
            return Ok(false);
        };
        let mut job: Value = serde_json::from_str(&row)?;
        if job["state"] != "active" {
            return Ok(false);
        }
        job["state"] = json!("cancelled");
        behaviour::state_set(&self.conn, STUB, id, &job.to_string())?;
        Ok(true)
    }
}

/// A created job the reply must restate.
#[derive(Debug, Clone, PartialEq)]
pub struct Confirm {
    pub job_id: String,
    pub kind: String,
    /// Local `HH:MM` of `at`, when the job has one.
    pub hhmm: Option<String>,
    /// E.g. `3 Kasım 09:00`.
    pub when: String,
}

fn job_properties(kinds: Option<&[&str]>) -> Value {
    let mut props = json!({
        "title": {"type": "string", "minLength": 1, "maxLength": 120},
        "at": {"type": "string", "maxLength": 25},
        "cron": {"type": "string", "maxLength": 64},
        "lead": {"type": "array", "items": {"type": "string", "maxLength": 16}},
        "channel_hint": {"type": "string", "enum": ["any", "print", "call"]},
        "urgency": {"type": "string", "enum": ["normal", "urgent"]},
        "note": {"type": "string", "maxLength": 500},
    });
    if let Some(kinds) = kinds {
        props["kind"] = json!({"type": "string", "enum": kinds});
    }
    props
}
pub fn reminder_args() -> Value {
    let mut props = job_properties(None);
    if let Some(p) = props.as_object_mut() {
        p.remove("cron");
    }
    json!({"type": "object", "additionalProperties": false, "required": ["title", "at"],
           "properties": props})
}
pub fn job_args() -> Value {
    json!({"type": "object", "additionalProperties": false, "required": ["kind", "title"],
           "properties": job_properties(Some(&["recurring", "check"]))})
}
/// One element of a final answer's `jobs` array.
pub fn final_job_item() -> Value {
    json!({"type": "object", "additionalProperties": false, "required": ["title"],
           "properties": job_properties(Some(&["reminder", "recurring", "check"]))})
}
pub fn list_args() -> Value {
    json!({"type": "object", "additionalProperties": false, "properties": {}})
}
pub fn cancel_args() -> Value {
    json!({"type": "object", "additionalProperties": false, "required": ["id"],
           "properties": {"id": {"type": "string", "minLength": 1, "maxLength": 64}}})
}

fn parse_local(s: &str) -> Option<NaiveDateTime> {
    let s = s.trim().replace(' ', "T");
    ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M"]
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(&s, f).ok())
}
/// 5 fields of `[0-9*,/-]` (the store parses them for real).
fn plausible_cron(s: &str) -> bool {
    let fields: Vec<&str> = s.split_whitespace().collect();
    fields.len() == 5
        && fields.iter().all(|f| {
            f.len() <= 20
                && f.bytes()
                    .all(|c| c.is_ascii_digit() || b"*,/-".contains(&c))
        })
}
/// `P[nD][T[nH][nM]]`, not empty, e.g. `P1D`, `PT1H`, `PT15M`.
fn iso_duration(s: &str) -> bool {
    let Some(rest) = s.strip_prefix('P') else {
        return false;
    };
    let (date, time) = match rest.split_once('T') {
        Some((d, t)) => (d, Some(t)),
        None => (rest, None),
    };
    let units = |part: &str, allowed: &[char]| -> Option<usize> {
        let mut n = 0;
        let mut digits = 0;
        let mut seen = Vec::new();
        for c in part.chars() {
            if c.is_ascii_digit() {
                digits += 1;
            } else if allowed.contains(&c) && digits > 0 && !seen.contains(&c) {
                seen.push(c);
                n += 1;
                digits = 0;
            } else {
                return None;
            }
        }
        (digits == 0).then_some(n)
    };
    let Some(days) = units(date, &['D']) else {
        return false;
    };
    match time {
        None => days > 0,
        Some(t) => units(t, &['H', 'M']).is_some_and(|n| n > 0),
    }
}

/// Validates a job spec against interface 2 for `kind` and returns the stored
/// spec. Errors are short codes for the model.
pub fn validate_spec(
    config: &RuntimeConfig,
    now: DateTime<Utc>,
    kind: &str,
    args: &Value,
) -> Result<(Value, Option<NaiveDateTime>), &'static str> {
    let title = args["title"].as_str().map(str::trim).unwrap_or("");
    if title.is_empty() || title.chars().count() > 120 || title.chars().any(char::is_control) {
        return Err("invalid_title");
    }
    let at = match args.get("at").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => Some(v.as_str().and_then(parse_local).ok_or("invalid_at")?),
    };
    let cron = match args.get("cron").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => Some(
            v.as_str()
                .filter(|c| plausible_cron(c))
                .ok_or("invalid_cron")?,
        ),
    };
    match (kind, &at, cron) {
        ("reminder", Some(_), None) | ("recurring", None, Some(_)) => {}
        ("check", Some(_), None) | ("check", None, Some(_)) => {}
        ("reminder", ..) => return Err("reminder_needs_at"),
        ("recurring", ..) => return Err("recurring_needs_cron"),
        ("check", ..) => return Err("check_needs_at_or_cron"),
        _ => return Err("invalid_kind"),
    }
    if let Some(at) = at {
        let local = now.with_timezone(&config.timezone).naive_local();
        if at <= local {
            return Err("at_in_past");
        }
        if at > local + chrono::TimeDelta::days(400) {
            return Err("at_too_far");
        }
    }
    let lead: Vec<String> = match args.get("lead").filter(|v| !v.is_null()) {
        None => Vec::new(),
        Some(v) => {
            let items = v.as_array().ok_or("invalid_lead")?;
            if items.len() > 4 {
                return Err("invalid_lead");
            }
            items
                .iter()
                .map(|i| {
                    i.as_str()
                        .filter(|s| iso_duration(s))
                        .map(str::to_owned)
                        .ok_or("invalid_lead")
                })
                .collect::<Result<_, _>>()?
        }
    };
    let pick = |key: &str, allowed: &[&str], default: &str| -> Result<String, &'static str> {
        match args.get(key).filter(|v| !v.is_null()) {
            None => Ok(default.to_owned()),
            Some(v) => v
                .as_str()
                .filter(|s| allowed.contains(s))
                .map(str::to_owned)
                .ok_or("invalid_hint"),
        }
    };
    let channel_hint = pick("channel_hint", &["any", "print", "call"], "any")?;
    let urgency = pick("urgency", &["normal", "urgent"], "normal")?;
    let note = args["note"].as_str().map(|n| super::sock::cut(n, 500));
    let mut spec = json!({"title": title, "lead": lead, "channel_hint": channel_hint,
                          "urgency": urgency});
    if let Some(at) = at {
        spec["at"] = json!(at.format("%Y-%m-%dT%H:%M").to_string());
    }
    if let Some(cron) = cron {
        spec["cron"] = json!(cron.split_whitespace().collect::<Vec<_>>().join(" "));
    }
    if let Some(note) = note {
        spec["note"] = json!(note);
    }
    Ok((spec, at))
}

fn when_text(at: Option<NaiveDateTime>, spec: &Value) -> String {
    match at {
        Some(at) => format!(
            "{} {} {}",
            at.day(),
            behaviour::MONTHS[at.month0() as usize],
            at.format("%H:%M")
        ),
        None => format!("cron {}", spec["cron"].as_str().unwrap_or("")),
    }
}

impl Core {
    /// Validates and stores one job; `(result for the model, outcome, confirm)`.
    pub(crate) fn tool_create_job(
        &mut self,
        kind: &str,
        args: &Value,
        event_id: Option<&str>,
    ) -> Result<(Value, String, Option<Confirm>)> {
        let now = self.clock.now();
        let (spec, at) = match validate_spec(&self.config, now, kind, args) {
            Ok(v) => v,
            Err(code) => return Ok((json!({"ok": false, "error": code}), code.into(), None)),
        };
        // Owner reminders and recurring jobs count as owner traffic; checks the
        // model sets for itself are autonomous (spec interface 2).
        let created_by = if kind == "check" { "model" } else { "owner" };
        let id = self.job_create(kind, &spec, created_by, event_id)?;
        let when = when_text(at, &spec);
        let confirm = Confirm {
            job_id: id.clone(),
            kind: kind.into(),
            hhmm: at.map(|t| t.format("%H:%M").to_string()),
            when: when.clone(),
        };
        Ok((
            json!({"ok": true, "job_id": id, "kind": kind, "when": when,
                   "restate": "Cevap metninde zamanı aynen söyle."}),
            "ok".into(),
            Some(confirm),
        ))
    }
    pub(crate) fn tool_list_jobs(&self) -> Result<(Value, String)> {
        let jobs: Vec<Value> = self
            .job_list(true)?
            .iter()
            .take(20)
            .map(|j| {
                json!({"id": j["id"], "kind": j["kind"], "title": j["spec"]["title"],
                       "at": j["spec"]["at"], "cron": j["spec"]["cron"], "state": j["state"]})
            })
            .collect();
        Ok((json!({"ok": true, "jobs": jobs}), "ok".into()))
    }
    pub(crate) fn tool_cancel_job(&mut self, args: &Value) -> Result<(Value, String)> {
        let id = args["id"].as_str().unwrap_or("");
        if id.is_empty() || id.len() > 64 {
            return Ok((
                json!({"ok": false, "error": "invalid_id"}),
                "invalid_id".into(),
            ));
        }
        let cancelled = self.job_cancel(id)?;
        Ok((
            json!({"ok": true, "cancelled": cancelled}),
            if cancelled { "ok" } else { "not_found" }.into(),
        ))
    }
}

/// The reply text with every created job's time restated: when the model did
/// not mention a job's `HH:MM`, a short line is appended (spec: the reply must
/// restate the time).
pub fn restate(text: &str, confirms: &[Confirm]) -> String {
    let mut out = text.trim().to_owned();
    for c in confirms {
        let mentioned = c.hhmm.as_deref().is_some_and(|h| out.contains(h));
        if !mentioned && c.hhmm.is_some() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("Not: {}.", c.when));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn durations_and_cron() {
        for ok in ["P1D", "PT1H", "PT15M", "P1DT2H", "PT1H30M"] {
            assert!(iso_duration(ok), "{ok}");
        }
        for bad in ["P", "PT", "1D", "P1H", "PT1D", "P1D1D", "PTH", "P-1D"] {
            assert!(!iso_duration(bad), "{bad}");
        }
        assert!(plausible_cron("0 9 * * 1-5"));
        assert!(plausible_cron("*/15 8-22 * * *"));
        assert!(!plausible_cron("0 9 * *"));
        assert!(!plausible_cron("@daily"));
    }
    #[test]
    fn specs_are_validated() {
        let c = RuntimeConfig::default();
        let now: DateTime<Utc> = "2026-11-02T09:00:00Z".parse().unwrap(); // 12:00 local
        let (spec, at) = validate_spec(
            &c,
            now,
            "reminder",
            &json!({"title": " Dişçi ", "at": "2026-11-03 09:30", "lead": ["P1D", "PT1H"]}),
        )
        .unwrap();
        assert_eq!(spec["title"], "Dişçi");
        assert_eq!(spec["at"], "2026-11-03T09:30");
        assert_eq!(spec["channel_hint"], "any");
        assert_eq!(when_text(at, &spec), "3 Kasım 09:30");
        let err = |kind: &str, v: Value| validate_spec(&c, now, kind, &v).unwrap_err();
        assert_eq!(
            err("reminder", json!({"title": "x", "at": "2026-11-02T11:00"})),
            "at_in_past"
        );
        assert_eq!(err("reminder", json!({"title": "x"})), "reminder_needs_at");
        assert_eq!(
            err("recurring", json!({"title": "x", "cron": "bad"})),
            "invalid_cron"
        );
        assert_eq!(
            err(
                "reminder",
                json!({"title": "x", "at": "2026-11-03T09:00", "lead": ["soon"]})
            ),
            "invalid_lead"
        );
        assert_eq!(
            err("other", json!({"title": "x", "at": "2026-11-03T09:00"})),
            "invalid_kind"
        );
        assert!(validate_spec(
            &c,
            now,
            "recurring",
            &json!({"title": "Çöp", "cron": "0  21 * * 2"})
        )
        .is_ok());
    }
    #[test]
    fn restating_appends_only_missing_times() {
        let c = Confirm {
            job_id: "j".into(),
            kind: "reminder".into(),
            hhmm: Some("09:30".into()),
            when: "3 Kasım 09:30".into(),
        };
        assert_eq!(
            restate("Yarın 09:30.", std::slice::from_ref(&c)),
            "Yarın 09:30."
        );
        assert_eq!(restate("Tamam.", &[c]), "Tamam.\nNot: 3 Kasım 09:30.");
    }
}
