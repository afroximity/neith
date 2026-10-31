# Telephony service (M4+M5, ADR 009)

One container on the host network: Asterisk 20, Piper TTS (Turkish voice `tr_TR-fahrettin-medium`, pinned by SHA-256) with espeak-ng as fallback, sox, and the `neith-telephony` daemon. The Neith core asks for a call over a Unix socket; the daemon renders the text to telephone audio, rings the endpoint through AMI, plays the message after answer, hangs up and reports the outcome. Started from `deploy/pbx-spike/` (which stays as it is until integration retires it).

| Piece | Where |
| --- | --- |
| Image | `Dockerfile` (Piper + voice downloads verified by SHA-256 at build) |
| Asterisk config | `asterisk/` (static) + `entrypoint.sh` (generates `pjsip.conf`, `manager.conf`, `rtp.conf` from the environment) |
| Daemon | `neith-telephony.py` (Python 3 stdlib): socket server, render pipeline, AMI client, `render`/`call`/`health` CLI |
| Tests | `tests/test_daemon.py` (fake AMI, fake engines), `tests/test_audio.py` (real pipeline, in the image), `tests/audiocheck.py` |
| Fixture | `tests/fixtures/merhaba-robot-1.wav` |
| Ear-test samples | `samples/` (`render-samples.sh` regenerates them) |
| Softphone lab | `lab/` (baresip as `lab-1`, `run-lab.sh`) |

## Socket protocol

NDJSON, one request per connection, `var/run/telephony.sock` (container: `/run/neith/telephony.sock`), mode 0600, owner `NEITH_UID`.

```json
{"id":"<uuid>","delivery_id":"<uuid>","endpoint":"lab-1","caller_id":"NEITH","text":"...","preset":"robot-1","pre_silence_ms":1200,"ring_timeout_s":30,"max_call_s":90}
{"id":"<uuid>","outcome":"answered","ring_ms":2013,"talk_ms":5384,"audio_sha256":"...","audio_ms":5085,"error":null}
```

Outcomes: `answered` (message fully played, Neith hung up; with `error: "hangup_during_message"` if the callee hung up first, or `"max_call_exceeded"`), `no_answer`, `busy`, `rejected`, `failed`, `unavailable` (AMI down, endpoint not registered, line busy: nothing was heard), `invalid`. The reply arrives within `ring_timeout_s + max_call_s + 10` s. Health: `{"op":"health"}` → `{"ok":true,"registered":{"ht802-1":true,"lab-1":false},"engine":"piper","error":null}`. Full rules and error codes: ADR 009.

The daemon never logs the text and never sends it to Asterisk; logs are JSON lines in `docker logs`.

## Run (integration, owner present)

Needs in `.env`: `NEITH_SIP_PASSWORD` (exists), `NEITH_UID`, `NEITH_GID` (exist), and new **`NEITH_AMI_SECRET`** (`openssl rand -hex 24`). Optional: `NEITH_LAB_SIP_PASSWORD` (enables `lab-1` on loopback), `NEITH_SIP_LAN_BIND` (default `10.10.10.1:5060`), `NEITH_SIP_LO_BIND` (default `127.0.0.1:5060`), `NEITH_AMI_PORT` (5038), `NEITH_RTP_START`/`NEITH_RTP_END` (10000/10100). An empty bind disables that transport.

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

`run-lab.sh` uses a unique Compose project, loopback only (no device-LAN transport, no `ht802-1`, so it can never ring the Harel phone), random AMI/SIP secrets, and ports away from a running PBX (SIP 5160, AMI 5138, RTP 10200-10299, softphone 5170/5175/10400-10499; override with `LAB_*` variables). It runs the audio regression test inside the image, then: `answer` (recording: leading silence, speech envelope correlated with the rendered reference, call ended), `ignore` → `no_answer`, `busy` → `busy`, `hangup` → `answered` + `hangup_during_message`, softphone stopped → `unavailable`. `--keep` leaves the stack running. Recordings of passing runs are copied to `lab/recordings/` (untracked).

## Presets and samples

`plain`, `robot-1`, `robot-2`, `robot-3` (ADR 009 describes the chains). `samples/piper-<preset>.wav` and `samples/espeak-*.wav` are the same sentence through each chain; pick by ear, then set the instrument's `preset` in the Neith config. Regenerate (and the fixture, only after a deliberate pipeline change):

```sh
docker build -t neith-telephony:lab deploy/telephony
docker run --rm --entrypoint /work/samples/render-samples.sh -u "$(id -u):$(id -g)" \
  -v "$PWD/deploy/telephony:/work" neith-telephony:lab [--fixture]
```

Same text + preset + image → byte-identical WAV (Piper noise 0, sox `-R -D`); `tests/test_audio.py` asserts it against the fixture.
