# Language Support

12 languages via the generic `tree-sitter-tags` mechanism (see
[[Indexing-Pipeline]]). Definitions, types, architecture summaries **and
syntactic call edges** work for all 12; every reindex reports what was
parsed per language in the `coverage` envelope (see [[MCP-Tools]]).

YAML/JSON are **not** tree-sitter languages here: with `[config_index]
enabled = true` they produce `Section` key locations and FTS hits, never
function/type definitions or call edges. See [[Indexing-Pipeline]] and
[[Known-Limitations]].

## Call graph (all name-matched, syntactic)

Rust, Python, JavaScript, TypeScript/TSX, Go, Java, Ruby use the bundled
tags queries. Where the bundled query was incomplete, a project-owned query
or addition closes the gap (issues #141/#142, verified by fixtures in
`ingest.rs`):

- **C, C++** — the bundled query tagged `function_declarator`, which also
  matched header *prototypes* (two same-named Function nodes made every
  cross-file call ambiguous) and had no call patterns. Own queries tag only
  `function_definition` (whole body) and capture plain, member
  (`obj.m()`/`p->m()`), qualified (`ns::f()`) and template (`f<T>()`) calls.
- **C#** — the bundled query only captured `obj.Method()`; bare `Method()`
  and generic `Method<T>()`/`obj.Method<T>()` invocations are added.
- **PHP** — plain `foo()` calls added to the bundled qualified/method/static
  patterns.
- **F#** (`.fs`/`.fsx`) — own query: per-definition function ranges, the
  innermost curried application as one call, qualified calls by last segment.
  `.fsi` signatures contribute types/modules only.

Only Rust has semantic resolution (opt-in `deep` reindex with
rust-analyzer). Everything else is name-based — see [[Known-Limitations]]
for what that misses per language.

Calls outside any function (C# top-level statements, module-level code,
initializers) belong to a synthetic `<file scope>` caller per file.

## Two real parsing bugs, for context

Worth knowing if you're ever debugging a resolution gap:

1. `tree-sitter-tags`'s `Tag::span` is deliberately just the *name token's*
   position (built for "jump to definition" UIs), not the full
   definition's range. Using it directly collapsed every multi-line
   function to a single line. Fixed by deriving line numbers from
   `Tag::range` (the correct byte range) via a line-offset index instead.
2. Some languages' bundled `tags.scm` only tags the function *signature* as
   the definition's range (C/C++'s `function_declarator`, not the whole
   `function_definition` body) — a call inside the body then falls outside
   a naive "does this call fall within the definition's range" check. This
   was first worked around with "nearest preceding function start", which
   then credited code *after* a function (and dropped code before any) — the
   C# top-level-statements miss in #140. The current fix is at the source:
   every language's function range spans its body, and calls are attributed
   by innermost containment, with `<file scope>` for the rest.

## Related

[[Indexing-Pipeline]] · [[Known-Limitations]]
