//! 请求延迟与错误的进程内观测。
//!
//! 每条路由保留最近 1024 个样本的环形缓冲，读取时算 p50/p95。
//! 告警思想继承自已删除的 self_iteration：指标不告警等于没采集，
//! p95 越过阈值的路由在 /health/metrics 的 alerts 数组里显式点名。
//! 进程内实现，重启清零——长期趋势由外部监控系统抓取本端点自行沉淀。

use super::*;
use std::sync::{Mutex, OnceLock};

const MAX_SAMPLES: usize = 1024;
/// 常规路由（30 秒超时预算）：p95 超过即告警。
const WARN_MS: u64 = 500;
const CRIT_MS: u64 = 2_000;
/// 长预算路由（eval/fs/agent.run，60 秒超时）阈值同比放宽。
const LONG_WARN_MS: u64 = 10_000;
const LONG_CRIT_MS: u64 = 55_000;
const LONG_ROUTE_PREFIXES: &[&str] = &[
    "/api/v1/eval/",
    "/api/v1/fs/",
    "/api/v1/agent/run",
    "/api/v1/agent/organize",
    "/api/v1/integrity/rebuild",
];

#[derive(Default)]
struct RouteStats {
    count: u64,
    errors: u64,
    samples: std::collections::VecDeque<u64>,
}

static ROUTES: OnceLock<Mutex<BTreeMap<String, RouteStats>>> = OnceLock::new();

fn registry() -> &'static Mutex<BTreeMap<String, RouteStats>> {
    ROUTES.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn is_long_route(path: &str) -> bool {
    LONG_ROUTE_PREFIXES
        .iter()
        .any(|prefix| path.starts_with(prefix))
}

pub(super) fn record(path: &str, status: u16, elapsed: Duration) {
    let ms = elapsed.as_millis() as u64;
    let mut guard = match registry().lock() {
        Ok(guard) => guard,
        // 毒化的锁不该让请求失败；观测是副产品。
        Err(_) => return,
    };
    let stats = guard.entry(path.to_owned()).or_default();
    stats.count += 1;
    if status >= 400 {
        stats.errors += 1;
    }
    if stats.samples.len() == MAX_SAMPLES {
        stats.samples.pop_front();
    }
    stats.samples.push_back(ms);
}

fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let index = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

/// axum 中间件：按路由模板计时并记录状态码。
///
/// 路由模板取自 MatchedPath（如 `/api/v1/fs/proposals/{id}`），
/// 拿不到时统一归 `/other`——原始 URI 进 map 会把 ID 变成高基数 key。
pub(super) async fn latency_metrics(request: Request, next: Next) -> Response {
    let label = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|matched| matched.as_str().to_owned())
        .unwrap_or_else(|| "/other".to_owned());
    let start = std::time::Instant::now();
    let response = next.run(request).await;
    record(&label, response.status().as_u16(), start.elapsed());
    response
}

pub(super) fn snapshot() -> Value {
    let guard = match registry().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let mut routes = Vec::new();
    let mut alerts = Vec::new();
    for (path, stats) in guard.iter() {
        let mut samples: Vec<u64> = stats.samples.iter().copied().collect();
        samples.sort_unstable();
        let sum: u64 = samples.iter().sum();
        let avg = if samples.is_empty() {
            0
        } else {
            sum / samples.len() as u64
        };
        let p50 = percentile(&samples, 0.50);
        let p95 = percentile(&samples, 0.95);
        let max = samples.last().copied().unwrap_or(0);
        routes.push(json!({
            "route": path,
            "count": stats.count,
            "errors": stats.errors,
            "avg_ms": avg,
            "p50_ms": p50,
            "p95_ms": p95,
            "max_ms": max,
        }));
        let (warn, crit) = if is_long_route(path) {
            (LONG_WARN_MS, LONG_CRIT_MS)
        } else {
            (WARN_MS, CRIT_MS)
        };
        if samples.len() >= 8 && p95 > warn {
            alerts.push(json!({
                "route": path,
                "severity": if p95 > crit { "critical" } else { "warning" },
                "p95_ms": p95,
                "threshold_ms": if p95 > crit { crit } else { warn },
            }));
        }
    }
    json!({ "routes": routes, "alerts": alerts })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reset() {
        registry().lock().unwrap().clear();
    }

    // 三个场景共用一个测试函数：注册表是全局静态量，
    // 并行测试会互相污染样本（count 对不上），串行化保证确定性。
    #[test]
    fn percentiles_alerts_and_budgets() {
        reset();
        // 场景一：p50/p95/max 与 critical 告警。
        for _ in 0..9 {
            record("/api/v1/search", 200, Duration::from_millis(10));
        }
        record("/api/v1/search", 500, Duration::from_millis(3_000));
        let snap = snapshot();
        let routes = snap["routes"].as_array().unwrap();
        let route = routes
            .iter()
            .find(|r| r["route"] == "/api/v1/search")
            .unwrap();
        assert_eq!(route["count"], 10);
        assert_eq!(route["errors"], 1);
        assert_eq!(route["max_ms"], 3_000);
        // p95 落在 3000ms 样本上，越过 crit 阈值 → critical 告警。
        let alerts = snap["alerts"].as_array().unwrap();
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0]["severity"], "critical");

        // 场景二：长预算路由用放宽的阈值，3000ms 不告警。
        reset();
        for _ in 0..10 {
            record("/api/v1/eval/run", 200, Duration::from_millis(3_000));
        }
        assert!(snapshot()["alerts"].as_array().unwrap().is_empty());

        // 场景三：样本太少时 p95 不可靠，不告警（避免冷启动误报）。
        reset();
        for _ in 0..3 {
            record("/api/v1/search", 200, Duration::from_millis(9_999));
        }
        assert!(snapshot()["alerts"].as_array().unwrap().is_empty());
        reset();
    }
}
