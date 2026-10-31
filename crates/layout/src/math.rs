//! Equation layout: the [`wordcraft_doc::math`] tree → positioned glyphs and rules.
//!
//! Follows the OpenType `MATH` model (the one Word's own math engine and Cambria Math were built
//! around): font constants for script shifts, fraction and radical gaps, limits and rules; size
//! variants and glyph assemblies for stretchy delimiters, radicals, big operators and wide
//! accents; atom classes with TeX/Word inter-atom spacing. Without a math font the layout uses
//! fixed proportions of the em.
//!
//! Coordinates: x right from the equation's left edge, y *up* from its baseline.

use std::sync::Arc;

use wordcraft_doc::math::{
    Arg, BrkBin, BrkBinSub, ColJc, FracKind, LimLoc, MAX_DEPTH, MClass, MNode, MRun, MScr, MSty, MathProps, ScriptKind, is_integral, math_alnum,
    parse_linear,
};
use wordcraft_doc::props::{Rgb, TextColor};
use wordcraft_doc::resolve::ResolvedChar;
use wordcraft_fonts::math::{C, Construction, MathTable, glyph_bounds};
use wordcraft_fonts::{FaceRef, FontDb};

mod bx;
mod glyphs;
mod nodes;
mod rows;
mod state;
mod structs;

use bx::St;
use state::Ctx;

/// Something to draw.
#[derive(Clone, Debug)]
pub enum MItem {
    Glyphs {
        face: FaceRef,
        size: f32,
        color: Rgb,
        synth_bold: bool,
        synth_italic: bool,
        /// Glyph id, x, y (baseline, up).
        glyphs: Vec<(u32, f32, f32)>,
        text: String,
    },
    /// A filled rectangle; `y` is its bottom edge.
    Rect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        color: Rgb,
    },
    Line {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        width: f32,
        color: Rgb,
        dotted: bool,
    },
    /// A filled shape (a glyph outline, radical sign or delimiter), `y` up from the baseline.
    Path {
        segs: Vec<wordcraft_doc::graphic::PathSeg>,
        color: Rgb,
    },
    /// Drawn on screen only (placeholders for empty slots, the empty-equation hint).
    ScreenOnly(Box<MItem>),
}

impl MItem {
    fn shift(&mut self, dx: f32, dy: f32) {
        match self {
            MItem::Glyphs { glyphs, .. } => {
                for g in glyphs {
                    g.1 += dx;
                    g.2 += dy;
                }
            }
            MItem::Rect { x, y, .. } => {
                *x += dx;
                *y += dy;
            }
            MItem::Line { x0, y0, x1, y1, .. } => {
                *x0 += dx;
                *x1 += dx;
                *y0 += dy;
                *y1 += dy;
            }
            MItem::Path { segs, .. } => {
                use wordcraft_doc::graphic::PathSeg as S;
                for sg in segs {
                    *sg = match *sg {
                        S::Move(x, y) => S::Move(x + dx, y + dy),
                        S::Line(x, y) => S::Line(x + dx, y + dy),
                        S::Cubic(a, b, c, d, e, f) => S::Cubic(a + dx, b + dy, c + dx, d + dy, e + dx, f + dy),
                        S::Close => S::Close,
                    };
                }
            }
            MItem::ScreenOnly(i) => i.shift(dx, dy),
        }
    }
}

/// A caret position inside an equation, where it is drawn: `x`, the baseline `y` (up from the
/// equation's baseline) and the caret's extent above (`a`) and below (`d`) it.
#[derive(Clone, Debug, PartialEq)]
pub struct Slot {
    pub path: Vec<(usize, usize)>,
    pub off: usize,
    pub x: f32,
    pub y: f32,
    pub a: f32,
    pub d: f32,
}

/// A laid-out equation.
#[derive(Clone, Debug, Default)]
pub struct MathLayout {
    /// The font size it was laid out at, points.
    pub size: f32,
    pub width: f32,
    /// Extent above and below the baseline, points.
    pub ascent: f32,
    pub descent: f32,
    pub items: Vec<MItem>,
    /// Every caret position, for drawing the caret and hit testing.
    pub slots: Vec<Slot>,
}

impl MathLayout {
    /// Where the caret at (`path`, `off`) is drawn.
    pub fn slot(&self, path: &[(usize, usize)], off: usize) -> Option<&Slot> {
        self.slots
            .iter()
            .find(|s| s.path == path && s.off == off)
            .or_else(|| self.slots.iter().filter(|s| s.path == path).min_by_key(|s| s.off.abs_diff(off)))
    }
    /// The caret position nearest to (`x`, `y`) (y up from the baseline).
    pub fn hit(&self, x: f32, y: f32) -> Option<&Slot> {
        self.slots.iter().min_by(|a, b| slot_dist(a, x, y).total_cmp(&slot_dist(b, x, y)))
    }
    /// The extent of the argument at `path` (a numerator, a radicand…): left and right x, and
    /// how far it reaches above and below the equation's baseline. Spans its caret positions,
    /// within the equation.
    pub fn arg_extent(&self, path: &[(usize, usize)]) -> Option<(f32, f32, f32, f32)> {
        let mut slots = self.slots.iter().filter(|s| s.path == path);
        let first = slots.next()?;
        let init = (first.x, first.x, first.y + first.a, first.d - first.y);
        let (x0, x1, up, down) = slots.fold(init, |(x0, x1, up, down), s| (x0.min(s.x), x1.max(s.x), up.max(s.y + s.a), down.max(s.d - s.y)));
        Some((x0, x1, up.min(self.ascent), down.min(self.descent)))
    }
}

fn slot_dist(s: &Slot, x: f32, y: f32) -> f32 {
    let (top, bottom) = (s.y + s.a, s.y - s.d);
    let dy = if y > top {
        y - top
    } else if y < bottom {
        bottom - y
    } else {
        0.0
    };
    // Inside a slot's height, prefer the innermost (shortest) argument.
    let h = (s.a + s.d).max(0.1);
    (s.x - x).abs() + dy * 3.0 + if dy == 0.0 { h * 0.05 } else { 0.0 }
}

/// Numbered rows (`#`) in an equation: they advance the automatic numbering.
pub fn auto_numbers(math: &wordcraft_doc::math::Math, display: bool) -> u32 {
    if !display {
        return 0;
    }
    match math.nodes.as_slice() {
        [MNode::EqArr { rows }] => rows.iter().filter(|r| split_number(r).is_some()).count() as u32,
        _ => 0,
    }
}

/// A row's equation and number parts around its top-level `#`, and the units before the `#`.
fn split_number(row: &[MNode]) -> Option<(Arg, Arg, usize)> {
    let mut eq = Vec::new();
    let mut units = 0usize;
    for (i, n) in row.iter().enumerate() {
        if let MNode::Run(r) = n
            && !r.lit
            && let Some(b) = r.text.find('#')
        {
            let mut left = r.clone();
            left.text = r.text.get(..b).unwrap_or("").to_string();
            let mut right = r.clone();
            right.text = r.text.get(b + 1..).unwrap_or("").to_string();
            units += left.text.chars().count();
            if !left.text.is_empty() {
                eq.push(MNode::Run(left));
            }
            let mut num = Vec::new();
            if !right.text.is_empty() {
                num.push(MNode::Run(right));
            }
            num.extend(row.get(i + 1..).unwrap_or(&[]).iter().cloned());
            return Some((eq, num, units));
        }
        units += match n {
            MNode::Run(r) => r.text.chars().count(),
            _ => 1,
        };
        eq.push(n.clone());
    }
    None
}

/// Lay out an equation set at the size and colour of `rc`. `display`: an equation on a line of
/// its own (bigger operators, limits above and below, full-size fractions).
/// `avail` is the width of the line (numbered display equations fill it, wider display equations
/// wrap to it as `props` says); `counter` counts the document's automatic equation numbers so far
/// and advances past this equation's.
pub fn layout_equation(
    math: &wordcraft_doc::math::Math,
    linear: &str,
    rc: &ResolvedChar,
    display: bool,
    avail: f32,
    props: &MathProps,
    counter: &mut u32,
) -> MathLayout {
    if let Some(l) = via_equashion(math, linear, rc, display, avail) {
        return l;
    }
    layout_equation_legacy(math, linear, rc, display, avail, props, counter)
}

/// The engine this crate had before equaSHion's: still what numbered rows, an equation shown as
/// linear text and an empty equation (its hint) are laid out by, and the one that knows the
/// document tree's caret slots.
pub fn layout_equation_legacy(
    math: &wordcraft_doc::math::Math,
    linear: &str,
    rc: &ResolvedChar,
    display: bool,
    avail: f32,
    props: &MathProps,
    counter: &mut u32,
) -> MathLayout {
    let parsed;
    let nodes: &Arg = if math.nodes.is_empty() && !math.linear {
        parsed = parse_linear(linear);
        &parsed
    } else {
        &math.nodes
    };
    let (face, table) = wordcraft_fonts::math::resolve_math("Cambria Math");
    let color = match rc.color {
        TextColor::Rgb(c) => c,
        TextColor::Auto => Rgb::BLACK,
    };
    let base = rc.draw_size().clamp(1.0, 1638.0);
    let mut cx = Ctx {
        face,
        t: table,
        upem: face.upem.max(1.0) as f32,
        base,
        color,
        text_font: rc.font.clone(),
        nodes: 0,
        path: Vec::new(),
        node_stack: Vec::new(),
    };
    let st = St { level: 0, display, cramped: false, upright: false };
    let avail = if avail.is_finite() { avail.clamp(0.0, 1e5) } else { 0.0 };
    let b = match nodes.as_slice() {
        [] => cx.hint(st),
        [MNode::EqArr { rows }] if display && rows.iter().any(|r| split_number(r).is_some()) => cx.numbered(rows, st, avail, counter),
        _ if display => cx.wrapped(nodes, st, avail, props),
        _ => cx.arg(nodes, st, 0),
    };
    let mut slots = b.slots;
    let em = base;
    for s in &mut slots {
        if s.a <= 0.0 && s.d <= 0.0 {
            s.a = em * 0.75;
            s.d = em * 0.25;
        }
    }
    MathLayout { size: base, width: b.w.max(0.0), ascent: b.a.max(0.0), descent: b.d.max(0.0), items: b.items, slots }
}

// ---- equaSHion --------------------------------------------------------------------------

/// equaSHion's bundled equation fonts: no system fonts, so an equation lays out the same
/// everywhere, and as it does in the equation editor.
fn eq_fonts() -> &'static equashion_layout::FontDb {
    static DB: std::sync::LazyLock<equashion_layout::FontDb> = std::sync::LazyLock::new(equashion_layout::FontDb::bundled_only);
    &DB
}

/// Slant of a synthetic italic, and stroke of a synthetic bold (em), as equaSHion's renderer.
const SYNTH_ITALIC_SKEW: f64 = -0.21;
const SYNTH_BOLD_STROKE: f64 = 0.03;

type EqKey = (String, bool, u32, bool, bool, u32);
static EQ_CACHE: std::sync::Mutex<Option<std::collections::HashMap<EqKey, Arc<MathLayout>>>> = std::sync::Mutex::new(None);
const EQ_CACHE_MAX: usize = 512;

thread_local! {
    static LEGACY_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Lay equations out with the engine that knows the document tree's caret slots instead of
/// equaSHion's, on this thread (for tests of the page's own caret and input-method handling).
pub fn legacy_layout_on_this_thread(on: bool) {
    LEGACY_ONLY.with(|c| c.set(on));
}

/// Lay the equation out with equaSHion: the document's tree goes through OMML into equaSHion's,
/// and its boxes come back as the same items the page draws. `None` for what the engine here
/// keeps: numbered rows (`#`), an equation shown as linear text, and an empty one (its hint).
fn via_equashion(math: &wordcraft_doc::math::Math, linear: &str, rc: &ResolvedChar, display: bool, avail: f32) -> Option<MathLayout> {
    if math.linear || LEGACY_ONLY.with(|c| c.get()) {
        return None;
    }
    let nodes: Arg = if math.nodes.is_empty() { parse_linear(linear) } else { math.nodes.clone() };
    if nodes.is_empty() {
        return None;
    }
    if display && matches!(nodes.as_slice(), [MNode::EqArr { rows }] if rows.iter().any(|r| split_number(r).is_some())) {
        return None;
    }
    let tree = wordcraft_doc::math::Math { nodes, omml: String::new(), jc: math.jc, linear: false };
    let omml = wordcraft_docx::omml::equation_to_omml(linear, display, &tree);
    let color = match rc.color {
        TextColor::Rgb(c) => c,
        TextColor::Auto => Rgb::BLACK,
    };
    let size = rc.draw_size().clamp(1.0, 1638.0);
    let max_w = if display && avail.is_finite() { avail.clamp(1.0, 1e5) } else { 0.0 };
    let key: EqKey = (omml.clone(), display, size.to_bits(), rc.bold, false, max_w.to_bits());
    if let Ok(g) = EQ_CACHE.lock()
        && let Some(hit) = g.as_ref().and_then(|c| c.get(&key))
    {
        let mut l = (**hit).clone();
        recolor(&mut l.items, color);
        return Some(l);
    }
    let m = equashion_math::from_omml(&omml);
    let fonts = eq_fonts();
    let b = equashion_layout::layout_math_wrapped(
        fonts,
        &m,
        equashion_layout::DEFAULT_FAMILY,
        f64::from(size),
        rc.bold,
        display || m.para,
        if max_w > 0.0 { f64::from(max_w) } else { f64::INFINITY },
    );
    let mut prims = Vec::new();
    equashion_layout::emit(&b, 0.0, 0.0, equashion_layout::Rgb::BLACK, &mut prims);
    let l = MathLayout {
        size,
        width: b.width() as f32,
        ascent: b.ascent() as f32,
        descent: b.descent() as f32,
        items: items_of(prims, fonts, Rgb::BLACK),
        slots: Vec::new(),
    };
    if let Ok(mut g) = EQ_CACHE.lock() {
        let c = g.get_or_insert_with(std::collections::HashMap::new);
        if c.len() >= EQ_CACHE_MAX {
            c.clear();
        }
        c.insert(key, Arc::new(l.clone()));
    }
    let mut l = l;
    recolor(&mut l.items, color);
    Some(l)
}

fn recolor(items: &mut [MItem], to: Rgb) {
    for it in items {
        match it {
            MItem::Path { color, .. } | MItem::Rect { color, .. } | MItem::Line { color, .. } | MItem::Glyphs { color, .. } => *color = to,
            MItem::ScreenOnly(i) => recolor(std::slice::from_mut(&mut **i), to),
        }
    }
}

/// A kurbo path as page-path segments, y flipped to point up from the baseline.
fn segs_of(p: &equashion_layout::BezPath, up: bool) -> Vec<wordcraft_doc::graphic::PathSeg> {
    use wordcraft_doc::graphic::PathSeg as S;
    let f = |v: f64| if up { -(v as f32) } else { v as f32 };
    let mut out = Vec::new();
    let mut cur = (0.0f64, 0.0f64);
    for el in p.elements() {
        match *el {
            kurbo_el::MoveTo(pt) => {
                cur = (pt.x, pt.y);
                out.push(S::Move(pt.x as f32, f(pt.y)));
            }
            kurbo_el::LineTo(pt) => {
                cur = (pt.x, pt.y);
                out.push(S::Line(pt.x as f32, f(pt.y)));
            }
            kurbo_el::QuadTo(c, pt) => {
                // A quadratic as the equal cubic.
                let c1 = (cur.0 + 2.0 / 3.0 * (c.x - cur.0), cur.1 + 2.0 / 3.0 * (c.y - cur.1));
                let c2 = (pt.x + 2.0 / 3.0 * (c.x - pt.x), pt.y + 2.0 / 3.0 * (c.y - pt.y));
                out.push(S::Cubic(c1.0 as f32, f(c1.1), c2.0 as f32, f(c2.1), pt.x as f32, f(pt.y)));
                cur = (pt.x, pt.y);
            }
            kurbo_el::CurveTo(a, b, pt) => {
                out.push(S::Cubic(a.x as f32, f(a.y), b.x as f32, f(b.y), pt.x as f32, f(pt.y)));
                cur = (pt.x, pt.y);
            }
            kurbo_el::ClosePath => out.push(S::Close),
        }
    }
    out
}

use kurbo::PathEl as kurbo_el;

/// The scene primitives of an equation as items: glyphs as filled outlines (the faces are
/// equaSHion's, not the document's), rules as rectangles, shapes as paths.
fn items_of(prims: Vec<equashion_layout::Prim>, fonts: &equashion_layout::FontDb, color: Rgb) -> Vec<MItem> {
    use equashion_layout::Prim;
    let mut out = Vec::with_capacity(prims.len());
    for p in prims {
        match p {
            Prim::Rule(r, _) => out.push(MItem::Rect { x: r.x0 as f32, y: -(r.y1 as f32), w: (r.x1 - r.x0) as f32, h: (r.y1 - r.y0) as f32, color }),
            Prim::Path(path, _) => out.push(MItem::Path { segs: segs_of(&path, true), color }),
            Prim::Glyphs { font, size, glyphs, synth_bold, synth_italic, .. } => {
                let Some(face) = fonts.face_by_id(font) else { continue };
                let k = f64::from(size) / face.units_per_em().max(1.0);
                let skew = if synth_italic { kurbo::Affine::new([1.0, 0.0, SYNTH_ITALIC_SKEW, 1.0, 0.0, 0.0]) } else { kurbo::Affine::IDENTITY };
                for (gid, x, y) in glyphs {
                    let o = fonts.outline(&face, gid);
                    if o.elements().is_empty() {
                        continue;
                    }
                    let place = kurbo::Affine::translate((f64::from(x), f64::from(y))) * skew * kurbo::Affine::scale(k);
                    let mut placed = place * &*o;
                    if synth_bold {
                        let w = face.units_per_em() * SYNTH_BOLD_STROKE;
                        let stroked = kurbo::stroke(o.iter(), &kurbo::Stroke::new(w), &kurbo::StrokeOpts::default(), 0.1);
                        placed.extend((place * &stroked).iter());
                    }
                    out.push(MItem::Path { segs: segs_of(&placed, true), color });
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests;
