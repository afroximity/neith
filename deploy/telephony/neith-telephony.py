#!/usr/bin/env python3
"""Neith telephony daemon: renders a message to telephone audio and places one outbound call
through Asterisk (AMI) per request, records what the owner says on inbound calls to the Neith
extension, and answers over a Unix socket (ADR 009, ADR 011; specs docs/tasks/m4-batch1.md and
docs/tasks/m4-batch2.md).

Protocol: one newline-delimited JSON request per connection.
  Call:   {"id", "delivery_id", "endpoint", "caller_id", "text", "preset", "pre_silence_ms",
           "ring_timeout_s", "max_call_s", "atmosphere"?, "engine"?}
       -> {"id", "outcome", "ring_ms", "talk_ms", "audio_sha256", "audio_ms", "engine",
           "atmosphere", "error"}
          outcome: answered | no_answer | busy | rejected | failed | unavailable | invalid
  Health: {"op": "health"}
       -> {"ok", "registered": {"ht802-1": bool, "lab-1": bool, ...}, "engine", "engines",
           "inbound", "error"}
  Inbox:  {"op": "inbox"} -> {"ok": true, "items": [<recording meta>, ...]}  (oldest first, <= 20)
  Ack:    {"op": "ack", "id": "<recording id>"} -> {"ok": true}

Inbound (extension 700): the dialplan answers, plays the atmosphere intro and a line-hiss bed,
records the caller (MixMonitor, receive direction only) and announces the call with the AMI
UserEvent NeithInbound. The daemon follows the call over a persistent AMI connection: DTMF
digits are collected without interrupting the recording, `#` or the length limit end the call,
and the finished recording is moved to the recordings store with its metadata. Nothing is ever
spoken back on that call.

Rules: Python 3 standard library only. The message text is never logged or sent to Asterisk
(only the rendered file name is). One call at a time; a request waits for the line only as
long as its own deadline allows (ring_timeout_s + max_call_s + 10 s from receipt).

Usage:
  neith-telephony.py serve --socket PATH --endpoints ht802-1,lab-1 [options]
  neith-telephony.py render --preset robot-1 --text "..." --out FILE [--atmosphere line --seed S]
  neith-telephony.py render-inbound --atmosphere line --out-dir DIR
  neith-telephony.py call --socket PATH --endpoint lab-1 --text "..." [options]
  neith-telephony.py health|inbox --socket PATH
  neith-telephony.py ack --socket PATH --id ID
"""

import argparse
import array
import glob
import hashlib
import json
import math
import os
import re
import secrets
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
import urllib.error
import urllib.request
import uuid
import wave

MAX_REQUEST_BYTES = 16 * 1024
MAX_TEXT_CHARS = 1000
REQUEST_READ_TIMEOUT_S = 5.0
DEADLINE_SLACK_S = 10
SOUND_MAX_AGE_S = 24 * 3600
RENDER_TIMEOUT_S = 60
AMI_CONNECT_TIMEOUT_S = 5.0
HANGUP_GRACE_S = 5.0

KNOWN_ENDPOINTS = ("ht802-1", "lab-1")
OUTCOMES = ("answered", "no_answer", "busy", "rejected", "failed", "unavailable", "invalid")
REQUEST_ID = re.compile(r"^[A-Za-z0-9-]{1,64}$")
ENDPOINT = re.compile(r"^[a-z0-9-]{1,32}$")
CALLER_ID = re.compile(r"^[A-Za-z0-9 ._-]{1,32}$")
REQUEST_KEYS = {"id", "delivery_id", "endpoint", "caller_id", "text", "preset",
                "pre_silence_ms", "ring_timeout_s", "max_call_s", "atmosphere", "engine"}
DEFAULTS = {"caller_id": "NEITH", "pre_silence_ms": 1200, "ring_timeout_s": 30,
            "max_call_s": 90, "atmosphere": "line", "engine": None}

# Text-to-speech engines, best first. A request (or NEITH_TTS_ENGINE) picks where to start;
# an engine that is not configured or fails hands over to the next one down the chain, and
# the response reports the engine actually used. `elevenlabs` is the cloud option (hosts
# without a GPU or without Piper); piper and espeak are local.
TTS_CHAIN = ("elevenlabs", "piper", "espeak")
ELEVENLABS_DEFAULT_URL = "https://api.elevenlabs.io"
ELEVENLABS_DEFAULT_MODEL = "eleven_multilingual_v2"
ELEVENLABS_RATE = 16000
ELEVENLABS_MAX_BYTES = 64 * 1024 * 1024
VOICE_ID = re.compile(r"^[A-Za-z0-9]{1,64}$")

# Inbound recordings.
RECORDING_ID = re.compile(r"^[A-Za-z0-9-]{1,64}$")
UNIQUEID = re.compile(r"^[0-9]{1,20}\.[0-9]{1,10}$")
INBOX_LIMIT = 20
INBOUND_DEFAULT_MAX_S = 180
SPEECH_RMS = 0.016          # about -36 dBFS per 20 ms frame counts as speech energy
EMPTY_SPEECH_MS = 500       # less speech energy than this: stored, flagged "empty"
DTMF_DIGITS = set("0123456789*#ABCD")
SWEEP_INTERVAL_S = 0.5
DONE_GRACE_S = 10.0         # recording without MixMonitor's done marker, after hangup
ORPHAN_AGE_S = 3600.0       # untracked recording without done marker: import after this
RANGES = {"pre_silence_ms": (0, 5000), "ring_timeout_s": (5, 120), "max_call_s": (5, 600)}

# Robot presets: sox effects applied at the engine's sample rate, before the common telephone
# tail (band limit 300-3400 Hz, 8 kHz mono, normalize to -3 dBFS, leading silence). The owner
# picks the default by ear from deploy/telephony/samples/.
PRESETS = {
    "plain": [],
    "robot-1": ["tremolo", "40", "60", "overdrive", "4"],
    "robot-2": ["echo", "0.8", "0.7", "6", "0.45", "overdrive", "8", "tremolo", "30", "35"],
    "robot-3": ["pitch", "-180", "echo", "0.8", "0.88", "12", "0.4", "tremolo", "55", "50"],
}

# Asterisk OriginateResponse Reason (AST_CONTROL_*) -> outcome.
REASONS = {4: "answered", 3: "no_answer", 0: "no_answer", 5: "busy", 8: "rejected",
           1: "failed"}
# Q.850 hangup cause -> outcome, used only if no OriginateResponse arrives.
CAUSES = {17: "busy", 18: "no_answer", 19: "no_answer", 21: "rejected", 34: "rejected"}


def log(**fields):
    """One JSON line on stderr. Callers pass metadata only, never message text."""
    fields = {"ts": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), **fields}
    print(json.dumps(fields, ensure_ascii=True), file=sys.stderr, flush=True)


# ---------------------------------------------------------------------------------------------
# Request validation


class Invalid(Exception):
    """Request rejected before rendering; the message is a short code."""


def parse_request(raw):
    try:
        req = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        raise Invalid("malformed_request") from None
    if not isinstance(req, dict):
        raise Invalid("malformed_request")
    return req


def validate_call(req, endpoints):
    """Returns a normalized call request or raises Invalid(code)."""
    unknown = set(req) - REQUEST_KEYS
    if unknown:
        raise Invalid("unknown_fields")
    for key in ("id", "delivery_id"):
        if not isinstance(req.get(key), str) or not REQUEST_ID.match(req[key]):
            raise Invalid("bad_" + key)
    out = dict(DEFAULTS)
    out.update({k: v for k, v in req.items() if v is not None})
    if not isinstance(out.get("endpoint"), str) or not ENDPOINT.match(out["endpoint"]):
        raise Invalid("bad_endpoint")
    if out["endpoint"] not in endpoints:
        raise Invalid("unknown_endpoint")
    if not isinstance(out["caller_id"], str) or not CALLER_ID.match(out["caller_id"]):
        raise Invalid("bad_caller_id")
    if out.get("preset") not in PRESETS:
        raise Invalid("unknown_preset")
    if not isinstance(out["atmosphere"], str) or out["atmosphere"] not in ATMOSPHERES:
        raise Invalid("unknown_atmosphere")
    if out["engine"] is not None and out["engine"] not in TTS_CHAIN:
        raise Invalid("unknown_engine")
    text = out.get("text")
    if not isinstance(text, str):
        raise Invalid("bad_text")
    text = clean_text(text)
    if not text or len(text) > MAX_TEXT_CHARS:
        raise Invalid("bad_text")
    out["text"] = text
    for key, (low, high) in RANGES.items():
        value = out[key]
        if isinstance(value, bool) or not isinstance(value, int) or not low <= value <= high:
            raise Invalid("bad_" + key)
    return out


def clean_text(text):
    """One line of printable text: control characters become spaces, whitespace collapsed.
    Piper synthesizes per input line, so the message must be a single line."""
    chars = [" " if (ord(c) < 32 or 0x7F <= ord(c) <= 0x9F) else c for c in text]
    return " ".join("".join(chars).split())


def error_response(req_id, outcome, error, audio=None):
    return {"id": req_id, "outcome": outcome, "ring_ms": 0, "talk_ms": 0,
            "audio_sha256": audio["sha256"] if audio else None,
            "audio_ms": audio["ms"] if audio else 0,
            "engine": audio["engine"] if audio else None,
            "atmosphere": audio["atmosphere"] if audio else None, "error": error}


# ---------------------------------------------------------------------------------------------
# Audio pipeline: engine -> WAV -> sox (preset, band limit, 8 kHz mono 16-bit, -3 dBFS,
# leading silence). Same input, preset and pinned versions -> byte-identical output.


class Engines:
    """The TTS chain plus the sox post-processing. Piper and espeak-ng are local programs;
    the elevenlabs connector is an HTTPS call (key, voice and model from the environment)
    whose PCM output goes through the same sox chain as the local engines."""

    def __init__(self, piper=None, voice=None, espeak="espeak-ng", sox="sox", default="piper",
                 elevenlabs=None):
        self.piper = piper
        self.voice = voice
        self.espeak = espeak
        self.sox = sox
        self.default = default
        # {"api_key", "voice_id", "model", "base_url", "timeout_s", "language"} or None
        self.elevenlabs = elevenlabs

    def piper_available(self):
        return bool(self.piper and self.voice and os.access(self.piper, os.X_OK)
                    and os.path.isfile(self.voice))

    def elevenlabs_available(self):
        cfg = self.elevenlabs
        return bool(cfg and cfg.get("api_key") and cfg.get("voice_id"))

    def available(self, engine):
        if engine == "piper":
            return self.piper_available()
        if engine == "elevenlabs":
            return self.elevenlabs_available()
        return engine == "espeak"

    def chain(self, start=None):
        """Configured engines from `start` (default: self.default) down the chain."""
        start = start or self.default
        order = TTS_CHAIN[TTS_CHAIN.index(start):] if start in TTS_CHAIN else ("espeak",)
        return [e for e in order if self.available(e)]

    def primary(self):
        chain = self.chain()
        return chain[0] if chain else "espeak"

    def synthesize(self, engine, text, out_path):
        if engine == "elevenlabs":
            elevenlabs_synthesize(self.elevenlabs, text, out_path)
            return
        if engine == "piper":
            cmd = [self.piper, "--model", self.voice, "--noise_scale", "0", "--noise_w", "0",
                   "--quiet", "--output_file", out_path]
        else:
            cmd = [self.espeak, "-v", "tr", "-s", "140", "-p", "30", "-a", "180", "--stdin",
                   "-w", out_path]
        run_tool(cmd, input_bytes=(text + "\n").encode("utf-8"))

    def post_process(self, src, preset, pre_silence_ms, out_path):
        run_tool(sox_command(self.sox, src, out_path, preset, pre_silence_ms))


def elevenlabs_config_from_env(env=None):
    env = os.environ if env is None else env
    key = env.get("NEITH_ELEVENLABS_API_KEY", "")
    if not key:
        return None
    try:
        timeout = float(env.get("NEITH_ELEVENLABS_TIMEOUT_S", "30") or 30)
    except ValueError:
        timeout = 30.0
    return {"api_key": key, "voice_id": env.get("NEITH_ELEVENLABS_VOICE_ID", ""),
            "model": env.get("NEITH_ELEVENLABS_MODEL", "") or ELEVENLABS_DEFAULT_MODEL,
            "base_url": (env.get("NEITH_ELEVENLABS_BASE_URL", "")
                         or ELEVENLABS_DEFAULT_URL).rstrip("/"),
            "language": env.get("NEITH_ELEVENLABS_LANGUAGE", ""),
            "timeout_s": timeout}


def elevenlabs_synthesize(cfg, text, out_path):
    """POST /v1/text-to-speech/<voice>?output_format=pcm_16000 and wraps the raw 16-bit PCM
    in a WAV file. Errors become RenderError with a short reason (HTTP status or the exception
    type), never the key or the text."""
    if not cfg or not cfg.get("api_key") or not VOICE_ID.match(cfg.get("voice_id") or ""):
        raise RenderError("elevenlabs: not_configured")
    body = {"text": text, "model_id": cfg["model"]}
    if cfg.get("language"):
        body["language_code"] = cfg["language"]
    url = (f"{cfg['base_url']}/v1/text-to-speech/{cfg['voice_id']}"
           f"?output_format=pcm_{ELEVENLABS_RATE}")
    req = urllib.request.Request(url, data=json.dumps(body).encode("utf-8"), method="POST",
                                 headers={"xi-api-key": cfg["api_key"],
                                          "Content-Type": "application/json",
                                          "Accept": "audio/pcm"})
    try:
        with urllib.request.urlopen(req, timeout=cfg.get("timeout_s", 30)) as resp:
            data = resp.read(ELEVENLABS_MAX_BYTES + 1)
    except urllib.error.HTTPError as err:
        raise RenderError(f"elevenlabs: http {err.code}") from None
    except (urllib.error.URLError, OSError, ValueError) as err:
        raise RenderError(f"elevenlabs: {type(err).__name__}") from None
    if len(data) > ELEVENLABS_MAX_BYTES:
        raise RenderError("elevenlabs: response_too_large")
    if data[:4] == b"RIFF":
        with open(out_path, "wb") as f:
            f.write(data)
        return
    if len(data) < 2:
        raise RenderError("elevenlabs: empty_audio")
    with wave.open(out_path, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(ELEVENLABS_RATE)
        w.writeframes(data[:len(data) - len(data) % 2])


def sox_command(sox, src, out_path, preset, pre_silence_ms):
    """-R repeatable, -D no dither: both needed for byte-identical output."""
    return ([sox, "-R", "-D", "-V1", src, "-r", "8000", "-c", "1", "-b", "16", "-e", "signed",
             out_path] + PRESETS[preset]
            + ["sinc", "300-3400", "rate", "8000", "channels", "1", "norm", "-3",
               "pad", f"{pre_silence_ms / 1000:.3f}"])


def run_tool(cmd, input_bytes=None):
    try:
        proc = subprocess.run(cmd, input=input_bytes, stdout=subprocess.DEVNULL,
                              stderr=subprocess.PIPE, timeout=RENDER_TIMEOUT_S, check=False)
    except (OSError, subprocess.TimeoutExpired) as err:
        raise RenderError(f"{os.path.basename(cmd[0])}: {type(err).__name__}") from None
    if proc.returncode != 0:
        raise RenderError(f"{os.path.basename(cmd[0])}: exit {proc.returncode}")


class RenderError(Exception):
    pass


def wav_ms(path):
    with wave.open(path, "rb") as w:
        return int(w.getnframes() * 1000 / w.getframerate())


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def render(engines, text, preset, pre_silence_ms, out_path, atmosphere="none", seed="",
           engine=None):
    """Renders to out_path atomically. Returns {"sha256", "ms", "engine", "atmosphere"}.
    `engine` picks where to start in the TTS chain (default: the configured engine); a failing
    engine falls back down the chain. With an atmosphere other than `none`, the line sound
    (click, hiss bed, end click; ATMOSPHERES) is laid under the speech, seeded by `seed`."""
    order = engines.chain(engine)
    if not order:
        raise RenderError("no_engine")
    last = None
    with tempfile.TemporaryDirectory(prefix="neith-render-") as tmp:
        raw = os.path.join(tmp, "raw.wav")
        for used in order:
            try:
                engines.synthesize(used, text, raw)
                break
            except RenderError as err:
                last = err
                log(action="engine_failed", engine=used, reason=str(err))
        else:
            raise last
        staged = os.path.join(tmp, "out.wav")
        if atmosphere == "none":
            engines.post_process(raw, preset, pre_silence_ms, staged)
        else:
            speech = os.path.join(tmp, "speech.wav")
            engines.post_process(raw, preset, 0, speech)
            rate, samples = read_wav_ints(speech)
            if rate != RATE:
                raise RenderError(f"post_process: rate {rate}")
            write_wav(staged, compose_outbound(samples, atmosphere, pre_silence_ms, seed))
        os.makedirs(os.path.dirname(os.path.abspath(out_path)), exist_ok=True)
        shutil.copyfile(staged, out_path + ".tmp")
        os.chmod(out_path + ".tmp", 0o644)
        os.replace(out_path + ".tmp", out_path)
    return {"sha256": sha256_file(out_path), "ms": wav_ms(out_path), "engine": used,
            "atmosphere": atmosphere}


# ---------------------------------------------------------------------------------------------
# Atmosphere: the line sound around Neith's voice and under the owner's. Pure Python with a
# seeded xorshift generator, so the same seed gives the same bytes on every run.

RATE = 8000
CLICK_SAMPLES = 48          # 6 ms
TAIL_MS = 350               # hiss after the last word, before the end click
END_GAP_MS = 60             # after the end click (the dialplan then hangs up)
HUM_PERIOD = RATE // 50     # 160 samples: one 50 Hz period, every harmonic fits exactly

# hiss/hum/tone levels are RMS dBFS; crackle is pops per second; extra_pre_ms lengthens the
# silence before speech (ominous). `none` keeps digital silence and no clicks (ADR 009 audio).
ATMOSPHERES = {
    "none": None,
    "line": {"hiss_dbfs": -42.0, "crackle_per_s": 0.0, "hum_dbfs": None, "extra_pre_ms": 0,
             "tone_hz": 450.0, "tone_dbfs": -50.0, "click_peak": 0.35},
    "old-line": {"hiss_dbfs": -40.0, "crackle_per_s": 3.0, "hum_dbfs": None, "extra_pre_ms": 0,
                 "tone_hz": 425.0, "tone_dbfs": -48.0, "click_peak": 0.45},
    "ominous": {"hiss_dbfs": -44.0, "crackle_per_s": 0.0, "hum_dbfs": -47.0,
                "extra_pre_ms": 1500, "tone_hz": 330.0, "tone_dbfs": -49.0,
                "click_peak": 0.3},
}
_M64 = (1 << 64) - 1


class Rng:
    """xorshift64* seeded from SHA-256(seed, stream): stable across Python versions."""

    def __init__(self, seed, stream):
        digest = hashlib.sha256(f"{seed}\0{stream}".encode("utf-8")).digest()
        self.state = int.from_bytes(digest[:8], "little") or 1

    def unit(self):
        x = self.state
        x ^= x >> 12
        x ^= (x << 25) & _M64
        x ^= x >> 27
        self.state = x
        return (((x * 0x2545F4914F6CDD1D) & _M64) >> 11) / float(1 << 53)

    def white(self):
        return 2.0 * self.unit() - 1.0


def db_to_amp(dbfs):
    return 10.0 ** (dbfs / 20.0)


def rms_dbfs(samples):
    if not samples:
        return -math.inf
    rms = math.sqrt(sum(x * x for x in samples) / len(samples))
    return 20 * math.log10(rms) if rms > 0 else -math.inf


def scale_rms(samples, dbfs):
    if not samples:
        return samples
    rms = math.sqrt(sum(x * x for x in samples) / len(samples))
    if rms == 0:
        return samples
    k = db_to_amp(dbfs) / rms
    return [x * k for x in samples]


def hiss(n, rng, dbfs):
    """White noise through a one-pole high-pass (~300 Hz) and two one-pole low-passes
    (~3 kHz): a soft telephone-band hiss, scaled to `dbfs` RMS."""
    a = math.exp(-2 * math.pi * 300 / RATE)
    b = 1 - math.exp(-2 * math.pi * 3000 / RATE)
    out = []
    hp = prev = lp1 = lp2 = 0.0
    for _ in range(n):
        x = rng.white()
        hp = a * (hp + x - prev)
        prev = x
        lp1 += b * (hp - lp1)
        lp2 += b * (lp1 - lp2)
        out.append(lp2)
    return scale_rms(out, dbfs)


def hum(n, dbfs):
    """50 Hz mains hum with odd harmonics up to 450 Hz (an analog line passes the harmonics,
    not the fundamental)."""
    period = [sum(amp * math.sin(2 * math.pi * h * i / HUM_PERIOD + h * 0.7)
                  for h, amp in ((1, 1.0), (3, 0.7), (5, 0.5), (7, 0.35), (9, 0.25)))
              for i in range(HUM_PERIOD)]
    period = scale_rms(period, dbfs)
    return [period[i % HUM_PERIOD] for i in range(n)]


def add_crackle(samples, rng, per_s):
    count = int(per_s * len(samples) / RATE)
    for _ in range(count):
        pos = int(rng.unit() * len(samples))
        amp = (0.03 + 0.05 * rng.unit()) * (1 if rng.unit() < 0.5 else -1)
        for i in range(16):
            if pos + i < len(samples):
                samples[pos + i] += amp * math.exp(-i / 3.0) * (1 if i % 2 == 0 else -0.5)


def bed(n, profile, seed, stream="bed"):
    """The line bed for one profile: hiss, optional hum, optional crackle (floats)."""
    if profile is None or n <= 0:
        return [0.0] * max(0, n)
    out = hiss(n, Rng(seed, stream + "-hiss"), profile["hiss_dbfs"])
    if profile["hum_dbfs"] is not None:
        out = [x + y for x, y in zip(out, hum(n, profile["hum_dbfs"]))]
    if profile["crackle_per_s"]:
        add_crackle(out, Rng(seed, stream + "-crackle"), profile["crackle_per_s"])
    return out


def click(rng, peak):
    """A short off-hook/on-hook click: a damped alternating transient with a little noise."""
    return [peak * math.exp(-i / 5.0) * (1.0 if i % 2 == 0 else -0.6)
            + 0.15 * peak * rng.white() * math.exp(-i / 12.0) for i in range(CLICK_SAMPLES)]


def tone(n, hz, dbfs, fade):
    amp = db_to_amp(dbfs) * math.sqrt(2)
    out = []
    for i in range(n):
        env = min(1.0, i / fade, (n - 1 - i) / fade) if fade else 1.0
        out.append(amp * env * math.sin(2 * math.pi * hz * i / RATE))
    return out


def mix_into(base, layer, offset):
    for i, x in enumerate(layer):
        if 0 <= offset + i < len(base):
            base[offset + i] += x


def to_ints(samples):
    return [max(-32768, min(32767, int(round(x * 32767)))) for x in samples]


def ms_to_n(ms):
    return int(RATE * ms / 1000)


def compose_outbound(speech, atmosphere, pre_silence_ms, seed):
    """Click at answer, hiss during the pre-silence and under the speech, TAIL_MS of hiss,
    end click. `speech` is int16 samples at 8 kHz; returns int16 samples."""
    profile = ATMOSPHERES[atmosphere]
    pre = ms_to_n(pre_silence_ms + (profile["extra_pre_ms"] if profile else 0))
    end_at = pre + len(speech) + ms_to_n(TAIL_MS)
    total = end_at + CLICK_SAMPLES + ms_to_n(END_GAP_MS)
    out = bed(total, profile, seed)
    if profile:
        mix_into(out, click(Rng(seed, "click"), profile["click_peak"]), 0)
        mix_into(out, click(Rng(seed, "end-click"), profile["click_peak"] * 0.7), end_at)
    mix_into(out, [s / 32767 for s in speech], pre)
    return to_ints(out)


INBOUND_SEED = "neith-inbound"
INBOUND_BED_S = 20


def inbound_sounds(atmosphere):
    """{"in-intro", "in-bed", "in-end"} -> int16 samples for the inbound dialplan: off-hook
    click, hiss, a faint profile tone, hiss (intro, 1.6 s); a 20 s loopable bed; the end click
    played before Neith hangs up after `#` or the length limit."""
    profile = ATMOSPHERES[atmosphere]
    if profile is None:
        return {"in-intro": [0] * ms_to_n(200), "in-bed": [0] * (RATE * INBOUND_BED_S),
                "in-end": [0] * ms_to_n(100)}
    seed = INBOUND_SEED + "-" + atmosphere
    intro = bed(ms_to_n(1600), profile, seed, "intro")
    mix_into(intro, click(Rng(seed, "click"), profile["click_peak"]), 0)
    mix_into(intro, tone(ms_to_n(500), profile["tone_hz"], profile["tone_dbfs"], ms_to_n(80)),
             ms_to_n(700))
    loop = bed(RATE * INBOUND_BED_S, profile, seed, "bed")
    end = bed(ms_to_n(400), profile, seed, "end")
    mix_into(end, click(Rng(seed, "end-click"), profile["click_peak"] * 0.7), ms_to_n(250))
    return {"in-intro": to_ints(intro), "in-bed": to_ints(loop), "in-end": to_ints(end)}


def render_inbound_sounds(out_dir, atmosphere):
    os.makedirs(out_dir, exist_ok=True)
    for name, samples in inbound_sounds(atmosphere).items():
        path = os.path.join(out_dir, name + ".wav")
        write_wav(path + ".tmp", samples)
        os.chmod(path + ".tmp", 0o644)
        os.replace(path + ".tmp", path)


def read_wav_ints(path):
    with wave.open(path, "rb") as w:
        rate, channels, width = w.getframerate(), w.getnchannels(), w.getsampwidth()
        raw = w.readframes(w.getnframes())
    if width != 2:
        raise RenderError("wav: not 16-bit")
    data = array.array("h")
    data.frombytes(raw[:len(raw) - len(raw) % 2])
    if sys.byteorder == "big":
        data.byteswap()
    if channels > 1:
        data = data[::channels]
    return rate, list(data)


def write_wav(path, samples, rate=RATE):
    data = array.array("h", samples)
    if sys.byteorder == "big":
        data.byteswap()
    with wave.open(path, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(rate)
        w.writeframes(data.tobytes())


def cleanup_sounds(sounds_dir, now=None, max_age_s=SOUND_MAX_AGE_S):
    now = time.time() if now is None else now
    removed = 0
    try:
        names = os.listdir(sounds_dir)
    except OSError:
        return 0
    for name in names:
        if not name.endswith(".wav"):
            continue
        path = os.path.join(sounds_dir, name)
        try:
            if now - os.lstat(path).st_mtime > max_age_s:
                os.unlink(path)
                removed += 1
        except OSError:
            pass
    return removed


# ---------------------------------------------------------------------------------------------
# AMI client (one connection per operation; Asterisk restarts need no reconnect logic).


class AmiError(Exception):
    pass


class Ami:
    def __init__(self, host, port, timeout=AMI_CONNECT_TIMEOUT_S):
        try:
            self.sock = socket.create_connection((host, port), timeout=timeout)
        except OSError as err:
            raise AmiError("connect") from err
        self.buf = b""
        self._read_line(timeout)  # "Asterisk Call Manager/x.y.z"

    def _recv(self, timeout):
        self.sock.settimeout(max(0.01, timeout))
        try:
            chunk = self.sock.recv(65536)
        except socket.timeout:
            return False
        except OSError as err:
            raise AmiError("recv") from err
        if not chunk:
            raise AmiError("closed")
        self.buf += chunk
        return True

    def _read_line(self, timeout):
        end = time.monotonic() + timeout
        while b"\r\n" not in self.buf:
            if time.monotonic() >= end or not self._recv(end - time.monotonic()):
                raise AmiError("banner")
        line, self.buf = self.buf.split(b"\r\n", 1)
        return line

    def send(self, action, fields=()):
        action_id = uuid.uuid4().hex
        lines = [f"Action: {action}", f"ActionID: {action_id}"]
        for key, value in fields:
            value = str(value)
            if "\r" in value or "\n" in value:
                raise AmiError("bad_header")
            lines.append(f"{key}: {value}")
        try:
            self.sock.sendall(("\r\n".join(lines) + "\r\n\r\n").encode("utf-8"))
        except OSError as err:
            raise AmiError("send") from err
        return action_id

    def read(self, timeout):
        """Next message as a dict, or None on timeout."""
        end = time.monotonic() + timeout
        while b"\r\n\r\n" not in self.buf:
            remaining = end - time.monotonic()
            if remaining <= 0 or not self._recv(remaining):
                return None
        block, self.buf = self.buf.split(b"\r\n\r\n", 1)
        msg = {}
        for line in block.decode("utf-8", "replace").split("\r\n"):
            key, sep, value = line.partition(":")
            if sep and key not in msg:
                msg[key.strip()] = value.strip()
        return msg

    def request(self, action, fields=(), timeout=AMI_CONNECT_TIMEOUT_S):
        action_id = self.send(action, fields)
        end = time.monotonic() + timeout
        while True:
            msg = self.read(end - time.monotonic())
            if msg is None:
                raise AmiError("timeout")
            if msg.get("ActionID") == action_id and "Response" in msg:
                return action_id, msg

    def login(self, user, secret):
        _, msg = self.request("Login", [("Username", user), ("Secret", secret),
                                        ("Events", "on")])
        if msg.get("Response") != "Success":
            raise AmiError("login")

    def endpoint_states(self, timeout=AMI_CONNECT_TIMEOUT_S):
        """{endpoint: DeviceState} from PJSIPShowEndpoints."""
        action_id, msg = self.request("PJSIPShowEndpoints", timeout=timeout)
        states = {}
        if msg.get("Response") != "Success":
            return states
        end = time.monotonic() + timeout
        while True:
            item = self.read(end - time.monotonic())
            if item is None:
                raise AmiError("timeout")
            if item.get("ActionID") != action_id:
                continue
            if item.get("Event") == "EndpointList":
                states[item.get("ObjectName")] = item.get("DeviceState", "")
            elif item.get("Event") == "EndpointListComplete":
                return states

    def close(self):
        try:
            self.send("Logoff")
        except AmiError:
            pass
        try:
            self.sock.close()
        except OSError:
            pass


def registered_map(states, endpoints):
    out = {name: False for name in KNOWN_ENDPOINTS}
    for name in endpoints:
        out[name] = states.get(name, "Unavailable") not in ("", "Unavailable", "Invalid")
    return out


def place_call(ami, req, sound_name, deadline, clock=time.monotonic):
    """Originates one call and follows it to the end. Returns (outcome, error, ring_ms,
    talk_ms). `deadline` is a clock() value by which this function must return."""
    chan_id = "neith-" + uuid.uuid4().hex
    start = clock()
    action_id = ami.send("Originate", [
        ("Channel", f"PJSIP/{req['endpoint']}"),
        ("Context", "neith-call"), ("Exten", "s"), ("Priority", "1"),
        ("CallerID", f"{req['caller_id']} <100>"),
        ("Timeout", req["ring_timeout_s"] * 1000),
        ("Async", "true"),
        ("ChannelId", chan_id),
        ("Variable", f"NEITH_FILE={sound_name}"),
        ("Variable", f"NEITH_ID={req['id']}"),
        ("Variable", f"NEITH_MAX_S={req['max_call_s']}"),
    ])
    answered_at = None
    hung_at = None
    hangup_cause = None
    played = None          # PLAYBACKSTATUS once the dialplan reported it
    forced_at = None       # when Neith sent Hangup because a limit passed
    pending_reason = None  # failed OriginateResponse waiting for the Hangup cause
    pending_until = None
    channel = None
    ring_deadline = start + req["ring_timeout_s"] + DEADLINE_SLACK_S
    hard_deadline = deadline - 0.5

    def finish(result, error):
        now = clock()
        ring_end = answered_at if answered_at is not None else (hung_at or now)
        talk = int(((hung_at or now) - answered_at) * 1000) if answered_at is not None else 0
        log(action="call_detail", id=req["id"], reason=pending_reason, cause=hangup_cause,
            played=played, forced=forced_at is not None)
        return result, error, int((ring_end - start) * 1000), max(0, talk)

    def unanswered():
        result = classify_failure(pending_reason, hangup_cause)
        return finish(result, None if result != "failed"
                      else f"reason_{pending_reason}")

    while True:
        now = clock()
        if pending_until is not None:
            limit = pending_until
        elif hung_at is not None:
            limit = hung_at + HANGUP_GRACE_S
        elif forced_at is not None:
            limit = forced_at + HANGUP_GRACE_S
        elif answered_at is not None:
            limit = answered_at + req["max_call_s"]
        else:
            limit = ring_deadline
        limit = min(limit, hard_deadline)
        if now >= limit:
            if pending_reason is not None:
                return unanswered()
            if hung_at is not None and answered_at is None:
                # Hangup seen but no OriginateResponse: classify by the hangup cause.
                result = CAUSES.get(hangup_cause, "failed")
                return finish(result, None if result != "failed" else "no_originate_response")
            if forced_at is None:
                forced_at = now
                try:
                    ami.send("Hangup", [("Channel", channel or chan_id)])
                except AmiError:
                    pass
                if now < hard_deadline:
                    continue
            if answered_at is not None:
                return finish("answered", "max_call_exceeded")
            return finish("failed", "originate_timeout")
        msg = ami.read(limit - now)
        if msg is None:
            continue
        event = msg.get("Event")
        if msg.get("ActionID") == action_id and msg.get("Response") == "Error":
            return finish("failed", "originate_rejected")
        if event == "OriginateResponse" and msg.get("ActionID") == action_id:
            if msg.get("Response") == "Success":
                if answered_at is None:
                    answered_at = clock()
                if hung_at is not None:
                    break
                continue
            try:
                pending_reason = int(msg.get("Reason", "1"))
            except ValueError:
                pending_reason = 1
            if hangup_cause is not None or pending_reason != 0:
                return unanswered()
            # Reason 0 ("hung up before any state") is ambiguous; a 486 that arrives before
            # ringing ends up here. The Hangup event's cause tells busy from no answer.
            pending_until = clock() + 1.5
            continue
        if msg.get("Uniqueid") != chan_id:
            continue
        if event == "Newchannel" or (event == "Newstate" and channel is None):
            channel = msg.get("Channel") or channel
        if event == "Newstate" and msg.get("ChannelState") == "6" and answered_at is None:
            answered_at = clock()
        elif event == "UserEvent" and msg.get("UserEvent") == "NeithPlayed":
            played = msg.get("Status", "")
        elif event == "Hangup":
            hung_at = clock()
            try:
                hangup_cause = int(msg.get("Cause", "0"))
            except ValueError:
                hangup_cause = 0
            if answered_at is not None:
                break
            if pending_reason is not None:
                return unanswered()
    # Answered and ended.
    if played is None:
        return finish("answered", "max_call_exceeded" if forced_at is not None
                      else "hangup_during_message")
    if played != "SUCCESS":
        return finish("failed", "playback_failed")
    return finish("answered", None)


def classify_failure(reason, cause):
    """Outcome of an unanswered call from the OriginateResponse Reason and, for the
    ambiguous reason 0, the Q.850 hangup cause."""
    if reason == 0 and cause in CAUSES:
        return CAUSES[cause]
    result = REASONS.get(reason, "failed")
    return "failed" if result == "answered" else result


# ---------------------------------------------------------------------------------------------
# Recordings store (spec interface 1): <root>/<YYYY-MM>/<id>.wav (8 kHz mono 16-bit) + <id>.json
# {id, endpoint, started_at, ended_at, duration_ms, keys, hangup_by, audio_sha256, empty}.
# The JSON is written last (atomic rename), so a listed JSON always has its WAV. Ack state
# (spec interface 2) is the append-only file <root>/.telephony-acked, compacted at start.


def iso_utc(t):
    ms = int(round((t - math.floor(t)) * 1000))
    sec = int(math.floor(t))
    if ms == 1000:
        sec, ms = sec + 1, 0
    return time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(sec)) + f".{ms:03d}Z"


def new_recording_id(started):
    return time.strftime("%Y%m%dT%H%M%SZ", time.gmtime(started)) + "-" + secrets.token_hex(4)


def speech_ms(samples, rate=RATE, frame_ms=20, threshold=SPEECH_RMS):
    """Milliseconds of 20 ms frames whose RMS reaches the speech threshold."""
    n = max(1, int(rate * frame_ms / 1000))
    limit = (threshold * 32768) ** 2 * n
    active = 0
    for i in range(0, len(samples) - n + 1, n):
        if sum(x * x for x in samples[i:i + n]) >= limit:
            active += 1
    return active * frame_ms


class Store:
    ACKED = ".telephony-acked"

    def __init__(self, root, uid=None, gid=None):
        self.root = os.path.abspath(root)
        self.uid = uid
        self.gid = gid
        self.lock = threading.Lock()
        self._mkdir(self.root)
        try:  # spec: the store is 0700 and owned by NEITH_UID, also if Docker created it
            os.chmod(self.root, 0o700)
        except OSError:
            pass
        self._own(self.root)
        self.acked_path = os.path.join(self.root, self.ACKED)
        self.acked = self._load_acked()

    def _own(self, path):
        if self.uid is not None or self.gid is not None:
            try:
                os.chown(path, -1 if self.uid is None else self.uid,
                         -1 if self.gid is None else self.gid)
            except OSError:
                pass

    def _mkdir(self, path):
        if not os.path.isdir(path):
            os.makedirs(path, mode=0o700, exist_ok=True)
            os.chmod(path, 0o700)
            self._own(path)

    def _meta_paths(self):
        return glob.glob(os.path.join(self.root, "[0-9][0-9][0-9][0-9]-[0-9][0-9]", "*.json"))

    def _ids(self):
        return {os.path.basename(p)[:-5] for p in self._meta_paths()}

    def _load_acked(self):
        try:
            with open(self.acked_path, encoding="utf-8") as f:
                acked = {line.strip() for line in f if RECORDING_ID.match(line.strip())}
        except FileNotFoundError:
            acked = set()
        # Compact: forget acks of recordings that were deleted since.
        acked &= self._ids()
        tmp = self.acked_path + ".tmp"
        with open(tmp, "w", encoding="utf-8") as f:
            f.writelines(i + "\n" for i in sorted(acked))
            f.flush()
            os.fsync(f.fileno())
        os.chmod(tmp, 0o600)
        self._own(tmp)
        os.replace(tmp, self.acked_path)
        return acked

    def add(self, meta, samples):
        """Writes <id>.wav and then <id>.json; fills audio_sha256; returns the meta."""
        month = meta["started_at"][:7]
        folder = os.path.join(self.root, month)
        with self.lock:
            self._mkdir(folder)
            wav_path = os.path.join(folder, meta["id"] + ".wav")
            write_wav(wav_path + ".tmp", samples)
            os.chmod(wav_path + ".tmp", 0o600)
            self._own(wav_path + ".tmp")
            os.replace(wav_path + ".tmp", wav_path)
            meta = dict(meta, audio_sha256=sha256_file(wav_path))
            json_path = os.path.join(folder, meta["id"] + ".json")
            with open(json_path + ".tmp", "w", encoding="utf-8") as f:
                json.dump(meta, f, ensure_ascii=False, sort_keys=True)
                f.write("\n")
                f.flush()
                os.fsync(f.fileno())
            os.chmod(json_path + ".tmp", 0o600)
            self._own(json_path + ".tmp")
            os.replace(json_path + ".tmp", json_path)
        return meta

    def inbox(self, limit=INBOX_LIMIT):
        items = []
        with self.lock:
            acked = set(self.acked)
        for path in self._meta_paths():
            rec_id = os.path.basename(path)[:-5]
            if rec_id in acked or not RECORDING_ID.match(rec_id):
                continue
            try:
                with open(path, encoding="utf-8") as f:
                    meta = json.load(f)
            except (OSError, ValueError):
                log(action="inbox_skip", id=rec_id, reason="unreadable_meta")
                continue
            if isinstance(meta, dict) and meta.get("id") == rec_id:
                items.append(meta)
        items.sort(key=lambda m: (str(m.get("started_at", "")), m["id"]))
        return items[:limit]

    def ack(self, rec_id):
        """True if acknowledged (also when it already was), False if no such recording."""
        with self.lock:
            if rec_id in self.acked:
                return True
            if rec_id not in self._ids():
                return False
            with open(self.acked_path, "a", encoding="utf-8") as f:
                f.write(rec_id + "\n")
                f.flush()
                os.fsync(f.fileno())
            self.acked.add(rec_id)
            return True


# ---------------------------------------------------------------------------------------------
# Inbound calls (owner -> extension 700). The dialplan records into the spool directory as
# <Uniqueid>.wav (receive direction) and touches <Uniqueid>.done when MixMonitor has closed the
# file; the monitor below collects DTMF, enforces `#` and the length limit, and imports
# finished recordings into the store. A recording made while the daemon was down is imported
# on the next sweep without keys.


class InboundCall:
    def __init__(self, uid, channel, endpoint, mono, wall):
        self.uid = uid
        self.channel = channel
        self.endpoint = endpoint
        self.started_mono = mono
        self.started_wall = wall
        self.keys = []
        self.end_reason = None      # caller (#) | timeout | neith, when Neith ends the call
        self.end_sent_mono = None
        self.ended_mono = None
        self.ended_wall = None


class Inbound:
    def __init__(self, store, spool_dir, max_s, ami_factory, sox="sox",
                 clock=time.monotonic, wall=time.time):
        self.store = store
        self.spool = spool_dir
        self.max_s = max_s
        self.ami_factory = ami_factory
        self.sox = sox
        self.clock = clock
        self.wall = wall
        self.calls = {}
        self.lock = threading.Lock()
        self.stopping = threading.Event()
        self.connected = False
        self.ami = None
        self.thread = None
        self.last_sweep = 0.0
        os.makedirs(self.spool, exist_ok=True)

    # -- lifecycle -----------------------------------------------------------------------------

    def start(self):
        self.thread = threading.Thread(target=self.run, name="inbound", daemon=True)
        self.thread.start()

    def stop(self):
        self.stopping.set()
        with self.lock:
            active = [c for c in self.calls.values() if c.ended_mono is None]
        for call in active:
            self._end(call, "neith", hard=True)
        if self.thread:
            self.thread.join(timeout=3)

    def active_endpoints(self):
        with self.lock:
            return {c.endpoint for c in self.calls.values() if c.ended_mono is None}

    def status(self):
        with self.lock:
            active = sum(1 for c in self.calls.values() if c.ended_mono is None)
        return {"monitor": self.connected, "active": active}

    def run(self):
        backoff = 0.5
        while not self.stopping.is_set():
            self.sweep(force=True)
            try:
                ami = self.ami_factory()
            except AmiError as err:
                log(action="inbound_monitor", connected=False, reason=str(err))
                self.stopping.wait(backoff)
                backoff = min(backoff * 2, 10.0)
                continue
            backoff = 0.5
            self.ami = ami
            self.connected = True
            log(action="inbound_monitor", connected=True)
            try:
                while not self.stopping.is_set():
                    msg = ami.read(self._read_timeout())
                    if msg is not None:
                        self.on_event(msg)
                    self.on_timers()
                    self.sweep()
            except AmiError as err:
                log(action="inbound_monitor", connected=False, reason=str(err))
            finally:
                self.connected = False
                self.ami = None
                ami.close()

    # -- events --------------------------------------------------------------------------------

    def _read_timeout(self):
        now = self.clock()
        timeout = SWEEP_INTERVAL_S
        with self.lock:
            for call in self.calls.values():
                if call.ended_mono is None and call.end_reason is None:
                    timeout = min(timeout, call.started_mono + self.max_s - now)
        return max(0.01, timeout)

    def on_event(self, msg):
        event = msg.get("Event")
        uid = msg.get("Uniqueid", "")
        if event == "UserEvent" and msg.get("UserEvent") == "NeithInbound":
            if not UNIQUEID.match(uid):
                log(action="inbound_ignored", reason="bad_uniqueid")
                return
            endpoint = msg.get("Endpoint", "")
            if not ENDPOINT.match(endpoint):
                endpoint = "unknown"
            with self.lock:
                if uid not in self.calls:
                    self.calls[uid] = InboundCall(uid, msg.get("Channel", ""), endpoint,
                                                  self.clock(), self.wall())
            log(action="inbound_start", call=uid, endpoint=endpoint)
            return
        with self.lock:
            call = self.calls.get(uid)
        if call is None:
            return
        if event == "DTMFEnd":
            if msg.get("Direction", "Received") != "Received":
                return
            digit = msg.get("Digit", "")
            if digit not in DTMF_DIGITS or call.end_reason is not None \
                    or call.ended_mono is not None:
                return
            call.keys.append(digit)
            if digit == "#":
                self._end(call, "caller")
        elif event == "Hangup":
            with self.lock:
                if call.ended_mono is None:
                    call.ended_mono = self.clock()
                    call.ended_wall = self.wall()
                    if call.end_reason is None:
                        elapsed = call.ended_mono - call.started_mono
                        call.end_reason = "timeout" if elapsed >= self.max_s else "caller"
            log(action="inbound_hangup", call=uid, hangup_by=call.end_reason,
                key_count=len(call.keys))

    def on_timers(self):
        now = self.clock()
        with self.lock:
            calls = [c for c in self.calls.values() if c.ended_mono is None]
        for call in calls:
            if call.end_reason is None and now - call.started_mono >= self.max_s:
                self._end(call, "timeout")
            elif call.end_sent_mono is not None and now - call.end_sent_mono >= HANGUP_GRACE_S:
                self._end(call, call.end_reason, hard=True)

    def _end(self, call, reason, hard=False):
        """Neith ends the call: the dialplan plays the end click (Redirect), or a plain Hangup
        when that did not work within HANGUP_GRACE_S."""
        call.end_reason = call.end_reason or reason
        call.end_sent_mono = self.clock()
        ami = self.ami
        if ami is None or not call.channel:
            return
        try:
            if hard:
                ami.send("Hangup", [("Channel", call.channel)])
            else:
                ami.send("Redirect", [("Channel", call.channel), ("Context", "neith-in-end"),
                                      ("Exten", "s"), ("Priority", "1")])
        except AmiError:
            pass
        log(action="inbound_end", call=call.uid, hangup_by=call.end_reason, hard=hard)

    # -- import ----------------------------------------------------------------------------------

    def sweep(self, force=False):
        now = self.clock()
        if not force and now - self.last_sweep < SWEEP_INTERVAL_S:
            return
        self.last_sweep = now
        try:
            names = os.listdir(self.spool)
        except OSError:
            return
        for name in names:
            uid, ext = os.path.splitext(name)
            if ext not in (".done", ".wav") or not UNIQUEID.match(uid):
                continue
            done = os.path.exists(os.path.join(self.spool, uid + ".done"))
            with self.lock:
                call = self.calls.get(uid)
            if ext == ".wav" and done:
                continue  # handled through its .done entry
            if not done:
                if call is not None:
                    if call.ended_mono is None or now - call.ended_mono < DONE_GRACE_S:
                        continue
                else:
                    try:
                        age = self.wall() - os.path.getmtime(os.path.join(self.spool, name))
                    except OSError:
                        continue
                    if age < ORPHAN_AGE_S:
                        continue
            with self.lock:
                call = self.calls.pop(uid, None)
            self.finalize(uid, call)

    def _load_recording(self, path):
        """int16 8 kHz mono samples; converts with sox if MixMonitor wrote another format."""
        try:
            with wave.open(path, "rb") as w:
                params = (w.getnchannels(), w.getsampwidth(), w.getframerate())
        except (OSError, EOFError, wave.Error):
            params = None
        if params != (1, 2, RATE):
            with tempfile.TemporaryDirectory(prefix="neith-in-") as tmp:
                out = os.path.join(tmp, "in.wav")
                run_tool([self.sox, "-R", "-D", "-V1", path, "-r", str(RATE), "-c", "1",
                          "-b", "16", "-e", "signed", out])
                return read_wav_ints(out)[1]
        return read_wav_ints(path)[1]

    def finalize(self, uid, call):
        wav_path = os.path.join(self.spool, uid + ".wav")
        try:
            samples = self._load_recording(wav_path) if os.path.exists(wav_path) else None
        except (RenderError, OSError, EOFError, wave.Error) as err:
            log(action="inbound_failed", call=uid, reason=type(err).__name__)
            samples = None
        if samples is not None:
            duration_ms = int(len(samples) * 1000 / RATE)
            if call is not None:
                started = call.started_wall
                ended = call.ended_wall if call.ended_wall is not None else self.wall()
                hangup_by = call.end_reason or "caller"
                keys = "".join(call.keys)
                endpoint = call.endpoint
            else:
                try:
                    ended = os.path.getmtime(wav_path)
                except OSError:
                    ended = self.wall()
                started = ended - duration_ms / 1000
                hangup_by, keys, endpoint = "caller", "", "unknown"
            meta = {"id": new_recording_id(started), "endpoint": endpoint,
                    "started_at": iso_utc(started), "ended_at": iso_utc(ended),
                    "duration_ms": duration_ms, "keys": keys, "hangup_by": hangup_by,
                    "audio_sha256": None,
                    "empty": speech_ms(samples) < EMPTY_SPEECH_MS}
            if call is None:
                meta["recovered"] = True
            try:
                meta = self.store.add(meta, samples)
                log(action="inbound_stored", call=uid, id=meta["id"], endpoint=endpoint,
                    duration_ms=duration_ms, key_count=len(keys), hangup_by=hangup_by,
                    empty=meta["empty"], recovered=call is None)
            except OSError as err:
                log(action="inbound_failed", call=uid, reason=f"store_{type(err).__name__}")
                if call is not None:
                    with self.lock:
                        self.calls[uid] = call
                return  # keep the spool files; the next sweep retries
        else:
            log(action="inbound_failed", call=uid, reason="no_recording")
        for suffix in (".wav", "-mix.wav", ".done"):
            try:
                os.unlink(os.path.join(self.spool, uid + suffix))
            except OSError:
                pass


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
                raise Invalid("request_too_large" if len(raw) > MAX_REQUEST_BYTES
                              else "incomplete_request")
            req = parse_request(raw[:-1])
            if "op" in req:
                self.reply(server.op(req))
                return
            if isinstance(req.get("id"), str) and REQUEST_ID.match(req["id"]):
                req_id = req["id"]
            req = validate_call(req, server.config.endpoints)
        except Invalid as err:
            log(action="call", id=req_id, outcome="invalid", error=str(err))
            self.reply(error_response(req_id, "invalid", str(err)))
            return
        self.reply(server.call(req, received))

    def reply(self, resp):
        try:
            self.connection.settimeout(REQUEST_READ_TIMEOUT_S)
            self.wfile.write(json.dumps(resp, ensure_ascii=False).encode("utf-8") + b"\n")
            self.wfile.flush()
        except OSError:
            log(action="reply_failed", id=resp.get("id"))


class Telephony(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True

    def __init__(self, config, engines, ami_factory=None):
        self.config = config
        self.engines = engines
        self.line = threading.Lock()
        self.ami_factory = ami_factory or self._connect_ami
        recordings = getattr(config, "recordings_dir", None)
        self.store = (Store(recordings, getattr(config, "socket_uid", None),
                            getattr(config, "socket_gid", None)) if recordings else None)
        spool = getattr(config, "spool_dir", None)
        self.inbound = (Inbound(self.store, spool,
                                getattr(config, "inbound_max_s", INBOUND_DEFAULT_MAX_S),
                                self.ami_factory, sox=engines.sox)
                        if spool and self.store else None)
        prepare_socket_path(config.socket)
        old_umask = os.umask(0o177)
        try:
            super().__init__(config.socket, Handler)
        finally:
            os.umask(old_umask)
        if config.socket_uid is not None or config.socket_gid is not None:
            os.chown(config.socket, -1 if config.socket_uid is None else config.socket_uid,
                     -1 if config.socket_gid is None else config.socket_gid)
        os.chmod(config.socket, 0o600)

    def start_inbound(self):
        if self.inbound:
            self.inbound.start()

    def _connect_ami(self):
        ami = Ami(self.config.ami_host, self.config.ami_port)
        try:
            ami.login(self.config.ami_user, self.config.ami_secret)
        except AmiError:
            ami.close()
            raise
        return ami

    def op(self, req):
        op = req.get("op")
        if op == "health" and set(req) <= {"op", "id"}:
            return self.health()
        if op == "inbox" and set(req) <= {"op"}:
            if self.store is None:
                return {"ok": False, "items": [], "error": "store_unavailable"}
            items = self.store.inbox()
            log(action="inbox", count=len(items))
            return {"ok": True, "items": items}
        if op == "ack" and set(req) == {"op", "id"}:
            rec_id = req["id"]
            if not isinstance(rec_id, str) or not RECORDING_ID.match(rec_id):
                return {"ok": False, "error": "invalid"}
            if self.store is None:
                return {"ok": False, "error": "store_unavailable"}
            if not self.store.ack(rec_id):
                return {"ok": False, "error": "not_found"}
            log(action="ack", id=rec_id)
            return {"ok": True}
        return {"ok": False, "error": "unknown_op" if op not in ("health", "inbox", "ack")
                else "invalid"}

    def health(self):
        resp = {"ok": False, "registered": registered_map({}, self.config.endpoints),
                "engine": self.engines.primary(),
                "engines": {e: self.engines.available(e) for e in TTS_CHAIN},
                "inbound": self.inbound.status() if self.inbound else None, "error": None}
        ami = None
        try:
            ami = self.ami_factory()
            resp["registered"] = registered_map(ami.endpoint_states(), self.config.endpoints)
            resp["ok"] = True
        except AmiError as err:
            resp["error"] = "ami_unavailable"
            log(action="health", ok=False, reason=str(err))
        finally:
            if ami is not None:
                ami.close()
        return resp

    def call(self, req, received):
        deadline = received + req["ring_timeout_s"] + req["max_call_s"] + DEADLINE_SLACK_S
        base = {"id": req["id"], "delivery_id": req["delivery_id"], "endpoint": req["endpoint"],
                "preset": req["preset"], "atmosphere": req["atmosphere"],
                "chars": len(req["text"])}
        cleanup_sounds(self.config.sounds_dir)
        sound = os.path.join(self.config.sounds_dir, req["delivery_id"] + ".wav")
        try:
            audio = render(self.engines, req["text"], req["preset"], req["pre_silence_ms"],
                           sound, atmosphere=req["atmosphere"], seed=req["id"],
                           engine=req["engine"])
        except RenderError as err:
            log(action="call", **base, outcome="failed", error="render_failed",
                reason=str(err))
            return error_response(req["id"], "failed", "render_failed")
        if audio["ms"] > req["max_call_s"] * 1000:
            log(action="call", **base, outcome="invalid", error="audio_too_long",
                audio_ms=audio["ms"])
            return error_response(req["id"], "invalid", "audio_too_long", audio)
        # Wait for the line only while the whole call still fits in the deadline.
        wait = deadline - (req["ring_timeout_s"] + req["max_call_s"] + 2) - time.monotonic()
        if not self.line.acquire(timeout=max(0.0, wait)):
            log(action="call", **base, outcome="unavailable", error="line_busy")
            return error_response(req["id"], "unavailable", "line_busy", audio)
        try:
            resp = self._call_locked(req, audio, deadline)
        finally:
            self.line.release()
        log(action="call", **base, outcome=resp["outcome"], error=resp["error"],
            ring_ms=resp["ring_ms"], talk_ms=resp["talk_ms"], audio_ms=audio["ms"],
            engine=audio["engine"])
        return resp

    def _call_locked(self, req, audio, deadline):
        if self.inbound and req["endpoint"] in self.inbound.active_endpoints():
            # The owner is speaking to Neith on that line right now: nothing was heard,
            # retry later (pre-message, like every `unavailable`).
            return error_response(req["id"], "unavailable", "line_busy", audio)
        ami = None
        try:
            try:
                ami = self.ami_factory()
                states = ami.endpoint_states()
            except AmiError:
                return error_response(req["id"], "unavailable", "ami_unavailable", audio)
            if not registered_map(states, self.config.endpoints).get(req["endpoint"]):
                return error_response(req["id"], "unavailable", "endpoint_unregistered", audio)
            sound_name = "neith/" + req["delivery_id"]
            try:
                outcome, error, ring_ms, talk_ms = place_call(ami, req, sound_name, deadline)
            except AmiError:
                return error_response(req["id"], "failed", "ami_lost", audio)
            return {"id": req["id"], "outcome": outcome, "ring_ms": ring_ms,
                    "talk_ms": talk_ms, "audio_sha256": audio["sha256"],
                    "audio_ms": audio["ms"], "engine": audio["engine"],
                    "atmosphere": audio["atmosphere"], "error": error}
        finally:
            if ami is not None:
                ami.close()

    def server_close(self):
        if self.inbound:
            self.inbound.stop()
        super().server_close()
        try:
            if stat.S_ISSOCK(os.lstat(self.config.socket).st_mode):
                os.unlink(self.config.socket)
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


def make_engines(args):
    return Engines(piper=args.piper, voice=args.voice, espeak=args.espeak, sox=args.sox,
                   default=args.tts_engine, elevenlabs=elevenlabs_config_from_env())


def serve(args):
    if not args.ami_secret:
        raise SystemExit("NEITH_AMI_SECRET is not set")
    os.makedirs(args.sounds_dir, exist_ok=True)
    engines = make_engines(args)
    if args.tts_engine == "elevenlabs" and not engines.elevenlabs_available():
        log(action="engine_unavailable", engine="elevenlabs",
            reason="NEITH_ELEVENLABS_API_KEY / NEITH_ELEVENLABS_VOICE_ID not set")
    render_inbound_sounds(os.path.join(args.sounds_dir, "atmo"), args.inbound_atmosphere)
    server = Telephony(args, engines)

    def stop(_signum, _frame):
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    log(action="start", socket=args.socket, endpoints=args.endpoints,
        engine=engines.primary(), chain=engines.chain(), ami_port=args.ami_port,
        recordings=bool(args.recordings_dir), inbound_max_s=args.inbound_max_s,
        inbound_atmosphere=args.inbound_atmosphere)
    server.start_inbound()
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
            chunk = sock.recv(8192)
            if not chunk:
                break
            buf += chunk
    return json.loads(buf.decode("utf-8"))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)
    env_engine = os.environ.get("NEITH_TTS_ENGINE", "") or "piper"

    def engine_args(p):
        p.add_argument("--piper", default="/opt/piper/piper")
        p.add_argument("--voice", default="/opt/neith-voice/voice.onnx")
        p.add_argument("--espeak", default="espeak-ng")
        p.add_argument("--sox", default="sox")
        p.add_argument("--tts-engine", choices=TTS_CHAIN, default=env_engine,
                       help="first engine of the chain (env NEITH_TTS_ENGINE, default piper)")

    s = sub.add_parser("serve", help="run the daemon")
    s.add_argument("--socket", required=True)
    s.add_argument("--socket-uid", type=int, default=None)
    s.add_argument("--socket-gid", type=int, default=None)
    s.add_argument("--endpoints", required=True, help="comma-separated configured endpoints")
    s.add_argument("--sounds-dir", default="/usr/share/asterisk/sounds/neith")
    s.add_argument("--ami-host", default="127.0.0.1")
    s.add_argument("--ami-port", type=int, default=5038)
    s.add_argument("--ami-user", default="neith")
    s.add_argument("--recordings-dir", default=None,
                   help="recordings store (owner messages); inbound recording is off without it")
    s.add_argument("--spool-dir", default="/var/spool/neith-in")
    s.add_argument("--inbound-max-s", type=int, default=INBOUND_DEFAULT_MAX_S)
    s.add_argument("--inbound-atmosphere", choices=sorted(ATMOSPHERES), default="line")
    engine_args(s)

    r = sub.add_parser("render", help="render one message to a WAV file")
    r.add_argument("--preset", required=True, choices=sorted(PRESETS))
    r.add_argument("--text", default=None)
    r.add_argument("--text-file", default=None)
    r.add_argument("--pre-silence-ms", type=int, default=DEFAULTS["pre_silence_ms"])
    r.add_argument("--engine", choices=("auto",) + TTS_CHAIN, default="auto")
    r.add_argument("--atmosphere", choices=sorted(ATMOSPHERES), default="none")
    r.add_argument("--seed", default="", help="atmosphere seed (the daemon uses the request id)")
    r.add_argument("--out", required=True)
    engine_args(r)

    ri = sub.add_parser("render-inbound", help="render the inbound intro/bed/end sounds")
    ri.add_argument("--atmosphere", choices=sorted(ATMOSPHERES), required=True)
    ri.add_argument("--out-dir", required=True)

    c = sub.add_parser("call", help="send one call request (lab / owner smoke test)")
    c.add_argument("--socket", required=True)
    c.add_argument("--endpoint", required=True)
    c.add_argument("--text", required=True)
    c.add_argument("--preset", default="robot-1")
    c.add_argument("--pre-silence-ms", type=int, default=DEFAULTS["pre_silence_ms"])
    c.add_argument("--ring-timeout-s", type=int, default=DEFAULTS["ring_timeout_s"])
    c.add_argument("--max-call-s", type=int, default=DEFAULTS["max_call_s"])
    c.add_argument("--atmosphere", choices=sorted(ATMOSPHERES), default=None)
    c.add_argument("--engine", choices=TTS_CHAIN, default=None)
    c.add_argument("--id", default=None, help="request id (also the atmosphere seed)")
    c.add_argument("--delivery-id", default=None)

    for name, text in (("health", "query registration state and engines"),
                       ("inbox", "list unacknowledged inbound recordings")):
        h = sub.add_parser(name, help=text)
        h.add_argument("--socket", required=True)
    a = sub.add_parser("ack", help="acknowledge one inbound recording")
    a.add_argument("--socket", required=True)
    a.add_argument("--id", required=True)

    args = parser.parse_args(argv)
    if args.command == "serve":
        args.endpoints = [e for e in args.endpoints.split(",") if e]
        args.ami_secret = os.environ.get("NEITH_AMI_SECRET", "")
        args.socket = os.path.abspath(args.socket)
        return serve(args)
    if args.command == "render":
        text = args.text
        if args.text_file:
            with open(args.text_file, encoding="utf-8") as f:
                text = f.read()
        text = clean_text(text or "")
        if not text:
            parser.error("empty text")
        engines = make_engines(args)
        engine = None if args.engine == "auto" else args.engine
        if engine and not engines.available(engine):
            parser.error(f"{engine} not available")
        info = render(engines, text, args.preset, args.pre_silence_ms, args.out,
                      atmosphere=args.atmosphere, seed=args.seed, engine=engine)
        print(json.dumps(info))
        return 0
    if args.command == "render-inbound":
        render_inbound_sounds(args.out_dir, args.atmosphere)
        return 0
    if args.command == "call":
        req = {"id": args.id or str(uuid.uuid4()),
               "delivery_id": args.delivery_id or str(uuid.uuid4()),
               "endpoint": args.endpoint, "caller_id": "NEITH", "text": args.text,
               "preset": args.preset, "pre_silence_ms": args.pre_silence_ms,
               "ring_timeout_s": args.ring_timeout_s, "max_call_s": args.max_call_s}
        if args.atmosphere:
            req["atmosphere"] = args.atmosphere
        if args.engine:
            req["engine"] = args.engine
        timeout = args.ring_timeout_s + args.max_call_s + DEADLINE_SLACK_S + 5 + 60
        print(json.dumps(client(args.socket, req, timeout), ensure_ascii=False))
        return 0
    if args.command == "ack":
        req = {"op": "ack", "id": args.id}
    else:
        req = {"op": args.command}
    print(json.dumps(client(args.socket, req, 15), ensure_ascii=False))
    return 0


if __name__ == "__main__":
    sys.exit(main())
