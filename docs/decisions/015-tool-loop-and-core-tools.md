# ADR 015: the tool loop and the core tools

Status: accepted 2026-11-01 (capabilities batch 1, agent K; spec [tasks/capabilities-batch1.md](../tasks/capabilities-batch1.md) section K and fixed interfaces 1–5). Extends ADR 008 (compose step), ADR 013 (structured output) and ADR 014 (disposition). The job store is ADR 016, the search service ADR 017, the media service ADR 018, the telephony segments ADR 019.

## Context

The owner will write a long behaviour backlog that needs more than wording: reminders a day ahead, answers that need the web, "close the windows" alerts, 30 seconds of a song on the phone followed by "beğendin mi?". The model must be able to *do* a few bounded things before it answers. Principles stay binding (vision §4, m4-batch2): "the model" is whatever connector `config/neith.toml` selects, so tools cannot depend on a vendor's native tool-calling; Neith stays asynchronous and eerie; *when* stays deterministic and policy-bounded, the model chooses *within* the envelope, and every step is in `machinectl explain`.

Owner decision 2026-11-01: weather is no longer injected into every prompt. It is a tool the model calls when asked or when a behaviour needs it; the daily summary keeps a weather line only with `[behaviours] summary_weather = true`.

## Decision

### The loop runs on structured output only

`core/src/tools/` asks the configured connector, through ADR 013's `Output::Json`, for one object matching

```json
{"type": "object", "properties": {<final fields>, "action": "final|tool", "tool": <offered names>, "args": {}, "why": ""}}
```

- **final branch** (first, so example-answering connectors such as `fake` answer at once): the caller's own answer schema (the phone disposition, or `{"text"}` in the compose step) plus `action: "final"` (optional, so an answer without `action` is final and pre-ADR-015 canned values still work), `jobs` (owner contexts: interface 2 job specs) and `media` (`{"clip_id"}`, only when a call could carry the answer).
- **one tool branch per offered tool**: `{"action":"tool","tool":<const name>,"args":<the tool's own JSON schema>,"why":<≤200 chars>}`.

A tool answer is re-checked by core (offered here, args valid against the tool schema; a lenient connector cannot smuggle anything past it), executed, and the model is asked again with `facts.tool_results` extended by `{round, tool, args, result}`. The result is cut to `[tools] max_result_bytes` (default 4 KiB; a longer one becomes `{"truncated": true, "partial": …}`). The offered tools travel in `facts.tools` as `{name, description}`; the schema carries their argument schemas. Every connector therefore sees the same thing: `fake` (example = final), `claude-code` (schema to `--json-schema`), `openai-compatible` (`response_format`, or the prompt alone with `none`). Integration change (2026-11-01): the first live call failed because the `claude-code` connector's structured output rejects a top-level `anyOf` (`input_schema does not support oneOf, allOf, or anyOf at the top level`); several other providers' strict modes have the same rule. The loop schema is therefore one flat object with `action`, the final fields and `tool`/`args`/`why` side by side and nothing required at the top; core checks the chosen branch itself (tool args against the tool's schema, a final answer against the final branch) and treats a mismatch as `fallback_invalid`. The tool argument schemas travel in the schema's `description`.

Limits (`[tools]`): `max_rounds` (4) tool rounds, `wall_s` (180) seconds of wall time. When a limit is reached (or less than 5 s are left) the model is asked **once** more with the final branch only and `facts.tools_exhausted = true`; anything but a valid final answer is the caller's deterministic fallback (phone: first offered printer, `Duydum. Not ettim.`; compose: the behaviour's fallback text). Each model call's deadline is the provider timeout, cut to the remaining wall time while tools are still offered. Before every model call and every slow tool the loop writes the health promise (`now + deadline + 5 s`, at most 305 s), as the compose step does.

### Where the loop runs

- **Phone dispositions** (`Core::dispose`): always, in the owner context. The key-9 re-ask stays a final-only ask but sees the tool results. The `disposition` audit row gains `model.tools` = `{rounds, tools, limit, provider_calls, outcome, jobs, clip}`; `provider_calls` has one row per round, all with behaviour `phone_disposition`.
- **Compose step** (`Core::compose`): behaviours listed in `[tools] compose_behaviours` (default `owner_reply`, `job_fire`, `proactive_alert`; `.` and `_` are equivalent, so R's `job.fire` matches) ask for `{"text"}` through the loop instead of plain text. `owner_reply` runs in the owner context, everything else in the behaviour context. An empty or missing text is the behaviour's fallback text (`Composition.outcome = fallback_empty`); the `composed` audit row gains `tools`. Other behaviours (daily summary, pattern notice) keep the plain-text call.

### Contexts and tools

| Tool | Context | What it does |
| --- | --- | --- |
| `web_search` `{q, n?}` | any | interface 3 `search` (`lang` = `[tools] search_lang`), ≤ 8 results, title/url/snippet cut |
| `fetch_page` `{url, max_chars?}` | any | interface 3 `fetch`; core rejects non-http(s) URLs before the socket; the service does the SSRF guard, robots and extraction; ≤ 3500 characters |
| `weather` `{when: now\|today\|tomorrow}` | any | the cached reading (`weather::facts`): now = description, temperature, stale flag; today adds min/max/precipitation; tomorrow = `no_forecast_for_tomorrow` until the cache holds a forecast |
| `memory_search` `{query?, days?, kind?}` | owner | past owner messages (typed or spoken, not yet redacted, not the current one) and private `remembered`/`taste` episodes, newest first, 6 each |
| `remember` `{fact, kind?}` | owner | private episode `remembered` `{kind: fact\|preference, fact}`, expires with `episodes_days` |
| `create_reminder` `{title, at, lead?, channel_hint?, urgency?, note?}` | owner | job kind `reminder`, `created_by: owner` |
| `create_job` `{kind: recurring\|check, title, at\|cron, …}` | owner | `recurring` → `owner`; `check` → `model` (autonomous, budgeted) |
| `list_jobs`, `cancel_job {id}` | owner | through `JobStore` |
| `play_clip` `{query, seconds?, source?}` | any, only when a call could carry the answer | interface 4 `clip` (`start: auto`, `source` = arg or `[tools] media_source`); the clip is kept for the final `media` |

`[tools] offer` narrows the set; `enabled = false` or `max_rounds = 0` means one final ask with no tools (the final branch alone is sent).

### Jobs through a seam

`core/src/tools/jobs.rs` defines

```rust
pub trait JobStore {
    fn job_create(&mut self, kind: &str, spec: &Value, created_by: &str, event_id: Option<&str>) -> Result<String>;
    fn job_list(&self, active_only: bool) -> Result<Vec<Value>>;   // {id, kind, created_by, state, spec}
    fn job_cancel(&mut self, id: &str) -> Result<bool>;
}
```

and implements it **for `Core` as a stub** that keeps jobs in `behaviour_state('job_stub', id)` (listed and cancelled, never fired). The integrator replaces the three bodies with agent R's `Core::create_job` / `Core::jobs` / `Core::cancel_job` (ADR 016). Core validates every spec before the store sees it: title 1–120 characters; `reminder` needs `at`, `recurring` needs `cron`, `check` one of both; `at` is a local `YYYY-MM-DDTHH:MM[:SS]` strictly in the future and at most 400 days ahead; `cron` is 5 fields of `[0-9*,/-]` (the store parses it for real); `lead` ≤ 4 ISO durations `P[nD][T[nH][nM]]`; `channel_hint` `any|print|call`; `urgency` `normal|urgent`; `note` ≤ 500 characters. Errors are codes the model sees (`at_in_past`, `invalid_cron`, …). The final answer's `jobs` array (≤ 5) is handled the same way (kind defaults to `recurring` with `cron`, else `reminder`).

**Restating.** The persona tells the model to say the time back. Core guarantees it: when a created job's `HH:MM` is not in the reply text, `Not: <d Ay HH:MM>.` is appended (`tools::jobs::restate`). A reply that confirms a job is never silenced by the dice.

### Clips become an interactive call

A final answer on a **call** instrument with `media.clip_id` of a clip prepared in this loop turns the reply into interface 5 segments: the reply text spoken (if any), 500 ms pause, `clips/<path>`, 600 ms pause, `Beğendin mi? Evet için 1, hayır için 2.`, `collect {max_digits 1, timeout_s 8, valid "12"}`. On a printer, or with an unknown clip ID, `media` is ignored. The clip (`clip_id, path, title, artist, source`) is kept in `behaviour_state('clip', event_id)` with the reply.

Contracts: `MessageIntent` and `CallIntent` gain optional `segments: [CallSegment]` (`{"tts"}`, `{"audio"}`, `{"pause_ms"}`, `{"collect"}`), omitted when unset so every existing payload is byte-identical. `CallSegment::validate_all`: 1–16 segments, ≤ 1000 spoken characters in total, no control characters, clip paths `clips/` + `[A-Za-z0-9._-]` components ending `.wav` (no `..`, no hidden files, ≤ 200 bytes), pauses ≤ 10 s, at most one collect (1–8 digits, 1–30 s, `valid` ⊂ `0-9*#`). `MessageIntent::new(text, privacy)` is the plain constructor. The `speech` driver renders segments (spoken parts normalized like plain text; `text` = the spoken parts joined, for the preview and older daemons; preview marks `[klip …]`, `[tuş 12]`). The `telephony` transport sends `segments` in the call request and keeps `text`; the response's `collected` (DTMF only, ≤ 16) and per-segment timings (numbers and a `kind` code only) go into the receipt detail of segment calls.

**Taste.** When a delivered call's receipt has `collected` and a clip is attached, the completion transaction writes a private episode `taste` `{clip_id, title, artist, source, answer: liked|disliked|none}` and an audit row `taste` `{answer, clip_id}`. `memory_search` finds tastes; `memory`/`explain` show the episode as `redacted_private`.

### Audit and privacy

Every tool request writes an audit row `tool_call` with the event ID (none for `machinectl tools call`) and `{tool, round, args_sha256 (first 8 bytes), outcome, duration_ms}`; requests rejected before running (`invalid_args`, `unknown_tool`, the tool then named `unknown`) too, and each final-answer job as tool `final_jobs`. Arguments, results and the model's `why` are never logged, audited or explained; they live only in the facts handed to the connector for that answer. Logs keep the existing per-step summaries (no text). Search queries and page text also stay out of the search service's logs (ADR 017).

### Weather

`weather` left the default facts: phone dispositions and owner replies no longer carry it; the daily summary carries it (and its fallback prints the weather line) only with `[behaviours] summary_weather = true`. The persona forbids weather small talk; weather is mentioned when asked or when an alert needs it (the proactive check is ADR 016).

### Persona

`patterns/persona/neith.md` gains a tools section: ask for a tool only when needed, few rounds, short queries; tools are quiet helpers and never named ("internette buldum" yes, "araç/tool/arama motoru/veritabanı" never); restate reminder times; attach `media` after `play_clip` for a phone answer and leave the question to Neith; private memory is used only in the reply to the owner; with `tools_exhausted` answer with what is there. Still vendor-neutral.

### Commands and configuration

`machinectl tools` prints the configuration and the tools offered per context; `machinectl tools call <name> '<args-json>'` runs one tool in the owner context (diagnostics; the result goes to the owner's terminal only, the call is audited). `[tools]`: `enabled`, `max_rounds` (0..8), `max_result_bytes` (512..16384), `wall_s` (10..600), `offer`, `compose_behaviours`, `search_socket`, `search_lang`, `search_timeout_s` (1..120), `media_socket`, `media_timeout_s` (1..300), `media_source` (`local|yt-dlp|any`). `[behaviours] summary_weather`. Sockets default to `/run/neith/search.sock` and `/run/neith/media.sock`, i.e. `var/run/` on the host, which Compose already mounts; core needs no new mount (it never reads clip audio).

## Consequences

- A phone reply can now cost several model calls (one per round plus the final); `machinectl provider usage` counts each. With `fake` nothing changes: the example answer is final at once, and the owner-reply fallback text prints (acceptance asserts that).
- A connector that ignores the schema still works: invalid answers are a fallback with the trace kept, as before.
- The job tools work against the stub until the integrator binds R's store; no reminder fires before that.
- `weather` `tomorrow` stays unavailable until the cache holds a forecast (R's proactive check may extend it).
- Integration: `job_fire`/`proactive_alert` must be the `events.behaviour` names R uses (or `[tools] compose_behaviours` adjusted); R's compose facts for those events pass through unchanged.

## Evidence

- `core/tests/tools.rs` (10 tests, scripted connector validating like any connector, fake search/media/telephony sockets): search round then final printed, audited without text; rounds limit → final-only ask → fallback, and accepted; tools off → one plain ask; invalid URL, truncation, dead service, invalid args, not offered; wall time ends rounds; reminder via tool and final `jobs`, restated, listed, cancelled, model check autonomous; `play_clip` → call segments → `collected: "1"` → private `taste` episode found by `memory_search`; media ignored on a printer; owner reply through the loop with `memory_search` + `remember`, empty text → fallback; behaviour context has no private tools; weather tool now/today/tomorrow; config keys. Unit tests: loop schema validity/size/example, result bounding, spec validation, ISO durations, cron shape, restating, segment rendering and path guards (speech), segment request and `collected` receipt (telephony).
- `scripts/acceptance.py` (both passes): the phone disposition runs through the loop (`model.tools.rounds == 0` with `fake`), `machinectl tools`, every tool via `tools call` against fake search and media sockets, scheme guard, dead service code, eleven `tool_call` audit rows with hashes, no query/result text in audit, status, memory or logs.
