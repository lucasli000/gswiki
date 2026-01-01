use crate::{EngineError, Result};
use gswiki_domain::{ArtifactRef, KnowledgeId, OperationId, RevisionId};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

const MAGIC: &[u8; 8] = b"GSWCAND1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateStatus {
    Emitted,
    Rejected,
    Deferred,
    Fused,
}

impl CandidateStatus {
    fn code(self) -> u8 {
        match self {
            Self::Emitted => 1,
            Self::Rejected => 2,
            Self::Deferred => 3,
            Self::Fused => 4,
        }
    }

    fn from_code(code: u8) -> Result<Self> {
        match code {
            1 => Ok(Self::Emitted),
            2 => Ok(Self::Rejected),
            3 => Ok(Self::Deferred),
            4 => Ok(Self::Fused),
            _ => Err(EngineError::InvalidData(format!(
                "unknown candidate status {code}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateRecord {
    pub occurrence_id: String,
    pub knowledge_id: KnowledgeId,
    pub revision_id: Option<RevisionId>,
    pub route: String,
    pub score_bits: u64,
    pub rank: u32,
    pub status: CandidateStatus,
    pub reason: Option<String>,
    pub parent_occurrence_id: Option<String>,
}

impl CandidateRecord {
    pub fn score(&self) -> f64 {
        f64::from_bits(self.score_bits)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateBatch {
    pub operation_id: OperationId,
    pub stage: String,
    pub index_revision: String,
    pub records: Vec<CandidateRecord>,
}

impl CandidateBatch {
    pub fn validate(&self) -> Result<()> {
        if self.stage.trim().is_empty() || self.index_revision.trim().is_empty() {
            return Err(EngineError::InvalidData(
                "candidate batch requires stage and index revision".into(),
            ));
        }
        let mut ids = HashSet::new();
        for record in &self.records {
            if !ids.insert(&record.occurrence_id) {
                return Err(EngineError::InvalidData(format!(
                    "duplicate candidate occurrence {}",
                    record.occurrence_id
                )));
            }
            if !record.score().is_finite() {
                return Err(EngineError::InvalidData(
                    "candidate score must be finite".into(),
                ));
            }
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        put_string(&mut out, self.operation_id.as_str());
        put_string(&mut out, &self.stage);
        put_string(&mut out, &self.index_revision);
        put_u64(&mut out, self.records.len() as u64);
        put_string_column(
            &mut out,
            self.records.iter().map(|r| r.occurrence_id.as_str()),
        );
        put_string_column(
            &mut out,
            self.records.iter().map(|r| r.knowledge_id.as_str()),
        );
        put_optional_string_column(
            &mut out,
            self.records
                .iter()
                .map(|r| r.revision_id.as_ref().map(|v| v.as_str())),
        );
        put_string_column(&mut out, self.records.iter().map(|r| r.route.as_str()));
        for record in &self.records {
            put_u64(&mut out, record.score_bits);
        }
        for record in &self.records {
            out.extend_from_slice(&record.rank.to_le_bytes());
        }
        out.extend(self.records.iter().map(|r| r.status.code()));
        put_optional_string_column(&mut out, self.records.iter().map(|r| r.reason.as_deref()));
        put_optional_string_column(
            &mut out,
            self.records
                .iter()
                .map(|r| r.parent_occurrence_id.as_deref()),
        );
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut reader = Reader::new(bytes);
        if reader.take(8)? != MAGIC {
            return Err(EngineError::InvalidData(
                "candidate batch magic mismatch".into(),
            ));
        }
        let operation_id =
            OperationId::from_value(reader.string()?).map_err(EngineError::InvalidData)?;
        let stage = reader.string()?;
        let index_revision = reader.string()?;
        let count = reader.count()?;
        let occurrence_ids = reader.string_column(count)?;
        let knowledge_ids = reader.string_column(count)?;
        let revision_ids = reader.optional_string_column(count)?;
        let routes = reader.string_column(count)?;
        let mut score_bits = Vec::with_capacity(count);
        for _ in 0..count {
            score_bits.push(reader.u64()?);
        }
        let mut ranks = Vec::with_capacity(count);
        for _ in 0..count {
            ranks.push(reader.u32()?);
        }
        let status_bytes = reader.take(count)?.to_vec();
        let reasons = reader.optional_string_column(count)?;
        let parents = reader.optional_string_column(count)?;
        if !reader.is_empty() {
            return Err(EngineError::InvalidData(
                "candidate batch has trailing bytes".into(),
            ));
        }

        let mut records = Vec::with_capacity(count);
        for index in 0..count {
            records.push(CandidateRecord {
                occurrence_id: occurrence_ids[index].clone(),
                knowledge_id: KnowledgeId::from_value(&knowledge_ids[index])
                    .map_err(EngineError::InvalidData)?,
                revision_id: revision_ids[index]
                    .as_ref()
                    .map(RevisionId::from_value)
                    .transpose()
                    .map_err(EngineError::InvalidData)?,
                route: routes[index].clone(),
                score_bits: score_bits[index],
                rank: ranks[index],
                status: CandidateStatus::from_code(status_bytes[index])?,
                reason: reasons[index].clone(),
                parent_occurrence_id: parents[index].clone(),
            });
        }
        let batch = Self {
            operation_id,
            stage,
            index_revision,
            records,
        };
        batch.validate()?;
        Ok(batch)
    }

    pub fn put(&self, artifacts: &crate::ArtifactStore) -> Result<ArtifactRef> {
        let bytes = self.encode()?;
        artifacts.put(&bytes, "application/vnd.gswiki.candidates")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateArtifactManifest {
    pub operation_id: OperationId,
    pub chunks: Vec<ArtifactRef>,
    pub total_records: u64,
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_string(out: &mut Vec<u8>, value: &str) {
    put_u64(out, value.len() as u64);
    out.extend_from_slice(value.as_bytes());
}

fn put_string_column<'a>(out: &mut Vec<u8>, values: impl Iterator<Item = &'a str>) {
    for value in values {
        put_string(out, value);
    }
}

fn put_optional_string_column<'a>(
    out: &mut Vec<u8>,
    values: impl Iterator<Item = Option<&'a str>>,
) {
    for value in values {
        match value {
            Some(value) => {
                out.push(1);
                put_string(out, value);
            }
            None => out.push(0),
        }
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        let end = self
            .offset
            .checked_add(count)
            .ok_or_else(|| EngineError::InvalidData("candidate batch length overflow".into()))?;
        let value = self
            .bytes
            .get(self.offset..end)
            .ok_or_else(|| EngineError::InvalidData("candidate batch is truncated".into()))?;
        self.offset = end;
        Ok(value)
    }

    fn u32(&mut self) -> Result<u32> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| EngineError::InvalidData("invalid u32 in candidate batch".into()))?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn u64(&mut self) -> Result<u64> {
        let bytes: [u8; 8] = self
            .take(8)?
            .try_into()
            .map_err(|_| EngineError::InvalidData("invalid u64 in candidate batch".into()))?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn count(&mut self) -> Result<usize> {
        let count = self.u64()?;
        let count = usize::try_from(count)
            .map_err(|_| EngineError::InvalidData("candidate count exceeds platform".into()))?;
        if count > 10_000_000 || count > self.bytes.len() {
            return Err(EngineError::InvalidData(
                "candidate count exceeds input".into(),
            ));
        }
        Ok(count)
    }

    fn string(&mut self) -> Result<String> {
        let length = self.u64()?;
        let length = usize::try_from(length)
            .map_err(|_| EngineError::InvalidData("string length exceeds platform".into()))?;
        if length > self.bytes.len() {
            return Err(EngineError::InvalidData(
                "string length exceeds input".into(),
            ));
        }
        let bytes = self.take(length)?;
        String::from_utf8(bytes.to_vec())
            .map_err(|_| EngineError::InvalidData("candidate string is not UTF-8".into()))
    }

    fn string_column(&mut self, count: usize) -> Result<Vec<String>> {
        let mut values = Vec::with_capacity(count);
        for _ in 0..count {
            values.push(self.string()?);
        }
        Ok(values)
    }

    fn optional_string_column(&mut self, count: usize) -> Result<Vec<Option<String>>> {
        let mut values = Vec::with_capacity(count);
        for _ in 0..count {
            match self.take(1)?[0] {
                0 => values.push(None),
                1 => values.push(Some(self.string()?)),
                marker => {
                    return Err(EngineError::InvalidData(format!(
                        "invalid optional string marker {marker}"
                    )))
                }
            }
        }
        Ok(values)
    }

    fn is_empty(&self) -> bool {
        self.offset == self.bytes.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch() -> CandidateBatch {
        CandidateBatch {
            operation_id: OperationId::new(),
            stage: "vector".into(),
            index_revision: "vec-v1".into(),
            records: vec![CandidateRecord {
                occurrence_id: "vector-0".into(),
                knowledge_id: KnowledgeId::new(),
                revision_id: Some(RevisionId::new()),
                route: "vector".into(),
                score_bits: 0.75_f64.to_bits(),
                rank: 0,
                status: CandidateStatus::Emitted,
                reason: None,
                parent_occurrence_id: None,
            }],
        }
    }

    #[test]
    fn candidate_column_batch_round_trips() {
        let batch = batch();
        let decoded = CandidateBatch::decode(&batch.encode().unwrap()).unwrap();
        assert_eq!(batch, decoded);
        assert_eq!(decoded.records[0].score(), 0.75);
    }

    #[test]
    fn candidate_batch_rejects_truncation() {
        let batch = batch();
        let mut bytes = batch.encode().unwrap();
        bytes.pop();
        assert!(CandidateBatch::decode(&bytes).is_err());
    }
}
