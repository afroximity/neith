#!/usr/bin/env python3
"""Neith telephony daemon: renders a message to telephone audio and places one outbound call
through Asterisk (AMI) per request, answering over a Unix socket (ADR 009, spec
docs/tasks/m4-batch1.md).

Protocol: one newline-delimited JSON request per connection.
  Call:   {"id", "delivery_id", "endpoint", "caller_id", "text", "preset", "pre_silence_ms",
           "ring_timeout_s", "max_call_s"}
       -> {"id", "outcome", "ring_ms", "talk_ms", "audio_sha256", "audio_ms", "error"}
          outcome: answered | no_answer | busy | rejected | failed | unavailable | invalid
  Health: {"op": "health"}
       -> {"ok", "registered": {"ht802-1": bool, "lab-1": bool, ...}, "engine", "error"}

Rules: Python 3 standard library only. The message text is never logged or sent to Asterisk
(only the rendered file name is). One call at a time; a request waits for the line only as
long as its own deadline allows (ring_timeout_s + max_call_s + 10 s from receipt).

Usage:
  neith-telephony.py serve --socket PATH --endpoints ht802-1,lab-1 [options]
  neith-telephony.py render --preset robot-1 --text "..." --out FILE [--pre-silence-ms N]
  neith-telephony.py call --socket PATH --endpoint lab-1 --text "..." [options]
  neith-telephony.py health --socket PATH
"""

import argparse
import hashlib
import json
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
                "pre_silence_ms", "ring_timeout_s", "max_call_s"}
DEFAULTS = {"caller_id": "NEITH", "pre_silence_ms": 1200, "ring_timeout_s": 30,
            "max_call_s": 90}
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
            "audio_ms": audio["ms"] if audio else 0, "error": error}


# ---------------------------------------------------------------------------------------------
# Audio pipeline: engine -> WAV -> sox (preset, band limit, 8 kHz mono 16-bit, -3 dBFS,
# leading silence). Same input, preset and pinned versions -> byte-identical output.


class Engines:
    def __init__(self, piper=None, voice=None, espeak="espeak-ng", sox="sox"):
        self.piper = piper
        self.voice = voice
        self.espeak = espeak
        self.sox = sox

    def piper_available(self):
        return bool(self.piper and self.voice and os.access(self.piper, os.X_OK)
                    and os.path.isfile(self.voice))

    def primary(self):
        return "piper" if self.piper_available() else "espeak"

    def synthesize(self, engine, text, out_path):
        if engine == "piper":
            cmd = [self.piper, "--model", self.voice, "--noise_scale", "0", "--noise_w", "0",
                   "--quiet", "--output_file", out_path]
        else:
            cmd = [self.espeak, "-v", "tr", "-s", "140", "-p", "30", "-a", "180", "--stdin",
                   "-w", out_path]
        run_tool(cmd, input_bytes=(text + "\n").encode("utf-8"))

    def post_process(self, src, preset, pre_silence_ms, out_path):
        run_tool(sox_command(self.sox, src, out_path, preset, pre_silence_ms))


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


def render(engines, text, preset, pre_silence_ms, out_path):
    """Renders to out_path atomically. Returns {"sha256", "ms", "engine"}. Falls back to
    espeak-ng if Piper fails."""
    order = ["piper", "espeak"] if engines.piper_available() else ["espeak"]
    last = None
    with tempfile.TemporaryDirectory(prefix="neith-render-") as tmp:
        raw = os.path.join(tmp, "raw.wav")
        for engine in order:
            try:
                engines.synthesize(engine, text, raw)
                break
            except RenderError as err:
                last = err
                log(action="engine_failed", engine=engine, reason=str(err))
        else:
            raise last
        staged = os.path.join(tmp, "out.wav")
        engines.post_process(raw, preset, pre_silence_ms, staged)
        os.makedirs(os.path.dirname(os.path.abspath(out_path)), exist_ok=True)
        shutil.copyfile(staged, out_path + ".tmp")
        os.chmod(out_path + ".tmp", 0o644)
        os.replace(out_path + ".tmp", out_path)
    return {"sha256": sha256_file(out_path), "ms": wav_ms(out_path), "engine": engine}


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
            if req.get("op") == "health" and set(req) <= {"op", "id"}:
                self.reply(server.health())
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

    def _connect_ami(self):
        ami = Ami(self.config.ami_host, self.config.ami_port)
        try:
            ami.login(self.config.ami_user, self.config.ami_secret)
        except AmiError:
            ami.close()
            raise
        return ami

    def health(self):
        resp = {"ok": False, "registered": registered_map({}, self.config.endpoints),
                "engine": self.engines.primary(), "error": None}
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
                "preset": req["preset"], "chars": len(req["text"])}
        cleanup_sounds(self.config.sounds_dir)
        sound = os.path.join(self.config.sounds_dir, req["delivery_id"] + ".wav")
        try:
            audio = render(self.engines, req["text"], req["preset"], req["pre_silence_ms"],
                           sound)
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
                    "audio_ms": audio["ms"], "error": error}
        finally:
            if ami is not None:
                ami.close()

    def server_close(self):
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
    return Engines(piper=args.piper, voice=args.voice, espeak=args.espeak, sox=args.sox)


def serve(args):
    if not args.ami_secret:
        raise SystemExit("NEITH_AMI_SECRET is not set")
    os.makedirs(args.sounds_dir, exist_ok=True)
    engines = make_engines(args)
    server = Telephony(args, engines)

    def stop(_signum, _frame):
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    log(action="start", socket=args.socket, endpoints=args.endpoints,
        engine=engines.primary(), ami_port=args.ami_port)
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

    def engine_args(p):
        p.add_argument("--piper", default="/opt/piper/piper")
        p.add_argument("--voice", default="/opt/neith-voice/voice.onnx")
        p.add_argument("--espeak", default="espeak-ng")
        p.add_argument("--sox", default="sox")

    s = sub.add_parser("serve", help="run the daemon")
    s.add_argument("--socket", required=True)
    s.add_argument("--socket-uid", type=int, default=None)
    s.add_argument("--socket-gid", type=int, default=None)
    s.add_argument("--endpoints", required=True, help="comma-separated configured endpoints")
    s.add_argument("--sounds-dir", default="/usr/share/asterisk/sounds/neith")
    s.add_argument("--ami-host", default="127.0.0.1")
    s.add_argument("--ami-port", type=int, default=5038)
    s.add_argument("--ami-user", default="neith")
    engine_args(s)

    r = sub.add_parser("render", help="render one message to a WAV file")
    r.add_argument("--preset", required=True, choices=sorted(PRESETS))
    r.add_argument("--text", default=None)
    r.add_argument("--text-file", default=None)
    r.add_argument("--pre-silence-ms", type=int, default=DEFAULTS["pre_silence_ms"])
    r.add_argument("--engine", choices=("auto", "piper", "espeak"), default="auto")
    r.add_argument("--out", required=True)
    engine_args(r)

    c = sub.add_parser("call", help="send one call request (lab / owner smoke test)")
    c.add_argument("--socket", required=True)
    c.add_argument("--endpoint", required=True)
    c.add_argument("--text", required=True)
    c.add_argument("--preset", default="robot-1")
    c.add_argument("--pre-silence-ms", type=int, default=DEFAULTS["pre_silence_ms"])
    c.add_argument("--ring-timeout-s", type=int, default=DEFAULTS["ring_timeout_s"])
    c.add_argument("--max-call-s", type=int, default=DEFAULTS["max_call_s"])
    c.add_argument("--delivery-id", default=None)

    h = sub.add_parser("health", help="query registration state and engine")
    h.add_argument("--socket", required=True)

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
        if args.engine == "espeak":
            engines.piper = None
        elif args.engine == "piper" and not engines.piper_available():
            parser.error("piper not available")
        info = render(engines, text, args.preset, args.pre_silence_ms, args.out)
        print(json.dumps(info))
        return 0
    if args.command == "call":
        req = {"id": str(uuid.uuid4()), "delivery_id": args.delivery_id or str(uuid.uuid4()),
               "endpoint": args.endpoint, "caller_id": "NEITH", "text": args.text,
               "preset": args.preset, "pre_silence_ms": args.pre_silence_ms,
               "ring_timeout_s": args.ring_timeout_s, "max_call_s": args.max_call_s}
        timeout = args.ring_timeout_s + args.max_call_s + DEADLINE_SLACK_S + 5
        print(json.dumps(client(args.socket, req, timeout), ensure_ascii=False))
        return 0
    print(json.dumps(client(args.socket, {"op": "health"}, 15)))
    return 0


if __name__ == "__main__":
    sys.exit(main())
