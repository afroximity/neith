# Manual observation Pattern v1

Trigger: operator injects `event.json`. Observation: the local pipeline is ready. Template: the fixed `payload.message`. Privacy: public. Urgency: normal. Target modality: printable text, chosen by Core policy rather than an event field.

The fixed event ID makes the sample intentionally one-shot and replayable without another print. There is no scheduler or cooldown engine in M0. A copy with `privacy: private` or `urgency: low` is suppressed. See the golden preview in `scenarios/fixtures/manual-observation.txt` and `core/tests/scenario.rs` for positive, suppression, persistence and failure cases.
