use super::{
    normalized_evidence, CleaningAction, CleaningProposal, ProposalRecord, RelationProposal,
    SummaryProposal, WorkshopService,
};
use crate::{CanonicalEngine, CommandControl, CommandReceipt, EngineError, Result, Store};
use chrono::Utc;
use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ParticipantTarget,
    RelationPayload, RoleParticipant, ValidInterval,
};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

impl<'a> WorkshopService<'a> {
    pub(super) fn apply_relation(
        &mut self,
        record: &ProposalRecord,
        proposal: &RelationProposal,
        reviewer: &str,
    ) -> Result<CommandReceipt> {
        let relation_id = deterministic_relation_id(&record.fingerprint)?;
        let payload = CanonicalPayload::Assertion(AssertionPayload {
            form: AssertionForm::Relation,
            claim_text: None,
            relation: Some(RelationPayload {
                predicate_id: proposal.predicate_id.trim().to_owned(),
                participants: vec![
                    RoleParticipant {
                        role_id: "subject".into(),
                        ordinal: 0,
                        target: ParticipantTarget::Knowledge {
                            id: proposal.subject_id.clone(),
                            basis_revision: None,
                        },
                    },
                    RoleParticipant {
                        role_id: "object".into(),
                        ordinal: 0,
                        target: ParticipantTarget::Knowledge {
                            id: proposal.object_id.clone(),
                            basis_revision: None,
                        },
                    },
                ],
                strength: None,
                distribution: None,
            }),
            valid: ValidInterval::unknown(),
        });
        let receipt = CanonicalEngine::new(&mut *self.store).publish(
            relation_id.clone(),
            payload,
            None,
            workshop_control(record, reviewer),
        )?;
        let revision = receipt.head_revisions.first().ok_or_else(|| {
            EngineError::InvalidState("relation receipt has no head revision".into())
        })?;
        for evidence_id in normalized_evidence(&proposal.evidence_ids) {
            self.store.connection().execute(
                "INSERT INTO canonical_evidence_link(evidence_id,subject_id,subject_revision,effect)
                 VALUES (?1,?2,?3,'supports')
                 ON CONFLICT(evidence_id,subject_revision,effect) DO NOTHING",
                params![
                    evidence_id.as_str(),
                    relation_id.as_str(),
                    revision.revision_id.as_str()
                ],
            )?;
        }
        Ok(receipt)
    }

    pub(super) fn apply_cleaning(
        &mut self,
        record: &ProposalRecord,
        proposal: &CleaningProposal,
        reviewer: &str,
    ) -> Result<CommandReceipt> {
        let mut control = workshop_control(record, reviewer);
        match &proposal.action {
            CleaningAction::Merge {
                survivor,
                merged,
                expected_revision,
            } => {
                control.confirmed_same_meaning = true;
                CanonicalEngine::new(&mut *self.store).merge(
                    survivor.clone(),
                    merged.clone(),
                    expected_revision.clone(),
                    control,
                )
            }
            CleaningAction::Prune {
                knowledge_id,
                expected_revision,
                mode,
            } => CanonicalEngine::new(&mut *self.store).prune(
                knowledge_id.clone(),
                expected_revision.clone(),
                *mode,
                control,
            ),
        }
    }

    pub(super) fn apply_summary(
        &mut self,
        record: &ProposalRecord,
        proposal: &SummaryProposal,
        reviewer: &str,
    ) -> Result<CommandReceipt> {
        let object = CanonicalEngine::new(&mut *self.store).load(&proposal.knowledge_id)?;
        let payload = match object.payload {
            CanonicalPayload::Concept { name, aliases, .. } => CanonicalPayload::Concept {
                name,
                aliases,
                summary: proposal.summary.trim().to_owned(),
            },
            CanonicalPayload::Topic { name, .. } => CanonicalPayload::Topic {
                name,
                description: proposal.summary.trim().to_owned(),
            },
            CanonicalPayload::Assertion(_)
            | CanonicalPayload::Procedure(_)
            | CanonicalPayload::Policy(_)
            | CanonicalPayload::Episode(_)
            | CanonicalPayload::FailurePattern(_)
            | CanonicalPayload::Inquiry(_) => {
                return Err(EngineError::InvalidData(
                    "summary proposals require a concept or topic".into(),
                ))
            }
        };
        let receipt = CanonicalEngine::new(&mut *self.store).publish(
            proposal.knowledge_id.clone(),
            payload,
            Some(proposal.expected_revision.clone()),
            workshop_control(record, reviewer),
        )?;
        let revision = receipt.head_revisions.first().ok_or_else(|| {
            EngineError::InvalidState("summary receipt has no head revision".into())
        })?;
        for evidence_id in normalized_evidence(&proposal.evidence_ids) {
            self.store.connection().execute(
                "INSERT INTO canonical_evidence_link(evidence_id,subject_id,subject_revision,effect)
                 VALUES (?1,?2,?3,'supports')
                 ON CONFLICT(evidence_id,subject_revision,effect) DO NOTHING",
                params![
                    evidence_id.as_str(),
                    proposal.knowledge_id.as_str(),
                    revision.revision_id.as_str()
                ],
            )?;
        }
        Ok(receipt)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct ProposalAuthorBinding {
    version: u8,
    proposal_id: String,
    actor: String,
}

fn author_command_id(proposal_id: &str) -> String {
    format!("workshop.author:{proposal_id}")
}

/// [修改内容→影响范围→验证方式] Bind every newly inserted proposal to the same
/// normalized actor persisted on its row; legacy/forged/blank binding tests cover it.
pub(super) fn bind_proposal_author(
    connection: &rusqlite::Connection,
    proposal_id: &str,
    actor: &str,
) -> Result<()> {
    let actor = actor.trim();
    if actor.is_empty() {
        return Err(EngineError::InvalidData(
            "proposal author binding requires a non-empty actor".into(),
        ));
    }
    let detail = ProposalAuthorBinding {
        version: 1,
        proposal_id: proposal_id.to_owned(),
        actor: actor.to_owned(),
    };
    let now = Utc::now().to_rfc3339();
    connection.execute(
        "INSERT INTO command_intent(command_id,kind,state,detail_json,created_at,updated_at)
         VALUES (?1,'workshop.author','applied',?2,?3,?3)
         ON CONFLICT(command_id) DO NOTHING",
        params![
            author_command_id(proposal_id),
            serde_json::to_string(&detail)?,
            now
        ],
    )?;
    match proposal_author_binding_on_connection(connection, proposal_id)? {
        Some(bound) if bound == actor => Ok(()),
        _ => Err(EngineError::InvalidState(
            "proposal author binding does not match its actor".into(),
        )),
    }
}

pub(super) fn proposal_author_binding(store: &Store, proposal_id: &str) -> Result<Option<String>> {
    proposal_author_binding_on_connection(store.connection(), proposal_id)
}

fn proposal_author_binding_on_connection(
    connection: &rusqlite::Connection,
    proposal_id: &str,
) -> Result<Option<String>> {
    let row: Option<(String, String, Option<String>)> = connection
        .query_row(
            "SELECT kind,state,detail_json FROM command_intent WHERE command_id=?1",
            [author_command_id(proposal_id)],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((kind, state, detail)) = row else {
        return Ok(None);
    };
    if kind != "workshop.author" || state != "applied" {
        return Err(EngineError::InvalidState(
            "proposal author binding is not an applied author receipt".into(),
        ));
    }
    let detail: ProposalAuthorBinding = serde_json::from_str(detail.as_deref().unwrap_or(""))
        .map_err(|_| EngineError::InvalidState("proposal author binding is malformed".into()))?;
    if detail.version != 1 || detail.proposal_id != proposal_id {
        return Err(EngineError::InvalidState(
            "proposal author binding does not match the proposal".into(),
        ));
    }
    let actor = detail.actor.trim();
    if actor.is_empty() {
        return Err(EngineError::InvalidState(
            "proposal author binding has a blank author".into(),
        ));
    }
    Ok(Some(actor.to_owned()))
}

fn deterministic_relation_id(fingerprint: &str) -> Result<KnowledgeId> {
    let hex = fingerprint.strip_prefix("sha256:").unwrap_or(fingerprint);
    if hex.len() < 24 {
        return Err(EngineError::InvalidData(
            "invalid proposal fingerprint".into(),
        ));
    }
    KnowledgeId::from_value(format!("kno_wrk_{}", &hex[..24])).map_err(EngineError::InvalidData)
}

pub(super) fn begin_apply_intent(store: &Store, proposal_id: &str) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    store.connection().execute(
        "INSERT INTO command_intent(command_id,kind,state,created_at,updated_at)
         VALUES (?1,'workshop.apply','pending',?2,?2)
         ON CONFLICT(command_id) DO UPDATE SET
            state='pending', updated_at=excluded.updated_at
         WHERE command_intent.state IN ('pending','failed')",
        params![proposal_id, now],
    )?;
    Ok(())
}

/// Persist the canonical receipt and the proposal status in one transaction. The intent
/// row is part of the same transaction, so either all three are visible or none is.
pub(super) fn finish_apply(
    store: &mut Store,
    proposal_id: &str,
    result: &serde_json::Value,
) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    let encoded = serde_json::to_string(result)?;
    let transaction = store
        .connection_mut()
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    transaction.execute(
        "UPDATE canonical_workshop_proposal SET status='applied',result_json=?2,updated_at=?3
         WHERE proposal_id=?1",
        params![proposal_id, encoded, now],
    )?;
    transaction.execute(
        "UPDATE command_intent SET state='applied',detail_json=?2,updated_at=?3
         WHERE command_id=?1 AND kind='workshop.apply'",
        params![proposal_id, encoded, now],
    )?;
    transaction.commit()?;
    Ok(())
}

/// Finish or fail intents left pending by a crash.
///
/// The Canonical command already carries an idempotency key, so a receipt is proof that
/// the change committed. If it exists the proposal is marked applied; otherwise the
/// intent is failed and the proposal simply stays proposed for a retry.
pub fn reconcile_commands(store: &mut Store) -> Result<u64> {
    let pending: Vec<String> = {
        let mut statement = store.connection().prepare(
            "SELECT command_id FROM command_intent
             WHERE kind='workshop.apply' AND state='pending'",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let mut reconciled = 0_u64;
    for proposal_id in pending {
        let key = format!("workshop:{proposal_id}");
        let receipt: Option<String> = store
            .connection()
            .query_row(
                "SELECT result_json FROM cleaning_changeset WHERE idempotency_key=?1",
                [key],
                |row| row.get(0),
            )
            .optional()?;
        let now = Utc::now().to_rfc3339();
        match receipt {
            Some(result) => {
                let transaction = store
                    .connection_mut()
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                transaction.execute(
                    "UPDATE canonical_workshop_proposal
                     SET status='applied',result_json=?2,updated_at=?3
                     WHERE proposal_id=?1 AND status='proposed'",
                    params![proposal_id, result, now],
                )?;
                transaction.execute(
                    "UPDATE command_intent
                     SET state='applied',detail_json=?2,updated_at=?3
                     WHERE command_id=?1 AND kind='workshop.apply'",
                    params![proposal_id, result, now],
                )?;
                transaction.commit()?;
                reconciled += 1;
            }
            None => {
                store.connection().execute(
                    "UPDATE command_intent
                     SET state='failed',detail_json=?2,updated_at=?3
                     WHERE command_id=?1 AND kind='workshop.apply'",
                    params![
                        proposal_id,
                        "{\"error\":\"no canonical receipt; command did not commit\"}",
                        now
                    ],
                )?;
            }
        }
    }
    Ok(reconciled)
}

fn workshop_control(record: &ProposalRecord, reviewer: &str) -> CommandControl {
    CommandControl::new(
        reviewer,
        &format!("apply workshop proposal {}", record.proposal_id),
        &format!("workshop:{}", record.proposal_id),
    )
}
