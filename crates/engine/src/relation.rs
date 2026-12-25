//! Relation dimensions and constrained relation chains.
//!
//! The graph stored relations as `(predicate_id, subject, object)` and nothing
//! else. Measured on the live corpus, that loses almost everything a reader (or
//! a model) actually understands about a relation:
//!
//! - 64 distinct predicates with no normalisation — `contains` and `CONTAINS`
//!   are separate values, and `SOMETIMES_REQUIRES` carries a strength the
//!   string cannot express
//! - 91.2% of edges are layout (`CO_OCCURS`, `CONTAINS`) yet they were stored
//!   beside `CONTRADICTS` with no way to tell them apart when traversing
//! - no notion of whether an edge may be chained, so a chain query either
//!   refused everything or trusted everything
//!
//! This module restores the missing dimensions:
//!
//! | dimension    | values                                        | decides             |
//! |--------------|-----------------------------------------------|---------------------|
//! | family       | structural / causal / dependency / semantic / evidential / temporal / attribution / support / conflict / layout | reasoning rule |
//! | polarity     | positive / negative / neutral                 | whether a chain may continue |
//! | symmetry     | symmetric / asymmetric                        | whether the edge reverses |
//! | transitivity | transitive / intransitive                     | whether a chain may extend |
//! | strength     | strong / moderate / weak                      | confidence decay |
//! | level        | concept / design / implementation / instance   | cross-level mapping |
//! | modality     | asserted / assumed / questioned / negated      | trust before use    |
//!
//! Dimensions are *derived*, never authored: a proposal supplies a predicate, and
//! the taxonomy decides what that predicate means. That keeps the Canonical
//! graph free of model-authored schema.

use crate::{EngineError, Result, Store};
use rusqlite::params;
use serde::{Deserialize, Serialize};

/// Broad semantic category of a predicate. The family is what reasoning rules
/// are keyed on: chains follow families, not individual predicate strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationFamily {
    /// Whole/part, implementation, specialisation.
    Structural,
    /// A produces, drives or invalidates B.
    Causal,
    /// A cannot work without B.
    Dependency,
    /// A resembles, competes with or substitutes for B.
    Semantic,
    /// A cites, presupposes or evidences B.
    Evidential,
    /// A comes before or replaces B.
    Temporal,
    /// A is stored in, assigned to or applied to B.
    Attribution,
    /// A strengthens, enables or contributes to B.
    Support,
    /// A contradicts or is wrong about B.
    Conflict,
    /// A merely appears near B in the source. Never a knowledge relation.
    Layout,
}

impl RelationFamily {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Structural => "structural",
            Self::Causal => "causal",
            Self::Dependency => "dependency",
            Self::Semantic => "semantic",
            Self::Evidential => "evidential",
            Self::Temporal => "temporal",
            Self::Attribution => "attribution",
            Self::Support => "support",
            Self::Conflict => "conflict",
            Self::Layout => "layout",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "structural" => Self::Structural,
            "causal" => Self::Causal,
            "dependency" => Self::Dependency,
            "semantic" => Self::Semantic,
            "evidential" => Self::Evidential,
            "temporal" => Self::Temporal,
            "attribution" => Self::Attribution,
            "support" => Self::Support,
            "conflict" => Self::Conflict,
            "layout" => Self::Layout,
            _ => return None,
        })
    }

    /// Layout edges are kept for provenance but must never be presented as
    /// knowledge, and must never expand a chain.
    pub fn is_knowledge(self) -> bool {
        self != Self::Layout
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::Structural => "结构关系：整体/部分、实现、特化",
            Self::Causal => "因果关系：驱动、产生、使能",
            Self::Dependency => "依赖关系：缺少对方无法工作",
            Self::Semantic => "语义关系：相似、替代、竞争",
            Self::Evidential => "证据关系：引用、预设、佐证",
            Self::Temporal => "时序关系：先后、替代",
            Self::Attribution => "归属关系：存放、指派、适用",
            Self::Support => "支撑关系：增强、促成",
            Self::Conflict => "冲突关系：矛盾、错误",
            Self::Layout => "版面关系：仅同文档出现，不构成知识",
        }
    }
}

/// Whether the relation asserts something affirmative, negative or is neutral.
/// A chain may not silently pass through a polarity flip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Polarity {
    Positive,
    Negative,
    Neutral,
}

impl Polarity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Positive => "positive",
            Self::Negative => "negative",
            Self::Neutral => "neutral",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Symmetry {
    Symmetric,
    Asymmetric,
}

impl Symmetry {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Symmetric => "symmetric",
            Self::Asymmetric => "asymmetric",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transitivity {
    Transitive,
    Intransitive,
}

impl Transitivity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Transitive => "transitive",
            Self::Intransitive => "intransitive",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Strength {
    Weak,
    Moderate,
    Strong,
}

impl Strength {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Weak => "weak",
            Self::Moderate => "moderate",
            Self::Strong => "strong",
        }
    }

    /// Multiplier applied per hop when a chain passes through this edge.
    pub fn decay(self) -> f64 {
        match self {
            Self::Strong => 0.9,
            Self::Moderate => 0.75,
            Self::Weak => 0.55,
        }
    }
}

/// Abstraction level of the assertion. A concept-to-implementation edge is a
/// mapping, not a duplicate, so it should not be merged by dedup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Concept,
    Design,
    Implementation,
    Instance,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Concept => "concept",
            Self::Design => "design",
            Self::Implementation => "implementation",
            Self::Instance => "instance",
        }
    }
}

/// Epistemic status. `SOMETIMES_REQUIRES` and `REQUIRES` differ in modality as
/// much as in strength, and a knowledge base must not flatten that.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    Asserted,
    Assumed,
    Questioned,
    Negated,
}

impl Modality {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Asserted => "asserted",
            Self::Assumed => "assumed",
            Self::Questioned => "questioned",
            Self::Negated => "negated",
        }
    }
}

/// One typed facet of a relation.
///
/// A relation usually has more than one. `CONTAINS` is both document layout and
/// part-of structure; `IMPLEMENTS` is both structure and a dependency on an
/// interface; `CITES` is both evidence and document structure. Collapsing that
/// into one label is what made the previous taxonomy lossy.
///
/// `subfamily` keeps the specific meaning of the predicate, which the family
/// alone erases: `CITES`, `PRESUPPOSES` and `EVIDENCES` are all evidential but
/// mean very different things.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RelationType {
    pub family: RelationFamily,
    pub subfamily: &'static str,
    pub confidence: RelationTypeConfidence,
}

/// How strongly the type applies. An inferred secondary facet is real but must
/// not be treated like a declared primary one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationTypeConfidence {
    /// The predicate states this type directly.
    Primary,
    /// The predicate implies this type as a consequence.
    Implied,
}

impl RelationTypeConfidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Implied => "implied",
        }
    }
}

impl RelationType {
    const fn primary(family: RelationFamily, subfamily: &'static str) -> Self {
        Self {
            family,
            subfamily,
            confidence: RelationTypeConfidence::Primary,
        }
    }

    const fn implied(family: RelationFamily, subfamily: &'static str) -> Self {
        Self {
            family,
            subfamily,
            confidence: RelationTypeConfidence::Implied,
        }
    }
}

/// The complete derived description of one predicate.
///
/// Dimensions are separated into three kinds that must not be conflated:
///
/// - **type** — multi-label and hierarchical (`types`)
/// - **property** — single-valued behaviour (`polarity`, `symmetry`, ...)
/// - **context** — situational, filled in later (`domain`, `level`, validity)
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PredicateSpec {
    /// All type facets this predicate carries, strongest first.
    pub types: Vec<RelationType>,
    pub polarity: Polarity,
    pub symmetry: Symmetry,
    pub transitivity: Transitivity,
    pub strength: Strength,
    pub level: Level,
    pub modality: Modality,
}

impl PredicateSpec {
    /// Primary family — the one used for indexing and coarse grouping.
    pub fn primary_family(&self) -> RelationFamily {
        self.types
            .first()
            .map(|value| value.family)
            .unwrap_or(RelationFamily::Semantic)
    }

    pub fn families(&self) -> Vec<RelationFamily> {
        let mut families: Vec<RelationFamily> = Vec::new();
        for value in &self.types {
            if !families.contains(&value.family) {
                families.push(value.family);
            }
        }
        families
    }

    pub fn has_family(&self, family: RelationFamily) -> bool {
        self.types.iter().any(|value| value.family == family)
    }

    /// Whether a chain may pass through this edge at all.
    ///
    /// A relation that carries any knowledge facet is chainable even when a
    /// layout facet is also present, which is why `CONTAINS` no longer blocks a
    /// traversal outright.
    pub fn chainable(&self) -> bool {
        self.types.iter().any(|value| value.family.is_knowledge())
            && self.modality == Modality::Asserted
    }

    /// Knowledge facets only, in order, serialised for storage.
    pub fn knowledge_types(&self) -> Vec<&RelationType> {
        self.types
            .iter()
            .filter(|value| value.family.is_knowledge())
            .collect()
    }
}

fn spec(types: Vec<RelationType>) -> PredicateSpec {
    let mut spec = PredicateSpec {
        types,
        polarity: Polarity::Positive,
        symmetry: Symmetry::Asymmetric,
        transitivity: Transitivity::Intransitive,
        strength: Strength::Moderate,
        level: Level::Concept,
        modality: Modality::Asserted,
    };
    let families = spec.families();
    if families.contains(&RelationFamily::Semantic) {
        spec.symmetry = Symmetry::Symmetric;
        spec.polarity = Polarity::Neutral;
    }
    if families.contains(&RelationFamily::Conflict) {
        spec.polarity = Polarity::Negative;
    }
    if families.contains(&RelationFamily::Layout) && families.len() == 1 {
        spec.strength = Strength::Weak;
        spec.level = Level::Instance;
    }
    if families.contains(&RelationFamily::Structural) || families.contains(&RelationFamily::Causal)
    {
        spec.transitivity = Transitivity::Transitive;
    }
    spec
}

/// Built-in multi-label taxonomy for the predicates that occur in the corpus.
///
/// Every predicate present in `legacy_relations` is covered; the list was read
/// from the data, not invented.
pub fn classify(raw: &str) -> PredicateSpec {
    use RelationFamily as F;
    let predicate = raw.trim().to_ascii_uppercase();
    let mut spec = match predicate.as_str() {
        // ---- layout -------------------------------------------------------
        "CO_OCCURS" => spec(vec![RelationType::primary(F::Layout, "co-occurrence")]),
        // Entity-link MENTIONS is a knowledge edge: the claim names this concept.
        "MENTIONS" => spec(vec![RelationType::primary(F::Semantic, "entity-mention")]),
        // Provenance: which document a claim came from. That is knowledge about
        // the claim, not layout adjacency, so it carries an evidential facet and
        // stays a semantic relation in the signal layer.
        "DOCUMENTED_IN" => spec(vec![
            RelationType::primary(F::Evidential, "documentation"),
            RelationType::implied(F::Layout, "document-membership"),
        ]),
        // Containment is genuine structure, but in this corpus it comes from
        // document nesting, so both facets are present.
        "CONTAINS" | "CONTAINED_BY" => spec(vec![
            RelationType::primary(F::Layout, "document-nesting"),
            RelationType::implied(F::Structural, "part-of"),
        ]),

        // ---- structural ---------------------------------------------------
        "PART_OF" | "BELONGS_TO" | "SUBSET_OF" => {
            spec(vec![RelationType::primary(F::Structural, "part-of")])
        }
        "IMPLEMENTS" | "IMPLEMENTED_BY" => spec(vec![
            RelationType::primary(F::Structural, "implementation"),
            RelationType::implied(F::Dependency, "interface-contract"),
        ]),
        "EXTENDS" => spec(vec![
            RelationType::primary(F::Structural, "specialisation"),
            RelationType::implied(F::Temporal, "derived-from"),
        ]),
        "SPECIALIZES" | "SUBSUMES" | "GENERALIZES" => {
            spec(vec![RelationType::primary(F::Structural, "specialisation")])
        }
        "HAS_CRATES_IN" | "CONNECTS_TO" => {
            spec(vec![RelationType::primary(F::Structural, "composition")])
        }

        // ---- causal -------------------------------------------------------
        "CAUSES" | "GENERATES" | "PRODUCES" => {
            spec(vec![RelationType::primary(F::Causal, "direct-cause")])
        }
        "DRIVES" | "FEEDS_INTO" | "TRANSFORMS_INTO" => {
            spec(vec![RelationType::primary(F::Causal, "mechanism")])
        }
        "INVALIDATES" | "BLOCKS" => spec(vec![
            RelationType::primary(F::Conflict, "invalidation"),
            RelationType::implied(F::Causal, "blocking-cause"),
        ]),
        "CONSTRAINS" | "FILTERS" => spec(vec![RelationType::primary(F::Causal, "constraint")]),
        "COMPUTES_VIA" => spec(vec![
            RelationType::primary(F::Dependency, "mechanism"),
            RelationType::implied(F::Causal, "mechanism"),
        ]),

        // ---- dependency ---------------------------------------------------
        "DEPENDS_ON" | "REQUIRES" | "REQUIRED_BY" => spec(vec![
            RelationType::primary(F::Dependency, "hard-requirement"),
            RelationType::implied(F::Causal, "precondition"),
        ]),
        "SOMETIMES_REQUIRES" => {
            let mut spec = spec(vec![RelationType::primary(
                F::Dependency,
                "soft-requirement",
            )]);
            spec.strength = Strength::Weak;
            spec.modality = Modality::Assumed;
            spec
        }
        "USES" | "APPLIES_TO" => spec(vec![RelationType::primary(F::Dependency, "usage")]),
        "BYPASSES" => spec(vec![
            RelationType::primary(F::Dependency, "bypass"),
            RelationType::implied(F::Conflict, "circumvention"),
        ]),
        "EVALUATED_BY" | "DETECTED_BY" => {
            spec(vec![RelationType::primary(F::Dependency, "evaluation")])
        }
        "ASSIGNED_TO" => spec(vec![RelationType::primary(F::Attribution, "assignment")]),
        "STORED_IN" | "INSTALLS" => spec(vec![RelationType::primary(F::Attribution, "storage")]),

        // ---- semantic -----------------------------------------------------
        "ANALOGOUS_TO" | "ISOMORPHIC_TO" | "SHARED_INFRASTRUCTURE" => {
            spec(vec![RelationType::primary(F::Semantic, "similarity")])
        }
        "SHARES_THEORY_WITH" => spec(vec![RelationType::primary(F::Semantic, "shared-theory")]),
        "ALTERNATIVE_TO" => spec(vec![RelationType::primary(F::Semantic, "alternative")]),
        "COMPETES_WITH" => spec(vec![RelationType::primary(F::Semantic, "competition")]),
        "COEXISTS_WITH" | "COMPARED_WITH" | "COMPLEMENTS" | "RELATED_TO" | "RELATES_TO"
        | "ASSOCIATED_WITH" => spec(vec![RelationType::primary(F::Semantic, "association")]),
        "DETAILS" => spec(vec![
            RelationType::primary(F::Structural, "elaboration"),
            RelationType::implied(F::Evidential, "supporting-detail"),
        ]),

        // ---- evidential ---------------------------------------------------
        "CITES" | "CROSS_REFERENCES" => spec(vec![
            RelationType::primary(F::Evidential, "citation"),
            RelationType::implied(F::Structural, "reference"),
        ]),
        "PRESUPPOSES" => spec(vec![
            RelationType::primary(F::Evidential, "presupposition"),
            RelationType::implied(F::Dependency, "background-requirement"),
        ]),
        "REFERS_TO" => spec(vec![RelationType::primary(F::Evidential, "reference")]),
        "EVIDENCES" | "VERIFIED_BY" => spec(vec![RelationType::primary(F::Evidential, "proof")]),
        "REVEALS" => spec(vec![
            RelationType::primary(F::Evidential, "disclosure"),
            RelationType::implied(F::Causal, "indication"),
        ]),

        // ---- temporal -----------------------------------------------------
        "ORIGINATED_FROM" | "DERIVED_FROM" | "DERIVES" => {
            spec(vec![RelationType::primary(F::Temporal, "derivation")])
        }
        "REPLACES" | "REPLACED_BY" => spec(vec![RelationType::primary(F::Temporal, "replacement")]),

        // ---- support / conflict -------------------------------------------
        "SUPPORTS" | "STRENGTHENS" | "CONTRIBUTES_TO" => {
            spec(vec![RelationType::primary(F::Support, "reinforcement")])
        }
        "ENABLES" => spec(vec![
            RelationType::primary(F::Support, "enablement"),
            RelationType::implied(F::Causal, "precondition"),
        ]),
        "INFORMS" | "GUIDES" => spec(vec![RelationType::primary(F::Support, "guidance")]),
        "CONTRADICTS" => spec(vec![RelationType::primary(F::Conflict, "contradiction")]),
        "HAS_ERRORS_IN" => spec(vec![RelationType::primary(F::Conflict, "defect")]),
        "VIOLATES" => spec(vec![RelationType::primary(F::Conflict, "violation")]),

        _ => return fallback_spec(&predicate),
    };
    if matches!(spec.primary_family(), F::Semantic) {
        spec.polarity = Polarity::Neutral;
        spec.symmetry = Symmetry::Symmetric;
    }
    spec
}

/// Unknown predicates are classified from their name and marked implied, so an
/// unrecognised edge never outranks a declared one.
fn fallback_spec(predicate: &str) -> PredicateSpec {
    use RelationFamily as F;
    let (family, subfamily) = if predicate.contains("CONTRADICT") || predicate.contains("VIOLAT") {
        (F::Conflict, "contradiction")
    } else if predicate.contains("CITE") || predicate.contains("EVIDENC") {
        (F::Evidential, "citation")
    } else if predicate.contains("CAUS") || predicate.contains("GENERAT") {
        (F::Causal, "direct-cause")
    } else if predicate.contains("DEPEND") || predicate.contains("REQUIR") {
        (F::Dependency, "hard-requirement")
    } else if predicate.contains("PART") || predicate.contains("BELONG") {
        (F::Structural, "part-of")
    } else if predicate.contains("REPLAC") || predicate.contains("DERIV") {
        (F::Temporal, "derivation")
    } else if predicate.contains("ENABL") || predicate.contains("SUPPORT") {
        (F::Support, "enablement")
    } else {
        (F::Semantic, "association")
    };
    let mut spec = spec(vec![RelationType::implied(family, subfamily)]);
    if predicate.starts_with("SOMETIMES") || predicate.contains("POSSIBLY") {
        spec.strength = Strength::Weak;
        spec.modality = Modality::Assumed;
    }
    spec
}

/// Every distinct (family, subfamily) pair present in the corpus, with counts.
pub fn type_diversity(store: &Store) -> Result<Vec<serde_json::Value>> {
    let mut counts: std::collections::BTreeMap<(String, String), i64> = Default::default();
    let mut statement = store
        .connection()
        .prepare("SELECT predicate, COUNT(*) FROM canonical_relation_dim GROUP BY 1")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (predicate, count) = row?;
        for value in classify(&predicate).types {
            *counts
                .entry((value.family.as_str().to_owned(), value.subfamily.to_owned()))
                .or_insert(0) += count;
        }
    }
    Ok(counts
        .into_iter()
        .map(|((family, subfamily), count)| {
            serde_json::json!({
                "family": family,
                "subfamily": subfamily,
                "count": count
            })
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Materialised dimensions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelationDimension {
    pub relation_id: String,
    pub predicate: String,
    /// Primary family, for indexing and coarse grouping.
    pub family: String,
    /// Every type facet with its subfamily and confidence.
    pub types: Vec<serde_json::Value>,
    pub type_count: u32,
    pub polarity: String,
    pub symmetry: String,
    pub transitivity: String,
    pub strength: String,
    pub level: String,
    pub modality: String,
    pub subject_id: Option<String>,
    pub object_id: Option<String>,
    pub subject_domain: Option<String>,
    pub object_domain: Option<String>,
    pub cross_domain: bool,
    pub chainable: bool,
}

/// Recompute dimensions for every relation assertion.
///
/// Derivations are cheap and idempotent, so this is safe to re-run after the
/// taxonomy changes.
pub fn rebuild_dimensions(store: &Store) -> Result<u64> {
    let relation_rows = load_relations(store)?;
    let domains = crate::domain::domain_index(store)?;
    let now = chrono::Utc::now().to_rfc3339();

    let transaction = store.connection().unchecked_transaction()?;
    const EFFECTIVE_PROJECTION: &str = "SELECT json_array(
            relation_id,predicate,family,types_json,type_count,polarity,symmetry,transitivity,
            strength,level,modality,subject_id,object_id,subject_domain,object_domain,
            cross_domain,chainable
         ) FROM canonical_relation_dim ORDER BY relation_id";
    let before = crate::retrieval::projection_fingerprint(&transaction, EFFECTIVE_PROJECTION)?;
    transaction.execute("DELETE FROM canonical_relation_dim", [])?;
    {
        let mut statement = transaction.prepare(
            "INSERT INTO canonical_relation_dim(
                relation_id, predicate, family, types_json, type_count,
                polarity, symmetry, transitivity,
                strength, level, modality, subject_id, object_id,
                subject_domain, object_domain, cross_domain, chainable, computed_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
        )?;
        for relation in &relation_rows {
            let spec = classify(&relation.predicate);
            let subject_domain = domains.get(&relation.subject_id).cloned();
            let object_domain = domains.get(&relation.object_id).cloned();
            let cross_domain = match (&subject_domain, &object_domain) {
                (Some(left), Some(right)) => left != right,
                _ => false,
            };
            let types_json = serde_json::to_string(
                &spec
                    .types
                    .iter()
                    .map(|value| {
                        serde_json::json!({
                            "family": value.family.as_str(),
                            "subfamily": value.subfamily,
                            "confidence": value.confidence.as_str()
                        })
                    })
                    .collect::<Vec<_>>(),
            )
            .unwrap_or_else(|_| "[]".into());
            statement.execute(params![
                relation.relation_id,
                relation.predicate,
                spec.primary_family().as_str(),
                types_json,
                spec.types.len() as i64,
                spec.polarity.as_str(),
                spec.symmetry.as_str(),
                spec.transitivity.as_str(),
                spec.strength.as_str(),
                spec.level.as_str(),
                spec.modality.as_str(),
                relation.subject_id,
                relation.object_id,
                subject_domain,
                object_domain,
                i64::from(cross_domain),
                i64::from(spec.chainable()),
                now
            ])?;
        }
    }
    let after = crate::retrieval::projection_fingerprint(&transaction, EFFECTIVE_PROJECTION)?;
    if before == after {
        transaction.rollback()?;
    } else {
        crate::retrieval::advance_retrieval_generation(&transaction)?;
        transaction.commit()?;
    }
    crate::outbox::record_projection(store, "relation_dim")?;
    Ok(relation_rows.len() as u64)
}

#[derive(Debug, Clone)]
struct RelationRow {
    relation_id: String,
    predicate: String,
    subject_id: String,
    object_id: String,
}

/// Read relation assertions through the participant index.
fn load_relations(store: &Store) -> Result<Vec<RelationRow>> {
    let mut statement = store.connection().prepare(
        "SELECT ko.knowledge_id,
                json_extract(kr.payload_json,'$.value.relation.predicate_id')
         FROM knowledge_object ko
         JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
         WHERE ko.state='active'
           AND ko.kind='assertion'
           AND json_extract(kr.payload_json,'$.value.form')='relation'",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    let mut relations = Vec::new();
    for row in rows {
        let (relation_id, predicate) = row?;
        let Some(predicate) = predicate else {
            continue;
        };
        let mut participants = store.connection().prepare(
            "SELECT role_id, target_id FROM relation_participant
             WHERE revision_id = (SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1)",
        )?;
        let mut subject = None;
        let mut object = None;
        let participant_rows = participants.query_map([&relation_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?;
        for participant in participant_rows {
            let (role, target) = participant?;
            match role.as_str() {
                "subject" => subject = target,
                // DOCUMENTED_IN records its object under the `document` role.
                "object" | "document" => object = target,
                _ => {}
            }
        }
        if let (Some(subject_id), Some(object_id)) = (subject, object) {
            relations.push(RelationRow {
                relation_id,
                predicate,
                subject_id,
                object_id,
            });
        }
    }
    Ok(relations)
}

/// Dimensions for one relation.
pub fn dimensions_for(store: &Store, relation_id: &str) -> Result<Option<RelationDimension>> {
    let mut statement = store.connection().prepare(
        "SELECT relation_id, predicate, family, polarity, symmetry, transitivity,
                strength, level, modality, subject_id, object_id,
                subject_domain, object_domain, cross_domain, chainable,
                types_json, type_count
         FROM canonical_relation_dim WHERE relation_id=?1",
    )?;
    let mut rows = statement.query_map([relation_id], |row| {
        Ok(RelationDimension {
            relation_id: row.get(0)?,
            predicate: row.get(1)?,
            family: row.get(2)?,
            polarity: row.get(3)?,
            symmetry: row.get(4)?,
            transitivity: row.get(5)?,
            strength: row.get(6)?,
            level: row.get(7)?,
            modality: row.get(8)?,
            subject_id: row.get(9)?,
            object_id: row.get(10)?,
            subject_domain: row.get(11)?,
            object_domain: row.get(12)?,
            cross_domain: row.get::<_, i64>(13)? != 0,
            chainable: row.get::<_, i64>(14)? != 0,
            types: serde_json::from_str(&row.get::<_, String>(15)?).unwrap_or_default(),
            type_count: row.get::<_, i64>(16)? as u32,
        })
    })?;
    Ok(rows.next().transpose()?)
}

// ---------------------------------------------------------------------------
// Chains
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChainStep {
    pub relation_id: String,
    pub predicate: String,
    pub family: String,
    /// `family/subfamily` pairs, primary first.
    pub types: Vec<String>,
    pub from: String,
    pub to: String,
    pub to_kind: String,
    pub to_title: String,
    pub strength: String,
    pub cross_domain: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChainPath {
    pub steps: Vec<ChainStep>,
    pub confidence: f64,
    /// True when any hop connects two different domains. Cross-domain paths are
    /// where non-obvious knowledge sits, so they are surfaced separately.
    pub cross_domain: bool,
    pub families: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChainResult {
    pub start_id: String,
    pub start_title: String,
    pub max_depth: u32,
    pub paths: Vec<ChainPath>,
    /// Relations examined and rejected because they are layout or non-asserted.
    pub filtered: u64,
}

/// Constrained breadth-first chain search.
///
/// A hop is allowed only when the edge
/// - belongs to a knowledge family (layout edges are excluded),
/// - is asserted rather than assumed/questioned/negated,
/// - has transitive or intransitive marking respected by depth (one hop is
///   always allowed; extension beyond the first hop requires transitivity),
/// - fits the requested family list, if any.
///
/// Confidence multiplies each hop's strength decay, so a three-hop weak chain
/// ranks far below a single strong edge instead of tying with it.
pub fn chain(
    store: &Store,
    start_id: &str,
    max_depth: u32,
    families: Option<&[RelationFamily]>,
    min_confidence: f64,
    limit: usize,
) -> Result<ChainResult> {
    let depth = max_depth.clamp(1, 4);
    let start_title = object_title(store, start_id)?.unwrap_or_else(|| start_id.to_owned());

    let mut paths: Vec<ChainPath> = Vec::new();
    let mut filtered = 0_u64;
    let mut frontier: Vec<(String, Vec<ChainStep>, f64)> =
        vec![(start_id.to_owned(), Vec::new(), 1.0)];

    for hop in 0..depth {
        let mut next_frontier = Vec::new();
        for (current, steps, confidence) in frontier {
            for edge in outgoing_edges(store, &current)? {
                let spec = classify(&edge.predicate);
                if !spec.chainable() {
                    filtered += 1;
                    continue;
                }
                if let Some(allowed) = families {
                    // A relation qualifies when any of its facets matches.
                    if !spec
                        .families()
                        .iter()
                        .any(|family| allowed.contains(family))
                    {
                        filtered += 1;
                        continue;
                    }
                }
                // Extending past the first hop requires the previous hop to be
                // transitive; otherwise the chain is a coincidence, not a path.
                if hop > 0 {
                    let last_spec = steps
                        .last()
                        .map(|step| classify(&step.predicate))
                        .unwrap_or_else(|| classify(&edge.predicate));
                    if last_spec.transitivity != Transitivity::Transitive {
                        filtered += 1;
                        continue;
                    }
                }
                if steps
                    .iter()
                    .any(|step| step.to == edge.to || step.from == edge.to)
                {
                    continue;
                }
                let next_confidence = confidence * spec.strength.decay();
                if next_confidence < min_confidence {
                    filtered += 1;
                    continue;
                }
                let mut next_steps = steps.clone();
                next_steps.push(ChainStep {
                    relation_id: edge.relation_id,
                    predicate: edge.predicate,
                    family: spec
                        .knowledge_types()
                        .first()
                        .map(|value| value.family.as_str())
                        .unwrap_or(spec.primary_family().as_str())
                        .to_owned(),
                    types: spec
                        .types
                        .iter()
                        .map(|value| format!("{}/{}", value.family.as_str(), value.subfamily))
                        .collect(),
                    from: edge.from,
                    to: edge.to.clone(),
                    to_kind: edge.to_kind,
                    to_title: edge.to_title,
                    strength: spec.strength.as_str().to_owned(),
                    cross_domain: edge.cross_domain,
                });
                let cross = next_steps.iter().any(|step| step.cross_domain);
                let mut families_seen: Vec<String> =
                    next_steps.iter().map(|step| step.family.clone()).collect();
                families_seen.dedup();
                paths.push(ChainPath {
                    steps: next_steps.clone(),
                    confidence: next_confidence,
                    cross_domain: cross,
                    families: families_seen,
                });
                next_frontier.push((edge.to, next_steps, next_confidence));
            }
        }
        frontier = next_frontier;
        if frontier.is_empty() {
            break;
        }
    }

    paths.sort_by(|left, right| {
        right
            .confidence
            .partial_cmp(&left.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
            // Prefer cross-domain paths at equal confidence: they carry insight.
            .then_with(|| right.cross_domain.cmp(&left.cross_domain))
    });
    paths.truncate(limit.max(1));
    Ok(ChainResult {
        start_id: start_id.to_owned(),
        start_title,
        max_depth: depth,
        paths,
        filtered,
    })
}

#[derive(Debug, Clone)]
struct Edge {
    relation_id: String,
    predicate: String,
    from: String,
    to: String,
    to_kind: String,
    to_title: String,
    cross_domain: bool,
}

fn outgoing_edges(store: &Store, knowledge_id: &str) -> Result<Vec<Edge>> {
    let mut statement = store.connection().prepare(
        "SELECT d.relation_id, d.predicate, d.subject_id, d.object_id,
                COALESCE(ko.kind,''), COALESCE(
                    json_extract(kr.payload_json,'$.value.name'),
                    json_extract(kr.payload_json,'$.value.title'), ''),
                d.cross_domain
         FROM canonical_relation_dim d
         LEFT JOIN knowledge_object ko ON ko.knowledge_id = d.object_id
         LEFT JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
         WHERE d.subject_id = ?1 AND d.chainable = 1 AND ko.knowledge_id IS NOT NULL",
    )?;
    let rows = statement.query_map([knowledge_id], |row| {
        Ok(Edge {
            relation_id: row.get(0)?,
            predicate: row.get(1)?,
            from: row.get(2)?,
            to: row.get(3)?,
            to_kind: row.get(4)?,
            to_title: row.get(5)?,
            cross_domain: row.get::<_, i64>(6)? != 0,
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn object_title(store: &Store, knowledge_id: &str) -> Result<Option<String>> {
    Ok(store
        .connection()
        .query_row(
            "SELECT COALESCE(
                json_extract(kr.payload_json,'$.value.name'),
                json_extract(kr.payload_json,'$.value.title'),
                substr(json_extract(kr.payload_json,'$.value.claim_text'),1,80))
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE ko.knowledge_id = ?1",
            [knowledge_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten())
}

// ---------------------------------------------------------------------------
// Report
// ---------------------------------------------------------------------------

pub fn relation_report(store: &Store) -> Result<serde_json::Value> {
    let mut by_family = Vec::new();
    let mut statement = store.connection().prepare(
        "SELECT family, COUNT(*) FROM canonical_relation_dim GROUP BY family ORDER BY 2 DESC",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (family, count) = row?;
        by_family.push(serde_json::json!({
            "family": family,
            "count": count,
            "hint": RelationFamily::parse(&family).map(RelationFamily::hint).unwrap_or("")
        }));
    }

    let mut by_polarity = Vec::new();
    let mut statement = store.connection().prepare(
        "SELECT polarity, COUNT(*) FROM canonical_relation_dim GROUP BY 1 ORDER BY 2 DESC",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (polarity, count) = row?;
        by_polarity.push(serde_json::json!({"polarity": polarity, "count": count}));
    }

    let cross: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_relation_dim WHERE cross_domain=1",
        [],
        |row| row.get(0),
    )?;
    let chainable: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_relation_dim WHERE chainable=1",
        [],
        |row| row.get(0),
    )?;
    let total: i64 =
        store
            .connection()
            .query_row("SELECT COUNT(*) FROM canonical_relation_dim", [], |row| {
                row.get(0)
            })?;
    let unnormalised: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_relation_dim WHERE predicate <> UPPER(predicate)",
        [],
        |row| row.get(0),
    )?;

    // Legacy relations that never reached the graph. Without this the relation
    // layer looks complete while 99% of its semantic content is missing.
    let mut quarantined = Vec::new();
    let mut statement = store.connection().prepare(
        "SELECT status_reason, COUNT(*) FROM legacy_relations
         WHERE normalization_status='quarantine' GROUP BY 1 ORDER BY 2 DESC",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (reason, count) = row?;
        quarantined.push(serde_json::json!({"reason": reason, "count": count}));
    }
    let legacy_semantic: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM legacy_relations
         WHERE predicate NOT IN ('CO_OCCURS','CONTAINS','CONTAINED_BY','MENTIONS')",
        [],
        |row| row.get(0),
    )?;
    let legacy_semantic_promoted: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM legacy_relations
         WHERE normalization_status='promoted'
           AND predicate NOT IN ('CO_OCCURS','CONTAINS','CONTAINED_BY','MENTIONS')",
        [],
        |row| row.get(0),
    )?;

    let diversity = type_diversity(store)?;
    let multi_type: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_relation_dim WHERE type_count > 1",
        [],
        |row| row.get(0),
    )?;

    Ok(serde_json::json!({
        "total": total,
        "multi_type_relations": multi_type,
        "type_diversity": diversity,
        "chainable": chainable,
        "cross_domain": cross,
        "cross_domain_ratio": if total == 0 { 0.0 } else { cross as f64 / total as f64 },
        "predicates_not_normalised": unnormalised,
        "by_family": by_family,
        "by_polarity": by_polarity,
        "legacy": {
            "semantic_relations": legacy_semantic,
            "semantic_promoted": legacy_semantic_promoted,
            "semantic_lost": legacy_semantic - legacy_semantic_promoted,
            "quarantined": quarantined
        }
    }))
}

/// Predicate catalogue with derived dimensions, for the UI legend.
pub fn predicate_catalogue(store: &Store) -> Result<Vec<serde_json::Value>> {
    let mut statement = store.connection().prepare(
        "SELECT predicate, COUNT(*) FROM canonical_relation_dim GROUP BY 1 ORDER BY 2 DESC",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (predicate, count) = row?;
        let spec = classify(&predicate);
        out.push(serde_json::json!({
            "predicate": predicate,
            "count": count,
            "family": spec.primary_family().as_str(),
            "types": spec
                .types
                .iter()
                .map(|value| serde_json::json!({
                    "family": value.family.as_str(),
                    "subfamily": value.subfamily,
                    "confidence": value.confidence.as_str()
                }))
                .collect::<Vec<_>>(),
            "polarity": spec.polarity.as_str(),
            "symmetry": spec.symmetry.as_str(),
            "transitivity": spec.transitivity.as_str(),
            "strength": spec.strength.as_str(),
            "level": spec.level.as_str(),
            "modality": spec.modality.as_str(),
            "chainable": spec.chainable()
        }));
    }
    Ok(out)
}

/// Guard used by proposal validation: a layout edge must never be proposed as a
/// knowledge relation.
pub fn validate_predicate_for_proposal(predicate: &str) -> Result<()> {
    let spec = classify(predicate);
    // Only reject when layout is the sole facet: CONTAINS carries layout *and*
    // part-of structure, so it is a legitimate proposal.
    if spec.families() == vec![RelationFamily::Layout] {
        return Err(EngineError::InvalidData(format!(
            "predicate {predicate} is layout-only and cannot be a knowledge relation"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_variants_classify_identically() {
        assert_eq!(classify("contains"), classify("CONTAINS"));
        assert_eq!(classify("depends_on"), classify("DEPENDS_ON"));
    }

    #[test]
    fn layout_predicates_are_not_chainable() {
        assert!(!classify("CO_OCCURS").chainable());
        // Documentation is provenance, so it does carry a knowledge facet.
        assert!(classify("DOCUMENTED_IN").chainable());
        assert!(classify("DEPENDS_ON").chainable());
    }

    #[test]
    fn contradicts_is_negative_and_intransitive() {
        let spec = classify("CONTRADICTS");
        assert_eq!(spec.polarity, Polarity::Negative);
        assert_eq!(spec.transitivity, Transitivity::Intransitive);
        assert!(spec.has_family(RelationFamily::Conflict));
    }

    #[test]
    fn sometimes_requires_is_weak_and_assumed() {
        let spec = classify("SOMETIMES_REQUIRES");
        assert_eq!(spec.strength, Strength::Weak);
        assert_eq!(spec.modality, Modality::Assumed);
        assert!(!spec.chainable());
    }

    #[test]
    fn unknown_predicate_falls_back_without_becoming_layout() {
        let spec = classify("WEIRD_CUSTOM_EDGE");
        assert!(!spec.has_family(RelationFamily::Layout));
        assert_eq!(spec.modality, Modality::Asserted);
    }

    #[test]
    fn relations_carry_multiple_types() {
        // Contains is both document nesting and part-of structure.
        let spec = classify("CONTAINS");
        assert!(spec.has_family(RelationFamily::Layout));
        assert!(spec.has_family(RelationFamily::Structural));
        assert!(spec.types.len() >= 2);

        // Implementing something is a structural claim that also depends on an
        // interface contract.
        let spec = classify("IMPLEMENTS");
        assert!(spec.has_family(RelationFamily::Structural));
        assert!(spec.has_family(RelationFamily::Dependency));
    }

    #[test]
    fn subfamily_preserves_predicate_meaning() {
        let citation = classify("CITES");
        let presupposition = classify("PRESUPPOSES");
        // Same family, different meaning.
        assert_eq!(citation.primary_family(), RelationFamily::Evidential);
        assert_eq!(presupposition.primary_family(), RelationFamily::Evidential);
        assert_ne!(
            citation.types[0].subfamily,
            presupposition.types[0].subfamily
        );
    }

    #[test]
    fn layout_only_relations_stay_non_knowledge() {
        assert_eq!(
            classify("CO_OCCURS").families(),
            vec![RelationFamily::Layout]
        );
        assert_eq!(classify("CO_OCCURS").knowledge_types().len(), 0);
        assert_eq!(
            classify("MENTIONS").families(),
            vec![RelationFamily::Semantic]
        );
    }

    #[test]
    fn structural_predicates_are_transitive() {
        assert_eq!(classify("PART_OF").transitivity, Transitivity::Transitive);
        assert_eq!(classify("EXTENDS").transitivity, Transitivity::Transitive);
    }
}
