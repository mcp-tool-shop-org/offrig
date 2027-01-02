//! Cohesive domain submodules for the side-car's MCP tools and shared JSON/error helpers.

pub mod args;
pub mod launch;
pub mod memory;
pub mod planning;
pub mod status;
pub mod work;

use offrig_core::account;
use offrig_core::balances;
use offrig_core::cost;
use offrig_core::error::chain;
use offrig_core::store;
use rmcp::model::CallToolResult;
use serde_json::{Value, json};

/// A handoff in flight this long without progress is stale (shown by status, reaped
/// by the runner). One value, one predicate: `store::is_stale`.
pub(crate) const STALE_SECS: i64 = 1800;

/// A watchdog that has not reported in for this long is treated as dead.
pub(crate) const WATCHDOG_STALE_SECS: i64 = 180;

pub(crate) fn ok(mut v: Value) -> CallToolResult {
    if let Value::Object(m) = &mut v {
        m.insert("ok".into(), Value::Bool(true));
    }
    CallToolResult::structured(v)
}

/// Whether a caller can reasonably try the same call again.
pub(crate) fn retryable_code(code: &str) -> bool {
    matches!(
        code,
        "no_capacity" | "pod_not_ready" | "timeout" | "network" | "ssh" | "model_server"
    )
}

pub(crate) fn error_result(
    code: &str,
    retryable: bool,
    error: String,
    next_action: String,
) -> CallToolResult {
    CallToolResult::structured_error(json!({
        "ok": false,
        "code": code,
        "error": offrig_core::trace::redact(&error),
        "next_action": next_action,
        "retryable": retryable,
    }))
}

/// Errors are results the agent can act on, never protocol errors. Every one carries
/// a stable machine `code`, the message in `error`, the hint in `next_action` and
/// whether a retry can help.
pub(crate) fn fail(
    code: &str,
    error: impl Into<String>,
    next_action: impl Into<String>,
) -> CallToolResult {
    error_result(code, retryable_code(code), error.into(), next_action.into())
}

/// A failure from the library: the code and retryability come from the error.
pub(crate) fn fail_err(e: &offrig_core::Error, next_action: impl Into<String>) -> CallToolResult {
    error_result(e.code(), e.retryable(), chain(e), next_action.into())
}

/// A background task that panicked or was cancelled.
pub(crate) fn fail_internal(
    e: &dyn std::fmt::Display,
    next_action: impl Into<String>,
) -> CallToolResult {
    error_result("internal", true, e.to_string(), next_action.into())
}

/// A router failure that arrived as plain text, as a structured result.
pub(crate) fn router_failure(r: &CallToolResult) -> CallToolResult {
    let text = r
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join(" ");
    error_result(
        "invalid_input",
        false,
        if text.is_empty() {
            "the arguments could not be read".into()
        } else {
            text
        },
        "check the arguments against the tool's schema".into(),
    )
}

pub(crate) fn budget_json(b: &store::Budget) -> Value {
    json!({
        "cap": round2(b.cap),
        "committed": round2(b.committed),
        // Spent and remaining can carry a sub-cent OpenRouter amount; round4 shows it
        // exactly instead of rounding it away, and is unchanged for a whole number of
        // cents (Issue #35).
        "spent": round4(b.spent),
        "remaining": round4(b.remaining),
    })
}

/// `budget_json`, plus `floor` (`Budget::floor`: spent + committed, the lowest the cap
/// can be set). Kept separate from `budget_json` so callers whose `"budget"` object is
/// pinned to its existing four keys (`offrig_launch`, `offrig_plan`) are unaffected;
/// `offrig_status`'s own `"budget"` uses this one (Issue #35).
pub(crate) fn budget_json_with_floor(b: &store::Budget) -> Value {
    let mut v = budget_json(b);
    v["floor"] = json!(round4(b.floor()));
    v
}

/// One provider's budget with the balance the provider itself reports, or "unknown"
/// and why. The balance is a reading, never a cap; no tool can set either.
pub(crate) fn provider_budget_json(
    b: &store::Budget,
    source: store::CapSource,
    balance: Option<f64>,
    why_unknown: &str,
) -> Value {
    let mut v = budget_json_with_floor(b);
    // Where the cap comes from: its own, the overall one, or nowhere ("not set").
    v["cap_source"] = json!(source.as_str());
    v["balance"] = match balance {
        Some(x) => json!(round2(x)),
        None => json!("unknown"),
    };
    if balance.is_none() {
        // A code, never the provider's free text.
        v["balance_note"] = json!(balances::unknown_code(why_unknown));
    }
    if let Some(x) = balance
        && b.cap > x + 1e-9
    {
        v["warning"] = json!(format!(
            "the cap ${:.2} is above the ${:.2} the provider reports",
            b.cap, x
        ));
    }
    v
}

/// One provider's caps across the known projects, with the account's balance.
pub(crate) fn account_json(t: &account::AccountTotals, balance: Option<f64>) -> Value {
    let mut v = json!({
        "projects": t.projects,
        "caps": round2(t.caps),
        "committed": round2(t.committed),
        "spent": round2(t.spent),
        "unspent": round2(t.unspent),
        "balance": match balance { Some(x) => json!(round2(x)), None => json!("unknown") },
        "notes": t.note_codes(),
    });
    if let Some(x) = balance
        && t.unspent > x + 1e-9
    {
        v["warning"] = json!(format!(
            "{} caps across projects promise ${:.2} unspent but the account holds ${x:.2}",
            t.provider, t.unspent
        ));
    }
    v
}

pub(crate) fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// `round2`, to four decimal places: a sub-cent OpenRouter spend (e.g. $0.006) is
/// shown exactly rather than rounded to the nearest cent (Issue #35). Identical to
/// `round2` for any amount that is already a whole number of cents.
pub(crate) fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

pub(crate) fn record_json(r: &store::Record) -> Value {
    json!({
        "id": r.id,
        "kind": r.kind.as_str(),
        "body": r.body,
        "source": r.source,
        "author": r.author,
        "task_id": r.task_id,
        "date": cost::date_utc(r.created_at),
    })
}

pub(crate) fn handoff_json(h: &store::Handoff, now: i64) -> Value {
    json!({
        "id": h.id,
        "role": h.role_id,
        "mission": h.mission,
        "acceptance": h.acceptance,
        "scope": h.scope,
        "depends_on": h.depends_on,
        "state": h.state.as_str(),
        "stale": store::is_stale(h, now, STALE_SECS),
        "attempts": h.attempts,
    })
}

pub(crate) fn when(unix: i64) -> String {
    let secs = unix.rem_euclid(86_400);
    format!(
        "{} {:02}:{:02} UTC",
        cost::date_utc(unix),
        secs / 3600,
        (secs % 3600) / 60
    )
}
