# ADR 003: configurable instruments — driver × transport × channel class

Status: accepted 2026-10-06 (owner direction). Extends M1 beyond the roadmap's single printer to a general instrument structure, while physical verification stays one device at a time.

## Context

The owner wants Neith to drive many device types: simple printers over USB and LAN first, then telephones and others. Printatronics, the owner's printer suite, cannot be a dependency (ADR 002). M0 hard-wired one renderer and one simulator adapter at the composition root.

## Decision

- An **instrument** is one configured device: `driver` (request → device format), `transport` (bytes → device), and a `channel_class`. Traits `Driver` and `Transport` live in `contracts`. `core::instruments` builds a `Registry` from config at the composition root.
- `RenderedPayload` carries `media_type`, a human-readable `preview`, and device `body` bytes (hex in JSON). Every driver produces a preview of exactly what it sends, satisfying "preview and real print show the same content".
- Policy (`should_speak`; `policy::evaluate` since ADR 006) returns a **channel class** (`print_public`, `print_private`), never a device. Intake routes the class to an instrument and records its ID. Delivery uses the recorded ID. If that instrument is no longer configured, delivery fails with `instrument_unavailable` rather than rerouting.
- The instrument enforces its class's privacy rule at the boundary: a `print_public` instrument refuses private content even if called directly. Private events with no private instrument are suppressed as `private_channel_unavailable` (as in M0). Wait/expire semantics are M3.
- Configuration: TOML at `NEITH_INSTRUMENTS` (Compose: `./config/instruments.toml`, mounted read-only, untracked). Unknown kinds or fields, invalid IDs, duplicate IDs, an empty list, and two instruments for one class are rejected at startup. A missing file selects the M0 simulator default; `machinectl instruments` shows which source is active.
- Drivers and transports are compiled-in crates under `drivers/` and `transports/`, selected by `kind`. No runtime plugin loading: adding device code is a reviewed change.
- `DeliveryReceipt.result` is an `AckLevel`: `stored` (simulator artifact) or `submitted` (device accepted the bytes; physical output unconfirmed). M0 receipts reading `"delivered"` still parse as `stored`.

Planned kinds: drivers `text-preview` (done), `escpos`; transports `file` (done), `usb-lp` (kernel `usblp` device, ADR 002), `tcp-raw` (LAN port 9100). ESC/POS covers most simple receipt and thermal printers, and both transports carry identical bytes. Office/IPP printers and telephony add their own driver/transport pairs later.

## Consequences

- No database migration: `rendered` and `receipt` JSON changed shape, but Core never reads old `rendered` values, and receipts stay backward compatible.
- Crates moved: `renderers/thermal` → `drivers/text-preview` (`TextPreview`, configurable columns, default 32 keeps the M0 golden fixture); `adapters/simulated-printer` → `transports/file` (`FileTransport`). The private-content check moved from the simulator into the instrument boundary.
- The runtime has outbound networking (no published ports) so LAN transports and model providers can work; tests remain offline.
- The SQLite transaction is still held through `send`. Device transports must use short timeouts; crash-safe at-most-once dispatch (ADR 002) is still required before unattended physical output.
