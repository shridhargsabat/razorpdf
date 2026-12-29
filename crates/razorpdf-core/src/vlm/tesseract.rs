//! Offline OCR provider: local `tesseract` CLI behind the same
//! [`VlmProvider`] seam as the HTTP VLM provider.
//!
//! The region crop arrives as a WebP data URI (the assembler's shared
//! request shape); it is decoded and re-encoded as PNG for tesseract
//! (whose PNG support is universal, unlike WebP), spilled to a uniquely
//! named temp file, and OCR'd via `Command` with an argument array —
//! never a shell string. The child runs under the configured timeout
//! with `kill_on_drop`, so a hung tesseract is killed, not orphaned.
//! Every failure is a typed [`OcrError`] naming the cause; the
//! assembler surfaces it as an explicit `<!-- OCR skipped: … -->`
//! region instead of a silent empty one.

use std::io::Cursor;
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use thiserror::Error;

use super::client::{VlmProvider, VlmRequest, VlmResponse};
use crate::config::VlmConfig;

/// Stdout cap for one tesseract run (mirrors the redraw OCR budget):
/// beyond this the output is treated as garbage and skipped.
const MAX_OCR_OUTPUT_BYTES: usize = 10 * 1024 * 1024;

/// Why an OCR completion failed. Callers match the variant; the
/// `Display` text is only for humans.
#[derive(Debug, Error)]
pub enum OcrError {
    /// The tesseract binary could not be spawned (usually not on PATH).
    #[error(
        "tesseract binary '{binary}' not found or not executable: {source}; \
         install tesseract OCR or unset --ocr tesseract"
    )]
    NotFound {
        /// Binary path/name that was tried.
        binary: String,
        /// Underlying spawn error.
        #[source]
        source: std::io::Error,
    },
    /// The child could not be run for a reason other than missing binary.
    #[error("failed to run tesseract '{binary}': {source}")]
    SpawnFailed {
        /// Binary path/name that was tried.
        binary: String,
        /// Underlying spawn error.
        #[source]
        source: std::io::Error,
    },
    /// tesseract exited non-zero; stderr names why (e.g. missing `-l` data).
    #[error("tesseract exited with {status}: {stderr}")]
    ExitedNonZero {
        /// Exit status string (e.g. `exit status: 1`).
        status: String,
        /// Clipped stderr (first 300 chars).
        stderr: String,
    },
    /// The child exceeded the configured timeout and was killed.
    #[error("tesseract timed out after {timeout_secs}s and was killed")]
    Timeout {
        /// Configured per-request timeout that fired.
        timeout_secs: u64,
    },
    /// tesseract produced no (non-whitespace) text for the region.
    #[error("tesseract produced no text for this region (empty OCR output)")]
    EmptyOutput,
    /// Stdout exceeded [`MAX_OCR_OUTPUT_BYTES`]; treated as garbage.
    #[error("tesseract output exceeds {max_bytes} bytes; OCR skipped")]
    OutputTooLarge {
        /// The byte budget that was exceeded.
        max_bytes: usize,
    },
    /// The region image data URI could not be decoded/re-encoded.
    #[error("cannot decode region image for OCR: {reason}")]
    BadImageData {
        /// What was wrong with the image.
        reason: String,
    },
    /// The PNG spill file for the child could not be written/removed.
    #[error("cannot spill region PNG for OCR: {source}")]
    SpillFailed {
        /// Underlying IO error.
        #[source]
        source: std::io::Error,
    },
}

/// [`VlmProvider`] backed by the local `tesseract` CLI (stdout mode).
///
/// No network and no API key: a scanned page resolves fully offline.
/// `--psm 6` (uniform block of text) suits the assembler's region
/// crops, which are text blocks by construction.
#[derive(Debug, Clone)]
pub struct TesseractProvider {
    binary: String,
    language: String,
    timeout: Duration,
}

impl TesseractProvider {
    /// Provider from parsed config (`ocr_binary`, `ocr_language`,
    /// `timeout_secs`; the timeout is floored at 1s like the HTTP one).
    #[must_use]
    pub fn from_config(config: &VlmConfig) -> Self {
        Self {
            binary: config.ocr_binary.clone(),
            language: config.ocr_language.clone(),
            timeout: Duration::from_secs(config.timeout_secs.max(1)),
        }
    }

    /// Provider with explicit parts; `timeout_secs` is floored at 1.
    #[must_use]
    pub fn new(binary: impl Into<String>, language: impl Into<String>, timeout_secs: u64) -> Self {
        Self {
            binary: binary.into(),
            language: language.into(),
            timeout: Duration::from_secs(timeout_secs.max(1)),
        }
    }

    /// Default provider: `tesseract`, `eng`, 180s (config defaults).
    #[must_use]
    pub fn with_defaults() -> Self {
        Self::from_config(&VlmConfig::default())
    }

    /// Binary path/name this provider invokes.
    #[must_use]
    pub fn binary(&self) -> &str {
        &self.binary
    }

    /// Language passed as `-l`.
    #[must_use]
    pub fn language(&self) -> &str {
        &self.language
    }

    /// Whether the configured binary spawns and answers `--version`
    /// within the timeout. A hung binary counts as unavailable (the
    /// probe child is killed, never left behind).
    pub async fn is_available(&self) -> bool {
        run_probe(&self.binary, self.timeout).await
    }
}

#[async_trait]
impl VlmProvider for TesseractProvider {
    fn name(&self) -> String {
        format!("tesseract:{}", self.language)
    }

    async fn complete_region(&self, req: &VlmRequest) -> Result<VlmResponse, anyhow::Error> {
        let png = decode_region_png(&req.image_data_uri)?;
        let text = run_tesseract(&self.binary, &self.language, &png, self.timeout).await?;
        Ok(VlmResponse {
            markdown: format!("{}\n", text.trim_end()),
            model: self.name(),
        })
    }
}

/// Decode a `data:image/...;base64,…` URI and re-encode as PNG bytes.
/// PNG (not the original WebP) because tesseract builds are not
/// guaranteed a WebP-capable leptonica.
fn decode_region_png(data_uri: &str) -> Result<Vec<u8>, OcrError> {
    let bad = |reason: String| OcrError::BadImageData { reason };
    let (_, b64) = data_uri
        .split_once(',')
        .ok_or_else(|| bad("data URI has no ',' separator".to_string()))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.as_bytes())
        .map_err(|e| bad(format!("base64 decode: {e}")))?;
    if bytes.is_empty() {
        return Err(bad("data URI decodes to zero bytes".to_string()));
    }
    let img = image::load_from_memory(&bytes).map_err(|e| bad(format!("image decode: {e}")))?;
    let mut png = Vec::new();
    img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|e| bad(format!("PNG re-encode: {e}")))?;
    Ok(png)
}

/// Uniquely named spill path for one OCR run (pid + atomic counter:
/// completions run concurrently and tests in parallel).
fn spill_path() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("razorpdf-ocr-{}-{n}.png", std::process::id()))
}

/// Run `tesseract <png> stdout -l <lang> --psm 6` under `timeout`.
/// Args are an array; the binary is spawned directly (no shell).
async fn run_tesseract(
    binary: &str,
    language: &str,
    png: &[u8],
    timeout: Duration,
) -> Result<String, OcrError> {
    let path = spill_path();
    std::fs::write(&path, png).map_err(|source| OcrError::SpillFailed { source })?;
    let result = run_tesseract_at(binary, language, &path, timeout).await;
    let _ = std::fs::remove_file(&path);
    result
}

async fn run_tesseract_at(
    binary: &str,
    language: &str,
    png_path: &std::path::Path,
    timeout: Duration,
) -> Result<String, OcrError> {
    let child = tokio::process::Command::new(binary)
        .arg(png_path)
        .arg("stdout")
        .arg("-l")
        .arg(language)
        .arg("--psm")
        .arg("6")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                OcrError::NotFound {
                    binary: binary.to_string(),
                    source,
                }
            } else {
                OcrError::SpawnFailed {
                    binary: binary.to_string(),
                    source,
                }
            }
        })?;
    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(source)) => {
            return Err(OcrError::SpawnFailed {
                binary: binary.to_string(),
                source,
            });
        }
        // Dropping the future drops the child; `kill_on_drop`
        // SIGKILLs it, so no orphan tesseract survives a timeout.
        Err(_elapsed) => {
            return Err(OcrError::Timeout {
                timeout_secs: timeout.as_secs(),
            });
        }
    };
    if !output.status.success() {
        let stderr: String = String::from_utf8_lossy(&output.stderr)
            .chars()
            .take(300)
            .collect();
        return Err(OcrError::ExitedNonZero {
            status: output.status.to_string(),
            stderr: stderr.trim().to_string(),
        });
    }
    if output.stdout.len() > MAX_OCR_OUTPUT_BYTES {
        return Err(OcrError::OutputTooLarge {
            max_bytes: MAX_OCR_OUTPUT_BYTES,
        });
    }
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    if text.trim().is_empty() {
        return Err(OcrError::EmptyOutput);
    }
    Ok(text)
}

/// `--version` probe under the same timeout/kill discipline.
async fn run_probe(binary: &str, timeout: Duration) -> bool {
    let mut command = tokio::process::Command::new(binary);
    command
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => status.success(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{BBox, TriageReason};

    fn req_with_uri(uri: &str) -> VlmRequest {
        VlmRequest {
            image_data_uri: uri.to_string(),
            page_index: 0,
            region: BBox::new(0.0, 0.0, 100.0, 100.0),
            reason: TriageReason::ScannedImageRegion,
        }
    }

    /// The OCR error a completion returns, downcast to the typed enum.
    async fn ocr_error(provider: &TesseractProvider, req: &VlmRequest) -> OcrError {
        let err = provider.complete_region(req).await.expect_err("must fail");
        err.downcast::<OcrError>()
            .expect("error must stay a typed OcrError")
    }

    fn white_png_uri() -> String {
        use base64::Engine as _;
        let img = image::RgbImage::from_pixel(8, 8, image::Rgb([255, 255, 255]));
        let mut bytes = Vec::new();
        let mut cursor = Cursor::new(&mut bytes);
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .expect("png encode");
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        )
    }

    #[tokio::test]
    async fn missing_binary_is_typed_not_found() {
        let provider = TesseractProvider::new("/nonexistent/razorpdf-tesseract-missing", "eng", 5);
        let err = ocr_error(&provider, &req_with_uri(&white_png_uri())).await;
        assert!(
            matches!(err, OcrError::NotFound { .. }),
            "expected NotFound, got {err:?}"
        );
        assert!(
            err.to_string().contains("razorpdf-tesseract-missing"),
            "{err}"
        );
        assert!(!provider.is_available().await);
    }

    #[tokio::test]
    async fn malformed_data_uri_is_typed_bad_image() {
        let provider = TesseractProvider::new("tesseract", "eng", 5);
        for uri in [
            "no-comma-here",
            "data:image/webp;base64,!!!",
            "data:image/webp;base64,",
            "data:image/webp;base64,aGVsbG8=", // "hello": not an image
        ] {
            let err = ocr_error(&provider, &req_with_uri(uri)).await;
            assert!(
                matches!(err, OcrError::BadImageData { .. }),
                "{uri}: expected BadImageData, got {err:?}"
            );
        }
    }

    /// Write an executable fake `tesseract` script and return its path.
    #[cfg(unix)]
    fn fake_tesseract(tag: &str, body: &str) -> PathBuf {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("razorpdf-ocr-fake-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("fake dir");
        let path = dir.join("tesseract");
        let mut file = std::fs::File::create(&path).expect("fake bin");
        file.write_all(body.as_bytes()).expect("fake body");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("fake chmod");
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nonzero_exit_names_stderr() {
        let bin = fake_tesseract("exit", "#!/bin/sh\necho 'bad language data' >&2\nexit 3\n");
        let provider = TesseractProvider::new(bin.to_string_lossy(), "eng", 5);
        let err = ocr_error(&provider, &req_with_uri(&white_png_uri())).await;
        match &err {
            OcrError::ExitedNonZero { stderr, .. } => {
                assert!(stderr.contains("bad language data"), "{err}");
            }
            other => panic!("expected ExitedNonZero, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(bin.parent().expect("parent"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn empty_output_is_typed() {
        let bin = fake_tesseract("empty", "#!/bin/sh\nexit 0\n");
        let provider = TesseractProvider::new(bin.to_string_lossy(), "eng", 5);
        let err = ocr_error(&provider, &req_with_uri(&white_png_uri())).await;
        assert!(
            matches!(err, OcrError::EmptyOutput),
            "expected EmptyOutput, got {err:?}"
        );
        let _ = std::fs::remove_dir_all(bin.parent().expect("parent"));
    }

    /// Pre-fix this would hang ~5s (or forever); post-fix the child is
    /// killed at the configured timeout and the error names it. The
    /// elapsed bound is a secondary assert on top of the real proof:
    /// the exec-form fake writes its own `$$` to a pidfile and then
    /// `exec sleep 5` replaces the shell, so the pidfile pid IS the
    /// spawned child (no grandchild to orphan/reparent to init).
    /// Polling `/proc/<pid>` until it is gone proves the timeout
    /// actually killed that child — removing `kill_on_drop` from
    /// `run_tesseract_at` makes this test fail (the pid stays alive
    /// for the rest of its 5s sleep), not merely return early.
    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_kills_child_and_errors() {
        let pidfile = std::env::temp_dir().join(format!(
            "razorpdf-ocr-fake-slowkill-{}-child.pid",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&pidfile);
        let body = format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 5\n",
            pidfile.display()
        );
        let bin = fake_tesseract("slowkill", &body);
        let provider = TesseractProvider::new(bin.to_string_lossy(), "eng", 1);
        // Provider timeout floor is 1s; use a 1s provider against a 5s sleep.
        let started = std::time::Instant::now();
        let err = ocr_error(&provider, &req_with_uri(&white_png_uri())).await;
        let elapsed = started.elapsed();
        assert!(
            matches!(err, OcrError::Timeout { .. }),
            "expected Timeout, got {err:?}"
        );
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(
            elapsed < Duration::from_secs(4),
            "timeout must kill the child well before its 5s sleep ends, took {elapsed:?}"
        );
        // The pidfile proves the fake actually ran and recorded the
        // pid that `exec` turned into the sleep process.
        assert!(
            pidfile.exists(),
            "exec-form fake must have written its pidfile before exec-ing sleep"
        );
        let pid_text = std::fs::read_to_string(&pidfile).expect("read child pidfile");
        let pid: u32 = pid_text
            .trim()
            .parse()
            .unwrap_or_else(|_| panic!("pidfile holds a pid, got {pid_text:?}"));
        assert!(pid > 0, "child pid must be positive, got {pid}");
        let proc_dir = std::path::PathBuf::from(format!("/proc/{pid}"));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut child_gone = !proc_dir.exists();
        while !child_gone && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
            child_gone = !proc_dir.exists();
        }
        if !child_gone {
            // Recorded already, so the assert below still fails on a
            // `kill_on_drop` regression; just don't leave the 5s
            // sleep orphaned behind for other tests/runs.
            let _ = std::process::Command::new("kill")
                .arg("-9")
                .arg(pid.to_string())
                .status();
        }
        let _ = std::fs::remove_dir_all(bin.parent().expect("parent"));
        let _ = std::fs::remove_file(&pidfile);
        assert!(
            child_gone,
            "tesseract child pid {pid} must be dead after the timeout \
             (kill_on_drop), but /proc/{pid} still exists"
        );
    }

    #[test]
    fn provider_name_and_config() {
        let provider = TesseractProvider::new("tesseract", "deu", 30);
        assert_eq!(provider.name(), "tesseract:deu");
        let config = VlmConfig {
            ocr_binary: "/opt/tess".to_string(),
            ocr_language: "fra".to_string(),
            timeout_secs: 7,
            ..VlmConfig::default()
        };
        let from_config = TesseractProvider::from_config(&config);
        assert_eq!(from_config.binary(), "/opt/tess");
        assert_eq!(from_config.language(), "fra");
        assert_eq!(from_config.name(), "tesseract:fra");
    }
}
