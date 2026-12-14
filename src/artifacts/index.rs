//! `<state dir>/artifacts-index.json`: what this server knows about each artifact it touched
//! (session ids, chat ids, surface, submit bookkeeping, grounding Design System, account). Shared with the Node server.

use std::path::PathBuf;

use anyhow::{Result, bail};
use serde_json::{Map, Value, json};

use crate::util::{nfc, parse_time_ms, state_dir, write_private};

fn index_path() -> PathBuf {
    state_dir().join("artifacts-index.json")
}

const STRING_FIELDS: [&str; 10] =
    ["name", "sessionId", "workspaceSessionId", "chatId", "surface", "lastSubmitSignature", "submittedAt", "pendingCreateAt", "account", "designSystemId"];

fn valid_entry(value: &Value) -> bool {
    let Some(entry) = value.as_object() else { return false };
    STRING_FIELDS.iter().all(|field| matches!(entry.get(*field), None | Some(Value::Null) | Some(Value::String(_))))
        && match entry.get("promptCountAtSubmit") {
            None => true,
            Some(count) => count.as_u64().is_some(),
        }
}

/// `byArtifact` entries, empty when the file is missing or invalid.
pub fn read_index() -> Map<String, Value> {
    let Ok(text) = std::fs::read_to_string(index_path()) else { return Map::new() };
    let Ok(index) = serde_json::from_str::<Value>(&text) else { return Map::new() };
    if index.get("v").and_then(Value::as_u64) != Some(1) {
        return Map::new();
    }
    match index.get("byArtifact").and_then(Value::as_object) {
        Some(entries) if entries.values().all(valid_entry) => entries.clone(),
        _ => Map::new(),
    }
}

fn write_index(entries: Map<String, Value>) -> Result<()> {
    let text = format!("{}\n", serde_json::to_string_pretty(&json!({ "v": 1, "byArtifact": entries }))?);
    write_private(&index_path(), text.as_bytes())
}

pub fn entry(id: &str) -> Option<Map<String, Value>> {
    read_index().get(id).and_then(Value::as_object).cloned()
}

pub fn entry_str(id: &str, field: &str) -> Option<String> {
    entry(id)?.get(field).and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_string)
}

/// Merge `patch` into the entry of `id`; the entry's account becomes `patch.account` or `account`.
pub fn update_entry(id: &str, patch: Value, account: &str) -> Result<Map<String, Value>> {
    let mut index = read_index();
    let mut entry = index.get(id).and_then(Value::as_object).cloned().unwrap_or_default();
    let mut patch = match patch {
        Value::Object(patch) => patch,
        _ => Map::new(),
    };
    let account = patch.remove("account").filter(Value::is_string).unwrap_or_else(|| json!(account));
    entry.extend(patch);
    entry.insert("account".into(), account);
    let value = Value::Object(entry.clone());
    if !valid_entry(&value) {
        bail!("Invalid artifacts index entry: {id}");
    }
    index.insert(id.to_string(), value);
    write_index(index)?;
    Ok(entry)
}

pub fn remove_entry(id: &str) -> Result<()> {
    let mut index = read_index();
    if index.remove(id).is_some() {
        write_index(index)?;
    }
    Ok(())
}

/// The newest entry of `account` whose name equals `name` (NFC), with `projectId` added.
pub fn find_by_name(name: &str, account: &str) -> Option<Map<String, Value>> {
    let target = nfc(name);
    let mut matches: Vec<(String, Map<String, Value>)> = read_index()
        .into_iter()
        .filter_map(|(id, value)| Some((id, value.as_object()?.clone())))
        .filter(|(_, entry)| {
            entry.get("account").and_then(Value::as_str).unwrap_or("main") == account
                && entry.get("name").and_then(Value::as_str).is_some_and(|entry_name| nfc(entry_name) == target)
        })
        .collect();
    matches.sort_by_key(|(_, entry)| std::cmp::Reverse(entry.get("submittedAt").and_then(parse_time_ms).unwrap_or(0)));
    matches.into_iter().next().map(|(id, mut entry)| {
        entry.insert("projectId".into(), json!(id));
        entry
    })
}
