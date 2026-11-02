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

## 2026-10-31 — Device LAN for Ethernet instruments (host setup)

Owner request: isolated, persistent Ethernet network for Neith devices without touching Wi-Fi internet. Inspection found `enp129s0` (RTL8126, 100 Mb/s to an unmanaged TP-Link switch) with no DHCP server. A passive capture identified the HT802 sending DHCP DISCOVER (MAC `ec:74:d7:fa:6f:c6`, vendor class `HT8XXV2`). Added the NetworkManager profile `neith-lan` (`10.10.10.1/24`, `never-default`, no DNS, IPv6 link-local; `ipv4.method shared` avoided because it adds NAT). Added `deploy/network/` with a DHCP-only dnsmasq (`port=0`, bound to `enp129s0`, no router/DNS options, HT802 reserved at `10.10.10.2`), a systemd unit, an installer (run by the owner with sudo) and `neith-netcheck.sh`. Verified: HT802 lease ACK with no option 3/6; ping <1 ms; tcp/22, 80, 443 open (Grandstream cert, dropbear SSH); a `neith-dev` container reaches `10.10.10.2:443` via the default bridge; Ethernet disconnect/reconnect re-selects `neith-lan`; default route and HTTPS unchanged before and after. Not verified: reboot, iptables FORWARD policy (needs root), HT802 model/firmware/SIP config (needs admin credentials). XPrinter absent from USB since 14:32 and not re-enumerated after re-plugging. Write-up: `docs/neith-device-network.md`.

Later the same day the owner moved the XPrinter POS-80 from USB to the switch. It kept its old static `192.168.1.111/24` (gw `192.168.1.1`, DHCP off) and sent no DHCP or gratuitous ARP even across a restart. Reached it through a temporary runtime address `192.168.1.10` on `enp129s0`. Its LAN module ("J-Speed Ethernet Interface Module", MAC `00:61:d6:27:f4:bc`, HTTP/0.9 web page, no login) was set, with owner approval, to static `10.10.10.3/24`, gateway `0.0.0.0`, then restarted; the temporary address was removed with `nmcli device reapply`. `DLE EOT 1-4` on tcp/9100 returns `16 12 12 12` (online, no error, paper present) from host and container; nothing was printed. Local untracked `config/instruments.toml` switched `printer-1` to `tcp-raw` `10.10.10.3:9100` (USB line kept as a comment); `machinectl instruments` loads it. `neith-netcheck.sh` now checks the printer over TCP; docs updated.

## 2026-10-31 — Pre-phase review, first LAN print, HT802 access, main-only workflow

Owner asked for a full check before continuing with the milestones. Review found: network and printer healthy (`neith-netcheck.sh` all OK), `make check` passing (cached), working tree clean, no LAN print through Neith yet, and two M1 gaps: `tick()` holds one transaction across device I/O (restart after a mid-send kill would reprint), and `tcp-raw` has no pre-flight status (the LAN module buffers jobs while offline). Owner decisions: (1) authorized one `tcp-raw` test print; (2) M1-05 absorbs the `DLE EOT` pre-flight and M1-06 adds per-instrument `delivery enable|disable`; (3) provided HT802 admin credentials (stored in untracked `.env`) and delegated HT802 configuration to the agent when M5 is reached; (4) reported `-P FORWARD ACCEPT` on Docker 29; (5) authorized merging to `main`, pushing, and working directly on `main` from now on.

Executed: `docker compose up -d --build --wait`; `machinectl instruments` → `printer-1 escpos tcp-raw`; injected `a1c3e5f7-…` → `delivered` (1 attempt, no error); reinjected → `deduplicated`; `docker compose down`. `main` fast-forwarded to `8be9f89`, pushed, `m1-instruments` deleted locally and on origin. HT802: logged in read-only (`HT802V2`, FXS1 unconfigured, DHCP, clock 2026-03-18), exported `config.bin`/`config.xml`/encrypted export to `var/ht802/` (mode 600), logged out; nothing changed on the device; web API shape documented. Added `deploy/network/neith-forward-guard.{sh,service}` (DOCKER-USER drop for new flows from `enp129s0`) and wired them into the installer; owner must rerun it with sudo. Wrote `docs/vision.md` from the owner's description with open questions. Updated AGENTS.md (main-only workflow), progress tracker (M1-05 scope, M1-06), and the device network doc.

## 2026-10-31 — Vision decisions round two

- Owner answered the connector and input questions: Claude Max 5x; `claude-code` connector the Hermes way first, `codex` second, OpenRouter maybe later; a self-triggered heartbeat that knows the day and weather; a minimal local dashboard where a typed message comes back as a print or a call; no provider cap, but per-call usage tracing.
- Recorded in `docs/vision.md` (sections 3.1, 3.7–3.10, 4, 5) and the progress state block. Dashboard placement proposed as an M2 fourth deliverable, pending the owner's nod; three small questions remain (weather location, ChatGPT plan, dashboard placement). No code changes; M1-05 remains the next task.
- Later the same day: weather coordinates went into `.env`; ChatGPT Plus noted; dashboard-in-M2 accepted; owner asked for the fastest path to the telephone PoC without skipping printer work, so a milestone order M1 → M2 → M4 → M5 → M3 is proposed in `docs/progress.md`. M1-05 started.

## 2026-10-31 — M1-05 crash-safe dispatch, dead letter, replay, `tcp-raw` pre-flight

Owner assigned M1-05 per `docs/tasks/m1-05-crash-safe-dispatch.md` and authorized two prints (one delivery, one replay).

- Changed: `Core::tick` is now `claim` (transaction A: render, commit `dispatching`) → device I/O with no transaction → `complete` (transaction B, only for rows still `dispatching`); `recover` (dead letter, `in_doubt` attempt), called once by `machinectl run`; `replay` (new delivery ID) and `machinectl replay`; `PRE_BYTE_CODES` with backoff `[15 s, 60 s]` and `set_retry_backoff`; `next_attempt_at`/`dispatch_started` in status; `core/migrations/002_dispatch.sql` (table rebuild, rowid kept, foreign keys off around the transaction, `foreign_key_check`); `tcp-raw` `DLE EOT 1-4` pre-flight with `preflight`/`status_timeout_ms` config; acceptance dead-letter/replay drill; ADR 004, architecture, README, example config. The usb-lp codes in the allowlist were checked against `transports/usb-lp/src/lib.rs` (all return before the first write).
- Spec deviations, approved by the owner before implementation: status bytes are valid when `b & 0x93 == 0x12` (the spec's "bit 1 set → invalid" contradicted its own vectors and the real printer); test 4 uses `claim` + `complete(Err("write_timeout"))` because a ≤2048-byte message cannot stall a loopback socket (measured 0.65–1.8 MB absorbed). Pre-flight I/O errors other than timeout/EOF map to `device_unreachable` (spec did not name them).
- Verified: `make check` passed (39 tests, rustfmt, Clippy); `python3 scripts/acceptance.py` two passes (`var/acceptance-85e9f715157c`, `var/acceptance-420f71011549`).
- Physical: `var/state/neith.db` copied to `var/state/neith.db.schema1` first (restore note: the first `run` rewrites the DB to schema 2 and older binaries refuse it; rollback = stop, restore the copy, start the old image). `docker compose up -d --build --wait` → `started` with `schema_version: 2`, no recovery; `machinectl instruments` → `printer-1 escpos tcp-raw`; injected `bb75422b-6bba-4f79-9167-87bc0f465c9a` → delivered (1 attempt, no error); `machinectl replay` → delivery `aadbe2c8-95d5-486c-a558-35732713f21a` → delivered (2 attempts); `docker compose down`. Receipts say `submitted`; the owner has not yet confirmed the two slips on paper.
- Left out (per spec): M1-06, hourly/daily budgets, USB `LPGETSTATUS` pre-flight changes, operator-present drills (cover open, paper out, cable pull, kill during a real send). Next: M1-06.

## 2026-10-31 — Telephone spike: Neith called the owner

- Owner request: a quick proof that Neith can ring the Harel phone and speak. Built `deploy/pbx-spike/` (Asterisk 20 on the host network, bound to 10.10.10.1:5060; espeak-ng Turkish greeting at 8 kHz; call-file originate). Configured HT802 FXS1 through its web API (P271, P47, P35, P36, P34, P3, P32=1). Registration confirmed on both sides; the call rang, was answered, the greeting played, the call hung up. First attempt played nothing because the Ubuntu package's sound directory is `/usr/share/asterisk/sounds`; fixed in the entrypoint.
- Not milestone work: M1 stays active, M1-05 spec is ready for the executing agent. The spike's findings (host-network PBX, HT802 parameter map, API token rotation) feed M4/M5 and are recorded in `docs/neith-device-network.md` §9.1.
- Later: `say.sh` added (arbitrary text per call); owner confirmed clear audio and the NEITH caller-ID on the Harel display. Findings for M4/M5 recorded in the network doc §9.1 and the TTS baseline note in `docs/vision.md` 3.4. Session closed with M1 active, M1-05 spec ready for the executing agent, owner actions still pending (installer rerun, LAN receipt confirmation, reboot test).

## 2026-10-31 — M1-05 follow-up: reprint after paper refill

The owner reported the printer had been out of paper during the M1-05 physical check and asked for one more test print after refilling. A status query returned `16 12 12 12` (healthy). `machinectl replay bb75422b-…` → delivery `5fa575b5-7a98-45a7-86fb-313956a50f7b` → delivered (3 attempts, no error); stack stopped. Open question: the two earlier sends passed the `DLE EOT` pre-flight although paper was reportedly out. Either the paper ran out during the first slip, or this printer's LAN status does not report paper end. Needs the operator-present paper-out drill (already listed in the remaining M1 drills) before the pre-flight is trusted for paper-out.
Owner feedback: the `5fa575b5-…` reprint came out on paper. The two earlier M1-05 slips were malformed (paper running out), so they cannot confirm or rule out paper-out detection; the operator-present paper-out drill stays open.

## 2026-10-31 — M1-06, M1-07, M1-08, M1-09 in one batch (parallel agents)

Owner asked for a large batch with subagents. Specs written first (`docs/tasks/m1-06-07-delivery-gate-and-budgets.md`, `m1-08-probe-and-drills.md`, `m1-09-demo-and-scenarios.md`, commit `fee50c6`), then three agents in separate worktrees; this session merged, reviewed and ran the checks.

- M1-06/07: schema 3 (`instrument_settings`, `audit`), physical instruments default disabled, `machinectl delivery`, rolling hourly/daily budgets (physical default 10/40), `waiting` reasons in status, `machinectl audit`, `suppressed_duplicate` on re-inject, injectable clock, ADR 005, acceptance block. `scripts/acceptance.py` image tag is overridable with `NEITH_ACCEPTANCE_IMAGE`.
- M1-08: `DeviceStatus`/`Transport::probe`, `machinectl probe`, usb-lp `LP_SELEC` and char-device ioctl hardening (`/dev/full` test now expects `status_invalid`), drill runbook `docs/drills/m1-physical-drills.md`, ADR 004 probe section.
- M1-09: `core/src/demo.rs` (`preview`, scenario parser via `serde_yaml`, `demo`/`scenario` commands), `delivery_request` factored out of `inject`, `rendered_digest`, `sha2`, runtime image copies `scenarios/`.
- Integration: `main.rs`/README/lib.rs conflicts resolved; demo code and tests adapted to `status(&registry)` and default-off physical instruments; `demo --wait` reports `waiting`; budgets exclude `render_or_delivery_failed`/`instrument_unavailable` (no device I/O, ADR 005 updated).
- Verified: `make check` passed (60 tests, rustfmt, Clippy); `python3 scripts/acceptance.py` two passes (`var/acceptance-b53b7b281a15`, `var/acceptance-c296d9cccecf`).
- Physical (owner-authorized test prints, 2 slips): DB copied to `var/state/neith.db.schema2`; `up --build` → `schema_version: 3`; `probe printer-1` → `16121212` ready; `scenario run --preview`; `delivery` → printer-1 disabled (default); `scenario run` → `5c3a9e1d-…` pending `delivery_disabled`, nothing printed; `delivery enable printer-1` → delivered (1 attempt); `scenario replay printer_poc` → deduplicated, audit `suppressed_duplicate`; `demo printer --wait 30` → `e1f4da5d-…` delivered, `same_content: true`. Then `delivery disable printer-1`, `docker compose down`.
- Also drafted `docs/tasks/m2-plan.md` (M2 breakdown, not active). Next: M1-10 operator drills with the owner present.

## 2026-10-31 — M1-10 drills, M2 batch 1

- M1-10 (owner present): paper out PASS (LAN module reports paper end: `1e 32 12 72`; 3 × `printer_offline` → `failed`; nothing printed on reload; `retry` printed once); cover open PASS (`1e 36 12 72`); pause PASS (paused across SIGKILL/down/up, `resume` printed once); kill right after inject: no duplicate (kill landed before claim; one print after restart). Cable/power pull not run. Owner idea recorded in `docs/vision.md`: Neith phones when paper runs out (M5).
- M2 opened at the owner's request. Batch 1 by three worktree agents (spec `docs/tasks/m2-batch1.md`): clock/config/policy/explain (schema 4, ADR 006), provider crate + host gateway (ADR 007, one live call), weather crate. Merge: workspace members/Dockerfile/Cargo.lock conflicts resolved (`cargo update -w` in Docker). `make check` 111 tests; acceptance two passes; gateway unit tests OK.
- Batch 2 spec `docs/tasks/m2-batch2.md` (wiring, episodes/retention, daily summary, owner reply/deferred reply, pattern notice; dashboard).

## 2026-10-31 — M2 batch 2 merged, live with claude-code

- Agents D (wiring, episodes/retention, behaviours, schema 5, ADR 008) and F (dashboard) merged; `main.rs` help conflict resolved; dashboard Compose service now leaves `NEITH_PROVIDER` empty like the worker. `make check` 128 tests; acceptance two passes.
- Live: installed user unit `neith-provider-gateway`; `config/neith.toml` (untracked) with `connector = "claude-code"`; `.env` `NEITH_PROVIDER=claude-code`; backup `var/state/neith.db.schema3`; `up --build` → schema 5, weather fetched. Dashboard POST → `73ac9e38-…` composed (claude-opus-5-5, 2.1 s) and printed; the daily summary catch-up also printed (3.9 s). Delivery disabled again; stack left running.

## 2026-10-31 — M2-08 accelerated-week simulation

- Agent built `core/src/simulate.rs`, `scenarios/week_basic.yaml`, checker tests, acceptance step, README/architecture M2 docs (spec `docs/tasks/m2-08-week-simulation.md`). No core bugs found. Merged; `make check` 131 tests; acceptance two passes with the week; live container rerun: all four criteria true. Live stack rebuilt and running (printer delivery disabled).

## 2026-10-31 — Phone milestone batch 1 merged; first call through Neith

- Owner merged M4 and M5 (hardware already present). Agent T built `deploy/telephony/` from the spike (ADR 009); agent C the core call channel (ADR 010). Both merged cleanly; `make check` 151 tests.
- Live: `scripts/init.sh` added `NEITH_AMI_SECRET`/`NEITH_LAB_SIP_PASSWORD` to `.env`; spike stopped; telephony service up, `health` → `ht802-1` registered, engine piper; `phone-1` added to `config/instruments.toml`; stack rebuilt; `probe phone-1` ready. `machinectl call phone-1 … --urgent --wait 120` → answered (ring 2363 ms, talk 6408 ms, audio 6109 ms). Delivery disabled again.
- Owner decisions: async inbound (hang-up ends the message, `#` optional, keys `9`/`0`), no live conversation, keep raw recorded audio; music-by-phone idea in the behaviour backlog.

## 2026-11-01 — Phone batch 2 merged and live

- Four agents (T2 telephony inbound/atmosphere/TTS chain, S STT service, P structured output + openai-compatible + persona, C2 core inbound/disposition/dice/roles). Owner directive: vendor-neutral wording and pluggable local/cloud connectors for model, STT and TTS (memory + vision updated).
- Integration: core `model.rs` shim replaced by `Output::Json`; `build_connector` with `[provider] base_url/model/api_key_env`; gateway unit restarted for schema support. `make check` 202 tests; acceptance two passes.
- Live: `init.sh` created `var/recordings`; STT (`neith-stt`, CPU, `large-v3-turbo`), telephony and core rebuilt; HT802 FXS1 Off-hook Auto Dial `P71=700`, delay `P4045=0` (found in the device UI's `app.*.js`, written via `api.values.post`, verified, registration intact).

## 2026-11-01 — Capabilities batch 1 merged and live

- Owner asked for tools (web, reminders/cron, proactive alerts, music clips with "beğendin mi?") and no weather small talk; spec `docs/tasks/capabilities-batch1.md`, five agents (K tool loop, R jobs/proactive, S2 search, M media, T3 call segments).
- Integration: merge conflicts in config/main/acceptance/docs resolved; missing brace fixed; `JobStore` bound to `Core::create_job/jobs/cancel_job`; weather test literal updated for R's new fields; telephony daemon now drops `text` when `segments` are present (core sends both); acceptance jobs block adjusted for tool-created jobs and loop-worded slips. `make check` passes; acceptance two passes.
- Live: search, media, telephony, core rebuilt; live web search and a Tarkan clip verified through `machinectl tools call`.

## 2026-11-01 — Tool loop: flat output schema

- Owner's phone question (key 9) got the fallback reply: the live connector rejected the loop schema (`input_schema does not support oneOf, allOf, or anyOf at the top level`).
- `core/src/tools/mod.rs`: `loop_schema` is a flat object (`action`, `tool`, `args`, `why` + final fields); `branch_ok` validates the chosen branch in Core. Tests and ADR 015 updated; `make check` passed; core rebuilt.
- Live: dashboard question about the week's Beşiktaş match → 4 tool calls (search/fetch ×2), composed ok, printed. Loop hit `max_rounds` 4.

## 2026-11-02 — Persona scaffold

- Owner asked to start the persona work: understand the project, build a philosophy against default assistant warmth (divergent, in the spirit of neuronpersonas.com), and provide a small authoring kickstart.
- Added `docs/persona/scaffold.md` (Turkish, owner's workbook): technical ground (16 KiB system prompt, high input / low output, registers, fallback texts), a structural diagnosis of assistant warmth and its replacements, the "sentience is rhythm" philosophy mapped onto policy/dice/echo/proactive, three takeaways from neuronpersonas (the "who are you?" test, weirdness × coherence dial, persona solving), a ten-section fill-in skeleton, three candidate directions with sample slips (night operator, weaver, distant observer) and a recommendation (A with B as undertow), a day-in-the-life, and the plan to distil into `patterns/persona/neith.md`.
- Follow-ups noted, not done: fallback texts in `behaviour.rs` still greet ("Günaydın", "Su iç"); the `claude-code` gateway appends the persona to the CLI's own system prompt (`--append-system-prompt`), worth testing `--system-prompt` once the persona settles.

## 2026-11-02 — Artistic stance, memory, sources and self-development recorded

- Owner dropped the mythological "weaver" voice: "Neith" is a codename, not canon. `docs/persona/scaffold.md` updated (direction removed, recommendation rewritten: night operator + number discipline, eeriness from contextual detail).
- Discussion recorded in `docs/persona/manifesto.md` (Turkish): readymade/Duchamp stance, "breathing" presence over years, cloud brain / local memory; decisions on memory (FTS5 + nightly ledger, no vector store), harvester nodes with capability manifests over Tailscale/Headscale, ambient-audio rule (VAD + classifier, no transcripts by default, no audio on disk), screen rule (local vision, one line, no pixels to the cloud), questions only in Neith-initiated slips, cross-channel threads, and a three-tier self-development design (behaviours as data, ledger proposes / paper asks / phone approves, code via task specs). Reading list from a short literature pass (Generative Agents, CoALA, 2026 agent-skills surveys, Braitenberg, Dennett, calm/slow technology, AARON, Eno, Chiang, Lem).
- `docs/vision.md` §4 gained the same decisions as English rows. No code changed.

## 2026-11-02 — Restart policy for core and dashboard

- After a host reboot the side services (telephony, media, search, stt, provider gateway, DHCP) came back but `neith` and `dashboard` stayed `Exited (137)`: they had no restart policy. Added `restart: unless-stopped` to both in `compose.yaml` (owner-requested; interim until the home-server move). `make up` brought both up healthy; `machinectl status` returns normally. No code changed.

## 2026-11-02 — say.sh wraps machinectl call

- Owner ran the retired spike's `say.sh`; the spike PBX started but could not reach the HT802 (registered to `deploy/telephony`), the call file expired. Spike container stopped again. `deploy/pbx-spike/say.sh "<text>" [--urgent]` now runs `machinectl call phone-1` in the `neith` container (policy, quiet hours, budgets, audit apply). Network doc §9.1 and progress note updated.

## 2026-11-02 — Owner calls bypass the physical budget

- Owner's `say.sh` calls waited as `budget_hour` (phone-1 3/hour used by Neith's own morning calls). `claim` now separates the gate from the budget; `owner.call` jobs are never held by the budget but still count. `status` gives them no budget wait. Test `call_instruments_start_disabled_and_have_a_call_budget` updated (4 owner calls deliver, a 5th has no wait, the gate still holds). ADR 010 note, architecture budget paragraph. `make check` passes; acceptance two passes (`var/acceptance-66b9d8ef0dc1`, `var/acceptance-a4988ae8180e`). Live core rebuilt with `make up`.
