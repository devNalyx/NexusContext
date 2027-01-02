pub mod canvas;
pub mod cypher;
pub mod docs;
pub mod enrich;
pub mod graph;
pub mod ingest;
pub mod language;
pub mod lsp;
pub mod msbuild;
pub mod obsidian;
pub mod project;
pub mod queries;
pub mod secure_fs;
pub mod vault;

pub use cypher::run_query as run_cypher_query;
pub use enrich::{enrich_with_lsp, EnrichmentReport};
pub use graph::{
    CodeSearchHit, CrossGroupEdge, Direction, DirectoryGroup, EdgeKind, GraphStore,
    GroupedArchitecture, NodeKind, NodeRecord, TracedNode, VaultLinkRecord, FILE_SCOPE_NAME,
};
pub use ingest::{
    content_signature, content_signature_with_config, estimate_watch_count, index_directory,
    index_directory_checked, index_directory_checked_with_config, index_directory_with_config,
    IndexStats,
};
pub use language::Language;
pub use obsidian::export_obsidian;
pub use project::{
    artifact_path, delete_project, export_project, graph_db_path, import_project, index_project,
    index_project_deep, index_project_without_supersession, indexing_status,
    note_possible_supersession, project_disk_usage, record_auto_reindex,
    record_auto_reindex_superseded, touch_and_catchup, touch_queried, IndexingStatus,
};
pub use queries::{
    call_graph_dot, coverage_report, detect_changes, detect_changes_blast_radius, detect_dead_code,
    get_architecture, get_architecture_grouped, get_file_context, open_store, plan_query,
    search_code, search_code_detailed, search_code_detailed_at, ArchitectureSummary,
    BlastRadiusResult, QueryPlanResult, SearchCodeResult,
};
pub use vault::{vault_context, VaultContext, VaultHit, VaultMapHit, VaultTagHit};

/// Process-wide lock for tests that mutate `NEXUS_CONFIG_DIR` / `NEXUS_CACHE_DIR`.
/// Each test module used to have its own lock, but the env vars are global to
/// the whole test binary: a vault test could swap the data dir while a git
/// query test was indexing, which made the graph land in a different project
/// store (and failed on macOS/Windows where temp-root canonicalization adds
/// another path component). See the cross-platform CI failures on PR #134.
#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
