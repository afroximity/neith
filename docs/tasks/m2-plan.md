# M2 plan — first autonomous behaviours (draft, not active)

Written 2026-10-31 while M1 is still active. This is a task breakdown for when the owner opens M2; it authorizes nothing. Sources: roadmap M2 (deliverables and exit criteria below), `docs/vision.md` 3.1, 3.7–3.10 and section 4, the proposed order in `docs/progress.md` (provider connector and dashboard first inside M2, then the three behaviours).

## Roadmap M2 exit criteria (the bar for closing M2)

1. In a simulated week the daily output limit is never exceeded.
2. The same observation repeated at short intervals produces no spam.
3. During quiet hours only explicitly urgent events pass.
4. Why something printed is traceable in the audit log through the event → policy → memory chain.

Deliverables: scheduler and quiet hours; communication budget and novelty score; three events (daily summary, deferred reply, repeated-pattern notice); simple episodic memory with retention; provider timeout and offline fallback text; a one-week accelerated simulation. Not in M2: general-purpose assistant, unbounded observation collection, automatic external actions.

Owner additions (vision section 4): `claude-code` connector (Hermes pattern) first, `codex` second; per-call usage tracing; heartbeat that knows date and weather; minimal local dashboard (message in, print out; call later with M5).

## Foundations already in place after M1

Audit table and `suppressed_duplicate` (M1-06/07), physical budgets per instrument (M1-07; M2's communication budget sits *above* it, per channel class and per behaviour), crash-safe dispatch (M1-05), side-effect-free preview (M1-09), scenario files (M1-09; M2-08 extends them with a virtual clock).

## Tasks

| ID | Task | Depends on | Acceptance (short) |
| --- | --- | --- | --- |
| M2-01 | **Clock, scheduler, quiet hours.** `Clock` trait (system + virtual for tests/simulation), `config/neith.toml` `[schedule]` with timezone (`Europe/Istanbul`), quiet hours (configurable, e.g. 23:00–08:00), heartbeat period. The worker emits `heartbeat.tick` internal events (date, weekday, part of day, quiet flag). Schema 4 if needed. ADR 006 (runtime config file, clock). | M1 closed | Virtual clock drives ticks deterministically; quiet-hours boundaries incl. DST-free TZ and midnight wrap tested; ticks are not printed by themselves. |
| M2-02 | **Policy v2: budget, novelty, quiet gate, decision chain.** Replace the single-rule `should_speak` with a pipeline of named checks producing a `PolicyDecision {verdict, reasons[], inputs}` stored in audit: urgency gate in quiet hours (`urgent` only), communication budget per channel class and per behaviour (day window, configurable, below the M1 physical limit), novelty score (normalized observation fingerprint + time decay; `repeated_within_window` suppression), memory references used. | M2-01 | Exit criteria 2–4 at unit level; existing M0/M1 tests unchanged in outcome. |
| M2-03 | **Provider trait + `claude-code` connector + usage tracing.** `Provider` trait (observation + persona + behaviour context → `MessageIntent`), connectors `disabled`, `fake`, `claude-code`. Host-side gateway (`deploy/provider-gateway/`): small process under the owner's login running the unmodified `claude -p --output-format json` with a dedicated `CLAUDE_CONFIG_DIR`/workdir, exposes a Unix socket mounted into the container; never reads or copies credentials. Timeout (e.g. 60 s) → offline fallback text from a fixture. `provider_calls` table (time, connector, model, tokens in/out, cost, duration, outcome, event/behaviour id), `machinectl provider usage [--since]`. Persona/prompt fixtures in the repo, Turkish output. ADR 007. | M2-02 | Tests with a fake gateway (socket) only; one owner-present live call through the gateway; unavailable/timeout/limit-hit degrade to deterministic text and are traced. Host check 2026-10-31: `claude` 2.1.316 at `~/.local/bin/claude`; no `codex` binary installed yet. |
| M2-04 | **Owner dashboard (print only).** One local page served by the core (bind to localhost/LAN, no remote access): text box, recent owner messages with outcome and suppression reason. Inject with `source=owner`; owner messages bypass budget/novelty but obey pause, delivery gate and physical limits. Reply via provider (M2-03) or fallback text, printed. Channel `call` greyed out until M5. | M2-03 | Message typed → one printed reply; dashboard shows the audit chain; no content in logs. |
| M2-05 | **Episodic memory and retention.** Memory entries per event/behaviour (kind, time, fingerprint, short derived summary, privacy class, expiry). Retention policy in config (e.g. raw owner text 30 days, fingerprints 180 days), a daily retention job with audit rows, `machinectl memory [--kind]` redacted listing. | M2-02 | Retention deletes on schedule under the virtual clock; private memory never appears in status/logs. |
| M2-06 | **Weather source.** Open-Meteo hourly fetch for `NEITH_HOME_LAT/LON` from `.env`, cached in SQLite, silent degradation offline; Compose network policy for outbound HTTPS stated in ADR 006/007. | M2-01 | Fake HTTP server in tests; stale cache older than N hours is not reported as current. |
| M2-07 | **Three behaviours.** (a) daily summary at a configured time (date, weather, yesterday's counts from memory, provider phrasing with fallback); (b) deferred reply: an owner message received in quiet hours is answered after quiet hours end; (c) repeated-pattern notice: the same observation fingerprint N times in M days produces one notice, then cools down. Each behaviour is deterministic in *when*, provider only in *wording*. | M2-02, M2-03, M2-05, M2-06 | Behaviour unit tests under the virtual clock; each decision has an audit chain. |
| M2-08 | **Accelerated-week simulation.** Scenario format extended with a virtual clock and timed injections (owner messages, repeated observations, an urgent night event, provider outages); `machinectl simulate week <scenario>` runs a week in seconds against the file simulator and a fake provider, then checks exit criteria 1–4 and writes a report. Becomes part of `scripts/acceptance.py`. | M2-07 | All four exit criteria pass twice on separate days (roadmap purchase rule). |
| M2-09 | **`codex` connector** (optional within M2). Same gateway pattern around `codex exec --json` on the ChatGPT Plus login after the terms check; fallback order configurable. | M2-03 | Fake-socket tests; one owner-present live call. |

Proposed open-task window: M2-01, M2-02, M2-03 first (M2-03 can start its gateway spike in parallel with M2-02). M2-04 then follows the vision order (dashboard early); M2-05/06 can run in parallel; M2-07 and M2-08 close the milestone.

## Questions to settle when M2 opens

- Quiet hours default (vision says configurable; proposed 23:00–08:00) and daily summary time (proposed 08:30).
- Communication budget defaults per day (proposed: 3 autonomous prints, owner replies uncounted).
- Whether the gateway runs as a user systemd service or is started by `make up`.
