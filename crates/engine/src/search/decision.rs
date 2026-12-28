use super::*;

#[derive(Debug)]
pub(super) struct PersistedDecision {
    pub(super) snapshot_id: SnapshotId,
    pub(super) query_hash: String,
    pub(super) fusion_root: ArtifactRef,
    pub(super) chain: SearchChain,
}

pub(super) fn decision_conflict() -> EngineError {
    EngineError::InvalidState("DecisionConflict".into())
}

pub(crate) fn decision_attribution_error() -> EngineError {
    EngineError::InvalidData("memory event is not attributable to the supplied decision".into())
}

pub(super) fn validate_decision_scope(
    chain: &SearchChain,
    event_scope: &MemoryScope,
) -> Result<()> {
    let Some(expected) = &chain.memory_scope else {
        // Legacy unscoped decisions retain their original attribution semantics.
        return Ok(());
    };
    let actual = MemoryScope::new(event_scope.scope_type, &event_scope.scope_id)?;
    if expected != &actual {
        return Err(decision_attribution_error());
    }
    Ok(())
}

pub(super) fn load_decision_record_on_connection(
    connection: &rusqlite::Connection,
    decision_id: &DecisionId,
) -> Result<PersistedDecision> {
    let row = connection
        .query_row(
            "SELECT snapshot_id,query_hash,original_operation_id,fusion_root_json,chain_json
             FROM canonical_recall_decision WHERE decision_id=?1",
            [decision_id.as_str()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| EngineError::NotFound("retained recall decision".into()))?;
    let snapshot_id = SnapshotId::from_value(row.0).map_err(|_| decision_conflict())?;
    let original_operation_id = OperationId::from_value(row.2).map_err(|_| decision_conflict())?;
    let fusion_root: ArtifactRef = serde_json::from_str(&row.3).map_err(|_| decision_conflict())?;
    let chain: SearchChain = serde_json::from_str(&row.4).map_err(|_| decision_conflict())?;
    let storage_key = chain_storage_key(&chain)?;
    if chain.snapshot_id != snapshot_id
        || storage_key != row.1
        || chain.original_operation_id != original_operation_id
        || chain.fusion_root.hash != fusion_root.hash
        || decision_id_for_chain(&chain)? != *decision_id
    {
        return Err(decision_conflict());
    }
    Ok(PersistedDecision {
        snapshot_id,
        query_hash: row.1,
        fusion_root,
        chain,
    })
}

#[derive(Debug)]
pub(super) struct ExposureEvidence {
    pub(super) decision: PersistedDecision,
    pub(super) run_slice: KnowledgeSlice,
    pub(super) fused: Vec<FusedCandidate>,
}

pub(super) fn artifact_attachments(
    connection: &rusqlite::Connection,
    operation_id: &OperationId,
) -> Result<Vec<ArtifactRef>> {
    let mut statement = connection.prepare(
        "SELECT artifact_id,hash,bytes,media_type FROM audit_artifacts
         WHERE operation_id=?1 AND kind='fusion_root'",
    )?;
    let rows = statement.query_map([operation_id.as_str()], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    let mut attachments = Vec::new();
    for row in rows {
        let (artifact_id, hash, bytes, media_type) = row?;
        attachments.push(ArtifactRef {
            artifact_id: ArtifactId::from_value(artifact_id).map_err(EngineError::InvalidData)?,
            hash: ContentHash::from_value(hash).map_err(EngineError::InvalidData)?,
            bytes: u64::try_from(bytes)
                .map_err(|_| EngineError::InvalidData("negative fusion artifact size".into()))?,
            media_type,
        });
    }
    Ok(attachments)
}

pub(super) fn load_exposure_evidence(
    artifacts: &ArtifactStore,
    connection: &rusqlite::Connection,
    decision_id: &str,
    operation_id: &str,
) -> Result<ExposureEvidence> {
    (|| {
        let decision_id = DecisionId::from_value(decision_id).map_err(EngineError::InvalidData)?;
        let operation_id =
            OperationId::from_value(operation_id).map_err(EngineError::InvalidData)?;
        let decision = load_decision_record_on_connection(connection, &decision_id)?;
        let current_attachments = artifact_attachments(connection, &operation_id)?;
        if !current_attachments.contains(&decision.fusion_root) {
            return Err(decision_attribution_error());
        }
        let (snapshot_id, query_hash, slice_json) = connection
            .query_row(
                "SELECT snapshot_id,query_hash,slice_json FROM canonical_search_run
                 WHERE operation_id=?1",
                [operation_id.as_str()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(decision_attribution_error)?;
        if snapshot_id != decision.snapshot_id.as_str() || query_hash != decision.query_hash {
            return Err(decision_attribution_error());
        }
        let run_slice: KnowledgeSlice = serde_json::from_str(&slice_json)?;
        if run_slice.operation_id != operation_id || run_slice.snapshot_id != decision.snapshot_id {
            return Err(decision_attribution_error());
        }
        let fused: Vec<FusedCandidate> =
            serde_json::from_slice(&artifacts.get(&decision.fusion_root)?)?;
        Ok(ExposureEvidence {
            decision,
            run_slice,
            fused,
        })
    })()
    .map_err(|_| decision_attribution_error())
}

/// Long-term membership uses the decision's own artifact. Original operation ids
/// remain provenance only because audit retention may remove their attachments.
pub(crate) fn validate_decision_member(
    artifacts: &ArtifactStore,
    connection: &rusqlite::Connection,
    decision_id: &str,
    knowledge_id: &str,
    revision_id: &str,
    event_scope: &MemoryScope,
) -> Result<()> {
    (|| {
        let decision_id = DecisionId::from_value(decision_id).map_err(EngineError::InvalidData)?;
        let decision = load_decision_record_on_connection(connection, &decision_id)?;
        validate_decision_scope(&decision.chain, event_scope)?;
        let fused: Vec<FusedCandidate> =
            serde_json::from_slice(&artifacts.get(&decision.fusion_root)?)?;
        if fused.iter().any(|candidate| {
            candidate.knowledge_id.as_str() == knowledge_id
                && candidate.revision_id.as_str() == revision_id
        }) {
            Ok(())
        } else {
            Err(decision_attribution_error())
        }
    })()
    .map_err(|_| decision_attribution_error())
}

/// Validate that an event names an item on the persisted final page, not merely
/// a candidate hidden elsewhere in the full fusion artifact.
pub(crate) fn validate_decision_exposure(
    artifacts: &ArtifactStore,
    connection: &rusqlite::Connection,
    decision_id: &str,
    operation_id: &str,
    knowledge_id: &str,
    revision_id: &str,
    event_scope: &MemoryScope,
) -> Result<()> {
    validate_decision_exposures_batch(
        artifacts,
        connection,
        decision_id,
        operation_id,
        &[(knowledge_id.to_owned(), revision_id.to_owned())],
        event_scope,
    )
}

/// Batch variant of `validate_decision_exposure`: loads the decision and fusion
/// artifact ONCE and validates all `(knowledge_id, revision_id)` pairs against them
/// in memory. Prevents N-per-card JSON/artifact re-parses while inside a write lock.
pub(crate) fn validate_decision_exposures_batch(
    artifacts: &ArtifactStore,
    connection: &rusqlite::Connection,
    decision_id: &str,
    operation_id: &str,
    items: &[(String, String)],
    event_scope: &MemoryScope,
) -> Result<()> {
    let evidence = load_exposure_evidence(artifacts, connection, decision_id, operation_id)?;
    validate_decision_scope(&evidence.decision.chain, event_scope)?;
    let fused_set: std::collections::HashSet<(&str, &str)> = evidence
        .fused
        .iter()
        .map(|candidate| {
            (
                candidate.knowledge_id.as_str(),
                candidate.revision_id.as_str(),
            )
        })
        .collect();
    let slice_set: std::collections::HashSet<(&str, &str)> = evidence
        .run_slice
        .items
        .iter()
        .map(|item| (item.knowledge_id.as_str(), item.revision_id.as_str()))
        .collect();
    for (knowledge_id, revision_id) in items {
        if !slice_set.contains(&(knowledge_id.as_str(), revision_id.as_str()))
            || !fused_set.contains(&(knowledge_id.as_str(), revision_id.as_str()))
        {
            return Err(decision_attribution_error());
        }
    }
    Ok(())
}

/// A typed SearchOutcome must describe exactly the page persisted under its own
/// operation. Re-fetching a page creates a new operation and therefore a new
/// exposure id; replaying the same SearchOutcome remains idempotent.
pub(crate) fn validate_search_outcome_exposure(
    artifacts: &ArtifactStore,
    connection: &rusqlite::Connection,
    outcome: &SearchOutcome,
    event_scope: &MemoryScope,
) -> Result<()> {
    let decision_id = outcome
        .decision_id
        .as_ref()
        .ok_or_else(decision_attribution_error)?;
    let evidence = load_exposure_evidence(
        artifacts,
        connection,
        decision_id.as_str(),
        outcome.operation_id.as_str(),
    )?;
    let epoch_matches = match chain_format(&evidence.decision.chain)? {
        // A pre-epoch v2 SearchOutcome has no field to compare; its chain format
        // already proves the legacy zero-epoch identity.
        ChainFormat::V2 => outcome.rank_state_epoch.unwrap_or(0) == 0,
        ChainFormat::V3 | ChainFormat::V4 => {
            outcome.rank_state_epoch == Some(chain_epoch(&evidence.decision.chain))
        }
    };
    if outcome.snapshot_id != evidence.decision.snapshot_id
        || outcome.fusion_root.hash != evidence.decision.fusion_root.hash
        || outcome.memory_scope != evidence.decision.chain.memory_scope
        || !epoch_matches
    {
        return Err(decision_attribution_error());
    }
    validate_decision_scope(&evidence.decision.chain, event_scope)?;
    let outcome_items: Vec<_> = outcome
        .slice
        .items
        .iter()
        .map(|item| (&item.knowledge_id, &item.revision_id))
        .collect();
    let run_items: Vec<_> = evidence
        .run_slice
        .items
        .iter()
        .map(|item| (&item.knowledge_id, &item.revision_id))
        .collect();
    if outcome_items != run_items {
        return Err(decision_attribution_error());
    }
    for item in &outcome.slice.items {
        if !evidence.fused.iter().any(|candidate| {
            candidate.knowledge_id == item.knowledge_id && candidate.revision_id == item.revision_id
        }) {
            return Err(decision_attribution_error());
        }
    }
    Ok(())
}

pub(super) fn candidate_record(
    occurrence_id: String,
    id: &str,
    revision: &str,
    route: &str,
    score: f64,
    rank: usize,
) -> Result<CandidateRecord> {
    Ok(CandidateRecord {
        occurrence_id,
        knowledge_id: KnowledgeId::from_value(id).map_err(EngineError::InvalidData)?,
        revision_id: Some(RevisionId::from_value(revision).map_err(EngineError::InvalidData)?),
        route: route.into(),
        score_bits: score.to_bits(),
        rank: rank as u32,
        status: CandidateStatus::Emitted,
        reason: None,
        parent_occurrence_id: None,
    })
}

pub(super) fn stage(
    name: &str,
    sequence: u32,
    input_count: u64,
    output_count: u64,
    rejected_count: u64,
    artifact_hash: Option<String>,
) -> StageSummary {
    StageSummary {
        stage: name.into(),
        sequence,
        input_count,
        output_count,
        rejected_count,
        artifact_hash,
    }
}

pub(super) fn batch_recall_statuses(
    store: &Store,
    scope: &MemoryScope,
    ids: &[String],
) -> Result<BTreeMap<String, RecallStatus>> {
    let mut statuses = BTreeMap::new();
    for chunk in ids.chunks(400) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT knowledge_id,recall_status FROM canonical_memory_access_state
             WHERE scope_type=?1 AND scope_id=?2 AND knowledge_id IN ({placeholders})"
        );
        let mut values: Vec<Box<dyn rusqlite::ToSql>> = vec![
            Box::new(scope.scope_type.as_str()),
            Box::new(scope.scope_id.clone()),
        ];
        values.extend(
            chunk
                .iter()
                .cloned()
                .map(|id| Box::new(id) as Box<dyn rusqlite::ToSql>),
        );
        let params: Vec<&dyn rusqlite::ToSql> = values.iter().map(|value| value.as_ref()).collect();
        let mut statement = store.connection().prepare(&sql)?;
        let rows = statement.query_map(params.as_slice(), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, status) = row?;
            statuses.insert(id, RecallStatus::parse(&status)?);
        }
    }
    Ok(statuses)
}

pub(super) fn paginate(
    store: &Store,
    chain: &SearchChain,
    query: &QuerySpec,
    operation_id: &OperationId,
    offset: u64,
) -> Result<(KnowledgeSlice, EvidenceSet)> {
    let offset = usize::try_from(offset)
        .map_err(|_| EngineError::InvalidData("cursor offset exceeds platform".into()))?;
    if offset > chain.fused.len() {
        return Err(EngineError::InvalidData(
            "cursor offset exceeds result count".into(),
        ));
    }
    let documents: BTreeMap<_, _> = chain
        .documents
        .iter()
        .map(|document| (document.knowledge_id.clone(), document))
        .collect();
    let byte_budget = query
        .budget
        .max_bytes
        .min(u64::from(query.budget.max_tokens_estimate) * 4) as usize;
    // One batch lookup for the page instead of a query per item.
    let page_ids: Vec<String> = chain
        .fused
        .iter()
        .skip(offset)
        .take(query.budget.max_items as usize)
        .map(|candidate| candidate.knowledge_id.as_str().to_owned())
        .collect();
    let integrity = crate::integrity::batch_integrity(store, &page_ids)?;
    let domains = crate::domain::batch_domains(store, &page_ids)?;
    let current_recall_statuses = match &chain.memory_scope {
        Some(scope) => batch_recall_statuses(store, scope, &page_ids)?,
        None => BTreeMap::new(),
    };
    let mut end = offset;
    let mut items = Vec::new();
    let mut budget_items = Vec::new();
    let mut slice = KnowledgeSlice {
        slice_id: format!(
            "slice_{}",
            ContentHash::from_bytes(operation_id.to_string().as_bytes()).hex_suffix()
        ),
        operation_id: operation_id.clone(),
        snapshot_id: chain.snapshot_id.clone(),
        items: vec![],
        selected_relations: vec![],
        coverage: SliceCoverage {
            returned: 0,
            omitted: 0,
            complete: false,
            truncation_reason: None,
        },
        next_cursor: None,
    };
    while end < chain.fused.len() && items.len() < query.budget.max_items as usize {
        let candidate = &chain.fused[end];
        let document = documents
            .get(&candidate.knowledge_id)
            .ok_or_else(|| EngineError::InvalidData("candidate missing document".into()))?;
        let base_guidance = guidance_for(
            integrity
                .get(candidate.knowledge_id.as_str())
                .map(|(grounding, _)| grounding.as_str()),
            integrity
                .get(candidate.knowledge_id.as_str())
                .map(|(_, usability)| *usability),
        );
        let current_status = chain.memory_scope.as_ref().map(|_| {
            current_recall_statuses
                .get(candidate.knowledge_id.as_str())
                .copied()
                .unwrap_or(RecallStatus::Active)
                .as_str()
                .to_owned()
        });
        let original_status = chain.memory_scope.as_ref().map(|_| {
            chain
                .decision_recall_statuses
                .as_ref()
                .and_then(|statuses| statuses.get(candidate.knowledge_id.as_str()))
                .cloned()
                .unwrap_or_else(|| "active".into())
        });
        let item = KnowledgeItem {
            knowledge_id: candidate.knowledge_id.clone(),
            revision_id: candidate.revision_id.clone(),
            kind: match document.kind.as_str() {
                "concept" => gswiki_domain::KnowledgeKind::Concept,
                "topic" => gswiki_domain::KnowledgeKind::Topic,
                _ => gswiki_domain::KnowledgeKind::Assertion,
            },
            title: document.title.clone(),
            summary: clip(&document.summary, 512),
            grounding: integrity
                .get(candidate.knowledge_id.as_str())
                .map(|(grounding, _)| grounding.clone()),
            usability: integrity
                .get(candidate.knowledge_id.as_str())
                .map(|(_, usability)| *usability),
            relevance: Some(candidate.relevance),
            direct_relevance: Some(candidate.direct_relevance),
            match_routes: candidate.match_routes.clone(),
            domains: domains
                .get(candidate.knowledge_id.as_str())
                .cloned()
                .unwrap_or_default(),
            recall_status: current_status.clone(),
            guidance: Some(guidance_with_recall_status(
                base_guidance.clone(),
                current_status.as_deref(),
            )),
        };
        let mut budget_item = item.clone();
        budget_item.recall_status = original_status.clone();
        budget_item.guidance = Some(guidance_with_recall_status(
            base_guidance,
            original_status.as_deref(),
        ));
        items.push(item);
        budget_items.push(budget_item);
        end += 1;
        slice.items = items.clone();
        slice.next_cursor = next_cursor(chain, end)?;
        // Page packing is pinned to decision-time annotations. Current retire/restore
        // labels never move an already-issued cursor's item boundaries.
        if serde_json::to_vec(&budget_items)?.len() > byte_budget {
            items.pop();
            budget_items.pop();
            end -= 1;
            if items.is_empty() {
                return Err(EngineError::InvalidData(
                    "byte/token budget is too small for one complete item".into(),
                ));
            }
            break;
        }
    }
    slice.items = items;
    slice.next_cursor = next_cursor(chain, end)?;
    let mut budget_slice = slice.clone();
    budget_slice.items = budget_items;
    if serde_json::to_vec(&budget_slice)?.len() > byte_budget {
        return Err(EngineError::InvalidData(
            "cursor exceeds byte budget".into(),
        ));
    }
    slice.coverage = SliceCoverage {
        returned: slice.items.len() as u32,
        omitted: (chain.fused.len() - end) as u64,
        complete: end == chain.fused.len(),
        truncation_reason: (end < chain.fused.len()).then(|| "page_budget".into()),
    };
    Ok((
        slice,
        EvidenceSet {
            operation_id: operation_id.clone(),
            snapshot_id: chain.snapshot_id.clone(),
            links: vec![],
            omitted: 0,
        },
    ))
}

pub(super) fn next_cursor(chain: &SearchChain, end: usize) -> Result<Option<String>> {
    if end == chain.fused.len() {
        return Ok(None);
    }
    Ok(Some(encode_cursor(&SearchCursor {
        snapshot_id: chain.snapshot_id.clone(),
        query_hash: chain.query_hash.clone(),
        offset: end as u64,
        decision_id: Some(decision_id_for_chain(chain)?),
        chain_key: chain.chain_key.clone(),
        format_version: chain.format_version,
        memory_scope: chain.memory_scope.clone(),
    })?))
}
