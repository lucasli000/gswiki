use crate::{EngineError, Result};
use gswiki_domain::{ArtifactId, ArtifactRef};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone)]
pub struct ArtifactStore {
    root: PathBuf,
}

impl ArtifactStore {
    pub fn new(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    pub fn put(&self, bytes: &[u8], media_type: &str) -> Result<ArtifactRef> {
        let reference = ArtifactRef::for_bytes(bytes, media_type);
        let path = self.path_for(&reference.artifact_id)?;
        let parent = path.parent().ok_or_else(|| {
            EngineError::InvalidData("artifact path has no parent directory".into())
        })?;
        fs::create_dir_all(parent)?;
        if path.exists() {
            self.get(&reference)?;
            return Ok(reference);
        }

        let temporary = parent.join(format!(".tmp-{}", uuid::Uuid::new_v4().simple()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        if path.exists() {
            fs::remove_file(&temporary)?;
        } else {
            fs::rename(&temporary, &path)?;
        }
        self.get(&reference)?;
        Ok(reference)
    }

    pub fn get(&self, reference: &ArtifactRef) -> Result<Vec<u8>> {
        let path = self.path_for(&reference.artifact_id)?;
        let bytes = fs::read(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                EngineError::NotFound(format!("artifact {}", reference.artifact_id))
            } else {
                EngineError::Io(error)
            }
        })?;
        let actual = ArtifactRef::for_bytes(&bytes, &reference.media_type);
        if actual.hash != reference.hash || actual.bytes != reference.bytes {
            return Err(EngineError::InvalidData(format!(
                "artifact hash mismatch: {}",
                reference.artifact_id
            )));
        }
        Ok(bytes)
    }

    fn path_for(&self, artifact_id: &ArtifactId) -> Result<PathBuf> {
        let suffix = artifact_id.as_str().trim_start_matches("art_");
        let shard = suffix
            .get(..2)
            .ok_or_else(|| EngineError::InvalidData("artifact id suffix is too short".into()))?;
        Ok(self.root.join(shard).join(format!("{suffix}.bin")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifacts_deduplicate_and_detect_tampering() {
        let directory = tempfile::tempdir().unwrap();
        let store = ArtifactStore::new(directory.path()).unwrap();
        let first = store
            .put(b"candidate-data", "application/octet-stream")
            .unwrap();
        let second = store
            .put(b"candidate-data", "application/octet-stream")
            .unwrap();
        assert_eq!(first.artifact_id, second.artifact_id);
        assert_eq!(store.get(&first).unwrap(), b"candidate-data");

        let path = store.path_for(&first.artifact_id).unwrap();
        fs::write(path, b"tampered").unwrap();
        assert!(store.get(&first).is_err());

        let short_id = ArtifactRef {
            artifact_id: ArtifactId::from_value("art_x").unwrap(),
            hash: first.hash.clone(),
            bytes: first.bytes,
            media_type: first.media_type.clone(),
        };
        assert!(store.get(&short_id).is_err());
    }
}
