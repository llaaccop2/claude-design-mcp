//! `design_check`: the completion state of an artifact's latest turn, from the API alone.

use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use super::conversation::{
    FINISHED_BUCKETS, approve_pending_tools, ccr_session_path, classify_artifact_turn, classify_chat_turn, find_workspace_session_id, read_chat_messages,
    read_turn_events, stall_ms,
};
use super::{Manifest, artifact_signature, get_manifest, index, resolve_session_id};
use crate::api::{HttpError, NotLoggedIn, Scoped, ccr_request};
use crate::session::{ensure_session, with_rpc_page};
use crate::util::{log_event, now_iso, now_ms, parse_time_ms};

/// Check the artifact's latest turn; a timed-out read is retried once after two seconds.
pub async fn check(project_id: &str, account: &str) -> Result<Value> {
    let project_id = project_id.trim();
    if project_id.is_empty() {
        bail!("projectId is required");
    }
    match check_once(project_id, account).await {
        Err(error) if is_retryable(&error) => {
            tokio::time::sleep(Duration::from_secs(2)).await;
            check_once(project_id, account).await
        }
        other => other,
    }
}

fn is_retryable(error: &anyhow::Error) -> bool {
    if error.is::<HttpError>() || error.is::<NotLoggedIn>() {
        return false;
    }
    let text = format!("{error:#}");
    text.contains("TimeoutError") || text.contains("signal timed out") || text.contains("timed out after")
}

/// An answered permission prompt resumes the turn, so it is reported as still generating.
async fn auto_approve(scoped: &Scoped, project_id: &str, session_id: &str, state: Value) -> Value {
    match approve_pending_tools(scoped, session_id, &state).await {
        Ok(approved) if !approved.is_empty() => {
            log_event("artifacts.auto_approved", json!({ "projectId": project_id, "sessionId": session_id, "tools": approved }));
            let mut state = state;
            state["worker_status"] = json!("running");
            state["status_bucket"] = json!("working");
            state["requires_action_details_list"] = json!([]);
            state["last_event_at"] = json!(now_iso());
            state["autoApproved"] = json!(approved);
            state
        }
        Ok(_) => state,
        Err(error) => {
            log_event("artifacts.auto_approve_failed", json!({ "projectId": project_id, "sessionId": session_id, "error": format!("{error:#}") }));
            state
        }
    }
}

fn file_rows(manifest: &Manifest) -> Value {
    Value::Array(
        manifest
            .files
            .iter()
            .filter_map(|file| {
                let path = file.get("path")?.as_str()?.strip_prefix("project/")?;
                Some(json!({ "path": path, "size": file.get("size"), "sha256": file.get("sha256") }))
            })
            .collect(),
    )
}

fn finish(mut out: Value, turn: Value, state: Option<&Value>, manifest: &Manifest) -> Value {
    if let Value::Object(turn) = turn {
        out.as_object_mut().expect("object").extend(turn);
    }
    if let Some(approved) = state.and_then(|state| state.get("autoApproved")) {
        out["autoApproved"] = approved.clone();
    }
    out["files"] = file_rows(manifest);
    out["answeredQuestions"] = json!(false);
    out["checkPath"] = json!("artifacts");
    out["signature"] = json!(artifact_signature(&manifest.files));
    out["remoteUpdatedAt"] = json!(manifest.updated_at);
    out
}

/// The session's `last_event_at` follows only client events (measured 2026-12-15: it stayed at the
/// prompt while the worker streamed for ten minutes), so the prompt just submitted and the newest
/// worker event count as activity too: a working turn is not called stalled.
fn count_as_activity(state: &mut Value, at: Option<&str>) {
    let Some(time) = at.and_then(|at| parse_time_ms(&json!(at))) else { return };
    if state.get("last_event_at").and_then(parse_time_ms).is_none_or(|last| last < time) {
        state["last_event_at"] = json!(at);
    }
}

/// When the newest event of the session was created (events list newest first).
async fn newest_event_at(scoped: &Scoped, session_id: &str) -> Option<String> {
    let page = ccr_request(scoped, &format!("{}/events?limit=1", ccr_session_path(session_id)), "GET", None).await.ok()?;
    page.pointer("/data/0/created_at").and_then(Value::as_str).map(str::to_string)
}

async fn check_once(project_id: &str, account: &str) -> Result<Value> {
    let session = ensure_session(account, false, false).await?;
    with_rpc_page(&session, |scoped| async move {
        let indexed = index::entry(project_id);
        let indexed_str =
            |field: &str| indexed.as_ref().and_then(|entry| entry.get(field)).and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_string);
        let submit_signature = indexed_str("lastSubmitSignature");
        if indexed_str("surface").as_deref() == Some("chat")
            && let Some(chat_id) = indexed_str("chatId")
        {
            let (messages, manifest) = tokio::try_join!(read_chat_messages(&scoped, &chat_id), get_manifest(&scoped, project_id))?;
            let signature = artifact_signature(&manifest.files);
            let mut state = None;
            // Session discovery is optional; the message-based classification remains the fallback.
            let workspace = match indexed_str("workspaceSessionId") {
                Some(id) => Some(id),
                None => find_workspace_session_id(&scoped, &chat_id).await.ok().flatten().inspect(|id| {
                    let _ = index::update_entry(project_id, json!({ "workspaceSessionId": id }), &scoped.account);
                }),
            };
            let workspace_path = workspace.as_deref().map(ccr_session_path);
            if let (Some(workspace), Some(path)) = (workspace.as_deref(), workspace_path.as_deref())
                && let Ok(raw) = ccr_request(&scoped, path, "GET", None).await
            {
                state = Some(auto_approve(&scoped, project_id, workspace, raw).await);
            }
            let turn = classify_chat_turn(&messages, &signature, submit_signature.as_deref(), state.as_ref(), now_ms());
            return Ok(finish(json!({ "projectId": project_id, "backend": "artifacts" }), turn, state.as_ref(), &manifest));
        }
        let Some(session_id) = resolve_session_id(&scoped, project_id).await? else {
            bail!("no Cowork session found for artifact {project_id}");
        };
        let state_path = ccr_session_path(&session_id);
        let (raw, manifest) = tokio::try_join!(ccr_request(&scoped, &state_path, "GET", None), get_manifest(&scoped, project_id))?;
        let mut state = auto_approve(&scoped, project_id, &session_id, raw).await;
        count_as_activity(&mut state, indexed_str("submittedAt").as_deref());
        let idle = state.get("worker_status").and_then(Value::as_str) == Some("idle")
            && state.get("status_bucket").and_then(Value::as_str).is_some_and(|bucket| FINISHED_BUCKETS.contains(&bucket));
        let pending = state.get("requires_action_details_list").and_then(Value::as_array).is_some_and(|list| !list.is_empty());
        if !idle && !pending {
            count_as_activity(&mut state, newest_event_at(&scoped, &session_id).await.as_deref());
        }
        let events = if pending || !idle { Vec::new() } else { read_turn_events(&scoped, &session_id).await? };
        let signature = artifact_signature(&manifest.files);
        let turn = classify_artifact_turn(&state, &events, &signature, submit_signature.as_deref(), now_ms(), stall_ms())?;
        Ok(finish(json!({ "projectId": project_id, "sessionId": session_id, "backend": "artifacts" }), turn, Some(&state), &manifest))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_activity_moves_last_event_at() {
        let mut state = json!({ "last_event_at": "2026-12-14T16:00:00Z" });
        count_as_activity(&mut state, Some("2026-12-14T17:41:30Z"));
        assert_eq!(state["last_event_at"], "2026-12-14T17:41:30Z");
        count_as_activity(&mut state, Some("2026-12-14T17:00:00Z"));
        assert_eq!(state["last_event_at"], "2026-12-14T17:41:30Z", "an older time changes nothing");
        let mut unknown = json!({});
        count_as_activity(&mut unknown, None);
        assert_eq!(unknown, json!({}));
    }
}
