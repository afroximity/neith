# Neith

Neith is a self-hosted ambient intelligence runtime: it records observations, decides whether to speak, renders a message for an instrument, and remembers the delivery outcome. Milestone 0 proves this flow locally with a simulated thermal printer. No physical device or LLM is required.

## Progress and agent handoff

Milestone 0 is complete; Milestone 1 (one physical printer) is active, with the transport decided in [ADR 002](docs/decisions/002-m1-printer-transport.md). Track remaining phases and the next bounded task in [docs/progress.md](docs/progress.md). New agents should start with [AGENTS.md](AGENTS.md); the tracker contains a reusable continuation prompt.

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

LAN instruments (network printers, the telephone adapter) live on an isolated host Ethernet network, `10.10.10.0/24`, served by `deploy/network/`; see [device network](docs/neith-device-network.md).

Receipts for devices say `submitted`: the printer accepted the bytes; paper output is not confirmed. Failures are recorded with a code (`device_missing`, `paper_out`, `connection_refused`, `write_timeout`, ...) in `machinectl status` and are not retried automatically. M1 does not yet have crash-safe dispatch or output budgets: do not leave a physical printer configured unattended.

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

Delivery failure is terminal until an operator repairs the output directory and explicitly requests a retry:

```sh
docker compose exec -T neith machinectl retry ce011e12-3fe1-46a2-9684-2fbc72684b81
```

This changes only a failed event back to pending; it does not replay delivered or suppressed events. There is no automatic retry loop. Original observations, decisions, rendered payloads, attempts, and successful receipts are retained in `var/state/neith.db`. Status and logs show metadata only; the database itself contains original private observations and must remain protected. Never commit or share `var/`.

## Milestone 0 boundaries

- `contracts/`: schema-v1 events, observations, channel-neutral intents/requests, attempts, memory records, `Driver`/`Transport` traits and channel classes.
- `core/`: SQLite migrations, deterministic policy, durable queue, worker, fake provider, instrument registry/config, `machinectl`.
- `drivers/text-preview/`: stable text preview (32 columns by default), not a real printer encoding.
- `transports/file/`: simulator; atomic file artifacts and acknowledgement sidecars.
- `config/instruments.example.toml`: instrument configuration; copy to `config/instruments.toml`. Without it, the simulator is the only instrument. `machinectl instruments` shows the active set ([ADR 003](docs/decisions/003-instrument-model.md)).
- `patterns/manual-observation/`: one meaningful, manually triggered example.
- `scenarios/fixtures/` and `core/tests/`: golden output and regression scenarios.

Policy permits only public `observation.manual` events with normal or urgent urgency. Private, low-urgency, and unknown event types are deliberately suppressed with a recorded reason. The optional `NEITH_PROVIDER=fake` is a deterministic local test double. The default `disabled` path constructs the intent directly from the observation.

Intentionally absent: physical printing, width/encoding profiles, rate budgets, quiet hours, scheduled behaviors, model-backed providers, semantic memory, additional devices, network API, dashboard, authentication, MQTT, Asterisk, cloud deployment, and server migration. These belong to later milestones. See [architecture](docs/architecture.md), [contract](docs/event-contract.md), [decisions](docs/decisions/001-m0-local-core.md), and [contributing](CONTRIBUTING.md).

## Limits and recovery

The file simulator deduplicates by durable event/delivery ID and atomically publishes text plus receipt. Reinjecting an existing ID with changed content is an error. Core holds a SQLite write transaction through each short file delivery, so multiple workers serialize and a completed pause command fences later delivery. A crash after artifact publication but before database commit is recovered by validating and reusing the artifact. This is a file-simulator guarantee, not a claim about physical printer exactly-once delivery. Do not delete artifacts independently of the database or share one output directory across independent databases.

M0 memory is a durable witness index, not inferred knowledge. There is no retention policy, and status lists all events; this is a small local proof of concept. Stop the stack before backing up, then copy **both** `var/state` and `var/output` together. Restore both while stopped. Schema 1 is initialized transactionally; unknown future schema versions are refused. Rollback means restoring the matching backup and image, not running a destructive down migration.
