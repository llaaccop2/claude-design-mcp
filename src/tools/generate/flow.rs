//! `design_create` / `design_iterate` turns through the claude.ai APIs (no composer UI): artifact
//! creation, the Cowork session, Design System binding, attachments, the prompt as an `/events`
//! batch, confirmation and the wait or background monitor. The request shapes are documented in
//! `docs/unofficial-api.md`.
//!
//! The flows run against two seams so their ordering and rollback are testable: [`Env`] (the
//! account, the artifacts index and which page a step runs on) and [`Ops`] (everything done on one
//! claude.ai page: API calls made with `fetch` inside it).

use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use super::design_system::{Choice, match_design_system};
use super::model::{ModelRequest, effort_api, select_model_id};
use super::requests::{self, ArtifactNote, DESIGN_ENTRYPOINT, Prompt, Request, SessionStart};
use crate::api::HttpError;
use crate::artifacts::conversation::{EMPTY_SIGNATURE, chat_idle, chat_prompt_count};
use crate::artifacts::{DesignLocation, Manifest, TypeSlugs, artifact_signature, artifact_url};
use crate::util::to_iso;

/// Cowork turns publish after every file write and an account may publish only 200 times per UTC
/// day, so design prompts ask Claude to batch them into one publish call.
pub const PUBLISH_GUIDANCE: &str = "[게시 지침] Artifact publish 는 계정당 하루 200회 한도가 있다.\n파일을 모두 작성·수정한 뒤 마지막에 publish 를 한 번만 호출하고(여러 파일은 files 로 묶는다), 파일마다·수정마다 publish 하지 않는다.\n확인 후 고칠 것이 있으면 수정을 모아 한 번 더 publish 한다.";

/// `prompt` with [`PUBLISH_GUIDANCE`] appended, unless `CLAUDE_DESIGN_BATCH_PUBLISH=0`.
pub fn with_publish_guidance(prompt: &str) -> String {
    publish_guidance_for(prompt, std::env::var("CLAUDE_DESIGN_BATCH_PUBLISH").ok().as_deref())
}

fn publish_guidance_for(prompt: &str, setting: Option<&str>) -> String {
    if setting == Some("0") { prompt.to_string() } else { format!("{prompt}\n\n{PUBLISH_GUIDANCE}") }
}

/// Everything a flow does on one claude.ai page.
pub(crate) trait Ops: Send + Sync {
    fn org(&self) -> String;
    /// The browser's IANA time zone, sent with new sessions.
    fn timezone(&self) -> impl Future<Output = String> + Send;
    fn type_slugs(&self) -> impl Future<Output = TypeSlugs> + Send;
    /// One JSON request (see [`requests`]).
    fn call(&self, request: Request) -> impl Future<Output = Result<Value>> + Send;
    /// One multipart file upload (field `file`) to `path`.
    fn upload(&self, path: &str, file: &Path) -> impl Future<Output = Result<Value>> + Send;
    fn get_manifest(&self, project_id: &str) -> impl Future<Output = Result<Manifest>> + Send;
    fn fetch_file(&self, url: &str) -> impl Future<Output = Result<Vec<u8>>> + Send;
    fn read_chat_messages(&self, chat_id: &str) -> impl Future<Output = Result<Vec<Value>>> + Send;
    /// Real (non-synthetic) prompts in a Cowork session.
    fn real_prompt_count(&self, session_id: &str) -> impl Future<Output = Result<usize>> + Send;
    fn find_workspace_session_id(&self, chat_id: &str) -> impl Future<Output = Result<Option<String>>> + Send;
    fn resolve_session_id(&self, project_id: &str) -> impl Future<Output = Result<Option<String>>> + Send;
    fn resolve_design_by_name(&self, name: &str) -> impl Future<Output = Result<Value>> + Send;
    /// The account's Design Systems as `(id, title)`.
    fn design_systems(&self) -> impl Future<Output = Result<Vec<(String, String)>>> + Send;
    fn ensure_permission_mode(&self, session_id: &str) -> impl Future<Output = Result<bool>> + Send;
    /// Wait (30 s) until the prompt shows up in the session's events or the worker starts.
    fn confirm_submitted(&self, session_id: &str, before: usize) -> impl Future<Output = Result<()>> + Send;
    /// Wait for the turn to settle (`waitForArtifactTurn`); returns the settled fields.
    fn wait_for_turn(&self, project_id: &str, baseline: &str, timeout_ms: f64) -> impl Future<Output = Result<Map<String, Value>>> + Send;
    /// Watch an unsettled turn in the background (`monitorUntilSettled`).
    fn monitor(&self, project_id: &str) -> impl Future<Output = ()> + Send;
}

/// The account, the artifacts index and the pages flows run on.
pub(crate) trait Env: Sync {
    type Ops: Ops;
    fn now(&self) -> i64;
    fn log(&self, event: &str, fields: Value);
    fn entry(&self, id: &str) -> Option<Map<String, Value>>;
    fn find_by_name(&self, name: &str) -> Option<String>;
    fn update_entry(&self, id: &str, patch: Value) -> Result<()>;
    fn remove_entry(&self, id: &str) -> Result<()>;
    /// Run `f` on the background RPC page (retried once on a detached page).
    fn on_rpc<'a, T, F, Fut>(&'a self, f: F) -> BoxFuture<'a, Result<T>>
    where
        T: Send + 'a,
        F: Fn(Self::Ops) -> Fut + Send + Sync + 'a,
        Fut: Future<Output = Result<T>> + Send + 'a;
    /// Run `f` on a fresh operation page, closed afterwards unless a monitor holds it.
    fn on_operation<'a, T, F, Fut>(&'a self, f: F) -> BoxFuture<'a, Result<T>>
    where
        T: Send + 'a,
        F: FnOnce(Self::Ops) -> Fut + Send + 'a,
        Fut: Future<Output = Result<T>> + Send + 'a;
}

/// Validated `design_create` input.
#[derive(Clone, Debug)]
pub struct CreateArgs {
    pub choice: Choice,
    pub prompt: String,
    pub request: ModelRequest,
    pub effort: String,
    pub attachments: Vec<PathBuf>,
    pub name: String,
    /// An explicit name without `fresh: true` reuses an existing artifact of that name.
    pub reuse_by_name: bool,
    pub wait: bool,
    pub timeout_ms: f64,
    /// The timeout a reuse passes on to iterate (`args.timeoutMs`, iterate's own default otherwise).
    pub reuse_timeout_ms: f64,
}

/// Validated `design_iterate` input.
#[derive(Clone, Debug)]
pub struct IterateArgs {
    pub project_id: String,
    pub prompt: String,
    pub request: ModelRequest,
    pub effort: String,
    /// Local files uploaded as Cowork attachments and sent with the prompt.
    pub attachments: Vec<PathBuf>,
    pub design_system: Option<String>,
    pub wait: bool,
    pub timeout_ms: f64,
}

struct Turn {
    location: DesignLocation,
    model: String,
    effort: String,
    echo: Map<String, Value>,
    baseline: String,
    wait: bool,
    timeout_ms: f64,
}

fn still_running(project_id: &str) -> anyhow::Error {
    anyhow!("a turn is still running on {project_id}; poll design_check first")
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error.downcast_ref::<HttpError>().is_some_and(|error| error.status == 404)
}

fn iso(ms: i64) -> Value {
    json!(to_iso(&json!(ms)))
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// The resolved model id and effort of a turn: `(model id, canonical effort, API effort)`.
pub(crate) struct Settings {
    pub model: String,
    pub effort: String,
    pub effort_api: &'static str,
}

/// Map the requested model to the account's model id (`claude_ai_available_models`) and the effort
/// name to the API level.
pub(crate) async fn resolve_settings<O: Ops>(ops: &O, request: &ModelRequest, effort: &str) -> Result<Settings> {
    let (effort, effort_api) = effort_api(effort)?;
    let bootstrap = ops.call(requests::available_models(&ops.org())).await?;
    let ids = requests::model_ids(&bootstrap);
    if ids.is_empty() {
        bail!("the account lists no models");
    }
    Ok(Settings { model: select_model_id(&ids, request)?, effort, effort_api })
}

/// The Design System `requested` names, as `(slug, title)`.
pub(crate) async fn resolve_design_system<O: Ops>(ops: &O, requested: &str) -> Result<(String, String)> {
    let systems = ops.design_systems().await?;
    let titles: Vec<&str> = systems.iter().map(|(_, title)| title.as_str()).collect();
    let (index, name) = match_design_system(&titles, requested)?;
    Ok((systems[index].0.clone(), name))
}

/// Create an empty artifact of `type_slug`; returns its id.
pub(crate) async fn create_artifact<O: Ops>(ops: &O, type_slug: &str, title: &str, entrypoint: &str) -> Result<String> {
    let response = ops.call(requests::create_artifact(type_slug, title, entrypoint, &new_id())).await?;
    response.get("slug").and_then(Value::as_str).filter(|slug| !slug.is_empty()).map(str::to_string).ok_or_else(|| anyhow!("artifact create returned no slug"))
}

/// Start a warm Cowork session for `location`'s artifact (stored in `location.session_id` as soon
/// as it exists, so a later failure can delete it), tag it with the artifact and name it.
pub(crate) async fn open_session<O: Ops>(ops: &O, location: &mut DesignLocation, type_slug: &str, title: &str, settings: &Settings) -> Result<String> {
    let timezone = ops.timezone().await;
    let start = SessionStart { model: &settings.model, effort: settings.effort_api, type_slug, timezone: &timezone };
    let response = ops.call(requests::start_session(&ops.org(), &start)).await?;
    let session_id = requests::started_session_id(&response).ok_or_else(|| anyhow!("Cowork session start returned no session id"))?;
    location.session_id = Some(session_id.clone());
    ops.call(requests::record_origin(&session_id, &location.project_id)).await?;
    ops.call(requests::rename_session(&session_id, title)).await?;
    Ok(session_id)
}

/// Upload local files as Cowork attachments, in order.
pub(crate) async fn upload_attachments<O: Ops>(ops: &O, files: &[PathBuf]) -> Result<Vec<Value>> {
    let path = requests::attachments_path(&ops.org());
    let mut uploaded = Vec::with_capacity(files.len());
    for file in files {
        uploaded.push(ops.upload(&path, file).await?);
    }
    Ok(uploaded)
}

/// The `set_model`/`apply_flag_settings` changes a session needs before a prompt: only what differs
/// from its current `config`.
pub(crate) fn session_changes<'a>(state: &Value, settings: &'a Settings) -> (Option<&'a str>, Option<&'static str>) {
    let current = |key: &str| state.pointer(&format!("/config/{key}")).and_then(Value::as_str);
    let model = (current("model") != Some(settings.model.as_str())).then_some(settings.model.as_str());
    let effort = (current("effort_level") != Some(settings.effort_api)).then_some(settings.effort_api);
    (model, effort)
}

/// The hidden notes sent before a Design prompt: its artifact and, when grounded, its Design System.
fn prompt_context(project_id: &str, note: ArtifactNote, system_id: Option<&str>) -> String {
    let artifact = requests::artifact_context(project_id, "Design", note);
    match system_id {
        Some(id) => format!("{artifact}\n{}", requests::design_system_context(id)),
        None => artifact,
    }
}

/// Post one prompt (with its session changes) as an `/events` batch.
pub(crate) async fn send_prompt<O: Ops>(ops: &O, prompt: &Prompt<'_>) -> Result<()> {
    ops.call(requests::post_events(prompt.session_id, requests::prompt_events(prompt, new_id))).await.map(drop)
}

/// Unattended runs: switch the Cowork session to `acceptEdits` (as the web app does) as soon as the prompt lands. A
/// failure only loses the head start: design_check still answers any prompt that appears.
async fn set_permission_mode<E: Env>(env: &E, ops: &E::Ops, project_id: &str, session_id: Option<&str>) {
    let Some(session_id) = session_id.filter(|id| !id.is_empty()) else { return };
    match ops.ensure_permission_mode(session_id).await {
        Ok(true) => env.log("artifacts.permission_mode_set", json!({ "projectId": project_id, "sessionId": session_id })),
        Ok(false) => {}
        Err(error) => env.log("artifacts.permission_mode_failed", json!({ "projectId": project_id, "sessionId": session_id, "error": format!("{error:#}") })),
    }
}

async fn finish_turn<O: Ops>(ops: &O, turn: Turn) -> Result<Map<String, Value>> {
    let location = &turn.location;
    let project_id = location.project_id.as_str();
    let mut result = Map::new();
    result.insert("projectId".into(), json!(project_id));
    result.insert("url".into(), json!(artifact_url(project_id, location.session_id.as_deref(), location.chat_id.as_deref())));
    if location.surface != "chat" {
        result.insert("sessionId".into(), json!(location.session_id));
    }
    result.insert("backend".into(), json!("artifacts"));
    result.insert("model".into(), json!(turn.model));
    result.insert("effort".into(), json!(turn.effort));
    result.extend(turn.echo);
    if !turn.wait {
        ops.monitor(project_id).await;
        result.insert("submitted".into(), json!(true));
        result.insert("pending".into(), json!(true));
        return Ok(result);
    }
    let settled = ops.wait_for_turn(project_id, &turn.baseline, turn.timeout_ms).await?;
    if settled.get("timedOut") == Some(&json!(true)) {
        ops.monitor(project_id).await;
    }
    result.extend(settled);
    Ok(result)
}

/// The settled-turn fields `design_create`/`design_iterate` return from a `design_check` result.
pub fn settled_fields(check: &Value, baseline: &str, ms: i64, timed_out: bool) -> Map<String, Value> {
    let signature = check.get("signature").and_then(Value::as_str).unwrap_or_default();
    let files = check.get("files").cloned().unwrap_or_else(|| json!([]));
    let mut settled = Map::new();
    settled.insert("status".into(), check.get("status").cloned().unwrap_or(Value::Null));
    settled.insert("released".into(), json!(!timed_out));
    settled.insert("stable".into(), json!(!timed_out));
    if let Some(cost) = check.get("costUsd").filter(|cost| cost.is_number()) {
        settled.insert("costUsd".into(), cost.clone());
    }
    settled.insert("hasFiles".into(), json!(files.as_array().is_some_and(|files| !files.is_empty())));
    settled.insert("changed".into(), json!(signature != EMPTY_SIGNATURE.as_str() && signature != baseline));
    settled.insert("answered".into(), json!(false));
    settled.insert("ms".into(), json!(ms));
    if timed_out {
        settled.insert("timedOut".into(), json!(true));
    }
    settled.insert("files".into(), files);
    settled
}

/// `design_create`: reuse a same-named artifact (unless `fresh`), or create a Design, start its
/// Cowork session (bound to the artifact and, when asked, a Design System), upload attachments and
/// post the first prompt. A failure before the prompt is sent deletes the blank artifact, its
/// session and its index entry.
pub(crate) async fn create<E: Env>(env: &E, args: CreateArgs) -> Result<Value> {
    if args.reuse_by_name {
        let name = args.name.as_str();
        let mut existing = env.find_by_name(name);
        if existing.is_none() {
            existing = env
                .on_rpc(|ops| async move {
                    match ops.resolve_design_by_name(name).await {
                        Ok(design) => Ok(design.get("projectId").and_then(Value::as_str).map(str::to_string)),
                        Err(error) if error.to_string() == format!("remote project not found by name: {name}") => Ok(None),
                        Err(error) => Err(error),
                    }
                })
                .await?;
        }
        if let Some(project_id) = existing {
            let iterate_args = IterateArgs {
                project_id,
                prompt: args.prompt.clone(),
                request: args.request.clone(),
                effort: args.effort.clone(),
                attachments: args.attachments.clone(),
                design_system: args.choice.design_system().map(str::to_string),
                wait: args.wait,
                timeout_ms: args.reuse_timeout_ms,
            };
            let mut result = iterate(env, iterate_args).await?;
            result.extend(args.choice.echo());
            result.insert("name".into(), json!(name));
            result.insert("reused".into(), json!(true));
            return Ok(Value::Object(result));
        }
    }
    env.on_operation(|ops| async move {
        let mut created = None;
        let mut sent = false;
        match create_steps(env, &ops, &args, &mut created, &mut sent).await {
            Ok(result) => Ok(Value::Object(result)),
            Err(error) => {
                if !sent {
                    clean_up_blank(env, &ops, created).await;
                }
                Err(error)
            }
        }
    })
    .await
}

/// Delete the blank artifact a failed create left behind (its Cowork session too: deleting the
/// artifact leaves the session active in the sidebar). Cleanup failures are logged, never raised.
pub(crate) async fn clean_up_blank<E: Env>(env: &E, ops: &E::Ops, created: Option<DesignLocation>) {
    let Some(location) = created else { return };
    let project_id = location.project_id.as_str();
    let log_failure = |step: &str, error: anyhow::Error| {
        env.log("create.cleanup_failed", json!({ "projectId": project_id, "step": step, "error": format!("{error:#}") }));
    };
    if let Err(error) = ops.call(requests::delete_artifact(project_id)).await {
        log_failure("frame", error);
    }
    if let Some(session_id) = &location.session_id
        && let Err(error) = ops.call(requests::delete_session(session_id)).await
    {
        log_failure("session", error);
    }
    let _ = env.remove_entry(project_id);
}

/// The artifact's current files signature; only a not-yet-published empty artifact may lack a manifest.
async fn baseline_of<O: Ops>(ops: &O, project_id: &str) -> Result<String> {
    match ops.get_manifest(project_id).await {
        Ok(manifest) => Ok(artifact_signature(&manifest.files)),
        Err(error) if is_not_found(&error) => Ok(EMPTY_SIGNATURE.clone()),
        Err(error) => Err(error),
    }
}

async fn create_steps<E: Env>(env: &E, ops: &E::Ops, args: &CreateArgs, created: &mut Option<DesignLocation>, sent: &mut bool) -> Result<Map<String, Value>> {
    // Everything that can be refused without side effects is resolved before the artifact exists.
    let settings = resolve_settings(ops, &args.request, &args.effort).await?;
    let system = match args.choice.design_system() {
        Some(requested) => Some(resolve_design_system(ops, requested).await?),
        None => None,
    };
    let slugs = ops.type_slugs().await;
    let project_id = create_artifact(ops, &slugs.design, &args.name, DESIGN_ENTRYPOINT).await?;
    let location = created.insert(DesignLocation { surface: "cowork", session_id: None, chat_id: None, project_id: project_id.clone() });
    env.update_entry(&project_id, json!({ "pendingCreateAt": iso(env.now()) }))?;
    let session_id = open_session(ops, location, &slugs.design, &args.name, &settings).await?;
    let system_id = system.as_ref().map(|(id, _)| id.as_str());
    env.update_entry(&project_id, json!({ "name": args.name, "sessionId": session_id, "surface": "cowork", "chatId": null, "designSystemId": system_id }))?;
    // The Design System is bound before the first prompt so the opening turn already reads it.
    if let Some((id, _)) = &system {
        ops.call(requests::bind_design_systems(&session_id, std::slice::from_ref(id), env.now())).await?;
    }
    let attachments = upload_attachments(ops, &args.attachments).await?;
    let baseline = baseline_of(ops, &project_id).await?;
    let text = with_publish_guidance(&args.prompt);
    let context = prompt_context(&project_id, ArtifactNote::New, system_id);
    let prompt = Prompt { session_id: &session_id, text: &text, context: Some(&context), attachments: &attachments, set_model: None, set_effort: None };
    send_prompt(ops, &prompt).await?;
    *sent = true;
    env.update_entry(&project_id, json!({ "pendingCreateAt": null }))?;
    ops.confirm_submitted(&session_id, 0).await?;
    set_permission_mode(env, ops, &project_id, Some(&session_id)).await;
    env.update_entry(&project_id, submit_patch(Map::new(), None, &baseline, env.now(), 1))?;
    let echo = match system {
        Some((_, name)) => Map::from_iter([("designSystem".to_string(), json!(name))]),
        None => args.choice.echo(),
    };
    let location = created.clone().expect("created above");
    let turn = Turn { location, model: settings.model, effort: settings.effort, echo, baseline, wait: args.wait, timeout_ms: args.timeout_ms };
    let mut result = finish_turn(ops, turn).await?;
    result.insert("name".into(), json!(args.name));
    Ok(result)
}

fn submit_patch(mut patch: Map<String, Value>, workspace: Option<&str>, baseline: &str, now: i64, prompt_count: usize) -> Value {
    if let Some(workspace) = workspace {
        patch.insert("workspaceSessionId".into(), json!(workspace));
    }
    patch.insert("lastSubmitSignature".into(), json!(baseline));
    patch.insert("submittedAt".into(), iso(now));
    patch.insert("promptCountAtSubmit".into(), json!(prompt_count));
    Value::Object(patch)
}

/// The session a follow-up prompt goes to, with its state.
struct Target {
    session_id: String,
    state: Value,
    /// The chat's human messages before the prompt, for chat-surface artifacts.
    chat_humans: Option<usize>,
}

/// `design_iterate`: refuse while a turn runs (or the chat refuses sends), then post the follow-up
/// prompt to the artifact's Cowork session (a chat's backing `workspace_session_id`), switching its
/// model and effort first when they differ, binding the Design System when asked and uploading
/// the attachments first (an upload failure sends nothing).
pub(crate) async fn iterate<E: Env>(env: &E, args: IterateArgs) -> Result<Map<String, Value>> {
    let args = &args;
    let project_id = args.project_id.as_str();
    let entry = env.entry(project_id);
    let entry_str = |field: &str| entry.as_ref().and_then(|entry| entry.get(field)).and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_string);
    let cached_workspace = entry_str("workspaceSessionId");
    let remembered_system = entry_str("designSystemId");
    let chat_id = match entry_str("surface").as_deref() {
        Some("chat") => entry_str("chatId"),
        _ => None,
    };
    let (chat_id, cached_workspace) = (&chat_id, &cached_workspace);
    let target = env
        .on_rpc(|ops| async move {
            if let Some(chat_id) = chat_id {
                // `serving.send_refusal` is not consulted: it describes the legacy REST send and is
                // set even on chats the web app sends to (measured 2026-12-15); the prompt goes to
                // the chat's Cowork session instead.
                let serving = ops.call(requests::chat_serving(&ops.org(), chat_id)).await?;
                let served = serving.get("workspace_session_id").and_then(Value::as_str).filter(|id| !id.is_empty()).map(str::to_string);
                let session_id = match served.or_else(|| cached_workspace.clone()) {
                    Some(session_id) => session_id,
                    None => ops.find_workspace_session_id(chat_id).await?.ok_or_else(|| anyhow!("no Cowork session behind chat {chat_id}"))?,
                };
                let state = ops.call(requests::session_state(&session_id)).await?;
                let messages = ops.read_chat_messages(chat_id).await?;
                if !chat_idle(&messages, Some(&state)) {
                    return Err(still_running(project_id));
                }
                return Ok(Target { session_id, state, chat_humans: Some(chat_prompt_count(&messages)) });
            }
            let Some(session_id) = ops.resolve_session_id(project_id).await? else { bail!("no Cowork session found for artifact {project_id}") };
            let state = ops.call(requests::session_state(&session_id)).await?;
            if state.get("worker_status").and_then(Value::as_str) != Some("idle") {
                return Err(still_running(project_id));
            }
            Ok(Target { session_id, state, chat_humans: None })
        })
        .await?;
    env.on_operation(|ops| async move {
        let ops = &ops;
        let session_id = target.session_id.as_str();
        let settings = resolve_settings(ops, &args.request, &args.effort).await?;
        let mut echo = Map::new();
        let mut system_id = remembered_system.clone();
        if let Some(requested) = &args.design_system {
            let (id, name) = resolve_design_system(ops, requested).await?;
            ops.call(requests::bind_design_systems(session_id, std::slice::from_ref(&id), env.now())).await?;
            echo.insert("designSystem".into(), json!(name));
            system_id = Some(id);
        }
        let attachments = upload_attachments(ops, &args.attachments).await?;
        let baseline = artifact_signature(&ops.get_manifest(project_id).await?.files);
        let before = ops.real_prompt_count(session_id).await?;
        let (set_model, set_effort) = session_changes(&target.state, &settings);
        let text = with_publish_guidance(&args.prompt);
        let context = prompt_context(project_id, ArtifactNote::Existing, system_id.as_deref());
        send_prompt(ops, &Prompt { session_id, text: &text, context: Some(&context), attachments: &attachments, set_model, set_effort }).await?;
        ops.confirm_submitted(session_id, before).await?;
        set_permission_mode(env, ops, project_id, Some(session_id)).await;
        let (location, patch, workspace, count) = match (chat_id, target.chat_humans) {
            (Some(chat_id), Some(humans)) => {
                let patch = Map::from_iter([("sessionId".into(), Value::Null), ("surface".into(), json!("chat")), ("chatId".into(), json!(chat_id))]);
                let location = DesignLocation { surface: "chat", session_id: None, chat_id: Some(chat_id.clone()), project_id: project_id.to_string() };
                (location, patch, Some(session_id), humans + 1)
            }
            _ => {
                let patch = Map::from_iter([("sessionId".into(), json!(session_id))]);
                let location =
                    DesignLocation { surface: "cowork", session_id: Some(session_id.to_string()), chat_id: None, project_id: project_id.to_string() };
                (location, patch, None, before + 1)
            }
        };
        let mut patch = patch;
        if let Some(id) = &system_id {
            patch.insert("designSystemId".into(), json!(id));
        }
        env.update_entry(project_id, submit_patch(patch, workspace, &baseline, env.now(), count))?;
        let turn = Turn { location, model: settings.model, effort: settings.effort, echo, baseline, wait: args.wait, timeout_ms: args.timeout_ms };
        finish_turn(ops, turn).await
    })
    .await
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::tools::generate::model::parse_model_request;
    use crate::tools::generate::requests::Api;

    pub const ID: &str = "123e4567-e89b-42d3-a456-426614174000";
    pub const CHAT: &str = "22222222-2222-2222-2222-222222222222";

    /// A scripted page and environment recording every step.
    pub struct Fake {
        pub calls: Mutex<Vec<String>>,
        pub requests: Mutex<Vec<Request>>,
        pub patches: Mutex<Vec<(String, Value)>>,
        pub logs: Mutex<Vec<(String, Value)>>,
        pub entry: Option<Map<String, Value>>,
        pub by_name: Option<String>,
        pub remote: Option<String>,
        /// The id `create` answers.
        pub slug: String,
        /// The id a session start answers.
        pub session: String,
        /// `(call label, error)`: that call fails.
        pub fail: Vec<(String, String)>,
        pub confirm_error: Option<String>,
        pub messages: Vec<Value>,
        pub ccr_state: Value,
        pub serving: Value,
        pub workspace: Option<String>,
        pub confirmed: AtomicBool,
        pub expected_confirm: Mutex<Option<(String, usize)>>,
        /// Design Systems listed, as `(id, title)`.
        pub systems: Vec<(String, String)>,
        /// The published manifest files.
        pub published: Vec<Value>,
        /// The published `project/design-system.json`.
        pub index: Value,
        /// `get_manifest` answers 404 (a never-published artifact).
        pub unpublished: bool,
    }

    impl Default for Fake {
        fn default() -> Self {
            Fake {
                calls: Mutex::default(),
                requests: Mutex::default(),
                patches: Mutex::default(),
                logs: Mutex::default(),
                entry: None,
                by_name: None,
                remote: None,
                slug: "id".into(),
                session: "cse_test".into(),
                fail: Vec::new(),
                confirm_error: None,
                messages: Vec::new(),
                ccr_state: json!({ "worker_status": "idle", "status_bucket": "completed", "config": { "model": "claude-opus-5-5", "effort_level": "xhigh" } }),
                serving: json!({ "workspace_served": true, "send_refusal": null }),
                workspace: None,
                confirmed: AtomicBool::new(false),
                expected_confirm: Mutex::new(None),
                systems: vec![("ds-brand".into(), "Brand".into())],
                published: Vec::new(),
                index: Value::Null,
                unpublished: false,
            }
        }
    }

    /// A short label for a request, used in recorded call lists and `Fake::fail`.
    pub fn label(request: &Request) -> String {
        let path = request.path.split('?').next().unwrap_or_default();
        let put = |key: &str| request.body.as_ref().is_some_and(|body| body.get(key).is_some());
        match (request.api, request.method) {
            (Api::Frame, "POST") if path.ends_with("/create") => "create".into(),
            (Api::Frame, "DELETE") => "delete".into(),
            (Api::Plain, "POST") if path.ends_with("/cowork/sessions") => "start".into(),
            (Api::Plain, "GET") if path.ends_with("/serving") => "serving".into(),
            (Api::Plain, "GET") if path.contains("/app_start") => "models".into(),
            (Api::Ccr, "PUT") if put("add_tags") => "origin".into(),
            (Api::Ccr, "PUT") if put("client_metadata") => "bind".into(),
            (Api::Ccr, "PUT") if put("title") => "rename".into(),
            (Api::Ccr, "POST") if path.ends_with("/events") => "events".into(),
            (Api::Ccr, method) => format!("{method} {path}"),
            (_, method) => format!("{method} {path}"),
        }
    }

    impl Fake {
        pub fn record(&self, call: impl Into<String>) {
            self.calls.lock().unwrap().push(call.into());
        }

        pub fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn failure(&self, call: &str) -> Result<()> {
            match self.fail.iter().find(|(label, _)| label == call) {
                Some((_, error)) => bail!("{error}"),
                _ => Ok(()),
            }
        }

        /// The bodies of the recorded requests with this label.
        pub fn bodies(&self, call: &str) -> Vec<Value> {
            self.requests.lock().unwrap().iter().filter(|request| label(request) == call).map(|request| request.body.clone().unwrap_or(Value::Null)).collect()
        }

        pub fn last_entry(&self) -> Value {
            self.last_patch()
        }

        fn last_patch(&self) -> Value {
            self.patches.lock().unwrap().last().unwrap().1.clone()
        }
    }

    impl Ops for &Fake {
        fn org(&self) -> String {
            "org".into()
        }
        async fn timezone(&self) -> String {
            "Asia/Seoul".into()
        }
        async fn type_slugs(&self) -> TypeSlugs {
            TypeSlugs { design: "design-type".into(), design_system: "ds-type".into() }
        }
        async fn call(&self, request: Request) -> Result<Value> {
            let call = label(&request);
            self.record(call.clone());
            self.requests.lock().unwrap().push(request);
            self.failure(&call)?;
            Ok(match call.as_str() {
                "create" => json!({ "slug": self.slug }),
                "start" => json!({ "session": { "id": self.session } }),
                "models" => json!({ "claude_ai_available_models": { "models": [{ "model_id": "claude-opus-5-5" }, { "model_id": "claude-sonnet-5" }] } }),
                "serving" => self.serving.clone(),
                call if call.starts_with("GET /v1/code/sessions/") => self.ccr_state.clone(),
                _ => Value::Null,
            })
        }
        async fn upload(&self, path: &str, file: &Path) -> Result<Value> {
            assert_eq!(path, "/api/organizations/org/cowork/attachments");
            let name = file.file_name().unwrap().to_string_lossy().into_owned();
            if name.ends_with(".zip") {
                assert!(file.is_file(), "the archive exists while uploaded");
            }
            self.record(format!("upload:{name}"));
            self.failure("upload")?;
            Ok(json!({ "file_name": name }))
        }
        async fn get_manifest(&self, _project_id: &str) -> Result<Manifest> {
            self.record("baseline");
            if self.unpublished {
                return Err(HttpError { status: 404, path: "/api/frame/x".into(), detail: None }.into());
            }
            Ok(Manifest { ver: "1".into(), asset_token: "t".into(), title: "Card".into(), updated_at: None, files: self.published.clone() })
        }
        async fn fetch_file(&self, url: &str) -> Result<Vec<u8>> {
            assert!(url.contains("design-system.json"), "{url}");
            Ok(self.index.to_string().into_bytes())
        }
        async fn read_chat_messages(&self, chat_id: &str) -> Result<Vec<Value>> {
            assert_eq!(chat_id, CHAT);
            Ok(self.messages.clone())
        }
        async fn real_prompt_count(&self, _session_id: &str) -> Result<usize> {
            Ok(1)
        }
        async fn find_workspace_session_id(&self, _chat_id: &str) -> Result<Option<String>> {
            self.record("discover");
            Ok(self.workspace.clone())
        }
        async fn resolve_session_id(&self, project_id: &str) -> Result<Option<String>> {
            Ok(Some(format!("cse_{}", project_id.replace('-', ""))))
        }
        async fn resolve_design_by_name(&self, name: &str) -> Result<Value> {
            match &self.remote {
                Some(project_id) => Ok(json!({ "projectId": project_id })),
                None => bail!("remote project not found by name: {name}"),
            }
        }
        async fn design_systems(&self) -> Result<Vec<(String, String)>> {
            Ok(self.systems.clone())
        }
        async fn ensure_permission_mode(&self, session_id: &str) -> Result<bool> {
            self.record(format!("permission-mode:{session_id}"));
            Ok(true)
        }
        async fn confirm_submitted(&self, session_id: &str, before: usize) -> Result<()> {
            self.record("confirm");
            if let Some(expected) = self.expected_confirm.lock().unwrap().as_ref() {
                assert_eq!((session_id, before), (expected.0.as_str(), expected.1));
            }
            if let Some(error) = &self.confirm_error {
                bail!("{error}");
            }
            self.confirmed.store(true, Ordering::SeqCst);
            Ok(())
        }
        async fn wait_for_turn(&self, _project_id: &str, baseline: &str, _timeout_ms: f64) -> Result<Map<String, Value>> {
            self.record("wait");
            Ok(settled_fields(&json!({ "status": "done", "signature": "new", "costUsd": 0.25, "files": [{ "path": "card.html" }] }), baseline, 5, false))
        }
        async fn monitor(&self, project_id: &str) {
            self.record(format!("monitor:{project_id}"));
        }
    }

    impl<'a> Env for &'a Fake {
        type Ops = &'a Fake;
        fn now(&self) -> i64 {
            0
        }
        fn log(&self, event: &str, fields: Value) {
            self.logs.lock().unwrap().push((event.to_string(), fields));
        }
        fn entry(&self, _id: &str) -> Option<Map<String, Value>> {
            self.entry.clone()
        }
        fn find_by_name(&self, _name: &str) -> Option<String> {
            self.by_name.clone()
        }
        fn update_entry(&self, id: &str, patch: Value) -> Result<()> {
            let label = match patch.get("pendingCreateAt") {
                Some(Value::Null) => "index-ready",
                Some(_) => "index-pending",
                None if patch.get("submittedAt").is_some() => "index-submit",
                None => "index",
            };
            self.record(label);
            self.patches.lock().unwrap().push((id.to_string(), patch));
            Ok(())
        }
        fn remove_entry(&self, _id: &str) -> Result<()> {
            self.record("remove");
            Ok(())
        }
        fn on_rpc<'b, T, F, Fut>(&'b self, f: F) -> BoxFuture<'b, Result<T>>
        where
            T: Send + 'b,
            F: Fn(&'a Fake) -> Fut + Send + Sync + 'b,
            Fut: Future<Output = Result<T>> + Send + 'b,
        {
            Box::pin(f(self))
        }
        fn on_operation<'b, T, F, Fut>(&'b self, f: F) -> BoxFuture<'b, Result<T>>
        where
            T: Send + 'b,
            F: FnOnce(&'a Fake) -> Fut + Send + 'b,
            Fut: Future<Output = Result<T>> + Send + 'b,
        {
            Box::pin(f(self))
        }
    }

    pub fn create_args(choice: Choice) -> CreateArgs {
        CreateArgs {
            choice,
            prompt: "card".into(),
            request: parse_model_request("opus-5.5").unwrap(),
            effort: "extra".into(),
            attachments: Vec::new(),
            name: "card".into(),
            reuse_by_name: false,
            wait: false,
            timeout_ms: 360_000.0,
            reuse_timeout_ms: 240_000.0,
        }
    }

    fn keys(value: &Value) -> Vec<&str> {
        let mut keys: Vec<&str> = value.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        keys
    }

    fn without() -> Choice {
        Choice::Without(None)
    }

    #[tokio::test]
    async fn grounded_create_follows_the_api_sequence() {
        let fake = Fake::default();
        let result = create(&&fake, create_args(Choice::System("brand".into()))).await.unwrap();
        assert_eq!(
            fake.calls(),
            [
                "models",
                "create",
                "index-pending",
                "start",
                "origin",
                "rename",
                "index",
                "bind",
                "baseline",
                "events",
                "index-ready",
                "confirm",
                "permission-mode:cse_test",
                "index-submit",
                "monitor:id"
            ]
        );
        assert_eq!(keys(&result), ["backend", "designSystem", "effort", "model", "name", "pending", "projectId", "sessionId", "submitted", "url"]);
        assert_eq!(result["url"], "https://claude.ai/cowork/cse_test?artifact=id");
        assert_eq!(
            (result["model"].as_str(), result["effort"].as_str(), result["designSystem"].as_str()),
            (Some("claude-opus-5-5"), Some("extra"), Some("Brand"))
        );
        assert_eq!(fake.bodies("create")[0], json!({ "title": "card", "target_type_version": null, "entrypoint": "page_menu" }));
        assert!(fake.requests.lock().unwrap()[1].path.starts_with("/api/frame/types/design-type/create?idempotency_key="));
        assert_eq!(
            fake.bodies("start")[0],
            json!({ "title": "__warming__", "model": "claude-opus-5-5", "effort_level": "xhigh", "started_as_artifact_type_id": "design-type", "timezone": "Asia/Seoul" })
        );
        assert_eq!(fake.bodies("origin")[0], json!({ "add_tags": ["config:origin-artifact:id"] }));
        assert_eq!(fake.bodies("bind")[0], json!({ "client_metadata": { "design_systems": { "ids": ["ds-brand"], "at": 0 } } }));
        let events = fake.bodies("events")[0]["events"].clone();
        assert_eq!(events.as_array().unwrap().len(), 1, "a new session already runs the requested model and effort");
        let user = &events[0]["payload"];
        assert_eq!((user["type"].as_str(), user["session_id"].as_str()), (Some("user"), Some("cse_test")));
        let content = user["message"]["content"].as_array().unwrap();
        assert!(content[0]["text"].as_str().unwrap().contains("new, empty Design artifact at https://claude.ai/code/artifact/id."));
        assert!(content[0]["text"].as_str().unwrap().contains("built with their design system at https://claude.ai/code/artifact/ds-brand"));
        assert!(content[1]["text"].as_str().unwrap().starts_with("card\n\n[게시 지침]"));
        assert_eq!(fake.patches.lock().unwrap()[1].1["designSystemId"], "ds-brand");
    }

    #[tokio::test]
    async fn an_ungrounded_create_binds_nothing_and_records_the_cowork_surface() {
        let fake = Fake { unpublished: true, ..Fake::default() };
        let result = create(&&fake, create_args(without())).await.unwrap();
        assert!(!fake.calls().contains(&"bind".to_string()));
        assert_eq!(result["withoutDesignSystem"], true);
        let patches = fake.patches.lock().unwrap();
        assert_eq!(patches[1].1, json!({ "name": "card", "sessionId": "cse_test", "surface": "cowork", "chatId": null, "designSystemId": null }));
        drop(patches);
        let note = fake.bodies("events")[0]["events"][0]["payload"]["message"]["content"][0]["text"].clone();
        assert!(!note.as_str().unwrap().contains("design system at"));
        let patches = fake.patches.lock().unwrap();
        let pending: Vec<&Value> = patches.iter().filter_map(|(_, patch)| patch.get("pendingCreateAt")).collect();
        assert_eq!(pending, [&json!("1970-01-01T00:00:00.000Z"), &Value::Null]);
        assert_eq!(patches.last().unwrap().1["lastSubmitSignature"], json!(*EMPTY_SIGNATURE));
        assert_eq!(patches.last().unwrap().1["promptCountAtSubmit"], 1);
    }

    #[tokio::test]
    async fn refusals_before_the_artifact_exists_create_nothing() {
        let fake = Fake::default();
        let error = create(&&fake, create_args(Choice::System("Forest".into()))).await.unwrap_err().to_string();
        assert_eq!(error, "Design system \"Forest\" not found. Available: Brand");
        let fake = Fake::default();
        let args = CreateArgs { request: parse_model_request("haiku").unwrap(), ..create_args(without()) };
        assert!(create(&&fake, args).await.unwrap_err().to_string().starts_with("Model \"haiku\" not available"));
        let fake = Fake::default();
        assert!(create(&&fake, CreateArgs { effort: "turbo".into(), ..create_args(without()) }).await.is_err());
        assert!(!fake.calls().iter().any(|call| call == "create" || call == "delete"));
    }

    #[tokio::test]
    async fn attachments_are_uploaded_and_sent_with_the_first_prompt() {
        let fake = Fake::default();
        let args = CreateArgs { attachments: vec![PathBuf::from("dir").join("a.png"), PathBuf::from("dir").join("b.png")], ..create_args(without()) };
        create(&&fake, args).await.unwrap();
        let calls = fake.calls();
        let from = calls.iter().position(|call| call == "upload:a.png").unwrap();
        assert_eq!(calls[from..from + 4], ["upload:a.png", "upload:b.png", "baseline", "events"]);
        let user = &fake.bodies("events")[0]["events"][0]["payload"];
        assert_eq!(user["file_attachments"], json!([{ "file_name": "a.png" }, { "file_name": "b.png" }]));
    }

    #[tokio::test]
    async fn waiting_create_returns_the_settled_turn() {
        let fake = Fake::default();
        let result = create(&&fake, CreateArgs { wait: true, ..create_args(without()) }).await.unwrap();
        assert!(!fake.calls().iter().any(|call| call.starts_with("monitor:")));
        assert_eq!((result["status"].as_str(), result["changed"].as_bool(), result["hasFiles"].as_bool()), (Some("done"), Some(true), Some(true)));
        assert_eq!(result.as_object().unwrap().keys().next_back().map(String::as_str), Some("name"));
    }

    #[tokio::test]
    async fn an_indexed_name_reuses_the_artifact_with_the_requested_grounding() {
        let fake = Fake { by_name: Some("existing".into()), ..Fake::default() };
        let args = CreateArgs { reuse_by_name: true, name: "Card".into(), ..create_args(Choice::System("Brand".into())) };
        let result = create(&&fake, args).await.unwrap();
        assert_eq!(result["projectId"], "existing");
        assert_eq!(result["designSystem"], "Brand");
        assert_eq!((result["reused"].as_bool(), result["name"].as_str()), (Some(true), Some("Card")));
        assert!(fake.calls().contains(&"bind".to_string()));
        assert!(!fake.calls().contains(&"create".to_string()));
    }

    #[tokio::test]
    async fn an_exact_remote_name_is_reused() {
        let fake = Fake { remote: Some("remote".into()), ..Fake::default() };
        let args = CreateArgs { reuse_by_name: true, name: "Card".into(), ..create_args(without()) };
        let result = create(&&fake, args).await.unwrap();
        assert_eq!(result["projectId"], "remote");
        assert_eq!(result["withoutDesignSystem"], true);
    }

    #[tokio::test]
    async fn reuse_sends_the_attachments_with_the_follow_up() {
        let fake = Fake { by_name: Some("existing".into()), ..Fake::default() };
        let args = CreateArgs { reuse_by_name: true, name: "Card".into(), attachments: vec![PathBuf::from("a.png")], ..create_args(without()) };
        let result = create(&&fake, args).await.unwrap();
        assert_eq!((result["projectId"].as_str(), result["reused"].as_bool()), (Some("existing"), Some(true)));
        assert_eq!(fake.bodies("events")[0]["events"][0]["payload"]["file_attachments"], json!([{ "file_name": "a.png" }]));
    }

    #[tokio::test]
    async fn a_pre_send_failure_removes_the_blank_artifact_session_and_index() {
        for step in ["origin", "bind", "upload", "events"] {
            let fake = Fake { fail: vec![(step.into(), format!("{step} failed"))], ..Fake::default() };
            let args = CreateArgs { attachments: vec![PathBuf::from("a.png")], ..create_args(Choice::System("Brand".into())) };
            assert_eq!(create(&&fake, args).await.unwrap_err().to_string(), format!("{step} failed"));
            let calls = fake.calls();
            assert_eq!(calls[calls.len() - 3..], ["delete", "DELETE /v1/code/sessions/cse_test", "remove"], "{step}");
        }
    }

    #[tokio::test]
    async fn a_failed_session_start_deletes_only_the_artifact() {
        let fake = Fake { fail: vec![("start".into(), "no capacity".into())], ..Fake::default() };
        assert_eq!(create(&&fake, create_args(without())).await.unwrap_err().to_string(), "no capacity");
        let calls = fake.calls();
        assert_eq!(calls[calls.len() - 2..], ["delete", "remove"]);
    }

    #[tokio::test]
    async fn a_confirmation_failure_after_send_keeps_the_artifact() {
        let fake = Fake { confirm_error: Some("unconfirmed".into()), ..Fake::default() };
        assert_eq!(create(&&fake, create_args(without())).await.unwrap_err().to_string(), "unconfirmed");
        assert!(!fake.calls().iter().any(|call| call == "delete" || call.starts_with("DELETE ")));
    }

    #[tokio::test]
    async fn rejected_cleanups_are_logged_and_the_original_failure_survives() {
        for (step, call) in [("frame", "delete"), ("session", "DELETE /v1/code/sessions/cse_test")] {
            let fake = Fake { fail: vec![("events".into(), "send failed".into()), (call.into(), format!("{step} denied"))], ..Fake::default() };
            assert_eq!(create(&&fake, create_args(without())).await.unwrap_err().to_string(), "send failed");
            assert_eq!(
                *fake.logs.lock().unwrap(),
                [("create.cleanup_failed".to_string(), json!({ "projectId": "id", "step": step, "error": format!("{step} denied") }))]
            );
            let calls = fake.calls();
            assert_eq!(calls[calls.len() - 3..], ["delete", "DELETE /v1/code/sessions/cse_test", "remove"]);
        }
    }

    fn human() -> Value {
        json!({ "index": 1, "sender": "human", "stop_reason": null, "content": [], "updated_at": "2026-10-10T00:00:00Z" })
    }

    fn assistant(stop: &str) -> Value {
        json!({ "index": 2, "sender": "assistant", "stop_reason": stop, "content": [], "updated_at": "2026-10-10T00:00:00Z" })
    }

    fn chat_entry(workspace: Option<&str>) -> Map<String, Value> {
        let mut entry = json!({ "surface": "chat", "chatId": CHAT, "sessionId": null, "lastSubmitSignature": "old" });
        if let Some(workspace) = workspace {
            entry["workspaceSessionId"] = json!(workspace);
        }
        entry.as_object().unwrap().clone()
    }

    fn iterate_args() -> IterateArgs {
        IterateArgs {
            project_id: ID.into(),
            prompt: "change".into(),
            request: parse_model_request("opus-5.5").unwrap(),
            effort: "extra".into(),
            attachments: Vec::new(),
            design_system: None,
            wait: false,
            timeout_ms: 240_000.0,
        }
    }

    #[tokio::test]
    async fn iterate_uploads_attachments_and_sends_them_with_the_prompt() {
        let fake = Fake::default();
        let args = IterateArgs { attachments: vec![PathBuf::from("dir").join("shot.png"), PathBuf::from("ref.jpg")], ..iterate_args() };
        iterate(&&fake, args).await.unwrap();
        let calls = fake.calls();
        let from = calls.iter().position(|call| call == "upload:shot.png").unwrap();
        assert_eq!(calls[from..from + 4], ["upload:shot.png", "upload:ref.jpg", "baseline", "events"]);
        let events = fake.bodies("events")[0]["events"].clone();
        assert_eq!(events.as_array().unwrap().len(), 1);
        assert_eq!(events[0]["payload"]["file_attachments"], json!([{ "file_name": "shot.png" }, { "file_name": "ref.jpg" }]));
    }

    #[tokio::test]
    async fn a_failed_iterate_upload_sends_nothing() {
        let fake = Fake { fail: vec![("upload".into(), "upload refused".into())], ..Fake::default() };
        let args = IterateArgs { attachments: vec![PathBuf::from("shot.png")], ..iterate_args() };
        assert_eq!(iterate(&&fake, args).await.unwrap_err().to_string(), "upload refused");
        assert!(!fake.calls().contains(&"events".to_string()));
    }

    #[tokio::test]
    async fn cowork_iterate_refuses_a_busy_worker() {
        let busy = Fake { ccr_state: json!({ "worker_status": "running" }), ..Fake::default() };
        assert_eq!(iterate(&&busy, iterate_args()).await.unwrap_err().to_string(), format!("a turn is still running on {ID}; poll design_check first"));
        assert!(!busy.calls().contains(&"events".to_string()));
    }

    #[tokio::test]
    async fn iterate_repeats_the_remembered_design_system_note() {
        let entry = json!({ "designSystemId": "ds-brand" }).as_object().unwrap().clone();
        let fake = Fake { entry: Some(entry), ..Fake::default() };
        iterate(&&fake, iterate_args()).await.unwrap();
        let content = fake.bodies("events")[0]["events"][0]["payload"]["message"]["content"].clone();
        let note = content[0]["text"].as_str().unwrap();
        assert!(note.contains("works on the Design artifact at") && note.contains("design system at https://claude.ai/code/artifact/ds-brand"));
        assert!(!fake.calls().contains(&"bind".to_string()), "a remembered system is not bound again");
        assert_eq!(fake.last_entry()["designSystemId"], "ds-brand");
    }

    #[tokio::test]
    async fn cowork_iterate_posts_only_the_prompt_when_settings_match() {
        let fake = Fake::default();
        let session = format!("cse_{}", ID.replace('-', ""));
        *fake.expected_confirm.lock().unwrap() = Some((session.clone(), 1));
        let result = iterate(&&fake, iterate_args()).await.unwrap();
        assert_eq!(result["sessionId"], session);
        let events = fake.bodies("events")[0]["events"].clone();
        assert_eq!(events.as_array().unwrap().len(), 1);
        let patch = fake.last_patch();
        assert_eq!((patch["sessionId"].as_str(), patch["promptCountAtSubmit"].as_u64()), (Some(session.as_str()), Some(2)));
        assert!(patch.get("surface").is_none());
        assert!(fake.calls().contains(&format!("permission-mode:{session}")));
    }

    #[tokio::test]
    async fn cowork_iterate_switches_model_and_effort_and_binds_the_design_system() {
        let fake = Fake::default();
        let args = IterateArgs { request: parse_model_request("sonnet").unwrap(), effort: "low".into(), design_system: Some("Brand".into()), ..iterate_args() };
        let result = iterate(&&fake, args).await.unwrap();
        assert_eq!(
            (result["model"].as_str(), result["effort"].as_str(), result["designSystem"].as_str()),
            (Some("claude-sonnet-5"), Some("low"), Some("Brand"))
        );
        let calls = fake.calls();
        assert!(calls.iter().position(|call| call == "bind").unwrap() < calls.iter().position(|call| call == "events").unwrap());
        let events = fake.bodies("events")[0]["events"].clone();
        let subtypes: Vec<Value> = events.as_array().unwrap().iter().map(|event| event["payload"]["request"]["subtype"].clone()).collect();
        assert_eq!(subtypes, [json!("set_model"), json!("apply_flag_settings"), Value::Null]);
        assert_eq!(events[0]["payload"]["request"]["model"], "claude-sonnet-5");
        assert_eq!(events[1]["payload"]["request"]["settings"]["effortLevel"], "low");
    }

    #[tokio::test]
    async fn chat_iterate_sends_despite_a_rest_send_refusal() {
        let fake = Fake {
            entry: Some(chat_entry(Some("cse_cached"))),
            serving: json!({ "workspace_session_id": "cse_served", "send_refusal": { "remedy": "reopen", "message": "Reopen it in the new environment." } }),
            ..Fake::default()
        };
        iterate(&&fake, iterate_args()).await.unwrap();
        assert!(fake.calls().contains(&"events".to_string()));
    }

    #[tokio::test]
    async fn chat_iterate_posts_to_the_served_workspace_session() {
        let fake = Fake {
            entry: Some(chat_entry(Some("cse_cached"))),
            serving: json!({ "workspace_session_id": "cse_served", "send_refusal": null }),
            messages: vec![human(), assistant("end_turn")],
            ..Fake::default()
        };
        *fake.expected_confirm.lock().unwrap() = Some(("cse_served".into(), 1));
        let result = iterate(&&fake, iterate_args()).await.unwrap();
        assert_eq!(result["url"], format!("https://claude.ai/chat/{CHAT}?artifact={ID}"));
        assert!(!result.contains_key("sessionId"));
        assert_eq!(fake.requests.lock().unwrap().iter().find(|request| label(request) == "events").unwrap().path, "/v1/code/sessions/cse_served/events");
        let patch = fake.last_patch();
        assert_eq!((patch["surface"].as_str(), patch["chatId"].as_str(), patch["workspaceSessionId"].as_str()), (Some("chat"), Some(CHAT), Some("cse_served")));
        assert_eq!(patch["promptCountAtSubmit"], 2);
        assert!(!fake.calls().contains(&"discover".to_string()));
    }

    #[tokio::test]
    async fn chat_iterate_gates_on_the_session_and_the_last_reply() {
        let busy = Fake {
            entry: Some(chat_entry(Some("cse_cached"))),
            ccr_state: json!({ "worker_status": "running", "status_bucket": "working" }),
            ..Fake::default()
        };
        assert!(iterate(&&busy, iterate_args()).await.unwrap_err().to_string().contains("turn is still running"));
        let fake = Fake { entry: Some(chat_entry(None)), workspace: Some("cse_found".into()), ..Fake::default() };
        iterate(&&fake, iterate_args()).await.unwrap();
        assert!(fake.calls().contains(&"discover".to_string()));
        assert_eq!(fake.last_patch()["workspaceSessionId"], "cse_found");
        let orphan = Fake { entry: Some(chat_entry(None)), ..Fake::default() };
        assert_eq!(iterate(&&orphan, iterate_args()).await.unwrap_err().to_string(), format!("no Cowork session behind chat {CHAT}"));
    }

    #[test]
    fn session_changes_only_differ() {
        let settings = Settings { model: "claude-opus-5-5".into(), effort: "extra".into(), effort_api: "xhigh" };
        assert_eq!(session_changes(&json!({ "config": { "model": "claude-opus-5-5", "effort_level": "xhigh" } }), &settings), (None, None));
        assert_eq!(session_changes(&json!({}), &settings), (Some("claude-opus-5-5"), Some("xhigh")));
    }

    #[test]
    fn shapes_settled_turns() {
        let check = json!({ "status": "generating", "signature": *EMPTY_SIGNATURE, "costUsd": 0.5, "files": [] });
        let settled = Value::Object(settled_fields(&check, "base", 7, true));
        assert_eq!(
            settled,
            json!({ "status": "generating", "released": false, "stable": false, "costUsd": 0.5, "hasFiles": false, "changed": false, "answered": false, "ms": 7, "timedOut": true, "files": [] })
        );
        let done = settled_fields(&json!({ "status": "done", "signature": "base", "files": [{}] }), "base", 1, false);
        assert_eq!((done["changed"].as_bool(), done.contains_key("timedOut"), done.contains_key("costUsd")), (Some(false), false, false));
    }

    #[test]
    fn appends_publish_guidance_unless_disabled() {
        assert_eq!(publish_guidance_for("make it", Some("0")), "make it");
        assert_eq!(publish_guidance_for("make it", None), format!("make it\n\n{PUBLISH_GUIDANCE}"));
        assert!(PUBLISH_GUIDANCE.starts_with("[게시 지침]") && PUBLISH_GUIDANCE.lines().count() == 3);
    }
}
