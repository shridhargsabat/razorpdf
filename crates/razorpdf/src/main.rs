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
    /// User password for the encrypted PDF (never echoed).
    #[arg(long, required = true)]
    user_password: String,
    /// Owner password (never echoed; defaults to the user password).
    #[arg(long)]
    owner_password: Option<String>,
}

#[derive(clap::Args)]
struct DecryptArgs {
    /// Input (encrypted) PDF path.
    input: std::path::PathBuf,
    /// Decrypted output PDF path.
    #[arg(short, long)]
    output: std::path::PathBuf,
    /// User or owner password (never echoed).
    #[arg(long, required = true)]
    password: String,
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
        Some(Commands::Encrypt(a)) => commands::encrypt(
            &a.input,
            &a.output,
            &a.user_password,
            a.owner_password.as_deref().unwrap_or(&a.user_password),
        ),
        Some(Commands::Decrypt(a)) => commands::decrypt(&a.input, &a.output, &a.password),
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
