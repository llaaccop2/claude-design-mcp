//! `design_usage`: today's Artifact publish count per account.
//!
//! claude.ai allows 200 Artifact publish calls per account per UTC day and exposes no counter, so
//! this counts `Artifact` publish tool calls in the Cowork sessions of artifacts touched today.
//! Counts are cached for five minutes in memory and in `<state dir>/usage.json`.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use anyhow::{Result, anyhow};
use serde_json::{Map, Value, json};

use super::Ctx;
use crate::accounts::{AccountConfig, account_config, list_accounts};
use crate::api::{Scoped, ccr_request, encode, frame_request};
use crate::artifacts::resolve_type_slugs;
use crate::chrome;
use crate::session::{ensure_session, with_rpc_page};
use crate::util::{arg_bool, arg_str, bounded_all, now_ms, parse_time_ms, state_dir, write_private};

pub const DAILY_PUBLISH_LIMIT: i64 = 200;
pub const USAGE_TTL_MS: i64 = 5 * 60_000;
const DAY_MS: i64 = 86_400_000;
static MEMORY: LazyLock<Mutex<HashMap<String, Value>>> = LazyLock::new(Mutex::default);

fn cache_path() -> std::path::PathBuf {
    state_dir().join("usage.json")
}

/// The cached per-account counts; a missing or corrupt cache only means nothing was counted yet.
fn read_cache() -> Map<String, Value> {
    std::fs::read_to_string(cache_path())
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.get("accounts").and_then(Value::as_object).cloned())
        .unwrap_or_default()
}

fn write_cache(accounts: &Map<String, Value>) -> Result<()> {
    let text = format!("{}\n", serde_json::to_string_pretty(&json!({ "v": 1, "accounts": accounts }))?);
    write_private(&cache_path(), text.as_bytes())
}

/// The UTC day containing `now`: its date, start (ms) and reset time.
#[derive(Clone, Debug, PartialEq)]
pub struct UtcDay {
    pub day: String,
    pub start: i64,
    pub resets_at: String,
}

fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|date| date.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)).unwrap_or_default()
}

pub fn utc_day(now: i64) -> UtcDay {
    let start = now.div_euclid(DAY_MS) * DAY_MS;
    UtcDay { day: iso(start)[..10].to_string(), start, resets_at: iso(start + DAY_MS) }
}

/// Artifact tool inputs without an action are publishes (`file_path` and/or a `files` map);
/// read/list actions are not.
pub fn is_publish_input(input: Option<&Value>) -> bool {
    let Some(input) = input.filter(|input| input.is_object() || input.is_array()) else { return false };
    match input.get("action") {
        Some(Value::String(action)) if action == "publish" => true,
        None => input.get("file_path").is_some_and(Value::is_string) || input.get("files").is_some_and(|files| files.is_object() || files.is_array()),
        Some(_) => false,
    }
}

fn blocks(event: &Value) -> &[Value] {
    event.pointer("/payload/message/content").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default()
}

fn created_at(event: &Value) -> Option<i64> {
    event.get("created_at").and_then(parse_time_ms)
}

/// Publishes since `since`. Publishes rejected with `publish 429` do not consume the allowance, but
/// a rejection proves the account is exhausted even when some publishes were not counted.
pub fn count_publishes(events: &[Value], since: i64) -> (i64, i64) {
    let rejected: Vec<&str> = events
        .iter()
        .flat_map(blocks)
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
        .filter(|block| {
            let content = block.get("content").filter(|content| !content.is_null()).cloned().unwrap_or_else(|| json!(""));
            content.to_string().contains("publish 429")
        })
        .filter_map(|block| block.get("tool_use_id").and_then(Value::as_str))
        .collect();
    let mut publishes = 0;
    let mut rejections = 0;
    for event in events.iter().filter(|event| created_at(event).is_some_and(|at| at >= since)) {
        for block in blocks(event) {
            if block.get("type").and_then(Value::as_str) != Some("tool_use")
                || block.get("name").and_then(Value::as_str) != Some("Artifact")
                || !is_publish_input(block.get("input"))
            {
                continue;
            }
            if block.get("id").and_then(Value::as_str).is_some_and(|id| rejected.contains(&id)) {
                rejections += 1;
            } else {
                publishes += 1;
            }
        }
    }
    (publishes, rejections)
}

/// Event pages are newest first, so reading stops at the first page reaching before `since`.
async fn read_events_since(scoped: &Scoped, session_id: &str, since: i64) -> Result<Vec<Value>> {
    let mut events = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..20 {
        let cursor_query = cursor.as_deref().map(|cursor| format!("&cursor={}", encode(cursor))).unwrap_or_default();
        let page = ccr_request(scoped, &format!("/v1/code/sessions/{}/events?limit=100{cursor_query}", encode(session_id)), "GET", None).await?;
        let data = page.get("data").and_then(Value::as_array).ok_or_else(|| anyhow!("Invalid Cowork events page: expected data array"))?;
        events.extend(data.iter().cloned());
        cursor = match page.get("next_cursor") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(other) => Some(other.to_string()),
        };
        if cursor.is_none() || data.iter().any(|event| created_at(event).is_some_and(|at| at < since)) {
            break;
        }
    }
    Ok(events)
}

/// Designs and Design Systems updated since `since`.
async fn touched_today(scoped: &Scoped, since: i64) -> Result<Vec<Value>> {
    let slugs = resolve_type_slugs(scoped).await;
    let mut items = Vec::new();
    for kind in [&slugs.design, &slugs.design_system] {
        let response = frame_request(scoped, "GET", &format!("/api/frame/artifacts?rel=mine&type={}&limit=100", encode(kind)), None).await?;
        let artifacts = response.get("artifacts").and_then(Value::as_array).ok_or_else(|| anyhow!("Invalid artifacts listing"))?;
        items.extend(artifacts.iter().filter(|item| item.get("updated_at").and_then(parse_time_ms).is_some_and(|at| at >= since)).cloned());
    }
    Ok(items)
}

async fn count_account(account: &str, window: &UtcDay) -> Result<Value> {
    let session = ensure_session(account, false, false).await?;
    with_rpc_page(&session, |scoped| async move {
        let items = touched_today(&scoped, window.start).await?;
        let scoped = &scoped;
        let jobs = items.iter().map(|item| async move {
            let mut sessions: Vec<&str> = Vec::new();
            for id in item.pointer("/last_edit/cowork").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).filter(|id| !id.is_empty()) {
                if !sessions.contains(&id) {
                    sessions.push(id);
                }
            }
            if sessions.is_empty() {
                return Ok::<_, anyhow::Error>(None);
            }
            let (mut publishes, mut rejections) = (0, 0);
            for session_id in sessions {
                let (counted, rejected) = count_publishes(&read_events_since(scoped, session_id, window.start).await?, window.start);
                publishes += counted;
                rejections += rejected;
            }
            Ok(Some((json!({ "projectId": item.get("id"), "name": item.get("title"), "publishes": publishes }), publishes, rejections)))
        });
        let mut projects = Vec::new();
        let mut unresolved = 0;
        let mut rejections = 0;
        for outcome in bounded_all(jobs.collect(), 4).await {
            match outcome? {
                None => unresolved += 1,
                Some((project, publishes, rejected)) => {
                    rejections += rejected;
                    if publishes > 0 {
                        projects.push((project, publishes));
                    }
                }
            }
        }
        projects.sort_by_key(|(_, publishes)| std::cmp::Reverse(*publishes));
        let publishes: i64 = projects.iter().map(|(_, publishes)| publishes).sum();
        Ok(json!({
            "account": account,
            "day": window.day,
            "publishes": publishes,
            "rejections": rejections,
            "projects": projects.into_iter().map(|(project, _)| project).collect::<Vec<_>>(),
            "unresolved": unresolved,
            "checkedAt": iso(now_ms()),
        }))
    })
    .await
}

/// One account's line of the result: today's cached count (zero for another day).
pub fn present(entry: Option<&Value>, account: &str, window: &UtcDay, stale: bool, error: Option<&str>) -> Value {
    let current = entry.filter(|entry| entry.get("day").and_then(Value::as_str) == Some(window.day.as_str()));
    let number = |key: &str| current.and_then(|entry| entry.get(key)).and_then(Value::as_i64).unwrap_or(0);
    let publishes = number("publishes");
    let limit_hit = publishes >= DAILY_PUBLISH_LIMIT || number("rejections") > 0;
    let mut line = json!({
        "account": account,
        "publishes": publishes,
        "remaining": if limit_hit { 0 } else { DAILY_PUBLISH_LIMIT - publishes },
        "limitHit": limit_hit,
        "projects": current.and_then(|entry| entry.get("projects")).cloned().unwrap_or_else(|| json!([])),
        "unresolved": number("unresolved"),
        "checkedAt": current.and_then(|entry| entry.get("checkedAt")).cloned().unwrap_or(Value::Null),
        "stale": stale,
    });
    if let Some(error) = error {
        line["error"] = json!(error);
    }
    line
}

fn is_fresh(known: Option<&Value>, window: &UtcDay, now: i64) -> bool {
    known.is_some_and(|known| {
        known.get("day").and_then(Value::as_str) == Some(window.day.as_str())
            && known.get("checkedAt").and_then(parse_time_ms).is_some_and(|checked| now - checked < USAGE_TTL_MS)
    })
}

/// Whether the account's own Chrome is running. An external browser counts as not running, so a
/// sweep over every account never opens a tab in it; name the account to count it.
async fn chrome_up(account: &str) -> bool {
    match account_config(account) {
        Ok(AccountConfig::Local(config)) => chrome::is_up(config.port).await,
        _ => false,
    }
}

/// `design_usage`: with `account`, count that account (launching its Chrome if needed); without,
/// every registered account, recounting only accounts whose Chrome is already running.
pub async fn design_usage(args: Value, ctx: Ctx) -> Result<Value> {
    let window = utc_day(now_ms());
    let explicit = arg_str(&args, "account").is_some();
    let accounts = if explicit { vec![ctx.account.clone()] } else { list_accounts() };
    let refresh = arg_bool(&args, "refresh") == Some(true);
    let mut cache = read_cache();
    let mut result = Vec::new();
    for account in &accounts {
        let remembered = MEMORY.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get(account).cloned();
        let known = remembered.or_else(|| cache.get(account).cloned());
        if is_fresh(known.as_ref(), &window, now_ms()) && !refresh {
            result.push(present(known.as_ref(), account, &window, false, None));
            continue;
        }
        if !explicit && !chrome_up(account).await {
            result.push(present(known.as_ref(), account, &window, true, None));
            continue;
        }
        match count_account(account, &window).await {
            Ok(counted) => {
                MEMORY.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(account.clone(), counted.clone());
                cache.insert(account.clone(), counted.clone());
                result.push(present(Some(&counted), account, &window, false, None));
            }
            Err(error) => result.push(present(known.as_ref(), account, &window, true, Some(&format!("{error:#}")))),
        }
    }
    // The cache is an optimisation; counts are still returned when it cannot be written.
    let _ = write_cache(&cache);
    Ok(json!({ "day": window.day, "resetsAt": window.resets_at, "limit": DAILY_PUBLISH_LIMIT, "accounts": result }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_760_018_400_000; // 2025-10-09T14:00:00Z

    #[test]
    fn utc_days() {
        let window = utc_day(NOW);
        assert_eq!(window.day, "2025-10-09");
        assert_eq!(window.start, 1_759_968_000_000);
        assert_eq!(window.resets_at, "2025-10-10T00:00:00.000Z");
    }

    #[test]
    fn recognizes_publish_inputs() {
        assert!(is_publish_input(Some(&json!({ "action": "publish" }))));
        assert!(is_publish_input(Some(&json!({ "file_path": "index.html" }))));
        assert!(is_publish_input(Some(&json!({ "files": {} }))));
        assert!(!is_publish_input(Some(&json!({ "action": "read", "file_path": "x" }))));
        assert!(!is_publish_input(Some(&json!({ "action": null, "file_path": "x" }))));
        assert!(!is_publish_input(Some(&json!({ "files": null }))));
        assert!(!is_publish_input(Some(&json!("publish"))));
        assert!(!is_publish_input(None));
    }

    fn tool_use(id: &str, at: &str, input: Value) -> Value {
        json!({ "created_at": at, "payload": { "message": { "content": [{ "type": "tool_use", "id": id, "name": "Artifact", "input": input }] } } })
    }

    #[test]
    fn counts_publishes_since_the_day_start() {
        let since = utc_day(NOW).start;
        let events = vec![
            tool_use("a", "2025-10-09T01:00:00Z", json!({ "file_path": "a.html" })),
            tool_use("b", "2025-10-09T02:00:00Z", json!({ "files": { "a.html": "x" } })),
            tool_use("c", "2025-10-08T23:00:00Z", json!({ "file_path": "old.html" })),
            tool_use("d", "2025-10-09T03:00:00Z", json!({ "action": "list" })),
            tool_use("e", "2025-10-09T04:00:00Z", json!({ "action": "publish" })),
            json!({ "created_at": "2025-10-09T04:00:01Z", "payload": { "message": { "content": [{ "type": "tool_result", "tool_use_id": "e", "content": [{ "type": "text", "text": "Error: publish 429 Too Many Requests" }] }] } } }),
            json!({ "payload": { "message": { "content": "plain" } } }),
        ];
        assert_eq!(count_publishes(&events, since), (2, 1));
    }

    #[test]
    fn presents_only_todays_counts() {
        let window = utc_day(NOW);
        let today = json!({ "day": "2025-10-09", "publishes": 12, "rejections": 0, "projects": [{ "projectId": "p", "publishes": 12 }], "unresolved": 1, "checkedAt": "2025-10-09T13:58:00.000Z" });
        assert_eq!(
            present(Some(&today), "main", &window, false, None),
            json!({ "account": "main", "publishes": 12, "remaining": 188, "limitHit": false, "projects": [{ "projectId": "p", "publishes": 12 }], "unresolved": 1, "checkedAt": "2025-10-09T13:58:00.000Z", "stale": false })
        );
        let yesterday = json!({ "day": "2025-10-08", "publishes": 200 });
        let line = present(Some(&yesterday), "sub", &window, true, Some("down"));
        assert_eq!(line["publishes"], 0);
        assert_eq!(line["remaining"], 200);
        assert_eq!(line["checkedAt"], Value::Null);
        assert_eq!(line["error"], "down");
        let rejected = json!({ "day": "2025-10-09", "publishes": 3, "rejections": 1 });
        assert_eq!(present(Some(&rejected), "main", &window, false, None)["remaining"], 0);
        assert!(is_fresh(Some(&today), &window, NOW));
        assert!(!is_fresh(Some(&today), &window, NOW + USAGE_TTL_MS));
        assert!(!is_fresh(Some(&yesterday), &window, NOW));
    }
}
