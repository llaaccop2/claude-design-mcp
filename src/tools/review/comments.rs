//! `design_comments`, `design_comment` and `design_comment_resolve`: the pinned comment threads of a
//! Design, as the web app's comment mode reads and writes them (`/api/frame/comments/<id>`).

use std::collections::HashMap;

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

use super::anchors::{anchor_file_hash, anchor_hash, comment_anchor};
use super::scripts::{RESOLVE, call};
use super::{BoardSpec, locate, match_label, parse_target, pin_point, prepare_boards, render_board};
use crate::artifacts::{get_manifest, project_files, resolve_design};
use crate::tools::Ctx;
use crate::tools::generate::requests::{create_comment, delete_comment_thread, list_comments, reply_comment, resolve_comment};
use crate::tools::generate::send_request;
use crate::tools::read::on_rpc;
use crate::util::{arg_bool, arg_str, require_str};

const MAX_TEXT: usize = 8000;

fn check_text(text: &str) -> Result<()> {
    if text.chars().count() > MAX_TEXT {
        bail!("text is longer than {MAX_TEXT} characters");
    }
    Ok(())
}

fn text_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str).filter(|text| !text.is_empty())
}

/// The threads of a comments response, newest last as served, with the board file each anchor
/// points into (`files`: anchor hash → file path below `project/`).
pub(crate) fn normalize_threads(response: &Value, files: &HashMap<String, String>, include_resolved: bool) -> Vec<Value> {
    let Some(threads) = response.get("threads").and_then(Value::as_array) else { return Vec::new() };
    threads
        .iter()
        .filter(|thread| include_resolved || thread.get("resolved_at").is_none_or(Value::is_null))
        .map(|thread| {
            let anchor = thread.get("anchor").cloned().unwrap_or(Value::Null);
            let path = text_field(&anchor, "path").unwrap_or_default();
            let board = anchor_file_hash(path).and_then(|hash| files.get(&hash).cloned());
            let resolved_at = text_field(thread, "resolved_at");
            let comments: Vec<Value> = thread
                .get("comments")
                .and_then(Value::as_array)
                .map(|comments| {
                    comments
                        .iter()
                        .map(|comment| {
                            json!({
                                "commentId": comment.get("id"),
                                "author": comment.pointer("/author/name").or_else(|| comment.pointer("/author/account")),
                                "text": comment.get("text"),
                                "createdAt": comment.get("created_at"),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            json!({
                "threadId": thread.get("id"),
                "board": board,
                "label": anchor.get("label"),
                "detail": anchor.get("detail"),
                "anchor": path,
                "resolved": resolved_at.is_some(),
                "resolvedAt": resolved_at,
                "createdAt": thread.get("created_at"),
                "comments": comments,
            })
        })
        .collect()
}

/// `design_comments`: every comment thread of a design, with its board, anchor and replies.
pub async fn design_comments(args: Value, ctx: Ctx) -> Result<Value> {
    let include_resolved = arg_bool(&args, "includeResolved") != Some(false);
    let args = &args;
    on_rpc(&ctx, |scoped| async move {
        let design = resolve_design(&scoped, arg_str(args, "projectId"), arg_str(args, "name")).await?;
        let project_id = design["projectId"].as_str().unwrap_or_default().to_string();
        let request = list_comments(&project_id);
        let (response, manifest) = tokio::try_join!(send_request(&scoped, &request), get_manifest(&scoped, &project_id))?;
        let files: HashMap<String, String> =
            project_files(&manifest.files).iter().filter_map(|file| file["rel"].as_str()).map(|rel| (anchor_hash(rel), rel.to_string())).collect();
        let threads = normalize_threads(&response, &files, include_resolved);
        let resolved = threads.iter().filter(|thread| thread["resolved"] == true).count();
        Ok(json!({ "projectId": project_id, "open": threads.len() - resolved, "resolved": resolved, "threads": threads }))
    })
    .await
}

/// `design_comment`: pin a new comment on a board (on the element a selector, text or point picks,
/// or a point on the board), or reply to a thread with `threadId`.
pub async fn design_comment(args: Value, ctx: Ctx) -> Result<Value> {
    let text = require_str(&args, "text")?.to_string();
    check_text(&text)?;
    let new_id = uuid::Uuid::new_v4().to_string();
    if let Some(thread_id) = arg_str(&args, "threadId") {
        let (args, text, thread_id, new_id) = (&args, &text, thread_id, &new_id);
        return on_rpc(&ctx, |scoped| async move {
            let design = resolve_design(&scoped, arg_str(args, "projectId"), arg_str(args, "name")).await?;
            let project_id = design["projectId"].as_str().unwrap_or_default().to_string();
            let response = send_request(&scoped, &reply_comment(&project_id, thread_id, new_id, text)).await?;
            Ok(json!({ "projectId": project_id, "threadId": thread_id, "commentId": response.get("comment_id").cloned().unwrap_or(json!(new_id)) }))
        })
        .await;
    }
    let board = arg_str(&args, "board").ok_or_else(|| anyhow!("board (a file of the design, e.g. Main.dc.html) is required unless threadId is given"))?;
    let spec = BoardSpec::parse(&json!({ "path": board, "width": args.get("width"), "height": args.get("height"), "theme": args.get("theme") }))?;
    let target = parse_target(args.get("target"))?;
    let (args, spec, target, text, new_id) = (&args, &spec, &target, &text, &new_id);
    on_rpc(&ctx, |scoped| async move {
        let (project_id, boards) = prepare_boards(&scoped, args, std::slice::from_ref(spec)).await?;
        let project_id = project_id.ok_or_else(|| anyhow!("no design to comment on"))?;
        let board = &boards[0];
        let size = board.size();
        let mut request = target.clone();
        request["key"] = json!(0);
        let resolved = render_board(scoped.page.browser(), board, |loaded, _| async move {
            loaded.page.evaluate_with_timeout(&call(RESOLVE, &json!({ "targets": [request] })), loaded.remaining()).await
        })
        .await?;
        let located = locate(&resolved, 0, size);
        let entry = located.first().ok_or_else(|| anyhow!("the target could not be resolved"))?;
        let Some(found) = entry.inside.first() else {
            bail!("target not found on {}: {}", board.spec.label, super::missing_reason(entry).unwrap_or_default());
        };
        let anchor = comment_anchor(&board.key, size, pin_point(found), found.get("anchor"), &match_label(&board.spec.label, found), &board.key);
        let response = send_request(&scoped, &create_comment(&project_id, new_id, text, anchor.clone())).await?;
        let mut matched = found.clone();
        if let Value::Object(object) = &mut matched {
            object.remove("anchor");
        }
        Ok(json!({
            "projectId": project_id,
            "threadId": response.get("thread_id").cloned().unwrap_or(json!(new_id)),
            "commentId": response.get("comment_id"),
            "board": board.key,
            "anchor": anchor["path"],
            "label": anchor["label"],
            "match": matched,
        }))
    })
    .await
}

/// `design_comment_resolve`: resolve a thread (`resolved: false` reopens it; `delete: true` deletes it).
pub async fn design_comment_resolve(args: Value, ctx: Ctx) -> Result<Value> {
    let thread_id = require_str(&args, "threadId")?.to_string();
    let delete = arg_bool(&args, "delete") == Some(true);
    let resolved = arg_bool(&args, "resolved") != Some(false);
    let (args, thread_id) = (&args, &thread_id);
    on_rpc(&ctx, |scoped| async move {
        let design = resolve_design(&scoped, arg_str(args, "projectId"), arg_str(args, "name")).await?;
        let project_id = design["projectId"].as_str().unwrap_or_default().to_string();
        if delete {
            send_request(&scoped, &delete_comment_thread(&project_id, thread_id)).await?;
            return Ok(json!({ "projectId": project_id, "threadId": thread_id, "deleted": true }));
        }
        send_request(&scoped, &resolve_comment(&project_id, thread_id, resolved)).await?;
        Ok(json!({ "projectId": project_id, "threadId": thread_id, "resolved": resolved }))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_threads_with_their_boards() {
        let response = json!({ "v": 1, "threads": [
            {
                "id": "t1",
                "anchor": { "path": "#dc-root > div:nth-of-type(1) > dce15dd8cd198dd99990000:nth-of-type(1)", "x": 0.5, "y": 0.5, "label": "Main › button", "detail": "Main.dc.html: fix", "file": "index.html" },
                "created_at": "2026-12-15T04:18:22Z",
                "comments": [{ "id": "c1", "author": { "account": "u_x" }, "text": "Fix", "created_at": "2026-12-15T04:18:22Z" }],
            },
            { "id": "t2", "anchor": { "path": "dcaffffffffffff50005000:nth-of-type(1)" }, "created_at": "2026-12-15T04:19:00Z", "comments": [], "resolved_at": "2026-12-15T04:20:00Z" },
        ]});
        let files = HashMap::from([(anchor_hash("Main.dc.html"), "Main.dc.html".to_string())]);
        let threads = normalize_threads(&response, &files, true);
        assert_eq!(threads.len(), 2);
        assert_eq!(threads[0]["board"], "Main.dc.html");
        assert_eq!(threads[0]["resolved"], false);
        assert_eq!(threads[0]["comments"][0], json!({ "commentId": "c1", "author": "u_x", "text": "Fix", "createdAt": "2026-12-15T04:18:22Z" }));
        assert_eq!(threads[1]["board"], Value::Null);
        assert_eq!(threads[1]["resolved"], true);
        assert_eq!(normalize_threads(&response, &files, false).len(), 1);
        assert!(normalize_threads(&json!({}), &files, true).is_empty());
    }

    #[test]
    fn limits_comment_text() {
        assert!(check_text(&"a".repeat(MAX_TEXT)).is_ok());
        assert!(check_text(&"a".repeat(MAX_TEXT + 1)).is_err());
    }

    #[tokio::test]
    async fn comment_needs_text_and_a_board_or_thread() {
        let ctx = Ctx { account: "no-such-account".into(), progress: None };
        assert_eq!(design_comment(json!({ "projectId": "p" }), ctx.clone()).await.unwrap_err().to_string(), "text is required");
        let error = design_comment(json!({ "projectId": "p", "text": "x", "target": { "text": "OK" } }), ctx.clone()).await.unwrap_err();
        assert!(error.to_string().starts_with("board (a file of the design"));
        let error = design_comment(json!({ "projectId": "p", "text": "x", "board": "A.dc.html", "target": {} }), ctx).await.unwrap_err();
        assert!(error.to_string().starts_with("target must be"));
    }
}
