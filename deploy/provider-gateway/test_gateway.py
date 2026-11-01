"""Unit tests for neith-provider-gateway.py with a fake `claude` (testdata/claude).

Run: python3 -m unittest discover -s deploy/provider-gateway -v
No network, no real `claude`, no credentials.
"""

import argparse
import contextlib
import importlib.util
import io
import json
import os
import shutil
import socket
import stat
import tempfile
import threading
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
FAKE_CLAUDE = os.path.join(HERE, "testdata", "claude")
PERSONA_DIR = os.path.normpath(os.path.join(HERE, "..", "..", "patterns", "persona"))

_spec = importlib.util.spec_from_file_location(
    "gateway", os.path.join(HERE, "neith-provider-gateway.py"))
gw = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(gw)


def make_config(tmp, **overrides):
    workdir = os.path.join(tmp, "work")
    os.makedirs(workdir, exist_ok=True)
    values = dict(claude=FAKE_CLAUDE, model=None, effort=None, config_dir=None,
                  workdir=workdir, persona_dir=PERSONA_DIR,
                  socket=os.path.join(tmp, "run", "provider.sock"), socket_mode=0o600)
    values.update(overrides)
    return argparse.Namespace(**values)


SCHEMA = {"type": "object",
          "properties": {"channel": {"type": "string", "enum": ["receipt-1", "none"]},
                         "text": {"type": "string"}},
          "required": ["channel", "text"], "additionalProperties": False}


def request(prompt="ok merhaba", **overrides):
    req = {"id": "req-1", "persona": "neith", "prompt": prompt, "max_chars": 200,
           "timeout_ms": 10_000}
    req.update(overrides)
    return req


class ParseTests(unittest.TestCase):
    def parse(self, obj):
        return gw.parse_request(json.dumps(obj).encode())

    def test_valid(self):
        self.assertEqual(self.parse(request())["max_chars"], 200)

    def test_rejections(self):
        cases = {
            "bad_fields": request(extra=1),
            "bad_id": request(id="../x"),
            "bad_persona": request(persona="../../etc/passwd"),
            "bad_prompt": request(prompt="   "),
            "bad_max_chars": request(max_chars=True),
            "bad_timeout_ms": request(timeout_ms=10),
        }
        for code, obj in cases.items():
            with self.assertRaises(gw.BadRequest) as ctx:
                self.parse(obj)
            self.assertEqual(str(ctx.exception), code)
        with self.assertRaises(gw.BadRequest):
            self.parse(request(prompt="x" * (gw.MAX_PROMPT_CHARS + 1)))
        with self.assertRaises(gw.BadRequest):
            gw.parse_request(b"{not json")

    def test_schema_is_optional_and_checked(self):
        self.assertEqual(self.parse(request(schema=SCHEMA))["schema"], SCHEMA)
        for bad in ({"type": "string"}, "object", [SCHEMA],
                    {"type": "object", "description": "x" * gw.MAX_SCHEMA_BYTES}):
            with self.assertRaises(gw.BadRequest) as ctx:
                self.parse(request(schema=bad))
            self.assertEqual(str(ctx.exception), "bad_schema")

    def test_parse_json_text(self):
        self.assertEqual(gw.parse_json_text('{"a": 1}'), {"a": 1})
        self.assertEqual(gw.parse_json_text('x\n```json\n{"a": 1}\n```'), {"a": 1})
        self.assertEqual(gw.parse_json_text('<think>{b}</think> sonuç {"a": 1}.'), {"a": 1})
        self.assertIsNone(gw.parse_json_text("[1]"))
        self.assertIsNone(gw.parse_json_text("yok"))

    def test_unknown_persona(self):
        with self.assertRaises(gw.BadRequest):
            gw.load_persona(PERSONA_DIR, "missing")
        self.assertIn("Türkçe", gw.load_persona(PERSONA_DIR, "neith"))

    def test_sanitize(self):
        self.assertEqual(gw.sanitize_text("  a\r\n\x07b\n\n\n\nc  ", 100), "a\nb\n\nc")
        self.assertEqual(gw.sanitize_text("ğşıİĞŞabc", 4), "ğşıİ")


class CommandTests(unittest.TestCase):
    def test_command_flags(self):
        with tempfile.TemporaryDirectory() as tmp:
            cmd = gw.build_command(make_config(tmp, model="sonnet"), "PERSONA")
        self.assertEqual(cmd[:4], [FAKE_CLAUDE, "-p", "--output-format", "json"])
        self.assertNotIn("--bare", cmd)
        for flag in ("--safe-mode", "--strict-mcp-config", "--no-session-persistence",
                     "--disable-slash-commands"):
            self.assertIn(flag, cmd)
        self.assertEqual(cmd[cmd.index("--tools") + 1], "")
        self.assertEqual(cmd[cmd.index("--append-system-prompt") + 1], "PERSONA")
        self.assertEqual(cmd[cmd.index("--model") + 1], "sonnet")
        self.assertNotIn("--json-schema", cmd)

    def test_schema_flag(self):
        with tempfile.TemporaryDirectory() as tmp:
            cmd = gw.build_command(make_config(tmp), "PERSONA", SCHEMA)
        self.assertEqual(json.loads(cmd[cmd.index("--json-schema") + 1]), SCHEMA)

    def test_resolve_claude_from_path(self):
        old = os.environ.get("PATH", "")
        os.environ["PATH"] = os.path.dirname(FAKE_CLAUDE) + os.pathsep + old
        try:
            self.assertEqual(gw.resolve_claude(None), FAKE_CLAUDE)
        finally:
            os.environ["PATH"] = old


class RunTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.config = make_config(self.tmp)
        self.persona = gw.load_persona(PERSONA_DIR, "neith")

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def run_mode(self, prompt, timeout_s=10.0, max_chars=200, config=None, **extra):
        req = request(prompt=prompt, max_chars=max_chars, **extra)
        return gw.run_claude(config or self.config, req, self.persona,
                             time.monotonic() + timeout_s)

    def invocation(self, config=None):
        path = os.path.join((config or self.config).workdir, "invocation.json")
        with open(path, encoding="utf-8") as f:
            return json.load(f)

    def test_ok_parses_result_and_usage(self):
        os.environ["ANTHROPIC_API_KEY"] = "must-not-pass"
        os.environ["NEITH_TEST_SECRET"] = "must-not-pass"
        try:
            ok, text, usage, error = self.run_mode("ok SENTINEL")
        finally:
            del os.environ["ANTHROPIC_API_KEY"], os.environ["NEITH_TEST_SECRET"]
        self.assertTrue(ok, error)
        self.assertEqual(text, "Bugün 31 Ekim.\nHava açık.")
        self.assertEqual(usage["input_tokens"], 123)
        self.assertEqual(usage["output_tokens"], 12)
        self.assertEqual(usage["cost_usd"], 0.0042)
        self.assertEqual(usage["model"], "claude-main")
        inv = self.invocation()
        self.assertNotIn("ok SENTINEL", inv["argv"])  # prompt goes on stdin
        self.assertNotIn("--bare", inv["argv"])
        self.assertNotIn("ANTHROPIC_API_KEY", inv["env"])
        self.assertNotIn("NEITH_TEST_SECRET", inv["env"])
        self.assertEqual(os.path.realpath(inv["cwd"]), os.path.realpath(self.config.workdir))
        self.assertIsNone(inv["config_dir"])

    def test_dedicated_profile(self):
        config = make_config(self.tmp, config_dir=os.path.join(self.tmp, "profile"))
        ok, _, _, _ = self.run_mode("ok", config=config)
        self.assertTrue(ok)
        self.assertEqual(self.invocation(config)["config_dir"], config.config_dir)

    def test_truncates_to_max_chars(self):
        ok, text, _, _ = self.run_mode("long", max_chars=10)
        self.assertTrue(ok)
        self.assertEqual(text, "ğ" * 10)

    def test_error_codes(self):
        for mode, code in (("error", "error"), ("limit", "limit"), ("login", "unavailable"),
                           ("garbage", "protocol"), ("crash", "unavailable")):
            ok, text, usage, error = self.run_mode(mode)
            self.assertFalse(ok, mode)
            self.assertIsNone(text, mode)
            self.assertEqual(error, code, mode)
            self.assertIsNotNone(usage, mode)
        _, _, usage, _ = self.run_mode("limit")
        self.assertEqual(usage["output_tokens"], 12)

    def test_structured_output(self):
        ok, value, usage, error = self.run_mode("json", schema=SCHEMA)
        self.assertTrue(ok, error)
        self.assertEqual(value, {"channel": "none", "text": "Sessizlik."})
        self.assertEqual(usage["output_tokens"], 12)
        argv = self.invocation()["argv"]
        self.assertEqual(json.loads(argv[argv.index("--json-schema") + 1]), SCHEMA)
        ok, value, _, _ = self.run_mode("jsontext", schema=SCHEMA)
        self.assertTrue(ok)
        self.assertEqual(value, {"channel": "receipt-1", "text": "Duydum."})
        ok, value, usage, error = self.run_mode("jsonbad", schema=SCHEMA)
        self.assertEqual((ok, value, error), (False, None, "protocol"))
        self.assertIsNotNone(usage)
        self.assertEqual(self.run_mode("limit", schema=SCHEMA)[3], "limit")

    def test_missing_binary_is_unavailable(self):
        config = make_config(self.tmp, claude=os.path.join(self.tmp, "nope"))
        self.assertEqual(self.run_mode("ok", config=config)[3], "unavailable")

    def test_timeout_kills_process_group(self):
        start = time.monotonic()
        ok, _, usage, error = self.run_mode("sleepchild", timeout_s=1.5)
        took = time.monotonic() - start
        self.assertFalse(ok)
        self.assertEqual(error, "timeout")
        self.assertLess(took, 6)
        self.assertGreaterEqual(usage["duration_ms"], 1400)
        with open(os.path.join(self.config.workdir, "child.pid"), encoding="utf-8") as f:
            pid = int(f.read())
        for _ in range(40):
            if not alive(pid):
                break
            time.sleep(0.05)
        self.assertFalse(alive(pid), "grandchild survived the timeout")


def alive(pid):
    try:
        with open(f"/proc/{pid}/stat", encoding="utf-8") as f:
            return f.read().split(") ")[1].split()[0] != "Z"
    except (FileNotFoundError, IndexError):
        return False


class ServerTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.config = make_config(self.tmp)
        self.stderr = io.StringIO()
        self.redirect = contextlib.redirect_stderr(self.stderr)
        self.redirect.__enter__()
        self.server = gw.Gateway(self.config)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.redirect.__exit__(None, None, None)
        shutil.rmtree(self.tmp, ignore_errors=True)

    def send(self, payload, timeout=15):
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
            sock.settimeout(timeout)
            sock.connect(self.config.socket)
            sock.sendall(payload)
            buf = b""
            while not buf.endswith(b"\n"):
                chunk = sock.recv(8192)
                if not chunk:
                    break
                buf += chunk
        return json.loads(buf)

    def ask(self, **overrides):
        return self.send(json.dumps(request(**overrides)).encode() + b"\n")

    def test_socket_mode(self):
        mode = os.stat(self.config.socket).st_mode
        self.assertTrue(stat.S_ISSOCK(mode))
        self.assertEqual(stat.S_IMODE(mode), 0o600)

    def test_round_trip_and_logs_without_content(self):
        resp = self.ask(prompt="ok SENTINEL-PROMPT-7f3", id="abc-1")
        self.assertEqual(resp["id"], "abc-1")
        self.assertTrue(resp["ok"])
        self.assertEqual(resp["text"], "Bugün 31 Ekim.\nHava açık.")
        self.assertEqual(resp["usage"]["input_tokens"], 123)
        self.assertIsNone(resp["error"])
        logs = self.stderr.getvalue()
        self.assertIn('"id": "abc-1"', logs)
        self.assertIn('"outcome": "ok"', logs)
        self.assertNotIn("SENTINEL", logs)
        self.assertNotIn("Ekim", logs)
        self.assertNotIn("Türkçe", logs)  # persona text

    def test_schema_round_trip_without_content_in_logs(self):
        resp = self.ask(prompt="json SENTINEL-PROMPT-9c1", id="js-1", schema=SCHEMA)
        self.assertTrue(resp["ok"], resp)
        self.assertIsNone(resp["text"])
        self.assertEqual(resp["json"], {"channel": "none", "text": "Sessizlik."})
        text = self.ask(prompt="ok", id="tx-1")
        self.assertIsNone(text["json"])
        logs = self.stderr.getvalue()
        self.assertIn('"output": "json"', logs)
        self.assertNotIn("SENTINEL", logs)
        self.assertNotIn("Sessizlik", logs)
        self.assertEqual(self.ask(schema={"type": "array"})["error"], "bad_request")

    def test_bad_requests(self):
        self.assertEqual(self.send(b"{not json\n")["error"], "bad_request")
        self.assertEqual(self.ask(persona="missing")["error"], "bad_request")
        big = b'{"id":"x","prompt":"' + b"a" * gw.MAX_REQUEST_BYTES + b'"}\n'
        self.assertEqual(self.send(big)["error"], "bad_request")

    def test_queue_serializes_calls(self):
        results = []

        def worker(i):
            results.append(self.ask(prompt="slow", id=f"q-{i}"))

        start = time.monotonic()
        threads = [threading.Thread(target=worker, args=(i,)) for i in range(2)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        self.assertTrue(all(r["ok"] for r in results), results)
        self.assertGreaterEqual(time.monotonic() - start, 2.0)

    def test_busy_when_queue_wait_exceeds_deadline(self):
        first = threading.Thread(target=lambda: self.ask(prompt="sleep", timeout_ms=3000))
        first.start()
        time.sleep(0.3)
        resp = self.ask(prompt="ok", id="late", timeout_ms=1000)
        self.assertFalse(resp["ok"])
        self.assertEqual(resp["error"], "busy")
        first.join()


if __name__ == "__main__":
    unittest.main()
