# ADR 002: M1 printer transport — kernel `usblp` device passthrough

Status: accepted for Milestone 1 (task M1-01, 2026-10-06). Spike only: no bytes were sent to the printer.

## Context

The roadmap asks M1 to integrate "the existing Rust printer software" and to choose between USB device passthrough and a host printer gateway. ADR 001 found no printer code in this repository; the existing software is the owner's separate private repository `afroximity/printatronics` (inspected at commit `f2249e8`).

Evidence gathered on the main Linux development computer (Pop!_OS 24.04, kernel 6.18, x86_64), read-only:

- Attached printer: USB `1fc9:2016`, serial `C53C026D3730`, IEEE 1284 ID `MFG:Printer;MDL:POS-80;CMD:ESC/POS;CLS:PRINTER;`. One interface, class 7 / subclass 1 / protocol 2 (bidirectional), bulk OUT `0x01` and bulk IN `0x82`, 64-byte packets. This is the same XPrinter POS-80 (80 mm, ESC/POS) that printatronics captured in `prtx-transport-usb/src/parse.rs` and verified on macOS.
- The kernel `usblp` driver is bound and exposes `/dev/usb/lp2` (`root:lp 0660`, no user ACL). The raw usbfs node `/dev/bus/usb/003/009` carries a `uaccess` ACL for the desktop user.
- CUPS and cups-browsed are active but no queue exists (`lpstat`: no destinations); `ipp-usb` is inactive.
- Docker Engine is **not installed** on this host; neither is a Rust toolchain. M0 was verified on Docker Desktop/macOS only.

Printatronics, relevant parts:

- `prtx-formats/src/escpos.rs`: dependency-free ESC/POS builder (init, text, align, bold, size, cut, barcodes, QR, raster) with byte-level unit tests. No width profile, wrapping, or code-page selection.
- `prtx-transport-usb`: async `nusb` 0.2 writer that detaches `usblp` and claims the interface (ADR-0005 there). Live-verified on macOS only; Linux verification is listed as a residual obligation.
- Workspace requires Rust 1.96, tokio, thiserror, and crate edges to `prtx-core`, `prtx-rpc`, and `prtx-rasterizer`. Neith pins Rust 1.90 and has a synchronous worker.

## Options

1. **`usblp` character-device passthrough (chosen).** Map the printer's `/dev/usb/lpN` into the existing container and write ESC/POS bytes with `std::fs`. The kernel handles USB framing; `LPGETSTATUS` and bidirectional reads (`DLE EOT`) give paper/offline status. Needs only device mapping plus the host `lp` group, and keeps `read_only`, `cap_drop: [ALL]`, non-root.
2. **Raw usbfs via `nusb` (printatronics' transport).** Proven code, but requires detaching the kernel driver from inside the container, mapping `/dev/bus/usb`, an async runtime, and a toolchain bump. It also fights CUPS/usblp for ownership. Unnecessary when the kernel already provides a working printer-class node.
3. **Host printer gateway.** A host process (for example a printatronics daemon) receives jobs from the container. Adds a second lifecycle, an IPC or network surface, and its own acknowledgement semantics, contradicting the single local core. Kept as a fallback only if passthrough proves unreliable on the target hardware.

## Decision

- Use option 1. Physical delivery is a new adapter crate (`adapters/escpos-printer`) that writes to a configured device path. Core lifecycle, policy, and the simulator stay unchanged; the composition root selects the adapter from explicit configuration. The default stack remains hardware-free.
- Device access is opt-in through a separate Compose override (e.g. `compose.printer.yaml`) that adds `devices:` and `group_add: ["lp"]` (GID resolved on the host). The base `compose.yaml` never maps a device.
- Address the device by a stable host path. Preferred: an owner-installed udev rule matching `1fc9:2016` + serial that creates `/dev/neith-printer-1` (`GROUP="lp"`). Until then, `/dev/usb/lpN` is configured explicitly; `N` is not stable across replug. Hotplug/replug recovery is M3 scope.
- Reuse printatronics by **porting** the small ESC/POS text subset (`ESC @`, `ESC a`, `ESC E`, `GS !`, `GS V`, plus a new `ESC t` code-page command) into Neith's renderer with attribution, not by depending on `prtx-formats`. Its crate graph and Rust 1.96 requirement do not fit a pinned 1.90, synchronous workspace. QR, barcodes, and raster are excluded by the M1 roadmap.
- Acknowledgement is honest: a completed `write` on `usblp` means the kernel accepted the bytes for USB transfer to the printer's buffer, not that paper came out. The adapter must record that weaker result and add a post-write status query where the printer answers it.

## Consequences

- **Exactly-once is not available physically.** M0 holds a SQLite transaction through file I/O and replays a published artifact after a crash. A printer cannot be checked for "already printed". M1 must commit a durable "dispatch started" record before writing bytes; on restart, an in-doubt dispatch is never re-sent automatically. It goes to dead letter and requires manual replay. This is at-most-once by default and satisfies "no duplicate after a crash mid-print". Implement this in the retry/dead-letter task, not in M1-02.
- **Widths are profile data.** Typical ESC/POS Font A is 48 columns on 80 mm (576 dots) and 32 columns on 58 mm (384 dots). Some POS-80 firmware uses 512 dots (42 columns). The attached unit's dot width, fonts, and code-page table are unverified until the printer's self-test page is read.
- **Encoding is an open question.** Turkish text needs a code page such as CP857, whose `ESC t n` index is firmware-specific on XPrinter clones. Unsupported characters must be replaced deterministically and reported, never sent as raw UTF-8.
- **Host prerequisites:** Docker Engine + Compose v2 must be installed before any M1 container work can be verified on this host. The container user must be able to open the device via the `lp` group.
- **Risk:** CUPS could claim the device if someone adds a USB queue for it. Document "no CUPS queue for this printer". Neither CUPS nor `cups-browsed` held the device during this spike.

## Follow-up (M1-03/M1-04, 2026-10-06)

Implemented as `drivers/escpos` and `transports/usb-lp` (plus `transports/tcp-raw` for LAN, ADR 003). Live-verified on this host: `LPGETSTATUS` returned `0x08` (no error, paper present). A code-page probe print and one demo receipt printed through the container via `/dev/neith-printer-1` (udev rule in `deploy/udev/`) with `group_add: lp`. Re-injecting the demo deduplicated with no second print. Code pages: two probe prints (`ESC t` 0–99, with CP857 and Windows-1254 samples) found no index with ğ/ş/ı/İ/Ğ/Ş on this unit, and Epson's 13 printed Arabic-looking glyphs. Configured CP437 at index 0: üöçÜÖÇ print natively; the driver falls back to g/s/i/I/G/S for the rest.

## Not done in this spike

No ESC/POS bytes, status ioctls, or reads were sent to the printer; no udev rules, group membership, or packages were changed; no Docker or Rust build ran on this host. The Linux live-print behavior of the chosen path is unverified until the owner authorizes physical output.
