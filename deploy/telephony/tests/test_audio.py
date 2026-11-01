"""Audio regression test: the real pipeline (Piper fahrettin-medium + sox, pinned in the
image) must reproduce the recorded fixture byte for byte.

Runs inside the telephony image (lab/run-lab.sh does this):
  docker run --rm --entrypoint python3 -w /opt/neith-telephony neith-telephony:lab \
    -m unittest discover -s tests -p test_audio.py
Skipped where Piper, the voice or sox are missing (e.g. on the host).

Decision (ADR 009): byte-identical, not tolerance-based. Piper with noise_scale = 0 and
noise_w = 0 plus sox -R -D (repeatable, no dither) gave identical bytes across runs and with
1 or 20 CPUs. On a mismatch the failure message also reports the envelope correlation, so a
toolchain change that only shifts rounding is easy to tell from a real regression;
regenerate the fixture deliberately (README) after reviewing such a change.
"""

import hashlib
import importlib.util
import math
import os
import shutil
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import audiocheck  # noqa: E402

_spec = importlib.util.spec_from_file_location(
    "telephony", os.path.join(HERE, "..", "neith-telephony.py"))
tel = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(tel)

FIXTURE = os.path.join(HERE, "fixtures", "merhaba-robot-1.wav")
FIXTURE_TEXT = "Merhaba Oğuzhan. Ben Neith. Saat dokuz, hava açık."
FIXTURE_PRESET = "robot-1"
FIXTURE_PRE_SILENCE_MS = 1200
FIXTURE_SEED = "fixture"  # the daemon seeds the atmosphere with the request id
ATMOSPHERE_FIXTURES = {a: os.path.join(HERE, "fixtures", f"merhaba-robot-1-{a}.wav")
                       for a in ("line", "old-line", "ominous")}
PIPER = "/opt/piper/piper"
VOICE = "/opt/neith-voice/voice.onnx"


def sha(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


@unittest.skipUnless(os.access(PIPER, os.X_OK) and os.path.isfile(VOICE)
                     and shutil.which("sox"), "Piper/voice/sox not installed (run in image)")
class AudioRegression(unittest.TestCase):
    def render(self, out, **kw):
        engines = tel.Engines(piper=PIPER, voice=VOICE)
        return tel.render(engines, kw.get("text", FIXTURE_TEXT), kw.get("preset", FIXTURE_PRESET),
                          kw.get("pre", FIXTURE_PRE_SILENCE_MS), out)

    def test_fixture_byte_identical(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = os.path.join(tmp, "out.wav")
            info = self.render(out)
            self.assertEqual(info["engine"], "piper")
            if sha(out) != sha(FIXTURE):
                result = audiocheck.compare(FIXTURE, out, FIXTURE_PRE_SILENCE_MS, 0.98)
                self.fail(f"pipeline output differs from fixture; envelope check: {result}")

    def test_atmosphere_fixtures_byte_identical(self):
        """One fixture per atmosphere profile (ADR 011): click, line hiss under the speech
        and around it, end click; seeded, so the bytes are stable."""
        with tempfile.TemporaryDirectory() as tmp:
            for atmosphere, fixture in ATMOSPHERE_FIXTURES.items():
                with self.subTest(atmosphere=atmosphere):
                    out = os.path.join(tmp, atmosphere + ".wav")
                    engines = tel.Engines(piper=PIPER, voice=VOICE)
                    info = tel.render(engines, FIXTURE_TEXT, FIXTURE_PRESET,
                                      FIXTURE_PRE_SILENCE_MS, out, atmosphere=atmosphere,
                                      seed=FIXTURE_SEED)
                    self.assertEqual((info["engine"], info["atmosphere"]),
                                     ("piper", atmosphere))
                    if sha(out) != sha(fixture):
                        result = audiocheck.compare(fixture, out, 0, 0.98)
                        self.fail(f"{atmosphere}: output differs from fixture; {result}")
                    rate, samples = audiocheck.read_wav(fixture)
                    head = samples[int(rate * 0.1):int(rate * 1.1)]
                    level = 20 * math.log10(math.sqrt(sum(x * x for x in head) / len(head)))
                    self.assertTrue(-45 <= level <= -38, (atmosphere, level))

    def test_format_and_silence(self):
        rate, samples = audiocheck.read_wav(FIXTURE)
        self.assertEqual(rate, 8000)
        env = audiocheck.envelope(rate, samples)
        self.assertGreaterEqual(audiocheck.leading_quiet_ms(env), FIXTURE_PRE_SILENCE_MS - 20)
        peak = max(abs(s) for s in samples)
        self.assertAlmostEqual(peak, 10 ** (-3 / 20), delta=0.02)  # normalized to -3 dBFS

    def test_presets_differ_and_are_repeatable(self):
        with tempfile.TemporaryDirectory() as tmp:
            hashes = {}
            for preset in sorted(tel.PRESETS):
                a, b = os.path.join(tmp, preset + "a.wav"), os.path.join(tmp, preset + "b.wav")
                self.render(a, text="Merhaba.", preset=preset, pre=0)
                self.render(b, text="Merhaba.", preset=preset, pre=0)
                self.assertEqual(sha(a), sha(b), preset)
                hashes[preset] = sha(a)
            self.assertEqual(len(set(hashes.values())), len(hashes))

    def test_espeak_fallback(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = os.path.join(tmp, "e.wav")
            engines = tel.Engines(piper="/nonexistent/piper", voice=VOICE)
            info = tel.render(engines, "Merhaba.", "plain", 0, out)
            self.assertEqual(info["engine"], "espeak")
            self.assertGreater(info["ms"], 200)


if __name__ == "__main__":
    unittest.main()
