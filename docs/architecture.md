# Architecture (M0 core, M1 instrument model, M2 policy and behaviours)

M1 replaced the single wired adapter with configured instruments; see [ADR 003](decisions/003-instrument-model.md). M1-05 split the worker step into two transactions with dead-letter recovery; see [ADR 004](decisions/004-crash-safe-dispatch.md) and "Dispatch" below. M1-06/M1-07 added the per-instrument delivery gate, rolling output budgets and the audit log; see [ADR 005](decisions/005-delivery-gate-and-budgets.md) and "Gate, budgets, audit" below. M2-01/M2-02 added the runtime config, clock, scheduler heartbeat, policy pipeline and decision chain; see [ADR 006](decisions/006-runtime-config-clock-policy.md) and "Policy v2 and scheduler" below. M2-03..M2-08 added the provider connector and gateway, the compose step, episodic memory, retention, the behaviours and the accelerated-week simulation; see [ADR 007](decisions/007-provider-connector-and-gateway.md), [ADR 008](decisions/008-compose-memory-retention-behaviours.md) and "M2 worker steps" below. M4+M5 added the call channel (`owner.call`, `speech` driver, `telephony` transport, the call worker lane and the `telephone.unanswered` voicemail event); see [ADR 010](decisions/010-call-channel.md) and "Call lane" below. Phone batch 2 added inbound phone messages (recordings, a speech-to-text connector, the model's disposition, the envelope and seeded dice), instrument roles and multi-class printers, and call atmosphere; see [ADR 014](decisions/014-inbound-phone-disposition-dice.md) and "Inbound phone" below. Capabilities batch 1 added the tool loop and the model's tools; see [ADR 015](decisions/015-tool-loop-and-core-tools.md) and "Tool loop" below. The rest of this document describes the M0 core.

One process runs the worker; the same `machinectl` executable opens the local database for operator commands. There is one Compose service, no exposed port, and no service bus. The Rust workspace keeps device code out of Core lifecycle logic.

```text
manual Pattern JSON
  -> Event validation
  -> transaction: original Event + MemoryRecord + PolicyDecision chain + fingerprint + DeliveryRequest
     (policy: event type -> urgency -> quiet hours -> novelty -> communication budget -> route)
  -> durable pending queue (events table); deferred rows wait for the scheduler
  -> scheduler (each loop): heartbeat.tick (never printed); re-evaluate due deferred events
  -> worker / pause gate / per-instrument delivery gate / hourly+daily budget
  -> transaction A (claim): Registry instrument -> Driver -> RenderedPayload; state dispatching
  -> no transaction: Transport -> device (tcp-raw: DLE EOT pre-flight) or print.txt + receipt.json
  -> transaction B (complete): DeliveryAttempt + delivered / pending with retry / failed + receipt
```

## Responsibilities

`contracts` owns versioned input and shared serializable lifecycle types, plus narrow renderer/adapter traits. It has no SQLite or printer dependencies. `MessageIntent` and `DeliveryRequest` carry content and privacy; instrument selection is stored separately. IDs and timestamps appear in sidecars rather than consuming preview width.

Core splits whether to speak (`policy::evaluate`, ADR 006) from instrument selection (`Registry::route`), rendering, and delivery. The policy never names a device; it returns a channel class, a suppression reason or a deferral. The injected adapter declares only capabilities exercised here: text modality, persistent output, acknowledgement, privacy suitability, and size limit. Availability is demonstrated by delivery, not a speculative discovery service. The composition root wires the one renderer and one instrument.

The fake provider is a local deterministic observation-to-intent test double. It is optional and has no HTTP client, keys, SDK, or model dependencies. Disabling it uses the observation template directly. Adding real providers is outside M0.

The simulator produces UTF-8 text previews at 32 scalar columns, deliberately not 58/80 mm device profiles, display-cell measurements, ESC/POS bytes, or Unicode printer compatibility claims. It rejects private messages independently of policy. Output directory and device I/O are adapter concerns.

## State and failure semantics

Schema version 4 is `core/migrations/001_initial.sql`, `002_dispatch.sql`, `003_gate_budget_audit.sql` and `004_policy.sql`, applied in order under a write transaction using `PRAGMA user_version` (foreign keys are switched off around the migration transaction for the table rebuild and checked with `foreign_key_check` before commit). Rollback journal mode (DELETE), foreign keys, a ten-second busy timeout, and FULL synchronous writes are enabled. A newer database is rejected.

- `events`: immutable canonical serialized input, current lifecycle state, recorded reason, chosen instrument, request, rendered payload, successful receipt.
- `memory`: one durable `MemoryRecord` per accepted witness, correlated by event ID.
- `attempts`: one record per completed delivery call, including failures, timestamps, adapter and correlation IDs.
- `settings`: durable pause flag and worker heartbeat used by the health command.
- `instrument_settings` (schema 3): per-instrument `delivery_enabled` set by `machinectl delivery`.
- `audit` (schema 3): operator actions and duplicate injections; IDs and machine codes only. Schema 4 adds `heartbeat` and `policy_reevaluated`.
- `events.policy` (schema 4): JSON array of policy decisions (intake, re-evaluations) with their checks.
- `fingerprints` (schema 4): one row per routed speech (hash of the normalized message, channel class, autonomous flag, time) for novelty and the communication budget.
- `settings.heartbeat_due` (schema 4): epoch second of the next scheduler heartbeat.

Intake and memory are committed before a worker attempts I/O. Identical injection returns deduplicated; conflicting content under an existing ID fails. Suppression is terminal. No source event is lost on any failure.

### Dispatch (M1-05)

Event states: `pending` (optionally with `next_attempt_at`), `dispatching`, `suppressed`, `delivered`, `failed`, `dead_letter`.

Each worker step is `claim` → device I/O → `complete`. `claim` is an immediate transaction: heartbeat, pause check, oldest due `pending` row, render, store the payload, commit `dispatching` with `dispatch_started`. The send runs with no transaction open, so operator commands are never blocked by a slow device. `complete` is a second immediate transaction that records the attempt and sets `delivered`, `pending` with a retry time (pre-byte failure codes only, bounded by the backoff list, default 15 s then 60 s), or `failed`. It changes a row only while it is still `dispatching`. An unknown instrument or a render failure fails inside `claim`.

If the process dies while a row is `dispatching`, the bytes may or may not have reached the device. `machinectl run` calls `recover` once at startup, which moves every `dispatching` row to `dead_letter` with an `in_doubt` attempt. Dead letters are never resent automatically; `machinectl replay <id>` requeues `failed`, `dead_letter` or `delivered` events under a new delivery ID. `machinectl retry <id>` still requeues only `failed` events with the same delivery ID. Other commands never recover, so `status` from the host during a send does not dead-letter a live job.

**Call lane (M4+M5, ADR 010).** `run` dispatches jobs of call instruments on a second thread with its own connection (`Core::tick_lane(.., Lane::Call)`); the main loop handles every other job (`Lane::Print`). Both lanes use the same claim/complete transactions, so a row is still claimed once, and `recover` runs before the call thread starts. A call can take minutes; printers never wait for it, and a printer outage never holds a call.

**Exactly one `run` worker per database.** Two workers do not claim the same row (the claim transaction fences them), but a second worker's startup recovery would dead-letter the first worker's in-flight job.

Pause holds the next claim; a job already `dispatching` completes. Pause does not cancel already published artifacts.

**Probe (M1-08).** `Transport::probe` asks a device whether it could print now without sending a payload byte (tcp-raw: the pre-flight's `DLE EOT 1..4` only; usb-lp: `LPGETSTATUS`; file: output directory writable). `machinectl probe <instrument-id>` builds the registry from config and calls it through `Instrument::probe`; it never opens the database, so it is outside the dispatch state machine and safe while the worker runs. See ADR 004 "Probe and USB pre-flight".

**Restore note (schema 2).** The first `machinectl run` after M1-05 rewrites `var/state/neith.db` to schema 2 and an older binary refuses it. Copy `var/state/neith.db` to `var/state/neith.db.schema1` before starting the new image; rollback = stop the stack, restore the copy, start the old image.

**Restore note (schema 3).** Schema 3 only adds tables and an index, but an older binary refuses it. Copy `var/state/neith.db` to `var/state/neith.db.schema2` before the first run of the new image.

**Restore note (schema 4).** Schema 4 only adds a column, a table and indexes; copy `var/state/neith.db` to `var/state/neith.db.schema3` before the first run of the new image.

### Gate, budgets, audit (M1-06/M1-07)

`claim` checks, in order: pause (holds everything); then, per instrument with due work, the delivery gate (a stored `instrument_settings` row wins; without one, `file` instruments are enabled and physical instruments are disabled); then the instrument's budget. A held job stays `pending` with no attempt and no retry consumed; the worker claims the oldest due job of an instrument that is not held. Jobs for an instrument no longer in the registry are not held and fail as `instrument_unavailable`. Disabling an instrument does not abort a job already `dispatching`.

Budgets are rolling windows of 3600 s and 86400 s over attempt `started_at`, per instrument (`limits` in the config; physical default 10/hour, 40/day; simulators unlimited unless configured). An attempt counts when bytes may have reached the device: `delivered`, `dead_letter`, or `failed` with a code outside `PRE_BYTE_CODES`. The slot frees (`next_slot_at`) when the attempt that keeps the window at its limit ages out. Replays and retries obey the same budget. Exception (2026-11-02): `owner.call` jobs are never held by the budget (an explicit owner request, ADR 010 note); their attempts still count, so everything else on that instrument waits. Pause and the delivery gate still hold them. The worker logs one `budget_wait` line when an instrument starts holding a job back (in-memory transition state, not once per tick). Core's clock is a `Clock` (system, or a virtual clock for tests and simulation; ADR 006).

`status` lists each instrument's gate and budget usage and gives every pending event a `waiting` reason: `paused`, `delivery_disabled`, `retry_backoff`, `budget_hour`, `budget_day`, or `null`. `audit` rows record `suppressed_duplicate`, `pause`/`resume`, `delivery_enabled`/`delivery_disabled`, `retry`, `replay` (detail: the new delivery ID) and `dead_letter` (detail: `in_doubt`); `machinectl audit [N]` prints the last N as JSON lines.

The simulator writes and fsyncs a staging directory, fsyncs text and receipt, atomically renames the directory, and fsyncs the output parent. It returns an existing receipt only after matching IDs and content. A stale partial staging directory is recreated on retry. Only one worker sends a given job (the claim fences it); the adapter is not an independent multiwriter service. A committed directory without a committed database result is reused after restart. Corrupt/conflicting artifacts fail closed rather than printing again. A worker killed mid-send leaves the row `dispatching`, which becomes a dead letter at the next start; a replay uses a new delivery ID and so a new artifact directory.

### Policy v2 and scheduler (M2-01/M2-02)

Runtime policy comes from `config/neith.toml` (`NEITH_CONFIG`; missing = defaults Europe/Istanbul, quiet 23:00–08:00, heartbeat 15 min, 3 autonomous speeches per channel class per local day, 24 h novelty window). `policy::evaluate` runs named checks in order: event type (`observation.manual`, `owner.message`; heartbeats never speak), urgency (`low` suppressed), quiet hours (only `urgent` passes; owner messages are deferred to `quiet_end`, observations suppressed), novelty (normalized-message fingerprint seen within the window → `repeated_within_window`), communication budget (per class and local day → `communication_budget`). Owner messages bypass novelty and budget but not pause, gate or physical budgets. Routing appends a `route` check. The decision and its checks are stored per event; a deferred event is `pending` without a request until `Core::schedule` re-evaluates it when due (`policy_reevaluated` audit row).

`Core::schedule` also records one `heartbeat.tick` per period (aligned to multiples of the period; due time persisted, one catch-up tick after downtime with `missed` count). Heartbeats are suppressed events with an audit row, no memory row, and are omitted from `status.events`. `machinectl explain <event-id>` joins event metadata, policy decisions, fingerprints, audit rows, attempts, receipt and memory without message text. `Core::open` keeps M1 intake (`RuntimeConfig::unrestricted()`); `machinectl` uses `Core::open_with`.

### M2 worker steps (M2-03..M2-08)

Each `run` loop iteration calls, in order:

1. `Core::schedule` (one write transaction, only when something is due): a due `heartbeat.tick`; the daily retention pass (first call of a local day); re-evaluation of deferred rows whose `quiet_end` has come (`policy_reevaluated`); the daily summary when due (`behaviour_trigger` → intake); due jobs and the proactive check (ADR 016).
2. `Core::compose(registry, provider)`: the oldest routed row that needs wording (`events.behaviour` set, `request` NULL: owner replies, summaries, pattern notices). The provider call runs with **no transaction open**; a following transaction stores the `provider_calls` trace, the `DeliveryRequest` (provider text or deterministic fallback) and a `composed` audit row.
3. `Core::tick`: claim (transaction A: pause, gate, physical budget, render, `dispatching`) → transport with no transaction → complete (transaction B).

Intake (`inject`, the dashboard) runs policy, routing, the fingerprint of a routed speech and the decision's episode in one transaction; a repeat suppression can create a pattern notice in the same transaction. Weather is polled at most once a minute into `weather_cache`.

Schema 4 added `events.policy` (JSON array of decisions) and `fingerprints` (novelty and budget counts). Schema 5 added `events.behaviour`, `recorded_at`, `redacted_at` and the tables `provider_calls`, `weather_cache`, `episodes`, `behaviour_state` (summary last day, pattern cooldowns, retention last day).

The explain chain for exit criterion 4 is event → `behaviour_trigger` (referenced episode IDs) → policy decisions with named checks → fingerprint → episodes → `composed` + provider call → attempts → receipt; no message text.

`core/src/simulate.rs` (`machinectl simulate week`) runs those same three steps under a `VirtualClock` stepped one minute at a time against a throwaway database (`PRAGMA synchronous=OFF`), the file simulator, the `Fake` provider (`Fake::failing` for scripted outages) and a canned weather reading, then checks the four exit criteria over every delivered event's explain chain. `scripts/acceptance.py` runs `scenarios/week_basic.yaml` inside the container on each pass.

### Inbound phone (phone batch 2, ADR 014)

```text
telephony inbox ──(inbound-worker thread, own connection)──> recordings row ─commit─> ack
recordings (pending) ──STT connector, no transaction──> transcript ─tx─> owner.message (source phone, private)
   key 0 → suppressed remember_only        otherwise → pending awaiting_disposition
main loop: Core::dispose ──model (Output::Json), no transaction──> disposition
   → envelope (offered instruments, key 9 re-ask + cap, quiet hours) → dice (HMAC(salt, event id))
   → the same row: pending phone_reply_scheduled, instrument, request, next_attempt_at  (or suppressed)
claim/complete as for any job (gate, budget, pause, crash safety; reply calls never start in quiet hours)
```

The `run` loop order becomes schedule → compose → dispose → print tick; the call lane and the inbound worker run on their own threads and connections, and `run` exits non-zero if either stops. Schema 6 adds the `recordings` table (private `transcript` and `reason`). Speech-to-text, like the model, is a connector (`disabled`, `fake`, `service`); the service picks a local model or a cloud endpoint.

### Jobs and the proactive check (capabilities batch 1, ADR 016)

```text
machinectl jobs add / model tool (K) ──Core::create_job──> jobs row (active, next_run)
Core::schedule (same transaction): due jobs ──fold firings ≤ now, drop > 12 h──> job.fire event (source neith.jobs,
   thread_id = job) ──record_event──> policy (owner jobs bypass novelty/budget; quiet → defer) ──> compose (job_fire)
   job → done | missed | active(next_run)                         audit: job_created, behaviour_trigger, job_missed, job_cancelled
Core::schedule, every proactive_minutes outside quiet hours: weather_cache (current + hourly) + jobs due tomorrow
   ──deterministic triggers, cooldowns──> at most one proactive.alert event (autonomous) ──> compose (proactive_alert)
```

Schema 7 adds the `jobs` table. `explain` of a `job.fire` event includes the job's metadata (`job`), never its title or note. The weather source also caches wind and six hourly steps. Week simulations accept `weather` and `job` timeline entries.

### Tool loop (capabilities batch 1, ADR 015)

```text
Core::dispose / Core::compose (behaviours in [tools] compose_behaviours), no transaction open:
  ask {anyOf: [final, tool_1 … tool_n]} ──"tool"──> core checks offer + args ─> run tool ─> audit tool_call
        ^                                                                         │
        └──────────── facts.tool_results += {round, tool, args, result ≤ 4 KiB} ◄─┘
  ──"final"──> the caller's answer (+ jobs → JobStore, + media → call segments)
  max_rounds / wall_s reached → one final-only ask → else the deterministic fallback
```

Tools live in `core/src/tools/`: socket clients for the search and media services (one NDJSON request per connection), the cached weather, private memory (`memory_search`, `remember`), jobs through the `JobStore` trait (a stub on `Core` until the jobs store is bound), and `play_clip`. A clip attached to a call reply becomes `MessageIntent.segments` → `CallIntent.segments` → the telephony request; the receipt's `collected` digit becomes a private `taste` episode in the completion transaction. Arguments and results stay in the facts of that answer only.

### Preview, demo and scenarios (M1-09)

`core/src/demo.rs` runs the intake decision (`policy::evaluate` without history + `registry.route`) and the driver `render` for the exact `DeliveryRequest` that `inject` stores (`delivery_request`, `delivery_id = event_id`), without opening the database or touching a transport. Its bytes therefore equal what `claim` renders and the transport sends; `Core::rendered_digest` exposes the stored payload only as SHA-256 and byte count so `demo printer --wait` can compare without reading text. Scenario files (`scenarios/*.yaml`, at most 64 KiB and 20 events) hold Event-contract events with fixed IDs, so a second run or `scenario replay <name>` deduplicates. YAML parse errors are not echoed, as with `inject`. `--preview` output contains message text by design: it is an owner command run on demand; `status` and logs stay redacted.

## Operational boundaries

Runtime is non-root, has a read-only image, no capabilities, no published ports, and two writable local bind directories. Outbound networking is allowed (default bridge) for providers and LAN instruments; the build's test/lint steps stay offline. Only metadata enters structured JSON logs and `status`; JSON parse errors are sanitized to avoid echoing private payloads. Original private observations remain in SQLite. Protect the data directory and backups; no encryption or multiuser isolation is claimed.

The worker updates a heartbeat each tick, including while paused. Health checks require a recent heartbeat; health does not imply the output destination is writable. A failed output path is surfaced through recorded failed delivery and status. Filesystem failures cannot erase an already committed input.

M0 had no hardware adapter, hardware retry policy, scheduler, rate limiting, quiet hours, LLM, phone, server deployment, or future-device packages. M1 adds the printer transports, bounded pre-byte retry, dead letters, the per-instrument delivery gate and hourly/daily physical budgets. M2 adds the scheduler heartbeat, quiet hours, the communication budget and novelty, the provider connector (host gateway, deterministic fallback), episodic memory with retention, three behaviours and the accelerated-week simulation.
