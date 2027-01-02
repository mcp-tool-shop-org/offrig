use rusqlite::{Connection, params};

use crate::checks::Check;
use crate::error::Error;
use crate::verify::{Escalation, VerdictKind};

use super::schema::{SCHEMA_VERSION, table_lacks};
use super::*;

fn store() -> Store {
    Store::open_in_memory().expect("in-memory store")
}

fn rec(kind: Kind, body: &str) -> NewRecord {
    NewRecord {
        kind: Some(kind),
        body: body.into(),
        author: "test".into(),
        ..Default::default()
    }
}

#[test]
fn records_need_kind_body_and_author() {
    let s = store();
    assert!(
        s.record(NewRecord {
            body: "x".into(),
            author: "a".into(),
            ..Default::default()
        })
        .is_err()
    );
    assert!(s.record(rec(Kind::Fact, "  ")).is_err());
    assert!(
        s.record(NewRecord {
            author: " ".into(),
            ..rec(Kind::Fact, "x")
        })
        .is_err()
    );
    assert!(
        s.record(rec(Kind::Fact, "ratatui 0.29 removed Frame::size"))
            .is_ok()
    );
}

#[test]
fn supersession_needs_a_reason_and_hides_the_old_record() {
    let s = store();
    let old = s
        .record(rec(Kind::Decision, "combat uses a speed stat"))
        .expect("insert");
    let no_reason = NewRecord {
        supersedes: Some(old),
        ..rec(Kind::Decision, "combat uses initiative bands")
    };
    assert!(s.record(no_reason).is_err(), "a reason is required");
    let new = s
        .record(NewRecord {
            supersedes: Some(old),
            reason: Some("bands read better at a glance".into()),
            ..rec(Kind::Decision, "combat uses initiative bands")
        })
        .expect("supersede");
    let o = s.get(old).expect("read").expect("exists");
    assert_eq!(o.status, "superseded");
    assert_eq!(o.superseded_by, Some(new));
    let hits = s
        .search(&Query {
            text: "combat".into(),
            ..Default::default()
        })
        .expect("search");
    assert_eq!(
        hits.iter().map(|r| r.id).collect::<Vec<_>>(),
        [new],
        "only the active decision"
    );
    let again = NewRecord {
        supersedes: Some(old),
        reason: Some("r".into()),
        ..rec(Kind::Decision, "x")
    };
    assert!(
        s.record(again).is_err(),
        "cannot supersede a superseded record"
    );
    let missing = NewRecord {
        supersedes: Some(999),
        reason: Some("r".into()),
        ..rec(Kind::Decision, "x")
    };
    assert!(
        s.record(missing).is_err(),
        "cannot supersede a nonexistent record"
    );
}

#[test]
fn withdrawn_records_drop_out_of_search_and_active() {
    let s = store();
    let c = s
        .record(rec(Kind::Constraint, "never touch the solver crate"))
        .expect("insert");
    assert_eq!(s.active(Kind::Constraint).expect("read").len(), 1);
    assert!(s.withdraw(c, "").is_err());
    s.withdraw(c, "solver is open for work now")
        .expect("withdraw");
    assert!(
        s.withdraw(c, "again").is_err(),
        "cannot withdraw an already withdrawn record"
    );
    assert!(s.active(Kind::Constraint).expect("read").is_empty());
    assert!(
        s.search(&Query {
            text: "solver".into(),
            ..Default::default()
        })
        .expect("search")
        .is_empty()
    );
}

#[test]
fn search_filters_by_kind_and_task_and_survives_fts_syntax() {
    let s = store();
    s.record(NewRecord {
        task_id: Some(1),
        tags: vec!["parser".into(), "tabs".into()],
        ..rec(Kind::Fact, "the parser rejects tabs")
    })
    .expect("insert");
    s.record(NewRecord {
        task_id: Some(2),
        ..rec(Kind::Decision, "the parser keeps tabs")
    })
    .expect("insert");
    let facts = s
        .search(&Query {
            text: "parser".into(),
            kind: Some(Kind::Fact),
            ..Default::default()
        })
        .expect("search");
    assert_eq!(facts.len(), 1);
    let t2 = s
        .search(&Query {
            text: "parser".into(),
            task_id: Some(2),
            ..Default::default()
        })
        .expect("search");
    assert_eq!(t2.len(), 1);
    for nasty in ["\"", "AND OR NOT", "a*", "(tabs", "NEAR(x y)", ""] {
        s.search(&Query {
            text: nasty.into(),
            ..Default::default()
        })
        .unwrap_or_else(|e| panic!("{nasty:?}: {e}"));
    }
}

#[test]
fn kind_parse_and_latest_checkpoint_cover_all_variants() {
    for (name, kind) in [
        ("brief", Kind::Brief),
        ("constraint", Kind::Constraint),
        ("decision", Kind::Decision),
        ("fact", Kind::Fact),
        ("checkpoint", Kind::Checkpoint),
    ] {
        assert_eq!(Kind::parse(name).expect("parse"), kind);
        assert_eq!(kind.as_str(), name);
    }
    assert!(Kind::parse("bogus").is_err());

    let s = store();
    assert_eq!(s.latest_checkpoint(7).expect("none"), None);
    let first = s
        .record(NewRecord {
            task_id: Some(7),
            ..rec(Kind::Checkpoint, "step 1 done")
        })
        .expect("cp1");
    let second = s
        .record(NewRecord {
            task_id: Some(7),
            ..rec(Kind::Checkpoint, "step 2 done")
        })
        .expect("cp2");
    assert!(second > first);
    let latest = s.latest_checkpoint(7).expect("read").expect("cp");
    assert_eq!(latest.id, second);
    assert_eq!(latest.body, "step 2 done");
}

#[test]
fn plans_are_priced_at_worst_case_and_held_to_the_cap() {
    let s = store();
    s.set_budget_cap(15.0).expect("cap");
    let p = s
        .create_plan(NewPlan {
            profile: "frontier".into(),
            gpu_count: 4,
            gpu_types: vec!["NVIDIA RTX PRO 6000 Blackwell Server Edition".into()],
            max_hours: 1.5,
            max_price_hr: 8.36,
            note: None,
        })
        .expect("fits");
    assert!((p.worst_case - 14.36).abs() < 1e-9);
    assert_eq!(p.state, "planned");
    assert!(
        (s.budget().expect("b").remaining - 15.0).abs() < 1e-9,
        "planning spends nothing"
    );
    let too_big = NewPlan {
        profile: "frontier".into(),
        gpu_count: 4,
        gpu_types: vec![],
        max_hours: 2.0,
        max_price_hr: 8.36,
        note: None,
    };
    let err = s.create_plan(too_big).expect_err("18.54 > 15");
    assert!(err.to_string().contains("exceeds"), "{err}");

    for bad_hours in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        assert!(
            s.create_plan(NewPlan {
                profile: "small".into(),
                gpu_count: 1,
                gpu_types: vec![],
                max_hours: bad_hours,
                max_price_hr: 1.0,
                note: None,
            })
            .is_err()
        );
    }
    for bad_price in [0.0, -0.5, f64::NAN, f64::INFINITY] {
        assert!(
            s.create_plan(NewPlan {
                profile: "small".into(),
                gpu_count: 1,
                gpu_types: vec![],
                max_hours: 1.0,
                max_price_hr: bad_price,
                note: None,
            })
            .is_err()
        );
    }
}

#[test]
fn commit_is_idempotent_and_close_releases_down_to_actual_spend() {
    let s = store();
    s.set_budget_cap(15.0).expect("cap");
    let p = s
        .create_plan(NewPlan {
            profile: "medium".into(),
            gpu_count: 1,
            gpu_types: vec![],
            max_hours: 3.0,
            max_price_hr: 2.09,
            note: None,
        })
        .expect("plan");
    s.commit_plan(p.id).expect("commit");
    s.commit_plan(p.id).expect("commit again is a no-op");
    let b = s.budget().expect("b");
    assert!((b.committed - 6.73).abs() < 1e-9, "{b:?}");
    assert!((b.remaining - 8.27).abs() < 1e-9, "{b:?}");
    // A second plan cannot spend the committed part.
    let second = s.create_plan(NewPlan {
        profile: "medium".into(),
        gpu_count: 1,
        gpu_types: vec![],
        max_hours: 5.0,
        max_price_hr: 2.09,
        note: None,
    });
    assert!(second.is_err(), "10.91 > 8.27 left");
    let after = s.close_plan(p.id, 1.10).expect("close");
    assert!((after.spent - 1.10).abs() < 1e-9);
    assert!((after.committed).abs() < 1e-9);
    assert!((after.remaining - 13.90).abs() < 1e-9, "{after:?}");
    // Closing an already closed plan is a no-op.
    let again = s.close_plan(p.id, 9.99).expect("close again");
    assert!((again.spent - 1.10).abs() < 1e-9);
    assert!(
        s.commit_plan(p.id).is_err(),
        "a closed plan cannot be recommitted"
    );
    assert!(s.commit_plan(999).is_err(), "missing plan");
    assert!(s.close_plan(999, 0.0).is_err(), "missing plan");

    // Closing a planned (uncommitted) plan marks it cancelled without releasing a commit.
    let planned = jam_plan(&s, 1.0, 1.0);
    s.close_plan(planned.id, 0.0).expect("cancel planned");
    assert_eq!(
        s.plan(planned.id).expect("read").expect("plan").state,
        "cancelled"
    );
}

#[test]
fn the_cap_never_drops_below_money_already_given_to_runs() {
    let s = store();
    for bad in [-1.0, f64::NAN, f64::INFINITY] {
        assert!(matches!(s.set_budget_cap(bad), Err(Error::Refused(_))));
    }
    s.set_budget_cap(20.0).expect("cap");
    let p = s
        .create_plan(NewPlan {
            profile: "medium".into(),
            gpu_count: 1,
            gpu_types: vec![],
            max_hours: 3.0,
            max_price_hr: 2.09,
            note: None,
        })
        .expect("plan");
    s.commit_plan(p.id).expect("commit");
    let b = s.budget().expect("b");
    assert!((b.floor() - 6.73).abs() < 1e-9, "{b:?}");
    let low = s.set_budget_cap(0.0).expect_err("below the committed run");
    assert!(low.to_string().contains("can't go below $6.73"), "{low}");
    assert!(s.set_budget_cap(5.0).is_err());
    assert_eq!(
        s.budget().expect("b").cap,
        20.0,
        "a refused cap changes nothing"
    );
    // The floor itself is allowed: nothing left for a new plan, the run keeps its money.
    s.set_budget_cap(b.floor()).expect("the floor");
    let at = s.budget().expect("b");
    assert!(
        at.remaining.abs() < 1e-9 && (at.committed - 6.73).abs() < 1e-9,
        "{at:?}"
    );
    // After the run closes, only what it actually spent holds the floor up.
    s.close_plan(p.id, 1.10).expect("close");
    s.set_budget_cap(1.10).expect("down to actual spend");
    assert!(s.set_budget_cap(1.0).is_err(), "below spent");
}

#[test]
fn journal_tracks_unfinished_side_effects() {
    let s = store();
    let j = s
        .journal(
            "create_pod",
            Some(1),
            &serde_json::json!({"profile": "frontier"}),
        )
        .expect("journal");
    assert_eq!(s.unfinished_journal().expect("read").len(), 1);
    assert_eq!(
        s.unfinished_create_pod(1).expect("read").expect("entry").id,
        j
    );
    s.journal_outcome(j, "created pod abc").expect("outcome");
    assert!(s.unfinished_journal().expect("read").is_empty());
    assert_eq!(s.unfinished_create_pod(1).expect("none"), None);
    assert_eq!(s.journaled_pod_id(1).expect("read").as_deref(), Some("abc"));
    assert_eq!(s.journaled_pod_id(2).expect("read"), None);
    assert_eq!(s.journal_for_plan(1).expect("read").len(), 1);
}

#[test]
fn journal_tracks_unresolved_duplicates_and_closed_create_anomalies() {
    let s = store();
    s.set_budget_cap(50.0).expect("cap");
    let p1 = jam_plan(&s, 1.0, 1.0);
    let p2 = jam_plan(&s, 1.0, 1.0);

    // Duplicate pod delete failures (plus one resolved and one missing pod field).
    let d1 = s
        .journal(
            "terminate_duplicate_pod",
            Some(p1.id),
            &serde_json::json!({"pod": "dup-1"}),
        )
        .expect("j");
    s.journal_outcome(d1, "delete_failed: HTTP 500")
        .expect("out");
    let d_empty = s
        .journal(
            "terminate_duplicate_pod",
            Some(p1.id),
            &serde_json::json!({"pod": ""}),
        )
        .expect("j");
    s.journal_outcome(d_empty, "delete_failed: HTTP 500")
        .expect("out");
    let d_ok = s
        .journal(
            "terminate_duplicate_pod",
            Some(p2.id),
            &serde_json::json!({"pod": "dup-2"}),
        )
        .expect("j");
    s.journal_outcome(d_ok, "deleted").expect("out");

    let all_dups = s.unresolved_duplicate_pods().expect("all");
    assert_eq!(all_dups.len(), 1);
    assert_eq!(all_dups[0].pod_id, "dup-1");
    assert_eq!(all_dups[0].plan_id, p1.id);
    assert_eq!(
        s.unresolved_duplicate_pods_for_plan(p1.id)
            .expect("for p1")
            .len(),
        1
    );
    assert!(
        s.unresolved_duplicate_pods_for_plan(p2.id)
            .expect("for p2")
            .is_empty()
    );

    // Unfinished create_pod after close.
    let c1 = s
        .journal("create_pod", Some(p1.id), &serde_json::json!({}))
        .expect("c1");
    s.close_plan(p1.id, 0.0).expect("close p1");
    assert_eq!(
        s.plans_with_unfinished_create_after_close().expect("read"),
        vec![(p1.id, c1)]
    );

    // Closed plan with abandoned unknown create_pod outcome.
    let c2 = s
        .journal("create_pod", Some(p2.id), &serde_json::json!({}))
        .expect("c2");
    s.journal_outcome(c2, "abandoned: state unknown after crash")
        .expect("out");
    s.close_plan(p2.id, 0.0).expect("close p2");
    let unknown = s.closed_plans_with_unknown_create().expect("unknown");
    assert_eq!(unknown.len(), 1);
    assert_eq!(unknown[0].0.id, p2.id);
    assert_eq!(unknown[0].1, c2);
    assert!(unknown[0].2.contains("unknown"));
}

fn hand(s: &Store, deps: Vec<i64>) -> i64 {
    s.add_handoff(NewHandoff {
        role_id: "builder".into(),
        mission: "add a parser test".into(),
        acceptance: "cargo test parser".into(),
        scope: vec!["src/parser.rs".into()],
        depends_on: deps,
        ..Default::default()
    })
    .expect("add")
}

#[test]
fn handoffs_need_an_acceptance_check_and_real_dependencies() {
    let s = store();
    let no_role = NewHandoff {
        mission: "m".into(),
        acceptance: "a".into(),
        ..Default::default()
    };
    assert!(s.add_handoff(no_role).is_err());
    let no_check = NewHandoff {
        role_id: "builder".into(),
        mission: "m".into(),
        ..Default::default()
    };
    assert!(s.add_handoff(no_check).is_err());
    let bad_dep = NewHandoff {
        role_id: "builder".into(),
        mission: "m".into(),
        acceptance: "a".into(),
        depends_on: vec![99],
        ..Default::default()
    };
    assert!(s.add_handoff(bad_dep).is_err());
}

#[test]
fn ready_respects_dependencies() {
    let s = store();
    let a = hand(&s, vec![]);
    let b = hand(&s, vec![a]);
    assert_eq!(
        s.ready()
            .expect("ready")
            .iter()
            .map(|h| h.id)
            .collect::<Vec<_>>(),
        [a]
    );
    s.transition(a, State::Dispatched, "start", None)
        .expect("dispatch");
    s.transition(a, State::Complete, "tests pass", None)
        .expect("complete");
    assert_eq!(
        s.ready()
            .expect("ready")
            .iter()
            .map(|h| h.id)
            .collect::<Vec<_>>(),
        [b]
    );
}

#[test]
fn transition_law_matches_the_swarm_control_plane() {
    for (name, st) in [
        ("pending", State::Pending),
        ("dispatched", State::Dispatched),
        ("running", State::Running),
        ("complete", State::Complete),
        ("failed", State::Failed),
        ("timed_out", State::TimedOut),
        ("invalid_output", State::InvalidOutput),
        ("ownership_violation", State::OwnershipViolation),
        ("review", State::Review),
    ] {
        assert_eq!(State::parse(name).expect("parse"), st);
        assert_eq!(st.as_str(), name);
    }
    assert!(State::parse("bogus").is_err());

    let s = store();
    assert!(s.transition(999, State::Dispatched, "x", None).is_err());
    let h = hand(&s, vec![]);
    assert!(
        s.transition(h, State::Dispatched, "  ", None).is_err(),
        "empty reason is refused"
    );
    assert!(
        s.transition(h, State::Complete, "skip", None).is_err(),
        "pending cannot complete"
    );
    s.transition(h, State::Dispatched, "start", None)
        .expect("dispatch");
    s.heartbeat(h).expect("heartbeat");
    s.set_run_details(h, "qwen3:8b", "rh", "ph")
        .expect("run details");
    let details = s.handoff(h).expect("read").expect("exists");
    assert_eq!(details.model.as_deref(), Some("qwen3:8b"));
    assert_eq!(details.role_hash.as_deref(), Some("rh"));
    assert_eq!(details.prompt_hash.as_deref(), Some("ph"));

    s.transition(h, State::Running, "runner picked it up", None)
        .expect("run");
    s.transition(h, State::Failed, "boom", None).expect("fail");
    s.transition(h, State::Dispatched, "retry after fail", None)
        .expect("retry");
    s.transition(h, State::InvalidOutput, "acceptance check failed", None)
        .expect("block");
    let err = s
        .transition(h, State::Dispatched, "retry", None)
        .expect_err("blocked");
    assert!(err.to_string().contains("override"), "{err}");
    assert!(
        s.transition(h, State::Dispatched, "retry", Some("  "))
            .is_err(),
        "blank override is no override"
    );
    let moved = s
        .transition(
            h,
            State::Dispatched,
            "retry",
            Some("check was wrong; fixed it"),
        )
        .expect("override");
    assert_eq!(moved.state, State::Dispatched);
    assert_eq!(moved.attempts, 3);
    let ev = s.events(h).expect("events");
    assert_eq!(ev.len(), 6);
    assert!(ev[5].2.starts_with("OVERRIDE:") && ev[5].3, "{ev:?}");
    s.transition(h, State::Complete, "done", None)
        .expect("complete");
    assert!(
        s.transition(h, State::Dispatched, "again", Some("x"))
            .is_err(),
        "complete is terminal"
    );
}

#[test]
fn status_and_reaper_share_one_liveness_predicate() {
    let s = store();
    let h = hand(&s, vec![]);
    s.transition(h, State::Dispatched, "start", None)
        .expect("dispatch");
    let row = s.handoff(h).expect("read").expect("exists");
    let later = row.updated_at + 1801;
    assert!(!is_stale(&row, row.updated_at + 10, 1800));
    assert!(is_stale(&row, later, 1800));
    assert_eq!(s.reap_stale(later, 1800).expect("reap"), [h]);
    assert_eq!(
        s.handoff(h).expect("read").expect("exists").state,
        State::TimedOut
    );
    let pending = hand(&s, vec![]);
    let p = s.handoff(pending).expect("read").expect("exists");
    assert!(
        !is_stale(&p, later + 99_999, 1800),
        "pending work is not in flight"
    );
}

#[test]
fn a_plan_remembers_its_cuda_floor_and_its_gpu_list() {
    let s = store();
    s.set_budget_cap(50.0).expect("cap");
    let p = s
        .create_plan(NewPlan {
            profile: "job".into(),
            gpu_count: 1,
            gpu_types: vec!["NVIDIA RTX PRO 6000 Blackwell Server Edition".into()],
            max_hours: 3.5,
            max_price_hr: 2.09,
            note: None,
        })
        .expect("plan");
    assert_eq!(s.plan_lane(p.id).expect("read"), None);
    s.set_plan_lane(p.id, "train").expect("set lane");
    assert_eq!(s.plan_lane(p.id).expect("read").as_deref(), Some("train"));
    assert_eq!(s.plan_self_stop(p.id).expect("read"), None);
    s.set_plan_self_stop(p.id, "armed").expect("set self-stop");
    assert_eq!(
        s.plan_self_stop(p.id).expect("read").as_deref(),
        Some("armed")
    );
    assert_eq!(s.plan_last_seen(p.id).expect("read"), None);
    s.set_plan_last_seen(p.id, 1000).expect("set last_seen");
    s.set_plan_last_seen(p.id, 900).expect("monotonic max");
    assert_eq!(s.plan_last_seen(p.id).expect("read"), Some(1000));
    s.set_plan_last_seen(p.id, 1200).expect("advance");
    assert_eq!(s.plan_last_seen(p.id).expect("read"), Some(1200));

    assert_eq!(s.plan_min_cuda(p.id).expect("read"), None, "none until set");
    s.set_plan_min_cuda(p.id, "13.0").expect("set");
    assert_eq!(
        s.plan_min_cuda(p.id).expect("read").as_deref(),
        Some("13.0")
    );
    assert_eq!(s.plan_cuda_versions(p.id).expect("read"), None);
    s.set_plan_cuda_versions(p.id, &["13.0".into()])
        .expect("set pin");
    assert_eq!(
        s.plan_cuda_versions(p.id).expect("read").as_deref(),
        Some(["13.0".to_string()].as_slice())
    );
    assert_eq!(s.plan_cuda_versions(p.id + 1).expect("read"), None);
    assert_eq!(s.plan_min_cuda(p.id + 1).expect("read"), None, "per plan");
    assert_eq!(
        s.plan_wait_minutes(p.id).expect("read"),
        None,
        "none until set"
    );
    s.set_plan_wait_minutes(p.id, 20).expect("set");
    assert_eq!(s.plan_wait_minutes(p.id).expect("read"), Some(20));
    assert_eq!(
        s.plan_wait_minutes(p.id + 1).expect("read"),
        None,
        "per plan"
    );
    assert_eq!(s.plan_container_disk_gb(p.id).expect("read"), None);
    s.set_plan_container_disk_gb(p.id, 200).expect("set");
    assert_eq!(s.plan_container_disk_gb(p.id).expect("read"), Some(200));
    assert_eq!(s.plan_container_disk_gb(p.id + 1).expect("read"), None);
    assert_eq!(s.plan_cost_per_hr(p.id).expect("read"), None);
    s.set_plan_cost_per_hr(p.id, 1.44).expect("set rate");
    assert_eq!(s.plan_cost_per_hr(p.id).expect("read"), Some(1.44));
    s.set_plan_cost_per_hr(p.id, 1.20).expect("keep max");
    assert_eq!(s.plan_cost_per_hr(p.id).expect("read"), Some(1.44));
    s.set_plan_cost_per_hr(p.id, 1.60).expect("raise max");
    assert_eq!(s.plan_cost_per_hr(p.id).expect("read"), Some(1.60));
    assert_eq!(s.plan_cost_per_hr(p.id + 1).expect("read"), None);
    s.set_plan_cost_per_hr(p.id, 0.0)
        .expect("ignore non-positive");
    assert_eq!(s.plan_cost_per_hr(p.id).expect("unchanged"), Some(1.60));

    // Prefixed settings and clear_setting.
    let prefixed = s.settings_with_prefix("plan_").expect("prefix");
    assert!(prefixed.len() >= 6);
    s.clear_setting(&format!("plan_lane:{}", p.id))
        .expect("clear");
    assert_eq!(s.plan_lane(p.id).expect("cleared"), None);

    let back = s.plan(p.id).expect("read").expect("plan");
    assert_eq!(back.gpu_types, p.gpu_types);
    assert_eq!(
        back.worst_case, 7.77,
        "3.5h + 780s margin+retry at the plan's own 2.09"
    );
}

#[test]
fn an_unreadable_cap_refuses_every_spend() {
    for key in ["budget_cap", "budget_cap.runpod", "budget_cap.openrouter"] {
        for bad in ["garbage", "NaN", "inf", "-1"] {
            let s = store();
            s.set_provider_cap(Provider::RunPod, 50.0).expect("cap");
            s.set_provider_cap(Provider::OpenRouter, 50.0).expect("cap");
            s.set_budget_cap(50.0).expect("cap");
            s.conn
                .execute(
                    "INSERT INTO settings(key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![key, bad],
                )
                .expect("corrupt");
            let plan = s.create_plan(NewPlan {
                profile: "p".into(),
                gpu_count: 1,
                gpu_types: vec!["NVIDIA GeForce RTX 5090".into()],
                max_hours: 0.1,
                max_price_hr: 0.1,
                note: None,
            });
            let completion = s.commit_completion(new_completion(0.01));
            // A provider key only governs its own provider; the overall key governs both.
            let plan_bad = key != "budget_cap.openrouter";
            let completion_bad = key != "budget_cap.runpod";
            assert_eq!(plan.is_err(), plan_bad, "{key}={bad}: plan {plan:?}");
            assert_eq!(
                completion.is_err(),
                completion_bad,
                "{key}={bad}: completion {completion:?}"
            );
            if plan_bad {
                let e = plan.expect_err("refused").to_string();
                assert!(e.contains(key), "{e}");
            }
            // A person can always replace the broken value.
            match key {
                "budget_cap" => s.set_budget_cap(20.0).expect("reset"),
                "budget_cap.runpod" => s.set_provider_cap(Provider::RunPod, 20.0).expect("reset"),
                _ => s
                    .set_provider_cap(Provider::OpenRouter, 20.0)
                    .expect("reset"),
            }
            assert!(
                s.commit_completion(new_completion(0.01)).is_ok(),
                "{key}={bad} after reset"
            );
        }
    }
}

fn new_completion(worst: f64) -> NewCompletion {
    NewCompletion {
        model: "moonshotai/kimi-k3".into(),
        lane: "ai-jam-sessions".into(),
        input_bound: 2_000,
        max_tokens: 200_000,
        price_in_m: 0.72,
        price_out_m: 15.0,
        worst_case: worst,
    }
}

#[test]
fn a_completion_commits_its_worst_case_and_records_the_real_charge() {
    let s = store();
    s.set_budget_cap(4.50).expect("cap");
    let c = s.commit_completion(new_completion(3.01)).expect("commit");
    assert_eq!(c.state, "committed");
    let b = s.budget().expect("budget");
    assert_eq!((b.committed, b.spent), (3.01, 0.0));
    assert!((b.remaining - 1.49).abs() < 1e-9);
    // Not a plan: the lane rule and the watchdog never see it.
    assert!(s.open_plans().expect("plans").is_empty());
    assert_eq!(s.open_completions().expect("open").len(), 1);

    s.set_completion_generation(c.id, "gen-1").expect("gen");
    let b = s
        .close_completion(
            c.id,
            CompletionEnd {
                cost: Some(0.30),
                cost_source: Some("usage".into()),
                provider: Some("Wafer".into()),
                tokens_in: Some(1_700),
                tokens_out: Some(19_500),
                out_path: Some(".offrig/out/completion-1.md".into()),
                ..Default::default()
            },
        )
        .expect("close");
    assert_eq!(b.committed, 0.0, "the whole commitment is released");
    assert!((b.spent - 0.30).abs() < 1e-9 && (b.remaining - 4.20).abs() < 1e-9);
    let done = s.completion(c.id).expect("read").expect("row");
    assert_eq!(done.state, "done");
    assert_eq!(done.generation_id.as_deref(), Some("gen-1"));
    assert_eq!(done.provider.as_deref(), Some("Wafer"));
    assert_eq!(done.cost, Some(0.30));
    assert!(done.finished_at.is_some());
    // Closing twice changes nothing.
    let again = s
        .close_completion(
            c.id,
            CompletionEnd {
                cost: Some(9.0),
                ..Default::default()
            },
        )
        .expect("again");
    assert!((again.spent - 0.30).abs() < 1e-9);
    assert!(s.open_completions().expect("open").is_empty());
    assert_eq!(s.recent_completions(5).expect("recent")[0].id, c.id);
    assert_eq!(s.completion(999).expect("missing"), None);
}

#[test]
fn a_held_completion_counts_in_the_cap_floor() {
    let s = store();
    s.set_budget_cap(4.50).expect("cap");
    let c = s.commit_completion(new_completion(3.01)).expect("commit");
    let b = s.budget().expect("budget");
    assert!(
        (b.floor() - 3.01).abs() < 1e-9,
        "the held worst case is in the floor"
    );
    let err = s.set_budget_cap(3.00).expect_err("below the floor");
    assert!(matches!(err, Error::Refused(_)), "{err}");
    assert!(err.to_string().contains("$3.01"), "{err}");
    s.set_budget_cap(3.01).expect("at the floor");
    // Ended: the floor is the real charge, and the rest of the commitment is free.
    s.close_completion(
        c.id,
        CompletionEnd {
            cost: Some(0.30),
            cost_source: Some("usage".into()),
            ..Default::default()
        },
    )
    .expect("close");
    assert!((s.budget().expect("budget").floor() - 0.30).abs() < 1e-9);
    s.set_budget_cap(0.30).expect("down to what was spent");
    assert!(s.set_budget_cap(0.29).is_err());
}

#[test]
fn a_completion_over_the_budget_left_is_refused_and_commits_nothing() {
    let s = store();
    s.set_budget_cap(4.50).expect("cap");
    s.commit_completion(new_completion(3.01)).expect("first");
    let err = s
        .commit_completion(new_completion(3.01))
        .expect_err("over budget");
    assert!(matches!(err, Error::Budget(_)), "{err}");
    assert!(err.to_string().contains("$1.49 left"), "{err}");
    assert_eq!(s.open_completions().expect("open").len(), 1);
    assert!((s.budget().expect("b").committed - 3.01).abs() < 1e-9);
    assert!(matches!(
        s.commit_completion(new_completion(f64::NAN)),
        Err(Error::Refused(_))
    ));
    assert!(matches!(
        s.commit_completion(new_completion(-0.5)),
        Err(Error::Refused(_))
    ));
    // Pods and completions draw on one cap.
    let plan = s.create_plan(NewPlan {
        profile: "jam".into(),
        gpu_count: 1,
        gpu_types: vec![],
        max_hours: 4.0,
        max_price_hr: 0.49,
        note: None,
    });
    assert!(matches!(plan, Err(Error::Budget(_))), "1.96 > 1.49 left");
}

fn jam_plan(s: &Store, hours: f64, price: f64) -> Plan {
    s.create_plan(NewPlan {
        profile: "jam".into(),
        gpu_count: 1,
        gpu_types: vec![],
        max_hours: hours,
        max_price_hr: price,
        note: None,
    })
    .expect("plan")
}

#[test]
fn ledger_rows_belong_to_the_provider_they_reference() {
    let s = store();
    s.set_budget_cap(100.0).expect("cap");
    let p = jam_plan(&s, 2.0, 1.0);
    s.commit_plan(p.id).expect("commit");
    s.commit_completion(new_completion(3.01))
        .expect("completion");
    let (rp, or) = (
        s.budget_for(Provider::RunPod).expect("rp"),
        s.budget_for(Provider::OpenRouter).expect("or"),
    );
    assert!((rp.committed - 2.22).abs() < 1e-9, "{rp:?}");
    assert!((or.committed - 3.01).abs() < 1e-9, "{or:?}");
    s.close_plan(p.id, 0.5).expect("close");
    let rp = s.budget_for(Provider::RunPod).expect("rp");
    assert!((rp.spent - 0.5).abs() < 1e-9 && rp.committed.abs() < 1e-9);
    assert!(s.budget_for(Provider::OpenRouter).expect("or").spent.abs() < 1e-9);
    let all = s.budget().expect("all");
    assert!((all.committed - 3.01).abs() < 1e-9 && (all.spent - 0.5).abs() < 1e-9);
    assert_eq!(Provider::parse(" RunPod "), Some(Provider::RunPod));
    assert_eq!(Provider::parse("openrouter"), Some(Provider::OpenRouter));
    assert_eq!(Provider::parse("aws"), None);
    assert_eq!(Provider::RunPod.label(), "RunPod");
    assert_eq!(Provider::OpenRouter.label(), "OpenRouter");
    assert!(fits(1.0, 1.0));
    assert!(!fits(f64::NAN, 10.0));
    assert!(!fits(1.01, 1.0));
}

#[test]
fn a_provider_without_its_own_cap_falls_back_to_the_overall_one() {
    let s = store();
    // Nothing set: nothing allowed, as before.
    assert_eq!(s.budget().expect("b").cap, 0.0);
    assert_eq!(s.budget_for(Provider::RunPod).expect("b").cap, 0.0);
    assert_eq!(
        s.cap_source(Provider::RunPod).expect("src"),
        CapSource::NotSet
    );
    assert_eq!(CapSource::NotSet.as_str(), "not set");
    assert!(s.has_overall_ceiling().expect("c"));
    s.set_budget_cap(15.0).expect("overall");
    for p in Provider::ALL {
        assert_eq!(s.budget_for(p).expect("b").cap, 15.0, "{p}");
        assert!(!s.provider_cap_is_explicit(p).expect("e"));
        assert_eq!(s.cap_source(p).expect("src"), CapSource::Overall);
    }
    assert_eq!(CapSource::Overall.as_str(), "overall");
    s.set_provider_cap(Provider::OpenRouter, 8.0).expect("or");
    assert_eq!(
        s.cap_source(Provider::OpenRouter).expect("src"),
        CapSource::Own
    );
    assert_eq!(CapSource::Own.as_str(), "own");
    assert_eq!(s.budget_for(Provider::OpenRouter).expect("b").cap, 8.0);
    assert_eq!(s.budget_for(Provider::RunPod).expect("b").cap, 15.0);
    assert_eq!(
        s.budget().expect("b").cap,
        15.0,
        "the overall view is unchanged"
    );
}

#[test]
fn only_provider_caps_means_no_overall_ceiling() {
    let s = store();
    s.set_provider_cap(Provider::RunPod, 30.0).expect("rp");
    assert!(!s.has_overall_ceiling().expect("c"));
    // The other provider has no cap at all: 0.
    assert_eq!(s.budget_for(Provider::OpenRouter).expect("b").cap, 0.0);
    assert!(s.commit_completion(new_completion(0.01)).is_err());
    s.set_provider_cap(Provider::OpenRouter, 8.0).expect("or");
    assert_eq!(s.budget().expect("b").cap, 38.0, "sum of the provider caps");
    s.commit_completion(new_completion(3.01)).expect("fits");
    let p = jam_plan(&s, 10.0, 2.0);
    assert!((p.worst_case - 20.44).abs() < 1e-9);
}

#[test]
fn a_spend_must_fit_its_provider_cap_and_the_overall_cap() {
    let s = store();
    s.set_budget_cap(10.0).expect("overall");
    s.set_provider_cap(Provider::RunPod, 6.0).expect("rp");
    s.set_provider_cap(Provider::OpenRouter, 8.0).expect("or");
    // The provider refuses: 7 > 6 left of the RunPod cap, though 10 is left overall.
    let err = s
        .create_plan(NewPlan {
            profile: "jam".into(),
            gpu_count: 1,
            gpu_types: vec![],
            max_hours: 7.0,
            max_price_hr: 1.0,
            note: None,
        })
        .expect_err("provider cap");
    assert!(matches!(err, Error::Budget(_)), "{err}");
    assert!(err.to_string().contains("runpod cap"), "{err}");
    // The overall ceiling refuses: 5.22 fits OpenRouter's 8, then 5.01 more does not fit 10.
    let p = jam_plan(&s, 5.0, 1.0);
    s.commit_plan(p.id).expect("5.22 of 6 and of 10");
    let err = s
        .commit_completion(new_completion(5.01))
        .expect_err("overall cap");
    assert!(err.to_string().contains("overall cap"), "{err}");
    assert!(err.to_string().contains("$4.78 left"), "{err}");
    assert!(s.open_completions().expect("open").is_empty());
    // OpenRouter's own cap refuses when it is the tighter one.
    s.set_provider_cap(Provider::OpenRouter, 2.0)
        .expect("lower");
    let err = s
        .commit_completion(new_completion(3.01))
        .expect_err("or cap");
    assert!(err.to_string().contains("openrouter cap"), "{err}");
    s.commit_completion(new_completion(2.0)).expect("fits both");
}

#[test]
fn provider_floors_are_per_provider() {
    let s = store();
    s.set_budget_cap(50.0).expect("overall");
    s.commit_completion(new_completion(3.01)).expect("commit");
    let p = jam_plan(&s, 2.0, 1.0);
    s.commit_plan(p.id).expect("commit");
    // OpenRouter holds 3.01 and RunPod 2.00: each floor is its own.
    let err = s
        .set_provider_cap(Provider::OpenRouter, 3.0)
        .expect_err("below its floor");
    assert!(
        err.to_string()
            .contains("openrouter cap can't go below $3.01"),
        "{err}"
    );
    s.set_provider_cap(Provider::OpenRouter, 3.01)
        .expect("at floor");
    s.set_provider_cap(Provider::RunPod, 2.22)
        .expect("runpod floor is 2.22, not 5.23");
    assert!(s.set_provider_cap(Provider::RunPod, 2.21).is_err());
    for bad in [-1.0, f64::NAN, f64::INFINITY] {
        assert!(matches!(
            s.set_provider_cap(Provider::RunPod, bad),
            Err(Error::Refused(_))
        ));
    }
}

#[test]
fn the_overall_cap_clears_only_when_every_provider_has_its_own() {
    let s = store();
    s.set_budget_cap(15.0).expect("overall");
    let err = s.clear_budget_cap().expect_err("no provider caps");
    assert!(err.to_string().contains("runpod"), "{err}");
    s.set_provider_cap(Provider::RunPod, 10.0).expect("rp");
    let err = s.clear_budget_cap().expect_err("openrouter unset");
    assert!(err.to_string().contains("openrouter"), "{err}");
    s.set_provider_cap(Provider::OpenRouter, 5.0).expect("or");
    s.clear_budget_cap().expect("both set");
    assert!(!s.has_overall_ceiling().expect("c"));
    assert_eq!(s.budget_for(Provider::RunPod).expect("b").cap, 10.0);
    s.clear_budget_cap().expect("clearing twice is harmless");
}

#[test]
fn an_unread_charge_keeps_the_commitment_held_and_a_failure_records_its_charge() {
    let s = store();
    s.set_budget_cap(10.0).expect("cap");
    let c = s.commit_completion(new_completion(3.01)).expect("commit");
    s.close_completion(
        c.id,
        CompletionEnd {
            failed: true,
            error: Some("stream broke".into()),
            ..Default::default()
        },
    )
    .expect("held");
    let held = s.completion(c.id).expect("read").expect("row");
    assert_eq!(held.state, "committed");
    assert_eq!(held.error.as_deref(), Some("stream broke"));
    assert!((s.budget().expect("b").committed - 3.01).abs() < 1e-9);
    let b = s
        .close_completion(
            c.id,
            CompletionEnd {
                failed: true,
                cost: Some(0.12),
                cost_source: Some("generation".into()),
                ..Default::default()
            },
        )
        .expect("settled");
    assert!((b.spent - 0.12).abs() < 1e-9 && b.committed == 0.0);
    let row = s.completion(c.id).expect("read").expect("row");
    assert_eq!(row.state, "failed");
    assert_eq!(row.error.as_deref(), Some("stream broke"), "kept");
    assert_eq!(row.cost_source.as_deref(), Some("generation"));
    assert!(matches!(
        s.close_completion(999, CompletionEnd::default()),
        Err(Error::Refused(_))
    ));
}

#[test]
fn v3_ledgers_migrate_to_v4_without_losing_rows() {
    let dir = std::env::temp_dir().join(format!("offrig-migrate4-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("v3.db");
    let _ = std::fs::remove_file(&path);
    {
        let c = Connection::open(&path).expect("open");
        c.execute_batch(
            "CREATE TABLE plans (id INTEGER PRIMARY KEY, profile TEXT NOT NULL, gpu_count INTEGER NOT NULL,
               gpu_types TEXT NOT NULL, max_hours REAL NOT NULL, max_price_hr REAL NOT NULL, worst_case REAL NOT NULL,
               state TEXT NOT NULL DEFAULT 'planned', pod_id TEXT, created_at INTEGER NOT NULL, note TEXT,
               committed_at INTEGER, started_at INTEGER);
             CREATE TABLE ledger (id INTEGER PRIMARY KEY, plan_id INTEGER NOT NULL REFERENCES plans(id),
               kind TEXT NOT NULL CHECK (kind IN ('commit','actual','release')), amount REAL NOT NULL,
               at INTEGER NOT NULL, note TEXT);
             CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO settings VALUES ('budget_cap', '12');
             INSERT INTO plans(profile, gpu_count, gpu_types, max_hours, max_price_hr, worst_case, state, created_at)
               VALUES ('small', 1, '[]', 1.0, 0.24, 0.24, 'closed', 1);
             INSERT INTO ledger(plan_id, kind, amount, at, note) VALUES (1, 'commit', 0.24, 1, 'worst case');
             INSERT INTO ledger(plan_id, kind, amount, at, note) VALUES (1, 'release', 0.24, 2, 'plan closed');
             INSERT INTO ledger(plan_id, kind, amount, at, note) VALUES (1, 'actual', 0.08, 2, 'measured');
             PRAGMA user_version = 3;",
        )
        .expect("v3 schema");
    }
    let s = Store::open(&path).expect("migrates");
    let b = s.budget().expect("budget");
    assert_eq!((b.cap, b.committed), (12.0, 0.0));
    assert!((b.spent - 0.08).abs() < 1e-9, "every ledger row survived");
    let rows: i64 = s
        .conn
        .query_row("SELECT COUNT(*) FROM ledger WHERE plan_id = 1", [], |r| {
            r.get(0)
        })
        .expect("count");
    assert_eq!(rows, 3);
    assert!(!table_lacks(&s.conn, "ledger", "completion_id").expect("cols"));
    let old: i64 = s
        .conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'ledger_v3'",
            [],
            |r| r.get(0),
        )
        .expect("master");
    assert_eq!(old, 0, "the old table is gone");
    s.commit_completion(new_completion(1.0))
        .expect("a completion row");
    // A ledger row belongs to exactly one plan or completion.
    assert!(
        s.conn
            .execute(
                "INSERT INTO ledger(kind, amount, at) VALUES ('commit', 1.0, 3)",
                []
            )
            .is_err()
    );
    assert!(
        s.conn
            .execute(
                "INSERT INTO ledger(plan_id, completion_id, kind, amount, at) VALUES (1, 1, 'commit', 1.0, 3)",
                []
            )
            .is_err()
    );
    drop(s);
    let v: i64 = Connection::open(&path)
        .expect("reopen")
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .expect("version");
    assert_eq!(v, SCHEMA_VERSION);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v4_databases_migrate_to_v5_and_index_their_active_records() {
    let dir = std::env::temp_dir().join(format!("offrig-migrate5-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("v4.db");
    let _ = std::fs::remove_file(&path);
    {
        // A v5 file with the index torn out is what a v4 binary left behind.
        let s = Store::open(&path).expect("open");
        let old = s
            .record(rec(Kind::Fact, "the solver is slow"))
            .expect("old");
        let mut next = rec(Kind::Fact, "the solver is fast now");
        next.supersedes = Some(old);
        next.reason = Some("measured".into());
        s.record(next).expect("new");
        s.conn
            .execute_batch(
                "DROP TABLE embeddings; DROP TABLE chunks_fts; DROP TABLE chunks;
                 PRAGMA user_version = 4;",
            )
            .expect("v4 shape");
    }
    let s = Store::open(&path).expect("migrates");
    let stats = s.index_stats().expect("stats");
    assert_eq!(stats.chunks_by_kind, vec![("record".to_string(), 1)]);
    // Only the active record is searchable, by its chunk.
    let ids = s.fts_chunks("solver", Some("record"), 10).expect("fts");
    let rows = s.chunks_by_ids(&ids).expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source, "record:2");
    assert!(
        rows[0]
            .body
            .starts_with("[record:2 \u{b7} record \u{b7} fact]\n")
    );
    drop(s);
    let v: i64 = Connection::open(&path)
        .expect("reopen")
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .expect("version");
    assert_eq!(v, SCHEMA_VERSION);
    // A read-only view still opens a current store.
    assert!(Store::open_read_only(&path).is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v5_databases_migrate_to_v6_and_gain_the_verdicts_table() {
    let dir = std::env::temp_dir().join(format!("offrig-migrate6-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("v5.db");
    let _ = std::fs::remove_file(&path);
    {
        let s = Store::open(&path).expect("open");
        let old = s
            .record(rec(Kind::Fact, "kept across the migration"))
            .expect("rec");
        s.conn
            .execute_batch("DROP TABLE verdicts; PRAGMA user_version = 5;")
            .expect("v5 shape");
        assert_eq!(old, 1);
    }
    let s = Store::open(&path).expect("migrates");
    assert!(s.recent_verdicts(5).expect("empty table exists").is_empty());
    s.save_verdict(&crate::verify::sample_verdict("c1", VerdictKind::Supported))
        .expect("writes");
    assert_eq!(
        s.index_stats().expect("stats").chunks_by_kind,
        vec![("record".to_string(), 1)]
    );
    drop(s);
    let v: i64 = Connection::open(&path)
        .expect("reopen")
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .expect("version");
    assert_eq!(v, 6);
    assert!(Store::open_read_only(&path).is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn opening_a_newer_schema_is_refused() {
    let dir = std::env::temp_dir().join(format!("offrig-future-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("v99.db");
    let _ = std::fs::remove_file(&path);
    {
        let c = Connection::open(&path).expect("open");
        c.execute_batch("PRAGMA user_version = 99;").expect("set");
    }
    let err = Store::open(&path).err().expect("refused");
    assert!(err.to_string().contains("schema v99"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn verdicts_are_appended_and_read_back_whole() {
    use crate::verify::sample_verdict;
    let s = store();
    let mut v = sample_verdict("claim-a", VerdictKind::Supported);
    v.pins.plan_id = Some(3);
    v.pins.model_digest = Some("sha256:abc".into());
    v.needs_human = true;
    v.escalation = Some(Escalation {
        first_think: "low".into(),
        first_verdict: Some(VerdictKind::CannotTell),
        first_error: None,
        escalated: true,
        then_think: "high".into(),
        then_verdict: Some(VerdictKind::Supported),
        fallback: None,
        first_eval_count: 100,
        then_eval_count: 450,
    });
    let first = s.save_verdict(&v).expect("save");
    let mut downgraded = sample_verdict("claim-a", VerdictKind::CannotTell);
    downgraded.model_verdict = VerdictKind::Supported;
    downgraded.reason = Some("quote_not_found".into());
    let second = s.save_verdict(&downgraded).expect("save again");
    s.save_verdict(&sample_verdict("claim-b", VerdictKind::Unsupported))
        .expect("other claim");
    assert!(second > first);
    let rows = s.verdicts_for_claim("claim-a").expect("rows");
    assert_eq!(rows.len(), 2);
    // The whole record, pins and escalation included, survives the round trip.
    assert_eq!(rows[0].verdict, v);
    assert_eq!(rows[0].id, first);
    assert!(rows[0].created_at > 0);
    assert_eq!(rows[1].verdict.verdict, VerdictKind::CannotTell);
    assert_eq!(rows[1].verdict.model_verdict, VerdictKind::Supported);
    assert_eq!(rows[1].verdict.reason.as_deref(), Some("quote_not_found"));
    let recent = s.recent_verdicts(2).expect("recent");
    assert_eq!(recent.len(), 2);
    assert_eq!(recent[0].verdict.claim_id, "claim-b");
    assert!(s.verdicts_for_claim("nobody").expect("none").is_empty());
    // Stored rows are always untrusted; the column refuses anything else.
    let e = s.conn.execute("UPDATE verdicts SET untrusted = 0", []);
    assert!(e.is_err());
    // A corrupted row is reported, not guessed at.
    s.conn
        .execute("UPDATE verdicts SET pins = 'nope' WHERE id = ?1", [first])
        .expect("corrupt");
    assert!(s.verdicts_for_claim("claim-a").is_err());
}

#[test]
fn records_are_chunks_until_superseded_or_withdrawn() {
    let s = store();
    let a = s
        .record(rec(Kind::Decision, "use the quartz scheduler"))
        .expect("a");
    let b = s
        .record(rec(Kind::Fact, "quartz needs a clock"))
        .expect("b");
    let sources = |s: &Store| {
        let ids = s.fts_chunks("quartz", Some("record"), 10).expect("fts");
        let mut v: Vec<String> = s
            .chunks_by_ids(&ids)
            .expect("rows")
            .into_iter()
            .map(|c| c.source)
            .collect();
        v.sort();
        v
    };
    assert_eq!(sources(&s), [format!("record:{a}"), format!("record:{b}")]);
    let mut next = rec(Kind::Decision, "use the cron scheduler");
    next.supersedes = Some(a);
    next.reason = Some("quartz is gone".into());
    let c = s.record(next).expect("c");
    assert_eq!(sources(&s), [format!("record:{b}")]);
    s.withdraw(b, "wrong").expect("withdraw");
    assert!(sources(&s).is_empty());
    assert_eq!(s.fts_chunks("cron", None, 10).expect("fts").len(), 1);
    assert_eq!(
        s.index_stats().expect("stats").chunks_by_kind,
        vec![("record".to_string(), 1)]
    );
    let _ = c;
}

#[test]
fn replacing_a_source_swaps_chunks_their_vectors_and_the_fts_rows() {
    let s = store();
    assert_eq!(s.source_sha("missing.md").expect("none"), None);
    assert!(s.fts_chunks("", None, 5).expect("empty query").is_empty());
    assert!(s.chunks_by_ids(&[999]).expect("missing id").is_empty());

    let chunk = |t: &str| NewChunk {
        ordinal: 0,
        title: "t".into(),
        body: t.into(),
    };
    let ids = s
        .replace_source("a.md", "doc", "h1", &[chunk("alpha beta")])
        .expect("one");
    assert_eq!(s.source_sha("a.md").expect("sha").as_deref(), Some("h1"));
    assert_eq!(s.unembedded(10).expect("todo").len(), 1);
    s.put_embeddings("m", 2, &[(ids[0], vec![127, 0], 0.01)])
        .expect("put");
    assert!(s.has_embeddings().expect("has"));
    assert!(s.unembedded(10).expect("todo").is_empty());
    assert_eq!(s.embedding_rows(Some("doc")).expect("rows").len(), 1);
    assert!(s.embedding_rows(Some("code")).expect("rows").is_empty());
    let mut visited = Vec::new();
    s.visit_embeddings(Some("doc"), |id, scale, bytes| {
        visited.push((id, scale, bytes.to_vec()));
    })
    .expect("visit");
    assert_eq!(visited, vec![(ids[0], 0.01_f32, vec![127u8, 0u8])]);
    let st = s.index_stats().expect("stats");
    assert_eq!(
        (st.model.as_deref(), st.dim, st.embedded),
        (Some("m"), Some(2), 1)
    );
    // New text replaces the old: the vector cascades away, FTS follows.
    s.replace_source("a.md", "doc", "h2", &[chunk("gamma")])
        .expect("two");
    assert!(!s.has_embeddings().expect("has"));
    assert!(s.fts_chunks("alpha", None, 5).expect("fts").is_empty());
    assert_eq!(s.fts_chunks("gamma", None, 5).expect("fts").len(), 1);
    s.clear_embeddings().expect("clear");
    assert_eq!(s.setting("embed_model").expect("setting"), None);
    assert!(s.replace_source("b", "bogus", "h", &[chunk("x")]).is_err());
}

#[test]
fn v1_databases_migrate_to_v2_without_losing_rows() {
    let dir = std::env::temp_dir().join(format!("offrig-migrate-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("v1.db");
    {
        // A v1 plans table, as phase 1 wrote it.
        let c = Connection::open(&path).expect("open");
        c.execute_batch(
            "CREATE TABLE plans (id INTEGER PRIMARY KEY, profile TEXT NOT NULL, gpu_count INTEGER NOT NULL,
               gpu_types TEXT NOT NULL, max_hours REAL NOT NULL, max_price_hr REAL NOT NULL, worst_case REAL NOT NULL,
               state TEXT NOT NULL DEFAULT 'planned', pod_id TEXT, created_at INTEGER NOT NULL, note TEXT);
             INSERT INTO plans(profile, gpu_count, gpu_types, max_hours, max_price_hr, worst_case, created_at)
               VALUES ('medium', 1, '[]', 2.0, 2.09, 4.18, 1);
             PRAGMA user_version = 1;",
        )
        .expect("v1 schema");
    }
    let s = Store::open(&path).expect("migrates");
    let p = s.plan(1).expect("read").expect("kept");
    assert_eq!(p.profile, "medium");
    assert_eq!(p.committed_at, None);
    assert!(
        s.create_job(1, "launch").is_ok(),
        "jobs table exists after migration"
    );
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v2_handoffs_migrate_to_v3_with_checks_and_outputs() {
    let dir = std::env::temp_dir().join(format!("offrig-migrate3-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("v2.db");
    {
        let c = Connection::open(&path).expect("open");
        c.execute_batch(
            "CREATE TABLE handoffs (id INTEGER PRIMARY KEY, role_id TEXT NOT NULL, mission TEXT NOT NULL,
               acceptance TEXT NOT NULL, scope TEXT NOT NULL DEFAULT '[]', depends_on TEXT NOT NULL DEFAULT '[]',
               state TEXT NOT NULL DEFAULT 'pending', attempts INTEGER NOT NULL DEFAULT 0, branch TEXT, model TEXT,
               role_hash TEXT, prompt_hash TEXT, result_record INTEGER, created_at INTEGER NOT NULL,
               updated_at INTEGER NOT NULL);
             INSERT INTO handoffs(role_id, mission, acceptance, created_at, updated_at)
               VALUES ('game-designer', 'duel verbs', 'three verbs', 1, 1);
             PRAGMA user_version = 2;",
        )
        .expect("v2 schema");
    }
    let s = Store::open(&path).expect("migrates");
    let h = s.handoff(1).expect("read").expect("kept");
    assert_eq!(h.mission, "duel verbs");
    assert!(h.checks.is_empty() && !h.accept_on_checks);
    let id = s
        .add_output(NewOutput {
            handoff_id: 1,
            turn: 1,
            body: "draft",
            outcomes: &[],
            model: "qwen3:4b",
            tokens: Some(12),
        })
        .expect("outputs table exists");
    assert_eq!(s.latest_output(1).expect("read").expect("one").id, id);
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn review_closes_by_approval_rejection_or_feedback() {
    let s = store();
    let h = s
        .add_handoff(NewHandoff {
            role_id: "game-designer".into(),
            mission: "duel verbs".into(),
            acceptance: "three verbs".into(),
            checks: vec![Check::Heading {
                text: "Verbs".into(),
            }],
            ..Default::default()
        })
        .expect("add");
    for (to, why) in [
        (State::Dispatched, "runner"),
        (State::Running, "drafting"),
        (State::Review, "turns done"),
    ] {
        s.transition(h, to, why, None).expect("lawful");
    }
    let row = s.handoff(h).expect("read").expect("exists");
    assert!(!row.state.in_flight() && !row.state.blocked() && !row.state.terminal());
    assert_eq!(row.checks.len(), 1);
    let back = s
        .transition(h, State::Dispatched, "add a failure state", None)
        .expect("feedback");
    assert_eq!(back.attempts, 2, "a send-back is a new attempt");
    assert!(
        s.add_handoff(NewHandoff {
            role_id: "x".into(),
            mission: "m".into(),
            acceptance: "a".into(),
            accept_on_checks: true,
            ..Default::default()
        })
        .is_err(),
        "accept_on_checks without checks is refused"
    );
}

#[test]
fn committing_starts_the_clock_and_jobs_track_progress() {
    let s = store();
    s.set_budget_cap(15.0).expect("cap");
    let p = s
        .create_plan(NewPlan {
            profile: "small".into(),
            gpu_count: 1,
            gpu_types: vec![],
            max_hours: 2.0,
            max_price_hr: 0.25,
            note: None,
        })
        .expect("plan");
    assert_eq!(p.deadline(), None, "no clock until committed");
    let c = s.commit_plan(p.id).expect("commit");
    let start = c.committed_at.expect("clock started");
    assert_eq!(c.deadline(), Some(start + 7200));
    s.attach_pod(p.id, "pod1").expect("attach");
    assert_eq!(
        s.plan(p.id).expect("r").expect("e").pod_id.as_deref(),
        Some("pod1")
    );
    assert_eq!(s.open_plans().expect("open").len(), 1);
    let j = s.create_job(p.id, "launch").expect("job");
    s.update_job(
        j,
        "running",
        &serde_json::json!({"step": "waiting for GPUs"}),
        None,
    )
    .expect("update");
    let job = s
        .job_for_plan(p.id, "launch")
        .expect("read")
        .expect("exists");
    assert_eq!(job.id, j);
    assert_eq!(job.progress["step"], "waiting for GPUs");
    assert_eq!(s.job(j).expect("by id").expect("exists").id, j);
    assert_eq!(s.job(999).expect("missing"), None);
    assert_eq!(s.job_for_plan(p.id, "other").expect("missing"), None);
    s.close_plan(p.id, 0.1).expect("close");
    assert!(s.open_plans().expect("open").is_empty());
}

#[test]
fn begin_launch_atomically_commits_or_reuses_and_rolls_back_on_error() {
    let s = store();
    s.set_budget_cap(20.0).expect("cap");
    let p = jam_plan(&s, 2.0, 1.0);

    // Precheck failure rolls back and leaves plan planned with no job.
    let err = s
        .begin_launch_with_account(p.id, None, 100, Some("t0"), 500, |_, _, _| {
            Err(Error::Refused("precheck failed".into()))
        })
        .expect_err("precheck failure");
    assert!(err.to_string().contains("precheck failed"), "{err}");
    assert_eq!(s.plan(p.id).expect("read").expect("plan").state, "planned");
    assert_eq!(s.job_for_plan(p.id, "launch").expect("none"), None);

    // First launch commits planned -> committed and creates launch job.
    let claim = s
        .begin_launch_with_account(p.id, None, 101, Some("t1"), 501, |_, _, already| {
            assert!(!already);
            Ok(())
        })
        .expect("claim");
    assert!(claim.newly_committed);
    assert_eq!(claim.plan.state, "committed");
    let job = s.job(claim.job_id).expect("job").expect("exists");
    assert_eq!(job.progress["pid"], 101);
    assert_eq!(job.progress["pid_started_at"], "t1");

    // Relaunch on committed plan without pod sets newly_committed = false.
    let retry = s
        .begin_launch_with_account(p.id, None, 102, None, 502, |_, _, already| {
            assert!(already);
            Ok(())
        })
        .expect("retry");
    assert!(!retry.newly_committed);
    assert_ne!(retry.job_id, claim.job_id);

    // Attaching a pod prevents further launch claims.
    s.attach_pod(p.id, "pod-x").expect("attach");
    let has_pod = s
        .begin_launch_with_account(p.id, None, 103, None, 503, |_, _, _| Ok(()))
        .expect_err("already has pod");
    assert!(has_pod.to_string().contains("pod-x"), "{has_pod}");

    // Closed plan refuses launch.
    let p2 = jam_plan(&s, 1.0, 1.0);
    s.close_plan(p2.id, 0.0).expect("cancel");
    assert!(
        s.begin_launch_with_account(p2.id, None, 104, None, 504, |_, _, _| Ok(()))
            .is_err()
    );

    // Missing plan refuses launch.
    assert!(
        s.begin_launch_with_account(999, None, 105, None, 505, |_, _, _| Ok(()))
            .is_err()
    );
}

#[test]
fn with_immediate_tx_commits_rolls_back_and_surfaces_begin_and_commit_errors() {
    let s = store();

    // 1. Ok path commits.
    let out = s
        .with_immediate_tx("test commit", || {
            s.set_setting("tx_key", "committed")?;
            Ok(42)
        })
        .expect("commits");
    assert_eq!(out, 42);
    assert_eq!(
        s.setting("tx_key").expect("read").as_deref(),
        Some("committed")
    );

    // 2. Err path rolls back.
    let err = s
        .with_immediate_tx("test rollback", || -> crate::error::Result<()> {
            s.set_setting("tx_key", "rolled_back")?;
            Err(Error::Refused("abort".into()))
        })
        .expect_err("aborted");
    assert!(err.to_string().contains("abort"), "{err}");
    assert_eq!(
        s.setting("tx_key").expect("read").as_deref(),
        Some("committed"),
        "rolled back cleanly"
    );

    // 3. BEGIN IMMEDIATE failure (nested transaction) surfaces Db error with context.
    let nested_err = s
        .with_immediate_tx("outer tx", || s.with_immediate_tx("inner tx", || Ok(())))
        .expect_err("nested BEGIN IMMEDIATE must fail");
    assert!(
        nested_err.to_string().contains("starting inner tx"),
        "{nested_err}"
    );

    // 4. COMMIT failure (deferred FK violation) surfaces Db error with context.
    let commit_err = s
        .with_immediate_tx("bad fk commit", || {
            s.conn
                .execute_batch("PRAGMA defer_foreign_keys = ON;")
                .map_err(db("deferring fk"))?;
            s.conn
                .execute(
                    "INSERT INTO jobs(plan_id, kind, state, started_at, updated_at) VALUES (99999, 'launch', 'running', 1, 1)",
                    [],
                )
                .map_err(db("inserting orphan job"))?;
            Ok(())
        })
        .expect_err("deferred FK failure at COMMIT");
    assert!(
        commit_err.to_string().contains("committing bad fk commit"),
        "{commit_err}"
    );
    // Connection is left clean (not stuck in an open transaction) after a failed COMMIT.
    s.set_setting("after_failed_commit", "ok")
        .expect("connection clean after rollback");
}

#[test]
fn database_on_disk_survives_reopen() {
    let dir = std::env::temp_dir().join(format!("offrig-store-{}", std::process::id()));
    let path = dir.join(".offrig").join("offrig.db");
    {
        let s = Store::open(&path).expect("open");
        s.set_budget_cap(15.0).expect("cap");
        s.record(rec(Kind::Brief, "Saint's Mile is a frontier JRPG in Rust"))
            .expect("insert");
    }
    let s = Store::open(&path).expect("reopen");
    assert_eq!(s.active(Kind::Brief).expect("read").len(), 1);
    assert!((s.budget().expect("b").cap - 15.0).abs() < 1e-9);
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}

fn ignore_project(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("offrig-ignore-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

#[test]
fn creating_the_store_writes_a_gitignore_that_ignores_the_directory() {
    let project = ignore_project("create");
    std::fs::write(project.join(".gitignore"), b"target/\n").expect("project ignore");
    let db = project.join(".offrig").join("offrig.db");
    Store::open(&db).expect("open");
    assert_eq!(
        std::fs::read(project.join(".offrig").join(".gitignore")).expect("gitignore"),
        b"*\n"
    );
    assert_eq!(
        std::fs::read(project.join(".gitignore")).expect("project gitignore"),
        b"target/\n",
        "the project's own .gitignore is not changed"
    );
    let _ = std::fs::remove_dir_all(&project);
}

#[test]
fn an_existing_offrig_gitignore_is_left_byte_for_byte() {
    let project = ignore_project("keep");
    let dir = project.join(".offrig");
    std::fs::create_dir_all(&dir).expect("dir");
    let ignore = dir.join(".gitignore");
    std::fs::write(&ignore, b"keep-this").expect("seed");
    Store::open(&dir.join("offrig.db")).expect("open");
    Store::open(&dir.join("offrig.db")).expect("reopen");
    assert_eq!(std::fs::read(&ignore).expect("read"), b"keep-this");
    let _ = std::fs::remove_dir_all(&project);
}

#[test]
fn a_preexisting_offrig_directory_gets_a_gitignore_on_next_open() {
    let project = ignore_project("next");
    let dir = project.join(".offrig");
    std::fs::create_dir_all(&dir).expect("dir");
    assert!(!dir.join(".gitignore").exists());
    Store::open(&dir.join("offrig.db")).expect("open");
    assert_eq!(
        std::fs::read(dir.join(".gitignore")).expect("gitignore"),
        b"*\n"
    );
    let _ = std::fs::remove_dir_all(&project);
}

#[test]
fn a_read_only_open_does_not_write_the_gitignore() {
    let project = ignore_project("readonly");
    let dir = project.join(".offrig");
    let db = dir.join("offrig.db");
    Store::open(&db).expect("create");
    std::fs::remove_file(dir.join(".gitignore")).expect("remove ignore");
    Store::open_read_only(&db).expect("read");
    assert!(
        !dir.join(".gitignore").exists(),
        "a read-only open of another project's store writes nothing"
    );
    let _ = std::fs::remove_dir_all(&project);
}

fn ro_dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("offrig-ro-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("dir");
    d
}

fn files(dir: &Path) -> Vec<(String, Vec<u8>)> {
    // SQLite may add its own -wal and -shm files when a store is read; the database
    // file and anything else must not change.
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .expect("dir")
        .filter(|e| {
            let n = e.as_ref().expect("entry").file_name();
            let n = n.to_string_lossy();
            !(n.ends_with("-wal") || n.ends_with("-shm"))
        })
        .map(|e| {
            let e = e.expect("entry");
            (
                e.file_name().to_string_lossy().into_owned(),
                std::fs::read(e.path()).expect("read"),
            )
        })
        .collect();
    v.sort();
    v
}

fn committed_plan(s: &Store) -> Plan {
    let p = s
        .create_plan(NewPlan {
            profile: "job".into(),
            gpu_count: 1,
            gpu_types: vec![],
            max_hours: 1.0,
            max_price_hr: 2.0,
            note: Some("n".into()),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    s.commit_plan(p.id).expect("commit")
}

#[test]
fn a_read_only_open_reads_plans_and_changes_nothing_on_disk() {
    let dir = ro_dir("idle");
    let path = dir.join("a b#c").join("offrig.db"); // a path that needs URI escaping
    {
        let s = Store::open(&path).expect("open");
        s.set_budget_cap(50.0).expect("cap");
        committed_plan(&s);
    }
    let folder = path.parent().expect("folder").to_path_buf();
    let before = files(&folder);
    {
        let ro = Store::open_read_only(&path).expect("read-only");
        let open = ro.open_plans().expect("plans");
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].note.as_deref(), Some("n"));
        // SQLite itself refuses a write.
        assert!(ro.set_budget_cap(1.0).is_err());
        assert!(ro.set_setting("k", "v").is_err());
    }
    assert_eq!(files(&folder), before, "no byte of the database changed");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_read_only_open_sees_a_live_writers_committed_rows() {
    let dir = ro_dir("live");
    let path = dir.join("offrig.db");
    let writer = Store::open(&path).expect("open");
    writer.set_budget_cap(50.0).expect("cap");
    committed_plan(&writer);
    // The writer is still open, so its -wal/-shm exist: the read goes through them.
    let ro = Store::open_read_only(&path).expect("read-only");
    assert_eq!(ro.open_plans().expect("plans").len(), 1);
    assert!(ro.set_setting("k", "v").is_err(), "still read-only");
    drop(ro);
    drop(writer);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_read_only_open_never_creates_migrates_or_reads_a_foreign_version() {
    let dir = ro_dir("refuse");
    // Missing: not created.
    let missing = dir.join("nope").join("offrig.db");
    assert!(Store::open_read_only(&missing).is_err());
    assert_eq!(
        Store::probe_read_only(&missing).err(),
        Some(ReadSkip::NoStore)
    );
    assert!(!missing.exists() && !missing.parent().expect("p").exists());
    // Not a database.
    let junk = dir.join("junk.db");
    std::fs::write(
        &junk,
        b"definitely not sqlite, but long enough to be read as a header",
    )
    .expect("junk");
    let before = std::fs::read(&junk).expect("read");
    assert!(Store::open_read_only(&junk).is_err());
    assert_eq!(
        Store::probe_read_only(&junk).err(),
        Some(ReadSkip::Unreadable)
    );
    assert_eq!(std::fs::read(&junk).expect("read"), before);
    // A v1 store is reported, not upgraded.
    let v1 = dir.join("v1.db");
    {
        let c = Connection::open(&v1).expect("open");
        c.execute_batch("CREATE TABLE plans (id INTEGER PRIMARY KEY); PRAGMA user_version = 1;")
            .expect("v1");
    }
    let before = std::fs::read(&v1).expect("read");
    let e = Store::open_read_only(&v1).err().expect("refused");
    assert!(e.to_string().contains("schema v1"), "{e}");
    assert_eq!(
        Store::probe_read_only(&v1).err(),
        Some(ReadSkip::SchemaOlder)
    );
    assert_eq!(std::fs::read(&v1).expect("read"), before, "not migrated");
    // A newer schema is refused too.
    let v9 = dir.join("v9.db");
    {
        let c = Connection::open(&v9).expect("open");
        c.execute_batch("PRAGMA user_version = 9;").expect("v9");
    }
    let e = Store::open_read_only(&v9).err().expect("refused");
    assert!(e.to_string().contains("schema v9"), "{e}");
    assert_eq!(
        Store::probe_read_only(&v9).err(),
        Some(ReadSkip::SchemaNewer)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_skip_codes_text_and_error_classification() {
    for (skip, code, needle) in [
        (ReadSkip::NoStore, "no_store", "no offrig store"),
        (ReadSkip::SchemaNewer, "schema_newer", "newer offrig"),
        (ReadSkip::SchemaOlder, "schema_older", "older offrig"),
        (ReadSkip::Unreadable, "unreadable", "could not be read"),
        (ReadSkip::Busy, "busy", "busy"),
    ] {
        assert_eq!(skip.code(), code);
        assert!(skip.text().contains(needle), "{skip:?}: {}", skip.text());
    }
    let busy_err = Error::Db {
        what: "test".into(),
        source: rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        ),
    };
    assert_eq!(ReadSkip::of_error(&busy_err), ReadSkip::Busy);
    assert_eq!(
        ReadSkip::of_error(&Error::Refused("other".into())),
        ReadSkip::Unreadable
    );
}

#[test]
fn attach_pod_refuses_to_overwrite_existing_pod_and_journals_conflict() {
    let s = Store::open_in_memory().expect("store");
    s.set_budget_cap(50.0).expect("cap");
    let err_missing = s
        .attach_pod(999, "pod0")
        .expect_err("must refuse missing plan");
    assert!(
        err_missing.to_string().contains("no_such_plan"),
        "{err_missing}"
    );

    let p = s
        .create_plan(NewPlan {
            profile: "small".into(),
            gpu_count: 1,
            gpu_types: vec![],
            max_hours: 1.0,
            max_price_hr: 0.25,
            note: None,
        })
        .expect("plan");
    // Refused on a non-committed (planned) plan.
    let err_planned = s
        .attach_pod(p.id, "pod0")
        .expect_err("must refuse attaching to planned plan");
    assert!(
        err_planned.to_string().contains("plan_not_committed"),
        "{err_planned}"
    );
    assert_eq!(s.plan(p.id).expect("read").expect("plan").pod_id, None);

    s.commit_plan(p.id).expect("commit");
    s.attach_pod(p.id, "pod1").expect("first attach");
    // Idempotent when re-attaching the same pod id.
    s.attach_pod(p.id, "pod1").expect("idempotent attach");

    let err = s
        .attach_pod(p.id, "pod2")
        .expect_err("must refuse overwriting pod1 with pod2");
    assert!(
        err.to_string().contains("pod_already_attached")
            && err.to_string().contains("pod1")
            && err.to_string().contains("pod2"),
        "{err}"
    );
    assert_eq!(
        s.plan(p.id).expect("read").expect("plan").pod_id.as_deref(),
        Some("pod1"),
        "existing pod_id must stay intact"
    );
    let j = s.journal_for_plan(p.id).expect("journal");
    assert!(
        j.iter().any(|(a, i, o)| a == "attach_pod_conflict"
            && i.contains("pod1")
            && i.contains("pod2")
            && o.is_some()),
        "{j:?}"
    );

    // Also refused once closed, leaving pod_id untouched.
    s.close_plan(p.id, 0.0).expect("close");
    let err_closed = s
        .attach_pod(p.id, "pod3")
        .expect_err("must refuse attaching to closed plan");
    assert!(
        err_closed.to_string().contains("plan_not_committed"),
        "{err_closed}"
    );
    assert_eq!(
        s.plan(p.id).expect("read").expect("plan").pod_id.as_deref(),
        Some("pod1")
    );
}

#[test]
fn file_uris_escape_what_would_end_a_path() {
    let u = plain_uri(Path::new("/tmp/a b/c#d?e%f.db"));
    assert!(u.starts_with("file:"), "{u}");
    assert!(u.ends_with("/tmp/a%20b/c%23d%3Fe%25f.db"), "{u}");
    // A drive path gets the empty authority.
    if cfg!(windows) {
        let u = plain_uri(Path::new("C:\\data\\x.db"));
        assert_eq!(u, "file:///C:/data/x.db");
    }
}

#[test]
fn random_hex_128_draws_distinct_128_bit_os_tokens() {
    let dir = std::env::temp_dir().join(format!("offrig-core-rng-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create dir");
    let s = Store::open(&dir.join("offrig.db")).expect("open");
    let a = s.random_hex_128().expect("rng a");
    let b = s.random_hex_128().expect("rng b");
    assert_eq!(a.len(), 32);
    assert_eq!(b.len(), 32);
    assert!(a.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
    assert!(b.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
    assert_ne!(a, b);
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}
