//! The review sheet: a title, the annotated boards in labelled columns and a two-column legend,
//! laid out here and drawn as an HTML page by the browser (so every script renders correctly).

use std::fmt::Write as _;

const MARGIN: f64 = 24.0;
const GAP_X: f64 = 20.0;
const GAP_Y: f64 = 20.0;
const LABEL_HEIGHT: f64 = 26.0;
const MIN_WIDTH: f64 = 960.0;
pub const DEFAULT_MAX_WIDTH: f64 = 2400.0;

/// One annotated board on the sheet; `image` is the asset key of its PNG.
#[derive(Clone, Debug)]
pub struct SheetBoard {
    pub label: String,
    pub width: f64,
    pub height: f64,
    pub image: String,
}

/// One legend line.
#[derive(Clone, Debug, PartialEq)]
pub struct LegendItem {
    pub n: String,
    pub note: String,
    pub severity: Option<String>,
    /// Labels of boards where the target could not be found.
    pub missing_on: Vec<String>,
}

/// Board positions (top-left of each label) at a common scale, and the sheet width.
#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    pub scale: f64,
    pub width: f64,
    pub boards_height: f64,
    pub cells: Vec<(f64, f64)>,
}

/// Place boards left to right in rows (`columns` per row, or as many as fit `max_width`), all at one
/// scale (1 unless the widest board, or a forced row, does not fit).
pub fn layout(sizes: &[(f64, f64)], max_width: f64, columns: Option<usize>) -> Layout {
    let inner = (max_width - 2.0 * MARGIN).max(100.0);
    let widest = sizes.iter().map(|size| size.0).fold(1.0, f64::max);
    let scale = match columns.filter(|columns| *columns > 0) {
        Some(columns) => ((inner - GAP_X * (columns as f64 - 1.0)) / (columns as f64 * widest)).min(1.0),
        None => (inner / widest).min(1.0),
    };
    let mut cells = Vec::with_capacity(sizes.len());
    let (mut x, mut y, mut row_height, mut in_row, mut right) = (MARGIN, 0.0, 0.0_f64, 0usize, MARGIN);
    for (width, height) in sizes {
        let (width, height) = (width * scale, height * scale + LABEL_HEIGHT);
        let full = columns.is_some_and(|columns| in_row >= columns);
        if in_row > 0 && (full || x + width > MARGIN + inner + 0.5) {
            x = MARGIN;
            y += row_height + GAP_Y;
            row_height = 0.0;
            in_row = 0;
        }
        cells.push((x, y));
        right = right.max(x + width);
        row_height = row_height.max(height);
        x += width + GAP_X;
        in_row += 1;
    }
    let width = (right + MARGIN).max(MIN_WIDTH.min(max_width)).ceil();
    Layout { scale, width, boards_height: (y + row_height).ceil(), cells }
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(character),
        }
    }
    out
}

fn severity_class(severity: &str) -> &'static str {
    match severity {
        "P0" => "p0",
        "P1" => "p1",
        _ => "p2",
    }
}

/// Legend items ordered by number (numeric first), one per distinct number and note.
pub fn legend_order(items: &mut Vec<LegendItem>) {
    items.sort_by(|a, b| match (a.n.parse::<f64>(), b.n.parse::<f64>()) {
        (Ok(left), Ok(right)) => left.total_cmp(&right),
        (Ok(_), Err(_)) => std::cmp::Ordering::Less,
        (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
        _ => a.n.cmp(&b.n),
    });
    items.dedup_by(|later, earlier| {
        if later.n == earlier.n && later.note == earlier.note {
            earlier.missing_on.append(&mut later.missing_on);
            true
        } else {
            false
        }
    });
}

/// The sheet's fixed wording: English, or Korean when the title is Korean.
pub struct Wording {
    pub legend_title: &'static str,
    pub missing: &'static str,
}

/// Korean wording for a title with Hangul, English otherwise.
pub fn wording(title: &str) -> Wording {
    if title.chars().any(|character| ('\u{AC00}'..='\u{D7A3}').contains(&character)) {
        Wording { legend_title: "발견 번호 (빨간 네모 = 문제 영역, 파란 점선 = 기준선)", missing: "위치 못 찾음: {}" }
    } else {
        Wording { legend_title: "Findings (red box = problem area, blue dashed line = guide)", missing: "target not found on {}" }
    }
}

/// The sheet as an HTML document whose images are the boards' asset keys.
pub fn sheet_html(title: &str, legend_title: &str, boards: &[SheetBoard], legend: &[LegendItem], layout: &Layout) -> String {
    let missing_label = wording(title).missing;
    let mut html = String::new();
    let _ = write!(
        html,
        r#"<!doctype html><html lang="ko"><head><meta charset="utf-8"><style>
html,body{{margin:0;background:#fff;color:#111}}
body{{width:{width}px;font-family:"Pretendard","Pretendard Variable","Malgun Gothic","Apple SD Gothic Neo","Noto Sans KR","Noto Sans CJK KR",system-ui,sans-serif;-webkit-font-smoothing:antialiased}}
h1{{margin:0;padding:18px {margin}px 12px;font-size:26px;line-height:34px;font-weight:700;letter-spacing:-0.01em}}
.boards{{position:relative;height:{boards_height}px}}
.board{{position:absolute}}
.label{{height:{label}px;font-size:15px;line-height:20px;font-weight:600;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}}
.board img{{display:block;outline:1px solid #d4d4d4}}
.legend{{padding:20px {margin}px 28px}}
.legend h2{{margin:0 0 10px;font-size:17px;line-height:24px;font-weight:700}}
.legend ol{{list-style:none;margin:0;padding:0;columns:2;column-gap:40px}}
.legend li{{break-inside:avoid;display:flex;gap:8px;align-items:flex-start;margin:0 0 6px;font-size:15px;line-height:22px}}
.n{{flex:none;min-width:22px;height:22px;padding:0 5px;box-sizing:border-box;border-radius:11px;background:#E5322D;color:#fff;font-size:12px;line-height:22px;font-weight:700;text-align:center}}
.sev{{flex:none;font-size:11px;line-height:18px;font-weight:700;padding:1px 5px;border-radius:4px;margin-top:1px}}
.p0{{background:#FDE2E1;color:#B3261E}}.p1{{background:#FFEBD2;color:#8A4B00}}.p2{{background:#ECECEC;color:#555}}
.missing{{color:#B00020;font-size:13px}}
</style></head><body><h1>{title}</h1><div class="boards">"#,
        width = layout.width,
        margin = MARGIN,
        boards_height = layout.boards_height,
        label = LABEL_HEIGHT,
        title = escape(title),
    );
    for (board, (x, y)) in boards.iter().zip(&layout.cells) {
        let (width, height) = ((board.width * layout.scale).round(), (board.height * layout.scale).round());
        let _ = write!(
            html,
            r#"<div class="board" style="left:{x}px;top:{y}px;width:{width}px"><div class="label">{label}</div><img src="{src}" width="{width}" height="{height}" alt=""></div>"#,
            label = escape(&board.label),
            src = escape(&board.image),
        );
    }
    let _ = write!(html, r#"</div><div class="legend"><h2>{}</h2><ol>"#, escape(legend_title));
    for item in legend {
        let severity = item
            .severity
            .as_deref()
            .map(|severity| format!(r#"<span class="sev {}">{}</span>"#, severity_class(severity), escape(severity)))
            .unwrap_or_default();
        let missing = if item.missing_on.is_empty() {
            String::new()
        } else {
            format!(r#" <span class="missing">({})</span>"#, missing_label.replace("{}", &escape(&item.missing_on.join(", "))))
        };
        let _ = write!(html, r#"<li><span class="n">{}</span>{severity}<span>{}{missing}</span></li>"#, escape(&item.n), escape(&item.note));
    }
    html.push_str("</ol></div></body></html>");
    html
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lays_out_phone_boards_in_rows() {
        let sizes = vec![(390.0, 844.0); 10];
        let five = layout(&sizes, DEFAULT_MAX_WIDTH, None);
        assert_eq!(five.scale, 1.0);
        assert_eq!(five.cells[4], (MARGIN + 4.0 * 410.0, 0.0));
        assert_eq!(five.cells[5], (MARGIN, 844.0 + LABEL_HEIGHT + GAP_Y));
        assert_eq!(five.width, (MARGIN + 5.0 * 390.0 + 4.0 * GAP_X + MARGIN).ceil());
        assert_eq!(five.boards_height, (2.0 * (844.0 + LABEL_HEIGHT) + GAP_Y).ceil());
        assert!(five.width <= DEFAULT_MAX_WIDTH);
        let three = layout(&sizes, DEFAULT_MAX_WIDTH, Some(3));
        assert_eq!(three.cells[3].0, MARGIN);
        assert_eq!(three.cells[2].1, 0.0);
    }

    #[test]
    fn scales_boards_that_do_not_fit() {
        let wide = layout(&[(3000.0, 1000.0)], DEFAULT_MAX_WIDTH, None);
        assert!((wide.scale - (DEFAULT_MAX_WIDTH - 2.0 * MARGIN) / 3000.0).abs() < 1e-9);
        assert!(wide.width <= DEFAULT_MAX_WIDTH);
        let forced = layout(&[(390.0, 844.0); 8], 2400.0, Some(8));
        assert!(forced.scale < 1.0 && forced.width <= 2400.0);
        assert_eq!(forced.cells[7].1, 0.0);
        let small = layout(&[(390.0, 844.0)], DEFAULT_MAX_WIDTH, None);
        assert_eq!(small.width, MIN_WIDTH);
    }

    #[test]
    fn orders_and_merges_legend_items() {
        let item = |n: &str, note: &str, missing: &[&str]| LegendItem {
            n: n.into(),
            note: note.into(),
            severity: None,
            missing_on: missing.iter().map(|m| m.to_string()).collect(),
        };
        let mut items = vec![item("10", "ten", &[]), item("2", "two", &["A"]), item("2", "two", &["B"]), item("x", "extra", &[])];
        legend_order(&mut items);
        assert_eq!(items, vec![item("2", "two", &["A", "B"]), item("10", "ten", &[]), item("x", "extra", &[])]);
    }

    #[test]
    fn escapes_sheet_text() {
        let boards = [SheetBoard { label: "A <b>".into(), width: 390.0, height: 844.0, image: "board-1.png".into() }];
        let legend = [LegendItem { n: "1".into(), note: "x & y".into(), severity: Some("P0".into()), missing_on: vec!["A".into()] }];
        let html = sheet_html("T \"1\"", "Legend", &boards, &legend, &layout(&[(390.0, 844.0)], 2400.0, None));
        assert!(html.contains("<h1>T &quot;1&quot;</h1>"));
        assert!(html.contains("A &lt;b&gt;"));
        assert!(html.contains(r#"<span class="sev p0">P0</span><span>x &amp; y <span class="missing">(target not found on A)</span>"#));
        let korean = sheet_html("검수", "범례", &boards, &legend, &layout(&[(390.0, 844.0)], 2400.0, None));
        assert!(korean.contains("(위치 못 찾음: A)"));
        assert!(wording("검수 결과").legend_title.starts_with("발견 번호"));
        assert!(wording("Review").legend_title.starts_with("Findings"));
        assert!(html.contains(r#"src="board-1.png" width="390" height="844""#));
    }
}
