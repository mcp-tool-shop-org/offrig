//! More window tests: every panel and dialog, rendered by egui's test harness, with
//! the worker replaced by a channel the test reads.

use super::ui_tests::{harness, sent};
use super::*;
use crate::worker::tests::Rig;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use offrig_core::ollama::TagDetails;
use offrig_core::zed::DefaultModel;
use std::sync::mpsc::Receiver;

fn show(app: App) -> Harness<'static, App> {
    Harness::builder()
        .with_size(egui::vec2(1180.0, 900.0))
        .build_ui_state(|ui, app: &mut App| app.draw(ui), app)
}

/// An app with no updates applied at all.
fn bare() -> (Harness<'static, App>, Receiver<Cmd>) {
    let (app, cmds, _tx) = test_app();
    (show(app), cmds)
}

fn pod_with(extra: serde_json::Value) -> Pod {
    let mut v = serde_json::json!({
        "id": "abc", "name": "offrig-medium", "desiredStatus": "RUNNING", "costPerHr": 1.59,
        "publicIp": "1.2.3.4", "portMappings": {"22": 2222}, "ports": ["22/tcp"], "gpuCount": 1,
        "machine": {"gpuTypeId": "NVIDIA A100-SXM4-80GB"}
    });
    v.as_object_mut()
        .expect("object")
        .extend(extra.as_object().expect("object").clone());
    serde_json::from_value(v).expect("pod json")
}

fn offer(id: &str, mem: u32, price: Option<f64>) -> GpuOffer {
    GpuOffer {
        id: id.into(),
        display_name: id.into(),
        memory_gb: mem,
        gpu_count: 1,
        price_per_hr: price,
        stock: None,
        cuda: Vec::new(),
    }
}

fn with_profile(edit: impl FnOnce(&mut Config)) -> Update {
    let mut cfg = Config::default();
    edit(&mut cfg);
    Update::Config(Box::new(cfg))
}

// --- State ----------------------------------------------------------------------------

#[test]
fn every_update_kind_lands_in_its_field() {
    let mut s = State::default();
    s.apply(Update::PodModels(vec![Tag {
        name: "m:1b".into(),
        size: 1_000_000_000,
        details: TagDetails::default(),
        ..Default::default()
    }]));
    s.apply(Update::Check(ChatCheck {
        model: "m:1b".into(),
        reply: "hi".into(),
        streamed_chunks: 3,
        tool_call: None,
        seconds: 1.5,
    }));
    s.apply(Update::Gpu(vec![GpuStat {
        index: 0,
        name: "A".into(),
        util_pct: 7,
        mem_used_mb: 1,
        mem_total_mb: 2,
    }]));
    s.apply(Update::Idle(Idle::Unknown));
    s.apply(Update::Zed(ZedStatus {
        provider_models: vec!["m:1b".into()],
        default: None,
        key_env: true,
    }));
    s.apply(Update::Busy(Some("working".into())));
    s.apply(Update::Tunnel(true));
    assert_eq!(s.pod_models[0].name, "m:1b");
    assert_eq!(s.check.as_ref().map(|c| c.streamed_chunks), Some(3));
    assert_eq!(s.gpus[0].util_pct, 7);
    assert_eq!(s.idle, Some(Idle::Unknown));
    assert_eq!(s.zed.provider_models, ["m:1b"]);
    assert_eq!(s.busy.as_deref(), Some("working"));
    assert!(s.tunnel);
}

#[test]
fn money_questions_have_no_answer_until_the_data_arrives() {
    let mut s = State::default();
    assert!(s.active_profile().is_none() && s.current_pod().is_none());
    assert!(s.runway_with(1.0).is_none(), "no account yet");
    assert!(s.pod_session_cost(0).is_none(), "no pod yet");

    s.apply(Update::Config(Box::default()));
    s.apply(Update::Account(Account {
        client_balance: 15.9,
        current_spend_per_hr: 0.0,
        spend_limit: None,
    }));
    let runway = s.runway_with(1.59).expect("a runway");
    assert!((runway - 10.0).abs() < 1e-9, "{runway}");

    let p = s.active_profile().expect("medium").clone();
    assert!(s.best_offer(&p).is_none(), "no market read yet");
    s.apply(Update::Offers(
        1,
        vec![offer("NVIDIA A100-SXM4-80GB", 80, None)],
    ));
    assert!(
        s.best_offer(&p).is_none(),
        "the only listed GPU has none free"
    );

    s.apply(Update::Pods(vec![pod_with(serde_json::json!({}))]));
    assert!(
        s.pod_session_cost(0).is_none(),
        "the pod has not reported a start time"
    );
    s.apply(Update::Pods(vec![pod_with(serde_json::json!({
        "lastStartedAt": "2026-10-02 16:00:00.000 +0000 UTC"
    }))]));
    let started = cost::parse_timestamp("2026-10-02 16:00:00.000 +0000 UTC").expect("timestamp");
    let two_hours_in = s
        .pod_session_cost(started + 7200)
        .expect("a cost once started");
    assert!((two_hours_in - 3.18).abs() < 1e-9, "{two_hours_in}");
}

#[test]
fn queued_updates_are_applied_when_the_window_draws() {
    let (mut app, _cmds, tx) = test_app();
    tx.send(Update::Log("from the worker".into()))
        .expect("send");
    tx.send(Update::Tunnel(true)).expect("send");
    app.drain();
    assert_eq!(
        app.st.log.back().map(String::as_str),
        Some("from the worker")
    );
    assert!(app.st.tunnel);
}

// --- top bar, activity log, profiles ----------------------------------------------------------

#[test]
fn before_anything_arrives_the_window_says_it_is_loading() {
    let (mut h, cmds) = bare();
    h.run();
    h.get_by_label("Reading the account…");
    h.get_by_label("Loading…");
    h.get_by_label("No pod running");
    h.get_by_label("Refresh").click();
    h.run();
    assert_eq!(sent(&cmds), [Cmd::Refresh]);
}

#[test]
fn errors_show_in_a_banner_and_in_the_log_until_dismissed() {
    let (mut h, _cmds) = harness(vec![
        Update::Log("a plain line".into()),
        Update::Error("the pod fell over".into()),
    ]);
    h.run();
    h.get_by_label("Error: the pod fell over");
    h.get_by_label("a plain line");
    h.get_by_label("error: the pod fell over");
    h.get_by_label("Dismiss").click();
    h.run();
    assert!(h.query_by_label("Error: the pod fell over").is_none());
    assert!(h.state().st.error.is_none());
    h.get_by_label("error: the pod fell over");
}

#[test]
fn runway_is_shown_for_every_balance() {
    for (balance, shown) in [
        (1.2, "Runway 1.5 h [CRITICAL]"),
        (3.2, "Runway 4.0 h [LOW]"),
        (80.0, "Runway 4.2 days [OK]"),
    ] {
        let (mut h, _cmds) = harness(vec![Update::Account(Account {
            client_balance: balance,
            current_spend_per_hr: 0.8,
            spend_limit: None,
        })]);
        h.run();
        h.get_by_label(shown);
    }
    let (mut h, _cmds) = harness(vec![Update::Account(Account {
        client_balance: 5.0,
        current_spend_per_hr: 0.0,
        spend_limit: None,
    })]);
    h.run();
    h.get_by_label("Runway unlimited [UNLIMITED]");
}

#[test]
fn picking_another_profile_asks_the_worker_to_switch() {
    let (mut h, cmds) = harness(vec![]);
    h.run();
    h.get_by_label("small (Small)").click();
    h.run();
    assert!(sent(&cmds).contains(&Cmd::SetProfile("small".into())));
}

#[test]
fn the_profile_card_describes_waiting_and_storage() {
    let (mut h, _cmds) = harness(vec![with_profile(|c| {
        c.active_profile = "frontier".into();
    })]);
    h.run();
    h.get_by_label("wait up to 120 min (nothing rented while waiting)");
    h.get_by_label("400 GB pod disk (deleted with the pod)");
    h.get_by_label_contains("No listed GPU has 4 free right now");

    let (mut h, _cmds) = harness(vec![with_profile(|c| {
        for p in &mut c.profiles {
            if p.name == "medium" {
                p.network_volume_id = Some("vol123".into());
                p.data_center_id = Some("EU-RO-1".into());
            }
        }
    })]);
    h.run();
    h.get_by_label("network volume vol123 (kept between pods)");
}

#[test]
fn a_gpu_too_small_for_the_largest_model_is_flagged() {
    let (mut h, _cmds) = harness(vec![Update::Offers(
        1,
        vec![offer("NVIDIA A100-SXM4-80GB", 40, Some(1.0))],
    )]);
    h.run();
    h.get_by_label_contains("40 GB VRAM: the largest model may not fit");
    h.get_by_label_contains("Runway with this pod:");
}

#[test]
fn the_gpu_market_lists_priced_offers_and_marks_the_profiles_cards() {
    let (mut h, _cmds) = harness(vec![Update::Offers(
        1,
        vec![
            offer("NVIDIA A100-SXM4-80GB", 80, Some(1.59)),
            offer("NVIDIA A40", 48, Some(0.49)),
            offer("NVIDIA RTX A2000", 6, None),
        ],
    )]);
    h.run();
    assert!(h.query_by_label("A40").is_none(), "collapsed until opened");
    h.get_by_label("GPU market").click();
    h.run();
    h.get_by_label("A100-SXM4-80GB [Active]");
    h.get_by_label("A40");
    h.get_by_label("48 GB");
    h.get_by_label("$0.49");
    assert!(
        h.query_by_label("A40 [Active]").is_none(),
        "only active-profile GPUs carry the [Active] badge"
    );
    assert!(
        h.query_by_label("RTX A2000").is_none(),
        "an offer with no free GPU is not listed"
    );
}

#[test]
fn auto_stop_accepts_five_minutes_or_more_and_can_be_switched_off() {
    let (mut h, cmds) = harness(vec![]);
    h.run();
    h.get_by_label("Auto-stop").click();
    h.run();
    h.get_by_label("Terminate the pod after 30 minutes with every GPU idle.");
    h.get_by_label("Enter a whole number of minutes (minimum 5).");
    h.get_by_label("Set").scroll_to_me();
    h.run();

    h.state_mut().ui.auto_stop_input = "3".into();
    h.run();
    h.get_by_label("Set").click();
    h.run();
    assert!(sent(&cmds).is_empty(), "under five minutes is refused");
    let err_node = h.get_by_label("Error: Idle timeout must be at least 5 minutes.");
    assert_eq!(
        err_node.accesskit_node().live(),
        egui::accesskit::Live::Assertive
    );

    h.state_mut().ui.auto_stop_input = "45".into();
    h.run();
    h.get_by_label("Set").click();
    h.run();
    assert_eq!(sent(&cmds), [Cmd::SetAutoStop(Some(45))]);
    assert!(
        h.query_by_label_contains("Idle timeout must be at least")
            .is_none()
    );

    h.get_by_label("Off").click();
    h.run();
    assert_eq!(sent(&cmds), [Cmd::SetAutoStop(None)]);

    h.state_mut().st.apply(with_profile(|c| {
        c.auto_stop_idle_minutes = None;
    }));
    h.run();
    h.get_by_label("Off: the pod runs until you shut it down.");
}

#[test]
fn a_config_naming_no_known_profile_shows_the_radio_list_only() {
    let (mut h, _cmds) = harness(vec![with_profile(|c| {
        c.active_profile = "gone".into();
    })]);
    h.run();
    h.get_by_label("small (Small)");
    assert!(h.query_by_label("Context").is_none(), "no profile card");
    assert!(h.query_by_label("Launch pod").is_none());
}

#[test]
fn the_market_section_is_empty_until_offers_for_this_gpu_count_arrive() {
    let (mut h, _cmds) = harness(vec![with_profile(|c| {
        c.active_profile = "frontier".into();
    })]);
    h.run();
    h.get_by_label("GPU market").click();
    h.run();
    assert!(
        h.query_by_label("VRAM").is_none(),
        "no table without offers"
    );
    h.state_mut().st.apply(Update::Offers(
        4,
        vec![GpuOffer {
            gpu_count: 4,
            ..offer(
                "NVIDIA RTX PRO 6000 Blackwell Server Edition",
                96,
                Some(8.36),
            )
        }],
    ));
    h.run();
    h.get_by_label("GPU ×4");
    h.get_by_label("384 GB");
}

// --- the pod panel ------------------------------------------------------------------------------------

#[test]
fn gpu_load_and_idle_state_are_shown_for_a_running_pod() {
    let (mut h, _cmds) = harness(vec![
        Update::Pods(vec![pod_with(serde_json::json!({}))]),
        Update::Gpu(vec![GpuStat {
            index: 0,
            name: "A100".into(),
            util_pct: 90,
            mem_used_mb: 2048,
            mem_total_mb: 81920,
        }]),
    ]);
    h.run();
    h.get_by_label("#0 90% · 2/80 GB");
    h.get_by_label("1 × NVIDIA A100-SXM4-80GB");
    for (idle, shown) in [
        (Idle::Busy, "busy"),
        (Idle::Idle(Duration::from_secs(300)), "idle 5 min"),
        (Idle::Stop, "idle limit reached"),
        (Idle::Unknown, "no GPU reading"),
    ] {
        h.state_mut().st.apply(Update::Idle(idle));
        h.run();
        h.get_by_label(shown);
    }
}

#[test]
fn the_pod_panel_sends_its_buttons_as_commands() {
    let (mut h, cmds) = harness(vec![Update::Pods(vec![pod_with(serde_json::json!({}))])]);
    h.run();
    h.get_by_label("Open /workspace in Zed").click();
    h.run();
    h.get_by_label("Write Zed provider").click();
    h.run();
    h.get_by_label("Remove from Zed").click();
    h.run();
    h.get_by_label("Run checks").click();
    h.run();
    assert_eq!(
        sent(&cmds),
        [
            Cmd::OpenZedRemote,
            Cmd::ConfigureZed {
                default_model: None
            },
            Cmd::RemoveZed,
            Cmd::Guard
        ]
    );
}

#[test]
fn a_busy_worker_disables_the_buttons_that_would_queue_behind_it() {
    let (mut h, cmds) = harness(vec![
        Update::Pods(vec![pod_with(serde_json::json!({}))]),
        Update::Busy(Some("Pulling x".into())),
    ]);
    h.run_steps(3);
    h.get_by_label("Open tunnel").click();
    h.get_by_label("Write Zed provider").click();
    h.get_by_label("Run checks").click();
    h.run_steps(3);
    assert!(sent(&cmds).is_empty());
}

#[test]
fn the_pods_models_can_be_tested_once_the_tunnel_is_open() {
    let tag = Tag {
        name: "podonly:1b".into(),
        size: 1_500_000_000,
        details: TagDetails {
            parameter_size: "1B".into(),
            quantization_level: "Q4_0".into(),
        },
        ..Default::default()
    };
    let (mut h, cmds) = harness(vec![
        Update::Pods(vec![pod_with(serde_json::json!({}))]),
        Update::PodModels(vec![tag]),
    ]);
    h.run();
    h.get_by_label("podonly:1b  (1.5 GB, 1B Q4_0)");
    h.get_by_label("Test podonly:1b").click();
    h.run();
    assert!(sent(&cmds).is_empty(), "the tunnel is closed");

    h.state_mut().st.apply(Update::Tunnel(true));
    h.run();
    h.get_by_label("Test podonly:1b").click();
    h.run();
    assert_eq!(sent(&cmds), [Cmd::Check("podonly:1b".into())]);
}

#[test]
fn without_models_the_panel_says_to_open_the_tunnel() {
    let (mut h, _cmds) = harness(vec![Update::Pods(vec![pod_with(serde_json::json!({}))])]);
    h.run();
    h.get_by_label("Open the tunnel to list them.");
}

#[test]
fn pulls_show_progress_or_their_failure() {
    let (mut h, _cmds) = harness(vec![
        Update::Pods(vec![pod_with(serde_json::json!({}))]),
        Update::Pull {
            model: "big:70b".into(),
            state: PullState::Running {
                status: "pulling".into(),
                completed: 500_000_000,
                total: 1_000_000_000,
            },
        },
        Update::Pull {
            model: "new:1b".into(),
            state: PullState::Running {
                status: "starting".into(),
                completed: 0,
                total: 0,
            },
        },
        Update::Pull {
            model: "bad:1b".into(),
            state: PullState::Failed("disk full".into()),
        },
        Update::Pull {
            model: "gone:1b".into(),
            state: PullState::NotStarted,
        },
    ]);
    h.run();
    h.get_by_label_contains("big:70b: 0.5 / 1.0 GB (pulling)");
    h.get_by_label("new:1b: starting");
    let failed = h.get_by_label("Failed — bad:1b: disk full");
    assert_eq!(
        failed.accesskit_node().live(),
        egui::accesskit::Live::Assertive
    );
    assert!(h.query_by_label_contains("gone:1b").is_none());
}

#[test]
fn a_chat_check_result_is_summarised_with_its_tool_call() {
    let check = |tool: Option<&str>| {
        Update::Check(ChatCheck {
            model: "podonly:1b".into(),
            reply: "hi".into(),
            streamed_chunks: 3,
            tool_call: tool.map(str::to_string),
            seconds: 1.234,
        })
    };
    let (mut h, _cmds) = harness(vec![
        Update::Pods(vec![pod_with(serde_json::json!({}))]),
        check(Some("read_file")),
    ]);
    h.run();
    h.get_by_label("podonly:1b: answered in 1.2s over 3 streamed chunks; tool call: read_file");
    h.state_mut().st.apply(check(None));
    h.run();
    h.get_by_label("podonly:1b: answered in 1.2s over 3 streamed chunks; tool call: none");
}

#[test]
fn the_zed_section_reports_what_zed_has_and_picks_a_default() {
    let (mut h, cmds) = harness(vec![Update::Pods(vec![pod_with(serde_json::json!({}))])]);
    h.run();
    h.get_by_label("offrig's provider is not in Zed's settings yet.");
    h.get_by_label("Zed has no default agent model set.");
    h.get_by_label_contains("OFFRIG_API_KEY is not set yet");

    h.state_mut().st.apply(Update::Zed(ZedStatus {
        provider_models: vec!["a:1b".into(), "b:2b".into()],
        default: Some(DefaultModel {
            provider: "ollama".into(),
            model: "qwen3:14b".into(),
        }),
        key_env: true,
    }));
    h.run();
    h.get_by_label("Provider \"offrig\" offers: a:1b, b:2b");
    h.get_by_label("Zed's default agent model: ollama / qwen3:14b");
    assert!(h.query_by_label_contains("OFFRIG_API_KEY").is_none());

    h.get_by_value("keep Zed's default").click();
    h.run();
    h.get_by_label("gpt-oss:120b").click();
    h.run();
    h.get_by_label("Write Zed provider").click();
    h.run();
    assert_eq!(
        sent(&cmds),
        [Cmd::ConfigureZed {
            default_model: Some("gpt-oss:120b".into())
        }]
    );
}

#[test]
fn the_guard_section_starts_empty() {
    let (mut h, _cmds) = harness(vec![Update::Pods(vec![pod_with(serde_json::json!({}))])]);
    h.run();
    h.get_by_label("Not run yet.");
}

// --- dialogs --------------------------------------------------------------------------------------------

#[test]
fn cancelling_the_launch_dialog_sends_nothing() {
    let (mut h, cmds) = harness(vec![]);
    h.run();
    h.get_by_label("Launch pod").click();
    h.run();
    h.get_by_label("Launch pod?");
    h.get_by_label("Cancel").click();
    h.run();
    assert!(h.query_by_label("Launch pod?").is_none());
    assert!(sent(&cmds).is_empty());
}

#[test]
fn escape_closes_the_dialogs() {
    let (mut h, cmds) = harness(vec![]);
    h.run();
    h.get_by_label("Launch pod").click();
    h.run();
    h.get_by_label("Launch pod?");
    h.key_press(egui::Key::Escape);
    h.run();
    assert!(h.query_by_label("Launch pod?").is_none());

    let (mut h, _cmds2) = harness(vec![Update::Pods(vec![pod_with(serde_json::json!({}))])]);
    h.run();
    h.get_by_label("Shut down").click();
    h.run();
    h.get_by_label("Shut down the pod?");
    h.key_press(egui::Key::Escape);
    h.run();
    assert!(h.query_by_label("Shut down the pod?").is_none());
    assert!(!h.state().ui.confirm_shutdown);
    assert!(sent(&cmds).is_empty());
}

#[test]
fn the_launch_dialog_without_a_config_shows_an_explicit_close_button() {
    let (mut app, cmds, _tx) = test_app();
    app.ui.confirm_launch = true;
    let mut h = show(app);
    h.run();
    h.get_by_label("Launch pod?");
    h.get_by_label("No active profile is selected.");
    assert!(h.query_by_label("Launch").is_none());
    let close_btn = h.get_by_label("Close");
    assert!(
        close_btn.is_focused(),
        "opening the no-profile modal moves focus to Close"
    );
    close_btn.click();
    h.run();
    assert!(h.query_by_label("Launch pod?").is_none());
    assert!(sent(&cmds).is_empty());
}

#[test]
fn the_shutdown_dialog_for_a_pod_on_a_network_volume_says_the_models_stay() {
    let (mut h, _cmds) = harness(vec![Update::Pods(vec![pod_with(
        serde_json::json!({"networkVolumeId": "vol123"}),
    )])]);
    h.run();
    h.get_by_label("Shut down").click();
    h.run();
    h.get_by_label_contains("keeps the models on the network volume");
    h.get_by_label_contains("costs $1.59/hr while it runs");
}

#[test]
fn a_dialog_for_a_pod_that_is_already_gone_just_closes() {
    let (mut h, _cmds) = harness(vec![]);
    h.state_mut().ui.confirm_shutdown = true;
    h.run();
    h.get_by_label("The pod is already gone.");
    h.get_by_label("OK").click();
    h.run();
    assert!(h.query_by_label("The pod is already gone.").is_none());
    assert!(!h.state().ui.allow_close, "this was not a close request");

    // Closing the window while the dialog says the pod is gone lets the window close.
    h.state_mut().ui.confirm_close = true;
    h.run();
    h.get_by_label("The pod is already gone.");
    h.get_by_label("OK").click();
    h.run();
    assert!(h.state().ui.allow_close);
}

fn request_close(h: &mut Harness<'static, App>) {
    h.input_mut()
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .events
        .push(egui::ViewportEvent::Close);
    h.step();
}

#[test]
fn closing_the_window_with_a_pod_up_asks_first() {
    let (mut h, cmds) = harness(vec![Update::Pods(vec![pod_with(serde_json::json!({}))])]);
    h.run();
    request_close(&mut h);
    h.run();
    h.get_by_label("The pod is still running");
    assert!(h.state().ui.confirm_close);

    h.get_by_label("Cancel").click();
    h.run();
    assert!(h.query_by_label("The pod is still running").is_none());
    assert!(!h.state().ui.allow_close);

    request_close(&mut h);
    h.run();
    h.get_by_label("Keep it running and quit").click();
    h.run();
    assert!(h.state().ui.allow_close && !h.state().ui.confirm_close);
    assert!(sent(&cmds).is_empty(), "the pod is left alone");

    // Once the user has chosen to quit, a second close request goes through.
    request_close(&mut h);
    h.run();
    assert!(h.query_by_label("The pod is still running").is_none());
}

#[test]
fn closing_the_window_with_no_pod_just_closes() {
    let (mut h, _cmds) = harness(vec![]);
    h.run();
    request_close(&mut h);
    h.run();
    assert!(!h.state().ui.confirm_close);
}

#[test]
fn terminating_closes_the_tunnel_and_ends_the_pod_through_runpod() {
    let Some(rig) = Rig::enter(
        module_path!(),
        "terminating_closes_the_tunnel_and_ends_the_pod_through_runpod",
    ) else {
        return;
    };
    // The window's Terminate runs the real RunPod client on a thread; here that
    // client talks to this mock (the child's environment points it there).
    let rp = rig.runpod(|route, _, _| {
        if route == "DELETE /pods/abc" {
            (200, "{}".into())
        } else {
            (404, "{}".into())
        }
    });
    let (mut h, cmds) = harness(vec![Update::Pods(vec![pod_with(serde_json::json!({}))])]);
    h.run();
    request_close(&mut h);
    h.run();
    h.get_by_label("The pod is still running");
    h.get_by_label("Terminate").click();
    h.run();
    assert_eq!(sent(&cmds), [Cmd::CloseTunnel]);
    assert!(
        h.state().ui.allow_close && !h.state().ui.confirm_close && !h.state().ui.confirm_shutdown
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while rp.count("DELETE /pods/abc") == 0 || h.state().st.log.is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "the pod was never terminated"
        );
        std::thread::sleep(Duration::from_millis(50));
        h.state_mut().drain();
    }
    assert_eq!(rp.count("DELETE /pods/abc"), 1);
    assert_eq!(
        h.state().st.log.back().map(String::as_str),
        Some("terminated offrig-medium (abc)")
    );
}

#[test]
fn the_shutdown_button_terminates_without_closing_the_window() {
    let Some(rig) = Rig::enter(
        module_path!(),
        "the_shutdown_button_terminates_without_closing_the_window",
    ) else {
        return;
    };
    let rp = rig.runpod(|route, _, _| {
        if route == "DELETE /pods/abc" {
            (500, r#"{"error":"nope"}"#.into())
        } else {
            (404, "{}".into())
        }
    });
    let (mut h, cmds) = harness(vec![Update::Pods(vec![pod_with(serde_json::json!({}))])]);
    h.run();
    h.get_by_label("Shut down").click();
    h.run();
    h.get_by_label("Terminate").click();
    h.run();
    assert_eq!(sent(&cmds), [Cmd::CloseTunnel]);
    assert!(!h.state().ui.allow_close, "the window stays open");

    // RunPod refuses: the failure reaches the window as an error banner.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while h.state().st.error.is_none() {
        assert!(std::time::Instant::now() < deadline, "no error arrived");
        std::thread::sleep(Duration::from_millis(50));
        h.state_mut().drain();
    }
    assert!(
        h.state()
            .st
            .error
            .as_deref()
            .is_some_and(|e| e.starts_with("shutting down offrig-medium: "))
    );
    assert_eq!(rp.count("DELETE /pods/abc"), 1);
}

// --- the eframe entry point ---------------------------------------------------------------------------

#[test]
fn the_eframe_app_draws_the_same_window() {
    let (app, _cmds, _tx) = test_app();
    let mut h = Harness::builder()
        .with_size(egui::vec2(1180.0, 900.0))
        .build_ui_state(
            |ui, app: &mut App| {
                let mut frame = eframe::Frame::_new_kittest();
                eframe::App::ui(app, ui, &mut frame);
            },
            app,
        );
    h.run();
    h.get_by_label("Profiles");
}

// --- accessibility, validation, focus, layout, and target sizing ------------------------------

#[test]
fn parse_auto_stop_minutes_validates_empty_non_numeric_and_minimum() {
    assert!(
        parse_auto_stop_minutes("")
            .expect_err("empty")
            .contains("at least 5")
    );
    assert!(
        parse_auto_stop_minutes("   ")
            .expect_err("whitespace")
            .contains("at least 5")
    );
    assert!(
        parse_auto_stop_minutes("abc")
            .expect_err("non-numeric")
            .contains("whole number")
    );
    assert!(
        parse_auto_stop_minutes("-5")
            .expect_err("negative")
            .contains("whole number")
    );
    assert!(
        parse_auto_stop_minutes("4")
            .expect_err("sub-minimum")
            .contains("at least 5")
    );
    assert_eq!(parse_auto_stop_minutes("5"), Ok(5));
    assert_eq!(parse_auto_stop_minutes(" 45 "), Ok(45));
}

#[test]
fn form_inputs_have_programmatic_labels_validation_and_enter_submission() {
    use egui::accesskit::{Invalid, Live, Role};

    // 1. Auto-stop input: labelled_by, validation errors (empty / non-numeric / < 5), Enter submit.
    let (mut h, cmds) = harness(vec![]);
    h.run();
    h.get_by_label("Auto-stop").click();
    h.run();

    let auto_stop_input = h.get_by_label("Auto-stop minutes:");
    assert_eq!(auto_stop_input.accesskit_node().role(), Role::TextInput);
    assert!(
        !auto_stop_input
            .accesskit_node()
            .data()
            .described_by()
            .is_empty(),
        "auto-stop input is described by its constraint instruction"
    );

    // Submitting empty via Enter surfaces an assertive validation error and marks input invalid.
    auto_stop_input.focus();
    h.run();
    h.key_press(egui::Key::Enter);
    h.run();
    let empty_err = h.get_by_label("Error: Enter an idle timeout of at least 5 minutes.");
    assert_eq!(empty_err.accesskit_node().live(), Live::Assertive);
    assert_eq!(
        h.get_by_label("Auto-stop minutes:")
            .accesskit_node()
            .data()
            .invalid(),
        Some(Invalid::True)
    );
    assert!(sent(&cmds).is_empty());

    // Non-numeric via Enter surfaces a whole-number validation error.
    let input = h.get_by_label("Auto-stop minutes:");
    input.focus();
    input.type_text("abc");
    h.run();
    // Typing clears the previous error until re-submitted.
    assert!(
        h.query_by_label_contains("Enter an idle timeout").is_none(),
        "editing clears stale validation errors"
    );
    h.key_press(egui::Key::Enter);
    h.run();
    h.get_by_label("Error: Enter a whole number of minutes (at least 5).");
    assert!(sent(&cmds).is_empty());

    // Valid numeric submission via Enter sends SetAutoStop and clears error.
    h.state_mut().ui.auto_stop_input = "20".into();
    h.run();
    h.get_by_label("Auto-stop minutes:").focus();
    h.run();
    h.key_press(egui::Key::Enter);
    h.run();
    assert_eq!(sent(&cmds), [Cmd::SetAutoStop(Some(20))]);
    assert!(h.query_by_label_contains("Error:").is_none());

    // 2. Pull model input (labelled_by + Enter submit) and Zed ComboBox (labelled_by).
    let (mut h, cmds) = harness(vec![Update::Pods(vec![pod_with(serde_json::json!({}))])]);
    h.run();
    let pull_input = h.get_by_label("Pull model:");
    assert_eq!(pull_input.accesskit_node().role(), Role::TextInput);
    pull_input.focus();
    pull_input.type_text("qwen3:32b");
    h.run();
    h.key_press(egui::Key::Enter);
    h.run();
    assert_eq!(sent(&cmds), [Cmd::Pull("qwen3:32b".into())]);
    assert!(h.state().ui.pull_input.is_empty());

    let zed_combo = h.get_by_label("Default Zed model");
    assert_eq!(zed_combo.accesskit_node().role(), Role::ComboBox);
}

#[test]
fn modals_manage_keyboard_focus_and_restore_trigger_on_close() {
    // Launch modal: open -> Cancel focused -> Escape -> Launch pod focused again.
    let (mut h, _cmds) = harness(vec![]);
    h.run();
    h.get_by_label("Launch pod").click();
    h.run();
    assert!(
        h.get_by_label("Cancel").is_focused(),
        "opening Launch modal moves focus to Cancel"
    );
    h.key_press(egui::Key::Escape);
    h.run();
    assert!(h.query_by_label("Launch pod?").is_none());
    assert!(
        h.get_by_label("Launch pod").is_focused(),
        "closing Launch modal with Escape restores focus to Launch pod"
    );

    // Clicking Cancel also restores focus to Launch pod.
    h.get_by_label("Launch pod").click();
    h.run();
    h.get_by_label("Cancel").click();
    h.run();
    assert!(
        h.get_by_label("Launch pod").is_focused(),
        "clicking Cancel restores focus to Launch pod"
    );

    // Shutdown modal: open -> Cancel focused -> Escape -> Shut down focused again.
    let (mut h, _cmds) = harness(vec![Update::Pods(vec![pod_with(serde_json::json!({}))])]);
    h.run();
    h.get_by_label("Shut down").click();
    h.run();
    assert!(
        h.get_by_label("Cancel").is_focused(),
        "opening Shut down modal moves focus to Cancel"
    );
    h.key_press(egui::Key::Escape);
    h.run();
    assert!(h.query_by_label("Shut down the pod?").is_none());
    assert!(
        h.get_by_label("Shut down").is_focused(),
        "closing Shut down modal restores focus to Shut down"
    );
}

#[test]
fn interactive_controls_meet_minimum_target_height_in_light_and_dark_themes() {
    use crate::theme::MIN_TARGET_HEIGHT;

    for theme in [egui::Theme::Dark, egui::Theme::Light] {
        let tag = Tag {
            name: "podonly:1b".into(),
            size: 1_500_000_000,
            details: TagDetails {
                parameter_size: "1B".into(),
                quantization_level: "Q4_0".into(),
            },
            ..Default::default()
        };
        let (mut h, _cmds) = harness(vec![
            Update::Pods(vec![pod_with(serde_json::json!({}))]),
            Update::PodModels(vec![tag]),
            Update::Error("transient failure".into()),
            Update::Busy(Some("Launching the pod".into())),
        ]);
        h.ctx.set_theme(theme);
        h.run_steps(3);
        h.get_by_label("Auto-stop").click();
        h.run_steps(3);

        for label in [
            "Refresh",
            "Cancel launch",
            "Dismiss",
            "Set",
            "Off",
            "Open tunnel",
            "Open /workspace in Zed",
            "Shut down",
            "Test podonly:1b",
            "Pull",
            "Write Zed provider",
            "Remove from Zed",
            "Run checks",
        ] {
            let rect = h.get_by_label(label).rect();
            assert!(
                rect.height() >= MIN_TARGET_HEIGHT,
                "{theme:?} control {label:?} height {} < {MIN_TARGET_HEIGHT}",
                rect.height()
            );
        }

        // Modal buttons also meet >= 24 px height.
        h.get_by_label("Shut down").click();
        h.run_steps(3);
        for label in ["Terminate", "Cancel"] {
            let rect = h.get_by_label(label).rect();
            assert!(
                rect.height() >= MIN_TARGET_HEIGHT,
                "{theme:?} modal control {label:?} height {} < {MIN_TARGET_HEIGHT}",
                rect.height()
            );
        }
    }
}

#[test]
fn non_color_status_distinct_test_buttons_spinner_and_live_regions() {
    use egui::accesskit::{Live, Role};
    use egui_kittest::kittest::By;

    let model_a = Tag {
        name: "alpha:7b".into(),
        size: 4_000_000_000,
        details: TagDetails {
            parameter_size: "7B".into(),
            quantization_level: "Q4_K_M".into(),
        },
        ..Default::default()
    };
    let model_b = Tag {
        name: "beta:70b".into(),
        size: 40_000_000_000,
        details: TagDetails {
            parameter_size: "70B".into(),
            quantization_level: "Q4_K_M".into(),
        },
        ..Default::default()
    };

    let (mut h, cmds) = harness(vec![
        Update::Pods(vec![pod_with(serde_json::json!({}))]),
        Update::Tunnel(true),
        Update::PodModels(vec![model_a, model_b]),
        Update::Guard(vec![
            Check {
                name: "Local check",
                ok: true,
                detail: "ok".into(),
            },
            Check {
                name: "Remote check",
                ok: false,
                detail: "bad".into(),
            },
        ]),
        Update::Check(ChatCheck {
            model: "alpha:7b".into(),
            reply: "ok".into(),
            streamed_chunks: 2,
            tool_call: Some("read_file".into()),
            seconds: 0.9,
        }),
        Update::Error("api down".into()),
        Update::Watchdog(vec![offrig_core::watchdog::UnguardedPlan {
            project: "demo".into(),
            lane: None,
            plan_id: 9,
            profile: "medium".into(),
            pod_id: Some("p9".into()),
            error: "key missing".into(),
        }]),
    ]);
    h.run();

    // Repeated Test buttons have model-specific accessible names.
    h.get_by_label("Test alpha:7b").click();
    h.run();
    h.get_by_label("Test beta:70b").click();
    h.run();
    assert_eq!(
        sent(&cmds),
        [Cmd::Check("alpha:7b".into()), Cmd::Check("beta:70b".into())]
    );

    // Guard check badges have text equivalents instead of bare glyphs.
    h.get_by_label("Pass");
    h.get_by_label("Fail");

    // Live regions on async error banner, watchdog alert, and chat check output.
    assert_eq!(
        h.get_by_label("Error: api down").accesskit_node().live(),
        Live::Assertive
    );
    assert_eq!(
        h.get_by_label_contains("Watchdog not guarding: demo plan 9")
            .accesskit_node()
            .live(),
        Live::Assertive
    );
    assert_eq!(
        h.get_by_label_contains("alpha:7b: answered in")
            .accesskit_node()
            .live(),
        Live::Polite
    );

    // Spinner carries an accessible label and busy status uses Live::Polite.
    h.state_mut()
        .st
        .apply(Update::Busy(Some("Launching the pod".into())));
    h.run_steps(3);
    let spinner = h.get(By::new().role(Role::ProgressIndicator));
    assert_eq!(
        spinner.accesskit_node().label().as_deref(),
        Some("In progress: Launching the pod")
    );
    assert_eq!(
        h.get_by_label("Launching the pod").accesskit_node().live(),
        Live::Polite
    );
}

#[test]
fn narrow_and_short_viewports_wrap_controls_without_clipping_and_scroll_profiles() {
    let long_err = "RunPod returned 503 Service Unavailable while refreshing pod state across the regional gateway endpoint after automatic backoff retries exhausted";
    let (mut app, _cmds, _tx) = test_app();
    app.st.apply(Update::Config(Box::default()));
    app.st.apply(Update::Account(Account {
        client_balance: 1.2,
        current_spend_per_hr: 0.8,
        spend_limit: None,
    }));
    app.st.apply(Update::Offers(
        1,
        vec![offer("NVIDIA A100-SXM4-80GB", 80, Some(1.59))],
    ));
    app.st.apply(Update::Busy(Some("Launching the pod".into())));
    app.st.apply(Update::Error(long_err.into()));

    let viewport_w = 640.0;
    let viewport_h = 560.0;
    let mut h = Harness::builder()
        .with_size(egui::vec2(viewport_w, viewport_h))
        .build_ui_state(|ui, app: &mut App| app.draw(ui), app);
    h.run_steps(3);

    // Top bar and error banner controls wrap and stay inside the 640 px viewport.
    for label in ["Refresh", "Cancel launch", "Dismiss"] {
        let r = h.get_by_label(label).rect();
        assert!(
            r.left() >= 0.0 && r.right() <= viewport_w + 1.0,
            "{label} clipped horizontally at {viewport_w}px: {r:?}"
        );
    }

    // Scroll left profiles panel to Auto-stop and expand it; Set & Off stay inside 360 px.
    let auto_stop = h.get_by_label("Auto-stop");
    auto_stop.scroll_to_me();
    h.run_steps(3);
    h.get_by_label("Auto-stop").click();
    h.run_steps(3);
    h.get_by_label("Off").scroll_to_me();
    h.run_steps(3);

    for label in ["Set", "Off"] {
        let r = h.get_by_label(label).rect();
        assert!(
            r.left() >= 0.0 && r.right() <= 360.0 + 1.0,
            "left-panel {label} overflowed 360px panel: {r:?}"
        );
    }
}

#[test]
fn disclosures_and_combo_box_expose_accesskit_expanded_state() {
    let (mut h, _cmds) = harness(vec![Update::Pods(vec![pod_with(serde_json::json!({}))])]);
    h.run();

    // GPU market and Auto-stop start collapsed (expanded = false).
    for label in ["GPU market", "Auto-stop"] {
        assert_eq!(
            h.get_by_label(label).accesskit_node().data().is_expanded(),
            Some(false),
            "{label} should report expanded=false when collapsed"
        );
        h.get_by_label(label).click();
        h.run();
        assert_eq!(
            h.get_by_label(label).accesskit_node().data().is_expanded(),
            Some(true),
            "{label} should report expanded=true when opened"
        );
        h.get_by_label(label).click();
        h.run();
        assert_eq!(
            h.get_by_label(label).accesskit_node().data().is_expanded(),
            Some(false),
            "{label} should return to expanded=false when collapsed again"
        );
    }

    // Default Zed model ComboBox reports expanded=false when closed and true when opened.
    assert_eq!(
        h.get_by_label("Default Zed model")
            .accesskit_node()
            .data()
            .is_expanded(),
        Some(false),
        "Default Zed model ComboBox should report expanded=false when closed"
    );
    h.get_by_value("keep Zed's default").click();
    h.run();
    assert_eq!(
        h.get_by_label("Default Zed model")
            .accesskit_node()
            .data()
            .is_expanded(),
        Some(true),
        "Default Zed model ComboBox should report expanded=true when open"
    );
    h.key_press(egui::Key::Escape);
    h.run();
    assert_eq!(
        h.get_by_label("Default Zed model")
            .accesskit_node()
            .data()
            .is_expanded(),
        Some(false),
        "Default Zed model ComboBox should return to expanded=false after Escape"
    );
}

#[test]
fn confirmation_modals_expose_accesskit_dialog_role_modal_and_title() {
    use egui::accesskit::Role;
    use egui_kittest::kittest::By;

    // 1. Launch modal.
    let (mut h, _cmds) = harness(vec![]);
    h.run();
    h.get_by_label("Launch pod").click();
    h.run();
    let launch_dialog = h.get(By::new().role(Role::Dialog));
    assert!(
        launch_dialog.accesskit_node().data().is_modal(),
        "Launch modal must set AccessKit modal=true"
    );
    assert_eq!(
        launch_dialog.accesskit_node().label().as_deref(),
        Some("Launch pod?")
    );
    h.key_press(egui::Key::Escape);
    h.run();

    // 2. Shutdown modal (explicit Shut down button).
    let (mut h, _cmds) = harness(vec![Update::Pods(vec![pod_with(serde_json::json!({}))])]);
    h.run();
    h.get_by_label("Shut down").click();
    h.run();
    let shutdown_dialog = h.get(By::new().role(Role::Dialog));
    assert!(
        shutdown_dialog.accesskit_node().data().is_modal(),
        "Shutdown modal must set AccessKit modal=true"
    );
    assert_eq!(
        shutdown_dialog.accesskit_node().label().as_deref(),
        Some("Shut down the pod?")
    );
    h.key_press(egui::Key::Escape);
    h.run();

    // 3. Shutdown modal triggered by window close.
    request_close(&mut h);
    h.run();
    let close_dialog = h.get(By::new().role(Role::Dialog));
    assert!(close_dialog.accesskit_node().data().is_modal());
    assert_eq!(
        close_dialog.accesskit_node().label().as_deref(),
        Some("The pod is still running")
    );
    h.key_press(egui::Key::Escape);
    h.run();

    // 4. Shutdown modal when pod is already gone.
    let (mut h, _cmds) = harness(vec![]);
    h.state_mut().ui.confirm_shutdown = true;
    h.run();
    let gone_dialog = h.get(By::new().role(Role::Dialog));
    assert!(gone_dialog.accesskit_node().data().is_modal());
    assert_eq!(
        gone_dialog.accesskit_node().label().as_deref(),
        Some("The pod is already gone.")
    );
}

#[test]
fn collapsing_headers_paint_focus_ring_when_focused_in_both_themes() {
    fn has_stroke(shape: &egui::Shape, expected: egui::Stroke) -> bool {
        match shape {
            egui::Shape::Rect(r) => r.stroke == expected,
            egui::Shape::Vec(v) => v.iter().any(|s| has_stroke(s, expected)),
            _ => false,
        }
    }

    for (theme, dark_mode) in [(egui::Theme::Dark, true), (egui::Theme::Light, false)] {
        let ctx = egui::Context::default();
        ctx.set_theme(theme);
        let palette = Palette::for_dark_mode(dark_mode);
        let expected = egui::Stroke::new(2.0, palette.focus_ring);

        let mut out1 = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let cr = accessible_collapsing(ui, "GPU market", palette, |ui| {
                    ui.label("offers");
                });
                cr.header_response.request_focus();
            });
        });
        out1.textures_delta.clear();
        assert!(
            !out1.shapes.iter().any(|cs| has_stroke(&cs.shape, expected)),
            "{theme:?} unfocused collapsing header must not paint a focus ring"
        );

        let mut out2 = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = accessible_collapsing(ui, "GPU market", palette, |ui| {
                    ui.label("offers");
                });
            });
        });
        out2.textures_delta.clear();
        assert!(
            out2.shapes.iter().any(|cs| has_stroke(&cs.shape, expected)),
            "{theme:?} focused collapsing header must paint a high-contrast focus ring"
        );
    }
}

#[test]
fn async_outcomes_expose_polite_live_regions() {
    use egui::accesskit::Live;

    let (mut h, _cmds) = harness(vec![
        Update::Pods(vec![pod_with(serde_json::json!({}))]),
        Update::Tunnel(true),
        Update::Zed(ZedStatus {
            provider_models: vec!["gpt-oss:120b".into()],
            default: Some(DefaultModel {
                provider: "offrig".into(),
                model: "gpt-oss:120b".into(),
            }),
            key_env: true,
        }),
        Update::Guard(vec![Check {
            name: "Tunnel avoids the local Ollama port",
            ok: true,
            detail: "11435".into(),
        }]),
        Update::Pull {
            model: "gpt-oss:120b".into(),
            state: PullState::Done,
        },
    ]);
    h.run();
    h.get_by_label("Auto-stop").click();
    h.run();

    // 1. Auto-stop save outcome
    assert_eq!(
        h.get_by_label("Terminate the pod after 30 minutes with every GPU idle.")
            .accesskit_node()
            .live(),
        Live::Polite
    );
    // 2. Tunnel toggle outcome
    assert_eq!(
        h.get_by_label_contains("open on 127.0.0.1:11435")
            .accesskit_node()
            .live(),
        Live::Polite
    );
    // 3. Model pull completion outcome
    assert_eq!(
        h.get_by_label("Finished pulling gpt-oss:120b.")
            .accesskit_node()
            .live(),
        Live::Polite
    );
    // 4. Zed provider write / default outcome
    assert_eq!(
        h.get_by_label("Provider \"offrig\" offers: gpt-oss:120b")
            .accesskit_node()
            .live(),
        Live::Polite
    );
    assert_eq!(
        h.get_by_label("Zed's default agent model: offrig / gpt-oss:120b")
            .accesskit_node()
            .live(),
        Live::Polite
    );
    // 5. Guard checks completion outcome
    assert_eq!(
        h.get_by_label("Guard checks finished: 1 of 1 passed.")
            .accesskit_node()
            .live(),
        Live::Polite
    );
}

#[test]
fn headings_radio_group_and_tables_expose_accesskit_structure() {
    use egui::accesskit::Role;
    use egui_kittest::kittest::By;

    // Without a running pod: check top-level headings, "No pod running", and Launch modal heading.
    let (mut h, _cmds) = harness(vec![]);
    h.run();
    for (label, expected_level) in [
        ("offrig", 1),
        ("Activity", 2),
        ("Profiles", 2),
        ("No pod running", 2),
    ] {
        let node = h.get(By::new().role(Role::Heading).label(label));
        assert_eq!(
            node.accesskit_node().role(),
            Role::Heading,
            "{label} must have Heading role"
        );
        assert_eq!(
            node.accesskit_node().data().level(),
            Some(expected_level),
            "{label} must have heading level {expected_level}"
        );
    }

    // Profiles radio group container labelled by the Profiles heading.
    let radio_group = h.get(By::new().role(Role::RadioGroup));
    assert_eq!(
        radio_group.accesskit_node().label().as_deref(),
        Some("Profiles")
    );

    // Launch modal heading.
    h.get_by_label("Launch pod").click();
    h.run();
    let launch_heading = h.get(By::new().role(Role::Heading).label("Launch pod?"));
    assert_eq!(launch_heading.accesskit_node().data().level(), Some(2));
    h.key_press(egui::Key::Escape);
    h.run();

    // With a running pod and expanded GPU market: check remaining headings and all 3 tables.
    let (mut h, _cmds) = harness(vec![Update::Pods(vec![pod_with(serde_json::json!({}))])]);
    h.run();
    h.get_by_label("GPU market").click();
    h.run();

    for (label, expected_level) in [
        ("offrig-medium (abc)", 2),
        ("Models on the pod", 3),
        ("Zed", 3),
        ("Never on this GPU", 3),
    ] {
        let node = h.get_by_label(label);
        assert_eq!(node.accesskit_node().role(), Role::Heading);
        assert_eq!(node.accesskit_node().data().level(), Some(expected_level));
    }

    for table_label in ["Profile details", "GPU market offers", "Pod details"] {
        let tbl = h.get_by_label(table_label);
        assert_eq!(
            tbl.accesskit_node().role(),
            Role::Table,
            "{table_label} must expose Table role"
        );
    }

    let vram_hdr = h.get_by_label("VRAM");
    assert_eq!(vram_hdr.accesskit_node().role(), Role::ColumnHeader);
    assert_eq!(vram_hdr.accesskit_node().data().row_index(), Some(0));
    assert_eq!(vram_hdr.accesskit_node().data().column_index(), Some(1));

    let gpu_cell = h.get_by_label("A100-SXM4-80GB [Active]");
    assert_eq!(gpu_cell.accesskit_node().role(), Role::RowHeader);
    assert_eq!(gpu_cell.accesskit_node().data().row_index(), Some(1));
    assert_eq!(gpu_cell.accesskit_node().data().column_index(), Some(0));

    let vram_val = h.get_by_label("80 GB");
    assert_eq!(vram_val.accesskit_node().role(), Role::Cell);
    assert_eq!(vram_val.accesskit_node().data().row_index(), Some(1));
    assert_eq!(vram_val.accesskit_node().data().column_index(), Some(1));
}

#[test]
fn activity_log_and_combo_box_support_keyboard_use() {
    use egui::accesskit::Role;

    // 1. Activity log is focusable with Role::Log and responds to keyboard scroll keys.
    let mut updates: Vec<Update> = (0..40)
        .map(|i| Update::Log(format!("log line {i}")))
        .collect();
    updates.push(Update::Pods(vec![pod_with(serde_json::json!({}))]));
    let (mut h, _cmds) = harness(updates);
    h.run();

    let log_region = h.get_by_label("Activity log");
    assert_eq!(log_region.accesskit_node().role(), Role::Log);
    log_region.focus();
    h.run();
    assert!(h.get_by_label("Activity log").is_focused());

    // Pressing Home scrolls to the top (unpinning stick-to-bottom), End returns to bottom.
    h.key_press(egui::Key::Home);
    h.run();
    assert!(
        h.state().ui.log_unpinned,
        "Home should scroll Activity log away from bottom"
    );
    h.key_press(egui::Key::ArrowDown);
    h.run();
    h.key_press(egui::Key::PageDown);
    h.run();
    h.key_press(egui::Key::End);
    h.run();
    assert!(
        !h.state().ui.log_unpinned,
        "End should return Activity log to bottom"
    );

    // 2. Default Zed model ComboBox: Escape returns focus to the ComboBox button.
    h.get_by_value("keep Zed's default").click();
    h.run();
    assert_eq!(
        h.get_by_label("Default Zed model")
            .accesskit_node()
            .data()
            .is_expanded(),
        Some(true)
    );
    h.key_press(egui::Key::Escape);
    h.run();
    let combo = h.get_by_label("Default Zed model");
    assert_eq!(combo.accesskit_node().data().is_expanded(), Some(false));
    assert!(
        combo.is_focused(),
        "Escape must return focus to Default Zed model ComboBox"
    );

    // 3. Selecting an option via Enter closes the popup and returns focus to the ComboBox.
    h.get_by_value("keep Zed's default").click();
    h.run();
    h.get_by_label("gpt-oss:120b").focus();
    h.run();
    h.key_press(egui::Key::Enter);
    h.run();
    assert_eq!(
        h.state().ui.default_model.as_deref(),
        Some("gpt-oss:120b")
    );
    let combo = h.get_by_label("Default Zed model");
    assert_eq!(
        combo.accesskit_node().data().is_expanded(),
        Some(false),
        "Selecting an option with Enter must close the ComboBox popup"
    );
    assert!(
        combo.is_focused(),
        "Selecting an option with Enter must return focus to the ComboBox"
    );

    // 4. Focusing an off-screen control in a short viewport scrolls it into view.
    let (mut app, _cmds, _tx) = test_app();
    app.st.apply(Update::Config(Box::default()));
    app.st.apply(Update::Account(Account {
        client_balance: 13.4,
        current_spend_per_hr: 0.8,
        spend_limit: None,
    }));
    let mut short_h = Harness::builder()
        .with_size(egui::vec2(800.0, 380.0))
        .build_ui_state(|ui, app: &mut App| app.draw(ui), app);
    short_h.run();
    let auto_stop = short_h.get_by_label("Auto-stop");
    auto_stop.focus();
    short_h.run();
    let rect = short_h.get_by_label("Auto-stop").rect();
    assert!(
        rect.bottom() <= 380.0,
        "Focusing off-screen Auto-stop must scroll it into the 380px viewport: {rect:?}"
    );
}
