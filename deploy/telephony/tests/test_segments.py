"""Interactive call segments (ADR 019): validation, rendering, the segment dialplan protocol
against the fake AMI (NeithSeg events, DTMF collect, redirect past the window), and plain
text requests staying exactly as they were.

Run: python3 -m unittest discover -s deploy/telephony/tests -v
"""

import contextlib
import io
import json
import os
import shutil
import tempfile
import threading
import time
import unittest

from test_daemon import (FakeAmi, FakeEngines, ServerCase, call_request, tel, write_tone)

PROMPT = "Beğendin mi? Evet için 1, hayır için 2."
SEGMENTS = [{"tts": "Gizli giriş 4711."}, {"audio": "clips/song.wav"}, {"tts": PROMPT},
            {"collect": {"max_digits": 1, "timeout_s": 3, "valid": "12"}},
            {"tts": "Tamam."}]


def seg_request(segments=None, **overrides):
    req = call_request(**overrides)
    del req["text"]
    req["segments"] = SEGMENTS if segments is None else segments
    return req


def segment_call(holder, durations, presses=(), hangup_in=None, played=True):
    """Fake Asterisk running [neith-segs]: answer, then NeithSeg <i> and `durations[i]`
    seconds of "playback" per segment; a Redirect to r<k> (read from the fake AMI) jumps to
    segment k. `presses` are (segment index, delay into it, digit). `hangup_in` = index: the
    callee hangs up 0.1 s into that segment."""

    def scenario(d, _fields, emit):
        cid = d["ChannelId"]
        variables = [v for k, v in _fields if k == "Variable"]
        n = int([v for v in variables if v.startswith("NEITH_SEGS=")][0].split("=")[1])
        chan = "PJSIP/lab-1-00000009"
        emit({"Event": "Newchannel", "Uniqueid": cid, "Channel": chan}, 0.02)
        emit({"Event": "Newstate", "Uniqueid": cid, "ChannelState": "6"}, 0.02)
        emit({"Event": "OriginateResponse", "ActionID": d["ActionID"], "Response": "Success",
              "Reason": "4", "Uniqueid": cid}, 0.01)
        ami = holder["ami"]
        i = 0
        while i < n:
            seen = len(ami.redirects)
            emit({"Event": "UserEvent", "UserEvent": "NeithSeg", "Uniqueid": cid,
                  "NeithId": "x", "Index": str(i)})
            if hangup_in == i:
                time.sleep(0.1)
                emit({"Event": "Hangup", "Uniqueid": cid, "Cause": "16"})
                return
            for seg, delay, digit in presses:
                if seg == i:
                    threading.Thread(target=lambda dl=delay, dg=digit: emit(
                        {"Event": "DTMFEnd", "Uniqueid": cid, "Digit": dg,
                         "Direction": "Received"}, dl), daemon=True).start()
            end = time.monotonic() + durations[i]
            jumped = None
            while time.monotonic() < end:
                if len(ami.redirects) > seen:
                    target = ami.redirect_exten[-1]
                    jumped = int(target[1:])
                    break
                time.sleep(0.01)
            i = jumped if jumped is not None else i + 1
        if played:
            emit({"Event": "UserEvent", "UserEvent": "NeithPlayed", "Uniqueid": cid,
                  "NeithId": "x", "Status": "SUCCESS"})
        emit({"Event": "Hangup", "Uniqueid": cid, "Cause": "16"}, 0.05)
    return scenario


class SegAmi(FakeAmi):
    """FakeAmi that also remembers the Redirect target extension."""

    def __init__(self, **kw):
        super().__init__(**kw)
        self.redirect_exten = []
        original = self.end_channel

        def end_channel(channel):
            fields = [f for f in self.actions if ("Action", "Redirect") in f]
            if fields:
                self.redirect_exten.append(dict(fields[-1]).get("Exten"))
            return original(channel)
        self.end_channel = end_channel


class ValidationTests(unittest.TestCase):
    endpoints = ["lab-1"]

    def test_valid_segments_are_normalized(self):
        out = tel.validate_call(seg_request([
            {"tts": " Merhaba\n dünya "}, {"audio": "clips/a-b_c.1.wav"}, {"pause_ms": 800},
            {"collect": {}}, {"collect": {"max_digits": 2, "timeout_s": 5, "valid": "1122"}}]),
            self.endpoints)
        self.assertNotIn("text", out)
        self.assertEqual(out["segments"], [
            {"tts": "Merhaba dünya"}, {"audio": "clips/a-b_c.1.wav"}, {"pause_ms": 800},
            {"collect": {"max_digits": 1, "timeout_s": 8, "valid": "0123456789*#"}},
            {"collect": {"max_digits": 2, "timeout_s": 5, "valid": "12"}}])

    def test_plain_text_request_is_unchanged(self):
        out = tel.validate_call(call_request(), self.endpoints)
        self.assertNotIn("segments", out)
        self.assertEqual(out["text"], call_request()["text"])

    def test_segments_win_over_text(self):
        out = tel.validate_call(dict(seg_request(), text="x"), self.endpoints)
        self.assertNotIn("text", out)
        self.assertIn("segments", out)

    def test_rejections(self):
        cases = {
            "bad_segments": seg_request([]),
            "bad_segment": seg_request([{"tts": "a", "pause_ms": 100}]),
            "bad_segment_tts": seg_request([{"tts": " \n "}]),
            "bad_segment_audio": seg_request([{"audio": "clips/../../etc/passwd.wav"}]),
            "bad_segment_pause": seg_request([{"pause_ms": 50}]),
            "bad_segment_collect": seg_request([{"collect": {"valid": "1x"}}]),
            "too_many_collects": seg_request([{"collect": {}}] * 5),
        }
        for code, req in cases.items():
            with self.subTest(code=code):
                with self.assertRaises(tel.Invalid) as ctx:
                    tel.validate_call(req, self.endpoints)
                self.assertEqual(str(ctx.exception), code)
        for bad in ("/etc/x.wav", "music/a.wav", "clips/a.mp3", "clips/.hidden.wav",
                    "clips/sub/a.wav"):
            with self.subTest(audio=bad), self.assertRaises(tel.Invalid):
                tel.validate_call(seg_request([{"audio": bad}]), self.endpoints)
        for collect in ({"max_digits": 0}, {"timeout_s": 31}, {"timeout_s": True},
                        {"valid": ""}, {"extra": 1}):
            with self.subTest(collect=collect), self.assertRaises(tel.Invalid):
                tel.validate_call(seg_request([{"collect": collect}]), self.endpoints)
        with self.assertRaises(tel.Invalid):
            tel.validate_call(seg_request([{"tts": "a"}] * 17), self.endpoints)


class RenderTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="seg-")
        self.media = os.path.join(self.tmp, "media")
        os.makedirs(os.path.join(self.media, "clips"))
        write_tone(os.path.join(self.media, "clips", "song.wav"), 500)
        self.sounds = os.path.join(self.tmp, "sounds")

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def render(self, segments=None, atmosphere="line", seed="s", name="d"):
        segs = tel.validate_segments(SEGMENTS if segments is None else segments)
        return tel.render_segments(FakeEngines(), segs, "plain", 300, self.sounds, name,
                                   atmosphere=atmosphere, seed=seed, media_dir=self.media)

    def test_files_are_cut_from_one_timeline(self):
        info = self.render()
        kinds = [s["kind"] for s in info["segments"]]
        self.assertEqual(kinds, ["tts", "audio", "tts", "collect", "tts"])
        ms = [s["audio_ms"] for s in info["segments"]]
        expected = [10 * len("Gizli giriş 4711."), 500, 10 * len(PROMPT), 3000,
                    10 * len("Tamam.")]
        for got, want in zip(ms, expected):   # the fake engine rounds at 22.05 kHz
            self.assertAlmostEqual(got, want, delta=1)
        _, whole = tel.read_wav_ints(os.path.join(self.sounds, "d.wav"))
        parts = [tel.read_wav_ints(os.path.join(self.sounds, f"d-{i}.wav"))[1]
                 for i in range(5)]
        self.assertEqual(sum(parts, []), whole)
        tail = tel.ms_to_n(tel.TAIL_MS) + tel.CLICK_SAMPLES + tel.ms_to_n(tel.END_GAP_MS)
        self.assertAlmostEqual(len(parts[0]), tel.ms_to_n(300) + tel.ms_to_n(ms[0]), delta=8)
        self.assertAlmostEqual(len(parts[4]), tel.ms_to_n(ms[4]) + tail, delta=8)
        self.assertEqual(info["ms"], int(len(whole) * 1000 / tel.RATE))
        self.assertEqual(info["sha256"], tel.sha256_file(os.path.join(self.sounds, "d.wav")))
        self.assertEqual((info["engine"], info["atmosphere"]), ("piper", "line"))
        # The collect window is line hiss, not digital silence; the clip is audible.
        self.assertGreater(tel.rms_dbfs(parts[3]), -50)
        self.assertGreater(tel.rms_dbfs(parts[1]), -20)

    def test_deterministic_per_seed(self):
        a = self.render(seed="one", name="a")["sha256"]
        b = self.render(seed="one", name="b")["sha256"]
        c = self.render(seed="two", name="c")["sha256"]
        self.assertEqual(a, b)
        self.assertNotEqual(a, c)

    def test_atmosphere_none_is_digital_silence_around_the_voice(self):
        self.render([{"pause_ms": 200}, {"tts": "ab"}], atmosphere="none")
        _, first = tel.read_wav_ints(os.path.join(self.sounds, "d-0.wav"))
        self.assertEqual(set(first), {0})

    def test_clip_errors(self):
        with self.assertRaises(tel.ClipError) as ctx:
            self.render([{"audio": "clips/missing.wav"}])
        self.assertEqual(str(ctx.exception), "clip_not_found")
        os.symlink("/etc/hostname", os.path.join(self.media, "clips", "link.wav"))
        with self.assertRaises(tel.ClipError) as ctx:
            self.render([{"audio": "clips/link.wav"}])
        self.assertEqual(str(ctx.exception), "bad_segment_audio")
        with self.assertRaises(tel.ClipError) as ctx:
            tel.render_segments(FakeEngines(), [{"audio": "clips/song.wav"}], "plain", 0,
                                self.sounds, "x", media_dir=None)
        self.assertEqual(str(ctx.exception), "media_unavailable")

    @unittest.skipUnless(shutil.which("sox"), "sox not installed")
    def test_clip_in_another_format_is_converted(self):
        write_tone(os.path.join(self.media, "clips", "wide.wav"), 400, rate=22050)
        info = self.render([{"audio": "clips/wide.wav"}], atmosphere="none")
        self.assertAlmostEqual(info["segments"][0]["audio_ms"], 400, delta=5)


class SegmentCallTests(ServerCase):
    endpoints = ["lab-1"]

    def start_seg(self, durations, **kw):
        holder = {}
        ami = SegAmi(scenario=segment_call(holder, durations, **kw))
        holder["ami"] = ami
        self.start(ami)
        self.cfg.media_dir = os.path.join(self.tmp, "media")
        os.makedirs(os.path.join(self.cfg.media_dir, "clips"))
        write_tone(os.path.join(self.cfg.media_dir, "clips", "song.wav"), 400)

    def seg_call(self, segments=None, **overrides):
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            resp = self.send(seg_request(segments, **overrides))
        self.logs = stderr.getvalue()
        for secret in ("4711", "Beğendin", "song"):
            self.assertNotIn(secret, self.logs)
        return resp

    def originate(self):
        return [f for f in self.ami.actions if ("Action", "Originate") in f][0]

    def test_press_after_the_prompt_is_collected(self):
        self.start_seg([0.2, 0.2, 0.2, 2.0, 0.2], presses=[(3, 0.3, "1")])
        started = time.monotonic()
        resp = self.seg_call()
        self.assertLess(time.monotonic() - started, 3.5)   # window cut short
        self.assertEqual((resp["outcome"], resp["error"]), ("answered", None))
        self.assertEqual(resp["collected"], "1")
        fields = dict(self.originate())
        self.assertEqual(fields["Context"], "neith-segs")
        variables = [v for k, v in self.originate() if k == "Variable"]
        self.assertIn("NEITH_SEGS=5", variables)
        self.assertIn("NEITH_FILE=neith/" + call_request()["delivery_id"], variables)
        self.assertEqual(self.ami.redirect_exten, ["r4"])
        redirect = dict([f for f in self.ami.actions if ("Action", "Redirect") in f][0])
        self.assertEqual((redirect["Channel"], redirect["Context"]),
                         ("PJSIP/lab-1-00000009", "neith-segs"))
        timings = resp["segments"]
        self.assertEqual([t["kind"] for t in timings],
                         ["tts", "audio", "tts", "collect", "tts"])
        self.assertTrue(all(t["start_ms"] is not None for t in timings))
        self.assertEqual(timings[3]["digits"], "1")
        self.assertLess(timings[3]["end_ms"] - timings[3]["start_ms"], 1500)
        self.assertEqual(timings[3]["audio_ms"], 3000)
        for a, b in zip(timings, timings[1:]):
            self.assertLessEqual(a["start_ms"], b["start_ms"])
            self.assertEqual(a["end_ms"], b["start_ms"])
        everything = json.dumps(self.ami.actions, ensure_ascii=False)
        self.assertNotIn("4711", everything)
        self.assertIn('"collected_count": 1', self.logs)

    def test_no_press_times_out_with_empty_collected(self):
        self.start_seg([0.1, 0.1, 0.1, 1.0, 0.1])
        resp = self.seg_call()
        self.assertEqual((resp["outcome"], resp["error"], resp["collected"]),
                         ("answered", None, ""))
        self.assertEqual(self.ami.redirect_exten, [])
        window = resp["segments"][3]
        self.assertGreaterEqual(window["end_ms"] - window["start_ms"], 900)
        self.assertEqual(window["digits"], "")

    def test_invalid_digits_are_ignored(self):
        self.start_seg([0.1, 0.1, 0.1, 2.0, 0.1],
                       presses=[(3, 0.2, "3"), (3, 0.4, "*"), (3, 0.6, "2")])
        resp = self.seg_call()
        self.assertEqual(resp["collected"], "2")
        self.assertEqual(self.ami.redirect_exten, ["r4"])

    def test_digits_before_the_prompt_do_not_count(self):
        self.start_seg([0.3, 0.3, 0.1, 1.0, 0.1], presses=[(1, 0.1, "1")])
        resp = self.seg_call()
        self.assertEqual(resp["collected"], "")

    def test_press_during_the_prompt_skips_the_window(self):
        self.start_seg([0.1, 0.1, 1.0, 2.0, 0.1], presses=[(2, 0.2, "2")])
        resp = self.seg_call()
        self.assertEqual(resp["collected"], "2")
        self.assertEqual(self.ami.redirect_exten, ["r4"])
        self.assertIsNone(resp["segments"][3]["start_ms"])
        self.assertIsNotNone(resp["segments"][4]["start_ms"])

    def test_multi_digit_window(self):
        segs = [{"tts": "Kaç?"}, {"collect": {"max_digits": 2, "timeout_s": 5, "valid": "0123456789"}}]
        self.start_seg([0.1, 2.0], presses=[(1, 0.2, "4"), (1, 0.4, "2")])
        resp = self.seg_call(segs)
        self.assertEqual(resp["collected"], "42")
        self.assertEqual(self.ami.redirect_exten, ["r2"])

    def test_hangup_during_clip(self):
        self.start_seg([0.1, 1.0, 0.1, 1.0, 0.1], hangup_in=1)
        resp = self.seg_call()
        self.assertEqual((resp["outcome"], resp["error"], resp["collected"]),
                         ("answered", "hangup_during_message", ""))
        timings = resp["segments"]
        self.assertIsNotNone(timings[1]["end_ms"])
        self.assertTrue(all(t["start_ms"] is None for t in timings[2:]))

    def test_missing_clip_is_invalid_before_ringing(self):
        self.start_seg([0.1])
        resp = self.seg_call([{"audio": "clips/nope.wav"}])
        self.assertEqual((resp["outcome"], resp["error"]), ("invalid", "clip_not_found"))
        self.assertEqual((resp["collected"], resp["segments"]), ("", []))
        self.assertFalse(any(("Action", "Originate") in f for f in self.ami.actions))

    def test_whole_call_must_fit_max_call(self):
        self.start_seg([0.1])
        resp = self.seg_call([{"collect": {"timeout_s": 30}}], max_call_s=10)
        self.assertEqual((resp["outcome"], resp["error"]), ("invalid", "audio_too_long"))
        self.assertEqual(resp["segments"][0]["start_ms"], None)

    def test_unregistered_keeps_segment_fields(self):
        self.start_seg([0.1])
        self.ami.states["lab-1"] = "Unavailable"
        resp = self.seg_call()
        self.assertEqual((resp["outcome"], resp["error"]), ("unavailable", "endpoint_unregistered"))
        self.assertEqual(resp["collected"], "")
        self.assertEqual(len(resp["segments"]), 5)


class PlainTextUnchangedTests(ServerCase):
    endpoints = ["lab-1"]

    def test_text_request_has_the_old_shape(self):
        from test_daemon import answered
        self.start(FakeAmi(scenario=answered()))
        resp = self.call()
        self.assertEqual(set(resp), {"id", "outcome", "ring_ms", "talk_ms", "audio_sha256",
                                     "audio_ms", "engine", "atmosphere", "error"})
        originate = [f for f in self.ami.actions if ("Action", "Originate") in f][0]
        self.assertEqual(dict(originate)["Context"], "neith-call")
        variables = [v for k, v in originate if k == "Variable"]
        self.assertEqual([v.split("=")[0] for v in variables],
                         ["NEITH_FILE", "NEITH_ID", "NEITH_MAX_S"])
        sounds = sorted(os.listdir(self.cfg.sounds_dir))
        self.assertEqual(sounds, [call_request()["delivery_id"] + ".wav"])


if __name__ == "__main__":
    unittest.main()
