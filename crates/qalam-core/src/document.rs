//! The high-level API: open a file, get text.
//!
//! Everything below this module is a layer of the pipeline; this is the one
//! thing a caller actually wants. It exists so that the orchestration —
//! interpret, resolve, reconstruct, assess, in that order, with the font map
//! built before the interpreter runs — is written **once**, here, rather than
//! copied into the CLI and again into the Python bindings. A binding that
//! reimplements the sequence is a binding that will drift out of step with it.
//!
//! ```no_run
//! let doc = qalam_core::Document::open("guide.pdf")?;
//! println!("{}", doc.text());
//!
//! for page in doc.pages() {
//!     if page.needs_ocr() {
//!         println!("page {} needs OCR", page.number);
//!     }
//! }
//! # Ok::<(), qalam_core::Error>(())
//! ```

use crate::arabic::TextLine;
use crate::blocks::{self, Block};
use crate::content::interpret_with_forms;
use crate::detect::{self, PageReport, Recoverability};
use crate::font::FontMap;
use crate::images::{self, PlacedImage};
use crate::parser::Pdf;
use crate::structure::ReadingOrder;
use crate::types::Rotation;
use crate::Result;

/// A fully extracted document.
///
/// Extraction happens eagerly in [`Document::open`]: by the time you hold one
/// of these, every page has been read, resolved and judged. That costs memory
/// proportional to the document, and buys an API with no failure modes after
/// construction — which matters a great deal for a Python binding, where a
/// lazily-failing accessor is far harder to use well.
#[derive(Debug, Clone)]
pub struct Document {
    pages: Vec<Page>,
    source: Source,
}

/// The file's bytes, as read when the document was opened.
///
/// Kept so a page can be rendered later from exactly what was extracted, even
/// if the file on disk has since changed. Shared, so cloning a [`Document`]
/// does not copy the PDF.
#[derive(Clone)]
struct Source(std::sync::Arc<Vec<u8>>);

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Source({} bytes)", self.0.len())
    }
}

/// One extracted page.
#[derive(Debug, Clone)]
pub struct Page {
    /// 1-based page number, as a human would say it.
    pub number: u32,
    /// Page width in points.
    pub width: f64,
    /// Page height in points.
    pub height: f64,
    /// The page's `/Rotate`.
    pub rotation: Rotation,
    /// The text, in reading order: columns already resolved (L6), each line in
    /// logical order and normalised (L3).
    pub lines: Vec<TextLine>,
    /// What the detector concluded about this page (L4).
    pub report: PageReport,
    /// Whether this page's reading order came from the document's own
    /// structure tree rather than from geometry (L1.5 vs L6).
    ///
    /// `true` is the lucky case: the writer stated the order and we followed
    /// it. `false` means we reconstructed it, which is best-effort — see
    /// `TextBlock::confidence`. Almost every real PDF is `false`.
    pub tagged: bool,
    /// The page's content as typed blocks, in reading order.
    ///
    /// The richer model PLAN.md §3 describes: text and images interleaved by
    /// geometry, each knowing where it is and how much we trust it. `lines` and
    /// `images` are views over the same content, kept because most callers want
    /// one or the other and not the interleaving.
    pub blocks: Vec<Block>,
    /// The images drawn on this page, each with where it landed (L7).
    ///
    /// Independent of the text: an image needs no font, no reading order and no
    /// recoverability judgement, so it is extracted whatever the page's verdict
    /// — including on a page that needs OCR, where the image *is* the content.
    pub images: Vec<PlacedImage>,
}

impl Page {
    /// This page's text, in reading order.
    ///
    /// Walks [`Page::blocks`] rather than [`Page::lines`], so a table's cells
    /// arrive as tab-separated rows instead of as loose lines. Blocks are the
    /// richer model and plain text is the reduction of it, never the other way
    /// round (PLAN.md §3).
    ///
    /// Returned regardless of the verdict — a caller who has checked
    /// [`Page::report`] may well want to look at degraded text. It is
    /// [`Document::text`] that declines to hand back the untrustworthy ones.
    pub fn text(&self) -> String {
        self.blocks
            .iter()
            .map(Block::text)
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The page's text blocks, skipping images.
    ///
    /// # Rust lesson: returning an iterator
    ///
    /// `impl Iterator<Item = &TextBlock>` hands back a lazy sequence borrowed
    /// from `self` — no vector is built, and a caller who only wants the first
    /// block pays for only that one.
    pub fn text_blocks(&self) -> impl Iterator<Item = &crate::blocks::TextBlock> {
        self.blocks.iter().filter_map(|b| match b {
            Block::Text(t) => Some(t),
            Block::Image(_) | Block::Table(_) => None,
        })
    }

    /// Whether this page has no usable text layer.
    pub fn needs_ocr(&self) -> bool {
        self.report.verdict == Recoverability::NeedsOcr
    }

    /// How much the extracted text can be trusted, 0.0 to 1.0.
    pub fn confidence(&self) -> f64 {
        self.report.confidence
    }
}

impl Document {
    /// Open a PDF and extract every page.
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self> {
        let path = path.as_ref();
        let bytes = std::fs::read(path).map_err(|source| crate::Error::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let pdf = Pdf::from_bytes(&bytes)?;

        // Read the page summaries once. `Pdf::pages` walks the object graph, so
        // calling it per page would make the whole run quadratic. The structure
        // tree is a single document-wide object, so it is read once too.
        let pages_info = pdf.pages();
        let structure = pdf.structure();
        let mut pages = Vec::with_capacity(pages_info.len());

        for info in &pages_info {
            let number = info.number;

            // L2 before L1: the font map supplies both the code→text mapping
            // and the advance widths the interpreter needs to place glyphs.
            //
            // The font *summaries* come from the same source, not from
            // `info.fonts`, because that lists only the page's own fonts. A
            // form's fonts are named `Fm1/C2_0`, and a summary the interpreter
            // cannot find is read as a single-byte font — which splits every
            // 2-byte CID in half and turns the text into noise.
            let raw_fonts = pdf.page_raw_fonts(number)?;
            let fonts_info: Vec<crate::types::FontInfo> =
                raw_fonts.iter().map(|f| f.info.clone()).collect();
            let fonts = FontMap::from_raw(raw_fonts);
            let content = pdf.page_content(number)?;

            // L1: the content stream, descending into any form XObjects it
            // draws — a form is a page within a page, and text inside one is
            // invisible to an interpreter that does not enter it.
            let forms = pdf.page_forms(number)?;
            let page_glyphs = interpret_with_forms(&content, &fonts_info, &forms, &fonts);

            // L1.5: does the document state its own reading order for this
            // page? Nearly always `None`, and then L6's geometry decides.
            let order = ReadingOrder::from_structure(
                &structure,
                number,
                &page_glyphs.mcid_spans,
                page_glyphs.glyphs.len(),
            );

            // L7, off the critical path for text: images come from
            // `/Resources`, and their positions from the `Do` operators L1 saw.
            let raw_images = pdf.page_raw_images(number)?;
            let images = images::extract_placed(&raw_images, &page_glyphs.xobjects);

            // L3 + L6 + tables: the unified model, everything ordered together.
            //
            // One pass produces both views, so they cannot disagree: `blocks`
            // is the structured model, `lines` the flat one. Reconstructing the
            // page twice would cost twice as much and let the two drift apart.
            let (blocks, lines) = blocks::assemble(
                &page_glyphs,
                &fonts,
                &images,
                info.media_box,
                order.as_ref(),
            );

            // L4 last: it judges what every layer below it produced.
            let report = detect::assess(
                number,
                &page_glyphs,
                &fonts,
                &lines,
                &images,
                info.media_box,
            );

            pages.push(Page {
                number,
                width: info.media_box.width(),
                height: info.media_box.height(),
                rotation: info.rotation,
                lines,
                report,
                tagged: order.is_some(),
                blocks,
                images,
            });
        }

        Ok(Self {
            pages,
            source: Source(std::sync::Arc::new(bytes)),
        })
    }

    /// Draw one page as a PNG at `dpi` dots per inch.
    ///
    /// The way to hand a [`Page::needs_ocr`] page to an OCR engine: the picture
    /// is what a viewer shows, whatever is wrong with the text layer.
    #[cfg(feature = "render")]
    pub fn render_page(&self, number: u32, dpi: f32) -> Result<crate::render::RenderedPage> {
        crate::render::render_page(self.source.0.clone(), number, dpi)
    }

    /// The PDF's bytes, as read when the document was opened.
    pub fn source_bytes(&self) -> std::sync::Arc<Vec<u8>> {
        self.source.0.clone()
    }

    /// Every page, in document order.
    pub fn pages(&self) -> &[Page] {
        &self.pages
    }

    /// Look up a page by its 1-based number.
    pub fn page(&self, number: u32) -> Option<&Page> {
        self.pages.iter().find(|p| p.number == number)
    }

    /// How many pages the document has.
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Every image in the document, paired with the page it appears on.
    pub fn images(&self) -> impl Iterator<Item = (u32, &PlacedImage)> {
        self.pages
            .iter()
            .flat_map(|page| page.images.iter().map(move |img| (page.number, img)))
    }

    /// The whole document's text, pages separated by a blank line.
    ///
    /// **Pages judged [`Recoverability::NeedsOcr`] contribute nothing.** That
    /// is the entire point of the project: a page whose text layer is missing
    /// or unreadable must not quietly hand back plausible-looking garbage that
    /// a caller will mistake for a result. Ask [`Document::pages_needing_ocr`]
    /// which pages were left out, or read [`Page::text`] directly to see them
    /// anyway.
    pub fn text(&self) -> String {
        self.pages
            .iter()
            .filter(|p| !p.needs_ocr())
            .map(|p| p.text())
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// Render the document as a complete, standalone HTML page.
    ///
    /// The richer output: reading order, inferred headings, colour, tables with
    /// their direction stated, and images inlined. See [`crate::html`].
    pub fn to_html(&self) -> String {
        crate::html::to_html(self, &crate::html::HtmlOptions::default())
    }

    /// Render as HTML with non-default options.
    pub fn to_html_with(&self, options: &crate::html::HtmlOptions) -> String {
        crate::html::to_html(self, options)
    }

    /// Serialize the extracted document as structured JSON.
    ///
    /// This is a presentation layer over the existing extraction model.
    /// It does not rerun extraction or modify the extracted result.
    pub fn to_json(&self) -> String {
        crate::json::to_json(self)
    }

    /// The numbers of the pages that [`Document::text`] omitted.
    ///
    /// The actionable half of the signal: hand these to an OCR engine.
    pub fn pages_needing_ocr(&self) -> Vec<u32> {
        self.pages
            .iter()
            .filter(|p| p.needs_ocr())
            .map(|p| p.number)
            .collect()
    }

    /// The pages whose reading order came from a structure tree.
    ///
    /// Empty for nearly every real document. Worth surfacing because it says
    /// which pages' ordering is *stated* rather than inferred.
    pub fn tagged_pages(&self) -> Vec<u32> {
        self.pages
            .iter()
            .filter(|p| p.tagged)
            .map(|p| p.number)
            .collect()
    }

    /// Mean per-page confidence across the document, 0.0 to 1.0.
    ///
    /// Pages needing OCR score 0 and are *included* in the mean, so a document
    /// that is half scans reports about 0.5 rather than a misleading 1.0.
    pub fn confidence(&self) -> f64 {
        if self.pages.is_empty() {
            return 0.0;
        }
        self.pages.iter().map(Page::confidence).sum::<f64>() / self.pages.len() as f64
    }
}

/// Extract a document's text in one call.
///
/// The convenience form of [`Document::open`] followed by [`Document::text`],
/// and the exact behaviour the Python `qalam.extract_text()` exposes.
pub fn extract_text(path: impl AsRef<std::path::Path>) -> Result<String> {
    Ok(Document::open(path)?.text())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = "../../tests/fixtures/25.pdf";

    /// Skip rather than fail when the fixture is absent, so a fresh clone
    /// without the (large, binary) test file still passes `cargo test`.
    fn fixture() -> Option<Document> {
        if !std::path::Path::new(FIXTURE).exists() {
            return None;
        }
        Some(Document::open(FIXTURE).expect("the fixture should open"))
    }

    #[test]
    fn opens_the_fixture_and_finds_every_page() {
        let Some(doc) = fixture() else { return };
        assert_eq!(doc.page_count(), 44);
        assert_eq!(doc.page(1).map(|p| p.number), Some(1));
        assert!(doc.page(999).is_none());
        // A4 in points.
        assert!((doc.page(1).unwrap().width - 595.276).abs() < 0.01);
    }

    #[test]
    fn json_serializes_the_extracted_document_shape() {
        let Some(doc) = fixture() else { return };

        let json = doc.to_json();
        let value: serde_json::Value =
            serde_json::from_str(&json).expect("Document::to_json should produce valid JSON");

        assert_eq!(value["page_count"], 44);
        assert_eq!(value["pages"][0]["number"], 1);
        assert_eq!(value["pages"][0]["rotation"], 0);
        assert!(value["pages"][0]["width"].is_number());
        assert!(value["pages"][0]["height"].is_number());
        assert!(value["pages"][0]["verdict"].is_string());
        assert!(value["pages"][0]["confidence"].is_number());
        assert!(value["pages"][0]["reasons"].is_array());
        assert!(value["pages"][0]["tagged"].is_boolean());
        assert!(value["pages"][0]["blocks"].is_array());

        let blocks = value["pages"][0]["blocks"]
            .as_array()
            .expect("blocks should be an array");

        if let Some(paragraph) = blocks.iter().find(|block| block["type"] == "text") {
            assert!(paragraph["reading_index"].is_number());
            assert!(paragraph["bbox"].is_array());
            assert!(paragraph["text"].is_string());
            assert!(paragraph["confidence"].is_number());
            assert!(paragraph["lines"].is_array());

            if let Some(line) = paragraph["lines"]
                .as_array()
                .and_then(|lines| lines.first())
            {
                assert!(line["text"].is_string());
                assert!(line["bbox"].is_array());
                assert!(line["baseline"].is_number());
                assert!(line["font"].is_string());
                assert!(line["size"].is_number());
                assert!(line["color"].is_string());
                assert!(line["direction"].is_string());
                assert!(line["confidence"].is_number());
            }

            assert!(paragraph.get("font_size").is_none());
            assert!(paragraph.get("direction").is_none());
        }
    }

    #[test]
    fn the_ligature_regression_survives_the_high_level_api() {
        // PLAN.md §10.1, checked through the API a caller actually uses.
        let Some(doc) = fixture() else { return };
        let text = doc.page(4).expect("page 4").text();

        // Match the whole phrase, not the bare word. `وال` on its own is a
        // false alarm: the same page legitimately contains `والإجراءات`, which
        // begins waw-alef-lam. Only the corrupted phrase is the bug.
        assert!(
            text.contains("إرشادي ولا يغني"),
            "expected `إرشادي ولا يغني` in: {text}"
        );
        assert!(
            !text.contains("إرشادي وال يغني"),
            "produced the `وال` corruption: {text}"
        );
    }

    #[test]
    fn scanned_pages_are_reported_not_silently_dropped() {
        let Some(doc) = fixture() else { return };
        assert_eq!(doc.pages_needing_ocr(), vec![2, 3, 42, 43]);
        assert!(doc.page(2).unwrap().needs_ocr());
        assert!(!doc.page(4).unwrap().needs_ocr());
    }

    #[test]
    fn document_text_omits_the_unreadable_pages() {
        let Some(doc) = fixture() else { return };
        let whole = doc.text();
        // Page 4's text is in there.
        assert!(whole.contains("\u{0647}\u{0630}\u{0627} \u{0627}\u{0644}\u{062F}"));
        // And the mean confidence reflects the four scanned pages rather than
        // rounding up to a perfect score.
        assert!(doc.confidence() > 0.85 && doc.confidence() < 1.0);
    }

    #[cfg(feature = "render")]
    #[test]
    fn a_scanned_page_renders_to_a_png_of_the_right_size() {
        let Some(doc) = fixture() else { return };
        let page = doc.page(2).unwrap();
        let rendered = doc.render_page(2, 144.0).expect("page 2 should render");

        assert_eq!(&rendered.png[..4], &[0x89, b'P', b'N', b'G']);
        // 144 dpi is twice PDF's 72 points per inch. hayro truncates the
        // scaled size, so allow a pixel either way.
        assert!((rendered.width as f64 - page.width * 2.0).abs() <= 1.0);
        assert!((rendered.height as f64 - page.height * 2.0).abs() <= 1.0);
    }

    #[cfg(feature = "render")]
    #[test]
    fn rendering_a_missing_page_says_which() {
        let Some(doc) = fixture() else { return };
        assert!(matches!(
            doc.render_page(999, 72.0),
            Err(crate::Error::PageNotFound(999))
        ));
        assert!(matches!(
            doc.render_page(0, 72.0),
            Err(crate::Error::PageNotFound(0))
        ));
        assert!(matches!(
            doc.render_page(1, 0.0),
            Err(crate::Error::Render(_))
        ));
    }

    #[test]
    fn extract_text_matches_the_long_form() {
        let Some(doc) = fixture() else { return };
        assert_eq!(extract_text(FIXTURE).unwrap(), doc.text());
    }
}
