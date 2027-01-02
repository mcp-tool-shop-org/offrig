use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::cost::now_unix;
use crate::error::Result;

use super::plans::Plan;
use super::{Store, db};

/// An un-deleted duplicate pod recorded when `terminate_duplicate_pod` failed all retries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedDuplicate {
    pub journal_id: i64,
    pub plan_id: i64,
    pub pod_id: String,
    pub outcome: String,
}

/// A journaled side effect whose outcome was never written.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub id: i64,
    pub action: String,
    pub plan_id: Option<i64>,
    /// The intent as written before the side effect (JSON).
    pub intent: String,
}

impl Store {
    /// Write intent before a side effect; fill in the outcome after.
    pub fn journal(
        &self,
        action: &str,
        plan_id: Option<i64>,
        intent: &serde_json::Value,
    ) -> Result<i64> {
        self.conn
            .execute(
                "INSERT INTO journal(action, plan_id, intent, at) VALUES (?1, ?2, ?3, ?4)",
                params![action, plan_id, intent.to_string(), now_unix()],
            )
            .map_err(db("writing the journal"))?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn journal_outcome(&self, id: i64, outcome: &str) -> Result<()> {
        self.conn
            .execute(
                "UPDATE journal SET outcome = ?1 WHERE id = ?2",
                params![outcome, id],
            )
            .map_err(db("writing a journal outcome"))?;
        Ok(())
    }

    /// Journal entries with no outcome: side effects that may have happened while
    /// offrig was not watching. Reconcile reads these on start.
    pub fn unfinished_journal(&self) -> Result<Vec<JournalEntry>> {
        let mut st = self
            .conn
            .prepare(
                "SELECT id, action, plan_id, intent FROM journal WHERE outcome IS NULL ORDER BY id",
            )
            .map_err(db("preparing a journal read"))?;
        st.query_map([], |r| {
            Ok(JournalEntry {
                id: r.get(0)?,
                action: r.get(1)?,
                plan_id: r.get(2)?,
                intent: r.get(3)?,
            })
        })
        .map_err(db("reading the journal"))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db("reading the journal"))
    }

    /// The pod id recorded in the `create_pod` journal outcome for `plan_id`, if any.
    /// Bridges a crash between `create_when_free` and `attach_pod`.
    pub fn journaled_pod_id(&self, plan_id: i64) -> Result<Option<String>> {
        let outcome: Option<String> = self
            .conn
            .query_row(
                "SELECT outcome FROM journal
                 WHERE plan_id = ?1 AND action = 'create_pod' AND outcome LIKE 'created pod %'
                 ORDER BY id DESC LIMIT 1",
                params![plan_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(db("reading a journaled pod id"))?;
        Ok(outcome
            .and_then(|s| {
                s.strip_prefix("created pod ")
                    .map(|id| id.trim().to_string())
            })
            .filter(|id| !id.is_empty()))
    }

    /// Every journal entry recorded for `plan_id` in order: `(action, intent, outcome)`.
    pub fn journal_for_plan(&self, plan_id: i64) -> Result<Vec<(String, String, Option<String>)>> {
        let mut st = self
            .conn
            .prepare("SELECT action, intent, outcome FROM journal WHERE plan_id = ?1 ORDER BY id")
            .map_err(db("preparing a plan journal read"))?;
        st.query_map(params![plan_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(db("reading a plan's journal"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db("reading a plan's journal"))
    }

    /// Most recent unfinished `create_pod` journal entry (`outcome IS NULL`) for `plan_id`.
    pub fn unfinished_create_pod(&self, plan_id: i64) -> Result<Option<JournalEntry>> {
        self.conn
            .query_row(
                "SELECT id, action, plan_id, intent FROM journal
                 WHERE plan_id = ?1 AND action = 'create_pod' AND outcome IS NULL
                 ORDER BY id DESC LIMIT 1",
                params![plan_id],
                |r| {
                    Ok(JournalEntry {
                        id: r.get(0)?,
                        action: r.get(1)?,
                        plan_id: r.get(2)?,
                        intent: r.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(db("reading unfinished create_pod journal"))
    }

    fn map_unresolved_duplicate_rows(
        &self,
        plan_filter: Option<i64>,
    ) -> Result<Vec<UnresolvedDuplicate>> {
        let mut st = match plan_filter {
            Some(_) => self
                .conn
                .prepare(
                    "SELECT id, plan_id, intent, outcome FROM journal
                     WHERE action = 'terminate_duplicate_pod'
                       AND plan_id = ?1
                       AND outcome LIKE 'delete_failed:%'
                     ORDER BY id",
                )
                .map_err(db("preparing unresolved duplicate read"))?,
            None => self
                .conn
                .prepare(
                    "SELECT id, plan_id, intent, outcome FROM journal
                     WHERE action = 'terminate_duplicate_pod'
                       AND outcome LIKE 'delete_failed:%'
                     ORDER BY id",
                )
                .map_err(db("preparing unresolved duplicate read"))?,
        };
        let row_fn = |r: &Row<'_>| -> rusqlite::Result<Option<UnresolvedDuplicate>> {
            let journal_id: i64 = r.get(0)?;
            let plan_id: i64 = r.get(1)?;
            let intent: String = r.get(2)?;
            let outcome: String = r.get(3)?;
            let pod_id = serde_json::from_str::<serde_json::Value>(&intent)
                .ok()
                .and_then(|v| v["pod"].as_str().map(str::to_string))
                .unwrap_or_default();
            if pod_id.is_empty() {
                Ok(None)
            } else {
                Ok(Some(UnresolvedDuplicate {
                    journal_id,
                    plan_id,
                    pod_id,
                    outcome,
                }))
            }
        };
        let rows = match plan_filter {
            Some(pid) => st
                .query_map(params![pid], row_fn)
                .map_err(db("reading unresolved duplicates"))?
                .collect::<rusqlite::Result<Vec<_>>>(),
            None => st
                .query_map([], row_fn)
                .map_err(db("reading unresolved duplicates"))?
                .collect::<rusqlite::Result<Vec<_>>>(),
        }
        .map_err(db("reading unresolved duplicates"))?;
        Ok(rows.into_iter().flatten().collect())
    }

    /// Unresolved duplicate-pod deletes across all plans (`terminate_duplicate_pod`
    /// entries whose `outcome` still starts with `delete_failed:`).
    pub fn unresolved_duplicate_pods(&self) -> Result<Vec<UnresolvedDuplicate>> {
        self.map_unresolved_duplicate_rows(None)
    }

    /// Unresolved duplicate-pod deletes for `plan_id`.
    pub fn unresolved_duplicate_pods_for_plan(
        &self,
        plan_id: i64,
    ) -> Result<Vec<UnresolvedDuplicate>> {
        self.map_unresolved_duplicate_rows(Some(plan_id))
    }

    /// Non-committed plans whose `create_pod` journal entry still has no outcome.
    pub fn plans_with_unfinished_create_after_close(&self) -> Result<Vec<(i64, i64)>> {
        let mut st = self
            .conn
            .prepare(
                "SELECT j.plan_id, j.id FROM journal j
                 JOIN plans p ON p.id = j.plan_id
                 WHERE j.action = 'create_pod' AND j.outcome IS NULL AND p.state != 'committed'
                 ORDER BY j.id",
            )
            .map_err(db("preparing closing creates read"))?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(db("reading closing creates"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db("reading closing creates"))
    }

    /// Non-committed plans whose latest `create_pod` journal outcome is an abandoned
    /// unknown-state record (`abandoned:...unknown...`), meaning a pod created near the
    /// crash may still exist unmarked on RunPod until shut down.
    pub fn closed_plans_with_unknown_create(&self) -> Result<Vec<(Plan, i64, String)>> {
        let mut st = self
            .conn
            .prepare(
                "SELECT j.plan_id, j.id, j.outcome FROM journal j
                 JOIN plans p ON p.id = j.plan_id
                 WHERE j.action = 'create_pod'
                   AND p.state != 'committed'
                   AND j.outcome LIKE 'abandoned:%unknown%'
                   AND j.id = (
                       SELECT MAX(j2.id) FROM journal j2
                       WHERE j2.plan_id = j.plan_id AND j2.action = 'create_pod'
                   )
                 ORDER BY j.id",
            )
            .map_err(db("preparing unknown creates read"))?;
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(db("reading unknown creates"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db("reading unknown creates"))?;
        let mut out = Vec::with_capacity(rows.len());
        for (pid, jid, outcome) in rows {
            if let Some(plan) = self.plan(pid)? {
                out.push((plan, jid, outcome));
            }
        }
        Ok(out)
    }
}
