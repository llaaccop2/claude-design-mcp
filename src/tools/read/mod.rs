//! The artifacts backend's read-side tools: listing, files, conversation state, history, usage,
//! deletion, pulls and previews.

pub(crate) mod assets;
mod history_tool;
pub(crate) mod preview;
mod pull;
pub(crate) mod render;
mod thumbnail;
mod usage;

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

use super::Ctx;
use crate::api::{Scoped, ccr_request, encode, fetch_file_bytes, frame_file_url, frame_request};
use crate::artifacts::conversation::{ccr_session_path, chat_conversation, chat_last_message_role, read_all_events, read_chat_messages};
use crate::artifacts::{self, get_manifest, index, list_designs, list_limit, resolve_file_path, resolve_session_id, resolve_type_slugs, with_design_details};
use crate::session::{ensure_session, with_rpc_page};
use crate::util::{arg_bool, require_str, to_iso};

pub use history_tool::design_history;
pub use preview::design_preview;
pub use pull::design_pull;
pub use usage::design_usage;

/// Run `f` on the account's background claude.ai page (headless session, no operation page).
pub(crate) async fn on_rpc<T, F, Fut>(ctx: &Ctx, f: F) -> Result<T>
where
    F: Fn(Scoped) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    super::phase::enter(format!("starting the browser session of account {}", ctx.account));
    let session = ensure_session(&ctx.account, false, false).await?;
    super::phase::enter(format!("opening a background claude.ai page of account {}", ctx.account));
    with_rpc_page(&session, f).await
}

/// `design_list`: the account's designs, optionally with Design Systems and manifest details.
pub async fn design_list(args: Value, ctx: Ctx) -> Result<Value> {
    let limit = list_limit(args.get("limit"))?;
    let include_design_systems = arg_bool(&args, "includeDesignSystems") == Some(true);
    let details = arg_bool(&args, "details") == Some(true);
    let only: Option<Vec<String>> = args.get("detailsFor").and_then(Value::as_array).map(|ids| ids.iter().map(js_string).collect());
    let only = only.as_deref();
    let account = ctx.account.clone();
    on_rpc(&ctx, |scoped| {
        let account = account.clone();
        async move {
            let items = list_designs(&scoped, limit, include_design_systems).await?;
            let items = if details { with_design_details(&scoped, items, only).await } else { items };
            Ok(Value::Array(
                items
                    .into_iter()
                    .map(|mut item| {
                        item["account"] = json!(account);
                        item
                    })
                    .collect(),
            ))
        }
    })
    .await
}

/// JavaScript `text.slice(0, units)`: the first `units` UTF-16 code units, never splitting a pair.
pub(crate) fn utf16_prefix(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (index, character) in text.char_indices() {
        used += character.len_utf16();
        if used > units {
            return &text[..index];
        }
    }
    text
}

/// JavaScript `String(value)` for ids given as strings or numbers.
fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Whether a project file is returned as text: text-like content types or source-file extensions.
pub fn is_text_project_file(content_type: &str, file_path: &str) -> bool {
    let content_type = content_type.to_ascii_lowercase();
    let file_path = file_path.to_ascii_lowercase();
    content_type.starts_with("text/")
        || ["json", "javascript", "xml", "svg", "html", "css"].iter().any(|suffix| content_type.ends_with(suffix))
        || [".txt", ".md", ".json", ".js", ".jsx", ".ts", ".tsx", ".css", ".html", ".svg"].iter().any(|extension| file_path.ends_with(extension))
}

/// The `design_get` result for one downloaded file: UTF-8 text, or only its size for binaries.
fn get_result(project_id: &str, path: &str, content_type: &str, version: &str, file_path: &str, bytes: &[u8]) -> Value {
    let mut result = json!({ "projectId": project_id, "path": path, "contentType": content_type, "version": version, "backend": "artifacts" });
    if is_text_project_file(content_type, file_path) {
        result["text"] = json!(String::from_utf8_lossy(bytes));
    } else {
        result["binary"] = json!(true);
        result["bytes"] = json!(bytes.len());
    }
    result
}

/// `design_get`: one published file of an artifact, read with its asset token (no Cowork page).
pub async fn design_get(args: Value, ctx: Ctx) -> Result<Value> {
    let project_id = require_str(&args, "projectId")?;
    let path = require_str(&args, "path")?;
    on_rpc(&ctx, |scoped| async move {
        let manifest = get_manifest(&scoped, project_id).await?;
        let file = resolve_file_path(&manifest.files, path)?;
        let file_path = artifacts::file_path(file);
        let bytes = fetch_file_bytes(&frame_file_url(project_id, &manifest.ver, file_path, &manifest.asset_token)).await?;
        let content_type = file.get("contentType").and_then(Value::as_str).filter(|text| !text.is_empty()).unwrap_or("application/octet-stream");
        Ok(get_result(project_id, path, content_type, &manifest.ver, file_path, &bytes))
    })
    .await
}

/// Message count and last role over oldest-first Cowork events (control and system events skipped).
fn cowork_message_summary(events: &[Value]) -> (usize, Option<&'static str>) {
    let mut messages = 0;
    let mut last = None;
    for event in events {
        match event.pointer("/payload/type").and_then(Value::as_str) {
            Some("user") => {
                messages += 1;
                last = Some("user");
            }
            Some("assistant") => {
                messages += 1;
                last = Some("assistant");
            }
            Some("result") => last = Some("assistant"),
            _ => {}
        }
    }
    (messages, last)
}

/// `design_status`: message count, last role and the Cowork session state of an artifact.
pub async fn design_status(args: Value, ctx: Ctx) -> Result<Value> {
    let project_id = require_str(&args, "projectId")?;
    let account = ctx.account.as_str();
    on_rpc(&ctx, |scoped| async move {
        let entry = index::entry(project_id).unwrap_or_default();
        let chat_id = entry.get("chatId").and_then(Value::as_str).filter(|id| !id.is_empty());
        if entry.get("surface").and_then(Value::as_str) == Some("chat")
            && let Some(chat_id) = chat_id
        {
            let messages = read_chat_messages(&scoped, chat_id).await?;
            return Ok(json!({
                "projectId": project_id,
                "chats": 1,
                "messages": chat_conversation(&messages).len(),
                "lastMessageRole": chat_last_message_role(&messages),
                "account": account,
                "backend": "artifacts",
                "sessionStatus": null,
                "workerStatus": null,
            }));
        }
        let session_id = resolve_session_id(&scoped, project_id).await?.ok_or_else(|| anyhow!("no Cowork session found for artifact {project_id}"))?;
        let session_path = ccr_session_path(&session_id);
        let (session, events) = tokio::try_join!(ccr_request(&scoped, &session_path, "GET", None), read_all_events(&scoped, &session_id))?;
        let (messages, last_message_role) = cowork_message_summary(&events);
        let mut result = json!({
            "projectId": project_id,
            "chats": 1,
            "messages": messages,
            "lastMessageRole": last_message_role,
            "sessionId": session_id,
            "account": account,
            "backend": "artifacts",
        });
        // Absent session fields stay absent, as in the Node result.
        for (key, field) in [("sessionStatus", "status"), ("workerStatus", "worker_status")] {
            if let Some(value) = session.get(field) {
                result[key] = value.clone();
            }
        }
        Ok(result)
    })
    .await
}

/// `design_check`: the completion state of the artifact's latest turn.
pub async fn design_check(args: Value, ctx: Ctx) -> Result<Value> {
    let project_id = match args.get("projectId") {
        None | Some(Value::Null) => String::new(),
        Some(value) => js_string(value),
    };
    artifacts::check::check(&project_id, &ctx.account).await
}

/// Map the Design System instances response to `design_system_list` items.
fn system_items(response: &Value, account: &str) -> Result<Value> {
    let instances = response.get("instances").and_then(Value::as_array).ok_or_else(|| anyhow!("Invalid Design System instances"))?;
    let default_slug = response.pointer("/default/slug");
    instances
        .iter()
        .map(|item| {
            let (Some(title), Some(slug)) = (item.get("title").and_then(Value::as_str), item.get("slug").and_then(Value::as_str)) else {
                bail!("Invalid Design System instance");
            };
            let mut system = json!({ "name": title, "id": slug, "account": account });
            if let Some(published_at) = item.get("published_at").and_then(to_iso) {
                system["publishedAt"] = json!(published_at);
            }
            system["isDefault"] = json!(default_slug.and_then(Value::as_str) == Some(slug));
            Ok(system)
        })
        .collect::<Result<Vec<_>>>()
        .map(Value::Array)
}

/// `design_system_list`: the account's Design Systems with their default flag.
pub async fn design_system_list(_args: Value, ctx: Ctx) -> Result<Value> {
    let account = ctx.account.as_str();
    on_rpc(&ctx, |scoped| async move {
        let slugs = resolve_type_slugs(&scoped).await;
        let response = frame_request(&scoped, "GET", &format!("/api/frame/types/{}/instances?limit=50", encode(&slugs.design_system)), None).await?;
        system_items(&response, account)
    })
    .await
}

/// `design_delete`: delete the artifact remotely, then forget it locally. Requires `confirm: true`.
pub async fn design_delete(args: Value, ctx: Ctx) -> Result<Value> {
    if arg_bool(&args, "confirm") != Some(true) {
        bail!("design_delete requires confirm: true. Only call this when the user explicitly asked to delete the project.");
    }
    let project_id = require_str(&args, "projectId")?;
    on_rpc(&ctx, |scoped| async move {
        frame_request(&scoped, "DELETE", &format!("/api/frame/{}", encode(project_id)), None).await?;
        index::remove_entry(project_id)?;
        Ok(json!({ "projectId": project_id, "deleted": true, "backend": "artifacts" }))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_text_files() {
        assert!(is_text_project_file("text/html", "a.bin"));
        assert!(is_text_project_file("application/json", "a"));
        assert!(is_text_project_file("image/svg+xml", "a"));
        assert!(is_text_project_file("", "notes.MD"));
        assert!(!is_text_project_file("image/png", "a.png"));
        assert!(!is_text_project_file("application/octet-stream", "font.woff2"));
    }

    #[test]
    fn get_results_are_text_or_binary() {
        assert_eq!(
            get_result("id", "z.html", "text/html", "v1", "project/z.html", b"<html/>"),
            json!({ "projectId": "id", "path": "z.html", "contentType": "text/html", "version": "v1", "backend": "artifacts", "text": "<html/>" })
        );
        assert_eq!(
            get_result("id", "a.png", "image/png", "v1", "project/a.png", b"png"),
            json!({ "projectId": "id", "path": "a.png", "contentType": "image/png", "version": "v1", "backend": "artifacts", "binary": true, "bytes": 3 })
        );
    }

    fn event(sequence: &str, kind: &str) -> Value {
        json!({ "sequence_num": sequence, "payload": { "type": kind } })
    }

    #[test]
    fn status_counts_messages_oldest_first() {
        let events = [event("1", "control_request"), event("2", "user"), event("3", "system"), event("4", "assistant"), event("5", "result")];
        assert_eq!(cowork_message_summary(&events), (2, Some("assistant")));
        assert_eq!(cowork_message_summary(&[event("1", "assistant"), event("2", "user")]), (2, Some("user")));
    }

    #[test]
    fn maps_design_systems() {
        let response = json!({ "instances": [{ "slug": "s1", "title": "System", "published_at": "2026-10-09T14:00:00Z" }, { "slug": "s2", "title": "Other" }], "default": { "slug": "s1" } });
        assert_eq!(
            system_items(&response, "main").unwrap(),
            json!([
                { "name": "System", "id": "s1", "account": "main", "publishedAt": "2026-10-09T14:00:00.000Z", "isDefault": true },
                { "name": "Other", "id": "s2", "account": "main", "isDefault": false },
            ])
        );
        assert!(system_items(&json!({ "instances": [{ "slug": "s" }] }), "main").is_err());
        assert!(system_items(&json!({}), "main").is_err());
    }

    #[tokio::test]
    async fn unconfirmed_delete_is_refused_before_any_session() {
        let error = design_delete(json!({ "projectId": "id" }), Ctx { account: "no-such-account".into(), progress: None }).await.unwrap_err();
        assert_eq!(error.to_string(), "design_delete requires confirm: true. Only call this when the user explicitly asked to delete the project.");
    }
}
