# ADR 005: per-instrument delivery gate, hourly/daily physical budgets, audit log

Status: accepted 2026-10-31 (M1-06 + M1-07, owner-specified in [tasks/m1-06-07-delivery-gate-and-budgets.md](../tasks/m1-06-07-delivery-gate-and-budgets.md)).

## Context

- The roadmap's M1 acceptance asks for an hourly and a daily physical output limit, no physical output while paused, an explicit `machinectl delivery enable printer-1`, and an audit record of `suppressed_duplicate`.
- Before this change a configured printer printed as soon as the worker started. A config edit, a restored database or a replay could put paper out with nobody present.
- After ADR 004, an attempt may end in states where we cannot know whether paper came out (`dead_letter`, post-byte failures).

## Decision

- **Gate, default off for physical instruments.** `Instrument::physical()` is true for every transport except `file`. Effective state: a row in `instrument_settings` wins; without a row, simulators are enabled and physical instruments are disabled. A fresh install, a new printer ID or a restored schema-2 database never prints until the owner runs `machinectl delivery enable <id>`. The setting is in the database, so it survives restarts and is independent of the config file. `set_delivery` refuses IDs not in the registry and writes the setting and its audit row in one transaction.
- **Held, not failed.** `claim` checks pause first (unchanged), then, per instrument with due work, the gate and the budget. A held job stays `pending` with no attempt row and no retry consumed. Unknown instruments are not held and still fail with `instrument_unavailable`. Disabling an instrument does not abort a job already `dispatching`; it affects the next claim.
- **Budgets.** Optional `limits = { per_hour, per_day }` per instrument (`1..=1000`, `per_hour <= per_day`, unknown keys rejected). Default for physical instruments: 10 per hour, 40 per day; simulators are unlimited unless configured. Windows are rolling (3600 s and 86400 s) over attempt `started_at`, not calendar hours, so a burst at 10:59 and another at 11:00 cannot double the rate.
- **What counts.** Attempts of that instrument that may have put bytes on the device: `delivered`, `dead_letter` (in doubt, may have printed), and `failed` with a code not in `PRE_BYTE_CODES` (`write_timeout`, `short_write`, ... may have printed partially). Pre-byte failures cost nothing, and neither do `render_or_delivery_failed` and `instrument_unavailable` (raised by rendering, the privacy/size checks or a removed instrument, before any transport I/O; integration review 2026-10-31): a printer that is offline for an hour must not exhaust its budget with refused connections. Counting is conservative on purpose; the budget limits paper, and in-doubt output is paper we must assume. Retries and replays obey the same budget.
- **`next_slot_at`** is the epoch second when the attempt that keeps the binding window at its limit ages out. When both windows are full, the day window is reported and the later slot is used.
- **Logging.** One `{"action":"budget_wait","instrument","window","next_slot_at"}` line when an instrument starts holding a due job back, tracked in memory in `Core`; never once per 250 ms tick.
- **Status.** `status` takes the registry and lists `instruments: [{id, physical, delivery_enabled, budget:{per_hour, per_day, used_hour, used_day, next_slot_at}}]`. Every event row gains `waiting` (non-null only for `pending`): `paused`, `delivery_disabled`, `retry_backoff` (scheduled retry not yet due), `budget_hour`, `budget_day`.
- **Audit table.** `audit(id, at, action, event_id, instrument, detail)`. Actions: `suppressed_duplicate` (an identical re-injection; the CLI still answers `deduplicated`, and the row is now committed), `pause`, `resume`, `delivery_enabled`, `delivery_disabled`, `retry`, `replay` (detail: new delivery ID), `dead_letter` (detail: `in_doubt`, one per recovered row). `detail` is a machine code or a small JSON, never message content. `machinectl audit [N]` prints the last N rows (default 50) as JSON lines, oldest first.
- **Schema 3** (`003_gate_budget_audit.sql`) is additive: two tables and an expression index on `attempts(json_extract(body,'$.adapter_id'), json_extract(body,'$.started_at'))` for budget counting. `Core::open` migrates 0 → 1 → 2 → 3 and refuses versions above 3.
- **Clock.** Core reads time through `now()` = `Utc::now()` + an offset that only tests change (`set_clock_offset`), so window tests do not sleep.

## Consequences

- After upgrading, a configured physical printer is silent until enabled; `status` says `waiting: "delivery_disabled"`. This is the intended first-run behaviour.
- A long outage that ends in a burst of dead letters can block an instrument for up to a day. The owner can see it in `status` (`budget_day`, `next_slot_at`) and adjust `limits`.
- The budget is per instrument, not global; it limits paper, not attention. Quiet hours and global rate policy remain later work.
- The audit log grows without bound; pruning is not needed at M1 volumes.

## Restore note

The first `machinectl run` after this change migrates `var/state/neith.db` to schema 3. It only adds tables, but an older binary refuses schema 3. Before starting the new image, copy `var/state/neith.db` to `var/state/neith.db.schema2`. Rollback: stop the stack, restore the copy, start the old image.
