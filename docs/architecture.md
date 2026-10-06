# Architecture (M0 core, M1 instrument model)

M1 replaced the single wired adapter with configured instruments; see [ADR 003](decisions/003-instrument-model.md). The rest of this document describes the M0 core, which is unchanged.

One process runs the worker; the same `machinectl` executable opens the local database for operator commands. There is one Compose service, no exposed port, and no service bus. The Rust workspace keeps device code out of Core lifecycle logic.

```text
manual Pattern JSON
  -> Event validation
  -> transaction: original Event + MemoryRecord + policy decision + DeliveryRequest
  -> durable pending queue (events table)
  -> worker / pause gate
  -> Registry: recorded instrument = Driver + Transport (config/instruments.toml)
  -> Driver -> RenderedPayload (media type, preview, device bytes)
  -> Transport -> device or atomic print.txt + receipt.json
  -> DeliveryAttempt + delivered/failed state + receipt
```

## Responsibilities

`contracts` owns versioned input and shared serializable lifecycle types, plus narrow renderer/adapter traits. It has no SQLite or printer dependencies. `MessageIntent` and `DeliveryRequest` carry content and privacy; instrument selection is stored separately. IDs and timestamps appear in sidecars rather than consuming preview width.

Core splits whether to speak (`should_speak`) from instrument selection (`select_instrument`), rendering, and delivery. Normal or urgent public manual observations may speak. Everything else is suppressed. The injected adapter declares only capabilities exercised here: text modality, persistent output, acknowledgement, privacy suitability, and size limit. Availability is demonstrated by delivery, not a speculative discovery service. The composition root wires the one renderer and one instrument.

The fake provider is a local deterministic observation-to-intent test double. It is optional and has no HTTP client, keys, SDK, or model dependencies. Disabling it uses the observation template directly. Adding real providers is outside M0.

The simulator produces UTF-8 text previews at 32 scalar columns, deliberately not 58/80 mm device profiles, display-cell measurements, ESC/POS bytes, or Unicode printer compatibility claims. It rejects private messages independently of policy. Output directory and device I/O are adapter concerns.

## State and failure semantics

Schema version 1 is in `core/migrations/001_initial.sql`, applied under a write transaction using `PRAGMA user_version`. Rollback journal mode (DELETE), foreign keys, a ten-second busy timeout, and FULL synchronous writes are enabled. A newer database is rejected.

- `events`: immutable canonical serialized input, current lifecycle state, recorded reason, chosen instrument, request, rendered payload, successful receipt.
- `memory`: one durable `MemoryRecord` per accepted witness, correlated by event ID.
- `attempts`: one record per completed delivery call, including failures, timestamps, adapter and correlation IDs.
- `settings`: durable pause flag and worker heartbeat used by the health command.

Intake and memory are committed before a worker attempts I/O. Identical injection returns deduplicated; conflicting content under an existing ID fails. Suppression is terminal. Rendering/delivery failure commits an attempt and marks the event failed; no source event is lost and no automatic retry occurs. Operator retry requeues only failed events.

Each worker step holds a SQLite immediate transaction through delivery. This intentionally simple M0 serialization handles concurrent workers and pause calls. Adapter calls must be short and local; do not use this lock strategy unchanged for a slow future telephone or network device. Pause waits for an in-flight step to complete, then guarantees subsequent delivery is held. It does not cancel already published artifacts.

The simulator writes and fsyncs a staging directory, fsyncs text and receipt, atomically renames the directory, and fsyncs the output parent. It returns an existing receipt only after matching IDs and content. A stale partial staging directory is recreated on retry. Core must serialize adapter calls; the adapter is not an independent multiwriter service. A committed directory without a committed database result is reused after restart. Corrupt/conflicting artifacts fail closed rather than printing again. A killed uncommitted attempt rolls back; M0 does not keep a separate journal of interrupted attempts.

## Operational boundaries

Runtime is non-root, has a read-only image, no capabilities, no published ports, and two writable local bind directories. Outbound networking is allowed (default bridge) for providers and LAN instruments; the build's test/lint steps stay offline. Only metadata enters structured JSON logs and `status`; JSON parse errors are sanitized to avoid echoing private payloads. Original private observations remain in SQLite. Protect the data directory and backups; no encryption or multiuser isolation is claimed.

The worker updates a heartbeat each tick, including while paused. Health checks require a recent heartbeat; health does not imply the output destination is writable. A failed output path is surfaced through recorded failed delivery and status. Filesystem failures cannot erase an already committed input.

The roadmap's next boundary is a hardware adapter spike. M0 has no hardware adapter, hardware retry policy, scheduler, rate limiting, quiet hours, LLM, phone, server deployment, or future-device packages.
