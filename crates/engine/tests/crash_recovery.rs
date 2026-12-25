//! [修改内容→影响范围→验证方式]
//! 通过真实操作系统子进程（`std::env::current_exe()`）+ `Child::kill()`（Unix SIGKILL）
//! 在全新临时 SQLite 库上验证 GS Wiki 崩溃原子性：已提交持久、未提交 DML/DDL/epoch/G 回滚、
//! 孤儿 artifact 不产生已提交 DB 引用、单事务多行更新整批回滚。
//! 仅新增测试文件，不修改生产代码；验证方式：
//! `cargo test -p gswiki-engine --test crash_recovery -- --test-threads=1 --nocapture`
//! 以及 `cargo clippy -p gswiki-engine --test crash_recovery -- -D warnings`。
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use gswiki_domain::{ArtifactRef, CanonicalPayload, KnowledgeId, OperationId};
use gswiki_engine::{
    rank_state_epoch, retire_recall, retrieval_generation, CanonicalEngine, CommandControl,
    MemoryScope, Store,
};
use rusqlite::params;

const ROOT_ENV: &str = "GSWIKI_CRASH_ROOT";
const CHILD_FLAG_ENV: &str = "GSWIKI_CRASH_CHILD";
const KID_ENV: &str = "GSWIKI_TEST_KNOWLEDGE_ID";
const POSITIVE_KEY: &str = "crash_recovery_positive_key";
const POSITIVE_VALUE: &str = "committed_before_sigkill";
const ORPHAN_BYTES: &[u8] = b"orphan-artifact-payload-that-must-never-be-referenced-after-sigkill";
const ORPHAN_MEDIA_TYPE: &str = "application/octet-stream";

struct ChildGuard {
    child: Child,
    lines: mpsc::Receiver<String>,
    reader: Option<JoinHandle<()>>,
    stderr_path: PathBuf,
    reaped: bool,
}

impl ChildGuard {
    fn spawn(root: &Path, test_name: &str, extra_env: &[(&str, &str)]) -> Self {
        let stderr_path = root.join(format!("{test_name}.stderr.log"));
        let stderr_file = File::create(&stderr_path).unwrap();
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args([
                "--exact",
                test_name,
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_FLAG_ENV, "1")
            .env(ROOT_ENV, root)
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr_file));
        for (key, value) in extra_env {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("spawn child test process");
        let stdout = child.stdout.take().expect("child stdout piped");
        let (tx, rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            let buf = BufReader::new(stdout);
            for line in buf.lines() {
                match line {
                    Ok(text) => {
                        if tx.send(text).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            child,
            lines: rx,
            reader: Some(reader),
            stderr_path,
            reaped: false,
        }
    }

    fn stderr_text(&self) -> String {
        fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    fn kill_and_reap(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.reaped = true;
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }

    fn wait_ready(&mut self, expected_token: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.kill_and_reap();
                panic!(
                    "timed out after 30s waiting for {expected_token} from child; stderr:\n{}",
                    self.stderr_text()
                );
            }
            match self.lines.recv_timeout(remaining) {
                Ok(line) if line.contains(expected_token) => {
                    eprintln!("parent observed child readiness: {line}");
                    return;
                }
                Ok(_) => continue,
                Err(error) => {
                    self.kill_and_reap();
                    panic!(
                        "child stdout channel closed before {expected_token} ({error}); stderr:\n{}",
                        self.stderr_text()
                    );
                }
            }
        }
    }

    fn sigkill_and_reap(mut self) -> ExitStatus {
        self.child.kill().expect("send SIGKILL via Child::kill");
        let status = self.child.wait().expect("reap SIGKILLed child");
        self.reaped = true;
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
        eprintln!(
            "reaped child pid={} status={status:?} raw_signal={:?}",
            self.child.id(),
            std::os::unix::process::ExitStatusExt::signal(&status)
        );
        status
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if !self.reaped {
            self.kill_and_reap();
        }
    }
}

fn assert_sigkill(status: ExitStatus) {
    use std::os::unix::process::ExitStatusExt;
    assert!(!status.success(), "killed child must not exit successfully");
    assert_eq!(
        status.signal(),
        Some(9),
        "expected SIGKILL (signal 9), got {status:?}"
    );
}

fn child_root_and_guard() -> (PathBuf, Store) {
    assert_eq!(
        env::var(CHILD_FLAG_ENV).as_deref(),
        Ok("1"),
        "ignored child entry must only run under the crash_recovery parent harness"
    );
    let root = PathBuf::from(env::var(ROOT_ENV).expect("GSWIKI_CRASH_ROOT set by parent"));
    let store = Store::open(&root).expect("child opens Store");
    (root, store)
}

fn announce_and_park(token: &str) -> ! {
    println!("\n{token}\n");
    std::io::stdout().flush().expect("flush READY line");
    thread::sleep(Duration::from_secs(3600));
    std::process::exit(2);
}

fn publish_concept(store: &mut Store, name: &str, key: &str) -> KnowledgeId {
    let id = KnowledgeId::new();
    CanonicalEngine::new(store)
        .publish(
            id.clone(),
            CanonicalPayload::Concept {
                name: name.into(),
                aliases: vec![],
                summary: format!("{name} crash recovery summary"),
            },
            None,
            CommandControl::new("crash-recovery-test", "publish crash fixture", key),
        )
        .unwrap();
    id
}

fn integrity_ok(store: &Store) {
    let result: String = store
        .connection()
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(result, "ok", "PRAGMA integrity_check must return ok");
}

fn recall_status_of(store: &Store, id: &KnowledgeId) -> String {
    store
        .connection()
        .query_row(
            "SELECT recall_status FROM canonical_memory_access_state
             WHERE knowledge_id=?1 AND scope_type='global' AND scope_id=''",
            [id.as_str()],
            |row| row.get(0),
        )
        .unwrap()
}

fn scalar_count(store: &Store, sql: &str, value: &str) -> i64 {
    store
        .connection()
        .query_row(sql, params![value], |row| row.get(0))
        .unwrap()
}

// ---------- 1. 阳性对照：COMMIT 后 SIGKILL，已提交数据必须存在 ----------

#[test]
#[ignore]
fn child_crash_committed() {
    let (_root, store) = child_root_and_guard();
    store
        .connection()
        .execute_batch(&format!(
            "BEGIN IMMEDIATE;
             INSERT OR REPLACE INTO canonical_search_meta(key,value)
             VALUES('{POSITIVE_KEY}','{POSITIVE_VALUE}');
             COMMIT;"
        ))
        .unwrap();
    announce_and_park("READY_COMMITTED");
}

#[test]
fn committed_transaction_survives_sigkill() {
    let dir = tempfile::tempdir().unwrap();
    {
        let _ = Store::open(dir.path()).unwrap();
    }
    let mut child = ChildGuard::spawn(dir.path(), "child_crash_committed", &[]);
    child.wait_ready("READY_COMMITTED");
    let status = child.sigkill_and_reap();
    assert_sigkill(status);

    let store = Store::open(dir.path()).unwrap();
    integrity_ok(&store);
    let value: String = store
        .connection()
        .query_row(
            "SELECT value FROM canonical_search_meta WHERE key=?1",
            [POSITIVE_KEY],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(value, POSITIVE_VALUE, "committed row must survive SIGKILL");
}

// ---------- 2. 未提交 DML 与 epoch/G 回滚，崩溃后写 API 恢复可用 ----------

#[test]
#[ignore]
fn child_crash_uncommitted_dml() {
    let (_root, store) = child_root_and_guard();
    let kid = env::var(KID_ENV).unwrap();
    let epoch_before_tx = rank_state_epoch(&store).unwrap();
    let g_before_tx = retrieval_generation(store.connection()).unwrap();
    store.connection().execute_batch("BEGIN IMMEDIATE").unwrap();
    let status_affected = store
        .connection()
        .execute(
            "UPDATE canonical_memory_access_state SET recall_status='retired'
             WHERE knowledge_id=?1",
            params![kid],
        )
        .unwrap();
    assert_eq!(status_affected, 1, "one access_state row must be updated");
    let meta_affected = store
        .connection()
        .execute(
            "UPDATE canonical_search_meta SET value=CAST(CAST(value AS INTEGER)+1 AS TEXT)
             WHERE key IN ('rank_state_epoch','retrieval_generation')",
            [],
        )
        .unwrap();
    assert_eq!(
        meta_affected, 2,
        "both epoch and G meta rows must exist and update"
    );
    let review_inserted = store
        .connection()
        .execute(
            "INSERT INTO canonical_memory_review_state_v2
             (knowledge_id,scope_type,scope_id,due_at,created_at,updated_at,review_count)
             VALUES (?1,'global','','2026-12-26T00:00:00Z','2026-12-25T00:00:00Z','2026-12-25T00:00:00Z',99)",
            params![kid],
        )
        .unwrap();
    assert_eq!(
        review_inserted, 1,
        "exactly one review_state marker row inserted"
    );
    // 确认子进程在自己未提交事务内确实看到了脏改与脏 epoch/G，排除静默假阳性。
    let dirty_status: String = store
        .connection()
        .query_row(
            "SELECT recall_status FROM canonical_memory_access_state WHERE knowledge_id=?1",
            params![kid],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(dirty_status, "retired");
    assert_eq!(rank_state_epoch(&store).unwrap(), epoch_before_tx + 1);
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        g_before_tx + 1
    );
    announce_and_park("READY_OPEN");
}

#[test]
fn uncommitted_dml_and_epoch_generation_roll_back() {
    let dir = tempfile::tempdir().unwrap();
    let (kid, epoch_before, g_before, review_rows_before) = {
        let store = Store::open(dir.path()).unwrap();
        let mut store = store;
        let id = publish_concept(&mut store, "rollback-target", "rollback-target-1");
        gswiki_engine::set_recall_dormant(
            &store,
            &id,
            &MemoryScope::global(),
            "evt-crash-init-dormant",
            None,
            true,
        )
        .unwrap();
        let status = recall_status_of(&store, &id);
        assert_eq!(status, "dormant");
        let epoch = rank_state_epoch(&store).unwrap();
        let generation = retrieval_generation(store.connection()).unwrap();
        let review_count: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_memory_review_state_v2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        (id, epoch, generation, review_count)
    };

    let mut child = ChildGuard::spawn(
        dir.path(),
        "child_crash_uncommitted_dml",
        &[(KID_ENV, kid.as_str())],
    );
    child.wait_ready("READY_OPEN");
    let status = child.sigkill_and_reap();
    assert_sigkill(status);

    let store = Store::open(dir.path()).unwrap();
    integrity_ok(&store);
    assert_eq!(
        rank_state_epoch(&store).unwrap(),
        epoch_before,
        "epoch rolled back"
    );
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        g_before,
        "retrieval generation G rolled back"
    );
    assert_eq!(
        recall_status_of(&store, &kid),
        "dormant",
        "recall_status rolled back"
    );
    let review_rows_after: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_review_state_v2",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        review_rows_after, review_rows_before,
        "inserted row rolled back"
    );

    // 公开写 API 验证锁与 WAL 恢复干净。
    retire_recall(
        &store,
        &kid,
        &MemoryScope::global(),
        "evt-after-sigkill-retire",
        None,
    )
    .expect("public write after crash recovery succeeds");
    assert_eq!(recall_status_of(&store, &kid), "retired");
    assert!(rank_state_epoch(&store).unwrap() > epoch_before);
}

// ---------- 3. 未提交 DDL 与 user_version 回滚 ----------

#[test]
#[ignore]
fn child_crash_uncommitted_ddl() {
    let (_root, store) = child_root_and_guard();
    let original_version: i64 = store
        .connection()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert!(original_version < 999);
    store.connection().execute_batch("BEGIN IMMEDIATE").unwrap();
    store
        .connection()
        .execute_batch(
            "CREATE TABLE crash_probe_table(x INTEGER);
             INSERT INTO crash_probe_table VALUES (42);
             PRAGMA user_version = 999;",
        )
        .unwrap();
    let probe_version: i64 = store
        .connection()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        probe_version, 999,
        "uncommitted pragma visible inside child"
    );
    announce_and_park("READY_DDL");
}

#[test]
fn uncommitted_ddl_and_user_version_roll_back() {
    let dir = tempfile::tempdir().unwrap();
    let original_version: i64 = {
        let store = Store::open(dir.path()).unwrap();
        store
            .connection()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap()
    };
    assert!(original_version < 999);

    let mut child = ChildGuard::spawn(dir.path(), "child_crash_uncommitted_ddl", &[]);
    child.wait_ready("READY_DDL");
    let status = child.sigkill_and_reap();
    assert_sigkill(status);

    let mut store = Store::open(dir.path()).unwrap();
    integrity_ok(&store);
    let version_after: i64 = store
        .connection()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version_after, original_version);
    assert_ne!(version_after, 999);
    let table_count: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name='crash_probe_table'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(table_count, 0, "uncommitted table must not exist");
    let _id = publish_concept(&mut store, "after-ddl-crash", "after-ddl-crash-key");
}

// ---------- 4. 孤儿 artifact 文件不产生已提交 DB 引用 ----------

#[test]
#[ignore]
fn child_crash_orphan_artifact() {
    let (_root, store) = child_root_and_guard();
    let artifact_ref = store
        .artifact_store()
        .unwrap()
        .put(ORPHAN_BYTES, ORPHAN_MEDIA_TYPE)
        .unwrap();
    let operation_id = OperationId::new();
    store.connection().execute_batch("BEGIN IMMEDIATE").unwrap();
    store
        .connection()
        .execute(
            "INSERT INTO audit_operations
             (operation_id,audit_id,snapshot_id,status_json,coverage_json,manifest_json,created_at,updated_at)
             VALUES (?1,'audit-crash-orphan','snap-crash-orphan','{}','{}','{}','2026-12-25T00:00:00Z','2026-12-25T00:00:00Z')",
            params![operation_id.as_str()],
        )
        .unwrap();
    store
        .attach_artifact(&operation_id, "crash_probe", &artifact_ref)
        .unwrap();
    let visible_in_tx: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM audit_artifacts WHERE hash=?1",
            [artifact_ref.hash.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(visible_in_tx, 1);
    announce_and_park("READY_ORPHAN");
}

#[test]
fn orphan_artifact_leaves_no_committed_db_reference() {
    let dir = tempfile::tempdir().unwrap();
    {
        let _ = Store::open(dir.path()).unwrap();
    }
    let expected_ref = ArtifactRef::for_bytes(ORPHAN_BYTES, ORPHAN_MEDIA_TYPE);

    let mut child = ChildGuard::spawn(dir.path(), "child_crash_orphan_artifact", &[]);
    child.wait_ready("READY_ORPHAN");
    let status = child.sigkill_and_reap();
    assert_sigkill(status);

    let mut store = Store::open(dir.path()).unwrap();
    integrity_ok(&store);
    assert_eq!(
        scalar_count(
            &store,
            "SELECT COUNT(*) FROM audit_artifacts WHERE hash=?1",
            expected_ref.hash.as_str(),
        ),
        0,
        "no committed audit_artifacts row may reference the hash"
    );
    assert_eq!(
        scalar_count(
            &store,
            "SELECT COUNT(*) FROM audit_operations WHERE operation_id<>?1",
            ""
        ),
        0,
        "uncommitted manifest operation row rolled back"
    );

    // 内容寻址文件仍在磁盘上（孤儿文件可容忍，且内容完整可读）。
    let store_root_artifacts = store.root().join("artifacts");
    assert!(store_root_artifacts.is_dir());
    let bytes = store
        .artifact_store()
        .unwrap()
        .get(&expected_ref)
        .expect("orphan artifact file survives on disk");
    assert_eq!(bytes, ORPHAN_BYTES);

    let _id = publish_concept(&mut store, "after-orphan-crash", "after-orphan-crash-key");
    integrity_ok(&store);
}

// ---------- 5. 多语句批量更新原子性：单事务内多语句中途被杀整批回滚 ----------
// `apply_recall_decay` 已在引擎中存在；本用例验证批量处理底层依赖的单事务多语句原子性：
// 子进程在一个 BEGIN IMMEDIATE 内做 3 次独立单行 UPDATE，并穿插独立的 epoch、G 推进语句，
// 若崩溃后部分提交则会出现部分行 retired 或 epoch/G 变化；正确行为是全部回滚。

#[test]
#[ignore]
fn child_crash_uncommitted_batch() {
    let (_root, store) = child_root_and_guard();
    let mut stmt = store
        .connection()
        .prepare(
            "SELECT knowledge_id FROM canonical_memory_access_state
             WHERE scope_type='global' AND recall_status='active' ORDER BY knowledge_id",
        )
        .unwrap();
    let ids: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    assert_eq!(ids.len(), 3, "fixture must provide exactly 3 active rows");
    drop(stmt);

    let epoch_start = rank_state_epoch(&store).unwrap();
    let g_start = retrieval_generation(store.connection()).unwrap();
    store.connection().execute_batch("BEGIN IMMEDIATE").unwrap();
    for id in &ids {
        let changed = store
            .connection()
            .execute(
                "UPDATE canonical_memory_access_state SET recall_status='retired'
                 WHERE knowledge_id=?1 AND recall_status='active'",
                params![id],
            )
            .unwrap();
        assert_eq!(
            changed, 1,
            "each per-row statement must update exactly 1 row"
        );
        let epoch_changed = store
            .connection()
            .execute(
                "UPDATE canonical_search_meta SET value=CAST(CAST(value AS INTEGER)+1 AS TEXT)
                 WHERE key='rank_state_epoch'",
                [],
            )
            .unwrap();
        assert_eq!(epoch_changed, 1);
        let g_changed = store
            .connection()
            .execute(
                "UPDATE canonical_search_meta SET value=CAST(CAST(value AS INTEGER)+1 AS TEXT)
                 WHERE key='retrieval_generation'",
                [],
            )
            .unwrap();
        assert_eq!(g_changed, 1);
    }
    assert_eq!(rank_state_epoch(&store).unwrap(), epoch_start + 3);
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        g_start + 3
    );
    let dirty_retired: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_access_state WHERE recall_status='retired'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(dirty_retired, 3, "child sees all 3 dirty updates in its tx");
    announce_and_park("READY_BATCH");
}

#[test]
fn multi_row_batch_in_single_transaction_is_all_or_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (kids, epoch_before, g_before) = {
        let store = Store::open(dir.path()).unwrap();
        let mut store = store;
        let mut ids = Vec::new();
        for i in 0..3 {
            let id = publish_concept(
                &mut store,
                &format!("batch-item-{i}"),
                &format!("batch-key-{i}"),
            );
            store
                .connection()
                .execute(
                    "INSERT INTO canonical_memory_access_state
                     (knowledge_id,scope_type,scope_id,recall_status,created_at,updated_at)
                     VALUES (?1,'global','','active','2026-12-25T00:00:00Z','2026-12-25T00:00:00Z')",
                    params![id.as_str()],
                )
                .unwrap();
            ids.push(id);
        }
        let epoch = rank_state_epoch(&store).unwrap();
        let g = retrieval_generation(store.connection()).unwrap();
        (ids, epoch, g)
    };
    let mut child = ChildGuard::spawn(dir.path(), "child_crash_uncommitted_batch", &[]);
    child.wait_ready("READY_BATCH");
    let status = child.sigkill_and_reap();
    assert_sigkill(status);

    let store = Store::open(dir.path()).unwrap();
    integrity_ok(&store);
    for id in &kids {
        assert_eq!(
            recall_status_of(&store, id),
            "active",
            "uncommitted batch member must roll back to active"
        );
    }
    assert_eq!(rank_state_epoch(&store).unwrap(), epoch_before);
    assert_eq!(retrieval_generation(store.connection()).unwrap(), g_before);

    retire_recall(
        &store,
        &kids[0],
        &MemoryScope::global(),
        "evt-after-batch-sigkill",
        None,
    )
    .expect("public write after batch rollback succeeds");
    assert_eq!(recall_status_of(&store, &kids[0]), "retired");
    assert!(rank_state_epoch(&store).unwrap() > epoch_before);
}
