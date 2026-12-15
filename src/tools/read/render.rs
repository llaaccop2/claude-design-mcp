//! Render one project HTML document with its assets to a PNG/JPEG in a background page of the
//! session's Chrome, isolated in its own browser context.
//!
//! Every request of the page is intercepted with the CDP Fetch domain: the preview origin is served
//! from the in-memory assets (a missing document, stylesheet or script fails the render, other
//! misses are reported), other main-frame navigations are aborted and third-party subresources
//! (web fonts, CDNs) load normally. Scrollbars are hidden (`Emulation.setScrollbarsHidden`), as on
//! a phone, so no capture shows one and scroll containers lay out at their full width. The capture
//! is bounded to 10000 x 20000 CSS px and 40M pixels. Each step is named with [`phase::enter`], so a
//! timeout says where a render was stuck.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use base64::Engine as _;
use regex::Regex;
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;

use super::assets::{Assets, canonical_map_key, canonical_request_path, resolve_asset};
use crate::api::encode;
use crate::cdp::{Browser, Page};
use crate::session::close_page;
use crate::tools::phase;
use crate::util::log_event;

pub const PREVIEW_ORIGIN: &str = "http://claude-design-preview.localhost";
const DEFAULT_VIEWPORT: (i64, i64) = (1440, 900);
const VIEWPORT_WIDTH: (i64, i64) = (320, 3840);
const VIEWPORT_HEIGHT: (i64, i64) = (240, 2160);
const MAX_CAPTURE_WIDTH: f64 = 10_000.0;
const MAX_CAPTURE_HEIGHT: f64 = 20_000.0;
const MAX_CAPTURE_PIXELS: f64 = 40_000_000.0;
const MAX_CLOSE: Duration = Duration::from_secs(5);
const NETWORK_IDLE: Duration = Duration::from_millis(500);
/// In-flight request URLs a step names, each cut to this many characters.
const SHOWN_REQUESTS: usize = 3;
const SHOWN_URL_CHARS: usize = 120;
const FATAL_RESOURCE_TYPES: [&str; 3] = ["Document", "Stylesheet", "Script"];
static FATAL_EXTENSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\.(?:css|js|mjs|html?)$").unwrap());
static INVOCATIONS: AtomicU64 = AtomicU64::new(0);
/// One capture at a time per process: renders share the session's Chrome.
static RENDER_LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(tokio::sync::Mutex::default);

/// A CSS-pixel capture rectangle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Clip {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// A JSON number that prints integers without a fraction, as JavaScript does.
pub fn js_number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 { json!(value as i64) } else { json!(value) }
}

/// Validate an optional `clip` argument (`None` when absent).
pub fn validate_clip(clip: Option<&Value>) -> Result<Option<Clip>> {
    let Some(clip) = clip else { return Ok(None) };
    let invalid = || {
        anyhow!(
            "design_preview: clip must be {{x,y,width,height}} with finite CSS-pixel numbers, x/y >= 0, width/height > 0, bounds <= 10000w/20000h and area <= 40M pixels"
        )
    };
    let object = clip.as_object().ok_or_else(invalid)?;
    let number = |key: &str| object.get(key).and_then(Value::as_f64).filter(|value| value.is_finite()).ok_or_else(invalid);
    let clip = Clip { x: number("x")?, y: number("y")?, width: number("width")?, height: number("height")? };
    if clip.x < 0.0
        || clip.y < 0.0
        || clip.width <= 0.0
        || clip.height <= 0.0
        || clip.x + clip.width > MAX_CAPTURE_WIDTH
        || clip.y + clip.height > MAX_CAPTURE_HEIGHT
        || clip.width * clip.height > MAX_CAPTURE_PIXELS
    {
        return Err(invalid());
    }
    Ok(Some(clip))
}

fn positive_integer(value: Option<&Value>, fallback: i64) -> i64 {
    match value.and_then(Value::as_f64) {
        Some(number) if number.is_finite() && number >= 1.0 => number.floor() as i64,
        _ => fallback,
    }
}

/// The viewport for `width`/`height` arguments: default 1440x900, clamped to 320-3840 x 240-2160.
pub fn normalize_viewport(width: Option<&Value>, height: Option<&Value>) -> (i64, i64) {
    (
        positive_integer(width, DEFAULT_VIEWPORT.0).clamp(VIEWPORT_WIDTH.0, VIEWPORT_WIDTH.1),
        positive_integer(height, DEFAULT_VIEWPORT.1).clamp(VIEWPORT_HEIGHT.0, VIEWPORT_HEIGHT.1),
    )
}

/// What to capture: the requested clip, or the full page within the caps.
#[derive(Clone, Debug, PartialEq)]
pub struct CapturePlan {
    pub clip: Clip,
    pub captured_size: Value,
    pub truncated: bool,
}

/// The capture for a measured page: a requested clip as is, otherwise the whole page cut to
/// 10000w x 20000h and then to 40M pixels (by height), reporting the cut as `truncated`.
pub fn capture_plan(page_size: &Value, viewport: (i64, i64), clip: Option<Clip>) -> CapturePlan {
    if let Some(clip) = clip {
        return CapturePlan { clip, captured_size: json!({ "width": js_number(clip.width), "height": js_number(clip.height) }), truncated: false };
    }
    let page_width = positive_integer(page_size.get("width"), viewport.0);
    let page_height = positive_integer(page_size.get("height"), viewport.1);
    let width = page_width.min(MAX_CAPTURE_WIDTH as i64);
    let mut height = page_height.min(MAX_CAPTURE_HEIGHT as i64);
    if (width * height) as f64 > MAX_CAPTURE_PIXELS {
        height = (MAX_CAPTURE_PIXELS / width as f64).floor() as i64;
    }
    CapturePlan {
        clip: Clip { x: 0.0, y: 0.0, width: width as f64, height: height as f64 },
        captured_size: json!({ "width": width, "height": height }),
        truncated: width != page_width || height != page_height,
    }
}

/// The preview-origin URL of a project path, each segment percent-encoded.
pub fn encoded_project_url(target_path: &str) -> String {
    let encoded: Vec<String> = target_path.split('/').map(encode).collect();
    format!("{PREVIEW_ORIGIN}/{}", encoded.join("/"))
}

/// What a render produced.
#[derive(Clone, Debug)]
pub struct Rendered {
    pub page_size: Value,
    pub captured_size: Value,
    pub truncated: bool,
    pub missing_assets: Vec<String>,
}

/// Render settings: viewport, optional clip, URL suffix (`?query`/`#hash`), time budget and
/// whether to grow fixed-height frames (a phone board's 844px) to their content first.
pub struct RenderOptions {
    pub viewport: (i64, i64),
    pub clip: Option<Clip>,
    pub suffix: String,
    pub budget: Duration,
    pub full_page: bool,
}

/// Grow every clipping or scrolling box whose content is taller than it, with its ancestors, so the
/// whole content lays out in the document; returns the new document size.
const EXPAND_PAGE: &str = r#"(() => {
  const root = document.documentElement;
  for (let pass = 0; pass < 3; pass += 1) {
    let grown = 0;
    for (const el of document.querySelectorAll('body, body *')) {
      if (el.scrollHeight <= el.clientHeight + 1 || !/(auto|scroll|hidden|clip)/.test(getComputedStyle(el).overflowY)) continue;
      for (let e = el; e && e !== root; e = e.parentElement) {
        const style = e.style;
        style.setProperty('height', 'auto', 'important');
        style.setProperty('max-height', 'none', 'important');
        style.setProperty('overflow', 'visible', 'important');
        style.setProperty('flex-shrink', '0', 'important');
        if (getComputedStyle(e).flexBasis !== 'auto') style.setProperty('flex-basis', 'auto', 'important');
      }
      grown += 1;
    }
    if (grown === 0) break;
  }
  return { width: root.scrollWidth, height: root.scrollHeight };
})()"#;

#[derive(Default)]
struct RouteState {
    fatal_missing: Vec<String>,
    missing: Vec<String>,
    /// Request id → URL of the requests still loading.
    inflight: HashMap<String, String>,
    last_activity: Option<Instant>,
}

impl RouteState {
    fn add(list: &mut Vec<String>, path: String) {
        if !list.contains(&path) {
            list.push(path);
        }
    }
}

fn missing_assets_error(paths: &[String]) -> anyhow::Error {
    anyhow!("design_preview: missing referenced project assets: {}", paths.join(", "))
}

fn attempt_timeout_error(budget: Duration) -> anyhow::Error {
    let step = phase::current().map(|step| format!(" while {step}")).unwrap_or_default();
    anyhow!("render timed out after {}{step}", phase::duration_text(budget.max(Duration::from_millis(1))))
}

/// The step of a loading page: its load event, then network idle, with the requests still in
/// flight (at most three URLs, sorted, each cut to 120 characters).
fn loading_step(target: &str, loaded: bool, mut pending: Vec<&str>) -> String {
    let base = if loaded { format!("waiting for network idle on {target}") } else { format!("waiting for {target} to finish loading") };
    if pending.is_empty() {
        return base;
    }
    pending.sort_unstable();
    let count = pending.len();
    let shown: Vec<String> = pending
        .iter()
        .take(SHOWN_REQUESTS)
        .map(|url| match url.char_indices().nth(SHOWN_URL_CHARS) {
            Some((cut, _)) => format!("{}…", &url[..cut]),
            None => url.to_string(),
        })
        .collect();
    let more = if count > SHOWN_REQUESTS { format!(", {} more", count - SHOWN_REQUESTS) } else { String::new() };
    format!("{base} ({count} request{} in flight: {}{more})", if count == 1 { "" } else { "s" }, shown.join(", "))
}

/// `<stem>.tmp-<pid>-<n>-1<ext>` beside the output file.
fn tmp_path(out_file: &Path) -> PathBuf {
    let invocation = INVOCATIONS.fetch_add(1, Ordering::SeqCst) + 1;
    let extension = out_file.extension().map(|extension| format!(".{}", extension.to_string_lossy())).unwrap_or_else(|| ".png".into());
    let stem = out_file.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
    out_file.with_file_name(format!("{stem}.tmp-{}-{invocation}-1{extension}", std::process::id()))
}

fn image_format(out_file: &Path) -> &'static str {
    match out_file.extension().map(|extension| extension.to_string_lossy().to_ascii_lowercase()).as_deref() {
        Some("jpg" | "jpeg") => "jpeg",
        _ => "png",
    }
}

/// The URL path of a preview-origin URL (query and fragment removed).
fn preview_pathname(url: &str) -> &str {
    let rest = &url[PREVIEW_ORIGIN.len()..];
    rest.split(['?', '#']).next().unwrap_or(rest)
}

/// How one paused request is answered.
#[derive(Debug, PartialEq)]
enum Answer {
    Serve { content_type: String, body: Vec<u8> },
    NotFound,
    Abort,
    Continue,
}

struct Router {
    assets: Arc<Assets>,
    target_key: String,
    target_url: String,
    main_frame: String,
    state: Arc<Mutex<RouteState>>,
}

impl Router {
    fn answer(&self, url: &str, resource_type: &str, frame_id: &str) -> Answer {
        let main_navigation = resource_type == "Document" && frame_id == self.main_frame;
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if main_navigation && url == self.target_url {
            return match self.assets.get(&self.target_key) {
                Some(asset) => Answer::Serve { content_type: asset.content_type.clone(), body: asset.bytes.clone() },
                None => {
                    RouteState::add(&mut state.fatal_missing, self.target_key.clone());
                    Answer::NotFound
                }
            };
        }
        if url.starts_with(&format!("{PREVIEW_ORIGIN}/")) {
            let pathname = preview_pathname(url);
            if let Some(asset) = resolve_asset(&self.assets, pathname) {
                return Answer::Serve { content_type: asset.content_type.clone(), body: asset.bytes.clone() };
            }
            let requested = canonical_request_path(pathname).unwrap_or_else(|_| url.to_string());
            if FATAL_RESOURCE_TYPES.contains(&resource_type) || FATAL_EXTENSION.is_match(&requested) {
                RouteState::add(&mut state.fatal_missing, requested);
            } else {
                RouteState::add(&mut state.missing, requested);
            }
            return Answer::NotFound;
        }
        if main_navigation { Answer::Abort } else { Answer::Continue }
    }
}

async fn reply(browser: &Browser, session: &str, request_id: &str, answer: Answer) -> Result<Value> {
    let (method, params) = match answer {
        Answer::Serve { content_type, body } => (
            "Fetch.fulfillRequest",
            json!({
                "requestId": request_id,
                "responseCode": 200,
                "responseHeaders": [{ "name": "Content-Type", "value": content_type }],
                "body": base64::engine::general_purpose::STANDARD.encode(body),
            }),
        ),
        Answer::NotFound => ("Fetch.fulfillRequest", json!({ "requestId": request_id, "responseCode": 404, "responseHeaders": [], "body": "" })),
        Answer::Abort => ("Fetch.failRequest", json!({ "requestId": request_id, "errorReason": "Aborted" })),
        Answer::Continue => ("Fetch.continueRequest", json!({ "requestId": request_id })),
    };
    browser.send(method, params, Some(session)).await
}

/// Answer paused requests and track in-flight requests of the interception session until aborted.
fn spawn_router(browser: Arc<Browser>, session: String, router: Router) -> tokio::task::JoinHandle<()> {
    let mut events = browser.subscribe();
    let router = Arc::new(router);
    tokio::spawn(async move {
        loop {
            let event = match events.recv().await {
                Ok(event) => event,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return,
            };
            if event.session_id.as_deref() != Some(session.as_str()) {
                continue;
            }
            let field = |key: &str| event.params.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
            match event.method.as_str() {
                "Fetch.requestPaused" => {
                    let url = event.params.pointer("/request/url").and_then(Value::as_str).unwrap_or_default();
                    let answer = router.answer(url, &field("resourceType"), &field("frameId"));
                    let (browser, session, request_id) = (browser.clone(), session.clone(), field("requestId"));
                    tokio::spawn(async move {
                        if let Err(error) = reply(&browser, &session, &request_id, answer).await {
                            log_event("preview.route_failed", json!({ "error": format!("{error:#}") }));
                        }
                    });
                }
                "Network.requestWillBeSent" => {
                    let url = event.params.pointer("/request/url").and_then(Value::as_str).unwrap_or_default().to_string();
                    let mut state = router.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.inflight.insert(field("requestId"), url);
                    state.last_activity = Some(Instant::now());
                }
                "Network.loadingFinished" | "Network.loadingFailed" => {
                    let mut state = router.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.inflight.remove(&field("requestId"));
                    state.last_activity = Some(Instant::now());
                }
                _ => {}
            }
        }
    })
}

/// Wait for the loaded document and 500 ms without in-flight requests (Playwright `networkidle`),
/// naming the requests still in flight as the current step.
async fn wait_for_network_idle(page: &Page, state: &Mutex<RouteState>, target: &str, deadline: Instant) -> Result<()> {
    let mut step = String::new();
    loop {
        let wait = remaining(deadline).clamp(Duration::from_millis(1), Duration::from_secs(5));
        let complete = page.evaluate_with_timeout("document.readyState", wait).await.ok().and_then(|state| state.as_str().map(str::to_string));
        let loaded = complete.as_deref() == Some("complete");
        let (idle, now) = {
            let state = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let idle = state.inflight.is_empty() && state.last_activity.is_none_or(|at| at.elapsed() >= NETWORK_IDLE);
            (idle, loading_step(target, loaded, state.inflight.values().map(String::as_str).collect()))
        };
        if loaded && idle {
            return Ok(());
        }
        if now != step {
            phase::enter(now.clone());
            step = now;
        }
        if Instant::now() >= deadline {
            bail!("page did not reach network idle in time: {step}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

/// A PNG/JPEG of `clip` (CSS px at scale 1). Background pages of an external browser can be frozen
/// by tab lifecycle management, which stalls captures; the page is marked active first.
pub async fn capture(page: &Page, format: &str, clip: Clip, timeout: Duration) -> Result<Vec<u8>> {
    let _ = page.send_with_timeout("Page.setWebLifecycleState", json!({ "state": "active" }), timeout.min(Duration::from_secs(3))).await;
    let params = json!({
        "format": format,
        "captureBeyondViewport": true,
        "fromSurface": true,
        "clip": { "x": clip.x, "y": clip.y, "width": clip.width, "height": clip.height, "scale": 1 },
    });
    let result = page.send_with_timeout("Page.captureScreenshot", params, timeout).await?;
    let data = result.get("data").and_then(Value::as_str).ok_or_else(|| anyhow!("Page.captureScreenshot returned no data"))?;
    Ok(base64::engine::general_purpose::STANDARD.decode(data)?)
}

/// A loaded page handed to the [`with_rendered_page`] callback.
pub struct Loaded {
    pub page: Page,
    /// `{ width, height }` of the document (scroll size).
    pub page_size: Value,
    /// When the render attempt must be done.
    pub deadline: Instant,
}

impl Loaded {
    /// Time left in the render budget (at least 1 ms, so a zero timeout never means "no timeout").
    pub fn remaining(&self) -> Duration {
        remaining(self.deadline).max(Duration::from_millis(1))
    }
}

fn fatal_missing(state: &Mutex<RouteState>) -> Result<()> {
    let missing = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).fatal_missing.clone();
    if missing.is_empty() { Ok(()) } else { Err(missing_assets_error(&missing)) }
}

/// Load the document on an attached page whose requests the router answers, wait for network idle
/// and fonts, then run `f` on it. Missing documents, stylesheets or scripts fail the attempt.
/// `target` is the document's project path, as the steps name it.
async fn render_on<T, F, Fut>(
    page: &Page,
    state: &Mutex<RouteState>,
    target: &str,
    target_url: &str,
    options: &RenderOptions,
    deadline: Instant,
    f: F,
) -> Result<T>
where
    F: FnOnce(Loaded) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    page.set_viewport(options.viewport.0 as u32, options.viewport.1 as u32, 1.0).await?;
    // Captures never show scrollbars: a board is a phone or desktop frame whose scrollbars are
    // overlays on the device; hidden ones also give scroll containers their full width.
    page.send("Emulation.setScrollbarsHidden", json!({ "hidden": true })).await?;
    phase::enter(format!("loading {target}"));
    page.goto_with_timeout(&format!("{target_url}{}", options.suffix), remaining(deadline).max(Duration::from_millis(1))).await?;
    wait_for_network_idle(page, state, target, deadline).await?;
    phase::enter(format!("waiting for web fonts on {target}"));
    let font_wait = remaining(deadline).min(Duration::from_secs(5));
    if !font_wait.is_zero() {
        let _ = tokio::time::timeout(font_wait, page.evaluate_with_timeout("document.fonts.ready.then(() => true)", font_wait)).await;
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    phase::enter(format!("reading the page size of {target}"));
    let page_size = page
        .evaluate_with_timeout(
            "({ width: document.documentElement.scrollWidth, height: document.documentElement.scrollHeight })",
            remaining(deadline).max(Duration::from_millis(1)),
        )
        .await?;
    fatal_missing(state)?;
    phase::enter(format!("working on the loaded {target}"));
    let value = f(Loaded { page: page.clone(), page_size, deadline }).await?;
    fatal_missing(state)?;
    if remaining(deadline).is_zero() {
        return Err(attempt_timeout_error(options.budget));
    }
    Ok(value)
}

/// Render `target_path` (a canonical key of `assets`) to `out_file` (PNG, or JPEG for `.jpg`/`.jpeg`)
/// in a fresh browser context of `browser`; the page and context are closed afterwards.
pub async fn render_to_file(browser: &Arc<Browser>, assets: Arc<Assets>, target_path: &str, out_file: &Path, options: &RenderOptions) -> Result<Rendered> {
    let tmp_file = tmp_path(out_file);
    let tmp = &tmp_file;
    let outcome = with_rendered_page(browser, assets, target_path, options, |mut loaded, missing_assets| async move {
        if options.full_page {
            phase::enter(format!("growing {target_path} to its full height"));
            let grown = loaded.page.evaluate_with_timeout(EXPAND_PAGE, loaded.remaining()).await?;
            let height = positive_integer(grown.get("height"), options.viewport.1).clamp(options.viewport.1, MAX_CAPTURE_HEIGHT as i64);
            loaded.page.set_viewport(options.viewport.0 as u32, height as u32, 1.0).await?;
            tokio::time::sleep(Duration::from_millis(300)).await;
            loaded.page_size = loaded.page.evaluate("({ width: document.documentElement.scrollWidth, height: document.documentElement.scrollHeight })").await?;
        }
        let plan = capture_plan(&loaded.page_size, options.viewport, options.clip);
        if let Some(parent) = out_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        phase::enter(format!("capturing {target_path}"));
        let image = capture(&loaded.page, image_format(out_file), plan.clip, loaded.remaining()).await?;
        std::fs::write(tmp, image)?;
        std::fs::rename(tmp, out_file)?;
        Ok(Rendered { page_size: loaded.page_size, captured_size: plan.captured_size, truncated: plan.truncated, missing_assets: missing_assets() })
    })
    .await;
    if tmp_file.exists()
        && let Err(error) = std::fs::remove_file(&tmp_file)
    {
        log_event("preview.tmp_remove_failed", json!({ "path": tmp_file.to_string_lossy(), "error": error.to_string() }));
    }
    outcome
}

/// Load `target_path` (a canonical key of `assets`) in a fresh browser context of `browser` and run
/// `f` on the loaded page. `f` also gets a function listing the non-fatal missing assets so far.
/// One render runs at a time per process; the page and its context are closed afterwards.
pub async fn with_rendered_page<T, F, Fut>(browser: &Arc<Browser>, assets: Arc<Assets>, target_path: &str, options: &RenderOptions, f: F) -> Result<T>
where
    F: FnOnce(Loaded, Box<dyn Fn() -> Vec<String> + Send>) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let deadline = Instant::now() + options.budget;
    phase::enter(format!("waiting for another render to finish before {target_path}"));
    let _turn = tokio::time::timeout(remaining(deadline), RENDER_LOCK.lock()).await.map_err(|_| attempt_timeout_error(options.budget))?;
    let target_key = canonical_map_key(target_path)?;
    let target_url = encoded_project_url(target_path);
    phase::enter(format!("opening a background page for {target_path}"));
    let context = browser.send("Target.createBrowserContext", json!({}), None).await?;
    let context_id = context.get("browserContextId").and_then(Value::as_str).ok_or_else(|| anyhow!("Target.createBrowserContext returned no id"))?.to_string();
    let outcome = async {
        let created = browser.send("Target.createTarget", json!({ "url": "about:blank", "browserContextId": context_id, "background": true }), None).await?;
        let target_id = created.get("targetId").and_then(Value::as_str).ok_or_else(|| anyhow!("Target.createTarget returned no targetId"))?.to_string();
        let page = browser.attach(&target_id).await?;
        let rendered = async {
            let attached = browser.send("Target.attachToTarget", json!({ "targetId": target_id, "flatten": true }), None).await?;
            let session = attached.get("sessionId").and_then(Value::as_str).ok_or_else(|| anyhow!("Target.attachToTarget returned no sessionId"))?.to_string();
            let state = Arc::new(Mutex::new(RouteState::default()));
            let router = Router { assets, target_key, target_url: target_url.clone(), main_frame: target_id.clone(), state: state.clone() };
            let task = spawn_router(browser.clone(), session.clone(), router);
            let result = async {
                browser.send("Network.enable", json!({}), Some(&session)).await?;
                browser.send("Network.setBypassServiceWorker", json!({ "bypass": true }), Some(&session)).await?;
                browser.send("Fetch.enable", json!({ "patterns": [{ "urlPattern": "*" }] }), Some(&session)).await?;
                let listed = state.clone();
                let missing: Box<dyn Fn() -> Vec<String> + Send> =
                    Box::new(move || listed.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).missing.clone());
                let callback = |loaded| f(loaded, missing);
                match tokio::time::timeout(remaining(deadline), render_on(&page, &state, target_path, &target_url, options, deadline, callback)).await {
                    Ok(result) => result,
                    Err(_) => Err(attempt_timeout_error(options.budget)),
                }
            }
            .await;
            task.abort();
            result
        }
        .await;
        let reason = if rendered.is_ok() { "preview-complete" } else { "preview-error" };
        phase::enter(format!("closing the page of {target_path}"));
        if tokio::time::timeout(MAX_CLOSE, close_page(&page, reason, None)).await.is_err() {
            log_event("page.close_abandoned", json!({ "reason": "bounded-timeout" }));
        }
        rendered
    }
    .await;
    if let Err(error) = tokio::time::timeout(MAX_CLOSE, browser.send("Target.disposeBrowserContext", json!({ "browserContextId": context_id }), None))
        .await
        .map_err(|_| anyhow!("timed out"))
        .and_then(|result| result)
    {
        log_event("context.close_failed", json!({ "error": format!("{error:#}") }));
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::read::assets::Asset;

    #[test]
    fn validates_clips() {
        assert_eq!(validate_clip(None).unwrap(), None);
        assert_eq!(
            validate_clip(Some(&json!({ "x": 0, "y": 10, "width": 800, "height": 600 }))).unwrap(),
            Some(Clip { x: 0.0, y: 10.0, width: 800.0, height: 600.0 })
        );
        for clip in [
            json!(null),
            json!([0, 0, 1, 1]),
            json!({ "x": -1, "y": 0, "width": 1, "height": 1 }),
            json!({ "x": 0, "y": 0, "width": 0, "height": 1 }),
            json!({ "x": 0, "y": 0, "width": "10", "height": 1 }),
            json!({ "x": 9_999, "y": 0, "width": 2, "height": 1 }),
            json!({ "x": 0, "y": 19_999, "width": 1, "height": 2 }),
            json!({ "x": 0, "y": 0, "width": 10_000, "height": 4_001 }),
        ] {
            assert!(validate_clip(Some(&clip)).is_err(), "{clip}");
        }
        assert!(validate_clip(Some(&json!({ "x": 0, "y": 0, "width": 10_000, "height": 4_000 }))).is_ok());
    }

    #[test]
    fn normalizes_viewports() {
        assert_eq!(normalize_viewport(None, None), (1440, 900));
        assert_eq!(normalize_viewport(Some(&json!(100)), Some(&json!(5000))), (320, 2160));
        assert_eq!(normalize_viewport(Some(&json!(1024.7)), Some(&json!("800"))), (1024, 900));
        assert_eq!(normalize_viewport(Some(&json!(0)), Some(&json!(-3))), (1440, 900));
    }

    #[test]
    fn plans_captures_within_caps() {
        let full = capture_plan(&json!({ "width": 1440, "height": 3000 }), (1440, 900), None);
        assert_eq!(full.captured_size, json!({ "width": 1440, "height": 3000 }));
        assert!(!full.truncated);
        let tall = capture_plan(&json!({ "width": 1440, "height": 50_000 }), (1440, 900), None);
        assert_eq!(tall.captured_size, json!({ "width": 1440, "height": 20_000 }));
        assert!(tall.truncated);
        let wide = capture_plan(&json!({ "width": 12_000, "height": 15_000 }), (1440, 900), None);
        assert_eq!(wide.captured_size, json!({ "width": 10_000, "height": 4_000 }));
        assert!(wide.truncated);
        let empty = capture_plan(&json!({ "width": 0, "height": null }), (1280, 800), None);
        assert_eq!(empty.captured_size, json!({ "width": 1280, "height": 800 }));
        let clip = Clip { x: 5.0, y: 5.0, width: 100.5, height: 50.0 };
        let clipped = capture_plan(&json!({ "width": 10, "height": 10 }), (1440, 900), Some(clip));
        assert_eq!(clipped.captured_size, json!({ "width": 100.5, "height": 50 }));
        assert_eq!(clipped.clip, clip);
        assert!(!clipped.truncated);
    }

    #[test]
    fn names_the_requests_a_load_waits_for() {
        assert_eq!(loading_step("Main.dc.html", true, vec![]), "waiting for network idle on Main.dc.html");
        assert_eq!(
            loading_step("Main.dc.html", false, vec!["https://cdn.example/b.png"]),
            "waiting for Main.dc.html to finish loading (1 request in flight: https://cdn.example/b.png)"
        );
        let long = format!("https://cdn.example/{}", "x".repeat(200));
        let step = loading_step("a.html", true, vec!["https://e.example/d", &long, "https://e.example/c", "https://e.example/a"]);
        assert_eq!(
            step,
            format!(
                "waiting for network idle on a.html (4 requests in flight: https://cdn.example/{}…, https://e.example/a, https://e.example/c, 1 more)",
                "x".repeat(100)
            )
        );
    }

    #[test]
    fn encodes_project_urls_per_segment() {
        assert_eq!(encoded_project_url("pages/a b#1.html"), format!("{PREVIEW_ORIGIN}/pages/a%20b%231.html"));
    }

    fn router(assets: Assets, target: &str) -> Router {
        Router {
            assets: Arc::new(assets),
            target_key: canonical_map_key(target).unwrap(),
            target_url: encoded_project_url(target),
            main_frame: "MAIN".into(),
            state: Arc::default(),
        }
    }

    #[test]
    fn routes_preview_requests() {
        let mut assets = Assets::default();
        for (path, content_type) in [("index.html", "text/html"), ("a b.css", "text/css")] {
            assets.insert(path.into(), Asset { path: path.into(), bytes: path.as_bytes().to_vec(), content_type: content_type.into() });
        }
        let router = router(assets, "index.html");
        let target = format!("{PREVIEW_ORIGIN}/index.html");
        assert!(matches!(router.answer(&target, "Document", "MAIN"), Answer::Serve { ref content_type, .. } if content_type == "text/html"));
        assert!(matches!(router.answer(&format!("{PREVIEW_ORIGIN}/a%20b.css?v=1"), "Stylesheet", "MAIN"), Answer::Serve { .. }));
        assert_eq!(router.answer(&format!("{PREVIEW_ORIGIN}/img/missing.png"), "Image", "MAIN"), Answer::NotFound);
        assert_eq!(router.answer(&format!("{PREVIEW_ORIGIN}/missing.js"), "Script", "MAIN"), Answer::NotFound);
        assert_eq!(router.answer(&format!("{PREVIEW_ORIGIN}/data.json"), "Fetch", "MAIN"), Answer::NotFound);
        assert_eq!(router.answer("https://fonts.example/a.woff2", "Font", "MAIN"), Answer::Continue);
        assert_eq!(router.answer("https://elsewhere.example/", "Document", "MAIN"), Answer::Abort);
        assert_eq!(router.answer("https://elsewhere.example/", "Document", "IFRAME"), Answer::Continue);
        let state = router.state.lock().unwrap();
        assert_eq!(state.fatal_missing, ["missing.js"]);
        assert_eq!(state.missing, ["img/missing.png", "data.json"]);
    }

    #[test]
    fn missing_target_is_fatal() {
        let router = router(Assets::default(), "index.html");
        assert_eq!(router.answer(&format!("{PREVIEW_ORIGIN}/index.html"), "Document", "MAIN"), Answer::NotFound);
        assert_eq!(router.state.lock().unwrap().fatal_missing, ["index.html"]);
        assert_eq!(missing_assets_error(&["a.css".into(), "b.js".into()]).to_string(), "design_preview: missing referenced project assets: a.css, b.js");
    }

    #[test]
    fn temporary_files_and_formats() {
        let tmp = tmp_path(Path::new("/out/index.html.png"));
        let name = tmp.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with(&format!("index.html.tmp-{}-", std::process::id())) && name.ends_with("-1.png"), "{name}");
        assert_eq!(image_format(Path::new("/x/.thumbnail.jpg")), "jpeg");
        assert_eq!(image_format(Path::new("/x/a.png")), "png");
    }
}
