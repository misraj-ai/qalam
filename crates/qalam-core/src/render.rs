//! **Page rasterization** — a picture of a page, for OCR or a preview.
//!
//! Everything else in this crate reads a PDF; this module *draws* one. It is
//! deliberately a thin wrapper over [`hayro`], a pure-Rust rasterizer, because
//! drawing a PDF faithfully (fonts, shadings, transparency, fax-encoded scans)
//! is a project in its own right and none of it improves text extraction.
//!
//! The pixels are a page's *appearance*, so they are what an OCR engine should
//! see. That is why a page judged `needs_ocr` is rendered rather than having
//! its embedded scan pulled out: a page with a broken font has no scan to pull
//! out, and a scan stored as CCITT or JBIG2 is one [`crate::images`] declines
//! to decode.

use std::sync::Arc;

use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings};

use crate::{Error, Result};

/// The resolution used when a caller does not choose one.
///
/// About what OCR models are trained on: lower loses small Arabic dots and
/// diacritics, higher only costs time.
pub const DEFAULT_DPI: f32 = 200.0;

/// One page, drawn.
#[derive(Debug, Clone)]
pub struct RenderedPage {
    /// Pixel width.
    pub width: u32,
    /// Pixel height.
    pub height: u32,
    /// The image as a PNG file, opaque on a white background.
    pub png: Vec<u8>,
}

/// Render one page of a PDF to a PNG at `dpi` dots per inch.
///
/// `number` is 1-based. The page's `/Rotate` is honoured, so the picture is
/// upright the way a viewer would show it.
pub fn render_page(pdf_bytes: Arc<Vec<u8>>, number: u32, dpi: f32) -> Result<RenderedPage> {
    if !(dpi.is_finite() && dpi > 0.0) {
        return Err(Error::Render(format!("dpi must be positive, got {dpi}")));
    }

    let pdf = Pdf::new(pdf_bytes).map_err(|e| Error::Render(e.to_string()))?;
    let pages = pdf.pages();
    let page = number
        .checked_sub(1)
        .and_then(|i| pages.get(i as usize))
        .ok_or(Error::PageNotFound(number))?;

    // The pixmap's sides are `u16`; a page that would overflow one at this
    // resolution would otherwise be silently truncated.
    let scale = dpi / 72.0;
    let (w, h) = page.render_dimensions();
    if w * scale > u16::MAX as f32 || h * scale > u16::MAX as f32 {
        return Err(Error::Render(format!(
            "page {number} is too large to render at {dpi} dpi"
        )));
    }

    let pixmap = hayro::render(
        page,
        &RenderCache::new(),
        &InterpreterSettings::default(),
        &RenderSettings::default(),
        &PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: WHITE,
        },
    );

    let (width, height) = (pixmap.width() as u32, pixmap.height() as u32);
    let png = pixmap
        .into_png()
        .map_err(|e| Error::Render(format!("PNG encoding failed: {e}")))?;

    Ok(RenderedPage { width, height, png })
}
