# Architecture (M0 core, M1 instrument model)

M1 replaced the single wired adapter with configured instruments; see [ADR 003](decisions/003-instrument-model.md). M1-05 split the worker step into two transactions with dead-letter recovery; see [ADR 004](decisions/004-crash-safe-dispatch.md) and "Dispatch" below. The rest of this document describes the M0 core.

One process runs the worker; the same `machinectl` executable opens the local database for operator commands. There is one Compose service, no exposed port, and no service bus. The Rust workspace keeps device code out of Core lifecycle logic.

```text
manual Pattern JSON
  -> Event validation
  -> transaction: original Event + MemoryRecord + policy decision + DeliveryRequest
  -> durable pending queue (events table)
  -> worker / pause gate
  -> transaction A (claim): Registry instrument -> Driver -> RenderedPayload; state dispatching
  -> no transaction: Transport -> device (tcp-raw: DLE EOT pre-flight) or print.txt + receipt.json
  -> transaction B (complete): DeliveryAttempt + delivered / pending with retry / failed + receipt
```

## Responsibilities

`contracts` owns versioned input and shared serializable lifecycle types, plus narrow renderer/adapter traits. It has no SQLite or printer dependencies. `MessageIntent` and `DeliveryRequest` carry content and privacy; instrument selection is stored separately. IDs and timestamps appear in sidecars rather than consuming preview width.

Core splits whether to speak (`should_speak`) from instrument selection (`select_instrument`), rendering, and delivery. Normal or urgent public manual observations may speak. Everything else is suppressed. The injected adapter declares only capabilities exercised here: text modality, persistent output, acknowledgement, privacy suitability, and size limit. Availability is demonstrated by delivery, not a speculative discovery service. The composition root wires the one renderer and one instrument.

The fake provider is a local deterministic observation-to-intent test double. It is optional and has no HTTP client, keys, SDK, or model dependencies. Disabling it uses the observation template directly. Adding real providers is outside M0.

The simulator produces UTF-8 text previews at 32 scalar columns, deliberately not 58/80 mm device profiles, display-cell measurements, ESC/POS bytes, or Unicode printer compatibility claims. It rejects private messages independently of policy. Output directory and device I/O are adapter concerns.

## State and failure semantics

Schema version 2 is `core/migrations/001_initial.sql` followed by `002_dispatch.sql`, applied in order under a write transaction using `PRAGMA user_version` (foreign keys are switched off around the migration transaction for the table rebuild and checked with `foreign_key_check` before commit). Rollback journal mode (DELETE), foreign keys, a ten-second busy timeout, and FULL synchronous writes are enabled. A newer database is rejected.

- `events`: immutable canonical serialized input, current lifecycle state, recorded reason, chosen instrument, request, rendered payload, successful receipt.
- `memory`: one durable `MemoryRecord` per accepted witness, correlated by event ID.
- `attempts`: one record per completed delivery call, including failures, timestamps, adapter and correlation IDs.
- `settings`: durable pause flag and worker heartbeat used by the health command.

Intake and memory are committed before a worker attempts I/O. Identical injection returns deduplicated; conflicting content under an existing ID fails. Suppression is terminal. No source event is lost on any failure.

### Dispatch (M1-05)

Event states: `pending` (optionally with `next_attempt_at`), `dispatching`, `suppressed`, `delivered`, `failed`, `dead_letter`.

Each worker step is `claim` → device I/O → `complete`. `claim` is an immediate transaction: heartbeat, pause check, oldest due `pending` row, render, store the payload, commit `dispatching` with `dispatch_started`. The send runs with no transaction open, so operator commands are never blocked by a slow device. `complete` is a second immediate transaction that records the attempt and sets `delivered`, `pending` with a retry time (pre-byte failure codes only, bounded by the backoff list, default 15 s then 60 s), or `failed`. It changes a row only while it is still `dispatching`. An unknown instrument or a render failure fails inside `claim`.

If the process dies while a row is `dispatching`, the bytes may or may not have reached the device. `machinectl run` calls `recover` once at startup, which moves every `dispatching` row to `dead_letter` with an `in_doubt` attempt. Dead letters are never resent automatically; `machinectl replay <id>` requeues `failed`, `dead_letter` or `delivered` events under a new delivery ID. `machinectl retry <id>` still requeues only `failed` events with the same delivery ID. Other commands never recover, so `status` from the host during a send does not dead-letter a live job.

**Exactly one `run` worker per database.** Two workers do not claim the same row (the claim transaction fences them), but a second worker's startup recovery would dead-letter the first worker's in-flight job.

Pause holds the next claim; a job already `dispatching` completes. Pause does not cancel already published artifacts.

**Probe (M1-08).** `Transport::probe` asks a device whether it could print now without sending a payload byte (tcp-raw: the pre-flight's `DLE EOT 1..4` only; usb-lp: `LPGETSTATUS`; file: output directory writable). `machinectl probe <instrument-id>` builds the registry from config and calls it through `Instrument::probe`; it never opens the database, so it is outside the dispatch state machine and safe while the worker runs. See ADR 004 "Probe and USB pre-flight".

**Restore note (schema 2).** The first `machinectl run` after M1-05 rewrites `var/state/neith.db` to schema 2 and an older binary refuses it. Copy `var/state/neith.db` to `var/state/neith.db.schema1` before starting the new image; rollback = stop the stack, restore the copy, start the old image.

The simulator writes and fsyncs a staging directory, fsyncs text and receipt, atomically renames the directory, and fsyncs the output parent. It returns an existing receipt only after matching IDs and content. A stale partial staging directory is recreated on retry. Only one worker sends a given job (the claim fences it); the adapter is not an independent multiwriter service. A committed directory without a committed database result is reused after restart. Corrupt/conflicting artifacts fail closed rather than printing again. A worker killed mid-send leaves the row `dispatching`, which becomes a dead letter at the next start; a replay uses a new delivery ID and so a new artifact directory.

### Preview, demo and scenarios (M1-09)

`core/src/demo.rs` runs the intake decision (`should_speak` + `registry.route`) and the driver `render` for the exact `DeliveryRequest` that `inject` stores (`delivery_request`, `delivery_id = event_id`), without opening the database or touching a transport. Its bytes therefore equal what `claim` renders and the transport sends; `Core::rendered_digest` exposes the stored payload only as SHA-256 and byte count so `demo printer --wait` can compare without reading text. Scenario files (`scenarios/*.yaml`, at most 64 KiB and 20 events) hold Event-contract events with fixed IDs, so a second run or `scenario replay <name>` deduplicates. YAML parse errors are not echoed, as with `inject`. `--preview` output contains message text by design: it is an owner command run on demand; `status` and logs stay redacted.

## Operational boundaries

Runtime is non-root, has a read-only image, no capabilities, no published ports, and two writable local bind directories. Outbound networking is allowed (default bridge) for providers and LAN instruments; the build's test/lint steps stay offline. Only metadata enters structured JSON logs and `status`; JSON parse errors are sanitized to avoid echoing private payloads. Original private observations remain in SQLite. Protect the data directory and backups; no encryption or multiuser isolation is claimed.

The worker updates a heartbeat each tick, including while paused. Health checks require a recent heartbeat; health does not imply the output destination is writable. A failed output path is surfaced through recorded failed delivery and status. Filesystem failures cannot erase an already committed input.

M0 had no hardware adapter, hardware retry policy, scheduler, rate limiting, quiet hours, LLM, phone, server deployment, or future-device packages. M1 adds the printer transports, bounded pre-byte retry and dead letters; rate limits and per-instrument enable remain open.
