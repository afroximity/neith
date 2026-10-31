# ADR 006: runtime config, clock, scheduler heartbeat, policy pipeline, decision chain

Status: accepted 2026-10-31 (M2-01 + M2-02, specified in [tasks/m2-batch1.md](../tasks/m2-batch1.md) section A; plan in [tasks/m2-plan.md](../tasks/m2-plan.md)).

## Context

- M2's exit criteria: the daily output limit is never exceeded in a simulated week; a repeated observation does not spam; during quiet hours only explicitly urgent events pass; why something printed is traceable through event → policy → memory.
- Until now intake had one rule (`should_speak`: `observation.manual`, not low urgency), a stored one-word decision, and time read as `Utc::now()` plus a test offset (ADR 005).
- The physical budgets of ADR 005 limit paper per instrument. They are not an attention budget and know nothing about the local day or the night.

## Decision

**Runtime config.** `config/neith.toml` (untracked; tracked example `config/neith.example.toml`), path from `NEITH_CONFIG` (Compose: `/config/neith.toml`, default `config/neith.toml`). A missing file means the owner defaults chosen when M2 opened. Unknown sections and keys are rejected.

| Key | Default | Range / meaning |
| --- | --- | --- |
| `[schedule] timezone` | `Europe/Istanbul` | IANA name (`chrono-tz`, compiled in; the runtime image needs no tzdata) |
| `quiet_start`, `quiet_end` | `23:00`, `08:00` | local `HH:MM`; `[start, end)`, wraps midnight when start > end; **start = end means no quiet hours** |
| `heartbeat_minutes` | `15` | `0..=1440`; `0` disables the heartbeat |
| `[budget] autonomous_per_day` | `3` | `0..=1000` per channel class per local day |
| `[novelty] window_hours` | `24` | `0..=8760`; `0` disables novelty |

`machinectl run` logs the source (`runtime_config: file|default`) and the effective schedule on its start line; `status.schedule` shows it with `quiet_now` and `heartbeat_next_due`.

**Clock.** `Core` owns a `Clock`: `System(offset)` (offset zero in production; `set_clock_offset` keeps working for the M1 tests) or `Virtual(VirtualClock)`, a shared, settable and advanceable instant for tests and the M2-08 week simulation (`Core::set_clock`). Every timestamp Core writes (audit, attempts, memory, policy, budgets, schedule) comes from it.

**Library default vs. production.** `Core::open(path)` uses `RuntimeConfig::unrestricted()` — the M0/M1 intake semantics (no quiet hours, novelty or communication budget) — so the M1 regression tests keep their outcomes regardless of wall-clock time. `machinectl` (all database commands, `demo`, `scenario`) uses `Core::open_with(path, config)` with the loaded file or the defaults. `demo::preview` likewise has an unrestricted form and a `preview_with(config, now)` form used by the CLI.

**Scheduler and heartbeat.** The `run` loop calls `Core::schedule(&registry)` before each worker tick. Ticks fall on multiples of the period in epoch time (for Europe/Istanbul, UTC+3 with no DST, these are local quarter hours). The next due time is stored in `settings.heartbeat_due`; the first call only schedules. When due, one `heartbeat.tick` event is recorded in `events` as `suppressed` with decision `heartbeat`, its facts (`date`, `weekday`, `local_time`, `part_of_day` night/morning/afternoon/evening, `quiet`, `timezone`) as the payload, a policy decision, and an audit row `heartbeat` (`detail`: `due`, `missed`, `quiet`, `part_of_day`). After downtime exactly one catch-up tick fires and reports the number of `missed` periods, so restarts neither double-fire nor skip silently. Heartbeats never print, create no memory row, and are left out of `status.events` (they are visible through `audit` and `explain`). `schedule` only opens a write transaction when a heartbeat or a deferred event is due.

**Policy pipeline.** `policy::evaluate(event, config, now, history)` returns `PolicyDecision { at, verdict, checks[] }`, `verdict` = `speak{channel_class}` | `suppress{reason}` | `defer{until}`, each check `{name, passed, detail}`. Checks run in order and stop at the first failure:

1. `event_type`: `observation.manual` and `owner.message` pass; `heartbeat.tick` → `suppress heartbeat`; anything else → `unsupported_event_type`.
2. `urgency`: `low` → `low_urgency` (as before).
3. `quiet_hours`: inside quiet hours only `urgent` passes; `owner.message` → `defer` until the next local `quiet_end`; observations → `quiet_hours`.
4. `novelty` (observations only): fingerprint = SHA-256 of event type + message lowercased, Turkish `ı`/`İ` folded to `i`, whitespace collapsed. A routed speech with the same fingerprint in the last `window_hours` (strictly newer than now − window) → `repeated_within_window`. Suppressed repeats do not extend the window.
5. `communication_budget` (observations only, urgent included): routed autonomous speeches of the same channel class in the current local calendar day ≥ `autonomous_per_day` → `communication_budget`.

`owner.message` bypasses novelty and budget (`detail: owner_bypass`) but still obeys quiet hours, pause, the delivery gate and the physical budgets. After a `speak` verdict, routing appends a `route` check (instrument ID, or `no_eligible_instrument` / `private_channel_unavailable`, which turns the verdict into a suppression). Details are codes, times and counts, never content. The `urgent` urgency already existed in the event contract; no contract change was needed. The preview path has no history: novelty and budget report `not_evaluated_preview` and pass, so a preview can allow what intake then suppresses (`demo printer` reports the stored decision).

**Decision chain (schema 4, `004_policy.sql`, additive).** `events.policy` holds a JSON array of decisions: intake, then each re-evaluation. `fingerprints(id, fingerprint, event_id, channel_class, autonomous, spoken_at)` gets one row per routed speech (written in the same transaction as the event row) and serves both novelty and the budget; owner messages are recorded with `autonomous = 0`. A deferred event is `pending` with no request or instrument, `decision = deferred_quiet_hours`, `next_attempt_at = until`, and status `waiting: quiet_hours`; `claim` ignores pending rows without a request. When due, `schedule` re-evaluates it with the current clock and history, routes it, appends the decision and writes an audit row `policy_reevaluated` (detail: the new decision). Pre-schema-4 events have `policy = NULL` and no fingerprints; they do not count toward novelty or the budget.

**`machinectl explain <event-id>`** prints the chain without message text: event metadata (type, source, times, privacy, urgency, thread), state, decision, instrument, `next_attempt_at`, every policy decision with its checks, fingerprints, the event's audit rows, attempts, receipt and memory record.

## Consequences

- With the defaults, an observation injected between 23:00 and 08:00 Istanbul time is suppressed unless `urgent`; at most three autonomous prints per channel class per local day; an identical observation within 24 h is suppressed. `demo printer` and scenarios are subject to the same policy (the demo text contains the minute, so it is rarely a repeat, but it counts toward the budget and is suppressed at night). For an owner test print at night, use `urgency: urgent` or a config with `quiet_start = quiet_end`.
- The communication budget sits above the physical per-instrument budget of ADR 005; both apply.
- The heartbeat adds up to 96 small suppressed rows and audit rows per day. Retention is M2-05's job.
- Library users who call `Core::open` get unrestricted intake; production code must use `open_with`.

## Restore note

The first `machinectl run` after this change migrates `var/state/neith.db` to schema 4. It only adds a column, a table and two indexes, but an older binary refuses schema 4. Before starting the new image, copy `var/state/neith.db` to `var/state/neith.db.schema3`. Rollback: stop the stack, restore the copy, start the old image.
