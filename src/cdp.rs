//! A small Chrome DevTools Protocol client: one browser-level WebSocket, flat target sessions.
//!
//! Only the handful of domains this server needs are wrapped (Target, Page, Runtime, Input, DOM,
//! Emulation, Browser); everything else goes through [`Browser::send`].

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

/// A CDP event, browser-level (`session_id: None`) or from an attached target session.
#[derive(Clone, Debug)]
pub struct Event {
    pub method: String,
    pub params: Value,
    pub session_id: Option<String>,
}

#[derive(Debug, thiserror::Error)]
#[error("CDP {method}: {message}")]
pub struct CdpError {
    pub method: String,
    pub message: String,
}

/// Errors that mean the page or its JS context went away underneath a call.
pub fn is_detached_error(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}");
    [
        "Execution context was destroyed",
        "Cannot find context with specified id",
        "Target closed",
        "No session with given id",
        "Session with given id not found",
        "browser connection closed",
        "frame was detached",
        "Inspected target navigated or closed",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

type Pending = HashMap<u64, oneshot::Sender<std::result::Result<Value, CdpError>>>;

pub struct Browser {
    out: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<Pending>>,
    next_id: AtomicU64,
    events: broadcast::Sender<Event>,
    closed: Arc<AtomicBool>,
    sessions: Mutex<HashMap<String, String>>,
}

#[derive(Clone, Debug)]
pub struct TargetInfo {
    pub target_id: String,
    pub kind: String,
    pub url: String,
}

impl TargetInfo {
    fn from_value(value: &Value) -> Self {
        let text = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        Self { target_id: text("targetId"), kind: text("type"), url: text("url") }
    }
}

/// `GET http://127.0.0.1:<port><path>` with a short timeout; `None` when nothing answers.
pub async fn local_json(port: u16, path: &str, timeout: Duration) -> Option<Value> {
    let fetch = async {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
        let request = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.ok()?;
        // Chrome keeps the DevTools HTTP connection open despite `Connection: close`, so the
        // response ends at its Content-Length (or the last chunk), not at EOF.
        let mut raw = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            let read = stream.read(&mut buffer).await.ok()?;
            if read == 0 {
                break;
            }
            raw.extend_from_slice(&buffer[..read]);
            if response_complete(&raw) {
                break;
            }
        }
        let text = String::from_utf8_lossy(&raw);
        let (head, body) = text.split_once("\r\n\r\n")?;
        if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
            return None;
        }
        let body = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") { dechunk(body) } else { body.to_string() };
        serde_json::from_str(&body).ok()
    };
    tokio::time::timeout(timeout, fetch).await.ok().flatten()
}

/// Whether `raw` holds a whole HTTP response: headers plus Content-Length bytes or the final chunk.
fn response_complete(raw: &[u8]) -> bool {
    let Some(end) = raw.windows(4).position(|window| window == b"\r\n\r\n") else { return false };
    let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
    let body = &raw[end + 4..];
    if head.contains("transfer-encoding: chunked") {
        return body.ends_with(b"0\r\n\r\n");
    }
    let length = head.lines().find_map(|line| line.strip_prefix("content-length:")).and_then(|value| value.trim().parse::<usize>().ok());
    length.is_some_and(|length| body.len() >= length)
}

fn dechunk(body: &str) -> String {
    let mut out = String::new();
    let mut rest = body;
    while let Some((size_line, tail)) = rest.split_once("\r\n") {
        let Ok(size) = usize::from_str_radix(size_line.trim(), 16) else { break };
        if size == 0 || tail.len() < size {
            break;
        }
        out.push_str(&tail[..size]);
        rest = tail[size..].trim_start_matches("\r\n");
    }
    out
}

impl Browser {
    /// Attach to the Chrome listening on `127.0.0.1:<port>`.
    pub async fn connect(port: u16) -> Result<Arc<Self>> {
        let version =
            local_json(port, "/json/version", Duration::from_secs(3)).await.with_context(|| format!("no Chrome DevTools endpoint on 127.0.0.1:{port}"))?;
        let ws_url = version
            .get("webSocketDebuggerUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Chrome on {port} reported no webSocketDebuggerUrl"))?
            .to_string();
        Self::connect_ws(&ws_url).await
    }

    /// Attach to a browser by its DevTools WebSocket URL (an external browser or a CDP relay that
    /// serves no `/json/version`). Errors never echo the URL's query string (relay tokens).
    pub async fn connect_ws(ws_url: &str) -> Result<Arc<Self>> {
        let (socket, _) = tokio_tungstenite::connect_async(ws_url).await.with_context(|| format!("connect {}", crate::accounts::redact_ws(ws_url)))?;
        let (mut sink, mut stream) = socket.split();
        let (out, mut out_rx) = mpsc::unbounded_channel::<String>();
        let pending: Arc<Mutex<Pending>> = Arc::default();
        let (events, _) = broadcast::channel(1024);
        let closed = Arc::new(AtomicBool::new(false));

        tokio::spawn(async move {
            while let Some(text) = out_rx.recv().await {
                if sink.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });

        {
            let pending = pending.clone();
            let events = events.clone();
            let closed = closed.clone();
            tokio::spawn(async move {
                while let Some(message) = stream.next().await {
                    let Ok(message) = message else { break };
                    let text = match message {
                        Message::Text(text) => text.to_string(),
                        Message::Binary(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                        Message::Close(_) => break,
                        _ => continue,
                    };
                    let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
                    if let Some(id) = value.get("id").and_then(Value::as_u64) {
                        if let Some(tx) = pending.lock().await.remove(&id) {
                            let result = match value.get("error") {
                                Some(error) => Err(CdpError {
                                    method: String::new(),
                                    message: error.get("message").and_then(Value::as_str).unwrap_or("unknown error").to_string(),
                                }),
                                None => Ok(value.get("result").cloned().unwrap_or(Value::Null)),
                            };
                            let _ = tx.send(result);
                        }
                    } else if let Some(method) = value.get("method").and_then(Value::as_str) {
                        let _ = events.send(Event {
                            method: method.to_string(),
                            params: value.get("params").cloned().unwrap_or(Value::Null),
                            session_id: value.get("sessionId").and_then(Value::as_str).map(str::to_string),
                        });
                    }
                }
                closed.store(true, Ordering::SeqCst);
                for (_, tx) in pending.lock().await.drain() {
                    let _ = tx.send(Err(CdpError { method: String::new(), message: "browser connection closed".into() }));
                }
            });
        }

        Ok(Arc::new(Self { out, pending, next_id: AtomicU64::new(1), events, closed, sessions: Mutex::default() }))
    }

    pub fn is_connected(&self) -> bool {
        !self.closed.load(Ordering::SeqCst)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    pub async fn send(&self, method: &str, params: Value, session_id: Option<&str>) -> Result<Value> {
        self.send_with_timeout(method, params, session_id, Duration::from_secs(60)).await
    }

    pub async fn send_with_timeout(&self, method: &str, params: Value, session_id: Option<&str>, timeout: Duration) -> Result<Value> {
        if !self.is_connected() {
            bail!(CdpError { method: method.into(), message: "browser connection closed".into() });
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session_id) = session_id {
            message["sessionId"] = Value::String(session_id.to_string());
        }
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        if self.out.send(message.to_string()).is_err() {
            self.pending.lock().await.remove(&id);
            bail!(CdpError { method: method.into(), message: "browser connection closed".into() });
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(mut error))) => {
                error.method = method.to_string();
                Err(error.into())
            }
            Ok(Err(_)) => bail!(CdpError { method: method.into(), message: "browser connection closed".into() }),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                bail!(CdpError { method: method.into(), message: format!("timed out after {}ms", timeout.as_millis()) })
            }
        }
    }

    pub async fn targets(&self) -> Result<Vec<TargetInfo>> {
        let result = self.send("Target.getTargets", json!({}), None).await?;
        Ok(result.get("targetInfos").and_then(Value::as_array).map(|infos| infos.iter().map(TargetInfo::from_value).collect()).unwrap_or_default())
    }

    pub async fn pages(&self) -> Result<Vec<TargetInfo>> {
        Ok(self.targets().await?.into_iter().filter(|target| target.kind == "page").collect())
    }

    /// Attach (once) to a page target and return a handle bound to its flat session.
    pub async fn attach(self: &Arc<Self>, target_id: &str) -> Result<Page> {
        let mut sessions = self.sessions.lock().await;
        let session_id = match sessions.get(target_id) {
            Some(session_id) => session_id.clone(),
            None => {
                let result = self.send("Target.attachToTarget", json!({ "targetId": target_id, "flatten": true }), None).await?;
                let session_id =
                    result.get("sessionId").and_then(Value::as_str).ok_or_else(|| anyhow!("Target.attachToTarget returned no sessionId"))?.to_string();
                sessions.insert(target_id.to_string(), session_id.clone());
                session_id
            }
        };
        drop(sessions);
        let page = Page { browser: self.clone(), target_id: target_id.to_string(), session_id };
        page.send("Page.enable", json!({})).await?;
        page.send("Runtime.enable", json!({})).await?;
        Ok(page)
    }

    /// Open a new page target (in the background) and attach to it.
    pub async fn new_page(self: &Arc<Self>, url: &str) -> Result<Page> {
        let result = self.send("Target.createTarget", json!({ "url": "about:blank", "background": true }), None).await?;
        let target_id = result.get("targetId").and_then(Value::as_str).ok_or_else(|| anyhow!("Target.createTarget returned no targetId"))?.to_string();
        let page = self.attach(&target_id).await?;
        if url != "about:blank" {
            page.goto(url).await?;
        }
        Ok(page)
    }

    /// `Target.closeTarget` by id, attached or not.
    pub async fn close_target(&self, target_id: &str) -> Result<()> {
        let result = self.send("Target.closeTarget", json!({ "targetId": target_id }), None).await;
        self.forget_session(target_id).await;
        result.map(drop)
    }

    pub(crate) async fn forget_session(&self, target_id: &str) {
        self.sessions.lock().await.remove(target_id);
    }

    /// `Browser.close`: the whole Chrome exits.
    pub async fn close_browser(&self) -> Result<()> {
        match self.send_with_timeout("Browser.close", json!({}), None, Duration::from_secs(10)).await {
            Ok(_) => Ok(()),
            Err(error) if format!("{error:#}").contains("connection closed") => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// A page target bound to one flat CDP session.
#[derive(Clone)]
pub struct Page {
    browser: Arc<Browser>,
    target_id: String,
    session_id: String,
}

impl std::fmt::Debug for Page {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Page").field("target_id", &self.target_id).finish()
    }
}

impl PartialEq for Page {
    fn eq(&self, other: &Self) -> bool {
        self.target_id == other.target_id
    }
}

impl Page {
    pub fn target_id(&self) -> &str {
        &self.target_id
    }

    pub fn browser(&self) -> &Arc<Browser> {
        &self.browser
    }

    pub async fn send(&self, method: &str, params: Value) -> Result<Value> {
        self.browser.send(method, params, Some(&self.session_id)).await
    }

    pub async fn send_with_timeout(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        self.browser.send_with_timeout(method, params, Some(&self.session_id), timeout).await
    }

    pub async fn url(&self) -> Result<String> {
        let info = self.browser.send("Target.getTargetInfo", json!({ "targetId": self.target_id }), None).await?;
        Ok(info.pointer("/targetInfo/url").and_then(Value::as_str).unwrap_or_default().to_string())
    }

    /// Navigate and wait for the new document's DOMContentLoaded (30 s).
    pub async fn goto(&self, url: &str) -> Result<()> {
        self.goto_with_timeout(url, Duration::from_secs(30)).await
    }

    pub async fn goto_with_timeout(&self, url: &str, timeout: Duration) -> Result<()> {
        let mut events = self.browser.subscribe();
        let result = self.send("Page.navigate", json!({ "url": url })).await?;
        if let Some(error) = result.get("errorText").and_then(Value::as_str).filter(|text| !text.is_empty()) {
            bail!("navigation to {url} failed: {error}");
        }
        // A same-document navigation (hash change) has no loaderId and fires no new load event.
        if result.get("loaderId").is_none() {
            return Ok(());
        }
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("navigation to {url} did not reach DOMContentLoaded within {}ms", timeout.as_millis());
            }
            match tokio::time::timeout(remaining, events.recv()).await {
                Ok(Ok(event)) => {
                    if event.session_id.as_deref() == Some(self.session_id.as_str())
                        && (event.method == "Page.domContentEventFired" || event.method == "Page.loadEventFired")
                    {
                        return Ok(());
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {
                    if self.ready_state().await.is_some_and(|state| state != "loading") {
                        return Ok(());
                    }
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => bail!("browser connection closed"),
                Err(_) => bail!("navigation to {url} did not reach DOMContentLoaded within {}ms", timeout.as_millis()),
            }
        }
    }

    async fn ready_state(&self) -> Option<String> {
        self.evaluate("document.readyState").await.ok().and_then(|value| value.as_str().map(str::to_string))
    }

    /// `Runtime.evaluate` with promise awaiting and by-value results; a thrown exception is an error.
    pub async fn evaluate(&self, expression: &str) -> Result<Value> {
        self.evaluate_with_timeout(expression, Duration::from_secs(120)).await
    }

    pub async fn evaluate_with_timeout(&self, expression: &str, timeout: Duration) -> Result<Value> {
        let result = self
            .send_with_timeout(
                "Runtime.evaluate",
                json!({ "expression": expression, "awaitPromise": true, "returnByValue": true, "userGesture": true }),
                timeout,
            )
            .await?;
        if let Some(details) = result.get("exceptionDetails") {
            let message = details
                .pointer("/exception/description")
                .and_then(Value::as_str)
                .or_else(|| details.get("text").and_then(Value::as_str))
                .unwrap_or("evaluation failed");
            bail!("page evaluation failed: {message}");
        }
        Ok(result.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }

    pub async fn set_viewport(&self, width: u32, height: u32, device_scale_factor: f64) -> Result<()> {
        self.send("Emulation.setDeviceMetricsOverride", json!({ "width": width, "height": height, "deviceScaleFactor": device_scale_factor, "mobile": false }))
            .await
            .map(drop)
    }

    pub async fn close(&self) -> Result<()> {
        self.browser.close_target(&self.target_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_complete_kept_alive_responses() {
        assert!(response_complete(b"HTTP/1.1 200 OK\r\nContent-Length:2\r\n\r\n{}"));
        assert!(!response_complete(b"HTTP/1.1 200 OK\r\nContent-Length:4\r\n\r\n{}"));
        assert!(!response_complete(b"HTTP/1.1 200 OK\r\nContent-Length:2\r\n"));
        assert!(response_complete(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n"));
    }

    #[test]
    fn dechunks_http_bodies() {
        assert_eq!(dechunk("4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n"), "Wikipedia");
    }

    #[test]
    fn recognises_detached_errors() {
        assert!(is_detached_error(&anyhow!("page evaluation failed: Execution context was destroyed.")));
        assert!(!is_detached_error(&anyhow!("HTTP 500")));
    }
}
