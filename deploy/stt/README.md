# Speech-to-text service (M4 batch 2, ADR 012)

One container that turns the owner's phone recordings into text for the core. The core sends a recording path over a Unix socket; the service answers with the transcript. Engines are pluggable: a local one (`faster-whisper`, GPU or CPU, no network after the first model download) and a cloud or self-hosted one (`openai-compatible`, any endpoint implementing the common `audio/transcriptions` API shape). A host without a GPU runs the local engine on the CPU or uses a remote endpoint; a host without internet uses the local engine with a cached model.

| Piece | Where |
| --- | --- |
| Image | `Dockerfile` (Python deps pinned by SHA-256 in `requirements.txt`; `requirements-cuda.txt` for the GPU build) |
| Compose | `compose.yaml` (project `neith-stt`, CPU), `compose.gpu.yaml` (GPU overlay) |
| Daemon | `neith-stt.py`: socket server, engines, pinned model fetch, `health`/`transcribe`/`fetch`/`bench` CLI |
| Models | `models.json`: Hub repo, commit revision, size and SHA-256 of every file |
| Tests | `tests/test_daemon.py` (fake engines, fake HTTP endpoint, fake model hub; host, stdlib only), `tests/test_transcribe.py` (real local transcription, in the image) |
| Fixtures | `tests/fixtures/tr-5s.wav`, `tr-20s.wav`: Turkish sentences rendered by the telephony Piper voice through the telephone chain (8 kHz mono 16-bit, `plain` preset) |

## Socket protocol (interface 3)

NDJSON, one request per connection, `var/run/stt.sock` (container `/run/neith/stt.sock`), mode 0600, owned by `NEITH_UID`.

```json
{"id":"<recording id>","path":"2026-11/<id>.wav","language":"tr","timeout_ms":60000}
{"id":"<recording id>","ok":true,"text":"...","language":"tr","audio_ms":4940,"duration_ms":780,"engine":"faster-whisper","model":"small","error":null,"usage":{"cost_usd":null}}
```

- `path` is relative to the recordings root (`var/recordings`, mounted read-only); absolute paths, `..`, empty segments, non-`.wav` names, symlinks leaving the root and non-WAV content are `invalid`; a missing file is `not_found`.
- `language`: ISO code (default `NEITH_STT_LANGUAGE`, `tr`); `null` or `"auto"` lets the engine detect it, and the response carries the detected code.
- `timeout_ms`: 1000..600000, default 60000. Errors: `not_found`, `invalid`, `timeout`, `engine_unavailable` (model still loading or missing, endpoint unreachable or refusing; retry later), `failed`.
- A WAV with no frames answers `ok` with empty text without calling an engine. Line hiss without speech comes back empty too (voice-activity filter).
- `{"op":"health"}` → `{"ok":true,"engine":"faster-whisper","model":"small","device":"cpu","error":null}`; `ok` is false while the model loads or when no engine can serve.
- `usage.cost_usd` is `null` for the local engine; for `openai-compatible` it is `audio minutes × NEITH_STT_USD_PER_MIN` when that is set, else `null`.
- Logs (`docker logs`) are JSON lines with ids, sizes, durations, engine, model and error codes. Never the transcript, never the API key.

## Configuration (`.env`, all optional except the UID/GID)

| Variable | Default | Meaning |
| --- | --- | --- |
| `NEITH_UID`, `NEITH_GID` | required | owner of the socket and the user the daemon runs as (reads the 0700 recordings) |
| `NEITH_STT_ENGINE` | `faster-whisper` | primary engine: `faster-whisper` or `openai-compatible` |
| `NEITH_STT_FALLBACK` | empty | comma-separated engines tried after the primary on `engine_unavailable`/`failed` (not after `timeout`) |
| `NEITH_STT_LANGUAGE` | `tr` | default language |
| `NEITH_STT_DEVICE` | `auto` | `auto` (GPU if CUDA works, else CPU), `cuda`, `cpu` |
| `NEITH_STT_MODEL` | `auto` | a key of `models.json`; `auto` = `large-v3-turbo` on GPU, `small` on CPU |
| `NEITH_STT_COMPUTE_TYPE` | `auto` | `auto` = first supported of `int8_float16, int8, float32` (GPU) / `int8, float32` (CPU) |
| `NEITH_STT_CPU_THREADS`, `NEITH_STT_BEAM_SIZE`, `NEITH_STT_VAD` | `0` (library default), `5`, `1` | decoding knobs |
| `NEITH_STT_DOWNLOAD` | `1` | `0` = never download; a missing model is then `engine_unavailable` |
| `NEITH_STT_BASE_URL` | empty | `openai-compatible`: base URL including the API version path, e.g. `https://<host>/v1` or a local server `http://<host>:<port>/v1` |
| `NEITH_STT_HTTP_MODEL` | empty | `openai-compatible`: model name the endpoint expects |
| `NEITH_STT_API_KEY` | empty | `openai-compatible`: bearer token (omitted from the request when empty, for self-hosted servers) |
| `NEITH_STT_USD_PER_MIN` | empty | `openai-compatible`: price per audio minute for `usage.cost_usd` |

## Run

```sh
docker compose --env-file .env -f deploy/stt/compose.yaml up -d --build          # CPU
python3 deploy/stt/neith-stt.py health --socket var/run/stt.sock
python3 deploy/stt/neith-stt.py transcribe --socket var/run/stt.sock --path 2026-11/<id>.wav   # text hidden unless --show-text
```

The first start downloads the selected model (`small` 484 MB, `large-v3-turbo` 1.6 GB) into the `models` volume and verifies every file's SHA-256; later starts load from the volume without network. `docker compose ... down` keeps the volume. Pre-fetch explicitly: `docker compose ... run --rm stt python3 /opt/neith-stt/neith-stt.py fetch --model large-v3-turbo`.

### GPU (GTX 1070 Ti on this host)

The driver (580, CUDA 13) is installed and works, but Docker has no NVIDIA runtime yet (`docker info` lists only `runc`, `nvidia-ctk` is missing). Owner steps, once:

```sh
# NVIDIA container toolkit apt repository (see NVIDIA's install guide for the current key/URL)
curl -fsSL https://nvidia.github.io/libnvidia-container/gpgkey | sudo gpg --dearmor -o /usr/share/keyrings/nvidia-container-toolkit-keyring.gpg
curl -fsSL https://nvidia.github.io/libnvidia-container/stable/deb/nvidia-container-toolkit.list \
  | sed 's#deb https://#deb [signed-by=/usr/share/keyrings/nvidia-container-toolkit-keyring.gpg] https://#g' \
  | sudo tee /etc/apt/sources.list.d/nvidia-container-toolkit.list
sudo apt-get update && sudo apt-get install -y nvidia-container-toolkit
sudo nvidia-ctk runtime configure --runtime=docker
sudo systemctl restart docker          # restarts all containers with restart policies
docker info | grep -i runtime          # must now list nvidia
docker compose --env-file .env -f deploy/stt/compose.yaml -f deploy/stt/compose.gpu.yaml up -d --build
```

The GPU image (`neith-stt:cuda`, 2.3 GB) adds the CUDA 12 cuBLAS libraries; it still runs on the CPU when no GPU is passed through. Pascal has no efficient float16, so `auto` picks `int8` (measured fastest there; `float16` is refused by CTranslate2 on this card).

### Remote endpoint instead of (or behind) the local model

```sh
NEITH_STT_ENGINE=openai-compatible
NEITH_STT_BASE_URL=https://<provider>/v1
NEITH_STT_HTTP_MODEL=<model name>
NEITH_STT_API_KEY=<key>
NEITH_STT_FALLBACK=faster-whisper        # or the other way round: local first, remote as fallback
```

## Tests

```sh
python3 -m unittest discover -s deploy/stt/tests -v        # host: 38 protocol/engine tests, 5 real ones skipped
docker build -t neith-stt:latest deploy/stt
docker volume create neith-stt-test_models
docker run --rm -e NEITH_UID=$(id -u) -e NEITH_GID=$(id -g) -v neith-stt-test_models:/models \
  neith-stt:latest python3 /opt/neith-stt/neith-stt.py fetch --model small
docker run --rm -e NEITH_UID=$(id -u) -e NEITH_GID=$(id -g) -v neith-stt-test_models:/models \
  neith-stt:latest python3 -m unittest discover -s /opt/neith-stt/tests -v   # all 43, incl. real
```

The real test transcribes both fixtures through the socket and asserts the Turkish key words, checks detection (`language: null` → `tr`), that four seconds of line hiss give an empty transcript, and that no transcript word reaches the logs. `NEITH_STT_MODEL=large-v3-turbo` runs it on the larger model.

Latency (`neith-stt.py bench`, warm, beam 5, VAD on, 2026-11-01, this host: 20 CPU threads, GTX 1070 Ti):

| Model | Device / compute | 5 s clip | 20 s clip | Load |
| --- | --- | --- | --- | --- |
| `small` | CPU int8 | 0.77 s | 1.8 s | 0.5 s |
| `large-v3-turbo` | CPU int8 | 2.6 s | 3.3–4.3 s | 1.4 s |
| `small` | GPU int8 | 0.23 s | 0.70 s | 0.6 s |
| `small` | GPU float32 | 0.30 s | 0.90 s | 0.7 s |
| `large-v3-turbo` | GPU int8 | 0.56–0.61 s | 0.87 s | 1.5 s |
| `large-v3-turbo` | GPU float32 | 0.77 s | 1.30 s | 2.1 s |

Both models transcribe the fixtures correctly (only the name "Neith" comes out as "Neyt"/"Nate"). GPU rows come from a host virtualenv with the same pinned versions; `large-v3-turbo` GPU int8 was repeated in the `neith-stt:cuda` image with the GPU devices and driver library passed by hand (what the container toolkit automates): 0.56–0.66 s / 0.87 s, and the real test passed there on `cuda`.
