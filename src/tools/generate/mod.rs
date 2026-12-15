//! The write tools of the artifacts backend: `design_login`, `design_create`, `design_iterate`,
//! `design_edit`, `design_variants` and `design_system_sync`.

mod design_system;
mod ds_package;
mod ds_sync;
mod edit;
mod flow;
mod js;
mod live;
mod model;
pub(crate) mod requests;
mod variants;

use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde_json::{Value, json};

use super::Ctx;
use crate::accounts::{AccountConfig, account_config};
use crate::api::{frame_file_url, login_help};
use crate::artifacts::{get_manifest, resolve_file_path};
use crate::session::{ensure_session, with_rpc_page};
use crate::util::sanitize_name;
use design_system::assert_design_system_choice;
use edit::FileText;
use flow::{CreateArgs, IterateArgs};
use live::Live;
pub(crate) use live::send_request;
use model::{resolve_effort, resolve_optional_model};

const BOOTSTRAP_EMAIL: &str = r#"(async () => {
  const response = await fetch('/api/bootstrap', { credentials: 'include', signal: AbortSignal.timeout(30_000) });
  if (!response.ok) throw new Error(`bootstrap HTTP ${response.status}`);
  return /"email_address":"([^"]+)"/.exec(await response.text())?.[1] ?? null;
})()"#;

/// `design_login`: open a visible Chrome for the account and retry for three minutes until the
/// profile is signed in; reports the signed-in email and organisation. An external browser
/// (`ws`) is only probed once in a background page of its own: no window opens, and a signed-out
/// browser is reported for the user to sign in there.
pub async fn design_login(_args: Value, ctx: Ctx) -> Result<Value> {
    if let AccountConfig::External(external) = account_config(&ctx.account)? {
        let session = ensure_session(&ctx.account, false, false).await?;
        let email = with_rpc_page(&session, |scoped| async move { scoped.page.evaluate(BOOTSTRAP_EMAIL).await }).await?;
        return Ok(json!({
            "loggedIn": true, "email": email, "org": session.org, "account": ctx.account, "backend": "artifacts",
            "external": true, "browser": external.display(),
        }));
    }
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut last = None;
    while Instant::now() < deadline {
        let attempt = async {
            let session = ensure_session(&ctx.account, true, true).await?;
            let email = with_rpc_page(&session, |scoped| async move { scoped.page.evaluate(BOOTSTRAP_EMAIL).await }).await?;
            Ok::<_, anyhow::Error>(json!({ "loggedIn": true, "email": email, "org": session.org, "account": ctx.account, "backend": "artifacts" }))
        };
        match attempt.await {
            Ok(result) => return Ok(result),
            Err(error) => {
                last = Some(error);
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow!(login_help(Some("login did not complete before timeout")))))
}

/// The model argument as the Node server read it: any truthy value, stringified.
fn model_arg(args: &Value) -> Option<String> {
    js::truthy(args.get("model")).then(|| js::string(&args["model"]))
}

fn wait_arg(args: &Value) -> bool {
    args.get("wait") != Some(&Value::Bool(false))
}

/// Attachment paths, resolved and checked before any browser work so a typo never leaves a blank
/// artifact behind.
fn resolve_attachments(value: Option<&Value>) -> Result<Vec<PathBuf>> {
    let items = match value {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => bail!("attachments must be an array of file paths"),
    };
    items
        .iter()
        .map(|item| {
            let text = js::required_text(Some(item), "attachment path")?;
            let file = std::path::absolute(&text).with_context(|| format!("attachment not found: {text}"))?;
            if !file.is_file() {
                bail!("attachment not found: {}", file.display());
            }
            Ok(file)
        })
        .collect()
}

fn create_args(args: &Value) -> Result<CreateArgs> {
    let choice = assert_design_system_choice(args)?;
    let prompt = js::required_text(args.get("prompt"), "prompt")?;
    let request = resolve_optional_model(model_arg(args).as_deref())?;
    let effort = resolve_effort(js::optional_text(args.get("effort")));
    let attachments = resolve_attachments(args.get("attachments"))?;
    let named = js::truthy(args.get("name"));
    let name = sanitize_name(&if named {
        js::string(&args["name"])
    } else {
        js::utf16_prefix(&prompt.split_whitespace().collect::<Vec<_>>().join(" "), 64).to_string()
    });
    Ok(CreateArgs {
        choice,
        prompt,
        request,
        effort,
        attachments,
        name,
        reuse_by_name: named && args.get("fresh") != Some(&Value::Bool(true)),
        wait: wait_arg(args),
        timeout_ms: js::number_or(args.get("timeoutMs"), 360_000.0),
        reuse_timeout_ms: js::number_or(args.get("timeoutMs"), 240_000.0),
    })
}

fn iterate_args(args: &Value) -> Result<IterateArgs> {
    let project_id = js::required_text(args.get("projectId"), "projectId")?;
    let prompt = js::required_text(args.get("prompt"), "prompt")?;
    let request = resolve_optional_model(model_arg(args).as_deref())?;
    Ok(IterateArgs {
        project_id,
        prompt,
        request,
        effort: resolve_effort(js::optional_text(args.get("effort"))),
        attachments: resolve_attachments(args.get("attachments"))?,
        design_system: js::optional_text(args.get("designSystem")),
        wait: wait_arg(args),
        timeout_ms: js::number_or(args.get("timeoutMs"), 240_000.0),
    })
}

/// `design_create`: requires `designSystem` XOR `withoutDesignSystem: true`; reuses a same-named
/// artifact unless `fresh`; `wait: false` returns as soon as the prompt is confirmed.
pub async fn design_create(args: Value, ctx: Ctx) -> Result<Value> {
    let create = create_args(&args)?;
    let env = Live::connect(&ctx.account).await?;
    flow::create(&env, create).await
}

/// `design_iterate`: a follow-up prompt on an idle artifact, with optional attachments.
pub async fn design_iterate(args: Value, ctx: Ctx) -> Result<Value> {
    let iterate = iterate_args(&args)?;
    let env = Live::connect(&ctx.account).await?;
    flow::iterate(&env, iterate).await.map(Value::Object)
}

static TEXT_TYPE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^text/|(?:json|javascript|xml|svg|html|css)$").unwrap());
static TEXT_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\.(?:txt|md|json|js|jsx|ts|tsx|css|html|svg)$").unwrap());

/// Whether a project file is read as text (by content type or extension).
fn is_text_project_file(content_type: &str, path: &str) -> bool {
    TEXT_TYPE.is_match(content_type) || TEXT_PATH.is_match(path)
}

/// Read one published project file the way `design_get` does.
async fn read_project_file(args: &Value, ctx: &Ctx) -> Result<FileText> {
    let project_id = js::required_text(args.get("projectId"), "projectId")?;
    let path = js::required_text(args.get("path"), "path")?;
    let session = ensure_session(&ctx.account, false, false).await?;
    let (project_id, path) = (project_id.as_str(), path.as_str());
    with_rpc_page(&session, |scoped| async move {
        let manifest = get_manifest(&scoped, project_id).await?;
        let file = resolve_file_path(&manifest.files, path)?;
        let file_path = file.get("path").and_then(Value::as_str).unwrap_or_default();
        let content_type = file.get("contentType").and_then(Value::as_str).filter(|kind| !kind.is_empty()).unwrap_or("application/octet-stream");
        let text = is_text_project_file(content_type, file_path);
        let bytes = crate::api::fetch_file_bytes(&frame_file_url(project_id, &manifest.ver, file_path, &manifest.asset_token)).await?;
        Ok(FileText { text: text.then(|| String::from_utf8_lossy(&bytes).into_owned()), version: json!(manifest.ver) })
    })
    .await
}

/// `design_edit`: literal replacements applied through one turn and verified by reading back.
pub async fn design_edit(args: Value, ctx: Ctx) -> Result<Value> {
    edit::edit(&args, || read_project_file(&args, &ctx), |turn| design_iterate(turn, ctx.clone())).await
}

/// `design_variants`: up to four fresh async artifacts (three at a time); poll each with design_check.
pub async fn design_variants(args: Value, ctx: Ctx) -> Result<Value> {
    assert_design_system_choice(&args)?;
    // Variants submit and return pending ids like design_create(wait:false): blocking until every
    // generation finished outlived the MCP client timeout.
    variants::generate_variants(
        &args,
        |mut input: Value| {
            input["wait"] = json!(false);
            design_create(input, ctx.clone())
        },
        variants::VARIANTS_MAX_CONCURRENCY,
    )
    .await
}

/// `design_system_sync`: every failure becomes `{ ok: false, error }` in the result.
pub async fn design_system_sync(args: Value, ctx: Ctx) -> Result<Value> {
    let mut result = ds_sync::initial_result(args.get("dir"), &ctx.account);
    let mut archive = None;
    if let Err(error) = run_system_sync(&args, &ctx, &mut result, &mut archive).await {
        result.insert("ok".into(), json!(false));
        result.insert("error".into(), json!(format!("{error:#}")));
    }
    if let Some(archive) = archive
        && let Err(error) = archive.cleanup()
    {
        result.insert("ok".into(), json!(false));
        result.insert("error".into(), json!(format!("{error:#}")));
    }
    Ok(Value::Object(result))
}

async fn run_system_sync(args: &Value, ctx: &Ctx, result: &mut serde_json::Map<String, Value>, archive: &mut Option<ds_package::Archive>) -> Result<()> {
    ctx.progress("Reading design-system package");
    let package = ds_package::read_package(args.get("dir"), &ctx.account)?;
    result.insert("dir".into(), json!(package.dir.to_string_lossy()));
    result.insert("systemName".into(), json!(package.title));
    let request = resolve_optional_model(model_arg(args).as_deref())?;
    let effort = resolve_effort(js::optional_text(args.get("effort")));
    let timeout_ms = js::number_or(args.get("timeoutMs"), 900_000.0);
    if !timeout_ms.is_finite() || timeout_ms <= 0.0 {
        bail!("timeoutMs must be positive");
    }
    let env = Live::connect(&ctx.account).await?;
    let progress = |line: &str| ctx.progress(line);
    ds_sync::sync(&env, &package, &ds_sync::SyncSettings { request, effort, timeout_ms }, &progress, result, archive).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::generate::design_system::DESIGN_SYSTEM_CHOICE_REQUIRED;

    #[test]
    fn validates_create_arguments_before_any_session() {
        let error = create_args(&json!({ "prompt": "card" })).unwrap_err().to_string();
        assert_eq!(error, DESIGN_SYSTEM_CHOICE_REQUIRED);
        let error = create_args(&json!({ "withoutDesignSystem": true, "prompt": "  " })).unwrap_err().to_string();
        assert_eq!(error, "prompt is required");
        let error = create_args(&json!({ "withoutDesignSystem": true, "prompt": "card", "attachments": "a.png" })).unwrap_err().to_string();
        assert_eq!(error, "attachments must be an array of file paths");
        let missing = std::env::temp_dir().join("claude-design-missing").join("shot.png");
        let error = create_args(&json!({ "withoutDesignSystem": true, "prompt": "card", "attachments": [missing.to_string_lossy()] })).unwrap_err().to_string();
        assert_eq!(error, format!("attachment not found: {}", missing.display()));
    }

    #[test]
    fn derives_names_defaults_and_reuse() {
        let long = format!("A  pricing\n\ncard {}", "x".repeat(80));
        let args = create_args(&json!({ "withoutDesignSystem": true, "prompt": long })).unwrap();
        assert_eq!(args.name.chars().count(), 64);
        assert!(args.name.starts_with("A pricing card x"));
        assert!(!args.reuse_by_name && args.wait);
        assert_eq!((args.effort.as_str(), args.request.slug(), args.timeout_ms, args.reuse_timeout_ms), ("extra", "opus-5.5".into(), 360_000.0, 240_000.0));
        let named =
            create_args(&json!({ "withoutDesignSystem": true, "prompt": "p", "name": "a/b", "wait": false, "effort": "xhigh", "model": "sonnet" })).unwrap();
        assert_eq!((named.name.as_str(), named.reuse_by_name, named.wait, named.effort.as_str()), ("ab", true, false, "xhigh"));
        assert!(!create_args(&json!({ "withoutDesignSystem": true, "prompt": "p", "name": "a", "fresh": true })).unwrap().reuse_by_name);
    }

    #[test]
    fn resolves_existing_attachments() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.png");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(resolve_attachments(Some(&json!([format!(" {} ", file.display())]))).unwrap(), [file]);
        assert!(resolve_attachments(Some(&json!([dir.path().to_string_lossy()]))).unwrap_err().to_string().starts_with("attachment not found: "));
        assert_eq!(resolve_attachments(Some(&json!([" "]))).unwrap_err().to_string(), "attachment path is required");
    }

    #[test]
    fn validates_iterate_arguments() {
        assert_eq!(iterate_args(&json!({ "prompt": "p" })).unwrap_err().to_string(), "projectId is required");
        let args = iterate_args(&json!({ "projectId": " p ", "prompt": "q", "designSystem": "Brand", "timeoutMs": 1000 })).unwrap();
        assert_eq!((args.project_id.as_str(), args.design_system.as_deref(), args.timeout_ms), ("p", Some("Brand"), 1000.0));
        assert_eq!(iterate_args(&json!({ "projectId": "p", "prompt": "q", "designSystem": null })).unwrap().design_system, None);
        let missing = std::env::temp_dir().join("claude-design-mcp-missing-attachment.png");
        let error = iterate_args(&json!({ "projectId": "p", "prompt": "q", "attachments": [missing.to_string_lossy()] })).unwrap_err().to_string();
        assert_eq!(error, format!("attachment not found: {}", missing.display()));
    }

    #[test]
    fn classifies_text_project_files() {
        assert!(is_text_project_file("text/html; charset=utf-8", "a.bin"));
        assert!(is_text_project_file("application/json", "a"));
        assert!(is_text_project_file("application/octet-stream", "Card.TSX"));
        assert!(!is_text_project_file("image/png", "logo.png"));
    }

    #[tokio::test]
    async fn sync_failures_become_the_result_contract() {
        let result = design_system_sync(json!({ "dir": "" }), Ctx { account: "main".into(), progress: None }).await.unwrap();
        assert_eq!((result["ok"].as_bool(), result["error"].as_str(), result["dir"].as_str()), (Some(false), Some("dir is required"), Some("")));
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("package.json"), r#"{ "name": "Acme" }"#).unwrap();
        std::fs::write(dir.path().join("styles.css"), "").unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let ctx = Ctx { account: "main".into(), progress: Some(sender) };
        let result = design_system_sync(json!({ "dir": dir.path().to_string_lossy(), "timeoutMs": 0 }), ctx).await.unwrap();
        assert_eq!((result["error"].as_str(), result["systemName"].as_str()), (Some("timeoutMs must be positive"), Some("Acme Design System")));
        assert_eq!(receiver.recv().await.as_deref(), Some("Reading design-system package"));
    }
}
