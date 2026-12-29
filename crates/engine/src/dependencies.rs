//! [修改内容→影响范围→验证方式]
//! 提供认知依赖过期查询与本地文件 sha256 刷新辅助（供 M2/M3 与检索降权调用）。
//! 只访问调用方传入的 Connection 和 dependency locator 指向的本地文件（上限 32MB）；
//! 不持有全局连接、不创建后台任务，由 dependencies 集成测试验证。

use crate::{EngineError, Result};
use rusqlite::{params, params_from_iter, Connection};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::Read;
use std::path::Path;

const MAX_FILE_HASH_BYTES: u64 = 32 * 1024 * 1024;
const QUERY_CHUNK: usize = 500;

/// Return the subset of `ids` that have at least one stale row (`is_stale = 1`)
/// in `cognitive_dependencies`. Empty `ids` returns an empty set without querying.
pub fn list_stale_knowledge_ids(conn: &Connection, ids: &[String]) -> Result<HashSet<String>> {
    let mut stale = HashSet::new();
    for chunk in ids.chunks(QUERY_CHUNK) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT DISTINCT knowledge_id FROM cognitive_dependencies
             WHERE is_stale = 1 AND knowledge_id IN ({placeholders})"
        );
        let mut statement = conn.prepare(&sql)?;
        let rows = statement
            .query_map(params_from_iter(chunk.iter().map(String::as_str)), |row| {
                row.get::<_, String>(0)
            })?;
        for row in rows {
            stale.insert(row?);
        }
    }
    Ok(stale)
}

fn sha256_file_bounded(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_HASH_BYTES {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut reader = file.take(MAX_FILE_HASH_BYTES + 1);
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let read = reader.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > MAX_FILE_HASH_BYTES {
            return None;
        }
        hasher.update(&buffer[..read]);
    }
    Some(hex::encode(hasher.finalize()))
}

/// Recompute sha256 for every `file_sha256` dependency row and update
/// `last_checked_hash` and `is_stale` (`1` on mismatch or missing/unreadable file,
/// `0` on match). Returns the number of `file_sha256` rows marked stale this round.
pub fn refresh_file_dependencies(conn: &Connection) -> Result<u64> {
    let rows: Vec<(String, String, String, String)> = {
        let mut statement = conn.prepare(
            "SELECT knowledge_id, dependency_type, locator, expected_hash
             FROM cognitive_dependencies WHERE dependency_type = 'file_sha256'",
        )?;
        let mapped = statement.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };

    let mut stale_count = 0_u64;
    for (knowledge_id, dependency_type, locator, expected_hash) in rows {
        let actual_hash = sha256_file_bounded(Path::new(&locator));
        let matches = actual_hash
            .as_deref()
            .map(|hash| expected_hash.trim().eq_ignore_ascii_case(hash))
            .unwrap_or(false);
        let is_stale: i64 = if matches { 0 } else { 1 };
        if is_stale == 1 {
            stale_count += 1;
        }
        let updated = conn.execute(
            "UPDATE cognitive_dependencies
             SET last_checked_hash = ?1, is_stale = ?2
             WHERE knowledge_id = ?3 AND dependency_type = ?4 AND locator = ?5",
            params![
                actual_hash,
                is_stale,
                knowledge_id,
                dependency_type,
                locator
            ],
        )?;
        if updated != 1 {
            return Err(EngineError::InvalidState(format!(
                "cognitive dependency row vanished during refresh: {locator}"
            )));
        }
    }
    Ok(stale_count)
}
