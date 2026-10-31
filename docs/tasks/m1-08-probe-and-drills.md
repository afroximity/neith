# M1-08 — Read-only device probe, USB pre-flight hardening, operator drill runbook

Written 2026-10-31. Scope authority: roadmap M1 ("Paper out veya disconnected durumu sonsuz retry üretmez", "Process baskı ortasında ölürse restart sonrasında duplicate basmaz", operator drills). Open question from 2026-10-31: the two malformed M1-05 slips passed the `DLE EOT` pre-flight while paper was reportedly running out; the owner needs a way to ask the printer its status **without printing** during a paper-out drill. No physical prints and no device I/O against `10.10.10.3` in this task; tests use local fakes only.

Read first: `AGENTS.md`, `docs/progress.md`, `docs/decisions/002-m1-printer-transport.md`, `docs/decisions/004-crash-safe-dispatch.md`, `contracts/src/lib.rs`, `transports/*/src/lib.rs`, `core/src/instruments.rs`, `core/src/main.rs`, `deploy/network/neith-netcheck.sh`, `docs/neith-device-network.md`.

## 1. `Transport::probe`

- In `contracts`: `pub struct DeviceStatus { pub ready: bool, pub code: Option<&'static str>, pub detail: serde_json::Value }` (`detail` holds raw status bytes/bits, never content) and a trait method `fn probe(&self) -> Result<DeviceStatus>` with a default returning `{ready: false, code: Some("probe_unsupported"), detail: null}`.
- `tcp-raw`: connect (same timeout), run the existing `DLE EOT 1..4` decode, return `ready` + the same codes as the pre-flight (`printer_offline`, `cover_open`, `paper_out`, `printer_error`, `status_timeout`, `status_invalid`, connect-stage codes) plus `detail` = the four raw bytes in hex **and** decoded flags (`offline`, `cover_open`, `paper_near_end`, `paper_out`, `error`, …). Share the decode code with `preflight`; never write anything but the four `DLE EOT n` queries; close without a payload.
- `usb-lp`: open (same error mapping) + `LPGETSTATUS`, `detail` = raw status int and flags. No write.
- `file`: `ready` iff the output directory exists and is writable (check with metadata/access, do not create files).

## 2. USB pre-flight hardening (`transports/usb-lp`)

- Add `LP_SELEC` (0x10): clear → `printer_offline` before the write (already in `PRE_BYTE_CODES`).
- When the node is a character device but `LPGETSTATUS` fails, return `status_invalid` before writing (already pre-byte). Regular files/FIFOs (tests) keep skipping the status check.
- Decode order: offline, paper_out, error. Unit tests use a pure `decode_lp_status(i32) -> Result<(), &'static str>` function.

## 3. CLI

- `Instrument::probe()` in `core/src/instruments.rs` delegates to the transport.
- `machinectl probe <instrument-id>` prints `{"action":"probe","instrument":…,"transport":…,"ready":…,"code":…,"detail":…}`; exit code 0 even when not ready (it is a report); unknown ID is an error. It must not open the database (works while the worker runs and needs no schema).
- Help line updated. Keep `main.rs` changes to a new early branch next to `instruments` and the help line (other agents edit `main.rs` in parallel).

## 4. Tests

- tcp-raw: probe against the existing fake responder for healthy, offline, cover open, paper out, near-end-only (ready), error, silent (status_timeout), garbage (status_invalid), refused; assert the responder received only the 12 query bytes.
- usb-lp: `decode_lp_status` vectors; probe on a missing path → `device_missing`; probe on a temp regular file → ready with `detail.status = null` (no ioctl).
- file: writable temp dir ready; missing dir not ready.
- Core: `machinectl probe` logic covered through `Instrument::probe` in `core/tests/scenario.rs` with a tcp responder.

## 5. Operator drill runbook (`docs/drills/m1-physical-drills.md`)

Step-by-step, owner present, LAN printer `printer-1` at `10.10.10.3:9100`, Compose stack with the printer config. For each drill: preconditions, exact commands, expected `status`/`audit`/`probe` output, expected paper result, pass/fail line, and what to record in `docs/progress.md`. Drills: (1) pause — inject while paused, nothing prints across restart, resume prints once; (2) paper out — remove paper, `machinectl probe printer-1` must show `paper_out` (this answers the open question; if it shows ready, record that the LAN module does not report paper end and that paper-out detection is unreliable on this printer), inject, expect `paper_out` attempts with bounded retry ending `failed` (3 attempts, 15 s + 60 s), no print after paper is restored until `machinectl retry`; (3) cover open, same shape; (4) cable/power pull — `connect_timeout`/`device_unreachable`, bounded retry, no late print after power returns (the LAN module buffer risk: power-cycle clears it); (5) kill during a real send — `docker compose kill -s SIGKILL neith` right after inject with a long message, restart, expect `dead_letter` + `in_doubt` and no automatic reprint, then manual `replay`; (6) delivery disable/enable and budgets once M1-06/07 land (refer to `machinectl delivery` and `status.instruments[].budget`). Note that drills 2–5 each produce at most one physical slip and need owner authorization at run time.

## 6. Rules

`make check` must pass (report the test count). Never log content. No new crates (serde_json is already a contracts dependency). Do not edit `core/src/lib.rs`, migrations, `scripts/acceptance.py`, `docs/progress.md`, or `docs/task-log.md` (another agent owns core/schema in parallel; the integrating session updates the tracker). Update ADR 004 (append a short "Probe" section) or `docs/architecture.md` and `README.md` command list. Commit on your branch with a clear message; do not push.
