//! `razorpdf` CLI: parse, inspect, bench, and serve MCP tools.

mod commands;
mod mcp_server;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "razorpdf",
    version,
    about = "Ultra-fast local-first document parser"
)]
struct Cli {
    /// Start the MCP stdio server (same as the `mcp` subcommand).
    #[arg(long)]
    mcp: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Parse a PDF into Markdown (and optional grounded JSON).
    Parse(ParseArgs),
    /// Print per-page layout stats and triage decisions.
    Inspect(InspectArgs),
    /// Benchmark fast-path throughput on a synthetic multi-page document.
    Bench(BenchArgs),
    /// Extract structured JSON matching a JSON Schema.
    Schema(SchemaArgs),
    /// Diff two PDF revisions (Markdown redline or structured JSON).
    Diff(DiffArgs),
    /// Emit grounded chunks as newline-delimited JSON.
    Jsonl(JsonlArgs),
    /// Start the MCP JSON-RPC server over stdin/stdout.
    Mcp,
    /// Merge PDFs in order into one output PDF (prints a JSON report).
    Merge(MergeArgs),
    /// Extract 1-based page ranges from a PDF (prints a JSON report).
    Split(SplitArgs),
    /// Rotate pages by 90, 180 or 270 degrees (prints a JSON report).
    Rotate(RotateArgs),
    /// AES-256 encrypt a PDF (prints a JSON report; password never echoed).
    Encrypt(EncryptArgs),
    /// Decrypt an encrypted PDF (prints a JSON report; password never echoed).
    Decrypt(DecryptArgs),
    /// Stamp text or an image onto pages (prints a JSON report).
    Stamp(StampArgs),
    /// Overlay/underlay a one-page stamp PDF on every page (JSON report).
    Watermark(WatermarkArgs),
    /// List AcroForm fields (JSON on stdout).
    Fields(FieldsArgs),
    /// Fill AcroForm fields from a JSON values file (prints a JSON report).
    FillForm(FillFormArgs),
    /// Redact-and-retype text occurrences (bbox-based; prints a JSON report).
    ReplaceText(ReplaceTextArgs),
    /// EXPERIMENTAL: redraw one page via an image-capable VLM endpoint —
    /// sends the rendered page image to the configured endpoint over the
    /// network (prints a JSON report).
    Redraw(RedrawArgs),
}

#[derive(clap::Args)]
struct ParseArgs {
    /// Input PDF path.
    input: String,
    /// Markdown output path (stdout when omitted).
    #[arg(short, long)]
    output: Option<String>,
    /// Grounded JSON output path.
    #[arg(long)]
    json: Option<String>,
    /// VLM endpoint URL (fast path needs none).
    #[arg(long)]
    vlm_url: Option<String>,
    /// VLM model id (overrides RAZORPDF_VLM_MODEL / default qwen2-vl-7b-instruct).
    #[arg(long)]
    vlm_model: Option<String>,
    /// Resolve VLM regions with the deterministic offline mock provider.
    #[arg(long)]
    mock_vlm: bool,
    /// Offline OCR for scanned regions: `none` (default) or `tesseract`
    /// (local tesseract CLI; language from RAZORPDF_OCR_LANG, default
    /// `eng`). `--ocr tesseract` takes precedence over `--vlm-url` /
    /// `RAZORPDF_VLM_URL` when both are given. Without the flag,
    /// `RAZORPDF_OCR` env var selects the same modes.
    #[arg(long, value_parser = ["none", "tesseract"])]
    ocr: Option<String>,
    /// Page-canvas source for VLM crops: synthetic (default) or auto
    /// (`pdftoppm` when present on PATH, else synthetic).
    #[arg(long, value_parser = ["synthetic", "auto"])]
    canvas_source: Option<String>,
}

#[derive(clap::Args)]
struct InspectArgs {
    /// Input PDF path.
    input: String,
}

#[derive(clap::Args)]
struct BenchArgs {
    /// Synthetic document pages (two-col/single/bordered mix). Default 400:
    /// a ~30 ms window where engine throughput dominates host noise (a
    /// 100-page/8 ms sample is mostly scheduling jitter on shared hosts).
    #[arg(long, default_value_t = 400)]
    pages: usize,
    /// Emit machine-readable JSON instead of the human table.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct SchemaArgs {
    /// Input PDF path.
    input: String,
    /// JSON Schema: inline `{...}` or path to a `.json` file.
    #[arg(long)]
    schema: String,
    /// JSON output path (stdout when omitted).
    #[arg(short, long)]
    output: Option<String>,
}

#[derive(clap::Args)]
struct DiffArgs {
    /// Old revision PDF path.
    old: String,
    /// New revision PDF path.
    new: String,
    /// Emit structured JSON instead of the Markdown redline.
    #[arg(long)]
    json: bool,
    /// Output path (stdout when omitted).
    #[arg(short, long)]
    output: Option<String>,
}

#[derive(clap::Args)]
struct JsonlArgs {
    /// Input PDF path.
    input: String,
    /// JSONL output path (stdout when omitted).
    #[arg(short, long)]
    output: Option<String>,
}

#[derive(clap::Args)]
struct MergeArgs {
    /// Input PDF paths, in merge order (at least one).
    #[arg(required = true, num_args = 1..)]
    inputs: Vec<std::path::PathBuf>,
    /// Merged output PDF path.
    #[arg(short, long)]
    output: std::path::PathBuf,
    /// Add one outline bookmark per input file.
    #[arg(long)]
    bookmarks: bool,
}

#[derive(clap::Args)]
struct SplitArgs {
    /// Input PDF path.
    input: std::path::PathBuf,
    /// 1-based page ranges to keep, e.g. "1-3,7,9-" (pages are 1-based).
    #[arg(value_name = "RANGES")]
    ranges: String,
    /// Output PDF path.
    #[arg(short, long)]
    output: std::path::PathBuf,
    /// Also rotate kept pages by this many degrees (90, 180 or 270).
    #[arg(long)]
    rotate: Option<i32>,
}

#[derive(clap::Args)]
struct RotateArgs {
    /// Input PDF path.
    input: std::path::PathBuf,
    /// Degrees to rotate by: 90, 180 or 270 (added to existing /Rotate).
    degrees: i32,
    /// Output PDF path.
    #[arg(short, long)]
    output: std::path::PathBuf,
    /// 1-based page ranges to rotate, e.g. "1-3,7" (pages are 1-based;
    /// default: all pages).
    #[arg(long)]
    pages: Option<String>,
}

#[derive(clap::Args)]
struct EncryptArgs {
    /// Input PDF path.
    input: std::path::PathBuf,
    /// Encrypted output PDF path.
    #[arg(short, long)]
    output: std::path::PathBuf,
    /// User password for the encrypted PDF (never echoed). Password
    /// source precedence: --user-password-stdin, then this flag, then
    /// RAZORPDF_USER_PASSWORD (an empty env var counts as unset). A
    /// password on the command line is visible in the process list.
    /// An empty user password is rejected.
    #[arg(long, conflicts_with = "user_password_stdin")]
    user_password: Option<String>,
    /// Read the user password from the first line of stdin (recommended;
    /// conflicts with --user-password).
    #[arg(long)]
    user_password_stdin: bool,
    /// Owner password (never echoed; defaults to the user password).
    /// Password source precedence: --owner-password-stdin, then this
    /// flag, then RAZORPDF_OWNER_PASSWORD (an empty env var counts as
    /// unset).
    #[arg(long, conflicts_with = "owner_password_stdin")]
    owner_password: Option<String>,
    /// Read the owner password from stdin (the next line after the user
    /// password when both stdin flags are given; conflicts with
    /// --owner-password).
    #[arg(long)]
    owner_password_stdin: bool,
}

#[derive(clap::Args)]
struct DecryptArgs {
    /// Input (encrypted) PDF path.
    input: std::path::PathBuf,
    /// Decrypted output PDF path.
    #[arg(short, long)]
    output: std::path::PathBuf,
    /// User or owner password (never echoed). Password source
    /// precedence: --password-stdin, then this flag, then
    /// RAZORPDF_PASSWORD (an empty env var counts as unset). A
    /// password on the command line is visible in the process list.
    #[arg(long, conflicts_with = "password_stdin")]
    password: Option<String>,
    /// Read the password from the first line of stdin (recommended;
    /// conflicts with --password).
    #[arg(long)]
    password_stdin: bool,
}

#[derive(clap::Args)]
struct StampArgs {
    /// Input PDF path.
    input: std::path::PathBuf,
    /// Output PDF path.
    #[arg(short, long)]
    output: std::path::PathBuf,
    /// Text to stamp (exactly one of --text / --image is required).
    #[arg(long)]
    text: Option<String>,
    /// Image (PNG/JPEG) to stamp (exactly one of --text / --image).
    #[arg(long)]
    image: Option<std::path::PathBuf>,
    /// 1-based page ranges to stamp, e.g. "1-3,7" (default: all pages).
    #[arg(long)]
    page: Option<String>,
    /// X coordinate in PDF points (origin bottom-left).
    #[arg(long, default_value_t = 72.0)]
    x: f64,
    /// Y coordinate in PDF points (origin bottom-left).
    #[arg(long, default_value_t = 72.0)]
    y: f64,
    /// Font size in points (text stamps only).
    #[arg(long, default_value_t = 24.0)]
    font_size: f64,
    /// Rotation in degrees counter-clockwise (text stamps only).
    #[arg(long, default_value_t = 0.0)]
    rotation: f64,
    /// Opacity 0..=1.
    #[arg(long, default_value_t = 1.0)]
    opacity: f64,
    /// Stamp colour: "r,g,b" floats in 0..=1 or "#RRGGBB" (text only).
    #[arg(long, default_value = "0,0,0")]
    color: String,
    /// Base-14 font name, e.g. Helvetica-Bold (text stamps only).
    #[arg(long, default_value = "Helvetica")]
    font: String,
    /// Placed image width in points (image stamps only).
    #[arg(long, default_value_t = 200.0)]
    width: f64,
    /// Placed image height in points (image stamps only).
    #[arg(long, default_value_t = 100.0)]
    height: f64,
}

#[derive(clap::Args)]
struct WatermarkArgs {
    /// Input PDF path.
    input: std::path::PathBuf,
    /// Output PDF path.
    #[arg(short, long)]
    output: std::path::PathBuf,
    /// One-page stamp PDF to overlay/underlay on every page.
    #[arg(long, required = true)]
    stamp: std::path::PathBuf,
    /// Place the stamp under the existing page content.
    #[arg(long)]
    under: bool,
}

#[derive(clap::Args)]
struct FieldsArgs {
    /// Input PDF path.
    input: std::path::PathBuf,
}

#[derive(clap::Args)]
struct FillFormArgs {
    /// Input PDF path.
    input: std::path::PathBuf,
    /// Output PDF path.
    #[arg(short, long)]
    output: std::path::PathBuf,
    /// JSON file mapping field names to string/boolean values.
    #[arg(long, required = true)]
    values: std::path::PathBuf,
    /// Bake appearances into page content and remove all widgets.
    #[arg(long)]
    flatten: bool,
}

#[derive(clap::Args)]
struct ReplaceTextArgs {
    /// Input PDF path.
    input: std::path::PathBuf,
    /// Output PDF path.
    #[arg(short, long)]
    output: std::path::PathBuf,
    /// Replacement rule "find=>replace" (repeatable; at least one required).
    #[arg(long = "rule", required = true)]
    rules: Vec<String>,
    /// 1-based page ranges to search, e.g. "1-3,7" (default: all pages).
    #[arg(long)]
    page: Option<String>,
    /// Explicit replacement font size in points (default: fit the bbox,
    /// shrinking from the original size; overflow is reported).
    #[arg(long)]
    font_size: Option<f64>,
    /// Redaction rectangle fill: "#RRGGBB" or "r,g,b" (default #ffffff).
    #[arg(long, default_value = "#ffffff")]
    fill: String,
    /// Replacement text colour: "#RRGGBB" or "r,g,b" (default black).
    #[arg(long, default_value = "0,0,0")]
    text_color: String,
    /// Accept (reports are always printed as one JSON object on stdout).
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct RedrawArgs {
    /// Input PDF path.
    input: std::path::PathBuf,
    /// Output PDF path.
    #[arg(short, long)]
    output: std::path::PathBuf,
    /// 1-based page to redraw.
    #[arg(long, required = true)]
    page: usize,
    /// Instruction describing the redraw.
    #[arg(long, required = true)]
    instruction: String,
    /// OpenAI-compatible chat-completions endpoint URL (may also come
    /// from RAZORPDF_VLM_URL / OPENAI_BASE_URL).
    #[arg(long)]
    vlm_url: Option<String>,
    /// VLM model id (may also come from RAZORPDF_VLM_MODEL).
    #[arg(long)]
    vlm_model: Option<String>,
    /// Declare that the endpoint returns an image from chat completions
    /// (required; text-only endpoints are refused before any call).
    #[arg(long)]
    image_response: bool,
    /// Skip the tesseract OCR text-layer pass.
    #[arg(long)]
    no_ocr: bool,
    /// Render DPI for the page image sent to the endpoint (default 150).
    #[arg(long, default_value_t = 150)]
    dpi: u32,
}

/// Read one password line from `reader`: everything up to the newline,
/// with only the trailing `\n`/`\r` stripped (spaces are significant).
/// EOF before any byte is an error naming what was expected.
fn read_secret_line<R: std::io::BufRead>(reader: &mut R, what: &str) -> Result<String> {
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| anyhow::anyhow!("cannot read {what} password from stdin: {e}"))?;
    if n == 0 {
        anyhow::bail!("no {what} password on stdin (unexpected end of input)");
    }
    while line.ends_with('\n') || line.ends_with('\r') {
        line.pop();
    }
    Ok(line)
}

/// Resolve a password secret with precedence: stdin flag, then the
/// command-line flag (with a stderr warning — argv is visible in the
/// process list), then the env var. An empty env value is treated as
/// unset. `env_value` is the caller-read env var (`None` when unset),
/// kept as a parameter so the precedence is unit-testable without
/// mutating process env.
/// Errors name the missing source, never the secret.
#[allow(clippy::too_many_arguments)]
fn resolve_secret<R: std::io::BufRead>(
    flag: Option<String>,
    from_stdin: bool,
    env_value: Option<String>,
    stdin: &mut R,
    what: &str,
    stdin_flag: &str,
    flag_name: &str,
    env_name: &str,
) -> Result<String> {
    if from_stdin {
        return read_secret_line(stdin, what);
    }
    if let Some(value) = flag {
        eprintln!(
            "warning: {what} password passed via {flag_name} is visible in \
             the process list; prefer {stdin_flag} or the {env_name} env var"
        );
        return Ok(value);
    }
    // An empty env var (e.g. a Compose placeholder) counts as unset.
    if let Some(value) = env_value.filter(|value| !value.is_empty()) {
        return Ok(value);
    }
    anyhow::bail!(
        "no {what} password supplied: use {stdin_flag}, set {env_name}, \
         or pass {flag_name} (visible in the process list)"
    )
}

/// Env var value for `name` (`None` when unset, empty, or non-Unicode:
/// an empty env var counts as unset, matching `resolve_secret`).
fn env_secret(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// Resolve the encrypt user/owner passwords from `a` (stdin flag, then
/// flag, then env per secret; the owner defaults to the user password
/// when no owner source is given — an empty owner env var is no source).
fn resolve_encrypt_passwords<R: std::io::BufRead>(
    a: &EncryptArgs,
    stdin: &mut R,
) -> Result<(String, String)> {
    let user_password = resolve_secret(
        a.user_password.clone(),
        a.user_password_stdin,
        env_secret("RAZORPDF_USER_PASSWORD"),
        stdin,
        "user",
        "--user-password-stdin",
        "--user-password",
        "RAZORPDF_USER_PASSWORD",
    )?;
    // Owner defaults to the user password unless a source is given.
    let owner_password = if a.owner_password_stdin
        || a.owner_password.is_some()
        || env_secret("RAZORPDF_OWNER_PASSWORD").is_some()
    {
        resolve_secret(
            a.owner_password.clone(),
            a.owner_password_stdin,
            env_secret("RAZORPDF_OWNER_PASSWORD"),
            stdin,
            "owner",
            "--owner-password-stdin",
            "--owner-password",
            "RAZORPDF_OWNER_PASSWORD",
        )?
    } else {
        user_password.clone()
    };
    Ok((user_password, owner_password))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let cli = Cli::parse();
    if cli.mcp {
        return mcp_server::run().await;
    }
    match cli.command {
        Some(Commands::Parse(a)) => {
            commands::parse(
                &a.input,
                a.output.as_deref(),
                a.json.as_deref(),
                a.vlm_url.as_deref(),
                a.vlm_model.as_deref(),
                a.mock_vlm,
                a.ocr.as_deref(),
                a.canvas_source.as_deref(),
            )
            .await
        }
        Some(Commands::Inspect(a)) => commands::inspect(&a.input),
        Some(Commands::Bench(a)) => commands::bench(a.pages, a.json).await,
        Some(Commands::Schema(a)) => {
            commands::schema(&a.input, &a.schema, a.output.as_deref()).await
        }
        Some(Commands::Diff(a)) => {
            commands::diff(&a.old, &a.new, a.json, a.output.as_deref()).await
        }
        Some(Commands::Jsonl(a)) => commands::jsonl(&a.input, a.output.as_deref()).await,
        Some(Commands::Merge(a)) => commands::merge(a.inputs, &a.output, a.bookmarks),
        Some(Commands::Split(a)) => commands::split(&a.input, &a.ranges, &a.output, a.rotate),
        Some(Commands::Rotate(a)) => {
            commands::rotate(&a.input, a.pages.as_deref(), a.degrees, &a.output)
        }
        Some(Commands::Encrypt(a)) => {
            let mut stdin = std::io::BufReader::new(std::io::stdin());
            let (user_password, owner_password) = resolve_encrypt_passwords(&a, &mut stdin)?;
            commands::encrypt(&a.input, &a.output, &user_password, &owner_password)
        }
        Some(Commands::Decrypt(a)) => {
            let mut stdin = std::io::BufReader::new(std::io::stdin());
            let password = resolve_secret(
                a.password,
                a.password_stdin,
                env_secret("RAZORPDF_PASSWORD"),
                &mut stdin,
                "decryption",
                "--password-stdin",
                "--password",
                "RAZORPDF_PASSWORD",
            )?;
            commands::decrypt(&a.input, &a.output, &password)
        }
        Some(Commands::Stamp(a)) => commands::stamp(&a),
        Some(Commands::Watermark(a)) => commands::watermark(&a.input, &a.output, &a.stamp, a.under),
        Some(Commands::Fields(a)) => commands::fields(&a.input),
        Some(Commands::FillForm(a)) => {
            commands::fill_form(&a.input, &a.output, &a.values, a.flatten)
        }
        Some(Commands::ReplaceText(a)) => commands::replace_text(&a),
        Some(Commands::Redraw(a)) => commands::redraw(&a).await,
        Some(Commands::Mcp) => mcp_server::run().await,
        None => {
            Cli::command().print_help()?;
            println!();
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn resolve<R: std::io::BufRead>(
        flag: Option<String>,
        from_stdin: bool,
        env_value: Option<String>,
        stdin: &mut R,
    ) -> Result<String> {
        resolve_secret(
            flag,
            from_stdin,
            env_value,
            stdin,
            "user",
            "--user-password-stdin",
            "--user-password",
            "RAZORPDF_USER_PASSWORD",
        )
    }

    #[test]
    fn secret_precedence_is_stdin_then_flag_then_env_n13() {
        // Stdin wins over flag and env; \r\n stripped, second line read
        // next (the both-stdin-flags owner flow).
        let mut input = Cursor::new("from-stdin\r\nsecond line\n");
        assert_eq!(
            resolve(
                Some("flag-value".to_string()),
                true,
                Some("env-value".to_string()),
                &mut input,
            )
            .expect("stdin wins"),
            "from-stdin"
        );
        assert_eq!(
            resolve(None, true, None, &mut input).expect("second stdin line"),
            "second line"
        );
        // Flag wins over env: a typed --user-password must not be
        // silently overridden by an exported env var (N13).
        let mut empty = Cursor::new("");
        assert_eq!(
            resolve(
                Some("flag-value".to_string()),
                false,
                Some("env-value".to_string()),
                &mut empty,
            )
            .expect("flag wins over env"),
            "flag-value"
        );
        // Env is the fallback when no flag is given.
        assert_eq!(
            resolve(None, false, Some("env-value".to_string()), &mut empty).expect("env fallback"),
            "env-value"
        );
        // An empty env var is unset: the flag is used, and with no
        // other source the resolution fails instead of returning "".
        assert_eq!(
            resolve(
                Some("flag-value".to_string()),
                false,
                Some(String::new()),
                &mut empty,
            )
            .expect("empty env falls through to flag"),
            "flag-value"
        );
        let err = resolve(None, false, Some(String::new()), &mut empty)
            .expect_err("empty env alone must not resolve to an empty password");
        assert!(
            err.to_string().contains("no user password supplied"),
            "{err}"
        );
        // No source: error names every remedy, never a secret.
        let err = resolve(None, false, None, &mut empty).expect_err("missing secret must fail");
        let msg = err.to_string();
        assert!(msg.contains("--user-password-stdin"), "{msg}");
        assert!(msg.contains("RAZORPDF_USER_PASSWORD"), "{msg}");
        assert!(msg.contains("--user-password"), "{msg}");
        // EOF on stdin is an error, not an empty password.
        let err = resolve(None, true, None, &mut empty).expect_err("stdin EOF must fail");
        assert!(
            err.to_string().contains("no user password on stdin"),
            "{err}"
        );
    }

    #[test]
    fn stdin_and_env_secrets_encrypt_and_round_trip_d26() {
        let dir = std::env::temp_dir();
        let stamp = format!("{}-{}", std::process::id(), "d26cli");
        let src = dir.join(format!("razorpdf-{stamp}-src.pdf"));
        let enc = dir.join(format!("razorpdf-{stamp}-enc.pdf"));
        let dec = dir.join(format!("razorpdf-{stamp}-dec.pdf"));
        std::fs::write(&src, razorpdf_core::test_fixtures::single_col_clean_pdf())
            .expect("write src");

        // User from stdin, owner from env: encrypt + decrypt round-trip.
        let mut input = Cursor::new("stdin-user-pw\n");
        let user = resolve(None, true, None, &mut input).expect("user from stdin");
        let mut empty = Cursor::new("");
        let owner = resolve(None, false, Some("env-owner-pw".to_string()), &mut empty)
            .expect("owner from env");
        razorpdf_edit::encrypt(&src, &enc, &user, &owner).expect("encrypt via resolved secrets");
        razorpdf_edit::decrypt(&enc, &dec, &user).expect("decrypt round-trip");
        let dec_bytes = std::fs::read(&dec).expect("read decrypted");
        assert!(
            dec_bytes.starts_with(b"%PDF"),
            "D26: decrypted output must be a PDF"
        );

        // Empty line via stdin resolves to "" and the library rejects it
        // with the typed empty-password error (no output written).
        let mut blank = Cursor::new("\n");
        let blank_pw = resolve(None, true, None, &mut blank).expect("blank line resolves");
        assert_eq!(blank_pw, "");
        let enc2 = dir.join(format!("razorpdf-{stamp}-enc2.pdf"));
        let _ = std::fs::remove_file(&enc2);
        let err = razorpdf_edit::encrypt(&src, &enc2, &blank_pw, &owner)
            .expect_err("empty user password must be rejected");
        assert!(
            err.to_string().contains("empty"),
            "D26: typed error must name the cause: {err}"
        );
        assert!(!enc2.exists(), "D26: no output on empty-password rejection");

        for p in [&src, &enc, &dec] {
            let _ = std::fs::remove_file(p);
        }
    }

    fn parse_encrypt(args: &[&str]) -> EncryptArgs {
        let mut argv = vec!["razorpdf", "encrypt", "in.pdf", "-o", "out.pdf"];
        argv.extend_from_slice(args);
        let cli = Cli::try_parse_from(argv).expect("real clap parse of encrypt args");
        match cli.command {
            Some(Commands::Encrypt(a)) => a,
            _ => panic!("expected the encrypt subcommand"),
        }
    }

    #[test]
    fn encrypt_password_precedence_via_real_parser_and_env_n13() {
        // One sequential test owns the process env for its duration.
        let prev_user = std::env::var("RAZORPDF_USER_PASSWORD").ok();
        let prev_owner = std::env::var("RAZORPDF_OWNER_PASSWORD").ok();
        let restore = |prev_user: &Option<String>, prev_owner: &Option<String>| {
            match prev_user {
                Some(v) => std::env::set_var("RAZORPDF_USER_PASSWORD", v),
                None => std::env::remove_var("RAZORPDF_USER_PASSWORD"),
            }
            match prev_owner {
                Some(v) => std::env::set_var("RAZORPDF_OWNER_PASSWORD", v),
                None => std::env::remove_var("RAZORPDF_OWNER_PASSWORD"),
            }
        };

        // (1) Env set + flags given -> the flag values win.
        std::env::set_var("RAZORPDF_USER_PASSWORD", "env-user");
        std::env::set_var("RAZORPDF_OWNER_PASSWORD", "env-owner");
        let a = parse_encrypt(&[
            "--user-password",
            "flag-user",
            "--owner-password",
            "flag-owner",
        ]);
        let mut empty = Cursor::new("");
        let (user, owner) =
            resolve_encrypt_passwords(&a, &mut empty).expect("flags resolve over env");
        assert_eq!(user, "flag-user", "N13: flag must beat env (user)");
        assert_eq!(owner, "flag-owner", "N13: flag must beat env (owner)");

        // (2) Empty env + flags -> flags used (empty env is unset).
        std::env::set_var("RAZORPDF_USER_PASSWORD", "");
        std::env::set_var("RAZORPDF_OWNER_PASSWORD", "");
        let a = parse_encrypt(&[
            "--user-password",
            "flag-user",
            "--owner-password",
            "flag-owner",
        ]);
        let mut empty = Cursor::new("");
        let (user, owner) =
            resolve_encrypt_passwords(&a, &mut empty).expect("empty env falls through to flags");
        assert_eq!(
            user, "flag-user",
            "N13: empty env must not shadow the flag (user)"
        );
        assert_eq!(
            owner, "flag-owner",
            "N13: empty env must not shadow the flag (owner)"
        );

        // (3) Empty env alone for owner -> unset, so owner defaults to
        // the user password instead of resolving to "".
        let a = parse_encrypt(&["--user-password", "flag-user"]);
        let mut empty = Cursor::new("");
        let (user, owner) =
            resolve_encrypt_passwords(&a, &mut empty).expect("owner defaults to user");
        assert_eq!(user, "flag-user");
        assert_eq!(
            owner, "flag-user",
            "N13: empty owner env must default to user"
        );

        // (4) Stdin beats env (and, at the helper level above, the flag).
        std::env::set_var("RAZORPDF_USER_PASSWORD", "env-user");
        std::env::set_var("RAZORPDF_OWNER_PASSWORD", "env-owner");
        let a = parse_encrypt(&["--user-password-stdin", "--owner-password-stdin"]);
        let mut input = Cursor::new("stdin-user\nstdin-owner\n");
        let (user, owner) = resolve_encrypt_passwords(&a, &mut input).expect("stdin wins over env");
        assert_eq!(user, "stdin-user", "N13: stdin must beat env (user)");
        assert_eq!(owner, "stdin-owner", "N13: stdin must beat env (owner)");

        restore(&prev_user, &prev_owner);
    }
}
