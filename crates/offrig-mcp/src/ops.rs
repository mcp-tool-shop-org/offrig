//! The side-car's long and side-effecting operations, as plain blocking functions.
//! Tools run them on a blocking thread; each opens its own store connection so a
//! minutes-long launch never holds the side-car's lock.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use offrig_core::config::Config;
use offrig_core::cost::now_unix;
use offrig_core::error::chain;
use offrig_core::lanes::LaneCtx;
use offrig_core::ollama::Ollama;
use offrig_core::planning::HostCuda;
use offrig_core::remote::PullState;
use offrig_core::runpod::{Pod, RunPod};
use offrig_core::session::{Event, Session, Wait, capacity_wait};
use offrig_core::store::{Plan, State, Store};
use offrig_core::tunnel::Tunnel;
use offrig_core::{Error, Result, planning, roles, runner, spec, watchdog};
use serde_json::{Value, json};

use crate::persist;

/// State shared by every tool call in one side-car process.
#[derive(Default)]
pub struct Shared {
    /// The tunnel to the current pod, held for as long as the side-car runs.
    pub tunnel: Mutex<Option<Tunnel>>,
    /// Cancel flags for running launch jobs, by plan id.
    pub cancels: Mutex<HashMap<i64, Arc<AtomicBool>>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // Neither value is left half-updated by a panic: take it as it is.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Context budget for one `offrig_ask` turn, in characters.
pub const ASK_CONTEXT_CHARS: usize = 24_000;

struct Progress<'a> {
    store: &'a Store,
    job: i64,
    v: Value,
    /// What the plan asked for, to set the rented pod against (see `planning::audit_rental`).
    gpu_types: Vec<String>,
    max_price_hr: f64,
    min_cuda: Option<String>,
    /// How many GPUs the plan asked for, shown beside the pod's own count.
    planned_gpu_count: u32,
}

impl Progress<'_> {
    /// The rented pod against the plan: GPU type, card count, host CUDA, price, and
    /// any warnings. The card count is not measured yet: ssh is not up.
    fn rented(&self, pod: &Pod) -> Value {
        let mut v = planning::audit_rental(
            pod,
            &self.gpu_types,
            self.max_price_hr,
            self.min_cuda.as_deref(),
        )
        .to_json();
        planning::apply_gpu_count(
            &mut v,
            pod,
            Some(self.planned_gpu_count),
            planning::MeasuredGpus::NotRead,
        );
        v
    }

    /// As [`Progress::rented`], with the host CUDA and the card count measured on the
    /// pod over the one `nvidia-smi` the launch already runs.
    fn rented_with_host(
        &self,
        pod: &Pod,
        host: &HostCuda,
        measured: planning::MeasuredGpus,
    ) -> Value {
        let mut v = planning::audit_rental_with_host(
            pod,
            host,
            &self.gpu_types,
            self.max_price_hr,
            self.min_cuda.as_deref(),
        )
        .to_json();
        planning::apply_gpu_count(&mut v, pod, Some(self.planned_gpu_count), measured);
        v
    }

    fn push(&mut self) {
        self.v["pid"] = json!(std::process::id());
        self.v["pid_started_at"] = json!(offrig_core::proc::own_start_time());
        self.v["heartbeat_at"] = json!(now_unix());
        // Progress is advisory; a failed write must not stop the launch, but must be
        // logged and recorded so callers can see persistence degradation.
        if let Err(e) = self.store.update_job(self.job, "running", &self.v, None) {
            let warn =
                persist::log_error(&format!("updating launch job {} progress", self.job), &e);
            persist::push_progress_warning(&mut self.v, warn);
        }
    }

    fn step(&mut self, s: impl Into<String>) {
        self.v["step"] = json!(s.into());
        self.v["at"] = json!(now_unix());
        self.push();
    }

    fn event(&mut self, e: Event) {
        match e {
            // `engine_hung` and `engine_unresponsive` carry their diagnostic fields
            // (`log_tail`/`engine_log_tail`, `since_startup_secs`/`error`, `next_action`)
            // on the returned `Error`, which `run_launch` writes atomically right after.
            // Publishing the bare step early lets `offrig_job` pollers observe
            // `step == "engine_hung"` with `next_action: null`.
            Event::Step(ref s) if s == "engine_hung" || s == "engine_unresponsive" => {}
            Event::Step(s) | Event::Warn(s) => self.step(s),
            Event::Pod(p) => {
                self.v["ssh"] = json!(p.ssh_endpoint().map(|(h, port)| format!("{h}:{port}")));
                self.v["rented"] = self.rented(&p);
                self.push();
            }
            Event::Waiting {
                attempt,
                waited_secs,
                limit_secs,
            } => {
                // Each retry is visible to offrig_job: how many checks, how long, how
                // much is left. Nothing is rented while this repeats.
                self.v["capacity_wait"] = json!({
                    "checks": attempt,
                    "waited_secs": waited_secs,
                    "limit_secs": limit_secs,
                });
                self.step(format!(
                    "no capacity yet for the plan's GPUs: check {attempt}, waited {} of {} min, \
                     checking again in a minute; nothing is rented while waiting",
                    waited_secs / 60,
                    limit_secs / 60
                ));
            }
            Event::Pull { model, state } => {
                let s = match state {
                    PullState::Running {
                        completed, total, ..
                    } if total > 0 => {
                        json!(format!("{}%", completed * 100 / total))
                    }
                    PullState::Running { status, .. } => json!(status),
                    PullState::Done => json!("done"),
                    PullState::Failed(e) => json!(format!("failed: {e}")),
                    PullState::NotStarted => json!("not started"),
                };
                if !self.v["pulls"].is_object() {
                    self.v["pulls"] = json!({});
                }
                self.v["pulls"][model] = s;
                self.push();
            }
        }
    }
}

/// Sets `stop` when dropped: ends a helper thread when the launch returns, however it returns.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Drop guard for `run_launch`: always removes the in-process cancel handle and,
/// if the launch returns early or panics before recording its final outcome, marks
/// the launch job `failed` and closes its unfinished `create_pod` journal entry so
/// the live side-car does not block a subsequent relaunch.
struct LaunchJobGuard<'a> {
    db: &'a Path,
    shared: &'a Shared,
    plan_id: i64,
    job_id: i64,
    settled: bool,
}

impl Drop for LaunchJobGuard<'_> {
    fn drop(&mut self) {
        lock(&self.shared.cancels).remove(&self.plan_id);
        if self.settled {
            return;
        }
        match Store::open(self.db) {
            Ok(s) => {
                let owns_unfinished_create = match s.unfinished_create_pod(self.plan_id) {
                    Ok(opt) => opt.is_some_and(|entry| {
                        let owner_job = serde_json::from_str::<Value>(&entry.intent)
                            .ok()
                            .and_then(|v| v["job_id"].as_i64());
                        owner_job.is_none() || owner_job == Some(self.job_id)
                    }),
                    Err(e) => {
                        let _ = persist::log_error(
                            &format!(
                                "checking unfinished create_pod for plan {} in launch drop guard",
                                self.plan_id
                            ),
                            &e,
                        );
                        false
                    }
                };
                let mut progress = match s.job(self.job_id) {
                    Ok(opt) => opt
                        .map(|j| j.progress)
                        .filter(Value::is_object)
                        .unwrap_or_else(|| json!({})),
                    Err(e) => {
                        let warn = persist::log_error(
                            &format!("reading job {} in launch drop guard", self.job_id),
                            &e,
                        );
                        let mut p = json!({});
                        persist::push_progress_warning(&mut p, warn);
                        p
                    }
                };
                if owns_unfinished_create {
                    // Leave `create_pod` unresolved (`outcome IS NULL`): whether RunPod created
                    // a pod before the panic/early exit is unknown until `list_pods` searches.
                    if let Some(obj) = progress.as_object_mut() {
                        obj.insert("step".into(), json!(watchdog::FAILED_CREATE_UNKNOWN_STEP));
                        obj.insert("create_unknown".into(), json!(true));
                        obj.insert(
                            "failure".into(),
                            json!({
                                "code": watchdog::FAILED_CREATE_UNKNOWN_STEP,
                                "retryable": true,
                                "message": "launch job terminated unexpectedly while create_pod had no outcome; whether a pod exists is unknown",
                                "pod_rented": Value::Null,
                                "billed": Value::Null,
                            }),
                        );
                    }
                    if let Err(e) = s.update_job(
                        self.job_id,
                        "failed",
                        &progress,
                        Some(
                            "failed_create_unknown: launch job terminated unexpectedly while create_pod had no outcome; whether a pod exists is unknown",
                        ),
                    ) {
                        let _ = persist::log_error(
                            &format!("marking job {} failed_create_unknown in drop guard", self.job_id),
                            &e,
                        );
                    }
                } else {
                    if let Some(obj) = progress.as_object_mut() {
                        obj.insert("step".into(), json!("stopped"));
                    }
                    if let Err(e) = s.update_job(
                        self.job_id,
                        "failed",
                        &progress,
                        Some("launch job terminated unexpectedly (panic or early exit)"),
                    ) {
                        let _ = persist::log_error(
                            &format!("marking job {} failed in drop guard", self.job_id),
                            &e,
                        );
                    }
                }
            }
            Err(e) => {
                let _ = persist::log_error(
                    &format!("opening store in launch drop guard for job {}", self.job_id),
                    &e,
                );
            }
        }
    }
}

pub(crate) fn run_launch_with<F>(db: &Path, shared: &Shared, plan_id: i64, job_id: i64, body: F)
where
    F: FnOnce(&Store) -> Result<Value>,
{
    let mut guard = LaunchJobGuard {
        db,
        shared,
        plan_id,
        job_id,
        settled: false,
    };
    let store = match Store::open(db) {
        Ok(s) => s,
        Err(e) => {
            let _ = persist::log_error(&format!("opening store for launch job {job_id}"), &e);
            return;
        }
    };
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(&store)));
    let Ok(result) = outcome else {
        return;
    };
    match result {
        Ok(v) => {
            // A hung or unresponsive engine is reported and left running.
            // `done` would tell offrig_job and offrig_run that the pod is ready.
            let state = if v["step"] == "engine_hung" || v["step"] == "engine_unresponsive" {
                "running"
            } else {
                "done"
            };
            if let Err(e) = store.update_job(job_id, state, &v, None) {
                let _ = persist::log_error(
                    &format!("recording launch job {job_id} final state {state}"),
                    &e,
                );
            }
        }
        Err(e) => {
            let state = if matches!(e, Error::Cancelled(_)) {
                "cancelled"
            } else {
                "failed"
            };
            // Keep what the launch learned (the pod, what was rented, what it cost) and
            // add why it stopped, so the job says more than a message (issue #25).
            let mut progress = match store.job(job_id) {
                Ok(opt) => opt
                    .map(|j| j.progress)
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({})),
                Err(read_err) => {
                    let warn = persist::log_error(
                        &format!("reading launch job {job_id} progress before recording failure"),
                        &read_err,
                    );
                    let mut p = json!({});
                    persist::push_progress_warning(&mut p, warn);
                    p
                }
            };
            record_launch_stop(&mut progress, &e);
            if let Err(upd_err) = store.update_job(job_id, state, &progress, Some(&chain(&e))) {
                let _ = persist::log_error(
                    &format!("recording launch job {job_id} stop state {state}"),
                    &upd_err,
                );
            }
        }
    }
    guard.settled = true;
}

/// The launch job. Writes its outcome into the job row; never panics the side-car.
pub fn run_launch(
    ctx: LaneCtx,
    db: PathBuf,
    shared: Arc<Shared>,
    plan_id: i64,
    job_id: i64,
    cancel: Arc<AtomicBool>,
    adopt_only: Option<String>,
) {
    run_launch_with(&db, &shared, plan_id, job_id, |store| {
        launch(
            &ctx,
            &db,
            store,
            &shared,
            LaunchTarget {
                plan_id,
                job_id,
                cancel: &cancel,
                adopt_only: adopt_only.as_deref(),
            },
        )
    });
}

/// Why a launch stopped, as `offrig_job` shows it: the error's own `code` and
/// `retryable`, and whether a pod was rented (and so billed) before it stopped, with
/// what that cost. `progress` is the launch's last progress; a launch that failed
/// before a pod existed (`no_capacity`) rented and spent nothing.
pub fn failure_json(e: &Error, progress: &Value) -> Value {
    let pod_id = progress["pod_id"].as_str();
    let rented = pod_id.is_some();
    json!({
        "code": e.code(),
        "retryable": e.retryable(),
        "message": chain(e),
        "pod_rented": rented,
        "billed": rented,
        "pod_id": pod_id,
        "cost_per_hr": progress["cost_per_hr"],
        "spent": (progress["spent"].as_f64().unwrap_or(0.0) * 100.0).round() / 100.0,
        "pod_terminated": progress["pod_terminated"],
    })
}

/// The step a stopped launch keeps. A completion that never returned a choice stays
/// `engine_unresponsive`, with the error, the engine log, and the next action beside
/// it. Every other stop is `stopped`. A hang and a second smoke failure are not
/// stops: the launch returns them as its result and the pod stays up. This recorder
/// is what a leftover error still writes.
fn record_launch_stop(progress: &mut Value, e: &Error) {
    progress["failure"] = failure_json(e, progress);
    match e {
        Error::EngineUnresponsive {
            message,
            log_tail,
            next_action,
        } => {
            progress["step"] = json!("engine_unresponsive");
            progress["error"] = json!(message);
            progress["engine_log_tail"] = json!(log_tail);
            progress["next_action"] = json!(next_action);
        }
        _ => progress["step"] = json!("stopped"),
    }
}

/// A delete that finds nothing: the launch wait already terminated this pod.
fn delete_already_gone(e: &Error) -> bool {
    matches!(e, Error::Api { status: 404, .. })
}

/// How often a capacity wait looks again: a minute. Tests shorten it (debug builds only).
fn capacity_poll() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("OFFRIG_TEST_CAPACITY_POLL_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(60)
}

/// Run `nvidia-smi` once on the pod through the lane's ssh alias. The CUDA version
/// and the card count both come from that text. Never fails the launch: the pod is
/// billing and usable, so a missing answer is recorded as such. A failed ssh did not
/// list cards: `Read(None)` is only a reading that ran and printed no card rows.
fn host_reading(alias: &str) -> (HostCuda, planning::MeasuredGpus) {
    match offrig_core::remote::read_nvidia_smi(alias) {
        Ok(r) => {
            let cuda = match r.cuda_version {
                Some(v) => HostCuda::Measured(v),
                None => HostCuda::Unavailable("nvidia-smi printed no CUDA version".into()),
            };
            (cuda, planning::MeasuredGpus::Read(r.gpu_count))
        }
        Err(e) => (
            HostCuda::Unavailable(chain(&e)),
            planning::MeasuredGpus::NotRead,
        ),
    }
}

/// What the pod itself says about a launch's progress while the pod boots.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SshProbe {
    /// Not tried: RunPod has not published an address to try.
    NoEndpoint,
    Answers,
    Silent,
}

/// The step for a launch whose pod is booting, derived from the pod's state right now
/// rather than read from the launch's last event, which goes stale on a slow host
/// (issue #15). `created_ago` is seconds since the pod was created, when known.
///
/// v2 `status` is the pod's actual state. `PROVISIONING` and `STARTING` are a
/// normal boot. `ERROR` and `EXITED` are stated as they are; the launch wait
/// treats those two as terminal and terminates the pod.
pub fn live_step(pod: &Pod, probe: SshProbe, created_ago: Option<i64>) -> String {
    let age = created_ago.map_or(String::new(), |s| format!(", {s}s after it was created"));
    match pod.desired_status.as_str() {
        "PROVISIONING" => {
            return format!("the pod is PROVISIONING{age}; RunPod is placing it");
        }
        "STARTING" => {
            return format!("the pod is STARTING{age}; the container is coming up");
        }
        status if !status.is_empty() && !pod.is_running() => {
            return format!("the pod is {status}{age}");
        }
        _ => {}
    }
    match (pod.ssh_endpoint(), probe) {
        (None, _) => format!(
            "waiting for the pod to pull its image and get a public address from RunPod{age}"
        ),
        (Some((host, port)), SshProbe::Answers) => {
            format!("ssh answers at {host}:{port}{age}; the launch is moving on to the host check")
        }
        (Some((host, port)), _) => format!(
            "RunPod published the address {host}:{port}{age}, but sshd is not answering yet"
        ),
    }
}

/// The boot step, plus the pod's raw v2 status (`PROVISIONING`, `STARTING`,
/// `RUNNING`, and the rest). `desired_status` is that field: v2 fills it from
/// JSON `status`.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveView {
    pub step: String,
    pub pod_status: String,
}

/// [`live_step`](live_step) together with the raw status, for `offrig_job`.
pub fn live_view(pod: &Pod, probe: SshProbe, created_ago: Option<i64>) -> LiveView {
    LiveView {
        step: live_step(pod, probe, created_ago),
        pod_status: pod.desired_status.clone(),
    }
}

/// Look at the launch's pod now: ask RunPod for it, try its ssh port, and say what that
/// means for the step. `Err` when RunPod could not be asked (the launch's own step is
/// kept then, with the reason beside it). The caller's `pod_status` is left as it was.
pub fn live_progress(pod_id: &str, created_at: Option<i64>) -> Result<LiveView> {
    let pod = RunPod::from_env()?.get_pod(pod_id)?;
    let probe = match pod.ssh_endpoint() {
        None => SshProbe::NoEndpoint,
        Some((host, port)) => {
            if offrig_core::remote::ssh_answers(&host, port, Duration::from_secs(3)) {
                SshProbe::Answers
            } else {
                SshProbe::Silent
            }
        }
    };
    Ok(live_view(
        &pod,
        probe,
        created_at.map(|t| (now_unix() - t).max(0)),
    ))
}

/// A pod this lane did not name is not this lane's to touch: another lane's, the plain
/// lane's, or another studio job's. Every path that reaches a pod by id checks this
/// first, so a wrong id can never make a side-car stop or point at someone else's pod.
pub fn ensure_owned(cfg: &Config, pod: &Pod) -> Result<()> {
    if cfg.owns_pod(&pod.name) {
        return Ok(());
    }
    Err(Error::Refused(format!(
        "pod {} ({}) is not in this project's lane ({}); offrig leaves it alone",
        pod.name,
        pod.id,
        cfg.lane_tag.as_deref().unwrap_or("plain")
    )))
}

/// Only a `RUNNING` pod, or RunPod v2's starting states (`PROVISIONING` / `STARTING`,
/// see `live_step` and `session::wait_ready`), may be reused by a probe before create.
/// Any `EXITED`, stopped, or `ERROR` pod of this plan is terminated and journalled instead.
pub fn pod_status_is_reusable(status: &str) -> bool {
    matches!(status, "RUNNING" | "PROVISIONING" | "STARTING")
}

/// Number of attempts when deleting an unclaimed or duplicate pod, with exponential backoff.
pub const DUPLICATE_DELETE_ATTEMPTS: u32 = 4;
/// Base backoff (ms) between duplicate-pod delete attempts (multiplied by `2^attempt`).
pub const DUPLICATE_DELETE_BACKOFF_MS: u64 = 200;
/// Number of attempts when attaching a newly created pod hits a non-conflict DB error (e.g. `SQLITE_BUSY`).
pub const ATTACH_RETRY_ATTEMPTS: u32 = 4;
/// Base backoff (ms) between non-conflict `attach_pod` retry attempts.
pub const ATTACH_RETRY_BACKOFF_MS: u64 = 50;

fn duplicate_delete_backoff() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("OFFRIG_TEST_DELETE_BACKOFF_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        return Duration::from_millis(ms);
    }
    Duration::from_millis(DUPLICATE_DELETE_BACKOFF_MS)
}

/// True only when `job` recorded a launching `pid` + `heartbeat_at` AND that process
/// is no longer alive (including PID reuse with a different start time) AND its
/// heartbeat is older than `LAUNCH_HEARTBEAT_STALE_SECS`.
#[cfg(test)]
pub fn launch_job_proven_dead(job: &offrig_core::store::Job, now: i64) -> bool {
    offrig_core::proc::launch_job_proven_dead(job, now)
}

/// Decide whether a committed pod-less `plan_id` may launch again:
/// - if `create_pod` has an unfinished journal entry (`outcome IS NULL`), refuse unless the
///   launch job that wrote it is proven dead (`!pid_alive_at(pid, start)` and stale heartbeat);
/// - if the latest launch job is still `running` with a recorded `pid`, refuse unless proven dead.
#[cfg(test)]
pub fn check_relaunch_allowed(store: &Store, plan_id: i64, now: i64) -> Result<()> {
    watchdog::check_relaunch_allowed(store, plan_id, now, None)
}

fn delete_pod_with_retries(
    rp: &RunPod,
    pod_id: &str,
    attempts: u32,
    base_backoff: Duration,
) -> std::result::Result<bool, Error> {
    let mut last_err: Option<Error> = None;
    for attempt in 0..attempts {
        match rp.delete_pod(pod_id) {
            Ok(()) => return Ok(true),
            Err(d) if delete_already_gone(&d) => return Ok(false),
            Err(e) => {
                last_err = Some(e);
                if attempt + 1 < attempts && !base_backoff.is_zero() {
                    std::thread::sleep(base_backoff * (1u32 << attempt));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| Error::Refused("unknown delete_pod error".into())))
}

fn terminate_unclaimed_pod(
    store: &Store,
    rp: &RunPod,
    plan_id: i64,
    pod_id: &str,
    kept_pod: Option<&str>,
    reason: &str,
) -> Result<(bool, String)> {
    let mut journal_warnings = Vec::new();
    let j = match store.journal(
        "terminate_duplicate_pod",
        Some(plan_id),
        &json!({
            "pod": pod_id,
            "kept_pod": kept_pod,
            "reason": reason,
        }),
    ) {
        Ok(jid) => Some(jid),
        Err(e) => {
            persist::record_error(
                &mut journal_warnings,
                &format!("journaling duplicate pod termination for {pod_id}"),
                &e,
            );
            None
        }
    };
    match delete_pod_with_retries(
        rp,
        pod_id,
        DUPLICATE_DELETE_ATTEMPTS,
        duplicate_delete_backoff(),
    ) {
        Ok(_) => {
            let mut outcome = format!("terminated pod {pod_id} ({reason})");
            if let Some(jid) = j
                && let Err(e) = store.journal_outcome(jid, &outcome)
            {
                persist::record_error(
                    &mut journal_warnings,
                    &format!("recording duplicate pod journal {jid} outcome"),
                    &e,
                );
            }
            if !journal_warnings.is_empty() {
                outcome.push_str(&format!(
                    " [persistence warnings: {}]",
                    journal_warnings.join("; ")
                ));
            }
            Ok((true, outcome))
        }
        Err(last_err) => {
            let mut outcome = format!(
                "delete_failed: could not terminate {pod_id} after {DUPLICATE_DELETE_ATTEMPTS} attempts ({reason}): {}",
                chain(&last_err)
            );
            if let Some(jid) = j
                && let Err(e) = store.journal_outcome(jid, &outcome)
            {
                persist::record_error(
                    &mut journal_warnings,
                    &format!("recording failed duplicate pod journal {jid} outcome"),
                    &e,
                );
            }
            if !journal_warnings.is_empty() {
                outcome.push_str(&format!(
                    " [persistence warnings: {}]",
                    journal_warnings.join("; ")
                ));
            }
            Ok((false, outcome))
        }
    }
}

pub(crate) fn claim_or_terminate_with<A>(
    store: &Store,
    rp: &RunPod,
    plan_id: i64,
    pod: &Pod,
    mut attach_fn: A,
) -> Result<()>
where
    A: FnMut(i64, &str) -> Result<()>,
{
    for attempt in 0..ATTACH_RETRY_ATTEMPTS {
        match attach_fn(plan_id, &pod.id) {
            Ok(()) => return Ok(()),
            Err(Error::Refused(conflict)) => {
                let current = match store.plan(plan_id) {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = persist::log_error(
                            &format!("re-reading plan {plan_id} after attach conflict"),
                            &e,
                        );
                        None
                    }
                };
                if conflict.contains("plan_not_committed")
                    || current.as_ref().is_some_and(|p| p.state != "committed")
                {
                    let st = current.as_ref().map_or("unknown", |p| p.state.as_str());
                    let (_, outcome) = terminate_unclaimed_pod(
                        store,
                        rp,
                        plan_id,
                        &pod.id,
                        None,
                        &format!("plan is {st}, not committed"),
                    )?;
                    return Err(Error::Refused(format!("{conflict}; {outcome}")));
                }
                let kept = current
                    .and_then(|p| p.pod_id)
                    .unwrap_or_else(|| "another pod".into());
                let (_, outcome) = terminate_unclaimed_pod(
                    store,
                    rp,
                    plan_id,
                    &pod.id,
                    Some(&kept),
                    &format!("plan keeps {kept}"),
                )?;
                return Err(Error::Refused(format!("{conflict}; {outcome}")));
            }
            Err(e) => {
                if attempt + 1 < ATTACH_RETRY_ATTEMPTS {
                    std::thread::sleep(Duration::from_millis(
                        ATTACH_RETRY_BACKOFF_MS * u64::from(1u32 << attempt),
                    ));
                    continue;
                }
                let (_, outcome) = terminate_unclaimed_pod(
                    store,
                    rp,
                    plan_id,
                    &pod.id,
                    None,
                    "attach failed after retries",
                )?;
                return Err(Error::Refused(format!(
                    "could not attach pod {} to plan {plan_id} after {ATTACH_RETRY_ATTEMPTS} attempts ({}); {outcome}",
                    pod.id,
                    chain(&e)
                )));
            }
        }
    }
    unreachable!("ATTACH_RETRY_ATTEMPTS > 0")
}

/// Attach `pod` to `plan_id`. Only conflicts (`Error::Refused`, e.g. plan closed or
/// already holding another pod) trigger termination; transient DB errors retry with
/// backoff before giving up and terminating honestly.
pub fn claim_or_terminate_duplicate_pod(
    store: &Store,
    rp: &RunPod,
    plan_id: i64,
    pod: &Pod,
) -> Result<()> {
    claim_or_terminate_with(store, rp, plan_id, pod, |pid, id| store.attach_pod(pid, id))?;
    if pod.desired_status.eq_ignore_ascii_case("RUNNING") {
        store.set_plan_cost_per_hr(plan_id, pod.cost_per_hr)?;
    }
    Ok(())
}

fn probe_existing_plan_pod(
    store: &Store,
    cfg: &Config,
    rp: &RunPod,
    plan: &Plan,
) -> Result<Option<(Pod, watchdog::PodMatch)>> {
    let pods = rp.list_pods()?;
    let listing_omitted_env = pods.iter().all(|p| p.env.is_empty());
    let mut journal_id = store.journaled_pod_id(plan.id)?;
    let open = store.open_plans()?;
    let mut excluded: Vec<String> = open
        .iter()
        .filter(|p| p.id != plan.id)
        .filter_map(|p| p.pod_id.clone())
        .collect();
    let owned: Vec<Pod> = pods.into_iter().filter(|p| cfg.owns_pod(&p.name)).collect();
    loop {
        let taken: Vec<&str> = excluded.iter().map(String::as_str).collect();
        let Some((matched, how)) = watchdog::match_plan_pod(
            plan,
            cfg,
            journal_id.as_deref(),
            &taken,
            &owned,
            listing_omitted_env,
        ) else {
            return Ok(None);
        };
        let pod = matched.clone();
        ensure_plan_pod(cfg, plan, &pod)?;
        if pod_status_is_reusable(&pod.desired_status) {
            return Ok(Some((pod, how)));
        }
        let jt = store.journal(
            "terminate_pod",
            Some(plan.id),
            &json!({
                "pod": pod.id,
                "name": pod.name,
                "status": pod.desired_status,
                "matched_by": how.as_str(),
                "reason": "non-running pod found on probe",
            }),
        )?;
        match rp.delete_pod(&pod.id) {
            Ok(()) => {
                let _ = offrig_core::sshconfig::remove_for_pod(&cfg.ssh_alias, &pod.id);
                store.journal_outcome(
                    jt,
                    &format!("terminated {} pod {}", pod.desired_status, pod.id),
                )?;
            }
            Err(d) if delete_already_gone(&d) => {
                let _ = offrig_core::sshconfig::remove_for_pod(&cfg.ssh_alias, &pod.id);
                store.journal_outcome(
                    jt,
                    &format!(
                        "terminated {} pod {} (already gone)",
                        pod.desired_status, pod.id
                    ),
                )?;
            }
            Err(d) => {
                store.journal_outcome(jt, &format!("terminate failed: {}", chain(&d)))?;
                return Err(d);
            }
        }
        if journal_id.as_deref() == Some(pod.id.as_str()) {
            journal_id = None;
        }
        excluded.push(pod.id);
    }
}

struct LaunchTarget<'a> {
    plan_id: i64,
    job_id: i64,
    cancel: &'a Arc<AtomicBool>,
    adopt_only: Option<&'a str>,
}

fn launch(
    ctx: &LaneCtx,
    db: &Path,
    store: &Store,
    shared: &Shared,
    target: LaunchTarget<'_>,
) -> Result<Value> {
    let LaunchTarget {
        plan_id,
        job_id,
        cancel,
        adopt_only,
    } = target;
    let plan = store
        .plan(plan_id)?
        .ok_or_else(|| Error::Refused(format!("no plan {plan_id}")))?;
    let cfg = &ctx.cfg_for_plan(store, &plan)?;
    let profile = cfg.profile(&plan.profile)?.clone();
    let session = Session::with_client(cfg.clone(), RunPod::from_env()?);
    if let Some(why) = watchdog::failure(store, plan_id)? {
        return Err(Error::Refused(format!(
            "watchdog for plan {plan_id} is not guarding ({why}); refusing to start a paid pod"
        )));
    }
    // The plan's own pin or floor, else the profile's (a plan made before plans stored one).
    // A pin and a floor are never both sent. A stored pin wins if both were written.
    let planned_pin = store.plan_cuda_versions(plan_id)?;
    let planned_floor = store.plan_min_cuda(plan_id)?;
    let (min_cuda, pinned) = match (planned_pin, planned_floor) {
        (Some(pin), _) => (None, Some(pin)),
        (None, Some(floor)) => (Some(floor), None),
        (None, None) => match profile.cuda_versions.clone() {
            Some(pin) => (None, Some(pin)),
            None => (profile.effective_min_cuda(), None),
        },
    };
    let mut progress = Progress {
        store,
        job: job_id,
        v: json!({
            "step": "starting",
            "pid": std::process::id(),
            "pid_started_at": offrig_core::proc::own_start_time(),
            "heartbeat_at": now_unix(),
        }),
        gpu_types: plan.gpu_types.clone(),
        max_price_hr: plan.max_price_hr,
        min_cuda: min_cuda.clone(),
        planned_gpu_count: plan.gpu_count,
    };

    // Stop waiting the moment the plan stops being committed (a shutdown, or the
    // watchdog closing it at its deadline).
    let monitor_stop = Arc::new(AtomicBool::new(false));
    let _monitor = StopOnDrop(Arc::clone(&monitor_stop));
    {
        let db = db.to_path_buf();
        let cancel = Arc::clone(cancel);
        std::thread::spawn(move || {
            let Ok(s) = Store::open(&db) else { return };
            while !monitor_stop.load(Ordering::SeqCst) {
                if let Ok(Some(p)) = s.plan(plan_id)
                    && p.state != "committed"
                {
                    cancel.store(true, Ordering::SeqCst);
                    return;
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        });
    }

    // Rent only from what the plan priced: its GPU list and its CUDA floor, not the
    // profile's (issues #9 and #10). A plan that stored no list uses the profile's.
    let mut body = spec::pod_create_for_plan(
        cfg,
        &profile,
        &plan.gpu_types,
        min_cuda.as_deref(),
        store.plan_container_disk_gb(plan_id)?,
        pinned.as_deref(),
    );
    spec::mark_plan(&mut body, &plan);
    let now = now_unix();
    let left = plan.deadline().map_or(0, |d| (d - now).max(0)) as u64;
    // The plan's own wait, else the profile's, kept inside the time the plan has left.
    // Nothing is rented while waiting, so the committed worst case is not touched by it.
    // 429 retries on create run until the plan deadline, which can be later
    // than the capacity wait. A rate limit must not end the launch early.
    let until = (left > 0).then(|| Instant::now() + Duration::from_secs(left));
    let wait = Wait {
        limit: capacity_wait(
            store.plan_wait_minutes(plan_id)?,
            profile.wait_for_gpu_minutes,
            left,
        ),
        poll: capacity_poll(),
        until,
    };
    progress.v["phase"] = json!("capacity");
    progress.v["wait_minutes"] = json!(wait.limit.as_secs() / 60);
    // Probe the lane before creating: if a previous launch crashed between create and
    // attach, reuse and attach that live pod instead of renting a second one.
    let pod = if let Some((existing, how)) =
        probe_existing_plan_pod(store, cfg, &session.rp, &plan)?
    {
        let ja = store.journal(
            "attach_existing_pod",
            Some(plan_id),
            &json!({
                "pod": existing.id,
                "name": existing.name,
                "matched_by": how.as_str(),
            }),
        )?;
        claim_or_terminate_duplicate_pod(store, &session.rp, plan_id, &existing)?;
        if let Some(unfinished) = store.unfinished_create_pod(plan_id)? {
            store.journal_outcome(
                unfinished.id,
                &format!(
                    "created pod {} (adopted after {} via {})",
                    existing.id,
                    watchdog::FAILED_CREATE_UNKNOWN_STEP,
                    how.as_str()
                ),
            )?;
        }
        store.journal_outcome(
            ja,
            &format!("attached existing pod {} ({})", existing.id, how.as_str()),
        )?;
        existing
    } else if let Some(expected) = adopt_only {
        return Err(Error::Refused(format!(
            "expected existing pod {expected} carrying OFFRIG_PLAN={plan_id} was not found during adoption probe; retry launch"
        )));
    } else {
        let j = store.journal(
            "create_pod",
            Some(plan_id),
            &json!({
                "job_id": job_id,
                "pid": std::process::id(),
                "profile": profile.name,
                "gpus": format!("{}x {}", body.gpu_count, body.gpu_type_ids.join(" | "))
            }),
        )?;
        let created = session.create_when_free_while(
            &body,
            wait,
            cancel,
            &mut || Ok(store.plan(plan_id)?.is_some_and(|p| p.state == "committed")),
            &mut |e| progress.event(e),
        );
        #[cfg(debug_assertions)]
        if created.is_ok()
            && let Some(marker) = std::env::var_os("OFFRIG_TEST_PANIC_AFTER_POST_FILE")
            && std::fs::remove_file(&marker).is_ok()
        {
            panic!("simulated panic after POST /pods before journal_outcome");
        }
        let pod = match created {
            Ok(p) => {
                store.journal_outcome(j, &format!("created pod {}", p.id))?;
                p
            }
            Err(e) => {
                store.journal_outcome(j, &format!("no pod: {}", chain(&e)))?;
                return Err(e);
            }
        };
        claim_or_terminate_duplicate_pod(store, &session.rp, plan_id, &pod)?;
        pod
    };
    progress.v["pod_id"] = json!(pod.id);
    progress.v["pod_created_at"] = json!(now_unix());
    progress.v["pod_status"] = json!(pod.desired_status);
    // What RunPod assigned is known now, before ssh is up: show it, so a launch that
    // never gets ready still says what it rented and at what price. The create reply
    // carries the GPU type; if it did not, ask once. The nvidia-smi CUDA measurement
    // replaces this when it arrives.
    let seen = if pod.gpu_type().is_some() {
        pod.clone()
    } else {
        session
            .rp
            .get_pod(&pod.id)
            .ok()
            .filter(|p| p.gpu_type().is_some())
            .unwrap_or_else(|| pod.clone())
    };
    if seen.desired_status.eq_ignore_ascii_case("RUNNING")
        && let Err(e) = store.set_plan_cost_per_hr(plan_id, seen.cost_per_hr)
    {
        let warn = persist::log_error(
            &format!("saving initial cost_per_hr for plan {plan_id}"),
            &e,
        );
        persist::push_progress_warning(&mut progress.v, warn);
    }
    progress.v["rented"] = progress.rented(&seen);
    // offrig_job derives the step from the pod itself while the pod boots, so a
    // slow host never leaves a stale "waiting for the address" line behind.
    progress.v["phase"] = json!("pod_boot");
    if seen.cost_per_hr > 0.0 && seen.cost_per_hr.is_finite() {
        progress.v["cost_per_hr"] = json!(seen.cost_per_hr);
    }
    progress.step(format!(
        "pod {} created at ${:.2}/hr",
        pod.id, seen.cost_per_hr
    ));

    // From here the pod bills. If getting it ready fails, terminate it rather than
    // leave it running unused until the deadline (the launch's compensator).
    // A hung engine is the exception, like a CUDA or GPU-count mismatch: it is
    // reported and left running. Shutting it down stays with the person.
    let ready = (|| -> Result<Value> {
        let up = session.wait_ready(&pod.id, &mut |e| progress.event(e))?;
        if up.desired_status.eq_ignore_ascii_case("RUNNING")
            && let Err(e) = store.set_plan_cost_per_hr(plan_id, up.cost_per_hr)
        {
            let warn =
                persist::log_error(&format!("saving ready cost_per_hr for plan {plan_id}"), &e);
            persist::push_progress_warning(&mut progress.v, warn);
        }
        if up.cost_per_hr > 0.0 && up.cost_per_hr.is_finite() {
            progress.v["cost_per_hr"] = json!(up.cost_per_hr);
        }
        progress.v["phase"] = json!("after_ssh");
        progress.step(format!("ssh is up through the alias {}", cfg.ssh_alias));
        if cancel.load(Ordering::SeqCst) {
            return Err(Error::Cancelled("getting the pod ready".into()));
        }
        // The pod API does not report the host's CUDA version, so ask the host: one
        // nvidia-smi through the lane. The same text gives the card count. A host below
        // the plan's floor, or a card count other than the plan's, is reported loudly
        // in `rented.warnings`; nothing is terminated for either.
        let (host, measured) = host_reading(&cfg.ssh_alias);
        let rented = progress.rented_with_host(&up, &host, measured);
        progress.v["rented"] = rented.clone();
        match &host {
            HostCuda::Measured(v) => progress.step(format!("host CUDA {v} (nvidia-smi)")),
            HostCuda::Unavailable(why) => {
                progress.step(format!("host CUDA unknown: nvidia-smi gave none ({why})"));
            }
            HostCuda::NotAsked => {}
        }
        if let Some(w) = rented["warnings"].as_array() {
            for w in w.iter().filter_map(Value::as_str) {
                progress.step(format!("WARNING: {w}"));
            }
        }
        let self_stop = match offrig_core::remote::read_self_stop(&cfg.ssh_alias) {
            Ok(Some(line)) => line,
            Ok(None) => format!(
                "{}: bootstrap wrote no self-stop status line",
                spec::SELF_STOP_UNKNOWN_PREFIX
            ),
            Err(e) => format!("{} ({})", spec::SELF_STOP_UNKNOWN_PREFIX, chain(&e)),
        };
        progress.v["self_stop"] = json!(self_stop);
        if let Err(e) = store.set_plan_self_stop(plan_id, &self_stop) {
            let warn = persist::log_error(&format!("saving self_stop for plan {plan_id}"), &e);
            persist::push_progress_warning(&mut progress.v, warn);
        }
        if let Some(w) = spec::self_stop_warning(Some(&self_stop)) {
            progress.step(format!("WARNING: {w}"));
        } else {
            progress.step(self_stop.clone());
        }
        if profile.is_job() {
            // Nothing is served: ready means sshd answers. Work goes up with offrig_put.
            return Ok(json!({
                "step": "ready",
                "pod_id": pod.id,
                "cost_per_hr": pod.cost_per_hr,
                "rented": rented,
                "self_stop": self_stop,
                "ssh_alias": cfg.ssh_alias,
                "lane": cfg.lane_tag,
                "job_dir": spec::JOB_DIR,
                "next": "offrig_put your files, then offrig_exec a command; offrig_get the results",
            }));
        }
        let tunnel = session.open_tunnel(&profile, &mut |e| progress.event(e))?;
        *lock(&shared.tunnel) = Some(tunnel);
        let models: Vec<String> = profile.models.iter().map(|m| m.name.clone()).collect();
        match session.ensure_models(&profile, &mut |e| progress.event(e)) {
            Ok(()) => Ok(json!({
                "step": "ready",
                "pod_id": pod.id,
                "cost_per_hr": pod.cost_per_hr,
                "rented": rented,
                "self_stop": self_stop,
                "tunnel": cfg.tunnel_base_url(),
                "lane": cfg.lane_tag,
                "models": models,
            })),
            // Report only. Returning this as Ok skips the compensator below, so
            // nothing calls delete_pod. The plan's own deadline still applies.
            Err(Error::EngineHung {
                log_lines,
                secs_since_startup,
                next_action,
            }) => Ok(json!({
                "step": "engine_hung",
                "pod_id": pod.id,
                "cost_per_hr": pod.cost_per_hr,
                "rented": rented,
                "self_stop": self_stop,
                "tunnel": cfg.tunnel_base_url(),
                "lane": cfg.lane_tag,
                "models": models,
                "log_tail": log_lines,
                "since_startup_secs": secs_since_startup,
                "next_action": next_action,
            })),
            // Report only, same as a hang. A slow first completion (graph capture,
            // JIT) must not throw away the download and the load. Returning Ok
            // skips the compensator, so nothing calls delete_pod. The plan's
            // deadline still bounds the cost.
            Err(Error::EngineUnresponsive {
                message,
                log_tail,
                next_action,
            }) => Ok(json!({
                "step": "engine_unresponsive",
                "pod_id": pod.id,
                "cost_per_hr": pod.cost_per_hr,
                "rented": rented,
                "self_stop": self_stop,
                "tunnel": cfg.tunnel_base_url(),
                "lane": cfg.lane_tag,
                "models": models,
                "error": message,
                "engine_log_tail": log_tail,
                "next_action": next_action,
            })),
            Err(e) => Err(e),
        }
    })();
    match ready {
        Ok(mut v) => {
            let warnings = persist::read_progress_warnings(&progress.v);
            persist::attach_warnings(&mut v, &warnings);
            Ok(v)
        }
        Err(e) => {
            // The pod existed and billed: a timeout from here on is `pod_not_ready`,
            // never the `no_capacity` of a launch that rented nothing.
            let e = e.after_rental(&pod.id);
            lock(&shared.tunnel).take();
            let rate = pod.cost_per_hr;
            let jt = store.journal(
                "terminate_pod",
                Some(plan_id),
                &json!({ "pod": pod.id, "reason": "launch failed" }),
            )?;
            let (pod_deleted, outcome) = match delete_pod_with_retries(
                &session.rp,
                &pod.id,
                DUPLICATE_DELETE_ATTEMPTS,
                duplicate_delete_backoff(),
            ) {
                Ok(_) => {
                    // The lane's ssh block pointed at this pod; it is gone now.
                    let _ = offrig_core::sshconfig::remove_for_pod(&cfg.ssh_alias, &pod.id);
                    (true, "terminated after a failed launch".to_string())
                }
                Err(d) => (
                    false,
                    format!(
                        "delete_failed: terminate failed after {DUPLICATE_DELETE_ATTEMPTS} attempts: {}",
                        chain(&d)
                    ),
                ),
            };
            store.journal_outcome(jt, &outcome)?;
            progress.v["pod_terminated"] = json!(outcome);
            let plan = match store.plan(plan_id) {
                Ok(p) => p,
                Err(read_err) => {
                    let warn = persist::log_error(
                        &format!("re-reading plan {plan_id} during launch failure cleanup"),
                        &read_err,
                    );
                    persist::push_progress_warning(&mut progress.v, warn);
                    None
                }
            };
            let spent = plan
                .as_ref()
                .map_or(0.0, |p| watchdog::spend(p, rate, now_unix()));
            progress.v["spent"] = json!(spent);
            progress.push();
            // Never close the plan if pod termination failed: keep it committed with
            // its pod_id attached so the watchdog and offrig_shutdown keep targeting it.
            if pod_deleted && plan.is_some() {
                store.close_plan(plan_id, spent)?;
            }
            Err(e)
        }
    }
}

/// Reopen the tunnel to the plan's pod when it is missing or dead. Returns the plan's
/// profile and the config of the lane the plan runs in.
fn ensure_tunnel(ctx: &LaneCtx, store: &Store, shared: &Shared) -> Result<(String, Config)> {
    let alive = lock(&shared.tunnel).as_mut().is_some_and(Tunnel::is_alive);
    let plan = store
        .open_plans()?
        .into_iter()
        // A job pod serves no model, so it is never the pod a model turn goes to.
        .find(|p| p.pod_id.is_some() && ctx.base.profile(&p.profile).is_ok_and(|x| !x.is_job()))
        .ok_or_else(|| Error::Refused("no launched session; launch a plan first".into()))?;
    let cfg = ctx.cfg_for_plan(store, &plan)?;
    if alive {
        return Ok((plan.profile, cfg));
    }
    let session = Session::with_client(cfg.clone(), RunPod::from_env()?);
    let pod_id = plan.pod_id.clone().unwrap_or_default();
    let pod = session.rp.get_pod(&pod_id)?;
    ensure_owned(&cfg, &pod)?;
    session.write_ssh(&pod)?;
    let t = session.open_tunnel(cfg.profile(&plan.profile)?, &mut |_| {})?;
    *lock(&shared.tunnel) = Some(t);
    Ok((plan.profile, cfg))
}

/// One role-headed turn for a handoff, context built from the project store.
pub fn ask(
    ctx: &LaneCtx,
    db: &Path,
    shared: &Shared,
    handoff_id: i64,
    instruction: &str,
    model: Option<String>,
) -> Result<Value> {
    let store = Store::open(db)?;
    let h = store
        .handoff(handoff_id)?
        .ok_or_else(|| Error::Refused(format!("no handoff {handoff_id}")))?;
    if h.state.blocked() || h.state.terminal() || matches!(h.state, State::Failed | State::TimedOut)
    {
        return Err(Error::Refused(format!(
            "handoff {handoff_id} is {}; use offrig_handoffs action=retry to move it back",
            h.state.as_str()
        )));
    }
    if let Some(p) = store.open_plans()?.into_iter().find(|p| p.pod_id.is_some())
        && crate::runner::alive(&store, p.id, now_unix())
    {
        return Err(Error::Refused(
            "a runner is working this queue; follow it with offrig_job, or wait for it to finish"
                .into(),
        ));
    }
    let (profile_name, cfg) = ensure_tunnel(ctx, &store, shared)?;
    let model = match model {
        Some(m) => m,
        None => cfg
            .profile(&profile_name)?
            .models
            .first()
            .map(|m| m.name.clone())
            .ok_or_else(|| Error::Refused(format!("profile {profile_name} lists no models")))?,
    };
    let prep = runner::prepare(
        &store,
        cfg.role_os_dir.as_deref().map(Path::new),
        &h,
        instruction,
        ASK_CONTEXT_CHARS,
    )?;
    if h.state == State::Pending {
        store.transition(
            handoff_id,
            State::Dispatched,
            "dispatched by offrig_ask",
            None,
        )?;
    }
    if store
        .handoff(handoff_id)?
        .is_some_and(|x| x.state == State::Dispatched)
    {
        store.transition(handoff_id, State::Running, "pod model working", None)?;
    }
    store.set_run_details(
        handoff_id,
        &model,
        &roles::fingerprint(&prep.role_block),
        &roles::fingerprint(&prep.assembled.text),
    )?;
    let reply = Ollama::new(&cfg.tunnel_base_url()).chat(&model, &prep.assembled.text, None)?;
    store.heartbeat(handoff_id)?;
    Ok(json!({
        "handoff_id": handoff_id,
        "model": model,
        "reply": reply,
        "reply_is_untrusted_model_output": true,
        "context": {
            "always_injected": prep.injected,
            "memory_included": prep.assembled.included,
            "memory_dropped": prep.assembled.dropped,
            "over_budget": prep.assembled.over_budget,
        },
    }))
}

/// Fixed reason recorded when an MCP `tasks/cancel` shuts a plan down.
pub const TASK_CANCEL_REASON: &str = "task cancelled";

/// Terminate the plan's pod and close its books with the spend measured.
pub fn shutdown(
    db: &Path,
    shared: &Shared,
    ctx: &LaneCtx,
    plan_id: i64,
    reason: Option<&str>,
) -> Result<Value> {
    let allow_in_flight_override = reason.map(str::trim).is_some_and(|r| !r.is_empty());
    shutdown_with_override(db, shared, ctx, plan_id, reason, allow_in_flight_override)
}

/// Terminate the plan's pod and close its books, separating an explicit caller override for
/// in-flight handoffs from an automatic protocol-level reason such as `TASK_CANCEL_REASON`.
pub fn shutdown_with_override(
    db: &Path,
    shared: &Shared,
    ctx: &LaneCtx,
    plan_id: i64,
    reason: Option<&str>,
    allow_in_flight_override: bool,
) -> Result<Value> {
    let store = Store::open(db)?;
    let plan = store
        .plan(plan_id)?
        .ok_or_else(|| Error::Refused(format!("no plan {plan_id}")))?;
    if plan.state != "committed" {
        return Ok(json!({ "plan_id": plan_id, "already": plan.state, "budget": store.budget()? }));
    }
    let cfg = ctx.cfg_for_plan(&store, &plan)?;
    let in_flight: Vec<i64> = store
        .handoffs()?
        .into_iter()
        .filter(|h| h.state.in_flight())
        .map(|h| h.id)
        .collect();
    let reason = reason.map(str::trim).filter(|r| !r.is_empty());
    if !in_flight.is_empty() && !allow_in_flight_override {
        return Err(Error::Refused(format!(
            "handoffs {in_flight:?} are in flight and their work lives on the pod; record a checkpoint for each \
             (offrig_memory_record kind=checkpoint task_id=<id>) or pass a reason to terminate anyway"
        )));
    }
    // Look the pod up and check its lane before anything is cancelled, closed or
    // journaled: a refusal leaves the session exactly as it was.
    let mut persistence_warnings = Vec::new();
    let mut rate = match store.plan_cost_per_hr(plan_id) {
        Ok(r) => r.unwrap_or(plan.max_price_hr),
        Err(e) => {
            persist::record_error(
                &mut persistence_warnings,
                &format!("reading cost_per_hr for plan {plan_id} during shutdown"),
                &e,
            );
            plan.max_price_hr
        }
    };
    let mut pod_gone = false;
    let mut seen_alive_at: Option<i64> = None;
    let rp = match plan.pod_id.as_deref() {
        Some(_) => Some(RunPod::from_env()?),
        None => None,
    };
    if let (Some(rp), Some(id)) = (&rp, plan.pod_id.as_deref()) {
        match rp.get_pod(id) {
            Ok(p) => {
                // Never terminate a pod this plan's lane did not name, whatever id the plan holds.
                ensure_owned(&cfg, &p)?;
                if p.cost_per_hr > 0.0 && p.cost_per_hr.is_finite() {
                    rate = rate.max(p.cost_per_hr);
                }
                if p.desired_status == "TERMINATED" {
                    pod_gone = true;
                } else {
                    let seen_now = now_unix();
                    seen_alive_at = Some(seen_now);
                    if let Err(e) = store.set_plan_last_seen(plan_id, seen_now) {
                        persist::record_error(
                            &mut persistence_warnings,
                            &format!("recording last_seen for plan {plan_id} during shutdown"),
                            &e,
                        );
                    }
                }
            }
            Err(Error::Api { status: 404, .. } | Error::PodNotFound(_)) => {
                pod_gone = true;
            }
            Err(_) => {}
        }
    }
    if let Some(c) = lock(&shared.cancels).get(&plan_id) {
        c.store(true, Ordering::SeqCst);
    }
    lock(&shared.tunnel).take();
    let pending_create = plan.pod_id.is_none() && store.unfinished_create_pod(plan_id)?.is_some();
    let j = store.journal(
        "terminate_pod",
        Some(plan_id),
        &json!({ "pod": plan.pod_id, "reason": reason.unwrap_or("shutdown"), "in_flight": in_flight, "pending_create": pending_create }),
    )?;
    let outcome = match (&rp, plan.pod_id.as_deref()) {
        (Some(rp), Some(id)) => match rp.delete_pod(id) {
            Ok(()) => format!("terminated {id}"),
            // Already gone is the state we want.
            Err(Error::Api { status: 404, .. }) => {
                pod_gone = true;
                format!("{id} was already gone")
            }
            Err(e) => return Err(e),
        },
        _ if pending_create => {
            "no pod attached; create_pod has no outcome, so a pod may exist — the plan watchdog will check RunPod and terminate any pod carrying this plan's marker".to_string()
        }
        _ => "no pod was rented".to_string(),
    };
    store.journal_outcome(j, &outcome)?;
    // The pod is gone, so the ssh block that named it is stale. Remove this lane's own
    // block, and only if it names this plan's pod: never another lane's, never a block
    // already rewritten for a newer pod. Not worth failing a shutdown over.
    let ssh_block_removed = plan
        .pod_id
        .as_deref()
        .and_then(|id| offrig_core::sshconfig::remove_for_pod(&cfg.ssh_alias, id).ok())
        .unwrap_or(false);
    let spent = if plan.pod_id.is_some() {
        let now = now_unix();
        if pod_gone {
            let self_stop = match store.plan_self_stop(plan_id) {
                Ok(ss) => ss,
                Err(e) => {
                    persist::record_error(
                        &mut persistence_warnings,
                        &format!("reading self_stop for plan {plan_id} during shutdown"),
                        &e,
                    );
                    None
                }
            };
            let stored_last_seen = match store.plan_last_seen(plan_id) {
                Ok(ls) => ls,
                Err(e) => {
                    persist::record_error(
                        &mut persistence_warnings,
                        &format!("reading last_seen for plan {plan_id} during shutdown"),
                        &e,
                    );
                    None
                }
            };
            let last_seen = match (stored_last_seen, seen_alive_at) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            watchdog::spend_when_gone(&plan, rate, now, self_stop.as_deref(), last_seen)
        } else {
            watchdog::spend(&plan, rate, now)
        }
    } else {
        0.0
    };
    let budget = store.close_plan(plan_id, spent)?;
    let mut reply = json!({
        "plan_id": plan_id,
        "outcome": outcome,
        "pending_create_in_flight": pending_create,
        "pending_create_warning": pending_create.then_some(
            "create_pod has no outcome, so a pod may exist; the plan watchdog is running to terminate any pod carrying this plan's marker or flag unmarked candidates in offrig_status"
        ),
        "ssh_block_removed": ssh_block_removed,
        "spent": spent,
        "budget": budget,
        "terminated_with_in_flight": in_flight,
    });
    persist::attach_warnings(&mut reply, &persistence_warnings);
    Ok(reply)
}

/// What a job tool acts on: the plan, the lane config it runs under and its pod.
pub struct JobTarget {
    pub plan: Plan,
    pub cfg: Config,
    pub pod: Pod,
}

/// "plan 3 (job, pod offrig-aspire-si-job)": how an error names an open plan.
fn describe_plan(ctx: &LaneCtx, store: &Store, plan: &Plan) -> String {
    let pod = ctx
        .cfg_for_plan(store, plan)
        .ok()
        .and_then(|c| c.profile(&plan.profile).ok().map(|p| c.pod_name(p)))
        .unwrap_or_else(|| "unknown".into());
    format!("plan {} ({}, pod {pod})", plan.id, plan.profile)
}

/// A pod is a plan's only if the lane owns it and its name is exactly the one this
/// plan's profile gets in the plan's lane. Another plan's pod in the same lane (a job
/// next to a jam) is refused here even though the lane owns both names.
pub fn ensure_plan_pod(cfg: &Config, plan: &Plan, pod: &Pod) -> Result<()> {
    ensure_owned(cfg, pod)?;
    let expected = cfg.profile(&plan.profile).map(|p| cfg.pod_name(p))?;
    if pod.name == expected {
        return Ok(());
    }
    Err(Error::Refused(format!(
        "pod {} ({}) is not the pod plan {} owns ({expected}); offrig leaves it alone",
        pod.name, pod.id, plan.id
    )))
}

/// Pick the job plan a job tool acts on and fetch its pod, with no ssh written.
/// Without `plan_id` the one open job plan is used; several are refused and listed.
/// With `plan_id` only that plan is used, and only if its pod is the one it owns.
pub fn resolve_job_target(
    ctx: &LaneCtx,
    store: &Store,
    plan_id: Option<i64>,
    get_pod: &dyn Fn(&str) -> Result<Pod>,
) -> Result<JobTarget> {
    let is_job = |p: &Plan| ctx.base.profile(&p.profile).is_ok_and(|x| x.is_job());
    let plan = match plan_id {
        Some(id) => {
            let plan = store
                .plan(id)?
                .ok_or_else(|| Error::Refused(format!("no plan {id}")))?;
            if plan.state != "committed" {
                return Err(Error::Refused(format!(
                    "plan {id} is {}, not an open plan",
                    plan.state
                )));
            }
            if !is_job(&plan) {
                return Err(Error::Refused(format!(
                    "plan {id} is profile {}, not a job pod; offrig_put, offrig_exec and offrig_get work on job pods",
                    plan.profile
                )));
            }
            if plan.pod_id.is_none() {
                return Err(Error::Refused(format!(
                    "plan {id} has no pod yet; follow its launch with offrig_job"
                )));
            }
            plan
        }
        None => {
            let mut open: Vec<Plan> = store
                .open_plans()?
                .into_iter()
                .filter(|p| p.pod_id.is_some() && is_job(p))
                .collect();
            match open.len() {
                0 => {
                    return Err(Error::Refused(
                        "no launched job pod; plan the job profile (offrig_plan profile=job) and launch it"
                            .into(),
                    ));
                }
                1 => open.remove(0),
                n => {
                    let list: Vec<String> =
                        open.iter().map(|p| describe_plan(ctx, store, p)).collect();
                    return Err(Error::Refused(format!(
                        "{n} open job plans, so which pod is meant is ambiguous; pass plan_id: {}",
                        list.join("; ")
                    )));
                }
            }
        }
    };
    let cfg = ctx.cfg_for_plan(store, &plan)?;
    let pod = get_pod(plan.pod_id.as_deref().unwrap_or_default())?;
    ensure_plan_pod(&cfg, &plan, &pod)?;
    Ok(JobTarget { plan, cfg, pod })
}

/// The job plan's pod, with the ssh alias pointed at it.
fn job_pod(
    ctx: &LaneCtx,
    store: &Store,
    plan_id: Option<i64>,
) -> Result<(i64, String, Option<String>)> {
    let rp = RunPod::from_env()?;
    let t = resolve_job_target(ctx, store, plan_id, &|id| rp.get_pod(id))?;
    Session::with_client(t.cfg.clone(), rp).write_ssh(&t.pod)?;
    Ok((t.plan.id, t.cfg.ssh_alias.clone(), t.cfg.lane_tag.clone()))
}

/// Every job-tool reply says which project, lane and plan it acted on.
fn acted_on(ctx: &LaneCtx, plan_id: i64, lane: Option<String>, mut v: Value) -> Value {
    v["project"] = json!(ctx.project.display().to_string());
    v["lane"] = json!(lane);
    v["plan_id"] = json!(plan_id);
    v
}

/// What a lane already holds that a second launch would collide with: an open
/// (committed, not closed) plan of the lane, then any live pod the lane owns. A lane
/// has one ssh alias, so a second pod would re-point it at itself and send the first
/// plan's put, exec and get to the wrong machine. `pods` is the account's pod list as
/// far as the caller has it (empty skips the pod check).
pub fn lane_busy(
    ctx: &LaneCtx,
    store: &Store,
    cfg: &Config,
    launching: i64,
    pods: &[Pod],
) -> Result<()> {
    let tag = cfg.lane_tag.as_deref().unwrap_or("plain");
    let busy = |name: &str, plan: Option<i64>| {
        Error::Refused(format!(
            "lane {tag} has a live pod {name} ({}); shut it down first",
            plan.map_or("no open plan".to_string(), |id| format!("plan {id}"))
        ))
    };
    let open = store.open_plans()?;
    for p in &open {
        if p.id == launching {
            continue;
        }
        let theirs = ctx.cfg_for_plan(store, p)?;
        if theirs.lane_tag == cfg.lane_tag {
            let name = theirs
                .profile(&p.profile)
                .map_or_else(|_| p.profile.clone(), |x| theirs.pod_name(x));
            return Err(busy(&name, Some(p.id)));
        }
    }
    for (closed_pid, journal_id) in store.plans_with_unfinished_create_after_close()? {
        if closed_pid == launching {
            continue;
        }
        if let Some(cp) = store.plan(closed_pid)?
            && ctx.cfg_for_plan(store, &cp)?.lane_tag == cfg.lane_tag
        {
            return Err(Error::Refused(format!(
                "lane {tag} has closed plan {} ({}) with an unresolved create_pod (journal {journal_id}); wait for its create_pod or watchdog to settle (check offrig_status) before launching in this lane",
                cp.id, cp.profile
            )));
        }
    }
    let launching_plan = open.iter().find(|p| p.id == launching);
    let listing_omitted_env = pods.iter().all(|p| p.env.is_empty());
    let journal_id = match launching_plan {
        Some(lp) => store.journaled_pod_id(lp.id)?,
        None => None,
    };
    let taken: Vec<&str> = open
        .iter()
        .filter(|p| p.id != launching)
        .filter_map(|p| p.pod_id.as_deref())
        .collect();
    for pod in pods {
        if cfg.owns_pod(&pod.name) && pod.desired_status != "TERMINATED" {
            let plan = open
                .iter()
                .find(|p| p.pod_id.as_deref() == Some(pod.id.as_str()))
                .map(|p| p.id);
            if plan == Some(launching) {
                continue;
            }
            if plan.is_none()
                && let Some(lp) = launching_plan
                && lp.pod_id.is_none()
                && watchdog::match_plan_pod(
                    lp,
                    cfg,
                    journal_id.as_deref(),
                    &taken,
                    std::slice::from_ref(pod),
                    listing_omitted_env,
                )
                .is_some()
            {
                continue;
            }
            return Err(busy(&pod.name, plan));
        }
    }
    Ok(())
}

/// What one `offrig_exec` call asks for.
pub struct ExecRequest<'a> {
    /// start, status, stop or run.
    pub action: &'a str,
    /// The job's name (start, status, stop).
    pub name: Option<&'a str>,
    pub command: Option<&'a str>,
    pub tail_lines: u32,
    pub plan_id: Option<i64>,
    /// action=run: seconds before the command is ended (default 30, at most 120).
    pub timeout_secs: Option<u32>,
    /// action=status: a local file to copy the job's whole log to.
    pub save_log: Option<&'a Path>,
}

/// offrig_exec: start, follow or stop a command on the job pod, or run a short one and
/// wait for it.
pub fn job_exec(ctx: &LaneCtx, db: &Path, req: &ExecRequest<'_>) -> Result<Value> {
    let confined_save_log = match req.save_log {
        Some(local) => {
            let confined = offrig_core::fsutil::confine_to_root(&ctx.project, local)?;
            offrig_core::job::validate_local_path(&confined)?;
            Some(confined)
        }
        None => None,
    };
    let store = Store::open(db)?;
    let (plan_id, alias, lane) = job_pod(ctx, &store, req.plan_id)?;
    let reply = |v: Value| acted_on(ctx, plan_id, lane.clone(), v);
    let command = req.command;
    let tail_lines = req.tail_lines;
    let need_name = || {
        req.name
            .ok_or_else(|| Error::Refused(format!("action={} needs a job name", req.action)))
    };
    match req.action {
        "run" => {
            let command =
                command.ok_or_else(|| Error::Refused("action=run needs a command".into()))?;
            let secs = offrig_core::job::run_timeout(req.timeout_secs);
            let j = store.journal(
                "job_run",
                Some(plan_id),
                &json!({ "command": command, "timeout_secs": secs }),
            )?;
            let ran = offrig_core::job::run(&alias, command, Some(secs));
            store.journal_outcome(
                j,
                &match &ran {
                    Ok(r) if r.timed_out => format!("timed out after {secs}s"),
                    Ok(r) => format!("exit {}", r.exit_code.map_or("?".into(), |c| c.to_string())),
                    Err(e) => format!("not run: {}", chain(e)),
                },
            )?;
            let r = ran?;
            let mut v = serde_json::to_value(&r).unwrap_or_else(|_| json!({}));
            v["output_is_untrusted_pod_output"] = json!(true);
            Ok(reply(v))
        }
        "start" => {
            let name = need_name()?;
            let command =
                command.ok_or_else(|| Error::Refused("action=start needs a command".into()))?;
            let j = store.journal(
                "job_start",
                Some(plan_id),
                &json!({ "name": name, "command": command }),
            )?;
            let started = offrig_core::job::start(&alias, name, command)?;
            store.journal_outcome(
                j,
                if started {
                    "started"
                } else {
                    "already running"
                },
            )?;
            Ok(reply(json!({ "name": name, "started": started })))
        }
        "status" => {
            let name = need_name()?;
            let s = offrig_core::job::status(&alias, name, tail_lines)?;
            let mut v = json!({ "name": name, "status": s });
            if let Some(local) = confined_save_log.as_deref() {
                // The whole log, as the job wrote it (progress bars included), so the
                // tail above can stay short.
                let bytes = offrig_core::job::fetch_log(&alias, name, local)?;
                v["saved_log"] = json!({
                    "path": local.display().to_string(),
                    "bytes": bytes,
                    "pod": offrig_core::job::log_path(name)?,
                });
            }
            Ok(reply(v))
        }
        "stop" => {
            let name = need_name()?;
            let j = store.journal("job_stop", Some(plan_id), &json!({ "name": name }))?;
            offrig_core::job::stop(&alias, name)?;
            store.journal_outcome(j, "stop sent")?;
            Ok(reply(json!({ "name": name, "stopped": true })))
        }
        other => Err(Error::Refused(format!(
            "action {other:?}: use start, status, stop or run"
        ))),
    }
}

/// offrig_put / offrig_get: copy a file or directory to or from the job pod.
pub fn job_copy(
    ctx: &LaneCtx,
    db: &Path,
    upload: bool,
    local: &Path,
    remote: &str,
    plan_id: Option<i64>,
) -> Result<Value> {
    let confined = offrig_core::fsutil::confine_to_root(&ctx.project, local)?;
    offrig_core::job::validate_local_path(&confined)?;
    let _ = offrig_core::job::pod_path(remote)?;
    let store = Store::open(db)?;
    let (plan_id, alias, lane) = job_pod(ctx, &store, plan_id)?;
    let pod_path = if upload {
        offrig_core::job::put(&alias, &confined, remote)?
    } else {
        offrig_core::job::get(&alias, remote, &confined)?
    };
    Ok(acted_on(
        ctx,
        plan_id,
        lane,
        json!({
            "direction": if upload { "up" } else { "down" },
            "local": confined.display().to_string(),
            "pod": pod_path,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use offrig_core::lanes::{Lane, Registry};
    use offrig_core::store::NewPlan;

    fn pod(name: &str) -> Pod {
        serde_json::from_str(&format!(
            r#"{{"id":"p1","name":"{name}","desiredStatus":"RUNNING","costPerHr":0.25}}"#
        ))
        .expect("pod")
    }

    fn lane_cfg(tag: &str) -> Config {
        Config::default()
            .in_lane(&Lane {
                tag: Some(tag.into()),
                ssh_alias: format!("offrig-{tag}"),
                tunnel_port: 11500,
            })
            .expect("lane config")
    }

    #[test]
    fn a_failure_says_whether_a_pod_was_rented_and_what_it_cost() {
        // A pod existed: rented and billed, with what the launch recorded as spent.
        let progress = json!({"pod_id": "p1", "cost_per_hr": 2.09, "spent": 0.456,
                              "pod_terminated": "terminated after a failed launch"});
        let e = Error::Timeout("ssh to offrig-x".into()).after_rental("p1");
        let f = failure_json(&e, &progress);
        assert_eq!(f["code"], "pod_not_ready");
        assert_eq!(f["retryable"], true);
        assert_eq!(f["pod_rented"], true);
        assert_eq!(f["billed"], true);
        assert_eq!(f["pod_id"], "p1");
        assert_eq!(f["spent"], 0.46);
        assert!(f["message"].as_str().is_some_and(|m| m.contains("billed")));
        // No pod: nothing rented, nothing spent, and the error keeps its own code.
        let none = failure_json(&Error::NoCapacity("full".into()), &json!({"step": "x"}));
        assert_eq!(none["code"], "no_capacity");
        assert_eq!(none["pod_rented"], false);
        assert_eq!(none["billed"], false);
        assert_eq!(none["spent"], 0.0);
        assert!(none["pod_id"].is_null());
        let c = failure_json(&Error::Cancelled("waiting".into()), &json!({}));
        assert_eq!(
            (c["code"].as_str(), c["retryable"].as_bool()),
            (Some("cancelled"), Some(false))
        );
    }

    #[test]
    fn a_second_smoke_failure_keeps_the_engine_unresponsive_step() {
        let mut progress = json!({"pod_id": "p1", "cost_per_hr": 1.7, "step": "starting"});
        let e = Error::EngineUnresponsive {
            message: "ollama: completion smoke: http 500: down".into(),
            log_tail: "Application startup complete\nno scheduler".into(),
            next_action: offrig_core::session::ENGINE_UNRESPONSIVE_NEXT,
        };
        record_launch_stop(&mut progress, &e);
        assert_eq!(progress["step"], "engine_unresponsive");
        assert_eq!(
            progress["error"],
            "ollama: completion smoke: http 500: down"
        );
        assert_eq!(
            progress["engine_log_tail"],
            "Application startup complete\nno scheduler"
        );
        assert_eq!(
            progress["next_action"],
            offrig_core::session::ENGINE_UNRESPONSIVE_NEXT
        );
        assert_eq!(progress["failure"]["code"], "engine_unresponsive");
        assert_eq!(progress["failure"]["retryable"], true);
        let mut other = json!({});
        record_launch_stop(&mut other, &Error::Timeout("ssh".into()));
        assert_eq!(other["step"], "stopped");
    }

    #[test]
    fn a_lane_owns_only_its_own_pods() {
        let mine = lane_cfg("aspire-si");
        assert!(ensure_owned(&mine, &pod("offrig-aspire-si-small")).is_ok());
        assert!(ensure_owned(&mine, &pod("offrig-aspire-si-job")).is_ok());
        for name in [
            "offrig-job",
            "offrig-small",
            "offrig-ai-jam-sessions-small",
            "offrig-stage-small",
            "ai-playtest-personas",
        ] {
            let err = ensure_owned(&mine, &pod(name)).expect_err(name);
            assert!(matches!(err, Error::Refused(_)), "{name}");
        }
    }

    #[test]
    fn the_plain_lane_keeps_its_pods_and_owns_no_lanes() {
        let plain = Config::default();
        assert!(ensure_owned(&plain, &pod("offrig-job")).is_ok());
        assert!(ensure_owned(&plain, &pod("offrig-small")).is_ok());
        assert!(ensure_owned(&plain, &pod("offrig-aspire-si-small")).is_err());
        assert!(ensure_owned(&plain, &pod("training-run")).is_err());
    }

    fn named_pod(id: &str, name: &str) -> Pod {
        serde_json::from_str(&format!(
            r#"{{"id":"{id}","name":"{name}","desiredStatus":"RUNNING","costPerHr":0.25}}"#
        ))
        .expect("pod")
    }

    /// A project folder with its own lane (in a temp registry), a store with a budget,
    /// and a context to resolve plans against. Nothing outside the temp dir is touched.
    struct Fixture {
        dir: PathBuf,
        ctx: LaneCtx,
        store: Store,
        tag: String,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("offrig-ops-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let project = dir.join("projects").join(name);
            std::fs::create_dir_all(&project).expect("project dir");
            let ctx = LaneCtx::new(Config::default(), &project, Registry::at(dir.join("cfg")));
            let tag = ctx.own().expect("lane").tag.expect("tag");
            let store = Store::open(&project.join(".offrig").join("offrig.db")).expect("store");
            store.set_budget_cap(500.0).expect("cap");
            Fixture {
                dir,
                ctx,
                store,
                tag,
            }
        }

        /// A planned plan in this project's lane.
        fn planned(&self, profile: &str) -> i64 {
            let p = self
                .store
                .create_plan(NewPlan {
                    profile: profile.into(),
                    gpu_count: 1,
                    gpu_types: vec![],
                    max_hours: 1.0,
                    max_price_hr: 0.5,
                    note: None,
                })
                .expect("plan");
            self.store.set_plan_lane(p.id, &self.tag).expect("lane");
            p.id
        }

        /// An open plan holding `pod_id`.
        fn open(&self, profile: &str, pod_id: &str) -> i64 {
            let id = self.planned(profile);
            self.store.commit_plan(id).expect("commit");
            self.store.attach_pod(id, pod_id).expect("attach");
            id
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// A pod lookup that answers from a table and records every id it was asked for.
    fn lookup<'a>(
        pods: &'a [Pod],
        asked: &'a Mutex<Vec<String>>,
    ) -> impl Fn(&str) -> Result<Pod> + 'a {
        move |id| {
            asked.lock().expect("asked").push(id.to_string());
            pods.iter()
                .find(|p| p.id == id)
                .cloned()
                .ok_or_else(|| Error::Refused(format!("no pod {id}")))
        }
    }

    #[test]
    fn two_open_job_plans_and_no_plan_id_refuse_and_list_both() {
        let f = Fixture::new("two-plans");
        let job = f.open("job", "p-job");
        let jam = f.open("jam", "p-jam");
        let asked = Mutex::new(Vec::new());
        let Err(err) = resolve_job_target(&f.ctx, &f.store, None, &lookup(&[], &asked)) else {
            panic!("an ambiguous call must be refused");
        };
        let msg = err.to_string();
        assert!(matches!(err, Error::Refused(_)), "{msg}");
        assert!(
            msg.contains("2 open job plans") && msg.contains("pass plan_id"),
            "{msg}"
        );
        assert!(
            msg.contains(&format!("plan {job} (job, pod offrig-{}-job)", f.tag)),
            "{msg}"
        );
        assert!(
            msg.contains(&format!("plan {jam} (jam, pod offrig-{}-jam)", f.tag)),
            "{msg}"
        );
        // Refused before any pod was looked up.
        assert!(asked.lock().expect("asked").is_empty());
    }

    #[test]
    fn plan_id_selects_that_plans_pod_and_no_other() {
        let f = Fixture::new("select");
        let job = f.open("job", "p-job");
        let jam = f.open("jam", "p-jam");
        let pods = [
            named_pod("p-job", &format!("offrig-{}-job", f.tag)),
            named_pod("p-jam", &format!("offrig-{}-jam", f.tag)),
        ];
        for (want, pod_id) in [(jam, "p-jam"), (job, "p-job")] {
            let asked = Mutex::new(Vec::new());
            let t = resolve_job_target(&f.ctx, &f.store, Some(want), &lookup(&pods, &asked))
                .expect("the named plan's pod");
            assert_eq!((t.plan.id, t.pod.id.as_str()), (want, pod_id));
            assert_eq!(t.cfg.ssh_alias, format!("offrig-{}", f.tag));
            assert_eq!(*asked.lock().expect("asked"), vec![pod_id.to_string()]);
        }
    }

    #[test]
    fn a_pod_the_plan_does_not_own_is_refused() {
        let f = Fixture::new("not-owned");
        let job = f.open("job", "p-job");
        let jam_name = format!("offrig-{}-jam", f.tag);
        let cases = [
            // The lane's other pod: the lane owns the name, the plan does not.
            ("p-job", jam_name.as_str(), "is not the pod plan"),
            // Another lane's pod, the plain lane's, and a studio job.
            (
                "p-job",
                "offrig-someone-else-job",
                "not in this project's lane",
            ),
            ("p-job", "offrig-job", "not in this project's lane"),
            ("p-job", "training-run", "not in this project's lane"),
        ];
        for (id, name, expect) in cases {
            let pods = [named_pod(id, name)];
            let asked = Mutex::new(Vec::new());
            let Err(err) = resolve_job_target(&f.ctx, &f.store, Some(job), &lookup(&pods, &asked))
            else {
                panic!("{name} must be refused");
            };
            let msg = err.to_string();
            assert!(
                matches!(err, Error::Refused(_)) && msg.contains(expect),
                "{name}: {msg}"
            );
        }
        // The same check holds when the plan is picked implicitly (one open plan).
        let pods = [named_pod("p-job", &jam_name)];
        let asked = Mutex::new(Vec::new());
        assert!(resolve_job_target(&f.ctx, &f.store, None, &lookup(&pods, &asked)).is_err());
    }

    #[test]
    fn one_open_job_plan_and_no_plan_id_works_as_before() {
        let f = Fixture::new("single");
        let job = f.open("job", "p-job");
        // A model plan open beside it is not a job plan and does not make it ambiguous.
        f.open("small", "p-small");
        let pods = [named_pod("p-job", &format!("offrig-{}-job", f.tag))];
        let asked = Mutex::new(Vec::new());
        let t = resolve_job_target(&f.ctx, &f.store, None, &lookup(&pods, &asked))
            .expect("the only job plan");
        assert_eq!((t.plan.id, t.pod.id.as_str()), (job, "p-job"));
        // No job plan at all keeps its old refusal.
        let empty = Fixture::new("none");
        let Err(err) = resolve_job_target(&empty.ctx, &empty.store, None, &lookup(&pods, &asked))
        else {
            panic!("no job pod");
        };
        assert!(err.to_string().contains("no launched job pod"), "{err}");
    }

    #[test]
    fn plan_id_must_name_an_open_job_plan_with_a_pod() {
        let f = Fixture::new("bad-ids");
        let model = f.open("small", "p-small");
        let waiting = {
            let id = f.planned("job");
            f.store.commit_plan(id).expect("commit");
            id
        };
        let closed = f.open("jam", "p-jam");
        f.store.close_plan(closed, 0.0).expect("close");
        let never = f.planned("job");
        let asked = Mutex::new(Vec::new());
        for (id, expect) in [
            (9999, "no plan 9999"),
            (model, "not a job pod"),
            (waiting, "has no pod yet"),
            (closed, "not an open plan"),
            (never, "not an open plan"),
        ] {
            let Err(err) = resolve_job_target(&f.ctx, &f.store, Some(id), &lookup(&[], &asked))
            else {
                panic!("plan {id} must be refused");
            };
            assert!(err.to_string().contains(expect), "{id}: {err}");
        }
        assert!(asked.lock().expect("asked").is_empty());
    }

    #[test]
    fn a_second_launch_on_a_lane_with_a_live_plan_is_refused() {
        let f = Fixture::new("busy-plan");
        let first = f.open("job", "p-job");
        let second = f.planned("jam");
        let cfg = f.ctx.own_cfg().expect("cfg");
        let err = lane_busy(&f.ctx, &f.store, &cfg, second, &[]).expect_err("lane is busy");
        assert_eq!(
            err.to_string(),
            format!(
                "refused: lane {0} has a live pod offrig-{0}-job (plan {first}); shut it down first",
                f.tag
            )
        );
        // Once the first plan is closed the lane is free again.
        f.store.close_plan(first, 0.0).expect("close");
        lane_busy(&f.ctx, &f.store, &cfg, second, &[]).expect("free");
        // The plan being launched never blocks itself.
        let third = f.open("jam", "p-jam");
        lane_busy(&f.ctx, &f.store, &cfg, third, &[]).expect("only itself");
    }

    #[test]
    fn a_live_pod_of_the_lane_blocks_a_launch_even_with_no_plan() {
        let f = Fixture::new("busy-pod");
        let planned = f.planned("jam");
        let cfg = f.ctx.own_cfg().expect("cfg");
        let live = named_pod("p9", &format!("offrig-{}-job", f.tag));
        let err = lane_busy(&f.ctx, &f.store, &cfg, planned, &[live]).expect_err("pod is live");
        assert_eq!(
            err.to_string(),
            format!(
                "refused: lane {0} has a live pod offrig-{0}-job (no open plan); shut it down first",
                f.tag
            )
        );
        // Pods that are not the lane's, or are gone, never block it.
        let mut gone = named_pod("p8", &format!("offrig-{}-job", f.tag));
        gone.desired_status = "TERMINATED".into();
        let others = [
            gone,
            named_pod("p7", "offrig-someone-else-job"),
            named_pod("p6", "offrig-job"),
            named_pod("p5", "training-run"),
        ];
        lane_busy(&f.ctx, &f.store, &cfg, planned, &others).expect("none is this lane's");
    }

    #[test]
    fn another_lanes_plan_does_not_block_this_lane() {
        let f = Fixture::new("other-lane");
        // A plan from before lanes holds a plain-lane pod: a different alias.
        let id = f
            .store
            .create_plan(NewPlan {
                profile: "job".into(),
                gpu_count: 1,
                gpu_types: vec![],
                max_hours: 1.0,
                max_price_hr: 0.5,
                note: None,
            })
            .expect("plan")
            .id;
        f.store.commit_plan(id).expect("commit");
        f.store.attach_pod(id, "p-old").expect("attach");
        let planned = f.planned("jam");
        let cfg = f.ctx.own_cfg().expect("cfg");
        lane_busy(&f.ctx, &f.store, &cfg, planned, &[]).expect("plain lane is another alias");
    }

    #[test]
    fn every_job_reply_states_the_project_lane_and_plan() {
        let f = Fixture::new("reply");
        let v = acted_on(&f.ctx, 7, Some(f.tag.clone()), json!({"name": "render"}));
        assert_eq!(v["plan_id"], 7);
        assert_eq!(v["lane"], f.tag.as_str());
        assert_eq!(v["name"], "render");
        assert_eq!(v["project"], f.ctx.project.display().to_string());
    }

    fn booting(status: &str, endpoint: bool) -> Pod {
        let mut v =
            json!({"id": "p1", "name": "offrig-x-job", "desiredStatus": status, "costPerHr": 2.09});
        if endpoint {
            v["publicIp"] = json!("203.0.113.9");
            v["portMappings"] = json!({"22": 40022});
        }
        serde_json::from_value(v).expect("pod")
    }

    #[test]
    fn the_live_step_follows_the_pod_not_the_launchs_last_event() {
        // No address yet: the wait for the image, with how long it has been.
        let s = live_step(&booting("RUNNING", false), SshProbe::NoEndpoint, Some(582));
        assert!(
            s.starts_with("waiting for the pod to pull its image"),
            "{s}"
        );
        assert!(s.contains("582s after it was created"), "{s}");
        // The address is out and sshd answers: the step says so, and drops the old wait.
        let s = live_step(&booting("RUNNING", true), SshProbe::Answers, Some(700));
        assert!(s.starts_with("ssh answers at 203.0.113.9:40022"), "{s}");
        assert!(!s.contains("pull its image"), "{s}");
        // The address is out and sshd is not answering yet.
        let s = live_step(&booting("RUNNING", true), SshProbe::Silent, None);
        assert!(
            s.contains("203.0.113.9:40022") && s.contains("not answering yet"),
            "{s}"
        );
        // A pod that is not running is said to be so, without predicting failure.
        let s = live_step(&booting("EXITED", false), SshProbe::NoEndpoint, Some(30));
        assert!(s.starts_with("the pod is EXITED"), "{s}");
        assert!(!s.contains("will fail"), "{s}");
        // A normal v2 boot is progress, not a warning that the launch will fail.
        let s = live_step(
            &booting("PROVISIONING", false),
            SshProbe::NoEndpoint,
            Some(12),
        );
        assert!(s.contains("PROVISIONING") && s.contains("placing"), "{s}");
        assert!(!s.contains("will fail"), "{s}");
        assert!(s.contains("12s after it was created"), "{s}");
        let s = live_step(&booting("STARTING", false), SshProbe::NoEndpoint, None);
        assert!(s.contains("STARTING") && s.contains("coming up"), "{s}");
        assert!(!s.contains("will fail"), "{s}");
        let view = live_view(
            &booting("PROVISIONING", false),
            SshProbe::NoEndpoint,
            Some(4),
        );
        assert_eq!(view.pod_status, "PROVISIONING");
        assert!(view.step.contains("placing"), "{}", view.step);
    }

    #[test]
    fn a_missing_pod_on_delete_counts_as_already_terminated() {
        assert!(delete_already_gone(&Error::Api {
            what: "delete pod p1".into(),
            status: 404,
            body: "not found".into(),
        }));
        assert!(!delete_already_gone(&Error::Api {
            what: "delete pod p1".into(),
            status: 500,
            body: "down".into(),
        }));
    }

    const SERVER: &str = "NVIDIA RTX PRO 6000 Blackwell Server Edition";

    fn counted(id: &str, n: u32) -> Pod {
        serde_json::from_value(json!({
            "id": id,
            "name": "offrig-x-job",
            "desiredStatus": "RUNNING",
            "costPerHr": 2.09,
            "gpuCount": n,
            "machine": {"gpuTypeId": SERVER},
        }))
        .expect("pod")
    }

    #[test]
    fn one_card_against_a_two_gpu_plan_is_a_mismatch_and_two_cards_are_not() {
        let one = planning::describe_gpu_count(
            &counted("pod1", 1),
            Some(2),
            planning::MeasuredGpus::NotRead,
        );
        assert_eq!(one.gpu_count, Some(1));
        assert_eq!(
            one.gpus.as_deref(),
            Some("1x NVIDIA RTX PRO 6000 Blackwell Server Edition")
        );
        assert_eq!(one.planned_gpu_count, Some(2));
        assert_eq!(one.gpu_mismatch, Some(true));
        assert_eq!(
            one.gpu_mismatch_source,
            Some(planning::GpuMismatchSource::Record)
        );
        assert_eq!(
            one.warnings,
            [
                "GPU COUNT MISMATCH: pod pod1 reports 1x NVIDIA RTX PRO 6000 Blackwell Server Edition and the plan asked for 2 (source record). Nothing was shut down."
            ]
        );
        // The report is the whole action. Nothing here asks RunPod to delete the pod.
        let mut rented =
            planning::audit_rental(&counted("pod1", 1), &[SERVER.into()], 2.09, None).to_json();
        planning::apply_gpu_count(
            &mut rented,
            &counted("pod1", 1),
            Some(2),
            planning::MeasuredGpus::NotRead,
        );
        assert_eq!(rented["gpu_mismatch"], true);
        assert_eq!(rented["gpu_mismatch_source"], "record");
        assert!(rented.get("measured_gpu_count").is_none());
        assert!(
            rented["warnings"]
                .as_array()
                .is_some_and(|w| w.iter().any(|line| line.as_str().is_some_and(|s| {
                    s.contains("GPU COUNT MISMATCH") && s.contains("Nothing was shut down")
                })))
        );

        let two = planning::describe_gpu_count(
            &counted("pod1", 2),
            Some(2),
            planning::MeasuredGpus::NotRead,
        );
        assert_eq!(two.gpu_mismatch, Some(false));
        assert!(two.gpu_mismatch_source.is_none());
        assert!(two.warnings.is_empty());
        assert_eq!(two.gpu_count, Some(2));
        assert_eq!(
            two.gpus.as_deref(),
            Some("2x NVIDIA RTX PRO 6000 Blackwell Server Edition")
        );
        assert_eq!(two.planned_gpu_count, Some(2));
    }

    #[test]
    fn a_measured_count_sits_beside_the_api_count() {
        let pod = counted("pod1", 2);
        let same =
            planning::describe_gpu_count(&pod, Some(2), planning::MeasuredGpus::Read(Some(2)));
        assert_eq!(same.measured_gpu_count, Some(2));
        assert!(same.measured);
        assert_eq!(same.gpu_mismatch, Some(false));
        assert!(same.gpu_mismatch_source.is_none());
        assert!(same.warnings.is_empty());
    }

    fn uncounted(id: &str) -> Pod {
        serde_json::from_value(json!({
            "id": id,
            "name": "offrig-x-job",
            "desiredStatus": "RUNNING",
            "costPerHr": 2.09,
            "machine": {"gpuTypeId": SERVER},
        }))
        .expect("pod")
    }

    /// Record matches the plan. nvidia-smi counts fewer cards, so the mismatch is
    /// the measurement, and the record-against-measurement warning stays.
    #[test]
    fn record_matches_the_plan_and_the_measurement_is_below() {
        let pod = counted("pod1", 2);
        let off =
            planning::describe_gpu_count(&pod, Some(2), planning::MeasuredGpus::Read(Some(1)));
        assert_eq!(off.gpu_count, Some(2));
        assert_eq!(off.measured_gpu_count, Some(1));
        assert_eq!(off.gpu_mismatch, Some(true));
        assert_eq!(
            off.gpu_mismatch_source,
            Some(planning::GpuMismatchSource::Measured)
        );
        assert_eq!(
            off.warnings,
            [
                "GPU COUNT MISMATCH: nvidia-smi counts 1 on pod pod1 and the plan asked for 2 (source measured). Nothing was shut down.",
                "nvidia-smi on the pod counts 1 GPU(s) and the pod record says 2. Nothing was shut down.",
            ]
        );
        let mut rented = planning::audit_rental(&pod, &[SERVER.into()], 2.09, None).to_json();
        planning::apply_gpu_count(
            &mut rented,
            &pod,
            Some(2),
            planning::MeasuredGpus::Read(Some(1)),
        );
        assert_eq!(rented["gpu_mismatch"], true);
        assert_eq!(rented["gpu_mismatch_source"], "measured");
        assert_eq!(rented["measured_gpu_count"], 1);
    }

    /// A missing gpuCount must not hide a measured 1-card pod against a 2-GPU plan.
    #[test]
    fn record_missing_and_the_measurement_is_below_the_plan() {
        let pod = uncounted("pod1");
        let off =
            planning::describe_gpu_count(&pod, Some(2), planning::MeasuredGpus::Read(Some(1)));
        assert!(off.gpu_count.is_none());
        assert_eq!(off.measured_gpu_count, Some(1));
        assert_eq!(off.gpu_mismatch, Some(true));
        assert_eq!(
            off.gpu_mismatch_source,
            Some(planning::GpuMismatchSource::Measured)
        );
        assert_eq!(
            off.warnings,
            [
                "GPU COUNT MISMATCH: nvidia-smi counts 1 on pod pod1 and the plan asked for 2 (source measured). Nothing was shut down.",
            ]
        );
        let mut rented = planning::audit_rental(&pod, &[SERVER.into()], 2.09, None).to_json();
        planning::apply_gpu_count(
            &mut rented,
            &pod,
            Some(2),
            planning::MeasuredGpus::Read(Some(1)),
        );
        assert!(rented["gpu_count"].is_null());
        assert_eq!(rented["gpu_mismatch"], true);
        assert_eq!(rented["gpu_mismatch_source"], "measured");
        assert_eq!(rented["measured_gpu_count"], 1);
    }

    /// Status has not measured. An omitted count is unknown, not a confirmed match.
    #[test]
    fn record_missing_and_not_measured_against_a_plan_of_two() {
        let pod = uncounted("pod1");
        let quiet = planning::describe_gpu_count(&pod, Some(2), planning::MeasuredGpus::NotRead);
        assert!(quiet.gpu_count.is_none());
        assert!(quiet.gpus.is_none());
        assert!(!quiet.measured);
        assert!(quiet.measured_gpu_count.is_none());
        assert!(quiet.gpu_mismatch.is_none());
        assert!(quiet.gpu_mismatch_source.is_none());
        assert_eq!(
            quiet.warnings,
            [
                "the pod record gives no GPU count; it can't be checked against the plan's 2 until offrig_job measures it. Nothing was shut down.",
            ]
        );
        let mut rented = planning::audit_rental(&pod, &[SERVER.into()], 2.09, None).to_json();
        planning::apply_gpu_count(&mut rented, &pod, Some(2), planning::MeasuredGpus::NotRead);
        assert!(rented["gpu_mismatch"].is_null());
        assert!(rented["gpu_mismatch_source"].is_null());
        assert!(rented.get("measured_gpu_count").is_none());
    }

    /// nvidia-smi ran and listed no cards. Against a plan above 0 that is zero, not
    /// "not measured".
    #[test]
    fn nvidia_smi_ran_with_no_card_rows_against_a_plan_of_two() {
        let header = "| NVIDIA-SMI 570.1  Driver Version: 570.1  CUDA Version: 12.8 |\n";
        assert_eq!(offrig_core::remote::parse_gpu_count(header), None);
        let pod = counted("pod1", 2);
        let none = planning::describe_gpu_count(&pod, Some(2), planning::MeasuredGpus::Read(None));
        assert_eq!(none.gpu_count, Some(2));
        assert_eq!(none.measured_gpu_count, Some(0));
        assert!(none.measured);
        assert_eq!(none.gpu_mismatch, Some(true));
        assert_eq!(
            none.gpu_mismatch_source,
            Some(planning::GpuMismatchSource::Measured)
        );
        assert_eq!(
            none.warnings,
            [
                "GPU COUNT MISMATCH: nvidia-smi lists no GPUs on pod pod1 and the plan asked for 2 (source measured). Nothing was shut down.",
                "nvidia-smi on the pod counts 0 GPU(s) and the pod record says 2. Nothing was shut down.",
            ]
        );
        let mut rented = planning::audit_rental(&pod, &[SERVER.into()], 2.09, None).to_json();
        planning::apply_gpu_count(
            &mut rented,
            &pod,
            Some(2),
            planning::MeasuredGpus::Read(None),
        );
        assert_eq!(rented["measured_gpu_count"], 0);
        assert_eq!(rented["gpu_mismatch"], true);
        assert_eq!(rented["gpu_mismatch_source"], "measured");
    }

    #[test]
    fn committed_podless_plan_may_reuse_its_own_unattached_pod_in_lane_busy() {
        let f = Fixture::new("relaunch-busy");
        let id = f.planned("job");
        f.store.commit_plan(id).expect("commit");
        let cfg = f.ctx.own_cfg().expect("cfg");
        let mut own = named_pod("p-own", &format!("offrig-{}-job", f.tag));
        own.env.insert(spec::ENV_PLAN.into(), id.to_string());
        lane_busy(&f.ctx, &f.store, &cfg, id, &[own]).expect("own unattached pod allowed");

        let other_plan = named_pod("p-other", &format!("offrig-{}-job", f.tag));
        let mut other_marked = other_plan;
        other_marked.env.insert(spec::ENV_PLAN.into(), "999".into());
        assert!(
            lane_busy(&f.ctx, &f.store, &cfg, id, &[other_marked]).is_err(),
            "a pod marked for another plan still blocks"
        );
    }

    #[test]
    fn pod_status_is_reusable_allows_only_running_and_v2_starting_states() {
        for ok in ["RUNNING", "PROVISIONING", "STARTING"] {
            assert!(pod_status_is_reusable(ok), "{ok}");
        }
        for bad in ["EXITED", "STOPPED", "ERROR", "TERMINATED", ""] {
            assert!(!pod_status_is_reusable(bad), "{bad}");
        }
    }

    #[test]
    fn launch_job_is_proven_dead_only_when_pid_gone_and_heartbeat_stale() {
        let now = 1_700_000_000;
        let stale_hb = now - offrig_core::proc::LAUNCH_HEARTBEAT_STALE_SECS - 1;
        let fresh_hb = now - 10;
        let make_job = |pid: Option<u32>, hb: Option<i64>| offrig_core::store::Job {
            id: 1,
            plan_id: 1,
            kind: "launch".into(),
            state: "running".into(),
            progress: json!({ "pid": pid, "heartbeat_at": hb }),
            error: None,
            started_at: now,
            updated_at: now,
        };
        // Current live pid + stale heartbeat -> NOT proven dead.
        assert!(!launch_job_proven_dead(
            &make_job(Some(std::process::id()), Some(stale_hb)),
            now
        ));
        // Dead pid (unlikely u32::MAX / exited child; pid 0 returns false in pid_alive? wait: spawn+wait child)
        #[cfg(windows)]
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "exit", "0"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn");
        #[cfg(unix)]
        let mut child = std::process::Command::new("true")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn");
        let dead_pid = child.id();
        let _ = child.wait();

        // Dead pid + fresh heartbeat -> NOT proven dead yet.
        assert!(!launch_job_proven_dead(
            &make_job(Some(dead_pid), Some(fresh_hb)),
            now
        ));
        // Dead pid + stale heartbeat -> proven dead.
        assert!(launch_job_proven_dead(
            &make_job(Some(dead_pid), Some(stale_hb)),
            now
        ));
        // Missing pid or heartbeat -> NOT proven dead.
        assert!(!launch_job_proven_dead(
            &make_job(None, Some(stale_hb)),
            now
        ));
        assert!(!launch_job_proven_dead(
            &make_job(Some(dead_pid), None),
            now
        ));

        // Verify check_relaunch_allowed end-to-end against Store rows:
        let f = Fixture::new("relaunch-guard");
        let plan_id = f.planned("job");
        f.store.commit_plan(plan_id).expect("commit");
        // Live running launch job with live pid blocks relaunch even before create_pod.
        let j_live = f
            .store
            .create_launch_job(plan_id, std::process::id(), None, now)
            .expect("live job");
        assert!(check_relaunch_allowed(&f.store, plan_id, now).is_err());

        // Mismatched pid_started_at on a live PID is treated as PID reuse (dead), so stale hb allows relaunch.
        f.store
            .update_job(
                j_live,
                "running",
                &json!({ "pid": std::process::id(), "pid_started_at": "0", "heartbeat_at": stale_hb }),
                None,
            )
            .expect("update mismatched start");
        check_relaunch_allowed(&f.store, plan_id, now)
            .expect("mismatched start time on live pid must count as dead");

        // Drop guard marks job failed on both panic unwind and early return and allows relaunch.
        let shared = Shared::default();
        let panic_job = f
            .store
            .create_launch_job(
                plan_id,
                std::process::id(),
                offrig_core::proc::own_start_time().as_deref(),
                now,
            )
            .expect("panic job");
        // Panic WITHOUT unfinished create_pod leaves step=stopped and unblocks relaunch.
        let db_path = f.ctx.project.join(".offrig").join("offrig.db");
        run_launch_with(
            &db_path,
            &shared,
            plan_id,
            panic_job,
            |_| -> Result<Value> {
                panic!("simulated launch panic");
            },
        );
        assert_eq!(
            f.store.job(panic_job).expect("r").expect("j").state,
            "failed"
        );
        check_relaunch_allowed(&f.store, plan_id, now)
            .expect("panic without create_pod must unblock same-sidecar relaunch");

        // Early return before store error cleanly settles via drop guard.
        run_launch_with(
            &f.dir.join("missing-dir").join("nope").join("db"),
            &shared,
            plan_id,
            panic_job,
            |_| unreachable!(),
        );
        assert!(!lock(&shared.cancels).contains_key(&plan_id));

        // Unfinished create_pod written by that job blocks relaunch even after pid dies
        // while the heartbeat is still fresh, and succeeds only once pid is gone AND
        // heartbeat is stale.
        let jc = f
            .store
            .journal(
                "create_pod",
                Some(plan_id),
                &json!({ "job_id": j_live, "pid": dead_pid }),
            )
            .expect("journal");
        f.store
            .update_job(
                j_live,
                "running",
                &json!({ "pid": dead_pid, "heartbeat_at": fresh_hb }),
                None,
            )
            .expect("update");
        assert!(check_relaunch_allowed(&f.store, plan_id, now).is_err());

        f.store
            .update_job(
                j_live,
                "running",
                &json!({ "pid": dead_pid, "heartbeat_at": stale_hb }),
                None,
            )
            .expect("update stale");
        check_relaunch_allowed(&f.store, plan_id, now)
            .expect("dead pid + stale hb allows relaunch");
        f.store
            .journal_outcome(jc, "abandoned")
            .expect("close journal");

        // Panic WITH an unfinished create_pod leaves create_pod unresolved and marks
        // failed_create_unknown, which blocks check_relaunch_allowed until list_pods searches.
        let unknown_job = f
            .store
            .create_launch_job(
                plan_id,
                std::process::id(),
                offrig_core::proc::own_start_time().as_deref(),
                now,
            )
            .expect("unknown job");
        let ujc = f
            .store
            .journal(
                "create_pod",
                Some(plan_id),
                &json!({ "job_id": unknown_job, "pid": std::process::id() }),
            )
            .expect("unknown journal");
        run_launch_with(
            &db_path,
            &shared,
            plan_id,
            unknown_job,
            |_| -> Result<Value> {
                panic!("simulated panic with create_pod");
            },
        );
        let uj = f.store.job(unknown_job).expect("r").expect("j");
        assert_eq!(uj.state, "failed");
        assert_eq!(uj.progress["step"], watchdog::FAILED_CREATE_UNKNOWN_STEP);
        assert!(f.store.unfinished_create_pod(plan_id).expect("r").is_some());
        assert!(
            check_relaunch_allowed(&f.store, plan_id, now).is_err(),
            "failed_create_unknown must refuse until list_pods search runs"
        );
        watchdog::check_relaunch_allowed(&f.store, plan_id, now, Some(&[]))
            .expect("empty list_pods search clears failed_create_unknown");
        f.store
            .journal_outcome(ujc, "abandoned: cleared in test")
            .expect("close ujc");
    }

    #[test]
    fn claim_or_terminate_deletes_pod_even_if_plan_reread_fails_after_refusal() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let f = Fixture::new("claim-reread-fail");
        let db_path = f.ctx.project.join(".offrig").join("offrig.db");
        let conn = rusqlite::Connection::open(&db_path).expect("conn");
        conn.execute_batch("DROP TABLE plans;").expect("drop plans");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let deletes = Arc::new(AtomicUsize::new(0));
        let del_srv = Arc::clone(&deletes);
        let handle = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                if line.starts_with("DELETE /pods/pod-dup ") {
                    del_srv.fetch_add(1, Ordering::SeqCst);
                }
                let _ = reader.get_mut().write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let rp = RunPod::new("test-key", &url, &format!("{url}/graphql"));
        let p = named_pod("pod-dup", "offrig-alpha-job");
        let err = claim_or_terminate_with(&f.store, &rp, 1, &p, |_pid, _id| {
            Err(Error::Refused(
                "attach_pod_conflict(pod_already_attached): conflict".into(),
            ))
        })
        .expect_err("must still return conflict refusal");
        assert!(matches!(err, Error::Refused(_)), "{err:?}");
        assert_eq!(
            deletes.load(Ordering::SeqCst),
            1,
            "failed plan re-read after Refused must still fall through to delete pod"
        );
        let _ = handle.join();
    }

    #[test]
    fn job_copy_and_job_exec_reject_unconfined_paths_and_scp_injection_before_store_or_runpod() {
        let f = Fixture::new("confine-ops");
        let db_path = f.ctx.project.join(".offrig").join("offrig.db");
        let outside = f.dir.join("outside.txt");
        std::fs::write(&outside, b"secret").expect("outside");

        for bad in [
            Path::new("../outside.txt"),
            outside.as_path(),
            Path::new("-oProxyCommand=echo"),
            Path::new("--foo"),
            Path::new("evilhost:payload"),
        ] {
            assert!(matches!(
                job_copy(&f.ctx, &db_path, true, bad, "in.txt", None),
                Err(Error::Refused(_))
            ));
            assert!(matches!(
                job_copy(&f.ctx, &db_path, false, bad, "out.txt", None),
                Err(Error::Refused(_))
            ));
            assert!(matches!(
                job_exec(
                    &f.ctx,
                    &db_path,
                    &ExecRequest {
                        action: "status",
                        name: Some("train"),
                        command: None,
                        tail_lines: 10,
                        plan_id: None,
                        timeout_secs: None,
                        save_log: Some(bad),
                    }
                ),
                Err(Error::Refused(_))
            ));
        }
    }

    #[test]
    fn progress_push_records_persistence_warning_when_jobs_table_fails() {
        let f = Fixture::new("progress-persist-err");
        let db_path = f.ctx.project.join(".offrig").join("offrig.db");
        let conn = rusqlite::Connection::open(&db_path).expect("conn");
        conn.execute_batch("DROP TABLE jobs;").expect("drop jobs");

        let mut progress = Progress {
            store: &f.store,
            job: 42,
            v: json!({"step": "booting"}),
            gpu_types: vec![],
            max_price_hr: 1.0,
            min_cuda: None,
            planned_gpu_count: 1,
        };
        progress.push();
        let warns = persist::read_progress_warnings(&progress.v);
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert!(
            warns[0].contains("updating launch job 42 progress"),
            "{warns:?}"
        );
    }

    #[test]
    fn terminate_unclaimed_pod_surfaces_journal_persistence_warnings_in_outcome() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let f = Fixture::new("dup-journal-err");
        let db_path = f.ctx.project.join(".offrig").join("offrig.db");
        let conn = rusqlite::Connection::open(&db_path).expect("conn");
        conn.execute_batch("DROP TABLE journal;")
            .expect("drop journal");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let handle = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                let _ = reader.get_mut().write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let rp = RunPod::new("test-key", &url, &format!("{url}/graphql"));
        let (deleted, outcome) =
            terminate_unclaimed_pod(&f.store, &rp, 1, "pod-dup-2", None, "duplicate test")
                .expect("delete still succeeds");
        assert!(deleted);
        assert!(
            outcome.contains("terminated pod pod-dup-2")
                && outcome.contains("persistence warnings:")
                && outcome.contains("journaling duplicate pod termination for pod-dup-2"),
            "{outcome}"
        );
        let _ = handle.join();
    }

    #[test]
    fn launch_guard_and_run_launch_with_log_persistence_errors_without_panicking() {
        let f = Fixture::new("launch-persist-err");
        let db_path = f.ctx.project.join(".offrig").join("offrig.db");
        let shared = Shared::default();
        let plan_id = f.planned("job");
        f.store.commit_plan(plan_id).expect("commit");
        let job_id = f.store.create_job(plan_id, "launch").expect("job");

        // Drop `jobs` and `journal` so both run_launch_with and LaunchJobGuard::drop
        // hit real SQLite persistence errors on Ok, Err, and panic paths.
        let conn = rusqlite::Connection::open(&db_path).expect("conn");
        conn.execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE jobs; DROP TABLE journal;")
            .expect("drop tables");

        // 1. Ok path fails to update_job
        run_launch_with(&db_path, &shared, plan_id, job_id, |_| {
            Ok(json!({"step": "ready"}))
        });
        assert!(!lock(&shared.cancels).contains_key(&plan_id));

        // 2. Err(Cancelled) path fails both store.job and store.update_job
        run_launch_with(&db_path, &shared, plan_id, job_id, |_| {
            Err(Error::Cancelled("cancelled in test".into()))
        });
        assert!(!lock(&shared.cancels).contains_key(&plan_id));

        // 3. Panic path triggers LaunchJobGuard::drop with failing unfinished_create_pod,
        //    failing job read, and failing update_job
        run_launch_with(&db_path, &shared, plan_id, job_id, |_| -> Result<Value> {
            panic!("simulated panic with broken tables");
        });
        assert!(!lock(&shared.cancels).contains_key(&plan_id));
    }

    #[test]
    fn terminate_unclaimed_pod_failure_path_and_shutdown_persistence_warnings() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let f = Fixture::new("dup-fail-and-sd");
        let db_path = f.ctx.project.join(".offrig").join("offrig.db");
        let shared = Shared::default();
        let plan_id = f.planned("job");
        f.store.commit_plan(plan_id).expect("commit");

        // Shutdown on committed pod-less plan closes cleanly without a rented pod.
        let conn = rusqlite::Connection::open(&db_path).expect("conn");
        conn.execute_batch("DROP TABLE settings;")
            .expect("drop settings");
        let sd = shutdown(&db_path, &shared, &f.ctx, plan_id, None).expect("shutdown ok");
        assert_eq!(sd["outcome"], "no pod was rented", "{sd}");

        // terminate_unclaimed_pod when delete_pod fails (500) and journal table is dropped
        conn.execute_batch("DROP TABLE journal;")
            .expect("drop journal");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let handle = std::thread::spawn(move || {
            for _ in 0..DUPLICATE_DELETE_ATTEMPTS {
                if let Ok((stream, _)) = listener.accept() {
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    let _ = reader.read_line(&mut line);
                    let _ = reader.get_mut().write_all(
                        b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail",
                    );
                }
            }
        });
        let rp = RunPod::new("test-key", &url, &format!("{url}/graphql"));
        let (deleted, outcome) =
            terminate_unclaimed_pod(&f.store, &rp, plan_id, "pod-500", None, "conflict")
                .expect("returns false + outcome");
        assert!(!deleted);
        assert!(
            outcome.contains("delete_failed:")
                && outcome.contains("persistence warnings:")
                && outcome.contains("journaling duplicate pod termination"),
            "{outcome}"
        );
        let _ = handle.join();
    }
}
