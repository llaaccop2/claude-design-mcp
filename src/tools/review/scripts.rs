//! JavaScript evaluated in a rendered board: layout measurements, target resolution and the
//! annotation overlay. Each script is a function of one JSON argument; [`call`] applies it.

use serde_json::Value;

/// `(<script>)(<argument>)` as an expression for `Runtime.evaluate`.
pub fn call(script: &str, argument: &Value) -> String {
    format!("({script})({argument})")
}

/// Facts a design critic counts by hand, from computed styles of the visible elements: font size
/// and weight pairs, text left edges, right edges of numeric text, interactive element sizes,
/// corner radii and colours. Argument: `{ cap, scan }` (list cap, element cap).
pub const MEASURE: &str = r#"({ cap, scan }) => {
  const vw = innerWidth, vh = innerHeight;
  const hex = (c) => {
    const m = /rgba?\(([^)]+)\)/.exec(c);
    if (!m) return c;
    const p = m[1].split(/[\s,/]+/).filter(Boolean).map(Number);
    const rgb = p.slice(0, 3).map((v) => Math.round(v).toString(16).padStart(2, '0')).join('').toUpperCase();
    const a = p.length > 3 ? p[3] : 1;
    return a >= 1 ? `#${rgb}` : `#${rgb}${Math.round(a * 255).toString(16).padStart(2, '0').toUpperCase()}`;
  };
  const clip = (t) => t.replace(/\s+/g, ' ').trim().slice(0, 40);
  const bump = (map, key, sample, extra) => {
    const entry = map.get(key) ?? { count: 0, sample, ...extra };
    entry.count += 1;
    map.set(key, entry);
  };
  const ranked = (map, name) => [...map.entries()].map(([key, v]) => ({ [name]: key, ...v })).sort((a, b) => b.count - a.count).slice(0, cap);
  const fonts = new Map(), lefts = new Map(), rights = new Map(), radii = new Map(), colors = new Map(), backgrounds = new Map();
  const interactive = [];
  const numeric = /^[+\-\u2212]?\d[\d,.:]*%?$/;
  let texts = 0, scanned = 0;
  for (const el of document.body.querySelectorAll('*')) {
    if (++scanned > scan) break;
    if (el.closest('#cdm-annotate')) continue;
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0 || r.right <= 0 || r.bottom <= 0 || r.left >= vw || r.top >= vh) continue;
    const s = getComputedStyle(el);
    if (s.visibility === 'hidden' || Number(s.opacity) === 0) continue;
    const bg = hex(s.backgroundColor);
    if (!/^#[0-9A-F]{6}00$/.test(bg) && s.backgroundColor !== 'transparent') bump(backgrounds, bg, el.localName);
    const corners = [s.borderTopLeftRadius, s.borderTopRightRadius, s.borderBottomRightRadius, s.borderBottomLeftRadius];
    if (corners.some((c) => c !== '0px')) bump(radii, corners.every((c) => c === corners[0]) ? corners[0] : corners.join(' '), el.localName);
    if (el.matches('button, a[href], [role="button"], input:not([type="hidden"]), select, textarea')) {
      interactive.push({
        tag: el.localName,
        role: el.getAttribute('role') ?? undefined,
        text: clip(el.innerText || el.value || el.getAttribute('aria-label') || ''),
        x: Math.round(r.left), y: Math.round(r.top), width: Math.round(r.width), height: Math.round(r.height),
        under44: r.height < 44,
      });
    }
    const nodes = [...el.childNodes].filter((n) => n.nodeType === 3 && n.textContent.trim() !== '');
    if (nodes.length === 0) continue;
    texts += 1;
    const text = clip(nodes.map((n) => n.textContent).join(' '));
    const size = parseFloat(s.fontSize);
    const weight = Number(s.fontWeight) || s.fontWeight;
    bump(fonts, `${size}/${weight}`, text, { size, weight, lineHeight: s.lineHeight, letterSpacing: s.letterSpacing, family: s.fontFamily.split(',')[0].replace(/["']/g, '').trim() });
    bump(colors, hex(s.color), text);
    let left = Infinity, right = -Infinity;
    for (const n of nodes) {
      const range = document.createRange();
      range.selectNodeContents(n);
      for (const box of range.getClientRects()) {
        if (box.width <= 0) continue;
        left = Math.min(left, box.left);
        right = Math.max(right, box.right);
      }
    }
    if (left !== Infinity) bump(lefts, Math.round(left), text);
    if (right !== -Infinity && numeric.test(text.replace(/\s/g, ''))) bump(rights, Math.round(right), text);
  }
  const combos = [...fonts.values()].sort((a, b) => b.size - a.size || String(b.weight).localeCompare(String(a.weight)));
  return {
    viewport: { width: vw, height: vh },
    page: { width: document.documentElement.scrollWidth, height: document.documentElement.scrollHeight },
    textElements: texts,
    scannedElements: Math.min(scanned, scan),
    truncated: scanned > scan,
    fonts: {
      sizes: [...new Set(combos.map((c) => c.size))].sort((a, b) => a - b),
      weights: [...new Set(combos.map((c) => c.weight))].sort(),
      combos: combos.slice(0, cap).map(({ size, weight, count, sample, lineHeight, letterSpacing, family }) => ({ size, weight, count, sample, lineHeight, letterSpacing, family })),
    },
    textLeftEdges: ranked(lefts, 'x'),
    numericRightEdges: ranked(rights, 'x'),
    interactive: {
      count: interactive.length,
      under44: interactive.filter((i) => i.under44).length,
      heights: [...new Set(interactive.map((i) => i.height))].sort((a, b) => a - b),
      items: interactive.slice(0, cap),
    },
    radii: ranked(radii, 'radius'),
    colors: { text: ranked(colors, 'color'), background: ranked(backgrounds, 'color') },
  };
}"#;

/// Bounding boxes for finding and comment targets. Argument: `{ targets: [{ key, selector? |
/// text? | rect? | point?, all }] }`. Text matches the smallest elements whose text contains it.
/// Every match carries an anchor for a Claude Design comment when the page has a `#dc-root`: the
/// element's `tag:nth-of-type(n)` path below it (at most 7 levels; deeper targets anchor to
/// their ancestor at that depth) and that anchor element's box.
pub const RESOLVE: &str = r#"({ targets }) => {
  const box = (r) => ({ x: r.left + scrollX, y: r.top + scrollY, w: r.width, h: r.height });
  const shown = (el) => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && getComputedStyle(el).visibility !== 'hidden' && !el.closest('#cdm-annotate');
  };
  const root = document.getElementById('dc-root');
  const tagOk = /^[a-z][a-z0-9-]{0,23}$/;
  const anchorOf = (el) => {
    if (!root || !el || el === root || !root.contains(el)) return null;
    const chain = [];
    for (let e = el; e && e !== root; e = e.parentElement) chain.unshift(e);
    const segments = [];
    for (const e of chain.slice(0, 7)) {
      const tag = e.localName;
      if (!tagOk.test(tag) || /^dc[a-z0-9]*$/.test(tag)) break;
      let n = 1;
      for (let s = e.previousElementSibling; s; s = s.previousElementSibling) if (s.localName === tag) n += 1;
      if (n > 9999) break;
      segments.push(`${tag}:nth-of-type(${n})`);
    }
    if (segments.length === 0) return null;
    return { path: ['#dc-root', ...segments].join(' > '), rect: box(chain[segments.length - 1].getBoundingClientRect()) };
  };
  const describe = (el) => ({ tag: el.localName, text: (el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim().slice(0, 60) });
  const match = (el, rect) => ({ ...(rect ?? box(el.getBoundingClientRect())), ...describe(el), anchor: anchorOf(el) });
  const normalize = (t) => t.replace(/\s+/g, ' ').trim();
  const at = (x, y) => {
    const hit = document.elementsFromPoint(x - scrollX, y - scrollY).find((e) => !e.closest('#cdm-annotate'));
    return hit && hit !== document.documentElement && hit !== document.body ? hit : null;
  };
  const resolve = (t) => {
    if (typeof t.selector === 'string') {
      let found;
      try { found = [...document.querySelectorAll(t.selector)]; } catch (error) { return { error: `invalid selector: ${error.message}` }; }
      // Browsers serialize inline styles as `prop: value;`, so `[style*="height:112px"]` copied from
      // the source matches nothing; retry with a space after each colon inside style values.
      if (found.length === 0 && /\[style/.test(t.selector)) {
        const spaced = t.selector.replace(/(\[style\s*[*^$|~]?=\s*)(["'])(.*?)\2/g, (m, head, q, value) => head + q + value.replace(/:\s*/g, ': ') + q);
        try { found = [...document.querySelectorAll(spaced)]; } catch (error) { found = []; }
      }
      found = found.filter(shown);
      return { matches: (t.all ? found : found.slice(0, 1)).map((el) => match(el)) };
    }
    if (typeof t.text === 'string') {
      const needle = normalize(t.text);
      if (needle === '') return { error: 'empty text' };
      const hits = new Set([...document.body.querySelectorAll('*')].filter((el) => normalize(el.textContent ?? '').includes(needle) && shown(el)));
      const smallest = [...hits].filter((el) => ![...el.children].some((child) => hits.has(child)));
      return { matches: (t.all ? smallest : smallest.slice(0, 1)).map((el) => match(el)) };
    }
    if (t.rect) {
      const el = at(t.rect.x + t.rect.w / 2, t.rect.y + t.rect.h / 2);
      return { matches: [{ ...(el ? match(el) : { tag: null, text: '', anchor: null }), x: t.rect.x, y: t.rect.y, w: t.rect.w, h: t.rect.h }] };
    }
    if (t.point) {
      const el = at(t.point.x, t.point.y);
      if (!el) return { matches: [] };
      return { matches: [{ ...match(el), x: t.point.x, y: t.point.y, w: 0, h: 0 }] };
    }
    return { error: 'target needs selector, text, rect or point' };
  };
  return targets.map((t) => ({ key: t.key, ...resolve(t) }));
}"#;

/// Draw the annotation layer above the page: 2px red boxes, numbered red circles and blue dashed
/// vertical guides. Argument: `{ boxes: [{ x, y, w, h, label? }], guides: [{ x, label? }] }`.
pub const OVERLAY: &str = r#"({ boxes, guides }) => {
  document.getElementById('cdm-annotate')?.remove();
  const vw = innerWidth, vh = innerHeight;
  const W = Math.max(document.documentElement.scrollWidth, vw), H = Math.max(document.documentElement.scrollHeight, vh);
  const clamp = (v, lo, hi) => Math.max(lo, Math.min(hi, v));
  const layer = document.createElement('div');
  layer.id = 'cdm-annotate';
  layer.style.cssText = `position:absolute;left:0;top:0;width:${W}px;height:${H}px;pointer-events:none;z-index:2147483647;overflow:visible;margin:0;padding:0`;
  const add = (css, text) => {
    const el = document.createElement('div');
    el.style.cssText = `position:absolute;box-sizing:border-box;margin:0;padding:0;${css}`;
    if (text !== undefined) el.textContent = text;
    layer.appendChild(el);
    return el;
  };
  const font = 'font-family:system-ui,-apple-system,"Segoe UI","Malgun Gothic","Apple SD Gothic Neo","Noto Sans KR",sans-serif';
  for (const g of guides) {
    add(`left:${g.x}px;top:0;width:0;height:${H}px;border-left:2px dashed #1E6FFF`);
    if (g.label) add(`left:${g.x + 3}px;top:2px;${font};font-size:10px;line-height:12px;font-weight:600;color:#fff;background:#1E6FFF;padding:1px 3px;border-radius:2px;white-space:nowrap`, g.label);
  }
  for (const b of boxes) {
    const x = clamp(b.x - 2, 0, W - 4), y = clamp(b.y - 2, 0, H - 4);
    add(`left:${x}px;top:${y}px;width:${Math.max(4, Math.min(b.w + 4, W - x))}px;height:${Math.max(4, Math.min(b.h + 4, H - y))}px;border:2px solid #E5322D`);
  }
  for (const b of boxes) {
    if (b.label === undefined || b.label === null) continue;
    const size = 20;
    const x = clamp(b.x + b.w - size / 2, 0, vw - size), y = clamp(b.y - size / 2, 0, vh - size);
    add(`left:${x}px;top:${y}px;width:${size}px;height:${size}px;border-radius:50%;background:#E5322D;color:#fff;border:1.5px solid #fff;${font};font-size:11px;line-height:17px;font-weight:700;text-align:center`, String(b.label));
  }
  document.documentElement.appendChild(layer);
  return { boxes: boxes.length, guides: guides.length };
}"#;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn applies_scripts_to_json_arguments() {
        let expression = call("(a) => a.x", &json!({ "x": "</script>\"'" }));
        assert_eq!(expression, r#"((a) => a.x)({"x":"</script>\"'"})"#);
        for script in [MEASURE, RESOLVE, OVERLAY] {
            assert!(script.starts_with("({ ") && script.ends_with('}'));
        }
    }
}
