# M1-09 — `machinectl demo printer` and `machinectl scenario run|replay`

Written 2026-10-31. Scope authority: roadmap M1 acceptance "`machinectl demo printer` komutu preview ve gerçek printerda aynı içeriği üretir" and the first-command target:

```sh
docker compose up -d
machinectl scenario run scenarios/printer_poc.yaml --preview
machinectl delivery enable printer-1          # M1-06, another agent
machinectl scenario replay printer_poc
```

Expected: one physical print on the first real run; replay produces zero new prints and a `suppressed_duplicate` audit record (the audit row is written by `Core::inject` in M1-06/07, built in parallel by another agent; you only need `inject` returning `Ok(false)` for duplicates). No physical prints in this task.

Read first: `AGENTS.md`, `docs/progress.md`, `docs/decisions/003-instrument-model.md`, `docs/decisions/004-crash-safe-dispatch.md`, `core/src/lib.rs`, `core/src/main.rs`, `core/src/instruments.rs`, `contracts/src/lib.rs` (Event contract, `validate`), `patterns/manual-observation/event.json`, `drivers/escpos/src/lib.rs`, `core/tests/scenario.rs`, `Dockerfile`.

## 1. Scenario files

- `scenarios/printer_poc.yaml`: name `printer_poc`, a list of 1–20 events in the existing Event JSON shape (schema_version 1, **fixed** event IDs so replay deduplicates, `event_type: observation.manual`, public, urgency normal), with one Turkish sample message that exercises wrapping and the ğşıİ fallback. Keep it short (one slip).
- Parse with a YAML crate (`serde_yaml` 0.9 or `serde_norway`; pick one, add to the workspace, update `Cargo.lock` through the Docker build). Validate every event with `Event::validate`; reject unknown top-level fields, duplicate event IDs, more than 20 events, files over 64 KiB. Never echo parse errors that may contain values (mirror `inject`'s policy).
- Name lookup: `scenario replay <name>` resolves `$NEITH_SCENARIOS/<name>.yaml` (default `scenarios/`, name `[a-z0-9_-]{1,64}`). `scenario run` takes a path.
- Runtime image: copy `scenarios/` to `/app/scenarios` in the `runtime` stage of the `Dockerfile` (WORKDIR is `/app`, so the default relative path works in the container).

## 2. Preview without side effects

New public function in core (e.g. `core/src/demo.rs`, re-exported): `preview(registry, event) -> Result<PreviewOutcome>` that runs the same `should_speak` + `registry.route` + driver `render` path as intake/claim **without opening or writing the database or touching a transport**. Outcome: `{event_id, decision, instrument, media_type, bytes, sha256, preview}` or `{event_id, decision: "<suppress reason>"}`. The `DeliveryRequest` used must be built exactly as `inject` builds it (`delivery_id = event_id`), so the preview text is byte-identical to what `claim` renders later. Factor the request construction out of `Core::inject` into a shared function only if that is a small, behaviour-preserving change (note it in the commit; another agent edits `inject` in parallel, so keep the diff tight).

## 3. Commands

- `machinectl scenario run <file> [--preview]`: `--preview` prints one JSON line per event with the preview outcome (including the preview text — this is an owner command run on demand, unlike status/logs, so content is allowed here; say so in the help and README) and writes nothing. Without `--preview`: `inject`s each event (fake provider flag as `inject` uses it) and prints `{"action":"scenario_run","name":…,"recorded":n,"deduplicated":m}` plus one line per event with `recorded|deduplicated`.
- `machinectl scenario replay <name>`: same as run without preview, by name; prints `{"action":"scenario_replay",…,"recorded":n,"deduplicated":m}`.
- `machinectl demo printer [--preview] [--wait <seconds>]`: a fixed demo message (a short Neith self-test text with date/time from the clock and the Turkish sample line) routed like any public event; `--preview` prints the preview outcome only. Real mode injects with a **fresh** event ID each run (so each demo prints), prints `{"action":"demo","event_id":…,"instrument":…,"preview":…,"sha256":…}`, and with `--wait` polls `status` until the row is terminal or the timeout passes, then prints the final state and, when delivered, compares the stored `rendered` payload's sha256 with the previewed one (`"same_content": true|false`). Status itself stays redacted; read `rendered` from the DB through a small new `Core` accessor that returns only the hash and byte count, never text. Note: after M1-06 physical instruments start disabled, so `--wait` will show `pending`/`delivery_disabled` until enabled; that is correct.
- Help line updated; README command list updated.

## 4. Tests

- Golden: `scenario run --preview` logic on `printer_poc.yaml` with an `escpos` 80 mm instrument produces a stable preview (add `scenarios/fixtures/printer_poc-80mm.txt`).
- Preview vs delivery: for the demo and the scenario, preview `sha256`/bytes equal the bytes the `file` transport (and a `tcp-raw` fake responder) received after `inject` + `tick`.
- Replay: run the scenario twice through `Core` → first `recorded`, second all `deduplicated`; one artifact only.
- Preview writes nothing: DB file absent/unchanged and no artifacts after `preview`.
- Parser rejections: unknown field, duplicate IDs, too many events, invalid event, bad name.

## 5. Rules

`make check` must pass (report the test count). Do not edit migrations, `PRE_BYTE_CODES`, claim/complete logic, transports, `scripts/acceptance.py`, `docs/progress.md`, or `docs/task-log.md` (other agents own schema/core gating and probe in parallel; the integrating session updates the tracker and acceptance). Keep `main.rs` changes to new match arms and the help line. Commit on your branch with a clear message; do not push.
