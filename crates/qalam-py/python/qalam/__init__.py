"""Arabic PDF text extraction without OCR, with an optional OCR fallback.

The extraction itself is the native extension ``qalam._qalam``; this package
re-exports it unchanged. ``qalam.ocr`` (``pip install "qalam[ocr]"``) reads the
pages the extractor reports as ``needs_ocr``.
"""

from ._qalam import (
    Cell,
    Document,
    ImageBlock,
    Line,
    Page,
    QalamError,
    TableBlock,
    TextBlock,
    extract_text,
)

__all__ = [
    "Cell",
    "Document",
    "ImageBlock",
    "Line",
    "Page",
    "QalamError",
    "TableBlock",
    "TextBlock",
    "extract_text",
]
