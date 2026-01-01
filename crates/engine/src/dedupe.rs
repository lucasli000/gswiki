//! Whole-asset deduplication with a read-only default.
//!
//! Only active objects of the same kind with identical head content hashes are
//! automatic merge candidates. Equal titles with different payloads remain a
//! human-review signal and are never merged by this module.

use crate::{CanonicalEngine, CommandControl, EngineError, Result, Store};
use gswiki_domain::{KnowledgeId, RevisionId};
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AssetMergePlan {
    pub kind: String,
    pub title: String,
    pub content_hash: String,
    pub survivor: String,
    pub merged: String,
    pub expected_revision: String,
}

#[derive(Debug, Default, Serialize)]
pub struct AssetDedupeReport {
    pub dry_run: bool,
    pub exact_duplicate_groups: usize,
    pub title_review_groups: u64,
    pub relation_review_duplicates: u64,
    pub merge_plans: Vec<AssetMergePlan>,
    pub merged: usize,
}

/// Plan or apply exact-content merges. Applying still goes through CanonicalEngine
/// so lifecycle changes, redirects and audit records stay consistent.
pub fn dedupe_assets(store: &mut Store, dry_run: bool) -> Result<AssetDedupeReport> {
    let (merge_plans, relation_review_duplicates) = load_merge_plans(store)?;
    let exact_duplicate_groups = merge_plans
        .iter()
        .map(|plan| (plan.kind.clone(), plan.content_hash.clone()))
        .collect::<BTreeSet<_>>()
        .len();
    let title_review_groups = count_title_review_groups(store)?;
    let mut report = AssetDedupeReport {
        dry_run,
        exact_duplicate_groups,
        title_review_groups,
        relation_review_duplicates,
        merge_plans,
        merged: 0,
    };
    if dry_run {
        return Ok(report);
    }
    for plan in &report.merge_plans {
        let survivor = KnowledgeId::from_value(&plan.survivor).map_err(EngineError::InvalidData)?;
        let merged = KnowledgeId::from_value(&plan.merged).map_err(EngineError::InvalidData)?;
        let expected_revision =
            RevisionId::from_value(&plan.expected_revision).map_err(EngineError::InvalidData)?;
        let mut control = CommandControl::new(
            "asset-dedupe",
            "identical active head content hash; explicit operator confirmation",
            &format!("asset-dedupe:{}:{}", plan.content_hash, plan.merged),
        );
        control.confirmed_same_meaning = true;
        CanonicalEngine::new(&mut *store).merge(survivor, merged, expected_revision, control)?;
        report.merged += 1;
    }
    Ok(report)
}

fn load_merge_plans(store: &Store) -> Result<(Vec<AssetMergePlan>, u64)> {
    // Prefer the object that already owns the most live inbound references and
    // evidence; age and id make the choice deterministic when those scores tie.
    let mut statement = store.connection().prepare(
        "WITH current AS (
             SELECT ko.knowledge_id,ko.kind,ko.head_revision,ko.created_at,kr.content_hash,
                    COALESCE(json_extract(kr.payload_json,'$.value.name'),
                             json_extract(kr.payload_json,'$.value.claim_text'),
                             json_extract(kr.payload_json,'$.value.relation.predicate_id'),'') title,
                    (SELECT COUNT(*) FROM relation_participant rp
                     JOIN knowledge_object ro ON ro.head_revision=rp.revision_id AND ro.state='active'
                     WHERE rp.target_id=ko.knowledge_id) inbound,
                    (SELECT COUNT(*) FROM canonical_evidence_link cel
                     WHERE cel.subject_id=ko.knowledge_id) evidence,
                    (SELECT COUNT(*) FROM relation_participant rp
                     WHERE rp.revision_id=ko.head_revision) outbound
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id=ko.head_revision
             WHERE ko.state='active'
         ), ranked AS (
             SELECT *,COUNT(*) OVER(PARTITION BY kind,content_hash) group_size,
                    ROW_NUMBER() OVER(PARTITION BY kind,content_hash
                        ORDER BY inbound DESC,evidence DESC,outbound DESC,created_at,knowledge_id) keeper_rank
             FROM current
         ), keepers AS (
             SELECT kind,content_hash,knowledge_id survivor
             FROM ranked WHERE group_size>1 AND keeper_rank=1
         )
         SELECT d.kind,SUBSTR(d.title,1,200),d.content_hash,k.survivor,
                d.knowledge_id,d.head_revision,d.outbound
         FROM ranked d JOIN keepers k ON k.kind=d.kind AND k.content_hash=d.content_hash
         WHERE d.group_size>1 AND d.knowledge_id<>k.survivor
         ORDER BY d.kind,d.content_hash,d.knowledge_id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            AssetMergePlan {
                kind: row.get(0)?,
                title: row.get(1)?,
                content_hash: row.get(2)?,
                survivor: row.get(3)?,
                merged: row.get(4)?,
                expected_revision: row.get(5)?,
            },
            row.get::<_, i64>(6)?,
        ))
    })?;
    let mut plans = Vec::new();
    let mut relation_review_duplicates = 0;
    for row in rows {
        let (plan, outbound) = row?;
        if outbound == 0 {
            plans.push(plan);
        } else {
            relation_review_duplicates += 1;
        }
    }
    Ok((plans, relation_review_duplicates))
}

fn count_title_review_groups(store: &Store) -> Result<u64> {
    let count: i64 = store.connection().query_row(
        "WITH current AS (
             SELECT ko.kind,kr.content_hash,
                    LOWER(TRIM(COALESCE(json_extract(kr.payload_json,'$.value.name'),
                             json_extract(kr.payload_json,'$.value.claim_text'),
                             json_extract(kr.payload_json,'$.value.relation.predicate_id'),''))) title
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id=ko.head_revision
             WHERE ko.state='active'
         ) SELECT COUNT(*) FROM (
             SELECT kind,title FROM current WHERE title<>''
             GROUP BY kind,title
             HAVING COUNT(*)>1 AND COUNT(DISTINCT content_hash)>1
         )",
        [],
        |row| row.get(0),
    )?;
    Ok(count as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CanonicalEngine, CommandControl};
    use gswiki_domain::{CanonicalPayload, KnowledgeId};

    fn publish(store: &mut Store, name: &str, summary: &str, key: &str) -> String {
        let id = KnowledgeId::new();
        CanonicalEngine::new(store)
            .publish(
                id.clone(),
                CanonicalPayload::Concept {
                    name: name.into(),
                    aliases: vec![],
                    summary: summary.into(),
                },
                None,
                CommandControl::new("dedupe-test", "fixture", key),
            )
            .unwrap();
        id.as_str().to_owned()
    }

    #[test]
    fn dry_run_plans_only_exact_duplicates_without_writing() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let first = publish(&mut store, "Same", "identical", "first");
        let second = publish(&mut store, "Same", "identical", "second");
        let different = publish(&mut store, "Same", "different", "different");

        let report = dedupe_assets(&mut store, true).unwrap();

        assert_eq!(report.exact_duplicate_groups, 1);
        assert_eq!(report.merge_plans.len(), 1);
        assert_eq!(report.title_review_groups, 1);
        assert_eq!(report.merged, 0);
        let plan = &report.merge_plans[0];
        assert_eq!(plan.survivor, first);
        assert_eq!(plan.merged, second);
        assert_ne!(plan.merged, different);
        let active: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM knowledge_object WHERE state='active'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(active, 3);
    }

    #[test]
    fn apply_merges_every_excess_copy_and_preserves_redirects() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let first = publish(&mut store, "Same", "identical", "first");
        let second = publish(&mut store, "Same", "identical", "second");
        let third = publish(&mut store, "Same", "identical", "third");
        let referrer = publish(&mut store, "Referrer", "different", "referrer");
        let referrer_revision: String = store
            .connection()
            .query_row(
                "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
                [&referrer],
                |row| row.get(0),
            )
            .unwrap();
        store.connection().execute(
            "INSERT INTO relation_participant(revision_id,role_id,ordinal,target_id,basis_revision)
             VALUES (?1,'mentions',0,?2,NULL)",
            [&referrer_revision, &first],
        ).unwrap();
        let second_revision: String = store
            .connection()
            .query_row(
                "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
                [&second],
                |row| row.get(0),
            )
            .unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO canonical_source(source_id,connector,external_id,created_at)
             VALUES ('source_test','test','external','2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        store.connection().execute(
            "INSERT INTO canonical_source_revision(source_revision_id,source_id,external_version,content_hash,observed_at)
             VALUES ('source_revision_test','source_test',NULL,'hash','2026-01-01T00:00:00Z')",
            [],
        ).unwrap();
        store.connection().execute(
            "INSERT INTO canonical_evidence(evidence_id,source_revision_id,locator,excerpt,content_hash,superseded_by)
             VALUES ('evidence_test','source_revision_test','locator','excerpt','hash',NULL)",
            [],
        ).unwrap();
        store.connection().execute(
            "INSERT INTO canonical_evidence_link(evidence_id,subject_id,subject_revision,effect)
             VALUES ('evidence_test',?1,?2,'supports')",
            [&second, &second_revision],
        ).unwrap();

        let report = dedupe_assets(&mut store, false).unwrap();

        assert_eq!(report.merge_plans.len(), 2);
        assert_eq!(report.merged, 2);
        let active: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM knowledge_object WHERE state='active'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(active, 2);
        for duplicate in [second, third] {
            let target: String = store
                .connection()
                .query_row(
                    "SELECT target_id FROM identity_redirect WHERE source_id=?1",
                    [duplicate],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(target, first);
        }
        let inherited_evidence: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_evidence_link
                 WHERE subject_id=?1 AND evidence_id='evidence_test'",
                [&first],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(inherited_evidence, 1);
    }

    #[test]
    fn duplicates_with_outgoing_relations_on_multiple_copies_stay_in_review() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let first = publish(&mut store, "Same", "identical", "first");
        let second = publish(&mut store, "Same", "identical", "second");
        for (id, target, role) in [
            (&first, &second, "first_relation"),
            (&second, &first, "second_relation"),
        ] {
            let revision: String = store
                .connection()
                .query_row(
                    "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
                    [id],
                    |row| row.get(0),
                )
                .unwrap();
            store.connection().execute(
                "INSERT INTO relation_participant(revision_id,role_id,ordinal,target_id,basis_revision)
                 VALUES (?1,?2,0,?3,NULL)",
                rusqlite::params![&revision, role, target],
            ).unwrap();
        }

        let report = dedupe_assets(&mut store, true).unwrap();

        assert!(report.merge_plans.is_empty());
    }
}
