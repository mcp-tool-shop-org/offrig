use rusqlite::{OptionalExtension, params};
use serde::Serialize;

use crate::cost::now_unix;
use crate::error::Result;

use super::records::fts_query;
use super::{Store, db};

/// One chunk to store for a source. `body` already begins with the header line.
#[derive(Debug, Clone, PartialEq)]
pub struct NewChunk {
    pub ordinal: i64,
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChunkRow {
    pub id: i64,
    pub source: String,
    pub kind: String,
    pub title: String,
    pub ordinal: i64,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct IndexStats {
    pub chunks_by_kind: Vec<(String, i64)>,
    pub sources: i64,
    pub embedded: i64,
    pub model: Option<String>,
    pub dim: Option<i64>,
    pub last_indexed: Option<i64>,
}

impl Store {
    /// The hash recorded for an indexed source, `None` when it has no chunks.
    pub fn source_sha(&self, source: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT sha256 FROM chunks WHERE source = ?1 LIMIT 1",
                params![source],
                |r| r.get(0),
            )
            .optional()
            .map_err(db("reading a source hash"))
    }

    /// Swap a source's chunks for `chunks` in one transaction; the old ones (and their
    /// vectors) go. Returns the new chunk ids.
    pub fn replace_source(
        &self,
        source: &str,
        kind: &str,
        sha256: &str,
        chunks: &[NewChunk],
    ) -> Result<Vec<i64>> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(db("starting a source replace"))?;
        tx.execute("DELETE FROM chunks WHERE source = ?1", params![source])
            .map_err(db("removing a source's old chunks"))?;
        let mut ids = Vec::with_capacity(chunks.len());
        for c in chunks {
            tx.execute(
                "INSERT INTO chunks(source, kind, title, ordinal, body, sha256, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![source, kind, c.title, c.ordinal, c.body, sha256, now_unix()],
            )
            .map_err(db("inserting a chunk"))?;
            ids.push(tx.last_insert_rowid());
        }
        tx.commit().map_err(db("committing a source replace"))?;
        Ok(ids)
    }

    /// Chunks that have no vector yet, oldest first: `(id, text to embed)`.
    pub fn unembedded(&self, limit: usize) -> Result<Vec<(i64, String)>> {
        let mut st = self
            .conn
            .prepare(
                "SELECT c.id, c.body FROM chunks c LEFT JOIN embeddings e ON e.chunk_id = c.id
                 WHERE e.chunk_id IS NULL ORDER BY c.id LIMIT ?1",
            )
            .map_err(db("preparing the unembedded read"))?;
        st.query_map(params![limit as i64], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(db("reading unembedded chunks"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db("reading unembedded chunks"))
    }

    /// Store int8 vectors for chunks, and pin the index's model and dimension.
    pub fn put_embeddings(
        &self,
        model: &str,
        dim: usize,
        rows: &[(i64, Vec<i8>, f32)],
    ) -> Result<()> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(db("starting an embedding write"))?;
        for (id, vec, scale) in rows {
            let bytes: Vec<u8> = vec.iter().map(|b| *b as u8).collect();
            tx.execute(
                "INSERT OR REPLACE INTO embeddings(chunk_id, model, dim, vec, scale)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, model, dim as i64, bytes, f64::from(*scale)],
            )
            .map_err(db("storing an embedding"))?;
        }
        for (k, v) in [
            ("embed_model", model.to_string()),
            ("embed_dim", dim.to_string()),
            ("index_updated_at", now_unix().to_string()),
        ] {
            tx.execute(
                "INSERT INTO settings(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![k, v],
            )
            .map_err(db("writing the index settings"))?;
        }
        tx.commit().map_err(db("committing an embedding write"))
    }

    /// Forget every vector and the index's model, so a different model can be used.
    /// Chunks stay; the next embed pass refills them.
    pub fn clear_embeddings(&self) -> Result<()> {
        self.conn
            .execute_batch(
                "DELETE FROM embeddings;
                 DELETE FROM settings WHERE key IN ('embed_model', 'embed_dim');",
            )
            .map_err(db("clearing embeddings"))
    }

    pub fn has_embeddings(&self) -> Result<bool> {
        self.conn
            .query_row("SELECT EXISTS(SELECT 1 FROM embeddings)", [], |r| r.get(0))
            .map_err(db("checking for embeddings"))
    }

    /// Chunk ids matching `text` by BM25, best first, optionally of one kind.
    pub fn fts_chunks(&self, text: &str, kind: Option<&str>, limit: usize) -> Result<Vec<i64>> {
        let Some(fts) = fts_query(text) else {
            return Ok(Vec::new());
        };
        let mut st = self
            .conn
            .prepare(
                "SELECT c.id FROM chunks_fts f JOIN chunks c ON c.id = f.rowid
                 WHERE chunks_fts MATCH ?1 AND (?2 IS NULL OR c.kind = ?2)
                 ORDER BY bm25(chunks_fts) LIMIT ?3",
            )
            .map_err(db("preparing a chunk search"))?;
        st.query_map(params![fts, kind, limit as i64], |r| r.get(0))
            .map_err(db("searching chunks"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db("searching chunks"))
    }

    /// Every stored vector `(chunk id, scale, int8 bytes)`, optionally of one chunk kind.
    pub fn embedding_rows(&self, kind: Option<&str>) -> Result<Vec<(i64, f32, Vec<u8>)>> {
        let mut out = Vec::new();
        self.visit_embeddings(kind, |id, scale, bytes| {
            out.push((id, scale, bytes.to_vec()));
        })?;
        Ok(out)
    }

    /// Stream every stored embedding `(chunk id, scale, int8 bytes)` row-by-row from
    /// SQLite without loading all BLOBs into memory or allocating a `Vec` per row.
    pub fn visit_embeddings(
        &self,
        kind: Option<&str>,
        mut visit: impl FnMut(i64, f32, &[u8]),
    ) -> Result<()> {
        let mut st = self
            .conn
            .prepare(
                "SELECT e.chunk_id, e.scale, e.vec FROM embeddings e JOIN chunks c ON c.id = e.chunk_id
                 WHERE (?1 IS NULL OR c.kind = ?1)",
            )
            .map_err(db("preparing the vector read"))?;
        let mut rows = st.query(params![kind]).map_err(db("reading vectors"))?;
        while let Some(row) = rows.next().map_err(db("reading vectors"))? {
            let id: i64 = row.get(0).map_err(db("reading vectors"))?;
            let scale = row.get::<_, f64>(1).map_err(db("reading vectors"))? as f32;
            let bytes = row
                .get_ref(2)
                .and_then(|v| Ok(v.as_blob()?))
                .map_err(db("reading vectors"))?;
            visit(id, scale, bytes);
        }
        Ok(())
    }

    /// The chunks with these ids, in the order asked; ids that no longer exist are
    /// left out.
    pub fn chunks_by_ids(&self, ids: &[i64]) -> Result<Vec<ChunkRow>> {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let row = self
                .conn
                .query_row(
                    "SELECT id, source, kind, title, ordinal, body FROM chunks WHERE id = ?1",
                    params![id],
                    |r| {
                        Ok(ChunkRow {
                            id: r.get(0)?,
                            source: r.get(1)?,
                            kind: r.get(2)?,
                            title: r.get(3)?,
                            ordinal: r.get(4)?,
                            body: r.get(5)?,
                        })
                    },
                )
                .optional()
                .map_err(db("reading a chunk"))?;
            out.extend(row);
        }
        Ok(out)
    }

    pub fn index_stats(&self) -> Result<IndexStats> {
        let count = |sql: &str| -> Result<i64> {
            self.conn
                .query_row(sql, [], |r| r.get(0))
                .map_err(db("counting the index"))
        };
        let mut st = self
            .conn
            .prepare("SELECT kind, COUNT(*) FROM chunks GROUP BY kind ORDER BY kind")
            .map_err(db("counting chunks"))?;
        let by_kind = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(db("counting chunks"))?
            .collect::<rusqlite::Result<Vec<(String, i64)>>>()
            .map_err(db("counting chunks"))?;
        Ok(IndexStats {
            chunks_by_kind: by_kind,
            sources: count("SELECT COUNT(DISTINCT source) FROM chunks")?,
            embedded: count("SELECT COUNT(*) FROM embeddings")?,
            model: self.setting("embed_model")?,
            dim: self.setting("embed_dim")?.and_then(|d| d.parse().ok()),
            last_indexed: self
                .setting("index_updated_at")?
                .and_then(|d| d.parse().ok()),
        })
    }
}
