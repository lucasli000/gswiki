use crate::{EngineError, Result};
use gswiki_domain::{ArtifactRef, AuditManifest, AuditStatus, OperationId};

pub struct AuditLedger<'a> {
    store: &'a crate::Store,
}

impl<'a> AuditLedger<'a> {
    pub fn new(store: &'a crate::Store) -> Self {
        Self { store }
    }

    pub fn save(&self, manifest: &AuditManifest) -> Result<()> {
        self.store.save_manifest(manifest)
    }

    pub fn transition(&self, manifest: &mut AuditManifest, next: AuditStatus) -> Result<()> {
        manifest
            .transition(next)
            .map_err(EngineError::InvalidState)?;
        self.store.save_manifest(manifest)
    }

    pub fn attach(
        &self,
        manifest: &AuditManifest,
        kind: &str,
        artifact: &ArtifactRef,
    ) -> Result<()> {
        self.store
            .attach_artifact(&manifest.operation_id, kind, artifact)
    }

    pub fn load(&self, operation_id: &OperationId) -> Result<AuditManifest> {
        self.store.load_manifest(operation_id)
    }
}
