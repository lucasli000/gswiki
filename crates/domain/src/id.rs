use serde::{de::Error as _, Deserialize, Deserializer, Serialize, Serializer};
use std::{fmt, str::FromStr};

macro_rules! define_id {
    ($name:ident, $prefix:literal) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(String);

        impl $name {
            pub fn new() -> Self {
                Self(format!("{}_{}", $prefix, uuid::Uuid::new_v4().simple()))
            }

            pub fn from_value(value: impl Into<String>) -> Result<Self, String> {
                let value = value.into();
                let prefix = concat!($prefix, "_");
                if value.len() <= prefix.len() || !value.starts_with(prefix) {
                    return Err(format!("invalid {}: {value}", stringify!($name)));
                }
                if !value[prefix.len()..]
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                {
                    return Err(format!("invalid {} suffix", stringify!($name)));
                }
                Ok(Self(value))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl FromStr for $name {
            type Err = String;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::from_value(s)
            }
        }

        impl Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                serializer.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                let value = String::deserialize(deserializer)?;
                Self::from_value(value).map_err(D::Error::custom)
            }
        }
    };
}

define_id!(KnowledgeId, "kno");
define_id!(RevisionId, "rev");
define_id!(SourceId, "src");
define_id!(SourceRevisionId, "srev");
define_id!(EvidenceId, "evi");
define_id!(OperationId, "op");
define_id!(DecisionId, "dec");
define_id!(AttemptId, "att");
define_id!(CorrelationId, "cor");
define_id!(TraceId, "trc");
define_id!(SnapshotId, "snp");
define_id!(SceneObjectId, "sco");
define_id!(SplatId, "spl");
define_id!(ArtifactId, "art");
define_id!(ViewSpecId, "view");
define_id!(AuditId, "aud");
define_id!(ChangeSetId, "chg");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_validate_their_namespace() {
        let id = KnowledgeId::new();
        let decoded: KnowledgeId =
            serde_json::from_str(&serde_json::to_string(&id).unwrap()).unwrap();
        assert_eq!(id, decoded);
        assert!(KnowledgeId::from_value("wrong_123").is_err());
        assert!(KnowledgeId::from_value("kno_").is_err());
    }
}
