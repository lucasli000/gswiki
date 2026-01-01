use crate::{GaussianSplat, SceneError, SceneRole};
use gswiki_domain::{SceneObjectId, SplatId};
use std::collections::HashSet;

const MAGIC: &[u8; 8] = b"GSWSPLT1";

pub fn encode_splats(splats: &[GaussianSplat]) -> Result<Vec<u8>, SceneError> {
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    put_u64(&mut out, splats.len() as u64);
    put_string_column(&mut out, splats.iter().map(|s| s.splat_id.as_str()));
    put_string_column(&mut out, splats.iter().map(|s| s.owner.as_str()));
    for role in splats {
        out.push(role_code(role.role));
    }
    for axis in 0..3 {
        for splat in splats {
            out.extend_from_slice(&splat.center_milli[axis].to_le_bytes());
        }
    }
    for axis in 0..3 {
        for splat in splats {
            out.extend_from_slice(&splat.radii_milli[axis].to_le_bytes());
        }
    }
    for splat in splats {
        out.extend_from_slice(&splat.rgba);
    }
    Ok(out)
}

pub fn decode_splats(bytes: &[u8]) -> Result<Vec<GaussianSplat>, SceneError> {
    let mut reader = Reader::new(bytes);
    if reader.take(8)? != MAGIC {
        return Err(SceneError::InvalidData("splat asset magic mismatch".into()));
    }
    let count = reader.count()?;
    let ids = reader.string_column(count)?;
    let owners = reader.string_column(count)?;
    let roles = reader.take(count)?.to_vec();
    let mut centers = vec![[0_i32; 3]; count];
    for axis in 0..3 {
        for center in centers.iter_mut().take(count) {
            center[axis] = reader.i32()?;
        }
    }
    let mut radii = vec![[0_u32; 3]; count];
    for axis in 0..3 {
        for radius in radii.iter_mut().take(count) {
            radius[axis] = reader.u32()?;
        }
    }
    let colors = reader.take(
        count
            .checked_mul(4)
            .ok_or_else(|| SceneError::InvalidData("color column overflow".into()))?,
    )?;
    if !reader.is_empty() {
        return Err(SceneError::InvalidData(
            "splat asset has trailing bytes".into(),
        ));
    }

    let mut unique = HashSet::new();
    let mut splats = Vec::with_capacity(count);
    for index in 0..count {
        let splat = GaussianSplat {
            splat_id: SplatId::from_value(&ids[index]).map_err(SceneError::InvalidData)?,
            owner: SceneObjectId::from_value(&owners[index]).map_err(SceneError::InvalidData)?,
            role: role_from_code(roles[index])?,
            center_milli: centers[index],
            radii_milli: radii[index],
            rgba: colors[index * 4..index * 4 + 4]
                .try_into()
                .map_err(|_| SceneError::InvalidData("invalid RGBA column".into()))?,
        };
        splat.validate()?;
        if !unique.insert(splat.splat_id.clone()) {
            return Err(SceneError::InvalidData(
                "duplicate splat id in asset".into(),
            ));
        }
        splats.push(splat);
    }
    Ok(splats)
}

fn role_code(role: SceneRole) -> u8 {
    match role {
        SceneRole::Main => 1,
        SceneRole::Relation => 2,
        SceneRole::Aggregate => 3,
        SceneRole::Historical => 4,
        SceneRole::EvidenceSummary => 5,
    }
}

fn role_from_code(code: u8) -> Result<SceneRole, SceneError> {
    match code {
        1 => Ok(SceneRole::Main),
        2 => Ok(SceneRole::Relation),
        3 => Ok(SceneRole::Aggregate),
        4 => Ok(SceneRole::Historical),
        5 => Ok(SceneRole::EvidenceSummary),
        _ => Err(SceneError::InvalidData(format!(
            "unknown scene role {code}"
        ))),
    }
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

struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8], SceneError> {
        let end = self
            .offset
            .checked_add(count)
            .ok_or_else(|| SceneError::InvalidData("splat asset length overflow".into()))?;
        let value = self
            .bytes
            .get(self.offset..end)
            .ok_or_else(|| SceneError::InvalidData("splat asset is truncated".into()))?;
        self.offset = end;
        Ok(value)
    }

    fn count(&mut self) -> Result<usize, SceneError> {
        let count = self.u64()?;
        let count = usize::try_from(count)
            .map_err(|_| SceneError::InvalidData("splat count exceeds platform".into()))?;
        if count > 10_000_000 || count > self.bytes.len() {
            return Err(SceneError::InvalidData("splat count exceeds input".into()));
        }
        Ok(count)
    }

    fn u64(&mut self) -> Result<u64, SceneError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().map_err(
            |_| SceneError::InvalidData("invalid u64".into()),
        )?))
    }

    fn u32(&mut self) -> Result<u32, SceneError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().map_err(
            |_| SceneError::InvalidData("invalid u32".into()),
        )?))
    }

    fn i32(&mut self) -> Result<i32, SceneError> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().map_err(
            |_| SceneError::InvalidData("invalid i32".into()),
        )?))
    }

    fn string(&mut self) -> Result<String, SceneError> {
        let length = usize::try_from(self.u64()?)
            .map_err(|_| SceneError::InvalidData("string length exceeds platform".into()))?;
        if length > self.bytes.len() {
            return Err(SceneError::InvalidData(
                "string length exceeds input".into(),
            ));
        }
        String::from_utf8(self.take(length)?.to_vec())
            .map_err(|_| SceneError::InvalidData("splat id is not UTF-8".into()))
    }

    fn string_column(&mut self, count: usize) -> Result<Vec<String>, SceneError> {
        let mut values = Vec::with_capacity(count);
        for _ in 0..count {
            values.push(self.string()?);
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

    #[test]
    fn splat_column_asset_round_trips() {
        let splat = GaussianSplat {
            splat_id: SplatId::from_value("spl_core").unwrap(),
            owner: SceneObjectId::from_value("sco_node").unwrap(),
            role: SceneRole::Main,
            center_milli: [100, -200, 300],
            radii_milli: [1000, 2000, 3000],
            rgba: [1, 2, 3, 4],
        };
        let decoded = decode_splats(&encode_splats(std::slice::from_ref(&splat)).unwrap()).unwrap();
        assert_eq!(decoded, vec![splat]);
    }
}
