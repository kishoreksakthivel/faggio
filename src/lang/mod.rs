pub mod java;
pub mod xml;

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::FaggioError;
use crate::lang::java::JavaSupport;
use crate::lang::xml::XmlSupport;

/// Line span metadata for a symbol rendered inside a [`SkeletonResult`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkeletonSymbolSpan {
    pub fqn: String,
    pub short_name: String,
    pub kind: String,
    pub start_line: usize,
    pub end_line: usize,
}

/// Output of skeletonizing a single source file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkeletonResult {
    pub rel_path: String,
    pub language: String,
    pub skeleton_text: String,
    pub raw_bytes: usize,
    pub skeleton_bytes: usize,
    pub est_raw_tokens: usize,
    pub est_skeleton_tokens: usize,
    pub reduction_pct: f64,
    pub has_parse_errors: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub symbols: Vec<SkeletonSymbolSpan>,
}

impl SkeletonResult {
    /// Constructs a `SkeletonResult` computing byte counts, token estimates (`bytes / 4`),
    /// and percentage reduction.
    pub fn new(
        rel_path: impl Into<String>,
        language: impl Into<String>,
        skeleton_text: String,
        raw_bytes: usize,
        has_parse_errors: bool,
    ) -> Self {
        let skeleton_bytes = skeleton_text.len();
        let est_raw_tokens = raw_bytes / 4;
        let est_skeleton_tokens = skeleton_bytes / 4;
        let reduction_pct = if raw_bytes == 0 {
            0.0
        } else {
            ((raw_bytes as f64 - skeleton_bytes as f64) / raw_bytes as f64) * 100.0
        };

        Self {
            rel_path: rel_path.into(),
            language: language.into(),
            skeleton_text,
            raw_bytes,
            skeleton_bytes,
            est_raw_tokens,
            est_skeleton_tokens,
            reduction_pct,
            has_parse_errors,
            symbols: Vec::new(),
        }
    }

    /// Attaches 1-indexed symbol line spans to this skeleton result.
    pub fn with_symbols(mut self, symbols: Vec<SkeletonSymbolSpan>) -> Self {
        self.symbols = symbols;
        self
    }
}

/// A symbol extracted from an AST or configuration file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RawSymbol {
    pub fqn: String,
    pub short_name: String,
    pub kind: String,
    pub signature: String,
    pub start_byte: usize,
    pub end_byte: usize,
    pub start_line: usize,
    pub end_line: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub effects: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mutates: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub transforms: String,
}

fn default_flow_kind() -> String {
    "CALLS".to_string()
}

/// A directed dependency, call, inheritance, or dispatch edge between symbols.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RawEdge {
    pub source_fqn: String,
    pub target_ref: String,
    pub edge_type: String,
    #[serde(default = "default_flow_kind")]
    pub flow_kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub flow_meta: String,
    pub confidence: i32,
}

/// Symbols and edges extracted from a single source file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ExtractedGraph {
    pub symbols: Vec<RawSymbol>,
    pub edges: Vec<RawEdge>,
}

/// Language-specific AST/structural skeletonizer and graph extractor abstraction.
pub trait LanguageSupport: Send + Sync {
    /// Canonical lowercase identifier for this language (e.g. `"java"`, `"xml"`).
    fn id(&self) -> &'static str;

    /// File extensions associated with this language (lowercase, without leading dot).
    fn extensions(&self) -> &[&'static str];

    /// Produces a token-reduced skeleton for the given UTF-8 source bytes.
    fn skeletonize(&self, rel_path: &str, src: &[u8]) -> Result<SkeletonResult, FaggioError>;

    /// Extracts symbols and directed edges for the given UTF-8 source bytes.
    fn extract_graph(&self, rel_path: &str, src: &[u8]) -> Result<ExtractedGraph, FaggioError>;
}

/// Registry of supported languages and extension lookups.
pub struct LanguageRegistry {
    languages: Vec<Box<dyn LanguageSupport>>,
}

impl Default for LanguageRegistry {
    fn default() -> Self {
        let mut registry = Self::new();
        registry.register(Box::new(JavaSupport));
        registry.register(Box::new(XmlSupport));
        registry
    }
}

impl LanguageRegistry {
    /// Creates an empty language registry.
    pub fn new() -> Self {
        Self {
            languages: Vec::new(),
        }
    }

    /// Registers a new language support implementation.
    pub fn register(&mut self, support: Box<dyn LanguageSupport>) {
        self.languages.push(support);
    }

    /// Returns the set of all supported lowercase file extensions (without leading dot).
    pub fn supported_extensions(&self) -> HashSet<&'static str> {
        let mut set = HashSet::new();
        for lang in &self.languages {
            for &ext in lang.extensions() {
                set.insert(ext);
            }
        }
        set
    }

    /// Resolves a language handler for the given file extension (case-insensitive, optional leading dot).
    pub fn for_extension(&self, ext: &str) -> Option<&dyn LanguageSupport> {
        let normalized = ext.trim_start_matches('.').to_ascii_lowercase();
        if normalized.is_empty() {
            return None;
        }
        self.languages.iter().find_map(|lang| {
            if lang
                .extensions()
                .iter()
                .any(|supported| supported.eq_ignore_ascii_case(&normalized))
            {
                Some(lang.as_ref())
            } else {
                None
            }
        })
    }

    /// Resolves a language handler based on the extension of `path`.
    pub fn for_path(&self, path: &Path) -> Option<&dyn LanguageSupport> {
        let ext = path.extension()?.to_str()?;
        self.for_extension(ext)
    }
}
