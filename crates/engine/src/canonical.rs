use crate::{EngineError, Result, Store};
use chrono::{DateTime, Utc};
use gswiki_domain::{
    AssertionForm, CanonicalPayload, ChangeSetId, ContentHash, KnowledgeId, KnowledgeKind,
    ObjectLifecycle, OriginTrust, ParticipantTarget, RevisionEnvelope, RevisionId,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandControl {
    pub actor: String,
    pub reason: String,
    pub idempotency_key: String,
    pub confirmed_same_meaning: bool,
}

impl CommandControl {
    pub fn new(actor: &str, reason: &str, idempotency_key: &str) -> Self {
        Self {
            actor: actor.into(),
            reason: reason.into(),
            idempotency_key: idempotency_key.into(),
            confirmed_same_meaning: false,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.actor.trim().is_empty()
            || self.reason.trim().is_empty()
            || self.idempotency_key.trim().is_empty()
        {
            return Err(EngineError::InvalidData(
                "actor, reason and idempotency key are required".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandReceipt {
    pub changeset_id: ChangeSetId,
    pub commit_seq: u64,
    pub affected_objects: Vec<KnowledgeId>,
    pub head_revisions: Vec<RevisionEnvelope>,
}

impl CommandReceipt {
    pub(crate) fn new(affected_objects: Vec<KnowledgeId>) -> Self {
        Self {
            changeset_id: ChangeSetId::new(),
            commit_seq: 0,
            affected_objects,
            head_revisions: vec![],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanonicalObjectView {
    pub knowledge_id: KnowledgeId,
    pub kind: KnowledgeKind,
    pub state: ObjectLifecycle,
    pub head_revision: Option<RevisionId>,
    pub revision_no: u64,
    pub payload: CanonicalPayload,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "resolution", rename_all = "snake_case")]
pub enum IdentityResolution {
    Active {
        id: KnowledgeId,
    },
    Redirect {
        source: KnowledgeId,
        target: KnowledgeId,
    },
    Tombstone {
        source: KnowledgeId,
        state: ObjectLifecycle,
        children: Vec<KnowledgeId>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PruneMode {
    Retracted,
    Deprecated,
    NavigationHidden,
}

impl PruneMode {
    pub(crate) fn lifecycle(self) -> ObjectLifecycle {
        match self {
            Self::Retracted => ObjectLifecycle::Retracted,
            Self::Deprecated => ObjectLifecycle::Deprecated,
            Self::NavigationHidden => ObjectLifecycle::NavigationHidden,
        }
    }
}

/// Read a Canonical object without taking a mutable store handle.
///
/// `CanonicalEngine` requires `&mut Store` because it publishes, but loading is
/// pure read. The HTTP read pool only holds `&Store`, so the read path needs its
/// own entry point instead of forcing every read through the single writer.
pub fn load_object_view(store: &Store, knowledge_id: &KnowledgeId) -> Result<CanonicalObjectView> {
    let row = object_row(store.connection(), knowledge_id)?
        .ok_or_else(|| EngineError::NotFound(format!("knowledge object {knowledge_id}")))?;
    let revision = row
        .head_revision
        .as_ref()
        .ok_or_else(|| EngineError::InvalidData("object has no current payload".into()))?;
    let payload_json: String = store.connection().query_row(
        "SELECT payload_json FROM knowledge_revision
         WHERE revision_id = ?1 AND knowledge_id = ?2",
        params![revision.as_str(), knowledge_id.as_str()],
        |row| row.get(0),
    )?;
    Ok(CanonicalObjectView {
        knowledge_id: knowledge_id.clone(),
        kind: row.kind,
        state: row.state,
        head_revision: row.head_revision,
        revision_no: row.revision_no,
        payload: serde_json::from_str(&payload_json)?,
    })
}

#[derive(Debug)]
pub struct CanonicalEngine<'a> {
    pub(crate) store: &'a mut Store,
}

impl<'a> CanonicalEngine<'a> {
    pub fn new(store: &'a mut Store) -> Self {
        Self { store }
    }

    pub fn publish(
        &mut self,
        knowledge_id: KnowledgeId,
        payload: CanonicalPayload,
        expected_revision: Option<RevisionId>,
        control: CommandControl,
    ) -> Result<CommandReceipt> {
        self.publish_with_trust(
            knowledge_id,
            payload,
            expected_revision,
            control,
            OriginTrust::ModelDerivedReviewed,
        )
    }

    /// Publish a canonical revision with an explicit immutable `origin_trust` label.
    ///
    /// `publish` delegates here with `ModelDerivedReviewed`. On an update, closing the
    /// previous revision only touches `recorded_to`, never its `origin_trust`.
    pub fn publish_with_trust(
        &mut self,
        knowledge_id: KnowledgeId,
        payload: CanonicalPayload,
        expected_revision: Option<RevisionId>,
        control: CommandControl,
        origin_trust: OriginTrust,
    ) -> Result<CommandReceipt> {
        payload.validate().map_err(EngineError::InvalidData)?;
        control.validate()?;
        let request = json!({
            "operation": "publish",
            "knowledge_id": knowledge_id,
            "payload": payload,
            "expected_revision": expected_revision,
            "control": control,
        });
        let request_hash = request_hash(&request)?;
        let transaction = self
            .store
            .connection_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(receipt) = existing_receipt(&transaction, &control, &request_hash)? {
            return Ok(receipt);
        }
        let now = Utc::now();
        let existing = object_row(&transaction, &knowledge_id)?;
        validate_relation_targets(&transaction, &knowledge_id, &payload)?;
        let revision = match existing {
            None => {
                if expected_revision.is_some() {
                    return Err(EngineError::InvalidState(
                        "new objects cannot require an existing revision".into(),
                    ));
                }
                insert_new_object_with_trust(
                    &transaction,
                    &knowledge_id,
                    &payload,
                    now,
                    origin_trust,
                )?
            }
            Some(current) => {
                if current.state != ObjectLifecycle::Active {
                    return Err(EngineError::InvalidState(format!(
                        "cannot publish to {} object",
                        current.state.as_str()
                    )));
                }
                if current.kind != payload.kind()
                    || current.assertion_form != payload.assertion_form()
                {
                    return Err(EngineError::InvalidState(
                        "object kind and assertion form are immutable".into(),
                    ));
                }
                let head = current.head_revision.clone().ok_or_else(|| {
                    EngineError::InvalidData("active object has no head revision".into())
                })?;
                if expected_revision.as_ref() != Some(&head) {
                    return Err(EngineError::InvalidState(format!(
                        "expected {:?}, current head is {head}",
                        expected_revision
                    )));
                }
                let closed = transaction.execute(
                    "UPDATE knowledge_revision SET recorded_to = ?2
                     WHERE revision_id = ?1 AND recorded_to IS NULL",
                    params![head.as_str(), now.to_rfc3339()],
                )?;
                if closed != 1 {
                    return Err(EngineError::InvalidState(
                        "optimistic revision close failed".into(),
                    ));
                }
                insert_revision(
                    &transaction,
                    &knowledge_id,
                    &payload,
                    current.revision_no + 1,
                    now,
                    origin_trust,
                )?
            }
        };
        transaction.execute(
            "UPDATE knowledge_object SET head_revision = ?2, revision_no = ?3, updated_at = ?4
             WHERE knowledge_id = ?1",
            params![
                knowledge_id.as_str(),
                revision.revision_id.as_str(),
                revision.revision_no as i64,
                now.to_rfc3339()
            ],
        )?;
        insert_participants(&transaction, &revision.revision_id, &payload)?;
        let mut receipt = CommandReceipt::new(vec![knowledge_id]);
        receipt.head_revisions.push(revision);
        finalize(
            &transaction,
            "publish",
            &control,
            &request_hash,
            &mut receipt,
            now,
        )?;
        transaction.commit()?;
        // Content changed: cached retrieval results computed against the old
        // content are now wrong.
        crate::store::note_write();
        Ok(receipt)
    }

    pub fn load(&self, knowledge_id: &KnowledgeId) -> Result<CanonicalObjectView> {
        let row = object_row(self.store.connection(), knowledge_id)?
            .ok_or_else(|| EngineError::NotFound(format!("knowledge object {knowledge_id}")))?;
        let payload = self.payload_at_revision(knowledge_id, row.head_revision.as_ref())?;
        Ok(CanonicalObjectView {
            knowledge_id: knowledge_id.clone(),
            kind: row.kind,
            state: row.state,
            head_revision: row.head_revision,
            revision_no: row.revision_no,
            payload,
        })
    }

    pub fn revisions(&self, knowledge_id: &KnowledgeId) -> Result<Vec<RevisionEnvelope>> {
        let mut statement = self.store.connection().prepare(
            "SELECT revision_id, revision_no, recorded_from, recorded_to
             FROM knowledge_revision WHERE knowledge_id = ?1 ORDER BY revision_no",
        )?;
        let rows = statement.query_map([knowledge_id.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        let mut revisions = Vec::new();
        for row in rows {
            let (revision_id, revision_no, recorded_from, recorded_to) = row?;
            revisions.push(RevisionEnvelope {
                knowledge_id: knowledge_id.clone(),
                revision_id: RevisionId::from_value(revision_id)
                    .map_err(EngineError::InvalidData)?,
                revision_no: u64::try_from(revision_no)
                    .map_err(|_| EngineError::InvalidData("negative revision number".into()))?,
                recorded_from: parse_time(&recorded_from)?,
                recorded_to: recorded_to.as_deref().map(parse_time).transpose()?,
            });
        }
        Ok(revisions)
    }

    pub fn resolve(&self, knowledge_id: &KnowledgeId) -> Result<IdentityResolution> {
        self.resolve_inner(knowledge_id, knowledge_id, 0)
    }

    pub fn add_topic_parent(
        &mut self,
        parent: KnowledgeId,
        child: KnowledgeId,
        control: CommandControl,
    ) -> Result<CommandReceipt> {
        control.validate()?;
        if parent == child {
            return Err(EngineError::InvalidData(
                "topic parent cannot be self".into(),
            ));
        }
        let request =
            json!({"operation":"topic_parent", "parent":parent, "child":child, "control":control});
        let request_hash = request_hash(&request)?;
        let transaction = self
            .store
            .connection_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(receipt) = existing_receipt(&transaction, &control, &request_hash)? {
            return Ok(receipt);
        }
        ensure_active_kind(&transaction, &parent, KnowledgeKind::Topic)?;
        ensure_active_kind(&transaction, &child, KnowledgeKind::Topic)?;
        let cycle: Option<i64> = transaction
            .query_row(
                "WITH RECURSIVE reachable(id) AS (
                    SELECT child_topic FROM topic_parent
                    WHERE parent_topic = ?1 AND recorded_to IS NULL
                    UNION
                    SELECT tp.child_topic FROM topic_parent tp
                    JOIN reachable r ON tp.parent_topic = r.id
                    WHERE tp.recorded_to IS NULL
                 ) SELECT 1 FROM reachable WHERE id = ?2 LIMIT 1",
                params![child.as_str(), parent.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        if cycle.is_some() {
            return Err(EngineError::InvalidState(
                "topic parent would create a cycle".into(),
            ));
        }
        let now = Utc::now();
        transaction.execute(
            "INSERT INTO topic_parent(edge_id,parent_topic,child_topic,recorded_from)
             VALUES (?1,?2,?3,?4)",
            params![
                uuid::Uuid::new_v4().to_string(),
                parent.as_str(),
                child.as_str(),
                now.to_rfc3339()
            ],
        )?;
        let mut receipt = CommandReceipt::new(vec![parent, child]);
        finalize(
            &transaction,
            "topic_parent",
            &control,
            &request_hash,
            &mut receipt,
            now,
        )?;
        transaction.commit()?;
        Ok(receipt)
    }

    pub fn add_topic_member(
        &mut self,
        topic: KnowledgeId,
        target: KnowledgeId,
        control: CommandControl,
    ) -> Result<CommandReceipt> {
        control.validate()?;
        let request =
            json!({"operation":"topic_member", "topic":topic, "target":target, "control":control});
        let request_hash = request_hash(&request)?;
        let transaction = self
            .store
            .connection_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(receipt) = existing_receipt(&transaction, &control, &request_hash)? {
            return Ok(receipt);
        }
        ensure_active_kind(&transaction, &topic, KnowledgeKind::Topic)?;
        object_row(&transaction, &target)?
            .filter(|row| row.state == ObjectLifecycle::Active)
            .ok_or_else(|| EngineError::InvalidState("topic target is not active".into()))?;
        let now = Utc::now();
        transaction.execute(
            "INSERT INTO topic_member(edge_id,topic,target_id,recorded_from) VALUES (?1,?2,?3,?4)",
            params![
                uuid::Uuid::new_v4().to_string(),
                topic.as_str(),
                target.as_str(),
                now.to_rfc3339()
            ],
        )?;
        let mut receipt = CommandReceipt::new(vec![topic, target]);
        finalize(
            &transaction,
            "topic_member",
            &control,
            &request_hash,
            &mut receipt,
            now,
        )?;
        transaction.commit()?;
        Ok(receipt)
    }

    pub fn topic_children(&self, parent: &KnowledgeId) -> Result<Vec<KnowledgeId>> {
        let mut statement = self.store.connection().prepare(
            "SELECT child_topic FROM topic_parent
             WHERE parent_topic = ?1 AND recorded_to IS NULL ORDER BY child_topic",
        )?;
        let rows = statement.query_map([parent.as_str()], |row| row.get::<_, String>(0))?;
        rows.map(|row| KnowledgeId::from_value(row?).map_err(EngineError::InvalidData))
            .collect()
    }

    fn payload_at_revision(
        &self,
        knowledge_id: &KnowledgeId,
        revision: Option<&RevisionId>,
    ) -> Result<CanonicalPayload> {
        let revision = revision
            .ok_or_else(|| EngineError::InvalidData("object has no current payload".into()))?;
        let payload = self.store.connection().query_row(
            "SELECT payload_json FROM knowledge_revision
             WHERE revision_id = ?1 AND knowledge_id = ?2",
            params![revision.as_str(), knowledge_id.as_str()],
            |row| row.get::<_, String>(0),
        )?;
        Ok(serde_json::from_str(&payload)?)
    }

    fn resolve_inner(
        &self,
        source: &KnowledgeId,
        current: &KnowledgeId,
        depth: u8,
    ) -> Result<IdentityResolution> {
        if depth > 32 {
            return Err(EngineError::InvalidState(
                "redirect chain is too deep".into(),
            ));
        }
        let row = object_row(self.store.connection(), current)?
            .ok_or_else(|| EngineError::NotFound(format!("identity {current}")))?;
        match row.state {
            ObjectLifecycle::Active => Ok(IdentityResolution::Active {
                id: current.clone(),
            }),
            ObjectLifecycle::Merged => {
                let target = self.store.connection().query_row(
                    "SELECT target_id FROM identity_redirect WHERE source_id = ?1",
                    [current.as_str()],
                    |row| row.get::<_, String>(0),
                )?;
                let target = KnowledgeId::from_value(target).map_err(EngineError::InvalidData)?;
                if target == *current {
                    return Err(EngineError::InvalidState("redirect cycle detected".into()));
                }
                match self.resolve_inner(source, &target, depth + 1)? {
                    IdentityResolution::Active { id } => Ok(IdentityResolution::Redirect {
                        source: source.clone(),
                        target: id,
                    }),
                    other => Ok(other),
                }
            }
            state => {
                let mut statement = self.store.connection().prepare(
                    "SELECT child_id FROM split_map WHERE original_id = ?1 ORDER BY child_id",
                )?;
                let children = statement
                    .query_map([current.as_str()], |row| row.get::<_, String>(0))?
                    .map(|row| KnowledgeId::from_value(row?).map_err(EngineError::InvalidData))
                    .collect::<Result<Vec<_>>>()?;
                Ok(IdentityResolution::Tombstone {
                    source: source.clone(),
                    state,
                    children,
                })
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ObjectRow {
    pub kind: KnowledgeKind,
    pub assertion_form: Option<AssertionForm>,
    pub state: ObjectLifecycle,
    pub head_revision: Option<RevisionId>,
    pub revision_no: u64,
}

pub(crate) fn object_row(
    connection: &Connection,
    knowledge_id: &KnowledgeId,
) -> Result<Option<ObjectRow>> {
    let row = connection
        .query_row(
            "SELECT kind,assertion_form,state,head_revision,revision_no
             FROM knowledge_object WHERE knowledge_id = ?1",
            [knowledge_id.as_str()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()?;
    row.map(|(kind, form, state, head, revision_no)| {
        Ok(ObjectRow {
            kind: parse_kind(&kind)?,
            assertion_form: form.as_deref().map(parse_form).transpose()?,
            state: parse_lifecycle(&state)?,
            head_revision: head
                .map(RevisionId::from_value)
                .transpose()
                .map_err(EngineError::InvalidData)?,
            revision_no: u64::try_from(revision_no)
                .map_err(|_| EngineError::InvalidData("negative revision number".into()))?,
        })
    })
    .transpose()
}

pub(crate) fn ensure_active_kind(
    connection: &Connection,
    knowledge_id: &KnowledgeId,
    expected: KnowledgeKind,
) -> Result<ObjectRow> {
    let row = object_row(connection, knowledge_id)?
        .ok_or_else(|| EngineError::NotFound(format!("knowledge object {knowledge_id}")))?;
    if row.state != ObjectLifecycle::Active || row.kind != expected {
        return Err(EngineError::InvalidState(format!(
            "{knowledge_id} is not an active {expected:?}"
        )));
    }
    Ok(row)
}

pub(crate) fn insert_new_object(
    transaction: &Transaction<'_>,
    knowledge_id: &KnowledgeId,
    payload: &CanonicalPayload,
    now: DateTime<Utc>,
) -> Result<RevisionEnvelope> {
    insert_new_object_with_trust(
        transaction,
        knowledge_id,
        payload,
        now,
        OriginTrust::ModelDerivedReviewed,
    )
}

fn insert_new_object_with_trust(
    transaction: &Transaction<'_>,
    knowledge_id: &KnowledgeId,
    payload: &CanonicalPayload,
    now: DateTime<Utc>,
    origin_trust: OriginTrust,
) -> Result<RevisionEnvelope> {
    transaction.execute(
        "INSERT INTO knowledge_object(
            knowledge_id,kind,assertion_form,state,head_revision,revision_no,created_at,updated_at
         ) VALUES (?1,?2,?3,'active',NULL,0,?4,?4)",
        params![
            knowledge_id.as_str(),
            kind_str(payload.kind()),
            payload.assertion_form().map(form_str),
            now.to_rfc3339()
        ],
    )?;
    insert_revision(transaction, knowledge_id, payload, 1, now, origin_trust)
}

/// Read the immutable `origin_trust` recorded for one revision.
pub fn origin_trust_for_revision(conn: &Connection, revision_id: &str) -> Result<OriginTrust> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT origin_trust FROM knowledge_revision WHERE revision_id = ?1",
            [revision_id],
            |row| row.get(0),
        )
        .optional()?;
    let raw = raw.ok_or_else(|| EngineError::NotFound(format!("revision {revision_id}")))?;
    OriginTrust::from_db_str(&raw).ok_or_else(|| {
        EngineError::InvalidData(format!(
            "unknown origin_trust value {raw} on revision {revision_id}"
        ))
    })
}

pub(crate) fn finalize(
    transaction: &Transaction<'_>,
    operation: &str,
    control: &CommandControl,
    request_hash: &ContentHash,
    receipt: &mut CommandReceipt,
    now: DateTime<Utc>,
) -> Result<()> {
    transaction.execute(
        "INSERT INTO cleaning_changeset(
            changeset_id,idempotency_key,operation,actor,reason,request_hash,result_json,status,created_at
         ) VALUES (?1,?2,?3,?4,?5,?6,'{}','committed',?7)",
        params![
            receipt.changeset_id.as_str(),
            control.idempotency_key,
            operation,
            control.actor,
            control.reason,
            request_hash.as_str(),
            now.to_rfc3339()
        ],
    )?;
    transaction.execute(
        "INSERT INTO canonical_commit(changeset_id,created_at) VALUES (?1,?2)",
        params![receipt.changeset_id.as_str(), now.to_rfc3339()],
    )?;
    receipt.commit_seq = transaction.last_insert_rowid() as u64;
    let result_json = serde_json::to_string(receipt)?;
    transaction.execute(
        "UPDATE cleaning_changeset SET result_json = ?2 WHERE changeset_id = ?1",
        params![receipt.changeset_id.as_str(), result_json],
    )?;
    transaction.execute(
        "INSERT INTO outbox(event_id,event_kind,payload_json,commit_seq) VALUES (?1,?2,?3,?4)",
        params![
            uuid::Uuid::new_v4().to_string(),
            format!("canonical.{operation}"),
            serde_json::to_string(receipt)?,
            receipt.commit_seq as i64
        ],
    )?;
    // Idempotent replays return before finalize; real Canonical changes and G commit together.
    crate::retrieval::advance_retrieval_generation(transaction)?;
    Ok(())
}

pub(crate) fn existing_receipt(
    transaction: &Transaction<'_>,
    control: &CommandControl,
    request_hash: &ContentHash,
) -> Result<Option<CommandReceipt>> {
    let row = transaction
        .query_row(
            "SELECT request_hash,result_json FROM cleaning_changeset WHERE idempotency_key = ?1",
            [&control.idempotency_key],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    match row {
        None => Ok(None),
        Some((hash, result)) if hash == request_hash.as_str() => {
            Ok(Some(serde_json::from_str(&result)?))
        }
        Some(_) => Err(EngineError::InvalidState(
            "idempotency key is already bound to a different request".into(),
        )),
    }
}

pub(crate) fn request_hash(request: &Value) -> Result<ContentHash> {
    Ok(ContentHash::from_bytes(&serde_json::to_vec(request)?))
}

pub(crate) fn parse_time(value: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(value)
        .map_err(|_| EngineError::InvalidData(format!("invalid RFC3339 timestamp {value}")))?
        .with_timezone(&Utc))
}

fn insert_revision(
    transaction: &Transaction<'_>,
    knowledge_id: &KnowledgeId,
    payload: &CanonicalPayload,
    revision_no: u64,
    now: DateTime<Utc>,
    origin_trust: OriginTrust,
) -> Result<RevisionEnvelope> {
    let payload_json = serde_json::to_string(payload)?;
    let content_hash = ContentHash::from_bytes(payload_json.as_bytes());
    let revision_id = RevisionId::new();
    transaction.execute(
        "INSERT INTO knowledge_revision(
            revision_id,knowledge_id,revision_no,payload_json,content_hash,recorded_from,recorded_to,origin_trust
         ) VALUES (?1,?2,?3,?4,?5,?6,NULL,?7)",
        params![
            revision_id.as_str(),
            knowledge_id.as_str(),
            revision_no as i64,
            payload_json,
            content_hash.as_str(),
            now.to_rfc3339(),
            origin_trust.as_str()
        ],
    )?;
    Ok(RevisionEnvelope {
        knowledge_id: knowledge_id.clone(),
        revision_id,
        revision_no,
        recorded_from: now,
        recorded_to: None,
    })
}

pub(crate) fn validate_relation_targets(
    transaction: &Transaction<'_>,
    object_id: &KnowledgeId,
    payload: &CanonicalPayload,
) -> Result<()> {
    let CanonicalPayload::Assertion(assertion) = payload else {
        return Ok(());
    };
    let Some(relation) = &assertion.relation else {
        return Ok(());
    };
    let mut roles = HashSet::new();
    for participant in &relation.participants {
        if !roles.insert((&participant.role_id, participant.ordinal)) {
            return Err(EngineError::InvalidData(
                "duplicate relation role ordinal".into(),
            ));
        }
        if let ParticipantTarget::Knowledge { id, basis_revision } = &participant.target {
            if id == object_id {
                return Err(EngineError::InvalidData(
                    "direct assertion self-reference is forbidden".into(),
                ));
            }
            let target = object_row(transaction, id)?
                .ok_or_else(|| EngineError::NotFound(format!("relation target {id}")))?;
            if target.state != ObjectLifecycle::Active {
                return Err(EngineError::InvalidState(format!(
                    "relation target {id} is not active"
                )));
            }
            if let Some(basis) = basis_revision {
                let exists: Option<String> = transaction
                    .query_row(
                        "SELECT revision_id FROM knowledge_revision
                         WHERE revision_id = ?1 AND knowledge_id = ?2",
                        params![basis.as_str(), id.as_str()],
                        |row| row.get(0),
                    )
                    .optional()?;
                if exists.is_none() {
                    return Err(EngineError::InvalidData(
                        "basis revision does not belong to target".into(),
                    ));
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn insert_participants(
    transaction: &Transaction<'_>,
    revision_id: &RevisionId,
    payload: &CanonicalPayload,
) -> Result<()> {
    let CanonicalPayload::Assertion(assertion) = payload else {
        return Ok(());
    };
    let Some(relation) = &assertion.relation else {
        return Ok(());
    };
    for participant in &relation.participants {
        let (target, basis, literal, unit) = match &participant.target {
            ParticipantTarget::Knowledge { id, basis_revision } => (
                Some(id.as_str()),
                basis_revision.as_ref().map(|v| v.as_str()),
                None,
                None,
            ),
            ParticipantTarget::Literal { value, unit } => {
                (None, None, Some(value.as_str()), unit.as_deref())
            }
        };
        transaction.execute(
            "INSERT INTO relation_participant(
                revision_id,role_id,ordinal,target_id,basis_revision,literal_value,literal_unit
             ) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![
                revision_id.as_str(),
                participant.role_id,
                participant.ordinal,
                target,
                basis,
                literal,
                unit
            ],
        )?;
    }
    Ok(())
}

pub(crate) fn kind_str(kind: KnowledgeKind) -> &'static str {
    kind.as_str()
}

fn parse_kind(value: &str) -> Result<KnowledgeKind> {
    KnowledgeKind::from_db_str(value)
        .ok_or_else(|| EngineError::InvalidData(format!("unknown knowledge kind {value}")))
}

fn form_str(form: AssertionForm) -> &'static str {
    match form {
        AssertionForm::Claim => "claim",
        AssertionForm::Relation => "relation",
    }
}

fn parse_form(value: &str) -> Result<AssertionForm> {
    match value {
        "claim" => Ok(AssertionForm::Claim),
        "relation" => Ok(AssertionForm::Relation),
        _ => Err(EngineError::InvalidData(format!(
            "unknown assertion form {value}"
        ))),
    }
}

pub(crate) fn parse_lifecycle(value: &str) -> Result<ObjectLifecycle> {
    match value {
        "active" => Ok(ObjectLifecycle::Active),
        "draining" => Ok(ObjectLifecycle::Draining),
        "merged" => Ok(ObjectLifecycle::Merged),
        "split" => Ok(ObjectLifecycle::Split),
        "retracted" => Ok(ObjectLifecycle::Retracted),
        "deprecated" => Ok(ObjectLifecycle::Deprecated),
        "navigation_hidden" => Ok(ObjectLifecycle::NavigationHidden),
        _ => Err(EngineError::InvalidData(format!(
            "unknown lifecycle {value}"
        ))),
    }
}
