//! The real [`Env`]/[`Ops`]: the account's signed-in Chrome session, the artifacts index, claude.ai
//! API calls made with `fetch` inside its pages, the turn wait and the background monitor
//! (`generation-wait.mjs`).

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use super::flow::{Env, Ops, settled_fields};
use super::requests::{Api, Request};
use crate::api::{Scoped, Upload, ccr_request, design_api_request, encode, fetch_file_bytes, frame_request, media_type_for, upload_file};
use crate::artifacts::conversation::{
    ccr_session_path, ensure_permission_mode, find_workspace_session_id, is_real_prompt, read_all_events, read_chat_messages,
};
use crate::artifacts::{Manifest, TypeSlugs, check, get_manifest, index, resolve_design, resolve_session_id, resolve_type_slugs};
use crate::session::{Session, ensure_session, hold_operation_page, with_operation_page, with_rpc_page};
use crate::util::{env_ms, log_event, now_ms};

/// Send one built request from a claude.ai page with the headers its API needs.
pub(crate) async fn send_request(scoped: &Scoped, request: &Request) -> Result<Value> {
    let body = request.body.as_ref();
    match request.api {
        Api::Frame => frame_request(scoped, request.method, &request.path, body).await,
        Api::Ccr => ccr_request(scoped, &request.path, request.method, body).await,
        Api::Plain => design_api_request(scoped, request.method, &request.path, body).await,
    }
}

/// The account's session.
pub(crate) struct Live {
    session: Arc<Session>,
    account: String,
}

impl Live {
    /// The signed-in (headless) session of `account`, launching Chrome when needed.
    pub async fn connect(account: &str) -> Result<Self> {
        Ok(Live { session: ensure_session(account, false, false).await?, account: account.to_string() })
    }
}

/// One claude.ai page of the session.
pub(crate) struct LiveOps {
    scoped: Scoped,
}

impl Env for Live {
    type Ops = LiveOps;

    fn now(&self) -> i64 {
        now_ms()
    }

    fn log(&self, event: &str, fields: Value) {
        log_event(event, fields);
    }

    fn entry(&self, id: &str) -> Option<Map<String, Value>> {
        index::entry(id)
    }

    fn find_by_name(&self, name: &str) -> Option<String> {
        index::find_by_name(name, &self.account).and_then(|entry| entry.get("projectId").and_then(Value::as_str).map(str::to_string))
    }

    fn update_entry(&self, id: &str, patch: Value) -> Result<()> {
        index::update_entry(id, patch, &self.account).map(drop)
    }

    fn remove_entry(&self, id: &str) -> Result<()> {
        index::remove_entry(id)
    }

    fn on_rpc<'a, T, F, Fut>(&'a self, f: F) -> BoxFuture<'a, Result<T>>
    where
        T: Send + 'a,
        F: Fn(LiveOps) -> Fut + Send + Sync + 'a,
        Fut: Future<Output = Result<T>> + Send + 'a,
    {
        Box::pin(with_rpc_page(&self.session, move |scoped| f(LiveOps { scoped })))
    }

    fn on_operation<'a, T, F, Fut>(&'a self, f: F) -> BoxFuture<'a, Result<T>>
    where
        T: Send + 'a,
        F: FnOnce(LiveOps) -> Fut + Send + 'a,
        Fut: Future<Output = Result<T>> + Send + 'a,
    {
        Box::pin(with_operation_page(&self.session, move |scoped| f(LiveOps { scoped })))
    }
}

/// Polls one project's turn until it settles; a second request for the same project extends it.
struct Monitor {
    deadline: Arc<AtomicI64>,
}

static MONITORS: LazyLock<Mutex<HashMap<String, Monitor>>> = LazyLock::new(Mutex::default);

/// Removes the monitor registration when the watch ends or is dropped by the page lease.
struct Registration {
    project_id: String,
    deadline: Arc<AtomicI64>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut monitors = MONITORS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if monitors.get(&self.project_id).is_some_and(|monitor| Arc::ptr_eq(&monitor.deadline, &self.deadline)) {
            monitors.remove(&self.project_id);
        }
    }
}

async fn watch(registration: Registration, account: String, interval: Duration) -> Result<Value> {
    let project_id = registration.project_id.clone();
    log_event("artifacts.monitor_start", json!({ "projectId": project_id, "account": account, "intervalMs": interval.as_millis() as u64 }));
    loop {
        match check::check(&project_id, &account).await {
            Ok(result) if result.get("status").and_then(Value::as_str) != Some("generating") => {
                log_event("artifacts.monitor_complete", json!({ "projectId": project_id, "status": result.get("status") }));
                return Ok(json!({ "projectId": project_id, "status": result.get("status"), "terminal": true }));
            }
            Ok(_) => {}
            Err(error) => log_event("artifacts.monitor_poll_failed", json!({ "projectId": project_id, "error": format!("{error:#}") })),
        }
        if now_ms() >= registration.deadline.load(Ordering::SeqCst) {
            log_event("artifacts.monitor_timeout", json!({ "projectId": project_id }));
            return Ok(json!({ "projectId": project_id, "status": "generating", "terminal": true }));
        }
        tokio::time::sleep(interval).await;
    }
}

fn is_generating(result: &Value) -> bool {
    result.get("status").and_then(Value::as_str) == Some("generating")
}

impl Ops for LiveOps {
    fn org(&self) -> String {
        self.scoped.org.clone()
    }

    async fn timezone(&self) -> String {
        self.scoped
            .page
            .evaluate("Intl.DateTimeFormat().resolvedOptions().timeZone")
            .await
            .ok()
            .and_then(|zone| zone.as_str().map(str::to_string))
            .unwrap_or_default()
    }

    async fn type_slugs(&self) -> TypeSlugs {
        resolve_type_slugs(&self.scoped).await
    }

    async fn call(&self, request: Request) -> Result<Value> {
        send_request(&self.scoped, &request).await
    }

    async fn upload(&self, path: &str, file: &Path) -> Result<Value> {
        let bytes = tokio::fs::read(file).await.with_context(|| format!("cannot read attachment {}", file.display()))?;
        let file_name = file.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        upload_file(&self.scoped, path, &Upload { field: "file", file_name: &file_name, media_type: media_type_for(&file_name), bytes: &bytes }).await
    }

    async fn get_manifest(&self, project_id: &str) -> Result<Manifest> {
        get_manifest(&self.scoped, project_id).await
    }

    async fn fetch_file(&self, url: &str) -> Result<Vec<u8>> {
        fetch_file_bytes(url).await
    }

    async fn read_chat_messages(&self, chat_id: &str) -> Result<Vec<Value>> {
        read_chat_messages(&self.scoped, chat_id).await
    }

    async fn real_prompt_count(&self, session_id: &str) -> Result<usize> {
        Ok(read_all_events(&self.scoped, session_id).await?.iter().filter(|event| is_real_prompt(event)).count())
    }

    async fn find_workspace_session_id(&self, chat_id: &str) -> Result<Option<String>> {
        find_workspace_session_id(&self.scoped, chat_id).await
    }

    async fn resolve_session_id(&self, project_id: &str) -> Result<Option<String>> {
        resolve_session_id(&self.scoped, project_id).await
    }

    async fn resolve_design_by_name(&self, name: &str) -> Result<Value> {
        resolve_design(&self.scoped, None, Some(name)).await
    }

    /// Strict listing: a failed or malformed response fails the sync instead of reading as "no
    /// systems", which would create a duplicate Design System.
    async fn design_systems(&self) -> Result<Vec<(String, String)>> {
        let slugs = resolve_type_slugs(&self.scoped).await;
        let path = format!("/api/frame/types/{}/instances?limit=50", encode(&slugs.design_system));
        let response = frame_request(&self.scoped, "GET", &path, None).await?;
        let instances = response.get("instances").and_then(Value::as_array).ok_or_else(|| anyhow!("Invalid Design System instances"))?;
        instances
            .iter()
            .map(|item| match (item.get("slug").and_then(Value::as_str), item.get("title").and_then(Value::as_str)) {
                (Some(slug), Some(title)) => Ok((slug.to_string(), title.to_string())),
                _ => bail!("Invalid Design System instance"),
            })
            .collect()
    }

    async fn ensure_permission_mode(&self, session_id: &str) -> Result<bool> {
        ensure_permission_mode(&self.scoped, session_id).await
    }

    async fn confirm_submitted(&self, session_id: &str, before: usize) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let path = ccr_session_path(session_id);
        loop {
            let (state, prompts) = tokio::try_join!(ccr_request(&self.scoped, &path, "GET", None), self.real_prompt_count(session_id))?;
            if prompts > before || state.get("worker_status").and_then(Value::as_str) != Some("idle") {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            if Instant::now() >= deadline {
                bail!("artifacts submit was not confirmed within 30s");
            }
        }
    }

    async fn wait_for_turn(&self, project_id: &str, baseline: &str, timeout_ms: f64) -> Result<Map<String, Value>> {
        let started = now_ms();
        let deadline = started + if timeout_ms.is_finite() { timeout_ms.max(0.0) as i64 } else { 0 };
        let mut result;
        loop {
            result = check::check(project_id, &self.scoped.account).await?;
            if !is_generating(&result) || now_ms() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis((deadline - now_ms()).clamp(0, 5_000) as u64)).await;
            if now_ms() > deadline {
                break;
            }
        }
        Ok(settled_fields(&result, baseline, now_ms() - started, is_generating(&result)))
    }

    /// Hold this operation page while a detached monitor polls `design_check` until the turn
    /// settles (or `CLAUDE_DESIGN_PAGE_LEASE_MS` passes); the held page also keeps the idle close away.
    async fn monitor(&self, project_id: &str) {
        let lease = env_ms("CLAUDE_DESIGN_PAGE_LEASE_MS", 2_700_000) as i64;
        let interval = Duration::from_millis(env_ms("CLAUDE_DESIGN_MONITOR_INTERVAL_MS", 30_000));
        let registration = {
            let mut monitors = MONITORS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(existing) = monitors.get(project_id) {
                existing.deadline.store(now_ms() + lease, Ordering::SeqCst);
                return;
            }
            let deadline = Arc::new(AtomicI64::new(now_ms() + lease));
            monitors.insert(project_id.to_string(), Monitor { deadline: deadline.clone() });
            Registration { project_id: project_id.to_string(), deadline }
        };
        let account = self.scoped.account.clone();
        let completion = watch(registration, account.clone(), interval).boxed();
        hold_operation_page(self.scoped.page.clone(), account, completion, "artifacts-monitor", Some(project_id.to_string())).await;
    }
}
