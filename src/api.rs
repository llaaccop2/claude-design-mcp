//! claude.ai HTTP calls, made with `fetch` inside a signed-in claude.ai page so the session cookies apply.

use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};

use crate::cdp::Page;
use crate::util::env_ms;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct NotLoggedIn(pub String);

#[derive(Debug, thiserror::Error)]
#[error("Artifacts HTTP {status}: {path}{}", detail.as_deref().map(|text| format!(": {text}")).unwrap_or_default())]
pub struct HttpError {
    pub status: u16,
    pub path: String,
    pub detail: Option<String>,
}

pub fn login_help(detail: Option<&str>) -> String {
    let suffix = detail.map(|text| format!(" Detail: {text}")).unwrap_or_default();
    format!("Not logged in to Claude Design. Run design_login, then retry. If Chrome cannot start, check CLAUDE_DESIGN_CHROME.{suffix}")
}

/// A claude.ai page with the account's organisation: what every API call needs.
#[derive(Clone, Debug)]
pub struct Scoped {
    pub page: Page,
    pub org: String,
    pub account: String,
}

const BROWSER_FETCH: &str = r#"async ({ url, method, headers, body, timeoutMs }) => {
  const response = await fetch(url, {
    method, headers, credentials: 'include',
    ...(body === undefined || body === null ? {} : { body: JSON.stringify(body) }),
    signal: AbortSignal.timeout(timeoutMs),
  });
  const text = await response.text();
  let json = null;
  try { json = JSON.parse(text); } catch (error) { if (!(error instanceof SyntaxError)) throw error; }
  return { status: response.status, json, text: text.slice(0, 500) };
}"#;

pub fn rpc_timeout_ms(fallback: u64) -> u64 {
    env_ms("CLAUDE_DESIGN_RPC_TIMEOUT_MS", fallback)
}

async fn request(page: &Page, path: &str, method: &str, headers: Value, body: Option<&Value>) -> Result<Value> {
    let mut headers = headers;
    if body.is_some() {
        headers["content-type"] = json!("application/json");
    }
    let timeout_ms = rpc_timeout_ms(30_000);
    let arg = json!({
        "url": format!("https://claude.ai{path}"),
        "method": method,
        "headers": headers,
        "body": body.cloned().unwrap_or(Value::Null),
        "timeoutMs": timeout_ms,
    });
    let result = page.evaluate_with_timeout(&format!("({BROWSER_FETCH})({arg})"), Duration::from_millis(timeout_ms + 10_000)).await?;
    interpret(&result, path)
}

/// Map a page `fetch` result (`{ status, json, text }`) to the response JSON or a typed error.
fn interpret(result: &Value, path: &str) -> Result<Value> {
    let status = result.get("status").and_then(Value::as_u64).unwrap_or(0) as u16;
    let bare_path = path.split('?').next().unwrap_or(path).to_string();
    if status == 401 || status == 403 {
        return Err(NotLoggedIn(login_help(Some(&format!("HTTP {status}: {bare_path}")))).into());
    }
    if !(200..300).contains(&status) {
        let detail = result.get("text").and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_string);
        return Err(HttpError { status, path: bare_path, detail }.into());
    }
    Ok(result.get("json").cloned().unwrap_or(Value::Null))
}

const BROWSER_UPLOAD: &str = r#"async ({ url, headers, field, fileName, mediaType, base64, timeoutMs }) => {
  const bytes = Uint8Array.from(atob(base64), (c) => c.charCodeAt(0));
  const form = new FormData();
  form.append(field, new Blob([bytes], { type: mediaType }), fileName);
  const response = await fetch(url, { method: 'POST', headers, credentials: 'include', body: form, signal: AbortSignal.timeout(timeoutMs) });
  const text = await response.text();
  let json = null;
  try { json = JSON.parse(text); } catch (error) { if (!(error instanceof SyntaxError)) throw error; }
  return { status: response.status, json, text: text.slice(0, 500) };
}"#;

/// One file sent as `multipart/form-data` from inside the page.
pub struct Upload<'a> {
    /// The form field, `file` for every claude.ai upload route seen so far.
    pub field: &'a str,
    pub file_name: &'a str,
    pub media_type: &'a str,
    pub bytes: &'a [u8],
}

/// The argument of [`BROWSER_UPLOAD`]: the bytes travel as base64 and the page rebuilds a `Blob`,
/// so the browser sets the multipart boundary itself.
fn upload_argument(path: &str, headers: &Value, upload: &Upload, timeout_ms: u64) -> Value {
    use base64::Engine;
    json!({
        "url": format!("https://claude.ai{path}"),
        "headers": headers,
        "field": upload.field,
        "fileName": upload.file_name,
        "mediaType": upload.media_type,
        "base64": base64::engine::general_purpose::STANDARD.encode(upload.bytes),
        "timeoutMs": timeout_ms,
    })
}

/// POST one multipart file upload (`/api/organizations/<org>/cowork/attachments`, `/api/<org>/upload`)
/// with the session cookies; returns the response JSON.
pub async fn upload_file(scoped: &Scoped, path: &str, upload: &Upload<'_>) -> Result<Value> {
    let timeout_ms = rpc_timeout_ms(120_000);
    let arg = upload_argument(path, &json!({}), upload, timeout_ms);
    let result = scoped.page.evaluate_with_timeout(&format!("({BROWSER_UPLOAD})({arg})"), Duration::from_millis(timeout_ms + 10_000)).await?;
    interpret(&result, path)
}

/// The media type claude.ai expects for an uploaded file, by extension.
pub fn media_type_for(file_name: &str) -> &'static str {
    let extension = file_name.rsplit_once('.').map(|(_, extension)| extension.to_ascii_lowercase()).unwrap_or_default();
    match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "json" => "application/json",
        "txt" => "text/plain",
        "md" => "text/markdown",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "csv" => "text/csv",
        _ => "application/octet-stream",
    }
}

/// `/api/frame/...` calls; `org` is appended as a query parameter.
pub async fn frame_request(scoped: &Scoped, method: &str, path_and_query: &str, body: Option<&Value>) -> Result<Value> {
    frame_request_on(&scoped.page, &scoped.org, method, path_and_query, body).await
}

pub async fn frame_request_on(page: &Page, org: &str, method: &str, path_and_query: &str, body: Option<&Value>) -> Result<Value> {
    let separator = if path_and_query.contains('?') { '&' } else { '?' };
    let path = format!("{path_and_query}{separator}org={}", encode(org));
    request(page, &path, method, json!({ "x-frame-platform": "web", "x-frame-surface": "cowork", "x-frame-cp": "go" }), body).await
}

/// Cowork session (`/v1/code/sessions/...`) calls. Non-GET calls send an empty JSON body unless one is given.
pub async fn ccr_request(scoped: &Scoped, path: &str, method: &str, body: Option<&Value>) -> Result<Value> {
    let empty = json!({});
    let body = if method == "GET" { None } else { Some(body.unwrap_or(&empty)) };
    let result = request(
        &scoped.page,
        path,
        method,
        json!({ "anthropic-beta": "ccr-byoc-2025-07-29", "anthropic-version": "2023-06-01", "x-organization-uuid": scoped.org }),
        body,
    )
    .await?;
    // Session GETs are wrapped; event pages keep data/next_cursor unchanged.
    Ok(match result.get("response_shape") {
        Some(shape) if !shape.is_null() => shape.clone(),
        _ => result,
    })
}

/// Plain credentialed calls (chat conversations, usage) with no extra headers.
pub async fn design_api_request(scoped: &Scoped, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
    request(&scoped.page, path, method, json!({}), body).await
}

pub fn frame_origin(artifact_id: &str) -> String {
    format!("https://{artifact_id}.frame.claudeusercontent.com")
}

/// URL of one published file; the asset token rides in `__frame_t`.
pub fn frame_file_url(artifact_id: &str, ver: &str, path: &str, asset_token: &str) -> String {
    let encoded: Vec<String> = path.split('/').map(encode).collect();
    format!("{}/_f/{}/{}?__frame_t={}", frame_origin(artifact_id), encode(ver), encoded.join("/"), encode(asset_token))
}

/// `encodeURIComponent`.
pub fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Server-side GET of a frame file (no cookies; the asset token authorises it). Errors never echo the token.
pub async fn fetch_file_bytes(url: &str) -> Result<Vec<u8>> {
    static CLIENT: std::sync::LazyLock<reqwest::Client> =
        std::sync::LazyLock::new(|| reqwest::Client::builder().timeout(Duration::from_secs(30)).build().expect("http client"));
    let response = CLIENT.get(url).send().await.map_err(|error| anyhow::anyhow!("download failed: {}", error.without_url()))?;
    let status = response.status().as_u16();
    if status != 200 {
        let path = response.url().path().to_string();
        return Err(HttpError { status, path, detail: None }.into());
    }
    Ok(response.bytes().await.map_err(|error| anyhow::anyhow!("download failed: {}", error.without_url()))?.to_vec())
}

#[cfg(test)]
mod tests {
    #[test]
    fn builds_upload_arguments_and_media_types() {
        let upload = Upload { field: "file", file_name: "a.png", media_type: media_type_for("A.PNG"), bytes: b"hi" };
        let arg = upload_argument("/api/organizations/o/cowork/attachments", &json!({}), &upload, 5);
        assert_eq!(arg["url"], "https://claude.ai/api/organizations/o/cowork/attachments");
        assert_eq!((arg["field"].as_str(), arg["fileName"].as_str(), arg["mediaType"].as_str()), (Some("file"), Some("a.png"), Some("image/png")));
        assert_eq!(arg["base64"], "aGk=");
        assert_eq!(media_type_for("pkg.zip"), "application/zip");
        assert_eq!(media_type_for("noext"), "application/octet-stream");
    }

    #[test]
    fn interprets_fetch_results() {
        assert_eq!(interpret(&json!({ "status": 200, "json": { "a": 1 } }), "/x?y").unwrap(), json!({ "a": 1 }));
        let error = interpret(&json!({ "status": 409, "text": "busy" }), "/x?y").unwrap_err();
        assert_eq!(error.downcast_ref::<HttpError>().map(|error| (error.status, error.path.as_str())), Some((409, "/x")));
        assert!(interpret(&json!({ "status": 401 }), "/x").unwrap_err().downcast_ref::<NotLoggedIn>().is_some());
    }

    use super::*;

    #[test]
    fn encodes_like_encode_uri_component() {
        assert_eq!(encode("a b/c?d=é"), "a%20b%2Fc%3Fd%3D%C3%A9");
        assert_eq!(encode("A-z_0.~!*'()"), "A-z_0.~!*'()");
    }

    #[test]
    fn builds_frame_file_urls() {
        assert_eq!(frame_file_url("abc", "v1", "project/a b.html", "t/k"), "https://abc.frame.claudeusercontent.com/_f/v1/project/a%20b.html?__frame_t=t%2Fk");
    }
}
