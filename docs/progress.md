# Neith progress and next task

Last updated: 2026-10-31.

**Current state:** M1 active since 2026-10-06. Done: M1-01 transport ([ADR 002](decisions/002-m1-printer-transport.md)), M1-02 instrument model ([ADR 003](decisions/003-instrument-model.md)), M1-03 ESC/POS driver, M1-04 `usb-lp` + `tcp-raw` transports, M1-05 crash-safe dispatch ([ADR 004](decisions/004-crash-safe-dispatch.md)). Real prints through Core succeeded over USB (2026-10-06) and over the LAN (2026-10-31: `a1c3e5f7-…` before M1-05; `bb75422b-…` delivered and replayed after M1-05 with the `DLE EOT` pre-flight). The printer has no Turkish code page, so it runs CP437 with a fallback for ğşıİĞŞ (owner accepted).
**Database:** schema 2 since 2026-10-31 (M1-05). The schema-1 restore point is `var/state/neith.db.schema1` (untracked); older binaries refuse schema 2. Rollback = stop the stack, restore the copy, start the old image.
**Next task:** M1-06, per-instrument `delivery enable|disable` (acceptance in the table below). Required, with M1-05, before unattended physical output.
**Owner direction (2026-10-06):** support simple printers over USB and LAN through configurable driver × transport instruments; phones and other devices follow the same model later. The owner made the attached thermal printer available for test prints.
**Owner direction (2026-10-31):** single developer, so work directly on `main`; commits and pushes are part of finishing a task (feature branch `m1-instruments` was fast-forwarded into `main` and deleted). Test prints are authorized when a task needs one; unattended output still waits for M1-05/M1-06. The owner delegated HT802 configuration to the agent for when M5 reaches it (M4 first); admin credentials are in the untracked `.env`. The owner's wider vision is captured in [vision](vision.md); decisions so far: brain on the owner's Claude Max 5x and Codex subscriptions through Neith-owned connectors (Hermes pattern, `claude -p` gateway; never touching OAuth tokens), Piper TTS with a robotic post-effect, DTMF menu first, a self-triggered heartbeat that knows date and weather, a minimal local dashboard (message in, print or call out) proposed as an M2 deliverable, and no provider spending cap but full per-call usage tracing. None of this changes M1.
**Host:** Docker Engine 29.1.3 + Compose 2.40 installed on the main Linux PC (Pop!_OS 24.04, x86_64) on 2026-10-06; `make check` passed natively there (30 tests, rustfmt, Clippy).
**Device LAN (2026-10-31, host setup, not milestone work):** isolated `10.10.10.0/24` on `enp129s0` (PC `10.10.10.1`, no gateway/DNS/NAT, Wi-Fi keeps the default route), DHCP from `neith-dhcp.service` (`deploy/network/`). Grandstream **HT802V2** (2 FXS; the roadmap says HT801) at reserved `10.10.10.2` with a Harel analog phone on FXS 1; admin login works, FXS1 is unconfigured, config exported to `var/ht802/`. XPrinter POS-80 on the LAN at static `10.10.10.3` (raw ESC/POS on tcp/9100); `config/instruments.toml` uses `tcp-raw` for `printer-1`. Docker 29 leaves the FORWARD policy at ACCEPT, so `deploy/network/neith-forward-guard.sh` adds a DOCKER-USER drop rule (installer updated; **owner must rerun `sudo deploy/network/install-neith-dhcp.sh`**). A throwaway telephone spike (`deploy/pbx-spike/`, Asterisk on the host network) rang the Harel phone and spoke Turkish on 2026-10-31 (owner confirmed audio and the NEITH caller-ID); `say.sh` repeats it with any text; HT802 FXS1 now registers to `10.10.10.1`. The spike container may still be running; stop it with the `down` command in §9.1 of the network doc. M4 still designs the real telephony; see [device network](neith-device-network.md) §9.1. Details in [device network](neith-device-network.md).
**Proposed order (2026-10-31, owner asked for a fast path to the telephone without skipping printer work):** M1 → M2 → M4 → M5 → M3 → M6 → M7. M3 needs a second printer purchase and does not gate the phone; M4 (hardware-free lab) and M5 (HT802, already on the LAN) come right after M2. Inside M2 the provider connector and the owner dashboard come first, then the three roadmap behaviours. The roadmap's one-active-milestone rule still holds. Owner objection, if any, reverts to the roadmap order.
**Owner input pending:** rerun the installer for the forward guard; confirm one receipt came out of the LAN test print and a paper-out drill with the owner present (the M1-05 reprint `5fa575b5-…` printed fine; the two earlier slips came out malformed while paper ran out, and the pre-flight did not stop them); a reboot test of the device LAN at a convenient time (`deploy/network/neith-netcheck.sh` after reboot).

This file is the handoff point for humans and agents. The [roadmap PDF](../retro_sentience_incremental_roadmap.pdf) is the scope and sequencing authority. [Verification](verification.md) records M0 evidence; [task log](task-log.md) records work history. The bootstrap prompt is the historical M0 assignment.

## Milestone map

| Milestone | State | Outcome / completion gate |
| --- | --- | --- |
| M0 — Core and simulation | Complete | Rust workspace, Compose, durable events/queue/memory, fake provider, file simulator, inject/status/pause/resume, offline tests and restart deduplication |
| M1 — One controlled physical printer | Active since 2026-10-06 | Same intent previews and prints once; printer integration, 58/80 mm rendering/encoding, bounded retry/dead letter/manual replay, hourly/daily physical limits, pause and crash/failure drills |
| M2 — First autonomous behaviors | Not started | Scheduler, quiet hours, communication budgets, novelty, three deterministic behaviors, episodic memory/retention, provider fallback, accelerated-week simulation. Owner additions (2026-10-31): `claude-code`/`codex` connectors with usage tracing, heartbeat with weather, minimal owner dashboard ([vision](vision.md) 3.1, 3.8–3.10) |
| M3 — Second printer and channel semantics | Not started | Operational/private routing, no private fallback leakage, capability/availability handling, correlation, unplug/replug behavior |
| M4 — Hardware-free telephone lab | Not started | Local Asterisk/softphone, TTS/audio fixtures, call lifecycle, timeout/retry, simulated voicemail event; no telephone purchase |
| M5 — Real analog telephone | Not started | After M4 software acceptance: HT801/analog phone integration, ring/playback/hangup, emergency stop/night policy, independent printer operation |
| M6 — Two-way telephone and voicemail | Not started | Record/store/transcribe/review, deferred correlation, software mailbox, sensitive-audio retention/deletion; physical answering machine optional later |
| M7 — Existing home server | Not started | Same image and data, backup/restore, lifecycle configuration, health/log rotation/restart, device mapping, rollback demonstration |

One milestone is complete out of eight; this is **not** a time-based percentage. Milestones differ in effort and hardware dependencies. The initial printer POC spans M0–M2, so M0 completion is not completion of the entire POC.

## Verified M0 baseline

- `make check`: 12 Rust tests passed; rustfmt and Clippy passed.
- `python3 scripts/acceptance.py`: two final passes, including kill/recreate, durable pause/queue/memory, private suppression, failure/retry, post-inspection delivery, and deduplication.
- Root Compose stop/recreate/replay: one delivered attempt, one memory record, one artifact. Stack was stopped cleanly.
- Verification platform: Linux ARM64 containers on Docker Desktop/macOS, not a separate native Linux host.
- Important decision: SQLite DELETE rollback journaling; state and artifacts must be retained together. Physical exactly-once delivery is not established.
- Source evidence: [verification](verification.md), [ADR 001](decisions/001-m0-local-core.md), `core/tests/scenario.rs`.
- Runtime evidence under ignored `var/` is local only. New clones reproduce it with the documented commands.

## Next three technical tasks

These are a queued plan, not work already performed. Physical output stays disabled until the owner explicitly authorizes it.

| ID | State | Bounded assignment | Acceptance / dependency |
| --- | --- | --- | --- |
| M1-01 | Done 2026-10-06 | Printer transport spike. | [ADR 002](decisions/002-m1-printer-transport.md): XPrinter POS-80 (`1fc9:2016`, ESC/POS) via kernel `usblp` device passthrough; port the printatronics ESC/POS subset. |
| M1-02 | Done 2026-10-06 | Instrument model: `Driver`/`Transport` traits, `ChannelClass` routing, payload = media type + preview + bytes, `config/instruments.toml` registry, `machinectl instruments`. | [ADR 003](decisions/003-instrument-model.md). Simulator is the default instrument; M0 fixture and behaviour unchanged. 17 tests, Clippy, `make check`, and two acceptance passes on native Linux. |
| M1-03 | Done 2026-10-06 | `drivers/escpos`: 58/80 mm profiles, word wrap, centered header, feed/cut, CP857/CP437 with folding and `?` replacement; preview decoded from the sent bytes. | Golden `scenarios/fixtures/escpos-{80,58}mm.{bin,txt}` (Turkish sample) + 5 unit tests. CP1254 was added. On the XPrinter, indices 0–99 have no CP857 or WPC1254, and 48 columns were confirmed by a ruler print. The local config uses `cp437`/`0` with a Turkish ASCII fallback, verified by a confirmation print. |
| M1-04 | Done 2026-10-06 | `transports/usb-lp` (status ioctl, non-blocking write with deadline) and `transports/tcp-raw` (connect/write timeouts, half-close); typed `DeviceError` codes in attempts and `last_error` in status; `compose.printer.yaml`; udev rule `deploy/udev/99-neith-printer.rules` installed on this host. | 29 tests (temp file, FIFO stall, `/dev/full`, loopback listener, refused, unresolved), Clippy, `make check`, two acceptance passes. Live: demo event printed once via container on `/dev/neith-printer-1`; reinjection deduplicated. LAN transport not yet printed through on hardware; since 2026-10-31 the same printer is on the LAN at `10.10.10.3:9100` (status query only so far). |
| M1-05 | Done 2026-10-31 | Crash-safe at-most-once dispatch: `claim` commits `dispatching` before device I/O, `complete` records the outcome; `recover` at `run` startup dead-letters in-doubt jobs; `machinectl replay <id>` (new delivery ID); bounded retry (15 s, 60 s) only for pre-byte codes; `tcp-raw` `DLE EOT 1-4` pre-flight (`printer_offline`, `cover_open`, `paper_out`, `printer_error`, `status_timeout`, `status_invalid`); schema-2 migration. Spec: [tasks/m1-05-crash-safe-dispatch.md](tasks/m1-05-crash-safe-dispatch.md); [ADR 004](decisions/004-crash-safe-dispatch.md). | `make check`: 39 tests, rustfmt, Clippy. `scripts/acceptance.py`: two passes incl. the dead-letter/replay drill (`var/acceptance-85e9f715157c`, `var/acceptance-420f71011549`). Physical (owner-authorized, 2 prints): `bb75422b-…` delivered over `tcp-raw` to `10.10.10.3:9100` (1 attempt, no error), then replayed as delivery `aadbe2c8-…` (2 attempts, both delivered); startup log `schema_version: 2`, no dead letters. Two owner-approved spec deviations recorded in ADR 004 (status-byte bit 1; test 4 uses `complete(Err("write_timeout"))`). |
| M1-06 | Ready (next) | Per-instrument physical enable: `delivery_enabled` per instrument in the DB (default off for non-simulator instruments), `machinectl delivery enable|disable <instrument-id>`, status shows it, worker skips disabled instruments (jobs wait as `pending`, no retry burn). Matches the roadmap's `machinectl delivery enable printer-1`. | Disabled instrument prints nothing across restart; enable flushes the waiting job once; `pause` still overrides everything; acceptance script covers it. Depends on M1-05 for the pending/dispatching states. |

Remaining M1 work, added as slots free up: hourly/daily physical budgets, `LPGETSTATUS` pre-flight changes for USB (the `tcp-raw` pre-flight landed with M1-05), `machinectl demo printer`, and operator-present physical drills (pause, cover open, paper out, cable/power pull, crash/restart during a real send).

Optional later: custom glyphs (`ESC &`) or a raster text mode if full Turkish on this printer becomes important.

## Handoff procedure

At the end of every task, update this file with:

- Task ID and state; concrete changes and files.
- Exact verification commands and results; distinguish executed checks from planned checks.
- Any hardware/environment limitation or owner input required.
- The next ready task and its acceptance criteria, or a precise blocker.
- Milestone state only when its full exit criteria are demonstrated.

Keep longer implementation history in `docs/task-log.md`. Do not duplicate the tracker into a second competing checklist. GitHub can display this file directly; issues or a project board can be added later if collaboration requires them.

## Reusable prompt for a new agent

Open a new task using this repository and paste:

> Read AGENTS.md and docs/progress.md, then inspect the relevant roadmap milestone, code, and verification evidence. Continue an in-progress task; otherwise execute the first ready task. If no milestone is active, start the next incomplete milestone. State the task ID and plan, complete that one bounded task, run the relevant checks, and update docs/progress.md and docs/task-log.md with results, blockers, and the exact next action. Do not expand into later tasks or milestones, enable physical output, or commit/push without explicit authorization. Ask only when a missing fact prevents safe, compatible progress.

This prompt currently selects **M1-06**, not the entire M1 implementation. Commits to `main` are part of task completion (owner direction 2026-10-31). To request a whole phase instead, replace “complete that one bounded task” with “complete only the selected milestone, stopping at its acceptance boundary”; physical-output authorization still needs to be explicit.

Repository-held instructions and self-contained plans let a new agent continue without relying on another chat's memory; see [OpenAI's repository planning guidance](https://developers.openai.com/cookbook/articles/codex_exec_plans).
