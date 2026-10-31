# M1-06 + M1-07 — Per-instrument delivery gate, hourly/daily physical budgets, audit log

Written 2026-10-31. Scope authority: roadmap M1 ("Saatlik ve günlük fiziksel çıktı limiti", "Pause modunda hiçbir fiziksel çıktı oluşmaz", first-command target `machinectl delivery enable printer-1`, "audit logda `suppressed_duplicate` kaydı"). Owner authorization: implement these two tasks together (they share schema 3). No physical prints in this task; the integrating session does the physical check.

Read first: `AGENTS.md`, `docs/progress.md`, `docs/architecture.md`, `docs/decisions/003-instrument-model.md`, `docs/decisions/004-crash-safe-dispatch.md`, `core/src/lib.rs`, `core/src/main.rs`, `core/src/instruments.rs`, `core/migrations/*.sql`, `core/tests/scenario.rs`, `scripts/acceptance.py`.

## 1. Schema 3 (`core/migrations/003_gate_budget_audit.sql`)

Additive only (no table rebuild):

```sql
CREATE TABLE instrument_settings (
  instrument_id TEXT PRIMARY KEY,
  delivery_enabled INTEGER NOT NULL CHECK(delivery_enabled IN (0,1)),
  updated_at TEXT NOT NULL
);
CREATE TABLE audit (
  id INTEGER PRIMARY KEY, at TEXT NOT NULL, action TEXT NOT NULL,
  event_id TEXT, instrument TEXT, detail TEXT
);
PRAGMA user_version = 3;
```

`Core::open` migrates 0→1→2→3, accepts 3, refuses >3. `machinectl run` prints `schema_version: 3`. `audit.detail` is a short machine code or small JSON with no message content, ever.

## 2. M1-06 — delivery gate

- `Instrument::physical(&self) -> bool`: true for every transport kind except `file`.
- Effective state: a row in `instrument_settings` wins; without a row, simulator (`file`) instruments are enabled and physical instruments are **disabled**. So a fresh install never prints until the owner runs `machinectl delivery enable printer-1`.
- `Core::set_delivery(&mut self, registry, instrument_id, enabled) -> Result<()>`: errors when the ID is not in the registry; upserts the row and writes an audit row (`delivery_enabled` / `delivery_disabled`, instrument) in the same transaction.
- `claim` only selects pending, due rows whose instrument is enabled **and** within budget (section 3), or whose instrument is no longer in the registry (those still fail with `instrument_unavailable`, as today). Disabled/over-budget jobs stay `pending`, no attempt row, no retry burned. `pause` still overrides everything (checked first, unchanged).
- Disabling while a job is `dispatching` does not abort it; it affects the next claim.
- CLI: `machinectl delivery enable <id>`, `machinectl delivery disable <id>`, `machinectl delivery` (list). Output JSON, e.g. `{"action":"delivery_enable","instrument":"printer-1","delivery_enabled":true}`.
- `status()` gains a top-level `instruments` array: `{id, physical, delivery_enabled, budget:{per_hour, per_day, used_hour, used_day, next_slot_at}}` (`status` therefore takes `&Registry`; update callers). Pending event rows gain `waiting`: `null`, `"paused"`, `"delivery_disabled"`, `"budget_hour"`, `"budget_day"`, or `"retry_backoff"`.

## 3. M1-07 — hourly and daily budgets

- Config: optional per instrument `limits = { per_hour = N, per_day = N }` in `config/instruments.toml`, `deny_unknown_fields`, each `1..=1000`, `per_hour <= per_day`. Defaults: physical instruments `per_hour = 10, per_day = 40`; simulator instruments unlimited unless configured. Update `config/instruments.example.toml` and `machinectl instruments` output (show limits).
- Counting (rolling windows, 3600 s and 86400 s, by attempt `started_at`): attempts whose `adapter_id` is the instrument and that may have put bytes on the device: `result = 'delivered'`, `result = 'dead_letter'`, or `result = 'failed'` with an `error_code` **not** in `PRE_BYTE_CODES`. Pre-byte failures cost nothing. Use `json_extract` on `attempts.body`; add an index if useful (expression index allowed in the migration).
- When the instrument is at its limit the job waits as `pending` (`waiting: "budget_hour"|"budget_day"`); `next_slot_at` = epoch seconds when the oldest counted attempt in the binding window ages out. Replay, retry and demo jobs obey the same budget.
- Log one line `{"action":"budget_wait","instrument":…,"window":"hour"|"day","next_slot_at":…}` when an instrument first becomes blocked (transition only; never once per 250 ms tick). Keep this in-memory state in `Core`.
- Make the clock injectable for tests (e.g. `Core::set_clock_offset` or a `now()` hook) rather than sleeping; keep production behaviour on `Utc::now()`.

## 4. Audit log

- `inject` writes `{action:"suppressed_duplicate", event_id}` when an identical event ID is re-injected (the `Ok(false)` path), in a transaction that commits (currently that path returns without committing; fix it). The CLI output stays `"result":"deduplicated"` for compatibility.
- Also audit: `recover` (`dead_letter` per row), `replay` (`replay`, detail = new delivery ID), `retry`, `pause`/`resume`, `delivery_enabled`/`delivery_disabled`.
- `machinectl audit [N]` prints the last N (default 50) rows as JSON lines, oldest first.

## 5. Tests (`core/tests/scenario.rs`)

1. Fresh DB with a `tcp-raw` physical instrument pointed at a local responder: inject → tick does nothing, row `pending` with `waiting = "delivery_disabled"`, responder received nothing; drop and reopen Core: still nothing; `set_delivery(true)`: one tick delivers once, responder received the body once; a further tick does nothing.
2. Simulator instrument defaults to enabled (existing tests keep passing unchanged except for the `status` signature).
3. `pause` overrides an enabled instrument; `set_delivery` on an unknown ID errors.
4. Budget: `per_hour = 2` file instrument; inject 3 → 2 delivered, third `pending` with `waiting = "budget_hour"` and `next_slot_at` set; advancing the clock past the window delivers it. Day window likewise.
5. Pre-byte failures do not consume budget; a `dead_letter` and a post-byte `write_timeout` failure do.
6. Schema-2 DB (built from 001+002 with rows) migrates to 3 and keeps rows; schema 4 is refused.
7. Re-inject writes exactly one `suppressed_duplicate` audit row per duplicate injection; no audit row contains the event message text (use a sentinel).
8. Config validation: bad limits rejected.

## 6. Acceptance (`scripts/acceptance.py`, file simulator)

Add a block: `ctl('delivery','disable','simulated-printer-1')`; inject a new event; wait 1 s, still `pending`, `waiting == 'delivery_disabled'`, no new artifact; `dc down` / `dc up --wait`; still pending, no artifact; `ctl('delivery','enable','simulated-printer-1')` → delivered once, exactly one new artifact. Re-inject the base event and assert `ctl('audit')` contains a `suppressed_duplicate` row for it. Update the started-line assertion to `schema_version":3` and the final sqlite counts. Two passes must print PASS.

## 7. Docs

ADR 005 (`docs/decisions/005-delivery-gate-and-budgets.md`): default-off for physical instruments, what counts toward a budget and why (in-doubt and post-byte failures may have printed), rolling windows, audit table. Update `docs/architecture.md`, `README.md` command list, `config/instruments.example.toml`. Restore note: schema 3 is additive but older binaries refuse it; copy `var/state/neith.db` to `var/state/neith.db.schema2` before the first run of the new image. **Do not edit `docs/progress.md` or `docs/task-log.md`**; the integrating session does that.

## 8. Rules

`make check` must pass (report the test count). `python3 scripts/acceptance.py` must pass twice. Never log or return message content. No new crates. Commit on your branch with a clear message; do not push; the integrating session merges into `main`. Do not touch `transports/*` or add `probe`/`demo`/`scenario` commands: other agents own those in parallel (M1-08, M1-09). Keep your `main.rs` changes to new match arms and the help line to ease the merge.
