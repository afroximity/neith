-- Schema 6 (phone batch 2, ADR 014). Additive only.
-- One row per inbound owner recording taken from the telephony inbox. The
-- audio stays in the recordings directory (`path` is relative to its root).
-- `transcript` and `reason` (the model's private one-line reason for its
-- disposition) are private: never in logs, status, audit or explain.
-- stt_state: pending | done | failed | skipped (no connector) | not_needed
-- (key 0 or an empty recording that needs no words).
CREATE TABLE recordings (
  id TEXT PRIMARY KEY,
  path TEXT NOT NULL,
  endpoint TEXT,
  audio_sha256 TEXT,
  duration_ms INTEGER,
  keys TEXT NOT NULL DEFAULT '',
  started_at TEXT,
  ended_at TEXT,
  hangup_by TEXT,
  empty INTEGER NOT NULL DEFAULT 0,
  received_at INTEGER NOT NULL,
  transcript TEXT,
  stt_state TEXT NOT NULL DEFAULT 'pending',
  stt_attempts INTEGER NOT NULL DEFAULT 0,
  stt_next_at INTEGER,
  stt_error TEXT,
  stt_engine TEXT,
  stt_model TEXT,
  transcribed_at INTEGER,
  event_id TEXT,
  reason TEXT,
  deleted_at INTEGER
);
CREATE INDEX recordings_stt ON recordings(stt_state, stt_next_at);
CREATE INDEX recordings_event ON recordings(event_id);
CREATE INDEX recordings_received ON recordings(received_at);
PRAGMA user_version = 6;
