use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::account::AccountGuard;
use crate::cost::now_unix;
use crate::error::{Error, Result};

use super::budget::{Budget, Provider};
use super::{Store, db};

/// Outcome of atomically claiming or starting a launch in [`Store::begin_launch_with_account`].
#[derive(Debug, Clone)]
pub struct LaunchClaim {
    pub plan: Plan,
    pub job_id: i64,
    pub newly_committed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub id: i64,
    pub profile: String,
    pub gpu_count: u32,
    pub gpu_types: Vec<String>,
    pub max_hours: f64,
    pub max_price_hr: f64,
    pub worst_case: f64,
    pub state: String,
    pub pod_id: Option<String>,
    pub created_at: i64,
    pub note: Option<String>,
    /// When the worst case was committed (the plan's clock starts here).
    pub committed_at: Option<i64>,
    /// When the pod was created.
    pub started_at: Option<i64>,
}

impl Plan {
    /// The moment the plan's time is up: committed + max_hours. The watchdog
    /// terminates the pod at this time whether or not any agent is still around.
    pub fn deadline(&self) -> Option<i64> {
        self.committed_at
            .map(|t| t + (self.max_hours * 3600.0).round() as i64)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewPlan {
    pub profile: String,
    pub gpu_count: u32,
    pub gpu_types: Vec<String>,
    pub max_hours: f64,
    pub max_price_hr: f64,
    pub note: Option<String>,
}

/// Worst-case RunPod spend for a planned session: `max_price_hr` over `max_hours` plus
/// [`crate::spec::SELF_STOP_MARGIN_SECS`] and [`crate::spec::SELF_STOP_MAX_RETRY_SECS`]
/// (until the armed on-pod backstop finishes firing), rounded up to cents.
pub fn plan_worst_case(max_price_hr: f64, max_hours: f64) -> f64 {
    let tail_secs = crate::spec::SELF_STOP_MARGIN_SECS + crate::spec::SELF_STOP_MAX_RETRY_SECS;
    let hours = max_hours + tail_secs as f64 / 3600.0;
    (max_price_hr * hours * 100.0).ceil() / 100.0
}

impl Store {
    /// A plan prices the worst case (`max_price_hr` over `max_hours` plus the on-pod
    /// self-stop margin) and is refused if that would exceed what the budget has left.
    /// Planning spends nothing.
    pub fn create_plan(&self, p: NewPlan) -> Result<Plan> {
        if !(p.max_hours > 0.0 && p.max_hours.is_finite()) {
            return Err(Error::Refused("max_hours must be a positive number".into()));
        }
        if !(p.max_price_hr > 0.0 && p.max_price_hr.is_finite()) {
            return Err(Error::Refused(
                "max_price_hr must be positive; read it from offrig_offers".into(),
            ));
        }
        let worst = plan_worst_case(p.max_price_hr, p.max_hours);
        if let Some(r) = self.refusal(Provider::RunPod, worst)? {
            return Err(Error::Budget(format!(
                "worst case ${worst:.2} ({}h + {}s margin at ${:.2}/hr) exceeds the ${:.2} left of the ${:.2} budget ({}); \
                 shorten max_hours, pick a cheaper profile, or raise that cap",
                p.max_hours,
                crate::spec::SELF_STOP_MARGIN_SECS + crate::spec::SELF_STOP_MAX_RETRY_SECS,
                p.max_price_hr,
                r.remaining,
                r.cap,
                r.scope
            )));
        }
        self.conn
            .execute(
                "INSERT INTO plans(profile, gpu_count, gpu_types, max_hours, max_price_hr, worst_case, created_at, note)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    p.profile,
                    p.gpu_count,
                    serde_json::to_string(&p.gpu_types).unwrap_or_else(|_| "[]".into()),
                    p.max_hours,
                    p.max_price_hr,
                    worst,
                    now_unix(),
                    p.note
                ],
            )
            .map_err(db("saving a plan"))?;
        let id = self.conn.last_insert_rowid();
        self.plan(id)?
            .ok_or_else(|| Error::Refused("plan vanished after insert".into()))
    }

    pub fn plan(&self, id: i64) -> Result<Option<Plan>> {
        self.conn
            .query_row(
                "SELECT id, profile, gpu_count, gpu_types, max_hours, max_price_hr, worst_case, state, pod_id, created_at, note,
                        committed_at, started_at
                 FROM plans WHERE id = ?1",
                params![id],
                |r| {
                    let types: String = r.get(3)?;
                    Ok(Plan {
                        id: r.get(0)?,
                        profile: r.get(1)?,
                        gpu_count: r.get(2)?,
                        gpu_types: serde_json::from_str(&types).unwrap_or_default(),
                        max_hours: r.get(4)?,
                        max_price_hr: r.get(5)?,
                        worst_case: r.get(6)?,
                        state: r.get(7)?,
                        pod_id: r.get(8)?,
                        created_at: r.get(9)?,
                        note: r.get(10)?,
                        committed_at: r.get(11)?,
                        started_at: r.get(12)?,
                    })
                },
            )
            .optional()
            .map_err(db("reading a plan"))
    }

    /// Commit a plan's worst case against the budget, immediately before renting.
    /// Re-checks the budget, because other plans may have committed since.
    /// Idempotent: committing a committed plan returns it unchanged.
    pub fn commit_plan(&self, id: i64) -> Result<Plan> {
        self.commit_plan_checked(id, None)
    }

    /// As [`Store::commit_plan`], and after the per-project checks the commitment must
    /// also fit the RunPod account (see [`AccountGuard`]). The balance is read before this
    /// call, so no network I/O happens while the account lock or the write lock is held.
    pub fn commit_plan_with_account(&self, id: i64, account: &AccountGuard) -> Result<Plan> {
        self.commit_plan_checked(id, Some(account))
    }

    fn commit_plan_checked(&self, id: i64, account: Option<&AccountGuard>) -> Result<Plan> {
        let plan = self
            .plan(id)?
            .ok_or_else(|| Error::Refused(format!("no plan {id}; make one with offrig_plan")))?;
        match plan.state.as_str() {
            "committed" => return Ok(plan),
            "planned" => {}
            s => return Err(Error::Refused(format!("plan {id} is {s}; make a new plan"))),
        }
        // With an account guard, the account lock is taken first and the other projects
        // are read under it, so two projects cannot both pass on the same balance.
        let held = match account {
            Some(a) => a.enter(Provider::RunPod)?,
            None => None,
        };
        // The check and the commit run under one write lock (`BEGIN IMMEDIATE`), as for
        // completions, so a plan and a completion committed at once from two processes
        // cannot both pass the shared overall ceiling.
        self.with_immediate_tx("a plan commit", || {
            let worst = plan
                .worst_case
                .max(plan_worst_case(plan.max_price_hr, plan.max_hours));
            if let Some(r) = self.refusal(Provider::RunPod, worst)? {
                return Err(Error::Refused(format!(
                    "plan {id} needs ${worst:.2} but only ${:.2} of the budget is left under the {}",
                    r.remaining, r.scope
                )));
            }
            if let Some(h) = &held {
                h.check(worst, self.budget_for(Provider::RunPod)?.committed, "plan")?;
            }
            self.conn
                .execute(
                    "INSERT INTO ledger(plan_id, kind, amount, at, note) VALUES (?1, 'commit', ?2, ?3, 'worst case')",
                    params![id, worst, now_unix()],
                )
                .map_err(db("writing a commit"))?;
            self.conn
                .execute(
                    "UPDATE plans SET state = 'committed', committed_at = ?2, worst_case = ?3 WHERE id = ?1",
                    params![id, now_unix(), worst],
                )
                .map_err(db("marking the plan committed"))?;
            Ok(())
        })?;
        self.plan(id)?
            .ok_or_else(|| Error::Refused("plan vanished after commit".into()))
    }

    /// Record the pod a plan rented and when, so cost and the deadline can be
    /// computed later by anyone (the side-car, the watchdog, a restarted session).
    /// Attaches only when the plan is `committed` and either holds no pod or already
    /// holds `pod_id`. Any state/pod conflict is journaled as `attach_pod_conflict`
    /// and returns a named `Error::Refused` without overwriting `pod_id`.
    pub fn attach_pod(&self, plan_id: i64, pod_id: &str) -> Result<()> {
        enum Conflict {
            PlanNotCommitted { state: String },
            PodAlreadyAttached { kept: String },
        }
        let conflict = self.with_immediate_tx("a pod attach", || -> Result<Option<Conflict>> {
            let changed = self
                .conn
                .execute(
                    "UPDATE plans SET pod_id = ?1, started_at = COALESCE(started_at, ?3)
                     WHERE id = ?2 AND state = 'committed' AND (pod_id IS NULL OR pod_id = ?1)",
                    params![pod_id, plan_id, now_unix()],
                )
                .map_err(db("attaching a pod to a plan"))?;
            if changed > 0 {
                return Ok(None);
            }
            let existing: Option<(String, Option<String>)> = self
                .conn
                .query_row(
                    "SELECT state, pod_id FROM plans WHERE id = ?1",
                    params![plan_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(db("checking existing pod on plan"))?;
            match existing {
                None => Err(Error::Refused(format!(
                    "attach_pod_conflict(no_such_plan): no plan {plan_id}"
                ))),
                Some((state, kept)) if state != "committed" => {
                    let intent = serde_json::json!({
                        "conflict": "plan_not_committed",
                        "plan_state": state,
                        "kept_pod": kept,
                        "rejected_pod": pod_id,
                    });
                    self.conn
                        .execute(
                            "INSERT INTO journal(action, plan_id, intent, outcome, at)
                             VALUES ('attach_pod_conflict', ?1, ?2, ?3, ?4)",
                            params![
                                plan_id,
                                intent.to_string(),
                                format!(
                                    "refused to attach {pod_id}: plan is {state}, not committed"
                                ),
                                now_unix()
                            ],
                        )
                        .map_err(db("journaling attach_pod state conflict"))?;
                    Ok(Some(Conflict::PlanNotCommitted { state }))
                }
                Some((_state, Some(other))) if other != pod_id => {
                    let intent = serde_json::json!({
                        "conflict": "pod_already_attached",
                        "kept_pod": other,
                        "rejected_pod": pod_id,
                    });
                    self.conn
                        .execute(
                            "INSERT INTO journal(action, plan_id, intent, outcome, at)
                             VALUES ('attach_pod_conflict', ?1, ?2, ?3, ?4)",
                            params![
                                plan_id,
                                intent.to_string(),
                                format!("refused to replace {other} with {pod_id}"),
                                now_unix()
                            ],
                        )
                        .map_err(db("journaling attach_pod conflict"))?;
                    Ok(Some(Conflict::PodAlreadyAttached { kept: other }))
                }
                _ => Ok(None),
            }
        })?;
        match conflict {
            None => Ok(()),
            Some(Conflict::PlanNotCommitted { state }) => Err(Error::Refused(format!(
                "attach_pod_conflict(plan_not_committed): plan {plan_id} is {state}, not committed; refusing to attach pod {pod_id}"
            ))),
            Some(Conflict::PodAlreadyAttached { kept }) => Err(Error::Refused(format!(
                "attach_pod_conflict(pod_already_attached): plan {plan_id} already holds pod {kept}; refusing to replace it with {pod_id}"
            ))),
        }
    }

    /// Atomically verify plan state/relaunch eligibility, commit (if still `planned`),
    /// and create the `launch` job row with `(pid, pid_started_at, heartbeat_at)` in
    /// one `BEGIN IMMEDIATE` transaction so two side-cars launching the same `planned`
    /// plan cannot both pass before the relaunch guard sees the first launch.
    pub fn begin_launch_with_account<F>(
        &self,
        id: i64,
        account: Option<&AccountGuard>,
        pid: u32,
        pid_started_at: Option<&str>,
        now: i64,
        precheck: F,
    ) -> Result<LaunchClaim>
    where
        F: FnOnce(&Store, &Plan, bool) -> Result<()>,
    {
        let held = match account {
            Some(a) => a.enter(Provider::RunPod)?,
            None => None,
        };
        self.with_immediate_tx("a launch transaction", || {
            let current = self
                .plan(id)?
                .ok_or_else(|| Error::Refused(format!("no plan {id}")))?;
            if let Some(existing_pod) = current.pod_id.as_deref() {
                return Err(Error::Refused(format!(
                    "plan {id} already holds pod {existing_pod}"
                )));
            }
            match current.state.as_str() {
                "planned" => {
                    precheck(self, &current, false)?;
                    let worst = current
                        .worst_case
                        .max(plan_worst_case(current.max_price_hr, current.max_hours));
                    if let Some(r) = self.refusal(Provider::RunPod, worst)? {
                        return Err(Error::Budget(format!(
                            "plan {id} needs ${worst:.2} but only ${:.2} of the budget is left under the {}",
                            r.remaining, r.scope
                        )));
                    }
                    if let Some(h) = &held {
                        h.check(worst, self.budget_for(Provider::RunPod)?.committed, "plan")?;
                    }
                    self.conn
                        .execute(
                            "INSERT INTO ledger(plan_id, kind, amount, at, note) VALUES (?1, 'commit', ?2, ?3, 'worst case')",
                            params![id, worst, now],
                        )
                        .map_err(db("writing a commit"))?;
                    let updated = self
                        .conn
                        .execute(
                            "UPDATE plans SET state = 'committed', committed_at = ?2, worst_case = ?3 WHERE id = ?1 AND state = 'planned'",
                            params![id, now, worst],
                        )
                        .map_err(db("marking the plan committed"))?;
                    if updated != 1 {
                        return Err(Error::Refused(format!(
                            "plan {id} changed state while committing"
                        )));
                    }
                    let plan = self
                        .plan(id)?
                        .ok_or_else(|| Error::Refused("plan vanished after commit".into()))?;
                    let job_id = self.create_launch_job(id, pid, pid_started_at, now)?;
                    Ok(LaunchClaim {
                        plan,
                        job_id,
                        newly_committed: true,
                    })
                }
                "committed" => {
                    precheck(self, &current, true)?;
                    let job_id = self.create_launch_job(id, pid, pid_started_at, now)?;
                    Ok(LaunchClaim {
                        plan: current,
                        job_id,
                        newly_committed: false,
                    })
                }
                state => Err(Error::Refused(format!(
                    "plan {id} is {state}; make a new plan"
                ))),
            }
        })
    }

    /// Committed plans: the ones that may be renting right now.
    pub fn open_plans(&self) -> Result<Vec<Plan>> {
        let ids: Vec<i64> = {
            let mut st = self
                .conn
                .prepare("SELECT id FROM plans WHERE state = 'committed' ORDER BY id")
                .map_err(db("preparing an open-plan read"))?;
            st.query_map([], |r| r.get(0))
                .map_err(db("reading open plans"))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(db("reading open plans"))?
        };
        ids.into_iter()
            .filter_map(|id| self.plan(id).transpose())
            .collect()
    }

    /// Close a plan with its actual spend: release the whole commit, record actual.
    pub fn close_plan(&self, id: i64, actual: f64) -> Result<Budget> {
        let plan = self
            .plan(id)?
            .ok_or_else(|| Error::Refused(format!("no plan {id}")))?;
        if plan.state == "closed" || plan.state == "cancelled" {
            return self.budget();
        }
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(db("starting a plan close"))?;
        let now = now_unix();
        if plan.state == "committed" {
            tx.execute(
                "INSERT INTO ledger(plan_id, kind, amount, at, note) VALUES (?1, 'release', ?2, ?3, 'plan closed')",
                params![id, plan.worst_case, now],
            )
            .map_err(db("writing a release"))?;
        }
        tx.execute(
            "INSERT INTO ledger(plan_id, kind, amount, at, note) VALUES (?1, 'actual', ?2, ?3, 'measured')",
            params![id, actual.max(0.0), now],
        )
        .map_err(db("writing actual spend"))?;
        let state = if plan.state == "committed" {
            "closed"
        } else {
            "cancelled"
        };
        tx.execute(
            "UPDATE plans SET state = ?1 WHERE id = ?2",
            params![state, id],
        )
        .map_err(db("closing the plan"))?;
        tx.commit().map_err(db("committing a plan close"))?;
        self.budget()
    }
}
