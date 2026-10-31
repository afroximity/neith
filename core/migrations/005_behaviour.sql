-- Schema 5 (M2-03 wiring, M2-05, M2-06 wiring, M2-07; ADR 008). Additive only.
-- `behaviour`: the behaviour that words this event (owner_reply, daily_summary,
-- pattern_notice); such rows stay `pending` with no request until composed.
-- `recorded_at`: epoch seconds of intake (retention ages); backfilled from the
-- event's created_at. `redacted_at`: epoch seconds when retention removed its text.
ALTER TABLE events ADD COLUMN behaviour TEXT;
ALTER TABLE events ADD COLUMN recorded_at INTEGER;
ALTER TABLE events ADD COLUMN redacted_at INTEGER;
UPDATE events SET recorded_at = CAST(strftime('%s', json_extract(body,'$.created_at')) AS INTEGER);
CREATE INDEX events_compose ON events(state, behaviour) WHERE request IS NULL;
-- One row per provider call, including fallbacks. Never message content.
CREATE TABLE provider_calls (
  id INTEGER PRIMARY KEY,
  at INTEGER NOT NULL,
  connector TEXT NOT NULL,
  model TEXT,
  input_tokens INTEGER NOT NULL,
  output_tokens INTEGER NOT NULL,
  cost_usd REAL,
  duration_ms INTEGER NOT NULL,
  outcome TEXT NOT NULL,
  event_id TEXT,
  behaviour TEXT NOT NULL
);
CREATE INDEX provider_calls_at ON provider_calls(at);
CREATE INDEX provider_calls_event ON provider_calls(event_id);
-- The last good weather reading (JSON of neith_weather::WeatherReading); no coordinates.
CREATE TABLE weather_cache (
  id INTEGER PRIMARY KEY CHECK(id = 1),
  reading TEXT NOT NULL,
  fetched_at INTEGER NOT NULL
);
-- Episodic memory: one row per spoken/suppressed/deferred decision. `facts` holds
-- codes and counts, never raw owner text. Times are epoch seconds.
CREATE TABLE episodes (
  id INTEGER PRIMARY KEY,
  at INTEGER NOT NULL,
  kind TEXT NOT NULL,
  event_id TEXT,
  fingerprint TEXT,
  facts TEXT NOT NULL,
  privacy TEXT NOT NULL,
  expires_at INTEGER NOT NULL
);
CREATE INDEX episodes_at ON episodes(at);
CREATE INDEX episodes_fingerprint ON episodes(fingerprint, at);
CREATE INDEX episodes_event ON episodes(event_id);
CREATE INDEX episodes_expiry ON episodes(expires_at);
-- Cooldowns and last runs of behaviours and the retention pass.
CREATE TABLE behaviour_state (
  behaviour TEXT NOT NULL,
  key TEXT NOT NULL,
  value TEXT NOT NULL,
  PRIMARY KEY (behaviour, key)
);
PRAGMA user_version = 5;
