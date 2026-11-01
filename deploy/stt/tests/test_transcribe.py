"""Real local transcription through the socket with the faster-whisper engine.

Skipped unless faster-whisper is importable and the pinned model is in the cache (or may be
downloaded: NEITH_STT_TEST_DOWNLOAD=1). Runs inside the image:
  docker run --rm -e NEITH_UID=$(id -u) -e NEITH_GID=$(id -g) -v neith-stt_models:/models \
    neith-stt:latest python3 -m unittest discover -s /opt/neith-stt/tests -v
Model and device follow NEITH_STT_MODEL / NEITH_STT_DEVICE (defaults: auto, so the CPU image
uses `small`). The fixtures are Turkish sentences rendered with the telephony Piper voice
through the telephone chain (8 kHz mono 16-bit, `plain` preset), like a real recording.
"""

import contextlib
import importlib.util
import io
import os
import shutil
import tempfile
import threading
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location("stt", os.path.join(HERE, "..", "neith-stt.py"))
stt = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(stt)

FIXTURES = os.path.join(HERE, "fixtures")
# fixture -> words that must appear (lower-cased, Turkish letters kept).
EXPECT = {
    "tr-5s.wav": ("merhaba", "yarın", "sabah", "hava", "haber"),
    "tr-20s.wav": ("yorgun", "kitap", "yağmur", "pazar", "domates", "peynir", "ekmek",
                   "yürüyüş", "hatırlat"),
}


def have_faster_whisper():
    return importlib.util.find_spec("faster_whisper") is not None


def tr_lower(text):
    return text.replace("I", "ı").replace("İ", "i").lower()


@unittest.skipUnless(have_faster_whisper(), "faster-whisper not installed (run in the image)")
class RealTranscriptionTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.mkdtemp(prefix="neith-stt-real-")
        rec = os.path.join(cls.tmp, "rec", "2026-11")
        os.makedirs(rec)
        for name in EXPECT:
            shutil.copy(os.path.join(FIXTURES, name), rec)
        write_hiss(os.path.join(rec, "hiss.wav"), seconds=4)
        cls.cfg = stt.config_from_env(argparse_ns(os.path.join(cls.tmp, "stt.sock"),
                                                  os.path.join(cls.tmp, "rec")))
        cls.cfg.download = os.environ.get("NEITH_STT_TEST_DOWNLOAD", "0") == "1"
        cls.engine = stt.FasterWhisperEngine(cls.cfg)
        cls.logs = io.StringIO()
        with contextlib.redirect_stderr(cls.logs):
            cls.engine._load()
        if cls.engine.model is None:
            shutil.rmtree(cls.tmp, ignore_errors=True)
            raise unittest.SkipTest("model not available: " + str(cls.engine.load_error)
                                    + " (fetch it: neith-stt.py fetch --model small)")
        cls.server = stt.SttServer(cls.cfg, [cls.engine])
        threading.Thread(target=cls.server.serve_forever, daemon=True).start()

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()
        shutil.rmtree(cls.tmp, ignore_errors=True)

    def ask(self, name):
        with contextlib.redirect_stderr(self.logs):
            return stt.client(self.cfg.socket, {"id": name.replace(".wav", ""),
                                                "path": "2026-11/" + name, "language": "tr",
                                                "timeout_ms": 120000}, 130)

    def test_turkish_fixtures(self):
        for name, words in EXPECT.items():
            with self.subTest(fixture=name):
                resp = self.ask(name)
                self.assertTrue(resp["ok"], resp["error"])
                self.assertEqual(resp["engine"], "faster-whisper")
                self.assertEqual(resp["language"], "tr")
                self.assertEqual(resp["model"], self.engine.model_name)
                self.assertGreater(resp["audio_ms"], 4000)
                text = tr_lower(resp["text"])
                missing = [w for w in words if w not in text]
                self.assertEqual(missing, [], "missing words in transcript")
                print(f"\n  {name}: audio {resp['audio_ms']} ms, took {resp['duration_ms']} ms "
                      f"({self.engine.model_name}, {self.engine.device}, "
                      f"{self.engine.compute_type})")

    def test_line_hiss_is_not_hallucinated(self):
        # An owner who lifts the handset and says nothing: the transcript must stay empty
        # (Whisper is known to invent subtitle credits on silence; the VAD filter prevents it).
        with contextlib.redirect_stderr(self.logs):
            resp = stt.client(self.cfg.socket, {"id": "hiss", "path": "2026-11/hiss.wav"}, 130)
        self.assertTrue(resp["ok"])
        self.assertEqual(resp["text"], "")

    def test_language_detection(self):
        with contextlib.redirect_stderr(self.logs):
            resp = stt.client(self.cfg.socket, {"id": "detect", "path": "2026-11/tr-5s.wav",
                                                "language": None}, 130)
        self.assertTrue(resp["ok"])
        self.assertEqual(resp["language"], "tr")

    def test_health_reports_device(self):
        resp = stt.client(self.cfg.socket, {"op": "health"}, 10)
        self.assertTrue(resp["ok"])
        self.assertIn(resp["device"], ("cpu", "cuda"))

    def test_logs_never_contain_text(self):
        self.ask("tr-5s.wav")
        logs = tr_lower(self.logs.getvalue())
        for word in ("merhaba", "yarın", "domates"):
            self.assertNotIn(word, logs)


def write_hiss(path, seconds, rate=8000):
    """Low deterministic noise around -45 dBFS, like an open telephone line."""
    import random
    import struct
    import wave
    rnd = random.Random(7)
    with wave.open(path, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(rate)
        w.writeframes(b"".join(struct.pack("<h", int(rnd.gauss(0, 180)))
                               for _ in range(rate * seconds)))


def argparse_ns(sock, rec):
    from types import SimpleNamespace
    return SimpleNamespace(socket=sock, recordings=rec, socket_uid=None, socket_gid=None)


if __name__ == "__main__":
    unittest.main()
