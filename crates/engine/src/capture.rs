//! Fast capture layer for Harness write-back.
//!
//! Agents observe things continuously — a decision, a gotcha, a preference —
//! but a Canonical publish needs evidence and a quality gate. Forcing every
//! observation through that path means agents simply stop recording, which is
//! how memory systems go stale.
//!
//! Captures are therefore instant and cheap. They land here, accumulate
//! corroboration, and are promoted into Canonical by consolidation once they
//! cross a threshold. Canonical stays the authority; captures are a staging
//! queue that makes writing fast without weakening the gate.

use crate::{EngineError, Result, Store};
use chrono::Utc;
use gswiki_domain::KnowledgeId;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

/// What a captured observation represents. The kind drives promotion policy:
/// preferences and decisions promote quickly; loose observations need repetition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureKind {
    /// A durable user or team preference.
    Preference,
    /// A choice that was made, with its rationale.
    Decision,
    /// A trap, failure mode, or non-obvious constraint.
    Gotcha,
    /// A verified fact about the environment or system.
    Fact,
    /// A pointer to an external artifact worth keeping.
    Reference,
}

impl CaptureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preference => "preference",
            Self::Decision => "decision",
            Self::Gotcha => "gotcha",
            Self::Fact => "fact",
            Self::Reference => "reference",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "preference" => Ok(Self::Preference),
            "decision" => Ok(Self::Decision),
            "gotcha" => Ok(Self::Gotcha),
            "fact" => Ok(Self::Fact),
            "reference" => Ok(Self::Reference),
            other => Err(EngineError::InvalidData(format!(
                "unknown capture kind {other}"
            ))),
        }
    }

    /// Corroborations needed before a capture is eligible for promotion.
    /// A preference stated once is usually real; a bare fact needs repetition.
    pub fn promotion_threshold(self) -> u32 {
        match self {
            Self::Preference | Self::Decision => 1,
            Self::Gotcha => 2,
            Self::Fact | Self::Reference => 2,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Capture {
    pub capture_id: String,
    pub harness_id: String,
    pub session_id: Option<String>,
    pub kind: String,
    pub content: String,
    pub subject: Option<String>,
    pub tags: Vec<String>,
    pub source_ref: Option<String>,
    pub confidence: f64,
    pub status: String,
    pub corroborations: i64,
    pub knowledge_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureInput {
    pub harness_id: String,
    pub session_id: Option<String>,
    pub kind: CaptureKind,
    pub content: String,
    pub subject: Option<String>,
    pub tags: Vec<String>,
    pub source_ref: Option<String>,
    pub confidence: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureResult {
    pub capture_id: String,
    /// True when an equivalent capture already existed; the counter was bumped.
    pub deduplicated: bool,
    pub corroborations: i64,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromotionOutcome {
    pub promoted: u64,
    pub merged: u64,
    pub expired: u64,
}

/// Record an observation. Idempotent on (harness, kind, normalized content):
/// a repeated observation increments corroboration rather than duplicating.
pub fn capture(store: &mut Store, input: CaptureInput) -> Result<CaptureResult> {
    let content = input.content.trim();
    if content.chars().count() < 8 {
        return Err(EngineError::InvalidData(
            "capture content must be at least 8 characters".into(),
        ));
    }
    if content.chars().count() > 4_000 {
        return Err(EngineError::InvalidData(
            "capture content must be at most 4000 characters".into(),
        ));
    }
    if input.harness_id.trim().is_empty() || input.harness_id.chars().count() > 80 {
        return Err(EngineError::InvalidData(
            "harness_id must contain 1..=80 characters".into(),
        ));
    }
    let confidence = input.confidence.unwrap_or(0.6);
    if !(0.0..=1.0).contains(&confidence) {
        return Err(EngineError::InvalidData(
            "confidence must be within 0..=1".into(),
        ));
    }

    let normalized = normalize(content);
    let kind = input.kind.as_str();
    let now = Utc::now().to_rfc3339();

    let capture_id = format!("cap_{}", uuid::Uuid::new_v4().simple());
    let tags = input.tags.join(" ");
    let inserted_subject = resolve_subject(None, input.subject.as_deref(), content)?;
    let transaction = store.connection_mut().transaction()?;
    let inserted = transaction.execute(
        "INSERT INTO canonical_capture(
            capture_id,harness_id,session_id,kind,content,normalized,subject,tags,
            source_ref,confidence,status,corroborations,knowledge_id,created_at,updated_at
         )
         SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'pending',1,NULL,?11,?11
         WHERE NOT EXISTS (
             SELECT 1 FROM canonical_capture
             WHERE harness_id=?2 AND kind=?4 AND (normalized=?6 OR normalized=?5)
               AND status IN ('pending','promoted')
         )
         ON CONFLICT(harness_id,kind,normalized) WHERE status IN ('pending','promoted')
         DO NOTHING",
        params![
            capture_id,
            input.harness_id,
            input.session_id,
            kind,
            content,
            normalized,
            inserted_subject,
            tags,
            input.source_ref,
            confidence,
            now
        ],
    )?;
    let existing = find_active_capture_on_connection(
        &transaction,
        &input.harness_id,
        kind,
        &normalized,
        content,
    )?
    .ok_or_else(|| EngineError::InvalidState("capture upsert returned no row".into()))?;
    let subject = resolve_subject(Some(&existing), input.subject.as_deref(), content)?;
    let (corroborations, deduplicated) = if inserted == 0 {
        let corroborations = transaction.query_row(
            "UPDATE canonical_capture
             SET corroborations=corroborations+1,confidence=MAX(confidence,?2),
                 updated_at=?3,subject=?4
             WHERE capture_id=?1
             RETURNING corroborations",
            params![existing.capture_id, confidence, now, subject],
            |row| row.get(0),
        )?;
        (corroborations, true)
    } else {
        (existing.corroborations, false)
    };
    let result = CaptureResult {
        capture_id: existing.capture_id,
        deduplicated,
        corroborations,
        status: existing.status,
    };
    transaction.commit()?;
    Ok(result)
}

/// List captures, newest first. Harnesses use this to review what they recorded.
pub fn list_captures(
    store: &Store,
    harness_id: Option<&str>,
    status: Option<&str>,
    limit: u32,
) -> Result<Vec<Capture>> {
    let limit = i64::from(limit.clamp(1, 500));
    let harness = harness_id.unwrap_or("");
    let status = status.unwrap_or("");
    let mut statement = store.connection().prepare(
        "SELECT capture_id,harness_id,session_id,kind,content,subject,tags,source_ref,
                confidence,status,corroborations,knowledge_id,created_at,updated_at
         FROM canonical_capture
         WHERE (?1 = '' OR harness_id = ?1) AND (?2 = '' OR status = ?2)
         ORDER BY created_at DESC LIMIT ?3",
    )?;
    let rows = statement.query_map(params![harness, status, limit], capture_from_row)?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Find either the current normalized identity or the legacy staging identity.
/// Legacy staging rows used trimmed content directly instead of normalized text.
pub(crate) fn find_active_capture_on_connection(
    connection: &rusqlite::Connection,
    harness_id: &str,
    kind: &str,
    normalized: &str,
    legacy_normalized: &str,
) -> Result<Option<Capture>> {
    connection
        .query_row(
            "SELECT capture_id,harness_id,session_id,kind,content,subject,tags,source_ref,
                    confidence,status,corroborations,knowledge_id,created_at,updated_at
             FROM canonical_capture
             WHERE harness_id=?1 AND kind=?2
               AND (normalized=?3 OR normalized=?4)
               AND status IN ('pending','promoted')
             ORDER BY CASE status WHEN 'promoted' THEN 0 ELSE 1 END,updated_at DESC
             LIMIT 1",
            params![harness_id, kind, normalized, legacy_normalized],
            capture_from_row,
        )
        .optional()
        .map_err(Into::into)
}

fn capture_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Capture> {
    Ok(Capture {
        capture_id: row.get(0)?,
        harness_id: row.get(1)?,
        session_id: row.get(2)?,
        kind: row.get(3)?,
        content: row.get(4)?,
        subject: row.get(5)?,
        tags: row
            .get::<_, String>(6)?
            .split_whitespace()
            .map(str::to_owned)
            .collect(),
        source_ref: row.get(7)?,
        confidence: row.get(8)?,
        status: row.get(9)?,
        corroborations: row.get(10)?,
        knowledge_id: row.get(11)?,
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
    })
}

pub(crate) fn normalize(content: &str) -> String {
    content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// 从内容派生对象名：取首行、折叠空白、按字符安全地截到 30 字。
pub(crate) fn derive_subject(content: &str) -> String {
    let first_line = content.lines().next().unwrap_or_default();
    let collapsed = first_line.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(30).collect()
}

/// Resolve an explicit or derived subject without silently changing an existing
/// observation's semantic identity.
pub(crate) fn resolve_subject(
    existing: Option<&Capture>,
    requested_subject: Option<&str>,
    content: &str,
) -> Result<String> {
    let requested = requested_subject
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let existing_subject = existing.and_then(|capture| {
        capture
            .subject
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                let derived = derive_subject(&capture.content);
                (!derived.is_empty()).then_some(derived)
            })
    });
    if let Some(existing_subject) = existing_subject {
        if requested.is_some_and(|requested| requested != existing_subject.as_str()) {
            return Err(EngineError::InvalidData(
                "capture subject conflicts with the existing observation".into(),
            ));
        }
        return Ok(existing_subject);
    }
    Ok(requested
        .map(str::to_owned)
        .unwrap_or_else(|| derive_subject(content)))
}

/// Captures eligible for promotion: pending, corroborated enough, and recent
/// enough that the observation is still true.
pub fn promotable(store: &Store, limit: u32) -> Result<Vec<Capture>> {
    let limit = i64::from(limit.clamp(1, 200));
    let mut all = list_captures(store, None, Some("pending"), 500)?;
    all.retain(|capture| {
        let threshold = CaptureKind::parse(&capture.kind)
            .map(CaptureKind::promotion_threshold)
            .unwrap_or(2);
        i64::from(threshold) <= capture.corroborations
    });
    all.truncate(limit as usize);
    Ok(all)
}

/// Mark a capture promoted and record which knowledge object it became.
pub fn mark_promoted(store: &Store, capture_id: &str, knowledge_id: &KnowledgeId) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    let changed = store.connection().execute(
        "UPDATE canonical_capture
         SET status='promoted', knowledge_id=?2, updated_at=?3
         WHERE capture_id=?1 AND status='pending'",
        params![capture_id, knowledge_id.as_str(), now],
    )?;
    if changed == 0 {
        let existing: Option<(String, Option<String>)> = store
            .connection()
            .query_row(
                "SELECT status,knowledge_id FROM canonical_capture WHERE capture_id=?1",
                [capture_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if existing.is_some_and(|(status, id)| {
            status == "promoted" && id.as_deref() == Some(knowledge_id.as_str())
        }) {
            return Ok(());
        }
        return Err(EngineError::NotFound(format!(
            "pending capture {capture_id}"
        )));
    }
    Ok(())
}

/// Expire captures that were never corroborated within the retention window.
///
/// A single unrepeated observation is the weakest memory signal; keeping it
/// forever inflates the queue and dilutes recall. Expired rows stay for audit.
pub fn expire_stale(store: &Store, older_than_days: i64) -> Result<u64> {
    let now = Utc::now();
    let cutoff = (now - chrono::Duration::days(older_than_days.max(1))).to_rfc3339();
    let changed = store.connection().execute(
        "UPDATE canonical_capture SET status='expired',updated_at=?2
         WHERE status='pending' AND updated_at<?1
           AND (
             (
               (subject IS NULL OR trim(subject,' '||char(9)||char(10)||char(13))='')
               AND trim(
                 CASE WHEN instr(content,char(10))>0
                   THEN substr(content,1,instr(content,char(10))-1)
                   ELSE content
                 END,
                 ' '||char(9)||char(10)||char(13)
               )=''
             )
             OR (kind='preference' AND corroborations<?3)
             OR (kind='decision' AND corroborations<?4)
             OR (kind='gotcha' AND corroborations<?5)
             OR (kind='fact' AND corroborations<?6)
             OR (kind='reference' AND corroborations<?7)
           )",
        params![
            cutoff,
            now.to_rfc3339(),
            i64::from(CaptureKind::Preference.promotion_threshold()),
            i64::from(CaptureKind::Decision.promotion_threshold()),
            i64::from(CaptureKind::Gotcha.promotion_threshold()),
            i64::from(CaptureKind::Fact.promotion_threshold()),
            i64::from(CaptureKind::Reference.promotion_threshold()),
        ],
    )?;
    Ok(changed as u64)
}

/// Capture backlog counters for the self-management panel.
pub fn capture_report(store: &Store) -> Result<serde_json::Value> {
    let mut statement = store
        .connection()
        .prepare("SELECT status, COUNT(*) FROM canonical_capture GROUP BY status")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut by_status = serde_json::Map::new();
    let mut total = 0_i64;
    for row in rows {
        let (status, count) = row?;
        total += count;
        by_status.insert(status, serde_json::json!(count));
    }
    Ok(serde_json::json!({
        "captures": total,
        "by_status": by_status,
    }))
}
