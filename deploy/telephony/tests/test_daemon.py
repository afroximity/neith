"""Unit tests for neith-telephony.py with a fake AMI server and fake TTS engines.

Run: python3 -m unittest discover -s deploy/telephony/tests -v
No Asterisk, Piper, sox, network or credentials needed (test_audio.py covers the real
pipeline inside the image and is skipped here).
"""

import contextlib
import importlib.util
import io
import json
import math
import os
import shutil
import socket
import stat
import struct
import tempfile
import threading
import time
import unittest
import wave
from types import SimpleNamespace

HERE = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location(
    "telephony", os.path.join(HERE, "..", "neith-telephony.py"))
tel = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(tel)

SECRET = "test-secret"
TEXT = "Merhaba Oğuzhan, gizli mesaj 4711."


# ---------------------------------------------------------------------------------------------
# Fakes


def write_tone(path, ms, rate=8000, lead_ms=0):
    with wave.open(path, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(rate)
        frames = bytearray(b"\x00\x00" * int(rate * lead_ms / 1000))
        for i in range(int(rate * ms / 1000)):
            frames += struct.pack("<h", int(8000 * math.sin(2 * math.pi * 440 * i / rate)))
        w.writeframes(bytes(frames))


class FakeEngines(tel.Engines):
    """Piper and sox replaced by Python: 10 ms of tone per character, then the leading
    silence. `fail_piper` makes the primary engine fail to exercise the fallback."""

    def __init__(self, piper_ok=True, fail_piper=False):
        super().__init__(piper="fake-piper" if piper_ok else None, voice="fake-voice")
        self.fail_piper = fail_piper
        self.used = []

    def piper_available(self):
        return self.piper is not None

    def synthesize(self, engine, text, out_path):
        self.used.append(engine)
        if engine == "elevenlabs":
            return super().synthesize(engine, text, out_path)
        if engine == "piper" and self.fail_piper:
            raise tel.RenderError("piper: exit 1")
        write_tone(out_path, 10 * len(text), rate=22050)

    def post_process(self, src, preset, pre_silence_ms, out_path):
        with wave.open(src, "rb") as w:
            ms = int(w.getnframes() * 1000 / w.getframerate())
        write_tone(out_path, ms, lead_ms=pre_silence_ms)


class FakeAmi:
    """Minimal AMI server. `scenario(originate_fields, emit, server)` runs after each
    Originate; `emit(event_dict, delay_s)` sends an event to that connection."""

    def __init__(self, states=None, scenario=None, secret=SECRET):
        self.states = states if states is not None else {"lab-1": "Not in use",
                                                         "ht802-1": "Unavailable"}
        self.scenario = scenario
        self.secret = secret
        self.actions = []
        self.hangup_requests = []
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(8)
        self.port = self.sock.getsockname()[1]
        self.closed = False
        self.conns = []           # send functions of open connections (events go to all)
        self.channels = {}        # channel name -> Uniqueid (inbound tests)
        self.redirects = []
        self.sockets = []
        self.on_end = None        # callback(uid) when a channel is hung up via AMI
        threading.Thread(target=self._accept, daemon=True).start()

    def broadcast(self, msg):
        for send in list(self.conns):
            send(msg)

    def drop_connections(self):
        for conn in list(self.sockets):
            try:
                conn.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
        self.sockets.clear()
        self.conns.clear()

    def end_channel(self, channel):
        uid = self.channels.get(channel)
        if uid is None:
            return False
        if self.on_end:
            self.on_end(uid)
        self.broadcast({"Event": "Hangup", "Uniqueid": uid, "Channel": channel, "Cause": "16"})
        return True

    def close(self):
        self.closed = True
        self.sock.close()

    def _accept(self):
        while not self.closed:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            threading.Thread(target=self._serve, args=(conn,), daemon=True).start()

    def _serve(self, conn):
        lock = threading.Lock()

        def send(msg):
            data = "".join(f"{k}: {v}\r\n" for k, v in msg.items()) + "\r\n"
            with lock:
                try:
                    conn.sendall(data.encode())
                except OSError:
                    pass

        def emit(msg, delay=0.0):
            if delay:
                time.sleep(delay)
            send(msg)

        conn.sendall(b"Asterisk Call Manager/9.0.0\r\n")
        self.conns.append(send)
        self.sockets.append(conn)
        buf = b""
        chan = {}
        while True:
            try:
                chunk = conn.recv(65536)
            except OSError:
                return
            if not chunk:
                if send in self.conns:
                    self.conns.remove(send)
                return
            buf += chunk
            while b"\r\n\r\n" in buf:
                block, buf = buf.split(b"\r\n\r\n", 1)
                fields = []
                for line in block.decode().split("\r\n"):
                    k, _, v = line.partition(": ")
                    fields.append((k, v))
                d = {}
                for k, v in fields:
                    d.setdefault(k, v)
                self.actions.append(fields)
                action, aid = d.get("Action"), d.get("ActionID")
                if action == "Login":
                    ok = d.get("Secret") == self.secret
                    send({"Response": "Success" if ok else "Error", "ActionID": aid})
                elif action == "PJSIPShowEndpoints":
                    send({"Response": "Success", "ActionID": aid, "EventList": "start"})
                    for name, state in self.states.items():
                        send({"Event": "EndpointList", "ActionID": aid, "ObjectName": name,
                              "DeviceState": state})
                    send({"Event": "EndpointListComplete", "ActionID": aid})
                elif action == "Originate":
                    send({"Response": "Success", "ActionID": aid,
                          "Message": "Originate successfully queued"})
                    chan["id"] = d["ChannelId"]
                    chan["aid"] = aid
                    if self.scenario:
                        threading.Thread(target=self.scenario,
                                         args=(d, fields, emit), daemon=True).start()
                elif action == "Hangup":
                    self.hangup_requests.append(d.get("Channel"))
                    send({"Response": "Success", "ActionID": aid})
                    if not self.end_channel(d.get("Channel")):
                        emit({"Event": "Hangup", "Uniqueid": chan.get("id"), "Cause": "16"})
                elif action == "Redirect":
                    self.redirects.append((d.get("Channel"), d.get("Context")))
                    send({"Response": "Success", "ActionID": aid})
                    self.end_channel(d.get("Channel"))
                elif action == "Logoff":
                    send({"Response": "Goodbye", "ActionID": aid})
                    if send in self.conns:
                        self.conns.remove(send)
                    conn.close()
                    return


def answered(play_status="SUCCESS", hangup=True, talk_s=0.2):
    def scenario(d, _fields, emit):
        cid = d["ChannelId"]
        emit({"Event": "Newchannel", "Uniqueid": cid, "Channel": "PJSIP/lab-1-00000001"},
             0.05)
        emit({"Event": "Newstate", "Uniqueid": cid, "ChannelState": "5"}, 0.05)
        emit({"Event": "Newstate", "Uniqueid": cid, "ChannelState": "6"}, 0.1)
        emit({"Event": "OriginateResponse", "ActionID": d["ActionID"], "Response": "Success",
              "Reason": "4", "Uniqueid": cid}, 0.01)
        if play_status is not None:
            emit({"Event": "UserEvent", "UserEvent": "NeithPlayed", "Uniqueid": cid,
                  "NeithId": "x", "Status": play_status}, talk_s)
        if hangup:
            emit({"Event": "Hangup", "Uniqueid": cid, "Cause": "16"}, 0.05)
    return scenario


def failed(reason, cause=None, hangup_first=False):
    def scenario(d, _fields, emit):
        cid = d["ChannelId"]
        hang = {"Event": "Hangup", "Uniqueid": cid, "Cause": str(cause)}
        resp = {"Event": "OriginateResponse", "ActionID": d["ActionID"], "Response": "Failure",
                "Reason": str(reason), "Uniqueid": cid}
        emit({"Event": "Newchannel", "Uniqueid": cid, "Channel": "PJSIP/lab-1-00000002"},
             0.05)
        first, second = (hang, resp) if hangup_first else (resp, hang)
        emit(first, 0.05)
        if cause is not None:
            emit(second, 0.05)
    return scenario


# ---------------------------------------------------------------------------------------------
# Helpers


def call_request(**overrides):
    req = {"id": "11111111-2222-3333-4444-555555555555",
           "delivery_id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
           "endpoint": "lab-1", "caller_id": "NEITH", "text": TEXT, "preset": "robot-1",
           "pre_silence_ms": 300, "ring_timeout_s": 5, "max_call_s": 10}
    req.update(overrides)
    return req


class ServerCase(unittest.TestCase):
    endpoints = ["ht802-1", "lab-1"]

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="tel-")
        self.ami = None

    def tearDown(self):
        server = getattr(self, "server", None)
        if server:
            server.shutdown()
            server.server_close()
        if self.ami:
            self.ami.close()
        shutil.rmtree(self.tmp, ignore_errors=True)

    def start(self, ami=None, engines=None, ami_port=None, inbound=False, inbound_max_s=60):
        self.ami = ami
        cfg = SimpleNamespace(
            socket=os.path.join(self.tmp, "run", "telephony.sock"), socket_uid=None,
            socket_gid=None, endpoints=self.endpoints,
            sounds_dir=os.path.join(self.tmp, "sounds"), ami_host="127.0.0.1",
            ami_port=ami_port or (ami.port if ami else 1), ami_user="neith",
            ami_secret=SECRET, recordings_dir=os.path.join(self.tmp, "recordings"),
            spool_dir=os.path.join(self.tmp, "spool") if inbound else None,
            inbound_max_s=inbound_max_s)
        os.makedirs(cfg.sounds_dir, exist_ok=True)
        self.engines = engines or FakeEngines()
        self.server = tel.Telephony(cfg, self.engines)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.cfg = cfg
        if inbound:
            self.server.start_inbound()

    def send(self, req, raw=None):
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(30)
            s.connect(self.cfg.socket)
            s.sendall(raw if raw is not None else json.dumps(req).encode() + b"\n")
            buf = b""
            while not buf.endswith(b"\n"):
                chunk = s.recv(8192)
                if not chunk:
                    break
                buf += chunk
        return json.loads(buf)

    def call(self, **overrides):
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            resp = self.send(call_request(**overrides))
        self.logs = stderr.getvalue()
        self.assertNotIn("Oğuzhan", self.logs)
        self.assertNotIn("4711", self.logs)
        return resp


# ---------------------------------------------------------------------------------------------
# Tests


class ValidationTests(unittest.TestCase):
    endpoints = ["ht802-1", "lab-1"]

    def test_valid_with_defaults(self):
        req = call_request()
        for key in ("caller_id", "pre_silence_ms", "ring_timeout_s", "max_call_s"):
            del req[key]
        out = tel.validate_call(req, self.endpoints)
        self.assertEqual(out["caller_id"], "NEITH")
        self.assertEqual(out["pre_silence_ms"], 1200)
        self.assertEqual((out["ring_timeout_s"], out["max_call_s"]), (30, 90))
        self.assertEqual((out["atmosphere"], out["engine"]), ("line", None))

    def test_text_is_one_clean_line(self):
        out = tel.validate_call(call_request(text="  Satır bir\nsatır\tiki\x07 "),
                                self.endpoints)
        self.assertEqual(out["text"], "Satır bir satır iki")

    def test_rejections(self):
        cases = {
            "unknown_fields": call_request(extra=1),
            "bad_id": call_request(id="../x"),
            "bad_delivery_id": call_request(delivery_id="a/b"),
            "bad_endpoint": call_request(endpoint="PJSIP/x"),
            "unknown_endpoint": call_request(endpoint="lab-2"),
            "bad_caller_id": call_request(caller_id="NEITH\r\nAction: Hangup"),
            "unknown_preset": call_request(preset="darth"),
            "bad_text": call_request(text="  \n "),
            "bad_pre_silence_ms": call_request(pre_silence_ms=-1),
            "bad_ring_timeout_s": call_request(ring_timeout_s=True),
            "bad_max_call_s": call_request(max_call_s=10_000),
            "unknown_atmosphere": call_request(atmosphere="cathedral"),
            "unknown_engine": call_request(engine="vendor-x"),
        }
        for code, req in cases.items():
            with self.subTest(code=code):
                with self.assertRaises(tel.Invalid) as ctx:
                    tel.validate_call(req, self.endpoints)
                self.assertEqual(str(ctx.exception), code)
        with self.assertRaises(tel.Invalid):
            tel.validate_call(call_request(text="a" * 1001), self.endpoints)
        tel.validate_call(call_request(text="a" * 1000), self.endpoints)

    def test_sox_command_is_deterministic_and_telephone_band(self):
        cmd = tel.sox_command("sox", "in.wav", "out.wav", "robot-1", 1200)
        self.assertEqual(cmd[1:3], ["-R", "-D"])
        joined = " ".join(cmd)
        for part in ("-r 8000 -c 1 -b 16", "sinc 300-3400", "norm -3", "pad 1.200",
                     "tremolo 40 60"):
            self.assertIn(part, joined)
        self.assertEqual(set(tel.PRESETS) >= {"plain", "robot-1"}, True)

    def test_classify_failure(self):
        self.assertEqual(tel.classify_failure(3, None), "no_answer")
        self.assertEqual(tel.classify_failure(0, None), "no_answer")
        self.assertEqual(tel.classify_failure(0, 17), "busy")
        self.assertEqual(tel.classify_failure(5, 16), "busy")
        self.assertEqual(tel.classify_failure(8, None), "rejected")
        self.assertEqual(tel.classify_failure(1, None), "failed")
        self.assertEqual(tel.classify_failure(4, None), "failed")

    def test_cleanup_sounds(self):
        with tempfile.TemporaryDirectory() as tmp:
            old, new = os.path.join(tmp, "old.wav"), os.path.join(tmp, "new.wav")
            for p in (old, new):
                open(p, "w").close()
            os.utime(old, (time.time() - 2 * 86400,) * 2)
            self.assertEqual(tel.cleanup_sounds(tmp), 1)
            self.assertEqual(os.listdir(tmp), ["new.wav"])


class RenderTests(unittest.TestCase):
    def test_fallback_to_espeak_when_piper_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            engines = FakeEngines(fail_piper=True)
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                info = tel.render(engines, "Merhaba", "plain", 100, os.path.join(tmp, "a.wav"))
            self.assertEqual(info["engine"], "espeak")
            self.assertEqual(engines.used, ["piper", "espeak"])
            self.assertIn("engine_failed", stderr.getvalue())

    def test_render_reports_duration_and_hash(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = os.path.join(tmp, "a.wav")
            info = tel.render(FakeEngines(), "x" * 50, "plain", 200, out)
            self.assertEqual(info["engine"], "piper")
            self.assertEqual(info["ms"], 700)
            self.assertEqual(info["sha256"], tel.sha256_file(out))


class HealthTests(ServerCase):
    def test_health_reports_registration_and_engine(self):
        self.start(FakeAmi())
        resp = self.send({"op": "health"})
        self.assertEqual(resp, {"ok": True, "registered": {"ht802-1": False, "lab-1": True},
                                "engine": "piper",
                                "engines": {"elevenlabs": False, "piper": True, "espeak": True},
                                "inbound": None, "error": None})

    def test_health_without_ami(self):
        self.start(None, engines=FakeEngines(piper_ok=False), ami_port=1)
        with contextlib.redirect_stderr(io.StringIO()):
            resp = self.send({"op": "health"})
        self.assertFalse(resp["ok"])
        self.assertEqual(resp["registered"], {"ht802-1": False, "lab-1": False})
        self.assertEqual(resp["engine"], "espeak")
        self.assertEqual(resp["error"], "ami_unavailable")

    def test_socket_mode(self):
        self.start(FakeAmi())
        self.assertEqual(stat.S_IMODE(os.stat(self.cfg.socket).st_mode), 0o600)


class CallTests(ServerCase):
    def test_answered(self):
        self.start(FakeAmi(scenario=answered()))
        resp = self.call(atmosphere="none")
        self.assertEqual(resp["outcome"], "answered")
        self.assertEqual((resp["engine"], resp["atmosphere"]), ("piper", "none"))
        self.assertIsNone(resp["error"])
        self.assertGreater(resp["ring_ms"], 100)
        self.assertGreater(resp["talk_ms"], 150)
        self.assertEqual(resp["audio_ms"], 300 + 10 * len(TEXT))
        sound = os.path.join(self.cfg.sounds_dir, call_request()["delivery_id"] + ".wav")
        self.assertEqual(resp["audio_sha256"], tel.sha256_file(sound))
        originate = [f for f in self.ami.actions if ("Action", "Originate") in f][0]
        fields = dict(originate)
        self.assertEqual(fields["Channel"], "PJSIP/lab-1")
        self.assertEqual(fields["Context"], "neith-call")
        self.assertEqual(fields["CallerID"], "NEITH <100>")
        self.assertEqual(fields["Timeout"], "5000")
        variables = [v for k, v in originate if k == "Variable"]
        self.assertIn("NEITH_FILE=neith/" + call_request()["delivery_id"], variables)
        self.assertIn("NEITH_MAX_S=10", variables)
        everything = json.dumps(self.ami.actions, ensure_ascii=False)
        self.assertNotIn("Oğuzhan", everything)
        self.assertIn('"outcome": "answered"', self.logs)

    def test_unanswered_outcomes(self):
        cases = [
            (failed(3, 19), "no_answer", None),
            (failed(0, 17), "busy", None),            # 486 before ringing: reason 0
            (failed(0, 17, hangup_first=True), "busy", None),
            (failed(5, 17), "busy", None),
            (failed(8, 34), "rejected", None),
            (failed(1, 38), "failed", "reason_1"),
            (failed(0, None), "no_answer", None),     # no Hangup event at all
        ]
        for scenario, outcome, error in cases:
            with self.subTest(outcome=outcome, scenario=scenario):
                self.start(FakeAmi(scenario=scenario))
                resp = self.call()
                self.assertEqual((resp["outcome"], resp["error"]), (outcome, error))
                self.assertEqual(resp["talk_ms"], 0)
                self.server.shutdown()
                self.server.server_close()
                self.ami.close()
                shutil.rmtree(self.tmp)
                os.makedirs(self.tmp)

    def test_hangup_during_message(self):
        self.start(FakeAmi(scenario=answered(play_status=None)))
        resp = self.call()
        self.assertEqual((resp["outcome"], resp["error"]), ("answered", "hangup_during_message"))

    def test_playback_failed(self):
        self.start(FakeAmi(scenario=answered(play_status="FAILED")))
        resp = self.call()
        self.assertEqual((resp["outcome"], resp["error"]), ("failed", "playback_failed"))

    def test_max_call_enforced_by_neith(self):
        self.start(FakeAmi(scenario=answered(play_status=None, hangup=False)))
        started = time.monotonic()
        resp = self.call(max_call_s=5)
        self.assertLess(time.monotonic() - started, 9)
        self.assertEqual((resp["outcome"], resp["error"]), ("answered", "max_call_exceeded"))
        self.assertEqual(self.ami.hangup_requests, ["PJSIP/lab-1-00000001"])

    def test_unregistered_endpoint_is_unavailable(self):
        self.start(FakeAmi(states={"lab-1": "Unavailable"}))
        resp = self.call()
        self.assertEqual((resp["outcome"], resp["error"]),
                         ("unavailable", "endpoint_unregistered"))
        self.assertIsNotNone(resp["audio_sha256"])

    def test_ami_down_is_unavailable(self):
        self.start(None, ami_port=1)
        resp = self.call()
        self.assertEqual((resp["outcome"], resp["error"]), ("unavailable", "ami_unavailable"))

    def test_ami_login_failure_is_unavailable(self):
        self.start(FakeAmi(secret="other"))
        resp = self.call()
        self.assertEqual((resp["outcome"], resp["error"]), ("unavailable", "ami_unavailable"))

    def test_invalid_request(self):
        self.start(FakeAmi())
        resp = self.call(preset="nope")
        self.assertEqual(resp, {"id": call_request()["id"], "outcome": "invalid",
                                "ring_ms": 0, "talk_ms": 0, "audio_sha256": None,
                                "audio_ms": 0, "engine": None, "atmosphere": None,
                                "error": "unknown_preset"})
        with contextlib.redirect_stderr(io.StringIO()):
            resp = self.send(None, raw=b"not json\n")
        self.assertEqual((resp["outcome"], resp["error"]), ("invalid", "malformed_request"))

    def test_audio_longer_than_max_call_is_invalid(self):
        self.start(FakeAmi(scenario=answered()))
        resp = self.call(text="a" * 700, max_call_s=5, pre_silence_ms=0)
        self.assertEqual((resp["outcome"], resp["error"]), ("invalid", "audio_too_long"))
        self.assertFalse(any(("Action", "Originate") in f for f in self.ami.actions))

    def test_line_busy_when_queue_wait_exceeds_deadline(self):
        self.start(FakeAmi(scenario=answered()))
        original = tel.DEADLINE_SLACK_S
        tel.DEADLINE_SLACK_S = 2.5
        self.server.line.acquire()
        try:
            resp = self.call()
        finally:
            self.server.line.release()
            tel.DEADLINE_SLACK_S = original
        self.assertEqual((resp["outcome"], resp["error"]), ("unavailable", "line_busy"))

    def test_calls_are_serialized(self):
        self.start(FakeAmi(scenario=answered(talk_s=0.5)))
        results = []

        def one(i):
            results.append(self.send(call_request(id=f"req-{i}", delivery_id=f"del-{i}")))
        with contextlib.redirect_stderr(io.StringIO()):
            threads = [threading.Thread(target=one, args=(i,)) for i in range(2)]
            for t in threads:
                t.start()
            for t in threads:
                t.join()
        self.assertEqual([r["outcome"] for r in results], ["answered", "answered"])
        originates = [f for f in self.ami.actions if ("Action", "Originate") in f]
        self.assertEqual(len(originates), 2)

