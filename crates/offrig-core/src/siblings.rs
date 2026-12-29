//! Other lanes' pods, made identifiable (issue #26).
//!
//! offrig names its pods `offrig-<tag>-<profile>` (a project lane) or `offrig-<profile>`
//! (the plain lane of the CLI, the app and Zed). The lane registry maps each tag to a
//! project, so a pod that is not this lane's can still be named: which lane, which
//! project, and, read from that project's own store, which plan holds it, what it is
//! for and when it ends.
//!
//! The read is strictly read-only (see [`Store::open_read_only`]): nothing in another
//! lane is created, migrated or changed, and a store that cannot be read degrades to a
//! note on that pod, never to a failed status.

use std::collections::HashMap;
use std::path::Path;

use serde_json::{Value, json};

use crate::account::{self, AccountTotals, Scope, folder_name};
use crate::config::Config;
use crate::cost::iso_utc;
use crate::error::Error;
use crate::lanes::{Lane, project_key};
use crate::runpod::Pod;
use crate::store::{Budget, Plan, Provider, ReadSkip, Store};

/// The lane label of the CLI, the app and Zed.
pub const PLAIN: &str = "plain";

/// A sibling project's open plan, as its own store records it.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenPlan {
    pub plan_id: i64,
    pub profile: String,
    /// How many GPUs the plan asked for.
    pub gpu_count: u32,
    pub note: Option<String>,
    /// When the plan's time is up (unix seconds), once its worst case is committed.
    pub deadline: Option<i64>,
    /// The worst case the plan committed against its budget, in USD.
    pub committed_worst_case: f64,
    /// Recorded watchdog failure when the plan's watchdog is not guarding.
    pub watchdog_error: Option<String>,
}

impl OpenPlan {
    fn of(p: &Plan, watchdog_error: Option<String>) -> Self {
        OpenPlan {
            plan_id: p.id,
            profile: p.profile.clone(),
            gpu_count: p.gpu_count,
            note: p.note.clone(),
            deadline: p.deadline(),
            committed_worst_case: p.worst_case,
            watchdog_error,
        }
    }
}

/// What reading a sibling's store showed.
#[derive(Debug, Clone, PartialEq)]
pub enum PlanView {
    Open(OpenPlan),
    /// The store opened and holds no committed plan.
    NoOpenPlan,
    /// The plain lane belongs to no one project, so there is no store to read.
    NoProject,
    /// The store is missing, locked, corrupt or from a different offrig.
    Unreadable(String),
}

/// One pod in another lane.
#[derive(Debug, Clone, PartialEq)]
pub struct Sibling {
    /// The lane's tag, or `plain`.
    pub lane: String,
    /// The project path the registry maps the lane to; `None` for the plain lane.
    pub project: Option<String>,
    pub pod: Pod,
    pub plan: PlanView,
}

impl Sibling {
    /// One line for a terminal: the lane, its project, and what its plan says.
    pub fn summary(&self) -> String {
        let who = match &self.project {
            Some(p) => format!("lane {}, project {p}", self.lane),
            None => format!("lane {}", self.lane),
        };
        match &self.plan {
            PlanView::Open(p) => format!(
                "{who}: plan {}{}, ends {}, worst case ${:.2}{}",
                p.plan_id,
                p.note
                    .as_deref()
                    .map_or(String::new(), |n| format!(" ({n})")),
                p.deadline.map_or("at no set time".into(), iso_utc),
                p.committed_worst_case,
                p.watchdog_error
                    .as_deref()
                    .map_or(String::new(), |e| format!(
                        ", WARNING: watchdog not guarding ({e})"
                    )),
            ),
            PlanView::NoOpenPlan => format!("{who}: its store has no open plan"),
            PlanView::NoProject => format!("{who}: belongs to no one project"),
            PlanView::Unreadable(why) => format!("{who}: its store could not be read ({why})"),
        }
    }

    pub fn to_json(&self) -> Value {
        let (plan, note) = match &self.plan {
            PlanView::Open(p) => (
                json!({
                    "plan_id": p.plan_id,
                    "profile": p.profile,
                    "note": p.note,
                    "deadline": p.deadline.map(iso_utc),
                    "committed_worst_case": (p.committed_worst_case * 100.0).round() / 100.0,
                    "watchdog_guarding": p.watchdog_error.is_none(),
                    "watchdog_error": p.watchdog_error,
                }),
                Value::Null,
            ),
            PlanView::NoOpenPlan => (Value::Null, json!("that project's store has no open plan")),
            PlanView::NoProject => (
                Value::Null,
                json!("the plain lane belongs to no one project; there is no plan to read"),
            ),
            PlanView::Unreadable(why) => (
                Value::Null,
                json!(format!("that project's store could not be read: {why}")),
            ),
        };
        let planned = match &self.plan {
            PlanView::Open(p) => Some(p.gpu_count),
            _ => None,
        };
        // Status does not ssh into another project's pod. The count is the record's.
        let count = crate::planning::describe_gpu_count(
            &self.pod,
            planned,
            crate::planning::MeasuredGpus::NotRead,
        );
        json!({
            "lane": self.lane,
            "project": self.project,
            "pod": self.pod.name,
            "pod_id": self.pod.id,
            "gpu": self.pod.gpu_type(),
            "gpu_count": count.gpu_count,
            "gpus": count.gpus,
            "planned_gpu_count": count.planned_gpu_count,
            "gpu_mismatch": count.gpu_mismatch,
            "gpu_mismatch_source": count.gpu_mismatch_source.map(|s| s.as_str()),
            "cost_per_hr": self.pod.cost_per_hr,
            "status": self.pod.desired_status,
            "plan": plan,
            "plan_note": note,
        })
    }
}

/// The pods split three ways: this lane's are not here (the caller took them out).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Split {
    /// Pods named for another lane, with that lane's plan read from its store.
    pub siblings: Vec<Sibling>,
    /// Pods offrig did not create (or cannot place in a lane).
    pub foreign: Vec<Pod>,
}

/// The lane a pod name belongs to: the tag (or `plain`) and the project the registry
/// gives it. Exact names only: some configured profile's name in that lane.
pub fn lane_of(
    name: &str,
    base: &Config,
    lanes: &[(String, Lane)],
) -> Option<(String, Option<String>)> {
    for (project, lane) in lanes {
        let Some(tag) = lane.tag.as_deref() else {
            continue;
        };
        if base
            .profiles
            .iter()
            .any(|p| name == format!("offrig-{tag}-{}", p.name))
        {
            return Some((tag.to_string(), Some(project.clone())));
        }
    }
    base.profiles
        .iter()
        .any(|p| name == format!("offrig-{}", p.name))
        .then(|| (PLAIN.to_string(), None))
}

/// Read one pod's open plan from an already-open read-only sibling store.
pub fn read_plan_from_store(store: &Store, pod_id: &str) -> PlanView {
    match store.open_plans() {
        Err(e) => PlanView::Unreadable(crate::error::chain(&e)),
        Ok(open) => {
            let chosen = open
                .iter()
                .find(|p| p.pod_id.as_deref() == Some(pod_id))
                .or_else(|| open.first())
                .cloned();
            match chosen {
                Some(p) => {
                    let err = crate::watchdog::failure(store, p.id).ok().flatten();
                    PlanView::Open(OpenPlan::of(&p, err))
                }
                None => PlanView::NoOpenPlan,
            }
        }
    }
}

/// Read a project's open plan, strictly read-only. `pod_id` picks the plan that holds
/// that pod when the store has several open plans.
pub fn read_plan(project: &Path, pod_id: &str) -> PlanView {
    let db = project.join(".offrig").join("offrig.db");
    match Store::open_read_only_classified(&db) {
        Err((ReadSkip::NoStore, _)) => {
            PlanView::Unreadable("no offrig store at that project".into())
        }
        Err((_, e)) => PlanView::Unreadable(crate::error::chain(&e)),
        Ok(s) => read_plan_from_store(&s, pod_id),
    }
}

/// Result of a single-pass cross-project status scan: registry reads, this lane's own
/// pods, both providers' account totals, and every sibling/foreign pod.
#[derive(Debug, Clone)]
pub struct StatusScan {
    pub own_lane: Option<Lane>,
    pub lanes: Vec<(String, Lane)>,
    pub ours: Vec<Pod>,
    pub account_totals: [AccountTotals; 2],
    pub account_notes: Vec<String>,
    pub split: Split,
}

/// Read the registries once and open each sibling project database AT MOST ONCE to
/// gather both providers' account totals AND every sibling pod's open plan.
pub fn scan_status(
    base: &Config,
    scope: &Scope,
    current_budgets: [Budget; 2],
    pods: Vec<Pod>,
    plan_pod_ids: &[String],
) -> StatusScan {
    scan_status_with(
        base,
        scope,
        current_budgets,
        pods,
        plan_pod_ids,
        Store::open_read_only_classified,
    )
}

/// As [`scan_status`], with the read-only store opener injected for testing.
pub fn scan_status_with<F>(
    base: &Config,
    scope: &Scope,
    current_budgets: [Budget; 2],
    pods: Vec<Pod>,
    plan_pod_ids: &[String],
    mut open: F,
) -> StatusScan
where
    F: FnMut(&Path) -> std::result::Result<Store, (ReadSkip, Error)>,
{
    let projects_res = scope.projects.all_if_present();
    let lanes_res = scope.lanes.all_if_present();
    let lanes = match &lanes_res {
        Ok(v) => v.clone(),
        Err(_) => Vec::new(),
    };
    let (keys, account_notes) = scope.collect(projects_res, lanes_res);
    let me = project_key(&scope.current);
    let own_lane = lanes.iter().find(|(p, _)| *p == me).map(|(_, l)| l.clone());
    let own_cfg = own_lane.as_ref().and_then(|l| base.in_lane(l).ok());

    let mut ours = Vec::new();
    let mut not_ours = Vec::new();
    for pod in pods {
        let is_mine = plan_pod_ids.iter().any(|id| id == &pod.id)
            || own_cfg.as_ref().is_some_and(|c| c.owns_pod(&pod.name));
        if is_mine {
            ours.push(pod);
        } else {
            not_ours.push(pod);
        }
    }

    // Classify every non-local pod before opening any sibling DB, so we know which
    // project keys need both budgets AND open plans in one pass.
    enum PodSlot {
        Sibling {
            lane: String,
            project: Option<String>,
            pod: Pod,
        },
        Foreign(Pod),
    }
    let mut slots = Vec::with_capacity(not_ours.len());
    let mut sibling_pod_projects: HashMap<String, Vec<String>> = HashMap::new();
    for pod in not_ours {
        match lane_of(&pod.name, base, &lanes) {
            Some((lane, project)) => {
                if let Some(proj) = &project {
                    sibling_pod_projects
                        .entry(proj.clone())
                        .or_default()
                        .push(pod.id.clone());
                }
                slots.push(PodSlot::Sibling { lane, project, pod });
            }
            None => slots.push(PodSlot::Foreign(pod)),
        }
    }

    let mut totals = [
        AccountTotals {
            provider: Provider::RunPod,
            projects: 0,
            caps: 0.0,
            committed: 0.0,
            spent: 0.0,
            unspent: 0.0,
            skipped: Vec::new(),
        },
        AccountTotals {
            provider: Provider::OpenRouter,
            projects: 0,
            caps: 0.0,
            committed: 0.0,
            spent: 0.0,
            unspent: 0.0,
            skipped: Vec::new(),
        },
    ];
    let record_budget =
        |t: &mut AccountTotals, key: &str, got: std::result::Result<Budget, ReadSkip>| match got {
            Ok(b) => {
                t.projects += 1;
                t.caps += b.cap;
                t.committed += b.committed;
                t.spent += b.spent;
                t.unspent += b.remaining;
            }
            Err(why) => t.skipped.push((folder_name(key), why)),
        };

    // Map `(project_key, pod_id) -> PlanView`, populated in the same single open per sibling DB.
    let mut plan_views: HashMap<(String, String), PlanView> = HashMap::new();

    for key in &keys {
        if key == &me {
            record_budget(&mut totals[0], key, Ok(current_budgets[0]));
            record_budget(&mut totals[1], key, Ok(current_budgets[1]));
            continue;
        }
        let db = Path::new(key).join(".offrig").join("offrig.db");
        let pod_ids = sibling_pod_projects.remove(key);
        match open(&db) {
            Ok(store) => {
                let rp = account::budget_for_retry(&store, Provider::RunPod);
                let or = account::budget_for_retry(&store, Provider::OpenRouter);
                record_budget(&mut totals[0], key, rp);
                record_budget(&mut totals[1], key, or);
                if let Some(pids) = pod_ids {
                    match store.open_plans() {
                        Err(e) => {
                            let view = PlanView::Unreadable(crate::error::chain(&e));
                            for pid in pids {
                                plan_views.insert((key.clone(), pid), view.clone());
                            }
                        }
                        Ok(open_plans) => {
                            for pid in pids {
                                let chosen = open_plans
                                    .iter()
                                    .find(|p| p.pod_id.as_deref() == Some(pid.as_str()))
                                    .or_else(|| open_plans.first());
                                let view = match chosen {
                                    Some(p) => {
                                        let err =
                                            crate::watchdog::failure(&store, p.id).ok().flatten();
                                        PlanView::Open(OpenPlan::of(p, err))
                                    }
                                    None => PlanView::NoOpenPlan,
                                };
                                plan_views.insert((key.clone(), pid), view);
                            }
                        }
                    }
                }
            }
            Err((skip, err)) => {
                record_budget(&mut totals[0], key, Err(skip));
                record_budget(&mut totals[1], key, Err(skip));
                if let Some(pids) = pod_ids {
                    let view = match skip {
                        ReadSkip::NoStore => {
                            PlanView::Unreadable("no offrig store at that project".into())
                        }
                        _ => PlanView::Unreadable(crate::error::chain(&err)),
                    };
                    for pid in pids {
                        plan_views.insert((key.clone(), pid), view.clone());
                    }
                }
            }
        }
    }

    let mut split = Split::default();
    for slot in slots {
        match slot {
            PodSlot::Foreign(p) => split.foreign.push(p),
            PodSlot::Sibling { lane, project, pod } => {
                let plan = match &project {
                    Some(proj) => plan_views
                        .remove(&(proj.clone(), pod.id.clone()))
                        .unwrap_or_else(|| PlanView::Unreadable("store was not scanned".into())),
                    None => PlanView::NoProject,
                };
                split.siblings.push(Sibling {
                    lane,
                    project,
                    pod,
                    plan,
                });
            }
        }
    }

    StatusScan {
        own_lane,
        lanes,
        ours,
        account_totals: totals,
        account_notes,
        split,
    }
}

/// Sort the pods that are not this lane's into sibling lanes' pods and foreign ones.
pub fn split(pods: Vec<Pod>, base: &Config, lanes: &[(String, Lane)]) -> Split {
    let mut out = Split::default();
    for pod in pods {
        match lane_of(&pod.name, base, lanes) {
            Some((lane, project)) => {
                let plan = match &project {
                    Some(p) => read_plan(Path::new(p), &pod.id),
                    None => PlanView::NoProject,
                };
                out.siblings.push(Sibling {
                    lane,
                    project,
                    pod,
                    plan,
                });
            }
            None => out.foreign.push(pod),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::NewPlan;

    fn lane(tag: &str) -> Lane {
        Lane {
            tag: Some(tag.into()),
            ssh_alias: format!("offrig-{tag}"),
            tunnel_port: 11500,
        }
    }

    fn pod(id: &str, name: &str) -> Pod {
        serde_json::from_value(
            json!({"id": id, "name": name, "desiredStatus": "RUNNING", "costPerHr": 1.5}),
        )
        .expect("pod")
    }

    fn temp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("offrig-sib-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("dir");
        d
    }

    fn plan(s: &Store, note: &str, pod_id: &str) -> i64 {
        let p = s
            .create_plan(NewPlan {
                profile: "job".into(),
                gpu_count: 1,
                gpu_types: vec![],
                max_hours: 2.0,
                max_price_hr: 2.0,
                note: Some(note.into()),
            })
            .expect("plan");
        s.commit_plan(p.id).expect("commit");
        s.attach_pod(p.id, pod_id).expect("attach");
        p.id
    }

    #[test]
    fn a_pod_name_is_placed_by_exact_lane_and_profile() {
        let base = Config::default();
        let lanes = vec![("/p/a".to_string(), lane("alpha"))];
        let of = |n: &str| lane_of(n, &base, &lanes);
        assert_eq!(
            of("offrig-alpha-job"),
            Some(("alpha".into(), Some("/p/a".into())))
        );
        assert_eq!(of("offrig-small"), Some((PLAIN.into(), None)));
        // Close to a lane's names, but not exactly one: not placed.
        assert_eq!(of("offrig-alpha-nope"), None);
        assert_eq!(of("offrig-beta-job"), None);
        assert_eq!(of("offrig-alpha"), None);
        assert_eq!(of("somebody-elses"), None);
        assert_eq!(of("offrig-stage-small"), None);
    }

    #[test]
    fn split_reads_each_siblings_plan_and_leaves_foreign_pods_as_pods() {
        let base = Config::default();
        let a = temp("a");
        let s = Store::open(&a.join(".offrig").join("offrig.db")).expect("store");
        s.set_budget_cap(100.0).expect("cap");
        let id = plan(&s, "render the trailer", "pa");
        drop(s);
        let b = temp("b");
        let lanes = vec![
            (a.to_string_lossy().into_owned(), lane("alpha")),
            (b.to_string_lossy().into_owned(), lane("beta")),
        ];
        let out = split(
            vec![
                pod("pa", "offrig-alpha-job"),
                pod("pb", "offrig-beta-job"),
                pod("pc", "offrig-small"),
                pod("pd", "other"),
            ],
            &base,
            &lanes,
        );
        assert_eq!(out.foreign.len(), 1);
        assert_eq!(out.foreign[0].name, "other");
        assert_eq!(out.siblings.len(), 3);
        let PlanView::Open(p) = &out.siblings[0].plan else {
            panic!("alpha's plan: {:?}", out.siblings[0].plan);
        };
        assert_eq!(
            (p.plan_id, p.note.as_deref()),
            (id, Some("render the trailer"))
        );
        assert_eq!(p.committed_worst_case, 4.44);
        assert!(p.deadline.is_some());
        let j = out.siblings[0].to_json();
        assert_eq!(j["lane"], "alpha");
        assert_eq!(j["plan"]["plan_id"], id);
        assert_eq!(j["plan"]["committed_worst_case"], 4.44);
        assert!(
            j["plan"]["deadline"]
                .as_str()
                .is_some_and(|d| d.ends_with('Z'))
        );
        assert!(matches!(out.siblings[1].plan, PlanView::Unreadable(_)));
        assert!(
            out.siblings[1].to_json()["plan_note"]
                .as_str()
                .is_some_and(|n| n.contains("could not be read"))
        );
        assert_eq!(out.siblings[2].plan, PlanView::NoProject);
        let line = out.siblings[0].summary();
        assert!(
            line.starts_with("lane alpha, project ")
                && line.contains(&format!("plan {id} (render the trailer), ends 20"))
                && line.ends_with("worst case $4.44"),
            "{line}"
        );
        assert!(out.siblings[1].summary().contains("could not be read"));
        assert_eq!(
            out.siblings[2].summary(),
            "lane plain: belongs to no one project"
        );
        assert_eq!(out.siblings[2].lane, PLAIN);
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn the_plan_holding_the_pod_wins_among_several_open_plans() {
        let dir = temp("several");
        let s = Store::open(&dir.join(".offrig").join("offrig.db")).expect("store");
        s.set_budget_cap(100.0).expect("cap");
        let _first = plan(&s, "first", "p-first");
        let second = plan(&s, "second", "p-second");
        drop(s);
        let view = |pod: &str| read_plan(&dir, pod);
        let PlanView::Open(p) = view("p-second") else {
            panic!("open plan");
        };
        assert_eq!(p.plan_id, second);
        // A pod no plan holds falls back to the first open plan.
        let PlanView::Open(p) = view("unknown") else {
            panic!("open plan");
        };
        assert_eq!(p.note.as_deref(), Some("first"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_store_has_no_open_plan_and_a_closed_plan_is_not_open() {
        let dir = temp("empty");
        let s = Store::open(&dir.join(".offrig").join("offrig.db")).expect("store");
        s.set_budget_cap(100.0).expect("cap");
        assert_eq!(read_plan(&dir, "x"), PlanView::NoOpenPlan);
        let id = plan(&s, "done", "x");
        s.close_plan(id, 0.0).expect("close");
        drop(s);
        assert_eq!(read_plan(&dir, "x"), PlanView::NoOpenPlan);
        assert!(
            Sibling {
                lane: "a".into(),
                project: Some("/p".into()),
                pod: pod("x", "offrig-a-job"),
                plan: PlanView::NoOpenPlan,
            }
            .to_json()["plan_note"]
                .as_str()
                .is_some_and(|n| n.contains("no open plan"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_plan_without_a_deadline_or_note_still_has_a_line() {
        let s = Sibling {
            lane: "a".into(),
            project: Some("/p".into()),
            pod: pod("x", "offrig-a-job"),
            plan: PlanView::Open(OpenPlan {
                plan_id: 4,
                profile: "job".into(),
                gpu_count: 1,
                note: None,
                deadline: None,
                committed_worst_case: 1.0,
                watchdog_error: None,
            }),
        };
        assert_eq!(
            s.summary(),
            "lane a, project /p: plan 4, ends at no set time, worst case $1.00"
        );
        let row = s.to_json();
        assert!(row["plan"]["deadline"].is_null());
        // The record omitted the count and nothing was measured, so the flag is
        // unknown. false would read as a confirmed match.
        assert!(row["gpu_count"].is_null());
        assert_eq!(row["planned_gpu_count"], 1);
        assert!(row["gpu_mismatch"].is_null());
        assert!(row["gpu_mismatch_source"].is_null());
        let none = Sibling {
            plan: PlanView::NoOpenPlan,
            ..s
        };
        assert_eq!(
            none.summary(),
            "lane a, project /p: its store has no open plan"
        );
        let unguarded = Sibling {
            lane: "a".into(),
            project: Some("/p".into()),
            pod: pod("x", "offrig-a-job"),
            plan: PlanView::Open(OpenPlan {
                plan_id: 4,
                profile: "job".into(),
                gpu_count: 1,
                note: None,
                deadline: None,
                committed_worst_case: 1.0,
                watchdog_error: Some("no key".into()),
            }),
        };
        assert_eq!(
            unguarded.summary(),
            "lane a, project /p: plan 4, ends at no set time, worst case $1.00, WARNING: watchdog not guarding (no key)"
        );
        let ujson = unguarded.to_json();
        assert_eq!(ujson["plan"]["watchdog_guarding"], false);
        assert_eq!(ujson["plan"]["watchdog_error"], "no key");
    }

    /// A v4 side-car reads a sibling's v3 store normally (a read-only view never
    /// migrates), and a store newer than this offrig knows is "unreadable", never an
    /// error: the same check is what makes a v3 side-car report a v4 sibling that way.
    #[test]
    fn an_older_sibling_store_reads_and_a_newer_one_is_unreadable() {
        let dir = temp("v3");
        let db = dir.join(".offrig").join("offrig.db");
        std::fs::create_dir_all(db.parent().expect("parent")).expect("dir");
        {
            let c = rusqlite::Connection::open(&db).expect("open");
            c.execute_batch(
                "CREATE TABLE plans (id INTEGER PRIMARY KEY, profile TEXT NOT NULL, gpu_count INTEGER NOT NULL,
                   gpu_types TEXT NOT NULL, max_hours REAL NOT NULL, max_price_hr REAL NOT NULL, worst_case REAL NOT NULL,
                   state TEXT NOT NULL DEFAULT 'planned', pod_id TEXT, created_at INTEGER NOT NULL, note TEXT,
                   committed_at INTEGER, started_at INTEGER);
                 CREATE TABLE ledger (id INTEGER PRIMARY KEY, plan_id INTEGER NOT NULL, kind TEXT NOT NULL,
                   amount REAL NOT NULL, at INTEGER NOT NULL, note TEXT);
                 INSERT INTO plans(profile, gpu_count, gpu_types, max_hours, max_price_hr, worst_case, state, pod_id,
                   created_at, note, committed_at)
                   VALUES ('job', 1, '[]', 2.0, 2.0, 4.0, 'committed', 'p3', 1, 'step 2', 1);
                 PRAGMA user_version = 3;",
            )
            .expect("v3 store");
        }
        match read_plan(&dir, "p3") {
            PlanView::Open(p) => assert_eq!(p.note.as_deref(), Some("step 2")),
            other => panic!("a v3 sibling should read: {other:?}"),
        }
        let still: i64 = rusqlite::Connection::open(&db)
            .expect("reopen")
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .expect("version");
        assert_eq!(still, 3, "reading a sibling never migrates it");

        rusqlite::Connection::open(&db)
            .expect("reopen")
            .execute_batch("PRAGMA user_version = 99;")
            .expect("future version");
        assert!(
            matches!(read_plan(&dir, "p3"), PlanView::Unreadable(ref m) if m.contains("v99")),
            "a newer sibling store is unreadable, not an error"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_status_opens_each_sibling_db_at_most_once_for_budgets_and_pods() {
        let root = temp("scan-single-pass");
        let cfg_dir = root.join("cfg");
        let me = root.join("me");
        let sib_a = root.join("sib-a");
        let sib_b = root.join("sib-b");
        let sib_empty = root.join("sib-empty");
        let sib_missing = root.join("sib-missing");
        for d in [&me, &sib_a, &sib_b, &sib_empty, &sib_missing] {
            std::fs::create_dir_all(d).expect("dir");
        }
        let base = Config::default();
        let reg = crate::lanes::Registry::at(&cfg_dir);
        let my_lane = reg.lane_for_project(&me, &base).expect("my lane");
        let my_tag = my_lane.tag.expect("my tag");
        let a_tag = reg
            .lane_for_project(&sib_a, &base)
            .expect("a lane")
            .tag
            .expect("a tag");
        let b_tag = reg
            .lane_for_project(&sib_b, &base)
            .expect("b lane")
            .tag
            .expect("b tag");
        let empty_tag = reg
            .lane_for_project(&sib_empty, &base)
            .expect("empty lane")
            .tag
            .expect("empty tag");
        let missing_tag = reg
            .lane_for_project(&sib_missing, &base)
            .expect("missing lane")
            .tag
            .expect("missing tag");

        let me_store = Store::open(&me.join(".offrig").join("offrig.db")).expect("me store");
        me_store.set_budget_cap(50.0).expect("cap");
        let cur_budgets = [
            me_store.budget_for(Provider::RunPod).expect("rp"),
            me_store.budget_for(Provider::OpenRouter).expect("or"),
        ];

        // sib_a has two open plans / two live pods AND both provider caps.
        let sa = Store::open(&sib_a.join(".offrig").join("offrig.db")).expect("sa");
        sa.set_provider_cap(Provider::RunPod, 100.0).expect("rp");
        sa.set_provider_cap(Provider::OpenRouter, 20.0).expect("or");
        let plan_a1 = plan(&sa, "clip one", "pa1");
        let plan_a2 = plan(&sa, "clip two", "pa2");
        drop(sa);

        // sib_b has a corrupt database.
        std::fs::create_dir_all(sib_b.join(".offrig")).expect("dir");
        std::fs::write(
            sib_b.join(".offrig").join("offrig.db"),
            b"corrupt database bytes long enough to fail sqlite header validation",
        )
        .expect("corrupt");

        // sib_empty has a valid store with no open plans.
        let se = Store::open(&sib_empty.join(".offrig").join("offrig.db")).expect("se");
        se.set_budget_cap(10.0).expect("cap");
        drop(se);

        let scope = Scope::beside(&me, &reg);
        let pods = vec![
            pod("mine", &format!("offrig-{my_tag}-job")),
            pod("pa1", &format!("offrig-{a_tag}-job")),
            pod("pa2", &format!("offrig-{a_tag}-small")),
            pod("pb", &format!("offrig-{b_tag}-job")),
            pod("pempty", &format!("offrig-{empty_tag}-job")),
            pod("pmiss", &format!("offrig-{missing_tag}-job")),
            pod("pplain", "offrig-small"),
            pod("pforeign", "custom-box"),
        ];

        let mut opens: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        let scan = scan_status_with(&base, &scope, cur_budgets, pods, &[], |path| {
            *opens.entry(project_key(path)).or_insert(0) += 1;
            Store::open_read_only_classified(path)
        });

        assert_eq!(
            scan.own_lane.as_ref().and_then(|l| l.tag.as_deref()),
            Some(my_tag.as_str())
        );
        assert_eq!(scan.ours.len(), 1);
        assert_eq!(scan.ours[0].id, "mine");
        assert_eq!(scan.split.foreign.len(), 1);
        assert_eq!(scan.split.foreign[0].id, "pforeign");
        assert_eq!(scan.split.siblings.len(), 6);

        let by_id = |id: &str| {
            scan.split
                .siblings
                .iter()
                .find(|s| s.pod.id == id)
                .expect("sibling")
        };
        assert!(matches!(
            &by_id("pa1").plan,
            PlanView::Open(p) if p.plan_id == plan_a1 && p.note.as_deref() == Some("clip one")
        ));
        assert!(matches!(
            &by_id("pa2").plan,
            PlanView::Open(p) if p.plan_id == plan_a2 && p.note.as_deref() == Some("clip two")
        ));
        assert!(matches!(&by_id("pb").plan, PlanView::Unreadable(_)));
        assert_eq!(by_id("pempty").plan, PlanView::NoOpenPlan);
        assert!(matches!(
            &by_id("pmiss").plan,
            PlanView::Unreadable(m) if m.contains("no offrig store")
        ));
        assert_eq!(by_id("pplain").plan, PlanView::NoProject);

        // Totals include me (50) + sib_a (100) + sib_empty (10) = 160 for RunPod.
        assert_eq!(scan.account_totals[0].projects, 3);
        assert!((scan.account_totals[0].caps - 160.0).abs() < 1e-9);
        assert_eq!(scan.account_totals[1].projects, 3);

        // CRITICAL: every sibling DB was opened AT MOST ONCE — even sib_a which has
        // both RunPod+OpenRouter budgets AND two live pods! And current project's DB
        // was never reopened at all!
        assert_eq!(
            opens.get(&project_key(&me.join(".offrig").join("offrig.db"))),
            None
        );
        assert_eq!(
            opens.get(&project_key(&sib_a.join(".offrig").join("offrig.db"))),
            Some(&1)
        );
        assert_eq!(
            opens.get(&project_key(&sib_b.join(".offrig").join("offrig.db"))),
            Some(&1)
        );
        assert_eq!(
            opens.get(&project_key(&sib_empty.join(".offrig").join("offrig.db"))),
            Some(&1)
        );
        assert_eq!(
            opens.get(&project_key(&sib_missing.join(".offrig").join("offrig.db"))),
            Some(&1)
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
