//! `offrig_ask`, `offrig_exec`, `offrig_put`, `offrig_get`, and `offrig_complete` tool implementations.

use std::path::PathBuf;
use std::sync::Arc;

use rmcp::model::CallToolResult;
use serde_json::json;

use crate::Sidecar;
use crate::complete;
use crate::ops;
use crate::tools::args::{AskArgs, CompleteArgs, CopyArgs, ExecArgs};
use crate::tools::{fail, fail_err, fail_internal, ok};

impl Sidecar {
    pub(crate) async fn copy(&self, a: CopyArgs, upload: bool) -> CallToolResult {
        let (ctx, db) = (Arc::clone(&self.ctx), self.db_path());
        let local = PathBuf::from(&a.local);
        let res = tokio::task::spawn_blocking(move || {
            ops::job_copy(&ctx, &db, upload, &local, &a.pod, a.plan_id)
        })
        .await;
        match res {
            Ok(Ok(v)) => ok(v),
            Ok(Err(e)) => fail_err(&e, "check the paths; the pod bills until shutdown"),
            Err(e) => fail_internal(&e, "retry"),
        }
    }

    pub(crate) async fn handle_ask(&self, a: AskArgs) -> CallToolResult {
        if a.instruction.trim().is_empty() {
            return fail(
                "invalid_input",
                "instruction is empty",
                "say what this turn should do",
            );
        }
        let (ctx, db, shared) = (
            Arc::clone(&self.ctx),
            self.db_path(),
            Arc::clone(&self.shared),
        );
        let res = tokio::task::spawn_blocking(move || {
            ops::ask(&ctx, &db, &shared, a.handoff_id, &a.instruction, a.model)
        })
        .await;
        match res {
            Ok(Ok(mut v)) => {
                v["next_action"] = json!(
                    "check the reply against the acceptance check; record a checkpoint (offrig_memory_record kind=checkpoint task_id=<id>); mark the handoff complete or invalid"
                );
                ok(v)
            }
            Ok(Err(e)) => fail_err(
                &e,
                "if no session is running, launch a plan; otherwise follow the error",
            ),
            Err(e) => fail_internal(&e, "retry"),
        }
    }

    pub(crate) async fn handle_exec(&self, a: ExecArgs) -> CallToolResult {
        let (ctx, db) = (Arc::clone(&self.ctx), self.db_path());
        let save_log = a.save_log.as_deref().map(PathBuf::from);
        let ran = a.action == "run";
        let res = tokio::task::spawn_blocking(move || {
            ops::job_exec(
                &ctx,
                &db,
                &ops::ExecRequest {
                    action: &a.action,
                    name: a.name.as_deref(),
                    command: a.command.as_deref(),
                    tail_lines: a.tail.unwrap_or(40).min(400),
                    plan_id: a.plan_id,
                    timeout_secs: a.timeout_secs,
                    save_log: save_log.as_deref(),
                },
            )
        })
        .await;
        match res {
            Ok(Ok(mut v)) => {
                v["next_action"] = json!(if ran {
                    "the command has finished; offrig_get the results, then offrig_shutdown when the work is done"
                } else {
                    "follow with offrig_exec action=status; offrig_get the results, then offrig_shutdown"
                });
                ok(v)
            }
            Ok(Err(e)) => fail_err(&e, "follow the error; the pod bills until shutdown"),
            Err(e) => fail_internal(&e, "retry"),
        }
    }

    pub(crate) async fn handle_complete(&self, a: CompleteArgs) -> CallToolResult {
        let (ctx, db) = (Arc::clone(&self.ctx), self.db_path());
        let ask = complete::Ask {
            model: a.model,
            system: a.system,
            system_file: a.system_file,
            user: a.user,
            user_files: a.user_files,
            max_tokens: a.max_tokens,
            reasoning_effort: a.reasoning_effort,
            temperature: a.temperature,
            out: a.out,
            provider: a.provider,
        };
        let res = tokio::task::spawn_blocking(move || complete::complete(&ctx, &db, ask)).await;
        match res {
            // A failed call after the commit: an error result that still says what was charged.
            Ok(Ok(mut v)) if v.get("failed").is_some() => {
                v["ok"] = json!(false);
                CallToolResult::structured_error(v)
            }
            Ok(Ok(v)) => ok(v),
            Ok(Err(e)) => fail_err(&e, "nothing was spent; fix the cause and call again"),
            Err(e) => fail_internal(
                &e,
                "check offrig_status: a completion may still hold its worst case",
            ),
        }
    }
}
