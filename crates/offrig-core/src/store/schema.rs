use rusqlite::Connection;

use crate::error::{Error, Result};

use super::records::{RECORD_COLS, record_row};
use super::{Store, db};

pub(super) const SCHEMA_VERSION: i64 = 6;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);

CREATE TABLE IF NOT EXISTS records (
  id            INTEGER PRIMARY KEY,
  kind          TEXT NOT NULL CHECK (kind IN ('brief','constraint','decision','fact','checkpoint')),
  body          TEXT NOT NULL,
  status        TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active','superseded','withdrawn')),
  supersedes_id INTEGER REFERENCES records(id),
  superseded_by INTEGER REFERENCES records(id),
  reason        TEXT,
  author        TEXT NOT NULL,
  source        TEXT,
  task_id       INTEGER,
  tags          TEXT NOT NULL DEFAULT '',
  created_at    INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS records_kind ON records(kind, status);
CREATE INDEX IF NOT EXISTS records_task ON records(task_id);

CREATE VIRTUAL TABLE IF NOT EXISTS records_fts USING fts5(body, tags, content='records', content_rowid='id');
CREATE TRIGGER IF NOT EXISTS records_ai AFTER INSERT ON records BEGIN
  INSERT INTO records_fts(rowid, body, tags) VALUES (new.id, new.body, new.tags);
END;

CREATE TABLE IF NOT EXISTS plans (
  id            INTEGER PRIMARY KEY,
  profile       TEXT NOT NULL,
  gpu_count     INTEGER NOT NULL,
  gpu_types     TEXT NOT NULL,
  max_hours     REAL NOT NULL,
  max_price_hr  REAL NOT NULL,
  worst_case    REAL NOT NULL,
  state         TEXT NOT NULL DEFAULT 'planned' CHECK (state IN ('planned','committed','closed','cancelled')),
  pod_id        TEXT,
  created_at    INTEGER NOT NULL,
  note          TEXT,
  committed_at  INTEGER,
  started_at    INTEGER
);

CREATE TABLE IF NOT EXISTS jobs (
  id          INTEGER PRIMARY KEY,
  plan_id     INTEGER NOT NULL REFERENCES plans(id),
  kind        TEXT NOT NULL,
  state       TEXT NOT NULL CHECK (state IN ('running','done','failed','cancelled')),
  progress    TEXT NOT NULL DEFAULT '{}',
  error       TEXT,
  started_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS completions (
  id            INTEGER PRIMARY KEY,
  model         TEXT NOT NULL,
  lane          TEXT NOT NULL,
  input_bound   INTEGER NOT NULL,
  max_tokens    INTEGER NOT NULL,
  price_in_m    REAL NOT NULL,
  price_out_m   REAL NOT NULL,
  worst_case    REAL NOT NULL,
  state         TEXT NOT NULL DEFAULT 'committed' CHECK (state IN ('committed','done','failed')),
  generation_id TEXT,
  provider      TEXT,
  cost          REAL,
  cost_source   TEXT,
  tokens_in     INTEGER,
  tokens_out    INTEGER,
  reasoning_tokens INTEGER,
  out_path      TEXT,
  error         TEXT,
  created_at    INTEGER NOT NULL,
  finished_at   INTEGER
);

CREATE TABLE IF NOT EXISTS ledger (
  id            INTEGER PRIMARY KEY,
  plan_id       INTEGER REFERENCES plans(id),
  completion_id INTEGER REFERENCES completions(id),
  kind          TEXT NOT NULL CHECK (kind IN ('commit','actual','release')),
  amount        REAL NOT NULL,
  at            INTEGER NOT NULL,
  note          TEXT,
  CHECK ((plan_id IS NULL) <> (completion_id IS NULL))
);

CREATE TABLE IF NOT EXISTS journal (
  id       INTEGER PRIMARY KEY,
  action   TEXT NOT NULL,
  plan_id  INTEGER,
  intent   TEXT NOT NULL,
  outcome  TEXT,
  at       INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS handoffs (
  id            INTEGER PRIMARY KEY,
  role_id       TEXT NOT NULL,
  mission       TEXT NOT NULL,
  acceptance    TEXT NOT NULL,
  scope         TEXT NOT NULL DEFAULT '[]',
  depends_on    TEXT NOT NULL DEFAULT '[]',
  state         TEXT NOT NULL DEFAULT 'pending',
  attempts      INTEGER NOT NULL DEFAULT 0,
  branch        TEXT,
  model         TEXT,
  role_hash     TEXT,
  prompt_hash   TEXT,
  result_record INTEGER REFERENCES records(id),
  created_at    INTEGER NOT NULL,
  updated_at    INTEGER NOT NULL,
  checks        TEXT NOT NULL DEFAULT '[]',
  accept_on_checks INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS outputs (
  id          INTEGER PRIMARY KEY,
  handoff_id  INTEGER NOT NULL REFERENCES handoffs(id),
  turn        INTEGER NOT NULL,
  body        TEXT NOT NULL,
  outcomes    TEXT NOT NULL DEFAULT '[]',
  model       TEXT NOT NULL,
  tokens      INTEGER,
  created_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS outputs_handoff ON outputs(handoff_id, turn);

CREATE TABLE IF NOT EXISTS handoff_events (
  id          INTEGER PRIMARY KEY,
  handoff_id  INTEGER NOT NULL REFERENCES handoffs(id),
  from_state  TEXT NOT NULL,
  to_state    TEXT NOT NULL,
  reason      TEXT NOT NULL,
  override    INTEGER NOT NULL DEFAULT 0,
  at          INTEGER NOT NULL
);

-- The project index (v5). Unlike records, chunks can be replaced: re-indexing a changed
-- source swaps its chunks, so the FTS table has delete triggers too.
CREATE TABLE IF NOT EXISTS chunks (
  id         INTEGER PRIMARY KEY,
  source     TEXT NOT NULL,
  kind       TEXT NOT NULL CHECK (kind IN ('doc','code','log','record')),
  title      TEXT NOT NULL,
  ordinal    INTEGER NOT NULL,
  body       TEXT NOT NULL,
  sha256     TEXT NOT NULL,
  created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS chunks_source ON chunks(source, ordinal);

CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(title, body, content='chunks', content_rowid='id');
CREATE TRIGGER IF NOT EXISTS chunks_ai AFTER INSERT ON chunks BEGIN
  INSERT INTO chunks_fts(rowid, title, body) VALUES (new.id, new.title, new.body);
END;
CREATE TRIGGER IF NOT EXISTS chunks_ad AFTER DELETE ON chunks BEGIN
  INSERT INTO chunks_fts(chunks_fts, rowid, title, body) VALUES ('delete', old.id, old.title, old.body);
END;
CREATE TRIGGER IF NOT EXISTS chunks_au AFTER UPDATE ON chunks BEGIN
  INSERT INTO chunks_fts(chunks_fts, rowid, title, body) VALUES ('delete', old.id, old.title, old.body);
  INSERT INTO chunks_fts(rowid, title, body) VALUES (new.id, new.title, new.body);
END;

CREATE TABLE IF NOT EXISTS embeddings (
  chunk_id INTEGER PRIMARY KEY REFERENCES chunks(id) ON DELETE CASCADE,
  model    TEXT NOT NULL,
  dim      INTEGER NOT NULL,
  vec      BLOB NOT NULL,
  scale    REAL NOT NULL
);

-- Verifier verdicts (v6). Append-only: a verdict is never edited, and the model's own
-- verdict is kept beside the one that stood after the quote rule. All of it is
-- untrusted model output.
CREATE TABLE IF NOT EXISTS verdicts (
  id             INTEGER PRIMARY KEY,
  claim_id       TEXT NOT NULL,
  claim_sha256   TEXT NOT NULL,
  check_type     TEXT NOT NULL CHECK (check_type IN ('grounded','reasoning','knowledge')),
  verdict        TEXT NOT NULL CHECK (verdict IN ('supported','unsupported','cannot_tell')),
  model_verdict  TEXT NOT NULL CHECK (model_verdict IN ('supported','unsupported','cannot_tell')),
  reason         TEXT,
  reasoning      TEXT NOT NULL,
  quote          TEXT NOT NULL,
  source         TEXT NOT NULL,
  needs_human    INTEGER NOT NULL,
  model          TEXT NOT NULL,
  plan_id        INTEGER,
  pins           TEXT NOT NULL,
  timing         TEXT NOT NULL,
  untrusted      INTEGER NOT NULL DEFAULT 1 CHECK (untrusted = 1),
  created_at     INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS verdicts_claim ON verdicts(claim_id, id);
"#;

/// True when `table` exists and has no column `col` (a migration should add it).
pub(super) fn table_lacks(conn: &Connection, table: &str, col: &str) -> Result<bool> {
    let mut st = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(db("reading a table's columns"))?;
    let cols: Vec<String> = st
        .query_map([], |r| r.get(1))
        .map_err(db("reading a table's columns"))?
        .collect::<rusqlite::Result<_>>()
        .map_err(db("reading a table's columns"))?;
    Ok(!cols.is_empty() && !cols.iter().any(|c| c == col))
}

impl Store {
    pub(super) fn init(conn: Connection) -> Result<Self> {
        // The side-car and its watchdog share this file from two processes.
        conn.execute_batch(
            "PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL; PRAGMA busy_timeout = 5000;",
        )
        .map_err(db("setting pragmas"))?;
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(db("reading the schema version"))?;
        if version > SCHEMA_VERSION {
            return Err(Error::Refused(format!(
                "the project database is schema v{version}; this offrig knows v{SCHEMA_VERSION}. Update offrig."
            )));
        }
        if version == 1 {
            // v1 -> v2: plans gain their clock; the jobs table is new (created below).
            conn.execute_batch(
                "ALTER TABLE plans ADD COLUMN committed_at INTEGER;
                 ALTER TABLE plans ADD COLUMN started_at INTEGER;",
            )
            .map_err(db("migrating the schema to v2"))?;
        }
        if (1..3).contains(&version) {
            // v2 -> v3: handoffs gain deterministic checks; the outputs table is new.
            for (col, ty) in [
                ("checks", "TEXT NOT NULL DEFAULT '[]'"),
                ("accept_on_checks", "INTEGER NOT NULL DEFAULT 0"),
            ] {
                if table_lacks(&conn, "handoffs", col)? {
                    conn.execute_batch(&format!("ALTER TABLE handoffs ADD COLUMN {col} {ty};"))
                        .map_err(db("migrating the schema to v3"))?;
                }
            }
        }
        // v3 -> v4: OpenRouter completions share the ledger, so its plan_id may be NULL.
        // SQLite cannot relax NOT NULL in place: rename the table, let the schema create
        // the new one, copy every row across and drop the old one, in one transaction.
        let rebuild_ledger = version < 4 && table_lacks(&conn, "ledger", "completion_id")?;
        if rebuild_ledger {
            conn.execute_batch("BEGIN; ALTER TABLE ledger RENAME TO ledger_v3;")
                .map_err(db("migrating the ledger to v4"))?;
        }
        conn.execute_batch(SCHEMA)
            .map_err(db("creating the schema"))?;
        if rebuild_ledger {
            conn.execute_batch(
                "INSERT INTO ledger(id, plan_id, kind, amount, at, note)
                   SELECT id, plan_id, kind, amount, at, note FROM ledger_v3;
                 DROP TABLE ledger_v3;
                 COMMIT;",
            )
            .map_err(db("copying the ledger to v4"))?;
        }
        let store = Self { conn };
        if (1..5).contains(&version) {
            // v4 -> v5: the index tables were just created; active records join it so
            // memory search ranks them. Their vectors fill in at the next embed pass.
            store.backfill_record_chunks()?;
        }
        store
            .conn
            .execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))
            .map_err(db("writing the schema version"))?;
        Ok(store)
    }

    fn backfill_record_chunks(&self) -> Result<()> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(db("starting the record backfill"))?;
        let mut st = tx
            .prepare(&format!(
                "SELECT {RECORD_COLS} FROM records WHERE status = 'active' ORDER BY id"
            ))
            .map_err(db("reading records for the index"))?;
        let recs = st
            .query_map([], record_row)
            .map_err(db("reading records for the index"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db("reading records for the index"))?;
        drop(st);
        for r in &recs {
            Self::insert_record_chunk(&tx, r.id, r.kind, &r.body, &r.tags)?;
        }
        tx.commit().map_err(db("committing the record backfill"))
    }
}
