//! OpenAPI 文档：从路由表源码机械生成，与 `mod.rs` 的 `.route()` 声明逐条对齐。
//!
//! 路由声明是唯一真源：新增路由即新增 spec 路径，对齐测试保证两边不会漂移。
//! 文档表 `doc_for` 提供摘要与分组标签；请求体 schema 只对契约稳定的端点精写，
//! 其余标通用 object，避免手写 schema 与真实 handler 脱节。

use super::*;

/// 路由表源码。编译期内嵌，解析结果与运行中的 Router 必然一致。
const ROUTER_SOURCE: &str = include_str!("mod.rs");

/// 从路由源码提取 (路径, 方法集合)。方法名（get/post/...）不会出现在 handler 名里，
/// 子串扫描安全；对齐测试兜底任何解析偏差。
fn source_routes() -> Vec<(String, Vec<String>)> {
    let mut routes = Vec::new();
    for segment in ROUTER_SOURCE.split(".route(").skip(1) {
        let trimmed = segment.trim_start();
        let Some(rest) = trimmed.strip_prefix('"') else {
            continue;
        };
        let Some(end) = rest.find('"') else {
            continue;
        };
        let path = &rest[..end];
        if !path.starts_with("/api/") {
            continue;
        }
        let window = &segment[..segment.len().min(400)];
        let methods = ["get", "post", "put", "delete", "patch", "head"]
            .iter()
            .filter(|name| window.contains(&format!("{name}(")))
            .map(|name| name.to_string())
            .collect::<Vec<_>>();
        routes.push((path.to_owned(), methods));
    }
    routes
}

/// 路径参数自动识别：`/api/v1/jobs/{job_id}` → [job_id]。
fn path_params(path: &str) -> Vec<Value> {
    path.split('/')
        .filter_map(|part| {
            part.strip_prefix('{')
                .and_then(|p| p.strip_suffix('}'))
                .map(|name| {
                    serde_json::json!({
                        "name": name,
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"},
                    })
                })
        })
        .collect()
}

/// 每条路径的 (摘要, 分组标签)。标签即 `http/` 模块边界，与代码组织一致。
fn doc_for(path: &str) -> (&'static str, &'static str) {
    match path {
        "/api/v1/health" => ("服务健康检查", "system"),
        "/api/v1/openapi.json" => ("OpenAPI 文档（本接口）", "system"),
        "/api/v1/capabilities" => ("服务能力声明", "system"),
        "/api/v1/stats" => ("存储统计", "system"),
        "/api/v1/metrics" => ("检索质量指标", "system"),
        "/api/v1/health/metrics" => ("运行时健康指标", "system"),
        "/api/v1/timeline" => ("时间点知识视图", "system"),
        "/api/v1/legacy/status" => ("遗留导入状态", "system"),
        "/api/v1/session" => ("浏览器会话（登录/状态/登出）", "session"),
        "/api/v1/search" => ("混合检索（FTS+向量）", "search"),
        "/api/v1/search/{operation_id}/exposed" => ("记录搜索切片曝光", "search"),
        "/api/v1/recall" => ("预算化召回（知识+记忆+技能）", "search"),
        "/api/v1/audit/{operation_id}" => ("检索审计清单", "search"),
        "/api/v1/scene/{operation_id}" => ("3D 场景 splat", "search"),
        "/api/v1/canonical/{knowledge_id}" => ("Canonical 对象读取", "search"),
        "/api/v1/evidence/{knowledge_id}" => ("证据原文", "search"),
        "/api/v1/documents" => ("文档列表", "documents"),
        "/api/v1/documents/import" => ("导入文档", "documents"),
        "/api/v1/documents/search" => ("文档检索", "documents"),
        "/api/v1/documents/{document_id}" => ("文档读取", "documents"),
        "/api/v1/knowledge/{knowledge_id}/document" => ("对象的可读文档", "documents"),
        "/api/v1/quality" => ("语料质量报告", "documents"),
        "/api/v1/memory/inject" => ("记忆注入（原生生命周期）", "memory"),
        "/api/v1/memory/context" => ("多 Agent 记忆上下文", "memory"),
        "/api/v1/memory/graph" => ("记忆图统计", "memory"),
        "/api/v1/memory/{id}/relations" => ("记忆的关系", "memory"),
        "/api/v1/memory/staging" => ("暂存区（状态/提交）", "memory"),
        "/api/v1/memory/staging/flush" => ("结算暂存区（批量固化）", "memory"),
        "/api/v1/memory/due" => ("到期复习列表", "memory"),
        "/api/v1/memory/capture" => ("捕获记忆（暂存→固化）", "memory"),
        "/api/v1/memory/captures" => ("暂存记忆列表", "memory"),
        "/api/v1/memory/consolidate" => ("固化暂存记忆", "memory"),
        "/api/v1/memory/decay" => ("分 scope 召回衰减（默认预演）", "memory"),
        "/api/v1/memory/{knowledge_id}/review" => ("SM2 复习评分", "memory"),
        "/api/v1/memory/{knowledge_id}/recall" => ("记忆召回退休/恢复", "memory"),
        "/api/v1/msp" => ("MSP 事件入口", "msp"),
        "/api/v1/msp/protocol" => ("MSP 协议声明", "msp"),
        "/api/v1/guard/check" => ("Pre-Action Guard 行动前护栏检查", "guard"),
        "/api/v1/recall/pooled" => ("四池联想召回与校准弃权", "memory"),
        "/api/v1/agent/context" => ("Agent 记忆上下文（多 Agent 协作）", "agent"),
        "/api/v1/agent/learn" => ("Agent 学习（记录执行结果）", "agent"),
        "/api/v1/agent/autonomy" => ("自主度统计", "agent"),
        "/api/v1/agent/progress" => ("学习进度", "agent"),
        "/api/v1/agent/tasks" => ("任务模板列表", "agent"),
        "/api/v1/agent/runs" => ("运行列表", "agent"),
        "/api/v1/agent/runs/{run_id}" => ("运行详情", "agent"),
        "/api/v1/agent/run" => ("触发运行", "agent"),
        "/api/v1/agent/organize" => ("触发整理", "agent"),
        "/api/v1/devices" => ("设备（列表/注册）", "devices"),
        "/api/v1/devices/migrate" => ("会话迁移（跨设备）", "devices"),
        "/api/v1/feedback" => ("反馈提交", "feedback"),
        "/api/v1/relations/report" => ("关系覆盖报告", "relations"),
        "/api/v1/relations/predicates" => ("谓词目录", "relations"),
        "/api/v1/relations/{relation_id}/dimensions" => ("关系维度", "relations"),
        "/api/v1/relations/chain" => ("关系链", "relations"),
        "/api/v1/relations/derive" => ("派生关系", "relations"),
        "/api/v1/domains" => ("域列表", "relations"),
        "/api/v1/domains/derive" => ("域派生", "relations"),
        "/api/v1/dimensions/{knowledge_id}" => ("维度读取", "relations"),
        "/api/v1/dimensions" => ("维度写入", "relations"),
        "/api/v1/organize/diagnostics" => ("整理诊断", "relations"),
        "/api/v1/integrity/report" => ("完整性报告", "integrity"),
        "/api/v1/integrity/conflicts" => ("冲突列表", "integrity"),
        "/api/v1/integrity/{knowledge_id}" => ("单对象完整性", "integrity"),
        "/api/v1/integrity/rebuild" => ("完整性重建", "integrity"),
        "/api/v1/skills" => ("技能列表", "skills"),
        "/api/v1/skills/report" => ("技能治理报告", "skills"),
        "/api/v1/skills/search" => ("技能检索", "skills"),
        "/api/v1/skills/import" => ("技能导入", "skills"),
        "/api/v1/jobs" => ("任务（创建/列表）", "jobs"),
        "/api/v1/jobs/{job_id}" => ("任务详情", "jobs"),
        "/api/v1/jobs/{job_id}/cancel" => ("取消任务", "jobs"),
        "/api/v1/jobs/{job_id}/events" => ("任务事件流（SSE）", "jobs"),
        "/api/v1/eval/queries" => ("评测查询集", "eval"),
        "/api/v1/eval/runs" => ("评测运行历史", "eval"),
        "/api/v1/eval/seed" => ("评测种子", "eval"),
        "/api/v1/eval/run" => ("执行评测", "eval"),
        "/api/v1/assets" => ("资产列表", "assets"),
        "/api/v1/assets/ingest" => ("资产导入", "assets"),
        "/api/v1/assets/{asset_id}" => ("资产本体（支持 Range）", "assets"),
        "/api/v1/assets/{asset_id}/meta" => ("资产元数据", "assets"),
        "/api/v1/assets/{asset_id}/thumb" => ("资产缩略图", "assets"),
        "/api/v1/assets/{asset_id}/text" => ("资产文本", "assets"),
        "/api/v1/settings/models" => ("模型设置（读/写）", "models"),
        "/api/v1/settings/models/probe" => ("模型连通性探测", "models"),
        "/api/v1/settings/models/apply" => ("应用模型设置", "models"),
        "/api/v1/models/vectors/rebuild" => ("向量重建", "models"),
        "/api/v1/models/vectors/clear" => ("向量清空", "models"),
        "/api/v1/models/vectors/adopt" => ("向量接管", "models"),
        "/api/v1/workshop/mine" => ("提案挖掘", "workshop"),
        "/api/v1/workshop/proposals" => ("提案（列表/提交）", "workshop"),
        "/api/v1/workshop/proposals/{proposal_id}/apply" => ("应用提案", "workshop"),
        "/api/v1/workshop/proposals/{proposal_id}/reject" => ("拒绝提案", "workshop"),
        "/api/v1/workshop/evaluations" => ("提案评测", "workshop"),
        "/api/v1/workshop/summaries/{knowledge_id}/draft" => ("摘要草稿", "workshop"),
        "/api/v1/fs/list" => ("目录列举", "fs"),
        "/api/v1/fs/read" => ("文件读取", "fs"),
        "/api/v1/fs/write" => ("提案提交（/proposals 唯一可写）", "fs"),
        "/api/v1/fs/proposals" => ("提案列表", "fs"),
        "/api/v1/fs/proposals/{proposal_id}" => ("提案详情", "fs"),
        "/api/v1/fs/proposals/{proposal_id}/approve" => ("批准提案", "fs"),
        "/api/v1/fs/proposals/{proposal_id}/reject" => ("拒绝提案", "fs"),
        "/api/v1/mcp" => ("MCP JSON-RPC 入口", "mcp"),
        "/api/v1/workbench/shelves" => ("第三大脑书架分组与互证统计", "workbench"),
        "/api/v1/workbench/immune" => ("免疫账本统计与最近事件", "workbench"),
        "/api/v1/workbench/inquiries" => ("求知盲区队列（查询/手动提交）", "workbench"),
        "/api/v1/workbench/skills" => ("技能锻造程序列表", "workbench"),
        "/api/v1/workbench/skill-runs" => ("技能沙箱/影子/调用运行记录", "workbench"),
        "/api/v1/skills/register" => ("登记草稿程序技能（Admin）", "skills"),
        "/api/v1/skills/replay" => ("运行技能沙箱回放测试", "skills"),
        "/api/v1/skills/shadow" => ("运行技能影子对比", "skills"),
        "/api/v1/skills/promote" => ("审批晋升编译技能（Admin）", "skills"),
        "/api/v1/skills/invoke" => ("受控调用编译技能", "skills"),
        "/api/v1/learning/run" => ("运行互证学习与求知周期（Admin）", "workbench"),
        "/api/v1/workbench/timeline" => ("知识修订时间线与认知依赖", "workbench"),
        "/api/v1/workbench/blast-radius" => ("依赖定位器影响面查询", "workbench"),
        _ => ("未归类端点", "misc"),
    }
}

/// GET 查询参数说明（静态路径上的 query 参数不写进路径段）。
fn query_params_for(path: &str) -> Vec<Value> {
    match path {
        "/api/v1/workbench/inquiries" => vec![serde_json::json!({
            "name": "status", "in": "query", "required": false,
            "schema": {"type": "string", "enum": ["open", "researching", "resolved", "unresolved_no_source"]}
        })],
        "/api/v1/workbench/timeline" => vec![serde_json::json!({
            "name": "knowledge_id", "in": "query", "required": true,
            "schema": {"type": "string"}
        })],
        "/api/v1/workbench/blast-radius" => vec![serde_json::json!({
            "name": "locator", "in": "query", "required": true,
            "schema": {"type": "string"}
        })],
        _ => Vec::new(),
    }
}

/// 精写请求体 schema：只对契约稳定的端点；其余 POST/PUT 标通用 object。
fn request_schema(path: &str) -> Value {
    match path {
        "/api/v1/search" => serde_json::json!({
            "type": "object", "required": ["query"],
            "properties": {
                "query": {"type": "string"}, "limit": {"type": "integer", "default": 10},
                "memory_scope": {
                    "type": "object",
                    "properties": {
                        "scope_type": {"type": "string", "enum": ["global", "harness", "agent", "session", "project"]},
                        "scope_id": {"type": "string"}
                    },
                    "required": ["scope_type", "scope_id"]
                }
            }
        }),
        "/api/v1/search/{operation_id}/exposed" => serde_json::json!({
            "type": "object", "required": ["knowledge_ids"],
            "properties": {
                "knowledge_ids": {"type": "array", "items": {"type": "string"}},
                "occurred_at": {"type": "string"}
            }
        }),
        "/api/v1/memory/{knowledge_id}/review" => serde_json::json!({
            "type": "object", "required": ["quality", "harness_id"],
            "properties": {
                "quality": {"type": "integer", "minimum": 0, "maximum": 5},
                "harness_id": {"type": "string"},
                "importance": {"type": "number"},
                "event_id": {"type": "string"},
                "occurred_at": {"type": "string"},
                "memory_scope": {
                    "type": "object",
                    "properties": {
                        "scope_type": {"type": "string", "enum": ["global", "harness", "agent", "session", "project"]},
                        "scope_id": {"type": "string"}
                    },
                    "required": ["scope_type", "scope_id"]
                }
            }
        }),
        "/api/v1/memory/{knowledge_id}/recall" => serde_json::json!({
            "type": "object", "required": ["action", "scope", "event_id"],
            "properties": {
                "action": {"type": "string", "enum": ["retire", "restore", "dormant", "resume"]},
                "scope": {
                    "type": "object",
                    "properties": {
                        "scope_type": {"type": "string", "enum": ["global", "harness", "agent", "session", "project"]},
                        "scope_id": {"type": "string"}
                    },
                    "required": ["scope_type", "scope_id"]
                },
                "event_id": {"type": "string"},
                "occurred_at": {"type": "string"}
            }
        }),
        "/api/v1/memory/decay" => serde_json::json!({
            "type": "object", "required": ["scope"],
            "properties": {
                "scope": {
                    "type": "object",
                    "properties": {
                        "scope_type": {"type": "string", "enum": ["global", "harness", "agent", "session", "project"]},
                        "scope_id": {"type": "string"}
                    },
                    "required": ["scope_type", "scope_id"]
                },
                "cooling_after_days": {"type": "integer", "minimum": 1},
                "dormant_after_days": {"type": "integer"},
                "max_batch": {"type": "integer", "minimum": 1, "default": 200},
                "dry_run": {"type": "boolean", "default": true}
            }
        }),
        "/api/v1/recall" => serde_json::json!({
            "type": "object", "required": ["query"],
            "properties": {
                "query": {"type": "string"}, "limit": {"type": "integer"},
                "memory_limit": {"type": "integer"}, "max_context_chars": {"type": "integer"}
            }
        }),
        "/api/v1/memory/inject" => serde_json::json!({
            "type": "object", "required": ["prompt"],
            "properties": {
                "prompt": {"type": "string"},
                "max_chars": {"type": "integer", "default": 1200},
                "memory_limit": {"type": "integer", "default": 3},
                "due_limit": {"type": "integer", "default": 2},
                "allowlist": {"type": "array", "items": {"type": "string"}},
                "exclude": {"type": "array", "items": {"type": "string"},
                    "description": "本轮不再注入的 id（同会话最近注入项），排除后让位次优候选"},
                "memory_scope": {
                    "type": "object",
                    "properties": {
                        "scope_type": {"type": "string", "enum": ["global", "harness", "agent", "session", "project"]},
                        "scope_id": {"type": "string"}
                    },
                    "required": ["scope_type", "scope_id"]
                },
                "session_id": {"type": "string", "description": "session scope 必须与该 session_id 精确匹配"}
            }
        }),
        "/api/v1/agent/context" => serde_json::json!({
            "type": "object", "required": ["prompt", "agent_id"],
            "properties": {
                "prompt": {"type": "string"}, "agent_id": {"type": "string"},
                "session_id": {"type": "string"},
                "task_type": {"type": "string", "enum": ["question", "task", "reference"]},
                "budget": {"type": "integer"}
            }
        }),
        "/api/v1/agent/learn" => serde_json::json!({
            "type": "object",
            "required": ["agent_id", "task", "outcome", "action", "result"],
            "properties": {
                "agent_id": {"type": "string"}, "session_id": {"type": "string"},
                "task": {"type": "string"},
                "outcome": {"type": "string", "enum": ["success", "failure", "corrected", "neutral"]},
                "action": {"type": "string"}, "result": {"type": "string"},
                "user_correction": {"type": "string"}
            }
        }),
        "/api/v1/recall/pooled" => serde_json::json!({
            "type": "object", "required": ["query"],
            "properties": {
                "query": {"type": "string"},
                "pools": {"type": "array", "items": {"type": "string", "enum": ["fact", "procedure", "policy_pref", "failure"]}},
                "limit": {"type": "integer"}
            }
        }),
        "/api/v1/guard/check" => serde_json::json!({
            "type": "object", "required": ["tool_name"],
            "properties": {
                "tool_name": {"type": "string"},
                "args": {"type": "object"},
                "session_id": {"type": "string"},
                "param_sources": {"type": "object", "additionalProperties": {"type": "string"}},
                "scope": {
                    "type": "object",
                    "properties": {
                        "scope_type": {"type": "string", "enum": ["global", "harness", "agent", "session", "project"]},
                        "scope_id": {"type": "string"}
                    },
                    "required": ["scope_type", "scope_id"]
                },
                "extra_rules": {"type": "array", "items": {"type": "object"}}
            }
        }),
        "/api/v1/workbench/inquiries" => serde_json::json!({
            "type": "object", "required": ["query"],
            "properties": {"query": {"type": "string", "minLength": 2, "maxLength": 500}}
        }),
        "/api/v1/skills/register" => serde_json::json!({
            "type": "object", "required": ["title", "code_python"],
            "properties": {
                "title": {"type": "string"},
                "trigger_signals": {"type": "array", "items": {"type": "string"}},
                "code_python": {"type": "string"},
                "param_schema": {"type": "object"},
                "cases": {
                    "type": "array",
                    "items": {
                        "type": "object", "required": ["kind", "input"],
                        "properties": {
                            "kind": {"type": "string", "enum": ["train", "holdout", "edge"]},
                            "input": {},
                            "expected": {}
                        }
                    }
                }
            }
        }),
        "/api/v1/skills/replay" => serde_json::json!({
            "type": "object", "required": ["procedure_id"],
            "properties": {"procedure_id": {"type": "string"}}
        }),
        "/api/v1/skills/shadow" => serde_json::json!({
            "type": "object", "required": ["procedure_id", "params", "expected_output"],
            "properties": {
                "procedure_id": {"type": "string"},
                "params": {"type": "object"},
                "expected_output": {}
            }
        }),
        "/api/v1/skills/promote" => serde_json::json!({
            "type": "object", "required": ["procedure_id", "approved_by"],
            "properties": {
                "procedure_id": {"type": "string"},
                "approved_by": {"type": "string"}
            }
        }),
        "/api/v1/skills/invoke" => serde_json::json!({
            "type": "object", "required": ["procedure_id", "params"],
            "properties": {
                "procedure_id": {"type": "string"},
                "params": {"type": "object"}
            }
        }),
        "/api/v1/learning/run" => serde_json::json!({
            "type": "object",
            "properties": {
                "max_pairs": {"type": "integer", "minimum": 1},
                "max_llm_calls": {"type": "integer", "minimum": 0},
                "run_curiosity": {"type": "boolean", "default": true}
            }
        }),
        _ => serde_json::json!({"type": "object"}),
    }
}

/// 组装完整 spec。每次请求重新生成：97 条路径的拼装是微秒级，不值得缓存。
pub(crate) fn spec() -> Value {
    let mut paths = serde_json::Map::new();
    for (path, methods) in source_routes() {
        let (summary, tag) = doc_for(&path);
        let mut params = path_params(&path);
        params.extend(query_params_for(&path));
        let mut item = serde_json::Map::new();
        for method in methods {
            let mut operation = serde_json::json!({
                "summary": summary,
                "tags": [tag],
                "responses": {
                    "200": {"description": "成功"},
                    "400": {"$ref": "#/components/responses/BadRequest"},
                    "401": {"$ref": "#/components/responses/Unauthorized"},
                    "403": {"$ref": "#/components/responses/Forbidden"},
                    "404": {"$ref": "#/components/responses/NotFound"},
                    "500": {"$ref": "#/components/responses/InternalError"},
                },
            });
            if !params.is_empty() {
                operation["parameters"] = Value::Array(params.clone());
            }
            if method != "get" && method != "delete" {
                operation["requestBody"] = serde_json::json!({
                    "content": {"application/json": {"schema": request_schema(&path)}}
                });
            }
            item.insert(method, operation);
        }
        paths.insert(path, Value::Object(item));
    }
    serde_json::json!({
        "openapi": "3.0.3",
        "info": {
            "title": "GS Wiki API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Local-first knowledge graph with 3D Gaussian Splatting visualization",
        },
        "paths": Value::Object(paths),
        "components": {
            "securitySchemes": {
                "bearerAuth": {
                    "type": "http", "scheme": "bearer",
                    "description": "owner token（~/.gswiki/owner.token）",
                },
                "sessionCookie": {
                    "type": "apiKey", "in": "cookie", "name": "gswiki_session",
                    "description": "浏览器会话（POST /api/v1/session 签发）",
                },
            },
            "responses": {
                "BadRequest": {"description": "参数错误"},
                "Unauthorized": {"description": "未认证（缺 token 或会话）"},
                "Forbidden": {"description": "已认证但权限不足"},
                "NotFound": {"description": "对象不存在"},
                "InternalError": {"description": "服务内部错误"},
            },
        },
        "security": [{"bearerAuth": []}, {"sessionCookie": []}],
    })
}

pub(super) async fn openapi_spec() -> Json<Value> {
    Json(spec())
}

#[cfg(test)]
mod tests {
    /// spec 的路径与方法集合必须等于路由表声明，一条不多一条不少。
    #[test]
    fn spec_matches_router_source() {
        let routes = super::source_routes();
        assert_eq!(routes.len(), 116, "route count drifted");
        let spec = super::spec();
        let paths = spec["paths"].as_object().unwrap();
        assert_eq!(paths.len(), routes.len());
        for (path, methods) in &routes {
            let item = paths
                .get(path)
                .unwrap_or_else(|| panic!("{path} missing from spec"));
            for method in methods {
                assert!(
                    item.get(method).is_some(),
                    "{path} missing method {method} in spec"
                );
            }
            for declared in item.as_object().unwrap().keys() {
                assert!(
                    methods.contains(declared),
                    "{path} has extra method {declared} in spec"
                );
            }
        }
    }

    /// M5 工作台新增 13 条路径必须全部进入 spec，方法集合与真实 Router 声明严格一致。
    #[test]
    fn workbench_paths_are_present_with_exact_methods_and_schemas() {
        let spec = super::spec();
        let paths = spec["paths"].as_object().unwrap();
        let expected = [
            ("/api/v1/workbench/shelves", &["get"][..]),
            ("/api/v1/workbench/immune", &["get"][..]),
            ("/api/v1/workbench/inquiries", &["get", "post"][..]),
            ("/api/v1/workbench/skills", &["get"][..]),
            ("/api/v1/workbench/skill-runs", &["get"][..]),
            ("/api/v1/skills/register", &["post"][..]),
            ("/api/v1/skills/replay", &["post"][..]),
            ("/api/v1/skills/shadow", &["post"][..]),
            ("/api/v1/skills/promote", &["post"][..]),
            ("/api/v1/skills/invoke", &["post"][..]),
            ("/api/v1/learning/run", &["post"][..]),
            ("/api/v1/workbench/timeline", &["get"][..]),
            ("/api/v1/workbench/blast-radius", &["get"][..]),
        ];
        for (path, methods) in expected {
            let item = paths
                .get(path)
                .unwrap_or_else(|| panic!("{path} missing from openapi paths"));
            let mut actual: Vec<&str> = item
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            actual.sort_unstable();
            let mut wanted = methods.to_vec();
            wanted.sort_unstable();
            assert_eq!(actual, wanted, "method set mismatch for {path}");
            for method in methods {
                let summary = item[*method]["summary"].as_str().unwrap_or("");
                assert_ne!(summary, "未归类端点");
            }
            if methods.contains(&"post") {
                let props = &item["post"]["requestBody"]["content"]["application/json"]["schema"]
                    ["properties"];
                assert!(props.is_object(), "{path} lacks explicit request schema");
            }
        }
    }

    /// InjectRequest 的全字段样本。**刻意不用 `..` 更新语法**：
    /// 新增字段时这里是编译错误（missing field in initializer），
    /// 编译器强制每个加字段的人来到这个函数；补完构造器后，
    /// 下面的双向比对测试会接着要求同步手写 spec。
    /// 字段列表因此不再需要人工记忆维护。
    fn inject_request_all_fields() -> gswiki_engine::memory_inject::InjectRequest {
        gswiki_engine::memory_inject::InjectRequest {
            prompt: "样例查询".into(),
            max_chars: Some(1200),
            memory_limit: Some(3),
            due_limit: Some(2),
            allowlist: Some(vec!["kno_a".into()]),
            exclude: Some(vec!["kno_b".into()]),
            memory_scope: Some(gswiki_engine::memory_event::MemoryScope {
                scope_type: gswiki_engine::memory_event::MemoryScopeType::Harness,
                scope_id: "dsh".into(),
            }),
            session_id: Some("sess_sample".into()),
        }
    }

    /// 手写 spec 与结构体的双向一致性：
    /// 序列化全字段样本得到「实现真实拥有的线字段集」（Option 全 Some，无一遗漏），
    /// 实现有的 spec 必须声明，spec 声明的实现必须存在——两个方向都锁死。
    #[test]
    fn inject_schema_matches_serialized_wire_fields() {
        let spec = super::spec();
        let props = spec["paths"]["/api/v1/memory/inject"]["post"]["requestBody"]["content"]
            ["application/json"]["schema"]["properties"]
            .as_object()
            .unwrap();
        let wire = serde_json::to_value(inject_request_all_fields())
            .unwrap()
            .as_object()
            .unwrap()
            .clone();
        for field in wire.keys() {
            assert!(
                props.contains_key(field),
                "InjectRequest.{field} 存在于实现但缺失于 spec；请同步 openapi.rs 的 inject schema"
            );
        }
        for field in props.keys() {
            assert!(
                wire.contains_key(field),
                "spec 声明了 {field} 但 InjectRequest 没有此字段（虚构契约）"
            );
        }
    }

    /// 每条 operation 都要有摘要与标签，未归类的兜底文案不允许出现在正式 spec 里。
    #[test]
    fn every_operation_is_documented() {
        let spec = super::spec();
        for (path, item) in spec["paths"].as_object().unwrap() {
            for (method, operation) in item.as_object().unwrap() {
                let summary = operation["summary"].as_str().unwrap();
                assert!(!summary.is_empty(), "{method} {path} lacks summary");
                assert_ne!(summary, "未归类端点", "{method} {path} not in doc table");
                assert!(
                    !operation["tags"].as_array().unwrap().is_empty(),
                    "{method} {path} lacks tag"
                );
            }
        }
    }
}
