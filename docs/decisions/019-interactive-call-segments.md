# ADR 019: interactive call segments

Status: accepted 2026-11-01 (capabilities batch 1, agent T3; spec [tasks/capabilities-batch1.md](../tasks/capabilities-batch1.md) section T3, fixed interface 5). Extends ADR 009 (telephony service) and ADR 011 (atmosphere, TTS chain). The core side (the `play_clip` tool, `media` in the final answer, taste episodes) belongs to agent K (ADR 015); clips come from the media service (agent M, ADR 018).

## Context

Neith should be able to call, say something, play 30 s of a song, ask "Beğendin mi? Evet için 1, hayır için 2." and hear the answer as a key press. Until now an outbound call was one rendered file played after answer. The phone stays asynchronous and eerie: no live conversation, only a short question with a key answer, and the line atmosphere must cover the whole call.

## Decision

### Request and response (interface 5)

- The call request takes optional `"segments"` instead of `"text"` (when both are sent, `segments` win and `text` is ignored; the core sends both, ADR 015). Segments, 1 to 16, each an object with exactly one key:
  - `{"tts": "..."}`: spoken with the request's `preset`/`engine` through the usual TTS chain (all tts segments together ≤ 2000 characters, each cleaned to one line).
  - `{"audio": "clips/<file>.wav"}`: a file under the media root's `clips/` folder, name `[A-Za-z0-9][A-Za-z0-9._-]{0,127}.wav`, no sub-folders; the resolved real path must lie directly in `clips/` (symlinks out are refused).
  - `{"pause_ms": n}`: 100..10000 ms of line.
  - `{"collect": {"max_digits": 1..8 (1), "timeout_s": 1..30 (8), "valid": "<subset of 0-9*#>" (all)}}`: a key window of `timeout_s` seconds of line. At most 4 per call.
- The response is the usual call response plus `"collected"` (digits of the first collect window, `""` if none were pressed, the window never came or the call failed) and `"segments"`: per segment `{"kind": "tts"|"audio"|"pause"|"collect", "audio_ms", "start_ms", "end_ms"}` (+ `"digits"` for collect windows); times are milliseconds after answer, `null` for segments the call never reached. `audio_sha256`/`audio_ms` describe the whole call timeline, `engine` is the least preferred engine any tts segment needed. Both fields are present on every response to a validated segment request (also `invalid` for a missing clip, `unavailable`, `failed`); a request rejected at validation gets the plain error response.
- New errors: `clip_not_found`, `clip_too_large` (> 64 MB), `media_unavailable` (no media root mounted), `bad_segments`, `bad_segment`, `bad_segment_tts|audio|pause|collect`, `too_many_collects`, all `invalid` and pre-call (nothing rings). The whole timeline, collect windows included, must fit `max_call_s` (`audio_too_long`).
- **Plain `text` requests are unchanged**: same validation, render path, dialplan context (`neith-call`), Originate variables and response keys (unit test `PlainTextUnchangedTests`, existing tests unchanged).

### Rendering

- The call is laid out as **one timeline**: off-hook click, hiss bed, `pre_silence_ms` (+ the profile's extra pre-silence), the segments back to back, 350 ms tail, end click, all seeded by the request id like ADR 011. pause and collect segments are line bed only. The timeline is cut at the segment boundaries into `sounds/neith/<delivery_id>-<i>.wav` (the first file also holds the pre-silence, the last the tail) plus `<delivery_id>.wav` (the whole timeline, hashed for `audio_sha256`). The atmosphere therefore runs unbroken under voice, clip and silence, and the same request renders the same bytes. With `none` everything outside the voice and clip is digital silence.
- Clips are read from the media root mounted **read-only** (`var/media` → `/media`, `--media-dir`, `NEITH_MEDIA_DIR`; empty or missing disables audio segments). The media service already delivers 8 kHz mono 16-bit, loudness-normalized and band-limited audio; other formats are converted with sox (format only, no level change). Clips are copied into the timeline, never played from the mount, so Asterisk only sees the sounds folder.
- `render --segments JSON [--media-dir DIR] --out X.wav` renders the same files for ear tests (and the lab uses its segment lengths to time the key press).

### Dialplan and daemon

- `[neith-segs]` (Originate with `NEITH_FILE`, `NEITH_ID`, `NEITH_MAX_S`, `NEITH_SEGS`): `Answer`, then per segment `UserEvent(NeithSeg, Index)` → `Playback(${NEITH_FILE}-<i>)`; after the last one `NeithPlayed` with `SUCCESS` (a failed playback sends its status and hangs up, → `failed` `playback_failed` as before). A callee hang-up stops the dialplan inside `Playback`, so no `NeithPlayed` → `answered` + `hangup_during_message`, `collected` as far as pressed (`""` during a clip).
- DTMF is collected by the daemon from AMI `DTMFEnd` events (`Direction: Received`) on the call's own connection, the mechanism ADR 011 already uses for inbound: the key arrives out of band, the playback is never interrupted and the line keeps sounding. A window is armed from the start of the tts segment directly before it (the question, so an early press while Neith is still asking counts and the window is skipped) or from its own start, and disarmed when a later segment starts. Digits outside `valid` are ignored (logged as a count only). When `max_digits` valid digits are in, the daemon sends AMI `Redirect` to `neith-segs,r<next>,1`, which continues with the next segment; if no key comes, the window file simply ends after `timeout_s`.
- Chosen over Asterisk `Read()`: `Read` stops on any key (no `valid` filter without a fragile dialplan loop), plays silence while waiting (breaks the atmosphere) and would hide the timings from the daemon. Chosen over FastAGI: no extra server or protocol in the daemon. Known race: if the redirect arrives in the same instant the window ends by itself, the next segment starts twice; the effect is a repeated fraction of a second of speech.
- Timings come from the `NeithSeg` events (start of segment i; end = start of the next reached segment, `NeithPlayed` or hang-up).
- Logs: request id, segment count, character count, collected **count**, number of segments reached; never text, clip names or digits.

## Consequences

- The core (agent K) sends `segments` for `play_clip` replies and maps `collected` to the taste episode; it must treat `collected`/`segments` as optional fields and keep plain `text` for every other call.
- The media mount must exist before the telephony container starts (`var/media/`, set up with the media service, ADR 018); otherwise Docker creates it root-owned and empty, which only disables audio segments.
- Lab evidence: `deploy/telephony/lab/run-lab.sh` places a segmented call (greeting, 3 s clip, question, 8 s window, closing) to the softphone: a press of `1` after the question → `collected "1"` and the window cut short; no press → `""` after 8 s; hang-up during the clip → `answered` + `hangup_during_message`, `collected ""`.
