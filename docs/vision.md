# Neith vision notes

Written 2026-10-31 from the owner's description, with the agent's commentary and open questions. This is direction, not a milestone: the [roadmap](../retro_sentience_incremental_roadmap.pdf) still sequences the work, and `docs/progress.md` still names the next task. Update this file when the owner answers a question or changes direction.

## 1. What the owner described

- A "retro sentience" presence in the home, in the spirit of *Person of Interest*'s Machine: it watches, speaks rarely, and speaks through physical, slightly obsolete instruments.
- **Brain via subscriptions:** the LLM should run on the owner's existing consumer subscriptions (Claude, and OpenAI/Codex) through pluggable connectors, the way Nous Research's open-source Hermes Agent does with its `claude-subscription-directsdk` provider plugin. Not a direct pay-per-token API key, and not by wiring Hermes itself in; Neith gets its own connectors. (Clarified 2026-10-31; an earlier draft of this file misread "subscriptions" as input feeds.)
- **Outputs, initially:** the thermal printer and the analog telephone. Over time, "like a spider", more devices around the house.
- **Telephone is the exciting part.** Not only outbound rings: the owner wants to lift the handset and say something, and have Neith respond.
- **Voice:** a text-to-speech engine with a robotic effect, and Turkish support.

## 2. How this maps onto what exists

| Vision element | Existing piece | Gap |
| --- | --- | --- |
| Instruments that multiply | `Driver × Transport × ChannelClass` registry (ADR 003), `config/instruments.toml` | Audio and signal payload types; capability discovery for non-text instruments (M3+) |
| Rare, explainable speech | `should_speak` policy, suppression reasons, memory records | Scheduler, quiet hours, budgets, novelty (M2) |
| Brain on a subscription | `NEITH_PROVIDER=disabled\|fake`, `FakeProvider` | A `Provider` trait and connectors (`claude`, `codex`), see 3.1. Roadmap slot: M2 ("provider fallback") |
| Inputs | `machinectl inject` + schema-1 events with `source`, `privacy`, `urgency` | A **source** adapter class, symmetric to instruments (see 3.7). Not yet asked for explicitly; M2 behaviours need at least a clock and a manual inbox |
| Outbound phone | nothing yet | M4 (Asterisk + softphone) then M5 (HT802 FXS1) |
| Pick up and talk | nothing yet | M6 in the roadmap ("inbound speech", voicemail). See 3.3 |
| Voice | nothing yet | M4 TTS pipeline: TTS → effects → 8 kHz μ-law (see 3.4) |

## 3. Agent commentary

### 3.1 Provider connectors on consumer subscriptions

What Hermes's plugin actually does (read 2026-10-31 from its docs): it spawns the **unmodified Claude Code CLI** (`claude -p`, stream-json) as a per-request model client on the machine where the owner has run `claude auth login`. It never reads, copies or refreshes credential files, sends no API key, and bills every turn to the subscription's Claude Code usage. It is marked experimental; prefill, forced tool choice and a few other API features are unavailable through it.

What Anthropic's own terms say (read the same day from `code.claude.com/docs/en/legal-and-compliance` and the Agent SDK overview):

- OAuth sign-in is for "ordinary use of Claude Code and other native Anthropic applications". Plan limits "assume ordinary, individual usage of Claude Code and the Agent SDK".
- Developers building products that interact with Claude, including on the Agent SDK, "should use API key authentication". Third parties may not offer claude.ai login in their apps, route requests through Pro/Max credentials on behalf of their users, or "collect, store, or intermediate Claude.ai credentials or session tokens".
- "Nor does it prevent an end user from signing in to the unmodified Claude Code binary with their own Claude subscription."
- Support article 15036540: the separate Agent SDK credit announced for June 2026 was paused; `claude -p` and Agent SDK use "still draw from your subscription limits". **Since 2026-10-07, Max, Ultra and Team plans include monthly API credits** that cover the Claude API and the Agent SDK when used with an API key from the plan's linked Console organization.

Reading for Neith, a single-owner personal system: running the unmodified `claude` binary under the owner's own login is the pattern the terms explicitly leave open; what is forbidden is a product doing it for other users, and any handling of the OAuth token by Neith itself. So the design rules are: Neith never touches `~/.claude` credentials or `CLAUDE_CODE_OAUTH_TOKEN`; it only executes the published binary; the owner logs in once with `claude auth login`. Usage counts against the plan's limits, so M2's budgets must cap provider calls per hour/day, and Neith must degrade to deterministic behaviours when the limit is hit.

Recommended shape, in order of preference:

1. **`claude` connector using the plan's API credits.** If the owner's plan is Max (or Ultra/Team), link a Console organization and use its API key: standard HTTP to the Claude API from the Rust core, full API surface, no subprocess, no Node in the container, no policy ambiguity, credits refresh monthly. This is "connector on the subscription" in the cleanest form. Needs to be confirmed against the owner's plan.
2. **`claude-code` connector (Hermes pattern).** A small host-side gateway runs `claude -p --output-format json --json-schema … --max-turns 1 --permission-prompts none` with the owner's login, and exposes a local Unix socket that the Neith container talks to. Credentials stay on the host, outside the container and outside the repo. Note from the docs: `--bare` does **not** use the subscription login (it reads no OAuth credentials), so the gateway must run without `--bare` and isolate itself from the owner's hooks, MCP servers and CLAUDE.md by other means (a dedicated working directory and `CLAUDE_CONFIG_DIR` profile, as Hermes does). Draws from the plan's Claude Code limits at the `claude -p` rate (Hermes measured roughly 60% of the interactive throughput).
3. **`codex` connector.** Same gateway pattern around the Codex CLI logged in with the ChatGPT plan, for a second brain or fallback. OpenAI's terms for that usage must be checked the same way before it is built.

Either way the core sees one `Provider` trait (observation + persona + budget → `MessageIntent` with urgency), a connector is a configuration choice like a transport, `fake` stays for tests, and `disabled` keeps the system deterministic offline. Prompt and persona fixtures live in the repo; the connector binary and credentials never do.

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

### 3.7 Inputs (what Neith watches)

Not asked for yet, but M2's behaviours need something to observe besides manual `inject`: at minimum a clock (scheduler) and a local inbox folder. Later, feeds as `Source` adapters with their own privacy class (calendar, mail, RSS, GitHub, home sensors over MQTT). Decide per behaviour in M2.

## 4. Owner decisions (2026-10-31)

| Topic | Decision |
| --- | --- |
| Brain | Not a direct API key; connectors on the owner's Claude (and Codex) subscriptions, Hermes-style. See 3.1 for how to do that within Anthropic's terms. |
| Voice | Local first (Piper); ElevenLabs as an optional provider, because it may be expensive. |
| Voice character | One synthetic voice with the robotic effect; no spliced recordings. |
| Inbound phone | DTMF menu first (level 1 in 3.3); speech later. |
| Night policy | Configurable hours, not hard-coded. |
| Harel phone | Has a caller-ID display, so FSK caller-ID from the HT802 can carry short text. |
| Language | Turkish for everything the house hears and reads; English for code and docs. |

## 5. Open questions for the owner

1. **Which Claude plan** (Pro, Max 5x/20x, Ultra)? If Max or above, is a Console organization linked so the monthly API credits can be used (option 1 in 3.1)? That decides whether the connector is plain HTTP or a `claude -p` gateway.
2. **Codex too, or Claude only for now?** A second connector is cheap once the gateway exists, but the OpenAI terms need the same check.
3. **What should Neith watch first** (now that "subscriptions" means the brain, not the inputs): a clock and an inbox folder only, or also calendar, e-mail, GitHub, RSS, home sensors?
4. **Provider budget:** how many provider calls per day is acceptable on the subscription before Neith falls back to deterministic behaviours?
