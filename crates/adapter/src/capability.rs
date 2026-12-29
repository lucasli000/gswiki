//! One registry for what a principal may do.
//!
//! Route classification and MCP tool classification used to live in two `match`
//! blocks that could drift apart. The data now sits here; enforcement and the
//! `GET /api/v1/capabilities` document are generated from the same tables, so a
//! route that changes capability cannot leave a stale public description behind.

use crate::security::Capability;
use serde_json::{json, Value};

pub struct RouteRule {
    /// Path pattern: `*` matches one segment, `**` matches the rest of the path.
    pub pattern: &'static str,
    pub capability: Capability,
    /// Requests that start long/costly work (remote principals are budgeted).
    pub expensive: bool,
}

/// Mutation rules, most specific first. Anything not listed here is `Admin` by
/// default: a new mutation route is closed until someone classifies it.
pub const MUTATION_RULES: &[RouteRule] = &[
    RouteRule {
        // The protocol endpoint carries both reads and writes. The route table
        // declares the weakest capability any event may need; the handler then
        // enforces the per-event rule (context.request is a read, every signal
        // is a write).
        pattern: "/api/v1/msp",
        capability: Capability::Read,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/search",
        capability: Capability::Search,
        expensive: false,
    },
    RouteRule {
        // Pre-action Guard is a pure read check over guard_rules; never write, never Admin-only.
        pattern: "/api/v1/guard/check",
        capability: Capability::Search,
        expensive: false,
    },
    RouteRule {
        // Pooled associative recall runs on the read pool; Search capability, non-expensive.
        pattern: "/api/v1/recall/pooled",
        capability: Capability::Search,
        expensive: false,
    },
    // M5 工作台 POST 精确规则：代码登记/晋升/学习周期为 Admin，沙箱测试与技能调用需 WriteProposal。
    RouteRule {
        pattern: "/api/v1/workbench/inquiries",
        capability: Capability::WriteProposal,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/skills/register",
        capability: Capability::Admin,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/skills/replay",
        capability: Capability::WriteProposal,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/skills/shadow",
        capability: Capability::WriteProposal,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/skills/promote",
        capability: Capability::Admin,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/skills/invoke",
        capability: Capability::WriteProposal,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/learning/run",
        capability: Capability::Admin,
        expensive: true,
    },
    RouteRule {
        pattern: "/api/v1/search/*/exposed",
        capability: Capability::WriteProposal,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/memory/*/recall",
        capability: Capability::WriteProposal,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/memory/decay",
        capability: Capability::WriteProposal,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/documents/import",
        capability: Capability::Ingest,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/recall",
        capability: Capability::Search,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/fs/write",
        capability: Capability::WriteProposal,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/memory/capture",
        capability: Capability::WriteProposal,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/memory/context",
        capability: Capability::Search,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/memory/inject",
        capability: Capability::Search,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/workshop/proposals",
        capability: Capability::WriteProposal,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/workshop/mine",
        capability: Capability::Admin,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/fs/proposals/*/approve",
        capability: Capability::Publish,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/fs/proposals/*/reject",
        capability: Capability::Publish,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/workshop/proposals/*/apply",
        capability: Capability::Publish,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/workshop/proposals/*/reject",
        capability: Capability::Publish,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/memory/consolidate",
        capability: Capability::WriteProposal,
        expensive: true,
    },
    RouteRule {
        pattern: "/api/v1/memory/*/review",
        capability: Capability::WriteProposal,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/assets/ingest",
        capability: Capability::Ingest,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/skills/import/**",
        capability: Capability::Ingest,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/mcp",
        capability: Capability::Read,
        expensive: false,
    },
    // Long-running or model-spending operations. All are admin-only today.
    RouteRule {
        pattern: "/api/v1/jobs",
        capability: Capability::Admin,
        expensive: true,
    },
    RouteRule {
        pattern: "/api/v1/jobs/*/cancel",
        capability: Capability::Admin,
        expensive: false,
    },
    RouteRule {
        pattern: "/api/v1/agent/run",
        capability: Capability::Admin,
        expensive: true,
    },
    RouteRule {
        pattern: "/api/v1/agent/organize",
        capability: Capability::Admin,
        expensive: true,
    },
    RouteRule {
        pattern: "/api/v1/eval/run",
        capability: Capability::Admin,
        expensive: true,
    },
    RouteRule {
        pattern: "/api/v1/eval/seed",
        capability: Capability::Admin,
        expensive: true,
    },
    RouteRule {
        pattern: "/api/v1/models/vectors/**",
        capability: Capability::Admin,
        expensive: true,
    },
    RouteRule {
        pattern: "/api/v1/integrity/rebuild",
        capability: Capability::Admin,
        expensive: true,
    },
    RouteRule {
        pattern: "/api/v1/relations/derive",
        capability: Capability::Admin,
        expensive: true,
    },
    RouteRule {
        pattern: "/api/v1/domains/derive",
        capability: Capability::Admin,
        expensive: true,
    },
    RouteRule {
        pattern: "/api/v1/settings/models/**",
        capability: Capability::Admin,
        expensive: false,
    },
];

/// MCP tool capability, including the legacy verbs (the mapping itself lives in
/// `tool_rule`; `successor` in lib.rs keeps renamed tools on their old verb).
pub const TOOL_RULES: &[(&str, Capability)] = &[
    ("read", Capability::Read),
    ("list", Capability::Read),
    ("state", Capability::Read),
    ("search", Capability::Search),
    ("write", Capability::WriteProposal),
    ("exec", Capability::Admin),
    ("recall", Capability::Search),
    ("verify", Capability::Read),
    ("propose", Capability::WriteProposal),
    ("feedback", Capability::WriteProposal),
    ("trace", Capability::Read),
    // These legacy tools promote captures into Canonical, which is a publish.
    ("memory_write", Capability::Publish),
    ("memory_consolidate", Capability::Publish),
    ("memory_batch_import", Capability::Publish),
];

pub fn tool_rule(name: &str) -> Option<Capability> {
    TOOL_RULES
        .iter()
        .find(|(tool, _)| *tool == name)
        .map(|(_, capability)| *capability)
}

fn matches(pattern: &str, path: &str) -> bool {
    let path = path.trim_end_matches('/');
    if let Some(prefix) = pattern.strip_suffix("/**") {
        return path == prefix || path.starts_with(&format!("{prefix}/"));
    }
    let pattern_segments: Vec<&str> = pattern.split('/').collect();
    let path_segments: Vec<&str> = path.split('/').collect();
    pattern_segments.len() == path_segments.len()
        && pattern_segments
            .iter()
            .zip(&path_segments)
            .all(|(expected, actual)| *expected == "*" || expected == actual)
}

pub fn mutation_rule(path: &str) -> Option<&'static RouteRule> {
    MUTATION_RULES
        .iter()
        .find(|rule| matches(rule.pattern, path))
}

pub fn is_expensive_operation(method: &axum::http::Method, path: &str) -> bool {
    if *method != axum::http::Method::POST {
        return false;
    }
    mutation_rule(path.trim_end_matches('/'))
        .map(|rule| rule.expensive)
        .unwrap_or(false)
}

/// The public capability document. Generated from the same tables enforcement uses.
pub fn capabilities_document() -> Value {
    let capabilities: Vec<&str> = [
        Capability::Read,
        Capability::Search,
        Capability::WriteProposal,
        Capability::Publish,
        Capability::Ingest,
        Capability::Admin,
    ]
    .into_iter()
    .map(Capability::as_str)
    .collect();
    let mutation_rules: Vec<Value> = MUTATION_RULES
        .iter()
        .map(|rule| {
            json!({
                "pattern": rule.pattern,
                "capability": rule.capability.as_str(),
                "expensive": rule.expensive,
            })
        })
        .collect();
    let mcp_tools: Vec<Value> = TOOL_RULES
        .iter()
        .map(|(name, capability)| {
            json!({
                "name": name,
                "capability": capability.as_str(),
            })
        })
        .collect();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "capabilities": capabilities,
        "defaults": {
            "get": "read",
            "get_settings": "admin",
            "unclassified_mutation": "admin (fail closed)",
            "public": ["/api/v1/health", "/api/v1/session"],
        },
        "mutation_rules": mutation_rules,
        "mcp_tools": mcp_tools,
        "mcp_legacy_fallback": "renamed tools inherit read/search/write-proposal from their successor; otherwise admin",
        "retrieval_params": gswiki_engine::search::retrieval_params(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutation_rules_classify_the_routes_they_name() {
        assert_eq!(
            mutation_rule("/api/v1/search").map(|rule| rule.capability),
            Some(Capability::Search)
        );
        assert_eq!(
            mutation_rule("/api/v1/fs/proposals/fsp_1/approve").map(|rule| rule.capability),
            Some(Capability::Publish)
        );
        assert_eq!(
            mutation_rule("/api/v1/memory/consolidate").map(|rule| rule.capability),
            Some(Capability::WriteProposal)
        );
        assert!(mutation_rule("/api/v1/memory/consolidate").is_some_and(|rule| rule.expensive));
        assert_eq!(
            mutation_rule("/api/v1/guard/check").map(|rule| rule.capability),
            Some(Capability::Search),
            "/api/v1/guard/check must be classified as Search"
        );
        for path in ["/api/v1/memory/context", "/api/v1/memory/inject"] {
            assert_eq!(
                mutation_rule(path).map(|rule| rule.capability),
                Some(Capability::Search),
                "{path} must be classified as Search"
            );
        }
        assert_eq!(
            mutation_rule("/api/v1/search/op_1/exposed").map(|rule| rule.capability),
            Some(Capability::WriteProposal)
        );
        assert_eq!(
            mutation_rule("/api/v1/memory/kno_1/recall").map(|rule| rule.capability),
            Some(Capability::WriteProposal)
        );
        assert_eq!(
            mutation_rule("/api/v1/documents/import").map(|rule| rule.capability),
            Some(Capability::Ingest)
        );
        // Fail closed: an unclassified mutation has no rule.
        assert!(mutation_rule("/api/v1/some-new-mutation").is_none());
    }

    #[test]
    fn expensive_operations_are_declared_by_the_same_table() {
        use axum::http::Method;
        assert!(is_expensive_operation(&Method::POST, "/api/v1/jobs"));
        assert!(is_expensive_operation(&Method::POST, "/api/v1/eval/run"));
        assert!(is_expensive_operation(
            &Method::POST,
            "/api/v1/models/vectors/rebuild"
        ));
        assert!(!is_expensive_operation(&Method::POST, "/api/v1/search"));
        assert!(!is_expensive_operation(&Method::GET, "/api/v1/jobs"));
    }

    #[test]
    fn workbench_post_routes_map_to_exact_capabilities() {
        use axum::http::Method;
        let expected = [
            (
                "/api/v1/workbench/inquiries",
                Capability::WriteProposal,
                false,
            ),
            ("/api/v1/skills/register", Capability::Admin, false),
            ("/api/v1/skills/replay", Capability::WriteProposal, false),
            ("/api/v1/skills/shadow", Capability::WriteProposal, false),
            ("/api/v1/skills/promote", Capability::Admin, false),
            ("/api/v1/skills/invoke", Capability::WriteProposal, false),
            ("/api/v1/learning/run", Capability::Admin, true),
        ];
        for (path, capability, expensive) in expected {
            let rule = mutation_rule(path).unwrap_or_else(|| panic!("missing rule for {path}"));
            assert_eq!(
                rule.capability, capability,
                "capability mismatch for {path}"
            );
            assert_eq!(rule.expensive, expensive, "expensive mismatch for {path}");
            assert_eq!(
                crate::security::required_capability(&Method::POST, path),
                Some(capability)
            );
            assert_eq!(
                is_expensive_operation(&Method::POST, path),
                expensive,
                "is_expensive_operation mismatch for {path}"
            );
        }
    }

    #[test]
    fn the_capability_document_is_generated_from_the_rules() {
        let document = capabilities_document();
        assert_eq!(document["capabilities"].as_array().unwrap().len(), 6);
        let rules = document["mutation_rules"].as_array().unwrap();
        assert!(rules
            .iter()
            .any(|rule| rule["pattern"] == "/api/v1/fs/proposals/*/approve"));
        assert!(document["mcp_tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "search" && tool["capability"] == "search"));
    }

    /// Every route the router declares must be classifiable. This scans the router
    /// source so a new route cannot hide from the capability document.
    #[test]
    fn every_declared_route_has_a_default_classification() {
        use crate::security::required_capability;
        use axum::http::Method;
        let source = include_str!("http/mod.rs");
        let mut count = 0;
        for segment in source.split(".route(\"").skip(1) {
            let Some(end) = segment.find('"') else {
                continue;
            };
            let path = &segment[..end];
            if !path.starts_with("/api/") {
                continue;
            }
            if path == "/api/v1/health" || path == "/api/v1/session" {
                // Deliberately public routes: health, and session login/info/logout
                // (each handler validates its own credential or cookie).
                assert!(required_capability(&Method::GET, path).is_none());
                continue;
            }
            count += 1;
            assert!(
                required_capability(&Method::GET, path).is_some(),
                "GET {path} is not classified"
            );
            assert!(
                required_capability(&Method::POST, path).is_some(),
                "POST {path} is not classified"
            );
        }
        assert!(count >= 60, "router scan found only {count} API routes");
    }
}
