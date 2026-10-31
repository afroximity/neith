# Event schema 1

The executable contract is the Serde `Event` type in `contracts/src/lib.rs`; `patterns/manual-observation/event.json` is the runnable example.

| Field | Contract |
| --- | --- |
| `event_id` | Non-nil UUID, immutable idempotency key |
| `schema_version` | Integer `1`; other versions rejected |
| `event_type` | 1–128 ASCII letters, numbers, `.`, `_`, `-`; policy recognizes `observation.manual` and `owner.message`; `heartbeat.tick` is internal (scheduler) and never speaks (ADR 006) |
| `created_at` | RFC 3339 timestamp with timezone, normalized to UTC |
| `source` | Same lexical constraints as event type |
| `payload` | Observation object containing `message` |
| `thread_id` | Optional non-nil UUID, or null |
| `privacy` | `public` or `private` |
| `urgency` | `low`, `normal`, or `urgent`; only `urgent` passes quiet hours |
| `delivery_state` | Must be `pending` on intake; current state stored separately |

Message is nonblank, at most 2048 UTF-8 bytes, and contains no control characters except newline. The CLI caps input JSON at 16 KiB. Unknown Event/Observation fields, unknown enums, invalid UUIDs/timestamps, and malformed JSON are rejected. Historical timestamps are allowed for deterministic fixture replay; `created_at` does not schedule delivery (quiet hours, novelty and the budget use Core's clock at intake).

Lifecycle: `pending -> delivered | failed`; ineligible intake becomes `suppressed`; an owner message in quiet hours stays `pending` (`deferred_quiet_hours`) until re-evaluated; explicit retry permits `failed -> pending`. Immutable original JSON always retains its submitted pending state. Read the state column or `machinectl status` for current delivery state.

Schema evolution is explicit: adding/changing accepted fields requires a contract-version decision, compatibility tests, and (if stored shape changes) a database migration. Do not silently accept incompatible versions. Versioned schema support is not a generalized migration framework.

One event creates at most one M0 delivery request, so delivery ID equals event ID. Multiple attempts retain that delivery ID. Receipts identify the event, delivery, adapter, start/end timestamps, result, and relative artifact path. Memory records identify when a witness was durably accepted, without adding speculative memory semantics.
