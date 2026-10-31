-- Schema 3 (M1-06/M1-07, ADR 005): per-instrument delivery gate, budget index, audit log.
-- Additive only: no table rebuild.
CREATE TABLE instrument_settings (
  instrument_id TEXT PRIMARY KEY,
  delivery_enabled INTEGER NOT NULL CHECK(delivery_enabled IN (0,1)),
  updated_at TEXT NOT NULL
);
-- `detail` is a short machine code or small JSON; never message content.
CREATE TABLE audit (
  id INTEGER PRIMARY KEY, at TEXT NOT NULL, action TEXT NOT NULL,
  event_id TEXT, instrument TEXT, detail TEXT
);
-- Budget counting scans one instrument's recent attempts (Core::budget).
CREATE INDEX attempts_adapter_started ON attempts(
  json_extract(body,'$.adapter_id'), json_extract(body,'$.started_at')
);
PRAGMA user_version = 3;
