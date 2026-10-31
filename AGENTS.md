# Neith agent entry point

Read `docs/progress.md` first, then `README.md`, `CONTRIBUTING.md`, and the architecture/decision documents relevant to your assignment. Read the roadmap PDF's relevant milestone and acceptance criteria before implementing milestone work. `NEITH_AGENT_BOOTSTRAP_PROMPT.md` records the original M0 assignment; its M0-only scope is historical, not an instruction to restart M0 or prevent a later milestone explicitly requested by the owner.

The roadmap defines sequencing. `docs/progress.md` tracks current evidence, remaining work, and the next task. The owner's current request defines authorization. A task being listed as ready does not itself authorize implementing a later milestone.

For a generic request to continue the next task:
1. Inspect Git status and existing code; preserve unrelated changes.
2. Reconcile the tracker with actual code and verification evidence. Do not assume a checkbox proves completion.
3. Resume an in-progress task, otherwise take the first ready task in the selected milestone. If no milestone is active and the owner asks to start the next phase, select the first incomplete milestone and record that activation.
4. State the task ID, acceptance criteria, and concise plan. Execute that bounded task only. Do not silently advance to another milestone.
5. Run relevant checks. Update `docs/progress.md` with results, blockers, and the exact next action; append a dated entry to `docs/task-log.md`. Update architecture/ADRs when decisions change.

Keep at most three open technical tasks in the active milestone. Use `ready`, `in_progress`, `blocked`, and `done`; document each blocker and its dependency. Close milestones only against the roadmap's full acceptance criteria and recorded evidence. Hardware-required criteria cannot be satisfied by a simulator.

Preserve the local-first Rust workspace and the separation between policy, rendering, and instrument delivery. Use `make check` for Rust tests/formatting/Clippy and `python3 scripts/acceptance.py` for changes affecting the runtime lifecycle or Compose persistence. Tests require no hardware or provider credentials. Do not inspect or publish private runtime data; `.env`, `var/`, and generated artifacts stay untracked.

Do not enable unattended physical output, buy hardware, or introduce external services unless authorized by the owner's task. Since 2026-10-31 the owner (single developer) works directly on `main`: commit the finished task on `main` with a clear message and push; no feature branches or PRs are required. Never commit `.env`, `var/`, `config/instruments.toml`, or device credentials. Owner-authorized test prints are fine; unattended output waits for M1-05/M1-06. Public build dependency downloads are permitted for the existing toolchain. Do not restart unrelated services without permission.
