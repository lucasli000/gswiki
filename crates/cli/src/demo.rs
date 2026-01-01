use anyhow::{bail, Context, Result};
use chrono::Utc;
use gswiki_domain::{
    ArtifactRef, AuditManifest, AuditStatus, CanonicalPayload, ContentHash, CoverageStatus,
    KnowledgeId, OperationEnvelope, SceneObjectId, SnapshotId, SplatId, ViewSpec, ViewSpecId,
};
use gswiki_engine::{
    ArtifactStore, AuditLedger, CandidateArtifactManifest, CandidateBatch, CandidateRecord,
    CandidateStatus, CanonicalEngine, CaptureMode, CommandControl, ExecutionEvent, ExecutionRecord,
    InteractionKind, Store,
};
use gswiki_scene::{
    build_package, decode_splats, render_reference, GaussianSplat, ReferenceView,
    ScenePackageManifest, SceneRole,
};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SceneAuditRecord {
    package: ScenePackageManifest,
    view_spec: ViewSpec,
    reference_view: ReferenceView,
    frame_hash: ContentHash,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DemoSummary {
    pub operation_id: String,
    pub audit_status: AuditStatus,
    pub candidate_records: u64,
    pub scene_splats: u64,
    pub reference_frame_hash: ContentHash,
    pub artifacts: usize,
}

pub fn run_demo(root: &Path) -> Result<DemoSummary> {
    let mut store = Store::open(root)?;
    let envelope = OperationEnvelope::new("demo.full_audit");
    let snapshot = SnapshotId::new();
    let knowledge_alpha = KnowledgeId::new();
    let knowledge_beta = KnowledgeId::new();
    let (revision_alpha, revision_beta) = {
        let mut canonical = CanonicalEngine::new(&mut store);
        let alpha = canonical.publish(
            knowledge_alpha.clone(),
            CanonicalPayload::Concept {
                name: "Audited Alpha".into(),
                aliases: vec![],
                summary: "Canonical concept used by the audit demo".into(),
            },
            None,
            CommandControl::new(
                "demo",
                "publish demo alpha",
                &format!("{}-alpha", envelope.operation_id),
            ),
        )?;
        let beta = canonical.publish(
            knowledge_beta.clone(),
            CanonicalPayload::Concept {
                name: "Audited Beta".into(),
                aliases: vec![],
                summary: "Rejected demo candidate with canonical provenance".into(),
            },
            None,
            CommandControl::new(
                "demo",
                "publish demo beta",
                &format!("{}-beta", envelope.operation_id),
            ),
        )?;
        (
            alpha.head_revisions[0].revision_id.clone(),
            beta.head_revisions[0].revision_id.clone(),
        )
    };
    let artifacts = store.artifact_store()?;
    let ledger = AuditLedger::new(&store);
    let mut audit = AuditManifest::new(envelope.operation_id.clone(), snapshot.clone());
    ledger.save(&audit)?;
    ledger.transition(&mut audit, AuditStatus::Executing)?;

    let batch = CandidateBatch {
        operation_id: envelope.operation_id.clone(),
        stage: "lexical".into(),
        index_revision: "demo-index-v1".into(),
        records: vec![
            CandidateRecord {
                occurrence_id: "lexical-0".into(),
                knowledge_id: knowledge_alpha.clone(),
                revision_id: Some(revision_alpha.clone()),
                route: "fts5".into(),
                score_bits: 0.91_f64.to_bits(),
                rank: 0,
                status: CandidateStatus::Emitted,
                reason: None,
                parent_occurrence_id: None,
            },
            CandidateRecord {
                occurrence_id: "lexical-1".into(),
                knowledge_id: knowledge_beta.clone(),
                revision_id: Some(revision_beta.clone()),
                route: "fts5".into(),
                score_bits: 0.22_f64.to_bits(),
                rank: 1,
                status: CandidateStatus::Rejected,
                reason: Some("below_demo_threshold".into()),
                parent_occurrence_id: None,
            },
        ],
    };
    let candidate_chunk = batch.put(&artifacts)?;
    ledger.attach(&audit, "candidate_chunk", &candidate_chunk)?;
    let candidate_manifest = CandidateArtifactManifest {
        operation_id: envelope.operation_id.clone(),
        chunks: vec![candidate_chunk],
        total_records: batch.records.len() as u64,
    };
    let candidate_root = put_json(
        &artifacts,
        &candidate_manifest,
        "application/vnd.gswiki.candidate-manifest+json",
    )?;
    ledger.attach(&audit, "candidate_root", &candidate_root)?;
    audit.candidate_root = Some(candidate_root);
    audit.coverage.candidates = CoverageStatus::Complete;

    let execution = ExecutionRecord {
        operation_id: envelope.operation_id.clone(),
        provider: "deterministic-demo".into(),
        model: "none".into(),
        capture_mode: CaptureMode::ObservableOnly,
        events: vec![
            ExecutionEvent {
                sequence: 0,
                kind: InteractionKind::ModelRequest,
                observed_at: Utc::now(),
                payload: serde_json::json!({"query": "show deterministic knowledge"}),
            },
            ExecutionEvent {
                sequence: 1,
                kind: InteractionKind::ModelResponse,
                observed_at: Utc::now(),
                payload: serde_json::json!({"selected": [knowledge_alpha]}),
            },
        ],
    };
    let execution_root = execution.put(&artifacts)?;
    ledger.attach(&audit, "execution_root", &execution_root)?;
    audit.reasoning_root = Some(execution_root);
    audit.coverage.observable_execution = CoverageStatus::Complete;

    let owner_alpha = SceneObjectId::from_value("sco_demo_alpha").map_err(anyhow::Error::msg)?;
    let owner_beta = SceneObjectId::from_value("sco_demo_beta").map_err(anyhow::Error::msg)?;
    let splats = vec![
        GaussianSplat {
            splat_id: SplatId::from_value("spl_demo_alpha_core").map_err(anyhow::Error::msg)?,
            owner: owner_alpha,
            role: SceneRole::Main,
            center_milli: [-2_000, 0, 0],
            radii_milli: [3_000, 3_000, 3_000],
            rgba: [64, 160, 255, 220],
        },
        GaussianSplat {
            splat_id: SplatId::from_value("spl_demo_beta_core").map_err(anyhow::Error::msg)?,
            owner: owner_beta,
            role: SceneRole::Main,
            center_milli: [2_000, 0, 0],
            radii_milli: [3_000, 3_000, 3_000],
            rgba: [255, 128, 64, 220],
        },
    ];
    let package = build_package(snapshot.clone(), "demo-map-v1", 1, splats)?;
    let asset_ref = artifacts.put(
        &package.asset_bytes,
        "application/vnd.gswiki.gaussian-assets",
    )?;
    ledger.attach(&audit, "scene_asset", &asset_ref)?;
    let reference_view = ReferenceView::new(64, 64, 1)?;
    let frame = render_reference(reference_view, &decode_splats(&package.asset_bytes)?)?;
    let frame_ref = artifacts.put(&frame.rgba, "application/vnd.gswiki.rgba8")?;
    ledger.attach(&audit, "reference_frame", &frame_ref)?;
    let scene_state = SceneAuditRecord {
        package: package.manifest.clone(),
        view_spec: ViewSpec {
            id: ViewSpecId::new(),
            snapshot_id: snapshot,
            scene_revision: package.manifest.asset_hash.to_string(),
            focus: vec![knowledge_alpha],
            camera: None,
            trace_id: None,
        },
        reference_view,
        frame_hash: frame.hash(),
    };
    let scene_root = put_json(
        &artifacts,
        &scene_state,
        "application/vnd.gswiki.scene-state+json",
    )?;
    ledger.attach(&audit, "scene_root", &scene_root)?;
    audit.scene_root = Some(scene_root);
    audit.frame_root = Some(frame_ref);
    audit.coverage.scene_state = CoverageStatus::Complete;
    audit.coverage.reference_frame = CoverageStatus::Complete;
    ledger.save(&audit)?;
    ledger.transition(&mut audit, AuditStatus::Sealing)?;
    ledger.transition(&mut audit, AuditStatus::Replaying)?;

    let replayed = replay(&artifacts, &audit, &asset_ref)?;
    if replayed != batch.records.len() as u64 {
        bail!("candidate replay count mismatch");
    }
    ledger.transition(&mut audit, AuditStatus::Certified)?;
    let persisted = ledger.load(&audit.operation_id)?;
    if persisted.status != AuditStatus::Certified {
        bail!("certified audit state was not persisted");
    }
    Ok(DemoSummary {
        operation_id: audit.operation_id.to_string(),
        audit_status: persisted.status,
        candidate_records: replayed,
        scene_splats: package.manifest.splat_count,
        reference_frame_hash: frame.hash(),
        artifacts: store.list_artifacts(&audit.operation_id)?.len(),
    })
}

fn replay(
    artifacts: &ArtifactStore,
    audit: &AuditManifest,
    asset_ref: &ArtifactRef,
) -> Result<u64> {
    let candidate_root = audit
        .candidate_root
        .as_ref()
        .context("missing candidate root")?;
    let candidate_manifest: CandidateArtifactManifest =
        serde_json::from_slice(&artifacts.get(candidate_root)?)?;
    let mut candidate_count = 0;
    for chunk in &candidate_manifest.chunks {
        let batch = CandidateBatch::decode(&artifacts.get(chunk)?)?;
        candidate_count += batch.records.len() as u64;
    }
    if candidate_count != candidate_manifest.total_records {
        bail!("candidate manifest count mismatch");
    }

    let execution_root = audit
        .reasoning_root
        .as_ref()
        .context("missing execution root")?;
    ExecutionRecord::decode(&artifacts.get(execution_root)?)?;
    let scene_root = audit.scene_root.as_ref().context("missing scene root")?;
    let scene: SceneAuditRecord = serde_json::from_slice(&artifacts.get(scene_root)?)?;
    let splats = decode_splats(&artifacts.get(asset_ref)?)?;
    let rebuilt = build_package(
        scene.package.snapshot_id.clone(),
        scene.package.mapping_version.clone(),
        scene.package.layout_epoch,
        splats.clone(),
    )?;
    if rebuilt.manifest != scene.package {
        bail!("scene manifest mismatch during replay");
    }
    let rendered = render_reference(scene.reference_view, &splats)?;
    if rendered.hash() != scene.frame_hash {
        bail!("reference frame hash mismatch during replay");
    }
    let stored_frame = audit.frame_root.as_ref().context("missing frame root")?;
    if artifacts.get(stored_frame)? != rendered.rgba {
        bail!("stored reference frame bytes differ from replay");
    }
    Ok(candidate_count)
}

fn put_json<T: Serialize>(
    artifacts: &ArtifactStore,
    value: &T,
    media_type: &str,
) -> Result<ArtifactRef> {
    let bytes = serde_json::to_vec(value)?;
    Ok(artifacts.put(&bytes, media_type)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_replays_and_certifies() {
        let directory = tempfile::tempdir().unwrap();
        let summary = run_demo(directory.path()).unwrap();
        assert_eq!(summary.audit_status, AuditStatus::Certified);
        assert_eq!(summary.candidate_records, 2);
        assert_eq!(summary.scene_splats, 2);
        assert_eq!(
            summary.reference_frame_hash.as_str(),
            "sha256:9faa7d3e7529ac2be0488079366e63a3180ce2a9c7913701843730a35a8bb536"
        );
        assert!(summary.artifacts >= 6);
    }
}
