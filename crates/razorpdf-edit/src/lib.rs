//! Structural PDF editing: merge, split, rotate, and AES-256 encrypt/decrypt.
//!
//! Page ranges everywhere in this crate are **1-based** and accept the
//! syntax `1-3,7,9-` (single page, inclusive range, or open-ended range).
//!
//! # Limits
//!
//! - Cross-document links/destinations are not rewritten: internal GoTo
//!   destinations whose target page objects were copied keep pointing at the
//!   copied page (object ids are remapped), but named destinations and
//!   remote-go-to (`GoToR`) actions are preserved verbatim and may not
//!   resolve in the merged file. Annotations (links, widgets) are preserved
//!   as-is from their source page.
//! - `split` drops the document outline, because outline destinations may
//!   point at pages that were removed. It likewise drops catalog entries
//!   (`/StructTreeRoot`, `/OpenAction`, `/Dests`, `/Names`), the AcroForm
//!   `/XFA` (whose datasets carry values for removed pages too), and
//!   fields/annotations that reference removed pages, and prunes
//!   page-level `/XObject` entries (including in a shared `/Resources`)
//!   that kept pages do not draw — walking page content, nested forms,
//!   Type-3 glyphs, annotation appearances, tiling patterns and
//!   soft-mask groups — so undrawn `/XObject`s in those contexts are
//!   not reachable from the kept pages, except in a keep-all context
//!   (content that could not be decoded or parsed), where every
//!   `/XObject` is deliberately kept and a removed page's entry may
//!   remain reachable. Other resource categories
//!   reached through a shared `/Resources` (`/Pattern`, `/Shading`,
//!   `/ExtGState`, fonts, ...) entries themselves are NOT pruned, so
//!   content held only there can still be recovered from the output.
//! - Encrypted inputs cannot be edited unless they open with an empty user
//!   password; otherwise `merge`/`split`/`rotate` fail with
//!   [`EditError::Encrypted`] saying to decrypt first (see [`decrypt`]).
//!   Encryption uses AES-256 with [`lopdf::Permissions::all`]. Empty
//!   *user* and *owner* passwords are both rejected by [`encrypt`] (they
//!   would produce a file anyone can open).
//! - `merge` combines the AcroForm `/Fields` of every input into the
//!   output catalog's `/AcroForm` (other AcroForm keys: first input wins,
//!   `/DR` sub-dictionaries such as `/Font` are unioned, and
//!   `/XFA`/`/SigFlags` are dropped), so fields from later inputs stay
//!   listed and fillable. If two inputs carry a field with the same root
//!   name, the later root is renamed (`name_2`, ...) with a warning in
//!   [`MergeReport::warnings`] instead of silently dropping its fields.
//! - Every save goes through a temp file in the output's directory,
//!   renamed over the target only on success, so a failed write never
//!   truncates the input even when output aliases input. The rename
//!   lands on the symlink-resolved target (a symlink at the output path
//!   survives and its target is replaced), the existing file's mode is
//!   carried onto the replacement, the temp file is created exclusively
//!   (`create_new`, never following a planted link), and non-regular
//!   targets (devices, pipes) are written directly with no rename.
//! - Passwords are never included in errors returned by this crate.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use lopdf::encryption::crypt_filters::{Aes256CryptFilter, CryptFilter};
use lopdf::{
    Bookmark, Dictionary, Document, EncryptionState, EncryptionVersion, Object, ObjectId,
    Permissions,
};
use serde::Serialize;
use thiserror::Error;

pub mod acroform;
pub mod imaging;
pub mod redraw;
pub mod textops;

pub use acroform::{
    fill_form, fill_form_with_report, list_fields, FieldType, FieldValue, FillFormReport, FormField,
};
pub use imaging::{stamp_image, stamp_text, watermark, StampReport, WatermarkReport};
pub use redraw::{redraw_page, RedrawConfig, RedrawReport};
pub use textops::{
    replace_text, replace_text_with_options, OverflowedReplacement, ReplaceReport,
    ReplaceTextOptions, Replacement, SkippedReplacement, TextRule,
};

/// Maximum nesting depth honoured when rewriting object references during a
/// merge. Deeper objects are rejected instead of risking a stack overflow on
/// hostile input.
pub(crate) const MAX_OBJECT_DEPTH: usize = 128;

/// Maximum total expanded `/Contents` references honoured per page when
/// flattening indirect content arrays in `add_page_content`. Counts every
/// array visit, not only produced refs, so a doubling DAG of shared arrays
/// (~25 objects expanding to millions of refs) is cut off after a bounded,
/// countable amount of work instead of multiplying exponentially. 100k is
/// far above any real page (which uses a handful of content streams) yet
/// still completes in milliseconds.
const MAX_EXPANDED_CONTENT_REFS: usize = 100_000;

/// Budgets for the `/DR` canonical-key walk (`canonical_object_key`).
/// Counts every object visit, so a doubling DAG of shared references
/// (each level referencing the previous object twice) is cut off after
/// a bounded, countable amount of work instead of re-expanding
/// exponentially; stream coded bytes are charged against the byte
/// budget BEFORE they are copied into the key, so a DAG whose visits
/// stay under the visit cap but whose repeated stream content would
/// multiply the key bytes is cut off too. Both caps sit far above a
/// real font/resource dictionary (a handful of entries plus, for an
/// embedded font, one font-program stream). On exhaustion the caller
/// treats the entries as NOT equal and takes the conflict (rename)
/// path, so both resources survive — only the identical-content dedup
/// is missed for pathological inputs, never correctness.
const MAX_CANONICAL_KEY_VISITS: usize = 100_000;
const MAX_CANONICAL_KEY_BYTES: usize = 16 * 1024 * 1024;

/// Memoisation bounds for [`CanonicalKeyer`] (N5): a per-object key is
/// memoised across the whole merge only when small, and the memo as a
/// whole is capped, so a crafted document cannot grow it without
/// bound. Keys past these bounds are recomputed per comparison (still
/// bounded by the per-key budgets above) — only the identical-content
/// dedup is missed for them in the worst case. Stream content keys by
/// digest (N8), so a large embedded font's key is small and memoisable
/// however large its font program is; the per-key bound therefore
/// rises to the per-key byte cap itself.
const MAX_CANONICAL_MEMO_KEY_BYTES: usize = MAX_CANONICAL_KEY_BYTES;
const MAX_CANONICAL_MEMO_BYTES: usize = 64 * 1024 * 1024;

/// Digest a stream's coded bytes into a fixed 16-byte key fragment
/// (N8): two independent 64-bit mixes (FNV-1a and a polynomial
/// rolling hash, both seeded with the length in the second) over
/// every byte. Keying streams by digest instead of copying the coded
/// bytes into the key means a large embedded font (megabytes of font
/// program) contributes 16 bytes to every key that references it,
/// so nested references no longer copy — and re-charge the
/// whole-merge byte cap for — the full program per level, per
/// comparison. The caller charges the coded length ONCE per actual
/// stream visit (memoised objects are hashed once per distinct
/// object per merge), bounding total hashing work.
///
/// N10: this digest is a FILTER, not proof of equality — the two
/// mixes are both cheap for a crafted input to collide jointly
/// (base-31 chunk collisions such as `Aa`/`BB` are trivial, and a
/// joint FNV+rolling collision is a ~2^32 birthday search, not the
/// 128-bit space a cryptographic hash gives). [`CanonicalKeyer::equal`]
/// therefore never trusts a digest-only key match for streams: when
/// the keys match, it re-verifies the two objects pairwise, comparing
/// stream contents byte for byte.
fn stream_content_digest(bytes: &[u8]) -> [u8; 16] {
    let mut fnv: u64 = 0xcbf2_9ce4_8422_2325;
    let mut roll: u64 = 0x9e37_79b9_7f4a_7c15 ^ (bytes.len() as u64);
    for &byte in bytes {
        fnv ^= u64::from(byte);
        fnv = fnv.wrapping_mul(0x0000_0100_0000_01b3);
        roll = roll.wrapping_mul(31).wrapping_add(u64::from(byte));
    }
    let mut digest = [0u8; 16];
    digest[..8].copy_from_slice(&fnv.to_be_bytes());
    digest[8..].copy_from_slice(&roll.to_be_bytes());
    digest
}

/// Whole-merge accounting for [`CanonicalKeyer`] (N5): actual walk
/// calls and appended key bytes across every comparison of one merge
/// share these caps. Exhaustion makes a key `None` (entries compare
/// not-equal and take the rename path), never an unbounded walk.
const MAX_CANONICAL_TOTAL_VISITS: usize = 10_000_000;
const MAX_CANONICAL_TOTAL_BYTES: usize = 256 * 1024 * 1024;

/// Total decompressed bytes charged per target page in
/// `add_page_content`'s graphics-state scan ([`open_q_depth`]). The
/// visit budget alone does not bound bytes there: a page whose
/// `/Contents` repeats one large stream thousands of times would
/// otherwise be decoded and parsed once per reference. Every
/// occurrence charges the stream's decompressed length (parse
/// results are cached per stream id, so the charge is the bound on
/// repeated work, mirroring the stamp-source budget in `imaging.rs`
/// and the joined-content cap in split). 64 MiB is far above any
/// real page.
const MAX_TARGET_CONTENT_BYTES: usize = 64 * 1024 * 1024;

/// Parent-chain walk bound when inheriting `/Rotate` from a page-tree node.
pub(crate) const MAX_ROTATE_WALK: usize = 32;

/// Maximum password length in bytes (PDF V5 / SASLprep limit). Longer
/// passwords are rejected by [`encrypt`] rather than silently producing an
/// undecryptable file.
const MAX_PASSWORD_BYTES: usize = 127;

/// Errors returned by the editing operations. Variants name the cause (the
/// offending range token, the invalid rotation, the failing path) and never
/// contain a password.
#[derive(Debug, Error)]
pub enum EditError {
    /// No input PDFs were supplied to [`merge`].
    #[error("no input PDFs provided")]
    NoInputs,
    /// A document contained no pages.
    #[error("{path} has no pages")]
    NoPages { path: PathBuf },
    /// Input is encrypted and did not open with an empty user password;
    /// decrypt it first.
    #[error("{path} is encrypted; decrypt it first (e.g. with `decrypt`)")]
    Encrypted { path: PathBuf },
    /// A page-range token was malformed.
    #[error("invalid page range token '{token}': {reason}")]
    InvalidPageRange { token: String, reason: String },
    /// A page-range token referred to a page outside the document.
    #[error("page range token '{token}' is out of range for a {page_count}-page document")]
    PageRangeOutOfRange { token: String, page_count: usize },
    /// Rotation is not one of 90, 180 or 270 degrees.
    #[error("invalid rotation {degrees} degree(s): must be 90, 180 or 270")]
    InvalidRotation { degrees: i32 },
    /// Reading an input file failed.
    #[error("cannot read {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// Writing the output file failed.
    #[error("cannot write {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// An input file is not a parseable PDF.
    #[error("cannot parse PDF {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: lopdf::Error,
    },
    /// An object tree nested deeper than [`MAX_OBJECT_DEPTH`].
    #[error("object nesting too deep in {path} (limit {MAX_OBJECT_DEPTH})")]
    NestingTooDeep { path: PathBuf },
    /// Expanding page content (references, visited streams, or
    /// decompressed bytes — see the call site) would exceed the
    /// budget in `limit` (e.g. DAG-shared content arrays whose naive
    /// expansion multiplies exponentially).
    #[error("content expansion exceeds the limit of {limit}")]
    ContentExpansionTooLarge { limit: usize },
    /// Encryption failed (the password is intentionally not named).
    #[error("cannot encrypt {path}: {reason}")]
    Encrypt { path: PathBuf, reason: String },
    /// Decryption failed, e.g. a wrong password (never named).
    #[error("cannot decrypt {path}: {reason}")]
    Decrypt { path: PathBuf, reason: String },
    /// Opacity outside the inclusive range 0..=1.
    #[error("invalid opacity {opacity}: must be between 0 and 1")]
    InvalidOpacity { opacity: f64 },
    /// A colour component/specification was malformed or out of range.
    #[error("invalid colour '{color}': {reason}")]
    InvalidColor { color: String, reason: String },
    /// An imaging argument (font, size, dimensions, empty stamp) was invalid.
    #[error("invalid stamp argument: {reason}")]
    InvalidStamp { reason: String },
    /// An image file could not be read or decoded.
    #[error("cannot use image {path}: {reason}")]
    Image { path: PathBuf, reason: String },
    /// `fill_form` was given names that match no form field.
    #[error("unknown form field(s): {names}", names = names.join(", "))]
    UnknownFields { names: Vec<String> },
    /// A value could not be applied to the named field (wrong kind).
    #[error("invalid value for form field '{field}': {reason}")]
    InvalidFieldValue { field: String, reason: String },
    /// A field type cannot be filled by this crate (e.g. signatures).
    #[error("unsupported form field '{field}': {reason}")]
    UnsupportedField { field: String, reason: String },
    /// A `replace_text` rule or option was invalid (empty rule list, empty
    /// `find`, non-positive font-size override).
    #[error("invalid text replacement: {reason}")]
    InvalidTextRule { reason: String },
    /// A `redraw_page` argument was invalid (empty instruction, page 0, or
    /// the endpoint not marked image-response capable).
    #[error("invalid redraw request: {reason}")]
    InvalidRedraw { reason: String },
    /// Redraw failed at the endpoint, in decoding its response, or in OCR
    /// setup — the reason names the failing stage.
    #[error("cannot redraw page in {path}: {reason}")]
    Redraw { path: PathBuf, reason: String },
    /// Text extraction (span geometry) for a text op failed.
    #[error("cannot extract text from {path}: {reason}")]
    Extract { path: PathBuf, reason: String },
}

/// Report returned by [`merge`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MergeReport {
    /// Output path written.
    pub output: PathBuf,
    /// Total page count of the merged document.
    pub page_count: usize,
    /// Page count of each input, in input order.
    pub input_page_counts: Vec<usize>,
    /// Whether one outline entry per input was added.
    pub bookmarks: bool,
    /// Non-fatal merge deviations, e.g. a duplicate form-field root name
    /// from a later input that was renamed so both fields stay fillable
    /// instead of silently dropping the later one. Empty for a clean
    /// merge.
    pub warnings: Vec<String>,
}

/// Report returned by [`split`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SplitReport {
    /// Output path written.
    pub output: PathBuf,
    /// Page count of the split output.
    pub page_count: usize,
    /// 1-based page numbers kept, in output order.
    pub pages: Vec<usize>,
}

/// Report returned by [`rotate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RotateReport {
    /// Output path written.
    pub output: PathBuf,
    /// Total page count of the document.
    pub page_count: usize,
    /// 1-based page numbers that were rotated.
    pub pages: Vec<usize>,
    /// Rotation added to each page, in degrees (90, 180 or 270).
    pub degrees: i32,
}

/// Parse a 1-based page-range spec such as `1-3,7,9-` against a page count.
///
/// Tokens are comma-separated; each token is `N`, `N-M` (inclusive) or `N-`
/// (through the last page). Duplicate pages are collapsed, keeping the
/// first occurrence. Malformed tokens and out-of-range pages are errors
/// naming the offending token.
///
/// # Limits
///
/// The spec is 1-based: `0` is never valid.
pub fn parse_page_range(spec: &str, page_count: usize) -> Result<Vec<usize>, EditError> {
    if spec.trim().is_empty() {
        return Err(EditError::InvalidPageRange {
            token: spec.to_string(),
            reason: "range spec is empty".to_string(),
        });
    }
    let mut pages: Vec<usize> = Vec::new();
    let mut seen: HashSet<usize> = HashSet::new();
    for raw_token in spec.split(',') {
        let token = raw_token.trim();
        if token.is_empty() {
            return Err(EditError::InvalidPageRange {
                token: raw_token.to_string(),
                reason: "empty token in page range".to_string(),
            });
        }
        let push = |page: usize, pages: &mut Vec<usize>, seen: &mut HashSet<usize>| {
            if seen.insert(page) {
                pages.push(page);
            }
        };
        match token.split_once('-') {
            None => {
                let page = parse_page_number(token, token, page_count)?;
                push(page, &mut pages, &mut seen);
            }
            Some((start, end)) => {
                let start = start.trim();
                let end = end.trim();
                if start.is_empty() {
                    return Err(EditError::InvalidPageRange {
                        token: token.to_string(),
                        reason: "range is missing its start page".to_string(),
                    });
                }
                let from = parse_page_number(start, token, page_count)?;
                let to = if end.is_empty() {
                    page_count
                } else {
                    parse_page_number(end, token, page_count)?
                };
                if from > to {
                    return Err(EditError::InvalidPageRange {
                        token: token.to_string(),
                        reason: format!("range start {from} is after range end {to}"),
                    });
                }
                for page in from..=to {
                    push(page, &mut pages, &mut seen);
                }
            }
        }
    }
    Ok(pages)
}

/// Parse one 1-based page number, naming `token` on any failure.
fn parse_page_number(text: &str, token: &str, page_count: usize) -> Result<usize, EditError> {
    let page: usize = text.parse().map_err(|_| EditError::InvalidPageRange {
        token: token.to_string(),
        reason: format!("'{text}' is not a page number"),
    })?;
    if page == 0 {
        return Err(EditError::InvalidPageRange {
            token: token.to_string(),
            reason: "pages are 1-based; 0 is not a page".to_string(),
        });
    }
    if page > page_count {
        return Err(EditError::PageRangeOutOfRange {
            token: token.to_string(),
            page_count,
        });
    }
    Ok(page)
}

/// Validate a rotation amount: only 90, 180 and 270 are accepted.
fn validate_degrees(degrees: i32) -> Result<i32, EditError> {
    match degrees {
        90 | 180 | 270 => Ok(degrees),
        other => Err(EditError::InvalidRotation { degrees: other }),
    }
}

/// Whether `password` becomes empty under lopdf's SASLprep
/// normalisation (`stringprep::saslprep`, encryption Algorithm 2.A):
/// every character is one stringprep maps to nothing (RFC 3454 table
/// B.1 — U+00AD, U+200B, U+FEFF, variation selectors, ...). Such a
/// password (e.g. only U+200B or only U+00AD) passes a raw `is_empty`
/// check yet normalises to an empty string, producing a PDF anyone can
/// open. This crate cannot depend on `stringprep` directly, so the B.1
/// set is matched here; characters outside it survive mapping (possibly
/// transliterated, e.g. non-ASCII spaces to `' '`), so an all-B.1
/// password is exactly the normalised-empty shape.
fn password_empty_after_normalisation(password: &str) -> bool {
    !password.is_empty()
        && password.chars().all(|c| {
            matches!(
                c,
                '\u{00AD}'
                    | '\u{034F}'
                    | '\u{1806}'
                    | '\u{180B}'
                    | '\u{180C}'
                    | '\u{180D}'
                    | '\u{200B}'
                    | '\u{200C}'
                    | '\u{200D}'
                    | '\u{2060}'
                    | '\u{FE00}'
                    | '\u{FE01}'
                    | '\u{FE02}'
                    | '\u{FE03}'
                    | '\u{FE04}'
                    | '\u{FE05}'
                    | '\u{FE06}'
                    | '\u{FE07}'
                    | '\u{FE08}'
                    | '\u{FE09}'
                    | '\u{FE0A}'
                    | '\u{FE0B}'
                    | '\u{FE0C}'
                    | '\u{FE0D}'
                    | '\u{FE0E}'
                    | '\u{FE0F}'
                    | '\u{FEFF}'
            )
        })
}

/// Reject an empty (raw or after-normalisation) password of the given
/// kind (`"user"`/`"owner"`); the password itself is never named.
fn validate_password_nonempty(kind: &str, password: &str, path: &Path) -> Result<(), EditError> {
    if password.is_empty() || password_empty_after_normalisation(password) {
        return Err(EditError::Encrypt {
            path: path.to_path_buf(),
            reason: format!(
                "{kind} password must not be empty (an empty {kind} password \
                 produces a PDF anyone can open, including one that is empty \
                 only after SASLprep normalisation); provide a non-empty \
                 {kind} password"
            ),
        });
    }
    Ok(())
}

/// Reject a password longer than [`MAX_PASSWORD_BYTES`] bytes. The limit is
/// in UTF-8 bytes (`str::len`), not chars; the password itself is never
/// named in the error.
fn validate_password_length(kind: &str, password: &str, path: &Path) -> Result<(), EditError> {
    let len = password.len();
    if len > MAX_PASSWORD_BYTES {
        return Err(EditError::Encrypt {
            path: path.to_path_buf(),
            reason: format!(
                "{kind} password is {len} bytes, exceeding the \
                 {MAX_PASSWORD_BYTES}-byte PDF password limit"
            ),
        });
    }
    Ok(())
}

/// Load a PDF from `path`, mapping failures to [`EditError::Io`] (genuine
/// I/O errors) or [`EditError::Parse`].
///
/// A document that stays encrypted after load (lopdf returns a hollow shell
/// when the empty user password does not open it) is [`EditError::Encrypted`],
/// not a parse failure. Documents opening with an empty user password are
/// decrypted in memory by lopdf and load normally.
pub(crate) fn load(path: &Path) -> Result<Document, EditError> {
    let doc = load_document(path)?;
    if doc.is_encrypted() {
        return Err(EditError::Encrypted {
            path: path.to_path_buf(),
        });
    }
    Ok(doc)
}

/// Load a PDF from `path` without the encrypted-shell check (used by
/// [`encrypt`], which diagnoses already-encrypted input itself).
fn load_document(path: &Path) -> Result<Document, EditError> {
    Document::load(path).map_err(|e| match e {
        lopdf::Error::IO(ref io) => EditError::Io {
            path: path.to_path_buf(),
            source: std::io::Error::new(io.kind(), io.to_string()),
        },
        other => EditError::Parse {
            path: path.to_path_buf(),
            source: other,
        },
    })
}

/// Monotonic counter making each atomic-save temp file name unique
/// within this process (combined with the pid for across processes).
static SAVE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Temp path for an atomic save of `out`: a sibling of `out` (same
/// directory, hence same filesystem, so the final rename is atomic).
fn atomic_temp_path(out: &Path) -> PathBuf {
    let dir = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = out
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "output".to_string());
    let n = SAVE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".{stem}.tmp-{}-{n}", std::process::id()))
}

/// How a save to `out` must proceed (N7): the *resolved* target path
/// (symlinks followed, so the rename lands on the link's target and the
/// link itself survives), the existing target's permissions (copied onto
/// the temp file so a save never widens them), and whether the target is
/// non-regular (char device, pipe, `/dev/stdout`, a directory, ...) and
/// must be written directly instead of via temp+rename — renaming over a
/// device link would replace the link with a regular file.
struct SaveTarget {
    resolved: PathBuf,
    permissions: Option<std::fs::Permissions>,
    direct: bool,
}

fn resolve_save_target(out: &Path) -> SaveTarget {
    match std::fs::metadata(out) {
        Ok(meta) => SaveTarget {
            resolved: std::fs::canonicalize(out).unwrap_or_else(|_| out.to_path_buf()),
            direct: !meta.file_type().is_file(),
            permissions: if meta.file_type().is_file() {
                Some(meta.permissions())
            } else {
                None
            },
        },
        Err(_) => {
            // Missing target, or a dangling symlink: follow the link
            // chain by hand so a dangling link's (not yet existing)
            // target is the file created/replaced, not the link.
            let is_link = std::fs::symlink_metadata(out)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            if is_link {
                let resolved = resolve_symlink_chain(out);
                return match std::fs::metadata(&resolved) {
                    Ok(meta) => SaveTarget {
                        resolved: std::fs::canonicalize(&resolved).unwrap_or(resolved),
                        direct: !meta.file_type().is_file(),
                        permissions: if meta.file_type().is_file() {
                            Some(meta.permissions())
                        } else {
                            None
                        },
                    },
                    Err(_) => SaveTarget {
                        resolved,
                        permissions: None,
                        direct: false,
                    },
                };
            }
            SaveTarget {
                resolved: out.to_path_buf(),
                permissions: None,
                direct: false,
            }
        }
    }
}

/// Follow a symlink chain (including a dangling final target) by hand,
/// bounded so a symlink loop terminates. Returns the last path reached.
fn resolve_symlink_chain(out: &Path) -> PathBuf {
    let mut current = out.to_path_buf();
    for _ in 0..40 {
        if let Ok(canon) = std::fs::canonicalize(&current) {
            return canon;
        }
        let Ok(link) = std::fs::read_link(&current) else {
            return current;
        };
        current = if link.is_absolute() {
            link
        } else {
            match current.parent() {
                Some(parent) => parent.join(link),
                None => link,
            }
        };
    }
    current
}

/// Create the atomic-save temp file for `target` with `create_new`
/// (no-follow), trying a bounded number of fresh pid+counter names so a
/// planted file/symlink at a predicted name fails closed instead of
/// being followed (N7, the D21 pattern from redraw). The existing
/// target's permissions are copied onto the temp before the rename.
fn create_atomic_temp(target: &SaveTarget) -> Result<(PathBuf, std::fs::File), EditError> {
    let mut last_error: Option<std::io::Error> = None;
    for _ in 0..16 {
        let tmp = atomic_temp_path(&target.resolved);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => {
                if let Some(perms) = &target.permissions {
                    if let Err(e) = std::fs::set_permissions(&tmp, perms.clone()) {
                        let _ = std::fs::remove_file(&tmp);
                        return Err(EditError::Write {
                            path: target.resolved.clone(),
                            source: e,
                        });
                    }
                }
                return Ok((tmp, file));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_error = Some(e);
            }
            Err(e) => {
                return Err(EditError::Write {
                    path: target.resolved.clone(),
                    source: e,
                });
            }
        }
    }
    Err(EditError::Write {
        path: target.resolved.clone(),
        source: last_error.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "unique temp name exhausted (16 create_new attempts)",
            )
        }),
    })
}

/// Save `doc` to `out` atomically: serialize to a temp file in the same
/// directory and rename it over the target only after the write succeeds,
/// so a failed write (or a failed rename, e.g. `out` is a directory)
/// never truncates the previous file at `out` — which matters when `out`
/// aliases the input. The temp file is removed on any failure.
///
/// The output path keeps its pre-atomic-save meaning (N7): a symlink at
/// `out` is followed and its target replaced (the link survives), an
/// existing file's permissions are carried onto the replacement, and a
/// non-regular target (`/dev/stdout`, a pipe, a char device) is written
/// directly with no temp file and no rename.
pub(crate) fn save(doc: &mut Document, out: &Path) -> Result<(), EditError> {
    use std::io::Write as _;
    let target = resolve_save_target(out);
    if target.direct {
        let file = std::fs::File::create(&target.resolved).map_err(|e| EditError::Write {
            path: out.to_path_buf(),
            source: e,
        })?;
        // Buffered like lopdf's own `save` (N13): a raw `File` makes
        // every small `save_to` write a syscall.
        let mut writer = std::io::BufWriter::new(file);
        doc.save_to(&mut writer).map_err(|e| EditError::Write {
            path: out.to_path_buf(),
            source: e,
        })?;
        writer.flush().map_err(|e| EditError::Write {
            path: out.to_path_buf(),
            source: e,
        })?;
        return Ok(());
    }
    let (tmp, file) = create_atomic_temp(&target).map_err(|e| match e {
        EditError::Write { source, .. } => EditError::Write {
            path: out.to_path_buf(),
            source,
        },
        other => other,
    })?;
    let mut writer = std::io::BufWriter::new(file);
    let write_result = doc.save_to(&mut writer).and_then(|()| writer.flush());
    if let Err(e) = write_result {
        drop(writer);
        let _ = std::fs::remove_file(&tmp);
        return Err(EditError::Write {
            path: out.to_path_buf(),
            source: e,
        });
    }
    drop(writer);
    if let Err(e) = std::fs::rename(&tmp, &target.resolved) {
        let _ = std::fs::remove_file(&tmp);
        return Err(EditError::Write {
            path: out.to_path_buf(),
            source: e,
        });
    }
    Ok(())
}

/// Rewrite every [`Object::Reference`] inside `obj` through `map`.
///
/// References absent from `map` (dangling in the source) are left unchanged.
/// Recursion is depth-bounded so hostile nesting cannot overflow the stack.
pub(crate) fn remap_object(
    obj: &mut Object,
    map: &HashMap<ObjectId, ObjectId>,
    depth: usize,
) -> Result<(), ()> {
    if depth > MAX_OBJECT_DEPTH {
        return Err(());
    }
    match obj {
        Object::Reference(id) => {
            if let Some(new_id) = map.get(id) {
                *id = *new_id;
            }
        }
        Object::Array(items) => {
            for item in items {
                remap_object(item, map, depth + 1)?;
            }
        }
        Object::Dictionary(dict) => {
            for (_, value) in dict.iter_mut() {
                remap_object(value, map, depth + 1)?;
            }
        }
        Object::Stream(stream) => {
            for (_, value) in stream.dict.iter_mut() {
                remap_object(value, map, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Document title for a merge bookmark: the input's file name.
fn bookmark_title(path: &Path, index: usize) -> String {
    match path.file_name().and_then(|n| n.to_str()) {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => format!("Document {}", index + 1),
    }
}

/// Concatenate `inputs` in order into `out`, rebuilding the page tree.
///
/// When `bookmarks` is true the outline gains one entry per input file
/// (titled by file name) pointing at that file's first page. Objects are
/// renumbered after the rebuild and unreachable objects pruned.
///
/// # Limits
///
/// Cross-document links are not rewritten (see the crate docs); each page's
/// annotations travel with the page. The first input's catalog entries
/// (other than `/Pages` and `/Outlines`) are preserved; later inputs'
/// catalogs are dropped except their AcroForm `/Fields` (merged into the
/// output `/AcroForm`, see the crate docs). Encrypted inputs must open
/// with an empty user password.
pub fn merge(inputs: &[PathBuf], out: &Path, bookmarks: bool) -> Result<MergeReport, EditError> {
    if inputs.is_empty() {
        return Err(EditError::NoInputs);
    }
    // Load everything before writing anything, so `out` may alias an input.
    let mut sources: Vec<Document> = Vec::with_capacity(inputs.len());
    let mut input_page_counts: Vec<usize> = Vec::with_capacity(inputs.len());
    for input in inputs {
        let doc = load(input)?;
        let count = doc.get_pages().len();
        if count == 0 {
            return Err(EditError::NoPages {
                path: input.clone(),
            });
        }
        input_page_counts.push(count);
        sources.push(doc);
    }

    let mut target = Document::with_version("1.7");
    if let Some(first) = sources.first() {
        target.version = first.version.clone();
    }
    let mut all_pages: Vec<ObjectId> = Vec::new();
    let mut first_pages: Vec<(String, ObjectId)> = Vec::with_capacity(inputs.len());
    let mut first_catalog: Option<Dictionary> = None;
    // Each input's AcroForm dictionary after reference remapping into the
    // target id space, in input order — merged into the output catalog
    // below so later inputs' fields do not stop being fields (D28).
    let mut acroforms: Vec<(PathBuf, Dictionary)> = Vec::new();

    for (index, source) in sources.iter_mut().enumerate() {
        // Materialise page attributes inherited from the source page tree
        // (`/Resources`, `/MediaBox`, `/CropBox`, `/Rotate`) onto each page
        // before copying: the merged tree is flat, so anything left only on
        // an ancestor would be lost when the page is re-parented below.
        let source_page_ids: Vec<ObjectId> = source.get_pages().values().copied().collect();
        for page_id in &source_page_ids {
            materialise_inherited_page_attrs(source, *page_id);
        }
        // Assign fresh ids for every source object, then remap references.
        let mut map: HashMap<ObjectId, ObjectId> = HashMap::with_capacity(source.objects.len());
        for old_id in source.objects.keys() {
            target.max_id += 1;
            map.insert(*old_id, (target.max_id, 0));
        }
        for (old_id, object) in &source.objects {
            let mut cloned = object.clone();
            remap_object(&mut cloned, &map, 0).map_err(|()| EditError::NestingTooDeep {
                path: inputs[index].clone(),
            })?;
            if let Some(new_id) = map.get(old_id) {
                target.objects.insert(*new_id, cloned);
            }
        }
        let mut source_pages: Vec<ObjectId> = Vec::new();
        for (_, page_id) in source.get_pages() {
            if let Some(new_id) = map.get(&page_id) {
                source_pages.push(*new_id);
            }
        }
        if let Some(first_page) = source_pages.first() {
            first_pages.push((bookmark_title(&inputs[index], index), *first_page));
        }
        all_pages.extend(source_pages);

        if let Some(acro) = source_acroform_dict(source, &target, &map) {
            acroforms.push((inputs[index].clone(), acro));
        }

        if index == 0 {
            if let Ok(root) = source.trailer.get(b"Root") {
                if let Ok(catalog_id) = root.as_reference() {
                    if let Ok(catalog_obj) = source.get_object(catalog_id) {
                        let mut cloned = catalog_obj.clone();
                        remap_object(&mut cloned, &map, 0).map_err(|()| {
                            EditError::NestingTooDeep {
                                path: inputs[index].clone(),
                            }
                        })?;
                        if let Object::Dictionary(dict) = cloned {
                            first_catalog = Some(dict);
                        }
                    }
                }
            }
        }
    }

    // Flat page tree with every copied page re-parented to it.
    let mut pages_node = Dictionary::new();
    pages_node.set("Type", Object::Name(b"Pages".to_vec()));
    pages_node.set(
        "Kids",
        Object::Array(all_pages.iter().map(|id| Object::Reference(*id)).collect()),
    );
    pages_node.set("Count", Object::Integer(all_pages.len() as i64));
    let pages_id = target.add_object(Object::Dictionary(pages_node));
    for page_id in &all_pages {
        if let Ok(Object::Dictionary(page)) = target.get_object_mut(*page_id) {
            page.set("Parent", Object::Reference(pages_id));
        }
    }

    let mut catalog = first_catalog.unwrap_or_else(|| {
        let mut dict = Dictionary::new();
        dict.set("Type", Object::Name(b"Catalog".to_vec()));
        dict
    });
    catalog.set("Pages", Object::Reference(pages_id));
    let _ = catalog.remove(b"Outlines");
    let catalog_id = target.add_object(Object::Dictionary(catalog));
    target.trailer.set("Root", Object::Reference(catalog_id));

    // Later inputs' catalogs are dropped above, so without this their
    // AcroForm fields would be pruned as unreachable even though the
    // field/widget objects were copied (D28).
    let mut warnings: Vec<String> = Vec::new();
    merge_acroforms(&mut target, catalog_id, &acroforms, &mut warnings);

    if bookmarks {
        for (title, page_id) in &first_pages {
            target.add_bookmark(
                Bookmark::new(title.clone(), [0.0, 0.0, 0.0], 0, *page_id),
                None,
            );
        }
        if let Some(outline_id) = target.build_outline() {
            if let Ok(Object::Dictionary(cat)) = target.get_object_mut(catalog_id) {
                cat.set("Outlines", Object::Reference(outline_id));
            }
        }
    }

    target.prune_objects();
    target.renumber_objects();
    save(&mut target, out)?;
    Ok(MergeReport {
        output: out.to_path_buf(),
        page_count: all_pages.len(),
        input_page_counts,
        bookmarks,
        warnings,
    })
}

/// One input's AcroForm dictionary, expressed in the *target* object-id
/// space after `merge`'s remapping: an indirect AcroForm is read back
/// from the copied target object, a direct catalog entry is cloned and
/// remapped. `None` when the input has no (resolvable) `/AcroForm`.
fn source_acroform_dict(
    source: &Document,
    target: &Document,
    map: &HashMap<ObjectId, ObjectId>,
) -> Option<Dictionary> {
    let catalog_id = source.trailer.get(b"Root").ok()?.as_reference().ok()?;
    let catalog = match source.get_object(catalog_id).ok()? {
        Object::Dictionary(dict) => dict.clone(),
        _ => return None,
    };
    match catalog.get(b"AcroForm").ok()? {
        Object::Reference(acro_id) => {
            let new_id = map.get(acro_id)?;
            match target.get_object(*new_id).ok()? {
                Object::Dictionary(dict) => Some(dict.clone()),
                _ => None,
            }
        }
        Object::Dictionary(dict) => {
            let mut cloned = Object::Dictionary(dict.clone());
            remap_object(&mut cloned, map, 0).ok()?;
            match cloned {
                Object::Dictionary(dict) => Some(dict),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Root `/T` name of a `/Fields` entry in the target document, decoded
/// as PDF text. `None` for entries without a readable name (kept
/// unconditionally — duplicate detection needs a name to compare).
fn field_root_name(target: &Document, field: &Object) -> Option<String> {
    let dict = match field {
        Object::Reference(id) => match target.get_object(*id).ok()? {
            Object::Dictionary(dict) => dict.clone(),
            _ => return None,
        },
        Object::Dictionary(dict) => dict.clone(),
        _ => return None,
    };
    match dict.get(b"T").ok()? {
        Object::String(bytes, _) => Some(decode_pdf_text(bytes)),
        _ => None,
    }
}

/// The `/Fields` entries of one AcroForm dictionary (direct array, or an
/// indirect array resolved through `target`).
fn acroform_fields(target: &Document, acro: &Dictionary) -> Vec<Object> {
    match acro.get(b"Fields") {
        Ok(Object::Array(items)) => items.clone(),
        Ok(Object::Reference(id)) => match target.get_object(*id) {
            Ok(Object::Array(items)) => items.clone(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// Set the root `/T` of a copied `/Fields` entry to `new_name` (N9):
/// indirect entries are mutated in the target document, direct
/// dictionary entries in the clone being merged. Returns the entry to
/// store in the merged `/Fields`.
fn rename_field_root(target: &mut Document, field: Object, new_name: &str) -> Object {
    match field {
        Object::Reference(id) => {
            if let Ok(Object::Dictionary(dict)) = target.get_object_mut(id) {
                dict.set("T", encode_pdf_text(new_name));
            }
            Object::Reference(id)
        }
        Object::Dictionary(mut dict) => {
            dict.set("T", encode_pdf_text(new_name));
            Object::Dictionary(dict)
        }
        other => other,
    }
}

/// Canonical byte key for an object graph in `doc`, with every
/// reference replaced by the canonical key of its target's content
/// (P3 /DR dedup): two objects copied from different inputs have
/// different object ids but identical content iff their keys match.
/// Dictionary entries are sorted by key; streams contribute their
/// dictionary and a DIGEST of their coded content (N8 — see
/// [`stream_content_digest`]); reference cycles contribute a marker
/// naming the ancestor distance (N12). Over-deep nesting (past
/// [`MAX_OBJECT_DEPTH`]) EXHAUSTS the walk (`None`) — two different
/// over-deep objects must never collapse to a shared marker and
/// compare equal (N7).
///
/// Scalar encodings are unambiguous and length-prefixed (N7): array
/// items end in `;` so `[1 23]` differs from `[12 3]`, names and
/// literal strings key on their raw bytes with an explicit length,
/// and dangling references key on their id (never equal to a
/// resolved object).
///
/// The walk is BUDGETED (see [`MAX_CANONICAL_KEY_VISITS`] /
/// [`MAX_CANONICAL_KEY_BYTES`]): every visit is charged, and every
/// stream's coded length is charged per ACTUAL visit (once per
/// distinct object when memoised) before its bytes are hashed, so a
/// doubling DAG of shared references cannot re-expand exponentially
/// or multiply hashing work without bound — expanded charges on
/// memo hits keep the per-key budget semantics of the unmemoised
/// walk. On exhaustion this returns `None`; the caller must then
/// treat the entries as not equal (conflict/rename path), never as
/// equal.
#[cfg(test)]
fn canonical_object_key(doc: &Document, obj: &Object) -> Option<Vec<u8>> {
    CanonicalKeyer::new(doc).key(obj)
}

/// One memoised entry: the canonical key of an object id plus the
/// EXPANDED visit count its subtree costs. Charging the expanded
/// count on a memo hit (rather than 1) preserves the per-key budget
/// semantics of the unmemoised walk — a level-19 doubling DAG still
/// exhausts the visit budget even though its computation now touches
/// each distinct object once (N5).
struct MemoizedKey {
    key: Vec<u8>,
    expanded_visits: usize,
    /// Expanded byte charge of the subtree (stream coded lengths
    /// counted once per actual visit, plus appended key bytes),
    /// charged against the per-key byte budget on a memo hit so the
    /// budget still bounds the EXPANDED content, not just the
    /// (digest-shrunk) key length (N8).
    expanded_bytes: usize,
}

/// Per-key budgets for one canonical walk: expanded visits and
/// expanded bytes remaining.
struct KeyBudget {
    visits_left: usize,
    bytes_left: usize,
}

/// Computes canonical keys for one document, memoising per object id
/// across every comparison of a merge (N5): many `/DR` keys pointing
/// at one shared (possibly DAG-shaped) font object walk that object
/// once per id, not once per colliding key. The per-key expanded
/// budget is unchanged; whole-merge actual work is additionally
/// capped by [`MAX_CANONICAL_TOTAL_VISITS`] /
/// [`MAX_CANONICAL_TOTAL_BYTES`], and memo growth by
/// [`MAX_CANONICAL_MEMO_KEY_BYTES`] / [`MAX_CANONICAL_MEMO_BYTES`].
/// A subtree whose computation met a reference cycle is never
/// memoised: its key depends on the active-reference set at the
/// entry point, so reusing it under a different entry point could
/// compare two different objects equal. A subtree that merely
/// EXHAUSTED a budget is never memoised either (N8): exhaustion can
/// depend on how much per-key budget earlier siblings already spent,
/// so memoising `None` ("never equal") would poison later
/// comparisons that reach the object with budget to spare.
struct CanonicalKeyer<'a> {
    doc: &'a Document,
    memo: HashMap<ObjectId, Option<MemoizedKey>>,
    memo_bytes: usize,
    shared_visits_left: usize,
    shared_bytes_left: usize,
    /// Verification budget (N5, 0.4.13): byte-for-byte re-verification
    /// of a digest match charges HERE, not the shared keying/copy
    /// budget above. `merge` mints fresh ids per input, so the
    /// verified-pair memo can never hit across inputs and every
    /// input paid twice (hash + verify) against one budget —
    /// halving dedup capacity for large fonts. With its own budget
    /// (same caps), verification no longer eats keying capacity and
    /// vice versa; each stays bounded by the same total caps.
    verify_visits_left: usize,
    verify_bytes_left: usize,
    /// Reference-id pairs already re-verified raw-equal during this
    /// merge (N8, 0.4.12): a digest match between two ids is verified
    /// ONCE; later comparisons of the same pair answer from this set
    /// instead of re-charging stream bytes per comparison (which
    /// halved dedup capacity for large fonts). Both orders stored.
    verified_pairs: HashSet<(ObjectId, ObjectId)>,
}

impl<'a> CanonicalKeyer<'a> {
    fn new(doc: &'a Document) -> Self {
        CanonicalKeyer {
            doc,
            memo: HashMap::new(),
            memo_bytes: 0,
            shared_visits_left: MAX_CANONICAL_TOTAL_VISITS,
            shared_bytes_left: MAX_CANONICAL_TOTAL_BYTES,
            verify_visits_left: MAX_CANONICAL_TOTAL_VISITS,
            verify_bytes_left: MAX_CANONICAL_TOTAL_BYTES,
            verified_pairs: HashSet::new(),
        }
    }

    /// Canonical key of `obj`, or `None` on budget exhaustion (the
    /// caller treats that as not-equal). A direct memo hit on a root
    /// reference costs one shared visit plus the key bytes.
    fn key(&mut self, obj: &Object) -> Option<Vec<u8>> {
        if let Object::Reference(id) = obj {
            // N9 (0.4.12): read the memoised key LENGTH first and
            // charge it BEFORE cloning — after the shared budget is
            // spent, a memo hit must refuse without copying a
            // multi-MiB key per comparison.
            let hit_len = match self.memo.get(id) {
                Some(Some(memoized)) => Some(memoized.key.len()),
                Some(None) => return None,
                None => None,
            };
            if let Some(len) = hit_len {
                if !self.charge_shared(1, len) {
                    return None;
                }
                #[cfg(test)]
                bump_memo_key_clone();
                return match self.memo.get(id) {
                    Some(Some(memoized)) => Some(memoized.key.clone()),
                    _ => None,
                };
            }
        }
        let mut out = Vec::new();
        let mut budget = KeyBudget {
            visits_left: MAX_CANONICAL_KEY_VISITS,
            bytes_left: MAX_CANONICAL_KEY_BYTES,
        };
        let mut cycle_count = 0usize;
        self.write_key(
            obj,
            &mut out,
            &mut Vec::new(),
            0,
            &mut budget,
            &mut cycle_count,
        )
        .map(|_| out)
    }

    /// Whether two objects have identical canonical content. Budget
    /// exhaustion on either side is NOT equality. A key match is
    /// necessary but not sufficient (N10): stream bytes key by
    /// digest, and the digest is collision-cheap for crafted input,
    /// so a matching pair of keys is re-verified pairwise with
    /// stream contents compared byte for byte before equality is
    /// reported — two different font programs can never dedup-drop
    /// each other through a digest collision.
    fn equal(&mut self, a: &Object, b: &Object) -> bool {
        // N8 (0.4.12): a reference pair already verified raw-equal
        // during this merge answers immediately — re-keying and
        // re-verifying it would re-charge every stream byte per
        // comparison and halve dedup capacity for large fonts.
        let ref_pair = match (a, b) {
            (Object::Reference(ia), Object::Reference(ib)) => Some((*ia, *ib)),
            _ => None,
        };
        if let Some(pair) = ref_pair {
            if self.verified_pairs.contains(&pair) {
                return true;
            }
        }
        let matched = match (self.key(a), self.key(b)) {
            (Some(key_a), Some(key_b)) => key_a == key_b && self.verify_equal_objects(a, b),
            _ => false,
        };
        if matched {
            if let Some((ia, ib)) = ref_pair {
                self.verified_pairs.insert((ia, ib));
                self.verified_pairs.insert((ib, ia));
            }
        }
        matched
    }

    /// Pairwise raw re-verification of two objects whose canonical
    /// keys matched (N10): walks both sides in lockstep — references
    /// resolved, dictionary keys matched, stream dictionaries walked
    /// and stream CONTENTS compared byte for byte. Mirrors the
    /// canonical key's semantics everywhere except streams, where
    /// it is exact where the key only digests. Reference pairs are
    /// visited once (a repeated pair is the same coinductive cycle
    /// again), depth is capped like the key walk, and every visit
    /// and every compared stream byte charges the verification
    /// budget (N5, 0.4.13 — its own caps, separate from keying), so
    /// verification is bounded by the same totals without halving
    /// keying capacity. Any budget exhaustion or shape mismatch
    /// answers "not equal" — the caller keeps both entries (rename
    /// path), never drops one on an unverified match. On SUCCESS
    /// every reference pair visited (top-level and NESTED pairs)
    /// is recorded in the verified-pair memo (N5): a later
    /// comparison reaching the same nested pair — the 20,000-names-
    /// sharing-one-stream shape — answers from the memo instead of
    /// re-charging the shared stream bytes per name. Pairs are
    /// recorded ONLY on whole-walk success, so a coinductive cycle
    /// assumption discharged by a later failure is never memoised.
    fn verify_equal_objects(&mut self, a: &Object, b: &Object) -> bool {
        #[cfg(test)]
        if verify_force_mismatch() {
            return false;
        }
        let mut visited: HashSet<(ObjectId, ObjectId)> = HashSet::new();
        let mut visits_left = MAX_CANONICAL_KEY_VISITS;
        let verified = self.verify_pair(a, b, &mut visited, &mut visits_left, 0);
        if verified {
            for pair in &visited {
                self.verified_pairs.insert(*pair);
                self.verified_pairs.insert((pair.1, pair.0));
            }
        }
        verified
    }

    fn verify_pair(
        &mut self,
        a: &Object,
        b: &Object,
        visited: &mut HashSet<(ObjectId, ObjectId)>,
        visits_left: &mut usize,
        depth: usize,
    ) -> bool {
        if depth > MAX_OBJECT_DEPTH || *visits_left == 0 {
            return false;
        }
        *visits_left -= 1;
        if !self.charge_verify(1, 0) {
            return false;
        }
        match (a, b) {
            (Object::Reference(ia), Object::Reference(ib)) => {
                if ia == ib {
                    return true;
                }
                // N5 (0.4.13): a nested pair verified by an earlier
                // top-level comparison answers from the memo — no
                // descent, no stream-byte re-charge per name.
                if self.verified_pairs.contains(&(*ia, *ib)) {
                    return true;
                }
                if !visited.insert((*ia, *ib)) {
                    return true;
                }
                // N8 (0.4.12): borrow the resolved objects (the doc
                // reference is `&'a`, so the borrows survive the
                // recursive `&mut self` calls) instead of cloning
                // whole streams — cloning charged nothing while
                // copying every compared byte a second time.
                let doc: &'a Document = self.doc;
                match (doc.get_object(*ia), doc.get_object(*ib)) {
                    (Ok(resolved_a), Ok(resolved_b)) => {
                        self.verify_pair(resolved_a, resolved_b, visited, visits_left, depth + 1)
                    }
                    _ => false,
                }
            }
            (Object::Reference(ia), _) => {
                let doc: &'a Document = self.doc;
                match doc.get_object(*ia) {
                    Ok(resolved_a) => {
                        self.verify_pair(resolved_a, b, visited, visits_left, depth + 1)
                    }
                    Err(_) => false,
                }
            }
            (_, Object::Reference(ib)) => {
                let doc: &'a Document = self.doc;
                match doc.get_object(*ib) {
                    Ok(resolved_b) => {
                        self.verify_pair(a, resolved_b, visited, visits_left, depth + 1)
                    }
                    Err(_) => false,
                }
            }
            (Object::Dictionary(da), Object::Dictionary(db)) => {
                self.verify_dicts(da, db, visited, visits_left, depth)
            }
            (Object::Stream(stream_a), Object::Stream(stream_b)) => {
                // Borrowed dicts (no `Dictionary` clones): the dict
                // walk charges its own visits below.
                let dicts_equal = self.verify_dicts(
                    &stream_a.dict,
                    &stream_b.dict,
                    visited,
                    visits_left,
                    depth + 1,
                );
                dicts_equal
                    && stream_a.content.len() == stream_b.content.len()
                    && self.charge_verify(0, stream_a.content.len())
                    && stream_a.content == stream_b.content
            }
            (Object::Array(items_a), Object::Array(items_b)) => {
                items_a.len() == items_b.len()
                    && items_a.iter().zip(items_b.iter()).all(|(item_a, item_b)| {
                        self.verify_pair(item_a, item_b, visited, visits_left, depth + 1)
                    })
            }
            (Object::Null, Object::Null) => true,
            (Object::Boolean(value_a), Object::Boolean(value_b)) => value_a == value_b,
            (Object::Integer(value_a), Object::Integer(value_b)) => value_a == value_b,
            (Object::Real(value_a), Object::Real(value_b)) => {
                value_a.to_bits() == value_b.to_bits()
            }
            (Object::Name(name_a), Object::Name(name_b)) => name_a == name_b,
            (Object::String(bytes_a, _), Object::String(bytes_b, _)) => bytes_a == bytes_b,
            _ => false,
        }
    }

    /// Lockstep dictionary comparison for [`Self::verify_pair`] —
    /// extracted so stream dictionaries compare borrowed, without
    /// cloning either side (N8).
    fn verify_dicts(
        &mut self,
        da: &Dictionary,
        db: &Dictionary,
        visited: &mut HashSet<(ObjectId, ObjectId)>,
        visits_left: &mut usize,
        depth: usize,
    ) -> bool {
        da.iter().count() == db.iter().count()
            && da
                .iter()
                .all(|(key, value_a)| match db.get(key.as_slice()) {
                    Ok(value_b) => {
                        self.verify_pair(value_a, value_b, visited, visits_left, depth + 1)
                    }
                    Err(_) => false,
                })
    }

    fn charge_shared(&mut self, visits: usize, bytes: usize) -> bool {
        if visits > self.shared_visits_left || bytes > self.shared_bytes_left {
            return false;
        }
        self.shared_visits_left -= visits;
        self.shared_bytes_left -= bytes;
        true
    }

    /// Charge the verification-only budget (N5, 0.4.13), with the
    /// same total caps as keying but a separate allowance so the
    /// hash-plus-verify double charge cannot halve dedup capacity.
    fn charge_verify(&mut self, visits: usize, bytes: usize) -> bool {
        if visits > self.verify_visits_left || bytes > self.verify_bytes_left {
            return false;
        }
        self.verify_visits_left -= visits;
        self.verify_bytes_left -= bytes;
        true
    }

    /// Append ORIGINAL key bytes to `out`, charging the per-key
    /// EXPANDED byte budget and the whole-merge byte budget (N8).
    fn push_charged(&mut self, out: &mut Vec<u8>, bytes: &[u8], budget: &mut KeyBudget) -> bool {
        if bytes.len() > budget.bytes_left
            || bytes.len() > MAX_CANONICAL_KEY_BYTES.saturating_sub(out.len())
        {
            return false;
        }
        if !self.charge_shared(0, bytes.len()) {
            return false;
        }
        budget.bytes_left -= bytes.len();
        out.extend_from_slice(bytes);
        true
    }

    /// Append an ALREADY-ACCOUNTED key fragment (a memoised key or a
    /// freshly computed subtree key) to `out` (N8): its bytes were
    /// charged when first computed (or, for a memo hit, charged to
    /// the shared budget by the caller at the hit site — N9 — before
    /// this copy), so copying it into a parent key must not re-charge
    /// per nesting level within one key. Only the actual key-size cap
    /// still applies here. The fresh-subtree copy keeps its original
    /// computation charge (the copy is bounded by it); a memo-hit
    /// copy is NEW work per comparison and is charged at the hit.
    fn push_copy(&self, out: &mut Vec<u8>, bytes: &[u8]) -> bool {
        if bytes.len() > MAX_CANONICAL_KEY_BYTES.saturating_sub(out.len()) {
            return false;
        }
        out.extend_from_slice(bytes);
        true
    }

    /// Append the canonical key of `obj` to `out`; on success returns
    /// the expanded visit count of this subtree (memo hits report
    /// their stored expanded count, so budget accounting matches the
    /// unmemoised walk). `None` aborts the whole walk.
    #[allow(clippy::too_many_arguments)]
    fn write_key(
        &mut self,
        obj: &Object,
        out: &mut Vec<u8>,
        active: &mut Vec<ObjectId>,
        depth: usize,
        budget: &mut KeyBudget,
        cycle_count: &mut usize,
    ) -> Option<usize> {
        #[cfg(test)]
        bump_canonical_walk_visit();
        if budget.visits_left == 0 || depth > MAX_OBJECT_DEPTH {
            return None;
        }
        if !self.charge_shared(1, 0) {
            return None;
        }
        budget.visits_left -= 1;
        match obj {
            Object::Reference(id) => {
                // N9 (0.4.12): copy only the memoised scalars (and the
                // key LENGTH) out first; charge the shared budget
                // BEFORE cloning the key bytes, so an exhausted
                // budget refuses without copying.
                let hit = match self.memo.get(id) {
                    Some(Some(memoized)) => Some((
                        memoized.expanded_visits,
                        memoized.expanded_bytes,
                        memoized.key.len(),
                    )),
                    Some(None) => return None,
                    None => None,
                };
                if let Some((expanded, expanded_bytes, key_len)) = hit {
                    if expanded > budget.visits_left || expanded_bytes > budget.bytes_left {
                        return None;
                    }
                    // The memo-hit key CLONE is new work on every
                    // comparison — charge its length to the shared
                    // whole-merge byte budget (the per-key budget is
                    // already charged via `expanded_bytes` above).
                    if !self.charge_shared(0, key_len) {
                        return None;
                    }
                    #[cfg(test)]
                    bump_memo_key_clone();
                    let memo_key = match self.memo.get(id) {
                        Some(Some(memoized)) => memoized.key.clone(),
                        _ => return None,
                    };
                    budget.visits_left -= expanded;
                    budget.bytes_left -= expanded_bytes;
                    if !self.push_copy(out, &memo_key) {
                        return None;
                    }
                    return Some(expanded);
                }
                // N12: `active` is the ancestor stack; a back-reference
                // marker names its DISTANCE from the current frame
                // (1 = the immediately enclosing object, 2 = its
                // parent, ...), so cycle-to-self and
                // cycle-to-grandparent shapes key differently.
                if let Some(pos) = active.iter().position(|ancestor| ancestor == id) {
                    *cycle_count += 1;
                    let distance = active.len() - pos;
                    let marker = format!("<cycle:{distance}>");
                    return self
                        .push_charged(out, marker.as_bytes(), budget)
                        .then_some(1);
                }
                active.push(*id);
                let cycles_before = *cycle_count;
                // N8 (0.4.12): borrow the resolved object (`&'a`
                // doc) instead of cloning it — a fresh stream visit
                // no longer copies its content just to hash it.
                let doc_ref: &'a Document = self.doc;
                match doc_ref.get_object(*id) {
                    Ok(inner) => {
                        let mut tmp = Vec::new();
                        let bytes_before = budget.bytes_left;
                        let grown =
                            self.write_key(inner, &mut tmp, active, depth + 1, budget, cycle_count);
                        if let Some(pos) = active.iter().position(|ancestor| ancestor == id) {
                            active.remove(pos);
                        }
                        // A cycle met anywhere in this subtree makes
                        // its key entry-point-dependent: never
                        // memoise it (see the type docs). Compare
                        // COUNTS, not a bool: an earlier sibling may
                        // already have tripped a cycle, and a bool
                        // `saw && !before` would then miss this
                        // subtree's own cycle and memoise the
                        // poisoned, entry-point-dependent key.
                        let tainted = *cycle_count != cycles_before;
                        match grown {
                            Some(inner_expanded) => {
                                let expanded = 1 + inner_expanded;
                                // Expanded bytes charged while
                                // computing this subtree (snapshot
                                // diff): stored so a later memo hit
                                // charges the per-key byte budget
                                // for the EXPANDED content (stream
                                // coded lengths included), not just
                                // the digest-shrunk key length (N8).
                                let expanded_bytes = bytes_before - budget.bytes_left;
                                if !tainted
                                    && tmp.len() <= MAX_CANONICAL_MEMO_KEY_BYTES
                                    && self.memo_bytes + tmp.len() <= MAX_CANONICAL_MEMO_BYTES
                                {
                                    self.memo_bytes += tmp.len();
                                    self.memo.insert(
                                        *id,
                                        Some(MemoizedKey {
                                            key: tmp.clone(),
                                            expanded_visits: expanded,
                                            expanded_bytes,
                                        }),
                                    );
                                }
                                if self.push_copy(out, &tmp) {
                                    Some(expanded)
                                } else {
                                    None
                                }
                            }
                            // N8: exhaustion is entry-point-dependent
                            // (earlier siblings may have spent the
                            // per-key budget) — never memoise it as
                            // "never equal"; a later comparison that
                            // reaches this object with budget to
                            // spare must still be able to dedup.
                            None => None,
                        }
                    }
                    Err(_) => {
                        if let Some(pos) = active.iter().position(|ancestor| ancestor == id) {
                            active.remove(pos);
                        }
                        let marker = format!("dangling{}.{};", id.0, id.1);
                        self.push_charged(out, marker.as_bytes(), budget)
                            .then_some(1)
                    }
                }
            }
            Object::Dictionary(dict) => {
                let mut entries: Vec<(&Vec<u8>, &Object)> = dict.iter().collect();
                entries.sort_by(|a, b| a.0.cmp(b.0));
                let mut expanded = 1usize;
                if !self.push_charged(out, b"<<", budget) {
                    return None;
                }
                for (key, value) in entries {
                    let header = format!("{}:", key.len());
                    if !self.push_charged(out, header.as_bytes(), budget)
                        || !self.push_charged(out, key, budget)
                    {
                        return None;
                    }
                    expanded +=
                        self.write_key(value, out, active, depth + 1, budget, cycle_count)?;
                }
                if !self.push_charged(out, b">>", budget) {
                    return None;
                }
                Some(expanded)
            }
            Object::Stream(stream) => {
                let mut expanded = 1usize;
                expanded += self.write_key(
                    &Object::Dictionary(stream.dict.clone()),
                    out,
                    active,
                    depth + 1,
                    budget,
                    cycle_count,
                )?;
                // Charge the coded length BEFORE hashing (N8): the
                // charge lands once per ACTUAL visit — reach through
                // a memoised reference hashes the distinct object
                // once per merge, not once per referencing key — and
                // the key carries only the 16-byte digest, so a
                // DAG-shared large stream visited repeatedly still
                // counts its EXPANDED bytes against the per-key
                // budget (via this charge on fresh visits and the
                // stored expanded charge on memo hits).
                if stream.content.len() > budget.bytes_left
                    || !self.charge_shared(0, stream.content.len())
                {
                    return None;
                }
                budget.bytes_left -= stream.content.len();
                let digest = stream_content_digest(&stream.content);
                let header = format!("stream{}:", stream.content.len());
                if !self.push_charged(out, header.as_bytes(), budget)
                    || !self.push_charged(out, &digest, budget)
                    || !self.push_charged(out, b";", budget)
                {
                    return None;
                }
                Some(expanded)
            }
            Object::Array(items) => {
                let mut expanded = 1usize;
                let header = format!("a{}:", items.len());
                if !self.push_charged(out, header.as_bytes(), budget) {
                    return None;
                }
                for item in items {
                    expanded +=
                        self.write_key(item, out, active, depth + 1, budget, cycle_count)?;
                }
                if !self.push_charged(out, b"];", budget) {
                    return None;
                }
                Some(expanded)
            }
            Object::Null => self.push_charged(out, b"N;", budget).then_some(1),
            Object::Boolean(value) => self
                .push_charged(out, format!("B{};", u8::from(*value)).as_bytes(), budget)
                .then_some(1),
            Object::Integer(value) => self
                .push_charged(out, format!("I{value};").as_bytes(), budget)
                .then_some(1),
            Object::Real(value) => self
                .push_charged(
                    out,
                    format!("F{:016x};", value.to_bits()).as_bytes(),
                    budget,
                )
                .then_some(1),
            Object::Name(name) => {
                let header = format!("n{}:", name.len());
                (self.push_charged(out, header.as_bytes(), budget)
                    && self.push_charged(out, name, budget)
                    && self.push_charged(out, b";", budget))
                .then_some(1)
            }
            Object::String(bytes, _) => {
                let header = format!("s{}:", bytes.len());
                (self.push_charged(out, header.as_bytes(), budget)
                    && self.push_charged(out, bytes, budget)
                    && self.push_charged(out, b";", budget))
                .then_some(1)
            }
        }
    }
}

/// Whether two `/DR` entries have identical canonical content.
/// Budget exhaustion on either side is NOT equality: the entries
/// fall through to the conflict (rename) path so neither resource
/// is dropped, at the cost of one duplicate entry.
#[cfg(test)]
fn canonical_objects_equal(doc: &Document, a: &Object, b: &Object) -> bool {
    CanonicalKeyer::new(doc).equal(a, b)
}

/// Union one input's `/DR` dictionary into the accumulated merge (N9):
/// entries absent so far are taken whole; when both sides hold a
/// dictionary for a category (`/Font`, `/Encoding`, ...), the
/// sub-dictionaries are unioned. A later entry whose key already
/// exists with a different value is NOT dropped (N14): it is kept
/// under a fresh `key_2`-style name so both fonts/resources survive
/// (appearance `/DA` font references are not rewritten — a
/// pre-existing merge limitation — but no entry is silently lost).
fn merge_dr_dict(
    target: &Document,
    entry: &mut Dictionary,
    dr_dict: &Dictionary,
    keyer: &mut CanonicalKeyer<'_>,
) {
    for (dr_key, dr_value) in dr_dict.iter() {
        match entry.get(dr_key.as_slice()).cloned() {
            Err(_) => {
                entry.set(dr_key.clone(), dr_value.clone());
            }
            Ok(existing) => {
                let (Some(existing_dict), Some(new_dict)) = (
                    resolve_dict(target, &existing),
                    resolve_dict(target, dr_value),
                ) else {
                    continue;
                };
                let mut union = existing_dict;
                let taken: HashSet<Vec<u8>> = union.iter().map(|(k, _)| k.clone()).collect();
                let mut assigned: HashSet<Vec<u8>> = HashSet::new();
                for (sub_key, sub_value) in new_dict.iter() {
                    match union.get(sub_key.as_slice()).cloned() {
                        Err(_) => {
                            union.set(sub_key.clone(), sub_value.clone());
                            assigned.insert(sub_key.clone());
                        }
                        Ok(current) if &current == sub_value => {
                            // Identical entry already present.
                        }
                        Ok(current) if keyer.equal(&current, sub_value) => {
                            // Identical CONTENT under a different
                            // renumbered reference (P3): reuse the
                            // existing key instead of duplicating the
                            // entry as `key_2`, `key_3`, ...
                        }
                        Ok(_) => {
                            // Conflicting with the base key: compare
                            // against the WHOLE renamed family
                            // (`key_2`, `key_3`, ... placed by earlier
                            // inputs) before minting a fresh name
                            // (N7) — a third input whose entry matches
                            // the second input's renamed copy must
                            // reuse that copy, not duplicate it. The
                            // suffix strictly increases and candidate
                            // names are distinct, so the loop ends at
                            // the first absent candidate.
                            let base = String::from_utf8_lossy(sub_key).into_owned();
                            let mut suffix = 2usize;
                            loop {
                                let candidate = format!("{base}_{suffix}").into_bytes();
                                match union.get(candidate.as_slice()).cloned() {
                                    Err(_)
                                        if !taken.contains(&candidate)
                                            && !assigned.contains(&candidate) =>
                                    {
                                        assigned.insert(candidate.clone());
                                        union.set(candidate, sub_value.clone());
                                        break;
                                    }
                                    Ok(current)
                                        if &current == sub_value
                                            || keyer.equal(&current, sub_value) =>
                                    {
                                        break;
                                    }
                                    _ => {
                                        suffix += 1;
                                    }
                                }
                            }
                        }
                    }
                }
                entry.set(dr_key.clone(), Object::Dictionary(union));
            }
        }
    }
}

/// Merge every input's AcroForm into the output catalog (D28, N9):
/// `/Fields` entries are concatenated in input order, other keys keep the
/// first input's value, and `/DR` default resources are merged one level
/// deeper (the `/Font`, `/Encoding`, ... sub-dictionaries are unioned;
/// a later entry whose key already exists with a different value is
/// kept under a fresh `key_2`-style name instead of being dropped —
/// see [`merge_dr_dict`] — while an identical entry is kept once).
/// `/XFA` and `/SigFlags` are dropped: they
/// describe the original documents' hybrid/signature setup, not the
/// merged one, so adopting a later input's would misdescribe every
/// other input's fields. A later field whose root name duplicates an
/// earlier field's is *renamed* (`name`, `name_2`, ...) with an entry in
/// `warnings` rather than dropped — merging two filled copies of one
/// form, or two forms sharing `topmostSubform[0]`, keeps both field sets
/// fillable under distinct qualified names. When no input carried an
/// AcroForm the catalog is left untouched.
fn merge_acroforms(
    target: &mut Document,
    catalog_id: ObjectId,
    acroforms: &[(PathBuf, Dictionary)],
    warnings: &mut Vec<String>,
) {
    if acroforms.is_empty() {
        return;
    }
    let mut merged_fields: Vec<Object> = Vec::new();
    // Names committed by EARLIER inputs only (N14): duplicate roots
    // within one input are a supported shape (e.g. two radio fields
    // both named `choice`) and must keep their shared name so the
    // group still fills together. A later input colliding with an
    // earlier input gets ONE new name per (input, root); repeats of
    // that root within the same later input reuse the assigned name.
    let mut earlier_names: HashSet<String> = HashSet::new();
    for (src_path, acro) in acroforms {
        let fields = acroform_fields(target, acro);
        // Every root name this input itself carries, so a generated
        // rename never collides with a sibling root of the same input.
        let input_names: HashSet<String> = fields
            .iter()
            .filter_map(|f| field_root_name(target, f))
            .collect();
        let mut assigned: HashMap<String, String> = HashMap::new();
        for field in fields {
            match field_root_name(target, &field) {
                Some(name) => {
                    if let Some(new_name) = assigned.get(&name).cloned() {
                        if new_name == name {
                            merged_fields.push(field);
                        } else {
                            merged_fields.push(rename_field_root(target, field, &new_name));
                        }
                    } else if earlier_names.contains(&name) {
                        let mut suffix = 2usize;
                        let new_name = loop {
                            let candidate = format!("{name}_{suffix}");
                            if !earlier_names.contains(&candidate)
                                && !input_names.contains(&candidate)
                                && !assigned.values().any(|v| v == &candidate)
                            {
                                break candidate;
                            }
                            suffix += 1;
                        };
                        warnings.push(format!(
                            "duplicate form field '{name}' from {} renamed to \
                             '{new_name}' so both fields stay fillable",
                            src_path.display()
                        ));
                        assigned.insert(name, new_name.clone());
                        merged_fields.push(rename_field_root(target, field, &new_name));
                    } else {
                        assigned.insert(name.clone(), name);
                        merged_fields.push(field);
                    }
                }
                None => merged_fields.push(field),
            }
        }
        earlier_names.extend(assigned.into_values());
    }

    let mut merged = Dictionary::new();
    let mut merged_dr: Option<Dictionary> = None;
    // One canonical keyer for the whole merge (N5): per-object keys
    // are memoised across every `/DR` comparison of every input.
    let mut dr_keyer = CanonicalKeyer::new(target);
    for (_, acro) in acroforms {
        for (key, value) in acro.iter() {
            if key.as_slice() == b"Fields"
                || key.as_slice() == b"XFA"
                || key.as_slice() == b"SigFlags"
            {
                continue;
            }
            if key.as_slice() == b"DR" {
                if let Some(dr_dict) = resolve_dict(target, value) {
                    let entry = merged_dr.get_or_insert_with(Dictionary::new);
                    merge_dr_dict(target, entry, &dr_dict, &mut dr_keyer);
                }
                continue;
            }
            if merged.get(key.as_slice()).is_err() {
                merged.set(key.clone(), value.clone());
            }
        }
    }
    if let Some(dr) = merged_dr {
        merged.set("DR", Object::Dictionary(dr));
    }
    merged.set("Fields", Object::Array(merged_fields));

    // Install: reuse the first input's indirect AcroForm object when the
    // catalog already references one, else add a fresh object.
    let existing_ref = match target.get_object(catalog_id) {
        Ok(Object::Dictionary(catalog)) => catalog
            .get(b"AcroForm")
            .ok()
            .and_then(|o| o.as_reference().ok()),
        _ => None,
    };
    match existing_ref.filter(|id| target.get_object(*id).is_ok()) {
        Some(acro_id) => {
            if let Ok(obj) = target.get_object_mut(acro_id) {
                *obj = Object::Dictionary(merged);
            }
        }
        None => {
            let acro_id = target.add_object(Object::Dictionary(merged));
            if let Ok(Object::Dictionary(catalog)) = target.get_object_mut(catalog_id) {
                catalog.set("AcroForm", Object::Reference(acro_id));
            }
        }
    }
}

/// Remove `/Outlines` from the catalog (destinations may dangle after pages
/// are deleted).
fn strip_outlines(doc: &mut Document) {
    let catalog_id = doc.trailer.get(b"Root").and_then(Object::as_reference).ok();
    if let Some(catalog_id) = catalog_id {
        if let Ok(Object::Dictionary(catalog)) = doc.get_object_mut(catalog_id) {
            let _ = catalog.remove(b"Outlines");
            let _ = catalog.remove(b"Names");
        }
    }
}

/// Whether `obj` contains (at any depth) a reference to a removed object.
fn object_references_any(obj: &Object, removed: &HashSet<ObjectId>, depth: usize) -> bool {
    if depth > MAX_OBJECT_DEPTH {
        return true;
    }
    match obj {
        Object::Reference(id) => removed.contains(id),
        Object::Array(items) => items
            .iter()
            .any(|item| object_references_any(item, removed, depth + 1)),
        Object::Dictionary(dict) => dict
            .iter()
            .any(|(_, value)| object_references_any(value, removed, depth + 1)),
        Object::Stream(stream) => stream
            .dict
            .iter()
            .any(|(_, value)| object_references_any(value, removed, depth + 1)),
        _ => false,
    }
}

/// Clone `obj` with every reference to an object in `removed` scrubbed out:
/// dictionary entries pointing at a removed object (and destination entries
/// `/Dest`/`/D` that mention one anywhere) are dropped, removed references
/// are filtered out of arrays, and a bare removed reference yields `None`.
/// Depth-bounded so hostile nesting cannot overflow the stack.
fn scrub_removed_refs(obj: &Object, removed: &HashSet<ObjectId>, depth: usize) -> Option<Object> {
    if depth > MAX_OBJECT_DEPTH {
        return None;
    }
    match obj {
        Object::Reference(id) => {
            if removed.contains(id) {
                None
            } else {
                Some(obj.clone())
            }
        }
        Object::Array(items) => Some(Object::Array(
            items
                .iter()
                .filter_map(|item| scrub_removed_refs(item, removed, depth + 1))
                .collect(),
        )),
        Object::Dictionary(dict) => {
            Some(Object::Dictionary(scrub_dictionary(dict, removed, depth)?))
        }
        Object::Stream(stream) => Some(Object::Stream(lopdf::Stream::new(
            scrub_dictionary(&stream.dict, removed, depth)?,
            stream.content.clone(),
        ))),
        _ => Some(obj.clone()),
    }
}

fn scrub_dictionary(
    dict: &Dictionary,
    removed: &HashSet<ObjectId>,
    depth: usize,
) -> Option<Dictionary> {
    if depth > MAX_OBJECT_DEPTH {
        return None;
    }
    let mut out = Dictionary::new();
    for (key, value) in dict.iter() {
        // A destination mentioning a removed page is invalid as a whole;
        // dropping the filtered array would leave e.g. `[/Fit]` behind.
        if (key.as_slice() == b"Dest" || key.as_slice() == b"D")
            && object_references_any(value, removed, 0)
        {
            continue;
        }
        if let Some(scrubbed) = scrub_removed_refs(value, removed, depth + 1) {
            out.set(key.clone(), scrubbed);
        }
    }
    Some(out)
}

/// Resolve an object that should be an array of references (inline or
/// indirect) into the referenced ids; anything else yields an empty vec.
fn resolved_ref_array(doc: &Document, obj: &Object) -> Vec<ObjectId> {
    let items = match obj {
        Object::Array(items) => items.clone(),
        Object::Reference(id) => match doc.get_object(*id).cloned() {
            Ok(Object::Array(items)) => items,
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    items
        .iter()
        .filter_map(|item| item.as_reference().ok())
        .collect()
}

/// Whether a form-field subtree still has a surviving widget (or a
/// widget-less terminal field) after `removed` objects are scrubbed.
/// Fields whose widget kids were ALL removed are collected into
/// `drop_fields` (runs bottom-up, so a parent whose every subfield was
/// dropped is dropped too); a multi-widget field with any surviving
/// widget kid is kept, and the scrub then drops only its removed kids.
/// Depth-bounded and cycle-safe (a revisit conservatively keeps).
#[allow(clippy::too_many_arguments)]
fn field_subtree_survives(
    doc: &Document,
    field_id: ObjectId,
    removed: &HashSet<ObjectId>,
    visited: &mut HashSet<ObjectId>,
    drop_fields: &mut HashSet<ObjectId>,
    depth: usize,
) -> bool {
    if depth > MAX_OBJECT_DEPTH || !visited.insert(field_id) {
        return true;
    }
    let Ok(dict) = doc.get_dictionary(field_id) else {
        return true;
    };
    let kids = match dict.get(b"Kids") {
        Ok(kids_obj) => resolved_ref_array(doc, kids_obj),
        Err(_) => Vec::new(),
    };
    if kids.is_empty() {
        // No (resolvable) kids: a merged widget field on a removed page
        // does not survive; a widget-less field is kept as-is.
        return !removed.contains(&field_id);
    }
    let mut survives = false;
    for kid in &kids {
        let is_widget = doc
            .get_dictionary(*kid)
            .ok()
            .and_then(|kid_dict| kid_dict.get(b"Subtype").ok())
            .map(|subtype| matches!(subtype, Object::Name(name) if name == b"Widget"))
            .unwrap_or(false);
        if is_widget {
            if !removed.contains(kid) {
                survives = true;
            }
        } else if field_subtree_survives(doc, *kid, removed, visited, drop_fields, depth + 1) {
            survives = true;
        }
    }
    if !survives {
        drop_fields.insert(field_id);
    }
    survives
}

/// Referenced ids in a page's `/Annots` array (inline or indirect).
fn page_annot_refs(doc: &Document, page_id: ObjectId) -> Vec<ObjectId> {
    match doc
        .get_dictionary(page_id)
        .and_then(|dict| dict.get(b"Annots"))
    {
        Ok(annots) => resolved_ref_array(doc, annots),
        Err(_) => Vec::new(),
    }
}

/// After rebuilding the kept page tree in [`split`], make sure nothing in
/// the document can still reach a removed page: drop catalog entries that
/// may point at removed pages (`/StructTreeRoot`, `/OpenAction`, `/Dests`,
/// plus the outline/`/Names` handling of [`strip_outlines`]), scrub every
/// remaining reference to a removed page (including AcroForm fields and
/// widget annotations anchored to a removed page, which are removed
/// wholesale so their appearance streams are pruned too), and drop an
/// `/AcroForm` left with no fields. The caller prunes unreachable objects,
/// which then removes the removed pages (and, when unreachable, their
/// content streams).
fn strip_split_leftovers(doc: &mut Document, removed_pages: &HashSet<ObjectId>) {
    strip_outlines(doc);
    if removed_pages.is_empty() {
        return;
    }
    // Fields/widgets anchored to a removed page are removed as objects,
    // not just unlinked: filtering them out of `/Fields`, `/Kids` and
    // `/Annots` arrays makes them (and their appearance streams)
    // unreachable for the caller's prune. The primary anchor is the
    // page's `/Annots` list — widget annotations do not always carry
    // `/P` — minus anything a KEPT page lists in its `/Annots` (a stale
    // `/P` on a kept page's widget must not delete it). `/P` pointing at
    // a removed page is only a fallback for objects no kept page lists.
    let kept_annots: HashSet<ObjectId> = doc
        .get_pages()
        .values()
        .copied()
        .filter(|id| !removed_pages.contains(id))
        .flat_map(|page_id| page_annot_refs(doc, page_id))
        .collect();
    let mut removed: HashSet<ObjectId> = removed_pages.clone();
    for page_id in removed_pages {
        for annot_id in page_annot_refs(doc, *page_id) {
            if !kept_annots.contains(&annot_id) {
                removed.insert(annot_id);
            }
        }
    }
    for (id, obj) in &doc.objects {
        let dict = match obj {
            Object::Dictionary(dict) => Some(dict),
            Object::Stream(stream) => Some(&stream.dict),
            _ => None,
        };
        if let Some(dict) = dict {
            if let Ok(page_ref) = dict.get(b"P").and_then(Object::as_reference) {
                if removed_pages.contains(&page_ref) && !kept_annots.contains(id) {
                    removed.insert(*id);
                }
            }
        }
    }
    let catalog_id = doc.trailer.get(b"Root").and_then(Object::as_reference).ok();
    if let Some(catalog_id) = catalog_id {
        if let Ok(Object::Dictionary(catalog)) = doc.get_object_mut(catalog_id) {
            let _ = catalog.remove(b"StructTreeRoot");
            let _ = catalog.remove(b"OpenAction");
            let _ = catalog.remove(b"Dests");
        }
    }
    // D2-partial: a SEPARATE field whose widget kids all sit on removed
    // pages (widget `/P` -> removed page, so the widget ids are in
    // `removed` above) must be dropped wholesale, `/V` and all — scrubbing
    // alone would leave the field object reachable from `/Fields` with
    // `/Kids []` and its value intact. A field with any surviving widget
    // kid is kept (the scrub drops only its removed kids).
    if let Some(catalog_id) = catalog_id {
        let root_field_ids: Vec<ObjectId> = match doc.get_object(catalog_id) {
            Ok(Object::Dictionary(catalog)) => match catalog.get(b"AcroForm") {
                Ok(acro_obj) => match resolve_dict(doc, acro_obj) {
                    Some(acro) => match acro.get(b"Fields") {
                        Ok(fields_obj) => resolved_ref_array(doc, fields_obj),
                        Err(_) => Vec::new(),
                    },
                    None => Vec::new(),
                },
                Err(_) => Vec::new(),
            },
            _ => Vec::new(),
        };
        let mut drop_fields: HashSet<ObjectId> = HashSet::new();
        let mut visited: HashSet<ObjectId> = HashSet::new();
        for field_id in root_field_ids {
            field_subtree_survives(doc, field_id, &removed, &mut visited, &mut drop_fields, 0);
        }
        removed.extend(drop_fields);
    }
    // N1: `/XFA` datasets hold form values for ALL pages (kept and
    // removed), and nothing downstream filters them by page — so drop
    // `/XFA` whenever pages were removed. The (now unreachable) XFA
    // streams are dropped by the caller's prune, values and all.
    if let Some(catalog_id) = catalog_id {
        let acro_obj = match doc.get_object(catalog_id) {
            Ok(Object::Dictionary(catalog)) => catalog.get(b"AcroForm").ok().cloned(),
            _ => None,
        };
        match acro_obj {
            Some(Object::Reference(acro_id)) => remove_xfa_from_object(doc, acro_id),
            Some(Object::Dictionary(_)) => {
                if let Ok(Object::Dictionary(catalog)) = doc.get_object_mut(catalog_id) {
                    if let Ok(Object::Dictionary(acro_dict)) = catalog.get_mut(b"AcroForm") {
                        acro_dict.remove(b"XFA");
                    }
                }
            }
            _ => {}
        }
    }
    for obj in doc.objects.values_mut() {
        *obj = scrub_removed_refs(obj, &removed, 0).unwrap_or(Object::Null);
    }
    // An AcroForm whose fields were all scrubbed away is dropped entirely.
    if let Some(catalog_id) = catalog_id {
        let acroform_empty = match doc.get_object(catalog_id) {
            Ok(Object::Dictionary(catalog)) => match catalog.get(b"AcroForm") {
                Err(_) => false,
                Ok(acro_obj) => match resolve_dict(doc, acro_obj) {
                    Some(acro) => match acro.get(b"Fields") {
                        Err(_) => true,
                        Ok(Object::Array(items)) => items.is_empty(),
                        Ok(_) => false,
                    },
                    None => false,
                },
            },
            _ => false,
        };
        if acroform_empty {
            if let Ok(Object::Dictionary(catalog)) = doc.get_object_mut(catalog_id) {
                let _ = catalog.remove(b"AcroForm");
            }
        }
    }
}

/// Remove `/XFA` from the object `id` (a dictionary, or a stream's
/// dictionary) when present (N1).
fn remove_xfa_from_object(doc: &mut Document, id: ObjectId) {
    match doc.get_object_mut(id) {
        Ok(Object::Dictionary(dict)) => {
            dict.remove(b"XFA");
        }
        Ok(Object::Stream(stream)) => {
            stream.dict.remove(b"XFA");
        }
        _ => {}
    }
}

/// Read a `/Rotate` value as whole degrees (0 for non-numeric values).
fn rotate_value(obj: &Object) -> i64 {
    match obj {
        Object::Integer(value) => *value,
        Object::Real(value) => *value as i64,
        _ => 0,
    }
}

/// Effective `/Rotate` for a page: its own entry, else inherited through the
/// `/Parent` chain (bounded), else 0.
fn effective_rotate(doc: &Document, page_id: ObjectId) -> i64 {
    let mut current = Some(page_id);
    let mut steps = 0usize;
    while let Some(id) = current {
        if steps >= MAX_ROTATE_WALK {
            break;
        }
        steps += 1;
        let Ok(dict) = doc.get_dictionary(id) else {
            break;
        };
        if let Ok(value) = dict.get(b"Rotate") {
            return rotate_value(value);
        }
        current = dict.get(b"Parent").and_then(Object::as_reference).ok();
    }
    0
}

/// Add `degrees` (already validated) to the `/Rotate` of each listed page.
fn apply_rotation(
    doc: &mut Document,
    path: &Path,
    pages: &[usize],
    degrees: i32,
) -> Result<(), EditError> {
    let page_map = doc.get_pages();
    let total = page_map.len();
    for page_no in pages {
        let Some(page_id) = page_map.get(&(*page_no as u32)) else {
            return Err(EditError::PageRangeOutOfRange {
                token: page_no.to_string(),
                page_count: total,
            });
        };
        let page_id = *page_id;
        let existing = effective_rotate(doc, page_id);
        let rotated = (existing + i64::from(degrees)).rem_euclid(360);
        let dict = doc
            .get_dictionary_mut(page_id)
            .map_err(|e| EditError::Parse {
                path: path.to_path_buf(),
                source: e,
            })?;
        dict.set("Rotate", Object::Integer(rotated));
    }
    Ok(())
}

/// Copy page attributes inherited from ancestor page-tree nodes
/// (`/Resources`, `/MediaBox`, `/CropBox`, `/Rotate`) onto the page itself
/// where it lacks them, so flattening the page tree loses nothing.
pub(crate) fn materialise_inherited_page_attrs(doc: &mut Document, page_id: ObjectId) {
    const KEYS: [&[u8]; 4] = [b"Resources", b"MediaBox", b"CropBox", b"Rotate"];
    let mut missing: Vec<&[u8]> = Vec::new();
    if let Ok(dict) = doc.get_dictionary(page_id) {
        for key in KEYS {
            if dict.get(key).is_err() {
                missing.push(key);
            }
        }
    }
    if missing.is_empty() {
        return;
    }
    let mut inherited: Vec<(&[u8], Object)> = Vec::new();
    let mut current = doc
        .get_dictionary(page_id)
        .and_then(|dict| dict.get(b"Parent"))
        .and_then(Object::as_reference)
        .ok();
    let mut steps = 0usize;
    while let Some(id) = current {
        if steps >= MAX_ROTATE_WALK {
            break;
        }
        steps += 1;
        let Ok(dict) = doc.get_dictionary(id) else {
            break;
        };
        for key in &missing {
            if inherited.iter().any(|(seen, _)| seen == key) {
                continue;
            }
            if let Ok(value) = dict.get(key) {
                inherited.push((*key, value.clone()));
            }
        }
        if inherited.len() == missing.len() {
            break;
        }
        current = dict.get(b"Parent").and_then(Object::as_reference).ok();
    }
    if let Ok(dict) = doc.get_dictionary_mut(page_id) {
        for (key, value) in inherited {
            dict.set(key, value);
        }
    }
}

/// Maximum number of content/form/annotation-appearance streams parsed
/// while computing the XObject names one kept page uses (N2). Countable
/// bound over untrusted input, like [`MAX_EXPANDED_CONTENT_REFS`].
const MAX_XOBJECT_STREAM_VISITS: usize = 10_000;

/// Total decompressed bytes charged across the whole
/// `used_xobject_names` walk for one kept page (N12): page
/// `/Contents` streams, every nested form/appearance/glyph stream
/// decode, and the joined-page-content copy all draw from this one
/// budget, and streams are inflated through size-limited readers
/// that stop at the remaining budget instead of inflating a bomb
/// and checking after. 64 MiB is far above any real page.
const MAX_SPLIT_WALK_BYTES: usize = 64 * 1024 * 1024;

/// Whole-walk cache of resolved `/Resources` dictionaries by
/// resources OBJECT id (N4): one `Arc<Dictionary>` per distinct
/// indirect resources object for an entire `used_xobject_names` /
/// pre-scan walk, instead of a fresh deep copy per stream that
/// carries its own `/Resources` reference. Direct (inline)
/// `/Resources` dictionaries have no object id to key on and are
/// resolved fresh (they are bounded by the object graph that holds
/// them, reachable once per containing object).
type ResourcesArcCache = HashMap<ObjectId, std::sync::Arc<Dictionary>>;

/// The resolved `/Resources` dictionary for a raw `/Resources`
/// entry, sharing one `Arc` per indirect resources object through
/// `cache` (N4). A stream whose own `/Resources` is a reference to
/// an object another stream already resolved against clones only
/// the `Arc` (a refcount bump), never the dictionary entries.
fn cached_resources_arc(
    doc: &Document,
    raw: &Object,
    cache: &mut ResourcesArcCache,
) -> Option<std::sync::Arc<Dictionary>> {
    match raw {
        Object::Reference(rid) => {
            if let Some(shared) = cache.get(rid) {
                #[cfg(test)]
                bump_resource_cache_hit();
                return Some(shared.clone());
            }
            let arc = std::sync::Arc::new(resolve_dict(doc, raw)?);
            cache.insert(*rid, arc.clone());
            Some(arc)
        }
        _ => resolve_dict(doc, raw).map(std::sync::Arc::new),
    }
}

/// Resolve one object reference (or each element of an array) to a
/// direct copy, for handing lopdf stream decoding values it can read.
fn resolve_entry(doc: &Document, obj: &Object) -> Object {
    match obj {
        Object::Reference(id) => doc.get_object(*id).cloned().unwrap_or_else(|_| obj.clone()),
        Object::Array(items) => {
            Object::Array(items.iter().map(|i| resolve_entry(doc, i)).collect())
        }
        other => other.clone(),
    }
}

/// A clone of `stream` with indirect `/Filter`/`/DecodeParms`/`DP`
/// entries resolved to direct values (N8), for handing lopdf stream
/// decoding values it can read.
fn stream_with_resolved_filters(doc: &Document, stream: &lopdf::Stream) -> lopdf::Stream {
    fn contains_reference(obj: &Object) -> bool {
        match obj {
            Object::Reference(_) => true,
            Object::Array(items) => items.iter().any(contains_reference),
            _ => false,
        }
    }
    let needs_resolution = [
        b"Filter".as_slice(),
        b"DecodeParms".as_slice(),
        b"DP".as_slice(),
    ]
    .iter()
    .any(|key| matches!(stream.dict.get(key), Ok(obj) if contains_reference(obj)));
    if !needs_resolution {
        return stream.clone();
    }
    let mut resolved = stream.clone();
    for key in [
        b"Filter".as_slice(),
        b"DecodeParms".as_slice(),
        b"DP".as_slice(),
    ] {
        if let Ok(value) = stream.dict.get(key) {
            let value = value.clone();
            resolved.dict.set(key, resolve_entry(doc, &value));
        }
    }
    resolved
}

/// Decompressed bytes of a stream, resolving indirect `/Filter` and
/// `/DecodeParms` entries first (N8). lopdf's `decompressed_content`
/// silently returns the raw (still compressed) bytes when `/Filter`
/// is a reference, because `filters()` cannot read it — resolving the
/// entries to direct values on a clone makes the decode work.
fn decoded_stream_bytes(doc: &Document, stream: &lopdf::Stream) -> Result<Vec<u8>, lopdf::Error> {
    stream_with_resolved_filters(doc, stream).decompressed_content()
}

/// A failure from lopdf while decoding untrusted stream bytes: either
/// lopdf returned an ordinary error, or it PANICKED (e.g. the
/// `unwrap` on a missing `/ColorSpace` in its inline-image parser,
/// `lopdf/parser/mod.rs:672` — a crafted `BI … ID x EI` stream hits it
/// on `Content::decode`/`decode_strict`). The two are kept distinct
/// because callers that treat an ordinary decode failure as "skip
/// this stream" must still surface a panic as a typed error (N15).
#[derive(Debug)]
pub(crate) enum ContentDecodeFailure {
    /// lopdf panicked; payload is the panic message.
    Panic(String),
    /// lopdf returned an ordinary error.
    Error(lopdf::Error),
}

impl ContentDecodeFailure {
    /// Convert to a `lopdf::Error` for `Result<_, lopdf::Error>`
    /// signatures: a panic becomes a `Syntax` error naming the panic
    /// so the surfaced message still states the cause.
    fn into_lopdf(self) -> lopdf::Error {
        match self {
            ContentDecodeFailure::Panic(message) => lopdf::Error::Syntax(format!(
                "content stream decoding panicked in the PDF parser: {message}"
            )),
            ContentDecodeFailure::Error(source) => source,
        }
    }
}

/// Run a lopdf decode/decompress over untrusted bytes under
/// `catch_unwind`, converting a panic into
/// [`ContentDecodeFailure::Panic`] (N15). This is the ONE guard every
/// content-decode path in this crate goes through, so no `unwrap`
/// inside lopdf is reachable as a process panic from stream bytes.
pub(crate) fn guard_content_parse<T>(
    decode: impl FnOnce() -> Result<T, lopdf::Error>,
) -> Result<T, ContentDecodeFailure> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(decode)) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(source)) => Err(ContentDecodeFailure::Error(source)),
        Err(payload) => {
            let message = if let Some(text) = payload.downcast_ref::<&str>() {
                (*text).to_string()
            } else if let Some(text) = payload.downcast_ref::<String>() {
                text.clone()
            } else {
                "unknown panic payload".to_string()
            };
            Err(ContentDecodeFailure::Panic(message))
        }
    }
}

/// Parse content-stream bytes (`strict` = `decode_strict`, else the
/// lenient `decode`) with the lopdf panic guard applied (N15).
pub(crate) fn decode_content_guarded(
    raw: &[u8],
    strict: bool,
) -> Result<lopdf::content::Content, ContentDecodeFailure> {
    guard_content_parse(|| {
        if strict {
            lopdf::content::Content::decode_strict(raw)
        } else {
            lopdf::content::Content::decode(raw)
        }
    })
}

/// Decompressed bytes of a stream (indirect `/Filter`/`/DecodeParms`
/// resolved) with the panic guard applied (N15).
fn decoded_stream_bytes_guarded(
    doc: &Document,
    stream: &lopdf::Stream,
) -> Result<Vec<u8>, ContentDecodeFailure> {
    guard_content_parse(|| decoded_stream_bytes(doc, stream))
}

/// Failure from [`decoded_stream_bytes_limited`]: the stream decoded
/// past the caller's remaining byte budget (`TooLarge`), lopdf
/// returned an ordinary error, or lopdf panicked (N15).
#[derive(Debug)]
enum LimitedDecodeFailure {
    TooLarge,
    Panic(String),
    Error(lopdf::Error),
}

impl LimitedDecodeFailure {
    /// The `EditError` for a failure the caller cannot fail-soft on:
    /// budget exhaustion is the typed budget error; a panic becomes
    /// a `Parse` error naming the panic (never swallowed — N15).
    fn into_edit_error(self, path: &Path) -> EditError {
        match self {
            LimitedDecodeFailure::TooLarge => EditError::ContentExpansionTooLarge {
                limit: MAX_SPLIT_WALK_BYTES,
            },
            LimitedDecodeFailure::Panic(message) => EditError::Parse {
                path: path.to_path_buf(),
                source: lopdf::Error::Syntax(format!(
                    "content stream decoding panicked in the PDF parser: {message}"
                )),
            },
            LimitedDecodeFailure::Error(source) => EditError::Parse {
                path: path.to_path_buf(),
                source,
            },
        }
    }
}

/// Inflate `input` through a zlib reader that stops as soon as the
/// output exceeds `limit` (N12): a single deflate bomb must not be
/// fully inflated before its size is charged. Mirrors lopdf's
/// `decompress_zlib`: on a zlib failure with no output yet, retry as
/// raw deflate past the 2-byte header; a failed inflate keeps
/// whatever bytes were produced.
fn inflate_limited(input: &[u8], limit: usize) -> Result<Vec<u8>, LimitedDecodeFailure> {
    fn read_capped<R: std::io::Read>(
        reader: &mut R,
        limit: usize,
        out: &mut Vec<u8>,
    ) -> Result<bool, ()> {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    out.extend_from_slice(&buf[..n]);
                    if out.len() > limit {
                        return Ok(true);
                    }
                }
                Err(_) => return Err(()),
            }
        }
    }

    let mut output: Vec<u8> = Vec::new();
    if input.is_empty() {
        return Ok(output);
    }
    let mut decoder = flate2::read::ZlibDecoder::new(input);
    match read_capped(&mut decoder, limit, &mut output) {
        Ok(true) => Err(LimitedDecodeFailure::TooLarge),
        Ok(false) => Ok(output),
        Err(()) => {
            if output.is_empty() && input.len() > 2 {
                let mut raw = flate2::read::DeflateDecoder::new(&input[2..]);
                match read_capped(&mut raw, limit, &mut output) {
                    Ok(true) => Err(LimitedDecodeFailure::TooLarge),
                    Ok(false) | Err(()) => Ok(output),
                }
            } else {
                Ok(output)
            }
        }
    }
}

/// Apply a PNG predictor exactly as lopdf's `decompress_predictor`
/// does (predictors 10–15 only; the output never exceeds the input).
fn apply_predictor_limited(
    data: Vec<u8>,
    params: Option<&Dictionary>,
) -> Result<Vec<u8>, LimitedDecodeFailure> {
    let Some(params) = params else {
        return Ok(data);
    };
    let predictor = params
        .get(b"Predictor")
        .and_then(Object::as_i64)
        .unwrap_or(1);
    if !(10..=15).contains(&predictor) {
        return Ok(data);
    }
    let columns = params
        .get(b"Columns")
        .and_then(Object::as_i64)
        .unwrap_or(1)
        .max(1) as usize;
    let colors = params
        .get(b"Colors")
        .and_then(Object::as_i64)
        .unwrap_or(1)
        .max(1) as usize;
    let bits = params
        .get(b"BitsPerComponent")
        .and_then(Object::as_i64)
        .unwrap_or(8)
        .max(8) as usize;
    // P3: `decode_frame` sizes two row buffers from
    // `colors * bits / 8 * columns` BEFORE reading any data, outside
    // the caller's byte budget. Reject a predicted row larger than
    // the data actually available (each PNG row also carries a
    // filter byte), with checked arithmetic so hostile /Columns
    // values cannot overflow usize into a small allocation.
    let bytes_per_pixel = (colors.checked_mul(bits).ok_or_else(|| {
        LimitedDecodeFailure::Error(lopdf::Error::Syntax(
            "predictor row size overflow in stream decode parameters".to_string(),
        ))
    })?) / 8;
    let row_bytes = bytes_per_pixel.checked_mul(columns).ok_or_else(|| {
        LimitedDecodeFailure::Error(lopdf::Error::Syntax(
            "predictor row size overflow in stream decode parameters".to_string(),
        ))
    })?;
    if row_bytes > data.len() {
        return Err(LimitedDecodeFailure::Error(lopdf::Error::Syntax(format!(
            "predictor row size ({row_bytes} bytes) exceeds available stream data ({} bytes)",
            data.len()
        ))));
    }
    lopdf::filters::png::decode_frame(data.as_slice(), bytes_per_pixel, columns)
        .map_err(|e| LimitedDecodeFailure::Error(lopdf::Error::from(e)))
}

/// Validate a stream's `/DecodeParms` predictor row BEFORE lopdf
/// sizes row buffers from it (N14): lopdf's PNG predictor multiplies
/// `bytes-per-pixel * columns` unchecked (a debug overflow panic, a
/// wrapped small allocation in release) and reallocates per row.
/// The checked arithmetic mirrors [`apply_predictor_limited`]; a row
/// larger than the decode limit can never produce output within the
/// limit, so it is rejected here with the same typed error shape.
/// Predictor 1 (none) sizes no rows and is always fine.
fn validate_predictor_row(params: &Dictionary, limit: usize) -> Result<(), LimitedDecodeFailure> {
    let predictor = params
        .get(b"Predictor")
        .and_then(Object::as_i64)
        .unwrap_or(1);
    if predictor < 2 {
        return Ok(());
    }
    let columns = params
        .get(b"Columns")
        .and_then(Object::as_i64)
        .unwrap_or(1)
        .max(1) as usize;
    let colors = params
        .get(b"Colors")
        .and_then(Object::as_i64)
        .unwrap_or(1)
        .max(1) as usize;
    let bits = params
        .get(b"BitsPerComponent")
        .and_then(Object::as_i64)
        .unwrap_or(8)
        .max(8) as usize;
    let overflow = || {
        LimitedDecodeFailure::Error(lopdf::Error::Syntax(
            "predictor row size overflow in stream decode parameters".to_string(),
        ))
    };
    let bytes_per_pixel = colors.checked_mul(bits).ok_or_else(overflow)? / 8;
    let row_bytes = bytes_per_pixel.checked_mul(columns).ok_or_else(overflow)?;
    if row_bytes > limit {
        return Err(LimitedDecodeFailure::Error(lopdf::Error::Syntax(format!(
            "predictor row size ({row_bytes} bytes) exceeds decode limit ({limit} bytes)"
        ))));
    }
    Ok(())
}

/// ASCII85 decode mirroring lopdf's `decode_ascii85`, but stopping
/// with `TooLarge` instead of building the whole output (N12).
fn decode_ascii85_limited(input: &[u8], limit: usize) -> Result<Vec<u8>, LimitedDecodeFailure> {
    let input_no_eod = if input.len() >= 2 && &input[input.len() - 2..] == b"~>" {
        &input[..input.len() - 2]
    } else {
        input
    };
    let mut output: Vec<u8> = Vec::new();
    let mut buffer: u32 = 0;
    let mut count = 0usize;
    let push = |output: &mut Vec<u8>, bytes: &[u8]| -> Result<(), LimitedDecodeFailure> {
        if output.len() + bytes.len() > limit {
            return Err(LimitedDecodeFailure::TooLarge);
        }
        output.extend_from_slice(bytes);
        Ok(())
    };
    for &ch in input_no_eod {
        if ch == b'z' {
            if count != 0 {
                return Err(LimitedDecodeFailure::Error(lopdf::Error::Syntax(
                    "ASCII85 'z' character is not allowed in the middle of a group".to_string(),
                )));
            }
            push(&mut output, &[0, 0, 0, 0])?;
            continue;
        }
        if ch.is_ascii_whitespace() {
            continue;
        }
        if !(b'!'..=b'u').contains(&ch) {
            break;
        }
        buffer = buffer.checked_mul(85).ok_or_else(|| {
            LimitedDecodeFailure::Error(lopdf::Error::Syntax(
                "ASCII85 multiplication overflow".to_string(),
            ))
        })?;
        buffer += u32::from(ch - b'!');
        count += 1;
        if count == 5 {
            push(&mut output, &buffer.to_be_bytes())?;
            buffer = 0;
            count = 0;
        }
    }
    if count > 0 {
        for _ in count..5 {
            buffer = buffer.checked_mul(85).ok_or_else(|| {
                LimitedDecodeFailure::Error(lopdf::Error::Syntax(
                    "ASCII85 multiplication overflow".to_string(),
                ))
            })?;
            buffer += 84;
        }
        let bytes = buffer.to_be_bytes();
        push(&mut output, &bytes[..count - 1])?;
    }
    Ok(output)
}

/// Decompressed bytes of a stream, decoded through size-limited
/// readers so the output is never allowed past `limit` bytes (N12):
/// FlateDecode inflates incrementally and stops at the cap; ASCII85
/// checks per group; LZWDecode falls back to lopdf's whole-stream
/// decode (no incremental LZW reader is available here) and is
/// size-checked after — the one filter chain where a bomb is still
/// inflated before the charge. Unsupported filters (e.g.
/// ASCIIHexDecode) are an ordinary `Error`, as in lopdf.
fn decoded_stream_bytes_limited_inner(
    doc: &Document,
    stream: &lopdf::Stream,
    limit: usize,
) -> Result<Vec<u8>, LimitedDecodeFailure> {
    let resolved = stream_with_resolved_filters(doc, stream);
    let filters: Vec<Vec<u8>> = match resolved.filters() {
        Ok(names) if !names.is_empty() => names.iter().map(|n| n.to_vec()).collect(),
        _ => {
            if resolved.content.len() > limit {
                return Err(LimitedDecodeFailure::TooLarge);
            }
            return Ok(resolved.content.clone());
        }
    };
    if filters.iter().any(|f| f.as_slice() == b"LZWDecode") {
        // N14: lopdf's LZW+predictor decode sizes predictor rows
        // from attacker-controlled /Columns before reading data;
        // validate every DecodeParms entry first (dict, array of
        // dicts, or indirect) with checked arithmetic.
        if let Ok(parms) = resolved.dict.get(b"DecodeParms") {
            match parms {
                Object::Array(items) => {
                    for item in items {
                        if let Some(dict) = resolve_dict(doc, item) {
                            validate_predictor_row(&dict, limit)?;
                        }
                    }
                }
                other => {
                    if let Some(dict) = resolve_dict(doc, other) {
                        validate_predictor_row(&dict, limit)?;
                    }
                }
            }
        }
        let full = resolved
            .decompressed_content()
            .map_err(LimitedDecodeFailure::Error)?;
        if full.len() > limit {
            return Err(LimitedDecodeFailure::TooLarge);
        }
        return Ok(full);
    }
    let params = resolved
        .dict
        .get(b"DecodeParms")
        .and_then(Object::as_dict)
        .ok()
        .cloned();
    let mut cur = resolved.content.clone();
    for filter in &filters {
        cur = match filter.as_slice() {
            b"FlateDecode" => {
                let inflated = inflate_limited(&cur, limit)?;
                apply_predictor_limited(inflated, params.as_ref())?
            }
            b"ASCII85Decode" => decode_ascii85_limited(&cur, limit)?,
            _ => {
                return Err(LimitedDecodeFailure::Error(lopdf::Error::Unimplemented(
                    "decompression algorithms",
                )));
            }
        };
        if cur.len() > limit {
            return Err(LimitedDecodeFailure::TooLarge);
        }
    }
    Ok(cur)
}

/// [`decoded_stream_bytes_limited_inner`] under the lopdf panic
/// guard (N15): a panic becomes [`LimitedDecodeFailure::Panic`].
fn decoded_stream_bytes_limited(
    doc: &Document,
    stream: &lopdf::Stream,
    limit: usize,
) -> Result<Vec<u8>, LimitedDecodeFailure> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        decoded_stream_bytes_limited_inner(doc, stream, limit)
    })) {
        Ok(result) => result,
        Err(payload) => {
            let message = if let Some(text) = payload.downcast_ref::<&str>() {
                (*text).to_string()
            } else if let Some(text) = payload.downcast_ref::<String>() {
                text.clone()
            } else {
                "unknown panic payload".to_string()
            };
            Err(LimitedDecodeFailure::Panic(message))
        }
    }
}

/// Decoded bytes of an indirect stream, cached per object id so a
/// stream referenced many times is decoded once (N12). A first-time
/// decode is charged against `remaining` (the shared split-walk byte
/// budget) and never decodes past it; cache hits are free. Page
/// `/Contents` streams pass `charge = false`: their bytes are
/// charged exactly once, when the joined copy appends them (N12
/// 0.4.8 — charging both the decode and the join capped real page
/// content at ~32 MiB of the 64 MiB budget).
fn cached_decoded_bytes_limited(
    doc: &Document,
    id: ObjectId,
    stream: &lopdf::Stream,
    cache: &mut HashMap<ObjectId, std::sync::Arc<Vec<u8>>>,
    remaining: &mut usize,
    charge: bool,
) -> Result<std::sync::Arc<Vec<u8>>, LimitedDecodeFailure> {
    if let Some(bytes) = cache.get(&id) {
        return Ok(bytes.clone());
    }
    let bytes = decoded_stream_bytes_limited(doc, stream, *remaining)?;
    if charge {
        *remaining -= bytes.len();
    }
    let bytes = std::sync::Arc::new(bytes);
    cache.insert(id, bytes.clone());
    Ok(bytes)
}

/// One resource namespace a content stream can be drawn in. Resource
/// names are only meaningful within the `/Resources` of the context
/// that draws them: a nested form with its own `/Resources` drawing
/// `/I1` does not use the page's `/I1`. `page_scoped` is true only for
/// the page's own resources (inherited unchanged by forms/appearances
/// that have no `/Resources` of their own); `id` distinguishes contexts
/// for the visit-once set, so the same stream drawn under two different
/// contexts is evaluated in both. `owner`/`resources_obj` identify the
/// object whose `/Resources` entry defines a non-page context (the
/// stream or font dictionary object holding it), so that context's
/// `/XObject` entries can be pruned by the names used in it (N2);
/// they are `None` for the page context and for inline streams, which
/// cannot be repointed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ResourceContextId {
    Page,
    /// Context is the own `/Resources` of the stream with this id.
    Stream(ObjectId),
    /// Context is the own `/Resources` of a non-stream owner object
    /// (a Type-3 font dictionary) with this id.
    Owner(ObjectId),
    /// Context is the own `/Resources` of an inline stream; fresh ids
    /// are safe because an inline stream cannot be referenced back.
    Inline(u64),
    /// Context is the `/Resources` OBJECT with this id, reached as an
    /// inline Type-3 font's own `/Resources` entry (N6): stable
    /// across every visit that resolves to the same resources
    /// object, unlike a fresh `Inline(n)` counter id, so a font
    /// whose resources lead back to the dictionary holding the font
    /// does not defeat (stream, context) dedup.
    ResourcesRef(ObjectId),
    /// Deterministic id for an inline Type-3 font's direct
    /// `/Resources` dictionary, keyed by parent context + font name
    /// (FNV-1a hash, [`inline_keyed_id`]): re-selecting the same
    /// inline font in the same parent context repeats the id
    /// instead of minting a fresh one per visit (N6).
    InlineKeyed(u64),
}

/// Deterministic context id for an inline (direct-dictionary)
/// Type-3 font selected as `name` in `parent` (N6): FNV-1a over the
/// parent id's debug form and the font name. A hash collision would
/// merge two inline-font contexts in one parent; the merged
/// context's dict comes from whichever font is visited first, and
/// inline fonts carry no owner, so per-context pruning (which
/// repoints by owner) never acts on it — the failure mode is at
/// most a missed prune, never a wrong repoint.
fn inline_keyed_id(parent: ResourceContextId, name: &[u8]) -> ResourceContextId {
    fn mix(mut hash: u64, bytes: &[u8]) -> u64 {
        for &byte in bytes {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
        hash
    }
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    hash = mix(hash, format!("{parent:?}").as_bytes());
    hash = mix(hash, name);
    ResourceContextId::InlineKeyed(hash)
}

/// Whether `obj` resolves to a dictionary or stream dictionary,
/// WITHOUT cloning it (N6 check-before-clone): the cheap twin of
/// `resolve_dict(...).is_some()` for dedup decisions.
fn object_resolves_to_dict(doc: &Document, obj: &Object) -> bool {
    match obj {
        Object::Dictionary(_) | Object::Stream(_) => true,
        Object::Reference(id) => matches!(
            doc.get_object(*id),
            Ok(Object::Dictionary(_) | Object::Stream(_))
        ),
        _ => false,
    }
}

/// The id [`child_context`] would assign to `stream` under `parent`,
/// computed without cloning any dictionary (N6): lets callers run
/// the visited/queued dedup check BEFORE cloning a context. For an
/// inline stream with its own `/Resources` the real id is a fresh
/// `Inline(n)` that cannot be predicted here; callers must only
/// use this for indirect streams (`stream_id` present), where the
/// id is `Stream(stream_id)` or the parent's, both known cheaply.
fn cheap_child_context_id(
    doc: &Document,
    stream: &lopdf::Stream,
    stream_id: ObjectId,
    parent: &ResourceContext,
) -> ResourceContextId {
    match stream.dict.get(b"Resources") {
        Ok(raw) if object_resolves_to_dict(doc, raw) => ResourceContextId::Stream(stream_id),
        _ => parent.id,
    }
}

#[derive(Clone)]
struct ResourceContext {
    // Behind `Arc` (N6): a context is cloned per queued work item
    // (and per glyph of a Type-3 font), so the dictionary itself
    // must be shared, never deep-copied per queue entry.
    dict: Arc<Dictionary>,
    page_scoped: bool,
    id: ResourceContextId,
    owner: Option<ObjectId>,
    resources_obj: Option<Object>,
}

/// The context a stream's content executes in: its own resolved
/// `/Resources` as a fresh non-page context when it has one, else the
/// enclosing `parent` context inherited unchanged (including its
/// page-scopedness and identity). An indirect own `/Resources` is
/// resolved through the whole-walk `resources_cache` (N4): streams
/// sharing one resources object share one `Arc<Dictionary>` instead
/// of each deep-copying it (every copy was previously kept in a
/// queued context until the page finished).
fn child_context(
    doc: &Document,
    stream: &lopdf::Stream,
    stream_id: Option<ObjectId>,
    parent: &ResourceContext,
    inline_contexts: &mut u64,
    resources_cache: &mut ResourcesArcCache,
) -> ResourceContext {
    let own = stream.dict.get(b"Resources").ok().and_then(|raw| {
        cached_resources_arc(doc, raw, resources_cache).map(|arc| (arc, raw.clone()))
    });
    match own {
        Some((dict, raw)) => {
            let id = match stream_id {
                Some(stream_id) => ResourceContextId::Stream(stream_id),
                None => {
                    *inline_contexts += 1;
                    ResourceContextId::Inline(*inline_contexts)
                }
            };
            ResourceContext {
                dict,
                page_scoped: false,
                id,
                owner: stream_id,
                resources_obj: Some(raw),
            }
        }
        None => parent.clone(),
    }
}

/// Whether a stream is a form XObject (something with content to
/// recurse into), following the `/Subtype` name through a reference.
fn stream_is_form(doc: &Document, stream: &lopdf::Stream) -> bool {
    match stream.dict.get(b"Subtype") {
        Ok(Object::Name(subtype)) => subtype.as_slice() == b"Form",
        Ok(Object::Reference(id)) => matches!(
            doc.get_object(*id),
            Ok(Object::Name(subtype)) if subtype.as_slice() == b"Form"
        ),
        Ok(_) => false,
        Err(_) => true,
    }
}

/// One unit of work for [`used_xobject_names`]: an indirect stream by
/// id (decoded once via the per-id cache, never cloned per
/// reference), an inline stream, or a page's joined `/Contents`
/// bytes (N8/N12).
enum XObjectWork {
    Indirect(ObjectId, ResourceContext),
    Inline(lopdf::Stream, ResourceContext),
    Joined(Vec<u8>, ResourceContext),
}

/// Queue one work item, capping the worklist length itself (N6):
/// the visit cap in the main loop bounds work PROCESSED, but a
/// hostile page could otherwise grow the queue without bound
/// before anything is popped (many names/repeats mapping onto
/// queued items). Over-cap is the typed budget error.
fn push_work(worklist: &mut Vec<XObjectWork>, work: XObjectWork) -> Result<(), EditError> {
    if worklist.len() >= MAX_XOBJECT_STREAM_VISITS {
        return Err(EditError::ContentExpansionTooLarge {
            limit: MAX_XOBJECT_STREAM_VISITS,
        });
    }
    worklist.push(work);
    Ok(())
}

// Test seam (N6): counts glyph work items queued by
// [`enqueue_type3_charprocs`] on this thread, so a test can pin
// "queued once" by COUNT instead of by wall-clock or memory
// growth. Thread-local because tests run in parallel threads and
// `split` is synchronous on the calling thread.
#[cfg(test)]
thread_local! {
    static TYPE3_GLYPH_PUSHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn bump_type3_glyph_push() {
    TYPE3_GLYPH_PUSHES.with(|c| c.set(c.get() + 1));
}

#[cfg(test)]
fn reset_type3_glyph_pushes() {
    TYPE3_GLYPH_PUSHES.with(|c| c.set(0));
}

#[cfg(test)]
fn type3_glyph_pushes() -> usize {
    TYPE3_GLYPH_PUSHES.with(|c| c.get())
}

// Test seams (N6/N8, 0.4.10): count pattern / soft-mask work items
// queued and actual canonical-walk visits on this thread, so tests
// can pin boundedness by COUNT instead of wall-clock.
#[cfg(test)]
thread_local! {
    static PATTERN_PUSHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SMASK_PUSHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CANONICAL_WALK_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static RESOURCE_CACHE_HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn bump_pattern_push() {
    PATTERN_PUSHES.with(|c| c.set(c.get() + 1));
}

#[cfg(test)]
fn bump_smask_push() {
    SMASK_PUSHES.with(|c| c.set(c.get() + 1));
}

#[cfg(test)]
fn bump_canonical_walk_visit() {
    CANONICAL_WALK_VISITS.with(|c| c.set(c.get() + 1));
}

#[cfg(test)]
fn bump_resource_cache_hit() {
    RESOURCE_CACHE_HITS.with(|c| c.set(c.get() + 1));
}

#[cfg(test)]
fn reset_resource_cache_hits() {
    RESOURCE_CACHE_HITS.with(|c| c.set(0));
}

#[cfg(test)]
fn resource_cache_hits() -> usize {
    RESOURCE_CACHE_HITS.with(|c| c.get())
}

// Test seams (0.4.12 fix A): count memoised-key clones so the
// charge-before-clone fix (N9) can assert ZERO clones after budget
// exhaustion; force `verify_equal_objects` to answer false so a test
// can pin the `equal()` call site (deleting `&& verify_…` must fail
// it); and override the split repoint node budget so exhaustion is
// reachable without a 10,000-node fixture (N3).
#[cfg(test)]
thread_local! {
    static MEMO_KEY_CLONES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static VERIFY_FORCE_MISMATCH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static REPOINT_BUDGET_OVERRIDE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn bump_memo_key_clone() {
    MEMO_KEY_CLONES.with(|c| c.set(c.get() + 1));
}

#[cfg(test)]
fn reset_memo_key_clones() {
    MEMO_KEY_CLONES.with(|c| c.set(0));
}

#[cfg(test)]
fn memo_key_clones() -> usize {
    MEMO_KEY_CLONES.with(|c| c.get())
}

#[cfg(test)]
fn set_verify_force_mismatch(force: bool) {
    VERIFY_FORCE_MISMATCH.with(|c| c.set(force));
}

#[cfg(test)]
fn verify_force_mismatch() -> bool {
    VERIFY_FORCE_MISMATCH.with(|c| c.get())
}

#[cfg(test)]
fn set_repoint_budget_override(budget: Option<usize>) {
    REPOINT_BUDGET_OVERRIDE.with(|c| c.set(budget));
}

// Test seams (0.4.13 fix A): count repoint node charges, actual
// prune computations (cache misses in `get_pruned_clone_id`), and
// `/XObject` dictionary resolutions in `used_xobject_names`, so the
// sharing fixes (N2/N6) can be pinned by COUNT.
#[cfg(test)]
thread_local! {
    static REPOINT_NODES_USED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PRUNE_COMPUTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static XOBJECT_RESOLVES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn bump_repoint_node() {
    REPOINT_NODES_USED.with(|c| c.set(c.get() + 1));
}

#[cfg(test)]
fn reset_repoint_nodes() {
    REPOINT_NODES_USED.with(|c| c.set(0));
}

#[cfg(test)]
fn repoint_nodes_used() -> usize {
    REPOINT_NODES_USED.with(std::cell::Cell::get)
}

#[cfg(test)]
fn bump_prune_compute() {
    PRUNE_COMPUTES.with(|c| c.set(c.get() + 1));
}

#[cfg(test)]
fn reset_prune_computes() {
    PRUNE_COMPUTES.with(|c| c.set(0));
}

#[cfg(test)]
fn prune_computes() -> usize {
    PRUNE_COMPUTES.with(std::cell::Cell::get)
}

#[cfg(test)]
fn bump_xobject_resolve() {
    XOBJECT_RESOLVES.with(|c| c.set(c.get() + 1));
}

#[cfg(test)]
fn reset_xobject_resolves() {
    XOBJECT_RESOLVES.with(|c| c.set(0));
}

#[cfg(test)]
fn xobject_resolves() -> usize {
    XOBJECT_RESOLVES.with(std::cell::Cell::get)
}

fn repoint_node_budget() -> usize {
    #[cfg(test)]
    {
        if let Some(budget) = REPOINT_BUDGET_OVERRIDE.with(|c| c.get()) {
            return budget;
        }
    }
    MAX_REPOINT_NODES
}

#[cfg(test)]
fn reset_walk_push_counters() {
    PATTERN_PUSHES.with(|c| c.set(0));
    SMASK_PUSHES.with(|c| c.set(0));
}

#[cfg(test)]
fn pattern_pushes() -> usize {
    PATTERN_PUSHES.with(|c| c.get())
}

#[cfg(test)]
fn smask_pushes() -> usize {
    SMASK_PUSHES.with(|c| c.get())
}

#[cfg(test)]
fn reset_canonical_walk_visits() {
    CANONICAL_WALK_VISITS.with(|c| c.set(0));
}

#[cfg(test)]
fn canonical_walk_visits() -> usize {
    CANONICAL_WALK_VISITS.with(|c| c.get())
}

/// Names a kept page draws, per namespace (see [`used_xobject_names`]).
struct UsedXObjects {
    /// Names drawn in the page's own namespace.
    page_names: HashSet<Vec<u8>>,
    /// Names drawn in each resource context, by context id.
    by_context: HashMap<ResourceContextId, HashSet<Vec<u8>>>,
    /// Every context encountered, by id (owner/resources for pruning).
    contexts: HashMap<ResourceContextId, ResourceContext>,
    /// Contexts whose streams could not be decoded/parsed (ordinary
    /// failure, N1): pruning must keep ALL of the context's
    /// `/XObject`s instead of guessing what it draws. Lopdf panics
    /// are NOT here — they abort with a typed `Parse` error (N15).
    keep_all: HashSet<ResourceContextId>,
}

/// Collect every stream reachable under an annotation `/AP` value
/// (appearance dicts nest states; streams can be inline or indirect).
/// Indirect streams are collected by id, never cloned per reference
/// (N12). Depth- and count-bounded over untrusted input. Each entry
/// is `(id, inline stream)`: exactly one of the two is `Some`.
fn collect_ap_streams(
    doc: &Document,
    obj: &Object,
    out: &mut Vec<(Option<ObjectId>, Option<lopdf::Stream>)>,
    depth: usize,
    remaining: &mut usize,
) -> Result<(), EditError> {
    if depth > MAX_OBJECT_DEPTH {
        return Ok(());
    }
    if *remaining == 0 {
        return Err(EditError::ContentExpansionTooLarge {
            limit: MAX_XOBJECT_STREAM_VISITS,
        });
    }
    *remaining -= 1;
    match obj {
        Object::Reference(id) => match doc.get_object(*id) {
            Ok(Object::Stream(_)) => {
                out.push((Some(*id), None));
                Ok(())
            }
            Ok(other) => {
                let other = other.clone();
                collect_ap_streams(doc, &other, out, depth + 1, remaining)
            }
            Err(_) => Ok(()),
        },
        Object::Stream(stream) => {
            out.push((None, Some(stream.clone())));
            Ok(())
        }
        Object::Dictionary(dict) => {
            let values: Vec<Object> = dict.iter().map(|(_, v)| v.clone()).collect();
            for value in &values {
                collect_ap_streams(doc, value, out, depth + 1, remaining)?;
            }
            Ok(())
        }
        Object::Array(items) => {
            let items = items.clone();
            for item in &items {
                collect_ap_streams(doc, item, out, depth + 1, remaining)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Enqueue the glyph procedures of a Type-3 font selected by a `Tf`
/// operator (N18). Glyph procs without their own `/Resources` execute
/// in the font's `/Resources` when the font dictionary has one, else
/// in the enclosing context — the page's for page content — exactly
/// like nested forms, so an XObject only a glyph proc draws counts as
/// used in that namespace and survives pruning.
#[allow(clippy::too_many_arguments)]
fn enqueue_type3_charprocs(
    doc: &Document,
    context: &ResourceContext,
    font_name: &[u8],
    worklist: &mut Vec<XObjectWork>,
    inline_contexts: &mut u64,
    resources_cache: &mut ResourcesArcCache,
    queued_fonts: &mut HashSet<(ResourceContextId, Vec<u8>)>,
    queued_glyphs: &mut HashSet<(ObjectId, ResourceContextId)>,
    visited: &HashSet<(ObjectId, ResourceContextId)>,
) -> Result<(), EditError> {
    // N6: the queue-once check comes FIRST, before resolving (and
    // cloning) the /Font dictionary or the font dictionary on every
    // `Tf`. Keyed on (context, font NAME): within one context a name
    // always resolves to the same font object, whether indirect or
    // a direct dictionary. (N12/N13 history: the 0.4.7 check keyed
    // on the object id only, so direct Type-3 fonts were never
    // deduped; checking after resolution still cloned both dicts
    // per `Tf`.)
    if !queued_fonts.insert((context.id, font_name.to_vec())) {
        return Ok(());
    }
    let Some(fonts) = context
        .dict
        .get(b"Font")
        .ok()
        .and_then(|obj| resolve_dict(doc, obj))
    else {
        return Ok(());
    };
    let Ok(font_obj) = fonts.get(font_name) else {
        return Ok(());
    };
    let font_obj = font_obj.clone();
    let font_id = font_obj.as_reference().ok();
    let Some(font_dict) = resolve_dict(doc, &font_obj) else {
        return Ok(());
    };
    let subtype_is_type3 = match font_dict.get(b"Subtype") {
        Ok(obj) => matches!(resolve_entry(doc, obj), Object::Name(n) if n.as_slice() == b"Type3"),
        Err(_) => false,
    };
    if !subtype_is_type3 {
        return Ok(());
    }
    let Ok(charprocs_obj) = font_dict.get(b"CharProcs") else {
        return Ok(());
    };
    let charprocs_obj = charprocs_obj.clone();
    let Some(charprocs) = resolve_dict(doc, &charprocs_obj) else {
        return Ok(());
    };
    // Glyph procs inherit the font's own /Resources when it has one.
    let font_context = match font_dict.get(b"Resources") {
        Ok(raw) => {
            let raw = raw.clone();
            // N4: an indirect font /Resources joins the whole-walk
            // Arc cache like every other own-/Resources resolution.
            match cached_resources_arc(doc, &raw, resources_cache) {
                Some(dict) => {
                    // N6: an inline font's context id must be stable
                    // across visits. Indirect /Resources: key on the
                    // resources OBJECT id. Direct /Resources: key on
                    // (parent context, font name). A fresh Inline(n)
                    // per visit defeated (stream, context) dedup
                    // when the font's resources lead back to the
                    // dictionary holding the font.
                    let id = match font_id {
                        Some(fid) => ResourceContextId::Owner(fid),
                        None => match &raw {
                            Object::Reference(rid) => ResourceContextId::ResourcesRef(*rid),
                            _ => inline_keyed_id(context.id, font_name),
                        },
                    };
                    ResourceContext {
                        dict,
                        page_scoped: false,
                        id,
                        owner: font_id,
                        resources_obj: Some(raw),
                    }
                }
                None => context.clone(),
            }
        }
        Err(_) => context.clone(),
    };
    for (_, proc_obj) in charprocs.iter() {
        match proc_obj {
            Object::Reference(id) => {
                if let Ok(Object::Stream(stream)) = doc.get_object(*id) {
                    // N6: dedup BEFORE cloning the context. The
                    // child context id is known cheaply (own
                    // /Resources -> Stream(id), else the font
                    // context's id); `visited` covers processed
                    // glyphs and `queued_glyphs` covers glyphs
                    // already on the worklist — previously every
                    // CharProcs NAME pointing at one stream cloned
                    // the whole context into the queue first.
                    let cheap_id = cheap_child_context_id(doc, stream, *id, &font_context);
                    if visited.contains(&(*id, cheap_id)) || !queued_glyphs.insert((*id, cheap_id))
                    {
                        continue;
                    }
                    let ctx = child_context(
                        doc,
                        stream,
                        Some(*id),
                        &font_context,
                        inline_contexts,
                        resources_cache,
                    );
                    #[cfg(test)]
                    bump_type3_glyph_push();
                    push_work(worklist, XObjectWork::Indirect(*id, ctx))?;
                }
            }
            Object::Stream(stream) => {
                // Inline glyph procs are distinct objects in the
                // file and this loop runs once per (context, font)
                // thanks to `queued_fonts`, so pushes here are
                // bounded by the CharProcs dict itself.
                let ctx = child_context(
                    doc,
                    stream,
                    None,
                    &font_context,
                    inline_contexts,
                    resources_cache,
                );
                #[cfg(test)]
                bump_type3_glyph_push();
                push_work(worklist, XObjectWork::Inline(stream.clone(), ctx))?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Whether a stream is a tiling pattern (PatternType 1; a missing
/// `/PatternType` with a `/BBox` is treated as tiling, as before).
fn stream_is_tiling_pattern(doc: &Document, stream: &lopdf::Stream) -> bool {
    match stream.dict.get(b"PatternType") {
        Ok(obj) => matches!(resolve_entry(doc, obj), Object::Integer(1)),
        Err(_) => stream.dict.get(b"BBox").is_ok(),
    }
}

/// Enqueue the tiling pattern `name` of `context` (N5/N11): only a
/// pattern the content stream actually PAINTS (an `scn`/`SCN`
/// operand) is walked. The 0.4.7 walk enqueued every listed pattern,
/// so a resource-less pattern referenced only by a removed page
/// kept its `/XObject`s alive in the kept page, and an unused
/// pattern could fail the split (parser panic, byte budget, stream
/// cap). The pattern executes in its own `/Resources` when present,
/// else inherits `context` — exactly like nested forms, via
/// [`child_context`]. Shading patterns carry no content stream and
/// are not enqueued. Each (context, name) is queued once.
#[allow(clippy::too_many_arguments)]
fn enqueue_named_pattern(
    doc: &Document,
    context: &ResourceContext,
    name: &[u8],
    worklist: &mut Vec<XObjectWork>,
    inline_contexts: &mut u64,
    resources_cache: &mut ResourcesArcCache,
    queued: &mut HashSet<(ResourceContextId, Vec<u8>)>,
    queued_by_stream: &mut HashSet<(ObjectId, ResourceContextId)>,
) -> Result<(), EditError> {
    if !queued.insert((context.id, name.to_vec())) {
        return Ok(());
    }
    let Some(patterns) = context
        .dict
        .get(b"Pattern")
        .ok()
        .and_then(|obj| resolve_dict(doc, obj))
    else {
        return Ok(());
    };
    let Ok(entry) = patterns.get(name) else {
        return Ok(());
    };
    match entry {
        Object::Reference(id) => {
            let Ok(Object::Stream(stream)) = doc.get_object(*id) else {
                return Ok(());
            };
            if !stream_is_tiling_pattern(doc, stream) {
                return Ok(());
            }
            // N6: dedup by (stream id, context) too, not only by
            // name — many resource names can point at one pattern
            // stream; queue (and context-clone for) it once.
            let cheap_id = cheap_child_context_id(doc, stream, *id, context);
            if !queued_by_stream.insert((*id, cheap_id)) {
                return Ok(());
            }
            let ctx = child_context(
                doc,
                stream,
                Some(*id),
                context,
                inline_contexts,
                resources_cache,
            );
            #[cfg(test)]
            bump_pattern_push();
            push_work(worklist, XObjectWork::Indirect(*id, ctx))?;
        }
        Object::Stream(stream) => {
            if !stream_is_tiling_pattern(doc, stream) {
                return Ok(());
            }
            let ctx = child_context(doc, stream, None, context, inline_contexts, resources_cache);
            #[cfg(test)]
            bump_pattern_push();
            push_work(worklist, XObjectWork::Inline(stream.clone(), ctx))?;
        }
        _ => {}
    }
    Ok(())
}

/// Enqueue the soft-mask group of the ExtGState `name` of `context`
/// (N5/N11): only when a `gs` operator actually SELECTS that state.
/// Same rationale as [`enqueue_named_pattern`]. The `/SMask` `/G`
/// group form executes in its own `/Resources` when present, else
/// inherits `context`. Each (context, name) is queued once.
#[allow(clippy::too_many_arguments)]
fn enqueue_named_smask(
    doc: &Document,
    context: &ResourceContext,
    name: &[u8],
    worklist: &mut Vec<XObjectWork>,
    inline_contexts: &mut u64,
    resources_cache: &mut ResourcesArcCache,
    queued: &mut HashSet<(ResourceContextId, Vec<u8>)>,
    queued_by_stream: &mut HashSet<(ObjectId, ResourceContextId)>,
) -> Result<(), EditError> {
    if !queued.insert((context.id, name.to_vec())) {
        return Ok(());
    }
    let Some(states) = context
        .dict
        .get(b"ExtGState")
        .ok()
        .and_then(|obj| resolve_dict(doc, obj))
    else {
        return Ok(());
    };
    let Ok(entry) = states.get(name) else {
        return Ok(());
    };
    let Some(gs_dict) = resolve_dict(doc, entry) else {
        return Ok(());
    };
    let Ok(smask_obj) = gs_dict.get(b"SMask") else {
        return Ok(());
    };
    let smask_obj = smask_obj.clone();
    if matches!(
        resolve_entry(doc, &smask_obj),
        Object::Name(n) if n.as_slice() == b"None"
    ) {
        return Ok(());
    }
    let Some(smask) = resolve_dict(doc, &smask_obj) else {
        return Ok(());
    };
    let Ok(group_obj) = smask.get(b"G") else {
        return Ok(());
    };
    match group_obj {
        Object::Reference(id) => {
            let Ok(Object::Stream(stream)) = doc.get_object(*id) else {
                return Ok(());
            };
            // N6: dedup by (stream id, context), not only by
            // ExtGState name — many names can select one group.
            let cheap_id = cheap_child_context_id(doc, stream, *id, context);
            if !queued_by_stream.insert((*id, cheap_id)) {
                return Ok(());
            }
            let ctx = child_context(
                doc,
                stream,
                Some(*id),
                context,
                inline_contexts,
                resources_cache,
            );
            #[cfg(test)]
            bump_smask_push();
            push_work(worklist, XObjectWork::Indirect(*id, ctx))?;
        }
        Object::Stream(stream) => {
            let ctx = child_context(doc, stream, None, context, inline_contexts, resources_cache);
            #[cfg(test)]
            bump_smask_push();
            push_work(worklist, XObjectWork::Inline(stream.clone(), ctx))?;
        }
        _ => {}
    }
    Ok(())
}

/// Cheap fingerprint of a DIRECT resources object for the pre-scan
/// dedup in [`any_reachable_xobjects`] (N11, 0.4.12): walks only the
/// direct structure — references contribute their object id and are
/// never followed, so an embedded font reachable behind a reference
/// costs nothing (the 0.4.11 canonical key hashed the whole reachable
/// graph, busting its 16 MiB cap on a 20 MiB font program and forcing
/// a walk the skip exists to avoid, at up to 256 MiB of hashing per
/// kept page). Budgets bound the fingerprint itself: containers
/// (dictionaries, streams, arrays) charge the 4,096-node cap, while
/// scalars charge only the byte cap by their encoded size, so a
/// large scalar table such as a direct 5,000-number `/W` array can
/// never force a walk by node exhaustion (N7, 0.4.13 — matching the
/// repoint pass, which also never charges scalars). Exhaustion
/// answers `None` ("walk anyway", the conservative side).
fn direct_resources_fingerprint(obj: &Object) -> Option<u64> {
    fn mix(hash: &mut u64, bytes: &[u8]) {
        for &byte in bytes {
            *hash ^= u64::from(byte);
            *hash = hash.wrapping_mul(0x100_0000_01b3);
        }
    }
    fn charge_node(nodes: &mut usize) -> Option<()> {
        if *nodes == 0 {
            return None;
        }
        *nodes -= 1;
        Some(())
    }
    fn charge_bytes(bytes: &mut usize, count: usize) -> Option<()> {
        if count > *bytes {
            return None;
        }
        *bytes -= count;
        Some(())
    }
    fn walk_dict(
        dict: &Dictionary,
        hash: &mut u64,
        nodes: &mut usize,
        bytes: &mut usize,
        depth: usize,
    ) -> Option<()> {
        let mut entries: Vec<(&Vec<u8>, &Object)> = dict.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        mix(hash, b"<<");
        for (key, value) in entries {
            // Entries charge bytes for their key (and a fixed
            // per-entry handling cost), so a huge direct dictionary
            // is byte-bounded even though scalar values are not
            // node-charged.
            charge_bytes(bytes, key.len().saturating_add(8))?;
            mix(hash, &(key.len() as u64).to_be_bytes());
            mix(hash, key);
            walk(value, hash, nodes, bytes, depth + 1)?;
        }
        mix(hash, b">>");
        Some(())
    }
    fn walk(
        obj: &Object,
        hash: &mut u64,
        nodes: &mut usize,
        bytes: &mut usize,
        depth: usize,
    ) -> Option<()> {
        if depth > 32 {
            return None;
        }
        match obj {
            Object::Dictionary(dict) => {
                charge_node(nodes)?;
                walk_dict(dict, hash, nodes, bytes, depth)
            }
            Object::Stream(stream) => {
                charge_node(nodes)?;
                charge_bytes(bytes, stream.content.len())?;
                mix(hash, b"stream");
                walk_dict(&stream.dict, hash, nodes, bytes, depth + 1)?;
                mix(hash, &(stream.content.len() as u64).to_be_bytes());
                mix(hash, &stream.content);
                Some(())
            }
            Object::Array(items) => {
                charge_node(nodes)?;
                mix(hash, b"a");
                mix(hash, &(items.len() as u64).to_be_bytes());
                for item in items {
                    // Each item charges at least the fixed scalar
                    // handling cost below, bounding total iteration
                    // by the byte cap (131k items worst case).
                    walk(item, hash, nodes, bytes, depth + 1)?;
                }
                Some(())
            }
            Object::Reference(id) => {
                charge_bytes(bytes, 16)?;
                mix(hash, b"r");
                mix(hash, &id.0.to_be_bytes());
                mix(hash, &id.1.to_be_bytes());
                Some(())
            }
            Object::Null => {
                charge_bytes(bytes, 8)?;
                mix(hash, b"N;");
                Some(())
            }
            Object::Boolean(v) => {
                charge_bytes(bytes, 8)?;
                mix(hash, b"B");
                mix(hash, &[*v as u8]);
                Some(())
            }
            Object::Integer(v) => {
                charge_bytes(bytes, 8)?;
                mix(hash, b"I");
                mix(hash, &v.to_be_bytes());
                Some(())
            }
            Object::Real(v) => {
                charge_bytes(bytes, 8)?;
                mix(hash, b"F");
                mix(hash, &v.to_bits().to_be_bytes());
                Some(())
            }
            Object::Name(name) => {
                charge_bytes(bytes, name.len().saturating_add(8))?;
                mix(hash, b"n");
                mix(hash, &(name.len() as u64).to_be_bytes());
                mix(hash, name);
                Some(())
            }
            Object::String(data, _) => {
                charge_bytes(bytes, data.len().saturating_add(8))?;
                mix(hash, b"s");
                mix(hash, &(data.len() as u64).to_be_bytes());
                mix(hash, data);
                Some(())
            }
        }
    }
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut nodes = 4096usize;
    let mut bytes = 1024 * 1024usize;
    walk(obj, &mut hash, &mut nodes, &mut bytes, 0)?;
    Some(hash)
}

/// Whether any resource context statically reachable from this page
/// (the page `/Resources`, annotation appearance streams' own
/// `/Resources`, pattern streams', soft-mask groups', and Type-3
/// fonts'/glyphs' own `/Resources`) holds a non-empty `/XObject`
/// dictionary (N12 skip). Purely a dictionary-graph scan — no
/// content stream is decoded — so a page with nothing to prune
/// skips the walk entirely and the walk's typed errors (budget,
/// parser panic) cannot block its split. Conservative: any
/// unexpected shape or an exhausted step budget answers `true`
/// (walk anyway). A non-empty `/XObject` in any reached context
/// answers `true` immediately, so form streams listed under a
/// non-empty `/XObject` never need following.
fn any_reachable_xobjects(doc: &Document, page_id: ObjectId, page_resources: &Dictionary) -> bool {
    // N6: `seen` is consulted at PUSH time (in the helpers below),
    // before any dictionary is cloned or queued — previously every
    // push cloned the context dict and only the pop-side check
    // deduplicated, so many references to one stream/dict queued
    // many cloned dicts.
    fn push_stream_context(
        doc: &Document,
        stream: &lopdf::Stream,
        stream_id: Option<ObjectId>,
        work: &mut Vec<(Arc<Dictionary>, Option<ObjectId>)>,
        seen: &mut HashSet<ObjectId>,
        seen_resources: &mut HashSet<ObjectId>,
        cache: &mut ResourcesArcCache,
    ) {
        if let Some(id) = stream_id {
            if !seen.insert(id) {
                return;
            }
        }
        // N4: many distinct streams carrying the SAME indirect
        // /Resources object share one cached Arc and queue that
        // context once (by resources object id), instead of
        // deep-copying the dictionary per stream.
        if let Ok(raw) = stream.dict.get(b"Resources") {
            let raw = raw.clone();
            if let Object::Reference(rid) = &raw {
                if !seen_resources.insert(*rid) {
                    return;
                }
            }
            if let Some(arc) = cached_resources_arc(doc, &raw, cache) {
                work.push((arc, stream_id));
            }
        }
    }
    fn push_entry_context(
        doc: &Document,
        entry: &Object,
        work: &mut Vec<(Arc<Dictionary>, Option<ObjectId>)>,
        seen: &mut HashSet<ObjectId>,
        seen_resources: &mut HashSet<ObjectId>,
        cache: &mut ResourcesArcCache,
    ) {
        match entry {
            Object::Reference(id) => {
                if seen.contains(id) {
                    return;
                }
                if let Ok(Object::Stream(stream)) = doc.get_object(*id) {
                    push_stream_context(doc, stream, Some(*id), work, seen, seen_resources, cache);
                }
            }
            Object::Stream(stream) => {
                push_stream_context(doc, stream, None, work, seen, seen_resources, cache)
            }
            _ => {}
        }
    }

    let mut seen: HashSet<ObjectId> = HashSet::new();
    // N4: resources-object dedup + Arc cache shared by every push
    // helper below, plus the canonical-key set for DIRECT inline
    // font /Resources dictionaries (no object id to key on).
    let mut seen_resources: HashSet<ObjectId> = HashSet::new();
    let mut resources_cache: ResourcesArcCache = HashMap::new();
    // N11 (0.4.12): direct inline-font /Resources dedup keyed cheaply
    // on (parent dictionary identity, font name, direct-structure
    // fingerprint) — see `direct_resources_fingerprint`.
    let mut seen_direct_resource_keys: HashSet<(Option<ObjectId>, Vec<u8>, u64)> = HashSet::new();
    let mut work: Vec<(Arc<Dictionary>, Option<ObjectId>)> =
        vec![(Arc::new(page_resources.clone()), None)];
    // Annotation appearance roots: their own /Resources contexts.
    let annot_items: Vec<Object> = match doc
        .get_dictionary(page_id)
        .and_then(|dict| dict.get(b"Annots"))
        .ok()
        .cloned()
    {
        Some(Object::Array(items)) => items,
        Some(Object::Reference(id)) => match doc.get_object(id).cloned() {
            Ok(Object::Array(items)) => items,
            Ok(other) => vec![other],
            Err(_) => Vec::new(),
        },
        Some(other) => vec![other],
        None => Vec::new(),
    };
    for item in &annot_items {
        if let Some(annot) = resolve_dict(doc, item) {
            if let Ok(ap) = annot.get(b"AP") {
                let ap = ap.clone();
                let mut streams: Vec<(Option<ObjectId>, Option<lopdf::Stream>)> = Vec::new();
                let mut remaining = MAX_XOBJECT_STREAM_VISITS;
                if collect_ap_streams(doc, &ap, &mut streams, 0, &mut remaining).is_err() {
                    return true;
                }
                for (id, inline) in streams {
                    if let Some(id) = id {
                        if let Ok(Object::Stream(stream)) = doc.get_object(id) {
                            push_stream_context(
                                doc,
                                stream,
                                Some(id),
                                &mut work,
                                &mut seen,
                                &mut seen_resources,
                                &mut resources_cache,
                            );
                        }
                    } else if let Some(stream) = inline {
                        push_stream_context(
                            doc,
                            &stream,
                            None,
                            &mut work,
                            &mut seen,
                            &mut seen_resources,
                            &mut resources_cache,
                        );
                    }
                }
            }
        }
    }

    let mut steps = 0usize;
    // `seen` now dedups at PUSH time (helpers above), so a popped
    // identity is already in it — the pop-side guard must track
    // PROCESSED ids separately or every queued context would be
    // skipped unscanned (N6 self-review).
    let mut processed: HashSet<ObjectId> = HashSet::new();
    while let Some((dict, identity)) = work.pop() {
        if let Some(id) = identity {
            if !processed.insert(id) {
                continue;
            }
        }
        steps += 1;
        if steps > MAX_XOBJECT_STREAM_VISITS {
            return true;
        }
        if let Some(xobjects) = dict
            .get(b"XObject")
            .ok()
            .and_then(|obj| resolve_dict(doc, obj))
        {
            if xobjects.iter().count() > 0 {
                return true;
            }
        }
        // Tiling-pattern streams: their own /Resources (when present)
        // is a further reachable context.
        if let Some(patterns) = dict
            .get(b"Pattern")
            .ok()
            .and_then(|obj| resolve_dict(doc, obj))
        {
            for (_, entry) in patterns.iter() {
                push_entry_context(
                    doc,
                    entry,
                    &mut work,
                    &mut seen,
                    &mut seen_resources,
                    &mut resources_cache,
                );
            }
        }
        // Soft-mask group forms.
        if let Some(states) = dict
            .get(b"ExtGState")
            .ok()
            .and_then(|obj| resolve_dict(doc, obj))
        {
            for (_, entry) in states.iter() {
                let Some(gs_dict) = resolve_dict(doc, entry) else {
                    continue;
                };
                let Ok(smask_obj) = gs_dict.get(b"SMask") else {
                    continue;
                };
                if matches!(
                    resolve_entry(doc, smask_obj),
                    Object::Name(n) if n.as_slice() == b"None"
                ) {
                    continue;
                }
                let Some(smask) = resolve_dict(doc, smask_obj) else {
                    continue;
                };
                if let Ok(group_obj) = smask.get(b"G") {
                    let group_obj = group_obj.clone();
                    push_entry_context(
                        doc,
                        &group_obj,
                        &mut work,
                        &mut seen,
                        &mut seen_resources,
                        &mut resources_cache,
                    );
                }
            }
        }
        // Type-3 fonts: the font's own /Resources and each glyph
        // procedure's own /Resources.
        if let Some(fonts) = dict
            .get(b"Font")
            .ok()
            .and_then(|obj| resolve_dict(doc, obj))
        {
            for (font_name, entry) in fonts.iter() {
                let Some(font_dict) = resolve_dict(doc, entry) else {
                    continue;
                };
                let is_type3 = match font_dict.get(b"Subtype") {
                    Ok(obj) => {
                        matches!(resolve_entry(doc, obj), Object::Name(n) if n.as_slice() == b"Type3")
                    }
                    Err(_) => false,
                };
                if !is_type3 {
                    continue;
                }
                let font_id = entry.as_reference().ok();
                if let Ok(raw) = font_dict.get(b"Resources") {
                    let raw = raw.clone();
                    // N6: dedup before cloning the resources dict.
                    // Inline fonts have no object id, so ALSO key on
                    // their /Resources object id: hundreds of inline
                    // Type-3 fonts sharing one /Resources object
                    // (with no /XObject) must push that object once,
                    // not once per font per pop.
                    // N4: a DIRECT /Resources has no object id and
                    // was never deduped at all — an inline font whose
                    // direct /Resources names (through its /Font
                    // entry) the indirect /Font dict holding it
                    // re-pushed a fresh copy on every pop until the
                    // 10,000-step cap answered true. Dedup direct
                    // resources by (parent dictionary identity, font
                    // name, direct-structure fingerprint): the same
                    // dictionary reached again through the cycle
                    // fingerprints identically, references behind it
                    // are never followed (N11), and fingerprint
                    // exhaustion answers the conservative true.
                    let skip = match &raw {
                        Object::Reference(rid) => {
                            seen_resources.contains(rid)
                                || font_id.is_some_and(|fid| seen.contains(&fid))
                        }
                        _ => match direct_resources_fingerprint(&raw) {
                            Some(fingerprint) => !seen_direct_resource_keys.insert((
                                identity,
                                font_name.clone(),
                                fingerprint,
                            )),
                            None => return true,
                        },
                    };
                    if !skip {
                        if let Some(fid) = font_id {
                            seen.insert(fid);
                        }
                        if let Object::Reference(rid) = &raw {
                            seen.insert(*rid);
                            seen_resources.insert(*rid);
                        }
                        if let Some(arc) = cached_resources_arc(doc, &raw, &mut resources_cache) {
                            work.push((arc, font_id));
                        }
                    }
                }
                if let Ok(charprocs_obj) = font_dict.get(b"CharProcs") {
                    if let Some(charprocs) = resolve_dict(doc, charprocs_obj) {
                        for (_, proc_obj) in charprocs.iter() {
                            push_entry_context(
                                doc,
                                proc_obj,
                                &mut work,
                                &mut seen,
                                &mut seen_resources,
                                &mut resources_cache,
                            );
                        }
                    }
                }
            }
        }
    }
    false
}

/// Page `/XObject` names actually drawn by one page **in the page's own
/// resource namespace**: every `Do` operand in the page content and in
/// the page's annotation appearance (`/AP`) streams that resolves
/// against the page `/Resources`, plus `Do`s in nested forms that have
/// no `/Resources` of their own and therefore inherit the enclosing
/// context (page-scoped only when that inheritance chain reaches the
/// page). A `Do` inside a form with its own `/Resources` names an entry
/// of *that* dictionary, never the page's, so it must not keep a
/// same-named page entry alive (namespace collision, N2 round 2); the
/// exception is a `Do` resolving to the exact entry object the page
/// dict holds for that name, which is genuinely drawn either way.
/// A stream is visit-once per (stream id, resource context), so cyclic
/// forms terminate. Failure policy (N1): pruning is a privacy extra
/// on top of keeping the requested pages, so an ordinary decode or
/// strict-parse failure in one context (unsupported filter, dangling
/// `/Contents`, an EI-terminated glyph lopdf cannot recover) marks
/// that context keep-all and the split proceeds — it must not abort
/// a split v0.4.4 would have completed without ever parsing the
/// stream. A lopdf PANIC still aborts with a typed `Parse` error
/// (N15), and budget exhaustion stays a typed budget error (N12).
/// Page `/Contents` streams are joined with newlines and
/// parsed once (a token may split across the boundary, N8); tiling
/// patterns and soft-mask groups are visited only when a
/// `scn`/`SCN`/`gs` operator paints/selects them (N11). Indirect
/// streams are queued by id and decoded once via a per-id cache
/// (N12), Type-3 glyph procedures selected by `Tf` are visited as
/// streams in the font/page context (N18), and names used in each
/// non-page context are recorded so the caller can prune that
/// context's own `/Resources` (N2).
fn used_xobject_names(
    doc: &mut Document,
    page_id: ObjectId,
    path: &Path,
    page_resources: &Dictionary,
) -> Result<UsedXObjects, EditError> {
    // The page's own /XObject entries, for the exact-entry check above.
    let page_xobjects: Option<Dictionary> = page_resources
        .get(b"XObject")
        .ok()
        .and_then(|obj| resolve_dict(doc, obj));
    let page_context = ResourceContext {
        dict: Arc::new(page_resources.clone()),
        page_scoped: true,
        id: ResourceContextId::Page,
        owner: None,
        resources_obj: None,
    };
    // N12 skip: no reachable context has /XObjects to prune, so the
    // walk (and its typed budget/panic errors) must not run at all.
    if !any_reachable_xobjects(doc, page_id, page_resources) {
        return Ok(UsedXObjects {
            page_names: HashSet::new(),
            by_context: HashMap::new(),
            contexts: HashMap::new(),
            keep_all: HashSet::new(),
        });
    }
    let mut inline_contexts: u64 = 0;
    // N4: one Arc per distinct indirect /Resources object for the
    // whole walk (see `cached_resources_arc`).
    let mut resources_cache: ResourcesArcCache = HashMap::new();
    // N6 (0.4.13): resolved /XObject dictionaries shared as Arcs for
    // the whole walk — indirect ones by object id, direct ones by
    // the identity of the (already Arc-shared) containing resources
    // dictionary, instead of cloning the dictionary per stream.
    let mut xobject_id_cache: HashMap<ObjectId, Arc<Dictionary>> = HashMap::new();
    let mut xobject_direct_cache: HashMap<usize, Arc<Dictionary>> = HashMap::new();
    let mut decoded_cache: HashMap<ObjectId, std::sync::Arc<Vec<u8>>> = HashMap::new();
    let mut worklist: Vec<XObjectWork> = Vec::new();
    // One shared byte budget for the whole walk (N12).
    let mut byte_remaining: usize = MAX_SPLIT_WALK_BYTES;
    let mut keep_all: HashSet<ResourceContextId> = HashSet::new();
    let mut queued_fonts: HashSet<(ResourceContextId, Vec<u8>)> = HashSet::new();
    let mut queued_patterns: HashSet<(ResourceContextId, Vec<u8>)> = HashSet::new();
    let mut queued_smasks: HashSet<(ResourceContextId, Vec<u8>)> = HashSet::new();
    // N6: the same streams queued under (stream id, child context)
    // regardless of how many resource names reach them.
    let mut queued_patterns_by_stream: HashSet<(ObjectId, ResourceContextId)> = HashSet::new();
    let mut queued_smasks_by_stream: HashSet<(ObjectId, ResourceContextId)> = HashSet::new();
    let mut queued_forms: HashSet<(ObjectId, ResourceContextId)> = HashSet::new();
    // N6: glyph procs already queued (the `visited` set only covers
    // processed ones) and inline forms already queued per
    // (context, name) — both checked BEFORE any context clone.
    let mut queued_glyphs: HashSet<(ObjectId, ResourceContextId)> = HashSet::new();
    let mut queued_inline_forms: HashSet<(ResourceContextId, Vec<u8>)> = HashSet::new();
    // AP appearance stream ids already queued for this page (the
    // same appearance stream listed under several annotations must
    // not be queued — with a cloned context — per annotation).
    let mut visited_ap_ids: HashSet<ObjectId> = HashSet::new();
    // Page content streams (indirect arrays spliced by the bounded
    // expander; an over-budget page reports the typed budget error).
    // The streams are JOINED with newlines and parsed once (N8): a
    // token may legally split across the boundary (`/I1` ending one
    // stream, `Do` starting the next). Work is queued by object id
    // and decoded bytes are cached per stream (N12); consecutive
    // repeats of the same stream contribute once to the join. Decodes
    // and the joined copy both charge the shared byte budget; an
    // ordinary decode failure or a dangling/non-stream reference
    // marks the page context keep-all instead of failing the split
    // (N1), while panics and budget exhaustion stay typed errors.
    let contents_obj = doc
        .get_dictionary(page_id)
        .ok()
        .and_then(|dict| dict.get(b"Contents").ok().cloned());
    if let Some(contents) = &contents_obj {
        let mut refs: Vec<Object> = Vec::new();
        let mut remaining = MAX_EXPANDED_CONTENT_REFS;
        expand_content_refs(
            doc,
            contents,
            &mut refs,
            0,
            &mut remaining,
            MAX_EXPANDED_CONTENT_REFS,
        )?;
        let mut joined: Vec<u8> = Vec::new();
        let mut prev_id: Option<ObjectId> = None;
        let mut any_stream = false;
        let mut joined_ok = true;
        for reference in refs {
            let Ok(id) = reference.as_reference() else {
                continue;
            };
            if prev_id == Some(id) {
                continue;
            }
            prev_id = Some(id);
            let bytes = match doc.get_object(id) {
                Ok(Object::Stream(stream)) => {
                    let stream = stream.clone();
                    match cached_decoded_bytes_limited(
                        doc,
                        id,
                        &stream,
                        &mut decoded_cache,
                        &mut byte_remaining,
                        // N12 (0.4.8): page content is charged once,
                        // at the join below — not again here.
                        false,
                    ) {
                        Ok(bytes) => bytes,
                        Err(failure @ LimitedDecodeFailure::TooLarge) => {
                            return Err(failure.into_edit_error(path));
                        }
                        Err(failure @ LimitedDecodeFailure::Panic(_)) => {
                            return Err(failure.into_edit_error(path));
                        }
                        Err(LimitedDecodeFailure::Error(_)) => {
                            joined_ok = false;
                            break;
                        }
                    }
                }
                _ => {
                    // Dangling/non-stream /Contents reference (N1B):
                    // keep the page's XObjects, do not fail the split.
                    joined_ok = false;
                    break;
                }
            };
            if bytes.len() + 1 > byte_remaining {
                return Err(EditError::ContentExpansionTooLarge {
                    limit: MAX_SPLIT_WALK_BYTES,
                });
            }
            byte_remaining -= bytes.len() + 1;
            joined.extend_from_slice(&bytes);
            joined.push(b'\n');
            any_stream = true;
        }
        if joined_ok && any_stream {
            push_work(
                &mut worklist,
                XObjectWork::Joined(joined, page_context.clone()),
            )?;
        } else if !joined_ok {
            keep_all.insert(ResourceContextId::Page);
        }
    }
    // Annotation appearance streams of this page.
    let annot_items: Vec<Object> = match doc
        .get_dictionary(page_id)
        .and_then(|dict| dict.get(b"Annots"))
        .ok()
        .cloned()
    {
        Some(Object::Array(items)) => items,
        Some(Object::Reference(id)) => match doc.get_object(id).cloned() {
            Ok(Object::Array(items)) => items,
            Ok(other) => vec![other],
            Err(_) => Vec::new(),
        },
        Some(other) => vec![other],
        None => Vec::new(),
    };
    for item in &annot_items {
        if let Some(annot) = resolve_dict(doc, item) {
            if let Ok(ap) = annot.get(b"AP") {
                let ap = ap.clone();
                let mut streams: Vec<(Option<ObjectId>, Option<lopdf::Stream>)> = Vec::new();
                let mut remaining = MAX_XOBJECT_STREAM_VISITS;
                collect_ap_streams(doc, &ap, &mut streams, 0, &mut remaining)?;
                for (id, inline) in streams {
                    if let Some(id) = id {
                        if visited_ap_ids.contains(&id) {
                            continue;
                        }
                        visited_ap_ids.insert(id);
                        if let Ok(Object::Stream(stream)) = doc.get_object(id) {
                            let context = child_context(
                                doc,
                                stream,
                                Some(id),
                                &page_context,
                                &mut inline_contexts,
                                &mut resources_cache,
                            );
                            push_work(&mut worklist, XObjectWork::Indirect(id, context))?;
                        }
                    } else if let Some(stream) = inline {
                        let context = child_context(
                            doc,
                            &stream,
                            None,
                            &page_context,
                            &mut inline_contexts,
                            &mut resources_cache,
                        );
                        push_work(&mut worklist, XObjectWork::Inline(stream, context))?;
                    }
                }
            }
        }
    }

    // Patterns/soft masks are enqueued from `scn`/`SCN`/`gs`
    // operators as streams are processed (N11) — never by listing
    // the resource dictionaries, so unpainted entries cannot keep
    // XObjects alive or fail the split.

    let mut used: HashSet<Vec<u8>> = HashSet::new();
    let mut by_context: HashMap<ResourceContextId, HashSet<Vec<u8>>> = HashMap::new();
    let mut contexts: HashMap<ResourceContextId, ResourceContext> = HashMap::new();
    let mut visited: HashSet<(ObjectId, ResourceContextId)> = HashSet::new();
    let mut visits = 0usize;
    while let Some(work) = worklist.pop() {
        let (context, raw): (ResourceContext, std::sync::Arc<Vec<u8>>) = match work {
            XObjectWork::Indirect(id, ctx) => {
                if !visited.insert((id, ctx.id)) {
                    continue;
                }
                visits += 1;
                if visits > MAX_XOBJECT_STREAM_VISITS {
                    return Err(EditError::ContentExpansionTooLarge {
                        limit: MAX_XOBJECT_STREAM_VISITS,
                    });
                }
                let stream = match doc.get_object(id) {
                    Ok(Object::Stream(stream)) => stream.clone(),
                    _ => continue,
                };
                let bytes = match cached_decoded_bytes_limited(
                    doc,
                    id,
                    &stream,
                    &mut decoded_cache,
                    &mut byte_remaining,
                    true,
                ) {
                    Ok(bytes) => bytes,
                    Err(failure @ LimitedDecodeFailure::TooLarge) => {
                        return Err(failure.into_edit_error(path));
                    }
                    Err(failure @ LimitedDecodeFailure::Panic(_)) => {
                        return Err(failure.into_edit_error(path));
                    }
                    Err(LimitedDecodeFailure::Error(_)) => {
                        keep_all.insert(ctx.id);
                        continue;
                    }
                };
                (ctx, bytes)
            }
            XObjectWork::Inline(stream, ctx) => {
                visits += 1;
                if visits > MAX_XOBJECT_STREAM_VISITS {
                    return Err(EditError::ContentExpansionTooLarge {
                        limit: MAX_XOBJECT_STREAM_VISITS,
                    });
                }
                let bytes = match decoded_stream_bytes_limited(doc, &stream, byte_remaining) {
                    Ok(bytes) => bytes,
                    Err(failure @ LimitedDecodeFailure::TooLarge) => {
                        return Err(failure.into_edit_error(path));
                    }
                    Err(failure @ LimitedDecodeFailure::Panic(_)) => {
                        return Err(failure.into_edit_error(path));
                    }
                    Err(LimitedDecodeFailure::Error(_)) => {
                        keep_all.insert(ctx.id);
                        continue;
                    }
                };
                byte_remaining -= bytes.len();
                (ctx, std::sync::Arc::new(bytes))
            }
            XObjectWork::Joined(bytes, ctx) => {
                visits += 1;
                if visits > MAX_XOBJECT_STREAM_VISITS {
                    return Err(EditError::ContentExpansionTooLarge {
                        limit: MAX_XOBJECT_STREAM_VISITS,
                    });
                }
                (ctx, std::sync::Arc::new(bytes))
            }
        };
        contexts
            .entry(context.id)
            .or_insert_with(|| context.clone());
        let content = match decode_content_guarded(raw.as_slice(), true) {
            Ok(content) => content,
            Err(ContentDecodeFailure::Panic(message)) => {
                return Err(EditError::Parse {
                    path: path.to_path_buf(),
                    source: ContentDecodeFailure::Panic(message).into_lopdf(),
                });
            }
            Err(ContentDecodeFailure::Error(_)) => {
                // N1C: lopdf's inline-image recovery needs whitespace
                // after `EI`; page content gets a joining '\n' but a
                // glyph/form stream may end exactly at `EI`. Retry
                // once with a trailing newline before giving up.
                let mut with_newline = raw.to_vec();
                with_newline.push(b'\n');
                match decode_content_guarded(&with_newline, true) {
                    Ok(content) => content,
                    Err(ContentDecodeFailure::Panic(message)) => {
                        return Err(EditError::Parse {
                            path: path.to_path_buf(),
                            source: ContentDecodeFailure::Panic(message).into_lopdf(),
                        });
                    }
                    Err(ContentDecodeFailure::Error(_)) => {
                        // Unparseable context (N1C/D): keep all of its
                        // XObjects rather than failing the split.
                        keep_all.insert(context.id);
                        continue;
                    }
                }
            }
        };
        // N6 (0.4.13): the resolved /XObject dictionary as a shared
        // Arc (see the caches above), not a fresh clone per stream.
        let xobjects: Option<Arc<Dictionary>> = match context.dict.get(b"XObject").ok() {
            Some(Object::Reference(xid)) => {
                let xid = *xid;
                if let Some(shared) = xobject_id_cache.get(&xid) {
                    Some(shared.clone())
                } else {
                    #[cfg(test)]
                    bump_xobject_resolve();
                    let arc = resolve_dict(doc, &Object::Reference(xid)).map(Arc::new);
                    if let Some(shared) = &arc {
                        xobject_id_cache.insert(xid, shared.clone());
                    }
                    arc
                }
            }
            Some(_) => {
                let key = Arc::as_ptr(&context.dict) as usize;
                if let Some(shared) = xobject_direct_cache.get(&key) {
                    Some(shared.clone())
                } else {
                    #[cfg(test)]
                    bump_xobject_resolve();
                    let arc = context
                        .dict
                        .get(b"XObject")
                        .ok()
                        .and_then(|obj| resolve_dict(doc, obj))
                        .map(Arc::new);
                    if let Some(shared) = &arc {
                        xobject_direct_cache.insert(key, shared.clone());
                    }
                    arc
                }
            }
            None => None,
        };
        for operation in &content.operations {
            // A Type-3 font selection makes its glyph procedures part
            // of what this context draws (N18).
            if operation.operator == "Tf" {
                if let Some(font_name) = operation
                    .operands
                    .first()
                    .and_then(|obj| obj.as_name().ok())
                {
                    let font_name = font_name.to_vec();
                    enqueue_type3_charprocs(
                        doc,
                        &context,
                        &font_name,
                        &mut worklist,
                        &mut inline_contexts,
                        &mut resources_cache,
                        &mut queued_fonts,
                        &mut queued_glyphs,
                        &visited,
                    )?;
                }
                continue;
            }
            // N11: a tiling pattern is painted only when `scn`/`SCN`
            // names it (any name operand — for uncolored patterns the
            // name follows the color components).
            if operation.operator == "scn" || operation.operator == "SCN" {
                for operand in &operation.operands {
                    if let Ok(name) = operand.as_name() {
                        let name = name.to_vec();
                        enqueue_named_pattern(
                            doc,
                            &context,
                            &name,
                            &mut worklist,
                            &mut inline_contexts,
                            &mut resources_cache,
                            &mut queued_patterns,
                            &mut queued_patterns_by_stream,
                        )?;
                    }
                }
                continue;
            }
            // N11: a soft mask applies only when `gs` selects the
            // ExtGState that carries it.
            if operation.operator == "gs" {
                if let Some(name) = operation
                    .operands
                    .first()
                    .and_then(|obj| obj.as_name().ok())
                {
                    let name = name.to_vec();
                    enqueue_named_smask(
                        doc,
                        &context,
                        &name,
                        &mut worklist,
                        &mut inline_contexts,
                        &mut resources_cache,
                        &mut queued_smasks,
                        &mut queued_smasks_by_stream,
                    )?;
                }
                continue;
            }
            if operation.operator != "Do" {
                continue;
            }
            let Some(name_obj) = operation.operands.first() else {
                continue;
            };
            let Ok(name) = name_obj.as_name() else {
                continue;
            };
            by_context
                .entry(context.id)
                .or_default()
                .insert(name.to_vec());
            // Only a `Do` in the page's own namespace keeps a page-level
            // entry: a same-named entry of a nested form's own
            // /Resources is a different entry and must not (N2 round 2).
            if context.page_scoped {
                used.insert(name.to_vec());
            }
            let Some(xobjects) = &xobjects else {
                continue;
            };
            let Ok(entry) = xobjects.get(name) else {
                continue;
            };
            let entry = entry.clone();
            // A `Do` in another namespace that resolves to the exact
            // object the page dict holds for this name draws that very
            // object, so the page entry is genuinely used too.
            let draws_page_entry = page_xobjects
                .as_ref()
                .and_then(|px| px.get(name).ok())
                .is_some_and(|page_entry| page_entry == &entry);
            if draws_page_entry {
                used.insert(name.to_vec());
            }
            // Only form XObjects have content to recurse into; images
            // and PostScript XObjects are drawn, not parsed.
            match &entry {
                Object::Reference(id) => {
                    // N6: ONE borrowed look-up, and the dedup check
                    // runs on the cheap child-context id BEFORE the
                    // form stream or its context is cloned (the
                    // previous code cloned the stream twice, then
                    // cloned the context, before checking).
                    let is_form = match doc.get_object(*id) {
                        Ok(Object::Stream(form)) => stream_is_form(doc, form),
                        _ => false,
                    };
                    if !is_form {
                        continue;
                    }
                    let cheap_id = match doc.get_object(*id) {
                        Ok(Object::Stream(form)) => {
                            cheap_child_context_id(doc, form, *id, &context)
                        }
                        _ => continue,
                    };
                    if visited.contains(&(*id, cheap_id)) || !queued_forms.insert((*id, cheap_id)) {
                        continue;
                    }
                    let form_context = match doc.get_object(*id) {
                        Ok(Object::Stream(form)) => child_context(
                            doc,
                            form,
                            Some(*id),
                            &context,
                            &mut inline_contexts,
                            &mut resources_cache,
                        ),
                        _ => continue,
                    };
                    push_work(&mut worklist, XObjectWork::Indirect(*id, form_context))?;
                }
                Object::Stream(form) => {
                    if !stream_is_form(doc, form) {
                        continue;
                    }
                    // N6: an inline form is the same entry for every
                    // repeat of this `Do` in this context — queue it
                    // once per (context, name) instead of cloning
                    // the stream + context per operator.
                    if !queued_inline_forms.insert((context.id, name.to_vec())) {
                        continue;
                    }
                    let form_context = child_context(
                        doc,
                        form,
                        None,
                        &context,
                        &mut inline_contexts,
                        &mut resources_cache,
                    );
                    push_work(
                        &mut worklist,
                        XObjectWork::Inline(form.clone(), form_context),
                    )?;
                }
                _ => continue,
            }
        }
    }
    Ok(UsedXObjects {
        page_names: used,
        by_context,
        contexts,
        keep_all,
    })
}

/// The current `/Resources` entry of an owner object (dictionary or
/// stream dictionary), cloned.
fn owner_resources_entry(doc: &Document, owner_id: ObjectId) -> Option<Object> {
    match doc.get_object(owner_id) {
        Ok(Object::Dictionary(dict)) => dict.get(b"Resources").ok().cloned(),
        Ok(Object::Stream(stream)) => stream.dict.get(b"Resources").ok().cloned(),
        _ => None,
    }
}

/// Set the `/Resources` entry of an owner object (dictionary or
/// stream dictionary).
fn set_owner_resources(doc: &mut Document, owner_id: ObjectId, value: Object) {
    match doc.get_object_mut(owner_id) {
        Ok(Object::Dictionary(dict)) => {
            dict.set("Resources", value);
        }
        Ok(Object::Stream(stream)) => {
            stream.dict.set("Resources", value);
        }
        _ => {}
    }
}

/// Prune the `/XObject` entries of one resources dictionary clone,
/// keeping only `used_names`; returns the pruned dictionary when
/// anything was dropped.
fn pruned_resources_dict(
    doc: &Document,
    resources_obj: &Object,
    used_names: &HashSet<Vec<u8>>,
) -> Option<Dictionary> {
    let resources = resolve_dict(doc, resources_obj)?;
    let xobject_obj = resources.get(b"XObject").ok()?.clone();
    let xobjects = resolve_dict(doc, &xobject_obj)?;
    let mut pruned = xobjects.clone();
    let mut changed = false;
    for key in xobjects.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>() {
        if !used_names.contains(&key) {
            pruned.remove(&key);
            changed = true;
        }
    }
    if !changed {
        return None;
    }
    let mut new_resources = resources;
    if pruned.iter().count() == 0 {
        new_resources.remove(b"XObject");
    } else {
        new_resources.set("XObject", Object::Dictionary(pruned));
    }
    Some(new_resources)
}

/// Node budget for the split Type-3 repoint pass
/// (`repoint_fonts_in_resources`): charged ONLY for containers the
/// walk actually enters (a resources dictionary, its `/Font`
/// dictionary, one per font entry) — scalars such as the numbers in
/// a CID `/W` array are never charged, and the walk never enters
/// unrelated dictionaries at all (N2/N3, 0.4.12), so ordinary large
/// font tables cannot spend it. Exhaustion is a typed error
/// ([`EditError::ContentExpansionTooLarge`]), never a silent miss.
const MAX_REPOINT_NODES: usize = 10_000;

fn charge_repoint(budget: &mut usize) -> Result<(), EditError> {
    #[cfg(test)]
    bump_repoint_node();
    if *budget == 0 {
        return Err(EditError::ContentExpansionTooLarge {
            limit: MAX_REPOINT_NODES,
        });
    }
    *budget -= 1;
    Ok(())
}

/// The dictionary of a font (or `/Font`) object without cloning:
/// direct dictionary, stream dictionary, or a reference to either.
fn font_dict_of<'x>(doc: &'x Document, obj: &'x Object) -> Option<&'x Dictionary> {
    match obj {
        Object::Dictionary(dict) => Some(dict),
        Object::Stream(stream) => Some(&stream.dict),
        Object::Reference(id) => match doc.get_object(*id) {
            Ok(Object::Dictionary(dict)) => Some(dict),
            Ok(Object::Stream(stream)) => Some(&stream.dict),
            _ => None,
        },
        _ => None,
    }
}

/// The repoint target of a font object's `/Resources` reference, if
/// it points at a pruned-original id in `map`. Borrowed lookup only —
/// no dictionary is cloned to answer this.
fn font_repoint_target(
    doc: &Document,
    font_obj: &Object,
    map: &HashMap<ObjectId, ObjectId>,
) -> Option<ObjectId> {
    match font_dict_of(doc, font_obj)?.get(b"Resources") {
        Ok(Object::Reference(id)) => map.get(id).copied(),
        _ => None,
    }
}

/// A clone of a font dictionary with `/Resources` rewritten to
/// `new_id` — built ONLY for a font that actually repoints (the
/// budget charge for it already landed in the caller, N2).
fn cloned_font_dict(doc: &Document, font_obj: &Object, new_id: ObjectId) -> Option<Dictionary> {
    let mut dict = font_dict_of(doc, font_obj)?.clone();
    dict.set("Resources", Object::Reference(new_id));
    Some(dict)
}

/// Shared state for one page's pass-2 repoint walk (0.4.13).
/// `skip_indirect` holds indirect font ids that have an `Owner`
/// context in `contexts` or `keep_all` (N1): those fonts are pruned
/// and repointed by passes 1c/2c through their own owner entry, so
/// pass 2 must never rewrite them through the inline-font map —
/// an indirect Type-3 font sharing `/Resources` with an inline one
/// would otherwise lose glyphs drawn only by its own context.
struct FontRepointPass<'a> {
    map: &'a HashMap<ObjectId, ObjectId>,
    skip_indirect: &'a HashSet<ObjectId>,
    contexts: &'a HashMap<ResourceContextId, ResourceContext>,
    by_context: &'a HashMap<ResourceContextId, HashSet<Vec<u8>>>,
    keep_all: &'a HashSet<ResourceContextId>,
}

/// The resource-context id under which `entry` (a font named `name`
/// in a resources dictionary executed in `parent`) enqueues its
/// glyphs — mirroring `enqueue_type3_charprocs`: indirect font →
/// `Owner(id)`; direct font with an indirect `/Resources` →
/// `ResourcesRef(rid)`; direct font with a direct `/Resources` →
/// `InlineKeyed(parent, name)`.
fn font_context_id(
    doc: &Document,
    parent: Option<ResourceContextId>,
    name: &[u8],
    entry: &Object,
) -> Option<ResourceContextId> {
    if let Ok(fid) = entry.as_reference() {
        return Some(ResourceContextId::Owner(fid));
    }
    match font_dict_of(doc, entry).and_then(|d| d.get(b"Resources").ok()) {
        Some(Object::Reference(rid)) => Some(ResourceContextId::ResourcesRef(*rid)),
        Some(_) => parent.map(|p| inline_keyed_id(p, name)),
        None => None,
    }
}

/// Whether `entry` is a DIRECT font dictionary carrying a DIRECT
/// `/Resources` dictionary — the shape pass 2 must prune/repoint in
/// place within the detached parent clone (N4 sibling). Indirect
/// fonts and reference-`/Resources` fonts are handled by the map /
/// owner paths instead.
fn font_has_direct_resources(doc: &Document, entry: &Object) -> bool {
    if entry.as_reference().is_ok() {
        return false;
    }
    matches!(
        font_dict_of(doc, entry).and_then(|d| d.get(b"Resources").ok()),
        Some(Object::Dictionary(_) | Object::Stream(_))
    )
}

/// Prune and repoint, in place inside a detached parent clone, the
/// DIRECT `/Resources` of a direct font entry (N4): the direct
/// dictionary is pruned by the names its glyphs draw (only when
/// the font's context was actually walked and is not keep-all —
/// an unknown parent context answers "leave it", never "prune
/// everything"), then fonts nested inside it are repointed
/// recursively. Sets `dependent` whenever a direct-resources font
/// is encountered: the result may depend on the parent context, so
/// pass-2c result caching must key on it (N2).
#[allow(clippy::too_many_arguments)]
fn prune_direct_font_resources(
    doc: &mut Document,
    font_entry: &mut Object,
    font_ctx: Option<ResourceContextId>,
    pass: &FontRepointPass<'_>,
    budget: &mut usize,
    dependent: &mut bool,
    depth: usize,
) -> Result<bool, EditError> {
    *dependent = true;
    if depth > 32 {
        return Ok(false);
    }
    let font_dict = match font_entry {
        Object::Dictionary(d) => d,
        Object::Stream(s) => &mut s.dict,
        _ => return Ok(false),
    };
    let res_entry = match font_dict.get_mut(b"Resources") {
        Ok(entry) => entry,
        Err(_) => return Ok(false),
    };
    let res_dict = match res_entry {
        Object::Dictionary(d) => d,
        Object::Stream(s) => &mut s.dict,
        _ => return Ok(false),
    };
    let mut changed = false;
    if let Some(ctx) = font_ctx {
        if !pass.keep_all.contains(&ctx) && pass.contexts.contains_key(&ctx) {
            let empty: HashSet<Vec<u8>> = HashSet::new();
            let used = pass.by_context.get(&ctx).unwrap_or(&empty);
            if let Some(pruned) =
                pruned_resources_dict(doc, &Object::Dictionary(res_dict.clone()), used)
            {
                *res_dict = pruned;
                changed = true;
            }
        }
    }
    changed |=
        repoint_fonts_in_resources(doc, res_dict, pass, budget, font_ctx, depth + 1, dependent)?;
    Ok(changed)
}

/// Repoint, inside ONE detached resources dictionary, every font
/// whose `/Resources` is an id in `map` (old → pruned clone) to the
/// mapped clone. Scoped strictly to `/Font` and its font dictionaries
/// (N2): `/Properties`, `/ExtGState`, `/FontDescriptor` and every
/// other entry are never entered, let alone inlined. An indirect
/// `/Font` or font dictionary keeps its indirectness — a changed one
/// is replaced by a NEW object in `doc` and the slot stays a
/// reference; an unchanged one is left byte-identical (its contents
/// are only borrowed-looked-up, never cloned). Returns whether any
/// font was repointed. Scalars are never charged (N3); exhaustion
/// returns the typed budget error instead of silently missing.
/// Indirect fonts in `pass.skip_indirect` are never rewritten here
/// (N1 — passes 1c/2c own them), and direct fonts carrying a direct
/// `/Resources` are pruned/repointed in place inside this detached
/// clone (N4), flagging `dependent` when the outcome may depend on
/// `parent_ctx` (the context this dictionary executes in).
#[allow(clippy::too_many_arguments)]
fn repoint_fonts_in_resources(
    doc: &mut Document,
    resources: &mut Dictionary,
    pass: &FontRepointPass<'_>,
    budget: &mut usize,
    parent_ctx: Option<ResourceContextId>,
    depth: usize,
    dependent: &mut bool,
) -> Result<bool, EditError> {
    charge_repoint(budget)?;
    let font_slot = match resources.get_mut(b"Font") {
        Ok(slot) => slot,
        Err(_) => return Ok(false),
    };
    let taken = std::mem::replace(font_slot, Object::Null);
    match taken {
        Object::Reference(fonts_id) => {
            charge_repoint(budget)?;
            // Inspect phase (borrowed, no clones): which entries
            // repoint, and is the entry an indirect font object or a
            // direct dict? The /Font dictionary itself is cloned
            // only in the apply phase, only if a decision was made.
            struct Decision {
                name: Vec<u8>,
                new_id: Option<ObjectId>,
                indirect: Option<ObjectId>,
                prune_direct: bool,
            }
            let mut decisions: Vec<Decision> = Vec::new();
            let fonts_ref: Option<&Dictionary> = match doc.get_object(fonts_id) {
                Ok(Object::Dictionary(d)) => Some(d),
                Ok(Object::Stream(s)) => Some(&s.dict),
                _ => None,
            };
            if let Some(fonts) = fonts_ref {
                for (name, entry) in fonts.iter() {
                    charge_repoint(budget)?;
                    let indirect = entry.as_reference().ok();
                    // N1 skip: an indirect font with its own Owner
                    // (or keep-all) context is handled by 1c/2c.
                    if let Some(fid) = indirect {
                        if pass.skip_indirect.contains(&fid) {
                            continue;
                        }
                    }
                    if let Some(new_id) = font_repoint_target(doc, entry, pass.map) {
                        decisions.push(Decision {
                            name: name.clone(),
                            new_id: Some(new_id),
                            indirect,
                            prune_direct: false,
                        });
                    } else if font_has_direct_resources(doc, entry) {
                        decisions.push(Decision {
                            name: name.clone(),
                            new_id: None,
                            indirect,
                            prune_direct: true,
                        });
                    }
                }
            }
            if decisions.is_empty() {
                *font_slot = Object::Reference(fonts_id);
                return Ok(false);
            }
            // Apply phase: clone the /Font dict once (only because
            // something under it changed), materialise changed
            // indirect fonts as new objects, store the changed /Font
            // dict as a new object — the slot stays indirect.
            let mut new_fonts: Dictionary = match doc.get_object(fonts_id) {
                Ok(Object::Dictionary(d)) => d.clone(),
                Ok(Object::Stream(s)) => s.dict.clone(),
                _ => {
                    *font_slot = Object::Reference(fonts_id);
                    return Ok(false);
                }
            };
            for decision in decisions {
                let name = decision.name;
                match (decision.new_id, decision.indirect) {
                    (Some(new_id), Some(fid)) => {
                        if let Some(font_dict) =
                            cloned_font_dict(doc, &Object::Reference(fid), new_id)
                        {
                            let nid = doc.add_object(Object::Dictionary(font_dict));
                            new_fonts.set(name, Object::Reference(nid));
                        }
                    }
                    (Some(new_id), None) => {
                        if let Ok(entry) = new_fonts.get_mut(name.as_slice()) {
                            match entry {
                                Object::Dictionary(fd) => {
                                    fd.set("Resources", Object::Reference(new_id));
                                }
                                Object::Stream(stream) => {
                                    stream.dict.set("Resources", Object::Reference(new_id));
                                }
                                _ => {}
                            }
                        }
                    }
                    (None, _) if decision.prune_direct => {
                        if let Ok(entry) = new_fonts.get_mut(name.as_slice()) {
                            let fctx = font_context_id(doc, parent_ctx, &name, entry);
                            prune_direct_font_resources(
                                doc, entry, fctx, pass, budget, dependent, depth,
                            )?;
                        }
                    }
                    _ => {}
                }
            }
            let new_fonts_id = doc.add_object(Object::Dictionary(new_fonts));
            *font_slot = Object::Reference(new_fonts_id);
            Ok(true)
        }
        Object::Dictionary(mut fonts) => {
            let names: Vec<Vec<u8>> = fonts.iter().map(|(k, _)| k.clone()).collect();
            let mut changed = false;
            for name in names {
                charge_repoint(budget)?;
                let (new_id, indirect, prune_direct) = match fonts.get(name.as_slice()) {
                    Ok(entry) => {
                        let indirect = entry.as_reference().ok();
                        // N1 skip (see the indirect branch above).
                        if let Some(fid) = indirect {
                            if pass.skip_indirect.contains(&fid) {
                                continue;
                            }
                        }
                        let target = font_repoint_target(doc, entry, pass.map);
                        let prune_direct =
                            target.is_none() && font_has_direct_resources(doc, entry);
                        (target, indirect, prune_direct)
                    }
                    Err(_) => continue,
                };
                if new_id.is_none() && !prune_direct {
                    continue;
                }
                match (new_id, indirect) {
                    (Some(new_id), Some(fid)) => {
                        changed = true;
                        if let Some(font_dict) =
                            cloned_font_dict(doc, &Object::Reference(fid), new_id)
                        {
                            let nid = doc.add_object(Object::Dictionary(font_dict));
                            fonts.set(name.clone(), Object::Reference(nid));
                        }
                    }
                    (Some(new_id), None) => {
                        changed = true;
                        if let Ok(entry) = fonts.get_mut(name.as_slice()) {
                            match entry {
                                Object::Dictionary(fd) => {
                                    fd.set("Resources", Object::Reference(new_id));
                                }
                                Object::Stream(stream) => {
                                    stream.dict.set("Resources", Object::Reference(new_id));
                                }
                                _ => {}
                            }
                        }
                    }
                    (None, _) if prune_direct => {
                        if let Ok(entry) = fonts.get_mut(name.as_slice()) {
                            let fctx = font_context_id(doc, parent_ctx, &name, entry);
                            changed |= prune_direct_font_resources(
                                doc, entry, fctx, pass, budget, dependent, depth,
                            )?;
                        }
                    }
                    _ => {}
                }
            }
            *font_slot = Object::Dictionary(fonts);
            Ok(changed)
        }
        other => {
            *font_slot = other;
            Ok(false)
        }
    }
}

/// Repoint fonts in a detached clone of one resources entry: clones
/// the entry's dictionary (shallow — references stay references),
/// runs [`repoint_fonts_in_resources`], and returns the clone only
/// when something changed. The caller installs it (in place when the
/// entry is an owned clone, as a fresh object otherwise, or direct
/// when the entry was direct) — a shared original is never mutated.
fn repointed_resources_dict(
    doc: &mut Document,
    entry: &Object,
    pass: &FontRepointPass<'_>,
    budget: &mut usize,
    parent_ctx: Option<ResourceContextId>,
) -> Result<(Option<Dictionary>, bool), EditError> {
    let Some(mut detached) = resolve_dict(doc, entry) else {
        return Ok((None, false));
    };
    let mut dependent = false;
    let changed = repoint_fonts_in_resources(
        doc,
        &mut detached,
        pass,
        budget,
        parent_ctx,
        0,
        &mut dependent,
    )?;
    if changed {
        Ok((Some(detached), dependent))
    } else {
        Ok((None, dependent))
    }
}

/// Get-or-create the pruned clone of resources object `rid` for one
/// used-name set (N6 cache): identical (rid, used-set) pairs reuse
/// the SAME new object id instead of copying the dictionary once per
/// owner context. Cache hits charge no clone at all — the caller
/// checks the cache before `pruned_resources_dict` runs. Returns
/// `None` when nothing would be pruned (no `/XObject`, or every name
/// still used); the new id is recorded in `owned` (a clone WE created
/// this pass, safe to repoint in place later).
#[allow(clippy::too_many_arguments)]
fn get_pruned_clone_id(
    doc: &mut Document,
    cache: &mut HashMap<(ObjectId, Vec<Vec<u8>>), Option<ObjectId>>,
    owned: &mut HashSet<ObjectId>,
    rid: ObjectId,
    used_names: &HashSet<Vec<u8>>,
) -> Option<ObjectId> {
    let mut sorted: Vec<Vec<u8>> = used_names.iter().cloned().collect();
    sorted.sort();
    let key = (rid, sorted);
    if let Some(cached) = cache.get(&key) {
        return *cached;
    }
    #[cfg(test)]
    bump_prune_compute();
    // N6 (0.4.13): cache the negative result too — a "nothing to
    // prune" answer recomputed per form cloned the /XObject dict
    // per owner sharing one resources object.
    let Some(pruned) = pruned_resources_dict(doc, &Object::Reference(rid), used_names) else {
        cache.insert(key, None);
        return None;
    };
    let new_id = doc.add_object(Object::Dictionary(pruned));
    owned.insert(new_id);
    cache.insert(key, Some(new_id));
    Some(new_id)
}

/// Drop `/XObject` entries of one kept page that the page never draws
/// (content, nested forms, Type-3 CharProcs and annotation appearances
/// — see [`used_xobject_names`]), including entries reachable only
/// through a kept form's own shared `/Resources` (per-context pruning,
/// N2). A `/Resources` dict shared with other pages is cloned (as a
/// fresh object when indirect) before pruning, so other pages keep
/// their own view; the caller's prune then removes the dropped
/// scans/forms for good.
fn prune_unused_page_xobjects(
    doc: &mut Document,
    page_id: ObjectId,
    path: &Path,
) -> Result<(), EditError> {
    let resources_obj = match doc.get_dictionary(page_id) {
        Ok(dict) => dict.get(b"Resources").ok().cloned(),
        Err(_) => None,
    };
    let resources = resources_obj
        .as_ref()
        .and_then(|obj| resolve_dict(doc, obj))
        .unwrap_or_default();
    let used = used_xobject_names(doc, page_id, path, &resources)?;
    // Two-pass structure (0.4.12 N4/N7): pass 1 computes ONE
    // old-resources-id → pruned-clone-id map (plus per-owner pruned
    // clones, cached by (resources id, used names) — N6) and installs
    // them; pass 2 repoints fonts inside each installed resources
    // dictionary ONCE against that map. The pre-0.4.12 code repointed
    // inside the per-context loop (quadratic, and order-dependent
    // for owners sharing a font's /Resources).
    //
    // Keep-all (N1): a context in `used.keep_all` (undecodable or
    // unparseable content, including the page itself) is never pruned
    // and never repointed — its fonts keep pointing at the original
    // shared resources, exactly as before this pass existed.
    let page_keep_all = used.keep_all.contains(&ResourceContextId::Page);
    let empty_names: HashSet<Vec<u8>> = HashSet::new();
    let mut context_ids: Vec<ResourceContextId> = used.contexts.keys().copied().collect();
    context_ids.sort_by_key(|id| format!("{id:?}"));
    let mut pruned_cache: HashMap<(ObjectId, Vec<Vec<u8>>), Option<ObjectId>> = HashMap::new();
    let mut owned_clones: HashSet<ObjectId> = HashSet::new();
    let mut target_map: HashMap<ObjectId, ObjectId> = HashMap::new();

    // Pass 1a: page-level pruning (skipped for a keep-all page).
    let mut page_owned = matches!(resources_obj, Some(Object::Dictionary(_)));
    if !page_keep_all {
        if let Some(entry) = &resources_obj {
            match entry {
                Object::Reference(rid) => {
                    if let Some(new_id) = get_pruned_clone_id(
                        doc,
                        &mut pruned_cache,
                        &mut owned_clones,
                        *rid,
                        &used.page_names,
                    ) {
                        if let Ok(page) = doc.get_dictionary_mut(page_id) {
                            page.set("Resources", Object::Reference(new_id));
                        }
                        page_owned = true;
                    }
                }
                _ => {
                    if let Some(new_resources) = pruned_resources_dict(doc, entry, &used.page_names)
                    {
                        if let Ok(page) = doc.get_dictionary_mut(page_id) {
                            page.set("Resources", Object::Dictionary(new_resources));
                        }
                        page_owned = true;
                    }
                }
            }
        }
    }
    // Pass 1b: inline Type-3 font contexts (no owner object) whose
    // /Resources is an indirect object `rid`: prune a clone of `rid`
    // by the names its glyphs draw and record rid → clone. Fonts
    // pointing at `rid` are repointed to the clone in pass 2 — the
    // shared original is never mutated (other kept pages may resolve
    // the same glyphs with different used names).
    for context_id in &context_ids {
        if used.keep_all.contains(context_id) {
            continue;
        }
        let Some(context) = used.contexts.get(context_id) else {
            continue;
        };
        if context.page_scoped || context.owner.is_some() {
            continue;
        }
        if let Some(Object::Reference(rid)) = &context.resources_obj {
            let used_names = used.by_context.get(context_id).unwrap_or(&empty_names);
            if let Some(new_id) =
                get_pruned_clone_id(doc, &mut pruned_cache, &mut owned_clones, *rid, used_names)
            {
                target_map.insert(*rid, new_id);
            }
        }
    }
    // Pass 1c: owner contexts (form/glyph/font streams and font
    // objects): prune the owner's own /Resources entry by the names
    // drawn in that context, installing a cached shared clone when
    // the entry is indirect (N6).
    for context_id in &context_ids {
        if used.keep_all.contains(context_id) {
            continue;
        }
        let Some(context) = used.contexts.get(context_id) else {
            continue;
        };
        if context.page_scoped {
            continue;
        }
        let Some(owner_id) = context.owner else {
            continue;
        };
        if context.resources_obj.is_none() {
            continue;
        }
        let Some(current_entry) = owner_resources_entry(doc, owner_id) else {
            continue;
        };
        let used_names = used.by_context.get(context_id).unwrap_or(&empty_names);
        match &current_entry {
            Object::Reference(rid) => {
                if let Some(new_id) =
                    get_pruned_clone_id(doc, &mut pruned_cache, &mut owned_clones, *rid, used_names)
                {
                    set_owner_resources(doc, owner_id, Object::Reference(new_id));
                }
            }
            _ => {
                if let Some(new_resources) = pruned_resources_dict(doc, &current_entry, used_names)
                {
                    set_owner_resources(doc, owner_id, Object::Dictionary(new_resources));
                }
            }
        }
    }
    // Pass-2 entry conditions (0.4.13 N4): the map is non-empty, or
    // a direct inline-font /Resources needs pruning in place even
    // though nothing indirect was pruned.
    let mut direct_need = false;
    for context_id in &context_ids {
        if used.keep_all.contains(context_id) {
            continue;
        }
        if let ResourceContextId::InlineKeyed(_) = context_id {
            if let Some(res_obj) = used
                .contexts
                .get(context_id)
                .and_then(|c| c.resources_obj.as_ref())
            {
                if matches!(res_obj, Object::Dictionary(_) | Object::Stream(_)) {
                    let used_names = used.by_context.get(context_id).unwrap_or(&empty_names);
                    if pruned_resources_dict(doc, res_obj, used_names).is_some() {
                        direct_need = true;
                        break;
                    }
                }
            }
        }
    }
    if target_map.is_empty() && !direct_need {
        return Ok(());
    }
    // N4 extension: every non-keep-all inline-font indirect
    // /Resources (a `ResourcesRef` context) that needed no pruning
    // still gets a clone and a map entry, so fonts nested inside it
    // are entered in 2a and the inline font holding it follows the
    // map in 2b/2c. The map itself is the visited set: each such
    // resources id is cloned once.
    for context_id in &context_ids {
        if used.keep_all.contains(context_id) {
            continue;
        }
        if let ResourceContextId::ResourcesRef(rid) = context_id {
            if target_map.contains_key(rid) {
                continue;
            }
            if let Some(dict) = resolve_dict(doc, &Object::Reference(*rid)) {
                let new_id = doc.add_object(Object::Dictionary(dict));
                owned_clones.insert(new_id);
                target_map.insert(*rid, new_id);
            }
        }
    }
    // N1: indirect fonts with an Owner (or keep-all) context are
    // owned by passes 1c/2c — never rewrite them through this map.
    let mut skip_indirect: HashSet<ObjectId> = HashSet::new();
    for ctx_id in used.contexts.keys().chain(used.keep_all.iter()) {
        if let ResourceContextId::Owner(fid) = ctx_id {
            skip_indirect.insert(*fid);
        }
    }
    let pass = FontRepointPass {
        map: &target_map,
        skip_indirect: &skip_indirect,
        contexts: &used.contexts,
        by_context: &used.by_context,
        keep_all: &used.keep_all,
    };
    // Pass 2: repoint fonts against the ONE map, once per installed
    // resources dictionary (N4). Shared across the whole pass — one
    // budget for the page's prune, not a fresh one per owner.
    let mut budget = repoint_node_budget();
    // N2/N6 (0.4.13): results keyed by (resources id, parent
    // context); a parent-independent result is also stored under a
    // `None` parent so every later owner sharing that resources id
    // reuses it without re-walking (or re-charging) it.
    let mut pass2_cache: HashMap<(ObjectId, Option<ResourceContextId>), Option<ObjectId>> =
        HashMap::new();
    // 2a: the pruned clones themselves — a font inside clone C whose
    // /Resources is a mapped original (including C's own original,
    // the self-reference cycle) must follow the map.
    let mut clone_pairs: Vec<(ObjectId, ObjectId)> =
        target_map.iter().map(|(orig, new)| (*new, *orig)).collect();
    clone_pairs.sort();
    clone_pairs.dedup();
    for (new_id, orig_id) in clone_pairs {
        let parent_ctx = ResourceContextId::ResourcesRef(orig_id);
        let (detached, dependent) = repointed_resources_dict(
            doc,
            &Object::Reference(new_id),
            &pass,
            &mut budget,
            Some(parent_ctx),
        )?;
        if let Some(detached) = detached {
            if let Ok(obj) = doc.get_object_mut(new_id) {
                *obj = Object::Dictionary(detached);
            }
        }
        pass2_cache.insert((new_id, Some(parent_ctx)), Some(new_id));
        if !dependent {
            pass2_cache.insert((new_id, None), Some(new_id));
        }
    }
    // 2b: the page (unless keep-all, N1). Page-level pruning may not
    // have cloned the page resources (nothing dropped at page level);
    // make this page own its resources object first so the shared
    // original is never mutated for other kept pages.
    if !page_keep_all {
        let mut current = doc
            .get_dictionary(page_id)
            .and_then(|page| page.get(b"Resources").cloned())
            .ok();
        if let Some(Object::Reference(pid)) = &current {
            if !page_owned && !owned_clones.contains(pid) {
                if let Ok(original) = doc.get_object(*pid).cloned() {
                    let owned_id = doc.add_object(original);
                    owned_clones.insert(owned_id);
                    if let Ok(page) = doc.get_dictionary_mut(page_id) {
                        page.set("Resources", Object::Reference(owned_id));
                    }
                    current = Some(Object::Reference(owned_id));
                }
            }
        }
        match &current {
            Some(Object::Reference(pid)) => {
                let pid = *pid;
                // N2/N6 cache: a parent-independent walk of this id
                // in 2a already repointed it — do not charge again.
                let cached = pass2_cache
                    .get(&(pid, Some(ResourceContextId::Page)))
                    .or_else(|| pass2_cache.get(&(pid, None)));
                if cached.is_none() {
                    let (detached, dependent) = repointed_resources_dict(
                        doc,
                        &Object::Reference(pid),
                        &pass,
                        &mut budget,
                        Some(ResourceContextId::Page),
                    )?;
                    if let Some(detached) = detached {
                        if let Ok(obj) = doc.get_object_mut(pid) {
                            *obj = Object::Dictionary(detached);
                        }
                    }
                    pass2_cache.insert((pid, Some(ResourceContextId::Page)), Some(pid));
                    if !dependent {
                        pass2_cache.insert((pid, None), Some(pid));
                    }
                }
            }
            Some(Object::Dictionary(_)) => {
                if let Some(entry) = &current {
                    let (detached, _dependent) = repointed_resources_dict(
                        doc,
                        entry,
                        &pass,
                        &mut budget,
                        Some(ResourceContextId::Page),
                    )?;
                    if let Some(detached) = detached {
                        if let Ok(page) = doc.get_dictionary_mut(page_id) {
                            page.set("Resources", Object::Dictionary(detached));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    // 2c: every owner object once (N4/N7) — including owners whose
    // installed entry is a clone that embeds a font pointing at a
    // mapped original, and owners still pointing at a mapped
    // original because pass 1 found nothing to prune for them (their
    // detached clone becomes a fresh object; the original is never
    // mutated). Keep-all owners are skipped entirely (N1).
    let mut keep_all_owners: HashSet<ObjectId> = HashSet::new();
    for (context_id, context) in &used.contexts {
        if used.keep_all.contains(context_id) {
            if let Some(owner_id) = context.owner {
                keep_all_owners.insert(owner_id);
            }
        }
    }
    let mut owner_ids: Vec<ObjectId> = used
        .contexts
        .values()
        .filter(|ctx| !ctx.page_scoped)
        .filter_map(|ctx| ctx.owner)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    owner_ids.sort();
    // Deterministic parent context per owner (first in sorted
    // context order) for direct-font lookups and cache keys (N4/N2).
    let mut owner_parent: HashMap<ObjectId, ResourceContextId> = HashMap::new();
    for ctx_id in &context_ids {
        if let Some(ctx) = used.contexts.get(ctx_id) {
            if let Some(owner_id) = ctx.owner {
                owner_parent.entry(owner_id).or_insert(*ctx_id);
            }
        }
    }
    for owner_id in owner_ids {
        if keep_all_owners.contains(&owner_id) {
            continue;
        }
        let Some(current_entry) = owner_resources_entry(doc, owner_id) else {
            continue;
        };
        let parent_ctx = owner_parent.get(&owner_id).copied();
        match &current_entry {
            Object::Reference(id) => {
                let id = *id;
                // N2/N6: a cached result for this resources id —
                // exact parent, or any parent when the walk was
                // parent-independent — is installed without
                // re-walking or re-charging the shared dictionary.
                let cached = pass2_cache
                    .get(&(id, parent_ctx))
                    .or_else(|| pass2_cache.get(&(id, None)))
                    .copied();
                if let Some(cached) = cached {
                    if let Some(nid) = cached {
                        if nid != id {
                            set_owner_resources(doc, owner_id, Object::Reference(nid));
                        }
                    }
                    continue;
                }
                let (detached, dependent) =
                    repointed_resources_dict(doc, &current_entry, &pass, &mut budget, parent_ctx)?;
                let result = match detached {
                    Some(detached) if owned_clones.contains(&id) => {
                        if let Ok(obj) = doc.get_object_mut(id) {
                            *obj = Object::Dictionary(detached);
                        }
                        Some(id)
                    }
                    Some(detached) => {
                        let nid = doc.add_object(Object::Dictionary(detached));
                        owned_clones.insert(nid);
                        set_owner_resources(doc, owner_id, Object::Reference(nid));
                        Some(nid)
                    }
                    None => None,
                };
                pass2_cache.insert((id, parent_ctx), result);
                if !dependent {
                    pass2_cache.insert((id, None), result);
                }
            }
            _ => {
                let (detached, _dependent) =
                    repointed_resources_dict(doc, &current_entry, &pass, &mut budget, parent_ctx)?;
                if let Some(detached) = detached {
                    set_owner_resources(doc, owner_id, Object::Dictionary(detached));
                }
            }
        }
    }
    Ok(())
}

/// Rebuild a flat page tree whose kids are `ordered_ids` in that exact
/// order, re-parent every page to it, and point the catalog `/Pages` at it.
/// Unwanted pages and the old intermediate nodes become unreachable and are
/// pruned by the caller.
fn rebuild_page_tree_in_order(
    doc: &mut Document,
    path: &Path,
    ordered_ids: &[ObjectId],
) -> Result<(), EditError> {
    for page_id in ordered_ids {
        materialise_inherited_page_attrs(doc, *page_id);
    }
    let mut pages_node = Dictionary::new();
    pages_node.set("Type", Object::Name(b"Pages".to_vec()));
    pages_node.set(
        "Kids",
        Object::Array(
            ordered_ids
                .iter()
                .map(|id| Object::Reference(*id))
                .collect(),
        ),
    );
    pages_node.set("Count", Object::Integer(ordered_ids.len() as i64));
    let pages_id = doc.add_object(Object::Dictionary(pages_node));
    for page_id in ordered_ids {
        if let Ok(dict) = doc.get_dictionary_mut(*page_id) {
            dict.set("Parent", Object::Reference(pages_id));
        }
    }
    let catalog_id = doc
        .trailer
        .get(b"Root")
        .and_then(Object::as_reference)
        .map_err(|e| EditError::Parse {
            path: path.to_path_buf(),
            source: e,
        })?;
    let catalog = doc
        .get_dictionary_mut(catalog_id)
        .map_err(|e| EditError::Parse {
            path: path.to_path_buf(),
            source: e,
        })?;
    catalog.set("Pages", Object::Reference(pages_id));
    Ok(())
}

/// Extract the pages named by `ranges` (1-based, e.g. `1-3,7,9-`) from
/// `input` into `out`, optionally rotating the kept pages by `rotate`
/// degrees (90, 180 or 270).
///
/// # Limits
///
/// The document outline is dropped because its destinations may point at
/// removed pages, as are AcroForm fields, annotations and catalog entries
/// (`/StructTreeRoot`, `/OpenAction`, `/Dests`) referencing removed pages.
/// Page-level `/XObject` entries that kept pages do not draw are also
/// pruned (including from a shared `/Resources` and from the
/// `/Resources` of nested forms, Type-3 glyphs, annotation
/// appearances, tiling patterns and soft-mask groups), so removed pages'
/// annotations/form fields (including values) and undrawn `/XObject`s
/// are not reachable from the kept pages — except in a keep-all context
/// (content that could not be decoded or parsed), where every
/// `/XObject` is deliberately kept and a removed page's entry may
/// remain reachable. Other resource categories in
/// a shared `/Resources` (`/Pattern`, `/Shading`, `/ExtGState`, fonts,
/// ...) are NOT pruned, so content held only there may still be
/// recoverable from the output. Kept pages are
/// emitted in the order requested by the
/// spec (so `2,1` puts page 2 first); duplicate pages are collapsed,
/// keeping the first occurrence (see [`parse_page_range`]). Annotations on
/// kept pages are preserved as-is.
pub fn split(
    input: &Path,
    ranges: &str,
    out: &Path,
    rotate: Option<i32>,
) -> Result<SplitReport, EditError> {
    let rotate_degrees = match rotate {
        Some(degrees) => Some(validate_degrees(degrees)?),
        None => None,
    };
    let mut doc = load(input)?;
    let total = doc.get_pages().len();
    if total == 0 {
        return Err(EditError::NoPages {
            path: input.to_path_buf(),
        });
    }
    let pages = parse_page_range(ranges, total)?;
    if let Some(degrees) = rotate_degrees {
        apply_rotation(&mut doc, input, &pages, degrees)?;
    }
    // Rebuild the page tree with the kept pages in the requested order
    // (deleting unwanted pages would always leave ascending document
    // order, disagreeing with the report).
    let page_map = doc.get_pages();
    let mut ordered_ids: Vec<ObjectId> = Vec::with_capacity(pages.len());
    for page_no in &pages {
        match page_map.get(&(*page_no as u32)) {
            Some(page_id) => ordered_ids.push(*page_id),
            None => {
                return Err(EditError::PageRangeOutOfRange {
                    token: page_no.to_string(),
                    page_count: total,
                });
            }
        }
    }
    let removed_pages: HashSet<ObjectId> = page_map
        .values()
        .copied()
        .filter(|id| !ordered_ids.contains(id))
        .collect();
    rebuild_page_tree_in_order(&mut doc, input, &ordered_ids)?;
    // Kept pages must not retain XObjects only removed pages draw,
    // through a shared `/Resources` dict (or their own): drop every
    // `/XObject` name the kept page never draws. A context whose
    // content cannot be decoded/parsed keeps all its XObjects
    // instead of failing the split (N1; lopdf panics and budget
    // exhaustion still fail typed). Skipped entirely when
    // nothing was removed (no leak to fix; keep-all splits keep their
    // previous behaviour for exotic content).
    if !removed_pages.is_empty() {
        for page_id in &ordered_ids {
            prune_unused_page_xobjects(&mut doc, *page_id, input)?;
        }
    }
    // Nothing may still reach a removed page (AcroForm fields, struct
    // tree, open action, link destinations, ...); the prune below then
    // drops the removed pages and their (now-unreachable) content streams.
    strip_split_leftovers(&mut doc, &removed_pages);
    doc.prune_objects();
    doc.renumber_objects();
    save(&mut doc, out)?;
    Ok(SplitReport {
        output: out.to_path_buf(),
        page_count: pages.len(),
        pages,
    })
}

/// Rotate the selected pages of `input` by `degrees` into `out`.
///
/// `degrees` must be 90, 180 or 270; it is added to any existing `/Rotate`
/// (including an inherited one) modulo 360. `pages = None` rotates every
/// page; otherwise `pages` is a 1-based range spec such as `1-3,7`.
///
/// # Limits
///
/// Only the page `/Rotate` flag changes; page content, annotations and
/// `/MediaBox` are untouched, so viewers handle the visual rotation.
pub fn rotate(
    input: &Path,
    pages: Option<&str>,
    degrees: i32,
    out: &Path,
) -> Result<RotateReport, EditError> {
    let degrees = validate_degrees(degrees)?;
    let mut doc = load(input)?;
    let total = doc.get_pages().len();
    if total == 0 {
        return Err(EditError::NoPages {
            path: input.to_path_buf(),
        });
    }
    let selected = match pages {
        Some(spec) => parse_page_range(spec, total)?,
        None => (1..=total).collect(),
    };
    apply_rotation(&mut doc, input, &selected, degrees)?;
    save(&mut doc, out)?;
    Ok(RotateReport {
        output: out.to_path_buf(),
        page_count: total,
        pages: selected,
        degrees,
    })
}

/// Resolve an object (inline dict, reference to a dict, or stream dict) to
/// a cloned [`Dictionary`]; `None` for anything else.
pub(crate) fn resolve_dict(doc: &Document, obj: &Object) -> Option<Dictionary> {
    match obj {
        Object::Dictionary(dict) => Some(dict.clone()),
        Object::Stream(stream) => Some(stream.dict.clone()),
        Object::Reference(id) => doc.get_dictionary(*id).ok().cloned(),
        _ => None,
    }
}

/// Format a finite PDF number compactly (4 decimal places, no `-0`).
pub(crate) fn fmt_num(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    let text = format!("{value:.4}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text == "-0" || text.is_empty() {
        "0".to_string()
    } else {
        text.to_string()
    }
}

/// Map one char to its WinAnsiEncoding byte, if it has one.
pub(crate) fn winansi_byte(c: char) -> Option<u8> {
    let code = c as u32;
    if code < 128 {
        // WinAnsiEncoding maps the ASCII range to itself, including
        // \t (0x09), \n (0x0A) and \r (0x0D): preserving them matters for
        // multi-line field values, which must round-trip byte-for-byte.
        return Some(code as u8);
    }
    if (160..=255).contains(&code) {
        return Some(code as u8);
    }
    // PDF WinAnsiEncoding 0x80..=0x9F repertoire (undefined slots omitted).
    Some(match c {
        '\u{20AC}' => 0x80, // Euro
        '\u{201A}' => 0x82, // single low-9 quote
        '\u{0192}' => 0x83, // florin
        '\u{201E}' => 0x84, // double low-9 quote
        '\u{2026}' => 0x85, // ellipsis
        '\u{2020}' => 0x86, // dagger
        '\u{2021}' => 0x87, // double dagger
        '\u{02C6}' => 0x88, // modifier circumflex
        '\u{2030}' => 0x89, // per mille
        '\u{0160}' => 0x8A, // S caron
        '\u{2039}' => 0x8B, // single left angle quote
        '\u{0152}' => 0x8C, // OE ligature
        '\u{017D}' => 0x8E, // Z caron
        '\u{2018}' => 0x91, // left single quote
        '\u{2019}' => 0x92, // right single quote
        '\u{201C}' => 0x93, // left double quote
        '\u{201D}' => 0x94, // right double quote
        '\u{2022}' => 0x95, // bullet
        '\u{2013}' => 0x96, // en dash
        '\u{2014}' => 0x97, // em dash
        '\u{02DC}' => 0x98, // small tilde
        '\u{2122}' => 0x99, // trademark
        '\u{0161}' => 0x9A, // s caron
        '\u{203A}' => 0x9B, // single right angle quote
        '\u{0153}' => 0x9C, // oe ligature
        '\u{017E}' => 0x9E, // z caron
        '\u{0178}' => 0x9F, // Y diaeresis
        _ => return None,
    })
}

/// Map text to WinAnsi bytes (base-14 font encoding): ASCII as-is, Latin-1
/// supplement as single bytes, the WinAnsi 0x80–0x9F punctuation repertoire
/// mapped to its bytes, everything else `?`. Used only for drawing
/// with base-14 fonts; `/V` values keep full Unicode via [`encode_pdf_text`].
pub(crate) fn winansi_bytes(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| winansi_byte(c).unwrap_or(b'?'))
        .collect()
}

/// Escape bytes as a PDF literal-string body (no surrounding parens):
/// parens/backslash escaped, non-printable/high bytes as octal escapes.
pub(crate) fn escape_pdf_literal(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 2);
    for &byte in bytes {
        match byte {
            b'(' | b')' | b'\\' => {
                out.push(b'\\');
                out.push(byte);
            }
            32..=126 => out.push(byte),
            _ => out.extend_from_slice(format!("\\{byte:03o}").as_bytes()),
        }
    }
    out
}

/// Encode a PDF text string object: literal ASCII/Latin-1 when every char
/// is WinAnsi-representable as a single byte, else UTF-16BE with BOM as a
/// hex string (the PDF-standard form every reader decodes correctly).
///
/// The literal branch stores the RAW WinAnsi bytes: lopdf's writer escapes
/// `\`, `(` and `\r` itself when serialising a `Literal` string, so
/// pre-escaping here (see [`escape_pdf_literal`], which is only correct for
/// hand-built content streams) would double-escape the stored value.
pub(crate) fn encode_pdf_text(text: &str) -> Object {
    // Literal only when every char is representable in PDFDocEncoding
    // with the byte equal to its code point: ASCII printable, \t/\n/\r,
    // and the Latin-1 range minus U+00A0 (byte 0xA0 is the Euro sign in
    // PDFDocEncoding, not NBSP) and U+00AD (0xAD is undefined there).
    // Controls (0x00-0x1F except \t/\n/\r, and 0x7F-0x9F) have no such
    // PDFDocEncoding byte either, so they take the UTF-16 branch (N17).
    if text.chars().all(|c| {
        let code = c as u32;
        matches!(code, 0x09 | 0x0A | 0x0D | 0x20..=0x7E | 0xA1..=0xAC | 0xAE..=0xFF)
    }) {
        Object::String(winansi_bytes(text), lopdf::StringFormat::Literal)
    } else {
        let mut bytes = vec![0xFE, 0xFF];
        for unit in text.encode_utf16() {
            bytes.push((unit >> 8) as u8);
            bytes.push(unit as u8);
        }
        Object::String(bytes, lopdf::StringFormat::Hexadecimal)
    }
}

/// Decode PDF text-string bytes (UTF-16BE with BOM, else PDFDocEncoding
/// approximated as Latin-1, which agrees for ASCII and the Latin-1 range).
pub(crate) fn decode_pdf_text(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        bytes.iter().map(|&b| b as char).collect()
    }
}

/// Clone a page's `/Resources` (materialising inherited attrs first), or an
/// empty dict when absent.
pub(crate) fn page_resources(doc: &Document, page_id: ObjectId) -> Dictionary {
    let Ok(dict) = doc.get_dictionary(page_id) else {
        return Dictionary::new();
    };
    match dict.get(b"Resources") {
        Ok(obj) => resolve_dict(doc, obj).unwrap_or_default(),
        Err(_) => Dictionary::new(),
    }
}

/// Validate opacity in 0..=1 (finite).
pub(crate) fn validate_opacity(opacity: f64) -> Result<f64, EditError> {
    if opacity.is_finite() && (0.0..=1.0).contains(&opacity) {
        Ok(opacity)
    } else {
        Err(EditError::InvalidOpacity { opacity })
    }
}

/// Create (and optionally compress) a stream object in `doc`; returns its id.
pub(crate) fn add_stream_object(
    doc: &mut Document,
    dict: Dictionary,
    content: Vec<u8>,
) -> ObjectId {
    let mut stream = lopdf::Stream::new(dict, content);
    // Compression is best-effort: uncompressed streams are equally valid.
    let _ = stream.compress();
    doc.add_object(Object::Stream(stream))
}

/// Insert `value` under `name` in the page resource category dict
/// (`Font`, `XObject`, `ExtGState`, ...), creating category dicts as needed.
pub(crate) fn add_page_resource(
    doc: &mut Document,
    page_id: ObjectId,
    category: &str,
    name: &[u8],
    value: Object,
) {
    materialise_inherited_page_attrs(doc, page_id);
    let mut resources = page_resources(doc, page_id);
    let mut sub = resources
        .get(category.as_bytes())
        .ok()
        .and_then(|obj| resolve_dict(doc, obj))
        .unwrap_or_default();
    sub.set(name, value);
    resources.set(category, Object::Dictionary(sub));
    if let Ok(page) = doc.get_dictionary_mut(page_id) {
        page.set("Resources", Object::Dictionary(resources));
    }
}

/// Read a page resource-category entry back (cloned resolution).
pub(crate) fn get_page_resource(
    doc: &Document,
    page_id: ObjectId,
    category: &str,
    name: &[u8],
) -> Option<Object> {
    let resources = page_resources(doc, page_id);
    let sub = resources
        .get(category.as_bytes())
        .ok()
        .and_then(|obj| resolve_dict(doc, obj))?;
    sub.get(name).ok().cloned()
}

/// Flatten a `/Contents` value into stream references (used by
/// [`add_page_content`]): indirect references to arrays are resolved and
/// spliced recursively (depth-bounded), and inline stream objects
/// (top-level or inside an array) are materialised into their own objects
/// so nothing is lost and no array-of-reference-to-array is ever built.
///
/// `remaining` is a countable per-page budget decremented on EVERY visit
/// (array or leaf), and expansion fails with
/// [`EditError::ContentExpansionTooLarge`] as soon as it is exhausted.
/// Counting visits (not just produced refs) is what bounds the work on a
/// DAG of shared arrays, where the same array object is reached
/// exponentially many times: traversal stops after at most `limit` steps
/// instead of multiplying. (Deduping repeated array expansions cannot
/// help on its own — the flattened output itself is exponential — so the
/// budget is the bound; within-budget sharing still expands faithfully.)
fn expand_content_refs(
    doc: &mut Document,
    obj: &Object,
    out: &mut Vec<Object>,
    depth: usize,
    remaining: &mut usize,
    limit: usize,
) -> Result<(), EditError> {
    fn expand_inner(
        doc: &mut Document,
        obj: &Object,
        out: &mut Vec<Object>,
        depth: usize,
        remaining: &mut usize,
        limit: usize,
        active: &mut HashSet<ObjectId>,
    ) -> Result<(), EditError> {
        // Depth exhaustion is a typed budget error, never a silent
        // stop (N16): a cyclic contents array used to end expansion
        // here and report success with ~129 copies of the content.
        if depth > MAX_OBJECT_DEPTH {
            return Err(EditError::ContentExpansionTooLarge { limit });
        }
        if *remaining == 0 {
            return Err(EditError::ContentExpansionTooLarge { limit });
        }
        *remaining -= 1;
        match obj {
            Object::Reference(id) => match doc.get_object(*id).cloned() {
                Ok(Object::Array(items)) => {
                    // Track arrays on the active path: re-entering
                    // the same array object is a cycle and must
                    // error, not expand until the depth limit (N16).
                    // Sibling repeats of a shared array stay legal —
                    // the id leaves the set when the visit returns.
                    if !active.insert(*id) {
                        return Err(EditError::ContentExpansionTooLarge { limit });
                    }
                    let mut result = Ok(());
                    for item in &items {
                        result = expand_inner(doc, item, out, depth + 1, remaining, limit, active);
                        if result.is_err() {
                            break;
                        }
                    }
                    active.remove(id);
                    result
                }
                _ => {
                    out.push(Object::Reference(*id));
                    Ok(())
                }
            },
            Object::Array(items) => {
                let items = items.clone();
                for item in &items {
                    expand_inner(doc, item, out, depth + 1, remaining, limit, active)?;
                }
                Ok(())
            }
            Object::Stream(_) => {
                let stream_obj = obj.clone();
                let id = doc.add_object(stream_obj);
                out.push(Object::Reference(id));
                Ok(())
            }
            _ => Ok(()),
        }
    }
    let mut active: HashSet<ObjectId> = HashSet::new();
    expand_inner(doc, obj, out, depth, remaining, limit, &mut active)
}

/// Count occurrences of `target` references anywhere in the document
/// graph (all objects), within a countable visit budget; `None` when the
/// budget is exhausted (callers then treat the stream as unsafe to touch).
fn count_reference_occurrences(doc: &Document, target: ObjectId) -> Option<usize> {
    fn walk(
        obj: &Object,
        target: ObjectId,
        depth: usize,
        remaining: &mut usize,
        count: &mut usize,
    ) -> bool {
        if depth > MAX_OBJECT_DEPTH || *remaining == 0 {
            return false;
        }
        *remaining -= 1;
        match obj {
            Object::Reference(id) => {
                if *id == target {
                    *count += 1;
                }
                true
            }
            Object::Array(items) => items
                .iter()
                .all(|item| walk(item, target, depth + 1, remaining, count)),
            Object::Dictionary(dict) => dict
                .iter()
                .all(|(_, value)| walk(value, target, depth + 1, remaining, count)),
            Object::Stream(stream) => stream
                .dict
                .iter()
                .all(|(_, value)| walk(value, target, depth + 1, remaining, count)),
            _ => true,
        }
    }
    let mut count = 0usize;
    let mut remaining = MAX_EXPANDED_CONTENT_REFS;
    for obj in doc.objects.values() {
        if !walk(obj, target, 0, &mut remaining, &mut count) {
            return None;
        }
    }
    Some(count)
}

/// Collect the stream ids a `/Contents` value expands to in `doc`
/// (read-only: inline streams contribute no id, indirect arrays are
/// spliced). Returns false when the visit budget is exhausted.
fn content_stream_refs_counted(
    doc: &Document,
    obj: &Object,
    out: &mut Vec<ObjectId>,
    depth: usize,
    remaining: &mut usize,
) -> bool {
    if depth > MAX_OBJECT_DEPTH || *remaining == 0 {
        return false;
    }
    *remaining -= 1;
    match obj {
        Object::Reference(id) => match doc.get_object(*id) {
            Ok(Object::Stream(_)) => {
                out.push(*id);
                true
            }
            Ok(Object::Array(items)) => {
                let items = items.clone();
                items
                    .iter()
                    .all(|item| content_stream_refs_counted(doc, item, out, depth + 1, remaining))
            }
            _ => true,
        },
        Object::Array(items) => {
            let items = items.clone();
            items
                .iter()
                .all(|item| content_stream_refs_counted(doc, item, out, depth + 1, remaining))
        }
        _ => true,
    }
}

/// Whether an object graph contains any indirect reference anywhere
/// inside it (dictionary values included — a direct `/DecodeParms`
/// dictionary whose `Predictor` is a reference still defeats lopdf).
fn object_contains_reference(obj: &Object) -> bool {
    match obj {
        Object::Reference(_) => true,
        Object::Array(items) => items.iter().any(object_contains_reference),
        Object::Dictionary(dict) => dict.iter().any(|(_, v)| object_contains_reference(v)),
        Object::Stream(stream) => stream
            .dict
            .iter()
            .any(|(_, v)| object_contains_reference(v)),
        _ => false,
    }
}

/// Whether rewriting the first/last original streams of `page_id` in
/// place is provably safe (N6). The rewrite goes through lopdf's
/// `decompressed_content` + `set_plain_content`, so a stream is only
/// eligible when lopdf decodes it EXACTLY and nothing else executes
/// the rewritten bytes: every candidate stream must (a) have no
/// filter or a single direct `/FlateDecode` name — never an indirect
/// or array `/Filter`, never another filter; (b) have no
/// `/DecodeParms`, or a direct dictionary one whose values are ALL
/// direct (an indirect `Predictor`/`Columns` value is read by lopdf
/// as the default 1, so still-encoded bytes would be saved as plain
/// content) and whose `Predictor`, if present, is an integer lopdf
/// actually applies (1, or PNG 10–15 — TIFF 2 is passed through
/// undecoded); (c) occur exactly once in this page's `/Contents`
/// (a repeated first==last stream such as `[E A E]` would leave the
/// middle stream outside the wrapper), and be referenced ONLY by
/// this page's `/Contents` — no other page (including via a shared
/// contents array) and no other object anywhere may reference it, or
/// the rewrite would silently alter that other user. Anything else
/// uses separate `q`/`Q` streams around the untouched originals.
fn wrap_in_place_is_safe(doc: &Document, original: &[Object], page_id: ObjectId) -> bool {
    let first_id = original.first().and_then(|obj| obj.as_reference().ok());
    let last_id = original.last().and_then(|obj| obj.as_reference().ok());
    let (Some(first_id), Some(last_id)) = (first_id, last_id) else {
        return false;
    };
    // A stream that is both first and last is only rewritable when it
    // is the page's ONLY content stream (`[E A E]` would strand A
    // outside the wrapper — N6).
    if first_id == last_id && original.len() != 1 {
        return false;
    }
    let mut candidates = vec![first_id];
    if last_id != first_id {
        candidates.push(last_id);
    }
    for candidate in &candidates {
        // Distinct first/last candidates must each occur exactly
        // once in this page's contents.
        let this_count = original
            .iter()
            .filter(|obj| matches!(obj, Object::Reference(id) if id == candidate))
            .count();
        if first_id != last_id && this_count != 1 {
            return false;
        }
        let stream = match doc.get_object(*candidate) {
            Ok(Object::Stream(stream)) => stream,
            _ => return false,
        };
        match stream.dict.get(b"Filter") {
            Err(_) => {}
            Ok(Object::Name(name)) if name.as_slice() == b"FlateDecode" => {}
            _ => return false,
        }
        for key in [b"DecodeParms".as_slice(), b"DP".as_slice()] {
            match stream.dict.get(key) {
                Err(_) => {}
                Ok(Object::Dictionary(parms)) => {
                    if parms.iter().any(|(_, v)| object_contains_reference(v)) {
                        return false;
                    }
                    if let Ok(predictor) = parms.get(b"Predictor") {
                        match predictor {
                            Object::Integer(p) if *p == 1 || (10..=15).contains(p) => {}
                            _ => return false,
                        }
                    }
                }
                _ => return false,
            }
        }
        // No other page may draw this stream (shared stream / shared
        // contents array).
        let mut remaining = MAX_EXPANDED_CONTENT_REFS;
        for other_page in doc.get_pages().values() {
            if *other_page == page_id {
                continue;
            }
            let contents = doc
                .get_dictionary(*other_page)
                .ok()
                .and_then(|dict| dict.get(b"Contents").ok().cloned());
            if let Some(contents) = &contents {
                let mut refs: Vec<ObjectId> = Vec::new();
                if !content_stream_refs_counted(doc, contents, &mut refs, 0, &mut remaining)
                    || refs.contains(candidate)
                {
                    return false;
                }
            }
        }
        // And nothing else in the whole graph may reference it beyond
        // this page's own `/Contents` occurrences.
        match count_reference_occurrences(doc, *candidate) {
            Some(global) if global == this_count => {}
            _ => return false,
        }
    }
    true
}

/// Cap on unclosed `q` saves balanced by [`add_page_content`] (N17).
/// A page leaving more saves open than this is already far outside the
/// PDF graphics-state nesting guidance; balancing stays bounded instead
/// of emitting an unbounded run of `Q` operators for hostile input.
const MAX_Q_BALANCE: usize = 32;

/// The typed error for a lopdf panic over untrusted content bytes
/// (N15): `add_page_content` has no input path, so the placeholder
/// names the failing stage instead.
fn content_panic_error(message: String) -> EditError {
    EditError::Parse {
        path: PathBuf::from("<page content>"),
        source: lopdf::Error::Syntax(format!(
            "content stream decoding panicked in the PDF parser: {message}"
        )),
    }
}

/// Net `q`/`Q` delta of one parsed stream plus its lowest prefix
/// delta (relative to depth 0 at stream start), so a cached stream
/// can be re-applied at any incoming depth: with the floor-at-0
/// `Q` semantics, starting depth `s` ends at
/// `max(s + net, net − min_prefix)`.
fn q_delta(content: &lopdf::content::Content) -> (i64, i64) {
    let mut current: i64 = 0;
    let mut min_prefix: i64 = 0;
    for operation in &content.operations {
        match operation.operator.as_str() {
            "q" => current += 1,
            "Q" => current -= 1,
            _ => {}
        }
        min_prefix = min_prefix.min(current);
    }
    (current, min_prefix)
}

/// Count the graphics-state saves (`q` minus `Q`) left open across the
/// given original content streams, capped at [`MAX_Q_BALANCE`]. Counting
/// is operator-based (lopdf content decode, strict with a lenient
/// fallback), so `q`/`Q` bytes inside literal/hex strings or
/// inline-image data never count. Decoding runs through the panic
/// guard ([`decode_content_guarded`]): a lopdf panic over crafted
/// bytes (N15) is a typed `Parse` error, while an ordinary
/// decompress/decode failure still contributes nothing (the caller
/// still appends the wrapper's own closing `Q`).
///
/// Per-stream results are cached by object id and every occurrence
/// charges its decompressed length against
/// [`MAX_TARGET_CONTENT_BYTES`] (N12): a page repeating one large
/// stream is decoded and parsed once, and the charge — not the
/// visit count — bounds the repeated work.
fn open_q_depth(doc: &Document, original: &[Object]) -> Result<usize, EditError> {
    let mut cache: HashMap<ObjectId, (usize, Option<(i64, i64)>)> = HashMap::new();
    let mut depth: i64 = 0;
    let mut charged: usize = 0;
    for obj in original {
        let Ok(id) = obj.as_reference() else {
            continue;
        };
        if let std::collections::hash_map::Entry::Vacant(slot) = cache.entry(id) {
            let Ok(Object::Stream(stream)) = doc.get_object(id) else {
                continue;
            };
            let stream = stream.clone();
            let entry = match decoded_stream_bytes_guarded(doc, &stream) {
                Ok(raw) => {
                    let delta = match decode_content_guarded(&raw, true) {
                        Ok(content) => Some(q_delta(&content)),
                        Err(ContentDecodeFailure::Panic(message)) => {
                            return Err(content_panic_error(message));
                        }
                        Err(ContentDecodeFailure::Error(_)) => {
                            match decode_content_guarded(&raw, false) {
                                Ok(content) => Some(q_delta(&content)),
                                Err(ContentDecodeFailure::Panic(message)) => {
                                    return Err(content_panic_error(message));
                                }
                                Err(ContentDecodeFailure::Error(_)) => None,
                            }
                        }
                    };
                    (raw.len(), delta)
                }
                Err(ContentDecodeFailure::Panic(message)) => {
                    return Err(content_panic_error(message));
                }
                Err(ContentDecodeFailure::Error(_)) => (stream.content.len(), None),
            };
            slot.insert(entry);
        }
        let (charge_len, delta) = cache[&id];
        charged = charged
            .checked_add(charge_len)
            .ok_or(EditError::ContentExpansionTooLarge {
                limit: MAX_TARGET_CONTENT_BYTES,
            })?;
        if charged > MAX_TARGET_CONTENT_BYTES {
            return Err(EditError::ContentExpansionTooLarge {
                limit: MAX_TARGET_CONTENT_BYTES,
            });
        }
        if let Some((net, min_prefix)) = delta {
            depth = depth.saturating_add(net).max(net - min_prefix);
        }
    }
    Ok(depth.clamp(0, MAX_Q_BALANCE as i64) as usize)
}

/// Wrap the original page content streams in `q … Q` IN PLACE: prepend
/// `q` to the first original stream and append `close_qs` `Q` operators
/// to the last (the same stream when there is only one). `close_qs` is
/// the wrapper's own `Q` plus one per `q` the original content leaves
/// unclosed ([`open_q_depth`], capped), so a page ending in `… cm q`
/// cannot leave the overlay scaled (N17). Only attempted when
/// [`wrap_in_place_is_safe`] proves the rewrite cannot destroy or alter
/// any page; otherwise returns false — leaving `doc` untouched — so the
/// caller falls back to separate `q`/`Q` stream objects.
fn wrap_original_content_in_place(
    doc: &mut Document,
    original: &[Object],
    page_id: ObjectId,
    close_qs: usize,
) -> bool {
    if !wrap_in_place_is_safe(doc, original, page_id) {
        return false;
    }
    let first_id = original.first().and_then(|obj| obj.as_reference().ok());
    let last_id = original.last().and_then(|obj| obj.as_reference().ok());
    let (Some(first_id), Some(last_id)) = (first_id, last_id) else {
        return false;
    };
    let plain_of = |doc: &Document, id: ObjectId| -> Option<Vec<u8>> {
        match doc.get_object(id) {
            // Guarded decode (N15): any failure — ordinary or panic —
            // simply makes the in-place rewrite unavailable and the
            // caller falls back to separate streams. (`open_q_depth`
            // has already surfaced a panic as a typed error by now.)
            Ok(Object::Stream(stream)) => decoded_stream_bytes_guarded(doc, stream).ok(),
            _ => None,
        }
    };
    let first_plain = plain_of(doc, first_id);
    let last_plain = plain_of(doc, last_id);
    let (Some(first_plain), Some(last_plain)) = (first_plain, last_plain) else {
        return false;
    };
    let set_plain = |doc: &mut Document, id: ObjectId, content: Vec<u8>| {
        if let Ok(Object::Stream(stream)) = doc.get_object_mut(id) {
            // `set_plain_content` drops /Filter + /DecodeParms; a
            // stream that came in compressed is compressed again so
            // the rewrite does not silently bloat the file (N6).
            let was_filtered = stream.dict.get(b"Filter").is_ok();
            stream.set_plain_content(content);
            if was_filtered {
                let _ = stream.compress();
            }
        }
    };
    if first_id == last_id {
        let mut content = b"q\n".to_vec();
        content.extend_from_slice(&first_plain);
        if !first_plain.ends_with(b"\n") {
            content.push(b'\n');
        }
        for _ in 0..close_qs {
            content.extend_from_slice(b"Q\n");
        }
        set_plain(doc, first_id, content);
    } else {
        let mut first_content = b"q\n".to_vec();
        first_content.extend_from_slice(&first_plain);
        set_plain(doc, first_id, first_content);
        let mut last_content = last_plain;
        if !last_content.ends_with(b"\n") {
            last_content.push(b'\n');
        }
        for _ in 0..close_qs {
            last_content.extend_from_slice(b"Q\n");
        }
        set_plain(doc, last_id, last_content);
    }
    true
}

/// Append (or prepend) a new content stream to a page, turning `/Contents`
/// into a flat array of stream references when needed.
///
/// The page's original content is wrapped in `q … Q` so any unbalanced
/// graphics state it leaves behind (a stray `cm`, flip or scale) cannot
/// displace or rescale the appended/prepended overlay. The wrap
/// prepends/appends `q`/`Q` inside the first/last original streams
/// ONLY when [`wrap_in_place_is_safe`] proves that rewrite cannot
/// destroy content (N6: direct `/FlateDecode` or no filter, fully
/// direct `/DecodeParms` with a predictor lopdf actually decodes —
/// never indirect values, never TIFF predictor 2 — first/last streams
/// occurring exactly once, stream referenced solely by this page);
/// a rewritten compressed stream is compressed again. Every other
/// shape — indirect `/Filter` or decode-parms values, array parms,
/// TIFF predictor, a repeated first==last stream (`[E A E]`), a
/// shared stream — uses separate `q`/`Q` stream objects around the
/// untouched originals instead, because `set_plain_content` drops
/// `/Filter` and `/DecodeParms` and lopdf's lenient
/// `decompressed_content` returns raw bytes for those stream shapes.
/// A `/Contents` that is an indirect reference to an array is resolved
/// and spliced flat, and inline-stream contents are materialised into
/// their own objects first so nothing is lost.
pub(crate) fn add_page_content(
    doc: &mut Document,
    page_id: ObjectId,
    content: Vec<u8>,
    prepend: bool,
) -> Result<ObjectId, EditError> {
    // Snapshot the original contents first (cloned), then flatten them
    // into stream references with any inline streams materialised.
    let contents_obj = doc
        .get_dictionary(page_id)
        .ok()
        .and_then(|dict| dict.get(b"Contents").ok().cloned());
    let mut original: Vec<Object> = Vec::new();
    if let Some(obj) = &contents_obj {
        let mut remaining = MAX_EXPANDED_CONTENT_REFS;
        // An over-budget or cyclic expansion (e.g. DAG-shared or
        // self-referencing content arrays) is a typed error, never a
        // silent success. The page's `/Contents` is left untouched
        // and no overlay stream is created; callers propagate with
        // `?` so a stamp/flatten can never report a page done that
        // was not.
        expand_content_refs(
            doc,
            obj,
            &mut original,
            0,
            &mut remaining,
            MAX_EXPANDED_CONTENT_REFS,
        )?;
    }
    // Close the wrapper plus every `q` the original content leaves open
    // (N17), so leftover graphics state cannot rescale the overlay.
    let close_qs = open_q_depth(doc, &original)? + 1;
    let stream_id = add_stream_object(doc, Dictionary::new(), content);
    let new_ref = Object::Reference(stream_id);
    let refs = if original.is_empty() {
        vec![new_ref]
    } else if wrap_original_content_in_place(doc, &original, page_id, close_qs) {
        // `q`/`Q` are now inside the first/last original streams
        // (provably safe streams only; see `wrap_in_place_is_safe`);
        // the overlay sits outside the wrapped range on its
        // prepend/append side.
        let mut refs = Vec::with_capacity(original.len() + 1);
        if prepend {
            refs.push(new_ref);
            refs.extend(original);
        } else {
            refs.extend(original);
            refs.push(new_ref);
        }
        refs
    } else {
        // Unsafe to rewrite any original stream (indirect filter or
        // decode-parms values, TIFF predictor, repeated first==last,
        // shared stream, ...): separate q/Q streams around the
        // untouched originals. The closing stream carries one `Q`
        // per unclosed save plus the wrapper's own (N17).
        let q_id = add_stream_object(doc, Dictionary::new(), b"q\n".to_vec());
        let mut close_content = Vec::new();
        for _ in 0..close_qs {
            close_content.extend_from_slice(b"Q\n");
        }
        let big_q_id = add_stream_object(doc, Dictionary::new(), close_content);
        let mut refs = Vec::with_capacity(original.len() + 3);
        if prepend {
            refs.push(new_ref);
            refs.push(Object::Reference(q_id));
            refs.extend(original);
            refs.push(Object::Reference(big_q_id));
        } else {
            refs.push(Object::Reference(q_id));
            refs.extend(original);
            refs.push(Object::Reference(big_q_id));
            refs.push(new_ref);
        }
        refs
    };
    if let Ok(page) = doc.get_dictionary_mut(page_id) {
        page.set("Contents", Object::Array(refs));
    }
    Ok(stream_id)
}

/// Effective page box (`/MediaBox`, else `/CropBox`, else Letter) as
/// `[x0, y0, x1, y1]`, inheriting through the page tree (bounded walk).
pub(crate) fn page_box(doc: &Document, page_id: ObjectId) -> [f64; 4] {
    for key in [&b"MediaBox"[..], &b"CropBox"[..]] {
        let mut current = Some(page_id);
        let mut steps = 0usize;
        while let Some(id) = current {
            if steps >= MAX_ROTATE_WALK {
                break;
            }
            steps += 1;
            let Ok(dict) = doc.get_dictionary(id) else {
                break;
            };
            if let Ok(value) = dict.get(key) {
                if let Ok(obj) = resolve_box_value(doc, value) {
                    return obj;
                }
            }
            current = dict.get(b"Parent").and_then(Object::as_reference).ok();
        }
    }
    [0.0, 0.0, 612.0, 792.0]
}

/// Follow a chain of indirect references (bounded, so a
/// self-referential chain terminates) to the underlying object —
/// mirroring core's `resolve_chain` in `lopdf_fallback.rs`.
fn resolve_object_chain<'a>(doc: &'a Document, mut obj: &'a Object) -> Option<&'a Object> {
    for _ in 0..=8 {
        match obj {
            Object::Reference(id) => obj = doc.get_object(*id).ok()?,
            other => return Some(other),
        }
    }
    None
}

/// The 4-number array behind a box/`/Rect` value, resolving indirect
/// references for both the array itself and each element (N11: core
/// resolves `[0 0 6 0 R 7 0 R]`, so the edit crate must too, or it falls
/// back to Letter and every baseline shifts).
fn box_numbers(doc: &Document, value: &Object) -> Option<[f64; 4]> {
    let Object::Array(items) = resolve_object_chain(doc, value)? else {
        return None;
    };
    if items.len() != 4 {
        return None;
    }
    let mut out = [0.0f64; 4];
    for (slot, item) in out.iter_mut().zip(items.iter()) {
        let resolved = resolve_object_chain(doc, item)?;
        *slot = f64::from(resolved.as_float().ok()?);
    }
    Some(out)
}

fn resolve_box_value(doc: &Document, value: &Object) -> Result<[f64; 4], ()> {
    box_numbers(doc, value).ok_or(())
}

/// Read a `/Rect`-style 4-number array object (resolved) as floats.
pub(crate) fn rect_from_object(doc: &Document, obj: &Object) -> Option<[f64; 4]> {
    let out = box_numbers(doc, obj)?;
    // A Rect is two opposite corners in any order (N8): normalise so
    // reversed corners (`[300 640 72 620]`) yield positive width/height
    // instead of being dropped by callers' `w <= 0` guards.
    Some([
        out[0].min(out[2]),
        out[1].min(out[3]),
        out[0].max(out[2]),
        out[1].max(out[3]),
    ])
}

/// A fresh random 32-byte AES-256 file key from the OS CSPRNG: the
/// `getrandom` crate, backed by the platform CSPRNG on every supported
/// OS (Linux/macOS via the kernel, Windows via BCrypt) — unlike a
/// `/dev/urandom` read, this works on Windows too, so `encrypt` does not
/// silently fail there.
fn random_key(path: &Path) -> Result<[u8; 32], EditError> {
    random_key_with(path, &mut |buf| {
        getrandom::fill(buf).map_err(|e| e.to_string())
    })
}

/// [`random_key`] with an injectable byte source — the seam that makes
/// the randomness contract testable on every platform (incl. Linux,
/// where a `/dev/urandom` implementation would make the freshness
/// assertions pass vacuously for the Windows path). An all-zero result
/// is rejected: a broken/constant-zero RNG must never silently become
/// the file key. Source failures surface as [`EditError::Encrypt`].
fn random_key_with(
    path: &Path,
    fill: &mut dyn FnMut(&mut [u8]) -> Result<(), String>,
) -> Result<[u8; 32], EditError> {
    let mut key = [0u8; 32];
    fill(&mut key).map_err(|e| EditError::Encrypt {
        path: path.to_path_buf(),
        reason: format!("cannot generate a random encryption key: {e}"),
    })?;
    if key.iter().all(|&byte| byte == 0) {
        return Err(EditError::Encrypt {
            path: path.to_path_buf(),
            reason: "random key generation returned an all-zero key; refusing \
                     to encrypt with a zero key"
                .to_string(),
        });
    }
    Ok(key)
}

/// Encrypt `input` into `out` with AES-256 (PDF V5, `Permissions::all()`),
/// using a fresh random 32-byte file key.
///
/// `owner_password` may equal `user_password`. Passwords are never echoed in
/// errors or debug output.
///
/// # Limits
///
/// Encrypting an already-encrypted document is an error. Both passwords
/// must be at most 127 bytes (measured in UTF-8 bytes, not chars — the PDF
/// V5 password limit, after lopdf's SASLprep normalisation); a longer user
/// or owner password is rejected with [`EditError::Encrypt`] before any
/// output is written, naming the limit but never the password. An empty
/// *user* or *owner* password is likewise rejected before any output is
/// written: it would produce a PDF anyone can open without a password.
/// That includes a password that is non-empty raw but empty after
/// lopdf's SASLprep normalisation (e.g. only invisible characters such
/// as U+200B or U+00AD).
pub fn encrypt(
    input: &Path,
    out: &Path,
    user_password: &str,
    owner_password: &str,
) -> Result<(), EditError> {
    validate_password_nonempty("user", user_password, input)?;
    validate_password_nonempty("owner", owner_password, input)?;
    validate_password_length("user", user_password, input)?;
    validate_password_length("owner", owner_password, input)?;
    let mut doc = load_document(input)?;
    if doc.is_encrypted() {
        return Err(EditError::Encrypt {
            path: input.to_path_buf(),
            reason: "document is already encrypted".to_string(),
        });
    }
    let file_key = random_key(input)?;
    let crypt_filter: Arc<dyn CryptFilter> = Arc::new(Aes256CryptFilter);
    let mut crypt_filters: BTreeMap<Vec<u8>, Arc<dyn CryptFilter>> = BTreeMap::new();
    crypt_filters.insert(b"StdCF".to_vec(), crypt_filter);
    let version = EncryptionVersion::V5 {
        encrypt_metadata: true,
        crypt_filters,
        file_encryption_key: &file_key,
        stream_filter: b"StdCF".to_vec(),
        string_filter: b"StdCF".to_vec(),
        owner_password,
        user_password,
        permissions: Permissions::all(),
    };
    let state = EncryptionState::try_from(version).map_err(|e| EditError::Encrypt {
        path: input.to_path_buf(),
        reason: e.to_string(),
    })?;
    doc.encrypt(&state).map_err(|e| EditError::Encrypt {
        path: input.to_path_buf(),
        reason: e.to_string(),
    })?;
    save(&mut doc, out)
}

/// Whether a lopdf load error is a genuine password/authentication
/// failure (wrong password), as opposed to a corrupt file, an I/O error,
/// or an unsupported/malformed encryption dictionary.
fn is_password_failure(e: &lopdf::Error) -> bool {
    matches!(e, lopdf::Error::InvalidPassword)
        || matches!(
            e,
            lopdf::Error::Decryption(lopdf::encryption::DecryptionError::IncorrectPassword)
        )
}

/// Decrypt `input` into `out` using `password` (user or owner password).
///
/// A wrong password is an [`EditError::Decrypt`], never a panic, and the
/// password is never included in the error.
///
/// # Limits
///
/// Decrypting a document that is not encrypted is an error. The output is a
/// plain (unencrypted) PDF; re-encrypt with [`encrypt`] if needed.
pub fn decrypt(input: &Path, out: &Path, password: &str) -> Result<(), EditError> {
    // lopdf authenticates during load when a password is supplied: a correct
    // password yields decrypted objects with `/Encrypt` stripped and
    // `encryption_state` set, a wrong one fails the load.
    let loaded = Document::load_with_password(input, password);
    let mut doc = match loaded {
        Ok(doc) => doc,
        Err(e) => {
            // Only a genuine authentication failure is reported as an
            // incorrect password. Any other load failure (corrupt/truncated
            // file, I/O error, unsupported encryption scheme, ...) surfaces
            // its real cause — presence of an `/Encrypt` marker in the file
            // does not make every failure a password problem.
            let reason = if is_password_failure(&e) {
                "incorrect password".to_string()
            } else {
                e.to_string()
            };
            return Err(EditError::Decrypt {
                path: input.to_path_buf(),
                reason,
            });
        }
    };
    if doc.is_encrypted() {
        return Err(EditError::Decrypt {
            path: input.to_path_buf(),
            reason: "incorrect password".to_string(),
        });
    }
    if doc.encryption_state.is_none() {
        return Err(EditError::Decrypt {
            path: input.to_path_buf(),
            reason: "document is not encrypted".to_string(),
        });
    }
    if doc.get_pages().is_empty() {
        return Err(EditError::Decrypt {
            path: input.to_path_buf(),
            reason: "decrypted document has no pages".to_string(),
        });
    }
    save(&mut doc, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_path(tag: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "razorpdf-edit-{tag}-{}-{n}.pdf",
            std::process::id()
        ))
    }

    fn write_pdf(tag: &str, bytes: &[u8]) -> PathBuf {
        let path = temp_path(tag);
        std::fs::write(&path, bytes).expect("write fixture");
        path
    }

    fn extracted_text(path: &Path) -> Vec<String> {
        let bytes = std::fs::read(path).expect("read output");
        let pages = razorpdf_core::extractor::extract_document(&bytes, &path.to_string_lossy())
            .expect("extract output text");
        pages
            .iter()
            .map(|page| {
                page.spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    }

    fn page_rotate(path: &Path, page_no: u32) -> i64 {
        let doc = Document::load(path).expect("reload");
        let page_id = *doc.get_pages().get(&page_no).expect("page exists");
        let dict = doc.get_dictionary(page_id).expect("page dict");
        dict.get(b"Rotate").and_then(Object::as_i64).unwrap_or(0)
    }

    #[test]
    fn parse_range_expands_and_dedupes() {
        assert_eq!(
            parse_page_range("1-3,7,9-", 10).unwrap(),
            vec![1, 2, 3, 7, 9, 10]
        );
        assert_eq!(parse_page_range("2,2,1", 3).unwrap(), vec![2, 1]);
        assert_eq!(parse_page_range(" 3 ", 3).unwrap(), vec![3]);
    }

    #[test]
    fn merge_two_single_page_pdfs_keeps_both_texts() {
        let a = write_pdf(
            "merge-a",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let b = write_pdf(
            "merge-b",
            &razorpdf_core::test_fixtures::bordered_table_pdf(),
        );
        let out = temp_path("merged");
        let report = merge(&[a.clone(), b.clone()], &out, true).expect("merge");
        assert_eq!(report.page_count, 2);
        assert_eq!(report.input_page_counts, vec![1, 1]);
        let texts = extracted_text(&out);
        assert_eq!(texts.len(), 2, "page texts: {texts:?}");
        assert!(
            texts[0].contains("RazorPDF Benchmark"),
            "page 1: {}",
            texts[0]
        );
        assert!(
            texts[1].contains("Quarterly Sales"),
            "page 2 must be the bordered-table page: {}",
            texts[1]
        );
        assert!(!texts[1].contains("RazorPDF Benchmark"), "{}", texts[1]);
        // Bookmarks: one outline entry per input, catalog references it.
        let doc = Document::load(&out).expect("reload merged");
        let catalog = doc.catalog().expect("catalog");
        assert!(
            catalog.get(b"Outlines").is_ok(),
            "bookmarks outline missing"
        );
        for p in [&a, &b, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn split_selects_right_page_text() {
        let src = write_pdf(
            "split-src",
            &razorpdf_core::test_fixtures::split_paragraph_pdf(),
        );
        let out1 = temp_path("split-1");
        let report = split(&src, "1", &out1, None).expect("split 1");
        assert_eq!(report.page_count, 1);
        assert_eq!(report.pages, vec![1]);
        let texts = extracted_text(&out1);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("First page intro"), "{}", texts[0]);
        assert!(!texts[0].contains("Closing line"), "{}", texts[0]);

        let out2 = temp_path("split-2");
        let report = split(&src, "2", &out2, None).expect("split 2");
        assert_eq!(report.pages, vec![2]);
        let texts = extracted_text(&out2);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("Closing line"), "{}", texts[0]);
        assert!(!texts[0].contains("First page intro"), "{}", texts[0]);

        for p in [&src, &out1, &out2] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn split_emits_requested_order_and_collapses_duplicates() {
        let src = write_pdf(
            "split-order-src",
            &razorpdf_core::test_fixtures::split_paragraph_pdf(),
        );
        // Out-of-order spec: output pages must follow the requested order.
        let out = temp_path("split-order-out");
        let report = split(&src, "2,1", &out, None).expect("split 2,1");
        assert_eq!(report.pages, vec![2, 1]);
        assert_eq!(report.page_count, 2);
        let texts = extracted_text(&out);
        assert_eq!(texts.len(), 2, "page texts: {texts:?}");
        assert!(texts[0].contains("Closing line"), "page 1: {}", texts[0]);
        assert!(
            texts[1].contains("First page intro"),
            "page 2: {}",
            texts[1]
        );

        // Duplicates are collapsed (first occurrence kept), not repeated
        // or rejected: "2,2,1" yields the two pages in requested order.
        let out_dup = temp_path("split-dup-out");
        let report = split(&src, "2,2,1", &out_dup, None).expect("split 2,2,1");
        assert_eq!(report.pages, vec![2, 1]);
        assert_eq!(report.page_count, 2);
        let texts = extracted_text(&out_dup);
        assert_eq!(texts.len(), 2, "page texts: {texts:?}");
        assert!(texts[0].contains("Closing line"), "page 1: {}", texts[0]);
        assert!(
            texts[1].contains("First page intro"),
            "page 2: {}",
            texts[1]
        );

        for p in [&src, &out, &out_dup] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn encrypted_inputs_name_encryption_not_no_pages() {
        let src = write_pdf(
            "enc-input-src",
            &razorpdf_core::test_fixtures::split_paragraph_pdf(),
        );
        let enc = temp_path("enc-input");
        let user_password: String = 'u'.to_string().repeat(10);
        let owner_password: String = 'o'.to_string().repeat(10);
        encrypt(&src, &enc, &user_password, &owner_password).expect("encrypt");

        let merge_out = temp_path("enc-merge-out");
        let err =
            merge(std::slice::from_ref(&enc), &merge_out, false).expect_err("merge encrypted");
        assert!(matches!(err, EditError::Encrypted { .. }), "{err:?}");
        assert!(err.to_string().contains("encrypted"), "{err}");
        assert!(err.to_string().contains("decrypt"), "{err}");
        assert!(!merge_out.exists(), "no output must be written");

        let split_out = temp_path("enc-split-out");
        let err = split(&enc, "1", &split_out, None).expect_err("split encrypted");
        assert!(matches!(err, EditError::Encrypted { .. }), "{err:?}");
        assert!(err.to_string().contains("encrypted"), "{err}");
        assert!(err.to_string().contains("decrypt"), "{err}");
        assert!(!split_out.exists(), "no output must be written");

        let rotate_out = temp_path("enc-rotate-out");
        let err = rotate(&enc, None, 90, &rotate_out).expect_err("rotate encrypted");
        assert!(matches!(err, EditError::Encrypted { .. }), "{err:?}");
        assert!(err.to_string().contains("encrypted"), "{err}");
        assert!(err.to_string().contains("decrypt"), "{err}");
        assert!(!rotate_out.exists(), "no output must be written");

        for p in [&src, &enc] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn split_bad_tokens_name_the_token() {
        let src = write_pdf(
            "split-bad",
            &razorpdf_core::test_fixtures::split_paragraph_pdf(),
        );
        let out = temp_path("split-bad-out");
        let err = split(&src, "2-1", &out, None).expect_err("2-1 must fail");
        assert!(err.to_string().contains("2-1"), "{err}");
        let err = split(&src, "9", &out, None).expect_err("9 must fail");
        assert!(err.to_string().contains('9'), "{err}");
        let err = split(&src, "0", &out, None).expect_err("0 must fail");
        assert!(err.to_string().contains('0'), "{err}");
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn rotate_90_then_270_returns_to_zero() {
        let src = write_pdf(
            "rotate-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let mid = temp_path("rotate-90");
        let report = rotate(&src, None, 90, &mid).expect("rotate 90");
        assert_eq!(report.degrees, 90);
        assert_eq!(report.pages, vec![1]);
        assert_eq!(page_rotate(&mid, 1), 90);
        let back = temp_path("rotate-back");
        rotate(&mid, None, 270, &back).expect("rotate 270");
        assert_eq!(page_rotate(&back, 1), 0);
        let err = rotate(&src, None, 45, &temp_path("rotate-45")).expect_err("45 must fail");
        assert!(err.to_string().contains("45"), "{err}");
        for p in [&src, &mid, &back] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn rotate_single_page_only() {
        let src = write_pdf(
            "rotate-one",
            &razorpdf_core::test_fixtures::split_paragraph_pdf(),
        );
        let out = temp_path("rotate-one-out");
        rotate(&src, Some("2"), 180, &out).expect("rotate page 2");
        assert_eq!(page_rotate(&out, 1), 0);
        assert_eq!(page_rotate(&out, 2), 180);
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn encrypt_decrypt_roundtrip_and_wrong_password() {
        let src = write_pdf(
            "enc-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let before = extracted_text(&src);
        assert!(before.iter().any(|t| t.contains("RazorPDF Benchmark")));
        let enc = temp_path("enc-out");
        // Dummy test passwords built at runtime (no hard-coded literals).
        let user_password: String = 'u'.to_string().repeat(12);
        let owner_password: String = 'o'.to_string().repeat(12);
        let wrong_password: String = 'w'.to_string().repeat(12);
        encrypt(&src, &enc, &user_password, &owner_password).expect("encrypt");

        // Reloading with an empty password must not yield the document:
        // lopdf either rejects the load or returns a still-encrypted shell.
        if let Ok(hollow) = Document::load_with_password(&enc, "") {
            assert!(
                hollow.is_encrypted() || hollow.get_pages().is_empty(),
                "empty password must not open the document"
            );
        }
        // The user password opens it with identical text.
        let opened = Document::load_with_password(&enc, &user_password).expect("open with user pw");
        assert!(!opened.is_encrypted());
        assert_eq!(opened.get_pages().len(), 1);
        let mut buf = Vec::new();
        opened.clone().save_to(&mut buf).expect("reserialise");
        let pages =
            razorpdf_core::extractor::extract_document(&buf, "opened.pdf").expect("extract opened");
        let joined = pages
            .iter()
            .flat_map(|p| p.spans.iter().map(|s| s.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined.contains("RazorPDF Benchmark"), "{joined}");

        // Wrong password: typed Err, and the password never appears in it.
        let dec = temp_path("dec-out");
        let err = decrypt(&enc, &dec, &wrong_password).expect_err("wrong password must fail");
        assert!(!err.to_string().contains(&wrong_password), "{err}");
        assert!(matches!(err, EditError::Decrypt { .. }));

        // Correct password round-trips to the original text.
        decrypt(&enc, &dec, &user_password).expect("decrypt");
        assert_eq!(extracted_text(&dec), before);

        // The distinct owner password also opens the document.
        let dec_owner = temp_path("dec-owner-out");
        decrypt(&enc, &dec_owner, &owner_password).expect("decrypt with owner password");
        assert_eq!(extracted_text(&dec_owner), before);
        let _ = std::fs::remove_file(&dec_owner);

        // Decrypting a plain file and re-encrypting an encrypted one error.
        let err =
            decrypt(&src, &temp_path("dec-plain"), &wrong_password).expect_err("plain decrypt");
        assert!(matches!(err, EditError::Decrypt { .. }), "{err}");
        let err = encrypt(
            &enc,
            &temp_path("enc-twice"),
            &user_password,
            &owner_password,
        )
        .expect_err("double encrypt");
        assert!(matches!(err, EditError::Encrypt { .. }), "{err}");

        for p in [&src, &enc, &dec] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn encrypt_rejects_passwords_over_127_bytes() {
        let src = write_pdf(
            "enc-long-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let short: String = 's'.to_string().repeat(8);

        // 128-byte user password: rejected, named limit, no password leak,
        // and no output file written.
        let long_user: String = 'a'.to_string().repeat(128);
        assert_eq!(long_user.len(), 128);
        let out = temp_path("enc-long-user-out");
        let err = encrypt(&src, &out, &long_user, &short).expect_err("128-byte user password");
        assert!(matches!(err, EditError::Encrypt { .. }), "{err:?}");
        assert!(err.to_string().contains("127"), "{err}");
        assert!(!err.to_string().contains(&long_user), "{err}");
        assert!(!out.exists(), "no output must be written");

        // 128-byte owner password: same rejection.
        let long_owner: String = 'b'.to_string().repeat(128);
        let out = temp_path("enc-long-owner-out");
        let err = encrypt(&src, &out, &short, &long_owner).expect_err("128-byte owner password");
        assert!(matches!(err, EditError::Encrypt { .. }), "{err:?}");
        assert!(err.to_string().contains("127"), "{err}");
        assert!(!err.to_string().contains(&long_owner), "{err}");
        assert!(!out.exists(), "no output must be written");

        // The limit is in bytes, not chars: 64 two-byte chars = 128 bytes.
        let long_utf8_user: String = 'é'.to_string().repeat(64);
        assert_eq!(long_utf8_user.len(), 128);
        assert_eq!(long_utf8_user.chars().count(), 64);
        let out = temp_path("enc-long-utf8-user-out");
        let err =
            encrypt(&src, &out, &long_utf8_user, &short).expect_err("128-byte UTF-8 user password");
        assert!(matches!(err, EditError::Encrypt { .. }), "{err:?}");
        assert!(err.to_string().contains("127"), "{err}");
        assert!(!out.exists(), "no output must be written");

        let long_utf8_owner: String = 'é'.to_string().repeat(64);
        let out = temp_path("enc-long-utf8-owner-out");
        let err = encrypt(&src, &out, &short, &long_utf8_owner)
            .expect_err("128-byte UTF-8 owner password");
        assert!(matches!(err, EditError::Encrypt { .. }), "{err:?}");
        assert!(err.to_string().contains("127"), "{err}");
        assert!(!out.exists(), "no output must be written");

        // Exactly 127 bytes round-trips.
        let user127: String = 'a'.to_string().repeat(127);
        assert_eq!(user127.len(), 127);
        let owner127: String = 'b'.to_string().repeat(127);
        let enc = temp_path("enc-127-out");
        encrypt(&src, &enc, &user127, &owner127).expect("127-byte passwords encrypt");
        let dec = temp_path("dec-127-out");
        decrypt(&enc, &dec, &user127).expect("127-byte user password decrypts");
        assert_eq!(extracted_text(&dec), extracted_text(&src));
        let dec_owner = temp_path("dec-127-owner-out");
        decrypt(&enc, &dec_owner, &owner127).expect("127-byte owner password decrypts");
        assert_eq!(extracted_text(&dec_owner), extracted_text(&src));

        // 127 bytes of multi-byte UTF-8 (63 x 2 bytes + 1) also round-trips.
        let mut user127_utf8: String = 'é'.to_string().repeat(63);
        user127_utf8.push('a');
        assert_eq!(user127_utf8.len(), 127);
        let enc_utf8 = temp_path("enc-127-utf8-out");
        encrypt(&src, &enc_utf8, &user127_utf8, &short).expect("127-byte UTF-8 encrypts");
        let dec_utf8 = temp_path("dec-127-utf8-out");
        decrypt(&enc_utf8, &dec_utf8, &user127_utf8).expect("127-byte UTF-8 decrypts");
        assert_eq!(extracted_text(&dec_utf8), extracted_text(&src));

        for p in [&src, &enc, &dec, &dec_owner, &enc_utf8, &dec_utf8] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn winansi_bytes_maps_punctuation_repertoire() {
        // (char, WinAnsi byte) for the 0x80-0x9F repertoire; a regression to
        // `?` for any of these loses the glyph in drawn stamps/appearances.
        let cases: &[(char, u8)] = &[
            ('\u{20AC}', 0x80),
            ('\u{201A}', 0x82),
            ('\u{0192}', 0x83),
            ('\u{201E}', 0x84),
            ('\u{2026}', 0x85),
            ('\u{2020}', 0x86),
            ('\u{2021}', 0x87),
            ('\u{02C6}', 0x88),
            ('\u{2030}', 0x89),
            ('\u{0160}', 0x8A),
            ('\u{2039}', 0x8B),
            ('\u{0152}', 0x8C),
            ('\u{017D}', 0x8E),
            ('\u{2018}', 0x91),
            ('\u{2019}', 0x92),
            ('\u{201C}', 0x93),
            ('\u{201D}', 0x94),
            ('\u{2022}', 0x95),
            ('\u{2013}', 0x96),
            ('\u{2014}', 0x97),
            ('\u{02DC}', 0x98),
            ('\u{2122}', 0x99),
            ('\u{0161}', 0x9A),
            ('\u{203A}', 0x9B),
            ('\u{0153}', 0x9C),
            ('\u{017E}', 0x9E),
            ('\u{0178}', 0x9F),
        ];
        for (c, byte) in cases {
            assert_eq!(
                winansi_bytes(&c.to_string()),
                vec![*byte],
                "U+{:04X}",
                *c as u32
            );
        }
        assert_eq!(winansi_bytes("A—B"), b"A\x97B");
        assert_eq!(winansi_bytes("é"), vec![0xE9]);
        assert_eq!(winansi_bytes("中"), b"?");
    }

    // ---- 0.4.1 fix A regression tests (D1, D2, D6, D13, D14, D33) ----

    fn minimal_font(doc: &mut Document) -> ObjectId {
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type1".to_vec()));
        font.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
        font.set("Encoding", Object::Name(b"WinAnsiEncoding".to_vec()));
        doc.add_object(Object::Dictionary(font))
    }

    fn mediabox(w: i64, h: i64) -> Object {
        Object::Array(vec![
            Object::Integer(0),
            Object::Integer(0),
            Object::Integer(w),
            Object::Integer(h),
        ])
    }

    fn text_page(doc: &mut Document, font_id: ObjectId, parent: ObjectId, label: &str) -> ObjectId {
        let content_id = add_stream_object(
            doc,
            Dictionary::new(),
            format!("BT /F1 11 Tf 72 700 Td ({label}) Tj ET\n").into_bytes(),
        );
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(font_id));
        let mut resources = Dictionary::new();
        resources.set("Font", Object::Dictionary(fonts));
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(parent));
        page.set("MediaBox", mediabox(612, 792));
        page.set("Contents", Object::Reference(content_id));
        page.set("Resources", Object::Dictionary(resources));
        doc.add_object(Object::Dictionary(page))
    }

    fn finish_doc(
        doc: &mut Document,
        pages_id: ObjectId,
        page_ids: &[ObjectId],
        catalog_extra: &[(&str, Object)],
        tag: &str,
    ) -> PathBuf {
        if let Ok(Object::Dictionary(pages)) = doc.get_object_mut(pages_id) {
            pages.set(
                "Kids",
                Object::Array(page_ids.iter().map(|id| Object::Reference(*id)).collect()),
            );
            pages.set("Count", Object::Integer(page_ids.len() as i64));
        }
        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        for (key, value) in catalog_extra {
            catalog.set(*key, value.clone());
        }
        let catalog_id = doc.add_object(Object::Dictionary(catalog));
        doc.trailer.set("Root", Object::Reference(catalog_id));
        let path = temp_path(tag);
        doc.save(&path).expect("write fixture");
        path
    }

    fn collect_references(obj: &Object, out: &mut Vec<ObjectId>) {
        match obj {
            Object::Reference(id) => out.push(*id),
            Object::Array(items) => {
                for item in items {
                    collect_references(item, out);
                }
            }
            Object::Dictionary(dict) => {
                for (_, value) in dict.iter() {
                    collect_references(value, out);
                }
            }
            Object::Stream(stream) => {
                for (_, value) in stream.dict.iter() {
                    collect_references(value, out);
                }
            }
            _ => {}
        }
    }

    fn object_contains_marker(obj: &Object, marker: &[u8]) -> bool {
        match obj {
            Object::String(bytes, _) => bytes.windows(marker.len()).any(|w| w == marker),
            Object::Array(items) => items.iter().any(|i| object_contains_marker(i, marker)),
            Object::Dictionary(dict) => dict.iter().any(|(_, v)| object_contains_marker(v, marker)),
            Object::Stream(stream) => {
                let content = stream
                    .decompressed_content()
                    .unwrap_or_else(|_| stream.content.clone());
                content.windows(marker.len()).any(|w| w == marker)
                    || stream
                        .dict
                        .iter()
                        .any(|(_, v)| object_contains_marker(v, marker))
            }
            _ => false,
        }
    }

    fn ordered_page_contents(doc: &Document, page_id: ObjectId) -> Vec<String> {
        let dict = doc.get_dictionary(page_id).expect("page dict");
        let contents = dict.get(b"Contents").expect("contents").clone();
        let refs: Vec<Object> = match &contents {
            Object::Array(items) => items.clone(),
            other => vec![other.clone()],
        };
        let mut out = Vec::new();
        for item in &refs {
            if let Ok(id) = item.as_reference() {
                if let Ok(Object::Stream(stream)) = doc.get_object(id) {
                    out.push(
                        String::from_utf8_lossy(
                            &stream
                                .decompressed_content()
                                .unwrap_or_else(|_| stream.content.clone()),
                        )
                        .into_owned(),
                    );
                    continue;
                }
            }
            out.push(String::new());
        }
        out
    }

    #[test]
    fn merge_materialises_inherited_page_attrs_d1() {
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let content_id = add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (InheritedPageText) Tj ET\n".to_vec(),
        );
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(font_id));
        let mut res = Dictionary::new();
        res.set("Font", Object::Dictionary(fonts));
        let resources_id = doc.add_object(Object::Dictionary(res));

        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        root.set("Count", Object::Integer(1));
        let root_id = doc.add_object(Object::Dictionary(root));

        let mut intermediate = Dictionary::new();
        intermediate.set("Type", Object::Name(b"Pages".to_vec()));
        intermediate.set("Parent", Object::Reference(root_id));
        intermediate.set("MediaBox", mediabox(500, 700));
        intermediate.set("CropBox", mediabox(500, 700));
        intermediate.set("Rotate", Object::Integer(90));
        intermediate.set("Resources", Object::Reference(resources_id));
        intermediate.set("Count", Object::Integer(1));
        let inter_id = doc.add_object(Object::Dictionary(intermediate));

        // Leaf inherits everything from the intermediate node.
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(inter_id));
        page.set("Contents", Object::Reference(content_id));
        let page_id = doc.add_object(Object::Dictionary(page));
        if let Ok(Object::Dictionary(inter)) = doc.get_object_mut(inter_id) {
            inter.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        }
        let src = finish_doc(&mut doc, root_id, &[inter_id], &[], "d1-src");

        let out = temp_path("d1-out");
        merge(std::slice::from_ref(&src), &out, false).expect("merge");
        let merged = Document::load(&out).expect("reload merged");
        let out_page_id = *merged.get_pages().get(&1).expect("merged page 1");
        let out_page = merged.get_dictionary(out_page_id).expect("page dict");
        assert_eq!(
            out_page.get(b"MediaBox").expect("MediaBox materialised"),
            &mediabox(500, 700),
            "D1: merged page must carry its own inherited MediaBox"
        );
        assert_eq!(
            out_page.get(b"CropBox").expect("CropBox materialised"),
            &mediabox(500, 700)
        );
        assert_eq!(
            out_page
                .get(b"Rotate")
                .expect("Rotate materialised")
                .as_i64()
                .expect("Rotate integer"),
            90,
            "D1: inherited Rotate must be materialised"
        );
        let resources_obj = out_page.get(b"Resources").expect("Resources materialised");
        let resources = resolve_dict(&merged, resources_obj).expect("Resources materialised");
        assert!(resources.get(b"Font").is_ok(), "inherited Resources.Font");
        let texts = extracted_text(&out);
        assert!(
            texts[0].contains("InheritedPageText"),
            "merged page text lost: {texts:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn split_drops_removed_page_references_d2() {
        const MARKER: &[u8] = b"REMOVEDMARKERXYZ";
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));

        let p1 = text_page(&mut doc, font_id, root_id, "KEPTONE");
        let p2 = text_page(&mut doc, font_id, root_id, "REMOVEDMARKERXYZ");
        let p3 = text_page(&mut doc, font_id, root_id, "KEPTTHREE");

        // AcroForm field (merged widget) living on page 2.
        let mut field = Dictionary::new();
        field.set("Type", Object::Name(b"Annot".to_vec()));
        field.set("Subtype", Object::Name(b"Widget".to_vec()));
        field.set("FT", Object::Name(b"Tx".to_vec()));
        field.set("T", Object::string_literal("SecretField"));
        field.set("V", Object::string_literal("REMOVEDMARKERXYZ"));
        field.set("P", Object::Reference(p2));
        field.set(
            "Rect",
            Object::Array(vec![
                Object::Integer(72),
                Object::Integer(600),
                Object::Integer(300),
                Object::Integer(620),
            ]),
        );
        let field_id = doc.add_object(Object::Dictionary(field));
        if let Ok(page) = doc.get_dictionary_mut(p2) {
            page.set("Annots", Object::Array(vec![Object::Reference(field_id)]));
        }
        // Link on kept page 1 pointing at removed page 2.
        let mut link = Dictionary::new();
        link.set("Type", Object::Name(b"Annot".to_vec()));
        link.set("Subtype", Object::Name(b"Link".to_vec()));
        link.set(
            "Dest",
            Object::Array(vec![Object::Reference(p2), Object::Name(b"Fit".to_vec())]),
        );
        link.set(
            "Rect",
            Object::Array(vec![
                Object::Integer(72),
                Object::Integer(500),
                Object::Integer(200),
                Object::Integer(520),
            ]),
        );
        let link_id = doc.add_object(Object::Dictionary(link));
        if let Ok(page) = doc.get_dictionary_mut(p1) {
            page.set("Annots", Object::Array(vec![Object::Reference(link_id)]));
        }
        // Struct element on page 2 + OpenAction to page 2.
        let mut elem = Dictionary::new();
        elem.set("Type", Object::Name(b"StructElem".to_vec()));
        elem.set("Pg", Object::Reference(p2));
        let elem_id = doc.add_object(Object::Dictionary(elem));
        let mut struct_root = Dictionary::new();
        struct_root.set("Type", Object::Name(b"StructTreeRoot".to_vec()));
        struct_root.set("K", Object::Reference(elem_id));
        let struct_root_id = doc.add_object(Object::Dictionary(struct_root));

        let mut acro = Dictionary::new();
        acro.set("Fields", Object::Array(vec![Object::Reference(field_id)]));
        let src = finish_doc(
            &mut doc,
            root_id,
            &[p1, p2, p3],
            &[
                ("AcroForm", Object::Dictionary(acro)),
                ("StructTreeRoot", Object::Reference(struct_root_id)),
                (
                    "OpenAction",
                    Object::Array(vec![Object::Reference(p2), Object::Name(b"Fit".to_vec())]),
                ),
            ],
            "d2-src",
        );

        let out = temp_path("d2-out");
        let report = split(&src, "1", &out, None).expect("split keeping page 1");
        assert_eq!(report.page_count, 1);
        let texts = extracted_text(&out);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("KEPTONE"), "{}", texts[0]);
        assert!(!texts[0].contains("REMOVEDMARKERXYZ"), "{}", texts[0]);

        let split_doc = Document::load(&out).expect("reload split output");
        assert_eq!(split_doc.get_pages().len(), 1);
        let page_type_count = split_doc
            .objects
            .values()
            .filter(|obj| {
                resolve_dict(&split_doc, obj)
                    .and_then(|d| d.get(b"Type").cloned().ok())
                    .map(|t| matches!(t, Object::Name(ref n) if n == b"Page"))
                    .unwrap_or(false)
            })
            .count();
        assert_eq!(
            page_type_count, 1,
            "D2: removed page objects must not survive in the output graph"
        );
        for (id, obj) in &split_doc.objects {
            assert!(
                !object_contains_marker(obj, MARKER),
                "D2: marker leaked in object {id:?}"
            );
        }
        let mut refs = Vec::new();
        for obj in split_doc.objects.values() {
            collect_references(obj, &mut refs);
        }
        for reference in &refs {
            assert!(
                split_doc.objects.contains_key(reference),
                "D2: dangling reference {reference:?} in split output"
            );
        }
        let catalog = split_doc.catalog().expect("catalog");
        assert!(
            catalog.get(b"StructTreeRoot").is_err(),
            "StructTreeRoot dropped"
        );
        assert!(catalog.get(b"OpenAction").is_err(), "OpenAction dropped");
        let acroform_empty = match catalog.get(b"AcroForm") {
            Err(_) => true,
            Ok(obj) => resolve_dict(&split_doc, obj)
                .and_then(|d| d.get(b"Fields").ok().cloned())
                .map(|f| matches!(f, Object::Array(ref items) if items.is_empty()))
                .unwrap_or(true),
        };
        assert!(
            acroform_empty,
            "AcroForm for removed page must be gone/empty"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn encode_pdf_text_stores_raw_winansi_no_double_escape_d6() {
        let cases: &[(&str, &[u8])] = &[
            ("José", b"Jos\xe9"),
            ("ACME (UK)", b"ACME (UK)"),
            ("line1\nline2", b"line1\nline2"),
            ("back\\slash", b"back\\slash"),
        ];
        for (input, expected) in cases {
            match encode_pdf_text(input) {
                Object::String(bytes, _) => {
                    assert_eq!(
                        &bytes, expected,
                        "D6: raw /V bytes for {input:?} (double-escaping adds backslashes)"
                    );
                    assert_eq!(decode_pdf_text(&bytes), *input, "roundtrip {input:?}");
                }
                other => panic!("expected String for {input:?}, got {other:?}"),
            }
        }
        assert_eq!(winansi_bytes("a\nb\rc\td"), b"a\nb\rc\td");
    }

    fn single_field_form(tag: &str) -> (PathBuf, ObjectId) {
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));
        let mut field = Dictionary::new();
        field.set("Type", Object::Name(b"Annot".to_vec()));
        field.set("Subtype", Object::Name(b"Widget".to_vec()));
        field.set("FT", Object::Name(b"Tx".to_vec()));
        field.set("T", Object::string_literal("FullName"));
        field.set("V", Object::string_literal(""));
        field.set("DA", Object::string_literal("/Helv 12 Tf 0 g"));
        field.set(
            "Rect",
            Object::Array(vec![
                Object::Integer(72),
                Object::Integer(600),
                Object::Integer(300),
                Object::Integer(620),
            ]),
        );
        let field_id = doc.add_object(Object::Dictionary(field));
        let content_id = add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (FormPage) Tj ET\n".to_vec(),
        );
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(font_id));
        let mut resources = Dictionary::new();
        resources.set("Font", Object::Dictionary(fonts));
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(root_id));
        page.set("MediaBox", mediabox(612, 792));
        page.set("Contents", Object::Reference(content_id));
        page.set("Resources", Object::Dictionary(resources));
        page.set("Annots", Object::Array(vec![Object::Reference(field_id)]));
        let page_id = doc.add_object(Object::Dictionary(page));
        if let Ok(f) = doc.get_dictionary_mut(field_id) {
            f.set("P", Object::Reference(page_id));
        }
        let mut acro = Dictionary::new();
        acro.set("Fields", Object::Array(vec![Object::Reference(field_id)]));
        let src = finish_doc(
            &mut doc,
            root_id,
            &[page_id],
            &[("AcroForm", Object::Dictionary(acro))],
            tag,
        );
        (src, field_id)
    }

    #[test]
    fn fill_form_v_bytes_are_raw_winansi_d6() {
        let (src, _field_id) = single_field_form("d6-form-src");
        for value in ["José", "ACME (UK)", "line1\nline2"] {
            let out = temp_path("d6-form-out");
            let mut values = std::collections::BTreeMap::new();
            values.insert("FullName".to_string(), FieldValue::Text(value.to_string()));
            fill_form(&src, &out, &values, false).expect("fill");
            let doc = Document::load(&out).expect("reload filled");
            let fields = list_fields(&out).expect("list fields");
            let field = fields
                .iter()
                .find(|f| f.name == "FullName")
                .expect("FullName listed");
            assert_eq!(
                field.value.as_deref(),
                Some(value),
                "D6: /V must round-trip {value:?}, got {:?}",
                field.value
            );
            // Raw bytes in the reloaded /V must be the WinAnsi bytes with
            // no stray escape backslashes.
            let catalog = doc.catalog().expect("catalog").clone();
            let acro =
                resolve_dict(&doc, catalog.get(b"AcroForm").expect("AcroForm")).expect("acro dict");
            let kept = acro
                .get(b"Fields")
                .and_then(Object::as_array)
                .expect("Fields")
                .first()
                .and_then(|f| f.as_reference().ok())
                .expect("field ref");
            let field_dict = doc.get_dictionary(kept).expect("field dict");
            match field_dict.get(b"V").expect("V") {
                Object::String(bytes, _) => {
                    assert_eq!(
                        bytes,
                        &winansi_bytes(value),
                        "D6: stored /V bytes for {value:?}"
                    );
                    assert!(
                        !bytes.contains(&b'\\'),
                        "D6: stray backslash in /V for {value:?}: {bytes:?}"
                    );
                }
                other => panic!("expected /V string, got {other:?}"),
            }
            let _ = std::fs::remove_file(&out);
        }
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn stamp_after_unbalanced_cm_is_wrapped_d13() {
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));
        let page_id = text_page(&mut doc, font_id, root_id, "BaseText");
        // Append an unbalanced cm to the page content.
        let content_id = {
            let page = doc.get_dictionary(page_id).expect("page").clone();
            page.get(b"Contents")
                .and_then(Object::as_reference)
                .expect("content ref")
        };
        if let Ok(Object::Stream(stream)) = doc.get_object_mut(content_id) {
            // add_stream_object compressed the stream; decompress first so
            // appending the cm leaves a valid stream.
            let plain = stream
                .decompressed_content()
                .unwrap_or_else(|_| stream.content.clone());
            stream.content = plain;
            stream.content.extend_from_slice(b"0.5 0 0 0.5 0 0 cm\n");
            let _ = stream.dict.remove(b"Filter");
            let _ = stream.dict.remove(b"DecodeParms");
            let len = stream.content.len() as i64;
            stream.dict.set("Length", Object::Integer(len));
        }
        let src = finish_doc(&mut doc, root_id, &[page_id], &[], "d13-src");

        let out = temp_path("d13-out");
        stamp_text(
            &src,
            &out,
            None,
            "StampText",
            100.0,
            200.0,
            12.0,
            0.0,
            1.0,
            [0.0, 0.0, 0.0],
            "Helvetica",
        )
        .expect("stamp");
        let stamped = Document::load(&out).expect("reload stamped");
        let out_page_id = *stamped.get_pages().get(&1).expect("page 1");
        let streams = ordered_page_contents(&stamped, out_page_id);
        let joined = streams.join("\n@@STREAM@@\n");
        assert!(
            joined.contains("0.5 0 0 0.5 0 0 cm"),
            "original cm kept: {joined}"
        );
        assert!(joined.contains("StampText"), "stamp text present: {joined}");
        // The original content must be wrapped in q ... Q before the stamp,
        // so the leftover cm cannot rescale/translate the stamp. The wrap
        // is in place (q at the start of the first original stream, Q at
        // the end of the last), so assert on the concatenated stream order.
        let q_pos = joined
            .find("\nq\n")
            .or_else(|| {
                if joined.starts_with("q\n") {
                    Some(0)
                } else {
                    None
                }
            })
            .expect("D13: q wrapper missing");
        let cm_pos = joined.find("0.5 0 0 0.5 0 0 cm").expect("cm kept");
        let big_q_pos = joined[cm_pos..]
            .find("\nQ\n")
            .map(|rel| cm_pos + rel)
            .expect("D13: Q wrapper missing after cm");
        let stamp_pos = joined.find(" Tm ").expect("stamp Tm");
        assert!(q_pos < cm_pos, "D13: q must precede original cm: {joined}");
        assert!(
            big_q_pos > cm_pos && big_q_pos < stamp_pos,
            "D13: Q must close original content before the stamp Tm"
        );
        // Extractor geometry: stamp at x=100 must not be halved by the cm.
        let bytes = std::fs::read(&out).expect("read out");
        let pages = razorpdf_core::extractor::extract_document(&bytes, "stamped.pdf")
            .expect("extract stamped");
        let span = pages[0]
            .spans
            .iter()
            .find(|s| s.text.contains("StampText"))
            .expect("stamp span extracted");
        assert!(
            (span.bbox.x0 - 100.0).abs() < 5.0,
            "D13: stamp x0 must be ~100 (unscaled), got {}",
            span.bbox.x0
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn stamp_into_indirect_contents_array_d14() {
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));
        let s1 = add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (FirstPart) Tj ET\n".to_vec(),
        );
        let s2 = add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 650 Td (SecondPart) Tj ET\n".to_vec(),
        );
        let array_id = doc.add_object(Object::Array(vec![
            Object::Reference(s1),
            Object::Reference(s2),
        ]));
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(font_id));
        let mut resources = Dictionary::new();
        resources.set("Font", Object::Dictionary(fonts));
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(root_id));
        page.set("MediaBox", mediabox(612, 792));
        page.set("Contents", Object::Reference(array_id));
        page.set("Resources", Object::Dictionary(resources));
        let page_id = doc.add_object(Object::Dictionary(page));
        let src = finish_doc(&mut doc, root_id, &[page_id], &[], "d14-src");

        let out = temp_path("d14-out");
        stamp_text(
            &src,
            &out,
            None,
            "StampText",
            72.0,
            200.0,
            12.0,
            0.0,
            1.0,
            [0.0, 0.0, 0.0],
            "Helvetica",
        )
        .expect("stamp into indirect contents array");
        // razorpdf-core must parse the output cleanly (pre-fix it rejected
        // the array-of-reference-to-array).
        let texts = extracted_text(&out);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("FirstPart"), "{}", texts[0]);
        assert!(texts[0].contains("SecondPart"), "{}", texts[0]);
        assert!(texts[0].contains("StampText"), "{}", texts[0]);
        // Flat Contents: every item must resolve directly to a stream.
        let stamped = Document::load(&out).expect("reload stamped");
        let out_page_id = *stamped.get_pages().get(&1).expect("page 1");
        let contents = stamped
            .get_dictionary(out_page_id)
            .expect("page dict")
            .get(b"Contents")
            .expect("contents")
            .clone();
        let items = match &contents {
            Object::Array(items) => items.clone(),
            other => panic!("D14: Contents must be a flat array, got {other:?}"),
        };
        assert!(items.len() >= 3, "expected >=3 content streams: {items:?}");
        for item in &items {
            let id = item
                .as_reference()
                .unwrap_or_else(|_| panic!("D14: Contents item must be a ref, got {item:?}"));
            assert!(
                matches!(stamped.get_object(id), Ok(Object::Stream(_))),
                "D14: Contents item {id:?} must resolve to a stream"
            );
        }
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn decrypt_surfaces_real_cause_for_non_auth_failure_d33() {
        // A file merely containing the /Encrypt marker but failing to load
        // for a non-auth reason must NOT be reported as "incorrect password".
        let fake = write_pdf(
            "d33-fake-enc",
            b"%PDF-1.7 this is not a parseable pdf /Encrypt garbage bytes",
        );
        // Built at runtime so no password literal appears in the source.
        let any_password: String = 's'.to_string().repeat(11);
        let err = decrypt(&fake, &temp_path("d33-out"), &any_password)
            .expect_err("garbage decrypt must fail");
        assert!(matches!(err, EditError::Decrypt { .. }), "{err:?}");
        assert!(
            !err.to_string().contains("incorrect password"),
            "D33: non-auth failure mislabelled as incorrect password: {err}"
        );
        // A genuine wrong password on a real encrypted file still says so.
        let src = write_pdf(
            "d33-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let enc = temp_path("d33-enc");
        let user: String = 'u'.to_string().repeat(10);
        let owner: String = 'o'.to_string().repeat(10);
        encrypt(&src, &enc, &user, &owner).expect("encrypt");
        let wrong: String = 'w'.to_string().repeat(10);
        let err = decrypt(&enc, &temp_path("d33-dec"), &wrong).expect_err("wrong password");
        assert!(
            err.to_string().contains("incorrect password"),
            "D33: wrong password must still be reported as such: {err}"
        );
        assert!(!err.to_string().contains(&wrong), "password leaked: {err}");
        let _ = std::fs::remove_file(&fake);
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&enc);
    }

    #[test]
    fn random_key_is_fresh_nonzero_and_rejects_simulated_zero_d11() {
        // Real source (getrandom/OS CSPRNG, incl. Windows): two calls
        // must differ and neither may be the all-zero weak key. If the
        // real source were replaced by a constant/zero fill, the
        // assert_ne / nonzero checks below fail — this is what the
        // pre-seam Linux-only test could not prove for the Windows path.
        let path = temp_path("d11-key");
        let a = random_key(&path).expect("random_key a");
        let b = random_key(&path).expect("random_key b");
        assert_eq!(a.len(), 32);
        assert_ne!(a, b, "D11: successive random keys must differ");
        assert!(b.iter().any(|&byte| byte != 0), "D11: key b all-zero");
        assert!(a.iter().any(|&byte| byte != 0), "D11: key a all-zero");

        // Simulated zero RNG (injectable source): must be rejected with
        // a typed error naming the cause — removing the all-zero guard
        // in random_key_with makes this assertion fail.
        let err = random_key_with(&path, &mut |buf| {
            buf.fill(0);
            Ok(())
        })
        .expect_err("D11: simulated zero RNG must be rejected");
        assert!(
            matches!(err, EditError::Encrypt { .. }),
            "D11: expected Encrypt error, got {err:?}"
        );
        assert!(
            err.to_string().contains("all-zero"),
            "D11: error must name the all-zero cause: {err}"
        );

        // Simulated failing RNG: surfaces as a typed Encrypt error, and
        // the simulated constant source below demonstrates the detector
        // used above: a constant fill makes successive keys EQUAL, which
        // is exactly what assert_ne rejects for the real source.
        let err = random_key_with(&path, &mut |_buf| Err("simulated rng failure".to_string()))
            .expect_err("D11: simulated RNG failure must surface");
        assert!(
            err.to_string().contains("simulated rng failure"),
            "D11: source failure must be named: {err}"
        );
        let c1 = random_key_with(&path, &mut |buf| {
            buf.fill(0xAB);
            Ok(())
        })
        .expect("constant fill is nonzero");
        let c2 = random_key_with(&path, &mut |buf| {
            buf.fill(0xAB);
            Ok(())
        })
        .expect("constant fill is nonzero");
        assert_eq!(
            c1, c2,
            "D11: a constant RNG yields equal keys — the freshness \
             assert_ne above is what catches this in the real source"
        );
    }

    #[test]
    fn split_drops_separate_widget_field_d2_partial() {
        const MARKER: &[u8] = b"REMOVEDMARKERXYZ";
        fn make_widget(doc: &mut Document, page: ObjectId, parent: ObjectId) -> ObjectId {
            let mut widget = Dictionary::new();
            widget.set("Type", Object::Name(b"Annot".to_vec()));
            widget.set("Subtype", Object::Name(b"Widget".to_vec()));
            widget.set("P", Object::Reference(page));
            widget.set("Parent", Object::Reference(parent));
            widget.set(
                "Rect",
                Object::Array(vec![
                    Object::Integer(72),
                    Object::Integer(600),
                    Object::Integer(300),
                    Object::Integer(620),
                ]),
            );
            let widget_id = doc.add_object(Object::Dictionary(widget));
            if let Ok(page_dict) = doc.get_dictionary_mut(page) {
                let mut annots = match page_dict.get(b"Annots") {
                    Ok(Object::Array(items)) => items.clone(),
                    _ => Vec::new(),
                };
                annots.push(Object::Reference(widget_id));
                page_dict.set("Annots", Object::Array(annots));
            }
            widget_id
        }
        fn make_field(doc: &mut Document, name: &str, value: &str) -> ObjectId {
            let mut field = Dictionary::new();
            field.set("FT", Object::Name(b"Tx".to_vec()));
            field.set("T", Object::string_literal(name));
            field.set("V", Object::string_literal(value));
            doc.add_object(Object::Dictionary(field))
        }
        fn set_kids(doc: &mut Document, field_id: ObjectId, kids: &[ObjectId]) {
            if let Ok(dict) = doc.get_dictionary_mut(field_id) {
                dict.set(
                    "Kids",
                    Object::Array(kids.iter().map(|id| Object::Reference(*id)).collect()),
                );
            }
        }

        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));
        let p1 = text_page(&mut doc, font_id, root_id, "KEPTONE");
        let p2 = text_page(&mut doc, font_id, root_id, "REMOVEDMARKERXYZ");

        // Separate field + widget kid on the REMOVED page (reviewer probe).
        let secret_id = make_field(&mut doc, "SecretField", "REMOVEDMARKERXYZ");
        let secret_widget = make_widget(&mut doc, p2, secret_id);
        set_kids(&mut doc, secret_id, &[secret_widget]);
        // Separate field + widget kid on the KEPT page: must survive.
        let keep_id = make_field(&mut doc, "KeepField", "KEPTVAL");
        let keep_widget = make_widget(&mut doc, p1, keep_id);
        set_kids(&mut doc, keep_id, &[keep_widget]);
        // Multi-widget field spanning kept + removed pages: must survive
        // with only its kept-page kid.
        let multi_id = make_field(&mut doc, "MultiField", "MULTIVAL");
        let multi_widget_kept = make_widget(&mut doc, p1, multi_id);
        let multi_widget_gone = make_widget(&mut doc, p2, multi_id);
        set_kids(&mut doc, multi_id, &[multi_widget_kept, multi_widget_gone]);

        let mut acro = Dictionary::new();
        acro.set(
            "Fields",
            Object::Array(vec![
                Object::Reference(secret_id),
                Object::Reference(keep_id),
                Object::Reference(multi_id),
            ]),
        );
        let src = finish_doc(
            &mut doc,
            root_id,
            &[p1, p2],
            &[("AcroForm", Object::Dictionary(acro))],
            "d2p-src",
        );

        let out = temp_path("d2p-out");
        let report = split(&src, "1", &out, None).expect("split keeping page 1");
        assert_eq!(report.page_count, 1);

        let fields = list_fields(&out).expect("list_fields on split output");
        let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        assert!(
            !names.contains(&"SecretField"),
            "D2-partial: separate-widget field on removed page must be dropped, got {names:?} ({fields:?})"
        );
        let keep = fields
            .iter()
            .find(|f| f.name == "KeepField")
            .expect("D2: kept-page field must survive");
        assert_eq!(keep.value.as_deref(), Some("KEPTVAL"), "D2: {fields:?}");
        let multi = fields
            .iter()
            .find(|f| f.name == "MultiField")
            .expect("D2: multi-widget field with a kept widget must survive");
        assert_eq!(multi.value.as_deref(), Some("MULTIVAL"), "D2: {fields:?}");

        let split_doc = Document::load(&out).expect("reload split output");
        for (id, obj) in &split_doc.objects {
            assert!(
                !object_contains_marker(obj, MARKER),
                "D2-partial: marker leaked in object {id:?}"
            );
        }
        // MultiField must keep exactly its surviving (kept-page) kid.
        // (Field objects are scrubbed in place; find it by /T.)
        let mut multi_kids = None;
        for obj in split_doc.objects.values() {
            if let Some(dict) = resolve_dict(&split_doc, obj) {
                let is_multi = dict
                    .get(b"T")
                    .map(|t| matches!(t, Object::String(s, _) if s == b"MultiField"))
                    .unwrap_or(false);
                if is_multi {
                    if let Ok(Object::Array(kids)) = dict.get(b"Kids") {
                        multi_kids = Some(kids.len());
                    }
                }
            }
        }
        assert_eq!(
            multi_kids,
            Some(1),
            "D2: MultiField must keep only its kept-page widget kid"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn stamp_on_doubling_dag_contents_is_bounded_d14() {
        // ~19 array objects each referencing the previous twice: naive
        // expansion yields 2^18 = 262144 stream refs. The stamp path must
        // stay bounded by COUNT, not explode (reviewer probe, round 1).
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));
        let s1 = add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (FirstPart) Tj ET\n".to_vec(),
        );
        let mut prev = doc.add_object(Object::Array(vec![Object::Reference(s1)]));
        for _ in 0..18 {
            prev = doc.add_object(Object::Array(vec![
                Object::Reference(prev),
                Object::Reference(prev),
            ]));
        }
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(font_id));
        let mut resources = Dictionary::new();
        resources.set("Font", Object::Dictionary(fonts));
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(root_id));
        page.set("MediaBox", mediabox(612, 792));
        page.set("Contents", Object::Reference(prev));
        page.set("Resources", Object::Dictionary(resources));
        let page_id = doc.add_object(Object::Dictionary(page));
        let src = finish_doc(&mut doc, root_id, &[page_id], &[], "d14dag-src");

        let out = temp_path("d14dag-out");
        // N6: exceeding the expansion budget must surface the typed
        // error, not a silent success that reports the page as stamped.
        // Pre-fix this returned Ok with nothing stamped (and wrote out).
        let err = stamp_text(
            &src,
            &out,
            None,
            "StampText",
            72.0,
            200.0,
            12.0,
            0.0,
            1.0,
            [0.0, 0.0, 0.0],
            "Helvetica",
        )
        .expect_err("N6: stamp over the content budget must fail with the typed error");
        assert!(
            matches!(err, EditError::ContentExpansionTooLarge { .. }),
            "N6: expected ContentExpansionTooLarge, got {err:?}"
        );
        assert!(
            !out.exists(),
            "N6: no output file may be written when the budget error fires"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn expand_content_refs_budget_bounds_doubling_dag_by_count_d14() {
        // Direct COUNT assertion (no wall-clock): a doubling DAG that
        // would expand to 2^18 refs must stop at the budget with the
        // typed error, having produced at most `budget` refs; the same
        // shape within budget still expands faithfully.
        let mut doc = Document::with_version("1.7");
        let s1 = add_stream_object(&mut doc, Dictionary::new(), b"BT ET\n".to_vec());
        let mut prev = doc.add_object(Object::Array(vec![Object::Reference(s1)]));
        let mut small_top = prev;
        for level in 1..=18 {
            prev = doc.add_object(Object::Array(vec![
                Object::Reference(prev),
                Object::Reference(prev),
            ]));
            if level == 3 {
                small_top = prev;
            }
        }

        // Within budget: level-3 DAG expands to exactly 8 stream refs.
        let mut out: Vec<Object> = Vec::new();
        let mut remaining = 1_000usize;
        expand_content_refs(
            &mut doc,
            &Object::Reference(small_top),
            &mut out,
            0,
            &mut remaining,
            1_000,
        )
        .expect("within-budget expansion");
        assert_eq!(
            out.len(),
            8,
            "D14: shared arrays expand faithfully in-budget"
        );

        // Over budget: stops by count with the typed error.
        let budget = 64usize;
        let mut out: Vec<Object> = Vec::new();
        let mut remaining = budget;
        let err = expand_content_refs(
            &mut doc,
            &Object::Reference(prev),
            &mut out,
            0,
            &mut remaining,
            budget,
        )
        .expect_err("over-budget DAG expansion must fail");
        assert!(
            matches!(err, EditError::ContentExpansionTooLarge { limit } if limit == budget),
            "D14: expected typed budget error, got {err:?}"
        );
        assert!(
            out.len() <= budget,
            "D14: produced refs must be bounded by the budget, got {}",
            out.len()
        );
    }

    // ---- 0.4.2 fix A: N1 / N2 / N5 (independent review of 0.4.1) ----

    fn graph_contains_marker(doc: &Document, marker: &[u8]) -> bool {
        doc.objects
            .values()
            .any(|obj| object_contains_marker(obj, marker))
    }

    #[test]
    fn split_drops_widget_without_p_on_removed_page_n1() {
        const MARKER: &[u8] = b"SSN-MARKER-999";
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));
        let p1 = text_page(&mut doc, font_id, root_id, "KEPTONE");
        let p2 = text_page(&mut doc, font_id, root_id, "PAGE2TEXT");
        // Merged text field/widget on page 2 with NO /P (N1 trigger).
        let mut field = Dictionary::new();
        field.set("Type", Object::Name(b"Annot".to_vec()));
        field.set("Subtype", Object::Name(b"Widget".to_vec()));
        field.set("FT", Object::Name(b"Tx".to_vec()));
        field.set("T", Object::string_literal("SecretField"));
        field.set("V", Object::string_literal("SSN-MARKER-999"));
        field.set(
            "Rect",
            Object::Array(vec![
                Object::Integer(72),
                Object::Integer(600),
                Object::Integer(300),
                Object::Integer(620),
            ]),
        );
        let field_id = doc.add_object(Object::Dictionary(field));
        if let Ok(page) = doc.get_dictionary_mut(p2) {
            page.set("Annots", Object::Array(vec![Object::Reference(field_id)]));
        }
        let mut acro = Dictionary::new();
        acro.set("Fields", Object::Array(vec![Object::Reference(field_id)]));
        let src = finish_doc(
            &mut doc,
            root_id,
            &[p1, p2],
            &[("AcroForm", Object::Dictionary(acro))],
            "n1-src",
        );
        // Non-vacuous: the source really carries the marker value.
        let src_doc = Document::load(&src).expect("load src");
        assert!(
            graph_contains_marker(&src_doc, MARKER),
            "N1: fixture source must contain the marker before split"
        );
        let out = temp_path("n1-out");
        let report = split(&src, "1", &out, None).expect("split keeping page 1");
        assert_eq!(report.page_count, 1);
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            !graph_contains_marker(&out_doc, MARKER),
            "N1: /V marker of a /P-less widget on a removed page leaked into split output"
        );
        let fields = list_fields(&out).expect("list_fields on split output");
        assert!(
            fields.iter().all(|f| f.name != "SecretField"),
            "N1: removed-page field must not be in /Fields: {fields:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn split_keeps_widget_with_stale_p_on_kept_page_n1() {
        const MARKER: &[u8] = b"KEPTFIELDVAL";
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));
        let p1 = text_page(&mut doc, font_id, root_id, "KEPTONE");
        let p2 = text_page(&mut doc, font_id, root_id, "PAGE2TEXT");
        // Widget listed in the KEPT page's /Annots, but its /P is stale
        // (points at the removed page 2). It must survive (N1 reverse).
        let mut field = Dictionary::new();
        field.set("Type", Object::Name(b"Annot".to_vec()));
        field.set("Subtype", Object::Name(b"Widget".to_vec()));
        field.set("FT", Object::Name(b"Tx".to_vec()));
        field.set("T", Object::string_literal("KeptField"));
        field.set("V", Object::string_literal("KEPTFIELDVAL"));
        field.set("P", Object::Reference(p2));
        field.set(
            "Rect",
            Object::Array(vec![
                Object::Integer(72),
                Object::Integer(600),
                Object::Integer(300),
                Object::Integer(620),
            ]),
        );
        let field_id = doc.add_object(Object::Dictionary(field));
        if let Ok(page) = doc.get_dictionary_mut(p1) {
            page.set("Annots", Object::Array(vec![Object::Reference(field_id)]));
        }
        let mut acro = Dictionary::new();
        acro.set("Fields", Object::Array(vec![Object::Reference(field_id)]));
        let src = finish_doc(
            &mut doc,
            root_id,
            &[p1, p2],
            &[("AcroForm", Object::Dictionary(acro))],
            "n1b-src",
        );
        let src_doc = Document::load(&src).expect("load src");
        assert!(
            graph_contains_marker(&src_doc, MARKER),
            "N1b: fixture source must contain the kept marker"
        );
        let out = temp_path("n1b-out");
        let report = split(&src, "1", &out, None).expect("split keeping page 1");
        assert_eq!(report.page_count, 1);
        let fields = list_fields(&out).expect("list_fields on split output");
        let kept = fields
            .iter()
            .find(|f| f.name == "KeptField")
            .expect("N1b: widget on kept page with stale /P must survive in /Fields");
        assert_eq!(
            kept.value.as_deref(),
            Some("KEPTFIELDVAL"),
            "N1b: {fields:?}"
        );
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, MARKER),
            "N1b: kept field value must remain in the output graph"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn split_prunes_shared_resources_xobjects_n2() {
        fn image_stream(doc: &mut Document, marker: &[u8]) -> ObjectId {
            let mut dict = Dictionary::new();
            dict.set("Type", Object::Name(b"XObject".to_vec()));
            dict.set("Subtype", Object::Name(b"Image".to_vec()));
            dict.set("Width", Object::Integer(1));
            dict.set("Height", Object::Integer(1));
            dict.set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
            dict.set("BitsPerComponent", Object::Integer(8));
            doc.add_object(Object::Stream(lopdf::Stream::new(dict, marker.to_vec())))
        }
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));

        let scan1 = image_stream(&mut doc, b"SCANONE-111");
        let scan2 = image_stream(&mut doc, b"SCANTWO-222");
        let scan3 = image_stream(&mut doc, b"SCANTHREE-333");
        // Form XObject used by page 1; inside it, /Inner draws scan 1.
        let mut form_xo = Dictionary::new();
        form_xo.set("Inner", Object::Reference(scan1));
        let mut form_res_inner = Dictionary::new();
        form_res_inner.set("XObject", Object::Dictionary(form_xo));
        let mut form_resources = Dictionary::new();
        form_resources.set("Font", Object::Dictionary(Dictionary::new()));
        let mut form_dict = Dictionary::new();
        form_dict.set("Type", Object::Name(b"XObject".to_vec()));
        form_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        form_dict.set(
            "BBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(10),
                Object::Integer(10),
            ]),
        );
        form_dict.set("Resources", Object::Dictionary(form_res_inner));
        let _ = form_resources;
        let form_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            form_dict,
            b"q /Inner Do Q\n".to_vec(),
        )));
        // ONE shared /Resources object for all three pages.
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(font_id));
        let mut xobjects = Dictionary::new();
        xobjects.set("Fm", Object::Reference(form_id));
        xobjects.set("I1", Object::Reference(scan1));
        xobjects.set("I2", Object::Reference(scan2));
        xobjects.set("I3", Object::Reference(scan3));
        let mut shared = Dictionary::new();
        shared.set("Font", Object::Dictionary(fonts));
        shared.set("XObject", Object::Dictionary(xobjects));
        let shared_id = doc.add_object(Object::Dictionary(shared));

        let make_page = |doc: &mut Document, content: &[u8]| -> ObjectId {
            let content_id = add_stream_object(doc, Dictionary::new(), content.to_vec());
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", Object::Reference(content_id));
            page.set("Resources", Object::Reference(shared_id));
            doc.add_object(Object::Dictionary(page))
        };
        let p1 = make_page(
            &mut doc,
            b"q /Fm Do Q BT /F1 11 Tf 72 700 Td (PAGEONE) Tj ET\n",
        );
        let p2 = make_page(&mut doc, b"q /I2 Do Q\n");
        let p3 = make_page(&mut doc, b"q /I3 Do Q\n");
        // Annotation on KEPT page 1 whose appearance draws /I3: I3 must
        // survive even though page 1's own content never draws it. (The
        // appearance stream is indirect: inline streams in a dictionary
        // do not survive a save/load round-trip.)
        let ap_stream_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            Dictionary::new(),
            b"/I3 Do\n".to_vec(),
        )));
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_stream_id));
        let mut annot = Dictionary::new();
        annot.set("Type", Object::Name(b"Annot".to_vec()));
        annot.set("Subtype", Object::Name(b"Stamp".to_vec()));
        annot.set("Rect", mediabox(100, 100));
        annot.set("AP", Object::Dictionary(ap));
        let annot_id = doc.add_object(Object::Dictionary(annot));
        if let Ok(page) = doc.get_dictionary_mut(p1) {
            page.set("Annots", Object::Array(vec![Object::Reference(annot_id)]));
        }

        let src = finish_doc(&mut doc, root_id, &[p1, p2, p3], &[], "n2-src");
        let src_doc = Document::load(&src).expect("load src");
        assert!(
            graph_contains_marker(&src_doc, b"SCANTWO-222"),
            "N2: fixture source must contain scan 2 before split"
        );
        let out = temp_path("n2-out");
        let report = split(&src, "1", &out, None).expect("split keeping page 1");
        assert_eq!(report.page_count, 1);
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            !graph_contains_marker(&out_doc, b"SCANTWO-222"),
            "N2: removed page 2's scan leaked through the shared /Resources"
        );
        assert!(
            graph_contains_marker(&out_doc, b"SCANONE-111"),
            "N2: kept page's scan (via nested form) must remain reachable"
        );
        assert!(
            graph_contains_marker(&out_doc, b"SCANTHREE-333"),
            "N2: annotation-used XObject on the kept page must remain reachable"
        );
        // The kept page's /XObject names: Fm and I3 kept, I2 dropped.
        let out_page_id = *out_doc.get_pages().get(&1).expect("page 1");
        let page_dict = out_doc.get_dictionary(out_page_id).expect("page dict");
        let resources = resolve_dict(&out_doc, page_dict.get(b"Resources").expect("resources"))
            .expect("resources dict");
        let xobjs = resolve_dict(&out_doc, resources.get(b"XObject").expect("xobject dict"))
            .expect("xobject entries");
        let keys: Vec<String> = xobjs
            .iter()
            .map(|(k, _)| String::from_utf8_lossy(k).into_owned())
            .collect();
        assert!(
            keys.iter().any(|k| k == "Fm"),
            "N2: Fm must be kept: {keys:?}"
        );
        assert!(
            keys.iter().any(|k| k == "I3"),
            "N2: I3 (annot-used) must be kept: {keys:?}"
        );
        assert!(
            !keys.iter().any(|k| k == "I2"),
            "N2: I2 (removed page's scan) must be dropped from kept resources: {keys:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn split_prunes_xobject_name_collision_across_namespaces_n2() {
        fn image_stream(doc: &mut Document, marker: &[u8]) -> ObjectId {
            let mut dict = Dictionary::new();
            dict.set("Type", Object::Name(b"XObject".to_vec()));
            dict.set("Subtype", Object::Name(b"Image".to_vec()));
            dict.set("Width", Object::Integer(1));
            dict.set("Height", Object::Integer(1));
            dict.set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
            dict.set("BitsPerComponent", Object::Integer(8));
            doc.add_object(Object::Stream(lopdf::Stream::new(dict, marker.to_vec())))
        }
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));

        let removed_scan = image_stream(&mut doc, b"REMOVEDSCAN-COLLIDE");
        let kept_scan = image_stream(&mut doc, b"KEPTSCAN-COLLIDE");
        // Kept form: its OWN /Resources maps /I1 to the kept scan and
        // its stream draws /I1. That /I1 is a different namespace entry
        // from the page-level /I1 below.
        let mut form_xo = Dictionary::new();
        form_xo.set("I1", Object::Reference(kept_scan));
        let mut form_resources = Dictionary::new();
        form_resources.set("XObject", Object::Dictionary(form_xo));
        let mut form_dict = Dictionary::new();
        form_dict.set("Type", Object::Name(b"XObject".to_vec()));
        form_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        form_dict.set(
            "BBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(10),
                Object::Integer(10),
            ]),
        );
        form_dict.set("Resources", Object::Dictionary(form_resources));
        let form_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            form_dict,
            b"q /I1 Do Q\n".to_vec(),
        )));
        // Shared page /Resources: page-level /I1 is the REMOVED page's
        // scan; /Fm is the kept form above.
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(font_id));
        let mut xobjects = Dictionary::new();
        xobjects.set("Fm", Object::Reference(form_id));
        xobjects.set("I1", Object::Reference(removed_scan));
        let mut shared = Dictionary::new();
        shared.set("Font", Object::Dictionary(fonts));
        shared.set("XObject", Object::Dictionary(xobjects));
        let shared_id = doc.add_object(Object::Dictionary(shared));

        let make_page = |doc: &mut Document, content: &[u8]| -> ObjectId {
            let content_id = add_stream_object(doc, Dictionary::new(), content.to_vec());
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", Object::Reference(content_id));
            page.set("Resources", Object::Reference(shared_id));
            doc.add_object(Object::Dictionary(page))
        };
        // Kept page draws /Fm only (never page-level /I1). Removed page
        // draws page-level /I1.
        let p1 = make_page(
            &mut doc,
            b"q /Fm Do Q BT /F1 11 Tf 72 700 Td (KEPTPAGE) Tj ET\n",
        );
        let p2 = make_page(&mut doc, b"q /I1 Do Q\n");

        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n2-collision-src");
        let src_doc = Document::load(&src).expect("load src");
        // Non-vacuous: both scans really are in the source graph.
        assert!(
            graph_contains_marker(&src_doc, b"REMOVEDSCAN-COLLIDE"),
            "N2 collision: fixture source must contain the removed scan"
        );
        assert!(
            graph_contains_marker(&src_doc, b"KEPTSCAN-COLLIDE"),
            "N2 collision: fixture source must contain the kept scan"
        );
        let out = temp_path("n2-collision-out");
        let report = split(&src, "1", &out, None).expect("split keeping page 1");
        assert_eq!(report.page_count, 1);
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-COLLIDE"),
            "N2 collision: removed page's page-level /I1 scan leaked \
             (a nested form's own /I1 must not keep the page-level /I1)"
        );
        assert!(
            graph_contains_marker(&out_doc, b"KEPTSCAN-COLLIDE"),
            "N2 collision: kept form's own /I1 scan must survive"
        );
        // Kept page-level /XObject: /Fm kept, /I1 pruned.
        let out_page_id = *out_doc.get_pages().get(&1).expect("page 1");
        let page_dict = out_doc.get_dictionary(out_page_id).expect("page dict");
        let resources = resolve_dict(&out_doc, page_dict.get(b"Resources").expect("resources"))
            .expect("resources dict");
        let xobjs = resolve_dict(&out_doc, resources.get(b"XObject").expect("xobject dict"))
            .expect("xobject entries");
        let keys: Vec<String> = xobjs
            .iter()
            .map(|(k, _)| String::from_utf8_lossy(k).into_owned())
            .collect();
        assert!(
            keys.iter().any(|k| k == "Fm"),
            "N2 collision: Fm must be kept: {keys:?}"
        );
        assert!(
            !keys.iter().any(|k| k == "I1"),
            "N2 collision: page-level I1 (removed scan) must be pruned: {keys:?}"
        );
        // The kept form's own /I1 still resolves to the kept scan bytes.
        let fm_obj = xobjs.get(b"Fm").expect("Fm entry").clone();
        let fm_id = fm_obj.as_reference().expect("Fm is a reference");
        let fm_stream = match out_doc.get_object(fm_id).expect("Fm object") {
            Object::Stream(s) => s.clone(),
            other => panic!("N2 collision: Fm must be a form stream, got {other:?}"),
        };
        let fm_resources = resolve_dict(
            &out_doc,
            fm_stream.dict.get(b"Resources").expect("form resources"),
        )
        .expect("form resources dict");
        let fm_xobjs = resolve_dict(
            &out_doc,
            fm_resources.get(b"XObject").expect("form xobjects"),
        )
        .expect("form xobject entries");
        let kept_ref = fm_xobjs
            .get(b"I1")
            .expect("form /I1 entry")
            .as_reference()
            .expect("form /I1 is a reference");
        let kept_bytes = match out_doc.get_object(kept_ref).expect("kept scan object") {
            Object::Stream(s) => s.content.clone(),
            other => panic!("N2 collision: kept scan must be a stream, got {other:?}"),
        };
        assert_eq!(
            kept_bytes, b"KEPTSCAN-COLLIDE",
            "N2 collision: kept form's /I1 must still resolve to the kept scan"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    // ---- 0.4.2 fix C: split claim scope (P6) ----
    // `split` prunes only page-level `/XObject` entries from a shared
    // `/Resources`; other categories (`/Pattern`, ...) are NOT pruned.
    // This test pins that documented residual: the pattern used only by
    // the removed page stays reachable from the kept page, while the
    // removed page's `/XObject` in the SAME shared resources is pruned.
    // If `/Pattern` pruning is ever added, this test must fail and the
    // `split` docs must be widened to match.
    #[test]
    fn split_does_not_prune_shared_pattern_resource_p6() {
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));

        // Tiling pattern stream used only by removed page 2.
        let mut pattern_dict = Dictionary::new();
        pattern_dict.set("Type", Object::Name(b"Pattern".to_vec()));
        pattern_dict.set("PatternType", Object::Integer(1));
        pattern_dict.set("PaintType", Object::Integer(1));
        pattern_dict.set("TilingType", Object::Integer(1));
        pattern_dict.set("BBox", mediabox(10, 10));
        pattern_dict.set("XStep", Object::Integer(10));
        pattern_dict.set("YStep", Object::Integer(10));
        pattern_dict.set("Resources", Object::Dictionary(Dictionary::new()));
        let pattern_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            pattern_dict,
            b"PATTERN-MARKER-777\n".to_vec(),
        )));
        // Image XObject also used only by removed page 2.
        let mut img_dict = Dictionary::new();
        img_dict.set("Type", Object::Name(b"XObject".to_vec()));
        img_dict.set("Subtype", Object::Name(b"Image".to_vec()));
        img_dict.set("Width", Object::Integer(1));
        img_dict.set("Height", Object::Integer(1));
        img_dict.set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
        img_dict.set("BitsPerComponent", Object::Integer(8));
        let removed_scan = doc.add_object(Object::Stream(lopdf::Stream::new(
            img_dict,
            b"REMOVED-XOBJECT-888".to_vec(),
        )));

        // ONE shared /Resources object for both pages: Font + Pattern + XObject.
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(font_id));
        let mut patterns = Dictionary::new();
        patterns.set("Pat1", Object::Reference(pattern_id));
        let mut xobjects = Dictionary::new();
        xobjects.set("I2", Object::Reference(removed_scan));
        let mut shared = Dictionary::new();
        shared.set("Font", Object::Dictionary(fonts));
        shared.set("Pattern", Object::Dictionary(patterns));
        shared.set("XObject", Object::Dictionary(xobjects));
        let shared_id = doc.add_object(Object::Dictionary(shared));

        let make_page = |doc: &mut Document, content: &[u8]| -> ObjectId {
            let content_id = add_stream_object(doc, Dictionary::new(), content.to_vec());
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", Object::Reference(content_id));
            page.set("Resources", Object::Reference(shared_id));
            doc.add_object(Object::Dictionary(page))
        };
        let p1 = make_page(&mut doc, b"BT /F1 11 Tf 72 700 Td (KEPTONE) Tj ET\n");
        let p2 = make_page(
            &mut doc,
            b"/Pattern cs /Pat1 scn 0 0 10 10 re f q /I2 Do Q\n",
        );

        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "p6-src");
        let src_doc = Document::load(&src).expect("load src");
        // Non-vacuous: both markers really are in the source graph.
        assert!(
            graph_contains_marker(&src_doc, b"PATTERN-MARKER-777"),
            "P6: fixture source must contain the pattern marker before split"
        );
        assert!(
            graph_contains_marker(&src_doc, b"REMOVED-XOBJECT-888"),
            "P6: fixture source must contain the removed XObject marker before split"
        );
        let out = temp_path("p6-out");
        let report = split(&src, "1", &out, None).expect("split keeping page 1");
        assert_eq!(report.page_count, 1);
        let out_doc = Document::load(&out).expect("reload split output");
        // The pruned category really was pruned (so the pattern residual
        // below is a scoping fact, not a split that did nothing).
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVED-XOBJECT-888"),
            "P6: removed page's /XObject must be pruned from shared /Resources"
        );
        // Documented residual: /Pattern is NOT pruned by split.
        assert!(
            graph_contains_marker(&out_doc, b"PATTERN-MARKER-777"),
            "P6: /Pattern in shared /Resources is documented as NOT pruned; \
             if this fails, /Pattern pruning was added and the split docs must be widened"
        );
        // The kept page's resources still carry the /Pat1 entry.
        let out_page_id = *out_doc.get_pages().get(&1).expect("page 1");
        let page_dict = out_doc.get_dictionary(out_page_id).expect("page dict");
        let resources = resolve_dict(&out_doc, page_dict.get(b"Resources").expect("resources"))
            .expect("resources dict");
        let pattern_entries =
            resolve_dict(&out_doc, resources.get(b"Pattern").expect("pattern dict"))
                .expect("pattern entries");
        assert!(
            pattern_entries.get(b"Pat1").is_ok(),
            "P6: kept page must still carry /Pat1 in /Pattern (documented residual)"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    // ---- 0.4.5 fix A: split integrity (N1 XFA, N2 nested shared
    // resources, N8 parse regression, N18 Type-3 CharProcs, N12 budget) ----

    fn scan_image_stream(doc: &mut Document, marker: &[u8]) -> ObjectId {
        let mut dict = Dictionary::new();
        dict.set("Type", Object::Name(b"XObject".to_vec()));
        dict.set("Subtype", Object::Name(b"Image".to_vec()));
        dict.set("Width", Object::Integer(1));
        dict.set("Height", Object::Integer(1));
        dict.set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
        dict.set("BitsPerComponent", Object::Integer(8));
        doc.add_object(Object::Stream(lopdf::Stream::new(dict, marker.to_vec())))
    }

    fn shared_xobject_resources(
        doc: &mut Document,
        font_id: ObjectId,
        entries: &[(&str, ObjectId)],
    ) -> ObjectId {
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(font_id));
        let mut xobjects = Dictionary::new();
        for (name, id) in entries {
            xobjects.set(*name, Object::Reference(*id));
        }
        let mut shared = Dictionary::new();
        shared.set("Font", Object::Dictionary(fonts));
        shared.set("XObject", Object::Dictionary(xobjects));
        doc.add_object(Object::Dictionary(shared))
    }

    #[test]
    fn split_removes_xfa_when_pages_removed_n1() {
        fn make_widget(doc: &mut Document, page: ObjectId, parent: ObjectId) -> ObjectId {
            let mut widget = Dictionary::new();
            widget.set("Type", Object::Name(b"Annot".to_vec()));
            widget.set("Subtype", Object::Name(b"Widget".to_vec()));
            widget.set("P", Object::Reference(page));
            widget.set("Parent", Object::Reference(parent));
            widget.set("Rect", mediabox(100, 100));
            let widget_id = doc.add_object(Object::Dictionary(widget));
            if let Ok(page_dict) = doc.get_dictionary_mut(page) {
                let mut annots = match page_dict.get(b"Annots") {
                    Ok(Object::Array(items)) => items.clone(),
                    _ => Vec::new(),
                };
                annots.push(Object::Reference(widget_id));
                page_dict.set("Annots", Object::Array(annots));
            }
            widget_id
        }
        fn make_field(doc: &mut Document, name: &str, value: &str, widget: ObjectId) -> ObjectId {
            let mut field = Dictionary::new();
            field.set("FT", Object::Name(b"Tx".to_vec()));
            field.set("T", Object::string_literal(name));
            field.set("V", Object::string_literal(value));
            field.set("Kids", Object::Array(vec![Object::Reference(widget)]));
            doc.add_object(Object::Dictionary(field))
        }

        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));
        let p1 = text_page(&mut doc, font_id, root_id, "KEPTONE");
        let p2 = text_page(&mut doc, font_id, root_id, "REMOVEDTWO");

        // Placeholder field ids are patched after widgets exist below by
        // building widgets first with a temp parent, then fields.
        let keep_field_holder = doc.add_object(Object::Dictionary(Dictionary::new()));
        let gone_field_holder = doc.add_object(Object::Dictionary(Dictionary::new()));
        let keep_widget = make_widget(&mut doc, p1, keep_field_holder);
        let gone_widget = make_widget(&mut doc, p2, gone_field_holder);
        // Rebuild real fields and set widget /Parent back (holders drop out).
        let keep_id = make_field(&mut doc, "KeepField", "KEPTVAL", keep_widget);
        let gone_id = make_field(&mut doc, "GoneField", "GONEVAL", gone_widget);
        for (widget, field) in [(keep_widget, keep_id), (gone_widget, gone_id)] {
            if let Ok(dict) = doc.get_dictionary_mut(widget) {
                dict.set("Parent", Object::Reference(field));
            }
        }
        let xfa_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            Dictionary::new(),
            b"<datasets><Keep>KEEPXFAVAL</Keep><Gone>REMOVEDXFAVAL</Gone></datasets>".to_vec(),
        )));
        let mut acro = Dictionary::new();
        acro.set(
            "Fields",
            Object::Array(vec![Object::Reference(keep_id), Object::Reference(gone_id)]),
        );
        acro.set(
            "XFA",
            Object::Array(vec![
                Object::string_literal("datasets"),
                Object::Reference(xfa_id),
            ]),
        );
        let acro_id = doc.add_object(Object::Dictionary(acro));

        let src = finish_doc(
            &mut doc,
            root_id,
            &[p1, p2],
            &[("AcroForm", Object::Reference(acro_id))],
            "n1xfa-src",
        );
        let src_doc = Document::load(&src).expect("load src");
        assert!(
            graph_contains_marker(&src_doc, b"REMOVEDXFAVAL"),
            "N1: fixture source must contain the removed page's XFA value"
        );
        let out = temp_path("n1xfa-out");
        let report = split(&src, "1", &out, None).expect("split keeping page 1");
        assert_eq!(report.page_count, 1);
        let out_doc = Document::load(&out).expect("reload split output");
        for obj in out_doc.objects.values() {
            if let Some(dict) = resolve_dict(&out_doc, obj) {
                assert!(
                    dict.get(b"XFA").is_err(),
                    "N1: /XFA must be removed when pages are removed"
                );
            }
            assert!(
                !object_contains_marker(obj, b"REMOVEDXFAVAL"),
                "N1: removed page's XFA datasets value leaked into split output"
            );
        }
        let fields = list_fields(&out).expect("list_fields on split output");
        assert!(
            fields.iter().any(|f| f.name == "KeepField"),
            "N1: kept-page field must survive: {fields:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn split_prunes_form_resources_sharing_page_dict_n2() {
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));
        let kept_scan = scan_image_stream(&mut doc, b"KEPTSCAN-N2SHARED");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N2SHARED");

        // Shared resource object (obj2 in the review repro): page dict AND
        // the form's own /Resources both point at it.
        let shared_id = {
            let mut xobjects = Dictionary::new();
            // /Fm patched in below once the form exists.
            xobjects.set("I1", Object::Reference(kept_scan));
            xobjects.set("I2", Object::Reference(removed_scan));
            let mut fonts = Dictionary::new();
            fonts.set("F1", Object::Reference(font_id));
            let mut shared = Dictionary::new();
            shared.set("Font", Object::Dictionary(fonts));
            shared.set("XObject", Object::Dictionary(xobjects));
            doc.add_object(Object::Dictionary(shared))
        };
        let mut form_dict = Dictionary::new();
        form_dict.set("Type", Object::Name(b"XObject".to_vec()));
        form_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        form_dict.set("BBox", mediabox(10, 10));
        form_dict.set("Resources", Object::Reference(shared_id));
        let form_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            form_dict,
            b"q /I1 Do Q\n".to_vec(),
        )));
        if let Ok(Object::Dictionary(shared)) = doc.get_object_mut(shared_id) {
            let xobjects = shared.get_mut(b"XObject").expect("xobject dict");
            if let Object::Dictionary(xo) = xobjects {
                xo.set("Fm", Object::Reference(form_id));
            }
        }

        let make_page = |doc: &mut Document, content: &[u8]| -> ObjectId {
            let content_id = add_stream_object(doc, Dictionary::new(), content.to_vec());
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", Object::Reference(content_id));
            page.set("Resources", Object::Reference(shared_id));
            doc.add_object(Object::Dictionary(page))
        };
        let p1 = make_page(&mut doc, b"q /Fm Do Q\n");
        let p2 = make_page(&mut doc, b"q /I2 Do Q\n");

        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n2shared-src");
        let src_doc = Document::load(&src).expect("load src");
        assert!(
            graph_contains_marker(&src_doc, b"REMOVEDSCAN-N2SHARED"),
            "N2 shared: fixture source must contain the removed scan"
        );
        let out = temp_path("n2shared-out");
        let report = split(&src, "1", &out, None).expect("split keeping page 1");
        assert_eq!(report.page_count, 1);
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N2SHARED"),
            "N2 shared: removed scan stayed reachable via the kept form's shared /Resources"
        );
        assert!(
            graph_contains_marker(&out_doc, b"KEPTSCAN-N2SHARED"),
            "N2 shared: kept scan drawn by the form must survive"
        );
        // The form's own (cloned) resources must keep /I1 and drop /I2.
        let out_page_id = *out_doc.get_pages().get(&1).expect("page 1");
        let page_dict = out_doc.get_dictionary(out_page_id).expect("page dict");
        let resources = resolve_dict(&out_doc, page_dict.get(b"Resources").expect("resources"))
            .expect("page resources");
        let xobjs = resolve_dict(&out_doc, resources.get(b"XObject").expect("xobject dict"))
            .expect("page xobjects");
        let fm_id = xobjs
            .get(b"Fm")
            .expect("Fm kept at page level")
            .as_reference()
            .expect("Fm reference");
        let fm_stream = match out_doc.get_object(fm_id).expect("form object") {
            Object::Stream(s) => s.clone(),
            other => panic!("N2 shared: Fm must be a form stream, got {other:?}"),
        };
        let fm_resources = resolve_dict(
            &out_doc,
            fm_stream.dict.get(b"Resources").expect("form resources"),
        )
        .expect("form resources dict");
        let fm_xobjs = resolve_dict(
            &out_doc,
            fm_resources.get(b"XObject").expect("form xobjects"),
        )
        .expect("form xobject entries");
        assert!(
            fm_xobjs.get(b"I1").is_ok(),
            "N2 shared: form-context /I1 (drawn by the form) must be kept"
        );
        assert!(
            fm_xobjs.get(b"I2").is_err(),
            "N2 shared: form-context /I2 (only removed page draws it) must be pruned"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn split_joins_contents_streams_before_parsing_n8() {
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));
        let kept_scan = scan_image_stream(&mut doc, b"KEPTSCAN-N8JOIN");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N8JOIN");
        let shared_id = shared_xobject_resources(
            &mut doc,
            font_id,
            &[("I1", kept_scan), ("I2", removed_scan)],
        );
        // Token split across the stream boundary: A ends with the name
        // operand, B starts with the operator (valid per spec).
        let a_id = add_stream_object(&mut doc, Dictionary::new(), b"q /I1".to_vec());
        let b_id = add_stream_object(&mut doc, Dictionary::new(), b"Do Q\n".to_vec());
        let mut p1 = Dictionary::new();
        p1.set("Type", Object::Name(b"Page".to_vec()));
        p1.set("Parent", Object::Reference(root_id));
        p1.set("MediaBox", mediabox(612, 792));
        p1.set(
            "Contents",
            Object::Array(vec![Object::Reference(a_id), Object::Reference(b_id)]),
        );
        p1.set("Resources", Object::Reference(shared_id));
        let p1_id = doc.add_object(Object::Dictionary(p1));
        let p2_content = add_stream_object(&mut doc, Dictionary::new(), b"q /I2 Do Q\n".to_vec());
        let mut p2 = Dictionary::new();
        p2.set("Type", Object::Name(b"Page".to_vec()));
        p2.set("Parent", Object::Reference(root_id));
        p2.set("MediaBox", mediabox(612, 792));
        p2.set("Contents", Object::Reference(p2_content));
        p2.set("Resources", Object::Reference(shared_id));
        let p2_id = doc.add_object(Object::Dictionary(p2));

        let src = finish_doc(&mut doc, root_id, &[p1_id, p2_id], &[], "n8join-src");
        let out = temp_path("n8join-out");
        let report = split(&src, "1", &out, None).expect("split keeping page 1");
        assert_eq!(report.page_count, 1);
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"KEPTSCAN-N8JOIN"),
            "N8 join: scan drawn by a token split across content streams must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N8JOIN"),
            "N8 join: removed page's scan must be pruned"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn split_resolves_indirect_filter_n8() {
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));
        let kept_scan = scan_image_stream(&mut doc, b"KEPTSCAN-N8FILTER");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N8FILTER");
        let shared_id = shared_xobject_resources(
            &mut doc,
            font_id,
            &[("I1", kept_scan), ("I2", removed_scan)],
        );
        let filter_name_id = doc.add_object(Object::Name(b"FlateDecode".to_vec()));
        let plain = format!("%{}\nq /I1 Do Q\n", "a".repeat(512)).into_bytes();
        let mut stream = lopdf::Stream::new(Dictionary::new(), plain);
        stream.compress().expect("compress fixture stream");
        stream.dict.set("Filter", Object::Reference(filter_name_id));
        let content_id = doc.add_object(Object::Stream(stream));

        let make_page = |doc: &mut Document, contents: Object| -> ObjectId {
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", contents);
            page.set("Resources", Object::Reference(shared_id));
            doc.add_object(Object::Dictionary(page))
        };
        let p1 = make_page(&mut doc, Object::Reference(content_id));
        let p2_content = add_stream_object(&mut doc, Dictionary::new(), b"q /I2 Do Q\n".to_vec());
        let p2 = make_page(&mut doc, Object::Reference(p2_content));

        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n8filter-src");
        let src_doc = Document::load(&src).expect("load src");
        let has_indirect_filter = src_doc.objects.values().any(|obj| {
            matches!(obj, Object::Stream(s)
                if matches!(s.dict.get(b"Filter"), Ok(Object::Reference(_))))
        });
        assert!(
            has_indirect_filter,
            "N8 filter: fixture source must really carry an indirect /Filter"
        );
        let out = temp_path("n8filter-out");
        let report = split(&src, "1", &out, None).expect("split keeping page 1");
        assert_eq!(report.page_count, 1);
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"KEPTSCAN-N8FILTER"),
            "N8 filter: scan drawn through an indirect-/Filter stream must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N8FILTER"),
            "N8 filter: removed page's scan must be pruned"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn split_keeps_type3_charproc_xobject_n18() {
        let mut doc = Document::with_version("1.7");
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));
        let glyph_scan = scan_image_stream(&mut doc, b"GLYPHSCAN-N18");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N18");
        // Glyph procedure with NO /Resources of its own: names resolve
        // against the page resources.
        let proc_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            Dictionary::new(),
            b"q /GlyphImg Do Q\n".to_vec(),
        )));
        let mut charprocs = Dictionary::new();
        charprocs.set("A", Object::Reference(proc_id));
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type3".to_vec()));
        font.set("Name", Object::Name(b"T3".to_vec()));
        font.set("FontBBox", mediabox(10, 10));
        font.set(
            "FontMatrix",
            Object::Array(vec![
                Object::Real(0.001),
                Object::Integer(0),
                Object::Integer(0),
                Object::Real(0.001),
                Object::Integer(0),
                Object::Integer(0),
            ]),
        );
        font.set("CharProcs", Object::Dictionary(charprocs));
        font.set("Encoding", Object::Dictionary(Dictionary::new()));
        font.set("FirstChar", Object::Integer(65));
        font.set("LastChar", Object::Integer(65));
        font.set("Widths", Object::Array(vec![Object::Integer(1000)]));
        let type3_id = doc.add_object(Object::Dictionary(font));

        let mut fonts = Dictionary::new();
        fonts.set("T3", Object::Reference(type3_id));
        let mut xobjects = Dictionary::new();
        xobjects.set("GlyphImg", Object::Reference(glyph_scan));
        xobjects.set("RemovedImg", Object::Reference(removed_scan));
        let mut shared = Dictionary::new();
        shared.set("Font", Object::Dictionary(fonts));
        shared.set("XObject", Object::Dictionary(xobjects));
        let shared_id = doc.add_object(Object::Dictionary(shared));

        let make_page = |doc: &mut Document, content: &[u8]| -> ObjectId {
            let content_id = add_stream_object(doc, Dictionary::new(), content.to_vec());
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", Object::Reference(content_id));
            page.set("Resources", Object::Reference(shared_id));
            doc.add_object(Object::Dictionary(page))
        };
        let p1 = make_page(&mut doc, b"BT /T3 24 Tf 72 700 Td (A) Tj ET\n");
        let p2 = make_page(&mut doc, b"q /RemovedImg Do Q\n");

        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n18-src");
        let src_doc = Document::load(&src).expect("load src");
        assert!(
            graph_contains_marker(&src_doc, b"GLYPHSCAN-N18"),
            "N18: fixture source must contain the glyph scan"
        );
        let out = temp_path("n18-out");
        let report = split(&src, "1", &out, None).expect("split keeping page 1");
        assert_eq!(report.page_count, 1);
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"GLYPHSCAN-N18"),
            "N18: XObject drawn only from a Type-3 CharProc must survive split"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N18"),
            "N18: removed page's scan must be pruned"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn split_repeated_content_refs_stay_bounded_n12() {
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));
        let kept_scan = scan_image_stream(&mut doc, b"KEPTSCAN-N12");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N12");
        let shared_id = shared_xobject_resources(
            &mut doc,
            font_id,
            &[("I1", kept_scan), ("I2", removed_scan)],
        );
        // One ~1 MiB INCOMPRESSIBLE stream referenced 32,768 times:
        // cloning it per reference (the pre-fix behaviour) copies
        // ~32 GiB; queueing ids and caching the decoded bytes touches
        // it once. Incompressible matters (§4): a run of 'a' deflates
        // to ~1 KB and the old copy loop moved only ~32 MB.
        let mut big = vec![b'%'];
        big.extend_from_slice(&incompressible_bytes(1024 * 1024));
        big.extend_from_slice(b"\nq /I1 Do Q\n");
        let content_id = add_stream_object(&mut doc, Dictionary::new(), big);
        let mut p1 = Dictionary::new();
        p1.set("Type", Object::Name(b"Page".to_vec()));
        p1.set("Parent", Object::Reference(root_id));
        p1.set("MediaBox", mediabox(612, 792));
        p1.set(
            "Contents",
            Object::Array(vec![Object::Reference(content_id); 32_768]),
        );
        p1.set("Resources", Object::Reference(shared_id));
        let p1_id = doc.add_object(Object::Dictionary(p1));
        let p2_content = add_stream_object(&mut doc, Dictionary::new(), b"q /I2 Do Q\n".to_vec());
        let mut p2 = Dictionary::new();
        p2.set("Type", Object::Name(b"Page".to_vec()));
        p2.set("Parent", Object::Reference(root_id));
        p2.set("MediaBox", mediabox(612, 792));
        p2.set("Contents", Object::Reference(p2_content));
        p2.set("Resources", Object::Reference(shared_id));
        let p2_id = doc.add_object(Object::Dictionary(p2));

        let src = finish_doc(&mut doc, root_id, &[p1_id, p2_id], &[], "n12-src");
        // Non-vacuous guard: the fixture stream really is ~1 MiB on
        // disk (it did not compress away).
        let src_len = std::fs::metadata(&src).expect("src metadata").len();
        assert!(
            src_len > 512 * 1024,
            "N12: fixture must stay incompressible-sized, src is {src_len} bytes"
        );
        let out = temp_path("n12-out");
        let started = std::time::Instant::now();
        let report = split(&src, "1", &out, None).expect("split keeping page 1");
        let elapsed = started.elapsed();
        eprintln!("N12 split elapsed: {elapsed:?}");
        assert_eq!(report.page_count, 1);
        assert!(
            elapsed < std::time::Duration::from_millis(5000),
            "N12: split over 32,768 references to one stream must stay bounded, took {elapsed:?}"
        );
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"KEPTSCAN-N12"),
            "N12: kept scan must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N12"),
            "N12: removed page's scan must be pruned"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn stamp_never_rewrites_indirect_filter_stream_n5a() {
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));
        let filter_name_id = doc.add_object(Object::Name(b"FlateDecode".to_vec()));
        let plain = format!(
            "BT /F1 11 Tf 72 700 Td (OriginIndText) Tj ET\n%{}\n",
            "a".repeat(300)
        )
        .into_bytes();
        let mut stream = lopdf::Stream::new(Dictionary::new(), plain);
        stream.compress().expect("compress fixture stream");
        stream.dict.set("Filter", Object::Reference(filter_name_id));
        let content_id = doc.add_object(Object::Stream(stream));
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(font_id));
        let mut resources = Dictionary::new();
        resources.set("Font", Object::Dictionary(fonts));
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(root_id));
        page.set("MediaBox", mediabox(612, 792));
        page.set("Contents", Object::Reference(content_id));
        page.set("Resources", Object::Dictionary(resources));
        let page_id = doc.add_object(Object::Dictionary(page));
        let src = finish_doc(&mut doc, root_id, &[page_id], &[], "n5a-src");
        // Non-vacuous: source stream really has the indirect /Filter.
        let src_doc = Document::load(&src).expect("load src");
        let src_page = *src_doc.get_pages().get(&1).expect("src page 1");
        let src_contents = ordered_page_contents(&src_doc, src_page);
        assert!(
            !src_contents.iter().any(|c| c == "q\n"),
            "N5a: fixture must not already contain a separate q stream"
        );

        let out = temp_path("n5a-out");
        stamp_text(
            &src,
            &out,
            None,
            "StampN5A",
            72.0,
            200.0,
            12.0,
            0.0,
            1.0,
            [0.0, 0.0, 0.0],
            "Helvetica",
        )
        .expect("stamp_text");
        let out_doc = Document::load(&out).expect("reload stamped");
        let out_page = *out_doc.get_pages().get(&1).expect("page 1");
        let streams = ordered_page_contents(&out_doc, out_page);
        assert!(
            streams.iter().any(|c| c == "q\n") && streams.iter().any(|c| c == "Q\n"),
            "N5a: original must be wrapped by SEPARATE q/Q streams, got {streams:?}"
        );
        let indirect_filter_survives = out_doc.objects.values().any(|obj| {
            matches!(obj, Object::Stream(s)
                if matches!(s.dict.get(b"Filter"), Ok(Object::Reference(_))))
        });
        assert!(
            indirect_filter_survives,
            "N5a: original stream's indirect /Filter must not be dropped by set_plain_content"
        );
        // The stamp stream itself is present and intact in the page's
        // contents. (Core text extraction of an indirect-/Filter page
        // is outside this change's scope — the preserved original is
        // asserted structurally above.)
        assert!(
            streams.iter().any(|c| c.contains("StampN5A")),
            "N5a: stamp stream must be present in contents: {streams:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn stamp_never_rewrites_array_decodeparms_stream_n5b() {
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));
        // Valid PNG-Up (Predictor 12) encoded content, Columns=4.
        let mut plain = format!(
            "BT /F1 11 Tf 72 700 Td (ArrayParmsText) Tj ET\n%{}\n",
            "s".repeat(300)
        )
        .into_bytes();
        while plain.len() % 4 != 0 {
            plain.push(b' ');
        }
        let mut encoded: Vec<u8> = Vec::new();
        let mut prev = [0u8; 4];
        for row in plain.as_chunks::<4>().0 {
            encoded.push(2); // PNG Up filter byte
            for (i, &b) in row.iter().enumerate() {
                encoded.push(b.wrapping_sub(prev[i]));
            }
            prev.copy_from_slice(row);
        }
        let mut stream = lopdf::Stream::new(Dictionary::new(), encoded);
        stream.compress().expect("compress fixture stream");
        let mut parms = Dictionary::new();
        parms.set("Predictor", Object::Integer(12));
        parms.set("Columns", Object::Integer(4));
        stream.dict.set(
            "DecodeParms",
            Object::Array(vec![Object::Dictionary(parms)]),
        );
        let content_id = doc.add_object(Object::Stream(stream));
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(font_id));
        let mut resources = Dictionary::new();
        resources.set("Font", Object::Dictionary(fonts));
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(root_id));
        page.set("MediaBox", mediabox(612, 792));
        page.set("Contents", Object::Reference(content_id));
        page.set("Resources", Object::Dictionary(resources));
        let page_id = doc.add_object(Object::Dictionary(page));
        let src = finish_doc(&mut doc, root_id, &[page_id], &[], "n5b-src");

        let out = temp_path("n5b-out");
        stamp_text(
            &src,
            &out,
            None,
            "StampN5B",
            72.0,
            200.0,
            12.0,
            0.0,
            1.0,
            [0.0, 0.0, 0.0],
            "Helvetica",
        )
        .expect("stamp_text");
        let out_doc = Document::load(&out).expect("reload stamped");
        let out_page = *out_doc.get_pages().get(&1).expect("page 1");
        let streams = ordered_page_contents(&out_doc, out_page);
        assert!(
            streams.iter().any(|c| c == "q\n") && streams.iter().any(|c| c == "Q\n"),
            "N5b: original must be wrapped by SEPARATE q/Q streams, got {streams:?}"
        );
        let array_parms_survive = out_doc.objects.values().any(|obj| {
            matches!(obj, Object::Stream(s)
                if matches!(s.dict.get(b"DecodeParms"), Ok(Object::Array(_)))
                    && s.dict.get(b"Filter").is_ok())
        });
        assert!(
            array_parms_survive,
            "N5b: original stream's array /DecodeParms + /Filter must be preserved"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn stamp_does_not_rewrite_stream_shared_across_pages_n5c() {
        const SHARED: &[u8] = b"1 0 0 1 10 20 cm\nBT /F1 11 Tf 72 700 Td (SharedText) Tj ET\n";
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));
        let shared_id = add_stream_object(&mut doc, Dictionary::new(), SHARED.to_vec());
        let b_id = add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageTwoB) Tj ET\n".to_vec(),
        );
        let make_resources = |doc: &mut Document| {
            let mut fonts = Dictionary::new();
            fonts.set("F1", Object::Reference(font_id));
            let mut resources = Dictionary::new();
            resources.set("Font", Object::Dictionary(fonts));
            let _ = doc;
            Object::Dictionary(resources)
        };
        let mut p1 = Dictionary::new();
        p1.set("Type", Object::Name(b"Page".to_vec()));
        p1.set("Parent", Object::Reference(root_id));
        p1.set("MediaBox", mediabox(612, 792));
        p1.set("Contents", Object::Reference(shared_id));
        p1.set("Resources", make_resources(&mut doc));
        let p1_id = doc.add_object(Object::Dictionary(p1));
        let mut p2 = Dictionary::new();
        p2.set("Type", Object::Name(b"Page".to_vec()));
        p2.set("Parent", Object::Reference(root_id));
        p2.set("MediaBox", mediabox(612, 792));
        p2.set(
            "Contents",
            Object::Array(vec![Object::Reference(shared_id), Object::Reference(b_id)]),
        );
        p2.set("Resources", make_resources(&mut doc));
        let p2_id = doc.add_object(Object::Dictionary(p2));
        let src = finish_doc(&mut doc, root_id, &[p1_id, p2_id], &[], "n5c-src");

        let out = temp_path("n5c-out");
        // Stamp ONLY page 1; page 2 shares the H stream and must be untouched.
        stamp_text(
            &src,
            &out,
            Some("1"),
            "StampN5C",
            72.0,
            200.0,
            12.0,
            0.0,
            1.0,
            [0.0, 0.0, 0.0],
            "Helvetica",
        )
        .expect("stamp_text page 1");
        let out_doc = Document::load(&out).expect("reload stamped");
        let out_p2 = *out_doc.get_pages().get(&2).expect("page 2");
        let p2_streams = ordered_page_contents(&out_doc, out_p2);
        assert_eq!(
            p2_streams.len(),
            2,
            "N5c: page 2 contents must keep [H B] shape: {p2_streams:?}"
        );
        assert_eq!(
            p2_streams[0].as_bytes(),
            SHARED,
            "N5c: shared stream H must be byte-identical for page 2 (in-place q/Q rewrote it)"
        );
        let out_p1 = *out_doc.get_pages().get(&1).expect("page 1");
        let p1_streams = ordered_page_contents(&out_doc, out_p1);
        assert!(
            p1_streams.iter().any(|c| c == "q\n") && p1_streams.iter().any(|c| c == "Q\n"),
            "N5c: page 1 original must be wrapped by SEPARATE q/Q streams: {p1_streams:?}"
        );
        assert!(
            p1_streams.iter().any(|c| c.as_bytes() == SHARED),
            "N5c: page 1 must still contain the pristine shared stream: {p1_streams:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn encode_pdf_text_nbsp_and_unrepresentable_chars_use_utf16_n17() {
        // Byte 0xA0 is the Euro sign in PDFDocEncoding, NOT a non-breaking
        // space; 0xAD is undefined there, and 0x18-0x1F/0x7F are not the
        // corresponding Unicode code points. Those chars must go UTF-16BE
        // with BOM so the stored /V round-trips. Pre-fix U+00A0 was stored
        // as the single literal byte 0xA0 ("1€000" in a PDFDoc reader).
        let cases: &[&str] = &[
            "1\u{00A0}000",
            "soft\u{00AD}hyphen",
            "ctrl\u{0018}here",
            "del\u{007F}here",
        ];
        for input in cases {
            match encode_pdf_text(input) {
                Object::String(bytes, lopdf::StringFormat::Hexadecimal) => {
                    assert!(
                        bytes.starts_with(&[0xFE, 0xFF]),
                        "N17: {input:?} must be UTF-16BE with BOM, got {bytes:02X?}"
                    );
                    assert_eq!(
                        decode_pdf_text(&bytes),
                        *input,
                        "N17: UTF-16 roundtrip for {input:?}"
                    );
                }
                Object::String(bytes, format) => {
                    panic!("N17: {input:?} must use UTF-16 hex, got {format:?} bytes {bytes:02X?}")
                }
                other => panic!("N17: expected String for {input:?}, got {other:?}"),
            }
        }
        // Plain Latin-1 that PDFDocEncoding agrees on stays literal.
        match encode_pdf_text("José") {
            Object::String(bytes, lopdf::StringFormat::Literal) => {
                assert_eq!(bytes, b"Jos\xe9", "N17: José stays a raw literal")
            }
            other => panic!("N17: José must stay literal, got {other:?}"),
        }
    }

    #[test]
    fn stamp_after_unclosed_q_content_is_balanced_n17() {
        // Page content ends with two unclosed `q` ops (after a `cm`).
        // The overlay must not inherit that scaled state: the wrap must
        // close the wrapper AND both unclosed saves before the overlay.
        // Pre-fix only one Q was appended, so at the stamp's Tj the
        // graphics-state depth was 3 (wrapper + 2 unclosed, minus the
        // single Q, plus the stamp's own q) instead of 1 (stamp's own q).
        // The literal "(Qq q)" proves counting is operator-based, not a
        // naive byte scan (its q/Q letters are string bytes).
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        let root_id = doc.add_object(Object::Dictionary(root));
        let content_id = add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (Qq q literal) Tj ET\n2 0 0 2 0 0 cm\nq\nq\n".to_vec(),
        );
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(font_id));
        let mut resources = Dictionary::new();
        resources.set("Font", Object::Dictionary(fonts));
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(root_id));
        page.set("MediaBox", mediabox(612, 792));
        page.set("Contents", Object::Reference(content_id));
        page.set("Resources", Object::Dictionary(resources));
        let page_id = doc.add_object(Object::Dictionary(page));
        let src = finish_doc(&mut doc, root_id, &[page_id], &[], "n17q-src");

        let out = temp_path("n17q-out");
        stamp_text(
            &src,
            &out,
            None,
            "StampText",
            72.0,
            200.0,
            12.0,
            0.0,
            1.0,
            [0.0, 0.0, 0.0],
            "Helvetica",
        )
        .expect("stamp_text on unclosed-q page");
        let out_doc = Document::load(&out).expect("reload stamped");
        let out_page_id = *out_doc.get_pages().get(&1).expect("page 1");
        let joined = ordered_page_contents(&out_doc, out_page_id).join("\n");
        let content =
            lopdf::content::Content::decode(joined.as_bytes()).expect("decode stamped content");
        let mut depth: i64 = 0;
        let mut depth_at_stamp: Option<i64> = None;
        for op in &content.operations {
            match op.operator.as_str() {
                "q" => depth += 1,
                "Q" => depth = (depth - 1).max(0),
                "Tj" => {
                    if let Some(Object::String(bytes, _)) = op.operands.first() {
                        if bytes.windows(9).any(|w| w == b"StampText") {
                            depth_at_stamp = Some(depth);
                        }
                    }
                }
                _ => {}
            }
        }
        assert_eq!(
            depth_at_stamp,
            Some(1),
            "N17: stamp Tj must sit only inside the stamp's own q (depth 1), got {depth_at_stamp:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    // ---- 0.4.4 fix B regression tests (D24, D26, D28, d11) ----

    #[test]
    fn encrypt_rejects_empty_user_password_d26() {
        let src = write_pdf(
            "d26-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let out = temp_path("d26-out");
        let _ = std::fs::remove_file(&out);
        let err = encrypt(&src, &out, "", "ownerpassword")
            .expect_err("D26: empty user password must be rejected");
        assert!(
            matches!(err, EditError::Encrypt { .. }),
            "D26: expected Encrypt error, got {err:?}"
        );
        assert!(
            err.to_string().contains("empty"),
            "D26: error must name the empty password cause: {err}"
        );
        assert!(!out.exists(), "D26: no output may be written on rejection");
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn encrypt_rejects_empty_owner_password_d26() {
        let src = write_pdf(
            "d26-owner-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let out = temp_path("d26-owner-out");
        let _ = std::fs::remove_file(&out);
        // Pre-fix this returned Ok and produced an anyone-openable file
        // (lopdf's reader authenticates an empty owner password on its
        // empty-first path); it must now be rejected like an empty user.
        let err = encrypt(&src, &out, "userpw", "")
            .expect_err("D26: empty owner password must be rejected");
        assert!(
            matches!(err, EditError::Encrypt { .. }),
            "D26: expected Encrypt error for empty owner, got {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("owner") && msg.contains("empty"),
            "D26: error must name owner + empty cause: {msg}"
        );
        assert!(!out.exists(), "D26: no output may be written on rejection");
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn merge_keeps_fields_from_all_inputs_d28() {
        fn fillable_pdf(
            tag: &str,
            field: &str,
            value: &str,
            label: &str,
            direct_acro: bool,
        ) -> PathBuf {
            let mut doc = Document::with_version("1.7");
            let font_id = minimal_font(&mut doc);
            let mut root = Dictionary::new();
            root.set("Type", Object::Name(b"Pages".to_vec()));
            let root_id = doc.add_object(Object::Dictionary(root));
            let page_id = text_page(&mut doc, font_id, root_id, label);
            // Merged field+widget: one object carries /T, /FT, /V and the
            // widget annotation keys, and is listed in the page /Annots.
            let mut fld = Dictionary::new();
            fld.set("Type", Object::Name(b"Annot".to_vec()));
            fld.set("Subtype", Object::Name(b"Widget".to_vec()));
            fld.set("FT", Object::Name(b"Tx".to_vec()));
            fld.set("T", Object::string_literal(field));
            fld.set("V", Object::string_literal(value));
            fld.set("P", Object::Reference(page_id));
            fld.set(
                "Rect",
                Object::Array(vec![
                    Object::Integer(72),
                    Object::Integer(600),
                    Object::Integer(300),
                    Object::Integer(620),
                ]),
            );
            let field_id = doc.add_object(Object::Dictionary(fld));
            if let Ok(page_dict) = doc.get_dictionary_mut(page_id) {
                page_dict.set("Annots", Object::Array(vec![Object::Reference(field_id)]));
            }
            let mut acro = Dictionary::new();
            acro.set("Fields", Object::Array(vec![Object::Reference(field_id)]));
            // Indirect AcroForm (the common shape) or a direct catalog
            // dictionary — merge must handle both.
            let acro_obj = if direct_acro {
                Object::Dictionary(acro)
            } else {
                let acro_id = doc.add_object(Object::Dictionary(acro));
                Object::Reference(acro_id)
            };
            finish_doc(
                &mut doc,
                root_id,
                &[page_id],
                &[("AcroForm", acro_obj)],
                tag,
            )
        }

        let a = fillable_pdf("d28-a", "FirstName", "FIRSTVAL", "PageA", false);
        let b = fillable_pdf("d28-b", "SecondName", "SECONDVAL", "PageB", false);
        // Sanity: each source alone lists its field (non-vacuous fixture).
        let names_a: Vec<String> = list_fields(&a)
            .expect("list a")
            .iter()
            .map(|f| f.name.clone())
            .collect();
        let names_b: Vec<String> = list_fields(&b)
            .expect("list b")
            .iter()
            .map(|f| f.name.clone())
            .collect();
        assert_eq!(
            names_a,
            vec!["FirstName".to_string()],
            "fixture a: {names_a:?}"
        );
        assert_eq!(
            names_b,
            vec!["SecondName".to_string()],
            "fixture b: {names_b:?}"
        );

        let out = temp_path("d28-out");
        let report = merge(&[a.clone(), b.clone()], &out, false).expect("merge");
        assert_eq!(report.page_count, 2);
        assert!(
            report.warnings.is_empty(),
            "D28: clean merge must not warn: {:?}",
            report.warnings
        );
        let fields = list_fields(&out).expect("list merged fields");
        let by_name: std::collections::BTreeMap<&str, Option<&str>> = fields
            .iter()
            .map(|f| (f.name.as_str(), f.value.as_deref()))
            .collect();
        assert_eq!(
            by_name.get("FirstName").copied().flatten(),
            Some("FIRSTVAL"),
            "D28: first input field must survive merge: {fields:?}"
        );
        assert_eq!(
            by_name.get("SecondName").copied().flatten(),
            Some("SECONDVAL"),
            "D28: second input field must survive merge (pre-fix dropped): {fields:?}"
        );

        // Both fields must be fillable in the merged output.
        let mut values = std::collections::BTreeMap::new();
        values.insert(
            "FirstName".to_string(),
            FieldValue::Text("FILLED1".to_string()),
        );
        values.insert(
            "SecondName".to_string(),
            FieldValue::Text("FILLED2".to_string()),
        );
        let filled = temp_path("d28-filled");
        fill_form(&out, &filled, &values, false).expect("fill merged fields");
        let after: std::collections::BTreeMap<String, Option<String>> = list_fields(&filled)
            .expect("list filled")
            .iter()
            .map(|f| (f.name.clone(), f.value.clone()))
            .collect();
        assert_eq!(
            after.get("SecondName").cloned().flatten(),
            Some("FILLED2".to_string()),
            "D28: second input field must be fillable after merge: {after:?}"
        );
        assert_eq!(
            after.get("FirstName").cloned().flatten(),
            Some("FILLED1".to_string()),
            "D28: first input field must be fillable after merge: {after:?}"
        );
        // Duplicate root name across inputs: first occurrence kept, the
        // later one dropped with a typed warning in the report (never
        // silently, never ambiguous for fill-by-name).
        let c = fillable_pdf("d28-c", "FirstName", "DUPVAL", "PageC", false);
        let dup_out = temp_path("d28-dup-out");
        let dup_report = merge(&[a.clone(), c.clone()], &dup_out, false).expect("merge dup");
        assert_eq!(
            dup_report.warnings.len(),
            1,
            "D28: duplicate field must warn exactly once: {:?}",
            dup_report.warnings
        );
        assert!(
            dup_report.warnings[0].contains("FirstName"),
            "D28: warning must name the duplicate field: {:?}",
            dup_report.warnings
        );
        let dup_fields = list_fields(&dup_out).expect("list dup merged fields");
        let firsts: Vec<&FormField> = dup_fields
            .iter()
            .filter(|f| f.name == "FirstName")
            .collect();
        assert_eq!(firsts.len(), 1, "D28: one FirstName only: {dup_fields:?}");
        assert_eq!(
            firsts[0].value.as_deref(),
            Some("FIRSTVAL"),
            "D28: first occurrence kept: {dup_fields:?}"
        );
        let _ = std::fs::remove_file(&c);
        let _ = std::fs::remove_file(&dup_out);

        // First input has no AcroForm at all, second carries a direct
        // (non-indirect) catalog AcroForm: the field must still land in
        // the output /Fields.
        let plain = write_pdf(
            "d28-plain",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let direct_b = fillable_pdf("d28-direct", "SecondName", "SECONDVAL", "PageB", true);
        let var_out = temp_path("d28-variant-out");
        let var_report = merge(&[plain.clone(), direct_b.clone()], &var_out, false)
            .expect("merge plain + direct-acroform");
        assert!(
            var_report.warnings.is_empty(),
            "D28 variant: no warnings expected: {:?}",
            var_report.warnings
        );
        let var_fields = list_fields(&var_out).expect("list variant fields");
        assert!(
            var_fields
                .iter()
                .any(|f| f.name == "SecondName" && f.value.as_deref() == Some("SECONDVAL")),
            "D28 variant: direct-AcroForm field from second input must survive: {var_fields:?}"
        );
        let _ = std::fs::remove_file(&plain);
        let _ = std::fs::remove_file(&direct_b);
        let _ = std::fs::remove_file(&var_out);

        for p in [&a, &b, &out, &filled] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn failed_save_leaves_original_bytes_intact_d24() {
        fn leftovers(stem: &str) -> Vec<String> {
            let mut found = Vec::new();
            if let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.contains(stem) && name.contains(".tmp-") {
                        found.push(name);
                    }
                }
            }
            found
        }

        let src = write_pdf(
            "d24-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let original = std::fs::read(&src).expect("read src");
        assert!(!original.is_empty(), "D24: fixture must be non-empty");
        let stem = src
            .file_name()
            .expect("src stem")
            .to_string_lossy()
            .into_owned();

        // Production `save` failure paths (no test-only seam, §4):
        // a failed write must leave the original bytes intact and
        // leak no temp file. `/dev/full` fails every write/flush for
        // any uid (root-safe); an output under a regular file fails
        // temp creation with ENOTDIR.
        #[cfg(unix)]
        if Path::new("/dev/full").exists() {
            let mut doc = Document::load(&src).expect("load src");
            let err = save(&mut doc, Path::new("/dev/full"))
                .expect_err("D24: writing to /dev/full must fail in production save");
            match &err {
                EditError::Write { path, .. } => {
                    assert_eq!(path, &Path::new("/dev/full"), "D24: error names output")
                }
                other => panic!("D24: expected Write error, got {other:?}"),
            }
            assert_eq!(
                std::fs::read(&src).expect("re-read src"),
                original,
                "D24: failed save destroyed the original"
            );
        }
        {
            let mut doc = Document::load(&src).expect("load src");
            let bad_out = src.join("child.pdf");
            let err =
                save(&mut doc, &bad_out).expect_err("D24: output under a regular file must fail");
            assert!(
                matches!(err, EditError::Write { .. }),
                "D24: expected Write error, got {err:?}"
            );
            assert_eq!(
                std::fs::read(&src).expect("re-read src"),
                original,
                "D24: failed save destroyed the original"
            );
            assert!(
                leftovers(&stem).is_empty(),
                "D24: temp file leaked: {:?}",
                leftovers(&stem)
            );
        }

        // Success path onto the same path replaces it with a parseable,
        // text-bearing PDF.
        let mut doc = Document::load(&src).expect("reload src");
        save(&mut doc, &src).expect("D24: save onto same path");
        let reloaded = Document::load(&src).expect("reload after save onto itself");
        assert_eq!(reloaded.get_pages().len(), 1, "D24: page must survive");
        assert!(
            leftovers(&stem).is_empty(),
            "D24: temp file leaked after success: {:?}",
            leftovers(&stem)
        );

        // Directory target: `resolve_save_target` marks a directory
        // `direct`, so this fails in `File::create` on the direct
        // path (it never reaches a rename). Kept for that pinned
        // behaviour; the rename-failure case below reaches `rename`.
        let dir_out = temp_path("d24dir");
        std::fs::create_dir(&dir_out).expect("create dir out");
        let dir_stem = dir_out
            .file_name()
            .expect("dir stem")
            .to_string_lossy()
            .into_owned();
        let mut doc = Document::load(&src).expect("reload src for dir save");
        let err = save(&mut doc, &dir_out).expect_err("D24: rename onto a directory must fail");
        assert!(
            matches!(err, EditError::Write { .. }),
            "D24: expected Write error, got {err:?}"
        );
        assert!(dir_out.is_dir(), "D24: directory target must be intact");
        assert!(
            leftovers(&dir_stem).is_empty(),
            "D24: temp file leaked after rename failure: {:?}",
            leftovers(&dir_stem)
        );
        let _ = std::fs::remove_dir(&dir_out);

        // Rename failure that actually reaches `std::fs::rename`:
        // a trailing slash on a regular-file target makes
        // `resolve_save_target` take the non-direct path
        // (`metadata` errors ENOTDIR, so `direct` stays false), the
        // temp file is fully written, and the rename onto
        // `target/` then fails ENOTDIR. The original file bytes
        // must be intact and no temp file may remain.
        {
            let target_file = temp_path("d24-ren-target");
            std::fs::write(&target_file, b"ORIGINAL-RENAME-TARGET").expect("write target");
            let mut slashed = target_file.as_os_str().to_os_string();
            slashed.push("/");
            let slashed_path = PathBuf::from(slashed);
            let mut doc = Document::load(&src).expect("reload src for rename-failure save");
            let err = save(&mut doc, &slashed_path)
                .expect_err("D24: rename onto a trailing-slash file path must fail");
            assert!(
                matches!(err, EditError::Write { .. }),
                "D24: expected Write error from rename, got {err:?}"
            );
            assert_eq!(
                std::fs::read(&target_file).expect("re-read rename target"),
                b"ORIGINAL-RENAME-TARGET",
                "D24: failed rename must leave original bytes intact"
            );
            let parent = target_file.parent().expect("target parent");
            let leaked: Vec<String> = std::fs::read_dir(parent)
                .expect("read target dir")
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.contains(".tmp-") && n.contains("d24-ren-target"))
                .collect();
            assert!(
                leaked.is_empty(),
                "D24: temp file leaked after rename failure: {leaked:?}"
            );
            let _ = std::fs::remove_file(&target_file);
        }
        let _ = std::fs::remove_file(&src);
    }

    // ---- 0.4.5 fix F (N6, N16, N15, N12 overlay half) ----

    fn pages_root(doc: &mut Document) -> ObjectId {
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"Pages".to_vec()));
        doc.add_object(Object::Dictionary(root))
    }

    fn font_resources(font_id: ObjectId) -> Object {
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(font_id));
        let mut resources = Dictionary::new();
        resources.set("Font", Object::Dictionary(fonts));
        Object::Dictionary(resources)
    }

    fn make_page(doc: &mut Document, root_id: ObjectId, contents: Object) -> ObjectId {
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(root_id));
        page.set("MediaBox", mediabox(612, 792));
        page.set("Contents", contents);
        doc.add_object(Object::Dictionary(page))
    }

    fn stamp_text_args(src: &Path, out: &Path) -> Result<StampReport, EditError> {
        stamp_text(
            src,
            out,
            None,
            "StampF",
            72.0,
            200.0,
            12.0,
            0.0,
            1.0,
            [0.0, 0.0, 0.0],
            "Helvetica",
        )
    }

    #[test]
    fn stamp_never_rewrites_indirect_decodeparms_values_n6a() {
        // PNG-Up (Predictor 12) encoded content whose /DecodeParms
        // dictionary holds INDIRECT Predictor/Columns values. lopdf
        // reads the unresolved predictor as 1, so an in-place rewrite
        // would save still-encoded bytes as plain content and drop
        // /Filter + /DecodeParms (N6a; TIFF predictor 2 likewise).
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let pred_id = doc.add_object(Object::Integer(12));
        let col_id = doc.add_object(Object::Integer(4));
        let mut plain = format!(
            "BT /F1 11 Tf 72 700 Td (IndirectParmsText) Tj ET\n%{}\n",
            "s".repeat(300)
        )
        .into_bytes();
        while plain.len() % 4 != 0 {
            plain.push(b' ');
        }
        let mut encoded: Vec<u8> = Vec::new();
        let mut prev = [0u8; 4];
        for row in plain.as_chunks::<4>().0 {
            encoded.push(2);
            for (i, &b) in row.iter().enumerate() {
                let _ = b;
                encoded.push(row[i].wrapping_sub(prev[i]));
            }
            prev.copy_from_slice(row);
        }
        let mut stream = lopdf::Stream::new(Dictionary::new(), encoded);
        stream.compress().expect("compress fixture stream");
        let coded = stream.content.clone();
        assert!(
            coded.len() < plain.len(),
            "fixture stream must be compressed"
        );
        let mut parms = Dictionary::new();
        parms.set("Predictor", Object::Reference(pred_id));
        parms.set("Columns", Object::Reference(col_id));
        stream.dict.set("DecodeParms", Object::Dictionary(parms));
        let content_id = doc.add_object(Object::Stream(stream));
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(root_id));
        page.set("MediaBox", mediabox(612, 792));
        page.set("Contents", Object::Reference(content_id));
        page.set("Resources", font_resources(font_id));
        let page_id = doc.add_object(Object::Dictionary(page));
        let src = finish_doc(&mut doc, root_id, &[page_id], &[], "n6a-src");

        let out = temp_path("n6a-out");
        stamp_text_args(&src, &out).expect("stamp_text");
        let out_doc = Document::load(&out).expect("reload stamped");
        let out_page = *out_doc.get_pages().get(&1).expect("page 1");
        let streams = ordered_page_contents(&out_doc, out_page);
        assert!(
            streams.iter().any(|c| c == "q\n") && streams.iter().any(|c| c == "Q\n"),
            "N6a: original must be wrapped by SEPARATE q/Q streams, got {streams:?}"
        );
        // The original stream object survives untouched: still
        // FlateDecode-compressed with its (indirect-valued)
        // /DecodeParms, and it decodes (resolved) to the plain text.
        let original = out_doc
            .objects
            .values()
            .filter_map(|obj| match obj {
                Object::Stream(s) => Some(s),
                _ => None,
            })
            .find(|s| matches!(s.dict.get(b"DecodeParms"), Ok(Object::Dictionary(_))));
        let original = original.expect("N6a: original stream with /DecodeParms must survive");
        assert!(
            matches!(original.dict.get(b"Filter"), Ok(Object::Name(n)) if n.as_slice() == b"FlateDecode"),
            "N6a: original /Filter must not be dropped by an in-place rewrite"
        );
        assert!(
            original.content.len() < plain.len(),
            "N6a: rewritten stream must be compressed again ({} coded vs {} plain)",
            original.content.len(),
            plain.len()
        );
        assert_eq!(
            original.content, coded,
            "N6a: original coded bytes must be byte-identical (never rewritten)"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn stamp_wraps_repeated_first_last_stream_separately_n6b() {
        // /Contents [E A E]: treating E as a single stream wraps it
        // in place and leaves A outside the wrapper, losing E's
        // state for A (N6b). Separate q/Q streams keep [E A E]
        // intact between q ... Q.
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        // E is padded so flate saves >19 bytes and `compress()` really
        // emits a /Filter (lopdf skips filtering tiny streams).
        let e_content = format!(
            "1 0 0 1 10 20 cm\nBT /F1 11 Tf 72 700 Td (EStreamText) Tj ET\n%{}\n",
            "e".repeat(2048)
        )
        .into_bytes();
        let e_id = add_stream_object(&mut doc, Dictionary::new(), e_content);
        // Non-vacuous: the fixture E stream really is compressed.
        match doc.get_object(e_id) {
            Ok(Object::Stream(s)) => assert!(
                s.dict.get(b"Filter").is_ok(),
                "N6b: fixture E stream must carry /Filter before stamping"
            ),
            other => panic!("N6b: fixture E must be a stream, got {other:?}"),
        }
        let a_id = add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 720 Td (AStreamText) Tj ET\n".to_vec(),
        );
        let page_id = make_page(
            &mut doc,
            root_id,
            Object::Array(vec![
                Object::Reference(e_id),
                Object::Reference(a_id),
                Object::Reference(e_id),
            ]),
        );
        if let Ok(Object::Dictionary(page)) = doc.get_object_mut(page_id) {
            page.set("Resources", font_resources(font_id));
        }
        let src = finish_doc(&mut doc, root_id, &[page_id], &[], "n6b-src");

        let out = temp_path("n6b-out");
        stamp_text_args(&src, &out).expect("stamp_text");
        let out_doc = Document::load(&out).expect("reload stamped");
        let out_page = *out_doc.get_pages().get(&1).expect("page 1");
        let streams = ordered_page_contents(&out_doc, out_page);
        assert_eq!(
            streams.len(),
            6,
            "N6b: expected [q, E, A, E, Q, stamp], got {streams:?}"
        );
        assert_eq!(streams[0], "q\n", "N6b: first stream must be the lone q");
        assert!(
            streams[1].contains("EStreamText") && !streams[1].starts_with("q\n"),
            "N6b: E must not be rewritten in place, got {:?}",
            streams[1]
        );
        assert!(
            streams[2].contains("AStreamText"),
            "N6b: A must sit between the two E copies, got {:?}",
            streams[2]
        );
        assert!(
            streams[3].contains("EStreamText") && !streams[3].starts_with("q\n"),
            "N6b: second E must not be rewritten in place, got {:?}",
            streams[3]
        );
        assert!(
            streams[4].starts_with("Q\n"),
            "N6b: closing stream must start with Q, got {:?}",
            streams[4]
        );
        // E came in FlateDecode-compressed (add_stream_object) and
        // must not come back as an uncompressed rewritten stream.
        let e_stream = out_doc
            .objects
            .values()
            .filter_map(|obj| match obj {
                Object::Stream(s) => Some(s),
                _ => None,
            })
            .find(|s| {
                s.decompressed_content()
                    .is_ok_and(|c| c.windows(11).any(|w| w == b"EStreamText"))
            })
            .expect("N6b: E stream present");
        assert!(
            e_stream.dict.get(b"Filter").is_ok(),
            "N6b: E must keep its /Filter (rewritten streams are compressed again)"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn stamp_never_rewrites_tiff_predictor_stream_n6c() {
        // Direct /DecodeParms with Predictor 2 (TIFF): lopdf only
        // applies PNG predictors (10-15) and passes predictor-2 data
        // through still-encoded, so an in-place rewrite would save
        // encoded bytes as plain content (N6). Must use separate
        // q/Q streams and leave the original byte-identical.
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let mut plain = format!(
            "BT /F1 11 Tf 72 700 Td (TiffParmsText) Tj ET\n%{}\n",
            "t".repeat(300)
        )
        .into_bytes();
        while plain.len() % 4 != 0 {
            plain.push(b' ');
        }
        // TIFF predictor 2 encoding, Columns=4.
        let mut encoded: Vec<u8> = Vec::new();
        for row in plain.as_chunks::<4>().0 {
            let mut prev = 0u8;
            for &b in row {
                encoded.push(b.wrapping_sub(prev));
                prev = b;
            }
        }
        let mut stream = lopdf::Stream::new(Dictionary::new(), encoded);
        stream.compress().expect("compress fixture stream");
        let coded = stream.content.clone();
        assert!(
            coded.len() < plain.len(),
            "fixture stream must be compressed"
        );
        let mut parms = Dictionary::new();
        parms.set("Predictor", Object::Integer(2));
        parms.set("Columns", Object::Integer(4));
        stream.dict.set("DecodeParms", Object::Dictionary(parms));
        let content_id = doc.add_object(Object::Stream(stream));
        let page_id = make_page(&mut doc, root_id, Object::Reference(content_id));
        if let Ok(Object::Dictionary(page)) = doc.get_object_mut(page_id) {
            page.set("Resources", font_resources(font_id));
        }
        let src = finish_doc(&mut doc, root_id, &[page_id], &[], "n6c-src");

        let out = temp_path("n6c-out");
        stamp_text_args(&src, &out).expect("stamp_text");
        let out_doc = Document::load(&out).expect("reload stamped");
        let out_page = *out_doc.get_pages().get(&1).expect("page 1");
        let streams = ordered_page_contents(&out_doc, out_page);
        assert!(
            streams.iter().any(|c| c == "q\n") && streams.iter().any(|c| c.starts_with("Q\n")),
            "N6c: TIFF-predictor stream must be wrapped by SEPARATE q/Q streams, got {streams:?}"
        );
        let original = out_doc
            .objects
            .values()
            .filter_map(|obj| match obj {
                Object::Stream(s) => Some(s),
                _ => None,
            })
            .find(|s| {
                matches!(s.dict.get(b"DecodeParms"), Ok(Object::Dictionary(d))
                    if matches!(d.get(b"Predictor"), Ok(Object::Integer(2))))
            })
            .expect("N6c: original TIFF-predictor stream must survive");
        assert_eq!(
            original.content, coded,
            "N6c: original coded bytes must be byte-identical"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn stamp_safe_stream_rewrite_is_recompressed_n6d() {
        // The provably-safe in-place path (single direct-FlateDecode
        // stream, no decode parms, solely owned): the wrap goes
        // inside the original stream, and the rewritten stream is
        // compressed again rather than left as plain bytes (N6).
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let plain = format!(
            "BT /F1 11 Tf 72 700 Td (SafeRewriteText) Tj ET\n%{}\n",
            "r".repeat(2000)
        )
        .into_bytes();
        let content_id = add_stream_object(&mut doc, Dictionary::new(), plain.clone());
        // Non-vacuous: fixture stream really is FlateDecode.
        match doc.get_object(content_id) {
            Ok(Object::Stream(s)) => assert!(
                matches!(s.dict.get(b"Filter"), Ok(Object::Name(n)) if n.as_slice() == b"FlateDecode"),
                "N6d: fixture stream must be FlateDecode-compressed"
            ),
            other => panic!("N6d: fixture content must be a stream, got {other:?}"),
        }
        let page_id = make_page(&mut doc, root_id, Object::Reference(content_id));
        if let Ok(Object::Dictionary(page)) = doc.get_object_mut(page_id) {
            page.set("Resources", font_resources(font_id));
        }
        let src = finish_doc(&mut doc, root_id, &[page_id], &[], "n6d-src");

        let out = temp_path("n6d-out");
        stamp_text_args(&src, &out).expect("stamp_text");
        let out_doc = Document::load(&out).expect("reload stamped");
        let out_page = *out_doc.get_pages().get(&1).expect("page 1");
        let streams = ordered_page_contents(&out_doc, out_page);
        assert_eq!(
            streams.len(),
            2,
            "N6d: safe stream wraps in place ([wrapped-original, stamp]), got {streams:?}"
        );
        assert!(
            streams[0].starts_with("q\n") && streams[0].contains("SafeRewriteText"),
            "N6d: original must carry the q wrapper and its text, got {:?}",
            &streams[0][..streams[0].len().min(80)]
        );
        let original = out_doc
            .objects
            .values()
            .filter_map(|obj| match obj {
                Object::Stream(s) => Some(s),
                _ => None,
            })
            .find(|s| {
                s.decompressed_content()
                    .is_ok_and(|c| c.windows(15).any(|w| w == b"SafeRewriteText"))
            })
            .expect("N6d: rewritten original stream present");
        assert!(
            matches!(original.dict.get(b"Filter"), Ok(Object::Name(n)) if n.as_slice() == b"FlateDecode"),
            "N6d: rewritten stream must be compressed again"
        );
        assert!(
            original.content.len() < plain.len(),
            "N6d: rewritten coded bytes ({} ) must stay below plain size ({})",
            original.content.len(),
            plain.len()
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn stamp_cyclic_target_contents_returns_typed_error_n16() {
        // Page /Contents is an array object that references itself:
        // expansion must fail with the typed budget error at the
        // cycle/depth limit, never stop silently after ~129 copies
        // and report success (N16).
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let stream_id = add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (CyclicText) Tj ET\n".to_vec(),
        );
        let array_id = doc.add_object(Object::Array(vec![
            Object::Reference(stream_id),
            Object::Reference(stream_id),
        ]));
        if let Ok(Object::Array(items)) = doc.get_object_mut(array_id) {
            items[1] = Object::Reference(array_id);
        }
        let page_id = make_page(&mut doc, root_id, Object::Reference(array_id));
        if let Ok(Object::Dictionary(page)) = doc.get_object_mut(page_id) {
            page.set("Resources", font_resources(font_id));
        }
        let src = finish_doc(&mut doc, root_id, &[page_id], &[], "n16-src");

        let out = temp_path("n16-out");
        let _ = std::fs::remove_file(&out);
        let err = stamp_text_args(&src, &out)
            .expect_err("N16: cyclic target contents must be a typed error");
        assert!(
            matches!(err, EditError::ContentExpansionTooLarge { .. }),
            "N16: expected ContentExpansionTooLarge, got {err:?}"
        );
        assert!(
            !out.exists(),
            "N16: no output may be written on the budget error"
        );
        let _ = std::fs::remove_file(&src);
    }

    /// The crafted inline image from N15: lopdf's parser unwraps a
    /// missing /CS entry for it (`lopdf/parser/mod.rs:672`).
    const INLINE_IMAGE_BYTES: &[u8] = b"q BI /W 1 /H 1 /BPC 8 ID x EI Q\n";

    fn inline_image_pdf(tag: &str) -> PathBuf {
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let content_id =
            add_stream_object(&mut doc, Dictionary::new(), INLINE_IMAGE_BYTES.to_vec());
        let page_id = make_page(&mut doc, root_id, Object::Reference(content_id));
        if let Ok(Object::Dictionary(page)) = doc.get_object_mut(page_id) {
            page.set("Resources", font_resources(font_id));
        }
        let src = finish_doc(&mut doc, root_id, &[page_id], &[], tag);
        // Non-vacuous: the fixture page really carries the crafted bytes.
        let check = Document::load(&src).expect("load inline fixture");
        let page = *check.get_pages().get(&1).expect("fixture page 1");
        let streams = ordered_page_contents(&check, page);
        assert!(
            streams.iter().any(|c| c.contains("BI /W 1")),
            "N15: fixture must contain the crafted inline image, got {streams:?}"
        );
        src
    }

    fn assert_n15_parse_error(err: &EditError, op: &str) {
        assert!(
            matches!(err, EditError::Parse { .. }),
            "N15: {op} must return the typed Parse error, got {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.to_lowercase().contains("panick"),
            "N15: {op} error must name the panic cause, got: {msg}"
        );
    }

    #[test]
    fn stamp_inline_image_returns_typed_error_n15() {
        let src = inline_image_pdf("n15-stamp-src");
        let out = temp_path("n15-stamp-out");
        let _ = std::fs::remove_file(&out);
        let err = stamp_text_args(&src, &out)
            .expect_err("N15: stamp over a crafted inline image must not panic");
        assert_n15_parse_error(&err, "stamp");
        assert!(!out.exists(), "N15: no output may be written");
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn watermark_inline_image_returns_typed_error_n15() {
        let src = inline_image_pdf("n15-wm-src");
        let stamp_src = {
            let mut doc = Document::with_version("1.7");
            let font_id = minimal_font(&mut doc);
            let root_id = pages_root(&mut doc);
            let page_id = text_page(&mut doc, font_id, root_id, "WatermarkText");
            finish_doc(&mut doc, root_id, &[page_id], &[], "n15-wm-stamp")
        };
        let out = temp_path("n15-wm-out");
        let _ = std::fs::remove_file(&out);
        let err = watermark(&src, &out, &stamp_src, false)
            .expect_err("N15: watermark over a crafted inline image must not panic");
        assert_n15_parse_error(&err, "watermark");
        assert!(!out.exists(), "N15: no output may be written");
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&stamp_src);
    }

    #[test]
    fn flatten_inline_image_returns_typed_error_n15() {
        let (form_src, _field_id) = single_field_form("n15-flat-src0");
        // Swap the page content for the crafted inline image bytes.
        let src = temp_path("n15-flat-src");
        {
            let mut doc = Document::load(&form_src).expect("load form fixture");
            let page_id = *doc.get_pages().get(&1).expect("form page 1");
            let content_id = doc
                .get_dictionary(page_id)
                .expect("page dict")
                .get(b"Contents")
                .and_then(Object::as_reference)
                .expect("content ref");
            if let Ok(Object::Stream(stream)) = doc.get_object_mut(content_id) {
                stream.content = INLINE_IMAGE_BYTES.to_vec();
                let _ = stream.dict.remove(b"Filter");
                let _ = stream.dict.remove(b"DecodeParms");
                stream
                    .dict
                    .set("Length", Object::Integer(INLINE_IMAGE_BYTES.len() as i64));
            }
            doc.save(&src).expect("write inline form fixture");
        }
        let out = temp_path("n15-flat-out");
        let _ = std::fs::remove_file(&out);
        let mut values = std::collections::BTreeMap::new();
        values.insert("FullName".to_string(), FieldValue::Text("X".to_string()));
        let err = fill_form_with_report(&src, &out, &values, true)
            .expect_err("N15: flatten over a crafted inline image must not panic");
        assert_n15_parse_error(&err, "flatten");
        assert!(!out.exists(), "N15: no output may be written");
        let _ = std::fs::remove_file(&form_src);
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn split_inline_image_returns_typed_error_n15() {
        // Two pages; keeping page 1 (the crafted one) while removing
        // page 2 drives the XObject scan, which parses page content.
        // The page carries an /XObject so the walk runs: since the
        // 0.4.8 N12 skip, a page with no /XObjects anywhere no longer
        // drives the scan at all (pinned by
        // `n12_split_page_without_any_xobject_skips_walk`).
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let scan_id = scan_image_stream(&mut doc, b"N15SPLITSCAN");
        let content_id =
            add_stream_object(&mut doc, Dictionary::new(), INLINE_IMAGE_BYTES.to_vec());
        let p1_id = make_page(&mut doc, root_id, Object::Reference(content_id));
        if let Ok(Object::Dictionary(page)) = doc.get_object_mut(p1_id) {
            page.set(
                "Resources",
                Object::Dictionary({
                    let mut fonts = Dictionary::new();
                    fonts.set("F1", Object::Reference(font_id));
                    let mut xobjects = Dictionary::new();
                    xobjects.set("I1", Object::Reference(scan_id));
                    let mut resources = Dictionary::new();
                    resources.set("Font", Object::Dictionary(fonts));
                    resources.set("XObject", Object::Dictionary(xobjects));
                    resources
                }),
            );
        }
        let p2_id = text_page(&mut doc, font_id, root_id, "SecondPage");
        let src = finish_doc(&mut doc, root_id, &[p1_id, p2_id], &[], "n15-split-src");

        let out = temp_path("n15-split-out");
        let _ = std::fs::remove_file(&out);
        let err = split(&src, "1", &out, None)
            .expect_err("N15: split over a crafted inline image must not panic");
        assert_n15_parse_error(&err, "split");
        assert!(!out.exists(), "N15: no output may be written");
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn stamp_target_byte_budget_bounds_repeated_large_stream_n12() {
        // The visit budget alone does not bound bytes on the TARGET
        // page: 256 references to one ~1 MiB stream must fail with
        // the typed budget error instead of being decoded/parsed
        // 256 times (N12 overlay half). A single reference to the
        // same stream still stamps fine.
        let big = format!(
            "%{}\nBT /F1 11 Tf 72 700 Td (BigStream) Tj ET\n",
            "a".repeat(1024 * 1024)
        )
        .into_bytes();
        let build = |refs: usize, tag: &str| -> PathBuf {
            let mut doc = Document::with_version("1.7");
            let font_id = minimal_font(&mut doc);
            let root_id = pages_root(&mut doc);
            let content_id = add_stream_object(&mut doc, Dictionary::new(), big.clone());
            let page_id = make_page(
                &mut doc,
                root_id,
                Object::Array(vec![Object::Reference(content_id); refs]),
            );
            if let Ok(Object::Dictionary(page)) = doc.get_object_mut(page_id) {
                page.set("Resources", font_resources(font_id));
            }
            finish_doc(&mut doc, root_id, &[page_id], &[], tag)
        };

        // Normal path: one reference stamps successfully.
        let src_ok = build(1, "n12f-ok-src");
        let out_ok = temp_path("n12f-ok-out");
        stamp_text_args(&src_ok, &out_ok).expect("N12: single-reference page must stamp");
        assert!(out_ok.exists(), "N12: normal path must write output");

        // Over-budget path: 256 references charge 256 MiB of
        // decompressed bytes against the byte budget.
        let src = build(256, "n12f-src");
        let out = temp_path("n12f-out");
        let _ = std::fs::remove_file(&out);
        let err = stamp_text_args(&src, &out)
            .expect_err("N12: repeated large stream must hit the byte budget");
        assert!(
            matches!(err, EditError::ContentExpansionTooLarge { .. }),
            "N12: expected ContentExpansionTooLarge, got {err:?}"
        );
        assert!(
            !out.exists(),
            "N12: no output may be written on the budget error"
        );
        let _ = std::fs::remove_file(&src_ok);
        let _ = std::fs::remove_file(&out_ok);
        let _ = std::fs::remove_file(&src);
    }

    // ---- 0.4.5 fix G (N7 atomic save, N9 merge forms, N11 indirect
    // MediaBox elements, N13 normalised-empty passwords) ----

    #[cfg(unix)]
    fn n7_load_doc() -> (PathBuf, Document) {
        let src = write_pdf(
            "n7-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let doc = Document::load(&src).expect("load n7 src");
        (src, doc)
    }

    #[test]
    #[cfg(unix)]
    fn n7_symlink_target_preserved_and_updated() {
        let (src, mut doc) = n7_load_doc();
        let target = temp_path("n7-target");
        std::fs::write(&target, b"ORIGINALTARGET").expect("write target");
        let link = temp_path("n7-link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        save(&mut doc, &link).expect("N7: save through symlink");
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("link meta")
                .file_type()
                .is_symlink(),
            "N7: rename must not replace the symlink itself"
        );
        let bytes = std::fs::read(&target).expect("read target");
        assert!(
            bytes.starts_with(b"%PDF-"),
            "N7: symlink target must hold the new PDF, got {} bytes",
            bytes.len()
        );
        let reloaded = Document::load(&target).expect("reload target");
        assert_eq!(reloaded.get_pages().len(), 1);
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    #[cfg(unix)]
    fn n7_nonregular_target_written_directly_not_replaced() {
        use std::os::unix::fs::FileTypeExt;
        let (src, mut doc) = n7_load_doc();
        let link = temp_path("n7-devlink");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink("/dev/null", &link).expect("symlink to /dev/null");
        save(&mut doc, &link).expect("N7: direct write to char device must succeed");
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("link meta")
                .file_type()
                .is_symlink(),
            "N7: device symlink must not be replaced by a regular file"
        );
        assert_eq!(
            std::fs::read_link(&link).expect("read link"),
            PathBuf::from("/dev/null")
        );
        assert!(
            std::fs::metadata("/dev/null")
                .expect("devnull meta")
                .file_type()
                .is_char_device(),
            "N7: /dev/null must remain a char device"
        );
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    #[cfg(unix)]
    fn n7_existing_mode_preserved() {
        use std::os::unix::fs::PermissionsExt;
        let (src, mut doc) = n7_load_doc();
        let out = temp_path("n7-mode");
        std::fs::write(&out, b"OLDDATA").expect("write out");
        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o600)).expect("chmod 0600");
        save(&mut doc, &out).expect("N7: save over 0600 file");
        let mode = std::fs::metadata(&out)
            .expect("out meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "N7: existing 0600 mode must be preserved");
        let _ = std::fs::remove_file(&out);
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    #[cfg(unix)]
    fn n7_temp_create_new_does_not_follow_planted_symlink() {
        let (src, mut doc) = n7_load_doc();
        let tag = format!(
            "razorpdf-edit-n7tmp-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(tag);
        std::fs::create_dir(&dir).expect("create n7 dir");
        let out = dir.join("out.pdf");
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"VICTIMUNCHANGED").expect("write victim");
        // Plant symlinks at the next few predicted temp names.
        let start = SAVE_TMP_COUNTER.load(Ordering::Relaxed);
        for n in start..start + 4 {
            let planted = dir.join(format!(".out.pdf.tmp-{}-{n}", std::process::id()));
            let _ = std::fs::remove_file(&planted);
            std::os::unix::fs::symlink(&victim, &planted).expect("plant symlink");
        }
        save(&mut doc, &out).expect("N7: save must skip planted temp names");
        assert_eq!(
            std::fs::read(&victim).expect("read victim"),
            b"VICTIMUNCHANGED",
            "N7: planted temp symlink must never be followed"
        );
        assert!(
            out.is_file()
                && !std::fs::symlink_metadata(&out)
                    .expect("out meta")
                    .file_type()
                    .is_symlink(),
            "N7: output must be a regular file"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&src);
    }

    fn n9_form_pdf(
        tag: &str,
        root_name: &str,
        child: &str,
        value: &str,
        dr_font_names: &[&str],
        extra_acro: &[(String, Object)],
        xfa: bool,
    ) -> PathBuf {
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let page_id = text_page(&mut doc, font_id, root_id, "PageN9");
        // Parent field (root) with one child widget field.
        let mut root_fld = Dictionary::new();
        root_fld.set("T", Object::string_literal(root_name));
        let root_field_id = doc.add_object(Object::Dictionary(root_fld));
        // Child field carries /T + /V; its own kid is the widget.
        let mut child_fld = Dictionary::new();
        child_fld.set("FT", Object::Name(b"Tx".to_vec()));
        child_fld.set("T", Object::string_literal(child));
        child_fld.set("V", Object::string_literal(value));
        child_fld.set("Parent", Object::Reference(root_field_id));
        let child_id = doc.add_object(Object::Dictionary(child_fld));
        let mut kid = Dictionary::new();
        kid.set("Type", Object::Name(b"Annot".to_vec()));
        kid.set("Subtype", Object::Name(b"Widget".to_vec()));
        kid.set("P", Object::Reference(page_id));
        kid.set("Parent", Object::Reference(child_id));
        kid.set(
            "Rect",
            Object::Array(vec![
                Object::Integer(72),
                Object::Integer(600),
                Object::Integer(300),
                Object::Integer(620),
            ]),
        );
        let kid_id = doc.add_object(Object::Dictionary(kid));
        if let Ok(Object::Dictionary(childd)) = doc.get_object_mut(child_id) {
            childd.set("Kids", Object::Array(vec![Object::Reference(kid_id)]));
        }
        if let Ok(Object::Dictionary(root)) = doc.get_object_mut(root_field_id) {
            root.set("Kids", Object::Array(vec![Object::Reference(child_id)]));
        }
        if let Ok(page_dict) = doc.get_dictionary_mut(page_id) {
            page_dict.set("Annots", Object::Array(vec![Object::Reference(kid_id)]));
        }
        let mut acro = Dictionary::new();
        acro.set(
            "Fields",
            Object::Array(vec![Object::Reference(root_field_id)]),
        );
        if !dr_font_names.is_empty() {
            let mut fonts = Dictionary::new();
            for name in dr_font_names {
                let fid = minimal_font(&mut doc);
                fonts.set(*name, Object::Reference(fid));
            }
            let mut dr = Dictionary::new();
            dr.set("Font", Object::Dictionary(fonts));
            acro.set("DR", Object::Dictionary(dr));
        }
        for (key, value) in extra_acro {
            acro.set(key.as_str(), value.clone());
        }
        if xfa {
            let xfa_id = add_stream_object(
                &mut doc,
                Dictionary::new(),
                b"<datasets>XFAXFA</datasets>".to_vec(),
            );
            acro.set(
                "XFA",
                Object::Array(vec![
                    Object::string_literal("datasets"),
                    Object::Reference(xfa_id),
                ]),
            );
        }
        let acro_id = doc.add_object(Object::Dictionary(acro));
        finish_doc(
            &mut doc,
            root_id,
            &[page_id],
            &[("AcroForm", Object::Reference(acro_id))],
            tag,
        )
    }

    #[test]
    fn n9_same_root_different_children_both_kept() {
        let a = n9_form_pdf("n9a", "form1", "Alpha", "VALA", &[], &[], false);
        let b = n9_form_pdf("n9b", "form1", "Beta", "VALB", &[], &[], false);
        let out = temp_path("n9-out");
        let report = merge(&[a.clone(), b.clone()], &out, false).expect("merge");
        assert_eq!(report.page_count, 2);
        assert_eq!(
            report.warnings.len(),
            1,
            "N9: colliding root must warn once: {:?}",
            report.warnings
        );
        assert!(
            report.warnings[0].contains("form1"),
            "N9: warning must name the root: {:?}",
            report.warnings
        );
        let fields = list_fields(&out).expect("list merged");
        let names: Vec<String> = fields.iter().map(|f| f.name.clone()).collect();
        assert!(
            names.iter().any(|n| n == "form1.Alpha"),
            "N9: first root's child kept: {names:?}"
        );
        let second = names
            .iter()
            .find(|n| n.contains("Beta"))
            .expect("N9: second input's child must not be dropped");
        assert_ne!(
            second, "form1.Beta",
            "N9: colliding root renamed: {names:?}"
        );
        assert!(
            report.warnings[0].contains(second.split('.').next().unwrap()),
            "N9: warning must name the renamed root {second:?}: {:?}",
            report.warnings
        );
        let values: std::collections::BTreeMap<&str, Option<&str>> = fields
            .iter()
            .map(|f| (f.name.as_str(), f.value.as_deref()))
            .collect();
        assert_eq!(values.get("form1.Alpha").copied().flatten(), Some("VALA"));
        assert_eq!(values.get(second.as_str()).copied().flatten(), Some("VALB"));
        for p in [&a, &b, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn n9_two_filled_copies_of_one_form_both_fillable() {
        let a = n9_form_pdf("n9fa", "form1", "Name", "FIRSTV", &[], &[], false);
        let b = n9_form_pdf("n9fb", "form1", "Name", "SECONDV", &[], &[], false);
        let out = temp_path("n9f-out");
        merge(&[a.clone(), b.clone()], &out, false).expect("merge filled copies");
        let fields = list_fields(&out).expect("list");
        let names: Vec<String> = fields.iter().map(|f| f.name.clone()).collect();
        assert_eq!(names.len(), 2, "N9: both copies' fields listed: {names:?}");
        let mut values = std::collections::BTreeMap::new();
        for (i, name) in names.iter().enumerate() {
            values.insert(name.clone(), FieldValue::Text(format!("FILL{i}")));
        }
        let filled = temp_path("n9f-filled");
        fill_form(&out, &filled, &values, false).expect("N9: both fields fillable");
        let after = list_fields(&filled).expect("list filled");
        for (i, name) in names.iter().enumerate() {
            let f = after
                .iter()
                .find(|f| &f.name == name)
                .expect("field survives fill");
            assert_eq!(f.value.as_deref(), Some(format!("FILL{i}").as_str()));
        }
        for p in [&a, &b, &out, &filled] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn n9_dr_fonts_unioned_and_xfa_sigflags_dropped() {
        let b_extra = vec![("SigFlags".to_string(), Object::Integer(3))];
        let a = n9_form_pdf("n9dra", "formA", "Alpha", "VA", &["Helv"], &[], false);
        let b = n9_form_pdf(
            "n9drb",
            "formB",
            "Beta",
            "VB",
            &["Cour", "Helv"],
            &b_extra,
            true,
        );
        let out = temp_path("n9dr-out");
        merge(&[a.clone(), b.clone()], &out, false).expect("merge");
        let doc = Document::load(&out).expect("reload merged");
        let catalog = doc.catalog().expect("catalog");
        let acro_id = catalog
            .get(b"AcroForm")
            .expect("AcroForm")
            .clone()
            .as_reference()
            .expect("indirect AcroForm");
        let acro = doc.get_dictionary(acro_id).expect("acro dict").clone();
        assert!(
            acro.get(b"XFA").is_err(),
            "N9: merged AcroForm must carry no /XFA"
        );
        assert!(
            acro.get(b"SigFlags").is_err(),
            "N9: merged AcroForm must carry no /SigFlags"
        );
        let dr = match acro.get(b"DR").expect("DR") {
            Object::Dictionary(d) => d.clone(),
            Object::Reference(id) => doc.get_dictionary(*id).expect("DR dict").clone(),
            other => panic!("N9: DR must be a dict, got {other:?}"),
        };
        let fonts = match dr.get(b"Font").expect("DR /Font") {
            Object::Dictionary(d) => d.clone(),
            Object::Reference(id) => doc.get_dictionary(*id).expect("Font dict").clone(),
            other => panic!("N9: DR /Font must be a dict, got {other:?}"),
        };
        assert!(
            fonts.get(b"Helv").is_ok(),
            "N9: first input's Helv font must stay in /DR"
        );
        assert!(
            fonts.get(b"Cour").is_ok(),
            "N9: second input's Cour font must be unioned into /DR"
        );
        for p in [&a, &b, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn n11_indirect_mediabox_elements_resolve() {
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let w_id = doc.add_object(Object::Real(595.28));
        let h_id = doc.add_object(Object::Real(841.89));
        let content_id = add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (Alpha DRAFT beta) Tj ET\n".to_vec(),
        );
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(root_id));
        page.set(
            "MediaBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Reference(w_id),
                Object::Reference(h_id),
            ]),
        );
        page.set("Contents", Object::Reference(content_id));
        page.set("Resources", font_resources(font_id));
        let page_id = doc.add_object(Object::Dictionary(page));
        let pb = page_box(&doc, page_id);
        assert!(
            (pb[2] - 595.28).abs() < 0.01
                && (pb[3] - 841.89).abs() < 0.01
                && pb[0] == 0.0
                && pb[1] == 0.0,
            "N11: indirect MediaBox elements must resolve, not fall back to Letter: {pb:?}"
        );
        let rect = rect_from_object(
            &doc,
            &Object::Array(vec![
                Object::Reference(w_id),
                Object::Integer(10),
                Object::Reference(h_id),
                Object::Integer(20),
            ]),
        )
        .expect("N11: rect with indirect elements");
        assert!(
            (rect[0] - 595.28).abs() < 0.01
                && rect[1] == 10.0
                && (rect[2] - 841.89).abs() < 0.01
                && rect[3] == 20.0,
            "N11: rect elements must resolve: {rect:?}"
        );

        // End-to-end: the replacement lands (not skipped) on the A4 page
        // whose box core resolves through the indirect elements.
        let src = finish_doc(&mut doc, root_id, &[page_id], &[], "n11-src");
        let out = temp_path("n11-out");
        let rules = vec![TextRule {
            find: "DRAFT".to_string(),
            replace: "FINAL".to_string(),
        }];
        let report = replace_text(&src, &out, &rules, None).expect("replace_text");
        assert_eq!(
            report.replaced.len(),
            1,
            "N11: replacement must be applied, skipped={:?}",
            report.skipped
        );
        assert!(
            report.skipped.is_empty(),
            "N11: nothing skipped: {:?}",
            report.skipped
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n13_encrypt_rejects_empty_after_normalisation() {
        let src = write_pdf(
            "n13-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let out = temp_path("n13-out");
        let _ = std::fs::remove_file(&out);
        let err = encrypt(&src, &out, "\u{200B}", "ownerpassword")
            .expect_err("N13: ZWSP-only user password normalises to empty");
        assert!(matches!(err, EditError::Encrypt { .. }), "got {err:?}");
        assert!(
            err.to_string().contains("empty") && err.to_string().contains("user"),
            "N13: error must name user + empty: {err}"
        );
        assert!(!out.exists(), "N13: no output written");
        let err = encrypt(&src, &out, "userpw", "\u{00AD}")
            .expect_err("N13: soft-hyphen-only owner password normalises to empty");
        assert!(matches!(err, EditError::Encrypt { .. }), "got {err:?}");
        assert!(
            err.to_string().contains("empty") && err.to_string().contains("owner"),
            "N13: error must name owner + empty: {err}"
        );
        assert!(!out.exists(), "N13: no output written");
        let _ = std::fs::remove_file(&src);
    }

    // ---- 0.4.7 fix A repro tests (opus-review.md §3 N1/N5/N12/N14, §4) ----

    /// Deterministic incompressible bytes (no newline, so they can sit
    /// in a `%` comment line): a deflate bomb fixture must not compress
    /// away, or byte-budget tests built on it are vacuous (§4).
    fn incompressible_bytes(len: usize) -> Vec<u8> {
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            out.push(b'!' + ((state >> 33) as u8 % 94));
        }
        out
    }

    #[test]
    fn n047a_split_asciihex_page_without_xobject_succeeds() {
        // N1 repro A: page content filtered with /ASCIIHexDecode
        // (lopdf cannot decode it). The split must succeed AND keep
        // the page's /XObjects (§4: assert the kept side, not just
        // success): the context is keep-all, so /I1 must survive.
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let kept_scan = scan_image_stream(&mut doc, b"KEPTSCAN-N1HEX");
        let plain = b"BT /F1 11 Tf 72 700 Td (HexText) Tj ET\n";
        let mut hex: Vec<u8> = plain
            .iter()
            .flat_map(|b| format!("{b:02x}").into_bytes())
            .collect();
        hex.push(b'>');
        let mut dict = Dictionary::new();
        dict.set("Filter", Object::Name(b"ASCIIHexDecode".to_vec()));
        let content_id = doc.add_object(Object::Stream(lopdf::Stream::new(dict, hex)));
        let p1_id = make_page(&mut doc, root_id, Object::Reference(content_id));
        if let Ok(Object::Dictionary(page)) = doc.get_object_mut(p1_id) {
            page.set(
                "Resources",
                Object::Dictionary({
                    let mut fonts = Dictionary::new();
                    fonts.set("F1", Object::Reference(font_id));
                    let mut xobjects = Dictionary::new();
                    xobjects.set("I1", Object::Reference(kept_scan));
                    let mut resources = Dictionary::new();
                    resources.set("Font", Object::Dictionary(fonts));
                    resources.set("XObject", Object::Dictionary(xobjects));
                    resources
                }),
            );
        }
        let p2_id = text_page(&mut doc, font_id, root_id, "Second");
        let src = finish_doc(&mut doc, root_id, &[p1_id, p2_id], &[], "n047a-hex-src");
        let src_doc = Document::load(&src).expect("reload source");
        assert!(
            graph_contains_marker(&src_doc, b"KEPTSCAN-N1HEX"),
            "N1A: fixture source must carry the kept scan before split"
        );
        let out = temp_path("n047a-hex-out");
        let report = split(&src, "1", &out, None)
            .expect("N1A: split of ASCIIHex page must succeed (keep-all context)");
        assert_eq!(report.page_count, 1);
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"KEPTSCAN-N1HEX"),
            "N1A: undecodable page context must KEEP its /XObjects, not prune them"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n047a_split_dangling_contents_without_xobject_succeeds() {
        // N1 repro B: dangling /Contents reference. The split must
        // succeed AND keep the page's /XObjects (§4 kept-side pin):
        // the dangling reference makes the page context keep-all.
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let kept_scan = scan_image_stream(&mut doc, b"KEPTSCAN-N1DANGLE");
        let p1_id = make_page(&mut doc, root_id, Object::Reference((9999, 0)));
        if let Ok(Object::Dictionary(page)) = doc.get_object_mut(p1_id) {
            page.set(
                "Resources",
                Object::Dictionary({
                    let mut fonts = Dictionary::new();
                    fonts.set("F1", Object::Reference(font_id));
                    let mut xobjects = Dictionary::new();
                    xobjects.set("I1", Object::Reference(kept_scan));
                    let mut resources = Dictionary::new();
                    resources.set("Font", Object::Dictionary(fonts));
                    resources.set("XObject", Object::Dictionary(xobjects));
                    resources
                }),
            );
        }
        let p2_id = text_page(&mut doc, font_id, root_id, "Second");
        let src = finish_doc(&mut doc, root_id, &[p1_id, p2_id], &[], "n047a-dangle-src");
        let src_doc = Document::load(&src).expect("reload source");
        assert!(
            graph_contains_marker(&src_doc, b"KEPTSCAN-N1DANGLE"),
            "N1B: fixture source must carry the kept scan before split"
        );
        let out = temp_path("n047a-dangle-out");
        let report = split(&src, "1", &out, None)
            .expect("N1B: split with dangling /Contents must succeed (keep-all page)");
        assert_eq!(report.page_count, 1);
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"KEPTSCAN-N1DANGLE"),
            "N1B: dangling-/Contents page must KEEP its /XObjects, not prune them"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    fn n047a_type3_doc(glyph: &[u8], tag: &str) -> PathBuf {
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let glyph_scan = scan_image_stream(&mut doc, b"GLYPHSCAN-047A");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-047A");
        let proc_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            Dictionary::new(),
            glyph.to_vec(),
        )));
        let mut charprocs = Dictionary::new();
        charprocs.set("A", Object::Reference(proc_id));
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type3".to_vec()));
        font.set("Name", Object::Name(b"T3".to_vec()));
        font.set("FontBBox", mediabox(10, 10));
        font.set(
            "FontMatrix",
            Object::Array(vec![
                Object::Real(0.001),
                Object::Integer(0),
                Object::Integer(0),
                Object::Real(0.001),
                Object::Integer(0),
                Object::Integer(0),
            ]),
        );
        font.set("CharProcs", Object::Dictionary(charprocs));
        font.set("Encoding", Object::Dictionary(Dictionary::new()));
        font.set("FirstChar", Object::Integer(65));
        font.set("LastChar", Object::Integer(65));
        font.set("Widths", Object::Array(vec![Object::Integer(1000)]));
        let type3_id = doc.add_object(Object::Dictionary(font));
        let mut fonts = Dictionary::new();
        fonts.set("T3", Object::Reference(type3_id));
        let mut xobjects = Dictionary::new();
        xobjects.set("GlyphImg", Object::Reference(glyph_scan));
        xobjects.set("RemovedImg", Object::Reference(removed_scan));
        let mut shared = Dictionary::new();
        shared.set("Font", Object::Dictionary(fonts));
        shared.set("XObject", Object::Dictionary(xobjects));
        let shared_id = doc.add_object(Object::Dictionary(shared));
        let make = |doc: &mut Document, content: &[u8]| -> ObjectId {
            let content_id = add_stream_object(doc, Dictionary::new(), content.to_vec());
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", Object::Reference(content_id));
            page.set("Resources", Object::Reference(shared_id));
            doc.add_object(Object::Dictionary(page))
        };
        let p1 = make(&mut doc, b"BT /T3 24 Tf 72 700 Td (A) Tj ET\n");
        let p2 = make(&mut doc, b"q /RemovedImg Do Q\n");
        finish_doc(&mut doc, root_id, &[p1, p2], &[], tag)
    }

    #[test]
    fn n047a_split_glyph_ei_at_eof_succeeds_and_keeps_glyph_xobject() {
        // N1 repro C (repaired per 0.4.8 review §4): the reported
        // bug needs a FILTERED inline image. lopdf's skip-to-EI
        // recovery requires whitespace after `EI`, so a filtered
        // glyph stream ending exactly at `EI` (EOF, no trailing
        // whitespace) only parses through the newline-retry path in
        // `used_xobject_names`. The unfiltered `/CS /G` fixture this
        // replaces was vacuous (lopdf accepts it without the retry).
        // Non-vacuity: if the retry is removed the glyph context
        // becomes keep-all and the REMOVED page's scan survives in
        // the shared resources — asserting it is pruned distinguishes
        // a real retry parse from the keep-all fallback.
        let glyph =
            b"q /GlyphImg Do Q BI /W 1 /H 1 /CS /DeviceGray /BPC 8 /F /FlateDecode ID zz EI";
        assert!(
            glyph.ends_with(b"EI") && !glyph.ends_with(b"EI\n"),
            "N1C: fixture must end exactly at EI with no trailing whitespace"
        );
        let src = n047a_type3_doc(glyph, "n047a-glyphc-src");
        let src_doc = Document::load(&src).expect("reload source");
        assert!(
            graph_contains_marker(&src_doc, b"GLYPHSCAN-047A")
                && graph_contains_marker(&src_doc, b"REMOVEDSCAN-047A"),
            "N1C: fixture source must carry both scans before split"
        );
        let out = temp_path("n047a-glyphc-out");
        split(&src, "1", &out, None).expect("N1C: split must succeed despite EI-at-EOF glyph");
        let out_doc = Document::load(&out).expect("reload");
        assert!(
            graph_contains_marker(&out_doc, b"GLYPHSCAN-047A"),
            "N1C: glyph-drawn XObject must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-047A"),
            "N1C: removed page's scan must be pruned — proves the newline-retry \
             parse succeeded (keep-all would have kept it)"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n047a_split_glyph_ws_prefixed_mask_succeeds_and_keeps_glyph_xobject() {
        // N1 repro D: unfiltered inline mask whose data starts with
        // whitespace bytes; lopdf's post-ID whitespace skip eats into
        // the data and strict parse fails. Split must still succeed
        // and keep the glyph context's XObjects.
        let glyph = b"q /GlyphImg Do Q BI /W 2 /H 1 /CS /G /BPC 8 ID   EI Q\n";
        let src = n047a_type3_doc(glyph, "n047a-glyphd-src");
        let out = temp_path("n047a-glyphd-out");
        split(&src, "1", &out, None).expect("N1D: split must succeed despite ws-prefixed mask");
        let out_doc = Document::load(&out).expect("reload");
        assert!(
            graph_contains_marker(&out_doc, b"GLYPHSCAN-047A"),
            "N1D: glyph-drawn XObject must survive"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n047a_split_pattern_resources_context_pruned() {
        // N5: kept page paints a tiling pattern whose own /Resources
        // is the shared dict; the removed page's scan (I2) must not
        // stay reachable through the pattern stream.
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let kept_scan = scan_image_stream(&mut doc, b"KEPTSCAN-N5PAT");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N5PAT");
        let shared_id = shared_xobject_resources(
            &mut doc,
            font_id,
            &[("I1", kept_scan), ("I2", removed_scan)],
        );
        let mut pat_dict = Dictionary::new();
        pat_dict.set("Type", Object::Name(b"Pattern".to_vec()));
        pat_dict.set("PatternType", Object::Integer(1));
        pat_dict.set("PaintType", Object::Integer(1));
        pat_dict.set("TilingType", Object::Integer(1));
        pat_dict.set("BBox", mediabox(10, 10));
        pat_dict.set("XStep", Object::Integer(10));
        pat_dict.set("YStep", Object::Integer(10));
        pat_dict.set("Resources", Object::Reference(shared_id));
        let pat_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            pat_dict,
            b"q /I1 Do Q\n".to_vec(),
        )));
        if let Ok(Object::Dictionary(shared)) = doc.get_object_mut(shared_id) {
            let mut patterns = Dictionary::new();
            patterns.set("P1", Object::Reference(pat_id));
            shared.set("Pattern", Object::Dictionary(patterns));
        }
        let make = |doc: &mut Document, content: &[u8]| -> ObjectId {
            let content_id = add_stream_object(doc, Dictionary::new(), content.to_vec());
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", Object::Reference(content_id));
            page.set("Resources", Object::Reference(shared_id));
            doc.add_object(Object::Dictionary(page))
        };
        let p1 = make(&mut doc, b"/Pattern cs /P1 scn 0 0 20 20 re f\n");
        let p2 = make(&mut doc, b"q /I2 Do Q\n");
        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n047a-pat-src");
        let out = temp_path("n047a-pat-out");
        split(&src, "1", &out, None).expect("N5: split keeping pattern page");
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"KEPTSCAN-N5PAT"),
            "N5: scan drawn by the kept pattern must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N5PAT"),
            "N5: removed page's scan must not stay reachable via the pattern's shared /Resources"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n047a_split_pattern_without_resources_keeps_page_xobject() {
        // N5 converse: pattern with NO own /Resources draws a page
        // XObject; it must not be pruned from the kept page.
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let kept_scan = scan_image_stream(&mut doc, b"KEPTSCAN-N5CONV");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N5CONV");
        let mut pat_dict = Dictionary::new();
        pat_dict.set("Type", Object::Name(b"Pattern".to_vec()));
        pat_dict.set("PatternType", Object::Integer(1));
        pat_dict.set("PaintType", Object::Integer(1));
        pat_dict.set("TilingType", Object::Integer(1));
        pat_dict.set("BBox", mediabox(10, 10));
        pat_dict.set("XStep", Object::Integer(10));
        pat_dict.set("YStep", Object::Integer(10));
        let pat_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            pat_dict,
            b"q /I1 Do Q\n".to_vec(),
        )));
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(font_id));
        let mut xobjects = Dictionary::new();
        xobjects.set("I1", Object::Reference(kept_scan));
        xobjects.set("I2", Object::Reference(removed_scan));
        let mut patterns = Dictionary::new();
        patterns.set("P1", Object::Reference(pat_id));
        let mut resources = Dictionary::new();
        resources.set("Font", Object::Dictionary(fonts));
        resources.set("XObject", Object::Dictionary(xobjects));
        resources.set("Pattern", Object::Dictionary(patterns));
        let p1_content = add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"/Pattern cs /P1 scn 0 0 20 20 re f\n".to_vec(),
        );
        let mut p1 = Dictionary::new();
        p1.set("Type", Object::Name(b"Page".to_vec()));
        p1.set("Parent", Object::Reference(root_id));
        p1.set("MediaBox", mediabox(612, 792));
        p1.set("Contents", Object::Reference(p1_content));
        p1.set("Resources", Object::Dictionary(resources.clone()));
        let p1_id = doc.add_object(Object::Dictionary(p1));
        let p2_content = add_stream_object(&mut doc, Dictionary::new(), b"q /I2 Do Q\n".to_vec());
        let mut p2 = Dictionary::new();
        p2.set("Type", Object::Name(b"Page".to_vec()));
        p2.set("Parent", Object::Reference(root_id));
        p2.set("MediaBox", mediabox(612, 792));
        p2.set("Contents", Object::Reference(p2_content));
        p2.set("Resources", Object::Dictionary(resources));
        let p2_id = doc.add_object(Object::Dictionary(p2));
        let src = finish_doc(&mut doc, root_id, &[p1_id, p2_id], &[], "n047a-conv-src");
        let out = temp_path("n047a-conv-out");
        split(&src, "1", &out, None).expect("N5 converse: split");
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"KEPTSCAN-N5CONV"),
            "N5 converse: page XObject drawn by a resource-less pattern must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N5CONV"),
            "N5 converse: removed page's scan must be pruned"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n047a_split_softmask_group_context_pruned() {
        // N5: ExtGState soft-mask group whose /Resources is the
        // shared dict; removed scan must not stay reachable via it.
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let kept_scan = scan_image_stream(&mut doc, b"KEPTSCAN-N5SM");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N5SM");
        let shared_id = shared_xobject_resources(
            &mut doc,
            font_id,
            &[("I1", kept_scan), ("I2", removed_scan)],
        );
        let mut group_dict = Dictionary::new();
        group_dict.set("Type", Object::Name(b"XObject".to_vec()));
        group_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        group_dict.set("BBox", mediabox(100, 100));
        group_dict.set("Resources", Object::Reference(shared_id));
        let group_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            group_dict,
            b"q /I1 Do Q\n".to_vec(),
        )));
        let mut smask = Dictionary::new();
        smask.set("S", Object::Name(b"Alpha".to_vec()));
        smask.set("G", Object::Reference(group_id));
        let mut gs = Dictionary::new();
        gs.set("Type", Object::Name(b"ExtGState".to_vec()));
        gs.set("SMask", Object::Dictionary(smask));
        let gs_id = doc.add_object(Object::Dictionary(gs));
        if let Ok(Object::Dictionary(shared)) = doc.get_object_mut(shared_id) {
            let mut states = Dictionary::new();
            states.set("GS1", Object::Reference(gs_id));
            shared.set("ExtGState", Object::Dictionary(states));
        }
        let make = |doc: &mut Document, content: &[u8]| -> ObjectId {
            let content_id = add_stream_object(doc, Dictionary::new(), content.to_vec());
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", Object::Reference(content_id));
            page.set("Resources", Object::Reference(shared_id));
            doc.add_object(Object::Dictionary(page))
        };
        let p1 = make(&mut doc, b"/GS1 gs 0 0 20 20 re f\n");
        let p2 = make(&mut doc, b"q /I2 Do Q\n");
        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n047a-sm-src");
        let out = temp_path("n047a-sm-out");
        split(&src, "1", &out, None).expect("N5: split keeping soft-mask page");
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"KEPTSCAN-N5SM"),
            "N5: scan drawn by the soft-mask group must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N5SM"),
            "N5: removed page's scan must not stay reachable via the soft-mask group's shared /Resources"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n047a_split_byte_budget_returns_typed_error() {
        // N12: joined page content over the shared byte budget must
        // return the typed ContentExpansionTooLarge (non-consecutive
        // repeats of an incompressible 1 MiB stream). Path exercised
        // since the 0.4.8 fix: page-content decodes are admitted from
        // the per-id cache WITHOUT a decode charge, and each joined
        // copy is charged once — this fixture exceeds the budget on
        // the JOINED charge (~70 MiB appended), not on a decode.
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let kept_scan = scan_image_stream(&mut doc, b"KEPTSCAN-N12B");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N12B");
        let shared_id = shared_xobject_resources(
            &mut doc,
            font_id,
            &[("I1", kept_scan), ("I2", removed_scan)],
        );
        let mut big = vec![b'%'];
        big.extend_from_slice(&incompressible_bytes(1024 * 1024));
        big.extend_from_slice(b"\nq /I1 Do Q\n");
        let big_id = add_stream_object(&mut doc, Dictionary::new(), big);
        let tiny_id = add_stream_object(&mut doc, Dictionary::new(), b"q Q\n".to_vec());
        let mut contents: Vec<Object> = Vec::new();
        for _ in 0..70 {
            contents.push(Object::Reference(big_id));
            contents.push(Object::Reference(tiny_id));
        }
        let mut p1 = Dictionary::new();
        p1.set("Type", Object::Name(b"Page".to_vec()));
        p1.set("Parent", Object::Reference(root_id));
        p1.set("MediaBox", mediabox(612, 792));
        p1.set("Contents", Object::Array(contents));
        p1.set("Resources", Object::Reference(shared_id));
        let p1_id = doc.add_object(Object::Dictionary(p1));
        let p2_content = add_stream_object(&mut doc, Dictionary::new(), b"q /I2 Do Q\n".to_vec());
        let mut p2 = Dictionary::new();
        p2.set("Type", Object::Name(b"Page".to_vec()));
        p2.set("Parent", Object::Reference(root_id));
        p2.set("MediaBox", mediabox(612, 792));
        p2.set("Contents", Object::Reference(p2_content));
        p2.set("Resources", Object::Reference(shared_id));
        let p2_id = doc.add_object(Object::Dictionary(p2));
        let src = finish_doc(&mut doc, root_id, &[p1_id, p2_id], &[], "n047a-budget-src");
        let out = temp_path("n047a-budget-out");
        let err = split(&src, "1", &out, None)
            .expect_err("N12: over-budget split must fail with the typed budget error");
        assert!(
            matches!(err, EditError::ContentExpansionTooLarge { .. }),
            "N12: expected ContentExpansionTooLarge, got {err:?}"
        );
        assert!(
            !out.exists(),
            "N12: no output may be written on budget error"
        );
        let _ = std::fs::remove_file(&src);
    }

    /// ASCII85-encode `data` (Adobe `~>`-terminated), with the `z`
    /// shorthand for an all-zero group and a partial final group
    /// emitted as `len + 1` chars — the shapes
    /// [`decode_ascii85_limited`] must handle (N12 round 2).
    fn ascii85_encode(data: &[u8]) -> Vec<u8> {
        fn encode_group(val: u32, out: &mut Vec<u8>) {
            let mut chars = [0u8; 5];
            let mut v = val;
            for slot in chars.iter_mut().rev() {
                *slot = b'!' + (v % 85) as u8;
                v /= 85;
            }
            out.extend_from_slice(&chars);
        }
        let mut out = Vec::new();
        for chunk in data.chunks(4) {
            if chunk.len() == 4 && chunk.iter().all(|&b| b == 0) {
                out.push(b'z');
                continue;
            }
            let mut padded = [0u8; 4];
            padded[..chunk.len()].copy_from_slice(chunk);
            let val = u32::from_be_bytes(padded);
            if chunk.len() == 4 {
                encode_group(val, &mut out);
            } else {
                let mut tmp = Vec::new();
                encode_group(val, &mut tmp);
                out.extend_from_slice(&tmp[..chunk.len() + 1]);
            }
        }
        out.extend_from_slice(b"~>");
        out
    }

    #[test]
    fn n047a_split_flate_bomb_in_type3_glyph_returns_typed_error() {
        // N12 round 2: `inflate_limited` itself must stop a
        // FlateDecode bomb in a Type-3 glyph program (a context the
        // pre-fix walk decoded with no byte cap, so split succeeded
        // there). The budget test above uses plain streams and passes
        // pre-fix via the joined-page cap; this fixture inflates past
        // the whole shared walk budget from a tiny compressed stream.
        use std::io::Write as _;
        let inflated_len = MAX_SPLIT_WALK_BYTES + 1024 * 1024;
        let mut inflated: Vec<u8> = Vec::with_capacity(inflated_len);
        inflated.extend_from_slice(b"q /GlyphImg Do Q\n%");
        inflated.resize(inflated_len - 1, b'A');
        inflated.push(b'\n');
        assert_eq!(inflated.len(), inflated_len);
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(&inflated).expect("compress fixture");
        let compressed = encoder.finish().expect("finish fixture");
        assert!(
            compressed.len() * 10 < inflated_len,
            "N12: fixture must be honest — {} compressed bytes inflating to {}",
            compressed.len(),
            inflated_len
        );
        drop(inflated);

        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let glyph_scan = scan_image_stream(&mut doc, b"GLYPHSCAN-N12F");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N12F");
        let mut glyph_dict = Dictionary::new();
        glyph_dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        let proc_id = doc.add_object(Object::Stream(lopdf::Stream::new(glyph_dict, compressed)));
        let mut charprocs = Dictionary::new();
        charprocs.set("A", Object::Reference(proc_id));
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type3".to_vec()));
        font.set("Name", Object::Name(b"T3".to_vec()));
        font.set("FontBBox", mediabox(10, 10));
        font.set(
            "FontMatrix",
            Object::Array(vec![
                Object::Real(0.001),
                Object::Integer(0),
                Object::Integer(0),
                Object::Real(0.001),
                Object::Integer(0),
                Object::Integer(0),
            ]),
        );
        font.set("CharProcs", Object::Dictionary(charprocs));
        font.set("Encoding", Object::Dictionary(Dictionary::new()));
        font.set("FirstChar", Object::Integer(65));
        font.set("LastChar", Object::Integer(65));
        font.set("Widths", Object::Array(vec![Object::Integer(1000)]));
        let type3_id = doc.add_object(Object::Dictionary(font));
        let mut fonts = Dictionary::new();
        fonts.set("T3", Object::Reference(type3_id));
        let mut xobjects = Dictionary::new();
        xobjects.set("GlyphImg", Object::Reference(glyph_scan));
        xobjects.set("RemovedImg", Object::Reference(removed_scan));
        let mut shared = Dictionary::new();
        shared.set("Font", Object::Dictionary(fonts));
        shared.set("XObject", Object::Dictionary(xobjects));
        let shared_id = doc.add_object(Object::Dictionary(shared));
        let make = |doc: &mut Document, content: &[u8]| -> ObjectId {
            let content_id = add_stream_object(doc, Dictionary::new(), content.to_vec());
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", Object::Reference(content_id));
            page.set("Resources", Object::Reference(shared_id));
            doc.add_object(Object::Dictionary(page))
        };
        let p1 = make(&mut doc, b"BT /T3 24 Tf 72 700 Td (A) Tj ET\n");
        let p2 = make(&mut doc, b"q /RemovedImg Do Q\n");
        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n047a-flatebomb-src");
        let out = temp_path("n047a-flatebomb-out");
        let _ = std::fs::remove_file(&out);
        let err = split(&src, "1", &out, None)
            .expect_err("N12: FlateDecode bomb in a Type-3 glyph must fail typed");
        assert!(
            matches!(err, EditError::ContentExpansionTooLarge { .. }),
            "N12: expected ContentExpansionTooLarge, got {err:?}"
        );
        assert!(
            !out.exists(),
            "N12: no output may be written on inflate-budget error"
        );
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn n047a_split_ascii85_form_survives_and_removed_pruned() {
        // N12 round 2: `decode_ascii85_limited` must actually decode
        // a kept form's ASCII85 content (including the `z` shorthand
        // and a padded partial final group) so the walk sees its
        // `/I1 Do`. Had decoding failed, the form's context would be
        // keep-all and the removed page's scan would survive in the
        // shared `/Resources` — so `/I2` pruned + `/I1` kept pins it.
        let mut form_plain = b"q /I1 Do Q\n%".to_vec();
        form_plain.extend_from_slice(&[0, 0, 0, 0]);
        form_plain.push(b'\n');
        assert_ne!(
            form_plain.len() % 4,
            0,
            "N12: fixture must exercise the padded partial final group"
        );
        let encoded = ascii85_encode(&form_plain);
        assert!(
            encoded.contains(&b'z') && encoded.ends_with(b"~>"),
            "N12: fixture must carry the z shorthand and ~> terminator: {:?}",
            String::from_utf8_lossy(&encoded)
        );
        let decoded = decode_ascii85_limited(&encoded, MAX_SPLIT_WALK_BYTES)
            .expect("N12: ASCII85 fixture must decode through the limited decoder");
        assert_eq!(decoded, form_plain, "N12: ASCII85 fixture round-trip");

        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let kept_scan = scan_image_stream(&mut doc, b"KEPTSCAN-N12A85");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N12A85");
        let mut form_dict = Dictionary::new();
        form_dict.set("Type", Object::Name(b"XObject".to_vec()));
        form_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        form_dict.set("BBox", mediabox(100, 100));
        form_dict.set("Filter", Object::Name(b"ASCII85Decode".to_vec()));
        let form_id = doc.add_object(Object::Stream(lopdf::Stream::new(form_dict, encoded)));
        let shared_id = shared_xobject_resources(
            &mut doc,
            font_id,
            &[("Fm1", form_id), ("I1", kept_scan), ("I2", removed_scan)],
        );
        let make_page = |doc: &mut Document, contents: Object| -> ObjectId {
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", contents);
            page.set("Resources", Object::Reference(shared_id));
            doc.add_object(Object::Dictionary(page))
        };
        let kept_content =
            add_stream_object(&mut doc, Dictionary::new(), b"q /Fm1 Do Q\n".to_vec());
        let p1 = make_page(&mut doc, Object::Reference(kept_content));
        // The removed page's content is ASCII85 too; its `/I2` draw
        // must be pruned from the shared resources either way.
        let mut removed_dict = Dictionary::new();
        removed_dict.set("Filter", Object::Name(b"ASCII85Decode".to_vec()));
        let removed_content_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            removed_dict,
            ascii85_encode(b"q /I2 Do Q\n"),
        )));
        let p2 = make_page(&mut doc, Object::Reference(removed_content_id));
        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n047a-a85-src");
        let src_doc = Document::load(&src).expect("reload source");
        assert!(
            graph_contains_marker(&src_doc, b"KEPTSCAN-N12A85")
                && graph_contains_marker(&src_doc, b"REMOVEDSCAN-N12A85"),
            "N12: fixture source must carry both scans before split"
        );
        let out = temp_path("n047a-a85-out");
        split(&src, "1", &out, None).expect("N12: split keeping the ASCII85 form page");
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"KEPTSCAN-N12A85"),
            "N12: scan drawn by the ASCII85-decoded form must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N12A85"),
            "N12: removed page's scan must be pruned (proves the ASCII85 form decoded, not keep-all)"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n047a_merge_same_input_duplicate_roots_not_renamed() {
        // N14: one input whose two root fields share the name
        // "choice" (a supported duplicate-radio shape) merged with
        // another file: both roots keep the name, no rename/warning.
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let page_id = text_page(&mut doc, font_id, root_id, "PageN14");
        let mut root_fields: Vec<Object> = Vec::new();
        for (child, value) in [("A", "VALA14"), ("B", "VALB14")] {
            let mut root_fld = Dictionary::new();
            root_fld.set("T", Object::string_literal("choice"));
            let root_field_id = doc.add_object(Object::Dictionary(root_fld));
            let mut child_fld = Dictionary::new();
            child_fld.set("FT", Object::Name(b"Tx".to_vec()));
            child_fld.set("T", Object::string_literal(child));
            child_fld.set("V", Object::string_literal(value));
            child_fld.set("Parent", Object::Reference(root_field_id));
            let child_id = doc.add_object(Object::Dictionary(child_fld));
            let mut kid = Dictionary::new();
            kid.set("Type", Object::Name(b"Annot".to_vec()));
            kid.set("Subtype", Object::Name(b"Widget".to_vec()));
            kid.set("P", Object::Reference(page_id));
            kid.set("Parent", Object::Reference(child_id));
            kid.set(
                "Rect",
                Object::Array(vec![
                    Object::Integer(72),
                    Object::Integer(600),
                    Object::Integer(300),
                    Object::Integer(620),
                ]),
            );
            let kid_id = doc.add_object(Object::Dictionary(kid));
            if let Ok(Object::Dictionary(childd)) = doc.get_object_mut(child_id) {
                childd.set("Kids", Object::Array(vec![Object::Reference(kid_id)]));
            }
            if let Ok(Object::Dictionary(root)) = doc.get_object_mut(root_field_id) {
                root.set("Kids", Object::Array(vec![Object::Reference(child_id)]));
            }
            root_fields.push(Object::Reference(root_field_id));
        }
        let mut acro = Dictionary::new();
        acro.set("Fields", Object::Array(root_fields));
        let acro_id = doc.add_object(Object::Dictionary(acro));
        let a = finish_doc(
            &mut doc,
            root_id,
            &[page_id],
            &[("AcroForm", Object::Reference(acro_id))],
            "n047a-n14a",
        );
        let b = n9_form_pdf("n047a-n14b", "solo", "Only", "VALB2", &[], &[], false);
        let out = temp_path("n047a-n14-out");
        let report = merge(&[a.clone(), b.clone()], &out, false).expect("N14: merge");
        assert!(
            report.warnings.is_empty(),
            "N14: same-input duplicate roots must not warn/rename: {:?}",
            report.warnings
        );
        let fields = list_fields(&out).expect("list merged");
        let names: Vec<String> = fields.iter().map(|f| f.name.clone()).collect();
        assert!(
            names.iter().any(|n| n == "choice.A") && names.iter().any(|n| n == "choice.B"),
            "N14: both same-input 'choice' roots must keep their name: {names:?}"
        );
        for p in [&a, &b, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    /// (key, /BaseFont) pairs of the merged `/DR /Font`, sorted by key.
    fn merged_dr_fonts(out: &Path) -> Vec<(String, String)> {
        let doc = Document::load(out).expect("reload merged");
        let catalog = doc.catalog().expect("catalog");
        let acro_id = catalog
            .get(b"AcroForm")
            .expect("AcroForm")
            .clone()
            .as_reference()
            .expect("indirect AcroForm");
        let acro = doc.get_dictionary(acro_id).expect("acro dict").clone();
        let dr = match acro.get(b"DR").expect("DR") {
            Object::Dictionary(d) => d.clone(),
            Object::Reference(id) => doc.get_dictionary(*id).expect("DR dict").clone(),
            other => panic!("DR must be a dict, got {other:?}"),
        };
        let fonts = match dr.get(b"Font").expect("DR /Font") {
            Object::Dictionary(d) => d.clone(),
            Object::Reference(id) => doc.get_dictionary(*id).expect("Font dict").clone(),
            other => panic!("DR /Font must be a dict, got {other:?}"),
        };
        let mut pairs: Vec<(String, String)> = fonts
            .iter()
            .map(|(k, v)| {
                let font_dict = match v {
                    Object::Dictionary(d) => d.clone(),
                    Object::Reference(id) => doc.get_dictionary(*id).expect("font dict").clone(),
                    other => panic!("DR font must be a dict, got {other:?}"),
                };
                let base = match font_dict.get(b"BaseFont") {
                    Ok(Object::Name(n)) => String::from_utf8_lossy(n).into_owned(),
                    other => panic!("DR font must carry /BaseFont, got {other:?}"),
                };
                (String::from_utf8_lossy(k).into_owned(), base)
            })
            .collect();
        pairs.sort();
        pairs
    }

    /// An `n9_form_pdf` whose /DR /Helv font is rewritten to `base_font`
    /// (a genuinely different font under the same /DR key).
    fn n9_form_pdf_with_dr_font(tag: &str, base_font: &str) -> PathBuf {
        let src = n9_form_pdf(
            tag,
            &format!("form-{tag}"),
            "Child",
            "V",
            &["Helv"],
            &[],
            false,
        );
        let mut doc = Document::load(&src).expect("load DR variant source");
        let catalog_id = doc
            .trailer
            .get(b"Root")
            .expect("Root")
            .as_reference()
            .expect("catalog ref");
        let acro_id = doc
            .get_dictionary(catalog_id)
            .expect("catalog")
            .get(b"AcroForm")
            .expect("AcroForm")
            .clone()
            .as_reference()
            .expect("acro ref");
        let dr_dict = resolve_dict(
            &doc,
            doc.get_dictionary(acro_id)
                .expect("acro")
                .get(b"DR")
                .expect("DR"),
        )
        .expect("DR dict");
        let helv_obj = resolve_dict(&doc, dr_dict.get(b"Font").expect("DR /Font"))
            .expect("DR fonts")
            .get(b"Helv")
            .expect("Helv")
            .clone();
        let helv_id = helv_obj.as_reference().expect("Helv ref");
        doc.get_dictionary_mut(helv_id)
            .expect("Helv dict")
            .set("BaseFont", Object::Name(base_font.as_bytes().to_vec()));
        save(&mut doc, &src).expect("save DR variant source");
        src
    }

    #[test]
    fn n047a_merge_dr_conflicting_font_renamed_not_dropped() {
        // N14 /DR: a later input's DIFFERENT /Helv font (Times-Roman,
        // not the same fixture helper output) must not be silently
        // dropped — it is kept under a fresh key, and the two entries
        // must genuinely differ.
        let a = n9_form_pdf_with_dr_font("n047a-dra", "Helvetica");
        let b = n9_form_pdf_with_dr_font("n047a-drbx", "Times-Roman");
        let out = temp_path("n047a-dr-out");
        merge(&[a.clone(), b.clone()], &out, false).expect("N14: merge DR conflict");
        let fonts = merged_dr_fonts(&out);
        assert_eq!(
            fonts,
            vec![
                ("Helv".to_string(), "Helvetica".to_string()),
                ("Helv_2".to_string(), "Times-Roman".to_string()),
            ],
            "N14: conflicting later Helv must be kept renamed with its own font"
        );
        for p in [&a, &b, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn n048a_merge_dr_identical_font_reused_not_duplicated() {
        // 0.4.8 /DR dedup: two inputs whose /Helv fonts are identical
        // (same pre-renumbering content) must reuse ONE key — the
        // post-renumbering reference comparison made them look
        // different and produced Helv_2/Helv_3 duplicates.
        let a = n9_form_pdf_with_dr_font("n048a-dra", "Helvetica");
        let b = n9_form_pdf_with_dr_font("n048a-drb", "Helvetica");
        let out = temp_path("n048a-dr-out");
        merge(&[a.clone(), b.clone()], &out, false).expect("merge identical DR fonts");
        let fonts = merged_dr_fonts(&out);
        assert_eq!(
            fonts,
            vec![("Helv".to_string(), "Helvetica".to_string())],
            "identical /DR fonts must be reused under one key, got {fonts:?}"
        );
        for p in [&a, &b, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    /// The object id of the `/DR /Font /Helv` entry in `doc`.
    fn loaded_dr_helv_ref(doc: &Document) -> ObjectId {
        let catalog_id = doc
            .trailer
            .get(b"Root")
            .expect("Root")
            .as_reference()
            .expect("catalog ref");
        let acro_id = doc
            .get_dictionary(catalog_id)
            .expect("catalog")
            .get(b"AcroForm")
            .expect("AcroForm")
            .clone()
            .as_reference()
            .expect("acro ref");
        let dr_dict = resolve_dict(
            doc,
            doc.get_dictionary(acro_id)
                .expect("acro")
                .get(b"DR")
                .expect("DR"),
        )
        .expect("DR dict");
        resolve_dict(doc, dr_dict.get(b"Font").expect("DR /Font"))
            .expect("DR fonts")
            .get(b"Helv")
            .expect("Helv")
            .clone()
            .as_reference()
            .expect("Helv ref")
    }

    /// An `n9_form_pdf` whose /DR /Helv font carries a doubling-DAG
    /// `/DAG` entry: each level is a dictionary referencing the
    /// previous level TWICE, so naive re-expansion of the chain
    /// costs ~2^levels visits for `levels` source objects.
    fn n9_form_pdf_with_dr_dag_font(tag: &str, levels: usize) -> PathBuf {
        let src = n9_form_pdf(
            tag,
            &format!("form-{tag}"),
            "Child",
            "V",
            &["Helv"],
            &[],
            false,
        );
        let mut doc = Document::load(&src).expect("load DAG DR variant source");
        let mut leaf = Dictionary::new();
        leaf.set("Leaf", Object::Integer(1));
        let mut prev = doc.add_object(Object::Dictionary(leaf));
        for _ in 0..levels {
            let mut node = Dictionary::new();
            node.set("A", Object::Reference(prev));
            node.set("B", Object::Reference(prev));
            prev = doc.add_object(Object::Dictionary(node));
        }
        let helv_id = loaded_dr_helv_ref(&doc);
        doc.get_dictionary_mut(helv_id)
            .expect("Helv dict")
            .set("DAG", Object::Reference(prev));
        save(&mut doc, &src).expect("save DAG DR variant source");
        src
    }

    #[test]
    fn n048a_r2_merge_dr_doubling_dag_font_is_bounded_and_renamed() {
        // Round-2 blocker: a crafted /DR font whose object graph
        // doubles per level made `canonical_object_key` re-expand
        // exponentially (~156 ms already at level 19, growing 2x per
        // level). The budgeted walk must cut it off: canonical key
        // is `None`, the entries read as not-equal, and merge takes
        // the conflict path — both fonts kept, later one renamed —
        // instead of hanging or dropping an entry. Pre-fix this
        // fixture deduped to a single Helv (and took exponential
        // time in the comparison).
        let a = n9_form_pdf_with_dr_dag_font("n048a-r2-daga", 19);
        let doc = Document::load(&a).expect("reload DAG fixture");
        let helv = loaded_dr_helv_ref(&doc);
        assert!(
            canonical_object_key(&doc, &Object::Reference(helv)).is_none(),
            "level-19 doubling DAG must exhaust the canonical visit budget"
        );
        drop(doc);
        let b = n9_form_pdf_with_dr_dag_font("n048a-r2-dagb", 19);
        let out = temp_path("n048a-r2-dr-out");
        merge(&[a.clone(), b.clone()], &out, false).expect("merge doubling-DAG DR fonts");
        let fonts = merged_dr_fonts(&out);
        assert_eq!(
            fonts,
            vec![
                ("Helv".to_string(), "Helvetica".to_string()),
                ("Helv_2".to_string(), "Helvetica".to_string()),
            ],
            "over-budget /DR fonts must fall back to rename, keeping both, got {fonts:?}"
        );
        for p in [&a, &b, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn n048a_r2_canonical_stream_bytes_are_charged_per_visit() {
        // The byte budget, not the visit budget, must bound a DAG
        // whose shared LEAF is a large stream: 12 doubling levels
        // revisit the leaf 4096 times (~16k visits, far under the
        // visit cap) but would copy 4096 x 64 KiB into the key
        // without a per-visit stream-byte charge.
        let mut doc = Document::with_version("1.7");
        let leaf = doc.add_object(Object::Stream(lopdf::Stream::new(
            Dictionary::new(),
            vec![b'x'; 64 * 1024],
        )));
        assert!(
            canonical_object_key(&doc, &Object::Reference(leaf)).is_some(),
            "a single 64 KiB stream must be within the canonical byte budget"
        );
        let mut prev = leaf;
        for _ in 0..12 {
            let mut node = Dictionary::new();
            node.set("A", Object::Reference(prev));
            node.set("B", Object::Reference(prev));
            prev = doc.add_object(Object::Dictionary(node));
        }
        assert!(
            canonical_object_key(&doc, &Object::Reference(prev)).is_none(),
            "repeated stream bytes in a doubling DAG must exhaust the byte budget"
        );
    }

    // ---- 0.4.8 fix A repro tests (opus-review §3 N11/N12/N13, P3) ----

    #[test]
    fn n11_split_unused_pattern_and_softmask_are_not_walked() {
        // N11: shared /Resources lists patterns /P2 (resource-less,
        // draws /Scan2, referenced only by removed page 2) and an
        // unused soft mask /GS2 (group draws /Scan2), plus an unused
        // pattern /P3 whose content panics lopdf's parser. Splitting
        // page 1 (which paints only /P1 and /GS1) must prune /Scan2
        // and must not fail on /P3: unpainted patterns/masks are not
        // walked as if drawn.
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let kept_scan = scan_image_stream(&mut doc, b"KEPTSCAN-N11");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N11");
        let tiling = |doc: &mut Document, content: &[u8]| -> ObjectId {
            let mut d = Dictionary::new();
            d.set("Type", Object::Name(b"Pattern".to_vec()));
            d.set("PatternType", Object::Integer(1));
            d.set("PaintType", Object::Integer(1));
            d.set("TilingType", Object::Integer(1));
            d.set("BBox", mediabox(10, 10));
            d.set("XStep", Object::Integer(10));
            d.set("YStep", Object::Integer(10));
            doc.add_object(Object::Stream(lopdf::Stream::new(d, content.to_vec())))
        };
        let pat1 = tiling(&mut doc, b"q /Scan1 Do Q\n");
        let pat2 = tiling(&mut doc, b"q /Scan2 Do Q\n");
        // Panic bytes (missing /CS unwraps in lopdf inline-image
        // parsing): walked pre-fix, ignored post-fix.
        let pat3 = tiling(&mut doc, b"q BI /W 1 /H 1 /BPC 8 ID x EI Q\n");
        let group = |doc: &mut Document, content: &[u8]| -> ObjectId {
            let mut d = Dictionary::new();
            d.set("Type", Object::Name(b"XObject".to_vec()));
            d.set("Subtype", Object::Name(b"Form".to_vec()));
            d.set("BBox", mediabox(100, 100));
            doc.add_object(Object::Stream(lopdf::Stream::new(d, content.to_vec())))
        };
        let group1 = group(&mut doc, b"q /Scan1 Do Q\n");
        let group2 = group(&mut doc, b"q /Scan2 Do Q\n");
        let gs = |doc: &mut Document, g: ObjectId| -> ObjectId {
            let mut smask = Dictionary::new();
            smask.set("S", Object::Name(b"Alpha".to_vec()));
            smask.set("G", Object::Reference(g));
            let mut d = Dictionary::new();
            d.set("Type", Object::Name(b"ExtGState".to_vec()));
            d.set("SMask", Object::Dictionary(smask));
            doc.add_object(Object::Dictionary(d))
        };
        let gs1 = gs(&mut doc, group1);
        let gs2 = gs(&mut doc, group2);
        let shared_id = {
            let mut fonts = Dictionary::new();
            fonts.set("F1", Object::Reference(font_id));
            let mut xobjects = Dictionary::new();
            xobjects.set("Scan1", Object::Reference(kept_scan));
            xobjects.set("Scan2", Object::Reference(removed_scan));
            let mut patterns = Dictionary::new();
            patterns.set("P1", Object::Reference(pat1));
            patterns.set("P2", Object::Reference(pat2));
            patterns.set("P3", Object::Reference(pat3));
            let mut states = Dictionary::new();
            states.set("GS1", Object::Reference(gs1));
            states.set("GS2", Object::Reference(gs2));
            let mut shared = Dictionary::new();
            shared.set("Font", Object::Dictionary(fonts));
            shared.set("XObject", Object::Dictionary(xobjects));
            shared.set("Pattern", Object::Dictionary(patterns));
            shared.set("ExtGState", Object::Dictionary(states));
            doc.add_object(Object::Dictionary(shared))
        };
        let make = |doc: &mut Document, content: &[u8]| -> ObjectId {
            let content_id = add_stream_object(doc, Dictionary::new(), content.to_vec());
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", Object::Reference(content_id));
            page.set("Resources", Object::Reference(shared_id));
            doc.add_object(Object::Dictionary(page))
        };
        let p1 = make(&mut doc, b"/Pattern cs /P1 scn /GS1 gs 0 0 20 20 re f\n");
        let p2 = make(&mut doc, b"q /Scan2 Do Q\n");
        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n11-src");
        let src_doc = Document::load(&src).expect("reload source");
        assert!(
            graph_contains_marker(&src_doc, b"KEPTSCAN-N11")
                && graph_contains_marker(&src_doc, b"REMOVEDSCAN-N11"),
            "N11: fixture source must carry both scans before split"
        );
        let out = temp_path("n11-out");
        split(&src, "1", &out, None)
            .expect("N11: split must not fail on the unused panic pattern /P3");
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"KEPTSCAN-N11"),
            "N11: scans drawn by the PAINTED pattern /P1 and mask /GS1 must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N11"),
            "N11: /Scan2 (only unused /P2, /GS2 and the removed page draw it) must be pruned"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n12_split_page_content_over_32mib_succeeds() {
        // N12: a ~40 MiB (decompressed) page content stream must
        // split: the decode and the joined copy must not both charge
        // the 64 MiB walk budget (real cap was ~32 MiB).
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let kept_scan = scan_image_stream(&mut doc, b"KEPTSCAN-N12BIG");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N12BIG");
        let shared_id = shared_xobject_resources(
            &mut doc,
            font_id,
            &[("I1", kept_scan), ("I2", removed_scan)],
        );
        let mut content: Vec<u8> = b"q /I1 Do Q\n%".to_vec();
        content.extend(std::iter::repeat_n(b'A', 40 * 1024 * 1024));
        content.push(b'\n');
        assert!(
            content.len() > MAX_SPLIT_WALK_BYTES / 2 && content.len() < MAX_SPLIT_WALK_BYTES,
            "N12: fixture decompressed content ({} bytes) must sit between 32 and 64 MiB",
            content.len()
        );
        let content_id = add_stream_object(&mut doc, Dictionary::new(), content);
        let mut p1 = Dictionary::new();
        p1.set("Type", Object::Name(b"Page".to_vec()));
        p1.set("Parent", Object::Reference(root_id));
        p1.set("MediaBox", mediabox(612, 792));
        p1.set("Contents", Object::Reference(content_id));
        p1.set("Resources", Object::Reference(shared_id));
        let p1_id = doc.add_object(Object::Dictionary(p1));
        let p2_content = add_stream_object(&mut doc, Dictionary::new(), b"q /I2 Do Q\n".to_vec());
        let mut p2 = Dictionary::new();
        p2.set("Type", Object::Name(b"Page".to_vec()));
        p2.set("Parent", Object::Reference(root_id));
        p2.set("MediaBox", mediabox(612, 792));
        p2.set("Contents", Object::Reference(p2_content));
        p2.set("Resources", Object::Reference(shared_id));
        let p2_id = doc.add_object(Object::Dictionary(p2));
        let src = finish_doc(&mut doc, root_id, &[p1_id, p2_id], &[], "n12-big-src");
        let out = temp_path("n12-big-out");
        let report = split(&src, "1", &out, None)
            .expect("N12: ~40 MiB page content must split (single charge, not double)");
        assert_eq!(report.page_count, 1);
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"KEPTSCAN-N12BIG"),
            "N12: drawn scan must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N12BIG"),
            "N12: removed page's scan must be pruned (walk really ran)"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n12_split_page_without_any_xobject_skips_walk() {
        // N12 skip: no reachable context has /XObjects, so the walk
        // must not run at all — its typed errors (here: lopdf panic
        // on the crafted inline image in page content) must not
        // block a split that has nothing to prune.
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let content_id =
            add_stream_object(&mut doc, Dictionary::new(), INLINE_IMAGE_BYTES.to_vec());
        let p1_id = make_page(&mut doc, root_id, Object::Reference(content_id));
        if let Ok(Object::Dictionary(page)) = doc.get_object_mut(p1_id) {
            page.set("Resources", font_resources(font_id));
        }
        let p2_id = text_page(&mut doc, font_id, root_id, "Second");
        let src = finish_doc(&mut doc, root_id, &[p1_id, p2_id], &[], "n12-nox-src");
        let out = temp_path("n12-nox-out");
        let report = split(&src, "1", &out, None)
            .expect("N12: page with no /XObjects anywhere must split without the walk");
        assert_eq!(report.page_count, 1);
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n13_split_direct_type3_font_queue_once() {
        // N13: /Font holds the Type-3 font INLINE (no object id), so
        // the queue-once check must key on the font dictionary's own
        // content. 20k `Tf` operators × 256 glyphs must not queue
        // 5.12M cloned contexts. The glyph scan must survive and the
        // removed page's scan must be pruned.
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let glyph_scan = scan_image_stream(&mut doc, b"GLYPHSCAN-N13");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N13");
        let proc_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            Dictionary::new(),
            b"q /GlyphImg Do Q\n".to_vec(),
        )));
        let mut charprocs = Dictionary::new();
        for i in 0..256 {
            charprocs.set(format!("G{i}"), Object::Reference(proc_id));
        }
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type3".to_vec()));
        font.set("Name", Object::Name(b"T".to_vec()));
        font.set("FontBBox", mediabox(10, 10));
        font.set(
            "FontMatrix",
            Object::Array(vec![
                Object::Real(0.001),
                Object::Integer(0),
                Object::Integer(0),
                Object::Real(0.001),
                Object::Integer(0),
                Object::Integer(0),
            ]),
        );
        font.set("CharProcs", Object::Dictionary(charprocs));
        font.set("Encoding", Object::Dictionary(Dictionary::new()));
        font.set("FirstChar", Object::Integer(0));
        font.set("LastChar", Object::Integer(255));
        font.set("Widths", Object::Array(vec![Object::Integer(1000); 256]));
        let mut fonts = Dictionary::new();
        fonts.set("T", Object::Dictionary(font));
        let mut xobjects = Dictionary::new();
        xobjects.set("GlyphImg", Object::Reference(glyph_scan));
        xobjects.set("RemovedImg", Object::Reference(removed_scan));
        let mut shared = Dictionary::new();
        shared.set("Font", Object::Dictionary(fonts));
        shared.set("XObject", Object::Dictionary(xobjects));
        let shared_id = doc.add_object(Object::Dictionary(shared));
        let mut content: Vec<u8> = Vec::new();
        for _ in 0..20_000 {
            content.extend_from_slice(b"BT /T 1 Tf ET\n");
        }
        let content_id = add_stream_object(&mut doc, Dictionary::new(), content);
        let mut p1 = Dictionary::new();
        p1.set("Type", Object::Name(b"Page".to_vec()));
        p1.set("Parent", Object::Reference(root_id));
        p1.set("MediaBox", mediabox(612, 792));
        p1.set("Contents", Object::Reference(content_id));
        p1.set("Resources", Object::Reference(shared_id));
        let p1_id = doc.add_object(Object::Dictionary(p1));
        let p2_content = add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"q /RemovedImg Do Q\n".to_vec(),
        );
        let mut p2 = Dictionary::new();
        p2.set("Type", Object::Name(b"Page".to_vec()));
        p2.set("Parent", Object::Reference(root_id));
        p2.set("MediaBox", mediabox(612, 792));
        p2.set("Contents", Object::Reference(p2_content));
        p2.set("Resources", Object::Reference(shared_id));
        let p2_id = doc.add_object(Object::Dictionary(p2));
        let src = finish_doc(&mut doc, root_id, &[p1_id, p2_id], &[], "n13-src");
        let out = temp_path("n13-out");
        split(&src, "1", &out, None).expect("N13: split with direct Type-3 font");
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"GLYPHSCAN-N13"),
            "N13: glyph-drawn scan must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N13"),
            "N13: removed page's scan must be pruned"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n048a_predictor_row_larger_than_data_is_rejected() {
        // P3: /Columns sizes predictor row buffers before any data
        // is read. A predicted row larger than the available data
        // must be rejected with the typed predictor error — never
        // sized into an allocation (and never overflowing usize).
        for columns in [1_000i64, 1 << 62] {
            let mut params = Dictionary::new();
            params.set("Predictor", Object::Integer(12));
            params.set("Columns", Object::Integer(columns));
            let err = apply_predictor_limited(vec![0u8; 16], Some(&params))
                .expect_err("predictor row larger than the data must be rejected");
            match &err {
                LimitedDecodeFailure::Error(source) => assert!(
                    source.to_string().contains("predictor row"),
                    "Columns={columns}: error must name the predictor row cause, got: {source}"
                ),
                other => panic!("Columns={columns}: expected Error failure, got {other:?}"),
            }
        }
        // §4 strengthening: 1<<62 alone never overflows usize
        // (bpp=1); Colors=8 x Columns=i64::MAX exercises the
        // checked-multiply overflow arm.
        let mut params = Dictionary::new();
        params.set("Predictor", Object::Integer(12));
        params.set("Columns", Object::Integer(i64::MAX));
        params.set("Colors", Object::Integer(8));
        let err = apply_predictor_limited(vec![0u8; 16], Some(&params))
            .expect_err("overflowing predictor row must be rejected");
        match &err {
            LimitedDecodeFailure::Error(source) => assert!(
                source.to_string().contains("overflow"),
                "error must name the overflow, got: {source}"
            ),
            other => panic!("expected Error failure, got {other:?}"),
        }
    }

    // ---- 0.4.9 fix B repro tests (opus-review §2 N5/N6/N7/N14, §4) ----

    #[test]
    fn n049b_canonical_key_unambiguous_and_over_deep_not_equal() {
        // N7: array items need separators ([1 23] != [12 3]), literal
        // strings are keyed on raw bytes (0xFF != 0xFE, both of which
        // lossy-UTF8 to the same replacement char), and two over-deep
        // objects must NOT both collapse to "<deep>" and compare equal.
        let doc = Document::with_version("1.7");
        let a = Object::Array(vec![Object::Integer(1), Object::Integer(23)]);
        let b = Object::Array(vec![Object::Integer(12), Object::Integer(3)]);
        assert_ne!(
            canonical_object_key(&doc, &a),
            canonical_object_key(&doc, &b),
            "N7: [1 23] and [12 3] must not share a canonical key"
        );
        let s1 = Object::String(vec![0xFF], lopdf::StringFormat::Literal);
        let s2 = Object::String(vec![0xFE], lopdf::StringFormat::Literal);
        assert_ne!(
            canonical_object_key(&doc, &s1),
            canonical_object_key(&doc, &s2),
            "N7: literal strings must be keyed on raw bytes, not lossy UTF-8"
        );
        let nest = |leaf: i64, depth: usize| {
            let mut obj = Object::Integer(leaf);
            for _ in 0..depth {
                obj = Object::Array(vec![obj]);
            }
            obj
        };
        assert!(
            canonical_object_key(&doc, &nest(1, 200)).is_none(),
            "N7: over-deep objects must exhaust (None), not collapse to a shared marker"
        );
        assert!(
            !canonical_objects_equal(&doc, &nest(1, 200), &nest(2, 200)),
            "N7: two different over-deep objects must not compare equal"
        );
        assert!(
            canonical_objects_equal(&doc, &nest(1, 10), &nest(1, 10)),
            "N7: identical shallow objects must still compare equal"
        );
        // Depth pins around MAX_OBJECT_DEPTH (128): 64 and 127 nest
        // fine; 129 exhausts. (Structure-tree depth 64/65 belongs to
        // redraw.rs's MAX_STRUCTURE_* — out of scope for lib.rs.)
        assert!(canonical_object_key(&doc, &nest(1, 64)).is_some());
        assert!(canonical_object_key(&doc, &nest(1, 127)).is_some());
        assert!(
            canonical_object_key(&doc, &nest(1, 129)).is_none(),
            "N7: nesting past MAX_OBJECT_DEPTH must exhaust, not collapse"
        );
    }

    #[test]
    fn n049b_canonical_keyer_cycle_taint_uses_counter_not_sibling_bool() {
        // Round-2 (PR #95 CHANGES-REQUESTED): a bool cycle flag makes
        // the memo taint `saw && !before` blind once an EARLIER sibling
        // tripped the cycle flag. Fixture: P = {a_first: Cyc, b_second: X}
        // where Cyc self-references (trips first) and X = {back: P,
        // mark: 1}. Keying P computes X while P is ACTIVE, so X's
        // `back` truncates to `<cycle>` and its (entry-point-dependent)
        // key collides with fresh Y = {back: Y, mark: 1} (also `<cycle>`
        // from its own self-reference). Pre-fix that poisoned X key is
        // memoised and equal(X, Y) is true; post-fix (cycle counter)
        // X is never memoised from the poisoned walk, so equal(X, Y)
        // is false while equal(X, X) stays true (both sides recompute).
        let mut doc = Document::with_version("1.7");
        let p_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let cyc_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let x_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let y_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let dict_of = |pairs: Vec<(&str, Object)>| {
            let mut d = Dictionary::new();
            for (k, v) in pairs {
                d.set(k, v);
            }
            Object::Dictionary(d)
        };
        *doc.get_object_mut(cyc_id).expect("cyc placeholder") =
            dict_of(vec![("self", Object::Reference(cyc_id))]);
        *doc.get_object_mut(x_id).expect("x placeholder") = dict_of(vec![
            ("back", Object::Reference(p_id)),
            ("mark", Object::Integer(1)),
        ]);
        *doc.get_object_mut(y_id).expect("y placeholder") = dict_of(vec![
            ("back", Object::Reference(y_id)),
            ("mark", Object::Integer(1)),
        ]);
        *doc.get_object_mut(p_id).expect("p placeholder") = dict_of(vec![
            ("a_first", Object::Reference(cyc_id)),
            ("b_second", Object::Reference(x_id)),
        ]);
        let mut keyer = CanonicalKeyer::new(&doc);
        keyer
            .key(&Object::Reference(p_id))
            .expect("keying P (which poisons X pre-fix) must succeed");
        assert!(
            !keyer.equal(&Object::Reference(x_id), &Object::Reference(y_id)),
            "poisoned X must not false-equal fresh Y={{back: Y, mark: 1}}"
        );
        assert!(
            keyer.equal(&Object::Reference(x_id), &Object::Reference(x_id)),
            "X must still equal itself when recomputed fresh"
        );
    }

    #[test]
    fn n049b_merge_three_inputs_dr_family_reuses_second_times() {
        // N7: Helvetica, Times, Times under /Helv -> Helv, Helv_2, and
        // the third input's Times must reuse Helv_2 (compare against
        // the whole renamed family, not only the base key).
        let a = n9_form_pdf_with_dr_font("n049b-dra", "Helvetica");
        let b = n9_form_pdf_with_dr_font("n049b-drb2", "Times-Roman");
        let c = n9_form_pdf_with_dr_font("n049b-drc", "Times-Roman");
        let out = temp_path("n049b-dr-out");
        merge(&[a.clone(), b.clone(), c.clone()], &out, false)
            .expect("N7: three-input merge with /DR family");
        let fonts = merged_dr_fonts(&out);
        assert_eq!(
            fonts,
            vec![
                ("Helv".to_string(), "Helvetica".to_string()),
                ("Helv_2".to_string(), "Times-Roman".to_string()),
            ],
            "N7: third input's Times must reuse Helv_2, got {fonts:?}"
        );
        for p in [&a, &b, &c, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    /// An `n9_form_pdf` whose /DR /Font holds `keys` names all pointing
    /// at ONE font object carrying a doubling-DAG `/DAG` entry.
    fn n049b_form_pdf_many_dr_keys_dag(tag: &str, keys: usize, levels: usize) -> PathBuf {
        let src = n9_form_pdf(
            tag,
            &format!("form-{tag}"),
            "Child",
            "V",
            &["Helv"],
            &[],
            false,
        );
        let mut doc = Document::load(&src).expect("load many-keys DR variant");
        let mut leaf = Dictionary::new();
        leaf.set("Leaf", Object::Integer(1));
        let mut prev = doc.add_object(Object::Dictionary(leaf));
        for _ in 0..levels {
            let mut node = Dictionary::new();
            node.set("A", Object::Reference(prev));
            node.set("B", Object::Reference(prev));
            prev = doc.add_object(Object::Dictionary(node));
        }
        // Locate the AcroForm object and its /DR /Font dict.
        let catalog_id = doc
            .trailer
            .get(b"Root")
            .expect("Root")
            .as_reference()
            .expect("catalog ref");
        let acro_id = doc
            .get_dictionary(catalog_id)
            .expect("catalog")
            .get(b"AcroForm")
            .expect("AcroForm")
            .clone()
            .as_reference()
            .expect("acro ref");
        let helv_id = loaded_dr_helv_ref(&doc);
        doc.get_dictionary_mut(helv_id)
            .expect("Helv dict")
            .set("DAG", Object::Reference(prev));
        let mut acro = doc.get_dictionary(acro_id).expect("acro").clone();
        let mut dr = resolve_dict(&doc, acro.get(b"DR").expect("DR")).expect("DR dict");
        let mut fonts = resolve_dict(&doc, dr.get(b"Font").expect("DR /Font")).expect("fonts");
        for i in 0..keys {
            fonts.set(format!("K{i}"), Object::Reference(helv_id));
        }
        dr.set("Font", Object::Dictionary(fonts));
        acro.set("DR", Object::Dictionary(dr));
        *doc.get_object_mut(acro_id).expect("acro obj") = Object::Dictionary(acro);
        save(&mut doc, &src).expect("save many-keys DR variant");
        src
    }

    #[test]
    fn n049b_merge_dr_many_colliding_keys_shared_dag_is_bounded() {
        // N5: 200 colliding /DR keys per input, all pointing at one
        // doubling-DAG font. Per-comparison budgets re-walk the DAG
        // 400 times; the per-merge memoised key walks it once per
        // input. 14 levels expand to ~82k visits — inside the 100k
        // per-key budget, so pre-fix the keys compare equal but the
        // walk repeats 400x (seconds); post-fix it is milliseconds.
        // Bounded by COUNT (actual walk visits via the test seam),
        // not wall-clock (0.4.10 §5 audit).
        let keys = 200usize;
        let a = n049b_form_pdf_many_dr_keys_dag("n049b-n5a", keys, 14);
        let b = n049b_form_pdf_many_dr_keys_dag("n049b-n5b", keys, 14);
        let out = temp_path("n049b-n5-out");
        reset_canonical_walk_visits();
        merge(&[a.clone(), b.clone()], &out, false).expect("N5: merge many colliding DR keys");
        let fonts = merged_dr_fonts(&out);
        assert_eq!(
            fonts.len(),
            keys + 1,
            "N5: identical fonts under every key must be reused once (Helv + {keys} K keys), got {} entries",
            fonts.len()
        );
        assert!(
            canonical_walk_visits() < 5_000,
            "N5: shared-DAG merge must walk the DAG once per distinct object, \
             took {} actual walk visits",
            canonical_walk_visits()
        );
        for p in [&a, &b, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn n049b_predictor_checked_multiply_overflow_arm() {
        // §4: 1<<62 with bpp=1 fits usize, so the checked-multiply
        // arm was never exercised. Colors=8 (bpp=8) x Columns=i64::MAX
        // overflows; Colors=1<<62 overflows colors*bits first.
        for (colors, columns) in [(8i64, i64::MAX), (1i64 << 62, 8i64)] {
            let mut params = Dictionary::new();
            params.set("Predictor", Object::Integer(12));
            params.set("Columns", Object::Integer(columns));
            params.set("Colors", Object::Integer(colors));
            let err = apply_predictor_limited(vec![0u8; 16], Some(&params))
                .expect_err("overflowing predictor row must be rejected");
            match &err {
                LimitedDecodeFailure::Error(source) => assert!(
                    source.to_string().contains("overflow"),
                    "Colors={colors} Columns={columns}: error must name the overflow, got: {source}"
                ),
                other => panic!("expected Error failure, got {other:?}"),
            }
        }
    }

    #[test]
    fn n049b_lzw_huge_columns_rejected_before_lopdf_predictor() {
        // N14 (lib.rs side): LZWDecode+Predictor reaches lopdf's
        // decode_frame, whose unchecked bytes_per_pixel*columns can
        // overflow/wrap before allocating. The row size must be
        // validated (checked, against the decode limit) BEFORE
        // lopdf is called. Valid TIFF-LZW literal bytes are used so
        // the LZW stage itself succeeds and only the predictor
        // stage is hostile.
        fn pack_lzw_literals(data: &[u8]) -> Vec<u8> {
            let mut out: Vec<u8> = Vec::new();
            let mut acc: u32 = 0;
            let mut nbits: u32 = 0;
            let mut codes: Vec<u32> = vec![256];
            codes.extend(data.iter().map(|b| u32::from(*b)));
            codes.push(257);
            for code in codes {
                acc = (acc << 9) | code;
                nbits += 9;
                while nbits >= 8 {
                    nbits -= 8;
                    out.push((acc >> nbits) as u8);
                    acc &= (1u32 << nbits) - 1;
                }
            }
            if nbits > 0 {
                out.push((acc << (8 - nbits)) as u8);
            }
            out
        }
        let doc = Document::with_version("1.7");
        let make_stream = |columns: i64, colors: i64, plain: &[u8]| {
            let mut dict = Dictionary::new();
            dict.set("Filter", Object::Name(b"LZWDecode".to_vec()));
            let mut parms = Dictionary::new();
            parms.set("Predictor", Object::Integer(12));
            parms.set("Columns", Object::Integer(columns));
            parms.set("Colors", Object::Integer(colors));
            parms.set("BitsPerComponent", Object::Integer(8));
            dict.set("DecodeParms", Object::Dictionary(parms));
            lopdf::Stream::new(dict, pack_lzw_literals(plain))
        };
        // Hostile: bpp=8, Columns=i64::MAX -> checked-multiply overflow.
        let hostile = make_stream(i64::MAX, 8, &[2, 0, 0, 0, 0, 0, 0, 0, 0]);
        let err = decoded_stream_bytes_limited(&doc, &hostile, MAX_SPLIT_WALK_BYTES)
            .expect_err("N14: huge /Columns on the LZW path must be rejected before lopdf");
        match &err {
            LimitedDecodeFailure::Error(source) => assert!(
                source.to_string().contains("predictor row"),
                "N14: error must name the predictor row cause, got: {source}"
            ),
            other => panic!("N14: expected typed Error failure, got {other:?}"),
        }
        // Legitimate: Columns=1, Colors=1: each PNG row is a filter
        // byte plus 1 data byte, so [2, 0] is one PNG Up row.
        let legit = make_stream(1, 1, &[2, 0]);
        let decoded = decoded_stream_bytes_limited(&doc, &legit, MAX_SPLIT_WALK_BYTES)
            .expect("N14: legitimate LZW+predictor stream must still decode");
        assert_eq!(decoded, vec![0u8], "N14: PNG Up row over zeros stays zero");
    }

    #[test]
    fn n049b_split_type3_inline_font_resources_cycle_terminates() {
        // N6: a DIRECT (inline) Type-3 font whose own /Resources is
        // the very shared resources dict holding the font, and whose
        // glyph proc re-selects the font. A fresh Inline(n) context
        // id per visit defeats (context, name) dedup, so the walk
        // only stops at the visit cap (typed error). Keying the
        // font context by its /Resources object makes the second
        // visit repeat and terminate; the split must succeed.
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let glyph_scan = scan_image_stream(&mut doc, b"GLYPHSCAN-N6CYC");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N6CYC");
        // Placeholder shared-resources object; id known before the
        // font (which references it) is built.
        let shared_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let proc_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            Dictionary::new(),
            b"BT /T 1 Tf ET\nq /GlyphImg Do Q\n".to_vec(),
        )));
        let mut charprocs = Dictionary::new();
        charprocs.set("A", Object::Reference(proc_id));
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type3".to_vec()));
        font.set("Name", Object::Name(b"T".to_vec()));
        font.set("FontBBox", mediabox(10, 10));
        font.set(
            "FontMatrix",
            Object::Array(vec![
                Object::Real(0.001),
                Object::Integer(0),
                Object::Integer(0),
                Object::Real(0.001),
                Object::Integer(0),
                Object::Integer(0),
            ]),
        );
        font.set("CharProcs", Object::Dictionary(charprocs));
        font.set("Encoding", Object::Dictionary(Dictionary::new()));
        font.set("FirstChar", Object::Integer(65));
        font.set("LastChar", Object::Integer(65));
        font.set("Widths", Object::Array(vec![Object::Integer(1000)]));
        font.set("Resources", Object::Reference(shared_id));
        let mut fonts = Dictionary::new();
        fonts.set("T", Object::Dictionary(font));
        let mut xobjects = Dictionary::new();
        xobjects.set("GlyphImg", Object::Reference(glyph_scan));
        xobjects.set("RemovedImg", Object::Reference(removed_scan));
        if let Ok(Object::Dictionary(shared)) = doc.get_object_mut(shared_id) {
            shared.set("Font", Object::Dictionary(fonts));
            shared.set("XObject", Object::Dictionary(xobjects));
        }
        let make_page = |doc: &mut Document, content: &[u8]| -> ObjectId {
            let content_id = add_stream_object(doc, Dictionary::new(), content.to_vec());
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", Object::Reference(content_id));
            page.set("Resources", Object::Reference(shared_id));
            doc.add_object(Object::Dictionary(page))
        };
        let p1 = make_page(&mut doc, b"BT /T 24 Tf 72 700 Td (A) Tj ET\n");
        let p2 = make_page(&mut doc, b"q /RemovedImg Do Q\n");
        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n049b-n6cyc-src");
        let out = temp_path("n049b-n6cyc-out");
        split(&src, "1", &out, None)
            .expect("N6: inline-font /Resources cycle must terminate, not exhaust the visit cap");
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"GLYPHSCAN-N6CYC"),
            "N6: glyph-drawn scan must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N6CYC"),
            "N6: removed page's scan must be pruned"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n049b_split_type3_inline_font_resources_shared_rid_two_kept_pages() {
        // Round-2 (PR #95 CHANGES-REQUESTED): two KEPT pages share one
        // indirect resources object `rid` holding two inline Type-3
        // fonts (T1/T2), each font's /Resources is `rid` itself.
        // T1's glyph draws /Scan1 (page 1 selects T1), T2's glyph
        // draws /Scan2 (page 2 selects T2). Repointing the SHARED
        // original rid's fonts at page 1's pruned clone (Scan1 only)
        // makes page 2's glyph resolve /Scan2 against the Scan1-only
        // clone — its scan is lost. (One font with two glyphs would
        // NOT trigger this: the walk enqueues every CharProcs proc,
        // so both scans land in one context's used set.) Post-fix the
        // original is never mutated (per-page clones suffice): both
        // scans survive, the removed page's scan is pruned.
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let scan1 = scan_image_stream(&mut doc, b"SCAN1-N6TWO");
        let scan2 = scan_image_stream(&mut doc, b"SCAN2-N6TWO");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N6TWO");
        let shared_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let proc_a = doc.add_object(Object::Stream(lopdf::Stream::new(
            Dictionary::new(),
            b"q /Scan1 Do Q\n".to_vec(),
        )));
        let proc_b = doc.add_object(Object::Stream(lopdf::Stream::new(
            Dictionary::new(),
            b"q /Scan2 Do Q\n".to_vec(),
        )));
        let make_font = |name: &str, proc_id: ObjectId| {
            let mut charprocs = Dictionary::new();
            charprocs.set("A", Object::Reference(proc_id));
            let mut font = Dictionary::new();
            font.set("Type", Object::Name(b"Font".to_vec()));
            font.set("Subtype", Object::Name(b"Type3".to_vec()));
            font.set("Name", Object::Name(name.as_bytes().to_vec()));
            font.set("FontBBox", mediabox(10, 10));
            font.set(
                "FontMatrix",
                Object::Array(vec![
                    Object::Real(0.001),
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Real(0.001),
                    Object::Integer(0),
                    Object::Integer(0),
                ]),
            );
            font.set("CharProcs", Object::Dictionary(charprocs));
            font.set("Encoding", Object::Dictionary(Dictionary::new()));
            font.set("FirstChar", Object::Integer(65));
            font.set("LastChar", Object::Integer(65));
            font.set("Widths", Object::Array(vec![Object::Integer(1000)]));
            font.set("Resources", Object::Reference(shared_id));
            Object::Dictionary(font)
        };
        let mut fonts = Dictionary::new();
        fonts.set("T1", make_font("T1", proc_a));
        fonts.set("T2", make_font("T2", proc_b));
        let mut xobjects = Dictionary::new();
        xobjects.set("Scan1", Object::Reference(scan1));
        xobjects.set("Scan2", Object::Reference(scan2));
        xobjects.set("RemovedImg", Object::Reference(removed_scan));
        if let Ok(Object::Dictionary(shared)) = doc.get_object_mut(shared_id) {
            shared.set("Font", Object::Dictionary(fonts));
            shared.set("XObject", Object::Dictionary(xobjects));
        }
        let make_page = |doc: &mut Document, content: &[u8]| -> ObjectId {
            let content_id = add_stream_object(doc, Dictionary::new(), content.to_vec());
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", Object::Reference(content_id));
            page.set("Resources", Object::Reference(shared_id));
            doc.add_object(Object::Dictionary(page))
        };
        let p1 = make_page(&mut doc, b"BT /T1 24 Tf 72 700 Td (A) Tj ET\n");
        let p2 = make_page(&mut doc, b"BT /T2 24 Tf 72 700 Td (A) Tj ET\n");
        let p3 = make_page(&mut doc, b"q /RemovedImg Do Q\n");
        let src = finish_doc(&mut doc, root_id, &[p1, p2, p3], &[], "n049b-n6two-src");
        let src_doc = Document::load(&src).expect("reload source");
        assert!(
            graph_contains_marker(&src_doc, b"SCAN1-N6TWO")
                && graph_contains_marker(&src_doc, b"SCAN2-N6TWO")
                && graph_contains_marker(&src_doc, b"REMOVEDSCAN-N6TWO"),
            "round-2: fixture source must carry all three scans before split"
        );
        let out = temp_path("n049b-n6two-out");
        let report = split(&src, "1-2", &out, None)
            .expect("round-2: two-kept-page split over shared rid must succeed");
        assert_eq!(report.page_count, 2);
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"SCAN1-N6TWO"),
            "round-2: page 1 glyph scan must survive"
        );
        assert!(
            graph_contains_marker(&out_doc, b"SCAN2-N6TWO"),
            "round-2: page 2 glyph scan must survive (shared original rid must not be repointed by page 1)"
        );
        // Marker reachability alone is vacuous here (a stray XObject
        // entry keeps bytes alive while the glyph cannot resolve the
        // name): pin SEMANTIC survival — each page's inline Type-3
        // font /Resources must resolve its glyph's XObject name to
        // the right scan stream.
        fn glyph_scan_content(
            doc: &Document,
            page_no: u32,
            font_name: &[u8],
            xobject_name: &[u8],
        ) -> Option<Vec<u8>> {
            let page_id = *doc.get_pages().get(&page_no)?;
            let page = doc.get_dictionary(page_id).ok()?;
            let resources = resolve_dict(doc, page.get(b"Resources").ok()?)?;
            let fonts = resolve_dict(doc, resources.get(b"Font").ok()?)?;
            let font = resolve_dict(doc, fonts.get(font_name).ok()?)?;
            let font_resources = resolve_dict(doc, font.get(b"Resources").ok()?)?;
            let xobjects = resolve_dict(doc, font_resources.get(b"XObject").ok()?)?;
            let scan = xobjects.get(xobject_name).ok()?;
            let scan_id = scan.as_reference().ok()?;
            match doc.get_object(scan_id).ok()? {
                Object::Stream(stream) => Some(stream.content.clone()),
                _ => None,
            }
        }
        assert_eq!(
            glyph_scan_content(&out_doc, 1, b"T1", b"Scan1").as_deref(),
            Some(&b"SCAN1-N6TWO"[..]),
            "round-2: page 1 font /Resources must resolve /Scan1 to its scan"
        );
        assert_eq!(
            glyph_scan_content(&out_doc, 2, b"T2", b"Scan2").as_deref(),
            Some(&b"SCAN2-N6TWO"[..]),
            "round-2: page 2 font /Resources must resolve /Scan2 to its scan \
             (page 1's repoint of the shared original rid loses it)"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N6TWO"),
            "round-2: removed page's scan must be pruned"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n049b_split_type3_many_glyph_names_same_proc_bounded() {
        // N6: N CharProcs names all point at ONE glyph stream. Pre-fix
        // the walk clones the whole resource context (which embeds
        // the N-entry CharProcs dict) per name BEFORE any visited
        // check -- quadratic blowup (20,000 names OOM-killed the
        // box: 400M cloned entries). RPDF_TEST_GLYPHS overrides the
        // count for a small pre-fix RED run; CI runs the 20,000
        // default. Pin
        // the bound by COUNT: the test-seam push counter must show
        // exactly ONE glyph work item queued, however many names
        // point at the stream. A count, not a clock, cannot flake.
        let glyph_names: usize = std::env::var("RPDF_TEST_GLYPHS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(20_000);
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let glyph_scan = scan_image_stream(&mut doc, b"GLYPHSCAN-N6G");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N6G");
        let proc_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            Dictionary::new(),
            b"q /GlyphImg Do Q\n".to_vec(),
        )));
        let mut charprocs = Dictionary::new();
        for i in 0..glyph_names {
            charprocs.set(format!("G{i}"), Object::Reference(proc_id));
        }
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type3".to_vec()));
        font.set("FontBBox", mediabox(10, 10));
        font.set(
            "FontMatrix",
            Object::Array(vec![
                Object::Real(0.001),
                Object::Integer(0),
                Object::Integer(0),
                Object::Real(0.001),
                Object::Integer(0),
                Object::Integer(0),
            ]),
        );
        font.set("CharProcs", Object::Dictionary(charprocs));
        font.set("Encoding", Object::Dictionary(Dictionary::new()));
        font.set("FirstChar", Object::Integer(0));
        font.set("LastChar", Object::Integer(255));
        font.set("Widths", Object::Array(vec![Object::Integer(1000); 256]));
        let mut fonts = Dictionary::new();
        fonts.set("T", Object::Dictionary(font));
        let mut xobjects = Dictionary::new();
        xobjects.set("GlyphImg", Object::Reference(glyph_scan));
        xobjects.set("RemovedImg", Object::Reference(removed_scan));
        let mut shared = Dictionary::new();
        shared.set("Font", Object::Dictionary(fonts));
        shared.set("XObject", Object::Dictionary(xobjects));
        let shared_id = doc.add_object(Object::Dictionary(shared));
        let make_page = |doc: &mut Document, content: &[u8]| -> ObjectId {
            let content_id = add_stream_object(doc, Dictionary::new(), content.to_vec());
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", Object::Reference(content_id));
            page.set("Resources", Object::Reference(shared_id));
            doc.add_object(Object::Dictionary(page))
        };
        let p1 = make_page(&mut doc, b"BT /T 24 Tf 72 700 Td (A) Tj ET\n");
        let p2 = make_page(&mut doc, b"q /RemovedImg Do Q\n");
        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n049b-n6g-src");
        let out = temp_path("n049b-n6g-out");
        reset_type3_glyph_pushes();
        let started = std::time::Instant::now();
        split(&src, "1", &out, None).expect("N6: many-glyph-names split must succeed");
        let elapsed = started.elapsed();
        assert_eq!(
            type3_glyph_pushes(),
            1,
            "N6: {glyph_names} glyph names pointing at one proc must queue exactly one \
             glyph work item, queued {}",
            type3_glyph_pushes()
        );
        assert!(
            elapsed < std::time::Duration::from_secs(20),
            "N6: many-glyph-names walk must be bounded, took {elapsed:?}"
        );
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"GLYPHSCAN-N6G"),
            "N6: glyph-drawn scan must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N6G"),
            "N6: removed page's scan must be pruned"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n049b_split_repeated_do_form_queue_once() {
        // §4 missing pin: 2,000 `Do`s of the same form XObject must
        // queue (form, context) once; the scan the form draws must
        // survive and the removed page's scan must be pruned.
        let mut doc = Document::with_version("1.7");
        let font_id = minimal_font(&mut doc);
        let root_id = pages_root(&mut doc);
        let kept_scan = scan_image_stream(&mut doc, b"KEPTSCAN-N6DO");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N6DO");
        let mut form_dict = Dictionary::new();
        form_dict.set("Type", Object::Name(b"XObject".to_vec()));
        form_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        form_dict.set("BBox", mediabox(100, 100));
        let form_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            form_dict,
            b"q /I1 Do Q\n".to_vec(),
        )));
        let shared_id = shared_xobject_resources(
            &mut doc,
            font_id,
            &[("Fm1", form_id), ("I1", kept_scan), ("I2", removed_scan)],
        );
        // RPDF_TEST_DOS overrides the Do count for a small pre-fix
        // RED run; CI runs the 20,000 default.
        let do_count: usize = std::env::var("RPDF_TEST_DOS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(20_000);
        let mut content: Vec<u8> = Vec::new();
        for _ in 0..do_count {
            content.extend_from_slice(b"q /Fm1 Do Q\n");
        }
        let content_id = add_stream_object(&mut doc, Dictionary::new(), content);
        let mut p1 = Dictionary::new();
        p1.set("Type", Object::Name(b"Page".to_vec()));
        p1.set("Parent", Object::Reference(root_id));
        p1.set("MediaBox", mediabox(612, 792));
        p1.set("Contents", Object::Reference(content_id));
        p1.set("Resources", Object::Reference(shared_id));
        let p1_id = doc.add_object(Object::Dictionary(p1));
        let p2_content = add_stream_object(&mut doc, Dictionary::new(), b"q /I2 Do Q\n".to_vec());
        let mut p2 = Dictionary::new();
        p2.set("Type", Object::Name(b"Page".to_vec()));
        p2.set("Parent", Object::Reference(root_id));
        p2.set("MediaBox", mediabox(612, 792));
        p2.set("Contents", Object::Reference(p2_content));
        p2.set("Resources", Object::Reference(shared_id));
        let p2_id = doc.add_object(Object::Dictionary(p2));
        let src = finish_doc(&mut doc, root_id, &[p1_id, p2_id], &[], "n049b-do-src");
        let out = temp_path("n049b-do-out");
        let started = std::time::Instant::now();
        split(&src, "1", &out, None).expect("N6: repeated-Do split must succeed");
        eprintln!(
            "n049b repeated-Do walk: {} Dos, elapsed {:?}",
            do_count,
            started.elapsed()
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "N6: repeated-Do walk must be bounded, took {:?}",
            started.elapsed()
        );
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"KEPTSCAN-N6DO"),
            "N6: form-drawn scan must survive repeated Do"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N6DO"),
            "N6: removed page's scan must be pruned"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n049b_any_reachable_follows_pattern_stream_resources() {
        // N6 regression: push-time dedup in `any_reachable_xobjects`
        // must not skip SCANNING queued contexts. The page resources
        // hold no /XObject; only the tiling pattern stream's own
        // /Resources does — reachable must still answer true (else
        // the walk is skipped and the pattern's unused entries leak).
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let img = scan_image_stream(&mut doc, b"IMG-N6SCAN");
        let mut pat_res = Dictionary::new();
        let mut xo = Dictionary::new();
        xo.set("I1", Object::Reference(img));
        pat_res.set("XObject", Object::Dictionary(xo));
        let pat_res_id = doc.add_object(Object::Dictionary(pat_res));
        let mut pat_dict = Dictionary::new();
        pat_dict.set("Type", Object::Name(b"XObject".to_vec()));
        pat_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        pat_dict.set("PatternType", Object::Integer(1));
        pat_dict.set("BBox", mediabox(10, 10));
        pat_dict.set("Resources", Object::Reference(pat_res_id));
        let pat_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            pat_dict,
            b"q /I1 Do Q\n".to_vec(),
        )));
        let mut page_res = Dictionary::new();
        let mut pats = Dictionary::new();
        pats.set("P1", Object::Reference(pat_id));
        // The same pattern listed twice: push-time dedup queues it
        // once, and the pop-side guard must still scan it.
        pats.set("P2", Object::Reference(pat_id));
        page_res.set("Pattern", Object::Dictionary(pats));
        let content_id = add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"/Pattern cs /P1 scn\n".to_vec(),
        );
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(root_id));
        page.set("MediaBox", mediabox(612, 792));
        page.set("Contents", Object::Reference(content_id));
        let page_id = doc.add_object(Object::Dictionary(page));
        assert!(
            any_reachable_xobjects(&doc, page_id, &page_res),
            "N6: XObject reachable only via a pattern stream's own /Resources must be found"
        );
    }

    // ---- 0.4.10 fix B repro tests (opus-review §4 N1/N6/N8/N12) ----

    #[test]
    fn n0410b_split_type3_separate_rid_shared_page_resources_two_kept_pages() {
        // N1 (P1 regression): kept pages 1 and 2 share page /Resources
        // `P` which has NO /XObject (so page-level pruning clones
        // nothing) but holds inline Type-3 fonts T1/T2 whose own
        // /Resources is a SEPARATE object `R` holding
        // /XObject {Scan1 Scan2 RemovedImg}. Page 1 selects T1 (glyph
        // draws /Scan1), page 2 selects T2 (draws /Scan2), page 3 is
        // removed. Pre-fix, page 1's per-context repoint rewrites the
        // fonts inside the SHARED original `P` at a pruned clone of
        // `R` holding only Scan1; page 2 then loses Scan2 (and page 1
        // Scan1 on the second repoint) silently. Unlike the round-2
        // test at `…_shared_rid_two_kept_pages`, `R` is NOT the page
        // resources here, so page-level pruning never forces a clone.
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let scan1 = scan_image_stream(&mut doc, b"SCAN1-N1SEP");
        let scan2 = scan_image_stream(&mut doc, b"SCAN2-N1SEP");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N1SEP");
        let page_res_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let font_res_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let proc_a = doc.add_object(Object::Stream(lopdf::Stream::new(
            Dictionary::new(),
            b"q /Scan1 Do Q\n".to_vec(),
        )));
        let proc_b = doc.add_object(Object::Stream(lopdf::Stream::new(
            Dictionary::new(),
            b"q /Scan2 Do Q\n".to_vec(),
        )));
        let make_font = |name: &str, proc_id: ObjectId| {
            let mut charprocs = Dictionary::new();
            charprocs.set("A", Object::Reference(proc_id));
            let mut font = Dictionary::new();
            font.set("Type", Object::Name(b"Font".to_vec()));
            font.set("Subtype", Object::Name(b"Type3".to_vec()));
            font.set("Name", Object::Name(name.as_bytes().to_vec()));
            font.set("FontBBox", mediabox(10, 10));
            font.set(
                "FontMatrix",
                Object::Array(vec![
                    Object::Real(0.001),
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Real(0.001),
                    Object::Integer(0),
                    Object::Integer(0),
                ]),
            );
            font.set("CharProcs", Object::Dictionary(charprocs));
            font.set("Encoding", Object::Dictionary(Dictionary::new()));
            font.set("FirstChar", Object::Integer(65));
            font.set("LastChar", Object::Integer(65));
            font.set("Widths", Object::Array(vec![Object::Integer(1000)]));
            font.set("Resources", Object::Reference(font_res_id));
            Object::Dictionary(font)
        };
        let mut fonts = Dictionary::new();
        fonts.set("T1", make_font("T1", proc_a));
        fonts.set("T2", make_font("T2", proc_b));
        if let Ok(Object::Dictionary(p)) = doc.get_object_mut(page_res_id) {
            p.set("Font", Object::Dictionary(fonts));
        }
        let mut xobjects = Dictionary::new();
        xobjects.set("Scan1", Object::Reference(scan1));
        xobjects.set("Scan2", Object::Reference(scan2));
        xobjects.set("RemovedImg", Object::Reference(removed_scan));
        if let Ok(Object::Dictionary(r)) = doc.get_object_mut(font_res_id) {
            r.set("XObject", Object::Dictionary(xobjects));
        }
        let make_page = |doc: &mut Document, content: &[u8]| -> ObjectId {
            let content_id = add_stream_object(doc, Dictionary::new(), content.to_vec());
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", Object::Reference(content_id));
            page.set("Resources", Object::Reference(page_res_id));
            doc.add_object(Object::Dictionary(page))
        };
        let p1 = make_page(&mut doc, b"BT /T1 24 Tf 72 700 Td (A) Tj ET\n");
        let p2 = make_page(&mut doc, b"BT /T2 24 Tf 72 700 Td (A) Tj ET\n");
        let p3 = make_page(&mut doc, b"BT /T1 24 Tf 72 700 Td (A) Tj ET\n");
        let src = finish_doc(&mut doc, root_id, &[p1, p2, p3], &[], "n0410b-n1sep-src");
        let src_doc = Document::load(&src).expect("reload source");
        assert!(
            graph_contains_marker(&src_doc, b"SCAN1-N1SEP")
                && graph_contains_marker(&src_doc, b"SCAN2-N1SEP")
                && graph_contains_marker(&src_doc, b"REMOVEDSCAN-N1SEP"),
            "N1: fixture source must carry all three scans before split"
        );
        let out = temp_path("n0410b-n1sep-out");
        let report = split(&src, "1-2", &out, None)
            .expect("N1: two-kept-page split over shared page resources must succeed");
        assert_eq!(report.page_count, 2);
        let out_doc = Document::load(&out).expect("reload split output");
        fn glyph_scan_content(
            doc: &Document,
            page_no: u32,
            font_name: &[u8],
            xobject_name: &[u8],
        ) -> Option<Vec<u8>> {
            let page_id = *doc.get_pages().get(&page_no)?;
            let page = doc.get_dictionary(page_id).ok()?;
            let resources = resolve_dict(doc, page.get(b"Resources").ok()?)?;
            let fonts = resolve_dict(doc, resources.get(b"Font").ok()?)?;
            let font = resolve_dict(doc, fonts.get(font_name).ok()?)?;
            let font_resources = resolve_dict(doc, font.get(b"Resources").ok()?)?;
            let xobjects = resolve_dict(doc, font_resources.get(b"XObject").ok()?)?;
            let scan = xobjects.get(xobject_name).ok()?;
            let scan_id = scan.as_reference().ok()?;
            match doc.get_object(scan_id).ok()? {
                Object::Stream(stream) => Some(stream.content.clone()),
                _ => None,
            }
        }
        assert_eq!(
            glyph_scan_content(&out_doc, 1, b"T1", b"Scan1").as_deref(),
            Some(&b"SCAN1-N1SEP"[..]),
            "N1: page 1 font /Resources must resolve /Scan1 to its scan on a KEPT page"
        );
        assert_eq!(
            glyph_scan_content(&out_doc, 2, b"T2", b"Scan2").as_deref(),
            Some(&b"SCAN2-N1SEP"[..]),
            "N1: page 2 font /Resources must resolve /Scan2 to its scan on a KEPT page \
             (page 1's repoint of the shared page resources loses it)"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N1SEP"),
            "N1: removed page's scan must be pruned"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n0410b_split_many_pattern_and_smask_names_one_stream_queued_once() {
        // N6: 300 pattern names point at ONE tiling-pattern stream
        // and 300 ExtGState names at ONE soft-mask group. Dedup was
        // by NAME, so each painted name queued (and context-cloned)
        // the same stream again. Post-fix the queue is once per
        // (stream id, context): exactly ONE pattern push and ONE
        // smask push by COUNT (test seams).
        let names = 300usize;
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let kept_scan = scan_image_stream(&mut doc, b"KEPTSCAN-N6PAT");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N6PAT");
        let mut pat_dict = Dictionary::new();
        pat_dict.set("PatternType", Object::Integer(1));
        pat_dict.set("BBox", mediabox(10, 10));
        let pat_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            pat_dict,
            b"q /Scan1 Do Q\n".to_vec(),
        )));
        let mut group_dict = Dictionary::new();
        group_dict.set("Type", Object::Name(b"XObject".to_vec()));
        group_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        group_dict.set("BBox", mediabox(100, 100));
        let group_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            group_dict,
            b"q /Scan1 Do Q\n".to_vec(),
        )));
        let mut smask = Dictionary::new();
        smask.set("G", Object::Reference(group_id));
        let mut gs_dict = Dictionary::new();
        gs_dict.set("SMask", Object::Dictionary(smask));
        let gs_id = doc.add_object(Object::Dictionary(gs_dict));
        let mut patterns = Dictionary::new();
        let mut states = Dictionary::new();
        for i in 0..names {
            patterns.set(format!("P{i}"), Object::Reference(pat_id));
            states.set(format!("GS{i}"), Object::Reference(gs_id));
        }
        let mut xobjects = Dictionary::new();
        xobjects.set("Scan1", Object::Reference(kept_scan));
        xobjects.set("Scan2", Object::Reference(removed_scan));
        let mut shared = Dictionary::new();
        shared.set("Pattern", Object::Dictionary(patterns));
        shared.set("ExtGState", Object::Dictionary(states));
        shared.set("XObject", Object::Dictionary(xobjects));
        let shared_id = doc.add_object(Object::Dictionary(shared));
        let mut content: Vec<u8> = b"/Pattern cs\n".to_vec();
        for i in 0..names {
            content.extend_from_slice(format!("/P{i} scn /GS{i} gs\n").as_bytes());
        }
        let make_page = |doc: &mut Document, bytes: &[u8]| -> ObjectId {
            let content_id = add_stream_object(doc, Dictionary::new(), bytes.to_vec());
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", Object::Reference(content_id));
            page.set("Resources", Object::Reference(shared_id));
            doc.add_object(Object::Dictionary(page))
        };
        let p1 = make_page(&mut doc, &content);
        let p2 = make_page(&mut doc, b"q /Scan2 Do Q\n");
        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n0410b-n6pat-src");
        let out = temp_path("n0410b-n6pat-out");
        reset_walk_push_counters();
        split(&src, "1", &out, None).expect("N6: many-names split must succeed");
        assert_eq!(
            pattern_pushes(),
            1,
            "N6: {names} pattern names on one stream (in one context) must queue it once, queued {}",
            pattern_pushes()
        );
        assert_eq!(
            smask_pushes(),
            1,
            "N6: {names} ExtGState names on one group (in one context) must queue it once, queued {}",
            smask_pushes()
        );
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"KEPTSCAN-N6PAT"),
            "N6: scan drawn by the painted pattern/mask must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N6PAT"),
            "N6: removed page's scan must be pruned"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n0410b_split_type3_distinct_glyph_streams_each_queued_once() {
        // N6 (§5 audit): the existing many-glyph test points every
        // name at ONE stream. Distinct-glyph variant: each of N
        // CharProcs names has its OWN proc stream (all drawing the
        // same scan). Each distinct stream must queue exactly once
        // (push count == N by the seam) and the walk must stay
        // bounded — with Arc-shared contexts this no longer clones
        // the page resources dict (which embeds the N-entry
        // CharProcs) per glyph.
        // 0.4.11 N4: each glyph stream ALSO carries its own
        // `/Resources Rg` reference to ONE shared glyph-resources
        // object. Pre-0.4.11 every glyph's child context deep-copied
        // Rg into a fresh Arc; post-fix they share the cached Arc,
        // pinned by the resource-cache-hit seam (>= N-1 hits) so
        // reverting the N4 cache fails this test.
        let glyph_names = 600usize;
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let glyph_scan = scan_image_stream(&mut doc, b"GLYPHSCAN-N6DIST");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N6DIST");
        let mut glyph_res_xobjects = Dictionary::new();
        glyph_res_xobjects.set("GlyphImg", Object::Reference(glyph_scan));
        let mut glyph_res = Dictionary::new();
        glyph_res.set("XObject", Object::Dictionary(glyph_res_xobjects));
        let glyph_res_id = doc.add_object(Object::Dictionary(glyph_res));
        let mut charprocs = Dictionary::new();
        for i in 0..glyph_names {
            let mut proc_dict = Dictionary::new();
            proc_dict.set("Resources", Object::Reference(glyph_res_id));
            let proc_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                proc_dict,
                b"q /GlyphImg Do Q\n".to_vec(),
            )));
            charprocs.set(format!("G{i}"), Object::Reference(proc_id));
        }
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type3".to_vec()));
        font.set("FontBBox", mediabox(10, 10));
        font.set(
            "FontMatrix",
            Object::Array(vec![
                Object::Real(0.001),
                Object::Integer(0),
                Object::Integer(0),
                Object::Real(0.001),
                Object::Integer(0),
                Object::Integer(0),
            ]),
        );
        font.set("CharProcs", Object::Dictionary(charprocs));
        font.set("Encoding", Object::Dictionary(Dictionary::new()));
        font.set("FirstChar", Object::Integer(0));
        font.set("LastChar", Object::Integer(255));
        font.set("Widths", Object::Array(vec![Object::Integer(1000); 256]));
        let mut fonts = Dictionary::new();
        fonts.set("T", Object::Dictionary(font));
        let mut xobjects = Dictionary::new();
        xobjects.set("GlyphImg", Object::Reference(glyph_scan));
        xobjects.set("RemovedImg", Object::Reference(removed_scan));
        let mut shared = Dictionary::new();
        shared.set("Font", Object::Dictionary(fonts));
        shared.set("XObject", Object::Dictionary(xobjects));
        let shared_id = doc.add_object(Object::Dictionary(shared));
        let make_page = |doc: &mut Document, content: &[u8]| -> ObjectId {
            let content_id = add_stream_object(doc, Dictionary::new(), content.to_vec());
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", Object::Reference(content_id));
            page.set("Resources", Object::Reference(shared_id));
            doc.add_object(Object::Dictionary(page))
        };
        let p1 = make_page(&mut doc, b"BT /T 24 Tf 72 700 Td (A) Tj ET\n");
        let p2 = make_page(&mut doc, b"q /RemovedImg Do Q\n");
        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n0410b-n6dist-src");
        let out = temp_path("n0410b-n6dist-out");
        reset_type3_glyph_pushes();
        reset_resource_cache_hits();
        split(&src, "1", &out, None).expect("N6: distinct-glyph split must succeed");
        assert_eq!(
            type3_glyph_pushes(),
            glyph_names,
            "N6: {glyph_names} DISTINCT glyph streams must each queue exactly once, queued {}",
            type3_glyph_pushes()
        );
        assert!(
            resource_cache_hits() >= glyph_names - 1,
            "N4: {glyph_names} glyph streams sharing one indirect \
             /Resources object must resolve it through the Arc cache \
             ({} hits, expected >= {})",
            resource_cache_hits(),
            glyph_names - 1
        );
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"GLYPHSCAN-N6DIST"),
            "N6: glyph-drawn scan must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N6DIST"),
            "N6: removed page's scan must be pruned"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n0410b_any_reachable_inline_fonts_keyed_by_resources_id() {
        // N6 pre-scan: resources object `R` (no /XObject) holds 10
        // INLINE Type-3 fonts whose own /Resources is `R` itself.
        // Dedup keyed only on font object id (absent for inline
        // fonts) re-pushes a copy of `R` per font per pop until the
        // step budget answers true (walk anyway). Keying inline
        // fonts by their /Resources object id pushes `R` once; the
        // correct answer here is FALSE (no reachable /XObject).
        let font_count = 10usize;
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let r_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let mut fonts = Dictionary::new();
        for i in 0..font_count {
            let mut font = Dictionary::new();
            font.set("Type", Object::Name(b"Font".to_vec()));
            font.set("Subtype", Object::Name(b"Type3".to_vec()));
            font.set("CharProcs", Object::Dictionary(Dictionary::new()));
            font.set("Resources", Object::Reference(r_id));
            fonts.set(format!("F{i}"), Object::Dictionary(font));
        }
        if let Ok(Object::Dictionary(r)) = doc.get_object_mut(r_id) {
            r.set("Font", Object::Dictionary(fonts));
        }
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(root_id));
        page.set("MediaBox", mediabox(612, 792));
        let page_id = doc.add_object(Object::Dictionary(page));
        let page_res = resolve_dict(&doc, &Object::Reference(r_id)).expect("R resources dict");
        assert!(
            !any_reachable_xobjects(&doc, page_id, &page_res),
            "N6: R holds no /XObject anywhere; inline fonts keyed by their \
             /Resources id must terminate with false, not exhaust the step budget"
        );
    }

    /// An `n9_form_pdf` whose /DR /Helv font reaches one 2 MiB stream
    /// through a 4-deep chain of nested dictionary objects (each
    /// nesting level copies the subtree key again pre-fix).
    fn n0410b_form_pdf_large_font(tag: &str) -> PathBuf {
        let src = n9_form_pdf_with_dr_font(tag, "Helvetica");
        let mut doc = Document::load(&src).expect("load large-font DR variant");
        let helv_id = loaded_dr_helv_ref(&doc);
        // Deterministic pseudo-random bytes (incompressible, so the
        // coded stream really is ~2 MiB however the writer stores it).
        let mut content = vec![0u8; 2 * 1024 * 1024];
        let mut state: u32 = 0x1234_5678;
        for byte in &mut content {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *byte = (state >> 24) as u8;
        }
        let stream_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            Dictionary::new(),
            content,
        )));
        let mut prev = stream_id;
        for i in 0..4 {
            let mut node = Dictionary::new();
            node.set(format!("L{i}"), Object::Reference(prev));
            prev = doc.add_object(Object::Dictionary(node));
        }
        doc.get_dictionary_mut(helv_id)
            .expect("Helv dict")
            .set("L0", Object::Reference(prev));
        save(&mut doc, &src).expect("save large-font DR variant");
        src
    }

    #[test]
    fn n0410b_merge_dr_large_shared_font_dedups_all_inputs() {
        // N8 (regression): 14 inputs share an identical /DR font
        // carrying a 2 MiB stream nested 4 deep. Pre-fix each
        // comparison copies the stream key once per nesting level
        // (~24 MiB charged against the 256 MiB whole-merge cap) and
        // keys > 1 MiB are never memoised, so dedup exhausts the
        // shared budget around the 11th input and later copies are
        // kept as Helv_2, Helv_3, ... Post-fix stream bytes are
        // charged/keyed once per distinct object: one entry total.
        let mut inputs = Vec::new();
        for i in 0..14 {
            inputs.push(n0410b_form_pdf_large_font(&format!("n0410b-n8-{i}")));
        }
        let out = temp_path("n0410b-n8-out");
        merge(&inputs, &out, false).expect("N8: merge inputs sharing a large font");
        let fonts = merged_dr_fonts(&out);
        assert_eq!(
            fonts,
            vec![("Helv".to_string(), "Helvetica".to_string())],
            "N8: identical large fonts must dedup to ONE entry across all inputs, got {fonts:?}"
        );
        for p in &inputs {
            let _ = std::fs::remove_file(p);
        }
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n0410b_canonical_cycle_marker_names_ancestor_distance() {
        // N12: `<cycle>` did not say WHICH ancestor a back-reference
        // returns to. X1 = {a: Y1}, Y1 = {b: X1} (back-ref distance
        // 2) vs X2 = {a: Y2}, Y2 = {b: Y2} (distance 1) shared one
        // key pre-fix and would dedup-drop an entry. With the
        // ancestor distance in the marker they differ, while a
        // shape-identical clone still compares equal.
        let mut doc = Document::with_version("1.7");
        let dict_of = |pairs: Vec<(&str, Object)>| {
            let mut d = Dictionary::new();
            for (k, v) in pairs {
                d.set(k, v);
            }
            Object::Dictionary(d)
        };
        let mk_pair = |doc: &mut Document, self_loop: bool| -> (ObjectId, ObjectId) {
            let x_id = doc.add_object(Object::Dictionary(Dictionary::new()));
            let y_id = doc.add_object(Object::Dictionary(Dictionary::new()));
            let back = if self_loop { y_id } else { x_id };
            *doc.get_object_mut(y_id).expect("y placeholder") =
                dict_of(vec![("b", Object::Reference(back))]);
            *doc.get_object_mut(x_id).expect("x placeholder") =
                dict_of(vec![("a", Object::Reference(y_id))]);
            (x_id, y_id)
        };
        let (x1, _y1) = mk_pair(&mut doc, false);
        let (x2, _y2) = mk_pair(&mut doc, true);
        let (x1_again, _y1_again) = mk_pair(&mut doc, false);
        assert!(
            !canonical_objects_equal(&doc, &Object::Reference(x1), &Object::Reference(x2)),
            "N12: cycle-to-grandparent and cycle-to-self shapes must NOT compare equal"
        );
        assert!(
            canonical_objects_equal(&doc, &Object::Reference(x1), &Object::Reference(x1_again)),
            "N12: shape-identical cyclic objects must still compare equal"
        );
    }

    // ---- 0.4.11 fix B repro tests (opus-review-0410 §5 N4/N9/N10/N11) ----

    #[test]
    fn n0411_split_forms_sharing_one_resources_object_share_arc_context() {
        // N4: 30 DISTINCT small form streams each carry their own
        // `/Resources R` reference to ONE shared resources object.
        // Pre-fix every form's child context deep-copies R into a
        // fresh Arc (held in `contexts` until the page finishes), so
        // no two form contexts share the dictionary allocation.
        // Post-fix the walk caches `Arc<Dictionary>` by resources
        // object id: every form context must ptr_eq the same Arc.
        let form_count = 30usize;
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let scan = scan_image_stream(&mut doc, b"SHAREDSCAN-N4ARC");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N4ARC");
        let mut r = Dictionary::new();
        let mut r_xobjects = Dictionary::new();
        r_xobjects.set("Img", Object::Reference(scan));
        r.set("XObject", Object::Dictionary(r_xobjects));
        for i in 0..40 {
            r.set(format!("Filler{i}"), Object::Integer(i as i64));
        }
        let r_id = doc.add_object(Object::Dictionary(r));
        let mut page_xobjects = Dictionary::new();
        let mut content: Vec<u8> = Vec::new();
        for i in 0..form_count {
            let mut form_dict = Dictionary::new();
            form_dict.set("Type", Object::Name(b"XObject".to_vec()));
            form_dict.set("Subtype", Object::Name(b"Form".to_vec()));
            form_dict.set("BBox", mediabox(100, 100));
            form_dict.set("Resources", Object::Reference(r_id));
            let form_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                form_dict,
                b"q /Img Do Q\n".to_vec(),
            )));
            page_xobjects.set(format!("F{i}"), Object::Reference(form_id));
            content.extend_from_slice(format!("/F{i} Do\n").as_bytes());
        }
        page_xobjects.set("RemovedImg", Object::Reference(removed_scan));
        let mut page_res = Dictionary::new();
        page_res.set("XObject", Object::Dictionary(page_xobjects));
        let content_id = add_stream_object(&mut doc, Dictionary::new(), content);
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(root_id));
        page.set("MediaBox", mediabox(612, 792));
        page.set("Contents", Object::Reference(content_id));
        page.set("Resources", Object::Dictionary(page_res.clone()));
        let page_id = doc.add_object(Object::Dictionary(page));
        let path = temp_path("n0411-n4arc-src");
        let used = used_xobject_names(&mut doc, page_id, &path, &page_res)
            .expect("N4: used-names walk over shared-resources forms");
        assert_eq!(
            used.page_names.len(),
            form_count,
            "N4: fixture sanity — page must draw every form once, drew {:?}",
            used.page_names
        );
        let form_arcs: Vec<&std::sync::Arc<Dictionary>> = used
            .contexts
            .values()
            .filter(|ctx| matches!(ctx.id, ResourceContextId::Stream(_)))
            .map(|ctx| &ctx.dict)
            .collect();
        assert_eq!(
            form_arcs.len(),
            form_count,
            "N4: fixture sanity — one Stream context per form stream"
        );
        let first = form_arcs[0];
        assert!(
            form_arcs.iter().all(|a| std::sync::Arc::ptr_eq(a, first)),
            "N4: all form contexts sharing one /Resources object must share \
             the SAME Arc<Dictionary> (cache by resources object id), not \
             one deep copy per stream"
        );
    }

    #[test]
    fn n0411_any_reachable_direct_font_resources_cycle_is_false() {
        // N4 pre-scan sibling: resources object R holds an INDIRECT
        // /Font dict F; F holds one inline Type-3 font whose DIRECT
        // /Resources D names F again (`D = {/Font F}`). Popping D
        // resolves the same inline font and re-pushes D forever —
        // pre-fix the scan burns its 10,000-step cap and answers
        // true (walk anyway). Keying direct resources by their
        // canonical key dedups the re-push: correct answer FALSE
        // (no reachable /XObject anywhere).
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let r_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let f_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let mut direct_res = Dictionary::new();
        direct_res.set("Font", Object::Reference(f_id));
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type3".to_vec()));
        font.set("CharProcs", Object::Dictionary(Dictionary::new()));
        font.set("Resources", Object::Dictionary(direct_res));
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Dictionary(font));
        if let Ok(Object::Dictionary(f)) = doc.get_object_mut(f_id) {
            *f = fonts;
        }
        if let Ok(Object::Dictionary(r)) = doc.get_object_mut(r_id) {
            r.set("Font", Object::Reference(f_id));
        }
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(root_id));
        page.set("MediaBox", mediabox(612, 792));
        let page_id = doc.add_object(Object::Dictionary(page));
        let page_res = resolve_dict(&doc, &Object::Reference(r_id)).expect("R resources dict");
        assert!(
            !any_reachable_xobjects(&doc, page_id, &page_res),
            "N4: direct inline-font /Resources cycling back through the \
             indirect /Font dict must dedup and answer false, not burn \
             the step cap answering true"
        );
    }

    #[test]
    fn n0411_canonical_memo_hit_copies_charge_shared_budget() {
        // N9: 40 direct key() computations of a dictionary that
        // references ONE shared object S whose canonical key is
        // ~256 KiB. The first computes S's key; the rest are inner
        // memo hits that CLONE the 256 KiB key per call. Each such
        // clone charges its length to the shared budget BEFORE the
        // copy (0.4.12 N9), so the budget refuses instead of copying
        // unboundedly. Pinning goes through equal() (restored in
        // 0.4.13): the operands are DIRECT dictionaries, which the
        // verified-pair memo (keyed on reference pairs) ignores, so
        // equal() reaches the keying / memo-hit path on every call
        // — the 0.4.12 key() weakening was unnecessary.
        const KEY_BYTES: usize = 256 * 1024;
        let mut doc = Document::with_version("1.7");
        let s_id = doc.add_object(Object::string_literal(vec![7u8; KEY_BYTES]));
        let probe = |doc: &Document| {
            let mut d = Dictionary::new();
            d.set("Shared", Object::Reference(s_id));
            let _ = doc;
            Object::Dictionary(d)
        };
        let a = probe(&doc);
        let b = probe(&doc);
        let mut keyer = CanonicalKeyer::new(&doc);
        let before = keyer.shared_bytes_left;
        for _ in 0..40 {
            assert!(
                keyer.equal(&a, &b),
                "N9: identical probes must compare equal"
            );
        }
        let dropped = before - keyer.shared_bytes_left;
        assert!(
            dropped >= 8 * 1024 * 1024,
            "N9: 40 memo-hit key copies of ~{KEY_BYTES} bytes \
             must charge the shared byte budget (dropped only {dropped})"
        );
    }

    #[test]
    fn n0411_dr_stream_bytes_different_never_compare_equal() {
        // N10: two /DR font dicts whose embedded streams have equal
        // length but different bytes (including the base-31 pair
        // Aa/BB, whose polynomial rolling hash collides) must never
        // compare equal and merge-drop one another; identical bytes
        // still compare equal (non-vacuous fixture).
        let mut doc = Document::with_version("1.7");
        let mk_font = |doc: &mut Document, content: &[u8]| -> ObjectId {
            let stream_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                Dictionary::new(),
                content.to_vec(),
            )));
            let mut font = Dictionary::new();
            font.set("FontFile", Object::Reference(stream_id));
            doc.add_object(Object::Dictionary(font))
        };
        let cases: Vec<(Vec<u8>, Vec<u8>)> = vec![
            (b"Aa".to_vec(), b"BB".to_vec()),
            (b"AaAaAaAa".to_vec(), b"BBBBBBBB".to_vec()),
            (vec![b'A'; 4096], vec![b'B'; 4096]),
        ];
        for (ca, cb) in &cases {
            let fa = mk_font(&mut doc, ca);
            let fb = mk_font(&mut doc, cb);
            assert!(
                !canonical_objects_equal(&doc, &Object::Reference(fa), &Object::Reference(fb)),
                "N10: equal-length streams with different bytes must NOT compare equal"
            );
        }
        let same = vec![b'Z'; 4096];
        let f1 = mk_font(&mut doc, &same);
        let f2 = mk_font(&mut doc, &same);
        assert!(
            canonical_objects_equal(&doc, &Object::Reference(f1), &Object::Reference(f2)),
            "N10: identical stream bytes must still compare equal"
        );
    }

    #[test]
    fn n0411_verify_pair_compares_stream_bytes_raw() {
        // N10 mechanism pin: the pairwise re-verification behind
        // `equal()` compares stream CONTENTS byte for byte, so it
        // answers false for equal-length different bytes (Aa/BB)
        // regardless of what any digest says, and true only for
        // byte-identical streams under equal dictionaries. A joint
        // FNV+rolling collision fixture would need a ~2^32 birthday
        // search, so the raw-compare seam is pinned directly here.
        let doc = Document::with_version("1.7");
        let stream = |content: &[u8]| {
            Object::Stream(lopdf::Stream::new(Dictionary::new(), content.to_vec()))
        };
        let mut keyer = CanonicalKeyer::new(&doc);
        assert!(
            !keyer.verify_equal_objects(&stream(b"Aa"), &stream(b"BB")),
            "N10: Aa vs BB stream bytes must verify unequal"
        );
        assert!(
            !keyer.verify_equal_objects(&stream(&[b'A'; 8192]), &stream(&[b'B'; 8192])),
            "N10: equal-length different stream bytes must verify unequal"
        );
        assert!(
            keyer.verify_equal_objects(&stream(b"Aa"), &stream(b"Aa")),
            "N10: byte-identical streams must verify equal"
        );
        let mut dict_a = Dictionary::new();
        dict_a.set("Type", Object::Name(b"FontFile".to_vec()));
        let with_dict =
            |content: &[u8]| Object::Stream(lopdf::Stream::new(dict_a.clone(), content.to_vec()));
        assert!(
            keyer.verify_equal_objects(&with_dict(b"ZZ"), &with_dict(b"ZZ")),
            "N10: identical streams under identical dicts must verify equal"
        );
        assert!(
            !keyer.verify_equal_objects(&with_dict(b"ZZ"), &stream(b"ZZ")),
            "N10: streams under different dicts must verify unequal"
        );
    }

    #[test]
    fn n0411_split_type3_indirect_font_dict_removed_scan_pruned() {
        // N11: the 0.4.10 N1 fixture (`..._separate_rid_...`) but the
        // page resources' /Font entry is an INDIRECT dictionary
        // object F holding the inline Type-3 fonts. The repoint
        // walk followed only direct objects, so the fonts inside F
        // kept pointing at the unpruned shared resources R and the
        // removed page's scan stayed reachable in the output.
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let scan1 = scan_image_stream(&mut doc, b"SCAN1-N11IND");
        let scan2 = scan_image_stream(&mut doc, b"SCAN2-N11IND");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N11IND");
        let page_res_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let font_res_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let font_dict_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let proc_a = doc.add_object(Object::Stream(lopdf::Stream::new(
            Dictionary::new(),
            b"q /Scan1 Do Q\n".to_vec(),
        )));
        let proc_b = doc.add_object(Object::Stream(lopdf::Stream::new(
            Dictionary::new(),
            b"q /Scan2 Do Q\n".to_vec(),
        )));
        let make_font = |name: &str, proc_id: ObjectId| {
            let mut charprocs = Dictionary::new();
            charprocs.set("A", Object::Reference(proc_id));
            let mut font = Dictionary::new();
            font.set("Type", Object::Name(b"Font".to_vec()));
            font.set("Subtype", Object::Name(b"Type3".to_vec()));
            font.set("Name", Object::Name(name.as_bytes().to_vec()));
            font.set("FontBBox", mediabox(10, 10));
            font.set(
                "FontMatrix",
                Object::Array(vec![
                    Object::Real(0.001),
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Real(0.001),
                    Object::Integer(0),
                    Object::Integer(0),
                ]),
            );
            font.set("CharProcs", Object::Dictionary(charprocs));
            font.set("Encoding", Object::Dictionary(Dictionary::new()));
            font.set("FirstChar", Object::Integer(65));
            font.set("LastChar", Object::Integer(65));
            font.set("Widths", Object::Array(vec![Object::Integer(1000)]));
            font.set("Resources", Object::Reference(font_res_id));
            Object::Dictionary(font)
        };
        if let Ok(Object::Dictionary(f)) = doc.get_object_mut(font_dict_id) {
            f.set("T1", make_font("T1", proc_a));
            f.set("T2", make_font("T2", proc_b));
        }
        if let Ok(Object::Dictionary(p)) = doc.get_object_mut(page_res_id) {
            p.set("Font", Object::Reference(font_dict_id));
        }
        let mut xobjects = Dictionary::new();
        xobjects.set("Scan1", Object::Reference(scan1));
        xobjects.set("Scan2", Object::Reference(scan2));
        xobjects.set("RemovedImg", Object::Reference(removed_scan));
        if let Ok(Object::Dictionary(r)) = doc.get_object_mut(font_res_id) {
            r.set("XObject", Object::Dictionary(xobjects));
        }
        let make_page = |doc: &mut Document, content: &[u8]| -> ObjectId {
            let content_id = add_stream_object(doc, Dictionary::new(), content.to_vec());
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", Object::Reference(content_id));
            page.set("Resources", Object::Reference(page_res_id));
            doc.add_object(Object::Dictionary(page))
        };
        let p1 = make_page(&mut doc, b"BT /T1 24 Tf 72 700 Td (A) Tj ET\n");
        let p2 = make_page(&mut doc, b"BT /T2 24 Tf 72 700 Td (A) Tj ET\n");
        let p3 = make_page(&mut doc, b"BT /T1 24 Tf 72 700 Td (A) Tj ET\n");
        let src = finish_doc(&mut doc, root_id, &[p1, p2, p3], &[], "n0411-n11ind-src");
        let src_doc = Document::load(&src).expect("reload source");
        assert!(
            graph_contains_marker(&src_doc, b"REMOVEDSCAN-N11IND"),
            "N11: fixture source must carry the removed scan before split"
        );
        let out = temp_path("n0411-n11ind-out");
        let report = split(&src, "1-2", &out, None)
            .expect("N11: two-kept-page split with indirect /Font must succeed");
        assert_eq!(report.page_count, 2);
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"SCAN1-N11IND")
                && graph_contains_marker(&out_doc, b"SCAN2-N11IND"),
            "N11: both kept scans must survive the split"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N11IND"),
            "N11: removed page's scan must be pruned even when the inline \
             Type-3 fonts live in an INDIRECT /Font dictionary"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n0411_split_type3_font_inside_form_resources_removed_scan_pruned() {
        // N11 form sibling: the kept page draws a form XObject whose
        // OWN /Resources Rm holds the inline Type-3 font (pointing
        // at shared resources R with Scan1/Scan2/RemovedImg). The
        // glyph proc draws only /Scan1, so R's pruned clone must be
        // what the font resolves after the split — pre-fix the font
        // inside Rm kept pointing at the unpruned R and the removed
        // scan stayed reachable through the form.
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let scan1 = scan_image_stream(&mut doc, b"SCAN1-N11FORM");
        let removed_scan = scan_image_stream(&mut doc, b"REMOVEDSCAN-N11FORM");
        let font_res_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let form_res_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let proc_a = doc.add_object(Object::Stream(lopdf::Stream::new(
            Dictionary::new(),
            b"q /Scan1 Do Q\n".to_vec(),
        )));
        let mut charprocs = Dictionary::new();
        charprocs.set("A", Object::Reference(proc_a));
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type3".to_vec()));
        font.set("FontBBox", mediabox(10, 10));
        font.set(
            "FontMatrix",
            Object::Array(vec![
                Object::Real(0.001),
                Object::Integer(0),
                Object::Integer(0),
                Object::Real(0.001),
                Object::Integer(0),
                Object::Integer(0),
            ]),
        );
        font.set("CharProcs", Object::Dictionary(charprocs));
        font.set("Encoding", Object::Dictionary(Dictionary::new()));
        font.set("FirstChar", Object::Integer(65));
        font.set("LastChar", Object::Integer(65));
        font.set("Widths", Object::Array(vec![Object::Integer(1000)]));
        font.set("Resources", Object::Reference(font_res_id));
        let mut fonts = Dictionary::new();
        fonts.set("T1", Object::Dictionary(font));
        if let Ok(Object::Dictionary(rm)) = doc.get_object_mut(form_res_id) {
            rm.set("Font", Object::Dictionary(fonts));
        }
        let mut xobjects = Dictionary::new();
        xobjects.set("Scan1", Object::Reference(scan1));
        xobjects.set("RemovedImg", Object::Reference(removed_scan));
        if let Ok(Object::Dictionary(r)) = doc.get_object_mut(font_res_id) {
            r.set("XObject", Object::Dictionary(xobjects));
        }
        let mut form_dict = Dictionary::new();
        form_dict.set("Type", Object::Name(b"XObject".to_vec()));
        form_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        form_dict.set("BBox", mediabox(612, 792));
        form_dict.set("Resources", Object::Reference(form_res_id));
        let form_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            form_dict,
            b"BT /T1 24 Tf 72 700 Td (A) Tj ET\n".to_vec(),
        )));
        let make_page = |doc: &mut Document, content: &[u8], page_res: Dictionary| -> ObjectId {
            let content_id = add_stream_object(doc, Dictionary::new(), content.to_vec());
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(root_id));
            page.set("MediaBox", mediabox(612, 792));
            page.set("Contents", Object::Reference(content_id));
            page.set("Resources", Object::Dictionary(page_res));
            doc.add_object(Object::Dictionary(page))
        };
        let mut p1_res = Dictionary::new();
        let mut p1_xobjects = Dictionary::new();
        p1_xobjects.set("Fm", Object::Reference(form_id));
        p1_res.set("XObject", Object::Dictionary(p1_xobjects));
        let p1 = make_page(&mut doc, b"q /Fm Do Q\n", p1_res);
        let mut p2_res = Dictionary::new();
        let mut p2_xobjects = Dictionary::new();
        p2_xobjects.set("RemovedImg", Object::Reference(removed_scan));
        p2_res.set("XObject", Object::Dictionary(p2_xobjects));
        let p2 = make_page(&mut doc, b"q /RemovedImg Do Q\n", p2_res);
        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n0411-n11form-src");
        let out = temp_path("n0411-n11form-out");
        split(&src, "1", &out, None).expect("N11: form-resources split must succeed");
        let out_doc = Document::load(&out).expect("reload split output");
        assert!(
            graph_contains_marker(&out_doc, b"SCAN1-N11FORM"),
            "N11: scan drawn by the form's glyph must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVEDSCAN-N11FORM"),
            "N11: removed scan must be pruned even when the Type-3 font \
             lives in a kept FORM's own /Resources"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    // ---- 0.4.12 fix A repro tests (opus-review-0411 §5 N1-N4, N6-N9, N11) ----

    fn n0412_type3_font(proc_id: ObjectId, resources: Object) -> Dictionary {
        let mut charprocs = Dictionary::new();
        charprocs.set("A", Object::Reference(proc_id));
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type3".to_vec()));
        font.set("FontBBox", mediabox(10, 10));
        font.set(
            "FontMatrix",
            Object::Array(vec![
                Object::Real(0.001),
                Object::Integer(0),
                Object::Integer(0),
                Object::Real(0.001),
                Object::Integer(0),
                Object::Integer(0),
            ]),
        );
        font.set("CharProcs", Object::Dictionary(charprocs));
        font.set("Encoding", Object::Dictionary(Dictionary::new()));
        font.set("FirstChar", Object::Integer(65));
        font.set("LastChar", Object::Integer(65));
        font.set("Widths", Object::Array(vec![Object::Integer(1000)]));
        font.set("Resources", resources);
        font
    }

    fn n0412_glyph_proc(doc: &mut Document, content: &[u8]) -> ObjectId {
        doc.add_object(Object::Stream(lopdf::Stream::new(
            Dictionary::new(),
            content.to_vec(),
        )))
    }

    fn n0412_page(doc: &mut Document, root_id: ObjectId, content: &[u8], res: Object) -> ObjectId {
        let content_id = add_stream_object(doc, Dictionary::new(), content.to_vec());
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(root_id));
        page.set("MediaBox", mediabox(612, 792));
        page.set("Contents", Object::Reference(content_id));
        page.set("Resources", res);
        doc.add_object(Object::Dictionary(page))
    }

    #[test]
    fn n0412_split_keep_all_form_keeps_its_glyph_scans() {
        // N1: page draws glyph from inline Type-3 T1 (/Resources R,
        // Scan1+Scan2+RemovedImg) and form X whose content cannot be
        // strictly parsed (keep-all). X's own inline T2 also uses R
        // and its glyph draws Scan2. Pre-fix the owner sweep repoints
        // T2 at the pruned R clone (Scan1 only) -> Scan2 vanishes.
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let scan1 = scan_image_stream(&mut doc, b"SCAN1-N1KEEP");
        let scan2 = scan_image_stream(&mut doc, b"SCAN2-N1KEEP");
        let removed = scan_image_stream(&mut doc, b"REMOVED-N1KEEP");
        let r_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let proc1 = n0412_glyph_proc(&mut doc, b"q /Scan1 Do Q\n");
        let proc2 = n0412_glyph_proc(&mut doc, b"q /Scan2 Do Q\n");
        let mut xobjects = Dictionary::new();
        xobjects.set("Scan1", Object::Reference(scan1));
        xobjects.set("Scan2", Object::Reference(scan2));
        xobjects.set("RemovedImg", Object::Reference(removed));
        if let Ok(Object::Dictionary(r)) = doc.get_object_mut(r_id) {
            r.set("XObject", Object::Dictionary(xobjects));
        }
        // Form X: unparseable content, own resources holding T2.
        let mut x_fonts = Dictionary::new();
        x_fonts.set(
            "T2",
            Object::Dictionary(n0412_type3_font(proc2, Object::Reference(r_id))),
        );
        let mut x_res = Dictionary::new();
        x_res.set("Font", Object::Dictionary(x_fonts));
        let mut form_dict = Dictionary::new();
        form_dict.set("Type", Object::Name(b"XObject".to_vec()));
        form_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        form_dict.set("BBox", mediabox(612, 792));
        form_dict.set("Resources", Object::Dictionary(x_res));
        let form_x = doc.add_object(Object::Stream(lopdf::Stream::new(
            form_dict,
            b"BT (unclosed-string Tj ET\n".to_vec(),
        )));
        // Page 1 resources: T1 (inline, /Resources R) + form X.
        let mut p1_fonts = Dictionary::new();
        p1_fonts.set(
            "T1",
            Object::Dictionary(n0412_type3_font(proc1, Object::Reference(r_id))),
        );
        let mut p1_xobjects = Dictionary::new();
        p1_xobjects.set("Fm", Object::Reference(form_x));
        let mut p1_res = Dictionary::new();
        p1_res.set("Font", Object::Dictionary(p1_fonts));
        p1_res.set("XObject", Object::Dictionary(p1_xobjects));
        let p1 = n0412_page(
            &mut doc,
            root_id,
            b"BT /T1 24 Tf 72 700 Td (A) Tj ET\nq /Fm Do Q\n",
            Object::Dictionary(p1_res),
        );
        let mut p2_xobjects = Dictionary::new();
        p2_xobjects.set("RemovedImg", Object::Reference(removed));
        let mut p2_res = Dictionary::new();
        p2_res.set("XObject", Object::Dictionary(p2_xobjects));
        let p2 = n0412_page(
            &mut doc,
            root_id,
            b"q /RemovedImg Do Q\n",
            Object::Dictionary(p2_res),
        );
        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n0412-n1-src");
        let src_doc = Document::load(&src).expect("reload source");
        assert!(
            graph_contains_marker(&src_doc, b"SCAN1-N1KEEP")
                && graph_contains_marker(&src_doc, b"SCAN2-N1KEEP"),
            "N1: fixture source must carry both scans"
        );
        let out = temp_path("n0412-n1-out");
        split(&src, "1", &out, None).expect("N1: split must succeed");
        let out_doc = Document::load(&out).expect("reload output");
        assert!(
            graph_contains_marker(&out_doc, b"SCAN1-N1KEEP"),
            "N1: page glyph scan must survive"
        );
        assert!(
            graph_contains_marker(&out_doc, b"SCAN2-N1KEEP"),
            "N1: keep-all form's glyph scan must NOT be stripped by the repoint"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n0412_split_preserves_indirect_properties_and_fontdescriptor() {
        // N2: pruning an inline Type-3 font must not inline
        // /Properties optional-content refs, /FontDescriptor refs or
        // untouched /ExtGState refs.
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let scan1 = scan_image_stream(&mut doc, b"SCAN1-N2REF");
        let removed = scan_image_stream(&mut doc, b"REMOVED-N2REF");
        let r_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let ocg_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let descriptor_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let gs_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let cid_font_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let proc1 = n0412_glyph_proc(&mut doc, b"q /Scan1 Do Q\n");
        if let Ok(Object::Dictionary(d)) = doc.get_object_mut(ocg_id) {
            d.set("Type", Object::Name(b"OCG".to_vec()));
            d.set("Name", Object::string_literal(b"LAYER-N2REF".to_vec()));
        }
        if let Ok(Object::Dictionary(d)) = doc.get_object_mut(descriptor_id) {
            d.set("Type", Object::Name(b"FontDescriptor".to_vec()));
            d.set("FontName", Object::Name(b"FakeCID".to_vec()));
        }
        if let Ok(Object::Dictionary(d)) = doc.get_object_mut(gs_id) {
            d.set("Type", Object::Name(b"ExtGState".to_vec()));
            d.set("CA", Object::Real(0.5));
        }
        if let Ok(Object::Dictionary(d)) = doc.get_object_mut(cid_font_id) {
            d.set("Type", Object::Name(b"Font".to_vec()));
            d.set("Subtype", Object::Name(b"CIDFontType2".to_vec()));
            d.set("FontDescriptor", Object::Reference(descriptor_id));
        }
        let mut xobjects = Dictionary::new();
        xobjects.set("Scan1", Object::Reference(scan1));
        xobjects.set("RemovedImg", Object::Reference(removed));
        if let Ok(Object::Dictionary(r)) = doc.get_object_mut(r_id) {
            r.set("XObject", Object::Dictionary(xobjects));
            let mut fonts = Dictionary::new();
            fonts.set("CID1", Object::Reference(cid_font_id));
            r.set("Font", Object::Dictionary(fonts));
        }
        // Indirect /Font dict F of the page resources.
        let f_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        if let Ok(Object::Dictionary(f)) = doc.get_object_mut(f_id) {
            let mut fonts = Dictionary::new();
            fonts.set(
                "T1",
                Object::Dictionary(n0412_type3_font(proc1, Object::Reference(r_id))),
            );
            f.set("T1x", Object::Integer(17));
            let _ = &fonts;
            f.remove(b"T1x");
            for (k, v) in fonts.iter() {
                f.set(k.clone(), v.clone());
            }
        }
        let page_res_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        if let Ok(Object::Dictionary(p)) = doc.get_object_mut(page_res_id) {
            p.set("Font", Object::Reference(f_id));
            let mut props = Dictionary::new();
            props.set("MC0", Object::Reference(ocg_id));
            p.set("Properties", Object::Dictionary(props));
            let mut gs = Dictionary::new();
            gs.set("GS0", Object::Reference(gs_id));
            p.set("ExtGState", Object::Dictionary(gs));
        }
        let p1 = n0412_page(
            &mut doc,
            root_id,
            b"BT /T1 24 Tf 72 700 Td (A) Tj ET\n",
            Object::Reference(page_res_id),
        );
        let mut p2_res = Dictionary::new();
        let mut p2_x = Dictionary::new();
        p2_x.set("RemovedImg", Object::Reference(removed));
        p2_res.set("XObject", Object::Dictionary(p2_x));
        let p2 = n0412_page(
            &mut doc,
            root_id,
            b"q /RemovedImg Do Q\n",
            Object::Dictionary(p2_res),
        );
        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n0412-n2-src");
        let out = temp_path("n0412-n2-out");
        split(&src, "1", &out, None).expect("N2: split must succeed");
        let out_doc = Document::load(&out).expect("reload output");
        assert!(
            graph_contains_marker(&out_doc, b"SCAN1-N2REF"),
            "N2: kept scan must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVED-N2REF"),
            "N2: removed scan must be pruned"
        );
        let out_res = {
            let pages = out_doc.get_pages();
            let page_id = *pages.get(&1).expect("page 1");
            resolve_dict(
                &out_doc,
                &out_doc
                    .get_dictionary(page_id)
                    .expect("page")
                    .get(b"Resources")
                    .expect("res")
                    .clone(),
            )
            .expect("page resources dict")
        };
        let props =
            resolve_dict(&out_doc, out_res.get(b"Properties").expect("props")).expect("props dict");
        assert!(
            matches!(props.get(b"MC0"), Ok(Object::Reference(_))),
            "N2: /Properties MC0 must stay an indirect reference, got {:?}",
            props.get(b"MC0")
        );
        let gs = resolve_dict(&out_doc, out_res.get(b"ExtGState").expect("gs")).expect("gs dict");
        assert!(
            matches!(gs.get(b"GS0"), Ok(Object::Reference(_))),
            "N2: untouched /ExtGState entry must stay indirect"
        );
        // CID font lives under R's /Font (R is the font resources);
        // follow T1's repointed /Resources to reach it, or the page
        // /Font dict if the CID font is found there instead.
        let fonts = resolve_dict(&out_doc, out_res.get(b"Font").expect("font")).expect("fonts");
        let cid_entry = fonts.get(b"CID1").ok().cloned();
        let cid_dict = match cid_entry {
            Some(entry) => resolve_dict(&out_doc, &entry).expect("cid dict"),
            None => {
                let t1 = resolve_dict(&out_doc, fonts.get(b"T1").expect("T1")).expect("t1");
                let t1_res = resolve_dict(&out_doc, t1.get(b"Resources").expect("t1 res"))
                    .expect("t1 res dict");
                let r_fonts =
                    resolve_dict(&out_doc, t1_res.get(b"Font").expect("r fonts")).expect("r fonts");
                resolve_dict(&out_doc, r_fonts.get(b"CID1").expect("CID1 in R"))
                    .expect("cid dict via R")
            }
        };
        assert!(
            matches!(cid_dict.get(b"FontDescriptor"), Ok(Object::Reference(_))),
            "N2: /FontDescriptor must stay an indirect reference, got {:?}",
            cid_dict.get(b"FontDescriptor")
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n0412_split_large_w_cid_font_before_type3_still_repoints() {
        // N3: a CID font with a direct /W array of 10,000 numbers
        // listed BEFORE the inline Type-3 font must not spend the
        // repoint budget (scalars are not charged; /W is never walked).
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let scan1 = scan_image_stream(&mut doc, b"SCAN1-N3W");
        let removed = scan_image_stream(&mut doc, b"REMOVED-N3W");
        let r_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let proc1 = n0412_glyph_proc(&mut doc, b"q /Scan1 Do Q\n");
        let mut xobjects = Dictionary::new();
        xobjects.set("Scan1", Object::Reference(scan1));
        xobjects.set("RemovedImg", Object::Reference(removed));
        if let Ok(Object::Dictionary(r)) = doc.get_object_mut(r_id) {
            r.set("XObject", Object::Dictionary(xobjects));
        }
        let mut cid = Dictionary::new();
        cid.set("Type", Object::Name(b"Font".to_vec()));
        cid.set("Subtype", Object::Name(b"Type0".to_vec()));
        cid.set(
            "W",
            Object::Array((0..10_000).map(Object::Integer).collect()),
        );
        let mut fonts = Dictionary::new();
        fonts.set("CID1", Object::Dictionary(cid));
        fonts.set(
            "T1",
            Object::Dictionary(n0412_type3_font(proc1, Object::Reference(r_id))),
        );
        let mut p1_res = Dictionary::new();
        p1_res.set("Font", Object::Dictionary(fonts));
        let p1 = n0412_page(
            &mut doc,
            root_id,
            b"BT /T1 24 Tf 72 700 Td (A) Tj ET\n",
            Object::Dictionary(p1_res),
        );
        let mut p2_res = Dictionary::new();
        let mut p2_x = Dictionary::new();
        p2_x.set("RemovedImg", Object::Reference(removed));
        p2_res.set("XObject", Object::Dictionary(p2_x));
        let p2 = n0412_page(
            &mut doc,
            root_id,
            b"q /RemovedImg Do Q\n",
            Object::Dictionary(p2_res),
        );
        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n0412-n3-src");
        let out = temp_path("n0412-n3-out");
        split(&src, "1", &out, None).expect("N3: split must succeed");
        let out_doc = Document::load(&out).expect("reload output");
        assert!(
            graph_contains_marker(&out_doc, b"SCAN1-N3W"),
            "N3: kept scan must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVED-N3W"),
            "N3: removed scan must be pruned despite the large /W font before T1"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n0412_split_form_sharing_font_resources_prunes_deterministically() {
        // 0.4.13 (§6): loop the fixture — pre-fix the bug depended on
        // HashMap iteration order, so a single run passes a revert
        // about half the time; eight runs make both orders certain.
        for _attempt in 0..8 {
            // N7: form X has /Resources R; R itself holds inline T1
            // (/Resources R, glyph draws Scan1) and Scan2 is drawn by X
            // directly. RemovedImg unused by kept page contexts.
            let mut doc = Document::with_version("1.7");
            let root_id = pages_root(&mut doc);
            let scan1 = scan_image_stream(&mut doc, b"SCAN1-N7SHR");
            let scan2 = scan_image_stream(&mut doc, b"SCAN2-N7SHR");
            let removed = scan_image_stream(&mut doc, b"REMOVED-N7SHR");
            let r_id = doc.add_object(Object::Dictionary(Dictionary::new()));
            let proc1 = n0412_glyph_proc(&mut doc, b"q /Scan1 Do Q\n");
            if let Ok(Object::Dictionary(r)) = doc.get_object_mut(r_id) {
                let mut fonts = Dictionary::new();
                fonts.set(
                    "T1",
                    Object::Dictionary(n0412_type3_font(proc1, Object::Reference(r_id))),
                );
                r.set("Font", Object::Dictionary(fonts));
                let mut xobjects = Dictionary::new();
                xobjects.set("Scan1", Object::Reference(scan1));
                xobjects.set("Scan2", Object::Reference(scan2));
                xobjects.set("RemovedImg", Object::Reference(removed));
                r.set("XObject", Object::Dictionary(xobjects));
            }
            let mut form_dict = Dictionary::new();
            form_dict.set("Type", Object::Name(b"XObject".to_vec()));
            form_dict.set("Subtype", Object::Name(b"Form".to_vec()));
            form_dict.set("BBox", mediabox(612, 792));
            form_dict.set("Resources", Object::Reference(r_id));
            let form_x = doc.add_object(Object::Stream(lopdf::Stream::new(
                form_dict,
                b"BT /T1 24 Tf 72 700 Td (A) Tj ET\nq /Scan2 Do Q\n".to_vec(),
            )));
            let mut p1_x = Dictionary::new();
            p1_x.set("Fm", Object::Reference(form_x));
            let mut p1_res = Dictionary::new();
            p1_res.set("XObject", Object::Dictionary(p1_x));
            let p1 = n0412_page(
                &mut doc,
                root_id,
                b"q /Fm Do Q\n",
                Object::Dictionary(p1_res),
            );
            let mut p2_res = Dictionary::new();
            let mut p2_x = Dictionary::new();
            p2_x.set("RemovedImg", Object::Reference(removed));
            p2_res.set("XObject", Object::Dictionary(p2_x));
            let p2 = n0412_page(
                &mut doc,
                root_id,
                b"q /RemovedImg Do Q\n",
                Object::Dictionary(p2_res),
            );
            let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n0412-n7-src");
            let out = temp_path("n0412-n7-out");
            split(&src, "1", &out, None).expect("N7: split must succeed");
            let out_doc = Document::load(&out).expect("reload output");
            assert!(
                graph_contains_marker(&out_doc, b"SCAN1-N7SHR"),
                "N7: glyph scan must survive (form X shares the font /Resources)"
            );
            assert!(
                graph_contains_marker(&out_doc, b"SCAN2-N7SHR"),
                "N7: form-drawn scan must survive"
            );
            assert!(
                !graph_contains_marker(&out_doc, b"REMOVED-N7SHR"),
                "N7: removed scan must be pruned regardless of context processing order"
            );
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&out);
        }
    }

    #[test]
    fn n0412_split_pruned_clones_cached_one_per_shared_resources() {
        // N6: 60 forms share one indirect /Resources R with one
        // unused image. Pruning must install ONE pruned clone object
        // shared by every form, not one copy per form.
        let form_count = 60usize;
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let scan = scan_image_stream(&mut doc, b"SHARED-N6CACHE");
        let removed = scan_image_stream(&mut doc, b"REMOVED-N6CACHE");
        let mut r = Dictionary::new();
        let mut r_x = Dictionary::new();
        r_x.set("Img", Object::Reference(scan));
        r_x.set("RemovedImg", Object::Reference(removed));
        r.set("XObject", Object::Dictionary(r_x));
        for i in 0..100 {
            r.set(format!("Filler{i}"), Object::Integer(i as i64));
        }
        let r_id = doc.add_object(Object::Dictionary(r));
        let mut page_x = Dictionary::new();
        let mut content: Vec<u8> = Vec::new();
        let mut form_ids = Vec::new();
        for i in 0..form_count {
            let mut form_dict = Dictionary::new();
            form_dict.set("Type", Object::Name(b"XObject".to_vec()));
            form_dict.set("Subtype", Object::Name(b"Form".to_vec()));
            form_dict.set("BBox", mediabox(100, 100));
            form_dict.set("Resources", Object::Reference(r_id));
            let form_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                form_dict,
                b"q /Img Do Q\n".to_vec(),
            )));
            form_ids.push(form_id);
            page_x.set(format!("F{i}"), Object::Reference(form_id));
            content.extend_from_slice(format!("/F{i} Do\n").as_bytes());
        }
        let mut page_res = Dictionary::new();
        page_res.set("XObject", Object::Dictionary(page_x));
        let page_id = n0412_page(&mut doc, root_id, &content, Object::Dictionary(page_res));
        let path = temp_path("n0412-n6-src");
        prune_unused_page_xobjects(&mut doc, page_id, &path).expect("N6: prune call");
        let resources_refs: HashSet<ObjectId> = form_ids
            .iter()
            .filter_map(|fid| {
                if let Ok(Object::Stream(s)) = doc.get_object(*fid) {
                    if let Ok(Object::Reference(id)) = s.dict.get(b"Resources") {
                        return Some(*id);
                    }
                }
                None
            })
            .collect();
        assert_eq!(
            resources_refs.len(),
            1,
            "N6: all {form_count} forms sharing /Resources R with identical used names \
             must share ONE pruned clone object, found {} distinct: {resources_refs:?}",
            resources_refs.len()
        );
        assert!(
            !resources_refs.contains(&r_id),
            "N6: shared clone must be a new pruned object, not the original R"
        );
        let clone_id = *resources_refs.iter().next().expect("one clone");
        let clone = resolve_dict(&doc, &Object::Reference(clone_id)).expect("clone dict");
        let clone_x = resolve_dict(&doc, clone.get(b"XObject").expect("clone xobject"))
            .expect("clone xobject dict");
        assert!(
            clone_x.get(b"Img").is_ok() && clone_x.get(b"RemovedImg").is_err(),
            "N6: clone must keep the drawn image and drop the unused one"
        );
    }

    #[test]
    fn n0412_repoint_budget_exhaustion_is_typed_error() {
        // N3: forcing the repoint budget to zero must fail the split
        // with the typed budget error, not silently leak.
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let scan1 = scan_image_stream(&mut doc, b"SCAN1-N3EXH");
        let removed = scan_image_stream(&mut doc, b"REMOVED-N3EXH");
        let r_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let proc1 = n0412_glyph_proc(&mut doc, b"q /Scan1 Do Q\n");
        let mut xobjects = Dictionary::new();
        xobjects.set("Scan1", Object::Reference(scan1));
        xobjects.set("RemovedImg", Object::Reference(removed));
        if let Ok(Object::Dictionary(r)) = doc.get_object_mut(r_id) {
            r.set("XObject", Object::Dictionary(xobjects));
        }
        let mut fonts = Dictionary::new();
        fonts.set(
            "T1",
            Object::Dictionary(n0412_type3_font(proc1, Object::Reference(r_id))),
        );
        let mut p1_res = Dictionary::new();
        p1_res.set("Font", Object::Dictionary(fonts));
        let p1 = n0412_page(
            &mut doc,
            root_id,
            b"BT /T1 24 Tf 72 700 Td (A) Tj ET\n",
            Object::Dictionary(p1_res),
        );
        let mut p2_res = Dictionary::new();
        let mut p2_x = Dictionary::new();
        p2_x.set("RemovedImg", Object::Reference(removed));
        p2_res.set("XObject", Object::Dictionary(p2_x));
        let p2 = n0412_page(
            &mut doc,
            root_id,
            b"q /RemovedImg Do Q\n",
            Object::Dictionary(p2_res),
        );
        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n0412-n3exh-src");
        let out = temp_path("n0412-n3exh-out");
        set_repoint_budget_override(Some(0));
        let result = split(&src, "1", &out, None);
        set_repoint_budget_override(None);
        assert!(
            matches!(
                result,
                Err(EditError::ContentExpansionTooLarge {
                    limit: MAX_REPOINT_NODES
                })
            ),
            "N3: exhausted repoint budget must be a typed error, got {result:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n0412_dr_equal_repeated_pair_does_not_recharge_budget() {
        // N8: 600 equal() calls on the same reference pair with a
        // 512 KiB stream each. Pre-fix every call re-verifies and
        // re-charges the stream bytes (~600 x 512 KiB > 256 MiB
        // budget) until equal() answers false. Post-fix the verified
        // pair is remembered for the whole merge.
        let mut doc = Document::with_version("1.7");
        let mk_font = |doc: &mut Document| -> ObjectId {
            let stream_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                Dictionary::new(),
                vec![7u8; 512 * 1024],
            )));
            let mut font = Dictionary::new();
            font.set("FontFile", Object::Reference(stream_id));
            doc.add_object(Object::Dictionary(font))
        };
        let fa = mk_font(&mut doc);
        let fb = mk_font(&mut doc);
        let mut keyer = CanonicalKeyer::new(&doc);
        let before = keyer.shared_bytes_left;
        for i in 0..600 {
            assert!(
                keyer.equal(&Object::Reference(fa), &Object::Reference(fb)),
                "N8: identical pair must compare equal on every call (call {i})"
            );
        }
        let dropped = before - keyer.shared_bytes_left;
        assert!(
            dropped < 16 * 1024 * 1024,
            "N8: repeated verified pairs must not re-charge stream bytes (dropped {dropped})"
        );
    }

    #[test]
    fn n0412_merge_dr_dedups_large_font_across_many_inputs() {
        // N8 merge-level: 400 inputs each contributing the same
        // 512 KiB font with a DISTINCT object id pair (the real
        // merge shape — opus-review-0412 §6: cycling three ids
        // never exercised the fresh-id path). All must dedup to
        // the single base entry — no `_2` duplicates. Hashing the
        // distinct streams costs 400 x 512 KiB < 256 MiB; pre-fix
        // each input ALSO paid a verify charge to the same shared
        // budget (2x), exhausting it after ~256 inputs.
        let mut doc = Document::with_version("1.7");
        let mut font_ids = Vec::new();
        for _ in 0..400 {
            let stream_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                Dictionary::new(),
                vec![9u8; 512 * 1024],
            )));
            let mut font = Dictionary::new();
            font.set("FontFile", Object::Reference(stream_id));
            font_ids.push(doc.add_object(Object::Dictionary(font)));
        }
        let mut entry = Dictionary::new();
        let mut keyer = CanonicalKeyer::new(&doc);
        for font_id in font_ids {
            let mut font_dict = Dictionary::new();
            font_dict.set("F1", Object::Reference(font_id));
            let mut dr = Dictionary::new();
            dr.set("Font", Object::Dictionary(font_dict));
            merge_dr_dict(&doc, &mut entry, &dr, &mut keyer);
        }
        let union = resolve_dict(&doc, entry.get(b"Font").expect("DR /Font")).expect("union");
        let keys: Vec<&Vec<u8>> = union.iter().map(|(k, _)| k).collect();
        assert_eq!(
            keys.len(),
            1,
            "N8: large identical font across 400 inputs must dedup to one entry, keys: {keys:?}"
        );
        assert_eq!(keys[0].as_slice(), b"F1");
    }

    #[test]
    fn n0412_memo_hit_key_clone_charged_before_clone() {
        // N9: prime the memo for S, confirm a memo-hit clone is
        // counted on the success path (non-vacuous), then exhaust
        // the shared budget and assert key() refuses with ZERO
        // further clones.
        const KEY_BYTES: usize = 256 * 1024;
        let mut doc = Document::with_version("1.7");
        let s_id = doc.add_object(Object::string_literal(vec![7u8; KEY_BYTES]));
        let mut keyer = CanonicalKeyer::new(&doc);
        assert!(
            keyer.key(&Object::Reference(s_id)).is_some(),
            "N9: priming key must succeed"
        );
        reset_memo_key_clones();
        assert!(
            keyer.key(&Object::Reference(s_id)).is_some(),
            "N9: memo-hit key must succeed with budget available"
        );
        assert!(
            memo_key_clones() >= 1,
            "N9: success path must clone the memoised key (seam sanity)"
        );
        reset_memo_key_clones();
        keyer.shared_bytes_left = 0;
        assert!(
            keyer.key(&Object::Reference(s_id)).is_none(),
            "N9: exhausted budget must refuse the memo hit"
        );
        assert_eq!(
            memo_key_clones(),
            0,
            "N9: no key bytes may be cloned after the budget is spent"
        );
        // Nested site (opus-review-0412 §6): a DIRECT dictionary
        // referencing the memoised object hits the memo inside
        // `write_key`, not at the `key()` root — pin that charge-
        // before-clone site too (reverting it must fail here).
        let mut direct = Dictionary::new();
        direct.set("Shared", Object::Reference(s_id));
        let direct = Object::Dictionary(direct);
        let mut nested_keyer = CanonicalKeyer::new(&doc);
        assert!(
            nested_keyer.key(&direct).is_some(),
            "N9 nested: warm-up key must succeed (primes the memo)"
        );
        reset_memo_key_clones();
        assert!(
            nested_keyer.key(&direct).is_some(),
            "N9 nested: memo-hit key must succeed with budget available"
        );
        assert!(
            memo_key_clones() >= 1,
            "N9 nested: success path must clone via the nested memo hit"
        );
        reset_memo_key_clones();
        nested_keyer.shared_bytes_left = 0;
        assert!(
            nested_keyer.key(&direct).is_none(),
            "N9 nested: exhausted budget must refuse the nested memo hit"
        );
        assert_eq!(
            memo_key_clones(),
            0,
            "N9 nested: no key bytes may be cloned after the budget is spent"
        );
    }

    #[test]
    fn n0412_equal_refuses_when_verify_forced_to_mismatch() {
        // Pin the `equal()` call site: with keys matching but
        // verification forced to false, equal() must answer false.
        // Deleting `&& self.verify_equal_objects(a, b)` makes this pass.
        let mut doc = Document::with_version("1.7");
        let mk_font = |doc: &mut Document| -> ObjectId {
            let stream_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                Dictionary::new(),
                b"same-bytes".to_vec(),
            )));
            let mut font = Dictionary::new();
            font.set("FontFile", Object::Reference(stream_id));
            doc.add_object(Object::Dictionary(font))
        };
        let fa = mk_font(&mut doc);
        let fb = mk_font(&mut doc);
        let mut keyer = CanonicalKeyer::new(&doc);
        assert!(
            keyer.equal(&Object::Reference(fa), &Object::Reference(fb)),
            "verify pin: identical fonts must compare equal unforced"
        );
        let mut forced_keyer = CanonicalKeyer::new(&doc);
        set_verify_force_mismatch(true);
        let forced = forced_keyer.equal(&Object::Reference(fa), &Object::Reference(fb));
        set_verify_force_mismatch(false);
        assert!(
            !forced,
            "verify pin: equal() must consult verify_equal_objects (call site at equal())"
        );
    }

    #[test]
    fn n0412_any_reachable_large_embedded_font_still_skips_walk() {
        // N11: page's only Type-3 font resources are DIRECT and reach
        // a 20 MiB embedded font stream only through a reference.
        // Pre-fix canonical keying hashes the reachable graph, busts
        // the 16 MiB key cap and answers "walk anyway" (true). The
        // cheap fingerprint must keep the skip (false) and must not
        // walk/hash the embedded stream at all.
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let big_stream = doc.add_object(Object::Stream(lopdf::Stream::new(
            Dictionary::new(),
            vec![3u8; 20 * 1024 * 1024],
        )));
        let mut embedded = Dictionary::new();
        embedded.set("Type", Object::Name(b"Font".to_vec()));
        embedded.set("Subtype", Object::Name(b"Type1".to_vec()));
        embedded.set("FontFile", Object::Reference(big_stream));
        let mut inner_fonts = Dictionary::new();
        inner_fonts.set("Emb", Object::Dictionary(embedded));
        let mut direct_res = Dictionary::new();
        direct_res.set("Font", Object::Dictionary(inner_fonts));
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type3".to_vec()));
        font.set("CharProcs", Object::Dictionary(Dictionary::new()));
        font.set("Resources", Object::Dictionary(direct_res));
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Dictionary(font));
        let mut page_res = Dictionary::new();
        page_res.set("Font", Object::Dictionary(fonts));
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(root_id));
        page.set("MediaBox", mediabox(612, 792));
        let page_id = doc.add_object(Object::Dictionary(page));
        reset_canonical_walk_visits();
        assert!(
            !any_reachable_xobjects(&doc, page_id, &page_res),
            "N11: no reachable /XObject — pre-scan must skip the walk despite the \
             large embedded font behind a reference"
        );
        assert_eq!(
            canonical_walk_visits(),
            0,
            "N11: pre-scan must not canonical-walk (hash) the reachable graph"
        );
    }

    // ---- 0.4.13 fix A red tests (opus-review-0412 §5 N1,N2,N4-N7) ----

    fn n0413_indirect_font_fixture(tag: &str, keep_all: bool) -> PathBuf {
        // Page /Font: inline T1 (`/Resources R`, draws Scan1) and
        // indirect font F (`/Resources R`). With keep_all, F's glyph
        // is ASCIIHexDecode (undecodable -> keep-all context);
        // without, F's glyph draws Scan1+Scan2.
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let scan1 = scan_image_stream(&mut doc, b"SCAN1-N0413N1");
        let scan2 = scan_image_stream(&mut doc, b"SCAN2-N0413N1");
        let removed = scan_image_stream(&mut doc, b"REMOVED-N0413N1");
        let r_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let proc1 = n0412_glyph_proc(&mut doc, b"q /Scan1 Do Q\n");
        let proc2 = if keep_all {
            let plain = b"q /Scan1 Do /Scan2 Do Q\n";
            let mut hex: Vec<u8> = plain
                .iter()
                .flat_map(|b| format!("{b:02x}").into_bytes())
                .collect();
            hex.push(b'>');
            let mut dict = Dictionary::new();
            dict.set("Filter", Object::Name(b"ASCIIHexDecode".to_vec()));
            doc.add_object(Object::Stream(lopdf::Stream::new(dict, hex)))
        } else {
            n0412_glyph_proc(&mut doc, b"q /Scan1 Do /Scan2 Do Q\n")
        };
        if let Ok(Object::Dictionary(r)) = doc.get_object_mut(r_id) {
            let mut xobjects = Dictionary::new();
            xobjects.set("Scan1", Object::Reference(scan1));
            xobjects.set("Scan2", Object::Reference(scan2));
            if keep_all {
                xobjects.set("RemovedImg", Object::Reference(removed));
            }
            r.set("XObject", Object::Dictionary(xobjects));
        }
        let font_f = doc.add_object(Object::Dictionary(n0412_type3_font(
            proc2,
            Object::Reference(r_id),
        )));
        let mut fonts = Dictionary::new();
        fonts.set(
            "T1",
            Object::Dictionary(n0412_type3_font(proc1, Object::Reference(r_id))),
        );
        fonts.set("F", Object::Reference(font_f));
        let mut p1_res = Dictionary::new();
        p1_res.set("Font", Object::Dictionary(fonts));
        let p1 = n0412_page(
            &mut doc,
            root_id,
            b"BT /T1 24 Tf 72 700 Td (A) Tj ET\nBT /F 24 Tf 72 650 Td (A) Tj ET\n",
            Object::Dictionary(p1_res),
        );
        let mut p2_x = Dictionary::new();
        p2_x.set("RemovedImg", Object::Reference(removed));
        let mut p2_res = Dictionary::new();
        p2_res.set("XObject", Object::Dictionary(p2_x));
        let p2 = n0412_page(
            &mut doc,
            root_id,
            b"q /RemovedImg Do Q\n",
            Object::Dictionary(p2_res),
        );
        finish_doc(&mut doc, root_id, &[p1, p2], &[], tag)
    }

    #[test]
    fn n0413_split_indirect_font_sharing_resources_keeps_its_scans() {
        // N1 repro B (no keep-all): font F draws both scans; nothing
        // is pruned for F, but pass 2 rewrites F through T1's map.
        let src = n0413_indirect_font_fixture("n0413-n1b-src", false);
        let out = temp_path("n0413-n1b-out");
        split(&src, "1", &out, None).expect("N1B: split must succeed");
        let out_doc = Document::load(&out).expect("reload output");
        assert!(
            graph_contains_marker(&out_doc, b"SCAN1-N0413N1"),
            "N1B: inline font scan must survive"
        );
        assert!(
            graph_contains_marker(&out_doc, b"SCAN2-N0413N1"),
            "N1B: indirect font's second scan must NOT disappear through \
             the inline font's pruned clone"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n0413_split_keepall_indirect_font_sharing_resources_keeps_scans() {
        // N1 repro A (keep-all glyph): F's context is keep-all, so F
        // must keep pointing at the original R (all scans).
        let src = n0413_indirect_font_fixture("n0413-n1a-src", true);
        let out = temp_path("n0413-n1a-out");
        split(&src, "1", &out, None).expect("N1A: split must succeed");
        let out_doc = Document::load(&out).expect("reload output");
        assert!(
            graph_contains_marker(&out_doc, b"SCAN1-N0413N1"),
            "N1A: inline font scan must survive"
        );
        assert!(
            graph_contains_marker(&out_doc, b"SCAN2-N0413N1"),
            "N1A: keep-all indirect font's scan must NOT be stripped by \
             the repoint through the inline font's pruned clone"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n0413_split_many_forms_sharing_font_resources_within_budget() {
        // N2: one inline Type-3 font needs pruning (target_map
        // non-empty) + 200 forms sharing one /Resources listing 50
        // fonts = 200 x 52 repoint nodes pre-fix > 10,000 budget.
        let form_count = 200usize;
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let scan1 = scan_image_stream(&mut doc, b"SCAN1-N0413N2");
        let removed = scan_image_stream(&mut doc, b"REMOVED-N0413N2");
        let img = scan_image_stream(&mut doc, b"IMG-N0413N2");
        let rmain_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let proc1 = n0412_glyph_proc(&mut doc, b"q /Scan1 Do Q\n");
        if let Ok(Object::Dictionary(r)) = doc.get_object_mut(rmain_id) {
            let mut xobjects = Dictionary::new();
            xobjects.set("Scan1", Object::Reference(scan1));
            xobjects.set("RemovedImg", Object::Reference(removed));
            r.set("XObject", Object::Dictionary(xobjects));
        }
        let mut shared_fonts = Dictionary::new();
        for i in 0..50 {
            let mut dummy = Dictionary::new();
            dummy.set("Type", Object::Name(b"Font".to_vec()));
            dummy.set("Subtype", Object::Name(b"Type1".to_vec()));
            dummy.set("BaseFont", Object::Name(b"Fake".to_vec()));
            shared_fonts.set(format!("D{i}"), Object::Dictionary(dummy));
        }
        let mut shared_res = Dictionary::new();
        shared_res.set("Font", Object::Dictionary(shared_fonts));
        let mut shared_x = Dictionary::new();
        shared_x.set("Img", Object::Reference(img));
        shared_res.set("XObject", Object::Dictionary(shared_x));
        let rshared_id = doc.add_object(Object::Dictionary(shared_res));
        let mut page_x = Dictionary::new();
        let mut content: Vec<u8> = b"BT /Tmain 24 Tf 72 700 Td (A) Tj ET\n".to_vec();
        for i in 0..form_count {
            let mut form_dict = Dictionary::new();
            form_dict.set("Type", Object::Name(b"XObject".to_vec()));
            form_dict.set("Subtype", Object::Name(b"Form".to_vec()));
            form_dict.set("BBox", mediabox(100, 100));
            form_dict.set("Resources", Object::Reference(rshared_id));
            let form_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                form_dict,
                b"q /Img Do Q\n".to_vec(),
            )));
            page_x.set(format!("Fm{i}"), Object::Reference(form_id));
            content.extend_from_slice(format!("/Fm{i} Do\n").as_bytes());
        }
        let mut fonts = Dictionary::new();
        fonts.set(
            "Tmain",
            Object::Dictionary(n0412_type3_font(proc1, Object::Reference(rmain_id))),
        );
        let mut page_res = Dictionary::new();
        page_res.set("Font", Object::Dictionary(fonts));
        page_res.set("XObject", Object::Dictionary(page_x));
        let p1 = n0412_page(&mut doc, root_id, &content, Object::Dictionary(page_res));
        let mut p2_x = Dictionary::new();
        p2_x.set("RemovedImg", Object::Reference(removed));
        let mut p2_res = Dictionary::new();
        p2_res.set("XObject", Object::Dictionary(p2_x));
        let p2 = n0412_page(
            &mut doc,
            root_id,
            b"q /RemovedImg Do Q\n",
            Object::Dictionary(p2_res),
        );
        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n0413-n2-src");
        let out = temp_path("n0413-n2-out");
        reset_repoint_nodes();
        split(&src, "1", &out, None).expect("N2: ordinary shared-resources page must split");
        let nodes = repoint_nodes_used();
        assert!(
            (1..1000).contains(&nodes),
            "N2: shared resources must be walked once per page (nodes {nodes})"
        );
        let out_doc = Document::load(&out).expect("reload output");
        assert!(
            graph_contains_marker(&out_doc, b"SCAN1-N0413N2")
                && graph_contains_marker(&out_doc, b"IMG-N0413N2"),
            "N2: kept scans must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVED-N0413N2"),
            "N2: removed scan must be pruned"
        );
        // Budget exhaustion still errors on a genuinely over-budget pass.
        set_repoint_budget_override(Some(3));
        let exhausted = split(&src, "1", &out, None);
        set_repoint_budget_override(None);
        assert!(
            matches!(
                exhausted,
                Err(EditError::ContentExpansionTooLarge {
                    limit: MAX_REPOINT_NODES
                })
            ),
            "N2: a tiny budget must still be a typed error, got {exhausted:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n0413_split_nested_inline_font_resources_prunes_removed_scan() {
        // N4: T1 (page, inline, /Resources R1) -> T2 (in R1, inline,
        // /Resources R2 {Scan1, RemovedImg}); T1's glyph shows T2
        // text drawing Scan1. R1 itself needs no pruning, so pre-fix
        // pass 2 never enters R1 and RemovedImg leaks through it.
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let scan1 = scan_image_stream(&mut doc, b"SCAN1-N0413N4");
        let removed = scan_image_stream(&mut doc, b"REMOVED-N0413N4");
        let r2_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        if let Ok(Object::Dictionary(r)) = doc.get_object_mut(r2_id) {
            let mut xobjects = Dictionary::new();
            xobjects.set("Scan1", Object::Reference(scan1));
            xobjects.set("RemovedImg", Object::Reference(removed));
            r.set("XObject", Object::Dictionary(xobjects));
        }
        let proc2 = n0412_glyph_proc(&mut doc, b"q /Scan1 Do Q\n");
        let r1_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        if let Ok(Object::Dictionary(r)) = doc.get_object_mut(r1_id) {
            let mut fonts = Dictionary::new();
            fonts.set(
                "T2",
                Object::Dictionary(n0412_type3_font(proc2, Object::Reference(r2_id))),
            );
            r.set("Font", Object::Dictionary(fonts));
        }
        let proc1 = n0412_glyph_proc(&mut doc, b"BT /T2 12 Tf 0 0 Td (A) Tj ET\n");
        let mut fonts = Dictionary::new();
        fonts.set(
            "T1",
            Object::Dictionary(n0412_type3_font(proc1, Object::Reference(r1_id))),
        );
        let mut page_res = Dictionary::new();
        page_res.set("Font", Object::Dictionary(fonts));
        let p1 = n0412_page(
            &mut doc,
            root_id,
            b"BT /T1 24 Tf 72 700 Td (A) Tj ET\n",
            Object::Dictionary(page_res),
        );
        let mut p2_x = Dictionary::new();
        p2_x.set("RemovedImg", Object::Reference(removed));
        let mut p2_res = Dictionary::new();
        p2_res.set("XObject", Object::Dictionary(p2_x));
        let p2 = n0412_page(
            &mut doc,
            root_id,
            b"q /RemovedImg Do Q\n",
            Object::Dictionary(p2_res),
        );
        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n0413-n4-src");
        let src_doc = Document::load(&src).expect("reload source");
        assert!(
            graph_contains_marker(&src_doc, b"REMOVED-N0413N4"),
            "N4: fixture source must carry the removed scan"
        );
        let out = temp_path("n0413-n4-out");
        split(&src, "1", &out, None).expect("N4: split must succeed");
        let out_doc = Document::load(&out).expect("reload output");
        assert!(
            graph_contains_marker(&out_doc, b"SCAN1-N0413N4"),
            "N4: nested glyph scan must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVED-N0413N4"),
            "N4: removed scan reachable only through the nested font's \
             /Resources must be pruned"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n0413_split_direct_inline_font_resources_pruned() {
        // N4 sibling: T2 (in R1) has a DIRECT /Resources holding
        // Scan1+RemovedImg. A direct resources dict is never entered
        // pre-fix, so RemovedImg leaks.
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let scan1 = scan_image_stream(&mut doc, b"SCAN1-N0413N4D");
        let removed = scan_image_stream(&mut doc, b"REMOVED-N0413N4D");
        let proc2 = n0412_glyph_proc(&mut doc, b"q /Scan1 Do Q\n");
        let mut direct_res = Dictionary::new();
        let mut xobjects = Dictionary::new();
        xobjects.set("Scan1", Object::Reference(scan1));
        xobjects.set("RemovedImg", Object::Reference(removed));
        direct_res.set("XObject", Object::Dictionary(xobjects));
        let r1_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        if let Ok(Object::Dictionary(r)) = doc.get_object_mut(r1_id) {
            let mut fonts = Dictionary::new();
            fonts.set(
                "T2",
                Object::Dictionary(n0412_type3_font(proc2, Object::Dictionary(direct_res))),
            );
            r.set("Font", Object::Dictionary(fonts));
        }
        let proc1 = n0412_glyph_proc(&mut doc, b"BT /T2 12 Tf 0 0 Td (A) Tj ET\n");
        let mut fonts = Dictionary::new();
        fonts.set(
            "T1",
            Object::Dictionary(n0412_type3_font(proc1, Object::Reference(r1_id))),
        );
        let mut page_res = Dictionary::new();
        page_res.set("Font", Object::Dictionary(fonts));
        let p1 = n0412_page(
            &mut doc,
            root_id,
            b"BT /T1 24 Tf 72 700 Td (A) Tj ET\n",
            Object::Dictionary(page_res),
        );
        let mut p2_x = Dictionary::new();
        p2_x.set("RemovedImg", Object::Reference(removed));
        let mut p2_res = Dictionary::new();
        p2_res.set("XObject", Object::Dictionary(p2_x));
        let p2 = n0412_page(
            &mut doc,
            root_id,
            b"q /RemovedImg Do Q\n",
            Object::Dictionary(p2_res),
        );
        let src = finish_doc(&mut doc, root_id, &[p1, p2], &[], "n0413-n4d-src");
        let out = temp_path("n0413-n4d-out");
        split(&src, "1", &out, None).expect("N4D: split must succeed");
        let out_doc = Document::load(&out).expect("reload output");
        assert!(
            graph_contains_marker(&out_doc, b"SCAN1-N0413N4D"),
            "N4D: direct-resources glyph scan must survive"
        );
        assert!(
            !graph_contains_marker(&out_doc, b"REMOVED-N0413N4D"),
            "N4D: removed scan in a direct inline-font /Resources must be pruned"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n0413_dr_equal_nested_stream_pair_memoised() {
        // N5 nested: 600 distinct font dicts share ONE candidate
        // stream (ids distinct from the base stream). Pre-fix every
        // verify re-charges the 1 MiB stream compare to the shared
        // budget and equal() starts answering false after ~255.
        let mut doc = Document::with_version("1.7");
        let stream_id = |doc: &mut Document| {
            doc.add_object(Object::Stream(lopdf::Stream::new(
                Dictionary::new(),
                vec![7u8; 1024 * 1024],
            )))
        };
        let sb = stream_id(&mut doc);
        let sc = stream_id(&mut doc);
        let mut font = Dictionary::new();
        font.set("FontFile", Object::Reference(sb));
        let fb = doc.add_object(Object::Dictionary(font));
        let mut candidates = Vec::new();
        for _ in 0..600 {
            let mut f = Dictionary::new();
            f.set("FontFile", Object::Reference(sc));
            candidates.push(doc.add_object(Object::Dictionary(f)));
        }
        let mut keyer = CanonicalKeyer::new(&doc);
        for (i, fid) in candidates.iter().enumerate() {
            assert!(
                keyer.equal(&Object::Reference(fb), &Object::Reference(*fid)),
                "N5: identical nested-stream font must compare equal (call {i})"
            );
        }
    }

    #[test]
    fn n0413_split_forms_sharing_unpruned_resources_share_one_clone() {
        // N6: 200 forms share one UNPRUNED indirect /Resources R
        // (its only XObject is drawn by every form) that contains a
        // font repointing to a pruned clone. Pre-fix pass 2c stores
        // a separate repointed copy of R per form (200 objects).
        let form_count = 200usize;
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let scan1 = scan_image_stream(&mut doc, b"SCAN1-N0413N6");
        let removed = scan_image_stream(&mut doc, b"REMOVED-N0413N6");
        let img = scan_image_stream(&mut doc, b"IMG-N0413N6");
        let rmain_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let proc_main = n0412_glyph_proc(&mut doc, b"q /Scan1 Do Q\n");
        if let Ok(Object::Dictionary(r)) = doc.get_object_mut(rmain_id) {
            let mut xobjects = Dictionary::new();
            xobjects.set("Scan1", Object::Reference(scan1));
            xobjects.set("RemovedImg", Object::Reference(removed));
            r.set("XObject", Object::Dictionary(xobjects));
        }
        let proc_dummy = n0412_glyph_proc(&mut doc, b"q /Img Do Q\n");
        let mut shared_res = Dictionary::new();
        let mut shared_x = Dictionary::new();
        shared_x.set("Img", Object::Reference(img));
        shared_res.set("XObject", Object::Dictionary(shared_x));
        let mut shared_fonts = Dictionary::new();
        shared_fonts.set(
            "Tx",
            Object::Dictionary(n0412_type3_font(proc_dummy, Object::Reference(rmain_id))),
        );
        shared_res.set("Font", Object::Dictionary(shared_fonts));
        let rshared_id = doc.add_object(Object::Dictionary(shared_res));
        let mut page_x = Dictionary::new();
        let mut content: Vec<u8> = b"BT /Tmain 24 Tf 72 700 Td (A) Tj ET\n".to_vec();
        let mut form_ids = Vec::new();
        for i in 0..form_count {
            let mut form_dict = Dictionary::new();
            form_dict.set("Type", Object::Name(b"XObject".to_vec()));
            form_dict.set("Subtype", Object::Name(b"Form".to_vec()));
            form_dict.set("BBox", mediabox(100, 100));
            form_dict.set("Resources", Object::Reference(rshared_id));
            let form_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                form_dict,
                b"q /Img Do Q\n".to_vec(),
            )));
            form_ids.push(form_id);
            page_x.set(format!("Fm{i}"), Object::Reference(form_id));
            content.extend_from_slice(format!("/Fm{i} Do\n").as_bytes());
        }
        let mut fonts = Dictionary::new();
        fonts.set(
            "Tmain",
            Object::Dictionary(n0412_type3_font(proc_main, Object::Reference(rmain_id))),
        );
        let mut page_res = Dictionary::new();
        page_res.set("Font", Object::Dictionary(fonts));
        page_res.set("XObject", Object::Dictionary(page_x));
        let page_id = n0412_page(&mut doc, root_id, &content, Object::Dictionary(page_res));
        let path = temp_path("n0413-n6-src");
        prune_unused_page_xobjects(&mut doc, page_id, &path).expect("N6: prune call");
        let resources_refs: HashSet<ObjectId> = form_ids
            .iter()
            .filter_map(|fid| {
                if let Ok(Object::Stream(s)) = doc.get_object(*fid) {
                    if let Ok(Object::Reference(id)) = s.dict.get(b"Resources") {
                        return Some(*id);
                    }
                }
                None
            })
            .collect();
        assert_eq!(
            resources_refs.len(),
            1,
            "N6: forms sharing one unpruned /Resources with a repointed font \
             must share ONE stored clone, found {} distinct",
            resources_refs.len()
        );
        let clone_id = *resources_refs.iter().next().expect("one clone");
        assert_ne!(clone_id, rshared_id, "N6: clone must be a new object");
        let clone = resolve_dict(&doc, &Object::Reference(clone_id)).expect("clone dict");
        let clone_fonts =
            resolve_dict(&doc, clone.get(b"Font").expect("clone font")).expect("fonts");
        let tx = resolve_dict(&doc, clone_fonts.get(b"Tx").expect("Tx")).expect("tx dict");
        assert!(
            matches!(tx.get(b"Resources"), Ok(Object::Reference(id)) if *id != rmain_id),
            "N6: Tx inside the shared clone must be repointed to the pruned clone"
        );
    }

    #[test]
    fn n0413_shared_xobject_dict_resolved_once_per_walk() {
        // N6 (Arc sharing): 60 forms share one indirect /Resources
        // whose /XObject is an indirect dict. Pre-fix the loop
        // resolves (clones) that dictionary per processed stream;
        // post-fix it resolves once (page direct + shared indirect).
        let form_count = 60usize;
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let img = scan_image_stream(&mut doc, b"IMG-N0413N6X");
        let removed = scan_image_stream(&mut doc, b"REMOVED-N0413N6X");
        let mut xdict = Dictionary::new();
        xdict.set("Img", Object::Reference(img));
        xdict.set("RemovedImg", Object::Reference(removed));
        let xid = doc.add_object(Object::Dictionary(xdict));
        let mut shared_res = Dictionary::new();
        shared_res.set("XObject", Object::Reference(xid));
        let rshared_id = doc.add_object(Object::Dictionary(shared_res));
        let mut page_x = Dictionary::new();
        let mut content: Vec<u8> = Vec::new();
        for i in 0..form_count {
            let mut form_dict = Dictionary::new();
            form_dict.set("Type", Object::Name(b"XObject".to_vec()));
            form_dict.set("Subtype", Object::Name(b"Form".to_vec()));
            form_dict.set("BBox", mediabox(100, 100));
            form_dict.set("Resources", Object::Reference(rshared_id));
            let form_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                form_dict,
                b"q /Img Do Q\n".to_vec(),
            )));
            page_x.set(format!("Fm{i}"), Object::Reference(form_id));
            content.extend_from_slice(format!("/Fm{i} Do\n").as_bytes());
        }
        let mut page_res = Dictionary::new();
        page_res.set("XObject", Object::Dictionary(page_x));
        let page_id = n0412_page(&mut doc, root_id, &content, Object::Dictionary(page_res));
        let path = temp_path("n0413-n6x-src");
        reset_xobject_resolves();
        prune_unused_page_xobjects(&mut doc, page_id, &path).expect("N6X: prune call");
        let resolves = xobject_resolves();
        assert!(
            (1..=2).contains(&resolves),
            "N6X: shared /XObject dict must resolve once per walk (+page), got {resolves}"
        );
    }

    #[test]
    fn n0413_prune_negative_result_cached() {
        // N6: a "nothing to prune" result must be cached — the
        // second identical lookup computes nothing and adds no object.
        let mut doc = Document::with_version("1.7");
        let img = scan_image_stream(&mut doc, b"IMG-N0413N6N");
        let rid = doc.add_object(Object::Dictionary(Dictionary::new()));
        if let Ok(Object::Dictionary(r)) = doc.get_object_mut(rid) {
            let mut xobjects = Dictionary::new();
            xobjects.set("Img", Object::Reference(img));
            r.set("XObject", Object::Dictionary(xobjects));
        }
        let mut cache = HashMap::new();
        let mut owned: HashSet<ObjectId> = HashSet::new();
        let used: HashSet<Vec<u8>> = [b"Img".to_vec()].into_iter().collect();
        let objects_before = doc.objects.len();
        reset_prune_computes();
        assert!(
            get_pruned_clone_id(&mut doc, &mut cache, &mut owned, rid, &used).is_none(),
            "N6N: nothing-to-prune must answer None"
        );
        assert!(
            get_pruned_clone_id(&mut doc, &mut cache, &mut owned, rid, &used).is_none(),
            "N6N: cached negative must answer None"
        );
        assert_eq!(
            prune_computes(),
            1,
            "N6N: the negative prune result must be computed once and cached"
        );
        assert_eq!(doc.objects.len(), objects_before);
    }

    #[test]
    fn n0413_any_reachable_direct_font_large_w_still_skips_walk() {
        // N7: an inline Type-3 font whose DIRECT /Resources holds a
        // font with a direct 5,000-number /W, page with no XObjects.
        // Scalars must not spend the fingerprint node cap.
        let mut doc = Document::with_version("1.7");
        let root_id = pages_root(&mut doc);
        let mut embedded = Dictionary::new();
        embedded.set("Type", Object::Name(b"Font".to_vec()));
        embedded.set("Subtype", Object::Name(b"Type0".to_vec()));
        embedded.set(
            "W",
            Object::Array((0..5_000).map(Object::Integer).collect()),
        );
        let mut inner_fonts = Dictionary::new();
        inner_fonts.set("Emb", Object::Dictionary(embedded));
        let mut direct_res = Dictionary::new();
        direct_res.set("Font", Object::Dictionary(inner_fonts));
        assert!(
            direct_resources_fingerprint(&Object::Dictionary(direct_res.clone())).is_some(),
            "N7: scalar-heavy direct resources must still fingerprint (no node charge)"
        );
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type3".to_vec()));
        font.set("CharProcs", Object::Dictionary(Dictionary::new()));
        font.set("Resources", Object::Dictionary(direct_res));
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Dictionary(font));
        let mut page_res = Dictionary::new();
        page_res.set("Font", Object::Dictionary(fonts));
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(root_id));
        page.set("MediaBox", mediabox(612, 792));
        let page_id = doc.add_object(Object::Dictionary(page));
        reset_canonical_walk_visits();
        assert!(
            !any_reachable_xobjects(&doc, page_id, &page_res),
            "N7: no reachable /XObject — pre-scan must skip the walk"
        );
        assert_eq!(
            canonical_walk_visits(),
            0,
            "N7: pre-scan must not canonical-walk"
        );
    }
}
