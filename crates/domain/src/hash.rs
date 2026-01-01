use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ContentHash(String);

impl ContentHash {
    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self(format!("sha256:{}", hex::encode(Sha256::digest(bytes))))
    }

    pub fn from_value(value: impl Into<String>) -> Result<Self, String> {
        let value = value.into();
        if value.len() != 71 || !value.starts_with("sha256:") {
            return Err("content hash must be sha256:<64 lowercase hex>".into());
        }
        if !value[7..]
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            return Err("content hash contains non-lowercase hex".into());
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn hex_suffix(&self) -> &str {
        &self.0[7..]
    }
}

impl fmt::Display for ContentHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::ContentHash;

    #[test]
    fn hashes_are_content_addressed() {
        let hash = ContentHash::from_bytes(b"gswiki");
        assert_eq!(hash.as_str().len(), 71);
        assert!(ContentHash::from_value(hash.as_str()).is_ok());
        assert!(ContentHash::from_value("sha256:ABC").is_err());
    }
}
