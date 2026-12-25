//! 异步任务端点：创建、查询、取消与事件流。

use super::*;

/// Execute a claimed job. Handlers are idempotent where the underlying engine is
/// (maintenance/projection are rebuilds; eval appends a run row).
pub(super) fn execute_job(
    pool: &std::sync::Arc<StorePool>,
    root: &std::path::Path,
    models: &std::sync::Arc<std::sync::RwLock<std::sync::Arc<gswiki_engine::model::ModelRegistry>>>,
    job: &gswiki_engine::job::Job,
) -> gswiki_engine::Result<Value> {
    let _ = root;
    match job.kind.as_str() {
        "maintain" => {
            let mut store = pool.writer();
            let consolidation = gswiki_engine::consolidate(&mut store, false)?;
            let documents = gswiki_engine::rebuild_document_projection(&mut store)?;
            let derivation = gswiki_engine::derive_document_relations(&mut store)?;
            let signals = gswiki_engine::rebuild_signals(&mut store)?;
            let index_commit = gswiki_engine::SearchService::new(&mut store).ensure_index()?;
            Ok(json!({
                "consolidation": consolidation,
                "reading_projection": documents,
                "derivation": derivation,
                "signals": signals,
                "index_commit": index_commit,
            }))
        }
        "reproject" => {
            let mut store = pool.writer();
            let documents = gswiki_engine::rebuild_document_projection(&mut store)?;
            let derivation = gswiki_engine::derive_document_relations(&mut store)?;
            let signals = gswiki_engine::rebuild_signals(&mut store)?;
            let index_commit = gswiki_engine::SearchService::new(&mut store).ensure_index()?;
            Ok(json!({
                "reading_projection": documents,
                "derivation": derivation,
                "signals": signals,
                "index_commit": index_commit,
            }))
        }
        "vectors.rebuild" => {
            let mut store = pool.writer();
            let embedded = gswiki_engine::SearchService::new(&mut store).refresh_vectors()?;
            Ok(json!({"embedded": embedded}))
        }
        "agent.run" => {
            let registry = models.read().map(|value| value.clone()).map_err(|_| {
                gswiki_engine::EngineError::InvalidState("model registry lock poisoned".into())
            })?;
            let Some(chat) = registry.chat.clone() else {
                return Err(gswiki_engine::EngineError::InvalidState(
                    "no LLM provider configured; set one in the settings panel first".into(),
                ));
            };
            let task_name = job
                .params
                .get("task")
                .and_then(Value::as_str)
                .unwrap_or("relations");
            let task = gswiki_engine::AgentTask::parse(task_name)?;
            let budget = gswiki_engine::TaskBudget {
                max_calls: job
                    .params
                    .get("max_calls")
                    .and_then(Value::as_u64)
                    .unwrap_or(20) as u32,
                max_tokens: job
                    .params
                    .get("max_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(200_000),
                max_seconds: job
                    .params
                    .get("max_seconds")
                    .and_then(Value::as_u64)
                    .unwrap_or(600),
            };
            let limit = job.params.get("limit").and_then(Value::as_u64).unwrap_or(8) as u32;
            let mut store = pool.writer();
            let summary =
                gswiki_engine::run_agent_task(&mut store, chat.as_ref(), task, budget, limit)?;
            serde_json::to_value(summary)
                .map_err(|error| gswiki_engine::EngineError::InvalidData(error.to_string()))
        }
        "organize.publish" => {
            let publish = job.params.get("publish").and_then(Value::as_bool);
            let binding = {
                let store = pool.reader();
                gswiki_engine::job::reviewer_binding(&store, &job.job_id)?
            };
            let reviewer = match (binding, publish) {
                (Some(reviewer), _) => Some(reviewer),
                (None, Some(false)) => None,
                (None, _) => {
                    return Err(gswiki_engine::EngineError::InvalidState(
                        "organize.publish job reviewer binding is missing; legacy jobs require explicit publish=false for dry-run".into(),
                    ))
                }
            };
            let registry = models.read().map(|value| value.clone()).map_err(|_| {
                gswiki_engine::EngineError::InvalidState("model registry lock poisoned".into())
            })?;
            let Some(chat) = registry.chat.clone() else {
                return Err(gswiki_engine::EngineError::InvalidState(
                    "no LLM provider configured; set one in the settings panel first".into(),
                ));
            };
            let task_names: Vec<String> = job
                .params
                .get("tasks")
                .and_then(Value::as_array)
                .map(|values| {
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_else(|| vec!["relations".into(), "summaries".into()]);
            let mut tasks = Vec::new();
            for name in &task_names {
                tasks.push(gswiki_engine::AgentTask::parse(name)?);
            }
            let budget = gswiki_engine::TaskBudget {
                max_calls: job
                    .params
                    .get("max_calls")
                    .and_then(Value::as_u64)
                    .unwrap_or(12) as u32,
                max_tokens: job
                    .params
                    .get("max_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(160_000),
                max_seconds: job
                    .params
                    .get("max_seconds")
                    .and_then(Value::as_u64)
                    .unwrap_or(420),
            };
            // [修改内容→影响范围→验证方式] Only the durable creator binding may
            // authorize publishing; direct legacy/forged parameter tests cover this.
            let mut policy = gswiki_engine::PublishPolicy::from_options(
                publish,
                job.params.get("allow_destructive").and_then(Value::as_bool),
            );
            if let Some(reviewer) = reviewer {
                policy = policy.with_reviewer(reviewer);
            }
            let limit = job.params.get("limit").and_then(Value::as_u64).unwrap_or(5) as u32;
            let mut store = pool.writer();
            let summary = gswiki_engine::organize_knowledge(
                &mut store,
                chat.as_ref(),
                &tasks,
                budget,
                limit,
                policy,
            )?;
            serde_json::to_value(summary)
                .map_err(|error| gswiki_engine::EngineError::InvalidData(error.to_string()))
        }
        "eval.run" => {
            let registry = models.read().map(|value| value.clone()).map_err(|_| {
                gswiki_engine::EngineError::InvalidState("model registry lock poisoned".into())
            })?;
            let embedder = registry.embedder.clone();
            let split = job
                .params
                .get("split")
                .and_then(Value::as_str)
                .unwrap_or(gswiki_engine::eval::FROZEN_SPLIT)
                .to_owned();
            let limit = job
                .params
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(200) as u32;
            let mut store = pool.writer();
            let channel = gswiki_engine::eval::channel_name(&store, embedder.is_some());
            let ranker = gswiki_engine::Ranker::from_env();
            let variant = format!("{channel}-{}", ranker.as_str());
            let metrics = gswiki_engine::eval::run_evaluation(
                &mut store,
                embedder.as_ref().map(|value| value.as_ref()),
                &variant,
                &split,
                limit,
            )?;
            serde_json::to_value(metrics)
                .map_err(|error| gswiki_engine::EngineError::InvalidData(error.to_string()))
        }
        "documents.import" => run_documents_import(pool, job),
        "demo.load" => run_demo_load(pool, job),
        other => Err(gswiki_engine::EngineError::InvalidData(format!(
            "unknown job kind `{other}`"
        ))),
    }
}

pub(super) const MAX_IMPORT_TEXT_BYTES: usize = 256 * 1024;
const IMPORT_STAGES: [&str; 4] = ["parse", "evidence", "index", "searchable"];

fn cancelled_error() -> EngineError {
    EngineError::InvalidState("job cancelled; refusing to publish imported content".into())
}

fn ensure_not_cancelled(
    store: &Store,
    job_id: &str,
    cached_flag: bool,
) -> gswiki_engine::Result<()> {
    if cached_flag
        || gswiki_engine::job::get(store, job_id)?
            .map(|job| job.cancel_requested)
            .unwrap_or(false)
    {
        return Err(cancelled_error());
    }
    Ok(())
}

fn record_stage_progress(
    pool: &StorePool,
    job_id: &str,
    stage: &str,
    completed: u32,
    label: &str,
) -> gswiki_engine::Result<()> {
    let progress = json!({
        "stage": stage,
        "completed": completed,
        "total": 4,
        "label": label,
    });
    let store = pool.writer();
    gswiki_engine::job::set_progress(&store, job_id, &progress.to_string())
}

pub(super) fn safe_import_title(filename: &str) -> String {
    let base = std::path::Path::new(filename)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("document.md");
    let stem = base.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(base);
    let mapped: String = stem
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '#' | '[' | ']' | '\\' | '/') {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let collapsed = mapped.split_whitespace().collect::<Vec<_>>().join(" ");
    let title: String = collapsed.chars().take(80).collect();
    if title.is_empty() {
        "导入文档".to_owned()
    } else {
        title
    }
}

pub(super) fn validate_import_text(text: &str) -> gswiki_engine::Result<()> {
    if text.trim().is_empty() {
        return Err(EngineError::InvalidData(
            "import text must not be empty".into(),
        ));
    }
    if text.len() > MAX_IMPORT_TEXT_BYTES {
        return Err(EngineError::InvalidData(
            "import text exceeds the 256KB limit".into(),
        ));
    }
    Ok(())
}

/// Write `# <safe title>\n\n<body>` under `<store_root>/imports/items/<key>.md`.
/// Returns `(root, file_name, relative_name, title)` for the shared import root.
pub(super) fn prepare_import_markdown(
    store_root: &std::path::Path,
    filename: &str,
    text: &str,
    import_key: Option<&str>,
) -> gswiki_engine::Result<(std::path::PathBuf, String, String)> {
    validate_import_text(text)?;
    let title = safe_import_title(filename);
    let material = match import_key.map(str::trim).filter(|key| !key.is_empty()) {
        Some(key) => format!("import_key\0{key}"),
        None => format!("content\0{filename}\0{text}"),
    };
    let file_name = format!("{}.md", &gswiki_engine::job::import_digest(&material)[..24]);
    let root = store_root.join("imports").join("items");
    std::fs::create_dir_all(&root)?;
    std::fs::write(root.join(&file_name), format!("# {title}\n\n{text}"))?;
    Ok((root, file_name, title))
}

fn content_hash_of(body: &str) -> String {
    format!("sha256:{}", gswiki_engine::job::import_digest(body))
}

fn query_hint_from(text: &str, fallback: &str) -> String {
    for token in text.split(|ch: char| !ch.is_alphanumeric()) {
        let count = token.chars().count();
        if count >= 4 {
            return token.chars().take(12).collect();
        }
    }
    let compact: String = text
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .take(12)
        .collect();
    if compact.chars().count() >= 3 {
        compact
    } else {
        fallback.chars().take(12).collect()
    }
}

fn section_ids_for_source(store: &Store, relative: &str) -> gswiki_engine::Result<Vec<String>> {
    let mut statement = store.connection().prepare(
        "SELECT knowledge_id FROM canonical_imported_section
         WHERE source_path=?1 ORDER BY imported_at ASC, knowledge_id ASC",
    )?;
    let rows = statement.query_map([relative], |row| row.get::<_, String>(0))?;
    let mut ids: Vec<String> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    ids.dedup();
    Ok(ids)
}

/// Publish a body shorter than `split_sections`'s 40-char minimum, mirroring
/// `import_docs` section identity, breadcrumb and idempotent update rules.
fn publish_short_section(
    store: &mut Store,
    relative: &str,
    heading: &str,
    body: &str,
) -> gswiki_engine::Result<(String, &'static str)> {
    use gswiki_domain::{
        AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ValidInterval,
    };
    let body = body.trim();
    let hash = content_hash_of(body);
    let claim_text = format!("[{relative} > {heading}]\n{body}");
    let payload = CanonicalPayload::Assertion(AssertionPayload {
        form: AssertionForm::Claim,
        claim_text: Some(claim_text.clone()),
        relation: None,
        valid: ValidInterval::unknown(),
    });
    let current: Option<(String, String)> = store
        .connection()
        .query_row(
            "SELECT knowledge_id, content_hash FROM canonical_imported_section
             WHERE source_path=?1 AND heading=?2
             ORDER BY imported_at DESC LIMIT 1",
            rusqlite::params![relative, heading],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok();
    let now = chrono::Utc::now().to_rfc3339();
    if let Some((existing_id, existing_hash)) = current {
        if existing_hash == hash {
            return Ok((existing_id, "skipped"));
        }
        let knowledge_id =
            KnowledgeId::from_value(existing_id.clone()).map_err(EngineError::InvalidData)?;
        let head = gswiki_engine::CanonicalEngine::new(store)
            .load(&knowledge_id)
            .ok();
        let already_current = head.as_ref().map(|object| {
            matches!(
                &object.payload,
                CanonicalPayload::Assertion(assertion)
                    if assertion.claim_text.as_deref() == Some(claim_text.as_str())
            )
        });
        if already_current != Some(true) {
            let expected = head
                .as_ref()
                .and_then(|object| object.head_revision.clone());
            let update_key =
                content_hash_of(&format!("{relative}|{heading}|{existing_hash}->{hash}"));
            let control = gswiki_engine::CommandControl::new("import-docs", "update", &update_key);
            gswiki_engine::CanonicalEngine::new(store).publish(
                knowledge_id.clone(),
                payload,
                expected,
                control,
            )?;
        }
        store.connection().execute(
            "UPDATE canonical_imported_section
             SET content=?2, content_hash=?3, imported_at=?4 WHERE knowledge_id=?1",
            rusqlite::params![knowledge_id.as_str(), body, hash, now],
        )?;
        return Ok((existing_id, "updated"));
    }

    let section_key = content_hash_of(&format!("{relative}|{heading}|{hash}"));
    let derived = gswiki_engine::job::import_digest(&section_key);
    let knowledge_id = KnowledgeId::from_value(format!("kno_{}", &derived[..24]))
        .map_err(EngineError::InvalidData)?;
    let control = gswiki_engine::CommandControl::new("import-docs", "publish", &section_key);
    gswiki_engine::CanonicalEngine::new(store).publish(
        knowledge_id.clone(),
        payload,
        None,
        control,
    )?;
    store.connection().execute(
        "INSERT OR REPLACE INTO canonical_imported_section(
            knowledge_id, source_path, heading, content, content_hash, imported_at
         ) VALUES (?1,?2,?3,?4,?5,?6)",
        rusqlite::params![knowledge_id.as_str(), relative, heading, body, hash, now],
    )?;
    Ok((knowledge_id.as_str().to_owned(), "inserted"))
}

fn verify_searchable(
    pool: &StorePool,
    query: &str,
    expected_ids: &[String],
) -> gswiki_engine::Result<()> {
    let mut store = pool.writer();
    let mut service = gswiki_engine::SearchService::new(&mut store);
    let outcome = service.search(QuerySpec::for_text(query, 20))?;
    let hit = outcome.slice.items.iter().any(|item| {
        expected_ids
            .iter()
            .any(|id| item.knowledge_id.as_str() == id.as_str())
    });
    if hit {
        Ok(())
    } else {
        Err(EngineError::InvalidState(format!(
            "imported knowledge not found by search query `{query}`"
        )))
    }
}

fn run_documents_import(
    pool: &StorePool,
    job: &gswiki_engine::job::Job,
) -> gswiki_engine::Result<Value> {
    let filename = job
        .params
        .get("filename")
        .and_then(Value::as_str)
        .unwrap_or("document.md");
    let text = job.params.get("text").and_then(Value::as_str).unwrap_or("");
    let import_key = job.params.get("import_key").and_then(Value::as_str);

    let (items_root, file_name, title) = {
        let store = pool.writer();
        ensure_not_cancelled(&store, &job.job_id, job.cancel_requested)?;
        prepare_import_markdown(store.root(), filename, text, import_key)?
    };
    let relative = file_name.clone();
    record_stage_progress(pool, &job.job_id, "parse", 1, "解析文档")?;

    let (knowledge_ids, inserted, updated, skipped, query_hint) = {
        let mut store = pool.writer();
        ensure_not_cancelled(&store, &job.job_id, job.cancel_requested)?;
        let before: Vec<(String, String)> = {
            let mut stmt = store.connection().prepare(
                "SELECT heading, content_hash FROM canonical_imported_section WHERE source_path=?1",
            )?;
            let rows = stmt.query_map([&relative], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        gswiki_engine::import_docs(&mut store, &items_root, false)?;
        let sections = gswiki_engine::import_docs::split_sections(&std::fs::read_to_string(
            items_root.join(&file_name),
        )?);
        let (mut inserted, mut updated, mut skipped) = (0_u64, 0_u64, 0_u64);
        if sections.is_empty() {
            let (_, outcome) = publish_short_section(&mut store, &relative, &title, text)?;
            match outcome {
                "inserted" => inserted += 1,
                "updated" => updated += 1,
                _ => skipped += 1,
            }
        } else {
            for section in &sections {
                let hash = content_hash_of(&section.body);
                match before.iter().find(|(h, _)| h == &section.heading) {
                    Some((_, old_hash)) if old_hash == &hash => skipped += 1,
                    Some(_) => updated += 1,
                    None => inserted += 1,
                }
            }
        }
        let ids = section_ids_for_source(&store, &relative)?;
        let hint = query_hint_from(text, &title);
        (ids, inserted, updated, skipped, hint)
    };
    if knowledge_ids.is_empty() {
        return Err(EngineError::InvalidData(
            "import produced no knowledge sections".into(),
        ));
    }
    record_stage_progress(pool, &job.job_id, "evidence", 2, "写入证据")?;

    {
        let mut store = pool.writer();
        ensure_not_cancelled(&store, &job.job_id, job.cancel_requested)?;
        gswiki_engine::SearchService::new(&mut store).rebuild_index()?;
    }
    record_stage_progress(pool, &job.job_id, "index", 3, "构建索引")?;

    verify_searchable(pool, &query_hint, &knowledge_ids)?;
    record_stage_progress(pool, &job.job_id, "searchable", 4, "验证可检索")?;

    Ok(json!({
        "source_kind": "real",
        "files_imported": 1,
        "sections_inserted": inserted,
        "sections_updated": updated,
        "sections_skipped": skipped,
        "knowledge_ids": knowledge_ids,
        "stages": IMPORT_STAGES,
        "first_knowledge_id": knowledge_ids.first(),
        "query_hint": query_hint,
    }))
}

fn run_demo_load(pool: &StorePool, job: &gswiki_engine::job::Job) -> gswiki_engine::Result<Value> {
    let query_hint = "前缀缓存稳定性";
    let docs = [
        (
            "01-prefix-cache.md",
            "# 合成示例：前缀缓存稳定性\n\n合成示例说明：前缀缓存稳定性取决于系统提示词前部内容是否保持不变，固定角色说明与静态规则放在开头，可以显著提升缓存命中率并降低推理成本。\n",
        ),
        (
            "02-cache-invalidations.md",
            "# 合成示例：缓存失效边界\n\n合成示例说明：频繁变动的时间戳与随机请求标识会让前缀在很早期就发生分叉，因此动态数值应当集中到末尾，并采用区间描述减少缓存失效次数。\n",
        ),
        (
            "03-observability.md",
            "# 合成示例：命中率观测指标\n\n合成示例说明：观测缓存效果时需要同时记录复用令牌数、总输入令牌数与每轮延迟分布，避免只看单次命中而忽略长会话中的真实节省比例。\n",
        ),
    ];

    let root = {
        let store = pool.writer();
        ensure_not_cancelled(&store, &job.job_id, job.cancel_requested)?;
        let root = store.root().join("imports").join("demo-synthetic");
        std::fs::create_dir_all(&root)?;
        for (name, content) in docs {
            std::fs::write(root.join(name), content)?;
        }
        root
    };
    record_stage_progress(pool, &job.job_id, "parse", 1, "解析示例")?;

    let (inserted, updated, skipped, files_imported) = {
        let mut store = pool.writer();
        ensure_not_cancelled(&store, &job.job_id, job.cancel_requested)?;
        let report = gswiki_engine::import_docs(&mut store, &root, false)?;
        (
            report.sections_inserted,
            report.sections_updated,
            report.sections_skipped,
            report.files_imported,
        )
    };
    record_stage_progress(pool, &job.job_id, "evidence", 2, "写入示例证据")?;

    let knowledge_ids: Vec<String> = {
        let store = pool.writer();
        let mut stmt = store.connection().prepare(
            "SELECT DISTINCT knowledge_id FROM canonical_imported_section
             WHERE source_path IN (?1, ?2, ?3) ORDER BY knowledge_id",
        )?;
        let rows = stmt.query_map(
            rusqlite::params![
                "01-prefix-cache.md",
                "02-cache-invalidations.md",
                "03-observability.md"
            ],
            |row| row.get::<_, String>(0),
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if knowledge_ids.is_empty() {
        return Err(EngineError::InvalidState(
            "demo.load did not create any knowledge objects".into(),
        ));
    }
    {
        let mut store = pool.writer();
        ensure_not_cancelled(&store, &job.job_id, job.cancel_requested)?;
        gswiki_engine::SearchService::new(&mut store).rebuild_index()?;
    }
    record_stage_progress(pool, &job.job_id, "index", 3, "构建索引")?;

    verify_searchable(pool, query_hint, &knowledge_ids)?;
    record_stage_progress(pool, &job.job_id, "searchable", 4, "验证可检索")?;

    Ok(json!({
        "source_kind": "synthetic",
        "files_imported": files_imported,
        "sections_inserted": inserted,
        "sections_updated": updated,
        "sections_skipped": skipped,
        "knowledge_ids": knowledge_ids,
        "stages": IMPORT_STAGES,
        "first_knowledge_id": knowledge_ids.first(),
        "query_hint": query_hint,
    }))
}

#[derive(Debug, Deserialize)]
pub(super) struct JobCreateRequest {
    kind: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Deserialize)]
pub(super) struct JobsQuery {
    limit: Option<u32>,
    state: Option<String>,
}

pub(super) async fn job_create(
    State(service): State<HttpService>,
    Extension(principal): Extension<Principal>,
    Json(request): Json<JobCreateRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let mut request = request;
    let bind_reviewer = request.kind == "organize.publish";
    let reviewer = bind_reviewer.then(|| principal.actor());
    if bind_reviewer {
        if request.params.is_null() {
            request.params = json!({});
        }
        let params = request.params.as_object_mut().ok_or_else(|| {
            self::error(
                StatusCode::BAD_REQUEST,
                EngineError::InvalidData("organize.publish params must be an object".into()),
            )
        })?;
        params.remove("reviewer");
    }
    let owner = match &principal {
        Principal::Local { owner, .. } => {
            if *owner {
                "local".to_owned()
            } else {
                "local-readonly".to_owned()
            }
        }
        Principal::Remote { token_id, .. } => format!("token:{token_id}"),
    };
    let job = service
        .write(move |store| {
            let job = gswiki_engine::job::enqueue(store, &request.kind, request.params, &owner)
                .map_err(search_error)?;
            if let Some(reviewer) = reviewer {
                if let Err(error) = gswiki_engine::job::bind_reviewer(store, &job.job_id, &reviewer)
                {
                    gswiki_engine::job::request_cancel(store, &job.job_id).map_err(search_error)?;
                    return Err(search_error(error));
                }
            }
            Ok(job)
        })
        .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::to_value(job).unwrap_or(Value::Null)),
    ))
}

pub(super) async fn jobs_list(
    State(service): State<HttpService>,
    Query(query): Query<JobsQuery>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let jobs =
                gswiki_engine::job::list(store, query.limit.unwrap_or(30), query.state.as_deref())
                    .map_err(search_error)?;
            let stats = gswiki_engine::job::stats(store).map_err(search_error)?;
            Ok(Json(
                json!({"count": jobs.len(), "jobs": jobs, "stats": stats}),
            ))
        })
        .await
}

pub(super) async fn job_detail(
    State(service): State<HttpService>,
    AxumPath(job_id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let job = gswiki_engine::job::get(store, &job_id).map_err(search_error)?;
            match job {
                Some(job) => Ok(Json(serde_json::to_value(job).unwrap_or(Value::Null))),
                None => Err(self::error(
                    StatusCode::NOT_FOUND,
                    gswiki_engine::EngineError::NotFound(format!("job {job_id}")),
                )),
            }
        })
        .await
}

pub(super) async fn job_cancel(
    State(service): State<HttpService>,
    AxumPath(job_id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    let job = service
        .write(move |store| {
            gswiki_engine::job::request_cancel(store, &job_id).map_err(search_error)
        })
        .await?;
    Ok(Json(serde_json::to_value(job).unwrap_or(Value::Null)))
}

/// Server-sent events for one job. Polling remains the portable contract (SSE cannot
/// carry the bearer token on a remote deployment); this is for the local UI and operators.
pub(super) async fn job_events(
    State(service): State<HttpService>,
    AxumPath(job_id): AxumPath<String>,
) -> ApiResult<Sse<impl Stream<Item = std::result::Result<Event, std::convert::Infallible>>>> {
    let id = job_id.clone();
    let existing = service
        .read(move |store| gswiki_engine::job::get(store, &id).map_err(search_error))
        .await?;
    if existing.is_none() {
        return Err(self::error(
            StatusCode::NOT_FOUND,
            gswiki_engine::EngineError::NotFound(format!("job {job_id}")),
        ));
    }
    let pool = service.pool.clone();
    let stream = futures_util::stream::unfold(
        (0_u32, None::<String>, false),
        move |(attempt, last_snapshot, done)| {
            let pool = pool.clone();
            let job_id = job_id.clone();
            async move {
                if done || attempt > 3_600 {
                    return None;
                }
                if attempt > 0 {
                    tokio::time::sleep(Duration::from_millis(1_000)).await;
                }
                let job = {
                    let store = pool.reader();
                    gswiki_engine::job::get(&store, &job_id).ok().flatten()
                };
                let job = job?;
                let terminal = matches!(job.state.as_str(), "succeeded" | "failed" | "cancelled");
                let snapshot = format!(
                    "{}|{}|{}",
                    job.state,
                    job.progress.clone().unwrap_or_default(),
                    job.error.clone().unwrap_or_default()
                );
                if last_snapshot.as_deref() == Some(snapshot.as_str()) {
                    return Some((
                        Ok(Event::default().comment("keepalive")),
                        (attempt + 1, last_snapshot, terminal),
                    ));
                }
                let data = serde_json::to_string(&job).unwrap_or_default();
                Some((
                    Ok(Event::default().event("job").data(data)),
                    (attempt + 1, Some(snapshot), terminal),
                ))
            }
        },
    );
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gswiki_engine::model::{Chat, ChatMessage};

    struct NoChat;

    impl Chat for NoChat {
        fn complete(
            &self,
            _messages: &[ChatMessage],
            _max_tokens: u32,
        ) -> gswiki_engine::Result<String> {
            panic!("an empty task list must not call the model")
        }

        fn model(&self) -> &str {
            "no-chat"
        }
    }

    fn principal(token_id: &str) -> Principal {
        Principal::from_token(&gswiki_engine::access::AccessToken {
            token_id: token_id.into(),
            label: "test".into(),
            scopes: vec!["admin".into()],
            created_at: "2026-01-01T00:00:00Z".into(),
            expires_at: None,
            last_used_at: None,
            revoked_at: None,
        })
    }

    fn models(
        root: &std::path::Path,
    ) -> Arc<std::sync::RwLock<Arc<gswiki_engine::model::ModelRegistry>>> {
        let mut registry = gswiki_engine::model::ModelRegistry::build(
            gswiki_engine::model::ModelConfig::default(),
            root,
        );
        registry.chat = Some(Arc::new(NoChat));
        Arc::new(std::sync::RwLock::new(Arc::new(registry)))
    }

    fn organize_job(job_id: &str, params: Value) -> gswiki_engine::job::Job {
        gswiki_engine::job::Job {
            job_id: job_id.into(),
            kind: "organize.publish".into(),
            state: gswiki_engine::job::RUNNING.into(),
            owner: "token:legacy".into(),
            params,
            result: None,
            error: None,
            progress: None,
            attempts: 1,
            cancel_requested: false,
            created_at: "2026-01-01T00:00:00Z".into(),
            started_at: None,
            finished_at: None,
        }
    }

    fn insert_reviewer_binding(store: &Store, job_id: &str, actor: &str) {
        store
            .connection()
            .execute(
                "INSERT INTO command_intent(
                     command_id,kind,state,detail_json,created_at,updated_at
                 ) VALUES (?1,'job.reviewer','applied',?2,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
                rusqlite::params![
                    format!("job.reviewer:{job_id}"),
                    serde_json::to_string(&json!({
                        "version": 1,
                        "job_id": job_id,
                        "actor": actor,
                    }))
                    .unwrap()
                ],
            )
            .unwrap();
    }

    #[tokio::test]
    async fn job_create_binds_the_principal_and_ignores_params_reviewer() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();

        let (_, Json(job)) = job_create(
            State(service.clone()),
            Extension(principal("author")),
            Json(JobCreateRequest {
                kind: "organize.publish".into(),
                params: json!({"publish": true, "reviewer": "   ", "tasks": []}),
            }),
        )
        .await
        .unwrap();

        assert!(job["params"].get("reviewer").is_none());
        assert_eq!(job["owner"], "token:author");
        let job_id = job["job_id"].as_str().unwrap();
        let store = service.pool.reader();
        let (kind, state, detail): (String, String, String) = store
            .connection()
            .query_row(
                "SELECT kind,state,detail_json FROM command_intent WHERE command_id=?1",
                [format!("job.reviewer:{job_id}")],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(kind, "job.reviewer");
        assert_eq!(state, "applied");
        let detail: Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(detail["job_id"], job_id);
        assert_eq!(detail["actor"], "remote:author");
        drop(store);

        let job: gswiki_engine::job::Job = serde_json::from_value(job).unwrap();
        let result = execute_job(
            &service.pool,
            directory.path(),
            &models(directory.path()),
            &job,
        )
        .unwrap();
        assert_eq!(result["publishing"], true);
    }

    #[test]
    fn legacy_execute_job_rejects_a_forged_params_reviewer() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let job = organize_job(
            "job_legacy_forged",
            json!({"publish": true, "reviewer": "remote:forged", "tasks": []}),
        );

        let error = execute_job(
            &service.pool,
            directory.path(),
            &models(directory.path()),
            &job,
        )
        .unwrap_err();

        assert!(error.to_string().contains("binding"), "{error}");
    }

    #[test]
    fn legacy_execute_job_rejects_missing_and_null_publish() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();

        for (job_id, params) in [
            (
                "job_legacy_missing",
                json!({"reviewer": "remote:forged", "tasks": []}),
            ),
            (
                "job_legacy_null",
                json!({"publish": null, "reviewer": "remote:forged", "tasks": []}),
            ),
        ] {
            let job = organize_job(job_id, params);
            let error = execute_job(
                &service.pool,
                directory.path(),
                &models(directory.path()),
                &job,
            )
            .unwrap_err();
            assert!(error.to_string().contains("binding"), "{error}");
        }
    }

    #[test]
    fn legacy_execute_job_allows_only_explicit_false_for_dry_run() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let job = organize_job(
            "job_legacy_dry_run",
            json!({"publish": false, "reviewer": "remote:forged", "tasks": []}),
        );

        let result = execute_job(
            &service.pool,
            directory.path(),
            &models(directory.path()),
            &job,
        )
        .unwrap();

        assert_eq!(result["publishing"], false);
    }

    #[test]
    fn bound_execute_job_supports_explicit_dry_run() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let job = organize_job(
            "job_bound_dry_run",
            json!({"publish": false, "reviewer": "remote:forged", "tasks": []}),
        );
        insert_reviewer_binding(&service.pool.writer(), &job.job_id, "remote:author");

        let result = execute_job(
            &service.pool,
            directory.path(),
            &models(directory.path()),
            &job,
        )
        .unwrap();

        assert_eq!(result["publishing"], false);
    }

    #[test]
    fn blank_reviewer_binding_fails_closed_even_for_dry_run() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let job = organize_job(
            "job_blank_binding",
            json!({"publish": false, "reviewer": "remote:forged", "tasks": []}),
        );
        insert_reviewer_binding(&service.pool.writer(), &job.job_id, "   ");

        let error = execute_job(
            &service.pool,
            directory.path(),
            &models(directory.path()),
            &job,
        )
        .unwrap_err();

        assert!(error.to_string().contains("reviewer"), "{error}");
    }

    #[tokio::test]
    async fn job_create_cancels_the_job_when_reviewer_binding_fails() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        service
            .pool
            .writer()
            .connection()
            .execute(
                "CREATE TRIGGER reject_job_reviewer_binding
                 BEFORE INSERT ON command_intent WHEN NEW.kind='job.reviewer'
                 BEGIN SELECT RAISE(ABORT,'reviewer binding rejected'); END",
                [],
            )
            .unwrap();

        let error = job_create(
            State(service.clone()),
            Extension(principal("author")),
            Json(JobCreateRequest {
                kind: "organize.publish".into(),
                params: json!({"publish": true, "tasks": []}),
            }),
        )
        .await
        .unwrap_err();
        assert!(
            error.1.to_string().contains("reviewer binding"),
            "{error:?}"
        );

        let store = service.pool.reader();
        let (state, cancel_requested): (String, i64) = store
            .connection()
            .query_row(
                "SELECT state,cancel_requested FROM canonical_job",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "cancelled");
        assert_eq!(cancel_requested, 1);
    }

    fn run_claimed(
        service: &HttpService,
        root: &std::path::Path,
        kind: &str,
        params: Value,
    ) -> (Value, Value) {
        let (job, final_progress) = {
            let mut store = service.pool.writer();
            let queued = gswiki_engine::job::enqueue(&store, kind, params, "job-test").unwrap();
            let claimed = gswiki_engine::job::claim_next(&mut store, "test-worker")
                .unwrap()
                .unwrap();
            assert_eq!(claimed.job_id, queued.job_id);
            drop(store);
            let result = execute_job(&service.pool, root, &models(root), &claimed).unwrap();
            let progress_text =
                gswiki_engine::job::get(&service.pool.reader(), &job_id_of(&claimed))
                    .unwrap()
                    .unwrap()
                    .progress;
            let progress: Value = serde_json::from_str(&progress_text.unwrap()).unwrap();
            let mut store = service.pool.writer();
            gswiki_engine::job::complete(&mut store, &claimed.job_id, result.clone()).unwrap();
            (result, progress)
        };
        (job, final_progress)
    }

    fn job_id_of(job: &gswiki_engine::job::Job) -> String {
        job.job_id.clone()
    }

    fn knowledge_object_count(service: &HttpService) -> i64 {
        service
            .pool
            .reader()
            .connection()
            .query_row("SELECT COUNT(*) FROM knowledge_object", [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    #[test]
    fn documents_import_is_idempotent_and_same_filename_does_not_clobber() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let text_a = "星舰遥测校准甲组通过低轨道热循环验证，遥测链路保持低抖动与稳定吞吐，适合写入知识库供后续检索核对。";
        let text_b = "彗星轨道修正乙组完成深空脉冲标定，姿态控制误差收敛在安全阈值以内，形成独立的数据记录用于比对。";

        let (first, progress) = run_claimed(
            &service,
            directory.path(),
            "documents.import",
            json!({"filename": "same-name.md", "text": text_a}),
        );
        assert_eq!(first["source_kind"], "real");
        assert_eq!(first["files_imported"], 1);
        assert_eq!(first["sections_inserted"], 1);
        assert_eq!(
            first["stages"],
            json!(["parse", "evidence", "index", "searchable"])
        );
        assert_eq!(progress["stage"], "searchable");
        assert_eq!(progress["completed"], 4);
        assert_eq!(progress["total"], 4);
        let first_id = first["first_knowledge_id"].as_str().unwrap().to_owned();
        assert!(first_id.starts_with("kno_"));
        let count_after_first = knowledge_object_count(&service);

        let (second, _) = run_claimed(
            &service,
            directory.path(),
            "documents.import",
            json!({"filename": "same-name.md", "text": text_a}),
        );
        assert_eq!(second["sections_skipped"], 1);
        assert_eq!(second["sections_inserted"], 0);
        assert_eq!(second["first_knowledge_id"], first_id);
        assert_eq!(knowledge_object_count(&service), count_after_first);

        // Same user filename, different content without import_key: must not overwrite.
        let (third, _) = run_claimed(
            &service,
            directory.path(),
            "documents.import",
            json!({"filename": "same-name.md", "text": text_b}),
        );
        assert_ne!(third["first_knowledge_id"], first_id);
        let store = service.pool.reader();
        let content_a: String = store
            .connection()
            .query_row(
                "SELECT content FROM canonical_imported_section WHERE knowledge_id=?1",
                [&first_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(content_a.contains("星舰遥测校准甲组"));
        drop(store);

        // With import_key, replaying the same key updates the same object in place.
        let (key_first, _) = run_claimed(
            &service,
            directory.path(),
            "documents.import",
            json!({"filename": "notes.md", "text": text_a, "import_key": "doc-alpha"}),
        );
        let key_id = key_first["first_knowledge_id"].as_str().unwrap().to_owned();
        let edited =
            "星舰遥测校准甲组完成修订版高温复测，新增帆板展开锁定时间窗口参数说明与维护注意事项。";
        let (key_second, _) = run_claimed(
            &service,
            directory.path(),
            "documents.import",
            json!({"filename": "notes.md", "text": edited, "import_key": "doc-alpha"}),
        );
        assert_eq!(key_second["sections_updated"], 1);
        assert_eq!(key_second["first_knowledge_id"], key_id);

        // Search after index finds imported objects via query_hint.
        let mut writer = service.pool.writer();
        let outcome = gswiki_engine::SearchService::new(&mut writer)
            .search(QuerySpec::for_text(
                first["query_hint"].as_str().unwrap(),
                10,
            ))
            .unwrap();
        assert!(outcome
            .slice
            .items
            .iter()
            .any(|item| item.knowledge_id.as_str() == first_id));
    }

    #[test]
    fn documents_import_short_text_is_searchable() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let (result, _) = run_claimed(
            &service,
            directory.path(),
            "documents.import",
            json!({"filename": "tiny.md", "text": "磁暴预警灯独语"}),
        );
        let id = result["first_knowledge_id"].as_str().unwrap().to_owned();
        let mut writer = service.pool.writer();
        let outcome = gswiki_engine::SearchService::new(&mut writer)
            .search(QuerySpec::for_text("磁暴预警灯", 10))
            .unwrap();
        assert!(outcome
            .slice
            .items
            .iter()
            .any(|item| item.knowledge_id.as_str() == id));
    }

    #[test]
    fn demo_load_is_idempotent_synthetic_and_searchable() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let (first, _) = run_claimed(&service, directory.path(), "demo.load", json!({}));
        assert_eq!(first["source_kind"], "synthetic");
        assert_eq!(first["query_hint"], "前缀缓存稳定性");
        assert!(first["knowledge_ids"].as_array().unwrap().len() >= 2);
        let count_after_first = knowledge_object_count(&service);

        let (second, _) = run_claimed(&service, directory.path(), "demo.load", json!({}));
        assert_eq!(second["source_kind"], "synthetic");
        assert_eq!(second["sections_inserted"], 0);
        assert!(second["sections_skipped"].as_u64().unwrap() >= 2);
        assert_eq!(knowledge_object_count(&service), count_after_first);

        let mut writer = service.pool.writer();
        let outcome = gswiki_engine::SearchService::new(&mut writer)
            .search(QuerySpec::for_text("前缀缓存稳定性", 10))
            .unwrap();
        assert!(!outcome.slice.items.is_empty());
    }

    #[test]
    fn documents_import_rejects_bad_input_and_cancelled_jobs() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        for params in [
            json!({"filename": "a.md", "text": "   "}),
            json!({"filename": "a.md", "text": "x".repeat(256 * 1024 + 1)}),
        ] {
            let (job_id, claimed) = {
                let mut store = service.pool.writer();
                let job =
                    gswiki_engine::job::enqueue(&store, "documents.import", params, "cancel-test")
                        .unwrap();
                let claimed = gswiki_engine::job::claim_next(&mut store, "worker")
                    .unwrap()
                    .unwrap();
                (job.job_id, claimed)
            };
            let error = execute_job(
                &service.pool,
                directory.path(),
                &models(directory.path()),
                &claimed,
            )
            .unwrap_err();
            assert!(error.to_string().contains("text"), "{error}");
            let mut store = service.pool.writer();
            gswiki_engine::job::fail(&mut store, &job_id, "expected").unwrap();
        }

        let claimed = {
            let mut store = service.pool.writer();
            gswiki_engine::job::enqueue(
                &store,
                "documents.import",
                json!({"filename": "cancelled.md", "text": "取消后不应发布这条导入正文内容，长度必须超过四十个字符才算普通段落哦。"}),
                "cancel-test-2",
            )
            .unwrap();
            let claimed = gswiki_engine::job::claim_next(&mut store, "worker")
                .unwrap()
                .unwrap();
            gswiki_engine::job::request_cancel(&mut store, &claimed.job_id).unwrap();
            claimed
        };
        assert!(execute_job(
            &service.pool,
            directory.path(),
            &models(directory.path()),
            &claimed,
        )
        .is_err());
        let count: i64 = service
            .pool
            .reader()
            .connection()
            .query_row("SELECT COUNT(*) FROM canonical_imported_section", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn legacy_publish_job_without_reviewer_fails_closed() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let job = organize_job("job_legacy", json!({"publish": true, "tasks": []}));

        let error = execute_job(
            &service.pool,
            directory.path(),
            &models(directory.path()),
            &job,
        )
        .unwrap_err();

        assert!(error.to_string().contains("binding"), "{error}");
    }
}
