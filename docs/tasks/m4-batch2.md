# Phone milestone batch 2 — async inbound voice, disposition with dice, immersion, pluggable speech and model connectors

Written 2026-11-01. Owner decisions in `docs/vision.md` section 4 (phone interaction, reply decision, recorded voice) and section 6. Batch 1 (outbound calls, `deploy/telephony/`, core call channel) is merged and live.

## Principles (owner, binding)

- **Vendor-neutral.** "The model" means whatever connector `config/neith.toml` selects. No component, prompt, doc or test may assume a particular vendor. Every AI function is a pluggable connector with a local option and a cloud option: language model (`providers/`), speech-to-text (new), text-to-speech (telephony engines). A host without a GPU must be able to run Neith with cloud STT/TTS connectors; a host without internet with local ones.
- **Async and eerie, not conversational.** The owner lifts the handset, speaks, hangs up. Neith never replies on that call. Later it decides channel, timing and tone within a deterministic envelope, with seeded randomness recorded in the audit log: unpredictable to the owner, explainable in `machinectl explain`.
- **Immersion is a feature.** Clicks, line hiss, silences, odd timestamps are first-class, configurable, and tested like any other output.
- **One instrument can serve everything.** With a single printer, all printed output goes to it; splitting into roles is a configuration choice. Each instrument carries a free-text `role` that the model reads.

## Fixed interfaces (all agents implement against these)

1. **Recordings store.** Host directory `var/recordings/` (mode 0700, owner UID). Telephony writes `var/recordings/<YYYY-MM>/<id>.wav` (8 kHz mono 16-bit) + `<id>.json` `{id, endpoint, started_at, ended_at, duration_ms, keys, hangup_by: "caller"|"timeout"|"neith", audio_sha256}`. `keys` = the DTMF digits pressed during the call in order (e.g. `"9"`, `"0#"`). Mounts: telephony rw, core rw (`/recordings`), STT ro (`/recordings`).
2. **Telephony inbox ops** on the existing socket `var/run/telephony.sock`: `{"op":"inbox"}` → `{"ok":true,"items":[<meta json>...]}` (completed recordings not yet acknowledged, oldest first, at most 20); `{"op":"ack","id":"<id>"}` → `{"ok":true}`. Ack state persists across restarts.
3. **STT socket** `var/run/stt.sock`, NDJSON, one request per connection. Request `{"id","path":"<relative to recordings root>","language":"tr","timeout_ms":60000}`; response `{"id","ok","text","language","audio_ms","duration_ms","engine","model","error":null|"<code>","usage":{"cost_usd":null|n}}`. Errors: `not_found`, `invalid`, `timeout`, `engine_unavailable`, `failed`. `{"op":"health"}` → `{"ok","engine","model","device"}`. The service never logs text.
4. **Structured model output** in `providers/`: `ComposeRequest` gains `output: Output` (`Output::Text` default, `Output::Json { schema: serde_json::Value }`); `Composed` gains `json: Option<serde_json::Value>` (validated against the schema's required keys and enums by the crate before returning; invalid → `ErrorKind::Protocol`). `Fake::with_json(value)` returns a canned value; plain `Fake` builds a deterministic value from the schema (first enum value, shortest strings). `with_fallback` keeps working for both.
5. **Disposition schema** (what the model returns for an owner phone message; C2 owns the prompt facts, P makes sure every connector can return it):
   ```json
   {"channel": "<instrument id from the offered list> | none",
    "delay": "soon | hours | tomorrow | when_relevant",
    "register": "plain | cryptic | single_line",
    "text": "<reply, ≤ max_chars>",
    "hook": null | {"kind": "mention_later"},
    "reason": "<one short line, stored privately in the audit>"}
   ```
6. **TTS engines** in the telephony daemon: `piper` (default), `espeak` (fallback), `elevenlabs` (cloud, `NEITH_ELEVENLABS_API_KEY`, voice id and model in env; output resampled through the same sox chain). Engine chosen per request (`"engine"` optional field) or by `NEITH_TTS_ENGINE`; failure falls back down the chain and the response reports the engine actually used.

## Agents and ownership (strict)

| Agent | Owns | Must not touch |
| --- | --- | --- |
| T2 telephony | `deploy/telephony/**`, ADR 011 | everything else |
| S speech-to-text | new `deploy/stt/**`, ADR 012 | everything else |
| P model connectors | `providers/**`, `deploy/provider-gateway/**`, `patterns/persona/**`, ADR 013 | everything else |
| C2 core | `contracts/`, `core/`, `drivers/`, `transports/`, new `transports/stt/` or `core/src/stt.rs`, `Cargo.*` (root), `Dockerfile`, `compose.yaml`, `scripts/`, `config/*.example.toml`, ADR 014, README, `docs/architecture.md`, `docs/event-contract.md` | `deploy/**`, `providers/**`, `patterns/**` |

All: no edits to `docs/progress.md`/`docs/task-log.md`; commit on your branch; do not push; do not stop or modify the live stack (Compose projects `neith`, `neith-telephony`), the user unit `neith-provider-gateway`, or the HT802; never ring `ht802-1`; never print secrets or message/recording text in logs. Vendor-neutral naming everywhere. C2 codes against interface 4 using a local shim if P's code is not yet merged; the integrator reconciles.

## T2 — telephony: inbound, keys, recordings, immersion, cloud TTS

1. Inbound dialplan for calls **from** `ht802-1` to extension `700` (the integrator will set the HT802's Offhook Auto-Dial to `700`): answer → immersion intro (off-hook click, then a low band-limited line hiss bed; profile-dependent faint tone) → record the caller until hang-up (`#` also ends; max length configurable, default 180 s) while collecting DTMF digits pressed at any time without interrupting the recording → write recording + meta (interface 1) → no spoken reply, ever. Silence-only recordings (< 0.5 s of speech energy) are still stored but flagged `"empty": true`.
2. Inbox ops (interface 2).
3. **Atmosphere profiles** for outbound and inbound, selectable per request (`"atmosphere": "none|line|old-line|ominous"`, default `line`): click at answer, hiss bed instead of digital silence during `pre_silence_ms` and under speech (−38…−45 dBFS), end click before hang-up; `old-line` adds subtle crackle; `ominous` adds a faint 50 Hz hum and a longer pre-silence. Deterministic given a seed (request `id`), so the audio fixtures stay byte-stable. Render a sample per profile to `samples/`.
4. TTS engines (interface 6) with an ElevenLabs connector behind a fake HTTP server in tests; no live cloud calls.
5. Tests: fake AMI unit tests for the inbound flow (digits, hang-up, `#`, timeout), recording meta, inbox/ack persistence; audio fixtures per atmosphere; lab (`lab/run-lab.sh`) extended: softphone `lab-1` calls extension `700`, plays a fixture WAV and sends DTMF `9`, hangs up → inbox has the recording with `keys = "9"` and audio correlating with the fixture.

## S — speech-to-text service

1. `deploy/stt/`: container (own Compose file, like `deploy/telephony/`) serving interface 3. Engines: `faster-whisper` (local; `device = auto|cuda|cpu`, compute type chosen per device — the host GPU is a GTX 1070 Ti (Pascal, 8 GB): verify which compute types work there, e.g. `int8`/`float32`; model configurable, default `large-v3-turbo` on GPU and `small` on CPU), and `openai-compatible` (cloud or self-hosted transcription endpoint: base URL, model, API key env; works with any provider that implements that API shape). Engine via `NEITH_STT_ENGINE`; fallback order configurable.
2. Pin the model download by revision/SHA; cache in a volume. Turkish (`tr`) default; language detection allowed.
3. Tests: protocol tests with a fake engine; one real local transcription of a committed Turkish fixture WAV (render it with the telephony Piper image or espeak) asserting key words; cloud engine against a fake HTTP server. Report GPU vs CPU latency for a 5 s and a 20 s clip.

## P — model connectors

1. Interface 4 across `Disabled`, `Fake`, `ClaudeCode` (gateway: pass the schema via the CLI's JSON-schema option if available, else instruct and validate).
2. New connector `openai-compatible` (HTTP, `base_url`, `model`, API key env name; JSON schema via `response_format` where supported, otherwise instruct-and-validate): covers OpenRouter, a local Ollama/llama.cpp/vLLM server (e.g. Qwen), and hosted APIs. Tests against a fake HTTP server only. Config shape documented for `config/neith.toml` (`[provider] connector = "openai-compatible"`, `base_url`, `model`, `api_key_env`).
3. Persona `patterns/persona/neith.md`: vendor-neutral; add the eerie register (restraint, obliqueness, never chatty, no greetings or sign-offs, may answer what was meant rather than what was said) and the disposition instructions (choose among offered instruments by their roles; silence is a valid answer).
4. Make every doc/comment in your paths vendor-neutral (the `claude-code` connector stays one connector among others).

## C2 — core: inbound pipeline, recordings, disposition and dice, roles

1. **Schema 6**: `recordings` (id, path, audio_sha256, duration_ms, keys, started_at, empty, transcript (private), stt_engine, stt_model, transcribed_at, event_id, deleted_at). Worker steps: poll telephony `inbox` → insert + `ack`; transcribe pending recordings through an STT connector (socket client for interface 3; `disabled` and `fake` connectors for tests; `[stt] connector`, `socket`, `timeout_s` in `neith.toml`) outside transactions; create an `owner.message` event with `source = "phone"`, `privacy = private`, payload = transcript, metadata keys/recording id. Never log transcripts.
2. **Recordings retention**: kept by default (owner decision); `[retention] recordings_days = 0` (0 = forever); `machinectl recordings [N]` (metadata only), `machinectl recordings delete <id> | --all` (deletes WAV + JSON, redacts transcript, audit row).
3. **Instrument roles and multi-class**: instrument config gains optional `role = "<free text>"` and `channel_classes = [..]` as an alternative to `channel_class`, so one printer can serve `print_public` and `print_private` when the owner configures it (explicit opt-in; without it the M3 no-leak rule stands). The policy's routing uses it; status/instruments show it.
4. **Disposition** for phone-originated owner messages: facts = transcript, keys, time/day, quiet-hours state, weather, recent episodes, the **offered instruments** (enabled, allowed by policy for this message: id, kind, role); request `Output::Json` with the disposition schema; validate `channel` ∈ offered ∪ {none}. Envelope: key `0` → no reply (memory only, no model call); key `9` → `none` not allowed (re-ask once, then fallback to the first offered print instrument), delay capped at the next allowed window; quiet hours → calls only if urgent; budgets/gate/pause as today. Model unavailable → deterministic fallback disposition (print, `hours`, plain fallback text).
5. **Dice**: per-event seed = HMAC(secret salt stored in `settings`, event id); delay ranges `soon` 2–20 min, `hours` 40 min–5 h, `tomorrow` next local day uniformly between `quiet_end + 30 min` and 21:00, `when_relevant` → attach to a later behaviour (next daily summary) or 1–4 days; silence probability `[disposition] silence_p = 0.1` (not for key `9`), "late echo" probability `echo_p = 0.05` (a later behaviour references the message days after). All values in config; seed, rolls and outcomes in the audit/explain chain. The reply is a normal deferred event (`next_attempt_at`), so crash-safety, budgets and explain work unchanged.
6. **Printed immersion**: phone-reply slips carry the time of the owner's message (`KAYIT 23:14`) and no greeting; call replies use the atmosphere profile from config (`[telephony] atmosphere = "line"`); pass `atmosphere` and optional `engine` through the speech driver payload (protocol fields from T2).
7. Compose: mount `./var/recordings:/recordings`; `scripts/init.sh` creates `var/recordings` (0700).
8. Tests (fake telephony socket with inbox, fake STT, `Fake::with_json`): inbound → transcript → event → disposition → deferred delivery at the rolled time on the chosen instrument; key 0 → nothing; key 9 with model saying none → reply anyway; quiet hours + call disposition → envelope blocks the call (falls to print or waits); dice deterministic per seed and visible in explain; transcript sentinel never in status/logs/audit/explain; recordings delete; single printer with `channel_classes` receives private phone replies; schema 5→6 migration. Acceptance block with fake telephony + fake STT sockets.
