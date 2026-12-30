# Changelog

All notable changes to razorpdf are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.0.0/).

## [0.4.8] - 2026-12-31

### Fixed

- `split` only visits a tiling pattern when an `scn`/`SCN` operand
  names it and a soft-mask group when a `gs` operator selects its
  ExtGState, so an unused resource-less pattern no longer keeps a
  removed page's `/XObject`s alive and cannot fail the split; the
  `/Pattern` category itself is still not pruned. Page `/Contents`
  is charged once (not twice) against the shared 64 MiB
  FlateDecode/ASCII85Decode walk budget, and the walk is skipped
  entirely when no statically reachable context holds a non-empty
  `/XObject`, so walk errors cannot block a split with nothing to
  prune. Direct (inline) Type-3 font dictionaries are now queued
  once per (resource context, font name) rather than once per `Tf`
  occurrence. `merge` compares `/DR` entries by canonical content
  key and reuses an identical entry once instead of duplicating it
  (conflicting entries keep fresh keys, and appearance `/DA`
  references are not rewritten to them); the canonical walk is
  charged a 100,000-visit / 16 MiB budget and exhaustion is treated
  as not-equal. Predictor row sizing in the split walk's inflate
  path uses checked arithmetic and rejects a predicted row larger
  than the available data before allocating.
- `flatten` treats an appearance stream that cannot be decoded
  (including one whose decode panics in the underlying parser) as
  drawable and bakes it as-is, rather than aborting the flatten.
  The WinAnsi gate now applies only to text/dropdown appearances
  generated during the same run — an existing drawable appearance
  and button widgets bake whatever the value's encoding — and
  PDFDocEncoding bytes in the 0x80–0x9F range (plus 0xA0, the Euro
  sign) are decoded to their characters before re-encoding. A
  valued text/dropdown field whose appearance paints only
  decoration (no value-showing `Tj`/`TJ`/`'`/`"` text, `Do` or
  inline image) has its appearance regenerated where safe; a
  decoration-only appearance stays acceptable for an unvalued
  widget. String `/V` values are judged on their decoded text, so
  `<FEFF>` counts as empty, and signature fields carry no display
  value: an invisible signature widget is detached without being
  baked or reported (so no signature survives beside a stripped
  `/SigFlags`), while a visible one falls away like a pushbutton.
  Under `/NeedAppearances`, a multiline or comb field (or a
  newline-valued field) with a value-showing appearance keeps that
  appearance instead of being regenerated on one line, and an
  empty value regenerates as draw-nothing. Appearance bytes
  resolve indirect `/Filter`/`/DecodeParms` before decoding, and
  a cyclic field tree no longer hangs the `/Fields` rewrite.
- `replace_text` measures a font that declares no `/Encoding` by
  the face's built-in encoding: StandardEncoding for the canonical
  base-14 text faces, SymbolEncoding widths for Symbol and
  ZapfDingbatsEncoding widths for ZapfDingbats (which no longer
  fall through to Helvetica metrics); an encoding dictionary
  without `/BaseEncoding` likewise starts from the built-in
  widths, while explicit WinAnsiEncoding/PDFDocEncoding/
  MacRomanEncoding reset to the WinAnsi tables. Glyph-width gaps
  are filled per face (`multiply`/`divide` in each face's own
  tables, and `fi`/`fl`/`lslash` for Helvetica-Oblique). A shared
  content-stream original that was cloned away from and afterwards
  has no remaining referrer is pruned from the saved output, so
  editing every occurrence of a repeated stream no longer leaves
  the old text in the file; an original still drawn by an
  unselected page is kept. The sharing check fails closed: an
  unselected page whose `/Contents` cannot be expanded counts as
  sharing the stream, so the selected page's stream is cloned
  rather than rewritten in place.
- `redraw_page` passes only the `/Pg`-based tie of a structure
  element to its `/K` children; an MCR-only tie strips text keys
  but no longer deletes another page's bare MCID or `/Pg` from a
  paragraph spanning pages. Structure depth counts elements only
  (the 64 cap is 64 elements), and the structure detach runs
  before the image-endpoint call, so a budget or depth failure is
  a typed error with no wasted request and no output written.
  The ParentTree `/Kids` walk is depth-capped at 64 levels and
  charged against the shared structure budget instead of risking
  a stack overflow on a crafted chain. `/ActualText`, `/Alt`,
  `/E` and `/T` are stripped from any element whose whole subtree
  belongs to the redrawn page, with `/T` also stripped on a tied
  element. On rotated pages a FreeText annotation's `/CL` rotates
  with its `/L`; an indirect `/StructParents` resolves, and the
  ParentTree `/Limits` are recomputed after removals (removed
  when emptied).
- Documentation: the shipped `[0.4.5]` and `[0.4.6]` CHANGELOG
  entries are restored to the text those releases actually shipped,
  with forward pointers to the releases that completed each shape;
  the `[0.4.7]` bullets are rescoped to the shapes and categories
  actually fixed, and the README documents the flatten limits
  (generated-appearance WinAnsi scope, decoration-only
  regeneration, `/NeedAppearances` exemptions, undecodable
  appearances and signature widgets).

## [0.4.7] - 2026-12-30

### Fixed

- `split` no longer aborts on an ordinary decode or parse failure in
  its `/XObject` pruning walk (for example ASCIIHexDecode pages, a
  dangling `/Contents`, or EI-at-EOF and whitespace-prefixed glyph
  masks): that resource context keeps its `/XObject`s instead, while
  parser panics and byte-budget exhaustion still return typed
  errors. Tiling patterns and ExtGState soft-mask groups are
  visited as resource contexts during pruning when an `scn`/`SCN`
  or `gs` operator paints or selects them (completed in 0.4.8), so
  a removed page's `/XObject`s do not leak through a drawn pattern
  or selected soft mask and a resource-less pattern keeps the page
  `/XObject`s it draws. The walk inflates
  FlateDecode/ASCII85Decode streams only up to a 64 MiB byte budget
  shared across page content, forms, appearances and glyphs, with
  page content charged once rather than twice (completed in
  0.4.8); `LZWDecode` chains still decode whole via lopdf and are
  size-checked afterwards.
- Edit-operation saves are buffered (`BufWriter`) with the flush
  checked, so a failed flush surfaces as an error instead of a
  silently truncated file.
- `merge` compares form field names against earlier inputs only, so
  duplicate field roots within a single input keep their shared
  name (one rename per input+root when it collides with an earlier
  input), and conflicting later `/DR` entries are kept in the merged
  dictionary under fresh keys instead of dropped (identical entries
  are kept once from 0.4.8; appearance `/DA` references are not
  rewritten to the fresh keys).
- `flatten` completes the remaining shapes of the 0.4.6 contract: an
  appearance stream with no painting operator is treated as empty
  and regenerated where safe (for a valued text/dropdown field, an
  appearance that only paints decoration is likewise regenerated,
  from 0.4.8), and `/NeedAppearances` forces regeneration even of
  a drawable stale appearance — except a multiline/comb field
  whose value-showing appearance is kept, and an empty value,
  which regenerates as draw-nothing (from 0.4.8). A scalar `/V`
  with a character that has no WinAnsiEncoding byte is never baked
  as `?` when this run generates the appearance (an existing
  drawable appearance is baked as-is whatever the value's
  encoding, from 0.4.8), any non-empty array/stream `/V` counts
  as valued, and password fields are kept live and reported in
  `unflattenable` rather than baked as clear text (no asterisks
  are synthesised);
  when `/Fields` is rewritten for the survivors, `/XFA` and
  `/SigFlags` are dropped and `/CO` is filtered to survivors.
  An appearance stream that cannot be decoded counts as drawable
  and is baked as-is (from 0.4.8).
  Indirect `/Kids` are resolved, radio export matching is
  exact-case first, and appearance generation no longer invents
  `/AS /Off` for widgets that had no `/AS`.
- `replace_text` measures base-14 fonts from full 256-entry AFM
  width tables — WinAnsi-keyed for the text faces, and from
  Symbol/ZapfDingbats' own built-in-encoding tables for those
  faces (completed in 0.4.8) — taken by glyph name through the
  font's actual `/Encoding` (explicit StandardEncoding,
  `/Differences`, WinAnsi/PDFDocEncoding; a missing `/Encoding`
  uses the face's built-in encoding, StandardEncoding for the
  text faces, from 0.4.8), so codes above 126 use their named glyph
  widths instead of a flat fallback. Page and Form XObject streams
  are decoded through a guarded decode there and in core extraction
  (page content and Form XObjects): ordinary failures keep the
  existing skip/context-error behaviour, and a crafted inline image
  that makes the parser panic (missing `/ColorSpace`) surfaces as a
  typed error naming the panic instead of crashing. When a selected
  page's `/Contents` references the same stream more than once,
  only the edited occurrence is cloned and rewired; failures from
  unselected pages no longer block a replacement on selected pages
  (extraction falls back to a selected-pages-only serialisation,
  surfacing the original error only if the selected pages
  themselves fail), and whole-document extraction is emitted in
  spec order.
- `redraw_page` detaches structure elements tied to the redrawn
  page only by a direct `/MCR` child (the spec `/MCID` key,
  including under an indirect `/K` array), and exhausting the
  10,000-object structure visit budget or its depth cap now returns
  a typed error naming the budget with no output written.
  ParentTree scrubbing removes only the key for the redrawn page's
  `/StructParents`, so other pages' keys survive, including
  `/Kids`-shaped number trees. On rotated pages annotation
  `/InkList`, `/Vertices` and `/L` rotate with `/Rect`/`/QuadPoints`,
  and the stale page `/Metadata` is dropped alongside `/Thumb` and
  `/PieceInfo`.
- Documentation: the README documents the flatten report fields
  `hidden_skipped` and `unflattenable`, and the 0.4.5/0.4.6
  CHANGELOG statements are rescoped to the shapes and resource
  categories actually fixed.

## [0.4.6] - 2026-12-30

### Fixed

- `flatten` no longer silently drops a valued field whose appearance
  stream is empty: an empty `/AP` is treated as missing and
  regenerated where safe (text/dropdown from `/V`, checked buttons
  from `/AS`/`/V`), while an empty `/Off` stream stays untouched. A
  valued visible widget that still cannot be drawn (degenerate rect,
  no page/widget, or unregenerable state) is kept as a live field
  with the AcroForm retained for survivors only, and reported in the
  new `FillFormReport::unflattenable`. Widget-less value-only fields
  keep the existing contract of being removed with the AcroForm on
  flatten. (Drawless appearance streams, `/NeedAppearances`
  regeneration, values with no WinAnsiEncoding byte, array/stream
  `/V` values, password fields and scrubbing `/XFA`/`/SigFlags`/`/CO`
  when the AcroForm is retained were only completed in 0.4.7;
  decoration-only appearances, the generated-appearance scope of
  the WinAnsi gate and undecodable-appearance handling in 0.4.8.)
- `unflattenable` is now exposed beside `hidden_skipped` in the CLI,
  MCP and Python fill reports (additive).

## [0.4.5] - 2026-12-30

### Fixed

- `split` drops the document `/XFA` dataset when pages are removed,
  so form values held only in `/XFA` are no longer left in the
  output, and prunes unused `/XObject`s reachable through a kept
  form's own shared `/Resources` dictionary, resolving names in the
  resource context that draws them. (Other shared resource
  categories, such as `/Pattern`, are still not pruned.)
- `split` joins a page's multiple `/Contents` streams before parsing
  them and resolves an indirect `/Filter`, so multi-stream pages
  split into valid PDFs instead of failing to parse; Type-3 font
  `/CharProcs` used by kept pages are kept as page-context resources.
  (Ordinary decode failures or dangling references elsewhere in the
  pruning walk aborting the split were only fixed in 0.4.7.)
- `replace_text` measures base-14 fonts without `/Widths` from
  per-face AFM width tables, honours horizontal scaling (`Tz`), and
  restores `Tc`/`Tw` text state at `Q` so character/word spacing set
  inside a `q … Q` pair no longer leaks into later text. Replacing
  text on a content stream shared by several pages now clones and
  rewires the stream for the edited page only, leaving the other
  pages' text intact.
- Page-content wrapping for overlays only rewrites a stream in place
  when it is provably safe — a solely-owned single stream with a
  direct filter or fully direct `/DecodeParms`, occurring exactly
  once as first and last stream — and recompresses it afterwards.
  Indirect `/DecodeParms` values, TIFF-predictor streams and a
  repeated first/last stream such as `[E A E]` fall back to separate
  `q`/`Q` streams around the untouched originals.
- Content-expansion budgets now charge collected bytes as well as
  visits: repeated `/Contents` references in `split` and cyclic or
  over-budget target `/Contents` when stamping return the typed
  `ContentExpansionTooLarge` error instead of expanding without
  bound or silently succeeding. (The split walk's bounded
  FlateDecode/ASCII85Decode inflation under one shared 64 MiB
  budget was completed in 0.4.7, with page content single-charged
  in 0.4.8; `LZWDecode` chains in that walk still decode whole via
  lopdf and are size-checked afterwards.)
- Crafted inline-image bytes that make the underlying parser panic
  during content decoding in `stamp`, `watermark`, `flatten` or
  `split` now surface as a typed parse error instead of crashing.
- Atomic saves resolve symlinks (the link survives and its target is
  replaced), write non-regular-file targets (such as devices)
  directly, use `create_new` temporary files, and preserve an
  existing output file's permissions.
- `merge` keeps form fields from inputs whose form roots collide by
  renaming the later root (with a warning), unions `/DR` fonts, and
  drops `/XFA` and `/SigFlags` from the merged AcroForm.
- Duplicate-named radio groups fill by the exports of the whole
  same-named group: the matching field switches on and
  non-matching duplicates switch off; a boolean `true` on a
  multi-option group is a typed error naming the group's exports.
- Indirect `/MediaBox` array elements resolve in the edit crate, so
  extraction and editing agree on page geometry for such pages.
- Password source precedence is stdin > flag > environment, an empty
  environment value counts as unset, and `encrypt` rejects user and
  owner passwords that consist solely of characters stripped by
  stringprep normalisation (i.e. empty after normalisation).
- Hidden form fields skipped by `fill_form_with_report` are now
  reported as `hidden_skipped` on the CLI, MCP and Python surfaces,
  not only in the Rust API.
- `redraw_page` drops the replaced page's `/Thumb` and `/PieceInfo`
  entries, detaches structure-tree entries (including `/ActualText`)
  for the redrawn page, and transforms annotation `/QuadPoints` on
  rotated pages along with their rectangles. (Stripping ancestor
  structure elements' text keys — `/ActualText`, `/Alt`, `/E`, `/T` —
  for a subtree belonging to the redrawn page was only completed in
  0.4.8.)
- CI requires poppler (`pdftoppm`) in both the CI and release
  workflows, so the redraw wire test fails rather than skips when it
  is missing; the Python binding tests cover the editing
  `hidden_skipped` report.
- Documentation corrections: overstated editing claims in the README
  and earlier CHANGELOG entries are scoped to the shapes and
  categories actually fixed, the password stdin/flag/env precedence
  is documented, and the missing `[0.3.1]` CHANGELOG entry is added.

## [0.4.4] - 2026-12-30

### Fixed

- `stamp` and `watermark` now return a typed error when the source
  page's `/Contents` is cyclic or expands beyond the content-expansion
  budget, instead of hanging or expanding without bound. (A cyclic
  target page for `stamp` was only covered from 0.4.5.)
- Stamping an image whose header declares an over-large pixel count
  is refused before the image is decoded or allocated.
- Saving an edited PDF is atomic: a failed write no longer destroys
  or truncates the original output file. (Symlink targets and existing
  file permissions were only preserved from 0.4.5.)
- Encryption rejects empty user and owner passwords, and passwords
  can be supplied via stdin or an environment variable instead of
  only as a command-line argument. `decrypt` did not gain an
  empty-password check in this release; the source precedence
  (stdin > flag > env, empty env counts as unset) and rejection of
  passwords that normalise to empty were only settled in 0.4.5.
- `merge` keeps the fillable form fields from every input PDF whose
  form roots do not collide, so fields from all merged documents
  remain listed and fillable in the output. (Same-root forms were
  only kept, renamed, from 0.4.5.)
- AcroForm fields are classified by their real flags: pushbuttons are
  no longer reported as checkboxes, the radio flag is inherited from
  the field's parent chain, and filling a duplicated field name fills
  every matching widget for text fields. (Duplicate-named radio
  groups were only filled correctly from 0.4.5.)
- CI now runs the Python binding tests.

## [0.4.3] - 2026-12-29

### Fixed

- `stamp` and `flatten` now report the page-content expansion-budget
  error when a page's indirect `/Contents` expansion exceeds the
  limit, instead of silently reporting success without applying the
  operation.
- `flatten` writes one overlay content stream per page instead of one
  per field, so a page with many fields no longer accumulates deeply
  nested `q`/`Q` wrapping.
- `flatten` accepts widget `/Rect` values given with reversed corners
  (either pair of opposite corners), baking the field value instead
  of losing it.
- `flatten` treats `/F 1` Invisible widgets as visible (Invisible does
  not hide widgets) and reports genuinely hidden fields as skipped in
  the Rust API report instead of baking them. (The CLI, MCP and Python
  surfaces only expose `hidden_skipped` from 0.4.5.)
- Form filling preserves non-breaking spaces in field values (stored
  as UTF-16), and unbalanced page content (unclosed `q`/`cm` state)
  no longer affects stamping overlays.
- Core resolves indirect `/MediaBox` references instead of falling
  back to a default page box, so extraction and editing agree on page
  geometry for such pages when the array elements are direct numbers.
  (Indirect array elements were only resolved by the edit crate —
  and so only agreed there — from 0.4.5.)
- MCP `rotate_pdf_pages` accepts the singular `page` argument in
  addition to `pages`, so rotating one page no longer silently
  applies to all pages.
- `redraw_page` replaces the page's `/Resources` with only the new
  image and OCR font, so the previous page's images, forms and fonts
  are no longer reachable through the page's `/Resources`; annotation
  rectangles on rotated pages are transformed into the new
  orientation. (The old page's `/Thumb` and `/PieceInfo` entries were
  only dropped from 0.4.5.)
- Documentation now states that `redraw_page` requires `pdftoppm`
  (poppler) to rasterise the page before sending it to the endpoint.
- An empty or whitespace-only `RAZORPDF_OCR` value is treated as
  unset instead of being reported as an invalid OCR selection.

## [0.4.2] - 2026-12-29

### Fixed

- `split` no longer leaves removed pages' form fields — and their
  values — in the output when a widget has no page reference (`/P`):
  widgets are now traced through each page's annotations as well.
  (Values held in `/XFA` datasets were only dropped when pages are
  removed from 0.4.5.)
- `split` removes image/form resources that only removed pages drew,
  even when kept and removed pages share one `/Resources` dictionary,
  resolving names in the resource context that actually draws them,
  so at the page level a removed page's scan is no longer reachable
  through a kept page. (Resources reachable only through a kept
  form's own shared `/Resources` dictionary were only pruned from
  0.4.5.) The documentation now states exactly what `split` guarantees:
  removed-page annotations/form fields and undrawn `/XObject` entries
  are pruned, while other shared resource categories (such as
  `/Pattern`) are not.
- `replace_text` sizes its replacement rectangle and text from real
  glyph widths (the font's `/Widths` table when present, with
  character-spacing accounted for), so for fonts carrying `/Widths`
  text following a replacement is no longer painted over. (Base-14
  fonts without `/Widths` — including bold/italic faces — `Tz`, and
  `Tc`/`Tw` leaking out of a `q … Q` pair were only handled correctly
  from 0.4.5.) The auto-fit now uses those same widths
  and shrinks the replacement to fit the rectangle, and matches must
  sit on the same baseline so a word on a neighbouring line is no
  longer claimed and blanked instead. Text drawn inside Form
  XObjects is recognised as belonging to the form and is no longer
  claimed as page text.
- `stamp` and `flatten` page-content wrapping avoids rewriting the
  original content streams when they cannot be safely rewritten
  (indirect `/Filter`, array `/DecodeParms`, a stream shared by two
  pages), falling back to separate `q … Q` streams around the
  untouched originals instead. Pages with those three stream shapes
  are no longer corrupted by the wrap. (Other unsafe shapes, such as
  indirect `/DecodeParms` values and a repeated first/last stream,
  were only covered from 0.4.5, when wrapping was generalised to
  separate `q`/`Q` streams.)
- Also included in this release (merged before the 0.4.2 bump):
  `replace_text` edits pages whose `/Contents` is an indirect
  reference to an array, and its width preservation honours the
  font's `/Widths` together with character (`Tc`) and word (`Tw`)
  spacing. (`Tc`/`Tw` set inside a `q … Q` pair could still leak
  into later text until 0.4.5.)

## [0.4.1] - 2026-12-29

### Fixed

- `merge` materialises inherited page attributes (`/Resources`,
  `/MediaBox`, `/CropBox`, `/Rotate`) before moving pages, so merged
  pages keep their fonts, size and rotation.
- `split` removes dropped pages from the whole object graph —
  outlines, names, form fields and other page references — so
  removed-page content, including form values, is no longer
  recoverable through those references. (Values in `/XFA` datasets
  and resources reachable only through nested shared dictionaries
  were only pruned from 0.4.5; shared `/Pattern` entries are still
  not pruned.)
- Form filling stores values correctly for accented characters,
  parentheses and newlines. Radio/checkbox selection resolves real
  export names before boolean-style shortcuts, so numeric exports
  (e.g. `"1"`) select the right option; booleans are rejected for
  multi-option radios.
- `flatten` honours each appearance stream's own resources and
  bounding box/matrix, skips hidden widgets, and generates an
  appearance for fields that have a value but no `/AP`.
- Encryption works on Windows (portable randomness replaces a
  Unix-only source that made `encrypt` always fail there).
- Stamps and watermarks use a unique resource name per operation, so
  applying more than one stamp to a page no longer restyles or moves
  the first; overlay content is wrapped in `q … Q` so an existing
  page transform cannot displace it.
- Indirect `/Contents` arrays are resolved with a bounded per-page
  expansion budget, so shared or self-referencing arrays cannot
  multiply the work.
- `replace_text` claims the nearest unclaimed occurrence instead of
  editing a similar word on a neighbouring line, preserves layout
  width with a spacing adjustment, skips content streams containing
  inline images instead of corrupting them, honours the page-box
  origin, and refuses rotated or scaled text runs instead of
  retyping them horizontally.
- `redraw_page` requires a real page raster (failing clearly instead
  of sending a synthetic placeholder), OCRs the returned image so
  replaced text does not stay searchable, places redrawn pages
  correctly on rotated pages, and runs tesseract under a timeout
  that kills the child process (binary selectable via
  `RAZORPDF_TESSERACT_PATH`).
- MCP tools accept numeric `page`/`pages` arguments instead of
  silently treating them as "all pages", reject wrongly-typed
  passwords instead of falling back to another one, isolate each
  call so a panic becomes a JSON-RPC error rather than killing the
  server, and tool annotations now correctly report open-world
  (network-dialling) behaviour.
- The release workflow gates publishes on tests and builds passing.
- An invalid `RAZORPDF_OCR` value is now reported as an error
  everywhere OCR is offered (CLI, Python, MCP) instead of being
  silently ignored.
- Documentation drift between the README, CLI help and actual
  behaviour corrected.

## [0.4.0] - 2026-12-29

### Added

- `razorpdf-edit` crate (`razorpdf_edit`): structural PDF editing —
  `merge` (concatenation with optional per-input outline bookmarks and
  page-tree rebuild + object renumbering), `split` (1-based page ranges
  such as `1-3,7,9-`, optional rotation of kept pages), `rotate`
  (90/180/270 degrees added to existing `/Rotate`), and AES-256
  `encrypt`/`decrypt` (PDF V5, random file key, typed errors that never
  echo passwords).
- CLI subcommands `merge`, `split`, `rotate`, `encrypt`, `decrypt`
  (one JSON report on stdout; page ranges are 1-based).
- MCP tools `merge_pdfs`, `split_pdf`, `rotate_pdf_pages`, `encrypt_pdf`,
  `decrypt_pdf` (15 tools total; editing tools annotated read-only=false,
  destructive=true).
- Python functions `merge`, `split`, `rotate`, `encrypt`, `decrypt`
  (keyword arguments, PEP 561 stubs updated).
- Imaging + AcroForm editing in `razorpdf-edit`: `stamp_text` /
  `stamp_image` (base-14 text and PNG/JPEG XObjects with SMask alpha,
  rotation/opacity/colour, 1-based page ranges, input file untouched),
  `watermark` (first page of a stamp PDF scaled onto every `/MediaBox`,
  over or under), `list_fields`, and `fill_form` (sets `/V`, generates
  widget appearances, unknown names are a typed error, `flatten` bakes
  appearances into page content and removes the widgets).
- CLI subcommands `stamp`, `watermark`, `fields`, `fill-form`; MCP tools
  `stamp_pdf`, `add_pdf_watermark`, `list_pdf_form_fields`,
  `fill_pdf_form` (19 tools total); Python functions `stamp`,
  `watermark`, `form_fields`, `fill_form`. The `image` crate (already a
  workspace dependency) is now also used by `razorpdf-edit` to decode
  stamp images.
- Text operations in `razorpdf-edit`: `replace_text` (bbox
  redact-and-retype — blanks the matching text operators, paints the
  occurrence bbox, draws the replacement as real Helvetica text at the
  original baseline; multi-span, rotated/vertical, and overflowing
  matches are reported in `skipped`/`overflowed` and left untouched
  for those shapes (a content stream shared with a page that was not
  selected was still edited in place until 0.4.5, when it is cloned
  for the edited page);
  this is bbox-based, not a layout rewrite or glyph-level font
  rewriting) and experimental `redraw_page` (renders a page, asks an
  image-response OpenAI-compatible endpoint via core's
  `HttpVlmProvider::complete_image_edit` to redraw it, replaces the page
  with the returned image, and re-hydrates an invisible tesseract OCR
  text layer when tesseract is on PATH — cleanly skipped/reported when
  it is not; VLM-dependent, off by default behind `image_response`).
- CLI subcommands `replace-text` and `redraw`; MCP tools
  `replace_pdf_text` (destructive, closed-world) and `redraw_pdf_page`
  (destructive, open-world — it dials a caller-supplied URL; 21 tools
  total); Python functions `replace_text` and `redraw_page`. Core gains
  `HttpVlmProvider::complete_image_edit` + `decode_image_response`
  (data-URI / content-part / `b64_json` shapes, clear no-image error for
  text-only endpoints). `razorpdf-edit` now depends on `razorpdf-core`
  for span geometry and the page-canvas raster path instead of
  duplicating text-layout logic.
- Offline OCR provider (`TesseractProvider` in `razorpdf-core`'s `vlm`
  module, behind the same `VlmProvider` seam as the HTTP provider):
  scanned regions resolve with the local `tesseract` CLI (`-l` language
  from `RAZORPDF_OCR_LANG`, default `eng`; binary override
  `RAZORPDF_TESSERACT_PATH`) — no network, no API key. Selected by
  `--ocr tesseract` / `RAZORPDF_OCR=tesseract` / Python
  `parse_file(..., ocr="tesseract")` / MCP `parse_pdf` `ocr` property;
  the explicit flag wins over `--vlm-url` and over the env var, and
  `--ocr none` disables OCR entirely. Missing binary, non-zero exit,
  timeout (child killed), or empty output surface as a typed `OcrError`
  and an explicit `<!-- OCR skipped: … -->` region in the report —
  never a silent empty region. Default remains byte-identical.

## [0.3.1] - 2026-11-04

- MCP server: all ten tools now declare the four tool annotations
  (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`).
- Release workflow auto-publishes to crates.io on release tags via
  OIDC trusted publishing (crates.io auth action pinned).
- README: M8ven Trust Index badge added to the header.

## [0.3.0] - 2026-11-03

Six-phase flagship upgrade: spatial schema extraction, footnote graphs,
deterministic math-to-LaTeX, columnar export, a structural diff engine,
and a 10-tool MCP server with full Python typing.

### Added — Phase 1: Deterministic spatial JSON Schema extractor

- `extractor::schema::extract_with_schema()` with 4-tier matching:
  AcroForm fields (0.98), inline `Label: value` lines (0.85), spatial
  right-of/below chunk adjacency (0.70), and table header-to-row mapping
  for arrays of objects (0.90), all with `[x0, y0, x1, y1]` provenance.
- `SchemaFieldMatch` / `SchemaExtractionResult` models; `page` on
  `FormFieldEntry`; `form_fields` collected on `ParsedDocument`.

### Added — Phase 2: Running header/footer stripper & footnote linker

- `geometry::footnotes::process_pages()`: digit-blind repeat detection
  strips running bands (≥3 pages, ±6pt); bottom-zone `1`/`[1]`/`*`/`†`
  definitions become `FootnoteItem`s with `[^n]` body links.
- `footnotes` on `ParsedDocument` and `GroundedChunk`; definitions
  appended to document Markdown.

### Added — Phase 3: Deterministic math-to-LaTeX reconstructor

- `geometry::math_ast::reconstruct_latex_from_spans()`: math-glyph
  mapping, `_{sub}`/`^{sup}` baseline grouping, `\frac{}{}` bar
  detection; lines at confidence ≥ 0.80 emit `$...$`/`$$...$$` and skip
  VLM (`MathGlyphCluster` regions dropped at ≥70% line overlap).

### Added — Phase 4: Columnar export & structural diff engine

- `emitter::columnar::{chunks_to_jsonl, chunks_to_columnar_batch()}`
  (`ColumnarChunkBatch` Structure-of-Arrays for Arrow/Polars/LanceDB).
- `emitter::diff::{diff_documents, to_markdown_diff()}` classifying
  Unchanged/Modified/Added/Removed blocks with dual bboxes, Jaccard
  alignment, and word/table-row delta summaries.

### Added — Phase 5: 10-tool MCP server & CLI subcommands

- MCP tools `extract_pdf_schema`, `diff_pdfs`, and
  `extract_pdf_annotations_and_forms` (10 total, mtime-cache backed).
- CLI: `razorpdf schema --schema <path|json>`, `razorpdf diff <old>
  <new> [--json]`, `razorpdf jsonl`.

### Added — Phase 6: Python API, PEP 561 stubs & release verification

- `extract_schema`, `diff_pdfs`, `to_columnar_dict`, `to_jsonl`
  bindings (GIL released via `py.detach()`); `__init__.pyi` +
  `py.typed` shipped in the wheel; `tests/test_py_smoke_v03.py`.

## [0.2.0] - 2026-11-03

Six-phase hybrid-engine upgrade: corrupt-font triage, cross-page
continuity, structure-preserving chunking, a content-addressed VLM cache,
a progressive-disclosure MCP server, and expanded Python bindings.

### Added — Phase 1: Font/CMap anomaly, math triage & annotations

- `TriageReason::CorruptedCMapOrMojibake` and `TriageReason::MathGlyphCluster`.
- `extractor::fonts::analyze_span_anomaly()`: per-span `mojibake_ratio`
  (U+FFFD / Private Use Area / C0-C1 controls) and `math_glyph_ratio`
  (CMMI, CMSY, CMEX, MSBM, CambriaMath, LatinModernMath, Symbol families
  plus math-symbol codepoints).
- Triage floors: spans with mojibake ratio > 0.08 force S(R) >= 0.75;
  math ratio > 0.15 or sub/superscript baseline oscillation forces
  S(R) >= 0.55, routing tight equation boxes to the VLM.
- `/Link` `/URI` hyperlink extraction emitted as Markdown anchors and
  `/AcroForm` field values emitted as `- [x] Field: Value` checklists.

### Added — Phase 2: Cross-page continuity engine

- New `geometry::cross_page::stitch_across_pages()`, wired into the
  assembler after per-page XY-cut and R-tree table extraction.
- Multi-page table stitching: merges trailing/leading
  `BlockKind::DeterministicTable` blocks when column counts match and
  mean column X-interval IoU >= 0.85, with repeated-header dedup and
  split-continuation-cell fold-up.
- Cross-page paragraph re-flow with end-of-page de-hyphenation when
  page N ends without terminal punctuation.
- `PageBBox` provenance spans on stitched blocks.

### Added — Phase 3: Structure-preserving chunking & visual citations

- Table chunk splitting at `max_chunk_tokens` (default 512) that
  prepends the `| Header |` and `| --- |` rows to every sub-chunk, with
  exact token counts from a `OnceLock`-cached tiktoken-rs BPE tokenizer.
- `page_spans: Vec<PageBBox>` on `GroundedChunk` for multi-page provenance.
- `vlm::cropper::render_citation_overlay()`: highlighted `[x0, y0, x1, y1]`
  citation boxes rendered onto WebP page crops.

### Added — Phase 4: Content-addressed Blake3 VLM cache

- `blake3 = "1.5"` workspace dependency; new `vlm::cache::Blake3VlmCache`
  keyed by `blake3("razorpdf-vlm-v1:" + model + prompt + webp_bytes)`,
  stored under `~/.cache/razorpdf/vlm/` (override via `RAZORPDF_CACHE_DIR`),
  integrated into the HTTP VLM provider with atomic writes.

### Added — Phase 5: Stateful progressive-disclosure MCP server

- mtime-keyed in-memory LRU `ParsedDocument` cache shared across tool calls.
- Four new MCP tools: `get_pdf_toc`, `search_pdf_chunks` (pure-Rust BM25
  + substring boost with bbox coordinates), `read_pdf_page_range`, and
  `render_pdf_region` (base64 `image/webp` content blocks).

### Added — Phase 6: Python bindings & benchmark harness

- `razorpdf.search_chunks(path, query, top_k)` and
  `razorpdf.render_citation(path, page, bbox)`; `stitch_pages` and
  `use_cache` options on `parse_file`/`to_markdown`; GIL released via
  `py.detach()` for parallel parsing.
- `scripts/bench_omnidoc.py`: throughput, peak RSS, reading-order NED,
  and Zhang–Shasha table TEDS with a Markdown scorecard at
  `reports/omnidoc_scorecard.md`.
- `tests/test_py_smoke_v02.py`: 6-test wheel smoke suite covering all
  four bindings plus concurrent-parse GIL release.

[0.4.6]: https://github.com/shridhargsabat/razorpdf/releases/tag/v0.4.6
[0.4.5]: https://github.com/shridhargsabat/razorpdf/releases/tag/v0.4.5
[0.4.4]: https://github.com/shridhargsabat/razorpdf/releases/tag/v0.4.4
[0.4.3]: https://github.com/shridhargsabat/razorpdf/releases/tag/v0.4.3
[0.4.2]: https://github.com/shridhargsabat/razorpdf/releases/tag/v0.4.2
[0.4.1]: https://github.com/shridhargsabat/razorpdf/releases/tag/v0.4.1
[0.4.0]: https://github.com/shridhargsabat/razorpdf/releases/tag/v0.4.0
[0.3.1]: https://github.com/shridhargsabat/razorpdf/releases/tag/v0.3.1
[0.3.0]: https://github.com/shridhargsabat/razorpdf/releases/tag/v0.3.0
[0.2.0]: https://github.com/shridhargsabat/razorpdf/releases/tag/v0.2.0
