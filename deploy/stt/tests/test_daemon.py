"""Protocol tests for neith-stt.py with fake engines, a fake transcription HTTP server and a
fake model hub. Standard library only; no model, GPU, network or credentials needed.

Run: python3 -m unittest discover -s deploy/stt/tests -v
(test_transcribe.py, the real local transcription, is skipped where faster-whisper or the
model cache is missing; it runs inside the image, see the README.)
"""

import contextlib
import hashlib
import http.server
import importlib.util
import io
import json
import os
import socket
import stat
import struct
import sys
import tempfile
import threading
import time
import types
import unittest
import wave
from types import SimpleNamespace

HERE = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location("stt", os.path.join(HERE, "..", "neith-stt.py"))
stt = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(stt)

SENTINEL = "GIZLI-TRANSKRIPT-7731 merhaba"
RESPONSE_KEYS = {"id", "ok", "text", "language", "audio_ms", "duration_ms", "engine", "model",
                 "error", "usage"}


def write_wav(path, ms, rate=8000):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with wave.open(path, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(rate)
        w.writeframes(struct.pack("<h", 1000) * int(rate * ms / 1000))


class FakeEngine:
    def __init__(self, name="faster-whisper", text=SENTINEL, error=None, delay=0.0,
                 ready=True, model="fake-model"):
        self.name = name
        self.text = text
        self.error = error
        self.delay = delay
        self.ready = ready
        self.model = model
        self.calls = []

    def describe(self):
        return {"model": self.model, "device": "cpu"}

    def start(self):
        pass

    def available(self):
        return (True, None) if self.ready else (False, "loading")

    def transcribe(self, path, language, deadline):
        self.calls.append((path, language))
        if self.delay:
            time.sleep(min(self.delay, max(0.0, deadline - time.monotonic())))
            if time.monotonic() >= deadline:
                raise stt.EngineError("timeout")
        if self.error:
            raise stt.EngineError(self.error)
        return {"text": self.text, "language": language or "tr", "cost_usd": None}


def make_cfg(tmp, **over):
    cfg = SimpleNamespace(
        socket=os.path.join(tmp, "run", "stt.sock"), recordings=os.path.join(tmp, "rec"),
        socket_uid=None, socket_gid=None, engines=["faster-whisper"], language="tr",
        device="cpu", model="small", model_path=None, compute_type="auto",
        models_dir=os.path.join(tmp, "models"), manifest=None, download=False,
        hub="http://127.0.0.1:1", cpu_threads=0, beam_size=5, vad=True,
        http_base_url=None, http_model=None, http_api_key_env="NEITH_STT_TEST_KEY",
        usd_per_min=None)
    for k, v in over.items():
        setattr(cfg, k, v)
    os.makedirs(cfg.recordings, exist_ok=True)
    return cfg


class ServerCase(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="neith-stt-test-")
        self.addCleanup(lambda: __import__("shutil").rmtree(self.tmp, ignore_errors=True))
        self.stderr = io.StringIO()
        redirect = contextlib.redirect_stderr(self.stderr)
        redirect.__enter__()
        self.addCleanup(redirect.__exit__, None, None, None)

    def start(self, engines, **over):
        self.cfg = make_cfg(self.tmp, **over)
        self.server = stt.SttServer(self.cfg, engines)
        thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        thread.start()

        def stop():
            self.server.shutdown()
            self.server.server_close()
        self.addCleanup(stop)
        return self.server

    def rec(self, rel, ms=1000):
        path = os.path.join(self.cfg.recordings, rel)
        write_wav(path, ms)
        return path

    def ask(self, req, timeout=10):
        return stt.client(self.cfg.socket, req, timeout)

    def raw(self, data, timeout=10):
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
            sock.settimeout(timeout)
            sock.connect(self.cfg.socket)
            sock.sendall(data)
            sock.shutdown(socket.SHUT_WR)
            buf = b""
            while True:
                chunk = sock.recv(65536)
                if not chunk:
                    return buf
                buf += chunk


class ProtocolTests(ServerCase):
    def test_transcribe_ok_shape(self):
        engine = FakeEngine()
        self.start([engine])
        self.rec("2026-11/abc.wav", ms=2500)
        resp = self.ask({"id": "abc", "path": "2026-11/abc.wav", "language": "tr",
                         "timeout_ms": 60000})
        self.assertEqual(set(resp), RESPONSE_KEYS)
        self.assertTrue(resp["ok"])
        self.assertIsNone(resp["error"])
        self.assertEqual(resp["text"], SENTINEL)
        self.assertEqual(resp["language"], "tr")
        self.assertEqual(resp["audio_ms"], 2500)
        self.assertEqual(resp["engine"], "faster-whisper")
        self.assertEqual(resp["model"], "fake-model")
        self.assertEqual(resp["usage"], {"cost_usd": None})
        self.assertGreaterEqual(resp["duration_ms"], 0)
        self.assertEqual(engine.calls[0][1], "tr")
        self.assertTrue(engine.calls[0][0].endswith("2026-11/abc.wav"))

    def test_language_default_and_detection(self):
        engine = FakeEngine()
        self.start([engine])
        self.rec("a.wav")
        self.assertTrue(self.ask({"id": "1", "path": "a.wav"})["ok"])
        self.assertTrue(self.ask({"id": "2", "path": "a.wav", "language": None})["ok"])
        self.assertTrue(self.ask({"id": "3", "path": "a.wav", "language": "auto"})["ok"])
        self.assertEqual([c[1] for c in engine.calls], ["tr", None, None])

    def test_health(self):
        self.start([FakeEngine()])
        resp = self.ask({"op": "health"})
        self.assertEqual(resp, {"ok": True, "engine": "faster-whisper", "model": "fake-model",
                                "device": "cpu", "error": None})

    def test_health_primary_down_fallback_up(self):
        self.start([FakeEngine(ready=False), FakeEngine(name="openai-compatible")])
        resp = self.ask({"op": "health"})
        self.assertTrue(resp["ok"])
        self.assertEqual(resp["error"], "primary_loading")
        self.start([FakeEngine(ready=False)])
        self.assertFalse(self.ask({"op": "health"})["ok"])

    def test_not_found(self):
        engine = FakeEngine()
        self.start([engine])
        resp = self.ask({"id": "x", "path": "2026-11/missing.wav"})
        self.assertEqual(set(resp), RESPONSE_KEYS)
        self.assertFalse(resp["ok"])
        self.assertEqual(resp["error"], "not_found")
        self.assertEqual(engine.calls, [])

    def test_invalid_requests(self):
        engine = FakeEngine()
        self.start([engine])
        self.rec("ok.wav")
        outside = os.path.join(self.tmp, "outside.wav")
        write_wav(outside, 500)
        os.symlink(outside, os.path.join(self.cfg.recordings, "link.wav"))
        os.makedirs(os.path.join(self.cfg.recordings, "dir.wav"))
        with open(os.path.join(self.cfg.recordings, "junk.wav"), "wb") as f:
            f.write(b"not a wav at all")
        cases = [
            {"id": "a", "path": "/etc/passwd.wav"},
            {"id": "a", "path": "../outside.wav"},
            {"id": "a", "path": "x/../../outside.wav"},
            {"id": "a", "path": "./ok.wav"},
            {"id": "a", "path": "a//ok.wav"},
            {"id": "a", "path": "ok.txt"},
            {"id": "a", "path": "link.wav"},
            {"id": "a", "path": "dir.wav"},
            {"id": "a", "path": "junk.wav"},
            {"id": "a", "path": ""},
            {"id": "a", "path": 7},
            {"id": "a", "path": "ok.wav", "extra": 1},
            {"id": "a b", "path": "ok.wav"},
            {"path": "ok.wav"},
            {"id": "a", "path": "ok.wav", "language": "Turkish"},
            {"id": "a", "path": "ok.wav", "language": 5},
            {"id": "a", "path": "ok.wav", "timeout_ms": 10},
            {"id": "a", "path": "ok.wav", "timeout_ms": 10_000_000},
            {"id": "a", "path": "ok.wav", "timeout_ms": "60000"},
            {"id": "a", "path": "ok.wav", "timeout_ms": True},
            ["not", "an", "object"],
        ]
        for req in cases:
            with self.subTest(req=req):
                resp = self.ask(req)
                self.assertEqual(set(resp), RESPONSE_KEYS)
                self.assertFalse(resp["ok"])
                self.assertEqual(resp["error"], "invalid")
        self.assertEqual(engine.calls, [])

    def test_malformed_and_oversized(self):
        self.start([FakeEngine()])
        for data in (b"{not json\n", b"\xff\xfe\n", b"{\"id\":\"a\"}",
                     b"{\"id\":\"" + b"a" * 5000 + b"\"}\n"):
            with self.subTest(data=data[:20]):
                resp = json.loads(self.raw(data))
                self.assertEqual(resp["error"], "invalid")

    def test_one_request_per_connection(self):
        self.start([FakeEngine()])
        self.rec("a.wav")
        line = json.dumps({"id": "1", "path": "a.wav"}).encode() + b"\n"
        out = self.raw(line + line)
        self.assertEqual(out.count(b"\n"), 1)

    def test_timeout(self):
        self.start([FakeEngine(delay=5)])
        self.rec("a.wav")
        started = time.monotonic()
        resp = self.ask({"id": "t", "path": "a.wav", "timeout_ms": 1000})
        self.assertLess(time.monotonic() - started, 3)
        self.assertEqual(resp["error"], "timeout")
        self.assertFalse(resp["ok"])
        self.assertEqual(resp["audio_ms"], 1000)

    def test_timeout_does_not_try_fallback(self):
        fallback = FakeEngine(name="openai-compatible")
        self.start([FakeEngine(delay=5), fallback])
        self.rec("a.wav")
        resp = self.ask({"id": "t", "path": "a.wav", "timeout_ms": 1000})
        self.assertEqual(resp["error"], "timeout")
        self.assertEqual(fallback.calls, [])

    def test_fallback_chain(self):
        for code in ("engine_unavailable", "failed"):
            with self.subTest(code=code):
                fallback = FakeEngine(name="openai-compatible", model="remote-model")
                self.start([FakeEngine(error=code), fallback])
                self.rec("a.wav")
                resp = self.ask({"id": "f", "path": "a.wav"})
                self.assertTrue(resp["ok"])
                self.assertEqual(resp["engine"], "openai-compatible")
                self.assertEqual(resp["model"], "remote-model")
                self.assertEqual(len(fallback.calls), 1)

    def test_all_engines_down(self):
        self.start([FakeEngine(error="engine_unavailable"),
                    FakeEngine(name="openai-compatible", error="engine_unavailable")])
        self.rec("a.wav")
        resp = self.ask({"id": "d", "path": "a.wav"})
        self.assertFalse(resp["ok"])
        self.assertEqual(resp["error"], "engine_unavailable")
        self.assertEqual(resp["engine"], "openai-compatible")
        self.start([FakeEngine(error="failed")])
        self.rec("a.wav")
        self.assertEqual(self.ask({"id": "d", "path": "a.wav"})["error"], "failed")

    def test_empty_audio_skips_engine(self):
        engine = FakeEngine()
        self.start([engine])
        self.rec("empty.wav", ms=0)
        resp = self.ask({"id": "e", "path": "empty.wav"})
        self.assertTrue(resp["ok"])
        self.assertEqual(resp["text"], "")
        self.assertEqual(resp["audio_ms"], 0)
        self.assertEqual(engine.calls, [])

    def test_socket_mode(self):
        self.start([FakeEngine()])
        mode = os.lstat(self.cfg.socket).st_mode
        self.assertTrue(stat.S_ISSOCK(mode))
        self.assertEqual(stat.S_IMODE(mode), 0o600)

    def test_refuses_to_replace_regular_file(self):
        cfg = make_cfg(self.tmp)
        os.makedirs(os.path.dirname(cfg.socket), exist_ok=True)
        with open(cfg.socket, "w") as f:
            f.write("x")
        with self.assertRaises(SystemExit):
            stt.SttServer(cfg, [FakeEngine()])

    def test_logs_never_contain_text(self):
        self.start([FakeEngine()])
        self.rec("a.wav")
        self.assertEqual(self.ask({"id": "l", "path": "a.wav"})["text"], SENTINEL)
        self.ask({"id": "l2", "path": "missing.wav"})
        logs = self.stderr.getvalue()
        self.assertIn('"action": "transcribe"', logs)
        self.assertNotIn("GIZLI", logs)
        self.assertNotIn("merhaba", logs)
        for line in logs.splitlines():
            json.loads(line)


# ---------------------------------------------------------------------------------------------
# faster-whisper engine with fake CTranslate2 / WhisperModel


class FakeModel:
    def __init__(self, path, device, compute_type, cpu_threads, fail_on=(), delay=0.0):
        if device in fail_on:
            raise RuntimeError("CUDA failed with error no kernel image is available")
        self.path, self.device, self.compute_type = path, device, compute_type
        self.delay = delay
        self.calls = []

    def transcribe(self, path, language, beam_size, vad_filter, condition_on_previous_text):
        self.calls.append((path, language, beam_size, vad_filter))
        time.sleep(self.delay)
        segs = [SimpleNamespace(text=" Merhaba"), SimpleNamespace(text=" Neith.")]
        return iter(segs), SimpleNamespace(language=language or "tr")


class FasterWhisperEngineTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="neith-stt-fw-")
        self.addCleanup(lambda: __import__("shutil").rmtree(self.tmp, ignore_errors=True))
        fake_ct2 = types.ModuleType("ctranslate2")
        fake_ct2.get_cuda_device_count = lambda: self.cuda_count
        fake_ct2.get_supported_compute_types = lambda device: (
            {"float32", "int8", "int8_float32"} if device == "cuda"
            else {"float32", "int8", "int16", "int8_float32"})
        self.cuda_count = 1
        self.addCleanup(sys.modules.pop, "ctranslate2", None)
        sys.modules["ctranslate2"] = fake_ct2
        stderr = contextlib.redirect_stderr(io.StringIO())
        stderr.__enter__()
        self.addCleanup(stderr.__exit__, None, None, None)

    def engine(self, fail_on=(), delay=0.0, **over):
        over = {"model": "auto", "device": "auto", "model_path": self.tmp, **over}
        cfg = make_cfg(self.tmp, **over)
        models = []

        def factory(*a, **kw):
            m = FakeModel(*a, fail_on=fail_on, delay=delay, **kw)
            models.append(m)
            return m
        eng = stt.FasterWhisperEngine(cfg, whisper_factory=factory)
        eng.start()
        self.assertTrue(eng.loaded.wait(5))
        return eng, models

    def test_auto_picks_gpu_model_and_int8_on_pascal(self):
        eng, _ = self.engine()
        self.assertEqual((eng.device, eng.model_name, eng.compute_type),
                         ("cuda", "large-v3-turbo", "int8"))

    def test_gpu_failure_falls_back_to_cpu_small(self):
        eng, _ = self.engine(fail_on=("cuda",))
        self.assertEqual((eng.device, eng.model_name, eng.compute_type), ("cpu", "small", "int8"))

    def test_no_gpu(self):
        self.cuda_count = 0
        eng, _ = self.engine()
        self.assertEqual((eng.device, eng.model_name), ("cpu", "small"))

    def test_forced_cuda_failure_is_unavailable(self):
        eng, _ = self.engine(fail_on=("cuda",), device="cuda")
        self.assertEqual(eng.available(), (False, "model_unavailable"))
        with self.assertRaises(stt.EngineError) as ctx:
            eng.transcribe("x.wav", "tr", time.monotonic() + 1)
        self.assertEqual(ctx.exception.code, "engine_unavailable")

    def test_transcribe_joins_segments(self):
        eng, models = self.engine()
        out = eng.transcribe("x.wav", "tr", time.monotonic() + 5)
        self.assertEqual(out, {"text": "Merhaba Neith.", "language": "tr", "cost_usd": None})
        self.assertEqual(models[-1].calls, [("x.wav", "tr", 5, True)])

    def test_timeout_then_lock_released(self):
        eng, _ = self.engine(delay=1.0)
        with self.assertRaises(stt.EngineError) as ctx:
            eng.transcribe("x.wav", "tr", time.monotonic() + 0.2)
        self.assertEqual(ctx.exception.code, "timeout")
        # The next request waits for the running transcription to finish, then succeeds.
        out = eng.transcribe("x.wav", "tr", time.monotonic() + 5)
        self.assertEqual(out["text"], "Merhaba Neith.")

    def test_missing_model_without_download_is_unavailable(self):
        cfg = make_cfg(self.tmp, model="small", device="cpu", download=False)
        eng = stt.FasterWhisperEngine(cfg, whisper_factory=FakeModel)
        eng.start()
        eng.loaded.wait(5)
        self.assertEqual(eng.available(), (False, "model_unavailable"))

    def test_unpinned_model_refused(self):
        cfg = make_cfg(self.tmp, model="tiny-unpinned", device="cpu")
        eng = stt.FasterWhisperEngine(cfg, whisper_factory=FakeModel)
        eng.start()
        eng.loaded.wait(5)
        self.assertEqual(eng.available(), (False, "model_unavailable"))


# ---------------------------------------------------------------------------------------------
# openai-compatible engine against a fake HTTP server


class FakeTranscriptionAPI(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        srv = self.server
        body = self.rfile.read(int(self.headers["Content-Length"]))
        srv.requests.append({"path": self.path, "headers": dict(self.headers), "body": body})
        if srv.delay:
            time.sleep(srv.delay)
        status, payload = srv.reply
        data = payload if isinstance(payload, bytes) else json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def parse_multipart(headers, body):
    boundary = headers["Content-Type"].split("boundary=")[1].encode()
    parts = {}
    for chunk in body.split(b"--" + boundary)[1:-1]:
        head, _, value = chunk.strip(b"\r\n").partition(b"\r\n\r\n")
        name = head.split(b'name="')[1].split(b'"')[0].decode()
        parts[name] = value
    return parts


class OpenAICompatibleTests(ServerCase):
    def setUp(self):
        super().setUp()
        self.http = http.server.ThreadingHTTPServer(("127.0.0.1", 0), FakeTranscriptionAPI)
        self.http.requests = []
        self.http.reply = (200, {"text": " " + SENTINEL + " "})
        self.http.delay = 0
        threading.Thread(target=self.http.serve_forever, daemon=True).start()
        self.addCleanup(self.http.server_close)
        self.addCleanup(self.http.shutdown)
        self.base = f"http://127.0.0.1:{self.http.server_address[1]}/v1/"
        os.environ.pop("NEITH_STT_TEST_KEY", None)
        self.addCleanup(os.environ.pop, "NEITH_STT_TEST_KEY", None)

    def start_http(self, **over):
        over = {"http_base_url": self.base, "http_model": "whisper-like-1", **over}
        cfg = make_cfg(self.tmp, **over)
        self.start([stt.OpenAICompatibleEngine(cfg)], **over)

    def test_request_shape_and_auth(self):
        os.environ["NEITH_STT_TEST_KEY"] = "sk-test-123"
        self.start_http(usd_per_min=0.006)
        wav = self.rec("2026-11/r1.wav", ms=30000)
        resp = self.ask({"id": "r1", "path": "2026-11/r1.wav", "language": "tr"})
        self.assertTrue(resp["ok"], resp)
        self.assertEqual(resp["text"], SENTINEL)
        self.assertEqual(resp["engine"], "openai-compatible")
        self.assertEqual(resp["model"], "whisper-like-1")
        self.assertEqual(resp["language"], "tr")
        self.assertEqual(resp["usage"], {"cost_usd": 0.003})
        req = self.http.requests[0]
        self.assertEqual(req["path"], "/v1/audio/transcriptions")
        self.assertEqual(req["headers"]["Authorization"], "Bearer sk-test-123")
        parts = parse_multipart(req["headers"], req["body"])
        self.assertEqual(parts["model"], b"whisper-like-1")
        self.assertEqual(parts["language"], b"tr")
        self.assertEqual(parts["response_format"], b"json")
        with open(wav, "rb") as f:
            self.assertEqual(parts["file"], f.read())
        self.assertNotIn("sk-test-123", self.stderr.getvalue())

    def test_no_key_no_auth_header_and_detection(self):
        self.http.reply = (200, {"text": "hello", "language": "english"})
        self.start_http()
        self.rec("a.wav")
        resp = self.ask({"id": "a", "path": "a.wav", "language": None})
        self.assertTrue(resp["ok"])
        self.assertEqual(resp["language"], "en")
        self.assertEqual(resp["usage"], {"cost_usd": None})
        req = self.http.requests[0]
        self.assertNotIn("Authorization", req["headers"])
        self.assertNotIn("language", parse_multipart(req["headers"], req["body"]))

    def test_error_mapping(self):
        cases = [((500, {"error": "x"}), "engine_unavailable"),
                 ((429, {"error": "x"}), "engine_unavailable"),
                 ((401, {"error": "x"}), "engine_unavailable"),
                 ((400, {"error": "x"}), "failed"),
                 ((200, b"<html>"), "failed"),
                 ((200, {"no_text": 1}), "failed")]
        for reply, code in cases:
            with self.subTest(reply=reply):
                self.http.reply = reply
                self.start_http()
                self.rec("a.wav")
                self.assertEqual(self.ask({"id": "a", "path": "a.wav"})["error"], code)

    def test_unreachable_is_unavailable(self):
        self.start_http(http_base_url="http://127.0.0.1:1/v1")
        self.rec("a.wav")
        self.assertEqual(self.ask({"id": "a", "path": "a.wav"})["error"], "engine_unavailable")

    def test_slow_endpoint_times_out(self):
        self.http.delay = 3
        self.start_http()
        self.rec("a.wav")
        started = time.monotonic()
        resp = self.ask({"id": "a", "path": "a.wav", "timeout_ms": 1000})
        self.assertEqual(resp["error"], "timeout")
        self.assertLess(time.monotonic() - started, 2.5)

    def test_not_configured(self):
        self.start_http(http_base_url=None)
        self.assertFalse(self.ask({"op": "health"})["ok"])
        self.rec("a.wav")
        self.assertEqual(self.ask({"id": "a", "path": "a.wav"})["error"], "engine_unavailable")

    def test_local_down_cloud_fallback(self):
        cfg = make_cfg(self.tmp, http_base_url=self.base, http_model="m")
        self.start([FakeEngine(error="engine_unavailable"), stt.OpenAICompatibleEngine(cfg)])
        self.rec("a.wav")
        resp = self.ask({"id": "a", "path": "a.wav"})
        self.assertTrue(resp["ok"])
        self.assertEqual(resp["engine"], "openai-compatible")


# ---------------------------------------------------------------------------------------------
# Pinned model download and configuration


class FakeHub(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_GET(self):
        self.server.hits.append(self.path)
        data = self.server.files.get(self.path)
        if data is None:
            self.send_response(404)
            self.end_headers()
            return
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


class ModelFetchTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="neith-stt-hub-")
        self.addCleanup(lambda: __import__("shutil").rmtree(self.tmp, ignore_errors=True))
        self.hub = http.server.ThreadingHTTPServer(("127.0.0.1", 0), FakeHub)
        self.hub.hits = []
        threading.Thread(target=self.hub.serve_forever, daemon=True).start()
        self.addCleanup(self.hub.server_close)
        self.addCleanup(self.hub.shutdown)
        self.url = f"http://127.0.0.1:{self.hub.server_address[1]}"
        rev = "a" * 40
        content = {"model.bin": b"\x01" * 3000, "config.json": b"{}"}
        self.manifest = {"m": {"repo": "org/m", "revision": rev, "files": {
            fn: {"size": len(b), "sha256": hashlib.sha256(b).hexdigest()}
            for fn, b in content.items()}}}
        self.hub.files = {f"/org/m/resolve/{rev}/{fn}": b for fn, b in content.items()}

    def test_fetch_verifies_and_caches(self):
        d = stt.fetch_model(self.tmp, "m", self.manifest, hub=self.url)
        self.assertTrue(stt.model_ready(self.tmp, "m", self.manifest["m"]))
        with open(os.path.join(d, "model.bin"), "rb") as f:
            self.assertEqual(f.read(), b"\x01" * 3000)
        hits = len(self.hub.hits)
        stt.fetch_model(self.tmp, "m", self.manifest, hub=self.url)
        self.assertEqual(len(self.hub.hits), hits)

    def test_checksum_mismatch_refused(self):
        rev = self.manifest["m"]["revision"]
        self.hub.files[f"/org/m/resolve/{rev}/model.bin"] = b"\x02" * 3000
        with self.assertRaises(ValueError):
            stt.fetch_model(self.tmp, "m", self.manifest, hub=self.url)
        self.assertFalse(stt.model_ready(self.tmp, "m", self.manifest["m"]))
        d = stt.model_dir(self.tmp, "m", self.manifest["m"])
        self.assertFalse(os.path.exists(os.path.join(d, "model.bin")))
        self.assertFalse(os.path.exists(os.path.join(d, "model.bin.part")))

    def test_unpinned_refused(self):
        with self.assertRaises(ValueError):
            stt.fetch_model(self.tmp, "other", self.manifest, hub=self.url)

    def test_committed_manifest_is_pinned(self):
        manifest = stt.load_manifest()
        self.assertIn("small", manifest)
        self.assertIn("large-v3-turbo", manifest)
        for name, entry in manifest.items():
            self.assertRegex(entry["revision"], r"^[0-9a-f]{40}$", name)
            self.assertIn("model.bin", entry["files"])
            for meta in entry["files"].values():
                self.assertRegex(meta["sha256"], r"^[0-9a-f]{64}$")
                self.assertGreater(meta["size"], 0)


class ConfigTests(unittest.TestCase):
    def cfg(self, **envs):
        keys = [k for k in os.environ if k.startswith("NEITH_STT_")]
        saved = {k: os.environ.pop(k) for k in keys}
        os.environ.update(envs)
        try:
            return stt.config_from_env(SimpleNamespace(socket="/tmp/x.sock", recordings=None,
                                                       socket_uid=None, socket_gid=None))
        finally:
            for k in envs:
                os.environ.pop(k, None)
            os.environ.update(saved)

    def test_defaults(self):
        cfg = self.cfg()
        self.assertEqual(cfg.engines, ["faster-whisper"])
        self.assertEqual((cfg.device, cfg.model, cfg.compute_type, cfg.language),
                         ("auto", "auto", "auto", "tr"))
        self.assertEqual(cfg.recordings, "/recordings")

    def test_engine_and_fallback_order(self):
        cfg = self.cfg(NEITH_STT_ENGINE="openai-compatible",
                       NEITH_STT_FALLBACK="faster-whisper, openai-compatible")
        self.assertEqual(cfg.engines, ["openai-compatible", "faster-whisper"])

    def test_unknown_engine(self):
        with self.assertRaises(SystemExit):
            self.cfg(NEITH_STT_ENGINE="some-vendor")
        with self.assertRaises(SystemExit):
            self.cfg(NEITH_STT_DEVICE="tpu")


if __name__ == "__main__":
    unittest.main()
