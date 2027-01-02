//! `offrig_status` tool implementation: local store snapshot, remote provider fanout,
//! sibling lane scan, reconciliation, and persistence warning surfacing.

use offrig_core::account;
use offrig_core::cost;
use offrig_core::error::chain;
use offrig_core::planning;
use offrig_core::runpod::RunPod;
use offrig_core::siblings;
use offrig_core::store::{self, Kind, Store};
use offrig_core::watchdog;
use rmcp::model::CallToolResult;
use serde_json::{Value, json};

use crate::Sidecar;
use crate::complete;
use crate::persist;
use crate::runner;
use crate::tools::{
    STALE_SECS, WATCHDOG_STALE_SECS, account_json, budget_json_with_floor, fail_err, fail_internal,
    ok, provider_budget_json, round2, round4, when,
};

/// Local SQLite snapshot of one open plan for `offrig_status`, collected inside
/// `with_store` so lane config resolution happens after the store mutex is released.
struct StatusPlanRow {
    plan: store::Plan,
    plan_lane: Option<String>,
    stored_disk_gb: Option<u32>,
    min_cuda: Option<String>,
    wd_err: Option<String>,
    wd_alive: bool,
    self_stop: Option<String>,
    runner_alive: bool,
}

/// Apply post-poll status updates to the local store and collect any persistence errors
/// instead of silently discarding them.
pub(crate) fn apply_status_persistence_updates(
    store: &Store,
    plan_updates: &[(i64, bool)],
    cleared_unknown_keys: &[String],
    now: i64,
) -> Vec<String> {
    let mut warnings = Vec::new();
    for &(pid, stopped_past_deadline) in plan_updates {
        if let Err(e) = store.set_plan_last_seen(pid, now) {
            persist::record_error(
                &mut warnings,
                &format!("recording last_seen for plan {pid}"),
                &e,
            );
        }
        if stopped_past_deadline
            && let Err(e) = store.set_plan_self_stop(pid, offrig_core::spec::SELF_STOP_STOPPED_LINE)
        {
            persist::record_error(
                &mut warnings,
                &format!("recording self_stop for plan {pid}"),
                &e,
            );
        }
    }
    for key in cleared_unknown_keys {
        if let Err(e) = store.clear_setting(key) {
            persist::record_error(
                &mut warnings,
                &format!("clearing resolved unknown-create key {key}"),
                &e,
            );
        }
    }
    warnings
}

impl Sidecar {
    pub(crate) async fn handle_status(&self) -> CallToolResult {
        let now = cost::now_unix();
        // Phase 1: read ONLY the local project store on the blocking pool (never holding
        // `self.store` across registry file locks or sibling DB opens) concurrently with
        // the three independent remote HTTP calls (RunPod account, RunPod pods, OpenRouter).
        let local_fut = self.with_store(move |s| {
            // Settle journal entries whose outcome the store already knows.
            for j in s.unfinished_journal()? {
                if let Some(pid) = j.plan_id
                    && let Some(p) = s.plan(pid)?
                {
                    if let Some(pod) = p.pod_id.as_deref() {
                        let can_reconcile = if j.action == "create_pod" {
                            let creator_job = match serde_json::from_str::<Value>(&j.intent)
                                .ok()
                                .and_then(|v| v["job_id"].as_i64())
                            {
                                Some(jid) => match s.job(jid)? {
                                    Some(job) => Some(job),
                                    None => s.job_for_plan(pid, "launch")?,
                                },
                                None => s.job_for_plan(pid, "launch")?,
                            };
                            creator_job.as_ref().is_some_and(|job| {
                                offrig_core::proc::launch_job_proven_dead(job, now)
                            })
                        } else {
                            true
                        };
                        if can_reconcile {
                            s.journal_outcome(
                                j.id,
                                &format!("reconciled: plan records pod {pod}"),
                            )?;
                        }
                    } else if p.state != "committed" && j.action != "create_pod" {
                        s.journal_outcome(j.id, "reconciled: plan closed without a pod")?;
                    }
                }
                if j.action == "complete"
                    && let Some(cid) = serde_json::from_str::<Value>(&j.intent)
                        .ok()
                        .and_then(|v| v["completion_id"].as_i64())
                    && let Some(c) = s.completion(cid)?
                    && c.state != "committed"
                {
                    s.journal_outcome(j.id, &format!("reconciled: completion {cid} is {}", c.state))?;
                }
            }
            let completions = json!({
                "held": s.open_completions()?.iter().map(complete::completion_json).collect::<Vec<_>>(),
                "recent": s.recent_completions(5)?.iter().map(complete::completion_json).collect::<Vec<_>>(),
            });
            let open = s.open_plans()?;
            let plan_deadlines: std::collections::BTreeMap<i64, i64> = open
                .iter()
                .filter_map(|p| p.deadline().map(|d| (p.id, d)))
                .collect();
            // Collect only SQLite facts for each open plan; lane config resolution happens
            // after `self.store` is released using the single registry read below.
            let mut plan_rows = Vec::with_capacity(open.len());
            for plan in open {
                let plan_lane = s.plan_lane(plan.id)?;
                let stored_disk_gb = s.plan_container_disk_gb(plan.id)?;
                let min_cuda = s.plan_min_cuda(plan.id)?;
                let wd_err = watchdog::failure(s, plan.id)?;
                let wd_alive = watchdog::alive(s, plan.id, now, WATCHDOG_STALE_SECS);
                let self_stop = s.plan_self_stop(plan.id)?;
                let runner_alive = runner::alive(s, plan.id, now);
                plan_rows.push(StatusPlanRow {
                    plan,
                    plan_lane,
                    stored_disk_gb,
                    min_cuda,
                    wd_err,
                    wd_alive,
                    self_stop,
                    runner_alive,
                });
            }
            let raw_unknown = s.closed_plans_with_unknown_create()?;
            let mut unknown_closed = Vec::with_capacity(raw_unknown.len());
            for (uplan, jid, outcome) in raw_unknown {
                let ulane = s.plan_lane(uplan.id)?;
                unknown_closed.push((uplan, jid, outcome, ulane));
            }
            Ok((
                s.budget()?,
                [
                    s.budget_for(store::Provider::RunPod)?,
                    s.budget_for(store::Provider::OpenRouter)?,
                ],
                s.has_overall_ceiling()?,
                [
                    s.cap_source(store::Provider::RunPod)?,
                    s.cap_source(store::Provider::OpenRouter)?,
                ],
                s.handoffs()?,
                s.unfinished_journal()?,
                s.ready()?,
                plan_rows,
                plan_deadlines,
                !s.active(Kind::Brief)?.is_empty(),
                completions,
                s.unresolved_duplicate_pods()?,
                s.plans_with_unfinished_create_after_close()?,
                s.settings_with_prefix(watchdog::UNKNOWN_PODS_KEY_PREFIX)?,
                unknown_closed,
            ))
        });
        let rp_account_fut =
            tokio::task::spawn_blocking(|| RunPod::from_env().and_then(|rp| rp.account()));
        let rp_pods_fut =
            tokio::task::spawn_blocking(|| RunPod::from_env().and_then(|rp| rp.list_pods()));
        // The OpenRouter balance is best effort too: no key or a failed call is "unknown".
        let or_balance_fut = tokio::task::spawn_blocking(|| {
            offrig_core::balances::read(store::Provider::OpenRouter)
        });
        let (local, rp_account_res, rp_pods_res, or_balance_res) =
            tokio::join!(local_fut, rp_account_fut, rp_pods_fut, or_balance_fut);
        let (
            budget,
            provider_budgets,
            has_ceiling,
            cap_sources,
            handoffs,
            journal,
            ready,
            plan_rows,
            plan_deadlines,
            has_brief,
            completions,
            unresolved_dups,
            closing_creates,
            unknown_settings,
            unknown_closed,
        ) = match local {
            Ok(v) => v,
            Err(e) => return fail_err(&e, "check the project database at .offrig/offrig.db"),
        };
        let or_balance = or_balance_res
            .unwrap_or_else(|e| offrig_core::balances::Balance::Unknown(e.to_string()));
        let (account, pods, remote_note) = match rp_pods_res {
            Ok(Ok(p)) => {
                let acct = rp_account_res.ok().and_then(Result::ok);
                (acct, p, None)
            }
            Ok(Err(e)) => (None, Vec::new(), Some(chain(&e))),
            Err(e) => (None, Vec::new(), Some(e.to_string())),
        };
        let plan_pod_ids: Vec<String> = plan_rows
            .iter()
            .filter_map(|row| row.plan.pod_id.clone())
            .collect();
        // Phase 2: with `self.store` mutex released, lock registries once and open each
        // sibling project DB at most once on the blocking pool for BOTH provider account
        // totals AND sibling pod plans.
        let scan_base = self.ctx.base.clone();
        let scan_scope = account::Scope::beside(&self.project, &self.ctx.registry);
        let scan_budgets = provider_budgets;
        let scan_pods = pods.clone();
        let scan_plan_pods = plan_pod_ids.clone();
        let scan = tokio::task::spawn_blocking(move || {
            siblings::scan_status(
                &scan_base,
                &scan_scope,
                scan_budgets,
                scan_pods,
                &scan_plan_pods,
            )
        })
        .await;
        let scan = match scan {
            Ok(v) => v,
            Err(e) => return fail_internal(&e, "retry"),
        };
        let own_lane = scan.own_lane;
        let lanes = scan.lanes;
        let account_totals = scan.account_totals;
        let account_notes = scan.account_notes;
        let mut open_plans: Vec<Value> = plan_rows
            .into_iter()
            .map(|row| {
                let p = row.plan;
                let cfg = match row.plan_lane.as_deref() {
                    Some(tag) => lanes
                        .iter()
                        .find(|(_, l)| l.tag.as_deref() == Some(tag))
                        .and_then(|(_, l)| self.ctx.base.in_lane(l).ok()),
                    None if p.state == "planned" => own_lane
                        .as_ref()
                        .and_then(|l| self.ctx.base.in_lane(l).ok()),
                    None => Some(self.ctx.base.clone()),
                };
                json!({
                    "plan_id": p.id,
                    "profile": p.profile,
                    "lane": cfg.as_ref().map(|c| c.lane_tag.clone().unwrap_or_else(|| "plain".into())),
                    "pod_name": cfg.as_ref().and_then(|c| c.profile(&p.profile).ok().map(|x| c.pod_name(x))),
                    "ssh_alias": cfg.as_ref().map(|c| c.ssh_alias.clone()),
                    "container_disk_gb": row.stored_disk_gb.or_else(|| cfg.as_ref().and_then(|c| c.profile(&p.profile).ok().map(|x| x.container_disk_gb))),
                    "pod_id": p.pod_id,
                    "gpus": p.gpu_types,
                    "planned_gpu_count": p.gpu_count,
                    "max_price_hr": round2(p.max_price_hr),
                    "min_cuda": row.min_cuda,
                    "deadline": p.deadline().map(when),
                    "watchdog_alive": row.wd_alive,
                    "watchdog_guarding": row.wd_err.is_none() && row.wd_alive,
                    "watchdog_error": row.wd_err,
                    "self_stop": row.self_stop,
                    "runner_alive": row.runner_alive,
                })
            })
            .collect();
        let mut plan_updates: Vec<(i64, bool)> = Vec::new();
        if remote_note.is_none() {
            for p in &mut open_plans {
                let Some(pid) = p["plan_id"].as_i64() else {
                    continue;
                };
                let Some(pod_id) = p["pod_id"].as_str() else {
                    continue;
                };
                if let Some(pod) = pods
                    .iter()
                    .find(|pod| pod.id == pod_id && pod.desired_status != "TERMINATED")
                {
                    let stopped_past_deadline = plan_deadlines.get(&pid).is_some_and(|&d| now >= d)
                        && offrig_core::spec::pod_is_stopped(&pod.desired_status);
                    if stopped_past_deadline {
                        p["self_stop"] = json!(offrig_core::spec::SELF_STOP_STOPPED_LINE);
                    }
                    plan_updates.push((pid, stopped_past_deadline));
                }
            }
        }
        let plan_pods: Vec<&str> = plan_pod_ids.iter().map(String::as_str).collect();
        let planned_of = |id: &str| -> Option<u32> {
            open_plans
                .iter()
                .find(|plan| plan["pod_id"].as_str() == Some(id))
                .and_then(|plan| plan["planned_gpu_count"].as_u64())
                .and_then(|n| u32::try_from(n).ok())
        };
        let mut count_warnings = Vec::new();
        let ours: Vec<Value> = scan
            .ours
            .iter()
            .map(|p| {
                let count = planning::describe_gpu_count(
                    p,
                    planned_of(&p.id),
                    planning::MeasuredGpus::NotRead,
                );
                count_warnings.extend(count.warnings.iter().cloned());
                json!({
                    "name": p.name,
                    "id": p.id,
                    "status": p.desired_status,
                    "cost_per_hr": p.cost_per_hr,
                    "gpu": p.gpu_type(),
                    "host_cuda": p.host_cuda(),
                    "gpu_count": count.gpu_count,
                    "gpus": count.gpus,
                    "planned_gpu_count": count.planned_gpu_count,
                    "gpu_mismatch": count.gpu_mismatch,
                    "gpu_mismatch_source": count.gpu_mismatch_source.map(|s| s.as_str()),
                })
            })
            .collect();
        let others = scan.split;
        let sibling_pods: Vec<Value> = others
            .siblings
            .iter()
            .map(siblings::Sibling::to_json)
            .collect();
        let foreign_names: Vec<&str> = others.foreign.iter().map(|p| p.name.as_str()).collect();
        let stale = handoffs
            .iter()
            .filter(|h| store::is_stale(h, now, STALE_SECS))
            .count();
        let count = |st: store::State| handoffs.iter().filter(|h| h.state == st).count();
        let next = if budget.cap <= 0.0 {
            "no budget is set; ask the human to run `offrig budget <usd>` before planning a paid session".to_string()
        } else if !journal.is_empty() {
            format!(
                "{} side effect(s) never recorded an outcome; check pods before launching",
                journal.len()
            )
        } else if stale > 0 {
            format!("{stale} handoff(s) are past the {STALE_SECS}s timeout")
        } else if let Some(pod) = open_plans.iter().find_map(|p| p["pod_id"].as_str()) {
            format!(
                "a session is live on pod {pod} and billing: run the queue with offrig_run (offrig_ask for a single turn), then offrig_shutdown"
            )
        } else if count(store::State::Running) + count(store::State::Dispatched) > 0 {
            "handoffs are in flight with no live session: close each with offrig_handoffs (complete, invalid or fail)".into()
        } else if count(store::State::Review) > 0 {
            format!(
                "{} handoff(s) wait in review: read each with offrig_handoffs action=output, then complete, invalid or retry",
                count(store::State::Review)
            )
        } else if !ready.is_empty() {
            "handoffs are ready; plan a session or work them".into()
        } else if has_brief {
            "queue handoffs, each with an acceptance check".into()
        } else {
            "record the project brief and constraints, then queue handoffs".into()
        };
        // A card count other than the plan's is reported here. Nothing is shut down
        // for it: the human or the coordinator decides.
        let next = if count_warnings.is_empty() {
            next
        } else {
            format!(
                "WARNING, read before using this pod: {} Then: {next}",
                count_warnings.join(" ")
            )
        };
        let watchdog_warnings: Vec<String> = open_plans
            .iter()
            .filter_map(|p| {
                let err = p["watchdog_error"].as_str()?;
                let pid = p["plan_id"].as_i64()?;
                let prof = p["profile"].as_str().unwrap_or("unknown");
                Some(format!(
                    "plan {pid} ({prof}): watchdog is NOT guarding ({err})"
                ))
            })
            .collect();
        let unguarded_has_pod = open_plans
            .iter()
            .any(|p| p["watchdog_error"].is_string() && p["pod_id"].is_string());
        let next = if watchdog_warnings.is_empty() {
            next
        } else if unguarded_has_pod {
            format!(
                "WARNING, watchdog is not guarding: {}. Set RUNPOD_API_KEY and shut down before spending more. Then: {next}",
                watchdog_warnings.join("; ")
            )
        } else {
            format!(
                "WARNING, watchdog is not guarding: {}. Set RUNPOD_API_KEY before relaunching or close the plan. Then: {next}",
                watchdog_warnings.join("; ")
            )
        };
        let self_stop_warnings: Vec<String> = open_plans
            .iter()
            .filter_map(|p| {
                let w = offrig_core::spec::self_stop_warning(p["self_stop"].as_str())?;
                let pid = p["plan_id"].as_i64()?;
                let prof = p["profile"].as_str().unwrap_or("unknown");
                Some(format!("plan {pid} ({prof}): {w}"))
            })
            .collect();
        let next = if self_stop_warnings.is_empty() {
            next
        } else if self_stop_warnings
            .iter()
            .any(|w| w.contains("STOPPED NOT TERMINATED"))
        {
            format!(
                "WARNING, pod STOPPED NOT TERMINATED (volume still billing): {}. Run offrig_shutdown to terminate the pod. Then: {next}",
                self_stop_warnings.join("; ")
            )
        } else if self_stop_warnings.iter().any(|w| w.contains("UNAVAILABLE")) {
            format!(
                "WARNING, on-pod self-stop is unavailable: {}. Keep the host watchdog running until offrig_shutdown. Then: {next}",
                self_stop_warnings.join("; ")
            )
        } else {
            format!(
                "WARNING, self-stop status unknown: {}. Keep the host watchdog running until offrig_shutdown. Then: {next}",
                self_stop_warnings.join("; ")
            )
        };
        let closing_launch_ids: Vec<String> = closing_creates
            .iter()
            .map(|(pid, jid)| format!("plan {pid} (journal {jid})"))
            .collect();
        let next = if closing_launch_ids.is_empty() {
            next
        } else {
            format!(
                "WARNING, shutdown closed plan(s) while create_pod was still in flight ({}); a pod may exist and will be terminated on arrival without attaching. Then: {next}",
                closing_launch_ids.join(", ")
            )
        };
        let mut unknown_create_pods: Vec<Value> = Vec::new();
        let mut cleared_unknown_keys: Vec<String> = Vec::new();
        let mut covered_unknown_plans = std::collections::BTreeSet::new();
        for (key, val) in &unknown_settings {
            let Ok(warn) = serde_json::from_str::<watchdog::UnknownCreateWarning>(val) else {
                continue;
            };
            covered_unknown_plans.insert(warn.plan_id);
            let live_candidates: Vec<Value> = warn
                .candidates
                .iter()
                .filter(|c| {
                    if remote_note.is_some() {
                        return true;
                    }
                    !plan_pods.contains(&c.id.as_str())
                        && pods
                            .iter()
                            .any(|p| p.id == c.id && p.desired_status != "TERMINATED")
                })
                .map(|c| json!({ "id": c.id, "name": c.name }))
                .collect();
            if live_candidates.is_empty() && remote_note.is_none() {
                cleared_unknown_keys.push(key.clone());
                continue;
            }
            if !live_candidates.is_empty() {
                unknown_create_pods.push(json!({
                    "plan_id": warn.plan_id,
                    "profile": warn.profile,
                    "lane": warn.lane,
                    "candidates": live_candidates,
                }));
            }
        }
        if remote_note.is_none() {
            for (uplan, _jid, _outcome, ulane) in &unknown_closed {
                if covered_unknown_plans.contains(&uplan.id) {
                    continue;
                }
                let ucfg = watchdog::cfg_in_plan_lane(&self.ctx.base, ulane.as_deref());
                let live_candidates: Vec<Value> = pods
                    .iter()
                    .filter(|p| {
                        p.desired_status != "TERMINATED"
                            && !plan_pods.contains(&p.id.as_str())
                            && ucfg.owns_pod(&p.name)
                            && p.created_at_unix()
                                .is_none_or(|ts| uplan.committed_at.is_none_or(|ca| ts >= ca))
                    })
                    .map(|p| json!({ "id": p.id, "name": p.name }))
                    .collect();
                if !live_candidates.is_empty() {
                    unknown_create_pods.push(json!({
                        "plan_id": uplan.id,
                        "profile": uplan.profile,
                        "lane": ulane,
                        "candidates": live_candidates,
                    }));
                }
            }
        }
        let mut persistence_warnings = Vec::new();
        if !plan_updates.is_empty() || !cleared_unknown_keys.is_empty() {
            match self
                .with_store(move |s| {
                    Ok(apply_status_persistence_updates(
                        s,
                        &plan_updates,
                        &cleared_unknown_keys,
                        now,
                    ))
                })
                .await
            {
                Ok(w) => persistence_warnings.extend(w),
                Err(e) => persist::record_error(
                    &mut persistence_warnings,
                    "persisting status updates",
                    &e,
                ),
            }
        }
        let unknown_create_summary: Vec<String> = unknown_create_pods
            .iter()
            .filter_map(|entry| {
                let pid = entry["plan_id"].as_i64()?;
                let cands = entry["candidates"]
                    .as_array()?
                    .iter()
                    .filter_map(|c| {
                        Some(format!("{} ({})", c["id"].as_str()?, c["name"].as_str()?))
                    })
                    .collect::<Vec<_>>();
                Some(format!("plan {pid}: {}", cands.join(", ")))
            })
            .collect();
        let next = if unknown_create_summary.is_empty() {
            next
        } else {
            format!(
                "WARNING, closed plan(s) had an abandoned create_pod whose outcome is unknown and candidate pod(s) may still be billing ({}); inspect and shut down any orphan pod. Then: {next}",
                unknown_create_summary.join("; ")
            )
        };
        let unresolved_dup_list: Vec<String> = unresolved_dups
            .iter()
            .map(|d| {
                format!(
                    "plan {} duplicate pod {} ({})",
                    d.plan_id, d.pod_id, d.outcome
                )
            })
            .collect();
        let next = if unresolved_dup_list.is_empty() {
            next
        } else {
            format!(
                "WARNING, duplicate pod delete failed and may still be billing: {}. Watchdog sweep will retry termination. Then: {next}",
                unresolved_dup_list.join("; ")
            )
        };
        let next = if persistence_warnings.is_empty() {
            next
        } else {
            format!(
                "WARNING, local database persistence failed ({}); check .offrig/offrig.db. Then: {next}",
                persistence_warnings.join("; ")
            )
        };
        let mut reply = json!({
            // A folder name, never the path: status output carries no local paths.
            "project": offrig_core::account::folder_name(&offrig_core::lanes::project_key(&self.project)),
            "lane": own_lane.as_ref().map(|l| json!({
                "tag": l.tag,
                "ssh_alias": l.ssh_alias,
                "tunnel_port": l.tunnel_port,
                "sidecar_port": l.sidecar_port(),
            })),
            "budget": budget_json_with_floor(&budget),
            "budgets": {
                "runpod": provider_budget_json(
                    &provider_budgets[0],
                    cap_sources[0],
                    account.as_ref().map(|a| a.client_balance),
                    remote_note.as_deref().unwrap_or("RunPod did not answer"),
                ),
                "openrouter": provider_budget_json(
                    &provider_budgets[1],
                    cap_sources[1],
                    or_balance.known(),
                    &or_balance.text(),
                ),
                "overall": {
                    "ceiling": has_ceiling,
                    "cap": round2(budget.cap),
                    "committed": round2(budget.committed),
                    "spent": round4(budget.spent),
                    "remaining": round4(budget.remaining),
                    "floor": round4(budget.floor()),
                },
            },
            // Caps are per project, money is per provider account: what every known
            // project's caps promise, against what the account holds.
            "account": {
                "runpod": account_json(
                    &account_totals[0],
                    account.as_ref().map(|a| a.client_balance),
                ),
                "openrouter": account_json(&account_totals[1], or_balance.known()),
                "notes": account_notes,
            },
            "uncounted": [account::UNCOUNTED_MANUAL],
            "runpod": {
                "balance": account.as_ref().map(|a| round2(a.client_balance)),
                "spend_per_hr": account.as_ref().map(|a| round2(a.current_spend_per_hr)),
                "runway_hours": account.as_ref().and_then(|a| a.runway_hours(0.0)).map(|h| (h * 10.0).round() / 10.0),
                "offrig_pods": ours,
                "sibling_pods": sibling_pods,
                "other_pods": foreign_names.len(),
                "other_pod_names": foreign_names,
                "note": remote_note,
            },
            "handoffs": {
                "pending": count(store::State::Pending),
                "in_flight": count(store::State::Dispatched) + count(store::State::Running),
                "complete": count(store::State::Complete),
                "review": count(store::State::Review),
                "blocked": count(store::State::InvalidOutput) + count(store::State::OwnershipViolation),
                "failed_or_timed_out": count(store::State::Failed) + count(store::State::TimedOut),
                "stale": stale,
            },
            "open_plans": open_plans,
            "watchdog_warnings": watchdog_warnings,
            "self_stop_warnings": self_stop_warnings,
            "unresolved_duplicate_pods": unresolved_dups.iter().map(|d| json!({
                "journal_id": d.journal_id,
                "plan_id": d.plan_id,
                "pod_id": d.pod_id,
                "outcome": d.outcome,
            })).collect::<Vec<_>>(),
            "closing_launches": closing_creates.iter().map(|(pid, jid)| json!({
                "plan_id": pid,
                "journal_id": jid,
            })).collect::<Vec<_>>(),
            "unknown_create_pods": unknown_create_pods,
            "openrouter_completions": completions,
            "unfinished_side_effects": journal.len(),
            "next_action": next,
        });
        persist::attach_warnings(&mut reply, &persistence_warnings);
        ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_persistence_updates_surface_sqlite_errors_instead_of_dropping_them() {
        let dir =
            std::env::temp_dir().join(format!("offrig-status-persist-err-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let db = dir.join("offrig.db");
        let store = Store::open(&db).expect("store");
        let conn = rusqlite::Connection::open(&db).expect("conn");
        conn.execute_batch("DROP TABLE settings;")
            .expect("drop settings");

        let warnings = apply_status_persistence_updates(
            &store,
            &[(7, true)],
            &["unknown_pods.7".to_string()],
            1_700_000_000,
        );
        assert_eq!(
            warnings.len(),
            3,
            "expected all 3 failed writes: {warnings:?}"
        );
        assert!(warnings[0].contains("recording last_seen for plan 7"));
        assert!(warnings[1].contains("recording self_stop for plan 7"));
        assert!(warnings[2].contains("clearing resolved unknown-create key unknown_pods.7"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_persistence_updates_succeed_cleanly_with_zero_warnings() {
        let store = Store::open_in_memory().expect("store");
        store.set_setting("unknown_pods.9", "{}").expect("seed");

        let warnings = apply_status_persistence_updates(
            &store,
            &[(9, true)],
            &["unknown_pods.9".to_string()],
            1_700_000_123,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(store.plan_last_seen(9).expect("read"), Some(1_700_000_123));
        assert_eq!(
            store.plan_self_stop(9).expect("read").as_deref(),
            Some(offrig_core::spec::SELF_STOP_STOPPED_LINE)
        );
        assert!(
            store
                .settings_with_prefix("unknown_pods.")
                .expect("read")
                .is_empty()
        );
    }
}
