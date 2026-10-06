# Contributing to Neith

Stay within the active milestone. Use the roadmap for sequencing and the bootstrap for the first slice. Do not enable a physical channel, introduce external services, or expand policy without owner review.

Run `make check` and `python3 scripts/acceptance.py`. Rust-only development can use `cargo test --locked --workspace`, `cargo fmt --all --check`, and `cargo clippy --locked --workspace --all-targets -- -D warnings`. Keep Cargo.lock checked in when the repository is initialized. No hardware or provider credentials belong in tests.

## Add a Pattern

For a manual observation, create a directory under `patterns/` with documented trigger, fixed example event and scenario expectations. Reuse schema-v1 `observation.manual` and the payload template; no Core change is necessary. Use fresh IDs for new observations and stable IDs when testing replay. Include a positive and a suppression case. Private data must never be placed in source fixtures or preview output. M0 has no scheduler or dynamic pack loader; do not imply that a JSON file executes automatically.

A new event kind requiring different decision behavior is a policy change, not just a Pattern. Propose it with tests and normal review instead of changing unrelated lifecycle code.

## Add a driver or transport

An instrument is a driver (content → device format, crate under `drivers/`, implements `Driver`) plus a transport (bytes → device, crate under `transports/`, implements `Transport`), selected by `kind` in `config/instruments.toml` ([ADR 003](docs/decisions/003-instrument-model.md)). Add the new `kind` to the config enums and factory in `core/src/instruments.rs`, with config-rejection tests. Every driver returns a preview of exactly what it sends. Privacy and size limits are enforced at the instrument boundary; transports must use short timeouts. Return a receipt with the existing event and delivery IDs. Add hardware-free tests for success, failure, retry, and duplicate prevention. Never report success merely because bytes were enqueued: use `AckLevel::Submitted` when the device only accepted bytes.

Retain the Core lifecycle. One instrument per channel class is allowed; selection among several requires a reviewed routing change (M3). A slow adapter also requires reviewing the current transaction-through-I/O strategy. Do not bury device commands in policy, contracts, or SQLite code. Physical enablement and new retry/budget behavior are separate owner-reviewed milestones.

## State and logs

Use numbered SQL migrations and compatibility tests; reject unknown future schemas. Document backup/restore implications. Keep source observations immutable and correlate every result. Logs and status must not contain payloads, rendered private content, or secrets. Preserve existing user files and data. Never delete artifacts to make an idempotency test pass.
