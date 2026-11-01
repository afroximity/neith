#!/usr/bin/env python3
"""Neith media service: short music clips for the telephone line, served to the core over a
Unix socket (ADR 018, spec docs/tasks/capabilities-batch1.md interface 4).

Protocol: one newline-delimited JSON request per connection.
  Clip:   {"op": "clip", "query": "...", "seconds": 30, "start": "auto" | <s>,
           "source": "local" | "yt-dlp" | "any", "ref"?: "<source>:<id>", "timeout_ms"?}
       -> {"ok", "clip_id", "path": "<relative to var/media/clips>", "title", "artist",
           "source", "duration_ms", "start_ms", "cached", "error"}
  Search: {"op": "search", "query": "...", "source": "any", "n"?: 5}
       -> {"ok", "candidates": [{"ref", "source", "title", "artist", "duration_ms"}], "error"}
  Health: {"op": "health"} -> {"ok", "sources", "yt_dlp", "cache_bytes", "clips", "error"}
  error: null | "invalid" | "not_found" | "source_disabled" | "timeout" | "unavailable"
         | "failed"

Sources (pluggable, enabled by NEITH_MEDIA_SOURCES, default "local"):
  local   the owner's files under <media>/music (tags and duration via ffprobe)
  yt-dlp  opt-in: `ytsearch` + audio-only download into <media>/cache/yt-dlp
  any     local first, then the other enabled sources

Clip chain (deterministic for a given source file): decode -> mono -> `start: auto` picks the
loudest window after the first 20 s (1 s grid, earliest on ties) -> telephone band limit
(sox `sinc 300-3400`, 8 kHz, the same chain as the speech) -> EBU R128 loudness to the TTS
level (NEITH_MEDIA_TARGET_LUFS, default -20 LUFS, measured on the telephony voice) with a soft
peak ceiling at the TTS peak (-3 dBFS) -> 300 ms linear fades -> 8 kHz mono 16-bit WAV.

Cache: clips under <media>/clips/<clip_id>.wav (+ .json metadata), downloaded sources under
<media>/cache/yt-dlp; both are capped together (NEITH_MEDIA_CACHE_MB) with least-recently-used
eviction. The owner's music directory is never written or evicted.

Rules: queries, titles and URLs are never logged; logs carry ids, sizes, durations, sources and
error codes only. One clip is built at a time.

Usage:
  neith-media.py serve [--socket PATH] [--media DIR]   (settings from NEITH_MEDIA_* env)
  neith-media.py clip --socket PATH --query Q [--seconds 30] [--start auto] [--source any]
  neith-media.py search --socket PATH --query Q [--source any]
  neith-media.py health --socket PATH
  neith-media.py render --in FILE --out FILE [--start auto] [--seconds 30]   (offline)
"""

import argparse
import array
import hashlib
import json
import math
import os
import re
import shutil
import signal
import socket
import socketserver
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unicodedata
import wave

PIPELINE_VERSION = "1"
RATE = 8000
WORK_RATE = 16000            # decode rate before the band limit (above 2 x 3400 Hz)
FADE_MS = 300
AUTO_SKIP_S = 20             # `start: auto` looks after the intro
DEFAULT_TARGET_LUFS = -20.0  # telephony TTS: piper/espeak through the chain measure -19..-20
CEILING_DBFS = -3.0          # telephony TTS is peak-normalized to -3 dBFS (sox norm -3)
KNEE_DBFS = -9.0             # soft limiter starts here
MAX_GAIN_DB = 30.0
SILENT_LUFS = -60.0

MAX_REQUEST_BYTES = 4 * 1024
REQUEST_READ_TIMEOUT_S = 5.0
MIN_SECONDS, MAX_SECONDS, DEFAULT_SECONDS = 3, 60, 30
MIN_TIMEOUT_MS, MAX_TIMEOUT_MS, DEFAULT_TIMEOUT_MS = 1000, 600_000, 180_000
MAX_QUERY_CHARS = 200
MAX_CANDIDATES = 10
MAX_SOURCE_BYTES = 64 * 1024 * 1024
MAX_SOURCE_S = 15 * 60       # yt-dlp: skip hour-long mixes and albums
MIN_SOURCE_S = 20
MAX_LOCAL_FILES = 20_000
TOOL_TIMEOUT_S = 120

SOURCE_NAMES = ("local", "yt-dlp")
AUDIO_EXTS = {".mp3", ".flac", ".ogg", ".oga", ".opus", ".m4a", ".aac", ".wav", ".wma",
              ".webm", ".mka", ".aiff", ".aif"}
YT_ID = re.compile(r"^[A-Za-z0-9_-]{11}$")
CLIP_ID = re.compile(r"^[0-9a-f]{20}$")
REQUEST_ID = re.compile(r"^[A-Za-z0-9._:-]{1,128}$")
CLIP_KEYS = {"op", "id", "query", "seconds", "start", "source", "ref", "timeout_ms"}
SEARCH_KEYS = {"op", "id", "query", "source", "n", "timeout_ms"}
TURKISH = str.maketrans({"ı": "i", "İ": "i", "I": "i", "ş": "s", "Ş": "s", "ğ": "g",
                         "Ğ": "g", "ü": "u", "Ü": "u", "ö": "o", "Ö": "o", "ç": "c", "Ç": "c"})


def log(**fields):
    """One JSON line on stderr. Callers pass metadata only, never queries, titles or URLs."""
    fields = {"ts": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), **fields}
    print(json.dumps(fields, ensure_ascii=True), file=sys.stderr, flush=True)


class Invalid(Exception):
    pass


class MediaError(Exception):
    """code is one of the protocol error codes."""

    def __init__(self, code, detail=""):
        super().__init__(code)
        self.code = code
        self.detail = detail


# ---------------------------------------------------------------------------------------------
# Text matching


def fold(text):
    """Lower case, Turkish letters and accents folded to ASCII, punctuation to spaces."""
    text = unicodedata.normalize("NFKD", (text or "").translate(TURKISH).lower())
    text = "".join(c for c in text if not unicodedata.combining(c))
    return re.sub(r"[^a-z0-9]+", " ", text).strip()


def match_score(query, haystack):
    """Share of query words found in haystack (word prefix match). 0..1."""
    words = fold(query).split()
    if not words:
        return 0.0
    hay = fold(haystack).split()
    hits = sum(1 for w in words if any(h.startswith(w) for h in hay))
    return hits / len(words)


def split_title(title, channel):
    """("Artist - Song (Official Video)", channel) -> (song, artist), a best guess."""
    title = (title or "").strip()
    artist = re.sub(r"\s*-\s*Topic$|VEVO$", "", (channel or "").strip()).strip() or None
    m = re.match(r"^(.{1,80}?)\s+[-–—]\s+(.+)$", title)
    if m:
        artist, title = m.group(1).strip(), m.group(2).strip()
    title = re.sub(r"\s*[\(\[][^\)\]]*(official|video|audio|lyric|klip|hd|4k)[^\)\]]*[\)\]]",
                   "", title, flags=re.I).strip() or title
    return title, artist


# ---------------------------------------------------------------------------------------------
# Tools


def run(cmd, deadline, capture=True, input_bytes=None):
    """Runs a tool within the deadline; MediaError("timeout"/"failed") on problems."""
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise MediaError("timeout")
    try:
        proc = subprocess.run(cmd, input=input_bytes, capture_output=capture,
                              timeout=min(remaining, TOOL_TIMEOUT_S), check=False,
                              stdin=None if input_bytes is not None else subprocess.DEVNULL)
    except subprocess.TimeoutExpired:
        raise MediaError("timeout", os.path.basename(cmd[0])) from None
    except OSError as err:
        raise MediaError("unavailable", f"{os.path.basename(cmd[0])}: {type(err).__name__}") \
            from None
    if proc.returncode != 0:
        raise MediaError("failed", f"{os.path.basename(cmd[0])}: exit {proc.returncode}")
    return proc


class Tools:
    def __init__(self, ffmpeg="ffmpeg", ffprobe="ffprobe", sox="sox", ytdlp="yt-dlp"):
        self.ffmpeg, self.ffprobe, self.sox, self.ytdlp = ffmpeg, ffprobe, sox, ytdlp

    def missing(self):
        return [t for t in (self.ffmpeg, self.ffprobe, self.sox) if shutil.which(t) is None]


def probe(tools, path, deadline):
    """{"duration_ms", "title", "artist"} from ffprobe; MediaError("failed") if not audio."""
    proc = run([tools.ffprobe, "-v", "error", "-select_streams", "a:0",
                "-show_entries", "stream=codec_type:format=duration:format_tags:stream_tags",
                "-of", "json", path], deadline)
    try:
        data = json.loads(proc.stdout.decode("utf-8", "replace"))
    except ValueError:
        raise MediaError("failed", "ffprobe: json") from None
    if not data.get("streams"):
        raise MediaError("failed", "no_audio")
    tags = {}
    for src in (data["streams"][0].get("tags") or {}, (data.get("format") or {}).get("tags")
                or {}):
        for k, v in src.items():
            tags.setdefault(k.lower(), v)
    try:
        duration_ms = int(float(data["format"]["duration"]) * 1000)
    except (KeyError, TypeError, ValueError):
        duration_ms = None
    return {"duration_ms": duration_ms, "title": tags.get("title") or None,
            "artist": tags.get("artist") or tags.get("album_artist") or None}


def decode_envelope(tools, path, deadline):
    """Per-second mean square of the mono signal (decoded at 8 kHz) and the duration in ms."""
    proc = run([tools.ffmpeg, "-nostdin", "-v", "error", "-i", path, "-map", "0:a:0",
                "-ac", "1", "-ar", str(RATE), "-f", "s16le", "-"], deadline)
    samples = array.array("h")
    data = proc.stdout
    samples.frombytes(data[:len(data) - len(data) % 2])
    if sys.byteorder == "big":
        samples.byteswap()
    blocks = []
    for i in range(0, len(samples) - RATE + 1, RATE):
        chunk = samples[i:i + RATE]
        blocks.append(sum(s * s for s in chunk) / RATE)
    return blocks, len(samples) * 1000 // RATE


def pick_start(blocks, seconds, skip_s=AUTO_SKIP_S):
    """Start second of the loudest `seconds` window, looking after skip_s when the track is long
    enough. Integer seconds; earliest window on ties; 0 for a track shorter than the clip."""
    n = len(blocks)
    if n <= seconds:
        return 0
    last = n - seconds
    first = min(skip_s, last)
    window = sum(blocks[first:first + seconds])
    best, best_start = window, first
    for s in range(first + 1, last + 1):
        window += blocks[s + seconds - 1] - blocks[s - 1]
        if window > best * (1 + 1e-9):
            best, best_start = window, s
    return best_start


def measure_lufs(tools, raw_f32_path, deadline):
    """EBU R128 integrated loudness of raw float32 8 kHz mono (ffmpeg ebur128)."""
    proc = run([tools.ffmpeg, "-nostdin", "-hide_banner", "-nostats", "-f", "f32le",
                "-ar", str(RATE), "-ac", "1", "-i", raw_f32_path,
                "-af", "ebur128=framelog=verbose", "-f", "null", "-"], deadline)
    err = proc.stderr.decode("utf-8", "replace")
    summary = err[err.rfind("Summary:"):]
    m = re.search(r"I:\s+(-?[0-9.]+|-inf) LUFS", summary)
    if not m:
        raise MediaError("failed", "ebur128: parse")
    return -math.inf if m.group(1) == "-inf" else float(m.group(1))


def soft_limit(x, knee, ceiling):
    a = abs(x)
    if a <= knee:
        return x
    y = knee + (ceiling - knee) * math.tanh((a - knee) / (ceiling - knee))
    return y if x > 0 else -y


def finish(samples, lufs, target_lufs):
    """Gain to the target loudness, soft ceiling, fades, 16-bit. Returns (int16 array, gain dB)."""
    if lufs == -math.inf or lufs < SILENT_LUFS:
        gain_db = 0.0
    else:
        gain_db = max(-MAX_GAIN_DB, min(MAX_GAIN_DB, target_lufs - lufs))
    gain = 10 ** (gain_db / 20)
    knee, ceiling = 10 ** (KNEE_DBFS / 20), 10 ** (CEILING_DBFS / 20)
    n = len(samples)
    fade = min(RATE * FADE_MS // 1000, n // 2)
    out = array.array("h", bytes(2 * n))
    for i, x in enumerate(samples):
        y = soft_limit(x * gain, knee, ceiling)
        if i < fade:
            y *= i / fade
        elif i >= n - fade:
            y *= (n - 1 - i) / fade
        v = int(round(y * 32767))
        out[i] = 32767 if v > 32767 else (-32768 if v < -32768 else v)
    return out, gain_db


def band_limit_cmd(sox, src, dst):
    """Raw float32 WORK_RATE mono -> raw float32 8 kHz mono through the telephony speech band
    limit (deploy/telephony: `sinc 300-3400 rate 8000`). -R -D: repeatable, no dither."""
    raw = ["-t", "raw", "-e", "floating-point", "-b", "32", "-c", "1"]
    return ([sox, "-R", "-D", "-V1"] + raw + ["-r", str(WORK_RATE), src] + raw
            + ["-r", str(RATE), dst, "sinc", "300-3400", "rate", str(RATE), "channels", "1"])


def render_clip(tools, src, out_path, start_s, seconds, target_lufs, deadline):
    """src -> 8 kHz mono 16-bit telephone clip at out_path (atomic). Returns duration_ms."""
    out_dir = os.path.dirname(os.path.abspath(out_path))
    with tempfile.TemporaryDirectory(prefix=".render-", dir=out_dir) as tmp:
        seg = os.path.join(tmp, "seg.f32")
        band = os.path.join(tmp, "band.f32")
        run([tools.ffmpeg, "-nostdin", "-v", "error", "-ss", f"{start_s:.3f}",
             "-t", f"{seconds:.3f}", "-i", src, "-map", "0:a:0", "-ac", "1",
             "-ar", str(WORK_RATE), "-f", "f32le", "-bitexact", seg], deadline)
        if os.path.getsize(seg) < 4 * WORK_RATE // 10:
            raise MediaError("failed", "too_short")
        run(band_limit_cmd(tools.sox, seg, band), deadline)
        lufs = measure_lufs(tools, band, deadline)
        samples = array.array("f")
        with open(band, "rb") as f:
            data = f.read()
        samples.frombytes(data[:len(data) - len(data) % 4])
        if sys.byteorder == "big":
            samples.byteswap()
        pcm, _gain = finish(samples, lufs, target_lufs)
        if sys.byteorder == "big":
            pcm.byteswap()
        staged = os.path.join(tmp, "clip.wav")
        with wave.open(staged, "wb") as w:
            w.setnchannels(1)
            w.setsampwidth(2)
            w.setframerate(RATE)
            w.writeframes(pcm.tobytes())
        os.chmod(staged, 0o644)
        os.replace(staged, out_path)
    return len(pcm) * 1000 // RATE


# ---------------------------------------------------------------------------------------------
# Sources


class Track:
    """A playable source file. ref = "<source>:<id>"; fingerprint changes when the file does."""

    def __init__(self, source, ref, path, title, artist, duration_ms, fingerprint):
        self.source, self.ref, self.path = source, ref, path
        self.title, self.artist, self.duration_ms = title, artist, duration_ms
        self.fingerprint = fingerprint

    def candidate(self):
        return {"ref": self.ref, "source": self.source, "title": self.title,
                "artist": self.artist, "duration_ms": self.duration_ms}


class LocalSource:
    """The owner's files under <media>/music, read-only. Tags are probed once per file version
    (path, size, mtime) and kept in <media>/cache/local-index.json."""

    name = "local"

    def __init__(self, root, index_path, tools):
        self.root = root
        self.index_path = index_path
        self.tools = tools
        self.index = self._load()

    def _load(self):
        try:
            with open(self.index_path, encoding="utf-8") as f:
                data = json.load(f)
            return data if isinstance(data, dict) else {}
        except (OSError, ValueError):
            return {}

    def _save(self):
        tmp = self.index_path + ".tmp"
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump(self.index, f, ensure_ascii=False)
        os.replace(tmp, self.index_path)

    def scan(self, deadline):
        root = os.path.realpath(self.root)
        if not os.path.isdir(root):
            return []
        tracks, seen, changed = [], set(), False
        for dirpath, dirnames, filenames in os.walk(root):
            dirnames[:] = sorted(d for d in dirnames if not d.startswith("."))
            for name in sorted(filenames):
                if name.startswith(".") or os.path.splitext(name)[1].lower() not in AUDIO_EXTS:
                    continue
                path = os.path.join(dirpath, name)
                real = os.path.realpath(path)
                if not real.startswith(root + os.sep) or not os.path.isfile(real):
                    continue
                rel = os.path.relpath(path, root)
                st = os.stat(real)
                if st.st_size > MAX_SOURCE_BYTES * 8:
                    continue
                key = f"{st.st_size}:{st.st_mtime_ns}"
                entry = self.index.get(rel)
                if not entry or entry.get("key") != key:
                    try:
                        meta = probe(self.tools, real, deadline)
                    except MediaError as err:
                        if err.code == "timeout":
                            raise
                        meta = None
                    entry = {"key": key, "meta": meta}
                    self.index[rel] = entry
                    changed = True
                seen.add(rel)
                if entry["meta"] and (entry["meta"]["duration_ms"] or 0) > 0:
                    m = entry["meta"]
                    stem = os.path.splitext(name)[0]
                    tracks.append(Track("local", "local:" + rel, real, m["title"] or stem,
                                        m["artist"], m["duration_ms"], key))
                if len(seen) >= MAX_LOCAL_FILES:
                    break
        for rel in [r for r in self.index if r not in seen]:
            del self.index[rel]
            changed = True
        if changed:
            try:
                self._save()
            except OSError:
                pass
        return tracks

    def search(self, query, n, deadline):
        scored = []
        for t in self.scan(deadline):
            rel = t.ref[len("local:"):]
            hay = " ".join(filter(None, [t.artist, t.title, rel]))
            score = match_score(query, hay)
            if score >= 0.67:
                scored.append((-score, rel, t))
        scored.sort(key=lambda x: (x[0], x[1]))
        return [t for _, _, t in scored[:n]]

    def resolve(self, ident, deadline):
        for t in self.scan(deadline):
            if t.ref == "local:" + ident:
                return t
        raise MediaError("not_found")


class YtDlpSource:
    """Opt-in yt-dlp source: `ytsearchN:` and an audio-only download of one result into
    <media>/cache/yt-dlp/<id>.<ext> with a <id>.json metadata sidecar."""

    name = "yt-dlp"

    def __init__(self, cache_dir, tools, extra_args=()):
        self.cache_dir = cache_dir
        self.tools = tools
        self.extra_args = list(extra_args)

    def base(self):
        return [self.tools.ytdlp, "--ignore-config", "--no-cache-dir", "--no-warnings",
                "--no-progress", "--no-playlist", "--socket-timeout", "20"] + self.extra_args

    def version(self):
        try:
            proc = subprocess.run([self.tools.ytdlp, "--version"], capture_output=True,
                                  timeout=20, check=False)
            if proc.returncode != 0:
                return None
            return proc.stdout.decode("utf-8", "replace").strip() or None
        except (OSError, subprocess.TimeoutExpired):
            return None

    def search(self, query, n, deadline):
        proc = run(self.base() + ["--flat-playlist", "-J", f"ytsearch{n}:{query}"], deadline)
        try:
            data = json.loads(proc.stdout.decode("utf-8", "replace"))
        except ValueError:
            raise MediaError("failed", "yt-dlp: json") from None
        out = []
        for e in data.get("entries") or []:
            vid = e.get("id")
            if not isinstance(vid, str) or not YT_ID.match(vid):
                continue
            duration = e.get("duration")
            duration_ms = int(duration * 1000) if isinstance(duration, (int, float)) else None
            title, artist = split_title(e.get("title"), e.get("channel") or e.get("uploader"))
            out.append(Track("yt-dlp", "yt-dlp:" + vid, None, title, artist, duration_ms, vid))
        return out

    def pick(self, candidates):
        for t in candidates:
            if t.duration_ms is None or MIN_SOURCE_S * 1000 <= t.duration_ms <= MAX_SOURCE_S * 1000:
                return t
        return None

    def cached(self, vid):
        meta_path = os.path.join(self.cache_dir, vid + ".json")
        try:
            with open(meta_path, encoding="utf-8") as f:
                meta = json.load(f)
            path = os.path.join(self.cache_dir, meta["file"])
            if os.path.isfile(path) and os.path.dirname(os.path.realpath(path)) == \
                    os.path.realpath(self.cache_dir):
                return Track("yt-dlp", "yt-dlp:" + vid, path, meta.get("title"),
                             meta.get("artist"), meta.get("duration_ms"), vid)
        except (OSError, ValueError, KeyError, TypeError):
            pass
        return None

    def resolve(self, vid, deadline):
        if not YT_ID.match(vid):
            raise MediaError("invalid")
        hit = self.cached(vid)
        if hit:
            return hit
        os.makedirs(self.cache_dir, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix=".dl-", dir=self.cache_dir) as tmp:
            proc = run(self.base() + [
                "-f", "bestaudio/best", "--max-filesize", str(MAX_SOURCE_BYTES),
                "--match-filter", f"duration <= {MAX_SOURCE_S}",
                "-o", os.path.join(tmp, "%(id)s.%(ext)s"),
                "--print", "after_move:%(.{id,title,track,artist,creator,channel,uploader,"
                           "duration,filepath})j",
                "--", "https://www.youtube.com/watch?v=" + vid], deadline)
            lines = [ln for ln in proc.stdout.decode("utf-8", "replace").splitlines()
                     if ln.startswith("{")]
            try:
                info = json.loads(lines[-1])
            except (IndexError, ValueError):
                raise MediaError("not_found", "yt-dlp: no_file") from None
            path = info.get("filepath")
            if not path or not os.path.isfile(path) or \
                    os.path.dirname(os.path.realpath(path)) != os.path.realpath(tmp):
                raise MediaError("not_found", "yt-dlp: no_file")
            if os.path.getsize(path) > MAX_SOURCE_BYTES:
                raise MediaError("failed", "too_large")
            if info.get("track"):
                title = info["track"]
                artist = info.get("artist") or info.get("creator") or split_title(
                    info.get("title"), info.get("channel") or info.get("uploader"))[1]
            else:
                title, artist = split_title(info.get("title"),
                                            info.get("channel") or info.get("uploader"))
            duration = info.get("duration")
            ext = os.path.splitext(path)[1].lower()
            if not re.match(r"^\.[a-z0-9]{1,5}$", ext):
                ext = ".audio"
            final = os.path.join(self.cache_dir, vid + ext)
            os.chmod(path, 0o640)
            os.replace(path, final)
            meta = {"file": vid + ext, "title": title, "artist": artist,
                    "duration_ms": int(duration * 1000)
                    if isinstance(duration, (int, float)) else None}
            meta_tmp = os.path.join(tmp, "meta.json")
            with open(meta_tmp, "w", encoding="utf-8") as f:
                json.dump(meta, f, ensure_ascii=False)
            os.replace(meta_tmp, os.path.join(self.cache_dir, vid + ".json"))
        return self.cached(vid)


# ---------------------------------------------------------------------------------------------
# Cache (LRU over clips/ and cache/yt-dlp/; use refreshes mtime)


def touch(*paths):
    now = time.time()
    for p in paths:
        try:
            os.utime(p, (now, now))
        except OSError:
            pass


def cache_groups(dirs):
    """{(dir, stem): (bytes, newest mtime, [paths])} for the managed files."""
    groups = {}
    for d in dirs:
        try:
            names = os.listdir(d)
        except OSError:
            continue
        for name in names:
            if name.startswith("."):
                continue
            path = os.path.join(d, name)
            try:
                st = os.lstat(path)
            except OSError:
                continue
            if not stat.S_ISREG(st.st_mode):
                continue
            key = (d, os.path.splitext(name)[0])
            size, mtime, paths = groups.get(key, (0, 0.0, []))
            groups[key] = (size + st.st_size, max(mtime, st.st_mtime), paths + [path])
    return groups


def evict(dirs, cap_bytes, keep_s, now=None):
    """Removes least recently used groups until the total fits cap_bytes. Groups used within
    keep_s (a call may be playing them) are kept even over the cap. Returns (freed, total)."""
    now = time.time() if now is None else now
    groups = cache_groups(dirs)
    total = sum(g[0] for g in groups.values())
    freed = 0
    for _key, (size, mtime, paths) in sorted(groups.items(), key=lambda kv: (kv[1][1], kv[0])):
        if total <= cap_bytes:
            break
        if now - mtime < keep_s:
            continue
        for p in paths:
            try:
                os.unlink(p)
            except OSError:
                pass
        total -= size
        freed += size
    return freed, total


# ---------------------------------------------------------------------------------------------
# Service


def response(req_id=None, **fields):
    out = {"ok": False, "clip_id": None, "path": None, "title": None, "artist": None,
           "source": None, "duration_ms": None, "start_ms": None, "cached": False,
           "error": None}
    out.update(fields)
    if req_id is not None:
        out["id"] = req_id
    return out


def parse_request(raw):
    try:
        req = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        raise Invalid("invalid") from None
    if not isinstance(req, dict):
        raise Invalid("invalid")
    return req


def _int(v, lo, hi):
    if isinstance(v, bool) or not isinstance(v, (int, float)) or v != int(v):
        raise Invalid("invalid")
    v = int(v)
    if not lo <= v <= hi:
        raise Invalid("invalid")
    return v


def validate_common(req, keys):
    if set(req) - keys:
        raise Invalid("invalid")
    rid = req.get("id")
    if rid is not None and (not isinstance(rid, str) or not REQUEST_ID.match(rid)):
        raise Invalid("invalid")
    source = req.get("source", "any")
    if source not in SOURCE_NAMES + ("any",):
        raise Invalid("invalid")
    timeout_ms = _int(req.get("timeout_ms", DEFAULT_TIMEOUT_MS), MIN_TIMEOUT_MS, MAX_TIMEOUT_MS)
    query = req.get("query")
    if query is not None:
        if not isinstance(query, str) or not fold(query) or len(query) > MAX_QUERY_CHARS \
                or "\n" in query:
            raise Invalid("invalid")
    return source, timeout_ms, query


def validate_clip(req):
    source, timeout_ms, query = validate_common(req, CLIP_KEYS)
    seconds = _int(req.get("seconds", DEFAULT_SECONDS), MIN_SECONDS, MAX_SECONDS)
    start = req.get("start", "auto")
    if start != "auto":
        if isinstance(start, bool) or not isinstance(start, (int, float)) \
                or not 0 <= start <= 24 * 3600 or start != start:
            raise Invalid("invalid")
        start = round(float(start), 3)
    ref = req.get("ref")
    if ref is not None:
        if not isinstance(ref, str) or ":" not in ref or len(ref) > 1024:
            raise Invalid("invalid")
        ref_source, ident = ref.split(":", 1)
        if ref_source not in SOURCE_NAMES or not ident or "\x00" in ident:
            raise Invalid("invalid")
        if source not in ("any", ref_source):
            raise Invalid("invalid")
        source = ref_source
    elif query is None:
        raise Invalid("invalid")
    return {"query": query, "seconds": seconds, "start": start, "source": source, "ref": ref,
            "timeout_ms": timeout_ms}


def validate_search(req):
    source, timeout_ms, query = validate_common(req, SEARCH_KEYS)
    if query is None:
        raise Invalid("invalid")
    n = _int(req.get("n", 5), 1, MAX_CANDIDATES)
    return {"query": query, "source": source, "n": n, "timeout_ms": timeout_ms}


class MediaService:
    def __init__(self, cfg, tools=None):
        self.cfg = cfg
        self.tools = tools or Tools(ytdlp=cfg.ytdlp)
        self.clips_dir = os.path.join(cfg.media, "clips")
        self.cache_dir = os.path.join(cfg.media, "cache")
        self.yt_dir = os.path.join(self.cache_dir, "yt-dlp")
        for d in (self.clips_dir, self.cache_dir):
            os.makedirs(d, exist_ok=True)
        self.sources = {}
        if "local" in cfg.sources:
            self.sources["local"] = LocalSource(os.path.join(cfg.media, "music"),
                                                os.path.join(self.cache_dir, "local-index.json"),
                                                self.tools)
        if "yt-dlp" in cfg.sources:
            os.makedirs(self.yt_dir, exist_ok=True)
            self.sources["yt-dlp"] = YtDlpSource(self.yt_dir, self.tools, cfg.ytdlp_args)
        self.auto_path = os.path.join(self.cache_dir, "auto-starts.json")
        self.lock = threading.Lock()
        self._ytdlp_version = None

    # -- helpers

    def order(self, source):
        if source == "any":
            return [s for s in ("local", "yt-dlp") if s in self.sources]
        if source not in self.sources:
            raise MediaError("source_disabled")
        return [source]

    def _auto_starts(self):
        try:
            with open(self.auto_path, encoding="utf-8") as f:
                data = json.load(f)
            return data if isinstance(data, dict) else {}
        except (OSError, ValueError):
            return {}

    def _save_auto(self, data):
        if len(data) > 5000:
            data = dict(list(data.items())[-4000:])
        tmp = self.auto_path + ".tmp"
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump(data, f)
        os.replace(tmp, self.auto_path)

    def clip_id(self, track, start_ms, seconds):
        key = "|".join([PIPELINE_VERSION, track.ref, track.fingerprint, str(start_ms),
                        str(seconds), f"{self.cfg.target_lufs:.1f}"])
        return hashlib.sha256(key.encode("utf-8")).hexdigest()[:20]

    def find_track(self, req, deadline):
        if req["ref"]:
            source, ident = req["ref"].split(":", 1)
            self.order(source)
            return self.sources[source].resolve(ident, deadline)
        for name in self.order(req["source"]):
            src = self.sources[name]
            if name == "local":
                hits = src.search(req["query"], 1, deadline)
                if hits:
                    return hits[0]
            else:
                pick = src.pick(src.search(req["query"], 5, deadline))
                if pick:
                    return src.resolve(pick.fingerprint, deadline)
        raise MediaError("not_found")

    # -- operations

    def clip(self, req, deadline):
        with self.lock:
            track = self.find_track(req, deadline)
            seconds = req["seconds"]
            auto_key = hashlib.sha256("|".join(
                [track.ref, track.fingerprint, str(seconds)]).encode()).hexdigest()[:24]
            starts = self._auto_starts() if req["start"] == "auto" else {}
            duration_ms = track.duration_ms
            if req["start"] == "auto" and auto_key in starts:
                start_ms = starts[auto_key]
            elif req["start"] == "auto":
                blocks, duration_ms = decode_envelope(self.tools, track.path, deadline)
                start_ms = pick_start(blocks, seconds) * 1000
                starts[auto_key] = start_ms
                self._save_auto(starts)
            else:
                start_ms = int(req["start"] * 1000)
                if duration_ms is not None and start_ms >= duration_ms - 1000:
                    raise MediaError("invalid", "start_out_of_range")
            cid = self.clip_id(track, start_ms, seconds)
            wav = os.path.join(self.clips_dir, cid + ".wav")
            meta_path = os.path.join(self.clips_dir, cid + ".json")
            cached = os.path.isfile(wav) and os.path.isfile(meta_path)
            if cached:
                with open(meta_path, encoding="utf-8") as f:
                    meta = json.load(f)
                touch(wav, meta_path)
                if track.source != "local":
                    touch(track.path, os.path.splitext(track.path)[0] + ".json")
            else:
                clip_ms = render_clip(self.tools, track.path, wav, start_ms / 1000, seconds,
                                      self.cfg.target_lufs, deadline)
                meta = {"clip_id": cid, "title": track.title, "artist": track.artist,
                        "source": track.source, "ref": track.ref, "duration_ms": clip_ms,
                        "start_ms": start_ms, "source_duration_ms": duration_ms}
                tmp = meta_path + ".tmp"
                with open(tmp, "w", encoding="utf-8") as f:
                    json.dump(meta, f, ensure_ascii=False)
                os.chmod(tmp, 0o644)
                os.replace(tmp, meta_path)
                if track.source != "local":
                    touch(track.path, os.path.splitext(track.path)[0] + ".json")
                evict([self.clips_dir, self.yt_dir], self.cfg.cache_bytes, self.cfg.keep_s)
            return {"clip_id": cid, "path": cid + ".wav", "title": meta["title"],
                    "artist": meta["artist"], "source": meta["source"],
                    "duration_ms": meta["duration_ms"], "start_ms": meta["start_ms"],
                    "cached": cached}

    def search(self, req, deadline):
        out = []
        for name in self.order(req["source"]):
            out += [t.candidate() for t in self.sources[name].search(req["query"], req["n"],
                                                                     deadline)]
        return out[:req["n"]]

    def health(self):
        missing = self.tools.missing()
        ytv = None
        if "yt-dlp" in self.sources:
            if self._ytdlp_version is None:
                self._ytdlp_version = self.sources["yt-dlp"].version() or ""
            ytv = self._ytdlp_version or None
        groups = cache_groups([self.clips_dir, self.yt_dir])
        error = None
        if missing:
            error = "tools_missing"
        elif "yt-dlp" in self.sources and not ytv:
            error = "yt_dlp_missing"
        elif not self.sources:
            error = "no_sources"
        return {"ok": error is None, "sources": sorted(self.sources), "yt_dlp": ytv,
                "cache_bytes": sum(g[0] for g in groups.values()),
                "clips": sum(1 for (d, _s) in groups if d == self.clips_dir), "error": error}


# ---------------------------------------------------------------------------------------------
# Server


class Handler(socketserver.StreamRequestHandler):
    def handle(self):
        service = self.server.service
        self.connection.settimeout(REQUEST_READ_TIMEOUT_S)
        received = time.monotonic()
        try:
            raw = self.rfile.readline(MAX_REQUEST_BYTES + 1)
        except OSError:
            log(action="rejected", reason="read_failed")
            return
        op, req_id = None, None
        try:
            if len(raw) > MAX_REQUEST_BYTES or not raw.endswith(b"\n"):
                raise Invalid("invalid")
            req = parse_request(raw[:-1])
            op = req.get("op")
            if isinstance(req.get("id"), str) and REQUEST_ID.match(req["id"]):
                req_id = req["id"]
            if op == "health" and set(req) <= {"op", "id"}:
                self.reply(service.health())
                return
            if op == "clip":
                parsed = validate_clip(req)
            elif op == "search":
                parsed = validate_search(req)
            else:
                raise Invalid("invalid")
        except Invalid as err:
            log(action=op if op in ("clip", "search") else "request", id=req_id, ok=False,
                error=err.args[0])
            self.reply(response(req_id, error=err.args[0]) if op != "search"
                       else {"ok": False, "candidates": [], "error": err.args[0],
                             **({"id": req_id} if req_id else {})})
            return
        deadline = received + parsed["timeout_ms"] / 1000
        base = {"id": req_id, "source": parsed["source"],
                "query_chars": len(parsed["query"] or "")}
        try:
            if op == "clip":
                result = service.clip(parsed, deadline)
                log(action="clip", **base, ok=True, clip_id=result["clip_id"],
                    picked=result["source"], start_ms=result["start_ms"],
                    clip_ms=result["duration_ms"], cached=result["cached"],
                    ms=int((time.monotonic() - received) * 1000))
                self.reply(response(req_id, ok=True, **result))
            else:
                cands = service.search(parsed, deadline)
                log(action="search", **base, ok=True, n=len(cands),
                    ms=int((time.monotonic() - received) * 1000))
                self.reply({"ok": True, "candidates": cands, "error": None,
                            **({"id": req_id} if req_id else {})})
        except MediaError as err:
            log(action=op, **base, ok=False, error=err.code, detail=err.detail,
                ms=int((time.monotonic() - received) * 1000))
            self.reply(response(req_id, error=err.code) if op == "clip"
                       else {"ok": False, "candidates": [], "error": err.code,
                             **({"id": req_id} if req_id else {})})
        except Exception as err:  # noqa: BLE001 - one bad request must not kill the daemon
            log(action=op, **base, ok=False, error="failed", detail=type(err).__name__)
            self.reply(response(req_id, error="failed") if op == "clip"
                       else {"ok": False, "candidates": [], "error": "failed"})

    def reply(self, resp):
        try:
            self.connection.settimeout(REQUEST_READ_TIMEOUT_S)
            self.wfile.write(json.dumps(resp, ensure_ascii=False).encode("utf-8") + b"\n")
            self.wfile.flush()
        except OSError:
            log(action="reply_failed", id=resp.get("id"))


class MediaServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True

    def __init__(self, cfg, service):
        self.cfg = cfg
        self.service = service
        prepare_socket_path(cfg.socket)
        old_umask = os.umask(0o177)
        try:
            super().__init__(cfg.socket, Handler)
        finally:
            os.umask(old_umask)
        if cfg.socket_uid is not None or cfg.socket_gid is not None:
            os.chown(cfg.socket, -1 if cfg.socket_uid is None else cfg.socket_uid,
                     -1 if cfg.socket_gid is None else cfg.socket_gid)
        os.chmod(cfg.socket, 0o600)

    def server_close(self):
        super().server_close()
        try:
            if stat.S_ISSOCK(os.lstat(self.cfg.socket).st_mode):
                os.unlink(self.cfg.socket)
        except OSError:
            pass


def prepare_socket_path(path):
    parent = os.path.dirname(os.path.abspath(path))
    os.makedirs(parent, mode=0o700, exist_ok=True)
    try:
        mode = os.lstat(path).st_mode
    except FileNotFoundError:
        return
    if not stat.S_ISSOCK(mode):
        raise SystemExit(f"refusing to replace non-socket file at {path}")
    os.unlink(path)


# ---------------------------------------------------------------------------------------------
# Configuration (environment, overridable by flags)


def env(name, default=""):
    return os.environ.get(name, default).strip()


def config_from_env(args):
    sources = [s for s in env("NEITH_MEDIA_SOURCES", "local").replace(" ", "").split(",") if s]
    for s in sources:
        if s not in SOURCE_NAMES:
            raise SystemExit(f"unknown media source {s!r} (known: {', '.join(SOURCE_NAMES)})")
    try:
        target = float(env("NEITH_MEDIA_TARGET_LUFS") or DEFAULT_TARGET_LUFS)
        cache_mb = int(env("NEITH_MEDIA_CACHE_MB") or 1024)
        keep_s = int(env("NEITH_MEDIA_KEEP_S") or 600)
    except ValueError:
        raise SystemExit("NEITH_MEDIA_TARGET_LUFS/CACHE_MB/KEEP_S must be numbers") from None
    if not -40 <= target <= -10:
        raise SystemExit("NEITH_MEDIA_TARGET_LUFS out of range (-40..-10)")
    return argparse.Namespace(
        socket=os.path.abspath(args.socket or env("NEITH_MEDIA_SOCKET", "/run/neith/media.sock")),
        media=os.path.abspath(args.media or env("NEITH_MEDIA_DIR", "/media")),
        socket_uid=args.socket_uid, socket_gid=args.socket_gid,
        sources=sources, target_lufs=target, cache_bytes=cache_mb * 1024 * 1024,
        keep_s=keep_s, ytdlp=env("NEITH_MEDIA_YTDLP", "yt-dlp") or "yt-dlp",
        ytdlp_args=env("NEITH_MEDIA_YTDLP_ARGS").split())


def serve(args):
    os.umask(0o022)
    cfg = config_from_env(args)
    service = MediaService(cfg)
    server = MediaServer(cfg, service)

    def stop(_signum, _frame):
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    log(action="start", socket=cfg.socket, sources=cfg.sources, target_lufs=cfg.target_lufs,
        cache_mb=cfg.cache_bytes // (1024 * 1024))
    try:
        server.serve_forever()
    finally:
        server.server_close()
        log(action="stop")
    return 0


def client(path, req, timeout):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(timeout)
        sock.connect(path)
        sock.sendall(json.dumps(req, ensure_ascii=False).encode("utf-8") + b"\n")
        buf = b""
        while not buf.endswith(b"\n"):
            chunk = sock.recv(65536)
            if not chunk:
                break
            buf += chunk
    return json.loads(buf.decode("utf-8"))


def parse_start(v):
    return "auto" if v == "auto" else float(v)


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = p.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("serve")
    s.add_argument("--socket", default=None)
    s.add_argument("--media", default=None)
    s.add_argument("--socket-uid", type=int, default=None)
    s.add_argument("--socket-gid", type=int, default=None)
    c = sub.add_parser("clip")
    c.add_argument("--socket", required=True)
    c.add_argument("--query", default=None)
    c.add_argument("--ref", default=None)
    c.add_argument("--seconds", type=int, default=DEFAULT_SECONDS)
    c.add_argument("--start", type=parse_start, default="auto")
    c.add_argument("--source", default="any")
    c.add_argument("--timeout-ms", type=int, default=DEFAULT_TIMEOUT_MS)
    q = sub.add_parser("search")
    q.add_argument("--socket", required=True)
    q.add_argument("--query", required=True)
    q.add_argument("--source", default="any")
    q.add_argument("--n", type=int, default=5)
    h = sub.add_parser("health")
    h.add_argument("--socket", required=True)
    r = sub.add_parser("render", help="render one clip from a local file, no socket")
    r.add_argument("--in", dest="src", required=True)
    r.add_argument("--out", required=True)
    r.add_argument("--start", type=parse_start, default="auto")
    r.add_argument("--seconds", type=int, default=DEFAULT_SECONDS)
    r.add_argument("--target-lufs", type=float, default=DEFAULT_TARGET_LUFS)
    args = p.parse_args(argv)

    if args.cmd == "serve":
        return serve(args)
    if args.cmd == "clip":
        req = {"op": "clip", "seconds": args.seconds, "start": args.start,
               "source": args.source, "timeout_ms": args.timeout_ms}
        if args.query:
            req["query"] = args.query
        if args.ref:
            req["ref"] = args.ref
        print(json.dumps(client(args.socket, req, args.timeout_ms / 1000 + 5),
                         ensure_ascii=False))
        return 0
    if args.cmd == "search":
        print(json.dumps(client(args.socket, {"op": "search", "query": args.query,
                                              "source": args.source, "n": args.n}, 200),
                         ensure_ascii=False))
        return 0
    if args.cmd == "health":
        print(json.dumps(client(args.socket, {"op": "health"}, 30)))
        return 0
    if args.cmd == "render":
        tools = Tools()
        deadline = time.monotonic() + 300
        start = args.start
        if start == "auto":
            blocks, _ = decode_envelope(tools, args.src, deadline)
            start = pick_start(blocks, args.seconds)
        ms = render_clip(tools, args.src, args.out, start, args.seconds, args.target_lufs,
                         deadline)
        print(json.dumps({"start_ms": int(start * 1000), "duration_ms": ms}))
        return 0
    return 2


if __name__ == "__main__":
    sys.exit(main())
