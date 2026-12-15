//! `design_history`: the prompt turns of an artifact (including ones typed in claude.ai), each with
//! its reply (whole, or its first `replyChars` UTF-16 units) and, for Cowork sessions, its result
//! status and cost.

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use super::render::js_number;
use super::{Ctx, on_rpc, utf16_prefix};
use crate::artifacts::conversation::{is_real_prompt, read_all_events, read_chat_messages};
use crate::artifacts::{index, resolve_session_id};
use crate::util::to_iso;

/// Where a prompt came from: this server's sync/edit wrappers, or anything else.
fn origin(text: &str) -> &'static str {
    if text.starts_with("Sync the attached materialized design-system package.") || text.starts_with("Correct the previous sync.") {
        "mcp-sync"
    } else if text.starts_with("Apply exactly these literal replacements to the project file ") {
        "mcp-edit"
    } else {
        "unknown"
    }
}

/// A message's text: a string, or its text blocks joined by newlines.
fn text_content(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// A reply, cut to `limit` UTF-16 units when a limit is given.
fn reply_text(text: &str, limit: Option<usize>) -> &str {
    match limit {
        Some(limit) => utf16_prefix(text, limit),
        None => text,
    }
}

/// `replyChars`: a positive number cuts replies; absent, 0 or anything else keeps them whole.
fn reply_limit(args: &Value) -> Option<usize> {
    args.get("replyChars").and_then(Value::as_f64).filter(|limit| limit.is_finite() && *limit >= 1.0).map(|limit| limit as usize)
}

fn prompt_turn(text: &str, ts: Value, index: usize) -> Value {
    json!({ "index": index, "ts": ts, "text": utf16_prefix(text, 8000), "origin": origin(text), "reply": null, "result": null })
}

/// The ISO time a prompt reached the server (`server_received_wall_ms`), else `created_at`.
fn prompt_ts(event: &Value) -> Value {
    let received = match event.pointer("/payload/server_received_wall_ms") {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok().or_else(|| text.trim().is_empty().then_some(0.0)),
        Some(Value::Bool(flag)) => Some(f64::from(u8::from(*flag))),
        Some(_) => None,
    };
    let iso = received.filter(|ms| ms.is_finite()).and_then(|ms| to_iso(&json!(ms.trunc() as i64)));
    match iso {
        Some(iso) => json!(iso),
        None => event.get("created_at").cloned().unwrap_or(Value::Null),
    }
}

/// Turns of a Cowork session from its oldest-first events. Each result's cost is the session total
/// minus the total before its prompt.
fn cowork_turns(events: &[Value], reply_limit: Option<usize>) -> Vec<Value> {
    let mut turns: Vec<Value> = Vec::new();
    let mut total = 0.0;
    let mut baseline = 0.0;
    for event in events {
        let payload = &event["payload"];
        if is_real_prompt(event) {
            baseline = total;
            let text = text_content(payload.pointer("/message/content"));
            turns.push(prompt_turn(&text, prompt_ts(event), turns.len()));
            continue;
        }
        match payload.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                let text = text_content(payload.pointer("/message/content"));
                if let Some(turn) = turns.last_mut()
                    && !text.is_empty()
                {
                    turn["reply"] = json!(reply_text(&text, reply_limit));
                }
            }
            Some("result") => {
                let total_cost = payload.get("total_cost_usd").and_then(Value::as_f64);
                if let Some(turn) = turns.last_mut()
                    && payload.get("num_turns").and_then(Value::as_f64) != Some(0.0)
                {
                    let is_error = match payload.get("is_error") {
                        None | Some(Value::Null) => false,
                        Some(Value::Bool(flag)) => *flag,
                        Some(Value::Number(number)) => number.as_f64() != Some(0.0),
                        Some(Value::String(text)) => !text.is_empty(),
                        Some(_) => true,
                    };
                    let status = if is_error {
                        json!("error")
                    } else {
                        match payload.get("subtype") {
                            None | Some(Value::Null) => json!("success"),
                            Some(subtype) => subtype.clone(),
                        }
                    };
                    turn["result"] = json!({
                        "status": status,
                        "costUsd": total_cost.map(|total| js_number((total - baseline).max(0.0))),
                        "numTurns": payload.get("num_turns").filter(|value| value.is_number()),
                    });
                }
                if let Some(total_cost) = total_cost {
                    total = total_cost;
                }
            }
            _ => {}
        }
    }
    turns
}

/// Turns of a chat: human messages start turns, the assistant's text becomes the reply.
fn chat_turns(messages: &[Value], reply_limit: Option<usize>) -> Vec<Value> {
    let mut ordered: Vec<&Value> = messages.iter().collect();
    ordered.sort_by_key(|message| message.get("index").and_then(Value::as_i64).unwrap_or(0));
    let mut turns: Vec<Value> = Vec::new();
    for message in ordered {
        let text = text_content(message.get("content"));
        match message.get("sender").and_then(Value::as_str) {
            Some("human") => {
                let ts = message.get("created_at").cloned().unwrap_or(Value::Null);
                turns.push(prompt_turn(&text, ts, turns.len()));
            }
            Some("assistant") => {
                if let Some(turn) = turns.last_mut()
                    && !text.is_empty()
                {
                    turn["reply"] = json!(reply_text(&text, reply_limit));
                }
            }
            _ => {}
        }
    }
    turns
}

/// `design_history`: chat turns for chat artifacts, Cowork turns otherwise.
pub async fn design_history(args: Value, ctx: Ctx) -> Result<Value> {
    let project_id = match args.get("projectId") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.trim().to_string(),
        Some(other) => other.to_string(),
    };
    if project_id.is_empty() {
        anyhow::bail!("projectId is required");
    }
    let project_id = project_id.as_str();
    let reply_limit = reply_limit(&args);
    on_rpc(&ctx, |scoped| async move {
        let entry = index::entry(project_id).unwrap_or_default();
        let chat_id = entry.get("chatId").and_then(Value::as_str).filter(|id| !id.is_empty());
        if entry.get("surface").and_then(Value::as_str) == Some("chat")
            && let Some(chat_id) = chat_id
        {
            let messages = read_chat_messages(&scoped, chat_id).await?;
            return Ok(json!({
                "projectId": project_id,
                "backend": "artifacts",
                "surface": "chat",
                "sessionId": entry.get("sessionId").cloned().unwrap_or(Value::Null),
                "chatId": chat_id,
                "turns": chat_turns(&messages, reply_limit),
            }));
        }
        let session_id = resolve_session_id(&scoped, project_id).await?.ok_or_else(|| anyhow!("no Cowork session found for artifact {project_id}"))?;
        let events = read_all_events(&scoped, &session_id).await?;
        Ok(json!({
            "projectId": project_id,
            "backend": "artifacts",
            "surface": "cowork",
            "sessionId": session_id,
            "chatId": null,
            "turns": cowork_turns(&events, reply_limit),
        }))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt(sequence: u64, text: &str) -> Value {
        json!({ "sequence_num": sequence.to_string(), "created_at": "2026-10-09T14:00:00Z", "payload": { "type": "user", "message": { "content": text }, "server_received_wall_ms": 1_760_018_400_000_i64 } })
    }

    fn assistant(sequence: u64, text: &str) -> Value {
        json!({ "sequence_num": sequence.to_string(), "payload": { "type": "assistant", "message": { "content": [{ "type": "text", "text": text }, { "type": "tool_use" }] } } })
    }

    fn result(sequence: u64, total: f64, turns: u64) -> Value {
        json!({ "sequence_num": sequence.to_string(), "payload": { "type": "result", "subtype": "success", "total_cost_usd": total, "num_turns": turns } })
    }

    #[test]
    fn cowork_turns_carry_reply_and_incremental_cost() {
        let events = vec![
            prompt(1, "first"),
            assistant(2, "working"),
            result(3, 0.5, 4),
            json!({ "sequence_num": "4", "payload": { "type": "user", "isSynthetic": true, "message": { "content": "synthetic" } } }),
            prompt(5, "Apply exactly these literal replacements to the project file a.html"),
            json!({ "sequence_num": "6", "payload": { "type": "result", "is_error": true, "total_cost_usd": 0.4, "num_turns": 2 } }),
            prompt(7, "Sync the attached materialized design-system package."),
            result(8, 1.0, 0),
        ];
        let turns = cowork_turns(&events, None);
        assert_eq!(turns.len(), 3);
        assert_eq!(turns[0]["ts"], "2025-10-09T14:00:00.000Z");
        assert_eq!(turns[0]["reply"], "working");
        assert_eq!(turns[0]["origin"], "unknown");
        assert_eq!(turns[0]["result"], json!({ "status": "success", "costUsd": 0.5, "numTurns": 4 }));
        assert_eq!(turns[1]["origin"], "mcp-edit");
        assert_eq!(turns[1]["result"], json!({ "status": "error", "costUsd": 0, "numTurns": 2 }), "cost never goes negative");
        assert_eq!(turns[2]["origin"], "mcp-sync");
        assert_eq!(turns[2]["result"], Value::Null, "a zero-turn result is not the turn's result");
        assert_eq!(turns[2]["index"], 2);
    }

    #[test]
    fn replies_are_whole_unless_limited() {
        let long = "가".repeat(900);
        let events = vec![prompt(1, "make"), assistant(2, &long), result(3, 0.1, 1)];
        assert_eq!(cowork_turns(&events, None)[0]["reply"].as_str().unwrap().chars().count(), 900);
        assert_eq!(cowork_turns(&events, Some(500))[0]["reply"].as_str().unwrap().chars().count(), 500);
        assert_eq!(reply_limit(&json!({ "replyChars": 200 })), Some(200));
        assert_eq!(reply_limit(&json!({ "replyChars": 0 })), None);
        assert_eq!(reply_limit(&json!({})), None);
    }

    #[test]
    fn prompt_times_fall_back_to_created_at() {
        let event = json!({ "created_at": "raw", "payload": { "server_received_wall_ms": "not a number" } });
        assert_eq!(prompt_ts(&event), "raw");
        assert_eq!(prompt_ts(&json!({ "payload": {} })), Value::Null);
        assert_eq!(prompt_ts(&json!({ "payload": { "server_received_wall_ms": "1760018400000" } })), "2025-10-09T14:00:00.000Z");
    }

    #[test]
    fn chat_turns_follow_message_order() {
        let messages = vec![
            json!({ "index": 2, "sender": "assistant", "content": [{ "type": "text", "text": "done" }] }),
            json!({ "index": 1, "sender": "human", "created_at": "2026-01-01T00:00:00Z", "content": [{ "type": "text", "text": "make" }] }),
            json!({ "index": 0, "sender": "assistant", "content": [{ "type": "text", "text": "prep" }] }),
            json!({ "index": 3, "sender": "system", "content": [] }),
        ];
        let turns = chat_turns(&messages, None);
        assert_eq!(turns, vec![json!({ "index": 0, "ts": "2026-01-01T00:00:00Z", "text": "make", "origin": "unknown", "reply": "done", "result": null })]);
    }

    #[test]
    fn long_texts_are_cut_like_javascript_slices() {
        let text = "é".repeat(9000);
        let turn = prompt_turn(&text, Value::Null, 0);
        assert_eq!(turn["text"].as_str().unwrap().chars().count(), 8000);
        assert_eq!(utf16_prefix("a😀b", 2), "a");
        assert_eq!(utf16_prefix("a😀b", 3), "a😀");
    }
}
