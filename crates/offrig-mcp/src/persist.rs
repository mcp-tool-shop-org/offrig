//! Structured persistence error logging and warning surfacing.
//!
//! SQLite/state persistence failures in background or best-effort paths must never be
//! silently discarded (`let _ = store...` / `.ok()`). Instead, callers either propagate
//! them with `?` or record them through these helpers so they are logged to stderr (never
//! stdout, which carries the MCP JSON-RPC protocol) and surfaced in structured JSON.

use offrig_core::error::chain;
use serde_json::{Value, json};

/// Maximum number of distinct persistence warnings kept on a single progress JSON object
/// so repeated ticks against a locked database cannot grow the job row without bound.
const MAX_PROGRESS_WARNINGS: usize = 16;

/// Format a redacted persistence warning message.
pub(crate) fn format_warning(context: &str, detail: &dyn std::fmt::Display) -> String {
    format!(
        "{context}: {}",
        offrig_core::trace::redact(&detail.to_string())
    )
}

/// Log an `offrig_core::Error` persistence failure to stderr and return the formatted warning.
pub(crate) fn log_error(context: &str, err: &offrig_core::Error) -> String {
    let msg = format_warning(context, &chain(err));
    eprintln!("offrig-mcp persistence warning: {msg}");
    msg
}

/// Log any displayable persistence failure to stderr and return the formatted warning.
pub(crate) fn log_display(context: &str, err: &dyn std::fmt::Display) -> String {
    let msg = format_warning(context, err);
    eprintln!("offrig-mcp persistence warning: {msg}");
    msg
}

/// Log an `offrig_core::Error` persistence failure and append it to `warnings` (deduplicated).
pub(crate) fn record_error(warnings: &mut Vec<String>, context: &str, err: &offrig_core::Error) {
    let msg = log_error(context, err);
    push_unique(warnings, msg);
}

/// Log any displayable persistence failure and append it to `warnings` (deduplicated).
pub(crate) fn record_display(
    warnings: &mut Vec<String>,
    context: &str,
    err: &dyn std::fmt::Display,
) {
    let msg = log_display(context, err);
    push_unique(warnings, msg);
}

fn push_unique(warnings: &mut Vec<String>, msg: String) {
    if !warnings.contains(&msg) {
        warnings.push(msg);
    }
}

/// Append a persistence warning into `progress["persistence_warnings"]` (deduplicated and bounded).
pub(crate) fn push_progress_warning(progress: &mut Value, msg: String) {
    let Some(obj) = progress.as_object_mut() else {
        return;
    };
    let entry = obj
        .entry("persistence_warnings")
        .or_insert_with(|| json!([]));
    if !entry.is_array() {
        *entry = json!([]);
    }
    if let Some(arr) = entry.as_array_mut() {
        let val = Value::String(msg);
        if !arr.contains(&val) && arr.len() < MAX_PROGRESS_WARNINGS {
            arr.push(val);
        }
    }
}

/// Extract any `persistence_warnings` strings stored on a JSON object (such as job progress).
pub(crate) fn read_progress_warnings(progress: &Value) -> Vec<String> {
    progress["persistence_warnings"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Attach `"persistence_warnings"` to `target` when `warnings` is non-empty.
pub(crate) fn attach_warnings(target: &mut Value, warnings: &[String]) {
    if warnings.is_empty() {
        return;
    }
    if let Some(obj) = target.as_object_mut() {
        obj.insert("persistence_warnings".into(), json!(warnings));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_warnings_deduplicate_and_extract() {
        let mut progress = json!({"step": "running"});
        push_progress_warning(&mut progress, "save rate: sqlite busy".into());
        push_progress_warning(&mut progress, "save rate: sqlite busy".into());
        push_progress_warning(&mut progress, "save self_stop: disk full".into());

        let read = read_progress_warnings(&progress);
        assert_eq!(
            read,
            vec![
                "save rate: sqlite busy".to_string(),
                "save self_stop: disk full".to_string()
            ]
        );

        let mut reply = json!({"ok": true});
        attach_warnings(&mut reply, &read);
        assert_eq!(
            reply["persistence_warnings"].as_array().map(Vec::len),
            Some(2)
        );
    }

    #[test]
    fn empty_warnings_are_not_attached_and_errors_are_recorded_uniquely() {
        let mut reply = json!({"ok": true});
        attach_warnings(&mut reply, &[]);
        assert!(reply.get("persistence_warnings").is_none());

        let mut warnings = Vec::new();
        let err = offrig_core::Error::Refused("sqlite busy".into());
        record_error(&mut warnings, "update job", &err);
        record_error(&mut warnings, "update job", &err);
        record_display(&mut warnings, "open store", &"permission denied");
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("update job"));
        assert!(warnings[1].contains("open store"));
    }
}
