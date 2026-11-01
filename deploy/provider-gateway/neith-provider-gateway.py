#!/usr/bin/env python3
"""Neith provider gateway for the `claude-code` connector: runs an unmodified model CLI
(`claude -p`) under the owner's own login and serves it to the Neith container over a Unix
socket (ADR 007, ADR 013). It is one connector among several; the core does not know which one
is configured.

Protocol: one newline-delimited JSON request per connection,
  {"id", "persona", "prompt", "max_chars", "timeout_ms", ["schema"]}
answered by one newline-delimited JSON response,
  {"id", "ok", "text", "json", "usage": {"model", "input_tokens", "output_tokens", "cost_usd",
   "duration_ms"}, "error"}.
With `schema` (a JSON Schema object) the CLI is asked for structured output (`--json-schema`)
and the object is returned in `json` (`text` is null); the Rust client validates it.

Rules: Python 3 standard library only. Never reads, copies or logs credentials (the `claude`
binary handles its own login); never logs prompt or response text, only ids, durations, token
counts and outcomes. One `claude` process at a time; others wait in the queue until their own
deadline. On timeout the whole process group is killed.

Usage:
  neith-provider-gateway.py serve --socket PATH --persona-dir DIR --workdir DIR [options]
  neith-provider-gateway.py ask --socket PATH --prompt TEXT [--show-text]
"""

import argparse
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
import threading
import time
import uuid

MAX_REQUEST_BYTES = 64 * 1024
MAX_RESPONSE_BYTES = 64 * 1024
MAX_PROMPT_CHARS = 32 * 1024
MAX_CHARS_LIMIT = 4000
MAX_PERSONA_BYTES = 16 * 1024
MAX_SCHEMA_BYTES = 16 * 1024
MAX_CLI_OUTPUT_BYTES = 1024 * 1024
MIN_TIMEOUT_MS = 1000
MAX_TIMEOUT_MS = 300_000
REQUEST_READ_TIMEOUT_S = 5.0
KILL_GRACE_S = 2.0

IDENT = re.compile(r"^[a-z0-9._-]{1,64}$")
REQUEST_ID = re.compile(r"^[A-Za-z0-9._-]{1,64}$")
REQUEST_KEYS = {"id", "persona", "prompt", "max_chars", "timeout_ms"}
OPTIONAL_KEYS = {"schema"}

# Environment passed to `claude`: enough to find the owner's login and run, nothing else.
PASS_ENV = (
    "HOME", "PATH", "USER", "LOGNAME", "LANG", "LC_ALL", "TZ", "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME",
)


def log(**fields):
    """One JSON line on stderr (journald). Callers pass metadata only, never content."""
    fields = {"ts": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), **fields}
    print(json.dumps(fields, ensure_ascii=True), file=sys.stderr, flush=True)


def sanitize_text(text, max_chars):
    """Plain printable text: CRLF -> LF, control characters dropped, at most two consecutive
    newlines, trimmed, cut to max_chars characters. Mirrors `neith_providers::sanitize_text`."""
    out = []
    newlines = 0
    for c in text.strip():
        if c == "\n":
            newlines += 1
            if newlines > 2:
                continue
        elif c in "\r\t" or ord(c) < 32 or 0x7F <= ord(c) <= 0x9F:
            continue
        else:
            newlines = 0
        out.append(c)
    return "".join(out)[:max_chars].rstrip()


class BadRequest(Exception):
    """Request rejected before running the CLI; the message is a short code."""


def parse_request(raw):
    """Validates one request line (bytes without the newline). Returns a dict."""
    try:
        req = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        raise BadRequest("malformed_request") from None
    if not isinstance(req, dict) or not REQUEST_KEYS <= set(req) <= REQUEST_KEYS | OPTIONAL_KEYS:
        raise BadRequest("bad_fields")
    if not isinstance(req["id"], str) or not REQUEST_ID.match(req["id"]):
        raise BadRequest("bad_id")
    if not isinstance(req["persona"], str) or not IDENT.match(req["persona"]):
        raise BadRequest("bad_persona")
    prompt = req["prompt"]
    if not isinstance(prompt, str) or not prompt.strip() or len(prompt) > MAX_PROMPT_CHARS:
        raise BadRequest("bad_prompt")
    for key, low, high in (("max_chars", 1, MAX_CHARS_LIMIT),
                           ("timeout_ms", MIN_TIMEOUT_MS, MAX_TIMEOUT_MS)):
        value = req[key]
        if isinstance(value, bool) or not isinstance(value, int) or not low <= value <= high:
            raise BadRequest("bad_" + key)
    if "schema" in req:
        schema = req["schema"]
        if not isinstance(schema, dict) or schema.get("type") not in ("object", ["object"]) \
                or len(json.dumps(schema)) > MAX_SCHEMA_BYTES:
            raise BadRequest("bad_schema")
    return req


def load_persona(persona_dir, name):
    path = os.path.join(persona_dir, name + ".md")
    try:
        with open(path, "rb") as f:
            data = f.read(MAX_PERSONA_BYTES + 1)
    except OSError:
        raise BadRequest("unknown_persona") from None
    if len(data) > MAX_PERSONA_BYTES:
        raise BadRequest("persona_too_large")
    return data.decode("utf-8")


def build_command(config, persona_text, schema=None):
    """The `claude` invocation. No `--bare`: it would ignore the subscription login.
    Isolation from the owner's hooks, MCP servers, plugins and CLAUDE.md comes from
    `--safe-mode`, no tools, strict (empty) MCP config, no slash commands, an empty dedicated
    working directory, and optionally a dedicated CLAUDE_CONFIG_DIR profile."""
    cmd = [
        config.claude, "-p",
        "--output-format", "json",
        "--safe-mode",
        "--tools", "",
        "--strict-mcp-config",
        "--disable-slash-commands",
        "--no-session-persistence",
        "--permission-prompts", "none",
        "--append-system-prompt", persona_text,
    ]
    if config.model:
        cmd += ["--model", config.model]
    if config.effort:
        cmd += ["--effort", config.effort]
    if schema is not None:
        cmd += ["--json-schema", json.dumps(schema, ensure_ascii=False, separators=(",", ":"))]
    return cmd


def build_env(config):
    env = {k: os.environ[k] for k in PASS_ENV if k in os.environ}
    env["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"] = "1"
    env["DISABLE_AUTOUPDATER"] = "1"
    if config.config_dir:
        env["CLAUDE_CONFIG_DIR"] = config.config_dir
    return env


def _int(value):
    return value if isinstance(value, int) and not isinstance(value, bool) and value >= 0 else 0


def extract_usage(data, duration_ms):
    usage = data.get("usage") if isinstance(data.get("usage"), dict) else {}
    input_tokens = sum(_int(usage.get(k)) for k in (
        "input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"))
    model = None
    model_usage = data.get("modelUsage")
    if isinstance(model_usage, dict) and model_usage:
        def weight(item):
            v = item[1] if isinstance(item[1], dict) else {}
            return (_int(v.get("outputTokens")), str(item[0]))
        name = max(model_usage.items(), key=weight)[0]
        model = name if isinstance(name, str) and len(name) <= 128 else None
    cost = data.get("total_cost_usd")
    cost = float(cost) if isinstance(cost, (int, float)) and not isinstance(cost, bool) \
        and cost >= 0 else None
    return {
        "model": model,
        "input_tokens": input_tokens,
        "output_tokens": _int(usage.get("output_tokens")),
        "cost_usd": cost,
        "duration_ms": duration_ms,
    }


def classify_error(data):
    """Short error code for a CLI result marked as error. Looks at the text only to classify;
    the text itself is never logged or returned."""
    text = data.get("result") if isinstance(data.get("result"), str) else ""
    status = data.get("api_error_status")
    lowered = text.lower()
    if status == 429 or "limit" in lowered:
        return "limit"
    if status in (401, 403) or "login" in lowered or "api key" in lowered:
        return "unavailable"
    return "error"


def parse_json_text(text):
    """One JSON object from model text: the whole text, a fenced block, or the span from the
    first `{` to the last `}`. Mirrors `neith_providers::schema::parse_json_text`."""
    text = text.strip()
    if text.startswith("<think>") and "</think>" in text:
        text = text.split("</think>", 1)[1].strip()
    candidates = [text]
    if "```" in text:
        body = text.split("```", 1)[1]
        if "\n" in body:
            candidates.append(body.split("\n", 1)[1].split("```", 1)[0])
    first, last = text.find("{"), text.rfind("}")
    if 0 <= first < last:
        candidates.append(text[first:last + 1])
    for candidate in candidates:
        try:
            value = json.loads(candidate)
        except ValueError:
            continue
        if isinstance(value, dict):
            return value
    return None


def extract_json(data):
    """The structured answer of a CLI result: `structured_output` when the CLI enforced the
    schema, else the result text parsed as JSON. None when there is no object."""
    value = data.get("structured_output")
    if isinstance(value, dict):
        return value
    result = data.get("result")
    return parse_json_text(result) if isinstance(result, str) else None


def run_claude(config, req, persona_text, deadline):
    """Runs one CLI call; returns (ok, text, usage, error) for a text request and
    (ok, json_object, usage, error) for a schema request."""
    timeout = deadline - time.monotonic()
    if timeout <= 0:
        return False, None, None, "timeout"
    schema = req.get("schema")
    start = time.monotonic()
    try:
        proc = subprocess.Popen(
            build_command(config, persona_text, schema),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            cwd=config.workdir, env=build_env(config), start_new_session=True,
        )
    except OSError:
        return False, None, None, "unavailable"
    try:
        stdout, _ = proc.communicate(req["prompt"].encode("utf-8"), timeout=timeout)
    except subprocess.TimeoutExpired:
        kill_group(proc)
        duration = int((time.monotonic() - start) * 1000)
        return False, None, empty_usage(duration), "timeout"
    duration = int((time.monotonic() - start) * 1000)
    if len(stdout) > MAX_CLI_OUTPUT_BYTES:
        return False, None, empty_usage(duration), "protocol"
    try:
        data = json.loads(stdout.decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        data = None
    if not isinstance(data, dict):
        # No JSON result: the CLI failed before answering (not installed, not logged in, ...).
        code = "unavailable" if proc.returncode != 0 else "protocol"
        return False, None, empty_usage(duration), code
    usage = extract_usage(data, duration)
    if data.get("is_error") or data.get("subtype") != "success" or proc.returncode != 0:
        return False, None, usage, classify_error(data)
    if schema is not None:
        value = extract_json(data)
        if value is None:
            return False, None, usage, "protocol"
        return True, value, usage, None
    result = data.get("result")
    text = sanitize_text(result, req["max_chars"]) if isinstance(result, str) else ""
    if not text:
        return False, None, usage, "protocol"
    return True, text, usage, None


def empty_usage(duration_ms):
    return {"model": None, "input_tokens": 0, "output_tokens": 0, "cost_usd": None,
            "duration_ms": duration_ms}


def kill_group(proc):
    for sig, wait in ((signal.SIGTERM, KILL_GRACE_S), (signal.SIGKILL, None)):
        try:
            os.killpg(proc.pid, sig)
        except ProcessLookupError:
            break
        try:
            proc.wait(timeout=wait)
            break
        except subprocess.TimeoutExpired:
            continue
    try:
        proc.communicate(timeout=KILL_GRACE_S)
    except (subprocess.TimeoutExpired, ValueError, OSError):
        pass


def encode_response(resp):
    line = json.dumps(resp, ensure_ascii=False).encode("utf-8") + b"\n"
    if len(line) > MAX_RESPONSE_BYTES:
        resp = {"id": resp.get("id"), "ok": False, "text": None, "json": None,
                "usage": resp.get("usage"), "error": "protocol"}
        line = json.dumps(resp, ensure_ascii=False).encode("utf-8") + b"\n"
    return line


class Handler(socketserver.StreamRequestHandler):
    def handle(self):
        gateway = self.server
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
                raise BadRequest("request_too_large" if len(raw) > MAX_REQUEST_BYTES
                                 else "incomplete_request")
            req = parse_request(raw[:-1])
            req_id = req["id"]
            persona_text = load_persona(gateway.config.persona_dir, req["persona"])
        except BadRequest as err:
            log(action="rejected", id=req_id, reason=str(err))
            self.reply({"id": req_id, "ok": False, "text": None, "json": None, "usage": None,
                        "error": "bad_request"})
            return
        deadline = received + req["timeout_ms"] / 1000.0
        if not gateway.run_lock.acquire(timeout=max(0.0, deadline - time.monotonic())):
            log(action="call", id=req_id, outcome="busy", duration_ms=0)
            self.reply({"id": req_id, "ok": False, "text": None, "json": None, "usage": None,
                        "error": "busy"})
            return
        try:
            ok, answer, usage, error = run_claude(gateway.config, req, persona_text, deadline)
        finally:
            gateway.run_lock.release()
        usage = usage or empty_usage(0)
        structured = "schema" in req
        log(action="call", id=req_id, outcome="ok" if ok else error, model=usage["model"],
            output="json" if structured else "text", duration_ms=usage["duration_ms"],
            input_tokens=usage["input_tokens"], output_tokens=usage["output_tokens"],
            cost_usd=usage["cost_usd"])
        self.reply({"id": req_id, "ok": ok, "text": None if structured else answer,
                    "json": answer if structured else None, "usage": usage, "error": error})

    def reply(self, resp):
        try:
            self.connection.settimeout(REQUEST_READ_TIMEOUT_S)
            self.wfile.write(encode_response(resp))
            self.wfile.flush()
        except OSError:
            log(action="reply_failed", id=resp.get("id"))


class Gateway(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True

    def __init__(self, config):
        self.config = config
        self.run_lock = threading.Lock()
        prepare_socket_path(config.socket)
        old_umask = os.umask(0o177 if config.socket_mode == 0o600 else 0o117)
        try:
            super().__init__(config.socket, Handler)
        finally:
            os.umask(old_umask)
        os.chmod(config.socket, config.socket_mode)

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


def resolve_claude(value):
    if value:
        return value
    return shutil.which("claude") or os.path.expanduser("~/.local/bin/claude")


def serve(config):
    os.makedirs(config.workdir, mode=0o700, exist_ok=True)
    if os.listdir(config.workdir):
        log(action="warning", reason="workdir_not_empty")
    if config.config_dir:
        os.makedirs(config.config_dir, mode=0o700, exist_ok=True)
    server = Gateway(config)

    def stop(_signum, _frame):
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    log(action="start", socket=config.socket, profile="dedicated" if config.config_dir
        else "default", model=config.model)
    try:
        server.serve_forever()
    finally:
        server.server_close()
        log(action="stop")


def ask(args):
    """Owner-run smoke client: sends one request; prints usage and outcome, not the text
    unless --show-text."""
    req = {"id": str(uuid.uuid4()), "persona": args.persona, "prompt": args.prompt,
           "max_chars": args.max_chars, "timeout_ms": args.timeout_ms}
    if args.schema_file:
        with open(args.schema_file, encoding="utf-8") as f:
            req["schema"] = json.load(f)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(args.timeout_ms / 1000.0 + 5)
        sock.connect(args.socket)
        sock.sendall(json.dumps(req).encode("utf-8") + b"\n")
        buf = b""
        while not buf.endswith(b"\n") and len(buf) <= MAX_RESPONSE_BYTES:
            chunk = sock.recv(8192)
            if not chunk:
                break
            buf += chunk
    resp = json.loads(buf.decode("utf-8"))
    summary = {"ok": resp.get("ok"), "error": resp.get("error"), "usage": resp.get("usage"),
               "text_chars": len(resp.get("text") or ""),
               "json_keys": sorted(resp["json"]) if isinstance(resp.get("json"), dict) else None}
    print(json.dumps(summary, ensure_ascii=False))
    if args.show_text and resp.get("text"):
        print(resp["text"])
    if args.show_text and resp.get("json") is not None:
        print(json.dumps(resp["json"], ensure_ascii=False))
    return 0 if resp.get("ok") else 1


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)
    s = sub.add_parser("serve", help="run the gateway")
    s.add_argument("--socket", required=True)
    s.add_argument("--socket-mode", choices=("0600", "0660"), default="0600")
    s.add_argument("--persona-dir", required=True)
    s.add_argument("--workdir", required=True, help="empty dedicated working directory")
    s.add_argument("--claude", default=None, help="path to the CLI binary (claude)")
    s.add_argument("--config-dir", default=None,
                   help="dedicated CLAUDE_CONFIG_DIR profile (log in once with "
                        "CLAUDE_CONFIG_DIR=... claude auth login)")
    s.add_argument("--model", default=None)
    s.add_argument("--effort", default=None, choices=("low", "medium", "high", "xhigh", "max"))
    a = sub.add_parser("ask", help="send one request (owner smoke test)")
    a.add_argument("--socket", required=True)
    a.add_argument("--prompt", required=True)
    a.add_argument("--persona", default="neith")
    a.add_argument("--max-chars", type=int, default=200)
    a.add_argument("--timeout-ms", type=int, default=60_000)
    a.add_argument("--schema-file", default=None,
                   help="JSON Schema file: ask for structured output")
    a.add_argument("--show-text", action="store_true")
    args = parser.parse_args(argv)
    if args.command == "ask":
        return ask(args)
    args.claude = resolve_claude(args.claude)
    args.socket_mode = int(args.socket_mode, 8)
    for name in ("socket", "persona_dir", "workdir", "config_dir"):
        value = getattr(args, name)
        if value:
            setattr(args, name, os.path.abspath(os.path.expanduser(value)))
    serve(args)
    return 0


if __name__ == "__main__":
    sys.exit(main())
