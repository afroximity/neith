#!/usr/bin/env python3
"""Neith speech-to-text service: transcribes owner phone recordings for the core over a Unix
socket (ADR 012, spec docs/tasks/m4-batch2.md interface 3).

Protocol: one newline-delimited JSON request per connection.
  Transcribe: {"id", "path": "<relative to the recordings root>", "language": "tr",
               "timeout_ms": 60000}
           -> {"id", "ok", "text", "language", "audio_ms", "duration_ms", "engine", "model",
               "error": null | "not_found" | "invalid" | "timeout" | "engine_unavailable"
                        | "failed",
               "usage": {"cost_usd": null | n}}
  Health:     {"op": "health"} -> {"ok", "engine", "model", "device", "error"}

Engines (pluggable, chosen by NEITH_STT_ENGINE, fallback order NEITH_STT_FALLBACK):
  faster-whisper     local CTranslate2 Whisper; device auto|cuda|cpu; pinned models
                     (models.json) downloaded once into the model cache and verified by SHA-256.
  openai-compatible  any HTTP endpoint implementing POST <base_url>/audio/transcriptions
                     (multipart: file, model, language, response_format=json), cloud or
                     self-hosted.

Rules: the transcript is never logged; logs carry ids, durations, sizes, engines and error
codes only. One local transcription at a time. Recordings are opened read-only and only below
the recordings root (no absolute paths, no `..`, no symlink escapes).

Usage:
  neith-stt.py serve [--socket PATH] [--recordings DIR] (settings from NEITH_STT_* env)
  neith-stt.py fetch --model NAME [--models-dir DIR]       download + verify a pinned model
  neith-stt.py transcribe --socket PATH --path REL [--language tr] [--show-text]
  neith-stt.py health --socket PATH
  neith-stt.py bench --model NAME [--device D] [--compute-type T] FILE...
"""

import argparse
import hashlib
import json
import os
import re
import signal
import socket
import socketserver
import stat
import sys
import threading
import time
import urllib.error
import urllib.request
import uuid
import wave

HERE = os.path.dirname(os.path.abspath(__file__))

MAX_REQUEST_BYTES = 4 * 1024
MAX_AUDIO_BYTES = 64 * 1024 * 1024
MAX_RESPONSE_TEXT_CHARS = 20_000
MIN_TIMEOUT_MS = 1000
MAX_TIMEOUT_MS = 600_000
DEFAULT_TIMEOUT_MS = 60_000
REQUEST_READ_TIMEOUT_S = 5.0
LOAD_WAIT_S = 20.0
HTTP_MAX_RESPONSE_BYTES = 1024 * 1024

ERRORS = ("not_found", "invalid", "timeout", "engine_unavailable", "failed")
ENGINE_NAMES = ("faster-whisper", "openai-compatible")
REQUEST_ID = re.compile(r"^[A-Za-z0-9._:-]{1,128}$")
LANGUAGE = re.compile(r"^[a-z]{2,3}$")
REQUEST_KEYS = {"id", "path", "language", "timeout_ms"}

# Model chosen when NEITH_STT_MODEL=auto: the larger model only where a GPU makes it fast.
AUTO_MODEL = {"cuda": "large-v3-turbo", "cpu": "small"}
# Compute types tried in order for device=cuda/cpu when NEITH_STT_COMPUTE_TYPE=auto; the first
# one CTranslate2 reports as supported wins. Pascal GPUs (GTX 10xx) have no efficient float16,
# so they end at int8 (measured fastest there, ADR 012).
AUTO_COMPUTE = {"cuda": ("int8_float16", "int8", "float32"), "cpu": ("int8", "float32")}


def log(**fields):
    """One JSON line on stderr. Callers pass metadata only, never transcript text."""
    fields = {"ts": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), **fields}
    print(json.dumps(fields, ensure_ascii=True), file=sys.stderr, flush=True)


class EngineError(Exception):
    """Engine-side failure; args[0] is one of ERRORS."""

    @property
    def code(self):
        return self.args[0]


class Invalid(Exception):
    """Request rejected before any engine is asked; args[0] is the error code."""


# ---------------------------------------------------------------------------------------------
# Pinned model cache


def load_manifest(path=None):
    with open(path or os.path.join(HERE, "models.json"), encoding="utf-8") as f:
        data = json.load(f)
    return {k: v for k, v in data.items() if not k.startswith("_")}


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def model_dir(models_dir, name, entry):
    return os.path.join(models_dir, name, entry["revision"])


def model_ready(models_dir, name, entry):
    """True when every pinned file is present with the right size and was verified once
    (marker file written after the SHA-256 check)."""
    d = model_dir(models_dir, name, entry)
    marker = os.path.join(d, ".verified")
    try:
        with open(marker, encoding="utf-8") as f:
            if f.read().strip() != manifest_digest(entry):
                return False
        return all(os.path.getsize(os.path.join(d, fn)) == meta["size"]
                   for fn, meta in entry["files"].items())
    except OSError:
        return False


def manifest_digest(entry):
    return hashlib.sha256(json.dumps(entry, sort_keys=True).encode()).hexdigest()


def fetch_model(models_dir, name, manifest, hub="https://huggingface.co", timeout=60,
                progress=None):
    """Downloads a pinned model into <models_dir>/<name>/<revision>/, verifying size and
    SHA-256 of every file. Existing verified files are kept. Returns the directory."""
    if name not in manifest:
        raise ValueError(f"model {name!r} is not pinned in models.json")
    entry = manifest[name]
    d = model_dir(models_dir, name, entry)
    if model_ready(models_dir, name, entry):
        return d
    os.makedirs(d, exist_ok=True)
    for fn, meta in sorted(entry["files"].items()):
        dest = os.path.join(d, fn)
        if (os.path.exists(dest) and os.path.getsize(dest) == meta["size"]
                and sha256_file(dest) == meta["sha256"]):
            continue
        url = f"{hub.rstrip('/')}/{entry['repo']}/resolve/{entry['revision']}/{fn}"
        tmp = dest + ".part"
        h = hashlib.sha256()
        size = 0
        req = urllib.request.Request(url, headers={"User-Agent": "neith-stt"})
        with urllib.request.urlopen(req, timeout=timeout) as resp, open(tmp, "wb") as out:
            while True:
                chunk = resp.read(1 << 20)
                if not chunk:
                    break
                size += len(chunk)
                if size > meta["size"]:
                    break
                h.update(chunk)
                out.write(chunk)
        if size != meta["size"] or h.hexdigest() != meta["sha256"]:
            os.unlink(tmp)
            raise ValueError(f"checksum mismatch for {name}/{fn}")
        os.replace(tmp, dest)
        if progress:
            progress(fn, size)
    with open(os.path.join(d, ".verified"), "w", encoding="utf-8") as f:
        f.write(manifest_digest(entry) + "\n")
    return d


# ---------------------------------------------------------------------------------------------
# Engines


class FasterWhisperEngine:
    """Local Whisper through faster-whisper/CTranslate2. The model loads in the background at
    start; requests wait up to LOAD_WAIT_S for it, then get engine_unavailable."""

    name = "faster-whisper"

    def __init__(self, cfg, whisper_factory=None):
        self.cfg = cfg
        self.model = None
        self.model_name = cfg.model if cfg.model != "auto" else None
        self.device = None
        self.compute_type = None
        self.load_error = None
        self.loaded = threading.Event()
        self.lock = threading.Lock()
        self._factory = whisper_factory

    def describe(self):
        return {"model": self.model_name or self.cfg.model, "device": self.device}

    def start(self):
        threading.Thread(target=self._load, name="stt-load", daemon=True).start()

    def _load(self):
        started = time.monotonic()
        try:
            import ctranslate2  # noqa: deferred so the protocol code runs without it
            cuda = ctranslate2.get_cuda_device_count() > 0
            devices = {"auto": ["cuda", "cpu"] if cuda else ["cpu"], "cuda": ["cuda"],
                       "cpu": ["cpu"]}[self.cfg.device]
            last = None
            for device in devices:
                try:
                    self._load_on(device, ctranslate2)
                    break
                except Exception as err:  # noqa: try the next device
                    last = err
                    log(action="model_load_failed", device=device, error=type(err).__name__,
                        detail=str(err)[:200])
            else:
                raise last or RuntimeError("no device")
            log(action="model_loaded", engine=self.name, model=self.model_name,
                device=self.device, compute_type=self.compute_type,
                load_ms=int((time.monotonic() - started) * 1000))
        except Exception as err:  # noqa: reported through health and engine_unavailable
            self.load_error = type(err).__name__
            log(action="model_unavailable", engine=self.name, error=self.load_error,
                detail=str(err)[:200])
        finally:
            self.loaded.set()

    def _load_on(self, device, ctranslate2):
        name = self.cfg.model if self.cfg.model != "auto" else AUTO_MODEL[device]
        if self.cfg.model_path:
            path = self.cfg.model_path
        else:
            manifest = load_manifest(self.cfg.manifest)
            entry = manifest.get(name)
            if entry is None:
                raise ValueError(f"model {name!r} is not pinned")
            if not model_ready(self.cfg.models_dir, name, entry):
                if not self.cfg.download:
                    raise FileNotFoundError(f"model {name} not in cache and download disabled")
                log(action="model_download", model=name, revision=entry["revision"])
                fetch_model(self.cfg.models_dir, name, manifest, hub=self.cfg.hub,
                            progress=lambda fn, n: log(action="model_file", file=fn, bytes=n))
            path = model_dir(self.cfg.models_dir, name, entry)
        compute = self.cfg.compute_type
        if compute == "auto":
            supported = ctranslate2.get_supported_compute_types(device)
            compute = next(c for c in AUTO_COMPUTE[device] if c in supported)
        factory = self._factory
        if factory is None:
            from faster_whisper import WhisperModel
            factory = WhisperModel
        self.model = factory(path, device=device, compute_type=compute,
                             cpu_threads=self.cfg.cpu_threads)
        self.model_name, self.device, self.compute_type = name, device, compute

    def available(self):
        if self.model is not None:
            return True, None
        if not self.loaded.is_set():
            return False, "loading"
        return False, "model_unavailable"

    def transcribe(self, path, language, deadline):
        self.loaded.wait(max(0.0, min(LOAD_WAIT_S, deadline - time.monotonic())))
        if self.model is None:
            raise EngineError("engine_unavailable")
        remaining = deadline - time.monotonic()
        if remaining <= 0 or not self.lock.acquire(timeout=remaining):
            raise EngineError("timeout")
        result = {}
        done = threading.Event()
        model, cfg = self.model, self.cfg

        def work():
            try:
                segments, info = model.transcribe(
                    path, language=language, beam_size=cfg.beam_size,
                    vad_filter=cfg.vad, condition_on_previous_text=False)
                result["text"] = "".join(s.text for s in segments).strip()
                result["language"] = info.language
            except Exception as err:  # noqa: reported as failed
                result["error"] = type(err).__name__
            finally:
                self.lock.release()
                done.set()

        threading.Thread(target=work, name="stt-work", daemon=True).start()
        # A timed-out transcription keeps the engine until it finishes; later requests wait
        # for the lock within their own deadline.
        if not done.wait(max(0.0, deadline - time.monotonic())):
            raise EngineError("timeout")
        if "error" in result:
            log(action="engine_error", engine=self.name, error=result["error"])
            raise EngineError("failed")
        return {"text": result["text"], "language": result["language"], "cost_usd": None}


class OpenAICompatibleEngine:
    """HTTP transcription endpoint with the widely implemented `audio/transcriptions` shape.
    Works for hosted providers and self-hosted servers alike; nothing vendor specific."""

    name = "openai-compatible"

    def __init__(self, cfg, opener=None):
        self.cfg = cfg
        self.model_name = cfg.http_model
        self.device = "remote"
        self._open = opener or urllib.request.urlopen

    def describe(self):
        return {"model": self.model_name, "device": self.device}

    def start(self):
        pass

    def available(self):
        if not self.cfg.http_base_url or not self.cfg.http_model:
            return False, "not_configured"
        return True, None

    def _api_key(self):
        return os.environ.get(self.cfg.http_api_key_env or "", "")

    def transcribe(self, path, language, deadline):
        if not self.available()[0]:
            raise EngineError("engine_unavailable")
        with open(path, "rb") as f:
            audio = f.read()
        fields = [("model", self.cfg.http_model), ("response_format", "json")]
        if language:
            fields.append(("language", language))
        boundary = "neith-" + uuid.uuid4().hex
        body = bytearray()
        for key, value in fields:
            body += (f"--{boundary}\r\nContent-Disposition: form-data; name=\"{key}\"\r\n\r\n"
                     f"{value}\r\n").encode()
        body += (f"--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; "
                 f"filename=\"{os.path.basename(path)}\"\r\nContent-Type: audio/wav\r\n\r\n"
                 ).encode()
        body += audio + f"\r\n--{boundary}--\r\n".encode()
        headers = {"Content-Type": f"multipart/form-data; boundary={boundary}",
                   "User-Agent": "neith-stt", "Accept": "application/json"}
        key = self._api_key()
        if key:
            headers["Authorization"] = f"Bearer {key}"
        url = self.cfg.http_base_url.rstrip("/") + "/audio/transcriptions"
        req = urllib.request.Request(url, data=bytes(body), headers=headers, method="POST")
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise EngineError("timeout")
        try:
            with self._open(req, timeout=remaining) as resp:
                raw = resp.read(HTTP_MAX_RESPONSE_BYTES + 1)
        except urllib.error.HTTPError as err:
            status = err.code
            log(action="engine_error", engine=self.name, http_status=status)
            if status in (401, 403, 404, 408, 429) or status >= 500:
                raise EngineError("engine_unavailable") from None
            raise EngineError("failed") from None
        except (TimeoutError, socket.timeout):
            raise EngineError("timeout") from None
        except (urllib.error.URLError, OSError) as err:
            reason = getattr(err, "reason", err)
            if isinstance(reason, (TimeoutError, socket.timeout)):
                raise EngineError("timeout") from None
            log(action="engine_error", engine=self.name, error=type(reason).__name__)
            raise EngineError("engine_unavailable") from None
        try:
            if len(raw) > HTTP_MAX_RESPONSE_BYTES:
                raise ValueError("response too large")
            data = json.loads(raw.decode("utf-8"))
            text = data["text"]
            if not isinstance(text, str):
                raise ValueError("text")
        except (ValueError, KeyError, TypeError, UnicodeDecodeError):
            log(action="engine_error", engine=self.name, error="bad_response")
            raise EngineError("failed") from None
        detected = data.get("language") if isinstance(data.get("language"), str) else None
        return {"text": text.strip(), "language": normalize_language(detected) or language,
                "cost_usd": None}


# Some endpoints answer with language names (verbose formats); map the common ones back.
LANGUAGE_NAMES = {"turkish": "tr", "english": "en", "german": "de", "french": "fr"}


def normalize_language(value):
    if not value:
        return None
    value = value.strip().lower()
    if LANGUAGE.match(value):
        return value
    return LANGUAGE_NAMES.get(value)


def make_engine(name, cfg):
    if name == "faster-whisper":
        return FasterWhisperEngine(cfg)
    if name == "openai-compatible":
        return OpenAICompatibleEngine(cfg)
    raise ValueError(f"unknown engine {name!r}")


# ---------------------------------------------------------------------------------------------
# Requests


def parse_request(raw):
    try:
        req = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        raise Invalid("invalid") from None
    if not isinstance(req, dict):
        raise Invalid("invalid")
    return req


def validate(req, default_language):
    """Returns (id, path, language or None for detection, timeout_ms) or raises Invalid."""
    if set(req) - REQUEST_KEYS:
        raise Invalid("invalid")
    req_id = req.get("id")
    if not isinstance(req_id, str) or not REQUEST_ID.match(req_id):
        raise Invalid("invalid")
    path = req.get("path")
    if (not isinstance(path, str) or not path or len(path) > 512 or "\x00" in path
            or path.startswith("/") or "\\" in path or not path.lower().endswith(".wav")):
        raise Invalid("invalid")
    parts = path.split("/")
    if any(p in ("", ".", "..") for p in parts):
        raise Invalid("invalid")
    language = req.get("language", default_language)
    if language in (None, "auto"):
        language = None
    elif not isinstance(language, str) or not LANGUAGE.match(language):
        raise Invalid("invalid")
    timeout_ms = req.get("timeout_ms", DEFAULT_TIMEOUT_MS)
    if timeout_ms is None:
        timeout_ms = DEFAULT_TIMEOUT_MS
    if (isinstance(timeout_ms, bool) or not isinstance(timeout_ms, int)
            or not MIN_TIMEOUT_MS <= timeout_ms <= MAX_TIMEOUT_MS):
        raise Invalid("invalid")
    return req_id, path, language, timeout_ms


def resolve_recording(root, rel):
    """Absolute path of a recording strictly below root (symlinks resolved), or raises."""
    root_real = os.path.realpath(root)
    candidate = os.path.realpath(os.path.join(root_real, rel))
    if os.path.commonpath([root_real, candidate]) != root_real or candidate == root_real:
        raise Invalid("invalid")
    try:
        st = os.stat(candidate)
    except FileNotFoundError:
        raise Invalid("not_found") from None
    except OSError:
        raise Invalid("invalid") from None
    if not stat.S_ISREG(st.st_mode):
        raise Invalid("invalid")
    if st.st_size > MAX_AUDIO_BYTES:
        raise Invalid("invalid")
    return candidate


def wav_ms(path):
    """Audio length in ms; raises Invalid for anything that is not a readable PCM WAV."""
    try:
        with wave.open(path, "rb") as w:
            rate, frames = w.getframerate(), w.getnframes()
            if rate <= 0 or w.getnchannels() not in (1, 2) or w.getsampwidth() not in (1, 2, 3, 4):
                raise Invalid("invalid")
            return int(frames * 1000 / rate)
    except (wave.Error, EOFError, OSError):
        raise Invalid("invalid") from None


def response(req_id, ok=False, text="", language=None, audio_ms=0, duration_ms=0, engine=None,
             model=None, error=None, cost_usd=None):
    return {"id": req_id, "ok": ok, "text": text, "language": language, "audio_ms": audio_ms,
            "duration_ms": duration_ms, "engine": engine, "model": model, "error": error,
            "usage": {"cost_usd": cost_usd}}


# ---------------------------------------------------------------------------------------------
# Server


class Handler(socketserver.StreamRequestHandler):
    def handle(self):
        server = self.server
        self.connection.settimeout(REQUEST_READ_TIMEOUT_S)
        received = time.monotonic()
        try:
            raw = self.rfile.readline(MAX_REQUEST_BYTES + 1)
        except OSError:
            log(action="rejected", reason="read_failed")
            return
        req_id = None
        try:
            if len(raw) > MAX_REQUEST_BYTES or not raw.endswith(b"\n"):
                raise Invalid("invalid")
            req = parse_request(raw[:-1])
            if req.get("op") == "health" and set(req) <= {"op", "id"}:
                self.reply(server.health())
                return
            if isinstance(req.get("id"), str) and REQUEST_ID.match(req["id"]):
                req_id = req["id"]
            req_id, rel, language, timeout_ms = validate(req, server.cfg.language)
        except Invalid as err:
            log(action="transcribe", id=req_id, ok=False, error=err.args[0])
            self.reply(response(req_id, error=err.args[0]))
            return
        self.reply(server.transcribe(req_id, rel, language, timeout_ms, received))

    def reply(self, resp):
        try:
            self.connection.settimeout(REQUEST_READ_TIMEOUT_S)
            self.wfile.write(json.dumps(resp, ensure_ascii=False).encode("utf-8") + b"\n")
            self.wfile.flush()
        except OSError:
            log(action="reply_failed", id=resp.get("id"))


class SttServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True

    def __init__(self, cfg, engines):
        self.cfg = cfg
        self.engines = engines  # ordered: primary first, then the fallbacks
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

    def health(self):
        primary = self.engines[0]
        ok, err = primary.available()
        engine, desc = primary.name, primary.describe()
        if not ok:
            for fallback in self.engines[1:]:
                if fallback.available()[0]:
                    ok, err = True, f"primary_{err}"
                    break
        return {"ok": ok, "engine": engine, "model": desc["model"], "device": desc["device"],
                "error": err}

    def transcribe(self, req_id, rel, language, timeout_ms, received):
        deadline = received + timeout_ms / 1000
        base = {"id": req_id, "path_chars": len(rel), "language": language or "auto"}
        try:
            path = resolve_recording(self.cfg.recordings, rel)
            audio_ms = wav_ms(path)
        except Invalid as err:
            log(action="transcribe", **base, ok=False, error=err.args[0])
            return response(req_id, error=err.args[0])
        if audio_ms == 0:
            primary = self.engines[0]
            log(action="transcribe", **base, ok=True, audio_ms=0, duration_ms=0, chars=0,
                engine=primary.name)
            return response(req_id, ok=True, language=language, engine=primary.name,
                            model=primary.describe()["model"])
        error, engine = "engine_unavailable", self.engines[0]
        for engine in self.engines:
            if time.monotonic() >= deadline:
                error = "timeout"
                break
            started = time.monotonic()
            try:
                result = engine.transcribe(path, language, deadline)
            except EngineError as err:
                error = err.code
                log(action="engine_attempt", id=req_id, engine=engine.name, error=error,
                    ms=int((time.monotonic() - started) * 1000))
                if error == "timeout":
                    break
                continue
            text = result["text"][:MAX_RESPONSE_TEXT_CHARS]
            cost = result.get("cost_usd")
            if cost is None and engine.name == "openai-compatible" and self.cfg.usd_per_min:
                cost = round(audio_ms / 60000 * self.cfg.usd_per_min, 6)
            duration_ms = int((time.monotonic() - received) * 1000)
            log(action="transcribe", **base, ok=True, audio_ms=audio_ms,
                duration_ms=duration_ms, chars=len(text), engine=engine.name,
                model=engine.describe()["model"], detected=result.get("language"))
            return response(req_id, ok=True, text=text, language=result.get("language"),
                            audio_ms=audio_ms, duration_ms=duration_ms, engine=engine.name,
                            model=engine.describe()["model"], cost_usd=cost)
        duration_ms = int((time.monotonic() - received) * 1000)
        log(action="transcribe", **base, ok=False, error=error, audio_ms=audio_ms,
            duration_ms=duration_ms, engine=engine.name)
        return response(req_id, audio_ms=audio_ms, duration_ms=duration_ms, engine=engine.name,
                        model=engine.describe()["model"], error=error)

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
    def num(name, default, kind=int):
        raw = env(name)
        return kind(raw) if raw else default

    engine = env("NEITH_STT_ENGINE", "faster-whisper")
    fallback = [e for e in env("NEITH_STT_FALLBACK").replace(" ", "").split(",") if e]
    cfg = argparse.Namespace(
        socket=os.path.abspath(args.socket or env("NEITH_STT_SOCKET", "/run/neith/stt.sock")),
        recordings=args.recordings or env("NEITH_STT_RECORDINGS", "/recordings"),
        socket_uid=args.socket_uid, socket_gid=args.socket_gid,
        engines=[engine] + [e for e in fallback if e != engine],
        language=env("NEITH_STT_LANGUAGE", "tr") or "tr",
        # faster-whisper
        device=env("NEITH_STT_DEVICE", "auto") or "auto",
        model=env("NEITH_STT_MODEL", "auto") or "auto",
        model_path=env("NEITH_STT_MODEL_PATH") or None,
        compute_type=env("NEITH_STT_COMPUTE_TYPE", "auto") or "auto",
        models_dir=env("NEITH_STT_MODELS_DIR", "/models"),
        manifest=env("NEITH_STT_MANIFEST") or None,
        download=env("NEITH_STT_DOWNLOAD", "1") != "0",
        hub=env("NEITH_STT_MODEL_HUB", "https://huggingface.co"),
        cpu_threads=num("NEITH_STT_CPU_THREADS", 0),
        beam_size=num("NEITH_STT_BEAM_SIZE", 5),
        vad=env("NEITH_STT_VAD", "1") != "0",
        # openai-compatible
        http_base_url=env("NEITH_STT_BASE_URL") or None,
        http_model=env("NEITH_STT_HTTP_MODEL") or None,
        http_api_key_env=env("NEITH_STT_API_KEY_ENV", "NEITH_STT_API_KEY"),
        usd_per_min=num("NEITH_STT_USD_PER_MIN", None, float),
    )
    for name in cfg.engines:
        if name not in ENGINE_NAMES:
            raise SystemExit(f"unknown STT engine {name!r} (known: {', '.join(ENGINE_NAMES)})")
    if cfg.device not in ("auto", "cuda", "cpu"):
        raise SystemExit("NEITH_STT_DEVICE must be auto, cuda or cpu")
    return cfg


def serve(args):
    cfg = config_from_env(args)
    engines = [make_engine(name, cfg) for name in cfg.engines]
    server = SttServer(cfg, engines)

    def stop(_signum, _frame):
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    for engine in engines:
        engine.start()
    log(action="start", socket=cfg.socket, engines=cfg.engines, device=cfg.device,
        model=cfg.model, language=cfg.language)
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


def bench(args):
    """Load one model and time each file twice (first run includes warm-up)."""
    import ctranslate2
    from faster_whisper import WhisperModel
    manifest = load_manifest()
    device = args.device
    if device == "auto":
        device = "cuda" if ctranslate2.get_cuda_device_count() > 0 else "cpu"
    name = args.model if args.model != "auto" else AUTO_MODEL[device]
    path = args.model_path or fetch_model(args.models_dir, name, manifest)
    compute = args.compute_type
    if compute == "auto":
        supported = ctranslate2.get_supported_compute_types(device)
        compute = next(c for c in AUTO_COMPUTE[device] if c in supported)
    t = time.monotonic()
    model = WhisperModel(path, device=device, compute_type=compute,
                         cpu_threads=args.cpu_threads)
    report = {"model": name, "device": device, "compute_type": compute,
              "load_ms": int((time.monotonic() - t) * 1000), "runs": []}
    for f in args.files:
        for attempt in range(2):
            t = time.monotonic()
            segments, info = model.transcribe(f, language=args.language, beam_size=5,
                                              vad_filter=True, condition_on_previous_text=False)
            text = "".join(s.text for s in segments).strip()
            report["runs"].append({"file": os.path.basename(f), "attempt": attempt,
                                   "audio_ms": wav_ms(f),
                                   "ms": int((time.monotonic() - t) * 1000),
                                   **({"text": text} if args.show_text else {})})
    print(json.dumps(report, ensure_ascii=False, indent=1))
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)

    s = sub.add_parser("serve", help="run the daemon (settings from NEITH_STT_* env)")
    s.add_argument("--socket", default=None)
    s.add_argument("--recordings", default=None)
    s.add_argument("--socket-uid", type=int, default=None)
    s.add_argument("--socket-gid", type=int, default=None)

    f = sub.add_parser("fetch", help="download and verify a pinned model")
    f.add_argument("--model", required=True)
    f.add_argument("--models-dir", default=env("NEITH_STT_MODELS_DIR", "/models"))
    f.add_argument("--hub", default=env("NEITH_STT_MODEL_HUB", "https://huggingface.co"))

    t = sub.add_parser("transcribe", help="send one request (owner smoke test)")
    t.add_argument("--socket", required=True)
    t.add_argument("--path", required=True, help="relative to the recordings root")
    t.add_argument("--language", default="tr")
    t.add_argument("--timeout-ms", type=int, default=DEFAULT_TIMEOUT_MS)
    t.add_argument("--show-text", action="store_true", help="print the transcript")

    h = sub.add_parser("health", help="query engine, model and device")
    h.add_argument("--socket", required=True)

    b = sub.add_parser("bench", help="latency of a local model on WAV files")
    b.add_argument("--model", default="auto")
    b.add_argument("--model-path", default=None)
    b.add_argument("--models-dir", default=env("NEITH_STT_MODELS_DIR", "/models"))
    b.add_argument("--device", default="auto", choices=("auto", "cuda", "cpu"))
    b.add_argument("--compute-type", default="auto")
    b.add_argument("--cpu-threads", type=int, default=0)
    b.add_argument("--language", default="tr")
    b.add_argument("--show-text", action="store_true")
    b.add_argument("files", nargs="+")

    args = parser.parse_args(argv)
    if args.command == "serve":
        return serve(args)
    if args.command == "fetch":
        d = fetch_model(args.models_dir, args.model, load_manifest(), hub=args.hub,
                        progress=lambda fn, n: print(f"{fn}: {n} bytes verified"))
        print(d)
        return 0
    if args.command == "bench":
        return bench(args)
    if args.command == "transcribe":
        req = {"id": str(uuid.uuid4()), "path": args.path, "language": args.language,
               "timeout_ms": args.timeout_ms}
        resp = client(args.socket, req, args.timeout_ms / 1000 + 5)
        if not args.show_text:
            resp["text"] = f"<{len(resp.get('text') or '')} chars hidden; --show-text>"
        print(json.dumps(resp, ensure_ascii=False))
        return 0 if resp.get("ok") else 1
    print(json.dumps(client(args.socket, {"op": "health"}, 10)))
    return 0


if __name__ == "__main__":
    sys.exit(main())
