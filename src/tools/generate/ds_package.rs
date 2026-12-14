//! Design-system packages for `design_system_sync`: reading and hashing the package directory
//! (standalone decks with `styles.css` and native packages with `components/bundle.css`),
//! `.design-sync/config.json` pins and removals, the zip attachment, the sync prompt and the
//! SHA-256 verification of what was published. Port of `artifacts/ds-package.mjs`.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde_json::{Value, json};

use crate::artifacts::is_uuid;
use crate::util::{expand_home, sha256_hex};

/// One package file as hashed and archived.
#[derive(Clone, Debug)]
pub struct PackageFile {
    /// `/`-separated path relative to the package directory.
    pub path: String,
    pub bytes: Vec<u8>,
    pub sha256: String,
}

/// The `@ds-bundle` header of a native package's `components/bundle.js`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bundle {
    pub namespace: String,
}

/// A read design-system package.
#[derive(Clone, Debug)]
pub struct Package {
    pub dir: PathBuf,
    pub title: String,
    /// The Design System artifact this account's config pins, if any.
    pub artifact_id: Option<String>,
    pub files: Vec<PackageFile>,
    /// Obsolete remote files (below `project/`) a re-sync deletes.
    pub remove: Vec<String>,
    pub bundle: Option<Bundle>,
}

/// The libraries a native package's index must declare.
pub const BUNDLE_LIBRARIES: [(&str, &str); 2] = [("react", "18"), ("react-dom", "18")];

static DESCRIPTION_TITLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(.*\S)\s+design system$").unwrap());
static BUNDLE_HEADER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/\*\s*@ds-bundle:\s*(\{.*\})\s*\*/").unwrap());
static NAMESPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z_$][A-Za-z0-9_$]*$").unwrap());

/// `<Name> Design System`, from a "<Name> design system" description or the package name.
pub fn system_title(metadata: &Value) -> Result<String> {
    if let Some(found) = metadata.get("description").and_then(Value::as_str).and_then(|description| DESCRIPTION_TITLE.captures(description.trim())) {
        return Ok(format!("{} Design System", &found[1]));
    }
    match metadata.get("name").and_then(Value::as_str).map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => Ok(format!("{name} Design System")),
        None => bail!("package.json requires a name or design system description"),
    }
}

/// Where a package file is published below `project/`; `package.json` and the readme are not
/// published verbatim (the readme becomes `project/README.md` through the prompt).
pub fn target_path(rel: &str) -> Option<String> {
    if rel == "package.json" || rel.to_lowercase() == "readme.md" {
        return None;
    }
    Some(if rel == "manifest.json" { "docs/manifest.json".to_string() } else { rel.to_string() })
}

/// Package files published byte-for-byte, with their targets.
pub fn verbatim_files(package: &Package) -> Vec<(&PackageFile, String)> {
    package.files.iter().filter_map(|file| target_path(&file.path).map(|target| (file, target))).collect()
}

fn lstat(path: &Path) -> Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(anyhow!(error).context(format!("cannot read {}", path.display()))),
    }
}

/// Required files must be regular files, never symlinks.
fn is_regular_file(path: &Path) -> Result<bool> {
    Ok(lstat(path)?.is_some_and(|metadata| metadata.is_file()))
}

/// JavaScript's default sort order (UTF-16 code units).
fn utf16_key(name: &str) -> Vec<u16> {
    name.encode_utf16().collect()
}

fn walk(dir: &Path, rel: &str, files: &mut Vec<PackageFile>) -> Result<()> {
    let mut names: Vec<String> = std::fs::read_dir(dir.join(rel))
        .with_context(|| format!("cannot list {}", dir.join(rel).display()))?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<std::io::Result<_>>()?;
    names.sort_by_cached_key(|name| utf16_key(name));
    for name in names {
        if name.starts_with('.') || name == "node_modules" || name == "ds-bundle" {
            continue;
        }
        let relative = if rel.is_empty() { name } else { format!("{rel}/{name}") };
        let path = dir.join(&relative);
        let Some(metadata) = lstat(&path)? else { continue };
        if metadata.is_dir() {
            walk(dir, &relative, files)?;
        } else if metadata.is_file() {
            let bytes = std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
            files.push(PackageFile { sha256: sha256_hex(&bytes), path: relative, bytes });
        }
    }
    Ok(())
}

fn removal_paths(value: &Value) -> Result<Vec<String>> {
    let Some(items) = value.as_array() else { bail!(".design-sync/config.json remove must be an array of paths") };
    items
        .iter()
        .map(|item| match item.as_str() {
            Some(path)
                if !path.is_empty()
                    && !path.starts_with('/')
                    && !path.contains('\\')
                    && !path.split('/').any(|part| part == ".." || part.is_empty() || part.starts_with('.')) =>
            {
                Ok(path.to_string())
            }
            _ => bail!("Invalid remove path in .design-sync/config.json: {item}"),
        })
        .collect()
}

/// `.design-sync/config.json`: the artifact pinned for `account` (`artifactId` for main,
/// `artifactIds.<account>` otherwise) and the `remove` list. A missing or unparsable config is ignored.
fn read_config(dir: &Path, account: &str) -> Result<(Option<String>, Vec<String>)> {
    let config_dir = dir.join(".design-sync");
    let config_path = config_dir.join("config.json");
    if !lstat(&config_dir)?.is_some_and(|metadata| metadata.is_dir()) || !lstat(&config_path)?.is_some_and(|metadata| metadata.is_file()) {
        return Ok((None, Vec::new()));
    }
    let bytes = match std::fs::read(&config_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok((None, Vec::new())),
        Err(error) => return Err(anyhow!(error).context(format!("cannot read {}", config_path.display()))),
    };
    let Ok(config) = serde_json::from_str::<Value>(&String::from_utf8_lossy(&bytes)) else { return Ok((None, Vec::new())) };
    let Some(config) = config.as_object() else { return Ok((None, Vec::new())) };
    let pin = if account == "main" { config.get("artifactId") } else { config.get("artifactIds").and_then(|ids| ids.get(account)) };
    let artifact_id = pin.and_then(Value::as_str).filter(|pin| is_uuid(pin)).map(str::to_string);
    let remove = match config.get("remove") {
        Some(remove) => removal_paths(remove)?,
        None => Vec::new(),
    };
    Ok((artifact_id, remove))
}

/// `components/bundle.js` line 1: `/* @ds-bundle: {"format":4,"namespace":"…","components":[…]} */`.
fn bundle_header(files: &[PackageFile]) -> Result<Option<Bundle>> {
    let Some(bundle) = files.iter().find(|file| file.path == "components/bundle.js") else { return Ok(None) };
    let text = String::from_utf8_lossy(&bundle.bytes);
    let first = text.split('\n').next().unwrap_or_default();
    let Some(found) = BUNDLE_HEADER.captures(first) else { bail!("components/bundle.js line 1 must be a /* @ds-bundle: {{...}} */ header") };
    let header: Value = serde_json::from_str(&found[1]).map_err(|error| anyhow!("components/bundle.js @ds-bundle header is not valid JSON: {error}"))?;
    match header.get("namespace").and_then(Value::as_str).filter(|namespace| NAMESPACE.is_match(namespace)) {
        Some(namespace) => Ok(Some(Bundle { namespace: namespace.to_string() })),
        None => bail!("components/bundle.js header needs a JS identifier namespace"),
    }
}

/// Read and hash every package file (dot-files, `node_modules` and `ds-bundle` excluded; symlinks
/// never followed) plus the account's config.
pub fn read_package(directory: Option<&Value>, account: &str) -> Result<Package> {
    let Some(directory) = directory.and_then(Value::as_str).filter(|directory| !directory.trim().is_empty()) else { bail!("dir is required") };
    let dir = std::path::absolute(expand_home(directory)).with_context(|| format!("invalid dir: {directory}"))?;
    if !is_regular_file(&dir.join("package.json"))? {
        bail!("package.json not found in {}", dir.display());
    }
    if !is_regular_file(&dir.join("styles.css"))? && !is_regular_file(&dir.join("components").join("bundle.css"))? {
        bail!("styles.css or components/bundle.css not found in {}", dir.display());
    }
    let mut files = Vec::new();
    walk(&dir, "", &mut files)?;
    let manifest = files.iter().find(|file| file.path == "package.json").ok_or_else(|| anyhow!("package.json not found in {}", dir.display()))?;
    let metadata: Value = serde_json::from_slice(&manifest.bytes).map_err(|error| anyhow!("Invalid package.json: {error}"))?;
    if !metadata.is_object() {
        bail!("Invalid package.json");
    }
    let (artifact_id, remove) = read_config(&dir, account)?;
    let mut published = vec!["README.md".to_string(), "design-system.json".to_string()];
    published.extend(files.iter().filter_map(|file| target_path(&file.path)));
    if let Some(clash) = remove.iter().find(|item| published.contains(item)) {
        bail!("remove path is also published by this package: {clash}");
    }
    let title = system_title(&metadata)?;
    let bundle = bundle_header(&files)?;
    Ok(Package { dir, title, artifact_id, files, remove, bundle })
}

/// The zipped package in its own temporary directory.
#[derive(Debug)]
pub struct Archive {
    pub path: PathBuf,
    dir: PathBuf,
}

impl Archive {
    /// Remove the temporary directory.
    pub fn cleanup(&self) -> Result<()> {
        match std::fs::remove_dir_all(&self.dir) {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(anyhow!(error).context(format!("cannot remove {}", self.dir.display()))),
            _ => Ok(()),
        }
    }
}

/// Archive exactly the hashed snapshot (no re-walk, so no symlink following or exclusion drift)
/// as `design-system-package.zip` in a fresh temporary directory.
pub fn zip_package(package: &Package) -> Result<Archive> {
    let dir = std::env::temp_dir().join(format!("claude-ds-sync-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let archive = Archive { path: dir.join("design-system-package.zip"), dir };
    if let Err(error) = write_zip(&archive.path, &package.files) {
        let _ = archive.cleanup();
        return Err(error);
    }
    Ok(archive)
}

fn write_zip(path: &Path, files: &[PackageFile]) -> Result<()> {
    use zip::write::SimpleFileOptions;
    let file = std::fs::File::create(path).with_context(|| format!("cannot create {}", path.display()))?;
    let mut writer = zip::ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut directories: Vec<&str> = Vec::new();
    for file in files {
        let mut parent = 0;
        while let Some(slash) = file.path[parent..].find('/') {
            parent += slash + 1;
            let directory = &file.path[..parent];
            if !directories.contains(&directory) {
                writer.add_directory(directory, options)?;
                directories.push(directory);
            }
        }
        writer.start_file(file.path.as_str(), options)?;
        writer.write_all(&file.bytes)?;
    }
    writer.finish()?;
    Ok(())
}

/// What the sync prompt needs besides the title.
pub struct PromptInput<'a> {
    pub title: &'a str,
    pub created: bool,
    pub verbatim: &'a [(&'a PackageFile, String)],
    pub remove: &'a [String],
    pub bundle: Option<&'a Bundle>,
    pub list_tokens: bool,
}

impl<'a> PromptInput<'a> {
    /// Prompt options derived from the package; a standalone deck has no removals or bundle.
    pub fn for_package(package: &'a Package, title: &'a str, created: bool, verbatim: &'a [(&'a PackageFile, String)]) -> Self {
        PromptInput {
            title,
            created,
            verbatim,
            remove: &package.remove,
            bundle: package.bundle.as_ref(),
            list_tokens: package.files.iter().any(|file| file.path == "tokens.json"),
        }
    }
}

fn quoted(text: &str) -> String {
    Value::from(text).to_string()
}

fn libraries_json() -> String {
    Value::Array(BUNDLE_LIBRARIES.iter().map(|(name, version)| json!({ "name": name, "version": version })).collect()).to_string()
}

/// The unattended sync instructions sent with the zipped package.
pub fn build_sync_prompt(input: &PromptInput) -> String {
    let mut lines = vec![
        "Sync the attached materialized design-system package. This is unattended: do not ask questions or request confirmation; complete the sync now.".to_string(),
        "Unzip the attachment in your working folder. Follow this Design System artifact's SKILL.md and format.md.".to_string(),
        if input.created { "Follow Creating to create this design system." } else { "Follow Revising to re-sync this design system file by file." }.to_string(),
        "Publish EACH file listed below byte-for-byte to its project/ target using the Artifact tool with root and files mapping. Never retype file contents and never use base64.".to_string(),
    ];
    lines.extend(input.verbatim.iter().map(|(file, target)| format!("- {} -> {}", quoted(&file.path), quoted(&format!("project/{target}")))));
    lines.push("Write project/README.md from readme.md (or README.md), preserving the brand book and the author's words.".into());
    lines.push(if input.list_tokens {
        "project/tokens.json is published verbatim above: it is already in the required list shape, so do not convert or rewrite it.".into()
    } else {
        "Write project/tokens.json in the required list shape, converting tokens/tokens.json according to format.md (color.tokens must be a non-empty array when the source has colors).".into()
    });
    if input.remove.is_empty() {
        lines.push(
            "Keep all other existing files. Do not write page-generated manifest.json, tokens.css, or api/ files; do not publish dot-files or toolchain files."
                .into(),
        );
    } else {
        lines.push("Remove each of these obsolete files by sending it as \"project/<path>\": null in a files mapping:".into());
        lines.extend(input.remove.iter().map(|file| format!("- {}", quoted(&format!("project/{file}")))));
        lines.push("In the index, drop every docs.sections entry that names one of those removed paths.".into());
        lines.push(
            "Keep every other existing file. Do not write page-generated manifest.json, tokens.css, or api/ files; do not publish dot-files or toolchain files.".into(),
        );
    }
    lines.push("If the existing project/design-system.json has editing or source keys, this is Finish the migration: follow that SKILL.md clean-up and remove both keys in the final index call.".into());
    lines.push(match input.bundle {
        Some(bundle) => format!(
            "Write project/design-system.json LAST with title exactly {}, namespace exactly {} (the bundle's global), libraries exactly {}, and lastChange.via = \"claude-design-mcp sync\".",
            quoted(input.title),
            quoted(&bundle.namespace),
            libraries_json()
        ),
        None => format!("Write project/design-system.json LAST with title exactly {} and lastChange.via = \"claude-design-mcp sync\".", quoted(input.title)),
    });
    lines.push("Publish the finished artifact and reply with one line when done.".into());
    lines.join("\n")
}

/// Verified file count and the remote paths that do not match the package.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Verified {
    pub files: usize,
    pub mismatched: Vec<String>,
}

impl Verified {
    /// `{ files, mismatched }` as results report it.
    pub fn to_json(&self) -> Value {
        json!({ "files": self.files, "mismatched": self.mismatched })
    }
}

/// JavaScript `Object.keys(value).length > 0` for a truthy value.
fn has_keys(value: &Value) -> bool {
    match value {
        Value::Object(map) => !map.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::String(text) => !text.is_empty(),
        _ => false,
    }
}

/// Compare the published manifest (`project/…` entries with `sha256`) with the package: every
/// verbatim file byte-identical, removals gone, README present, the index titled `title`, and a
/// non-empty `color.tokens` list when the source tokens have colors. `read_index_title` and
/// `read_tokens` fetch only when the file is published.
pub async fn verify_sync<IndexTitle, Tokens>(
    remote_files: &[Value],
    package: &Package,
    title: &str,
    read_index_title: impl FnOnce() -> IndexTitle,
    read_tokens: impl FnOnce() -> Tokens,
) -> Result<Verified>
where
    IndexTitle: Future<Output = Result<Value>>,
    Tokens: Future<Output = Result<Value>>,
{
    let remote = |path: &str| remote_files.iter().find(|file| file.get("path").and_then(Value::as_str) == Some(path));
    let mut verified = Verified::default();
    for (file, target) in verbatim_files(package) {
        let target = format!("project/{target}");
        if remote(&target).and_then(|file| file.get("sha256")).and_then(Value::as_str) == Some(file.sha256.as_str()) {
            verified.files += 1;
        } else {
            verified.mismatched.push(target);
        }
    }
    for file in &package.remove {
        let target = format!("project/{file}");
        if remote(&target).is_some() {
            verified.mismatched.push(target);
        }
    }
    if remote("project/README.md").is_none() {
        verified.mismatched.push("project/README.md".into());
    }
    if remote("project/design-system.json").is_none() || read_index_title().await?.as_str() != Some(title) {
        verified.mismatched.push("project/design-system.json".into());
    }
    if let Some(source) = package.files.iter().find(|file| file.path == "tokens/tokens.json") {
        let tokens: Value = serde_json::from_slice(&source.bytes).map_err(|error| anyhow!("tokens/tokens.json is not valid JSON: {error}"))?;
        let colors =
            ["/color", "/colors", "/tokens/color", "/tokens/colors"].iter().find_map(|pointer| tokens.pointer(pointer).filter(|value| !value.is_null()));
        if colors.is_some_and(has_keys) {
            let published = if remote("project/tokens.json").is_some() { read_tokens().await? } else { Value::Null };
            let listed = published.is_object() && published.pointer("/color/tokens").and_then(Value::as_array).is_some_and(|tokens| !tokens.is_empty());
            if !listed {
                verified.mismatched.push("project/tokens.json".into());
            }
        }
    }
    Ok(verified)
}

/// Whether a published index still needs fixing although its title matched: migration keys left
/// over, a native package's namespace or libraries wrong, or docs naming removed files.
pub fn index_needs_fix(index: &Value, package: &Package) -> bool {
    let has = |key: &str| index.as_object().is_some_and(|object| object.contains_key(key));
    let bundle_mismatch = package.bundle.as_ref().is_some_and(|bundle| {
        index.get("namespace").and_then(Value::as_str) != Some(bundle.namespace.as_str())
            || !BUNDLE_LIBRARIES.iter().all(|(name, version)| {
                index.get("libraries").and_then(Value::as_array).is_some_and(|libraries| {
                    libraries.iter().any(|item| item.get("name").and_then(Value::as_str) == Some(name) && js_text(item.get("version")).starts_with(version))
                })
            })
    });
    let sections = index.pointer("/docs/sections");
    let dangling_docs = package.remove.iter().any(|file| {
        let path = format!("project/{file}");
        match sections {
            Some(Value::Array(items)) => items.iter().any(|item| item.as_str() == Some(path.as_str())),
            Some(Value::String(text)) => text.contains(&path),
            _ => false,
        }
    });
    has("editing") || has("source") || bundle_mismatch || dangling_docs
}

/// JavaScript `String(value)` for an index field.
fn js_text(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    const PIN: &str = "123e4567-e89b-42d3-a456-426614174000";

    fn write(dir: &Path, rel: &str, contents: &str) {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn deck() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "package.json", r#"{ "name": "acme", "description": "Acme design system" }"#);
        write(dir.path(), "styles.css", "body{}");
        write(dir.path(), "README.md", "# Acme");
        write(dir.path(), "manifest.json", "{}");
        write(dir.path(), "tokens/tokens.json", r##"{ "color": { "brand": "#f00" } }"##);
        write(dir.path(), ".hidden", "x");
        write(dir.path(), "node_modules/x/index.js", "x");
        write(dir.path(), "ds-bundle/out.js", "x");
        dir
    }

    fn read(dir: &Path, account: &str) -> Result<Package> {
        read_package(Some(&json!(dir.to_string_lossy())), account)
    }

    #[test]
    fn reads_and_hashes_a_standalone_deck() {
        let dir = deck();
        let package = read(dir.path(), "main").unwrap();
        let paths: Vec<&str> = package.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths, ["README.md", "manifest.json", "package.json", "styles.css", "tokens/tokens.json"]);
        assert_eq!(package.title, "Acme Design System");
        assert_eq!(package.files[3].sha256, sha256_hex(b"body{}"));
        assert_eq!((package.artifact_id.as_deref(), package.bundle.as_ref()), (None, None));
        let targets: Vec<String> = verbatim_files(&package).into_iter().map(|(_, target)| target).collect();
        assert_eq!(targets, ["docs/manifest.json", "styles.css", "tokens/tokens.json"]);
        assert!(package.dir.is_absolute());
    }

    #[test]
    fn requires_the_package_files() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_package(Some(&json!("  ")), "main").unwrap_err().to_string(), "dir is required");
        assert_eq!(read_package(None, "main").unwrap_err().to_string(), "dir is required");
        assert!(read(dir.path(), "main").unwrap_err().to_string().starts_with("package.json not found in "));
        write(dir.path(), "package.json", r#"{ "name": "x" }"#);
        assert!(read(dir.path(), "main").unwrap_err().to_string().starts_with("styles.css or components/bundle.css not found in "));
        write(dir.path(), "package.json", r#"{ "version": "1" }"#);
        write(dir.path(), "styles.css", "");
        assert_eq!(read(dir.path(), "main").unwrap_err().to_string(), "package.json requires a name or design system description");
        write(dir.path(), "package.json", "[1]");
        assert_eq!(read(dir.path(), "main").unwrap_err().to_string(), "Invalid package.json");
    }

    #[test]
    fn reads_a_native_package_bundle_header() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "package.json", r#"{ "name": " Native " }"#);
        write(dir.path(), "components/bundle.css", "");
        write(dir.path(), "components/bundle.js", "/* @ds-bundle: {\"format\":4,\"namespace\":\"NativeDS\",\"components\":[]} */\nwindow.NativeDS = {};");
        let package = read(dir.path(), "main").unwrap();
        assert_eq!(package.title, "Native Design System");
        assert_eq!(package.bundle, Some(Bundle { namespace: "NativeDS".into() }));
        write(dir.path(), "components/bundle.js", "/* @ds-bundle: {\"namespace\":\"not-an-id\"} */");
        assert_eq!(read(dir.path(), "main").unwrap_err().to_string(), "components/bundle.js header needs a JS identifier namespace");
        write(dir.path(), "components/bundle.js", "window.x = 1;");
        assert_eq!(read(dir.path(), "main").unwrap_err().to_string(), "components/bundle.js line 1 must be a /* @ds-bundle: {...} */ header");
        write(dir.path(), "components/bundle.js", "/* @ds-bundle: {nope} */");
        assert!(read(dir.path(), "main").unwrap_err().to_string().starts_with("components/bundle.js @ds-bundle header is not valid JSON: "));
    }

    #[test]
    fn reads_per_account_pins_and_removals() {
        let dir = deck();
        let config = json!({ "artifactId": PIN, "artifactIds": { "sub": PIN, "bad": "not-a-uuid" }, "remove": ["old/page.html"] });
        write(dir.path(), ".design-sync/config.json", &config.to_string());
        let main = read(dir.path(), "main").unwrap();
        assert_eq!((main.artifact_id.as_deref(), main.remove.as_slice()), (Some(PIN), ["old/page.html".to_string()].as_slice()));
        assert_eq!(read(dir.path(), "sub").unwrap().artifact_id.as_deref(), Some(PIN));
        assert_eq!(read(dir.path(), "bad").unwrap().artifact_id, None);
        assert_eq!(read(dir.path(), "other").unwrap().artifact_id, None);
        // The config itself is never part of the package.
        assert!(!main.files.iter().any(|file| file.path.contains("design-sync")));
        write(dir.path(), ".design-sync/config.json", "{ not json");
        assert_eq!(read(dir.path(), "main").unwrap().artifact_id, None);
    }

    #[test]
    fn validates_removal_paths() {
        let dir = deck();
        for (remove, message) in [
            (json!("x"), ".design-sync/config.json remove must be an array of paths".to_string()),
            (json!(null), ".design-sync/config.json remove must be an array of paths".to_string()),
            (json!(["../x"]), "Invalid remove path in .design-sync/config.json: \"../x\"".to_string()),
            (json!(["/abs"]), "Invalid remove path in .design-sync/config.json: \"/abs\"".to_string()),
            (json!(["a//b"]), "Invalid remove path in .design-sync/config.json: \"a//b\"".to_string()),
            (json!([".env"]), "Invalid remove path in .design-sync/config.json: \".env\"".to_string()),
            (json!([3]), "Invalid remove path in .design-sync/config.json: 3".to_string()),
            (json!(["styles.css"]), "remove path is also published by this package: styles.css".to_string()),
            (json!(["README.md"]), "remove path is also published by this package: README.md".to_string()),
        ] {
            write(dir.path(), ".design-sync/config.json", &json!({ "remove": remove }).to_string());
            assert_eq!(read(dir.path(), "main").unwrap_err().to_string(), message, "{remove}");
        }
    }

    #[test]
    fn zips_exactly_the_hashed_snapshot() {
        let dir = deck();
        let package = read(dir.path(), "main").unwrap();
        // Changing the directory after reading must not change the archive.
        write(dir.path(), "styles.css", "changed");
        let archive = zip_package(&package).unwrap();
        assert_eq!(archive.path.file_name().unwrap(), "design-system-package.zip");
        let mut zip = zip::ZipArchive::new(fs::File::open(&archive.path).unwrap()).unwrap();
        let mut names = Vec::new();
        for index in 0..zip.len() {
            let mut entry = zip.by_index(index).unwrap();
            names.push(entry.name().to_string());
            if entry.name() == "styles.css" {
                let mut text = String::new();
                std::io::Read::read_to_string(&mut entry, &mut text).unwrap();
                assert_eq!(text, "body{}");
            }
        }
        assert_eq!(names, ["README.md", "manifest.json", "package.json", "styles.css", "tokens/", "tokens/tokens.json"]);
        archive.cleanup().unwrap();
        assert!(!archive.path.exists());
        archive.cleanup().unwrap();
    }

    #[test]
    fn builds_sync_prompts() {
        let dir = deck();
        let mut package = read(dir.path(), "main").unwrap();
        let verbatim = verbatim_files(&package);
        let created = build_sync_prompt(&PromptInput::for_package(&package, "Acme Design System", true, &verbatim));
        assert!(created.contains("Follow Creating to create this design system."));
        assert!(created.contains("- \"manifest.json\" -> \"project/docs/manifest.json\"\n- \"styles.css\" -> \"project/styles.css\""));
        assert!(created.contains("Write project/tokens.json in the required list shape"));
        assert!(created.contains("Keep all other existing files."));
        assert!(created.ends_with(
            "Write project/design-system.json LAST with title exactly \"Acme Design System\" and lastChange.via = \"claude-design-mcp sync\".\nPublish the finished artifact and reply with one line when done."
        ));
        package.remove = vec!["old.html".into()];
        package.bundle = Some(Bundle { namespace: "AcmeDS".into() });
        package.files.push(PackageFile { path: "tokens.json".into(), bytes: Vec::new(), sha256: String::new() });
        let verbatim = verbatim_files(&package);
        let revised = build_sync_prompt(&PromptInput::for_package(&package, "Acme Design System", false, &verbatim));
        assert!(revised.contains("Follow Revising to re-sync this design system file by file."));
        assert!(revised.contains("as \"project/<path>\": null in a files mapping:\n- \"project/old.html\"\nIn the index, drop every docs.sections entry"));
        assert!(revised.contains("project/tokens.json is published verbatim above"));
        assert!(revised.contains(
            "namespace exactly \"AcmeDS\" (the bundle's global), libraries exactly [{\"name\":\"react\",\"version\":\"18\"},{\"name\":\"react-dom\",\"version\":\"18\"}], and lastChange"
        ));
    }

    fn remote_for(package: &Package) -> Vec<Value> {
        let mut files: Vec<Value> =
            verbatim_files(package).iter().map(|(file, target)| json!({ "path": format!("project/{target}"), "sha256": file.sha256 })).collect();
        files.push(json!({ "path": "project/README.md", "sha256": "r" }));
        files.push(json!({ "path": "project/design-system.json", "sha256": "i" }));
        files.push(json!({ "path": "project/tokens.json", "sha256": "t" }));
        files
    }

    #[tokio::test]
    async fn verifies_a_published_sync() {
        let dir = deck();
        let mut package = read(dir.path(), "main").unwrap();
        let tokens = json!({ "color": { "tokens": [{ "name": "brand" }] } });
        let remote = remote_for(&package);
        let ok = verify_sync(&remote, &package, "Acme Design System", || async { Ok(json!("Acme Design System")) }, move || async move { Ok(tokens) })
            .await
            .unwrap();
        assert_eq!(ok, Verified { files: 3, mismatched: Vec::new() });

        package.remove = vec!["old.html".into()];
        let mut stale = remote_for(&package);
        stale[1]["sha256"] = json!("other");
        stale.retain(|file| file["path"] != "project/README.md");
        stale.push(json!({ "path": "project/old.html", "sha256": "x" }));
        let bad = verify_sync(&stale, &package, "Acme Design System", || async { Ok(json!("Wrong")) }, || async { Ok(json!({ "color": { "tokens": [] } })) })
            .await
            .unwrap();
        assert_eq!(bad.files, 2);
        assert_eq!(bad.mismatched, ["project/styles.css", "project/old.html", "project/README.md", "project/design-system.json", "project/tokens.json"]);
    }

    #[tokio::test]
    async fn verification_reads_only_published_files() {
        let dir = deck();
        let package = read(dir.path(), "main").unwrap();
        let remote: Vec<Value> =
            remote_for(&package).into_iter().filter(|file| file["path"] != "project/design-system.json" && file["path"] != "project/tokens.json").collect();
        let unread = |file: &'static str| move || -> std::future::Ready<Result<Value>> { panic!("{file} read") };
        let verified = verify_sync(&remote, &package, "Acme Design System", unread("index"), unread("tokens")).await.unwrap();
        assert_eq!(verified.mismatched, ["project/design-system.json", "project/tokens.json"]);
    }

    #[test]
    fn flags_indexes_that_still_need_fixing() {
        let dir = deck();
        let mut package = read(dir.path(), "main").unwrap();
        assert!(!index_needs_fix(&json!({ "title": "Acme Design System" }), &package));
        assert!(index_needs_fix(&json!({ "editing": {} }), &package));
        assert!(index_needs_fix(&json!({ "source": null }), &package));
        package.remove = vec!["old.html".into()];
        assert!(index_needs_fix(&json!({ "docs": { "sections": ["project/old.html"] } }), &package));
        package.bundle = Some(Bundle { namespace: "AcmeDS".into() });
        let libraries = json!([{ "name": "react", "version": "18.3.1" }, { "name": "react-dom", "version": 18 }]);
        assert!(!index_needs_fix(&json!({ "namespace": "AcmeDS", "libraries": libraries }), &package));
        assert!(index_needs_fix(&json!({ "namespace": "AcmeDS", "libraries": [{ "name": "react", "version": "17" }] }), &package));
        assert!(index_needs_fix(&json!({ "namespace": "Other", "libraries": libraries }), &package));
    }
}
