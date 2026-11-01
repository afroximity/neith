# Provider gateway (M2-03, ADR 007, ADR 013)

Host-side half of the `claude-code` connector, one of several interchangeable model connectors (`disabled`, `fake`, `claude-code`, `openai-compatible`; see `providers/`). The core never knows which one is configured.

A small host process, run under the owner's own login, that executes an unmodified model CLI (here the Claude Code CLI, `claude -p --output-format json`) for the Neith container and answers over a Unix socket. Credentials never leave the host and are never read by this script; the container only sees the socket. Python 3 standard library only. The socket protocol is CLI-independent: a gateway for another subscription CLI can serve the same Rust client.

## What it runs

Per request, one at a time (others queue until their own deadline):

```
claude -p --output-format json --safe-mode --tools "" --strict-mcp-config \
  --disable-slash-commands --no-session-persistence --permission-prompts none \
  --append-system-prompt <patterns/persona/<persona>.md> [--model M] [--effort E] \
  [--json-schema <schema>]
```

The prompt goes on stdin. The process runs in its own session in an empty dedicated working directory, with a minimal environment (`HOME`, `PATH`, locale, XDG dirs; no API keys or other variables), and its whole process group is killed on timeout. `--bare` is deliberately not used: it ignores the subscription login. `--safe-mode` disables the owner's CLAUDE.md, hooks, MCP servers, plugins and skills while keeping the normal login; `--tools ""` leaves the model no tools, so every call is a single turn (`claude` 2.1.316 does not list a `--max-turns` flag).

### Structured output (ADR 013)

A request may carry an optional `schema` (a JSON Schema object, at most 16 KiB). The gateway then passes it to the CLI's `--json-schema` option and answers with the object in `json` (`text` is `null`):

```json
{"id": "…", "persona": "neith", "prompt": "…", "max_chars": 160, "timeout_ms": 60000,
 "schema": {"type": "object", "properties": {…}, "required": […]}}
{"id": "…", "ok": true, "text": null, "json": {…}, "usage": {…}, "error": null}
```

The object is taken from the CLI result's `structured_output` when present, else parsed from the result text (whole text, fenced block, or first `{` to last `}`); no object is `protocol`. The Rust client validates required keys and enums against the schema, so the gateway does not. The prompt also states the schema, so the call still works if a CLI version ignores the option. Text requests have no `schema` key and get `"json": null`.

Optional `--config-dir DIR` sets a dedicated `CLAUDE_CONFIG_DIR` profile. That profile has its own login: run `CLAUDE_CONFIG_DIR=DIR claude auth login` once as the owner before using it. Without it, the gateway uses the owner's default login, isolated by the flags above.

Logs are JSON lines on stderr (journald): ids, outcome, output kind (`text`/`json`), model, duration, token counts, cost. Never prompt, persona, schema-filled values or response text.

## Install (owner, once)

```sh
mkdir -p ~/neith/var/run && chmod 700 ~/neith/var/run
mkdir -p ~/.config/systemd/user
cp ~/neith/deploy/provider-gateway/neith-provider-gateway.service ~/.config/systemd/user/
# edit NEITH_REPO in the unit if the checkout is not ~/neith
systemctl --user daemon-reload
systemctl --user enable --now neith-provider-gateway
journalctl --user -u neith-provider-gateway -f
```

A running gateway from before ADR 013 rejects requests with `schema` (`bad_request`), which the core turns into its deterministic fallback; restart the unit after updating the checkout.

Smoke test (one real call, prints usage and outcome, not the text):

```sh
python3 ~/neith/deploy/provider-gateway/neith-provider-gateway.py ask \
  --socket ~/neith/var/run/provider.sock --prompt "Bugünün tarihini tek cümleyle söyle"
# structured output: prints the returned keys only (add --show-text to print the object)
python3 ~/neith/deploy/provider-gateway/neith-provider-gateway.py ask \
  --socket ~/neith/var/run/provider.sock --prompt "..." --schema-file schema.json
```

The socket is created with mode 0600 (owner only). The container runs as the owner's UID (`NEITH_UID` in `.env`), so it can connect when `var/run` is bind-mounted at `/run/neith` and `NEITH_PROVIDER=claude-code`. Use `--socket-mode 0660` only if the container runs under a different UID in the same group.

## Tests

```sh
python3 -m unittest discover -s deploy/provider-gateway -v
```

They use `testdata/claude`, a fake CLI, and need no network, no real CLI and no credentials. The Rust client tests (`providers/tests/gateway_client.rs`) run in `make check`.
