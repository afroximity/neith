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
| Owner dashboard | `machinectl inject` / `status` | A minimal local page: message in, reply out as print or call (see 3.8). Roadmap parks dashboards; the owner pulled this narrow form forward |
| Heartbeat | worker tick + `settings` heartbeat (health only) | M2 scheduler that knows date, time, quiet hours and weather (see 3.9) |
| Usage tracing | nothing yet | `provider_calls` audit table and `machinectl provider usage` (see 3.10) |

## 3. Agent commentary

### 3.1 Provider connectors on consumer subscriptions

What Hermes's plugin actually does (read 2026-10-31 from its docs): it spawns the **unmodified Claude Code CLI** (`claude -p`, stream-json) as a per-request model client on the machine where the owner has run `claude auth login`. It never reads, copies or refreshes credential files, sends no API key, and bills every turn to the subscription's Claude Code usage. It is marked experimental; prefill, forced tool choice and a few other API features are unavailable through it.

What Anthropic's own terms say (read the same day from `code.claude.com/docs/en/legal-and-compliance` and the Agent SDK overview):

- OAuth sign-in is for "ordinary use of Claude Code and other native Anthropic applications". Plan limits "assume ordinary, individual usage of Claude Code and the Agent SDK".
- Developers building products that interact with Claude, including on the Agent SDK, "should use API key authentication". Third parties may not offer claude.ai login in their apps, route requests through Pro/Max credentials on behalf of their users, or "collect, store, or intermediate Claude.ai credentials or session tokens".
- "Nor does it prevent an end user from signing in to the unmodified Claude Code binary with their own Claude subscription."
- Support article 15036540: the separate Agent SDK credit announced for June 2026 was paused; `claude -p` and Agent SDK use "still draw from your subscription limits". **Since 2026-10-07, Max, Ultra and Team plans include monthly API credits** that cover the Claude API and the Agent SDK when used with an API key from the plan's linked Console organization.

Reading for Neith, a single-owner personal system: running the unmodified `claude` binary under the owner's own login is the pattern the terms explicitly leave open; what is forbidden is a product doing it for other users, and any handling of the OAuth token by Neith itself. So the design rules are: Neith never touches `~/.claude` credentials or `CLAUDE_CODE_OAUTH_TOKEN`; it only executes the published binary; the owner logs in once with `claude auth login`. Usage counts against the plan's limits, so M2's budgets must cap provider calls per hour/day, and Neith must degrade to deterministic behaviours when the limit is hit.

Connector shapes (the owner chose **2** first on 2026-10-31, then **3**; **1** stays available because the plan is Max 5x; OpenRouter may follow as a fourth, plain-HTTP connector):

1. **`claude-api` connector using the plan's API credits.** The plan is Max 5x, so a linked Console organization can provide an API key: standard HTTP to the Claude API from the Rust core, full API surface, no subprocess, no Node in the container, no policy ambiguity, credits refresh monthly. Not the owner's first choice; worth adding later as a second Claude connector if the Claude Code limits bite, since the credits are otherwise unused.
2. **`claude-code` connector (Hermes pattern), the owner's choice.** A small host-side gateway runs `claude -p --output-format json --json-schema … --max-turns 1 --permission-prompts none` with the owner's login, and exposes a local Unix socket that the Neith container talks to. Credentials stay on the host, outside the container and outside the repo. Note from the docs: `--bare` does **not** use the subscription login (it reads no OAuth credentials), so the gateway must run without `--bare` and isolate itself from the owner's hooks, MCP servers and CLAUDE.md by other means (a dedicated working directory and `CLAUDE_CONFIG_DIR` profile, as Hermes does). Draws from the plan's Claude Code limits at the `claude -p` rate (Hermes measured roughly 60% of the interactive throughput).
3. **`codex` connector, also wanted.** Same gateway pattern around the Codex CLI (`codex exec --json`) logged in with the ChatGPT plan, for a second brain or fallback. OpenAI's terms for that usage must be checked the same way before it is built.
4. **`openrouter` connector, later.** Plain HTTP with an API key; the owner mentioned it as a possible addition. Cheap once the `Provider` trait exists.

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

The robotic character should come from a **post-processing chain**, not from the TTS model, so the voice can change without changing the effect: band-limit 300–3400 Hz, slight ring modulation (30–50 Hz) or a vocoder, a touch of bit depth reduction, then 8 kHz μ-law. The analog line itself adds a lot. A *Machine*-style alternative is concatenating recorded words and phrases (spliced, uneven), which is both more retro and deterministic; it could be a second driver (`spliced-voice`) alongside `tts`. M4's "final TTS preset" deliverable is where the owner picks by ear from a few rendered samples. Spike evidence (2026-10-31): espeak-ng's Turkish voice, band-limited to 300–3400 Hz at 8 kHz, was clear on the Harel phone and already carries the robotic character; it is the zero-cost baseline that Piper has to beat.

### 3.5 The spider: more instruments

The registry already supports adding instruments by configuration. What is missing for non-text devices is a small set of payload types (text, audio, signal/pulse, image) and a capability flag per instrument so the policy can say "this needs audio" without naming a device. Cheap future instruments that fit the retro brief: a bell or buzzer and status lamps on an ESP32 over MQTT, a second analog phone (rotary) on the HT802's FXS2, a label printer, a pager, a radio or CRT text display. Each is one driver and one transport; none should touch the core.

### 3.6 Persona

Terse, factual, mostly numbers and short lines, Turkish by default. Speaks on paper for routine things and rings the phone only for things that matter, with the night policy from M5 as a hard rule. The printer is the ticket machine, the phone is the voice. Persona work (prompting, tone fixtures) belongs to M2 with the behaviours, not before.

### 3.7 Inputs (what Neith watches)

Owner answer (2026-10-31): a self-triggered heartbeat that knows the day and the weather, plus the owner's own messages through a dashboard. The owner is not yet sure what a "sentient I/O" system should ingest beyond that, so sources stay minimal: clock, weather, owner messages. Calendar, mail, GitHub, RSS and home sensors remain future `Source` adapters, decided per behaviour in M2 or later, each with its own privacy class.

### 3.8 Owner dashboard

The roadmap parks "dashboard, mobile app, remote access" and says `machinectl` delays the dashboard need. The owner's request is narrower than the parked item: a local page where they type a message and get the answer as a printed receipt or a phone call. That is `inject` with `source=owner` plus a reply behaviour, not an operations console. Proposal:

- One page served by the core on the Compose network, reachable from the PC's browser (localhost / LAN only, no remote access, no authentication beyond network position, as the roadmap's POC rules allow). A text box, a channel choice (`print` or `call`, `call` greyed out until M5), and a list of recent owner messages with their outcome and suppression reason.
- Owner-initiated messages bypass the communication budget and novelty checks (the owner asked), but the phone still obeys the night policy; at night a `call` reply falls back to `print` and says so.
- Replies need the brain, so this lands in M2 as a fourth deliverable after the three roadmap behaviours and the provider fallback, not before M1-05/M1-06. The phone reply channel arrives with M5.

### 3.9 Heartbeat

The M2 scheduler is the heartbeat. Each tick carries date, weekday, time of day, quiet-hours state and a cached weather reading, so behaviours can speak about the day without the provider. Weather is the first external source and the owner authorized it: Open-Meteo is the candidate (free, no key, one HTTPS call per hour for one location, cached in SQLite, silent degradation when offline). The container currently has no need for outbound internet; the weather source and the connectors change that, so the Compose network policy must be stated in the M2 ADR.

### 3.10 Provider usage tracing

Owner answer (2026-10-31): no spending cap yet, but every provider call must be traceable. Plan: a `provider_calls` table (timestamp, connector, model, input/output tokens, reported cost, duration, outcome, event or behaviour id). `claude -p --output-format json` reports `usage` and `total_cost_usd`; `codex exec --json` reports token counts; OpenRouter reports usage and cost per response. `machinectl provider usage [--since 24h]` prints totals per connector and day. A daily cap stays as an optional config knob, default unlimited, so M2's "offline fallback" path is still exercised by tests.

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
| Claude plan | Max 5x. |
| Connectors | `claude-code` (Hermes pattern, `claude -p`) first, `codex` second, OpenRouter possibly later; one `Provider` trait for all. The plan's API credits are a later option, not the first connector. |
| Inputs | Self-triggered heartbeat that knows the day and the weather; owner messages from a local dashboard; nothing else until a behaviour needs it. |
| Dashboard | Wanted: type a message, receive the answer as a print or a call. Narrow form of the roadmap's parked dashboard; proposed for M2 (3.8). |
| Provider budget | No cap for now; trace tokens, cost and duration per call (3.10). |
| ChatGPT plan | Plus (for the `codex` connector). The owner does not want plan tiers to matter to the design; connectors must work on any tier and only the trace shows what was used. |
| Weather location | Home coordinates stored in the untracked `.env` as `NEITH_HOME_LAT` / `NEITH_HOME_LON`; never in the repo. |
| Dashboard placement | Accepted as an M2 fourth deliverable (3.8). |
| Priority | Reach the telephone PoC quickly, without skipping the printer milestone work. |
| Phone interaction (2026-10-31) | **Async, not live conversation.** Lift the handset → click, line hiss, Neith listens → speak → **hanging up ends the message** (`#` optional). Neith never answers on that call. Keys: `9` = "I need an answer" (reply guaranteed eventually, within the envelope), `0` = "just remember". A live conversation (level 3) is out of scope; the button menu and async voice (levels 1–2) are in. |
| Vendor neutrality (2026-11-01) | Every AI function is a pluggable connector with local and cloud options: the language model (any connector: subscription CLIs, OpenAI-compatible APIs incl. OpenRouter and local servers such as Qwen on Ollama/llama.cpp), speech-to-text (local whisper or a cloud endpoint), text-to-speech (Piper/espeak locally, ElevenLabs as a cloud alternative for hosts without a GPU). Docs and prompts say "the model", never a vendor. |
| One printer vs roles (2026-11-01) | With one printer, everything prints on it; splitting into roles is configuration (`channel_classes`, free-text `role` per instrument), and the model reads those roles to choose. Immersion (clicks, line hiss, silences, timestamps) is a first-class, configurable feature. |
| Recorded voice (2026-10-31) | Owner chose to **keep the raw audio** of what they say to Neith on the phone (so Neith can later play the owner's own words back), alongside the transcript. Stored locally only, under the M6 sensitive-audio rules (private class, never in logs/status, explicit retention setting and a delete command). |
| Reply decision (2026-10-31) | Three layers: deterministic envelope (quiet hours, budgets, gate, pause) → LLM disposition (channel print/call/none, delay soon/hours/tomorrow/when relevant, register plain/cryptic/one line, optional hook into later behaviours) → seeded dice (actual delay, rare silence, days-later references), seed and roll in the audit log. Unpredictable to the owner, explainable in `machinectl explain`. Tone: unpredictable, ominous, a little eerie; callbacks with long silence after pick-up, no greeting or goodbye. |
| Device faults by phone | Owner idea (2026-10-31, during the paper-out drill): when the printer runs out of paper (or another instrument faults), Neith calls and says so. Fits M5: a fault on one instrument (`paper_out` from the pre-flight or `probe`) becomes an operational event routed to another channel (phone), under the night policy and a cooldown so one empty roll is one call. Needs a periodic `probe` health check, not only failed sends. |
| Artistic stance (2026-11-02) | Neith is a code concept in the readymade tradition (Duchamp): obsolete instruments and a model subscription recontextualised into a "breathing" presence. Years-long hobby, slow by design, every layer small and recorded. Brain in the cloud for now, memory and the real decision machinery local. Statement: [persona/manifesto.md](persona/manifesto.md). |
| Name and voice (2026-11-02) | "Neith" is a codename (like a model or repo name), not canon: no mythology, the weaver direction was dropped. Voice skeleton: a night telephone operator (record language, timestamp, no greetings, no questions in replies); eeriness comes from contextual detail about the owner's life, not metaphor. Workbook: [persona/scaffold.md](persona/scaffold.md). |
| Memory (2026-11-02) | No vector store at this scale. SQLite stays; FTS5 under `memory_search`; a nightly **ledger** behaviour distils the day's episodes into ≤ 20 lines in Neith's voice, prepended to prompts with the persona. The model sees its own distillate, never raw history. |
| Sources: harvester nodes (2026-11-02) | Small `neith-node` agents on the owner's devices (home server, Mac, Android tablet, this PC) with a capability manifest (senses: microphone, screen, presence, calendar; organs: stt, vision on the GPU box), a local queue, events into Core through an authenticated LAN intake (new). Order: presence, calendar, work trace, music, screen last. Network: Tailscale or self-hosted Headscale, owner's proposal; "outside" means outside the tailnet. |
| Ambient audio rule (2026-11-02) | STT is the wrong tool for room audio (Turkish Whisper hallucinations). Node ear = on-device VAD + sound-event classifier; output is labels and durations, transcripts only in consented contexts, audio never written to disk. Bedroom devices get a schedule or a physical mute; intimate classes fall into one unlabeled "other" bucket and are not stored. |
| Screen rule (2026-11-02) | A local vision model turns a screenshot into one line of observation; the image is deleted; the cloud brain never sees pixels. Activity yes, content no (other people's words never enter Neith). App blacklist, sparse sampling, visible indicator, `machinectl senses` to list and delete. |
| Questions and threads (2026-11-02) | Neith asks no questions in replies but may ask rarely in slips it initiates ("Ne yedin."); the answer comes by phone and links to the slip. Needs `thread` / `in_reply_to` in the event contract. |
| Self-development (2026-11-02) | Behaviours become data (trigger, envelope, persona hint, state `proposed/active/archived`) run by one generic executor; the ledger proposes new or archived recipes, the proposal prints, the owner approves by phone keys. Code-level change goes through a task spec Neith drafts for the coding agents; Neith never touches its own core. Rationale and reading list in the manifesto §4–5. |

## 5. Open questions for the owner

All questions so far were answered on 2026-10-31 and are recorded in section 4. The owner also asked for the fastest honest path to the telephone PoC without skipping printer work; the proposed milestone order is in `docs/progress.md`.

## 6. Behaviour backlog (owner ideas, not scheduled)

Capability layer (2026-11-01, [capabilities batch 1](tasks/capabilities-batch1.md)): Neith-owned tools for the model (web search/fetch via a self-hosted SearXNG, on-demand weather, memory search, reminders and cron-like jobs, music clips, "remember"), a proactive heartbeat with deterministic triggers (rain → "camları kapat"), and interactive call segments (TTS → clip → "Beğendin mi? 1/2" → keys). Weather is only mentioned when asked or when a proactive trigger fires. The owner will write a long behaviour backlog on top of this.

The owner plans to add many small behaviours over time; each is one behaviour module on the M2 pattern (deterministic trigger, envelope from policy, provider only for wording), so none should need core changes.

- **Music by phone (2026-10-31):** Neith calls, plays a short piece of music over the line (8 kHz phone audio suits the retro tone), then asks "Nasıl, beğendin mi?"; the answer comes by key (`1` yes, `2` no) or voice, and goes into memory as taste, which shapes later picks. Source: `yt-dlp` (owner's choice, opt-in source) and the local library. Note: downloading from YouTube is against its terms even for personal use; alternatives are the owner's local library, Free Music Archive/Jamendo (CC-licensed) or internet radio. Decide when the behaviour is built.
- **Printer/instrument faults by phone** (above): minor, one behaviour among many.

