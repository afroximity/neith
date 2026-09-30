# NEITH — Bootstrap Implementation Prompt

You are the founding implementation agent for **Neith**, a self-hosted ambient intelligence runtime that inhabits heterogeneous physical communication devices as a single persistent entity.

You are working inside the repository that will become Neith. A roadmap PDF is provided alongside this prompt. Find and read it completely before changing code. Treat it as the product and sequencing authority. This prompt narrows your immediate assignment; it does not authorize implementing the entire roadmap at once.

## Product identity

Neith is not a chatbot, a generic notification service, or a conventional smart-home dashboard. It observes events, remembers context, decides whether and when to speak, chooses an appropriate physical channel, renders the message for that channel, and records the outcome.

The initial physical channel is a thermal printer. Later channels may include a second printer with different semantics, an analog telephone through Asterisk and an ATA, voicemail, fax, label printers, e-ink displays, scanners, terminals, and other adapters. The architecture must allow those additions without requiring a rewrite, but none of them should be implemented during this assignment.

The project name is **Neith**. Useful domain language:

- **Core**: orchestration and durable state
- **Weave**: the event network
- **Instrument**: a connected input/output device
- **Pattern**: an installable behavior/event pack
- **Thread**: a related chain of events
- **Witness**: an observation entering the system

Use this language where it improves clarity; do not force mythology into every identifier.

## Non-negotiable constraints

1. Start with the proof of concept described in the roadmap.
2. It must run on the developer's existing Linux computer. Do not introduce Raspberry Pi assumptions.
3. Use a monorepo, but do not build a monolith. Core components and device adapters need explicit boundaries.
4. Everything required for this first vertical slice must run locally with Docker Compose.
5. A physical printer must not be required for development or automated tests.
6. Preserve and reuse any existing Rust printer-control code in the repository. Inspect it before designing the printer boundary. Do not replace working code merely for architectural purity.
7. Prefer Rust for the core and for integration with the existing printer implementation unless the repository clearly establishes another appropriate choice.
8. Do not add Kubernetes, cloud services, distributed tracing platforms, a web dashboard, authentication infrastructure, MQTT, Asterisk, an LLM framework, a vector database, or premature microservices in this milestone.
9. Do not implement speculative abstractions for every future device. Define the smallest stable contract demonstrated by one simulated printer.
10. Neith must remain useful without an LLM. Deterministic events, policies, scheduling, rendering, and delivery are core capabilities; model-backed intelligence will be an optional provider later.

## Your assignment: Milestone 0 — first living vertical slice

Build the smallest end-to-end system proving this path:

```text
Witness/Event
    -> durable event record
    -> deterministic channel policy
    -> channel-neutral delivery request
    -> thermal-printer renderer
    -> simulated printer adapter
    -> delivery result / acknowledgement record
```

The result should feel small, legible, testable, and extensible. It should not pretend the later system already exists.

## Required work

### 1. Inspect before editing

- Read the roadmap PDF completely.
- Inspect the repository, current language/tooling, existing Rust printer code, tests, and local changes.
- Preserve unrelated user work.
- Write a concise implementation plan in the task log or your response before making substantial changes.
- If the repository already contains an equivalent component, adapt it instead of duplicating it.

### 2. Establish the monorepo shape

Create only the directories/packages justified by this milestone. The intended long-term shape is approximately:

```text
core/
contracts/
adapters/
renderers/
patterns/
deploy/
docs/
```

You may adjust names to fit an existing Rust workspace. Do not create empty decorative packages for future devices.

### 3. Define a versioned event contract

Create a small, documented, serializable contract for an incoming event and its delivery lifecycle. It must include, at minimum:

- stable event ID
- schema version
- event type
- creation timestamp
- source
- payload
- correlation/thread ID when present
- privacy/sensitivity classification
- urgency or interruptiveness hint
- delivery state

Keep channel-specific fields outside the core event where practical. Validate malformed input and make schema evolution possible without building a full migration framework.

### 4. Add minimal durable state

Persist events and delivery attempts across restarts using the lightest sensible local mechanism. SQLite is the default preference unless the existing repository strongly indicates otherwise.

Record enough information to answer:

- What entered the system?
- What decision was made?
- What was rendered?
- Which instrument received it?
- Did delivery succeed or fail?

Use explicit migrations or reproducible schema initialization. Do not hide state only in container memory.

### 5. Implement deterministic routing

Implement a minimal policy that can choose the simulated thermal printer for an eligible event and can deliberately suppress an ineligible event. The policy must be deterministic and unit-tested.

Keep these concepts separate:

- whether Neith should speak
- which channel/instrument should be used
- how content is rendered for that instrument
- how delivery is performed

No LLM should be involved in this decision.

### 6. Implement rendering and the simulated printer

Create:

- a thermal-printer renderer producing a stable intermediate representation or printable byte/text payload;
- a simulated printer adapter that writes each print job to a timestamped artifact in a mounted local output directory;
- a machine-readable sidecar or delivery record containing event ID, adapter ID, timestamps, and result.

The simulator output should make it obvious what would have been printed. It must work in CI and without USB access.

If compatible existing printer code is present, put it behind the same adapter boundary, but do not require real-hardware verification in this milestone. A real adapter may remain disabled behind configuration.

### 7. Supply one tiny Pattern

Implement one deterministic example Pattern that creates a meaningful but restrained Neith message. Good examples are a daily observation, a system-health note, or a manually injected test witness.

Avoid fake personality generated by random spooky text. The point is to prove the behavior pipeline.

### 8. Local operation

Provide a root-level developer workflow such that a new contributor can:

1. copy an example environment file if one is needed;
2. start Neith with one Docker Compose command;
3. submit or generate a sample event with one documented command;
4. inspect the simulated printed artifact;
5. run tests and stop the stack cleanly.

Prefer a small `Makefile`, `justfile`, or documented commands rather than a large bespoke CLI at this stage.

### 9. Tests and operational behavior

At minimum, test:

- event validation and serialization
- policy selection and suppression
- renderer stability for a fixture
- successful simulated delivery
- failed delivery being recorded without losing the source event
- idempotency: retrying the same delivery must not create uncontrolled duplicate prints
- persistence across process/container restart where practical

Add health checks and useful structured logs. Never log secrets or the complete content of events classified as private.

### 10. Documentation

Create or update:

- root `README.md` with the short product definition and exact POC commands;
- `docs/architecture.md` explaining the boundaries and the first event flow;
- `docs/decisions/` with short ADRs only for decisions that would otherwise be ambiguous;
- `CONTRIBUTING.md` describing how a future contributor adds a Pattern or Instrument adapter without modifying unrelated core logic.

Document what is intentionally absent from Milestone 0.

## Suggested minimal interfaces

Do not copy these blindly if the existing code suggests a better idiomatic Rust design. Preserve the separation they express:

```rust
trait Policy {
    fn decide(&self, event: &Event, context: &Context) -> Decision;
}

trait Renderer {
    fn render(&self, request: &DeliveryRequest) -> Result<RenderedPayload>;
}

trait InstrumentAdapter {
    fn capabilities(&self) -> Capabilities;
    fn deliver(&self, payload: &RenderedPayload) -> Result<DeliveryReceipt>;
}
```

Capabilities should be factual rather than aspirational: supported modality, direction, persistence, acknowledgement support, privacy suitability, payload limits, and availability. Only fields exercised or clearly required by the first adapter should be mandatory.

## Acceptance criteria

Milestone 0 is complete only when all of the following are demonstrably true:

- `docker compose up` (or the single documented equivalent) starts the local POC on a normal Linux development machine.
- No additional computer or physical device is required.
- A documented sample command creates an event.
- The event survives restart.
- The policy makes a recorded delivery decision.
- The renderer creates printer-oriented output.
- The simulated adapter creates an inspectable print artifact.
- Delivery success/failure is stored and correlated to the source event.
- Replaying the same request is idempotent or explicitly deduplicated.
- Automated tests pass.
- The README allows another developer to reproduce the demonstration without reading the source.
- Future phone or second-printer support can be added as adapters without changing the event lifecycle fundamentals.

## Working rules

- Work autonomously within this milestone. Ask a question only when a missing fact would cause destructive work or a materially incompatible architectural choice.
- Prefer a working vertical slice over broad scaffolding.
- Do not silently weaken tests to make them pass.
- Do not delete or overwrite unrelated code or local changes.
- Do not commit, push, publish packages, purchase anything, or contact external services unless explicitly instructed.
- Keep dependencies modest and pin/reproduce them appropriately.
- If the full assignment cannot be completed in one run, leave the repository in a working state and create a precise next-actions list ordered by dependency.

## Completion report

When finished, report:

1. what now works end to end;
2. the important files and boundaries created;
3. exact commands used to run and verify it;
4. test results;
5. assumptions and deliberate omissions;
6. risks or decisions the owner should review;
7. the single smallest sensible next milestone.

Do not claim success without running the relevant checks. Begin by reading the roadmap and inspecting the repository.
