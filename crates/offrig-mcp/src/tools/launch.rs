//! `offrig_launch`, `offrig_run`, `offrig_job`, and `offrig_shutdown` tool implementations,
//! plus watchdog startup rollback and job snapshot assembly.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, PoisonError};

use offrig_core::account;
use offrig_core::balances;
use offrig_core::cost;
use offrig_core::error::chain;
use offrig_core::runpod::RunPod;
use offrig_core::session::Session;
use offrig_core::store::{self, State, Store};
use offrig_core::watchdog;
use rmcp::model::CallToolResult;
use serde_json::{Value, json};

use crate::Sidecar;
use crate::ops;
use crate::persist;
use crate::process::{spawn_runner, spawn_watchdog};
use crate::runner;
use crate::tools::args::{JobArgs, LaunchArgs, RunArgs, ShutdownArgs};
use crate::tools::{
    WATCHDOG_STALE_SECS, budget_json, fail, fail_err, fail_internal, ok, round2, when,
};

/// Start the plan's watchdog, or fail loudly: record the failure in the store, mark the
/// launch job failed, and release the plan's commitment if this launch just committed it.
/// Any SQLite persistence errors during rollback are logged and appended to the returned
/// error string so they are never silently dropped.
pub(crate) fn start_watchdog_or_rollback(
    store: &Store,
    plan_id: i64,
    job_id: i64,
    newly_committed: bool,
    spawn: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if let Err(e) = spawn() {
        let mut rollback_warnings = Vec::new();
        if let Err(rec_err) = watchdog::record_error(store, plan_id, &e) {
            persist::record_error(
                &mut rollback_warnings,
                &format!("recording watchdog failure for plan {plan_id}"),
                &rec_err,
            );
        }
        if let Err(job_err) =
            store.update_job(job_id, "failed", &json!({"step": "stopped"}), Some(&e))
        {
            persist::record_error(
                &mut rollback_warnings,
                &format!("marking launch job {job_id} failed"),
                &job_err,
            );
        }
        if newly_committed && let Err(close_err) = store.close_plan(plan_id, 0.0) {
            persist::record_error(
                &mut rollback_warnings,
                &format!("closing plan {plan_id} during rollback"),
                &close_err,
            );
        }
        if rollback_warnings.is_empty() {
            return Err(e);
        }
        return Err(format!(
            "{e}; rollback persistence errors: {}",
            rollback_warnings.join("; ")
        ));
    }
    Ok(())
}

impl Sidecar {
    /// The answer to an `offrig_job` call that named no job. A `job_id` is not a
    /// `plan_id` (the two only match by luck), so say which plan and job the number
    /// could have been, and what to call instead (issue #25).
    pub(crate) async fn no_such_job(&self, a: &JobArgs) -> CallToolResult {
        let (msg, next) = match (a.job_id, a.plan_id) {
            (Some(j), _) => {
                let plan = self
                    .with_store(move |s| Ok((s.plan(j)?, s.job_for_plan(j, "launch")?)))
                    .await;
                match plan {
                    Ok((Some(p), Some(job))) => (
                        format!(
                            "no such job {j}: job_id is not plan_id. {j} is a plan; its launch is job {}",
                            job.id
                        ),
                        format!(
                            "call offrig_job {{\"plan_id\": {}}} (or {{\"job_id\": {}}})",
                            p.id, job.id
                        ),
                    ),
                    Ok((Some(p), None)) => (
                        format!(
                            "no such job {j}: job_id is not plan_id. {j} is a plan, and it has not been launched"
                        ),
                        format!(
                            "offrig_launch {{\"plan_id\": {}}}, then follow it with offrig_job",
                            p.id
                        ),
                    ),
                    Ok((None, _)) => (
                        format!("no such job {j}"),
                        "pass the job_id offrig_launch returned, or call offrig_job {\"plan_id\": <the plan's id>}".into(),
                    ),
                    Err(e) => {
                        let warn = persist::log_error("looking up plan fallback for missing job", &e);
                        (
                            format!("no such job {j} ({warn})"),
                            "check the project database at .offrig/offrig.db, or pass a valid job_id / plan_id".into(),
                        )
                    }
                }
            }
            (None, Some(p)) => (
                format!("no launch job for plan {p}"),
                "offrig_launch it first; a launch's job_id is not the plan_id".into(),
            ),
            (None, None) => (
                "no such job: pass a job_id or a plan_id".into(),
                "pass the job_id offrig_launch returned, or call offrig_job {\"plan_id\": <the plan's id>}".into(),
            ),
        };
        fail("not_found", msg, next)
    }

    pub(crate) async fn build_job_snapshot(&self, job: store::Job) -> (Value, Option<String>) {
        let now = cost::now_unix();
        // While the pod boots, the launch thread's last step can be minutes old (a slow
        // host), so look at the pod now. After ssh is up the launch's own steps are
        // current by construction and are shown as they are.
        let mut progress = job.progress.clone();
        if job.state == "running"
            && progress["phase"] == "pod_boot"
            && let Some(pod_id) = progress["pod_id"].as_str().map(str::to_string)
        {
            let created = progress["pod_created_at"].as_i64();
            match tokio::task::spawn_blocking(move || ops::live_progress(&pod_id, created)).await {
                Ok(Ok(view)) => {
                    progress["launch_step"] = progress["step"].take();
                    progress["launch_step_at"] = progress["at"].take();
                    progress["step"] = json!(view.step);
                    progress["pod_status"] = json!(view.pod_status);
                    progress["at"] = json!(now);
                    progress["step_source"] = json!("the pod's state, checked just now");
                }
                Ok(Err(e)) => progress["live_check_error"] = json!(chain(&e)),
                Err(e) => progress["live_check_error"] = json!(e.to_string()),
            }
        }
        let plan_id = job.plan_id;
        let need_rate = job.progress["cost_per_hr"]
            .as_f64()
            .filter(|&r| r > 0.0 && r.is_finite())
            .is_none();
        let need_self_stop = progress["self_stop"].is_null();
        let mut persistence_warnings = persist::read_progress_warnings(&progress);
        let (plan, alive, wd_err, stored_rate, stored_self_stop) = match self
            .with_store(move |s| {
                let mut warnings = Vec::new();
                let plan = match s.plan(plan_id) {
                    Ok(p) => p,
                    Err(e) => {
                        persist::record_error(
                            &mut warnings,
                            &format!("reading plan {plan_id} for job snapshot"),
                            &e,
                        );
                        None
                    }
                };
                let alive = watchdog::alive(s, plan_id, now, WATCHDOG_STALE_SECS);
                let wd_err = match watchdog::failure(s, plan_id) {
                    Ok(w) => w,
                    Err(e) => {
                        persist::record_error(
                            &mut warnings,
                            &format!("reading watchdog failure for plan {plan_id}"),
                            &e,
                        );
                        None
                    }
                };
                let stored_rate = if need_rate {
                    match s.plan_cost_per_hr(plan_id) {
                        Ok(r) => r,
                        Err(e) => {
                            persist::record_error(
                                &mut warnings,
                                &format!("reading cost_per_hr for plan {plan_id}"),
                                &e,
                            );
                            None
                        }
                    }
                } else {
                    None
                };
                let stored_self_stop = if need_self_stop {
                    match s.plan_self_stop(plan_id) {
                        Ok(ss) => ss,
                        Err(e) => {
                            persist::record_error(
                                &mut warnings,
                                &format!("reading self_stop for plan {plan_id}"),
                                &e,
                            );
                            None
                        }
                    }
                } else {
                    None
                };
                Ok((plan, alive, wd_err, stored_rate, stored_self_stop, warnings))
            })
            .await
        {
            Ok((plan, alive, wd_err, stored_rate, stored_self_stop, warnings)) => {
                for w in warnings {
                    if !persistence_warnings.contains(&w) {
                        persistence_warnings.push(w);
                    }
                }
                (plan, alive, wd_err, stored_rate, stored_self_stop)
            }
            Err(e) => {
                persist::record_error(
                    &mut persistence_warnings,
                    &format!("opening store for job {} snapshot", job.id),
                    &e,
                );
                (None, false, None, None, None)
            }
        };
        let deadline = plan.as_ref().and_then(|p| p.deadline().map(when));
        let rate = job.progress["cost_per_hr"]
            .as_f64()
            .filter(|&r| r > 0.0 && r.is_finite())
            .or(stored_rate);
        // A stopped launch recorded its own cost when it closed the plan; the
        // time-based figure below would keep growing after the pod was terminated.
        let failure = job.progress["failure"].clone();
        let (spent, left) = match &plan {
            _ if failure["spent"].is_number() => (failure["spent"].as_f64(), None),
            Some(p) if p.pod_id.is_some() => (
                Some(watchdog::spend(p, rate.unwrap_or(p.max_price_hr), now)),
                p.deadline().map(|d| (d - now).max(0) / 60),
            ),
            Some(p) => (Some(0.0), p.deadline().map(|d| (d - now).max(0) / 60)),
            None => (None, None),
        };
        let next = match job.state.as_str() {
            "running" => "check again in about a minute",
            "done" if job.progress["job_dir"].is_string() => {
                "the job pod is ready: offrig_put your files, offrig_exec the work, offrig_get the results, then offrig_shutdown"
            }
            "done" => {
                "the pod is ready: work handoffs with offrig_ask, and shut down with offrig_shutdown when done"
            }
            "cancelled" => "the launch was stopped; nothing more is billing for it",
            _ if job.progress["step"] == watchdog::FAILED_CREATE_UNKNOWN_STEP => {
                "the launch ended while create_pod had no outcome (failed_create_unknown); run offrig_launch to search RunPod and recover or relaunch, or offrig_shutdown to close the plan"
            }
            _ if failure["pod_rented"] == true => {
                "the pod was rented and billed before the launch stopped; offrig terminated it and closed the plan at the spend shown (failure.spent). Read failure.code, then plan again"
            }
            _ if failure["pod_rented"] == false => {
                "nothing was rented and nothing was spent. Read failure.code, then plan again"
            }
            _ => "read the error; a pod rented by this launch was terminated; plan again",
        };
        // A hung or unresponsive engine names its own next step, and that
        // sentence is the whole next_action. A rental warning stays in
        // `warnings` so it cannot replace it.
        let report_only =
            job.progress["step"] == "engine_hung" || job.progress["step"] == "engine_unresponsive";
        let next = if report_only {
            let fallback = if job.progress["step"] == "engine_hung" {
                offrig_core::session::ENGINE_HUNG_NEXT
            } else {
                offrig_core::session::ENGINE_UNRESPONSIVE_NEXT
            };
            job.progress["next_action"]
                .as_str()
                .unwrap_or(fallback)
                .to_string()
        } else {
            next.to_string()
        };
        // What was rented, set against the plan. A mismatch (an old host driver, a GPU
        // the plan did not list, a price above the plan's) is repeated at the top level
        // and, except on a hung or unresponsive report, in next_action so it cannot be
        // missed. Those two reports keep their own sentence. Nothing is terminated for it.
        if progress["self_stop"].is_null()
            && let Some(line) = stored_self_stop
        {
            progress["self_stop"] = json!(line);
        }
        let mut warnings: Vec<String> = job.progress["rented"]["warnings"]
            .as_array()
            .map(|w| {
                w.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(w) = offrig_core::spec::self_stop_warning(progress["self_stop"].as_str()) {
            warnings.push(w);
        }
        for pw in &persistence_warnings {
            warnings.push(format!("persistence warning: {pw}"));
        }
        let next = if report_only || warnings.is_empty() {
            next
        } else {
            format!(
                "WARNING, read before using this pod: {} Then: {next}",
                warnings.join(" ")
            )
        };
        let rented = &job.progress["rented"];
        let mut snapshot = json!({
            "project": self.project.display().to_string(),
            "job_id": job.id,
            "plan_id": job.plan_id,
            "state": job.state,
            "progress": progress,
            "rented": rented,
            "gpu_count": rented["gpu_count"],
            "gpus": rented["gpus"],
            "planned_gpu_count": rented["planned_gpu_count"],
            "gpu_mismatch": rented["gpu_mismatch"],
            "gpu_mismatch_source": rented["gpu_mismatch_source"],
            "measured_gpu_count": rented["measured_gpu_count"],
            "warnings": warnings,
            "error": job.error,
            "code": failure["code"],
            "retryable": failure["retryable"],
            "pod_rented": failure["pod_rented"],
            "failure": failure,
            "plan_state": plan.as_ref().map(|p| p.state.clone()),
            "watchdog_alive": alive,
            "watchdog_error": wd_err,
            "minutes_left": left,
            "spent_so_far": spent,
            "next_action": next,
        });
        persist::attach_warnings(&mut snapshot, &persistence_warnings);
        (snapshot, deadline)
    }

    pub(crate) async fn execute_shutdown(
        &self,
        plan_id: i64,
        reason: Option<String>,
        allow_in_flight_override: bool,
    ) -> Result<Value, Box<CallToolResult>> {
        let (db, shared, ctx) = (
            self.db_path(),
            Arc::clone(&self.shared),
            Arc::clone(&self.ctx),
        );
        let res = tokio::task::spawn_blocking(move || {
            ops::shutdown_with_override(
                &db,
                &shared,
                &ctx,
                plan_id,
                reason.as_deref(),
                allow_in_flight_override,
            )
        })
        .await;
        match res {
            Ok(Ok(mut v)) => {
                let mut persistence_warnings = persist::read_progress_warnings(&v);
                let pending_flag = v["pending_create_in_flight"] == json!(true);
                let now = cost::now_unix();
                let (unresolved_create, wd_alive) = match self
                    .with_store(move |s| {
                        let unresolved =
                            pending_flag || s.unfinished_create_pod(plan_id)?.is_some();
                        let alive = if unresolved {
                            watchdog::alive(s, plan_id, now, WATCHDOG_STALE_SECS)
                        } else {
                            true
                        };
                        Ok((unresolved, alive))
                    })
                    .await
                {
                    Ok(pair) => pair,
                    Err(e) => {
                        persist::record_error(
                            &mut persistence_warnings,
                            &format!(
                                "checking unfinished create_pod for plan {plan_id} after shutdown"
                            ),
                            &e,
                        );
                        (pending_flag, false)
                    }
                };
                if unresolved_create {
                    if !wd_alive {
                        let project = Arc::clone(&self.project);
                        match tokio::task::spawn_blocking(move || spawn_watchdog(&project, plan_id))
                            .await
                        {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => persist::record_display(
                                &mut persistence_warnings,
                                &format!(
                                    "spawning watchdog for unresolved create_pod on plan {plan_id}"
                                ),
                                &e,
                            ),
                            Err(e) => persist::record_display(
                                &mut persistence_warnings,
                                &format!("joining watchdog spawn task for plan {plan_id}"),
                                &e,
                            ),
                        }
                    }
                    v["next_action"] = json!(
                        "WARNING, create_pod has no outcome, so a pod may exist; the plan watchdog is running to terminate any pod carrying this plan's marker or flag unmarked candidates in offrig_status. Then: record the session's results in memory; plan again only when there is queued work"
                    );
                } else {
                    v["next_action"] = json!(
                        "record the session's results in memory; plan again only when there is queued work"
                    );
                }
                persist::attach_warnings(&mut v, &persistence_warnings);
                Ok(v)
            }
            Ok(Err(e)) => Err(Box::new(fail_err(
                &e,
                "follow the error; the pod still bills until shutdown succeeds or the watchdog's deadline",
            ))),
            Err(e) => Err(Box::new(fail_internal(&e, "retry"))),
        }
    }

    pub(crate) async fn handle_launch(&self, a: LaunchArgs) -> CallToolResult {
        let id = a.plan_id;
        let (plan, existing_launch_job) = match self
            .with_store(move |s| Ok((s.plan(id)?, s.job_for_plan(id, "launch")?)))
            .await
        {
            Ok((Some(p), j)) => (p, j),
            Ok((None, _)) => {
                return fail(
                    "not_found",
                    format!("no plan {id}"),
                    "make one with offrig_plan",
                );
            }
            Err(e) => return fail_err(&e, "check the project database"),
        };
        if plan.state == "closed" || plan.state == "cancelled" {
            return fail(
                "invalid_state",
                format!("plan {id} is {}", plan.state),
                "make a new plan with offrig_plan",
            );
        }
        // Idempotent: a launch already active in this side-car (or already done/report-only)
        // is returned, never repeated. A committed plan with no pod_id and no active launch
        // here (after a crash between create and attach) is allowed to relaunch and attach.
        let active_here = self
            .shared
            .cancels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&id);
        if let Some(job) = existing_launch_job
            && plan.state == "committed"
            && (job.state == "done"
                || job.progress["step"] == "engine_hung"
                || job.progress["step"] == "engine_unresponsive"
                || (job.state == "running" && active_here))
        {
            return ok(json!({
                "job_id": job.id,
                "plan_id": id,
                "state": job.state,
                "already_launched": true,
                "next_action": format!(
                    "follow it with offrig_job {{\"job_id\": {}}} or {{\"plan_id\": {id}}}; job_id is not plan_id",
                    job.id
                ),
            }));
        }
        if plan.state == "committed" && plan.pod_id.is_some() {
            return fail(
                "invalid_state",
                format!(
                    "plan {id} is committed but no launch for it is running in this side-car (pod: {:?})",
                    plan.pod_id
                ),
                "run offrig_status, shut the plan down with offrig_shutdown, and plan again",
            );
        }
        if plan.state == "committed" {
            let (targets, has_unknown_create) = match self
                .with_store(move |s| watchdog::collect_relaunch_probe_targets(s, id))
                .await
            {
                Ok(v) => v,
                Err(e) => return fail_err(&e, "check the project database; nothing was spent"),
            };
            if !has_unknown_create {
                let snap = tokio::task::spawn_blocking(move || {
                    offrig_core::proc::LivenessSnapshot::probe(&targets)
                })
                .await
                .unwrap_or_default();
                let base_cfg = self.ctx.base.clone();
                let pre_gate = self
                    .with_store(move |s| {
                        match watchdog::check_relaunch_allowed_with_snapshot(
                            s,
                            &base_cfg,
                            id,
                            cost::now_unix(),
                            &snap,
                            None,
                        ) {
                            Ok(_) => Ok(()),
                            Err(watchdog::RelaunchBlock::Refused(e)) => Err(e),
                            Err(watchdog::RelaunchBlock::NeedProbe(_)) => {
                                Err(offrig_core::Error::Refused(format!(
                                    "plan {id} launch state changed during pre-check; retry relaunch"
                                )))
                            }
                        }
                    })
                    .await;
                if let Err(e) = pre_gate {
                    return fail_err(
                        &e,
                        "follow the active launch with offrig_job or shut the plan down with offrig_shutdown",
                    );
                }
            }
        }
        // Refuse to start a paid pod when the RunPod key is missing and the watchdog
        // cannot run.
        if let Err(e) = RunPod::from_env() {
            return fail_err(
                &e,
                "set RUNPOD_API_KEY first; offrig refuses to launch a paid pod when the key is missing and the watchdog cannot guard",
            );
        }
        // Preflight before any commitment: the key works, the lane holds no live pod,
        // and the profile's models are not on this machine. Another project's pod is
        // not this lane's.
        let ctx_for_adopt = Arc::clone(&self.ctx);
        let plan_for_adopt = plan.clone();
        let cfg = match self
            .with_store(move |s| {
                let cfg = ctx_for_adopt.cfg_for_plan(s, &plan_for_adopt)?;
                ctx_for_adopt.adopt(s, &plan_for_adopt)?;
                Ok(cfg)
            })
            .await
        {
            Ok(c) => c,
            Err(e) => {
                return fail_err(
                    &e,
                    "the plan's lane is unknown; nothing was spent, plan again",
                );
            }
        };
        // Refuse if any other open plan has a failed watchdog that is not guarding.
        let other_unguarded = self
            .with_store(move |s| {
                for other in s.open_plans()? {
                    if other.id != id && watchdog::failure(s, other.id)?.is_some() {
                        return Ok((
                            other.pod_id.is_some(),
                            Some(offrig_core::Error::Refused(format!(
                                "plan {} ({}) has a watchdog that is not guarding; resolve it before launching another paid pod",
                                other.id, other.profile
                            ))),
                        ));
                    }
                }
                Ok((false, None))
            })
            .await;
        match other_unguarded {
            Ok((has_pod, Some(e))) => {
                let next = if has_pod {
                    "shut down the unguarded plan before starting another paid pod; nothing was spent"
                } else {
                    "set RUNPOD_API_KEY and relaunch or close the unguarded plan before starting another paid pod; nothing was spent"
                };
                return fail_err(&e, next);
            }
            Ok((_, None)) => {}
            Err(e) => return fail_err(&e, "check the project database; nothing was spent"),
        }
        // One lane, one ssh alias, one pod at a time: a lane that already has a live
        // plan refuses a second launch before anything remote is asked.
        let ctx_busy = Arc::clone(&self.ctx);
        let cfg_busy = cfg.clone();
        if let Err(e) = self
            .with_store(move |s| ops::lane_busy(&ctx_busy, s, &cfg_busy, id, &[]))
            .await
        {
            return fail_err(
                &e,
                "offrig_shutdown that plan (or wait for it to finish); nothing was spent",
            );
        }
        let pre_cfg = cfg.clone();
        let prof = plan.profile.clone();
        let check_res = tokio::task::spawn_blocking(move || {
            let session = Session::new(pre_cfg)?;
            let profile = session.cfg.profile(&prof)?.clone();
            session.plan_check(&profile)
        })
        .await;
        match check_res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return fail_err(&e, "fix the problem named in the error; nothing was spent");
            }
            Err(e) => return fail_internal(&e, "retry; nothing was spent"),
        }
        // Run independent RunPod HTTP calls (lane_pods + account balance) and OS process
        // start-time query concurrently.
        let pods_cfg = cfg.clone();
        let pods_fut = tokio::task::spawn_blocking(move || Session::new(pods_cfg)?.lane_pods());
        let balance_fut = tokio::task::spawn_blocking(|| balances::read(store::Provider::RunPod));
        let own_start_fut = tokio::task::spawn_blocking(offrig_core::proc::own_start_time);
        let (pods_res, balance_res, own_start_res) =
            tokio::join!(pods_fut, balance_fut, own_start_fut);
        let lane_pods = match pods_res {
            Ok(Ok(pods)) => Arc::new(pods),
            Ok(Err(e)) => {
                return fail_err(&e, "fix the problem named in the error; nothing was spent");
            }
            Err(e) => return fail_internal(&e, "retry; nothing was spent"),
        };
        // The check and the commitment happen under one hold of the store, so two
        // launches racing in this side-car cannot both pass.
        // Caps are per project but the money is one RunPod account: read what the account
        // holds and what the other projects have committed (best effort, read-only, off
        // the store lock), so the commit below can refuse a plan the account could not pay.
        // The account lock is taken inside the commit, around the read of the other
        // projects and the store's own write, so two projects cannot both pass.
        let scope = account::Scope::beside(&self.project, &self.ctx.registry);
        let balance = balance_res.unwrap_or_else(|e| balances::Balance::Unknown(e.to_string()));
        let guard = Arc::new(account::AccountGuard::new(scope, balance));
        let now = cost::now_unix();
        let own_start = Arc::new(own_start_res.unwrap_or(None));
        // Probe any existing launch PIDs BEFORE acquiring AccountGuard / BEGIN IMMEDIATE so
        // slow tasklist/PowerShell probes never hold the SQLite write lock.
        let (initial_targets, _) = match self
            .with_store(move |s| watchdog::collect_relaunch_probe_targets(s, id))
            .await
        {
            Ok(v) => v,
            Err(e) => return fail_err(&e, "check the project database; nothing was spent"),
        };
        let mut snap = tokio::task::spawn_blocking(move || {
            offrig_core::proc::LivenessSnapshot::probe(&initial_targets)
        })
        .await
        .unwrap_or_default();
        let mut adopt_existing: Option<String> = None;
        let claim_res = {
            let mut attempt_result = None;
            for attempt in 0..2 {
                let guard_c = Arc::clone(&guard);
                let own_start_c = Arc::clone(&own_start);
                let ctx_c = Arc::clone(&self.ctx);
                let cfg_c = cfg.clone();
                let lane_pods_c = Arc::clone(&lane_pods);
                let snap_c = snap;
                let outcome = self
                    .with_store(move |s| {
                        let mut missing_probe: Option<(u32, Option<String>)> = None;
                        let mut chosen_gate: Option<watchdog::RelaunchGate> = None;
                        let mut adopt: Option<String> = None;
                        let res = s.begin_launch_with_account(
                            id,
                            Some(&guard_c),
                            std::process::id(),
                            own_start_c.as_deref(),
                            now,
                            |s, _current, already_committed| {
                                s.clear_setting(&watchdog::error_key(id))?;
                                if already_committed {
                                    match watchdog::check_relaunch_allowed_with_snapshot(
                                        s,
                                        &ctx_c.base,
                                        id,
                                        now,
                                        &snap_c,
                                        Some(&lane_pods_c),
                                    ) {
                                        Ok(gate) => chosen_gate = Some(gate),
                                        Err(watchdog::RelaunchBlock::NeedProbe(target)) => {
                                            missing_probe = Some(target);
                                            return Err(offrig_core::Error::Refused(
                                                "relaunch liveness probe required".into(),
                                            ));
                                        }
                                        Err(watchdog::RelaunchBlock::Refused(e)) => return Err(e),
                                    }
                                }
                                ops::lane_busy(&ctx_c, s, &cfg_c, id, &lane_pods_c)?;
                                if already_committed {
                                    match &chosen_gate {
                                        Some(watchdog::RelaunchGate::AdoptExisting(pod_id)) => {
                                            adopt = Some(pod_id.clone());
                                        }
                                        _ => {
                                            if let Some(entry) = s.unfinished_create_pod(id)? {
                                                s.journal_outcome(
                                                    entry.id,
                                                    "abandoned: verified against RunPod before relaunch; whether a pod existed was checked",
                                                )?;
                                            }
                                        }
                                    }
                                    if let Some(stale) = s.job_for_plan(id, "launch")?
                                        && stale.state == "running"
                                    {
                                        let mut progress = stale.progress.clone();
                                        if let Some(obj) = progress.as_object_mut() {
                                            obj.insert("step".into(), json!("stopped"));
                                        }
                                        s.update_job(
                                            stale.id,
                                            "failed",
                                            &progress,
                                            Some("previous side-car exited before launch finished"),
                                        )?;
                                    }
                                }
                                Ok(())
                            },
                        );
                        Ok((res, missing_probe, adopt))
                    })
                    .await;
                let (res, mut missing_probe, adopt) = match outcome {
                    Ok(v) => v,
                    Err(e) => {
                        attempt_result = Some(Err(e));
                        break;
                    }
                };
                if let Some(target) = missing_probe.take()
                    && attempt == 0
                {
                    let extra = tokio::task::spawn_blocking(move || {
                        offrig_core::proc::LivenessSnapshot::probe(&[target])
                    })
                    .await
                    .unwrap_or_default();
                    snap = extra;
                    continue;
                }
                adopt_existing = adopt;
                attempt_result = Some(res);
                break;
            }
            match attempt_result {
                Some(r) => r,
                None => Err(offrig_core::Error::Refused(
                    "launch claim produced no result".into(),
                )),
            }
        };
        let offrig_core::store::LaunchClaim {
            plan: committed,
            job_id,
            newly_committed,
        } = match claim_res {
            Ok(claim) => claim,
            Err(e @ offrig_core::Error::Budget(_)) => {
                return fail_err(&e, "make a cheaper or shorter plan; nothing was spent");
            }
            Err(e) => {
                return fail_err(
                    &e,
                    "shut that pod down first (or follow the running launch with offrig_job); nothing was spent",
                );
            }
        };
        let project_wd = Arc::clone(&self.project);
        let wd = self
            .with_store(move |s| {
                Ok(start_watchdog_or_rollback(
                    s,
                    id,
                    job_id,
                    newly_committed,
                    || spawn_watchdog(&project_wd, id),
                ))
            })
            .await;
        if let Err(e) = match wd {
            Ok(r) => r,
            Err(e) => Err(e.to_string()),
        } {
            return fail(
                "watchdog_unavailable",
                format!(
                    "refused to start a paid pod for plan {id}: watchdog could not start ({e})"
                ),
                "fix the watchdog failure before launching; nothing was rented",
            );
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.shared
            .cancels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, Arc::clone(&cancel));
        let (ctx, db, shared) = (
            (*self.ctx).clone(),
            self.db_path(),
            Arc::clone(&self.shared),
        );
        tokio::task::spawn_blocking(move || {
            ops::run_launch(ctx, db, shared, id, job_id, cancel, adopt_existing)
        });
        let mut persistence_warnings = Vec::new();
        let (budget, plan_wait_min) = match self
            .with_store(move |s| {
                let mut warnings = Vec::new();
                let budget = match s.budget() {
                    Ok(b) => Some(b),
                    Err(e) => {
                        persist::record_error(
                            &mut warnings,
                            &format!("reading budget after launch commit for plan {id}"),
                            &e,
                        );
                        None
                    }
                };
                let wait = match s.plan_wait_minutes(id) {
                    Ok(w) => w,
                    Err(e) => {
                        persist::record_error(
                            &mut warnings,
                            &format!("reading wait_minutes after launch commit for plan {id}"),
                            &e,
                        );
                        None
                    }
                };
                Ok((budget, wait, warnings))
            })
            .await
        {
            Ok((b, w, warns)) => {
                persistence_warnings.extend(warns);
                (b, w)
            }
            Err(e) => {
                persist::record_error(
                    &mut persistence_warnings,
                    &format!("reading post-launch summary for plan {id}"),
                    &e,
                );
                (None, None)
            }
        };
        // How long this launch will keep retrying if the plan's GPUs are not free.
        let wait_secs = plan_wait_min
            .or_else(|| {
                cfg.profile(&plan.profile)
                    .ok()
                    .map(|p| p.wait_for_gpu_minutes)
            })
            .map(|m| {
                let left = committed
                    .deadline()
                    .map_or(0, |d| (d - cost::now_unix()).max(0)) as u64;
                offrig_core::session::capacity_wait(Some(m), m, left).as_secs()
            });
        let mut reply = json!({
            "job_id": job_id,
            "plan_id": id,
            "lane": cfg.lane_tag,
            "worst_case": round2(committed.worst_case),
            "deadline": committed.deadline().map(when),
            "capacity_wait_minutes": wait_secs.map(|s| s / 60),
            "watchdog": "started",
            "budget": budget.as_ref().map(budget_json),
            "account_notes": guard.notes(),
            "next_action": format!(
                "follow the launch with offrig_job {{\"job_id\": {job_id}}} or {{\"plan_id\": {id}}} every minute or two (job_id {job_id} is the launch's, not the plan's {id}); nothing is ready until it says so"
            ),
        });
        persist::attach_warnings(&mut reply, &persistence_warnings);
        ok(reply)
    }

    pub(crate) async fn handle_run(&self, a: RunArgs) -> CallToolResult {
        let id = a.plan_id;
        let now = cost::now_unix();
        let checked = self
            .with_store(move |s| {
                let plan = s.plan(id)?;
                let launch = s.job_for_plan(id, "launch")?;
                let run = s.job_for_plan(id, "run")?;
                let alive = runner::alive(s, id, now);
                let ready = s.ready()?.len();
                let sent_back = s
                    .handoffs()?
                    .iter()
                    .filter(|h| h.state == State::Dispatched)
                    .count();
                Ok((plan, launch, run, alive, ready + sent_back))
            })
            .await;
        let (plan, launch, run, alive, workable) = match checked {
            Ok(v) => v,
            Err(e) => return fail_err(&e, "check the project database"),
        };
        let Some(plan) = plan else {
            return fail(
                "not_found",
                format!("no plan {id}"),
                "plan and launch first",
            );
        };
        if plan.state != "committed" || plan.pod_id.is_none() {
            return fail(
                "invalid_state",
                format!("plan {id} has no live pod"),
                "launch it with offrig_launch first",
            );
        }
        if launch.as_ref().is_none_or(|j| j.state != "done") {
            return fail(
                "not_ready",
                "the launch is not ready yet",
                "wait until offrig_job reports state done",
            );
        }
        if alive && let Some(j) = run {
            return ok(json!({
                "job_id": j.id,
                "plan_id": id,
                "already_running": true,
                "next_action": "follow it with offrig_job",
            }));
        }
        if workable == 0 {
            return fail(
                "invalid_state",
                "nothing is ready to run",
                "queue handoffs with offrig_handoffs, or close the ones in review",
            );
        }
        let job = match self.with_store(move |s| s.create_job(id, "run")).await {
            Ok(j) => j,
            Err(e) => return fail_err(&e, "check the project database"),
        };
        let project_run = Arc::clone(&self.project);
        let keep_pod = a.keep_pod;
        let spawned = tokio::task::spawn_blocking(move || spawn_runner(&project_run, id, keep_pod))
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        if let Err(e) = spawned {
            let err_msg = e.clone();
            let mut detail = format!("could not start the runner: {e}");
            if let Err(db_err) = self
                .with_store(move |s| s.update_job(job, "failed", &json!({}), Some(&err_msg)))
                .await
            {
                let warn = persist::log_error(&format!("marking runner job {job} failed"), &db_err);
                detail.push_str(&format!(" (also failed to record job failure: {warn})"));
            }
            return fail("internal", detail, "work handoffs with offrig_ask instead");
        }
        ok(json!({
            "job_id": job,
            "plan_id": id,
            "workable": workable,
            "keep_pod": a.keep_pod,
            "next_action": "follow with offrig_job job_id; review handoffs that reach review with offrig_handoffs action=output",
        }))
    }

    pub(crate) async fn handle_job(&self, a: JobArgs) -> CallToolResult {
        let (job_id, plan_id) = (a.job_id, a.plan_id);
        let found = self
            .with_store(move |s| match (job_id, plan_id) {
                (Some(j), _) => s.job(j),
                (None, Some(p)) => s.job_for_plan(p, "launch"),
                (None, None) => Ok(None),
            })
            .await;
        let job = match found {
            Ok(Some(j)) => j,
            Ok(None) => return self.no_such_job(&a).await,
            Err(e) => return fail_err(&e, "check the project database"),
        };
        let (snapshot, _) = self.build_job_snapshot(job).await;
        ok(snapshot)
    }

    pub(crate) async fn handle_shutdown(&self, a: ShutdownArgs) -> CallToolResult {
        let allow_override = a
            .reason
            .as_deref()
            .map(str::trim)
            .is_some_and(|r| !r.is_empty());
        match self
            .execute_shutdown(a.plan_id, a.reason, allow_override)
            .await
        {
            Ok(v) => ok(v),
            Err(e) => *e,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use offrig_core::config::Config;
    use offrig_core::lanes::{LaneCtx, Registry};
    use offrig_core::store::NewPlan;

    #[test]
    fn watchdog_rollback_surfaces_persistence_errors_when_store_tables_fail() {
        let dir = std::env::temp_dir().join(format!(
            "offrig-watchdog-rollback-err-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let db = dir.join("offrig.db");
        let store = Store::open(&db).expect("store");
        let conn = rusqlite::Connection::open(&db).expect("conn");
        conn.execute_batch("DROP TABLE settings; DROP TABLE jobs; DROP TABLE plans;")
            .expect("drop tables");

        let err = start_watchdog_or_rollback(&store, 1, 2, true, || Err("spawn failed".into()))
            .expect_err("must fail");
        assert!(
            err.starts_with("spawn failed; rollback persistence errors:"),
            "{err}"
        );
        assert!(
            err.contains("recording watchdog failure for plan 1"),
            "{err}"
        );
        assert!(err.contains("marking launch job 2 failed"), "{err}");
        assert!(err.contains("closing plan 1 during rollback"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn build_job_snapshot_surfaces_progress_and_store_persistence_warnings() {
        let dir = std::env::temp_dir().join(format!(
            "offrig-job-snapshot-persist-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let ctx = LaneCtx::new(Config::default(), &dir, Registry::at(dir.join("cfg")));
        let sidecar = Sidecar::new(&dir, ctx);

        // Initialize DB, then drop `plans` so build_job_snapshot hits a real SQLite read error.
        let db = sidecar.db_path();
        let store = Store::open(&db).expect("store");
        store.set_budget_cap(20.0).expect("cap");
        let p = store
            .create_plan(NewPlan {
                profile: "job".into(),
                gpu_count: 1,
                gpu_types: vec![],
                max_hours: 1.0,
                max_price_hr: 0.5,
                note: None,
            })
            .expect("plan");
        let job_id = store.create_job(p.id, "launch").expect("job");
        let mut progress = json!({"step": "starting"});
        persist::push_progress_warning(
            &mut progress,
            "saving plan cost_per_hr: sqlite busy".into(),
        );
        store
            .update_job(job_id, "running", &progress, None)
            .expect("update");
        let job = store.job(job_id).expect("read").expect("job");
        drop(store);
        // Open the sidecar's cached Store connection before dropping `plans` so `Store::open`
        // does not recreate the missing table on first use.
        sidecar.with_store(|s| s.budget()).await.expect("open");

        let conn = rusqlite::Connection::open(&db).expect("conn");
        conn.execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE plans; DROP TABLE settings;")
            .expect("drop tables");

        let (snapshot, _) = sidecar.build_job_snapshot(job).await;
        let pws = snapshot["persistence_warnings"]
            .as_array()
            .expect("persistence_warnings array");
        assert!(
            pws.iter().any(|v| v
                .as_str()
                .is_some_and(|s| s.contains("saving plan cost_per_hr"))),
            "{pws:?}"
        );
        assert!(
            pws.iter()
                .any(|v| v.as_str().is_some_and(|s| s.contains("reading plan"))),
            "{pws:?}"
        );
        assert!(
            snapshot["warnings"]
                .as_array()
                .is_some_and(|w| w.iter().any(|x| x
                    .as_str()
                    .is_some_and(|s| s.contains("persistence warning:")))),
            "{}",
            snapshot["warnings"]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn launch_job_run_and_shutdown_validation_and_snapshot_branches() {
        let dir =
            std::env::temp_dir().join(format!("offrig-launch-branches-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let ctx = LaneCtx::new(Config::default(), &dir, Registry::at(dir.join("cfg")));
        let sidecar = Sidecar::new(&dir, ctx);

        let body = |res: CallToolResult| res.structured_content.expect("structured");

        // no_such_job: (None, None), (None, Some(99)), (Some(999), None)
        assert_eq!(
            body(
                sidecar
                    .handle_job(JobArgs {
                        job_id: None,
                        plan_id: None,
                    })
                    .await
            )["code"],
            "not_found"
        );
        assert_eq!(
            body(
                sidecar
                    .handle_job(JobArgs {
                        job_id: None,
                        plan_id: Some(99),
                    })
                    .await
            )["code"],
            "not_found"
        );
        assert_eq!(
            body(
                sidecar
                    .handle_job(JobArgs {
                        job_id: Some(999),
                        plan_id: None,
                    })
                    .await
            )["code"],
            "not_found"
        );

        // handle_launch / handle_run / handle_shutdown on missing plan
        assert_eq!(
            body(sidecar.handle_launch(LaunchArgs { plan_id: 999 }).await)["code"],
            "not_found"
        );
        assert_eq!(
            body(
                sidecar
                    .handle_run(RunArgs {
                        plan_id: 999,
                        keep_pod: false,
                    })
                    .await
            )["code"],
            "not_found"
        );
        assert_eq!(
            body(
                sidecar
                    .handle_shutdown(ShutdownArgs {
                        plan_id: 999,
                        reason: None,
                    })
                    .await
            )["ok"],
            false
        );

        // Create a plan to exercise unlaunched/closed/committed/idempotent branches
        let plan_id = sidecar
            .with_store(|s| {
                s.set_budget_cap(50.0)?;
                let p = s.create_plan(NewPlan {
                    profile: "job".into(),
                    gpu_count: 1,
                    gpu_types: vec![],
                    max_hours: 1.0,
                    max_price_hr: 0.5,
                    note: None,
                })?;
                Ok(p.id)
            })
            .await
            .expect("plan");

        // no_such_job when job_id matches an unlaunched plan_id
        let unlaunched_hint = body(
            sidecar
                .handle_job(JobArgs {
                    job_id: Some(plan_id),
                    plan_id: None,
                })
                .await,
        );
        assert!(
            unlaunched_hint["error"]
                .as_str()
                .is_some_and(|m| m.contains("has not been launched")),
            "{unlaunched_hint}"
        );

        // handle_shutdown on planned (not committed) plan returns ok with already=planned
        let planned_sd = body(
            sidecar
                .handle_shutdown(ShutdownArgs {
                    plan_id,
                    reason: None,
                })
                .await,
        );
        assert_eq!(planned_sd["ok"], true);
        assert_eq!(planned_sd["already"], "planned");

        // handle_run on planned (no live pod) returns invalid_state
        assert_eq!(
            body(
                sidecar
                    .handle_run(RunArgs {
                        plan_id,
                        keep_pod: false,
                    })
                    .await
            )["code"],
            "invalid_state"
        );

        // Commit plan + create a launch job; test job_id == plan_id hint when launch exists
        let job_id = sidecar
            .with_store(move |s| {
                s.commit_plan(plan_id)?;
                let jid = s.create_job(plan_id, "launch")?;
                // Create a second plan whose id != jid so we can test job_id == plan_id hint
                Ok(jid)
            })
            .await
            .expect("commit");
        let _ = job_id;

        // Attach pod and test handle_run not_ready (launch still running), then done with 0 workable
        sidecar
            .with_store(move |s| {
                s.attach_pod(plan_id, "pod-1")?;
                Ok(())
            })
            .await
            .expect("attach");
        assert_eq!(
            body(
                sidecar
                    .handle_run(RunArgs {
                        plan_id,
                        keep_pod: false,
                    })
                    .await
            )["code"],
            "not_ready"
        );

        // Mark launch job done -> handle_launch is idempotent, handle_run has 0 workable
        sidecar
            .with_store(move |s| {
                s.update_job(
                    job_id,
                    "done",
                    &json!({"step": "ready", "job_dir": "/workspace/job"}),
                    None,
                )
            })
            .await
            .expect("done");
        let idem = body(sidecar.handle_launch(LaunchArgs { plan_id }).await);
        assert_eq!(idem["ok"], true);
        assert_eq!(idem["already_launched"], true);
        assert_eq!(
            body(
                sidecar
                    .handle_run(RunArgs {
                        plan_id,
                        keep_pod: true,
                    })
                    .await
            )["code"],
            "invalid_state"
        );

        // Exercise build_job_snapshot state/next_action variants
        let make_job = |state: &str, progress: Value| store::Job {
            id: job_id,
            plan_id,
            kind: "launch".into(),
            state: state.into(),
            progress,
            error: None,
            started_at: 1_700_000_000,
            updated_at: 1_700_000_000,
        };
        let (snap_job_done, _) = sidecar
            .build_job_snapshot(make_job("done", json!({"job_dir": "/workspace/job"})))
            .await;
        assert!(
            snap_job_done["next_action"]
                .as_str()
                .is_some_and(|s| s.contains("offrig_put"))
        );

        let (snap_model_done, _) = sidecar
            .build_job_snapshot(make_job("done", json!({})))
            .await;
        assert!(
            snap_model_done["next_action"]
                .as_str()
                .is_some_and(|s| s.contains("offrig_ask"))
        );

        let (snap_cancel, _) = sidecar
            .build_job_snapshot(make_job("cancelled", json!({})))
            .await;
        assert!(
            snap_cancel["next_action"]
                .as_str()
                .is_some_and(|s| s.contains("stopped"))
        );

        let (snap_unknown, _) = sidecar
            .build_job_snapshot(make_job(
                "failed",
                json!({"step": watchdog::FAILED_CREATE_UNKNOWN_STEP}),
            ))
            .await;
        assert!(
            snap_unknown["next_action"]
                .as_str()
                .is_some_and(|s| s.contains("failed_create_unknown"))
        );

        let (snap_rented_fail, _) = sidecar
            .build_job_snapshot(make_job(
                "failed",
                json!({"failure": {"pod_rented": true, "spent": 0.42}}),
            ))
            .await;
        assert!(
            snap_rented_fail["next_action"]
                .as_str()
                .is_some_and(|s| s.contains("failure.spent"))
        );

        let (snap_unrented_fail, _) = sidecar
            .build_job_snapshot(make_job(
                "failed",
                json!({"failure": {"pod_rented": false}}),
            ))
            .await;
        assert!(
            snap_unrented_fail["next_action"]
                .as_str()
                .is_some_and(|s| s.contains("nothing was rented"))
        );

        let (snap_hung, _) = sidecar
            .build_job_snapshot(make_job("running", json!({"step": "engine_hung"})))
            .await;
        assert_eq!(
            snap_hung["next_action"],
            offrig_core::session::ENGINE_HUNG_NEXT
        );

        let (snap_unresp, _) = sidecar
            .build_job_snapshot(make_job("running", json!({"step": "engine_unresponsive"})))
            .await;
        assert_eq!(
            snap_unresp["next_action"],
            offrig_core::session::ENGINE_UNRESPONSIVE_NEXT
        );

        // Close plan -> handle_launch returns invalid_state
        sidecar
            .with_store(move |s| s.close_plan(plan_id, 0.0).map(|_| ()))
            .await
            .expect("close");
        assert_eq!(
            body(sidecar.handle_launch(LaunchArgs { plan_id }).await)["code"],
            "invalid_state"
        );

        // Commit a pod-less plan and run handle_shutdown -> exercises execute_shutdown Ok path
        let plan2 = sidecar
            .with_store(|s| {
                let p = s.create_plan(NewPlan {
                    profile: "job".into(),
                    gpu_count: 1,
                    gpu_types: vec![],
                    max_hours: 1.0,
                    max_price_hr: 0.5,
                    note: None,
                })?;
                s.commit_plan(p.id)?;
                Ok(p.id)
            })
            .await
            .expect("plan2");
        let sd2 = body(
            sidecar
                .handle_shutdown(ShutdownArgs {
                    plan_id: plan2,
                    reason: None,
                })
                .await,
        );
        assert_eq!(sd2["ok"], true);
        assert!(
            sd2["next_action"]
                .as_str()
                .is_some_and(|s| s.contains("record the session's results"))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
