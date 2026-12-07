"""Convert PaddleOCR PP-OCRv4 ONNX models to RV1126B INT8 (`w8a8`) RKNN."""

import os
import cv2
import numpy as np
import onnx
from rknn.api import RKNN


def generate_det_calibration(work_dir: str, det_w: int, det_h: int) -> str:
    """Create deterministic calibration images covering light/dark desktops, dialogs, and terminals."""
    calib_dir = os.path.join(work_dir, "calib_det")
    os.makedirs(calib_dir, exist_ok=True)
    txt_path = os.path.join(work_dir, "calib_det.txt")

    samples = [
        ("Belle Nuit HD Testchart 1.85 Title 1.66 709 601 100%", (255, 255, 255), (15, 15, 15)),
        ("root@server:~# systemctl status kvmd --no-pager", (18, 22, 28), (220, 235, 240)),
        ("File Edit View Search Terminal Help Settings Quit", (235, 235, 235), (25, 25, 25)),
        ("Windows Security Sign in Username Password OK Cancel", (242, 244, 248), (28, 32, 40)),
        ("Finder Desktop Documents Downloads Applications Trash", (245, 245, 247), (30, 30, 34)),
        ("BIOS Setup Utility Boot Security Exit Save Changes", (20, 40, 120), (245, 245, 245)),
        ("GNU GRUB version 2.12 *Ubuntu Advanced options", (30, 10, 30), (240, 240, 240)),
        ("105 running vibecode 106 stopped db1 db2 db3 zbx74", (12, 14, 16), (200, 205, 210)),
    ]

    paths = []
    for idx in range(16):
        text, bg, fg = samples[idx % len(samples)]
        img = np.full((det_h, det_w, 3), bg, dtype=np.uint8)
        words = text.split()
        rows = max(6, det_h // 64)
        for row in range(rows):
            y = 36 + row * ((det_h - 56) // rows)
            line = " ".join(words[(row + idx) % len(words):] + words[: (row + idx) % len(words)])
            scale = 0.45 + (row % 3) * 0.22
            thickness = 1 + (row % 2)
            if row % 2 == 1:
                cv2.rectangle(img, (16, y - 22), (det_w - 16, y + 10), (70, 120, 210), 1)
            cv2.putText(img, line[:64], (24, y), cv2.FONT_HERSHEY_SIMPLEX, scale, fg, thickness, cv2.LINE_AA)
        out_p = os.path.join(calib_dir, f"det_{idx:02d}.png")
        cv2.imwrite(out_p, img)
        paths.append(out_p)

    with open(txt_path, "w", encoding="utf-8") as f:
        for p in paths:
            f.write(p + "\n")
    return txt_path


def generate_rec_calibration(work_dir: str) -> str:
    """Create deterministic 320x48 background-matched padded text crops for CTC INT8 calibration."""
    calib_dir = os.path.join(work_dir, "calib_rec")
    os.makedirs(calib_dir, exist_ok=True)
    txt_path = os.path.join(work_dir, "calib_rec.txt")

    phrases = [
        "1.85",
        "Title",
        "235",
        "16",
        "255 251 239 231",
        "2012",
        "1.66",
        "709",
        "601",
        "100%",
        "16 43 71 98 126 153",
        "Belle Nuit HD Testchart",
        "Login",
        "Username",
        "Password",
        "Submit",
        "Cancel",
        "Apply Changes",
        "https://192.168.8.105",
        "root@glkvm:~#",
        "glkvm-ocr-rknnd",
        "OK",
        "Error 404 Not Found",
        "Connected 1920x1080@60Hz",
        "Save & Exit Setup",
        "Press F2 to enter BIOS",
        "0123456789ABCDEF",
        "abcdefghijklmnopqrstuvwxyz",
        "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
        "systemctl restart kvmd",
        "/usr/lib/librknnrt.so",
        "Ready [98.6%]",
        "vibecode stopped running",
        "db1 db2 db3 zbx74 VMID",
        "Documents Downloads",
    ]
    themes = [
        ((255, 255, 255), (0, 0, 0)),
        ((244, 246, 248), (22, 26, 34)),
        ((235, 238, 242), (35, 40, 48)),
        ((15, 35, 95), (255, 255, 255)),
    ]

    paths = []
    for idx, phrase in enumerate(phrases):
        bg, fg = themes[idx % len(themes)]
        canvas = np.full((48, 320, 3), bg, dtype=np.uint8)
        cv2.putText(canvas, phrase, (6, 32), cv2.FONT_HERSHEY_SIMPLEX, 0.68, fg, 2, cv2.LINE_AA)
        out_p = os.path.join(calib_dir, f"rec_{idx:02d}.png")
        cv2.imwrite(out_p, canvas)
        paths.append(out_p)

    with open(txt_path, "w", encoding="utf-8") as f:
        for p in paths:
            f.write(p + "\n")
    return txt_path


def main() -> None:
    work_dir = os.environ.get("WORK_DIR", "/work")
    out_dir = os.environ.get("OUT_DIR", "/out")
    det_w = int(os.environ.get("DET_W", "960"))
    det_h = int(os.environ.get("DET_H", "640"))
    rec_dtype = os.environ.get("REC_QUANT_DTYPE", "w8a8")
    skip_det = os.environ.get("SKIP_DET", "0") == "1"
    os.makedirs(out_dir, exist_ok=True)

    det_onnx = os.path.join(work_dir, "ppocrv4_det.onnx")
    rec_onnx = os.path.join(work_dir, "ppocrv4_rec.onnx")
    det_rknn = os.path.join(out_dir, "ppocrv4_det.rknn")
    rec_rknn = os.path.join(out_dir, "ppocrv4_rec.rknn")

    det_calib = generate_det_calibration(work_dir, det_w, det_h)
    rec_calib = generate_rec_calibration(work_dir)

    if not skip_det:
        det_model = onnx.load(det_onnx)
        det_inp = det_model.graph.input[0]
        det_input_name = det_inp.name if det_model.graph.input else "x"
        det_dims = [d.dim_value for d in det_inp.type.tensor_type.shape.dim]
        is_static_det = len(det_dims) == 4 and all(v > 0 for v in det_dims)

        # 1. PP-OCRv4 Detector (uint8 RGB NHWC input -> INT8 w8a8 DB probability map)
        det = RKNN(verbose=False)
        assert (
            det.config(
                mean_values=[[123.675, 116.28, 103.53]],
                std_values=[[58.395, 57.12, 57.375]],
                quantized_dtype="w8a8",
                target_platform="rv1126b",
            )
            == 0
        )
        if is_static_det:
            assert det.load_onnx(model=det_onnx) == 0
        else:
            assert (
                det.load_onnx(
                    model=det_onnx,
                    inputs=[det_input_name],
                    input_size_list=[[1, 3, det_h, det_w]],
                )
                == 0
            )
        assert det.build(do_quantization=True, dataset=det_calib) == 0
        assert det.export_rknn(det_rknn) == 0
        det.release()

    # 2. PP-OCRv4 Recognizer: PaddleOCR normalizes to [-1, 1] -> mean=127.5, std=127.5 on uint8 RGB.
    rec_model = onnx.load(rec_onnx)
    rec_input_name = rec_model.graph.input[0].name if rec_model.graph.input else "x"

    rec = RKNN(verbose=False)
    quantize_rec = rec_dtype != "fp16"
    rec_cfg = {
        "mean_values": [[127.5, 127.5, 127.5]],
        "std_values": [[127.5, 127.5, 127.5]],
        "target_platform": "rv1126b",
    }
    if quantize_rec:
        rec_cfg["quantized_dtype"] = rec_dtype
    assert rec.config(**rec_cfg) == 0
    assert (
        rec.load_onnx(
            model=rec_onnx,
            inputs=[rec_input_name],
            input_size_list=[[1, 3, 48, 320]],
        )
        == 0
    )
    assert rec.build(do_quantization=quantize_rec, dataset=rec_calib if quantize_rec else None) == 0
    assert rec.export_rknn(rec_rknn) == 0
    rec.release()
    print(f"Converted {det_rknn} ({det_w}x{det_h} w8a8, skipped={skip_det}) and {rec_rknn} ({rec_dtype}) for rv1126b")


if __name__ == "__main__":
    main()
