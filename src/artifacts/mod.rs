//! Claude Design artifacts on claude.ai: addresses, type slugs, manifests and listings shared by the tools.

pub mod check;
pub mod conversation;
pub mod index;

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use anyhow::{Result, anyhow, bail};
use regex::Regex;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::api::{Scoped, encode, frame_request};
use crate::util::{bounded_all, nfc, now_ms, parse_time_ms, sha256_hex, to_iso};

pub const PENDING_CREATE_TTL_MS: i64 = 600_000;

static UUID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap());

pub fn is_uuid(text: &str) -> bool {
    UUID.is_match(text)
}

/// Where an artifact's conversation lives: a Cowork session or a chat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesignLocation {
    pub surface: &'static str,
    pub session_id: Option<String>,
    pub chat_id: Option<String>,
    pub project_id: String,
}

pub fn artifact_url(project_id: &str, session_id: Option<&str>, chat_id: Option<&str>) -> String {
    if let Some(chat_id) = chat_id.filter(|id| !id.is_empty()) {
        return format!("https://claude.ai/chat/{}?artifact={}", encode(chat_id), encode(project_id));
    }
    match session_id.filter(|id| !id.is_empty()) {
        Some(session_id) => format!("https://claude.ai/cowork/{}?artifact={}", encode(session_id), encode(project_id)),
        None => format!("https://claude.ai/code/artifact/{}", encode(project_id)),
    }
}

// ---- type slugs ----

#[derive(Clone, Debug)]
pub struct TypeSlugs {
    pub design: String,
    pub design_system: String,
}

const FALLBACK_DESIGN: &str = "bcd2878f-a88d-4094-a616-8e39d8a5fd8a";
const FALLBACK_DESIGN_SYSTEM: &str = "23336be2-ea67-47fa-abc1-ead8c645a326";
static SLUGS: LazyLock<Mutex<HashMap<String, TypeSlugs>>> = LazyLock::new(Mutex::default);

/// The Design and Design System type slugs of this organisation (best-effort; verified fallbacks).
pub async fn resolve_type_slugs(scoped: &Scoped) -> TypeSlugs {
    if let Some(slugs) = SLUGS.lock().await.get(&scoped.org) {
        return slugs.clone();
    }
    let mut slugs = TypeSlugs { design: FALLBACK_DESIGN.into(), design_system: FALLBACK_DESIGN_SYSTEM.into() };
    if let Ok(response) = frame_request(scoped, "GET", "/api/frame/types", None).await {
        let types = response.as_array().cloned().or_else(|| response.get("types").and_then(Value::as_array).cloned());
        if let Some(types) = types {
            let slug_for = |title: &str| {
                types
                    .iter()
                    .find(|kind| kind.get("title").and_then(Value::as_str) == Some(title))
                    .and_then(|kind| kind.get("slug").and_then(Value::as_str))
                    .filter(|slug| !slug.is_empty())
                    .map(str::to_string)
            };
            if let Some(design) = slug_for("Design") {
                slugs.design = design;
            }
            if let Some(design_system) = slug_for("Design System") {
                slugs.design_system = design_system;
            }
        }
    }
    SLUGS.lock().await.insert(scoped.org.clone(), slugs.clone());
    slugs
}

// ---- manifests ----

#[derive(Clone, Debug)]
pub struct Manifest {
    pub ver: String,
    pub asset_token: String,
    pub title: String,
    pub updated_at: Option<String>,
    /// `{ path, size?, contentType?, sha256 }` entries as published.
    pub files: Vec<Value>,
}

/// The published file manifest of an artifact (read from any claude.ai page; never opens Cowork).
pub async fn get_manifest(scoped: &Scoped, id: &str) -> Result<Manifest> {
    let raw = frame_request(scoped, "GET", &format!("/api/frame/{}?via=user_open&bk=initial&actor=id&vt=1", encode(id)), None).await?;
    let files = raw.get("files").and_then(Value::as_array).cloned().ok_or_else(|| anyhow!("Invalid artifact manifest: {id}"))?;
    if files.iter().any(|file| !file.get("path").is_some_and(Value::is_string) || !file.get("sha256").is_some_and(Value::is_string)) {
        bail!("Invalid artifact manifest: {id}");
    }
    let text = |key: &str| match raw.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    };
    Ok(Manifest { ver: text("ver"), asset_token: text("assetToken"), title: text("title"), updated_at: raw.get("updated_at").and_then(to_iso), files })
}

pub fn file_path(file: &Value) -> &str {
    file.get("path").and_then(Value::as_str).unwrap_or_default()
}

/// Files under `project/`, each with `rel` (the path below `project/`).
pub fn project_files(files: &[Value]) -> Vec<Value> {
    files
        .iter()
        .filter_map(|file| {
            let rel = file_path(file).strip_prefix("project/")?;
            let mut file = file.clone();
            file["rel"] = json!(rel);
            Some(file)
        })
        .collect()
}

/// SHA-256 over the sorted `rel:sha256` lines of the project files.
pub fn artifact_signature(files: &[Value]) -> String {
    let mut lines: Vec<String> = project_files(files)
        .iter()
        .map(|file| format!("{}:{}", file["rel"].as_str().unwrap_or_default(), file.get("sha256").and_then(Value::as_str).unwrap_or_default()))
        .collect();
    lines.sort();
    sha256_hex(lines.join("\n").as_bytes())
}

/// The manifest entry for `requested`, which may omit the `project/` prefix.
pub fn resolve_file_path<'a>(files: &'a [Value], requested: &str) -> Result<&'a Value> {
    files
        .iter()
        .find(|file| file_path(file) == requested)
        .or_else(|| files.iter().find(|file| file_path(file) == format!("project/{requested}")))
        .ok_or_else(|| anyhow!("file not found: {requested}"))
}

// ---- listings ----

pub fn list_limit(value: Option<&Value>) -> Result<Option<usize>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_f64() {
            Some(limit) if limit >= 1.0 && limit.fract() == 0.0 => Ok(Some(limit as usize)),
            _ => bail!("limit must be a positive integer"),
        },
    }
}

/// The account's Design System instances (best-effort: empty on any failure).
pub async fn design_system_instances(scoped: &Scoped) -> Vec<Value> {
    let slugs = resolve_type_slugs(scoped).await;
    match frame_request(scoped, "GET", &format!("/api/frame/types/{}/instances?limit=50", encode(&slugs.design_system)), None).await {
        Ok(response) => match response.get("instances").and_then(Value::as_array) {
            Some(instances)
                if instances.iter().all(|item| item.get("slug").is_some_and(Value::is_string) && item.get("title").is_some_and(Value::is_string)) =>
            {
                instances.clone()
            }
            _ => Vec::new(),
        },
        Err(_) => Vec::new(),
    }
}

/// The account's Design artifacts (newest first as claude.ai lists them), optionally followed by its
/// Design Systems. Artifacts still being created by this server are hidden for 10 minutes.
pub async fn list_designs(scoped: &Scoped, limit: Option<usize>, include_design_systems: bool) -> Result<Vec<Value>> {
    let slugs = resolve_type_slugs(scoped).await;
    let index = index::read_index();
    let now = now_ms();
    let pending: HashSet<&String> = index
        .iter()
        .filter(|(_, entry)| {
            entry.get("account").and_then(Value::as_str).unwrap_or("main") == scoped.account
                && entry.get("pendingCreateAt").and_then(parse_time_ms).is_some_and(|at| now - at < PENDING_CREATE_TTL_MS)
        })
        .map(|(id, _)| id)
        .collect();
    let wanted = limit.unwrap_or(100);
    let response =
        frame_request(scoped, "GET", &format!("/api/frame/artifacts?rel=mine&type={}&limit={}", encode(&slugs.design), wanted + pending.len()), None).await?;
    let artifacts = response.get("artifacts").and_then(Value::as_array).ok_or_else(|| anyhow!("Invalid artifacts listing"))?;
    let frames = frame_request(scoped, "GET", "/api/frame/frames?thumb=1&limit=60", None)
        .await
        .ok()
        .and_then(|views| views.get("frames").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    let viewed: HashMap<String, Option<String>> =
        frames.iter().filter_map(|frame| Some((frame.get("slug")?.as_str()?.to_string(), frame.get("last_viewed_at").and_then(to_iso)))).collect();
    let mut designs = Vec::new();
    for item in artifacts {
        let id = item.get("id").and_then(Value::as_str);
        if id.is_some_and(|id| pending.contains(&id.to_string())) {
            continue;
        }
        if let Some(kind) = item.get("type_slug").and_then(Value::as_str)
            && !kind.is_empty()
            && kind != slugs.design
        {
            continue;
        }
        let (Some(id), Some(title)) = (id, item.get("title").and_then(Value::as_str)) else { bail!("Invalid Design listing item") };
        let entry = index.get(id);
        let entry_str = |field: &str| entry.and_then(|entry| entry.get(field)).and_then(Value::as_str).filter(|text| !text.is_empty());
        let updated_at = item.get("updated_at").and_then(to_iso);
        let last_viewed = viewed.get(id).cloned().flatten();
        let viewed_at = [last_viewed, updated_at.clone()].into_iter().flatten().max();
        // A chat-surface Design lists its backing Cowork session under `last_edit.chat`.
        let session_id = item
            .pointer("/last_edit/cowork/0")
            .or_else(|| item.pointer("/last_edit/chat/0"))
            .and_then(Value::as_str)
            .or_else(|| entry_str("sessionId"))
            .map(str::to_string);
        let chat = entry_str("surface") == Some("chat");
        let mut design = json!({
            "projectId": id,
            "name": title,
            "type": "PROJECT_TYPE_PROJECT",
            "isOwned": item.get("rel").and_then(Value::as_str) == Some("mine"),
            "createdAt": item.get("created_at").and_then(to_iso),
            "updatedAt": updated_at,
            "viewedAt": viewed_at,
        });
        if !chat {
            design["sessionId"] = json!(session_id);
        }
        design["account"] = json!(scoped.account);
        design["backend"] = json!("artifacts");
        design["url"] = json!(artifact_url(id, session_id.as_deref(), entry_str("chatId")));
        designs.push(design);
        if designs.len() >= wanted {
            break;
        }
    }
    if !include_design_systems {
        return Ok(designs);
    }
    for item in design_system_instances(scoped).await {
        let slug = item["slug"].as_str().unwrap_or_default();
        let entry = index.get(slug);
        let entry_str = |field: &str| entry.and_then(|entry| entry.get(field)).and_then(Value::as_str).filter(|text| !text.is_empty());
        let session_id = entry_str("sessionId");
        designs.push(json!({
            "projectId": slug,
            "name": item["title"],
            "type": "PROJECT_TYPE_DESIGN_SYSTEM",
            "backend": "artifacts",
            "sessionId": session_id,
            "url": artifact_url(slug, session_id, entry_str("chatId")),
        }));
    }
    Ok(designs)
}

/// Add `fileCount`, `remoteUpdatedAt` and `signature` (or `detailsError`) to listed designs,
/// optionally only to the ids in `only`; four manifests at a time.
pub async fn with_design_details(scoped: &Scoped, items: Vec<Value>, only: Option<&[String]>) -> Vec<Value> {
    let jobs = items.into_iter().map(|mut item| async move {
        let id = item.get("projectId").and_then(Value::as_str).unwrap_or_default().to_string();
        if only.is_some_and(|only| !only.contains(&id)) {
            return item;
        }
        match get_manifest(scoped, &id).await {
            Ok(manifest) => {
                item["fileCount"] = json!(project_files(&manifest.files).len());
                item["remoteUpdatedAt"] = json!(manifest.updated_at);
                item["signature"] = json!(artifact_signature(&manifest.files));
            }
            Err(error) => item["detailsError"] = json!(format!("{error:#}")),
        }
        item
    });
    bounded_all(jobs.collect(), 4).await
}

/// One design by id (listed or not) or by exact name (newest of this account).
pub async fn resolve_design(scoped: &Scoped, project_id: Option<&str>, name: Option<&str>) -> Result<Value> {
    if project_id.is_none() && name.is_none() {
        bail!("projectId or name is required");
    }
    let items = match list_designs(scoped, None, false).await {
        Ok(items) => items,
        Err(error) if project_id.is_none() => return Err(error),
        Err(_) => Vec::new(),
    };
    if let Some(project_id) = project_id {
        if let Some(found) = items.iter().find(|item| item["projectId"] == project_id) {
            return Ok(found.clone());
        }
        let manifest = get_manifest(scoped, project_id).await?;
        let session_id = index::entry_str(project_id, "sessionId");
        let chat_id = index::entry_str(project_id, "chatId");
        let chat = index::entry_str(project_id, "surface").as_deref() == Some("chat");
        let mut design = json!({ "projectId": project_id, "name": manifest.title, "type": "PROJECT_TYPE_PROJECT" });
        if !chat {
            design["sessionId"] = json!(session_id);
        }
        design["backend"] = json!("artifacts");
        design["url"] = json!(artifact_url(project_id, session_id.as_deref(), chat_id.as_deref()));
        return Ok(design);
    }
    let name = name.unwrap_or_default();
    let target = nfc(name);
    items
        .into_iter()
        .filter(|item| {
            item.get("account").and_then(Value::as_str).unwrap_or("main") == scoped.account
                && item.get("name").and_then(Value::as_str).is_some_and(|item_name| nfc(item_name) == target)
        })
        .max_by_key(|item| item.get("updatedAt").and_then(parse_time_ms).unwrap_or(0))
        .ok_or_else(|| anyhow!("remote project not found by name: {name}"))
}

/// The Cowork session id of an artifact: the index, the listing, then Design System instances.
pub async fn resolve_session_id(scoped: &Scoped, id: &str) -> Result<Option<String>> {
    if let Some(session_id) = index::entry_str(id, "sessionId") {
        return Ok(Some(session_id));
    }
    let items = list_designs(scoped, None, false).await?;
    if let Some(session_id) = items.iter().find(|item| item["projectId"] == id).and_then(|item| item.get("sessionId")).and_then(Value::as_str) {
        return Ok(Some(session_id.to_string()));
    }
    Ok(design_system_instances(scoped)
        .await
        .iter()
        .find(|item| item["slug"] == id)
        .and_then(|item| item.pointer("/last_edit/cowork/0"))
        .and_then(Value::as_str)
        .map(str::to_string))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_artifact_urls() {
        assert_eq!(artifact_url("p", None, Some("c")), "https://claude.ai/chat/c?artifact=p");
        assert_eq!(artifact_url("p", Some("cse_1"), None), "https://claude.ai/cowork/cse_1?artifact=p");
        assert_eq!(artifact_url("p", None, None), "https://claude.ai/code/artifact/p");
    }

    #[test]
    fn signs_project_files_only() {
        let files = vec![
            json!({ "path": "project/b.html", "sha256": "2" }),
            json!({ "path": "project/a.css", "sha256": "1" }),
            json!({ "path": "design-system.json", "sha256": "x" }),
        ];
        assert_eq!(artifact_signature(&files), sha256_hex(b"a.css:1\nb.html:2"));
        assert_eq!(project_files(&files).len(), 2);
        assert!(resolve_file_path(&files, "a.css").is_ok());
        assert!(resolve_file_path(&files, "missing").is_err());
    }

    #[test]
    fn validates_limits() {
        assert_eq!(list_limit(None).unwrap(), None);
        assert_eq!(list_limit(Some(&json!(3))).unwrap(), Some(3));
        assert!(list_limit(Some(&json!(0))).is_err());
        assert!(list_limit(Some(&json!(1.5))).is_err());
    }
}
