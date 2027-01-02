use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::cost::now_unix;
use crate::error::Result;

use super::{Store, db};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: i64,
    pub plan_id: i64,
    pub kind: String,
    pub state: String,
    pub progress: serde_json::Value,
    pub error: Option<String>,
    pub started_at: i64,
    pub updated_at: i64,
}

impl Store {
    pub fn create_job(&self, plan_id: i64, kind: &str) -> Result<i64> {
        let now = now_unix();
        self.conn
            .execute(
                "INSERT INTO jobs(plan_id, kind, state, started_at, updated_at) VALUES (?1, ?2, 'running', ?3, ?3)",
                params![plan_id, kind, now],
            )
            .map_err(db("creating a job"))?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Create a launch job row pre-populated with the launching process `pid`,
    /// optional OS start-time token `pid_started_at`, and initial `heartbeat_at`.
    pub fn create_launch_job(
        &self,
        plan_id: i64,
        pid: u32,
        pid_started_at: Option<&str>,
        now: i64,
    ) -> Result<i64> {
        let progress = serde_json::json!({
            "step": "starting",
            "pid": pid,
            "pid_started_at": pid_started_at,
            "heartbeat_at": now,
        });
        self.conn
            .execute(
                "INSERT INTO jobs(plan_id, kind, state, progress, started_at, updated_at)
                 VALUES (?1, 'launch', 'running', ?2, ?3, ?3)",
                params![plan_id, progress.to_string(), now],
            )
            .map_err(db("creating a launch job"))?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn update_job(
        &self,
        id: i64,
        state: &str,
        progress: &serde_json::Value,
        error: Option<&str>,
    ) -> Result<()> {
        self.conn
            .execute(
                "UPDATE jobs SET state = ?1, progress = ?2, error = ?3, updated_at = ?4 WHERE id = ?5",
                params![state, progress.to_string(), error, now_unix(), id],
            )
            .map_err(db("updating a job"))?;
        Ok(())
    }

    fn job_row(r: &Row<'_>) -> rusqlite::Result<Job> {
        let progress: String = r.get(4)?;
        Ok(Job {
            id: r.get(0)?,
            plan_id: r.get(1)?,
            kind: r.get(2)?,
            state: r.get(3)?,
            progress: serde_json::from_str(&progress).unwrap_or(serde_json::Value::Null),
            error: r.get(5)?,
            started_at: r.get(6)?,
            updated_at: r.get(7)?,
        })
    }

    pub fn job(&self, id: i64) -> Result<Option<Job>> {
        self.conn
            .query_row(
                "SELECT id, plan_id, kind, state, progress, error, started_at, updated_at FROM jobs WHERE id = ?1",
                params![id],
                Self::job_row,
            )
            .optional()
            .map_err(db("reading a job"))
    }

    /// The newest job for a plan: how a retried launch finds the one already running.
    pub fn job_for_plan(&self, plan_id: i64, kind: &str) -> Result<Option<Job>> {
        self.conn
            .query_row(
                "SELECT id, plan_id, kind, state, progress, error, started_at, updated_at
                 FROM jobs WHERE plan_id = ?1 AND kind = ?2 ORDER BY id DESC LIMIT 1",
                params![plan_id, kind],
                Self::job_row,
            )
            .optional()
            .map_err(db("reading a plan's job"))
    }
}
