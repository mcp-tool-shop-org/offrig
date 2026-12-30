# Changelog

All notable changes to offrig are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and offrig follows
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.4.6] - 2026-12-29

### Fixed
- **Launch rollback retries, Windows CI & release test-env guards (`#96`):** Retried pod teardown on launch failure and kept plans open if pod deletion fails, added Windows CI job + fuzz crate checks + `OFFRIG_TEST_` release guard, upgraded `zbus 5.19.2`/`zvariant 5.15.2`, canonicalized deepest existing ancestors for Windows 8.3 short paths, and hardened MCP concurrency tests with deterministic in-flight overlap checks.

## [1.4.5] - 2026-12-29

### Security & Hardening
- **SCP Argument-Injection & MCP Job Path Confinement (`offrig-core`, `offrig-mcp`):** Hardened SCP remote path arguments against option injection and confined MCP job file I/O to canonical workspace/job directories ([#92](https://github.com/mcp-tool-shop-org/offrig/pull/92)).
- **Zero OSV Advisories Across All Lockfiles (`Cargo.lock`, `tools/embed-serve/requirements.txt`, `osv-scanner.toml`, `site/package-lock.json`):** Upgraded `zbus` (`5.19.0 -> 5.19.1`), `transformers` (`5.19.0 -> 5.25.0`), `sentence-transformers==6.3.0`, `huggingface-hub==2.8.0`, and `kernels==0.19.3`, and documented the text-only `pillow 13.0.0` exception ([#91](https://github.com/mcp-tool-shop-org/offrig/pull/91)).

### Performance
- **Async MCP Store Offload & Streaming Int8 Top-K Search (`offrig-core`, `offrig-mcp`):** Parallelized MCP `tokio::join!` calls, offloaded blocking SQLite store work via `spawn_blocking` with mutex release and single-pass sibling DB scans, and switched vector search to streaming int8 top-K (`~3.96x` faster over 10k chunks) ([#92](https://github.com/mcp-tool-shop-org/offrig/pull/92)).
- **Concurrent GUI Worker Refresh (`offrig-app`):** Moved background worker refreshes off sequential polling paths in the `egui` desktop UI ([#94](https://github.com/mcp-tool-shop-org/offrig/pull/94)).

### Accessibility (WCAG 2.2 AA) & Documentation Site
- **Desktop GUI Accessibility (`offrig-app`):** Improved focus management, responsive layout, contrast, and accessible widget metadata across the `egui` desktop application ([#94](https://github.com/mcp-tool-shop-org/offrig/pull/94)).
- **Documentation & Site Theme Upgrade (`site/`):** Upgraded `@mcptoolshop/site-theme` to `^2.4.1`, preserved CLI placeholders (`<id>`, `<version>`, `<path>`, `<project>`) and table markup in hero `<pre>` blocks, and resolved Starlight WCAG 2.2 AA findings ([#91](https://github.com/mcp-tool-shop-org/offrig/pull/91)).

## [1.4.4] - 2026-12-08

### Documentation & Security

- **OpenSSF Best Practices Passing (`#17692`):** added the OpenSSF Best Practices Passing badge to `README.md` (`#89`) alongside the OpenSSF Scorecard security hardening, SHA-pinned workflows, OSV/fuzzing gates, and supply-chain pinning baseline.

## [1.4.3] - 2026-12-07

### Security

- **Zero OSV advisories across all lockfiles:** upgraded `certifi` (`2026.7.22 -> 2026.11.20`), `filelock` (`4.2.0 -> 4.3.3`), `pillow` (`12.3.0 -> 13.0.0`), and `setuptools` (`84.0.0 -> 84.2.1`) in `tools/embed-serve/requirements.txt` (clearing all 89 Scorecard OSV advisories), updated yanked crates (`async-executor`, `clipboard-win`, `pin-project-lite`) in `Cargo.lock`, and expanded the CI OSV scan to cover `Cargo.lock`, `site/package-lock.json`, `tools/embed-serve/requirements.txt`, and `tools/embed-serve/requirements-ci.txt`.
- **SHA-pinned workflows & hash-pinned CI Python install:** pinned all GitHub Actions across `ci.yml`, `pages.yml`, and `release.yml` to 40-character commit SHAs, enforced top-level `permissions: {}` with minimal job-level scopes on every workflow, and hash-pinned `coverage==7.18.0` via `tools/embed-serve/requirements-ci.txt` (`--require-hashes`).
- **Signed release provenance:** added `actions/attest-build-provenance` (SLSA build provenance) to `.github/workflows/release.yml` and attached `offrig-<version>.sigstore.json` alongside `SHA256SUMS` on GitHub Releases.
- **Continuous fuzzing & dependency hygiene:** added standalone `cargo-fuzz` (`libfuzzer-sys`) targets in `fuzz/` exercising `offrig-core` config/manifest, RunPod API/SSH output, and verifier/Zed/SSH/redaction parsers plus deterministic seed-corpus tests in `crates/offrig-core/tests/fuzz_corpus.rs`; added `.github/dependabot.yml` (`open-pull-requests-limit: 0`, security-updates-only across `github-actions`, `cargo`, `pip`, `npm`).

### Documentation

- docs(core): reason about the RunPod request rate across parallel lanes against the 2026-10-27 global limit, and note the account-balance GraphQL call stays until early 2027 (#66)

## [1.4.2] - 2026-12-01

- fix(core,cli,mcp): retry RunPod 429 on all calls (#66) and show budget floor + 4-decimal spend (#35) (#81)
- feat(core,mcp): add optional OpenRouter provider pin to offrig_complete (#36) (#82)
- test(mcp): bound pod ready timeout in launch_wait to prevent 15m hang (#19) (#83)

## [1.4.1] - 2026-11-27

**For planned side-car pods (`offrig_plan` / `offrig_launch`), the on-pod deadline timer now works on images without `runpodctl`, closed-pod spend books at the rented rate rather than the plan ceiling, and `worst_case` covers the full on-pod self-stop tail.** Pods started by hand with `offrig up` or from the desktop app are not covered. Plans near their cap may now be refused: the worst case includes the self-stop tail (120 s margin + 660 s retry span).

### Fixed

- **Planned-pod booking, worst-case tail, and stopped-pod warnings:**
  - `offrig` records the pod's actual `cost_per_hr` from `RUNNING` polls (keeping the highest rate seen) and uses it whenever `get_pod` fails or returns `404` on close, instead of falling back to `max_price_hr`.
  - When a pod is already gone (`404` or absent) and `self-stop.status` shows the on-pod timer armed, `offrig_shutdown` and the watchdog cap booked time at `max(min(now, deadline + 120 s + 660 s), last_seen)` (`last_seen` recorded on live non-`TERMINATED` polls); otherwise spend books up to `now`.
  - `offrig_plan` and launch-time cap checks price `worst_case` over `max_hours + 780 s` (`120 s` self-stop margin + `660 s` worst-case HTTP retry span across the `python3` and `curl` passes), rounded up to cents.
  - `offrig_status` and the watchdog raise `offrig self-stop: STOPPED NOT TERMINATED: volume still billing` whenever an open plan's pod is `EXITED` or `STOPPED` past its deadline; bootstrap appends to `self-stop.status` (`tee -a`) so restarts preserve history, clamps oversized numeric `Retry-After` headers before integer comparison in `curl`, and fires immediately if `date` returns empty output.
- **On-pod self-stop API fallback when `runpodctl` is missing (`crates/offrig-core/src/spec.rs`):**
  - When a planned pod's image lacks `runpodctl`, `self_stop_timer` now falls back to calling RunPod's REST API v2 (`DELETE https://api.runpod.io/v2/pods/$RUNPOD_POD_ID` retried 4 times with exponential backoff and HTTP `429` `Retry-After` handling, then `POST .../action` `{"action":"terminate"}`) via `python3` (`import ssl, urllib.request` preflight, falling through to `curl` at fire time if Python fails) or `curl` second, authenticating with the pod-injected `RUNPOD_POD_ID` and pod-scoped `RUNPOD_API_KEY` without downloading anything or changing any image. The `runpodctl` branch likewise retries `pod delete` / `remove pod` before any stop fallback.
  - At boot, bootstrap logs a non-gating `GET /v2/pods/$RUNPOD_POD_ID` status check to `bootstrap.log` on REST-fallback pods and writes `offrig self-stop: armed fire_at=<n> via <tool>` (or `offrig self-stop: UNAVAILABLE (<missing>)`) to `self-stop.status`. If all termination attempts fail and a last-resort `stop` is attempted, bootstrap first appends `offrig self-stop: STOPPED NOT TERMINATED: volume still billing` to `self-stop.status` (surfaced by `self_stop_warning`). `RUNPOD_API_KEY` is never printed or written to `self-stop.status` or `bootstrap.log`.

## [1.4.0] - 2026-11-25

**A pod offrig launches from a plan is never left running unseen, and MCP clients can follow a launch as a task.** For planned launches, the watchdog now finds pods whose launching process died before the pod was recorded and terminates them (or, when it cannot tell, flags them in `offrig_status` as `unknown_create_pods`), a launch probes before it creates, and the pod carries an on-pod deadline timer. Pods started by hand with `offrig up` or from the app are not covered. The side-car also serves `offrig_launch` as an MCP task and the `offrig-session` procedure as an MCP skill.

- **MCP Tasks for `offrig_launch` (`io.modelcontextprotocol/tasks`) and static `offrig-session` skill (`io.modelcontextprotocol/skills`):**
  - Raised the `rmcp` dependency floor in `crates/offrig-mcp/Cargo.toml` from `3.5.0` to `3.9.0` (while keeping `Cargo.lock` at `3.9.0`) because `io.modelcontextprotocol/skills` (`skills/list` and `skills/get`) requires `rmcp 3.9.0`.
  - Declared `io.modelcontextprotocol/tasks` on the side-car server. Per-request when the client declares tasks support, `offrig_launch` returns a `CreateTaskResult` with an opaque OS-CSPRNG (`getrandom`) `taskId` mapped to the launch job; `tasks/get` projects the launch job's state (`working`, `completed` including tool-level `isError: true` failures, `cancelled`, and `failed` reserved for protocol errors) alongside `progress`, `warnings`, and `deadline`; `tasks/cancel` rejects terminal tasks (`-32602`, directing callers to `offrig_shutdown`) and on running launches routes through `offrig_shutdown` with `"task cancelled"` without pre-cancelling before in-flight handoffs are checked (reporting that the pod is still running and how to proceed via `offrig_shutdown` with a `reason` if refused); `tasks/update` is refused; `ttlMs` governs task handle retention only while `plan.deadline()`, the watchdog, and on-pod self-stop remain authoritative. Non-declaring clients continue to receive the unchanged synchronous `offrig_launch` + `offrig_job` flow.
  - Declared `io.modelcontextprotocol/skills` alongside `resources` and served `skill://offrig/offrig-session/SKILL.md` (procedure only) with a static `sha256:` byte manifest via `skills/list`, `skills/get`, and `resources/read`.

- **Orphan-pod recovery and on-pod deadline backstop:**
  - Before closing a pod-less committed plan (and on each step while `pod_id` is unset),
    the watchdog checks the plan's journal (`created pod <id>`), `OFFRIG_PLAN` marker
    (strictly within the plan's own lane via `owns_pod`), and on open plans when RunPod's
    listing omits `env` for every pod (never on the plain lane) exact lane pod name; after
    a plan is closed, `unresolved_create_after_close` matches strictly by the plan's
    journaled pod ID or `OFFRIG_PLAN` marker (never by name alone), and `lane_busy`
    refuses new launches in a lane while any closed plan in that lane still has an
    unresolved `create_pod`.
  - When a closed plan's launching process is proven dead without a matched pod, the
    watchdog never writes `"no pod created"`: it inspects live owned lane pods created at
    or after `committed_at` not held by any open plan, terminates any carrying this plan's
    `OFFRIG_PLAN` or journaled pod ID, and otherwise records
    `"abandoned: ... whether a pod exists is unknown"` while keeping a loud
    `unknown_create_pods` warning visible in `offrig_status` until the candidate pods are
    shut down.
  - Non-committed plans can no longer adopt late pods: `Store::attach_pod` requires
    `state = 'committed'` (journaling `attach_pod_conflict(plan_not_committed)` on closed,
    cancelled, or planned plans), `claim_or_terminate_with` still falls through to
    `terminate_unclaimed_pod` even if re-reading the plan fails after a refusal,
    `create_when_free_while` re-checks committed state on every capacity poll so
    cross-process `offrig_shutdown` stops before `POST /pods`, and `offrig_shutdown`
    always warns (`"a pod may exist"`) and spawns or keeps the plan watchdog whenever
    `unfinished_create_pod` is `Some` (even if the launcher is already proven dead).
  - Concurrent side-cars in the same project can no longer create a second pod for one plan:
    `Store::begin_launch_with_account` checks state, commits, and creates the launch job
    atomically in one `BEGIN IMMEDIATE` transaction (running OS liveness probes into a
    `LivenessSnapshot` before `BEGIN IMMEDIATE` so process spawns never hold the SQLite
    write lock); `LaunchJobGuard` drop on an unsettled panic/abort leaves `create_pod`
    unresolved and marks the job `failed` with `step = "failed_create_unknown"`, blocking
    relaunch until a `list_pods` check confirms no pod carries `OFFRIG_PLAN` for the plan
    (or adopting a live matching pod through the normal claim path).
  - Duplicate-pod elimination retries failed deletes with exponential backoff, skips any
    pod ID held by an open plan during `sweep_unresolved_duplicates`, surfaces unresolved
    duplicate deletes in `offrig_status` so the watchdog sweep can finish terminating them,
    and retries transient non-conflict `attach_pod` errors instead of deleting legitimate pods.
  - `offrig_launch` probes the lane before creating a pod and reuses only `RUNNING`,
    `PROVISIONING`, or `STARTING` pods belonging to the plan; `EXITED` or stopped pods are
    terminated and journalled instead of reused.
  - Every planned pod launch (model and job profiles) wires a background self-stop timer
    at `deadline + 120s` (`SELF_STOP_MARGIN_SECS`) using RunPod's preinstalled `runpodctl`
    with the container's injected `RUNPOD_POD_ID` and pod-scoped `RUNPOD_API_KEY` (no
    studio/host API key is placed on the pod), writes `offrig self-stop: armed fire_at=<n>`
    or `offrig self-stop: UNAVAILABLE (<missing>)` to `/workspace/offrig/self-stop.status`
    and `bootstrap.log`, and reads that status over SSH into `offrig_job` and
    `offrig_status` (warning loudly both on `UNAVAILABLE` and when status cannot be read,
    recorded as `self-stop status unknown`).
  - Watchdog startup without `RUNPOD_API_KEY` now exits non-zero and records the failure
    in the project store so `offrig_status`, `offrig_job`, and the desktop app surface the
    unguarded plan loudly (instructing to shut down held pods), and `offrig_launch` refuses
    to start a paid pod when the key is missing or the watchdog cannot start.
- Dependency lockfile bump (`Cargo.lock`): `url` 2.5.8 -> 2.5.9 (with `form_urlencoded` 1.2.2 -> 1.2.3) for RUSTSEC-2026-0592, and `cookie` -> 0.18.3 for RUSTSEC-2026-0594.

## [1.3.0] - 2026-11-05

### Added

- **`offrig verify calibrate --jobs <N>` (1 to 8, default 1).** Keeps up to N claims in
  flight at once against one local Ollama server while keeping all stateful bookkeeping on
  a single coordinator thread:
  - One coordinator thread dispatches claims to N worker threads that run only the model
    calls (`verify_policy`, including any structured-schema retry). `store.save_verdict`,
    `verdicts.jsonl`, `thinking.jsonl`, `attempts.json`, `TokenEstimator::observe`, the
    `transport_run` and `overflow_run` breakers, `answered` and `done`, and progress lines
    stay on the coordinator.
  - Completed claims are buffered and committed strictly in file order. When a breaker
    trips, the coordinator stops dispatching, lets in-flight claims finish, commits any
    that form a contiguous prefix in file order, and leaves later finished claims
    unrecorded so `--resume` asks them again.
  - Each in-flight claim captures its own thinking rows (`ClaimThinking`) and writes them
    when that claim is committed, so thinking rows never interleave across claims.
  - With `--structured auto` not yet settled, the first pending claim runs alone before
    workers fan out.
  - Each session records `started_at`, `ended_at`, `elapsed_seconds` and `jobs` in
    `manifest.json` (`sessions`, optional on older runs). When any session ran with
    `jobs > 1`, the report prices GPU time from the sum of session elapsed wall seconds
    and shows `jobs` per session, elapsed wall time and items/hr; runs that only ever used
    `jobs = 1` keep the existing per-claim `wall_seconds` sum and report layout
    byte-identically.
  - `jobs` is not part of `Settings::record` or `OPTIONAL_SETTINGS` (provisional until the
    5090 concurrency measurement runs), so `--resume` can change `--jobs` and existing
    manifests resume unchanged.
  - At `jobs > 1`, `note_offload` adds `note: server parallel slots multiply KV memory;
    check OLLAMA_NUM_PARALLEL`.

### Security

- **`cargo-deny` advisories cleared.** `rustls-webpki` moves 0.103.15 -> 0.103.16 and `webpki-roots` 1.0.9 -> 1.0.10 in `Cargo.lock`; together these updates clear RUSTSEC-2026-0381 and RUSTSEC-2026-0382. RUSTSEC-2026-0370, 0371 and 0372 (unmaintained crates merged into `zbus`, reached only through the GUI's `eframe` -> `accesskit_unix` -> `zbus` chain, with no patched release reachable) are listed in `deny.toml` with a reason, and mirrored in `osv-scanner.toml`.
- **`tokio` moves 1.53.1 -> 1.54.1** in `Cargo.lock`, which clears RUSTSEC-2026-0386 (`AsyncFd` constructors and I/O safety). `cargo deny check advisories` passes.

## [1.2.0] - 2026-10-15

### Changed

- **The project index embeds with EmbeddingGemma 2.** The default model is now
  `embeddinggemma-2:f32`: Google DeepMind's `google/embeddinggemma-2` at revision
  `914f7f8`, an open model under Apache-2.0 with no gate, text only, float32, on the CPU.
  It replaces nomic-embed-text. On a pre-registered benchmark of 93 studio queries over an
  11,525-chunk index it scored dense nDCG@10 +0.112 over nomic-embed-text, with a one-sided
  95% lower bound of +0.065 (code +0.174, prose +0.041). The 256-dimension cut lost 0.043,
  so vectors stay at 768. The record is in the rnd library, `experiments/embeddinggemma-2/`.
- Documents are sent with `title: none | text: ` and queries with
  `task: search result | query: `. The code-retrieval prefix scored no better on code
  queries (−0.008), so one query prefix serves every kind.

### Added

- **`tools/embed-serve`, the CPU embed server.** Ollama on Windows can't run EmbeddingGemma 2,
  so this small loopback server answers the part of Ollama's API that offrig's embed client
  uses, on the same default `embed_url` (`http://127.0.0.1:11490`).
  - It serves one name and answers 404 for any other, so no store can silently mix models.
  - It refuses to start when torch can see CUDA, and `/api/ps` reports `size_vram: 0`.
  - It encodes in sub-batches of 8.
  - It's built for a shared machine, after an outside review:
    - every thread pool (torch, OpenMP, MKL, OpenBLAS, the tokenizers) is capped before torch loads, by default to a quarter of the logical cores and at most 6 (`--threads`);
    - it runs at below-normal priority, single-threaded, one request at a time;
    - it bounds each request: 4 MiB, 256 texts, 12,000 characters a text, 2,048 tokens;
    - it refuses browser requests, non-loopback hosts, chunked or non-JSON bodies and a bad `Content-Length`.
  - Measured on a Core Ultra 9 285K with 6 threads on 6 efficiency cores: a 201-chunk rebuild took 163 s, the server used about 20% of the machine (never more than 22%), and peaked at 2.8 GiB. Its vectors match the benchmark's (cosine at least 0.9999999).
  - Python 3.12. `requirements.txt` pins every package exactly, with torch's CPU build.
  - Its tests use a stub encoder and run in CI's new `embed-serve` job, gated at 90% line
    coverage.
- Atlas: `tools/embed-serve` is its own part.

### Upgrading: what a nomic-indexed store does

A project index built with nomic-embed-text keeps its vectors, and nothing mixes them with
the new model's:
- **`offrig index`** is refused: "the project index was built with nomic-embed-text, not
  embeddinggemma-2:f32; run `offrig index --rebuild`". It writes nothing.
- **Hybrid search**, the default once an index exists, embeds the query with the index's
  own model. The new server doesn't serve that model, so the search is refused, never
  downgraded. The refusal names `offrig index --rebuild` and `mode=keyword`.
- **The side-car's background embed** leaves new records keyword-only until the rebuild.

Re-embed each such project once, with embed-serve running:
`offrig index --rebuild --project <dir>`. Chunks are kept, and only vectors are replaced. A
project with no vectors yet needs nothing.

The refusal and start-line messages name embed-serve for the default model, and a CPU-only
Ollama for a model chosen with `--model`.

## [1.1.3] - 2026-10-15

### Fixed

- **The embed server cannot take the GPU without offrig refusing.** On Ollama 0.40 a server started with only `CUDA_VISIBLE_DEVICES=-1` still reaches an NVIDIA card through Vulkan, so the documented start line could load the embedding model onto it. The start line in the refusal message, the handbook and the design doc now also sets `GGML_VK_VISIBLE_DEVICES=-1 OLLAMA_VULKAN=0 OLLAMA_IGPU_ENABLE=0`. After each embedding call offrig reads the embed server's `/api/ps`; if the model sits in GPU memory it refuses, shows the start line and writes nothing. A server that does not answer `/api/ps` is not blocked.

## [1.1.2] - 2026-10-14

- Build fake credentials at runtime in `trace.rs` unit tests so secret scanners do not flag test fixtures.

## [1.1.1] - 2026-10-12

- **A release binary contains no test switch.** CI builds `offrig`, `offrig-mcp`
  and `offrig-app` with `--release` and fails if any of them contains
  `OFFRIG_TEST_`. Those names, including the one that skips the watchdog, are
  test-only and compiled out of release builds. The handbook's Configuration
  page names the environment variables a person sets, and says `OFFRIG_TEST_*`
  exist only in debug builds. The README carries the M8ven score badge.

- **Every side-car tool sets all four behaviour hints.** `readOnlyHint`,
  `destructiveHint`, `idempotentHint` and `openWorldHint` are explicit booleans
  on each of the 15 tools, matching what that handler does. `offrig_status` is
  not read-only: it may record a journal outcome the store already knows.
  `offrig_handoffs` is destructive because `action=output` overwrites a file.
  `offrig_launch` stays idempotent (a second call returns the same job and
  never a second pod). `offrig_run` is destructive because the runner shuts the
  pod down unless `keep_pod`, and it is not idempotent once that runner has
  finished. `offrig_complete` can replace the file it writes, and a second call
  spends again. A tool that omits a hint fails CI, and the values are pinned.
  The README and the handbook list `offrig_complete` with the other tools.

- **A project's `.offrig/` ignores itself.** When offrig creates that directory,
  and when it next opens one that is already there without the file, it writes
  `.offrig/.gitignore` containing `*`. An existing `.offrig/.gitignore` is left
  byte-for-byte. The project's own `.gitignore` is not changed. Opening another
  project's store read-only still writes nothing.

- **`cuda_runtime` on a profile: software built for a newer CUDA than any listed host.**
  A profile names `cuda_runtime = "13.4"` for a PyTorch cu134 wheel. The host floor is
  the oldest listed version of that major (`13.4`, `13.2` and `13.1` all floor at
  `13.0`), and that floor is sent as `gpu.minCudaVersion`, the same way every other
  floor is. It is the newest of `min_cuda`, the job image's floor, and the runtime's,
  so a 12.8 image floor never puts a 13.4 build on a 12.8 host. A major with no listed
  host (`14.x` today) is refused when the config loads. `cuda_versions` together with
  `cuda_runtime` is refused unless every pinned version is that same major and at or
  above the floor: `13.4` with `["13.0"]` is accepted and sent as
  `gpu.allowedCudaVersions` (no floor beside it); `13.4` with `["12.8"]` is refused,
  and the message names both values. A pin beside `min_cuda`, including a job image's
  floor, stays refused. The plan reply carries `cuda_runtime` and a `cuda_note`
  whenever the runtime differs from that floor (`13.2` on `13.0`, and `12.8` on
  `12.0`, included). A runtime that is its own floor (`13.0`, `11.8`) has no note.
  Prebuilt kernels work; JIT of newer PTX, and features that need a newer driver, do
  not. Prove the env on the pod before trusting a run.

## [1.1.0] - 2026-10-11

Everything below shipped after 1.0.0. The bold items that had been listed under
Unreleased are grouped here. Where an earlier note and a later one described the same
create field, this section states the behavior this version actually has.

### New

- **A recipe engine is ready only when it can answer.** After `/health` returns 200,
  offrig sends one chat completion (`max_tokens` 1, `temperature` 0) and waits up to
  30 seconds. The step is `ready` only when that reply has a choice. `/v1/models`
  answering is not readiness. If the completion fails or times out, offrig tries once
  more after 15 seconds. A second failure is the step `engine_unresponsive`, with the
  error and the engine log on the job. The job stays `running` and the plan stays
  committed. The next action is exactly `the engine is not answering completions: shut
  the pod down, or wait if it is still warming up`. That report does not shut the pod
  down, on the side-car, the CLI, or the app. A slow first request on a large engine
  (graph capture, JIT) is not a reason to throw away the download and the load. The
  plan's own deadline still bounds the cost. An engine process that has already exited
  is not this report: on the side-car the launch fails and the compensator deletes the
  pod.
- **A hung engine is reported and left running.** The hang clock starts when a poll
  counts `Application startup complete` in the whole engine log (`grep -c` on the same
  ssh read as the tail). A chatty engine can push that line out of the last 40 lines;
  the count still starts the clock. If `/health` then stays down for 3 minutes, the
  step is `engine_hung`. The job includes those last 40 log lines, the seconds since
  the count was first seen, and the next action `shut the pod down: the engine finished
  startup but never became healthy`. offrig does not shut the pod down for this. That
  stays with the person, as with a GPU-count mismatch. The plan's own deadline still
  applies. A GPU-count warning is not prefixed onto this next action, or onto
  `engine_unresponsive`, so the sentence stays exact.
- **A profile can pin exact host CUDA versions.** `cuda_versions`, for example
  `["13.0"]`, is sent as `gpu.allowedCudaVersions` and not together with a floor.
  Setting it with `min_cuda`, including a job image's own floor, is refused: the two
  together are ambiguous. An empty list is refused. A version offrig does not know is
  refused. `"13.1"` does not satisfy a pin of `["13.0"]`. `offrig_plan` reports the
  list. The accepted versions, newest first, are 13.2, 13.1, 13.0, then 12.9 down to
  11.8. 13.2 and 13.1 are ahead of RunPod's documented v1 enum (read 2026-10-11, which
  stops at 13.0). They are listed because a writer pod on 2026-10-11 was placed on a
  CUDA 13.2 host. A floor still sends only `gpu.minCudaVersion`. The built-in profiles
  are not given a `cuda_versions` pin.
- **A pod says how many GPUs it has.** `offrig_status` (each pod) and `offrig_job` report
  `gpu_count` and `gpus` (`2x <type>`) from the RunPod pod record, and the plan's
  `planned_gpu_count` beside them. `gpu_mismatch` is true when the record or the
  `nvidia-smi` measurement differs from the plan, and `gpu_mismatch_source` says
  `record`, `measured`, or `both`. `next_action` names that source and starts with a
  warning. Nothing is shut down for it. A record that omits the count, before anything
  is measured, leaves `gpu_mismatch` null and warns that the count cannot be checked
  until `offrig_job` measures it. Once ssh is up, `offrig_job` adds `measured_gpu_count`
  from the `nvidia-smi` it already runs; a reading that lists no cards is `0`.
- **`offrig_job` reports `progress.pod_status`.** While a pod boots, that field is the
  raw v2 status (`PROVISIONING`, `STARTING`, `RUNNING`, and the rest).
- **The verifier can think before it accepts.** `verify calibrate --think-policy` sets the
  thinking level per check type, and a type can escalate: `escalate:off>on` asks with
  thinking off first. An `unsupported` answer stands after one call. A `supported`, a
  `cannot_tell`, or a first reply that was cut off or broke its schema is asked again
  with thinking on, and that second answer stands. If the second call is cut off, breaks
  its schema, or (with `--loop-stop`) loops, the claim becomes a `cannot_tell` for a
  person with the reason `think_fallback:<why>`, never the first call's `supported`.
  Server, network, and `context_overflow` errors from either call are passed on
  unchanged. `--think-policy grounded=off,reasoning=escalate:off>on` sets types
  separately; a type not listed uses `--think`. `--think-num-predict` gives the second
  call its own reply limit, and the run's window is sized for the larger one. Each
  escalated verdict pins the policy, carries an `escalation` record, and sums both
  calls' timing. The report adds the escalation rate and fallback count per type. A
  plain `--think` run is unchanged, byte for byte, and a resume under another policy is
  refused.
- **The verifier sizes its own context window, and never lets it overflow silently.**
  `--num-ctx` now defaults to `auto`. `verify calibrate` measures the longest prompts in
  the claim set (a handful of one-token calls), takes the larger of the measured and
  estimated length, and picks one window for the whole run: the prompt plus the full
  reply budget (`num_predict`) plus a margin, capped at the model's own maximum. If even
  that cannot fit, it refuses before any scored call, naming the claim. Every request
  tells Ollama never to shift or trim the context (`shift: false`, `truncate: false`).
  A reply that would run past the window becomes a clean `context_overflow`: it is not
  charged to the model, and the run stays `incomplete` with a hint to rerun with a
  larger window. A resume reuses the window the run chose. A model that does not fit
  fully on the GPU at that window is reported as offloaded. The chosen window, how it
  was chosen, and the longest prompt are recorded in the run's manifest. A fixed
  `--num-ctx <n>` still works as before.
- **`offrig verify calibrate` measures a local model as a verifier** before it can become
  the default. It runs gold claims (JSONL) through offrig's own verifier prompt, one
  claim per call, with each claim's own evidence (oracle mode, so it measures the
  verifier, not retrieval), and scores the result against the default rule per check
  type: the upper bound of the false-accept rate under 10%, abstaining on at most 20%
  of claims, balanced accuracy on decided claims of at least 0.80, and at least 100
  false claims per type. Gold `cannot_tell` claims count as false accepts when a model
  calls them supported. Every outcome goes to `verdicts.jsonl` and the store, marked
  untrusted. A reply the model breaks (bad verdict, cut off, or timing out twice on the
  same claim) is counted as unusable and counts against the model. A connection problem
  or a single timeout is not recorded at all: `--resume` retries it, and until every
  claim has an answer the result is `incomplete`, never a pass or fail. Runs resume
  only with the same model, digest, settings, and gold files, and can be rescored from
  their directory (`--report-only`). Local only: a loopback Ollama, and model names
  containing "cloud" are refused. The report breaks results down by origin, by whether
  the context's comments state the behaviour, and gives cost per claim (GPU dollars per
  hour times wall time; boot and model download are not included).
- **`verify calibrate --keep-thinking`** writes each claim's thinking text to
  `thinking.jsonl` in the run directory, every reply included (a truncated one too). It
  is a diagnosis aid: never scored, stored, or part of the resume identity. It is
  untrusted model output that can echo the evidence. It is only ever written to the run
  directory, under its own name so a results copy can skip it, and it should be scanned
  before it goes anywhere public.
- **The verifier's verdict contract (schema v6).** The verifier sees the claim and the
  evidence, never how the claim was made. It replies with its reasoning first, then
  `supported`, `unsupported`, or `cannot_tell`, a quote, and the passage the quote came
  from. A `supported` verdict stands only if its quote is at least 12 characters and
  appears word for word in one evidence passage (whitespace and curly quotes are
  normalised). Otherwise it becomes `cannot_tell` with the reason `quote_not_found`. An
  `unsupported` verdict may give no quote, but a quote it gives must be found. A reply
  that breaks the schema is retried once, then reported as a `bad_verdict` error, never
  as a verdict. A reply cut off at the output limit is a `truncated` error. Every
  verdict is stored in an append-only `verdicts` table, always marked untrusted, with
  what produced it. Calibration metrics for choosing the default model use a Wilson 95%
  interval on the false-accept rate, the abstain rate, and the balanced accuracy on
  decided claims. Chat with Ollama uses its native `/api/chat`, which takes a
  JSON-schema `format`, a `think` level, and pinned sampling settings. The v5 to v6
  migration is forward-only, so an older offrig refuses a v6 database.
- **A project index with hybrid search (schema v5).** `offrig index <paths...>` chunks
  documents, code, and logs into the project database. `--status` and `--rebuild` report
  and rebuild it. Memory records are indexed too. `offrig_memory_search` gains `mode`
  (`keyword` or `hybrid`): hybrid fuses BM25 and cosine rankings by reciprocal rank
  fusion and is the default once the project has an index. Handoff prompts use it as
  well. Vectors are int8 BLOBs scanned in process; no SQLite extension. A superseded or
  withdrawn record leaves the index. The v4 to v5 migration is forward-only and indexes
  the active records. Embeddings come from a dedicated CPU-only Ollama (`embed_url`,
  default `http://127.0.0.1:11490`, or `OFFRIG_EMBED_URL`), never the shared Ollama on
  11434 and never a GPU. A port that collides with another offrig port is refused. A
  missing model or server is an error with the command that fixes it, and a different
  model or dimension needs `offrig index --rebuild`. nomic-embed-text gets the
  `search_document: ` and `search_query: ` prefixes it was trained with.
- **Caps add up across projects.** `offrig budget --show` prints an `account` line per
  provider: the caps across every known project, what they have committed and still
  unspent, beside the provider's balance, with a warning when the projects together
  promise more than the account holds. Before a pod or an OpenRouter completion is
  committed, offrig checks that it, plus everything already committed in this and every
  other project, fits in the live balance, and refuses if not. If the balance cannot be
  read, the commit goes ahead under the project's caps with a note. A provider with no
  cap shows `(not set)` instead of `(overall cap)`. `--provider` without a provider and
  an amount says what it needs. `offrig budget --show --json` prints the whole view as
  one versioned object. Two projects committing at once are checked one after the other,
  and a project whose records cannot be read stops the check instead of being skipped.
  Pods started by hand with `offrig up` or the app are not counted against caps;
  `offrig budget`, its JSON (`uncounted`), and `offrig up` itself say so. `offrig_status`
  now names the project by its folder, and its notes use short codes instead of error
  text.
- **A cap per provider.** RunPod and OpenRouter hold separate money, so each now has its
  own cap: `offrig budget --provider runpod <usd>` and `--provider openrouter <usd>`. A
  pod is checked against the RunPod cap, an OpenRouter completion against the OpenRouter
  cap, and both against the overall ceiling when one is set. `offrig budget --show` and
  `offrig_status` print each cap with its committed, spent, and remaining, beside the
  balance the provider itself reports, and warn when a cap is above what the account
  holds. A project with one cap behaves as before: that cap is the overall ceiling and
  each provider's starting cap. `--clear-overall` drops the ceiling once both provider
  caps are set. Only a person sets caps.
- **`offrig_complete`, an OpenRouter lane under the budget.** One chat completion against
  OpenRouter, approved for one job: Kimi-K3 (`moonshotai/kimi-k3`) piano arrangements for
  the ai-jam-sessions project. Both the model and the project are allow-listed in code;
  any other model or project is refused, and widening either takes a pull request.
  Before the call, the worst case is priced from the dearest provider, and the request
  caps the provider price at that rate. It is committed against the project's budget in
  the same ledger as pods, and refused (`budget_exceeded`) when it exceeds what is left.
  After the call, OpenRouter's real charge (`usage.cost`) is recorded and the commitment
  released. A charge above the worst case is recorded as charged, with a warning. If the
  stream fails, the charge is looked up by generation id and recorded. A charge that
  cannot be read yet stays committed until a later call settles it. The answer goes to a
  project file, and its inputs must be project files. The key (`OPENROUTER_API_KEY`) is
  never written anywhere. There is no fallback to any other service.
- **Schema v4.** The ledger holds completions as well as plans, and is rebuilt in a
  transaction with every row kept. An older side-car refuses a v4 store ("Update
  offrig") and reads a v4 sibling as unreadable, so every side-car is updated together.
  `offrig_status` lists held and recent completions.
- **A Hugging Face token on job pods.** A job profile can name a RunPod secret with
  `hf_token_secret`, as a recipe already could. RunPod substitutes it at start, and the
  bootstrap writes it to a root-only file. Job commands get `HF_TOKEN_PATH`, because an
  ssh session does not inherit the pod's environment. The token never enters the spec, a
  command line, or a log.
- **A debug build can force an unplaceable GPU first.** `OFFRIG_UNPLACEABLE_GPU` (debug
  builds only, off unless set) is tried before the plan's list, even above the price
  cap, so a live test can see the 400 fallback. A release build ignores it.

### Changed

- **RunPod REST v2.** Pod and network-volume calls use `https://api.runpod.io/v2`. A
  create sends one nested request per GPU type. v2 does not fall back, so offrig tries
  the plan's GPU list itself, in that list's order, and never past the plan's price. A
  400 tries the next type. A 422, a 401, or a 402 stops. Every attempt is logged.
  `startSsh` is set, so RunPod still injects `PUBLIC_KEY` for the bootstrap. Direct SSH
  is read from `ssh.direct`. The proxy is not used: it cannot forward ports. Stop is
  `POST /pods/{id}/action` with `{"action":"stop"}`. There is no reset. Terminate is
  still `DELETE /pods/{id}`. Network volumes use `/network-volumes` and send
  `dataCenter`. Spot (`interruptible`) and the host-quality filters
  (`minDownloadMbps`, `minDiskBandwidthMBps`) are not in the v2 create schema and are
  not rebuilt. `supportPublicIp` is gone; publishing `22/tcp` is what makes direct SSH
  appear.
- **The CUDA floor is `gpu.minCudaVersion`.** It is the plan's floor (`major.minor`),
  compared as a version, so a host newer than the copied list still qualifies. A floor
  does not send `allowedCudaVersions`. The exact pin in New is the only create that
  sends that list, and it is never sent together with a floor.
- **Prices and stock come from the v2 catalog.**
  `GET /catalog/gpus?include=AVAILABILITY&product=POD` replaces the GraphQL price
  query. The listed secure-cloud price is per GPU and is multiplied by the GPU count.
  Stock is `NONE`, `LOW`, `MEDIUM`, or `HIGH`, and a pinned data center uses that
  center's own level. `NONE`, a max count below the request, or a data center that does
  not list the type, is not free. The public pricing page is not used.
- **The catalog's CUDA list wins at plan time.** Each GPU type's `cudaVersions` is what
  a plan checks against the floor. A version marked unavailable does not count, and a
  version newer than the copied list does. `CUDA_VERSIONS` is only the fallback when
  the catalog omits that list, and it is still what config validation accepts.
- **The account balance stays on GraphQL until early 2027.** The v2 spec read on
  2026-10-08 has no balance field. Billing history is spend, not the balance. Listing
  data centers stays on GraphQL too; nothing in the CLI, the app, or the side-car calls
  it. GraphQL retires in early 2027.
- **`offrig budget` opens a menu in a terminal.** With no amount, it shows the budget
  and any running plans, then offers to set a new cap (confirmed first) or stop new
  spending. `--show` prints the budget, and so does any run where stdout is not a
  terminal. The cap can never be set below spent plus committed, from the menu or from
  `offrig budget <usd>`. Stopping new spending sets it to exactly that, so a running
  training job keeps its allocation and runs to its deadline.

### Fixed

- **A 429 on create is retried.** `POST /pods` waits for `Retry-After` and tries the
  same GPU type again, up to 3 times and not past the plan deadline. The first 429 does
  not fail the launch, and it does not move on to the next GPU type.
- **A failed live price check is reported.** The plan's GPU list is already
  price-filtered. If the live lookup fails, that second check is skipped, a warning is
  logged, and every listed type is still tried.
- **A placement failure names every GPU type.** The error lists each type with the
  reason RunPod returned. A 400 is not assumed to mean only "no capacity".
- **A broken pod is terminated during the launch.** v2 `status` is the pod's actual
  state. `PROVISIONING` and `STARTING` are progress. `ERROR`, and `EXITED` while the
  launch is waiting, fail the launch and terminate the pod immediately, so it does not
  bill until the ready timeout.
- **Quote rule 2.** A verdict's quote now matches the evidence with each line's leading
  diff and comment markers removed, as well as written. A model quoting the prose of a
  `///` comment across its line wraps was being downgraded to `cannot_tell` for a quote
  that is in the evidence. A quote under 12 characters counts when it is a whole
  evidence line (`return v`), so short lines of code can be quoted. Paraphrase and
  elision still do not match. Every verdict pins the rule it was judged by
  (`quote_rule`), calibration settings record it, and a calibration run never resumes
  across rules.
- **Failed calls and Wilson edges in calibration.** A server error (HTTP 5xx) or a
  dropped reply on the same claim twice is recorded as unusable (`server_error`) and
  counts against the model, like a repeated timeout. A single one is still retried, and
  a repeat counts only if the server still answers a claim it answered before, so a
  server that is down or out of memory is never charged to the model. Wilson intervals
  have exact edges: no events gives a lower bound of exactly 0, and every claim an
  upper bound of exactly 1. `verify calibrate --help` describes failed calls the way
  the command treats them.

## [1.0.0] - 2026-10-07

The first release. offrig has run real work since 2026-10-02, and since 2026-10-07 two
projects have used it at once, each in its own lane: training runs on `job` pods and
singing renders on `jam` pods. This release adds downloadable Windows binaries, structured
errors and exit codes, and a handbook. Everything below the next list was built before the
first release and ships in it.

- **Windows release binaries.** Each version tag builds `offrig.exe`, `offrig-mcp.exe` and
  `offrig-app.exe` in CI into `offrig-<version>-windows-x64.zip`, with `SHA256SUMS`. The
  workflow stages a draft release and never publishes it; a person checks the draft first.
  Windows only, because offrig relies on Windows' OpenSSH, `%APPDATA%` and Zed's paths.
- **Side-car errors carry a code.** Every tool failure, including bad arguments and an
  unknown tool, returns `ok:false`, a stable `code`, the `error` text, a `next_action` and
  `retryable`. `error` and `next_action` are unchanged, so existing callers keep working.
  Budget refusals have their own code, `budget_exceeded`.
- **CLI exit codes:** `0` success, `1` something to fix on your side, `2` a runtime
  failure. Bad arguments now exit `1` instead of clap's `2`.
- **CLI log levels:** `-q` (errors and a command's own results only), `-v` (each RunPod
  call and its timing, on stderr) and `--debug` (failed response bodies and full error
  chains). The API key and any `Bearer` token are redacted at every level, and a panic
  prints one line unless `--debug` is set.
- **`offrig-mcp --help` and `--version`** answer instead of starting to serve stdio.
- **The app has its icon,** in the window and on the `.exe`.
- **`scripts/verify.sh` and `scripts/verify.ps1`** run the format check, clippy, the tests
  and a smoke run of each binary in one command.
- **Every project can see the others' pods.** `offrig_status` lists each other offrig
  pod with its lane, project, GPU, price and status, and the open plan behind it: plan id,
  note, deadline and committed worst case. The other project's store is read strictly
  read-only, leaving no files behind. Pods offrig did not create are only counted and
  named. Pods carry `OFFRIG_LANE`, and on side-car launches `OFFRIG_PLAN` and
  `OFFRIG_DEADLINE`, as environment variables visible in RunPod's console.
- **A failed launch says what it cost.** `offrig_job` gives the failure's `code`,
  `retryable`, and whether a pod was rented and billed. The new code `pod_not_ready` means a
  pod was rented but never became ready, and was terminated; `no_capacity` means nothing was
  rented. `rented` is filled as soon as the pod exists. A `job_id` that is really a plan id
  gets a message naming the right call.
- **Turning auto-stop off now survives a restart.** It used to be saved as a missing key,
  which reloads as the 30-minute default. It is now saved as `auto_stop_idle_minutes =
  "off"`; numbers, including `0`, are still minutes.
- **Coverage of at least 90% of lines, enforced.** The tests grew from about 250 to more
  than 450 and cover 94% of lines. CI fails below 90% (`cargo llvm-cov --fail-under-lines
  90`), and `codecov.yml` sets 90% targets for the project and for each change.
- **CI** adds an OSV scan of `Cargo.lock`, and uploads coverage to Codecov over OIDC.
- **A handbook and landing page** at https://mcp-tool-shop-org.github.io/offrig/.

- Launch follow-ups from the first real runs of the hardware-limits build (issue #15).
  - A narrowed plan waits for capacity instead of failing. `offrig_plan` takes
    `wait_minutes` (stored with the plan, shown in the reply; `0` fails at once), else the
    profile's `wait_for_gpu_minutes`, and the `job` profile now defaults to 20 minutes.
    Nothing is rented while waiting; the wait is cut to the plan's remaining time less a
    five-minute reserve, so it stays inside the plan's deadline and adds nothing to its
    worst case. Each retry is reported: `offrig_job` shows `progress.capacity_wait` and a
    step naming the check. The `no capacity` error now says how to set a wait.
  - `offrig_job` derives the step of a booting pod from the pod's state on each call (what
    RunPod reports, and whether sshd answers on the published port), instead of reading the
    launch thread's last event, which could be minutes stale on a slow host. The thread's
    own last step is kept beside it as `progress.launch_step`.
  - The host's CUDA version is measured: after ssh is up the launch runs `nvidia-smi` once
    through the lane, reads `CUDA Version: 12.8` or the newer `CUDA UMD Version: 13.4`, and
    fills `rented.cuda_version` (`rented.cuda_source` says `nvidia-smi`). A host below the
    plan's floor keeps the loud `warnings` entry; nothing is terminated. If `nvidia-smi`
    gives nothing, `rented.notes` says the floor is unchecked.

- Job-tool gaps from real runs (issue #12).
  - `offrig_get` creates missing local parent folders instead of refusing with "is not a
    directory", as `offrig_put` already does on the pod side. A path that exists but is a
    file is still refused.
  - `offrig_exec action=run` runs a short command synchronously with a timeout (default
    30 s, at most 120 s) and returns `stdout`, `stderr`, `exit_code` and `timed_out`. The
    command is sent as base64 and run under `timeout` with stdin closed; output is capped
    at 64 KB per stream. `name` is now optional (only start, status and stop need it).
  - `offrig_exec action=status` collapses carriage-return progress lines in its log tail to
    their last frame, and takes `save_log` to copy the job's whole log to a local file.

- Lane names in the plan, stale ssh blocks, and a container disk size (issue #6 and a new
  need from a slow-`/workspace` host).
  - `offrig_plan` shows the lane's `ssh_alias` and the `pod_name` its launch will create
    (for example `offrig-ai-jam-sessions` and `offrig-ai-jam-sessions-jam`), so a session
    can confirm its lane before launching without reading `lanes.toml`. `offrig_status`
    shows `ssh_alias` on each open plan too.
  - `offrig_shutdown` removes the lane's own `~/.ssh/config` block once the pod is gone, but
    only when the block's label names that plan's pod. Another lane's block, and a block
    already rewritten for a newer pod, are never touched. A launch that fails and terminates
    its pod does the same. The reply reports `ssh_block_removed`. A pod ended by the
    watchdog at its deadline still leaves its block, as before; the next launch rewrites it.
  - `offrig_plan` takes `container_disk_gb` (1 to 2000), overriding the profile's
    `container_disk_gb` for that plan. The plan stores it and the launch sends it as
    `containerDiskInGb`; the reply and `offrig_status` show the size in force. The disk is not
    priced into the worst case (offrig prices GPU time only).

- Hardware limits on a plan (issues #9 and #10). A plan could land on a fallback card the
  work could not use: a `job` plan rented an A100 host on a CUDA 12.8 driver, and the job's
  CUDA 13 PyTorch failed after setup. Worst-case pricing also always used the profile's top
  price ($3.49/hr), so a 3.5 h pod expecting a $2.09 card committed $12.22 instead of $7.32.
  - Profiles gain `min_cuda` (oldest host CUDA; the pod create sends every version at or
    above it as `allowedCudaVersions`, and a job profile uses the newer of this and its
    image's floor) and `min_vram_gb` (least total VRAM; smaller offers are never chosen).
    Both default to unset, so existing `config.toml` files load unchanged. The `job` profile
    now sets `min_cuda = "13.0"`.
  - `offrig_plan` takes `max_price_hr` (total $/hr; dearer offers are left out and the worst
    case is `max_hours x min(max_price_hr, dearest listed price left)`) and `no_fallback`
    (only the profile's first GPU family; the two RTX PRO 6000 Blackwell editions count as
    one). A plan with nothing left is refused with the reason for each dropped GPU. The reply
    lists the GPUs that were left out.
  - The plan stores its GPU list, price and CUDA floor, and `offrig_launch` now rents only
    from them. Before this the launch built the pod from the profile's full list and ignored
    what the plan priced.
  - `offrig_job` (and the launch result) report the GPU type and, when the pod API reports
    it, the host CUDA version rented. A host older than the plan's floor, a GPU outside the
    plan's list or a price above the plan's produces a `warnings` entry and a `WARNING`
    `next_action`; nothing is terminated automatically. `offrig_status` shows each open
    plan's GPU list, price and CUDA floor, and each pod's GPU.
  - Unverified: whether the pod API reports the host's CUDA version, and under what field
    name. offrig reads `machine.cudaVersion` if present and says so in `rented.notes` when it
    is not, rather than treating a missing report as a pass.

- A per-project default side-car port (issue #11). The shell driver's default port, `11439`,
  was shared by every project on the machine, so another script taking it silently took a
  running side-car down. A lane now has a side-car port derived from its slot the same way
  its tunnel port is: `11700` + slot (`11700` to `11763`), a range above every lane tunnel
  and runner port (`11500` to `11627`), the plain lane and the local Ollama. Nothing is
  stored in `lanes.toml`; existing registries work unchanged.
  - `offrig-mcp --sidecar-port --project <dir>` prints the project's port (allocating its
    lane if it has none), or `OFFRIG_SIDECAR_PORT` when set. That value is refused when it is
    not a port, is below 1024, or is `11434`, `11435`, `11436` or inside the lane tunnel range.
  - `--check` also exits 1 when the port is held, naming the port and, if an offrig side-car
    answers there, the project it reports. The probe is a request the driver refuses before
    calling any tool, so a running side-car is not touched.
  - `offrig_status` reports the lane's `sidecar_port`.
  - Not in this repository: the HTTP driver itself (`serve`) lives outside it, so it still
    has to read the port from `--sidecar-port` and log why it loses a port. See the pull
    request.

- One lane, one live plan (issue #7). A lane has one SSH alias, so a second pod in it
  re-pointed the alias and sent the first plan's `offrig_put`, `offrig_exec` and
  `offrig_get` to the wrong pod. `offrig_launch` now refuses while the lane has an open
  plan or any live pod it owns (`lane <tag> has a live pod <name> (plan <id>); shut it down
  first`), checked again under the store lock at the commit so two launches cannot both
  pass. `offrig up` and the app (plain lane) refuse a pod of another profile in the lane
  the same way; the same profile's pod is still reused.
- `offrig_put`, `offrig_exec` and `offrig_get` take an optional `plan_id` instead of
  silently using the first open job plan. With several open job plans and no `plan_id` they
  refuse and list the plans (id, profile, pod name). With a `plan_id` they act only on that
  plan's pod, after checking its name is the one the plan owns, which a lane's other pod
  fails. One open job plan and no `plan_id` works as before.
- `offrig_status` lists each open plan with its lane and pod name beside the project, and
  every job-tool reply (and `offrig_job`) states the `project` and `plan_id` it acted on.
  A model turn (`offrig_ask`) no longer picks an open job plan's pod for its tunnel.

- Per-project lanes (issue #2): concurrent side-cars from two projects no longer collide.
  Each project gets its own SSH alias (`offrig-<tag>`), tunnel port (from `11500`, never
  `11434`, `11435` or `11436`) and pod names (`offrig-<tag>-<profile>`), recorded in
  `lanes.toml` in the config directory and allocated under a lock on the project's first
  plan. A plan records its lane; the launch check, status, shutdown, runner and ssh/tunnel
  paths use that lane and match only its pods. The tunnel's orphan reclaim kills an `ssh`
  only when its forward and alias are the lane's own, and is now testable without touching
  real processes. Shutdown refuses a pod whose name is not the plan's lane's.
- The plain lane is unchanged: the CLI, the app and Zed keep alias `offrig`, port `11435`
  and pods `offrig-<profile>`. Plans made before lanes keep running on it.
- `OFFRIG_CONFIG_DIR` points offrig at another config directory (tests and sandboxes).

## 0.1.0 (never released; the first build, part of 1.0.0)

First version, built and tested live on 2026-10-02.

- A `jam` job profile for ai-jam-sessions' singing renders (SoulX-Singer): one cheap
  24-48 GB card, A40 first, on the same pinned PyTorch image as `job`.
- Job profiles name the oldest host CUDA version their image runs on (`min_cuda`), and the
  pod is created with RunPod's `allowedCudaVersions` from it. The PyTorch image is a CUDA
  12.8 build, so `job` and `jam` land only on 12.8 hosts or newer: on an older driver the
  pod starts and torch finds no GPU, after the rent has begun.

- Job pods: a profile with a `job` rents a GPU for work that runs on it (a training run)
  instead of a model server. The pod runs a pinned PyTorch image with sshd only, no
  forwarding and no tunnel. New side-car tools `offrig_put`, `offrig_exec` (start, status,
  stop; detached on the pod) and `offrig_get`; a default `job` profile on the medium
  tier's GPUs. `offrig up` and the app refuse a job profile before renting.

- Core library: RunPod REST and GraphQL client, pod spec with a pinned Ollama image and
  an sshd bootstrap, SSH tunnel with orphan reclaim, on-pod model pulls that survive the
  client exiting, Zed settings edits through a JSONC syntax tree, guard checks, cost and
  idle tracking.
- `offrig` CLI: status, gpus, profiles, up, tunnel, pull, models, zed, zed-remove,
  guard, check, connect, down.
- `offrig-app` desktop app (egui): profiles and live prices, launch with runway check,
  pod status and cost, tunnel control, model pulls and tests, Zed wiring, guard checks,
  shutdown and close-with-pod confirmations, idle auto-stop.
- Three default tiers: small, medium, frontier.
- Refuse to launch a profile whose models already exist in the local Ollama, before any spend.
- Small profile uses qwen3:4b (qwen3:8b is in this rig's local Ollama).
- Frontier tier: 4x RTX PRO 6000 (384 GB, $8.36/hr live); medium leads with 1x RTX PRO 6000. 2x B200 was not rentable.
- Wait for GPUs: a profile can wait (frontier: 120 min) for its GPUs, checking every minute and renting nothing until they are free; `up --wait`, Ctrl+C and the app's Cancel launch.
- Side-car phase 1: `offrig-mcp` MCP server with status, offers, plan, memory search/record and handoff queue tools over a per-project SQLite store (typed records with supersession, FTS5, worst-case budget ledger, handoff state machine). Roles render from Role OS plus four game roles. `offrig budget` sets the cap (human only).
- README: status summary, the side-car and runner in the overview, both engines in the guarantee, install steps for the side-car, updated standards and compensators.
- Staging: `offrig stage <profile> --dc <id> [--yes]` puts a recipe profile's weights on a RunPod network volume with a short-lived download pod, pins the profile (pods, offers, plan prices) to the volume's data center, and makes launches run Hugging Face offline once the stage is marked complete. `--remove --yes` deletes the volume. Human-only: the volume bills monthly. Built and tested; no volume created.
- First frontier run (2026-10-03): 4x RTX PRO 6000 serving Qwen3-Coder-480B AWQ on SGLang, ready in 22 minutes, 31 handoffs drained in 20 seconds, $3.59. A concurrency sweep set `parallel` to 64 on the frontier and 32 on the one-card SGLang tiers. Fixes from the SGLang rehearsals: the `no_repeats` check, the handoff's format over the role's, Markdown-named heading feedback, and stopping a stalled revision.
- Side-car phase 3b, recipe engines: a profile's `recipe` serves with SGLang (pinned `lmsysorg/sglang:v0.5.20-cu130`, a Hugging Face model, extra arguments, optional RunPod-secret token). The frontier tier now runs Qwen3-Coder-480B AWQ on SGLang; `frontier-mini` and `frontier-mini-awq` rehearse that path on one RTX PRO 6000. The launch waits on `/health` plus the model list with download progress and fails fast with the engine log. The guard and `offrig models` read the OpenAI model list, which every engine serves.
- Side-car phase 3a, the handoff runner: `offrig_run` starts a detached process (`offrig-mcp --runner <plan>`) that works the queue on the pod model with the profile's slots plus one in flight, critical path first. Each handoff gets a draft and at most two revisions, driven only by deterministic checks that failed (heading, items, contains, absent, words). Dependency results feed dependent handoffs. Work that code cannot accept goes to a new `review` state, with `offrig_handoffs action=output` and send-back feedback. The runner shuts the pod down when the queue is dry. Store schema v3 (checks, outputs) with migration. Grounded in research recorded in docs/sidecar-design.md.
- Live side-car rehearsal on the small tier (2026-10-03, $0.08): launch, ask and shutdown against the real RunPod. Fixes from it: profiles gain `parallel` (default 4, `OLLAMA_NUM_PARALLEL`; 40 to 102 tok/s measured), `complete` defaults its reason, status points at a live session, leaked thinking is stripped from replies, `offrig_ask` reports the records it always injects.
- Side-car phase 2: `offrig_launch` (plan id only, idempotent, waits for GPUs renting nothing), `offrig_job`, `offrig_ask` (role-headed turn on the pod model, untrusted reply) and `offrig_shutdown`; handoff outcomes; a detached watchdog process that terminates the pod at the plan's deadline; store schema v2 with migration.
- Renamed from podbay before release: the name collides with Podbay Cloud and podbay.fm.
