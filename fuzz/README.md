# offrig fuzz targets (`cargo-fuzz`)

Standalone `libfuzzer-sys` fuzz targets exercising `offrig-core`'s untrusted-input boundaries:

- `config_and_manifest`: TOML `Config` deserialization & validation, CUDA version comparison/floor logic, sidecar port override parsing, and Ollama model-name shell-injection validation.
- `runpod_api`: RunPod REST v2 `Pod` JSON parsing, RFC 3339 timestamp parsing, and pod SSH output parsers (`nvidia-smi` CUDA/GPU-count/CSV stats, pull state, `self-stop.status`, engine state).
- `verify_and_redaction`: Verifier JSON reply & JSONL claim parsing, quote normalization/matching, thinking-loop detection, Zed JSONC CST editing, `~/.ssh/config` marked-block editing, and secret redaction invariants.

## Running

With `cargo-fuzz` and a nightly toolchain on Linux/macOS:

```bash
cargo +nightly fuzz run config_and_manifest -- -max_total_time=60
cargo +nightly fuzz run runpod_api -- -max_total_time=60
cargo +nightly fuzz run verify_and_redaction -- -max_total_time=60
```

Deterministic regression tests covering the same entrypoints run on every platform in CI via `cargo test --workspace --locked` (`crates/offrig-core/tests/fuzz_corpus.rs`).
