use crate::{asset::encode_splats, SceneError};
use gswiki_domain::{ContentHash, SceneObjectId, SnapshotId, SplatId};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SceneRole {
    Main,
    Relation,
    Aggregate,
    Historical,
    EvidenceSummary,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GaussianSplat {
    pub splat_id: SplatId,
    pub owner: SceneObjectId,
    pub role: SceneRole,
    pub center_milli: [i32; 3],
    pub radii_milli: [u32; 3],
    pub rgba: [u8; 4],
}

impl GaussianSplat {
    pub fn validate(&self) -> Result<(), SceneError> {
        if self.radii_milli.contains(&0) {
            return Err(SceneError::InvalidData(format!(
                "splat {} has a zero radius",
                self.splat_id
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickEntry {
    pub pick_key: u32,
    pub splat_id: SplatId,
    pub owner: SceneObjectId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScenePackageManifest {
    pub snapshot_id: SnapshotId,
    pub mapping_version: String,
    pub layout_epoch: u64,
    pub field_hash: ContentHash,
    pub asset_hash: ContentHash,
    pub splat_count: u64,
    pub pick_manifest: Vec<PickEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenePackage {
    pub manifest: ScenePackageManifest,
    pub asset_bytes: Vec<u8>,
}

pub fn build_package(
    snapshot_id: SnapshotId,
    mapping_version: impl Into<String>,
    layout_epoch: u64,
    mut splats: Vec<GaussianSplat>,
) -> Result<ScenePackage, SceneError> {
    let mapping_version = mapping_version.into();
    if mapping_version.trim().is_empty() {
        return Err(SceneError::InvalidData(
            "mapping version is required".into(),
        ));
    }
    let mut ids = HashSet::new();
    for splat in &splats {
        splat.validate()?;
        if !ids.insert(&splat.splat_id) {
            return Err(SceneError::InvalidData(format!(
                "duplicate splat id {}",
                splat.splat_id
            )));
        }
    }
    splats.sort_by(|a, b| a.splat_id.cmp(&b.splat_id));
    let field_bytes = serde_json::to_vec(&splats).map_err(SceneError::Json)?;
    let field_hash = ContentHash::from_bytes(&field_bytes);
    let asset_bytes = encode_splats(&splats)?;
    let asset_hash = ContentHash::from_bytes(&asset_bytes);
    let mut pick_manifest = Vec::with_capacity(splats.len());
    for (index, splat) in splats.iter().enumerate() {
        let pick_key = u32::try_from(index + 1)
            .map_err(|_| SceneError::InvalidData("too many splats for pick keys".into()))?;
        pick_manifest.push(PickEntry {
            pick_key,
            splat_id: splat.splat_id.clone(),
            owner: splat.owner.clone(),
        });
    }
    Ok(ScenePackage {
        manifest: ScenePackageManifest {
            snapshot_id,
            mapping_version,
            layout_epoch,
            field_hash,
            asset_hash,
            splat_count: splats.len() as u64,
            pick_manifest,
        },
        asset_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn splat(id: &str) -> GaussianSplat {
        GaussianSplat {
            splat_id: SplatId::from_value(format!("spl_{id}")).unwrap(),
            owner: SceneObjectId::from_value("sco_main").unwrap(),
            role: SceneRole::Main,
            center_milli: [0, 0, 0],
            radii_milli: [1000, 1000, 1000],
            rgba: [255, 0, 0, 128],
        }
    }

    #[test]
    fn package_is_stable_across_input_order() {
        let first =
            build_package(SnapshotId::new(), "map-v1", 1, vec![splat("a"), splat("b")]).unwrap();
        let second = build_package(
            first.manifest.snapshot_id.clone(),
            "map-v1",
            1,
            vec![splat("b"), splat("a")],
        )
        .unwrap();
        assert_eq!(first.manifest, second.manifest);
        assert_eq!(first.asset_bytes, second.asset_bytes);
    }
}
