//! CodeCompressor — Rust port of `headroom.transforms.code_compressor`.
//!
//! AST-preserving compression for source code. Unlike the ML Kompress
//! engine or the deterministic structural compressors (Log/Search/Diff),
//! this parses code into a tree-sitter AST and selectively compresses
//! function bodies while preserving imports, signatures, type definitions,
//! decorators, and top-level code. The output is guaranteed to be
//! syntactically valid (re-parsed; on ERROR/MISSING it returns the
//! original).
//!
//! # Grammar-version parity (the make-or-break invariant)
//!
//! The Python reference parses with `tree_sitter_language_pack`'s bundled
//! grammars; this port uses the per-language `tree-sitter-<lang>` crates.
//! Byte-parity requires node-for-node identical ASTs (same node `kind`
//! strings, same tree shape, same `start_point`/`end_point` rows). The
//! Cargo pins (`tree-sitter-python = "=0.25.0"`, …) match the exact PyPI
//! wheel versions the fixtures were recorded against; a canary over 9
//! samples × 8 languages confirmed 100% identical node-type + line-span
//! trees. See `crates/headroom-core/Cargo.toml` for the full pin table.
//!
//! # Parity scope
//!
//! All slicing that the Python reference does by *byte offset into a `str`*
//! (`code[node.start_byte:node.end_byte]`) is reproduced here as correct
//! UTF-8 byte slicing (`&code[start..end]`). For ASCII inputs these are
//! identical; for non-ASCII identifiers/strings the Python path is latently
//! buggy (slices a `str` by byte index) and the two diverge. Parity
//! fixtures are therefore ASCII; non-ASCII is out of parity scope, exactly
//! as the line-based body slicing (which both sides do by row, and which is
//! always correct) sidesteps the issue for the main compression path.
//!
//! # CCR
//!
//! Like the other engines, the Rust port returns the compressed string
//! only. The Python inline `# [N tokens compressed... hash=]` marker is
//! intentionally not reproduced; live-zone CCR uses the `<<ccr:>>`
//! convention via the dispatcher. Parity fixtures are recorded with
//! `enable_ccr=False` so the output is deterministic and store-independent.

use std::collections::{BTreeSet, HashMap};

use tree_sitter::{Language, Node, Parser, Tree};

// ─── Enums ──────────────────────────────────────────────────────────────

/// Supported programming languages. `value()` matches the Python
/// `CodeLanguage` enum `.value` strings (used in the serialized result).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CodeLanguage {
    Python,
    Javascript,
    Typescript,
    Go,
    Rust,
    Java,
    C,
    Cpp,
    Perl,
    CSharp,
    Php,
    Bash,
    Unknown,
}

impl CodeLanguage {
    pub fn value(self) -> &'static str {
        match self {
            CodeLanguage::Python => "python",
            CodeLanguage::Javascript => "javascript",
            CodeLanguage::Typescript => "typescript",
            CodeLanguage::Go => "go",
            CodeLanguage::Rust => "rust",
            CodeLanguage::Java => "java",
            CodeLanguage::C => "c",
            CodeLanguage::Cpp => "cpp",
            CodeLanguage::Perl => "perl",
            CodeLanguage::CSharp => "csharp",
            CodeLanguage::Php => "php",
            CodeLanguage::Bash => "bash",
            CodeLanguage::Unknown => "unknown",
        }
    }

    /// Parse from a lowercase language name. `None` for unrecognized
    /// (Python raises `ValueError`; callers that need that semantics check
    /// for `None`).
    pub fn from_name(s: &str) -> Option<Self> {
        Some(match s {
            "python" => CodeLanguage::Python,
            "javascript" => CodeLanguage::Javascript,
            "typescript" => CodeLanguage::Typescript,
            "go" => CodeLanguage::Go,
            "rust" => CodeLanguage::Rust,
            "java" => CodeLanguage::Java,
            "c" => CodeLanguage::C,
            "cpp" => CodeLanguage::Cpp,
            "perl" => CodeLanguage::Perl,
            "csharp" => CodeLanguage::CSharp,
            "php" => CodeLanguage::Php,
            "bash" => CodeLanguage::Bash,
            "unknown" => CodeLanguage::Unknown,
            _ => return None,
        })
    }

    /// Map a language hint or markdown fence tag to a [`CodeLanguage`].
    ///
    /// Accepts the canonical names and the common aliases/fence tags
    /// (`js`/`ts`/`py`/…). An unrecognized string yields [`CodeLanguage::Unknown`]
    /// rather than an error, so a fence tag we don't know falls back to
    /// content-based detection instead of silently skipping code-aware
    /// compression — which is what happened in Python when the `ValueError`
    /// from `CodeLanguage(value)` got swallowed inside the router.
    pub fn coerce(value: &str) -> Self {
        let key = value.trim().to_ascii_lowercase();
        if key.is_empty() {
            return CodeLanguage::Unknown;
        }
        if let Some(lang) = Self::from_name(&key) {
            return lang;
        }
        match key.as_str() {
            "js" | "jsx" | "mjs" | "cjs" | "node" => CodeLanguage::Javascript,
            "ts" | "tsx" => CodeLanguage::Typescript,
            "py" | "python3" => CodeLanguage::Python,
            "golang" => CodeLanguage::Go,
            "rs" => CodeLanguage::Rust,
            "c++" | "cxx" | "cc" | "hpp" => CodeLanguage::Cpp,
            "pl" => CodeLanguage::Perl,
            "phtml" | "php5" | "php7" | "php8" => CodeLanguage::Php,
            "shell" | "sh" | "zsh" | "shellscript" => CodeLanguage::Bash,
            _ => CodeLanguage::Unknown,
        }
    }

    /// The tree-sitter grammar for this language, or `None` for `Unknown`.
    fn grammar(self) -> Option<Language> {
        Some(match self {
            CodeLanguage::Python => tree_sitter_python::LANGUAGE.into(),
            CodeLanguage::Javascript => tree_sitter_javascript::LANGUAGE.into(),
            CodeLanguage::Typescript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            CodeLanguage::Go => tree_sitter_go::LANGUAGE.into(),
            CodeLanguage::Rust => tree_sitter_rust::LANGUAGE.into(),
            CodeLanguage::Java => tree_sitter_java::LANGUAGE.into(),
            CodeLanguage::C => tree_sitter_c::LANGUAGE.into(),
            CodeLanguage::Cpp => tree_sitter_cpp::LANGUAGE.into(),
            CodeLanguage::Perl => ts_parser_perl::LANGUAGE.into(),
            CodeLanguage::CSharp => tree_sitter_c_sharp::LANGUAGE.into(),
            // The mixed HTML + `<?php` grammar, matching what Python's
            // `tree-sitter-language-pack` returns for `php`.
            CodeLanguage::Php => tree_sitter_php::LANGUAGE_PHP.into(),
            // The Bash grammar is only used to validate (and to compete in
            // detection). Recognized shell is returned byte-for-byte, never
            // AST-rewritten — see the early return in `compress_with`.
            CodeLanguage::Bash => tree_sitter_bash::LANGUAGE.into(),
            CodeLanguage::Unknown => return None,
        })
    }
}

/// How to handle Python docstrings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocstringMode {
    Full,
    FirstLine,
    Remove,
    /// Alias for `Remove` (deprecated).
    None,
}

impl DocstringMode {
    pub fn value(self) -> &'static str {
        match self {
            DocstringMode::Full => "full",
            DocstringMode::FirstLine => "first_line",
            DocstringMode::Remove => "remove",
            DocstringMode::None => "none",
        }
    }

    pub fn from_value(s: &str) -> Option<Self> {
        Some(match s {
            "full" => DocstringMode::Full,
            "first_line" => DocstringMode::FirstLine,
            "remove" => DocstringMode::Remove,
            "none" => DocstringMode::None,
            _ => return None,
        })
    }
}

// ─── Language config ────────────────────────────────────────────────────

/// Data-driven AST node-type tables + syntactic conventions for one
/// language. Mirrors the Python `LangConfig` frozen dataclass.
struct LangConfig {
    import_nodes: &'static [&'static str],
    function_nodes: &'static [&'static str],
    class_nodes: &'static [&'static str],
    type_nodes: &'static [&'static str],
    body_node_types: &'static [&'static str],
    class_body_node_types: Option<&'static [&'static str]>,
    decorator_node: Option<&'static str>,
    comment_prefix: &'static str,
    uses_colon_after_signature: bool,
    package_node: Option<&'static str>,
    /// Nodes that merely *wrap* declarations (C# `namespace_declaration`):
    /// recurse into them rather than treating them as leaf content, or every
    /// declaration inside a namespace would be swept up as one opaque blob.
    container_node_types: &'static [&'static str],
    /// Nodes to keep verbatim rather than descend into (C# `preproc_if`):
    /// their branches can be individually unparseable, so compressing the
    /// pieces risks emitting code that doesn't build.
    opaque_node_types: &'static [&'static str],
}

impl LangConfig {
    fn is_import(&self, k: &str) -> bool {
        self.import_nodes.contains(&k)
    }
    fn is_function(&self, k: &str) -> bool {
        self.function_nodes.contains(&k)
    }
    fn is_class(&self, k: &str) -> bool {
        self.class_nodes.contains(&k)
    }
    fn is_type(&self, k: &str) -> bool {
        self.type_nodes.contains(&k)
    }
    fn is_body(&self, k: &str) -> bool {
        self.body_node_types.contains(&k)
    }
}

/// Returns the `LangConfig` for a language, or `None` for `Unknown`
/// (mirrors `_LANG_CONFIGS.get(language)`).
fn lang_config(language: CodeLanguage) -> Option<LangConfig> {
    Some(match language {
        CodeLanguage::Python => LangConfig {
            import_nodes: &["import_statement", "import_from_statement"],
            function_nodes: &["function_definition"],
            class_nodes: &["class_definition"],
            type_nodes: &["type_alias_statement"],
            body_node_types: &["block"],
            class_body_node_types: None,
            decorator_node: Some("decorated_definition"),
            comment_prefix: "#",
            uses_colon_after_signature: true,
            package_node: None,
            container_node_types: &[],
            opaque_node_types: &[],
        },
        CodeLanguage::Javascript => LangConfig {
            import_nodes: &["import_statement", "import_declaration"],
            function_nodes: &["function_declaration", "method_definition"],
            class_nodes: &["class_declaration"],
            type_nodes: &[],
            body_node_types: &["statement_block"],
            class_body_node_types: Some(&["class_body"]),
            decorator_node: None,
            comment_prefix: "//",
            uses_colon_after_signature: false,
            package_node: None,
            container_node_types: &[],
            opaque_node_types: &[],
        },
        CodeLanguage::Typescript => LangConfig {
            import_nodes: &["import_statement", "import_declaration"],
            function_nodes: &["function_declaration", "method_definition"],
            class_nodes: &["class_declaration", "abstract_class_declaration"],
            type_nodes: &["interface_declaration", "type_alias_declaration"],
            body_node_types: &["statement_block"],
            class_body_node_types: Some(&["class_body"]),
            decorator_node: None,
            comment_prefix: "//",
            uses_colon_after_signature: false,
            package_node: None,
            container_node_types: &[],
            opaque_node_types: &[],
        },
        CodeLanguage::Go => LangConfig {
            import_nodes: &["import_declaration"],
            function_nodes: &["function_declaration", "method_declaration"],
            class_nodes: &[],
            type_nodes: &["type_declaration"],
            body_node_types: &["block"],
            class_body_node_types: None,
            decorator_node: None,
            comment_prefix: "//",
            uses_colon_after_signature: false,
            package_node: Some("package_clause"),
            container_node_types: &[],
            opaque_node_types: &[],
        },
        CodeLanguage::Rust => LangConfig {
            import_nodes: &["use_declaration"],
            function_nodes: &["function_item"],
            class_nodes: &["impl_item"],
            type_nodes: &["struct_item", "enum_item", "type_item", "trait_item"],
            body_node_types: &["block"],
            class_body_node_types: Some(&["declaration_list"]),
            decorator_node: None,
            comment_prefix: "//",
            uses_colon_after_signature: false,
            package_node: None,
            container_node_types: &[],
            opaque_node_types: &[],
        },
        CodeLanguage::Java => LangConfig {
            import_nodes: &["import_declaration"],
            function_nodes: &["method_declaration", "constructor_declaration"],
            class_nodes: &["class_declaration", "interface_declaration"],
            type_nodes: &["enum_declaration"],
            body_node_types: &["block"],
            class_body_node_types: Some(&["class_body"]),
            decorator_node: None,
            comment_prefix: "//",
            uses_colon_after_signature: false,
            package_node: Some("package_declaration"),
            container_node_types: &[],
            opaque_node_types: &[],
        },
        CodeLanguage::C => LangConfig {
            import_nodes: &["preproc_include"],
            function_nodes: &["function_definition"],
            class_nodes: &[],
            type_nodes: &["struct_specifier", "enum_specifier", "type_definition"],
            body_node_types: &["compound_statement"],
            class_body_node_types: None,
            decorator_node: None,
            comment_prefix: "//",
            uses_colon_after_signature: false,
            package_node: None,
            container_node_types: &[],
            opaque_node_types: &[],
        },
        CodeLanguage::Cpp => LangConfig {
            import_nodes: &["preproc_include"],
            function_nodes: &["function_definition"],
            class_nodes: &["class_specifier"],
            type_nodes: &["struct_specifier", "enum_specifier", "type_definition"],
            body_node_types: &["compound_statement"],
            class_body_node_types: Some(&["field_declaration_list"]),
            decorator_node: None,
            comment_prefix: "//",
            uses_colon_after_signature: false,
            package_node: None,
            container_node_types: &[],
            opaque_node_types: &[],
        },
        CodeLanguage::Perl => LangConfig {
            import_nodes: &["use_statement", "use_version_statement"],
            function_nodes: &[
                "subroutine_declaration_statement",
                "method_declaration_statement",
            ],
            class_nodes: &["package_statement", "class_statement", "role_statement"],
            type_nodes: &[],
            body_node_types: &["block"],
            class_body_node_types: None,
            decorator_node: None,
            comment_prefix: "#",
            uses_colon_after_signature: false,
            package_node: Some("package_statement"),
            container_node_types: &[],
            opaque_node_types: &[],
        },
        CodeLanguage::CSharp => LangConfig {
            import_nodes: &["using_directive", "file_scoped_namespace_declaration"],
            function_nodes: &[
                "method_declaration",
                "constructor_declaration",
                "destructor_declaration",
                "operator_declaration",
                "local_function_statement",
            ],
            class_nodes: &[
                "class_declaration",
                "struct_declaration",
                "record_declaration",
                "interface_declaration",
            ],
            type_nodes: &["enum_declaration", "delegate_declaration"],
            body_node_types: &["block"],
            class_body_node_types: Some(&["declaration_list"]),
            decorator_node: None,
            comment_prefix: "//",
            uses_colon_after_signature: false,
            package_node: None,
            container_node_types: &["namespace_declaration"],
            opaque_node_types: &["preproc_if"],
        },
        CodeLanguage::Php => LangConfig {
            import_nodes: &["namespace_use_declaration"],
            function_nodes: &["function_definition", "method_declaration"],
            class_nodes: &[
                "class_declaration",
                "interface_declaration",
                "trait_declaration",
            ],
            type_nodes: &["enum_declaration"],
            body_node_types: &["compound_statement"],
            class_body_node_types: Some(&["declaration_list"]),
            decorator_node: None,
            comment_prefix: "//",
            uses_colon_after_signature: false,
            // Statement-scoped `namespace App;` hoists to the top of the output
            // (ahead of the use declarations), which is the ordering PHP
            // requires. The rarer block-scoped `namespace A { ... }` form takes
            // the same path and is preserved verbatim — valid output, just no
            // compression inside the block.
            package_node: Some("namespace_definition"),
            container_node_types: &[],
            opaque_node_types: &[],
        },
        CodeLanguage::Bash => LangConfig {
            // Shell control-flow nodes are opaque: their `then`/`fi`,
            // `do`/`done`, and `case` delimiters are anonymous grammar
            // tokens. The generic extractor must not descend into them and
            // re-emit only their commands, which would silently corrupt
            // otherwise valid shell code. (The `compress_with` early return
            // currently keeps Bash byte-for-byte, so this config is the
            // backstop for any future AST path, as in the reference.)
            import_nodes: &[],
            function_nodes: &[],
            class_nodes: &[],
            type_nodes: &[],
            body_node_types: &[],
            class_body_node_types: None,
            decorator_node: None,
            comment_prefix: "#",
            uses_colon_after_signature: false,
            package_node: None,
            container_node_types: &[],
            opaque_node_types: &[
                "if_statement",
                "for_statement",
                "while_statement",
                "until_statement",
                "case_statement",
                "select_statement",
                "function_definition",
                "subshell",
                "compound_statement",
            ],
        },
        CodeLanguage::Unknown => return None,
    })
}

// ─── Config ─────────────────────────────────────────────────────────────

/// Configuration for code-aware compression. Field defaults match the
/// Python `CodeCompressorConfig` dataclass. The `preserve_*` and
/// `compress_comments` flags are vestigial in the reference (the extractor
/// always preserves structure regardless), kept here for fidelity.
#[derive(Debug, Clone)]
pub struct CodeCompressorConfig {
    pub preserve_imports: bool,
    pub preserve_signatures: bool,
    pub preserve_type_annotations: bool,
    pub preserve_decorators: bool,
    pub docstring_mode: DocstringMode,
    pub target_compression_rate: f64,
    pub max_body_lines: i64,
    pub compress_comments: bool,
    pub min_tokens_for_compression: i64,
    pub language_hint: Option<String>,
    pub fallback_to_kompress: bool,
    pub semantic_analysis: bool,
    pub enable_ccr: bool,
    pub ccr_ttl: i64,
}

impl Default for CodeCompressorConfig {
    fn default() -> Self {
        Self {
            preserve_imports: true,
            preserve_signatures: true,
            preserve_type_annotations: true,
            preserve_decorators: true,
            docstring_mode: DocstringMode::FirstLine,
            target_compression_rate: 0.2,
            max_body_lines: 5,
            compress_comments: true,
            min_tokens_for_compression: 100,
            language_hint: None,
            fallback_to_kompress: true,
            semantic_analysis: true,
            enable_ccr: true,
            ccr_ttl: 300,
        }
    }
}

// ─── Result ─────────────────────────────────────────────────────────────

/// Result of code-aware compression. Field set + serialization mirror the
/// Python `CodeCompressionResult` dataclass (via `asdict`); the `@property`
/// derivatives (`tokens_saved`, `savings_percentage`, `summary`) are not
/// serialized and live as methods here.
#[derive(Debug, Clone, PartialEq)]
pub struct CodeCompressionResult {
    pub compressed: String,
    pub original: String,
    pub original_tokens: i64,
    pub compressed_tokens: i64,
    pub compression_ratio: f64,
    pub language: CodeLanguage,
    pub language_confidence: f64,
    pub preserved_imports: i64,
    pub preserved_signatures: i64,
    pub compressed_bodies: i64,
    pub syntax_valid: bool,
    pub cache_key: Option<String>,
    /// Short-name → score (round-3), insertion order is irrelevant to the
    /// serialized object (compared as a map).
    pub symbol_scores: Vec<(String, f64)>,
}

impl CodeCompressionResult {
    pub fn tokens_saved(&self) -> i64 {
        (self.original_tokens - self.compressed_tokens).max(0)
    }

    pub fn savings_percentage(&self) -> f64 {
        if self.original_tokens == 0 {
            0.0
        } else {
            (self.tokens_saved() as f64 / self.original_tokens as f64) * 100.0
        }
    }
}

// ─── Extracted structure ────────────────────────────────────────────────

/// `(compressed, structure, symbol_scores)` — the result of an AST pass.
type AstCompression = (String, CodeStructure, Vec<(String, f64)>);

#[derive(Default)]
struct CodeStructure {
    /// Uncaptured top-level nodes that precede the first captured one: file
    /// headers (license banners, module comments, a PHP `<?php` open tag).
    /// They are emitted first, in original order, rather than swept to the end
    /// with the rest of the uncaptured nodes — PHP code after the closing of
    /// the file is plain HTML text, and C# rejects a `#region` that follows a
    /// type declaration, so relocating a header forfeits the compression.
    header_code: Vec<String>,
    imports: Vec<String>,
    type_definitions: Vec<String>,
    class_definitions: Vec<String>,
    function_signatures: Vec<String>,
    /// (signature, body, line) — never populated by the current paths, so
    /// `compressed_bodies` is always 0 (mirrors the reference).
    function_bodies: Vec<(String, String, i64)>,
    top_level_code: Vec<String>,
    other: Vec<String>,
    /// Start byte of the import node behind each `imports` entry, pushed by
    /// `visit_import`. Only read for Python, where that arm is the sole
    /// producer of `imports`, so the two stay index-aligned.
    import_starts: Vec<usize>,
}

// ─── Symbol analysis ────────────────────────────────────────────────────

#[derive(Default)]
struct SymbolAnalysis {
    /// qname → normalized score (round-3), insertion order preserved.
    scores: Vec<(String, f64)>,
    /// qname → set of short names it calls, insertion order preserved
    /// (matters for `make_omitted_comment` first-match selection).
    calls: Vec<(String, BTreeSet<String>)>,
    /// qname → short name.
    bare_names: HashMap<String, String>,
    /// qname → body line count.
    body_line_counts: HashMap<String, i64>,
}

impl SymbolAnalysis {
    fn calls_of(&self, qname: &str) -> Option<&BTreeSet<String>> {
        self.calls.iter().find(|(k, _)| k == qname).map(|(_, v)| v)
    }
}

// ─── Module helpers (stateless) ─────────────────────────────────────────

/// `code[node.start_byte:node.end_byte]` — correct UTF-8 byte slice.
fn node_text<'a>(node: Node, code: &'a str) -> &'a str {
    &code[node.start_byte()..node.end_byte()]
}

/// First child whose kind is a name token; returns its (real) text. Mirrors
/// `_get_definition_name`.
fn get_definition_name(node: Node, code: &str) -> Option<String> {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        let k = child.kind();
        if k == "identifier" || k == "name" || k == "type_identifier" || k == "property_identifier"
        {
            return Some(node_text(child, code).to_string());
        }
    }
    None
}

fn is_public_symbol(name: &str, language: CodeLanguage) -> bool {
    if name.is_empty() {
        return false;
    }
    if language == CodeLanguage::Go {
        return name.chars().next().is_some_and(|c| c.is_uppercase());
    }
    !name.starts_with('_')
}

// Symbol names are ASCII identifiers; CJK relevance queries have no spaces and
// use CJK/full-width punctuation, so the ASCII-only delimiter class would
// collapse the whole query into one blob and never isolate an ASCII name the
// user asked to keep.
static CONTEXT_DELIMS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static CJK_CHARS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();

/// Tokenize a relevance query for symbol-name matching (CJK-aware).
///
/// Returns (word set, lowercased query, has_cjk). CJK/full-width punctuation and
/// the ideographic space are delimiters so an ASCII symbol name wrapped in CJK
/// is still isolated as its own token.
fn query_context_tokens(context: &str) -> (BTreeSet<String>, String, bool) {
    if context.is_empty() {
        return (BTreeSet::new(), String::new(), false);
    }
    let lowered = context.to_lowercase();
    let delims = CONTEXT_DELIMS.get_or_init(|| {
        regex::Regex::new(r#"[\s,;:.()\[\]{}"'，、；：。．！？（）【】「」『』《》〈〉·…—　]+"#)
            .unwrap()
    });
    let words: BTreeSet<String> = delims
        .split(&lowered)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    let cjk = CJK_CHARS.get_or_init(|| {
        regex::Regex::new(r"[\u{3000}-\u{9fff}\u{ac00}-\u{d7af}\u{ff00}-\u{ffef}]").unwrap()
    });
    let has_cjk = cjk.is_match(&lowered);
    (words, lowered, has_cjk)
}

/// Whether the relevance query names this symbol.
///
/// Exact token match, or a substring fallback gated by len>3 for ASCII queries
/// (avoids spurious short-name matches) but relaxed for CJK queries -- a short
/// ASCII name glued to CJK has no delimiter to isolate it, so exact-match can't
/// fire and the guard would wrongly drop it.
fn symbol_in_context(
    name_lower: &str,
    words: &BTreeSet<String>,
    context_lower: &str,
    has_cjk: bool,
) -> bool {
    if words.is_empty() || name_lower.is_empty() {
        return false;
    }
    if words.contains(name_lower) {
        return true;
    }
    context_lower.contains(name_lower) && (name_lower.chars().count() > 3 || has_cjk)
}

/// Look up the allocated body-line limit for a function. `max_body_lines`
/// always acts as a hard cap. Mirrors `_get_body_limit`.
fn get_body_limit(
    func_name: Option<&str>,
    body_limits: &HashMap<String, i64>,
    max_body_lines: i64,
) -> i64 {
    if let Some(name) = func_name
        && !body_limits.is_empty()
        && let Some(&v) = body_limits.get(name)
    {
        return v.min(max_body_lines);
    }
    max_body_lines
}

/// Detect the indentation used in a list of code lines. Mirrors `_detect_indent`.
fn detect_indent(lines: &[&str]) -> String {
    for line in lines {
        if !line.trim().is_empty() {
            return leading_ws(line).to_string();
        }
    }
    "    ".to_string()
}

/// Leading-whitespace prefix of a line (`line[:len-len(lstrip)]`).
fn leading_ws(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}

/// Build the omitted-body comment with call info. Mirrors `_make_omitted_comment`.
fn make_omitted_comment(
    func_name: Option<&str>,
    omitted_count: i64,
    indent: &str,
    comment_prefix: &str,
    analysis: &SymbolAnalysis,
) -> String {
    let mut calls_info = String::new();
    if let Some(func_name) = func_name {
        // Candidate keys: the bare name first, then every qname ending in
        // `.func_name` (insertion order). Pick the first present in `calls`.
        let suffix = format!(".{func_name}");
        let mut candidates: Vec<&str> = vec![func_name];
        for (k, _) in &analysis.calls {
            if k.ends_with(&suffix) {
                candidates.push(k.as_str());
            }
        }
        for key in candidates {
            if let Some(called) = analysis.calls_of(key) {
                if !called.is_empty() {
                    // BTreeSet iterates sorted == Python sorted(called).
                    let sorted_calls: Vec<&str> =
                        called.iter().take(5).map(|s| s.as_str()).collect();
                    calls_info = format!("; calls: {}", sorted_calls.join(", "));
                    if called.len() > 5 {
                        calls_info.push_str(&format!(" +{} more", called.len() - 5));
                    }
                }
                break;
            }
        }
    }
    format!("{indent}{comment_prefix} [{omitted_count} lines omitted{calls_info}]")
}

/// Count ERROR + MISSING nodes (recursive). Mirrors `_count_error_nodes`.
fn count_error_nodes(node: Node) -> i64 {
    let mut count = 0;
    if node.kind() == "ERROR" || node.is_missing() {
        count += 1;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        count += count_error_nodes(child);
    }
    count
}

/// True if the tree contains an ERROR or MISSING node. Mirrors `_has_syntax_issues`.
fn has_syntax_issues(node: Node) -> bool {
    if node.kind() == "ERROR" || node.is_missing() {
        return true;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if has_syntax_issues(child) {
            return true;
        }
    }
    false
}

/// CPython `round(x)` (ndigits=None): nearest int, ties to even.
fn py_round_int(x: f64) -> i64 {
    let r = x.round(); // half away from zero == C round()
    if (x - r).abs() == 0.5 {
        // Halfway case: round to even.
        (2.0 * (x / 2.0).round()) as i64
    } else {
        r as i64
    }
}

/// CPython `round(x, 3)`: correctly-rounded to 3 decimals, ties to even.
/// Rust's `{:.3}` formatter is correctly rounded half-to-even, so format +
/// re-parse yields the same f64 CPython's dtoa-based rounding produces.
fn py_round3(x: f64) -> f64 {
    format!("{x:.3}").parse::<f64>().unwrap()
}

/// `len(text) // 4` over Unicode code points, min 1. Mirrors
/// `_estimate_tokens` with `tokenizer=None`.
fn estimate_tokens(text: &str) -> i64 {
    ((text.chars().count() / 4).max(1)) as i64
}

/// Parse `code` with the grammar for `language`. `None` for `Unknown` or on
/// parse failure.
fn parse_code(code: &str, language: CodeLanguage) -> Option<Tree> {
    let grammar = language.grammar()?;
    let mut parser = Parser::new();
    parser.set_language(&grammar).ok()?;
    parser.parse(code.as_bytes(), None)
}

/// First `n` Unicode code points of `s` (Python `s[:n]` for a `str`).
fn char_prefix(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

// ─── Language detection ─────────────────────────────────────────────────

mod prefilter {
    use std::sync::OnceLock;

    use regex::Regex;

    use super::CodeLanguage;

    /// (language, patterns) in the Python `_LANGUAGE_PREFILTER` insertion
    /// order — that order is the stable tie-break for detection.
    pub fn patterns() -> &'static [(CodeLanguage, Vec<Regex>)] {
        static P: OnceLock<Vec<(CodeLanguage, Vec<Regex>)>> = OnceLock::new();
        P.get_or_init(|| {
            let c = |s: &str| Regex::new(s).unwrap();
            vec![
                (
                    CodeLanguage::Python,
                    vec![
                        c(r"(?m)^\s*(def|class|import|from|async def)\s+\w+"),
                        c(r"(?m)^\s*@\w+"),
                        c(r#"(?m)^\s*""""#),
                        c(r"(?m)^\s*if __name__\s*=="),
                    ],
                ),
                (
                    CodeLanguage::Javascript,
                    vec![
                        c(r"(?m)^\s*(function|const|let|var|class|export)\s+\w+"),
                        c(r"(?m)^\s*async\s+(function|=>)"),
                        c(r"(?m)^\s*module\.exports"),
                        c(r#"(?m)^\s*(import|export)\s+.*\s+from\s+['"]"#),
                    ],
                ),
                (
                    CodeLanguage::Typescript,
                    vec![
                        c(r"(?m)^\s*(interface|type|enum|namespace)\s+\w+"),
                        c(r"(?m):\s*(string|number|boolean|any|void|Promise)\b"),
                    ],
                ),
                (
                    CodeLanguage::Go,
                    vec![
                        c(r"(?m)^\s*(func|type|package|import)\s+"),
                        c(r"(?m)^\s*func\s+\([^)]+\)\s+\w+"),
                        c(r"(?m)\bstruct\s*\{"),
                    ],
                ),
                (
                    CodeLanguage::Rust,
                    vec![
                        // Bare `use` is shared with Perl (`use strict;` opens
                        // nearly every Perl file): only a `::` path counts,
                        // which Perl preludes never have but Rust imports do.
                        c(r"(?m)^\s*(fn|struct|enum|impl|mod|pub)\s+"),
                        c(r"(?m)^\s*use\s+[\w:]*::"),
                        c(r"(?m)^\s*#\["),
                    ],
                ),
                (
                    CodeLanguage::Java,
                    vec![
                        c(r"(?m)^\s*(public|private|protected)\s+(class|interface|enum)"),
                        c(r"(?m)^\s*package\s+[\w.]+;"),
                    ],
                ),
                (
                    CodeLanguage::C,
                    vec![
                        c(r#"(?m)^\s*#include\s*[<"]"#),
                        c(r"(?m)^\s*(int|void|char|float|double)\s+\w+\s*\("),
                        c(r"(?m)^\s*typedef\s+"),
                    ],
                ),
                (
                    CodeLanguage::Cpp,
                    vec![
                        c(r#"(?m)^\s*#include\s*[<"]"#),
                        c(r"(?m)\bnamespace\s+\w+"),
                        c(r"(?m)::\w+"),
                    ],
                ),
                (
                    CodeLanguage::Perl,
                    vec![
                        // Deliberately no bare `[$@%]\w+` pattern: sigils alone
                        // match shell ($VAR), PHP ($sigil), decorators and
                        // JSDoc tags, and Perl's permissive grammar then
                        // accepts that non-Perl input as valid. Perl only
                        // competes with a line-anchored keyword behind it;
                        // anything weaker is left to Unknown (see the
                        // no-other-candidate gate in `detect_language`).
                        c(r"(?m)^\s*(sub|package|use|require)\s+[\w:]+"),
                        c(r"(?m)^\s*(my|our|local)\s+[\$@%]"),
                    ],
                ),
                (
                    CodeLanguage::CSharp,
                    vec![
                        c(r"(?m)^\s*using\s+[\w.]+\s*;"),
                        c(r"(?m)^\s*namespace\s+[\w.]+"),
                        c(concat!(
                            r"(?m)^\s*(public|private|protected|internal|sealed|static|abstract|partial)\s+",
                            r"(class|struct|record|interface|enum)\b"
                        )),
                        c(r"(?m)\bget;\s*set;"),
                    ],
                ),
                (
                    CodeLanguage::Php,
                    vec![
                        c(r"<\?php\b"),
                        c(r"(?m)^\s*namespace\s+[\w\\]+\s*;"),
                        c(r"(?m)^\s*use\s+[\w\\]+(\s+as\s+\w+)?\s*;"),
                        c(concat!(
                            r"(?m)^\s*(public|private|protected|static|abstract|final)?",
                            r"\s*function\s+\w+\s*\("
                        )),
                        c(r"(?m)\$this->|->\w+\s*\("),
                    ],
                ),
                (
                    CodeLanguage::Bash,
                    vec![
                        c(r"(?m)^\s*#!.*\b(?:bash|sh|zsh)\b"),
                        c(r"(?m)^\s*(?:if|then|elif|else|fi|for|while|until|do|done|case|esac|select)\b"),
                        c(r"(?m)^\s*(?:export|source|shopt|declare|local|alias|set|readonly|typeset)\b"),
                        c(r"(?m)\[\[.*\]\]|\$\{[^}]+\}|\$\([^)]+\)"),
                    ],
                ),
            ]
        })
    }
}

/// Detect the language of `code`. Mirrors `detect_language`: regex prefilter
/// → tree-sitter fewest-errors → regex-only fallback.
pub fn detect_language(code: &str) -> (CodeLanguage, f64) {
    if code.trim().is_empty() {
        return (CodeLanguage::Unknown, 0.0);
    }

    let sample = char_prefix(code, 5000);

    // Phase 1: prefilter scores, in fixed enum order.
    let mut candidates: Vec<(CodeLanguage, i64)> = Vec::new();
    for (lang, pats) in prefilter::patterns() {
        let mut score = 0i64;
        for pat in pats {
            score += pat.find_iter(&sample).count() as i64;
        }
        if score > 0 {
            candidates.push((*lang, score));
        }
    }

    if candidates.is_empty() {
        return (CodeLanguage::Unknown, 0.0);
    }

    // Perl's grammar accepts almost anything with a sigil in it, so a lone
    // Perl candidacy on keyword-less code is a misdetection until proven
    // otherwise: only let Perl compete when another language also matched
    // (then tree-sitter settles it) or the fence tag said perl outright
    // (handled by the caller via `coerce`, never reaching this gate).
    if candidates.len() == 1 && candidates[0].0 == CodeLanguage::Perl {
        return (CodeLanguage::Unknown, 0.0);
    }

    // Disambiguation: TS superset of JS; C++ superset of C.
    let get = |cs: &[(CodeLanguage, i64)], l: CodeLanguage| {
        cs.iter().find(|(x, _)| *x == l).map(|(_, s)| *s)
    };
    if let (Some(ts), Some(_js)) = (
        get(&candidates, CodeLanguage::Typescript),
        get(&candidates, CodeLanguage::Javascript),
    ) && ts >= 2
        && let Some(e) = candidates
            .iter_mut()
            .find(|(x, _)| *x == CodeLanguage::Javascript)
    {
        e.1 = 0;
    }
    if let (Some(cpp), Some(_c)) = (
        get(&candidates, CodeLanguage::Cpp),
        get(&candidates, CodeLanguage::C),
    ) && cpp >= 2
        && let Some(e) = candidates.iter_mut().find(|(x, _)| *x == CodeLanguage::C)
    {
        e.1 = 0;
    }
    // Rust vs C++: `::` paths are shared, so Rust code routinely nominates
    // Cpp. Any Rust prefilter hit (`fn`/`impl`/`mod`/`pub` line-starts, a
    // `::` import, `#[]`) is anchored Rust-only syntax, so Cpp stands down
    // when one fires. (`#include`, `namespace` still let real C++ win.)
    if let (Some(rust), Some(_cpp)) = (
        get(&candidates, CodeLanguage::Rust),
        get(&candidates, CodeLanguage::Cpp),
    ) && rust >= 1
        && let Some(e) = candidates.iter_mut().find(|(x, _)| *x == CodeLanguage::Cpp)
    {
        e.1 = 0;
    }

    // Phase 2: tree-sitter, fewest errors then most top-level children.
    // (tree-sitter is always available in the Rust port.)
    let code_bytes_src = char_prefix(code, 10000);
    let mut best_lang = CodeLanguage::Unknown;
    let mut min_errors = i64::MAX;
    let mut best_node_count: i64 = 0;

    // Sort candidates by score desc, stable (preserves enum order on ties).
    let mut sorted_candidates = candidates.clone();
    sorted_candidates.sort_by_key(|&(_, s)| std::cmp::Reverse(s));

    for (lang, _score) in &sorted_candidates {
        if *lang == CodeLanguage::Unknown || get(&candidates, *lang) == Some(0) {
            continue;
        }
        let Some(tree) = parse_code(&code_bytes_src, *lang) else {
            continue;
        };
        let root = tree.root_node();
        let error_count = count_error_nodes(root);
        let node_count = root.child_count() as i64;
        if error_count < min_errors || (error_count == min_errors && node_count > best_node_count) {
            min_errors = error_count;
            best_lang = *lang;
            best_node_count = node_count;
        }
    }

    if best_lang != CodeLanguage::Unknown {
        let total_lines = (code.trim().split('\n').count() as i64).max(1);
        let error_ratio = min_errors as f64 / total_lines as f64;
        // Python: max(0.3, min(1.0, 1.0 - error_ratio)) == clamp(0.3, 1.0).
        let confidence = (1.0 - error_ratio).clamp(0.3, 1.0);
        return (best_lang, confidence);
    }

    // Phase 3: regex-only fallback (first max in insertion order).
    let mut best = candidates[0];
    for &cand in &candidates[1..] {
        if cand.1 > best.1 {
            best = cand;
        }
    }
    if best.1 == 0 {
        return (CodeLanguage::Unknown, 0.0);
    }
    let confidence = (0.3 + best.1 as f64 * 0.1).min(1.0);
    (best.0, confidence)
}

mod syntax_breaker;
use syntax_breaker::*;
pub use syntax_breaker::{SyntaxBreakerLanguageStatus, syntax_breaker_status};

// ─── Compressor ─────────────────────────────────────────────────────────

/// AST-preserving code compressor. Construct with a config and call
/// [`CodeAwareCompressor::compress`].
#[derive(Debug, Clone)]
pub struct CodeAwareCompressor {
    pub config: CodeCompressorConfig,
    /// Consult and feed the process-wide syntax breaker. Off for the parity
    /// harness, whose results must not depend on fixture order; a deployment
    /// opts out with `HEADROOM_CODE_SYNTAX_BREAKER=0` instead.
    syntax_breaker: bool,
}

/// Shared per-compression context (source + parsed tables), to keep the
/// traversal methods' signatures small.
struct Ctx<'a> {
    code: &'a str,
    code_lines: Vec<&'a str>,
    language: CodeLanguage,
    lang: &'a LangConfig,
    body_limits: &'a HashMap<String, i64>,
    analysis: &'a SymbolAnalysis,
    config: &'a CodeCompressorConfig,
    /// Recovery pass: validate each candidate by splicing it back into the
    /// module and re-parsing, reverting just that node when it doesn't parse.
    /// Off for the first pass (the whole output is checked once at the end);
    /// switched on only for the Python retry after a failed whole-output check.
    recover_invalid_python_nodes: bool,
}

impl<'a> Ctx<'a> {
    /// Return `compressed` if splicing it in place of `node` leaves the module
    /// parseable, else the node's original text.
    ///
    /// Without this, one bad candidate invalidates the entire output and the
    /// compressor discards every other saving with it.
    fn validated_candidate(&self, node: Node, compressed: String) -> String {
        // Generalized beyond Python (upstream keeps the Python gate at
        // `code_compressor.py:1567`): the splice-and-reparse check below is
        // grammar-agnostic, so every language gets per-node reverts. The
        // flag keeps its upstream name for parity.
        if !self.recover_invalid_python_nodes {
            return compressed;
        }
        let original = &self.code[node.start_byte()..node.end_byte()];
        if compressed == original {
            return compressed;
        }
        let mut candidate_module = String::with_capacity(self.code.len() + compressed.len());
        candidate_module.push_str(&self.code[..node.start_byte()]);
        candidate_module.push_str(&compressed);
        candidate_module.push_str(&self.code[node.end_byte()..]);
        if verify_syntax_of(&candidate_module, self.language) {
            compressed
        } else {
            original.to_string()
        }
    }
}

impl CodeAwareCompressor {
    pub fn new(config: CodeCompressorConfig) -> Self {
        Self {
            config,
            syntax_breaker: true,
        }
    }

    /// Leave the process-wide syntax breaker alone: never skip a language
    /// because of it, never record an outcome into it.
    pub fn without_syntax_breaker(mut self) -> Self {
        self.syntax_breaker = false;
        self
    }

    /// Compress with all defaults (language auto-detect, no context). This
    /// is the path the parity recorder exercises (`compress(code)`).
    pub fn compress(&self, code: &str) -> CodeCompressionResult {
        self.compress_with(code, None, "")
    }

    /// Full compression entry point. `language` overrides detection;
    /// `context` boosts symbol importance for matching names. Mirrors
    /// `CodeAwareCompressor.compress` (with `tokenizer=None`).
    pub fn compress_with(
        &self,
        code: &str,
        language: Option<&str>,
        context: &str,
    ) -> CodeCompressionResult {
        if code.trim().is_empty() {
            return passthrough_result(code, 0, CodeLanguage::Unknown, 0.0);
        }

        let original_tokens = estimate_tokens(code);

        if original_tokens < self.config.min_tokens_for_compression {
            return passthrough_result(code, original_tokens, CodeLanguage::Unknown, 0.0);
        }

        // Detect or use the specified language. An explicit hint or fence tag
        // may be an alias (js/ts/py/…) or something we don't recognize —
        // `coerce` maps the aliases and yields `Unknown` for the rest, and an
        // unknown hint then falls back to CONTENT detection. Treating an
        // unrecognized tag as `Unknown` outright skipped code-aware compression
        // for the whole block.
        let explicit = language
            .map(|l| l.to_string())
            .or_else(|| self.config.language_hint.clone());
        let (detected_lang, confidence) = match explicit {
            Some(hint) => match CodeLanguage::coerce(&hint) {
                CodeLanguage::Unknown => detect_language(code),
                lang => (lang, 1.0),
            },
            None => detect_language(code),
        };

        // Unknown language → fallback (Kompress) or passthrough.
        if detected_lang == CodeLanguage::Unknown {
            // Kompress fallback is delegated to the live-zone dispatcher in
            // the Rust port (the engine doesn't own the model); fixtures are
            // recorded with fallback_to_kompress=False, so this is the
            // passthrough branch.
            return CodeCompressionResult {
                language: CodeLanguage::Unknown,
                language_confidence: 0.0,
                ..passthrough_result(code, original_tokens, CodeLanguage::Unknown, 0.0)
            };
        }

        // Bash control-flow is recognized and parsed for validation, but is
        // not rewritten: shell `then`/`fi`, `do`/`done`, `esac` delimiters
        // are anonymous grammar tokens the generic AST reassembler cannot
        // preserve. Returning the validated source keeps shell scripts
        // byte-for-byte intact instead of risking lossy fallback.
        if detected_lang == CodeLanguage::Bash {
            // Validate only when a parser exists. Without one there is
            // nothing to validate against, and the source is returned
            // unchanged either way — report it as valid rather than as
            // broken.
            let syntax_valid = match parse_code(code, detected_lang) {
                Some(tree) => !has_syntax_issues(tree.root_node()),
                None => true,
            };
            return CodeCompressionResult {
                compressed: code.to_string(),
                original: code.to_string(),
                original_tokens,
                compressed_tokens: original_tokens,
                compression_ratio: 1.0,
                language: detected_lang,
                language_confidence: confidence,
                preserved_imports: 0,
                preserved_signatures: 0,
                compressed_bodies: 0,
                syntax_valid,
                cache_key: None,
                symbol_scores: Vec::new(),
            };
        }

        // A language that keeps failing its own output validation gets its
        // attempts paused (see `record_syntax_outcome`) — return the original
        // without paying the parse/compress latency for work that would be
        // discarded anyway.
        if self.syntax_breaker && syntax_breaker_open(detected_lang.value()) {
            return passthrough_result(code, original_tokens, detected_lang, confidence);
        }

        // Python rejects `cat -n`-style line-numbered text (a Read tool
        // result) at `ast.parse`; tree-sitter recovers from it and would let
        // a rewrite through, so detect it and treat it as invalid input.
        if detected_lang == CodeLanguage::Python && is_line_numbered(code) {
            return CodeCompressionResult {
                syntax_valid: false,
                ..passthrough_result(code, original_tokens, detected_lang, confidence)
            };
        }

        // Parse + compress (tree-sitter always available here).
        let Some((compressed, structure, symbol_scores)) =
            self.compress_with_ast(code, detected_lang, context, false)
        else {
            // AST exception path → fallback/passthrough.
            return passthrough_result(code, original_tokens, detected_lang, confidence);
        };

        let mut compressed = compressed;
        let mut structure = structure;
        let mut symbol_scores = symbol_scores;
        let mut compressed_tokens = estimate_tokens(&compressed);

        // Verify syntax validity (ERROR + MISSING).
        let mut syntax_valid = self.verify_syntax(&compressed, detected_lang);

        // Input validity gates both recovery and the breaker verdict below:
        // re-compressing already-broken input can't produce anything
        // trustworthy, and a fragment that never parsed must not count
        // against the grammar. Debug-level so hot loops don't pay log
        // volume; the per-language split it produces is what separates a
        // compressor bug from input noise.
        let input_valid = self.verify_syntax(code, detected_lang);
        tracing::debug!(
            event = "code_syntax_verdict",
            language = detected_lang.value(),
            input_valid,
            output_valid = syntax_valid,
            "code-aware compression syntax verdict"
        );

        // Recovery retry: one bad candidate would otherwise sink the entire
        // output and we'd serve the original uncompressed. If the SOURCE was
        // valid, redo the pass validating each candidate individually so
        // only the offending nodes revert and the rest of the saving survives.
        // Generalized beyond Python (upstream gates on Python): the per-node
        // check is grammar-agnostic.
        if !syntax_valid
            && input_valid
            && let Some((c, st, sc)) = self.compress_with_ast(code, detected_lang, context, true)
        {
            compressed = c;
            structure = st;
            symbol_scores = sc;
            compressed_tokens = estimate_tokens(&compressed);
            syntax_valid = self.verify_syntax(&compressed, detected_lang);
        }

        // A fragment (an offset Read, a file cut mid-function) was invalid
        // before compression: it goes back unchanged, flagged invalid, and is
        // not blamed on the compressor (upstream #4975).
        if !syntax_valid && !input_valid {
            return CodeCompressionResult {
                syntax_valid: false,
                ..passthrough_result(code, original_tokens, detected_lang, confidence)
            };
        }

        // The verdict feeds the breaker only for parseable input: punishing
        // the grammar for fragments it never could parse masks real
        // compressor bugs behind input noise. Skips are counted per language
        // and reported on the trip line.
        if self.syntax_breaker {
            if input_valid {
                record_syntax_outcome(detected_lang.value(), syntax_valid);
            } else {
                record_syntax_input_skipped(detected_lang.value());
            }
        }

        // Still broken → never serve invalid code.
        if !syntax_valid {
            return passthrough_result(code, original_tokens, detected_lang, confidence);
        }

        // Never grow the input: a rewrite ships only when strictly shorter.
        if compressed != code && compressed.chars().count() >= code.chars().count() {
            return passthrough_result(code, original_tokens, detected_lang, confidence);
        }

        let ratio = compressed_tokens as f64 / original_tokens.max(1) as f64;

        // Guard against over-aggressive compression (data loss).
        if ratio < 0.05 {
            return passthrough_result(code, original_tokens, detected_lang, confidence);
        }

        // CCR offload (enable_ccr && ratio < 0.8) is owned by the dispatcher
        // in the Rust port; fixtures record with enable_ccr=False so
        // `cache_key` stays None and no marker is appended.

        CodeCompressionResult {
            compressed,
            original: code.to_string(),
            original_tokens,
            compressed_tokens,
            compression_ratio: ratio,
            language: detected_lang,
            language_confidence: confidence,
            preserved_imports: structure.imports.len() as i64,
            preserved_signatures: structure.function_signatures.len() as i64,
            compressed_bodies: structure.function_bodies.len() as i64,
            syntax_valid,
            cache_key: None,
            symbol_scores,
        }
    }

    /// Parse + analyze + extract + assemble. Returns
    /// `(compressed, structure, symbol_scores)`. `None` mirrors the Python
    /// `except Exception` fallback (here only reachable on a parse miss).
    fn compress_with_ast(
        &self,
        code: &str,
        language: CodeLanguage,
        context: &str,
        recover_invalid_python_nodes: bool,
    ) -> Option<AstCompression> {
        let tree = parse_code(code, language)?;
        let root = tree.root_node();

        let analysis = self.analyze_symbol_importance(root, code, language, context);
        let body_limits = self.allocate_body_budget(&analysis, code);

        let lang = lang_config(language);
        let (structure, symbol_scores) = if let Some(lang) = lang {
            let code_lines: Vec<&str> = code.split('\n').collect();
            let ctx = Ctx {
                code,
                code_lines,
                language,
                lang: &lang,
                body_limits: &body_limits,
                analysis: &analysis,
                config: &self.config,
                recover_invalid_python_nodes,
            };
            let structure = ctx.extract_structure(root);
            // Expose scores under short names (max per short name).
            let mut symbol_scores: Vec<(String, f64)> = Vec::new();
            for (qname, score) in &analysis.scores {
                let short = analysis
                    .bare_names
                    .get(qname)
                    .cloned()
                    .unwrap_or_else(|| qname.clone());
                if let Some(existing) = symbol_scores.iter_mut().find(|(k, _)| *k == short) {
                    if *score > existing.1 {
                        existing.1 = *score;
                    }
                } else {
                    symbol_scores.push((short, *score));
                }
            }
            (structure, symbol_scores)
        } else {
            (extract_generic_structure(code), Vec::new())
        };

        let compressed = assemble_compressed(&structure);
        Some((compressed, structure, symbol_scores))
    }

    /// Verify that `code` re-parses without ERROR/MISSING. Mirrors `_verify_syntax`.
    fn verify_syntax(&self, code: &str, language: CodeLanguage) -> bool {
        verify_syntax_of(code, language)
    }
}

/// Free-function form of [`CodeAwareCompressor::verify_syntax`], so the
/// per-candidate validator in [`Ctx`] can reach it without a compressor handle.
fn verify_syntax_of(code: &str, language: CodeLanguage) -> bool {
    match parse_code(code, language) {
        Some(tree) => !has_syntax_issues(tree.root_node()),
        None => false,
    }
}

/// True when `code` is `cat -n`-style line-numbered text (`  12\tline` or
/// `12→line`), as a Read tool result is: the first non-blank line and at
/// least half of all non-blank lines carry a line-number prefix.
fn is_line_numbered(code: &str) -> bool {
    fn numbered(line: &str) -> bool {
        let rest = line.trim_start_matches([' ', '\t']);
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        digits > 0 && (rest[digits..].starts_with('\t') || rest[digits..].starts_with('→'))
    }
    let mut lines = code.lines().filter(|l| !l.trim().is_empty());
    let Some(first) = lines.next() else {
        return false;
    };
    if !numbered(first) {
        return false;
    }
    let (mut total, mut hits) = (1usize, 1usize);
    for line in lines {
        total += 1;
        hits += usize::from(numbered(line));
    }
    hits * 2 >= total
}

/// The serialized result the Rust port must produce for a result recorded
/// from the Python reference. The port never ships a rewrite that is not
/// strictly shorter than its input; where the reference grows the input
/// (e.g. a C++ namespace re-emitted next to its extracted members), the
/// expected result is the passthrough. Used by the parity comparators.
pub fn expected_parity_output(recorded: &serde_json::Value) -> serde_json::Value {
    let (Some(original), Some(compressed)) = (
        recorded["original"].as_str(),
        recorded["compressed"].as_str(),
    ) else {
        return recorded.clone();
    };
    if compressed == original || compressed.chars().count() < original.chars().count() {
        return recorded.clone();
    }
    let mut passthrough = recorded.clone();
    passthrough["compressed"] = serde_json::json!(original);
    passthrough["compressed_tokens"] = recorded["original_tokens"].clone();
    passthrough["compression_ratio"] = serde_json::json!(1.0);
    passthrough["preserved_imports"] = serde_json::json!(0);
    passthrough["preserved_signatures"] = serde_json::json!(0);
    passthrough["compressed_bodies"] = serde_json::json!(0);
    passthrough["symbol_scores"] = serde_json::json!({});
    passthrough["syntax_valid"] = serde_json::json!(true);
    passthrough
}

/// Build a passthrough result (compressed == original). Used for every
/// short-circuit / fallback branch.
fn passthrough_result(
    code: &str,
    original_tokens: i64,
    language: CodeLanguage,
    confidence: f64,
) -> CodeCompressionResult {
    CodeCompressionResult {
        compressed: code.to_string(),
        original: code.to_string(),
        original_tokens,
        compressed_tokens: original_tokens,
        compression_ratio: 1.0,
        language,
        language_confidence: confidence,
        preserved_imports: 0,
        preserved_signatures: 0,
        compressed_bodies: 0,
        syntax_valid: true,
        cache_key: None,
        symbol_scores: Vec::new(),
    }
}

fn extract_generic_structure(code: &str) -> CodeStructure {
    CodeStructure {
        other: code.split('\n').map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

/// Assemble compressed code from structure. Mirrors `_assemble_compressed`.
fn assemble_compressed(structure: &CodeStructure) -> String {
    let mut parts: Vec<String> = Vec::new();
    let push_section = |parts: &mut Vec<String>, section: &[String]| {
        if !section.is_empty() {
            parts.extend(section.iter().cloned());
            parts.push(String::new());
        }
    };
    push_section(&mut parts, &structure.header_code);
    push_section(&mut parts, &structure.imports);
    push_section(&mut parts, &structure.type_definitions);
    push_section(&mut parts, &structure.class_definitions);
    push_section(&mut parts, &structure.function_signatures);
    push_section(&mut parts, &structure.top_level_code);
    if !structure.other.is_empty() {
        parts.extend(structure.other.iter().cloned());
    }
    // Remove trailing blank lines.
    while let Some(last) = parts.last() {
        if last.trim().is_empty() {
            parts.pop();
        } else {
            break;
        }
    }
    parts.join("\n")
}

// ─── Symbol importance + body budget (impl CodeAwareCompressor) ─────────

/// Insertion-ordered put: update value if key present (keeps position),
/// else append. Mirrors Python dict assignment semantics.
fn ordered_put<V>(v: &mut Vec<(String, V)>, key: String, val: V) {
    if let Some(e) = v.iter_mut().find(|(k, _)| *k == key) {
        e.1 = val;
    } else {
        v.push((key, val));
    }
}

impl CodeAwareCompressor {
    /// Distribution-based symbol importance. Mirrors `_analyze_symbol_importance`.
    fn analyze_symbol_importance(
        &self,
        root: Node,
        code: &str,
        language: CodeLanguage,
        context: &str,
    ) -> SymbolAnalysis {
        if !self.config.semantic_analysis {
            return SymbolAnalysis::default();
        }
        let Some(lang) = lang_config(language) else {
            return SymbolAnalysis::default();
        };

        let is_def = |k: &str| lang.is_function(k) || lang.is_class(k);

        // Pass 1: collect definitions with qualified names (DFS, ordered).
        let mut definitions: Vec<(String, Node)> = Vec::new();
        let mut bare_names: HashMap<String, String> = HashMap::new();
        collect_definitions(
            root,
            "",
            code,
            &is_def,
            lang.decorator_node,
            &mut definitions,
            &mut bare_names,
        );
        if definitions.is_empty() {
            return SymbolAnalysis::default();
        }

        // Pass 2: collect all identifiers (short name → count).
        let mut all_identifiers: HashMap<String, i64> = HashMap::new();
        collect_identifiers(root, code, &mut all_identifiers);

        // Pass 3: call relationships + body sizes.
        let defined_short_names: BTreeSet<String> = bare_names.values().cloned().collect();
        let mut function_calls: Vec<(String, BTreeSet<String>)> = Vec::new();
        let mut body_line_counts: HashMap<String, i64> = HashMap::new();
        for (qname, node) in &definitions {
            let func_short = bare_names.get(qname).cloned().unwrap_or_default();
            let mut calls: BTreeSet<String> = BTreeSet::new();
            collect_calls(*node, code, &defined_short_names, &func_short, &mut calls);
            function_calls.push((qname.clone(), calls));
            let text = node_text(*node, code);
            let line_count = text.split('\n').count() as i64;
            body_line_counts.insert(qname.clone(), (line_count - 2).max(1));
        }

        // Reference counts: subtract definition occurrences.
        let mut short_name_def_count: HashMap<String, i64> = HashMap::new();
        for short in bare_names.values() {
            *short_name_def_count.entry(short.clone()).or_insert(0) += 1;
        }
        let mut ref_counts: HashMap<String, i64> = HashMap::new();
        for (qname, _) in &definitions {
            let short = &bare_names[qname];
            let count = *all_identifiers.get(short).unwrap_or(&0);
            let def_count = *short_name_def_count.get(short).unwrap_or(&1);
            ref_counts.insert(qname.clone(), (count - def_count).max(0));
        }

        // Context words (empty when context is ""). CJK-aware tokenization so
        // an ASCII symbol name wrapped in CJK punctuation is still isolated.
        let (context_words, context_lower, context_has_cjk) = query_context_tokens(context);

        // Raw importance signals per symbol.
        let mut raw_signals: Vec<(String, f64)> = Vec::new();
        for (qname, _) in &definitions {
            let short = bare_names[qname].clone();
            let refs = *ref_counts.get(qname).unwrap_or(&0);
            let fan_out = function_calls
                .iter()
                .find(|(k, _)| k == qname)
                .map(|(_, s)| s.len())
                .unwrap_or(0) as f64;
            let is_public = is_public_symbol(&short, language);

            let mut raw = refs as f64;
            raw += if is_public { 1.0 } else { 0.0 };
            raw += fan_out * 0.5;

            // Language conventions are mutually exclusive, so collapsing the
            // nested guards preserves the reference's branch behavior.
            if language == CodeLanguage::Python && short.starts_with("__") && short.ends_with("__")
            {
                raw += 2.0;
            } else if language == CodeLanguage::Go
                && short.chars().next().is_some_and(|c| c.is_uppercase())
            {
                raw += 1.0;
            }

            // Context boost: the relevance query named this symbol.
            if symbol_in_context(
                &short.to_lowercase(),
                &context_words,
                &context_lower,
                context_has_cjk,
            ) {
                raw += 3.0;
            }
            raw_signals.push((qname.clone(), raw));
        }

        // Min-max normalization to [0, 1], round-3.
        let values: Vec<f64> = raw_signals.iter().map(|(_, v)| *v).collect();
        let min_val = values.iter().cloned().fold(f64::INFINITY, f64::min);
        let max_val = values.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        let range_val = max_val - min_val;

        let mut scores: Vec<(String, f64)> = Vec::new();
        if range_val > 0.0 {
            for (name, v) in &raw_signals {
                scores.push((name.clone(), py_round3((v - min_val) / range_val)));
            }
        } else {
            for (name, _) in &raw_signals {
                scores.push((name.clone(), 0.5));
            }
        }

        SymbolAnalysis {
            scores,
            calls: function_calls,
            bare_names,
            body_line_counts,
        }
    }

    /// Allocate per-symbol body-line budgets. Mirrors `_allocate_body_budget`.
    fn allocate_body_budget(&self, analysis: &SymbolAnalysis, code: &str) -> HashMap<String, i64> {
        if analysis.scores.is_empty() || analysis.body_line_counts.is_empty() {
            return HashMap::new();
        }
        let target_rate = self.config.target_compression_rate;
        let total_lines = code.trim().split('\n').count() as i64;
        let total_body_lines: i64 = analysis.body_line_counts.values().sum();
        let fixed_lines = (total_lines - total_body_lines).max(0);
        let target_total = total_lines as f64 * target_rate;
        let body_budget = (target_total - fixed_lines as f64).max(0.0);

        if total_body_lines == 0 {
            return HashMap::new();
        }

        let score_floor = 0.05;
        // weights keyed by qname, in scores order.
        let mut weights: Vec<(String, f64)> = Vec::new();
        for (name, score) in &analysis.scores {
            let s = score.max(score_floor);
            let size = *analysis.body_line_counts.get(name).unwrap_or(&0);
            weights.push((name.clone(), s * size as f64));
        }
        let total_weight: f64 = weights.iter().map(|(_, w)| *w).sum();

        let mut limits: HashMap<String, i64> = HashMap::new();
        if total_weight == 0.0 {
            let per_func = (body_budget / (analysis.scores.len().max(1) as f64))
                .trunc()
                .max(0.0) as i64;
            for (name, _) in &analysis.scores {
                let size = *analysis.body_line_counts.get(name).unwrap_or(&0);
                limits.insert(name.clone(), per_func.min(size));
            }
            return limits;
        }

        for (qname, _) in &analysis.scores {
            let weight = weights
                .iter()
                .find(|(k, _)| k == qname)
                .map(|(_, w)| *w)
                .unwrap_or(0.0);
            let allocation = body_budget * weight / total_weight;
            let max_lines = *analysis.body_line_counts.get(qname).unwrap_or(&0);
            let limit = py_round_int(allocation).min(max_lines);
            limits.insert(qname.clone(), limit);
            let short = analysis
                .bare_names
                .get(qname)
                .cloned()
                .unwrap_or_else(|| qname.clone());
            match limits.get(&short) {
                Some(&existing) if limit <= existing => {}
                _ => {
                    limits.insert(short, limit);
                }
            }
        }
        limits
    }
}

/// DFS collect of qualified definition names → node. Mirrors the nested
/// `collect_definitions` closure.
fn collect_definitions<'t>(
    node: Node<'t>,
    parent_name: &str,
    code: &str,
    is_def: &dyn Fn(&str) -> bool,
    decorator_node: Option<&str>,
    definitions: &mut Vec<(String, Node<'t>)>,
    bare_names: &mut HashMap<String, String>,
) {
    let nt = node.kind();
    if is_def(nt)
        && let Some(short) = get_definition_name(node, code)
    {
        let qualified = if parent_name.is_empty() {
            short.clone()
        } else {
            format!("{parent_name}.{short}")
        };
        ordered_put(definitions, qualified.clone(), node);
        bare_names.insert(qualified.clone(), short);
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            collect_definitions(
                child,
                &qualified,
                code,
                is_def,
                decorator_node,
                definitions,
                bare_names,
            );
        }
        return;
    }
    if let Some(dn) = decorator_node
        && nt == dn
    {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if is_def(child.kind())
                && let Some(short) = get_definition_name(child, code)
            {
                let qualified = if parent_name.is_empty() {
                    short.clone()
                } else {
                    format!("{parent_name}.{short}")
                };
                ordered_put(definitions, qualified.clone(), child);
                bare_names.insert(qualified.clone(), short);
                let mut gc = child.walk();
                for grandchild in child.children(&mut gc) {
                    collect_definitions(
                        grandchild,
                        &qualified,
                        code,
                        is_def,
                        decorator_node,
                        definitions,
                        bare_names,
                    );
                }
                return;
            }
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_definitions(
            child,
            parent_name,
            code,
            is_def,
            decorator_node,
            definitions,
            bare_names,
        );
    }
}

/// DFS count of identifier-like nodes by (real) text. Mirrors `collect_identifiers`.
fn collect_identifiers(node: Node, code: &str, out: &mut HashMap<String, i64>) {
    let k = node.kind();
    if k == "identifier" || k == "property_identifier" || k == "type_identifier" {
        let name = node_text(node, code).to_string();
        *out.entry(name).or_insert(0) += 1;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_identifiers(child, code, out);
    }
}

/// DFS collect of calls within a function. Mirrors `collect_calls_in_function`.
fn collect_calls(
    node: Node,
    code: &str,
    defined_short_names: &BTreeSet<String>,
    func_short: &str,
    calls: &mut BTreeSet<String>,
) {
    let k = node.kind();
    if k == "identifier" || k == "property_identifier" {
        let name = node_text(node, code);
        if defined_short_names.contains(name) && name != func_short {
            calls.insert(name.to_string());
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_calls(child, code, defined_short_names, func_short, calls);
    }
}

// ─── Structure extraction (impl Ctx) ────────────────────────────────────

impl<'a> Ctx<'a> {
    fn node_text(&self, node: Node) -> &'a str {
        &self.code[node.start_byte()..node.end_byte()]
    }

    /// Lines `code_lines[start..=end]` joined with `\n`.
    fn lines_joined(&self, start: usize, end_inclusive: usize) -> String {
        self.code_lines[start..=end_inclusive].join("\n")
    }

    /// Extract structure from the AST. Mirrors `_extract_structure`.
    fn extract_structure(&self, root: Node) -> CodeStructure {
        let mut structure = CodeStructure::default();
        let mut captured: std::collections::HashSet<(usize, usize)> =
            std::collections::HashSet::new();
        self.visit(root, &mut structure, &mut captured);

        // Top-level children not captured → top_level_code, except those that
        // end before the first captured node: those are file headers and keep
        // their place at the top (see `CodeStructure::header_code`).
        let first_captured = captured.iter().map(|&(s, _)| s).min();
        let python = self.language == CodeLanguage::Python;
        let mut demoted: Vec<usize> = Vec::new();
        let mut saw_top_level_code = false;
        let mut cursor = root.walk();
        for child in root.children(&mut cursor) {
            let range = (child.start_byte(), child.end_byte());
            let kind = child.kind();
            if captured.contains(&range) {
                // Python runs top-level statements in source order: in
                // `import sys; sys.path.insert(0, 'vendor'); import plugin`
                // hoisting the last import breaks it. Emit such imports in
                // place with the rest of the top-level code (upstream
                // 54f48fb1c). Its `reorder_unsafe` bail-out for declarations
                // after top-level code is not ported: any module constant
                // above the first def would forfeit compression.
                if python
                    && saw_top_level_code
                    && self.lang.is_import(kind)
                    && let Some(i) = structure
                        .import_starts
                        .iter()
                        .position(|&s| s == child.start_byte())
                {
                    structure.top_level_code.push(structure.imports[i].clone());
                    demoted.push(i);
                }
                continue;
            }
            // In Python a `;` between two statements on one line is a
            // root-level anonymous token; emitted alone it becomes a bare `;`
            // line and invalidates the output.
            // Python only: upstream skips it for every language, but Perl
            // keeps a statement's `;` as a separate root sibling, and dropping
            // it joins two statements and forfeits the compression.
            if python && !child.is_named() && (kind == ";" || kind == ",") {
                continue;
            }
            let text = self.node_text(child).trim();
            if !text.is_empty() {
                if first_captured.is_some_and(|f| child.end_byte() <= f) {
                    structure.header_code.push(text.to_string());
                } else {
                    structure.top_level_code.push(text.to_string());
                    saw_top_level_code = true;
                }
            }
        }
        if !demoted.is_empty() {
            let mut i = 0;
            structure.imports.retain(|_| {
                let keep = !demoted.contains(&i);
                i += 1;
                keep
            });
        }
        structure
    }

    /// Collect contiguous comment and attribute siblings preceding `node`.
    ///
    /// Doc comments and Rust outer attributes are top-level SIBLINGS of the
    /// declaration they decorate, not children of it. Left uncaptured they
    /// fall through to the leftover top-level sweep and get grouped away from
    /// the declaration; an orphaned attribute at the end of the output makes
    /// rustc fail with `expected item after attributes`, which tree-sitter
    /// does not catch.
    ///
    /// Comments attach only with no blank line before the node (or before the
    /// next sibling down). Attributes always attach: Rust permits blank lines
    /// and comments between an outer attribute and its item. A detached
    /// comment is skipped, not captured, so an attribute behind it is still
    /// reached. Mirrors `_get_leading_comment_text` (upstream 7c150ec6b).
    ///
    /// Records the captured byte ranges in `captured` so the sweep skips them.
    fn leading_comment_text(
        &self,
        node: Node,
        captured: &mut std::collections::HashSet<(usize, usize)>,
    ) -> String {
        const COMMENT_NODE_TYPES: [&str; 3] = ["comment", "line_comment", "block_comment"];
        const ATTACHED_NODE_TYPES: [&str; 1] = ["attribute_item"];
        let mut preamble: Vec<Node> = Vec::new();
        let mut sibling = node.prev_sibling();
        let mut anchor_row = node.start_position().row;
        while let Some(sib) = sibling {
            let attached = ATTACHED_NODE_TYPES.contains(&sib.kind());
            if !attached && !COMMENT_NODE_TYPES.contains(&sib.kind()) {
                break;
            }
            // `<= 1` means "no blank line between"; saturating because a
            // sibling can't start after the anchor, but underflow would wrap.
            if attached || anchor_row.saturating_sub(sib.end_position().row) <= 1 {
                preamble.push(sib);
                anchor_row = sib.start_position().row;
            }
            sibling = sib.prev_sibling();
        }
        if preamble.is_empty() {
            return String::new();
        }
        preamble.reverse();
        let mut out = String::new();
        for c in &preamble {
            captured.insert((c.start_byte(), c.end_byte()));
            if !out.is_empty() {
                out.push('\n');
            }
            // Rust line comments carry their trailing newline in the node
            // text; strip it so joining does not add blank lines.
            out.push_str(self.node_text(*c).trim_end_matches('\n'));
        }
        out.push('\n');
        out
    }

    /// Dispatch a single AST node to its structure-extraction arm.
    ///
    /// Pure dispatcher: each `visit_*` arm below returns `true` when it
    /// handles the node, mirroring the original early-`return` chain. Order
    /// is load-bearing (package → import → export → decorator → function →
    /// opaque → container → class → type → recurse) and unchanged.
    ///
    /// `structure` + `captured` stay shared `&mut` out-params threaded through
    /// every arm (same as the Python closure over `structure` /
    /// `captured_byte_ranges`): the aliasing risk is known and kept as-is.
    fn visit(
        &self,
        node: Node,
        structure: &mut CodeStructure,
        captured: &mut std::collections::HashSet<(usize, usize)>,
    ) {
        let nt = node.kind();
        let range = (node.start_byte(), node.end_byte());

        if self.visit_package(node, nt, range, structure, captured) {
            return;
        }
        if self.visit_import(node, nt, range, structure, captured) {
            return;
        }
        if self.visit_export(node, nt, range, structure, captured) {
            return;
        }
        if self.visit_decorated(node, nt, range, structure, captured) {
            return;
        }
        if self.visit_function(node, nt, range, structure, captured) {
            return;
        }
        if self.visit_opaque(node, nt, range, structure, captured) {
            return;
        }
        if self.visit_container(node, nt, range, structure, captured) {
            return;
        }
        if self.visit_class(node, nt, range, structure, captured) {
            return;
        }
        if self.visit_type(node, nt, range, structure, captured) {
            return;
        }
        self.visit_children(node, structure, captured);
    }

    // Package declarations (Go, Java).
    fn visit_package(
        &self,
        node: Node,
        nt: &str,
        range: (usize, usize),
        structure: &mut CodeStructure,
        captured: &mut std::collections::HashSet<(usize, usize)>,
    ) -> bool {
        if self.lang.package_node != Some(nt) {
            return false;
        }
        let leading = self.leading_comment_text(node, captured);
        structure.imports.insert(0, leading + self.node_text(node));
        captured.insert(range);
        true
    }

    // Import statements.
    fn visit_import(
        &self,
        node: Node,
        nt: &str,
        range: (usize, usize),
        structure: &mut CodeStructure,
        captured: &mut std::collections::HashSet<(usize, usize)>,
    ) -> bool {
        if !self.lang.is_import(nt) {
            return false;
        }
        let leading = self.leading_comment_text(node, captured);
        structure.imports.push(leading + self.node_text(node));
        structure.import_starts.push(node.start_byte());
        captured.insert(range);
        true
    }

    // Export statements (JS/TS).
    fn visit_export(
        &self,
        node: Node,
        nt: &str,
        range: (usize, usize),
        structure: &mut CodeStructure,
        captured: &mut std::collections::HashSet<(usize, usize)>,
    ) -> bool {
        if nt != "export_statement" {
            return false;
        }
        let leading = self.leading_comment_text(node, captured);
        let mut has_func_or_class = false;
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            let ck = child.kind();
            let is_class = self.lang.is_class(ck) || ck == "class";
            if self.lang.is_function(ck) || is_class {
                has_func_or_class = true;
                let compressed = if is_class {
                    if child.start_position().row < child.end_position().row {
                        // `compress_class_ast` slices whole lines from column 0,
                        // which already includes the same-line `export ` prefix.
                        let raw = self.compress_class_ast(child);
                        let col = child.start_position().column;
                        if col > 0 && raw.len() >= col && raw.is_char_boundary(col) {
                            raw[col..].to_string()
                        } else {
                            raw
                        }
                    } else {
                        self.node_text(child).to_string()
                    }
                } else {
                    self.compress_function_ast(child)
                };
                let export_prefix = &self.code[node.start_byte()..child.start_byte()];
                let export_suffix = &self.code[child.end_byte()..node.end_byte()];
                let full = if is_class {
                    format!("{leading}{export_prefix}{compressed}{export_suffix}")
                } else {
                    format!("{export_prefix}{compressed}{export_suffix}")
                };
                structure.function_signatures.push(full);
                break;
            }
        }
        if !has_func_or_class {
            structure.imports.push(leading + self.node_text(node));
        }
        captured.insert(range);
        true
    }

    // Decorated definitions (Python).
    fn visit_decorated(
        &self,
        node: Node,
        nt: &str,
        range: (usize, usize),
        structure: &mut CodeStructure,
        captured: &mut std::collections::HashSet<(usize, usize)>,
    ) -> bool {
        if self.lang.decorator_node != Some(nt) {
            return false;
        }
        let leading = self.leading_comment_text(node, captured);
        let mut decorator_text: Vec<String> = Vec::new();
        let mut definition_compressed: Option<String> = None;
        let mut has_class_child = false;
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            let ck = child.kind();
            if ck == "decorator" {
                decorator_text.push(self.node_text(child).to_string());
            } else if self.lang.is_function(ck) {
                definition_compressed = Some(self.compress_function_ast(child));
            } else if self.lang.is_class(ck) {
                definition_compressed = Some(self.compress_class_ast(child));
            }
            if self.lang.is_class(ck) {
                has_class_child = true;
            }
        }
        match definition_compressed {
            Some(def) if !decorator_text.is_empty() => {
                let full_def = format!("{leading}{}\n{}", decorator_text.join("\n"), def);
                if has_class_child {
                    structure.class_definitions.push(full_def);
                } else {
                    structure.function_signatures.push(full_def);
                }
            }
            Some(def) => structure.function_signatures.push(leading + &def),
            None => {}
        }
        captured.insert(range);
        true
    }

    // Function/method definitions.
    fn visit_function(
        &self,
        node: Node,
        nt: &str,
        range: (usize, usize),
        structure: &mut CodeStructure,
        captured: &mut std::collections::HashSet<(usize, usize)>,
    ) -> bool {
        if !self.lang.is_function(nt) {
            return false;
        }
        let leading = self.leading_comment_text(node, captured);
        let compressed = self.compress_function_ast(node);
        structure
            .function_signatures
            .push(leading + &self.validated_candidate(node, compressed));
        captured.insert(range);
        true
    }

    // Opaque nodes (C# `preproc_if`): keep verbatim rather than descend.
    // Their branches can each be individually unparseable, so compressing
    // the pieces risks emitting code that doesn't build. A block that
    // contains ONLY imports is emitted WITH the imports — C# `using`
    // directives must precede type declarations, so appending it as
    // trailing top-level code would produce invalid output and lose the
    // whole compression.
    fn visit_opaque(
        &self,
        node: Node,
        nt: &str,
        range: (usize, usize),
        structure: &mut CodeStructure,
        captured: &mut std::collections::HashSet<(usize, usize)>,
    ) -> bool {
        if !self.lang.opaque_node_types.contains(&nt) {
            return false;
        }
        let mut cursor = node.walk();
        let child_kinds: Vec<&str> = node.named_children(&mut cursor).map(|c| c.kind()).collect();
        let has_import = child_kinds.iter().any(|t| self.lang.is_import(t));
        let has_declaration = child_kinds.iter().any(|t| {
            self.lang.is_class(t)
                || self.lang.is_type(t)
                || self.lang.is_function(t)
                || self.lang.container_node_types.contains(t)
        });
        let text = self.node_text(node).to_string();
        if has_import && !has_declaration {
            structure.imports.push(text);
        } else {
            structure.top_level_code.push(text);
        }
        captured.insert(range);
        true
    }

    // Container nodes (C# `namespace_declaration`): compressed like a
    // class so the declarations inside are processed individually instead
    // of the whole namespace being swept up as one blob.
    fn visit_container(
        &self,
        node: Node,
        nt: &str,
        range: (usize, usize),
        structure: &mut CodeStructure,
        captured: &mut std::collections::HashSet<(usize, usize)>,
    ) -> bool {
        if !self.lang.container_node_types.contains(&nt) {
            return false;
        }
        let compressed = self.compress_class_ast(node);
        structure
            .class_definitions
            .push(self.validated_candidate(node, compressed));
        captured.insert(range);
        true
    }

    // Class definitions.
    fn visit_class(
        &self,
        node: Node,
        nt: &str,
        range: (usize, usize),
        structure: &mut CodeStructure,
        captured: &mut std::collections::HashSet<(usize, usize)>,
    ) -> bool {
        if !self.lang.is_class(nt) {
            return false;
        }
        let leading = self.leading_comment_text(node, captured);
        let compressed = self.compress_class_ast(node);
        structure
            .class_definitions
            .push(leading + &self.validated_candidate(node, compressed));
        captured.insert(range);
        // Capture trailing semicolon on the same line (e.g., C++ `class Foo {} ;`).
        if let Some(next) = node.next_sibling()
            && next.kind() == ";"
            && next.start_position().row == node.end_position().row
        {
            captured.insert((next.start_byte(), next.end_byte()));
        }
        true
    }

    // Type definitions.
    fn visit_type(
        &self,
        node: Node,
        nt: &str,
        range: (usize, usize),
        structure: &mut CodeStructure,
        captured: &mut std::collections::HashSet<(usize, usize)>,
    ) -> bool {
        if !self.lang.is_type(nt) {
            return false;
        }
        let leading = self.leading_comment_text(node, captured);
        structure
            .type_definitions
            .push(leading + self.node_text(node));
        captured.insert(range);
        true
    }

    // Recurse.
    fn visit_children(
        &self,
        node: Node,
        structure: &mut CodeStructure,
        captured: &mut std::collections::HashSet<(usize, usize)>,
    ) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.visit(child, structure, captured);
        }
    }

    /// Find the body child of a function/method node.
    /// Extracted from `compress_function_ast` without behavior change.
    fn find_child_body(&self, node: Node<'a>) -> Option<Node<'a>> {
        let mut found = None;
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if self.lang.is_body(child.kind()) {
                found = Some(child);
                break;
            }
        }
        found
    }

    /// Split the node's lines into signature / body / after slices, plus
    /// whether the opening brace already sits in the signature line.
    /// Extracted from `compress_function_ast` without behavior change.
    fn split_sig_body<'s>(
        &self,
        node_lines: &[&'s str],
        sig_end: usize,
        body_end_rel: usize,
    ) -> (Vec<&'s str>, Vec<&'s str>, Vec<&'s str>, bool) {
        if sig_end == 0 && !self.lang.uses_colon_after_signature {
            let first_line = node_lines[0];
            (
                vec![first_line.trim_end()],
                node_lines[1..body_end_rel].to_vec(),
                node_lines[body_end_rel..].to_vec(),
                true,
            )
        } else {
            (
                node_lines[..sig_end].to_vec(),
                node_lines[sig_end..body_end_rel].to_vec(),
                node_lines[body_end_rel..].to_vec(),
                false,
            )
        }
    }

    /// Brace detection for non-colon languages: lift the opening/closing
    /// brace lines off the body slice and return them alongside the
    /// remainder.
    /// Extracted from `compress_function_ast` without behavior change.
    fn split_braces<'s>(
        &self,
        brace_in_signature: bool,
        mut body_lines: Vec<&'s str>,
    ) -> (Vec<&'s str>, Option<&'s str>, Option<&'s str>) {
        let mut opening_brace_line: Option<&'s str> = None;
        let mut closing_brace_line: Option<&'s str> = None;
        if !self.lang.uses_colon_after_signature {
            if brace_in_signature {
                // opening brace already in signature line.
            } else if body_lines
                .first()
                .is_some_and(|l| l.trim_end().ends_with('{'))
            {
                // Matches both a bare `{` line and a multi-line signature's
                // closing line (e.g. Go's `) error {`), where the brace
                // shares a line with the closing paren/return type rather
                // than starting one of its own.
                opening_brace_line = Some(body_lines[0]);
                body_lines = body_lines[1..].to_vec();
            }
            if body_lines
                .last()
                .is_some_and(|l| l.trim_end().ends_with('}'))
            {
                closing_brace_line = Some(body_lines[body_lines.len() - 1]);
                body_lines = body_lines[..body_lines.len() - 1].to_vec();
            }
        }
        (body_lines, opening_brace_line, closing_brace_line)
    }

    /// Python docstring handling via AST: the kept docstring text plus the
    /// number of body-relative lines it covers (so statement collection
    /// below can skip them).
    /// Extracted from `compress_function_ast` without behavior change.
    fn extract_docstring(&self, body_node: Node, body_lines: &[&str]) -> (String, usize) {
        let mut docstring_text = String::new();
        let mut ds_skip_lines: usize = 0;
        if self.language == CodeLanguage::Python && body_node.child_count() > 0 {
            let first_child = body_node.child(0).unwrap();
            // tree-sitter Python represents a docstring either as a bare
            // `string` node in the block or as an `expression_statement`
            // wrapping a `string`. Both map to the same docstring node.
            let mut ds_node: Option<Node> = None;
            if first_child.kind() == "string"
                || (first_child.kind() == "expression_statement"
                    && first_child.child_count() > 0
                    && first_child.child(0).unwrap().kind() == "string")
            {
                ds_node = Some(first_child);
            }
            if let Some(ds_node) = ds_node {
                let ds_lines_count = ds_node.end_position().row - ds_node.start_position().row + 1;
                let ds_start_rel = ds_node.start_position().row - body_node.start_position().row;

                match self.config.docstring_mode {
                    DocstringMode::Full => {
                        let endi = (ds_start_rel + ds_lines_count).min(body_lines.len());
                        if ds_start_rel < body_lines.len() {
                            docstring_text = body_lines[ds_start_rel..endi].join("\n");
                        }
                    }
                    DocstringMode::FirstLine => {
                        if ds_lines_count == 1 {
                            if let Some(l) = body_lines.get(ds_start_rel) {
                                docstring_text = (*l).to_string();
                            }
                        } else if let Some(first_ds_line) = body_lines.get(ds_start_rel).copied() {
                            docstring_text =
                                first_line_docstring(first_ds_line, body_lines, ds_start_rel);
                        }
                    }
                    DocstringMode::Remove | DocstringMode::None => {}
                }
                ds_skip_lines = ds_start_rel + ds_lines_count;
            }
        }
        (docstring_text, ds_skip_lines)
    }

    /// Statement-based body collection: row ranges of the body's named
    /// statements, skipping the docstring rows, punctuation/comment nodes,
    /// anonymous nodes, and unwrapping single-wrapper statement lists
    /// (some grammars, e.g. Go, wrap all body statements in one generic
    /// list node — treating that wrapper as a single statement makes its
    /// row range swallow the block's own closing brace line, causing a
    /// duplicated `}` later).
    /// Extracted from `compress_function_ast` without behavior change.
    fn collect_body_stmts(body_node: Node, ds_skip_lines: usize) -> Vec<(usize, usize)> {
        let mut ds_end_row: i64 = -1;
        if ds_skip_lines > 0 && body_node.child_count() > 0 {
            ds_end_row = (body_node.start_position().row + ds_skip_lines) as i64 - 1;
        }

        const SKIP_TYPES: &[&str] = &[
            "{",
            "}",
            ";",
            ",",
            "comment",
            "line_comment",
            "block_comment",
        ];

        let mut body_stmts: Vec<(usize, usize)> = Vec::new();
        let mut bcursor = body_node.walk();
        for child in body_node.children(&mut bcursor) {
            if (child.start_position().row as i64) <= ds_end_row {
                continue;
            }
            if SKIP_TYPES.contains(&child.kind()) {
                continue;
            }
            if !child.is_named() {
                continue;
            }
            // Some grammars (e.g. Go) wrap all body statements in one generic
            // list node instead of exposing them as direct siblings of the
            // block. Treating that wrapper as a single statement makes its
            // row range swallow the block's own closing brace line, causing
            // a duplicated `}` later. Unwrap it into its real statements.
            if child.kind() == "statement_list" {
                let mut icursor = child.walk();
                for inner in child.children(&mut icursor) {
                    if SKIP_TYPES.contains(&inner.kind()) || !inner.is_named() {
                        continue;
                    }
                    body_stmts.push((inner.start_position().row, inner.end_position().row));
                }
                continue;
            }
            body_stmts.push((child.start_position().row, child.end_position().row));
        }
        // Statements can share a physical line (`a = 1; b = 2`). Lines are
        // kept whole, so merge overlapping ranges: keeping both duplicates the
        // shared line, dropping the later one loses continuation lines of a
        // multi-line statement after the `;` (upstream 54f48fb1c).
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(body_stmts.len());
        for (start, end) in body_stmts {
            match merged.last_mut() {
                Some(last) if start <= last.1 => last.1 = last.1.max(end),
                _ => merged.push((start, end)),
            }
        }
        merged
    }

    /// Keep head statements within the body limit (always keeping at least
    /// the first statement). Returns the kept lines plus the total and kept
    /// line counts for the omission comment.
    /// Extracted from `compress_function_ast` without behavior change.
    fn keep_head_stmts(
        &self,
        body_stmts: &[(usize, usize)],
        body_limit: i64,
    ) -> (Vec<&str>, i64, i64) {
        let total_body_lines_count: i64 =
            body_stmts.iter().map(|(s, e)| (*e - *s + 1) as i64).sum();

        let mut kept_lines: Vec<&str> = Vec::new();
        let mut kept_line_count: i64 = 0;
        for (s_row, e_row) in body_stmts {
            let stmt_lines: Vec<&str> = self.code_lines[*s_row..=*e_row].to_vec();
            let stmt_line_count = stmt_lines.len() as i64;
            // `!kept_lines.is_empty()` == Python's `stmts_kept > 0` guard:
            // always keep at least the first statement.
            if kept_line_count + stmt_line_count > body_limit && !kept_lines.is_empty() {
                break;
            }
            kept_lines.extend(stmt_lines);
            kept_line_count += stmt_line_count;
        }
        (kept_lines, total_body_lines_count, kept_line_count)
    }

    /// Assemble the compressed function text from its parts.
    /// Extracted from `compress_function_ast` without behavior change.
    #[allow(clippy::too_many_arguments)]
    fn assemble_function(
        &self,
        node: Node,
        body_node: Node,
        signature_lines: &[&str],
        opening_brace_line: Option<&str>,
        docstring_text: String,
        kept_lines: &[&str],
        omitted_lines: i64,
        indent: &str,
        after_lines: &[&str],
        closing_brace_line: Option<&str>,
        func_name: Option<&str>,
    ) -> String {
        let mut result_parts: Vec<String> = Vec::new();
        if !signature_lines.is_empty() {
            result_parts.extend(signature_lines.iter().map(|s| s.to_string()));
        } else {
            let sig_text = self.code[node.start_byte()..body_node.start_byte()].trim_end();
            result_parts.push(sig_text.to_string());
        }
        if let Some(ob) = opening_brace_line {
            result_parts.push(ob.to_string());
        }
        if !docstring_text.is_empty()
            && self.config.docstring_mode != DocstringMode::None
            && self.config.docstring_mode != DocstringMode::Remove
        {
            result_parts.push(docstring_text);
        }
        if !kept_lines.is_empty() {
            result_parts.extend(kept_lines.iter().map(|s| s.to_string()));
        }
        if omitted_lines > 0 {
            result_parts.push(make_omitted_comment(
                func_name,
                omitted_lines,
                indent,
                self.lang.comment_prefix,
                self.analysis,
            ));
            if self.lang.uses_colon_after_signature {
                result_parts.push(format!("{indent}pass"));
            }
        }
        if let Some(cb) = closing_brace_line {
            result_parts.push(cb.to_string());
        } else if !after_lines.is_empty() {
            result_parts.extend(after_lines.iter().map(|s| s.to_string()));
        }

        result_parts.join("\n")
    }

    /// Compress a function/method body. Mirrors `_compress_function_ast`.
    fn compress_function_ast(&self, node: Node) -> String {
        let start_row = node.start_position().row;
        let end_row = node.end_position().row;
        let node_lines: Vec<&str> = self.code_lines[start_row..=end_row].to_vec();
        let node_text = node_lines.join("\n");

        let func_name = get_definition_name(node, self.code);
        let body_limit = get_body_limit(
            func_name.as_deref(),
            self.body_limits,
            self.config.max_body_lines,
        );

        if node_lines.len() as i64 <= body_limit + 2 {
            return node_text;
        }

        // Find the body node.
        let Some(body_node) = self.find_child_body(node) else {
            return node_text;
        };

        let node_start_line = start_row;
        let body_start_line = body_node.start_position().row;
        let body_end_line = body_node.end_position().row;
        let sig_end = body_start_line - node_start_line; // exclusive
        let body_end_rel = body_end_line - node_start_line + 1; // inclusive

        let (signature_lines, body_lines, after_lines, brace_in_signature) =
            self.split_sig_body(&node_lines, sig_end, body_end_rel);

        // Brace detection for non-colon languages.
        let (body_lines, opening_brace_line, closing_brace_line) =
            self.split_braces(brace_in_signature, body_lines);

        // Python docstring handling via AST.
        let (docstring_text, ds_skip_lines) = self.extract_docstring(body_node, &body_lines);

        // Statement-based body truncation.
        let indent = if !body_lines.is_empty() {
            detect_indent(&body_lines)
        } else {
            "    ".to_string()
        };

        let body_stmts = Self::collect_body_stmts(body_node, ds_skip_lines);
        let (kept_lines, total_body_lines_count, kept_line_count) =
            self.keep_head_stmts(&body_stmts, body_limit);
        let omitted_lines = total_body_lines_count - kept_line_count;

        // Assemble.
        self.assemble_function(
            node,
            body_node,
            &signature_lines,
            opening_brace_line,
            docstring_text,
            &kept_lines,
            omitted_lines,
            &indent,
            &after_lines,
            closing_brace_line,
            func_name.as_deref(),
        )
    }

    /// Compress a class by compressing each method individually. Mirrors
    /// `_compress_class_ast`.
    fn compress_class_ast(&self, node: Node) -> String {
        let start_row = node.start_position().row;
        let end_row = node.end_position().row;
        let node_lines: Vec<&str> = self.code_lines[start_row..=end_row].to_vec();
        let node_text = node_lines.join("\n");

        // Use class_body_node_types if set, otherwise fall back to body_node_types.
        let effective_body_types = self
            .lang
            .class_body_node_types
            .unwrap_or(self.lang.body_node_types);

        let mut body_node: Option<Node> = None;
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            let ck = child.kind();
            if effective_body_types.contains(&ck) {
                body_node = Some(child);
                break;
            }
        }
        let Some(body_node) = body_node else {
            return node_text;
        };

        let node_start_line = start_row;
        let body_start_line = body_node.start_position().row;
        let sig_end = body_start_line - node_start_line;
        let header_lines: Vec<&str> = if sig_end > 0 {
            let mut header = node_lines[..sig_end].to_vec();
            // Allman brace style (C#): the `{` sits on its own line and belongs
            // to the BODY node, so slicing at the body's start drops it and the
            // output no longer parses. Languages that put the brace on the
            // signature line (Java, Go) already have it inside `header`.
            // A multi-line signature can also share the brace line with its
            // last fragment (`where T: Debug {`, `implements Bar {`), so keep
            // the line whenever the body starts with the brace (upstream
            // 0d0cda22b).
            let body_starts_with_brace =
                !self.lang.uses_colon_after_signature && self.node_text(body_node).starts_with('{');
            if let Some(brace_line) = node_lines.get(sig_end)
                && (brace_line.trim_start().starts_with('{') || body_starts_with_brace)
            {
                header.push(brace_line);
            }
            header
        } else {
            vec![node_lines[0]]
        };

        let mut body_parts: Vec<String> = Vec::new();
        let mut last_processed_end: Option<usize> = None;
        let mut bcursor = body_node.walk();
        for child in body_node.children(&mut bcursor) {
            if !child.is_named() {
                continue;
            }
            let ck = child.kind();
            let mut child_start = child.start_position().row;
            let mut child_end = child.end_position().row;
            if child.end_position().column == 0 && child_end > child_start {
                child_end -= 1;
            }
            // Statements can share a physical line (`x = 1; y = 2`). The line
            // slice already carries all of them; skip only rows already
            // emitted, keeping any continuation lines of this node (upstream
            // 54f48fb1c).
            if let Some(last) = last_processed_end
                && child_start <= last
            {
                child_start = last + 1;
                if child_start > child_end {
                    continue;
                }
            }
            last_processed_end = Some(child_end);
            let child_text = self.lines_joined(child_start, child_end);

            if self.lang.is_function(ck) {
                body_parts.push(self.compress_function_ast(child));
            } else if self.lang.decorator_node == Some(ck) {
                let mut decorator_lines: Vec<String> = Vec::new();
                let mut method_compressed: Option<String> = None;
                let mut dc = child.walk();
                for deco_child in child.children(&mut dc) {
                    if deco_child.kind() == "decorator" {
                        decorator_lines.push(self.node_text(deco_child).to_string());
                    } else if self.lang.is_function(deco_child.kind()) {
                        method_compressed = Some(self.compress_function_ast(deco_child));
                    }
                }
                match method_compressed {
                    Some(m) if !decorator_lines.is_empty() => {
                        body_parts.push(format!("{}\n{}", decorator_lines.join("\n"), m));
                    }
                    Some(m) => body_parts.push(m),
                    None => body_parts.push(child_text),
                }
            } else if self.lang.is_class(ck) {
                body_parts.push(self.compress_class_ast(child));
            } else if !child_text.trim().is_empty() {
                body_parts.push(child_text);
            }
        }

        let mut result_parts: Vec<String> = header_lines.iter().map(|s| s.to_string()).collect();
        result_parts.extend(body_parts);

        // Closing brace for brace-delimited languages: slice the body-end
        // line up to the body's end column, re-appending a same-line trailing
        // semicolon (C++ `class Foo {};`). Mirrors `_compress_class_ast`.
        let body_end_line = body_node.end_position().row;
        let body_end_rel = body_end_line - node_start_line + 1;
        let after_lines: Vec<&str> = node_lines[body_end_rel.min(node_lines.len())..].to_vec();
        if !self.lang.uses_colon_after_signature {
            if body_end_line != start_row {
                let closing_line = self.code_lines[body_end_line];
                let col = body_node.end_position().column.min(closing_line.len());
                let mut closing_text = closing_line[..col].to_string();
                let has_trailing_semi = node.next_sibling().is_some_and(|next| {
                    next.kind() == ";" && next.start_position().row == node.end_position().row
                });
                if has_trailing_semi {
                    closing_text.push(';');
                }
                if !closing_text.trim().is_empty() {
                    result_parts.push(closing_text);
                }
            }
        } else if !after_lines.is_empty() {
            result_parts.extend(after_lines.iter().map(|s| s.to_string()));
        }

        result_parts.join("\n")
    }
}

/// FIRST_LINE multi-line docstring reconstruction. Mirrors the inner block
/// of `_compress_function_ast` (DocstringMode.FIRST_LINE, multi-line).
fn first_line_docstring(first_ds_line: &str, body_lines: &[&str], ds_start_rel: usize) -> String {
    let ds_indent = leading_ws(first_ds_line);
    let stripped = first_ds_line.trim();

    const OPENERS: &[&str] = &["r\"\"\"", "r'''", "\"\"\"", "'''"];
    let mut quote = "\"\"\"";
    let mut content_start = 0usize;
    for opener in OPENERS {
        if stripped.starts_with(opener) {
            quote = &opener[opener.len() - 3..];
            content_start = opener.len();
            break;
        }
    }

    let mut first_content = stripped[content_start..].trim().to_string();
    for q in ["\"\"\"", "'''"] {
        if first_content.ends_with(q) {
            first_content = first_content[..first_content.len() - q.len()]
                .trim()
                .to_string();
        }
    }

    if !first_content.is_empty() {
        let prefix_part = &stripped[..content_start];
        format!("{ds_indent}{prefix_part}{first_content}{quote}")
    } else if ds_start_rel + 1 < body_lines.len() {
        let mut second_line = body_lines[ds_start_rel + 1].trim().to_string();
        for q in ["\"\"\"", "'''"] {
            if second_line.ends_with(q) {
                second_line = second_line[..second_line.len() - q.len()]
                    .trim()
                    .to_string();
            }
        }
        if !second_line.is_empty() {
            format!("{ds_indent}{quote}{second_line}{quote}")
        } else {
            first_ds_line.to_string()
        }
    } else {
        first_ds_line.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn py_round_int_is_half_to_even() {
        // Reference: CPython round(x) — ties to even.
        assert_eq!(py_round_int(0.5), 0);
        assert_eq!(py_round_int(1.5), 2);
        assert_eq!(py_round_int(2.5), 2);
        assert_eq!(py_round_int(3.5), 4);
        assert_eq!(py_round_int(-2.5), -2);
        assert_eq!(py_round_int(2.4), 2);
        assert_eq!(py_round_int(2.6), 3);
        assert_eq!(py_round_int(0.0), 0);
        assert_eq!(py_round_int(4.5), 4);
    }

    #[test]
    fn py_round3_matches_cpython() {
        // Reference: CPython round(x, 3) — correctly rounded, ties to even.
        assert_eq!(py_round3(1.0 / 3.0), 0.333);
        assert_eq!(py_round3(2.0 / 3.0), 0.667);
        assert_eq!(py_round3(0.0625), 0.062); // half-even (not 0.063)
        assert_eq!(py_round3(0.1235), 0.123);
        assert_eq!(py_round3(0.5005), 0.5);
        assert_eq!(py_round3(0.12345), 0.123);
        assert_eq!(py_round3(1.0), 1.0);
        assert_eq!(py_round3(0.524822695035461), 0.525);
    }

    #[test]
    fn estimate_tokens_uses_chars_div_4_min_1() {
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcdefgh"), 2);
        assert_eq!(estimate_tokens("a"), 1); // max(1, 0)
    }

    #[test]
    fn detect_language_basic() {
        let (lang, conf) = detect_language("import os\n\ndef f(x):\n    return x + 1\n");
        assert_eq!(lang, CodeLanguage::Python);
        assert!((0.3..=1.0).contains(&conf));

        let (lang, _) = detect_language("package main\n\nfunc main() {}\n");
        assert_eq!(lang, CodeLanguage::Go);

        let (lang, conf) = detect_language("");
        assert_eq!(lang, CodeLanguage::Unknown);
        assert_eq!(conf, 0.0);

        let (lang, _) = detect_language("just plain english prose with no code here at all");
        assert_eq!(lang, CodeLanguage::Unknown);
    }

    #[test]
    fn empty_and_short_passthrough() {
        let c = CodeAwareCompressor::new(CodeCompressorConfig::default());
        let r = c.compress("");
        assert_eq!(r.compressed, "");
        assert_eq!(r.original_tokens, 0);
        assert_eq!(r.language, CodeLanguage::Unknown);

        let r = c.compress("def f(): pass");
        assert_eq!(r.compressed, "def f(): pass"); // < min_tokens → passthrough
        assert_eq!(r.compression_ratio, 1.0);
        assert_eq!(r.language, CodeLanguage::Unknown);
    }

    // --- CJK-aware relevance-query symbol matching (parity: b38315cf) ---

    #[test]
    fn cjk_query_isolates_wrapped_ascii_symbol() {
        // Full-width parens around the name must still tokenize parse_config out.
        let (words, lowered, has_cjk) =
            query_context_tokens("请重点保留（parse_config）的解析配置");
        assert!(has_cjk);
        assert!(words.contains("parse_config"));
        assert!(symbol_in_context("parse_config", &words, &lowered, has_cjk));
    }

    #[test]
    fn cjk_query_matches_short_ascii_name_glued_to_cjk() {
        // 'db' (len 2) glued to CJK has no delimiter to isolate it; the len>3
        // guard is relaxed for CJK so the substring fallback still matches.
        let (words, lowered, has_cjk) = query_context_tokens("请保留db相关的逻辑");
        assert!(has_cjk);
        assert!(symbol_in_context("db", &words, &lowered, has_cjk));
    }

    #[test]
    fn english_short_name_substring_still_gated() {
        // ASCII query unchanged: a short name that is only a substring (not a
        // token) of an English query must NOT match.
        let (words, lowered, has_cjk) = query_context_tokens("keep the database helper");
        assert!(!has_cjk);
        assert!(!symbol_in_context("db", &words, &lowered, has_cjk));
    }

    #[test]
    fn english_exact_token_match_unchanged() {
        let (words, lowered, has_cjk) = query_context_tokens("keep parse_config and helper");
        assert!(!has_cjk);
        assert!(symbol_in_context("parse_config", &words, &lowered, has_cjk));
        assert!(symbol_in_context("helper", &words, &lowered, has_cjk));
    }

    #[test]
    fn english_long_name_substring_fallback_unchanged() {
        // ASCII path, len>3 substring fallback: 'parse_config' is not a
        // standalone token but is a substring of 'parse_configs' -> still match.
        let (words, lowered, has_cjk) = query_context_tokens("parse_configs and related helpers");
        assert!(!has_cjk);
        assert!(!words.contains("parse_config"));
        assert!(symbol_in_context("parse_config", &words, &lowered, has_cjk));
    }

    #[test]
    fn empty_context_matches_nothing() {
        let (words, lowered, has_cjk) = query_context_tokens("");
        assert!(words.is_empty());
        assert_eq!(lowered, "");
        assert!(!has_cjk);
        assert!(!symbol_in_context("foo", &words, &lowered, has_cjk));
    }

    // Fork-only tests live in `code_compressor/tests/fork.rs`, so this
    // module stays close to upstream's and the file under its size pin.
    mod fork;
}
