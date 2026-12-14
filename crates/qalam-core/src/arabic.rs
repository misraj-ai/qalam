//! **L3 (part 2) — Arabic reconstruction.**
//!
//! This is where a bag of positioned glyph codes becomes readable text. Three
//! steps, and the order of the last two is the single most important decision
//! in the project:
//!
//! 1. **Group into lines by geometry.** Stream order is not reading order;
//!    positions are (PLAN.md §3). Glyphs sharing a baseline form a line.
//! 2. **Reorder each line from visual to logical** (`bidi.rs`), while ligatures
//!    are still single presentation glyphs.
//! 3. **Then normalise** with NFKC, folding presentation forms back to base
//!    letters and expanding ligatures.
//!
//! Swapping 2 and 3 corrupts every ligature — NFKC turns `ﻻ` into `ل` + `ا`,
//! and a later reorder reverses those two into `ال`. PLAN.md §10.1 caught this
//! on a real file: `ولا` became `وال`.

use unicode_normalization::UnicodeNormalization;

use crate::bidi::{self, Direction};
use crate::content::PageGlyphs;
use crate::font::FontMap;
use crate::layout::{self, Item};
use crate::structure::ReadingOrder;
use crate::types::{Glyph, Rect, Style};

/// One reconstructed line of text.
#[derive(Debug, Clone)]
pub struct TextLine {
    /// The text in **logical order, normalised** — base letters, ready to be
    /// stored, searched or displayed.
    pub text: String,
    /// The y coordinate the glyphs shared, in PDF space (larger is higher).
    pub baseline: f64,
    /// The area the line's glyphs covered.
    pub bbox: Rect,
    /// The base direction this line was reordered with.
    pub direction: Direction,
    /// The styling of most of the line's glyphs — colour, font, size.
    ///
    /// A single style per line, not per character. A line is overwhelmingly
    /// uniform in real documents, and carrying per-character styling through a
    /// bidi reorder *and* an NFKC expansion (which changes the character count)
    /// would need index tracking that Tier A has no use for. Full `Span`
    /// fidelity belongs with the HTML export that actually consumes it —
    /// PLAN.md §3, Tier D.
    pub style: Style,
    /// How many glyphs on this line no font could resolve.
    ///
    /// The raw material for the recoverability detector (L4): a line that is
    /// mostly unresolved is not text we should be emitting.
    pub unresolved: usize,
    /// Total glyphs that went into this line.
    pub glyph_count: usize,
}

impl TextLine {
    /// The fraction of this line's glyphs that resolved to characters.
    ///
    /// 1.0 is perfect, 0.0 means nothing was readable. Returns 1.0 for an empty
    /// line so that a blank line never drags a page's score down.
    pub fn resolution_rate(&self) -> f64 {
        if self.glyph_count == 0 {
            return 1.0;
        }
        1.0 - (self.unresolved as f64 / self.glyph_count as f64)
    }
}

/// A glyph paired with the `/ActualText` that overrides it, if any.
///
/// `Some("")` is meaningful and distinct from `None`: it marks a glyph that a
/// span covers but whose text was already emitted by the span's first glyph.
/// Without that distinction an override's text would repeat once per glyph.
#[derive(Debug, Clone)]
struct Placed {
    glyph: Glyph,
    actual: Option<String>,
    /// Where this glyph sits in the *sequence*, which is not always where it is
    /// drawn — see [`anchor_zero_advance`].
    anchor_along: f64,
    /// Which line it belongs to, likewise.
    anchor_across: f64,
    /// Whether this glyph was found to be drawn *on top of* another — see
    /// [`anchor_zero_advance`].
    overlaid: bool,
}

/// Turn one page's glyphs into lines of correct, logical-order text.
///
/// This is the whole of Tier A in one call: L1 gave us the glyphs, L2 gave us
/// `fonts`, and what comes back is readable.
pub fn reconstruct(page: &PageGlyphs, fonts: &FontMap) -> Vec<TextLine> {
    reconstruct_regions(page, fonts, &[], None)
        .into_iter()
        .flat_map(|region| region.lines)
        .collect()
}

/// One region of a page: a run of text, and any extra boxes that fell inside it.
///
/// A region is what the XY-cut decided is a self-contained piece of the page —
/// one card, one column, one heading band. Keeping them apart is what stops
/// three side-by-side cards from being read as one interleaved paragraph.
#[derive(Debug, Clone)]
pub struct Region {
    /// The text in this region, in reading order.
    pub lines: Vec<TextLine>,
    /// Indices into the `extra_boxes` passed to [`reconstruct_regions`], for
    /// whatever landed in this region. Used to place images among the text.
    pub extras: Vec<usize>,
    /// The area the region covers.
    pub bbox: Rect,
}

/// Split a page into regions of text, in reading order.
///
/// `extra_boxes` are non-text rectangles — image placements — that should take
/// part in the reading-order pass. They are plain [`Rect`]s on purpose: reading
/// order is a property of *where things are*, so this layer needs nothing about
/// what they contain, and stays free of any dependency on L7.
///
/// Including them matters. Ordering images by vertical position alone would put
/// a figure that sits beside a column of text in the wrong place; feeding its
/// box through the same cut puts it in the column it actually belongs to.
pub fn reconstruct_regions(
    page: &PageGlyphs,
    fonts: &FontMap,
    extra_boxes: &[Rect],
    order: Option<&ReadingOrder>,
) -> Vec<Region> {
    let mut placed = apply_actual_text(page, fonts);
    if placed.is_empty() && extra_boxes.is_empty() {
        return Vec::new();
    }
    anchor_zero_advance(&mut placed, fonts);

    // A tagged document states its own reading order, and a statement beats an
    // inference. Fall through to geometry whenever there is no usable tree —
    // which is nearly always (PLAN.md §10.3).
    if let Some(order) = order {
        return regions_from_structure(&placed, fonts, order);
    }

    // L6 first. Grouping by baseline across a whole page interleaves columns:
    // three cards side by side share every baseline, so a line-by-line reading
    // takes one fragment from each and shuffles three paragraphs together.
    // Splitting the page into regions first keeps each column's prose intact.
    //
    // Glyphs come first in the item list and the extras after, so an index
    // below `placed.len()` is a glyph and anything at or above it is an extra.
    let mut items: Vec<Item> = placed.iter().map(item_for).collect();
    items.extend(extra_boxes.iter().map(|b| Item {
        x0: b.x0,
        x1: b.x1,
        y0: b.y0,
        y1: b.y1,
        // An image has no type size. Using the page's median text size keeps
        // the gutter thresholds meaningful rather than letting a size of zero
        // collapse them.
        size: median_text_size(&placed),
    }));

    let rtl = page_direction(&placed, fonts) == Direction::Rtl;
    let split = placed.len();

    layout::segment(&items, rtl)
        .into_iter()
        .filter_map(|region| {
            // `partition` separates the glyph indices from the extras.
            let (glyph_ids, extra_ids): (Vec<usize>, Vec<usize>) =
                region.into_iter().partition(|&i| i < split);

            let glyphs: Vec<Placed> = glyph_ids.iter().map(|&i| placed[i].clone()).collect();
            let block = block_direction(&glyphs, fonts);
            let lines: Vec<TextLine> = group_into_lines(&glyphs)
                .into_iter()
                .filter_map(|line| build_line(&line, fonts, block))
                .collect();

            let extras: Vec<usize> = extra_ids.iter().map(|&i| i - split).collect();
            if lines.is_empty() && extras.is_empty() {
                return None;
            }

            Some(Region {
                bbox: region_bbox(&lines, &extras, extra_boxes),
                lines,
                extras,
            })
        })
        .collect()
}

/// The text of the glyphs whose centres fall inside `bbox`.
///
/// Used for the cells of a **borderless** table, where the columns were
/// inferred rather than drawn. A ruled table can be filled from the lines the
/// pipeline already built ([`crate::tables::fill`]), because its cell walls
/// also split those lines. An inferred grid has no such luck: the page-level
/// cut never saw its column boundaries, so a single line runs straight across
/// several cells — `1,653,281 1,637,299 24` is three of them.
///
/// So the cell is re-read from the glyphs. The full pipeline runs on the subset
/// — overlays anchored, order resolved, marks placed, NFKC applied — which is
/// what keeps a cell's Arabic as correct as a paragraph's.
pub fn text_within(page: &PageGlyphs, fonts: &FontMap, bbox: Rect) -> String {
    let mut placed = apply_actual_text(page, fonts);
    anchor_zero_advance(&mut placed, fonts);

    placed.retain(|p| {
        let g = &p.glyph;
        let cx = g.x + g.advance / 2.0;
        let cy = g.y;
        cx >= bbox.x0 && cx <= bbox.x1 && cy >= bbox.y0 && cy <= bbox.y1
    });

    let block = block_direction(&placed, fonts);
    let lines: Vec<TextLine> = group_into_lines(&placed)
        .into_iter()
        .filter_map(|line| build_line(&line, fonts, block))
        .collect();

    // A cell's own line breaks are the column's width talking, not the
    // author's, so they are joined with a space.
    lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Build regions from a tagged document's structure tree.
///
/// Each structure element becomes one region, in the tree's document order.
/// Lines *within* a region are still grouped by baseline: the tree says which
/// glyphs belong together and in what order, not where the line breaks fall,
/// so geometry remains the right tool for that.
///
/// Images are not placed here. A tagged file usually tags its figures too, but
/// this reader only follows text marked-content ids, so the caller appends any
/// images afterwards rather than guessing where they belong.
fn regions_from_structure(placed: &[Placed], fonts: &FontMap, order: &ReadingOrder) -> Vec<Region> {
    order
        .runs
        .iter()
        .filter_map(|run| {
            let glyphs: Vec<Placed> = run
                .ranges
                .iter()
                // `get` rather than indexing: the tree names glyph ranges we
                // computed separately, and a malformed file could put them out
                // of step. A missing glyph should drop, not panic.
                .flat_map(|&(start, end)| (start..end).filter_map(|i| placed.get(i).cloned()))
                .collect();

            let block = block_direction(&glyphs, fonts);
            let lines: Vec<TextLine> = group_into_lines(&glyphs)
                .into_iter()
                .filter_map(|line| build_line(&line, fonts, block))
                .collect();

            if lines.is_empty() {
                return None;
            }
            Some(Region {
                bbox: region_bbox(&lines, &[], &[]),
                lines,
                extras: Vec::new(),
            })
        })
        .collect()
}

/// The median type size on a page, or a plausible default when there is no text.
fn median_text_size(placed: &[Placed]) -> f64 {
    let mut sizes: Vec<f64> = placed.iter().map(|p| p.glyph.style.size).collect();
    if sizes.is_empty() {
        // A page of images only; any positive size keeps the thresholds sane.
        // TODO No fixed number should be used, this might cause problem later.
        return 10.0;
    }
    sizes.sort_by(f64::total_cmp);
    sizes[sizes.len() / 2]
}

/// The area covered by a region's lines and extras together.
fn region_bbox(lines: &[TextLine], extras: &[usize], extra_boxes: &[Rect]) -> Rect {
    let boxes = lines
        .iter()
        .map(|l| l.bbox)
        .chain(extras.iter().filter_map(|&i| extra_boxes.get(i).copied()));

    boxes
        .fold(None::<Rect>, |acc, b| {
            Some(match acc {
                None => b,
                Some(a) => Rect::new(
                    a.x0.min(b.x0),
                    a.y0.min(b.y0),
                    a.x1.max(b.x1),
                    a.y1.max(b.y1),
                ),
            })
        })
        .unwrap_or(Rect::new(0.0, 0.0, 0.0, 0.0))
}

/// Give an overlay glyph the sequence position of the glyph painted before it.
///
/// # Why a position is not always a place in the sequence
///
/// Grouping and ordering by geometry rests on one assumption: that a glyph's
/// coordinates say where it comes in the text. For a glyph that **advances the
/// pen** that holds — it was placed after its predecessor and before its
/// successor, and the arithmetic guarantees it.
///
/// A glyph with **zero advance** breaks the assumption. It moves nothing, so
/// its coordinates say only where the ink lands, which can be anywhere: on top
/// of its neighbour, above the line, inside the previous letter's box. Page 3
/// of `3.pdf` draws the `ز` of `ميزات` and the `ر` of `المشروع` this way —
/// zero advance, positioned inside the adjacent glyph and nearly 4pt above the
/// baseline. Sorted by their own coordinates they became `م زيات` and
/// `المرشوع`, and one of them was thrown onto a line of its own.
///
/// For such a glyph the only reliable signal is the glyph it was drawn **on
/// top of**: it inherits that glyph's sequence position, and painting order
/// breaks the tie, so the two stay together. Combining marks are the
/// exception, and a zero-advance glyph that overlaps nothing keeps its own
/// position — see the body.
/// The real coordinates are left untouched in the [`Glyph`], because bounding
/// boxes should still describe where the ink actually is.
/// The fix, in one sentence
/// If a zero-advance glyph is drawn inside another glyph's box, give it that glyph's position for sorting. Because the sort is
/// stable, painting order then keeps the two side by side.
/// The real x/y in the Glyph are not changed. Only anchor_along and anchor_across are, and those are the values used for
/// sorting. Bounding boxes still use the real coordinates, so they still show where the ink actually is.
fn anchor_zero_advance(placed: &mut [Placed], fonts: &FontMap) {
    /// How far to look, in painting order, for the glyph an overlay sits on.
    /// A producer draws the two together, so the base is a few glyphs away.
    const WINDOW: usize = 8;

    for i in 0..placed.len() {
        let glyph = &placed[i].glyph;
        if advances_pen(glyph) {
            continue;
        }

        // A **combining mark** is excluded, and this is the whole subtlety.
        // A mark is drawn over its base and belongs *after* it in logical
        // order, which the existing mark handling arranges by reading the
        // mark's own position (PLAN.md §10.5). Anchoring it would move it to
        // the wrong side of that base — in `25.pdf` it
        // turned `تصورًا` into `تصوراً`.
        let text = placed[i]
            .actual
            .clone()
            .or_else(|| fonts.decode(&glyph.style.font, glyph.code))
            .unwrap_or_default();
        if is_mark_glyph(&text) {
            // But a mark does need its host's *line*. Tashkeel is drawn above
            // or below the letter, and in `default.pdf` a kasra sits 7pt under
            // a 17pt line — past the line tolerance, so every such mark was
            // grouped into a line of its own (`ٍِِِ`) and lost from its word.
            // Only the across coordinate is borrowed; `anchor_along` stays
            // the mark's own, for the reason above.
            if let Some(across) = mark_host_across(placed, i) {
                placed[i].anchor_across = across;
            }
            continue;
        }

        let (along, across, size) = (
            placed[i].anchor_along,
            placed[i].anchor_across,
            glyph.style.size,
        );

        // Find a glyph this one is drawn *on top of*. Containment is the test
        // that matters: a zero-advance glyph inside another's ink cannot be
        // ordered by its own coordinate, because that coordinate says where the
        // ink landed rather than where the glyph belongs. One that sits clear
        // of its neighbours is merely missing an advance, and its position is
        // still meaningful — punctuation in `1.pdf` is exactly that, and
        // anchoring it moved full stops to the front of their line.
        let lo = i.saturating_sub(WINDOW);
        let hi = (i + WINDOW + 1).min(placed.len());

        // Copy the host's coordinates out before mutating, so the borrow of
        // `placed` ends before the assignment begins.
        let host = placed[lo..hi]
            .iter()
            .find(|other| {
                advances_pen(&other.glyph)
                    // On the same line, so an overlay cannot adopt a glyph
                    // above it.
                    && (other.anchor_across - across).abs() <= size
                    && other.anchor_along < along
                    && along < other.anchor_along + other.glyph.advance
            })
            .map(|other| (other.anchor_along, other.anchor_across));

        if let Some((host_along, host_across)) = host {
            placed[i].anchor_along = host_along;
            placed[i].anchor_across = host_across;
            placed[i].overlaid = true;
        }
    }
}

/// The baseline of the letter a combining mark is drawn over, if any.
///
/// The host is a pen-advancing glyph whose horizontal extent contains the
/// mark, no more than one type size above or below it — tashkeel never strays
/// further than that from its letter. Of several candidates (a mark between
/// two lines can sit inside a glyph of each), the nearest baseline wins.
///
/// The whole page is searched rather than a window in painting order:
/// `default.pdf` paints its marks as separate runs, after the line they
/// belong to, so the host can be any distance away in the stream.
fn mark_host_across(placed: &[Placed], i: usize) -> Option<f64> {
    let mark = &placed[i];
    let (along, across, size) = (mark.anchor_along, mark.anchor_across, mark.glyph.style.size);

    placed
        .iter()
        .filter(|other| {
            advances_pen(&other.glyph)
                // Same direction of travel, or "along" means different things.
                && other.glyph.orientation == mark.glyph.orientation
                && (other.anchor_across - across).abs() <= size
                && other.anchor_along <= along
                && along <= other.anchor_along + other.glyph.advance
        })
        // `min_by` with `total_cmp`, because `f64` has no total order of its
        // own (NaN), so plain `min` is not available.
        .min_by(|a, b| {
            (a.anchor_across - across)
                .abs()
                .total_cmp(&(b.anchor_across - across).abs())
        })
        .map(|host| host.anchor_across)
}

/// The box a glyph occupies, for the layout pass.
///
/// Heights are approximated from the type size, the same way [`line_bbox`] does
/// it — a glyph's true ink extent needs per-glyph bounding boxes from the font
/// program, which is far more work than choosing a column boundary justifies.
fn item_for(placed: &Placed) -> Item {
    let g = &placed.glyph;
    // Rotated text occupies a tall, narrow box rather than a short, wide one.
    // The height is a rough estimate. The real ink height of each glyph is inside the font program,
    // and reading it would be far more work than choosing a column boundary needs.
    let (w, h) = if g.orientation.is_vertical() {
        (g.style.size, g.advance)
    } else {
        (g.advance, g.style.size)
    };
    Item {
        x0: g.x,
        x1: g.x + w,
        y0: g.y - h * 0.25, // 25% below the baseline (descenders)
        y1: g.y + h * 0.75, // 75% above it (ascenders)
        size: g.style.size,
    }
}

/// The dominant direction of a whole page, which decides column ordering.
///
/// Decided across the page rather than per line, because a single column of
/// Latin figures inside an Arabic document must not reverse that page's column
/// order. Individual lines still get their own direction in [`build_line`].
fn page_direction(placed: &[Placed], fonts: &FontMap) -> Direction {
    // Stop at the first strong RTL character rather than decoding the whole
    // page: one is all the answer needs.
    for item in placed {
        let text = match &item.actual {
            Some(text) => Some(text.clone()),
            None => fonts.decode(&item.glyph.style.font, item.glyph.code),
        };
        if text.is_some_and(|t| t.chars().any(bidi::is_rtl_char)) {
            return Direction::Rtl;
        }
    }
    Direction::Ltr
}

/// The direction a block of glyphs leans, from all of its letters together.
///
/// A single line can be too short to judge — the last line of an English
/// paragraph may hold more Arabic letters than Latin ones — so each line is
/// judged against the block it sits in. See [`bidi::line_direction`].
fn block_direction(placed: &[Placed], fonts: &FontMap) -> Direction {
    let text: String = placed
        .iter()
        .filter_map(|item| match &item.actual {
            Some(text) => Some(text.clone()),
            None => fonts.decode(&item.glyph.style.font, item.glyph.code),
        })
        .collect();
    bidi::detect_direction(&text)
}

/// Attach `/ActualText` overrides to the glyphs they cover.
///
/// The whole span's text goes on its first glyph and the rest are blanked, so
/// the text appears exactly once, positioned where the span began.
fn apply_actual_text(page: &PageGlyphs, fonts: &FontMap) -> Vec<Placed> {
    let mut placed: Vec<Placed> = page
        .glyphs
        .iter()
        .map(|glyph| Placed {
            anchor_along: glyph.along(),
            anchor_across: glyph.across(),
            overlaid: false,
            glyph: glyph.clone(),
            actual: None,
        })
        .collect();

    for span in &page.actual_text {
        // Clamp against a malformed range rather than panicking on the slice.
        let end = span.end.min(placed.len());
        let Some(start) = (span.start < end).then_some(span.start) else {
            continue;
        };
        // If the PDF marked a group of glyphs with /ActualText (the author's own "this reads as…"), the whole text
        // goes on the first glyph and the rest get Some(""), so the text appears exactly once.
        placed[start].actual = Some(logical_actual_text(
            &span.text,
            &page.glyphs[start..end],
            fonts,
        ));
        for slot in &mut placed[start + 1..end] {
            slot.actual = Some(String::new());
        }
    }
    placed
}

/// Put an `/ActualText` value into logical order, if its producer did not.
///
/// # The spec says logical; not every producer agrees
///
/// `/ActualText` is meant to be the text a human would type, and the rest of
/// this module trusts it as such: it outranks the glyphs. `default.pdf`
/// (PDFium) breaks that for spans that cover a ligature with its tashkeel. The
/// ligature `يح` with a fatha is stored as `َحي` — mark first, letters
/// reversed — and trusted as it stands, `يحثه ويحرضه حتى يخرجه` came out as
/// `َحيثُّه وُحيرضه حتىُخيرِجه`.
///
/// # Asking the glyphs, rather than guessing from the span
///
/// A rule on the span alone does not work. "Starts with a mark" catches the
/// reversed spans, but the same file also has `ِّه` — whose marks belong to
/// the `ي` *before* it — and that one is already in logical order.
///
/// The glyphs under the span settle it. Each pen-advancing glyph's own
/// `/ToUnicode` text is logical (the map is a per-glyph statement), so the
/// span's letters are compared with their letters:
///
/// - the same, forwards → the span is logical, and is kept;
/// - the same only **backwards** → the span is in visual order, and the
///   whole of it is reversed, which also moves its leading marks behind
///   their letters;
/// - no letters to compare (a span over a mark glyph alone, as `ِّه` is) →
///   there is no evidence against the span, and it is kept.
///
/// The remaining imperfection is honest: where several marks sit on one
/// ligature, the span does not say which letter wears which mark, so they
/// all land after the ligature. The letters themselves are always right.
///
/// Punctuation spans are left alone, deliberately. `12.pdf` writes spans that
/// put a footnote's `1.` into logical order *against* its glyphs, so a span
/// disagreeing with its glyphs about punctuation is not evidence of anything.
fn logical_actual_text(text: &str, covered: &[Glyph], fonts: &FontMap) -> String {
    // Base letters only: marks are exactly what is out of place, so they are
    // left out of the comparison.
    let letters_of = |s: &str| -> Vec<char> {
        s.chars()
            .filter(|c| !is_combining_mark(*c) && !c.is_whitespace())
            .collect()
    };

    let spanned = letters_of(text);
    // `Option<String>` collects into `Option<String>`: `None` as soon as any
    // glyph fails to decode, and then there is nothing to compare against.
    let decoded: Option<String> = covered
        .iter()
        .filter(|g| advances_pen(g))
        .map(|g| fonts.decode(&g.style.font, g.code))
        .collect();

    let drawn = letters_of(decoded.as_deref().unwrap_or_default());

    // One letter reads the same both ways, so it proves nothing; neither does
    // a span whose glyphs carry no letters at all.
    // And only Arabic: visual order is a right-to-left artefact, so a
    // reversed Latin span would be some other fault, not this one.
    let reversed_only = spanned.len() > 1
        && spanned.iter().any(|c| bidi::is_rtl_char(*c))
        && spanned != drawn
        && spanned.iter().rev().eq(drawn.iter());

    if reversed_only {
        // `rev()` walks characters, not bytes, so multi-byte Arabic letters
        // survive intact.
        text.chars().rev().collect()
    } else {
        text.to_string()
    }
}

/// Join a page's lines into a single string, top to bottom.
///
/// The plain-text view of the model — `extract_text()` in the eventual Python
/// API. Note it ignores styling entirely: styling never complicates this path.
pub fn lines_to_text(lines: &[TextLine]) -> String {
    lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Partition glyphs into lines by their baselines.
///
/// # Why geometry and not stream order
///
/// A PDF may paint a page's text in any order at all — a writer might emit
/// every heading first, or interleave two columns. The only reliable statement
/// about a line is that its glyphs sit at the same height. PLAN.md §3 makes
/// this a design rule: *positions are ground truth for order*.
fn group_into_lines(glyphs: &[Placed]) -> Vec<Vec<Placed>> {
    if glyphs.is_empty() {
        return Vec::new();
    }

    // Sort top-to-bottom. PDF's y grows upwards, so descending y is reading
    // order down the page.
    let mut sorted: Vec<Placed> = glyphs.to_vec();
    // `f64` is only `PartialOrd` — NaN has no place in an ordering — so
    // `sort_by` needs a total order. `total_cmp` provides one, and a NaN
    // coordinate from a malformed file sorts to one end instead of corrupting
    // the sort or panicking.
    //
    // The keys are the *anchors*, not the raw coordinates: a glyph that does
    // not advance the pen sits wherever its ink lands, which need not be where
    // it belongs in the text (see `anchor_zero_advance`). `sort_by` is stable,
    // so equal anchors keep painting order — which is exactly what holds such a
    // glyph beside the one it was drawn on top of.
    sorted.sort_by(|a, b| {
        b.anchor_across
            .total_cmp(&a.anchor_across)
            .then(a.anchor_along.total_cmp(&b.anchor_along))
    });
    // across, descending. Note b before a: comparing b to a reverses the order.
    // PDF's y increases upwards, so the largest y is the top of the page.
    // Descending y means top to bottom.
    // The sort uses the anchors, not the real coordinates. This is where task 2 matters.
    // Remember the ز drawn 4pt above its line in 3.pdf: its real y is 504, but its anchor was set to its host's 500.
    // Sorting by the anchor keeps it with its line.
    let mut lines: Vec<Vec<Placed>> = Vec::new();
    let mut current: Vec<Placed> = Vec::new();
    let mut current_across = sorted[0].anchor_across;
    let mut current_orientation = sorted[0].glyph.orientation;

    for placed in sorted {
        // Tolerance scales with the type size: 2pt of drift is a different
        // line in 6pt footnotes but the same line in a 40pt heading. Subscripts
        // and diacritics sit slightly off the baseline and must not split it.
        let tolerance = (placed.glyph.style.size * 0.3).max(0.5);

        // Text running a different way is never the same line, however close.
        let turned = placed.glyph.orientation != current_orientation;
        let moved = (placed.anchor_across - current_across).abs() > tolerance;

        if (turned || moved) && !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            current_across = placed.anchor_across;
            current_orientation = placed.glyph.orientation;
        }
        current.push(placed);
    }

    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Build one [`TextLine`] from the glyphs sharing a baseline.
///
/// Returns `None` for a line that produced no text at all, so blank lines do
/// not clutter the output.
///
/// `block` is the direction of the region the line belongs to; it decides any
/// line whose own letters are too evenly split to say.
fn build_line(placed: &[Placed], fonts: &FontMap, block: Direction) -> Option<TextLine> {
    let first = placed.first()?;

    // Left to right, which is the order the glyphs were painted in — the
    // *visual* order we are about to undo.
    let mut ordered: Vec<&Placed> = placed.iter().collect();
    // Stable, so glyphs sharing an anchor keep painting order.
    ordered.sort_by(|a, b| a.anchor_along.total_cmp(&b.anchor_along));

    // Decode every glyph up front. The base direction decides how combining
    // marks are placed, and that cannot be known until the text exists.
    let decoded: Vec<(&Placed, Option<Piece>, bool)> = ordered
        .iter()
        .map(|item| {
            // Whether a source answered at all, as opposed to answering with
            // U+FFFD. The two are told apart where the pieces are consumed.
            let mut decoded_ok = true;
            let piece = match &item.actual {
                // Rung one of the chain: the writer told us outright what this
                // run says, so nothing else is consulted.
                Some(text) => Some(Piece::Actual(text.clone())),
                None => Some(
                    match fonts.decode(&item.glyph.style.font, item.glyph.code) {
                        Some(text) => Piece::Decoded(text),
                        // An unresolvable code becomes U+FFFD, never nothing.
                        // Silently dropping it would turn "we cannot read this"
                        // into "there was nothing here" — the exact deception this
                        // project exists to avoid.
                        //
                        // Note the asymmetry with a font that *maps* a code to
                        // U+FFFD itself, handled below: that is the producer
                        // saying the glyph has no text, which is a statement,
                        // not a failure.
                        None => {
                            decoded_ok = false;
                            Piece::Decoded(char::REPLACEMENT_CHARACTER.to_string())
                        }
                    },
                ),
            };
            (*item, piece, decoded_ok)
        })
        .collect();

    let direction = bidi::line_direction(
        &decoded
            .iter()
            .filter_map(|(_, p, _)| p.as_ref().map(piece_str))
            .collect::<String>(),
        block,
    );

    // Does the producer paint its own spaces on this line?
    //
    // That one question decides how much the gap heuristic below is allowed to
    // do. A producer that paints space glyphs has already told us where the
    // words end, so geometry only has to catch what it missed, and a suspicious
    // gap is more likely to be a sidebearing than a word break. A producer that
    // paints none has delegated the whole job to us: every word boundary on the
    // line exists only as empty space, and missing one glues two words together.
    let explicit_spaces = decoded.iter().any(|(_, piece, _)| {
        piece.as_ref().is_some_and(|p| {
            let t = piece_str(p);
            !t.is_empty() && t.chars().all(char::is_whitespace)
            // does this line contain at least one painted space, meaning a piece that's all whitespace? (!t.is_empty()
            // excludes the empty /ActualText placeholders, because all is true for an empty string, as confirmed above.)
        })
    });
    let gap_fraction = if explicit_spaces {
        WORD_GAP_FRACTION
    } else {
        WORD_GAP_FRACTION_INFERRED
    };

    // Build the line as pieces rather than one string, because decoded glyphs
    // and `/ActualText` need opposite treatment by the reorder below.
    let mut pieces: Vec<Piece> = Vec::new();
    let mut unresolved = 0;

    // The rightmost point any glyph has reached so far — a running *maximum*,
    // not simply the previous glyph's end, so a mark tucked back over its base
    // letter cannot drag the edge leftwards and fake a word gap.
    let mut right_edge: Option<f64> = None;

    // Where combining marks for the current base letter go. See below.
    let mut mark_slot: Option<usize> = None;

    // A hamza-style overlay waiting for the letter it modifies — see
    // `merge_hamza`. Holds the piece's index, the composed character, and the
    // base letter it is composed from.
    let mut pending_hamza: Option<(usize, char, char)> = None;

    for (item, piece, decoded_ok) in decoded {
        let glyph = &item.glyph;
        let Some(piece) = piece else { continue };
        let text = piece_str(&piece).to_string();

        // Two glyphs can both come back as U+FFFD, and they mean opposite
        // things.
        //
        // If **we** could not resolve the code, the character is lost and must
        // be reported — that is `decoded_ok == false`, and the U+FFFD stays.
        //
        // If the **font's own `/ToUnicode`** maps the code to U+FFFD, the
        // producer is stating that this glyph carries no text. Page 5 of
        // `8.pdf` does exactly that for four codes, which draw the second half
        // of a letter whose first half is mapped normally: `<B0> <0634>` is
        // `ش` and `<FB> <FFFD>` is the rest of it. Keeping those turned
        // `التشريعية` into `الت�شريعية` — a word broken by ink that was never
        // text (PLAN.md §10.20).
        if decoded_ok && text.chars().all(|c| c == char::REPLACEMENT_CHARACTER) {
            // Still advances the pen, so `right_edge` is updated below; it just
            // contributes no characters.
            let end = glyph.along() + glyph.advance;
            right_edge = Some(right_edge.map_or(end, |e| e.max(end)));
            continue;
        }

        if text == "\u{FFFD}" {
            unresolved += 1;
        }

        let is_mark = is_mark_glyph(&text);

        // Some PDFs separate words by moving the pen rather than painting a
        // space glyph. Detect that as a gap wider than a fraction of the type
        // size, and only when a space is not already there. A glyph that does
        // not move the pen is drawn on top of its neighbour, so it can never
        // open a word.
        if advances_pen(glyph) {
            if let Some(edge) = right_edge {
                let gap = glyph.along() - edge;
                let already_spaced = matches!(pieces.last(), Some(Piece::Decoded(t)) if t == " ");
                if gap > glyph.style.size * gap_fraction && !already_spaced {
                    pieces.push(Piece::Decoded(" ".to_string()));
                    mark_slot = None;
                }
            }
        }

        // The advance is a magnitude, so it always moves *forward* along the
        // reading axis whichever way that axis points.
        let end = glyph.along() + glyph.advance;
        right_edge = Some(right_edge.map_or(end, |e| e.max(end)));

        // Drop the blank placeholders an `/ActualText` span leaves behind.
        if matches!(&piece, Piece::Actual(t) if t.is_empty()) {
            continue;
        }

        // A space drawn *on top of* a letter separates nothing — it moves no
        // pen and covers no ground. Page 3 of `3.pdf` paints one inside the
        // word `ميزات`, and emitting it split the word in two.
        //
        // The containment test is what makes this safe: a narrow space that
        // merely lacks an advance but stands clear of its neighbours is still a
        // real gap between words, and dropping those cost `1.pdf` the space
        // after a colon.
        if item.overlaid && !text.is_empty() && text.chars().all(char::is_whitespace) {
            continue;
        }

        // A hamza drawn over the letter it belongs to is one letter, not two.
        let merged = pending_hamza
            .take()
            .filter(|_| advances_pen(glyph))
            .and_then(|(slot, composed, base)| {
                merge_hamza(&text, base, composed).map(|merged| (slot, merged))
            });
        if let Some((slot, merged)) = merged {
            if std::env::var_os("QALAM_DBG").is_some() {
                eprintln!(
                    "MERGE slot={slot} at_slot={:?} host={:?} -> {:?} len={}",
                    pieces.get(slot).map(piece_str),
                    text,
                    merged,
                    pieces.len()
                );
            }
            // The overlay is now inside this piece, so its own is dropped.
            pieces.remove(slot);
            pieces.push(Piece::Decoded(merged));
            mark_slot = Some(pieces.len() - 1);
            continue;
        }

        match (is_mark, direction, mark_slot) {
            // An RTL mark is emitted *before* its base, so that the reorder
            // below — which reverses the whole run — lands it *after* the base,
            // where logical order requires it. Inserting each further mark at
            // the same slot keeps their relative order correct through the
            // reversal too.
            (true, Direction::Rtl, Some(slot)) => pieces.insert(slot, piece),
            // An LTR mark already follows its base and stays put; so does a
            // mark with no base to attach to, at the start of a line.
            (true, _, _) => pieces.push(piece),
            (false, _, _) => {
                pieces.push(piece);
                // This base owns any marks that follow it.
                mark_slot = Some(pieces.len() - 1);
            }
        }

        // Remember a hamza-style overlay so the next pen-advancing glyph can
        // absorb it. Only zero-advance glyphs qualify: a hamza that occupies
        // space of its own is a letter in its own right.
        pending_hamza = (!advances_pen(glyph))
            .then(|| decompose_composed(&text))
            .flatten()
            .map(|(composed, base)| (pieces.len() - 1, composed, base));
    }

    // ---- the order-of-operations rule -----------------------------------
    // Step 0: repair numbers whose digits come back in two different scripts.
    // This has to happen *before* the reorder, because the mixture is exactly
    // what breaks it. See `unify_digit_runs`.
    let visual = unify_digit_runs(&assemble_visual(&pieces));

    // Step 1: reorder, while ligatures are still single glyphs.
    let logical = bidi::visual_to_logical(&visual, direction);
    // Step 2: only now normalise. NFKC folds U+FExx presentation forms to base
    // letters and expands `ﻻ` into `ل` + `ا` — in the order the reorder left
    // them, which is the correct one.
    //
    // `.nfkc()` is an iterator adaptor from `unicode-normalization`; it streams
    // characters rather than building an intermediate string.
    let normalised: String = logical.nfkc().collect();

    // Step 3: undo one NFKC artefact. The *isolated* presentation forms of the
    // tashkeel decompose with a SPACE as their base — NFKC(U+FC60) is
    // `SPACE + FATHA + SHADDA` — because a mark shown alone needs something to
    // sit on. Here the mark is not alone: it belongs to the letter beside it,
    // and that space would split a word in half. Observed on page 5 of the
    // fixture, where `تتضمّن` came out as `تتض َّمن`.
    let text = tidy_whitespace(&strip_mark_bases(&strip_tatweel(&normalised)));
    if std::env::var_os("QALAM_DBG").is_some() && text.contains("\u{0625}\u{0625}") {
        eprintln!(
            "PIECES: {:?}",
            pieces.iter().map(piece_str).collect::<Vec<_>>()
        );
    }
    if text.is_empty() {
        return None;
    }

    Some(TextLine {
        text,
        baseline: first.glyph.y,
        bbox: line_bbox(&ordered),
        direction,
        style: dominant_style(placed),
        unresolved,
        glyph_count: placed.len(),
    })
}

/// A fragment of a line, tagged by where its text came from.
#[derive(Debug, Clone)]
enum Piece {
    /// Text decoded from glyph codes: still in **visual** order.
    Decoded(String),
    /// Text taken from `/ActualText`: already in **logical** order.
    Actual(String),
}

/// Assemble the pieces into the visual-order string the reorder expects.
///
/// # A piece is an atom, and the line reversal must not reach inside it
///
/// Decoded glyphs arrive in visual order, and the reorder below turns the line
/// into logical order by reversing it. That is right for a run of single
/// characters — but two kinds of piece are **already logical** and would be
/// scrambled by it:
///
/// - **`/ActualText`**, which a human wrote for a human.
/// - **A ligature glyph whose `/ToUnicode` value is several characters.** One
///   glyph, several letters, given in reading order. `26.pdf` maps 14
///   such codes: `لم`, `لج`, `بح`, `في`, `هم`, `لله`. Reversing inside them
///   turns `المعظم` into `املعظم` — the lam and meem swapped.
///
/// Both are handled the same way: reverse the piece on the way in, so the
/// line's reversal puts it back. Single-character pieces are unaffected, so the
/// rule can simply be applied to every piece.
///
/// # Why the first corpus never showed this
///
/// Its ligatures mapped to *single* presentation-form codepoints — `ﻻ` is one
/// character until NFKC expands it, and NFKC runs after the reorder (PLAN.md
/// §3). Here the CMap gives base letters directly, so there is nothing left to
/// defer and the ordering has to be right at this step.
///
/// This is exact for a piece of one direction, which is what ligatures and
/// `/ActualText` spans are in practice. It carries the same caveat as the whole
/// visual-to-logical inversion (see `bidi.rs`).
fn assemble_visual(pieces: &[Piece]) -> String {
    let mut visual = String::new();
    for piece in pieces {
        let text = piece_str(piece);
        if needs_pre_reversal(text) {
            visual.extend(text.chars().rev());
        } else {
            visual.push_str(text);
        }
    }
    visual
}

/// Will the reorder reverse this piece, and so must we pre-reverse it?
///
/// The question is about the **piece**, not the line it sits in: the reorder
/// reverses right-to-left runs wherever they occur, so an Arabic phrase inside
/// a Latin line needs the same treatment as one inside an Arabic line.
///
/// # Digits are left-to-right, even in Arabic
///
/// This is where an over-broad rule did real damage. `26.pdf` has a
/// glyph whose `/ToUnicode` value is the **three characters `201`** — a single
/// glyph for a year's leading digits. Reversing it produced `102`, so
/// `(2016 - 2017)` came back as `(1026 - 1027)`: not visibly broken, just
/// quietly the wrong number, which is far worse.
///
/// Numbers read left to right in every script. Arabic-Indic digits `٠`–`٩` are
/// bidi class AN and Latin ones EN, and **neither is reversed** by the
/// algorithm — so neither may be pre-reversed here. Only a run containing a
/// strong right-to-left *letter* qualifies.
fn needs_pre_reversal(text: &str) -> bool {
    // `chars().count()` rather than `len()`: the latter counts UTF-8 bytes,
    // and every Arabic character is two of them, so it would treat every
    // single letter as multi-character.
    text.chars().count() > 1
        && text
            .chars()
            .any(|c| bidi::is_rtl_char(c) && digit_system(c).is_none())
}

/// Which numeral system a digit belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Digits {
    /// `0`–`9`, U+0030–0039. Bidi class EN (European Number).
    Latin,
    /// `٠`–`٩`, U+0660–0669. Bidi class AN (Arabic Number).
    Arabic,
    /// `۰`–`۹`, U+06F0–06F9, used for Persian and Urdu. Also EN.
    Extended,
}

/// Classify a character as a digit, or not one.
fn digit_system(c: char) -> Option<Digits> {
    match c as u32 {
        0x0030..=0x0039 => Some(Digits::Latin),
        0x0660..=0x0669 => Some(Digits::Arabic),
        0x06F0..=0x06F9 => Some(Digits::Extended),
        _ => None,
    }
}

/// Rewrite a digit into another system, keeping its value.
fn convert_digit(c: char, to: Digits) -> char {
    let Some(from) = digit_system(c) else {
        return c;
    };
    let base = |system| match system {
        Digits::Latin => 0x0030,
        Digits::Arabic => 0x0660,
        Digits::Extended => 0x06F0,
    };
    // The three blocks are laid out in the same order, so the offset carries
    // straight across.
    let value = c as u32 - base(from);
    char::from_u32(base(to) + value).unwrap_or(c)
}

/// Make every number use a single numeral system.
///
/// # Why a number in two scripts is not merely ugly
///
/// `26.pdf` has fonts whose `/ToUnicode` maps most digit glyphs to one
/// script and a few to the other: `2017` arrives as `20١7` — Latin two, zero
/// and seven around an Arabic-Indic one. The rendered page shows `2017`
/// throughout, so this is the file's map being inconsistent, not the document.
///
/// The damage is out of all proportion to the cause. Latin digits are bidi
/// class **EN** and Arabic-Indic ones are **AN**, so a mixed number is not one
/// run but three, and the reorder moves them independently: `20١7` comes out
/// `1027`. The digits are not merely in the wrong script, they are in the wrong
/// *order*, and the number is silently wrong rather than obviously broken.
///
/// So each maximal run of digits is unified to whichever script most of its
/// digits already use. That is a repair, not a guess: **a number cannot be
/// written in two numeral systems at once**, so a run that appears to be is
/// certainly the map's fault, and the majority is the best evidence available
/// of what it should have been.
///
/// Runs are broken by any non-digit, so `2016 - ٢٠١٧` keeps both intact.
fn unify_digit_runs(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;

    while i < chars.len() {
        let Some(_) = digit_system(chars[i]) else {
            out.push(chars[i]);
            i += 1;
            continue;
        };

        // Take the whole run of digits.
        // TODO fix the decimal point and the , seperator for example 1,635 each on is a digit.
        let start = i;
        while i < chars.len() && digit_system(chars[i]).is_some() {
            i += 1;
        }
        let run = &chars[start..i];

        // Which script wins? Count each, and keep the run as it is when there
        // is nothing to fix.
        let mut counts = [0usize; 3];
        for c in run {
            match digit_system(*c) {
                Some(Digits::Latin) => counts[0] += 1,
                Some(Digits::Arabic) => counts[1] += 1,
                Some(Digits::Extended) => counts[2] += 1,
                None => {}
            }
        }
        let mixed = counts.iter().filter(|n| **n > 0).count() > 1;
        if !mixed {
            out.extend(run);
            continue;
        }

        // Ties go to Latin: it is the more common encoding in these files, and
        // an arbitrary but fixed choice beats a result that depends on order.
        let target = if counts[1] > counts[0] && counts[1] >= counts[2] {
            Digits::Arabic
        } else if counts[2] > counts[0] && counts[2] > counts[1] {
            Digits::Extended
        } else {
            Digits::Latin
        };
        out.extend(run.iter().map(|c| convert_digit(*c, target)));
    }
    out
}

/// Split a composed Arabic letter into itself and the base it is built on.
///
/// `إ` is canonically `ا` plus a hamza below, `ؤ` is `و` plus a hamza above,
/// and so on. Returns `None` for anything that is a letter in its own right.
///
/// The decomposition is asked of Unicode rather than tabulated, so the set is
/// whatever the standard says it is.
fn decompose_composed(text: &str) -> Option<(char, char)> {
    let mut chars = text.chars();
    let composed = chars.next()?;
    if chars.next().is_some() {
        // More than one character is a ligature or an expansion, not a letter
        // with a mark on it.
        return None;
    }

    let mut parts = text.nfd();
    let base = parts.next()?;
    let mark = parts.next()?;

    // Exactly one base and one combining mark, and the mark must really be one.
    if parts.next().is_some() || !is_combining_mark(mark) || base == composed {
        return None;
    }
    Some((composed, base))
}

/// Fold a hamza overlay into the glyph it was drawn over.
///
/// # Why the letter arrives twice
///
/// `8.pdf` renders `لإ` as two glyphs at the **same x**: a `لا` ligature that
/// advances the pen, and a zero-advance `إ` painted on top of it. Both carry
/// Unicode, so emitting both gives `لا` *and* `إ` — one alef too many, which
/// is how `والإدارية` became `والإإدارية`.
///
/// The overlay is not an extra letter; it says the alef already in the host is
/// really an alef-with-hamza. So the host's copy of that base letter is
/// replaced by the composed character.
///
/// Returns `None` unless the host contains **exactly one** occurrence of the
/// base letter. With two, there is no way to tell which the hamza belongs to,
/// and guessing would move it onto the wrong letter. The host may instead
/// already *contain* the composed letter, where the font supplied a ligature
/// and painted the hamza over it anyway; then the overlay adds nothing.
fn merge_hamza(host: &str, base: char, composed: char) -> Option<String> {
    // The host already carries the composed letter — the font supplied a `لإ`
    // ligature *and* painted a hamza over it. The overlay is then redundant,
    // and the host stands as it is.
    if host.contains(composed) {
        return Some(host.to_string());
    }

    // Otherwise the host holds the bare letter and the overlay says which one
    // wears the hamza. Exactly one occurrence, or there is no way to tell which
    // it belongs to and guessing would put it on the wrong letter.
    if host.chars().filter(|c| *c == base).count() != 1 {
        return None;
    }
    Some(
        host.chars()
            .map(|c| if c == base { composed } else { c })
            .collect(),
    )
}

/// Remove the tatweel where it is justification, and keep it where it is not.
///
/// U+0640 is not a letter. It carries no sound and changes no meaning: a line
/// is justified in Arabic by widening words rather than spaces, and the tatweel
/// is the bar that does the widening. NFKC leaves it exactly where it found it,
/// so `تأدية` stays `تأديــة` — the same word with typesetting spelled into it.
///
/// Two very different routes lead here. A well behaved file names the character
/// outright, as `16.pdf` and `bar_Persons.pdf` do. A badly behaved one has no
/// name for its stretched glyphs at all, and [`crate::truetype`] recognises
/// them by their outlines — without which `30_doc3.pdf` reports them as a
/// letter and `تاریخ` arrives as `تاااااریخ`.
///
/// # Why position decides it
///
/// Not every tatweel is typesetting. `١٤٤٦هـ` marks a Hijri year, and there the
/// bar is part of how the abbreviation is written — `12.pdf` has both that and
/// `رقم 2)هـ(`. Dropping it there loses something the author wrote.
///
/// The two cases are told apart by where the bar sits. Justification stretches
/// the *join* between two letters, so it is always surrounded by them. The
/// abbreviation's tatweel trails at the end of its word with nothing after it.
/// So a run of tatweels goes only when a letter stands on both sides of it.
fn strip_tatweel(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;

    while i < chars.len() {
        if chars[i] != crate::truetype::TATWEEL {
            out.push(chars[i]);
            i += 1;
            continue;
        }

        // The whole run at once: a stretched join is several bars wide, and the
        // ones in the middle have no letter beside them to be judged by.
        let start = i;
        while i < chars.len() && chars[i] == crate::truetype::TATWEEL {
            i += 1;
        }

        let joined = start
            .checked_sub(1)
            .and_then(|before| chars.get(before))
            .is_some_and(|c| is_arabic_letter(*c))
            && chars.get(i).is_some_and(|c| is_arabic_letter(*c));

        if !joined {
            for _ in start..i {
                out.push(crate::truetype::TATWEEL);
            }
        }
    }

    out
}

/// Is this a letter of the Arabic script, as opposed to a mark or a digit?
///
/// Deliberately narrow. A tatweel between two *marks* or two digits is not a
/// stretched join, and only a letter can be joined to in the first place.
fn is_arabic_letter(c: char) -> bool {
    c.is_alphabetic() && matches!(c as u32, 0x0600..=0x06FF | 0x0750..=0x077F | 0xFB50..=0xFEFF)
}

/// Remove the placeholder space that NFKC puts before an isolated mark.
///
/// A space directly followed by a combining mark is not real text: it is the
/// base that Unicode's compatibility decomposition supplies so an isolated mark
/// has something to render on. In extracted PDF text the mark always belongs to
/// a neighbouring letter, so the space is spurious.
fn strip_mark_bases(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    chars
        .iter()
        .enumerate()
        .filter(|(i, c)| {
            // Keep everything except a space whose next character is a mark.
            !(**c == ' ' && chars.get(i + 1).copied().is_some_and(is_combining_mark))
        })
        .map(|(_, c)| *c)
        .collect()
}

/// The text of a piece, whatever its kind.
fn piece_str(piece: &Piece) -> &str {
    match piece {
        Piece::Decoded(t) | Piece::Actual(t) => t.as_str(),
    }
}

/// Is this glyph a combining mark rather than a letter?
///
/// # Why this matters: the tashkeel bug
///
/// Arabic vowel marks (tashkeel) — shadda, fatha, the tanween — are painted as
/// separate glyphs positioned *over* the letter they modify. In a real file
/// they arrive with an advance of zero and an `x` that sits **inside** the
/// preceding letter's span, because that is where the mark belongs visually.
///
/// Tracking "where the last glyph ended" therefore walks backwards at every
/// mark, and the following letter then looks far away — so the word-gap rule
/// fires and splits a word in half. Observed on page 5 of the test fixture:
/// `تتضمّن` came out as `تتض َّمن`.
///
/// Two independent guards, either of which alone fixes it: the running maximum
/// in `build_line`, and this test, which stops a mark from opening a word.
fn is_mark_glyph(text: &str) -> bool {
    if text.is_empty() {
        // An `/ActualText` placeholder, not a mark.
        return false;
    }

    // Ask what the character *becomes*, not what it is. A code may decode to a
    // presentation form such as U+FC60 whose normalised value is a pair of
    // marks; testing the raw character would miss it. The leading space is the
    // decomposition's placeholder base (see `strip_mark_bases`).
    let normalised: String = text.nfkc().collect();
    let stripped = normalised.trim_start_matches(' ');
    !stripped.is_empty() && stripped.chars().all(is_combining_mark)
}

/// Does this glyph move the pen?
///
/// Kept separate from [`is_mark_glyph`] because the two questions only look
/// alike. Every combining mark has a negligible advance, but **not every glyph
/// with a negligible advance is a mark**: page 3 of `3.pdf` draws the `ز` of
/// `ميزات` as a zero-advance overlay, and treating that letter as a mark moved
/// it to the wrong side of its neighbour and produced `مياز ت`.
///
/// A glyph that does not move the pen cannot separate two words, which is all
/// the word-gap rule needs to know.
fn advances_pen(glyph: &Glyph) -> bool {
    // Relative to the type size, so the threshold scales with the text.
    const NEGLIGIBLE: f64 = 0.05;
    glyph.advance.abs() >= glyph.style.size * NEGLIGIBLE
}

/// Is this character a combining mark that renders on top of another?
///
/// Covers Arabic tashkeel in both their base and presentation-form encodings,
/// plus the generic combining-diacritical block. This is not a full Unicode
/// category lookup — that would need a property table this crate does not carry
/// — but it covers every mark an Arabic document produces.
fn is_combining_mark(c: char) -> bool {
    matches!(c as u32,
        // Combining Diacritical Marks (Latin, but they appear in mixed text).
        0x0300..=0x036F
        // Arabic tashkeel: fatha, damma, kasra, shadda, sukun, the tanween.
        | 0x064B..=0x065F
        // Superscript alef.
        | 0x0670
        // Quranic annotation and Arabic Extended-A marks.
        | 0x06D6..=0x06ED
        | 0x08D3..=0x08FF
        // Presentation forms of the tashkeel (U+FE70–FE7F are shadda pairs and
        // isolated marks; they normalise to the U+064x forms above).
        | 0xFE70..=0xFE7F
    )
}

/// How wide a gap, as a fraction of the type size, means a word break on a line
/// whose producer *does* paint space glyphs.
///
/// Tuned low: a missing space is harder to notice and harder to fix than an
/// extra one, and inter-letter spacing within an Arabic word is very small.
/// It cannot go much lower, though, because a real non-break can reach 0.20 em
/// here: `26.pdf` leaves that much air between a full stop and the
/// letter beside it, and reading that as a word break puts a space before the
/// full stop.
const WORD_GAP_FRACTION: f64 = 0.25;

/// The same threshold for a line that contains no space glyph at all.
///
/// Every word boundary on such a line is empty space and nothing else, so the
/// cost of being conservative is not a stray space but a whole line run
/// together. Justified text is what forces the value down: the gap is the
/// justification stretch, so it differs line by line, and in `31_lebenon.pdf` it
/// ranges from 0.18 em to 0.37 em at the same type size. A threshold of 0.25 em
/// cuts straight through that spread and spaces roughly half the lines — which
/// is why the failure looks random rather than systematic.
///
/// 0.15 em sits below the whole spread while staying clear of the widest gap
/// *inside* a word in that file, which is 0.10 em.
const WORD_GAP_FRACTION_INFERRED: f64 = 0.15;

/// Collapse runs of whitespace and trim the ends.
///
/// Extracted lines routinely carry leading indent spaces and doubled spaces
/// from kerning gaps. Normalising them makes golden-file comparison meaningful.
fn tidy_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The bounding box of a line's glyphs.
///
/// Heights are approximated from the type size, because a glyph's real ink
/// extent needs the font program's per-glyph bounding boxes — more work than
/// any current consumer justifies.
fn line_bbox(glyphs: &[&Placed]) -> Rect {
    let mut x0 = f64::INFINITY;
    let mut x1 = f64::NEG_INFINITY;
    let mut y0 = f64::INFINITY;
    let mut y1 = f64::NEG_INFINITY;

    for placed in glyphs {
        let g = &placed.glyph;
        // A rotated glyph advances along y, so its box must grow that way.
        let (ax, ay) = match g.orientation {
            crate::types::TextOrientation::Rightward => (g.advance, 0.0),
            crate::types::TextOrientation::Leftward => (-g.advance, 0.0),
            crate::types::TextOrientation::Upward => (0.0, g.advance),
            crate::types::TextOrientation::Downward => (0.0, -g.advance),
        };
        x0 = x0.min(g.x).min(g.x + ax);
        x1 = x1.max(g.x).max(g.x + ax);
        let _ = ay;
        // Descenders drop below the baseline, ascenders rise above it. These
        // fractions are the usual rough proportions of a Latin/Arabic face.
        y0 = y0.min(g.y - g.style.size * 0.25).min(g.y + ay);
        y1 = y1.max(g.y + g.style.size * 0.75).max(g.y + ay);
    }

    // An empty slice would leave the infinities in place; the caller only ever
    // passes a non-empty line, but returning a degenerate rect is safer than
    // asserting.
    if x0.is_infinite() {
        return Rect::new(0.0, 0.0, 0.0, 0.0);
    }
    Rect::new(x0, y0, x1, y1)
}

/// The style shared by most of a line's glyphs.
///
/// A plain count rather than anything cleverer: lines are near-uniform, and the
/// majority style is what a reader would call "the style of this line".
fn dominant_style(glyphs: &[Placed]) -> Style {
    let mut best: Option<(&Style, usize)> = None;

    for candidate in glyphs {
        let count = glyphs
            .iter()
            .filter(|g| g.glyph.style.merges_with(&candidate.glyph.style))
            .count();

        // `is_none_or` keeps the first style seen when counts tie, which makes
        // the result deterministic rather than dependent on iteration order.
        if best.is_none_or(|(_, best_count)| count > best_count) {
            best = Some((&candidate.glyph.style, count));
        }
    }

    best.map(|(style, _)| style.clone())
        .unwrap_or_else(|| Style {
            color: crate::types::Color::BLACK,
            font: String::new(),
            size: 0.0,
            render_mode: crate::types::TextRenderMode::Fill,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Color, TextRenderMode};

    /// Build a glyph carrying a literal character, bypassing font lookup.
    ///
    /// L3's logic is about order and normalisation, not about fonts, so the
    /// tests below drive it with text directly. `code` is unused by the
    /// reconstruction path once a decoder is supplied.
    fn glyph(x: f64, y: f64, size: f64) -> Glyph {
        Glyph {
            code: 0,
            x,
            y,
            advance: size * 0.5,
            style: Style {
                color: Color::BLACK,
                font: "F".to_string(),
                size,
                render_mode: TextRenderMode::Fill,
            },
            orientation: crate::types::TextOrientation::Rightward,
        }
    }

    /// Wrap glyphs as [`Placed`] with no `/ActualText` override.
    fn placed(glyphs: Vec<Glyph>) -> Vec<Placed> {
        glyphs
            .into_iter()
            .map(|glyph| Placed {
                anchor_along: glyph.along(),
                anchor_across: glyph.across(),
                overlaid: false,
                glyph,
                actual: None,
            })
            .collect()
    }

    /// Run steps 2 and 3 — reorder then normalise — on a visual-order string.
    ///
    /// This is the heart of M2 isolated from geometry and fonts.
    fn visual_to_text(visual: &str) -> String {
        let direction = bidi::detect_direction(visual);
        let logical = bidi::visual_to_logical(visual, direction);
        tidy_whitespace(&logical.nfkc().collect::<String>())
    }

    #[test]
    fn the_frozen_ligature_regression() {
        // PLAN.md §10.1 and §7. This is the exact line our fixture's page 4
        // paints, as presentation forms in visual (left-to-right) order —
        // the string L2 hands to L3.
        //
        // Logical answer: هذا الدليل إرشادي ولا يغني عن الرجوع إلى
        // The test must fail if `ولا` ever comes out as `وال`.
        let visual = "\u{FE90}\u{FEDF}\u{0625} \u{0639}\u{FEEE}\u{062C}\u{FEA3}\u{FEDF}\u{0627} \
                      \u{FEE6}\u{0639} \u{FEF2}\u{FEE7}\u{FEE0}\u{FEA9} \u{FEFB}\u{FEEE} \
                      \u{FEF3}\u{062F}\u{FE8E}\u{FEB7}\u{0631}\u{0625} \
                      \u{FEDE}\u{FEF4}\u{FEDF}\u{FEAA}\u{FEDF}\u{0627} \u{0627}\u{FEAC}\u{FEEB}";

        let text = visual_to_text(visual);

        // The assertion the whole project turns on.
        assert!(
            text.contains("\u{0648}\u{0644}\u{0627}"),
            "expected `ولا` in: {text}"
        );
        assert!(
            !text.contains("\u{0648}\u{0627}\u{0644}"),
            "produced the `وال` corruption: {text}"
        );

        // The first word logically is `هذا`, which is painted *last* (rightmost).
        assert!(text.starts_with("\u{0647}\u{0630}\u{0627}"), "got: {text}");
    }

    #[test]
    fn normalising_before_reordering_would_corrupt_the_ligature() {
        // Proof by demonstration that the order is not interchangeable. This
        // test does it the WRONG way round on purpose and asserts the damage,
        // so that anyone tempted to swap the steps sees exactly what breaks.
        let visual = "\u{FEFB}\u{FEEE}"; // lam-alef ligature, then waw

        // Wrong order: NFKC first splits `ﻻ` into two characters, and the
        // reorder then reverses them.
        let normalised_first: String = visual.nfkc().collect();
        let then_reordered = bidi::visual_to_logical(&normalised_first, Direction::Rtl);
        assert!(
            then_reordered.contains("\u{0627}\u{0644}"),
            "the wrong order should produce alef-lam (`ال`), got: {then_reordered}"
        );

        // Right order: reorder while it is still one glyph, then expand.
        let right = visual_to_text(visual);
        assert!(
            right.contains("\u{0644}\u{0627}"),
            "the right order should produce lam-alef (`لا`), got: {right}"
        );
        assert_ne!(then_reordered, right);
    }

    #[test]
    fn nfkc_folds_presentation_forms_to_base_letters() {
        // U+FE8E is alef-final; it must become plain alef U+0627.
        let text = visual_to_text("\u{FE8E}");
        assert_eq!(text, "\u{0627}");

        // Nothing in the U+FBxx–U+FExx presentation ranges should survive.
        let mixed = visual_to_text("\u{FEDF}\u{FEE0}\u{FE94}");
        assert!(
            !mixed.chars().any(|c| matches!(c as u32,
                0xFB50..=0xFDFF | 0xFE70..=0xFEFF)),
            "presentation forms survived: {mixed:?}"
        );
    }

    #[test]
    fn a_multi_codepoint_mapping_survives_the_pipeline() {
        // The `01AE → U+0651 U+064B` case: shadda plus fathatan. Both marks
        // must still be there after reordering and normalisation.
        let text = visual_to_text("\u{0628}\u{0651}\u{064B}");
        assert!(text.contains('\u{0651}'));
        assert!(text.contains('\u{064B}'));
    }

    #[test]
    fn latin_text_passes_through_untouched() {
        assert_eq!(visual_to_text("Section 3.1"), "Section 3.1");
    }

    #[test]
    fn glyphs_are_grouped_by_baseline_not_stream_order() {
        // Painted out of order — second line first — as a PDF is free to do.
        let glyphs = vec![
            glyph(10.0, 100.0, 12.0),
            glyph(20.0, 100.0, 12.0),
            glyph(10.0, 200.0, 12.0),
        ];
        let lines = group_into_lines(&placed(glyphs));
        assert_eq!(lines.len(), 2);
        // Top of the page first: y=200 before y=100.
        assert_eq!(lines[0][0].glyph.y, 200.0);
        assert_eq!(lines[1].len(), 2);
    }

    #[test]
    fn small_baseline_drift_does_not_split_a_line() {
        // Diacritics and subscripts sit slightly off the baseline.
        let glyphs = vec![glyph(10.0, 100.0, 12.0), glyph(20.0, 101.5, 12.0)];
        assert_eq!(group_into_lines(&placed(glyphs)).len(), 1);

        // The same 1.5pt drift in 4pt type *is* a different line, because the
        // tolerance scales with the type size.
        let small = vec![glyph(10.0, 100.0, 4.0), glyph(20.0, 101.5, 4.0)];
        assert_eq!(group_into_lines(&placed(small)).len(), 2);
    }

    #[test]
    fn a_nan_coordinate_does_not_panic_the_sort() {
        // `sort_by` requires a total order; `f64` alone does not provide one.
        let mut glyphs = vec![glyph(10.0, 100.0, 12.0), glyph(20.0, 100.0, 12.0)];
        glyphs[1].y = f64::NAN;
        let lines = group_into_lines(&placed(glyphs));
        assert_eq!(lines.iter().map(|l| l.len()).sum::<usize>(), 2);
    }

    // ---- hamza overlays --------------------------------------------------

    #[test]
    fn a_composed_letter_decomposes_to_its_base() {
        // Asked of Unicode rather than tabulated, so the set is whatever the
        // standard says it is.
        assert_eq!(
            decompose_composed("\u{0625}"),
            Some(('\u{0625}', '\u{0627}'))
        ); // إ → ا
        assert_eq!(
            decompose_composed("\u{0623}"),
            Some(('\u{0623}', '\u{0627}'))
        ); // أ → ا
        assert_eq!(
            decompose_composed("\u{0624}"),
            Some(('\u{0624}', '\u{0648}'))
        ); // ؤ → و
        assert_eq!(
            decompose_composed("\u{0626}"),
            Some(('\u{0626}', '\u{064A}'))
        ); // ئ → ي

        // A plain letter is not composed of anything.
        assert_eq!(decompose_composed("\u{0627}"), None);
        // Nor is a ligature or an expansion.
        assert_eq!(decompose_composed("\u{0644}\u{0627}"), None);
        assert_eq!(decompose_composed(""), None);
    }

    #[test]
    fn a_hamza_overlay_replaces_the_bare_letter_it_sits_on() {
        // `8.pdf` paints a zero-advance `إ` on top of the glyph carrying the
        // alef it belongs to. The overlay is not a second letter; it says the
        // alef already there wears a hamza.
        assert_eq!(
            merge_hamza("\u{0644}\u{0627}", '\u{0627}', '\u{0625}').as_deref(),
            Some("\u{0644}\u{0625}") // لا + إ overlay → لإ
        );
        assert_eq!(
            merge_hamza("\u{0627}", '\u{0627}', '\u{0623}').as_deref(),
            Some("\u{0623}") // ا + أ overlay → أ
        );
    }

    #[test]
    fn a_hamza_over_a_ligature_that_already_has_one_is_redundant() {
        // The same font supplies a `لإ` ligature *and* paints the hamza over
        // it. Keeping both gave `والإدارية` an extra hamza: `والإإدارية`.
        assert_eq!(
            merge_hamza("\u{0644}\u{0625}", '\u{0627}', '\u{0625}').as_deref(),
            Some("\u{0644}\u{0625}")
        );
    }

    #[test]
    fn an_ambiguous_host_is_left_alone() {
        // Two alefs and one hamza: nothing says which wears it, and putting it
        // on the wrong one would be worse than leaving the overlay separate.
        assert_eq!(
            merge_hamza("\u{0627}\u{0644}\u{0627}", '\u{0627}', '\u{0625}'),
            None
        );
        // A host with no alef at all is not the letter this hamza belongs to.
        assert_eq!(merge_hamza("\u{0645}", '\u{0627}', '\u{0625}'), None);
    }

    #[test]
    fn a_font_may_declare_a_glyph_to_carry_no_text() {
        // `8.pdf` renders some letters in two pieces and maps the second to
        // U+FFFD in its own `/ToUnicode`. That is a statement — "this glyph is
        // ink, not text" — and the opposite of the U+FFFD we emit when a code
        // defeats us.
        let mut raw = crate::types::RawFont::new(crate::types::FontInfo {
            resource_name: "T1_0".to_string(),
            subtype: "Type1".to_string(),
            base_font: None,
            encoding: None,
            code_to_unicode: crate::types::CodeToUnicode::ToUnicode,
        });
        raw.to_unicode = Some(b"2 beginbfchar\n<B0> <0634>\n<FB> <FFFD>\nendbfchar".to_vec());
        let font = crate::font::Font::from_raw(raw);

        // Both codes resolve; one resolves *to* the replacement character.
        assert_eq!(font.decode(0xB0).as_deref(), Some("\u{0634}"));
        assert_eq!(font.decode(0xFB).as_deref(), Some("\u{FFFD}"));
        // A code the map does not mention resolves to nothing at all, which is
        // the failure case and must stay distinguishable.
        assert_eq!(font.decode(0x01), None);
    }

    #[test]
    fn unresolved_glyphs_are_counted_for_the_detector() {
        let line = TextLine {
            text: "x".to_string(),
            baseline: 0.0,
            bbox: Rect::new(0.0, 0.0, 1.0, 1.0),
            direction: Direction::Ltr,
            style: dominant_style(&placed(vec![glyph(0.0, 0.0, 12.0)])),
            unresolved: 3,
            glyph_count: 12,
        };
        assert!((line.resolution_rate() - 0.75).abs() < 1e-9);
    }

    #[test]
    fn dominant_style_is_the_majority_not_the_first() {
        let mut a = glyph(0.0, 0.0, 24.0);
        a.style.color = Color::Rgb(1.0, 0.0, 0.0);
        let b = glyph(10.0, 0.0, 12.0);
        let c = glyph(20.0, 0.0, 12.0);

        // One red 24pt glyph, two black 12pt ones.
        let style = dominant_style(&placed(vec![a, b, c]));
        assert!((style.size - 12.0).abs() < 1e-9);
        assert!(style.color.is_black());
    }

    // ---- combining marks (tashkeel) --------------------------------------

    #[test]
    fn the_tashkeel_word_split_regression() {
        // Page 5 of the fixture, the word `تتضمّن`, exactly as painted: visual
        // (left-to-right) order, with U+FC60 — the *isolated* shadda-with-fatha
        // ligature — drawn on top of the meem.
        //
        // It used to come out as `تتض َّمن`: a space in the middle of the word,
        // and the marks landing before their base letter instead of after.
        let glyphs = vec![
            // noon, meem, then the mark sitting inside the meem's span,
            // then dad, teh, teh.
            (366.517, 7.546, "\u{FEE6}"),
            (374.063, 7.040, "\u{FEE4}"),
            (377.418, 1.353, "\u{FC60}"),
            (381.103, 9.526, "\u{FEC0}"),
            (390.629, 4.345, "\u{FE98}"),
            (394.974, 3.883, "\u{FE97}"),
        ];

        let mut pieces = Vec::new();
        let mut slot: Option<usize> = None;
        for (x, adv, text) in &glyphs {
            let mut g = glyph(*x, 610.16, 11.0);
            g.advance = *adv;
            let piece = Piece::Decoded((*text).to_string());
            if is_mark_glyph(text) {
                match slot {
                    Some(i) => pieces.insert(i, piece),
                    None => pieces.push(piece),
                }
            } else {
                pieces.push(piece);
                slot = Some(pieces.len() - 1);
            }
        }

        let visual = assemble_visual(&pieces);
        let logical = bidi::visual_to_logical(&visual, Direction::Rtl);
        let text = tidy_whitespace(&strip_mark_bases(&logical.nfkc().collect::<String>()));

        assert_eq!(
            text,
            "\u{062A}\u{062A}\u{0636}\u{0645}\u{064E}\u{0651}\u{0646}"
        );
        assert!(!text.contains(' '), "a space split the word: {text:?}");
    }

    #[test]
    fn an_isolated_mark_form_is_recognised_through_normalisation() {
        // U+FC60 is a letter by category and has a non-zero advance, so neither
        // a raw character test nor an advance test alone would spot it. What
        // gives it away is that it *normalises* to nothing but marks.
        assert!(is_mark_glyph("\u{FC60}"));
        assert!(is_mark_glyph("\u{064B}"));

        // An ordinary letter is not a mark, whatever its advance.
        assert!(!is_mark_glyph("\u{FEE4}"));
        assert!(!is_mark_glyph("\u{0632}"));
    }

    #[test]
    fn a_zero_advance_letter_is_not_a_mark() {
        // Page 3 of `3.pdf` draws the `ز` of `ميزات` with zero advance, on top
        // of its neighbour. Reading "does not move the pen" as "is a combining
        // mark" moved it to the wrong side of that neighbour and produced
        // `مياز ت`. The two questions are separate.
        let mut zero = glyph(0.0, 0.0, 12.0);
        zero.advance = 0.0;

        assert!(!advances_pen(&zero), "a zero advance does not move the pen");
        assert!(!is_mark_glyph("\u{0632}"), "but `ز` is still a letter");
    }

    #[test]
    fn a_mark_never_opens_a_word() {
        // A mark is painted over the letter before it, at an x *inside* that
        // letter's span. Treating it as a normal glyph made the running edge
        // walk backwards and faked a word gap for the next letter.
        let mut base = glyph(100.0, 0.0, 11.0);
        base.advance = 7.0;
        let mut mark = glyph(103.0, 0.0, 11.0);
        mark.advance = 0.0;
        let next = glyph(107.0, 0.0, 11.0);

        let page = PageGlyphs {
            glyphs: vec![base, mark, next],
            ..Default::default()
        };
        // With an empty font map every glyph is U+FFFD, so no space glyph can
        // come from decoding — any space would be one we invented.
        let lines = reconstruct(&page, &FontMap::default());
        assert_eq!(lines.len(), 1);
        assert!(
            !lines[0].text.contains(' '),
            "invented a gap: {:?}",
            lines[0].text
        );
    }

    /// A font that decodes byte codes through `/WinAnsiEncoding`, so a test can
    /// paint a real space glyph (code 32) rather than only unresolvable ones.
    fn winansi_font() -> FontMap {
        let mut raw = crate::types::RawFont::new(crate::types::FontInfo {
            resource_name: "F".to_string(),
            subtype: "TrueType".to_string(),
            base_font: None,
            encoding: Some("WinAnsiEncoding".to_string()),
            code_to_unicode: crate::types::CodeToUnicode::EncodingOnly,
        });
        raw.base_encoding = Some("WinAnsiEncoding".to_string());
        FontMap::from_raw(vec![raw])
    }

    /// Three glyphs on one baseline, the third pushed `gap` beyond the second.
    fn line_with_gap(codes: [u32; 3], gap: f64) -> Vec<Glyph> {
        let size = 13.0;
        let advance = 5.0;
        let mut out = Vec::new();
        let mut x = 100.0;
        for (i, code) in codes.iter().enumerate() {
            let mut g = glyph(x, 0.0, size);
            g.code = *code;
            g.advance = advance;
            x += advance + if i == 1 { gap } else { 0.0 };
            out.push(g);
        }
        out
    }

    #[test]
    fn a_justified_line_without_space_glyphs_still_gets_its_words_split() {
        // `31_lebenon.pdf` is justified and paints no space glyph at all: the only
        // record of a word boundary is the stretch between two glyphs, and that
        // stretch is whatever the line's justification needed — 0.18 em on a
        // tight line, 0.37 em on a loose one. Judging all of them against one
        // threshold of 0.25 em spaced the loose lines and glued the tight ones,
        // which is why the file looked like spacing failed at random.
        let gap = 13.0 * 0.18;
        let page = PageGlyphs {
            glyphs: line_with_gap([0, 0, 0], gap),
            ..Default::default()
        };

        // An empty font map decodes nothing, so this line has no space glyph
        // and any space in the result is one the gap heuristic invented.
        let lines = reconstruct(&page, &FontMap::default());
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].text.contains(' '),
            "a word boundary was missed: {:?}",
            lines[0].text
        );
    }

    #[test]
    fn the_same_gap_is_left_alone_when_the_producer_paints_spaces() {
        // The counter-case, and the reason the threshold is not simply lowered
        // for everyone. `26.pdf` paints its own spaces, and it also
        // leaves 0.20 em of air between a full stop and the letter beside it.
        // Read as a word break, that gap puts a space *before* the full stop.
        // A line whose producer marks its own word boundaries does not need us
        // to guess at them, so the conservative threshold stays.
        let gap = 13.0 * 0.18;
        let page = PageGlyphs {
            // `A`, a real space, then `B`: the producer is marking boundaries.
            glyphs: line_with_gap([b'A' as u32, b' ' as u32, b'B' as u32], gap),
            ..Default::default()
        };

        let lines = reconstruct(&page, &winansi_font());
        assert_eq!(lines.len(), 1);
        assert_eq!(
            lines[0].text, "A B",
            "the gap heuristic invented a second space"
        );
    }

    // ---- numbers ---------------------------------------------------------

    #[test]
    fn a_multi_digit_glyph_is_never_reversed() {
        // `26.pdf` has a glyph whose `/ToUnicode` value is the three
        // characters `201` — one glyph for a year's leading digits. Treating
        // it like an Arabic ligature and reversing it produced `102`, so
        // `(2016 - 2017)` came back as `(1026 - 1027)`. Not visibly broken,
        // just quietly the wrong number.
        assert!(!needs_pre_reversal("201"));
        assert!(
            !needs_pre_reversal("٢٠١"),
            "Arabic-Indic digits read LTR too"
        );

        // Arabic letters still must be.
        assert!(needs_pre_reversal("\u{0644}\u{0645}"));
        // A single character never needs it, whatever it is.
        assert!(!needs_pre_reversal("\u{0644}"));
    }

    #[test]
    fn the_year_regression() {
        // The whole line as painted, left to right, with `201` arriving as one
        // piece exactly as the font delivers it.
        let pieces = vec![
            Piece::Decoded("(".to_string()),
            Piece::Decoded("201".to_string()),
            Piece::Decoded("6".to_string()),
            Piece::Decoded(")".to_string()),
            Piece::Decoded("\u{0645}".to_string()),
        ];
        let visual = assemble_visual(&pieces);
        assert!(
            visual.contains("2016"),
            "the digits were scrambled: {visual:?}"
        );
    }

    #[test]
    fn a_number_split_between_two_scripts_is_unified() {
        // A font mapping most digit glyphs to one script and a few to the
        // other. Latin digits are bidi class EN and Arabic-Indic ones AN, so a
        // mixed number is three runs rather than one and the reorder moves them
        // independently — the digits end up in the wrong order, not merely the
        // wrong script.
        assert_eq!(unify_digit_runs("20\u{0661}7"), "2017");
        assert_eq!(unify_digit_runs("\u{0662}\u{0660}\u{0661}6"), "٢٠١٦");
    }

    #[test]
    fn numbers_already_in_one_script_are_left_alone() {
        assert_eq!(unify_digit_runs("2016"), "2016");
        assert_eq!(unify_digit_runs("٢٠١٦"), "٢٠١٦");
        // Runs are broken by any non-digit, so two numbers in different
        // scripts each keep their own.
        assert_eq!(unify_digit_runs("2016 - ٢٠١٧"), "2016 - ٢٠١٧");
        assert_eq!(unify_digit_runs("no digits here"), "no digits here");
    }

    #[test]
    fn digit_conversion_preserves_value() {
        for value in 0..10u32 {
            let latin = char::from_u32(0x30 + value).unwrap();
            let arabic = char::from_u32(0x660 + value).unwrap();
            assert_eq!(convert_digit(latin, Digits::Arabic), arabic);
            assert_eq!(convert_digit(arabic, Digits::Latin), latin);
        }
        // A non-digit passes through untouched.
        assert_eq!(convert_digit('\u{0644}', Digits::Latin), '\u{0644}');
    }

    #[test]
    fn ltr_marks_stay_after_their_base() {
        // Latin combining marks already follow their base and must not be moved.
        let pieces = vec![
            Piece::Decoded("e".to_string()),
            Piece::Decoded("\u{0301}".to_string()),
        ];
        let visual = assemble_visual(&pieces);
        let logical = bidi::visual_to_logical(&visual, Direction::Ltr);
        let text: String = logical.nfkc().collect();
        assert_eq!(text, "é");
    }

    #[test]
    fn tatweel_goes_when_it_is_a_stretched_join_and_stays_when_it_is_notation() {
        // Justification: bars between two letters, however many.
        assert_eq!(
            strip_tatweel("\u{062A}\u{0640}\u{0640}\u{0640}\u{0627}"),
            "\u{062A}\u{0627}"
        );
        // The Hijri year marker, where the bar trails the word. `12.pdf` has
        // both `1446\u{0647}\u{0640}` and `\u{0631}\u{0642}\u{0645} 2)\u{0647}\u{0640}(`.
        assert_eq!(
            strip_tatweel("1446\u{0647}\u{0640}"),
            "1446\u{0647}\u{0640}"
        );
        // A bar with a space after it is not joining anything either.
        assert_eq!(strip_tatweel("\u{0643}\u{0640} ("), "\u{0643}\u{0640} (");
        // Nothing to do is the common case and must not allocate surprises.
        assert_eq!(strip_tatweel("\u{062A}\u{0627}"), "\u{062A}\u{0627}");
    }

    #[test]
    fn whitespace_is_tidied() {
        assert_eq!(tidy_whitespace("  a   b  "), "a b");
        assert_eq!(tidy_whitespace("   "), "");
    }

    // ---- /ActualText -----------------------------------------------------

    #[test]
    fn actual_text_lands_on_the_first_glyph_and_blanks_the_rest() {
        let page = PageGlyphs {
            glyphs: vec![
                glyph(0.0, 0.0, 12.0),
                glyph(10.0, 0.0, 12.0),
                glyph(20.0, 0.0, 12.0),
            ],
            actual_text: vec![crate::content::ActualText {
                start: 0,
                end: 2,
                text: "ffi".to_string(),
            }],
            ..Default::default()
        };

        let placed = apply_actual_text(&page, &FontMap::default());
        assert_eq!(placed[0].actual.as_deref(), Some("ffi"));
        // Covered but already accounted for: `Some("")`, not `None`, so the
        // text is emitted once rather than once per glyph.
        assert_eq!(placed[1].actual.as_deref(), Some(""));
        // Outside the span.
        assert_eq!(placed[2].actual, None);
    }

    #[test]
    fn a_malformed_actual_text_range_is_clamped_not_panicked() {
        let page = PageGlyphs {
            glyphs: vec![glyph(0.0, 0.0, 12.0)],
            actual_text: vec![
                // Past the end of the glyph list.
                crate::content::ActualText {
                    start: 0,
                    end: 99,
                    text: "x".to_string(),
                },
                // Backwards, and entirely out of bounds.
                crate::content::ActualText {
                    start: 50,
                    end: 10,
                    text: "y".to_string(),
                },
            ],
            ..Default::default()
        };

        let placed = apply_actual_text(&page, &FontMap::default());
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].actual.as_deref(), Some("x"));
    }

    #[test]
    fn an_rtl_override_is_not_reversed_by_the_line_reorder() {
        // `/ActualText` is already logical; decoded glyphs are visual. Without
        // compensation the reorder would reverse the override, producing a
        // backwards word inside an otherwise correct line.
        let arabic = "\u{0645}\u{0631}\u{062D}\u{0628}\u{0627}"; // مرحبا
        let pieces = vec![Piece::Actual(arabic.to_string())];

        let visual = assemble_visual(&pieces);
        let logical = bidi::visual_to_logical(&visual, Direction::Rtl);
        assert_eq!(logical, arabic, "the override came back reversed");
    }

    #[test]
    fn an_ltr_override_passes_through_unchanged() {
        let pieces = vec![Piece::Actual("ffi".to_string())];
        assert_eq!(assemble_visual(&pieces), "ffi");
    }

    #[test]
    fn actual_text_beats_the_glyph_codes_it_covers() {
        // The point of the top rung of the chain: whatever the glyphs decode
        // to, the writer's declared text wins.
        let page = PageGlyphs {
            glyphs: vec![glyph(0.0, 100.0, 12.0), glyph(10.0, 100.0, 12.0)],
            actual_text: vec![crate::content::ActualText {
                start: 0,
                end: 2,
                text: "fi".to_string(),
            }],
            ..Default::default()
        };

        // An empty font map: every code is otherwise unresolvable, so any text
        // at all can only have come from the override.
        let lines = reconstruct(&page, &FontMap::default());
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "fi");
        // The glyphs never went through font decoding, so nothing is unresolved.
        assert_eq!(lines[0].unresolved, 0);
    }

    // ---- `/ActualText` in visual order, and marks off the baseline ---------

    /// A composite font whose `/ToUnicode` maps each code to the given text,
    /// under the resource name the `glyph` helper paints with.
    fn cmap_font(entries: &[(u32, &str)]) -> FontMap {
        let mut stream = String::from("1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n");
        stream.push_str(&format!("{} beginbfchar\n", entries.len()));
        for (code, text) in entries {
            // Destinations are UTF-16BE hex, one 4-digit group per unit.
            let hex: String = text
                .encode_utf16()
                .map(|unit| format!("{unit:04X}"))
                .collect();
            stream.push_str(&format!("<{code:04X}> <{hex}>\n"));
        }
        stream.push_str("endbfchar\n");

        let mut raw = crate::types::RawFont::new(crate::types::FontInfo {
            resource_name: "F".to_string(),
            subtype: "Type0".to_string(),
            base_font: None,
            encoding: Some("Identity-H".to_string()),
            code_to_unicode: crate::types::CodeToUnicode::ToUnicode,
        });
        raw.to_unicode = Some(stream.into_bytes());
        FontMap::from_raw(vec![raw])
    }

    /// A glyph with a code and an advance, for building spans by hand.
    fn coded(code: u32, x: f64, y: f64, advance: f64) -> Glyph {
        let mut g = glyph(x, y, 17.0);
        g.code = code;
        g.advance = advance;
        g
    }

    #[test]
    fn a_visual_order_actual_text_is_put_back_in_logical_order() {
        // `default.pdf`: the ligature `يح` with a fatha on it, covered by a
        // span that says `َحي` — mark first, letters reversed. The ligature's
        // own map says `يح`, which is how the span is caught out.
        let fonts = cmap_font(&[(1, "\u{064A}\u{062D}"), (2, "\u{064E}")]);
        let covered = [coded(2, 104.0, 0.0, 0.0), coded(1, 100.0, 0.0, 9.0)];

        let text = logical_actual_text("\u{064E}\u{062D}\u{064A}", &covered, &fonts);
        assert_eq!(text, "\u{064A}\u{062D}\u{064E}");
    }

    #[test]
    fn a_logical_actual_text_is_left_alone() {
        // The same span, written correctly, agrees with the ligature forwards
        // and must not be touched.
        let fonts = cmap_font(&[(1, "\u{064A}\u{062D}"), (2, "\u{064E}")]);
        let covered = [coded(2, 104.0, 0.0, 0.0), coded(1, 100.0, 0.0, 9.0)];

        let text = logical_actual_text("\u{064A}\u{062D}\u{064E}", &covered, &fonts);
        assert_eq!(text, "\u{064A}\u{062D}\u{064E}");
    }

    #[test]
    fn a_span_over_a_mark_glyph_alone_is_kept() {
        // `بأيِّهما` in `default.pdf`: the span `ِّه` covers only the mark
        // glyph, so no letter under it can testify — and it is in fact right,
        // its marks belonging to the `ي` before it. "Starts with a mark" alone
        // would have reversed it into `هِّ`.
        let fonts = cmap_font(&[(3, "\u{0650}\u{0651}")]);
        let covered = [coded(3, 100.0, 0.0, 0.0)];

        let span = "\u{0650}\u{0651}\u{0647}";
        assert_eq!(logical_actual_text(span, &covered, &fonts), span);
    }

    #[test]
    fn a_mark_far_below_its_letter_stays_on_its_line() {
        // A kasra drawn 8pt under a 17pt line: past the line tolerance
        // (0.3 × 17 = 5.1pt), so on its own coordinates it was a line of its
        // own. It belongs to the letter it sits under.
        let fonts = cmap_font(&[(4, "\u{0628}"), (5, "\u{0650}")]);
        let page = PageGlyphs {
            glyphs: vec![coded(4, 100.0, 500.0, 8.0), coded(5, 102.0, 492.0, 0.0)],
            ..Default::default()
        };

        let lines = reconstruct(&page, &fonts);
        assert_eq!(lines.len(), 1, "the mark was split off: {lines:?}");
        assert_eq!(lines[0].text, "\u{0628}\u{0650}");
    }
}
