//! Per-dataset index model (FR-RAG-07/10/14): format classification, chunking,
//! the chunk cap and the `VectorStore` abstraction. All SQLite/sqlite-vec
//! code lives behind [`VectorStore`] in this module tree.

pub mod manager;
pub mod scan;
pub mod store;

use serde::{Deserialize, Serialize};

pub use manager::{IndexManager, IndexPaths};
pub use store::{SqliteVectorStore, VectorStore};

/// A0 benchmark chunk cap (FR-RAG-14): 38.4M float32 scalars, at most 100k.
pub const VECTOR_SCALAR_BUDGET: u64 = 38_400_000;
pub const MAX_CHUNKS: u64 = 100_000;

/// `max_chunks = min(100_000, floor(38_400_000 / embedding_dimension))`.
pub fn max_chunks_for_dimension(dimension: u32) -> u64 {
    if dimension == 0 {
        return 0;
    }
    MAX_CHUNKS.min(VECTOR_SCALAR_BUDGET / u64::from(dimension))
}

/// Default chunk size in characters (~1000 tokens at 4 chars/token) with a
/// small overlap so passages crossing a boundary stay retrievable.
pub const CHUNK_CHARS: usize = 4000;
pub const CHUNK_OVERLAP_CHARS: usize = 400;
pub const MAX_CHUNKS_PER_FILE: usize = 2000;

/// How a file is extracted (FR-RAG-10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractKind {
    Text,
    Markdown,
    Code,
    Csv,
    Html,
    Pdf,
    Docx,
    Xlsx,
    Pptx,
    Odt,
    Ods,
    Odp,
    Epub,
    Image,
    NameOnly,
}

impl ExtractKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ExtractKind::Text => "text",
            ExtractKind::Markdown => "markdown",
            ExtractKind::Code => "code",
            ExtractKind::Csv => "csv",
            ExtractKind::Html => "html",
            ExtractKind::Pdf => "pdf",
            ExtractKind::Docx => "docx",
            ExtractKind::Xlsx => "xlsx",
            ExtractKind::Pptx => "pptx",
            ExtractKind::Odt => "odt",
            ExtractKind::Ods => "ods",
            ExtractKind::Odp => "odp",
            ExtractKind::Epub => "epub",
            ExtractKind::Image => "image",
            ExtractKind::NameOnly => "name",
        }
    }

    pub fn extractable(self) -> bool {
        !matches!(self, ExtractKind::NameOnly)
    }

    pub fn is_ocr(self) -> bool {
        matches!(self, ExtractKind::Image)
    }
}

/// Classify a relative path by its final extension (case-insensitive).
pub fn classify_path(path: &str) -> ExtractKind {
    let name = path.rsplit('/').next().unwrap_or(path);
    let ext = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "txt" | "text" | "log" | "rtf" => ExtractKind::Text,
        "md" | "markdown" | "mdown" | "mkd" => ExtractKind::Markdown,
        "csv" | "tsv" => ExtractKind::Csv,
        "html" | "htm" | "xhtml" => ExtractKind::Html,
        "pdf" => ExtractKind::Pdf,
        "docx" => ExtractKind::Docx,
        "xlsx" => ExtractKind::Xlsx,
        "pptx" => ExtractKind::Pptx,
        "odt" => ExtractKind::Odt,
        "ods" => ExtractKind::Ods,
        "odp" => ExtractKind::Odp,
        "epub" => ExtractKind::Epub,
        "png" | "jpg" | "jpeg" | "tif" | "tiff" | "bmp" | "webp" | "gif" => ExtractKind::Image,
        // Code and configuration formats use the plain-text decoder.
        "rs" | "py" | "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "json" | "jsonc" | "yaml"
        | "yml" | "toml" | "ini" | "cfg" | "conf" | "xml" | "css" | "scss" | "less" | "sh"
        | "bash" | "zsh" | "fish" | "ps1" | "bat" | "cmd" | "sql" | "c" | "h" | "cc" | "cpp"
        | "hpp" | "hh" | "cs" | "go" | "java" | "kt" | "kts" | "rb" | "php" | "pl" | "pm"
        | "lua" | "r" | "swift" | "scala" | "dart" | "vue" | "svelte" | "astro" | "graphql"
        | "gql" | "proto" | "dockerfile" | "makefile" | "cmake" | "gradle" | "groovy" | "tex"
        | "rst" | "org" | "nix" | "tf" | "hcl" | "properties" | "env" | "gitignore"
        | "editorconfig" => ExtractKind::Code,
        _ => ExtractKind::NameOnly,
    }
}

/// Estimate tokens without a tokenizer: 4 characters per token, rounded up.
pub fn estimate_tokens(text: &str) -> u64 {
    ((text.chars().count() as u64).saturating_add(3)) / 4
}

/// Split text into bounded overlapping chunks at character boundaries.
pub fn chunk_text(text: &str, max_chars: usize, overlap: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() || max_chars == 0 {
        return Vec::new();
    }
    let overlap = overlap.min(max_chars.saturating_sub(1));
    let step = max_chars - overlap;
    let mut chunks = Vec::new();
    let mut start = 0usize;
    while start < chars.len() && chunks.len() < MAX_CHUNKS_PER_FILE {
        let end = (start + max_chars).min(chars.len());
        let piece: String = chars[start..end].iter().collect();
        let trimmed = piece.trim();
        if !trimmed.is_empty() {
            chunks.push(trimmed.to_string());
        }
        if end == chars.len() {
            break;
        }
        start += step;
    }
    chunks
}

/// Chunk extracted text and return `(text, estimated_tokens)` pairs.
pub fn chunk_extracted(text: &str) -> Vec<(String, u64)> {
    chunk_text(text, CHUNK_CHARS, CHUNK_OVERLAP_CHARS)
        .into_iter()
        .map(|chunk| {
            let tokens = estimate_tokens(&chunk);
            (chunk, tokens)
        })
        .collect()
}

/// Broker-side settings for one indexing operation (from API validation).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct IndexSettings {
    pub excluded_folders: Vec<String>,
    pub max_file_bytes: u64,
    pub ocr_languages: Vec<String>,
    pub dimension: u32,
    pub signature: String,
    pub monthly_token_cap: Option<u64>,
}

/// Extraction limits passed to the extractor sidecar (FR-RAG-12).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExtractLimits {
    pub max_file_bytes: u64,
    pub max_pages: u32,
    pub max_pixels: u64,
    pub max_decompression_ratio: u32,
    pub timeout_ms: u64,
    pub max_output_bytes: usize,
}

impl Default for ExtractLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 50 * 1024 * 1024,
            max_pages: 500,
            max_pixels: 40_000_000,
            max_decompression_ratio: 100,
            timeout_ms: 30_000,
            max_output_bytes: 4 * 1024 * 1024,
        }
    }
}

impl ExtractLimits {
    /// Deployment-tunable extraction guards (FR-RAG-12). The chart sets these
    /// on the broker; tests use the defaults.
    pub fn from_env() -> Self {
        let defaults = Self::default();
        let read_u64 = |name: &str, fallback: u64| -> u64 {
            std::env::var(name)
                .ok()
                .and_then(|value| value.trim().parse::<u64>().ok())
                .filter(|value| *value > 0)
                .unwrap_or(fallback)
        };
        Self {
            max_file_bytes: defaults.max_file_bytes,
            max_pages: read_u64("EXTRACTOR_MAX_PAGES", defaults.max_pages as u64)
                .min(u32::MAX as u64) as u32,
            max_pixels: read_u64("EXTRACTOR_MAX_PIXELS", defaults.max_pixels),
            max_decompression_ratio: read_u64(
                "EXTRACTOR_MAX_DECOMPRESSION_RATIO",
                defaults.max_decompression_ratio as u64,
            )
            .min(u32::MAX as u64) as u32,
            timeout_ms: read_u64("EXTRACTOR_TIMEOUT_MS", defaults.timeout_ms),
            max_output_bytes: read_u64(
                "EXTRACTOR_MAX_OUTPUT_BYTES",
                defaults.max_output_bytes as u64,
            ) as usize,
        }
    }
}

/// One file record in the index (FR-RAG-09).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileRecord {
    pub id: i64,
    pub path: String,
    pub inode: i64,
    pub size: i64,
    pub mtime: i64,
    pub ctime: i64,
    pub content_hash: String,
    pub kind: String,
    /// `indexed`, `name_only`, or `failed`.
    pub status: String,
    pub reason: Option<String>,
    pub chunks: i64,
    pub tokens: i64,
    pub updated_at: i64,
}

/// One unembedded chunk waiting for the API's embedding call.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingChunk {
    pub id: i64,
    pub file_id: i64,
    pub path: String,
    pub text: String,
    pub tokens: i64,
}

/// One vector returned by the API for a chunk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VectorRecord {
    pub id: i64,
    pub vector: Vec<f32>,
}

/// One search result (C3 enforces the per-user live permission check).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SearchHit {
    pub path: String,
    pub chunk_id: Option<i64>,
    pub kind: String,
    pub snippet: String,
    pub score: f64,
    /// Indexed file identity used to bind the live permission check; not part
    /// of the public search response.
    #[serde(skip, default)]
    pub inode: i64,
    #[serde(skip, default)]
    pub size: i64,
    #[serde(skip, default)]
    pub mtime: i64,
    #[serde(skip, default)]
    pub ctime: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoreCounts {
    pub files: u64,
    pub indexed_files: u64,
    pub name_only_files: u64,
    pub failed_files: u64,
    pub chunks: u64,
    pub embedded_chunks: u64,
}

/// Index status exposed on the internal broker route and the admin API.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DatasetIndexStatus {
    pub dataset: String,
    pub exists: bool,
    pub signature: Option<String>,
    pub dimension: u32,
    pub chunk_cap: u64,
    pub counts: StoreCounts,
    pub tokens_this_month: u64,
    pub month: String,
    pub needs_rebuild: bool,
    pub corrupt_recovered: bool,
    pub corrupt_moved_aside: Option<String>,
    pub read_only: bool,
    pub building: Option<BuildingStatus>,
    pub cap_reached: bool,
    pub keyword_available: bool,
    pub semantic_available: bool,
    pub fallback: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BuildingStatus {
    pub build_id: String,
    pub signature: String,
    pub dimension: u32,
    pub counts: StoreCounts,
}

/// Current month key (`YYYY-MM`) in UTC for the monthly token cap.
pub fn current_month() -> String {
    chrono::Utc::now().format("%Y-%m").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_cap_matches_the_a0_benchmark_formula() {
        assert_eq!(max_chunks_for_dimension(384), 100_000);
        assert_eq!(max_chunks_for_dimension(768), 50_000);
        assert_eq!(max_chunks_for_dimension(1536), 25_000);
        assert_eq!(max_chunks_for_dimension(1024), 37_500);
        assert_eq!(max_chunks_for_dimension(3072), 12_500);
        assert_eq!(max_chunks_for_dimension(0), 0);
    }

    #[test]
    fn formats_classify_all_required_types_and_unknown_as_name_only() {
        for (name, kind) in [
            ("a.txt", ExtractKind::Text),
            ("a.md", ExtractKind::Markdown),
            ("src/main.rs", ExtractKind::Code),
            ("data.csv", ExtractKind::Csv),
            ("page.HTML", ExtractKind::Html),
            ("book.pdf", ExtractKind::Pdf),
            ("doc.docx", ExtractKind::Docx),
            ("sheet.xlsx", ExtractKind::Xlsx),
            ("deck.pptx", ExtractKind::Pptx),
            ("doc.odt", ExtractKind::Odt),
            ("sheet.ods", ExtractKind::Ods),
            ("deck.odp", ExtractKind::Odp),
            ("book.epub", ExtractKind::Epub),
            ("scan.png", ExtractKind::Image),
            ("archive.bin", ExtractKind::NameOnly),
            ("README", ExtractKind::NameOnly),
        ] {
            assert_eq!(classify_path(name), kind, "{name}");
        }
    }

    #[test]
    fn chunking_is_bounded_and_overlaps() {
        let text = "abcdefghij".repeat(100);
        assert!(chunk_text("", 10, 2).is_empty());
        let chunks = chunk_text(&text, 50, 10);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|chunk| chunk.chars().count() <= 50));
        // The second chunk starts 10 chars before the first ends.
        let first: Vec<char> = chunks[0].chars().collect();
        let second: Vec<char> = chunks[1].chars().collect();
        assert_eq!(&first[40..50], &second[0..10]);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
    }
}
