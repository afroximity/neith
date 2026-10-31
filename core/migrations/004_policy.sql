-- Schema 4 (M2-01/M2-02, ADR 006): policy decision chain, novelty fingerprints.
-- Additive only: no table rebuild.
-- `policy`: JSON array of PolicyDecision objects (intake, then each re-evaluation
-- of a deferred row). Check details are codes and numbers, never message content.
ALTER TABLE events ADD COLUMN policy TEXT;
-- One row per routed speak decision. `fingerprint` is SHA-256 of the event type and
-- the normalized message (never the text); `spoken_at` is epoch seconds.
-- Novelty looks up (fingerprint, spoken_at); the communication budget counts
-- autonomous rows per channel class and local day.
CREATE TABLE fingerprints (
  id INTEGER PRIMARY KEY,
  fingerprint TEXT NOT NULL,
  event_id TEXT NOT NULL REFERENCES events(event_id),
  channel_class TEXT NOT NULL,
  autonomous INTEGER NOT NULL CHECK(autonomous IN (0,1)),
  spoken_at INTEGER NOT NULL
);
CREATE INDEX fingerprints_novelty ON fingerprints(fingerprint, spoken_at);
CREATE INDEX fingerprints_budget ON fingerprints(channel_class, autonomous, spoken_at);
PRAGMA user_version = 4;
