//! MCP over stdio: newline-delimited JSON-RPC 2.0, each request handled concurrently.

use std::sync::Arc;

use anyhow::Result;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

use crate::accounts::list_accounts;
use crate::session::idle;
use crate::tools::{TOOLS, call_tool};

const SUPPORTED_VERSIONS: [&str; 4] = ["2025-06-18", "2025-03-26", "2024-11-05", "2024-10-07"];

type Out = Arc<Mutex<tokio::io::Stdout>>;

async fn send(out: &Out, message: Value) {
    let mut line = message.to_string();
    line.push('\n');
    let mut stdout = out.lock().await;
    if stdout.write_all(line.as_bytes()).await.is_ok() {
        let _ = stdout.flush().await;
    }
}

/// The response to one message, or `None` for notifications.
pub async fn handle(message: Value) -> Option<Value> {
    let id = message.get("id").cloned();
    let method = message.get("method").and_then(Value::as_str).unwrap_or_default();
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => {
            let requested = params.get("protocolVersion").and_then(Value::as_str).unwrap_or_default();
            let version = if SUPPORTED_VERSIONS.contains(&requested) { requested } else { SUPPORTED_VERSIONS[2] };
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "claude-design-mcp", "version": env!("CARGO_PKG_VERSION") },
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": *TOOLS }),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            if !crate::tools::tool_names().contains(&name) {
                return Some(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("unknown tool {name}") } }));
            }
            match call_tool(&name, args, None, true).await {
                Ok(result) => json!({ "content": [{ "type": "text", "text": serde_json::to_string_pretty(&result).unwrap_or_default() }] }),
                Err(error) => json!({ "content": [{ "type": "text", "text": format!("error: {error:#}") }], "isError": true }),
            }
        }
        _ if id.is_none() => return None,
        other => return Some(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("unknown method {other}") } })),
    };
    id.map(|id| json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

pub async fn serve() -> Result<()> {
    let out: Out = Arc::new(Mutex::new(tokio::io::stdout()));
    idle::start(&list_accounts(), idle::idle_close_ms());
    eprintln!("claude-design-mcp ready (stdio)");
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut tasks = tokio::task::JoinSet::new();
    while let Some(line) = lines.next_line().await? {
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        let out = out.clone();
        tasks.spawn(async move {
            match serde_json::from_str::<Value>(&line) {
                Ok(message) => {
                    if let Some(response) = handle(message).await {
                        send(&out, response).await;
                    }
                }
                Err(_) => send(&out, json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "parse error" } })).await,
            }
        });
        while tasks.try_join_next().is_some() {}
    }
    // stdin closed: answer what is in flight, then exit.
    while tasks.join_next().await.is_some() {}
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn answers_the_handshake() {
        let init = handle(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18" } })).await.unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        assert!(handle(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await.is_none());
        let list = handle(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })).await.unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 16);
        let unknown = handle(json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "nope" } })).await.unwrap();
        assert_eq!(unknown["error"]["code"], -32601);
    }
}
