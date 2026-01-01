//! Source connector architecture for cloud and local file ingestion.
//! Connectors produce immutable SourceRevision records; knowledge extraction happens downstream.

use crate::{EngineError, Result, Store};
use gswiki_domain::{ContentHash, SourceId, SourceRevisionId};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, path::Path};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceDescriptor {
    pub source_id: SourceId,
    pub connector: String,
    pub external_id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRevisionRecord {
    pub source_revision_id: SourceRevisionId,
    pub source_id: SourceId,
    pub external_version: Option<String>,
    pub content_hash: ContentHash,
    pub observed_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSnapshot {
    pub path: String,
    pub size: u64,
    pub modified: String,
    pub content_hash: ContentHash,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectorStats {
    pub sources: u64,
    pub revisions: u64,
    pub new_revisions: u64,
    pub skipped: u64,
    pub errors: u64,
}

/// Local filesystem connector. Reads files from a directory tree,
/// deduplicates by content hash, and produces immutable SourceRevision records.
pub struct LocalFileConnector {
    root: String,
    extensions: Vec<String>,
}

impl LocalFileConnector {
    pub fn new(root: impl AsRef<Path>, extensions: Vec<String>) -> Self {
        Self {
            root: root.as_ref().to_string_lossy().into_owned(),
            extensions,
        }
    }

    /// Scan the directory and return file snapshots with content hashes.
    /// Does not modify the database; caller decides what to persist.
    pub fn scan(&self) -> Result<Vec<FileSnapshot>> {
        let root = Path::new(&self.root);
        if !root.exists() {
            return Err(EngineError::InvalidData(format!(
                "connector root does not exist: {root:?}"
            )));
        }
        let mut snapshots = Vec::new();
        self.walk(root, &mut snapshots)?;
        Ok(snapshots)
    }

    fn walk(&self, dir: &Path, snapshots: &mut Vec<FileSnapshot>) -> Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                self.walk(&path, snapshots)?;
            } else if path.is_file() {
                if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                    if self.extensions.iter().any(|e| e == ext) {
                        let content = std::fs::read(&path)?;
                        let hash = ContentHash::from_bytes(&content);
                        let metadata = std::fs::metadata(&path)?;
                        let modified = metadata
                            .modified()
                            .map(|t| {
                                let datetime: chrono::DateTime<chrono::Utc> = t.into();
                                datetime.to_rfc3339()
                            })
                            .unwrap_or_default();
                        snapshots.push(FileSnapshot {
                            path: path.to_string_lossy().into_owned(),
                            size: metadata.len(),
                            modified,
                            content_hash: hash,
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// Register scanned files as sources and revisions in the database.
    /// Only creates new revisions for changed content; idempotent.
    pub fn sync(&self, store: &Store) -> Result<ConnectorStats> {
        let snapshots = self.scan()?;
        let mut stats = ConnectorStats {
            sources: 0,
            revisions: 0,
            new_revisions: 0,
            skipped: 0,
            errors: 0,
        };
        let mut seen_sources: HashMap<String, SourceId> = HashMap::new();
        for snapshot in snapshots {
            let external_id = snapshot.path.clone();
            let source_id = match seen_sources.get(&external_id) {
                Some(id) => id.clone(),
                None => {
                    let id = SourceId::new();
                    seen_sources.insert(external_id.clone(), id.clone());
                    id
                }
            };
            // Register source; conflict target is the unique (connector, external_id) pair.
            store.connection().execute(
                "INSERT INTO canonical_source(source_id, connector, external_id, created_at)
                 VALUES (?1, ?2, ?3, datetime('now'))
                 ON CONFLICT(connector, external_id) DO UPDATE SET
                    connector = excluded.connector",
                rusqlite::params![source_id.as_str(), "local_file", external_id],
            )?;
            stats.sources += 1;

            // Check if revision already exists
            let existing: Option<String> = store
                .connection()
                .query_row(
                    "SELECT content_hash FROM canonical_source_revision csr
                     JOIN canonical_source cs ON cs.source_id = csr.source_id
                     WHERE cs.external_id = ?1 AND csr.content_hash = ?2",
                    rusqlite::params![external_id, snapshot.content_hash.as_str()],
                    |row| row.get(0),
                )
                .ok();
            if existing.is_some() {
                stats.skipped += 1;
                continue;
            }

            // Create new revision
            let revision_id = SourceRevisionId::new();
            store.connection().execute(
                "INSERT INTO canonical_source_revision(
                    source_revision_id, source_id, external_version, content_hash, observed_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    revision_id.as_str(),
                    source_id.as_str(),
                    snapshot.modified,
                    snapshot.content_hash.as_str(),
                    chrono::Utc::now().to_rfc3339()
                ],
            )?;
            stats.revisions += 1;
            stats.new_revisions += 1;
        }
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_file_connector_deduplicates() {
        let directory = tempfile::tempdir().unwrap();
        let file1 = directory.path().join("test1.md");
        let file2 = directory.path().join("test2.md");
        std::fs::write(&file1, "hello world").unwrap();
        std::fs::write(&file2, "hello world").unwrap(); // Same content
        std::fs::write(directory.path().join("other.txt"), "ignored").unwrap();

        let connector = LocalFileConnector::new(directory.path(), vec!["md".into()]);
        let snapshots = connector.scan().unwrap();
        assert_eq!(snapshots.len(), 2); // Only .md files
        assert_eq!(snapshots[0].content_hash, snapshots[1].content_hash);

        let store = Store::open(directory.path().join("db")).unwrap();
        let stats = connector.sync(&store).unwrap();
        assert_eq!(stats.sources, 2);
        assert_eq!(stats.new_revisions, 2); // Two sources, same content but different external_id
        assert_eq!(stats.skipped, 0);

        // Second sync should skip everything
        let stats2 = connector.sync(&store).unwrap();
        assert_eq!(stats2.new_revisions, 0);
        assert_eq!(stats2.skipped, 2);
    }
}
