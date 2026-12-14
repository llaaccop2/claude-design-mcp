//! Per-account signed-in sessions, the background RPC page, operation pages and the idle close.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::accounts::{AccountConfig, account_config};
use crate::api::{NotLoggedIn, Scoped, frame_request_on, login_help};
use crate::cdp::{Browser, Page, is_detached_error};
use crate::chrome::{self, HOME_URL, Mode};
use crate::util::{env_ms, log_event};

pub struct Session {
    pub account: String,
    pub browser: Arc<Browser>,
    pub org: String,
    rpc_page: Mutex<Option<Page>>,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct SessionStartError(pub String);

static SESSIONS: LazyLock<Mutex<HashMap<String, Arc<Session>>>> = LazyLock::new(Mutex::default);
static ACCOUNT_LOCKS: LazyLock<std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>> = LazyLock::new(Default::default);

fn account_lock(account: &str) -> Arc<Mutex<()>> {
    ACCOUNT_LOCKS.lock().unwrap().entry(account.to_string()).or_default().clone()
}

const COOKIE_ORG: &str = "(() => { const match = document.cookie.match(/lastActiveOrg=([^;]+)/); return match ? decodeURIComponent(match[1]) : null; })()";
const LOGIN_PROBE: Duration = Duration::from_secs(10);

/// The organisation of a signed-in claude.ai page, or why it is not ready.
pub async fn probe_page(page: &Page) -> std::result::Result<String, String> {
    let org = match page.evaluate(COOKIE_ORG).await {
        Ok(Value::String(org)) if !org.is_empty() => org,
        Ok(_) => return Err("No organization cookie found".into()),
        Err(error) => return Err(format!("{error:#}")),
    };
    match frame_request_on(page, &org, "GET", "/api/frame/types", None).await {
        Ok(_) => Ok(org),
        Err(error) => Err(format!("{error:#}")),
    }
}

async fn wait_for_ready(page: &Page, timeout: Duration) -> Result<String> {
    let deadline = Instant::now() + timeout;
    loop {
        let last_error = match probe_page(page).await {
            Ok(org) => return Ok(org),
            Err(error) => error,
        };
        if Instant::now() >= deadline {
            let detail = format!("login required or Cloudflare not cleared in time; last probe error: {last_error}");
            return Err(NotLoggedIn(login_help(Some(&detail))).into());
        }
        tokio::time::sleep(Duration::from_millis(2_500)).await;
    }
}

fn is_claude_url(url: &str) -> bool {
    url.starts_with("https://claude.ai/") || url == "https://claude.ai"
}

fn claude_path(url: &str) -> &str {
    url.strip_prefix("https://claude.ai").map(|rest| rest.split(['?', '#']).next().unwrap_or("")).unwrap_or("")
}

/// Operation URLs: an open Cowork session, chat or design project.
fn is_operation_path(path: &str) -> bool {
    path.starts_with("/cowork/") || path.starts_with("/chat/") || path.starts_with("/design/p/")
}

async fn page_from_browser(browser: &Arc<Browser>) -> Result<Page> {
    for target in browser.pages().await? {
        if is_claude_url(&target.url) {
            return browser.attach(&target.target_id).await;
        }
    }
    browser.new_page(HOME_URL).await
}

async fn attach(config: &AccountConfig) -> Result<(Arc<Browser>, Page)> {
    let browser = Browser::connect(config.port).await?;
    let page = page_from_browser(&browser).await?;
    Ok((browser, page))
}

async fn remember(account: &str, browser: Arc<Browser>, page: Page, org: String) -> Arc<Session> {
    let session = Arc::new(Session { account: account.to_string(), browser, org, rpc_page: Mutex::new(Some(page)) });
    SESSIONS.lock().await.insert(account.to_string(), session.clone());
    session
}

/// The signed-in session for `account`, launching Chrome when needed. `visible` opens a login window
/// when the running headless profile is signed out; once a visible login completes the profile is
/// relaunched headless.
pub async fn ensure_session(account: &str, visible: bool, force: bool) -> Result<Arc<Session>> {
    idle::when_settled(account).await;
    let lock = account_lock(account);
    let _guard = lock.lock().await;
    if !force
        && let Some(session) = SESSIONS.lock().await.get(account).cloned()
        && session.browser.is_connected()
    {
        return Ok(session);
    }
    SESSIONS.lock().await.remove(account);
    let config = account_config(account)?;
    match start_session(account, &config, visible).await {
        Ok(session) => Ok(session),
        Err(error) if error.is::<NotLoggedIn>() => Err(error),
        Err(error) => Err(SessionStartError(format!(
            "Chrome/CDP session could not start (port {}): {error:#}. Check CLAUDE_DESIGN_CHROME or a conflicting Chrome on this port.",
            config.port
        ))
        .into()),
    }
}

async fn start_session(account: &str, config: &AccountConfig, visible: bool) -> Result<Arc<Session>> {
    let ready_timeout = Duration::from_millis(env_ms("CLAUDE_DESIGN_READY_TIMEOUT_MS", 45_000));
    let mut attached = None;
    if chrome::is_up(config.port).await {
        let (browser, page) = attach(config).await?;
        // Login needs a window only when the running headless profile is not signed in.
        if visible && chrome::headless_enabled() && chrome::read_mode(&config.profile) == Some(Mode::Headless) {
            if let Ok(org) = wait_for_ready(&page, LOGIN_PROBE).await {
                return Ok(remember(account, browser, page, org).await);
            }
            chrome::close(&browser, config).await?;
        } else {
            attached = Some((browser, page));
        }
    }
    let (browser, page) = match attached {
        Some(pair) => pair,
        None => {
            chrome::launch(config, visible).await?;
            attach(config).await?
        }
    };
    let org = wait_for_ready(&page, ready_timeout).await?;
    if chrome::headless_enabled() && chrome::read_mode(&config.profile) == Some(Mode::Visible) {
        chrome::close(&browser, config).await?;
        chrome::launch(config, false).await?;
        let (browser, page) = attach(config).await?;
        let org = wait_for_ready(&page, ready_timeout).await?;
        return Ok(remember(account, browser, page, org).await);
    }
    Ok(remember(account, browser, page, org).await)
}

fn rpc_rank(url: &str) -> u8 {
    let path = claude_path(url);
    if path == "/artifacts/design" || path == "/design" {
        0
    } else if is_operation_path(path) {
        2
    } else {
        1
    }
}

async fn pick_rpc_page(session: &Session, excluded: &HashSet<String>) -> Result<Page> {
    let held = HELD.lock().await.keys().cloned().collect::<HashSet<_>>();
    let mut candidates: Vec<(u8, String)> = session
        .browser
        .pages()
        .await?
        .into_iter()
        .filter(|target| is_claude_url(&target.url) && !excluded.contains(&target.target_id) && !held.contains(&target.target_id))
        .map(|target| (rpc_rank(&target.url), target.target_id))
        .collect();
    candidates.sort();
    let mut slot = session.rpc_page.lock().await;
    if let Some((_, target_id)) = candidates.first() {
        if let Some(page) = slot.as_ref().filter(|page| page.target_id() == target_id) {
            return Ok(page.clone());
        }
        let page = session.browser.attach(target_id).await?;
        *slot = Some(page.clone());
        return Ok(page);
    }
    let page = session.browser.new_page(HOME_URL).await?;
    *slot = Some(page.clone());
    Ok(page)
}

/// Run `f` on a background claude.ai page that is not in the middle of an operation; retries once
/// on another page when the first one navigates or closes underneath the call.
pub async fn with_rpc_page<T, F, Fut>(session: &Arc<Session>, f: F) -> Result<T>
where
    F: Fn(Scoped) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut excluded = HashSet::new();
    let mut attempt = 0;
    loop {
        let page = pick_rpc_page(session, &excluded).await?;
        let scoped = Scoped { page: page.clone(), org: session.org.clone(), account: session.account.clone() };
        match f(scoped).await {
            Ok(value) => return Ok(value),
            Err(error) if attempt == 0 && is_detached_error(&error) => {
                excluded.insert(page.target_id().to_string());
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

// ---- operation pages ----

struct Held {
    reason: String,
}

static HELD: LazyLock<Mutex<HashMap<String, Held>>> = LazyLock::new(Mutex::default);

pub async fn close_page(page: &Page, reason: &str, project_id: Option<&str>) {
    let url = page.url().await.unwrap_or_default();
    log_event("page.close", json!({ "reason": reason, "pageId": page.target_id(), "url": url, "projectId": project_id }));
    if let Err(error) = page.close().await {
        log_event("page.close_failed", json!({ "reason": reason, "pageId": page.target_id(), "url": url, "error": format!("{error:#}") }));
    }
}

/// Run `f` on a fresh background page opened at the Design home, closing it afterwards unless the
/// operation handed it to [`hold_operation_page`].
pub async fn with_operation_page<T, F, Fut>(session: &Arc<Session>, f: F) -> Result<T>
where
    F: FnOnce(Scoped) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let page = session.browser.new_page(HOME_URL).await?;
    let scoped = Scoped { page: page.clone(), org: session.org.clone(), account: session.account.clone() };
    let result = f(scoped).await;
    if let Some(held) = HELD.lock().await.get(page.target_id()) {
        log_event("page.close_deferred", json!({ "reason": held.reason, "pageId": page.target_id() }));
    } else {
        close_page(&page, if result.is_ok() { "operation-complete" } else { "operation-error" }, None).await;
    }
    result
}

fn is_live_user_only(result: &Value) -> bool {
    result.get("terminal").and_then(Value::as_bool) != Some(true)
        && result.get("lastMessageRole").and_then(Value::as_str) == Some("user")
        && result.get("files").and_then(Value::as_array).is_none_or(Vec::is_empty)
}

/// Keep an operation page open until `completion` settles (or the lease ends) while an async turn
/// finishes; the page blocks the idle close meanwhile. A completion that still shows only the
/// user's prompt keeps the page until the lease ends.
pub async fn hold_operation_page(page: Page, account: String, completion: BoxFuture<'static, Result<Value>>, reason: &str, project_id: Option<String>) {
    let lease = Duration::from_millis(env_ms("CLAUDE_DESIGN_PAGE_LEASE_MS", 45 * 60_000));
    HELD.lock().await.insert(page.target_id().to_string(), Held { reason: reason.to_string() });
    idle::begin(&account);
    log_event("page.hold", json!({ "reason": reason, "pageId": page.target_id(), "projectId": project_id, "timeoutMs": lease.as_millis() as u64 }));
    let reason = reason.to_string();
    tokio::spawn(async move {
        let started = Instant::now();
        let outcome = tokio::time::timeout(lease, completion).await;
        match &outcome {
            Ok(Ok(result)) if is_live_user_only(result) => {
                log_event("page.hold_live", json!({ "reason": reason, "pageId": page.target_id(), "projectId": project_id }));
                tokio::time::sleep(lease.saturating_sub(started.elapsed())).await;
                log_event("page.hold_timeout", json!({ "reason": reason, "pageId": page.target_id(), "projectId": project_id }));
            }
            Ok(Ok(result)) => log_event(
                "page.hold_complete",
                json!({ "reason": reason, "pageId": page.target_id(), "projectId": project_id, "status": result.get("status"), "lastMessageRole": result.get("lastMessageRole") }),
            ),
            Ok(Err(error)) => {
                log_event("page.hold_failed", json!({ "reason": reason, "pageId": page.target_id(), "projectId": project_id, "error": format!("{error:#}") }))
            }
            Err(_) => log_event("page.hold_timeout", json!({ "reason": reason, "pageId": page.target_id(), "projectId": project_id })),
        }
        HELD.lock().await.remove(page.target_id());
        close_page(&page, &reason, project_id.as_deref()).await;
        idle::end(&account);
    });
}

// ---- idle close ----

#[derive(Debug, Default)]
pub struct IdleOutcome {
    pub deferred: bool,
}

fn idle_eligible(url: &str) -> bool {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return true;
    }
    is_claude_url(url) && !is_operation_path(claude_path(url))
}

/// Close the account's Chrome when it only has idle pages; foreign work defers the close.
pub async fn close_idle_chrome(account: &str) -> Result<IdleOutcome> {
    let config = account_config(account)?;
    if !chrome::is_up(config.port).await {
        return Ok(IdleOutcome::default());
    }
    let cached = SESSIONS.lock().await.get(account).cloned().filter(|session| session.browser.is_connected());
    let browser = match &cached {
        Some(session) => session.browser.clone(),
        None => Browser::connect(config.port).await?,
    };
    let urls: Vec<String> = browser.pages().await?.into_iter().map(|target| target.url).collect();
    let busy: Vec<&String> = urls.iter().filter(|url| !idle_eligible(url)).collect();
    if !busy.is_empty() {
        log_event("chrome.idle_close_deferred", json!({ "account": account, "port": config.port, "urls": busy }));
        return Ok(IdleOutcome { deferred: true });
    }
    chrome::close(&browser, &config).await?;
    SESSIONS.lock().await.remove(account);
    log_event("chrome.idle_close", json!({ "account": account, "port": config.port, "pages": urls.len() }));
    Ok(IdleOutcome { deferred: false })
}

pub mod idle {
    //! Per-account idle scheduler: after `CLAUDE_DESIGN_IDLE_CLOSE_MS` (default 20 min, `0` disables)
    //! without a tool call or held page, the account's Chrome closes. Only the MCP server enables it.

    use std::collections::HashMap;
    use std::sync::{Arc, LazyLock, OnceLock};
    use std::time::Duration;

    use serde_json::json;
    use tokio::sync::Mutex;

    use crate::util::log_event;

    #[derive(Default)]
    struct State {
        count: usize,
        generation: u64,
    }

    static STATE: LazyLock<std::sync::Mutex<HashMap<String, State>>> = LazyLock::new(Default::default);
    static CLOSING: LazyLock<std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>> = LazyLock::new(Default::default);
    static DELAY: OnceLock<Duration> = OnceLock::new();

    pub fn idle_close_ms() -> u64 {
        std::env::var("CLAUDE_DESIGN_IDLE_CLOSE_MS").ok().and_then(|raw| raw.trim().parse().ok()).unwrap_or(20 * 60_000)
    }

    fn closing_lock(account: &str) -> Arc<Mutex<()>> {
        CLOSING.lock().unwrap().entry(account.to_string()).or_default().clone()
    }

    pub fn start(accounts: &[String], ms: u64) {
        if ms == 0 || DELAY.set(Duration::from_millis(ms)).is_err() {
            return;
        }
        for account in accounts {
            arm(account);
        }
    }

    pub fn begin(account: &str) {
        let mut state = STATE.lock().unwrap();
        let entry = state.entry(account.to_string()).or_default();
        entry.count += 1;
        entry.generation += 1;
    }

    pub fn end(account: &str) {
        let idle = {
            let mut state = STATE.lock().unwrap();
            let entry = state.entry(account.to_string()).or_default();
            entry.count = entry.count.saturating_sub(1);
            entry.count == 0
        };
        if idle {
            arm(account);
        }
    }

    fn arm(account: &str) {
        let Some(delay) = DELAY.get().copied() else { return };
        let generation = {
            let mut state = STATE.lock().unwrap();
            let entry = state.entry(account.to_string()).or_default();
            if entry.count > 0 {
                return;
            }
            entry.generation += 1;
            entry.generation
        };
        let account = account.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let current = STATE.lock().unwrap().get(&account).map(|state| (state.count, state.generation));
            if current != Some((0, generation)) {
                return;
            }
            let lock = closing_lock(&account);
            let outcome = {
                let _guard = lock.lock().await;
                super::close_idle_chrome(&account).await
            };
            match outcome {
                Ok(outcome) if outcome.deferred => arm(&account),
                Ok(_) => {}
                Err(error) => log_event("chrome.idle_close_failed", json!({ "account": account, "error": format!("{error:#}") })),
            }
        });
    }

    /// Wait for an idle close in progress, so a relaunch never hands off to an exiting Chrome.
    pub async fn when_settled(account: &str) {
        let lock = closing_lock(account);
        drop(lock.lock().await);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_rpc_pages() {
        assert_eq!(rpc_rank("https://claude.ai/artifacts/design"), 0);
        assert_eq!(rpc_rank("https://claude.ai/recents"), 1);
        assert_eq!(rpc_rank("https://claude.ai/cowork/cse_1?artifact=x"), 2);
    }

    #[test]
    fn idle_eligibility() {
        assert!(idle_eligible("about:blank"));
        assert!(idle_eligible("https://claude.ai/artifacts/design"));
        assert!(!idle_eligible("https://claude.ai/chat/abc?artifact=x"));
        assert!(!idle_eligible("https://example.com/"));
    }

    #[test]
    fn live_user_only_results() {
        assert!(is_live_user_only(&json!({ "lastMessageRole": "user", "files": [] })));
        assert!(!is_live_user_only(&json!({ "lastMessageRole": "user", "terminal": true })));
        assert!(!is_live_user_only(&json!({ "lastMessageRole": "assistant" })));
    }
}
