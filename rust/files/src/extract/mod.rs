//! Unprivileged extractor sidecar protocol and document parsers (FR-FILE-16,
//! FR-RAG-08/10/11/12).
//!
//! The broker sends file bytes over a Unix socket to the extractor container
//! (same image, no data mounts, dropped capabilities, CPU/memory limits). The
//! extractor enforces size, page, pixel, decompression-ratio, time and output
//! limits. Hostile documents are never parsed by the root broker.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::index::{classify_path, ExtractKind, ExtractLimits};

/// Default Unix socket shared between the broker and the extractor sidecar.
pub const DEFAULT_SOCKET: &str = "/run/naslos-extract/extract.sock";
/// Maximum JSON control frame accepted for a request.
const MAX_JSON_FRAME: usize = 64 * 1024;
/// Maximum JSON response frame (extracted text up to 4 MiB, JSON-escaped).
const MAX_RESPONSE_FRAME: usize = 32 * 1024 * 1024;
/// Hard cap on file bytes read by the extractor (1 GiB, also settings max).
const MAX_INPUT_BYTES: usize = 1024 * 1024 * 1024;
/// Timeout for each frame header/JSON/body read on the extractor socket.
const FRAME_IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum concurrent connections reading frames or waiting for the extractor.
const MAX_EXTRACTOR_CONNECTIONS: usize = 8;

/// Clamp caller-requested limits against the hard server ceilings so a broker
/// request can never raise page/pixel/ratio/time/size limits above the sidecar
/// policy.
pub fn clamp_limits(requested: &ExtractLimits, ceiling: &ExtractLimits) -> ExtractLimits {
    ExtractLimits {
        max_file_bytes: requested.max_file_bytes.min(ceiling.max_file_bytes),
        max_pages: requested.max_pages.min(ceiling.max_pages),
        max_pixels: requested.max_pixels.min(ceiling.max_pixels),
        max_decompression_ratio: requested
            .max_decompression_ratio
            .min(ceiling.max_decompression_ratio),
        timeout_ms: requested.timeout_ms.min(ceiling.timeout_ms),
        max_output_bytes: requested.max_output_bytes.min(ceiling.max_output_bytes),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExtractRequest {
    /// Relative file name (used for extension classification).
    pub name: String,
    #[serde(default)]
    pub ocr_languages: Vec<String>,
    #[serde(default)]
    pub limits: ExtractLimits,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExtractResponse {
    pub ok: bool,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub pages: Option<u32>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub languages: Option<String>,
}

impl ExtractResponse {
    fn failure(kind: &str, reason: &str, error: impl Into<String>) -> Self {
        Self {
            ok: false,
            kind: kind.to_string(),
            text: None,
            pages: None,
            truncated: false,
            reason: Some(reason.to_string()),
            error: Some(error.into()),
            languages: None,
        }
    }
}

/// External tools used for PDF/OCR extraction. Tests can substitute fake
/// binaries; production uses the Debian package commands on PATH.
#[derive(Debug, Clone)]
pub struct ExtractorTools {
    pub tesseract: String,
    pub pdftotext: String,
    pub pdftoppm: String,
    pub pdfinfo: String,
}

impl Default for ExtractorTools {
    fn default() -> Self {
        Self {
            tesseract: "tesseract".into(),
            pdftotext: "pdftotext".into(),
            pdftoppm: "pdftoppm".into(),
            pdfinfo: "pdfinfo".into(),
        }
    }
}

/// Connect to the extractor socket and extract one file with a transport
/// timeout. `Ok(response)` includes extractor-level failures (the file is
/// recorded as failed with the reason); `Err` is a sidecar outage/timeout.
pub struct ExtractorClient {
    socket: PathBuf,
    timeout: Duration,
}

impl ExtractorClient {
    pub fn new(socket: PathBuf, timeout: Duration) -> Self {
        Self { socket, timeout }
    }

    pub fn from_env() -> Self {
        let socket = std::env::var("EXTRACTOR_SOCKET")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET));
        let timeout_ms = std::env::var("EXTRACTOR_CLIENT_TIMEOUT_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(90_000);
        Self::new(socket, Duration::from_millis(timeout_ms))
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Send the request frame and bytes, then read the response frame.
    pub async fn extract(
        &self,
        request: &ExtractRequest,
        bytes: Vec<u8>,
    ) -> Result<ExtractResponse, String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        if bytes.len() > MAX_INPUT_BYTES {
            return Err("file is too large to send to the extractor".to_string());
        }
        let json =
            serde_json::to_vec(request).map_err(|e| format!("encoding extraction request: {e}"))?;
        if json.len() > MAX_JSON_FRAME {
            return Err("extraction request is too large".to_string());
        }
        let deadline = tokio::time::Instant::now() + self.timeout;
        let mut stream =
            tokio::time::timeout_at(deadline, tokio::net::UnixStream::connect(&self.socket))
                .await
                .map_err(|_| "extractor sidecar connection timed out".to_string())?
                .map_err(|e| format!("extractor sidecar unavailable: {e}"))?;
        let mut frame = Vec::with_capacity(8 + json.len());
        frame.extend_from_slice(&(json.len() as u32).to_be_bytes());
        frame.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        frame.extend_from_slice(&json);
        tokio::time::timeout_at(deadline, stream.write_all(&frame))
            .await
            .map_err(|_| "extractor sidecar request timed out".to_string())?
            .map_err(|e| format!("writing extraction request: {e}"))?;
        tokio::time::timeout_at(deadline, stream.write_all(&bytes))
            .await
            .map_err(|_| "extractor sidecar request timed out".to_string())?
            .map_err(|e| format!("writing extraction bytes: {e}"))?;
        let mut len_buf = [0u8; 4];
        tokio::time::timeout_at(deadline, stream.read_exact(&mut len_buf))
            .await
            .map_err(|_| "extractor sidecar response timed out".to_string())?
            .map_err(|e| format!("reading extraction response: {e}"))?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 || len > MAX_RESPONSE_FRAME {
            return Err("extractor sidecar returned an invalid response frame".to_string());
        }
        let mut response = vec![0u8; len];
        tokio::time::timeout_at(deadline, stream.read_exact(&mut response))
            .await
            .map_err(|_| "extractor sidecar response timed out".to_string())?
            .map_err(|e| format!("reading extraction response: {e}"))?;
        serde_json::from_slice(&response).map_err(|e| format!("decoding extraction response: {e}"))
    }
}

/// Run the extractor sidecar server on a Unix socket until the process ends.
pub async fn run_extractor_server(socket_path: &Path) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            anyhow::anyhow!("creating extractor socket dir {}: {e}", parent.display())
        })?;
    }
    if socket_path.exists() {
        let _ = std::fs::remove_file(socket_path);
    }
    let listener = tokio::net::UnixListener::bind(socket_path)
        .map_err(|e| anyhow::anyhow!("binding extractor socket {}: {e}", socket_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o660));
    }
    tracing::info!("extractor sidecar listening on {}", socket_path.display());
    // Bound concurrency: one extraction at a time (CPU/memory limits are also
    // enforced by the container), while header framing is bounded separately so
    // a stalled client never holds the sole extraction permit.
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
    let connections = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_EXTRACTOR_CONNECTIONS));
    loop {
        // Bound accepted connections and spawned tasks before accepting the
        // next socket so the accept loop cannot queue unbounded work.
        let connection = connections.clone().acquire_owned().await?;
        let (mut stream, _) = listener.accept().await?;
        let semaphore = semaphore.clone();
        tokio::spawn(async move {
            let _connection = connection;
            let result = read_frame_and_extract(&mut stream, semaphore).await;
            let response = match result {
                Ok(response) => response,
                Err((kind, error)) => ExtractResponse::failure(&kind, "transport", error),
            };
            let Ok(json) = serde_json::to_vec(&response) else {
                return;
            };
            let len = json.len() as u32;
            let _ =
                tokio::time::timeout(FRAME_IO_TIMEOUT, stream.write_all(&len.to_be_bytes())).await;
            let _ = tokio::time::timeout(FRAME_IO_TIMEOUT, stream.write_all(&json)).await;
            let _ = stream.shutdown().await;
        });
    }
}

async fn read_frame_and_extract(
    stream: &mut tokio::net::UnixStream,
    extract_permits: std::sync::Arc<tokio::sync::Semaphore>,
) -> Result<ExtractResponse, (String, String)> {
    use tokio::io::AsyncReadExt;
    let mut header = [0u8; 8];
    tokio::time::timeout(FRAME_IO_TIMEOUT, stream.read_exact(&mut header))
        .await
        .map_err(|_| {
            (
                "unknown".to_string(),
                "timed out reading the request header".to_string(),
            )
        })?
        .map_err(|e| ("unknown".into(), format!("reading request header: {e}")))?;
    let json_len = u32::from_be_bytes(header[0..4].try_into().unwrap()) as usize;
    let data_len = u32::from_be_bytes(header[4..8].try_into().unwrap()) as usize;
    if json_len == 0 || json_len > MAX_JSON_FRAME {
        return Err(("unknown".into(), "invalid request frame".into()));
    }
    if data_len > MAX_INPUT_BYTES {
        return Err(("unknown".into(), "request body too large".into()));
    }
    let mut json = vec![0u8; json_len];
    tokio::time::timeout(FRAME_IO_TIMEOUT, stream.read_exact(&mut json))
        .await
        .map_err(|_| {
            (
                "unknown".to_string(),
                "timed out reading the request JSON".to_string(),
            )
        })?
        .map_err(|e| ("unknown".into(), format!("reading request JSON: {e}")))?;
    let mut request: ExtractRequest = serde_json::from_slice(&json)
        .map_err(|e| ("unknown".into(), format!("invalid extraction request: {e}")))?;
    request.limits = clamp_limits(&request.limits, &ExtractLimits::from_env());
    // Refuse an oversized body before allocating the declared buffer.
    if data_len as u64 > request.limits.max_file_bytes || data_len > MAX_INPUT_BYTES {
        return Err(("unknown".into(), "request body too large".into()));
    }
    // Acquire the extraction permit only after the header/JSON framing has
    // succeeded and the body size is validated.
    let permit = extract_permits.acquire_owned().await.map_err(|_| {
        (
            "unknown".to_string(),
            "extractor is shutting down".to_string(),
        )
    })?;
    let mut data = vec![0u8; data_len];
    tokio::time::timeout(FRAME_IO_TIMEOUT, stream.read_exact(&mut data))
        .await
        .map_err(|_| {
            (
                "unknown".to_string(),
                "timed out reading the request bytes".to_string(),
            )
        })?
        .map_err(|e| ("unknown".into(), format!("reading request bytes: {e}")))?;
    let timeout = Duration::from_millis(request.limits.timeout_ms.max(1));
    match tokio::time::timeout(
        timeout + Duration::from_millis(500),
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            extract_bytes(&request, &data, &ExtractorTools::default())
        }),
    )
    .await
    {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(e)) => Ok(ExtractResponse::failure(
            "unknown",
            "parse_error",
            format!("extractor worker failed: {e}"),
        )),
        Err(_) => Ok(ExtractResponse::failure(
            "unknown",
            "timeout",
            "extraction exceeded its time limit",
        )),
    }
}

/// Extract text directly (used by the sidecar server and unit tests).
pub fn extract_bytes(
    request: &ExtractRequest,
    data: &[u8],
    tools: &ExtractorTools,
) -> ExtractResponse {
    let kind = classify_path(&request.name);
    let kind_name = kind.as_str();
    if data.len() as u64 > request.limits.max_file_bytes {
        return ExtractResponse::failure(
            kind_name,
            "too_large",
            format!(
                "file is {} bytes, above the {} byte extraction limit",
                data.len(),
                request.limits.max_file_bytes
            ),
        );
    }
    if data.len() > MAX_INPUT_BYTES {
        return ExtractResponse::failure(kind_name, "too_large", "file is too large");
    }
    let started = Instant::now();
    let deadline = Duration::from_millis(request.limits.timeout_ms.max(1));
    let languages = normalized_languages(&request.ocr_languages);
    let outcome = match kind {
        ExtractKind::NameOnly => {
            return ExtractResponse {
                ok: true,
                kind: kind_name.to_string(),
                text: None,
                pages: None,
                truncated: false,
                reason: None,
                error: None,
                languages: None,
            };
        }
        ExtractKind::Text | ExtractKind::Markdown | ExtractKind::Code | ExtractKind::Csv => {
            Ok(decode_text(data, &request.limits))
        }
        ExtractKind::Html => Ok(Extracted::text(strip_html(&decode_plain(data)))),
        ExtractKind::Pdf => extract_pdf(data, request, tools, &languages, started, deadline),
        ExtractKind::Image => extract_image(data, request, tools, &languages, deadline),
        ExtractKind::Docx => extract_docx(data, request),
        ExtractKind::Xlsx => extract_xlsx(data, request),
        ExtractKind::Pptx => extract_pptx(data, request),
        ExtractKind::Odt | ExtractKind::Ods | ExtractKind::Odp => extract_odf(data, request, kind),
        ExtractKind::Epub => extract_epub(data, request),
    };
    match outcome {
        Ok(extracted) => {
            let pages = extracted.pages;
            let (text, truncated) =
                truncate_output(extracted.text, request.limits.max_output_bytes);
            let trimmed = text.trim().to_string();
            if trimmed.is_empty() {
                ExtractResponse::failure(kind_name, "empty", "no text could be extracted")
            } else {
                ExtractResponse {
                    ok: true,
                    kind: kind_name.to_string(),
                    text: Some(trimmed),
                    pages,
                    truncated,
                    reason: None,
                    error: None,
                    languages: if kind.is_ocr() || kind == ExtractKind::Pdf {
                        Some(languages.clone())
                    } else {
                        None
                    },
                }
            }
        }
        Err(failure) => ExtractResponse::failure(kind_name, failure.reason, failure.message),
    }
}

struct Extracted {
    text: String,
    pages: Option<u32>,
}

impl Extracted {
    fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            pages: None,
        }
    }
}

#[derive(Debug)]
struct ExtractFailure {
    reason: &'static str,
    message: String,
}

impl ExtractFailure {
    fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }
}

fn normalized_languages(requested: &[String]) -> String {
    let mut codes: Vec<String> = requested
        .iter()
        .map(|language| language.trim().to_ascii_lowercase())
        .filter(|language| {
            language.len() == 3
                && language.chars().all(|c| c.is_ascii_lowercase())
                && matches!(
                    language.as_str(),
                    "eng" | "ukr" | "fra" | "deu" | "spa" | "ita" | "por" | "pol" | "nld"
                )
        })
        .collect();
    if codes.is_empty() {
        codes.push("eng".to_string());
    }
    codes.sort();
    codes.dedup();
    codes.join("+")
}

fn decode_plain(data: &[u8]) -> String {
    String::from_utf8_lossy(data).replace('\0', "")
}

fn decode_text(data: &[u8], limits: &ExtractLimits) -> Extracted {
    let mut text = decode_plain(data);
    if text.len() > limits.max_output_bytes.saturating_mul(4) {
        text = text.chars().take(limits.max_output_bytes).collect();
    }
    Extracted::text(text)
}

fn truncate_output(mut text: String, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    (text, true)
}

/// Strip HTML tags/script/style and decode common entities (no DOM needed).
fn strip_html(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let mut out = String::new();
    let mut i = 0usize;
    let mut in_tag = false;
    let mut skip_until: Option<&'static str> = None;
    while i < bytes.len() {
        if let Some(close) = skip_until {
            if lower[i..].starts_with(close) {
                i += close.len();
                skip_until = None;
            } else {
                let ch = input[i..].chars().next().unwrap_or('\u{fffd}');
                i += ch.len_utf8();
            }
            continue;
        }
        if !in_tag {
            if lower[i..].starts_with("<script") {
                skip_until = Some("</script>");
                i += 7;
                continue;
            }
            if lower[i..].starts_with("<style") {
                skip_until = Some("</style>");
                i += 6;
                continue;
            }
            if bytes[i] == b'<' {
                // Preserve a line break for block tags.
                if lower[i..].starts_with("<br")
                    || lower[i..].starts_with("</p")
                    || lower[i..].starts_with("</div")
                    || lower[i..].starts_with("</li")
                    || lower[i..].starts_with("</tr")
                    || lower[i..].starts_with("</h")
                {
                    out.push('\n');
                }
                in_tag = true;
                i += 1;
                continue;
            }
            let ch = input[i..].chars().next().unwrap_or('\u{fffd}');
            out.push(ch);
            i += ch.len_utf8();
        } else if bytes[i] == b'>' {
            in_tag = false;
            out.push(' ');
            i += 1;
        } else {
            i += 1;
        }
    }
    out = out
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'");
    let mut normalized = String::new();
    for line in out.lines() {
        let joined = line.split_whitespace().collect::<Vec<_>>().join(" ");
        normalized.push_str(&joined);
        normalized.push('\n');
    }
    collapse_blank_lines(&normalized)
}

fn collapse_blank_lines(input: &str) -> String {
    let mut out = String::new();
    let mut blank = 0usize;
    for line in input.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(trimmed);
        out.push('\n');
    }
    out.trim().to_string()
}

// ---------------------------------------------------------------------------
// PDF + OCR
// ---------------------------------------------------------------------------

struct ToolResult {
    stdout: Vec<u8>,
    timed_out: bool,
    success: bool,
}

fn run_tool(
    program: &str,
    args: &[String],
    deadline: Duration,
    max_output: usize,
) -> Result<ToolResult, ExtractFailure> {
    let started = Instant::now();
    let mut child = {
        let mut attempt = 0;
        loop {
            match Command::new(program)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => break child,
                // ETXTBSY can race in multi-threaded test processes that write
                // temporary fake tools immediately before executing them.
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && attempt < 10 => {
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    return Err(ExtractFailure::new(
                        "tool_unavailable",
                        format!("starting {program}: {e}"),
                    ))
                }
            }
        }
    };
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ExtractFailure::new("parse_error", "capturing tool stdout"))?;
    let reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stdout
            .take((max_output as u64).saturating_add(1))
            .read_to_end(&mut buffer);
        buffer
    });
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break,
        }
    }
    let status = child.wait().ok();
    let stdout = reader.join().unwrap_or_default();
    Ok(ToolResult {
        stdout,
        timed_out,
        success: status.map(|s| s.success()).unwrap_or(false),
    })
}

fn temp_dir() -> Result<PathBuf, ExtractFailure> {
    let base = std::env::temp_dir();
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|e| {
        ExtractFailure::new(
            "parse_error",
            format!("generating extract temp dir name: {e}"),
        )
    })?;
    let name = format!(
        "naslos-extract-{}-{}",
        std::process::id(),
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    );
    let dir = base.join(name);
    std::fs::create_dir(&dir).map_err(|e| {
        ExtractFailure::new("parse_error", format!("creating extract temp dir: {e}"))
    })?;
    Ok(dir)
}

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn extract_pdf(
    data: &[u8],
    request: &ExtractRequest,
    tools: &ExtractorTools,
    languages: &str,
    started: Instant,
    deadline: Duration,
) -> Result<Extracted, ExtractFailure> {
    let dir = TempDir(temp_dir()?);
    let pdf_path = dir.0.join("input.pdf");
    std::fs::write(&pdf_path, data)
        .map_err(|e| ExtractFailure::new("parse_error", format!("writing PDF temp file: {e}")))?;
    let map = |err: ExtractFailure| err;

    let info = run_tool(
        &tools.pdfinfo,
        &[pdf_path.to_string_lossy().into_owned()],
        remaining(deadline, started),
        64 * 1024,
    )
    .map_err(map)?;
    if info.timed_out {
        return Err(ExtractFailure::new("timeout", "PDF inspection timed out"));
    }
    let info_text = String::from_utf8_lossy(&info.stdout);
    let pages = info_text
        .lines()
        .find_map(|line| {
            line.strip_prefix("Pages:")
                .and_then(|v| v.trim().parse::<u32>().ok())
        })
        .unwrap_or(0);
    if pages > request.limits.max_pages {
        return Err(ExtractFailure::new(
            "too_many_pages",
            format!(
                "PDF has {pages} pages, above the {} page limit",
                request.limits.max_pages
            ),
        ));
    }
    let remaining_time = remaining(deadline, started);
    if remaining_time.is_zero() {
        return Err(ExtractFailure::new("timeout", "PDF extraction timed out"));
    }
    let text_result = run_tool(
        &tools.pdftotext,
        &[
            "-layout".to_string(),
            "-q".to_string(),
            pdf_path.to_string_lossy().into_owned(),
            "-".to_string(),
        ],
        remaining_time,
        request.limits.max_output_bytes,
    )?;
    if text_result.timed_out {
        return Err(ExtractFailure::new(
            "timeout",
            "PDF text extraction timed out",
        ));
    }
    let text = String::from_utf8_lossy(&text_result.stdout).to_string();
    if text.chars().filter(|c| !c.is_whitespace()).count() >= 16 {
        return Ok(Extracted {
            text,
            pages: Some(pages),
        });
    }
    if pages == 0 {
        return Err(ExtractFailure::new(
            "parse_error",
            "PDF has no readable pages for text layer or OCR",
        ));
    }
    // No text layer: OCR each page as an image under the page/pixel/time limits.
    let mut ocr_text = String::new();
    let max_pages = pages.min(request.limits.max_pages);
    for page in 1..=max_pages {
        if started.elapsed() >= deadline {
            return Err(ExtractFailure::new("timeout", "PDF OCR timed out"));
        }
        let prefix = dir.0.join(format!("page-{page}"));
        let render = run_tool(
            &tools.pdftoppm,
            &[
                "-png".to_string(),
                "-singlefile".to_string(),
                "-r".to_string(),
                "150".to_string(),
                "-scale-to".to_string(),
                pixel_scale_for(request.limits.max_pixels),
                "-f".to_string(),
                page.to_string(),
                "-l".to_string(),
                page.to_string(),
                pdf_path.to_string_lossy().into_owned(),
                prefix.to_string_lossy().into_owned(),
            ],
            remaining(deadline, started),
            request.limits.max_output_bytes,
        )?;
        if render.timed_out {
            return Err(ExtractFailure::new("timeout", "PDF page render timed out"));
        }
        let image_path = dir.0.join(format!("page-{page}.png"));
        if !image_path.exists() {
            // No rendered page (encrypted/corrupt); treat as empty page.
            continue;
        }
        let page_text = ocr_file(&image_path, tools, languages, request, started, deadline);
        let _ = std::fs::remove_file(&image_path);
        let page_text = page_text?;
        ocr_text.push_str(&page_text);
        ocr_text.push('\n');
        if ocr_text.len() > request.limits.max_output_bytes {
            break;
        }
    }
    Ok(Extracted {
        text: ocr_text,
        pages: Some(pages),
    })
}

fn pixel_scale_for(max_pixels: u64) -> String {
    let side = (max_pixels.max(1_000_000) as f64).sqrt().round() as u64;
    side.clamp(512, 8000).to_string()
}

fn remaining(deadline: Duration, started: Instant) -> Duration {
    deadline.saturating_sub(started.elapsed())
}

fn extract_image(
    data: &[u8],
    request: &ExtractRequest,
    tools: &ExtractorTools,
    languages: &str,
    deadline: Duration,
) -> Result<Extracted, ExtractFailure> {
    let started = Instant::now();
    let Some((width, height)) = image_dimensions(data) else {
        return Err(ExtractFailure::new(
            "parse_error",
            "image dimensions could not be determined; refusing OCR",
        ));
    };
    let pixels = width.saturating_mul(height);
    if pixels > request.limits.max_pixels {
        return Err(ExtractFailure::new(
            "too_many_pixels",
            format!(
                "image is {width}x{height} ({pixels} pixels), above the {} pixel limit",
                request.limits.max_pixels
            ),
        ));
    }
    let dir = TempDir(temp_dir()?);
    let ext = request
        .name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .filter(|ext| ext.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or_else(|| "img".to_string());
    let path = dir.0.join(format!("input.{ext}"));
    std::fs::write(&path, data)
        .map_err(|e| ExtractFailure::new("parse_error", format!("writing image temp file: {e}")))?;
    let text = ocr_file(&path, tools, languages, request, started, deadline)?;
    Ok(Extracted::text(text))
}

fn ocr_file(
    path: &Path,
    tools: &ExtractorTools,
    languages: &str,
    request: &ExtractRequest,
    started: Instant,
    deadline: Duration,
) -> Result<String, ExtractFailure> {
    let remaining_time = remaining(deadline, started);
    if remaining_time.is_zero() {
        return Err(ExtractFailure::new("timeout", "OCR timed out"));
    }
    let result = run_tool(
        &tools.tesseract,
        &[
            path.to_string_lossy().into_owned(),
            "stdout".to_string(),
            "-l".to_string(),
            languages.to_string(),
        ],
        remaining_time,
        request.limits.max_output_bytes,
    )?;
    if result.timed_out {
        return Err(ExtractFailure::new("timeout", "OCR timed out"));
    }
    if !result.success {
        return Err(ExtractFailure::new(
            "ocr_failed",
            "Tesseract could not read the image",
        ));
    }
    Ok(String::from_utf8_lossy(&result.stdout).to_string())
}

fn read_tiff_u16(data: &[u8], offset: usize, little: bool) -> Option<u16> {
    let bytes: [u8; 2] = data.get(offset..offset + 2)?.try_into().ok()?;
    Some(if little {
        u16::from_le_bytes(bytes)
    } else {
        u16::from_be_bytes(bytes)
    })
}

fn read_tiff_u32(data: &[u8], offset: usize, little: bool) -> Option<u32> {
    let bytes: [u8; 4] = data.get(offset..offset + 4)?.try_into().ok()?;
    Some(if little {
        u32::from_le_bytes(bytes)
    } else {
        u32::from_be_bytes(bytes)
    })
}

/// Parse the first IFD's ImageWidth/ImageLength (classic TIFF, little/big
/// endian) so the pixel guard also covers TIFF files.
fn tiff_dimensions(data: &[u8]) -> Option<(u64, u64)> {
    if data.len() < 8 {
        return None;
    }
    let little = match &data[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    if read_tiff_u16(data, 2, little)? != 42 {
        return None;
    }
    let ifd = read_tiff_u32(data, 4, little)? as usize;
    let count = read_tiff_u16(data, ifd, little)? as usize;
    let entries = ifd.checked_add(2)?;
    let mut width = None;
    let mut height = None;
    for index in 0..count {
        let base = entries.checked_add(index.checked_mul(12)?)?;
        if base.checked_add(12)? > data.len() {
            return None;
        }
        let tag = read_tiff_u16(data, base, little)?;
        let field_type = read_tiff_u16(data, base + 2, little)?;
        let count = read_tiff_u32(data, base + 4, little)?;
        if count == 0 {
            continue;
        }
        let value = match field_type {
            3 => u64::from(read_tiff_u16(data, base + 8, little)?),
            4 => u64::from(read_tiff_u32(data, base + 8, little)?),
            _ => continue,
        };
        match tag {
            256 => width = Some(value),
            257 => height = Some(value),
            _ => {}
        }
    }
    Some((width?, height?))
}

/// Parse raster image dimensions from PNG/JPEG/GIF/BMP/WebP/TIFF headers.
pub fn image_dimensions(data: &[u8]) -> Option<(u64, u64)> {
    if data.len() >= 24 && data.starts_with(b"\x89PNG\r\n\x1a\n") {
        let w = u32::from_be_bytes(data[16..20].try_into().ok()?);
        let h = u32::from_be_bytes(data[20..24].try_into().ok()?);
        return Some((u64::from(w), u64::from(h)));
    }
    if data.len() >= 10 && (data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a")) {
        let w = u16::from_le_bytes(data[6..8].try_into().ok()?);
        let h = u16::from_le_bytes(data[8..10].try_into().ok()?);
        return Some((u64::from(w), u64::from(h)));
    }
    if data.len() >= 26 && data.starts_with(b"BM") {
        let w = i32::from_le_bytes(data[18..22].try_into().ok()?).unsigned_abs();
        let h = i32::from_le_bytes(data[22..26].try_into().ok()?).unsigned_abs();
        return Some((u64::from(w), u64::from(h)));
    }
    if data.len() >= 4 && data.starts_with(b"\xff\xd8") {
        let mut i = 2usize;
        while i + 9 < data.len() {
            if data[i] != 0xff {
                i += 1;
                continue;
            }
            let marker = data[i + 1];
            if matches!(marker, 0xd8 | 0x01 | 0xd0..=0xd7) {
                i += 2;
                continue;
            }
            let len = u16::from_be_bytes(data[i + 2..i + 4].try_into().ok()?) as usize;
            if len < 2 {
                return None;
            }
            if matches!(
                marker,
                0xc0 | 0xc1
                    | 0xc2
                    | 0xc3
                    | 0xc5
                    | 0xc6
                    | 0xc7
                    | 0xc9
                    | 0xca
                    | 0xcb
                    | 0xcd
                    | 0xce
                    | 0xcf
            ) && i + 9 <= data.len()
            {
                let h = u16::from_be_bytes(data[i + 5..i + 7].try_into().ok()?);
                let w = u16::from_be_bytes(data[i + 7..i + 9].try_into().ok()?);
                return Some((u64::from(w), u64::from(h)));
            }
            i += 2 + len;
        }
    }
    if data.len() >= 8 && (data.starts_with(b"II*\0") || data.starts_with(b"MM\0*")) {
        return tiff_dimensions(data);
    }
    if data.len() >= 30 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        let chunk = &data[12..16];
        if chunk == b"VP8X" && data.len() >= 30 {
            let w = 1 + (u32::from_le_bytes([data[24], data[25], data[26], 0]));
            let h = 1 + (u32::from_le_bytes([data[27], data[28], data[29], 0]));
            return Some((u64::from(w), u64::from(h)));
        }
        if chunk == b"VP8 " && data.len() >= 30 {
            let w = u16::from_le_bytes([data[26], data[27]]) & 0x3fff;
            let h = u16::from_le_bytes([data[28], data[29]]) & 0x3fff;
            return Some((u64::from(w), u64::from(h)));
        }
        if chunk == b"VP8L" && data.len() >= 25 {
            let bits = u32::from_le_bytes(data[21..25].try_into().ok()?);
            let w = (bits & 0x3fff) + 1;
            let h = ((bits >> 14) & 0x3fff) + 1;
            return Some((u64::from(w), u64::from(h)));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// ZIP container formats (OOXML, ODF, EPUB)
// ---------------------------------------------------------------------------

const MAX_ZIP_ENTRIES: usize = 4096;

struct ZipBudget {
    remaining_bytes: u64,
    max_ratio: u32,
    deadline: Duration,
    started: Instant,
    entries: usize,
}

impl ZipBudget {
    fn new(request: &ExtractRequest, started: Instant) -> Self {
        let cap = (request.limits.max_output_bytes as u64)
            .saturating_mul(8)
            .max(64 * 1024 * 1024);
        Self {
            remaining_bytes: cap,
            max_ratio: request.limits.max_decompression_ratio.max(1),
            deadline: Duration::from_millis(request.limits.timeout_ms.max(1)),
            started,
            entries: 0,
        }
    }

    fn check_entry(
        &mut self,
        name: &str,
        compressed: u64,
        size: u64,
    ) -> Result<bool, ExtractFailure> {
        self.entries += 1;
        if self.entries > MAX_ZIP_ENTRIES {
            return Err(ExtractFailure::new(
                "too_many_entries",
                "archive has too many entries",
            ));
        }
        if self.started.elapsed() >= self.deadline {
            return Err(ExtractFailure::new(
                "timeout",
                "archive extraction timed out",
            ));
        }
        if name.starts_with('/') || name.split('/').any(|part| part == "..") {
            return Ok(false);
        }
        let allowed = compressed.saturating_mul(u64::from(self.max_ratio).max(1));
        if size > allowed {
            return Err(ExtractFailure::new(
                "decompression_ratio",
                format!(
                    "entry {name} exceeds the {}:1 decompression ratio limit",
                    self.max_ratio
                ),
            ));
        }
        if size > self.remaining_bytes {
            return Err(ExtractFailure::new(
                "output_limit",
                "archive expands beyond the decompression limit",
            ));
        }
        self.remaining_bytes -= size;
        Ok(true)
    }
}

fn read_zip_entry(
    archive: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>,
    index: usize,
    budget: &mut ZipBudget,
    max_bytes: usize,
) -> Result<Option<String>, ExtractFailure> {
    let mut file = archive
        .by_index(index)
        .map_err(|e| ExtractFailure::new("parse_error", format!("reading archive entry: {e}")))?;
    let name = file.name().map(|n| n.to_string()).unwrap_or_default();
    let compressed = file.compressed_size();
    let size = file.size();
    if !budget.check_entry(&name, compressed, size)? {
        return Ok(None);
    }
    if size > max_bytes as u64 {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.read_to_end(&mut bytes).map_err(|e| {
        ExtractFailure::new("parse_error", format!("decompressing archive entry: {e}"))
    })?;
    Ok(Some(String::from_utf8_lossy(&bytes).to_string()))
}

fn open_zip(data: &[u8]) -> Result<zip::ZipArchive<std::io::Cursor<&[u8]>>, ExtractFailure> {
    zip::ZipArchive::new(std::io::Cursor::new(data))
        .map_err(|e| ExtractFailure::new("parse_error", format!("invalid zip document: {e}")))
}

fn zip_entries(
    archive: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>,
) -> Result<Vec<(usize, String)>, ExtractFailure> {
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(ExtractFailure::new(
            "too_many_entries",
            "archive has too many entries",
        ));
    }
    let mut entries = Vec::with_capacity(archive.len());
    for index in 0..archive.len() {
        let file = archive.by_index(index).map_err(|e| {
            ExtractFailure::new("parse_error", format!("reading archive entry: {e}"))
        })?;
        let name = file.name().map(|name| name.to_string()).map_err(|e| {
            ExtractFailure::new("parse_error", format!("reading archive entry name: {e}"))
        })?;
        entries.push((index, name));
    }
    Ok(entries)
}

/// Extract text from XML using simple element/paragraph rules.
fn append_entity(out: &mut String, name: &str) {
    match name {
        "amp" => out.push('&'),
        "lt" => out.push('<'),
        "gt" => out.push('>'),
        "quot" => out.push('"'),
        "apos" => out.push('\''),
        _ => {
            if let Some(hex) = name.strip_prefix("#x").or_else(|| name.strip_prefix("#X")) {
                if let Ok(code) = u32::from_str_radix(hex, 16) {
                    if let Some(ch) = char::from_u32(code) {
                        out.push(ch);
                    }
                }
            } else if let Some(dec) = name.strip_prefix('#') {
                if let Ok(code) = dec.parse::<u32>() {
                    if let Some(ch) = char::from_u32(code) {
                        out.push(ch);
                    }
                }
            }
        }
    }
}

fn xml_text_by_tags(xml: &str, collect_tags: &[&str], break_tags: &[&str]) -> String {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut out = String::new();
    let mut capture_depth = 0usize;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = e.name();
                let name: &str = name.as_ref();
                if collect_tags.contains(&name) {
                    capture_depth += 1;
                }
                if break_tags.contains(&name) {
                    out.push('\n');
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                let name: &str = name.as_ref();
                if break_tags.contains(&name) {
                    out.push('\n');
                }
                if collect_tags.contains(&name) {
                    capture_depth = capture_depth.saturating_sub(1);
                }
            }
            Ok(Event::Empty(e)) => {
                let name = e.name();
                let name: &str = name.as_ref();
                if matches!(name, "w:tab" | "a:tab") {
                    out.push('\t');
                }
                if matches!(name, "w:br" | "a:br") {
                    out.push('\n');
                }
            }
            Ok(Event::Text(e)) => {
                if capture_depth > 0 {
                    out.push_str(e.as_ref());
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if capture_depth > 0 {
                    append_entity(&mut out, e.as_ref());
                }
            }
            Ok(Event::CData(e)) => {
                if capture_depth > 0 {
                    out.push_str(e.as_ref());
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                out.push_str(&format!("\n[parse warning: {e}]\n"));
                break;
            }
            _ => {}
        }
    }
    collapse_blank_lines(&out.replace('\0', ""))
}

fn extract_docx(data: &[u8], request: &ExtractRequest) -> Result<Extracted, ExtractFailure> {
    let started = Instant::now();
    let mut budget = ZipBudget::new(request, started);
    let mut archive = open_zip(data)?;
    let entries = zip_entries(&mut archive)?;
    let mut text = String::new();
    for (index, name) in &entries {
        if name == "word/document.xml"
            || (name.starts_with("word/header") && name.ends_with(".xml"))
            || (name.starts_with("word/footer") && name.ends_with(".xml"))
        {
            if let Some(xml) = read_zip_entry(&mut archive, *index, &mut budget, 32 * 1024 * 1024)?
            {
                let part = xml_text_by_tags(&xml, &["w:t"], &["w:p"]);
                text.push_str(&part);
                text.push('\n');
            }
        } else {
            let file = archive.by_index(*index).map_err(|e| {
                ExtractFailure::new("parse_error", format!("reading archive entry: {e}"))
            })?;
            let _ = budget.check_entry(name, file.compressed_size(), file.size())?;
        }
    }
    Ok(Extracted::text(text))
}

fn extract_xlsx(data: &[u8], request: &ExtractRequest) -> Result<Extracted, ExtractFailure> {
    let started = Instant::now();
    let mut budget = ZipBudget::new(request, started);
    let mut archive = open_zip(data)?;
    let entries = zip_entries(&mut archive)?;
    let mut shared: Vec<String> = Vec::new();
    for (index, name) in &entries {
        if name == "xl/sharedStrings.xml" {
            if let Some(xml) = read_zip_entry(&mut archive, *index, &mut budget, 32 * 1024 * 1024)?
            {
                shared = xlsx_shared_strings(&xml);
            }
        }
    }
    let mut text = String::new();
    for (index, name) in &entries {
        if name.starts_with("xl/worksheets/sheet") && name.ends_with(".xml") {
            if let Some(xml) = read_zip_entry(&mut archive, *index, &mut budget, 32 * 1024 * 1024)?
            {
                text.push_str(&xlsx_sheet_text(&xml, &shared));
                text.push('\n');
            }
        } else if name != "xl/sharedStrings.xml" {
            let file = archive.by_index(*index).map_err(|e| {
                ExtractFailure::new("parse_error", format!("reading archive entry: {e}"))
            })?;
            let _ = budget.check_entry(name, file.compressed_size(), file.size())?;
        }
    }
    Ok(Extracted::text(text))
}

fn xlsx_shared_strings(xml: &str) -> Vec<String> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut out = Vec::new();
    let mut current = String::new();
    let mut capture_depth = 0usize;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = e.name();
                let name: &str = name.as_ref();
                if name == "t" {
                    capture_depth += 1;
                } else if name == "si" {
                    current.clear();
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                let name: &str = name.as_ref();
                if name == "t" {
                    capture_depth = capture_depth.saturating_sub(1);
                } else if name == "si" {
                    out.push(std::mem::take(&mut current));
                }
            }
            Ok(Event::Text(e)) => {
                if capture_depth > 0 {
                    current.push_str(e.as_ref());
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if capture_depth > 0 {
                    append_entity(&mut current, e.as_ref());
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    out
}

#[allow(deprecated)]
fn xlsx_sheet_text(xml: &str, shared: &[String]) -> String {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut out = String::new();
    let mut cell_type = String::new();
    let mut capture = false;
    let mut value = String::new();
    let mut in_value = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = e.name();
                let name: &str = name.as_ref();
                if name == "c" {
                    cell_type = e
                        .attributes()
                        .flatten()
                        .find(|attr| attr.key.as_ref() == "t")
                        .and_then(|attr| attr.unescape_value().ok().map(|v| v.to_string()))
                        .unwrap_or_default();
                    value.clear();
                } else if name == "v" || name == "t" {
                    in_value = true;
                    capture = true;
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                let name: &str = name.as_ref();
                if name == "v" || name == "t" {
                    in_value = false;
                    capture = false;
                } else if name == "c" {
                    let cell = if cell_type == "s" {
                        value
                            .trim()
                            .parse::<usize>()
                            .ok()
                            .and_then(|index| shared.get(index))
                            .cloned()
                            .unwrap_or_default()
                    } else {
                        value.clone()
                    };
                    if !cell.trim().is_empty() {
                        out.push_str(cell.trim());
                        out.push('\t');
                    }
                    value.clear();
                } else if name == "row" {
                    out.push('\n');
                }
            }
            Ok(Event::Text(e)) => {
                if capture && in_value {
                    value.push_str(e.as_ref());
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if capture && in_value {
                    append_entity(&mut value, e.as_ref());
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    collapse_blank_lines(&out.replace("\t\n", "\n"))
}

fn extract_pptx(data: &[u8], request: &ExtractRequest) -> Result<Extracted, ExtractFailure> {
    let started = Instant::now();
    let mut budget = ZipBudget::new(request, started);
    let mut archive = open_zip(data)?;
    let entries = zip_entries(&mut archive)?;
    let mut slides: Vec<(usize, String)> = entries
        .iter()
        .filter(|(_, name)| name.starts_with("ppt/slides/slide") && name.ends_with(".xml"))
        .cloned()
        .collect();
    slides.sort_by(|a, b| a.1.cmp(&b.1));
    let mut text = String::new();
    for (index, name) in &entries {
        if name.starts_with("ppt/slides/slide") && name.ends_with(".xml") {
            let position = slides.iter().position(|(i, _)| i == index).unwrap_or(0);
            if let Some(xml) = read_zip_entry(&mut archive, *index, &mut budget, 32 * 1024 * 1024)?
            {
                let part = xml_text_by_tags(&xml, &["a:t"], &["a:p"]);
                text.push_str(&format!("\n--- Slide {} ---\n", position + 1));
                text.push_str(&part);
            }
        } else {
            let file = archive.by_index(*index).map_err(|e| {
                ExtractFailure::new("parse_error", format!("reading archive entry: {e}"))
            })?;
            let _ = budget.check_entry(name, file.compressed_size(), file.size())?;
        }
    }
    Ok(Extracted::text(text))
}

fn extract_odf(
    data: &[u8],
    request: &ExtractRequest,
    kind: ExtractKind,
) -> Result<Extracted, ExtractFailure> {
    let started = Instant::now();
    let mut budget = ZipBudget::new(request, started);
    let mut archive = open_zip(data)?;
    let entries = zip_entries(&mut archive)?;
    let mut text = String::new();
    for (index, name) in &entries {
        if name == "content.xml" {
            if let Some(xml) = read_zip_entry(&mut archive, *index, &mut budget, 32 * 1024 * 1024)?
            {
                let break_tags: &[&str] = match kind {
                    ExtractKind::Odt => &["text:p", "text:h"],
                    ExtractKind::Ods => &["table:table-row", "text:p"],
                    _ => &["draw:page", "text:p"],
                };
                text = xml_text_by_tags(
                    &xml,
                    &["text:p", "text:h", "text:span", "text:a"],
                    break_tags,
                );
            }
        } else {
            let file = archive.by_index(*index).map_err(|e| {
                ExtractFailure::new("parse_error", format!("reading archive entry: {e}"))
            })?;
            let _ = budget.check_entry(name, file.compressed_size(), file.size())?;
        }
    }
    Ok(Extracted::text(text))
}

fn extract_epub(data: &[u8], request: &ExtractRequest) -> Result<Extracted, ExtractFailure> {
    let started = Instant::now();
    let mut budget = ZipBudget::new(request, started);
    let mut archive = open_zip(data)?;
    let entries = zip_entries(&mut archive)?;
    let is_html =
        |name: &str| name.ends_with(".xhtml") || name.ends_with(".html") || name.ends_with(".htm");
    let mut html_entries: Vec<(usize, String)> = entries
        .iter()
        .filter(|(_, name)| is_html(name))
        .cloned()
        .collect();
    html_entries.sort_by(|a, b| a.1.cmp(&b.1));
    for (index, name) in &entries {
        if !is_html(name) {
            let file = archive.by_index(*index).map_err(|e| {
                ExtractFailure::new("parse_error", format!("reading archive entry: {e}"))
            })?;
            let _ = budget.check_entry(name, file.compressed_size(), file.size())?;
        }
    }
    let mut text = String::new();
    for (index, _) in html_entries {
        if let Some(html) = read_zip_entry(&mut archive, index, &mut budget, 8 * 1024 * 1024)? {
            text.push_str(&strip_html(&html));
            text.push_str("\n\n");
        }
        if text.len() > request.limits.max_output_bytes {
            break;
        }
    }
    Ok(Extracted::text(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(name: &str) -> ExtractRequest {
        ExtractRequest {
            name: name.into(),
            ocr_languages: vec!["eng".into()],
            limits: ExtractLimits::default(),
        }
    }

    fn zip_with(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write as _;
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            let options: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (name, bytes) in entries {
                writer.start_file(*name, options).unwrap();
                writer.write_all(bytes).unwrap();
            }
            writer.finish().unwrap();
        }
        cursor.into_inner()
    }

    fn fake_tools(dir: &std::path::Path, log: &std::path::Path) -> ExtractorTools {
        let script = |name: &str, body: &str| {
            let path = dir.join(name);
            let text = format!(
                "#!/bin/sh\necho \"$0 $*\" >> \"{}\"\n{body}\n",
                log.display()
            );
            std::fs::write(&path, text).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.to_string_lossy().into_owned()
        };
        ExtractorTools {
            tesseract: script("tesseract", "printf 'recognized text'"),
            pdftotext: script("pdftotext", "printf 'pdf text layer content here'"),
            pdftoppm: script(
                "pdftoppm",
                "last=''; for a in \"$@\"; do last=\"$a\"; done; printf 'png' > \"${last}.png\"",
            ),
            pdfinfo: script("pdfinfo", "printf 'Pages: 2\\n'"),
        }
    }

    #[test]
    fn text_html_csv_and_code_extract_under_output_limit() {
        let mut req = request("notes.md");
        req.limits.max_output_bytes = 10;
        let res = extract_bytes(
            &req,
            b"# Heading\nsome body text",
            &ExtractorTools::default(),
        );
        assert!(res.ok);
        assert!(res.truncated);
        assert!(res.text.unwrap().len() <= 10);

        let res = extract_bytes(
            &request("page.html"),
            b"<html><head><style>x{}</style><script>evil()</script></head><body><p>Hello &amp; <b>world</b></p></body></html>",
            &ExtractorTools::default(),
        );
        assert!(res.ok);
        let text = res.text.unwrap();
        assert!(text.contains("Hello & world"));
        assert!(!text.contains("evil"));
        assert!(!text.contains("x{}"));
        for name in ["data.csv", "main.rs", "plain.txt"] {
            let res = extract_bytes(&request(name), b"a,b\n1,2\n", &ExtractorTools::default());
            assert!(res.ok, "{name}: {res:?}");
        }
    }

    #[test]
    fn size_pixels_ratio_pages_and_time_guards_return_reasons() {
        let mut too_big = request("a.txt");
        too_big.limits.max_file_bytes = 4;
        let res = extract_bytes(&too_big, b"12345", &ExtractorTools::default());
        assert!(!res.ok);
        assert_eq!(res.reason.as_deref(), Some("too_large"));

        let mut png = vec![0u8; 24];
        png[0..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        png[16..20].copy_from_slice(&10_000u32.to_be_bytes());
        png[20..24].copy_from_slice(&10_000u32.to_be_bytes());
        let mut pixel_req = request("big.png");
        pixel_req.limits.max_pixels = 1_000_000;
        let res = extract_bytes(&pixel_req, &png, &ExtractorTools::default());
        assert_eq!(res.reason.as_deref(), Some("too_many_pixels"));

        // A zip with a high compression ratio entry is refused.
        let bomb = zip_with(&[("word/document.xml", &vec![b'A'; 2_000_000])]);
        let mut ratio_req = request("bomb.docx");
        ratio_req.limits.max_decompression_ratio = 2;
        let res = extract_bytes(&ratio_req, &bomb, &ExtractorTools::default());
        assert_eq!(res.reason.as_deref(), Some("decompression_ratio"));

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("tools.log");
        let tools = fake_tools(dir.path(), &log);
        let mut page_req = request("big.pdf");
        page_req.limits.max_pages = 1;
        let res = extract_bytes(&page_req, b"%PDF-1.4", &tools);
        assert_eq!(res.reason.as_deref(), Some("too_many_pages"));

        // A sleeping tool hits the time limit.
        let slow = dir.path().join("slow-tesseract");
        std::fs::write(&slow, "#!/bin/sh\nexec sleep 5\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut slow_tools = tools.clone();
        slow_tools.tesseract = slow.to_string_lossy().into_owned();
        let mut time_req = request("photo.png");
        time_req.limits.max_pixels = u64::MAX;
        time_req.limits.timeout_ms = 100;
        let res = extract_bytes(&time_req, &png, &slow_tools);
        assert_eq!(res.reason.as_deref(), Some("timeout"));
    }

    #[test]
    fn pdf_text_layer_and_ocr_fallback_use_languages() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("tools.log");
        let tools = fake_tools(dir.path(), &log);
        let mut req = request("doc.pdf");
        req.ocr_languages = vec!["ukr".into(), "eng".into(), "bogus".into()];
        let res = extract_bytes(&req, b"%PDF-1.4", &tools);
        assert!(res.ok, "{res:?}");
        assert!(res.text.unwrap().contains("pdf text layer"));
        let log_text = std::fs::read_to_string(&log).unwrap();
        assert!(log_text.contains("pdftotext"), "{log_text}");

        // No text layer: pdftotext returns nothing, OCR runs with eng+ukr.
        let no_text = dir.path().join("no-text-pdftotext");
        std::fs::write(&no_text, "#!/bin/sh\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&no_text, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut ocr_tools = tools.clone();
        ocr_tools.pdftotext = no_text.to_string_lossy().into_owned();
        let log2 = dir.path().join("tools2.log");
        let mut ocr_tools2 = fake_tools(dir.path(), &log2);
        ocr_tools2.pdftotext = ocr_tools.pdftotext.clone();
        let mut ocr_req = request("scan.pdf");
        ocr_req.ocr_languages = vec!["ukr".into(), "eng".into()];
        let res = extract_bytes(&ocr_req, b"%PDF-1.4", &ocr_tools2);
        assert!(res.ok, "{res:?}");
        assert_eq!(res.pages, Some(2));
        let log_text = std::fs::read_to_string(&log2).unwrap();
        assert!(log_text.contains("-l eng+ukr"), "{log_text}");
        assert!(log_text.contains("pdftoppm"), "{log_text}");
        assert!(log_text.contains("tesseract"), "{log_text}");
    }

    #[test]
    fn office_odf_and_epub_documents_extract_text() {
        let docx = zip_with(&[(
            "word/document.xml",
            b"<w:document><w:body><w:p><w:r><w:t>Hello DOCX</w:t></w:r></w:p><w:p><w:r><w:t>Second</w:t></w:r></w:p></w:body></w:document>",
        )]);
        let res = extract_bytes(&request("doc.docx"), &docx, &ExtractorTools::default());
        assert!(res.ok, "{res:?}");
        let text = res.text.unwrap();
        assert!(text.contains("Hello DOCX") && text.contains("Second"));

        let xlsx = zip_with(&[
            ("xl/sharedStrings.xml", b"<sst><si><t>Alpha</t></si><si><t>Beta</t></si></sst>"),
            ("xl/worksheets/sheet1.xml", b"<worksheet><sheetData><row><c t=\"s\"><v>0</v></c><c><v>42</v></c></row><row><c t=\"s\"><v>1</v></c></row></sheetData></worksheet>"),
        ]);
        let res = extract_bytes(&request("sheet.xlsx"), &xlsx, &ExtractorTools::default());
        assert!(res.ok, "{res:?}");
        let text = res.text.unwrap();
        assert!(text.contains("Alpha") && text.contains("42") && text.contains("Beta"));

        let pptx = zip_with(&[(
            "ppt/slides/slide1.xml",
            b"<p:sld><a:t>Slide Title</a:t></p:sld>",
        )]);
        let res = extract_bytes(&request("deck.pptx"), &pptx, &ExtractorTools::default());
        assert!(res.ok, "{res:?}");
        assert!(res.text.unwrap().contains("Slide Title"));

        let odt = zip_with(&[(
            "content.xml",
            b"<office:document><office:body><text:p>ODT paragraph</text:p></office:body></office:document>",
        )]);
        let res = extract_bytes(&request("doc.odt"), &odt, &ExtractorTools::default());
        assert!(res.ok, "{res:?}");
        assert!(res.text.unwrap().contains("ODT paragraph"));

        let epub = zip_with(&[
            ("mimetype", b"application/epub+zip"),
            (
                "OEBPS/ch1.xhtml",
                b"<html><body><h1>Chapter</h1><p>EPUB text</p></body></html>",
            ),
        ]);
        let res = extract_bytes(&request("book.epub"), &epub, &ExtractorTools::default());
        assert!(res.ok, "{res:?}");
        assert!(res.text.unwrap().contains("EPUB text"));
    }

    #[test]
    fn corrupt_documents_fail_with_a_reason_and_name_only_is_no_text() {
        let res = extract_bytes(
            &request("broken.docx"),
            b"not a zip",
            &ExtractorTools::default(),
        );
        assert!(!res.ok);
        assert_eq!(res.reason.as_deref(), Some("parse_error"));
        let res = extract_bytes(
            &request("thing.bin"),
            b"\x00\x01",
            &ExtractorTools::default(),
        );
        assert!(res.ok);
        assert!(res.text.is_none());
        assert_eq!(res.kind, "name");
    }

    #[test]
    fn html_and_epub_handle_non_ascii_inside_script_and_style() {
        let html = "<html><head><style>é body { content: 'ü'; }</style><script>const x = 'é';</script></head><body><p>Visible café</p></body></html>";
        let res = extract_bytes(
            &request("page.html"),
            html.as_bytes(),
            &ExtractorTools::default(),
        );
        assert!(res.ok, "{res:?}");
        let text = res.text.unwrap();
        assert!(text.contains("Visible café"), "{text}");
        assert!(!text.contains("const"), "{text}");
        assert!(!text.contains("content"), "{text}");
        let epub = zip_with(&[(
            "OEBPS/ch1.xhtml",
            b"<html><head><script>let s='\xc3\xa9';</script><style>p::before{content:'\xc3\xbc'}</style></head><body><p>Chapter text</p></body></html>",
        )]);
        let res = extract_bytes(&request("book.epub"), &epub, &ExtractorTools::default());
        assert!(res.ok, "{res:?}");
        assert!(res.text.unwrap().contains("Chapter text"));
    }

    #[test]
    fn odf_nested_spans_do_not_drop_the_rest_of_the_paragraph() {
        let odt = zip_with(&[(
            "content.xml",
            b"<office:document><office:body><text:p>Hello <text:span>world</text:span> and <text:a>more</text:a> again</text:p></office:body></office:document>",
        )]);
        let res = extract_bytes(&request("doc.odt"), &odt, &ExtractorTools::default());
        assert!(res.ok, "{res:?}");
        let text = res.text.unwrap();
        assert!(text.contains("Hello world and more again"), "{text}");
    }

    fn tiff_header(width: u16, height: u16) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"II");
        out.extend_from_slice(&42u16.to_le_bytes());
        out.extend_from_slice(&8u32.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        for (tag, value) in [(256u16, width), (257u16, height)] {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&3u16.to_le_bytes());
            out.extend_from_slice(&1u32.to_le_bytes());
            out.extend_from_slice(&value.to_le_bytes());
            out.extend_from_slice(&[0, 0]);
        }
        out.extend_from_slice(&0u32.to_le_bytes());
        out
    }

    #[test]
    fn tiff_pixel_guard_and_unknown_image_dimensions_are_refused() {
        let big = tiff_header(10_000, 10_000);
        assert_eq!(image_dimensions(&big), Some((10_000, 10_000)));
        let mut req = request("scan.tiff");
        req.limits.max_pixels = 1_000_000;
        let res = extract_bytes(&req, &big, &ExtractorTools::default());
        assert_eq!(res.reason.as_deref(), Some("too_many_pixels"));
        let res = extract_bytes(
            &request("broken.png"),
            b"not an image",
            &ExtractorTools::default(),
        );
        assert!(!res.ok);
        assert_eq!(res.reason.as_deref(), Some("parse_error"));
    }

    #[test]
    fn zip_budget_checks_non_document_entries_by_real_index() {
        let docx = zip_with(&[
            (
                "word/document.xml",
                b"<w:document><w:body><w:p><w:r><w:t>Text</w:t></w:r></w:p></w:body></w:document>",
            ),
            ("word/media/huge.bin", &vec![b'A'; 2_000_000]),
        ]);
        let mut req = request("bomb.docx");
        req.limits.max_decompression_ratio = 2;
        let res = extract_bytes(&req, &docx, &ExtractorTools::default());
        assert_eq!(
            res.reason.as_deref(),
            Some("decompression_ratio"),
            "{res:?}"
        );
    }

    #[tokio::test]
    async fn unix_socket_roundtrip_and_limits() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("extract.sock");
        let socket_for_server = socket.clone();
        let server = tokio::spawn(async move {
            let _ = run_extractor_server(&socket_for_server).await;
        });
        for _ in 0..50 {
            if socket.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let client = ExtractorClient::new(socket.clone(), Duration::from_secs(5));
        let response = client
            .extract(&request("hello.txt"), b"hello sidecar".to_vec())
            .await
            .unwrap();
        assert!(response.ok, "{response:?}");
        assert_eq!(response.text.as_deref(), Some("hello sidecar"));
        // The text is truncated by the output limit.
        let mut limited = request("hello.txt");
        limited.limits.max_output_bytes = 4;
        let response = client
            .extract(&limited, b"hello sidecar".to_vec())
            .await
            .unwrap();
        assert!(response.truncated);
        assert!(response.text.unwrap().len() <= 4);
        server.abort();
    }

    #[test]
    fn clamp_limits_never_exceeds_server_ceilings() {
        let ceiling = ExtractLimits {
            max_file_bytes: 1024,
            max_pages: 5,
            max_pixels: 2048,
            max_decompression_ratio: 10,
            timeout_ms: 500,
            max_output_bytes: 4096,
        };
        let requested = ExtractLimits {
            max_file_bytes: 4096,
            max_pages: 2,
            max_pixels: 8192,
            max_decompression_ratio: 99,
            timeout_ms: 900,
            max_output_bytes: 1024,
        };
        let clamped = clamp_limits(&requested, &ceiling);
        assert_eq!(clamped.max_file_bytes, 1024);
        assert_eq!(clamped.max_pages, 2);
        assert_eq!(clamped.max_pixels, 2048);
        assert_eq!(clamped.max_decompression_ratio, 10);
        assert_eq!(clamped.timeout_ms, 500);
        assert_eq!(clamped.max_output_bytes, 1024);
        // Smaller requests keep their own limits.
        let low = ExtractLimits {
            max_file_bytes: 10,
            max_pages: 1,
            max_pixels: 10,
            max_decompression_ratio: 1,
            timeout_ms: 10,
            max_output_bytes: 10,
        };
        assert_eq!(clamp_limits(&low, &ceiling), low);
    }

    #[test]
    fn zip_budget_rejects_zero_compressed_nonzero_size() {
        let mut budget = ZipBudget::new(&request("a.docx"), Instant::now());
        let err = budget.check_entry("entry", 0, 1).unwrap_err();
        assert_eq!(err.reason, "decompression_ratio");
        assert!(
            budget.check_entry("empty", 0, 0).unwrap(),
            "an empty zero-compressed entry is allowed"
        );
    }

    #[test]
    fn zip_entries_refuses_archives_above_the_entry_limit() {
        use std::io::Write as _;
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            let options: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for index in 0..=MAX_ZIP_ENTRIES {
                writer.start_file(format!("f{index}"), options).unwrap();
                writer.write_all(b"").unwrap();
            }
            writer.finish().unwrap();
        }
        let bytes = cursor.into_inner();
        let mut archive = open_zip(&bytes).unwrap();
        let err = zip_entries(&mut archive).unwrap_err();
        assert_eq!(err.reason, "too_many_entries");
    }

    #[tokio::test]
    async fn frame_reader_refuses_oversize_body_before_allocating() {
        use tokio::io::AsyncWriteExt;
        let (mut client, mut server) = tokio::net::UnixStream::pair().unwrap();
        let mut req = request("a.txt");
        // The caller tries to raise the limit above the sidecar ceiling.
        req.limits.max_file_bytes = u64::MAX;
        let json = serde_json::to_vec(&req).unwrap();
        let declared: u32 = 60 * 1024 * 1024;
        let server_task = tokio::spawn(async move {
            let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
            read_frame_and_extract(&mut server, permits).await
        });
        let mut header = [0u8; 8];
        header[0..4].copy_from_slice(&(json.len() as u32).to_be_bytes());
        header[4..8].copy_from_slice(&declared.to_be_bytes());
        client.write_all(&header).await.unwrap();
        client.write_all(&json).await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("server must reject before waiting for the body")
            .unwrap();
        let (_, message) = result.unwrap_err();
        assert!(message.contains("too large"), "{message}");
    }
}
