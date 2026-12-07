#![no_main]

use libfuzzer_sys::fuzz_target;
use offrig_core::cost::parse_timestamp;
use offrig_core::remote::{
    parse_cuda_version, parse_engine_state, parse_gpu_count, parse_gpu_stats, parse_pull_state,
    parse_self_stop,
};
use offrig_core::runpod::Pod;

fuzz_target!(|data: &[u8]| {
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
});
