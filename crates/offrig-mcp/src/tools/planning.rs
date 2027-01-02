//! `offrig_offers` and `offrig_plan` tool implementations.

use std::sync::Arc;

use offrig_core::planning;
use offrig_core::runpod::RunPod;
use offrig_core::store::{Budget, NewPlan, Plan, Store};
use rmcp::model::CallToolResult;
use serde_json::{Value, json};

use crate::Sidecar;
use crate::tools::args::{OffersArgs, PlanArgs};
use crate::tools::{budget_json, fail, fail_err, fail_internal, ok, round2};

pub(crate) enum PlanPersistErr {
    Create(offrig_core::Error),
    CudaList(offrig_core::Error),
    CudaFloor(offrig_core::Error),
    Lane(offrig_core::Error),
    Wait(offrig_core::Error),
    Disk(offrig_core::Error),
}

pub(crate) fn persist_plan_record(
    s: &Store,
    new_plan: NewPlan,
    cuda_versions: Option<&[String]>,
    min_cuda: Option<&str>,
    lane_tag: Option<&str>,
    req_wait: Option<u32>,
    container_disk_gb: Option<u32>,
) -> offrig_core::Result<Result<(Plan, Option<Budget>), PlanPersistErr>> {
    let plan = match s.create_plan(new_plan) {
        Ok(p) => p,
        Err(e) => return Ok(Err(PlanPersistErr::Create(e))),
    };
    if let Some(v) = cuda_versions {
        if let Err(e) = s.set_plan_cuda_versions(plan.id, v) {
            return Ok(Err(PlanPersistErr::CudaList(e)));
        }
    } else if let Some(v) = min_cuda
        && let Err(e) = s.set_plan_min_cuda(plan.id, v)
    {
        return Ok(Err(PlanPersistErr::CudaFloor(e)));
    }
    if let Some(tag) = lane_tag
        && let Err(e) = s.set_plan_lane(plan.id, tag)
    {
        return Ok(Err(PlanPersistErr::Lane(e)));
    }
    if let Some(m) = req_wait
        && let Err(e) = s.set_plan_wait_minutes(plan.id, m)
    {
        return Ok(Err(PlanPersistErr::Wait(e)));
    }
    if let Some(gb) = container_disk_gb
        && let Err(e) = s.set_plan_container_disk_gb(plan.id, gb)
    {
        return Ok(Err(PlanPersistErr::Disk(e)));
    }
    let budget = s.budget()?;
    Ok(Ok((plan, Some(budget))))
}

pub(crate) fn plan_persist_err_reply(err: PlanPersistErr) -> CallToolResult {
    match err {
        PlanPersistErr::Create(e) => fail_err(
            &e,
            "shorten max_hours or choose a cheaper profile; the cap itself is the human's to change",
        ),
        PlanPersistErr::CudaList(e) => fail_err(
            &e,
            "the plan could not record its CUDA list; nothing was spent, plan again",
        ),
        PlanPersistErr::CudaFloor(e) => fail_err(
            &e,
            "the plan could not record its CUDA floor; nothing was spent, plan again",
        ),
        PlanPersistErr::Lane(e) => fail_err(
            &e,
            "the plan could not record its lane; nothing was spent, plan again",
        ),
        PlanPersistErr::Wait(e) => fail_err(
            &e,
            "the plan could not record its wait; nothing was spent, plan again",
        ),
        PlanPersistErr::Disk(e) => fail_err(
            &e,
            "the plan could not record its container disk; nothing was spent, plan again",
        ),
    }
}

impl Sidecar {
    pub(crate) async fn handle_offers(&self, a: OffersArgs) -> CallToolResult {
        if a.gpu_count == 0 || a.gpu_count > 8 {
            return fail(
                "invalid_input",
                "gpu_count must be 1 to 8",
                "use 1 for the medium tier or 4 for frontier",
            );
        }
        let n = a.gpu_count;
        let res = tokio::task::spawn_blocking(move || RunPod::from_env()?.gpu_offers(n)).await;
        let offers = match res {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => return fail_err(&e, "check RUNPOD_API_KEY and network, then retry"),
            Err(e) => return fail_internal(&e, "retry"),
        };
        let min = a.min_vram_gb.unwrap_or(0);
        let list: Vec<Value> = offers
            .iter()
            .filter(|o| o.price_per_hr.is_some() && o.total_vram_gb() >= min)
            .take(15)
            .map(|o| json!({"gpu": o.id, "count": o.gpu_count, "vram_gb": o.total_vram_gb(), "usd_per_hr": o.price_per_hr, "stock": o.stock}))
            .collect();
        let next = if list.is_empty() {
            "nothing free at this count; a frontier plan can still wait for capacity when launched"
        } else {
            "pick a profile and call offrig_plan"
        };
        ok(json!({"offers": list, "next_action": next}))
    }

    pub(crate) async fn handle_plan(&self, a: PlanArgs) -> CallToolResult {
        let profile = match self.ctx.base.profile(&a.profile) {
            Ok(p) => p.clone(),
            Err(_) => {
                let names: Vec<&str> = self
                    .ctx
                    .base
                    .profiles
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect();
                return fail(
                    "not_found",
                    format!("no profile {:?}", a.profile),
                    format!("use one of: {}", names.join(", ")),
                );
            }
        };
        let container_disk_gb = match a.container_disk_gb.map(planning::validate_container_disk) {
            Some(Err(e)) => {
                return fail_err(&e, "pass a container_disk_gb of 1 to 2000, or leave it out");
            }
            Some(Ok(gb)) => Some(gb),
            None => None,
        };
        let count = profile.gpu_count;
        let dc = profile.data_center_id.clone();
        let offers_fut = tokio::task::spawn_blocking(move || {
            RunPod::from_env()?.gpu_offers_in(count, dc.as_deref())
        });
        let account_fut =
            tokio::task::spawn_blocking(|| RunPod::from_env().and_then(|rp| rp.account()));
        let (offers_res, account_res) = tokio::join!(offers_fut, account_fut);
        let offers = match offers_res {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                return fail_err(
                    &e,
                    "plans need live prices; check RUNPOD_API_KEY and network",
                );
            }
            Err(e) => return fail_internal(&e, "retry"),
        };
        let account = account_res.ok().and_then(Result::ok);
        // The GPUs the plan may rent and the price it is held to: the profile's list
        // narrowed by price, memory and fallback. The price is the dearest listed GPU
        // left (capped by max_price_hr), because RunPod takes the first type in
        // priority order that has capacity. The launch rents only from this list.
        let a_max_price = a.max_price_hr;
        let limits = planning::Limits {
            max_price_hr: a.max_price_hr,
            no_fallback: a.no_fallback.unwrap_or(false),
        };
        let choice = match planning::choose(&profile, &offers, &limits) {
            Ok(c) => c,
            Err(e) => {
                return fail_err(
                    &e,
                    "check offrig_offers, loosen max_price_hr or no_fallback, or plan a different profile; nothing was spent",
                );
            }
        };
        let (types, max_price) = (choice.gpu_types.clone(), choice.max_price_hr);
        let new_plan = NewPlan {
            profile: profile.name.clone(),
            gpu_count: count,
            gpu_types: types,
            max_hours: a.max_hours,
            max_price_hr: max_price,
            note: a.note,
        };
        // The project's lane is allocated here, the first time it plans a session.
        let own_ctx = Arc::clone(&self.ctx);
        let lane = match tokio::task::spawn_blocking(move || own_ctx.own()).await {
            Ok(Ok(l)) => l,
            Ok(Err(e)) => {
                return fail_err(
                    &e,
                    "the lane registry in offrig's config directory could not be updated; nothing was spent",
                );
            }
            Err(e) => return fail_internal(&e, "retry; nothing was spent"),
        };
        let cuda_versions = profile.cuda_versions.clone();
        let min_cuda = if cuda_versions.is_some() {
            None
        } else {
            profile.effective_min_cuda()
        };
        let wait_minutes = a.wait_minutes.unwrap_or(profile.wait_for_gpu_minutes);
        let cuda_versions_db = cuda_versions.clone();
        let min_cuda_db = min_cuda.clone();
        let lane_tag_db = lane.tag.clone();
        let req_wait = a.wait_minutes;
        let persisted = self
            .with_store(move |s| {
                persist_plan_record(
                    s,
                    new_plan,
                    cuda_versions_db.as_deref(),
                    min_cuda_db.as_deref(),
                    lane_tag_db.as_deref(),
                    req_wait,
                    container_disk_gb,
                )
            })
            .await;
        let (plan, budget) = match persisted {
            Ok(Ok(v)) => v,
            Ok(Err(err)) => return plan_persist_err_reply(err),
            Err(e) => return fail_err(&e, "check the project database; nothing was spent"),
        };
        // What this plan will create, so a session can confirm its lane before launching
        // without reading lanes.toml: the lane's ssh alias and the pod's name.
        let lane_cfg = self.ctx.base.in_lane(&lane).ok();
        let pod_name = lane_cfg.as_ref().map(|c| c.pod_name(&profile));
        let runway = account.as_ref().and_then(|ac| ac.runway_hours(max_price));
        ok(json!({
            "plan_id": plan.id,
            "lane": lane.tag,
            "ssh_alias": lane.ssh_alias,
            "pod_name": pod_name,
            "container_disk_gb": container_disk_gb.unwrap_or(profile.container_disk_gb),
            "container_disk_priced": false,
            "profile": plan.profile,
            "gpus": format!("{}x {}", plan.gpu_count, plan.gpu_types.join(" | ")),
            "max_price_hr": round2(plan.max_price_hr),
            "highest_listed_price_hr": round2(choice.highest_listed),
            "max_price_hr_requested": a_max_price,
            "no_fallback": limits.no_fallback,
            "min_vram_gb": profile.min_vram_gb,
            "min_cuda": min_cuda,
            "cuda_versions": cuda_versions,
            "cuda_runtime": profile.cuda_runtime,
            "cuda_note": profile.cuda_runtime.as_deref().and_then(offrig_core::config::runtime_note),
            "wait_minutes": wait_minutes,
            "left_out": choice.dropped.iter().map(|(t, w)| json!({"gpu": t, "why": w})).collect::<Vec<_>>(),
            "max_hours": plan.max_hours,
            "worst_case": round2(plan.worst_case),
            "budget": budget.as_ref().map(budget_json),
            "runpod_runway_hours_with_pod": runway.map(|h| (h * 10.0).round() / 10.0),
            "models": profile.models.iter().map(|m| m.name.clone()).collect::<Vec<_>>(),
            "next_action": "queue the handoffs, then offrig_launch with this plan_id when the work is ready",
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use offrig_core::config::Config;
    use offrig_core::lanes::{LaneCtx, Registry};

    fn sample_new_plan() -> NewPlan {
        NewPlan {
            profile: "job".into(),
            gpu_count: 1,
            gpu_types: vec!["NVIDIA RTX A6000".into()],
            max_hours: 1.0,
            max_price_hr: 0.5,
            note: Some("unit".into()),
        }
    }

    #[tokio::test]
    async fn offers_and_plan_reject_invalid_inputs_before_runpod() {
        let dir = std::env::temp_dir().join(format!("offrig-planning-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let ctx = LaneCtx::new(Config::default(), &dir, Registry::at(dir.join("cfg")));
        let sidecar = Sidecar::new(&dir, ctx);

        for bad_count in [0, 9] {
            let res = sidecar
                .handle_offers(OffersArgs {
                    gpu_count: bad_count,
                    min_vram_gb: None,
                })
                .await
                .structured_content
                .expect("structured");
            assert_eq!(res["code"], "invalid_input");
        }

        let bad_profile = sidecar
            .handle_plan(PlanArgs {
                profile: "no-such-profile".into(),
                max_hours: 1.0,
                note: None,
                max_price_hr: None,
                no_fallback: None,
                wait_minutes: None,
                container_disk_gb: None,
            })
            .await
            .structured_content
            .expect("structured");
        assert_eq!(bad_profile["code"], "not_found");

        let bad_disk = sidecar
            .handle_plan(PlanArgs {
                profile: "job".into(),
                max_hours: 1.0,
                note: None,
                max_price_hr: None,
                no_fallback: None,
                wait_minutes: None,
                container_disk_gb: Some(9999),
            })
            .await
            .structured_content
            .expect("structured");
        assert_eq!(bad_disk["ok"], false);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persist_plan_record_covers_success_and_all_persistence_error_branches() {
        let dir =
            std::env::temp_dir().join(format!("offrig-plan-persist-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let db = dir.join("offrig.db");
        let store = Store::open(&db).expect("store");

        // Cap is 0 -> PlanPersistErr::Create
        let err = match persist_plan_record(&store, sample_new_plan(), None, None, None, None, None)
            .expect("outer ok")
        {
            Err(e) => e,
            Ok(_) => panic!("must fail without budget"),
        };
        assert_eq!(
            plan_persist_err_reply(err).structured_content.expect("s")["ok"],
            false
        );

        // Set cap -> happy path with cuda_versions, lane, wait, disk
        store.set_budget_cap(50.0).expect("cap");
        let cuda_list = vec!["12.8".to_string()];
        let (plan, budget) = persist_plan_record(
            &store,
            sample_new_plan(),
            Some(&cuda_list),
            None,
            Some("alpha"),
            Some(10),
            Some(100),
        )
        .expect("outer ok")
        .ok()
        .expect("inner ok");
        assert!(plan.id > 0);
        assert!(budget.is_some());

        // Happy path with min_cuda
        let (plan2, _) = persist_plan_record(
            &store,
            sample_new_plan(),
            None,
            Some("12.4"),
            None,
            None,
            None,
        )
        .expect("outer ok")
        .ok()
        .expect("inner ok");
        assert!(plan2.id > plan.id);

        // Drop settings so create_plan triggers PlanPersistErr::Create
        let conn = rusqlite::Connection::open(&db).expect("conn");
        conn.execute_batch("DROP TABLE settings;")
            .expect("drop settings");
        let create_err =
            match persist_plan_record(&store, sample_new_plan(), None, None, None, None, None)
                .expect("outer ok")
            {
                Err(e) => e,
                Ok(_) => panic!("expected Create error"),
            };
        let create_reply = plan_persist_err_reply(create_err)
            .structured_content
            .expect("structured");
        assert_eq!(create_reply["ok"], false);

        // Verify plan_persist_err_reply formats every metadata persistence variant cleanly
        let sample_err = || {
            store
                .set_plan_lane(1, "alpha")
                .expect_err("settings dropped")
        };
        let variants = [
            (PlanPersistErr::CudaList(sample_err()), "CUDA list"),
            (PlanPersistErr::CudaFloor(sample_err()), "CUDA floor"),
            (PlanPersistErr::Lane(sample_err()), "lane"),
            (PlanPersistErr::Wait(sample_err()), "wait"),
            (PlanPersistErr::Disk(sample_err()), "container disk"),
        ];
        for (err, expect_hint) in variants {
            let reply = plan_persist_err_reply(err)
                .structured_content
                .expect("structured");
            assert_eq!(reply["ok"], false);
            assert!(
                reply["next_action"]
                    .as_str()
                    .is_some_and(|s| s.contains(expect_hint)),
                "expected {expect_hint} in {reply}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
