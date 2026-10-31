# ADR 004: crash-safe at-most-once dispatch, dead letter, replay, `tcp-raw` pre-flight

Status: accepted 2026-10-31 (M1-05, owner-specified in [tasks/m1-05-crash-safe-dispatch.md](../tasks/m1-05-crash-safe-dispatch.md)). Supersedes the "one transaction through delivery" rule of ADR 001 / `docs/architecture.md` for the worker.

## Context

- `Core::tick` held one SQLite `IMMEDIATE` transaction across device I/O. A kill or power loss mid-send rolled the transaction back, left the event `pending`, and the next worker sent it again: a duplicate physical print. ADR 002 and ADR 003 named this a precondition for unattended output.
- The XPrinter's LAN module accepts a TCP job and buffers it even when the printer is offline, the cover is open or the paper is out, then prints it whenever the printer recovers, possibly hours later.
- Every device failure was terminal (`failed`, manual `retry`). The roadmap asks for bounded retry, which is only safe when no byte can have reached the device.

## Decision

- **States.** `events.state` adds `dispatching` and `dead_letter`: `pending`, `dispatching`, `suppressed`, `delivered`, `failed`, `dead_letter`.
- **Two transactions per tick.** `claim` (transaction A) renders, stores the payload, and commits `dispatching` with `dispatch_started`. Device I/O runs with no transaction open, so `status`, `pause` and `inject` are never blocked by a slow device. `complete` (transaction B) records the attempt and the outcome, and only touches a row still in `dispatching`. An unknown instrument or a render error fails inside transaction A without entering `dispatching`.
- **Recovery.** `recover` turns every `dispatching` row into `dead_letter` with an attempt `{result: "dead_letter", error_code: "in_doubt"}`. Only `machinectl run` calls it, once at startup. Exactly one `run` worker per database is supported: a second worker's startup would dead-letter the first worker's in-flight job. Dead letters are never resent automatically.
- **Manual commands.** `retry` stays `failed` → `pending` with the same `delivery_id`. `replay` (new) is allowed from `failed`, `dead_letter` and `delivered` and assigns a **new** `delivery_id` (UUID v4; `event_id` unchanged), so the file transport writes a new artifact instead of reusing the old one.
- **Bounded automatic retry** only for `PRE_BYTE_CODES` (`core/src/lib.rs`): usb-lp open stage and `LPGETSTATUS` (`device_missing`, `device_open_failed`, `device_permission_denied`, `paper_out`, `printer_error`, all verified to return before the first `write`), tcp-raw connect stage (`host_unresolved`, `connection_refused`, `connect_timeout`, `device_unreachable`), and the tcp-raw pre-flight (`printer_offline`, `cover_open`, `paper_out`, `printer_error`, `status_timeout`, `status_invalid`). Default backoff `[15 s, 60 s]` (three attempts at most); `next_attempt_at` is epoch seconds. Everything else (`write_failed`, `write_timeout`, `write_timeout_partial`, `short_write`, `device_disconnected`, `instrument_unavailable`, `render_or_delivery_failed`) fails at once.
- **`tcp-raw` pre-flight** (`preflight = true`, `status_timeout_ms = 2000`, range 100..=10000): on the same connection, before the body, ask `DLE EOT 1..4` and read one byte each. Timeout or EOF → `status_timeout`. A byte is an ESC/POS status byte only if bits 1 and 4 are set and bits 0 and 7 are clear (`b & 0x93 == 0x12`); otherwise `status_invalid`. Then, first match wins, most specific cause first (changed 2026-10-31 after the M1-10 drills showed an open cover also reads as paper out and offline, and paper out also sets offline): byte 2 `0x04` → `cover_open`; byte 4 `0x60` → `paper_out` (`0x0c`, paper near end, does not block); byte 3 `0x6c` → `printer_error`; byte 1 `0x08` → `printer_offline`. Write/read errors other than a timeout during the exchange → `device_unreachable`. Receipts stay `submitted`.
- **Schema 2.** `core/migrations/002_dispatch.sql` rebuilds `events` (SQLite's table-rebuild procedure) with the new CHECK, `dispatch_started TEXT`, `next_attempt_at INTEGER`, copying `rowid` so queue order survives. `Core::open` sets `foreign_keys=OFF` before the migration transaction, runs `foreign_key_check` before commit, then turns foreign keys back on. Versions 0 → 1 → 2 migrate in order; higher versions are refused.

### Deviations from the task spec (owner-approved 2026-10-31)

1. The spec said a status byte with any of bits 0, 1, 7 set is invalid. Bit 1 is a fixed `1` in every `DLE EOT` reply (the spec's own vectors, e.g. healthy `16 12 12 12`, and the real printer have it set), so the rule is "bits 1 and 4 set, bits 0 and 7 clear".
2. Spec test 4 wanted a real `write_timeout` through Core. Event messages are at most 2048 bytes and Linux loopback absorbs roughly 0.65–1.8 MB before a write blocks, so no stall is reachable through Core. The Core test claims a `tcp-raw` job and completes it with `Err("write_timeout")`; the transport test keeps the real stall.

## Consequences

- No automatic duplicate after a crash: the worst case is a dead letter that an operator inspects and replays explicitly. Physical exactly-once is still not claimed; a dead letter may or may not have printed.
- The LAN printer no longer queues jobs while it cannot print; such jobs wait as `pending` with a schedule and then fail with the pre-flight code.
- Pause no longer waits for an in-flight send; it holds the next claim. A job already `dispatching` completes.
- Still open in M1: per-instrument `delivery enable|disable` (M1-06), hourly/daily physical budgets, and the operator-present physical drills. The `LPGETSTATUS` pre-flight changes for USB landed with M1-08 (below).

## Probe and USB pre-flight (M1-08, 2026-10-31)

Spec: [tasks/m1-08-probe-and-drills.md](../tasks/m1-08-probe-and-drills.md). Drill runbook: [drills/m1-physical-drills.md](../drills/m1-physical-drills.md).

- `Transport::probe() -> Result<DeviceStatus>` (`contracts`): `{ready, code, detail}`, read-only, no payload byte. Classified device failures are `Ok` with `ready: false` and a code from the same vocabulary as attempts; the default is `probe_unsupported`. `detail` holds raw status only, never content.
- `tcp-raw`: same connect and `DLE EOT 1..4` exchange and decode as the pre-flight (shared code), also when `preflight = false`; the connection is then dropped without a payload or half-close. `detail = {bytes: "<hex of the bytes read>", flags: {offline, cover_open, paper_feed_button, stopped_by_paper_end, error_occurred, recoverable_error, autocutter_error, unrecoverable_error, auto_recoverable_error, error, paper_near_end, paper_out}}`; `flags` is null unless all four bytes were valid. Connect-stage failures have `detail: null`.
- `usb-lp`: opens the node like `send` and reads `LPGETSTATUS`; `detail = {status, flags: {selected, paper_out, error}}`. A regular file or FIFO (tests) skips the ioctl: ready with `status: null`.
- `file`: ready iff the output directory exists and `access(W_OK|X_OK)` succeeds; codes `output_missing`, `output_not_directory`, `output_not_writable`. Nothing is created, so a fresh simulator reports `output_missing` until its first delivery.
- `machinectl probe <instrument-id>` prints `{"action":"probe","instrument","transport","ready","code","detail"}`, exits 0 even when not ready, errors on an unknown ID, and never opens the database, so it runs beside the worker and needs no schema.
- **USB pre-flight hardening.** `decode_lp_status` (pure, first match wins): `LP_SELEC` (0x10) clear → `printer_offline`, `LP_NOPA` (0x20) → `paper_out`, `LP_PERRORP` (0x08) clear → `printer_error`. A character device whose `LPGETSTATUS` fails is now `status_invalid` before any write (previously the status check was skipped and the job written). Both codes were already in `PRE_BYTE_CODES`. Consequence: `/dev/full` in the tests now fails `status_invalid` instead of reaching the write (`write_failed` is no longer exercised by a unit test).

## Restore note

The first `machinectl run` after this change rewrites `var/state/neith.db` to schema 2, and an older binary then refuses it. Before starting the new image, copy `var/state/neith.db` to `var/state/neith.db.schema1`. Rollback: stop the stack, restore the copy, start the old image.
