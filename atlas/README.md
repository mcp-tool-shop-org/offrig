# offrig: how it works

Mapped at 2027-01-02 from commit bafc5cc by Atlas 1.28.0.

## What this is

Runs big models on RunPod and wires them into Zed through an SSH tunnel, so they never run on the local GPU. A Rust core library with a CLI and an egui desktop app on top. (written by a person)

7 parts, mostly Rust (105 files), Python (3), Astro (2), CSS (2), JavaScript (2), TypeScript (2), PowerShell (1) and shell (1). Work enters through 11 doors; the busiest is ci, which reaches 6 parts. It deploys a site to GitHub Pages. People run offrig-app and offrig-mcp. config_and_manifest, offrig, runpod_api and verify_and_redaction are commands built from crates/offrig-cli and fuzz (nothing ships them).

## What changed since 2026-12-29 (929c183)

- ci's push trigger now also names `site/**` and no longer names `site/package-lock.json`.
- ci now also runs crates/offrig-mcp/src/persist.rs, crates/offrig-mcp/src/tools/launch.rs, crates/offrig-mcp/src/tools/status.rs and 3 more.
- ci now also checks fuzz/fuzz_targets/config_and_manifest.rs, fuzz/fuzz_targets/runpod_api.rs and fuzz/fuzz_targets/verify_and_redaction.rs.
- And 2 more changes to doors.
- fuzz/Cargo.toml is now read by .github/workflows/ci.yml.
- In crates/offrig-mcp/src/main.rs, `main` gained a step, `info_flag`, before `project_dir`.
- In crates/offrig-mcp/src/main.rs, `main` gained a step, `project_dir`, before `watchdog_plan`.
- In crates/offrig-mcp/src/main.rs, `main` gained a step, `watchdog_plan`, before `run_watchdog`.
- And 16 more changes to the order of work.
- 9 files added and 11 changed content, across 3 parts.

## What comes in

1. **ci.** On a pull request; on a push to main touching 12 paths; or by hand. Runs site/scripts/verify-a11y.mjs, crates/offrig-app/build.rs, crates/offrig-app/src/app.rs and 91 more; checks crates/offrig-core/examples/fake_ssh.rs, crates/offrig-core/src/lib.rs, fuzz/fuzz_targets/config_and_manifest.rs and 2 more.
2. **release.** When a tag matching `v*` is pushed; or by hand. Runs crates/offrig-app/build.rs, crates/offrig-app/src/app.rs, crates/offrig-app/src/app/ and 85 more; checks README.md.
3. **Deploy site to GitHub Pages.** On a push to main touching 2 paths; or by hand. Runs site/astro.config.mjs and site/src/.
4. **OpenSSF Scorecard.** On a `branch_protection_rule` event; on a schedule (`29 21 * * 0`), Sunday at 21:29 UTC; or by hand. Runs no file this map can see.
5. **config_and_manifest** (a command built from fuzz, which nothing ships). Runs fuzz/fuzz_targets/config_and_manifest.rs.
6. **offrig** (a command built from crates/offrig-cli, which nothing ships). Runs crates/offrig-cli/src/main.rs.
7. **offrig-app** (a command people run). Runs crates/offrig-app/src/main.rs.
8. **offrig-mcp** (a command people run). Runs crates/offrig-mcp/src/main.rs.
9. **runpod_api** (a command built from fuzz, which nothing ships). Runs fuzz/fuzz_targets/runpod_api.rs.
10. **verify_and_redaction** (a command built from fuzz, which nothing ships). Runs fuzz/fuzz_targets/verify_and_redaction.rs.
11. **fake_ssh** (a command people run with `cargo run --example fake_ssh`). Runs crates/offrig-core/examples/fake_ssh.rs.

## What happens through ci

1. The workflow runs site/scripts/verify-a11y.mjs, tools/embed-serve/ in embed-serve, 6 files in offrig-app, 6 files in offrig-cli, 48 files in offrig-core, and 31 files in 3 more places; it checks fuzz/fuzz_targets/config_and_manifest.rs, fuzz/fuzz_targets/runpod_api.rs and fuzz/fuzz_targets/verify_and_redaction.rs in fuzz and crates/offrig-core/examples/fake_ssh.rs and crates/offrig-core/src/lib.rs in offrig-core.
2. It uploads coverage to Codecov.

## Who reads the results

ci writes nothing this map can see.

## The other doors

**release** runs crates/offrig-app/build.rs, crates/offrig-app/src/app.rs, crates/offrig-app/src/app/ and 85 more, checks README.md, and creates a GitHub release.

**Deploy site to GitHub Pages** runs site/astro.config.mjs and site/src/, and deploys the site.

**OpenSSF Scorecard** runs no file this map can see and uploads a SARIF report to code scanning.

**config_and_manifest** (a command built from fuzz, which nothing ships) runs fuzz/fuzz_targets/config_and_manifest.rs and reaches offrig-core.

**offrig** (a command built from crates/offrig-cli, which nothing ships) runs crates/offrig-cli/src/main.rs and reaches offrig-core.

**offrig-app** (a command people run) runs crates/offrig-app/src/main.rs and reaches offrig-core.

**offrig-mcp** (a command people run) runs crates/offrig-mcp/src/main.rs and reaches offrig-core.

**runpod_api** (a command built from fuzz, which nothing ships) runs fuzz/fuzz_targets/runpod_api.rs and reaches offrig-core.

**verify_and_redaction** (a command built from fuzz, which nothing ships) runs fuzz/fuzz_targets/verify_and_redaction.rs and reaches offrig-core.

**fake_ssh** (a command people run with `cargo run --example fake_ssh`) runs crates/offrig-core/examples/fake_ssh.rs.

## What breaks what

- **offrig-core** is imported by 4 parts (fuzz, offrig-app, offrig-cli, offrig-mcp) and sits on the path of 9 doors.
- **fuzz** is imported by no other part and sits on the path of 4 doors.
- **offrig-app** is imported by no other part and sits on the path of 3 doors.
- **offrig-cli** is imported by no other part and sits on the path of 3 doors.
- **offrig-mcp** is imported by no other part and sits on the path of 3 doors.

## What tends to change together

- **crates/offrig-cli/src/verify_cmd.rs** and **crates/offrig-core/src/calibrate_run.rs** changed together in 7 of 10 commits, and the offrig-cli part imports the offrig-core part.
- **crates/offrig-app/src/app.rs** and **crates/offrig-app/src/main.rs** changed together in 4 of 7 commits, inside the offrig-app part.
- **crates/offrig-app/src/app.rs** and **crates/offrig-app/src/worker.rs** changed together in 5 of 10 commits, inside the offrig-app part.
- **crates/offrig-core/src/calibrate_run.rs** and **crates/offrig-core/src/verify.rs** changed together in 5 of 10 commits, inside the offrig-core part.

Confidence is low: fewer than 25 source files reach 10 revisions in the window.

Window: 180 days; a pair counts from 3 shared commits, since 12 source files reach 10 revisions; the floor rises to 10 when 25 do.

## What no test touches

- **fuzz** is imported by no test.

offrig-app is tested only by the unit tests in its own files.

offrig-cli is tested only by the unit tests in its own files.

offrig-mcp is tested only by the unit tests in its own files.

## Written but never read

- **crates/offrig-app/assets/icon/offrig.ico** is written by crates/offrig-app/assets/icon/make_ico.py and read by nothing else in this repository.

## Helpers that look duplicated

No two parts export a helper that looks alike.

## Generated, never hand-edited

- **crates/offrig-app/assets/icon/offrig.ico** is written by crates/offrig-app/assets/icon/make_ico.py.

## Hand-authored

People write root; 14 writes with paths built at run time may land here.

## Where to start

Start at fuzz/fuzz_targets/config_and_manifest.rs, which leads on to crates/offrig-core/src/config.rs, crates/offrig-core/src/lanes.rs, crates/offrig-core/src/remote.rs and crates/offrig-core/src/sidecar_port.rs; this map records no order among them, so the path ends there. This path follows config_and_manifest (a command built from fuzz, which nothing ships) from its entry, since ci runs only tests, scripts that import no code here and checks.

## What this map cannot see

- 5 imports could not be resolved: `crates/offrig-app/src/app/more_ui_tests.rs` imports `egui::accesskit::Invalid`; `crates/offrig-app/src/app/more_ui_tests.rs` imports `egui::accesskit::Live`; `crates/offrig-app/src/app/more_ui_tests.rs` imports `egui::accesskit::Role`; and 2 more.
- 14 writes and 8 reads use paths built at run time and are not named here.
- 11 writes and 13 reads go to a path their caller passes, not to this repository.
- 4 writes go to a temporary directory, not to this repository.
- 23 files belong to no part: scripts/verify.ps1, scripts/verify.sh, site/astro.config.mjs and 20 more.
- Statistics confidence is low: fewer than 25 source files reach 10 revisions in the window.

Regenerate with `npx --yes @dogfood-lab/atlas map`.
