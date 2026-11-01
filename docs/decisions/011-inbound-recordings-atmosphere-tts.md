# ADR 011: telephony inbound recordings, atmosphere profiles, TTS engine chain

Status: accepted 2026-11-01 (phone batch 2, agent T2; spec [tasks/m4-batch2.md](../tasks/m4-batch2.md) section T2, fixed interfaces 1, 2 and 6). Extends ADR 009 (telephony service); the core side (recordings table, STT, disposition) is ADR 014.

## Context

- Owner decision (vision §4, 2026-10-31): the phone is **asynchronous**. The owner lifts the handset, hears the line, speaks, optionally presses `9` ("I need an answer") or `0` ("just remember"), and hangs up. Neith never answers on that call; it decides later. The raw audio is kept (private, local only).
- Immersion is a feature (2026-11-01): clicks, line hiss and silences are configurable and tested like any other output.
- Vendor neutrality (2026-11-01): text-to-speech is a pluggable connector with local (Piper, espeak-ng) and cloud options; a host without a GPU must be able to use a cloud engine.

## Decision

### Inbound (extension 700)

- **Trigger.** The HT802's FXS1 "Off-hook Auto Dial" is set to `700` by the integrator; lifting the handset calls `700` from `ht802-1`. `lab-1` can dial it the same way. Other numbers keep the old behaviour (answer, 1 s, hang up, nothing recorded).
- **Dialplan** (`[neith-in]`): `Answer` → `TIMEOUT(absolute)` backstop (`NEITH_INBOUND_MAX_S + 15`) → `MixMonitor(<spool>/<Uniqueid>-mix.wav, r(<spool>/<Uniqueid>.wav), touch <Uniqueid>.done)` → `UserEvent(NeithInbound, Endpoint)` → `Playback(in-intro)` → loop `Playback(in-bed)` until the call ends. Recording starts at answer, before the intro, so nothing the owner says early is lost. Only the **receive direction** is kept (`r()`): the stored file is the owner's voice and the line, not Neith's hiss; the mixed file is discarded. The `.done` marker is touched by MixMonitor after it closed the file, so the daemon never imports a half-written file.
- **Daemon side.** A persistent AMI connection (reconnects with backoff; `read` now includes `dtmf`) follows each call announced by `NeithInbound`:
  - `DTMFEnd` events with `Direction: Received` append the digit to `keys` (`0-9*#A-D`; anything else is ignored). DTMF arrives out of band (RFC 4733), so the recording and the hiss bed continue untouched.
  - `#` ends the call: the digit is kept (`"0#"`), the channel is redirected to `[neith-in-end]` (end click, `Hangup`), `hangup_by = "caller"`.
  - The length limit (`NEITH_INBOUND_MAX_S`, default 180 s) is enforced by the daemon the same way, `hangup_by = "timeout"`; the dialplan backstop also counts as `timeout`. If the redirect has not ended the call within 5 s, the daemon sends a plain `Hangup`.
  - Caller hang-up → `hangup_by = "caller"`. `"neith"` is used when the daemon itself stops during a call.
  - Import on `.done` (or 10 s after `Hangup` without it): the WAV is checked to be 8 kHz mono 16-bit (converted with sox otherwise), its speech energy measured (20 ms frames ≥ −36 dBFS RMS; less than 0.5 s → `"empty": true`, still stored), written to the store, and the spool files are deleted.
  - Recordings made while the daemon was down (`.done` present, call unknown) are imported at the next sweep with `keys = ""`, `endpoint = "unknown"`, `"recovered": true`; untracked files without `.done` after one hour likewise.
- **Spool** `/var/spool/neith-in` is a named volume (`incoming`), root-owned inside the container; the host store only ever sees complete recordings.
- **No spoken reply, ever.** The inbound flow never plays speech and never originates a call; an outbound request for an endpoint with an inbound call in progress returns `unavailable` + `line_busy` (pre-message, retried by the core) instead of ringing a busy line.

### Recordings store (interface 1) and inbox (interface 2)

- Host `var/recordings/` = container `/recordings` (`NEITH_RECORDINGS_DIR`; empty disables inbound import). The daemon sets the root to 0700 and owner `NEITH_UID:NEITH_GID`, creates `<YYYY-MM>/` folders 0700, files 0600.
- `<id>.wav` is written first, `<id>.json` last (atomic rename, fsync), so a listed JSON always has its audio. ID: `<YYYYMMDDTHHMMSSZ>-<8 hex>` (UTC start, matches `[A-Za-z0-9-]{1,64}`). Meta: `{id, endpoint, started_at, ended_at, duration_ms, keys, hangup_by, audio_sha256, empty}` (+ `recovered: true` only for recovered files); times are UTC ISO 8601 with milliseconds; `duration_ms` comes from the WAV.
- `{"op":"inbox"}` → `{"ok":true,"items":[...]}`: unacknowledged recordings, oldest `started_at` first, at most 20. `{"op":"ack","id"}` → `{"ok":true}` (idempotent), `{"ok":false,"error":"not_found"|"invalid"}` otherwise. Unknown ops → `unknown_op`.
- Ack state is the append-only file `var/recordings/.telephony-acked` (fsynced per ack), compacted at start to IDs whose JSON still exists, so recordings deleted by the core (`machinectl recordings delete`) leave nothing behind. Inbox is a directory scan; at the expected volume (a few messages a day) that is cheap.
- Logs carry recording IDs, durations, key **counts**, `hangup_by`, `empty`; never the digits, never audio content.

### Atmosphere profiles

- Request field `"atmosphere": "none" | "line" | "old-line" | "ominous"` (default `line`) for outbound calls; `NEITH_INBOUND_ATMOSPHERE` (default `line`) for the inbound intro/bed/end sounds, rendered by the daemon at start into `sounds/neith/atmo/`.
- Outbound layout: off-hook click at answer, hiss bed during `pre_silence_ms` and under the speech, 350 ms of hiss after the last word, on-hook click, 60 ms, then the dialplan hangs up.

  | Profile | Hiss (RMS) | Extra | Pre-silence |
  | --- | --- | --- | --- |
  | `none` | digital silence, no clicks (byte-identical to ADR 009 audio) | — | as requested |
  | `line` | −42 dBFS | faint 450 Hz tone in the inbound intro | as requested |
  | `old-line` | −40 dBFS | crackle (3 small pops per second), 425 Hz intro tone, louder click | as requested |
  | `ominous` | −44 dBFS | 50 Hz mains hum (−47 dBFS, odd harmonics to 450 Hz so it survives the line band), low 330 Hz intro tone | +1.5 s |

- Generated in pure Python (stdlib) after the sox chain: hiss = white noise through a one-pole high-pass (300 Hz) and two one-pole low-passes (3 kHz), scaled to the exact RMS target; the noise source is xorshift64* seeded from SHA-256(seed, stream), stable across Python versions. The seed is the request `id`, so a request renders the same bytes every time and the daemon's `audio_sha256` still matches a reference rendered with `render --atmosphere X --seed <id>`.
- Fixtures: `tests/fixtures/merhaba-robot-1-{line,old-line,ominous}.wav` (seed `fixture`), asserted byte-identical in the image; the `none` fixture is unchanged. Ear-test samples: `samples/atmosphere-<profile>.wav` (outbound) and `samples/inbound-<profile>.wav` (what the owner hears after lifting the handset).
- The core passes `atmosphere` from `[telephony] atmosphere` (ADR 014); an unknown value is `invalid` + `unknown_atmosphere`.

### TTS engine chain (interface 6)

- Chain `elevenlabs` → `piper` → `espeak`. The start is the request's optional `"engine"` or `NEITH_TTS_ENGINE` (default `piper`); engines that are not configured are skipped, a failing engine falls back down the chain (`engine_failed` log line with a short reason), and the response reports the engine actually used (`"engine"`). Unknown engine → `invalid` + `unknown_engine`. Health reports `engine` (first usable) and `engines` (availability map).
- **Cloud connector `elevenlabs`:** `POST {base}/v1/text-to-speech/{voice_id}?output_format=pcm_16000` with `xi-api-key`, JSON `{text, model_id[, language_code]}`; the raw 16 kHz PCM is wrapped as WAV and goes through the same preset/sox/atmosphere chain, so a cloud voice sounds like the same line. Configuration: `NEITH_ELEVENLABS_API_KEY`, `NEITH_ELEVENLABS_VOICE_ID` (both required to enable it), `NEITH_ELEVENLABS_MODEL` (default `eleven_multilingual_v2`), optional `NEITH_ELEVENLABS_LANGUAGE`, `NEITH_ELEVENLABS_BASE_URL` (tests, proxies), `NEITH_ELEVENLABS_TIMEOUT_S` (30). Errors are reduced to `http <status>` or the exception type; the key and the text never reach a log. Cloud output is not deterministic; only the local chain has byte fixtures.
- Tested only against a fake HTTP server (request shape, PCM handling, 401/500/unreachable fallbacks, per-request and default engine). No live cloud call was made.

## Consequences

- New `.env` variables (all optional): `NEITH_INBOUND_MAX_S`, `NEITH_INBOUND_ATMOSPHERE`, `NEITH_TTS_ENGINE`, `NEITH_ELEVENLABS_API_KEY`, `NEITH_ELEVENLABS_VOICE_ID`, `NEITH_ELEVENLABS_MODEL`, `NEITH_ELEVENLABS_LANGUAGE`. Compose mounts `../../var/recordings:/recordings` and adds the `incoming` volume; `scripts/init.sh` (core) should create `var/recordings` 0700.
- Default outbound audio changes from digital silence to the `line` profile; `atmosphere: "none"` restores ADR 009 audio exactly.
- HT802 (integrator, owner present): FXS PORT 1 → Call Settings → Dial Setting → **Off-hook Auto Dial = `700`**, Offhook Auto-Dial Delay 0; DTMF via RFC2833 (device default). Re-export the config first (§9 of `neith-device-network.md`).
- Recordings are private owner data: never in logs, never tracked in Git; deletion and retention are the core's (`machinectl recordings delete`, ADR 014).

## Evidence (2026-11-01, this host)

- `python3 -m unittest discover -s deploy/telephony/tests`: 62 tests on the host (5 image-only audio tests skipped): fake-AMI inbound flow (digits, ignored sent/garbage digits, caller hang-up, `#` with redirect, length limit, dialplan backstop, missing `.done`, recovery, AMI reconnect, outbound `line_busy` during inbound, no keys in logs), store/inbox/ack (order, limit 20, idempotence, persistence across restart, compaction, unreadable meta), atmosphere (determinism, layout, levels −45…−38 dBFS, crackle, hum, inbound sounds, pinned RNG), cloud TTS against a fake HTTP server.
- `deploy/telephony/lab/run-lab.sh` PASS: audio regression 5/5 in the image (incl. the three atmosphere fixtures); answer with `line` (correlation 1.0, leading quiet 1240 ms for 1200 ms); `no_answer`, `busy`, `hangup_during_message`; inbound: `lab-1` dials 700, plays the fixture, presses `9`, hangs up → inbox item `keys "9"`, `hangup_by caller`, `empty false`, envelope correlation with the fixture 1.0, `audio_sha256` matches the file, month folder 0700; ack empties the inbox and stays acknowledged after a service restart; `0#` → call ended by Neith after 1.6 s, `keys "0#"`; unregistered → `unavailable`.
