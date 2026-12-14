//! The claude.ai requests behind the write tools, as pure builders (see `docs/unofficial-api.md`):
//! creating an artifact from a type, starting and updating a Cowork session, and the `/events`
//! batches that carry a prompt with its model and effort.

use serde_json::{Value, json};

use crate::api::encode;
use crate::artifacts::conversation::ccr_session_path;

/// Which request helper (and so which headers) a call uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Api {
    /// `/api/frame/...` with `x-frame-*` headers and `?org=`.
    Frame,
    /// `/v1/code/...` with the CCR beta headers and `x-organization-uuid`.
    Ccr,
    /// Plain credentialed `/api/...` calls.
    Plain,
}

/// One request: helper, method, path and JSON body.
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub api: Api,
    pub method: &'static str,
    pub path: String,
    pub body: Option<Value>,
}

impl Request {
    fn new(api: Api, method: &'static str, path: String, body: Option<Value>) -> Self {
        Request { api, method, path, body }
    }
}

/// Entrypoint the web app sends when a Design is created from the new-artifact menu.
pub const DESIGN_ENTRYPOINT: &str = "page_menu";
/// Entrypoint the web app sends when a Design System is created from the picker.
pub const DESIGN_SYSTEM_ENTRYPOINT: &str = "design_system_picker";
/// Title of a pre-warmed session until it is renamed (`warmRemoteCoworkSession`).
pub const WARMING_TITLE: &str = "__warming__";

/// `POST /api/frame/types/<type>/create`: a new, empty artifact of `type_slug`; answers `{ slug }`.
pub fn create_artifact(type_slug: &str, title: &str, entrypoint: &str, idempotency_key: &str) -> Request {
    Request::new(
        Api::Frame,
        "POST",
        format!("/api/frame/types/{}/create?idempotency_key={}", encode(type_slug), encode(idempotency_key)),
        Some(json!({ "title": title, "target_type_version": null, "entrypoint": entrypoint })),
    )
}

/// `DELETE /api/frame/<id>`.
pub fn delete_artifact(project_id: &str) -> Request {
    Request::new(Api::Frame, "DELETE", format!("/api/frame/{}", encode(project_id)), None)
}

/// `DELETE /v1/code/sessions/<cse>`.
pub fn delete_session(session_id: &str) -> Request {
    Request::new(Api::Ccr, "DELETE", ccr_session_path(session_id), None)
}

/// Settings of a new Cowork session.
pub struct SessionStart<'a> {
    pub model: &'a str,
    pub effort: &'a str,
    pub type_slug: &'a str,
    pub timezone: &'a str,
}

/// `POST /api/organizations/<org>/cowork/sessions` without a message: a warm session that takes
/// its first prompt through `/events` once the artifact and Design System are bound to it.
pub fn start_session(org: &str, start: &SessionStart) -> Request {
    let mut body = json!({ "title": WARMING_TITLE, "model": start.model, "effort_level": start.effort, "started_as_artifact_type_id": start.type_slug });
    if !start.timezone.is_empty() {
        body["timezone"] = json!(start.timezone);
    }
    Request::new(Api::Plain, "POST", format!("/api/organizations/{}/cowork/sessions", encode(org)), Some(body))
}

/// `GET /v1/code/sessions/<cse>`: worker status and the session's model and effort.
pub fn session_state(session_id: &str) -> Request {
    Request::new(Api::Ccr, "GET", ccr_session_path(session_id), None)
}

/// `PUT /v1/code/sessions/<cse>` with a partial update.
fn update_session(session_id: &str, body: Value) -> Request {
    Request::new(Api::Ccr, "PUT", ccr_session_path(session_id), Some(body))
}

/// Tag a session with the artifact it works on (`recordRemoteCoworkOriginArtifact`).
pub fn record_origin(session_id: &str, project_id: &str) -> Request {
    update_session(session_id, json!({ "add_tags": [format!("config:origin-artifact:{}", project_id.to_lowercase())] }))
}

/// Rename a session.
pub fn rename_session(session_id: &str, title: &str) -> Request {
    update_session(session_id, json!({ "title": title }))
}

/// Keep Design Systems with the session (`client_metadata.design_systems`); no ids clears them.
pub fn bind_design_systems(session_id: &str, ids: &[String], at: i64) -> Request {
    update_session(session_id, json!({ "client_metadata": { "design_systems": { "ids": ids, "at": at } } }))
}

/// `GET /api/organizations/<org>/chat_conversations/<chat>/serving`.
pub fn chat_serving(org: &str, chat_id: &str) -> Request {
    Request::new(Api::Plain, "GET", format!("/api/organizations/{}/chat_conversations/{}/serving", encode(org), encode(chat_id)), None)
}

/// The account bootstrap whose `claude_ai_available_models` lists the model ids.
pub fn available_models(org: &str) -> Request {
    Request::new(
        Api::Plain,
        "GET",
        format!("/edge-api/bootstrap/{}/app_start?statsig_hashing_algorithm=djb2&growthbook_format=sdk&include_system_prompts=false", encode(org)),
        None,
    )
}

/// Where Cowork attachments are uploaded (multipart field `file`).
pub fn attachments_path(org: &str) -> String {
    format!("/api/organizations/{}/cowork/attachments", encode(org))
}

/// `POST /v1/code/sessions/<cse>/events` with `events` in order.
pub fn post_events(session_id: &str, events: Vec<Value>) -> Request {
    Request::new(Api::Ccr, "POST", format!("{}/events", ccr_session_path(session_id)), Some(json!({ "events": events })))
}

fn control(request_id: String, request: Value) -> Value {
    json!({ "payload": { "type": "control_request", "request_id": request_id, "request": request } })
}

/// A prompt and the session changes that go with it.
pub struct Prompt<'a> {
    pub session_id: &'a str,
    pub text: &'a str,
    /// Uploaded attachments (`cowork/attachments` responses), sent as `file_attachments`.
    pub attachments: &'a [Value],
    /// `Some` only when the session runs a different model.
    pub set_model: Option<&'a str>,
    /// `Some` (API value) only when the session runs a different effort.
    pub set_effort: Option<&'a str>,
}

/// The `/events` batch the web app sends for a prompt: `set_model`, then
/// `apply_flag_settings {effortLevel}`, then the `user` message. `id` makes each request id unique.
pub fn prompt_events(prompt: &Prompt, mut id: impl FnMut() -> String) -> Vec<Value> {
    let mut events = Vec::new();
    if let Some(model) = prompt.set_model {
        events.push(control(format!("set-model-{}", id()), json!({ "subtype": "set_model", "model": model })));
    }
    if let Some(effort) = prompt.set_effort {
        events.push(control(format!("set-effort-{}", id()), json!({ "subtype": "apply_flag_settings", "settings": { "effortLevel": effort } })));
    }
    let mut user = json!({
        "type": "user",
        "uuid": id(),
        "session_id": prompt.session_id,
        "parent_tool_use_id": null,
        "message": { "role": "user", "content": prompt.text },
    });
    if !prompt.attachments.is_empty() {
        user["file_attachments"] = json!(prompt.attachments);
    }
    events.push(json!({ "payload": user }));
    events
}

/// The refusal `GET …/serving` reports for a chat that cannot take a prompt, as an error message.
pub fn send_refusal(serving: &Value) -> Option<String> {
    let refusal = serving.get("send_refusal").filter(|refusal| refusal.is_object())?;
    let text = |key: &str| refusal.get(key).and_then(Value::as_str).filter(|text| !text.is_empty());
    let mut message = format!("this chat cannot take new prompts: {}", text("message").unwrap_or("claude.ai refused the send"));
    if let Some(remedy) = text("remedy") {
        message.push_str(&format!(" (remedy: {remedy}; open the chat in claude.ai, or start a new design with design_create)"));
    }
    Some(message)
}

/// The model ids of a bootstrap response.
pub fn model_ids(bootstrap: &Value) -> Vec<String> {
    bootstrap
        .pointer("/claude_ai_available_models/models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|model| model.get("model_id").and_then(Value::as_str).map(str::to_string))
        .collect()
}

/// The session id of a `cowork/sessions` response.
pub fn started_session_id(response: &Value) -> Option<String> {
    response.pointer("/session/id").and_then(Value::as_str).filter(|id| !id.is_empty()).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counter() -> impl FnMut() -> String {
        let mut next = 0;
        move || {
            next += 1;
            format!("u{next}")
        }
    }

    #[test]
    fn builds_artifact_and_session_requests() {
        let create = create_artifact("type 1", "My card", DESIGN_ENTRYPOINT, "k");
        assert_eq!((create.api, create.method, create.path.as_str()), (Api::Frame, "POST", "/api/frame/types/type%201/create?idempotency_key=k"));
        assert_eq!(create.body, Some(json!({ "title": "My card", "target_type_version": null, "entrypoint": "page_menu" })));
        let start = start_session("org", &SessionStart { model: "claude-opus-5-5", effort: "xhigh", type_slug: "t", timezone: "Asia/Seoul" });
        assert_eq!((start.api, start.method, start.path.as_str()), (Api::Plain, "POST", "/api/organizations/org/cowork/sessions"));
        assert_eq!(
            start.body,
            Some(
                json!({ "title": "__warming__", "model": "claude-opus-5-5", "effort_level": "xhigh", "started_as_artifact_type_id": "t", "timezone": "Asia/Seoul" })
            )
        );
        let origin = record_origin("cse_1", "ABC");
        assert_eq!((origin.api, origin.method, origin.path.as_str()), (Api::Ccr, "PUT", "/v1/code/sessions/cse_1"));
        assert_eq!(origin.body, Some(json!({ "add_tags": ["config:origin-artifact:abc"] })));
        assert_eq!(rename_session("cse_1", "Card").body, Some(json!({ "title": "Card" })));
        assert_eq!(delete_artifact("a").path, "/api/frame/a");
        assert_eq!((delete_session("cse_1").method, delete_session("cse_1").api), ("DELETE", Api::Ccr));
        assert_eq!(attachments_path("o"), "/api/organizations/o/cowork/attachments");
        assert_eq!(chat_serving("o", "c").path, "/api/organizations/o/chat_conversations/c/serving");
    }

    #[test]
    fn binds_design_systems_in_client_metadata() {
        let bind = bind_design_systems("cse_1", &["ds".to_string()], 42);
        assert_eq!((bind.method, bind.path.as_str()), ("PUT", "/v1/code/sessions/cse_1"));
        assert_eq!(bind.body, Some(json!({ "client_metadata": { "design_systems": { "ids": ["ds"], "at": 42 } } })));
    }

    #[test]
    fn orders_prompt_events_like_the_web_app() {
        let prompt = Prompt {
            session_id: "cse_1",
            text: "hi",
            attachments: &[json!({ "file_uuid": "f" })],
            set_model: Some("claude-sonnet-5"),
            set_effort: Some("low"),
        };
        let events = prompt_events(&prompt, counter());
        assert_eq!(
            events,
            [
                json!({ "payload": { "type": "control_request", "request_id": "set-model-u1", "request": { "subtype": "set_model", "model": "claude-sonnet-5" } } }),
                json!({ "payload": { "type": "control_request", "request_id": "set-effort-u2", "request": { "subtype": "apply_flag_settings", "settings": { "effortLevel": "low" } } } }),
                json!({ "payload": { "type": "user", "uuid": "u3", "session_id": "cse_1", "parent_tool_use_id": null,
                    "message": { "role": "user", "content": "hi" }, "file_attachments": [{ "file_uuid": "f" }] } }),
            ]
        );
        let bare = prompt_events(&Prompt { session_id: "cse_1", text: "hi", attachments: &[], set_model: None, set_effort: None }, counter());
        assert_eq!(bare.len(), 1);
        assert!(bare[0]["payload"].get("file_attachments").is_none());
        let request = post_events("cse_1", bare);
        assert_eq!((request.method, request.path.as_str()), ("POST", "/v1/code/sessions/cse_1/events"));
        assert_eq!(request.body.unwrap()["events"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn reads_send_refusals_models_and_sessions() {
        assert_eq!(send_refusal(&json!({ "send_refusal": null })), None);
        let refused = send_refusal(&json!({ "send_refusal": { "remedy": "reopen", "message": "Reopen it there." } })).unwrap();
        assert_eq!(
            refused,
            "this chat cannot take new prompts: Reopen it there. (remedy: reopen; open the chat in claude.ai, or start a new design with design_create)"
        );
        assert_eq!(model_ids(&json!({ "claude_ai_available_models": { "models": [{ "model_id": "claude-opus-5-5" }, {}] } })), ["claude-opus-5-5"]);
        assert_eq!(started_session_id(&json!({ "session": { "id": "cse_9" } })).as_deref(), Some("cse_9"));
        assert_eq!(started_session_id(&json!({})), None);
    }
}
