//! `design_edit`: literal replacements applied by Claude through one iterate turn, then verified
//! against the file read back. Port of `artifacts/edit.mjs`.

use anyhow::{Result, bail};
use serde_json::{Map, Value, json};

use super::js;

/// A project file as read for editing: its text (`None` for binary files) and manifest version.
#[derive(Clone, Debug)]
pub struct FileText {
    pub text: Option<String>,
    pub version: Value,
}

struct Edit {
    old: String,
    new: String,
}

/// Non-overlapping occurrences of `literal` (an empty literal "occurs" between every UTF-16 unit).
fn occurrences(text: &str, literal: &str) -> usize {
    if literal.is_empty() { text.encode_utf16().count() + 1 } else { text.matches(literal).count() }
}

fn parse_edits(value: Option<&Value>) -> Result<Vec<Edit>> {
    let Some(items) = value.and_then(Value::as_array).filter(|items| !items.is_empty()) else { bail!("edits must be a non-empty array") };
    items
        .iter()
        .enumerate()
        .map(|(index, item)| match (item.get("oldString").and_then(Value::as_str), item.get("newString").and_then(Value::as_str)) {
            (Some(old), Some(new)) if !old.is_empty() => Ok(Edit { old: old.into(), new: new.into() }),
            _ => bail!("edit {index}: oldString must be non-empty and newString must be a string"),
        })
        .collect()
}

/// Per-edit verification failures once the turn rewrote the file. An exact match with the locally
/// applied edits is the strongest proof; otherwise (Claude re-serialised the file) each edit must
/// move exactly one occurrence, counting an oldString nested in its newString.
fn verification_failures(edits: &[Edit], before: &str, after: &str) -> Vec<String> {
    let expected = edits.iter().fold(before.to_string(), |text, edit| text.replacen(&edit.old, &edit.new, 1));
    if after == expected {
        return Vec::new();
    }
    edits
        .iter()
        .enumerate()
        .filter_map(|(index, edit)| {
            let old_count = occurrences(after, &edit.old);
            let want_old = occurrences(before, &edit.old) - 1 + occurrences(&edit.new, &edit.old);
            // A deletion (empty newString) has no occurrence to count; only the oldString delta proves it.
            if edit.new.is_empty() {
                return (old_count != want_old).then(|| format!("edit {index}: oldString count {old_count} (want {want_old})"));
            }
            let new_count = occurrences(after, &edit.new);
            let want_new = occurrences(before, &edit.new) + 1;
            (old_count != want_old || new_count != want_new)
                .then(|| format!("edit {index}: oldString count {old_count} (want {want_old}), newString count {new_count} (want {want_new})"))
        })
        .collect()
}

/// Validate the edits, read the file with `read`, run one iterate turn (`iterate` gets the iterate
/// arguments), read the file again and verify every edit landed.
pub async fn edit<Read, Turn>(args: &Value, read: impl Fn() -> Read, iterate: impl FnOnce(Value) -> Turn) -> Result<Value>
where
    Read: Future<Output = Result<FileText>>,
    Turn: Future<Output = Result<Value>>,
{
    let edits = parse_edits(args.get("edits"))?;
    let before = read().await?;
    let Some(before_text) = before.text else { bail!("design_edit requires a text file") };
    let mut blocks = Vec::with_capacity(edits.len());
    for (index, edit) in edits.iter().enumerate() {
        let count = occurrences(&before_text, &edit.old);
        if count != 1 {
            bail!("edit {index}: oldString must occur exactly once (found {count})");
        }
        blocks.push(format!("{}. REPLACE:\n<<<\n{}\n>>>\nWITH:\n<<<\n{}\n>>>", index + 1, edit.old, edit.new));
    }
    let path = args.get("path").map(js::string).unwrap_or_else(|| "undefined".into());
    let prompt = format!(
        "Apply exactly these literal replacements to the project file {path} and change nothing else. Do not create or delete files.\n{}",
        blocks.join("\n\n")
    );
    let mut turn_args = Map::new();
    turn_args.insert("projectId".into(), args.get("projectId").cloned().unwrap_or(Value::Null));
    turn_args.insert("prompt".into(), json!(prompt));
    for key in ["model", "effort"] {
        if let Some(value) = args.get(key) {
            turn_args.insert(key.into(), value.clone());
        }
    }
    turn_args.insert("wait".into(), json!(true));
    turn_args.insert("timeoutMs".into(), json!(240_000));
    let turn = iterate(Value::Object(turn_args)).await?;
    let after = read().await?;
    let Some(after_text) = after.text else { bail!("design_edit verification failed: file is no longer text") };
    let failures = verification_failures(&edits, &before_text, &after_text);
    if !failures.is_empty() {
        bail!("design_edit verification failed: {}", failures.join("; "));
    }
    let mut result = Map::new();
    result.insert("projectId".into(), args.get("projectId").cloned().unwrap_or(Value::Null));
    result.insert("path".into(), args.get("path").cloned().unwrap_or(Value::Null));
    if let Some(session_id) = turn.get("sessionId") {
        result.insert("sessionId".into(), session_id.clone());
    }
    result.insert("backend".into(), json!("artifacts"));
    result.insert("applied".into(), json!(edits.len()));
    result.insert("verified".into(), json!(true));
    result.insert("version".into(), after.version);
    Ok(Value::Object(result))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    const ID: &str = "123e4567-e89b-42d3-a456-426614174000";

    async fn run(before: &str, after: &str, edits: Value, turn: Value) -> (Result<Value>, Option<Value>) {
        let reads = Mutex::new(0);
        let received = Mutex::new(None);
        let outcome = edit(
            &json!({ "projectId": ID, "path": "card.html", "edits": edits }),
            || {
                let mut reads = reads.lock().unwrap();
                *reads += 1;
                std::future::ready(Ok(FileText { text: Some(if *reads == 1 { before } else { after }.to_string()), version: json!(*reads) }))
            },
            |args: Value| {
                *received.lock().unwrap() = Some(args);
                std::future::ready(Ok(turn))
            },
        )
        .await;
        (outcome, received.into_inner().unwrap())
    }

    #[tokio::test]
    async fn chat_edit_result_omits_the_session() {
        let (result, turn) = run("a", "b", json!([{ "oldString": "a", "newString": "b" }]), json!({ "url": "chat" })).await;
        let result = result.unwrap();
        assert_eq!(result, json!({ "projectId": ID, "path": "card.html", "backend": "artifacts", "applied": 1, "verified": true, "version": 2 }));
        let turn = turn.unwrap();
        assert_eq!((turn["wait"].as_bool(), turn["timeoutMs"].as_u64()), (Some(true), Some(240_000)));
        assert_eq!(
            turn["prompt"],
            "Apply exactly these literal replacements to the project file card.html and change nothing else. Do not create or delete files.\n1. REPLACE:\n<<<\na\n>>>\nWITH:\n<<<\nb\n>>>"
        );
    }

    #[tokio::test]
    async fn cowork_edit_reports_the_session() {
        let (result, _) = run("x a y", "x b y", json!([{ "oldString": "a", "newString": "b" }]), json!({ "sessionId": "cse_1" })).await;
        assert_eq!(result.unwrap()["sessionId"], "cse_1");
    }

    #[tokio::test]
    async fn refuses_invalid_or_ambiguous_edits_before_any_turn() {
        for (edits, message) in [
            (json!([]), "edits must be a non-empty array"),
            (json!("x"), "edits must be a non-empty array"),
            (json!([{ "oldString": "", "newString": "b" }]), "edit 0: oldString must be non-empty and newString must be a string"),
            (json!([{ "oldString": "a" }]), "edit 0: oldString must be non-empty and newString must be a string"),
            (json!([{ "oldString": "a", "newString": "b" }, { "oldString": "z", "newString": "y" }]), "edit 1: oldString must occur exactly once (found 0)"),
            (json!([{ "oldString": "a", "newString": "b" }]), "edit 0: oldString must occur exactly once (found 2)"),
        ] {
            let before = if message.contains("found 2") { "a a" } else { "a" };
            let (result, turn) = run(before, before, edits, json!({})).await;
            assert_eq!(result.unwrap_err().to_string(), message);
            assert!(turn.is_none());
        }
    }

    #[test]
    fn verifies_reserialised_files_by_occurrence_counts() {
        let edits = [Edit { old: "red".into(), new: "blue".into() }];
        // Exact: the local replacement matches.
        assert!(verification_failures(&edits, "<p>red</p>", "<p>blue</p>").is_empty());
        // Re-serialised but every occurrence moved once.
        assert!(verification_failures(&edits, "<p>red</p>", "<p >blue</p >").is_empty());
        assert_eq!(verification_failures(&edits, "<p>red</p>", "<p>red</p>"), ["edit 0: oldString count 1 (want 0), newString count 0 (want 1)"]);
        // An oldString nested in its newString stays counted.
        let nested = [Edit { old: "a".into(), new: "aa".into() }];
        assert!(verification_failures(&nested, "a", " aa").is_empty());
        let deletion = [Edit { old: "x".into(), new: String::new() }];
        assert!(verification_failures(&deletion, "axb", "a b").is_empty());
        assert_eq!(verification_failures(&deletion, "axb", "axb "), ["edit 0: oldString count 1 (want 0)"]);
    }

    #[tokio::test]
    async fn a_turn_that_misses_an_edit_fails_verification() {
        let (result, _) = run("a", "a", json!([{ "oldString": "a", "newString": "b" }]), json!({})).await;
        assert_eq!(result.unwrap_err().to_string(), "design_edit verification failed: edit 0: oldString count 1 (want 0), newString count 0 (want 1)");
    }
}
