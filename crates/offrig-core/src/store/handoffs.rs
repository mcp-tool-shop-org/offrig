use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::checks::{Check, Outcome};
use crate::cost::now_unix;
use crate::error::{Error, Result};

use super::{Store, db};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Pending,
    Dispatched,
    Running,
    Complete,
    Failed,
    TimedOut,
    InvalidOutput,
    OwnershipViolation,
    /// The runner finished its turns; the orchestrating agent judges the output.
    Review,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Pending => "pending",
            State::Dispatched => "dispatched",
            State::Running => "running",
            State::Complete => "complete",
            State::Failed => "failed",
            State::TimedOut => "timed_out",
            State::InvalidOutput => "invalid_output",
            State::OwnershipViolation => "ownership_violation",
            State::Review => "review",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "pending" => State::Pending,
            "dispatched" => State::Dispatched,
            "running" => State::Running,
            "complete" => State::Complete,
            "failed" => State::Failed,
            "timed_out" => State::TimedOut,
            "invalid_output" => State::InvalidOutput,
            "ownership_violation" => State::OwnershipViolation,
            "review" => State::Review,
            other => return Err(Error::Refused(format!("unknown handoff state {other:?}"))),
        })
    }

    /// The transition law, mirroring dogfood-swarm's `lib/state-machine.js`.
    pub fn allowed(self) -> &'static [State] {
        use State::*;
        match self {
            Pending => &[Dispatched],
            Dispatched => &[
                Running,
                Complete,
                Failed,
                TimedOut,
                InvalidOutput,
                OwnershipViolation,
            ],
            Running => &[
                Complete,
                Failed,
                TimedOut,
                InvalidOutput,
                OwnershipViolation,
                Review,
            ],
            // Approve, reject, or send back with feedback.
            Review => &[Complete, InvalidOutput, Dispatched],
            Complete => &[],
            Failed | TimedOut => &[Dispatched],
            InvalidOutput | OwnershipViolation => &[],
        }
    }

    /// Blocked states move only by override with a reason; they never auto-retry.
    pub fn blocked(self) -> bool {
        matches!(self, State::InvalidOutput | State::OwnershipViolation)
    }

    pub fn terminal(self) -> bool {
        self == State::Complete
    }

    pub fn in_flight(self) -> bool {
        matches!(self, State::Dispatched | State::Running)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Handoff {
    pub id: i64,
    pub role_id: String,
    pub mission: String,
    pub acceptance: String,
    pub scope: Vec<String>,
    pub depends_on: Vec<i64>,
    pub state: State,
    pub attempts: i64,
    pub branch: Option<String>,
    pub model: Option<String>,
    pub role_hash: Option<String>,
    pub prompt_hash: Option<String>,
    pub result_record: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    /// Deterministic checks the runner evaluates on every turn's output.
    pub checks: Vec<Check>,
    /// The checks cover the acceptance check: passing them completes the handoff
    /// without review.
    pub accept_on_checks: bool,
}

#[derive(Debug, Clone, Default)]
pub struct NewHandoff {
    pub role_id: String,
    pub mission: String,
    /// How to tell it is done: a test command or a checkable statement. Required.
    pub acceptance: String,
    /// Paths the handoff may change. Anything else is an ownership violation.
    pub scope: Vec<String>,
    pub depends_on: Vec<i64>,
    pub checks: Vec<Check>,
    /// Requires `checks`.
    pub accept_on_checks: bool,
}

const HANDOFF_COLS: &str = "id, role_id, mission, acceptance, scope, depends_on, state, attempts, branch, model, role_hash, prompt_hash, result_record, created_at, updated_at, checks, accept_on_checks";

fn handoff_row(r: &Row<'_>) -> rusqlite::Result<Handoff> {
    let scope: String = r.get(4)?;
    let deps: String = r.get(5)?;
    let state: String = r.get(6)?;
    Ok(Handoff {
        id: r.get(0)?,
        role_id: r.get(1)?,
        mission: r.get(2)?,
        acceptance: r.get(3)?,
        scope: serde_json::from_str(&scope).unwrap_or_default(),
        depends_on: serde_json::from_str(&deps).unwrap_or_default(),
        state: State::parse(&state).unwrap_or(State::Failed),
        attempts: r.get(7)?,
        branch: r.get(8)?,
        model: r.get(9)?,
        role_hash: r.get(10)?,
        prompt_hash: r.get(11)?,
        result_record: r.get(12)?,
        created_at: r.get(13)?,
        updated_at: r.get(14)?,
        checks: serde_json::from_str(&r.get::<_, String>(15)?).unwrap_or_default(),
        accept_on_checks: r.get(16)?,
    })
}

/// The one liveness predicate. `status` reports with it and the reaper acts on it,
/// so what is shown as stale and what gets reaped are the same set by construction.
pub fn is_stale(h: &Handoff, now: i64, timeout_secs: i64) -> bool {
    h.state.in_flight() && now - h.updated_at > timeout_secs
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Output {
    pub id: i64,
    pub handoff_id: i64,
    /// 1 is the draft; each revision adds one.
    pub turn: i64,
    pub body: String,
    pub outcomes: Vec<Outcome>,
    pub model: String,
    pub tokens: Option<i64>,
    pub created_at: i64,
}

pub struct NewOutput<'a> {
    pub handoff_id: i64,
    pub turn: i64,
    pub body: &'a str,
    pub outcomes: &'a [Outcome],
    pub model: &'a str,
    pub tokens: Option<i64>,
}

impl Store {
    pub fn add_handoff(&self, h: NewHandoff) -> Result<i64> {
        if h.role_id.trim().is_empty() || h.mission.trim().is_empty() {
            return Err(Error::Refused(
                "a handoff needs a role and a mission".into(),
            ));
        }
        if h.acceptance.trim().is_empty() {
            return Err(Error::Refused(
                "a handoff needs an acceptance check (a test command or a checkable statement); \
                 a role does not make a model correct, the check does"
                    .into(),
            ));
        }
        if h.accept_on_checks && h.checks.is_empty() {
            return Err(Error::Refused(
                "accept_on_checks needs checks: without them nothing can be accepted by code"
                    .into(),
            ));
        }
        for d in &h.depends_on {
            if self.handoff(*d)?.is_none() {
                return Err(Error::Refused(format!(
                    "depends_on names handoff {d}, which does not exist"
                )));
            }
        }
        let now = now_unix();
        self.conn
            .execute(
                "INSERT INTO handoffs(role_id, mission, acceptance, scope, depends_on, created_at, updated_at, checks, accept_on_checks)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?8)",
                params![
                    h.role_id.trim(),
                    h.mission.trim(),
                    h.acceptance.trim(),
                    serde_json::to_string(&h.scope).unwrap_or_else(|_| "[]".into()),
                    serde_json::to_string(&h.depends_on).unwrap_or_else(|_| "[]".into()),
                    now,
                    serde_json::to_string(&h.checks).unwrap_or_else(|_| "[]".into()),
                    h.accept_on_checks
                ],
            )
            .map_err(db("adding a handoff"))?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn handoff(&self, id: i64) -> Result<Option<Handoff>> {
        self.conn
            .query_row(
                &format!("SELECT {HANDOFF_COLS} FROM handoffs WHERE id = ?1"),
                params![id],
                handoff_row,
            )
            .optional()
            .map_err(db("reading a handoff"))
    }

    pub fn handoffs(&self) -> Result<Vec<Handoff>> {
        let mut st = self
            .conn
            .prepare(&format!("SELECT {HANDOFF_COLS} FROM handoffs ORDER BY id"))
            .map_err(db("preparing a handoff list"))?;
        st.query_map([], handoff_row)
            .map_err(db("listing handoffs"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db("listing handoffs"))
    }

    /// Pending handoffs whose dependencies are all complete, in queue order.
    pub fn ready(&self) -> Result<Vec<Handoff>> {
        let all = self.handoffs()?;
        let done = |id: &i64| {
            all.iter()
                .any(|h| h.id == *id && h.state == State::Complete)
        };
        Ok(all
            .iter()
            .filter(|h| h.state == State::Pending && h.depends_on.iter().all(done))
            .cloned()
            .collect())
    }

    /// Move a handoff through the transition law. Blocked states move only with
    /// `override_reason`; every move is logged with its reason.
    pub fn transition(
        &self,
        id: i64,
        to: State,
        reason: &str,
        override_reason: Option<&str>,
    ) -> Result<Handoff> {
        let h = self
            .handoff(id)?
            .ok_or_else(|| Error::Refused(format!("no handoff {id}")))?;
        let from = h.state;
        let lawful = from.allowed().contains(&to);
        let overridden = override_reason.is_some_and(|r| !r.trim().is_empty());
        if !lawful && !(from.blocked() && overridden) {
            let hint = if from.blocked() {
                " (blocked: pass an override reason to move it)".to_string()
            } else if from.terminal() {
                " (complete is terminal)".to_string()
            } else {
                format!(
                    " (allowed: {})",
                    from.allowed()
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            return Err(Error::Transition {
                id,
                from: from.as_str().into(),
                to: to.as_str().into(),
                hint,
            });
        }
        let why = if overridden && !lawful {
            format!("OVERRIDE: {}", override_reason.unwrap_or_default().trim())
        } else {
            reason.trim().to_string()
        };
        if why.is_empty() {
            return Err(Error::Refused("a transition needs a reason".into()));
        }
        let now = now_unix();
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(db("starting a transition"))?;
        let bump = i64::from(to == State::Dispatched);
        tx.execute(
            "UPDATE handoffs SET state = ?1, updated_at = ?2, attempts = attempts + ?3 WHERE id = ?4",
            params![to.as_str(), now, bump, id],
        )
        .map_err(db("updating a handoff"))?;
        tx.execute(
            "INSERT INTO handoff_events(handoff_id, from_state, to_state, reason, override, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                id,
                from.as_str(),
                to.as_str(),
                why,
                overridden && !lawful,
                now
            ],
        )
        .map_err(db("logging a transition"))?;
        tx.commit().map_err(db("committing a transition"))?;
        self.handoff(id)?
            .ok_or_else(|| Error::Refused("handoff vanished after transition".into()))
    }

    /// Record that an in-flight handoff is alive (its runner reported progress).
    pub fn heartbeat(&self, id: i64) -> Result<()> {
        self.conn
            .execute(
                "UPDATE handoffs SET updated_at = ?1 WHERE id = ?2 AND state IN ('dispatched','running')",
                params![now_unix(), id],
            )
            .map_err(db("recording a heartbeat"))?;
        Ok(())
    }

    pub fn set_run_details(
        &self,
        id: i64,
        model: &str,
        role_hash: &str,
        prompt_hash: &str,
    ) -> Result<()> {
        self.conn
            .execute(
                "UPDATE handoffs SET model = ?1, role_hash = ?2, prompt_hash = ?3 WHERE id = ?4",
                params![model, role_hash, prompt_hash, id],
            )
            .map_err(db("recording run details"))?;
        Ok(())
    }

    /// Time out every stale in-flight handoff, using `is_stale`. Returns their ids.
    pub fn reap_stale(&self, now: i64, timeout_secs: i64) -> Result<Vec<i64>> {
        let stale: Vec<i64> = self
            .handoffs()?
            .into_iter()
            .filter(|h| is_stale(h, now, timeout_secs))
            .map(|h| h.id)
            .collect();
        for id in &stale {
            self.transition(
                *id,
                State::TimedOut,
                &format!("no progress for over {timeout_secs}s"),
                None,
            )?;
        }
        Ok(stale)
    }

    /// Store one turn's output with its check outcomes. Returns the output id.
    pub fn add_output(&self, o: NewOutput<'_>) -> Result<i64> {
        self.conn
            .execute(
                "INSERT INTO outputs(handoff_id, turn, body, outcomes, model, tokens, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    o.handoff_id,
                    o.turn,
                    o.body,
                    serde_json::to_string(o.outcomes).unwrap_or_else(|_| "[]".into()),
                    o.model,
                    o.tokens,
                    now_unix()
                ],
            )
            .map_err(db("storing an output"))?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Every stored turn of a handoff, oldest first.
    pub fn outputs(&self, handoff_id: i64) -> Result<Vec<Output>> {
        let mut st = self
            .conn
            .prepare(
                "SELECT id, handoff_id, turn, body, outcomes, model, tokens, created_at
                 FROM outputs WHERE handoff_id = ?1 ORDER BY id",
            )
            .map_err(db("preparing an output read"))?;
        st.query_map(params![handoff_id], |r| {
            Ok(Output {
                id: r.get(0)?,
                handoff_id: r.get(1)?,
                turn: r.get(2)?,
                body: r.get(3)?,
                outcomes: serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_default(),
                model: r.get(5)?,
                tokens: r.get(6)?,
                created_at: r.get(7)?,
            })
        })
        .map_err(db("reading outputs"))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db("reading outputs"))
    }

    /// The latest output of a handoff: its result once it is complete or in review.
    pub fn latest_output(&self, handoff_id: i64) -> Result<Option<Output>> {
        Ok(self.outputs(handoff_id)?.pop())
    }

    pub fn events(&self, handoff_id: i64) -> Result<Vec<(String, String, String, bool)>> {
        let mut st = self
            .conn
            .prepare("SELECT from_state, to_state, reason, override FROM handoff_events WHERE handoff_id = ?1 ORDER BY id")
            .map_err(db("preparing an event read"))?;
        st.query_map(params![handoff_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .map_err(db("reading events"))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db("reading events"))
    }
}
