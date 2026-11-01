"""Atmosphere profiles and the TTS engine chain, including the cloud TTS connector against a
fake HTTP server (ADR 011). No network, no credentials: the "API key" below is a test value.

Run: python3 -m unittest discover -s deploy/telephony/tests -v
"""

import contextlib
import http.server
import io
import json
import math
import os
import struct
import tempfile
import threading
import unittest
import wave

import sys  # noqa: E402
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from test_daemon import FakeAmi, FakeEngines, ServerCase, answered, tel

TEST_KEY = "test-key-not-a-secret"
VOICE = "Voice123abc"


def dbfs(samples):
    return tel.rms_dbfs([s / 32767 for s in samples])


def speech(ms, amp=0.5, hz=440):
    return [int(amp * 32767 * math.sin(2 * math.pi * hz * i / 8000)) for i in range(8 * ms)]


class AtmosphereTests(unittest.TestCase):
    def test_none_is_digital_silence_without_clicks(self):
        out = tel.compose_outbound(speech(200), "none", 500, "seed")
        self.assertEqual(out[:4000], [0] * 4000)
        self.assertEqual(out[4000:5600], speech(200))

    def test_deterministic_per_seed(self):
        for name in ("line", "old-line", "ominous"):
            with self.subTest(name=name):
                a = tel.compose_outbound(speech(300), name, 400, "req-1")
                b = tel.compose_outbound(speech(300), name, 400, "req-1")
                c = tel.compose_outbound(speech(300), name, 400, "req-2")
                self.assertEqual(a, b)
                self.assertNotEqual(a, c)

    def test_profiles_differ(self):
        outs = {name: tel.compose_outbound(speech(100), name, 300, "s")
                for name in ("line", "old-line", "ominous")}
        self.assertEqual(len({tuple(v) for v in outs.values()}), 3)

    def test_layout_click_hiss_speech_tail_click(self):
        pre_ms, speech_ms = 1000, 500
        out = tel.compose_outbound(speech(speech_ms), "line", pre_ms, "layout")
        n = tel.ms_to_n
        total = n(pre_ms) + n(speech_ms) + n(tel.TAIL_MS) + tel.CLICK_SAMPLES \
            + n(tel.END_GAP_MS)
        self.assertEqual(len(out), total)
        self.assertGreater(max(abs(x) for x in out[:tel.CLICK_SAMPLES]), 0.2 * 32767)
        hiss = out[n(100):n(pre_ms)]
        self.assertTrue(-45 <= dbfs(hiss) <= -38, dbfs(hiss))
        self.assertGreater(min(abs(x) for x in hiss[:50] + [1]), -1)  # not digital silence
        self.assertGreater(sum(1 for x in hiss if x != 0), len(hiss) * 0.9)
        end_click = n(pre_ms) + n(speech_ms) + n(tel.TAIL_MS)
        self.assertGreater(max(abs(x) for x in out[end_click:end_click + tel.CLICK_SAMPLES]),
                           0.15 * 32767)
        tail = out[n(pre_ms) + n(speech_ms) + n(20):end_click]
        self.assertTrue(-45 <= dbfs(tail) <= -38, dbfs(tail))

    def test_bed_levels_per_profile(self):
        for name in ("line", "old-line", "ominous"):
            with self.subTest(name=name):
                bed = tel.to_ints(tel.bed(8000 * 5, tel.ATMOSPHERES[name], "lvl"))
                self.assertTrue(-45 <= dbfs(bed) <= -38, (name, dbfs(bed)))

    def test_ominous_waits_longer_and_hums(self):
        line = tel.compose_outbound(speech(100), "line", 1000, "s")
        ominous = tel.compose_outbound(speech(100), "ominous", 1000, "s")
        self.assertEqual(len(ominous) - len(line), tel.ms_to_n(1500))
        hum = tel.hum(tel.HUM_PERIOD * 50, -47)
        self.assertEqual(hum[:tel.HUM_PERIOD], hum[tel.HUM_PERIOD:2 * tel.HUM_PERIOD])

    def test_old_line_crackles(self):
        plain = tel.bed(8000 * 2, dict(tel.ATMOSPHERES["old-line"], crackle_per_s=0), "c")
        crackly = tel.bed(8000 * 2, tel.ATMOSPHERES["old-line"], "c")
        diffs = sum(1 for a, b in zip(plain, crackly) if a != b)
        self.assertTrue(0 < diffs < 8000 * 2 * 0.05, diffs)

    def test_inbound_sounds(self):
        for name in tel.ATMOSPHERES:
            with self.subTest(name=name):
                sounds = tel.inbound_sounds(name)
                self.assertEqual(set(sounds), {"in-intro", "in-bed", "in-end"})
                self.assertEqual(len(sounds["in-bed"]), 8000 * tel.INBOUND_BED_S)
                self.assertEqual(sounds, tel.inbound_sounds(name))
                if name == "none":
                    self.assertFalse(any(sounds["in-bed"]))
                else:
                    self.assertTrue(-45 <= dbfs(sounds["in-bed"]) <= -38)
                    self.assertGreater(max(abs(x) for x in sounds["in-intro"][:48]), 0.2 * 32767)
        with tempfile.TemporaryDirectory() as tmp:
            tel.render_inbound_sounds(tmp, "line")
            self.assertEqual(sorted(os.listdir(tmp)), ["in-bed.wav", "in-end.wav",
                                                       "in-intro.wav"])
            with wave.open(os.path.join(tmp, "in-intro.wav")) as w:
                self.assertEqual((w.getframerate(), w.getnchannels(), w.getsampwidth()),
                                 (8000, 1, 2))

    def test_rng_is_stable(self):
        # Pinned: changing the generator would silently change every audio fixture.
        rng = tel.Rng("neith", "bed")
        self.assertEqual([round(rng.unit(), 12) for _ in range(3)],
                         [0.783048280096, 0.737290914879, 0.24119832033])

    def test_render_with_atmosphere_is_seeded_by_request_id(self):
        with tempfile.TemporaryDirectory() as tmp:
            a = tel.render(FakeEngines(), "Merhaba", "plain", 300, os.path.join(tmp, "a.wav"),
                           atmosphere="line", seed="id-1")
            b = tel.render(FakeEngines(), "Merhaba", "plain", 300, os.path.join(tmp, "b.wav"),
                           atmosphere="line", seed="id-1")
            c = tel.render(FakeEngines(), "Merhaba", "plain", 300, os.path.join(tmp, "c.wav"),
                           atmosphere="line", seed="id-2")
        self.assertEqual(a["sha256"], b["sha256"])
        self.assertNotEqual(a["sha256"], c["sha256"])
        self.assertEqual(a["atmosphere"], "line")
        self.assertAlmostEqual(a["ms"], 300 + 70 + tel.TAIL_MS + 6 + tel.END_GAP_MS, delta=1)


# ---------------------------------------------------------------------------------------------
# Cloud TTS connector


class FakeTts(http.server.BaseHTTPRequestHandler):
    status = 200
    requests = []

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        type(self).requests.append({"path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()},
                                    "body": json.loads(body)})
        if type(self).status != 200:
            self.send_response(type(self).status)
            self.end_headers()
            self.wfile.write(b'{"detail":"nope"}')
            return
        pcm = b"".join(struct.pack("<h", int(9000 * math.sin(2 * math.pi * 300 * i / 16000)))
                       for i in range(16000 // 2))  # 0.5 s at 16 kHz
        self.send_response(200)
        self.send_header("Content-Type", "audio/pcm")
        self.send_header("Content-Length", str(len(pcm)))
        self.end_headers()
        self.wfile.write(pcm)

    def log_message(self, *_args):
        pass


class CloudTtsCase(unittest.TestCase):
    def setUp(self):
        FakeTts.status = 200
        FakeTts.requests = []
        self.http = http.server.ThreadingHTTPServer(("127.0.0.1", 0), FakeTts)
        threading.Thread(target=self.http.serve_forever, daemon=True).start()
        self.cfg = tel.elevenlabs_config_from_env({
            "NEITH_ELEVENLABS_API_KEY": TEST_KEY, "NEITH_ELEVENLABS_VOICE_ID": VOICE,
            "NEITH_ELEVENLABS_BASE_URL": f"http://127.0.0.1:{self.http.server_port}/",
            "NEITH_ELEVENLABS_TIMEOUT_S": "5"})

    def tearDown(self):
        self.http.shutdown()
        self.http.server_close()

    def engines(self, **kw):
        engines = FakeEngines(**kw)
        engines.elevenlabs = self.cfg
        return engines


class CloudTtsTests(CloudTtsCase):
    def test_config_from_env(self):
        self.assertIsNone(tel.elevenlabs_config_from_env({}))
        cfg = tel.elevenlabs_config_from_env({"NEITH_ELEVENLABS_API_KEY": "k"})
        self.assertEqual((cfg["model"], cfg["base_url"]),
                         (tel.ELEVENLABS_DEFAULT_MODEL, tel.ELEVENLABS_DEFAULT_URL))
        self.assertFalse(tel.Engines(elevenlabs=cfg).elevenlabs_available())  # no voice id

    def test_request_shape_and_pcm(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = os.path.join(tmp, "raw.wav")
            tel.elevenlabs_synthesize(self.cfg, "Merhaba Oğuzhan", out)
            with wave.open(out) as w:
                self.assertEqual((w.getframerate(), w.getnframes()), (16000, 8000))
        req = FakeTts.requests[0]
        self.assertEqual(req["path"], f"/v1/text-to-speech/{VOICE}?output_format=pcm_16000")
        self.assertEqual(req["headers"]["xi-api-key"], TEST_KEY)
        self.assertEqual(req["body"], {"text": "Merhaba Oğuzhan",
                                       "model_id": tel.ELEVENLABS_DEFAULT_MODEL})

    def test_chain_order(self):
        engines = self.engines()
        self.assertEqual(engines.chain(), ["piper", "espeak"])
        self.assertEqual(engines.chain("elevenlabs"), ["elevenlabs", "piper", "espeak"])
        self.assertEqual(engines.chain("espeak"), ["espeak"])
        engines.elevenlabs = None
        self.assertEqual(engines.chain("elevenlabs"), ["piper", "espeak"])

    def test_render_through_cloud_engine(self):
        engines = self.engines()
        with tempfile.TemporaryDirectory() as tmp:
            info = tel.render(engines, "Merhaba", "plain", 100, os.path.join(tmp, "a.wav"),
                              engine="elevenlabs")
        self.assertEqual(info["engine"], "elevenlabs")
        self.assertEqual(info["ms"], 600)  # 0.5 s of cloud audio + 100 ms (fake sox)
        self.assertEqual(engines.used, ["elevenlabs"])

    def test_failure_falls_back_and_logs_no_secrets(self):
        for status in (401, 500):
            with self.subTest(status=status):
                FakeTts.status = status
                engines = self.engines()
                stderr = io.StringIO()
                with tempfile.TemporaryDirectory() as tmp, contextlib.redirect_stderr(stderr):
                    info = tel.render(engines, "Gizli 4711", "plain", 0,
                                      os.path.join(tmp, "a.wav"), engine="elevenlabs")
                self.assertEqual(info["engine"], "piper")
                self.assertIn(f"elevenlabs: http {status}", stderr.getvalue())
                self.assertNotIn(TEST_KEY, stderr.getvalue())
                self.assertNotIn("4711", stderr.getvalue())

    def test_unreachable_falls_back(self):
        self.cfg["base_url"] = "http://127.0.0.1:1"
        engines = self.engines(fail_piper=True)
        with tempfile.TemporaryDirectory() as tmp, \
                contextlib.redirect_stderr(io.StringIO()):
            info = tel.render(engines, "x", "plain", 0, os.path.join(tmp, "a.wav"),
                              engine="elevenlabs")
        self.assertEqual(info["engine"], "espeak")
        self.assertEqual(engines.used, ["elevenlabs", "piper", "espeak"])


class CloudTtsServerTests(CloudTtsCase, ServerCase):
    def setUp(self):
        CloudTtsCase.setUp(self)
        ServerCase.setUp(self)

    def tearDown(self):
        ServerCase.tearDown(self)
        CloudTtsCase.tearDown(self)

    def test_engine_per_request_and_default(self):
        engines = self.engines()
        self.start(FakeAmi(scenario=answered()), engines=engines)
        resp = self.call(engine="elevenlabs")
        self.assertEqual((resp["outcome"], resp["engine"], resp["atmosphere"]),
                         ("answered", "elevenlabs", "line"))
        resp = self.call(delivery_id="del-2")
        self.assertEqual(resp["engine"], "piper")
        engines.default = "elevenlabs"
        resp = self.call(delivery_id="del-3")
        self.assertEqual(resp["engine"], "elevenlabs")
        health = self.send({"op": "health"})
        self.assertEqual((health["engine"], health["engines"]["elevenlabs"]),
                         ("elevenlabs", True))
        self.assertNotIn(TEST_KEY, json.dumps(health))


if __name__ == "__main__":
    unittest.main()
