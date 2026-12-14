//! `design_system_sync`: publish a design-system package into its Design System artifact through a
//! Cowork turn (the zipped package uploaded as an attachment, the sync prompt posted as an
//! `/events` batch) and verify every file by SHA-256, with at most one corrective turn. An already
//! matching artifact is skipped without a turn. Port of `artifacts/ds-sync.mjs`.

use std::path::Path;

use anyhow::{Result, bail};
use serde_json::{Map, Value, json};

use super::ds_package::{Archive, Package, PromptInput, Verified, build_sync_prompt, index_needs_fix, verbatim_files, verify_sync, zip_package};
use super::flow::{Env, Ops, Settings, clean_up_blank, create_artifact, open_session, resolve_settings, send_prompt, session_changes, upload_attachments};
use super::js;
use super::model::ModelRequest;
use super::requests::{self, ArtifactNote, DESIGN_SYSTEM_ENTRYPOINT, Prompt};
use crate::api::frame_file_url;
use crate::artifacts::conversation::EMPTY_SIGNATURE;
use crate::artifacts::{DesignLocation, Manifest, artifact_signature, artifact_url};
use crate::util::to_iso;

/// Model, effort and turn timeout of one sync.
pub struct SyncSettings {
    pub request: ModelRequest,
    pub effort: String,
    pub timeout_ms: f64,
}

/// The result every sync returns, failed or not, before anything ran.
pub fn initial_result(dir: Option<&Value>, account: &str) -> Map<String, Value> {
    let mut result = Map::new();
    result.insert("ok".into(), json!(false));
    result.insert("dir".into(), dir.cloned().unwrap_or(Value::Null));
    result.insert("backend".into(), json!("artifacts"));
    result.insert("account".into(), json!(account));
    result.insert("skipped".into(), json!(false));
    for key in ["systemName", "artifactId", "projectId", "sessionId", "url"] {
        result.insert(key.into(), Value::Null);
    }
    result.insert("created".into(), json!(false));
    result.insert("verified".into(), Verified::default().to_json());
    result
}

fn set(result: &mut Map<String, Value>, key: &str, value: Value) {
    result.insert(key.into(), value);
}

async fn read_json<O: Ops>(ops: &O, project_id: &str, manifest: &Manifest, path: &str) -> Result<Value> {
    let bytes = ops.fetch_file(&frame_file_url(project_id, &manifest.ver, path, &manifest.asset_token)).await?;
    Ok(serde_json::from_str(&String::from_utf8_lossy(&bytes)).unwrap_or(Value::Null))
}

/// Read the published manifest and verify it against the package.
async fn verify_published<O: Ops>(ops: &O, project_id: &str, package: &Package, title: &str) -> Result<(Manifest, Verified)> {
    let manifest = ops.get_manifest(project_id).await?;
    let files: Vec<Value> =
        manifest.files.iter().filter(|file| file.get("path").and_then(Value::as_str).is_some_and(|path| path.starts_with("project/"))).cloned().collect();
    let mut index = Value::Null;
    let (slot, published) = (&mut index, &manifest);
    let mut verified = verify_sync(
        &files,
        package,
        title,
        move || async move {
            *slot = read_json(ops, project_id, published, "project/design-system.json").await?;
            Ok(slot.get("title").cloned().unwrap_or(Value::Null))
        },
        || read_json(ops, project_id, published, "project/tokens.json"),
    )
    .await?;
    const INDEX: &str = "project/design-system.json";
    if js::truthy(Some(&index)) && index_needs_fix(&index, package) && !verified.mismatched.iter().any(|path| path == INDEX) {
        verified.mismatched.push(INDEX.into());
    }
    Ok((manifest, verified))
}

/// Find (or create) the Design System artifact, skip it when it already matches, otherwise attach
/// the zipped package, submit the sync turn and verify, with at most one corrective turn.
/// `result` is updated as the sync progresses, so a failure still reports how far it got; the
/// archive is left in `archive` for the caller to clean up.
pub(crate) async fn sync<E: Env>(
    env: &E,
    package: &Package,
    settings: &SyncSettings,
    progress: &(impl Fn(&str) + Sync),
    result: &mut Map<String, Value>,
    archive: &mut Option<Archive>,
) -> Result<()> {
    progress("Resolving Design System artifact");
    let systems = env.on_rpc(|ops| async move { ops.design_systems().await }).await?;
    let mut target = package.artifact_id.as_ref().and_then(|pin| systems.iter().find(|(id, _)| id == pin));
    if target.is_none() {
        let matches: Vec<&(String, String)> = systems.iter().filter(|(_, name)| *name == package.title).collect();
        if matches.len() > 1 {
            bail!("ambiguous Design System title: {}", package.title);
        }
        target = matches.first().copied();
    }
    let title = target.map_or(package.title.as_str(), |(_, name)| name.as_str());
    set(result, "systemName", json!(title));
    set(result, "created", json!(target.is_none()));
    let target_id = target.map(|(id, _)| id.as_str());
    set(result, "artifactId", json!(target_id));
    set(result, "projectId", json!(target_id));
    if let Some(id) = target_id {
        let (_, verified) = env.on_rpc(|ops| async move { verify_published(&ops, id, package, title).await }).await?;
        if verified.mismatched.is_empty() {
            let entry = env.entry(id);
            env.update_entry(id, json!({ "name": title }))?;
            let entry_str = |field: &str| entry.as_ref().and_then(|entry| entry.get(field)).and_then(Value::as_str).filter(|text| !text.is_empty());
            set(result, "ok", json!(true));
            set(result, "skipped", json!(true));
            set(result, "created", json!(false));
            set(result, "verified", verified.to_json());
            set(result, "url", json!(artifact_url(id, None, entry_str("chatId"))));
            if entry_str("surface") == Some("chat") {
                result.shift_remove("sessionId");
            }
            return Ok(());
        }
    }
    let archive_path = archive.insert(zip_package(package)?).path.clone();
    env.on_operation(|ops| async move {
        let ops = &ops;
        let mut opened = None;
        let mut sent = false;
        let outcome = run_turns(env, ops, package, settings, progress, result, title, target_id, &archive_path, &mut opened, &mut sent).await;
        // Only a Design System this sync created is removed, and only while no prompt reached it.
        if outcome.is_err() && target_id.is_none() && !sent {
            clean_up_blank(env, ops, opened).await;
        }
        outcome
    })
    .await
}

/// The Cowork session of an existing Design System (index, listing, instances) with its state, or
/// a new session bound to it.
async fn system_session<E: Env>(env: &E, ops: &E::Ops, location: &mut DesignLocation, title: &str, settings: &Settings, type_slug: &str) -> Result<Value> {
    let known =
        env.entry(&location.project_id).and_then(|entry| entry.get("sessionId").and_then(Value::as_str).filter(|id| !id.is_empty()).map(str::to_string));
    let known = match known {
        Some(session_id) => Some(session_id),
        None => ops.resolve_session_id(&location.project_id).await?,
    };
    if let Some(session_id) = known {
        location.session_id = Some(session_id.clone());
        return ops.call(requests::session_state(&session_id)).await;
    }
    open_session(ops, location, type_slug, title, settings).await?;
    Ok(Value::Null)
}

#[allow(clippy::too_many_arguments)]
async fn run_turns<E: Env>(
    env: &E,
    ops: &E::Ops,
    package: &Package,
    settings: &SyncSettings,
    progress: &impl Fn(&str),
    result: &mut Map<String, Value>,
    title: &str,
    target_id: Option<&str>,
    archive_path: &Path,
    opened_slot: &mut Option<DesignLocation>,
    sent: &mut bool,
) -> Result<()> {
    let resolved = resolve_settings(ops, &settings.request, &settings.effort).await?;
    let slugs = ops.type_slugs().await;
    progress(if target_id.is_some() { "Opening Design System session" } else { "Creating Design System artifact" });
    let project_id = match target_id {
        Some(id) => id.to_string(),
        None => create_artifact(ops, &slugs.design_system, title, DESIGN_SYSTEM_ENTRYPOINT).await?,
    };
    let location = opened_slot.insert(DesignLocation { surface: "cowork", session_id: None, chat_id: None, project_id: project_id.clone() });
    // A new session already runs the requested model and effort; an existing one may need switching.
    let state = match target_id {
        Some(_) => system_session(env, ops, location, title, &resolved, &slugs.design_system).await?,
        None => {
            open_session(ops, location, &slugs.design_system, title, &resolved).await?;
            json!({ "config": { "model": resolved.model, "effort_level": resolved.effort_api } })
        }
    };
    let session_id = location.session_id.clone().unwrap_or_default();
    set(result, "artifactId", json!(project_id));
    set(result, "projectId", json!(project_id));
    set(result, "sessionId", json!(session_id));
    set(result, "url", json!(artifact_url(&project_id, Some(&session_id), None)));
    progress("Attaching design-system package");
    let attachments = upload_attachments(ops, &[archive_path.to_path_buf()]).await?;
    let mut baseline = match target_id {
        Some(_) => artifact_signature(&ops.get_manifest(&project_id).await?.files),
        None => EMPTY_SIGNATURE.clone(),
    };
    let verbatim = verbatim_files(package);
    let mut prompt = build_sync_prompt(&PromptInput::for_package(package, title, target_id.is_none(), &verbatim));
    let (mut set_model, mut set_effort) = session_changes(&state, &resolved);
    for attempt in 0..2 {
        let before = ops.real_prompt_count(&session_id).await?;
        progress(if attempt == 0 { "Submitting design-system sync turn" } else { "Submitting one corrective sync turn" });
        // The package travels with the first prompt; the corrective turn refers to the same upload.
        let files: &[Value] = if attempt == 0 { &attachments } else { &[] };
        let note = if target_id.is_none() && attempt == 0 { ArtifactNote::New } else { ArtifactNote::Existing };
        let context = requests::artifact_context(&project_id, "Design System", note);
        send_prompt(ops, &Prompt { session_id: &session_id, text: &prompt, context: Some(&context), attachments: files, set_model, set_effort }).await?;
        (set_model, set_effort) = (None, None);
        *sent = true;
        ops.confirm_submitted(&session_id, before).await?;
        let patch = json!({
            "name": title, "sessionId": session_id, "surface": "cowork", "chatId": null, "lastSubmitSignature": baseline,
            "submittedAt": to_iso(&json!(env.now())), "promptCountAtSubmit": before + 1,
        });
        env.update_entry(&project_id, patch)?;
        let settled = ops.wait_for_turn(&project_id, &baseline, settings.timeout_ms).await?;
        let status = settled.get("status").cloned().unwrap_or(Value::Null);
        set(result, "status", status.clone());
        if let Some(cost) = settled.get("costUsd").and_then(Value::as_f64) {
            let total = result.get("costUsd").and_then(Value::as_f64).unwrap_or(0.0) + cost;
            set(result, "costUsd", json!(total));
        }
        if status.as_str() != Some("done") {
            set(result, "error", json!(format!("Design System sync did not finish: {}", js::string(&status))));
            return Ok(());
        }
        progress("Verifying published design-system files");
        let (manifest, verified) = verify_published(ops, &project_id, package, title).await?;
        set(result, "verified", verified.to_json());
        if verified.mismatched.is_empty() {
            set(result, "ok", json!(true));
            return Ok(());
        }
        baseline = artifact_signature(&manifest.files);
        let list: Vec<String> = verified.mismatched.iter().map(|path| format!("- {path}")).collect();
        prompt = format!(
            "Correct the previous sync. Verification failed for these paths:\n{}\n{}",
            list.join("\n"),
            build_sync_prompt(&PromptInput::for_package(package, title, false, &verbatim))
        );
    }
    let mismatched: Vec<String> = result["verified"]["mismatched"].as_array().into_iter().flatten().map(js::string).collect();
    set(result, "error", json!(format!("Design System verification failed: {}", mismatched.join(", "))));
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::tools::generate::ds_package::read_package;
    use crate::tools::generate::flow::tests::Fake;
    use crate::tools::generate::model::parse_model_request;

    fn package() -> (tempfile::TempDir, Package) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("package.json"), r#"{ "name": "Acme" }"#).unwrap();
        std::fs::write(dir.path().join("styles.css"), "body{}").unwrap();
        let package = read_package(Some(&json!(dir.path().to_string_lossy())), "main").unwrap();
        (dir, package)
    }

    #[test]
    fn starts_from_the_failure_shape() {
        let result = Value::Object(initial_result(Some(&json!("~/ds")), "sub"));
        assert_eq!(
            result,
            json!({ "ok": false, "dir": "~/ds", "backend": "artifacts", "account": "sub", "skipped": false, "systemName": null, "artifactId": null,
                "projectId": null, "sessionId": null, "url": null, "created": false, "verified": { "files": 0, "mismatched": [] } })
        );
        let keys: Vec<&String> = result.as_object().unwrap().keys().collect();
        assert_eq!(keys[0], "ok");
    }

    const SYSTEM: &str = "123e4567-e89b-42d3-a456-426614174000";

    fn settings() -> SyncSettings {
        SyncSettings { request: parse_model_request("opus-5.5").unwrap(), effort: "extra".into(), timeout_ms: 900_000.0 }
    }

    fn published(package: &Package) -> Vec<Value> {
        vec![
            json!({ "path": "project/styles.css", "sha256": package.files.iter().find(|file| file.path == "styles.css").unwrap().sha256 }),
            json!({ "path": "project/README.md", "sha256": "r" }),
            json!({ "path": "project/design-system.json", "sha256": "i" }),
        ]
    }

    async fn run(fake: &Fake, package: &Package) -> (Map<String, Value>, Result<()>, Option<Archive>, Vec<String>) {
        let mut result = initial_result(Some(&json!("dir")), "main");
        let mut archive = None;
        let lines = Mutex::new(Vec::new());
        let progress = |line: &str| lines.lock().unwrap().push(line.to_string());
        let outcome = sync(&fake, package, &settings(), &progress, &mut result, &mut archive).await;
        (result, outcome, archive, lines.into_inner().unwrap())
    }

    #[tokio::test]
    async fn a_matching_system_is_skipped_without_a_turn() {
        let (_dir, package) = package();
        let fake = Fake {
            systems: vec![(SYSTEM.into(), "Acme Design System".into())],
            published: published(&package),
            index: json!({ "title": "Acme Design System" }),
            ..Fake::default()
        };
        let (result, outcome, archive, _) = run(&fake, &package).await;
        outcome.unwrap();
        assert!(archive.is_none());
        assert_eq!((result["ok"].as_bool(), result["skipped"].as_bool(), result["created"].as_bool()), (Some(true), Some(true), Some(false)));
        assert_eq!(result["verified"], json!({ "files": 1, "mismatched": [] }));
        assert_eq!(result["url"], format!("https://claude.ai/code/artifact/{SYSTEM}"));
        assert_eq!(fake.patches.lock().unwrap()[0].1, json!({ "name": "Acme Design System" }));
        assert!(!fake.calls().iter().any(|call| call == "events"));
    }

    #[tokio::test]
    async fn a_new_system_gets_one_corrective_turn_and_reports_the_remaining_mismatch() {
        let (_dir, package) = package();
        let fake =
            Fake { slug: SYSTEM.into(), session: "cse_ds".into(), published: published(&package), index: json!({ "title": "Wrong" }), ..Fake::default() };
        let (result, outcome, archive, progress) = run(&fake, &package).await;
        outcome.unwrap();
        archive.unwrap().cleanup().unwrap();
        let calls = fake.calls();
        let at = |call: &str| calls.iter().position(|recorded| recorded == call).unwrap();
        assert!(at("create") < at("start") && at("start") < at("origin") && at("upload:design-system-package.zip") < at("events"));
        assert_eq!(fake.bodies("create")[0]["entrypoint"], "design_system_picker");
        assert_eq!(fake.bodies("start")[0]["started_as_artifact_type_id"], "ds-type");
        let batches = fake.bodies("events");
        assert_eq!(batches.len(), 2);
        let first = &batches[0]["events"];
        assert_eq!(first.as_array().unwrap().len(), 1, "a new session needs no model or effort switch");
        assert_eq!(first[0]["payload"]["file_attachments"], json!([{ "file_name": "design-system-package.zip" }]));
        let correction = &batches[1]["events"][0]["payload"];
        assert!(correction["message"]["content"][1]["text"].as_str().unwrap().starts_with("Correct the previous sync."));
        assert!(first[0]["payload"]["message"]["content"][0]["text"].as_str().unwrap().contains("new, empty Design System artifact"));
        assert!(correction.get("file_attachments").is_none());
        assert_eq!(result["ok"], false);
        assert_eq!(result["created"], true);
        assert_eq!((result["projectId"].as_str(), result["sessionId"].as_str()), (Some(SYSTEM), Some("cse_ds")));
        assert_eq!(result["costUsd"], 0.5);
        assert_eq!(result["error"], "Design System verification failed: project/design-system.json");
        assert_eq!(fake.last_entry()["surface"], "cowork");
        assert_eq!(
            progress,
            [
                "Resolving Design System artifact",
                "Creating Design System artifact",
                "Attaching design-system package",
                "Submitting design-system sync turn",
                "Verifying published design-system files",
                "Submitting one corrective sync turn",
                "Verifying published design-system files",
            ]
        );
    }

    #[tokio::test]
    async fn an_existing_system_reuses_its_session_and_switches_settings() {
        let (_dir, package) = package();
        let fake = Fake {
            systems: vec![(SYSTEM.into(), "Acme Design System".into())],
            published: published(&package),
            index: json!({ "title": "Acme Design System", "editing": true }),
            ccr_state: json!({ "worker_status": "idle", "config": { "model": "claude-sonnet-5", "effort_level": "low" } }),
            ..Fake::default()
        };
        let (result, outcome, archive, _) = run(&fake, &package).await;
        outcome.unwrap();
        archive.unwrap().cleanup().unwrap();
        assert!(!fake.calls().iter().any(|call| call == "create" || call == "start"));
        let session = format!("cse_{}", SYSTEM.replace('-', ""));
        assert_eq!(result["sessionId"], session);
        let first = &fake.bodies("events")[0]["events"];
        let subtypes: Vec<Value> = first.as_array().unwrap().iter().map(|event| event["payload"]["request"]["subtype"].clone()).collect();
        assert_eq!(subtypes, [json!("set_model"), json!("apply_flag_settings"), Value::Null]);
    }

    #[tokio::test]
    async fn a_failure_before_sending_deletes_the_new_system() {
        let (_dir, package) = package();
        let fake = Fake { slug: SYSTEM.into(), session: "cse_ds".into(), fail: vec![("upload".into(), "upload refused".into())], ..Fake::default() };
        let (result, outcome, archive, _) = run(&fake, &package).await;
        assert_eq!(outcome.unwrap_err().to_string(), "upload refused");
        archive.unwrap().cleanup().unwrap();
        let calls = fake.calls();
        assert_eq!(calls[calls.len() - 3..], ["delete", "DELETE /v1/code/sessions/cse_ds", "remove"]);
        assert_eq!(result["projectId"], SYSTEM);
    }

    #[tokio::test]
    async fn an_ambiguous_title_is_refused() {
        let (_dir, package) = package();
        let system = |id: &str| (id.to_string(), "Acme Design System".to_string());
        let fake = Fake { systems: vec![system("a"), system("b")], ..Fake::default() };
        let (_, outcome, _, _) = run(&fake, &package).await;
        assert_eq!(outcome.unwrap_err().to_string(), "ambiguous Design System title: Acme Design System");
    }
}
