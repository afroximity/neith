# Event schema 1

The executable contract is the Serde `Event` type in `contracts/src/lib.rs`; `patterns/manual-observation/event.json` is the runnable example.

| Field | Contract |
| --- | --- |
| `event_id` | Non-nil UUID, immutable idempotency key |
| `schema_version` | Integer `1`; other versions rejected |
| `event_type` | 1–128 ASCII letters, numbers, `.`, `_`, `-`; policy recognizes `observation.manual`, `owner.message` and `owner.call` (a request for the call channel, ADR 010); `heartbeat.tick` (scheduler) and `telephone.unanswered` (voicemail event, source `neith.telephony`) are internal and never speak |
| `created_at` | RFC 3339 timestamp with timezone, normalized to UTC |
| `source` | Same lexical constraints as event type |
| `payload` | Observation object containing `message` |
| `thread_id` | Optional non-nil UUID, or null |
| `privacy` | `public` or `private` |
| `urgency` | `low`, `normal`, or `urgent`; only `urgent` passes quiet hours |
| `delivery_state` | Must be `pending` on intake; current state stored separately |

Message is nonblank, at most 2048 UTF-8 bytes, and contains no control characters except newline. The CLI caps input JSON at 16 KiB. Unknown Event/Observation fields, unknown enums, invalid UUIDs/timestamps, and malformed JSON are rejected. Historical timestamps are allowed for deterministic fixture replay; `created_at` does not schedule delivery (quiet hours, novelty and the budget use Core's clock at intake).

Requesting a call (M4, ADR 010): an event of type `owner.call` asks for the call channel; no payload field was added, so schema 1 and stored bodies are unchanged. `message` is spoken verbatim and must be at most 1000 characters (longer calls fail at render as `render_or_delivery_failed`); privacy must be `public` (`private_call_unsupported` otherwise). In quiet hours only `urgent` calls pass; others are suppressed as `quiet_hours_call` and never deferred. Novelty and the communication budget do not apply (owner request). `machinectl call` builds this event with source `machinectl`. A call that ends unanswered or busy after its retries records a `telephone.unanswered` event whose `thread_id` is the call's `event_id` and whose message is a JSON object of codes (`call_event_id`, `instrument`, `code`, `attempts`), never the spoken text.

Phone messages (ADR 014): Core itself records an `owner.message` with source `phone` and privacy `private` for each recording the owner leaves; `created_at` is when the owner spoke and `message` is the transcript, or `[ses kaydı: metin yok]` when there are no words. Keys and the recording ID are not in the event (schema 1 is unchanged); they live in the `recordings` row linked by `event_id`. The row then carries the reply: `awaiting_disposition` → `phone_reply_scheduled` (pending until the rolled `next_attempt_at`) or `suppressed` (`remember_only`, `disposition_silence`, `dice_silence`, `no_offered_instrument`). Injected events with source `phone` take the ordinary `owner.message` path.

Lifecycle: `pending -> delivered | failed`; ineligible intake becomes `suppressed`; an owner message in quiet hours stays `pending` (`deferred_quiet_hours`) until re-evaluated; explicit retry permits `failed -> pending`. Immutable original JSON always retains its submitted pending state. Read the state column or `machinectl status` for current delivery state.

Schema evolution is explicit: adding/changing accepted fields requires a contract-version decision, compatibility tests, and (if stored shape changes) a database migration. Do not silently accept incompatible versions. Versioned schema support is not a generalized migration framework.

One event creates at most one M0 delivery request, so delivery ID equals event ID. Multiple attempts retain that delivery ID. Receipts identify the event, delivery, adapter, start/end timestamps, result, and relative artifact path. Memory records identify when a witness was durably accepted, without adding speculative memory semantics.

Interactive calls (ADR 015): `MessageIntent` may carry optional `segments` (`{"tts"}`, `{"audio":"clips/<file>.wav"}`, `{"pause_ms"}`, `{"collect":{max_digits,timeout_s,valid}}`), which only the `speech` driver uses; every other driver prints `text`. The field is omitted when unset, so existing requests and payloads are byte-identical; retention redaction drops the segments with the text.
