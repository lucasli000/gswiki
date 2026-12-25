//! Usage history for base-level activation.
//!
//! A returned result set is the evidence that an object was used: ACT-R's base-level
//! activation counts how often a chunk is retrieved, and a slice is exactly that
//! retrieval event. Recording is best-effort by design — losing a statistic must never
//! fail a read, and a failed write here cannot corrupt knowledge.

use crate::{Result, Store};
use rusqlite::params;

/// Record that these objects were returned to a caller.
///
/// Aggregated (count + last seen) with one upsert per object. Failures are swallowed by
/// the caller's convention; this function still reports them so a background job can.
pub fn record_retrieval(store: &Store, knowledge_ids: &[String]) -> Result<u64> {
    if knowledge_ids.is_empty() {
        return Ok(0);
    }
    let now = chrono::Utc::now().to_rfc3339();
    let transaction = store.connection().unchecked_transaction()?;
    let mut written = 0_u64;
    {
        let mut statement = transaction.prepare(
            "INSERT INTO canonical_access_stat(knowledge_id, access_count, last_accessed_at)
             VALUES (?1, 1, ?2)
             ON CONFLICT(knowledge_id) DO UPDATE SET
                access_count = access_count + 1,
                last_accessed_at = excluded.last_accessed_at",
        )?;
        for id in knowledge_ids {
            statement.execute(params![id, now])?;
            written += 1;
        }
    }
    if written > 0 {
        crate::retrieval::advance_retrieval_generation(&transaction)?;
    }
    transaction.commit()?;
    Ok(written)
}

/// `(access_count, days_since_last_access)` for one object.
pub fn usage_for(store: &Store, knowledge_id: &str) -> Result<Option<(u32, f64)>> {
    let row: Option<(i64, String)> = store
        .connection()
        .query_row(
            "SELECT access_count, last_accessed_at FROM canonical_access_stat WHERE knowledge_id = ?1",
            [knowledge_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok();
    Ok(row.map(|(count, at)| {
        let days = chrono::DateTime::parse_from_rfc3339(&at)
            .map(|parsed| {
                (chrono::Utc::now() - parsed.with_timezone(&chrono::Utc))
                    .num_seconds()
                    .max(0) as f64
                    / 86_400.0
            })
            .unwrap_or(0.0);
        (count.max(0) as u32, days)
    }))
}
