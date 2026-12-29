//! Parser & VLM configuration.

use serde::{Deserialize, Serialize};

use crate::vlm::cropper::CanvasSource;

/// Top-level parser configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParserConfig {
    /// XY-cut histogram bin resolution in points.
    pub xy_bin_pt: f32,
    /// Y-cut threshold multiplier over median line height.
    pub xy_tau_y_mult: f32,
    /// X-cut threshold multiplier over median font size.
    pub xy_tau_x_mult: f32,
    /// Vertical overlap ratio required to merge spans into one line.
    pub line_merge_overlap: f32,
    /// Heading threshold multiplier over median body font size.
    pub heading_size_mult: f32,
    /// Triage decision threshold: S(R) >= threshold => VLM fallback.
    pub triage_threshold: f32,
    /// Padding applied to VLM fallback region bboxes (points).
    pub vlm_region_pad_pt: f32,
    /// Stitch tables/paragraphs split across page boundaries.
    pub enable_cross_page_stitching: bool,
    /// Max tokens per RAG chunk; oversized tables split with repeated
    /// headers (counted by `count_tokens`, exact under `accurate-tokens`).
    pub max_chunk_tokens: usize,
    /// VLM client configuration.
    pub vlm: VlmConfig,
}

impl Default for ParserConfig {
    fn default() -> Self {
        Self::build(VlmConfig::default())
    }
}

impl ParserConfig {
    fn build(vlm: VlmConfig) -> Self {
        Self {
            xy_bin_pt: 2.0,
            xy_tau_y_mult: 1.2,
            xy_tau_x_mult: 2.5,
            line_merge_overlap: 0.55,
            heading_size_mult: 1.15,
            triage_threshold: 0.45,
            vlm_region_pad_pt: 8.0,
            enable_cross_page_stitching: true,
            max_chunk_tokens: 512,
            vlm,
        }
    }

    /// Fallible default: like [`Default`], but surfaces a non-empty
    /// invalid `RAZORPDF_OCR` env value as an error naming the accepted
    /// values (`'tesseract'` or `'none'`) instead of silently falling
    /// back to [`OcrMode::None`]. An empty/whitespace-only value
    /// counts as unset (see [`OcrMode::resolve`]). Entry points that
    /// consume the environment should prefer this (or
    /// [`OcrMode::resolve`]) over `default()`.
    pub fn try_default() -> Result<Self, String> {
        Ok(Self::build(VlmConfig::try_default()?))
    }
}

/// Offline OCR provider selection for scanned regions.
///
/// `None` (default) leaves current behaviour untouched: regions resolve
/// via a configured VLM endpoint or stay unresolved with raw-text
/// fallback. `Tesseract` resolves regions with the local `tesseract`
/// CLI instead — no network, no API key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum OcrMode {
    /// No OCR provider (default).
    #[default]
    None,
    /// Local `tesseract` CLI provider.
    Tesseract,
}

impl OcrMode {
    /// Parse `"none"` / `"tesseract"` (case-insensitive, trimmed).
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "tesseract" => Ok(Self::Tesseract),
            other => Err(format!(
                "invalid OCR mode '{other}': expected 'none' or 'tesseract'"
            )),
        }
    }

    /// Resolve the effective mode: an explicit flag/keyword wins,
    /// otherwise `RAZORPDF_OCR`, otherwise [`OcrMode::None`]. An
    /// invalid explicit value or env value is an error naming it.
    /// An empty/whitespace-only `RAZORPDF_OCR` counts as unset
    /// (Compose files commonly template the variable to `""`); an
    /// explicit empty value stays an error, since it is a deliberate
    /// caller-supplied value rather than an unfilled template slot.
    pub fn resolve(explicit: Option<&str>) -> Result<Self, String> {
        match explicit {
            Some(value) => Self::parse(value),
            // Empty/whitespace-only env value: treated as unset.
            None => match std::env::var("RAZORPDF_OCR") {
                Ok(value) if value.trim().is_empty() => Ok(Self::None),
                Ok(value) => Self::parse(&value).map_err(|_| {
                    format!("invalid RAZORPDF_OCR value '{value}': expected 'tesseract' or 'none'")
                }),
                Err(std::env::VarError::NotPresent) => Ok(Self::None),
                Err(std::env::VarError::NotUnicode(_)) => Err(
                    "invalid RAZORPDF_OCR value: not valid UTF-8: expected 'tesseract' or 'none'"
                        .to_string(),
                ),
            },
        }
    }

    /// Whether this mode selects the tesseract provider.
    #[must_use]
    pub fn is_tesseract(self) -> bool {
        matches!(self, Self::Tesseract)
    }
}

/// VLM endpoint configuration (any OpenAI-compatible Vision endpoint).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VlmConfig {
    /// Endpoint URL, e.g. `http://localhost:11434/v1/chat/completions`.
    /// Falls back to `RAZORPDF_VLM_URL` / `OPENAI_BASE_URL` env vars.
    pub url: Option<String>,
    /// API key. Falls back to `OPENAI_API_KEY` env var.
    pub api_key: Option<String>,
    /// Model name for the chat-completions request.
    pub model: String,
    /// Max concurrent sub-page VLM requests.
    pub max_concurrency: usize,
    /// Render DPI for sub-page crops.
    pub render_dpi: u32,
    /// WebP quality for sub-page crops (0-100).
    pub webp_quality: u8,
    /// Per-request HTTP timeout (seconds).
    pub timeout_secs: u64,
    /// Max completion tokens per region request.
    pub max_tokens: u32,
    /// Page-canvas source for VLM crops (synthetic default; `auto` uses
    /// `pdftoppm` when present on PATH).
    pub canvas_source: CanvasSource,
    /// Cache VLM completions on disk (content-addressed by model + prompt
    /// + image bytes).
    pub enable_vlm_cache: bool,
    /// Cache directory override (default: `RAZORPDF_CACHE_DIR` env var or
    /// `~/.cache/razorpdf/vlm`).
    pub cache_dir: Option<std::path::PathBuf>,
    /// Offline OCR provider for scanned regions. Falls back to the
    /// `RAZORPDF_OCR` env var; an explicit `--ocr` flag / `ocr=` keyword
    /// overrides it (and takes precedence over `url`).
    pub ocr: OcrMode,
    /// Tesseract binary path/name (`tesseract`). Falls back to the
    /// `RAZORPDF_TESSERACT_PATH` env var.
    pub ocr_binary: String,
    /// Tesseract language passed as `-l` (`eng`). Falls back to the
    /// `RAZORPDF_OCR_LANG` env var.
    pub ocr_language: String,
}

/// `OPENAI_BASE_URL` holds a base (…/v1); expand to the chat route.
#[must_use]
pub fn openai_base_url_endpoint() -> Option<String> {
    std::env::var("OPENAI_BASE_URL")
        .ok()
        .map(|b| format!("{}/chat/completions", b.trim_end_matches('/')))
}

impl Default for VlmConfig {
    fn default() -> Self {
        // `Default` cannot fail, so an invalid `RAZORPDF_OCR` falls back
        // to `None` here; entry points that consume the environment
        // call `OcrMode::resolve` / `VlmConfig::try_default` and
        // surface the error instead of silently ignoring the value.
        Self::build(OcrMode::resolve(None).unwrap_or(OcrMode::None))
    }
}

impl VlmConfig {
    fn build(ocr: OcrMode) -> Self {
        Self {
            url: std::env::var("RAZORPDF_VLM_URL")
                .ok()
                .or_else(openai_base_url_endpoint),
            api_key: std::env::var("OPENAI_API_KEY").ok(),
            model: std::env::var("RAZORPDF_VLM_MODEL")
                .unwrap_or_else(|_| "qwen2-vl-7b-instruct".to_string()),
            max_concurrency: 8,
            render_dpi: 150,
            webp_quality: 80,
            timeout_secs: 180,
            max_tokens: 2000,
            canvas_source: CanvasSource::Synthetic,
            enable_vlm_cache: true,
            cache_dir: None,
            ocr,
            ocr_binary: std::env::var("RAZORPDF_TESSERACT_PATH")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "tesseract".to_string()),
            ocr_language: std::env::var("RAZORPDF_OCR_LANG")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "eng".to_string()),
        }
    }

    /// Fallible default: like [`Default`], but a non-empty invalid
    /// `RAZORPDF_OCR` env value is an error naming the accepted values
    /// (`'tesseract'` or `'none'`) rather than a silent [`OcrMode::None`]
    /// fallback. An empty/whitespace-only value counts as unset
    /// (see [`OcrMode::resolve`]).
    pub fn try_default() -> Result<Self, String> {
        Ok(Self::build(OcrMode::resolve(None)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // One sequential test for all env-mutating cases: parallel test
    // threads must never set/remove `RAZORPDF_OCR` concurrently.
    #[test]
    fn razorpdf_ocr_env_validation() {
        std::env::set_var("RAZORPDF_OCR", "tessearct");
        let err = OcrMode::resolve(None).expect_err("invalid env value must error");
        let vlm_err = VlmConfig::try_default().expect_err("invalid env value must error");
        let parser_err = ParserConfig::try_default().expect_err("invalid env value must error");
        // An explicit value always wins and never consults the env.
        let explicit = OcrMode::resolve(Some("none")).expect("explicit wins over env");
        for err in [&err, &vlm_err, &parser_err] {
            assert!(err.contains("RAZORPDF_OCR"), "{err}");
            assert!(err.contains("tessearct"), "{err}");
            assert!(err.contains("'none'"), "{err}");
            assert!(err.contains("'tesseract'"), "{err}");
        }
        assert_eq!(explicit, OcrMode::None);

        std::env::set_var("RAZORPDF_OCR", "tesseract");
        let vlm = VlmConfig::try_default().expect("valid env value");
        let parser = ParserConfig::try_default().expect("valid env value");
        std::env::remove_var("RAZORPDF_OCR");
        assert_eq!(vlm.ocr, OcrMode::Tesseract);
        assert_eq!(parser.vlm.ocr, OcrMode::Tesseract);
        // Non-OCR defaults are unchanged by the fallible constructor.
        assert_eq!(parser.max_chunk_tokens, 512);

        // N15: an empty/whitespace-only `RAZORPDF_OCR` (common in
        // Compose files that template the variable) counts as unset,
        // not as an invalid value. Non-empty invalid values above
        // stay fatal.
        for blank in ["", "   ", " \t\n"] {
            std::env::set_var("RAZORPDF_OCR", blank);
            assert_eq!(
                OcrMode::resolve(None).expect("blank env value must resolve"),
                OcrMode::None,
                "blank env value {blank:?}"
            );
            assert_eq!(
                VlmConfig::try_default()
                    .expect("blank env value must resolve")
                    .ocr,
                OcrMode::None,
                "blank env value {blank:?}"
            );
            assert_eq!(
                ParserConfig::try_default()
                    .expect("blank env value must resolve")
                    .vlm
                    .ocr,
                OcrMode::None,
                "blank env value {blank:?}"
            );
        }
        std::env::remove_var("RAZORPDF_OCR");

        // An explicit blank value is a deliberate (invalid) caller
        // value, not an unfilled env template slot: it stays an error.
        let explicit_err =
            OcrMode::resolve(Some("  ")).expect_err("explicit blank value must error");
        assert!(
            explicit_err.contains("expected 'none' or 'tesseract'"),
            "{explicit_err}"
        );

        // A non-UTF8 env value is not "unset": it must error too.
        #[cfg(unix)]
        {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt;

            std::env::set_var("RAZORPDF_OCR", OsString::from_vec(vec![0xff, 0xfe]));
            let err = OcrMode::resolve(None).expect_err("non-UTF8 env value must error");
            let vlm_err = VlmConfig::try_default().expect_err("non-UTF8 env value must error");
            let parser_err =
                ParserConfig::try_default().expect_err("non-UTF8 env value must error");
            for err in [&err, &vlm_err, &parser_err] {
                assert!(err.contains("RAZORPDF_OCR"), "{err}");
                assert!(err.contains("UTF-8"), "{err}");
                assert!(err.contains("'none'"), "{err}");
                assert!(err.contains("'tesseract'"), "{err}");
            }
            std::env::remove_var("RAZORPDF_OCR");
            assert_eq!(
                OcrMode::resolve(None).expect("unset env value"),
                OcrMode::None
            );
        }
    }
}
