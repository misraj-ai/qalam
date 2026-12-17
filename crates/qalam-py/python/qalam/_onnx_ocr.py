# Copyright the authors of ahmedsamirtarjama/arabic-ocr-cpu-mobile.

"""PP-OCRv5-mobile detector + fine-tuned Arabic recogniser, run with onnxruntime.

Detection: resize (short side >= 64, long side <= 4000, multiples of 32), DB
post-processing (threshold 0.3, box score 0.6, unclip 1.5). Cropping:
min-area-rect perspective warp. Recognition: height 48, width >= 320, greedy
CTC, then bidi back to logical order. An image at most 64 px high, or one with
no detected text, is read as a single line.
"""

import math

import cv2
import numpy as np
import onnxruntime as ort
import pyclipper
from bidi.algorithm import get_display


class OnnxOCR:
    def __init__(self, det, rec, dict_txt, threads=4, rec_batch=8, unclip=1.5):
        so = ort.SessionOptions()
        so.intra_op_num_threads = threads
        so.inter_op_num_threads = 1
        self.det = ort.InferenceSession(det, so, providers=["CPUExecutionProvider"])
        self.rec = ort.InferenceSession(rec, so, providers=["CPUExecutionProvider"])
        with open(dict_txt, encoding="utf-8") as f:
            self.chars = ["<blank>"] + [line.rstrip("\n") for line in f] + [" "]
        self.rec_batch = rec_batch
        self.unclip = unclip

    # ---- detection

    def _det_in(self, img):
        h, w = img.shape[:2]
        r = 64 / min(h, w) if min(h, w) < 64 else 1.0
        rh, rw = int(h * r), int(w * r)
        if max(rh, rw) > 4000:
            s = 4000 / max(rh, rw)
            rh, rw = int(rh * s), int(rw * s)
        rh, rw = max(int(round(rh / 32) * 32), 32), max(int(round(rw / 32) * 32), 32)
        x = cv2.resize(img, (rw, rh)).astype("float32") / 255.0
        x = (x - [0.485, 0.456, 0.406]) / [0.229, 0.224, 0.225]
        return x.transpose(2, 0, 1)[None].astype("float32"), (h / rh, w / rw)

    def detect(self, img):
        x, (sy, sx) = self._det_in(img)
        prob = self.det.run(None, {self.det.get_inputs()[0].name: x})[0][0, 0]
        bitmap = (prob > 0.3).astype("uint8")
        contours, _ = cv2.findContours(bitmap, cv2.RETR_LIST, cv2.CHAIN_APPROX_SIMPLE)
        H, W = img.shape[:2]
        boxes = []
        for c in contours[:1000]:
            pts, sside = self._mini_box(c)
            if sside < 3:
                continue
            if self._score(prob, pts) < 0.6:
                continue
            pc = pyclipper.PyclipperOffset()
            area = cv2.contourArea(pts.astype("float32"))
            d = area * self.unclip / max(cv2.arcLength(pts.astype("float32"), True), 1e-6)
            pc.AddPath(pts.astype(int).tolist(), pyclipper.JT_ROUND, pyclipper.ET_CLOSEDPOLYGON)
            expanded = pc.Execute(d)
            if len(expanded) != 1:
                continue
            pts, sside = self._mini_box(np.array(expanded[0]).reshape(-1, 1, 2))
            if sside < 5:
                continue
            pts[:, 0] = np.clip(np.round(pts[:, 0] * sx), 0, W)
            pts[:, 1] = np.clip(np.round(pts[:, 1] * sy), 0, H)
            boxes.append(pts.astype("float32"))
        return boxes

    @staticmethod
    def _mini_box(c):
        bb = cv2.minAreaRect(c)
        p = sorted(list(cv2.boxPoints(bb)), key=lambda q: q[0])
        a, d = (0, 1) if p[1][1] > p[0][1] else (1, 0)
        b, cc = (2, 3) if p[3][1] > p[2][1] else (3, 2)
        return np.array([p[a], p[b], p[cc], p[d]]), min(bb[1])

    @staticmethod
    def _score(prob, box):
        h, w = prob.shape
        b = box.copy()
        x0 = np.clip(np.floor(b[:, 0].min()).astype(int), 0, w - 1)
        x1 = np.clip(np.ceil(b[:, 0].max()).astype(int), 0, w - 1)
        y0 = np.clip(np.floor(b[:, 1].min()).astype(int), 0, h - 1)
        y1 = np.clip(np.ceil(b[:, 1].max()).astype(int), 0, h - 1)
        m = np.zeros((y1 - y0 + 1, x1 - x0 + 1), "uint8")
        b[:, 0] -= x0
        b[:, 1] -= y0
        cv2.fillPoly(m, b.reshape(1, -1, 2).astype("int32"), 1)
        return cv2.mean(prob[y0 : y1 + 1, x0 : x1 + 1], m)[0]

    @staticmethod
    def crop(img, box):
        p, _ = OnnxOCR._mini_box(box.astype("int32").reshape(-1, 1, 2))
        p = p.astype("float32")
        cw = int(max(np.linalg.norm(p[0] - p[1]), np.linalg.norm(p[2] - p[3])))
        ch = int(max(np.linalg.norm(p[0] - p[3]), np.linalg.norm(p[1] - p[2])))
        M = cv2.getPerspectiveTransform(p, np.float32([[0, 0], [cw, 0], [cw, ch], [0, ch]]))
        d = cv2.warpPerspective(
            img, M, (cw, ch), borderMode=cv2.BORDER_REPLICATE, flags=cv2.INTER_CUBIC
        )
        return np.rot90(d) if d.shape[0] / max(d.shape[1], 1) >= 1.5 else d

    # ---- recognition

    def recognize(self, crops):
        out = [""] * len(crops)
        order = np.argsort([c.shape[1] / max(c.shape[0], 1) for c in crops])
        for s in range(0, len(crops), self.rec_batch):
            idx = order[s : s + self.rec_batch]
            ws = [
                min(int(math.ceil(48 * crops[i].shape[1] / max(crops[i].shape[0], 1))), 3200)
                for i in idx
            ]
            W = max(320, max(ws))
            x = np.zeros((len(idx), 3, 48, W), "float32")
            for k, (i, w) in enumerate(zip(idx, ws)):
                r = cv2.resize(crops[i], (max(w, 1), 48)).astype("float32").transpose(2, 0, 1) / 255.0
                x[k, :, :, :w] = (r - 0.5) / 0.5
            pred = self.rec.run(None, {self.rec.get_inputs()[0].name: x})[0].argmax(-1)
            for k, i in enumerate(idx):
                seq = pred[k]
                keep = np.r_[True, seq[1:] != seq[:-1]] & (seq != 0)
                out[i] = get_display("".join(self.chars[j] for j in seq[keep]))
        return out

    # ---- page

    def __call__(self, img):
        if img.shape[0] <= 64:
            return self.recognize([img])[0]
        boxes = self.detect(img)
        if not boxes:
            return self.recognize([img])[0]
        texts = self.recognize([self.crop(img, b) for b in boxes])
        items = [
            (b[:, 1].min(), b[:, 1].max(), b[:, 0].min(), b[:, 0].max(), t)
            for b, t in zip(boxes, texts)
        ]
        items.sort(key=lambda z: (z[0] + z[1]) / 2)
        # Rows top to bottom, each read right to left.
        rows = []
        for it in items:
            c = (it[0] + it[1]) / 2
            if rows and abs(c - rows[-1]["c"]) < 0.5 * (it[1] - it[0]):
                rows[-1]["i"].append(it)
            else:
                rows.append({"c": c, "i": [it]})
        return "\n".join(
            " ".join(z[4] for z in sorted(r["i"], key=lambda z: -z[3])) for r in rows
        )
