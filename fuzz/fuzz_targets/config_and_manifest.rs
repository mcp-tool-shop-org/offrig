#![no_main]

use libfuzzer_sys::fuzz_target;
use offrig_core::config::{Config, cuda_at_least, cuda_meets, parse_cuda, runtime_host_floor};
use offrig_core::lanes::Lane;
use offrig_core::remote::{pull_start_script, validate_model_name};
use offrig_core::sidecar_port;

fuzz_target!(|data: &[u8]| {
    let Ok(input) = std::str::from_utf8(data) else {
        return;
    };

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
        assert!(script.is_err());
    }
});
