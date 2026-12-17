use anyhow::Result;
use rusqlite::Connection;
use std::path::Path;

/// One SQLite file per indexed project (matches the proposal's
/// `<project-hash>/graph.db` layout) - so there is no `project_id` column,
/// each store is already scoped to a single project.
pub struct GraphStore {
    conn: Connection,
}

/// Name of the synthetic per-file caller that owns call sites outside every
/// function (issue #140). Never a callee, never reported as dead code, and
/// stored with an empty (0, 0) line range so it overlaps no diff hunk or LSP
/// position lookup.
pub const FILE_SCOPE_NAME: &str = "<file scope>";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    File,
    Function,
    /// Covers struct/class/interface alike - we don't do full type semantics
    /// in Phase 1, just "this is a named type definition".
    Type,
    /// A markdown heading and its body, down to (not including) the next
    /// heading of equal-or-shallower level - see `docs::extract_sections`.
    Section,
    /// A tag from a note's YAML frontmatter or an inline `#tag`. Qualified
    /// names are prefixed `tag:` so a tag can never collide with a file or
    /// symbol of the same spelling.
    Tag,
    /// An MSBuild project file (`.csproj`/`.fsproj`/`.vbproj`/`.props`/
    /// `.targets`), qualified `project:<rel path>` (issue #143).
    Project,
    /// A NuGet package id named by a `PackageReference`, qualified
    /// `package:<lowercased id>`. Identity only - never fetched or resolved.
    Package,
    /// A node of an Obsidian Canvas (issue #144): a file reference, text card
    /// (id only, never its body), link card (marked external, never fetched)
    /// or group. Qualified `canvas:<canvas path>#<canvas node id>`.
    CanvasNode,
}

impl NodeKind {
    fn as_str(&self) -> &'static str {
        match self {
            NodeKind::File => "File",
            NodeKind::Function => "Function",
            NodeKind::Type => "Type",
            NodeKind::Section => "Section",
            NodeKind::Tag => "Tag",
            NodeKind::Project => "Project",
            NodeKind::Package => "Package",
            NodeKind::CanvasNode => "CanvasNode",
        }
    }

    fn from_str(s: &str) -> Self {
        match s {
            "File" => NodeKind::File,
            "Function" => NodeKind::Function,
            "Section" => NodeKind::Section,
            "Tag" => NodeKind::Tag,
            "Project" => NodeKind::Project,
            "Package" => NodeKind::Package,
            "CanvasNode" => NodeKind::CanvasNode,
            _ => NodeKind::Type,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeKind {
    Defines,
    Calls,
    /// Parent heading -> child heading (nesting). `Defines` stays as
    /// File -> top-level heading (no parent in its own file's nesting -
    /// not necessarily an H1), matching the File -> Function/Type pattern.
    Contains,
    /// A call edge from LSP reference resolution (issue #10), not the
    /// static tree-sitter name-matching pass - kept as a distinct kind
    /// rather than folded into `Calls` so static vs. resolved provenance
    /// stays visible and auditable, per the PR review's provenance-first
    /// requirement. Enrichment only ever *adds* these alongside whatever
    /// `Calls` edges the static pass already found; nothing ever removes or
    /// replaces a `Calls` edge based on this. `trace_calls`/`dead_functions`
    /// treat `Calls` and `CallsResolved` as one union when walking the call
    /// graph, so resolution only ever adds coverage, never changes existing
    /// static-only behavior when no LSP server ran.
    CallsResolved,
    /// Resolved wikilink: source note/section -> target note. Mirrors
    /// `CALLS` in carrying resolution metadata (kept in `vault_links`, not
    /// on the edge row itself) so an ambiguous basename match is never
    /// presented as an exact path match. Unresolved links create no edge.
    LinksTo,
    /// Note -> tag, from frontmatter or an inline `#tag`.
    Tagged,
    /// Project -> project from an unconditional `ProjectReference Include`
    /// (issue #143). Declared, statically read - never build-evaluated.
    ReferencesProject,
    /// Same, but the item (or an enclosing ItemGroup) carries a `Condition`
    /// that static reading does not evaluate.
    ReferencesProjectConditional,
    /// Project -> package from a `PackageReference Include`.
    ReferencesPackage,
    /// Same, under an unevaluated `Condition`.
    ReferencesPackageConditional,
    /// Canvas file -> each of its canvas nodes (issue #144).
    CanvasContains,
    /// Directed canvas edge between two canvas nodes, kept distinct from
    /// code and build edges.
    CanvasLink,
    /// Canvas file node -> the indexed note/file it references.
    CanvasRefersTo,
}

impl EdgeKind {
    fn as_str(&self) -> &'static str {
        match self {
            EdgeKind::Defines => "DEFINES",
            EdgeKind::Calls => "CALLS",
            EdgeKind::Contains => "CONTAINS",
            EdgeKind::CallsResolved => "CALLS_RESOLVED",
            EdgeKind::LinksTo => "LINKS_TO",
            EdgeKind::Tagged => "TAGGED",
            EdgeKind::ReferencesProject => "REFERENCES_PROJECT",
            EdgeKind::ReferencesProjectConditional => "REFERENCES_PROJECT_CONDITIONAL",
            EdgeKind::ReferencesPackage => "REFERENCES_PACKAGE",
            EdgeKind::ReferencesPackageConditional => "REFERENCES_PACKAGE_CONDITIONAL",
            EdgeKind::CanvasContains => "CANVAS_CONTAINS",
            EdgeKind::CanvasLink => "CANVAS_LINK",
            EdgeKind::CanvasRefersTo => "CANVAS_REFERS_TO",
        }
    }

    /// Exhaustive inverse of `as_str` (issue #144): an unknown kind (e.g. a
    /// row written by a newer build) is `None`, never silently read as `CALLS`.
    fn from_edges_kind_str(s: &str) -> Option<Self> {
        Some(match s {
            "DEFINES" => EdgeKind::Defines,
            "CALLS" => EdgeKind::Calls,
            "CONTAINS" => EdgeKind::Contains,
            "CALLS_RESOLVED" => EdgeKind::CallsResolved,
            "LINKS_TO" => EdgeKind::LinksTo,
            "TAGGED" => EdgeKind::Tagged,
            "REFERENCES_PROJECT" => EdgeKind::ReferencesProject,
            "REFERENCES_PROJECT_CONDITIONAL" => EdgeKind::ReferencesProjectConditional,
            "REFERENCES_PACKAGE" => EdgeKind::ReferencesPackage,
            "REFERENCES_PACKAGE_CONDITIONAL" => EdgeKind::ReferencesPackageConditional,
            "CANVAS_CONTAINS" => EdgeKind::CanvasContains,
            "CANVAS_LINK" => EdgeKind::CanvasLink,
            "CANVAS_REFERS_TO" => EdgeKind::CanvasRefersTo,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Inbound,
    Outbound,
}

#[derive(Debug, Clone)]
pub struct NodeRecord {
    pub id: i64,
    pub kind: NodeKind,
    pub name: String,
    pub qualified_name: String,
    pub file_path: String,
    pub start_line: u32,
    pub end_line: u32,
}

/// A node reached by `trace_calls`, tagged with which edge kind first
/// reached it during the BFS - see `trace_calls`'s doc comment for why
/// "first reached" (not "all kinds that link to it") is the rule.
#[derive(Debug, Clone)]
pub struct TracedNode {
    pub node: NodeRecord,
    pub edge_kind: EdgeKind,
}

/// One declared MSBuild item as stored in `msbuild_refs` (issue #143).
#[derive(Debug, Clone, serde::Serialize)]
pub struct MsbuildRefRecord {
    /// Declaring project file (repo-relative).
    pub project: String,
    /// Resolved target project path, when the reference resolved to one.
    pub resolved_path: Option<String>,
    /// Resolved node name (project stem or package id).
    pub resolved_name: Option<String>,
    /// `ProjectReference` or `PackageReference`.
    pub item_type: String,
    /// `include`, `update` or `remove`.
    pub operation: String,
    /// Raw attribute value as written (never evaluated).
    pub target: String,
    pub version: Option<String>,
    /// Raw `Condition` text from the item and enclosing groups, unevaluated.
    pub condition: Option<String>,
    pub line: u32,
    /// `resolved`, `package`, `missing_or_unindexed`, `out_of_root`,
    /// `unevaluated_expression`, `wildcard` or `not_a_dependency`.
    pub resolution: String,
}

#[derive(Debug, Clone)]
pub struct CodeSearchHit {
    pub file_path: String,
    pub snippet: String,
    /// `config` for opt-in YAML/JSON hits; `None` for code/markdown hits.
    pub source_kind: Option<String>,
    /// 1-based YAML document number (JSON always has one document).
    pub document: Option<u32>,
    /// Dotted key path, or `<document>` for a file-level fallback hit.
    pub key_path: Option<String>,
    pub start_line: Option<u32>,
    pub end_line: Option<u32>,
    /// `parsed`, `partial`, or `unsupported` (literal-text fallback only).
    pub parse_status: Option<String>,
    /// Bounded classification note such as `duplicate_key` or `template_syntax`.
    pub note: Option<String>,
}

/// One page of literal-phrase content search. `has_more` is derived from one
/// extra hit beyond the page, so an agent can tell a capped answer from an
/// exhausted one without paying for an exact count (issue #123).
#[derive(Debug, Default)]
pub struct SearchCodePage {
    pub hits: Vec<CodeSearchHit>,
    pub has_more: bool,
}

/// A config `Section` node's provenance, decoded from its qualified name.
/// Keeping this metadata in the existing `nodes` table avoids a new schema or
/// a second index; see issue #112.
fn config_node_metadata(qualified_name: &str) -> Option<(u32, String, String, Option<String>)> {
    fn between<'a>(s: &'a str, start: &str, end: &str) -> Option<&'a str> {
        let rest = s.split_once(start)?.1;
        Some(rest.split(end).next().unwrap_or(rest))
    }
    let document = between(qualified_name, "#doc=", "#")?.parse::<u32>().ok()?;
    let key_path = between(qualified_name, "#key=", "#")?.to_string();
    let status = between(qualified_name, "#status=", "#")?.to_string();
    let note = qualified_name
        .split_once("#note=")
        .map(|(_, tail)| tail.to_string());
    Some((document, key_path, status, note))
}

fn config_excerpt(content: &str, start_line: u32, end_line: u32, query: &str) -> String {
    let needle = query.to_lowercase();
    let metadata_only = content
        .lines()
        .next()
        .is_some_and(|line| line.starts_with("key_path:") || line.starts_with("config status="));
    let mut excerpt: Vec<String> = Vec::new();
    if !metadata_only {
        // Raw text is stored first and stays line-aligned with Section ranges.
        excerpt.extend(
            content
                .lines()
                .skip(start_line.saturating_sub(1) as usize)
                .take((end_line.saturating_sub(start_line) + 1) as usize)
                .take(3)
                // Preserve leading indentation: it is what tells a reader
                // which parent a YAML key belongs to (#121).
                .map(|line| line.trim_end().to_string()),
        );
    }
    if excerpt.is_empty() {
        for line in content.lines() {
            if line.to_lowercase().contains(&needle) {
                excerpt.push(line.trim_end().to_string());
                if excerpt.len() == 3 {
                    break;
                }
            }
        }
    }
    excerpt.join("\n")
}

/// One recorded wikilink, with the paths of both endpoints already joined
/// in so callers don't need a second `node_by_id` round trip per hit.
#[derive(Debug, Clone)]
pub struct VaultLinkRecord {
    pub src_id: i64,
    pub dst_id: Option<i64>,
    pub src_path: String,
    pub dst_path: Option<String>,
    pub target: String,
    pub heading: Option<String>,
    pub display: Option<String>,
    pub embed: bool,
    pub line: u32,
    /// `exact-path` | `alias` | `unique-basename` | `unresolved`
    pub resolution: String,
    /// `exact` | `heuristic` | `none` - mirrors the call graph's
    /// provenance-first convention rather than silently guessing.
    pub confidence: String,
}

/// One directory-path group in `GraphStore::directory_groups`'s grouped
/// view (issue #90) - `path` is the group's key (the first `depth`
/// path components of each member node's parent directory, or "." for
/// nodes with no directory component), `node_counts` is per-`NodeKind`
/// counts within the group (sorted busiest-kind-first), and `total_nodes`
/// is their sum, cached separately so callers don't need to re-sum.
#[derive(Debug, Clone)]
pub struct DirectoryGroup {
    pub path: String,
    pub node_counts: Vec<(String, i64)>,
    pub total_nodes: i64,
}

/// One directory-group pair with at least one edge crossing between them
/// (`from` -> `to`, direction-preserving - a File->Function DEFINES edge
/// and a Function->Function CALLS edge both count, so this is a raw edge
/// tally, not a symmetric "these two groups relate" flag).
#[derive(Debug, Clone)]
pub struct CrossGroupEdge {
    pub from: String,
    pub to: String,
    pub count: i64,
}

/// `get_architecture`'s opt-in grouped mode (issue #90): every graph node
/// already carries `file_path`, so directory/module structure is fully
/// derivable without any new indexing or extraction - this is purely a
/// different query/response shape over the existing `nodes`/`edges` tables.
/// Deliberately structural (path-based) grouping only, never semantic
/// subsystem/layer inference - see ADR 0017.
#[derive(Debug, Clone)]
pub struct GroupedArchitecture {
    pub groups: Vec<DirectoryGroup>,
    /// Count of edges whose endpoints fall in the same directory group.
    pub within_group_edges: i64,
    /// Edges whose endpoints fall in different directory groups, tallied
    /// per (from, to) pair and sorted busiest-pair-first - this is the
    /// "which modules actually depend on which" signal the issue asks for.
    pub cross_group_edges: Vec<CrossGroupEdge>,
}

/// Maps a node's `file_path` to its directory group key at `depth`: the
/// first `depth` (minimum 1) components of the file's parent directory,
/// joined with "/", or "." when the file has no parent directory component
/// (e.g. a file at the repo root). Purely path-based - no semantic
/// inference of what a directory "is".
fn directory_group_key(file_path: &str, depth: usize) -> String {
    let depth = depth.max(1);
    let parent = Path::new(file_path).parent().unwrap_or(Path::new(""));
    let components: Vec<String> = parent
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if components.is_empty() {
        return ".".to_string();
    }
    let take = components.len().min(depth);
    components[..take].join("/")
}

/// Owner-only (0700) on the project's data directory, not just the `.db`
/// file itself - `graph.db` in WAL mode also creates `-wal`/`-shm` sidecar
/// files lazily on first write (after `open()` already returns), which a
/// single `harden_graph_db_file` call on the main file wouldn't reach.
/// Hardening the directory covers those too, plus anything else ever
/// written under it, same reasoning as `config.toml`'s 0600 fix - see
/// issue #32. Best-effort: a failure here must never fail opening the
/// store, since the on-disk directory permission just isn't as load-
/// bearing as actually having a working index.
#[cfg(unix)]
fn harden_project_data_dir(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn harden_project_data_dir(_dir: &Path) {}

/// Owner-only (0600) on `graph.db` itself, as defense-in-depth alongside
/// `harden_project_data_dir` - covers the case where the directory already
/// existed with a looser mode from before this fix (an existing install
/// being upgraded). `graph.db` is the most sensitive file this daemon
/// writes: it holds the full indexed source text (FTS5) for every project
/// ever indexed. Best-effort for the same reason as above.
#[cfg(unix)]
fn harden_graph_db_file(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn harden_graph_db_file(_path: &Path) {}

impl GraphStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
            harden_project_data_dir(parent);
        }
        let conn = Connection::open(path)?;
        harden_graph_db_file(path);
        // WAL lets readers (nexusd mcp) and a writer (nexusd serve, or vice
        // versa) work concurrently instead of the whole-file locking the
        // default rollback journal uses - relevant now that the daemon and
        // an MCP session can both hold a connection to the same graph.db.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // Two full-rebuild writers (e.g. the auto-sync watcher and a manual
        // reindex) can legitimately target the same project at once -
        // without a busy timeout, the second one to reach BEGIN IMMEDIATE
        // fails immediately instead of waiting for the first to finish.
        conn.busy_timeout(std::time::Duration::from_secs(30))?;
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS nodes (
                id              INTEGER PRIMARY KEY AUTOINCREMENT,
                kind            TEXT NOT NULL,
                name            TEXT NOT NULL,
                qualified_name  TEXT NOT NULL UNIQUE,
                file_path       TEXT NOT NULL,
                start_line      INTEGER NOT NULL,
                end_line        INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS edges (
                id      INTEGER PRIMARY KEY AUTOINCREMENT,
                src_id  INTEGER NOT NULL REFERENCES nodes(id),
                dst_id  INTEGER NOT NULL REFERENCES nodes(id),
                kind    TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_nodes_name ON nodes(name);
            CREATE INDEX IF NOT EXISTS idx_edges_src ON edges(src_id, kind);
            CREATE INDEX IF NOT EXISTS idx_edges_dst ON edges(dst_id, kind);
            CREATE VIRTUAL TABLE IF NOT EXISTS file_contents_fts
                USING fts5(file_path UNINDEXED, content);
            -- Vault link metadata. Kept separate from `edges` so the existing
            -- call-graph queries stay byte-for-byte unchanged and unresolved
            -- links (which have no destination node) can still be recorded.
            CREATE TABLE IF NOT EXISTS vault_links (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                src_id      INTEGER NOT NULL REFERENCES nodes(id),
                dst_id      INTEGER REFERENCES nodes(id),
                target      TEXT NOT NULL,
                heading     TEXT,
                display     TEXT,
                embed       INTEGER NOT NULL DEFAULT 0,
                line        INTEGER NOT NULL,
                resolution  TEXT NOT NULL,
                confidence  TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_vault_links_src ON vault_links(src_id);
            CREATE INDEX IF NOT EXISTS idx_vault_links_dst ON vault_links(dst_id);
            CREATE TABLE IF NOT EXISTS vault_aliases (
                alias   TEXT NOT NULL,
                file_id INTEGER NOT NULL REFERENCES nodes(id),
                PRIMARY KEY (alias, file_id)
            );
            CREATE INDEX IF NOT EXISTS idx_vault_aliases_alias ON vault_aliases(alias);
            -- Coverage/diagnostic facts from the last full reindex (issue
            -- #141): per-language parsed file counts, unsupported-extension
            -- counts, and per-file MSBuild/Canvas diagnostics. Bounded
            -- identifiers only - never file content.
            -- Declared MSBuild items (issue #143), mirroring vault_links:
            -- every ProjectReference/PackageReference is recorded, including
            -- Update/Remove operations and unresolved targets that create no
            -- edge. `condition` is the raw, unevaluated text.
            CREATE TABLE IF NOT EXISTS msbuild_refs (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                src_id      INTEGER NOT NULL REFERENCES nodes(id),
                dst_id      INTEGER REFERENCES nodes(id),
                item_type   TEXT NOT NULL,
                operation   TEXT NOT NULL,
                target      TEXT NOT NULL,
                version     TEXT,
                condition   TEXT,
                line        INTEGER NOT NULL,
                resolution  TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_msbuild_refs_src ON msbuild_refs(src_id);
            CREATE TABLE IF NOT EXISTS index_coverage (
                category TEXT NOT NULL,
                key      TEXT NOT NULL,
                count    INTEGER NOT NULL DEFAULT 0,
                detail   TEXT NOT NULL DEFAULT ''
            );
            CREATE INDEX IF NOT EXISTS idx_index_coverage_category ON index_coverage(category);
            ",
        )?;
        // Migration for existing databases created before the embeddings/
        // semantic-search subsystem was removed (issue #62) - drops the old
        // table/index cleanly rather than just leaving them unused. Safe to
        // run on every open: DROP ... IF EXISTS is a no-op once the schema
        // has already been migrated.
        conn.execute_batch(
            "
            DROP INDEX IF EXISTS idx_embeddings_node;
            DROP TABLE IF EXISTS embeddings;
            ",
        )?;
        Ok(Self { conn })
    }

    /// Installs a cooperative bail-out on this connection: SQLite calls the
    /// handler every `num_ops` VM instructions during query execution, and a
    /// `true` return aborts the in-progress statement with
    /// `SQLITE_INTERRUPT` - rusqlite surfaces that as an ordinary `Err`, not
    /// a panic or a killed thread. Used to bound `run_cypher_query`
    /// (freeform, caller-supplied query shapes) so a pathological one can't
    /// hang the daemon indefinitely; 1000 is a small enough instruction
    /// interval that the elapsed-time check is effectively real-time
    /// without materially slowing normal queries. Call `clear_query_timeout`
    /// once the bounded query finishes so the handler doesn't keep clamping
    /// unrelated queries on the same long-lived connection.
    pub fn set_query_timeout(&self, timeout: std::time::Duration) {
        let start = std::time::Instant::now();
        self.conn
            .progress_handler(1000, Some(move || start.elapsed() > timeout));
    }

    /// Removes a progress handler previously installed by
    /// `set_query_timeout`.
    /// Records one declared MSBuild item (issue #143); see `msbuild_refs`.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_msbuild_ref(
        &self,
        src_id: i64,
        dst_id: Option<i64>,
        item_type: &str,
        operation: &str,
        target: &str,
        version: Option<&str>,
        condition: Option<&str>,
        line: u32,
        resolution: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO msbuild_refs (src_id, dst_id, item_type, operation, target, version, condition, line, resolution)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![src_id, dst_id, item_type, operation, target, version, condition, line, resolution],
        )?;
        Ok(())
    }

    /// Declared MSBuild items, optionally only those of one project file.
    pub fn msbuild_refs(&self, project_path: Option<&str>) -> Result<Vec<MsbuildRefRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.file_path, d.file_path, d.name, r.item_type, r.operation, r.target,
                    r.version, r.condition, r.line, r.resolution
             FROM msbuild_refs r JOIN nodes s ON s.id = r.src_id
             LEFT JOIN nodes d ON d.id = r.dst_id
             WHERE (?1 IS NULL OR s.file_path = ?1)
             ORDER BY s.file_path, r.line",
        )?;
        let rows = stmt
            .query_map([project_path], |r| {
                Ok(MsbuildRefRecord {
                    project: r.get(0)?,
                    resolved_path: r.get::<_, Option<String>>(1)?.filter(|p| !p.is_empty()),
                    resolved_name: r.get(2)?,
                    item_type: r.get(3)?,
                    operation: r.get(4)?,
                    target: r.get(5)?,
                    version: r.get(6)?,
                    condition: r.get(7)?,
                    line: r.get(8)?,
                    resolution: r.get(9)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Records one coverage/diagnostic fact (issue #141). `count` aggregates
    /// (files per language, files per unsupported extension); `detail` is a
    /// bounded, content-free note such as a relative path or reason code.
    pub fn record_coverage(
        &self,
        category: &str,
        key: &str,
        count: i64,
        detail: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO index_coverage (category, key, count, detail) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![category, key, count, detail],
        )?;
        Ok(())
    }

    /// `(key, count, detail)` rows for one category, largest counts first.
    pub fn coverage(&self, category: &str) -> Result<Vec<(String, i64, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT key, count, detail FROM index_coverage WHERE category = ?1
             ORDER BY count DESC, key, detail",
        )?;
        let rows = stmt
            .query_map([category], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn clear_query_timeout(&self) {
        self.conn.progress_handler(0, None::<fn() -> bool>);
    }

    /// Phase 1 reindexing is a full rebuild, not an incremental diff -
    /// incremental edge correctness is flagged as an open risk in the
    /// proposal and deferred past this vertical slice.
    pub fn clear(&self) -> Result<()> {
        self.conn.execute("DELETE FROM file_contents_fts", [])?;
        // Children first: `vault_links`/`vault_aliases` reference `nodes`,
        // and `edges` does too, so deleting them before `nodes` avoids a
        // transient foreign-key violation mid-rebuild.
        self.conn.execute("DELETE FROM vault_links", [])?;
        self.conn.execute("DELETE FROM vault_aliases", [])?;
        self.conn.execute("DELETE FROM index_coverage", [])?;
        self.conn.execute("DELETE FROM msbuild_refs", [])?;
        self.conn.execute("DELETE FROM edges", [])?;
        self.conn.execute("DELETE FROM nodes", [])?;
        Ok(())
    }

    /// `BEGIN IMMEDIATE` acquires the write lock up front rather than on
    /// first write, so a second full-rebuild (e.g. the auto-sync watcher
    /// firing while a manual reindex is already running) blocks here -
    /// via the busy timeout set in `open` - until the first one commits,
    /// instead of interleaving with it. Two-pass indexing (nodes now,
    /// cross-file edges at the very end) widened the window where that
    /// interleaving could produce a dangling foreign key, which is what
    /// surfaced this in practice.
    pub fn begin_immediate(&self) -> Result<()> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        Ok(())
    }

    pub fn commit(&self) -> Result<()> {
        self.conn.execute_batch("COMMIT")?;
        Ok(())
    }

    pub fn rollback(&self) -> Result<()> {
        self.conn.execute_batch("ROLLBACK")?;
        Ok(())
    }

    /// A full reindex calls this once per Function/Type/File/Section node -
    /// thousands of times on a real project. Two efficiencies over a naive
    /// `execute` + separate `SELECT id`: `prepare_cached` skips re-parsing
    /// the same SQL text on every call (rusqlite keys its statement cache by
    /// the SQL string itself), and `RETURNING id` folds what used to be two
    /// round trips (the insert, then a `SELECT id FROM nodes WHERE
    /// qualified_name = ?1` to fetch what was just written) into one. See
    /// issue #34.
    pub fn insert_node(
        &self,
        kind: NodeKind,
        name: &str,
        qualified_name: &str,
        file_path: &str,
        start_line: u32,
        end_line: u32,
    ) -> Result<i64> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO nodes (kind, name, qualified_name, file_path, start_line, end_line)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(qualified_name) DO UPDATE SET
                kind = excluded.kind,
                name = excluded.name,
                file_path = excluded.file_path,
                start_line = excluded.start_line,
                end_line = excluded.end_line
             RETURNING id",
        )?;
        let id: i64 = stmt.query_row(
            rusqlite::params![
                kind.as_str(),
                name,
                qualified_name,
                file_path,
                start_line,
                end_line
            ],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    pub fn insert_edge(&self, src_id: i64, dst_id: i64, kind: EdgeKind) -> Result<()> {
        self.conn
            .prepare_cached("INSERT INTO edges (src_id, dst_id, kind) VALUES (?1, ?2, ?3)")?
            .execute(rusqlite::params![src_id, dst_id, kind.as_str()])?;
        Ok(())
    }

    /// Records a wikilink's resolution metadata. `dst_id` is `None` for an
    /// unresolved/ambiguous link; the raw target text is still kept so the
    /// vault tool can report it instead of silently dropping the link.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_vault_link(
        &self,
        src_id: i64,
        dst_id: Option<i64>,
        target: &str,
        heading: Option<&str>,
        display: Option<&str>,
        embed: bool,
        line: u32,
        resolution: &str,
        confidence: &str,
    ) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO vault_links
                 (src_id, dst_id, target, heading, display, embed, line, resolution, confidence)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?
            .execute(rusqlite::params![
                src_id,
                dst_id,
                target,
                heading,
                display,
                embed as i64,
                line as i64,
                resolution,
                confidence
            ])?;
        Ok(())
    }

    pub fn insert_vault_alias(&self, alias: &str, file_id: i64) -> Result<()> {
        self.conn
            .prepare_cached("INSERT OR IGNORE INTO vault_aliases (alias, file_id) VALUES (?1, ?2)")?
            .execute(rusqlite::params![alias, file_id])?;
        Ok(())
    }

    fn vault_link_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<VaultLinkRecord> {
        Ok(VaultLinkRecord {
            src_id: row.get(0)?,
            dst_id: row.get(1)?,
            src_path: row.get(2)?,
            dst_path: row.get(3)?,
            target: row.get(4)?,
            heading: row.get(5)?,
            display: row.get(6)?,
            embed: row.get::<_, i64>(7)? != 0,
            line: row.get::<_, i64>(8)? as u32,
            resolution: row.get(9)?,
            confidence: row.get(10)?,
        })
    }

    fn vault_links_where(
        &self,
        clause: &str,
        param: i64,
        limit: u32,
    ) -> Result<Vec<VaultLinkRecord>> {
        let sql = format!(
            "SELECT vl.src_id, vl.dst_id, sn.file_path, dn.file_path, vl.target,
                    vl.heading, vl.display, vl.embed, vl.line, vl.resolution, vl.confidence
             FROM vault_links vl
             JOIN nodes sn ON sn.id = vl.src_id
             LEFT JOIN nodes dn ON dn.id = vl.dst_id
             WHERE {clause}
             ORDER BY vl.line
             LIMIT ?2"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params![param, limit], Self::vault_link_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn vault_links_from(&self, src_id: i64, limit: u32) -> Result<Vec<VaultLinkRecord>> {
        self.vault_links_where("vl.src_id = ?1", src_id, limit)
    }

    pub fn vault_links_to(&self, dst_id: i64, limit: u32) -> Result<Vec<VaultLinkRecord>> {
        self.vault_links_where("vl.dst_id = ?1", dst_id, limit)
    }

    /// Resolved destination node ids only - the cheapest possible edge walk
    /// for the bounded document-map BFS (no joins, no metadata rows).
    pub fn vault_link_targets(&self, src_id: i64) -> Result<Vec<i64>> {
        let mut stmt = self
            .conn
            .prepare("SELECT dst_id FROM vault_links WHERE src_id = ?1 AND dst_id IS NOT NULL")?;
        let rows = stmt.query_map([src_id], |row| row.get::<_, i64>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// All links with a given raw target, regardless of whether they resolved.
    ///
    /// Used by the `backlinks` mode when the caller names a note rather than
    /// passing a resolved node id.
    pub fn vault_links_by_target(&self, target: &str, limit: u32) -> Result<Vec<VaultLinkRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT vl.src_id, vl.dst_id, sn.file_path, dn.file_path, vl.target,
                    vl.heading, vl.display, vl.embed, vl.line, vl.resolution, vl.confidence
             FROM vault_links vl
             JOIN nodes sn ON sn.id = vl.src_id
             LEFT JOIN nodes dn ON dn.id = vl.dst_id
             WHERE vl.target = ?1 OR lower(dn.file_path) = lower(?1)
             ORDER BY sn.file_path, vl.line
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![target, limit], Self::vault_link_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn all_file_nodes(&self) -> Result<Vec<NodeRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, name, qualified_name, file_path, start_line, end_line
             FROM nodes WHERE kind = 'File' ORDER BY file_path",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(NodeRecord {
                id: row.get(0)?,
                kind: NodeKind::from_str(&row.get::<_, String>(1)?),
                name: row.get(2)?,
                qualified_name: row.get(3)?,
                file_path: row.get(4)?,
                start_line: row.get(5)?,
                end_line: row.get(6)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn all_vault_aliases(&self) -> Result<Vec<(String, i64)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT alias, file_id FROM vault_aliases ORDER BY alias")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn notes_with_tag(&self, tag: &str, limit: u32) -> Result<Vec<NodeRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT f.id, f.kind, f.name, f.qualified_name, f.file_path,
                    f.start_line, f.end_line
             FROM nodes f
             JOIN edges e ON e.src_id = f.id
             JOIN nodes t ON t.id = e.dst_id
             WHERE f.kind = 'File' AND e.kind = 'TAGGED' AND t.name = ?1
             ORDER BY f.file_path LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![tag, limit], |row| {
            Ok(NodeRecord {
                id: row.get(0)?,
                kind: NodeKind::from_str(&row.get::<_, String>(1)?),
                name: row.get(2)?,
                qualified_name: row.get(3)?,
                file_path: row.get(4)?,
                start_line: row.get(5)?,
                end_line: row.get(6)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn tags(&self, limit: u32) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT t.name, COUNT(*)
             FROM nodes t
             JOIN edges e ON e.dst_id = t.id
             JOIN nodes f ON f.id = e.src_id
             WHERE t.kind = 'Tag' AND e.kind = 'TAGGED'
             GROUP BY t.name
             ORDER BY COUNT(*) DESC, t.name
             LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Number of edges of one kind (issue #141's semantic-coverage check).
    pub fn edge_count(&self, kind: EdgeKind) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM edges WHERE kind = ?1",
            [kind.as_str()],
            |r| r.get(0),
        )?)
    }

    pub fn stats(&self) -> Result<(i64, i64)> {
        let nodes: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0))?;
        let edges: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM edges", [], |r| r.get(0))?;
        Ok((nodes, edges))
    }

    /// `search_graph`-equivalent: substring match over node names.
    /// Backs the Cypher-lite query engine's single supported pattern shape:
    /// `(a:kind_a)-[:edge_kind]->(b:kind_b)`, with an optional `WHERE var.name
    /// = value` filter on either side and a choice of which side to return.
    pub fn match_pattern(
        &self,
        kind_a: &str,
        edge_kind: &str,
        kind_b: &str,
        where_clause: Option<(bool, &str)>,
        return_a: bool,
        limit: u32,
    ) -> Result<Vec<NodeRecord>> {
        let select_alias = if return_a { "a" } else { "b" };
        let mut sql = format!(
            "SELECT DISTINCT {select_alias}.id, {select_alias}.kind, {select_alias}.name, \
             {select_alias}.qualified_name, {select_alias}.file_path, \
             {select_alias}.start_line, {select_alias}.end_line
             FROM nodes a JOIN edges e ON e.src_id = a.id JOIN nodes b ON e.dst_id = b.id
             WHERE a.kind = ?1 AND e.kind = ?2 AND b.kind = ?3"
        );

        let mut params: Vec<Box<dyn rusqlite::ToSql>> = vec![
            Box::new(kind_a.to_string()),
            Box::new(edge_kind.to_string()),
            Box::new(kind_b.to_string()),
        ];

        if let Some((is_on_a, value)) = where_clause {
            let target = if is_on_a { "a" } else { "b" };
            sql.push_str(&format!(" AND {target}.name = ?{}", params.len() + 1));
            params.push(Box::new(value.to_string()));
        }
        sql.push_str(&format!(" LIMIT ?{}", params.len() + 1));
        params.push(Box::new(limit));

        let mut stmt = self.conn.prepare(&sql)?;
        let param_refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
        let rows = stmt.query_map(param_refs.as_slice(), |row| {
            Ok(NodeRecord {
                id: row.get(0)?,
                kind: NodeKind::from_str(&row.get::<_, String>(1)?),
                name: row.get(2)?,
                qualified_name: row.get(3)?,
                file_path: row.get(4)?,
                start_line: row.get(5)?,
                end_line: row.get(6)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Deliberately substring, not prefix-only - `search_graph`'s whole
    /// point is finding `handleRequest` from a `pattern` of `"request"` or
    /// `"handle"` alike, not just names that *start with* it. The leading
    /// `%` in `like_pattern` below means this can't use `idx_nodes_name`
    /// (a B-tree index only serves prefix matches) - accepted at this
    /// project's real scale (a full table scan over a few thousand `nodes`
    /// rows is sub-millisecond); an FTS5-backed name index would restore
    /// index usage but is a real schema change, not proportionate to fix
    /// preemptively without a demonstrated slowdown at a much larger node
    /// count. See issue #37.
    pub fn search_by_name(&self, pattern: &str, limit: u32) -> Result<Vec<NodeRecord>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, kind, name, qualified_name, file_path, start_line, end_line
             FROM nodes WHERE name LIKE ?1 ORDER BY name LIMIT ?2",
        )?;
        let like_pattern = format!("%{pattern}%");
        let rows = stmt.query_map(rusqlite::params![like_pattern, limit], |row| {
            Ok(NodeRecord {
                id: row.get(0)?,
                kind: NodeKind::from_str(&row.get::<_, String>(1)?),
                name: row.get(2)?,
                qualified_name: row.get(3)?,
                file_path: row.get(4)?,
                start_line: row.get(5)?,
                end_line: row.get(6)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Stores a file's raw text for full-text search - separate from the
    /// symbol graph entirely, since `search_by_name` only ever matched
    /// symbol names, never file content.
    pub fn insert_file_content(&self, file_path: &str, content: &str) -> Result<()> {
        self.conn
            .prepare_cached("INSERT INTO file_contents_fts (file_path, content) VALUES (?1, ?2)")?
            .execute(rusqlite::params![file_path, content])?;
        Ok(())
    }

    /// Grep-like search over indexed file content (not symbol names) via
    /// SQLite FTS5. The query is always treated as a literal phrase (quoted
    /// and internal quotes escaped) rather than passed through as raw FTS5
    /// query syntax - safer for arbitrary free-text input, at the cost of
    /// not exposing FTS5's AND/OR/NOT/prefix operators in this version.
    pub fn search_code(&self, query: &str, limit: u32) -> Result<Vec<CodeSearchHit>> {
        Ok(self.search_code_page(query, 0, limit)?.hits)
    }

    /// Deterministic continuation for `search_code` (issue #123). `rowid`
    /// breaks FTS rank ties, so an unchanged index yields the same order on
    /// every page. A single matching file can expand into several config key
    /// hits, so page boundaries are applied to *hits*, not FTS rows; one extra
    /// hit is enough to compute `has_more` without an exact COUNT query.
    pub fn search_code_page(&self, query: &str, offset: u32, limit: u32) -> Result<SearchCodePage> {
        let fetch = offset.saturating_add(limit).saturating_add(1);
        let phrase = format!("\"{}\"", query.replace('"', "\"\""));
        let mut stmt = self.conn.prepare(
            "SELECT file_path, content,
                    snippet(file_contents_fts, 1, '>>>', '<<<', ' ... ', 20)
             FROM file_contents_fts WHERE file_contents_fts MATCH ?1
             ORDER BY rank, rowid LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(rusqlite::params![phrase, fetch], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut config_nodes = self.conn.prepare_cached(
            "SELECT qualified_name, start_line, end_line FROM nodes
                 WHERE file_path = ?1 AND qualified_name LIKE '%#doc=%#key=%#status=%'
                 ORDER BY start_line",
        )?;
        let needle = query.to_lowercase();
        let mut hits = Vec::new();
        for (file_path, content, snippet) in rows {
            let nodes = config_nodes
                .query_map(rusqlite::params![file_path], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, u32>(1)?,
                        row.get::<_, u32>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let config_nodes: Vec<_> = nodes
                .into_iter()
                .filter_map(|(qualified, start, end)| {
                    config_node_metadata(&qualified).map(|m| (m, start, end))
                })
                .collect();

            if config_nodes.is_empty() {
                hits.push(CodeSearchHit {
                    file_path,
                    snippet,
                    source_kind: None,
                    document: None,
                    key_path: None,
                    start_line: None,
                    end_line: None,
                    parse_status: None,
                    note: None,
                });
                continue;
            }

            let matching_lines: Vec<u32> = content
                .lines()
                .enumerate()
                .filter(|(_, line)| line.to_lowercase().contains(&needle))
                .map(|(idx, _)| idx as u32 + 1)
                .collect();
            // Prefer key-path matches: on a single-line JSON object every key
            // shares the same line range, so line-only matching would return
            // every key as a hit instead of the one whose path matched.
            let mut selected: Vec<usize> = config_nodes
                .iter()
                .enumerate()
                .filter(|(_, ((_, key_path, _, _), _, _))| {
                    key_path.to_lowercase().contains(&needle)
                })
                .map(|(idx, _)| idx)
                .collect();
            if selected.is_empty() {
                for line in &matching_lines {
                    if let Some((idx, _)) = config_nodes
                        .iter()
                        .enumerate()
                        .filter(|(_, ((_, _, _, _), start, end))| line >= start && line <= end)
                        .max_by_key(|(_, ((_, key_path, _, _), start, _))| (*start, key_path.len()))
                    {
                        if !selected.contains(&idx) {
                            selected.push(idx);
                        }
                    }
                }
                selected.sort_unstable();
            }
            if selected.is_empty() {
                selected.push(0);
            }
            for idx in selected {
                let ((document, key_path, status, note), start, end) = &config_nodes[idx];
                hits.push(CodeSearchHit {
                    file_path: file_path.clone(),
                    snippet: config_excerpt(&content, *start, *end, query),
                    source_kind: Some("config".to_string()),
                    document: Some(*document),
                    key_path: Some(key_path.clone()),
                    start_line: Some(*start),
                    end_line: Some(*end),
                    parse_status: Some(status.clone()),
                    note: note.clone(),
                });
                if hits.len() >= fetch as usize {
                    break;
                }
            }
            if hits.len() >= fetch as usize {
                break;
            }
        }
        let start = (offset as usize).min(hits.len());
        let end = start.saturating_add(limit as usize).min(hits.len());
        let has_more = hits.len() > end;
        Ok(SearchCodePage {
            hits: hits[start..end].to_vec(),
            has_more,
        })
    }

    /// Counts config files in the graph by parse status (issue #112). Counts
    /// distinct `file_path`s from the `Section` nodes written during ingest,
    /// so the search response can describe coverage without a second store.
    pub fn config_index_stats(&self) -> Result<(u64, u64, u64)> {
        fn count(self_: &GraphStore, status: &str) -> Result<u64> {
            let pattern = format!("%#status={status}%");
            let count: u64 = self_.conn.query_row(
                "SELECT COUNT(DISTINCT file_path) FROM nodes
                 WHERE qualified_name LIKE '%#doc=%#key=%#status=%'
                   AND qualified_name LIKE ?1",
                [pattern],
                |row| row.get(0),
            )?;
            Ok(count)
        }
        Ok((
            count(self, "parsed")?,
            count(self, "partial")?,
            count(self, "unsupported")?,
        ))
    }

    pub fn node_by_id(&self, id: i64) -> Result<Option<NodeRecord>> {
        self.conn
            .query_row(
                "SELECT id, kind, name, qualified_name, file_path, start_line, end_line
                 FROM nodes WHERE id = ?1",
                [id],
                |row| {
                    Ok(NodeRecord {
                        id: row.get(0)?,
                        kind: NodeKind::from_str(&row.get::<_, String>(1)?),
                        name: row.get(2)?,
                        qualified_name: row.get(3)?,
                        file_path: row.get(4)?,
                        start_line: row.get(5)?,
                        end_line: row.get(6)?,
                    })
                },
            )
            .map(Some)
            .or_else(|err| match err {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other.into()),
            })
    }

    /// All nodes in the graph - used by the Obsidian export, which needs
    /// the whole graph rather than a name/range-scoped query.
    pub fn all_nodes(&self) -> Result<Vec<NodeRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, name, qualified_name, file_path, start_line, end_line FROM nodes",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(NodeRecord {
                id: row.get(0)?,
                kind: NodeKind::from_str(&row.get::<_, String>(1)?),
                name: row.get(2)?,
                qualified_name: row.get(3)?,
                file_path: row.get(4)?,
                start_line: row.get(5)?,
                end_line: row.get(6)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// All `CALLS`/`CALLS_RESOLVED` edges as (caller_id, callee_id) pairs -
    /// same rationale as `all_nodes`. Unions both kinds like `trace_calls`/
    /// `dead_functions` do - see `EdgeKind::CallsResolved`.
    pub fn all_call_edges(&self) -> Result<Vec<(i64, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT src_id, dst_id FROM edges WHERE kind IN ('CALLS', 'CALLS_RESOLVED')",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Every edge of `edge_kind` where both endpoints are already in
    /// `node_ids` - for rendering a bounded subgraph (e.g. a `trace_calls`
    /// result) without a second full-graph traversal. Generic and reusable
    /// beyond call graphs.
    pub fn subgraph_edges(&self, node_ids: &[i64], edge_kind: &str) -> Result<Vec<(i64, i64)>> {
        if node_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = node_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT DISTINCT src_id, dst_id FROM edges
             WHERE kind = ? AND src_id IN ({placeholders}) AND dst_id IN ({placeholders})"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut params: Vec<&dyn rusqlite::ToSql> = vec![&edge_kind];
        for id in node_ids {
            params.push(id);
        }
        for id in node_ids {
            params.push(id);
        }
        let rows = stmt.query_map(params.as_slice(), |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Functions with no inbound `CALLS` edge, excluding `main` as the
    /// obvious entry-point heuristic. Caveat inherited from same-file-only
    /// call resolution (see `ingest.rs`): a function only ever called from
    /// a *different* file will show up here as a false positive, since that
    /// call site never produced an edge to begin with. Treat results as
    /// "worth a second look", not a guarantee. Also checks `CALLS_RESOLVED`
    /// (issue #10) - a function LSP enrichment found a real cross-file
    /// reference for is correctly excluded here even when the static,
    /// name-based pass alone would have missed it and flagged a false
    /// positive; this is the concrete case enrichment is proven against
    /// (see the `lsp` module's dead-code regression test).
    ///
    /// `path_prefix`, when given, restricts results to functions whose
    /// `file_path` is under that subdirectory (or is that exact file).
    /// Matched as `file_path = prefix OR file_path LIKE prefix || '/%'` -
    /// not a naive `LIKE prefix || '%'` - so a prefix like `pkg/events`
    /// only matches `pkg/events` itself and paths under `pkg/events/`, not
    /// a sibling directory that merely shares the string prefix (e.g.
    /// `pkg/events-old/foo.rs`). `file_path` is stored relative to the repo
    /// root with `/` separators (see `ingest.rs`), so the prefix is
    /// normalized the same way: backslashes swapped to `/` and any
    /// trailing slash trimmed, so `dir/`, `dir\`, and `dir` all behave
    /// identically regardless of caller platform.
    pub fn dead_functions(&self, path_prefix: Option<&str>) -> Result<Vec<NodeRecord>> {
        let trimmed_prefix = path_prefix
            .map(|p| p.replace('\\', "/"))
            .map(|p| p.trim_end_matches('/').to_string())
            .filter(|p| !p.is_empty());

        // `has_prefix = 0` short-circuits the OR via `?1 = 1`, so an absent
        // scope always falls through to the unfiltered branch regardless of
        // what placeholder values `exact`/`like_pattern` hold - same query
        // shape and row-mapping closure serve both the scoped and unscoped
        // cases instead of duplicating them.
        let has_prefix = trimmed_prefix.is_some();
        let (exact, like_pattern) = match &trimmed_prefix {
            Some(prefix) => (
                prefix.clone(),
                format!("{}/%", prefix.replace('%', "\\%").replace('_', "\\_")),
            ),
            None => (String::new(), String::new()),
        };

        let mut stmt = self.conn.prepare(
            "SELECT id, kind, name, qualified_name, file_path, start_line, end_line
             FROM nodes
             WHERE kind = 'Function' AND name != 'main' AND name != '<file scope>'
             AND id NOT IN (SELECT dst_id FROM edges WHERE kind IN ('CALLS', 'CALLS_RESOLVED'))
             AND (?1 = 0 OR file_path = ?2 OR file_path LIKE ?3 ESCAPE '\\')
             ORDER BY file_path, start_line",
        )?;
        let rows = stmt.query_map(
            rusqlite::params![has_prefix as i32, exact, like_pattern],
            |row| {
                Ok(NodeRecord {
                    id: row.get(0)?,
                    kind: NodeKind::from_str(&row.get::<_, String>(1)?),
                    name: row.get(2)?,
                    qualified_name: row.get(3)?,
                    file_path: row.get(4)?,
                    start_line: row.get(5)?,
                    end_line: row.get(6)?,
                })
            },
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// File extension counts (a rough proxy for "language breakdown") -
    /// derived from `File` nodes rather than parsed language metadata, since
    /// we don't store the latter separately from what tree-sitter grammar
    /// matched the extension in the first place.
    pub fn file_extension_counts(&self) -> Result<Vec<(String, i64)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT file_path FROM nodes WHERE kind = 'File'")?;
        let paths: Vec<String> = stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;

        let mut counts: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
        for path in paths {
            let ext = Path::new(&path)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("(no extension)")
                .to_string();
            *counts.entry(ext).or_insert(0) += 1;
        }

        let mut result: Vec<_> = counts.into_iter().collect();
        result.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(result)
    }

    /// `detect_changes`-equivalent: definitions whose line range overlaps a
    /// given span in a file (e.g. a git diff hunk).
    pub fn nodes_overlapping(
        &self,
        file_path: &str,
        start_line: u32,
        end_line: u32,
    ) -> Result<Vec<NodeRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, name, qualified_name, file_path, start_line, end_line
             FROM nodes
             WHERE file_path = ?1 AND kind != 'File' AND start_line <= ?3 AND end_line >= ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![file_path, start_line, end_line], |row| {
            Ok(NodeRecord {
                id: row.get(0)?,
                kind: NodeKind::from_str(&row.get::<_, String>(1)?),
                name: row.get(2)?,
                qualified_name: row.get(3)?,
                file_path: row.get(4)?,
                start_line: row.get(5)?,
                end_line: row.get(6)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// `get_architecture`-equivalent building block: files ranked by how
    /// many definitions they contain.
    pub fn busiest_files(&self, limit: u32) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT file_path, COUNT(*) as cnt FROM nodes
             WHERE kind != 'File' GROUP BY file_path ORDER BY cnt DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// `get_architecture`'s opt-in grouped mode (issue #90): groups every
    /// node by its `file_path`'s directory at `depth`, then classifies
    /// every edge as within-group or cross-group by looking up its two
    /// endpoints' groups. Reuses only what's already in `nodes`/`edges` -
    /// no new indexing or extraction, matching #89's established pattern
    /// for this kind of opt-in richer-response mode.
    pub fn directory_groups(&self, depth: usize) -> Result<GroupedArchitecture> {
        let mut node_stmt = self.conn.prepare("SELECT id, kind, file_path FROM nodes")?;
        let node_rows: Vec<(i64, String, String)> = node_stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;

        let mut group_of: std::collections::HashMap<i64, String> = std::collections::HashMap::new();
        let mut kind_counts: std::collections::HashMap<
            String,
            std::collections::HashMap<String, i64>,
        > = std::collections::HashMap::new();
        for (id, kind, file_path) in node_rows {
            let group = directory_group_key(&file_path, depth);
            group_of.insert(id, group.clone());
            *kind_counts
                .entry(group)
                .or_default()
                .entry(kind)
                .or_insert(0) += 1;
        }

        let mut groups: Vec<DirectoryGroup> = kind_counts
            .into_iter()
            .map(|(path, counts)| {
                let total_nodes = counts.values().sum();
                let mut node_counts: Vec<(String, i64)> = counts.into_iter().collect();
                node_counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                DirectoryGroup {
                    path,
                    node_counts,
                    total_nodes,
                }
            })
            .collect();
        groups.sort_by(|a, b| {
            b.total_nodes
                .cmp(&a.total_nodes)
                .then_with(|| a.path.cmp(&b.path))
        });

        let mut edge_stmt = self.conn.prepare("SELECT src_id, dst_id FROM edges")?;
        let edge_rows: Vec<(i64, i64)> = edge_stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;

        let mut within_group_edges = 0i64;
        let mut cross: std::collections::HashMap<(String, String), i64> =
            std::collections::HashMap::new();
        for (src, dst) in edge_rows {
            let (Some(src_group), Some(dst_group)) = (group_of.get(&src), group_of.get(&dst))
            else {
                continue;
            };
            if src_group == dst_group {
                within_group_edges += 1;
            } else {
                *cross
                    .entry((src_group.clone(), dst_group.clone()))
                    .or_insert(0) += 1;
            }
        }

        let mut cross_group_edges: Vec<CrossGroupEdge> = cross
            .into_iter()
            .map(|((from, to), count)| CrossGroupEdge { from, to, count })
            .collect();
        cross_group_edges.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.from.cmp(&b.from))
                .then_with(|| a.to.cmp(&b.to))
        });

        Ok(GroupedArchitecture {
            groups,
            within_group_edges,
            cross_group_edges,
        })
    }

    /// `trace_call_path`-equivalent: BFS over CALLS edges up to `max_depth`.
    ///
    /// Each returned node is tagged with the `EdgeKind` of the edge that
    /// *first* reached it during the BFS (issue #59). A node can in
    /// principle be reachable via both a `Calls` (tree-sitter, name-based)
    /// edge and a `CallsResolved` (LSP-verified) edge from different
    /// callers/layers - rather than reporting every kind that ever links to
    /// it (which would turn one node into a set of provenance tags and
    /// complicate every consumer), this reports the kind of whichever edge
    /// the standard BFS visited it through first. Since a node is only ever
    /// enqueued once (the existing `visited` dedup), "first reached" and
    /// "the edge that produced this BFS result" are the same edge - so this
    /// adds provenance without changing which nodes come back or in what
    /// count, only how each one is labeled.
    pub fn trace_calls(
        &self,
        function_name: &str,
        direction: Direction,
        max_depth: u32,
    ) -> Result<Vec<TracedNode>> {
        let start_ids: Vec<i64> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM nodes WHERE name = ?1 AND kind = 'Function'")?;
            let rows = stmt.query_map([function_name], |row| row.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let mut visited: std::collections::HashSet<i64> = start_ids.iter().copied().collect();
        let mut frontier = start_ids;
        let mut result_ids = Vec::new();
        let mut result_kinds: std::collections::HashMap<i64, EdgeKind> =
            std::collections::HashMap::new();

        // One batched IN (...) query per BFS level, not one query per
        // frontier node - matches the pattern `subgraph_edges` already uses.
        // A wide fan-in/fan-out function (a common "hub") used to turn each
        // level into dozens-to-hundreds of individual round trips. See
        // issue #33.
        //
        // Two things a PR reviewer flagged worth knowing, neither a
        // correctness bug: the result *set* per level is identical to the
        // old per-node loop (verified by 3 new tests, including a diamond
        // shape asserting no duplication), but rows now come back in
        // edges-table scan order rather than frontier-node order - if a
        // level is large enough to hit `trace_call_path`'s `limit`
        // truncation, which specific nodes get cut could differ from
        // before (harmless; `total_nodes` stays exact either way). And the
        // IN-list is unbounded per level - bundled SQLite caps bound
        // variables around 32766, so a single BFS level wider than that
        // would fail outright rather than degrade; `subgraph_edges` already
        // carries this same unbounded-IN-list shape, and real call-graph
        // fan-out is nowhere near that width today.
        for _ in 0..max_depth {
            if frontier.is_empty() {
                break;
            }
            let placeholders = frontier.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let column = match direction {
                Direction::Outbound => "src_id",
                Direction::Inbound => "dst_id",
            };
            let select = match direction {
                Direction::Outbound => "dst_id",
                Direction::Inbound => "src_id",
            };
            // Unions CALLS_RESOLVED alongside the static CALLS edges - see
            // EdgeKind::CallsResolved. Issue #10. The edge's own `kind` is
            // also selected now (issue #59) so each newly-visited neighbor
            // can be tagged with the provenance of the edge that found it.
            let sql = format!(
                "SELECT {select}, kind FROM edges WHERE kind IN ('CALLS', 'CALLS_RESOLVED') AND {column} IN ({placeholders})"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let params: Vec<&dyn rusqlite::ToSql> = frontier
                .iter()
                .map(|id| id as &dyn rusqlite::ToSql)
                .collect();
            let rows = stmt.query_map(params.as_slice(), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;

            let mut next_frontier = Vec::new();
            for row in rows {
                let (neighbor, kind_str) = row?;
                let Some(kind) = EdgeKind::from_edges_kind_str(&kind_str) else {
                    continue;
                };
                if visited.insert(neighbor) {
                    next_frontier.push(neighbor);
                    result_ids.push(neighbor);
                    result_kinds.insert(neighbor, kind);
                } else if kind == EdgeKind::CallsResolved {
                    // Already visited (this level or an earlier one) - but
                    // this row shows it's also reachable via a
                    // higher-confidence CALLS_RESOLVED edge. Upgrade
                    // deterministically rather than leaving the reported
                    // provenance dependent on unordered SQL row arrival:
                    // without this, whichever of a duplicate CALLS/
                    // CALLS_RESOLVED pair SQLite happened to return first
                    // silently decided "exact" vs "heuristic" confidence -
                    // see issue #78's independent review. Never downgrades
                    // an already-CallsResolved entry back to Calls, since
                    // this branch only ever writes CallsResolved.
                    result_kinds.insert(neighbor, EdgeKind::CallsResolved);
                }
            }
            frontier = next_frontier;
        }

        if result_ids.is_empty() {
            return Ok(Vec::new());
        }

        let placeholders = result_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT id, kind, name, qualified_name, file_path, start_line, end_line
             FROM nodes WHERE id IN ({placeholders})"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::ToSql> = result_ids
            .iter()
            .map(|id| id as &dyn rusqlite::ToSql)
            .collect();
        let rows = stmt.query_map(params.as_slice(), |row| {
            let id: i64 = row.get(0)?;
            Ok((
                id,
                NodeRecord {
                    id,
                    kind: NodeKind::from_str(&row.get::<_, String>(1)?),
                    name: row.get(2)?,
                    qualified_name: row.get(3)?,
                    file_path: row.get(4)?,
                    start_line: row.get(5)?,
                    end_line: row.get(6)?,
                },
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(anyhow::Error::from)
            .map(|nodes: Vec<(i64, NodeRecord)>| {
                nodes
                    .into_iter()
                    .map(|(id, node)| TracedNode {
                        node,
                        // Defaults to Calls if somehow missing (shouldn't
                        // happen: every id in result_ids came from
                        // result_kinds in the same loop iteration) - a safe,
                        // conservative fallback rather than a panic.
                        edge_kind: result_kinds.get(&id).copied().unwrap_or(EdgeKind::Calls),
                    })
                    .collect()
            })
    }
}

/// Regression tests for issue #77: `dead_functions` needs a directory-scope
/// filter so a monorepo's vendored/generated code doesn't drown out the real
/// package's dead-code candidates, and the prefix match must be a real path
/// prefix (not a naive string prefix that would false-match a sibling
/// directory sharing the same leading characters).
#[cfg(test)]
mod dead_functions_path_scoping_tests {
    use super::*;

    fn temp_store(name: &str) -> GraphStore {
        let dir = std::env::temp_dir().join(format!(
            "nexus_dead_functions_scoping_test_{name}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        GraphStore::open(&dir.join("graph.db")).unwrap()
    }

    /// Builds a fixture mirroring the shape that surfaced #77: one real
    /// package (`pkg/events`) and one vendored subdirectory
    /// (`pkg/events-vendor` - deliberately a *sibling* whose name shares the
    /// `pkg/events` string prefix), each with one dead function.
    fn scoping_fixture(name: &str) -> GraphStore {
        let store = temp_store(name);
        store
            .insert_node(
                NodeKind::Function,
                "real_dead",
                "pkg::events::real_dead",
                "pkg/events/lib.rs",
                1,
                3,
            )
            .unwrap();
        store
            .insert_node(
                NodeKind::Function,
                "vendor_dead",
                "pkg::events_vendor::vendor_dead",
                "pkg/events-vendor/lib.js",
                1,
                3,
            )
            .unwrap();
        // A caller/callee pair under the real package, so the fixture also
        // exercises that a call edge still suppresses the *callee* as a
        // candidate within the scoped subdirectory (the caller itself has
        // no inbound edge, so it's correctly still flagged dead).
        let caller = store
            .insert_node(
                NodeKind::Function,
                "caller",
                "pkg::events::caller",
                "pkg/events/lib.rs",
                5,
                8,
            )
            .unwrap();
        let callee = store
            .insert_node(
                NodeKind::Function,
                "callee",
                "pkg::events::callee",
                "pkg/events/lib.rs",
                10,
                12,
            )
            .unwrap();
        store.insert_edge(caller, callee, EdgeKind::Calls).unwrap();
        store
    }

    #[test]
    fn unscoped_returns_dead_functions_from_every_directory() {
        let store = scoping_fixture("unscoped");
        let dead = store.dead_functions(None).unwrap();
        let names: Vec<_> = dead.iter().map(|n| n.name.as_str()).collect();
        assert!(names.contains(&"real_dead"));
        assert!(names.contains(&"vendor_dead"));
        assert!(names.contains(&"caller"), "nothing calls caller itself");
        assert!(
            !names.contains(&"callee"),
            "callee has an inbound edge from caller"
        );
    }

    #[test]
    fn scoped_to_the_real_package_excludes_the_vendored_sibling() {
        let store = scoping_fixture("scoped_real");
        let dead = store.dead_functions(Some("pkg/events")).unwrap();
        let names: std::collections::HashSet<&str> = dead.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(
            names,
            ["real_dead", "caller"].into_iter().collect(),
            "a naive string-prefix match would also pull in pkg/events-vendor"
        );
    }

    #[test]
    fn scoped_to_the_vendored_sibling_excludes_the_real_package() {
        let store = scoping_fixture("scoped_vendor");
        let dead = store.dead_functions(Some("pkg/events-vendor")).unwrap();
        let names: Vec<_> = dead.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["vendor_dead"]);
    }

    #[test]
    fn trailing_slash_and_backslashes_are_normalized() {
        let store = scoping_fixture("trailing_norm");
        let with_slash = store.dead_functions(Some("pkg/events/")).unwrap();
        let with_backslash = store.dead_functions(Some("pkg\\events")).unwrap();
        let expected: std::collections::HashSet<&str> =
            ["real_dead", "caller"].into_iter().collect();
        assert_eq!(
            with_slash
                .iter()
                .map(|n| n.name.as_str())
                .collect::<std::collections::HashSet<_>>(),
            expected
        );
        assert_eq!(
            with_backslash
                .iter()
                .map(|n| n.name.as_str())
                .collect::<std::collections::HashSet<_>>(),
            expected
        );
    }

    #[test]
    fn an_exact_file_path_prefix_matches_only_that_file() {
        let store = scoping_fixture("exact_file");
        let dead = store.dead_functions(Some("pkg/events/lib.rs")).unwrap();
        let names: std::collections::HashSet<&str> = dead.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["real_dead", "caller"].into_iter().collect());
    }

    #[test]
    fn a_prefix_containing_like_wildcards_is_treated_literally() {
        let store = temp_store("wildcards");
        store
            .insert_node(
                NodeKind::Function,
                "underscore_dead",
                "pkg::a_b::underscore_dead",
                "pkg/a_b/lib.rs",
                1,
                3,
            )
            .unwrap();
        store
            .insert_node(
                NodeKind::Function,
                "axb_dead",
                "pkg::axb::axb_dead",
                "pkg/axb/lib.rs",
                1,
                3,
            )
            .unwrap();
        // "pkg/a_b" as a LIKE pattern would (without escaping) also match
        // "pkg/axb" via SQL's single-character `_` wildcard.
        let dead = store.dead_functions(Some("pkg/a_b")).unwrap();
        let names: Vec<_> = dead.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["underscore_dead"]);
    }
}

/// Regression tests for issue #58: a pathological query must be bounded by
/// wall-clock time, not run to completion (or hang forever).
#[cfg(test)]
mod query_timeout_tests {
    use super::*;
    use std::time::Duration;

    fn temp_store(name: &str) -> GraphStore {
        let dir = std::env::temp_dir().join(format!(
            "nexus_query_timeout_test_{name}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        GraphStore::open(&dir.join("graph.db")).unwrap()
    }

    #[test]
    fn a_slow_query_is_interrupted_once_the_timeout_elapses() {
        let store = temp_store("slow");
        store.set_query_timeout(Duration::from_millis(50));

        // An effectively-unbounded recursive CTE - stands in for a
        // pathological caller-supplied query. Without the progress handler
        // this would run for a very long time; with it, SQLite aborts the
        // statement shortly after the timeout elapses.
        let start = std::time::Instant::now();
        let result: rusqlite::Result<i64> = store.conn.query_row(
            "WITH RECURSIVE cnt(x) AS (VALUES(0) UNION ALL SELECT x+1 FROM cnt LIMIT 2000000000) \
             SELECT count(*) FROM cnt",
            [],
            |row| row.get(0),
        );
        let elapsed = start.elapsed();

        store.clear_query_timeout();
        assert!(
            result.is_err(),
            "pathological query should be interrupted, not complete"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "interrupt took too long: {elapsed:?}"
        );
    }

    #[test]
    fn an_ordinary_query_is_unaffected_by_a_generous_timeout() {
        let store = temp_store("fast");
        store.set_query_timeout(Duration::from_secs(30));

        let result: rusqlite::Result<i64> = store.conn.query_row("SELECT 1", [], |row| row.get(0));

        store.clear_query_timeout();
        assert_eq!(result.unwrap(), 1);
    }
}

/// Regression test for issue #62: opening a database that still has the
/// pre-removal `embeddings` table must migrate it away (DROP) rather than
/// erroring or leaving it in place unused.
#[cfg(test)]
mod embeddings_migration_tests {
    use super::*;

    #[test]
    fn open_drops_a_pre_existing_embeddings_table() {
        let dir = std::env::temp_dir().join(format!(
            "nexus_embeddings_migration_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db_path = dir.join("graph.db");

        {
            let store = GraphStore::open(&db_path).unwrap();
            // Simulate a pre-removal database by recreating the old table
            // directly, bypassing `open`'s own (now embeddings-free) schema.
            store
                .conn
                .execute_batch(
                    "CREATE TABLE embeddings (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        node_id INTEGER NOT NULL,
                        model TEXT NOT NULL,
                        dim INTEGER NOT NULL,
                        chunk_text TEXT NOT NULL,
                        embedding BLOB NOT NULL
                    );
                    CREATE INDEX idx_embeddings_node ON embeddings(node_id);",
                )
                .unwrap();
        }

        // Reopening must migrate the old table away.
        let store = GraphStore::open(&db_path).unwrap();
        let exists: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='embeddings'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(exists, 0, "embeddings table must be dropped on open");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Regression tests for issue #32: `GraphStore::open` used to create
/// `graph.db` (and its containing directory) at the process umask's mode
/// instead of owner-only.
#[cfg(test)]
#[cfg(unix)]
mod permission_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn open_creates_the_db_file_and_project_dir_owner_only() {
        let dir = std::env::temp_dir().join(format!(
            "nexus_graphstore_permissions_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db_path = dir.join("graph.db");

        let _store = GraphStore::open(&db_path).unwrap();

        let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "project data dir must be owner-only");

        let file_mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "graph.db must be owner-only");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_normalizes_a_pre_existing_looser_directory_mode() {
        // Simulates an existing install upgrading into this fix - the
        // directory already exists with a looser mode from before it, and
        // open() must still tighten it, not just skip create_dir_all's
        // no-op path and leave the old mode in place.
        let dir = std::env::temp_dir().join(format!(
            "nexus_graphstore_permissions_upgrade_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let db_path = dir.join("graph.db");
        let _store = GraphStore::open(&db_path).unwrap();

        let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Regression tests for issue #33: `trace_calls`'s BFS used to issue one
/// query per frontier node instead of one batched query per level - these
/// specifically exercise levels with more than one node in the frontier at
/// once, since a single-node-per-level graph wouldn't distinguish the old
/// per-node loop from the new batched query.
#[cfg(test)]
mod trace_calls_tests {
    use super::*;

    fn temp_store(name: &str) -> GraphStore {
        // A dedicated per-test subdirectory, not a file directly under the
        // shared system temp root - GraphStore::open now hardens its
        // parent directory's mode (see issue #32), and that must never be
        // the actual `/tmp`.
        let dir = std::env::temp_dir().join(format!(
            "nexus_trace_calls_test_{name}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        GraphStore::open(&dir.join("graph.db")).unwrap()
    }

    fn func(store: &GraphStore, name: &str) -> i64 {
        store
            .insert_node(
                NodeKind::Function,
                name,
                &format!("a.rs::{name}#1"),
                "a.rs",
                1,
                2,
            )
            .unwrap()
    }

    #[test]
    fn outbound_batches_a_multi_node_frontier_and_finds_every_callee() {
        let store = temp_store("outbound_fanout");
        // root -> {a, b, c} (one level, three nodes in the same frontier),
        // then a -> leaf, b -> leaf (same leaf reached two ways - must not
        // be duplicated), c has no further calls.
        let root = func(&store, "root");
        let a = func(&store, "a");
        let b = func(&store, "b");
        let c = func(&store, "c");
        let leaf = func(&store, "leaf");
        store.insert_edge(root, a, EdgeKind::Calls).unwrap();
        store.insert_edge(root, b, EdgeKind::Calls).unwrap();
        store.insert_edge(root, c, EdgeKind::Calls).unwrap();
        store.insert_edge(a, leaf, EdgeKind::Calls).unwrap();
        store.insert_edge(b, leaf, EdgeKind::Calls).unwrap();

        let result = store.trace_calls("root", Direction::Outbound, 3).unwrap();
        let names: std::collections::HashSet<&str> =
            result.iter().map(|n| n.node.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "c", "leaf"].into_iter().collect());
        assert_eq!(
            result.len(),
            4,
            "leaf reached via two paths must not be duplicated"
        );
    }

    #[test]
    fn inbound_batches_a_multi_node_frontier_and_finds_every_caller() {
        let store = temp_store("inbound_fanin");
        // {a, b, c} -> target (three distinct callers of the same function,
        // one BFS level with three nodes in the frontier).
        let target = func(&store, "target");
        let a = func(&store, "a");
        let b = func(&store, "b");
        let c = func(&store, "c");
        store.insert_edge(a, target, EdgeKind::Calls).unwrap();
        store.insert_edge(b, target, EdgeKind::Calls).unwrap();
        store.insert_edge(c, target, EdgeKind::Calls).unwrap();

        let result = store.trace_calls("target", Direction::Inbound, 3).unwrap();
        let names: std::collections::HashSet<&str> =
            result.iter().map(|n| n.node.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "c"].into_iter().collect());
    }

    #[test]
    fn max_depth_stops_the_batched_walk_at_the_right_level() {
        let store = temp_store("depth_limit");
        let a = func(&store, "a");
        let b = func(&store, "b");
        let c = func(&store, "c");
        store.insert_edge(a, b, EdgeKind::Calls).unwrap();
        store.insert_edge(b, c, EdgeKind::Calls).unwrap();

        let one_level = store.trace_calls("a", Direction::Outbound, 1).unwrap();
        assert_eq!(one_level.len(), 1);
        assert_eq!(one_level[0].node.name, "b");

        let two_levels = store.trace_calls("a", Direction::Outbound, 2).unwrap();
        let names: std::collections::HashSet<&str> =
            two_levels.iter().map(|n| n.node.name.as_str()).collect();
        assert_eq!(names, ["b", "c"].into_iter().collect());
    }

    /// Regression tests for issue #59: a `TracedNode` must carry the kind of
    /// the edge that reached it, since a plain `CALLS` (tree-sitter,
    /// name-based) hop is far less trustworthy than a `CALLS_RESOLVED`
    /// (LSP-verified, issue #10) one.
    #[test]
    fn a_node_reached_only_via_calls_is_tagged_heuristic() {
        let store = temp_store("provenance_heuristic");
        let a = func(&store, "a");
        let b = func(&store, "b");
        store.insert_edge(a, b, EdgeKind::Calls).unwrap();

        let result = store.trace_calls("a", Direction::Outbound, 1).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].node.name, "b");
        assert_eq!(result[0].edge_kind, EdgeKind::Calls);
    }

    #[test]
    fn a_node_reached_via_calls_resolved_is_tagged_lsp_verified() {
        let store = temp_store("provenance_resolved");
        let a = func(&store, "a");
        let b = func(&store, "b");
        // No plain `Calls` edge here at all - this call was only ever found
        // by LSP enrichment (e.g. a cross-file reference the static,
        // same-file-only pass missed), matching how `enrich_with_lsp` only
        // ever *adds* `CallsResolved` edges alongside (or instead of, when
        // the static pass found nothing) `Calls` edges.
        store.insert_edge(a, b, EdgeKind::CallsResolved).unwrap();

        let result = store.trace_calls("a", Direction::Outbound, 1).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].node.name, "b");
        assert_eq!(result[0].edge_kind, EdgeKind::CallsResolved);
    }

    /// Regression for issue #78's independent review: when a node is
    /// reachable via *both* a `Calls` and a `CallsResolved` edge in the
    /// same BFS level, the reported provenance must deterministically be
    /// `CallsResolved` regardless of which row SQLite's unordered `SELECT`
    /// happens to return first - not an accident of row-arrival order.
    /// This test and the one below it insert the two edges in opposite
    /// orders, so a regression that only breaks one insertion order can't
    /// hide.
    #[test]
    fn a_callee_reached_via_calls_and_calls_resolved_in_the_same_level_upgrades_to_resolved() {
        let store = temp_store("provenance_upgrade_same_level");
        let root = func(&store, "root");
        let shared_target = func(&store, "shared_target");
        // Two distinct edges from the same root to the same target - one
        // heuristic, one LSP-resolved (a plausible real shape: the static
        // pass found a name-based match, and LSP enrichment separately
        // confirmed the same call). Insert CallsResolved first here, the
        // opposite order from the next test, to prove the outcome doesn't
        // depend on insertion/row order.
        store
            .insert_edge(root, shared_target, EdgeKind::CallsResolved)
            .unwrap();
        store
            .insert_edge(root, shared_target, EdgeKind::Calls)
            .unwrap();

        let result = store.trace_calls("root", Direction::Outbound, 1).unwrap();
        assert_eq!(result.len(), 1, "the same target must not be duplicated");
        assert_eq!(
            result[0].edge_kind,
            EdgeKind::CallsResolved,
            "CallsResolved must win over Calls regardless of which edge SQLite's \
             unordered SELECT happens to return first"
        );
    }

    #[test]
    fn a_callee_reached_via_calls_and_calls_resolved_upgrades_regardless_of_insert_order() {
        let store = temp_store("provenance_upgrade_reverse_order");
        let root = func(&store, "root");
        let shared_target = func(&store, "shared_target");
        // Same shape as above, Calls inserted first this time.
        store
            .insert_edge(root, shared_target, EdgeKind::Calls)
            .unwrap();
        store
            .insert_edge(root, shared_target, EdgeKind::CallsResolved)
            .unwrap();

        let result = store.trace_calls("root", Direction::Outbound, 1).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].edge_kind,
            EdgeKind::CallsResolved,
            "CallsResolved must win over Calls regardless of insertion order either"
        );
    }

    // --- directory_groups / directory_group_key (issue #90) ---

    #[test]
    fn directory_group_key_takes_the_first_depth_components_of_the_parent_dir() {
        assert_eq!(directory_group_key("pkg/events/lib.rs", 1), "pkg");
        assert_eq!(directory_group_key("pkg/events/lib.rs", 2), "pkg/events");
        // depth beyond the actual nesting just returns everything there is.
        assert_eq!(directory_group_key("pkg/events/lib.rs", 5), "pkg/events");
    }

    #[test]
    fn directory_group_key_roots_a_file_with_no_parent_dir_to_dot() {
        assert_eq!(directory_group_key("main.rs", 1), ".");
    }

    /// Three directories: `pkg/a` and `pkg/b` each have dense internal
    /// calls (two calls apiece, all within-directory), and exactly one call
    /// crosses from `pkg/a` into `pkg/b`. A third, uninvolved directory
    /// (`pkg/c`) has one function with no calls at all, to confirm an
    /// all-internal (zero-cross-edge) group is still reported correctly.
    fn multi_directory_fixture(name: &str) -> GraphStore {
        let store = temp_store(name);
        let a1 = store
            .insert_node(NodeKind::Function, "a1", "pkg::a::a1", "pkg/a/lib.rs", 1, 3)
            .unwrap();
        let a2 = store
            .insert_node(NodeKind::Function, "a2", "pkg::a::a2", "pkg/a/lib.rs", 5, 7)
            .unwrap();
        let a_type = store
            .insert_node(
                NodeKind::Type,
                "AThing",
                "pkg::a::AThing",
                "pkg/a/lib.rs",
                9,
                12,
            )
            .unwrap();
        let b1 = store
            .insert_node(NodeKind::Function, "b1", "pkg::b::b1", "pkg/b/lib.rs", 1, 3)
            .unwrap();
        let b2 = store
            .insert_node(NodeKind::Function, "b2", "pkg::b::b2", "pkg/b/lib.rs", 5, 7)
            .unwrap();
        let _c1 = store
            .insert_node(NodeKind::Function, "c1", "pkg::c::c1", "pkg/c/lib.rs", 1, 3)
            .unwrap();

        // Dense within-`pkg/a` calls.
        store.insert_edge(a1, a2, EdgeKind::Calls).unwrap();
        store.insert_edge(a2, a1, EdgeKind::Calls).unwrap();
        let _ = a_type;
        // Dense within-`pkg/b` calls.
        store.insert_edge(b1, b2, EdgeKind::Calls).unwrap();
        store.insert_edge(b2, b1, EdgeKind::Calls).unwrap();
        // The one cross-directory call: pkg/a -> pkg/b.
        store.insert_edge(a1, b1, EdgeKind::Calls).unwrap();

        store
    }

    #[test]
    fn groups_nodes_by_top_level_directory_with_per_kind_counts() {
        let store = multi_directory_fixture("groups_by_dir");
        // depth 2 to distinguish pkg/a from pkg/b/pkg/c (all share the
        // `pkg` top-level directory in this fixture).
        let result = store.directory_groups(2).unwrap();

        let by_path: std::collections::HashMap<&str, &DirectoryGroup> =
            result.groups.iter().map(|g| (g.path.as_str(), g)).collect();
        assert_eq!(by_path["pkg/a"].total_nodes, 3);
        assert_eq!(by_path["pkg/b"].total_nodes, 2);
        assert_eq!(by_path["pkg/c"].total_nodes, 1);

        let a_counts: std::collections::HashMap<&str, i64> = by_path["pkg/a"]
            .node_counts
            .iter()
            .map(|(k, c)| (k.as_str(), *c))
            .collect();
        assert_eq!(a_counts["Function"], 2);
        assert_eq!(a_counts["Type"], 1);
    }

    #[test]
    fn counts_within_group_calls_separately_from_the_one_cross_group_call() {
        let store = multi_directory_fixture("cross_group_edges");
        let result = store.directory_groups(2).unwrap();

        assert_eq!(
            result.within_group_edges, 4,
            "the two internal calls in each of pkg/a and pkg/b"
        );
        assert_eq!(result.cross_group_edges.len(), 1);
        let cross = &result.cross_group_edges[0];
        assert_eq!(cross.from, "pkg/a");
        assert_eq!(cross.to, "pkg/b");
        assert_eq!(cross.count, 1);
    }

    #[test]
    fn a_directory_with_no_calls_reports_zero_cross_group_involvement() {
        let store = multi_directory_fixture("isolated_dir");
        let result = store.directory_groups(2).unwrap();
        let touches_c = result
            .cross_group_edges
            .iter()
            .any(|e| e.from == "pkg/c" || e.to == "pkg/c");
        assert!(!touches_c, "pkg/c has no calls in or out");
    }
}

#[cfg(test)]
mod edge_kind_tests {
    use super::EdgeKind::{self, *};

    /// Issue #144: every EdgeKind must read back as itself; a new kind
    /// forgotten in `from_edges_kind_str` must never be read as CALLS.
    #[test]
    fn every_edge_kind_round_trips() {
        for kind in [
            Defines,
            Calls,
            Contains,
            CallsResolved,
            LinksTo,
            Tagged,
            ReferencesProject,
            ReferencesProjectConditional,
            ReferencesPackage,
            ReferencesPackageConditional,
            CanvasContains,
            CanvasLink,
            CanvasRefersTo,
        ] {
            assert_eq!(EdgeKind::from_edges_kind_str(kind.as_str()), Some(kind));
        }
        assert_eq!(EdgeKind::from_edges_kind_str("SOMETHING_NEW"), None);
    }
}
