//! Claude Design comment anchors (see `docs/unofficial-api.md` §2.7).
//!
//! A comment's `anchor.path` is a CSS-like selector the Design canvas resolves. Its last segment
//! is `dc<kind><data>:nth-of-type(1)`, where `data` starts with a 12-hex hash of the board file:
//! `dca<hash><fx><fy>` is a point on a board and `<element path> > dce<hash><fx><fy>` a point on
//! an element, the element path being `#dc-root > tag:nth-of-type(n) > …` (at most 8 segments)
//! inside the board document. `fx`/`fy` are fractions written as four digits (0000–9999).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

static SEGMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9-]{0,23}:nth-of-type\([1-9][0-9]{0,3}\)$").unwrap());
static ID_SEGMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#[A-Za-z_][A-Za-z0-9_-]{0,31}$").unwrap());
static DC_SEGMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^dc[0-9a-z]*:nth-of-type\(").unwrap());
static LAST_SEGMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^dc([eancgbods])([0-9a-z]*):nth-of-type\(1\)$").unwrap());
const MAX_ELEMENT_SEGMENTS: usize = 8;
const MAX_PATH: usize = 1024;
const MAX_LABEL: usize = 120;
const MAX_DETAIL: usize = 500;

/// The canvas's 12-hex hash of a board file name (a 53-bit `cyrb53` over UTF-16 code units).
pub fn anchor_hash(text: &str) -> String {
    let mut h1: u32 = 0xDEAD_BEEF;
    let mut h2: u32 = 0x41C6_CE57;
    for unit in text.encode_utf16() {
        let unit = u32::from(unit);
        h1 = (h1 ^ unit).wrapping_mul(2_654_435_761);
        h2 = (h2 ^ unit).wrapping_mul(1_597_334_677);
    }
    h1 = (h1 ^ (h1 >> 16)).wrapping_mul(2_246_822_507) ^ (h2 ^ (h2 >> 13)).wrapping_mul(3_266_489_909);
    h2 = (h2 ^ (h2 >> 16)).wrapping_mul(2_246_822_507) ^ (h1 ^ (h1 >> 13)).wrapping_mul(3_266_489_909);
    let value = 4_294_967_296u64 * u64::from(h2 & 0x1F_FFFF) + u64::from(h1);
    let hex = format!("{value:014x}");
    hex[hex.len() - 12..].to_string()
}

/// A fraction clamped to 0–1 as four digits (`0.5` → `5000`); non-finite values are 0.5.
pub fn fraction(value: f64) -> String {
    let value = if value.is_finite() { value.clamp(0.0, 1.0) } else { 0.5 };
    format!("{:04}", (value * 9999.0).round() as u32)
}

fn clamp01(value: f64) -> f64 {
    if value.is_finite() { value.clamp(0.0, 1.0) } else { 0.5 }
}

/// Whether an element path (`#dc-root > div:nth-of-type(1) > …`) is one the canvas accepts.
pub fn valid_element_path(path: &str) -> bool {
    let segments: Vec<&str> = path.split(" > ").collect();
    !segments.is_empty()
        && segments.len() <= MAX_ELEMENT_SEGMENTS
        && segments
            .iter()
            .enumerate()
            .all(|(index, segment)| (SEGMENT.is_match(segment) && !DC_SEGMENT.is_match(segment)) || (index == 0 && ID_SEGMENT.is_match(segment)))
}

/// A point on a board: `dca<hash><fx><fy>:nth-of-type(1)`.
pub fn board_anchor_path(file: &str, fx: f64, fy: f64) -> String {
    format!("dca{}{}{}:nth-of-type(1)", anchor_hash(file), fraction(fx), fraction(fy))
}

/// A point on an element of a board, or `None` when the element path is not one the canvas takes.
pub fn element_anchor_path(element_path: &str, file: &str, fx: f64, fy: f64) -> Option<String> {
    if !valid_element_path(element_path) {
        return None;
    }
    let path = format!("{element_path} > dce{}{}{}:nth-of-type(1)", anchor_hash(file), fraction(fx), fraction(fy));
    (path.len() <= MAX_PATH).then_some(path)
}

/// The board-file hash an anchor path points into (point, element, area anchors), if any.
pub fn anchor_file_hash(path: &str) -> Option<String> {
    let last = path.rsplit(" > ").next()?;
    let found = LAST_SEGMENT.captures(last)?;
    matches!(&found[1], "a" | "e" | "d" | "s" | "g").then(|| found[2].get(..12).map(str::to_string)).flatten().filter(|hash| hash.len() == 12)
}

/// A box in board CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn from_value(value: &Value) -> Option<Rect> {
        let number = |key: &str| value.get(key).and_then(Value::as_f64).filter(|number| number.is_finite());
        Some(Rect { x: number("x")?, y: number("y")?, w: number("w")?, h: number("h")? })
    }
}

/// Where a comment on a resolved target goes: the element anchor when the target sits in a
/// `#dc-root` document, else a point on the board. `point` is in board CSS pixels and `anchor` is
/// the resolver's `{ path, rect }` of the anchoring element.
pub fn comment_anchor(file: &str, board: (f64, f64), point: (f64, f64), anchor: Option<&Value>, label: &str, detail: &str) -> Value {
    let on_board = (clamp01(point.0 / board.0.max(1.0)), clamp01(point.1 / board.1.max(1.0)));
    let element = anchor.and_then(|anchor| {
        let rect = Rect::from_value(anchor.get("rect")?)?;
        let fx = clamp01((point.0 - rect.x) / rect.w.max(1.0));
        let fy = clamp01((point.1 - rect.y) / rect.h.max(1.0));
        Some((element_anchor_path(anchor.get("path")?.as_str()?, file, fx, fy)?, fx, fy))
    });
    let (path, pin) = match element {
        Some((path, fx, fy)) => (path, (fx, fy)),
        None => (board_anchor_path(file, on_board.0, on_board.1), on_board),
    };
    json!({
        "path": path,
        "x": on_board.0,
        "y": on_board.1,
        "pin": { "x": pin.0, "y": pin.1 },
        "label": truncate(label, MAX_LABEL),
        "detail": truncate(detail, MAX_DETAIL),
        "path_unreadable": true,
    })
}

/// At most `max` characters, with an ellipsis when cut.
pub fn truncate(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max { text.to_string() } else { format!("{}…", text.chars().take(max - 1).collect::<String>()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_board_files_like_the_canvas() {
        // Values read from anchors the web app wrote.
        assert_eq!(anchor_hash("Main.dc.html"), "15dd8cd198dd");
        assert_eq!(anchor_hash("Board.dc.html"), "7ef5c696f2de");
        assert_eq!(anchor_hash("").len(), 12);
    }

    #[test]
    fn writes_fractions_as_four_digits() {
        assert_eq!(fraction(0.5), "5000");
        assert_eq!(fraction(0.0), "0000");
        assert_eq!(fraction(1.0), "9999");
        assert_eq!(fraction(1.7), "9999");
        assert_eq!(fraction(-1.0), "0000");
        assert_eq!(fraction(f64::NAN), "5000");
        assert_eq!(fraction(0.25), "2500");
    }

    #[test]
    fn builds_board_and_element_anchors() {
        assert_eq!(board_anchor_path("Board.dc.html", 0.25, 0.5), "dca7ef5c696f2de25005000:nth-of-type(1)");
        let path = "#dc-root > div:nth-of-type(1) > div:nth-of-type(1) > button:nth-of-type(1)";
        assert_eq!(element_anchor_path(path, "Main.dc.html", 1.0, 0.0).unwrap(), format!("{path} > dce15dd8cd198dd99990000:nth-of-type(1)"));
        assert!(element_anchor_path("div:nth-of-type(1) > dcx:nth-of-type(1)", "a", 0.5, 0.5).is_none());
        assert!(element_anchor_path(&["div:nth-of-type(1)"; 9].join(" > "), "a", 0.5, 0.5).is_none());
        assert!(element_anchor_path("#dc-root > Div:nth-of-type(1)", "a", 0.5, 0.5).is_none());
        assert!(valid_element_path("#dc-root"));
    }

    #[test]
    fn reads_the_board_hash_of_an_anchor() {
        let captured = "#dc-root > div:nth-of-type(1) > button:nth-of-type(1) > dcfyt7on5n5w90033hy10000:nth-of-type(1) > dct:nth-of-type(8) > dce15dd8cd198dd65524938:nth-of-type(1)";
        assert_eq!(anchor_file_hash(captured).as_deref(), Some("15dd8cd198dd"));
        assert_eq!(anchor_file_hash("dca7ef5c696f2de25005000:nth-of-type(1)").as_deref(), Some("7ef5c696f2de"));
        assert_eq!(anchor_file_hash("dcp0123456789ab:nth-of-type(1) > dcc00000010000020:nth-of-type(1)"), None);
        assert_eq!(anchor_file_hash("div:nth-of-type(1)"), None);
    }

    #[test]
    fn anchors_comments_on_elements_or_the_board() {
        let anchor = json!({ "path": "#dc-root > div:nth-of-type(1)", "rect": { "x": 100, "y": 200, "w": 200, "h": 50 } });
        let value = comment_anchor("Main.dc.html", (390.0, 844.0), (300.0, 200.0), Some(&anchor), "Board › button", "note");
        assert_eq!(value["path"], "#dc-root > div:nth-of-type(1) > dce15dd8cd198dd99990000:nth-of-type(1)");
        assert_eq!(value["pin"], json!({ "x": 1.0, "y": 0.0 }));
        assert_eq!(value["path_unreadable"], true);
        let fallback = comment_anchor("Main.dc.html", (400.0, 800.0), (100.0, 200.0), None, "Board", "");
        assert_eq!(fallback["path"], "dca15dd8cd198dd25002500:nth-of-type(1)");
        assert_eq!((fallback["x"].as_f64(), fallback["y"].as_f64()), (Some(0.25), Some(0.25)));
        assert_eq!(truncate(&"가".repeat(130), 120).chars().count(), 120);
    }
}
