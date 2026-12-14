//! Local call history (`events.ndjsonl`) and pull snapshots (`.revisions`), in the formats the
//! Node server writes, so tools that read its history keep working.
//!
//! Every dispatched tool call appends one JSON line to `<history dir>/events.ndjsonl`
//! (`CLAUDE_DESIGN_HISTORY_DIR`, default `~/.local/share/claude-design-mcp/history`).
//! A successful default-directory `design_pull` also copies the pulled manifest files into
//! `<pull dir parent>/.revisions/<projectId>/<revisionId>/` with a `.meta.json`, unless the content
//! is unchanged since the newest revision.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{LazyLock, Mutex};

use anyhow::{Result, anyhow, bail};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::util::{expand_home, now_iso, sanitize_rel_path, sha256_hex};

pub const HISTORY_SCHEMA_VERSION: u64 = 1;
pub const DEFAULT_HISTORY_DIR: &str = "~/.local/share/claude-design-mcp/history";
pub const HISTORY_FILE_NAME: &str = "events.ndjsonl";
pub const REVISION_SCHEMA_VERSION: u64 = 1;
pub const REVISIONS_DIR_NAME: &str = ".revisions";
pub const REVISION_META_NAME: &str = ".meta.json";
const STAGING_PREFIX: &str = ".staging-";
const CALLER_KEYS: [&str; 4] = ["directory", "sessionID", "agent", "project"];
const SUBMIT_TOOLS: [&str; 2] = ["design_create", "design_iterate"];
const FOLLOW_UP_TOOLS: [&str; 2] = ["design_check", "design_pull"];

/// projectId -> attemptId of the newest create/iterate submission in this process, so a later
/// `design_check`/`design_pull` joins back to the prompt that started the generation.
static LAST_ATTEMPT_BY_PROJECT: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);
static SEQ: AtomicU64 = AtomicU64::new(0);
static PROJECT_KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-][A-Za-z0-9._-]*$").unwrap());

/// One finished tool dispatch, as handed to [`record_tool_call`].
pub struct ToolCallRecord<'a> {
    pub tool: &'a str,
    pub args: &'a Value,
    pub caller: Option<&'a Value>,
    pub result: Option<&'a Value>,
    pub error: Option<&'a anyhow::Error>,
    pub duration_ms: u64,
    pub revision: Option<&'a str>,
    pub account: Option<&'a str>,
}

/// `CLAUDE_DESIGN_HISTORY_DIR` (absolute, `~` expanded) or [`DEFAULT_HISTORY_DIR`].
pub fn history_dir() -> PathBuf {
    let configured = std::env::var("CLAUDE_DESIGN_HISTORY_DIR").unwrap_or_default();
    let configured = configured.trim();
    absolute(expand_home(if configured.is_empty() { DEFAULT_HISTORY_DIR } else { configured }))
}

fn absolute(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

fn warn(event: &str, error: &anyhow::Error) {
    eprintln!("{}", json!({ "timestamp": now_iso(), "event": event, "error": format!("{error:#}") }));
}

/// A non-empty string, as the Node `text()` helper.
fn text(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|text| !text.is_empty())
}

fn first_text<'a>(values: &[Option<&'a Value>]) -> Option<&'a str> {
    values.iter().find_map(|value| text(*value))
}

fn flag(value: Option<&Value>) -> Value {
    value.and_then(Value::as_bool).map_or(Value::Null, Value::Bool)
}

fn opt(value: Option<&str>) -> Value {
    value.map_or(Value::Null, |text| json!(text))
}

/// JavaScript `String(value)` for the values a tool result can carry.
fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Object(_) => "[object Object]".into(),
        Value::Array(items) => items.iter().map(|item| if item.is_null() { String::new() } else { js_string(item) }).collect::<Vec<_>>().join(","),
        other => other.to_string(),
    }
}

/// The whitelisted caller fields, or `None` when none is a non-empty string.
pub fn normalize_caller(value: Option<&Value>) -> Option<Value> {
    let object = value?.as_object()?;
    let caller: Map<String, Value> = CALLER_KEYS.iter().filter_map(|key| text(object.get(*key)).map(|found| (key.to_string(), json!(found)))).collect();
    (!caller.is_empty()).then_some(Value::Object(caller))
}

/// Whitelist only: file bytes, base64 payloads and environment values never reach the log.
fn summarize_result(result: Option<&Value>) -> Value {
    let Some(result) = result.filter(|result| result.is_object()) else { return Value::Null };
    let mut summary = Map::new();
    if let Some(session_id) = first_text(&[result.get("sessionId"), result.pointer("/project/sessionId")]) {
        summary.insert("sessionId".into(), json!(session_id));
    }
    if let Some(backend) = text(result.get("backend")) {
        summary.insert("backend".into(), json!(backend));
    }
    if let Some(project_id) = first_text(&[result.get("projectId"), result.pointer("/project/projectId")]) {
        summary.insert("projectId".into(), json!(project_id));
    }
    for key in ["reused", "submitted", "pending", "skipped", "timedOut"] {
        if let Some(value) = result.get(key).filter(|value| value.is_boolean()) {
            summary.insert(key.into(), value.clone());
        }
    }
    if let Some(artifact_id) = result.get("artifactId").filter(|value| value.is_string()) {
        summary.insert("artifactId".into(), artifact_id.clone());
    }
    if let Some(mismatched) = result.pointer("/verified/mismatched").and_then(Value::as_array) {
        summary.insert("verifiedMismatched".into(), json!(mismatched.len()));
    }
    if let Some(turns) = result.get("turns").and_then(Value::as_array) {
        summary.insert("turns".into(), json!(turns.len()));
    }
    if let Some(status) = text(result.get("status")) {
        summary.insert("status".into(), json!(status));
    }
    if let Some(files) = result.get("files").and_then(Value::as_array) {
        summary.insert("files".into(), json!(files.len()));
    }
    if let Some(errors) = result.get("errors").and_then(Value::as_array) {
        summary.insert("errors".into(), json!(errors.len()));
    }
    for key in ["signature", "remoteUpdatedAt"] {
        if let Some(value) = result.get(key).filter(|value| value.is_string()) {
            summary.insert(key.into(), value.clone());
        }
    }
    for key in ["url", "dir"] {
        if let Some(value) = text(result.get(key)) {
            summary.insert(key.into(), json!(value));
        }
    }
    if summary.is_empty() { Value::Null } else { Value::Object(summary) }
}

/// `design_variants` returns `variants`; each named project keeps fan-out cards distinguishable.
fn variant_projects(result: Option<&Value>) -> Value {
    let Some(variants) = result.and_then(|result| result.get("variants")).and_then(Value::as_array) else { return Value::Null };
    Value::Array(
        variants
            .iter()
            .filter(|variant| text(variant.get("projectId")).is_some())
            .map(|variant| json!({ "projectId": variant["projectId"], "name": opt(text(variant.get("name"))) }))
            .collect(),
    )
}

fn variant_failure_note(result: Option<&Value>) -> Option<String> {
    let variants = result?.get("variants")?.as_array()?;
    let failed = variants.iter().filter(|variant| text(variant.get("projectId")).is_none()).count();
    (failed > 0).then(|| format!("{failed}/{} variants failed", variants.len()))
}

/// Snapshot eligibility downstream keys off this field alone; zip wins when both zip and dir are set.
fn pull_kind(tool: &str, args: &Value) -> Option<&'static str> {
    if tool != "design_pull" {
        return None;
    }
    if args.get("zip").and_then(Value::as_bool) == Some(true) {
        return Some("zip");
    }
    Some(if text(args.get("dir")).is_none() { "default" } else { "custom-dir" })
}

fn attempt_id_for(tool: &str, project_id: Option<&str>) -> Option<String> {
    let mut attempts = LAST_ATTEMPT_BY_PROJECT.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if SUBMIT_TOOLS.contains(&tool) {
        let attempt_id = uuid::Uuid::new_v4().to_string();
        if let Some(project_id) = project_id {
            attempts.insert(project_id.to_string(), attempt_id.clone());
        }
        return Some(attempt_id);
    }
    if FOLLOW_UP_TOOLS.contains(&tool) {
        return project_id.and_then(|project_id| attempts.get(project_id).cloned());
    }
    None
}

/// One event per dispatched call: advances `seq` and mints the create/iterate `attemptId`.
pub fn build_tool_event(record: &ToolCallRecord<'_>) -> Value {
    let empty = json!({});
    let args = if record.args.is_object() { record.args } else { &empty };
    let result = record.result;
    let field = |key: &str| result.and_then(|result| result.get(key));
    let nested = |pointer: &str| result.and_then(|result| result.pointer(pointer));
    let sync_refused = record.tool == "design_system_sync" && field("ok") == Some(&Value::Bool(false));
    let ok = record.error.is_none() && !sync_refused;
    let error = if ok {
        opt(variant_failure_note(result).as_deref())
    } else if let Some(error) = record.error {
        json!(format!("{error:#}"))
    } else {
        // JavaScript `errorText`: falsy values are no error, objects contribute their message.
        match field("error") {
            None | Some(Value::Null | Value::Bool(false)) => Value::Null,
            Some(Value::String(text)) if text.is_empty() => Value::Null,
            Some(Value::Number(number)) if number.as_f64() == Some(0.0) => Value::Null,
            Some(Value::Object(object)) => json!(text(object.get("message")).map_or_else(|| "[object Object]".to_string(), str::to_string)),
            Some(other) => json!(js_string(other)),
        }
    };
    let project_id = first_text(&[args.get("projectId"), field("projectId"), nested("/project/projectId")]);
    let seq = SEQ.fetch_add(1, AtomicOrdering::SeqCst) + 1;
    json!({
        "v": HISTORY_SCHEMA_VERSION,
        "eventId": uuid::Uuid::new_v4().to_string(),
        "seq": seq,
        "ts": now_iso(),
        "tool": opt(Some(record.tool).filter(|tool| !tool.is_empty())),
        "durationMs": record.duration_ms,
        "ok": ok,
        "error": error,
        "projectId": opt(project_id),
        "projects": variant_projects(result),
        "projectName": opt(first_text(&[args.get("name"), field("name"), nested("/project/name"), field("systemName")])),
        "prompt": opt(text(args.get("prompt"))),
        "model": opt(text(args.get("model"))),
        "designSystem": opt(text(args.get("designSystem"))),
        "withoutDesignSystem": flag(args.get("withoutDesignSystem")),
        "withoutDesignSystemReason": opt(text(args.get("withoutDesignSystemReason"))),
        "wait": flag(args.get("wait")),
        "attemptId": opt(attempt_id_for(record.tool, project_id).as_deref()),
        "caller": normalize_caller(record.caller),
        "pullKind": opt(pull_kind(record.tool, args)),
        "revision": opt(record.revision.filter(|revision| !revision.is_empty())),
        "backend": if ok { json!(text(field("backend")).unwrap_or("artifacts")) } else { Value::Null },
        "sessionId": if ok { opt(first_text(&[field("sessionId"), nested("/project/sessionId")])) } else { Value::Null },
        "account": opt(record.account),
        "result": summarize_result(result),
    })
}

fn append_line(dir: &Path, line: &str) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    // One append of the whole line: concurrent appenders never interleave a half line.
    options.open(dir.join(HISTORY_FILE_NAME))?.write_all(format!("{line}\n").as_bytes())?;
    Ok(())
}

/// Append one history line per dispatch; never fails the call (failures are warned on stderr).
pub fn record_tool_call(record: ToolCallRecord<'_>) {
    let event = build_tool_event(&record);
    match serde_json::to_string(&event) {
        Ok(line) => {
            if let Err(error) = append_line(&history_dir(), &line) {
                warn("history.write_failed", &error);
            }
        }
        Err(error) => warn("history.build_failed", &error.into()),
    }
}

// ---- revision snapshots ----

/// `<YYYYMMDDTHHmmssSSS>-<uuid8>`: lexicographic order is chronological, the suffix avoids collisions.
fn new_revision_id() -> String {
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S%3f");
    format!("{stamp}-{}", &uuid::Uuid::new_v4().to_string()[..8])
}

/// The id becomes a directory name, and a projectId can come from a tool argument.
fn revision_project_key(project_id: Option<&str>) -> Option<&str> {
    project_id.filter(|key| PROJECT_KEY.is_match(key))
}

/// JavaScript string order (UTF-16 code units), which differs from byte order above U+FFFF.
fn js_cmp(left: &str, right: &str) -> Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

struct Digest {
    path: String,
    bytes: usize,
    sha256: String,
    body: Vec<u8>,
}

/// Manifest entries only: reading the pulled tree would snapshot files this pull never wrote.
fn manifest_digests(dir: &Path, files: &[Value]) -> Result<Vec<Digest>> {
    let mut digests: Vec<Digest> = Vec::new();
    for file in files {
        let raw = match file.get("path") {
            Some(Value::String(path)) => path.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => js_string(other),
        };
        let rel = sanitize_rel_path(&raw)?.to_string_lossy().into_owned();
        if digests.iter().any(|digest| digest.path == rel) {
            continue;
        }
        let body = std::fs::read(dir.join(&rel)).map_err(|error| anyhow!("read {}: {error}", dir.join(&rel).display()))?;
        digests.push(Digest { sha256: sha256_hex(&body), bytes: body.len(), path: rel, body });
    }
    digests.sort_by(|left, right| js_cmp(&left.path, &right.path));
    Ok(digests)
}

/// One hash over every (path, sha256) pair: equal aggregates mean every file matched.
fn aggregate_hash(entries: &[Digest]) -> String {
    let joined: String = entries.iter().map(|entry| format!("{}\0{}\n", entry.path, entry.sha256)).collect();
    sha256_hex(joined.as_bytes())
}

/// The newest revision's meta; anything unreadable means "snapshot anyway".
fn previous_meta(project_root: &Path) -> Option<Value> {
    let mut names: Vec<String> = std::fs::read_dir(project_root)
        .ok()?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .collect();
    names.sort_by(|left, right| js_cmp(left, right));
    let newest = names.last()?;
    let meta: Value = serde_json::from_str(&std::fs::read_to_string(project_root.join(newest).join(REVISION_META_NAME)).ok()?).ok()?;
    meta.get("hash").is_some_and(Value::is_string).then_some(meta)
}

fn write_revision(staging: &Path, project_key: &str, revision_id: &str, entries: &[Digest], hash: &str, incomplete: bool, error_count: usize) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(staging)?;
    for entry in entries {
        let target = staging.join(&entry.path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&target, &entry.body)?;
    }
    let meta = json!({
        "v": REVISION_SCHEMA_VERSION,
        "revisionId": revision_id,
        "projectId": project_key,
        "pullTs": now_iso(),
        "fileCount": entries.len(),
        "hash": hash,
        "incomplete": incomplete,
        "errorCount": error_count,
        "files": entries.iter().map(|entry| json!({ "path": entry.path, "bytes": entry.bytes, "sha256": entry.sha256 })).collect::<Vec<_>>(),
    });
    std::fs::write(staging.join(REVISION_META_NAME), format!("{}\n", serde_json::to_string_pretty(&meta)?))?;
    Ok(())
}

/// Copy a pull's manifest files into `<dirname(dir)>/.revisions/<projectId>/<revisionId>/`
/// (written to a `.staging-*` directory, then renamed). Returns the revision id, or `None` when the
/// content (and its completeness) is unchanged since the newest revision or the snapshot failed.
pub fn snapshot_revision(project_id: Option<&str>, dir: Option<&str>, files: &[Value], error_count: usize) -> Option<String> {
    let project_key = revision_project_key(project_id)?;
    let pulled_dir = dir.filter(|dir| !dir.is_empty())?;
    let source = absolute(expand_home(pulled_dir));
    let project_root = source.parent().unwrap_or(&source).join(REVISIONS_DIR_NAME).join(project_key);
    let revision_id = new_revision_id();
    let staging = project_root.join(format!("{STAGING_PREFIX}{revision_id}"));
    let attempt = || -> Result<Option<String>> {
        let entries = manifest_digests(&source, files)?;
        let hash = aggregate_hash(&entries);
        let incomplete = error_count > 0;
        // Completeness is part of the identity: an incomplete -> complete flip over identical bytes
        // still mints a revision.
        if let Some(previous) = previous_meta(&project_root)
            && previous["hash"] == hash.as_str()
            && previous.get("incomplete") == Some(&Value::Bool(incomplete))
        {
            return Ok(None);
        }
        write_revision(&staging, project_key, &revision_id, &entries, &hash, incomplete, error_count)?;
        let final_dir = project_root.join(&revision_id);
        if final_dir.exists() {
            bail!("revision directory already exists: {}", final_dir.display());
        }
        std::fs::rename(&staging, final_dir)?;
        Ok(Some(revision_id.clone()))
    };
    match attempt() {
        Ok(revision) => revision,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&staging);
            warn("history.snapshot_failed", &error);
            None
        }
    }
}

/// Snapshot a finished default-directory `design_pull` into the revision store; `None` when nothing
/// was recorded. zip and custom-dir pulls are never snapshotted.
pub fn snapshot_for_tool_call(tool: &str, args: &Value, result: Option<&Value>, error: Option<&anyhow::Error>) -> Option<String> {
    let result = result.filter(|result| result.is_object())?;
    if tool != "design_pull" || error.is_some() {
        return None;
    }
    let empty = json!({});
    let args = if args.is_object() { args } else { &empty };
    if pull_kind(tool, args) != Some("default") {
        return None;
    }
    let project_id = first_text(&[args.get("projectId"), result.get("projectId"), result.pointer("/project/projectId")]);
    let files = result.get("files").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let errors = result.get("errors").and_then(Value::as_array).map_or(0, Vec::len);
    snapshot_revision(project_id, text(result.get("dir")), files, errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record<'a>(tool: &'a str, args: &'a Value, result: Option<&'a Value>, error: Option<&'a anyhow::Error>) -> ToolCallRecord<'a> {
        ToolCallRecord { tool, args, caller: None, result, error, duration_ms: 12, revision: None, account: Some("main") }
    }

    #[test]
    fn summarizes_only_whitelisted_fields() {
        let result = json!({
            "project": { "projectId": "p1", "sessionId": "cse_1", "name": "Name" },
            "backend": "artifacts",
            "files": [{ "path": "a.html", "bytes": 3 }],
            "errors": [],
            "signature": "abc",
            "text": "secret file body",
            "dir": "/tmp/x",
        });
        let event = build_tool_event(&record("design_pull", &json!({}), Some(&result), None));
        assert_eq!(
            event["result"],
            json!({ "sessionId": "cse_1", "backend": "artifacts", "projectId": "p1", "files": 1, "errors": 0, "signature": "abc", "dir": "/tmp/x" })
        );
        assert_eq!(event["projectId"], "p1");
        assert_eq!(event["projectName"], "Name");
        assert_eq!(event["sessionId"], "cse_1");
        assert_eq!(event["pullKind"], "default");
        assert_eq!(event["v"], 1);
        assert!(!event.to_string().contains("secret file body"));
    }

    #[test]
    fn failed_calls_have_no_backend_and_carry_the_message() {
        let error = anyhow!("boom");
        let event = build_tool_event(&record("design_get", &json!({ "projectId": "p" }), None, Some(&error)));
        assert_eq!(event["ok"], false);
        assert_eq!(event["error"], "boom");
        assert_eq!(event["backend"], Value::Null);
        assert_eq!(event["result"], Value::Null);
        assert_eq!(event["pullKind"], Value::Null);
    }

    #[test]
    fn refused_sync_is_not_ok() {
        let result = json!({ "ok": false, "error": "denied", "backend": "artifacts" });
        let event = build_tool_event(&record("design_system_sync", &json!({}), Some(&result), None));
        assert_eq!(event["ok"], false);
        assert_eq!(event["error"], "denied");
        assert_eq!(event["backend"], Value::Null);
    }

    #[test]
    fn follow_ups_join_the_latest_submission() {
        let args = json!({ "projectId": "history-attempt-project", "prompt": "make it" });
        let submitted = build_tool_event(&record("design_iterate", &args, None, None));
        let checked = build_tool_event(&record("design_check", &args, None, None));
        assert!(submitted["attemptId"].is_string());
        assert_eq!(submitted["attemptId"], checked["attemptId"]);
        assert_eq!(build_tool_event(&record("design_status", &args, None, None))["attemptId"], Value::Null);
        assert!(checked["seq"].as_u64() > submitted["seq"].as_u64());
    }

    #[test]
    fn variants_list_projects_and_failures() {
        let result = json!({ "variants": [{ "projectId": "a", "name": "A" }, { "error": "x" }] });
        let event = build_tool_event(&record("design_variants", &json!({}), Some(&result), None));
        assert_eq!(event["projects"], json!([{ "projectId": "a", "name": "A" }]));
        assert_eq!(event["error"], "1/2 variants failed");
        assert_eq!(event["ok"], true);
    }

    #[test]
    fn pull_kinds() {
        assert_eq!(pull_kind("design_pull", &json!({ "zip": true, "dir": "x" })), Some("zip"));
        assert_eq!(pull_kind("design_pull", &json!({ "dir": "x" })), Some("custom-dir"));
        assert_eq!(pull_kind("design_pull", &json!({ "dir": "" })), Some("default"));
        assert_eq!(pull_kind("design_get", &json!({})), None);
    }

    #[test]
    fn caller_keeps_known_text_fields() {
        assert_eq!(normalize_caller(Some(&json!({ "agent": "x", "other": "y", "project": "" }))), Some(json!({ "agent": "x" })));
        assert_eq!(normalize_caller(Some(&json!({ "other": "y" }))), None);
        assert_eq!(normalize_caller(Some(&json!("agent"))), None);
    }

    #[test]
    fn revision_ids_sort_chronologically() {
        let id = new_revision_id();
        assert_eq!(id.len(), "20261215T010203456-abcdef12".len());
        assert_eq!(&id[8..9], "T");
        assert!(revision_project_key(Some("../x")).is_none());
        assert!(revision_project_key(Some(".hidden")).is_none());
        assert_eq!(revision_project_key(Some("123e4567-e89b")), Some("123e4567-e89b"));
    }

    #[test]
    fn snapshots_new_content_once_and_completeness_flips() {
        let temp = tempfile::tempdir().unwrap();
        let pulled = temp.path().join("Design");
        std::fs::create_dir_all(pulled.join("sub")).unwrap();
        std::fs::write(pulled.join("index.html"), b"<html/>").unwrap();
        std::fs::write(pulled.join("sub").join("a.css"), b"a{}").unwrap();
        let dir = pulled.to_string_lossy().into_owned();
        let files = vec![json!({ "path": "sub/a.css", "bytes": 3 }), json!({ "path": "index.html", "bytes": 7 }), json!({ "path": "index.html" })];

        let first = snapshot_revision(Some("proj"), Some(&dir), &files, 0).expect("first snapshot");
        let root = temp.path().join(REVISIONS_DIR_NAME).join("proj");
        let meta: Value = serde_json::from_str(&std::fs::read_to_string(root.join(&first).join(REVISION_META_NAME)).unwrap()).unwrap();
        assert_eq!(meta["fileCount"], 2);
        assert_eq!(meta["incomplete"], false);
        assert_eq!(meta["files"][0]["path"], "index.html");
        assert_eq!(meta["files"][0]["sha256"], sha256_hex(b"<html/>"));
        let sub = format!("sub{}a.css", std::path::MAIN_SEPARATOR);
        let expected = sha256_hex(format!("index.html\0{}\n{sub}\0{}\n", sha256_hex(b"<html/>"), sha256_hex(b"a{}")).as_bytes());
        assert_eq!(meta["hash"], expected);
        assert_eq!(std::fs::read(root.join(&first).join("sub").join("a.css")).unwrap(), b"a{}");

        assert_eq!(snapshot_revision(Some("proj"), Some(&dir), &files, 0), None, "unchanged content");
        let incomplete = snapshot_revision(Some("proj"), Some(&dir), &files, 1).expect("completeness flip");
        assert_ne!(incomplete, first);
        let leftovers: Vec<_> =
            std::fs::read_dir(&root).unwrap().filter_map(|entry| entry.ok()).filter(|entry| entry.file_name().to_string_lossy().starts_with('.')).collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn snapshot_refuses_escaping_or_missing_files() {
        let temp = tempfile::tempdir().unwrap();
        let pulled = temp.path().join("Design");
        std::fs::create_dir_all(&pulled).unwrap();
        let dir = pulled.to_string_lossy().into_owned();
        assert_eq!(snapshot_revision(Some("proj"), Some(&dir), &[json!({ "path": "../x" })], 0), None);
        assert_eq!(snapshot_revision(Some("proj"), Some(&dir), &[json!({ "path": "missing.html" })], 0), None);
        let root = temp.path().join(REVISIONS_DIR_NAME).join("proj");
        assert!(std::fs::read_dir(&root).map(|entries| entries.count()).unwrap_or(0) == 0);
    }

    #[test]
    fn only_default_pulls_snapshot() {
        let result = json!({ "projectId": "p", "dir": "/nonexistent", "files": [] });
        assert_eq!(snapshot_for_tool_call("design_pull", &json!({ "zip": true }), Some(&result), None), None);
        assert_eq!(snapshot_for_tool_call("design_get", &json!({}), Some(&result), None), None);
        let error = anyhow!("x");
        assert_eq!(snapshot_for_tool_call("design_pull", &json!({}), Some(&result), Some(&error)), None);
    }

    #[test]
    fn js_order_is_utf16() {
        assert_eq!(js_cmp("\u{FF5E}", "\u{1F600}"), Ordering::Greater);
        assert_eq!(js_cmp("a", "b"), Ordering::Less);
    }
}
