# ADR 012: speech-to-text service

Status: accepted 2026-11-01 (M4 batch 2, agent S; spec [tasks/m4-batch2.md](../tasks/m4-batch2.md) section S and interface 3). The telephony side that writes recordings is ADR 011; the core client is ADR 014.

## Context

- The owner speaks to Neith by lifting the handset; telephony stores the recording (8 kHz mono 16-bit WAV under `var/recordings/`). The core needs the words as text, in Turkish by default, without handling audio or models itself.
- Every AI function must be a pluggable connector with a local option and a cloud option (owner principle, vendor neutrality): a host without a GPU must be able to use a remote endpoint, a host without internet a local model.
- The host has an NVIDIA GTX 1070 Ti (Pascal, compute capability 6.1, 8 GB) with driver 580, but Docker has no NVIDIA runtime (no container toolkit installed). Installing system packages is the owner's decision.

## Decision

- **Separate container `deploy/stt/`**, Compose project `neith-stt`, serving interface 3 on `var/run/stt.sock` (`/run/neith/stt.sock`), NDJSON, one request per connection, mode 0600, owned by `NEITH_UID:NEITH_GID`. The daemon itself runs as that UID/GID (the entrypoint drops root with `setpriv` after preparing the model cache), so it can read the 0700 recordings directory, which is mounted read-only at `/recordings`. No ports are published; the default bridge network is used only for the first model download and the remote engine.
- **Protocol choices inside interface 3:** request keys `id` (`[A-Za-z0-9._:-]{1,128}`), `path`, `language`, `timeout_ms` (1000..600000, default 60000), unknown keys rejected. `path` must be relative, end in `.wav`, contain no empty, `.` or `..` segment, resolve (after symlinks) strictly inside the recordings root, be a regular file ≤ 64 MB and a readable PCM WAV; otherwise `invalid`; missing → `not_found`. `language` absent → `NEITH_STT_LANGUAGE` (`tr`); `null`/`"auto"` → detection, the response reports the detected code. Every response has all interface keys; `health` adds an `error` field (`loading`, `model_unavailable`, `not_configured`, or `primary_<reason>` when only a fallback can serve). A zero-frame WAV returns `ok` with empty text without an engine call.
- **Engines.** `NEITH_STT_ENGINE` picks the primary, `NEITH_STT_FALLBACK` the ordered fallbacks. A fallback is tried after `engine_unavailable` or `failed`, never after `timeout` (the deadline is spent). The response's `engine`/`model` name the engine that answered (or the last one tried).
  - **`faster-whisper`** (local; faster-whisper 1.2.1 on CTranslate2 4.8.4). `device = auto|cuda|cpu`; `auto` uses CUDA when CTranslate2 sees a device and loading succeeds, else the CPU (a CUDA load failure falls back to the CPU with the CPU default model). Model `auto` = `large-v3-turbo` on GPU, `small` on CPU. Compute type `auto` = the first type CTranslate2 reports as supported from `int8_float16, int8, float32` (GPU) or `int8, float32` (CPU). On this Pascal card CTranslate2 reports `float32, int8, int8_float32` and refuses `float16`; `int8` was measured fastest (table below), so `auto` lands on `int8`. Decoding: beam 5, `condition_on_previous_text=false`, Silero voice-activity filter on (without it Whisper invents text on an open line; the real test asserts four seconds of hiss give an empty transcript). One transcription at a time (lock); the model loads in the background at start, a request waits up to 20 s for it, then gets `engine_unavailable`. A timed-out transcription cannot be interrupted: it keeps the lock until it finishes and later requests wait within their own deadline.
  - **`openai-compatible`** (remote): `POST <NEITH_STT_BASE_URL>/audio/transcriptions`, multipart `file`, `model` (`NEITH_STT_HTTP_MODEL`), `language` (omitted for detection), `response_format=json`; `Authorization: Bearer` from the variable named by `NEITH_STT_API_KEY_ENV` (default `NEITH_STT_API_KEY`), omitted when empty for self-hosted servers. This is the de-facto transcription API shape implemented by hosted providers and self-hosted servers; nothing else is assumed. Status 401/403/404/408/429/5xx and connection errors → `engine_unavailable`; other 4xx and unparsable bodies → `failed`; socket timeout → `timeout`. `usage.cost_usd` = audio minutes × `NEITH_STT_USD_PER_MIN` when configured, else `null` (also `null` for the local engine). Tested only against a fake HTTP server; no live call was made.
- **Pinning.** Python dependencies: the full closure pinned by version and SHA-256 (`requirements.txt`, installed with `--require-hashes --only-binary=:all:`), base image `python:3.12-slim-bookworm` pinned by digest. `av` is held at 16.0.1 because faster-whisper 1.2.1 calls `av.open(..., metadata_errors=...)`, which av 19 removed. Models: `models.json` lists Hub repo, commit revision and size + SHA-256 of every file — `small` = `Systran/faster-whisper-small@536b0662742c02347bc0e980a01041f333bce120`, `large-v3-turbo` = `mobiuslabsgmbh/faster-whisper-large-v3-turbo@0a363e9161cbc7ed1431c9597a8ceaf0c4f78fcf` (both MIT, the repos faster-whisper itself resolves these names to). The daemon downloads `<hub>/<repo>/resolve/<revision>/<file>` with the standard library, verifies size and SHA-256 before an atomic rename, writes a `.verified` marker bound to the manifest entry, and refuses unpinned names (a custom model is possible only via `NEITH_STT_MODEL_PATH`). The cache is the Compose volume `models`; later starts need no network. `NEITH_STT_DOWNLOAD=0` forbids downloads. `HF_HUB_OFFLINE=1` keeps the library from fetching anything by itself.
- **GPU build.** `STT_CUDA=1` (`compose.gpu.yaml`, image `neith-stt:cuda`, 2.3 GB vs 0.8 GB) adds `nvidia-cublas-cu12==12.9.3.13` (hash-pinned) and reserves all NVIDIA GPUs. CTranslate2 4.8 needs only cuBLAS for Whisper (cuDNN not required, verified). The driver comes from the host through the NVIDIA container toolkit, which is not installed; the README lists the owner's install steps. Until then the default CPU stack is complete and fast enough (below).
- **Logs** are JSON lines: ids, path length, audio and processing durations, character count, engine, model, device, detected language, error codes, HTTP status. Never the transcript, the recording path's content or the API key.

## Measurements (2026-11-01, this host)

Warm latency for the Turkish fixtures (Piper voice through the telephone chain), beam 5, VAD on:

| Model | Device / compute | 5 s clip | 20 s clip |
| --- | --- | --- | --- |
| `small` | CPU int8 (image) | 0.77 s | 1.8 s |
| `large-v3-turbo` | CPU int8 (image) | 2.6 s | 3.3–4.3 s |
| `small` | GPU int8 | 0.23 s | 0.70 s |
| `large-v3-turbo` | GPU int8 (cuda image) | 0.56–0.66 s | 0.87 s |
| `large-v3-turbo` | GPU float32 | 0.77 s | 1.30 s |

Both models produce the fixture sentences word for word apart from the name "Neith". The CPU default (`small`) is well inside the 60 s default timeout; the GPU mainly buys the larger model for real, noisier phone speech.

## Consequences

- The core gets a small, engine-agnostic contract; STT can be down or swapped without touching telephony or the core (`engine_unavailable` is retryable).
- New optional `.env` variables (`NEITH_STT_*`, README table). `NEITH_UID`/`NEITH_GID` already exist. The core (C2) mounts nothing new for STT; it only connects to `var/run/stt.sock`.
- First start needs internet once per model (484 MB / 1.6 GB). The `models` volume should be kept across rebuilds.
- GPU use needs the owner to install the NVIDIA container toolkit and restart Docker; Neith works without it.
- Recordings are transcribed only on request; the service keeps no copy of audio or text.

## Evidence

- `python3 -m unittest discover -s deploy/stt/tests -v` on the host: 43 tests, 38 pass, 5 real-transcription tests skipped (no faster-whisper on the host Python).
- In `neith-stt:latest` (CPU) with the pinned `small` model fetched through `neith-stt.py fetch` (SHA-256 verified): 43/43 pass, including the real transcription of both fixtures through the socket (`small`, `cpu`, `int8`: 0.73 s for 4.9 s of audio, 1.41 s for 19.3 s). Same with `NEITH_STT_MODEL=large-v3-turbo` on CPU, and in `neith-stt:cuda` without a GPU (falls back to CPU) and with the GPU devices passed by hand (`large-v3-turbo`, `cuda`, `int8`).
- `docker compose -p neith-stt-test -f deploy/stt/compose.yaml up -d` (own project, worktree `var/`): health `{"ok":true,"engine":"faster-whisper","model":"small","device":"cpu"}`, socket `srw-------` owned by the owner UID, a transcription of a fixture copied into `var/recordings/2026-11/` succeeded, a `..` path was `invalid`, and the container log contained no transcript text. The production projects `neith` and `neith-telephony` were not touched.
