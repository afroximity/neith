CREATE TABLE events (
 event_id TEXT PRIMARY KEY, body TEXT NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('pending','suppressed','delivered','failed')),
 decision TEXT NOT NULL, instrument TEXT, request TEXT, rendered TEXT, receipt TEXT
);
CREATE TABLE attempts (id INTEGER PRIMARY KEY, event_id TEXT NOT NULL REFERENCES events(event_id), body TEXT NOT NULL);
CREATE TABLE memory (event_id TEXT PRIMARY KEY REFERENCES events(event_id), body TEXT NOT NULL);
CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
INSERT INTO settings VALUES ('paused','false');
INSERT INTO settings VALUES ('heartbeat','0');
PRAGMA user_version = 1;
