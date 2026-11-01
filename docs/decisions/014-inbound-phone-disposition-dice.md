# ADR 014: inbound phone messages in Core: recordings, speech-to-text connector, disposition, dice, roles, immersion

Status: accepted 2026-11-01 (phone batch 2, agent C2; spec [tasks/m4-batch2.md](../tasks/m4-batch2.md) section C2 and fixed interfaces 1–5). The telephony side (inbound dialplan, inbox, atmosphere, TTS engines) is ADR 011, the speech-to-text service ADR 012, the model connectors and structured output ADR 013.

## Context

Owner decisions (vision §4, 2026-10-31/11-01): the phone is **asynchronous and eerie**. The owner lifts the handset, speaks and hangs up; Neith never answers on that call. Later it picks channel, timing and tone inside a deterministic envelope, with seeded randomness that is unpredictable to the owner but explainable. Keys: `9` means "I need an answer", `0` "just remember". The raw audio is kept (private, explicit retention and delete). Every AI function is a pluggable connector with local and cloud options; "the model" is whichever connector `config/neith.toml` selects. One printer can serve everything; roles are configuration the model reads.

Core already had the call channel and voicemail event (ADR 010), the compose step with fallback text and provider traces (ADR 008), crash-safe dispatch (ADR 004), the gate and budgets (ADR 005) and the policy pipeline (ADR 006).

## Decision

### Pipeline (three layers)

1. **Intake.** A separate `inbound-worker` thread (own SQLite connection, started by `run` when `[telephony] inbound = true`) polls the telephony socket every `poll_s` seconds with `{"op":"inbox"}`. Each item (interface 1 metadata; invalid IDs or non-DTMF keys are dropped and stay unacknowledged) is stored with `INSERT OR IGNORE` into `recordings` and committed, **then** acknowledged with `{"op":"ack","id"}`; a failed ack only repeats the idempotent insert next time. The WAV path is the daemon's optional `path`, else `<YYYY-MM of started_at, UTC>/<id>.wav`, else whichever month directory holds `<id>.wav`.
2. **Transcription** (same thread, **outside any transaction**): the oldest pending recording goes to the STT connector; a transaction then stores the transcript and records an `owner.message` event, source `phone`, `privacy: private`, `created_at` = the recording's `started_at`, payload = the transcript (control characters folded, cut to 2048 bytes) or `[ses kaydı: metin yok]` when there are no words. The recording row links the event (`recordings.event_id`): that link, not the event body, carries keys and the recording ID (schema 1 is unchanged). Empty recordings skip STT (`not_needed`); `disabled` skips it (`skipped`); retryable errors (`stt_unavailable`, `stt_timeout`, `timeout`, `engine_unavailable`) retry after 60/300/900 s with a `stt_retry` audit row, then `failed`; the message is recorded either way so keys still work.
3. **Disposition** (`Core::dispose`, main loop, like `compose`: model call with no transaction open, heartbeat promise first). Key `0` (and no `9`) never gets here: intake already settles the row as `suppressed` / `remember_only` with an episode, no model call. Otherwise the model receives facts: transcript (or null), keys, `need_answer`, empty flag, local time and weekday of the message and of now, quiet-hours state, cached weather, the last 8 episodes (kinds, times, public decision codes) and the **offered instruments** `{id, kind: print|call, role}`. It returns interface 5 through `Output::Json` with an enum of the offered IDs plus `none`. Core re-validates the value (channel in the offer, delay/register enums, hook shape, text sanitized to `[disposition] max_chars`). A missing, invalid or unavailable answer gives the **deterministic fallback**: first offered printer (else first offered), `hours`, `plain`, `Duydum. Not ettim.`.

### Offered instruments

An instrument is offered when its delivery gate is on and either it is a printer that accepts private content (`print_private`, or `channel_classes` including it), or it is a call instrument **whose endpoint is the line the message came from**. Calls accept public content only (ADR 010); a phone reply on the owner's own line is the deliberate exception: its request is marked `public` for the call channel, printed replies stay `private`. Nothing offered → `suppressed` / `no_offered_instrument` (no model call).

### Envelope and keys

- Key `9`: `none` is not an answer. Core asks once more with `none_not_allowed: true` and a schema without `none`; still none or invalid → the fallback on the first offered printer. Key 9 is never silenced by the dice, and its time is capped at the end of the next allowed window: one minute before tonight's `quiet_start`, or `quiet_end + soon_hi` when asked during quiet hours (5 h without quiet hours).
- Quiet hours: a rolled time inside quiet hours moves to `quiet_end` (check `quiet_hours`: `moved` for print, `call_waits` for calls). The claim step additionally never starts a phone-reply **call** during quiet hours, even if a retry or budget wait made the row due there. Phone messages are normal urgency, so a call never rings at night.
- Budgets, gate, pause, crash safety: unchanged. The reply is the phone event's own row: `state pending`, `decision phone_reply_scheduled`, `instrument`, `request`, `next_attempt_at` = the delivery time. `status` shows `waiting: "disposition"` before and `"scheduled"` after.

### Dice

Seed = HMAC-SHA256(salt, event ID) with a random 32-byte-hex salt created once in `settings.dice_salt` (never shown). Four rolls `u = SHA-256(seed ‖ k)[0..8] >> 11 / 2^53` (silence, echo, delay, extra), each in `[0, 1)`:

| Delay | Delivery time |
| --- | --- |
| `soon` | now + `soon_minutes` (default 2–20 min), uniform by the delay roll |
| `hours` | now + `hours_minutes` (default 40 min – 5 h) |
| `tomorrow` | next local day, uniform between `quiet_end + 30 min` and `tomorrow_latest` (21:00) |
| `when_relevant` | with the next daily summary (`daily_summary_at` + 1–15 min); without daily summaries `when_relevant_days` (1–4 days) |

`silence_p` (0.1) silences a reply that is not key 9 (`dice_silence`); `echo_p` (0.05) or a `mention_later` hook schedules a **late echo** 2–6 days later in `behaviour_state('echo', event_id)`; the first daily summary after that adds `echo: {weekday, time, days_ago}` to its facts (never the words), its fallback appends "`<gün> <saat>`. Unutmadım.", and a `late_echo` audit row links both events. Seed, rolls, probabilities, outcome and delivery time are the `dice` audit row; the model's channel/delay/register/hook, outcome, provider call IDs and the re-ask are the `disposition` audit row; both, plus the `stage: disposition` policy entry with named checks (`keys`, `offered`, `model`, `key9_reask`, `key9_cap`, `quiet_hours`, `dice`), appear in `machinectl explain`. Config: `[disposition] silence_p, echo_p, soon_minutes, hours_minutes, tomorrow_latest, when_relevant_days, max_chars`.

### Privacy

The transcript lives in `recordings.transcript` and the event body only; the model's `reason` ("stored privately") in `recordings.reason`. Logs, `status`, `audit`, `explain`, `memory`, `recordings` and the worker summaries carry IDs, keys, codes, timings and rolls. Owner-text retention redacts the event body at `owner_text_days` as for every owner message.

### Recordings retention and commands

`[retention] recordings_days = 0` keeps recordings forever (owner decision); N > 0 deletes them in the daily retention pass (`recordings_deleted` count). `machinectl recordings [N]` lists metadata (id, endpoint, times, duration, keys, empty, STT state/engine/model, event, audio present, transcript present). `machinectl recordings delete <id> | --all` removes the WAV and JSON files, replaces the transcript with `[redacted]`, drops the reason, redacts the owner's words in the event (fully when settled; only the body while a reply is still pending, so the reply survives) and writes a `recording_deleted` audit row.

### Speech-to-text connector

`core/src/stt.rs`: trait `SpeechToText` with `disabled`, `fake` (tests) and `service` (client of interface 3 on `/run/neith/stt.sock`, NDJSON, id echo checked, engine/model names sanitized, transcript cut to 8000 characters). `[stt] connector, socket, timeout_s, language`. The service decides between a local model and a cloud endpoint (ADR 012); Core never knows which.

### Roles and multi-class instruments

Instrument config gains `role` (free text, 1–200 characters, one line) and `channel_classes = [..]` as an alternative to `channel_class` (exactly one of both; no duplicates; `call` only alone). Routing (`Registry::route`, explicit targets) uses `serves(class)`; `deliver` accepts content when any served class accepts its privacy; at most one instrument per print class (calls excepted) still holds, now across all listed classes. `status.instruments` and `machinectl instruments` show `channel_classes` and `role`. Without `channel_classes` the M3 no-leak rule is unchanged.

### Immersion

Printed phone replies open with `KAYIT HH:MM` (local time of the owner's message), a blank line, then the reply; no greeting or sign-off; the `single_line` register is one line of at most 80 characters. Calls take the atmosphere profile and optional engine: `CallIntent` and the telephony request gain optional `atmosphere` and `engine` fields (omitted when unset, so older payloads stay byte-identical; validated lexically, the daemon decides which exist). The speech driver takes them from its own `atmosphere`/`engine` keys, else from `[telephony] atmosphere` (default `line`) / `engine`.

### Schema 6

Migration `006_recordings.sql` (additive): table `recordings` (id, path, endpoint, audio_sha256, duration_ms, keys, started_at, ended_at, hangup_by, empty, received_at, transcript, stt_state, stt_attempts, stt_next_at, stt_error, stt_engine, stt_model, transcribed_at, event_id, reason, deleted_at). Schema 7+ is refused.

### Structured output shim

Interface 4 (`Output::Json`, `Composed.json`, `Fake::with_json`) is agent P's. Until it merges, `core/src/model.rs` emulates it on the text API (parse the text as JSON; plain `fake` returns the schema's deterministic default; validate required keys, enums, string types) and offers `FakeJson` for tests. The integrator replaces `model::compose_json` with a call that sets `req.output` and reads `composed.json`, and `FakeJson::new` with `Fake::with_json`; nothing else changes.

### Config surface

`[provider]` also accepts `connector = "openai-compatible"` with `base_url`, `model`, `api_key_env` (the variable's name, never the key) for agent P's HTTP connector; `[telephony] inbound, socket, poll_s, atmosphere, engine`; `[stt]`; `[disposition]`; `[retention] recordings_days`. Compose mounts `./var/recordings:/recordings` (rw, `NEITH_RECORDINGS=/recordings`); `scripts/init.sh` creates `var/recordings` with mode 0700.

## Consequences

- One worker per database still holds; the inbound thread only inserts recordings and phone events and never claims jobs.
- A model that always says `none` costs two calls for each key-9 message; the re-ask is bounded at one.
- The envelope uses the rolled time, not the time the job finally runs: a reply held by the gate or a budget prints later than rolled, as any job does; calls still never ring in quiet hours.
- The dice salt lives in the database; restoring a backup restores the salt, so explanations stay reproducible.
- `inbound = false` by default: an existing deployment changes nothing until the owner turns it on.
