# Changelog

All notable changes to razorpdf are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.0.0/).

## [0.4.12] - 2026-12-31

### Fixed

- `split`'s Type-3 glyph repoint now runs in two passes over one
  old-to-new map built in pass 1, repointing each page, owner and
  clone once in deterministic order instead of sweeping per owner:
  a page or owner in a keep-all (undecodable or unparseable)
  context is skipped and never pruned or mapped, so a form that
  uses all of a font's glyphs in such a context keeps its glyph
  scans; outside keep-all contexts the repoint covers the target
  clones, the page and every owner, including an owner sharing
  the font's `/Resources` and a font nested inside another
  font's resources. The repoint follows only `/Font` and its
  font dictionaries — `/Properties`, `/FontDescriptor` and
  `/ExtGState` are never entered: an indirect dictionary is
  cloned only when a font under it actually repoints, is stored
  as a new object whose slots stay references, and unchanged
  references are borrowed rather than cloned, so indirect
  dictionaries are no longer inlined. One budget covers the
  whole second pass, charged only for entered containers and
  font entries (never `/W` scalars), and exhaustion returns a
  typed `ContentExpansionTooLarge` error instead of silently
  leaving the unpruned original reachable. Pruned clones are
  now cached by (resources id, sorted used-name set), so a
  cache hit creates no clone. The reachable-font pre-scan keys
  an inline Type-3 font context by (parent dict identity, font
  name, shallow direct-structure fingerprint) instead of a
  canonical graph key, with references contributing ids only
  and never followed.
- `merge`'s `/DR` pairwise verification now borrows the resolved
  objects and streams instead of cloning stream content, and
  a reference pair already verified raw-equal answers from a
  per-merge memo (`verified_pairs`) instead of being
  re-verified and re-charged on every comparison. A memo-hit
  key's length is charged before the clone in both key paths,
  so a hit against an exhausted budget clones nothing.
- `flatten`'s shows-value walk memoises keyed forms instead of
  re-inflating them on every `Do`: a failed byte charge spends
  the remaining byte budget, undecodable and over-budget keyed
  forms are memoised as unknown for the rest of the walk, and a
  completed keyed form's result — `unknown` included — is
  memoised (replaying unknown is the safe direction: it keeps
  widgets and never blanks or drops them). Forms inheriting
  through a direct `/Resources` dict get no cache key and are
  not memoised, but remain step/byte-budget bounded. Once
  either budget is spent the walk stops expanding `Do`s —
  text operators in already-decoded content can still prove a
  value-showing appearance. A top-level appearance stream with
  no `/Resources` of its own now finds a `/Resources` inherited
  from the `/Pages` tree by climbing `/Parent` (cycle-guarded,
  depth-capped at 32), instead of seeing only the page's own.
  The page map is built once per fill (one `get_pages()` tree
  walk) instead of re-walking the page tree per widget lookup,
  and the flatten loop's page id is passed to the appearance
  helpers (the shown state is computed once); `widget_page_in`
  still scans the built map's values per widget. Unchanged in
  0.4.12: a first-position Flate stream that inflates to usable
  output but fails only its Adler-32 checksum is still judged
  from the recovered prefix when the first read already
  produced output, so damage after that prefix truncates the
  judgement (see `[0.4.10]`).
- Documentation: the `[0.4.11]`, `[0.4.10]` and `[0.4.9]`
  CHANGELOG entries and the README flatten limits are rescoped
  so the claims those releases shipped stay scoped to the
  shapes they actually covered, each `from 0.4.12` completion
  above carrying its pointer into the older entry; what those
  releases shipped on their own is unchanged in the telling.

## [0.4.11] - 2026-12-31

### Fixed

- `flatten`'s field-value walk is now bounded by a visited set and
  a step budget (256 steps): a self-referencing array `/V` no
  longer hangs the walk, and a cycle or an exhausted budget counts
  as valued rather than empty. One shared
  `text_has_display_text` predicate now decides display-emptiness
  in every path — the value test, fill-time generation,
  flatten-time generation, the `/NeedAppearances` blanking
  decision and the multiline exemption — so a whitespace-only
  text `/V` counts as empty for display everywhere: fill installs
  an empty appearance for it instead of drawing the whitespace,
  so a whitespace character with no WinAnsi byte (such as
  U+3000) never bakes as `?`. The shows-value walk is now
  three-state
  (shows / empty / unknown): blanking
  acts only on a provably value-showing
  appearance, so an unknown appearance — a nested undecodable
  form, a cycle, an exhausted budget or a content parse failure
  — is never blanked; on an unvalued widget (every widget other
  than a valued text/dropdown field) it bakes as-is, and on a
  valued text/dropdown field it counts as not drawable and is
  kept live and reported in `unflattenable` with its appearance
  preserved instead of being baked-and-dropped — unless
  `/NeedAppearances` forces regeneration and regeneration is
  safe for the value (WinAnsi-representable, single-line): there
  the appearance is regenerated from `/V` and the field is
  flattened, not kept. Every `Do` that reaches the XObject
  lookup is charged against the walk
  budget before its outcome is decided, missing XObject names
  included — cycle back-edges, depth-cap exits and memo hits
  return uncharged — the `/XObject` dictionary is resolved once per
  stream instead of per `Do`, decoded bytes from a successful
  inflation are charged as well
  as steps (a decode that failed, or inflated past the byte
  budget, was not charged in 0.4.11, so such a form could be
  re-inflated on every draw; from 0.4.12 a failed byte charge
  spends the remaining byte budget, undecodable and over-budget
  forms are memoised as unknown for the rest of the walk, and
  once either budget is spent the walk stops expanding `Do`s),
  and memoised forms (keyed by form id and resources
  context) are checked before charging — so a border-only tile
  repeated past the 256-step bound is judged empty from the memo
  rather than exhausted, and its field value is regenerated
  instead of being baked-and-dropped (direct-inherited forms
  are not memoised). A top-level appearance stream now
  starts its walk from the page's own `/Resources` when it has none
  of its own (a `/Resources` inherited from the `/Pages` tree was
  not seen in 0.4.11; completed in 0.4.12, when the walk climbs
  `/Parent` cycle-guarded to find it). Unchanged in 0.4.11: a
  first-position Flate stream
  that inflates to usable output but fails only its Adler-32
  checksum is still judged from the recovered prefix when the
  first read already produced output, so damage after that
  prefix truncates the judgement (see `[0.4.10]`).
- `split`'s pruning walk and its reachable-`XObject` pre-scan
  now cache one shared `Arc` per distinct indirect `/Resources`
  object for the whole walk, so distinct forms each carrying
  `/Resources R` share that dictionary instead of deep-copying
  it per stream; a direct inline `/Resources` is
  still resolved fresh per stream (its cost stays under the
  walk's step budget), while direct inline Type-3 font
  `/Resources` in the pre-scan are deduped by canonical key.
  In 0.4.11 the Type-3 glyph repoint ran as a detached, materialising
  walk through indirect `/Font` dictionaries and form-owned
  `/Resources`, repointing a font reached through `/Font 9 0 R` or
  inside a kept form's own `/Resources` to a pruned clone — but
  that walk could also strip glyphs from a kept page (when a
  form sharing the font's `/Resources` did not parse), keep the
  unpruned original reachable when its node budget ran out on
  ordinary font tables, and miss a form sharing the font's
  `/Resources`. From 0.4.12 the repoint runs in two passes over
  one old-to-new map: pages and owners in a keep-all
  (undecodable or unparseable) context are skipped, only
  `/Font` and its font dictionaries are followed (unchanged
  references stay indirect), scalars are not charged, and
  budget exhaustion is a typed error rather than a silent miss
  — so, outside keep-all contexts, such a font is repointed to
  the pruned clone instead of keeping the unpruned original —
  and a removed page's glyph scan — reachable, while fonts on
  kept pages survive the repoint.
- `merge`'s `/DR` canonical comparison now charges memo-hit key
  copies to the shared whole-merge byte budget (previously
  uncharged), and a digest match is re-verified pairwise by a
  raw stream-byte comparison before two candidates count as
  equal — the 16-byte coded-bytes digest is a filter, not proof
  of equality, and budget exhaustion during verification counts
  as not equal, so the safe rename branch is taken.
- Documentation: the `[0.4.10]`, `[0.4.9]` and `[0.4.8]` CHANGELOG entries
  and the README flatten limits are rescoped so the claims those
  releases shipped stay scoped to the shapes they actually
  covered, each `from 0.4.11` completion above carrying its
  pointer into the older entry and the unchanged Adler-32
  prefix judgement stated as unchanged; what `[0.4.10]` shipped
  on its own is unchanged in the telling.

## [0.4.10] - 2026-12-31

### Fixed

- `flatten`'s appearance shows-value and `/Filter`-resolution walks
  are now bounded in total steps, not just depth: a
  self-referencing Form XObject and a self-referencing `/Filter`
  array terminate against a shared step budget. The budget covers
  every `Do` visit that reaches the XObject lookup: a missing
  XObject name was not charged at all
  in 0.4.10; from 0.4.11 every such `Do` is charged before
  its outcome is decided (cycle back-edges, depth-cap exits and
  memo hits return uncharged), the `/XObject` dictionary is resolved
  once per stream instead of cloned per `Do`, memoised forms are
  checked before charging, and decoded bytes from a successful
  inflation are charged as well as steps (a failed or over-budget
  inflation was not charged in 0.4.11; from 0.4.12 a failed byte
  charge spends the remaining byte budget, undecodable and
  over-budget forms are memoised as unknown, and a spent budget
  stops `Do` expansion). A cycle or an exhausted walk is `Unknown` (unprovable)
  rather than showing: it is never judged empty and never blanked
  — on a valued text/dropdown field it is kept live and reported
  in `unflattenable` with its appearance preserved, unless
  `/NeedAppearances` regeneration is safe for its value
  (WinAnsi-representable, single-line), in which case the
  appearance is regenerated and the field flattened, and on an
  unvalued widget it bakes as-is (in 0.4.10 it counted as showing,
  so a valued field could bake-and-drop; blanking in 0.4.10
  applied only to empty or absent values). A nested form with
  no `/Resources` of its own
  now inherits the enclosing stream's resources when the walk decides
  whether it shows a value. An empty `/Filter []` counts as no
  filter, so the raw
  painting content is judged on its merits and baked instead of
  decoding to zero bytes. A whitespace-only text `/V` counts as
  empty for display in every path — the value test, fill-time
  generation (which installs an empty appearance instead of
  drawing the whitespace, so a character with no WinAnsi byte
  such as U+3000 never bakes as `?`), flatten-time generation and
  the `/NeedAppearances` blanking and multiline exemption all use
  one predicate (from 0.4.11; in 0.4.10 generation still treated
  it as valued, so it could replace a border or bake a
  non-WinAnsi `?`). Under `/NeedAppearances`, a valued text/dropdown
  field whose regeneration is refused — including a non-scalar
  (array) `/V` — is kept live and reported in `unflattenable` with
  its existing appearance preserved rather than blanked. Blanking
  now acts only on a provably value-showing appearance
  (three-state: shows / empty / unknown), so an undecodable
  appearance — including a nested undecodable form, a content
  parse failure or panic, a cycle and an exhausted budget — is
  never blanked (from 0.4.11; in 0.4.10 only a top-level
  decompression failure was exempt), and a
  first-position Flate stream that inflates to usable output but
  fails only its Adler-32 checksum is judged from that output
  instead of being treated as undecodable — the recovered output
  lopdf returns (a clean raw-deflate retry recovers the full
  output when the zlib read yielded nothing; when the first read
  already produced output, judgement is from that prefix, so
  damage after it truncates the judgement; unchanged in 0.4.11).
- `split`'s pruning walk shares resource contexts (`Arc`) for
  streams that inherit their parent's context, and — from 0.4.11 —
  caches one `Arc` per distinct indirect `/Resources` object for
  the whole walk, so distinct forms each carrying `/Resources R`
  share that dictionary instead of deep-copying it per stream (a
  direct inline `/Resources` is still resolved fresh per stream),
  dedups queued streams by (stream id, context) at push time —
  distinct glyph streams and
  pattern/soft-mask names pointing at one stream are each queued
  once — and keys inline font contexts by their resources object
  in a prescan (direct inline `/Resources` deduped by canonical
  key from 0.4.11). When inline Type-3 fonts live in a `/Resources`
  separate from a shared page `/Resources`, the page resources are
  cloned before the glyph repoint, so two kept pages sharing that
  page `/Resources` object each keep resolving their own glyph
  scans in that shape. `merge`'s `/DR` canonical comparison keys
  streams by a 16-byte digest of their coded bytes (charged once
  per distinct object visit) instead of copying coded bytes into
  every referencing key, charges expanded bytes on memo hits, and
  never memoises a budget-exhausted result (memo-hit key copies
  charge to the shared byte budget and a digest match re-verifies
  stream bytes pairwise from 0.4.11 — the digest is a filter, not
  proof of equality), so a large embedded
  font shared by every input dedups while the shared
  whole-merge caps last — each distinct stream charged once
  for its digest in 0.4.10 — instead of re-copying and
  re-charging its program per nesting level per comparison
  (the pairwise re-verification added in 0.4.11 charges each
  distinct stream a second time, roughly halving how many
  large-font inputs dedup before the caps refuse; from 0.4.12
  stream bytes are borrowed instead of cloned for hashing and
  verifying, and a reference pair already verified raw-equal
  answers from a memo instead of being re-charged per
  comparison). The canonical cycle marker now carries
  the ancestor distance (`<cycle:{distance}>`), so a
  cycle-to-self and a cycle-to-grandparent key differently.
- `replace_text`'s `fraction` width is corrected to the Adobe
  base-14 AFM value 167 for every Helvetica and Times face (the
  278 shipped for Helvetica in 0.4.9 came from the URW clone
  table, which is not the defining metrics for the Adobe-named
  faces; Courier stays 600). `/SymbolMT` — including
  subset-prefixed and style-suffixed variants such as
  `ABCDEF+SymbolMT`, `SymbolMTBold`, `SymbolMT-BoldOblique` and
  `SymbolMTItalic` — now resolves to the Symbol face's metrics
  and built-in encoding under the same exact normalised-name
  match as `/Symbol`; names that merely contain `symbol` still
  do not qualify.
- `redraw_page` reads an annotation's `/RD` inner margins in ISO
  32000-2 Table 180 `[left top right bottom]` order (the
  Ghostscript-divergent `[left bottom right top]` order used in
  0.4.9 swapped the 90° and 270° rotated results), so the
  permuted `/RD` beside a rotated `/Rect` on FreeText/Square/
  Circle annotations follows the standard at 90/180/270 — the
  180° result is unchanged.
- Documentation: the `[0.4.9]` and `[0.4.8]` CHANGELOG entries
  and the README flatten limits are rescoped to the shapes those
  releases actually shipped, with `(completed in 0.4.10)` /
  `from 0.4.10` pointers where the fixes above completed the
  earlier claims, and `from 0.4.11` pointers where the
  0.4.11 fixes completed a 0.4.10 claim; what `[0.4.5]`–`[0.4.7]`
  shipped is unchanged in the telling.

## [0.4.9] - 2026-12-31

### Fixed

- `flatten`'s bake gate now covers appearances generated by the
  same run's fill: fill+flatten with a non-WinAnsi value keeps the
  field live, reports it in `unflattenable`, and strips the
  generated `?` appearance so the kept widget does not display it —
  except in the `/NeedAppearances` keep path below, where that
  earlier branch keeps the field without stripping it.
  Under `/NeedAppearances`, a valued text/dropdown field whose
  appearance regeneration is refused (a scalar with no
  WinAnsiEncoding byte, or a non-scalar `/V` carrying a raw value)
  is likewise kept live and reported instead of baking its stale
  appearance, while an empty or absent value blanks only a
  value-showing stale appearance and leaves a decoration-only one
  in place. A whitespace-only text string shows no value, and a
  `Do` counts as showing a value only when its named XObject
  actually does (a missing or border-only XObject shows nothing),
  so a valued field with a decoration-only appearance is
  regenerated where safe (a whitespace-only `/V` was still kept
  as valued in 0.4.9 and in 0.4.10, where it was still generated
  as valued and a character with no WinAnsi byte could bake as
  `?`; from 0.4.11 it counts as empty — with the same handling
  as an empty value in every path, fill included). Appearance streams that cannot be decoded — an
  indirect `/Filter`/`/DecodeParms` that still cannot
  be resolved after a depth-capped recursive resolution, corrupt
  first-position Flate data, or an invalid predictor row — count
  as undecodable and bake as-is rather than being judged empty,
  while a zero-byte coded stream counts as empty (under
  `/NeedAppearances` with an empty value such an appearance was
  still blanked in 0.4.9 — top-level decode failures included:
  the 0.4.9 boolean walk counted undecodable as showing and
  blanking acted on that, with no step budget and no three-state
  judgement; from 0.4.10 only a top-level decompression failure
  was exempt from blanking, and blanking acts only on a
  provably value-showing appearance from 0.4.11, so an
  undecodable appearance is never blanked from 0.4.11); a
  first-position Flate stream that inflates to usable output but
  fails only its Adler-32 checksum is judged from that output
  from 0.4.10 (see `[0.4.10]`); predictor row
  size is validated against the coded bytes before the decoder
  allocates. A duplicate `/Fields` entry can no longer resurrect
  a field already dropped from the field tree. An invisible or
  hidden signature widget is detached without being reported in
  `hidden_skipped`, and the catalog `/Perms` entry is dropped
  when the last signature field is flattened away.
- `merge`'s `/DR` canonical comparison memoises per object across
  the whole merge under shared whole-merge visit/byte caps instead
  of re-walking a shared font once per colliding key, encodes
  scalars unambiguously (length-prefixed), and taints memo entries
  through a cycle counter (the plain cycle marker could still
  collide for distinct cycles in 0.4.9; completed in 0.4.10, when
  the marker carries the ancestor distance, so a cycle-to-self and
  a cycle-to-grandparent key differently); a candidate is compared
  against the whole renamed `/DR` family before a fresh key is
  minted, so an entry identical to an earlier input's renamed copy
  is reused once. `split`'s pruning walk checks its queued sets at
  push time before queueing a child context for an indirect
  stream (distinct glyph streams were already deduped by stream
  id in 0.4.9; pattern/soft-mask names pointing at one stream are
  likewise queued once, and resource contexts are `Arc`-shared
  for inherited contexts — completed in 0.4.10 — with one `Arc`
  per distinct indirect `/Resources` object cached for the whole
  walk from 0.4.11),
  keys inline font contexts deterministically (no fresh id per
  visit), caps the worklist length, and dedups at push time; a
  font inside the shared original inline-Type-3 `/Resources`
  object is no longer repointed at a pruned clone, so two kept
  pages sharing that object — the shape 0.4.9 tested, with each
  page's `/Resources` and each font's `/Resources` the same
  object — keep resolving their own glyph scans. The separate
  shape, inline Type-3 fonts whose own `/Resources` is a
  different object from the shared page `/Resources`, still lost
  its glyphs in 0.4.9; the page resources are cloned before the
  repoint from 0.4.10, so that shape keeps its scans there too. LZW
  predictor rows are validated (checked arithmetic and a limit)
  before the LZW decode allocates.
- `replace_text` gates a font's built-in metrics and built-in
  encoding on one shared exact normalised-name match: a name that
  merely contains `symbol`/`zapfdingbats` (for example
  `/SegoeUISymbol`) now uses WinAnsi/base-14 metrics, while
  `Symbol`, `ABCDEF+Symbol` and `Symbol,Bold` keep the Symbol
  table. The `fraction` glyph (StandardEncoding 0xA4) has explicit
  per-face widths — 278 for the four Helvetica faces and 167 for
  the four Times faces as shipped in 0.4.9 (corrected in 0.4.10:
  167 for every Helvetica and Times face under the Adobe base-14
  AFM, the defining metrics for those faces; the URW clone table
  that gave 278 for Helvetica must not be used for the
  Adobe-named base-14 faces) — instead of fall-through widths.
- `redraw_page` strips structure text keys in three further
  shapes: an element whose `/Pg` names another page but whose
  whole `/K` subtree belongs to the redrawn page (the subtree
  decides; its `/Pg` still strips only on the `/Pg`-based tie), a
  tied untyped element (neither `/Type` nor `/K`) in both the
  direct and indirect detach branches, and a ParentTree key
  stored as an indirect integer (resolved before the scrub, with
  kept keys feeding the `/Limits` recompute). On rotated pages an
  annotation's `/RD` inner margins permute with the rotation
  beside its `/Rect` (FreeText/Square/Circle at 90/180/270; from
  0.4.10 the permutation reads `/RD` in ISO 32000-2 Table 180
  `[left top right bottom]` order — 0.4.9 used
  `[left bottom right top]`, swapping the 90° and 270° results). The
  64-element structure-depth boundary is pinned by a test (64
  redraws, 65 is a typed error before any endpoint call).
- Documentation: the `[0.4.5]`, `[0.4.7]` and `[0.4.8]` CHANGELOG
  entries are rescoped to the shapes and categories those releases
  actually shipped, with `(completed in 0.4.9)` pointers where a
  later shape completed the claim, and the README flatten limits
  now describe the post-0.4.9-A–D behaviour.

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
  — including an entry identical to an earlier input's renamed
  copy (completed in 0.4.9) — (conflicting entries keep fresh keys,
  and appearance `/DA` references are not rewritten to them); the
  canonical walk is charged a 100,000-visit / 16 MiB budget per
  key — two per comparison when both entries are keyed — memoised
  per object across the whole merge under
  shared whole-merge visit/byte caps (completed in 0.4.9), and
  exhaustion is treated as not-equal. Predictor row sizing in the
  split walk's inflate
  path uses checked arithmetic and rejects a predicted row larger
  than the available data before allocating.
- `flatten` treats an appearance stream that cannot be decoded
  (including one whose decode panics in the underlying parser) as
  drawable and bakes it as-is, rather than aborting the flatten;
  a present `/Filter` that still cannot be resolved (nested or
  dangling references), first-position Flate data that does not
  inflate cleanly, and an invalid predictor row likewise count as
  undecodable (completed in 0.4.9; a first-position Flate stream
  that inflates to usable output but fails only its Adler-32
  checksum is judged from that output from 0.4.10 — see
  `[0.4.10]`), while a zero-byte coded stream
  counts as empty. The WinAnsi gate now applies only to
  text/dropdown appearances generated during the same run
  (including an appearance generated by this run's fill, not only
  by flatten-time generation; completed in 0.4.9 — a widget kept
  by that gate loses that generated `/AP`): an
  existing drawable appearance and button widgets bake whatever
  the value's encoding. PDFDocEncoding bytes in the 0x80–0x9F
  range (plus 0xA0, the Euro sign) are decoded to their characters
  before re-encoding. A valued text/dropdown field whose
  appearance paints only decoration (no text-showing operator
  carrying a non-whitespace string, no `Do` whose named Form/Image
  XObject shows a value — a missing or border-only XObject shows
  nothing — and no inline image; completed in 0.4.9) has its
  appearance regenerated where safe; a decoration-only appearance
  stays acceptable for an unvalued widget, including under
  `/NeedAppearances` (completed in 0.4.9). String `/V` values are
  judged on their decoded text, so `<FEFF>` counts as empty, and
  signature fields carry no display value: an invisible or hidden
  signature widget is detached without being baked or reported in
  `hidden_skipped` (so a hidden signature is not reported;
  completed in 0.4.9), and when the last signature field is
  flattened away the catalog `/Perms` entry is dropped with it,
  so no flattened-away signature dictionary stays reachable
  through the removed `/AcroForm` or `/Perms` beside a stripped
  `/SigFlags` (completed in 0.4.9), while a visible one falls away
  like a pushbutton. Under `/NeedAppearances`, a multiline or comb
  field (or a newline-valued field) with a value-showing appearance
  keeps that appearance instead of being regenerated on one line;
  an empty value — or an absent `/V` with no raw value — blanks
  only a value-showing stale appearance to draw-nothing and leaves
  a decoration-only appearance in place (completed in 0.4.9;
  whitespace-only values share the empty-value handling, and
  blanking acts only on a provably value-showing appearance,
  from 0.4.11), and
  a valued field whose regeneration is refused (a scalar with no
  WinAnsiEncoding byte, or a non-scalar `/V` carrying a raw value)
  is kept live and reported in `unflattenable` instead of baking
  its stale appearance (completed in 0.4.9). In `flatten`,
  appearance bytes resolve indirect `/Filter`/`/DecodeParms`
  entries recursively
  (depth-capped; completed in 0.4.9) before decoding, and a
  `/Filter` that still cannot be resolved counts as undecodable
  rather than being judged from its coded bytes (in `split`'s
  walk, a stream whose resolved `/Filter` list still cannot be
  read falls back to its raw coded bytes), and a cyclic
  field tree no longer hangs the `/Fields` rewrite.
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
  belongs to the redrawn page (the subtree decides even when the
  element's own `/Pg` names another page, and an untyped tied
  element loses all four keys; completed in 0.4.9), with `/T` also
  stripped on a tied element. On rotated pages a FreeText
  annotation's `/CL` rotates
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
  are kept once from 0.4.8, including a match against an earlier
  renamed copy from 0.4.9; appearance `/DA` references are not
  rewritten to the fresh keys).
- `flatten` completes the remaining shapes of the 0.4.6 contract: an
  appearance stream with no painting operator is treated as empty
  and regenerated where safe (for a valued text/dropdown field, an
  appearance that only paints decoration is likewise regenerated,
  from 0.4.8), and `/NeedAppearances` forces regeneration even of
  a drawable stale appearance — except a multiline/comb field
  whose value-showing appearance is kept, and an empty value,
  which regenerates as draw-nothing (from 0.4.8); an empty or
  absent value now blanks only a value-showing stale appearance
  and leaves a decoration-only one in place, and a valued field
  whose regeneration is refused (a scalar with no WinAnsiEncoding
  byte, or a non-scalar `/V` carrying a raw value) is kept live
  and reported in `unflattenable` instead of baking its stale
  appearance (completed in 0.4.9). A scalar `/V`
  with a character that has no WinAnsiEncoding byte is never baked
  as `?` when this run generates the appearance (an existing
  drawable appearance is baked as-is whatever the value's
  encoding, from 0.4.8; an appearance generated by this run's
  fill is covered too, and a widget kept by that gate loses that
  generated `/AP` — completed in 0.4.9), any
  non-empty array/stream `/V` counts
  as valued, and password fields are kept live and reported in
  `unflattenable` rather than baked as clear text (no asterisks
  are synthesised);
  when `/Fields` is rewritten for the survivors, `/XFA` and
  `/SigFlags` are dropped and `/CO` is filtered to survivors.
  An appearance stream that cannot be decoded counts as drawable
  and is baked as-is (from 0.4.8; a present-but-unresolvable
  `/Filter`, corrupt first-position Flate data and an invalid
  predictor row count as undecodable, completed in 0.4.9).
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
  (That held as shipped for all four operations; the `flatten`
  and `split` shapes later changed: from 0.4.8 `flatten` treats an
  undecodable appearance — a crafted inline image included — as
  drawable and bakes it as-is rather than erroring, and `split`
  skips its pruning walk entirely when no reachable context holds
  a non-empty `/XObject`, so a crafted inline image alone in page
  content no longer errors there either; when the walk does run,
  a parser panic is still a typed parse error and an ordinary
  decode failure keeps that context's `/XObject`s (0.4.7).)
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
