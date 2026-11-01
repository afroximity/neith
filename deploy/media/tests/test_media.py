"""Tests for neith-media.py. Standard library only; no network, devices or credentials.

Run: python3 -m unittest discover -s deploy/media/tests -v
The pure tests (protocol, selection, matching, limiter, cache) run anywhere. The audio tests
need ffmpeg, ffprobe and sox and are skipped without them; they run inside the image:
  docker run --rm -e NEITH_UID=$(id -u) -e NEITH_GID=$(id -g) neith-media:latest \
    python3 -m unittest discover -s /opt/neith-media/tests -v
The local fixture is generated at test time (no audio file is committed); the yt-dlp source is
exercised through a fake yt-dlp program that serves that fixture.
"""

import array
import contextlib
import hashlib
import importlib.util
import io
import json
import math
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import wave
from types import SimpleNamespace

HERE = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location("media", os.path.join(HERE, "..", "neith-media.py"))
media = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(media)

HAVE_TOOLS = all(shutil.which(t) for t in ("ffmpeg", "ffprobe", "sox"))
SECRET_QUERY = "gizlisarki-4417 kuzu"
TITLE = "Kuzu Kuzu Test"
ARTIST = "Fixture Sanatçı"
CLIP_KEYS = {"ok", "clip_id", "path", "title", "artist", "source", "duration_ms", "start_ms",
             "cached", "error"}


def tone_wav(path, segments, rate=16000, channels=2):
    """segments: [(seconds, freq_hz, amplitude)], written as 16-bit PCM WAV."""
    os.makedirs(os.path.dirname(path), exist_ok=True)
    frames = array.array("h")
    t0 = 0
    for seconds, freq, amp in segments:
        n = int(seconds * rate)
        for i in range(n):
            v = int(amp * 32767 * math.sin(2 * math.pi * freq * (t0 + i) / rate))
            frames.extend([v] * channels)
        t0 += n
    if sys.byteorder == "big":
        frames.byteswap()
    with wave.open(path, "wb") as w:
        w.setnchannels(channels)
        w.setsampwidth(2)
        w.setframerate(rate)
        w.writeframes(frames.tobytes())


# Fixture song: 70 s; quiet until 40 s, a loud "chorus" 40..52 s, quiet again.
FIXTURE = [(40, 440, 0.05), (12, 880, 0.6), (18, 523, 0.05)]


def make_fixture_flac(path, segments=FIXTURE, title=TITLE, artist=ARTIST):
    wav = path + ".src.wav"
    tone_wav(wav, segments)
    subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-y", "-i", wav, "-c:a", "flac",
                    "-metadata", f"title={title}", "-metadata", f"artist={artist}", path],
                   check=True)
    os.unlink(wav)


def read_wav(path):
    with wave.open(path, "rb") as w:
        params = (w.getnchannels(), w.getsampwidth(), w.getframerate())
        data = array.array("h")
        data.frombytes(w.readframes(w.getnframes()))
    if sys.byteorder == "big":
        data.byteswap()
    return params, data


def lufs(path):
    err = subprocess.run(["ffmpeg", "-nostdin", "-hide_banner", "-nostats", "-i", path, "-af",
                          "ebur128=framelog=verbose", "-f", "null", "-"],
                         capture_output=True, text=True).stderr
    return float(re.search(r"I:\s+(-?[0-9.]+) LUFS", err[err.rfind("Summary:"):]).group(1))


def sha(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


def make_cfg(tmp, **over):
    cfg = SimpleNamespace(socket=os.path.join(tmp, "run", "media.sock"),
                          media=os.path.join(tmp, "media"), socket_uid=None, socket_gid=None,
                          sources=["local"], target_lufs=-20.0, cache_bytes=1024 ** 3,
                          keep_s=600, ytdlp="yt-dlp", ytdlp_args=[])
    for k, v in over.items():
        setattr(cfg, k, v)
    os.makedirs(os.path.join(cfg.media, "music"), exist_ok=True)
    return cfg


FAKE_YTDLP = r'''#!/usr/bin/env python3
"""Fake yt-dlp: search returns canned entries; a download copies the fixture."""
import json, os, shutil, sys
args = sys.argv[1:]
log = os.environ.get("FAKE_YTDLP_LOG")
if log:
    with open(log, "a") as f:
        f.write(json.dumps(args) + "\n")
if args == ["--version"]:
    print("2099.01.01-fake"); sys.exit(0)
target = args[-1]
if target.startswith("ytsearch"):
    print(json.dumps({"entries": [
        {"id": "LONGMIX0001", "title": "3 Hour Mix", "duration": 10800, "channel": "Mixes"},
        {"id": "dQw4w9WgXcQ", "title": "Fixture Artist - Kuzu Kuzu (Official Video)",
         "duration": 70, "channel": "FixtureVEVO"},
        {"id": "bad id", "title": "x"}]}))
    sys.exit(0)
out = args[args.index("-o") + 1]
vid = target.rsplit("=", 1)[1]
path = out.replace("%(id)s", vid).replace("%(ext)s", "webm")
shutil.copy(os.environ["FAKE_YTDLP_SOURCE"], path)
print(json.dumps({"id": vid, "title": "Fixture Artist - Kuzu Kuzu (Official Video)",
                  "channel": "FixtureVEVO", "duration": 70, "filepath": path}))
'''


class ServiceCase(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="neith-media-test-")
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.stderr = io.StringIO()
        redirect = contextlib.redirect_stderr(self.stderr)
        redirect.__enter__()
        self.addCleanup(redirect.__exit__, None, None, None)

    def start(self, **over):
        self.cfg = make_cfg(self.tmp, **over)
        self.service = media.MediaService(self.cfg)
        self.server = media.MediaServer(self.cfg, self.service)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

        def stop():
            self.server.shutdown()
            self.server.server_close()
        self.addCleanup(stop)
        return self.service

    def ask(self, req, timeout=120):
        return media.client(self.cfg.socket, req, timeout)

    def raw(self, data):
        import socket
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(10)
            s.connect(self.cfg.socket)
            s.sendall(data)
            return json.loads(s.makefile("rb").readline())

    def music(self, name, **kw):
        path = os.path.join(self.cfg.media, "music", name)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        make_fixture_flac(path, **kw)
        return path

    def fake_ytdlp(self, source):
        prog = os.path.join(self.tmp, "fake-yt-dlp")
        with open(prog, "w") as f:
            f.write(FAKE_YTDLP)
        os.chmod(prog, 0o755)
        os.environ["FAKE_YTDLP_SOURCE"] = source
        os.environ["FAKE_YTDLP_LOG"] = os.path.join(self.tmp, "ytdlp.log")
        self.addCleanup(os.environ.pop, "FAKE_YTDLP_SOURCE", None)
        self.addCleanup(os.environ.pop, "FAKE_YTDLP_LOG", None)
        return prog


# ---------------------------------------------------------------------------------------------
# Pure tests (no audio tools)


class PureTests(unittest.TestCase):
    def test_pick_start_loudest_window_after_intro(self):
        blocks = [1.0] * 100
        for i in range(60, 70):
            blocks[i] = 50.0
        self.assertEqual(media.pick_start(blocks, 10), 60)
        # a loud intro is skipped
        blocks[0:10] = [999.0] * 10
        self.assertEqual(media.pick_start(blocks, 10), 60)

    def test_pick_start_short_tracks_and_ties(self):
        self.assertEqual(media.pick_start([1.0] * 20, 30), 0)
        self.assertEqual(media.pick_start([1.0] * 30, 30), 0)
        # 40 s track, 30 s clip: skip shrinks to fit, earliest on ties
        self.assertEqual(media.pick_start([1.0] * 40, 30), 10)
        self.assertEqual(media.pick_start([1.0] * 100, 30), 20)

    def test_fold_and_match(self):
        self.assertEqual(media.fold("Tarkan — Şımarık (İstanbul)"), "tarkan simarik istanbul")
        self.assertEqual(media.match_score("tarkan simarik", "TARKAN Şımarık"), 1.0)
        self.assertEqual(media.match_score("tarkan kuzu", "Tarkan - Dudu"), 0.5)
        self.assertEqual(media.match_score("", "x"), 0.0)

    def test_split_title(self):
        self.assertEqual(media.split_title("Tarkan - Kuzu Kuzu (Official Video)", "TarkanVEVO"),
                         ("Kuzu Kuzu", "Tarkan"))
        self.assertEqual(media.split_title("Kuzu Kuzu", "Tarkan - Topic"),
                         ("Kuzu Kuzu", "Tarkan"))

    def test_soft_limit_bounded_and_monotonic(self):
        knee, ceil = 10 ** (-9 / 20), 10 ** (-3 / 20)
        prev = -1
        for i in range(0, 400):
            x = i / 100
            y = media.soft_limit(x, knee, ceil)
            self.assertLessEqual(y, ceil + 1e-12)
            self.assertGreaterEqual(y, prev)
            prev = y
        self.assertEqual(media.soft_limit(0.1, knee, ceil), 0.1)
        self.assertEqual(media.soft_limit(-5, knee, ceil), -media.soft_limit(5, knee, ceil))

    def test_finish_gain_fades_and_ceiling(self):
        samples = array.array("f", [0.5 if i % 2 else -0.5 for i in range(8000)])
        pcm, gain = media.finish(samples, -26.0, -20.0)
        self.assertAlmostEqual(gain, 6.0)
        self.assertEqual(pcm[0], 0)
        self.assertEqual(pcm[-1], 0)
        self.assertLessEqual(max(abs(v) for v in pcm), int(32767 * 10 ** (-3 / 20)) + 1)
        _pcm, gain = media.finish(samples, -math.inf, -20.0)
        self.assertEqual(gain, 0.0)
        _pcm, gain = media.finish(samples, -90.0, -20.0)
        self.assertEqual(gain, 0.0)

    def test_validate_clip(self):
        ok = media.validate_clip({"op": "clip", "query": "tarkan kuzu kuzu"})
        self.assertEqual((ok["seconds"], ok["start"], ok["source"]), (30, "auto", "any"))
        ok = media.validate_clip({"op": "clip", "query": "x", "start": 12.5, "seconds": 10,
                                  "source": "local"})
        self.assertEqual(ok["start"], 12.5)
        ok = media.validate_clip({"op": "clip", "ref": "yt-dlp:dQw4w9WgXcQ"})
        self.assertEqual(ok["source"], "yt-dlp")
        bad = [{"op": "clip"}, {"op": "clip", "query": ""}, {"op": "clip", "query": "!!"},
               {"op": "clip", "query": "x", "seconds": 61},
               {"op": "clip", "query": "x", "seconds": 2},
               {"op": "clip", "query": "x", "seconds": True},
               {"op": "clip", "query": "x", "start": -1},
               {"op": "clip", "query": "x", "start": "loud"},
               {"op": "clip", "query": "x", "source": "spotify"},
               {"op": "clip", "query": "x", "extra": 1},
               {"op": "clip", "query": "x" * 201},
               {"op": "clip", "ref": "web:abc"},
               {"op": "clip", "ref": "local:a", "source": "yt-dlp"},
               {"op": "clip", "query": "x", "timeout_ms": 10}]
        for req in bad:
            with self.assertRaises(media.Invalid, msg=req):
                media.validate_clip(req)

    def test_evict_lru_keeps_recent(self):
        with tempfile.TemporaryDirectory() as d:
            now = time.time()
            for i, age in enumerate([5000, 4000, 3000, 10]):
                for ext, size in ((".wav", 1000), (".json", 10)):
                    p = os.path.join(d, f"c{i}{ext}")
                    with open(p, "wb") as f:
                        f.write(b"x" * size)
                    os.utime(p, (now - age, now - age))
            freed, total = media.evict([d], 2100, keep_s=600, now=now)
            self.assertEqual(freed, 2020)
            self.assertEqual(sorted(os.listdir(d)), ["c2.json", "c2.wav", "c3.json", "c3.wav"])
            # over the cap, but the only remaining groups are recent: kept
            freed, _ = media.evict([d], 0, keep_s=600, now=now)
            self.assertEqual(sorted(os.listdir(d)), ["c3.json", "c3.wav"])


class ProtocolTests(ServiceCase):
    def test_socket_mode_and_invalid_requests(self):
        self.start()
        self.assertEqual(stat.S_IMODE(os.stat(self.cfg.socket).st_mode), 0o600)
        resp = self.raw(b"not json\n")
        self.assertEqual(set(resp), CLIP_KEYS)
        self.assertEqual(resp["error"], "invalid")
        self.assertEqual(self.ask({"op": "dance"})["error"], "invalid")
        self.assertEqual(self.ask({"op": "clip", "query": "x", "seconds": 999})["error"],
                         "invalid")
        self.assertEqual(self.ask({"op": "search"})["error"], "invalid")
        self.assertEqual(self.raw(b"{" + b" " * 5000 + b"}\n")["error"], "invalid")

    def test_source_disabled(self):
        self.start()
        resp = self.ask({"op": "clip", "query": "tarkan", "source": "yt-dlp"})
        self.assertEqual(resp["error"], "source_disabled")
        self.assertFalse(resp["ok"])
        resp = self.ask({"op": "search", "query": "tarkan", "source": "yt-dlp"})
        self.assertEqual(resp, {"ok": False, "candidates": [], "error": "source_disabled"})

    def test_not_found_on_empty_library(self):
        self.start()
        resp = self.ask({"op": "clip", "query": SECRET_QUERY})
        self.assertEqual(resp["error"], "not_found")
        self.assertNotIn("gizlisarki", self.stderr.getvalue())

    def test_health(self):
        self.start()
        h = self.ask({"op": "health"})
        self.assertEqual(h["sources"], ["local"])
        self.assertIsNone(h["yt_dlp"])
        self.assertEqual(h["ok"], HAVE_TOOLS)


# ---------------------------------------------------------------------------------------------
# Audio tests (ffmpeg, ffprobe, sox)


@unittest.skipUnless(HAVE_TOOLS, "needs ffmpeg, ffprobe and sox (run inside the image)")
class AudioTests(ServiceCase):
    def test_local_clip_end_to_end(self):
        self.start()
        self.music("Fixture/kuzu.flac")
        resp = self.ask({"op": "clip", "query": "kuzu kuzu test", "seconds": 10})
        self.assertTrue(resp["ok"], resp)
        self.assertEqual(set(resp), CLIP_KEYS)
        self.assertEqual((resp["title"], resp["artist"], resp["source"]),
                         (TITLE, ARTIST, "local"))
        self.assertRegex(resp["clip_id"], r"^[0-9a-f]{20}$")
        self.assertEqual(resp["path"], resp["clip_id"] + ".wav")
        # auto: the loudest 10 s window is the chorus at 40..52 s
        self.assertIn(resp["start_ms"], range(40000, 42001, 1000))
        path = os.path.join(self.cfg.media, "clips", resp["path"])
        (channels, width, rate), pcm = read_wav(path)
        self.assertEqual((channels, width, rate), (1, 2, 8000))
        self.assertAlmostEqual(len(pcm) / 8000, 10, delta=0.05)
        self.assertAlmostEqual(resp["duration_ms"], 10000, delta=50)
        # fades: silent edges, full level in the middle
        self.assertLess(max(abs(v) for v in pcm[:8]), 300)
        self.assertLess(max(abs(v) for v in pcm[-8:]), 300)
        self.assertGreater(max(abs(v) for v in pcm[4000:12000]), 3000)
        # loudness at the TTS level, peak under the TTS ceiling (-3 dBFS)
        self.assertAlmostEqual(lufs(path), -20.0, delta=1.0)
        self.assertLessEqual(max(abs(v) for v in pcm), int(32767 * 10 ** (-3 / 20)) + 1)
        # search finds it too
        found = self.ask({"op": "search", "query": "kuzu", "source": "local"})
        self.assertEqual(found["candidates"][0]["ref"], "local:Fixture/kuzu.flac")
        self.assertEqual(found["candidates"][0]["artist"], ARTIST)

    def test_cache_hit_and_determinism(self):
        self.start()
        self.music("kuzu.flac")
        first = self.ask({"op": "clip", "query": "kuzu", "seconds": 8, "start": 3})
        self.assertTrue(first["ok"], first)
        self.assertFalse(first["cached"])
        self.assertEqual(first["start_ms"], 3000)
        path = os.path.join(self.cfg.media, "clips", first["path"])
        digest = sha(path)
        again = self.ask({"op": "clip", "query": "kuzu", "seconds": 8, "start": 3})
        self.assertTrue(again["cached"])
        self.assertEqual(again["clip_id"], first["clip_id"])
        os.unlink(path)
        rebuilt = self.ask({"op": "clip", "ref": "local:kuzu.flac", "seconds": 8, "start": 3})
        self.assertFalse(rebuilt["cached"])
        self.assertEqual(sha(path), digest)
        # a different start is a different clip
        other = self.ask({"op": "clip", "query": "kuzu", "seconds": 8, "start": 4})
        self.assertNotEqual(other["clip_id"], first["clip_id"])
        # a changed source file invalidates
        src = os.path.join(self.cfg.media, "music", "kuzu.flac")
        make_fixture_flac(src, segments=[(30, 330, 0.3)])
        os.utime(src, (time.time() + 5, time.time() + 5))
        changed = self.ask({"op": "clip", "query": "kuzu", "seconds": 8, "start": 3})
        self.assertNotEqual(changed["clip_id"], first["clip_id"])

    def test_band_limit(self):
        """The telephone band limit: out-of-band tones lose at least 20 dB against 1 kHz."""
        mid = self._band_level(1000)
        self.assertLess(self._band_level(100), mid - 20)
        self.assertLess(self._band_level(3900), mid - 20)
        self.assertAlmostEqual(mid, 20 * math.log10(0.5 / math.sqrt(2)), delta=0.5)

    def _band_level(self, src_freq):
        """dB of the band-limited stream before gain, for a 0.5 sine at src_freq."""
        src = os.path.join(self.tmp, f"sine-{src_freq}.f32")
        tone = array.array("f", [0.5 * math.sin(2 * math.pi * src_freq * i / 16000)
                                 for i in range(4 * 16000)])
        with open(src, "wb") as f:
            f.write(tone.tobytes())
        raw = os.path.join(self.tmp, f"band-{src_freq}.f32")
        subprocess.run(media.band_limit_cmd("sox", src, raw), check=True)
        data = array.array("f")
        with open(raw, "rb") as f:
            data.frombytes(f.read())
        mid = data[8000:24000]
        return 20 * math.log10(math.sqrt(sum(v * v for v in mid) / len(mid)) + 1e-12)

    def test_explicit_start_out_of_range(self):
        self.start()
        self.music("kuzu.flac")
        resp = self.ask({"op": "clip", "query": "kuzu", "start": 500})
        self.assertEqual(resp["error"], "invalid")

    def test_short_track_whole_clip(self):
        self.start()
        self.music("short.flac", segments=[(12, 440, 0.4)], title="Kisa", artist="T")
        resp = self.ask({"op": "clip", "query": "kisa", "seconds": 30})
        self.assertTrue(resp["ok"], resp)
        self.assertEqual(resp["start_ms"], 0)
        self.assertAlmostEqual(resp["duration_ms"], 12000, delta=60)

    def test_ytdlp_source_with_fake_program(self):
        fixture = os.path.join(self.tmp, "fixture.flac")
        make_fixture_flac(fixture)
        prog = self.fake_ytdlp(fixture)
        self.start(sources=["local", "yt-dlp"], ytdlp=prog)
        h = self.ask({"op": "health"})
        self.assertEqual((h["ok"], h["sources"], h["yt_dlp"]),
                         (True, ["local", "yt-dlp"], "2099.01.01-fake"))
        found = self.ask({"op": "search", "query": SECRET_QUERY, "source": "yt-dlp"})
        self.assertEqual([c["ref"] for c in found["candidates"]],
                         ["yt-dlp:LONGMIX0001", "yt-dlp:dQw4w9WgXcQ"])
        # any: the local library has no match, so yt-dlp; the 3-hour mix is skipped
        resp = self.ask({"op": "clip", "query": SECRET_QUERY, "seconds": 10})
        self.assertTrue(resp["ok"], resp)
        self.assertEqual((resp["source"], resp["title"], resp["artist"]),
                         ("yt-dlp", "Kuzu Kuzu", "Fixture Artist"))
        self.assertIn(resp["start_ms"], range(40000, 42001, 1000))
        cached_src = os.path.join(self.cfg.media, "cache", "yt-dlp", "dQw4w9WgXcQ.webm")
        self.assertTrue(os.path.isfile(cached_src))
        with open(os.environ["FAKE_YTDLP_LOG"]) as f:
            calls = [json.loads(line) for line in f]
        downloads = [c for c in calls if "-o" in c]
        self.assertEqual(len(downloads), 1)
        self.assertEqual(downloads[0][-2:], ["--", "https://www.youtube.com/watch?v=dQw4w9WgXcQ"])
        self.assertIn("--ignore-config", downloads[0])
        # the second request re-uses the downloaded source and the clip
        again = self.ask({"op": "clip", "ref": "yt-dlp:dQw4w9WgXcQ", "seconds": 10})
        self.assertTrue(again["cached"])
        with open(os.environ["FAKE_YTDLP_LOG"]) as f:
            self.assertEqual(len([1 for line in f if '"-o"' in line]), 1)
        # privacy: neither the query nor the title reaches the log
        logs = self.stderr.getvalue()
        self.assertNotIn("gizlisarki", logs)
        self.assertNotIn("Kuzu", logs)
        self.assertNotIn("youtube", logs)

    def test_local_first_for_any(self):
        fixture = os.path.join(self.tmp, "fixture.flac")
        make_fixture_flac(fixture)
        prog = self.fake_ytdlp(fixture)
        self.start(sources=["local", "yt-dlp"], ytdlp=prog)
        self.music("kuzu.flac")
        resp = self.ask({"op": "clip", "query": "kuzu kuzu", "seconds": 5})
        self.assertEqual(resp["source"], "local")
        self.assertFalse(os.path.exists(os.environ["FAKE_YTDLP_LOG"]))

    def test_cache_cap_evicts_old_clips(self):
        self.start(cache_bytes=200_000, keep_s=0)
        self.music("kuzu.flac")
        ids = []
        for start in (0, 10, 20):
            resp = self.ask({"op": "clip", "query": "kuzu", "seconds": 10, "start": start})
            self.assertTrue(resp["ok"], resp)
            ids.append(resp["clip_id"])
            time.sleep(0.05)
        clips = os.listdir(os.path.join(self.cfg.media, "clips"))
        # each clip is ~160 KB: only the newest fits
        self.assertEqual(sorted(clips), sorted([ids[-1] + ".wav", ids[-1] + ".json"]))
        # the owner's music is never touched
        self.assertTrue(os.path.isfile(os.path.join(self.cfg.media, "music", "kuzu.flac")))

    def test_render_cli(self):
        src = os.path.join(self.tmp, "fixture.flac")
        make_fixture_flac(src)
        out = os.path.join(self.tmp, "out.wav")
        with contextlib.redirect_stdout(io.StringIO()) as buf:
            self.assertEqual(media.main(["render", "--in", src, "--out", out,
                                         "--seconds", "10"]), 0)
        self.assertIn(json.loads(buf.getvalue())["start_ms"], range(40000, 42001, 1000))
        self.assertEqual(read_wav(out)[0], (1, 2, 8000))


if __name__ == "__main__":
    unittest.main()
