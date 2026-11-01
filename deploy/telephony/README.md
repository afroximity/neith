# Telephony service (M4+M5, ADR 009, ADR 011, ADR 019)

One container on the host network: Asterisk 20, a text-to-speech chain (Piper with the Turkish voice `tr_TR-fahrettin-medium`, pinned by SHA-256; espeak-ng; an optional cloud engine), sox, and the `neith-telephony` daemon.

- **Outbound:** the Neith core asks for a call over a Unix socket; the daemon renders the text to telephone audio with the requested line atmosphere, rings the endpoint through AMI, plays the message after answer, hangs up and reports the outcome.
- **Segmented calls (ADR 019):** instead of one text, a call can be a sequence of speech, a song clip from `var/media/clips` (mounted read-only), pauses and key windows ("Beğendin mi? Evet için 1, hayır için 2."); the response carries the digits pressed.
- **Inbound (extension 700):** the owner lifts the handset (the HT802 auto-dials 700), hears a click and the line, speaks, may press `9` or `0`, and hangs up (or presses `#`). Neith records and never answers on that call. The recording and its metadata land in `var/recordings/`; the core collects them through the inbox.

| Piece | Where |
| --- | --- |
| Image | `Dockerfile` (Piper + voice downloads verified by SHA-256 at build) |
| Asterisk config | `asterisk/` (static) + `entrypoint.sh` (generates `pjsip.conf`, `manager.conf`, `rtp.conf` from the environment) |
| Daemon | `neith-telephony.py` (Python 3 stdlib): socket server, TTS chain, atmosphere, render pipeline, AMI client, inbound monitor, recordings store, `render`/`render-inbound`/`call`/`health`/`inbox`/`ack` CLI |
| Tests | `tests/test_daemon.py` (fake AMI, fake engines), `tests/test_segments.py` (segments: validation, rendering, collect/redirect against the fake AMI, plain text unchanged), `tests/test_inbound.py` (inbound flow, store, inbox/ack), `tests/test_atmosphere.py` (profiles, cloud TTS against a fake HTTP server), `tests/test_audio.py` (real pipeline, in the image), `tests/audiocheck.py` |
| Fixtures | `tests/fixtures/merhaba-robot-1.wav` (atmosphere `none`), `merhaba-robot-1-{line,old-line,ominous}.wav` |
| Ear-test samples | `samples/` (`render-samples.sh` regenerates them) |
| Softphone lab | `lab/` (baresip as `lab-1`, `run-lab.sh`) |

## Socket protocol

NDJSON, one request per connection, `var/run/telephony.sock` (container: `/run/neith/telephony.sock`), mode 0600, owner `NEITH_UID`.

```json
{"id":"<uuid>","delivery_id":"<uuid>","endpoint":"lab-1","caller_id":"NEITH","text":"...","preset":"robot-1","pre_silence_ms":1200,"ring_timeout_s":30,"max_call_s":90,"atmosphere":"line","engine":null}
{"id":"<uuid>","outcome":"answered","ring_ms":2013,"talk_ms":5802,"audio_sha256":"...","audio_ms":5501,"engine":"piper","atmosphere":"line","error":null}
```

`atmosphere` (optional, default `line`) and `engine` (optional, default `NEITH_TTS_ENGINE`) are the batch-2 fields; `engine` in the response is the engine actually used after any fallback.

Outcomes: `answered` (message fully played, Neith hung up; with `error: "hangup_during_message"` if the callee hung up first, or `"max_call_exceeded"`), `no_answer`, `busy`, `rejected`, `failed`, `unavailable` (AMI down, endpoint not registered, line busy: nothing was heard), `invalid`. The reply arrives within `ring_timeout_s + max_call_s + 10` s. Health: `{"op":"health"}` → `{"ok":true,"registered":{"ht802-1":true,"lab-1":false},"engine":"piper","engines":{"elevenlabs":false,"piper":true,"espeak":true},"inbound":{"monitor":true,"active":0},"error":null}`. Full rules and error codes: ADR 009 and ADR 011.

### Segmented calls (ADR 019)

`segments` replaces `text` (never both). Kinds: `{"tts":"..."}`, `{"audio":"clips/<file>.wav"}` (from the media root, `var/media` → `/media:ro`), `{"pause_ms":800}` (100..10000), `{"collect":{"max_digits":1,"timeout_s":8,"valid":"12"}}` (1..8 digits, 1..30 s, keys from `0-9*#`; at most 4 windows). Up to 16 segments; tts text ≤ 2000 characters in total; the whole call ≤ `max_call_s`. The atmosphere runs under the whole call, the window is line hiss.

```json
{"id":"<uuid>","delivery_id":"<uuid>","endpoint":"lab-1","preset":"robot-1","atmosphere":"line","segments":[{"tts":"Sana bir şey çalacağım."},{"audio":"clips/3f2a.wav"},{"tts":"Beğendin mi? Evet için 1, hayır için 2."},{"collect":{"max_digits":1,"timeout_s":8,"valid":"12"}},{"tts":"Tamam."}]}
{"id":"<uuid>","outcome":"answered","ring_ms":2010,"talk_ms":47210,"audio_sha256":"...","audio_ms":52480,"engine":"espeak","atmosphere":"line","error":null,"collected":"1","segments":[{"kind":"tts","audio_ms":1840,"start_ms":0,"end_ms":3050},{"kind":"audio","audio_ms":30000,"start_ms":3050,"end_ms":33060},{"kind":"tts","audio_ms":3120,"start_ms":33060,"end_ms":36190},{"kind":"collect","audio_ms":8000,"start_ms":36190,"end_ms":38420,"digits":"1"},{"kind":"tts","audio_ms":610,"start_ms":38420,"end_ms":39400}]}
```

`collected` is the first window's digits (`""`: no key, timeout, hang-up before it). A press during the question already counts and skips the window; digits outside `valid` are ignored; with enough digits the window ends at once. Times are ms after answer, `null` where the call never got. Hang-up during the clip → `answered` + `hangup_during_message`, `collected ""`. Extra `invalid` errors: `clip_not_found`, `clip_too_large`, `media_unavailable`, `bad_segment*`, `too_many_collects`. When both `text` and `segments` are sent, segments win. Plain `text` requests and their responses are exactly as before. Ear test: `neith-telephony.py render --preset robot-1 --atmosphere line --segments '<json>' --media-dir var/media --out /tmp/x.wav` (writes `x.wav` and `x-<i>.wav`); smoke call: `call ... --segments '<json>'`.

### Inbox (owner recordings)

```json
{"op":"inbox"}
{"ok":true,"items":[{"id":"20261101T114618Z-36f6fda5","endpoint":"ht802-1","started_at":"2026-11-01T11:46:18.069Z","ended_at":"2026-11-01T11:46:24.071Z","duration_ms":5980,"keys":"9","hangup_by":"caller","audio_sha256":"...","empty":false}]}
{"op":"ack","id":"20261101T114618Z-36f6fda5"}
{"ok":true}
```

Items are recordings not yet acknowledged, oldest first, at most 20. Files: `var/recordings/<YYYY-MM>/<id>.wav` (8 kHz mono 16-bit, the owner's side only) and `<id>.json` (the item above); folders 0700, files 0600, owner `NEITH_UID`. `keys` are the digits pressed during the call (`#` ends it and is kept, e.g. `"0#"`); `hangup_by` is `caller`, `timeout` (`NEITH_INBOUND_MAX_S`) or `neith`; `empty` marks recordings with less than 0.5 s of speech energy. Ack state survives restarts (`var/recordings/.telephony-acked`).

## Atmosphere and voices

| Atmosphere | What the line sounds like |
| --- | --- |
| `none` | digital silence, no clicks (the ADR 009 audio) |
| `line` (default) | click at answer, soft hiss (−42 dBFS) before, under and after the voice, click before hang-up |
| `old-line` | louder hiss (−40 dBFS) with faint crackle |
| `ominous` | quieter hiss with a faint 50 Hz mains hum, 1.5 s longer silence before the voice |

The hiss is seeded with the request id: the same request always renders the same bytes. Inbound uses `NEITH_INBOUND_ATMOSPHERE` for its intro (click, hiss, faint tone), the bed under the owner's voice and the end click. Listen: `samples/atmosphere-<profile>.wav`, `samples/inbound-<profile>.wav`.

Text-to-speech chain: `elevenlabs` (cloud, optional) → `piper` (local, default) → `espeak` (local). `NEITH_TTS_ENGINE` picks the first engine; an engine that is not configured or fails hands over to the next one. The cloud engine needs `NEITH_ELEVENLABS_API_KEY` and `NEITH_ELEVENLABS_VOICE_ID` (optional `NEITH_ELEVENLABS_MODEL`, `NEITH_ELEVENLABS_LANGUAGE`); it is tested only against a fake server and costs money per character, so leave it unset unless wanted.

The daemon never logs the text and never sends it to Asterisk; logs are JSON lines in `docker logs`.

## Run (integration, owner present)

Needs in `.env`: `NEITH_SIP_PASSWORD` (exists), `NEITH_UID`, `NEITH_GID` (exist), and new **`NEITH_AMI_SECRET`** (`openssl rand -hex 24`). Optional: `NEITH_LAB_SIP_PASSWORD` (enables `lab-1` on loopback), `NEITH_SIP_LAN_BIND` (default `10.10.10.1:5060`), `NEITH_SIP_LO_BIND` (default `127.0.0.1:5060`), `NEITH_AMI_PORT` (5038), `NEITH_RTP_START`/`NEITH_RTP_END` (10000/10100). An empty bind disables that transport. Batch 2 (all optional): `NEITH_INBOUND_MAX_S` (180), `NEITH_INBOUND_ATMOSPHERE` (`line`), `NEITH_TTS_ENGINE` (`piper`), `NEITH_ELEVENLABS_*` (above). Segments: `var/media/` is mounted read-only at `/media` (`NEITH_MEDIA_DIR`, empty disables audio segments); create it (with the media service) before starting, or Docker creates it root-owned and empty. `var/recordings/` should exist with mode 0700 (`scripts/init.sh`); if Docker creates it, the daemon fixes mode and owner.

Inbound needs one HT802 setting (owner present; re-export the config first): FXS PORT 1 → Call Settings → Dial Setting → **Off-hook Auto Dial = `700`** (Offhook Auto-Dial Delay 0). DTMF stays RFC2833 (default). Then lift the handset, speak, hang up, and check `python3 deploy/telephony/neith-telephony.py inbox --socket var/run/telephony.sock`.

```sh
docker compose --env-file .env -f deploy/pbx-spike/compose.yaml down        # frees 10.10.10.1:5060 and 127.0.0.1:5038
docker compose --env-file .env -f deploy/telephony/compose.yaml up -d --build
python3 deploy/telephony/neith-telephony.py health --socket var/run/telephony.sock
# the HT802 re-registers within about a minute; then one owner-present test call:
python3 deploy/telephony/neith-telephony.py call --socket var/run/telephony.sock \
  --endpoint ht802-1 --preset robot-1 --text "Merhaba. Ben Neith."
```

Stop: `docker compose --env-file .env -f deploy/telephony/compose.yaml down` (keeps the `astdb` volume).

## Tests

```sh
python3 -m unittest discover -s deploy/telephony/tests -v      # host: fake AMI, no Docker needed
deploy/telephony/lab/run-lab.sh                                # end to end with Docker (about 2 min)
```

`run-lab.sh` uses a unique Compose project, loopback only (no device-LAN transport, no `ht802-1`, so it can never ring the Harel phone), random AMI/SIP secrets, and ports away from a running PBX (SIP 5160, AMI 5138, RTP 10200-10299, softphone 5170/5175/10400-10499; override with `LAB_*` variables). It runs the audio regression tests inside the image, then: `answer` with atmosphere `line` (recording: no speech before `pre_silence_ms`, speech envelope correlated with the rendered reference, call ended), `ignore` → `no_answer`, `busy` → `busy`, `hangup` → `answered` + `hangup_during_message`; inbound: `lab-1` dials 700, plays `tests/fixtures/merhaba-robot-1.wav` as its microphone, presses `9`, hangs up → one inbox item with `keys "9"` whose audio correlates with the fixture, ack, restart, still acknowledged; then `0#` → Neith ends the call, `keys "0#"`; segmented call (greeting, a generated 3 s clip from the read-only media mount, question, 8 s window, closing): `lab-1` presses `1` after the question → `collected "1"`, window cut short, audio hash equal to `render --segments`; no press → `collected ""` after 8 s; hang-up during the clip → `answered` + `hangup_during_message`, `collected ""`; softphone stopped → `unavailable`. The in-image step runs `test_audio.py`, `test_atmosphere.py` and `test_segments.py` with the real sox. `--keep` leaves the stack running. Recordings of passing runs are copied to `lab/recordings/` (untracked).

## Presets and samples

`plain`, `robot-1`, `robot-2`, `robot-3` (ADR 009 describes the chains). `samples/piper-<preset>.wav` and `samples/espeak-*.wav` are the same sentence through each chain; `samples/atmosphere-*.wav` and `samples/inbound-*.wav` are the line profiles. Pick by ear, then set the instrument's `preset` and `[telephony] atmosphere` in the Neith config. Regenerate (and the fixtures, only after a deliberate pipeline change):

```sh
docker build -t neith-telephony:lab deploy/telephony
docker run --rm --entrypoint /work/samples/render-samples.sh -u "$(id -u):$(id -g)" \
  -v "$PWD/deploy/telephony:/work" neith-telephony:lab [--fixture]
```

Same text + preset + image → byte-identical WAV (Piper noise 0, sox `-R -D`); `tests/test_audio.py` asserts it against the fixture.
