use anyhow::{anyhow, Result};
use std::path::Path;
use tree_sitter::{Language as TsLanguage, Point, Range};
use tree_sitter_tags::{TagsConfiguration, TagsContext};

/// Definitions extracted from a file via the generic tags mechanism (see
/// module docs below) - functions/methods, type-like definitions
/// (class/interface/struct/enum/module, lumped together the same way our
/// original hand-written Rust/Python queries did), and call sites.
pub struct Extracted {
    pub functions: Vec<(String, Range)>,
    pub types: Vec<(String, Range)>,
    pub calls: Vec<(String, Range)>,
}

/// Hand-writing a `fn_query`/`type_query`/`call_query` per language made 2
/// languages feel like the practical ceiling, per the project history.
/// Instead, this consumes the `TAGS_QUERY` that nearly every
/// actively-maintained tree-sitter grammar crate already bundles: a
/// community-maintained query using conventional capture names
/// (`@definition.function`, `@definition.class`, `@reference.call`, ...)
/// that's the same mechanism GitHub's code navigation, Neovim's
/// nvim-treesitter, and the `tree-sitter tags` CLI all rely on. Adding a
/// language now costs "add the grammar crate + map its file extensions",
/// not "write and debug a new query language you don't otherwise know."
///
/// The tradeoff: quality follows whatever that community query happens to
/// cover for a given language - some grammars' tags.scm are more complete
/// than others. Not every language's grammar crate bundles one at all
/// (Kotlin's `tree-sitter-kotlin-ng`, checked while planning this, doesn't) -
/// those still need a hand-written query or don't get supported yet.
///
/// Verified, per-language tiers (definitions always work everywhere below -
/// `search_graph`/`get_architecture`/`detect_dead_code` are solid for all 11;
/// this is specifically about `trace_call_path`/cross-file `CALLS` edges):
/// - **Full**: Rust, Python, JavaScript, TypeScript/TSX, Go, Java, Ruby -
///   call sites resolve correctly, verified against real multi-file fixtures
///   and a 115-file/2600-edge real-world project.
/// - **Structural only**: C, C++ (their bundled tags.scm has no
///   `@reference.call` pattern at all - no call edges are possible via this
///   mechanism, full stop), C# (only captures member-access calls like
///   `obj.Method()`, not bare/implicit-this calls), PHP (similarly only
///   captures qualified/variable calls, not plain global function calls).
///   Functions/types/DEFINES edges are still fully correct for these four;
///   only the call graph is incomplete. This mirrors exactly the tiering the
///   project this technique was learned from has to contend with too
///   ("Excellent/Good/Functional" - not every language gets equally good
///   results from tree-sitter-only analysis).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    Rust,
    Python,
    JavaScript,
    TypeScript,
    Tsx,
    Go,
    Java,
    C,
    Cpp,
    CSharp,
    FSharp,
    FSharpSignature,
    Ruby,
    Php,
}

impl Language {
    pub fn from_path(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()? {
            "rs" => Some(Language::Rust),
            "py" => Some(Language::Python),
            "js" | "jsx" | "mjs" | "cjs" => Some(Language::JavaScript),
            "ts" | "mts" | "cts" => Some(Language::TypeScript),
            "tsx" => Some(Language::Tsx),
            "go" => Some(Language::Go),
            "java" => Some(Language::Java),
            "c" | "h" => Some(Language::C),
            "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => Some(Language::Cpp),
            "cs" => Some(Language::CSharp),
            "fs" | "fsx" => Some(Language::FSharp),
            "fsi" => Some(Language::FSharpSignature),
            "rb" => Some(Language::Ruby),
            "php" => Some(Language::Php),
            _ => None,
        }
    }

    fn ts_language(&self) -> TsLanguage {
        match self {
            Language::Rust => tree_sitter_rust::LANGUAGE.into(),
            Language::Python => tree_sitter_python::LANGUAGE.into(),
            Language::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Language::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Language::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Language::Go => tree_sitter_go::LANGUAGE.into(),
            Language::Java => tree_sitter_java::LANGUAGE.into(),
            Language::C => tree_sitter_c::LANGUAGE.into(),
            Language::Cpp => tree_sitter_cpp::LANGUAGE.into(),
            Language::CSharp => tree_sitter_c_sharp::LANGUAGE.into(),
            Language::FSharp => tree_sitter_fsharp::LANGUAGE_FSHARP.into(),
            Language::FSharpSignature => tree_sitter_fsharp::LANGUAGE_SIGNATURE.into(),
            Language::Ruby => tree_sitter_ruby::LANGUAGE.into(),
            Language::Php => tree_sitter_php::LANGUAGE_PHP.into(),
        }
    }

    /// TypeScript/TSX grammars are built as an extension of JavaScript's -
    /// the same node types JS uses for functions/calls/etc. exist
    /// identically in the TS/TSX parse tree. The TypeScript crate's own
    /// tags.scm only covers what's genuinely TS-specific (interfaces, type
    /// annotations, ambient signatures) and expects to be combined with
    /// JS's tags.scm for the "normal" definitions - the same convention
    /// tools like GitHub's code navigation follow.
    fn tags_query(&self) -> String {
        match self {
            Language::Rust => format!(
                "{}\n{}",
                tree_sitter_rust::TAGS_QUERY,
                RUST_SCOPED_CALL_QUERY
            ),
            Language::Python => tree_sitter_python::TAGS_QUERY.to_string(),
            Language::JavaScript => tree_sitter_javascript::TAGS_QUERY.to_string(),
            Language::TypeScript | Language::Tsx => format!(
                "{}\n{}",
                tree_sitter_javascript::TAGS_QUERY,
                tree_sitter_typescript::TAGS_QUERY
            ),
            Language::Go => tree_sitter_go::TAGS_QUERY.to_string(),
            Language::Java => tree_sitter_java::TAGS_QUERY.to_string(),
            Language::C => C_TAGS_QUERY.to_string(),
            Language::Cpp => format!("{C_TAGS_QUERY}\n{CPP_EXTRA_TAGS_QUERY}"),
            Language::CSharp => format!(
                "{}\n{}",
                strip_bad_csharp_module_capture(tree_sitter_c_sharp::TAGS_QUERY),
                CSHARP_EXTRA_CALL_QUERY
            ),
            Language::FSharp => FSHARP_TAGS_QUERY.to_string(),
            Language::FSharpSignature => FSHARP_SIGNATURE_TAGS_QUERY.to_string(),
            Language::Ruby => tree_sitter_ruby::TAGS_QUERY.to_string(),
            Language::Php => format!("{}\n{}", tree_sitter_php::TAGS_QUERY, PHP_EXTRA_CALL_QUERY),
        }
    }

    /// Inverse of [`Language::name`].
    pub fn from_name(name: &str) -> Option<Self> {
        [
            Language::Rust,
            Language::Python,
            Language::JavaScript,
            Language::TypeScript,
            Language::Tsx,
            Language::Go,
            Language::Java,
            Language::C,
            Language::Cpp,
            Language::CSharp,
            Language::FSharp,
            Language::FSharpSignature,
            Language::Ruby,
            Language::Php,
        ]
        .into_iter()
        .find(|l| l.name() == name)
    }

    /// Stable lowercase name used in coverage reports (issue #141).
    pub fn name(&self) -> &'static str {
        match self {
            Language::Rust => "rust",
            Language::Python => "python",
            Language::JavaScript => "javascript",
            Language::TypeScript => "typescript",
            Language::Tsx => "tsx",
            Language::Go => "go",
            Language::Java => "java",
            Language::C => "c",
            Language::Cpp => "cpp",
            Language::CSharp => "csharp",
            Language::FSharp => "fsharp",
            Language::FSharpSignature => "fsharp-signature",
            Language::Ruby => "ruby",
            Language::Php => "php",
        }
    }

    /// The only semantic (resolved-symbol) provider this build can use for
    /// the language, if any. Rust's is opt-in via `[lsp] enabled`; every
    /// other language is syntactic, name-matched extraction only.
    pub fn semantic_provider(&self) -> Option<&'static str> {
        match self {
            Language::Rust => Some("rust-analyzer"),
            _ => None,
        }
    }

    pub fn build_tags_config(&self) -> Result<TagsConfiguration> {
        TagsConfiguration::new(self.ts_language(), &self.tags_query(), "")
            .map_err(|err| anyhow!("failed to build tags config for {self:?}: {err}"))
    }
}

/// `tree-sitter-rust`'s bundled tags.scm only captures bare-identifier and
/// `self.method()`-style calls as `@reference.call` (see its `queries/
/// tags.scm`) - a path-qualified call like `module::function()` or
/// `nexus_index::run_cypher_query(...)` uses a `scoped_identifier` node as
/// the call's `function`, which that upstream query doesn't match at all,
/// so the call site is invisible to the graph entirely (not just
/// unresolved - never even recorded as a pending call). That's a real gap
/// independent of issue #67's re-export-alias bug, but it's exactly what
/// made #67's own real-world case (`nexus_index::run_cypher_query(...)` in
/// `nexusd`/`nexus-cli`) produce a false dead-code positive even after
/// alias resolution was added: the alias could never be reached because no
/// call edge existed to resolve in the first place. This extra pattern
/// captures just the final path segment (`run_cypher_query`, not
/// `nexus_index::run_cypher_query`) as the call name, matching the
/// unqualified-name convention every other call site in this graph already
/// uses.
/// Project-owned C query (issue #141). The bundled one tags
/// `function_declarator`, which also matches every *prototype*: a header
/// declaration plus its definition made two same-named Function nodes, so
/// every cross-file call was ambiguous and resolved to nothing - and it had
/// no call references at all. Here only `function_definition` (whole body)
/// is a definition, so prototypes never compete and containment attribution
/// works. Types are unchanged from the bundled query.
const C_TAGS_QUERY: &str = r#"
(struct_specifier name: (type_identifier) @name body:(_)) @definition.class
(declaration type: (union_specifier name: (type_identifier) @name)) @definition.class
(type_definition declarator: (type_identifier) @name) @definition.type
(enum_specifier name: (type_identifier) @name) @definition.type

(function_definition
  declarator: (function_declarator declarator: (identifier) @name)) @definition.function
(function_definition
  declarator: (pointer_declarator
    declarator: (function_declarator declarator: (identifier) @name))) @definition.function
(function_definition
  declarator: (pointer_declarator
    declarator: (pointer_declarator
      declarator: (function_declarator declarator: (identifier) @name)))) @definition.function

(call_expression function: (identifier) @name) @reference.call
"#;

/// C++ additions on top of [`C_TAGS_QUERY`]: classes, in-class and
/// out-of-line (`Ns::f`, `Class::m`) method definitions, and member,
/// qualified and template calls, each named by its last segment.
const CPP_EXTRA_TAGS_QUERY: &str = r#"
(class_specifier name: (type_identifier) @name) @definition.class

(function_definition
  declarator: (function_declarator declarator: (field_identifier) @name)) @definition.method
(function_definition
  declarator: (function_declarator
    declarator: (qualified_identifier name: (identifier) @name))) @definition.method
(function_definition
  declarator: (reference_declarator
    (function_declarator declarator: [(identifier) (field_identifier)] @name))) @definition.function
(function_definition
  declarator: (pointer_declarator
    declarator: (function_declarator declarator: (field_identifier) @name))) @definition.method

(call_expression function: (field_expression field: (field_identifier) @name)) @reference.call
(call_expression function: (qualified_identifier name: (identifier) @name)) @reference.call
(call_expression function: (template_function name: (identifier) @name)) @reference.call
"#;

/// C# bundled tags capture only `obj.Method()`; bare `Method()` and generic
/// `Method<T>()` / `obj.Method<T>()` invocations were invisible (issue #141).
const CSHARP_EXTRA_CALL_QUERY: &str = r#"
(invocation_expression function: (identifier) @name) @reference.send
(invocation_expression function: (generic_name (identifier) @name)) @reference.send
(invocation_expression
  function: (member_access_expression name: (generic_name (identifier) @name))) @reference.send
"#;

/// PHP bundled tags match only qualified/variable function calls, so a plain
/// `foo()` was missed (issue #141).
const PHP_EXTRA_CALL_QUERY: &str = r#"
(function_call_expression function: (name) @name) @reference.call
"#;

const RUST_SCOPED_CALL_QUERY: &str = "(call_expression
    function: (scoped_identifier
        name: (identifier) @name)) @reference.call";

/// Project-owned F# tags query (issue #142). The grammar's bundled
/// tags.scm tags each `let` function with the *enclosing file/module* as its
/// range (its pattern alternation captures the container), which would make
/// every function in a file "contain" every call, and it has no call
/// references at all. Here the function range is the `function_or_value_defn`
/// itself, so containment-based attribution (#140) works.
///
/// Calls: F# application is curried (`add 1 2` parses as
/// `app(app(add, 1), 2)`), so only the innermost application whose first child
/// is a plain or dotted identifier is tagged - one call per invocation, named
/// by its last segment (`List.map` -> `map`), matching the unqualified-name
/// convention used for every other language. Functions passed as values
/// (`xs |> List.map helper`) are not call sites and are not tagged.
const FSHARP_TAGS_QUERY: &str = r#"
(function_or_value_defn
  (function_declaration_left . (identifier) @name)) @definition.function

(member_defn
  (method_or_prop_defn
    name: (property_or_ident
      method: (identifier) @name))) @definition.method

(member_defn
  (method_or_prop_defn
    name: (property_or_ident
      . (identifier) @name .))) @definition.method

(type_definition
  [
    (delegate_type_defn (type_name type_name: (_) @name))
    (record_type_defn (type_name type_name: (_) @name))
    (union_type_defn (type_name type_name: (_) @name))
    (interface_type_defn (type_name type_name: (_) @name))
    (anon_type_defn (type_name type_name: (_) @name))
    (enum_type_defn (type_name type_name: (_) @name))
    (type_abbrev_defn (type_name type_name: (_) @name))
    (type_extension (type_name type_name: (_) @name))
  ]) @definition.class

(exception_definition exception_name: (_) @name) @definition.class

(module_defn (identifier) @name) @definition.module

(application_expression
  . (long_identifier_or_op . (identifier) @name .)) @reference.call

(application_expression
  . (long_identifier_or_op (long_identifier (identifier) @name .))) @reference.call
"#;

/// `.fsi` signature files declare but never call. Adapted from the grammar's
/// `fsharp_signature/queries/tags.scm` (tree-sitter-fsharp 0.3.13, MIT), which
/// the crate does not export as a constant. Value and member declarations are
/// re-tagged `@definition.signature` (ignored by `classify`): a signature
/// `val add` must never become a second `add` Function node, or every
/// cross-file call to the implementation would read as ambiguous and stay
/// unresolved. Signatures contribute types and modules only.
const FSHARP_SIGNATURE_TAGS_QUERY: &str = r#"
; Tags for the fsharp_signature grammar (.fsi files). Derived from
; queries/tags.scm; the expression layer does not exist here, so value/function
; definitions are tagged via the signature-specific `value_definition` rule.

(named_module
  name: (_) @name) @definition.module

(module_defn
  (identifier) @name) @definition.module

(namespace
  name: (_) @name) @definition.module

(type_definition
  [
    (delegate_type_defn
      (type_name
        type_name: (_) @name))
    (record_type_defn
      (type_name
        type_name: (_) @name))
    (union_type_defn
      (type_name
        type_name: (_) @name))
    (interface_type_defn
      (type_name
        type_name: (_) @name))
    (anon_type_defn
      (type_name
        type_name: (_) @name))
    (enum_type_defn
      (type_name
        type_name: (_) @name))
    (type_abbrev_defn
      (type_name
        type_name: (_) @name))
    (type_extension
      (type_name
        type_name: (_) @name))
    (type_declaration
      (type_name
        type_name: (_) @name))
  ]) @definition.class

(exception_definition
  exception_name: (_) @name) @definition.class

(value_definition
  (value_declaration_left
    . (identifier_pattern
        (long_identifier_or_op
          (_) @name)))) @definition.signature

(member_defn
  (member_signature
    (identifier) @name)) @definition.signature
"#;

/// `tree-sitter-c-sharp` 0.23.5's bundled tags.scm (the latest published
/// version - there's no newer one to pick up a fix) has one malformed
/// pattern: a bare `@module` capture alongside the correct
/// `@definition.module` for the same node, which `tree-sitter-tags`
/// rejects outright ("Invalid capture @module") since it doesn't match any
/// of the `@definition.*`/`@reference.*`/`@name`/etc. conventions. Every
/// other pattern in that file is valid, so rather than drop C# entirely,
/// this strips just that one line before compiling the query.
fn strip_bad_csharp_module_capture(query: &str) -> String {
    query
        .lines()
        .filter(|line| !line.trim().ends_with(") @module"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// What a definition/reference tag maps to in our graph model. Anything not
/// matched here (constants, fields, macros, cross-references to types) is
/// silently skipped rather than erroring - a forward-compatible default for
/// tag kinds this project doesn't model yet, including ones from languages
/// nobody's checked the tags.scm vocabulary for.
enum TagCategory {
    Function,
    Type,
    Call,
}

fn classify(kind: &str, is_definition: bool) -> Option<TagCategory> {
    if is_definition {
        match kind {
            "function" | "method" | "macro" => Some(TagCategory::Function),
            "class" | "interface" | "type" | "struct" | "enum" | "module" => {
                Some(TagCategory::Type)
            }
            _ => None,
        }
    } else {
        match kind {
            // C#'s tags.scm uses `@reference.send` for method invocations
            // instead of the `@reference.call` every other language here uses.
            "call" | "send" => Some(TagCategory::Call),
            _ => None,
        }
    }
}

/// Maps byte offsets to 0-indexed row numbers. `tree-sitter-tags`'s own
/// `Tag::span` is deliberately just the *name token's* position (it's built
/// for "jump to definition" navigation UIs, not "select the whole
/// definition"), so a 3-line function's span is a single line - not what
/// `ingest.rs`'s innermost-enclosing-function and qualified-name logic
/// need. `Tag::range` (byte offsets) is correct for the whole definition;
/// this converts those byte offsets into the row numbers that logic
/// actually needs, without a fresh linear scan per tag.
struct LineIndex {
    newline_offsets: Vec<usize>,
}

impl LineIndex {
    fn build(source: &[u8]) -> Self {
        let newline_offsets = source
            .iter()
            .enumerate()
            .filter(|(_, &b)| b == b'\n')
            .map(|(i, _)| i)
            .collect();
        Self { newline_offsets }
    }

    fn row_at(&self, byte_offset: usize) -> usize {
        self.newline_offsets.partition_point(|&nl| nl < byte_offset)
    }
}

/// Runs a language's tags query against one file's source, sorting the
/// results into functions/types/calls the same shape the (now-removed)
/// hand-written per-language queries used to produce - so the rest of the
/// ingestion pipeline (same-file/cross-file call resolution in `ingest.rs`)
/// didn't need to change at all.
pub fn extract(
    config: &TagsConfiguration,
    context: &mut TagsContext,
    source: &[u8],
) -> Result<Extracted> {
    let (tags, _has_error) = context
        .generate_tags(config, source, None)
        .map_err(|err| anyhow!("tag generation failed: {err}"))?;

    let line_index = LineIndex::build(source);
    let mut functions = Vec::new();
    let mut types = Vec::new();
    let mut calls = Vec::new();

    for tag in tags {
        let tag = tag.map_err(|err| anyhow!("tag iteration failed: {err}"))?;
        let kind = config.syntax_type_name(tag.syntax_type_id);
        let Some(category) = classify(kind, tag.is_definition) else {
            continue;
        };
        let Ok(name) = std::str::from_utf8(&source[tag.name_range.clone()]) else {
            continue;
        };

        let range = Range {
            start_byte: tag.range.start,
            end_byte: tag.range.end,
            start_point: Point {
                row: line_index.row_at(tag.range.start),
                column: 0,
            },
            end_point: Point {
                row: line_index.row_at(tag.range.end),
                column: 0,
            },
        };

        match category {
            TagCategory::Function => functions.push((name.to_string(), range)),
            TagCategory::Type => types.push((name.to_string(), range)),
            TagCategory::Call => calls.push((name.to_string(), range)),
        }
    }

    Ok(Extracted {
        functions,
        types,
        calls,
    })
}
