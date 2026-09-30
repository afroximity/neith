# Milestone 0 verification

Verified on 2026-09-30 using Rust 1.90.0 in Linux/arm64 containers on Docker Desktop (macOS host). No printer, USB access, model provider, exposed application port, or runtime networking was used. A native Linux host was not separately available in this session.

## Automated checks

`make check` passed on the final implementation:

- `cargo test --locked --workspace`: 12 passed, 0 failed (2 contract tests and 10 integration/scenario tests).
- `cargo fmt --all --check`: passed.
- `cargo clippy --locked --workspace --all-targets -- -D warnings`: passed.
- Test and lint Docker build steps ran with `--network=none`; image builds fetched approved, locked public dependencies.

Coverage includes event validation/serialization; deterministic selection and suppression; golden preview; successful receipt/artifact; persisted failure and manual retry; queue/memory/pause across reopen; artifact publication before database commit; conflicting IDs; concurrent workers; private adapter rejection; damaged-artifact rejection; health heartbeat; and refusal of a newer database schema.

`python3 scripts/acceptance.py` passed twice on the final rollback-journal implementation. Each run used a separate Compose project and data directory and verified:

1. Boot healthy, pause, inject, and keep the event pending without printing.
2. SIGKILL, remove, and recreate the container; queue, memory, and pause survive.
3. Resume and publish one golden print plus correlated receipt.
4. Reinject the same event and deduplicate without another attempt or print.
5. Suppress a private event without leaking its content in status or logs.
6. Make the output directory unwritable; store failure without losing input.
7. Restore permissions and explicitly retry; exactly one successful artifact appears.
8. Recreate again and verify persisted state, memory, attempts, and deduplication.
9. Inspect SQLite from the host, then inject and deliver another event while the worker remains healthy.
10. Stop and remove only the isolated test container; retain local evidence.

Final acceptance evidence (ignored local files):

- `var/acceptance-0ede109f5503/transcript.json`
- `var/acceptance-634a7a9cc8ee/transcript.json`

## Root workflow

The documented `make up`, `make resume`, `make sample`, `make status`, and artifact inspection commands ran successfully. The sample has one memory record, one delivered attempt, and a recorded `eligible_public_observation` decision selecting `simulated-printer-1`.

The inspectable sample lives at:

`var/output/20260922T090000.000Z-ce011e12-3fe1-46a2-9684-2fbc72684b81/print.txt`

Its sibling `receipt.json` contains the event/delivery IDs, adapter, timestamps, result, and artifact path. The final stop/recreate/replay check is recorded in the task log.

## Operational findings and limits

Docker Desktop initially stalled on all bind mounts. The owner authorized a restart, which restored them. The owner subsequently confirmed that they personally stopped the unrelated Adminer/PostGIS containers; no restoration or data deletion was performed for those services.

A live preview run exposed deleted WAL/shm descriptors on the host mount. The final implementation uses SQLite DELETE rollback journaling, and the expanded regression passed. See ADR 001. The simulator's deduplication guarantee depends on keeping its database and output artifacts together. It is not a physical printer exactly-once guarantee.

No commit, push, package publication, hardware integration, scheduler, or later-milestone implementation was performed.
