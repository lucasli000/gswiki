#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

//! [修改内容→影响范围→验证方式]
//! 提供 init、旧库只读导入、审计状态读取与端到端 demo；不启动网络服务。
//! 通过工作区测试与真实旧库导入验证命令行为。

mod demo;
mod showcase;

use anyhow::Result;
use clap::{Parser, Subcommand};
use gswiki_adapter::{http::HttpService, McpService, McpSurface};
use gswiki_domain::{OperationId, QuerySpec, SnapshotId, SnapshotSelector};
use gswiki_engine::{
    import_legacy, promote_legacy, reconcile_legacy, rollback_legacy, SearchService, Store,
};
use std::path::{Path, PathBuf};

#[derive(Debug, Parser)]
#[command(name = "gswiki", version, about = "Rust Gaussian Splatting LLM Wiki")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Initialize an isolated GS Wiki database and artifact store.
    Init {
        #[arg(long)]
        root: PathBuf,
    },
    /// Build or refresh the search index without running a query.
    /// The keyword index is always rebuilt; embeddings are opt-in because they
    /// need a network round trip per batch and are slow on a large corpus.
    Reindex {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        vectors: bool,
    },
    /// Import legacy memory.db records through a read-only source connection.
    ImportLegacy {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        source: PathBuf,
    },
    /// Import, promote to Canonical and reconcile against the source.
    MigrateLegacy {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        source: PathBuf,
        /// Skip the expensive source reconciliation pass (useful for rebuilds).
        #[arg(long)]
        skip_reconcile: bool,
    },
    /// Read-only reconciliation between source, raw import and Canonical layers.
    ReconcileLegacy {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        source: PathBuf,
    },
    /// Restore the destination database from a migration backup (requires --yes).
    RollbackLegacy {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        backup: PathBuf,
        #[arg(long)]
        yes: bool,
    },
    /// Run candidate, execution, scene and reference-frame replay certification.
    Demo {
        #[arg(long)]
        root: PathBuf,
    },
    /// Seed an idempotent synthetic dataset for visual and integration evaluation.
    Showcase {
        #[arg(long)]
        root: PathBuf,
    },
    /// Search published Canonical revisions with full candidate artifacts.
    Search {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        query: String,
        #[arg(long, default_value_t = 10)]
        limit: u32,
        #[arg(long)]
        snapshot: Option<String>,
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Rebuild the derived document reading projection from the raw import.
    ProjectDocuments {
        #[arg(long)]
        root: PathBuf,
    },
    /// One-command self-maintenance: expire captures, consolidate, rebuild every
    /// derived projection, derive relations, and refresh the search index.
    Maintain {
        #[arg(long)]
        root: PathBuf,
        /// Report what would change without writing.
        #[arg(long)]
        dry_run: bool,
        /// Also refresh vector embeddings (network-bound).
        #[arg(long)]
        vectors: bool,
    },
    /// Run one knowledge-management agent task.
    Agent {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        task: String,
        #[arg(long, default_value_t = 8)]
        limit: u32,
        #[arg(long, default_value_t = 20)]
        max_calls: u32,
        #[arg(long, default_value_t = 200_000)]
        max_tokens: u64,
        #[arg(long, default_value_t = 600)]
        max_seconds: u64,
    },
    /// Run LLM tasks in dry-run mode; --publish applies accepted proposals.
    Organize {
        #[arg(long)]
        root: PathBuf,
        #[arg(long, default_value = "relations,summaries")]
        tasks: String,
        #[arg(long, default_value_t = 5)]
        limit: u32,
        #[arg(long, default_value_t = 12)]
        max_calls: u32,
        /// Write proposals to disk only; takes precedence over --publish.
        #[arg(long)]
        dry_run: bool,
        /// Explicitly publish proposals that pass the quality gate.
        #[arg(long)]
        publish: bool,
        /// Allow merge and prune. Off by default; a wrong merge is not undoable.
        #[arg(long)]
        allow_destructive: bool,
    },
    /// List agent runs.
    AgentRuns {
        #[arg(long)]
        root: PathBuf,
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Seed the retrieval evaluation set from document titles. The set is frozen on the
    /// first run; --force replaces it and invalidates every earlier comparison.
    EvalSeed {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        force: bool,
    },
    /// Run retrieval evaluation and record the metrics.
    EvalRun {
        #[arg(long)]
        root: PathBuf,
        #[arg(long, default_value = "frozen")]
        split: String,
        #[arg(long, default_value_t = 200)]
        limit: u32,
    },
    /// Measure per-query latency (p50/p95) and fail if the budget is exceeded.
    EvalBench {
        #[arg(long)]
        root: PathBuf,
        #[arg(long, default_value = "frozen")]
        split: String,
        #[arg(long, default_value_t = 200)]
        limit: u32,
        /// Fail when p95 latency exceeds this many milliseconds.
        #[arg(long, default_value_t = 500.0)]
        p95_budget_ms: f64,
    },
    /// Run the ranking ablation matrix (each signal switched off once).
    EvalAblate {
        #[arg(long)]
        root: PathBuf,
        #[arg(long, default_value = "frozen")]
        split: String,
        #[arg(long, default_value_t = 200)]
        limit: u32,
    },
    /// Release gate: frozen set leak-free and fusion/activation not worse than rrf.
    EvalGate {
        #[arg(long)]
        root: PathBuf,
        #[arg(long, default_value = "frozen")]
        split: String,
        #[arg(long, default_value_t = 200)]
        limit: u32,
        /// Allowed recall@10 regression versus the rrf baseline.
        #[arg(long, default_value_t = 0.02)]
        tolerance: f64,
    },
    /// Derive knowledge domains from document provenance and propagation.
    Domains {
        #[arg(long)]
        root: PathBuf,
    },
    /// Derive relation dimensions from the predicate taxonomy.
    RelationDimensions {
        #[arg(long)]
        root: PathBuf,
    },
    /// Recompute per-claim integrity (grounding, conflict, usability).
    Integrity {
        #[arg(long)]
        root: PathBuf,
    },
    /// Walk constrained relation chains from an object.
    Chain {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        from: String,
        #[arg(long, default_value_t = 3)]
        depth: u32,
        #[arg(long, default_value = "")]
        families: String,
        #[arg(long, default_value_t = 0.25)]
        min_confidence: f64,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Submit a file under /proposals/ (staged for review, never applied directly).
    FsSubmit {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        path: String,
        #[arg(long)]
        content: String,
    },
    /// Read the knowledge graph as a filesystem path.
    Fs {
        #[arg(long)]
        root: PathBuf,
        /// e.g. /k/<id>.md, /relations/<id>/causal/, /evidence/<id>/
        #[arg(long)]
        path: String,
    },
    /// Review a staged /proposals/ submission: approve it into Canonical, reject it, or
    /// list what is waiting. Approval is the only path from a submission into the graph.
    FsReview {
        #[arg(long)]
        root: PathBuf,
        /// Proposal id to approve.
        #[arg(long, conflicts_with = "reject")]
        approve: Option<String>,
        /// Proposal id to reject.
        #[arg(long, conflicts_with = "approve")]
        reject: Option<String>,
        /// Why the submission is rejected; required with --reject.
        #[arg(long, default_value = "")]
        reason: String,
        /// List staged submissions instead of deciding one.
        #[arg(long)]
        list: bool,
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
    /// Delete history older than --keep-days and sweep unreferenced artifact files.
    Gc {
        #[arg(long)]
        root: PathBuf,
        #[arg(long, default_value_t = 30)]
        keep_days: i64,
        #[arg(long)]
        dry_run: bool,
    },
    /// Snapshot the data directory (database via SQLite backup, artifacts, assets).
    Backup {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        to: PathBuf,
    },
    /// Restore a snapshot into an empty or --force data directory.
    Restore {
        #[arg(long)]
        from: PathBuf,
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        force: bool,
        /// Required: restoring overwrites data.
        #[arg(long)]
        yes: bool,
    },
    /// Report the data directory footprint (database, artifacts, assets).
    Footprint {
        #[arg(long)]
        root: PathBuf,
    },
    /// Manage capability tokens for remote principals (LAN multi-principal mode).
    Token {
        #[command(subcommand)]
        action: TokenAction,
    },
    /// Scaffold a Memory Service Protocol connector for an agent harness.
    Connector {
        #[command(subcommand)]
        action: ConnectorAction,
    },
    /// Adjudicate duplicate-title pairs with the configured model (proposals only).
    JudgeDuplicates {
        #[arg(long)]
        root: PathBuf,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        dry_run: bool,
    },
    /// Extract entities from claim text and link to concepts (MENTIONS relations).
    EntityLink {
        #[arg(long)]
        root: PathBuf,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long)]
        dry_run: bool,
    },
    /// Mine semantic relations from imported document sections.
    MineRelations {
        #[arg(long)]
        root: PathBuf,
        #[arg(long, default_value_t = 5000)]
        limit: usize,
        #[arg(long)]
        dry_run: bool,
        /// Also run the configured chat model as an extractor.
        #[arg(long)]
        llm: bool,
    },
    /// Backfill evidence rows for claims whose source is recorded.
    EvidenceBackfill {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        dry_run: bool,
        /// Corroborate claims whose text appears in more than one source file.
        #[arg(long)]
        corroborate: bool,
        /// Backfill legacy claims whose source is a `[path > heading]` text prefix.
        #[arg(long)]
        legacy: bool,
        /// Original memory-palace database for content-matched evidence backfill.
        #[arg(long)]
        palace_db: Option<PathBuf>,
    },
    /// Import markdown source documents as searchable sections.
    ImportDocs {
        #[arg(long)]
        root: PathBuf,
        /// Directory to scan, e.g. `~/.dsh/memory`.
        #[arg(long)]
        path: PathBuf,
        #[arg(long)]
        dry_run: bool,
    },
    /// Read-only report of imported sections that still have historical duplicates.
    ImportDuplicates {
        #[arg(long)]
        root: PathBuf,
    },
    /// Collapse historical duplicate imported sections onto the newest object.
    ///
    /// Dry-run unless --yes is passed. Older active objects are retired through the
    /// audited Canonical prune path (history preserved); their section rows are removed.
    ImportDedupe {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        yes: bool,
    },
    /// Merge active objects whose current payloads are identical (dry-run by default).
    ///
    /// Equal titles with different content are counted for review, never merged.
    /// Applying requires --yes and records audited merges plus identity redirects.
    AssetDedupe {
        #[arg(long)]
        root: PathBuf,
        /// Confirm same meaning for every exact-content plan and write the merges.
        #[arg(long)]
        yes: bool,
    },
    /// Import the legacy dual-palace memory database (atoms, SM2 state, relations).
    ///
    /// Dry-run unless --yes is passed. Rows map to deterministic knowledge ids and the
    /// legacy ids are recorded in `legacy_node_map`; re-running is idempotent.
    ImportPalace {
        #[arg(long)]
        root: PathBuf,
        /// Path to dual-palace-memory.db (opened read-only).
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        yes: bool,
    },
    /// Verify an on-disk backup against its manifest (DB hash, integrity, file counts).
    BackupVerify {
        #[arg(long)]
        from: PathBuf,
    },
    /// Delete terminal job rows older than N days; dry-run unless --yes.
    JobsPrune {
        #[arg(long)]
        root: PathBuf,
        #[arg(long, default_value_t = 30)]
        older_than_days: i64,
        #[arg(long)]
        yes: bool,
    },
    /// List durable background jobs (read-only).
    Jobs {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        state: Option<String>,
        #[arg(long, default_value_t = 30)]
        limit: u32,
    },
    /// Import skills from every detected harness into the catalogue.
    SkillsImport {
        #[arg(long)]
        root: PathBuf,
        /// Restrict to one harness, e.g. `dsh` or `claude`.
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Skill catalogue governance report.
    SkillsReport {
        #[arg(long)]
        root: PathBuf,
        /// Report one harness's catalogue; omit for the global view.
        #[arg(long)]
        harness: Option<String>,
    },
    /// Record that a person reviewed a skill.
    SkillsReview {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        skill_id: String,
        /// ISO date; defaults to now.
        #[arg(long)]
        reviewed_at: Option<String>,
    },
    /// Search the skill catalogue (metadata only, never bodies).
    SkillsSearch {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        query: String,
        #[arg(long, default_value_t = 10)]
        limit: u32,
    },
    /// Report object-level vector coverage.
    Vectors {
        #[arg(long)]
        root: PathBuf,
    },
    /// Rebuild embedding units and embed pending objects in bounded batches.
    VectorsBackfill {
        #[arg(long)]
        root: PathBuf,
        /// Maximum objects to embed per batch.
        #[arg(long, default_value_t = 256)]
        batch: usize,
        /// Stop after this many batches; 0 means run until complete.
        #[arg(long, default_value_t = 0)]
        max_batches: u32,
    },
    /// Ingest media files (images, PDF, XLSX, PPTX) into the asset store.
    Ingest {
        #[arg(long)]
        root: PathBuf,
        /// File or directory to ingest. Directories are walked.
        #[arg(long)]
        path: PathBuf,
    },
    /// List ingested assets.
    Assets {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
    /// Derive document topics and DOCUMENTED_IN relations from the reading projection.
    DeriveRelations {
        #[arg(long)]
        root: PathBuf,
    },
    /// Rebuild derived dimension signals (authority, confidence, relation class, time).
    RebuildSignals {
        #[arg(long)]
        root: PathBuf,
    },
    /// Serve the same application services over MCP stdio.
    Mcp {
        #[arg(long)]
        root: PathBuf,
        /// MCP tool surface: core, full, or agent-native (overrides GSWIKI_MCP_SURFACE).
        #[arg(long, value_parser = ["core", "full", "agent-native"])]
        surface: Option<String>,
    },
    /// Serve the browser Wiki and the same application services over HTTP.
    Serve {
        #[arg(long)]
        root: PathBuf,
        #[arg(long, default_value = "127.0.0.1:8080")]
        listen: String,
        /// Production web/dist directory. Omit for API-only mode.
        #[arg(long)]
        web: Option<PathBuf>,
        /// Path for the pid file; defaults to <root>/gswiki.pid.
        #[arg(long)]
        pid_file: Option<PathBuf>,
    },
    /// Start the knowledge service in the background (harness-neutral daemon).
    Up {
        #[arg(long)]
        root: PathBuf,
        #[arg(long, default_value = "127.0.0.1:18092")]
        listen: String,
        /// Production web/dist directory. Omit for API-only mode.
        #[arg(long)]
        web: Option<PathBuf>,
        /// Path for the pid file; defaults to <root>/gswiki.pid.
        #[arg(long)]
        pid_file: Option<PathBuf>,
    },
    /// Report whether the knowledge service is running and healthy.
    Status {
        #[arg(long, default_value = "127.0.0.1:18092")]
        listen: String,
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Stop a background service started with `gswiki up`.
    Down {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        pid_file: Option<PathBuf>,
    },
    /// Read a persisted audit manifest by operation ID.
    AuditStatus {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        operation: String,
    },
}

/// Minimal blocking health probe so lifecycle commands stay dependency-free.
/// Guard: demo/showcase 写的是合成数据，绝不能落进真实知识库。
/// 空库放行；带 .gswiki-synthetic 标记的库放行（幂等重跑）；其余拒绝。
fn guard_synthetic_root(root: &std::path::Path) -> Result<()> {
    let marker = root.join(".gswiki-synthetic");
    if marker.is_file() {
        return Ok(());
    }
    if !root.join("gswiki.db").exists() {
        return Ok(());
    }
    let store = Store::open_read_only(root)?;
    let count: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM knowledge_object WHERE state='active'",
        [],
        |row| row.get(0),
    )?;
    if count > 0 {
        anyhow::bail!(
            "refusing to write synthetic data: {} already holds {} active knowledge objects \
             (use a fresh --root, or `touch {}` only if this root is genuinely synthetic)",
            root.display(),
            count,
            marker.display()
        );
    }
    Ok(())
}

fn mark_synthetic_root(root: &std::path::Path) {
    let _ = std::fs::write(
        root.join(".gswiki-synthetic"),
        "synthetic demo/showcase data; not a real knowledge base\n",
    );
}

/// Resolve the web root for serve/up: explicit `--web` wins; otherwise probe the
/// deploy layout (<exe>/../web/dist) then the repo layout (<cwd>/web/dist).
/// Auto-detection only fills an absent flag — it never overrides an explicit path.
fn resolve_web_root(explicit: Option<PathBuf>) -> Option<PathBuf> {
    if explicit.is_some() {
        return explicit;
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent().and_then(|p| p.parent()) {
            candidates.push(parent.join("web").join("dist"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("web").join("dist"));
    }
    for candidate in candidates {
        if candidate.join("index.html").is_file() {
            eprintln!("gswiki: web UI auto-mounted from {}", candidate.display());
            return Some(candidate);
        }
    }
    eprintln!("gswiki: web UI not mounted; pass --web <web/dist> to enable the browser Wiki");
    None
}

fn http_health_ok(url: &str) -> bool {
    use std::io::{Read, Write};
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let Some((authority, _path)) = rest.split_once('/') else {
        return false;
    };
    let addr: std::net::SocketAddr = match authority.parse() {
        Ok(addr) => addr,
        Err(_) => return false,
    };
    let Ok(mut stream) =
        std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(600))
    else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(800)));
    if write!(
        stream,
        "GET /api/v1/health HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    )
    .is_err()
    {
        return false;
    }
    let mut response = String::new();
    if stream.read_to_string(&mut response).is_err() {
        return false;
    }
    response.starts_with("HTTP/1.1 200") || response.starts_with("HTTP/1.0 200")
}

/// Collect ingestable media files from a path, recursing into directories.
fn collect_media_files(path: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    if path.is_file() {
        files.push(path.to_path_buf());
        return Ok(files);
    }
    let mut stack = vec![path.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in std::fs::read_dir(&current)? {
            let entry = entry?;
            let entry_path = entry.path();
            if entry_path.is_dir() {
                stack.push(entry_path);
                continue;
            }
            let extension = entry_path
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(
                extension.as_str(),
                "png"
                    | "jpg"
                    | "jpeg"
                    | "gif"
                    | "webp"
                    | "pdf"
                    | "xlsx"
                    | "xls"
                    | "ods"
                    | "pptx"
                    | "odp"
                    | "mp4"
                    | "webm"
                    | "mov"
                    | "mp3"
                    | "wav"
            ) {
                files.push(entry_path);
            }
        }
    }
    files.sort();
    Ok(files)
}

#[derive(Debug, Subcommand)]
enum TokenAction {
    /// Create a token. The plaintext is printed once; the database stores only its hash.
    Create {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        label: String,
        /// Comma separated: read,search,write-proposal,publish,ingest,admin
        #[arg(long, value_delimiter = ',', default_value = "read")]
        scope: Vec<String>,
        /// Optional lifetime in days.
        #[arg(long)]
        expires_days: Option<i64>,
    },
    /// List tokens (ids, labels, scopes, state). Never prints secrets.
    List {
        #[arg(long)]
        root: PathBuf,
    },
    /// Revoke a token by id.
    Revoke {
        #[arg(long)]
        root: PathBuf,
        token_id: String,
    },
}

/// Connector scaffolding.
///
/// The whole point of MSP is that a new harness needs five lines of glue, not a
/// plugin. The generator writes that glue plus a working example, so the first
/// integration is a copy-and-edit rather than a protocol implementation.
#[derive(Debug, Subcommand)]
enum ConnectorAction {
    /// Write a connector skeleton into a directory.
    Init {
        /// Harness identifier reported to GS Wiki, e.g. "my-agent".
        #[arg(long)]
        harness: String,
        /// Target language: python or typescript.
        #[arg(long, default_value = "python")]
        lang: String,
        /// Output directory. Created if missing; existing files are not overwritten.
        #[arg(long)]
        out: PathBuf,
    },
    /// Print the SDK source for a language, so it can be piped into a file.
    Sdk {
        /// Language: python or typescript.
        #[arg(long, default_value = "python")]
        lang: String,
    },
}

/// Heavy evaluation commands write chains and run rows through the same single SQLite
/// writer the service uses. Running them while `serve` owns the data directory is slow
/// (observed: eval-gate contending for tens of minutes) and easy to misread as a hang.
/// Detect the writer lock and say so instead of letting the operator guess.
fn warn_if_service_owns_writer(root: &std::path::Path) {
    match Store::open_exclusive(root) {
        Ok(store) => drop(store),
        Err(error) => eprintln!(
            "warning: {error}\n         heavy eval runs will contend for the single writer; \
             prefer POST /api/v1/jobs or stop the service first"
        ),
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Init { root } => {
            let store = Store::open(&root)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "database": store.db_path(),
                    "artifacts": root.join("artifacts"),
                    "status": "initialized"
                }))?
            );
        }
        Command::Reindex { root, vectors } => {
            let mut store = Store::open(&root)?;
            let commit = SearchService::new(&mut store).ensure_index()?;
            let embedded = if vectors {
                SearchService::new(&mut store).refresh_vectors()?
            } else {
                0
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "status": "indexed",
                    "index_commit": commit,
                    "vectors_refreshed": embedded
                }))?
            );
        }
        Command::ImportLegacy { root, source } => {
            let mut store = Store::open(&root)?;
            let summary = import_legacy(&mut store, source)?;
            let _ = SearchService::new(&mut store).ensure_index();
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        Command::MigrateLegacy {
            root,
            source,
            skip_reconcile,
        } => {
            let mut store = Store::open(&root)?;
            let import_summary = import_legacy(&mut store, &source)?;
            let promotion = promote_legacy(&mut store)?;
            // Build the search index here so the first HTTP query never pays a
            // full 100k-document rebuild inline (which exceeds the request timeout).
            let index_commit = SearchService::new(&mut store).ensure_index()?;
            let reconciliation = if skip_reconcile {
                serde_json::json!({"status": "skipped"})
            } else {
                serde_json::to_value(reconcile_legacy(&store, &source)?)?
            };
            let report = serde_json::json!({
                "import": import_summary,
                "promotion": promotion,
                "index_commit": index_commit,
                "reconciliation": reconciliation
            });
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::ReconcileLegacy { root, source } => {
            let store = Store::open(&root)?;
            let report = reconcile_legacy(&store, source)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::RollbackLegacy { root, backup, yes } => {
            let mut store = Store::open(&root)?;
            let report = rollback_legacy(&mut store, backup, yes)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::Demo { root } => {
            guard_synthetic_root(&root)?;
            let summary = demo::run_demo(&root)?;
            mark_synthetic_root(&root);
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        Command::Showcase { root } => {
            guard_synthetic_root(&root)?;
            let summary = showcase::seed_showcase(&root)?;
            mark_synthetic_root(&root);
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        Command::Search {
            root,
            query,
            limit,
            snapshot,
            cursor,
        } => {
            let snapshot = match snapshot {
                Some(value) => {
                    SnapshotSelector::At(SnapshotId::from_value(value).map_err(anyhow::Error::msg)?)
                }
                None => SnapshotSelector::Latest,
            };
            let mut spec = QuerySpec::for_text(query, limit);
            spec.snapshot = snapshot;
            spec.cursor = cursor;
            let mut store = Store::open(root)?;
            let outcome = SearchService::new(&mut store).search(spec)?;
            println!("{}", serde_json::to_string_pretty(&outcome)?);
        }
        Command::ProjectDocuments { root } => {
            let mut store = Store::open(&root)?;
            let summary = gswiki_engine::rebuild_document_projection(&mut store)?;
            let quality = gswiki_engine::quality_report(&store)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "projection": summary,
                    "quality": quality
                }))?
            );
        }
        Command::Maintain {
            root,
            dry_run,
            vectors,
        } => {
            let mut store = Store::open_exclusive(&root)?;
            let started = std::time::Instant::now();
            // Order matters: consolidation adds objects, projections and signals
            // must see them, and the index must be rebuilt last.
            let consolidation = gswiki_engine::consolidate(&mut store, dry_run)?;
            let documents = if dry_run {
                serde_json::json!({"status": "skipped (dry run)"})
            } else {
                let summary = gswiki_engine::rebuild_document_projection(&mut store)?;
                serde_json::to_value(summary)?
            };
            let derivation = if dry_run {
                serde_json::json!({"status": "skipped (dry run)"})
            } else {
                let report = gswiki_engine::derive_document_relations(&mut store)?;
                serde_json::to_value(report)?
            };
            let signals = if dry_run {
                serde_json::json!({"status": "skipped (dry run)"})
            } else {
                serde_json::to_value(gswiki_engine::rebuild_signals(&mut store)?)?
            };
            let index_commit = if dry_run {
                None
            } else {
                Some(SearchService::new(&mut store).ensure_index()?)
            };
            let embedded = if vectors && !dry_run {
                SearchService::new(&mut store).refresh_vectors()?
            } else {
                0
            };
            let report = serde_json::json!({
                "dry_run": dry_run,
                "consolidation": consolidation,
                "reading_projection": documents,
                "derivation": derivation,
                "signals": signals,
                "index_commit": index_commit,
                "vectors_refreshed": embedded,
                "elapsed_ms": started.elapsed().as_millis() as u64
            });
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::Agent {
            root,
            task,
            limit,
            max_calls,
            max_tokens,
            max_seconds,
        } => {
            let mut store = Store::open(&root)?;
            let config = gswiki_engine::model::load_config(&root)?;
            let registry = gswiki_engine::model::ModelRegistry::build(config, &root);
            let chat = registry.chat.clone().ok_or_else(|| {
                anyhow::anyhow!("no LLM provider configured; set [llm] in config.toml")
            })?;
            let task = gswiki_engine::AgentTask::parse(&task)?;
            let summary = gswiki_engine::run_agent_task(
                &mut store,
                chat.as_ref(),
                task,
                gswiki_engine::TaskBudget {
                    max_calls,
                    max_tokens,
                    max_seconds,
                },
                limit,
            )?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        Command::Organize {
            root,
            tasks,
            limit,
            max_calls,
            dry_run,
            publish,
            allow_destructive,
        } => {
            let mut store = Store::open(&root)?;
            let config = gswiki_engine::model::load_config(&root)?;
            let registry = gswiki_engine::model::ModelRegistry::build(config, &root);
            let chat = registry.chat.clone().ok_or_else(|| {
                anyhow::anyhow!("no LLM provider configured; set [llm] in config.toml")
            })?;
            let mut task_list = Vec::new();
            for name in tasks.split(',') {
                if name.trim().is_empty() {
                    continue;
                }
                task_list.push(gswiki_engine::AgentTask::parse(name.trim())?);
            }
            let summary = gswiki_engine::organize_knowledge(
                &mut store,
                chat.as_ref(),
                &task_list,
                gswiki_engine::TaskBudget {
                    max_calls,
                    max_tokens: 160_000,
                    max_seconds: 420,
                },
                limit,
                organize_policy(publish, dry_run, allow_destructive),
            )?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        Command::AgentRuns { root, limit } => {
            let store = Store::open(&root)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&gswiki_engine::agent::runs(&store, limit)?)?
            );
        }
        Command::EvalSeed { root, force } => {
            warn_if_service_owns_writer(&root);
            let mut store = Store::open(&root)?;
            let report = gswiki_engine::eval::seed(&mut store, 200, force)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "report": report,
                    "frozen_split": gswiki_engine::eval::FROZEN_SPLIT,
                    "floor_split": gswiki_engine::eval::FLOOR_SPLIT
                }))?
            );
        }
        Command::EvalRun { root, split, limit } => {
            warn_if_service_owns_writer(&root);
            let mut store = Store::open(&root)?;
            let config = gswiki_engine::model::load_config(&root)?;
            let registry = gswiki_engine::model::ModelRegistry::build(config, &root);
            let embedder = registry.embedder.clone();
            let channel = if embedder.is_some() {
                "hybrid"
            } else {
                "lexical"
            };
            // The ranker is process configuration (GSWIKI_RANKER), so it is part of the
            // variant name: two runs are only comparable when both the channel and the
            // ranking function are the same.
            let ranker = gswiki_engine::Ranker::from_env();
            let variant = format!("{channel}-{}", ranker.as_str());
            let metrics = gswiki_engine::eval::run_evaluation(
                &mut store,
                embedder.as_ref().map(|value| value.as_ref()),
                &variant,
                &split,
                limit,
            )?;
            println!("{}", serde_json::to_string_pretty(&metrics)?);
        }
        Command::EvalBench {
            root,
            split,
            limit,
            p95_budget_ms,
        } => {
            warn_if_service_owns_writer(&root);
            let mut store = Store::open(&root)?;
            let ranker = gswiki_engine::Ranker::from_env();
            let report = gswiki_engine::eval::bench(&mut store, ranker.as_str(), &split, limit)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            if report.p95_ms > p95_budget_ms {
                anyhow::bail!(
                    "p95 latency {:.1}ms exceeds budget {:.1}ms",
                    report.p95_ms,
                    p95_budget_ms
                );
            }
        }
        Command::EvalAblate { root, split, limit } => {
            warn_if_service_owns_writer(&root);
            let mut store = Store::open(&root)?;
            let config = gswiki_engine::model::load_config(&root)?;
            let registry = gswiki_engine::model::ModelRegistry::build(config, &root);
            let embedder = registry.embedder.clone();
            let channel = if embedder.is_some() {
                "hybrid"
            } else {
                "lexical"
            };
            let original_ranker = std::env::var(gswiki_engine::search::ABLATION_ENV).ok();
            let mut rows = Vec::new();
            let mut configs: Vec<(&str, &str)> = vec![("rrf", ""), ("fusion", "")];
            for target in [
                "spread",
                "trust",
                "interference",
                "context",
                "base",
                "readability",
                "title",
                "authority",
            ] {
                configs.push(("activation", target));
            }
            for (ranker, target) in configs {
                std::env::set_var("GSWIKI_RANKER", ranker);
                if target.is_empty() {
                    std::env::remove_var(gswiki_engine::search::ABLATION_ENV);
                } else {
                    std::env::set_var(gswiki_engine::search::ABLATION_ENV, target);
                }
                let variant = if target.is_empty() {
                    format!("{channel}-{ranker}")
                } else {
                    format!("{channel}-{ranker}-no-{target}")
                };
                let metrics = gswiki_engine::eval::run_evaluation(
                    &mut store,
                    embedder.as_ref().map(|value| value.as_ref()),
                    &variant,
                    &split,
                    limit,
                )?;
                rows.push(serde_json::json!({
                    "variant": metrics.variant,
                    "ranker": metrics.ranker,
                    "ablation": metrics.ablation,
                    "recall_at_5": metrics.recall_at_5,
                    "recall_at_10": metrics.recall_at_10,
                    "mrr": metrics.mrr,
                    "ndcg_at_10": metrics.ndcg_at_10,
                    "query_leak_rate": metrics.query_leak_rate,
                }));
            }
            match original_ranker {
                Some(value) => std::env::set_var(gswiki_engine::search::ABLATION_ENV, value),
                None => std::env::remove_var(gswiki_engine::search::ABLATION_ENV),
            }
            println!("{}", serde_json::to_string_pretty(&rows)?);
        }
        Command::EvalGate {
            root,
            split,
            limit,
            tolerance,
        } => {
            warn_if_service_owns_writer(&root);
            let mut store = Store::open(&root)?;
            let config = gswiki_engine::model::load_config(&root)?;
            let registry = gswiki_engine::model::ModelRegistry::build(config, &root);
            let embedder = registry.embedder.clone();
            let channel = if embedder.is_some() {
                "hybrid"
            } else {
                "lexical"
            };
            let mut results = Vec::new();
            for ranker in ["rrf", "fusion", "activation"] {
                std::env::set_var("GSWIKI_RANKER", ranker);
                let variant = format!("{channel}-{ranker}");
                let metrics = gswiki_engine::eval::run_evaluation(
                    &mut store,
                    embedder.as_ref().map(|value| value.as_ref()),
                    &variant,
                    &split,
                    limit,
                )?;
                results.push(metrics);
            }
            let baseline = results
                .iter()
                .find(|metrics| metrics.ranker == "rrf")
                .ok_or_else(|| anyhow::anyhow!("rrf baseline missing"))?;
            let mut failures = Vec::new();
            for metrics in &results {
                if metrics.query_leak_rate > 0.0 {
                    failures.push(format!(
                        "{} leaks {:.2} of its queries",
                        metrics.variant, metrics.query_leak_rate
                    ));
                }
                if metrics.ranker != "rrf"
                    && metrics.recall_at_10 + tolerance < baseline.recall_at_10
                {
                    failures.push(format!(
                        "{} recall@10 {:.3} below rrf {:.3} (tolerance {tolerance})",
                        metrics.variant, metrics.recall_at_10, baseline.recall_at_10
                    ));
                }
            }
            let report = serde_json::json!({
                "pass": failures.is_empty(),
                "baseline": baseline.variant,
                "tolerance": tolerance,
                "runs": results.iter().map(|metrics| serde_json::json!({
                    "variant": metrics.variant,
                    "ranker": metrics.ranker,
                    "recall_at_10": metrics.recall_at_10,
                    "ndcg_at_10": metrics.ndcg_at_10,
                    "query_leak_rate": metrics.query_leak_rate,
                    "eval_set_hash": metrics.eval_set_hash,
                    "corpus_commit": metrics.corpus_commit,
                })).collect::<Vec<_>>(),
                "failures": failures,
            });
            println!("{}", serde_json::to_string_pretty(&report)?);
            if !report["pass"].as_bool().unwrap_or(false) {
                anyhow::bail!("evaluation gate failed");
            }
        }
        Command::Domains { root } => {
            let store = Store::open(&root)?;
            let report = gswiki_engine::domain::rebuild_domains(&store)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::RelationDimensions { root } => {
            let store = Store::open(&root)?;
            let rebuilt = gswiki_engine::relation::rebuild_dimensions(&store)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "rebuilt": rebuilt,
                    "report": gswiki_engine::relation::relation_report(&store)?
                }))?
            );
        }
        Command::Integrity { root } => {
            let store = Store::open(&root)?;
            let report = gswiki_engine::integrity::rebuild(&store)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::Chain {
            root,
            from,
            depth,
            families,
            min_confidence,
            limit,
        } => {
            let store = Store::open(&root)?;
            let families: Vec<gswiki_engine::relation::RelationFamily> = families
                .split(',')
                .filter(|value| !value.trim().is_empty())
                .filter_map(|value| gswiki_engine::relation::RelationFamily::parse(value.trim()))
                .collect();
            let result = gswiki_engine::relation::chain(
                &store,
                &from,
                depth,
                if families.is_empty() {
                    None
                } else {
                    Some(&families)
                },
                min_confidence,
                limit,
            )?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        Command::FsSubmit {
            root,
            path,
            content,
        } => {
            let store = Store::open(&root)?;
            let parsed = gswiki_engine::fs::parse(&path)
                .map_err(|error| anyhow::anyhow!("{}", error.code()))?;
            match gswiki_engine::fs::write(&store, &parsed, &content)? {
                Ok(submitted) => println!("{}", serde_json::to_string_pretty(&submitted)?),
                Err(error) => anyhow::bail!("{}", error.code()),
            }
        }
        Command::Fs { root, path } => {
            let store = Store::open(&root)?;
            let parsed = gswiki_engine::fs::parse(&path).map_err(|error| {
                anyhow::anyhow!(
                    "{}: {}",
                    error.code(),
                    match &error {
                        gswiki_engine::fs::FsError::Invalid(message) => message.clone(),
                        gswiki_engine::fs::FsError::NotFound(message) => message.clone(),
                        gswiki_engine::fs::FsError::ReadOnly(message) => message.clone(),
                    }
                )
            })?;
            match parsed {
                gswiki_engine::fs::FsPath::Object(id) => {
                    match gswiki_engine::fs::read(&store, &id)? {
                        Ok(content) => println!("{content}"),
                        Err(error) => anyhow::bail!("{}", error.code()),
                    }
                }
                gswiki_engine::fs::FsPath::Evidence(id) => {
                    match gswiki_engine::fs::read_evidence(&store, &id)? {
                        Ok(content) => println!("{content}"),
                        Err(error) => anyhow::bail!("{}", error.code()),
                    }
                }
                gswiki_engine::fs::FsPath::Proposal(name) => {
                    match gswiki_engine::fs::read_proposal(&store, &name)? {
                        Some(view) => println!("{}", view.content),
                        None => anyhow::bail!("ENOENT"),
                    }
                }
                other => match gswiki_engine::fs::list(&store, &other)? {
                    Ok(listing) => {
                        for entry in &listing.entries {
                            println!("{}\t{}", entry.kind, entry.name);
                        }
                        if listing.truncated {
                            eprintln!("[listing truncated at {} entries]", listing.entries.len());
                        }
                    }
                    Err(error) => anyhow::bail!("{}", error.code()),
                },
            }
        }
        Command::FsReview {
            root,
            approve,
            reject,
            reason,
            list,
            limit,
        } => {
            let mut store = Store::open(&root)?;
            let decision = if list {
                let pending: Vec<serde_json::Value> =
                    gswiki_engine::fs::submissions(&store, limit.min(200))?
                        .into_iter()
                        .map(|(proposal_id, path, status)| {
                            serde_json::json!({
                                "proposal_id": proposal_id,
                                "path": path,
                                "status": status
                            })
                        })
                        .collect();
                serde_json::to_value(pending)?
            } else if let Some(proposal_id) = approve {
                serde_json::to_value(gswiki_engine::fs::approve(&mut store, &proposal_id)?)?
            } else if let Some(proposal_id) = reject {
                serde_json::to_value(gswiki_engine::fs::reject(&store, &proposal_id, &reason)?)?
            } else {
                anyhow::bail!("pass --approve <id>, --reject <id> or --list")
            };
            println!("{}", serde_json::to_string_pretty(&decision)?);
        }
        Command::Gc {
            root,
            keep_days,
            dry_run,
        } => {
            let mut store = Store::open_exclusive(&root)?;
            let report = gswiki_engine::maintenance::gc(&mut store, keep_days, dry_run)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::Backup { root, to } => {
            // Online: the database snapshot is consistent via SQLite's backup API and the
            // content-addressed artifact files are immutable, so serve may keep running.
            let manifest = gswiki_engine::maintenance::backup(&root, &to)?;
            println!("{}", serde_json::to_string_pretty(&manifest)?);
        }
        Command::Restore {
            from,
            root,
            force,
            yes,
        } => {
            if !yes {
                anyhow::bail!("restore overwrites data; pass --yes to confirm");
            }
            let manifest = gswiki_engine::maintenance::restore(&from, &root, force)?;
            println!("{}", serde_json::to_string_pretty(&manifest)?);
        }
        Command::Footprint { root } => {
            let store = Store::open(&root)?;
            let footprint = gswiki_engine::maintenance::footprint(&store)?;
            println!("{}", serde_json::to_string_pretty(&footprint)?);
        }
        Command::Token { action } => match action {
            TokenAction::Create {
                root,
                label,
                scope,
                expires_days,
            } => {
                let store = Store::open(&root)?;
                let (token, plaintext) =
                    gswiki_engine::access::create_token(&store, &label, &scope, expires_days)?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "token": token,
                        "plaintext": plaintext,
                        "note": "this is the only time the secret is shown"
                    }))?
                );
            }
            TokenAction::List { root } => {
                let store = Store::open(&root)?;
                let tokens = gswiki_engine::access::list_tokens(&store)?;
                println!("{}", serde_json::to_string_pretty(&tokens)?);
            }
            TokenAction::Revoke { root, token_id } => {
                let store = Store::open(&root)?;
                let token = gswiki_engine::access::revoke_token(&store, &token_id)?;
                println!("{}", serde_json::to_string_pretty(&token)?);
            }
        },
        Command::Connector { action } => match action {
            ConnectorAction::Init { harness, lang, out } => {
                let written = write_connector(&harness, &lang, &out)?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "harness": harness,
                        "language": lang,
                        "directory": out.display().to_string(),
                        "written": written,
                        "next": "wire the harness's native events to context/signal/lifecycle in the generated file",
                    }))?
                );
            }
            ConnectorAction::Sdk { lang } => {
                print!("{}", sdk_source(&lang)?);
            }
        },
        Command::JudgeDuplicates {
            root,
            limit,
            dry_run,
        } => {
            let mut store = Store::open(&root)?;
            let config = gswiki_engine::model::load_config(&root)?;
            let registry = gswiki_engine::model::ModelRegistry::build(config, &root);
            let report = gswiki_engine::judge::judge_duplicates(
                &mut store,
                registry.chat.as_deref(),
                limit,
                dry_run,
            )?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::AssetDedupe { root, yes } => {
            let mut store = if yes {
                Store::open_exclusive(&root)?
            } else {
                Store::open_read_only(&root)?
            };
            let report = gswiki_engine::dedupe::dedupe_assets(&mut store, !yes)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::EntityLink {
            root,
            limit,
            dry_run,
        } => {
            // Batch writes take the maintenance writer lock so two entity-link runs
            // cannot both pass the name lookup and create the same concept.
            let mut store = if dry_run {
                Store::open_read_only(&root)?
            } else {
                Store::open_exclusive(&root)?
            };
            let config = gswiki_engine::model::load_config(&root)?;
            let registry = gswiki_engine::model::ModelRegistry::build(config, &root);
            let report = gswiki_engine::entity_link::entity_link(
                &mut store,
                registry.chat.as_deref(),
                registry.embedder.as_deref(),
                limit,
                dry_run,
            )?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::MineRelations {
            root,
            limit,
            dry_run,
            llm,
        } => {
            let mut store = Store::open(&root)?;
            let chat = if llm {
                let config = gswiki_engine::model::load_config(&root)?;
                gswiki_engine::model::ModelRegistry::build(config, &root)
                    .chat
                    .clone()
            } else {
                None
            };
            let extractors = gswiki_engine::mine::extractors_with_llm(chat);
            let report = gswiki_engine::mine::mine(&mut store, &extractors, limit, dry_run)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::EvidenceBackfill {
            root,
            dry_run,
            corroborate,
            legacy,
            palace_db,
        } => {
            let store = Store::open(&root)?;
            let report = if let Some(palace_db) = palace_db {
                gswiki_engine::evidence_backfill::backfill_palace_claims(
                    &store, &palace_db, dry_run,
                )?
            } else if legacy {
                gswiki_engine::evidence_backfill::backfill_legacy_claims(&store, dry_run)?
            } else if corroborate {
                gswiki_engine::evidence_backfill::corroborate_duplicates(&store, dry_run)?
            } else {
                gswiki_engine::backfill_evidence(&store, dry_run)?
            };
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::ImportDocs {
            root,
            path,
            dry_run,
        } => {
            let mut store = Store::open(&root)?;
            let report = gswiki_engine::import_docs(&mut store, &path, dry_run)?;
            // Rebuild the projection so the new bodies are visible to the very next
            // query, instead of after whoever happens to search next.
            if !dry_run {
                gswiki_engine::SearchService::new(&mut store).ensure_index()?;
            }
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::ImportDuplicates { root } => {
            let store = Store::open(&root)?;
            let groups = gswiki_engine::import_docs::duplicate_sections(&store)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "count": groups.len(),
                    "groups": groups,
                    "note": "read-only report; deduplicating imported sections is a separate data decision",
                }))?
            );
        }
        Command::ImportDedupe { root, yes } => {
            let mut store = Store::open(&root)?;
            let report = gswiki_engine::import_docs::dedupe_sections(&mut store, !yes)?;
            if yes && report.failed.is_empty() {
                // Retractions emit canonical events; apply them so search stops
                // surfacing the retired duplicates immediately.
                gswiki_engine::SearchService::new(&mut store).ensure_index()?;
            }
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::ImportPalace { root, source, yes } => {
            let mut store = Store::open(&root)?;
            let report = gswiki_engine::palace::import_palace(&mut store, &source, !yes)?;
            if yes && report.failed.is_empty() {
                gswiki_engine::SearchService::new(&mut store).ensure_index()?;
            }
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::BackupVerify { from } => {
            let verification = gswiki_engine::maintenance::verify_backup(&from)?;
            println!("{}", serde_json::to_string_pretty(&verification)?);
        }
        Command::JobsPrune {
            root,
            older_than_days,
            yes,
        } => {
            let mut store = Store::open(&root)?;
            let report = gswiki_engine::job::prune_terminal(&mut store, older_than_days, !yes)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::Jobs { root, state, limit } => {
            let store = Store::open(&root)?;
            let jobs = gswiki_engine::job::list(&store, limit, state.as_deref())?;
            let stats = gswiki_engine::job::stats(&store)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "count": jobs.len(),
                    "jobs": jobs,
                    "stats": stats,
                }))?
            );
        }
        Command::SkillsImport {
            root,
            harness,
            dry_run,
        } => {
            let store = Store::open(&root)?;
            let mut sources = gswiki_engine::skill::default_sources();
            if let Some(harness) = harness {
                sources.retain(|source| source.harness_id == harness);
            }
            if sources.is_empty() {
                return Err(anyhow::anyhow!("no harness skill directories found"));
            }
            let report = gswiki_engine::skill::import(&store, &sources, dry_run)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "sources": sources.iter().map(|source| serde_json::json!({
                        "harness": source.harness_id,
                        "root": source.root.display().to_string()
                    })).collect::<Vec<_>>(),
                    "dry_run": dry_run,
                    "import": report,
                    "governance": {
                        "per_harness": sources.iter().map(|source| {
                            gswiki_engine::skill::report_for_harness(&store, &source.harness_id)
                        }).collect::<gswiki_engine::Result<Vec<_>>>()?
                    }
                }))?
            );
        }
        Command::SkillsReport { root, harness } => {
            let store = Store::open(&root)?;
            let report = match harness {
                Some(harness) => gswiki_engine::skill::report_for_harness(&store, &harness)?,
                None => gswiki_engine::skill::report(&store)?,
            };
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::SkillsReview {
            root,
            skill_id,
            reviewed_at,
        } => {
            let store = Store::open(&root)?;
            gswiki_engine::skill::declare_review(&store, &skill_id, reviewed_at.as_deref())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&gswiki_engine::skill::state_for(&store, &skill_id)?)?
            );
        }
        Command::SkillsSearch { root, query, limit } => {
            let store = Store::open(&root)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&gswiki_engine::skill::search(
                    &store, &query, limit
                )?)?
            );
        }
        Command::Vectors { root } => {
            let store = Store::open(&root)?;
            let index = gswiki_engine::vector::VectorIndex::new(&store);
            let units = index.rebuild_units()?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "units": units,
                    "coverage": index.coverage()?,
                    "state": gswiki_engine::vector::state(&store, None)?
                }))?
            );
        }
        Command::VectorsBackfill {
            root,
            batch,
            max_batches,
        } => {
            let store = Store::open(&root)?;
            let config = gswiki_engine::model::load_config(&root)?;
            let registry = gswiki_engine::model::ModelRegistry::build(config, &root);
            for warning in &registry.warnings {
                eprintln!("provider warning: {warning}");
            }
            let embedder = registry.embedder.clone().ok_or_else(|| {
                anyhow::anyhow!("no embedding provider configured; run `gswiki settings` first")
            })?;
            let index = gswiki_engine::vector::VectorIndex::new(&store);
            let units = index.rebuild_units()?;
            println!("units rebuilt: {units}");
            let mut total = 0_u64;
            let mut rounds = 0_u32;
            loop {
                let progress = index.backfill(embedder.as_ref(), batch)?;
                total += progress.embedded;
                rounds += 1;
                println!(
                    "batch {rounds}: embedded={} remaining={}",
                    progress.embedded, progress.remaining
                );
                if progress.remaining == 0 || progress.embedded == 0 {
                    break;
                }
                if max_batches > 0 && rounds >= max_batches {
                    println!("stopped after {max_batches} batches (limit)");
                    break;
                }
            }
            if let Some(dim) = Some(embedder.dim()) {
                gswiki_engine::vector::record_index_identity(&store, embedder.model(), dim, total)?;
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "embedded": total,
                    "coverage": index.coverage()?
                }))?
            );
        }
        Command::Ingest { root, path } => {
            let mut store = Store::open(&root)?;
            let files = collect_media_files(&path)?;
            let mut outcomes = Vec::new();
            for file in &files {
                match gswiki_engine::ingest_file(&mut store, file) {
                    Ok(outcome) => outcomes.push(serde_json::json!({
                        "path": file.display().to_string(),
                        "asset_id": outcome.asset.asset_id,
                        "kind": outcome.asset.kind,
                        "bytes": outcome.asset.bytes,
                        "pages": outcome.asset.page_count,
                        "extracted_chars": outcome.extracted_chars,
                        "deduplicated": outcome.deduplicated,
                        "warnings": outcome.warnings
                    })),
                    Err(error) => outcomes.push(serde_json::json!({
                        "path": file.display().to_string(),
                        "error": error.to_string()
                    })),
                }
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "scanned": files.len(),
                    "results": outcomes,
                    "report": gswiki_engine::asset_report(&store)?
                }))?
            );
        }
        Command::Assets { root, kind, limit } => {
            let store = Store::open(&root)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&gswiki_engine::list_assets(
                    &store,
                    kind.as_deref(),
                    limit
                )?)?
            );
        }
        Command::DeriveRelations { root } => {
            let mut store = Store::open(&root)?;
            let report = gswiki_engine::derive_document_relations(&mut store)?;
            let linked = gswiki_engine::derive::link_topic_evidence(&store)?;
            let coverage = gswiki_engine::derivation_report(&store)?;
            let signals = gswiki_engine::rebuild_signals(&mut store)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "derivation": report,
                    "topic_evidence_linked": linked,
                    "coverage": coverage,
                    "signals": signals
                }))?
            );
        }
        Command::RebuildSignals { root } => {
            let mut store = Store::open(&root)?;
            let report = gswiki_engine::rebuild_signals(&mut store)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::Mcp { root, surface } => {
            let mut store = Store::open(&root)?;
            // read/list/write/search work without providers; exec needs them. Attaching
            // the configured ones here is what makes `exec action=agent` runnable over
            // stdio instead of returning "this transport did not attach one".
            let config = gswiki_engine::model::load_config(&root)?;
            let registry = gswiki_engine::model::ModelRegistry::build(config, &root);
            let mut mcp = McpService::new(&mut store)
                .with_embedder(registry.embedder.clone())
                .with_chat(registry.chat.clone());
            if let Some(label) = surface {
                let surface = McpSurface::from_label(&label)
                    .ok_or_else(|| anyhow::anyhow!("unknown MCP surface {label}"))?;
                mcp = mcp.with_surface(surface);
            }
            mcp.run_stdio()?;
        }
        Command::Serve {
            root,
            listen,
            web,
            pid_file,
        } => {
            let addr: std::net::SocketAddr = listen.parse()?;
            // Warm the index before binding the port. A stale index would
            // otherwise rebuild inline inside the first search request.
            {
                let mut store = Store::open(&root)?;
                if let Ok(commit) = SearchService::new(&mut store).ensure_index() {
                    eprintln!("gswiki: search index ready at commit {commit}");
                }
            }
            let mut service = HttpService::new(&root)?;
            if let Some(web) = resolve_web_root(web) {
                service = service.with_web_root(web);
            }
            // Write the pid file from `serve` itself, not only from `up`. A plugin-spawned
            // or manually started service is otherwise invisible to `down` and to the
            // uninstall script, which then cannot stop it.
            let pid_path = pid_file.unwrap_or_else(|| root.join("gswiki.pid"));
            if let Some(parent) = pid_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&pid_path, std::process::id().to_string())?;
            let runtime = tokio::runtime::Runtime::new()?;
            let result = runtime.block_on(service.serve(addr));
            let _ = std::fs::remove_file(&pid_path);
            result?;
        }
        Command::Up {
            root,
            listen,
            web,
            pid_file,
        } => {
            let addr: std::net::SocketAddr = listen.parse()?;
            let health = format!("http://{addr}/api/v1/health");
            if http_health_ok(&health) {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "status": "already_running", "address": addr.to_string()
                    }))?
                );
                return Ok(());
            }
            let pid_path = pid_file.unwrap_or_else(|| root.join("gswiki.pid"));
            let mut command = std::process::Command::new(std::env::current_exe()?);
            command
                .arg("serve")
                .arg("--root")
                .arg(&root)
                .arg("--listen")
                .arg(addr.to_string())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            if let Some(web) = resolve_web_root(web) {
                command.arg("--web").arg(web);
            }
            let child = command.spawn()?;
            std::fs::write(&pid_path, child.id().to_string())?;
            // Startup now pays index rebuild, embedder warm and ranking warm before it
            // reports healthy; a 10s budget made `up` fail on a slow first boot.
            for _ in 0..900 {
                if http_health_ok(&health) {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "status": "started",
                            "pid": child.id(),
                            "address": addr.to_string(),
                            "pid_file": pid_path.to_string_lossy()
                        }))?
                    );
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            anyhow::bail!("service did not become healthy at {health}");
        }
        Command::Status { listen, root } => {
            let addr: std::net::SocketAddr = listen.parse()?;
            let health = format!("http://{addr}/api/v1/health");
            let healthy = http_health_ok(&health);
            let pid = root
                .map(|root| root.join("gswiki.pid"))
                .filter(|path| path.exists())
                .and_then(|path| std::fs::read_to_string(path).ok())
                .and_then(|text| text.trim().parse::<u32>().ok());
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "address": addr.to_string(),
                    "healthy": healthy,
                    "pid": pid
                }))?
            );
            if !healthy {
                std::process::exit(1);
            }
        }
        Command::Down { root, pid_file } => {
            let pid_path = pid_file.unwrap_or_else(|| root.join("gswiki.pid"));
            let pid = std::fs::read_to_string(&pid_path)
                .map_err(|_| anyhow::anyhow!("no pid file at {}", pid_path.display()))?
                .trim()
                .parse::<u32>()?;
            // SIGTERM via kill(2) keeps this dependency-free on Unix hosts.
            let status = std::process::Command::new("kill")
                .arg("-TERM")
                .arg(pid.to_string())
                .status()?;
            let _ = std::fs::remove_file(&pid_path);
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "status": if status.success() { "stopped" } else { "signal_failed" },
                    "pid": pid
                }))?
            );
        }
        Command::AuditStatus { root, operation } => {
            let store = Store::open(root)?;
            let operation = OperationId::from_value(operation).map_err(anyhow::Error::msg)?;
            let manifest = store.load_manifest(&operation)?;
            println!("{}", serde_json::to_string_pretty(&manifest)?);
        }
    }
    Ok(())
}

/// The MSP client sources, embedded so `gswiki connector` works from one binary.
const SDK_PYTHON: &str = include_str!("../../../sdk/python/gswiki_msp.py");
const SDK_TYPESCRIPT: &str = include_str!("../../../sdk/typescript/gswiki_msp.ts");

fn sdk_source(lang: &str) -> anyhow::Result<String> {
    match lang {
        "python" | "py" => Ok(SDK_PYTHON.to_owned()),
        "typescript" | "ts" | "javascript" | "js" => Ok(SDK_TYPESCRIPT.to_owned()),
        other => anyhow::bail!("unsupported language {other}; use python or typescript"),
    }
}

/// Write a connector skeleton plus the SDK next to it.
///
/// The generated file wires the four memory actions to the four harness hooks a
/// typical agent loop already has, so the integration is a matter of moving the
/// calls into the right place rather than writing a protocol implementation.
fn write_connector(
    harness: &str,
    lang: &str,
    out: &std::path::Path,
) -> anyhow::Result<Vec<String>> {
    let (sdk_name, sdk_text, connector_name, connector_text) = match lang {
        "python" | "py" => (
            "gswiki_msp.py",
            SDK_PYTHON,
            "gswiki_connector.py",
            python_connector_template(harness),
        ),
        "typescript" | "ts" | "javascript" | "js" => (
            "gswiki_msp.ts",
            SDK_TYPESCRIPT,
            "gswiki_connector.ts",
            typescript_connector_template(harness),
        ),
        other => anyhow::bail!("unsupported language {other}; use python or typescript"),
    };

    std::fs::create_dir_all(out)?;
    let mut written = Vec::new();
    for (name, content) in [
        (sdk_name, sdk_text),
        (connector_name, connector_text.as_str()),
        ("README.md", connector_readme(harness, lang).as_str()),
    ] {
        let path = out.join(name);
        if path.exists() {
            anyhow::bail!(
                "{} already exists; remove it or choose another directory",
                path.display()
            );
        }
        std::fs::write(&path, content)?;
        written.push(path.display().to_string());
    }
    Ok(written)
}

fn connector_readme(harness: &str, lang: &str) -> String {
    let run_hint = match lang {
        "python" | "py" => "No dependencies. Copy `gswiki_msp.py` next to `gswiki_connector.py` and import it.".to_owned(),
        _ => "No build step and no runtime dependencies. Run the files directly on Node 22.6+, Bun or Deno — Node strips the types at load time.".to_owned(),
    };
    let compile_hint = match lang {
        "python" | "py" => String::new(),
        _ => "\n## Compiling to JavaScript\n\n\
The connector imports `./gswiki_msp.ts`. If your project compiles TypeScript to\n\
JavaScript, either enable `rewriteRelativeImportExtensions` (TypeScript 5.7+) so the\n\
emitted import points at `./gswiki_msp.js`, or change that one specifier by hand.\n\
The import is the only thing that differs between the two setups.\n"
            .to_owned(),
    };
    format!(
        "# GS Wiki connector for `{harness}`\n\n\
{run_hint}\n\n\
## Wiring\n\n\
Four calls, one per harness hook:\n\n\
| Call | Harness hook | Effect |\n|---|---|---|\n\
| `beforeTask(prompt)` | task start / pre-step | returns the memory injection to prepend |\n\
| `afterSuccess(...)` | task finished well | records a reusable approach |\n\
| `afterFailure(...)` | task failed | records the lesson, ideally with the correction |\n\
| `endSession()` | session ends | **settles** the staged observations |\n\n\
`endSession()` is not optional: until it runs, everything recorded stays in the\n\
staging area and is never retrieved again.\n\n\
## Credential\n\n\
Write operations need the local owner token. The SDK looks for `GSWIKI_AUTH_TOKEN`\n\
first, then `<GSWIKI_ROOT>/owner.token`. Read-only use works without one.\n\n\
## Protocol\n\n\
See `docs/MSP.md` in the GS Wiki repository for the full event contract.\n{compile_hint}"
    )
}

fn python_connector_template(harness: &str) -> String {
    format!(
        r#""""GS Wiki memory connector for the {harness} harness.

Wire these four calls into the harness's own loop:

    context()  -> before the agent starts working (its pre-step / task-start hook)
    success()  -> after the agent finished a task successfully
    failure()  -> after the agent failed, ideally with the user's correction
    end_session() -> when the session ends (this is what settles the memory)

The last call matters: without it the observations stay in staging and are never
retrieved again.
"""

from gswiki_msp import GSWiki, GSWikiError


class MemoryConnector:
    def __init__(self, session_id: str = None, agent_id: str = None):
        self.wiki = GSWiki("{harness}")
        if session_id:
            self.wiki.with_session(session_id)
        if agent_id:
            self.wiki.with_agent(agent_id)

    def before_task(self, prompt: str) -> str:
        """Return the memory injection for a prompt, or an empty string."""
        try:
            result = self.wiki.context(prompt)
        except GSWikiError as failure:
            # Memory is an enhancement: never block the agent on it.
            print(f"[gswiki] context unavailable: {{failure}}")
            return ""
        if not result.get("should_inject"):
            return ""
        return result.get("injection", "")

    def after_success(self, task: str, action: str, outcome: str) -> None:
        self._signal("signal.success", task, action, outcome)

    def after_failure(self, task: str, action: str, outcome: str, correction: str = None) -> None:
        self._signal("signal.failure", task, action, outcome, correction)

    def _signal(self, event, task, action, outcome, correction=None):
        try:
            payload = {{"task": task, "action": action, "result": outcome}}
            if correction:
                payload["correction"] = correction
            self.wiki.send(event, payload)
        except GSWikiError as failure:
            print(f"[gswiki] signal not recorded: {{failure}}")

    def end_session(self) -> None:
        """Settle the staged observations into knowledge objects."""
        try:
            self.wiki.end_session()
        except GSWikiError as failure:
            print(f"[gswiki] session not settled: {{failure}}")
"#
    )
}

fn typescript_connector_template(harness: &str) -> String {
    format!(
        r#"/** GS Wiki memory connector for the {harness} harness.
 *
 * Wire these four calls into the harness's own loop:
 *
 *   context()    -> before the agent starts working (its pre-step / task-start hook)
 *   success()    -> after the agent finished a task successfully
 *   failure()    -> after the agent failed, ideally with the user's correction
 *   endSession() -> when the session ends (this is what settles the memory)
 *
 * The last call matters: without it the observations stay in staging and are never
 * retrieved again.
 */

import {{ GSWiki, GSWikiError }} from "./gswiki_msp.ts";

export class MemoryConnector {{
  private readonly wiki: GSWiki;

  constructor(sessionId?: string, agentId?: string) {{
    this.wiki = new GSWiki("{harness}");
    if (sessionId) this.wiki.withSession(sessionId);
    if (agentId) this.wiki.withAgent(agentId);
  }}

  /** Return the memory injection for a prompt, or an empty string. */
  async beforeTask(prompt: string): Promise<string> {{
    try {{
      const result = await this.wiki.context(prompt);
      if (!result.should_inject) return "";
      return result.injection ?? "";
    }} catch (failure) {{
      // Memory is an enhancement: never block the agent on it.
      console.error(`[gswiki] context unavailable: ${{failure}}`);
      return "";
    }}
  }}

  async afterSuccess(task: string, action: string, outcome: string): Promise<void> {{
    await this.signal("signal.success", task, action, outcome);
  }}

  async afterFailure(
    task: string,
    action: string,
    outcome: string,
    correction?: string,
  ): Promise<void> {{
    await this.signal("signal.failure", task, action, outcome, correction);
  }}

  private async signal(
    event: string,
    task: string,
    action: string,
    outcome: string,
    correction?: string,
  ): Promise<void> {{
    try {{
      const payload: Record<string, unknown> = {{ task, action, result: outcome }};
      if (correction) payload.correction = correction;
      await this.wiki.send(event, payload);
    }} catch (failure) {{
      console.error(`[gswiki] signal not recorded: ${{failure}}`);
    }}
  }}

  /** Settle the staged observations into knowledge objects. */
  async endSession(): Promise<void> {{
    try {{
      await this.wiki.endSession();
    }} catch (failure) {{
      console.error(`[gswiki] session not settled: ${{failure}}`);
    }}
  }}
}}
"#
    )
}

fn organize_publish(publish: bool, dry_run: bool) -> bool {
    // [修改内容→影响范围→验证方式] No flag is dry-run and --dry-run wins;
    // covered by pure Clap parsing tests for all four flag combinations.
    publish && !dry_run
}

fn organize_policy(
    publish: bool,
    dry_run: bool,
    allow_destructive: bool,
) -> gswiki_engine::PublishPolicy {
    let policy = gswiki_engine::PublishPolicy::from_options(
        Some(organize_publish(publish, dry_run)),
        Some(allow_destructive),
    );
    if policy.publish {
        policy.with_reviewer("cli:local")
    } else {
        policy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn organize_publish_from(arguments: &[&str]) -> bool {
        let cli = Cli::try_parse_from(arguments).unwrap();
        match cli.command {
            Command::Organize {
                publish, dry_run, ..
            } => organize_publish(publish, dry_run),
            _ => panic!("expected organize command"),
        }
    }

    fn organize_policy_from(arguments: &[&str]) -> gswiki_engine::PublishPolicy {
        let cli = Cli::try_parse_from(arguments).unwrap();
        match cli.command {
            Command::Organize {
                publish,
                dry_run,
                allow_destructive,
                ..
            } => organize_policy(publish, dry_run, allow_destructive),
            _ => panic!("expected organize command"),
        }
    }

    #[test]
    fn organize_without_flags_is_dry_run() {
        assert!(!organize_publish_from(&[
            "gswiki",
            "organize",
            "--root",
            "/tmp/organize-test",
        ]));
    }

    #[test]
    fn organize_publish_flag_opts_in() {
        assert!(organize_publish_from(&[
            "gswiki",
            "organize",
            "--root",
            "/tmp/organize-test",
            "--publish",
        ]));
    }

    #[test]
    fn organize_dry_run_remains_supported() {
        assert!(!organize_publish_from(&[
            "gswiki",
            "organize",
            "--root",
            "/tmp/organize-test",
            "--dry-run",
        ]));
    }

    #[test]
    fn organize_dry_run_wins_over_publish() {
        assert!(!organize_publish_from(&[
            "gswiki",
            "organize",
            "--root",
            "/tmp/organize-test",
            "--publish",
            "--dry-run",
        ]));
    }

    #[test]
    fn organize_publish_binds_the_local_cli_reviewer() {
        let policy = organize_policy_from(&[
            "gswiki",
            "organize",
            "--root",
            "/tmp/organize-test",
            "--publish",
        ]);

        assert!(policy.publish);
        assert_eq!(policy.reviewer.as_deref(), Some("cli:local"));
    }

    #[test]
    fn organize_dry_run_leaves_the_reviewer_unset() {
        let policy = organize_policy_from(&["gswiki", "organize", "--root", "/tmp/organize-test"]);

        assert!(!policy.publish);
        assert_eq!(policy.reviewer, None);
    }

    #[test]
    fn mcp_surface_flag_accepts_agent_native_and_rejects_unknown() {
        assert!(Cli::try_parse_from([
            "gswiki",
            "mcp",
            "--root",
            "/tmp/mcp-surface-test",
            "--surface",
            "agent-native",
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "gswiki",
            "mcp",
            "--root",
            "/tmp/mcp-surface-test",
            "--surface",
            "bogus",
        ])
        .is_err());
        assert!(Cli::try_parse_from(["gswiki", "mcp", "--root", "/tmp/mcp-surface-test"]).is_ok());
    }
}
