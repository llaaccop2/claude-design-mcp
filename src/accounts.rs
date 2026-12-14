//! Accounts: each one is either its own Chrome profile on its own DevTools port, or an external
//! browser the user already runs and signs in to (reached through a DevTools WebSocket URL).
//!
//! `main` and `sub` are built in; more are registered by `design_login({ account })` into
//! `<state dir>/accounts.json` (`{ v: 1, accounts: { name: { profile, port } | { external: true, ws, tokenFile? } } }`).
//! An external `ws` may contain `{token}`, read from `tokenFile` at connect time, so the token is
//! never stored in the registry, logged or returned.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde_json::{Value, json};

use crate::util::{expand_home, state_dir, write_private};

/// A Chrome this server launches, owns and closes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalChrome {
    pub profile: PathBuf,
    pub port: u16,
}

/// A browser the user runs: never launched, closed or navigated outside the server's own tabs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalBrowser {
    /// DevTools browser WebSocket URL, optionally with a `{token}` placeholder.
    pub ws: String,
    /// File holding the token substituted for `{token}`.
    pub token_file: Option<PathBuf>,
}

const TOKEN: &str = "{token}";

impl ExternalBrowser {
    /// The URL to connect to, with the token read from `token_file`. Never log the result.
    pub fn endpoint(&self) -> Result<String> {
        if !self.ws.contains(TOKEN) {
            return Ok(self.ws.clone());
        }
        let Some(file) = &self.token_file else { bail!("the external browser URL needs {TOKEN} but the account has no tokenFile") };
        let token = std::fs::read_to_string(file).with_context(|| format!("cannot read the token file {}", file.display()))?;
        let token = token.trim();
        if token.is_empty() {
            bail!("the token file {} is empty", file.display());
        }
        Ok(self.ws.replace(TOKEN, token))
    }

    /// The URL without its query string, safe for logs and errors.
    pub fn display(&self) -> String {
        redact_ws(&self.ws)
    }
}

/// A DevTools WebSocket URL without its query string (where relay tokens live).
pub fn redact_ws(url: &str) -> String {
    match url.split_once('?') {
        Some((base, _)) => format!("{base}?…"),
        None => url.to_string(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccountConfig {
    Local(LocalChrome),
    External(ExternalBrowser),
}

impl AccountConfig {
    /// Where the account's browser is, for messages (no tokens).
    pub fn describe(&self) -> String {
        match self {
            AccountConfig::Local(local) => format!("port {}", local.port),
            AccountConfig::External(external) => format!("external browser {}", external.display()),
        }
    }
}

static ACCOUNT_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9-]{0,31}$").unwrap());
const FIRST_EXTRA_PORT: u16 = 9379;
const BUILT_IN: [&str; 2] = ["main", "sub"];

fn env_path(name: &str, fallback: &str) -> PathBuf {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => expand_home(value.trim()),
        _ => state_dir().join(fallback),
    }
}

fn env_port(name: &str, fallback: u16) -> u16 {
    std::env::var(name).ok().and_then(|raw| raw.trim().parse().ok()).unwrap_or(fallback)
}

fn built_in(name: &str) -> Option<LocalChrome> {
    match name {
        "main" => Some(LocalChrome { profile: env_path("CLAUDE_DESIGN_PROFILE", "chrome-profile"), port: env_port("CLAUDE_DESIGN_CDP_PORT", 9377) }),
        "sub" => Some(LocalChrome { profile: env_path("CLAUDE_DESIGN_SUB_PROFILE", "chrome-profile-sub"), port: env_port("CLAUDE_DESIGN_SUB_CDP_PORT", 9378) }),
        _ => None,
    }
}

fn registry_path() -> PathBuf {
    state_dir().join("accounts.json")
}

fn is_ws_url(url: &str) -> bool {
    url.starts_with("ws://") || url.starts_with("wss://")
}

/// One registry entry: `{ profile, port }` or `{ external: true, ws, tokenFile? }`.
fn parse_entry(entry: &Value) -> Option<AccountConfig> {
    if entry.get("external").and_then(Value::as_bool) == Some(true) {
        let ws = entry.get("ws")?.as_str()?.to_string();
        let token_file = match entry.get("tokenFile") {
            None | Some(Value::Null) => None,
            Some(value) => Some(expand_home(value.as_str()?)),
        };
        return (is_ws_url(&ws) && (!ws.contains(TOKEN) || token_file.is_some())).then_some(AccountConfig::External(ExternalBrowser { ws, token_file }));
    }
    let profile = PathBuf::from(entry.get("profile")?.as_str()?);
    let port = u16::try_from(entry.get("port")?.as_u64()?).ok().filter(|port| *port > 0)?;
    profile.is_absolute().then_some(AccountConfig::Local(LocalChrome { profile, port }))
}

fn parse_registry(text: &str) -> BTreeMap<String, AccountConfig> {
    let Ok(registry) = serde_json::from_str::<Value>(text) else { return BTreeMap::new() };
    if registry.get("v").and_then(Value::as_u64) != Some(1) {
        return BTreeMap::new();
    }
    let Some(accounts) = registry.get("accounts").and_then(Value::as_object) else { return BTreeMap::new() };
    accounts
        .iter()
        .filter(|(name, _)| ACCOUNT_NAME.is_match(name) && !BUILT_IN.contains(&name.as_str()))
        .filter_map(|(name, entry)| parse_entry(entry).map(|config| (name.clone(), config)))
        .collect()
}

fn read_registry() -> BTreeMap<String, AccountConfig> {
    std::fs::read_to_string(registry_path()).map(|text| parse_registry(&text)).unwrap_or_default()
}

fn entry_json(config: &AccountConfig) -> Value {
    match config {
        AccountConfig::Local(local) => json!({ "profile": local.profile.to_string_lossy(), "port": local.port }),
        AccountConfig::External(external) => {
            let mut entry = json!({ "external": true, "ws": external.ws });
            if let Some(file) = &external.token_file {
                entry["tokenFile"] = json!(file.to_string_lossy());
            }
            entry
        }
    }
}

fn write_registry(accounts: &BTreeMap<String, AccountConfig>) -> Result<()> {
    let entries: serde_json::Map<String, Value> = accounts.iter().map(|(name, config)| (name.clone(), entry_json(config))).collect();
    let text = format!("{}\n", serde_json::to_string_pretty(&json!({ "v": 1, "accounts": entries }))?);
    write_private(&registry_path(), text.as_bytes())
}

pub fn list_accounts() -> Vec<String> {
    let mut names: Vec<String> = BUILT_IN.iter().map(|name| name.to_string()).collect();
    names.extend(read_registry().into_keys());
    names
}

pub fn account_config(name: &str) -> Result<AccountConfig> {
    if let Some(config) = built_in(name) {
        return Ok(AccountConfig::Local(config));
    }
    read_registry().remove(name).ok_or_else(|| unknown_account(name))
}

fn unknown_account(value: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "Unknown account: {value}. Known: {}. Add one with design_login({{account:\"<name>\"}}) (lowercase letters, digits, hyphens).",
        list_accounts().join(", ")
    )
}

/// A known account name, `main` when none is given.
pub fn resolve_account(value: Option<&str>) -> Result<String> {
    let name = value.unwrap_or("main");
    if built_in(name).is_some() || read_registry().contains_key(name) { Ok(name.to_string()) } else { Err(unknown_account(name)) }
}

fn check_name(value: &str) -> Result<()> {
    if !ACCOUNT_NAME.is_match(value) {
        bail!("Invalid account name: {value} (expected {})", ACCOUNT_NAME.as_str());
    }
    Ok(())
}

/// Register a new account (own profile, next free port from 9379); idempotent for known names.
pub fn register_account(value: &str) -> Result<String> {
    check_name(value)?;
    if built_in(value).is_some() {
        return Ok(value.to_string());
    }
    let mut accounts = read_registry();
    if accounts.contains_key(value) {
        return Ok(value.to_string());
    }
    let mut used: Vec<u16> = BUILT_IN.iter().filter_map(|name| built_in(name)).map(|config| config.port).collect();
    used.extend(accounts.values().filter_map(|config| match config {
        AccountConfig::Local(local) => Some(local.port),
        AccountConfig::External(_) => None,
    }));
    let mut port = FIRST_EXTRA_PORT;
    while used.contains(&port) {
        port += 1;
    }
    accounts.insert(value.to_string(), AccountConfig::Local(LocalChrome { profile: state_dir().join(format!("chrome-profile-{value}")), port }));
    write_registry(&accounts)?;
    Ok(value.to_string())
}

/// The external-browser entry `login --ws` records, validated.
fn external_entry(ws: &str, token_file: Option<&str>) -> Result<ExternalBrowser> {
    let ws = ws.trim();
    if !is_ws_url(ws) {
        bail!("ws must be a DevTools WebSocket URL (ws:// or wss://)");
    }
    let token_file = token_file.map(str::trim).filter(|file| !file.is_empty()).map(expand_home);
    if ws.contains(TOKEN) && token_file.is_none() {
        bail!("ws contains {TOKEN}: pass tokenFile, the file that holds the token");
    }
    Ok(ExternalBrowser { ws: ws.to_string(), token_file })
}

/// Register (or re-point) `value` as an external browser the user runs and signs in to.
pub fn register_external_account(value: &str, ws: &str, token_file: Option<&str>) -> Result<String> {
    check_name(value)?;
    if built_in(value).is_some() {
        bail!("{value} is a built-in account with its own Chrome; choose another name for an external browser");
    }
    let mut accounts = read_registry();
    accounts.insert(value.to_string(), AccountConfig::External(external_entry(ws, token_file)?));
    write_registry(&accounts)?;
    Ok(value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_names() {
        assert!(ACCOUNT_NAME.is_match("work-2"));
        assert!(!ACCOUNT_NAME.is_match("Work"));
        assert!(!ACCOUNT_NAME.is_match("2work"));
    }

    #[test]
    fn parses_local_and_external_entries() {
        let profile = std::env::temp_dir().join("profile-x");
        let text = json!({ "v": 1, "accounts": {
            "local": { "profile": profile.to_string_lossy(), "port": 9380 },
            "aside": { "external": true, "ws": "ws://127.0.0.1:9333/devtools/browser/relay?token={token}", "tokenFile": "/tmp/token" },
            "plain": { "external": true, "ws": "ws://127.0.0.1:9222/devtools/browser/abc" },
            "no-file": { "external": true, "ws": "ws://h/x?token={token}" },
            "not-ws": { "external": true, "ws": "http://127.0.0.1:9222" },
            "relative": { "profile": "rel", "port": 9381 },
            "main": { "external": true, "ws": "ws://h/x" }
        } })
        .to_string();
        let accounts = parse_registry(&text);
        assert_eq!(accounts.keys().collect::<Vec<_>>(), ["aside", "local", "plain"]);
        assert_eq!(accounts["local"], AccountConfig::Local(LocalChrome { profile, port: 9380 }));
        let AccountConfig::External(aside) = &accounts["aside"] else { panic!("external") };
        assert_eq!(aside.token_file.as_deref(), Some(std::path::Path::new("/tmp/token")));
        assert_eq!(entry_json(&accounts["aside"]), json!({ "external": true, "ws": aside.ws, "tokenFile": "/tmp/token" }));
        assert_eq!(parse_registry("{\"v\":2,\"accounts\":{}}").len(), 0);
    }

    #[test]
    fn substitutes_tokens_without_exposing_them() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("token");
        std::fs::write(&file, "secret123\n").unwrap();
        let external = ExternalBrowser { ws: "ws://127.0.0.1:9333/devtools/browser/relay?token={token}".into(), token_file: Some(file) };
        assert_eq!(external.endpoint().unwrap(), "ws://127.0.0.1:9333/devtools/browser/relay?token=secret123");
        assert_eq!(external.display(), "ws://127.0.0.1:9333/devtools/browser/relay?…");
        assert!(!AccountConfig::External(external).describe().contains("secret"));
        let missing = ExternalBrowser { ws: "ws://h/x?token={token}".into(), token_file: None };
        assert!(missing.endpoint().is_err());
    }

    #[test]
    fn validates_external_registrations() {
        assert!(external_entry("http://127.0.0.1:9222", None).is_err());
        assert!(external_entry("ws://h/x?token={token}", None).unwrap_err().to_string().contains("tokenFile"));
        let entry = external_entry(" ws://h/x?token={token} ", Some("~/t")).unwrap();
        assert_eq!(entry.ws, "ws://h/x?token={token}");
        assert!(entry.token_file.unwrap().ends_with("t"));
    }
}
