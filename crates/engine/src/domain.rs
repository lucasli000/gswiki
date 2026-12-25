//! Knowledge domains.
//!
//! The corpus had no domain concept at all, so every relation was effectively
//! "same domain" and cross-domain insight was invisible. A domain here is a
//! business or technical area — trading, risk control, exchange rules, tooling —
//! derived from where a piece of knowledge came from rather than authored by a
//! model.
//!
//! Two signals are used, in order of reliability:
//!
//! 1. **Document provenance.** A claim belongs to the document it was projected
//!    from, and the document's path names its area. This is direct evidence.
//! 2. **Neighbour propagation.** Legacy concepts have no document. They inherit
//!    the majority domain of the objects they are already related to, which is
//!    weaker evidence and recorded as such.
//!
//! Multi-label is deliberate: a rule about A-share settlement genuinely belongs
//! to both "exchange rules" and "risk control".

use crate::{Result, Store};
use rusqlite::params;
use std::collections::HashMap;

/// Domains that are recognised from path segments. Order matters: the first
/// match wins, so more specific areas come before generic ones.
const DOMAIN_MARKERS: &[(&str, &[&str])] = &[
    (
        "risk-control",
        &["riskcontrol", "risk-control", "风控", "pretrade", "risk_"],
    ),
    ("trading", &["trading", "订单", "下单", "交易"]),
    (
        "exchange-rules",
        &[
            "exchange",
            "exchanges",
            "au-asx",
            "hkex",
            "szse",
            "sse",
            "bse",
            "交易所",
        ],
    ),
    (
        "market-data",
        &["market", "quote", "行情", "lob", "order-book"],
    ),
    ("quant", &["quant", "factor", "策略", "backtest", "alpha"]),
    ("knowledge-system", &["knowledge", "知识", "memory", "wiki"]),
    ("agent-architecture", &["agent", "harness", "prompt", "llm"]),
    (
        "engineering",
        &[
            "rust",
            "programming",
            "code",
            "architecture",
            "css",
            "javascript",
            "engineering",
        ],
    ),
    ("security", &["security", "audit", "owasp"]),
    ("product", &["product", "business", "product-types"]),
    ("tooling", &["tooling", "cli", "tool", "crate", "crates"]),
];

/// Resolve a domain from a file path, if one of the markers is present.
pub fn domain_from_path(path: &str) -> Option<&'static str> {
    let lowered = path.to_ascii_lowercase();
    for (domain, markers) in DOMAIN_MARKERS {
        for marker in *markers {
            if lowered.contains(marker) {
                return Some(domain);
            }
        }
    }
    None
}

/// Domains a free-text string names.
///
/// The same marker table that reads a file path is applied to skill names,
/// descriptions and trigger words. Skills cite configuration and source files
/// rather than documents, so their references resolve to nothing — the skill's own
/// vocabulary is the honest signal for which area it covers.
pub fn domains_from_text(text: &str) -> Vec<&'static str> {
    let lowered = text.to_ascii_lowercase();
    let mut found = Vec::new();
    for (domain, markers) in DOMAIN_MARKERS {
        if markers.iter().any(|marker| lowered.contains(marker)) {
            found.push(*domain);
        }
    }
    found
}

/// Recompute domain assignments.
///
/// `method` records how a domain was obtained so a consumer can distinguish
/// direct provenance from propagation.
pub fn rebuild_domains(store: &Store) -> Result<DomainReport> {
    let now = chrono::Utc::now().to_rfc3339();

    // Pass 1: claims inherit the domain of the document they came from.
    let mut direct = Vec::new();
    {
        let mut statement = store.connection().prepare(
            "SELECT DISTINCT s.knowledge_id, d.document_id, d.title, d.source_path
             FROM canonical_document_section s
             JOIN canonical_document d ON d.document_id = s.document_id
             WHERE s.knowledge_id IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        for row in rows {
            let (knowledge_id, _document_id, title, source_path) = row?;
            let domain = source_path
                .as_deref()
                .and_then(domain_from_path)
                .or_else(|| domain_from_path(&title))
                .unwrap_or("general");
            direct.push((knowledge_id, domain.to_owned(), "document".to_owned()));
        }
    }

    // Topics are document aggregates; match them to their document by title.
    {
        let mut statement = store.connection().prepare(
            "SELECT ko.knowledge_id, d.title, d.source_path
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             JOIN canonical_document d
               ON d.title = json_extract(kr.payload_json,'$.value.name')
             WHERE ko.state='active' AND ko.kind='topic'",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        for row in rows {
            let (knowledge_id, title, source_path) = row?;
            let domain = source_path
                .as_deref()
                .and_then(domain_from_path)
                .or_else(|| domain_from_path(&title))
                .unwrap_or("general");
            direct.push((knowledge_id, domain.to_owned(), "document".to_owned()));
        }
    }

    let mut assignments: HashMap<String, Vec<(String, f64, String)>> = HashMap::new();
    for (knowledge_id, domain, method) in direct {
        assignments
            .entry(knowledge_id)
            .or_default()
            .push((domain, 1.0, method));
    }

    // Pass 2: unassigned objects inherit the majority domain of their
    // neighbours through existing relations. Weaker evidence, recorded as such.
    let mut inherited = Vec::new();
    {
        // Edges where both endpoints are known to be chainable; the object of
        // one edge is a neighbour of its subject.
        let mut statement = store.connection().prepare(
            "SELECT subject_id, object_id FROM canonical_relation_dim
             WHERE chainable = 1 AND subject_id IS NOT NULL AND object_id IS NOT NULL
             LIMIT 200000",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (subject, object) = row?;
            inherited.push((subject, object));
        }
    }
    for (subject, neighbour) in inherited {
        if assignments.contains_key(&subject) {
            continue;
        }
        // Copy the domain out before mutating: the neighbour entry borrows the
        // same map.
        let inherited_domain = assignments
            .get(&neighbour)
            .and_then(|domains| domains.first())
            .map(|(domain, _, _)| domain.clone());
        if let Some(domain) = inherited_domain {
            assignments
                .entry(subject)
                .or_default()
                .push((domain, 0.4, "propagated".to_owned()));
        }
    }

    let transaction = store.connection().unchecked_transaction()?;
    const EFFECTIVE_PROJECTION: &str = "SELECT json_array(knowledge_id,domain,weight,method)
         FROM canonical_domain ORDER BY knowledge_id,domain";
    let before = crate::retrieval::projection_fingerprint(&transaction, EFFECTIVE_PROJECTION)?;
    transaction.execute("DELETE FROM canonical_domain", [])?;
    {
        let mut statement = transaction.prepare(
            "INSERT INTO canonical_domain(knowledge_id, domain, weight, method, updated_at)
             VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(knowledge_id, domain) DO UPDATE SET
                weight=excluded.weight, method=excluded.method, updated_at=excluded.updated_at",
        )?;
        for (knowledge_id, entries) in &assignments {
            for (domain, weight, method) in entries {
                statement.execute(params![knowledge_id, domain, weight, method, now])?;
            }
        }
    }
    let after = crate::retrieval::projection_fingerprint(&transaction, EFFECTIVE_PROJECTION)?;
    if before == after {
        transaction.rollback()?;
    } else {
        crate::retrieval::advance_retrieval_generation(&transaction)?;
        transaction.commit()?;
    }
    crate::outbox::record_projection(store, "domain")?;

    domain_report(store)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DomainReport {
    pub assigned: i64,
    pub distinct_domains: i64,
    pub by_domain: Vec<serde_json::Value>,
    pub by_method: Vec<serde_json::Value>,
}

/// Primary domain per object, used when computing cross-domain relations.
pub fn domain_index(store: &Store) -> Result<HashMap<String, String>> {
    let mut statement = store.connection().prepare(
        "SELECT knowledge_id, domain FROM canonical_domain
         ORDER BY weight DESC, domain ASC",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut index = HashMap::new();
    for row in rows {
        let (knowledge_id, domain) = row?;
        // The first row per knowledge id wins because they are ordered by weight.
        index.entry(knowledge_id).or_insert(domain);
    }
    Ok(index)
}

/// Batch domain lookup for decorating a page of search results.
pub fn batch_domains(
    store: &Store,
    knowledge_ids: &[String],
) -> Result<HashMap<String, Vec<String>>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    let mut statement = store.connection().prepare(
        "SELECT domain FROM canonical_domain WHERE knowledge_id=?1 ORDER BY weight DESC",
    )?;
    for knowledge_id in knowledge_ids {
        let rows = statement.query_map([knowledge_id], |row| row.get::<_, String>(0))?;
        let mut domains = Vec::new();
        for row in rows {
            domains.push(row?);
        }
        if !domains.is_empty() {
            out.insert(knowledge_id.clone(), domains);
        }
    }
    Ok(out)
}

pub fn domain_of(store: &Store, knowledge_id: &str) -> Result<Vec<String>> {
    let mut statement = store.connection().prepare(
        "SELECT domain FROM canonical_domain WHERE knowledge_id=?1 ORDER BY weight DESC",
    )?;
    let rows = statement.query_map([knowledge_id], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

pub fn domain_report(store: &Store) -> Result<DomainReport> {
    let assigned: i64 = store.connection().query_row(
        "SELECT COUNT(DISTINCT knowledge_id) FROM canonical_domain",
        [],
        |row| row.get(0),
    )?;
    let distinct_domains: i64 = store.connection().query_row(
        "SELECT COUNT(DISTINCT domain) FROM canonical_domain",
        [],
        |row| row.get(0),
    )?;
    let mut by_domain = Vec::new();
    let mut statement = store
        .connection()
        .prepare("SELECT domain, COUNT(DISTINCT knowledge_id) FROM canonical_domain GROUP BY 1 ORDER BY 2 DESC")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (domain, count) = row?;
        by_domain.push(serde_json::json!({"domain": domain, "objects": count}));
    }
    let mut by_method = Vec::new();
    let mut statement = store
        .connection()
        .prepare("SELECT method, COUNT(*) FROM canonical_domain GROUP BY 1 ORDER BY 2 DESC")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (method, count) = row?;
        by_method.push(serde_json::json!({"method": method, "count": count}));
    }
    Ok(DomainReport {
        assigned,
        distinct_domains,
        by_domain,
        by_method,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_risk_control_path() {
        assert_eq!(
            domain_from_path("/home/example-user/notes/business/riskcontrol-guide/a.md"),
            Some("risk-control")
        );
    }

    #[test]
    fn recognises_exchange_path() {
        assert_eq!(
            domain_from_path("/home/example-user/notes/handbook/exchanges/au-exchange.md"),
            Some("exchange-rules")
        );
    }

    #[test]
    fn unknown_path_has_no_domain() {
        assert_eq!(domain_from_path("/tmp/whatever.md"), None);
    }
}
