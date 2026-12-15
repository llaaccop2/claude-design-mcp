//! Tool registry and dispatch shared by the MCP server and the CLI.

pub mod generate;
pub(crate) mod phase;
pub mod read;
pub mod review;

use std::sync::LazyLock;
use std::time::Instant;

use anyhow::{Result, bail};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;

use crate::accounts::{register_account, register_external_account, resolve_account};
use crate::artifacts::index;
use crate::history::{self, ToolCallRecord};
use crate::session::idle;

/// Tool names, descriptions and input schemas (kept identical to the Node server's artifacts backend).
pub static TOOLS: LazyLock<Value> = LazyLock::new(|| serde_json::from_str(include_str!("tools.json")).expect("tools.json"));

pub fn tool_names() -> Vec<String> {
    TOOLS.as_array().map(|tools| tools.iter().filter_map(|tool| tool["name"].as_str().map(str::to_string)).collect()).unwrap_or_default()
}

/// Per-call context: the resolved account and, for CLI `sync`, a progress stream.
#[derive(Clone, Debug, Default)]
pub struct Ctx {
    pub account: String,
    pub progress: Option<UnboundedSender<String>>,
}

impl Ctx {
    pub fn progress(&self, line: &str) {
        if let Some(progress) = &self.progress {
            let _ = progress.send(line.to_string());
        }
    }
}

/// `design_login` is the only way to add an account; other tools reject unknown names. Without an
/// explicit account, a known `projectId` routes to the account that created it.
pub fn resolve_account_for(tool: &str, args: &Value) -> Result<String> {
    if let Some(account) = args.get("account").filter(|value| !value.is_null()) {
        let Some(account) = account.as_str() else { bail!("Unknown account: {account}") };
        if tool != "design_login" {
            return resolve_account(Some(account));
        }
        // `ws` (with an optional `tokenFile`) records an external browser instead of an own profile.
        return match args.get("ws").and_then(Value::as_str) {
            Some(ws) => register_external_account(account, ws, args.get("tokenFile").and_then(Value::as_str)),
            None => register_account(account),
        };
    }
    if let Some(project_id) = args.get("projectId").and_then(Value::as_str)
        && let Some(account) = index::entry_str(project_id, "account")
    {
        return resolve_account(Some(&account));
    }
    resolve_account(None)
}

/// `caller` is transport metadata injected by the client, never a tool argument.
pub fn split_caller(args: Value) -> (Option<Value>, Value) {
    match args {
        Value::Object(mut object) => {
            let caller = object.remove("caller");
            (caller, Value::Object(object))
        }
        Value::Null => (None, json!({})),
        other => (None, other),
    }
}

async fn run(name: &str, args: Value, ctx: Ctx) -> Result<Value> {
    match name {
        "design_login" => generate::design_login(args, ctx).await,
        "design_create" => generate::design_create(args, ctx).await,
        "design_iterate" => generate::design_iterate(args, ctx).await,
        "design_edit" => generate::design_edit(args, ctx).await,
        "design_variants" => generate::design_variants(args, ctx).await,
        "design_system_sync" => generate::design_system_sync(args, ctx).await,
        "design_list" => read::design_list(args, ctx).await,
        "design_get" => read::design_get(args, ctx).await,
        "design_status" => read::design_status(args, ctx).await,
        "design_history" => read::design_history(args, ctx).await,
        "design_check" => read::design_check(args, ctx).await,
        "design_usage" => read::design_usage(args, ctx).await,
        "design_system_list" => read::design_system_list(args, ctx).await,
        "design_delete" => read::design_delete(args, ctx).await,
        "design_pull" => read::design_pull(args, ctx).await,
        "design_preview" => read::design_preview(args, ctx).await,
        "design_measure" => review::design_measure(args, ctx).await,
        "design_annotate" => review::design_annotate(args, ctx).await,
        "design_comments" => review::design_comments(args, ctx).await,
        "design_comment" => review::design_comment(args, ctx).await,
        "design_comment_resolve" => review::design_comment_resolve(args, ctx).await,
        other => bail!("unknown tool {other}"),
    }
}

/// Run one tool call end to end: account routing, idle-close bookkeeping and, when `record` is set,
/// the history line and the pull snapshot.
pub async fn call_tool(name: &str, raw_args: Value, progress: Option<UnboundedSender<String>>, record: bool) -> Result<Value> {
    if !tool_names().iter().any(|tool| tool == name) {
        bail!("unknown tool {name}");
    }
    let (caller, args) = split_caller(raw_args);
    let started = Instant::now();
    let account = resolve_account_for(name, &args);
    let outcome = match &account {
        Ok(account) => {
            idle::begin(account);
            let outcome = run(name, args.clone(), Ctx { account: account.clone(), progress }).await;
            idle::end(account);
            outcome
        }
        Err(error) => Err(anyhow::anyhow!("{error:#}")),
    };
    let duration_ms = started.elapsed().as_millis() as u64;
    let revision = if record { history::snapshot_for_tool_call(name, &args, outcome.as_ref().ok(), outcome.as_ref().err()) } else { None };
    if record {
        history::record_tool_call(ToolCallRecord {
            tool: name,
            args: &args,
            caller: caller.as_ref(),
            result: outcome.as_ref().ok(),
            error: outcome.as_ref().err(),
            duration_ms,
            revision: revision.as_deref(),
            account: account.as_ref().ok().map(String::as_str),
        });
    }
    let mut result = outcome?;
    if name == "design_pull"
        && let Value::Object(object) = &mut result
    {
        object.insert("revision".into(), json!(revision));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_has_a_schema() {
        let names = tool_names();
        assert_eq!(names.len(), 21);
        for tool in TOOLS.as_array().unwrap() {
            assert_eq!(tool["inputSchema"]["type"], "object", "{}", tool["name"]);
            assert!(tool["description"].as_str().is_some_and(|text| !text.is_empty()));
        }
    }

    #[test]
    fn splits_caller_metadata() {
        let (caller, rest) = split_caller(json!({ "caller": { "agent": "x" }, "projectId": "p" }));
        assert_eq!(caller, Some(json!({ "agent": "x" })));
        assert_eq!(rest, json!({ "projectId": "p" }));
    }
}
