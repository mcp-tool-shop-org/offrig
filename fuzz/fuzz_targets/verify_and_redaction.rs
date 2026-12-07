#![no_main]

use std::path::Path;

use libfuzzer_sys::fuzz_target;
use offrig_core::ollama::strip_thinking;
use offrig_core::sshconfig::{self, HostEntry};
use offrig_core::trace::redact_with;
use offrig_core::verify::{
    Passage, normalise, parse_reply, quote_found, read_claims, thinking_loops,
};
use offrig_core::zed::{self, ZedModel};

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };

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
    assert!(!masked.contains(synthetic_secret.as_str()));
});
