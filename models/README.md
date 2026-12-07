# PP-OCRv4 Models for RV1126B (`GL-RM10`)

`glkvm-ocr-rknnd` expects the following files under `/userdata/glkvm-mcp/models/` (configured via `--models-dir` or `GLKVM_OCR_MODELS_DIR`):

- `ppocrv4_det.rknn` — PP-OCRv4 mobile text detector (`960x640` RGB u8 NHWC input, `w8a8` INT8)
- `ppocrv4_rec.rknn` — `en_PP-OCRv4_rec` English/Latin text recognizer (`48x320` RGB u8 NHWC input, `w8a8` INT8, 97 classes)
- `en_dict.txt` — Official PaddleOCR English CTC dictionary (auto-selected when `ppocrv4_rec.rknn` has <= 200 output classes)
- `ppocr_keys_v1.txt` — Optional 6,625-class multilingual/CJK dictionary (auto-selected if using `ch_PP-OCRv4_rec`)

Large `.rknn` and `.onnx` model binaries are excluded from Git (`.gitignore`). Download the pre-built `glkvm-ocr-models-rv1126b.tar.gz` archive from GitHub Releases, or convert locally on an **AVX2-capable `x86_64` Linux host** with Rockchip `rknn-toolkit2` (and `Dockerfile.rknn-models`):

> **CPU Requirement:** `rknn-toolkit2==2.5.0` requires **AVX2** instructions during `OpFusing` (`exit 132 / SIGILL` on CI VMs without KVM host-passthrough AVX2).

## Conversion Recipe (`rknn-toolkit2 == 2.5.0`, `target_platform='rv1126b'`)

1. Download upstream PaddleOCR `ch_PP-OCRv4_det_infer` and `en_PP-OCRv4_rec_infer`, then export to ONNX with `paddle2onnx --opset_version 12`:
   - `ch_PP-OCRv4_det_infer.tar`: `https://paddleocr.bj.bcebos.com/PP-OCRv4/chinese/ch_PP-OCRv4_det_infer.tar` (dynamic input exported to `960x640` for crisp small desktop/console text)
   - `en_PP-OCRv4_rec_infer.tar`: `https://paddleocr.bj.bcebos.com/PP-OCRv4/english/en_PP-OCRv4_rec_infer.tar`
   - *(Optional CJK swap)*: use `ch_PP-OCRv4_rec` together with `ppocr_keys_v1.txt`.
2. Run [`convert_ppocr.py`](convert_ppocr.py) (`w8a8` INT8 quantized `ppocrv4_det` at `DET_W=960, DET_H=640` with ImageNet mean/std `uint8` NHWC input + `w8a8` INT8 `en_PP-OCRv4_rec` with `mean=[127.5, 127.5, 127.5], std=[127.5, 127.5, 127.5]` `uint8` NHWC input; set `REC_QUANT_DTYPE=fp16` if you want unquantized weights at ~2.5x slower latency):
   ```sh
   python3 -m venv /tmp/rknn-venv
   /tmp/rknn-venv/bin/pip install --no-cache-dir --index-url https://download.pytorch.org/whl/cpu torch==2.2.0
   /tmp/rknn-venv/bin/pip install --no-cache-dir rknn-toolkit2==2.5.0 paddle2onnx==1.2.11 "numpy==1.26.4" "setuptools<80.1.0" opencv-python-headless
   mkdir -p /tmp/rknn-work
   curl -fsSL -o /tmp/rknn-work/ch_PP-OCRv4_det_infer.tar "https://paddleocr.bj.bcebos.com/PP-OCRv4/chinese/ch_PP-OCRv4_det_infer.tar"
   tar -xf /tmp/rknn-work/ch_PP-OCRv4_det_infer.tar -C /tmp/rknn-work
   /tmp/rknn-venv/bin/python -c 'import sys, types; sys.modules["paddle"] = types.ModuleType("paddle"); from paddle2onnx import export; export("/tmp/rknn-work/ch_PP-OCRv4_det_infer/inference.pdmodel", "/tmp/rknn-work/ch_PP-OCRv4_det_infer/inference.pdiparams", save_file="/tmp/rknn-work/ppocrv4_det.onnx", opset_version=12, enable_onnx_checker=True, deploy_backend="onnxruntime")'
   curl -fsSL -o /tmp/rknn-work/en_PP-OCRv4_rec_infer.tar "https://paddleocr.bj.bcebos.com/PP-OCRv4/english/en_PP-OCRv4_rec_infer.tar"
   tar -xf /tmp/rknn-work/en_PP-OCRv4_rec_infer.tar -C /tmp/rknn-work
   /tmp/rknn-venv/bin/python -c 'import sys, types; sys.modules["paddle"] = types.ModuleType("paddle"); from paddle2onnx import export; export("/tmp/rknn-work/en_PP-OCRv4_rec_infer/inference.pdmodel", "/tmp/rknn-work/en_PP-OCRv4_rec_infer/inference.pdiparams", save_file="/tmp/rknn-work/ppocrv4_rec.onnx", opset_version=12, enable_onnx_checker=True, deploy_backend="onnxruntime")'
   WORK_DIR=/tmp/rknn-work OUT_DIR=/tmp/rknn-out /tmp/rknn-venv/bin/python models/convert_ppocr.py
   cp models/en_dict.txt models/ppocr_keys_v1.txt /tmp/rknn-out/
   tar -C /tmp/rknn-out -czf glkvm-ocr-models-rv1126b.tar.gz .
   sha256sum glkvm-ocr-models-rv1126b.tar.gz > SHA256SUMS
   ```
3. Install directly onto `GL-RM10`:
   ```sh
   mkdir -p /userdata/glkvm-mcp/models
   tar -xzf glkvm-ocr-models-rv1126b.tar.gz -C /userdata/glkvm-mcp/models
   /etc/init.d/S99glkvm-mcp restart
   ```
