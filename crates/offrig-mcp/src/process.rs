//! Detached process spawning, watchdog loop, `--sidecar-port`, and CLI flag parsing.

use std::path::{Path, PathBuf};
use std::time::Duration;

use offrig_core::config::Config;
use offrig_core::cost;
use offrig_core::error::chain;
use offrig_core::lanes::{LaneCtx, Registry};
use offrig_core::runpod::RunPod;
use offrig_core::sidecar_port;
use offrig_core::store::Store;
use offrig_core::watchdog::{self, Verdict};

use crate::persist;
use crate::tools::when;

/// Start the plan's watchdog as its own process, so it outlives this side-car,
/// this session and a crash of either.
pub(crate) fn spawn_watchdog(project: &Path, plan_id: i64) -> Result<(), String> {
    // Test-only, and compiled out of release builds. A shipped binary cannot skip the watchdog.
    #[cfg(debug_assertions)]
    if std::env::var_os("OFFRIG_TEST_NO_WATCHDOG").is_some() {
        return Ok(());
    }
    spawn_detached(project, &["--watchdog".into(), plan_id.to_string()])
}

pub(crate) fn spawn_runner(project: &Path, plan_id: i64, keep_pod: bool) -> Result<(), String> {
    let mut args = vec!["--runner".to_string(), plan_id.to_string()];
    if keep_pod {
        args.push("--keep-pod".into());
    }
    spawn_detached(project, &args)
}

/// Start this binary again as a detached process that outlives the session.
fn spawn_detached(project: &Path, args: &[String]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args)
        .arg("--project")
        .arg(project)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        // Leave the host's job object when allowed, so closing the session does not
        // take the process with it; fall back to a plain detached process.
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
        if cmd.spawn().is_ok() {
            return Ok(());
        }
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
}

/// `--help` and `--version` answer and exit; without them the binary would start
/// serving MCP on stdio and wait for a client.
pub(crate) fn info_flag(mut args: impl Iterator<Item = String>) -> Option<String> {
    args.find_map(|a| match a.as_str() {
        "-h" | "--help" => Some(format!(
            "offrig-mcp {}: the offrig side-car, an MCP server on stdio

             USAGE:
  offrig-mcp [--project <dir>]            serve MCP on stdin/stdout for the project
               offrig-mcp --sidecar-port [--check]     print the port this project's shell-driven side-car uses
               offrig-mcp --help | --version

             The project directory is --project, else OFFRIG_PROJECT, else the current directory.
             RUNPOD_API_KEY must be set for the tools that talk to RunPod. Tool failures are
             structured results with ok:false, code, error, next_action and retryable.",
            env!("CARGO_PKG_VERSION")
        )),
        "-V" | "--version" => Some(format!("offrig-mcp {}", env!("CARGO_PKG_VERSION"))),
        _ => None,
    })
}

pub(crate) fn project_dir() -> anyhow::Result<PathBuf> {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--project" {
            return args
                .next()
                .map(PathBuf::from)
                .ok_or_else(|| anyhow::anyhow!("--project needs a directory"));
        }
    }
    if let Ok(p) = std::env::var("OFFRIG_PROJECT")
        && !p.trim().is_empty()
    {
        return Ok(PathBuf::from(p));
    }
    Ok(std::env::current_dir()?)
}

pub(crate) fn watchdog_plan() -> Option<i64> {
    flag_plan("--watchdog")
}

pub(crate) fn flag_plan(flag: &str) -> Option<i64> {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == flag {
            return args.next().and_then(|v| v.parse().ok());
        }
    }
    None
}

fn wlog(project: &Path, plan_id: i64, msg: &str) {
    use std::io::Write;
    let path = project
        .join(".offrig")
        .join(format!("watchdog-{plan_id}.log"));
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{} {msg}", when(cost::now_unix()));
    }
}

/// The watchdog process: one plan, until its pod is terminated or its books close.
pub(crate) fn run_watchdog(project: &Path, plan_id: i64) -> anyhow::Result<()> {
    let store = Store::open(&project.join(".offrig").join("offrig.db"))?;
    // Debug builds let a test shorten the poll; a release build always polls every minute.
    // Test-only, and compiled out of release builds.
    #[cfg(debug_assertions)]
    let poll = std::env::var("OFFRIG_TEST_WATCHDOG_POLL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(Duration::from_secs(60), Duration::from_secs);
    #[cfg(not(debug_assertions))]
    let poll = Duration::from_secs(60);
    let base_cfg = Config::load().unwrap_or_default();
    wlog(project, plan_id, "watchdog started");
    loop {
        let rp = match RunPod::from_env() {
            Ok(r) => r,
            Err(e) => {
                let msg = format!("cannot guard without RUNPOD_API_KEY: {}", chain(&e));
                if let Err(rec_err) = watchdog::record_error(&store, plan_id, &msg) {
                    let warn = persist::log_error("recording watchdog fatal error", &rec_err);
                    wlog(project, plan_id, &format!("PERSISTENCE_WARN: {warn}"));
                }
                wlog(project, plan_id, &format!("FATAL: {msg}"));
                anyhow::bail!("watchdog for plan {plan_id} {msg}");
            }
        };
        match watchdog::step_with_config(&store, &base_cfg, &rp, plan_id) {
            Ok(Verdict::Wait) => {}
            Ok(v) => {
                wlog(project, plan_id, &format!("{v:?}"));
                return Ok(());
            }
            // Transient (network, a locked database): keep watching.
            Err(e) => wlog(
                project,
                plan_id,
                &format!("step failed, will retry: {}", chain(&e)),
            ),
        }
        std::thread::sleep(poll);
    }
}

/// `offrig-mcp --sidecar-port [--check] --project <dir>`: print the port this project's
/// shell-driven side-car should listen on (issue #11), then exit. It is the lane's
/// default (allocating the project's lane if it has none, as a first plan does), or
/// `OFFRIG_SIDECAR_PORT` when set. With `--check` it also looks at the port, and if
/// anything holds it exits 1 with an error that names the port and, when an offrig
/// side-car answers, the project it serves.
pub(crate) fn run_sidecar_port(
    project: &Path,
    cfg: Config,
    registry: Registry,
) -> anyhow::Result<()> {
    let ctx = LaneCtx::new(cfg, project, registry);
    let lane = ctx.own()?;
    let port = sidecar_port::resolve(&lane, std::env::var(sidecar_port::PORT_ENV).ok().as_deref())?;
    if std::env::args().any(|a| a == "--check")
        && let Some(msg) = sidecar_port::taken_message(port, &sidecar_port::probe(port))
    {
        eprintln!("{msg}");
        std::process::exit(1);
    }
    println!("{port}");
    Ok(())
}
