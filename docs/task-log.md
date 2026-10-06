# Milestone 0 task log

Read all 16 roadmap pages and the bootstrap prompt before edits. Initial directory contained only those two files, no Git metadata, Rust code, tests, or unrelated changes. The bootstrap narrows the roadmap to M0 with a thermal text preview, one manual Pattern, and explicit failure recording.

Implementation plan (three work items):
1. Versioned contracts and SQLite event, queue, memory, decision, and attempt records.
2. Deterministic policy, renderer, atomic file simulator, optional fake provider, and local CLI/Compose workflow.
3. Automated scenarios, container restart/failure drills, and contributor documentation.

No hardware, external provider, scheduler, future device scaffolding, or later milestone implementation is authorized.

Implementation and verification completed within M0. Created four Rust crates, a single runtime/CLI, schema-v1 migration, one manual Pattern, file artifacts/receipts, deterministic suppression, durable pause/queue/memory, explicit failed-delivery retry, Compose and contributor docs. Dependencies are locked and base images pinned by digest.

The owner explicitly authorized build dependency downloads after automatic approval review blocked them, and authorized a Docker Desktop restart to recover stalled bind mounts. Owner confirmed unrelated Adminer/PostGIS containers were personally stopped; their data was left alone.

Final Rust suite: 12 passed, 0 failed; formatting and Clippy passed. Final expanded Compose acceptance: two passes, including SIGKILL, recreation, failure/retry, private suppression, host DB inspection, and deduplication. See docs/verification.md for evidence paths and host limitations.

Final root workflow passed: healthy worker -> `docker compose down` -> `docker compose up -d --wait` -> `make sample` returned `deduplicated` -> `make status` showed one delivered attempt and one memory record -> health passed -> `docker compose down`. Exactly one root print artifact remains and matches the golden fixture. Neith is stopped cleanly; all data and acceptance evidence are preserved.


## 2026-09-30 — Repository publication and agent handoff

Owner authorized creating the GitHub repository and making the initial commit. Added AGENTS.md and docs/progress.md with the M0 evidence, M1–M7 milestone map, three bounded upcoming tasks, and a reusable next-agent prompt. M1 remains unstarted; this is tracking/documentation work only. Runtime data and environment files remain ignored.


## 2026-10-06 — M1 activated; M1-01 printer transport spike

Owner asked to pull the repository on the main Linux PC and proceed with the next implementation; M1 activated with M1-01. Read-only inspection: attached XPrinter POS-80 (`1fc9:2016`, ESC/POS, bidirectional) bound to kernel `usblp` at `/dev/usb/lp2`; no CUPS queue; Docker Engine and Rust absent on this host. Inspected `afroximity/printatronics` at `f2249e8` (ESC/POS builder, `nusb` USB transport verified on macOS only, Rust 1.96). Recorded ADR 002: `usblp` char-device passthrough via an opt-in Compose override, ported ESC/POS subset, honest `submitted` acknowledgement, and at-most-once dispatch for crash safety. Updated progress tracker with M1-02/M1-03 and owner inputs. Documentation only: no build, tests, device writes, ioctls, or system configuration changes. `make check` not run (no Docker on host; no code changed).

Later the same day, with owner-authorized sudo, installed Ubuntu `docker.io` 29.1.3, `docker-compose-v2` 2.40.3 and `docker-buildx` 0.30.1 and added the owner to the `docker` group. `make check` passed on native Linux x86_64: 12 tests passed, rustfmt and Clippy clean. `scripts/acceptance.py` not yet run on this host.

Owner rejected the M0 `network_mode: none` runtime restriction; it was an M0 agent choice, not an owner requirement, and Neith will call LLM providers and LAN devices. Removed it from `compose.yaml` and `scripts/acceptance.py` and updated the README, architecture, and ADR 002. No ports are published. Dockerfile test/lint steps keep `--network=none` so the test suite stays offline-deterministic.

## 2026-10-06 — M1-02 instrument model

Owner approved the driver × transport × channel-class design (ADR 003) and made the thermal printer available. Moved `renderers/thermal` → `drivers/text-preview` and `adapters/simulated-printer` → `transports/file`. Added `Driver`/`Transport` traits, `ChannelClass`, `AckLevel`, and hex-encoded payload bytes to contracts. Added `core::instruments` (TOML config, validation, registry, routing) and `machinectl instruments`. Compose mounts `./config` read-only. Verification on native Linux: 17 tests passed (6 new), rustfmt and Clippy clean, `make check` passed, `scripts/acceptance.py` two passes (`var/acceptance-62509475f1be`, `var/acceptance-5fd555a50952`).

## 2026-10-06 — M1-03 ESC/POS driver, M1-04 USB/LAN transports, first real print

Owner made the thermal printer available. Printed one code-page probe receipt directly (`ESC t` 0–50 with CP857 Turkish sample, plus a column ruler) after `LPGETSTATUS` reported `0x08`. Added `drivers/escpos` (ported command subset from printatronics, CP437/CP857 tables generated from Python codecs, folding, word wrap, golden fixtures), `transports/usb-lp`, `transports/tcp-raw`, `DeviceError` codes, `last_error` in status, `compose.printer.yaml`, and `deploy/udev/99-neith-printer.rules` (installed with owner-authorized sudo). A test caught the 19-character header overflowing narrow profiles; it now wraps. End-to-end: `docker compose -f compose.yaml -f compose.printer.yaml up` → `machinectl instruments` (printer-1, escpos, usb-lp) → injected `5b0f3c1e-…` → delivered, `submitted` receipt, one physical print → reinjection deduplicated → stack stopped. `make check` passed (29 tests, rustfmt, Clippy); `scripts/acceptance.py` two passes. Local `config/instruments.toml` (untracked) points at `/dev/neith-printer-1`.

Owner read probe 1: no `ESC t` index 0–50 prints CP857 Turkish correctly. Only ü/ö/ç, which share bytes with CP437/850, came out right; index 13 looked Arabic, so this clone does not follow Epson numbering. Ruler confirmed 48 columns at 80 mm. Printed probe 2: indices 0–99, each line with both CP857 and Windows-1254 samples. Added `cp1254` to the driver and a Turkish-letter ASCII fallback (ğ→g, ş→s, ı→i, …) instead of `?`. 30 tests pass; Clippy is clean.

Owner read probe 2: no index 0–99 shows İ/Ğ/Ş/ğ/ş/ı on either the CP857 or the Windows-1254 side. The owner accepted that this printer lacks those glyphs. Local config switched to `cp437`, index 0. Confirmation event `7d2e9a40-…` printed through the Compose stack with the printer override (delivered, no error), then the stack was stopped.
