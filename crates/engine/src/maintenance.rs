//! Retention and backups: the explicit operations that keep a data directory bounded
//! and restorable.
//!
//! Deleting history is a decision, not a background optimisation, so every operation here
//! is a command with a dry-run mode. The file layout matters: artifacts are content
//! addressed and sharded, assets are named by hash, and the database is the only piece
//! that needs a consistent snapshot.

use crate::{EngineError, Result, Store};
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fs, io::Read, path::Path};

#[derive(Debug, Clone, Serialize)]
pub struct GcReport {
    pub dry_run: bool,
    pub keep_days: i64,
    pub audits_deleted: u64,
    pub outbox_events_deleted: u64,
    pub artifacts_scanned: u64,
    pub artifacts_deleted: u64,
    pub bytes_freed: u64,
}

/// Delete history older than `keep_days`, then remove artifact files nothing references.
///
/// Authoritative references are the surviving audit attachments plus every durable
/// recall decision's fusion root. The same union drives dry-run and real sweeps.
/// Files are content addressed, so readers either finish before deletion or see a
/// clear NotFound, never a torn file.
pub fn gc(store: &mut Store, keep_days: i64, dry_run: bool) -> Result<GcReport> {
    let keep_days = keep_days.clamp(1, 3650);
    let cutoff = (Utc::now() - Duration::days(keep_days)).to_rfc3339();
    let mut report = GcReport {
        dry_run,
        keep_days,
        audits_deleted: 0,
        outbox_events_deleted: 0,
        artifacts_scanned: 0,
        artifacts_deleted: 0,
        bytes_freed: 0,
    };

    // Audit rows are the artifact reference table; delete references first so the
    // foreign key never blocks the parent delete.
    let old_operations: Vec<String> = {
        let mut statement = store
            .connection()
            .prepare("SELECT operation_id FROM audit_operations WHERE created_at < ?1")?;
        let rows = statement.query_map([&cutoff], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    report.audits_deleted = old_operations.len() as u64;

    let outbox_candidates: u64 = store.connection().query_row(
        "SELECT COUNT(*) FROM outbox
         WHERE (processed_at IS NOT NULL AND processed_at < ?1)
            OR (dead_at IS NOT NULL AND dead_at < ?1)",
        [&cutoff],
        |row| row.get::<_, i64>(0),
    )? as u64;
    report.outbox_events_deleted = outbox_candidates;

    let referenced: HashSet<String> = if dry_run {
        referenced_artifact_ids(store.connection())?
    } else {
        let transaction = store.connection_mut().transaction()?;
        for operation_id in &old_operations {
            transaction.execute(
                "DELETE FROM canonical_search_run WHERE operation_id = ?1",
                [operation_id],
            )?;
            transaction.execute(
                "DELETE FROM audit_artifacts WHERE operation_id = ?1",
                [operation_id],
            )?;
            transaction.execute(
                "DELETE FROM audit_operations WHERE operation_id = ?1",
                [operation_id],
            )?;
        }
        transaction.execute(
            "DELETE FROM outbox
             WHERE (processed_at IS NOT NULL AND processed_at < ?1)
                OR (dead_at IS NOT NULL AND dead_at < ?1)",
            [&cutoff],
        )?;
        transaction.commit()?;
        referenced_artifact_ids(store.connection())?
    };

    let root = store.root().join("artifacts");
    if root.is_dir() {
        for shard in fs::read_dir(&root)? {
            let shard = shard?;
            if !shard.file_type()?.is_dir() {
                continue;
            }
            for entry in fs::read_dir(shard.path())? {
                let entry = entry?;
                let path = entry.path();
                let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                    continue;
                };
                let artifact_id = format!("art_{stem}");
                report.artifacts_scanned += 1;
                if referenced.contains(&artifact_id) {
                    continue;
                }
                report.artifacts_deleted += 1;
                let bytes = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
                report.bytes_freed += bytes;
                if !dry_run {
                    fs::remove_file(&path)?;
                }
            }
        }
    }
    Ok(report)
}

fn referenced_artifact_ids(connection: &rusqlite::Connection) -> Result<HashSet<String>> {
    let mut statement = connection.prepare(
        "SELECT DISTINCT artifact_id FROM audit_artifacts
         UNION
         SELECT DISTINCT json_extract(fusion_root_json,'$.artifact_id')
         FROM canonical_recall_decision",
    )?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<std::result::Result<HashSet<_>, _>>()?)
}

/// [修改内容→影响范围→验证方式] 新增 outbox 已处理历史专用分批清理：只删除同时满足
/// `processed_at IS NOT NULL AND dead_at IS NULL` 且落在「最新 max_keep 条 ∪ 最近 min_age_days 天」
/// 保留并集之外的行；绝不触碰未处理行、死信行、`audit_operations` 或磁盘 `artifacts`。
/// 影响范围：仅 `outbox` 表中满足上述安全谓词的已处理行；每批 ≤2000 行独立短事务提交，
/// 单次调用删除总量受钳制后的 `max_delete_per_call` 限制，批间短暂让出写锁。
/// 验证方式：本文件 `maintenance::tests` 的 `prune_processed_outbox_*` 单元测试。
pub fn prune_processed_outbox(
    store: &mut Store,
    max_keep: i64,
    min_age_days: i64,
    max_delete_per_call: i64,
) -> Result<u64> {
    use rusqlite::OptionalExtension;

    const MAX_KEEP_LIMIT: i64 = 1_000_000;
    const MAX_AGE_DAYS_LIMIT: i64 = 3_650;
    const MAX_DELETE_PER_CALL_CAP: i64 = 100_000;
    const BATCH_SIZE: i64 = 2_000;

    let max_keep = max_keep.clamp(0, MAX_KEEP_LIMIT);
    let min_age_days = min_age_days.clamp(0, MAX_AGE_DAYS_LIMIT);
    let max_total = max_delete_per_call.clamp(1, MAX_DELETE_PER_CALL_CAP);
    // processed_at is stored as RFC3339 (`...T...+00:00`); wrap both sides in datetime()
    // so it compares by instant against UTC `now` and also accepts plain SQLite datetimes.
    let age_modifier = if min_age_days == 0 {
        "0 days".to_owned()
    } else {
        format!("-{min_age_days} days")
    };

    // Top-max_keep rows all have composite key (COALESCE(commit_seq, rowid), rowid) >= cutoff.
    // Computing this boundary once means deleting older batches never shrinks the keep set.
    let keep_cutoff: Option<(i64, i64)> = if max_keep == 0 {
        None
    } else {
        let boundary: Option<(i64, i64)> = store
            .connection()
            .query_row(
                "SELECT COALESCE(commit_seq, rowid), rowid
             FROM outbox
             WHERE processed_at IS NOT NULL AND dead_at IS NULL
             ORDER BY COALESCE(commit_seq, rowid) DESC, rowid DESC
             LIMIT 1 OFFSET ?1",
                rusqlite::params![max_keep - 1],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?;
        match boundary {
            Some(pair) => Some(pair),
            None => return Ok(0),
        }
    };
    let (cutoff_key, cutoff_rowid) = match keep_cutoff {
        Some((key, rowid)) => (Some(key), rowid),
        None => (None, 0),
    };

    let mut deleted_total: i64 = 0;
    while deleted_total < max_total {
        let batch_limit = BATCH_SIZE.min(max_total - deleted_total);
        let deleted_now = {
            let tx = store.connection().unchecked_transaction()?;
            let deleted = tx.execute(
                "DELETE FROM outbox
                 WHERE rowid IN (
                     SELECT rowid FROM outbox
                     WHERE processed_at IS NOT NULL
                       AND dead_at IS NULL
                       AND datetime(processed_at) < datetime('now', ?1)
                       AND (
                            ?2 IS NULL
                            OR COALESCE(commit_seq, rowid) < ?2
                            OR (COALESCE(commit_seq, rowid) = ?2 AND rowid < ?3)
                       )
                     ORDER BY rowid ASC
                     LIMIT ?4
                 )",
                rusqlite::params![age_modifier, cutoff_key, cutoff_rowid, batch_limit],
            )?;
            tx.commit()?;
            deleted as i64
        };
        deleted_total += deleted_now;
        if deleted_now < batch_limit {
            break;
        }
        if deleted_total < max_total {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    Ok(deleted_total as u64)
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupVerification {
    /// "full" for packages written by `gswiki backup`, "db_only" for a raw SQLite
    /// snapshot with a sibling `gswiki.db.sha256` file.
    pub kind: String,
    pub database_sha256: String,
    pub integrity: String,
    pub schema_version: i64,
    pub manifest: Option<BackupManifest>,
    pub artifact_files: Option<u64>,
    pub asset_files: Option<u64>,
    pub note: String,
}

/// Verify an on-disk backup without restoring it.
///
/// - A full backup must match its manifest hash, file counts and SQLite integrity.
/// - A raw DB-only snapshot (e.g. `sqlite3 .backup` + `sha256sum`) is verified against
///   its recorded hash and SQLite integrity; it has no artifact copy by design.
pub fn verify_backup(from: &Path) -> Result<BackupVerification> {
    let database = from.join("gswiki.db");
    if !database.is_file() {
        return Err(EngineError::NotFound(format!(
            "no database in backup {}",
            from.display()
        )));
    }
    let database_sha256 = sha256_file(&database)?;
    let connection = rusqlite::Connection::open_with_flags(
        &database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let integrity: String = connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        return Err(EngineError::InvalidData(format!(
            "backup database failed integrity_check: {integrity}"
        )));
    }
    let schema_version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;

    let manifest_path = from.join("manifest.json");
    if manifest_path.is_file() {
        let manifest: BackupManifest = serde_json::from_str(&fs::read_to_string(&manifest_path)?)?;
        if database_sha256 != manifest.database_sha256 {
            return Err(EngineError::InvalidData(
                "backup database hash does not match its manifest".into(),
            ));
        }
        let artifact_files = count_tree(&from.join("artifacts"))?;
        let asset_files = count_tree(&from.join("assets"))?;
        if artifact_files != manifest.artifact_files || asset_files != manifest.asset_files {
            return Err(EngineError::InvalidData(format!(
                "backup file counts differ from manifest: artifacts {artifact_files}/{} assets {asset_files}/{}",
                manifest.artifact_files, manifest.asset_files
            )));
        }
        return Ok(BackupVerification {
            kind: "full".into(),
            database_sha256,
            integrity,
            schema_version,
            manifest: Some(manifest),
            artifact_files: Some(artifact_files),
            asset_files: Some(asset_files),
            note: "full backup verified".into(),
        });
    }

    // Raw snapshot path: require the recorded hash to be meaningful.
    let sha_path = from.join("gswiki.db.sha256");
    if !sha_path.is_file() {
        return Err(EngineError::InvalidData(format!(
            "{} has neither manifest.json nor gswiki.db.sha256",
            from.display()
        )));
    }
    let recorded = fs::read_to_string(&sha_path)?
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if recorded != database_sha256 {
        return Err(EngineError::InvalidData(
            "raw database snapshot hash does not match gswiki.db.sha256".into(),
        ));
    }
    Ok(BackupVerification {
        kind: "db_only".into(),
        database_sha256,
        integrity,
        schema_version,
        manifest: None,
        artifact_files: None,
        asset_files: None,
        note: "raw DB snapshot verified; it has no artifact copy (use a full backup to restore a complete data directory)".into(),
    })
}

fn count_tree(path: &Path) -> Result<u64> {
    if !path.is_dir() {
        return Ok(0);
    }
    let mut files = 0_u64;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            files += count_tree(&entry.path())?;
        } else if entry.file_type()?.is_file() {
            files += 1;
        }
    }
    Ok(files)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupManifest {
    pub format: u32,
    pub created_at: String,
    pub schema_version: i64,
    pub database_bytes: u64,
    pub database_sha256: String,
    pub artifact_files: u64,
    pub asset_files: u64,
    /// Secrets are deliberately not part of a backup: a backup copy is not a credential
    /// store, and restoring a stale token would be worse than asking for it again.
    pub includes_secrets: bool,
}

/// Snapshot the data directory into `to`.
///
/// The database is copied with SQLite's online backup API (consistent while the service
/// runs); artifacts and assets are immutable content-addressed files, so copying them
/// alongside is safe without stopping the service.
pub fn backup(root: &Path, to: &Path) -> Result<BackupManifest> {
    let db_path = root.join("gswiki.db");
    if !db_path.is_file() {
        return Err(EngineError::NotFound(format!(
            "no database at {}",
            db_path.display()
        )));
    }
    if to.join("manifest.json").exists() {
        return Err(EngineError::InvalidState(format!(
            "{} already contains a backup",
            to.display()
        )));
    }
    fs::create_dir_all(to)?;

    let source = Store::open_read_only(root)?;
    let mut destination = rusqlite::Connection::open(to.join("gswiki.db"))?;
    {
        let backup = rusqlite::backup::Backup::new(source.connection(), &mut destination)?;
        backup.run_to_completion(256, std::time::Duration::from_millis(0), None)?;
    }
    drop(destination);
    drop(source);

    let artifact_files = copy_tree(&root.join("artifacts"), &to.join("artifacts"))?;
    let asset_files = copy_tree(&root.join("assets"), &to.join("assets"))?;
    if root.join("config.toml").is_file() {
        fs::copy(root.join("config.toml"), to.join("config.toml"))?;
    }

    let schema_version: i64 = {
        let connection = rusqlite::Connection::open(to.join("gswiki.db"))?;
        connection.query_row("PRAGMA user_version", [], |row| row.get(0))?
    };
    let database_bytes = fs::metadata(to.join("gswiki.db"))?.len();
    let database_sha256 = sha256_file(&to.join("gswiki.db"))?;
    let manifest = BackupManifest {
        format: 1,
        created_at: Utc::now().to_rfc3339(),
        schema_version,
        database_bytes,
        database_sha256,
        artifact_files,
        asset_files,
        includes_secrets: false,
    };
    fs::write(
        to.join("manifest.json"),
        serde_json::to_string_pretty(&manifest)?,
    )?;
    Ok(manifest)
}

/// Restore a backup into an empty (or explicitly forced) data directory.
pub fn restore(from: &Path, to: &Path, force: bool) -> Result<BackupManifest> {
    let manifest_path = from.join("manifest.json");
    if !manifest_path.is_file() {
        return Err(EngineError::NotFound(format!(
            "{} is not a gswiki backup (no manifest.json)",
            from.display()
        )));
    }
    let manifest: BackupManifest = serde_json::from_str(&fs::read_to_string(&manifest_path)?)?;
    if manifest.format != 1 {
        return Err(EngineError::InvalidData(format!(
            "unsupported backup format {}",
            manifest.format
        )));
    }
    if to.join("gswiki.db").exists() && !force {
        return Err(EngineError::InvalidState(format!(
            "{} already contains a database; pass --force to overwrite",
            to.display()
        )));
    }
    let actual = sha256_file(&from.join("gswiki.db"))?;
    if actual != manifest.database_sha256 {
        return Err(EngineError::InvalidData(
            "backup database hash does not match its manifest".into(),
        ));
    }
    fs::create_dir_all(to)?;
    fs::copy(from.join("gswiki.db"), to.join("gswiki.db"))?;
    copy_tree(&from.join("artifacts"), &to.join("artifacts"))?;
    copy_tree(&from.join("assets"), &to.join("assets"))?;
    if from.join("config.toml").is_file() {
        fs::copy(from.join("config.toml"), to.join("config.toml"))?;
    }
    // Opening runs the versioned migration runner, so a backup from an older schema is
    // upgraded on restore rather than silently left behind.
    let _store = Store::open_exclusive(to)?;
    Ok(manifest)
}

fn copy_tree(from: &Path, to: &Path) -> Result<u64> {
    if !from.is_dir() {
        return Ok(0);
    }
    let mut files = 0_u64;
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let source = entry.path();
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            files += copy_tree(&source, &target)?;
        } else if source.is_file() {
            fs::copy(&source, &target)?;
            files += 1;
        }
    }
    Ok(files)
}

fn sha256_file(path: &Path) -> Result<String> {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    let mut file = fs::File::open(path)?;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Data-directory footprint, for operators deciding whether GC is worth running.
#[derive(Debug, Clone, Serialize)]
pub struct Footprint {
    pub root: String,
    pub database_bytes: u64,
    pub artifact_bytes: u64,
    pub asset_bytes: u64,
}

pub fn footprint(store: &Store) -> Result<Footprint> {
    let root = store.root().to_path_buf();
    Ok(Footprint {
        database_bytes: fs::metadata(root.join("gswiki.db"))
            .map(|meta| meta.len())
            .unwrap_or(0),
        artifact_bytes: tree_bytes(&root.join("artifacts"))?,
        asset_bytes: tree_bytes(&root.join("assets"))?,
        root: root.display().to_string(),
    })
}

fn tree_bytes(path: &Path) -> Result<u64> {
    if !path.is_dir() {
        return Ok(0);
    }
    let mut total = 0_u64;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        if metadata.is_dir() {
            total += tree_bytes(&entry.path())?;
        } else {
            total += metadata.len();
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CanonicalEngine, CommandControl};
    use gswiki_domain::{CanonicalPayload, KnowledgeId};

    fn publish(store: &mut Store, name: &str, key: &str) {
        CanonicalEngine::new(store)
            .publish(
                KnowledgeId::new(),
                CanonicalPayload::Concept {
                    name: name.into(),
                    aliases: vec![],
                    summary: format!("{name} summary"),
                },
                None,
                CommandControl::new("maintenance-test", "publish", key),
            )
            .unwrap();
    }

    fn write_artifact(root: &Path, id: &str, bytes: &[u8]) {
        let suffix = id.trim_start_matches("art_");
        let dir = root.join("artifacts").join(&suffix[..2]);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{suffix}.bin")), bytes).unwrap();
    }

    fn insert_audit(store: &Store, operation: &str, artifact: &str, created_at: &str) {
        store
            .connection()
            .execute(
                "INSERT INTO audit_operations(
                    operation_id, audit_id, snapshot_id, status_json, coverage_json,
                    manifest_json, created_at, updated_at
                 ) VALUES (?1,?1,'snap','{}','{}','{}',?2,?2)",
                rusqlite::params![operation, created_at],
            )
            .unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO audit_artifacts(operation_id, artifact_id, kind, hash, bytes, media_type)
                 VALUES (?1,?2,'test','h',1,'application/json')",
                rusqlite::params![operation, artifact],
            )
            .unwrap();
    }

    #[test]
    fn gc_deletes_only_unreferenced_artifact_files() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let old = (Utc::now() - Duration::days(90)).to_rfc3339();
        let fresh = Utc::now().to_rfc3339();
        // Old operation + artifact, fresh operation + artifact, and one orphan file.
        let referenced_old = "art_aa000000000000000000000000000001";
        let referenced_new = "art_bb000000000000000000000000000002";
        let orphan = "art_cc000000000000000000000000000003";
        for (id, bytes) in [
            (referenced_old, b"old".as_slice()),
            (referenced_new, b"new".as_slice()),
            (orphan, b"orphan".as_slice()),
        ] {
            write_artifact(directory.path(), id, bytes);
        }
        insert_audit(&store, "op_old", referenced_old, &old);
        insert_audit(&store, "op_new", referenced_new, &fresh);

        let report = gc(&mut store, 30, false).unwrap();
        assert_eq!(report.audits_deleted, 1);
        assert_eq!(report.artifacts_deleted, 2, "old + orphan removed");
        assert_eq!(report.artifacts_scanned, 3);

        let suffix = |id: &str| id.trim_start_matches("art_").to_owned();
        let exists = |id: &str| {
            directory
                .path()
                .join("artifacts")
                .join(&suffix(id)[..2])
                .join(format!("{}.bin", suffix(id)))
                .exists()
        };
        assert!(!exists(referenced_old));
        assert!(!exists(orphan));
        assert!(exists(referenced_new), "a referenced artifact must survive");

        // A dry run must not delete anything.
        let dry = gc(&mut store, 30, true).unwrap();
        assert!(dry.dry_run);
        assert!(exists(referenced_new));
    }

    #[test]
    fn backup_and_restore_round_trip_through_a_new_root() {
        let source = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let backup_dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(source.path()).unwrap();
        publish(&mut store, "Backup Concept", "backup-1");
        write_artifact(
            source.path(),
            "art_dd000000000000000000000000000004",
            b"bytes",
        );
        drop(store);

        let manifest = backup(source.path(), backup_dir.path()).unwrap();
        assert!(manifest.schema_version >= 26, "schema version is recorded");
        assert!(manifest.database_bytes > 0);
        assert_eq!(manifest.artifact_files, 1);

        let restored_root = target.path().join("restored");
        restore(backup_dir.path(), &restored_root, false).unwrap();
        let restored = Store::open(&restored_root).unwrap();
        let objects: i64 = restored
            .connection()
            .query_row("SELECT COUNT(*) FROM knowledge_object", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(objects, 1);
        // A restore refuses to clobber an existing database without --force.
        assert!(restore(backup_dir.path(), &restored_root, false).is_err());
    }

    #[test]
    fn a_backup_verifies_and_a_tampered_copy_does_not() {
        let source = tempfile::tempdir().unwrap();
        let backup_dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(source.path()).unwrap();
        publish(&mut store, "Verify Concept", "verify-1");
        write_artifact(source.path(), "art_ee000000000000000000000000000005", b"x");
        drop(store);
        backup(source.path(), backup_dir.path()).unwrap();
        let verification = verify_backup(backup_dir.path()).unwrap();
        assert_eq!(verification.integrity, "ok");
        assert_eq!(verification.kind, "full");
        assert_eq!(verification.artifact_files, Some(1));
        // Corrupt the copy: hash check must fail.
        let mut db = fs::OpenOptions::new()
            .append(true)
            .open(backup_dir.path().join("gswiki.db"))
            .unwrap();
        use std::io::Write;
        db.write_all(b"corrupt").unwrap();
        drop(db);
        assert!(verify_backup(backup_dir.path()).is_err());
    }

    #[test]
    fn a_raw_db_snapshot_verifies_against_its_recorded_hash() {
        let source = tempfile::tempdir().unwrap();
        let snapshot = tempfile::tempdir().unwrap();
        let store = Store::open(source.path()).unwrap();
        drop(store);
        fs::copy(
            source.path().join("gswiki.db"),
            snapshot.path().join("gswiki.db"),
        )
        .unwrap();
        let hash = sha256_file(&snapshot.path().join("gswiki.db")).unwrap();
        fs::write(
            snapshot.path().join("gswiki.db.sha256"),
            format!("{hash}  gswiki.db\n"),
        )
        .unwrap();
        let verification = verify_backup(snapshot.path()).unwrap();
        assert_eq!(verification.kind, "db_only");
        assert_eq!(verification.database_sha256, hash);
        assert_eq!(verification.integrity, "ok");
    }

    #[test]
    fn the_writer_lock_is_exclusive_and_released_on_drop() {
        let directory = tempfile::tempdir().unwrap();
        let first = Store::open_exclusive(directory.path()).unwrap();
        let error = Store::open_exclusive(directory.path()).unwrap_err();
        assert!(matches!(error, EngineError::InvalidState(_)));
        drop(first);
        let second = Store::open_exclusive(directory.path()).unwrap();
        drop(second);
    }

    struct OutboxSeed {
        event_id: String,
        created_at: String,
        processed_at: Option<String>,
        dead_at: Option<String>,
        commit_seq: Option<i64>,
    }

    fn insert_outbox_rows(store: &Store, rows: &[OutboxSeed]) {
        let tx = store.connection().unchecked_transaction().unwrap();
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO outbox(
                        event_id, operation_id, event_kind, payload_json,
                        created_at, processed_at, attempts, dead_at, commit_seq
                     ) VALUES (?1, NULL, 'canonical_commit', '{}', ?2, ?3, 0, ?4, ?5)",
                )
                .unwrap();
            for row in rows {
                stmt.execute(rusqlite::params![
                    row.event_id,
                    row.created_at,
                    row.processed_at,
                    row.dead_at,
                    row.commit_seq
                ])
                .unwrap();
            }
        }
        tx.commit().unwrap();
    }

    fn count_where(store: &Store, where_sql: &str) -> i64 {
        store
            .connection()
            .query_row(
                &format!("SELECT COUNT(*) FROM outbox WHERE {where_sql}"),
                [],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn prune_processed_outbox_caps_batches_and_never_deletes_protected_rows() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let now = Utc::now();
        let old_created = (now - Duration::days(30)).to_rfc3339();
        let mut rows = Vec::new();

        // 10 rows processed within the last hour but with low commit_seq (outside top max_keep),
        // so age protection is tested independently of the max_keep union branch.
        for i in 0..10_i64 {
            rows.push(OutboxSeed {
                event_id: format!("recent_{i:03}"),
                created_at: (now - Duration::hours(2)).to_rfc3339(),
                processed_at: Some((now - Duration::minutes(30)).to_rfc3339()),
                dead_at: None,
                commit_seq: Some(50 + i),
            });
        }
        // 120 old processed non-dead rows: commit_seq 100..=219, processed 10 days ago.
        for i in 0..120_i64 {
            rows.push(OutboxSeed {
                event_id: format!("old_{i:03}"),
                created_at: (now - Duration::days(12)).to_rfc3339(),
                processed_at: Some((now - Duration::days(10) + Duration::minutes(i)).to_rfc3339()),
                dead_at: None,
                commit_seq: Some(100 + i),
            });
        }
        // 10 unprocessed old rows: must never be deleted.
        for i in 0..10_i64 {
            rows.push(OutboxSeed {
                event_id: format!("pending_{i:03}"),
                created_at: old_created.clone(),
                processed_at: None,
                dead_at: None,
                commit_seq: Some(500 + i),
            });
        }
        // 8 dead-letter old rows (4 also carry processed_at): must never be deleted.
        for i in 0..8_i64 {
            rows.push(OutboxSeed {
                event_id: format!("dead_{i:03}"),
                created_at: old_created.clone(),
                processed_at: if i < 4 {
                    Some((now - Duration::days(25)).to_rfc3339())
                } else {
                    None
                },
                dead_at: Some((now - Duration::days(20)).to_rfc3339()),
                commit_seq: Some(600 + i),
            });
        }
        insert_outbox_rows(&store, &rows);

        write_artifact(
            directory.path(),
            "art_ee000000000000000000000000000009",
            b"keep",
        );
        insert_audit(
            &store,
            "op_keep_audit",
            "art_ee000000000000000000000000000009",
            &old_created,
        );

        // 70 old rows are outside both keep sets (top 50 by commit_seq = 170..=219,
        // age < 1 day = recent 10). Per-call cap 30 limits the first sweep.
        let deleted_first = prune_processed_outbox(&mut store, 50, 1, 30).unwrap();
        assert_eq!(
            deleted_first, 30,
            "first call bounded by max_delete_per_call"
        );
        assert_eq!(
            count_where(&store, "processed_at IS NULL AND dead_at IS NULL"),
            10,
            "unprocessed rows never deleted"
        );
        assert_eq!(
            count_where(&store, "dead_at IS NOT NULL"),
            8,
            "dead-letter rows never deleted"
        );
        assert_eq!(
            count_where(&store, "event_id LIKE 'recent_%'"),
            10,
            "recently processed rows protected by age even outside max_keep"
        );
        assert_eq!(
            count_where(
                &store,
                "processed_at IS NOT NULL AND dead_at IS NULL AND commit_seq BETWEEN 170 AND 219"
            ),
            50,
            "newest max_keep old processed rows all retained"
        );
        assert_eq!(count_where(&store, "event_id LIKE 'old_%'"), 90);

        // Enlarge per-call limit (also exercises upper clamp on i64::MAX) and converge.
        let deleted_second = prune_processed_outbox(&mut store, 50, 1, i64::MAX).unwrap();
        assert_eq!(
            deleted_second, 40,
            "only the remaining 40 eligible rows removed"
        );
        assert_eq!(count_where(&store, "event_id LIKE 'old_%'"), 50);
        assert_eq!(count_where(&store, "processed_at IS NULL"), 10 + 4);
        assert_eq!(count_where(&store, "dead_at IS NOT NULL"), 8);

        let deleted_third = prune_processed_outbox(&mut store, 50, 1, i64::MAX).unwrap();
        assert_eq!(deleted_third, 0, "idempotent convergence on protected rows");

        let audits: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM audit_operations WHERE operation_id = 'op_keep_audit'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(audits, 1, "audit_operations untouched");
        assert!(directory
            .path()
            .join("artifacts")
            .join("ee")
            .join("ee000000000000000000000000000009.bin")
            .exists());
    }

    #[test]
    fn prune_processed_outbox_batches_at_2000_and_clamps_arguments() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let old = (Utc::now() - Duration::days(10)).to_rfc3339();
        let mut rows = Vec::new();
        for i in 1..=4500_i64 {
            rows.push(OutboxSeed {
                event_id: format!("bulk_{i:05}"),
                created_at: old.clone(),
                processed_at: Some(old.clone()),
                dead_at: None,
                commit_seq: Some(i),
            });
        }
        insert_outbox_rows(&store, &rows);

        let deleted = prune_processed_outbox(&mut store, 0, 0, 5_000).unwrap();
        assert_eq!(
            deleted, 4_500,
            "4500 rows removed across internal 2000-row batches"
        );
        assert_eq!(count_where(&store, "1 = 1"), 0);

        // Mixed timestamp formats (SQLite datetime vs RFC3339) and negative/zero clamps.
        insert_outbox_rows(
            &store,
            &[
                OutboxSeed {
                    event_id: "fmt_sqlite".into(),
                    created_at: "2020-01-01 00:00:00".into(),
                    processed_at: Some("2020-01-01 00:00:00".into()),
                    dead_at: None,
                    commit_seq: None,
                },
                OutboxSeed {
                    event_id: "fmt_rfc".into(),
                    created_at: old.clone(),
                    processed_at: Some(old.clone()),
                    dead_at: None,
                    commit_seq: Some(2),
                },
            ],
        );
        let deleted_clamped = prune_processed_outbox(&mut store, -10, -3, 0).unwrap();
        assert_eq!(
            deleted_clamped, 1,
            "max_delete_per_call <= 0 clamps to 1; negative keep/age clamp to 0"
        );
        assert_eq!(count_where(&store, "1 = 1"), 1);
    }
}
