# M1 operator drills: one LAN printer, owner present

Written 2026-10-31 (M1-08). These drills close the roadmap's M1 physical criteria: pause produces no output, paper out / disconnect does not retry forever, a crash mid-send does not reprint, and the delivery gate and budgets hold. They need the owner at the printer. **Drills 2–5 each produce at most one physical slip; the owner authorizes each one at run time.** Drill 1 prints exactly one slip. Nothing here runs unattended.

## Setup (once per session)

- Printer: Xprinter POS-80, LAN module at `10.10.10.3:9100` on the device LAN ([device network](../neith-device-network.md)), paper loaded, cover closed.
- `config/instruments.toml` (untracked) has the printer as the public instrument:

  ```toml
  [[instrument]]
  id = "printer-1"
  channel_class = "print_public"
  driver = { kind = "escpos", paper = "80mm", codepage = "cp437", codepage_index = 0 }
  transport = { kind = "tcp-raw", host = "10.10.10.3", port = 9100, preflight = true, status_timeout_ms = 2000 }
  ```

- Start the stack (LAN printers need no Compose override) and define two shell helpers (paste as is; the heredoc lines must stay unindented). Drill events are written under `var/` (untracked); `source = "drill.m1"` marks them.

```sh
docker compose up -d --build --wait
mc() { docker compose exec -T neith machinectl "$@"; }
mkevent() {  # $1 = file, $2 = message; prints the new event ID
python3 - "$1" "$2" <<'EOF'
import datetime, json, sys, uuid
e = {"event_id": str(uuid.uuid4()), "schema_version": 1, "event_type": "observation.manual",
     "created_at": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
     "source": "drill.m1", "payload": {"message": sys.argv[2]}, "thread_id": None,
     "privacy": "public", "urgency": "normal", "delivery_state": "pending"}
open(sys.argv[1], "w").write(json.dumps(e))
print(e["event_id"])
EOF
}
mc instruments          # printer-1, escpos, tcp-raw
mc probe printer-1      # expect "ready":true,"code":null,"detail":{"bytes":"16121212",...}
```

- If the build includes M1-06 (schema 3), physical instruments start disabled: run `mc delivery enable printer-1` before drills 1–5 and check `mc status` shows `printer-1` with `delivery_enabled: true`.
- `mc probe printer-1` never prints and never opens the database. It sends only the four `DLE EOT n` status queries (12 bytes) and closes. Its `detail.bytes` are the four raw status bytes in hex; `detail.flags` decodes them (`offline`, `cover_open`, `paper_near_end`, `paper_out`, `error`, ...).
- Retry timing for pre-byte failures: attempt 1 at once, attempt 2 after 15 s, attempt 3 after 60 s more, then `failed` (about 80 s in all). `next_attempt_at` in `mc status` is epoch seconds.

For each drill, record in `docs/progress.md` (M1 evidence): date, drill number, event ID prefix, the `probe` and final `status` row (state, attempts, last_error), slips printed, and pass/fail.

## Drill 1: pause holds output across a restart

Preconditions: printer ready (`probe` ready), queue empty of pending events.

```sh
mc pause
ID=$(mkevent var/drill-1.json "Drill 1: pause")
mc inject - < var/drill-1.json            # "result":"recorded"
sleep 2; mc status                        # row $ID: state "pending", attempts 0
docker compose down && docker compose up -d --wait
sleep 2; mc status                        # "paused": true, row still "pending", attempts 0
mc resume
sleep 2; mc status                        # row: "delivered", attempts 1, last_error null
mc inject - < var/drill-1.json            # "deduplicated"
```

Expected paper: nothing until `resume`, then exactly one slip "Drill 1: pause". No slip after the re-inject.
Pass: zero slips while paused (including across the restart), one slip after resume, `delivered` with 1 attempt. Fail: any slip while paused, or a second slip.

## Drill 2: paper out (answers the open M1-05 question)

Question being answered: do the LAN module's status replies report paper end? Two malformed M1-05 slips passed the pre-flight while paper was reportedly running out.

Preconditions: printer ready. Open the cover, remove the roll, close the cover.

```sh
mc probe printer-1
```

Expected: `"ready":false,"code":"paper_out"`, `detail.flags.paper_out: true` (byte 4 has `0x60` set, e.g. `bytes` ending in `72` or `7e`). Record the full `detail.bytes`.

- **If `probe` shows `ready: true`** (or only `paper_near_end`): the LAN module does not report paper end. Record "paper-out detection unreliable on this printer over LAN: probe bytes `<hex>` with no paper", do **not** inject (the job would be sent and buffered or printed blank), reload paper, and mark drill 2 "failed: hardware limitation". Paper-out safety then relies on the owner and the budget, not the pre-flight.
- Also try with a nearly empty roll if one is available: `paper_near_end: true` with `ready: true` is the expected near-end report.

If `probe` shows `paper_out`, continue (owner authorizes one slip):

```sh
ID=$(mkevent var/drill-2.json "Drill 2: paper out")
mc inject - < var/drill-2.json
sleep 2;  mc status    # row: "pending", attempts 1, last_error "paper_out", next_attempt_at ~ +15 s
sleep 20; mc status    # attempts 2, last_error "paper_out", next_attempt_at ~ +60 s
sleep 65; mc status    # state "failed", attempts 3, last_error "paper_out", next_attempt_at null
# Reload paper, close the cover.
mc probe printer-1     # ready again
sleep 30; mc status    # still "failed", attempts 3: nothing printed by itself
mc retry "$ID"         # "queued": true
sleep 2;  mc status    # "delivered", attempts 4
```

Expected paper: nothing while paper is out and nothing after reloading until `retry`; then one slip.
Pass: exactly 3 automatic attempts all `paper_out`, `failed`, no late print after reload, one slip after `retry`. Fail: more than 3 automatic attempts, any slip before `retry`, or a second slip.

## Drill 3: cover open

Same shape as drill 2 with the cover open (paper loaded).

```sh
mc probe printer-1     # "ready":false,"code":"cover_open", flags.cover_open true (byte 2 has 0x04)
ID=$(mkevent var/drill-3.json "Drill 3: cover open")
mc inject - < var/drill-3.json
sleep 2;  mc status    # pending, attempts 1, last_error "cover_open"
sleep 85; mc status    # failed, attempts 3, last_error "cover_open"
# Close the cover.
mc probe printer-1     # ready
sleep 30; mc status    # still failed: no print
mc retry "$ID"; sleep 2; mc status   # delivered, attempts 4
```

Pass: 3 attempts all `cover_open`, nothing printed until `retry`, then one slip. If `probe` shows `printer_offline` instead of `cover_open` with the cover open, record it (the module reports the cover through the offline bit) and treat either code as pass.

## Drill 4: cable pull / power off

Two variants; run one or both. The risk tested is the LAN module's buffer: a job sent while the printer cannot print could print much later. The pre-flight connects first, so a dead link fails before any byte.

4a, cable: unplug the printer's Ethernet cable at the switch.
4b, power: switch the printer off.

```sh
mc probe printer-1     # "ready":false, "code":"connect_timeout" (or "device_unreachable"), detail null
ID=$(mkevent var/drill-4.json "Drill 4: link down")
mc inject - < var/drill-4.json
sleep 5;  mc status    # pending, attempts 1, last_error connect_timeout|device_unreachable
sleep 85; mc status    # failed, attempts 3
# Restore the cable / power the printer on; wait for it to boot (~10 s).
mc probe printer-1     # ready
sleep 60; mc status    # still failed, and no slip came out
mc retry "$ID"; sleep 2; mc status   # delivered, attempts 4, one slip
```

Pass: bounded retry ending `failed`, no late print after the link or power returns, one slip after `retry`. If a slip ever prints without `retry`, power-cycle the printer to clear the module buffer, record the bytes and timing, and mark fail.

## Drill 5: kill during a real send

Tests at-most-once after a crash ([ADR 004](../decisions/004-crash-safe-dispatch.md)). The send window is short (one connect, the 12-byte pre-flight and about 2 KB), so the kill can land before, during or after it. Use the longest allowed message to widen it.

```sh
ID=$(mkevent var/drill-5.json "$(python3 -c 'print("Drill 5: kill mid-send. " + "x" * 2000)')")
mc pause
mc inject - < var/drill-5.json
mc resume; docker compose kill -s SIGKILL neith
docker compose up -d --wait
docker compose logs --tail 5 neith     # startup line
mc status
```

Each outcome is acceptable if it produced at most one slip; record which one happened:

| Kill landed | `status` after restart | Paper |
| --- | --- | --- |
| before the claim | `pending`, then `delivered` with 1 attempt | one slip after restart |
| during the send (`dispatching`) | `dead_letter`, attempts 1, last_error `in_doubt` | zero or one slip (in doubt); never a second one by itself |
| after completion | `delivered`, attempts 1 | one slip before the kill |

For a dead letter: check the paper, wait 60 s and confirm `mc status` still shows `dead_letter` and no new slip; then, only if the owner wants the slip, `mc replay "$ID"` (new delivery ID) prints exactly one more. Repeat the drill (new event) until a `dead_letter` has been observed once, or record after three tries that the window was not hit (the dead-letter path is covered by `scripts/acceptance.py`).

Pass: never more than one slip per event without an explicit `replay`; no automatic resend of a `dead_letter`.

## Drill 6: delivery gate and budgets (after M1-06/M1-07)

Requires the M1-06/07 build (schema 3). Use `mc delivery`, `mc audit` and `status.instruments[].budget`.

```sh
mc delivery disable printer-1
ID=$(mkevent var/drill-6a.json "Drill 6: gate")
mc inject - < var/drill-6a.json
sleep 2; mc status    # pending, waiting "delivery_disabled", attempts 0; no slip
docker compose down && docker compose up -d --wait
sleep 2; mc status    # still pending, no slip
mc delivery enable printer-1
sleep 2; mc status    # delivered, attempts 1: one slip
mc audit 20           # delivery_disabled, delivery_enabled rows; no message text
```

Budget: with `per_hour = 2` configured for `printer-1` (see `config/instruments.example.toml` after M1-07), inject three drill events: two print, the third stays `pending` with `waiting: "budget_hour"` and `status.instruments[].budget.next_slot_at` set. Lower the budget only for this drill and restore it afterwards. Re-inject one of them and check `mc audit` has a `suppressed_duplicate` row.

Pass: nothing prints while disabled (including across restart), one slip on enable, the third budget event waits, audit rows present without content.
