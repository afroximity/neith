# ADR 016: jobs, reminders and the proactive heartbeat check

Status: accepted 2026-11-01 (capabilities batch 1, agent R; specified in [tasks/capabilities-batch1.md](../tasks/capabilities-batch1.md) interface 2 and section R). Builds on ADR 006 (policy, scheduler, virtual clock), ADR 008 (compose step, behaviours, episodes, retention) and ADR 014 (phone replies, owner line).

## Context

- The owner wants reminders a day ahead, cron-like recurring jobs and short unprompted alerts ("camları kapat") during the heartbeat. The model creates jobs through tools (agent K, ADR 015) and the owner can create them by hand.
- *When* something speaks must stay deterministic and explainable; the model only words it (ADR 008). A job firing must use the same policy, budgets, gate, crash safety and `explain` as everything else.
- Weather is no longer injected into every prompt (owner decision); the proactive check is the one place where weather speaks unprompted, and only on clear triggers.
- The worker can be down (power, upgrade). A reminder that comes hours late is still useful; one that comes a day late is noise.

## Decision

**Schema 7** (`007_jobs.sql`, additive): `jobs(id, kind, created_by, spec, next_run, last_run, state, event_id, created_at, updated_at, fired)`. `kind` is `reminder|recurring|check`, `created_by` `owner|model|config`, `state` `active|done|cancelled|missed`; times are epoch seconds; `spec` is the interface-2 JSON (title and note are private text). Index `(state, next_run)`.

**Spec** (`JobSpec`, serde `deny_unknown_fields`): `title` (1..=200 chars, no control characters), exactly one of `at` (local `YYYY-MM-DDTHH:MM[:SS]` in `[schedule] timezone`, or RFC 3339) and `cron` (five fields), `lead` (up to 4 ISO 8601 durations `PnW`/`PnD`/`PTnHnMnS`, each at most 31 days), `channel_hint` (`print|call|any`, default `any`), `urgency` (`normal|urgent`), `note` (at most 500 chars), optional `kind` (default from `at`/`cron`). Validation errors never quote values. `at` must be in the future and within 10 years; a cron must match within 8 years. Caps: 500 active jobs, 50 of them created by the model.

**Cron**: minute hour day-of-month month day-of-week, local time; lists, ranges, steps, `*`, `JAN..DEC`, `SUN..SAT`, weekday 7 = Sunday, `@hourly/@daily/@weekly/@monthly/@yearly`; when both day fields are restricted a day matching either matches (Vixie cron). DST: a local time skipped by a spring-forward gap fires one hour later (the same rule as `RuntimeConfig::local_instant`), an ambiguous fall-back time fires once at the earlier instant. Europe/Istanbul has no DST; tests cover Europe/Berlin both ways.

**Leads**: each lead fires its own event before every occurrence. Days are calendar days at the same local time (a `P1D` lead before 09:00 is 09:00 the day before, also across DST), then hours/minutes/seconds are subtracted as absolute time. A lead already past when the job is created is skipped, never fired at once. On equal instants the occurrence wins.

**Scheduler step** (inside `Core::schedule`'s transaction, after deferred re-evaluation and the daily summary): every active job with `next_run <= now` is handled once. Starting at the stored `next_run`, all firings up to `now` fold into the newest one; firings older than 12 h are dropped. If one remains it fires once, `late: true` when it is more than 5 minutes behind; otherwise an `job_missed` audit row is written. A one-shot job then becomes `done` (fired) or `missed` (nothing fired); a recurring job stays `active` with the next run after `now`. So a worker that was down for three days fires a daily 09:00 job once (late, if 09:00 today is within 12 h) and never three times.

**Firing**: an internal `job.fire` event (source `neith.jobs`, `thread_id` = job ID, urgency from the spec) whose payload is the facts: job ID, kind, `created_by`, title, local occurrence time and weekday, lead and its Turkish phrase, `late`, `recurring`, the resolved channel, and the note when the content goes to a private printer or the owner's own line. It runs through `record_event` (policy, routing, fingerprint, episode) and gets a `behaviour_trigger` audit row with codes only (job ID, due, occurrence, lead, late, folded, dropped, channel, hint, next run). It is a behaviour (`job_fire`): the compose step asks the model for the wording (K's tool loop may run there), with a deterministic Turkish fallback (`Hatırlatma: …`).

- **Policy**: owner jobs are owner traffic (novelty and communication budget bypassed, fingerprint `autonomous = 0`); model and config jobs are autonomous and budgeted (novelty `behaviour_cooldown`). Quiet hours defer a normal firing to `quiet_end` (calls too: a reminder call rings at 08:00, not at night); `urgent` passes. Pause, the gate, physical budgets and crash safety are unchanged. A call row of a job or alert never starts during quiet hours unless urgent, also when a budget wait pushed it there.
- **Channel**: `call` speaks on the call instrument when one is configured, else prints; `any` prints when a printer exists, else calls; `print` prints. A call carries `privacy: public` (the owner's own line, as phone replies in ADR 014). A print is `private` when a private printer route exists, else `public` on the public printer: the owner asked for the reminder to be printed. The note is only included for private or call delivery.

**Rust API** (fixed for agent K): `Core::create_job(&JobSpec, CreatedBy) -> Result<String>`, `Core::jobs(JobFilter) -> Result<Vec<Job>>` (`All`, `Active`, `State(..)`), `Core::cancel_job(&str) -> Result<bool>` (only active jobs; an event already fired is not withdrawn), plus `Core::job(&str)`. Audit rows `job_created`, `job_cancelled`, `job_missed` carry IDs and codes only. `explain` of a `job.fire` event adds `job` (metadata: kind, creator, state, next/last run, fired count, lead count; never title or note).

**CLI**: `machinectl jobs [list [all|active|done|cancelled|missed] | cancel <job-id> | add <json|->]`. `add` creates an owner job. `list` is an owner command and prints titles (never notes, only `has_note`); status, logs, audit and explain stay redacted. The run loop logs one `{"action":"job",…}` line per handled job (IDs, outcome, decision, late, state).

**Retention**: finished jobs (`done`, `cancelled`, `missed`) are deleted `owner_text_days` after they finished, in the daily retention pass (`jobs_deleted` count).

**Proactive heartbeat check** (`core/src/proactive.rs`): with `[behaviours] proactive = true` (default; `RuntimeConfig::unrestricted()` has it off), every `proactive_minutes` (default 60, `5..=1440`) and only outside quiet hours, the scheduler computes candidates:

| Trigger | Rule | Key |
| --- | --- | --- |
| rain / storm / snow | an hourly step overlapping the next 3 h with precipitation probability >= 60 % (without hourly data: the current probability) | `rain` |
| wind | wind speed >= 50 km/h now or in the next 3 h | `wind` |
| heat / frost | temperature >= 35 °C or <= 0 °C now or in the next 3 h | `heat`, `frost` |
| job tomorrow | an active one-shot job without a lead whose occurrence is tomorrow (local), created more than 3 h ago | `job:<id>` |

Weather comes from `weather_cache`: current values are used while the reading is at most 2 h old, hourly steps while it is at most 6 h old (they carry their own times). Each weather key cools down for `alert_cooldown_hours` (default 6, `1..=168`) after it raised an alert; a job's day-ahead notice is given once. The surviving candidates of one check become one `proactive.alert` event (source `neith.behaviour`, autonomous, budgeted; private when it names a job and a private printer exists), worded by the model (`proactive_alert`, fallback lines such as `Yağmur geliyor. Camları kapat.`), with a `behaviour_trigger` row naming the triggers, the cooling keys and the weather age. No candidate: no event and no model call.

**Weather source**: `neith-weather` additionally requests current `wind_speed_10m`, `wind_gusts_10m` and an `hourly` block (`temperature_2m, weather_code, precipitation_probability, wind_speed_10m, wind_gusts_10m`, `forecast_hours=6`). `WeatherReading` gains `wind_speed_kmh`, `wind_gusts_kmh`, `hourly` with `#[serde(default)]`, so readings cached before schema 7 still load.

**Simulation**: week scenarios accept `weather: rainy|clear` and `job: {<spec>}` timeline entries (`at` may be `D<n> HH:MM`); the canned reading carries six hourly steps. `week_basic.yaml` adds an owner cron job, an owner reminder with a one-hour lead, and a rainy Thursday afternoon (13:00–18:00) that must produce exactly one alert. The checker counts owner job firings as owner traffic and requires the `behaviour_trigger` row for `job_fire` and `proactive_alert`.

## Consequences

- Owner reminders never compete with autonomous speech for the daily budget; model-created jobs do, so a model cannot flood the printer through jobs.
- A one-shot reminder missed by more than 12 h is dropped silently (state `missed`, audit row); the owner sees it in `machinectl jobs list missed`.
- Hourly cron jobs lose one run on a fall-back night (the repeated hour fires once).
- Alerts are combined per check: rain and wind at the same hour produce one slip, not two.
- The persona (agent K) should describe `job_fire` and `proactive_alert`; until then the generic behaviour wording and the fallbacks apply.
- `config/neith.example.toml` `[behaviours]` is K's; the keys `proactive`, `proactive_minutes`, `alert_cooldown_hours` need to be documented there at integration.
