//! MCP tool parameter structs and JSON schemas.

use rmcp::schemars;
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct OffersArgs {
    /// GPUs per pod. 4 is the frontier tier (4x RTX PRO 6000), 1 the medium tier.
    pub gpu_count: u32,
    /// Only offers with at least this much VRAM in total, in GB.
    #[serde(default)]
    pub min_vram_gb: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PlanArgs {
    /// Profile name from offrig's config: small, medium or frontier.
    pub profile: String,
    /// The most hours this session may run. The plan is priced at this worst case.
    pub max_hours: f64,
    /// What the session is for, kept with the plan.
    #[serde(default)]
    pub note: Option<String>,
    /// The most the pod may cost, in total $/hr for all its GPUs (the figure
    /// offrig_offers prints). Offers above it are left out of the plan, which also keeps
    /// it off the pricier fallback cards, and the worst case is priced from
    /// min(max_price_hr, the dearest listed price left) instead of the profile's top.
    #[serde(default)]
    pub max_price_hr: Option<f64>,
    /// Rent only the profile's first GPU family, never the fallback cards. The two RTX
    /// PRO 6000 Blackwell editions count as one family; other cards are each their own.
    /// Refused if that family has none free.
    #[serde(default)]
    pub no_fallback: Option<bool>,
    /// How many minutes the launch may keep retrying when the plan's GPUs have no
    /// capacity, renting nothing while it waits. Stored with the plan. Default: the
    /// profile's wait (the job profile waits 20 minutes). 0 fails at once. The wait is
    /// cut to the time the plan has left (less a five-minute reserve), so it never
    /// outlasts the plan's deadline, and waiting does not add to the worst case.
    #[serde(default)]
    pub wait_minutes: Option<u32>,
    /// The pod's container disk in GB, replacing the profile's `container_disk_gb` for
    /// this plan (1 to 2000). The container disk is local to the host and usually far
    /// faster than /workspace, which can be a slow network filesystem. It is not part of
    /// the plan's worst case: offrig prices GPU time only.
    #[serde(default)]
    pub container_disk_gb: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SearchArgs {
    /// Words to look for. Identifiers, paths and error text match well.
    pub query: String,
    /// Restrict to one kind: brief, constraint, decision, fact or checkpoint.
    #[serde(default)]
    pub kind: Option<String>,
    /// Restrict to records tied to one handoff id.
    #[serde(default)]
    pub task_id: Option<i64>,
    /// At most this many results (default 8, max 50).
    #[serde(default)]
    pub limit: Option<usize>,
    /// keyword (words must match) or hybrid (keywords and meaning, fused). Default:
    /// hybrid when the project has an index (`offrig index`), keyword otherwise. The
    /// reply says which ran. hybrid without an index is an error, not a keyword search.
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RecordArgs {
    /// brief (what the project is), constraint (a binding rule, always shown to
    /// every handoff), decision (what was chosen and why), fact (something verified,
    /// with a source), or checkpoint (where a handoff stands).
    pub kind: String,
    /// The record itself: one fact, decision or rule per record.
    pub body: String,
    /// Who or what wrote it, e.g. "claude-code" or a model name.
    pub author: String,
    /// Where it came from: a file, URL, commit or handoff id.
    #[serde(default)]
    pub source: Option<String>,
    /// The handoff this belongs to, if any.
    #[serde(default)]
    pub task_id: Option<i64>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// The active record this replaces. Required when it contradicts one.
    #[serde(default)]
    pub supersedes: Option<i64>,
    /// Why it replaces the old record. Required with `supersedes`.
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct HandoffArgs {
    /// add, list, roles (available role ids), preview (render a role block), output (a
    /// handoff's best result, its checks and turns; also written to
    /// .offrig/out/handoff-<id>.md), or a state change for handoff_id: complete (its
    /// acceptance check passed), invalid (the check failed), violation (it changed files
    /// outside its scope), fail, or retry (back to dispatched; from review the reason is
    /// the feedback the runner revises against; needs override_reason when blocked).
    pub action: String,
    /// complete, invalid, violation, fail, retry: which handoff.
    #[serde(default)]
    pub handoff_id: Option<i64>,
    /// invalid, violation, fail, retry: why (kept in the handoff's history). Required
    /// for those; complete defaults to "acceptance check met".
    #[serde(default)]
    pub reason: Option<String>,
    /// retry from invalid or violation: the override, recorded as such.
    #[serde(default)]
    pub override_reason: Option<String>,
    /// add, preview: the role id (Role OS id or a built-in game role).
    #[serde(default)]
    pub role: Option<String>,
    /// add: what to do, in one paragraph.
    #[serde(default)]
    pub mission: Option<String>,
    /// add: how to tell it is done (a test command or a checkable statement).
    #[serde(default)]
    pub acceptance: Option<String>,
    /// add: paths the handoff may change; anything else is a violation.
    #[serde(default)]
    pub scope: Vec<String>,
    /// add: handoff ids that must complete first.
    #[serde(default)]
    pub depends_on: Vec<i64>,
    /// add: deterministic checks the runner evaluates on every turn, each an object
    /// with a "check" field: {"check":"heading","text":"Verbs"},
    /// {"check":"items","heading":"Verbs","min":3}, {"check":"contains","text":"x","min":1},
    /// {"check":"absent","text":"TODO"}, {"check":"words","min":200,"max":900}.
    /// A failed check drives a revision turn that quotes it.
    #[serde(default)]
    pub checks: Vec<Value>,
    /// add: the checks fully cover the acceptance check, so passing them completes the
    /// handoff without review. Leave false when any part needs judgement.
    #[serde(default)]
    pub accept_on_checks: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LaunchArgs {
    /// A plan from offrig_plan. Launching spends money up to the plan's worst case.
    pub plan_id: i64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RunArgs {
    /// A launched plan whose job reports ready.
    pub plan_id: i64,
    /// Keep the pod when the queue runs dry (for example, to send review feedback back
    /// to it). By default the runner shuts the pod down so it stops billing.
    #[serde(default)]
    pub keep_pod: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JobArgs {
    /// The job_id offrig_launch returned.
    #[serde(default)]
    pub job_id: Option<i64>,
    /// Or the plan whose launch job to show.
    #[serde(default)]
    pub plan_id: Option<i64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AskArgs {
    /// The handoff this turn works on.
    pub handoff_id: i64,
    /// What to do in this turn.
    pub instruction: String,
    /// A model on the pod; defaults to the profile's first model.
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExecArgs {
    /// start, status, stop or run.
    pub action: String,
    /// start, status, stop: the job's name, 1-40 letters, digits, - or _. It names the
    /// log on the pod. Not used by run.
    #[serde(default)]
    pub name: Option<String>,
    /// start: the bash command, run detached in /workspace/job on the pod. run: a short
    /// bash command, run now in /workspace/job and waited for.
    #[serde(default)]
    pub command: Option<String>,
    /// action=status: how many log lines to return (default 40, max 400). Progress bars
    /// redrawn with carriage returns are collapsed to their last frame.
    #[serde(default)]
    pub tail: Option<u32>,
    /// action=run: seconds before the command is ended (default 30, at most 120).
    #[serde(default)]
    pub timeout_secs: Option<u32>,
    /// action=status: also copy the job's whole log to this local file (absolute, or
    /// relative to the project), exactly as the job wrote it. Parent folders are created.
    #[serde(default)]
    pub save_log: Option<String>,
    /// The job plan whose pod to act on. Optional with exactly one open job plan;
    /// required with several (the refusal lists them).
    #[serde(default)]
    pub plan_id: Option<i64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CopyArgs {
    /// A local file or directory (absolute, or relative to the project).
    pub local: String,
    /// A pod path; relative paths are under /workspace/job.
    pub pod: String,
    /// The job plan whose pod to act on. Optional with exactly one open job plan;
    /// required with several (the refusal lists them).
    #[serde(default)]
    pub plan_id: Option<i64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CompleteArgs {
    /// The OpenRouter model id; only approved models are accepted (moonshotai/kimi-k3).
    pub model: String,
    /// The system prompt as text.
    #[serde(default)]
    pub system: Option<String>,
    /// Or the system prompt from a file inside the project.
    #[serde(default)]
    pub system_file: Option<String>,
    /// The user message as text.
    #[serde(default)]
    pub user: Option<String>,
    /// Files inside the project appended to the user message, in order.
    #[serde(default)]
    pub user_files: Vec<String>,
    /// The cap on generated tokens, reasoning and answer together. The worst case is
    /// priced from it.
    pub max_tokens: u64,
    /// minimal, low, medium or high.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// 0 to 2.
    #[serde(default)]
    pub temperature: Option<f64>,
    /// Where to write the answer, relative to the project (default
    /// .offrig/out/completion-<id>.md).
    #[serde(default)]
    pub out: Option<String>,
    /// Pin the call to one named provider (as OpenRouter lists it, e.g. "Relace"), for a
    /// reproducible arrangement: the worst case is priced from that provider's own price
    /// (not the dearest across providers), and only that provider may serve the call
    /// (no fallback). Refused if the provider does not list the model, or the string is
    /// empty or whitespace-only. Omit for the previous behavior (the dearest provider).
    #[serde(default)]
    pub provider: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ShutdownArgs {
    /// The plan whose pod to terminate.
    pub plan_id: i64,
    /// Required to terminate while handoffs are still in flight (recorded).
    #[serde(default)]
    pub reason: Option<String>,
}
