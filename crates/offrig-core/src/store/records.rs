use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::cost::now_unix;
use crate::error::{Error, Result};

use super::{Store, db};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Brief,
    Constraint,
    Decision,
    Fact,
    Checkpoint,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Brief => "brief",
            Kind::Constraint => "constraint",
            Kind::Decision => "decision",
            Kind::Fact => "fact",
            Kind::Checkpoint => "checkpoint",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "brief" => Kind::Brief,
            "constraint" => Kind::Constraint,
            "decision" => Kind::Decision,
            "fact" => Kind::Fact,
            "checkpoint" => Kind::Checkpoint,
            other => {
                return Err(Error::Refused(format!(
                    "unknown record kind {other:?}; use brief, constraint, decision, fact or checkpoint"
                )));
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub id: i64,
    pub kind: Kind,
    pub body: String,
    pub status: String,
    pub supersedes_id: Option<i64>,
    pub superseded_by: Option<i64>,
    pub reason: Option<String>,
    pub author: String,
    pub source: Option<String>,
    pub task_id: Option<i64>,
    pub tags: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default)]
pub struct NewRecord {
    pub kind: Option<Kind>,
    pub body: String,
    pub author: String,
    pub source: Option<String>,
    pub task_id: Option<i64>,
    pub tags: Vec<String>,
    /// The active record this one replaces. Requires `reason`.
    pub supersedes: Option<i64>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Query {
    pub text: String,
    pub kind: Option<Kind>,
    pub task_id: Option<i64>,
    pub limit: usize,
}

pub(super) const RECORD_COLS: &str = "id, kind, body, status, supersedes_id, superseded_by, reason, author, source, task_id, tags, created_at";

pub(super) fn record_row(r: &Row<'_>) -> rusqlite::Result<Record> {
    let kind: String = r.get(1)?;
    Ok(Record {
        id: r.get(0)?,
        kind: Kind::parse(&kind).unwrap_or(Kind::Fact),
        body: r.get(2)?,
        status: r.get(3)?,
        supersedes_id: r.get(4)?,
        superseded_by: r.get(5)?,
        reason: r.get(6)?,
        author: r.get(7)?,
        source: r.get(8)?,
        task_id: r.get(9)?,
        tags: r.get(10)?,
        created_at: r.get(11)?,
    })
}

/// Turn free text into an FTS5 query that cannot be a syntax error: each word is
/// quoted, and words are OR-ed so BM25 ranks by how many match.
pub fn fts_query(text: &str) -> Option<String> {
    let words: Vec<String> = text
        .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-' || c == '.' || c == ':'))
        .filter(|w| !w.is_empty())
        .map(|w| format!("\"{}\"", w.replace('"', "")))
        .collect();
    (!words.is_empty()).then(|| words.join(" OR "))
}

impl Store {
    /// An active record as one chunk, `source = record:<id>`, so memory search ranks it
    /// by keywords and, once embedded, by meaning.
    pub(super) fn insert_record_chunk(
        conn: &Connection,
        id: i64,
        kind: Kind,
        body: &str,
        tags: &str,
    ) -> Result<()> {
        let source = format!("record:{id}");
        let mut text = crate::index::header(&source, "record", kind.as_str());
        text.push('\n');
        text.push_str(body.trim());
        if !tags.trim().is_empty() {
            text.push_str("\ntags: ");
            text.push_str(tags.trim());
        }
        conn.execute(
            "INSERT INTO chunks(source, kind, title, ordinal, body, sha256, created_at)
             VALUES (?1, 'record', ?2, 0, ?3, ?4, ?5)",
            params![
                source,
                kind.as_str(),
                text,
                crate::index::sha256_hex(text.as_bytes()),
                now_unix()
            ],
        )
        .map_err(db("indexing a record"))?;
        Ok(())
    }

    pub fn record(&self, r: NewRecord) -> Result<i64> {
        let kind = r
            .kind
            .ok_or_else(|| Error::Refused("a record needs a kind".into()))?;
        if r.body.trim().is_empty() {
            return Err(Error::Refused("a record needs a body".into()));
        }
        if r.author.trim().is_empty() {
            return Err(Error::Refused(
                "a record needs an author (who or what wrote it)".into(),
            ));
        }
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(db("starting a record write"))?;
        if let Some(old) = r.supersedes {
            let reason = r.reason.as_deref().map(str::trim).unwrap_or("");
            if reason.is_empty() {
                return Err(Error::Refused(format!(
                    "superseding record {old} needs a reason, so later readers know why it changed"
                )));
            }
            let status: Option<String> = tx
                .query_row(
                    "SELECT status FROM records WHERE id = ?1",
                    params![old],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db("reading the superseded record"))?;
            match status.as_deref() {
                Some("active") => {}
                Some(s) => {
                    return Err(Error::Refused(format!(
                        "record {old} is {s}, not active; supersede the record that replaced it"
                    )));
                }
                None => return Err(Error::Refused(format!("no record {old} to supersede"))),
            }
        }
        tx.execute(
            "INSERT INTO records(kind, body, author, source, task_id, tags, supersedes_id, reason, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                kind.as_str(),
                r.body.trim(),
                r.author.trim(),
                r.source,
                r.task_id,
                r.tags.join(" "),
                r.supersedes,
                r.reason,
                now_unix()
            ],
        )
        .map_err(db("inserting a record"))?;
        let id = tx.last_insert_rowid();
        if let Some(old) = r.supersedes {
            tx.execute(
                "UPDATE records SET status = 'superseded', superseded_by = ?1 WHERE id = ?2",
                params![id, old],
            )
            .map_err(db("marking the record superseded"))?;
            // A superseded record leaves the index, so hybrid search cannot return it.
            tx.execute(
                "DELETE FROM chunks WHERE source = ?1",
                params![format!("record:{old}")],
            )
            .map_err(db("removing the superseded record from the index"))?;
        }
        Self::insert_record_chunk(&tx, id, kind, r.body.trim(), &r.tags.join(" "))?;
        tx.commit().map_err(db("committing a record write"))?;
        Ok(id)
    }

    pub fn withdraw(&self, id: i64, reason: &str) -> Result<()> {
        if reason.trim().is_empty() {
            return Err(Error::Refused("withdrawing a record needs a reason".into()));
        }
        let n = self
            .conn
            .execute(
                "UPDATE records SET status = 'withdrawn', reason = ?1 WHERE id = ?2 AND status = 'active'",
                params![reason.trim(), id],
            )
            .map_err(db("withdrawing a record"))?;
        if n == 0 {
            return Err(Error::Refused(format!("record {id} is not active")));
        }
        self.conn
            .execute(
                "DELETE FROM chunks WHERE source = ?1",
                params![format!("record:{id}")],
            )
            .map_err(db("removing the withdrawn record from the index"))?;
        Ok(())
    }

    pub fn get(&self, id: i64) -> Result<Option<Record>> {
        self.conn
            .query_row(
                &format!("SELECT {RECORD_COLS} FROM records WHERE id = ?1"),
                params![id],
                record_row,
            )
            .optional()
            .map_err(db("reading a record"))
    }

    /// Every active record of a kind, oldest first (briefs and constraints are
    /// always injected whole).
    pub fn active(&self, kind: Kind) -> Result<Vec<Record>> {
        let mut st = self
            .conn
            .prepare(&format!(
                "SELECT {RECORD_COLS} FROM records WHERE kind = ?1 AND status = 'active' ORDER BY id"
            ))
            .map_err(db("preparing an active-records read"))?;
        st.query_map(params![kind.as_str()], record_row)
            .map_err(db("reading active records"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db("reading active records"))
    }

    /// Full-text search over active records, best BM25 match first.
    pub fn search(&self, q: &Query) -> Result<Vec<Record>> {
        let limit = if q.limit == 0 { 8 } else { q.limit.min(50) } as i64;
        let Some(fts) = fts_query(&q.text) else {
            return Ok(Vec::new());
        };
        let mut sql = format!(
            "SELECT {} FROM records_fts f JOIN records r ON r.id = f.rowid
             WHERE records_fts MATCH ?1 AND r.status = 'active'",
            RECORD_COLS
                .split(", ")
                .map(|c| format!("r.{c}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        sql.push_str(" AND (?3 IS NULL OR r.kind = ?3) AND (?4 IS NULL OR r.task_id = ?4)");
        sql.push_str(" ORDER BY bm25(records_fts) LIMIT ?2");
        let mut st = self.conn.prepare(&sql).map_err(db("preparing a search"))?;
        let kind = q.kind.map(Kind::as_str);
        st.query_map(params![fts, limit, kind, q.task_id], record_row)
            .map_err(db("searching records"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db("searching records"))
    }

    pub fn latest_checkpoint(&self, task_id: i64) -> Result<Option<Record>> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {RECORD_COLS} FROM records
                     WHERE kind = 'checkpoint' AND task_id = ?1 AND status = 'active'
                     ORDER BY id DESC LIMIT 1"
                ),
                params![task_id],
                record_row,
            )
            .optional()
            .map_err(db("reading the latest checkpoint"))
    }
}
