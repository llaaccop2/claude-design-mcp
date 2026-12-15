//! Artifact assets shared by pull, preview and thumbnails: project files, the `.dc.html` runtime
//! (`support.js`) and uploaded `_blob/<id>` files, keyed by canonical relative path.

use std::collections::HashMap;
use std::sync::LazyLock;

use anyhow::{Result, bail};
use regex::{Captures, Regex};
use serde_json::{Value, json};

use crate::api::{encode, fetch_file_bytes, frame_file_url};
use crate::artifacts::{Manifest, file_path, project_files, resolve_file_path};
use crate::util::{bounded_all, nfc, sanitize_rel_path};

const FETCH_CONCURRENCY: usize = 4;
static TEXT_FILE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\.(?:html?|css|js|mjs|jsx|json|svg)$").unwrap());
static BLOB_REFERENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/_blob/([A-Za-z0-9_-]+)").unwrap());
static DC_HTML: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\.dc\.html$").unwrap());

/// One downloaded file: its relative path, bytes and content type.
#[derive(Clone, Debug)]
pub struct Asset {
    pub path: String,
    pub bytes: Vec<u8>,
    pub content_type: String,
}

/// An insertion-ordered map from path to asset (a JavaScript `Map`: replacing keeps the position).
#[derive(Clone, Debug, Default)]
pub struct Assets {
    order: Vec<String>,
    by_key: HashMap<String, Asset>,
}

impl Assets {
    pub fn insert(&mut self, key: String, asset: Asset) {
        if !self.by_key.contains_key(&key) {
            self.order.push(key.clone());
        }
        self.by_key.insert(key, asset);
    }

    pub fn get(&self, key: &str) -> Option<&Asset> {
        self.by_key.get(key)
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn keys(&self) -> std::slice::Iter<'_, String> {
        self.order.iter()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &Asset)> {
        self.order.iter().map(|key| (key, &self.by_key[key]))
    }
}

/// `{ path, error }` entries for files that could not be downloaded or written.
pub type AssetErrors = Vec<Value>;

fn content_type_for_extension(file_path: &str) -> Option<&'static str> {
    let base = file_path.rsplit(['/', '\\']).next().unwrap_or(file_path);
    let extension = base.rfind('.').filter(|index| *index > 0).map(|index| base[index..].to_ascii_lowercase())?;
    Some(match extension.as_str() {
        ".html" => "text/html",
        ".css" => "text/css",
        ".js" | ".mjs" => "text/javascript",
        ".json" => "application/json",
        ".svg" => "image/svg+xml",
        ".png" => "image/png",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".webp" => "image/webp",
        ".gif" => "image/gif",
        ".ico" => "image/x-icon",
        ".woff" => "font/woff",
        ".woff2" => "font/woff2",
        ".ttf" => "font/ttf",
        ".otf" => "font/otf",
        _ => return None,
    })
}

/// The manifest content type, else one inferred from the extension, else `application/octet-stream`.
pub fn asset_content_type(entry_content_type: Option<&str>, file_path: &str) -> String {
    match entry_content_type.filter(|text| !text.is_empty()) {
        Some(content_type) => content_type.to_string(),
        None => content_type_for_extension(file_path).unwrap_or("application/octet-stream").to_string(),
    }
}

/// `decodeURIComponent`, or `None` when the text has a malformed escape or invalid UTF-8.
pub fn decode_uri_component(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text.get(index + 1..index + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn canonical_segments(input: &str, decode: bool) -> Result<String> {
    let mut parts = Vec::new();
    for raw in input.split('/') {
        let segment = if decode { decode_uri_component(raw).unwrap_or_else(|| raw.to_string()) } else { raw.to_string() };
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            bail!("design_preview: parent path segment \"..\" rejected in {input}");
        }
        parts.push(segment);
    }
    Ok(nfc(&parts.join("/")))
}

/// The key of a raw project path: empty and `.` segments dropped, `..` refused, NFC.
pub fn canonical_map_key(raw_path: &str) -> Result<String> {
    canonical_segments(raw_path, false)
}

/// The key of a request pathname: like [`canonical_map_key`] after decoding each segment once.
pub fn canonical_request_path(url_pathname: &str) -> Result<String> {
    canonical_segments(url_pathname, true)
}

/// The asset for a request pathname: the literal (undecoded) key first, then the decoded one, so
/// `a%23b.css` and `a#b.css` can coexist.
pub fn resolve_asset<'a>(assets: &'a Assets, url_pathname: &str) -> Option<&'a Asset> {
    if let Some(asset) = canonical_map_key(url_pathname).ok().and_then(|key| assets.get(&key)) {
        return Some(asset);
    }
    canonical_request_path(url_pathname).ok().and_then(|key| assets.get(&key))
}

/// POSIX `dirname`.
fn posix_dirname(rel: &str) -> &str {
    match rel.rfind('/') {
        Some(0) => "/",
        Some(index) => &rel[..index],
        None => ".",
    }
}

/// POSIX `path.join(dir, name)` for the relative paths used here.
fn posix_join(dir: &str, name: &str) -> String {
    if dir == "." || dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") }
}

/// POSIX `path.relative(from, to)` between two normalized relative paths.
fn posix_relative(from: &str, to: &str) -> String {
    let from: Vec<&str> = from.split('/').filter(|part| !part.is_empty() && *part != ".").collect();
    let to: Vec<&str> = to.split('/').filter(|part| !part.is_empty() && *part != ".").collect();
    let common = from.iter().zip(&to).take_while(|(left, right)| left == right).count();
    let mut parts: Vec<&str> = vec![".."; from.len() - common];
    parts.extend(&to[common..]);
    parts.join("/")
}

/// Replace `url` (which carries the asset token) with its path in a download error.
fn redact_url(message: &str, url: &str) -> String {
    let path = url.split_once("://").and_then(|(_, rest)| rest.find('/').map(|index| &rest[index..])).unwrap_or("/");
    let path = path.split(['?', '#']).next().unwrap_or(path);
    message.replace(url, path)
}

async fn download(rel: String, url: String, content_type: Option<String>) -> std::result::Result<Asset, Value> {
    match fetch_file_bytes(&url).await {
        Ok(bytes) => {
            let content_type = asset_content_type(content_type.as_deref(), &rel);
            Ok(Asset { path: rel, bytes, content_type })
        }
        Err(error) => Err(json!({ "path": rel, "error": redact_url(&format!("{error:#}"), &url) })),
    }
}

/// Download every project file, the `support.js` runtime of `.dc.html` documents and every
/// `/_blob/<id>` they reference. Returns the assets (keyed by relative path), the per-file errors
/// and the blob paths. Unsafe manifest paths fail the whole load.
pub async fn load_artifact_assets(project_id: &str, manifest: &Manifest) -> Result<(Assets, AssetErrors, Vec<String>)> {
    let mut files = Vec::new();
    for file in project_files(&manifest.files) {
        let rel = sanitize_rel_path(file["rel"].as_str().unwrap_or_default())?;
        let rel = nfc(&rel.iter().map(|part| part.to_string_lossy()).collect::<Vec<_>>().join("/"));
        let content_type = file.get("contentType").and_then(Value::as_str).map(str::to_string);
        files.push((rel, file_path(&file).to_string(), content_type));
    }
    let mut assets = Assets::default();
    let mut errors = AssetErrors::new();
    let jobs = files
        .iter()
        .map(|(rel, path, content_type)| download(rel.clone(), frame_file_url(project_id, &manifest.ver, path, &manifest.asset_token), content_type.clone()))
        .collect();
    for outcome in bounded_all(jobs, FETCH_CONCURRENCY).await {
        match outcome {
            Ok(asset) => assets.insert(asset.path.clone(), asset),
            Err(error) => errors.push(error),
        }
    }

    let mut support_paths: Vec<String> = Vec::new();
    for (rel, _, _) in files.iter().filter(|(rel, _, _)| DC_HTML.is_match(rel)) {
        let support = posix_join(posix_dirname(rel), "support.js");
        if !support_paths.contains(&support) {
            support_paths.push(support);
        }
    }
    if !support_paths.is_empty() {
        let runtime = async {
            let runtime = resolve_file_path(&manifest.files, "artifact-type/dc-runtime.js")?;
            fetch_file_bytes(&frame_file_url(project_id, &manifest.ver, file_path(runtime), &manifest.asset_token)).await
        };
        match runtime.await {
            Ok(bytes) => {
                for rel in support_paths {
                    assets.insert(rel.clone(), Asset { path: rel, bytes: bytes.clone(), content_type: "text/javascript".into() });
                }
            }
            Err(error) => {
                let message = format!("{error:#}").replace(&encode(&manifest.asset_token), "[redacted]");
                errors.push(json!({ "path": "support.js", "error": message }));
            }
        }
    }

    let mut blob_ids: Vec<String> = Vec::new();
    for (rel, asset) in assets.iter() {
        if TEXT_FILE.is_match(rel) {
            for found in BLOB_REFERENCE.captures_iter(&String::from_utf8_lossy(&asset.bytes)) {
                if !blob_ids.iter().any(|id| id == &found[1]) {
                    blob_ids.push(found[1].to_string());
                }
            }
        }
    }
    // The frame serves uploads under the versioned `/_f/<ver>/` tree; the bare `/_blob/<id>` the
    // page references only resolves with the frame's session cookie.
    let jobs = blob_ids
        .iter()
        .map(|id| {
            let rel = format!("_blob/{id}");
            let url = frame_file_url(project_id, &manifest.ver, &rel, &manifest.asset_token);
            download(rel, url, None)
        })
        .collect();
    let mut blob_paths = Vec::new();
    for outcome in bounded_all(jobs, FETCH_CONCURRENCY).await {
        match outcome {
            Ok(asset) => {
                blob_paths.push(asset.path.clone());
                assets.insert(asset.path.clone(), asset);
            }
            Err(error) => errors.push(error),
        }
    }
    Ok((assets, errors, blob_paths))
}

const LOCAL_MAX_FILES: usize = 300;
const LOCAL_MAX_BYTES: u64 = 100 * 1024 * 1024;

/// The files of a local document's folder, so a pulled `*.dc.html` renders with its `support.js`,
/// `ds/` and images: every file below the document's directory, skipping dot-entries and
/// `node_modules`, at most 300 files and 100 MiB. Returns the assets and the document's key.
pub fn load_local_assets(document: &std::path::Path) -> Result<(Assets, String)> {
    let document = std::path::absolute(document)?;
    if !document.is_file() {
        bail!("not a file: {}", document.display());
    }
    let root = document.parent().ok_or_else(|| anyhow::anyhow!("no folder for {}", document.display()))?.to_path_buf();
    let mut files = Vec::new();
    collect_local_files(&root, &root, &mut files)?;
    let total: u64 = files.iter().map(|(_, size)| size).sum();
    if files.len() > LOCAL_MAX_FILES || total > LOCAL_MAX_BYTES {
        bail!("{} holds {} files ({} bytes); a local render serves at most {LOCAL_MAX_FILES} files and 100 MiB", root.display(), files.len(), total);
    }
    let mut assets = Assets::default();
    for (path, _) in files {
        let key = local_key(&root, &path);
        let bytes = std::fs::read(&path)?;
        assets.insert(key.clone(), Asset { content_type: asset_content_type(None, &key), path: key, bytes });
    }
    Ok((assets, local_key(&root, &document)))
}

fn local_key(root: &std::path::Path, path: &std::path::Path) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path);
    nfc(&relative.iter().map(|part| part.to_string_lossy()).collect::<Vec<_>>().join("/"))
}

fn collect_local_files(root: &std::path::Path, dir: &std::path::Path, files: &mut Vec<(std::path::PathBuf, u64)>) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<std::io::Result<_>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect_local_files(root, &entry.path(), files)?;
        } else if kind.is_file() {
            files.push((entry.path(), entry.metadata()?.len()));
            if files.len() > LOCAL_MAX_FILES {
                bail!("{} holds more than {LOCAL_MAX_FILES} files; a local render serves at most {LOCAL_MAX_FILES}", root.display());
            }
        }
    }
    Ok(())
}

/// Point `/_blob/<id>` references of a text file at the downloaded blob, relative to the file.
pub fn rewrite_artifact_blobs(rel: &str, asset: &Asset, blob_paths: &[String]) -> Vec<u8> {
    if !TEXT_FILE.is_match(rel) || rel.starts_with("_blob/") {
        return asset.bytes.clone();
    }
    let text = String::from_utf8_lossy(&asset.bytes);
    let rewritten = BLOB_REFERENCE.replace_all(&text, |found: &Captures| {
        let blob_path = format!("_blob/{}", &found[1]);
        if !blob_paths.contains(&blob_path) {
            return found[0].to_string();
        }
        let relative = posix_relative(posix_dirname(rel), &blob_path);
        if relative.starts_with('.') { relative } else { format!("./{relative}") }
    });
    rewritten.into_owned().into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset(path: &str, text: &str) -> Asset {
        Asset { path: path.into(), bytes: text.as_bytes().to_vec(), content_type: "text/html".into() }
    }

    #[test]
    fn canonical_keys() {
        assert_eq!(canonical_map_key("./a//b/./c.css").unwrap(), "a/b/c.css");
        assert!(canonical_map_key("a/../b").is_err());
        assert_eq!(canonical_request_path("/a%20b/%E2%9C%93.css").unwrap(), "a b/✓.css");
        assert_eq!(canonical_request_path("/bad%zz.css").unwrap(), "bad%zz.css");
        assert_eq!(canonical_map_key("Cafe\u{301}.html").unwrap(), "Café.html");
    }

    #[test]
    fn literal_keys_win_over_decoded_ones() {
        let mut assets = Assets::default();
        assets.insert("a%23b.css".into(), asset("a%23b.css", "literal"));
        assets.insert("a#b.css".into(), asset("a#b.css", "decoded"));
        assets.insert("c d.css".into(), asset("c d.css", "space"));
        assert_eq!(resolve_asset(&assets, "/a%23b.css").unwrap().bytes, b"literal");
        assert_eq!(resolve_asset(&assets, "/c%20d.css").unwrap().bytes, b"space");
        assert!(resolve_asset(&assets, "/missing.css").is_none());
    }

    #[test]
    fn infers_content_types() {
        assert_eq!(asset_content_type(Some("text/plain"), "a.css"), "text/plain");
        assert_eq!(asset_content_type(None, "dir/A.WOFF2"), "font/woff2");
        assert_eq!(asset_content_type(Some(""), "a.mjs"), "text/javascript");
        assert_eq!(asset_content_type(None, "_blob/abc"), "application/octet-stream");
        assert_eq!(asset_content_type(None, ".png"), "application/octet-stream");
    }

    #[test]
    fn rewrites_downloaded_blobs_relative_to_the_file() {
        let blobs = vec!["_blob/x1".to_string()];
        let html = asset("pages/index.html", "<img src=\"/_blob/x1\"><img src=\"/_blob/missing\">");
        assert_eq!(rewrite_artifact_blobs("pages/index.html", &html, &blobs), b"<img src=\"../_blob/x1\"><img src=\"/_blob/missing\">");
        let root = asset("index.html", "url(/_blob/x1)");
        assert_eq!(rewrite_artifact_blobs("index.html", &root, &blobs), b"url(./_blob/x1)");
        let png = asset("a.png", "/_blob/x1");
        assert_eq!(rewrite_artifact_blobs("a.png", &png, &blobs), b"/_blob/x1");
    }

    #[test]
    fn posix_paths() {
        assert_eq!(posix_join(posix_dirname("a.dc.html"), "support.js"), "support.js");
        assert_eq!(posix_join(posix_dirname("x/y/a.dc.html"), "support.js"), "x/y/support.js");
        assert_eq!(posix_relative("a/b", "_blob/z"), "../../_blob/z");
    }

    #[test]
    fn redacts_download_urls() {
        let url = "https://p.frame.claudeusercontent.com/_f/v1/project/a.css?__frame_t=secret";
        assert_eq!(redact_url(&format!("failed {url}"), url), "failed /_f/v1/project/a.css");
    }

    #[test]
    fn loads_a_local_document_folder() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("ds/brand")).unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join("Board.dc.html"), "<html></html>").unwrap();
        std::fs::write(dir.path().join("support.js"), "x").unwrap();
        std::fs::write(dir.path().join("ds/brand/tokens.json"), "{}").unwrap();
        std::fs::write(dir.path().join(".thumbnail"), "skip").unwrap();
        std::fs::write(dir.path().join(".git/HEAD"), "skip").unwrap();
        let (assets, key) = load_local_assets(&dir.path().join("Board.dc.html")).unwrap();
        assert_eq!(key, "Board.dc.html");
        assert_eq!(assets.keys().cloned().collect::<Vec<_>>(), ["Board.dc.html", "ds/brand/tokens.json", "support.js"]);
        assert_eq!(assets.get("support.js").unwrap().content_type, "text/javascript");
        assert!(load_local_assets(&dir.path().join("missing.html")).is_err());
    }

    #[test]
    fn ordered_map_replaces_in_place() {
        let mut assets = Assets::default();
        assets.insert("b".into(), asset("b", "1"));
        assets.insert("a".into(), asset("a", "2"));
        assets.insert("b".into(), asset("b", "3"));
        assert_eq!(assets.keys().cloned().collect::<Vec<_>>(), ["b", "a"]);
        assert_eq!(assets.get("b").unwrap().bytes, b"3");
        assert_eq!(assets.len(), 2);
    }
}
