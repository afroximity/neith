# ADR 010: call channel in Core: `owner.call`, `speech` driver, `telephony` transport, call lane, voicemail event

Status: accepted 2026-10-31 (M4+M5 batch 1, agent C; spec [tasks/m4-batch1.md](../tasks/m4-batch1.md)). The telephony daemon itself is ADR 009 (agent T).

## Context

M4 and M5 are one telephone milestone on the real phone (HT802 FXS1 + the Harel phone, endpoint `ht802-1`), with a softphone (`lab-1`) as the automated test double. Exit criteria: one `machinectl` command rings the phone; on answer, after a defined silence, the message plays and the call hangs up; an unanswered call becomes a retry or a voicemail event according to policy; LAN only. M5 adds an emergency stop, a night policy for calls, and independence: the printer works while telephony or the phone is down, and the phone works while the printer is down.

Core already had a channel-neutral request, instruments as driver + transport (ADR 003), crash-safe claim/complete with pre-byte retries (ADR 004), a default-off gate and physical budgets (ADR 005), and the policy pipeline (ADR 006).

## Decision

- **Channel.** `ChannelClass::Call` (`"call"`) accepts public content only; private calls wait for M6 policy. Receipts of answered calls say `AckLevel::Answered` (`"answered"`); printers keep `submitted`/`stored`. `DeliveryReceipt` gains an optional `detail` (device metadata: endpoint, `ring_ms`, `talk_ms`, `audio_ms`, `audio_sha256`, daemon `error`), omitted when empty, so stored receipts and file artifacts are unchanged. No database migration: schema stays 5.
- **Requesting a call: event type `owner.call`** (the smallest backward-compatible change; no new payload field, so `Observation` and stored bodies are untouched). The message is spoken verbatim (no provider wording). Policy: `event_type` allows it; a `channel` check refuses private content (`private_call_unsupported`); `low` urgency is suppressed as usual; **quiet hours pass `urgent` only and never defer a call** (`quiet_hours_call`, a stale call is worse than none); novelty and the communication budget are bypassed as for `owner.message` (owner request; fingerprints are recorded with `autonomous = 0`). Retention redacts `owner.call` text at `owner_text_days` like owner messages. Autonomous observations never take the call channel in M4.
- **Routing.** Several call instruments may be configured (exception to ADR 003's one-per-class rule): policy routes to the **first** call instrument in the config; `machinectl call <instrument-id>` names one explicitly (`Core::inject_to`), and the `route` check fails (`no_call_instrument`) if the target is not a configured call instrument. Configure `phone-1` first so it is the default; `lab-1` is reached by name.
- **Driver `speech`** (`drivers/speech`, `neith-speech`): normalizes whitespace, requires 1..=1000 characters, refuses control characters, and renders a `CallIntent` (`text`, `preset`, `pre_silence_ms`, `ring_timeout_s`, `max_call_s`) as JSON with media type `application/vnd.neith.call+json`; the preview is the text. Presets are validated lexically (`[a-z0-9_-]{1,32}`); the daemon decides whether one exists (`invalid` otherwise). Bounds: `pre_silence_ms` 0..=5000, `ring_timeout_s` 5..=120, `max_call_s` 10..=300.
- **Transport `telephony`** (`transports/telephony`, `neith-telephony-transport`): NDJSON over the Unix socket (default `/run/neith/telephony.sock` = host `var/run/telephony.sock`), one request per connection. Request: `{"id","delivery_id","endpoint","caller_id","text","preset","pre_silence_ms","ring_timeout_s","max_call_s"}`; response `{"id","outcome","ring_ms","talk_ms","audio_sha256","audio_ms","error"}` (unknown fields ignored, `id` must echo). The client waits `ring_timeout_s + max_call_s + 10 + 5` s. Probe: `{"op":"health"}` → `{"ok":true,"registered":{"lab-1":true,"ht802-1":false},"engine":"piper"}`; ready when `ok` and this instrument's endpoint is registered (`endpoint_unregistered`, `telephony_unhealthy` otherwise). **Note for agent T:** the health request has no `id` and no other field; answer it on the same connection and close; `registered` maps every configured endpoint name to a boolean; `engine` is a short `[a-z0-9_-]` name.
- **Outcome codes.**

  | Daemon / client | Code | Retried | Budget-counted |
  | --- | --- | --- | --- |
  | `answered` (also with `error: "hangup_during_message"`) | delivered, `answered` | n/a | yes |
  | `no_answer` | `call_no_answer` | yes | no |
  | `busy` | `call_busy` | yes | no |
  | `rejected` | `call_rejected` | yes | no |
  | `unavailable`, socket missing/refused, write failed | `telephony_unavailable` | yes | no |
  | `failed` | `call_failed` | no | yes |
  | `invalid`, or a payload the transport refuses | `call_invalid` | no | yes |
  | no response before the deadline | `telephony_timeout` | no | yes (in doubt) |
  | malformed, wrong `id`, closed without a line | `telephony_protocol` | no | yes (in doubt) |

  The four pre-message codes join `PRE_BYTE_CODES`: nothing was heard, so they are retried and cost no budget (ADR 004/005 semantics). Once the request reached the daemon without a valid answer the call may have happened, so the timeout and protocol codes are terminal and counted, like `write_timeout` for printers.
- **Retry per instrument.** `retry = { backoff_s = [...] }` (at most 5 delays, 1..=86400 s) overrides Core's 15/60 s for that instrument; call instruments default to `[300, 900]`. The effective backoff travels on the `Claim`.
- **Voicemail event.** When a call ends `failed` with `call_no_answer` or `call_busy` and no retry left, the completing transaction records a `telephone.unanswered` event (`source: neith.telephony`, `thread_id` = the call's event ID, payload = JSON facts: call event, instrument, code, attempts; no text). Policy suppresses it (`telephone_unanswered`, check detail `internal_never_speaks`); it gets an episode and an audit row on both events (`telephone_unanswered`), and the worker logs `{"action":"telephone_unanswered",...}`. It never routes or speaks. `call_rejected` and terminal failures do not create one (not "unanswered"); real voicemail is M6.
- **Gate and budgets.** Telephony instruments are physical: the gate starts **off** (`machinectl delivery enable lab-1`), and the default budget is **3 per hour, 10 per day** (`limits` overrides).
- **Independence (M5): call lane.** `Core::tick_lane(registry, Lane)` claims only `Lane::Print` (non-call instruments and unknown ones) or `Lane::Call` jobs; `tick` keeps `Lane::All` for tests and the simulation. `machinectl run` dispatches call jobs on a `call-worker` thread with its own SQLite connection; the main loop keeps scheduling, composing and printing. Claims remain single per row (immediate transactions), `recover` runs once at start before the call thread exists and dead-letters in-flight calls like prints (never redialled automatically). If the call thread fails, `run` exits non-zero and Compose restarts it. A hung daemon therefore delays only other calls; a dead printer only other prints.
- **Emergency stops.** `machinectl pause` stops all new output (calls included); `machinectl delivery disable phone-1` stops the phone only. Both take effect at the next claim; a call already ringing ends by itself within `ring_timeout_s + max_call_s` (or hang up the handset). Stopping the telephony service is the third stop; jobs then wait as `telephony_unavailable` retries.
- **`machinectl call <instrument-id> "<text>" [--urgent] [--wait N]`** validates the arguments without echoing the text, injects an `owner.call` (source `machinectl`, public) routed to that instrument, prints `{"action":"call","event_id","instrument","urgent","decision","state"}`, and with `--wait N` (1..=600) polls until the row settles and prints `{"action":"call_result", state, decision, attempts, last_error, next_attempt_at, ack, call, voicemail_event, settled, waiting}`. It needs the `run` worker. `status` rows gain `ack` (receipt result); `explain` shows the receipt with its call `detail`.

## Consequences

- One instruments file can hold `phone-1` (primary, first) and `lab-1`; the softphone is never reached by policy, only by name.
- A call's text lives in the event row and the rendered payload only; logs, status, explain, audit and the receipt never contain it. The daemon must not log it either (ADR 009).
- A busy Unix-socket backlog could block `connect`; the daemon accepts promptly, so this is accepted for M4.
- The dashboard still prints only; a `Telefon` choice can map to `owner.call` later.

## Note 2026-11-02: owner calls bypass the physical budget

The owner found their own `machinectl call` held as `budget_hour` after three Neith-initiated calls that morning. The physical budget exists to limit Neith's own output, not explicit owner requests. `claim` now separates the gate (holds everything) from the budget (holds everything except `owner.call`); `status` reports no budget wait for owner calls. Owner-call attempts still count toward the window, so Neith's own calls wait longer after them. Pause, the delivery gate and the quiet-hours intake rule (`--urgent` only) still apply. `deploy/pbx-spike/say.sh` wraps `machinectl call phone-1`.
