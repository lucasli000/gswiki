use super::*;

/// Bump whenever retrieval or ranking logic changes.
///
/// Cached chains are keyed by query hash, so without this a scoring change keeps
/// serving the previous ordering for every already-seen query — the fix looks
/// broken until the cache is cleared by hand. 13 split the ranker into two selectable
/// branches, so chains written by the old code must not be served to either one. 14
/// normalised the activation cue before it meets the spread term. 15 added the fusion
/// ranker and put the index version and embedder identity into the hash. 16 stopped
/// clamping the relevance multipliers in fusion; only the six dimensions are bounded.
/// 17 widened the dimension band so an unsupported claim is actually demoted. 20 retains
/// raw RRF relevance and route provenance alongside the final ranker score. 21 separates
/// direct-only RRF from indirect LIKE/graph contributions for automatic-injection gates.
pub(super) const RANKING_VERSION: u32 = 21;

/// Reported in evaluation manifests so two runs can be compared only when the ranking
/// algorithm is the same.
pub fn ranking_version() -> u32 {
    RANKING_VERSION
}

/// Retrieval parameters that are part of the ranking contract, exposed so the
/// capabilities document describes the bounds the engine actually uses.
pub fn retrieval_params() -> serde_json::Value {
    serde_json::json!({
        "ranking_version": RANKING_VERSION,
        "index_version": INDEX_VERSION,
        "dimension_window": DIMENSION_WINDOW,
        "graph_candidates_per_hop": MAX_GRAPH_CANDIDATES,
        "replay_threshold": REBUILD_PENDING_THRESHOLD,
        "fusion_band": {"floor": FUSION_FLOOR, "ceil": FUSION_CEIL},
    })
}

/// Bump when index *content* derivation changes (title rules, search text shape).
/// Without this, a reindex is a no-op whenever the object commit is unchanged. 11
/// because the incremental outbox path now derives title/summary from the typed payload
/// (it used to store empty strings), so rows written by it must be rebuilt. 12 removed
/// the duplicated breadcrumb/section heading from searchable claim text.
pub(super) const INDEX_VERSION: &str = "13";

pub(super) fn query_hash(
    query: &QuerySpec,
    ranker: Ranker,
    embedder: Option<&str>,
) -> Result<ContentHash> {
    Ok(ContentHash::from_bytes(&serde_json::to_vec(&json!({
        "ranking": RANKING_VERSION,
        // The ranker changes the order, so a chain cached under one must not be reused by
        // the other; without this the A/B comparison would silently read one ranker twice.
        "ranker": ranker.as_str(),
        // Index content is derived, not covered by `canonical_commit`: rebuilding the
        // projection must invalidate cached chains or a fixed title keeps coming back stale.
        "index": INDEX_VERSION,
        "embedder": embedder,
        // Ablation changes the order, so a cached chain must not cross variants.
        "ablation": ablation_description(),
        "text": query.text, "as_of_recorded": query.as_of_recorded,
        "valid_at": query.valid_at, "relation_allowlist": query.relation_allowlist,
        "max_depth": query.max_depth, "budget": query.budget, "detail": query.detail,
    }))?))
}

pub(super) fn request_hash_for_scope(
    static_hash: &ContentHash,
    scope: Option<&MemoryScope>,
) -> Result<ContentHash> {
    match scope {
        Some(scope) => Ok(ContentHash::from_bytes(&serde_json::to_vec(&(
            static_hash.as_str(),
            scope,
        ))?)),
        None => Ok(static_hash.clone()),
    }
}

pub(super) fn chain_key_for_scope(
    request_hash: &ContentHash,
    scope: Option<&MemoryScope>,
    epoch: u64,
) -> Result<ContentHash> {
    Ok(ContentHash::from_bytes(&serde_json::to_vec(&(
        request_hash.as_str(),
        scope,
        epoch,
    ))?))
}

pub(super) fn chain_key_for_generation(
    request_hash: &ContentHash,
    scope: Option<&MemoryScope>,
    generation: u64,
    activation_ranked_at: Option<chrono::DateTime<Utc>>,
) -> Result<ContentHash> {
    match activation_ranked_at {
        Some(ranked_at) => Ok(ContentHash::from_bytes(&serde_json::to_vec(&(
            request_hash.as_str(),
            scope,
            generation,
            ranked_at.to_rfc3339(),
        ))?)),
        None => chain_key_for_scope(request_hash, scope, generation),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChainFormat {
    V2,
    V3,
    V4,
}

pub(super) fn chain_format(chain: &SearchChain) -> Result<ChainFormat> {
    match chain.format_version {
        None if chain.chain_key.is_none()
            && chain.rank_state_epoch.is_none()
            && chain.memory_scope.is_none()
            && chain.ranked_at.is_none() =>
        {
            Ok(ChainFormat::V2)
        }
        Some(SCOPED_CHAIN_FORMAT_VERSION)
            if chain.chain_key.is_some()
                && chain.rank_state_epoch.is_some()
                && chain.ranked_at.is_none() =>
        {
            if let Some(scope) = &chain.memory_scope {
                let normalized = MemoryScope::new(scope.scope_type, &scope.scope_id)?;
                if normalized != *scope {
                    return Err(decision_conflict());
                }
            }
            Ok(ChainFormat::V3)
        }
        Some(GENERATION_CHAIN_FORMAT_VERSION)
            if chain.chain_key.is_some() && chain.rank_state_epoch.is_some() =>
        {
            if let Some(scope) = &chain.memory_scope {
                let normalized = MemoryScope::new(scope.scope_type, &scope.scope_id)?;
                if normalized != *scope {
                    return Err(decision_conflict());
                }
            }
            Ok(ChainFormat::V4)
        }
        _ => Err(decision_conflict()),
    }
}

pub(super) fn chain_storage_key(chain: &SearchChain) -> Result<String> {
    match chain_format(chain)? {
        ChainFormat::V2 => Ok(chain.query_hash.clone()),
        ChainFormat::V3 | ChainFormat::V4 => chain.chain_key.clone().ok_or_else(decision_conflict),
    }
}

pub(super) fn validate_chain_storage_key(chain: &SearchChain, expected: &str) -> Result<()> {
    if chain_storage_key(chain)? != expected {
        return Err(decision_conflict());
    }
    Ok(())
}

pub(super) fn chain_epoch(chain: &SearchChain) -> u64 {
    chain.rank_state_epoch.unwrap_or(0)
}

pub(super) const DECISION_ID_DOMAIN_V2: &[u8] = b"gswiki.decision.v2\0";
pub(super) const DECISION_ID_DOMAIN_V3: &[u8] = b"gswiki.decision.v3\0";
pub(super) const DECISION_ID_DOMAIN_V4: &[u8] = b"gswiki.decision.v4\0";

/// Derive logical identity from the complete retained-chain key. Concurrent cold
/// computations and whichever chain wins persistence therefore return the same ID.
pub(super) fn decision_id_for_chain(chain: &SearchChain) -> Result<DecisionId> {
    let (domain, chain_key) = match chain_format(chain)? {
        ChainFormat::V2 => (DECISION_ID_DOMAIN_V2, chain.query_hash.as_str()),
        ChainFormat::V3 => (
            DECISION_ID_DOMAIN_V3,
            chain.chain_key.as_deref().ok_or_else(decision_conflict)?,
        ),
        ChainFormat::V4 => (
            DECISION_ID_DOMAIN_V4,
            chain.chain_key.as_deref().ok_or_else(decision_conflict)?,
        ),
    };
    let mut material = Vec::with_capacity(
        domain.len()
            + chain.snapshot_id.as_str().len()
            + 1
            + chain_key.len()
            + 1
            + chain.fusion_root.hash.as_str().len(),
    );
    material.extend_from_slice(domain);
    material.extend_from_slice(chain.snapshot_id.as_str().as_bytes());
    material.push(0);
    material.extend_from_slice(chain_key.as_bytes());
    material.push(0);
    material.extend_from_slice(chain.fusion_root.hash.as_str().as_bytes());
    let hash = ContentHash::from_bytes(&material);
    DecisionId::from_value(format!("dec_{}", hash.hex_suffix())).map_err(EngineError::InvalidData)
}

pub(super) fn encode_cursor(cursor: &SearchCursor) -> Result<String> {
    Ok(hex::encode(serde_json::to_vec(cursor)?))
}

pub(super) fn decode_cursor(value: &str) -> Result<SearchCursor> {
    let bytes =
        hex::decode(value).map_err(|_| EngineError::InvalidData("cursor is not hex".into()))?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Cursor validation always uses the epoch-independent request identity. Rank
/// epochs may select a new chain for a fresh query, but must not invalidate the
/// static identity of an already-issued decision cursor.
pub(super) fn validate_cursor_request_identity(
    cursor: &SearchCursor,
    query: &QuerySpec,
    request_hash: &ContentHash,
    request_scope: &Option<MemoryScope>,
) -> Result<()> {
    if cursor.query_hash != request_hash.as_str() {
        return Err(EngineError::InvalidData(
            "cursor query hash mismatch".into(),
        ));
    }
    if let SnapshotSelector::At(requested) = &query.snapshot {
        if requested != &cursor.snapshot_id {
            return Err(EngineError::InvalidData("cursor snapshot mismatch".into()));
        }
    }
    let cursor_scope = cursor
        .memory_scope
        .as_ref()
        .map(|scope| MemoryScope::new(scope.scope_type, &scope.scope_id))
        .transpose()?;
    if cursor_scope != *request_scope {
        return Err(EngineError::InvalidData(
            "cursor memory scope mismatch".into(),
        ));
    }
    match (&cursor.decision_id, cursor.format_version) {
        (None, None) => {
            if request_scope.is_some()
                || cursor.chain_key.is_some()
                || cursor.memory_scope.is_some()
            {
                return Err(EngineError::InvalidData(
                    "legacy cursor requires legacy unscoped search".into(),
                ));
            }
        }
        (Some(_), None) => {
            if request_scope.is_some()
                || cursor.chain_key.is_some()
                || cursor.memory_scope.is_some()
            {
                return Err(EngineError::InvalidData(
                    "v2 cursor requires legacy unscoped search".into(),
                ));
            }
        }
        (Some(_), Some(SCOPED_CHAIN_FORMAT_VERSION)) => {
            if cursor.chain_key.is_none() {
                return Err(EngineError::InvalidData(
                    "v3 cursor is missing chain_key".into(),
                ));
            }
        }
        (Some(_), Some(GENERATION_CHAIN_FORMAT_VERSION)) => {
            if cursor.chain_key.is_none() {
                return Err(EngineError::InvalidData(
                    "v4 cursor is missing chain_key".into(),
                ));
            }
        }
        _ => {
            return Err(EngineError::InvalidData(
                "cursor format/decision mismatch".into(),
            ));
        }
    }
    Ok(())
}

pub(super) fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

pub(super) fn clip(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.into();
    }
    value.chars().take(max_chars).collect::<String>() + "…"
}

pub(super) fn put_json<T: Serialize>(
    artifacts: &ArtifactStore,
    value: &T,
    media_type: &str,
) -> Result<ArtifactRef> {
    artifacts.put(&serde_json::to_vec(value)?, media_type)
}
