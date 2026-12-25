//! Persistent retrieval generation (G) for fresh Search chain identity.
//! Decision/run/audit/chain writes never advance G; writer slices call the advance
//! helper inside their own transaction so readers see one consistent generation.

use crate::{EngineError, Result};
use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};

/// Read the persisted generation. A missing legacy row has the same meaning as G=0.
pub fn retrieval_generation(connection: &Connection) -> Result<u64> {
    let value: Option<String> = connection
        .query_row(
            "SELECT value FROM canonical_search_meta WHERE key='retrieval_generation'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    value
        .map(|value| {
            value.parse::<u64>().map_err(|error| {
                EngineError::InvalidData(format!("invalid retrieval_generation: {error}"))
            })
        })
        .transpose()
        .map(|value| value.unwrap_or(0))
}

/// Idempotently initialize G without changing schema version or resetting an existing value.
pub(crate) fn ensure_retrieval_generation(connection: &Connection) -> Result<()> {
    connection.execute(
        "INSERT OR IGNORE INTO canonical_search_meta(key,value)
         VALUES('retrieval_generation','0')",
        [],
    )?;
    Ok(())
}

/// Advance G inside the caller's SQLite transaction. Audit and cache writes do not call this.
pub fn advance_retrieval_generation(connection: &Connection) -> Result<u64> {
    let changed = connection.execute(
        "UPDATE canonical_search_meta
         SET value=CAST(CAST(value AS INTEGER)+1 AS TEXT)
         WHERE key='retrieval_generation'",
        [],
    )?;
    if changed != 1 {
        return Err(EngineError::InvalidState(
            "retrieval_generation is not initialized".into(),
        ));
    }
    retrieval_generation(connection)
}

/// Fingerprint ordered JSON rows containing only effective projection fields.
/// Callers exclude persistence timestamps so a no-op rebuild cannot invalidate G.
/// Rebuild callers roll back the transaction when before/after fingerprints match.
pub(crate) fn projection_fingerprint(connection: &Connection, row_query: &str) -> Result<[u8; 32]> {
    let mut statement = connection.prepare(row_query)?;
    let mut rows = statement.query([])?;
    let mut hasher = Sha256::new();
    let mut count = 0_u64;
    while let Some(row) = rows.next()? {
        let row_json: String = row.get(0)?;
        hasher.update((row_json.len() as u64).to_be_bytes());
        hasher.update(row_json.as_bytes());
        count += 1;
    }
    hasher.update(count.to_be_bytes());
    Ok(hasher.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;

    #[test]
    fn advance_is_transactional_and_initialization_does_not_reset_g() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let connection = store.connection();
        assert_eq!(retrieval_generation(connection).unwrap(), 0);
        connection.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert_eq!(advance_retrieval_generation(connection).unwrap(), 1);
        assert_eq!(retrieval_generation(connection).unwrap(), 1);
        connection.execute_batch("ROLLBACK").unwrap();
        assert_eq!(retrieval_generation(connection).unwrap(), 0);

        connection.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert_eq!(advance_retrieval_generation(connection).unwrap(), 1);
        connection.execute_batch("COMMIT").unwrap();
        ensure_retrieval_generation(connection).unwrap();
        assert_eq!(retrieval_generation(connection).unwrap(), 1);
    }
}
