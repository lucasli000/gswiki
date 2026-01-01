use crate::{ArtifactId, AuditId, ContentHash, OperationId, SnapshotId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageStatus {
    NotStarted,
    Complete,
    Partial,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditCoverage {
    pub candidates: CoverageStatus,
    pub observable_execution: CoverageStatus,
    pub scene_state: CoverageStatus,
    pub reference_frame: CoverageStatus,
}

impl Default for AuditCoverage {
    fn default() -> Self {
        Self {
            candidates: CoverageStatus::NotStarted,
            observable_execution: CoverageStatus::NotStarted,
            scene_state: CoverageStatus::NotStarted,
            reference_frame: CoverageStatus::NotStarted,
        }
    }
}

impl AuditCoverage {
    pub fn strict_complete(self) -> bool {
        self.candidates == CoverageStatus::Complete
            && self.observable_execution == CoverageStatus::Complete
            && self.scene_state == CoverageStatus::Complete
            && self.reference_frame == CoverageStatus::Complete
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub artifact_id: ArtifactId,
    pub hash: ContentHash,
    pub bytes: u64,
    pub media_type: String,
}

impl ArtifactRef {
    pub fn for_bytes(bytes: &[u8], media_type: impl Into<String>) -> Self {
        let hash = ContentHash::from_bytes(bytes);
        let artifact_id = ArtifactId::from_value(format!("art_{}", hash.hex_suffix()))
            .unwrap_or_else(|error| panic!("generated artifact id is valid: {error}"));
        Self {
            artifact_id,
            hash,
            bytes: bytes.len() as u64,
            media_type: media_type.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditStatus {
    Accepted,
    Executing,
    Sealing,
    Replaying,
    Certified,
    Partial,
    Incomplete,
    VerificationFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditManifest {
    pub audit_id: AuditId,
    pub operation_id: OperationId,
    pub snapshot_id: SnapshotId,
    pub status: AuditStatus,
    pub coverage: AuditCoverage,
    pub candidate_root: Option<ArtifactRef>,
    pub reasoning_root: Option<ArtifactRef>,
    pub scene_root: Option<ArtifactRef>,
    pub frame_root: Option<ArtifactRef>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl AuditManifest {
    pub fn new(operation_id: OperationId, snapshot_id: SnapshotId) -> Self {
        let now = Utc::now();
        Self {
            audit_id: AuditId::new(),
            operation_id,
            snapshot_id,
            status: AuditStatus::Accepted,
            coverage: AuditCoverage::default(),
            candidate_root: None,
            reasoning_root: None,
            scene_root: None,
            frame_root: None,
            created_at: now,
            updated_at: now,
        }
    }

    pub fn transition(&mut self, next: AuditStatus) -> Result<(), String> {
        let allowed = matches!(
            (self.status, next),
            (AuditStatus::Accepted, AuditStatus::Executing)
                | (AuditStatus::Accepted, AuditStatus::Incomplete)
                | (AuditStatus::Executing, AuditStatus::Sealing)
                | (AuditStatus::Executing, AuditStatus::Partial)
                | (AuditStatus::Executing, AuditStatus::Incomplete)
                | (AuditStatus::Sealing, AuditStatus::Replaying)
                | (AuditStatus::Sealing, AuditStatus::Partial)
                | (AuditStatus::Sealing, AuditStatus::Incomplete)
                | (AuditStatus::Replaying, AuditStatus::Certified)
                | (AuditStatus::Replaying, AuditStatus::VerificationFailed)
                | (AuditStatus::Replaying, AuditStatus::Partial)
        );
        if !allowed {
            return Err(format!(
                "invalid audit transition {:?} -> {:?}",
                self.status, next
            ));
        }
        if next == AuditStatus::Certified && !self.ready_to_certify() {
            return Err(
                "certification requires complete coverage and all four artifact roots".into(),
            );
        }
        self.status = next;
        self.updated_at = Utc::now();
        Ok(())
    }

    pub fn ready_to_certify(&self) -> bool {
        self.coverage.strict_complete()
            && self.candidate_root.is_some()
            && self.reasoning_root.is_some()
            && self.scene_root.is_some()
            && self.frame_root.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete_manifest() -> AuditManifest {
        let mut manifest = AuditManifest::new(OperationId::new(), SnapshotId::new());
        manifest.coverage = AuditCoverage {
            candidates: CoverageStatus::Complete,
            observable_execution: CoverageStatus::Complete,
            scene_state: CoverageStatus::Complete,
            reference_frame: CoverageStatus::Complete,
        };
        let artifact = ArtifactRef::for_bytes(b"audit", "application/octet-stream");
        manifest.candidate_root = Some(artifact.clone());
        manifest.reasoning_root = Some(artifact.clone());
        manifest.scene_root = Some(artifact.clone());
        manifest.frame_root = Some(artifact);
        manifest
    }

    #[test]
    fn certification_requires_artifacts_and_replay() {
        let mut manifest = complete_manifest();
        manifest.transition(AuditStatus::Executing).unwrap();
        assert!(manifest.transition(AuditStatus::Certified).is_err());
        manifest.transition(AuditStatus::Sealing).unwrap();
        manifest.transition(AuditStatus::Replaying).unwrap();
        manifest.transition(AuditStatus::Certified).unwrap();
        assert!(manifest.transition(AuditStatus::Executing).is_err());
    }

    #[test]
    fn artifacts_are_content_addressed() {
        let a = ArtifactRef::for_bytes(b"same", "application/octet-stream");
        let b = ArtifactRef::for_bytes(b"same", "application/octet-stream");
        assert_eq!(a.artifact_id, b.artifact_id);
        assert_eq!(a.hash, b.hash);
    }
}
