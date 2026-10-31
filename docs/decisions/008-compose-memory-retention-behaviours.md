# ADR 008: compose step, episodic memory, retention, behaviours, outbound network

Status: accepted 2026-10-31 (M2-03 wiring, M2-05, M2-06 wiring, M2-07; specified in [tasks/m2-batch2.md](../tasks/m2-batch2.md) section D; plan in [tasks/m2-plan.md](../tasks/m2-plan.md)). Builds on ADR 006 (policy, scheduler) and ADR 007 (provider trait, gateway).

## Context

- M2 behaviours are deterministic in *when* and use a provider only for *wording* (roadmap M2, vision 3.1). A provider call can take up to a minute; ADR 004 forbids holding a SQLite transaction across slow I/O.
- Exit criterion 4 asks that why something printed is traceable through event → policy → memory. Until now "memory" was one `witness_recorded` row per event.
- Owner text must not live forever (roadmap M2-05), and nothing may leak message content to logs, status or `explain`.
- `neith-providers` and `neith-weather` existed as crates without integration.

## Decision

**Schema 5** (`005_behaviour.sql`, additive). `events` gains `behaviour`, `recorded_at` (epoch seconds of intake; backfilled from `created_at`) and `redacted_at`. New tables: `provider_calls(id, at, connector, model, input_tokens, output_tokens, cost_usd, duration_ms, outcome, event_id, behaviour)`, `weather_cache` (one row: reading JSON + `fetched_at`), `episodes(id, at, kind, event_id, fingerprint, facts, privacy, expires_at)`, `behaviour_state(behaviour, key, value)`. `Core::open` also sets `PRAGMA secure_delete=ON`, so redacted text is zeroed rather than left in free pages.

**Runtime config** (`config/neith.toml`, all optional, unknown keys rejected):

| Key | Default | Meaning |
| --- | --- | --- |
| `[provider] connector` | `disabled` | `disabled`, `fake`, `claude-code`; a non-empty `NEITH_PROVIDER` overrides it |
| `socket` | `/run/neith/provider.sock` | gateway socket (absolute path) |
| `timeout_s` | `60` | `5..=300`, deadline of one call |
| `[retention] owner_text_days` | `30` | `1..=3650` |
| `episodes_days`, `events_days` | `180`, `180` | `1..=3650` |
| `[behaviours] daily_summary` | `true` | `false` disables the summary |
| `daily_summary_at` | `08:30` | local `HH:MM` |
| `pattern_notice` | `true` | |

`RuntimeConfig::unrestricted()` (library default of `Core::open`) has no retention pass, no daily summary and no pattern notice, so M0/M1 tests keep their outcomes.

**Compose step.** Events that need wording carry `events.behaviour`: `owner.message` → `owner_reply`, and the core's own `behaviour.daily_summary` / `behaviour.pattern_notice` events (source `neith.behaviour`; the same types from any other source are `unsupported_event_type`). When policy routes such an event it stays `pending` with an instrument but **no request**; `status` shows `waiting: "compose"` and `claim` ignores it. `Core::compose(&registry, &provider)` (called by the `run` loop between `schedule` and `tick`) takes the oldest such row (not while paused), builds the facts, and calls `neith_providers::with_fallback` with **no transaction open**. Then one transaction records the `provider_calls` row, stores the `DeliveryRequest` (only if the row is still pending without a request), and writes an audit row `composed` (`{provider_call, connector, outcome}`). A crash between the call and the store leaves the row as it was: it is composed again; nothing was printed. Before the call the worker writes its heartbeat as "deadline + 5 s" so `health` stays green during a long call (`healthy` accepts such a promise, at most 310 s ahead).

Fallback texts are deterministic Turkish, in `core/src/behaviour.rs` (`fallback_text`): summary "Günaydın. <date>, <weekday>. / Hava … / Dün: N not, N bastırılan, N mesaj.", reply "Mesajını aldım (<date> <time>). Şu an yanıt yazamıyorum; not ettim.", notice "Tekrar eden gözlem: … İlk: … Son: …". The provider text and the fallback go through the same sanitizer (ADR 007). Persona: `patterns/persona/neith.md` (`neith`). `max_chars`: reply 480, summary 400, notice 300.

**Usage tracing.** `Core` implements `UsageSink` over `provider_calls` (used inside `compose` within its store transaction). `machinectl provider usage [--since <hours>]` prints one JSON line per local day and connector (`calls`, `input_tokens`, `output_tokens`, `cost_usd`, `duration_ms`, `outcomes`) and a final `provider_usage_total` line.

**Behaviours** (all autonomous ones count toward the communication budget of ADR 006; behaviour events skip novelty with `behaviour_cooldown` and, like owner messages, are **deferred** rather than dropped in quiet hours):

- `daily_summary`: `schedule` creates it once per local day when local time ≥ `daily_summary_at` and it is not quiet (a time inside quiet hours fires at quiet end); `behaviour_state(daily_summary, last_day)` makes it restart-safe; after downtime it catches up at most once, for the current day only (`catch_up: true` in the trigger). Facts: `date`, `weekday` (Turkish), `weather` (fresh, `stale: true`, or `null`), `yesterday {date, spoken, suppressed{reason: n}, owner_messages}` counted from episodes. Routed `print_public`. A summary suppressed by the budget is not retried that day.
- `owner_reply`: facts are the owner's message, local date/time, weekday and weather at compose time. The printed slip is `Mesajın: <message, one line, ≤ 60 chars>` / `--` / the reply. Quiet hours defer the message (ADR 006); when due it is re-evaluated, composed and printed: the roadmap's **deferred reply**.
- `pattern_notice`: at intake, when an observation is suppressed as `repeated_within_window` and its fingerprint has ≥ 3 such suppression episodes in 7 days, one notice event is created in the same transaction, unless a notice for that fingerprint was created in the last 7 days (`behaviour_state(pattern_notice, <fingerprint>)`, the cooldown starts whatever the notice's own verdict). Facts: `count`, `window_days`, `first_seen`, `last_seen`, `event_type`, and the observation text (≤ 200 chars) only for a public `observation.manual`. Privacy follows the observation.

**Audit chain.** Each behaviour event has `behaviour_trigger` (detail: behaviour, day or fingerprint prefix, counts and referenced episode IDs, at most 100) → policy decision (`events.policy`) → episodes → `composed` (provider call ID) → attempts/receipt. `explain` adds `behaviour`, `recorded_at`, `redacted_at`, `episodes`, `referenced_episodes` and `provider_calls`; still no message text.

**Episodic memory (M2-05).** Every intake and re-evaluation decision (not heartbeats) writes an episode: `kind` = `spoken` | `suppressed` | `deferred`, the novelty fingerprint (hash), facts `{event_type, decision, urgency, channel_class, behaviour, owner}` (codes only), privacy, `expires_at = at + episodes_days`. `machinectl memory [--kind K] [N]` lists the newest N (default 50) oldest first, with the fingerprint shortened to 16 hex chars and facts of private episodes withheld. `status` gains `episodes` (count) and `weather` (cached facts).

**Retention.** Once per local day (first `schedule` call of the day): owner messages older than `owner_text_days` and other events older than `events_days` that are no longer `pending`/`dispatching` get their text replaced by `[redacted]` in `events.body` and `request`, `rendered` set to NULL and `redacted_at` set; IDs, decisions, policy, fingerprints, attempts and receipts stay. Heartbeat rows older than `events_days` are deleted with their audit rows. Expired episodes and run-out pattern cooldowns are deleted. One audit row `retention` with counts only. Re-injecting a redacted event ID answers `deduplicated` (with `suppressed_duplicate`), never an error; `replay` refuses redacted rows. Deviation from the spec wording: `events_days` is used for non-owner text and heartbeat rows, not for deleting events, so a 180-day-old event ID still deduplicates.

**Weather wiring.** The `run` loop polls a `WeatherWorker` (`neith-weather` with `SqliteCache` over `weather_cache`) at most once a minute; the source requests Open-Meteo only when the cached reading is older than an hour and backs off 10 minutes after a failure. Coordinates come from `NEITH_HOME_LAT`/`NEITH_HOME_LON` (Compose passes them from `.env`); missing or invalid values disable weather (`"weather": false` on the start line), never an error. Logs carry `{"action":"weather","result":"fetched|cached|stale|unavailable"}` on change only; coordinates are never logged or stored. Behaviour facts treat a reading older than one hour (or for another day) as `stale: true` and one older than six hours as absent.

**Outbound network.** The core makes exactly two kinds of outbound connection: HTTPS to `api.open-meteo.com` (only with coordinates set) and the Unix socket `/run/neith/provider.sock` (bind-mounted from `./var/run`, created by the host gateway; only with `claude-code`). The gateway, not the container, talks to Anthropic. LAN instruments are unchanged (ADR 002/003). Nothing else.

**Compose / init.** `compose.yaml` mounts `./var/run:/run/neith`, passes `NEITH_PROVIDER` (empty by default, so the config file decides) and the coordinates; `scripts/init.sh` creates `var/run` (mode 0700, the owner's UID) and no longer writes `NEITH_PROVIDER=disabled` into a new `.env`.

## Consequences

- An `owner.message` no longer prints its own text: it prints a reply slip (with `disabled`, the fallback). Tests that delivered owner messages now call `compose` first.
- With defaults, a summary prints daily at 08:30 and uses one of the three autonomous prints; a pattern notice uses another.
- `compose` blocks the single worker for up to `timeout_s`; claims wait meanwhile (nothing else is in flight).
- An existing `.env` with `NEITH_PROVIDER=disabled` keeps overriding the config; remove the line or set it to `claude-code`.
- Acceptance runs with `NEITH_PROVIDER=fake` and `daily_summary = false`.

## Owner steps to go live

1. Start the gateway (ADR 007, `deploy/provider-gateway/README.md`) with `--socket <repo>/var/run/provider.sock` (the unit file already does).
2. Set `connector = "claude-code"` in `config/neith.toml` (and drop `NEITH_PROVIDER=disabled` from `.env`, or set `NEITH_PROVIDER=claude-code`).
3. Put `NEITH_HOME_LAT=…` and `NEITH_HOME_LON=…` in `.env`.
4. Back up `var/state/neith.db` (restore note below), then `docker compose up -d --build --wait`. Check `machinectl provider usage` after the first reply and the start line for `"weather":true`.

## Evidence

- `core/tests/behaviour.rs` (10 tests, virtual clock, `Fake`/`Fake::failing`/`Disabled`, local fake Open-Meteo server): summary once at 08:30 across a restart, one catch-up after downtime, deferred by quiet hours, suppressed by the budget; owner message at 02:00 composed at 08:00 and delivered once with the audit chain; timeout → fallback text and a `fallback_timeout` trace; pattern notice after 3 repeats, cooldown, second notice after 7 days; retention redacts on schedule (sentinel absent from status, explain, memory, audit and the database file), re-injection deduplicates, episodes expire, heartbeats deleted; provider usage totals per local day/connector and `--since`; weather cache fresh/stale/absent; migration 4 → 5; forged behaviour types rejected.
- `scripts/acceptance.py` (two Compose passes): owner message → one artifact with the fake reply; `provider usage` shows one call; explain shows `owner_reply`, the provider call and the episode; schema 5; no probe text in logs or command output.

## Restore note

The first `machinectl run` after this change migrates `var/state/neith.db` to schema 5 (columns, tables, indexes; additive). An older binary refuses schema 5. Before starting the new image, copy `var/state/neith.db` to `var/state/neith.db.schema4`. Rollback: stop the stack, restore the copy, start the old image.
