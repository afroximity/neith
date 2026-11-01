# ADR 013: structured model output and the `openai-compatible` connector

Status: accepted 2026-11-01 (phone batch 2, agent P; spec [tasks/m4-batch2.md](../tasks/m4-batch2.md) section P, fixed interfaces 4 and 5). Extends ADR 007.

## Context

- Owner decision 2026-11-01 (vision section 4, "Vendor neutrality"): "the model" is whatever connector `config/neith.toml` selects; every AI function has a local and a cloud option; docs and prompts never assume a vendor.
- The phone reply decision (vision section 4, "Reply decision") needs a machine-readable answer from the model (channel, delay, register, text, hook, reason), not prose, and it must come back the same way through every connector.
- ADR 007 shipped `disabled`, `fake` and `claude-code` (a host-side CLI gateway). The owner also wants plain-HTTP access to routers, hosted APIs and local servers (e.g. an open-weights model on Ollama, llama.cpp or vLLM).

## Decision

- **Structured output is part of the trait, not of a connector.** `ComposeRequest` gains `output: Output` (`Output::Text`, the default set by `ComposeRequest::new`, or `Output::Json { schema }`; builder `with_json_schema(schema)`). `Composed` gains `json: Option<serde_json::Value>`. Existing callers compile and behave unchanged.
- **One validator in the crate.** `neith_providers::schema` checks a small JSON Schema subset: `type` (name or list), `enum`, `const`, `required`, `properties`, `additionalProperties: false`, `items`, `minLength`/`maxLength`, `anyOf`/`oneOf`. Every connector hands its object to `schema::finish_json`, which first sanitizes a top-level string `text` to `max_chars` (that string also becomes `Composed::text`) and then validates; a violation is `ErrorKind::Protocol` with detail `schema_violation`, usage kept. A request schema must be an object schema of at most 16 KiB (`invalid_schema` otherwise, before any call). So whichever model answers, the core receives either a valid object or an error that `with_fallback` turns into fallback text with `json: None`.
- **Instruct and validate everywhere; enforce where possible.** The shared user prompt (`neith_providers::user_prompt`) embeds the schema for JSON requests, so a connector without schema enforcement still works. Model text is parsed leniently (whole text, fenced block, or first `{` to last `}`; a leading `<think>…</think>` block from reasoning models is skipped).
- **`fake`.** `Fake::new()` answers JSON requests with `schema::example(schema)`: `const`, first `enum` value, first `anyOf` branch, every declared property, shortest allowed string (`minLength` × `x`), `minimum` or 0, `false`, `[]`, `null`. `Fake::with_json(value)` returns a canned value (validated like any answer; text requests still get the deterministic text). `Fake::failing(kind)` is unchanged.
- **`claude-code` gateway.** The socket request gains an optional `schema` key (absent for text, so the request line is byte-identical to ADR 007 for text calls); the response gains `json`. The gateway passes the schema to the CLI's `--json-schema` option (listed by `claude --help` 2.1.316: "JSON Schema for structured output validation (only works with --print)"), reads `structured_output` from the CLI result, else parses the result text, and returns the object; the Rust client also accepts JSON in `text`. The gateway checks only that the schema is an object schema within 16 KiB and that the answer is an object; validation stays in the crate. A pre-ADR-013 gateway rejects `schema` as `bad_request`, which degrades to fallback until the unit is restarted.
- **`openai-compatible` connector** (`OpenAiCompatible`, `OpenAiCompatibleConfig`): `POST {base_url}/chat/completions` with `{model, messages: [system = persona fixture, user = user_prompt], stream: false, [max_tokens], [response_format]}`. One connector covers routers, hosted APIs and local servers; they differ only in configuration:

  ```toml
  [provider]
  connector = "openai-compatible"
  base_url = "http://host.docker.internal:11434/v1"   # local server, or https://…/v1 hosted
  model = "qwen3:8b"                                  # the endpoint's model id
  api_key_env = "NEITH_PROVIDER_API_KEY"              # omit for keyless local servers
  response_format = "json_schema"                      # json_schema | json_object | none
  strict_schema = false
  # max_tokens = 1024
  # persona_dir = "/app/patterns/persona"
  timeout_s = 60
  ```

  `response_format = "json_schema"` sends `{"type":"json_schema","json_schema":{name,schema,strict}}` (name = behaviour with non-alphanumerics as `_`); `json_object` sends `{"type":"json_object"}` for endpoints that only support that; `none` relies on the prompt. The key is read at call time from the named environment variable (`.env`), never stored in config or logged; a missing key is `unavailable`/`missing_api_key` before any request. Usage: `prompt_tokens`, `completion_tokens`, `usage.cost` when the endpoint reports one, model from the response. HTTP mapping: 401/403/502/503 and connection failures → `unavailable`, 402/429 → `limit`, 408/504 and deadline → `timeout`, other statuses → `error`, an `error` object in a 200 body is mapped by its `code`; malformed, oversized (> 1 MiB) or empty answers → `protocol`. No redirects are followed. The persona fixture is read per call from `persona_dir` (default `/app/patterns/persona` in the runtime image), capped at 16 KiB like the gateway.
- **Wiring seam.** `build(name, socket)` keeps its signature; `build_connector(name, socket, Option<&OpenAiCompatibleConfig>)` is the new entry point, and `openai-compatible` without settings is a configuration error. `OpenAiCompatibleConfig` derives `Deserialize` with defaults, so the core's `[provider]` table can embed it.
- **Disposition schema helper.** `disposition_schema(channels: &[&str])` builds interface 5 with `channel` ∈ offered ids ∪ {`none`}, written in the strict subset schema-enforcing endpoints accept (all properties required, `additionalProperties: false`, `hook` as `anyOf [null, {kind: mention_later}]`, no `maxLength`; the bound is `max_chars`). The core may use it or pass its own schema.
- **Persona.** `patterns/persona/neith.md` is vendor-neutral (Neith never speaks of models, companies or software), adds the eerie register for replies to the owner (restraint, obliqueness, no chat, no greeting or sign-off, may answer what was meant), the three registers (`plain`, `cryptic`, `single_line`), and the disposition rules (choose only among offered instruments by their free-text `role`; one instrument takes everything; silence, `none`, is a valid answer; `reason` is private).

## Consequences

- The core can ask any connector for a disposition and code only against `Composed::json`; a fallback (`json: None`) means "use the deterministic disposition".
- A connector that cannot produce valid JSON costs one call and ends in `fallback_protocol`, visible in the usage trace; there is no automatic retry in the crate (the core's envelope decides whether to re-ask).
- The `openai-compatible` connector needs outbound network from the core container to `base_url` (LAN or internet); the Compose network and `.env` key are integration work (C2/integrator). A local server on the host is reached via `host.docker.internal` (needs `extra_hosts: host-gateway`) or the LAN address.
- Not verified live (rule: no live model calls in this task): whether `claude -p --json-schema` combines with `--tools ""` and returns `structured_output`; the gateway accepts either `structured_output` or JSON result text, and the prompt instructs the schema, so a mismatch shows as `fallback_protocol` rather than a crash. The owner's `ask --schema-file` smoke test settles it.
- New dependency: `ureq` 2.12 (rustls) in `neith-providers`, already in the lock file for `neith-weather`.

## Evidence

- Rust (`docker build --target checks`): `neith-providers` unit tests (schema validation paths, examples, JSON extraction, fake JSON and canned values, fallback has no object, build by name, config validation), `providers/tests/gateway_client.rs` (schema sent, `json` answer, JSON in `text`, schema violation and `no_json` fall back with usage kept, text requests carry no `schema` key), `providers/tests/openai_compatible.rs` against a fake HTTP server on 127.0.0.1 (text completion with reasoning block stripped, `json_schema`/`json_object`/`none` request bodies, validated disposition, schema violation, API key from env and missing key, HTTP status mapping and 200-with-error, deadline timeout, unreachable endpoint, malformed and empty answers, unknown persona never calls).
- Python: `python3 -m unittest discover -s deploy/provider-gateway` (fake CLI: `--json-schema` passed, `structured_output`, fenced JSON in result, non-JSON is `protocol`, optional `schema` key validated, logs free of content).
