//! `offrig_memory_search`, `offrig_memory_record`, and `offrig_handoffs` tool implementations.

use offrig_core::cost;
use offrig_core::index;
use offrig_core::roles;
use offrig_core::store::{Kind, NewHandoff, NewRecord, Query, State};
use rmcp::model::CallToolResult;
use serde_json::json;

use crate::Sidecar;
use crate::runner;
use crate::tools::args::{HandoffArgs, RecordArgs, SearchArgs};
use crate::tools::{fail, fail_err, fail_internal, handoff_json, ok, record_json};

impl Sidecar {
    /// Embed records written since the last embed pass, when the project has an index.
    /// Best effort: an embed server that is down leaves the chunk for the next
    /// `offrig index`, and the record is searchable by keywords meanwhile.
    pub(crate) async fn embed_new_records(&self) -> bool {
        let pending = self
            .with_store(|s| {
                Ok(if s.has_embeddings()? {
                    Some((index::index_model(s)?, s.unembedded(index::BATCH)?))
                } else {
                    None
                })
            })
            .await;
        let Ok(Some((model, todo))) = pending else {
            return false;
        };
        if todo.is_empty() {
            return false;
        }
        let texts: Vec<String> = todo.iter().map(|(_, t)| t.clone()).collect();
        let vecs = tokio::task::spawn_blocking(move || {
            index::embed_call(
                &index::embed_client()?,
                &model,
                index::Task::Document,
                &texts,
            )
        })
        .await;
        let Ok(Ok(vecs)) = vecs else { return false };
        let dim = vecs.first().map_or(0, Vec::len);
        let rows: Vec<(i64, Vec<i8>, f32)> = todo
            .iter()
            .zip(&vecs)
            .map(|((id, _), v)| {
                let (q, scale) = index::quantize(v);
                (*id, q, scale)
            })
            .collect();
        self.with_store(move |s| {
            index::check_dim(s, dim)?;
            s.put_embeddings(&index::index_model(s)?, dim, &rows)
        })
        .await
        .is_ok()
    }

    pub(crate) async fn handle_memory_search(&self, a: SearchArgs) -> CallToolResult {
        let kind = match a.kind.as_deref().map(Kind::parse).transpose() {
            Ok(k) => k,
            Err(e) => {
                return fail_err(
                    &e,
                    "omit kind or use brief, constraint, decision, fact or checkpoint",
                );
            }
        };
        let requested = match a.mode.as_deref() {
            None => None,
            Some("keyword") => Some(index::Mode::Keyword),
            Some("hybrid") => Some(index::Mode::Hybrid),
            Some(other) => {
                return fail_err(
                    &offrig_core::Error::Refused(format!("unknown search mode {other:?}")),
                    "use mode=keyword or mode=hybrid, or omit it",
                );
            }
        };
        let q = Query {
            text: a.query,
            kind,
            task_id: a.task_id,
            limit: a.limit.unwrap_or(8),
        };
        let planned = self
            .with_store(move |s| Ok((index::plan_mode(s, requested)?, index::index_model(s)?)))
            .await;
        let (mode, model) = match planned {
            Ok(p) => p,
            Err(e) => return fail_err(&e, "run `offrig index <paths>` first, or use mode=keyword"),
        };
        // The query embedding is a network call to the CPU-only embed server: made
        // outside the store lock, and never silently replaced by a keyword search.
        let qvec = if mode == index::Mode::Hybrid {
            let text = q.text.clone();
            let res = tokio::task::spawn_blocking(move || {
                index::embed_query(&index::embed_client()?, &model, &text)
            })
            .await;
            match res {
                Ok(Ok(v)) => Some(v),
                Ok(Err(e)) => return fail_err(&e, "start the embed server, or use mode=keyword"),
                Err(e) => return fail_internal(&e, "retry"),
            }
        } else {
            None
        };
        let found = self
            .with_store(move |s| match &qvec {
                Some(v) => index::search_with_vector(s, &q, v),
                None => index::search_records(s, &q, None),
            })
            .await;
        match found {
            Ok(rs) => {
                let n = rs.len();
                ok(json!({
                    "mode": mode.as_str(),
                    "results": rs.iter().map(record_json).collect::<Vec<_>>(),
                    "next_action": if n == 0 { "nothing recorded on this; record what you learn with offrig_memory_record" } else { "cite records by id when you rely on them" },
                }))
            }
            Err(e) => fail_err(
                &e,
                "simplify the query to a few plain words, or rebuild the index with `offrig index --rebuild`",
            ),
        }
    }

    pub(crate) async fn handle_memory_record(&self, a: RecordArgs) -> CallToolResult {
        let kind = match Kind::parse(&a.kind) {
            Ok(k) => k,
            Err(e) => {
                return fail_err(&e, "use brief, constraint, decision, fact or checkpoint");
            }
        };
        let new = NewRecord {
            kind: Some(kind),
            body: a.body,
            author: a.author,
            source: a.source,
            task_id: a.task_id,
            tags: a.tags,
            supersedes: a.supersedes,
            reason: a.reason,
        };
        let res = self.with_store(move |s| s.record(new)).await;
        match res {
            Ok(id) => {
                let embedded = self.embed_new_records().await;
                ok(
                    json!({"id": id, "kind": kind.as_str(), "embedded": embedded, "next_action": "cite it as #id; supersede it rather than contradict it"}),
                )
            }
            Err(e) => fail_err(
                &e,
                "search for the record it conflicts with, then supersede it with a reason",
            ),
        }
    }

    pub(crate) async fn handle_handoffs(&self, a: HandoffArgs) -> CallToolResult {
        let now = cost::now_unix();
        match a.action.as_str() {
            "add" => {
                let role = a.role.unwrap_or_default();
                let role_check = role.clone();
                let role_os = self.role_os();
                let loaded = tokio::task::spawn_blocking(move || {
                    roles::load(&role_check, role_os.as_deref())
                })
                .await;
                match loaded {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => {
                        return fail_err(
                            &e,
                            "call offrig_handoffs with action=roles for valid ids",
                        );
                    }
                    Err(e) => return fail_internal(&e, "retry"),
                }
                let checks = match offrig_core::checks::parse(&a.checks) {
                    Ok(c) => c,
                    Err(e) => return fail_err(&e, "fix that check and add again"),
                };
                let new = NewHandoff {
                    role_id: role,
                    mission: a.mission.unwrap_or_default(),
                    acceptance: a.acceptance.unwrap_or_default(),
                    scope: a.scope,
                    depends_on: a.depends_on,
                    checks,
                    accept_on_checks: a.accept_on_checks,
                };
                let res = self.with_store(move |s| s.add_handoff(new)).await;
                match res {
                    Ok(id) => ok(
                        json!({"id": id, "state": "pending", "next_action": "add the rest of the queue, or preview the role block"}),
                    ),
                    Err(e) => fail_err(&e, "fix the field named in the error and add again"),
                }
            }
            "list" => match self.with_store(|s| s.handoffs()).await {
                Ok(hs) => ok(json!({
                    "handoffs": hs.iter().map(|h| handoff_json(h, now)).collect::<Vec<_>>(),
                    "next_action": "work ready handoffs in order; dependencies gate the rest",
                })),
                Err(e) => fail_err(&e, "check the project database"),
            },
            "roles" => {
                let role_os = self.role_os();
                let ids = tokio::task::spawn_blocking(move || {
                    let mut ids: Vec<String> =
                        roles::builtin_ids().into_iter().map(String::from).collect();
                    if let Some(dir) = role_os {
                        let ex = dir.join("dossier").join("examples");
                        if let Ok(rd) = std::fs::read_dir(&ex) {
                            let mut ros: Vec<String> = rd
                                .flatten()
                                .filter_map(|e| {
                                    e.path()
                                        .file_stem()
                                        .map(|s| s.to_string_lossy().into_owned())
                                })
                                .collect();
                            ros.sort();
                            ids.extend(ros);
                        }
                    }
                    ids
                })
                .await;
                match ids {
                    Ok(ids) => ok(
                        json!({"roles": ids, "role_os": self.ctx.base.role_os_dir, "next_action": "preview one before queuing work for it"}),
                    ),
                    Err(e) => fail_internal(&e, "retry"),
                }
            }
            "preview" => {
                let id = a.role.unwrap_or_default();
                let id_for_load = id.clone();
                let role_os = self.role_os();
                let loaded = tokio::task::spawn_blocking(move || {
                    roles::load(&id_for_load, role_os.as_deref())
                })
                .await;
                match loaded {
                    Ok(Ok(r)) => {
                        let block = roles::render(&r);
                        ok(json!({
                            "role": id,
                            "origin": r.origin,
                            "ideal_source": r.dossier.ideal_source,
                            "fingerprint": roles::fingerprint(&block),
                            "block": block,
                            "next_action": "queue work for this role with action=add",
                        }))
                    }
                    Ok(Err(e)) => fail_err(&e, "call action=roles for valid ids"),
                    Err(e) => fail_internal(&e, "retry"),
                }
            }
            "output" => {
                let Some(id) = a.handoff_id else {
                    return fail(
                        "invalid_input",
                        "output needs handoff_id",
                        "pass the handoff's id from action=list",
                    );
                };
                let res = self
                    .with_store(move |s| {
                        let h = s.handoff(id)?;
                        let outs = s.outputs(id)?;
                        let why = s.events(id)?.into_iter().last().map(|e| e.2);
                        Ok((h, outs, why))
                    })
                    .await;
                let (h, outs, why) = match res {
                    Ok((Some(h), o, w)) => (h, o, w),
                    Ok((None, ..)) => {
                        return fail("not_found", format!("no handoff {id}"), "list the queue");
                    }
                    Err(e) => return fail_err(&e, "check the project database"),
                };
                let Some(best) = offrig_core::runner::best(&outs) else {
                    return fail(
                        "not_ready",
                        format!("handoff {id} has no output yet"),
                        "run the queue with offrig_run",
                    );
                };
                // Harvest the result to a file the agent can read and commit.
                let dir = self.project.join(".offrig").join("out");
                let file = dir.join(format!("handoff-{id}.md"));
                let file_for_write = file.clone();
                let body_for_write = best.body.clone();
                let written = tokio::task::spawn_blocking(move || {
                    std::fs::create_dir_all(&dir).is_ok()
                        && offrig_core::fsutil::ensure_offrig_ignore(&dir).is_ok()
                        && std::fs::write(&file_for_write, &body_for_write).is_ok()
                })
                .await
                .unwrap_or(false);
                ok(json!({
                    "id": id,
                    "state": h.state.as_str(),
                    "why": why,
                    "mission": h.mission,
                    "acceptance": h.acceptance,
                    "accept_on_checks": h.accept_on_checks,
                    "best_turn": best.turn,
                    "checks": best.outcomes,
                    "turns": outs.iter().map(|o| json!({
                        "turn": o.turn,
                        "passed": o.outcomes.iter().filter(|c| c.pass).count(),
                        "of": o.outcomes.len(),
                        "tokens": o.tokens,
                    })).collect::<Vec<_>>(),
                    "file": written.then(|| file.display().to_string()),
                    "body": best.body,
                    "body_is_untrusted_model_output": true,
                    "next_action": if h.state == State::Review {
                        "judge it against the acceptance check: action=complete, action=invalid with a reason, or action=retry with feedback as the reason"
                    } else {
                        "read it; record decisions or facts it settles with offrig_memory_record"
                    },
                }))
            }
            act @ ("complete" | "invalid" | "violation" | "fail" | "retry") => {
                let Some(id) = a.handoff_id else {
                    return fail(
                        "invalid_input",
                        format!("{act} needs handoff_id"),
                        "pass the handoff's id from action=list",
                    );
                };
                // A completion's reason is that its acceptance check passed; every other
                // outcome must say what went wrong, so the history can be acted on.
                let reason = match a.reason.as_deref().map(str::trim) {
                    Some(r) if !r.is_empty() => r.to_string(),
                    _ if act == "complete" => "acceptance check met".to_string(),
                    _ => {
                        return fail(
                            "invalid_input",
                            format!("{act} needs a reason"),
                            "pass reason: what failed, kept in the handoff's history",
                        );
                    }
                };
                let (to, ovr) = match act {
                    "complete" => (State::Complete, None),
                    "invalid" => (State::InvalidOutput, None),
                    "violation" => (State::OwnershipViolation, None),
                    "fail" => (State::Failed, None),
                    _ => (State::Dispatched, a.override_reason),
                };
                let res = self
                    .with_store(move |s| {
                        let from_review = s.handoff(id)?.is_some_and(|h| h.state == State::Review);
                        let h = s.transition(id, to, &reason, ovr.as_deref())?;
                        if from_review && to == State::Dispatched {
                            runner::record_feedback(s, id, &reason)?;
                        }
                        Ok(h)
                    })
                    .await;
                match res {
                    Ok(h) => ok(json!({
                        "id": h.id,
                        "state": h.state.as_str(),
                        "attempts": h.attempts,
                        "next_action": match h.state {
                            State::Complete => "record what it produced (decisions, facts), then take the next ready handoff",
                            State::InvalidOutput | State::OwnershipViolation => "blocked: fix the cause, then retry with override_reason",
                            _ => "a runner working the queue picks it up; otherwise offrig_run, or offrig_ask for one turn",
                        },
                    })),
                    Err(e) => fail_err(
                        &e,
                        "list the handoff to see its state; blocked ones need override_reason",
                    ),
                }
            }
            other => fail(
                "invalid_input",
                format!("unknown action {other:?}"),
                "use add, list, roles, preview, complete, invalid, violation, fail or retry",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use offrig_core::config::Config;
    use offrig_core::lanes::{LaneCtx, Registry};

    fn test_sidecar(name: &str, cfg: Config) -> (std::path::PathBuf, Sidecar) {
        let dir =
            std::env::temp_dir().join(format!("offrig-memory-unit-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let ctx = LaneCtx::new(cfg, &dir, Registry::at(dir.join("cfg")));
        let sidecar = Sidecar::new(&dir, ctx);
        (dir, sidecar)
    }

    fn body(res: CallToolResult) -> serde_json::Value {
        res.structured_content.expect("structured")
    }

    #[tokio::test]
    async fn memory_search_and_record_cover_validation_and_keyword_paths() {
        let (dir, sidecar) = test_sidecar("search-record", Config::default());

        // Invalid kind & mode on search
        let bad_kind = body(
            sidecar
                .handle_memory_search(SearchArgs {
                    query: "gpu".into(),
                    kind: Some("bogus".into()),
                    task_id: None,
                    limit: None,
                    mode: None,
                })
                .await,
        );
        assert_eq!(bad_kind["ok"], false);

        let bad_mode = body(
            sidecar
                .handle_memory_search(SearchArgs {
                    query: "gpu".into(),
                    kind: None,
                    task_id: None,
                    limit: None,
                    mode: Some("semantic-only".into()),
                })
                .await,
        );
        assert_eq!(bad_mode["ok"], false);

        // Hybrid without an index returns structured error
        let no_index = body(
            sidecar
                .handle_memory_search(SearchArgs {
                    query: "gpu".into(),
                    kind: None,
                    task_id: None,
                    limit: None,
                    mode: Some("hybrid".into()),
                })
                .await,
        );
        assert_eq!(no_index["ok"], false);

        // Keyword search on empty store -> empty results
        let empty = body(
            sidecar
                .handle_memory_search(SearchArgs {
                    query: "nonexistent".into(),
                    kind: None,
                    task_id: None,
                    limit: Some(5),
                    mode: Some("keyword".into()),
                })
                .await,
        );
        assert_eq!(empty["ok"], true);
        assert_eq!(empty["mode"], "keyword");
        assert_eq!(empty["results"].as_array().map(Vec::len), Some(0));

        // Invalid record kind
        let bad_rec = body(
            sidecar
                .handle_memory_record(RecordArgs {
                    kind: "invalid_kind".into(),
                    body: "x".into(),
                    author: "tester".into(),
                    source: None,
                    task_id: None,
                    tags: vec![],
                    supersedes: None,
                    reason: None,
                })
                .await,
        );
        assert_eq!(bad_rec["ok"], false);

        // Fact without source is still recorded cleanly
        let no_src = body(
            sidecar
                .handle_memory_record(RecordArgs {
                    kind: "fact".into(),
                    body: "fact without explicit source".into(),
                    author: "tester".into(),
                    source: None,
                    task_id: None,
                    tags: vec![],
                    supersedes: None,
                    reason: None,
                })
                .await,
        );
        assert_eq!(no_src["ok"], true);

        // Valid decision record succeeds and is searchable
        let saved = body(
            sidecar
                .handle_memory_record(RecordArgs {
                    kind: "decision".into(),
                    body: "use blackwell cards for frontier jobs".into(),
                    author: "tester".into(),
                    source: Some("unit-test".into()),
                    task_id: None,
                    tags: vec!["gpu".into()],
                    supersedes: None,
                    reason: None,
                })
                .await,
        );
        assert_eq!(saved["ok"], true);
        assert_eq!(saved["embedded"], false);

        let found = body(
            sidecar
                .handle_memory_search(SearchArgs {
                    query: "blackwell".into(),
                    kind: Some("decision".into()),
                    task_id: None,
                    limit: None,
                    mode: None,
                })
                .await,
        );
        assert_eq!(found["ok"], true);
        assert_eq!(found["results"].as_array().map(Vec::len), Some(1));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handoffs_actions_cover_add_list_roles_preview_output_and_transitions() {
        let mut cfg = Config::default();
        let role_os_dir =
            std::env::temp_dir().join(format!("offrig-roleos-unit-{}", std::process::id()));
        let examples = role_os_dir.join("dossier").join("examples");
        let _ = std::fs::remove_dir_all(&role_os_dir);
        std::fs::create_dir_all(&examples).expect("examples");
        std::fs::write(examples.join("custom-example.md"), "# Custom Role\n").expect("role");
        cfg.role_os_dir = Some(role_os_dir.display().to_string());

        let (dir, sidecar) = test_sidecar("handoffs", cfg);

        let base_args = |action: &str| HandoffArgs {
            action: action.into(),
            handoff_id: None,
            reason: None,
            override_reason: None,
            role: None,
            mission: None,
            acceptance: None,
            scope: vec![],
            depends_on: vec![],
            checks: vec![],
            accept_on_checks: false,
        };

        // Unknown action
        assert_eq!(
            body(sidecar.handle_handoffs(base_args("bogus")).await)["code"],
            "invalid_input"
        );

        // roles lists builtins + role_os examples
        let roles_res = body(sidecar.handle_handoffs(base_args("roles")).await);
        assert_eq!(roles_res["ok"], true);
        let roles_list = roles_res["roles"].as_array().expect("roles");
        assert!(
            roles_list.iter().any(|v| v == "custom-example"),
            "{roles_list:?}"
        );
        let builtin = roles_list[0].as_str().expect("first role").to_string();

        // preview: bad role & valid builtin role
        let mut prev_bad = base_args("preview");
        prev_bad.role = Some("no-such-role-xyz".into());
        assert_eq!(body(sidecar.handle_handoffs(prev_bad).await)["ok"], false);

        let mut prev_ok = base_args("preview");
        prev_ok.role = Some(builtin.clone());
        let prev_body = body(sidecar.handle_handoffs(prev_ok).await);
        assert_eq!(prev_body["ok"], true);
        assert!(prev_body["block"].as_str().is_some());

        // add: bad role, bad check, missing acceptance, then valid
        let mut add_bad_role = base_args("add");
        add_bad_role.role = Some("no-such-role-xyz".into());
        assert_eq!(
            body(sidecar.handle_handoffs(add_bad_role).await)["ok"],
            false
        );

        let mut add_bad_check = base_args("add");
        add_bad_check.role = Some(builtin.clone());
        add_bad_check.checks = vec![json!({"check": "unknown_check"})];
        assert_eq!(
            body(sidecar.handle_handoffs(add_bad_check).await)["ok"],
            false
        );

        let mut add_no_acc = base_args("add");
        add_no_acc.role = Some(builtin.clone());
        add_no_acc.mission = Some("do work".into());
        assert_eq!(body(sidecar.handle_handoffs(add_no_acc).await)["ok"], false);

        let mut add_ok = base_args("add");
        add_ok.role = Some(builtin.clone());
        add_ok.mission = Some("draft summary".into());
        add_ok.acceptance = Some("summary has 3 bullets".into());
        let added = body(sidecar.handle_handoffs(add_ok).await);
        assert_eq!(added["ok"], true);
        let hid = added["id"].as_i64().expect("id");

        // list
        let listed = body(sidecar.handle_handoffs(base_args("list")).await);
        assert_eq!(listed["handoffs"].as_array().map(Vec::len), Some(1));

        // output: missing id, unknown id, no output yet
        assert_eq!(
            body(sidecar.handle_handoffs(base_args("output")).await)["code"],
            "invalid_input"
        );
        let mut out_missing = base_args("output");
        out_missing.handoff_id = Some(9999);
        assert_eq!(
            body(sidecar.handle_handoffs(out_missing).await)["code"],
            "not_found"
        );
        let mut out_empty = base_args("output");
        out_empty.handoff_id = Some(hid);
        assert_eq!(
            body(sidecar.handle_handoffs(out_empty).await)["code"],
            "not_ready"
        );

        // transitions: missing handoff_id, missing reason, invalid -> retry with override -> complete
        assert_eq!(
            body(sidecar.handle_handoffs(base_args("complete")).await)["code"],
            "invalid_input"
        );
        let mut inv_no_reason = base_args("invalid");
        inv_no_reason.handoff_id = Some(hid);
        assert_eq!(
            body(sidecar.handle_handoffs(inv_no_reason).await)["code"],
            "invalid_input"
        );

        // Move pending -> dispatched -> invalid -> retry (blocked without override) -> retry (with override) -> complete
        let mut to_dispatched = base_args("retry");
        to_dispatched.handoff_id = Some(hid);
        to_dispatched.reason = Some("start work".into());
        assert_eq!(
            body(sidecar.handle_handoffs(to_dispatched).await)["state"],
            "dispatched"
        );

        let mut to_invalid = base_args("invalid");
        to_invalid.handoff_id = Some(hid);
        to_invalid.reason = Some("missed bullet".into());
        assert_eq!(
            body(sidecar.handle_handoffs(to_invalid).await)["state"],
            "invalid_output"
        );

        let mut retry_blocked = base_args("retry");
        retry_blocked.handoff_id = Some(hid);
        retry_blocked.reason = Some("try again".into());
        assert_eq!(
            body(sidecar.handle_handoffs(retry_blocked).await)["ok"],
            false
        );

        let mut retry_override = base_args("retry");
        retry_override.handoff_id = Some(hid);
        retry_override.reason = Some("fixed prompt".into());
        retry_override.override_reason = Some("prompt clarified".into());
        assert_eq!(
            body(sidecar.handle_handoffs(retry_override).await)["state"],
            "dispatched"
        );

        let mut complete_ok = base_args("complete");
        complete_ok.handoff_id = Some(hid);
        assert_eq!(
            body(sidecar.handle_handoffs(complete_ok).await)["state"],
            "complete"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&role_os_dir);
    }
}
