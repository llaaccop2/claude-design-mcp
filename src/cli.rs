//! Command-line mode: the same tools without an MCP client.

use std::collections::HashMap;

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value, json};

use crate::accounts::resolve_account;
use crate::tools::{TOOLS, call_tool};

pub const USAGE: &str = "usage: claude-design-mcp [<command> ...]
  (no command)                      run the MCP server on stdio
  login [--account NAME] [--ws URL [--token-file F]]
                                    open Chrome to sign in, or record a browser you run (ws)
  list [--details] [--limit N] [--design-systems]
  list-systems                      list Design Systems
  create <prompt> [name] [--no-wait] [--model M] [--effort E] [--design-system NAME | --without-design-system] [--attach FILE]...
  iterate <projectId> <prompt...> [--no-wait] [--model M] [--effort E] [--design-system NAME] [--attach FILE]...
  pull <projectId|name> [dir] [--zip]
  preview <projectId|name> [dir] [width] [--full-page]
  measure <file.html> | <projectId> <path>
                                    layout facts of one rendered board
  annotate <spec.json> [--out PNG]  review sheet from a design_annotate JSON file
  comments <projectId>              pinned comment threads of a design
  get <projectId> <path>
  status <projectId>
  check <projectId>
  history <projectId>
  edit <projectId> <path> <old> <new>
  delete <projectId>
  usage [--refresh]
  sync <dir> [--account NAME] [--timeout-ms MS]
  call <tool> [json]                run any tool with JSON arguments
  tools                             print the tool list (names, descriptions, schemas)";

struct Flag {
    key: &'static str,
    /// `Some` for switches (no value); `None` takes the next argument.
    value: Option<Value>,
    multiple: bool,
    number: bool,
}

const fn switch(key: &'static str, value: bool) -> Flag {
    Flag { key, value: Some(Value::Bool(value)), multiple: false, number: false }
}

const fn option(key: &'static str) -> Flag {
    Flag { key, value: None, multiple: false, number: false }
}

fn parse_flags(args: &[String], definitions: &HashMap<&str, Flag>) -> Result<(Vec<String>, Map<String, Value>)> {
    let mut positional = Vec::new();
    let mut flags = Map::new();
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        let Some(definition) = definitions.get(argument.as_str()) else {
            if argument.starts_with("--") {
                let mut supported: Vec<&&str> = definitions.keys().collect();
                supported.sort();
                bail!("Unknown flag: {argument}. Supported: {}", supported.iter().map(|flag| flag.to_string()).collect::<Vec<_>>().join(", "));
            }
            positional.push(argument.clone());
            index += 1;
            continue;
        };
        if let Some(value) = &definition.value {
            flags.insert(definition.key.into(), value.clone());
            index += 1;
            continue;
        }
        let value = args.get(index + 1).filter(|value| !value.starts_with("--")).ok_or_else(|| anyhow!("{argument} requires a value"))?;
        let value = if definition.number { json!(value.parse::<f64>().map_err(|_| anyhow!("{argument} must be a number"))?) } else { json!(value) };
        if definition.multiple {
            flags.entry(definition.key).or_insert_with(|| json!([])).as_array_mut().expect("array").push(value);
        } else {
            flags.insert(definition.key.into(), value);
        }
        index += 2;
    }
    Ok((positional, flags))
}

fn generate_flags(create: bool) -> HashMap<&'static str, Flag> {
    let mut flags = HashMap::from([
        ("--no-wait", switch("wait", false)),
        ("--model", option("model")),
        ("--effort", option("effort")),
        ("--design-system", option("designSystem")),
        ("--attach", Flag { key: "attachments", value: None, multiple: true, number: false }),
    ]);
    if create {
        flags.insert("--without-design-system", switch("withoutDesignSystem", true));
    }
    flags
}

/// `true` for things that look like artifact ids rather than names.
fn looks_like_id(text: &str) -> bool {
    text.len() >= 20 && text.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

fn target(text: Option<&String>) -> (&'static str, Value) {
    match text {
        Some(text) if looks_like_id(text) => ("projectId", json!(text)),
        Some(text) => ("name", json!(text)),
        None => ("projectId", Value::Null),
    }
}

fn object(pairs: Vec<(&str, Value)>) -> Value {
    Value::Object(pairs.into_iter().filter(|(_, value)| !value.is_null()).map(|(key, value)| (key.to_string(), value)).collect())
}

fn merge(mut base: Value, flags: Map<String, Value>) -> Value {
    if let Value::Object(object) = &mut base {
        object.extend(flags);
    }
    base
}

/// Run a CLI command; returns the process exit code.
pub async fn run(argv: Vec<String>) -> Result<i32> {
    let Some((command, rest)) = argv.split_first() else {
        println!("{USAGE}");
        return Ok(0);
    };
    let (tool, args): (&str, Value) = match command.as_str() {
        "help" | "--help" | "-h" => {
            println!("{USAGE}");
            return Ok(0);
        }
        "--version" | "-V" => {
            println!("claude-design-mcp {}", env!("CARGO_PKG_VERSION"));
            return Ok(0);
        }
        "tools" => {
            println!("{}", serde_json::to_string_pretty(&*TOOLS)?);
            return Ok(0);
        }
        "login" => {
            let (_, flags) =
                parse_flags(rest, &HashMap::from([("--account", option("account")), ("--ws", option("ws")), ("--token-file", option("tokenFile"))]))?;
            ("design_login", Value::Object(flags))
        }
        "list" => {
            let definitions = HashMap::from([
                ("--details", switch("details", true)),
                ("--limit", Flag { key: "limit", value: None, multiple: false, number: true }),
                ("--design-systems", switch("includeDesignSystems", true)),
            ]);
            let (_, flags) = parse_flags(rest, &definitions)?;
            ("design_list", Value::Object(flags))
        }
        "list-systems" => ("design_system_list", json!({})),
        "create" => {
            let (positional, flags) = parse_flags(rest, &generate_flags(true))?;
            ("design_create", merge(object(vec![("prompt", json!(positional.first())), ("name", json!(positional.get(1)))]), flags))
        }
        "iterate" => {
            let (positional, flags) = parse_flags(rest, &generate_flags(false))?;
            let prompt = positional.get(1..).map(|words| words.join(" ")).unwrap_or_default();
            ("design_iterate", merge(object(vec![("projectId", json!(positional.first())), ("prompt", json!(prompt))]), flags))
        }
        "pull" => {
            let (positional, flags) = parse_flags(rest, &HashMap::from([("--zip", switch("zip", true))]))?;
            let (key, value) = target(positional.first());
            ("design_pull", merge(object(vec![(key, value), ("dir", json!(positional.get(1)))]), flags))
        }
        "preview" => {
            let (positional, flags) = parse_flags(rest, &HashMap::from([("--full-page", switch("fullPage", true))]))?;
            let (key, value) = target(positional.first());
            let width = match positional.get(2) {
                Some(width) => json!(width.parse::<f64>().map_err(|_| anyhow!("width must be a number"))?),
                None => Value::Null,
            };
            ("design_preview", merge(object(vec![(key, value), ("dir", json!(positional.get(1))), ("width", width)]), flags))
        }
        "measure" => match rest {
            [file] => ("design_measure", json!({ "file": file })),
            [project, path] => ("design_measure", json!({ "projectId": project, "path": path })),
            _ => bail!("usage: claude-design-mcp measure <file.html> | <projectId> <path>"),
        },
        "annotate" => {
            let (positional, flags) = parse_flags(rest, &HashMap::from([("--out", option("out"))]))?;
            let file = positional.first().ok_or_else(|| anyhow!("usage: claude-design-mcp annotate <spec.json> [--out PNG]"))?;
            let text = std::fs::read_to_string(file).map_err(|error| anyhow!("cannot read {file}: {error}"))?;
            let spec: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|error| anyhow!("invalid JSON in {file}: {error}"))?;
            ("design_annotate", merge(spec, flags))
        }
        "comments" => ("design_comments", object(vec![("projectId", json!(rest.first()))])),
        "get" => ("design_get", object(vec![("projectId", json!(rest.first())), ("path", json!(rest.get(1)))])),
        "status" => ("design_status", object(vec![("projectId", json!(rest.first()))])),
        "check" => ("design_check", object(vec![("projectId", json!(rest.first()))])),
        "history" => ("design_history", object(vec![("projectId", json!(rest.first()))])),
        "edit" => (
            "design_edit",
            object(vec![
                ("projectId", json!(rest.first())),
                ("path", json!(rest.get(1))),
                ("edits", json!([{ "oldString": rest.get(2), "newString": rest.get(3) }])),
            ]),
        ),
        "delete" => ("design_delete", object(vec![("projectId", json!(rest.first())), ("confirm", json!(true))])),
        "usage" => {
            let (_, flags) = parse_flags(rest, &HashMap::from([("--refresh", switch("refresh", true))]))?;
            ("design_usage", Value::Object(flags))
        }
        "sync" => return run_sync(rest).await,
        "call" => {
            let tool = rest.first().ok_or_else(|| anyhow!("usage: claude-design-mcp call <tool> [json]"))?;
            let args = match rest.get(1) {
                Some(text) => serde_json::from_str(text).map_err(|error| anyhow!("invalid JSON arguments: {error}"))?,
                None => json!({}),
            };
            (tool.as_str(), args)
        }
        other => bail!("unknown command {other}\n{USAGE}"),
    };
    let record = recording(tool);
    let mut args = args;
    if record && let Value::Object(object) = &mut args {
        object.insert("caller".into(), cli_caller());
    }
    let result = call_tool(tool, args, None, record).await?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(0)
}

/// The CLI records only the generation-related commands, and not at all with `CLAUDE_DESIGN_CLI_HISTORY=0`.
fn recording(tool: &str) -> bool {
    const RECORDED: [&str; 6] = ["design_create", "design_iterate", "design_check", "design_pull", "design_system_sync", "design_history"];
    RECORDED.contains(&tool) && std::env::var("CLAUDE_DESIGN_CLI_HISTORY").as_deref() != Ok("0")
}

/// `CLAUDE_DESIGN_CALLER` (JSON) or `{ agent: "cli" }`.
fn cli_caller() -> Value {
    std::env::var("CLAUDE_DESIGN_CALLER")
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({ "agent": "cli" }))
}

/// `sync <dir>`: JSON progress lines while Claude works, then one result line; exit 0 only for `ok: true`.
async fn run_sync(rest: &[String]) -> Result<i32> {
    let definitions =
        HashMap::from([("--timeout-ms", Flag { key: "timeoutMs", value: None, multiple: false, number: true }), ("--account", option("account"))]);
    let (positional, flags) = parse_flags(rest, &definitions)?;
    let dir = positional.first().ok_or_else(|| anyhow!("usage: claude-design-mcp sync <dir> [--account <name>] [--timeout-ms <ms>]"))?;
    let account = resolve_account(flags.get("account").and_then(Value::as_str))?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let printer = tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            let text: String = line.chars().take(2000).collect();
            println!("{}", json!({ "type": "progress", "stream": "claude", "text": text }));
        }
    });
    let record = recording("design_system_sync");
    let mut args = merge(json!({ "dir": dir, "account": account }), flags);
    if record {
        args["caller"] = cli_caller();
    }
    let outcome = call_tool("design_system_sync", args, Some(tx), record).await;
    let _ = printer.await;
    let result = outcome?;
    let ok = result.get("ok").and_then(Value::as_bool) == Some(true);
    let field = |key: &str| result.get(key).cloned().unwrap_or(Value::Null);
    println!(
        "{}",
        json!({
            "type": "result", "ok": ok, "account": account, "skipped": result.get("skipped").cloned().unwrap_or(json!(false)),
            "systemName": field("systemName"), "error": field("error"), "verified": field("verified"),
            "projectId": field("projectId"), "url": field("url"), "artifactId": field("artifactId"),
            "sessionId": field("sessionId"), "created": field("created"),
        })
    );
    Ok(if ok { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flags() {
        let args: Vec<String> =
            ["a prompt", "--model", "opus-5.5", "--attach", "x.png", "--attach", "y.png", "--no-wait"].iter().map(|s| s.to_string()).collect();
        let (positional, flags) = parse_flags(&args, &generate_flags(true)).unwrap();
        assert_eq!(positional, vec!["a prompt"]);
        assert_eq!(flags["attachments"], json!(["x.png", "y.png"]));
        assert_eq!(flags["wait"], json!(false));
        let iterate: Vec<String> = ["id", "use", "it", "--attach", "shot.png"].iter().map(|s| s.to_string()).collect();
        let (positional, flags) = parse_flags(&iterate, &generate_flags(false)).unwrap();
        assert_eq!((positional.len(), &flags["attachments"]), (3, &json!(["shot.png"])));
        assert!(parse_flags(&["--bogus".to_string()], &generate_flags(false)).is_err());
        assert!(parse_flags(&["--model".to_string()], &generate_flags(false)).is_err());
        assert!(parse_flags(&["--without-design-system".to_string()], &generate_flags(false)).is_err());
    }

    #[test]
    fn tells_ids_from_names() {
        assert!(looks_like_id("123e4567-e89b-42d3-a456-426614174000"));
        assert!(!looks_like_id("My design"));
    }
}
