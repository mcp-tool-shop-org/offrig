use rusqlite::params;
use serde::Serialize;

use crate::cost::now_unix;
use crate::error::{Error, Result};
use crate::verify::{CheckType, Verdict, VerdictKind};

use super::{Store, db};

/// A verdict as stored: the record, its row id and when it was written.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StoredVerdict {
    pub id: i64,
    pub created_at: i64,
    pub verdict: Verdict,
}

impl Store {
    /// Store a verdict. Rows are only ever added.
    pub fn save_verdict(&self, v: &Verdict) -> Result<i64> {
        let pins =
            serde_json::to_string(&v.pins).map_err(|e| Error::decode("a verdict's pins", e))?;
        // The escalation record rides in the timing column as an extra key, so the table
        // (and the schema version older offrig builds check) stays as it was; a verdict
        // with no escalation writes exactly the timing it always did.
        let mut timing_json =
            serde_json::to_value(v.timing).map_err(|e| Error::decode("a verdict's timing", e))?;
        if let (Some(e), Some(obj)) = (&v.escalation, timing_json.as_object_mut()) {
            obj.insert(
                "escalation".to_string(),
                serde_json::to_value(e).map_err(|e| Error::decode("a verdict's escalation", e))?,
            );
        }
        let timing = timing_json.to_string();
        self.conn
            .execute(
                "INSERT INTO verdicts(claim_id, claim_sha256, check_type, verdict, model_verdict, reason,
                                      reasoning, quote, source, needs_human, model, plan_id, pins, timing, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                params![
                    v.claim_id,
                    v.claim_sha256,
                    v.check_type.as_str(),
                    v.verdict.as_str(),
                    v.model_verdict.as_str(),
                    v.reason,
                    v.reasoning,
                    v.evidence_quote,
                    v.evidence_source,
                    v.needs_human,
                    v.pins.model,
                    v.pins.plan_id,
                    pins,
                    timing,
                    now_unix()
                ],
            )
            .map_err(db("saving a verdict"))?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Every stored verdict for a claim id, oldest first.
    pub fn verdicts_for_claim(&self, claim_id: &str) -> Result<Vec<StoredVerdict>> {
        self.verdicts_where("claim_id = ?1 ORDER BY id", params![claim_id])
    }

    /// The most recent verdicts, newest first.
    pub fn recent_verdicts(&self, n: usize) -> Result<Vec<StoredVerdict>> {
        self.verdicts_where("1 ORDER BY id DESC LIMIT ?1", params![n as i64])
    }

    fn verdicts_where(
        &self,
        clause: &str,
        args: impl rusqlite::Params,
    ) -> Result<Vec<StoredVerdict>> {
        let mut st = self
            .conn
            .prepare(&format!(
                "SELECT id, created_at, claim_id, claim_sha256, check_type, verdict, model_verdict, reason,
                        reasoning, quote, source, needs_human, pins, timing
                 FROM verdicts WHERE {clause}"
            ))
            .map_err(db("reading verdicts"))?;
        let rows = st
            .query_map(args, |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    [
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                    ],
                    r.get::<_, Option<String>>(7)?,
                    [
                        r.get::<_, String>(8)?,
                        r.get::<_, String>(9)?,
                        r.get::<_, String>(10)?,
                    ],
                    r.get::<_, bool>(11)?,
                    [r.get::<_, String>(12)?, r.get::<_, String>(13)?],
                ))
            })
            .map_err(db("reading verdicts"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db("reading verdicts"))?;
        rows.into_iter()
            .map(
                |(
                    id,
                    created_at,
                    [claim_id, sha, ct, vd, mv],
                    reason,
                    [reasoning, quote, source],
                    needs_human,
                    [pins, timing],
                )| {
                    let bad = |what: &str| Error::Refused(format!("verdict {id} has a bad {what}"));
                    Ok(StoredVerdict {
                        id,
                        created_at,
                        verdict: Verdict {
                            claim_id,
                            claim_sha256: sha,
                            check_type: CheckType::parse(&ct).ok_or_else(|| bad("check type"))?,
                            verdict: VerdictKind::parse(&vd).ok_or_else(|| bad("verdict"))?,
                            model_verdict: VerdictKind::parse(&mv)
                                .ok_or_else(|| bad("model verdict"))?,
                            reason,
                            reasoning,
                            evidence_quote: quote,
                            evidence_source: source,
                            needs_human,
                            pins: serde_json::from_str(&pins)
                                .map_err(|e| Error::decode("a verdict's pins", e))?,
                            timing: serde_json::from_str(&timing)
                                .map_err(|e| Error::decode("a verdict's timing", e))?,
                            untrusted: true,
                            escalation: serde_json::from_str::<serde_json::Value>(&timing)
                                .ok()
                                .and_then(|t| t.get("escalation").cloned())
                                .map(serde_json::from_value)
                                .transpose()
                                .map_err(|e| Error::decode("a verdict's escalation", e))?,
                        },
                    })
                },
            )
            .collect()
    }
}
