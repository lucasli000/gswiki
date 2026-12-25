//! Workshop 提案端点：挖掘、提交、应用、拒绝与评测。

use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct WorkshopMineRequest {
    query: String,
    limit: Option<u32>,
    evaluation_mode: Option<bool>,
}

pub(super) async fn workshop_mine(
    State(service): State<HttpService>,
    Json(request): Json<WorkshopMineRequest>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let store = &mut *store;
            let context = WorkshopService::new(store)
                .mine(
                    &request.query,
                    request.limit.unwrap_or(12),
                    request.evaluation_mode.unwrap_or(false),
                )
                .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&context).map_err(internal)?))
        })
        .await
}

pub(super) async fn workshop_propose(
    State(service): State<HttpService>,
    Extension(principal): Extension<Principal>,
    Json(request): Json<ProposalBatchInput>,
) -> ApiResult<Json<Value>> {
    let actor = principal.actor();
    service
        .write(move |store| {
            let store = &mut *store;
            let mut request = request;
            request.actor = actor;
            let outcome = WorkshopService::new(store)
                .propose(request)
                .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&outcome).map_err(internal)?))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct WorkshopListQuery {
    status: Option<ProposalStatus>,
    kind: Option<WorkshopKind>,
    limit: Option<u32>,
    include_test: Option<bool>,
}

pub(super) async fn workshop_list(
    State(service): State<HttpService>,
    Query(query): Query<WorkshopListQuery>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let store = &mut *store;
            let service = WorkshopService::new(store);
            let items = service
                .list(query.status, query.kind, query.limit.unwrap_or(50))
                .map_err(search_error)?;
            let evaluations = service
                .evaluations(query.include_test.unwrap_or(false))
                .map_err(search_error)?;
            Ok(Json(json!({"items": items, "evaluations": evaluations})))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct WorkshopApplyRequest {
    confirmed: bool,
}

pub(super) async fn workshop_apply(
    State(service): State<HttpService>,
    Extension(principal): Extension<Principal>,
    AxumPath(proposal_id): AxumPath<String>,
    Json(request): Json<WorkshopApplyRequest>,
) -> ApiResult<Json<Value>> {
    let reviewer = principal.actor();
    service
        .write(move |store| {
            let store = &mut *store;
            let record = WorkshopService::new(store)
                .apply_reviewed(&proposal_id, request.confirmed, &reviewer)
                .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&record).map_err(internal)?))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct WorkshopRejectRequest {
    reason: String,
}

pub(super) async fn workshop_reject(
    State(service): State<HttpService>,
    Extension(principal): Extension<Principal>,
    AxumPath(proposal_id): AxumPath<String>,
    Json(request): Json<WorkshopRejectRequest>,
) -> ApiResult<Json<Value>> {
    let reviewer = principal.actor();
    if reviewer.trim().is_empty() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "authenticated actor is required",
        ));
    }
    service
        .write(move |store| {
            let store = &mut *store;
            let record = WorkshopService::new(store)
                .reject_reviewed(&proposal_id, &request.reason, &reviewer)
                .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&record).map_err(internal)?))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct EvaluationQuery {
    include_test: Option<bool>,
}

pub(super) async fn workshop_evaluations(
    State(service): State<HttpService>,
    Query(query): Query<EvaluationQuery>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let store = &mut *store;
            let evaluations = WorkshopService::new(store)
                .evaluations(query.include_test.unwrap_or(false))
                .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&evaluations).map_err(internal)?))
        })
        .await
}

pub(super) async fn summary_draft(
    State(service): State<HttpService>,
    AxumPath(knowledge_id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let store = &mut *store;
            let knowledge_id = KnowledgeId::from_value(&knowledge_id)
                .map_err(|e| self::error(StatusCode::BAD_REQUEST, e))?;
            let draft = WorkshopService::new(store)
                .summary_draft(&knowledge_id)
                .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&draft).map_err(internal)?))
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use gswiki_domain::{CanonicalPayload, EvidenceId, SourceId, SourceRevisionId};
    use gswiki_engine::{CanonicalEngine, EvidenceService, RegisterEvidenceInput};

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

    fn relation_fixture(store: &mut Store) -> (KnowledgeId, KnowledgeId, EvidenceId) {
        let subject = KnowledgeId::new();
        let object = KnowledgeId::new();
        let revision = CanonicalEngine::new(store)
            .publish(
                subject.clone(),
                CanonicalPayload::Concept {
                    name: "HTTP Workshop Subject".into(),
                    aliases: vec![],
                    summary: "A subject with linked evidence".into(),
                },
                None,
                CommandControl::new("fixture", "subject", "http-workshop-subject"),
            )
            .unwrap()
            .head_revisions[0]
            .revision_id
            .clone();
        CanonicalEngine::new(store)
            .publish(
                object.clone(),
                CanonicalPayload::Concept {
                    name: "HTTP Workshop Object".into(),
                    aliases: vec![],
                    summary: "An object for an audited relation".into(),
                },
                None,
                CommandControl::new("fixture", "object", "http-workshop-object"),
            )
            .unwrap();
        let evidence = EvidenceId::new();
        let source = SourceId::new();
        let source_revision = SourceRevisionId::new();
        let evidence_service = EvidenceService::new(store);
        evidence_service
            .register_source(&source, "test", "http-workshop-source")
            .unwrap();
        evidence_service
            .register_source_revision(
                &source_revision,
                &source,
                Some("1"),
                "hash",
                "2026-01-01T00:00:00Z",
            )
            .unwrap();
        evidence_service
            .register_evidence(&RegisterEvidenceInput {
                evidence_id: &evidence,
                source_revision_id: &source_revision,
                locator: "paragraph 1",
                excerpt: "The workshop subject explicitly projects to the object",
                content_hash: "excerpt-hash",
                subject_id: &subject,
                subject_revision: &revision,
                effect: "supports",
            })
            .unwrap();
        (subject, object, evidence)
    }

    #[tokio::test]
    async fn http_binds_author_and_requires_an_independent_principal_to_apply() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let (subject, object, evidence) = {
            let mut store = service.pool.writer();
            relation_fixture(&mut store)
        };
        let author = principal("author");
        let Json(proposed) = workshop_propose(
            State(service.clone()),
            Extension(author.clone()),
            Json(ProposalBatchInput {
                model: "test-model".into(),
                actor: "forged-author".into(),
                relations: vec![gswiki_engine::RelationProposal {
                    subject_id: subject,
                    object_id: object,
                    predicate_id: "projects_to".into(),
                    rationale: "The linked evidence explicitly supports this relation".into(),
                    confidence: 0.9,
                    evidence_ids: vec![evidence],
                }],
                cleaning: vec![],
                summaries: vec![],
            }),
        )
        .await
        .unwrap();
        assert_eq!(proposed["items"][0]["actor"], "remote:author");
        assert_eq!(proposed["items"][0]["status"], "proposed");
        let proposal_id = proposed["items"][0]["proposal_id"]
            .as_str()
            .unwrap()
            .to_owned();

        let self_review = workshop_apply(
            State(service.clone()),
            Extension(author),
            AxumPath(proposal_id.clone()),
            Json(WorkshopApplyRequest { confirmed: true }),
        )
        .await
        .unwrap_err();
        assert_eq!(self_review.0, StatusCode::BAD_REQUEST);

        let Json(applied) = workshop_apply(
            State(service.clone()),
            Extension(principal("reviewer")),
            AxumPath(proposal_id.clone()),
            Json(WorkshopApplyRequest { confirmed: true }),
        )
        .await
        .unwrap();
        assert_eq!(applied["status"], "applied");
        let store = service.pool.reader();
        let actor: String = store
            .connection()
            .query_row(
                "SELECT actor FROM cleaning_changeset WHERE idempotency_key=?1",
                [format!("workshop:{proposal_id}")],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(actor, "remote:reviewer");
    }

    #[tokio::test]
    async fn http_reject_persists_authenticated_principal_as_rejected_by() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let (subject, object, evidence) = {
            let mut store = service.pool.writer();
            relation_fixture(&mut store)
        };
        let Json(proposed) = workshop_propose(
            State(service.clone()),
            Extension(principal("author")),
            Json(ProposalBatchInput {
                model: "test-model".into(),
                actor: "forged-author".into(),
                relations: vec![gswiki_engine::RelationProposal {
                    subject_id: subject,
                    object_id: object,
                    predicate_id: "projects_to".into(),
                    rationale: "The linked evidence explicitly supports this relation".into(),
                    confidence: 0.9,
                    evidence_ids: vec![evidence],
                }],
                cleaning: vec![],
                summaries: vec![],
            }),
        )
        .await
        .unwrap();
        let proposal_id = proposed["items"][0]["proposal_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let Json(rejected) = workshop_reject(
            State(service),
            Extension(principal("reviewer-reject")),
            AxumPath(proposal_id),
            Json(WorkshopRejectRequest {
                reason: "not enough sources".into(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(rejected["status"], "rejected");
        assert_eq!(rejected["result"]["rejected_by"], "remote:reviewer-reject");
        assert_eq!(rejected["result"]["reason"], "not enough sources");
    }
}
