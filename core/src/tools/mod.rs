//! The tool loop (ADR 015, spec interface 1): the model may ask for tools
//! before it answers, through structured output only, so it works the same
//! with every connector.
//!
//! Each round asks the configured connector for one JSON object matching
//! one flat object (`action: final|tool`, the final fields and `tool`/`args`/`why`
//! side by side; no top-level `anyOf`, see [`loop_schema`]):
//! * `{"action":"tool","tool":"<name>","args":{…},"why":"…"}`: core checks the
//!   tool is offered here and its args fit the tool's schema, runs it, and asks
//!   again with `facts.tool_results` extended by `{round, tool, args, result}`
//!   (the result cut to `[tools] max_result_bytes`);
//! * `{"action":"final", …}` (or no `action`): the caller's own answer fields
//!   plus optional `jobs` (owner contexts) and `media` (when a call is
//!   possible).
//!
//! Limits: `[tools] max_rounds` tool rounds and `wall_s` seconds; past either
//! the model is asked once more for a final answer with no tools offered, and
//! anything else is the caller's deterministic fallback. Every call is an
//! audit row `tool_call` (tool, round, args hash, outcome, duration); args,
//! results and the model's `why` stay out of logs, audit and explain.
pub mod jobs;
pub mod local;
pub mod media;
pub mod search;
pub mod sock;

use crate::{audit, behaviour, Core};
use anyhow::Result;
use media::Clip;
use neith_providers::{schema, ComposeRequest, Provider, Usage, UsageRecord};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub use jobs::{Confirm, JobStore};

/// Where a loop runs: what the model may touch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Context {
    /// Replying to the owner (phone message, typed message): every tool.
    Owner,
    /// A behaviour worded by the model (job firing, proactive alert): no
    /// private memory and no job changes.
    Behaviour,
}

/// One tool as offered to the model.
pub struct Tool {
    pub name: &'static str,
    /// Short description for the model (Turkish, like the persona).
    pub description: &'static str,
    pub owner_only: bool,
    /// Offered only when a call instrument can carry the answer.
    pub needs_call: bool,
    pub args: fn() -> Value,
}

/// Every tool (`[tools] offer` selects a subset).
pub fn catalog() -> Vec<Tool> {
    vec![
        Tool {
            name: "web_search",
            description: "İnternette arar; başlık, adres ve kısa özet döner.",
            owner_only: false,
            needs_call: false,
            args: search::search_args,
        },
        Tool {
            name: "fetch_page",
            description: "Bir web sayfasının okunur metnini getirir.",
            owner_only: false,
            needs_call: false,
            args: search::fetch_args,
        },
        Tool {
            name: "weather",
            description: "Evdeki hava durumu: now (şimdi), today (bugün), tomorrow (yarın).",
            owner_only: false,
            needs_call: false,
            args: local::weather_args,
        },
        Tool {
            name: "memory_search",
            description: "Sahibinin eski mesajlarında, hatırlanan bilgilerde ve beğenilerinde arar.",
            owner_only: true,
            needs_call: false,
            args: local::memory_args,
        },
        Tool {
            name: "remember",
            description: "Sahibi hakkında bir bilgiyi ya da tercihi gizli olarak hatırlar.",
            owner_only: true,
            needs_call: false,
            args: local::remember_args,
        },
        Tool {
            name: "create_reminder",
            description: "Belirli bir yerel zamana hatırlatma kurar (at: YYYY-MM-DDTHH:MM, lead: önceden uyarılar, örn. P1D, PT1H). Cevapta zamanı aynen söyle.",
            owner_only: true,
            needs_call: false,
            args: jobs::reminder_args,
        },
        Tool {
            name: "create_job",
            description: "Tekrarlayan iş (kind recurring, cron: 5 alanlı yerel) ya da kendine bir kontrol (kind check, at veya cron) kurar. Cevapta zamanı söyle.",
            owner_only: true,
            needs_call: false,
            args: jobs::job_args,
        },
        Tool {
            name: "list_jobs",
            description: "Etkin hatırlatmaları ve işleri listeler.",
            owner_only: true,
            needs_call: false,
            args: jobs::list_args,
        },
        Tool {
            name: "cancel_job",
            description: "Bir hatırlatmayı ya da işi kimliğiyle iptal eder.",
            owner_only: true,
            needs_call: false,
            args: jobs::cancel_args,
        },
        Tool {
            name: "play_clip",
            description: "Bir şarkıdan telefonda çalınacak kısa bir parça hazırlar; dönen clip_id'yi son cevapta media olarak ekle.",
            owner_only: false,
            needs_call: true,
            args: media::clip_args,
        },
    ]
}

/// What a loop asks for.
pub struct LoopRequest<'a> {
    /// `provider_calls.behaviour` of every round.
    pub behaviour: &'a str,
    pub event_id: Option<Uuid>,
    pub facts: Value,
    /// The caller's final answer as an object schema (properties, required).
    pub final_schema: Value,
    pub max_chars: usize,
    pub context: Context,
    /// Whether a call instrument could carry the answer (`play_clip`, `media`).
    pub call_possible: bool,
}

/// What a loop did. Holds model text only in `value` and `facts`; the rest
/// is codes and IDs.
#[derive(Debug, Default)]
pub struct LoopOutcome {
    /// The final object (schema-valid), or `None`: use the fallback.
    pub value: Option<Value>,
    /// The facts of the last round (with `tool_results`), for a re-ask.
    pub facts: Value,
    pub provider_calls: Vec<i64>,
    /// Connector and outcome of the last model call.
    pub connector: String,
    pub outcome: String,
    pub rounds: u32,
    /// Tool names in call order.
    pub tools: Vec<String>,
    /// `max_rounds` or `wall` when a limit ended the tool rounds.
    pub limit: Option<&'static str>,
    pub clips: Vec<Clip>,
    /// Jobs created by tools or by the final answer's `jobs`.
    pub confirms: Vec<Confirm>,
}
impl LoopOutcome {
    /// The clip a final answer attached as `media`, if it was prepared here.
    pub fn media(&self) -> Option<&Clip> {
        let id = self.value.as_ref()?["media"]["clip_id"].as_str()?;
        self.clips.iter().find(|c| c.clip_id == id)
    }
    /// Audit summary (codes only).
    pub fn summary(&self) -> Value {
        json!({"rounds": self.rounds, "tools": self.tools, "limit": self.limit,
               "provider_calls": self.provider_calls, "outcome": self.outcome,
               "jobs": self.confirms.iter().map(|c| &c.job_id).collect::<Vec<_>>(),
               "clip": self.media().map(|c| &c.clip_id)})
    }
}

/// The final branch: the caller's schema plus `action: final` (optional, so
/// an answer without `action` is final), `jobs` and `media` where allowed.
fn final_branch(req: &LoopRequest<'_>) -> Value {
    let mut s = req.final_schema.clone();
    if !s["properties"].is_object() {
        s["properties"] = json!({});
    }
    s["properties"]["action"] = json!({"type": "string", "enum": ["final"]});
    if req.context == Context::Owner {
        s["properties"]["jobs"] = json!({"type": "array", "items": jobs::final_job_item()});
    }
    if req.call_possible {
        s["properties"]["media"] = json!({"type": ["null", "object"], "additionalProperties": false,
            "required": ["clip_id"], "properties": {"clip_id": {"type": "string", "maxLength": 64}}});
    }
    s
}

/// The loop schema: one flat object (no top-level `anyOf`/`oneOf`, which several
/// connectors' structured-output modes reject). `action` is `final` (or absent)
/// or `tool`; the final fields and the tool fields sit side by side and none is
/// required at this level. Core checks the chosen branch itself: a tool request
/// against the tool's args schema, a final answer against `final_branch`.
pub fn loop_schema(final_branch: &Value, offered: &[Tool]) -> Value {
    let mut props = final_branch["properties"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let names: Vec<&str> = offered.iter().map(|t| t.name).collect();
    props.insert(
        "action".into(),
        json!({"type": "string", "enum": ["final", "tool"]}),
    );
    props.insert("tool".into(), json!({"type": "string", "enum": names}));
    props.insert(
        "args".into(),
        json!({"type": "object", "description": "arguments of the chosen tool"}),
    );
    props.insert("why".into(), json!({"type": "string", "maxLength": 200}));
    let required: Vec<Value> = final_branch["required"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let tools: Vec<Value> = offered
        .iter()
        .map(|t| json!({"tool": t.name, "args": (t.args)()}))
        .collect();
    json!({"type": "object", "additionalProperties": false, "properties": props,
           "description": format!(
               "Either action=\"tool\" with tool, args (matching that tool's schema) and why; \
                or action=\"final\" with all of {}. Tool argument schemas: {}",
               Value::Array(required), Value::Array(tools))})
}

/// Checks a flat-schema answer: a tool request needs `tool`, `args` and an
/// offered name; a final answer must match the final branch.
fn branch_ok(value: &Value, final_only: &Value) -> bool {
    if value["action"] == "tool" {
        value["tool"].is_string() && value["args"].is_object()
    } else {
        let mut v = value.clone();
        if let Some(o) = v.as_object_mut() {
            for k in ["tool", "args", "why"] {
                o.remove(k);
            }
        }
        schema::validate(&v, final_only).is_ok()
    }
}

/// Result bounded to `max` bytes of JSON; a longer one is cut and flagged.
fn bounded(result: Value, max: usize) -> Value {
    let text = result.to_string();
    if text.len() <= max {
        return result;
    }
    let mut cut = text;
    while cut.len() > max.saturating_sub(64) {
        cut.pop();
    }
    json!({"truncated": true, "partial": cut})
}

fn args_hash(args: &Value) -> String {
    Sha256::digest(args.to_string().as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Core {
    /// The tools offered in `context`.
    pub fn offered_tools(&self, context: Context, call_possible: bool) -> Vec<Tool> {
        let t = &self.config.tools;
        if !t.enabled || t.max_rounds == 0 {
            return Vec::new();
        }
        catalog()
            .into_iter()
            .filter(|tool| t.offer.iter().any(|o| o == tool.name))
            .filter(|tool| context == Context::Owner || !tool.owner_only)
            .filter(|tool| call_possible || !tool.needs_call)
            .collect()
    }

    /// Promises the health check a return within `secs` (see `healthy`).
    fn promise(&self, secs: u64) -> Result<()> {
        // `healthy` honours promises up to 310 s ahead.
        let until = self.clock.now().timestamp() + i64::try_from(secs.min(300))? + 5;
        self.conn.execute(
            "UPDATE settings SET value=?1 WHERE key='heartbeat'",
            [until.to_string()],
        )?;
        Ok(())
    }

    /// One structured model call, traced in `provider_calls` (no transaction
    /// open). `(object or None, usage, provider call ID)`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ask_json(
        &mut self,
        provider: &dyn Provider,
        behaviour: &str,
        facts: &Value,
        schema: &Value,
        event_id: Option<Uuid>,
        max_chars: usize,
        timeout: Duration,
    ) -> Result<(Option<Value>, Usage, i64)> {
        self.promise(timeout.as_secs())?;
        let started = Instant::now();
        let req = ComposeRequest::new(behaviour, facts.clone(), max_chars, timeout);
        let (value, usage) = match crate::model::compose_json(provider, &req, schema) {
            Ok((v, usage)) => (Some(v), usage),
            Err(e) => {
                let outcome = format!("fallback_{}", e.kind.as_str());
                let usage = match e.usage {
                    Some(mut u) => {
                        u.outcome = outcome;
                        *u
                    }
                    None => Usage::empty(provider.name(), started.elapsed(), outcome),
                };
                (None, usage)
            }
        };
        let call = behaviour::record_usage(
            &self.conn,
            &UsageRecord {
                at: self.clock.now(),
                behaviour: behaviour.into(),
                event_id,
                usage: usage.clone(),
            },
        )?;
        Ok((value, usage, call))
    }

    /// Runs the tool loop for one answer (see the module docs).
    pub fn tool_loop(
        &mut self,
        provider: &dyn Provider,
        req: LoopRequest<'_>,
    ) -> Result<LoopOutcome> {
        let settings = self.config.tools.clone();
        let offered = self.offered_tools(req.context, req.call_possible);
        let final_only = final_branch(&req);
        let with_tools = loop_schema(&final_only, &offered);
        let timeout = Duration::from_secs(u64::from(self.config.provider.timeout_s));
        let wall = Duration::from_secs(u64::from(settings.wall_s));
        let started = Instant::now();
        let event = req.event_id.map(|e| e.to_string());
        // Facts are an object, so tool results can be added beside them.
        let facts = if req.facts.is_object() {
            req.facts.clone()
        } else {
            json!({"facts": req.facts})
        };
        let mut out = LoopOutcome {
            facts,
            ..LoopOutcome::default()
        };
        if !offered.is_empty() {
            out.facts["tools"] = json!(offered
                .iter()
                .map(|t| json!({"name": t.name, "description": t.description}))
                .collect::<Vec<_>>());
        }
        let mut results: Vec<Value> = Vec::new();
        loop {
            let left = wall.saturating_sub(started.elapsed());
            let tools_allowed = !offered.is_empty() && out.limit.is_none();
            if tools_allowed && out.rounds >= settings.max_rounds {
                out.limit = Some("max_rounds");
            } else if tools_allowed && left < Duration::from_secs(5) {
                out.limit = Some("wall");
            }
            let tools_now = !offered.is_empty() && out.limit.is_none();
            if !tools_now && !offered.is_empty() {
                // Over a limit: one final answer, no tools.
                if let Some(map) = out.facts.as_object_mut() {
                    map.remove("tools");
                }
                out.facts["tools_exhausted"] = json!(true);
            }
            let schema = if tools_now { &with_tools } else { &final_only };
            let call_timeout = if tools_now {
                timeout.min(left)
            } else {
                timeout
            };
            let (value, usage, call) = self.ask_json(
                provider,
                req.behaviour,
                &out.facts,
                schema,
                req.event_id,
                req.max_chars,
                call_timeout,
            )?;
            out.provider_calls.push(call);
            out.connector = usage.connector.clone();
            out.outcome = usage.outcome.clone();
            let Some(mut value) = value else {
                return Ok(out);
            };
            if !branch_ok(&value, &final_only) {
                out.outcome = "fallback_invalid".into();
                return Ok(out);
            }
            if value["action"] != "tool" {
                if let Some(o) = value.as_object_mut() {
                    for k in ["tool", "args", "why"] {
                        o.remove(k);
                    }
                }
                // Final (validated by the connector; re-checked by the caller).
                self.final_jobs(&req, &value, event.as_deref(), &mut out)?;
                out.value = Some(value);
                return Ok(out);
            }
            if !tools_now {
                // A tool request when none was offered is not a final answer.
                out.outcome = "fallback_invalid".into();
                return Ok(out);
            }
            out.rounds += 1;
            let name = value["tool"].as_str().unwrap_or("").to_owned();
            let args = value["args"].clone();
            let tool_timeout = wall
                .saturating_sub(started.elapsed())
                .max(Duration::from_secs(1));
            let result = match offered.iter().find(|t| t.name == name) {
                Some(tool) if schema::validate(&args, &(tool.args)()).is_ok() => {
                    self.run_tool(&name, &args, event.as_deref(), tool_timeout, &mut out)?
                }
                found => {
                    // Rejected before running; still one audited call.
                    let code = if found.is_some() {
                        "invalid_args"
                    } else {
                        "unknown_tool"
                    };
                    let detail = json!({"tool": if found.is_some() {name.as_str()} else {"unknown"},
                                        "round": out.rounds, "args_sha256": args_hash(&args),
                                        "outcome": code, "duration_ms": 0});
                    audit(
                        &self.conn,
                        self.clock.now(),
                        "tool_call",
                        event.as_deref(),
                        None,
                        Some(&detail.to_string()),
                    )?;
                    (json!({"ok": false, "error": code}), code.into())
                }
            };
            out.tools.push(name.clone());
            results.push(json!({"round": out.rounds, "tool": name, "args": args,
                                "result": bounded(result.0, settings.max_result_bytes)}));
            out.facts["tool_results"] = json!(results);
        }
    }

    /// Runs one tool (offered, args valid) and writes its `tool_call` audit
    /// row. `(result, outcome code)`.
    fn run_tool(
        &mut self,
        name: &str,
        args: &Value,
        event_id: Option<&str>,
        timeout: Duration,
        out: &mut LoopOutcome,
    ) -> Result<(Value, String)> {
        let started = Instant::now();
        let settings = self.config.tools.clone();
        let search_timeout = timeout.min(Duration::from_secs(u64::from(settings.search_timeout_s)));
        let media_timeout = timeout.min(Duration::from_secs(u64::from(settings.media_timeout_s)));
        let (result, outcome) = match name {
            "web_search" => {
                self.promise(search_timeout.as_secs())?;
                search::web_search(&settings, args, search_timeout)
            }
            "fetch_page" => {
                self.promise(search_timeout.as_secs())?;
                search::fetch_page(&settings, args, search_timeout)
            }
            "weather" => self.tool_weather(args)?,
            "memory_search" => self.tool_memory_search(args, event_id)?,
            "remember" => self.tool_remember(args, event_id)?,
            "create_reminder" | "create_job" => {
                let kind = if name == "create_reminder" {
                    "reminder"
                } else {
                    args["kind"].as_str().unwrap_or("")
                };
                let (r, code, confirm) = self.tool_create_job(kind, args, event_id)?;
                out.confirms.extend(confirm);
                (r, code)
            }
            "list_jobs" => self.tool_list_jobs()?,
            "cancel_job" => self.tool_cancel_job(args)?,
            "play_clip" => {
                self.promise(media_timeout.as_secs())?;
                let (r, code, clip) = media::play_clip(&settings, args, media_timeout);
                out.clips.extend(clip);
                (r, code)
            }
            _ => (
                json!({"ok": false, "error": "unknown_tool"}),
                "unknown_tool".into(),
            ),
        };
        let detail = json!({"tool": name, "round": out.rounds, "args_sha256": args_hash(args),
                            "outcome": outcome, "duration_ms": started.elapsed().as_millis() as u64});
        audit(
            &self.conn,
            self.clock.now(),
            "tool_call",
            event_id,
            None,
            Some(&detail.to_string()),
        )?;
        Ok((result, outcome))
    }

    /// The final answer's `jobs` (owner contexts): each validated and created
    /// like the `create_*` tools, at most five, audited as `tool_call` rows.
    fn final_jobs(
        &mut self,
        req: &LoopRequest<'_>,
        value: &Value,
        event_id: Option<&str>,
        out: &mut LoopOutcome,
    ) -> Result<()> {
        if req.context != Context::Owner {
            return Ok(());
        }
        let Some(items) = value["jobs"].as_array() else {
            return Ok(());
        };
        for item in items.iter().take(5) {
            let started = Instant::now();
            let kind = item["kind"]
                .as_str()
                .unwrap_or(if item["cron"].is_string() {
                    "recurring"
                } else {
                    "reminder"
                });
            let (_, outcome, confirm) = self.tool_create_job(kind, item, event_id)?;
            out.confirms.extend(confirm);
            let detail = json!({"tool": "final_jobs", "round": out.rounds, "args_sha256": args_hash(item),
                                "outcome": outcome, "duration_ms": started.elapsed().as_millis() as u64});
            audit(
                &self.conn,
                self.clock.now(),
                "tool_call",
                event_id,
                None,
                Some(&detail.to_string()),
            )?;
        }
        Ok(())
    }

    /// `machinectl tools call <name> <args-json>`: runs one tool directly in
    /// the owner context (diagnostics), audited like a loop call. The result is
    /// printed for the owner only.
    pub fn call_tool(&mut self, name: &str, args: &Value) -> Result<Value> {
        let offered = self.offered_tools(Context::Owner, true);
        let started = Instant::now();
        let Some(tool) = offered.iter().find(|t| t.name == name) else {
            return Ok(json!({"action": "tool_call", "tool": name, "outcome": "not_offered"}));
        };
        if schema::validate(args, &(tool.args)()).is_err() {
            return Ok(json!({"action": "tool_call", "tool": name, "outcome": "invalid_args"}));
        }
        let mut out = LoopOutcome::default();
        let wall = Duration::from_secs(u64::from(self.config.tools.wall_s));
        let (result, outcome) = self.run_tool(name, args, None, wall, &mut out)?;
        Ok(
            json!({"action": "tool_call", "tool": name, "outcome": outcome,
                  "duration_ms": started.elapsed().as_millis() as u64, "result": result}),
        )
    }

    /// `machinectl tools`: the configuration and the offered tools per context.
    pub fn tools_status(&self) -> Value {
        let names = |c, call| {
            self.offered_tools(c, call)
                .iter()
                .map(|t| t.name)
                .collect::<Vec<_>>()
        };
        let t = &self.config.tools;
        json!({"action": "tools", "enabled": t.enabled, "max_rounds": t.max_rounds,
               "wall_s": t.wall_s, "max_result_bytes": t.max_result_bytes,
               "compose_behaviours": t.compose_behaviours,
               "owner": names(Context::Owner, true), "behaviour": names(Context::Behaviour, true)})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn schemas_are_valid_request_schemas_and_examples_are_final() {
        let req = LoopRequest {
            behaviour: "x",
            event_id: None,
            facts: json!({}),
            final_schema: json!({"type": "object", "additionalProperties": false,
                                 "required": ["text"], "properties": {"text": {"type": "string"}}}),
            max_chars: 100,
            context: Context::Owner,
            call_possible: true,
        };
        let f = final_branch(&req);
        let s = loop_schema(&f, &catalog());
        schema::check_schema(&s).unwrap();
        assert!(s.to_string().len() < schema::MAX_SCHEMA_BYTES);
        let example = schema::example(&s);
        assert_eq!(example["action"], "final");
        assert!(example["media"].is_null());
        assert!(s.get("anyOf").is_none() && s.get("oneOf").is_none());
        assert!(schema::validate(&json!({"text": "a"}), &s).is_ok());
        assert!(branch_ok(&json!({"text": "a"}), &f));
        assert!(!branch_ok(&json!({"action": "final"}), &f));
        let tool = json!({"action": "tool", "tool": "weather", "args": {"when": "now"}, "why": ""});
        assert!(schema::validate(&tool, &s).is_ok() && branch_ok(&tool, &f));
        assert!(!branch_ok(&json!({"action": "tool", "text": "a"}), &f));
        for t in catalog() {
            schema::check_schema(&(t.args)()).unwrap();
            assert!(crate::config::TOOL_NAMES.contains(&t.name));
        }
        assert_eq!(catalog().len(), crate::config::TOOL_NAMES.len());
    }
    #[test]
    fn results_are_bounded() {
        let big = json!({"text": "ş".repeat(5000)});
        let b = bounded(big, 4096);
        assert_eq!(b["truncated"], true);
        assert!(b.to_string().len() <= 4096 + 64);
        assert_eq!(bounded(json!({"a": 1}), 4096), json!({"a": 1}));
    }
}
