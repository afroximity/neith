# M1-05 — Crash-safe at-most-once dispatch, dead letter, replay, `tcp-raw` pre-flight

Written 2026-10-31 for the implementing agent. Scope authority: roadmap M1 ("bounded retry / dead letter / manual replay", "crash/failure drills"). Owner authorization for this task: implement M1-05 only, on `main`; test prints on the LAN printer are authorized as stated in section 9. Do not start M1-06.

Read first: `AGENTS.md`, `docs/progress.md`, `docs/architecture.md`, `docs/decisions/002-m1-printer-transport.md`, `docs/decisions/003-instrument-model.md`, `core/src/lib.rs`, `core/src/main.rs`, `core/migrations/001_initial.sql`, `transports/tcp-raw/src/lib.rs`, `transports/usb-lp/src/lib.rs`, `core/tests/scenario.rs`, `scripts/acceptance.py`, `deploy/network/neith-netcheck.sh` (the Python block shows the exact `DLE EOT` bit decoding verified on the real printer).

## 1. Problems being fixed

1. `Core::tick` holds one SQLite `IMMEDIATE` transaction across device I/O (`instrument.deliver`). If the process dies mid-send (SIGKILL, power loss), the transaction rolls back, the event is `pending` again, and the next worker sends it again: a duplicate print. ADR 002 and ADR 003 both name this as a precondition for unattended output.
2. The XPrinter's LAN module accepts a TCP connection and buffers the job even when the printer is offline, the cover is open or the paper is out, then prints it whenever the printer recovers, possibly hours later. The transport must query printer status before sending and refuse to send when the printer cannot print now.
3. Every device failure is terminal today (`failed`, manual `retry`). The roadmap asks for bounded automatic retry; it is only safe for failures known to precede any byte reaching the device.

## 2. Design

### 2.1 Event states

`events.state` gains two values: `dispatching` and `dead_letter`. Full set: `pending`, `dispatching`, `suppressed`, `delivered`, `failed`, `dead_letter`.

- `pending`: waiting for a worker (optionally with `next_attempt_at` in the future).
- `dispatching`: a worker committed its intent to send and is (or was) doing device I/O.
- `delivered` / `failed`: terminal outcome of an attempt. `failed` is reached immediately for post-byte or unclassified failures, or after automatic retry is exhausted for pre-byte failures.
- `dead_letter`: in doubt. The worker died while the row was `dispatching`; the bytes may or may not have reached the device. Never resent automatically.
- `suppressed`: unchanged.

### 2.2 Two transactions per tick

`Core::tick(&registry)` keeps its signature and return value (`Ok(true)` when it did work) but becomes three steps, implemented as public methods so tests can stop between them:

1. `pub fn claim(&mut self, registry: &Registry) -> Result<Option<Claim>>` — transaction A (`IMMEDIATE`): update heartbeat; return `None` if paused; select the oldest `pending` row whose `next_attempt_at` is NULL or `<= now`; render through the recorded instrument (an unknown instrument fails immediately as today with `instrument_unavailable`, inside this transaction, no `dispatching` state); store `rendered`; set `state='dispatching'`, `dispatch_started=<RFC 3339 now>`; commit. `Claim` carries event id, instrument id, `DeliveryRequest`, `RenderedPayload`, `started_at`, and the attempt number (count of existing attempts + 1).
2. Device I/O with **no transaction open**: `instrument.deliver(&request, &payload)`. The connection is idle, so host-side `status`, `pause`, `inject` are not blocked by a slow device.
3. `pub fn complete(&mut self, claim: Claim, outcome: Result<DeliveryReceipt, &'static str>) -> Result<()>` — transaction B (`IMMEDIATE`): insert the `attempts` row (as today: `result` = `delivered` or `failed`, `error_code`); then set the event row:
   - `Ok(receipt)` → `state='delivered'`, `receipt`, `dispatch_started=NULL`.
   - `Err(code)` with `code` in the pre-byte allowlist and `attempt_number <= retry_backoff.len()` → `state='pending'`, `next_attempt_at = now + retry_backoff[attempt_number-1]`, `dispatch_started=NULL`. The attempt row still says `failed` with the code, so status shows the history.
   - otherwise → `state='failed'`, `dispatch_started=NULL`.
   Only rows still in `dispatching` are updated (`WHERE event_id=?1 AND state='dispatching'`); if the row is not in that state any more (recovery ran in between), `complete` records nothing else and returns `Ok(())`.

`tick` prints the existing `{"action":"delivery",...}` line after `complete`, with `result` = `delivered`, `failed`, or `retry_scheduled`.

### 2.3 Recovery (dead letter)

`pub fn recover(&mut self) -> Result<usize>`: in one `IMMEDIATE` transaction, for every row in `dispatching`, insert an attempt row `{result:"dead_letter", error_code:"in_doubt", started_at: dispatch_started, completed_at: now}` and set `state='dead_letter'`, `dispatch_started=NULL`. Returns the count and prints `{"action":"recover","dead_letter":n}` when `n > 0`.

`recover` is called **only** by `machinectl run`, once, before the loop. It must not run in `Core::open` or in other commands: `machinectl status` from the host while the worker is mid-send must not dead-letter a live job. Document in `docs/architecture.md`: exactly one `run` worker per database; a second worker's startup would dead-letter the first worker's in-flight job. The existing concurrent-workers test keeps using `tick` only and stays valid: the second worker sees no `pending` row while the first holds a `dispatching` row and returns `Ok(false)`.

### 2.4 Manual commands

- `machinectl retry <event-id>`: unchanged semantics, `failed` → `pending` with the same `delivery_id` and `next_attempt_at=NULL`. Returns `queued:false` for any other state.
- `machinectl replay <event-id>` (new): allowed from `failed`, `dead_letter`, `delivered`. Rewrites `request` with a **new** `delivery_id` (UUID v4; `event_id` unchanged), clears `receipt`, sets `state='pending'`, `next_attempt_at=NULL`. Prints `{"action":"replay","queued":true,"delivery_id":"…"}`. A new `delivery_id` is required so the `file` transport writes a new artifact instead of reusing the old one. Rejects other states with `queued:false`.
- `machinectl help` lists `replay`. `run` prints `schema_version: 2` in its `started` line.

### 2.5 Bounded automatic retry

In `core`, an explicit allowlist `PRE_BYTE_CODES` of `DeviceError` codes that are known to occur before any payload byte is written: `device_missing`, `device_open_failed`, `device_permission_denied` (usb-lp open stage), `host_unresolved`, `connection_refused`, `connect_timeout`, `device_unreachable` (tcp-raw connect stage), and the new pre-flight codes `printer_offline`, `cover_open`, `paper_out`, `printer_error`, `status_timeout`, `status_invalid`. Verify each usb-lp code against `transports/usb-lp/src/lib.rs` before listing it: the usb-lp `paper_out`/`printer_error` from `LPGETSTATUS` happen before the write and may be listed; `write_failed`, `write_timeout`, `write_timeout_partial`, `short_write`, `device_disconnected`, `instrument_unavailable`, `render_or_delivery_failed` are never retried automatically.

`Core` gets `retry_backoff: Vec<Duration>`, default `[15 s, 60 s]` (three attempts at most), and `pub fn set_retry_backoff(&mut self, backoff: Vec<Duration>)` for tests. `next_attempt_at` is stored as epoch seconds. Status shows it for pending rows.

### 2.6 `tcp-raw` pre-flight

Config: `transport = { kind = "tcp-raw", host, port = 9100, write_timeout_ms = 10000, preflight = true, status_timeout_ms = 2000 }`. Validate `status_timeout_ms` in `100..=10000` like the write timeout.

In `TcpRaw::send`, after `connect_timeout` succeeds and before writing the body, when `preflight` is true, on the **same** stream:

1. `set_read_timeout(status_timeout)`.
2. For `n` in 1..=4: write `[0x10, 0x04, n]`, read exactly one byte. A read timeout or EOF → `DeviceError("status_timeout")`. A byte with bit 4 (`0x10`) clear or any of bits 0, 1, 7 set → `DeviceError("status_invalid")` (not an ESC/POS status byte).
3. Decode in this order and fail with the first match: byte 1 bit 3 (`0x08`) → `printer_offline`; byte 2 bit 2 (`0x04`) → `cover_open`; byte 4 bits `0x60` → `paper_out` (bits `0x0c` are "paper near end" and do not block); byte 3 bits `0x6c` → `printer_error`.
4. Then write the body, flush, half-close as today.

All pre-flight failures return before any payload byte is written, so they are in the pre-byte allowlist. The receipt stays `AckLevel::Submitted`.

Unit tests with a fake status responder (a `TcpListener` thread that answers each `DLE EOT n` with configured bytes and records everything else it receives): healthy `16 12 12 12` sends the body; `1e 12 12 12` → `printer_offline` and no body bytes received; cover open `16 16 12 12` → `cover_open`; paper out `16 12 12 72` → `paper_out`; near-end only `16 12 12 1e` sends; error `16 12 52 12` → `printer_error`; a silent peer → `status_timeout` within the timeout; a peer answering `00` → `status_invalid`; `preflight = false` sends without querying. Keep the existing tests.

### 2.7 Schema 2 migration

`core/migrations/002_dispatch.sql` rebuilds `events` with the new CHECK constraint and columns `dispatch_started TEXT` and `next_attempt_at INTEGER`, following SQLite's documented table-rebuild procedure: create `events_new`, `INSERT INTO events_new SELECT …` (new columns NULL), drop `events`, rename, `PRAGMA user_version = 2`. `attempts` and `memory` reference `events(event_id)`, so `Core::open` must run `PRAGMA foreign_keys=OFF` *before* opening the migration transaction (the pragma is a no-op inside a transaction), run `PRAGMA foreign_key_check` before commit, then set `foreign_keys=ON` again. `Core::open` migrates 0 → 1 → 2 in order; version 2 is accepted; higher versions are still refused.

Restore note (put in `docs/architecture.md` and the task-log entry): the first `machinectl run` after this change rewrites `var/state/neith.db` to schema 2 and an older binary then refuses it; copy `var/state/neith.db` to `var/state/neith.db.schema1` before starting the new image. Rollback = stop the stack, restore the copy, start the old image.

Test: build a schema-1 database in a temp dir with `001_initial.sql` plus a delivered row, an attempt and a memory record; open it with `Core`; assert `user_version` is 2, the rows survive, foreign keys are on, and a new event can be injected and delivered.

### 2.8 Status

`status()` rows additionally carry `next_attempt_at` (epoch seconds or null) and `dispatch_started` (RFC 3339 or null). Still no payload, rendered text or source in the output.

## 3. Files expected to change

- `core/src/lib.rs`: `Claim`, `claim`, `complete`, `recover`, `replay`, retry allowlist and backoff, `tick` composition, `open` migration path, status fields.
- `core/migrations/002_dispatch.sql` (new).
- `core/src/main.rs`: `replay`, `recover` before the run loop, `schema_version: 2`, help text.
- `core/src/instruments.rs`: `preflight`, `status_timeout_ms` for `tcp-raw`.
- `transports/tcp-raw/src/lib.rs`: pre-flight and tests.
- `core/tests/scenario.rs`: tests in section 4.
- `scripts/acceptance.py`: steps in section 5.
- Docs: new `docs/decisions/004-crash-safe-dispatch.md` (context, decision, consequences, restore note), `docs/architecture.md` (states, two-transaction tick, single worker, recovery), `README.md` command list, `docs/progress.md` (M1-05 done with evidence, M1-06 next, remaining M1 list), `docs/task-log.md` dated entry. Keep the `.toml` example in docs in sync with the new transport options; `config/instruments.toml` itself is untracked and must not be committed.

## 4. Tests to add in `core/tests/scenario.rs`

1. **Crash between claim and complete:** `claim` on a `file`-transport instrument, then drop the `Core` without `complete`; reopen the DB, `tick` does nothing (no `pending` row), no artifact exists; `recover()` returns 1; status shows `dead_letter`, one attempt with `error_code = "in_doubt"`; another `tick` still sends nothing; `replay` queues it; `tick` delivers exactly one artifact with the new `delivery_id`; `recover()` on a clean DB returns 0.
2. **Complete after recovery is a no-op:** claim, recover from a second `Core` on the same file (simulates the race), then `complete` with `Ok(receipt)`; the row stays `dead_letter` and no second attempt row appears.
3. **Bounded retry:** instrument with `usb-lp` path that does not exist (`device_missing`), `set_retry_backoff(vec![Duration::ZERO, Duration::ZERO])`: three ticks produce three attempts and the row ends `failed`; a fourth tick does nothing. With `set_retry_backoff(vec![Duration::from_secs(3600)])`: after the first failure the row is `pending` with `next_attempt_at` in the future and `tick` returns `Ok(false)`. The existing test `device_failures_are_recorded_with_codes_and_not_retried` becomes "not retried when backoff is empty": call `set_retry_backoff(vec![])` there or rename it accordingly.
4. **Post-byte failure is terminal:** a `tcp-raw` instrument against a listener that answers the pre-flight then never reads (reuse the stall pattern from the transport tests with a short `write_timeout_ms`); `write_timeout` → `failed` on the first attempt even with a non-empty backoff.
5. **Pre-flight blocks the send through Core:** `tcp-raw` instrument against the fake responder reporting `cover_open`: attempt recorded with `cover_open`, body never received, state `pending` with a scheduled retry; responder switches to healthy; next tick delivers and the responder received the ESC/POS bytes once.
6. **Replay rules:** `replay` on `suppressed` or `pending` returns false; on `delivered` creates a new `delivery_id` and a second artifact after `tick`; `retry` on `dead_letter` returns false.
7. **Schema migration:** section 2.7.
8. Keep all existing tests green; update `status` assertions where new fields appear.

## 5. `scripts/acceptance.py` additions (Compose, file simulator)

After the existing dedupe check and before the host-side inspection step:

- Inject a new event, wait for `delivered`. `dc('down')`. With `sqlite3` on the host, set that row to `state='dispatching', dispatch_started=<now>` and delete its receipt (this stands in for a kill mid-send; the Compose simulator cannot stall long enough for a real kill). `dc('up', '--wait')`: the `started` log line shows `schema_version: 2`; status shows `dead_letter`, attempts 2, `last_error == "in_doubt"`; no new artifact. `ctl('replay', id)` → `queued` true; wait for `delivered`, attempts 3; exactly one new artifact directory; `ctl('retry', id)` on the delivered row → `queued` false.
- Keep the final counts in the sqlite assertions consistent with the added rows.
- Run the script twice as it does today; both passes must print PASS.

## 6. Verification commands

```sh
make check                       # rustfmt, clippy, all tests, in Docker
python3 scripts/acceptance.py    # two Compose passes
```

Both must pass before the physical check in section 9. Report the test count.

## 7. Rules

- Follow `AGENTS.md`. Work on `main`; commit when the task is finished and verified, then push. Do not commit `.env`, `var/`, or `config/instruments.toml`.
- Never log or return message content from the worker, status, or error paths (the existing `PRIVATE_SENTINEL` checks must keep passing).
- No new crates unless necessary; `uuid` with the `v4` feature is already a dependency of `core` (check `Cargo.toml`; if `v4` is not enabled, enable it and update the lock file).
- Keep `DeliveryReceipt`, `DeliveryAttempt`, and event JSON backward compatible. No changes to the schema-1 event contract (`schema_version` of incoming events stays 1).
- Do not change `should_speak`, routing, drivers, or the `usb-lp` transport beyond what the allowlist verification needs.
- Do not implement M1-06 (`delivery enable|disable`), hourly/daily budgets, or the USB `LPGETSTATUS` pre-flight changes. Leave them in the progress tracker.

## 8. Tracker updates when done

In `docs/progress.md`: M1-05 → `Done <date>` with evidence (test count, acceptance passes, physical result from section 9), the "Next task" line → M1-06, the restore note mentioned in the state block. In `docs/task-log.md`: a dated entry listing what changed, what was verified and anything left out. Keep at most three open M1 tasks.

## 9. Physical check on the LAN printer (authorized)

Only after sections 6 pass. The printer is at `10.10.10.3:9100` (`config/instruments.toml`, `printer-1`, `tcp-raw`). The owner authorized **two** physical prints for this task: one normal delivery and one `replay`.

```sh
cp var/state/neith.db var/state/neith.db.schema1          # restore point, untracked
docker compose up -d --build --wait
docker compose logs --no-color neith | grep started         # expect schema_version 2
docker compose exec -T neith machinectl instruments
python3 - <<'PY' > /tmp/m1-05-event.json
import json, uuid, datetime
e = json.load(open('patterns/manual-observation/event.json'))
e['event_id'] = str(uuid.uuid4()); e['created_at'] = datetime.datetime.now(datetime.timezone.utc).isoformat().replace('+00:00','Z')
e['payload']['message'] = 'M1-05 crash-safe dispatch: pre-flight OK, one print'
print(json.dumps(e))
PY
docker compose exec -T neith machinectl inject - < /tmp/m1-05-event.json
docker compose exec -T neith machinectl status              # delivered, attempts 1, last_error null
docker compose exec -T neith machinectl replay <event-id>   # second physical print, new delivery_id
docker compose exec -T neith machinectl status              # delivered, attempts 2
docker compose down
```

Record both results in the tracker. If the printer reports a pre-flight code instead, record the code, do not retry by hand more than the automatic policy does, and ask the owner. Do not run any other physical drill (cover open, paper out, cable pull) unless the owner is present and says so; list them as remaining M1 drills.
