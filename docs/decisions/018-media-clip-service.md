# ADR 018: media clip service

Status: accepted 2026-11-01 (capabilities batch 1, agent M; spec [tasks/capabilities-batch1.md](../tasks/capabilities-batch1.md) section M and interface 4). Playback in calls is ADR 019 (telephony segments); the core client is ADR 015 (`play_clip`).

## Context

- The owner wants Neith to call, play about 30 s of a song down the line and ask "Beğendin mi?" (`docs/vision.md` section 6). The clip has to sound like it comes through the same old telephone as Neith's voice: same band, same loudness, no clicks.
- Sources must be pluggable with a local option. The owner explicitly chose yt-dlp as one source, knowing that YouTube's terms forbid downloading; it must be opt-in.
- Telephony already band-limits speech with sox (`sinc 300-3400`, 8 kHz, peak −3 dBFS). The core must not handle audio.

## Decision

- **Separate container `deploy/media/`**, Compose project `neith-media`, serving interface 4 on `var/run/media.sock` (mode 0600, `NEITH_UID:NEITH_GID`); the daemon runs as that user (entrypoint drops root with `setpriv` after preparing `var/media/{music,clips,cache}` top levels). `var/media` is mounted read-write here, read-only into telephony. No ports; outbound network only for the yt-dlp source.
- **Image:** `python:3.12-slim-bookworm` pinned by digest, Debian `ffmpeg` and `sox`, `yt-dlp==2026.10.26` and `yt-dlp-ejs==0.8.0` installed with `--require-hashes --only-binary=:all: --no-deps`. No JavaScript runtime is bundled; the live smoke did not need one. `NEITH_MEDIA_YTDLP_ARGS` passes extra yt-dlp flags (runtime, proxy) without a rebuild.
- **Sources.** `local`: files under `var/media/music` (any depth, symlinks may not leave the root), tags and duration via ffprobe, cached per (path, size, mtime); queries match by folded word prefixes (Turkish letters and accents folded), ≥ 2/3 of the words. `yt-dlp`: `ytsearch5:` with `--flat-playlist -J`, the first result of 20 s..15 min, audio-only download (`bestaudio`, `--max-filesize 64M`, `--ignore-config --no-cache-dir`) into `cache/yt-dlp/<id>.<ext>`; artist/title from the track metadata when present, else split from "Artist - Title (Official Video)". Enabled by `NEITH_MEDIA_SOURCES` (default `local`); `any` = local first. Search results carry a `ref` that `clip` accepts instead of a query.
- **Clip chain** (pure tools, deterministic): ffmpeg decode → mono 16 kHz float → sox `sinc 300-3400 rate 8000` (the telephony speech chain) → EBU R128 integrated loudness of that stream (ffmpeg `ebur128`) → linear gain to `NEITH_MEDIA_TARGET_LUFS` (default −20 LUFS, capped ±30 dB, none for near-silence) → soft limiter (tanh above −9 dBFS, ceiling −3 dBFS) → 300 ms linear fades → 16-bit WAV without dither. The target was measured, not guessed: the Piper and espeak-ng samples through the telephony chain are −19.1..−20.4 LUFS at −3 dBFS peak. Normalizing music by peak like the speech would make dense music much louder than the voice; by loudness with the same peak ceiling, both sit at the same level.
- **`start: auto`**: the loudest `seconds` window on a 1 s grid after the first 20 s (earliest on ties; the skip shrinks for short tracks; the whole track if shorter than the clip). Simple, explainable and stable; the chorus or final refrain is usually the loudest part. The chosen start is cached per source version.
- **Cache.** Clip id = first 20 hex of `sha256(pipeline version | ref | file version | start_ms | seconds | target)`; `clips/<id>.wav` + `.json` metadata. `clips/` and `cache/yt-dlp/` share one cap (`NEITH_MEDIA_CACHE_MB`, default 1024) with LRU eviction by file time (a use refreshes it); groups used within `NEITH_MEDIA_KEEP_S` (600 s) are never evicted, so a call never loses its clip mid-play. `music/` is never written or evicted.
- **Protocol choices inside interface 4:** every clip response has all interface keys plus `cached` and `error` (`invalid`, `not_found`, `source_disabled`, `timeout`, `unavailable`, `failed`); unknown keys are `invalid`; `seconds` 3..60; `timeout_ms` 1000..600000 (default 180 s, enough for a download); one clip built at a time.
- **Privacy:** logs carry ids, query length, sources, clip ids, durations and error codes; never the query, a title or a URL.

## Consequences

- Telephony plays `clips/<path>` from a read-only mount; the core only passes a clip id/path from the response.
- New optional `.env` variables `NEITH_MEDIA_SOURCES`, `NEITH_MEDIA_TARGET_LUFS`, `NEITH_MEDIA_CACHE_MB`, `NEITH_MEDIA_KEEP_S`, `NEITH_MEDIA_YTDLP_ARGS`.
- The yt-dlp source depends on a third-party site that changes often; a release bump plus one live clip is the maintenance step. Its terms-of-service problem is accepted by the owner and contained (opt-in, local cache, never redistributed).
- The auto window is energy-based, not musical; it may pick a final refrain. A smarter picker (repetition/chorus detection) can replace `pick_start` without protocol changes.

## Evidence (2026-11-01)

- Host: `python3 -m unittest discover -s deploy/media/tests -v`: 21 tests, 12 pass, 9 audio tests skipped (no sox on the host).
- Image `neith-media`: 21/21 pass, including the generated fixture end to end through the socket (auto start on the loud section, 8 kHz mono 16-bit, −20 ± 1 LUFS, peak ≤ −3 dBFS, fades, ≥ 20 dB out-of-band attenuation, byte-identical rebuild, cache hit and invalidation, LRU eviction, fake yt-dlp program).
- Compose test project `neith-media-m-test` (worktree `var/`, `NEITH_MEDIA_SOURCES=local,yt-dlp`): health ok with yt-dlp 2026.10.26; socket `srw-------` owned by the owner UID. Live smoke: `search "tarkan kuzu kuzu"` returned 5 candidates in 1.5 s; `clip` (30 s, auto) → title "Kuzu Kuzu", 30 000 ms, start 196 s, 4.2 s total including the download; the clip measured −20.0 LUFS, peak −5.3 dBFS, 8 kHz mono 16-bit; the repeat request was a cache hit. Downloaded data was deleted after the test. Running projects `neith`, `neith-telephony`, `neith-stt` were not touched.
