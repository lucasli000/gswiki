use crate::{
    canonical::{
        existing_receipt, finalize, insert_new_object, insert_participants, object_row,
        request_hash, validate_relation_targets,
    },
    CanonicalEngine, CommandControl, CommandReceipt, EngineError, PruneMode, Result,
};
use chrono::Utc;
use gswiki_domain::{CanonicalPayload, KnowledgeId, ObjectLifecycle, RevisionId};
use rusqlite::params;
use serde_json::json;

impl CanonicalEngine<'_> {
    pub fn merge(
        &mut self,
        survivor: KnowledgeId,
        merged: KnowledgeId,
        expected_revision: RevisionId,
        control: CommandControl,
    ) -> Result<CommandReceipt> {
        control.validate()?;
        if !control.confirmed_same_meaning {
            return Err(EngineError::InvalidData(
                "merge requires explicit same-meaning confirmation".into(),
            ));
        }
        if survivor == merged {
            return Err(EngineError::InvalidData(
                "merge source and survivor differ".into(),
            ));
        }
        let request = json!({
            "operation":"merge", "survivor":survivor, "merged":merged,
            "expected_revision":expected_revision, "control":control
        });
        let request_hash = request_hash(&request)?;
        let transaction = self.store.connection_mut().transaction()?;
        if let Some(receipt) = existing_receipt(&transaction, &control, &request_hash)? {
            return Ok(receipt);
        }
        let survivor_row = object_row(&transaction, &survivor)?
            .ok_or_else(|| EngineError::NotFound(format!("survivor {survivor}")))?;
        let merged_row = object_row(&transaction, &merged)?
            .ok_or_else(|| EngineError::NotFound(format!("merged object {merged}")))?;
        if survivor_row.state != ObjectLifecycle::Active
            || merged_row.state != ObjectLifecycle::Active
            || survivor_row.kind != merged_row.kind
        {
            return Err(EngineError::InvalidState(
                "merge requires active objects of the same kind".into(),
            ));
        }
        if merged_row.head_revision.as_ref() != Some(&expected_revision) {
            return Err(EngineError::InvalidState(
                "merge expected revision mismatch".into(),
            ));
        }
        // Evidence attached to the merged head must keep supporting the survivor.
        // Copy only that revision's links: older revisions may describe older text.
        if let Some(survivor_revision) = survivor_row.head_revision.as_ref() {
            transaction.execute(
                "INSERT OR IGNORE INTO canonical_evidence_link(
                     evidence_id,subject_id,subject_revision,effect
                 ) SELECT evidence_id,?1,?2,effect FROM canonical_evidence_link
                 WHERE subject_id=?3 AND subject_revision=?4",
                params![
                    survivor.as_str(),
                    survivor_revision.as_str(),
                    merged.as_str(),
                    expected_revision.as_str()
                ],
            )?;
        }
        let now = Utc::now();
        let changed = transaction.execute(
            "UPDATE knowledge_object SET state='merged',updated_at=?2
             WHERE knowledge_id=?1 AND state='active'",
            params![merged.as_str(), now.to_rfc3339()],
        )?;
        if changed != 1 {
            return Err(EngineError::InvalidState(
                "merge state transition failed".into(),
            ));
        }
        let mut receipt = CommandReceipt::new(vec![survivor.clone(), merged.clone()]);
        transaction.execute(
            "INSERT INTO identity_redirect(source_id,target_id,changeset_id,created_at)
             VALUES (?1,?2,?3,?4)",
            params![
                merged.as_str(),
                survivor.as_str(),
                receipt.changeset_id.as_str(),
                now.to_rfc3339()
            ],
        )?;
        finalize(
            &transaction,
            "merge",
            &control,
            &request_hash,
            &mut receipt,
            now,
        )?;
        transaction.commit()?;
        Ok(receipt)
    }

    pub fn prune(
        &mut self,
        knowledge_id: KnowledgeId,
        expected_revision: RevisionId,
        mode: PruneMode,
        control: CommandControl,
    ) -> Result<CommandReceipt> {
        control.validate()?;
        let request = json!({
            "operation":"prune", "knowledge_id":knowledge_id,
            "expected_revision":expected_revision, "mode":mode, "control":control
        });
        let request_hash = request_hash(&request)?;
        let transaction = self.store.connection_mut().transaction()?;
        if let Some(receipt) = existing_receipt(&transaction, &control, &request_hash)? {
            return Ok(receipt);
        }
        let row = object_row(&transaction, &knowledge_id)?
            .ok_or_else(|| EngineError::NotFound(format!("knowledge object {knowledge_id}")))?;
        if row.state != ObjectLifecycle::Active
            || row.head_revision.as_ref() != Some(&expected_revision)
        {
            return Err(EngineError::InvalidState(
                "prune requires an active object at the expected revision".into(),
            ));
        }
        let now = Utc::now();
        transaction.execute(
            "UPDATE knowledge_object SET state=?2,updated_at=?3 WHERE knowledge_id=?1",
            params![
                knowledge_id.as_str(),
                mode.lifecycle().as_str(),
                now.to_rfc3339()
            ],
        )?;
        let mut receipt = CommandReceipt::new(vec![knowledge_id]);
        finalize(
            &transaction,
            "prune",
            &control,
            &request_hash,
            &mut receipt,
            now,
        )?;
        transaction.commit()?;
        Ok(receipt)
    }

    pub fn split_prepare(
        &mut self,
        original: KnowledgeId,
        child_payloads: Vec<CanonicalPayload>,
        expected_revision: RevisionId,
        control: CommandControl,
    ) -> Result<CommandReceipt> {
        control.validate()?;
        if child_payloads.len() < 2 {
            return Err(EngineError::InvalidData(
                "split requires at least two children".into(),
            ));
        }
        for payload in &child_payloads {
            payload.validate().map_err(EngineError::InvalidData)?;
        }
        let request = json!({
            "operation":"split_prepare", "original":original, "children":child_payloads,
            "expected_revision":expected_revision, "control":control
        });
        let request_hash = request_hash(&request)?;
        let transaction = self.store.connection_mut().transaction()?;
        if let Some(receipt) = existing_receipt(&transaction, &control, &request_hash)? {
            return Ok(receipt);
        }
        let original_row = object_row(&transaction, &original)?
            .ok_or_else(|| EngineError::NotFound(format!("split original {original}")))?;
        if original_row.state != ObjectLifecycle::Active
            || original_row.head_revision.as_ref() != Some(&expected_revision)
        {
            return Err(EngineError::InvalidState(
                "split requires an active original at the expected revision".into(),
            ));
        }
        if child_payloads.iter().any(|payload| {
            payload.kind() != original_row.kind
                || payload.assertion_form() != original_row.assertion_form
        }) {
            return Err(EngineError::InvalidData(
                "split children must preserve kind and assertion form".into(),
            ));
        }
        let now = Utc::now();
        transaction.execute(
            "UPDATE knowledge_object SET state='draining',updated_at=?2 WHERE knowledge_id=?1",
            params![original.as_str(), now.to_rfc3339()],
        )?;
        let mut affected = vec![original.clone()];
        let mut heads = Vec::new();
        let mut receipt = CommandReceipt::new(affected.clone());
        for payload in &child_payloads {
            let child = KnowledgeId::new();
            validate_relation_targets(&transaction, &child, payload)?;
            let revision = insert_new_object(&transaction, &child, payload, now)?;
            transaction.execute(
                "UPDATE knowledge_object SET head_revision=?2,revision_no=?3,updated_at=?4
                 WHERE knowledge_id=?1",
                params![
                    child.as_str(),
                    revision.revision_id.as_str(),
                    revision.revision_no as i64,
                    now.to_rfc3339()
                ],
            )?;
            insert_participants(&transaction, &revision.revision_id, payload)?;
            transaction.execute(
                "INSERT INTO split_map(original_id,child_id,changeset_id,created_at)
                 VALUES (?1,?2,?3,?4)",
                params![
                    original.as_str(),
                    child.as_str(),
                    receipt.changeset_id.as_str(),
                    now.to_rfc3339()
                ],
            )?;
            affected.push(child);
            heads.push(revision);
        }
        receipt.affected_objects = affected;
        receipt.head_revisions = heads;
        finalize(
            &transaction,
            "split_prepare",
            &control,
            &request_hash,
            &mut receipt,
            now,
        )?;
        transaction.commit()?;
        Ok(receipt)
    }

    pub fn split_finalize(
        &mut self,
        original: KnowledgeId,
        expected_revision: RevisionId,
        control: CommandControl,
    ) -> Result<CommandReceipt> {
        control.validate()?;
        let request = json!({
            "operation":"split_finalize", "original":original,
            "expected_revision":expected_revision, "control":control
        });
        let request_hash = request_hash(&request)?;
        let transaction = self.store.connection_mut().transaction()?;
        if let Some(receipt) = existing_receipt(&transaction, &control, &request_hash)? {
            return Ok(receipt);
        }
        let row = object_row(&transaction, &original)?
            .ok_or_else(|| EngineError::NotFound(format!("split original {original}")))?;
        if row.state != ObjectLifecycle::Draining
            || row.head_revision.as_ref() != Some(&expected_revision)
        {
            return Err(EngineError::InvalidState(
                "split finalize requires a draining original".into(),
            ));
        }
        let references = transaction.query_row(
            "SELECT
                (SELECT COUNT(*) FROM relation_participant rp
                 JOIN knowledge_object ko ON ko.head_revision = rp.revision_id AND ko.state='active'
                 WHERE rp.target_id = ?1) +
                (SELECT COUNT(*) FROM topic_member WHERE target_id = ?1 AND recorded_to IS NULL) +
                (SELECT COUNT(*) FROM topic_parent
                 WHERE (parent_topic = ?1 OR child_topic = ?1) AND recorded_to IS NULL)",
            [original.as_str()],
            |row| row.get::<_, i64>(0),
        )?;
        if references != 0 {
            return Err(EngineError::InvalidState(format!(
                "split still has {references} active references"
            )));
        }
        let now = Utc::now();
        transaction.execute(
            "UPDATE knowledge_object SET state='split',updated_at=?2 WHERE knowledge_id=?1",
            params![original.as_str(), now.to_rfc3339()],
        )?;
        let mut receipt = CommandReceipt::new(vec![original]);
        finalize(
            &transaction,
            "split_finalize",
            &control,
            &request_hash,
            &mut receipt,
            now,
        )?;
        transaction.commit()?;
        Ok(receipt)
    }
}
