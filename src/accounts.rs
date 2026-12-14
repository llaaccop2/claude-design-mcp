//! Accounts: each one is its own Chrome profile on its own DevTools port.
//!
//! `main` and `sub` are built in; more are registered by `design_login({ account })` into
//! `<state dir>/accounts.json` (`{ v: 1, accounts: { name: { profile, port } } }`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::LazyLock;

use anyhow::{Result, bail};
use regex::Regex;
use serde_json::{Value, json};

use crate::util::{expand_home, state_dir, write_private};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountConfig {
    pub profile: PathBuf,
    pub port: u16,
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

fn built_in(name: &str) -> Option<AccountConfig> {
    match name {
        "main" => Some(AccountConfig { profile: env_path("CLAUDE_DESIGN_PROFILE", "chrome-profile"), port: env_port("CLAUDE_DESIGN_CDP_PORT", 9377) }),
        "sub" => {
            Some(AccountConfig { profile: env_path("CLAUDE_DESIGN_SUB_PROFILE", "chrome-profile-sub"), port: env_port("CLAUDE_DESIGN_SUB_CDP_PORT", 9378) })
        }
        _ => None,
    }
}

fn registry_path() -> PathBuf {
    state_dir().join("accounts.json")
}

fn read_registry() -> BTreeMap<String, AccountConfig> {
    let Ok(text) = std::fs::read_to_string(registry_path()) else { return BTreeMap::new() };
    let Ok(registry) = serde_json::from_str::<Value>(&text) else { return BTreeMap::new() };
    if registry.get("v").and_then(Value::as_u64) != Some(1) {
        return BTreeMap::new();
    }
    let Some(accounts) = registry.get("accounts").and_then(Value::as_object) else { return BTreeMap::new() };
    accounts
        .iter()
        .filter(|(name, _)| ACCOUNT_NAME.is_match(name) && !BUILT_IN.contains(&name.as_str()))
        .filter_map(|(name, entry)| {
            let profile = PathBuf::from(entry.get("profile")?.as_str()?);
            let port = u16::try_from(entry.get("port")?.as_u64()?).ok().filter(|port| *port > 0)?;
            profile.is_absolute().then(|| (name.clone(), AccountConfig { profile, port }))
        })
        .collect()
}

fn write_registry(accounts: &BTreeMap<String, AccountConfig>) -> Result<()> {
    let entries: serde_json::Map<String, Value> =
        accounts.iter().map(|(name, config)| (name.clone(), json!({ "profile": config.profile.to_string_lossy(), "port": config.port }))).collect();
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
        return Ok(config);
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

/// Register a new account (own profile, next free port from 9379); idempotent for known names.
pub fn register_account(value: &str) -> Result<String> {
    if !ACCOUNT_NAME.is_match(value) {
        bail!("Invalid account name: {value} (expected {})", ACCOUNT_NAME.as_str());
    }
    if built_in(value).is_some() {
        return Ok(value.to_string());
    }
    let mut accounts = read_registry();
    if accounts.contains_key(value) {
        return Ok(value.to_string());
    }
    let mut used: Vec<u16> = BUILT_IN.iter().filter_map(|name| built_in(name)).map(|config| config.port).collect();
    used.extend(accounts.values().map(|config| config.port));
    let mut port = FIRST_EXTRA_PORT;
    while used.contains(&port) {
        port += 1;
    }
    accounts.insert(value.to_string(), AccountConfig { profile: state_dir().join(format!("chrome-profile-{value}")), port });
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
}
