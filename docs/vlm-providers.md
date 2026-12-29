# VLM providers (sub-page fallback only)

Geometry-first: most pages never touch a model. When triage flags a region
(`S(R) ≥ 0.45`, scanned pages, diagram clusters), razorpdf POSTs a WebP crop
of **that bbox only** to an OpenAI-compatible `/chat/completions` endpoint
with `temperature: 0`, parses `choices[0].message.content` as Markdown
(code fences stripped), and keeps raw geometric text on any failure.

## Configuration

| Setting | CLI flag | Env var | Default |
| :--- | :--- | :--- | :--- |
| Endpoint URL | `--vlm-url` | `RAZORPDF_VLM_URL` (or `OPENAI_BASE_URL`) | none (raw-text fallback) |
| API key (Bearer) | — | `OPENAI_API_KEY` | none (no auth header) |
| Model id | `--vlm-model` | `RAZORPDF_VLM_MODEL` | `qwen2-vl-7b-instruct` |
| Offline demo | `--mock-vlm` | — | — |
| Crop source | `--canvas-source auto` | `canvas_source="auto"` (Python kwarg) | synthetic canvas |
| Offline OCR | `--ocr tesseract` | `RAZORPDF_OCR=tesseract` | none (no OCR) |

Python mirrors the CLI: `razorpdf.parse_file("x.pdf", vlm_url="…",
canvas_source="auto")` (model/key still come from `--vlm-model`'s
counterparts: `RAZORPDF_VLM_MODEL` / `OPENAI_API_KEY`).

## Offline OCR (tesseract)

Scanned pages (image-only, triage `ScannedImageRegion`) can be resolved
with **no API key and no network** by the local
[tesseract](https://github.com/tesseract-ocr/tesseract) CLI, behind the
same provider seam as the HTTP VLM providers above. Install it first
(e.g. `apt install tesseract-ocr`, `brew install tesseract`), then:

```bash
razorpdf parse scan.pdf --ocr tesseract
# or, equivalently:
RAZORPDF_OCR=tesseract razorpdf parse scan.pdf
# language (default `eng`; binary override: RAZORPDF_TESSERACT_PATH):
RAZORPDF_OCR_LANG=deu razorpdf parse scan.pdf --ocr tesseract
```

Python: `razorpdf.parse_file("scan.pdf", ocr="tesseract")`.
MCP: `parse_pdf` gains an `ocr` property (`"none"` | `"tesseract"`).

Limits: tesseract output is plain text only (no layout/heading recovery
from OCR), and only installed language packs work (non-`eng` needs the
corresponding `-l` language pack installed, e.g. `tesseract-ocr-deu`).
The published Docker image (see `Dockerfile`) ships neither
`tesseract` nor poppler (`pdftoppm`), so `--ocr tesseract` and
`--canvas-source auto` do not work inside the container — install
those tools on the host, or use an HTTP VLM endpoint from the
container instead.

`redraw` (CLI) / `redraw_pdf_page` (Python/MCP) has the same poppler
requirement, but stronger: it must rasterize the full page with
`pdftoppm` (poppler) before calling the endpoint, and there is
deliberately no synthetic-canvas fallback (grey bars would send the
model a page it cannot read). Without `pdftoppm` on PATH, `redraw`
fails before any endpoint call with a typed error naming `pdftoppm`
and writes no output. Because the published Docker image does not
include poppler, `redraw` therefore always fails in the published
container; to use it there, install poppler (e.g. the `poppler-utils`
package, which provides `pdftoppm`; add `tesseract-ocr` too if you
want the OCR layer) in your own image, or run `redraw` on the host.

Precedence and failure behaviour:

- `--ocr tesseract` (or `ocr="tesseract"`) **wins over `--vlm-url` /
  `RAZORPDF_VLM_URL`** when both are given. `--ocr none` explicitly
  disables OCR, including an `RAZORPDF_OCR=tesseract` env setting.
  Default (`none` everywhere) is byte-identical to pre-OCR behaviour.
- Each region crop is decoded and re-encoded as PNG, then run through
  `tesseract <png> stdout -l <lang> --psm 6` as an argument array (no
  shell), under the same per-request timeout as VLM calls
  (`timeout_secs`, default 180s); a hung child is killed.
- Missing binary, non-zero exit, timeout, or empty output never panic
  and never silently emit an empty region: the Markdown carries
  `<!-- OCR skipped: <cause> -->` for that region and the rest of the
  document still parses.

## Ollama (local, no key)

```bash
ollama pull qwen2-vl:7b   # any vision-capable tag works
export RAZORPDF_VLM_MODEL="qwen2-vl:7b"
./target/release/razorpdf parse scan.pdf \
  --vlm-url http://localhost:11434/v1/chat/completions
```

## OpenAI

```bash
export OPENAI_API_KEY="sk-..."
export RAZORPDF_VLM_MODEL="gpt-4o-mini"   # or gpt-4o
./target/release/razorpdf parse scan.pdf \
  --vlm-url https://api.openai.com/v1/chat/completions
```

`OPENAI_BASE_URL` also works instead of `--vlm-url` (same value).

## Gemini (OpenAI-compatibility endpoint)

Gemini exposes an OpenAI-compatible route, so the same Bearer flow works —
put the Gemini key in `OPENAI_API_KEY`:

```bash
export OPENAI_API_KEY="<gemini-api-key>"
export RAZORPDF_VLM_MODEL="gemini-2.0-flash"
./target/release/razorpdf parse scan.pdf \
  --vlm-url https://generativelanguage.googleapis.com/v1beta/openai/chat/completions
```

## Any other OpenAI-compatible endpoint

vLLM, LM Studio, Together, OpenRouter, Ollama-compatible gateways — anything
speaking `POST /chat/completions` with `image_url` parts:

```bash
export OPENAI_API_KEY="<key-if-needed>"
export RAZORPDF_VLM_MODEL="<model-id>"
./target/release/razorpdf parse scan.pdf --vlm-url <endpoint>
```

## Cost intuition

Measure, don't guess: `razorpdf inspect` shows per-page triage verdicts, and
the JSON output's `vlm_fallback_regions` counts regions that would call the
model (48 across our 117-page wild suite; invoices: 0). A typical sub-page
crop is ~425 image tokens vs ~2,125 for a full 150 dpi page — see the cost
table in the main README.
