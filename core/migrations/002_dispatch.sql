-- Schema 2 (M1-05, ADR 004): `dispatching` and `dead_letter` states, retry schedule.
-- SQLite table rebuild; Core::open turns foreign keys off around this transaction.
CREATE TABLE events_new (
 event_id TEXT PRIMARY KEY, body TEXT NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('pending','dispatching','suppressed','delivered','failed','dead_letter')),
 decision TEXT NOT NULL, instrument TEXT, request TEXT, rendered TEXT, receipt TEXT,
 dispatch_started TEXT, next_attempt_at INTEGER
);
-- rowid is copied explicitly: queue and status order depend on it.
INSERT INTO events_new(rowid,event_id,body,state,decision,instrument,request,rendered,receipt)
 SELECT rowid,event_id,body,state,decision,instrument,request,rendered,receipt FROM events;
DROP TABLE events;
ALTER TABLE events_new RENAME TO events;
PRAGMA user_version = 2;
