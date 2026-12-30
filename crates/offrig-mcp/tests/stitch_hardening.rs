//! End-to-end MCP boundary tests for:
//! - `scp` argument injection & host-syntax rejection (`--` delimiter + `./` prefix)
//! - Host path confinement to the project root across `offrig_put`, `offrig_get`, `offrig_exec`
//! - Concurrent RunPod / OpenRouter HTTP latency in `offrig_status` and `offrig_plan`
//! - Non-blocking concurrent MCP calls while `offrig_status` waits on registry locks / remote I/O

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{install_fake_tools, path_with, temp};
use offrig_core::account::ProjectsRegistry;
use offrig_core::config::Config;
use offrig_core::lanes::Registry;
use offrig_core::store::{NewPlan, Store};
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::{ConfigureCommandExt, TokioChildProcess};
use serde_json::{Value, json};

const RTX_S: &str = "NVIDIA RTX PRO 6000 Blackwell Server Edition";

type Client = RunningService<RoleClient, ()>;

fn body(r: &CallToolResult) -> Value {
    r.structured_content.clone().expect("structured content")
}

async fn call(client: &Client, name: &'static str, a: Value) -> CallToolResult {
    client
        .call_tool(
            CallToolRequestParams::new(name).with_arguments(a.as_object().cloned().expect("obj")),
        )
        .await
        .expect("call")
}

/// A concurrent (thread-per-connection) mock HTTP server so delayed endpoints truly overlap
/// when the client issues parallel requests.
fn mock_concurrent(
    handler: impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let hits: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&hits);
    let handler = Arc::new(handler);
    std::thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            let log = Arc::clone(&log);
            let handler = Arc::clone(&handler);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    return;
                }
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts
                    .next()
                    .unwrap_or("")
                    .split('?')
                    .next()
                    .unwrap_or("")
                    .to_string();
                let route = format!("{method} {path}");
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).is_err() || h == "\r\n" || h.is_empty() {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut req_body = vec![0u8; len];
                let _ = reader.read_exact(&mut req_body);
                let req_body = String::from_utf8_lossy(&req_body).to_string();
                log.lock().expect("hits").push(route.clone());
                let (status, text) = handler(&route, &req_body);
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
                let _ = reader.get_mut().write_all(resp.as_bytes());
            });
        }
    });
    (url, hits)
}

#[tokio::test]
async fn mcp_job_tools_confine_paths_and_block_scp_injection_while_allowing_nested_project_paths() {
    let base = temp("stitch-confine-scp");
    let project = base.join("project");
    let outside = base.join("outside");
    std::fs::create_dir_all(&project).expect("project");
    std::fs::create_dir_all(&outside).expect("outside");
    let outside_secret = outside.join("secret.txt");
    std::fs::write(&outside_secret, "top-secret").expect("outside secret");

    // Pre-allocate project lane and open a live job plan with an ssh endpoint.
    let cfg_dir = base.join("cfg");
    let lane = Registry::at(&cfg_dir)
        .lane_for_project(&project, &Config::default())
        .expect("lane");
    let tag = lane.tag.expect("tag");
    let pod_name = format!("offrig-{tag}-job");
    let plan_id = {
        let s = Store::open(&project.join(".offrig").join("offrig.db")).expect("store");
        s.set_budget_cap(50.0).expect("cap");
        let p = s
            .create_plan(NewPlan {
                profile: "job".into(),
                gpu_count: 1,
                gpu_types: vec![RTX_S.into()],
                max_hours: 1.0,
                max_price_hr: 2.09,
                note: None,
            })
            .expect("plan");
        s.set_plan_lane(p.id, &tag).expect("lane");
        s.commit_plan(p.id).expect("commit");
        s.attach_pod(p.id, "pod-job-1").expect("attach");
        p.id
    };

    let pod_json = json!({
        "id": "pod-job-1",
        "name": pod_name,
        "desiredStatus": "RUNNING",
        "costPerHr": 2.09,
        "publicIp": "203.0.113.9",
        "portMappings": {"22": 40022},
        "ports": ["22/tcp"],
        "gpuCount": 1,
        "machine": {"gpuTypeId": RTX_S}
    })
    .to_string();
    let (url, _hits) = mock_concurrent(move |route, _| match route {
        "GET /pods/pod-job-1" => (200, pod_json.clone()),
        _ => (404, "{}".into()),
    });

    let (bin, fake) = install_fake_tools(&base);
    std::fs::write(
        fake.join("rules.json"),
        json!([
            {"contains": "tail -n", "stdout": "exited 0\ndone\n"}
        ])
        .to_string(),
    )
    .expect("rules");

    // Set up symlink/junction escape inside project pointing to outside.
    let mut escape_paths: Vec<String> = vec![
        "../outside/secret.txt".into(),
        "sub/../../outside/secret.txt".into(),
        outside_secret.to_string_lossy().into_owned(),
        outside.join("new/dump.bin").to_string_lossy().into_owned(),
        ".".into(),
        project.to_string_lossy().into_owned(),
        "-oProxyCommand=echo".into(),
        "--foo".into(),
        "sub/-oProxyCommand=echo".into(),
        "evilhost:payload".into(),
        "sub/evilhost:payload".into(),
    ];

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(&outside_secret, project.join("link-file")).expect("symlink file");
        symlink(&outside, project.join("link-dir")).expect("symlink dir");
        symlink(outside.join("missing.txt"), project.join("broken-link")).expect("broken");
        escape_paths.push("link-file".into());
        escape_paths.push("link-dir/secret.txt".into());
        escape_paths.push("link-dir/new/dump.log".into());
        escape_paths.push("broken-link".into());
    }
    #[cfg(windows)]
    {
        let link_dir = project.join("link-dir");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link_dir)
            .arg(&outside)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if status.is_ok_and(|s| s.success()) {
            escape_paths.push("link-dir/secret.txt".into());
            escape_paths.push("link-dir/new/dump.log".into());
        }
    }

    let cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_offrig-mcp")).configure(|c| {
        c.arg("--project").arg(&project);
        c.env("RUNPOD_API_KEY", "test-key");
        c.env_remove("OPENROUTER_API_KEY");
        c.env("OFFRIG_CONFIG_DIR", &cfg_dir);
        c.env("OFFRIG_TEST_HOME", base.join("home"));
        c.env("OFFRIG_TEST_RUNPOD_BASE", &url);
        c.env("OFFRIG_TEST_NO_WATCHDOG", "1");
        c.env("FAKE_SSH_DIR", &fake);
        c.env("PATH", path_with(&bin));
    });
    let client = ().serve(TokioChildProcess::new(cmd).expect("spawn")).await.expect("connect");

    // Every unconfined or injection path MUST be refused before spawning scp.
    for bad in &escape_paths {
        let put = call(
            &client,
            "offrig_put",
            json!({"local": bad, "pod": "in/file.txt", "plan_id": plan_id}),
        )
        .await;
        assert_eq!(put.is_error, Some(true), "put must reject {bad:?}");
        assert_eq!(body(&put)["code"], "refused", "put {bad:?}: {}", body(&put));

        let get = call(
            &client,
            "offrig_get",
            json!({"local": bad, "pod": "out/file.txt", "plan_id": plan_id}),
        )
        .await;
        assert_eq!(get.is_error, Some(true), "get must reject {bad:?}");
        assert_eq!(body(&get)["code"], "refused", "get {bad:?}: {}", body(&get));

        let exec = call(
            &client,
            "offrig_exec",
            json!({
                "action": "status",
                "name": "train",
                "save_log": bad,
                "plan_id": plan_id
            }),
        )
        .await;
        assert_eq!(
            exec.is_error,
            Some(true),
            "exec save_log must reject {bad:?}"
        );
        assert_eq!(
            body(&exec)["code"],
            "refused",
            "exec {bad:?}: {}",
            body(&exec)
        );
    }

    let calls_before = std::fs::read_to_string(fake.join("calls.log")).unwrap_or_default();
    assert!(
        !calls_before.contains("scp|"),
        "scp must never be spawned for rejected paths: {calls_before}"
    );
    assert!(
        !outside.join("new").exists(),
        "no outside directory may be created"
    );

    // Valid nested project-relative paths succeed and produce `--` + `./` in scp argv.
    let nested_in = project.join("nested").join("in").join("data.txt");
    std::fs::create_dir_all(nested_in.parent().expect("parent")).expect("dir");
    std::fs::write(&nested_in, "hello-world").expect("write");

    let put_ok = call(
        &client,
        "offrig_put",
        json!({"local": "nested/in/data.txt", "pod": "in/data.txt", "plan_id": plan_id}),
    )
    .await;
    assert_eq!(put_ok.is_error, Some(false), "{}", body(&put_ok));

    let get_ok = call(
        &client,
        "offrig_get",
        json!({"local": "nested/out/result.bin", "pod": "out/result.bin", "plan_id": plan_id}),
    )
    .await;
    assert_eq!(get_ok.is_error, Some(false), "{}", body(&get_ok));
    assert!(
        project
            .join("nested")
            .join("out")
            .join("result.bin")
            .is_file()
    );

    let exec_ok = call(
        &client,
        "offrig_exec",
        json!({
            "action": "status",
            "name": "train",
            "save_log": "nested/logs/train.log",
            "plan_id": plan_id
        }),
    )
    .await;
    assert_eq!(exec_ok.is_error, Some(false), "{}", body(&exec_ok));
    assert!(
        project
            .join("nested")
            .join("logs")
            .join("train.log")
            .is_file()
    );

    let calls_after = std::fs::read_to_string(fake.join("calls.log")).expect("calls.log");
    let scp_lines: Vec<&str> = calls_after
        .lines()
        .filter(|l| l.starts_with("scp|"))
        .collect();
    assert_eq!(scp_lines.len(), 3, "expected 3 scp calls: {calls_after}");
    assert!(
        scp_lines[0].contains(" -- ./data.txt ")
            && scp_lines[0].ends_with(":/workspace/job/in/data.txt"),
        "upload scp argv must use -- and ./ prefix: {}",
        scp_lines[0]
    );
    assert!(
        scp_lines[1].contains(" -- ") && scp_lines[1].ends_with(" ./result.bin"),
        "download scp argv must use -- and ./ prefix: {}",
        scp_lines[1]
    );
    assert!(
        scp_lines[2].contains(" -- ") && scp_lines[2].ends_with(" ./train.log"),
        "save_log scp argv must use -- and ./ prefix: {}",
        scp_lines[2]
    );

    client.cancel().await.expect("shutdown");
    #[cfg(windows)]
    {
        let _ = std::fs::remove_dir(project.join("link-dir"));
    }
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn offrig_status_and_offrig_plan_run_independent_http_calls_concurrently() {
    let dir = temp("stitch-http-latency");
    Store::open(&dir.join(".offrig").join("offrig.db"))
        .expect("store")
        .set_budget_cap(100.0)
        .expect("cap");

    // Each mock endpoint sleeps 200ms and tracks peak simultaneous in-flight HTTP calls:
    // - offrig_status makes 3 independent HTTP calls (GET /pods, POST /graphql, GET /credits)
    //   -> serial >= 600ms; concurrent overlaps (>= 2 in flight) and finishes < 500ms even on slow CI.
    // - offrig_plan makes 2 independent HTTP calls (GET /catalog/gpus, POST /graphql)
    //   -> serial >= 400ms; concurrent overlaps (>= 2 in flight) and finishes < 360ms even on slow CI.
    let delay = Duration::from_millis(200);
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    fn record_overlap(cur_ctr: &AtomicUsize, max_ctr: &AtomicUsize, delay: Duration) {
        let now = cur_ctr.fetch_add(1, Ordering::SeqCst) + 1;
        max_ctr.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(delay);
        cur_ctr.fetch_sub(1, Ordering::SeqCst);
    }
    let rp_in_flight = Arc::clone(&in_flight);
    let rp_max = Arc::clone(&max_in_flight);
    let (rp_url, _rp_hits) = mock_concurrent(move |route, req_body| {
        record_overlap(&rp_in_flight, &rp_max, delay);
        match route {
            "GET /pods" => (200, "[]".into()),
            "POST /graphql" if req_body.contains("myself") => (
                200,
                r#"{"data":{"myself":{"clientBalance":50.0,"currentSpendPerHr":0.0,"spendLimit":80}}}"#
                    .into(),
            ),
            "GET /catalog/gpus" => (
                200,
                format!(
                    r#"{{"gpus":[{{"id":"{RTX_S}","name":"RTX PRO 6000","memory":96,"secure":true,"price":{{"secure":2.09}},"maxCount":{{"secure":8}},"availability":"HIGH"}}]}}"#
                ),
            ),
            _ => (404, "{}".into()),
        }
    });
    let or_in_flight = Arc::clone(&in_flight);
    let or_max = Arc::clone(&max_in_flight);
    let (or_url, _or_hits) = mock_concurrent(move |route, _| {
        record_overlap(&or_in_flight, &or_max, delay);
        match route {
            "GET /credits" => (
                200,
                r#"{"data":{"total_credits":20.0,"total_usage":7.5}}"#.into(),
            ),
            _ => (404, "{}".into()),
        }
    });

    let cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_offrig-mcp")).configure(|c| {
        c.arg("--project").arg(&dir);
        c.env("RUNPOD_API_KEY", "test-key");
        c.env("OPENROUTER_API_KEY", "test-or-key");
        c.env("OFFRIG_CONFIG_DIR", dir.join("cfg"));
        c.env("OFFRIG_TEST_RUNPOD_BASE", &rp_url);
        c.env("OFFRIG_TEST_OPENROUTER_BASE", &or_url);
        c.env("OFFRIG_TEST_NO_WATCHDOG", "1");
    });
    let client = ().serve(TokioChildProcess::new(cmd).expect("spawn")).await.expect("connect");

    // Warm up the server and open its store before timing.
    let _ = call(&client, "offrig_handoffs", json!({"action": "list"})).await;

    max_in_flight.store(0, Ordering::SeqCst);
    let t0 = Instant::now();
    let st = call(&client, "offrig_status", json!({})).await;
    let status_elapsed = t0.elapsed();
    let status_peak = max_in_flight.load(Ordering::SeqCst);
    assert_eq!(st.is_error, Some(false), "{}", body(&st));
    let sb = body(&st);
    assert_eq!(sb["runpod"]["balance"], 50.0, "{sb}");
    assert_eq!(sb["budgets"]["openrouter"]["balance"], 12.5, "{sb}");
    eprintln!(
        "latency_benchmark: offrig_status_3x200ms={status_elapsed:?} peak_in_flight={status_peak}"
    );
    assert!(
        status_peak >= 2,
        "offrig_status did not overlap independent HTTP requests (peak_in_flight={status_peak})"
    );
    assert!(
        status_elapsed < Duration::from_millis(500),
        "offrig_status took {status_elapsed:?} (expected < 500ms vs >= 600ms serial)"
    );

    max_in_flight.store(0, Ordering::SeqCst);
    let t1 = Instant::now();
    let pl = call(
        &client,
        "offrig_plan",
        json!({"profile": "job", "max_hours": 1.0, "no_fallback": true}),
    )
    .await;
    let plan_elapsed = t1.elapsed();
    let plan_peak = max_in_flight.load(Ordering::SeqCst);
    assert_eq!(pl.is_error, Some(false), "{}", body(&pl));
    let pb = body(&pl);
    assert!(
        pb["runpod_runway_hours_with_pod"].is_number(),
        "account balance must be fetched concurrently: {pb}"
    );
    eprintln!(
        "latency_benchmark: offrig_plan_2x200ms={plan_elapsed:?} peak_in_flight={plan_peak}"
    );
    assert!(
        plan_peak >= 2,
        "offrig_plan did not overlap independent HTTP requests (peak_in_flight={plan_peak})"
    );
    assert!(
        plan_elapsed < Duration::from_millis(360),
        "offrig_plan took {plan_elapsed:?} (expected < 360ms vs >= 400ms serial)"
    );

    client.cancel().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn offrig_status_does_not_hold_store_mutex_across_registry_lock_or_block_concurrent_calls() {
    let base = temp("stitch-nonblock-mcp");
    let cfg_dir = base.join("cfg");
    let me = base.join("me");
    let sib = base.join("sib");
    std::fs::create_dir_all(&cfg_dir).expect("cfg");
    std::fs::create_dir_all(&me).expect("me");
    std::fs::create_dir_all(&sib).expect("sib");

    let reg = Registry::at(&cfg_dir);
    let _ = reg.lane_for_project(&me, &Config::default()).expect("me");
    let _ = reg.lane_for_project(&sib, &Config::default()).expect("sib");
    let preg = ProjectsRegistry::at(&cfg_dir);
    preg.add(&me).expect("add me");
    preg.add(&sib).expect("add sib");

    Store::open(&me.join(".offrig").join("offrig.db"))
        .expect("me store")
        .set_budget_cap(40.0)
        .expect("cap");
    Store::open(&sib.join(".offrig").join("offrig.db"))
        .expect("sib store")
        .set_budget_cap(60.0)
        .expect("cap");

    let (rp_url, _) = mock_concurrent(|route, req_body| {
        match route {
        "GET /pods" => (200, "[]".into()),
        "POST /graphql" if req_body.contains("myself") => (
            200,
            r#"{"data":{"myself":{"clientBalance":90.0,"currentSpendPerHr":0.0,"spendLimit":120}}}"#
                .into(),
        ),
        _ => (404, "{}".into()),
    }
    });

    let cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_offrig-mcp")).configure(|c| {
        c.arg("--project").arg(&me);
        c.env("RUNPOD_API_KEY", "test-key");
        c.env_remove("OPENROUTER_API_KEY");
        c.env("OFFRIG_CONFIG_DIR", &cfg_dir);
        c.env("OFFRIG_TEST_RUNPOD_BASE", &rp_url);
        c.env("OFFRIG_TEST_NO_WATCHDOG", "1");
    });
    let client = ().serve(TokioChildProcess::new(cmd).expect("spawn")).await.expect("connect");

    // Pre-open the sidecar store.
    let _ = call(&client, "offrig_handoffs", json!({"action": "list"})).await;

    // Hold `budget-projects.lock` for 220ms so Phase 2 of `offrig_status` waits on the
    // registry lock. Because `offrig_status` releases `self.store` BEFORE locking the
    // registry file and offloads blocking I/O off Tokio workers, a concurrent
    // `offrig_memory_record` must complete well before the registry lock is released!
    let lock_path = cfg_dir.join("budget-projects.lock");
    std::fs::write(&lock_path, b"held").expect("lock");
    let lock_release = lock_path.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(220));
        let _ = std::fs::remove_file(&lock_release);
    });

    let status_fut = call(&client, "offrig_status", json!({}));
    let concurrent_store_fut = async {
        tokio::time::sleep(Duration::from_millis(40)).await;
        let t0 = Instant::now();
        let rec = call(
            &client,
            "offrig_memory_record",
            json!({
                "kind": "fact",
                "body": "store mutex stayed free while status waited on registry lock",
                "author": "test"
            }),
        )
        .await;
        (rec, t0.elapsed())
    };

    let (st, (rec, rec_elapsed)) = tokio::join!(status_fut, concurrent_store_fut);
    assert_eq!(rec.is_error, Some(false), "{}", body(&rec));
    assert_eq!(st.is_error, Some(false), "{}", body(&st));
    assert_eq!(body(&st)["account"]["runpod"]["caps"], 100.0);
    assert!(
        rec_elapsed < Duration::from_millis(120),
        "concurrent store write waited on offrig_status registry lock ({rec_elapsed:?})"
    );

    client.cancel().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&base);
}
