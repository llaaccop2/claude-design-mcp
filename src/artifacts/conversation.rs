//! Reading and classifying a design turn: Cowork session events, chat messages, and the automatic
//! approval of tool permission prompts.

use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use anyhow::{Result, anyhow, bail};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::api::{Scoped, ccr_request, design_api_request, encode};
use crate::util::{now_ms, parse_time_ms, sha256_hex};

pub static EMPTY_SIGNATURE: LazyLock<String> = LazyLock::new(|| sha256_hex(b""));
pub const FINISHED_BUCKETS: [&str; 3] = ["completed", "blocked", "review_ready"];
const PICKUP_GRACE_MS: i64 = 30_000;
const MAX_EVENTS: usize = 2000;

/// Composer model/effort switches echo as user events (`<local-command-stdout>Set model to …`); not prompts.
static LOCAL_COMMAND: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*<(local-command-[a-z]+|command-[a-z]+)>").unwrap());

fn env_i64(name: &str, fallback: i64) -> i64 {
    std::env::var(name).ok().and_then(|raw| raw.trim().parse().ok()).unwrap_or(fallback)
}

pub fn stall_ms() -> i64 {
    env_i64("CLAUDE_DESIGN_STALL_MS", 600_000)
}

/// Chat turns show nothing until they end, so they count as stalled only after an hour of silence.
pub fn chat_stall_ms() -> i64 {
    env_i64("CLAUDE_DESIGN_CHAT_STALL_MS", 3_600_000)
}

/// A typed prompt: a string, or (with attachments) blocks whose text blocks are joined. Tool results are not prompts.
pub fn prompt_text(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => {
            if blocks.iter().any(|block| block.get("type").and_then(Value::as_str) == Some("tool_result")) {
                return None;
            }
            let texts: Vec<&str> = blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        }
        _ => None,
    }
}

/// Pending actions, reduced to their type, tool name and key names (values may be secret).
pub fn project_required_actions(list: &[Value]) -> Value {
    Value::Array(
        list.iter()
            .map(|item| {
                let mut action = Map::new();
                action.insert("type".into(), json!(item.get("type").and_then(Value::as_str).unwrap_or("unknown")));
                if let Some(tool) = item.get("tool_name").and_then(Value::as_str) {
                    action.insert("toolName".into(), json!(tool));
                }
                let mut fields: Vec<&String> = item.as_object().map(|object| object.keys().collect()).unwrap_or_default();
                fields.sort();
                action.insert("fields".into(), json!(fields));
                Value::Object(action)
            })
            .collect(),
    )
}

fn payload_type(event: &Value) -> &str {
    event.pointer("/payload/type").and_then(Value::as_str).unwrap_or_default()
}

pub fn sequence(event: &Value) -> i128 {
    match event.get("sequence_num") {
        Some(Value::Number(number)) => number.as_i64().map(i128::from).or_else(|| number.as_u64().map(i128::from)).unwrap_or(0),
        Some(Value::String(text)) => text.parse().unwrap_or(0),
        _ => 0,
    }
}

pub fn is_real_prompt(event: &Value) -> bool {
    let Some(payload) = event.get("payload") else { return false };
    if payload.get("type").and_then(Value::as_str) != Some("user") || payload.get("isSynthetic").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    match payload.pointer("/message/content").and_then(prompt_text) {
        Some(text) => !LOCAL_COMMAND.is_match(&text),
        None => false,
    }
}

pub fn newest_first(events: &[Value]) -> Vec<Value> {
    let mut ordered = events.to_vec();
    ordered.sort_by_key(|event| std::cmp::Reverse(sequence(event)));
    ordered
}

pub fn last_message_role(events: &[Value]) -> Result<Option<&'static str>> {
    let ordered = newest_first(events);
    let Some(last) = ordered.iter().find(|event| matches!(payload_type(event), "user" | "assistant" | "result")) else { return Ok(None) };
    Ok(Some(match payload_type(last) {
        "user" => "user",
        _ => "assistant",
    }))
}

fn is_finished(state: &Value) -> bool {
    state.get("worker_status").and_then(Value::as_str) == Some("idle")
        && state.get("status_bucket").and_then(Value::as_str).is_some_and(|bucket| FINISHED_BUCKETS.contains(&bucket))
}

fn pending_actions(state: &Value) -> Option<&Vec<Value>> {
    state.get("requires_action_details_list").and_then(Value::as_array).filter(|list| !list.is_empty())
}

fn turn_cost(ordered: &[Value], prompt: &Value, total: f64) -> f64 {
    let before = ordered.iter().find(|event| {
        payload_type(event) == "result" && event.pointer("/payload/total_cost_usd").is_some_and(Value::is_number) && sequence(event) < sequence(prompt)
    });
    let previous = before.and_then(|event| event.pointer("/payload/total_cost_usd")).and_then(Value::as_f64).unwrap_or(0.0);
    (total - previous).max(0.0)
}

fn changed(signature: &str, submit_signature: Option<&str>) -> bool {
    signature != EMPTY_SIGNATURE.as_str() && submit_signature.is_none_or(|submitted| signature != submitted)
}

/// Classify a Cowork turn from the session state, its events and the artifact signature.
pub fn classify_artifact_turn(session: &Value, events: &[Value], signature: &str, submit_signature: Option<&str>, now: i64, stall: i64) -> Result<Value> {
    let ordered = newest_first(events);
    let mut out = json!({ "lastMessageRole": last_message_role(&ordered)? });
    if let Some(list) = pending_actions(session) {
        out["status"] = json!("awaiting_input");
        out["requiresAction"] = project_required_actions(list);
        return Ok(out);
    }
    let prompt = ordered.iter().find(|event| is_real_prompt(event));
    let idle = is_finished(session);
    let summary = session.get("post_turn_summary").or_else(|| session.pointer("/external_metadata/post_turn_summary"));
    let question = (session.get("status_bucket").and_then(Value::as_str) == Some("blocked")).then(|| {
        let text = summary
            .and_then(|summary| summary.get("needs_action").or_else(|| summary.get("status_detail")))
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .unwrap_or("Claude asked a follow-up question");
        format!("need_input: {}", text.chars().take(300).collect::<String>())
    });
    // A running worker owns the turn: handshakes emit zero-turn results right after the prompt.
    if !idle {
        let last_event = session.get("last_event_at").and_then(parse_time_ms);
        let stalled = last_event.is_some_and(|at| now - at > stall);
        out["status"] = json!(if stalled { "stalled" } else { "generating" });
        return Ok(out);
    }
    let result = prompt.and_then(|prompt| {
        ordered.iter().find(|event| {
            payload_type(event) == "result" && sequence(event) > sequence(prompt) && event.pointer("/payload/num_turns").and_then(Value::as_i64) != Some(0)
        })
    });
    if let (Some(prompt), Some(result)) = (prompt, result) {
        let payload = &result["payload"];
        if let Some(turns) = payload.get("num_turns").and_then(Value::as_i64) {
            out["numTurns"] = json!(turns);
        }
        if let Some(total) = payload.get("total_cost_usd").and_then(Value::as_f64) {
            out["costUsd"] = json!(turn_cost(&ordered, prompt, total));
        }
        let subtype = payload.get("subtype").and_then(Value::as_str).unwrap_or_default();
        if payload.get("is_error").and_then(Value::as_bool) == Some(true) || subtype != "success" {
            out["status"] = json!("interrupted");
            out["problem"] = json!(format!("result_{}", if subtype.is_empty() { "error" } else { subtype }));
            return Ok(out);
        }
        let changed = changed(signature, submit_signature);
        if let Some(question) = question {
            out["problem"] = json!(question);
            if !changed {
                out["status"] = json!("awaiting_input");
                return Ok(out);
            }
        }
        out["status"] = json!(if changed { "done" } else { "no_output" });
        return Ok(out);
    }
    let received = prompt.and_then(|prompt| prompt.pointer("/payload/server_received_wall_ms")).and_then(Value::as_f64);
    if received.is_some_and(|at| (now as f64) - at < PICKUP_GRACE_MS as f64) {
        out["status"] = json!("generating");
    } else if prompt.is_some() {
        out["status"] = json!("interrupted");
        out["problem"] = json!("idle_without_result");
    } else {
        out["status"] = json!("stalled");
    }
    Ok(out)
}

/// `/v1/code/sessions/<id>`: the Cowork session state.
pub fn ccr_session_path(session_id: &str) -> String {
    format!("/v1/code/sessions/{}", encode(session_id))
}

fn events_path(session_id: &str, cursor: Option<&str>) -> String {
    let cursor = cursor.map(|cursor| format!("&cursor={}", encode(cursor))).unwrap_or_default();
    format!("/v1/code/sessions/{}/events?limit=100{cursor}", encode(session_id))
}

fn page_data(page: &Value) -> Result<&Vec<Value>> {
    page.get("data").and_then(Value::as_array).ok_or_else(|| anyhow!("Invalid Cowork events page: expected data array"))
}

/// Accumulates Cowork event pages: validated, deduplicated by sequence number, capped at 2000.
#[derive(Default)]
struct EventPages {
    events: BTreeMap<u128, Value>,
    cursors: Vec<Option<String>>,
}

impl EventPages {
    /// Add one page; returns the next cursor, or `None` when reading is complete.
    fn add(&mut self, page: &Value) -> Result<Option<String>> {
        let data = page.get("data").and_then(Value::as_array).ok_or_else(|| anyhow!("Invalid Cowork events page"))?;
        for event in data {
            let sequence = event
                .get("sequence_num")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
                .and_then(|text| text.parse::<u128>().ok())
                .filter(|_| event.get("payload").is_some_and(|payload| !payload.is_null() && payload != &Value::Bool(false)))
                .ok_or_else(|| anyhow!("Invalid Cowork event"))?;
            if self.events.len() < MAX_EVENTS {
                self.events.entry(sequence).or_insert_with(|| event.clone());
            }
        }
        let cursor = match page.get("next_cursor") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(other) => Some(other.to_string()),
        };
        if cursor.is_some() && self.cursors.contains(&cursor) {
            bail!("Cowork events cursor repeated");
        }
        self.cursors.push(cursor.clone());
        Ok(cursor.filter(|_| self.events.len() < MAX_EVENTS))
    }

    /// Oldest first, by exact numeric sequence.
    fn into_events(self) -> Vec<Value> {
        self.events.into_values().collect()
    }
}

/// Every event of a Cowork session (up to 2000), oldest first and without duplicates.
pub async fn read_all_events(scoped: &Scoped, session_id: &str) -> Result<Vec<Value>> {
    let mut pages = EventPages::default();
    let mut cursor: Option<String> = None;
    loop {
        let page = ccr_request(scoped, &events_path(session_id, cursor.as_deref()), "GET", None).await?;
        cursor = pages.add(&page)?;
        if cursor.is_none() {
            return Ok(pages.into_events());
        }
    }
}

/// Events back to the latest real prompt and the cost total before it (newest-first pages).
pub async fn read_turn_events(scoped: &Scoped, session_id: &str) -> Result<Vec<Value>> {
    let mut events: Vec<Value> = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor: Option<String> = None;
    let mut descending = true;
    loop {
        let page = ccr_request(scoped, &events_path(session_id, cursor.as_deref()), "GET", None).await?;
        let data = page_data(&page)?;
        descending = descending && data.windows(2).all(|pair| sequence(&pair[0]) > sequence(&pair[1]));
        events.extend(data.iter().take(MAX_EVENTS - events.len()).cloned());
        cursor = page.get("next_cursor").and_then(Value::as_str).map(str::to_string);
        if descending {
            let ordered = newest_first(&events);
            if let Some(prompt) = ordered.iter().find(|event| is_real_prompt(event))
                && events.iter().any(|event| {
                    payload_type(event) == "result"
                        && event.pointer("/payload/total_cost_usd").is_some_and(Value::is_number)
                        && sequence(event) < sequence(prompt)
                })
            {
                break;
            }
        }
        let Some(next) = &cursor else { break };
        if events.len() == MAX_EVENTS {
            break;
        }
        if !seen.insert(next.clone()) {
            bail!("Repeated Cowork events cursor: {next}");
        }
    }
    Ok(events)
}

// ---- chat surface ----

/// The Cowork session backing a chat, from the conversation list (first 200 chats).
pub async fn find_workspace_session_id(scoped: &Scoped, chat_id: &str) -> Result<Option<String>> {
    let mut offset = 0;
    while offset < 200 {
        let path = format!("/api/organizations/{}/chat_conversations_v2?limit=50&offset={offset}&archived=false&consistency=strong", encode(&scoped.org));
        let page = design_api_request(scoped, "GET", &path, None).await?;
        let items = page.get("data").and_then(Value::as_array).or_else(|| page.as_array()).ok_or_else(|| anyhow!("Invalid chat conversations page"))?;
        if let Some(chat) = items.iter().find(|item| item.get("uuid").and_then(Value::as_str) == Some(chat_id)) {
            return Ok(chat.get("workspace_session_id").and_then(Value::as_str).map(str::to_string));
        }
        if items.len() < 50 {
            break;
        }
        offset += 50;
    }
    Ok(None)
}

pub async fn read_chat_messages(scoped: &Scoped, chat_id: &str) -> Result<Vec<Value>> {
    let path =
        format!("/api/organizations/{}/chat_conversations/{}?tree=True&rendering_mode=messages&render_all_tools=true", encode(&scoped.org), encode(chat_id));
    let response = design_api_request(scoped, "GET", &path, None).await?;
    let messages = response.get("chat_messages").and_then(Value::as_array).ok_or_else(|| anyhow!("Invalid chat conversation messages"))?;
    let valid = messages.iter().all(|message| {
        message.get("index").is_some_and(|index| index.as_i64().is_some())
            && matches!(message.get("sender").and_then(Value::as_str), Some("human" | "assistant"))
            && message.get("content").is_some_and(Value::is_array)
    });
    if !valid {
        bail!("Invalid chat conversation messages");
    }
    Ok(messages.clone())
}

fn message_index(message: &Value) -> i64 {
    message.get("index").and_then(Value::as_i64).unwrap_or(0)
}

fn sender(message: &Value) -> &str {
    message.get("sender").and_then(Value::as_str).unwrap_or_default()
}

/// Messages from the first human message on, newest first (prep messages before it are not a turn).
pub fn chat_conversation(messages: &[Value]) -> Vec<Value> {
    let mut ordered = messages.to_vec();
    ordered.sort_by_key(|message| std::cmp::Reverse(message_index(message)));
    let Some(first_human) = ordered.iter().rev().find(|message| sender(message) == "human").map(message_index) else { return Vec::new() };
    ordered.into_iter().filter(|message| message_index(message) >= first_human).collect()
}

pub fn chat_last_message_role(messages: &[Value]) -> Option<&'static str> {
    chat_conversation(messages).first().map(|newest| if sender(newest) == "human" { "user" } else { "assistant" })
}

pub fn chat_prompt_count(messages: &[Value]) -> usize {
    messages.iter().filter(|message| sender(message) == "human").count()
}

const TERMINAL_STOPS: [&str; 4] = ["end_turn", "stop_sequence", "max_tokens", "refusal"];

pub fn chat_idle(messages: &[Value], session: Option<&Value>) -> bool {
    if let Some(session) = session {
        return is_finished(session);
    }
    let ordered = chat_conversation(messages);
    let Some(human) = ordered.iter().find(|message| sender(message) == "human") else { return true };
    ordered
        .iter()
        .find(|message| sender(message) == "assistant" && message_index(message) > message_index(human))
        .and_then(|assistant| assistant.get("stop_reason").and_then(Value::as_str))
        .is_some_and(|stop| TERMINAL_STOPS.contains(&stop))
}

/// Classify a chat turn from its messages and, when discoverable, its backing Cowork session.
pub fn classify_chat_turn(messages: &[Value], signature: &str, submit_signature: Option<&str>, session: Option<&Value>, now: i64) -> Value {
    let ordered = chat_conversation(messages);
    let mut out = json!({ "lastMessageRole": chat_last_message_role(messages) });
    if let Some(session) = session
        && !chat_idle(messages, Some(session))
    {
        if let Some(list) = pending_actions(session) {
            out["status"] = json!("awaiting_input");
            out["requiresAction"] = project_required_actions(list);
            return out;
        }
        // Long chat turns leave last_event_at still, so the chat silence threshold is the floor.
        let last_event = session.get("last_event_at").and_then(parse_time_ms);
        let stalled = last_event.is_some_and(|at| now - at > stall_ms().max(chat_stall_ms()));
        out["status"] = json!(if stalled { "stalled" } else { "generating" });
        return out;
    }
    let Some(human) = ordered.iter().find(|message| sender(message) == "human") else {
        out["status"] = json!("stalled");
        return out;
    };
    let assistant = ordered.iter().find(|message| sender(message) == "assistant" && message_index(message) > message_index(human));
    match assistant.and_then(|assistant| assistant.get("stop_reason").and_then(Value::as_str)) {
        Some("end_turn" | "stop_sequence") => out["status"] = json!(if changed(signature, submit_signature) { "done" } else { "no_output" }),
        Some(stop @ ("max_tokens" | "refusal")) => {
            out["status"] = json!("interrupted");
            out["problem"] = json!(format!("result_{stop}"));
        }
        _ => {
            if let Some(session) = session {
                let reference =
                    session.get("last_event_at").and_then(parse_time_ms).unwrap_or(0).max(human.get("created_at").and_then(parse_time_ms).unwrap_or(0));
                if now - reference < 60_000 {
                    out["status"] = json!("generating");
                } else {
                    out["status"] = json!("interrupted");
                    out["problem"] = json!("idle_without_result");
                }
            } else {
                let updated = ordered.first().and_then(|newest| newest.get("updated_at")).and_then(parse_time_ms);
                let stalled = updated.is_some_and(|at| now - at > chat_stall_ms());
                out["status"] = json!(if stalled { "stalled" } else { "generating" });
            }
        }
    }
    out
}

// ---- automatic approval of tool permission prompts ----

/// The web app's mode (the multi-tenant host refuses `bypassPermissions`); tool prompts are still auto-approved.
pub const PERMISSION_MODE: &str = "acceptEdits";
const HUMAN_TOOLS: [&str; 1] = ["AskUserQuestion"];

pub fn auto_approve_enabled() -> bool {
    std::env::var("CLAUDE_DESIGN_AUTO_APPROVE").as_deref() != Ok("0")
}

pub fn approvable_actions(list: Option<&Value>) -> Vec<Value> {
    let non_empty = |item: &Value, key: &str| item.get(key).and_then(Value::as_str).is_some_and(|text| !text.is_empty());
    list.and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| {
                    non_empty(item, "request_id")
                        && non_empty(item, "tool_name")
                        && item.get("tool_use_id").is_some_and(Value::is_string)
                        && !HUMAN_TOOLS.contains(&item["tool_name"].as_str().unwrap_or_default())
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

pub fn allow_event(item: &Value, uuid: &str) -> Value {
    let input = item.get("input").filter(|input| input.is_object()).cloned().unwrap_or_else(|| json!({}));
    json!({ "payload": {
        "type": "control_response", "uuid": uuid,
        "response": {
            "subtype": "success", "request_id": item["request_id"],
            "response": {
                "toolUseID": item["tool_use_id"], "behavior": "allow", "updatedInput": input,
                "updatedPermissions": [{ "type": "addRules", "rules": [{ "toolName": item["tool_name"] }], "behavior": "allow", "destination": "session" }],
                "tool_name": item["tool_name"],
            },
        },
    } })
}

pub fn permission_mode_event(uuid: &str) -> Value {
    json!({ "payload": {
        "type": "control_request", "uuid": uuid,
        "request_id": format!("set-perm-mode-{}-{}", now_ms(), &uuid[..8.min(uuid.len())]),
        "request": { "subtype": "set_permission_mode", "mode": PERMISSION_MODE },
    } })
}

fn permission_mode(state: &Value) -> Option<&str> {
    state.pointer("/config/permission_mode").or_else(|| state.pointer("/external_metadata/permission_mode")).and_then(Value::as_str)
}

async fn post_events(scoped: &Scoped, session_id: &str, events: Vec<Value>) -> Result<()> {
    ccr_request(scoped, &format!("/v1/code/sessions/{}/events", encode(session_id)), "POST", Some(&json!({ "events": events }))).await.map(drop)
}

/// Answer pending tool permission prompts the way the web app's Allow button does; returns the approved tool names.
pub async fn approve_pending_tools(scoped: &Scoped, session_id: &str, state: &Value) -> Result<Vec<String>> {
    if session_id.is_empty() || !auto_approve_enabled() {
        return Ok(Vec::new());
    }
    let items = approvable_actions(state.get("requires_action_details_list"));
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let mut events: Vec<Value> = items.iter().map(|item| allow_event(item, &uuid::Uuid::new_v4().to_string())).collect();
    if permission_mode(state) != Some(PERMISSION_MODE) {
        events.push(permission_mode_event(&uuid::Uuid::new_v4().to_string()));
    }
    post_events(scoped, session_id, events).await?;
    Ok(items.iter().filter_map(|item| item["tool_name"].as_str().map(str::to_string)).collect())
}

/// Best-effort right after a submit, so the first tool call does not ask at all.
pub async fn ensure_permission_mode(scoped: &Scoped, session_id: &str) -> Result<bool> {
    if session_id.is_empty() || !auto_approve_enabled() {
        return Ok(false);
    }
    post_events(scoped, session_id, vec![permission_mode_event(&uuid::Uuid::new_v4().to_string())]).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(seq: i64, payload: Value) -> Value {
        json!({ "sequence_num": seq, "payload": payload })
    }

    fn cowork_event(sequence: &str, kind: &str) -> Value {
        json!({ "sequence_num": sequence, "payload": { "type": kind } })
    }

    #[test]
    fn event_pages_order_numerically_and_dedupe() {
        let mut pages = EventPages::default();
        let page = json!({ "data": [cowork_event("90071992547409930", "assistant"), cowork_event("90071992547409929", "user"), cowork_event("90071992547409930", "user"), cowork_event("9", "user")], "next_cursor": null });
        assert_eq!(pages.add(&page).unwrap(), None);
        let order: Vec<&str> = pages.events.values().map(|event| event["sequence_num"].as_str().unwrap()).collect();
        assert_eq!(order, ["9", "90071992547409929", "90071992547409930"]);
        assert_eq!(pages.events[&90071992547409930]["payload"]["type"], "assistant", "first occurrence wins");
    }

    #[test]
    fn event_pages_refuse_repeated_cursors_and_invalid_events() {
        let mut pages = EventPages::default();
        assert_eq!(pages.add(&json!({ "data": [], "next_cursor": "same" })).unwrap().as_deref(), Some("same"));
        assert!(pages.add(&json!({ "data": [], "next_cursor": "same" })).unwrap_err().to_string().contains("cursor repeated"));
        let mut pages = EventPages::default();
        assert!(pages.add(&json!({ "data": [{ "sequence_num": 7, "payload": {} }] })).is_err());
        assert!(pages.add(&json!({ "data": [{ "sequence_num": "7" }] })).is_err());
        assert!(pages.add(&json!({ "items": [] })).is_err());
    }

    #[test]
    fn event_pages_merge_newest_first_pages_oldest_first() {
        let mut pages = EventPages::default();
        let newest = json!({ "data": [cowork_event("5", "result"), cowork_event("4", "assistant"), cowork_event("3", "system")], "next_cursor": "70" });
        let oldest = json!({ "data": [cowork_event("2", "user"), cowork_event("1", "control_request")], "next_cursor": null });
        assert_eq!(pages.add(&newest).unwrap().as_deref(), Some("70"));
        assert_eq!(pages.add(&oldest).unwrap(), None);
        let order: Vec<String> = pages.into_events().iter().map(|event| event["sequence_num"].as_str().unwrap().to_string()).collect();
        assert_eq!(order, ["1", "2", "3", "4", "5"]);
        assert_eq!(events_path("cse_fixture", Some("70")), "/v1/code/sessions/cse_fixture/events?limit=100&cursor=70");
    }

    fn prompt(seq: i64) -> Value {
        event(seq, json!({ "type": "user", "message": { "content": "make it" }, "server_received_wall_ms": 0 }))
    }

    fn idle() -> Value {
        json!({ "worker_status": "idle", "status_bucket": "completed", "last_event_at": "2026-01-01T00:00:00Z" })
    }

    #[test]
    fn recognises_prompts() {
        assert!(is_real_prompt(&prompt(1)));
        assert!(!is_real_prompt(&event(1, json!({ "type": "user", "message": { "content": "<local-command-stdout>Set model" } }))));
        assert!(!is_real_prompt(&event(1, json!({ "type": "user", "isSynthetic": true, "message": { "content": "x" } }))));
        assert_eq!(prompt_text(&json!([{ "type": "image" }, { "type": "text", "text": "a" }, { "type": "text", "text": "b" }])).as_deref(), Some("a\nb"));
        assert_eq!(prompt_text(&json!([{ "type": "tool_result" }])), None);
    }

    #[test]
    fn classifies_finished_turns() {
        let events = vec![
            event(1, json!({ "type": "result", "subtype": "success", "num_turns": 3, "total_cost_usd": 1.0 })),
            prompt(2),
            event(3, json!({ "type": "result", "subtype": "success", "num_turns": 0, "total_cost_usd": 1.0 })),
            event(4, json!({ "type": "assistant" })),
            event(5, json!({ "type": "result", "subtype": "success", "num_turns": 7, "total_cost_usd": 3.5 })),
        ];
        let done = classify_artifact_turn(&idle(), &events, "abc", Some("old"), 10_000_000, 600_000).unwrap();
        assert_eq!(done["status"], "done");
        assert_eq!(done["numTurns"], 7);
        assert_eq!(done["costUsd"], 2.5);
        assert_eq!(done["lastMessageRole"], "assistant");
        let unchanged = classify_artifact_turn(&idle(), &events, "abc", Some("abc"), 10_000_000, 600_000).unwrap();
        assert_eq!(unchanged["status"], "no_output");
        let empty = classify_artifact_turn(&idle(), &events, &EMPTY_SIGNATURE, None, 10_000_000, 600_000).unwrap();
        assert_eq!(empty["status"], "no_output");
    }

    #[test]
    fn classifies_running_and_waiting_turns() {
        let running = json!({ "worker_status": "running", "status_bucket": "working", "last_event_at": "2026-01-01T00:00:00Z" });
        let start = parse_time_ms(&json!("2026-01-01T00:00:00Z")).unwrap();
        assert_eq!(classify_artifact_turn(&running, &[], "x", None, start + 1_000, 600_000).unwrap()["status"], "generating");
        assert_eq!(classify_artifact_turn(&running, &[], "x", None, start + 700_000, 600_000).unwrap()["status"], "stalled");
        let waiting = json!({ "requires_action_details_list": [{ "tool_name": "Bash", "secret": "x" }] });
        let out = classify_artifact_turn(&waiting, &[], "x", None, 0, 600_000).unwrap();
        assert_eq!(out["status"], "awaiting_input");
        assert_eq!(out["requiresAction"], json!([{ "type": "unknown", "toolName": "Bash", "fields": ["secret", "tool_name"] }]));
        let interrupted = classify_artifact_turn(&idle(), &[prompt(1)], "x", None, 10_000_000, 600_000).unwrap();
        assert_eq!(interrupted["problem"], "idle_without_result");
    }

    #[test]
    fn classifies_chat_turns() {
        let messages = vec![
            json!({ "index": 0, "sender": "assistant", "content": [] }),
            json!({ "index": 1, "sender": "human", "content": [], "created_at": "2026-01-01T00:00:00Z" }),
            json!({ "index": 2, "sender": "assistant", "content": [], "stop_reason": "end_turn" }),
        ];
        assert_eq!(chat_conversation(&messages).len(), 2);
        assert_eq!(chat_prompt_count(&messages), 1);
        assert!(chat_idle(&messages, None));
        assert_eq!(classify_chat_turn(&messages, "new", Some("old"), None, 0)["status"], "done");
        let refused = vec![messages[1].clone(), json!({ "index": 2, "sender": "assistant", "content": [], "stop_reason": "refusal" })];
        assert_eq!(classify_chat_turn(&refused, "new", None, None, 0)["problem"], "result_refusal");
    }

    #[test]
    fn builds_approval_events() {
        let list = json!([
            { "request_id": "r1", "tool_name": "Bash", "tool_use_id": "t1", "input": { "command": "ls" } },
            { "request_id": "r2", "tool_name": "AskUserQuestion", "tool_use_id": "t2" },
            { "tool_name": "Write" },
        ]);
        let items = approvable_actions(Some(&list));
        assert_eq!(items.len(), 1);
        let allow = allow_event(&items[0], "u");
        assert_eq!(allow.pointer("/payload/response/response/behavior"), Some(&json!("allow")));
        assert_eq!(allow.pointer("/payload/response/response/updatedInput/command"), Some(&json!("ls")));
        assert_eq!(permission_mode_event("abcdefghij").pointer("/payload/request/mode"), Some(&json!(PERMISSION_MODE)));
    }
}
