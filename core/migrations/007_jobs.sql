-- Schema 7 (capabilities batch 1, ADR 016). Additive only.
-- One row per scheduled job: a one-shot reminder (`at`), a recurring job
-- (`cron`) or a model check. `spec` is the job spec JSON (interface 2); its
-- `title` and `note` are owner/model text: never in logs, audit or explain.
-- Times are epoch seconds. `next_run` is the next instant the job fires (a
-- lead reminder or the job itself); NULL once the job is no longer active.
-- `last_run` is when it last fired, `event_id` the `job.fire` event of that
-- firing, `fired` how often it fired.
-- state: active | done | cancelled | missed (a one-shot that was due more
-- than 12 h before the worker could fire it).
CREATE TABLE jobs (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL CHECK (kind IN ('reminder','recurring','check')),
  created_by TEXT NOT NULL CHECK (created_by IN ('owner','model','config')),
  spec TEXT NOT NULL,
  next_run INTEGER,
  last_run INTEGER,
  state TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active','done','cancelled','missed')),
  event_id TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  fired INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX jobs_due ON jobs(state, next_run);
PRAGMA user_version = 7;
