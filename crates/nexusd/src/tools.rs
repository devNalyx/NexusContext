use crate::memory_tools;
use anyhow::{anyhow, bail, Result};
use nexus_core::{project_hash, Config, Paths, Registry, SourceConfig, WatcherConfig};
use nexus_index::{self as index, index_project, Direction, NodeRecord};
use nexus_memory::Ledger;
use serde_json::{json, Value};
use std::path::PathBuf;

/// Hard ceiling on any caller-supplied `limit`, independent of each tool's
/// own default - a single bad call from a coding agent can't blow up a
/// response regardless of what limit it asked for. See change_proposal.md.
const SERVER_MAX_LIMIT: u32 = 200;

/// Hard ceiling on `search_code`'s continuation offset. It bounds the SQL
/// LIMIT an agent can ask SQLite to skip without a new tool or a new catalog
/// entry (issue #123); 100k hits is far beyond a useful paged scan.
const SERVER_MAX_OFFSET: u32 = 100_000;

fn clamp_limit(requested: u32) -> u32 {
    requested.min(SERVER_MAX_LIMIT)
}

fn clamp_offset(requested: u64) -> u32 {
    requested.min(SERVER_MAX_OFFSET as u64) as u32
}

/// Hard ceiling on any caller-supplied graph traversal `depth`. Unlike
/// `limit` (a result-count cap), `depth` controls how far a call-graph walk
/// fans out - cost grows combinatorially with it on a densely-connected
/// graph, so an unbounded value from a bad/adversarial agent call can blow
/// up latency and memory even with `limit` already capped. See issue #58.
pub(crate) const SERVER_MAX_DEPTH: u32 = 10;

pub(crate) fn clamp_depth(requested: u32) -> u32 {
    requested.min(SERVER_MAX_DEPTH)
}

/// Hard ceiling on explicit multi-source fan-out. This bounds daemon work
/// and response size; there is deliberately no implicit federation across
/// all registered sources.
const SERVER_MAX_SOURCES: usize = 16;

/// Shared schema fragment for the opt-in `sources` argument on the five
/// read tools that support explicit fan-out. Kept in one place so the
/// description cannot drift between tools.
fn sources_schema() -> Value {
    json!({
        "type": "array",
        "items": { "type": "string" },
        "minItems": 1,
        "maxItems": SERVER_MAX_SOURCES,
        "description": "Explicit registered source ids or resource URIs from list_sources. Mutually exclusive with repo_path; no implicit federation."
    })
}

/// Per-tool call/error/byte counters for `get_session_usage`, scoped to
/// *this process* rather than persisted like `nexus_core::stats`'s
/// lifetime-aggregate `usage_stats.json` - `nexusd mcp` is spawned fresh
/// per agent session, so in-memory-only naturally gives "this session"
/// instead of "ever" without needing an explicit session id or a reset
/// call anywhere.
struct SessionToolStats {
    call_count: u64,
    error_count: u64,
    output_bytes: u64,
}

/// Static allow-list backing `get_session_usage`'s "reads avoided"
/// counterfactual (issues #11, #40 follow-up 1) - a tool counts here only
/// if a successful call plausibly substituted for a manual file
/// read/grep the calling agent would otherwise have done. Deliberately
/// conservative and name-based rather than inspecting each call's
/// args/result for a finer-grained split (e.g. `get_file_context` ranged
/// vs full) - a full-file `get_file_context` still substitutes a manual
/// read, so it counts too; the false-positive-prone or scan-shaped tools
/// below are excluded outright instead of trying to weight them.
///
/// Deliberately excluded, with the caller left to judge each themselves:
/// `search_code` (a scan's hits still typically need a real read afterward -
/// the hit isn't the substitute), `detect_dead_code` (own tool description
/// documents a high false-positive
/// rate - not a confident "avoided" signal), `query_graph` (an ad-hoc power
/// query, not a stand-in for a plain read), `index_repository` (setup cost,
/// not a saving), `delete_project`/`get_session_usage` (admin/meta, not
/// reads at all).
const READS_AVOIDED_TOOLS: &[&str] = &[
    "get_file_context",
    "trace_call_path",
    "search_graph",
    "get_architecture",
    "detect_changes",
    "query_planner",
    "vault_context",
];

static SESSION_USAGE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, SessionToolStats>>,
> = std::sync::OnceLock::new();
static SESSION_STARTED_UNIX: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

/// First call in this process wins and is cheap to be a second or two off -
/// this is "roughly when did this session start," not an audit timestamp.
fn session_started_unix() -> u64 {
    *SESSION_STARTED_UNIX.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    })
}

fn record_session_call(name: &str, output_bytes: u64, is_error: bool) {
    let map = SESSION_USAGE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut map = map.lock().unwrap();
    let entry = map.entry(name.to_string()).or_insert(SessionToolStats {
        call_count: 0,
        error_count: 0,
        output_bytes: 0,
    });
    entry.call_count += 1;
    if is_error {
        entry.error_count += 1;
    }
    entry.output_bytes += output_bytes;
}

/// Pure summary over an already-collected stats map, factored out of
/// `get_session_usage` so it's testable against a small local map instead of
/// the process-wide `SESSION_USAGE` singleton (which real tool dispatch also
/// writes to, making exact-count assertions against it flaky across the rest
/// of this module's tests). See `READS_AVOIDED_TOOLS` for the allow-list and
/// `get_session_usage` for why only successful calls count.
fn reads_avoided_summary(map: &std::collections::HashMap<String, SessionToolStats>) -> (u64, u64) {
    let qualifying = || {
        map.iter()
            .filter(|(name, _)| READS_AVOIDED_TOOLS.contains(&name.as_str()))
    };
    let count = qualifying()
        .map(|(_, s)| s.call_count - s.error_count)
        .sum();
    let bytes = qualifying().map(|(_, s)| s.output_bytes).sum();
    (count, bytes)
}

/// A plain character-count heuristic (roughly 4 bytes/token for English-ish
/// code and prose), not a real tokenizer - nexusd has no reason to carry a
/// tokenizer dependency just for a ballpark. Good enough for "roughly how
/// much of my budget did this cost," not for anything that needs to match a
/// specific model's actual count.
fn estimate_tokens(bytes: u64) -> u64 {
    bytes / 4
}

pub fn tool_definitions() -> Value {
    let structural = json!([
        {
            "name": "index_repository",
            "description": "Build or rebuild the knowledge graph for a directory. Run this before other tools on a project you haven't indexed yet. `deep: true` also runs LSP-resolved-symbol enrichment if configured - see README.md.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_path": { "type": "string" },
                    "deep": { "type": "boolean", "default": false }
                },
                "required": ["repo_path"]
            }
        },
        {
            "name": "list_sources",
            "description": "List human-registered external knowledge sources (e.g. Obsidian vaults) with their canonical root and provenance URI. Read-only: registration is a CLI/control-plane act, and source metadata is not approval for curated facts.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "search_graph",
            "description": "Structural search over indexed symbols by name substring - functions/types and, for markdown docs, heading sections.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_path": { "type": "string" },
                    "sources": sources_schema(),
                    "pattern": { "type": "string" },
                    "limit": { "type": "integer", "default": 20 }
                },
                "required": ["pattern"],
                "anyOf": [
                    { "required": ["repo_path"] },
                    { "required": ["sources"] }
                ]
            }
        },
        {
            "name": "trace_call_path",
            "description": "BFS over the CALLS graph to find callers/callees of a function. Resolution is name-based, not import-aware - see README.md for per-language call-graph quality and resolution caveats. Each returned node carries `provenance`/`resolution`/`confidence` fields: `tree-sitter`/`name-match`/`heuristic` for a plain name-based CALLS edge, or `lsp`/`semantic-symbol`/`exact` where LSP enrichment (rust-analyzer) verified the reference. Response is capped: check `truncated`/`limit_clamped`. `coverage.semantic_coverage: degraded` means syntactic-only languages were touched, so an empty result is \"none found within supported coverage\", not \"no callers\". `<file scope>` = calls outside any function.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_path": { "type": "string" },
                    "name": { "type": "string" },
                    "direction": { "type": "string", "enum": ["inbound", "outbound"], "default": "outbound" },
                    "depth": { "type": "integer", "default": 3 },
                    "limit": { "type": "integer", "default": 100 }
                },
                "required": ["repo_path", "name"]
            }
        },
        {
            "name": "get_file_context",
            "description": "Read a file, optionally a specific line range, from an indexed project. With no range and full=false (default), returns only the first 300 lines with a truncation note - pass an explicit range or full=true for the rest.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_path": { "type": "string" },
                    "sources": sources_schema(),
                    "file": { "type": "string" },
                    "start_line": { "type": "integer" },
                    "end_line": { "type": "integer" },
                    "full": { "type": "boolean", "default": false }
                },
                "required": ["file"],
                "anyOf": [
                    { "required": ["repo_path"] },
                    { "required": ["sources"] }
                ]
            }
        },
        {
            "name": "get_architecture",
            "description": "Summarize an indexed project: total node/edge counts and the busiest files by definition count (code functions/types and markdown heading sections counted together). Optional `grouped=true` adds a directory-based structural breakdown (per-directory node counts by kind, plus cross-directory edge counts) - purely path-based grouping from each node's existing `file_path`, not semantic subsystem/layer inference.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_path": { "type": "string" },
                    "sources": sources_schema(),
                    "grouped": { "type": "boolean", "default": false },
                    "depth": { "type": "integer", "default": 1 }
                },
                "anyOf": [
                    { "required": ["repo_path"] },
                    { "required": ["sources"] }
                ]
            }
        },
        {
            "name": "detect_changes",
            "description": "Map uncommitted git changes to affected graph symbols (functions/types whose line range overlaps a diff hunk). Optional `blast_radius=true` additionally walks inbound callers (direct and transitive) of each changed function via the same BFS `trace_call_path` uses, up to `depth` hops - each transitive node carries the same `provenance`/`resolution`/`confidence` fields `trace_call_path` returns. Default (`blast_radius=false`) response and cost are unchanged from the plain symbol list.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_path": { "type": "string" },
                    "blast_radius": { "type": "boolean", "default": false },
                    "depth": { "type": "integer", "default": 3 },
                    "limit": { "type": "integer", "default": 100 }
                },
                "required": ["repo_path"]
            }
        },
        {
            "name": "delete_project",
            "description": "Remove a project's indexed data (graph + registry entry). Does not touch the source directory.",
            "inputSchema": {
                "type": "object",
                "properties": { "repo_path": { "type": "string" } },
                "required": ["repo_path"]
            }
        },
        {
            "name": "detect_dead_code",
            "description": "Functions with no inbound CALLS edge (excluding main). High false-positive rate expected - see README.md. Response is capped at `limit` (default 50) with a `total_flagged` count. Optional `path_prefix` restricts results to a subdirectory (or exact file) of the repo, e.g. \"pkg/events\" - useful on monorepos to exclude vendored/generated directories from the candidate set.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_path": { "type": "string" },
                    "limit": { "type": "integer", "default": 50 },
                    "path_prefix": { "type": "string" }
                },
                "required": ["repo_path"]
            }
        },
        {
            "name": "search_code",
            "description": "Grep-like full-text search over indexed file content (not symbol names) via SQLite FTS5. Covers the 11 tree-sitter languages, markdown docs, and - only when [config_index] is explicitly enabled - YAML/JSON config key paths and values. Config hits carry document number, dotted key path, 1-based line range, parse status (parsed/partial/unsupported/template_syntax), and coverage; exclusions apply before ingestion and metadata_only stores no raw values. No templating language is rendered. Query is matched as a literal phrase. Results are a page: check has_more and pass next_offset as offset for the rest — matching files can expand into several key hits. This is a bounded scan; prefer a targeted file read when you already know the location.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_path": { "type": "string" },
                    "sources": sources_schema(),
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "default": 20 },
                    "offset": {
                        "type": "integer",
                        "default": 0,
                        "description": "Skip this many hits (not files) and return the next page; use next_offset from a truncated response."
                    }
                },
                "required": ["query"],
                "anyOf": [
                    { "required": ["repo_path"] },
                    { "required": ["sources"] }
                ]
            }
        },
        {
            "name": "query_planner",
            "description": "Picks the cheapest retrieval strategy for a query (file read, symbol search, or semantic/keyword fallback) instead of the agent guessing. Returns which strategy was used alongside the results - see README.md for the exact routing rules.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_path": { "type": "string" },
                    "query": { "type": "string" },
                    "file": { "type": "string" },
                    "start_line": { "type": "integer" },
                    "end_line": { "type": "integer" }
                },
                "required": ["repo_path", "query"]
            }
        },
        {
            "name": "query_graph",
            "description": "Minimal ad-hoc graph query - one pattern shape only: MATCH (a:Kind)-[:EDGE_KIND]->(b:Kind) [WHERE ...] RETURN a|b. See README.md for the full Kind/edge vocabulary.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_path": { "type": "string" },
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "default": 20 }
                },
                "required": ["repo_path", "query"]
            }
        },
        {
            "name": "vault_context",
            "description": "Obsidian-style vault queries over indexed Markdown: follow wikilinks, find backlinks, list frontmatter/inline tags, or walk a bounded document map. Modes: links, backlinks, tags, notes_with_tag, map. Link hits carry resolution/confidence (exact-path, alias, unique-basename or unresolved). Advertised via tools.enabled or preset=full and usable only when [vault_index] enabled = true; a source registration alone never enables it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_path": { "type": "string" },
                    "sources": sources_schema(),
                    "mode": {
                        "type": "string",
                        "enum": ["links", "backlinks", "tags", "notes_with_tag", "map"]
                    },
                    "note": {
                        "type": "string",
                        "description": "Note name/path for links, backlinks and map; tag name for notes_with_tag."
                    },
                    "depth": { "type": "integer", "default": 2, "description": "Max hops for map mode only." },
                    "limit": { "type": "integer", "default": 50 }
                },
                "required": ["mode"],
                "anyOf": [
                    { "required": ["repo_path"] },
                    { "required": ["sources"] }
                ]
            }
        },
        {
            "name": "get_session_usage",
            "description": "How much data NexusContext has sent back in this session so far, per tool, with a rough token estimate - useful for keeping an eye on your own context budget. Also reports provider-reported harness tokens/cost when a harness session id is available (pass session_id explicitly, or omit it to use the most recent session the daemon saw). The two sources are kept separate: bytes/4 estimates are NEVER added to provider token counts. Counts only NexusContext's own output - not your system prompt or other tools' output.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Harness session id whose provider-reported tokens/cost to show. Omit to use the most recent session recorded by the plug."
                    }
                }
            }
        }
    ]);
    let mut all = structural
        .as_array()
        .expect("structural tools are always a JSON array")
        .clone();
    // Myelin's procedural-memory tools are now advertised from the same
    // daemon and the same catalog, so the ledger and presets see one surface.
    all.extend(
        myelind::tools::tool_definitions()
            .as_array()
            .expect("Myelin tools are always a JSON array")
            .iter()
            .cloned(),
    );
    // Curated declarative memory joins the same catalog. `recall` is the
    // only one of these in `standard`; every writing/review tool is opt-in.
    all.extend(memory_tools::definitions());
    Value::Array(all)
}

/// Source of truth for every tool `tool_definitions()` can return - kept in
/// sync via `full_preset_matches_all_tool_names` below, so a new tool added
/// to `tool_definitions()` without also being added to a preset fails a test
/// instead of silently vanishing from every preset. Includes the absorbed
/// Myelin procedural-memory tools; the default preset deliberately advertises
/// only one of them (see `STANDARD_EXTRA_TOOLS`).
const ALL_TOOL_NAMES: &[&str] = &[
    "index_repository",
    "list_sources",
    "search_graph",
    "trace_call_path",
    "get_file_context",
    "get_architecture",
    "detect_changes",
    "delete_project",
    "detect_dead_code",
    "search_code",
    "query_planner",
    "query_graph",
    "vault_context",
    "get_session_usage",
    "record_observation",
    "list_warmup_queue",
    "list_skills",
    "promote_skill",
    "record_skill_feedback",
    "mark_skill_used",
    "list_pending_review",
    "dismiss_pending_review",
    "archive_skill",
    "restore_skill",
    "render_skill_graph",
    "recall",
    "list_facts",
    "curate_fact",
    "review_fact",
    "export_memory",
    "import_memory",
];

/// A read-heavy coding session's core loop: bootstrap the index, then read
/// and trace code. Every other tool needs one of these to have run first.
const MINIMAL_TOOLS: &[&str] = &[
    "index_repository",
    "search_code",
    "get_file_context",
    "get_architecture",
    "trace_call_path",
];

/// Rounds out `MINIMAL_TOOLS` with the rest of the everyday-useful,
/// non-destructive tools.
const STANDARD_EXTRA_TOOLS: &[&str] = &[
    // Cheap, read-only discovery of registered sources so an agent doesn't
    // have to guess a vault's path or read config.toml to find it.
    "list_sources",
    "search_graph",
    "detect_changes",
    "detect_dead_code",
    "query_planner",
    "get_session_usage",
    // The one procedural tool worth a default slot: pure consumption of
    // already-promoted skills, no curation and no learning side effects.
    "list_skills",
    // Curated facts: pure budgeted read, admission gate enforced in nexus-memory.
    "recall",
];

/// Admin/destructive (`delete_project`) tools, the niche ad-hoc `query_graph`
/// DSL, and Myelin's curation/ingestion tools - opt-in via `preset = "full"`
/// or an explicit `enabled` list, not advertised by default. Keeping these
/// out of `standard` is what stops the absorbed memory engine from raising
/// every session's schema tax.
const FULL_EXTRA_TOOLS: &[&str] = &[
    "delete_project",
    "query_graph",
    "vault_context",
    "record_observation",
    "list_warmup_queue",
    "promote_skill",
    "record_skill_feedback",
    "mark_skill_used",
    "list_pending_review",
    "dismiss_pending_review",
    "archive_skill",
    "restore_skill",
    "render_skill_graph",
    // Curated-memory curation/review/OKF I/O: opt-in from the default preset.
    "list_facts",
    "curate_fact",
    "review_fact",
    "export_memory",
    "import_memory",
];

fn resolved_tool_names(config: &Config) -> std::collections::HashSet<&'static str> {
    if let Some(explicit) = &config.tools.enabled {
        return ALL_TOOL_NAMES
            .iter()
            .copied()
            .filter(|name| explicit.iter().any(|e| e == name))
            .collect();
    }
    match config.tools.preset {
        nexus_core::ToolsPreset::Minimal => MINIMAL_TOOLS.iter().copied().collect(),
        nexus_core::ToolsPreset::Standard => MINIMAL_TOOLS
            .iter()
            .chain(STANDARD_EXTRA_TOOLS)
            .copied()
            .collect(),
        nexus_core::ToolsPreset::Full => MINIMAL_TOOLS
            .iter()
            .chain(STANDARD_EXTRA_TOOLS)
            .chain(FULL_EXTRA_TOOLS)
            .copied()
            .collect(),
    }
}

/// `tools/list`'s entry point - filters `tool_definitions()` down to the
/// resolved enabled-set so a session only pays the schema-token cost for
/// tools it can actually use. See change_proposal.md.
pub fn enabled_tool_definitions(config: &Config) -> Value {
    let enabled = resolved_tool_names(config);
    let all = tool_definitions();
    Value::Array(
        all.as_array()
            .expect("tool_definitions() always returns a JSON array")
            .iter()
            .filter(|t| t["name"].as_str().is_some_and(|n| enabled.contains(n)))
            .cloned()
            .collect(),
    )
}

pub fn call(params: Value, config: &Config) -> Result<Value> {
    let name = params
        .get("name")
        .and_then(|n| n.as_str())
        .ok_or_else(|| anyhow!("missing tool name"))?;
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);

    let call_start = std::time::Instant::now();
    let result = if args.get("sources").is_some() {
        fanout_call(name, &args, config)
    } else {
        touch_for_call(name, &args);
        call_single(name, args, config)
    };

    // Phase 1 usage observability: lifetime aggregate counters only (calls,
    // errors, latency, output size), no per-call log - see
    // nexus_core::stats for why. Best-effort, never fails the call itself.
    {
        let latency_ms = call_start.elapsed().as_millis() as u64;
        let (is_error, output_bytes) = match &result {
            Ok(text) => (false, text.len() as u64),
            Err(err) => (true, err.to_string().len() as u64),
        };
        nexus_core::stats::record_mcp_call(
            &Paths::resolve().usage_stats_file(),
            name,
            latency_ms,
            output_bytes,
            is_error,
        );
        // Session-scoped counterpart to the lifetime file above - lives only
        // in this process's memory, so it naturally resets every time
        // `nexusd mcp` is spawned fresh for a new session. Backs
        // `get_session_usage`: "how much has NexusContext sent me this
        // session" is a different, agent-relevant question from "how much
        // has it ever sent anyone," which is all the persisted file answers.
        record_session_call(name, output_bytes, is_error);
    }

    match result {
        Ok(text) => {
            Ok(json!({ "content": [ { "type": "text", "text": text } ], "isError": false }))
        }
        Err(err) => Ok(
            json!({ "content": [ { "type": "text", "text": err.to_string() } ], "isError": true }),
        ),
    }
}

/// Best-effort "this project is actually being used" signal, distinct from
/// last_indexed_unix which only moves on a reindex. Extracted so explicit
/// fan-out can apply it once per selected root.
fn touch_repo_for_call(name: &str, repo_path: &std::path::Path) {
    if name == "delete_project" {
        return;
    }
    if name == "index_repository" {
        index::touch_queried(repo_path);
    } else {
        index::touch_and_catchup(repo_path);
    }
}

fn touch_for_call(name: &str, args: &Value) {
    if let Some(repo_path) = args.get("repo_path").and_then(|v| v.as_str()) {
        touch_repo_for_call(name, std::path::Path::new(repo_path));
    }
}

fn call_single(name: &str, args: Value, config: &Config) -> Result<String> {
    match name {
        "index_repository" => index_repository(args),
        "list_sources" => list_sources(config),
        "delete_project" => delete_project(args),
        "search_graph" => search_graph(args),
        "trace_call_path" => trace_call_path(args),
        "get_file_context" => get_file_context(args),
        "get_architecture" => get_architecture(args),
        "detect_changes" => detect_changes(args),
        "detect_dead_code" => detect_dead_code(args),
        "search_code" => search_code(args, config),
        "query_graph" => query_graph(args),
        "vault_context" => vault_context(args, config),
        "query_planner" => query_planner(args),
        "get_session_usage" => get_session_usage(args, config),
        // Procedural memory now lives behind this daemon's single MCP surface;
        // the absorbed engine keeps its own store/config but not a second
        // tool catalog for the agent to pay for.
        "record_observation"
        | "list_warmup_queue"
        | "list_skills"
        | "promote_skill"
        | "record_skill_feedback"
        | "mark_skill_used"
        | "list_pending_review"
        | "dismiss_pending_review"
        | "archive_skill"
        | "restore_skill"
        | "render_skill_graph" => {
            let value = myelind::tools::call(json!({ "name": name, "arguments": args }))?;
            Ok(serde_json::to_string_pretty(&value)?)
        }
        "recall" | "list_facts" | "curate_fact" | "review_fact" | "export_memory"
        | "import_memory" => memory_tools::call(name, args, config),
        _ => bail!("unknown tool: {name}"),
    }
}

/// One canonical resource URI derivation for the catalog and fan-out, so
/// callers can select by exactly the string `list_sources` showed them.
fn source_resource(source: &SourceConfig) -> String {
    source
        .resource
        .clone()
        .unwrap_or_else(|| format!("{}://{}", source.kind, source.id))
}

struct QueryRoot<'a> {
    source: &'a SourceConfig,
    repo_path: PathBuf,
    selected_by: &'static str,
}

/// Resolve an explicit `sources` selector against the enabled registry.
/// Every failure is fail-closed: no wildcard matching, no partial results
/// from a list containing an unknown/disabled/out-of-root source, and no
/// implicit use of registered roots the caller did not name.
fn resolve_query_roots<'a>(args: &Value, config: &'a Config) -> Result<Vec<QueryRoot<'a>>> {
    let requested = args
        .get("sources")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("'sources' must be a non-empty array"))?;
    if requested.is_empty() {
        bail!("'sources' must not be empty - omit it to use repo_path");
    }
    if requested.len() > SERVER_MAX_SOURCES {
        bail!(
            "'sources' exceeds the {SERVER_MAX_SOURCES}-source ceiling; select fewer sources explicitly"
        );
    }
    if args.get("repo_path").is_some() {
        bail!("'sources' and 'repo_path' are mutually exclusive");
    }

    let mut seen_ids = std::collections::HashSet::new();
    let mut roots = Vec::new();
    for value in requested {
        let selector = value
            .as_str()
            .ok_or_else(|| anyhow!("every 'sources' item must be a string"))?;
        if selector.is_empty() || selector == "*" {
            bail!("'sources' requires exact ids or resource URIs, not wildcards");
        }
        let (source, selected_by) = config
            .sources
            .iter()
            .find_map(|candidate| {
                if !candidate.enabled {
                    return None;
                }
                if candidate.id == selector {
                    Some((candidate, "id"))
                } else if source_resource(candidate) == selector {
                    Some((candidate, "resource"))
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                anyhow!("unknown or disabled source '{selector}' - call list_sources first")
            })?;
        if !seen_ids.insert(source.id.as_str()) {
            continue;
        }
        let canonical = PathBuf::from(&source.root_path)
            .canonicalize()
            .map_err(|_| anyhow!("registered root for source '{}' does not exist", source.id))?;
        if !config.is_path_allowed(&canonical) {
            bail!(
                "source '{}' is outside allowed_roots - registration never overrides path policy",
                source.id
            );
        }
        roots.push(QueryRoot {
            source,
            repo_path: canonical,
            selected_by,
        });
    }
    Ok(roots)
}

const FANOUT_TOOLS: &[&str] = &[
    "search_code",
    "search_graph",
    "get_file_context",
    "get_architecture",
    "vault_context",
];

/// Explicit, bounded multi-source reads. Each source is authorized and
/// queried independently; results are never merged into an unattributed
/// "global truth", and freshness is labelled per source.
fn fanout_call(name: &str, args: &Value, config: &Config) -> Result<String> {
    if !FANOUT_TOOLS.contains(&name) {
        bail!("'sources' fan-out is not supported by '{name}'");
    }
    let roots = resolve_query_roots(args, config)?;
    let selected_by: Vec<&str> = roots.iter().map(|root| root.selected_by).collect();
    let mut results = Vec::new();

    for root in &roots {
        touch_repo_for_call(name, &root.repo_path);
        let mut child = args.clone();
        if let Value::Object(map) = &mut child {
            map.remove("sources");
            map.insert(
                "repo_path".to_string(),
                json!(root.repo_path.to_string_lossy()),
            );
        }
        let text = call_single(name, child, config)?;
        let data = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!(text));
        results.push(json!({
            "id": root.source.id,
            "kind": root.source.kind,
            "resource": source_resource(root.source),
            "root_path": root.repo_path.to_string_lossy(),
            "index_freshness": index_freshness_json(&root.repo_path, now_unix()),
            "data": data,
        }));
    }

    Ok(serde_json::to_string_pretty(&json!({
        "sources": results,
        "source_count": results.len(),
        "selected_by": selected_by,
        "note": "Explicit fan-out only; no implicit federation. Each result is independently authorized and freshness-labelled.",
    }))?)
}

fn repo_path_arg(args: &Value) -> Result<PathBuf> {
    let raw = args
        .get("repo_path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing 'repo_path' argument"))?;
    Ok(PathBuf::from(raw))
}

fn records_to_json(records: &[NodeRecord]) -> Value {
    json!(records
        .iter()
        .map(|n| json!({
            "kind": format!("{:?}", n.kind),
            "name": n.name,
            "qualified_name": n.qualified_name,
            "file": n.file_path,
            "start_line": n.start_line,
            "end_line": n.end_line,
        }))
        .collect::<Vec<_>>())
}

/// Per-node provenance/confidence schema for issue #59: distinguishes a
/// `CALLS` edge (tree-sitter's static, name-based pass - ambiguous across
/// files/overloads) from a `CALLS_RESOLVED` edge (issue #10's LSP
/// enrichment, backed by rust-analyzer's semantic symbol resolution) so an
/// MCP caller doesn't have to treat every hop in a `trace_call_path` result
/// as equally certain. See `EdgeKind::CallsResolved` in `graph.rs` and
/// `GraphStore::trace_calls`'s doc comment for how a node is tagged when it
/// could in principle be reached via both kinds.
fn edge_kind_provenance(kind: index::EdgeKind) -> Value {
    match kind {
        index::EdgeKind::CallsResolved => json!({
            "provenance": "lsp",
            "resolution": "semantic-symbol",
            "confidence": "exact",
        }),
        // Calls, and any other non-resolved kind reaching this path -
        // conservative default rather than a panic on a future EdgeKind
        // variant this function hasn't been told about yet.
        _ => json!({
            "provenance": "tree-sitter",
            "resolution": "name-match",
            "confidence": "heuristic",
        }),
    }
}

fn traced_nodes_to_json(traced: &[index::TracedNode]) -> Value {
    json!(traced
        .iter()
        .map(|t| {
            let mut obj = json!({
                "kind": format!("{:?}", t.node.kind),
                "name": t.node.name,
                "qualified_name": t.node.qualified_name,
                "file": t.node.file_path,
                "start_line": t.node.start_line,
                "end_line": t.node.end_line,
            });
            if let Value::Object(ref mut map) = obj {
                if let Value::Object(prov) = edge_kind_provenance(t.edge_kind) {
                    map.extend(prov);
                }
                if t.node.name == index::FILE_SCOPE_NAME {
                    map.insert("synthetic".to_string(), json!("file_scope"));
                }
            }
            obj
        })
        .collect::<Vec<_>>())
}

/// Read-only view of the human-registered source catalog. Deliberately no
/// write/approval surface here: registration is CLI/control-plane only, and
/// a source's presence never makes a fact human-reviewed.
fn list_sources(config: &Config) -> Result<String> {
    Ok(serde_json::to_string_pretty(&list_sources_value(config))?)
}

/// Shared read-only source catalog shape. Both the MCP `list_sources` tool and
/// the control API's `sources.list` (used by the OpenCode panels) go through
/// this one builder so the two surfaces cannot drift apart. Presence in this
/// catalog is provenance metadata only, never fact approval.
pub(crate) fn list_sources_value(config: &Config) -> Value {
    let sources: Vec<Value> = config
        .sources
        .iter()
        .filter(|source| source.enabled)
        .map(|source| {
            json!({
                "id": source.id,
                "kind": source.kind,
                "root_path": source.root_path,
                "resource": source_resource(source),
                "title": source.title,
                "description": source.description,
            })
        })
        .collect();
    json!({
        "sources": sources,
        "note": "Registered with `nexus source add`; provenance metadata only, not fact approval.",
    })
}

fn index_repository(args: Value) -> Result<String> {
    let repo_path = repo_path_arg(&args)?;
    // #10: opt-in only, and only via this explicit argument - the
    // watcher's ordinary auto-reindex-on-file-change loop always calls the
    // plain (non-deep) path regardless of this config, so enabling
    // `[lsp]` never adds latency there.
    let deep = args.get("deep").and_then(|v| v.as_bool()).unwrap_or(false);
    let stats = if deep {
        index::index_project_deep(&repo_path)?
    } else {
        index_project(&repo_path)?
    };
    Ok(serde_json::to_string_pretty(&json!({
        "status": "indexed",
        "files_indexed": stats.files_indexed,
        "config_files_indexed": stats.config_files_indexed,
        "config_files_partial": stats.config_files_partial,
        "config_files_unsupported": stats.config_files_unsupported,
        "config_files_excluded": stats.config_files_excluded,
        "config_files_skipped": stats.config_files_skipped,
        "nodes": stats.nodes,
        "edges": stats.edges,
        "files_by_language": stats.files_by_language,
        "skipped_by_extension": skipped_by_extension_json(&stats.skipped_by_extension),
        "lsp_enrichment": stats.lsp_enrichment,
    }))?)
}

/// Top skipped extensions (issue #141) so an unsupported language is visible
/// at index time instead of silently absent; remainder counted, not listed.
pub(crate) fn skipped_by_extension_json(skipped: &[(String, String, usize)]) -> Value {
    const CAP: usize = 20;
    json!({
        "top": skipped.iter().take(CAP)
            .map(|(ext, reason, n)| json!({ "extension": ext, "reason": reason, "files": n }))
            .collect::<Vec<_>>(),
        "omitted_extensions": skipped.len().saturating_sub(CAP),
        "total_files": skipped.iter().map(|(_, _, n)| n).sum::<usize>(),
    })
}

fn delete_project(args: Value) -> Result<String> {
    let repo_path = repo_path_arg(&args)?;
    index::delete_project(&repo_path)?;
    Ok(serde_json::to_string_pretty(
        &json!({ "status": "deleted" }),
    )?)
}

fn search_graph(args: Value) -> Result<String> {
    let repo_path = repo_path_arg(&args)?;
    let pattern = args
        .get("pattern")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing 'pattern' argument"))?;
    let limit = clamp_limit(args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as u32);

    let store = index::open_store(&repo_path)?;
    let results = store.search_by_name(pattern, limit)?;
    Ok(serde_json::to_string_pretty(&records_to_json(&results))?)
}

fn trace_call_path(args: Value) -> Result<String> {
    let repo_path = repo_path_arg(&args)?;
    let name = args
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing 'name' argument"))?;
    let direction = match args.get("direction").and_then(|v| v.as_str()) {
        Some("inbound") => Direction::Inbound,
        _ => Direction::Outbound,
    };
    let requested_depth = args.get("depth").and_then(|v| v.as_u64()).unwrap_or(3);
    let depth = clamp_depth(requested_depth.min(u32::MAX as u64) as u32);
    let requested_limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(100);
    let limit = clamp_limit(requested_limit.min(u32::MAX as u64) as u32) as usize;

    let store = index::open_store(&repo_path)?;
    let results = store.trace_calls(name, direction, depth)?;
    // Unbounded BFS output on a high-fan-out function can return an
    // arbitrarily large node set - same total/shown truncation pattern as
    // detect_dead_code, so the response stays honest about what's hidden.
    let total = results.len();
    let shown: Vec<_> = results.into_iter().take(limit).collect();
    let coverage = trace_coverage_json(&repo_path, &store, name, &shown);
    Ok(serde_json::to_string_pretty(&json!({
        "total_nodes": total,
        "shown": shown.len(),
        "truncated": total > shown.len(),
        "requested_limit": requested_limit,
        "applied_limit": limit,
        "limit_clamped": requested_limit > limit as u64,
        "requested_depth": requested_depth,
        "applied_depth": depth,
        "depth_clamped": requested_depth > depth as u64,
        "coverage": coverage,
        "nodes": traced_nodes_to_json(&shown)
    }))?)
}

/// Issue #141: per-language call-edge coverage for the languages this trace
/// touched (the queried symbol's own files plus every returned node), so an
/// empty or short result reads as "none found within supported coverage",
/// never "no callers exist".
fn trace_coverage_json(
    repo_path: &std::path::Path,
    store: &index::GraphStore,
    name: &str,
    shown: &[index::TracedNode],
) -> Value {
    let mut files: Vec<String> = store
        .search_by_name(name, 50)
        .map(|nodes| {
            nodes
                .into_iter()
                .filter(|n| n.name == name)
                .map(|n| n.file_path)
                .collect()
        })
        .unwrap_or_default();
    files.extend(shown.iter().map(|t| t.node.file_path.clone()));
    let mut touched: Vec<&'static str> = files
        .iter()
        .filter_map(|f| index::Language::from_path(std::path::Path::new(f)))
        .map(|l| l.name())
        .collect();
    touched.sort_unstable();
    touched.dedup();
    let report = index::coverage_report(repo_path).unwrap_or(Value::Null);
    let languages: Vec<Value> = report["languages"]
        .as_array()
        .map(|all| {
            all.iter()
                .filter(|l| touched.iter().any(|t| l["language"] == *t))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let degraded = languages.iter().any(|l| l["semantic"] != "applied");
    json!({
        "languages": languages,
        "semantic_coverage": if languages.is_empty() { "unknown" } else if degraded { "degraded" } else { "applied" },
        "note": "Results are callers/callees found within supported coverage. `degraded` means at least one touched language uses syntactic, name-matched edges only (no semantic provider applied): fluent/extension calls, overloads and same-name methods can be missed or ambiguous, and raising limit/depth does not recover them. `<file scope>` nodes stand for calls outside any function (top-level statements, module code, initializers).",
    })
}

fn get_file_context(args: Value) -> Result<String> {
    let repo_path = repo_path_arg(&args)?;
    let file = args
        .get("file")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing 'file' argument"))?;
    let start = args
        .get("start_line")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);
    let end = args
        .get("end_line")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);
    let full = args.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
    index::get_file_context(&repo_path, file, start, end, full)
}

/// Takes no arguments deliberately - this reports on the session itself,
/// not on any one project, so there's nothing to scope it by.
/// The fixed per-session schema cost, measured two ways: the ceiling of every
/// tool `tool_definitions()` knows about, and the set this connection actually
/// advertised (`config.tools.preset` or an explicit `tools.enabled` list).
/// Factored out of `get_session_usage` so the relationship between the two can
/// be asserted directly in tests instead of parsing a JSON string.
fn schema_tax_json(config: &Config) -> Value {
    let ceiling_bytes = tool_definitions().to_string().len() as u64;
    let advertised_bytes = enabled_tool_definitions(config).to_string().len() as u64;
    json!({
        "bytes_ceiling": ceiling_bytes,
        "estimated_tokens_ceiling": estimate_tokens(ceiling_bytes),
        "bytes_advertised": advertised_bytes,
        "estimated_tokens_advertised": estimate_tokens(advertised_bytes),
        "note": "Fixed cost of tool names+descriptions+params, paid once per session regardless of tool usage. 'ceiling' is the full unfiltered tool_definitions() catalog; 'advertised' is the schema this session actually received after config.tools.preset/enabled filtering, so advertised <= ceiling. Both are bytes/4 estimates, not provider token counts.",
    })
}

/// Provider-reported tokens/cost from the harness event stream, exposed in
/// the same response as NC's own bytes/4 counters but under a distinct source.
/// The ledger file is only opened when it already exists, so a plain MCP
/// session that never installed the plug has no side effects here.
fn harness_usage_json(session_arg: Option<&str>) -> Value {
    let unavailable = |reason: &str| {
        json!({
            "token_source": "provider-reported",
            "available": false,
            "note": reason,
        })
    };
    let path = Paths::resolve().ledger_db_file();
    if !path.exists() {
        return unavailable("No ledger yet: no harness tokens/cost have been reported. The bytes/4 numbers below are estimates only.");
    }
    let Ok(ledger) = Ledger::open(&path) else {
        return unavailable("Ledger could not be opened; no harness tokens/cost are reported.");
    };
    let session_id = match session_arg
        .map(str::to_string)
        .or_else(|| ledger.latest_session().ok().flatten())
    {
        Some(id) => id,
        None => return unavailable("No harness session has been recorded yet."),
    };
    match ledger.summary(&session_id) {
        Ok(summary) => {
            let mut harness = summary["harness"].clone();
            harness["session_id"] = json!(session_id);
            harness
        }
        Err(_) => unavailable("Ledger summary could not be read."),
    }
}

fn get_session_usage(args: Value, config: &Config) -> Result<String> {
    let map = SESSION_USAGE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let map = map.lock().unwrap();

    let mut by_tool: Vec<Value> = map
        .iter()
        .map(|(name, s)| {
            json!({
                "name": name,
                "call_count": s.call_count,
                "error_count": s.error_count,
                "output_bytes": s.output_bytes,
                "estimated_tokens": estimate_tokens(s.output_bytes),
            })
        })
        .collect();
    // Biggest contributor first - that's the one worth knowing about.
    by_tool.sort_by(|a, b| {
        b["output_bytes"]
            .as_u64()
            .unwrap_or(0)
            .cmp(&a["output_bytes"].as_u64().unwrap_or(0))
    });

    let total_calls: u64 = map.values().map(|s| s.call_count).sum();
    let total_output_bytes: u64 = map.values().map(|s| s.output_bytes).sum();

    let (reads_avoided, bytes_avoided) = reads_avoided_summary(&map);

    // #40 follow-up 1 + flagship P0: the fixed per-session schema cost now
    // reports both the catalog ceiling and the filtered set this connection
    // was actually given (see `schema_tax_json`). The ledger needs the real
    // number a session pays, not just an upper bound.
    let schema_tax = schema_tax_json(config);
    let harness = harness_usage_json(args.get("session_id").and_then(Value::as_str));

    Ok(serde_json::to_string_pretty(&json!({
        "session_started_unix": session_started_unix(),
        "total_calls": total_calls,
        "total_output_bytes": total_output_bytes,
        "total_estimated_tokens": estimate_tokens(total_output_bytes),
        "by_tool": by_tool,
        "schema_tax": schema_tax,
        "harness": harness,
        "sources": {
            "estimate": "total_output_bytes / total_estimated_tokens / schema_tax / reads_avoided are NC's own bytes/4 approximations, never provider token counts",
            "harness": "provider-reported tokens and cost from the harness event stream, kept in a separate object and never summed with the estimates above",
        },
        "reads_avoided": {
            "count": reads_avoided,
            "bytes": bytes_avoided,
            "estimated_tokens": estimate_tokens(bytes_avoided),
            "counted_tools": READS_AVOIDED_TOOLS,
            "note": "Successful calls to tools that plausibly substituted a manual file read/grep, per an explicit, conservative allow-list (see READS_AVOIDED_TOOLS in source) - excludes raw scans (search_code, whose hits still typically need a real read afterward), detect_dead_code (documented high false-positive rate), and admin/meta tools. 'bytes'/'count' are measured facts about what NexusContext returned, not a token or dollar estimate of what reading the files by hand would have cost - treat this as a floor on savings, not a precise counterfactual.",
        },
        "note": "Scoped to this session only (this MCP connection, since it started) - not lifetime totals. Counts only NexusContext's own MCP response bytes, not your system prompt, conversation history, or any other tool's output, and NexusContext doesn't know your model's actual context limit or real tokenizer - estimated_tokens is a bytes/4 approximation, not an exact count.",
    }))?)
}

fn last_indexed_unix(repo_path: &std::path::Path) -> u64 {
    let paths = Paths::resolve();
    let hash = project_hash(repo_path);
    Registry::load(&paths.registry_file())
        .projects
        .into_iter()
        .find(|p| p.hash == hash)
        .map(|p| p.last_indexed_unix)
        .unwrap_or(0)
}

/// #40 follow-up 3: a cheap, in-band staleness signal so an agent can
/// decide reindex-vs-trust without a separate call - reuses the same
/// warm/cold gate the background watcher already computes
/// (`ProjectEntry::is_warm`), rather than inventing a second notion of
/// freshness. Does the real `Paths::resolve()`/`Registry::load` I/O; the
/// actual shaping logic is factored into `index_freshness_json_from` below
/// so it's testable without a real registry file.
///
/// Every caller here runs inside `nexusd mcp` (stdio), which starts no
/// watcher, so the shared helper states that explicitly (issue #122). A
/// "warm" registry entry means recently indexed, never verified-current.
fn index_freshness_json(repo_path: &std::path::Path, now_unix: u64) -> Value {
    let paths = Paths::resolve();
    let hash = project_hash(repo_path);
    let entry = Registry::load(&paths.registry_file())
        .projects
        .into_iter()
        .find(|p| p.hash == hash);
    let warm_window_secs = Config::load(&paths.config_file())
        .map(|c| c.watcher.warm_window_secs)
        .unwrap_or_else(|_| WatcherConfig::default().warm_window_secs);
    index_freshness_json_from(entry.as_ref(), now_unix, warm_window_secs)
}

fn index_freshness_json_from(
    entry: Option<&nexus_core::ProjectEntry>,
    now_unix: u64,
    warm_window_secs: u64,
) -> Value {
    // One shape for every MCP tool: `warm` is only "indexed recently", not
    // "verified against the working tree". The stdio process never owns a
    // watcher, so claiming active syncing here would be false (#122).
    const STDIO_NOTE: &str = "This MCP session does not run the background watcher; warm/cold only reflects the registry's last-indexed time. The graph may be behind the working tree even when warm — reindex after external edits or verify directly.";
    let Some(entry) = entry else {
        return json!({
            "indexed": false,
            "mode": "stdio",
            "watcher_active": false,
            "verified_current": false,
            "note": STDIO_NOTE,
        });
    };
    json!({
        "indexed": true,
        "last_indexed_unix": entry.last_indexed_unix,
        "seconds_since_indexed": now_unix.saturating_sub(entry.last_indexed_unix),
        "warm": entry.is_warm(now_unix, warm_window_secs),
        "mode": "stdio",
        "watcher_active": false,
        "verified_current": false,
        "note": STDIO_NOTE,
    })
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Shared by both branches of `get_architecture`: the flat-summary JSON
/// shape that must stay byte-for-byte unchanged from before #90 when
/// `grouped` is false/omitted.
fn architecture_summary_json(summary: &index::ArchitectureSummary) -> Value {
    json!({
        "total_nodes": summary.total_nodes,
        "total_edges": summary.total_edges,
        "busiest_files": summary.busiest_files.iter()
            .map(|(file, count)| json!({ "file": file, "definitions": count }))
            .collect::<Vec<_>>(),
        "language_breakdown": summary.language_breakdown.iter()
            .map(|(ext, count)| json!({ "extension": ext, "files": count }))
            .collect::<Vec<_>>()
    })
}

/// Adds the issue #141 coverage envelope to an architecture response.
fn with_coverage(mut value: Value, repo_path: &std::path::Path) -> Value {
    if let Value::Object(ref mut map) = value {
        map.insert(
            "coverage".to_string(),
            index::coverage_report(repo_path).unwrap_or(Value::Null),
        );
    }
    value
}

fn get_architecture(args: Value) -> Result<String> {
    let repo_path = repo_path_arg(&args)?;
    let grouped = args
        .get("grouped")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // grouped=false (the default) must stay byte-for-byte identical to this
    // tool's pre-#90 response and cost - separate cache key + code path from
    // the grouped branch below, never touching `directory_groups` at all.
    let cache_key = format!(
        "get_architecture:{}{}",
        project_hash(&repo_path),
        if grouped {
            let depth = clamp_depth(args.get("depth").and_then(|v| v.as_u64()).unwrap_or(1) as u32);
            format!(":grouped:{depth}")
        } else {
            String::new()
        }
    );

    let value = crate::cache::get_or_compute(&cache_key, last_indexed_unix(&repo_path), || {
        if !grouped {
            let summary = index::get_architecture(&repo_path)?;
            return Ok(with_coverage(
                architecture_summary_json(&summary),
                &repo_path,
            ));
        }

        let depth = clamp_depth(args.get("depth").and_then(|v| v.as_u64()).unwrap_or(1) as u32);
        let (summary, groups) = index::get_architecture_grouped(&repo_path, depth as usize)?;
        let mut value = with_coverage(architecture_summary_json(&summary), &repo_path);
        if let Value::Object(ref mut map) = value {
            map.insert(
                "grouped".to_string(),
                json!({
                    "depth": depth,
                    "groups": groups.groups.into_iter().map(|g| json!({
                        "path": g.path,
                        "total_nodes": g.total_nodes,
                        "node_counts": g.node_counts.into_iter()
                            .map(|(kind, count)| json!({ "kind": kind, "count": count }))
                            .collect::<Vec<_>>(),
                    })).collect::<Vec<_>>(),
                    "within_group_edges": groups.within_group_edges,
                    "cross_group_edges": groups.cross_group_edges.into_iter().map(|e| json!({
                        "from": e.from,
                        "to": e.to,
                        "count": e.count,
                    })).collect::<Vec<_>>(),
                }),
            );
        }
        Ok(value)
    })?;

    // Freshness is merged in *after* the cache lookup, not inside the cached
    // closure above - `warm`/`seconds_since_indexed` both move with wall-clock
    // time independent of a reindex, and the cache is keyed (and only
    // invalidated) on `last_indexed_unix`, so baking either into the cached
    // value would freeze them at whatever they were on the first cache miss.
    let mut value = value;
    if let Value::Object(ref mut map) = value {
        map.insert(
            "index_freshness".to_string(),
            index_freshness_json(&repo_path, now_unix()),
        );
    }

    Ok(serde_json::to_string_pretty(&value)?)
}

fn query_planner(args: Value) -> Result<String> {
    let repo_path = repo_path_arg(&args)?;
    let query = args
        .get("query")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing 'query' argument"))?;
    let file = args.get("file").and_then(|v| v.as_str());
    let start = args
        .get("start_line")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);
    let end = args
        .get("end_line")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);

    let plan = index::plan_query(&repo_path, query, file, start, end)?;

    let result = if let Some(text) = plan.file_content {
        json!(text)
    } else {
        records_to_json(&plan.records)
    };

    Ok(serde_json::to_string_pretty(&json!({
        "strategy": plan.strategy,
        "note": plan.note,
        "result": result,
        "index_freshness": index_freshness_json(&repo_path, now_unix()),
    }))?)
}

fn detect_dead_code(args: Value) -> Result<String> {
    let repo_path = repo_path_arg(&args)?;
    let limit =
        clamp_limit(args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50) as u32) as usize;
    let path_prefix = args.get("path_prefix").and_then(|v| v.as_str());
    let dead = index::detect_dead_code(&repo_path, path_prefix)?;
    // Unbounded on a real project this size flagged ~40% of all indexed
    // symbols as "dead" (mostly false positives - see the tool description's
    // name-resolution caveat) and blew past 99K chars in one response,
    // costing more tokens than the caller would have spent just grepping.
    // Truncating with an explicit total keeps the response honest about
    // what's being hidden rather than silently dropping it.
    let total = dead.len();
    let shown: Vec<_> = dead.into_iter().take(limit).collect();
    Ok(serde_json::to_string_pretty(&json!({
        "total_flagged": total,
        "shown": shown.len(),
        "note": "high false-positive rate is expected here - see this tool's description",
        "functions": records_to_json(&shown)
    }))?)
}

fn search_code(args: Value, config: &Config) -> Result<String> {
    let repo_path = repo_path_arg(&args)?;
    let query = args
        .get("query")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing 'query' argument"))?;
    let limit = clamp_limit(args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as u32);
    let offset = clamp_offset(args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0));

    let result = index::search_code_detailed_at(&repo_path, query, limit, offset)?;
    let hits: Vec<Value> = result
        .hits
        .iter()
        .map(|h| {
            let mut hit = json!({ "file": h.file_path, "snippet": h.snippet });
            if let Some(obj) = hit.as_object_mut() {
                let extras: [(&str, Option<Value>); 7] = [
                    ("source_kind", h.source_kind.as_ref().map(|v| json!(v))),
                    ("document", h.document.map(|v| json!(v))),
                    ("key_path", h.key_path.as_ref().map(|v| json!(v))),
                    ("start_line", h.start_line.map(|v| json!(v))),
                    ("end_line", h.end_line.map(|v| json!(v))),
                    ("parse_status", h.parse_status.as_ref().map(|v| json!(v))),
                    ("note", h.note.as_ref().map(|v| json!(v))),
                ];
                for (key, value) in extras {
                    if let Some(value) = value {
                        obj.insert(key.to_string(), value);
                    }
                }
            }
            hit
        })
        .collect();

    let (parsed, partial, unsupported) = result.config_files;
    // All MCP tools share the same stdio-aware freshness envelope (#122).
    let freshness = index_freshness_json(&result.repo_path, now_unix());

    Ok(serde_json::to_string_pretty(&json!({
        "repository": result.repo_path.to_string_lossy(),
        "hits": hits,
        // Additive pagination fields (issue #123): `next_offset` is null
        // when this is the last page, so callers can stop without guessing.
        "has_more": result.has_more,
        "next_offset": result.next_offset,
        "coverage": {
            "config_index_enabled": config.config_index.enabled,
            "metadata_only": config.config_index.metadata_only,
            "files_parsed": parsed,
            "files_partial": partial,
            "files_unsupported": unsupported,
            "files_excluded": null,
            "files_skipped": null,
            "note": "Partial/unsupported files are literal-text fallback only. Excluded/skipped counts are reported by index_repository and reindex; they are not persisted in graph.db.",
        },
        "index_freshness": freshness,
    }))?)
}

fn query_graph(args: Value) -> Result<String> {
    let repo_path = repo_path_arg(&args)?;
    let query = args
        .get("query")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing 'query' argument"))?;
    let limit = clamp_limit(args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as u32);

    let results = nexus_index::run_cypher_query(&repo_path, query, limit)?;
    Ok(serde_json::to_string_pretty(&records_to_json(&results))?)
}

fn vault_context(args: Value, config: &Config) -> Result<String> {
    if !config.vault_index.enabled {
        bail!("vault_context is disabled - set [vault_index] enabled = true and reindex the vault");
    }
    let repo_path = repo_path_arg(&args)?;
    let mode = args
        .get("mode")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing 'mode' argument"))?;
    let note = args.get("note").and_then(|v| v.as_str());
    let depth = clamp_depth(args.get("depth").and_then(|v| v.as_u64()).unwrap_or(2) as u32);
    let limit = clamp_limit(args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50) as u32);

    let result = index::vault_context(&repo_path, mode, note, depth, limit)?;
    Ok(serde_json::to_string_pretty(&result)?)
}

fn detect_changes(args: Value) -> Result<String> {
    let repo_path = repo_path_arg(&args)?;
    let blast_radius = args
        .get("blast_radius")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // blast_radius=false (the default) must stay byte-for-byte identical to
    // the tool's pre-#89 response and cost - this branch calls the same
    // plain `detect_changes` it always has, never touching the BFS below.
    if !blast_radius {
        let affected = index::detect_changes(&repo_path)?;
        return Ok(serde_json::to_string_pretty(&records_to_json(&affected))?);
    }

    let depth = clamp_depth(args.get("depth").and_then(|v| v.as_u64()).unwrap_or(3) as u32);
    let limit =
        clamp_limit(args.get("limit").and_then(|v| v.as_u64()).unwrap_or(100) as u32) as usize;

    let result = index::detect_changes_blast_radius(&repo_path, depth)?;
    let direct_count = result.direct.len();
    let transitive_total = result.transitive.len();
    let transitive_shown: Vec<_> = result.transitive.into_iter().take(limit).collect();
    Ok(serde_json::to_string_pretty(&json!({
        "direct": records_to_json(&result.direct),
        "transitive_total": transitive_total,
        "transitive_shown": transitive_shown.len(),
        "transitive": traced_nodes_to_json(&transitive_shown),
        "summary": {
            "direct_count": direct_count,
            "transitive_count": transitive_total,
            "files_touched": result.files_touched,
        }
    }))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_core::ToolsPreset;

    fn tool_names(defs: &Value) -> std::collections::HashSet<String> {
        defs.as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn list_sources_exposes_provenance_without_approval_claims() {
        let config = Config {
            sources: vec![nexus_core::SourceConfig {
                id: "vault".to_string(),
                root_path: "/tmp/vault".to_string(),
                kind: "obsidian-vault".to_string(),
                resource: None,
                title: None,
                description: None,
                enabled: true,
            }],
            ..Default::default()
        };
        let value: Value = serde_json::from_str(&list_sources(&config).unwrap()).unwrap();
        assert_eq!(value["sources"][0]["id"], "vault");
        assert_eq!(value["sources"][0]["resource"], "obsidian-vault://vault");
        assert_eq!(value["sources"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn search_code_schema_describes_opt_in_config_indexing() {
        let definitions = tool_definitions();
        let schema = definitions
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "search_code")
            .expect("search_code must stay in every preset");
        let description = schema["description"].as_str().unwrap();
        assert!(description.contains("[config_index]"), "{description}");
        assert!(description.contains("YAML/JSON"), "{description}");
        assert!(description.contains("metadata_only"), "{description}");
        assert!(description.contains("literal phrase"), "{description}");
        let properties = schema["inputSchema"]["properties"]
            .as_object()
            .expect("search_code properties");
        assert!(
            properties.contains_key("offset"),
            "continuation must stay on the existing tool: {properties:?}"
        );
        assert!(description.contains("has_more"), "{description}");
    }

    #[test]
    fn estimate_tokens_is_bytes_over_four() {
        assert_eq!(estimate_tokens(4000), 1000);
        assert_eq!(estimate_tokens(3), 0);
    }

    #[test]
    fn session_usage_accumulates_calls_errors_and_bytes_per_tool() {
        // A name no real tool ever uses, so this stays isolated from
        // whatever other tests do to the same process-wide SESSION_USAGE
        // map (it's deliberately a singleton - see its own doc comment).
        record_session_call("__test_only_tool_a__", 100, false);
        record_session_call("__test_only_tool_a__", 300, true);

        let map = SESSION_USAGE.get().unwrap().lock().unwrap();
        let entry = map.get("__test_only_tool_a__").unwrap();
        assert_eq!(entry.call_count, 2);
        assert_eq!(entry.error_count, 1);
        assert_eq!(entry.output_bytes, 400);
    }

    #[test]
    fn get_session_usage_reports_a_recorded_call_with_its_token_estimate() {
        record_session_call("__test_only_tool_b__", 40, false);

        let output = get_session_usage(Value::Null, &Config::default()).unwrap();
        let parsed: Value = serde_json::from_str(&output).unwrap();
        let by_tool = parsed["by_tool"].as_array().unwrap();
        let entry = by_tool
            .iter()
            .find(|t| t["name"] == "__test_only_tool_b__")
            .expect("just-recorded tool missing from get_session_usage output");
        assert_eq!(entry["output_bytes"], 40);
        assert_eq!(entry["estimated_tokens"], 10);
    }

    #[test]
    fn reads_avoided_summary_counts_only_qualifying_tools_and_only_successful_calls() {
        let mut map = std::collections::HashMap::new();
        // Qualifies: 3 calls, 1 error - only the 2 successful ones count.
        map.insert(
            "trace_call_path".to_string(),
            SessionToolStats {
                call_count: 3,
                error_count: 1,
                output_bytes: 900,
            },
        );
        // Doesn't qualify (a raw scan, per READS_AVOIDED_TOOLS's doc
        // comment) - must not contribute even though it has real calls.
        map.insert(
            "search_code".to_string(),
            SessionToolStats {
                call_count: 5,
                error_count: 0,
                output_bytes: 5000,
            },
        );

        let (count, bytes) = reads_avoided_summary(&map);
        assert_eq!(count, 2);
        assert_eq!(bytes, 900);
    }

    #[test]
    fn get_session_usage_reports_a_nonzero_schema_tax() {
        // Not asserting an exact byte count - that would just re-encode
        // tool_definitions()'s current size and break on every schema edit.
        // The property that matters is that both numbers are measured and
        // reported, not left implied, and that the advertised one is the
        // smaller, honest cost of the tools actually sent this session.
        let output = get_session_usage(Value::Null, &Config::default()).unwrap();
        let parsed: Value = serde_json::from_str(&output).unwrap();
        assert!(parsed["schema_tax"]["bytes_ceiling"].as_u64().unwrap() > 0);
        assert!(parsed["schema_tax"]["bytes_advertised"].as_u64().unwrap() > 0);
        assert!(parsed["reads_avoided"]["counted_tools"].is_array());
    }

    #[test]
    fn schema_tax_advertised_is_never_more_than_the_ceiling() {
        let ceiling = schema_tax_json(&Config::default());
        let ceiling_bytes = ceiling["bytes_ceiling"].as_u64().unwrap();
        assert_eq!(ceiling_bytes, tool_definitions().to_string().len() as u64);

        for preset in [
            ToolsPreset::Minimal,
            ToolsPreset::Standard,
            ToolsPreset::Full,
        ] {
            let config = Config {
                tools: nexus_core::ToolsConfig {
                    preset,
                    ..Default::default()
                },
                ..Default::default()
            };
            let tax = schema_tax_json(&config);
            let advertised = tax["bytes_advertised"].as_u64().unwrap();
            assert!(advertised > 0, "preset {preset:?} advertises no schema");
            assert!(
                advertised <= ceiling_bytes,
                "preset {preset:?} advertised schema exceeds the catalog ceiling"
            );
            assert_eq!(
                tax["estimated_tokens_advertised"].as_u64().unwrap(),
                estimate_tokens(advertised)
            );
            assert_eq!(tax["bytes_ceiling"], ceiling_bytes);
        }

        // An explicit `enabled` list overrides the preset for tools/list, so
        // the advertised tax must follow the same resolution.
        let config = Config {
            tools: nexus_core::ToolsConfig {
                preset: ToolsPreset::Full,
                enabled: Some(vec!["search_code".to_string()]),
            },
            ..Default::default()
        };
        let tax = schema_tax_json(&config);
        let advertised = tax["bytes_advertised"].as_u64().unwrap();
        let one_tool = serde_json::to_string(
            &enabled_tool_definitions(&config)
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == "search_code")
                .unwrap(),
        )
        .unwrap()
        .len() as u64;
        assert_eq!(advertised, one_tool + 2, "array brackets around one tool");
        assert!(advertised < ceiling_bytes);
    }

    #[test]
    fn index_freshness_reports_unindexed_when_no_registry_entry() {
        let value = index_freshness_json_from(None, 1000, 3600);
        assert_eq!(value["indexed"], false);
    }

    #[test]
    fn index_freshness_reports_warm_within_the_window_and_cold_beyond_it() {
        let entry = nexus_core::ProjectEntry {
            root_path: "/tmp/whatever".to_string(),
            hash: "deadbeef".to_string(),
            last_indexed_unix: 1000,
            nodes: 0,
            edges: 0,
            last_queried_unix: 1000,
            auto_reindex_count: 0,
            auto_reindex_fail_count: 0,
            auto_reindex_total_ms: 0,
            last_auto_reindex_ms: 0,
            last_auto_reindex_unix: 0,
            source_id: None,
            source_kind: None,
            source_resource: None,
        };

        let warm = index_freshness_json_from(Some(&entry), 1000 + 3600, 3600);
        assert_eq!(warm["warm"], true);
        assert_eq!(warm["seconds_since_indexed"], 3600);

        let cold = index_freshness_json_from(Some(&entry), 1000 + 3601, 3600);
        assert_eq!(cold["warm"], false);
    }

    #[test]
    fn stdio_freshness_never_claims_an_active_watcher() {
        let entry = nexus_core::ProjectEntry {
            root_path: "/tmp/whatever".to_string(),
            hash: "deadbeef".to_string(),
            last_indexed_unix: 1000,
            nodes: 0,
            edges: 0,
            last_queried_unix: 1000,
            auto_reindex_count: 0,
            auto_reindex_fail_count: 0,
            auto_reindex_total_ms: 0,
            last_auto_reindex_ms: 0,
            last_auto_reindex_unix: 0,
            source_id: None,
            source_kind: None,
            source_resource: None,
        };
        for value in [
            index_freshness_json_from(None, 1000, 3600),
            index_freshness_json_from(Some(&entry), 1000, 3600),
            index_freshness_json_from(Some(&entry), 100_000, 3600),
        ] {
            assert_eq!(value["mode"], "stdio");
            assert_eq!(value["watcher_active"], false);
            let note = value["note"].as_str().expect("freshness note");
            assert!(
                !note.contains("actively keeping"),
                "stale watcher claim in note: {note}"
            );
            assert!(note.contains("may be behind"));
        }
    }

    #[test]
    fn clamp_limit_passes_through_requests_at_or_below_the_max() {
        assert_eq!(clamp_limit(1), 1);
        assert_eq!(clamp_limit(SERVER_MAX_LIMIT), SERVER_MAX_LIMIT);
    }

    #[test]
    fn clamp_limit_caps_requests_above_the_max() {
        assert_eq!(clamp_limit(SERVER_MAX_LIMIT + 1), SERVER_MAX_LIMIT);
        assert_eq!(clamp_limit(100_000), SERVER_MAX_LIMIT);
    }

    #[test]
    fn clamp_offset_passes_through_normal_pages_and_caps_extreme_ones() {
        assert_eq!(clamp_offset(0), 0);
        assert_eq!(clamp_offset(37), 37);
        assert_eq!(clamp_offset(SERVER_MAX_OFFSET as u64), SERVER_MAX_OFFSET);
        assert_eq!(clamp_offset(u64::MAX), SERVER_MAX_OFFSET);
    }

    #[test]
    fn clamp_depth_passes_through_requests_at_or_below_the_max() {
        assert_eq!(clamp_depth(1), 1);
        assert_eq!(clamp_depth(SERVER_MAX_DEPTH), SERVER_MAX_DEPTH);
    }

    #[test]
    fn clamp_depth_caps_requests_above_the_max() {
        assert_eq!(clamp_depth(SERVER_MAX_DEPTH + 1), SERVER_MAX_DEPTH);
        assert_eq!(clamp_depth(100_000), SERVER_MAX_DEPTH);
    }

    /// Regression tests for issue #59: `trace_call_path`'s JSON response
    /// must distinguish a name-based (`CALLS`) hop from an LSP-verified
    /// (`CALLS_RESOLVED`) one. These exercise `edge_kind_provenance` and
    /// `traced_nodes_to_json` directly against hand-built `TracedNode`s
    /// rather than through a real indexed project + LSP server - the same
    /// "don't require a real backend for a response-shape test" approach
    /// `enrich.rs`'s own tests use for anything that isn't specifically
    /// testing real rust-analyzer output (those are `#[ignore]`d and gated
    /// on `NEXUS_TEST_RUST_ANALYZER`/PATH detection).
    fn traced_function(name: &str, edge_kind: index::EdgeKind) -> index::TracedNode {
        index::TracedNode {
            node: NodeRecord {
                id: 1,
                kind: index::NodeKind::Function,
                name: name.to_string(),
                qualified_name: format!("a.rs::{name}#1"),
                file_path: "a.rs".to_string(),
                start_line: 1,
                end_line: 2,
            },
            edge_kind,
        }
    }

    #[test]
    fn a_heuristic_calls_edge_reports_tree_sitter_name_match_confidence() {
        let provenance = edge_kind_provenance(index::EdgeKind::Calls);
        assert_eq!(provenance["provenance"], "tree-sitter");
        assert_eq!(provenance["resolution"], "name-match");
        assert_eq!(provenance["confidence"], "heuristic");
    }

    #[test]
    fn an_lsp_resolved_edge_reports_exact_semantic_confidence() {
        let provenance = edge_kind_provenance(index::EdgeKind::CallsResolved);
        assert_eq!(provenance["provenance"], "lsp");
        assert_eq!(provenance["resolution"], "semantic-symbol");
        assert_eq!(provenance["confidence"], "exact");
    }

    #[test]
    fn traced_nodes_to_json_carries_per_node_provenance_through_to_the_response() {
        let traced = vec![
            traced_function("heuristic_callee", index::EdgeKind::Calls),
            traced_function("resolved_callee", index::EdgeKind::CallsResolved),
        ];
        let json = traced_nodes_to_json(&traced);
        let arr = json.as_array().unwrap();
        assert_eq!(arr.len(), 2);

        assert_eq!(arr[0]["name"], "heuristic_callee");
        assert_eq!(arr[0]["confidence"], "heuristic");
        assert_eq!(arr[0]["provenance"], "tree-sitter");

        assert_eq!(arr[1]["name"], "resolved_callee");
        assert_eq!(arr[1]["confidence"], "exact");
        assert_eq!(arr[1]["provenance"], "lsp");
    }

    #[test]
    fn full_preset_matches_all_tool_definitions() {
        let config = Config {
            tools: nexus_core::ToolsConfig {
                preset: ToolsPreset::Full,
                enabled: None,
            },
            ..Default::default()
        };
        let filtered = tool_names(&enabled_tool_definitions(&config));
        let all = tool_names(&tool_definitions());
        assert_eq!(filtered, all);
        assert_eq!(all.len(), ALL_TOOL_NAMES.len());
    }

    #[test]
    fn minimal_and_standard_presets_are_subsets_of_full() {
        let all: std::collections::HashSet<_> = ALL_TOOL_NAMES.iter().copied().collect();
        let minimal: std::collections::HashSet<_> = MINIMAL_TOOLS.iter().copied().collect();
        let standard: std::collections::HashSet<_> = MINIMAL_TOOLS
            .iter()
            .chain(STANDARD_EXTRA_TOOLS)
            .copied()
            .collect();
        assert!(minimal.is_subset(&standard));
        assert!(standard.is_subset(&all));
    }

    #[test]
    fn minimal_standard_extra_and_full_extra_partition_all_tool_names_exactly() {
        let reconstructed: std::collections::HashSet<_> = MINIMAL_TOOLS
            .iter()
            .chain(STANDARD_EXTRA_TOOLS)
            .chain(FULL_EXTRA_TOOLS)
            .copied()
            .collect();
        let all: std::collections::HashSet<_> = ALL_TOOL_NAMES.iter().copied().collect();
        assert_eq!(
            reconstructed, all,
            "a tool was added to tool_definitions() without being added to a preset, or vice versa"
        );
    }

    #[test]
    fn default_config_resolves_to_standard_thirteen_tools() {
        let config = Config::default();
        let filtered = tool_names(&enabled_tool_definitions(&config));
        assert_eq!(filtered.len(), 13);
        assert!(filtered.contains("list_sources"));
        assert!(filtered.contains("search_code"));
        assert!(filtered.contains("get_session_usage"));
        assert!(filtered.contains("recall"));
        // The only procedural tool in the default preset: pure consumption of
        // already-promoted skills, no curation side effects.
        assert!(filtered.contains("list_skills"));
        assert!(!filtered.contains("delete_project"));
        assert!(!filtered.contains("record_observation"));
    }

    #[test]
    fn minimal_preset_resolves_to_exactly_five_tools() {
        let config = Config {
            tools: nexus_core::ToolsConfig {
                preset: ToolsPreset::Minimal,
                enabled: None,
            },
            ..Default::default()
        };
        let filtered = tool_names(&enabled_tool_definitions(&config));
        assert_eq!(filtered.len(), 5);
        assert_eq!(
            filtered,
            MINIMAL_TOOLS
                .iter()
                .map(|s| s.to_string())
                .collect::<std::collections::HashSet<_>>()
        );
    }

    #[test]
    fn explicit_enabled_list_overrides_preset() {
        let config = Config {
            tools: nexus_core::ToolsConfig {
                preset: ToolsPreset::Standard,
                enabled: Some(vec![
                    "delete_project".to_string(),
                    "query_graph".to_string(),
                ]),
            },
            ..Default::default()
        };
        let filtered = tool_names(&enabled_tool_definitions(&config));
        assert_eq!(filtered.len(), 2);
        assert!(filtered.contains("delete_project"));
        assert!(filtered.contains("query_graph"));
        assert!(!filtered.contains("search_code"));
    }

    #[test]
    fn unknown_name_in_enabled_list_is_silently_dropped() {
        let config = Config {
            tools: nexus_core::ToolsConfig {
                preset: ToolsPreset::Standard,
                enabled: Some(vec![
                    "search_code".to_string(),
                    "not_a_real_tool".to_string(),
                ]),
            },
            ..Default::default()
        };
        let filtered = tool_names(&enabled_tool_definitions(&config));
        assert_eq!(filtered.len(), 1);
        assert!(filtered.contains("search_code"));
    }

    /// Guards against exactly the drift that cost two review rounds this
    /// week: `get_session_usage` shipped in PR #19 without any doc update
    /// (caught in PR #21), and the landing page was then missed by that very
    /// fix and had to be caught in a follow-up commit to #21. See issue #24.
    ///
    /// Deliberately scoped to "live reference" docs only - `README.md` (and
    /// `change_proposal.md`) are phase-by-phase historical logs by design
    /// and legitimately contain frozen old counts (Phase 21's "13 total"
    /// stays 13 forever, recording what was true at that phase; Phase 29's
    /// "9 → 10" likewise). A generic check there would false-positive on
    /// intentional history rather than catch real drift - that's reviewed
    /// by a human PR reviewer instead (as it already was, for #21).
    #[test]
    fn doc_prose_tool_counts_match_the_real_tool_set() {
        let total = ALL_TOOL_NAMES.len();
        let minimal = MINIMAL_TOOLS.len();
        let standard = minimal + STANDARD_EXTRA_TOOLS.len();
        assert_eq!(total, standard + FULL_EXTRA_TOOLS.len());

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |rel: &str| -> String {
            std::fs::read_to_string(root.join(rel))
                .unwrap_or_else(|e| panic!("failed to read {rel} for doc-drift check: {e}"))
        };

        let mcp_tools = read("docs/NexusContext-Wiki/MCP-Tools.md");
        assert!(
            mcp_tools.contains(&format!("{total} tools total")),
            "MCP-Tools.md's tool-count intro is stale - expected \"{total} tools total\""
        );
        assert!(
            mcp_tools.contains(&format!("all {total} are advertised")),
            "MCP-Tools.md's preset-rationale heading is stale - expected \"all {total} are advertised\""
        );

        let configuration = read("docs/NexusContext-Wiki/Configuration.md");
        assert!(
            configuration.contains(&format!(
                "\"minimal\" ({minimal}) | \"standard\" (default, {standard}) | \"full\" ({total})"
            )),
            "Configuration.md's preset comment line is stale"
        );
        assert!(
            configuration.contains(&format!("which of the {total} MCP tools")),
            "Configuration.md's [tools] field description is stale"
        );

        let home = read("docs/NexusContext-Wiki/Home.md");
        assert!(
            home.contains(&format!("the {total} tools an agent can call")),
            "Home.md's tool count is stale"
        );

        let install = read("INSTALL.md");
        assert!(
            install.contains(&format!(
                "only {standard} of these {total} are actually advertised"
            )),
            "INSTALL.md's tool count is stale"
        );
        assert!(
            install.contains(&format!(
                "\"minimal\" ({minimal} core read tools) | \"standard\" (default, {standard}) | \"full\" (all {total})"
            )),
            "INSTALL.md's preset comment line is stale"
        );

        let landing_page = read("docs/index.html");
        assert!(
            landing_page.contains(&format!("\"n\">{total}</div><div class=\"l\">MCP tools")),
            "docs/index.html's hero stat is stale"
        );
        assert!(
            landing_page.contains(&format!("stdio server with {total} tools")),
            "docs/index.html's subhead paragraph is stale"
        );
        assert!(
            landing_page.contains(&format!("{total} MCP tools, grouped by what they answer")),
            "docs/index.html's capabilities heading is stale"
        );
    }

    static FANOUT_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct FanoutEnv {
        prev_config: Option<std::ffi::OsString>,
        prev_cache: Option<std::ffi::OsString>,
        dir: std::path::PathBuf,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl FanoutEnv {
        fn set(label: &str) -> Self {
            let guard = FANOUT_ENV_LOCK
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            let prev_config = std::env::var_os("NEXUS_CONFIG_DIR");
            let prev_cache = std::env::var_os("NEXUS_CACHE_DIR");
            let dir = std::env::temp_dir().join(format!(
                "nexus_d_fanout_test_{label}_{}",
                std::process::id()
            ));
            std::fs::create_dir_all(dir.join("config")).unwrap();
            std::fs::create_dir_all(dir.join("data")).unwrap();
            std::env::set_var("NEXUS_CONFIG_DIR", dir.join("config"));
            std::env::set_var("NEXUS_CACHE_DIR", dir.join("data"));
            Self {
                prev_config,
                prev_cache,
                dir,
                _guard: guard,
            }
        }
    }

    impl Drop for FanoutEnv {
        fn drop(&mut self) {
            match &self.prev_config {
                Some(value) => std::env::set_var("NEXUS_CONFIG_DIR", value),
                None => std::env::remove_var("NEXUS_CONFIG_DIR"),
            }
            match &self.prev_cache {
                Some(value) => std::env::set_var("NEXUS_CACHE_DIR", value),
                None => std::env::remove_var("NEXUS_CACHE_DIR"),
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn fanout_config(env: &FanoutEnv, enabled: bool) -> Config {
        let roots: Vec<(String, String)> = [("a", "Alpha"), ("b", "Beta")]
            .into_iter()
            .map(|(id, heading)| {
                let root = env.dir.join(id);
                std::fs::create_dir_all(&root).unwrap();
                std::fs::write(root.join("Note.md"), format!("# {heading}\n")).unwrap();
                index::index_project(&root).unwrap();
                (id.to_string(), root.to_string_lossy().to_string())
            })
            .collect();
        Config {
            sources: roots
                .into_iter()
                .map(|(id, root_path)| SourceConfig {
                    id,
                    root_path,
                    kind: "markdown".to_string(),
                    resource: None,
                    title: None,
                    description: None,
                    enabled,
                })
                .collect(),
            vault_index: nexus_core::VaultIndexConfig { enabled: true },
            ..Default::default()
        }
    }

    #[test]
    fn source_resolver_accepts_ids_and_resource_uris_and_rejects_bad_selectors() {
        let _env = FanoutEnv::set("resolver");
        let config = fanout_config(&_env, true);

        let by_id = resolve_query_roots(&json!({ "sources": ["a"] }), &config).unwrap();
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].source.id, "a");
        assert_eq!(by_id[0].selected_by, "id");

        let by_uri = resolve_query_roots(&json!({ "sources": ["markdown://b"] }), &config).unwrap();
        assert_eq!(by_uri[0].source.id, "b");
        assert_eq!(by_uri[0].selected_by, "resource");

        let deduped =
            resolve_query_roots(&json!({ "sources": ["a", "markdown://a"] }), &config).unwrap();
        assert_eq!(deduped.len(), 1);

        for bad in [
            json!({ "sources": [] }),
            json!({ "sources": ["*"] }),
            json!({ "sources": ["missing"] }),
            json!({ "sources": ["a"], "repo_path": "/tmp/a" }),
        ] {
            assert!(resolve_query_roots(&bad, &config).is_err(), "{bad}");
        }

        let disabled = fanout_config(&_env, false);
        assert!(resolve_query_roots(&json!({ "sources": ["a"] }), &disabled).is_err());
    }

    #[test]
    fn fanout_envelope_keeps_per_source_provenance_and_freshness() {
        let _env = FanoutEnv::set("envelope");
        let config = fanout_config(&_env, true);

        let text = fanout_call(
            "search_graph",
            &json!({ "sources": ["a", "markdown://b"], "pattern": "Note" }),
            &config,
        )
        .unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["source_count"], 2);
        assert_eq!(value["sources"].as_array().unwrap().len(), 2);
        assert_eq!(value["sources"][0]["id"], "a");
        assert_eq!(value["sources"][0]["resource"], "markdown://a");
        assert_eq!(value["sources"][1]["id"], "b");
        assert_eq!(value["sources"][0]["index_freshness"]["mode"], "stdio");
        assert!(value["note"]
            .as_str()
            .unwrap()
            .contains("no implicit federation"));
        assert!(value["sources"][0]["data"].is_array());
    }

    #[test]
    fn fanout_rejects_unsupported_tools_and_mixed_selectors() {
        let _env = FanoutEnv::set("reject");
        let config = fanout_config(&_env, true);
        assert!(fanout_call("delete_project", &json!({ "sources": ["a"] }), &config).is_err());
        assert!(fanout_call(
            "search_code",
            &json!({ "sources": ["a"], "repo_path": "/tmp/a", "query": "x" }),
            &config
        )
        .is_err());
    }

    #[test]
    fn vault_context_fails_closed_unless_vault_index_is_enabled() {
        let config = Config::default();
        // No repo_path: dispatch's best-effort touch must not write to the
        // registry (or race a fanout test's registry save) just to prove the
        // gate fires before any path is consulted.
        let response = call(
            json!({
                "name": "vault_context",
                "arguments": { "mode": "tags" }
            }),
            &config,
        )
        .unwrap();
        assert_eq!(response["isError"], true);
        assert!(response["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("[vault_index] enabled = true"));
    }

    #[test]
    fn fanout_tools_advertise_the_sources_argument() {
        let definitions = tool_definitions();
        let tools = definitions.as_array().unwrap();
        for name in FANOUT_TOOLS {
            let schema = tools
                .iter()
                .find(|tool| tool["name"] == *name)
                .unwrap_or_else(|| panic!("missing tool definition {name}"));
            assert!(schema["inputSchema"]["properties"]["sources"].is_object());
            assert!(schema["inputSchema"]["anyOf"].is_array());
        }
    }
}
