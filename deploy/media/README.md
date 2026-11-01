# Media clip service (capabilities batch 1, ADR 018)

One container that turns "play 30 seconds of <song>" into a short WAV clip the telephony service can play down the line. The core asks over a Unix socket; the service finds the track, picks a recognisable section, makes it sound like it belongs on the same telephone line as Neith's voice and caches the result. Sources are pluggable: `local` (the owner's own files, default) and `yt-dlp` (opt-in, owner's explicit choice).

| Piece | Where |
| --- | --- |
| Image | `Dockerfile` (ffmpeg, sox, Python 3.12; yt-dlp pinned by SHA-256 in `requirements.txt`) |
| Compose | `compose.yaml` (project `neith-media`) |
| Daemon | `neith-media.py`: socket server, sources, clip chain, cache; `health`/`search`/`clip`/`render` CLI |
| Tests | `tests/test_media.py` (protocol, selection, limiter, cache, and the full chain on a fixture generated at test time; yt-dlp via a fake program; no network) |

## Layout (`var/media`, container `/media`)

| Path | Owner | Notes |
| --- | --- | --- |
| `music/` | the owner | your library, any depth; `.mp3 .flac .ogg .opus .m4a .aac .wav .webm …`; read only, never evicted |
| `clips/<clip_id>.wav` + `.json` | service | 8 kHz mono 16-bit WAV + metadata; mounted read-only into telephony |
| `cache/yt-dlp/<id>.<ext>` + `.json` | service | downloaded audio (yt-dlp source only) |
| `cache/local-index.json`, `cache/auto-starts.json` | service | probed tags per file version; chosen `auto` starts |

## Socket protocol (interface 4)

NDJSON, one request per connection, `var/run/media.sock` (container `/run/neith/media.sock`), mode 0600, owned by `NEITH_UID`.

```json
{"op":"clip","query":"tarkan kuzu kuzu","seconds":30,"start":"auto","source":"any"}
{"ok":true,"clip_id":"33474c7a34c872cce1f6","path":"33474c7a34c872cce1f6.wav","title":"Kuzu Kuzu","artist":"TARKAN","source":"yt-dlp","duration_ms":30000,"start_ms":196000,"cached":false,"error":null}
```

- `path` is relative to `var/media/clips`; the telephony call segment is `{"audio":"clips/<path>"}`.
- `seconds` 3..60 (default 30); `start` `"auto"` (default) or seconds from the track start (a start past the end is `invalid`); `source` `local` | `yt-dlp` | `any` (default; local first, then the other enabled sources); optional `ref` (`"local:<path under music/>"` or `"yt-dlp:<video id>"`, from a search) instead of `query`; optional `timeout_ms` 1000..600000 (default 180000); optional `id` echoed back.
- `{"op":"search","query":"...","source":"any","n":5}` → `{"ok":true,"candidates":[{"ref","source","title","artist","duration_ms"}],"error":null}`.
- `{"op":"health"}` → `{"ok":true,"sources":["local","yt-dlp"],"yt_dlp":"2026.10.26","cache_bytes":484000,"clips":1,"error":null}`.
- Errors: `invalid`, `not_found` (no track matched), `source_disabled` (the requested source is not in `NEITH_MEDIA_SOURCES`), `timeout`, `unavailable` (a tool is missing), `failed`. Every clip response carries all keys above (`null` when not known).
- Local matching: query words are folded (case, Turkish letters, accents) and matched as word prefixes against `artist title path`; at least two thirds of the words must match. yt-dlp: the first of five search results lasting 20 s..15 min (skips hour-long mixes).
- Logs (`docker logs`) are JSON lines with ids, query length, sources, clip ids, durations and error codes. Never the query, a title or a URL.

## The clip chain

1. Decode to mono; `start: auto` takes the loudest `seconds` window after the first 20 s (1 s grid, earliest on ties; the whole track when it is shorter than the clip). A chorus is usually the loudest stretch, so this lands on something recognisable.
2. Telephone band limit with sox `sinc 300-3400`, 8 kHz: the same chain `deploy/telephony` uses for speech.
3. Loudness: EBU R128 integrated loudness of the band-limited clip (ffmpeg `ebur128`) is brought to `NEITH_MEDIA_TARGET_LUFS` (default −20 LUFS). That is the TTS level: Piper and espeak-ng through the telephony chain measure −19.1 to −20.4 LUFS (`deploy/telephony/samples`, `deploy/stt/tests/fixtures`). Gain is capped at ±30 dB; a near-silent clip is left alone. Peaks go through a soft limiter (knee −9 dBFS, ceiling −3 dBFS, the TTS peak), so music never jumps out above the voice.
4. 300 ms linear fade-in and fade-out; 16-bit without dither.

The result is byte-identical for the same source file, start and length (tested), so the clip id `sha256(version | source ref | file version | start | seconds | target)` is a stable cache key.

## Cache

`clips/` and `cache/yt-dlp/` together are capped at `NEITH_MEDIA_CACHE_MB`. After every new clip the least recently used files (a use refreshes the file time) are removed until the total fits; anything used within `NEITH_MEDIA_KEEP_S` stays even over the cap, so a clip that a call is playing is never pulled away. The owner's `music/` is never written, moved or evicted.

## Configuration (`.env`, all optional except the UID/GID)

| Variable | Default | Meaning |
| --- | --- | --- |
| `NEITH_UID`, `NEITH_GID` | required | owner of the socket and the clips; the daemon runs as this user |
| `NEITH_MEDIA_SOURCES` | `local` | comma-separated enabled sources: `local`, `yt-dlp` |
| `NEITH_MEDIA_TARGET_LUFS` | `-20` | clip loudness (−40..−10); keep it at the TTS level |
| `NEITH_MEDIA_CACHE_MB` | `1024` | cap for `clips/` + `cache/yt-dlp/` |
| `NEITH_MEDIA_KEEP_S` | `600` | files used this recently are never evicted |
| `NEITH_MEDIA_YTDLP_ARGS` | empty | extra yt-dlp arguments (space separated), e.g. `--js-runtimes node` or a proxy |

### The yt-dlp source

YouTube's terms of service forbid downloading, even for personal use (`docs/vision.md` section 6). The source is therefore off unless the owner lists it in `NEITH_MEDIA_SOURCES=local,yt-dlp`. Downloads are audio only, kept in the local cache, played only to the owner's own telephone and never redistributed. Legal alternatives are the local library (rip your own CDs, buy files) and CC-licensed collections dropped into `music/`.

yt-dlp is pinned (`requirements.txt`, with its `yt-dlp-ejs` challenge scripts). The 2026-11-01 smoke worked without a JavaScript runtime in the image; if YouTube starts requiring one, add a pinned runtime to the Dockerfile (or pass one through `NEITH_MEDIA_YTDLP_ARGS`). Updating: bump both versions and hashes from PyPI, rebuild, run the tests and one live clip (below).

## Run

```sh
mkdir -p var/media/music                       # put your files here (any folder layout)
docker compose --env-file .env -f deploy/media/compose.yaml up -d --build
docker exec neith-media-media-1 python3 /opt/neith-media/neith-media.py health --socket /run/neith/media.sock
docker exec neith-media-media-1 python3 /opt/neith-media/neith-media.py clip --socket /run/neith/media.sock --query "tarkan kuzu kuzu"
```

`render --in FILE --out FILE [--start auto] [--seconds 30]` runs the chain on one file without the socket (to judge a clip by ear). Telephony mounts `var/media` read-only (T3, ADR 019).

## Tests

```sh
python3 -m unittest discover -s deploy/media/tests -v        # host: 12 pure/protocol tests, 9 audio tests skipped without ffmpeg/sox
docker build -t neith-media:latest deploy/media
docker run --rm -e NEITH_UID=$(id -u) -e NEITH_GID=$(id -g) neith-media:latest \
  python3 -m unittest discover -s /opt/neith-media/tests -v  # all 21
```

The audio tests generate a 70 s two-channel FLAC fixture with tags (quiet verse, loud "chorus" at 40–52 s) and check: auto start on the chorus, 8 kHz mono 16-bit output of the requested length, silent fade edges, −20 ± 1 LUFS with peaks under −3 dBFS, at least 20 dB attenuation for 100 Hz and 3.9 kHz against 1 kHz, byte-identical rebuilds, cache hits and invalidation on a changed file, LRU eviction that spares `music/`, local-first for `any`, the yt-dlp source through a fake program (search, duration filter, one download reused), and no query or title in the logs.
