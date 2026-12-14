//! `design_pull`: download an artifact's project files (with its `support.js` runtime and uploaded
//! blobs) into `<dir>/<title>/`, or into `<dir>/<title>.zip` with `zip: true`.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use super::assets::{Asset, Assets, canonical_map_key, load_artifact_assets, rewrite_artifact_blobs};
use super::preview::{default_out, path_text, resolve_dir};
use super::thumbnail::write_thumbnail;
use super::{Ctx, on_rpc};
use crate::api::Scoped;
use crate::artifacts::{artifact_signature, get_manifest, resolve_design};
use crate::util::{arg_bool, arg_str, sanitize_name, sanitize_rel_path};

/// `design_pull`: resolve the design by id or name and pull it.
pub async fn design_pull(args: Value, ctx: Ctx) -> Result<Value> {
    let args = &args;
    on_rpc(&ctx, |scoped| async move {
        let design = resolve_design(&scoped, arg_str(args, "projectId"), arg_str(args, "name")).await?;
        let dir = args.get("dir").and_then(Value::as_str).filter(|dir| !dir.is_empty());
        pull_artifact(&scoped, &design, dir, arg_bool(args, "zip") == Some(true)).await
    })
    .await
}

/// Every file below `dir` (recursively, hidden files included), as `/`-separated paths, sorted.
fn walk(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf, bool)>) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<std::io::Result<_>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = format!("{prefix}/{}", entry.file_name().to_string_lossy());
        if entry.file_type()?.is_dir() {
            out.push((format!("{name}/"), entry.path(), true));
            walk(&entry.path(), &name, out)?;
        } else {
            out.push((name, entry.path(), false));
        }
    }
    Ok(())
}

/// `zip -r <base>/<name>.zip ./<name>`: the folder and everything below it, deflated.
fn write_zip(base_dir: &Path, safe_name: &str) -> Result<PathBuf> {
    let zip_path = base_dir.join(format!("{safe_name}.zip"));
    let mut entries = vec![(format!("{safe_name}/"), base_dir.join(safe_name), true)];
    walk(&base_dir.join(safe_name), safe_name, &mut entries)?;
    let temporary = base_dir.join(format!(".{safe_name}.zip.{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&temporary)?);
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, path, is_dir) in entries {
            if is_dir {
                writer.add_directory(name, options)?;
            } else {
                writer.start_file(name, options)?;
                writer.write_all(&std::fs::read(&path).with_context(|| format!("read {}", path.display()))?)?;
            }
        }
        writer.finish()?;
        std::fs::rename(&temporary, &zip_path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map(|_| zip_path)
}

/// Pull `design` (a listing item: `projectId`, `name`, `sessionId?`) into `out_dir` (default
/// `CLAUDE_DESIGN_DIR` or the current directory). Download and write failures are reported per
/// file in `errors`; the thumbnail is best-effort and not listed in `files`.
pub async fn pull_artifact(scoped: &Scoped, design: &Value, out_dir: Option<&str>, zip: bool) -> Result<Value> {
    let project_id = design.get("projectId").and_then(Value::as_str).unwrap_or_default();
    let design_name = design.get("name").and_then(Value::as_str).unwrap_or_default();
    let manifest = get_manifest(scoped, project_id).await?;
    let base_dir = match out_dir {
        Some(dir) => resolve_dir(dir),
        None => resolve_dir(&path_text(&default_out())),
    };
    let safe_name = sanitize_name(if manifest.title.is_empty() { design_name } else { &manifest.title });
    if safe_name == "." || safe_name == ".." {
        bail!("unsafe project name: {safe_name}");
    }
    let root = base_dir.join(&safe_name);
    std::fs::create_dir_all(&root)?;
    let (assets, mut errors, blob_paths) = load_artifact_assets(project_id, &manifest).await?;
    let mut files = Vec::new();
    let mut written = Assets::default();
    for (rel, asset) in assets.iter() {
        let safe_rel = sanitize_rel_path(rel)?;
        let bytes = rewrite_artifact_blobs(rel, asset, &blob_paths);
        let target = root.join(&safe_rel);
        let write = || -> std::io::Result<()> {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&target, &bytes)
        };
        match write() {
            Ok(()) => {
                files.push(json!({ "path": rel, "bytes": bytes.len() }));
                written.insert(canonical_map_key(rel)?, Asset { path: rel.clone(), bytes, content_type: asset.content_type.clone() });
            }
            Err(error) => errors.push(json!({ "path": rel, "error": error.to_string() })),
        }
    }
    // An unknown session is omitted rather than null: consumers type sessionId as an optional string.
    let session_id = design.get("sessionId").and_then(Value::as_str).filter(|id| !id.is_empty());
    let mut project = json!({ "projectId": project_id, "name": design_name, "type": "PROJECT_TYPE_PROJECT" });
    let mut result = Map::new();
    if let Some(session_id) = session_id {
        project["sessionId"] = json!(session_id);
    }
    result.insert("project".into(), project);
    result.insert("backend".into(), json!("artifacts"));
    if let Some(session_id) = session_id {
        result.insert("sessionId".into(), json!(session_id));
    }
    if !errors.is_empty() {
        result.insert("errors".into(), json!(errors));
    }
    if zip {
        let zip_path = write_zip(&base_dir, &safe_name)?;
        let size = std::fs::metadata(&zip_path)?.len();
        result.insert("dir".into(), json!(path_text(&base_dir)));
        result.insert("files".into(), json!([{ "path": path_text(&zip_path), "bytes": size }]));
        result.insert("signature".into(), Value::Null);
        return Ok(Value::Object(result));
    }
    // Not listed in `files`: revision snapshots hash `files`, and a re-rendered image would mint a
    // new revision on every pull of unchanged content.
    let thumbnail = write_thumbnail(scoped.page.browser(), &root, written).await;
    result.insert("dir".into(), json!(path_text(&root)));
    result.insert("files".into(), json!(files));
    result.insert("signature".into(), json!(artifact_signature(&manifest.files)));
    result.insert("remoteUpdatedAt".into(), json!(manifest.updated_at));
    if let Some(thumbnail) = thumbnail {
        result.insert("thumbnail".into(), json!(thumbnail));
    }
    Ok(Value::Object(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn zips_the_pulled_folder() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("My Design");
        std::fs::create_dir_all(root.join("img")).unwrap();
        std::fs::write(root.join("index.html"), b"<html/>").unwrap();
        std::fs::write(root.join("img").join("a.png"), b"png").unwrap();
        let zip_path = write_zip(temp.path(), "My Design").unwrap();
        assert_eq!(zip_path, temp.path().join("My Design.zip"));
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&zip_path).unwrap()).unwrap();
        let mut names: Vec<String> = archive.file_names().map(str::to_string).collect();
        names.sort();
        assert_eq!(names, ["My Design/", "My Design/img/", "My Design/img/a.png", "My Design/index.html"]);
        let mut text = String::new();
        archive.by_name("My Design/index.html").unwrap().read_to_string(&mut text).unwrap();
        assert_eq!(text, "<html/>");
        assert!(std::fs::read_dir(temp.path()).unwrap().all(|entry| !entry.unwrap().file_name().to_string_lossy().ends_with(".tmp")));
    }
}
