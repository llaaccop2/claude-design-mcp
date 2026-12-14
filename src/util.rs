//! Small shared helpers: paths, names, JSON access, polling, logging.

use std::path::{Component, Path, PathBuf};

use anyhow::{Result, bail};
use serde_json::{Map, Value, json};
use unicode_normalization::UnicodeNormalization;

/// One JSON line on stderr: `{ timestamp, event, ...fields }`.
pub fn log_event(event: &str, fields: Value) {
    let mut line = Map::new();
    line.insert("timestamp".into(), json!(now_iso()));
    line.insert("event".into(), json!(event));
    if let Value::Object(fields) = fields {
        line.extend(fields);
    }
    eprintln!("{}", Value::Object(line));
}

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Parse an ISO-8601 / RFC 3339 timestamp (or epoch milliseconds) into epoch milliseconds.
pub fn parse_time_ms(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_f64().map(|ms| ms as i64),
        Value::String(text) => chrono::DateTime::parse_from_rfc3339(text)
            .map(|date| date.timestamp_millis())
            .ok()
            .or_else(|| chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f").ok().map(|date| date.and_utc().timestamp_millis()))
            .or_else(|| chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f").ok().map(|date| date.and_utc().timestamp_millis())),
        _ => None,
    }
}

/// Normalise a timestamp to `YYYY-MM-DDTHH:MM:SS.mmmZ`, or `None` when it cannot be read.
pub fn to_iso(value: &Value) -> Option<String> {
    let ms = parse_time_ms(value)?;
    chrono::DateTime::from_timestamp_millis(ms).map(|date| date.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

pub fn nfc(text: &str) -> String {
    text.nfc().collect()
}

/// `~` and `~/…` expand to the home directory.
pub fn expand_home(value: &str) -> PathBuf {
    if value == "~" {
        return dirs::home_dir().unwrap_or_default();
    }
    if let Some(rest) = value.strip_prefix("~/").or_else(|| value.strip_prefix("~\\")) {
        return dirs::home_dir().unwrap_or_default().join(rest);
    }
    PathBuf::from(value)
}

/// The state directory shared with the original Node server: `CLAUDE_DESIGN_STATE_DIR` or `~/.cache/claude-design-mcp`.
pub fn state_dir() -> PathBuf {
    match std::env::var("CLAUDE_DESIGN_STATE_DIR") {
        Ok(dir) if !dir.trim().is_empty() => expand_home(dir.trim()),
        _ => expand_home("~/.cache/claude-design-mcp"),
    }
}

pub fn env_ms(name: &str, fallback: u64) -> u64 {
    std::env::var(name).ok().and_then(|raw| raw.trim().parse::<u64>().ok()).filter(|ms| *ms > 0).unwrap_or(fallback)
}

/// A file-system-safe display name (no separators or NUL); empty becomes `design`.
pub fn sanitize_name(name: &str) -> String {
    let cleaned: String = nfc(name).chars().filter(|c| !matches!(c, '/' | '\\' | '\0')).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() { "design".into() } else { cleaned.into() }
}

/// A relative path that cannot leave the directory it is joined to: absolute paths, drive or stream
/// prefixes (`:`), `..` and empty paths are refused.
pub fn sanitize_rel_path(rel: &str) -> Result<PathBuf> {
    if Path::new(rel).is_absolute() || rel.starts_with('/') || rel.starts_with('\\') {
        bail!("absolute path rejected: {rel}");
    }
    let parts: Vec<&str> = rel.split(['/', '\\']).filter(|part| !part.is_empty() && *part != ".").collect();
    if parts.is_empty() || parts.iter().any(|part| *part == ".." || part.contains(':')) {
        bail!("unsafe path rejected: {rel}");
    }
    let safe: PathBuf = parts.iter().collect();
    if safe.components().any(|component| !matches!(component, Component::Normal(_))) {
        bail!("unsafe path rejected: {rel}");
    }
    Ok(safe)
}

/// Write a file atomically (temp file + rename) with owner-only permissions where supported.
pub fn write_private(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        restrict_dir(dir);
    }
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        std::fs::write(&temporary, contents)?;
        restrict_file(&temporary);
        std::fs::rename(&temporary, path)?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&temporary);
    result
}

#[cfg(unix)]
fn restrict_dir(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
}

#[cfg(unix)]
fn restrict_file(file: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_dir(_dir: &Path) {}

#[cfg(not(unix))]
fn restrict_file(_file: &Path) {}

/// Trimmed non-empty string argument, or `None`.
pub fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty())
}

pub fn require_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    match arg_str(args, key) {
        Some(text) => Ok(text),
        None => bail!("{key} is required"),
    }
}

pub fn arg_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

/// Run async jobs with at most `limit` in flight, keeping input order in the output.
pub async fn bounded_all<T, Fut>(jobs: Vec<Fut>, limit: usize) -> Vec<T>
where
    Fut: Future<Output = T>,
{
    use futures_util::stream::{self, StreamExt};
    let mut indexed: Vec<(usize, T)> =
        stream::iter(jobs.into_iter().enumerate().map(|(index, job)| async move { (index, job.await) })).buffer_unordered(limit.max(1)).collect().await;
    indexed.sort_by_key(|(index, _)| *index);
    indexed.into_iter().map(|(_, value)| value).collect()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_escaping_paths() {
        assert!(sanitize_rel_path("../x").is_err());
        assert!(sanitize_rel_path("a/../../x").is_err());
        assert!(sanitize_rel_path("/etc/passwd").is_err());
        assert!(sanitize_rel_path("").is_err());
        assert!(sanitize_rel_path("C:/x").is_err());
        assert_eq!(sanitize_rel_path("a/./b//c.html").unwrap(), PathBuf::from("a").join("b").join("c.html"));
    }

    #[test]
    fn sanitizes_names() {
        assert_eq!(sanitize_name("  a/b\\c  "), "abc");
        assert_eq!(sanitize_name(" / "), "design");
    }

    #[test]
    fn normalises_times() {
        assert_eq!(to_iso(&json!("2026-10-22T06:15:23Z")).as_deref(), Some("2026-10-22T06:15:23.000Z"));
        assert_eq!(to_iso(&json!(0)).as_deref(), Some("1970-01-01T00:00:00.000Z"));
        assert_eq!(to_iso(&json!("nope")), None);
    }
}
