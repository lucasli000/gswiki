//! High-dimensional semantic projection to 3D. The 3D view is derived, not authoritative.
//!
//! If canonical_search_vector has embeddings for enough items, we use a deterministic
//! signed hash projection from the dense embedding space; otherwise we fall back to a
//! deterministic layout. The projection spec is recorded so the same scene can be rebuilt.

use crate::{EngineError, Result, Store};
use gswiki_domain::{ContentHash, KnowledgeId, RevisionId};
use std::collections::HashMap;

pub const DEFAULT_MODEL: &str = "qwen3-embedding-0.6b";
pub const DEFAULT_DIM: usize = 1024;
pub const DEFAULT_SEED: &str = "gswiki-embedding-projection-v1";

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProjectionSpec {
    pub kind: String,
    pub model: String,
    pub source_dimensions: usize,
    pub seed: String,
    pub projection_hash: String,
}

impl ProjectionSpec {
    pub fn fallback() -> Self {
        Self {
            kind: "deterministic_layout_fallback".into(),
            model: "none".into(),
            source_dimensions: 0,
            seed: DEFAULT_SEED.into(),
            projection_hash: ContentHash::from_bytes(b"fallback").as_str().into(),
        }
    }

    pub fn signed_hash_projection(model: &str, dim: usize, seed: &str) -> Self {
        let spec = format!("{seed}:{model}:{dim}");
        Self {
            kind: "signed_hash_projection".into(),
            model: model.into(),
            source_dimensions: dim,
            seed: seed.into(),
            projection_hash: ContentHash::from_bytes(spec.as_bytes()).as_str().into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ScenePosition {
    pub knowledge_id: KnowledgeId,
    pub revision_id: Option<RevisionId>,
    pub center: [f32; 3],
}

#[derive(Debug, Clone)]
pub struct ProjectedPositions {
    pub spec: ProjectionSpec,
    pub positions: HashMap<String, [f32; 3]>,
}

pub fn project_positions(
    store: &Store,
    items: &[(KnowledgeId, Option<RevisionId>, f64)],
) -> Result<ProjectedPositions> {
    let ids: Vec<&str> = items.iter().map(|(id, _, _)| id.as_str()).collect();
    let embeddings = fetch_embeddings(store, &ids)?;
    let usable = embeddings.len() >= items.len().min(2);
    if usable
        && !embeddings
            .values()
            .any(|vector| vector.len() != DEFAULT_DIM)
    {
        let spec = ProjectionSpec::signed_hash_projection(DEFAULT_MODEL, DEFAULT_DIM, DEFAULT_SEED);
        let positions = signed_hash_positions(&embeddings, DEFAULT_SEED);
        Ok(ProjectedPositions { spec, positions })
    } else {
        let positions = fallback_positions(items);
        Ok(ProjectedPositions {
            spec: ProjectionSpec::fallback(),
            positions,
        })
    }
}

fn fetch_embeddings(store: &Store, ids: &[&str]) -> Result<HashMap<String, Vec<f32>>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = std::iter::repeat_n("?", ids.len())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT knowledge_id, embedding FROM canonical_search_vector WHERE knowledge_id IN ({placeholders})"
    );
    let mut statement = store.connection().prepare(&sql)?;
    let rows = statement.query_map(rusqlite::params_from_iter(ids.iter().copied()), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (id, blob) = row?;
        if let Ok(vector) = unpack_f32(&blob) {
            out.insert(id, vector);
        }
    }
    Ok(out)
}

fn unpack_f32(blob: &[u8]) -> Result<Vec<f32>> {
    if !blob.len().is_multiple_of(4) {
        return Err(EngineError::InvalidData(
            "embedding blob length mismatch".into(),
        ));
    }
    Ok(blob
        .chunks_exact(4)
        .map(|chunk| {
            let bytes: [u8; 4] = chunk.try_into().unwrap_or([0; 4]);
            f32::from_le_bytes(bytes)
        })
        .collect())
}

fn signed_hash_positions(
    embeddings: &HashMap<String, Vec<f32>>,
    seed: &str,
) -> HashMap<String, [f32; 3]> {
    let dim = embeddings
        .values()
        .next()
        .map(Vec::len)
        .unwrap_or(DEFAULT_DIM)
        .max(1);
    let scale = 1.0 / (dim as f32).sqrt();
    let mut raw: HashMap<String, [f32; 3]> = HashMap::new();
    for (id, vector) in embeddings {
        let mut axis = [0.0_f32; 3];
        for (d, value) in vector.iter().enumerate() {
            for (a, axis_value) in axis.iter_mut().enumerate() {
                let sign = projection_sign(seed, d, a);
                *axis_value += sign * (*value) * scale;
            }
        }
        raw.insert(id.clone(), axis);
    }
    normalize_positions(&raw)
}

fn projection_sign(seed: &str, dimension: usize, axis: usize) -> f32 {
    let spec = format!("{seed}:{dimension}:{axis}");
    let hash = ContentHash::from_bytes(spec.as_bytes());
    let hex = hash.hex_suffix();
    let byte = u8::from_str_radix(&hex[0..2], 16).unwrap_or(0);
    if byte & 1 == 0 {
        1.0
    } else {
        -1.0
    }
}

fn normalize_positions(raw: &HashMap<String, [f32; 3]>) -> HashMap<String, [f32; 3]> {
    let mut centered = HashMap::new();
    let n = raw.len().max(1) as f64;
    let mut mean = [0.0_f64; 3];
    for position in raw.values() {
        for (mean_value, coordinate) in mean.iter_mut().zip(position.iter()) {
            *mean_value += f64::from(*coordinate);
        }
    }
    for mean_value in mean.iter_mut() {
        *mean_value /= n;
    }
    let mean_f32 = [mean[0] as f32, mean[1] as f32, mean[2] as f32];
    let mut max_extent = 0.0_f32;
    for (id, position) in raw {
        let mut shifted = [0.0_f32; 3];
        for a in 0..3 {
            shifted[a] = position[a] - mean_f32[a];
            max_extent = max_extent.max(shifted[a].abs());
        }
        centered.insert(id.clone(), shifted);
    }
    let target_extent = 8.0_f32;
    let scale = if max_extent > 0.0 {
        target_extent / max_extent
    } else {
        1.0
    };
    centered
        .into_iter()
        .map(|(id, position)| {
            let scaled = [
                position[0] * scale,
                position[1] * scale,
                position[2] * scale,
            ];
            (id, scaled)
        })
        .collect()
}

fn fallback_positions(
    items: &[(KnowledgeId, Option<RevisionId>, f64)],
) -> HashMap<String, [f32; 3]> {
    let mut raw: HashMap<String, [f32; 3]> = HashMap::new();
    let count = items.len().max(1) as f32;
    for (index, (id, _, score)) in items.iter().enumerate() {
        let i = index as f32;
        let angle = (i / count) * std::f32::consts::TAU;
        let phi = std::f32::consts::PI * (i + 0.5) / count;
        let theta = std::f32::consts::TAU * i * 0.618_033_97;
        let radius = 2.2 + count * 0.035;
        let center = [
            angle.cos() * 3.0 + radius * phi.sin() * theta.cos(),
            radius * phi.cos(),
            angle.sin() * 3.0 + radius * phi.sin() * theta.sin(),
        ];
        let jitter = ((*score as f32) * 0.05).clamp(0.0, 0.05);
        raw.insert(
            id.as_str().to_owned(),
            [center[0] + jitter, center[1] + jitter, center[2] + jitter],
        );
    }
    normalize_positions(&raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CanonicalEngine, CommandControl, VectorIndex};
    use gswiki_domain::CanonicalPayload;

    #[test]
    fn projection_is_deterministic_and_normalized() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let mut items = Vec::new();
        for index in 0..5 {
            let id = KnowledgeId::new();
            CanonicalEngine::new(&mut store)
                .publish(
                    id.clone(),
                    CanonicalPayload::Concept {
                        name: format!("concept-{index}"),
                        aliases: vec![],
                        summary: format!("summary {index}"),
                    },
                    None,
                    CommandControl::new("test", "publish", &format!("proj-{index}")),
                )
                .unwrap();
            items.push((id, None, 0.5));
        }
        let first = project_positions(&store, &items).unwrap();
        let second = project_positions(&store, &items).unwrap();
        assert_eq!(first.spec, second.spec);
        assert_eq!(first.positions, second.positions);
        assert_eq!(first.spec.kind, "deterministic_layout_fallback");
    }

    #[test]
    fn signed_hash_projection_uses_embeddings_when_available() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let id = KnowledgeId::new();
        CanonicalEngine::new(&mut store)
            .publish(
                id.clone(),
                CanonicalPayload::Concept {
                    name: "embedded".into(),
                    aliases: vec![],
                    summary: "embedded summary".into(),
                },
                None,
                CommandControl::new("test", "publish", "proj-embed"),
            )
            .unwrap();
        let vector: Vec<f32> = (0..DEFAULT_DIM).map(|i| (i % 7) as f32 / 100.0).collect();
        VectorIndex::new(&store)
            .upsert_embedding(
                &id,
                &RevisionId::new(),
                &vector,
                &ContentHash::from_bytes(b"test"),
                "test-model",
            )
            .unwrap();
        let items: Vec<(KnowledgeId, Option<RevisionId>, f64)> = vec![(id.clone(), None, 0.5)];
        let projected = project_positions(&store, &items).unwrap();
        assert_eq!(projected.spec.kind, "signed_hash_projection");
        assert!(projected.positions.contains_key(id.as_str()));
    }
}
