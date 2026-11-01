"""Inbound calls (extension 700), the recordings store and the inbox/ack ops (ADR 011).

Run: python3 -m unittest discover -s deploy/telephony/tests -v
A fake AMI pushes the events Asterisk would send (NeithInbound UserEvent, DTMFEnd, Hangup);
the test writes the spool files MixMonitor would write.
"""

import contextlib
import io
import json
import os
import shutil
import tempfile
import time
import unittest
import wave

import sys  # noqa: E402
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from test_daemon import FakeAmi, ServerCase, answered, call_request, tel, write_tone

UID = "1730000000.1"
CHANNEL = "PJSIP/ht802-1-00000001"


def write_silence(path, ms):
    with wave.open(path, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(8000)
        w.writeframes(b"\x00\x00" * int(8 * ms))


def wait_for(predicate, timeout=6.0):
    end = time.time() + timeout
    while time.time() < end:
        value = predicate()
        if value:
            return value
        time.sleep(0.02)
    return predicate()


class InboundCase(ServerCase):
    def start_inbound(self, max_s=60, silent=False, ms=1500):
        ami = FakeAmi()
        self.spool = os.path.join(self.tmp, "spool")
        os.makedirs(self.spool, exist_ok=True)

        def on_end(uid):  # MixMonitor closes the file when the channel goes away
            self.finish_recording(uid)
        ami.on_end = on_end
        self.silent, self.ms = silent, ms
        self.stderr = io.StringIO()
        self._redirect = contextlib.redirect_stderr(self.stderr)
        self._redirect.__enter__()
        self.start(ami, inbound=True, inbound_max_s=max_s)
        self.assertTrue(wait_for(lambda: self.server.inbound.connected))

    def tearDown(self):
        super().tearDown()
        if getattr(self, "_redirect", None):
            self._redirect.__exit__(None, None, None)

    def begin(self, uid=UID, channel=CHANNEL, endpoint="ht802-1"):
        path = os.path.join(self.spool, uid + ".wav")
        if self.silent:
            write_silence(path, self.ms)
        else:
            write_tone(path, self.ms, lead_ms=200)
        write_tone(os.path.join(self.spool, uid + "-mix.wav"), 100)
        self.ami.channels[channel] = uid
        self.ami.broadcast({"Event": "UserEvent", "UserEvent": "NeithInbound", "Uniqueid": uid,
                            "Channel": channel, "Endpoint": endpoint})
        self.assertTrue(wait_for(lambda: uid in self.server.inbound.calls))

    def dtmf(self, digit, uid=UID, direction="Received"):
        self.ami.broadcast({"Event": "DTMFEnd", "Uniqueid": uid, "Channel": CHANNEL,
                            "Digit": digit, "DurationMs": "120", "Direction": direction})

    def finish_recording(self, uid):
        open(os.path.join(self.spool, uid + ".done"), "w").close()

    def caller_hangs_up(self, uid=UID):
        self.finish_recording(uid)
        self.ami.broadcast({"Event": "Hangup", "Uniqueid": uid, "Channel": CHANNEL,
                            "Cause": "16"})

    def stored(self, count=1):
        return wait_for(lambda: len(self.server.store.inbox()) >= count
                        and self.server.store.inbox())


class InboundFlowTests(InboundCase):
    def test_digits_and_caller_hangup(self):
        self.start_inbound()
        self.begin()
        self.assertEqual(self.server.inbound.status(), {"monitor": True, "active": 1})
        self.dtmf("9")
        self.dtmf("5", direction="Sent")   # Neith's own digits are not the owner's
        self.dtmf("x")                     # garbage is ignored
        time.sleep(0.2)
        self.caller_hangs_up()
        items = self.stored()
        self.assertEqual(len(items), 1)
        meta = items[0]
        self.assertEqual(set(meta), {"id", "endpoint", "started_at", "ended_at", "duration_ms",
                                     "keys", "hangup_by", "audio_sha256", "empty"})
        self.assertEqual((meta["keys"], meta["hangup_by"], meta["endpoint"], meta["empty"]),
                         ("9", "caller", "ht802-1", False))
        self.assertEqual(meta["duration_ms"], 1700)
        self.assertRegex(meta["id"], r"^\d{8}T\d{6}Z-[0-9a-f]{8}$")
        self.assertRegex(meta["started_at"], r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$")
        self.assertLessEqual(meta["started_at"], meta["ended_at"])
        folder = os.path.join(self.cfg.recordings_dir, meta["started_at"][:7])
        wav = os.path.join(folder, meta["id"] + ".wav")
        self.assertEqual(meta["audio_sha256"], tel.sha256_file(wav))
        with wave.open(wav, "rb") as w:
            self.assertEqual((w.getnchannels(), w.getsampwidth(), w.getframerate()),
                             (1, 2, 8000))
        with open(os.path.join(folder, meta["id"] + ".json")) as f:
            self.assertEqual(json.load(f), meta)
        self.assertEqual(os.stat(folder).st_mode & 0o777, 0o700)
        self.assertEqual(os.stat(wav).st_mode & 0o777, 0o600)
        self.assertEqual(os.listdir(self.spool), [])          # spool cleaned
        self.assertEqual(self.ami.redirects, [])              # Neith never ended it
        self.assertFalse(any(("Action", "Originate") in f for f in self.ami.actions))
        self.assertEqual(self.server.inbound.status()["active"], 0)

    def test_hash_ends_the_call(self):
        self.start_inbound()
        self.begin()
        self.dtmf("0")
        self.dtmf("#")
        self.dtmf("7")  # after `#`: the call is ending, nothing more is collected
        meta = self.stored()[0]
        self.assertEqual((meta["keys"], meta["hangup_by"]), ("0#", "caller"))
        self.assertEqual(self.ami.redirects, [(CHANNEL, "neith-in-end")])

    def test_length_limit(self):
        self.start_inbound(max_s=1)
        started = time.time()
        self.begin()
        meta = self.stored()[0]
        self.assertGreaterEqual(time.time() - started, 0.9)
        self.assertEqual((meta["keys"], meta["hangup_by"]), ("", "timeout"))
        self.assertEqual(self.ami.redirects, [(CHANNEL, "neith-in-end")])

    def test_dialplan_backstop_counts_as_timeout(self):
        self.start_inbound(max_s=1)
        self.begin(channel="")  # no channel name: Neith cannot redirect, Asterisk ends it
        time.sleep(1.2)
        self.caller_hangs_up()
        meta = self.stored()[0]
        self.assertEqual(meta["hangup_by"], "timeout")

    def test_silence_is_stored_but_flagged_empty(self):
        self.start_inbound(silent=True, ms=3000)
        self.begin()
        self.caller_hangs_up()
        meta = self.stored()[0]
        self.assertTrue(meta["empty"])
        self.assertEqual(meta["duration_ms"], 3000)

    def test_short_speech_is_empty(self):
        self.start_inbound(ms=300)
        self.begin()
        self.caller_hangs_up()
        self.assertTrue(self.stored()[0]["empty"])

    def test_missing_done_marker_imports_after_grace(self):
        original = tel.DONE_GRACE_S
        tel.DONE_GRACE_S = 0.3
        try:
            self.start_inbound()
            self.begin()
            self.ami.broadcast({"Event": "Hangup", "Uniqueid": UID, "Cause": "16"})
            meta = self.stored()[0]
        finally:
            tel.DONE_GRACE_S = original
        self.assertEqual(meta["hangup_by"], "caller")

    def test_recording_made_while_daemon_was_down_is_recovered(self):
        spool = os.path.join(self.tmp, "spool")
        os.makedirs(spool)
        write_tone(os.path.join(spool, "1720000000.7.wav"), 1000)
        open(os.path.join(spool, "1720000000.7.done"), "w").close()
        self.start_inbound()
        meta = self.stored()[0]
        self.assertTrue(meta["recovered"])
        self.assertEqual((meta["keys"], meta["endpoint"], meta["duration_ms"]),
                         ("", "unknown", 1000))
        self.assertEqual(os.listdir(spool), [])

    def test_bad_uniqueid_is_ignored(self):
        self.start_inbound()
        self.ami.broadcast({"Event": "UserEvent", "UserEvent": "NeithInbound",
                            "Uniqueid": "../../etc", "Channel": CHANNEL, "Endpoint": "x"})
        time.sleep(0.2)
        self.assertEqual(self.server.inbound.calls, {})

    def test_outbound_call_waits_while_owner_speaks(self):
        self.start_inbound()
        self.ami.scenario = answered()
        self.begin(endpoint="lab-1")
        resp = self.send(call_request())
        self.assertEqual((resp["outcome"], resp["error"]), ("unavailable", "line_busy"))
        self.caller_hangs_up()
        self.stored()
        resp = self.send(call_request(id="req-2", delivery_id="del-2"))
        self.assertEqual(resp["outcome"], "answered")

    def test_monitor_reconnects(self):
        self.start_inbound()

        def logins():
            return sum(1 for f in self.ami.actions if ("Action", "Login") in f)
        before = logins()
        self.ami.drop_connections()
        self.assertTrue(wait_for(lambda: logins() > before and self.server.inbound.connected,
                                 timeout=8))
        self.begin()            # events after the reconnect are followed as before
        self.dtmf("9")
        self.caller_hangs_up()
        self.assertEqual(self.stored()[0]["keys"], "9")

    def test_logs_carry_no_keys(self):
        self.start_inbound()
        self.begin()
        self.dtmf("4")
        self.caller_hangs_up()
        self.stored()
        lines = [json.loads(line) for line in self.stderr.getvalue().splitlines() if line]
        self.assertTrue(any(line["action"] == "inbound_stored" for line in lines))
        for line in lines:
            self.assertNotIn("keys", line)
            self.assertNotEqual(line.get("digit"), "4")


class StoreTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="store-")

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def add(self, store, i, started=None):
        started = started if started is not None else 1_790_000_000 + i
        meta = {"id": f"rec-{i:03d}", "endpoint": "ht802-1",
                "started_at": tel.iso_utc(started), "ended_at": tel.iso_utc(started + 1),
                "duration_ms": 1000, "keys": "", "hangup_by": "caller", "audio_sha256": None,
                "empty": True}
        return store.add(meta, [0] * 8000)

    def test_inbox_order_limit_and_ack_persistence(self):
        store = tel.Store(self.tmp)
        for i in reversed(range(25)):
            self.add(store, i)
        items = store.inbox()
        self.assertEqual([m["id"] for m in items], [f"rec-{i:03d}" for i in range(20)])
        self.assertTrue(store.ack("rec-000"))
        self.assertTrue(store.ack("rec-000"))          # idempotent
        self.assertFalse(store.ack("rec-999"))
        self.assertEqual(store.inbox()[0]["id"], "rec-001")
        again = tel.Store(self.tmp)                    # restart
        self.assertEqual(again.inbox()[0]["id"], "rec-001")
        self.assertEqual(len(again.inbox(limit=100)), 24)

    def test_month_folders_and_compaction(self):
        store = tel.Store(self.tmp)
        meta = self.add(store, 1, started=1_790_000_000)   # 2026-09
        self.assertTrue(os.path.isfile(os.path.join(self.tmp, "2026-09", meta["id"] + ".wav")))
        store.ack(meta["id"])
        # The core deletes a recording (WAV + JSON): its ack is forgotten at the next start.
        os.unlink(os.path.join(self.tmp, "2026-09", meta["id"] + ".wav"))
        os.unlink(os.path.join(self.tmp, "2026-09", meta["id"] + ".json"))
        tel.Store(self.tmp)
        with open(os.path.join(self.tmp, ".telephony-acked")) as f:
            self.assertEqual(f.read(), "")

    def test_unreadable_meta_is_skipped(self):
        store = tel.Store(self.tmp)
        self.add(store, 1)
        os.makedirs(os.path.join(self.tmp, "2026-01"))
        with open(os.path.join(self.tmp, "2026-01", "broken.json"), "w") as f:
            f.write("{")
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual([m["id"] for m in store.inbox()], ["rec-001"])

    def test_iso_and_speech(self):
        self.assertEqual(tel.iso_utc(0.9996), "1970-01-01T00:00:01.000Z")
        self.assertEqual(tel.speech_ms([0] * 8000), 0)
        self.assertEqual(tel.speech_ms([3000, -3000] * 4000), 1000)


class OpsTests(ServerCase):
    def test_inbox_and_ack_over_the_socket(self):
        self.enterContext(contextlib.redirect_stderr(io.StringIO()))
        self.start(FakeAmi())
        store = self.server.store
        meta = StoreTests.add(None, store, 7)
        resp = self.send({"op": "inbox"})
        self.assertEqual(resp, {"ok": True, "items": [meta]})
        self.assertEqual(self.send({"op": "ack", "id": meta["id"]}), {"ok": True})
        self.assertEqual(self.send({"op": "inbox"}), {"ok": True, "items": []})
        self.assertEqual(self.send({"op": "ack", "id": "nope"}),
                         {"ok": False, "error": "not_found"})
        self.assertEqual(self.send({"op": "ack", "id": "../x"}),
                         {"ok": False, "error": "invalid"})
        self.assertEqual(self.send({"op": "ack"}), {"ok": False, "error": "invalid"})
        self.assertEqual(self.send({"op": "dance"}), {"ok": False, "error": "unknown_op"})


if __name__ == "__main__":
    unittest.main()
