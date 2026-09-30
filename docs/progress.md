# Neith progress and next task

Last updated: 2026-09-30.

**Current state:** M0 complete. No implementation task is active.
**Next milestone:** M1, not started. Start only when the owner requests it.
**Next task:** M1-01, inspect printer integration and record the transport decision.

This file is the handoff point for humans and agents. The [roadmap PDF](../retro_sentience_incremental_roadmap.pdf) is the scope and sequencing authority. [Verification](verification.md) records M0 evidence; [task log](task-log.md) records work history. The bootstrap prompt is the historical M0 assignment.

## Milestone map

| Milestone | State | Outcome / completion gate |
| --- | --- | --- |
| M0 — Core and simulation | Complete | Rust workspace, Compose, durable events/queue/memory, fake provider, file simulator, inject/status/pause/resume, offline tests and restart deduplication |
| M1 — One controlled physical printer | Next, not started | Same intent previews and prints once; printer integration, 58/80 mm rendering/encoding, bounded retry/dead letter/manual replay, hourly/daily physical limits, pause and crash/failure drills |
| M2 — First autonomous behaviors | Not started | Scheduler, quiet hours, communication budgets, novelty, three deterministic behaviors, episodic memory/retention, provider fallback, accelerated-week simulation |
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

These are a queued plan, not work already performed. No later phase is authorized by this tracker alone.

| ID | State | Bounded assignment | Acceptance / dependency |
| --- | --- | --- | --- |
| M1-01 | Ready | Inspect the existing Rust printer implementation and the intended Linux/printer setup. Compare USB passthrough with a host gateway. Record an integration ADR and the smallest adapter plan. | Identify code location, printer model/protocol, existing capabilities and transport constraints from evidence. Preserve/reuse working code. If these facts are unavailable, document the exact missing input; do not invent a driver or claim hardware testing. No physical output during the spike. |
| M1-02 | Blocked by M1-01 | Implement the selected printer's 58/80 mm preview profiles, wrapping and encoding with golden fixtures. | Transport/protocol and existing renderer capabilities identified; hardware-free fixtures validate widths, wrapping, encoding and unsupported-input behavior. |
| M1-03 | Blocked by M1-01 and M1-02 | Integrate one real printer adapter behind explicit configuration, retaining the simulator and existing lifecycle contract. | Hardware-free success/failure contract tests and matching intent/preview; physical output remains disabled until explicitly authorized. |

Completing these three tasks does **not** close M1. As slots become free, add the remaining roadmap work: physical-output budgets, bounded retry/dead letter/manual replay, and operator-authorized pause, disconnected/paper-out, crash/restart, and real-print acceptance drills. Keep no more than three technical tasks open at once.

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

This prompt currently selects **M1-01**, not the entire M1 implementation. To request a whole phase instead, replace “complete that one bounded task” with “complete only the selected milestone, stopping at its acceptance boundary”; physical-output authorization still needs to be explicit.

Repository-held instructions and self-contained plans let a new agent continue without relying on another chat's memory; see [OpenAI's repository planning guidance](https://developers.openai.com/cookbook/articles/codex_exec_plans).
