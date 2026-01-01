//! Give imported claims the evidence row that proves where they came from.
//!
//! Every claim in the corpus had zero evidence rows, so the integrity layer could
//! never do its job: a claim with no evidence is `unsupported`, and corroboration
//! (two independent sources) is unreachable. The sources were always known — an
//! imported section or a legacy chunk — they were just never linked.
//!
//! Evidence is written against the claim's own revision. `locator` names the source,
//! `excerpt` carries the text the claim was made from, and `content_hash` derives from
//! both so re-running is idempotent.

use crate::{EngineError, Result, Store};
use rusqlite::params;
use serde::Serialize;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Default, Serialize)]
pub struct EvidenceBackfillReport {
    pub candidates: u64,
    pub inserted: u64,
    pub skipped: u64,
}

fn evidence_id(claim: &str, locator: &str) -> String {
    let digest = Sha256::digest(format!("{claim}|{locator}").as_bytes());
    format!("evd_{}", &hex::encode(digest)[..24])
}

/// Attach one evidence row for `claim` pointing at `source_path`.
pub(crate) fn ensure_evidence(
    store: &Store,
    claim: &str,
    source_path: &str,
    heading: &str,
    excerpt: &str,
) -> Result<bool> {
    let excerpt: String = excerpt.chars().take(400).collect();
    let hash = format!("sha256:{}", hex::encode(Sha256::digest(excerpt.as_bytes())));
    let source_id = format!(
        "src_{}",
        &hex::encode(Sha256::digest(source_path.as_bytes()))[..20]
    );
    let source_revision = format!("{source_id}#v1");
    let now = chrono::Utc::now().to_rfc3339();
    store.connection().execute(
        "INSERT OR IGNORE INTO canonical_source(source_id, connector, external_id, created_at)
         VALUES (?1,'markdown_import',?2,?3)",
        params![source_id, source_path, now],
    )?;
    store.connection().execute(
        "INSERT OR IGNORE INTO canonical_source_revision(
            source_revision_id, source_id, external_version, content_hash, observed_at
         ) VALUES (?1,?2,'v1',?3,?4)",
        params![source_revision, source_id, hash, now],
    )?;
    let locator = format!("{source_path}#{heading}");
    let id = evidence_id(claim, &locator);
    let changed = store.connection().execute(
        "INSERT OR IGNORE INTO canonical_evidence(
            evidence_id, source_revision_id, locator, excerpt, content_hash, superseded_by
         ) VALUES (?1,?2,?3,?4,?5,NULL)",
        params![id, source_revision, locator, excerpt, hash],
    )?;
    Ok(changed > 0)
}

/// Corroborate a claim with the same text found in a different file.
///
/// Two independent files making the same statement is the definition of
/// corroboration this corpus can actually satisfy. Without it the integrity layer
/// could never leave `single_source`, because one document yields one source.
pub fn corroborate_duplicates(store: &Store, dry_run: bool) -> Result<EvidenceBackfillReport> {
    let mut report = EvidenceBackfillReport::default();
    let groups: Vec<(String, String, String)> = {
        let mut statement = store.connection().prepare(
            "SELECT content_hash, MIN(source_path), MAX(source_path)
             FROM canonical_imported_section
             GROUP BY content_hash
             HAVING COUNT(DISTINCT source_path) > 1",
        )?;
        let mapped = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    for (hash, first_path, second_path) in groups {
        let claims: Vec<(String, String, String)> = {
            let mut statement = store.connection().prepare(
                "SELECT knowledge_id, heading, content FROM canonical_imported_section
                 WHERE content_hash = ?1",
            )?;
            let mapped =
                statement.query_map([&hash], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        };
        report.candidates += claims.len() as u64;
        for (claim, heading, content) in claims {
            if dry_run {
                // dry-run 必须预测真实行为，而不是把候选全报成「将插入」：
                // 用与 ensure_evidence 相同的幂等键（claim|source#heading → evidence_id）
                // 判定已存在即 skipped——否则治理决策会基于虚报的空间。
                let mut would_change = false;
                for source_path in [&first_path, &second_path] {
                    let locator = format!("{source_path}#{heading}");
                    let id = evidence_id(&claim, &locator);
                    let exists: bool = store.connection().query_row(
                        "SELECT EXISTS(SELECT 1 FROM canonical_evidence WHERE evidence_id=?1)",
                        [&id],
                        |row| row.get(0),
                    )?;
                    if !exists {
                        would_change = true;
                    }
                }
                if would_change {
                    report.inserted += 1;
                } else {
                    report.skipped += 1;
                }
                continue;
            }
            // Both files are recorded; the second one is what makes it corroborated.
            let mut changed = ensure_evidence(store, &claim, &first_path, &heading, &content)?;
            changed |= ensure_evidence(store, &claim, &second_path, &heading, &content)?;
            if changed {
                report.inserted += 1;
            } else {
                report.skipped += 1;
            }
        }
    }
    Ok(report)
}

/// Backfill evidence for legacy claim-form assertions whose source is written
/// into the claim text itself: `[path > heading] body`. These objects have no
/// `canonical_imported_section` row, so `backfill` and `corroborate_duplicates`
/// can never reach them — they are the corpus's largest evidence gap
/// (10,126 claims, ~31% carrying a parseable source prefix).
/// Idempotent via the same `ensure_evidence` key; dry-run predicts per-claim outcome.
pub fn backfill_legacy_claims(store: &Store, dry_run: bool) -> Result<EvidenceBackfillReport> {
    let mut report = EvidenceBackfillReport::default();
    let rows: Vec<(String, Option<String>)> = {
        let mut statement = store.connection().prepare(
            "SELECT ko.knowledge_id, json_extract(kr.payload_json,'$.value.claim_text')
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE ko.state='active' AND ko.kind='assertion'
               AND json_extract(kr.payload_json,'$.value.form')='claim'
               AND NOT EXISTS (SELECT 1 FROM canonical_imported_section s
                               WHERE s.knowledge_id = ko.knowledge_id)",
        )?;
        let mapped = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    for (claim_id, claim_text) in rows {
        let Some(claim_text) = claim_text else {
            continue;
        };
        // 前缀形如 `[path > heading]`，path 可能是文件路径或文档标题，均按源记录。
        let Some((source_path, heading, body)) = parse_legacy_prefix(&claim_text) else {
            continue;
        };
        report.candidates += 1;
        let locator = format!("{source_path}#{heading}");
        let id = evidence_id(&claim_id, &locator);
        let exists: bool = store.connection().query_row(
            "SELECT EXISTS(SELECT 1 FROM canonical_evidence WHERE evidence_id=?1)",
            [&id],
            |row| row.get(0),
        )?;
        if exists {
            report.skipped += 1;
            continue;
        }
        if dry_run {
            report.inserted += 1;
            continue;
        }
        let changed = ensure_evidence(store, &claim_id, &source_path, &heading, &body)?;
        if changed {
            report.inserted += 1;
        } else {
            report.skipped += 1;
        }
    }
    Ok(report)
}

/// Backfill legacy claims whose source lives in the original memory-palace
/// database (`knowledge_entries.title`), not in the claim text. The claim body is matched
/// against `knowledge_entries.content` (45-char probe, then a full-substring check to avoid
/// false positives). The palace database is opened **read-only**; this tool only
/// writes evidence rows into the GS Wiki store, idempotently.
pub fn backfill_palace_claims(
    store: &Store,
    palace_db: &std::path::Path,
    dry_run: bool,
) -> Result<EvidenceBackfillReport> {
    let palace = rusqlite::Connection::open_with_flags(
        palace_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut report = EvidenceBackfillReport::default();
    let rows: Vec<(String, Option<String>)> = {
        let mut statement = store.connection().prepare(
            "SELECT ko.knowledge_id, json_extract(kr.payload_json,'$.value.claim_text')
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE ko.state='active' AND ko.kind='assertion'
               AND json_extract(kr.payload_json,'$.value.form')='claim'
               AND NOT EXISTS (SELECT 1 FROM canonical_imported_section s
                               WHERE s.knowledge_id = ko.knowledge_id)",
        )?;
        let mapped = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    for (claim_id, claim_text) in rows {
        let Some(claim_text) = claim_text else {
            continue;
        };
        if parse_legacy_prefix(&claim_text).is_some() {
            continue; // 前缀可解析者已由 backfill_legacy_claims 覆盖
        }
        let probe: String = claim_text.chars().take(45).collect();
        if probe.trim().is_empty() {
            continue;
        }
        // 候选：instr 子串匹配（无通配符转义问题），再用「chunk 全文包含
        // claim 全文」消歧——防止 45 字探针撞车。
        let mut statement = palace
            .prepare("SELECT title, content FROM knowledge_entries WHERE instr(content, ?1) > 0")?;
        let candidates: Vec<(String, String)> = statement
            .query_map([&probe], |row| {
                Ok::<(String, String), rusqlite::Error>((row.get(0)?, row.get(1)?))
            })?
            .flatten()
            .filter(|(_, content)| content.contains(&claim_text))
            .collect();
        let Some((source_path, _)) = candidates.into_iter().next() else {
            continue;
        };
        report.candidates += 1;
        let locator = format!("{source_path}#palace-chunk");
        let id = evidence_id(&claim_id, &locator);
        let exists: bool = store.connection().query_row(
            "SELECT EXISTS(SELECT 1 FROM canonical_evidence WHERE evidence_id=?1)",
            [&id],
            |row| row.get(0),
        )?;
        if exists {
            report.skipped += 1;
            continue;
        }
        if dry_run {
            report.inserted += 1;
            continue;
        }
        let changed = ensure_evidence(store, &claim_id, &source_path, "palace-chunk", &claim_text)?;
        if changed {
            report.inserted += 1;
        } else {
            report.skipped += 1;
        }
    }
    Ok(report)
}

/// Split `[path > heading] body` into its parts; returns None when the claim
/// carries no source prefix (about 69% of legacy claims).
fn parse_legacy_prefix(claim_text: &str) -> Option<(String, String, String)> {
    let rest = claim_text.strip_prefix('[')?;
    let (prefix, body) = rest.split_once(']')?;
    let (path, heading) = prefix.split_once(" > ")?;
    let path = path.trim();
    if path.is_empty() || path.len() > 300 {
        return None;
    }
    Some((
        path.to_owned(),
        heading.trim().to_owned(),
        body.trim().to_owned(),
    ))
}

/// Backfill evidence for claims whose source is recorded.
pub fn backfill(store: &Store, dry_run: bool) -> Result<EvidenceBackfillReport> {
    let mut report = EvidenceBackfillReport::default();
    // Imported sections know their file, heading and body.
    // 关联修正：旧查询用 `e.source_revision_id = ko.head_revision` 判定缺证据，
    // 但 evidence 的 source_revision_id 是 `src_hash#v1`（源文件版本，非对象版本），
    // join 永不命中，候选恒为全集。正确口径是应用层按 evidence_id 的
    // 幂等 hash（claim|path#heading）过滤——与 dry-run 预测完全同口径。
    let rows: Vec<(String, String, String)> = {
        let mut statement = store.connection().prepare(
            "SELECT ko.knowledge_id, s.source_path || '#' || s.heading, s.content
             FROM knowledge_object ko
             JOIN canonical_imported_section s ON s.knowledge_id = ko.knowledge_id
             WHERE ko.state='active'",
        )?;
        let mapped = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let rows: Vec<(String, String, String)> = rows
        .into_iter()
        .filter(|(claim_id, locator, _)| {
            let id = evidence_id(claim_id, locator);
            store
                .connection()
                .query_row(
                    "SELECT NOT EXISTS(SELECT 1 FROM canonical_evidence WHERE evidence_id=?1)",
                    [&id],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap_or(false)
        })
        .collect();
    report.candidates = rows.len() as u64;
    for (claim_id, locator, content) in rows {
        if dry_run {
            // 与 ensure_evidence 相同的幂等键预测：已存在即 skipped。
            let id = evidence_id(&claim_id, &locator);
            let exists: bool = store.connection().query_row(
                "SELECT EXISTS(SELECT 1 FROM canonical_evidence WHERE evidence_id=?1)",
                [&id],
                |row| row.get(0),
            )?;
            if exists {
                report.skipped += 1;
            } else {
                report.inserted += 1;
            }
            continue;
        }
        // `locator` is already "path#heading"; split it back for the helper.
        let (source_path, heading) = locator.split_once('#').unwrap_or((locator.as_str(), ""));
        let changed = ensure_evidence(store, &claim_id, source_path, heading, &content)?;
        if changed {
            report.inserted += 1;
        } else {
            report.skipped += 1;
        }
    }
    if !dry_run && report.inserted == 0 && report.candidates == 0 {
        return Err(EngineError::InvalidData(
            "no claims with a recorded source to backfill".into(),
        ));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CanonicalEngine, CommandControl};
    use gswiki_domain::{CanonicalPayload, KnowledgeId};

    #[test]
    fn legacy_prefix_parsing_handles_both_source_forms() {
        // 文件路径与文档标题两种前缀形态都可解析；无前缀返回 None。
        let (path, heading, body) =
            parse_legacy_prefix("[knowledge-base/psy/humanistic.md > 5.1 模型] Daniel 提出五维。")
                .unwrap();
        assert_eq!(path, "knowledge-base/psy/humanistic.md");
        assert_eq!(heading, "5.1 模型");
        assert_eq!(body, "Daniel 提出五维。");
        let (title, _, _) = parse_legacy_prefix("[Go Mastery > 1.2 接口设计] 正文").unwrap();
        assert_eq!(title, "Go Mastery");
        assert!(parse_legacy_prefix("没有前缀的正文").is_none());
        assert!(parse_legacy_prefix("[缺右括号 > 章节").is_none());
    }

    /// legacy 补建的 dry-run 与实跑一致、幂等可重跑。
    #[test]
    fn legacy_backfill_is_idempotent_and_predictable() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let claim = KnowledgeId::new();
        CanonicalEngine::new(&mut store)
            .publish(
                claim.clone(),
                CanonicalPayload::Assertion(gswiki_domain::AssertionPayload {
                    form: gswiki_domain::AssertionForm::Claim,
                    claim_text: Some(
                        "[docs/legacy.md > 章节一] 这是需要补证据的 legacy 断言正文。".into(),
                    ),
                    relation: None,
                    valid: gswiki_domain::ValidInterval::unknown(),
                }),
                None,
                CommandControl::new("test", "publish", "legacy-claim"),
            )
            .unwrap();

        let predicted = backfill_legacy_claims(&store, true).unwrap();
        assert_eq!(predicted.candidates, 1);
        assert_eq!(
            predicted.inserted, 1,
            "首次 dry-run 应预测补建: {predicted:?}"
        );
        let real = backfill_legacy_claims(&store, false).unwrap();
        assert_eq!(real.inserted, predicted.inserted, "实跑与预测一致");
        let after = backfill_legacy_claims(&store, true).unwrap();
        assert_eq!(after.inserted, 0, "实跑后 dry-run 不得再报插入: {after:?}");
        assert_eq!(after.skipped, 1);
    }

    /// palace 内容匹配补建：dry-run=实跑、幂等，且原始库只读不被修改。
    #[test]
    fn palace_backfill_matches_and_is_idempotent() {
        let directory = tempfile::tempdir().unwrap();
        let palace_path = directory.path().join("palace.db");
        {
            let palace = rusqlite::Connection::open(&palace_path).unwrap();
            palace
                .execute(
                    "CREATE TABLE knowledge_entries(id TEXT PRIMARY KEY, title TEXT, content TEXT)",
                    [],
                )
                .unwrap();
            palace
                .execute(
                    "INSERT INTO knowledge_entries VALUES ('k1','/src/principles.md','架构原则：先盘点结构角色，再改组件。')",
                    [],
                )
                .unwrap();
        }
        let mut store = Store::open(directory.path().join("gs")).unwrap();
        let claim = KnowledgeId::new();
        CanonicalEngine::new(&mut store)
            .publish(
                claim.clone(),
                CanonicalPayload::Assertion(gswiki_domain::AssertionPayload {
                    form: gswiki_domain::AssertionForm::Claim,
                    claim_text: Some("架构原则：先盘点结构角色，再改组件。".into()),
                    relation: None,
                    valid: gswiki_domain::ValidInterval::unknown(),
                }),
                None,
                CommandControl::new("test", "publish", "palace-claim"),
            )
            .unwrap();

        let predicted = backfill_palace_claims(&store, &palace_path, true).unwrap();
        assert_eq!(predicted.candidates, 1);
        assert_eq!(
            predicted.inserted, 1,
            "内容匹配命中应预测补建: {predicted:?}"
        );
        let real = backfill_palace_claims(&store, &palace_path, false).unwrap();
        assert_eq!(real.inserted, predicted.inserted);
        let after = backfill_palace_claims(&store, &palace_path, true).unwrap();
        assert_eq!(after.inserted, 0, "实跑后不得再报插入: {after:?}");
        assert_eq!(after.skipped, 1);
        // 原始库只读：knowledge_entries 行数不变。
        let n: i64 = rusqlite::Connection::open(&palace_path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM knowledge_entries", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "原始库不得被修改");
    }

    /// dry-run 必须与实跑一致：预测「将插入」的数量等于实跑插入数，
    /// 实跑后的 dry-run 必须全部 skipped（幂等）。防止治理决策基于虚报空间。
    #[test]
    fn dry_run_prediction_matches_real_execution() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let claim = KnowledgeId::new();
        CanonicalEngine::new(&mut store)
            .publish(
                claim.clone(),
                CanonicalPayload::Concept {
                    name: "测试概念".into(),
                    aliases: vec![],
                    summary: "dry-run 保真度测试用的足够长摘要内容。".into(),
                },
                None,
                CommandControl::new("test", "publish", "dry-run-fidelity"),
            )
            .unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO canonical_imported_section(
                knowledge_id, source_path, heading, content, content_hash, imported_at
             ) VALUES (?1,'docs/a.md','章节','正文内容','hash-a','2026-01-01')",
                [claim.as_str()],
            )
            .unwrap();

        // 首次 dry-run：预测 inserted=1（证据尚不存在）。
        let predicted = backfill(&store, true).unwrap();
        assert_eq!(
            predicted.inserted, 1,
            "首次 dry-run 应预测插入: {predicted:?}"
        );
        assert_eq!(predicted.skipped, 0);

        // 实跑：插入数必须与预测一致。
        let real = backfill(&store, false).unwrap();
        assert_eq!(
            real.inserted, predicted.inserted,
            "实跑与 dry-run 预测必须一致"
        );

        // 再次 dry-run：证据已建，候选过滤后应为零（候选语义=缺证据数，
        // 已建证据者不再进入候选，而非旧语义的全集 skipped）。
        let after = backfill(&store, true).unwrap();
        assert_eq!(after.inserted, 0, "实跑后 dry-run 不得再报插入: {after:?}");
        assert_eq!(
            after.candidates, 0,
            "候选语义为缺证据数，实跑后应为零: {after:?}"
        );
        assert_eq!(after.skipped, 0);
    }
}
