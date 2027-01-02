use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::account::AccountGuard;
use crate::cost::now_unix;
use crate::error::{Error, Result};

use super::budget::{Budget, Provider};
use super::{Store, db};

/// One OpenRouter completion: its worst case committed against the budget before the
/// call, its real charge recorded after (see docs/sidecar-design.md, "The OpenRouter lane").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Completion {
    pub id: i64,
    pub model: String,
    pub lane: String,
    pub input_bound: u64,
    pub max_tokens: u64,
    /// The priced rates, $ per million tokens.
    pub price_in_m: f64,
    pub price_out_m: f64,
    pub worst_case: f64,
    /// `committed` (the worst case is held), `done` or `failed`.
    pub state: String,
    pub generation_id: Option<String>,
    pub provider: Option<String>,
    pub cost: Option<f64>,
    /// Where the charge came from: `usage` (the stream), `generation` (asked after a
    /// failure) or `none` (no generation started, nothing charged).
    pub cost_source: Option<String>,
    pub tokens_in: Option<u64>,
    pub tokens_out: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub out_path: Option<String>,
    pub error: Option<String>,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewCompletion {
    pub model: String,
    pub lane: String,
    pub input_bound: u64,
    pub max_tokens: u64,
    pub price_in_m: f64,
    pub price_out_m: f64,
    pub worst_case: f64,
}

/// How a completion ended. `cost` is the real charge; `None` keeps the commitment held
/// (the charge could not be read yet) and the completion stays `committed`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CompletionEnd {
    pub failed: bool,
    pub cost: Option<f64>,
    pub cost_source: Option<String>,
    pub provider: Option<String>,
    pub tokens_in: Option<u64>,
    pub tokens_out: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub out_path: Option<String>,
    pub error: Option<String>,
}

const COMPLETION_COLS: &str = "id, model, lane, input_bound, max_tokens, price_in_m, price_out_m, worst_case, \
     state, generation_id, provider, cost, cost_source, tokens_in, tokens_out, reasoning_tokens, out_path, error, \
     created_at, finished_at";

fn completion_row(r: &Row<'_>) -> rusqlite::Result<Completion> {
    let u = |v: Option<i64>| v.map(|n| n.max(0) as u64);
    Ok(Completion {
        id: r.get(0)?,
        model: r.get(1)?,
        lane: r.get(2)?,
        input_bound: r.get::<_, i64>(3)?.max(0) as u64,
        max_tokens: r.get::<_, i64>(4)?.max(0) as u64,
        price_in_m: r.get(5)?,
        price_out_m: r.get(6)?,
        worst_case: r.get(7)?,
        state: r.get(8)?,
        generation_id: r.get(9)?,
        provider: r.get(10)?,
        cost: r.get(11)?,
        cost_source: r.get(12)?,
        tokens_in: u(r.get(13)?),
        tokens_out: u(r.get(14)?),
        reasoning_tokens: u(r.get(15)?),
        out_path: r.get(16)?,
        error: r.get(17)?,
        created_at: r.get(18)?,
        finished_at: r.get(19)?,
    })
}

impl Store {
    /// Commit a completion's worst case against the budget, refused when it exceeds what
    /// is left. The check and the commit run under one write lock (`BEGIN IMMEDIATE`), so
    /// two side-cars sharing this file cannot both commit past the cap.
    pub fn commit_completion(&self, c: NewCompletion) -> Result<Completion> {
        self.commit_completion_checked(c, None)
    }

    /// As [`Store::commit_completion`], and the worst case must also fit the OpenRouter
    /// account (see [`AccountGuard`]).
    pub fn commit_completion_with_account(
        &self,
        c: NewCompletion,
        account: &AccountGuard,
    ) -> Result<Completion> {
        self.commit_completion_checked(c, Some(account))
    }

    fn commit_completion_checked(
        &self,
        c: NewCompletion,
        account: Option<&AccountGuard>,
    ) -> Result<Completion> {
        if !(c.worst_case.is_finite() && c.worst_case >= 0.0) {
            return Err(Error::Refused(format!(
                "worst case {} must be a non-negative amount",
                c.worst_case
            )));
        }
        let held = match account {
            Some(a) => a.enter(Provider::OpenRouter)?,
            None => None,
        };
        let id = self.with_immediate_tx("a completion commit", || {
            self.commit_completion_locked(&c, held.as_ref())
        })?;
        self.completion(id)?
            .ok_or_else(|| Error::Refused("completion vanished after commit".into()))
    }

    fn commit_completion_locked(
        &self,
        c: &NewCompletion,
        held: Option<&crate::account::Held>,
    ) -> Result<i64> {
        if let Some(r) = self.refusal(Provider::OpenRouter, c.worst_case)? {
            return Err(Error::Budget(format!(
                "worst case ${:.2} (at most {} tokens in and {} out, at ${}/M in and ${}/M out) \
                 exceeds the ${:.2} left of the ${:.2} budget ({}); lower max_tokens or ask Mike to raise that cap",
                c.worst_case,
                c.input_bound,
                c.max_tokens,
                c.price_in_m,
                c.price_out_m,
                r.remaining,
                r.cap,
                r.scope
            )));
        }
        if let Some(h) = held {
            h.check(
                c.worst_case,
                self.budget_for(Provider::OpenRouter)?.committed,
                "completion",
            )?;
        }
        let now = now_unix();
        self.conn
            .execute(
                "INSERT INTO completions(model, lane, input_bound, max_tokens, price_in_m, price_out_m, worst_case, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    c.model,
                    c.lane,
                    c.input_bound as i64,
                    c.max_tokens as i64,
                    c.price_in_m,
                    c.price_out_m,
                    c.worst_case,
                    now
                ],
            )
            .map_err(db("saving a completion"))?;
        let id = self.conn.last_insert_rowid();
        self.conn
            .execute(
                "INSERT INTO ledger(completion_id, kind, amount, at, note) VALUES (?1, 'commit', ?2, ?3, 'worst case')",
                params![id, c.worst_case, now],
            )
            .map_err(db("writing a completion commit"))?;
        Ok(id)
    }

    /// Note the generation id as soon as the stream names it, so the charge can be looked
    /// up later even if this process dies mid-stream.
    pub fn set_completion_generation(&self, id: i64, generation_id: &str) -> Result<()> {
        self.conn
            .execute(
                "UPDATE completions SET generation_id = ?1 WHERE id = ?2",
                params![generation_id, id],
            )
            .map_err(db("recording a generation id"))?;
        Ok(())
    }

    /// End a completion. With a known cost: release the whole commitment and record the
    /// cost as actual spend, like `close_plan`. Without one: record what is known and keep
    /// the commitment held. A closed completion is left as it is.
    pub fn close_completion(&self, id: i64, end: CompletionEnd) -> Result<Budget> {
        let c = self
            .completion(id)?
            .ok_or_else(|| Error::Refused(format!("no completion {id}")))?;
        if c.state != "committed" {
            return self.budget();
        }
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(db("starting a completion close"))?;
        let now = now_unix();
        let state = match (end.cost, end.failed) {
            (None, _) => "committed",
            (Some(_), true) => "failed",
            (Some(_), false) => "done",
        };
        if let Some(cost) = end.cost {
            tx.execute(
                "INSERT INTO ledger(completion_id, kind, amount, at, note) VALUES (?1, 'release', ?2, ?3, 'completion ended')",
                params![id, c.worst_case, now],
            )
            .map_err(db("writing a completion release"))?;
            tx.execute(
                "INSERT INTO ledger(completion_id, kind, amount, at, note) VALUES (?1, 'actual', ?2, ?3, ?4)",
                params![
                    id,
                    cost.max(0.0),
                    now,
                    end.cost_source.as_deref().unwrap_or("measured")
                ],
            )
            .map_err(db("writing a completion's charge"))?;
        }
        tx.execute(
            "UPDATE completions SET state = ?2, cost = ?3, cost_source = COALESCE(?4, cost_source),
                    provider = COALESCE(?5, provider), tokens_in = COALESCE(?6, tokens_in),
                    tokens_out = COALESCE(?7, tokens_out), reasoning_tokens = COALESCE(?8, reasoning_tokens),
                    out_path = COALESCE(?9, out_path), error = COALESCE(?10, error),
                    finished_at = CASE WHEN ?3 IS NULL THEN finished_at ELSE ?11 END
             WHERE id = ?1",
            params![
                id,
                state,
                end.cost,
                end.cost_source,
                end.provider,
                end.tokens_in.map(|v| v as i64),
                end.tokens_out.map(|v| v as i64),
                end.reasoning_tokens.map(|v| v as i64),
                end.out_path,
                end.error,
                now
            ],
        )
        .map_err(db("closing a completion"))?;
        tx.commit().map_err(db("committing a completion close"))?;
        self.budget()
    }

    pub fn completion(&self, id: i64) -> Result<Option<Completion>> {
        self.conn
            .query_row(
                &format!("SELECT {COMPLETION_COLS} FROM completions WHERE id = ?1"),
                params![id],
                completion_row,
            )
            .optional()
            .map_err(db("reading a completion"))
    }

    /// Completions whose worst case is still held: in flight, or ended with a charge
    /// that could not be read yet.
    pub fn open_completions(&self) -> Result<Vec<Completion>> {
        self.completions_where("state = 'committed' ORDER BY id", 1000)
    }

    /// The most recent completions, newest first.
    pub fn recent_completions(&self, n: usize) -> Result<Vec<Completion>> {
        self.completions_where("1 ORDER BY id DESC", n)
    }

    fn completions_where(&self, clause: &str, n: usize) -> Result<Vec<Completion>> {
        let mut st = self
            .conn
            .prepare(&format!(
                "SELECT {COMPLETION_COLS} FROM completions WHERE {clause} LIMIT {n}"
            ))
            .map_err(db("preparing a completion read"))?;
        st.query_map([], completion_row)
            .map_err(db("reading completions"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db("reading completions"))
    }
}
