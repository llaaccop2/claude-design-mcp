//! Design review tools: `design_measure` (layout facts of one rendered board), `design_annotate`
//! (a review sheet with findings boxed on the real elements, optionally posted as Claude Design
//! comments) and the comment tools in [`comments`].

mod anchors;
mod comments;
mod scripts;
mod sheet;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde_json::{Value, json};

use super::Ctx;
use super::generate::requests::create_comment;
use super::generate::send_request;
use super::phase::{self, bounded};
use super::read::assets::{Asset, Assets, canonical_map_key, load_artifact_assets, load_local_assets};
use super::read::on_rpc;
use super::read::preview::{PREVIEW_TIMEOUT, board_viewport, canonical_assets, path_text, render_limit, resolve_dir};
use super::read::render::{Clip, Loaded, RenderOptions, capture, capture_plan, normalize_viewport, with_rendered_page};
use crate::api::Scoped;
use crate::artifacts::{get_manifest, resolve_design};
use crate::cdp::Browser;
use crate::util::{arg_bool, arg_str, env_ms, expand_home};
pub use comments::{design_comment, design_comment_resolve, design_comments};
use scripts::{MEASURE, OVERLAY, RESOLVE, call};
use sheet::{DEFAULT_MAX_WIDTH, LegendItem, SheetBoard, layout, legend_order, sheet_html};

const LIST_CAP: usize = 40;
const MAX_BOARD_HEIGHT: i64 = 20_000;
const SCAN_CAP: usize = 6000;
static DATA_PROPS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"data-props\s*=\s*(?:'([^']*)'|"([^"]*)")"#).unwrap());

/// Where a board's document comes from.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Source {
    /// A file of the design (`projectId`/`name`), its path below `project/`.
    Artifact(String),
    /// A local HTML file; its folder is served with it (`support.js`, `ds/`, images).
    Local(PathBuf),
}

/// One board as requested: `{ path | file, label?, width?, height?, theme? }`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BoardSpec {
    pub source: Source,
    pub label: String,
    pub width: Option<f64>,
    pub height: Option<f64>,
    pub theme: Option<String>,
}

fn file_stem(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    base.strip_suffix(".dc.html").or_else(|| base.strip_suffix(".html")).or_else(|| base.strip_suffix(".htm")).unwrap_or(base).to_string()
}

fn positive(value: &Value, key: &str) -> Result<Option<f64>> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(number) => match number.as_f64() {
            Some(number) if number.is_finite() && number >= 1.0 => Ok(Some(number)),
            _ => bail!("{key} must be a positive number"),
        },
    }
}

impl BoardSpec {
    pub fn parse(value: &Value) -> Result<BoardSpec> {
        let source = match (arg_str(value, "path"), arg_str(value, "file")) {
            (Some(path), None) => Source::Artifact(path.strip_prefix("project/").unwrap_or(path).to_string()),
            (None, Some(file)) => Source::Local(expand_home(file)),
            _ => bail!("a board needs exactly one of path (a file of the design) or file (a local HTML file)"),
        };
        let theme = match arg_str(value, "theme") {
            None => None,
            Some(theme @ ("light" | "dark")) => Some(theme.to_string()),
            Some(other) => bail!("theme must be light or dark, not {other}"),
        };
        let label = match arg_str(value, "label") {
            Some(label) => label.to_string(),
            None => file_stem(&match &source {
                Source::Artifact(path) => path.clone(),
                Source::Local(file) => file.to_string_lossy().into_owned(),
            }),
        };
        Ok(BoardSpec { source, label, width: positive(value, "width")?, height: positive(value, "height")?, theme })
    }

    /// Names a finding may use for this board: its label, path or file, and the file's base name.
    fn names(&self) -> Vec<String> {
        let source = match &self.source {
            Source::Artifact(path) => path.clone(),
            Source::Local(file) => file.to_string_lossy().into_owned(),
        };
        let base = source.rsplit(['/', '\\']).next().unwrap_or(&source).to_string();
        vec![self.label.clone(), source, base]
    }

    fn describe(&self) -> Value {
        match &self.source {
            Source::Artifact(path) => json!({ "path": path }),
            Source::Local(file) => json!({ "file": path_text(file) }),
        }
    }
}

/// The `$preview` size a `.dc.html` declares in `data-props`, e.g. `{"$preview":{"width":390,"height":844}}`.
pub(crate) fn preview_size(html: &str) -> Option<(f64, f64)> {
    DATA_PROPS.captures_iter(html).find_map(|found| {
        let raw = found.get(1).or_else(|| found.get(2))?.as_str();
        let text = raw.replace("&quot;", "\"").replace("&#39;", "'").replace("&apos;", "'").replace("&amp;", "&");
        let props: Value = serde_json::from_str(&text).ok()?;
        let size = props.get("$preview")?;
        Some((size.get("width")?.as_f64()?, size.get("height")?.as_f64()?))
    })
}

/// A board ready to render: its served files, document key and viewport.
pub(crate) struct Board {
    pub spec: BoardSpec,
    pub assets: Arc<Assets>,
    pub key: String,
    pub viewport: (i64, i64),
}

impl Board {
    fn options(&self) -> RenderOptions {
        RenderOptions {
            viewport: self.viewport,
            clip: None,
            suffix: self.spec.theme.as_ref().map(|theme| format!("?theme={theme}")).unwrap_or_default(),
            budget: PREVIEW_TIMEOUT,
            full_page: false,
        }
    }

    /// The design file this board shows, for comment anchors (`None` for a local file).
    fn artifact_file(&self) -> Option<&str> {
        matches!(self.spec.source, Source::Artifact(_)).then_some(self.key.as_str())
    }

    fn size(&self) -> (f64, f64) {
        (self.viewport.0 as f64, self.viewport.1 as f64)
    }
}

/// Load what the boards need: the design's files once (when any board is a design file) and each
/// local folder once. Returns the design's id, if any, and the boards in order.
pub(crate) async fn prepare_boards(scoped: &Scoped, args: &Value, specs: &[BoardSpec]) -> Result<(Option<String>, Vec<Board>)> {
    let mut project = None;
    let mut design_assets: Option<Arc<Assets>> = None;
    if specs.iter().any(|spec| matches!(spec.source, Source::Artifact(_))) {
        phase::enter("resolving the design");
        let design = resolve_design(scoped, arg_str(args, "projectId"), arg_str(args, "name")).await?;
        let project_id = design["projectId"].as_str().unwrap_or_default().to_string();
        phase::enter(format!("loading the files of design {project_id}"));
        let manifest = get_manifest(scoped, &project_id).await?;
        let (assets, _, _) = load_artifact_assets(&project_id, &manifest).await?;
        design_assets = Some(Arc::new(canonical_assets(&assets)?));
        project = Some(project_id);
    }
    let mut folders: HashMap<PathBuf, Arc<Assets>> = HashMap::new();
    let mut boards = Vec::with_capacity(specs.len());
    for spec in specs {
        let (assets, key) = match &spec.source {
            Source::Artifact(path) => {
                let assets = design_assets.clone().expect("design assets loaded");
                let key = canonical_map_key(path)?;
                if assets.get(&key).is_none() {
                    bail!("{path} is not a file of the design");
                }
                (assets, key)
            }
            Source::Local(file) => {
                let folder = std::path::absolute(file)?.parent().map(Path::to_path_buf).unwrap_or_default();
                let key = canonical_map_key(&local_document_key(file)?)?;
                let assets = match folders.get(&folder) {
                    Some(assets) => assets.clone(),
                    None => {
                        phase::enter(format!("reading the files beside {}", file.display()));
                        let (assets, _) = load_local_assets(file).with_context(|| format!("cannot load {}", file.display()))?;
                        let assets = Arc::new(canonical_assets(&assets)?);
                        folders.insert(folder, assets.clone());
                        assets
                    }
                };
                (assets, key)
            }
        };
        let html = assets.get(&key).map(|asset| String::from_utf8_lossy(&asset.bytes).into_owned());
        let (width, height) = board_viewport(&json!({ "width": spec.width, "height": spec.height }), html.as_deref());
        // A board is captured whole, so a tall board (a states sheet) keeps its height up to the
        // capture cap instead of the preview's 2160px viewport cap.
        let tall = spec.height.or_else(|| html.as_deref().and_then(preview_size).map(|size| size.1)).unwrap_or(0.0);
        let viewport = (width, if tall > height as f64 { (tall.floor() as i64).min(MAX_BOARD_HEIGHT) } else { height });
        boards.push(Board { spec: spec.clone(), assets, key, viewport });
    }
    Ok((project, boards))
}

fn local_document_key(file: &Path) -> Result<String> {
    file.file_name().map(|name| name.to_string_lossy().into_owned()).ok_or_else(|| anyhow!("not a file: {}", file.display()))
}

/// Render one board and run `f` on the loaded page.
async fn render_board<T, F, Fut>(browser: &Arc<Browser>, board: &Board, f: F) -> Result<T>
where
    F: FnOnce(Loaded, Box<dyn Fn() -> Vec<String> + Send>) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let label = board.spec.label.clone();
    with_rendered_page(browser, board.assets.clone(), &board.key, &board.options(), f).await.with_context(|| format!("board {label}"))
}

/// `design_measure`: render one board and report the layout facts a design critic counts.
pub async fn design_measure(args: Value, ctx: Ctx) -> Result<Value> {
    let spec = BoardSpec::parse(&args)?;
    let args = &args;
    let spec = &spec;
    let work = on_rpc(&ctx, |scoped| async move {
        let (project_id, boards) = prepare_boards(&scoped, args, std::slice::from_ref(spec)).await?;
        let board = &boards[0];
        let (mut facts, missing) = render_board(scoped.page.browser(), board, |loaded, missing| async move {
            phase::enter(format!("measuring board {}", board.spec.label));
            let facts = loaded.page.evaluate_with_timeout(&call(MEASURE, &json!({ "cap": LIST_CAP, "scan": SCAN_CAP })), loaded.remaining()).await?;
            Ok((facts, missing()))
        })
        .await?;
        let mut result = json!({ "board": board.spec.label, "source": board.spec.describe(), "projectId": project_id });
        if let (Value::Object(result), Value::Object(facts)) = (&mut result, &mut facts) {
            result.append(facts);
        }
        if !missing.is_empty() {
            result["missingAssets"] = json!(missing);
        }
        Ok(result)
    });
    bounded("design_measure", render_limit(1), work).await
}

/// One finding as requested.
#[derive(Clone, Debug, PartialEq)]
struct Finding {
    n: String,
    boards: Vec<usize>,
    /// The resolver target: `{ selector }`, `{ text }`, `{ rect: { x, y, w, h } }` or `{ point: { x, y } }`.
    target: Value,
    all: bool,
    note: String,
    severity: Option<String>,
}

/// The JavaScript `String(n)` of a finding number.
fn number_text(value: Option<&Value>) -> Result<String> {
    match value {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.trim().to_string()),
        Some(Value::Number(number)) => Ok(match number.as_f64() {
            Some(float) if float.fract() == 0.0 && float.abs() < 1e15 => format!("{}", float as i64),
            _ => number.to_string(),
        }),
        _ => bail!("each finding needs n (a number or short label)"),
    }
}

/// A finding or comment target, as the resolver takes it.
pub(crate) fn parse_target(value: Option<&Value>) -> Result<Value> {
    let invalid = || anyhow!("target must be {{selector}}, {{text}}, {{rect: {{x, y, w, h}}}} or {{point: {{x, y}}}}");
    let target = value.and_then(Value::as_object).ok_or_else(invalid)?;
    let number = |object: &Value, key: &str| object.get(key).and_then(Value::as_f64).filter(|number| number.is_finite());
    if let Some(selector) = target.get("selector").and_then(Value::as_str).filter(|text| !text.trim().is_empty()) {
        return Ok(json!({ "selector": selector }));
    }
    if let Some(text) = target.get("text").and_then(Value::as_str).filter(|text| !text.trim().is_empty()) {
        return Ok(json!({ "text": text }));
    }
    if let Some(rect) = target.get("rect") {
        let (Some(x), Some(y), Some(w), Some(h)) = (number(rect, "x"), number(rect, "y"), number(rect, "w"), number(rect, "h")) else { return Err(invalid()) };
        if w < 0.0 || h < 0.0 {
            return Err(invalid());
        }
        return Ok(json!({ "rect": { "x": x, "y": y, "w": w, "h": h } }));
    }
    if let Some(point) = target.get("point") {
        let (Some(x), Some(y)) = (number(point, "x"), number(point, "y")) else { return Err(invalid()) };
        return Ok(json!({ "point": { "x": x, "y": y } }));
    }
    Err(invalid())
}

fn board_index(specs: &[BoardSpec], name: &str) -> Result<usize> {
    specs
        .iter()
        .position(|spec| spec.names().iter().any(|candidate| candidate == name))
        .ok_or_else(|| anyhow!("unknown board {name}: use a board label, path or file"))
}

fn parse_findings(value: Option<&Value>, specs: &[BoardSpec]) -> Result<Vec<Finding>> {
    let Some(items) = value.and_then(Value::as_array) else { bail!("findings must be an array") };
    items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let context = || format!("finding {}", index + 1);
            let n = number_text(item.get("n")).with_context(context)?;
            let boards = match item.get("board") {
                Some(Value::String(name)) => vec![board_index(specs, name).with_context(context)?],
                Some(Value::Array(names)) if !names.is_empty() => names
                    .iter()
                    .map(|name| name.as_str().ok_or_else(|| anyhow!("board names are strings")).and_then(|name| board_index(specs, name)))
                    .collect::<Result<Vec<_>>>()
                    .with_context(context)?,
                None | Some(Value::Null) if specs.len() == 1 => vec![0],
                _ => bail!("{}: board must name one of the boards (or a list of them)", context()),
            };
            let note = arg_str(item, "note").ok_or_else(|| anyhow!("{}: note is required", context()))?.to_string();
            let severity = match arg_str(item, "severity") {
                None => None,
                Some(severity @ ("P0" | "P1" | "P2")) => Some(severity.to_string()),
                Some(other) => bail!("{}: severity must be P0, P1 or P2, not {other}", context()),
            };
            Ok(Finding { n, boards, target: parse_target(item.get("target")).with_context(context)?, all: arg_bool(item, "all") == Some(true), note, severity })
        })
        .collect()
}

/// Vertical guide lines per board: `[{ board, x, label? }]`.
fn parse_guides(value: Option<&Value>, specs: &[BoardSpec]) -> Result<Vec<Vec<Value>>> {
    let mut guides = vec![Vec::new(); specs.len()];
    let Some(items) = value.filter(|value| !value.is_null()) else { return Ok(guides) };
    let Some(items) = items.as_array() else { bail!("guides must be an array") };
    for item in items {
        let x = item.get("x").and_then(Value::as_f64).filter(|x| x.is_finite()).ok_or_else(|| anyhow!("each guide needs a numeric x"))?;
        let indexes = match item.get("board").and_then(Value::as_str) {
            Some(name) => vec![board_index(specs, name)?],
            None => (0..specs.len()).collect(),
        };
        for index in indexes {
            guides[index].push(json!({ "x": x, "label": arg_str(item, "label") }));
        }
    }
    Ok(guides)
}

/// What the resolver found for one finding on one board, split into matches inside the board's
/// view (drawn) and outside it.
#[derive(Clone, Debug, PartialEq)]
struct Located {
    finding: usize,
    board: usize,
    inside: Vec<Value>,
    outside: usize,
    error: Option<String>,
}

fn in_view(found: &Value, viewport: (f64, f64)) -> bool {
    let number = |key: &str| found.get(key).and_then(Value::as_f64).unwrap_or(0.0);
    let (x, y, w, h) = (number("x"), number("y"), number("w"), number("h"));
    x < viewport.0 && y < viewport.1 && x + w > 0.0 && y + h > 0.0 || (w == 0.0 && h == 0.0 && x >= 0.0 && y >= 0.0 && x <= viewport.0 && y <= viewport.1)
}

/// Split resolver output (`[{ key, matches?, error? }]`, `key` = finding index) per finding.
fn locate(resolved: &Value, board: usize, viewport: (f64, f64)) -> Vec<Located> {
    resolved
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let finding = item.get("key").and_then(Value::as_u64)? as usize;
                    let matches = item.get("matches").and_then(Value::as_array).cloned().unwrap_or_default();
                    let (inside, outside): (Vec<Value>, Vec<Value>) = matches.into_iter().partition(|found| in_view(found, viewport));
                    Some(Located { finding, board, inside, outside: outside.len(), error: item.get("error").and_then(Value::as_str).map(str::to_string) })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Overlay boxes for one board: every match boxed, the first one numbered.
fn overlay_boxes(located: &[Located], findings: &[Finding]) -> Vec<Value> {
    let mut boxes = Vec::new();
    for entry in located {
        for (index, found) in entry.inside.iter().enumerate() {
            let number = |key: &str| found.get(key).and_then(Value::as_f64).unwrap_or(0.0);
            let mut item = json!({ "x": number("x"), "y": number("y"), "w": number("w"), "h": number("h") });
            if index == 0 {
                item["label"] = json!(findings[entry.finding].n);
            }
            boxes.push(item);
        }
    }
    boxes
}

/// Why a finding was not drawn on a board, or `None` when it was.
fn missing_reason(entry: &Located) -> Option<String> {
    if !entry.inside.is_empty() {
        return None;
    }
    Some(match (&entry.error, entry.outside) {
        (Some(error), _) => error.clone(),
        (None, 0) => "no element matched".into(),
        (None, outside) => format!("{outside} match(es) outside the board view"),
    })
}

/// The point a comment pin marks on a match: its top-right corner (the point itself for a point).
fn pin_point(found: &Value) -> (f64, f64) {
    let number = |key: &str| found.get(key).and_then(Value::as_f64).unwrap_or(0.0);
    (number("x") + number("w"), number("y"))
}

/// `label › tag "text"` for a comment on a match.
fn match_label(board: &str, found: &Value) -> String {
    let tag = found.get("tag").and_then(Value::as_str).unwrap_or_default();
    let text = found.get("text").and_then(Value::as_str).unwrap_or_default();
    match (tag.is_empty(), text.is_empty()) {
        (true, _) => board.to_string(),
        (false, true) => format!("{board} › {tag}"),
        (false, false) => format!("{board} › {tag} \"{}\"", anchors::truncate(text, 40)),
    }
}

fn comment_text(finding: &Finding) -> String {
    match &finding.severity {
        Some(severity) => format!("{}. [{severity}] {}", finding.n, finding.note),
        None => format!("{}. {}", finding.n, finding.note),
    }
}

/// `design_annotate`: render each board, box every finding on its real elements (with numbered
/// circles and dashed guides), compose one review sheet PNG and, with `postComments`, pin each
/// finding as a Claude Design comment on the same element.
pub async fn design_annotate(args: Value, ctx: Ctx) -> Result<Value> {
    let specs = match args.get("boards").and_then(Value::as_array) {
        Some(boards) if !boards.is_empty() => boards.iter().map(BoardSpec::parse).collect::<Result<Vec<_>>>()?,
        _ => bail!("boards must be a non-empty array"),
    };
    let findings = parse_findings(args.get("findings"), &specs)?;
    let guides = parse_guides(args.get("guides"), &specs)?;
    let out = resolve_dir(arg_str(&args, "out").ok_or_else(|| anyhow!("out (the PNG to write) is required"))?);
    let post = arg_bool(&args, "postComments") == Some(true);
    if post && !specs.iter().any(|spec| matches!(spec.source, Source::Artifact(_))) {
        bail!("postComments needs boards that are files of a design (path, with projectId or name)");
    }
    let max_width = args.get("maxWidth").and_then(Value::as_f64).filter(|width| width.is_finite()).unwrap_or(DEFAULT_MAX_WIDTH).clamp(960.0, 3840.0);
    let columns = args.get("columns").and_then(Value::as_u64).map(|columns| columns as usize);
    // Thread ids are chosen once, so a retried call posts to the same threads.
    let thread_ids: Vec<String> = findings.iter().map(|_| uuid::Uuid::new_v4().to_string()).collect();
    let plan = AnnotatePlan { specs, findings, guides, out, post, max_width, columns, thread_ids };
    let limit = annotate_limit(&plan);
    let (args, plan) = (&args, &plan);
    bounded("design_annotate", limit, on_rpc(&ctx, |scoped| annotate_on(scoped, args, plan))).await
}

/// Every board and the sheet are rendered; posting comments adds one request time per finding.
fn annotate_limit(plan: &AnnotatePlan) -> Duration {
    let comments = if plan.post { Duration::from_millis(env_ms("CLAUDE_DESIGN_RPC_TIMEOUT_MS", 30_000)) * plan.findings.len() as u32 } else { Duration::ZERO };
    render_limit(plan.specs.len() + 1) + comments
}

struct AnnotatePlan {
    specs: Vec<BoardSpec>,
    findings: Vec<Finding>,
    guides: Vec<Vec<Value>>,
    out: PathBuf,
    post: bool,
    max_width: f64,
    columns: Option<usize>,
    thread_ids: Vec<String>,
}

async fn annotate_on(scoped: Scoped, args: &Value, plan: &AnnotatePlan) -> Result<Value> {
    let (project_id, boards) = prepare_boards(&scoped, args, &plan.specs).await?;
    let browser = scoped.page.browser().clone();
    let mut images = Vec::with_capacity(boards.len());
    let mut located = Vec::new();
    for (index, board) in boards.iter().enumerate() {
        let targets: Vec<Value> = plan
            .findings
            .iter()
            .enumerate()
            .filter(|(_, finding)| finding.boards.contains(&index))
            .map(|(key, finding)| {
                let mut target = finding.target.clone();
                target["key"] = json!(key);
                target["all"] = json!(finding.all);
                target
            })
            .collect();
        let size = board.size();
        let guides = &plan.guides[index];
        let findings = &plan.findings;
        let label = &board.spec.label;
        let (found, image) = render_board(&browser, board, |loaded, _| async move {
            phase::enter(format!("locating the findings on board {label}"));
            let resolved = loaded.page.evaluate_with_timeout(&call(RESOLVE, &json!({ "targets": targets })), loaded.remaining()).await?;
            let found = locate(&resolved, index, size);
            let boxes = overlay_boxes(&found, findings);
            loaded.page.evaluate_with_timeout(&call(OVERLAY, &json!({ "boxes": boxes, "guides": guides })), loaded.remaining()).await?;
            tokio::time::sleep(Duration::from_millis(150)).await;
            phase::enter(format!("capturing board {label}"));
            let image = capture(&loaded.page, "png", Clip { x: 0.0, y: 0.0, width: size.0, height: size.1 }, loaded.remaining()).await?;
            Ok((found, image))
        })
        .await?;
        images.push(image);
        located.extend(found);
    }

    let sizes: Vec<(f64, f64)> = boards.iter().map(Board::size).collect();
    let sheet_layout = layout(&sizes, plan.max_width, plan.columns);
    let sheet_boards: Vec<SheetBoard> = boards
        .iter()
        .enumerate()
        .map(|(index, board)| SheetBoard {
            label: board.spec.label.clone(),
            width: board.size().0,
            height: board.size().1,
            image: format!("board-{}.png", index + 1),
        })
        .collect();
    let mut legend: Vec<LegendItem> = plan
        .findings
        .iter()
        .enumerate()
        .map(|(index, finding)| LegendItem {
            n: finding.n.clone(),
            note: finding.note.clone(),
            severity: finding.severity.clone(),
            missing_on: located
                .iter()
                .filter(|entry| entry.finding == index && missing_reason(entry).is_some())
                .map(|entry| boards[entry.board].spec.label.clone())
                .collect(),
        })
        .collect();
    legend_order(&mut legend);
    let title = arg_str(args, "title").unwrap_or("Design review");
    let legend_title = arg_str(args, "legendTitle").unwrap_or(sheet::wording(title).legend_title);
    let html = sheet_html(title, legend_title, &sheet_boards, &legend, &sheet_layout);
    let mut assets = Assets::default();
    assets.insert("sheet.html".into(), Asset { path: "sheet.html".into(), bytes: html.into_bytes(), content_type: "text/html".into() });
    for (board, image) in sheet_boards.iter().zip(images) {
        assets.insert(board.image.clone(), Asset { path: board.image.clone(), bytes: image, content_type: "image/png".into() });
    }
    let options = RenderOptions {
        viewport: normalize_viewport(Some(&json!(sheet_layout.width)), Some(&json!(900))),
        clip: None,
        suffix: String::new(),
        budget: PREVIEW_TIMEOUT,
        full_page: false,
    };
    let out = plan.out.clone();
    let captured = with_rendered_page(&browser, Arc::new(assets), "sheet.html", &options, |loaded, _| async move {
        phase::enter("capturing the review sheet");
        let capture_plan = capture_plan(&loaded.page_size, options.viewport, None);
        let image = capture(&loaded.page, "png", capture_plan.clip, loaded.remaining()).await?;
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&out, image).with_context(|| format!("cannot write {}", out.display()))?;
        Ok(capture_plan.captured_size)
    })
    .await
    .context("review sheet")?;

    let mut results = Vec::new();
    let mut unresolved = Vec::new();
    for entry in &located {
        let finding = &plan.findings[entry.finding];
        let board = &boards[entry.board];
        let mut item = json!({ "n": finding.n, "board": board.spec.label, "located": entry.inside.len() });
        if entry.outside > 0 {
            item["outsideView"] = json!(entry.outside);
        }
        item["matches"] = json!(
            entry
                .inside
                .iter()
                .map(|found| {
                    let mut found = found.clone();
                    if let Value::Object(object) = &mut found {
                        object.remove("anchor");
                    }
                    found
                })
                .collect::<Vec<_>>()
        );
        results.push(item);
        if let Some(reason) = missing_reason(entry) {
            unresolved.push(json!({ "n": finding.n, "board": board.spec.label, "target": finding.target, "reason": reason }));
        }
    }

    let mut result = json!({
        "image": path_text(&plan.out),
        "size": captured,
        "boards": boards.iter().map(|board| json!({ "label": board.spec.label, "source": board.spec.describe(), "viewport": { "width": board.viewport.0, "height": board.viewport.1 } })).collect::<Vec<_>>(),
        "findings": results,
        "unresolved": unresolved,
    });
    if let Some(project_id) = &project_id {
        result["projectId"] = json!(project_id);
    }
    if plan.post {
        phase::enter("posting the findings as comments");
        result["comments"] = post_findings(&scoped, project_id.as_deref().unwrap_or_default(), plan, &boards, &located).await;
    }
    Ok(result)
}

/// Post one comment per finding, pinned to its first located match on a design board.
async fn post_findings(scoped: &Scoped, project_id: &str, plan: &AnnotatePlan, boards: &[Board], located: &[Located]) -> Value {
    let mut posted = Vec::new();
    for (index, finding) in plan.findings.iter().enumerate() {
        let first = located.iter().find(|entry| entry.finding == index && !entry.inside.is_empty() && boards[entry.board].artifact_file().is_some());
        let Some(entry) = first else {
            let reason = if finding.boards.iter().all(|board| boards[*board].artifact_file().is_none()) { "local file board" } else { "target not found" };
            posted.push(json!({ "n": finding.n, "posted": false, "reason": reason }));
            continue;
        };
        let board = &boards[entry.board];
        let found = &entry.inside[0];
        let file = board.artifact_file().unwrap_or_default();
        let anchor = anchors::comment_anchor(
            file,
            board.size(),
            pin_point(found),
            found.get("anchor"),
            &match_label(&board.spec.label, found),
            &format!("{file}: {}", finding.note),
        );
        let request = create_comment(project_id, &plan.thread_ids[index], &comment_text(finding), anchor.clone());
        let mut item = json!({ "n": finding.n, "board": board.spec.label, "threadId": plan.thread_ids[index], "anchor": anchor["path"] });
        match send_request(scoped, &request).await {
            Ok(_) => item["posted"] = json!(true),
            Err(error) => {
                item["posted"] = json!(false);
                item["error"] = json!(format!("{error:#}"));
            }
        }
        posted.push(item);
    }
    Value::Array(posted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(value: Value) -> BoardSpec {
        BoardSpec::parse(&value).unwrap()
    }

    #[test]
    fn parses_board_specs() {
        let board = spec(json!({ "path": "project/Main.dc.html", "theme": "dark", "width": 390 }));
        assert_eq!(board.source, Source::Artifact("Main.dc.html".into()));
        assert_eq!((board.label.as_str(), board.width, board.height, board.theme.as_deref()), ("Main", Some(390.0), None, Some("dark")));
        let local = spec(json!({ "file": "/tmp/x/PickList-dark.dc.html", "label": "PickList · 다크" }));
        assert_eq!(local.names(), ["PickList · 다크", &path_text(Path::new("/tmp/x/PickList-dark.dc.html")), "PickList-dark.dc.html"]);
        assert!(BoardSpec::parse(&json!({ "path": "a", "file": "b" })).is_err());
        assert!(BoardSpec::parse(&json!({})).is_err());
        assert!(BoardSpec::parse(&json!({ "path": "a", "theme": "sepia" })).is_err());
        assert!(BoardSpec::parse(&json!({ "path": "a", "width": 0 })).is_err());
    }

    #[test]
    fn reads_declared_preview_sizes() {
        assert_eq!(preview_size(r#"<script type="text/x-dc" data-props='{"$preview":{"width":390,"height":844}}'>"#), Some((390.0, 844.0)));
        assert_eq!(preview_size(r#"<x data-props="{&quot;$preview&quot;:{&quot;height&quot;:900,&quot;width&quot;:1440}}">"#), Some((1440.0, 900.0)));
        assert_eq!(preview_size(r#"<x data-props='{"a":1}'>"#), None);
        assert_eq!(preview_size("<html></html>"), None);
    }

    #[test]
    fn parses_findings_and_targets() {
        let specs = vec![spec(json!({ "path": "A.dc.html", "label": "A" })), spec(json!({ "path": "B.dc.html", "label": "B" }))];
        let findings = parse_findings(
            Some(&json!([
                { "n": 1, "board": "A", "target": { "selector": ".x" }, "note": "one", "severity": "P0" },
                { "n": "2a", "board": ["A", "B.dc.html"], "target": { "text": "OK" }, "all": true, "note": "two" },
                { "n": 3.5, "board": "B", "target": { "rect": { "x": 1, "y": 2, "w": 3, "h": 4 } }, "note": "three" },
            ])),
            &specs,
        )
        .unwrap();
        assert_eq!(findings[0].n, "1");
        assert_eq!(findings[0].severity.as_deref(), Some("P0"));
        assert_eq!(findings[1].boards, vec![0, 1]);
        assert!(findings[1].all);
        assert_eq!(findings[2].n, "3.5");
        assert_eq!(findings[2].target, json!({ "rect": { "x": 1.0, "y": 2.0, "w": 3.0, "h": 4.0 } }));
        for bad in [
            json!([{ "n": 1, "board": "C", "target": { "text": "x" }, "note": "n" }]),
            json!([{ "n": 1, "board": "A", "target": {}, "note": "n" }]),
            json!([{ "n": 1, "board": "A", "target": { "text": "x" } }]),
            json!([{ "board": "A", "target": { "text": "x" }, "note": "n" }]),
            json!([{ "n": 1, "board": "A", "target": { "text": "x" }, "note": "n", "severity": "P3" }]),
            json!([{ "n": 1, "target": { "text": "x" }, "note": "n" }]),
        ] {
            assert!(parse_findings(Some(&bad), &specs).is_err(), "{bad}");
        }
        assert_eq!(parse_target(Some(&json!({ "point": { "x": 5, "y": 6 } }))).unwrap(), json!({ "point": { "x": 5.0, "y": 6.0 } }));
        assert!(parse_target(Some(&json!({ "rect": { "x": 0, "y": 0, "w": -1, "h": 1 } }))).is_err());
    }

    #[test]
    fn parses_guides_per_board() {
        let specs = vec![spec(json!({ "path": "A.dc.html" })), spec(json!({ "path": "B.dc.html" }))];
        let guides = parse_guides(Some(&json!([{ "board": "B", "x": 16, "label": "16" }, { "x": 8 }])), &specs).unwrap();
        assert_eq!(guides[0], vec![json!({ "x": 8.0, "label": null })]);
        assert_eq!(guides[1].len(), 2);
        assert!(parse_guides(Some(&json!([{ "board": "A" }])), &specs).is_err());
        assert_eq!(parse_guides(None, &specs).unwrap(), vec![Vec::<Value>::new(), Vec::new()]);
    }

    #[test]
    fn locates_matches_and_numbers_the_first() {
        let findings = parse_findings(
            Some(&json!([{ "n": 7, "target": { "text": "x" }, "note": "n", "all": true }, { "n": 8, "target": { "text": "y" }, "note": "m" }])),
            &[spec(json!({ "path": "A.dc.html" }))],
        )
        .unwrap();
        let resolved = json!([
            { "key": 0, "matches": [{ "x": 10, "y": 20, "w": 30, "h": 40 }, { "x": 10, "y": 900, "w": 30, "h": 40 }, { "x": 50, "y": 60, "w": 10, "h": 10 }] },
            { "key": 1, "matches": [] },
            { "key": 2, "error": "invalid selector: x" },
        ]);
        let located = locate(&resolved, 0, (390.0, 844.0));
        assert_eq!(located[0].inside.len(), 2);
        assert_eq!(located[0].outside, 1);
        let boxes = overlay_boxes(&located[..1], &findings);
        assert_eq!(boxes[0], json!({ "x": 10.0, "y": 20.0, "w": 30.0, "h": 40.0, "label": "7" }));
        assert!(boxes[1].get("label").is_none());
        assert_eq!(missing_reason(&located[0]), None);
        assert_eq!(missing_reason(&located[1]).as_deref(), Some("no element matched"));
        assert_eq!(missing_reason(&located[2]).as_deref(), Some("invalid selector: x"));
        let offscreen = locate(&json!([{ "key": 0, "matches": [{ "x": 0, "y": 900, "w": 5, "h": 5 }] }]), 0, (390.0, 844.0));
        assert_eq!(missing_reason(&offscreen[0]).as_deref(), Some("1 match(es) outside the board view"));
        let point = locate(&json!([{ "key": 0, "matches": [{ "x": 20, "y": 30, "w": 0, "h": 0 }] }]), 0, (390.0, 844.0));
        assert_eq!(point[0].inside.len(), 1);
        assert_eq!(pin_point(&point[0].inside[0]), (20.0, 30.0));
        assert_eq!(pin_point(&json!({ "x": 10, "y": 20, "w": 30, "h": 40 })), (40.0, 20.0));
    }

    #[test]
    fn labels_comments() {
        assert_eq!(match_label("Main", &json!({ "tag": "button", "text": "OK" })), "Main › button \"OK\"");
        assert_eq!(match_label("Main", &json!({ "tag": "div", "text": "" })), "Main › div");
        assert_eq!(match_label("Main", &json!({ "tag": null })), "Main");
        let finding = Finding { n: "3".into(), boards: vec![0], target: json!({}), all: false, note: "Fix".into(), severity: Some("P1".into()) };
        assert_eq!(comment_text(&finding), "3. [P1] Fix");
        assert_eq!(number_text(Some(&json!(2.0))).unwrap(), "2");
    }
}
