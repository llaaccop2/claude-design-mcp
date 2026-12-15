//! `.thumbnail` beside an artifacts pull: a JPEG of the representative HTML document, so the
//! dashboard feed shows a static picture instead of a live frame per tile.

use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use serde_json::json;

use super::assets::Assets;
use super::render::{Clip, RenderOptions, render_to_file};
use crate::cdp::Browser;
use crate::util::{log_event, nfc};

pub const THUMBNAIL_NAME: &str = ".thumbnail";
const VIEWPORT: (i64, i64) = (1280, 800);
const TIMEOUT: Duration = Duration::from_secs(30);
static ARCHIVED_HTML: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i) v\d+\.(dc\.)?html$").unwrap());
const KINDS: [&str; 4] = ["dc-html", "index-html", "html", "archived-html"];

/// Mirrors the dashboard's representative-file rule, so the picture shows what its viewer opens.
fn kind_of(relative: &str, has_html_witness: bool) -> Option<&'static str> {
    let base = relative.rsplit('/').next().unwrap_or(relative);
    if has_html_witness && ARCHIVED_HTML.is_match(base) {
        return Some("archived-html");
    }
    if base.ends_with(".dc.html") {
        return Some("dc-html");
    }
    if base == "index.html" {
        return Some("index-html");
    }
    base.to_lowercase().ends_with(".html").then_some("html")
}

/// The document a thumbnail shows: `.dc.html`, then `index.html`, then any `.html`, then an archived
/// ` vN.html` (archived files only count as such when another HTML file exists).
pub fn pick_thumbnail_document<'a>(relative_paths: impl Iterator<Item = &'a String>) -> Option<String> {
    let mut files: Vec<&String> = relative_paths.collect();
    files.sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
    let has_html_witness = files.iter().filter(|relative| relative.to_lowercase().ends_with(".html")).count() > 1;
    KINDS.iter().find_map(|kind| files.iter().find(|relative| kind_of(relative, has_html_witness) == Some(*kind)).map(|found| found.to_string()))
}

/// Best-effort: render the representative HTML of `assets` (canonical relative paths) to
/// `<root>/.thumbnail`. Never fails; on any failure a stale thumbnail is removed so it cannot
/// outlive the pull it described. Returns the NFC path, or `None`.
pub async fn write_thumbnail(browser: &Arc<Browser>, root: &Path, assets: Assets) -> Option<String> {
    let target = root.join(THUMBNAIL_NAME);
    let tmp = root.join(format!("{THUMBNAIL_NAME}.jpg"));
    let Some(document) = pick_thumbnail_document(assets.keys()) else {
        let _ = std::fs::remove_file(&target);
        return None;
    };
    let options = RenderOptions {
        viewport: VIEWPORT,
        clip: Some(Clip { x: 0.0, y: 0.0, width: VIEWPORT.0 as f64, height: VIEWPORT.1 as f64 }),
        suffix: String::new(),
        budget: TIMEOUT,
        full_page: false,
    };
    let rendered = async { render_to_file(browser, Arc::new(assets), &document, &tmp, &options).await.and_then(|_| Ok(std::fs::rename(&tmp, &target)?)) };
    match rendered.await {
        Ok(()) => Some(nfc(&target.to_string_lossy())),
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            let _ = std::fs::remove_file(&target);
            log_event("artifacts.thumbnail_failed", json!({ "root": root.to_string_lossy(), "error": format!("{error:#}") }));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pick(paths: &[&str]) -> Option<String> {
        let owned: Vec<String> = paths.iter().map(|path| path.to_string()).collect();
        pick_thumbnail_document(owned.iter())
    }

    #[test]
    fn picks_the_representative_document() {
        assert_eq!(pick(&["index.html", "Deck.dc.html"]).as_deref(), Some("Deck.dc.html"));
        assert_eq!(pick(&["about.html", "site/index.html"]).as_deref(), Some("site/index.html"));
        assert_eq!(pick(&["b.html", "a.HTML"]).as_deref(), Some("a.HTML"));
        assert_eq!(pick(&["Home v2.html", "Home.html"]).as_deref(), Some("Home.html"));
        assert_eq!(pick(&["Home v2.html"]).as_deref(), Some("Home v2.html"));
        assert_eq!(pick(&["Home v2.html", "notes.md"]).as_deref(), Some("Home v2.html"));
        assert_eq!(pick(&["styles.css"]), None);
    }
}
