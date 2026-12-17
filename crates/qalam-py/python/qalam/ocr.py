"""OCR for the pages qalam cannot read, with a small CPU model.

qalam extracts a PDF's own text layer and refuses to guess when that layer is
missing or broken: such pages come back with ``needs_ocr`` set and are left
out of ``Document.text``. This module reads them, by rendering each page and
running ahmedsamirtarjama/arabic-ocr-cpu-mobile (PP-OCRv5 mobile, fine-tuned
for Arabic; about 13 MB, about a second per page on a CPU) over the picture.

Needs the extra: ``pip install "qalam[ocr]"``.

.. code-block:: python

    import qalam
    from qalam.ocr import ArabicOCR

    doc = qalam.Document("scan.pdf")
    ocr = ArabicOCR()
    text = ocr.document(doc)   # native text, plus OCR for doc.pages_needing_ocr

OCR text is a different kind of result from extracted text: it is a model's
reading of pixels, so it can be wrong in ways the extractor never is. The model
has no orientation correction and no layout analysis, so multi-column pages
are read row by row across the columns.
"""

from __future__ import annotations

import os
from typing import Optional

try:
    import cv2
    import numpy as np

    from ._onnx_ocr import OnnxOCR
except ImportError as e:  # pragma: no cover - depends on the environment
    raise ImportError(
        f'qalam.ocr needs the OCR extra ({e.name} is missing): pip install "qalam[ocr]"'
    ) from e

from ._qalam import Document, Page

MODEL_REPO = "ahmedsamirtarjama/arabic-ocr-cpu-mobile"
"""The Hugging Face repository the model files are downloaded from."""

MODEL_FILES = ("det.onnx", "rec.onnx", "dict.txt")

DEFAULT_DPI = 200.0
"""Rendering resolution for OCR: small Arabic dots and marks survive it."""


def _fetch_model(revision: Optional[str]) -> str:
    """Download the model files once into the Hugging Face cache; return their folder."""
    from huggingface_hub import hf_hub_download

    paths = [hf_hub_download(MODEL_REPO, name, revision=revision) for name in MODEL_FILES]
    return os.path.dirname(paths[0])


class ArabicOCR:
    """Arabic and English OCR on a plain CPU.

    ``model_dir`` is a folder holding ``det.onnx``, ``rec.onnx`` and
    ``dict.txt``; when omitted they are downloaded from Hugging Face on first
    use and cached. ``threads`` is the number of CPU threads onnxruntime may use.
    """

    def __init__(
        self,
        threads: int = 4,
        model_dir: Optional[str] = None,
        revision: Optional[str] = None,
    ) -> None:
        folder = model_dir or _fetch_model(revision)
        det, rec, dict_txt = (os.path.join(folder, name) for name in MODEL_FILES)
        self._engine = OnnxOCR(det, rec, dict_txt, threads=threads)

    def image(self, data: bytes) -> str:
        """Read the text in an encoded image (PNG, JPEG, ...), lines joined with newlines."""
        img = cv2.imdecode(np.frombuffer(data, dtype=np.uint8), cv2.IMREAD_COLOR)
        if img is None:
            raise ValueError("could not decode the image")
        return self._engine(img)

    def page(self, page: Page, dpi: float = DEFAULT_DPI) -> str:
        """Render a page and read it, whatever its verdict."""
        return self.image(page.render(dpi))

    def document(self, doc: Document, dpi: float = DEFAULT_DPI) -> str:
        """The whole document's text, with OCR filling in the pages that need it.

        Pages qalam can read keep their extracted text; only the pages in
        ``doc.pages_needing_ocr`` are rendered and OCR'd. Pages are joined with
        a blank line, as in ``Document.text``.
        """
        needing = set(doc.pages_needing_ocr)
        texts = (self.page(p, dpi) if p.number in needing else p.text for p in doc)
        return "\n\n".join(t for t in texts if t)

    def pages(self, doc: Document, dpi: float = DEFAULT_DPI) -> dict[int, str]:
        """OCR text for each page in ``doc.pages_needing_ocr``, keyed by page number."""
        return {n: self.page(doc.page(n), dpi) for n in doc.pages_needing_ocr}


__all__ = ["ArabicOCR", "DEFAULT_DPI", "MODEL_REPO"]
