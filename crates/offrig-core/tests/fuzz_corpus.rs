//! Deterministic seed-corpus regression tests exercising the same untrusted-input
//! parser boundaries targeted by `fuzz/fuzz_targets/*.rs`.

use std::path::Path;

use offrig_core::config::{Config, cuda_at_least, cuda_meets, parse_cuda, runtime_host_floor};
use offrig_core::cost::parse_timestamp;
use offrig_core::lanes::Lane;
use offrig_core::ollama::strip_thinking;
use offrig_core::remote::{
    parse_cuda_version, parse_engine_state, parse_gpu_count, parse_gpu_stats, parse_pull_state,
    parse_self_stop, pull_start_script, validate_model_name,
};
use offrig_core::runpod::Pod;
use offrig_core::sidecar_port;
use offrig_core::sshconfig::{self, HostEntry};
use offrig_core::trace::redact_with;
use offrig_core::verify::{
    Passage, normalise, parse_reply, quote_found, read_claims, thinking_loops,
};
use offrig_core::zed::{self, ZedModel};

fn exercise_config_and_manifest(input: &str) {
    if let Ok(cfg) = toml::from_str::<Config>(input) {
        let _ = cfg.validate();
    }
    let _ = parse_cuda(input);
    let _ = cuda_at_least(input);
    let _ = runtime_host_floor(input);
    let _ = cuda_meets(input, "12.8");

    let lane = Lane {
        tag: Some("fuzz".into()),
        ssh_alias: "offrig-fuzz".into(),
        tunnel_port: 11500,
    };
    let _ = sidecar_port::resolve(&lane, Some(input));

    let valid = validate_model_name(input).is_ok();
    let script = pull_start_script(input);
    if !valid {
        assert!(
            script.is_err(),
            "pull_start_script must reject invalid model name {input:?}"
        );
    }
}

fn exercise_runpod_api(data: &[u8]) {
    if let Ok(pod) = serde_json::from_slice::<Pod>(data) {
        let _ = pod.is_running();
        let _ = pod.created_at_unix();
        let _ = pod.ssh_endpoint();
        let _ = pod.gpu_type();
        let _ = pod.host_cuda();
    }
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let _ = parse_timestamp(text);
    let _ = parse_cuda_version(text);
    let _ = parse_gpu_count(text);
    let _ = parse_gpu_stats(text);
    let _ = parse_pull_state(text, true);
    let _ = parse_pull_state(text, false);
    let _ = parse_self_stop(text);
    let _ = parse_engine_state(text);
}

fn exercise_verify_and_redaction(text: &str) {
    let _ = parse_reply(text);
    let _ = read_claims(text);
    let _ = normalise(text);
    let _ = strip_thinking(text);
    let _ = thinking_loops(text, 8, 3);

    let passages = [Passage {
        id: "chunk:0".into(),
        source: "fuzz.rs".into(),
        text: text.to_string(),
    }];
    let _ = quote_found(text, &passages);

    let models = [ZedModel {
        name: "qwen3:4b".into(),
        display_name: "RunPod · qwen3:4b".into(),
        max_tokens: 32768,
        tools: true,
        images: false,
    }];
    let _ = zed::apply_provider(
        text,
        Path::new("settings.json"),
        "offrig",
        "http://127.0.0.1:11435/v1",
        &models,
    );

    let entry = HostEntry {
        alias: "offrig-fuzz".into(),
        host: "127.0.0.1".into(),
        port: 2222,
        identity_file: "~/.ssh/id_ed25519".into(),
        label: "offrig-fuzz (pod123)".into(),
    };
    let updated = sshconfig::upsert(text, &entry);
    let _ = sshconfig::remove(&updated, "offrig-fuzz");

    let synthetic_secret = ["fuzz", "_secret_", "token_9999"].concat();
    let with_secret = format!("{text} {synthetic_secret} Bearer {synthetic_secret}");
    let masked = redact_with(&with_secret, &[synthetic_secret.as_str()]);
    assert!(
        !masked.contains(synthetic_secret.as_str()),
        "synthetic secret leaked after redaction on input {text:?}"
    );
}

#[test]
fn fuzz_corpus_config_and_manifest() {
    let seeds = [
        "",
        "\0",
        "tunnel_port = 11434\nzed_provider = \"runpod\"\n",
        "auto_stop_idle_minutes = \"off\"\n",
        "auto_stop_idle_minutes = 999999999999\n",
        "[[profiles]]\nname = \"x\"\n",
        "13.4",
        "12.8.1",
        "99.99",
        "0.0",
        "not-a-cuda",
        "11434",
        "11435",
        "11500",
        "11700",
        "65535",
        "65536",
        "-1",
        "qwen3:4b",
        "qwen3:4b; rm -rf /",
        "$(whoami)",
        "model`id`",
        "a/b:c-d_e.f",
        "日本語:タグ",
        "   ",
    ];
    for seed in seeds {
        exercise_config_and_manifest(seed);
    }
}

#[test]
fn fuzz_corpus_runpod_api() {
    let byte_seeds: &[&[u8]] = &[
        b"",
        b"\xff\xfe\xfd",
        b"{}",
        b"[]",
        b"null",
        br#"{"id":"p1","name":"offrig-job","status":"RUNNING","costPerHr":"2.09","gpu":{"count":2},"env":["OFFRIG_PLAN=abc","NOEQUALS"]}"#,
        br#"{"id":"p2","desiredStatus":"EXITED","costPerHr":null,"machine":{"cudaVersion":12.8},"ssh":{"direct":{"host":"1.2.3.4","port":2222}}}"#,
        br#"{"id":"p3","createdAt":"2026-12-07T12:00:00Z","env":{"A":1,"B":true,"C":null}}"#,
        b"2026-02-30T25:61:99Z",
        b"0000-00-00 00:00:00",
        b"CUDA Version: 13.0   Driver Version: 570.00",
        b"CUDA UMD Version: 13.4",
        b"GPU 0: NVIDIA RTX PRO 6000\nGPU 1: NVIDIA RTX PRO 6000",
        b"0, 99, 1024, 96000\nbad,line\n1, NaN, -1, 0",
        b"offrig self-stop: armed fire_at=1796600000 via python3",
        b"offrig self-stop: UNAVAILABLE (no tool)\noffrig self-stop: STOPPED NOT TERMINATED: volume still billing",
        b"pulling manifest\nverifying sha256 digest\nsuccess",
        b"ALIVE=1\nSTARTUP=2\nHEALTH=200\n---LOG---\nApplication startup complete",
        b"ALIVE=0\nSTARTUP=notanumber\nHEALTH=000\n",
    ];
    for seed in byte_seeds {
        exercise_runpod_api(seed);
    }
}

#[test]
fn fuzz_corpus_verify_and_redaction() {
    let seeds = [
        "",
        "\0\r\n",
        "{}",
        "not json at all",
        r#"{"reasoning":"ok","verdict":"supported","evidence_quote":"hello world!!","passage_id":"chunk:0"}"#,
        r#"{"id":"c1","check_type":"grounded","claim":"x"}"#,
        "{\"id\":\"c1\",\"check_type\":\"grounded\",\"claim\":\"x\"}\n{bad json}",
        "<think>reasoning\n</think>final answer",
        "<think>unclosed thinking",
        "repeat me repeat me repeat me repeat me repeat me repeat me repeat me repeat me",
        "// jsonc comment\n{\n  \"theme\": \"dark\",\n}\n",
        "{ broken jsonc [[",
        "# >>> offrig:offrig-fuzz >>>\nHost offrig-fuzz\n# <<< offrig:offrig-fuzz <<<\n",
        "# >>> offrig:offrig-fuzz >>>\nunterminated block",
        "Authorization: Bearer abc123, café BEARER xyz987 \"bearer trailing\"",
        "日本語 Bearer 日本語トークン 終わり",
    ];
    for seed in seeds {
        exercise_verify_and_redaction(seed);
    }
}
