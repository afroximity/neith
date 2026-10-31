# Neith vision notes

Written 2026-10-31 from the owner's description, with the agent's commentary and open questions. This is direction, not a milestone: the [roadmap](../retro_sentience_incremental_roadmap.pdf) still sequences the work, and `docs/progress.md` still names the next task. Update this file when the owner answers a question or changes direction.

## 1. What the owner described

- A "retro sentience" presence in the home, in the spirit of *Person of Interest*'s Machine: it watches, speaks rarely, and speaks through physical, slightly obsolete instruments.
- **Inputs:** a structure where subscriptions can be attached ("like Hermes"), so Neith learns things on its own instead of waiting for a manual `inject`.
- **Outputs, initially:** the thermal printer and the analog telephone. Over time, "like a spider", more devices around the house.
- **Telephone is the exciting part.** Not only outbound rings: the owner wants to lift the handset and say something, and have Neith respond.
- **Voice:** a text-to-speech engine with a robotic effect, and Turkish support.

## 2. How this maps onto what exists

| Vision element | Existing piece | Gap |
| --- | --- | --- |
| Instruments that multiply | `Driver × Transport × ChannelClass` registry (ADR 003), `config/instruments.toml` | Audio and signal payload types; capability discovery for non-text instruments (M3+) |
| Rare, explainable speech | `should_speak` policy, suppression reasons, memory records | Scheduler, quiet hours, budgets, novelty (M2) |
| Subscriptions | `machinectl inject` + schema-1 events with `source`, `privacy`, `urgency` | A **source** adapter class, symmetric to instruments: each source turns an external feed into events; the policy layer stays unaware of where events come from (see 3.1) |
| Outbound phone | nothing yet | M4 (Asterisk + softphone) then M5 (HT802 FXS1) |
| Pick up and talk | nothing yet | M6 in the roadmap ("inbound speech", voicemail). See 3.3 |
| Voice | nothing yet | M4 TTS pipeline: TTS → effects → 8 kHz μ-law (see 3.4) |

## 3. Agent commentary

### 3.1 Subscriptions ("sources")

Treat inputs exactly like instruments but in the other direction: a `Source` is `fetcher × parser × privacy class`, produces schema events with a stable `event_id` (derived from the upstream item, so re-polling deduplicates for free, the same way reinjection does today), and never talks to a device. Candidates, cheapest first: local filesystem/inbox folder (drop a file, Neith reads it), RSS/Atom, calendar (CalDAV/ICS), e-mail (IMAP, read-only), GitHub notifications, weather, home sensors through an MQTT broker (Home Assistant or Zigbee2MQTT is the practical sensor bus; writing a driver per sensor does not scale), and whatever "Hermes" turns out to be (question 1). Each source needs a privacy class at configuration time so that private feeds can never reach the public printer, which is the M3 channel rule applied to inputs.

The LLM provider belongs between sources and policy: it turns raw observations into short `MessageIntent`s and decides urgency, under the budgets of M2. It should stay optional (`NEITH_PROVIDER=disabled|fake|claude`) so the system degrades to deterministic behaviours offline.

### 3.2 Telephone, outbound (M4 → M5)

The network is ready for this: the HT802V2 is on the device LAN, FXS1 is blank, admin access works, and the config is backed up. The one architectural decision to make early is that Asterisk must bind on the host's `10.10.10.1` (Compose `network_mode: host` or a macvlan), because the HT802 cannot reach a service behind Docker's bridge; the M4 softphone lab should already run in that layout so M5 is only "add one SIP account". Recorded in `docs/neith-device-network.md` §9.

### 3.3 Telephone, inbound ("lift the handset and speak")

Lifting the handset is a SIP INVITE from the HT802. With Offhook Auto-Dial, every pick-up calls a fixed Neith extension without dialling. From there, three levels of ambition, each a usable stopping point:

1. **Deterministic menu (M5/M6 boundary):** Neith answers with a short greeting and listens for DTMF. `1` prints today's summary, `2` repeats the last message, `0` pauses Neith for the night. No speech recognition, fully testable with fixtures.
2. **One-shot speech (M6):** after the greeting, record until silence, transcribe locally (faster-whisper handles Turkish well on CPU for short utterances), route the text as an event with `source=phone`, reply once with TTS, hang up. Latency of 2–4 s is acceptable and even fits the persona.
3. **Conversation (post-M6):** streaming STT and barge-in. Expensive, fragile, and not needed for the ritual; decide after level 2 is lived with.

Sensitive-audio retention (the M6 rule) applies from level 2 on.

### 3.4 Voice

Turkish-capable options, local first:

- **Piper** (CPU, fast, three Turkish voices: `dfki`, `fahrettin`, `fettah`): good enough for a telephone line, trivial to containerise. Recommended default for M4.
- **Coqui XTTS v2**: Turkish with voice cloning, needs a GPU to be pleasant; candidate for a later "borrowed voices" experiment.
- **Cloud** (ElevenLabs, Azure, Google): best Turkish quality, but breaks local-first and adds a paid dependency; keep as an optional provider behind the same interface.

The robotic character should come from a **post-processing chain**, not from the TTS model, so the voice can change without changing the effect: band-limit 300–3400 Hz, slight ring modulation (30–50 Hz) or a vocoder, a touch of bit depth reduction, then 8 kHz μ-law. The analog line itself adds a lot. A *Machine*-style alternative is concatenating recorded words and phrases (spliced, uneven), which is both more retro and deterministic; it could be a second driver (`spliced-voice`) alongside `tts`. M4's "final TTS preset" deliverable is where the owner picks by ear from a few rendered samples.

### 3.5 The spider: more instruments

The registry already supports adding instruments by configuration. What is missing for non-text devices is a small set of payload types (text, audio, signal/pulse, image) and a capability flag per instrument so the policy can say "this needs audio" without naming a device. Cheap future instruments that fit the retro brief: a bell or buzzer and status lamps on an ESP32 over MQTT, a second analog phone (rotary) on the HT802's FXS2, a label printer, a pager, a radio or CRT text display. Each is one driver and one transport; none should touch the core.

### 3.6 Persona

Terse, factual, mostly numbers and short lines, Turkish by default. Speaks on paper for routine things and rings the phone only for things that matter, with the night policy from M5 as a hard rule. The printer is the ticket machine, the phone is the voice. Persona work (prompting, tone fixtures) belongs to M2 with the behaviours, not before.

## 4. Open questions for the owner

1. **"Hermes"**: which Hermes? (Nous Research's Hermes Agent with its messaging gateways, a notification service, something else?) And which three subscriptions matter first: calendar, e-mail, GitHub, RSS/news, home sensors, bank/bill reminders?
2. **Voice stance**: local-first with Piper (free, decent) or cloud quality (ElevenLabs/Azure) as the primary? Both can coexist behind one interface; the question is the default.
3. **One voice or borrowed voices?** A single synthetic voice with the robotic effect, or the *Machine*-style spliced-recordings sound (more work, more character)?
4. **Inbound ambition**: is the DTMF menu (level 1) an acceptable first step before speech, or should M6 go straight to one-shot speech?
5. **Brain provider**: Claude API as the provider when online? Monthly budget cap for provider calls and paper?
6. **Night policy**: which hours should never ring, and which hours should not even print?
7. **The Harel phone**: does it have a caller-ID display, and does it ring reliably on a standard FXS ring voltage? (Checked in M5; good to know now.)
8. **Language**: Turkish for everything the house hears and reads; English stays for code and docs. Correct?
