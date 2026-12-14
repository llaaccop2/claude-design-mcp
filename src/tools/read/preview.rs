//! `design_preview`: render one artifact HTML file (with its assets) to a PNG.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use regex::Regex;
use serde_json::{Value, json};

use super::assets::{Assets, canonical_map_key, load_artifact_assets};
use super::render::{RenderOptions, normalize_viewport, render_to_file, validate_clip};
use super::{Ctx, on_rpc, utf16_prefix};
use crate::artifacts::{get_manifest, resolve_design};
use crate::util::{arg_str, expand_home, nfc, sanitize_name, sha256_hex};

pub const PREVIEW_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_FILE_COUNT: usize = 300;
const MAX_DECODED_BYTES: usize = 100 * 1024 * 1024;
static SEPARATORS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\\/]+").unwrap());

/// `CLAUDE_DESIGN_DIR` or the current directory.
pub fn default_out() -> PathBuf {
    match std::env::var("CLAUDE_DESIGN_DIR") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => std::env::current_dir().unwrap_or_default(),
    }
}

/// `path.resolve(expandHome(dir))`.
pub fn resolve_dir(dir: &str) -> PathBuf {
    let path = expand_home(dir);
    std::path::absolute(&path).unwrap_or(path)
}

/// Split `page.html?x=1#top` into the file path and the URL suffix (NFC).
pub fn split_preview_path(value: &str) -> (String, String) {
    let text = nfc(value);
    match text.find(['?', '#']) {
        Some(index) => (text[..index].to_string(), text[index..].to_string()),
        None => (text, String::new()),
    }
}

/// The image name for a target path and suffix; a suffix adds a readable tag (48 UTF-16 units)
/// and a short hash, so punctuation-only differences still get distinct files.
pub fn preview_filename(target_path: &str, suffix: &str) -> String {
    let base = sanitize_name(&SEPARATORS.replace_all(&nfc(target_path), "-"));
    let tag = if suffix.is_empty() {
        String::new()
    } else {
        let readable = sanitize_name(&suffix.replace(['?', '#'], "-"));
        format!("-{}-{}", utf16_prefix(&readable, 48), &sha256_hex(suffix.as_bytes())[..12])
    };
    nfc(&format!("{base}{tag}.png"))
}

/// The file to render: the explicit path, else an `index.html`/`index.htm`, else any HTML file.
pub fn pick_html_path<'a>(paths: impl Iterator<Item = &'a String> + Clone, explicit: Option<&str>) -> Option<String> {
    if let Some(explicit) = explicit.filter(|path| !path.is_empty()) {
        return Some(explicit.to_string());
    }
    let lower = |path: &&String| path.to_ascii_lowercase();
    paths
        .clone()
        .find(|path| {
            let path = lower(path);
            path == "index.html" || path == "index.htm" || path.ends_with("/index.html") || path.ends_with("/index.htm")
        })
        .or_else(|| paths.clone().find(|path| lower(path).ends_with(".html") || lower(path).ends_with(".htm")))
        .cloned()
}

/// Re-key artifact assets canonically, enforcing the 300-file and 100 MiB preview limits.
fn canonical_assets(assets: &Assets) -> Result<Assets> {
    if assets.len() > MAX_FILE_COUNT {
        bail!("design_preview: project has {} files, exceeding the 300-file preview limit", assets.len());
    }
    let mut canonical = Assets::default();
    let mut raw_by_key: Vec<(String, &String)> = Vec::new();
    let mut decoded = 0;
    for (raw, asset) in assets.iter() {
        let key = canonical_map_key(raw)?;
        if let Some((_, previous)) = raw_by_key.iter().find(|(existing, _)| existing == &key) {
            bail!("design_preview: canonical asset path collision: \"{previous}\" and \"{raw}\" both map to \"{key}\"");
        }
        raw_by_key.push((key.clone(), raw));
        decoded += asset.bytes.len();
        if decoded > MAX_DECODED_BYTES {
            bail!("design_preview: project assets exceed the 100 MiB decoded preview limit");
        }
        canonical.insert(key, asset.clone());
    }
    Ok(canonical)
}

/// `design_preview`: resolve the design, download its assets and render one HTML file to
/// `<dir>/<file>.png` (or `<CLAUDE_DESIGN_DIR|cwd>/<design name>/<file>.png` without `dir`).
pub async fn design_preview(args: Value, ctx: Ctx) -> Result<Value> {
    let clip = validate_clip(args.get("clip"))?;
    let args = &args;
    on_rpc(&ctx, |scoped| async move {
        let design = resolve_design(&scoped, arg_str(args, "projectId"), arg_str(args, "name")).await?;
        let project_id = design["projectId"].as_str().unwrap_or_default().to_string();
        let manifest = get_manifest(&scoped, &project_id).await?;
        let (assets, _, _) = load_artifact_assets(&project_id, &manifest).await?;
        let requested = args.get("path").and_then(Value::as_str).map(|path| path.strip_prefix("project/").unwrap_or(path));
        let out = args.get("dir").filter(|dir| !dir.is_null()).or_else(|| args.get("out")).and_then(Value::as_str).filter(|dir| !dir.is_empty());
        let project_name = design.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()).unwrap_or(&project_id).to_string();
        let started = Instant::now();
        let preview = preview_project(&scoped.page, &project_id, &assets, requested, out, &project_name, clip, args, started);
        let mut result = tokio::time::timeout(PREVIEW_TIMEOUT, preview).await.map_err(|_| anyhow!("design_preview: render timed out after 90s"))??;
        result["backend"] = json!("artifacts");
        Ok(result)
    })
    .await
}

#[allow(clippy::too_many_arguments)]
async fn preview_project(
    page: &crate::cdp::Page,
    project_id: &str,
    assets: &Assets,
    requested: Option<&str>,
    out: Option<&str>,
    project_name: &str,
    clip: Option<super::render::Clip>,
    args: &Value,
    started: Instant,
) -> Result<Value> {
    let (requested_path, suffix) = match requested {
        Some(path) => split_preview_path(path),
        None => (String::new(), String::new()),
    };
    let target_path = pick_html_path(assets.keys(), Some(&requested_path)).ok_or_else(|| anyhow!("design_preview: no HTML file found to render in project"))?;
    let required_key = canonical_map_key(&target_path)?;
    if !assets.keys().any(|path| canonical_map_key(path).is_ok_and(|key| key == required_key)) {
        bail!("design_preview: target HTML not found in project listing: {target_path}");
    }
    let assets = Arc::new(canonical_assets(assets)?);
    let base_dir = resolve_dir(&out.map(str::to_string).unwrap_or_else(|| default_out().to_string_lossy().into_owned()));
    let out_dir = if out.is_some() { base_dir } else { base_dir.join(sanitize_name(project_name)) };
    let out_file = out_dir.join(preview_filename(&target_path, &suffix));
    let options = RenderOptions {
        viewport: normalize_viewport(args.get("width"), args.get("height")),
        clip,
        suffix: suffix.clone(),
        budget: PREVIEW_TIMEOUT.saturating_sub(started.elapsed()),
    };
    let rendered = render_to_file(page.browser(), assets, &target_path, &out_file, &options).await?;
    let mut result = json!({
        "projectId": project_id,
        "path": nfc(&format!("{target_path}{suffix}")),
        "image": nfc(&path_text(&out_file)),
        "pageSize": rendered.page_size,
        "capturedSize": rendered.captured_size,
        "truncated": rendered.truncated,
    });
    if !rendered.missing_assets.is_empty() {
        result["missingAssets"] = json!(rendered.missing_assets);
    }
    Ok(result)
}

pub fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::read::assets::Asset;

    #[test]
    fn splits_query_and_hash() {
        assert_eq!(split_preview_path("a.html?x=1#top"), ("a.html".into(), "?x=1#top".into()));
        assert_eq!(split_preview_path("a.html#top"), ("a.html".into(), "#top".into()));
        assert_eq!(split_preview_path("Cafe\u{301}.html"), ("Café.html".into(), String::new()));
    }

    #[test]
    fn names_preview_files() {
        assert_eq!(preview_filename("index.html", ""), "index.html.png");
        assert_eq!(preview_filename("pages/sub/a.html", ""), "pages-sub-a.html.png");
        let tagged = preview_filename("a.html", "?tab=2");
        assert_eq!(tagged, format!("a.html--tab=2-{}.png", &sha256_hex(b"?tab=2")[..12]));
        assert_ne!(preview_filename("a.html", "?a"), preview_filename("a.html", "#a"));
        let long = preview_filename("a.html", &format!("#{}", "x".repeat(100)));
        assert_eq!(long.len(), "a.html-".len() + 48 + 1 + 12 + ".png".len());
    }

    #[test]
    fn picks_html_documents() {
        let paths: Vec<String> = ["styles.css", "about.html", "site/index.HTML", "z.htm"].iter().map(|path| path.to_string()).collect();
        assert_eq!(pick_html_path(paths.iter(), None).as_deref(), Some("site/index.HTML"));
        assert_eq!(pick_html_path(paths[..2].iter(), None).as_deref(), Some("about.html"));
        assert_eq!(pick_html_path(paths.iter(), Some("explicit.html")).as_deref(), Some("explicit.html"));
        assert_eq!(pick_html_path(paths[..1].iter(), Some("")), None);
    }

    fn asset(path: &str, size: usize) -> Asset {
        Asset { path: path.into(), bytes: vec![0; size], content_type: "text/html".into() }
    }

    #[test]
    fn enforces_preview_asset_limits() {
        let mut assets = Assets::default();
        assets.insert("Cafe\u{301}.html".into(), asset("a", 1));
        assets.insert("Café.html".into(), asset("b", 1));
        assert!(canonical_assets(&assets).unwrap_err().to_string().contains("canonical asset path collision"));
        let mut many = Assets::default();
        for index in 0..=MAX_FILE_COUNT {
            many.insert(format!("{index}.css"), asset("x", 0));
        }
        assert!(canonical_assets(&many).unwrap_err().to_string().contains("300-file preview limit"));
        let mut large = Assets::default();
        large.insert("a.bin".into(), asset("a", MAX_DECODED_BYTES));
        large.insert("b.bin".into(), asset("b", 1));
        assert!(canonical_assets(&large).unwrap_err().to_string().contains("100 MiB"));
        let mut fine = Assets::default();
        fine.insert("./x//a.html".into(), asset("a", 1));
        assert_eq!(canonical_assets(&fine).unwrap().keys().collect::<Vec<_>>(), ["x/a.html"]);
    }
}
