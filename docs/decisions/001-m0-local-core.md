# ADR 001: one local Rust runtime with explicit boundaries

Status: accepted for Milestone 0.

The roadmap favors one Rust core container and SQLite. Initial repository inspection found no printer implementation to reuse. Use a Cargo workspace with contracts, Core, renderer, and simulated adapter crates. Link them into one executable; no extra service is justified. Root Compose is the deployment entry point, so an empty deploy package is unnecessary.

Use SQLite with a rollback journal on a host bind mount for intake, queue, memory, decisions, pause state, and attempts. Hold a write transaction through short simulator I/O to serialize workers and pause. Publish each file job atomically under a deterministic key and validate existing output on retry. This handles the simulator's filesystem/database crash window without claiming a physical device guarantee.

Use strict schema-v1 typed observations and one deterministic manual Pattern. The default runtime needs no provider; the local fake provider proves the same intent contract. Suppress private events rather than claiming a public printer is suitable for them. No migration framework, device registry, async job platform, or speculative adapter capabilities are needed.

Consequences: a long-running future adapter will need a reviewed claim/lease strategy; real printer integration requires a hardware spike. The database contains original private content, so filesystem permissions and paired state/output backups matter. M0 is not a production security or physical-output policy.

Restore/rollback: stop the container, restore matching state and output directories from a stopped backup, and run the matching image. No automatic downgrade is provided. Preserve unrecognized database versions.

Journal choice: live Docker Desktop bind-mount verification exposed a worker holding deleted WAL/shm descriptors. M0 uses SQLite's DELETE rollback journal and immediate transactions instead of shared-memory WAL sidecars. The small single-writer workload does not need WAL throughput. The Compose regression includes host-side inspection followed by another worker delivery. Use a local filesystem and stop the stack for backups; this does not make arbitrary network filesystems safe.
