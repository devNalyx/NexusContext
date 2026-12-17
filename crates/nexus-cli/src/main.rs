mod control;
mod install;
mod memory;
mod session_end;
mod source;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use nexus_core::Paths;
use nexus_index::{
    self as index, delete_project, export_obsidian, export_project, graph_db_path, import_project,
    index_project, Direction, NodeRecord,
};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "nexus",
    about = "NexusContext CLI - manual indexing and queries",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show resolved config/data paths and current config.
    Status,
    /// Build (or rebuild) the knowledge graph for a directory.
    Reindex {
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Also run LSP-resolved-symbol enrichment, if `[lsp] enabled =
        /// true` in config.toml - see README.md. Slower; off by default.
        #[arg(long)]
        deep: bool,
    },
    /// Structural name search over the knowledge graph.
    SearchGraph {
        pattern: String,
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Trace callers/callees of a function via the CALLS graph.
    Trace {
        name: String,
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long, value_enum, default_value_t = DirectionArg::Outbound)]
        direction: DirectionArg,
        #[arg(long, default_value_t = 3)]
        depth: u32,
    },
    /// Summarize a project: node/edge counts and busiest files by definition count.
    Architecture {
        #[arg(long, default_value = ".")]
        project: PathBuf,
    },
    /// Map uncommitted git changes to affected graph symbols.
    DetectChanges {
        #[arg(long, default_value = ".")]
        project: PathBuf,
    },
    /// Functions with no inbound CALLS edge (name-based resolution caveats apply - see README).
    DeadCode {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        /// Restrict results to a subdirectory (or exact file) of the repo,
        /// e.g. "pkg/events" - excludes vendored/generated directories from
        /// the candidate set on monorepos.
        #[arg(long)]
        path_prefix: Option<String>,
    },
    /// Pick the cheapest retrieval strategy for a query (file read, graph search, or keyword fallback).
    QueryPlanner {
        query: String,
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long)]
        file: Option<String>,
        #[arg(long)]
        start_line: Option<usize>,
        #[arg(long)]
        end_line: Option<usize>,
    },
    /// Export the local index for teammates (zstd) or for browsing in Obsidian (markdown vault).
    Export {
        #[arg(default_value = ".")]
        path: PathBuf,
        #[arg(long, value_enum, default_value_t = ExportFormat::Zstd)]
        format: ExportFormat,
    },
    /// Load a teammate's exported index instead of reindexing from scratch.
    Import {
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Remove a project's indexed data (does not touch the source directory).
    Delete {
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Curated facts, trust review, OKF bundles and the absorbed skill tools.
    Memory {
        #[command(subcommand)]
        action: memory::Command,
    },
    /// Register, list or remove external knowledge sources (human-side only).
    Source {
        #[command(subcommand)]
        action: source::Command,
    },
    /// Internal: read a Claude Code SessionEnd hook payload from stdin and
    /// stage explicitly signposted observations into procedural memory.
    #[command(hide = true)]
    SessionEnd,
    /// Wire `nexusd mcp` into an agent. Default is a dry run; pass --yes to write.
    Install {
        /// Agent to wire up: `opencode` (plugin + MCP + config) or `claude`.
        target: Option<String>,
        /// Actually write files. Without this flag nothing on disk changes.
        #[arg(long)]
        yes: bool,
        /// Remove a previous `nexus install opencode` from its manifest.
        #[arg(long)]
        uninstall: bool,
        /// Install into ~/.config/opencode instead of the current project.
        #[arg(long)]
        global: bool,
    },
    /// Grep-like full-text search over indexed file content (not symbol names).
    SearchCode {
        query: String,
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Minimal ad-hoc graph query: MATCH (a:Kind)-[:EDGE]->(b:Kind) [WHERE a.name = 'x'] RETURN a|b
    QueryGraph {
        query: String,
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum DirectionArg {
    Inbound,
    Outbound,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ExportFormat {
    Zstd,
    Obsidian,
}

impl From<DirectionArg> for Direction {
    fn from(d: DirectionArg) -> Self {
        match d {
            DirectionArg::Inbound => Direction::Inbound,
            DirectionArg::Outbound => Direction::Outbound,
        }
    }
}

fn print_records(records: &[NodeRecord]) {
    if records.is_empty() {
        println!("(no results)");
    }
    for node in records {
        println!(
            "{:<9} {:<30} {}:{}-{}",
            format!("{:?}", node.kind),
            node.name,
            node.file_path,
            node.start_line,
            node.end_line
        );
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let paths = Paths::resolve();

    match cli.command {
        Command::Status => {
            let daemon = control::query(&paths.control_socket());
            for line in control::status_lines(
                env!("CARGO_PKG_VERSION"),
                &paths.config_file(),
                &paths.data_dir,
                &daemon,
            ) {
                println!("{line}");
            }
        }
        Command::Reindex { path, deep } => {
            let stats = if deep {
                index::index_project_deep(&path)?
            } else {
                index_project(&path)?
            };
            println!("indexed {} files", stats.files_indexed);
            println!(
                "config: {} indexed, {} partial, {} unsupported, {} excluded, {} skipped",
                stats.config_files_indexed,
                stats.config_files_partial,
                stats.config_files_unsupported,
                stats.config_files_excluded,
                stats.config_files_skipped
            );
            println!("nodes: {}, edges: {}", stats.nodes, stats.edges);
            if !stats.files_by_language.is_empty() {
                let langs: Vec<String> = stats
                    .files_by_language
                    .iter()
                    .map(|(l, n)| format!("{l}={n}"))
                    .collect();
                println!("languages: {}", langs.join(" "));
            }
            if !stats.skipped_by_extension.is_empty() {
                let top: Vec<String> = stats
                    .skipped_by_extension
                    .iter()
                    .take(10)
                    .map(|(ext, reason, n)| format!(".{ext}={n} ({reason})"))
                    .collect();
                let total: usize = stats.skipped_by_extension.iter().map(|s| s.2).sum();
                println!("skipped (not indexed): {total} files - {}", top.join(", "));
            }
            if let Some(report) = &stats.lsp_enrichment {
                println!(
                    "lsp enrichment: ran={} functions_queried={} resolved_edges_added={} duration_ms={}{}",
                    report.ran,
                    report.functions_queried,
                    report.resolved_edges_added,
                    report.duration_ms,
                    report
                        .note
                        .as_ref()
                        .map(|n| format!(" note={n:?}"))
                        .unwrap_or_default()
                );
            }
            println!("graph stored at {}", graph_db_path(&path).display());
        }
        Command::SearchGraph {
            pattern,
            project,
            limit,
        } => {
            index::touch_and_catchup(&project);
            let store = index::open_store(&project)?;
            let results = store.search_by_name(&pattern, limit)?;
            print_records(&results);
        }
        Command::Trace {
            name,
            project,
            direction,
            depth,
        } => {
            index::touch_and_catchup(&project);
            let store = index::open_store(&project)?;
            let results = store.trace_calls(&name, direction.into(), depth)?;
            if results.is_empty() {
                println!(
                    "no {direction:?} calls found for '{name}' within depth {depth} and \
                     supported coverage (resolution is name-based - an ambiguous same-named function across \
                     files won't resolve cross-file; see README)"
                );
            }
            // Issue #59: tag each row with the provenance of the edge that
            // reached it, so the CLI (not just the MCP JSON response) makes
            // heuristic vs. LSP-verified calls visible.
            for traced in &results {
                let (provenance, confidence) = match traced.edge_kind {
                    nexus_index::EdgeKind::CallsResolved => ("lsp", "exact"),
                    _ => ("tree-sitter", "heuristic"),
                };
                // Issue #140: calls outside any function (top-level
                // statements, module code) are owned by a synthetic node.
                let confidence = if traced.node.name == index::FILE_SCOPE_NAME {
                    format!("{confidence}, file-scope")
                } else {
                    confidence.to_string()
                };
                println!(
                    "{:<9} {:<30} {}:{}-{}  [{provenance}, {confidence}]",
                    format!("{:?}", traced.node.kind),
                    traced.node.name,
                    traced.node.file_path,
                    traced.node.start_line,
                    traced.node.end_line
                );
            }
        }
        Command::Architecture { project } => {
            index::touch_and_catchup(&project);
            let summary = index::get_architecture(&project)?;
            println!("total nodes: {}", summary.total_nodes);
            println!("total edges: {}", summary.total_edges);
            println!("busiest files:");
            for (file, count) in summary.busiest_files {
                println!("  {count:>4}  {file}");
            }
            println!("language breakdown:");
            for (ext, count) in summary.language_breakdown {
                println!("  {count:>4}  .{ext}");
            }
        }
        Command::DetectChanges { project } => {
            index::touch_and_catchup(&project);
            let affected = index::detect_changes(&project)?;
            print_records(&affected);
        }
        Command::DeadCode {
            project,
            path_prefix,
        } => {
            index::touch_and_catchup(&project);
            let dead = index::detect_dead_code(&project, path_prefix.as_deref())?;
            print_records(&dead);
        }
        Command::QueryPlanner {
            query,
            project,
            file,
            start_line,
            end_line,
        } => {
            index::touch_and_catchup(&project);
            let plan = index::plan_query(&project, &query, file.as_deref(), start_line, end_line)?;
            println!("strategy: {}", plan.strategy);
            if let Some(note) = plan.note {
                println!("note: {note}");
            }
            if let Some(content) = plan.file_content {
                println!("{content}");
            } else {
                print_records(&plan.records);
            }
        }
        Command::Export { path, format } => match format {
            ExportFormat::Zstd => {
                let artifact = export_project(&path)?;
                println!("exported index to {}", artifact.display());
            }
            ExportFormat::Obsidian => {
                let vault = export_obsidian(&path)?;
                println!("exported Obsidian vault to {}", vault.display());
            }
        },
        Command::Import { path } => {
            let stats = import_project(&path)?;
            println!(
                "imported index: nodes: {}, edges: {}",
                stats.nodes, stats.edges
            );
        }
        Command::Delete { path } => {
            delete_project(&path)?;
            println!("deleted index for {}", path.display());
        }
        Command::Memory { action } => memory::run(action)?,
        Command::Source { action } => source::run(action)?,
        Command::SessionEnd => session_end::run()?,
        Command::Install {
            target,
            yes,
            uninstall,
            global,
        } => {
            if uninstall {
                if target.as_deref() != Some("opencode") {
                    anyhow::bail!("--uninstall currently supports only 'opencode'");
                }
                if global {
                    install::uninstall_opencode_global(yes)?;
                } else {
                    install::uninstall_opencode(yes)?;
                }
            } else {
                install::run(target.as_deref(), yes, global)?;
            }
        }
        Command::SearchCode {
            query,
            project,
            limit,
        } => {
            index::touch_and_catchup(&project);
            let hits = index::search_code(&project, &query, limit)?;
            if hits.is_empty() {
                println!("no matches for '{query}'");
            }
            for hit in hits {
                if let Some(key_path) = &hit.key_path {
                    println!(
                        "{} (doc {}, key {}, lines {:?}-{:?}, status {})\n  {}\n",
                        hit.file_path,
                        hit.document.unwrap_or(0),
                        key_path,
                        hit.start_line,
                        hit.end_line,
                        hit.parse_status.as_deref().unwrap_or("unknown"),
                        hit.snippet
                    );
                } else {
                    println!("{}\n  {}\n", hit.file_path, hit.snippet);
                }
            }
        }
        Command::QueryGraph {
            query,
            project,
            limit,
        } => {
            index::touch_and_catchup(&project);
            let results = index::run_cypher_query(&project, &query, limit)?;
            print_records(&results);
        }
    }

    Ok(())
}
