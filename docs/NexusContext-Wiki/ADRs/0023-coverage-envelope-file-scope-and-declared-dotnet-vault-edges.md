# 0023. Report coverage explicitly; add file-scope callers and declared .NET/Canvas edges without evaluation

Status: Accepted
Date: 2026-12-17

## Context

A triage of a large mixed C#/F# repository plus an Obsidian vault (issues
#140-#146) found that a successful index was being read as complete semantic
understanding:

- A production caller in a C# `Program.cs` (top-level statements) was missing
  from an inbound trace. Raising `limit`/`depth` could not help: call sites
  were attributed to the nearest *preceding* function, so a call with no
  enclosing function was dropped (and code after a function could be credited
  to it).
- `.fs`, `.csproj`/`.fsproj` and `.canvas` files were skipped silently; the
  only visible signal was a lower file count.
- `warm` was being read as "kept in sync" even in stdio sessions with no
  watcher.

## Decision

1. **Containment attribution plus a synthetic `<file scope>` caller.** A call
   belongs to the innermost function whose byte range contains it; a call
   outside every function belongs to one per-file `<file scope>` node (range
   `0-0`, never a callee, never dead code, skipped by LSP enrichment). This
   required every language's function tags to span the body: C/C++ get
   project-owned queries on `function_definition` (which also stops header
   prototypes from becoming competing Function nodes that made every
   cross-file call ambiguous).
2. **A coverage envelope, not a new tool.** Reindex records per-language file
   counts, skipped extensions with a reason, and content-free diagnostics in an
   `index_coverage` table. `get_architecture` and `trace_call_path` return it;
   trace adds requested vs applied limit/depth, `truncated`, and
   `semantic_coverage: degraded` whenever a touched language is syntactic-only.
   Each language reports `call_edges`. While verifying those values against
   fixtures, the "structural only" tier turned out to be closeable: C/C++
   gained call patterns, C# bare/generic invocations and PHP plain function
   calls were added to the bundled queries, so every parsed language now
   yields syntactic call edges.
3. **F# via tree-sitter with a project-owned tags query.** The grammar's
   bundled query tags the enclosing module as each function's range and has no
   call references, so it is not used for `.fs`. `.fsi` signatures contribute
   types/modules only, so they never make implementation calls ambiguous.
4. **MSBuild is read, never evaluated.** Declared `ProjectReference`/
   `PackageReference` items become `Project`/`Package` nodes and
   `REFERENCES_*` edges; conditional items use `*_CONDITIONAL` edge kinds and
   keep the raw `Condition`. `Update`/`Remove`, expressions, globs, missing and
   out-of-root targets are recorded in `msbuild_refs` with a resolution and
   create no edge. DTDs are rejected. On by default (`[msbuild_index]`) because
   nothing sensitive or executable is involved.
5. **Canvas is structure only, behind `[vault_index]`.** Node ids/types and
   edges are stored; file cards resolve to the existing `File` identity; card
   text, URLs, labels and geometry are never stored or fetched.
6. **Freshness says what it does not know.** Every stdio freshness envelope
   carries `verified_current: false` next to `watcher_active: false`.

## Consequences

- An empty trace can now be read correctly: "none found within supported
  coverage". The fluent C# case in #140 is fixed structurally, but C#/F# call
  edges remain name-matched heuristics.
- **No C#/F# language server.** Roslyn/FsAutoComplete need restore and design-
  time builds, which execute repository-controlled MSBuild logic; that is
  outside the static-indexing trust boundary and stays a non-goal until it can
  be made explicit and opt-in like `[lsp]`.
- Dead-code results change: functions called only from module-level code are
  no longer reported dead.
- New node/edge kinds are parsed exhaustively; an unknown stored kind is
  skipped instead of being read as `CALLS`.
