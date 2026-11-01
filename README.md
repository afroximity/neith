# Neith

Neith is a self-hosted ambient intelligence runtime: it records observations, decides whether to speak, renders a message for an instrument, and remembers the delivery outcome. Milestone 0 proves this flow locally with a simulated thermal printer. No physical device or LLM is required.

## Progress and agent handoff

Milestone 0 is complete; Milestone 1 (one physical printer) is closing and Milestone 2 (first autonomous behaviours) has started, with the transport decided in [ADR 002](docs/decisions/002-m1-printer-transport.md). Track remaining phases and the next bounded task in [docs/progress.md](docs/progress.md). New agents should start with [AGENTS.md](AGENTS.md); the tracker contains a reusable continuation prompt.

## Run on a Linux development computer

Prerequisites: Docker Engine with Docker Compose v2 and a POSIX shell. `make` is optional. The initial build downloads public Rust/Debian images and Cargo packages; the running application publishes no ports; it has ordinary outbound network access on Compose's default bridge network (needed for LLM providers and LAN instruments). Bind mounts must be on a local filesystem that supports SQLite locking and atomic directory rename.

From the repository root:

```sh
./scripts/init.sh                    # creates private bind directories and .env with your UID/GID
# One Compose command builds and starts the stack:
docker compose up -d --build --wait
# One sample command submits the manual-observation Pattern:
docker compose exec -T neith machinectl inject patterns/manual-observation/event.json
docker compose exec -T neith machinectl status
sleep 1                             # delivery runs asynchronously
cat var/output/*/print.txt
cat var/output/*/receipt.json
```

Allow one worker tick (250 ms) after injection before inspecting the artifact. Its directory is named with the event's creation timestamp and stable delivery UUID. The sample has a fixed ID: run it repeatedly and only one print is created. To create another observation, copy its JSON, choose a new UUID and timestamp, and pipe it in:

```sh
docker compose exec -T neith machinectl inject - < my-event.json
```

`./scripts/init.sh` leaves an existing `.env` intact; `.env.example` documents the settings. If using a different host account, ensure `NEITH_UID`/`NEITH_GID` match the owner of `var/state` and `var/output`. Do not run the simulator as root to work around permissions.

## Physical printers (M1, in progress)

Instruments are configured in `config/instruments.toml` (copy `config/instruments.example.toml`). ESC/POS printers work over USB (`usb-lp`) or LAN (`tcp-raw`, port 9100). For USB, install `deploy/udev/99-neith-printer.rules` (edit the VID/PID/serial first) and start with the override:

```sh
docker compose -f compose.yaml -f compose.printer.yaml up -d --build --wait
docker compose exec -T neith machinectl instruments
```

To ask a device for its status without printing (no database access, safe beside the running worker; exit code 0 even when the device is not ready):

```sh
docker compose exec -T neith machinectl probe printer-1
# {"action":"probe","instrument":"printer-1","transport":"tcp-raw","ready":false,"code":"paper_out","detail":{"bytes":"16121272","flags":{...}}}
```

The operator drills for pause, paper out, cover open, cable/power pull and a crash mid-send are in [docs/drills/m1-physical-drills.md](docs/drills/m1-physical-drills.md).

LAN instruments (network printers, the telephone adapter) live on an isolated host Ethernet network, `10.10.10.0/24`, served by `deploy/network/`; see [device network](docs/neith-device-network.md).

Receipts for devices say `submitted`: the printer accepted the bytes; paper output is not confirmed. Before sending, `tcp-raw` asks the printer for its status (`DLE EOT`) and `usb-lp` reads `LPGETSTATUS`; both refuse to send when the printer is offline, the cover is open, the paper is out or it reports an error. Failures are recorded with a code (`device_missing`, `cover_open`, `paper_out`, `connection_refused`, `write_timeout`, ...) in `machinectl status`. Failures known to happen before any byte reaches the device are retried automatically twice (after 15 s and 60 s); all others are terminal. A job interrupted mid-send by a crash becomes a `dead_letter` at the next start and is never resent automatically ([ADR 004](docs/decisions/004-crash-safe-dispatch.md)).

Physical instruments (every transport except `file`) start **disabled**: jobs for them wait as `pending` until the owner enables delivery. The setting is stored in the database and survives restarts. Each physical instrument also has a rolling output budget, by default 10 per hour and 40 per day (`limits = { per_hour = N, per_day = N }` in the config); a job over budget waits as `pending` until a slot frees. Attempts that may have printed count (delivered, dead letter, post-byte failures); pre-byte failures do not. `machinectl status` shows each instrument's gate and budget and, per pending job, why it waits (`paused`, `delivery_disabled`, `budget_hour`, `budget_day`, `retry_backoff`). Operator actions and duplicate injections are written to an audit log without message content ([ADR 005](docs/decisions/005-delivery-gate-and-budgets.md)).

```sh
docker compose exec -T neith machinectl delivery                     # gate of every instrument
docker compose exec -T neith machinectl delivery enable printer-1
docker compose exec -T neith machinectl delivery disable printer-1   # holds the next job; an in-flight send completes
docker compose exec -T neith machinectl audit 20                     # last 20 audit rows, oldest first (default 50)
```

Before the first start of a build with schema 3 (M1-06/M1-07), keep a copy of the old database: `cp var/state/neith.db var/state/neith.db.schema2` (for schema 2, M1-05: `neith.db.schema1`). Schema 3 only adds tables, but older binaries refuse it; rollback is stop, restore the copy, start the old image.

## Telephone calls (M4+M5)

Neith can speak a message over the telephone: the `speech` driver turns it into a call request and the `telephony` transport hands it to the host telephony service (`deploy/telephony/`, [ADR 009](docs/decisions/009-telephony-service.md)) over `var/run/telephony.sock` (`/run/neith/telephony.sock` in the container, already mounted). The service renders the robot voice, rings the endpoint, waits `pre_silence_ms` after answer, plays the message and hangs up. Configure call instruments in `config/instruments.toml` (see the commented `phone-1`/`lab-1` blocks in the example): `ht802-1` is the analog phone on the HT802, `lab-1` the softphone used by automated tests. The first call instrument is the default for policy; `machinectl call` names one.

```sh
docker compose exec -T neith machinectl probe phone-1                 # telephony service healthy and endpoint registered? never calls
docker compose exec -T neith machinectl delivery enable phone-1       # call instruments start disabled, like printers
docker compose exec -T neith machinectl call phone-1 "Merhaba, kapı açıldı." --wait 120
docker compose exec -T neith machinectl call phone-1 "Acil durum testi." --urgent --wait 120
```

`call` records an `owner.call` event (public, normal or `--urgent`) routed to that instrument and prints its decision; `--wait N` reports the outcome without the text: `delivered` with `ack: "answered"` and the call timings, or `failed` with a code. No answer, busy, rejected and a missing telephony service are retried after 5 and 15 minutes (`retry = { backoff_s = [...] }` per instrument) and cost no budget; a call that stays unanswered or busy leaves a `telephone.unanswered` event (the voicemail event: suppressed, visible in `explain`, `memory` and the audit log). In quiet hours only `--urgent` calls go out; others are suppressed (`quiet_hours_call`), never postponed. Call instruments have a budget of 3 per hour and 10 per day by default. Calls run on their own worker thread: a ringing or hung phone never holds a printer job back, and a printer outage never holds a call.

Emergency stop: `machinectl pause` stops all output; `machinectl delivery disable phone-1` stops only the phone (a call already ringing ends within `ring_timeout_s + max_call_s`, or hang up the handset). Details: [ADR 010](docs/decisions/010-call-channel.md).

## Phone messages to Neith (phone batch 2)

The phone is asynchronous: lift the handset, speak after the click and the line hiss, hang up (`#` also ends). Neith never answers on that call. Press `9` during the message when you need an answer, `0` when it should only remember. Turn it on with `[telephony] inbound = true` and a speech-to-text connector in `config/neith.toml` (`[stt] connector = "service"` uses the STT service socket `var/run/stt.sock`, which runs a local model or a cloud endpoint as configured on the host). Recordings live in `var/recordings/` (mode 0700, kept forever unless `[retention] recordings_days` is set).

Afterwards the model (whichever connector `[provider]` selects) chooses among the **offered** instruments (enabled printers that accept private content, and the call instrument of the line you called from; each with its free-text `role`) or silence, a delay class, a register and the words; a seeded roll then fixes the actual time, a rare silence and a rare late echo in a later daily summary. Quiet hours, the gate, budgets and pause apply as for any job; a reply call never rings during quiet hours. Printed replies open with `KAYIT HH:MM` (when you spoke) and no greeting. With one printer, give it `channel_classes = ["print_public", "print_private"]` so it can take private replies. Details: [ADR 014](docs/decisions/014-inbound-phone-disposition-dice.md).

```sh
docker compose exec -T neith machinectl recordings 20                # metadata only: keys, duration, STT state, linked event
docker compose exec -T neith machinectl explain <event-id>           # keys, offered instruments, model outcome, dice seed and rolls, delivery time
docker compose exec -T neith machinectl recordings delete <recording-id>   # removes audio + JSON, redacts the transcript
docker compose exec -T neith machinectl recordings delete --all
```

## Jobs, reminders and proactive alerts

Reminders (`at`, optional `lead` durations such as `P1D` or `PT1H` that fire their own reminder before) and recurring jobs (`cron`, five fields in the local time zone) fire at their time as an internal `job.fire` event: policy decides as for anything else (owner jobs do not count against the daily budget, quiet hours move a normal reminder to the morning, `urgent` passes), then the model words it. A job missed while Neith was down fires once, late, if it is at most 12 hours old; older ones are skipped. Every hour outside quiet hours a proactive check looks for rain or a storm in the next 3 hours, strong wind, heat, frost, and one-shot jobs due tomorrow without a lead; a trigger alerts once and then cools down for 6 hours (`[behaviours] proactive`, `proactive_minutes`, `alert_cooldown_hours`). No trigger, no model call. Details: [ADR 016](docs/decisions/016-jobs-reminders-proactive-heartbeat.md).

```sh
docker compose exec -T neith machinectl jobs add '{"title":"Çöpleri çıkar","cron":"0 20 * * fri"}'
docker compose exec -T neith machinectl jobs add '{"title":"Diş hekimi","at":"2026-11-05T09:30","lead":["P1D","PT1H"],"channel_hint":"call"}'
docker compose exec -T neith machinectl jobs list [all|done|cancelled|missed]   # titles, never notes
docker compose exec -T neith machinectl jobs cancel <job-id>

## Tools (capabilities batch 1)

Before it answers a phone message, a typed message or a behaviour that opts in, the model may ask for a few tools through structured output, so this works with every connector: `web_search` and `fetch_page` (the search service on `var/run/search.sock`), `weather` (the cached reading; weather is no longer a fact of every prompt, and the daily summary carries it only with `[behaviours] summary_weather = true`), `memory_search` and `remember` (private, owner replies only), `create_reminder`, `create_job`, `list_jobs`, `cancel_job`, and `play_clip` (the media service on `var/run/media.sock`; on a phone reply the clip plays, then Neith asks "Beğendin mi?" and your `1`/`2` becomes a private taste). At most `[tools] max_rounds` rounds and `wall_s` seconds, then one final answer or the deterministic fallback. Each call is a `tool_call` audit row (tool, round, argument hash, outcome, duration), never its text. Details: [ADR 015](docs/decisions/015-tool-loop-and-core-tools.md).

```sh
docker compose exec -T neith machinectl tools                                   # configuration and offered tools per context
docker compose exec -T neith machinectl tools call web_search '{"q":"beşiktaş maç programı"}'   # one tool, result to your terminal only
```

Calls use the atmosphere profile `[telephony] atmosphere` (`none`, `line`, `old-line`, `ominous`; default `line`) unless a speech driver sets its own `atmosphere`; `engine` picks the text-to-speech engine the telephony service tries first.

## Runtime policy (M2)

Quiet hours, the communication budget, novelty and the scheduler heartbeat are configured in `config/neith.toml` (copy `config/neith.example.toml`; Compose passes it as `NEITH_CONFIG=/config/neith.toml`). Without the file the defaults apply: timezone `Europe/Istanbul`, quiet hours 23:00–08:00 (`quiet_start = quiet_end` disables them), heartbeat every 15 minutes, 3 autonomous prints per channel class per local day, the same observation not repeated within 24 hours ([ADR 006](docs/decisions/006-runtime-config-clock-policy.md)).

- During quiet hours only `urgency: "urgent"` events print. An `owner.message` waits until quiet hours end (`status` shows `waiting: "quiet_hours"`); an observation is suppressed with `quiet_hours`.
- Owner messages (`event_type: "owner.message"`) are not counted by or refused for budget and novelty; pause, the delivery gate and the physical limits still apply.
- The heartbeat records an internal `heartbeat.tick` (date, weekday, part of day, quiet flag); it never prints and is not listed in `status.events`.

```sh
docker compose exec -T neith machinectl explain ce011e12-3fe1-46a2-9684-2fbc72684b81   # why it printed (or not): policy checks, audit, attempts; no message text
```

Before the first start of a build with schema 4, copy the database: `cp var/state/neith.db var/state/neith.db.schema3`.

## Provider, behaviours and memory (M2-03, M2-05, M2-07)

All keys live in `config/neith.toml` (every key optional; see `config/neith.example.toml` and [ADR 008](docs/decisions/008-compose-memory-retention-behaviours.md)): `[schedule]`, `[budget]`, `[novelty]` above, plus `[provider]`, `[retention]` and `[behaviours]`.

- **Provider gateway.** Behaviour text is phrased by a provider; *when* something prints is decided by policy, never by the model. Every connector is interchangeable ("the model" is whichever is configured). `connector = "disabled"` (default) prints deterministic Turkish fallback text; `"openai-compatible"` (`base_url`, `model`, `api_key_env`) reaches any endpoint with that API shape, hosted or local (ADR 013); `"claude-code"` talks to the host gateway (`deploy/provider-gateway/`, a user systemd service running the unmodified `claude -p` under the owner's login; [ADR 007](docs/decisions/007-provider-connector-and-gateway.md)) over the socket `./var/run/provider.sock`, mounted at `/run/neith/provider.sock`. A timeout (`timeout_s`, default 60), an unavailable gateway or a limit falls back to the deterministic text. A non-empty `NEITH_PROVIDER` in `.env` overrides the file.
- **Behaviours.** `daily_summary` (once a day at `daily_summary_at`, default 08:30: date, weekday, weather, yesterday's counts), `owner_reply` (every `owner.message`: the slip shows the message's first 60 characters and the reply; a message in quiet hours is answered at quiet end) and `pattern_notice` (the same observation suppressed as a repeat 3 times in 7 days gives one notice, then a 7-day cooldown). Autonomous behaviours count toward the daily budget.
- **Memory.** Every policy decision writes an episode (spoken, suppressed or deferred; codes and a fingerprint hash, never text). A daily retention pass redacts owner text after 30 days and other text after 180, deletes episodes after 180 days, and writes one `retention` audit row with counts.

```sh
docker compose exec -T neith machinectl provider usage              # calls, tokens, cost, outcomes per local day and connector
docker compose exec -T neith machinectl provider usage --since 24
docker compose exec -T neith machinectl memory --kind suppressed 20  # newest episodes, redacted (private facts withheld)
docker compose exec -T neith machinectl explain <event-id>           # event -> policy checks -> episodes -> behaviour trigger -> provider call -> attempts
```

## Accelerated week (M2-08)

`machinectl simulate week <scenario.yaml> [--report <path>]` checks the four M2 exit criteria in seconds. It never opens `NEITH_DB`, the instrument config or the provider: it creates a throwaway database and a file simulator under `TMPDIR` (removed afterwards), uses the `fake` provider (outages via a failing fake) and a canned weather reading, and drives a virtual clock minute by minute through the same worker steps as `run` (schedule, compose, claim/dispatch). The report (JSON line on stdout; pretty JSON with `--report`) holds per-day counts by decision, deliveries, autonomous deliveries, owner replies, urgent and quiet-hour deliveries, behaviours and provider outcomes, plus `exercised` totals, the four `criteria` and `failures`; it has no message text. The exit code is non-zero when a criterion fails.

1. `daily_limit`: per local day, autonomous deliveries per channel class stay within `autonomous_per_day` (and limited instruments within their 24-hour limit).
2. `no_spam`: no autonomous fingerprint is delivered twice within the novelty window.
3. `quiet_hours`: every delivery inside quiet hours is `urgent`; deferred replies print only after quiet end.
4. `traceable`: every delivery has its explain chain (all policy checks passed, fingerprint, spoken episode, delivered attempt and receipt; for behaviours the trigger, `composed` audit row and provider call; for deferred rows the deferred episode and `policy_reevaluated`).

```sh
docker compose exec -T -e TMPDIR=/state neith machinectl simulate week scenarios/week_basic.yaml --report /state/week-report.json
```

The container's root is read-only, hence `TMPDIR=/state`. A week scenario has `name`, `start` (local `YYYY-MM-DDTHH:MM`), `days` (1–14), optional `step_minutes` (1–15) and `config` (the `config/neith.toml` sections over the defaults), and up to 200 `timeline` entries `{at: "D1 07:10" | "2026-11-02T07:10", event: {message, urgency, privacy, event_type} | owner_message: "…" | provider: down|up | repeat: {event, every_minutes, count}}` (at most 64 KiB; errors name the rule, never the value). See `scenarios/week_basic.yaml`.

## Owner dashboard (M2-04)

A small local page for writing to Neith. `docker compose up -d` (or `make up`) starts it as the `dashboard` service next to the worker, on the same image and state; open <http://localhost:8080/>.

- Write a message, choose `Normal` or `Acil` (urgent) and the channel `Yazdır` (print; `Telefon` arrives with M5) and send. The page records an `owner.message` event (`source: owner`, public) through the same Core intake as `machinectl inject`; the `neith` worker prints it. Owner messages skip novelty and the communication budget, but quiet hours defer a normal message until they end (`Acil` passes).
- Below the form: the last 20 owner messages with time, text, state, decision or waiting reason, attempts and a `neden?` link to the explain view (`/explain/<event-id>`, the `machinectl explain` chain without message text).
- JSON: `GET /api/messages`, `POST /api/messages` (`{"message":"…","urgency":"normal|urgent","channel":"print"}`), `GET /api/status` (redacted status), `GET /api/explain/<event-id>`.
- Reply wording comes from the `owner_reply` behaviour in the worker (M2-07); the page only shows state.
- Access: published on `127.0.0.1:8080` only, no login. Requests whose `Host` is not `localhost:8080` or `127.0.0.1:8080` are refused (DNS rebinding), a POST needs the same-origin `Origin` header, bodies are limited to 4 KiB, and a `default-src 'self'` CSP blocks external and inline assets. The owner's text is shown on this page only; logs carry IDs and codes.

```sh
curl -s -X POST http://localhost:8080/api/messages -H 'Origin: http://localhost:8080' \
  -H 'Content-Type: application/json' -d '{"message":"Merhaba","urgency":"normal","channel":"print"}'
```

## Demo and scenarios

```sh
docker compose exec -T neith machinectl demo printer --preview           # render only: no database, no device
docker compose exec -T neith machinectl demo printer --wait 30           # one fresh self-test slip, then its final state
docker compose exec -T neith machinectl scenario run scenarios/printer_poc.yaml --preview
docker compose exec -T neith machinectl scenario run scenarios/printer_poc.yaml
docker compose exec -T neith machinectl scenario replay printer_poc      # by name from $NEITH_SCENARIOS (default scenarios/)
```

`--preview` runs the same policy (without the history-based novelty and budget checks), routing and rendering as delivery and prints the message text, byte count and SHA-256 without storing or sending anything. Unlike `status` and logs, preview output contains content: it is an owner command run on demand. `demo printer` uses a new event ID each run, so each run prints once; with `--wait <seconds>` it polls until the job is no longer pending and, when delivered, reports `same_content` by comparing the stored payload's hash with the preview. Scenario events have fixed IDs: the first run records them, later runs and `scenario replay` report them `deduplicated` and print nothing. A scenario file holds `name`, an optional `description` and 1–20 events in the [event contract](docs/event-contract.md) shape (max 64 KiB); see `scenarios/printer_poc.yaml`.

## Weather source (M2-06)

The `sources/weather` crate (`neith-weather`) gives the heartbeat a cached weather reading without a provider call. It requests one [Open-Meteo](https://open-meteo.com/) forecast (HTTPS, no API key, 5 s timeout) for the home location: current temperature, apparent temperature, WMO weather code (mapped to a short Turkish description such as `açık`, `parçalı bulutlu`, `sağanak`), precipitation probability, today's min/max, sunrise and sunset, in `Europe/Istanbul` time.

- **How often:** a reading is reused for one hour; the next heartbeat after that fetches again, so at most about one request per hour. After a failed request it waits 10 minutes before retrying.
- **Offline:** a failure never reaches the caller loop. It gets the last reading flagged `stale: true` if that is at most 6 hours old, otherwise nothing; a stale reading is never reported as current.
- **Privacy:** the home coordinates (`NEITH_HOME_LAT` / `NEITH_HOME_LON`) live only in the untracked `.env` and are sent to Open-Meteo with each request; nothing else about the house is sent. They are not logged and do not appear in error messages. The cache (SQLite once wired into the core) holds only the weather values.

Tests use a local fake HTTP server and the recorded fixture `sources/weather/tests/fixtures/forecast.json` (generic coordinates 41.0, 29.0), so they need no network.

## Operate and verify

```sh
docker compose exec -T neith machinectl pause
# Intake continues and eligible events remain pending while paused.
docker compose exec -T neith machinectl resume
docker compose exec -T neith machinectl status
docker compose logs neith
# Remove and recreate the container; bind-mounted events, queue, and memory survive.
docker compose down
docker compose up -d --wait
docker compose exec -T neith machinectl inject patterns/manual-observation/event.json
# => deduplicated; no additional artifact
make check                          # tests, rustfmt, Clippy inside build image
python3 scripts/acceptance.py        # isolated Compose scenario, twice; requires Python 3
# Stop the stack without deleting data:
docker compose down
```

Shortcuts: `make up`, `make sample`, `make status`, `make pause`, `make resume`, `make down`. `make test` runs tests in a container with networking disabled, so tests never depend on the network. With Rust 1.90 installed, equivalent checks are `cargo fmt --all --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, and `cargo test --locked --workspace`.

A failed delivery stays failed until an operator repairs the cause and explicitly requests a retry. An in-doubt (`dead_letter`) or already delivered job can be printed again with an explicit replay:

```sh
docker compose exec -T neith machinectl retry ce011e12-3fe1-46a2-9684-2fbc72684b81   # failed -> pending, same delivery ID
docker compose exec -T neith machinectl replay ce011e12-3fe1-46a2-9684-2fbc72684b81  # failed/dead_letter/delivered -> pending, new delivery ID
```

`retry` changes only a failed event back to pending. `replay` never applies to suppressed or pending events. Automatic retry is limited to pre-byte device failures (see above). Original observations, decisions, rendered payloads, attempts, and successful receipts are retained in `var/state/neith.db`. Status and logs show metadata only; the database itself contains original private observations and must remain protected. Never commit or share `var/`.

## Milestone 0 boundaries

- `contracts/`: schema-v1 events, observations, channel-neutral intents/requests, attempts, memory records, `Driver`/`Transport` traits and channel classes.
- `core/`: SQLite migrations, runtime config and clock, policy pipeline and scheduler, durable queue, worker, fake provider, instrument registry/config, `machinectl`.
- `drivers/text-preview/`: stable text preview (32 columns by default), not a real printer encoding.
- `drivers/speech/` and `transports/telephony/`: call payloads, the telephony service client and its inbox (M4, [ADR 010](docs/decisions/010-call-channel.md), [ADR 014](docs/decisions/014-inbound-phone-disposition-dice.md)).
- `core/src/inbound.rs`, `core/src/stt.rs`: phone recordings, the speech-to-text connector, disposition and dice (ADR 014).
- `core/src/jobs.rs`, `core/src/proactive.rs`: jobs and reminders (cron, leads, missed/late), the proactive heartbeat check (ADR 016).
- `core/src/tools/`: the tool loop and the model's tools (search, fetch, weather, memory, reminders/jobs through the `JobStore` seam, clips and interactive call segments; [ADR 015](docs/decisions/015-tool-loop-and-core-tools.md)).
- `transports/file/`: simulator; atomic file artifacts and acknowledgement sidecars.
- `config/instruments.example.toml`: instrument configuration; copy to `config/instruments.toml`. Without it, the simulator is the only instrument. `machinectl instruments` shows the active set ([ADR 003](docs/decisions/003-instrument-model.md)).
- `patterns/manual-observation/`: one meaningful, manually triggered example.
- `scenarios/fixtures/` and `core/tests/`: golden output and regression scenarios.

Policy permits `observation.manual`, `owner.message` and `owner.call` (M4, call channel) events with normal or urgent urgency, subject to quiet hours, novelty and the communication budget (M2). Private events print only on a `print_private` instrument. Low-urgency and unknown event types are deliberately suppressed with a recorded reason. The optional `NEITH_PROVIDER=fake` is a deterministic local test double. The default `disabled` path constructs the intent directly from the observation.

Intentionally absent at M0 (several have since arrived in M1/M2): physical printing, width/encoding profiles, rate budgets, quiet hours, scheduled behaviors, model-backed providers, semantic memory, additional devices, network API, dashboard, authentication, MQTT, Asterisk, cloud deployment, and server migration. These belong to later milestones. See [architecture](docs/architecture.md), [contract](docs/event-contract.md), [decisions](docs/decisions/001-m0-local-core.md), and [contributing](CONTRIBUTING.md).

## Limits and recovery

The file simulator deduplicates by durable event/delivery ID and atomically publishes text plus receipt. Reinjecting an existing ID with changed content is an error. Core holds a SQLite write transaction through each short file delivery, so multiple workers serialize and a completed pause command fences later delivery. A crash after artifact publication but before database commit is recovered by validating and reusing the artifact. This is a file-simulator guarantee, not a claim about physical printer exactly-once delivery. Do not delete artifacts independently of the database or share one output directory across independent databases.

M0 memory is a durable witness index, not inferred knowledge. There is no retention policy, and status lists all events; this is a small local proof of concept. Stop the stack before backing up, then copy **both** `var/state` and `var/output` together. Restore both while stopped. Schema 1 is initialized transactionally; unknown future schema versions are refused. Rollback means restoring the matching backup and image, not running a destructive down migration.
