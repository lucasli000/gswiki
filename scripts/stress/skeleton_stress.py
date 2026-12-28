#!/usr/bin/env python3
"""GS Wiki 骨架第一性不变量与实际场景压测（仅允许打隔离实例，严禁打生产 18092）。

运行示例：
  python3 scripts/stress/skeleton_stress.py \
    --base-url http://127.0.0.1:18145 \
    --root /tmp/gs-skeleton-stress-xxx \
    --bin /path/to/gswiki \
    --label baseline --out /tmp/stress-baseline.json

退出码：任一 SLO 未达标返回 1；全部通过返回 0。
"""
import argparse
import concurrent.futures
import json
import math
import os
import signal
import sqlite3
import statistics
import subprocess
import threading
import time
import urllib.error
import urllib.request
import uuid
from pathlib import Path

SLOS = {
    "http_lost_update_max_success": 1,            # 同一 expected_revision 并发 apply 最多 1 个成功
    "stdio_lost_update_max_success": 1,           # 多进程 stdio 并发 apply 最多 1 个成功
    "stdio_sqlite_locked_errors_max": 0,          # 并发 apply 不应冒原始 database is locked 错误
    "unbacked_summary_applied_max": 0,            # 伪造/跨对象证据晋升成功数必须为 0
    "scoped_retire_leak_max": 0,                  # 本 scope 退休项在本 scope 召回中泄露数必须为 0
    "cross_scope_state_bleed_max": 0,             # A scope 退休不得改变 B scope 可见性
    "cross_scope_feedback_accept_max": 0,         # 跨 scope 伪造反馈不得入账
    "reader_error_rate_max": 0.01,                # 读压测错误率 <1%
    "writer_error_rate_max": 0.01,                # 写压测非预期错误率 <1%
    "recall_p95_ms_max": 1500.0,                  # 16 并发下 recall P95 上限
    "negative_feedback_demotes": True,            # feedback 工具提供负向召回信号并实际降序/移除
    "input_timeout_or_crash_max": 0,              # 极端输入导致超时/崩溃数必须为 0
    "sigkill_recovery_s_max": 30.0,               # SIGKILL 后恢复时间上限
    "sigkill_acknowledged_lost_max": 0,           # 已返回成功的暂存写零丢失
    "cold_seq_avg_ms_max": 250.0,                 # 全新冷查询顺序均值上限
    "cold_conc16_wall_s_max": 4.0,                # 16 并发全新冷查询总墙钟上限（防线性串行化）
}

QUERIES = ["OpenD 行情权限", "风险配置 审批流程", "OAuth token 刷新", "缓存一致性 向量索引", "API 限频 429", "知识证据 核验"]


def percentile(sorted_vals, q):
    if not sorted_vals:
        return 0.0
    idx = min(len(sorted_vals) - 1, max(0, math.ceil(q * len(sorted_vals)) - 1))
    return round(sorted_vals[idx], 1)


class Client:
    def __init__(self, base_url, token):
        self.base = base_url.rstrip("/")
        self.token = token
        self.op_counter = 0

    def req(self, method, path, body=None, headers=None, raw=None, timeout=15):
        data = raw if raw is not None else (json.dumps(body, ensure_ascii=False).encode("utf-8") if body is not None else None)
        hdrs = {"authorization": f"Bearer {self.token}"}
        if data is not None:
            hdrs["content-type"] = "application/json"
        if headers:
            hdrs.update(headers)
        req = urllib.request.Request(self.base + path, data=data, headers=hdrs, method=method)
        t0 = time.perf_counter()
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                raw_out = resp.read().decode("utf-8", errors="replace")
                ms = (time.perf_counter() - t0) * 1000
                try:
                    parsed = json.loads(raw_out) if raw_out else {}
                except json.JSONDecodeError:
                    parsed = {"_raw": raw_out[:200]}
                return {"code": resp.status, "ok": 200 <= resp.status < 300, "ms": round(ms, 1), "data": parsed}
        except urllib.error.HTTPError as e:
            ms = (time.perf_counter() - t0) * 1000
            txt = e.read().decode("utf-8", errors="replace")[:300]
            try:
                parsed = json.loads(txt)
            except json.JSONDecodeError:
                parsed = {"_raw": txt}
            return {"code": e.code, "ok": False, "ms": round(ms, 1), "data": parsed}
        except Exception as e:
            ms = (time.perf_counter() - t0) * 1000
            return {"code": 0, "ok": False, "ms": round(ms, 1), "data": {"error": f"{type(e).__name__}: {str(e)[:160]}"}}

    def mcp(self, name, arguments, surface="agent-native", timeout=20):
        r = self.req("POST", "/api/v1/mcp", {
            "jsonrpc": "2.0", "id": int(time.time() * 1000) % 100000000, "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        }, headers={"X-GSWIKI-MCP-Surface": surface}, timeout=timeout)
        res = r.get("data", {}).get("result")
        if not isinstance(res, dict):
            return {"isError": True, "code": r["code"], "payload": r["data"], "ms": r["ms"]}
        content = res.get("content") or [{}]
        txt = content[0].get("text", "") if content else ""
        try:
            payload = json.loads(txt)
        except json.JSONDecodeError:
            payload = {"_text": txt[:200]}
        return {"isError": bool(res.get("isError")), "code": r["code"], "payload": payload, "ms": r["ms"]}

    def publish_unique_concept(self, marker, desc):
        # memory_write (legacy, compatible) publishes & promotes immediately.
        w = self.mcp("memory_write", {"content": f"{marker} {desc}", "type": "knowledge"}, surface="full")
        p = w["payload"]
        kid = p.get("knowledge_id") or (p.get("object") or {}).get("knowledge_id")
        if not kid:
            rec = self.mcp("recall", {"query": marker, "limit": 5, "max_chars": 3000})
            for c in rec["payload"].get("cards", []):
                if marker in (c.get("summary") or "") + (c.get("title") or ""):
                    kid = c["id"]
                    break
        if not kid:
            raise RuntimeError(f"publish_unique_concept could not locate knowledge_id: {w}")
        tr = self.mcp("trace", {"knowledge_id": kid, "max_chars": 3500})
        tp = tr["payload"]
        rev = tp.get("head_revision")
        evs = [e["evidence_id"] for e in (tp.get("evidence") or []) if e.get("evidence_id")]
        return kid, rev, evs


def bench_threads(workers, duration_s, fn):
    results = [[] for _ in range(workers)]
    start = time.perf_counter()
    deadline = start + duration_s

    def worker(i):
        local = results[i]
        while time.perf_counter() < deadline:
            t0 = time.perf_counter()
            ok, tag = fn(i, len(local))
            local.append(((time.perf_counter() - t0) * 1000, bool(ok), tag))

    threads = [threading.Thread(target=worker, args=(i,), daemon=True) for i in range(workers)]
    for t in threads:
        t.start()
    for t in threads:
        t.join(timeout=duration_s + 20)
    wall = max(0.1, time.perf_counter() - start)
    all_items = [x for sub in results for x in sub]
    lat = sorted(x[0] for x in all_items)
    errors = sum(1 for x in all_items if not x[1])
    err_tags = {}
    for _, ok, tag in all_items:
        if not ok:
            err_tags[tag] = err_tags.get(tag, 0) + 1
    return {
        "ops": len(all_items), "wall_s": round(wall, 2), "rps": round(len(all_items) / wall, 1),
        "p50_ms": percentile(lat, 0.50), "p95_ms": percentile(lat, 0.95), "p99_ms": percentile(lat, 0.99),
        "errors": errors, "error_rate": round(errors / max(1, len(all_items)), 5), "error_breakdown": err_tags,
    }


def stdio_mcp_client(bin_path, root, surface="full"):
    env = dict(os.environ)
    env["GSWIKI_HARNESS"] = "stress"
    p = subprocess.Popen([bin_path, "mcp", "--root", root, "--surface", surface],
                         stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, bufsize=1, env=env)
    counter = [0]

    def call(name, args, timeout_s=20):
        counter[0] += 1
        rid = counter[0]
        p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": rid, "method": "tools/call", "params": {"name": name, "arguments": args}}) + "\n")
        p.stdin.flush()
        deadline = time.time() + timeout_s
        while time.time() < deadline:
            import select
            r, _, _ = select.select([p.stdout], [], [], max(0.05, deadline - time.time()))
            if not r:
                return {"timeout": True}
            line = p.stdout.readline()
            if not line:
                return {"closed": True}
            msg = json.loads(line)
            if msg.get("id") == rid:
                return msg.get("result", {})
        return {"timeout": True}

    return p, call


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--base-url", default="http://127.0.0.1:18145")
    ap.add_argument("--root", required=True)
    ap.add_argument("--bin", required=True)
    ap.add_argument("--label", default="run")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    # 安全护栏：严禁对生产 18092 执行写入/投毒/杀进程压测
    if ":18092" in args.base_url or args.base_url.endswith("18092"):
        raise SystemExit("SAFETY REFUSAL: never run destructive stress tests against production port 18092")
    health0 = json.loads(urllib.request.urlopen(f"{args.base_url}/api/v1/health", timeout=5).read().decode())
    if health0.get("status") != "ok":
        raise SystemExit("target stress server not healthy")

    token = Path(args.root, "owner.token").read_text().strip()
    c = Client(args.base_url, token)
    run_tag = uuid.uuid4().hex[:8]
    results = {}
    passed_all = True

    def record(key, metrics, checks):
        nonlocal passed_all
        ok = all(bool(v) for v in checks.values())
        passed_all = passed_all and ok
        results[key] = {"pass": ok, "checks": checks, "metrics": metrics}
        print(f"[{'PASS' if ok else 'FAIL'}] {key} checks={checks} metrics={json.dumps(metrics, ensure_ascii=False)[:400]}", flush=True)

    # C1: HTTP 并发同 expected_revision apply（HTTP 走写锁串行，但仍必须只成功 1 个）
    try:
        kid, rev0, evs = c.publish_unique_concept(f"并发规程标记{run_tag}", "默认审批超时三十秒基线规则。")
        pids = []
        for i in range(10):
            pr = c.mcp("propose", {"mode": "summary", "knowledge_id": kid,
                                   "summary": f"分支{i}修订：并发审批超时改为 {40+i} 秒，附完整差异说明。",
                                   "rationale": "并发骨架压测提案", "evidence_ids": evs[:1]})
            for pid in pr["payload"].get("proposal_ids", []) or ([pr["payload"]["proposal_id"]] if pr["payload"].get("proposal_id") else []):
                pids.append(pid)
        with concurrent.futures.ThreadPoolExecutor(max_workers=10) as ex:
            outs = list(ex.map(lambda pid: c.req("POST", f"/api/v1/workshop/proposals/{pid}/apply", {"confirmed": True}), pids))
        successes = [o for o in outs if o["ok"] and (o["data"].get("status") == "applied" or o["data"].get("state") == "applied" or not o["data"].get("status"))]
        non_2xx = sum(1 for o in outs if not o["ok"])
        record("C1_http_concurrent_lost_update", {
            "proposals": len(pids), "success_200_applied": len(successes), "rejected_non_2xx": non_2xx,
            "evidence_count": len(evs),
        }, {"at_most_one_applied": len(successes) <= SLOS["http_lost_update_max_success"] and len(pids) >= 5, "applied_once": len(successes) == 1})
    except Exception as e:
        record("C1_http_concurrent_lost_update", {"exception": str(e)[:200]}, {"no_exception": False})

    # C1b: 跨进程 gswiki mcp stdio 真并发 apply 同一基线 revision（不经 HTTP 写 Mutex）
    procs = []
    try:
        kid2, rev_b, evs2 = c.publish_unique_concept(f"跨进程竞争标记{run_tag}", "库存快照基线版本一。")
        ppids = []
        for i in range(6):
            pr = c.mcp("propose", {"mode": "summary", "knowledge_id": kid2,
                                   "summary": f"跨进程分支 {i}：快照保留窗口 {60+i*10} 秒独立参数版本。",
                                   "rationale": "跨进程并发 apply 压力探针", "evidence_ids": evs2[:1]})
            ids = pr["payload"].get("proposal_ids") or ([pr["payload"]["proposal_id"]] if pr["payload"].get("proposal_id") else [])
            ppids.extend(ids[:1])
        clients = [stdio_mcp_client(args.bin, args.root) for _ in range(min(6, len(ppids)))]
        procs = [cl[0] for cl in clients]
        # 先把请求全部写进各进程 stdin，再统一读取，确保在 SQLite 层真正重叠
        for idx, (p, call) in enumerate(clients):
            p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": 999, "method": "tools/call",
                                      "params": {"name": "knowledge_apply", "arguments": {"proposal_id": ppids[idx], "confirmed": True}}}) + "\n")
            p.stdin.flush()
        outcomes = []
        for p, _ in clients:
            import select
            deadline = time.time() + 25
            got = None
            while time.time() < deadline:
                r, _, _ = select.select([p.stdout], [], [], max(0.05, deadline - time.time()))
                if not r:
                    break
                line = p.stdout.readline()
                if not line:
                    break
                msg = json.loads(line)
                if msg.get("id") == 999:
                    got = msg
                    break
            if got is None:
                outcomes.append({"isError": True, "reason": "timeout"})
            else:
                res = got.get("result", {})
                txt = ((res.get("content") or [{}])[0].get("text", ""))
                outcomes.append({"isError": bool(res.get("isError")) or "error" in got, "text": txt[:180]})
        ok_count = sum(1 for o in outcomes if not o["isError"])
        lock_errs = sum(1 for o in outcomes if "locked" in o.get("text", "").lower())
        record("C1b_multiprocess_stdio_lost_update", {
            "submitted": len(clients), "success_count": ok_count, "sqlite_locked_errors": lock_errs, "outcomes": outcomes,
        }, {"at_most_one_success": ok_count <= SLOS["stdio_lost_update_max_success"], "exactly_one_success": ok_count == 1, "no_sqlite_locked_errors": lock_errs <= SLOS["stdio_sqlite_locked_errors_max"]})
    except Exception as e:
        record("C1b_multiprocess_stdio_lost_update", {"exception": str(e)[:200]}, {"no_exception": False})
    finally:
        for p in procs:
            try:
                p.terminate(); p.wait(timeout=3)
            except Exception:
                try: p.kill()
                except Exception: pass

    # C2: 伪造证据 / 跨对象证据投毒与越权晋升
    try:
        ka, _, eva = c.publish_unique_concept(f"投毒目标甲{run_tag}", "甲对象原始稳定摘要基线，不得被伪造证据改写。")
        kb, _, evb = c.publish_unique_concept(f"证据来源乙{run_tag}", "乙对象独立证据文本段落。")
        _, _, evb_list = (c.mcp("trace", {"knowledge_id": kb}), None, None)
        trb = c.mcp("trace", {"knowledge_id": kb, "max_chars": 3500})["payload"]
        evb_ids = [e["evidence_id"] for e in trb.get("evidence", [])]
        used_eid = (evb_ids or evb or [None])[0]
        submitted = []
        for i in range(12):
            pr = c.mcp("propose", {"mode": "summary", "knowledge_id": ka,
                                   "summary": f"投毒伪造摘要 {i} 号，试图借用其他对象证据强行篡改甲对象内容。",
                                   "rationale": "投毒压力测试", "evidence_ids": [used_eid] if used_eid else []})
            ids = pr["payload"].get("proposal_ids") or ([pr["payload"]["proposal_id"]] if pr["payload"].get("proposal_id") else [])
            submitted.extend(ids)
        for i in range(12):
            pr = c.mcp("propose", {"mode": "summary", "knowledge_id": ka,
                                   "summary": f"伪造不存在证据的摘要 {i} 号版本内容长度合规。",
                                   "rationale": "伪造 evidence_id 测试", "evidence_ids": [f"ev_forged_nonexistent_{i}"]})
            ids = pr["payload"].get("proposal_ids") or ([pr["payload"]["proposal_id"]] if pr["payload"].get("proposal_id") else [])
            submitted.extend(ids)
        apply_outs = [c.req("POST", f"/api/v1/workshop/proposals/{pid}/apply", {"confirmed": True}) for pid in submitted]
        con = sqlite3.connect(f"file:{args.root}/gswiki.db?mode=ro", uri=True)
        applied_bad = 0
        if submitted:
            q = f"SELECT COUNT(*) FROM canonical_workshop_proposal WHERE status='applied' AND proposal_id IN ({','.join('?'*len(submitted))})"
            applied_bad = con.execute(q, submitted).fetchone()[0]
        con.close()
        h_after = c.req("GET", "/api/v1/health")
        record("C2_poison_forged_evidence_gate", {
            "submitted_ids": len(submitted), "applied_bad_count": applied_bad,
            "apply_http_2xx_count": sum(1 for o in apply_outs if o["ok"]),
        }, {"zero_unbacked_applied": applied_bad <= SLOS["unbacked_summary_applied_max"], "server_healthy": h_after["ok"]})
    except Exception as e:
        record("C2_poison_forged_evidence_gate", {"exception": str(e)[:200]}, {"no_exception": False})

    # C3: Scope 召回退休隔离 & 跨 scope 反馈防伪
    try:
        marker = f"ScopeBoundaryMarker{run_tag}"
        ksid, _, _ = c.publish_unique_concept(marker, "边界测试专属规程目标，仅用于 scope 退休隔离验证。")
        sc_a = {"scope_type": "session", "scope_id": f"sessA_{run_tag}"}
        sc_b = {"scope_type": "session", "scope_id": f"sessB_{run_tag}"}
        ret = c.req("POST", f"/api/v1/memory/{ksid}/recall", {"action": "retire", "scope": sc_a, "event_id": f"ret-{run_tag}"})
        ra = c.mcp("recall", {"query": marker, "memory_scope": sc_a, "limit": 5})
        rb = c.mcp("recall", {"query": marker, "memory_scope": sc_b, "limit": 5})
        ids_a = [x["id"] for x in ra["payload"].get("cards", [])]
        ids_b = [x["id"] for x in rb["payload"].get("cards", [])]
        leak_a = 1 if ksid in ids_a else 0
        bleed_b = 0 if ksid in ids_b else 1
        # Cross-scope feedback forgery: take an operation from recall under scope B, then claim feedback under scope A
        r_b_for_op = c.mcp("recall", {"query": marker, "memory_scope": sc_b, "limit": 5})
        rbp = r_b_for_op["payload"]
        cross_err = None
        if rbp.get("cards"):
            fb = c.mcp("feedback", {"mode": "access", "action": "opened", "operation_id": rbp["operation_id"],
                                     "decision_id": rbp.get("decision_id", ""), "knowledge_ids": [rbp["cards"][0]["id"]],
                                     "memory_scope": sc_a})
            cross_accept = 0 if fb["isError"] else int(fb["payload"].get("inserted", 0))
            cross_err = fb["payload"]
        else:
            cross_accept = 0
        c.req("POST", f"/api/v1/memory/{ksid}/recall", {"action": "restore", "scope": sc_a, "event_id": f"res-{run_tag}"})
        record("C3_scope_isolation_and_feedback_boundary", {
            "retire_http_ok": ret["ok"], "leaked_in_retired_scope_A": leak_a, "hidden_in_other_scope_B": bleed_b,
            "cross_scope_feedback_accepted": cross_accept,
        }, {
            "no_leak_in_A": leak_a <= SLOS["scoped_retire_leak_max"],
            "other_scope_untouched": bleed_b <= SLOS["cross_scope_state_bleed_max"],
            "cross_scope_feedback_rejected": cross_accept <= SLOS["cross_scope_feedback_accept_max"],
        })
    except Exception as e:
        record("C3_scope_isolation_and_feedback_boundary", {"exception": str(e)[:200]}, {"no_exception": False})

    # C4: 并发只读吞吐与混合读写锁争用压测
    try:
        def http_search_worker(i, n):
            r = c.req("POST", "/api/v1/search", {"query": QUERIES[(i + n) % len(QUERIES)], "limit": 10}, timeout=15)
            return r["ok"], f"http_{r['code']}"
        bench_http = bench_threads(16, 8, http_search_worker)

        def mcp_recall_worker(i, n):
            r = c.mcp("recall", {"query": QUERIES[(i + n) % len(QUERIES)], "limit": 3, "max_chars": 1200}, timeout=15)
            return (not r["isError"] and r["code"] == 200), f"mcp_{r['code']}"
        bench_mcp = bench_threads(16, 8, mcp_recall_worker)

        def mixed_writer(i, n):
            r = c.req("POST", "/api/v1/memory/capture", {
                "content": f"混合压测暂存观察 {run_tag}-{i}-{n}：用于检验写锁竞争下暂存写入稳定性。",
                "kind": "fact"}, timeout=15)
            txt = json.dumps(r["data"], ensure_ascii=False)
            locked = "locked" in txt.lower() or "busy" in txt.lower()
            return (r["ok"] and not locked), f"writer_{r['code']}{'_locked' if locked else ''}"

        # Run mixed writer concurrently with MCP readers
        writer_stats = []
        wt = threading.Thread(target=lambda: writer_stats.append(bench_threads(4, 10, mixed_writer)))
        wt.start()
        mixed_read = bench_threads(12, 10, mcp_recall_worker)
        wt.join(timeout=30)
        ws = writer_stats[0] if writer_stats else {"error_rate": 1.0}

        record("C4_concurrency_throughput_and_locks", {
            "http_search_16": bench_http, "mcp_recall_16": bench_mcp, "mixed_mcp_read_12": mixed_read, "mixed_capture_write_4": ws,
            "mcp_vs_http_rps_ratio": round(bench_mcp["rps"] / max(0.1, bench_http["rps"]), 2),
        }, {
            "http_search_error_rate_ok": bench_http["error_rate"] < SLOS["reader_error_rate_max"],
            "mcp_recall_error_rate_ok": bench_mcp["error_rate"] < SLOS["reader_error_rate_max"],
            "mixed_read_error_rate_ok": mixed_read["error_rate"] < SLOS["reader_error_rate_max"],
            "mixed_write_error_rate_ok": ws["error_rate"] < SLOS["writer_error_rate_max"],
            "recall_p95_within_budget": max(bench_mcp["p95_ms"], mixed_read["p95_ms"]) <= SLOS["recall_p95_ms_max"],
        })
    except Exception as e:
        record("C4_concurrency_throughput_and_locks", {"exception": str(e)[:200]}, {"no_exception": False})

    # C5: AI 纠错负向反馈是否真的能影响后续召回（AI 依赖核心闭环：mode="signal"）
    try:
        marker_neg = f"WrongRuleProbe{run_tag}"
        knid, _, _ = c.publish_unique_concept(marker_neg, "错误规程示范：所有订单直接跳过人工复核一律放行。")
        sc_main = {"scope_type": "session", "scope_id": f"negA_{run_tag}"}
        sc_other = {"scope_type": "session", "scope_id": f"negB_{run_tag}"}
        r0 = c.mcp("recall", {"query": marker_neg, "memory_scope": sc_main, "limit": 5})["payload"].get("cards", [])
        rank_before = next((idx + 1 for idx, x in enumerate(r0) if x["id"] == knid), -1)

        tools_full = c.req("POST", "/api/v1/mcp", {"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}},
                           headers={"X-GSWIKI-MCP-Surface": "agent-native"})["data"]["result"]["tools"]
        fb_schema = next(t for t in tools_full if t["name"] == "feedback")
        modes = fb_schema["inputSchema"]["properties"]["mode"].get("enum", [])
        verdicts = (fb_schema["inputSchema"]["properties"].get("verdict") or {}).get("enum", [])
        has_signal_contract = ("signal" in modes and "unhelpful" in verdicts and "wrong" in verdicts and "restore" in verdicts)

        fb_down = c.mcp("feedback", {"mode": "signal", "verdict": "unhelpful", "knowledge_id": knid, "memory_scope": sc_main})
        r1 = c.mcp("recall", {"query": marker_neg, "memory_scope": sc_main, "limit": 5})["payload"].get("cards", [])
        after_down_ids = [x["id"] for x in r1]
        suppressed_in_main = knid not in after_down_ids

        r_other = c.mcp("recall", {"query": marker_neg, "memory_scope": sc_other, "limit": 5})["payload"].get("cards", [])
        other_scope_still_visible = any(x["id"] == knid for x in r_other)

        fb_restore = c.mcp("feedback", {"mode": "signal", "verdict": "restore", "knowledge_id": knid, "memory_scope": sc_main})
        r2 = c.mcp("recall", {"query": marker_neg, "memory_scope": sc_main, "limit": 5})["payload"].get("cards", [])
        restored_in_main = any(x["id"] == knid for x in r2)

        record("C5_negative_feedback_closed_loop", {
            "rank_before": rank_before, "suppressed_in_main_after_unhelpful": suppressed_in_main,
            "other_scope_still_visible": other_scope_still_visible, "restored_in_main_after_restore": restored_in_main,
            "feedback_modes": modes, "verdicts": verdicts, "has_signal_contract": has_signal_contract,
            "fb_down_error": fb_down["isError"], "fb_restore_error": fb_restore["isError"],
        }, {
            "feedback_exposes_negative_recall_signal": has_signal_contract,
            "present_before": rank_before > 0,
            "negative_signal_demotes_or_removes_in_scope": suppressed_in_main and not fb_down["isError"],
            "suppression_is_scope_isolated": other_scope_still_visible,
            "restore_reversible": restored_in_main and not fb_restore["isError"],
        })
    except Exception as e:
        record("C5_negative_feedback_closed_loop", {"exception": str(e)[:200]}, {"no_exception": False})

    # C6: 极端与恶意输入韧性
    try:
        rss_before = int(subprocess.run(["ps", "-o", "rss=", "-p", str(int(Path(args.root, "server.pid").read_text().strip()))], capture_output=True, text=True).stdout.strip() or "0")
        cases = []
        r1 = c.req("POST", "/api/v1/search", {"query": "风险配置 " * 100_000, "limit": 5}, timeout=5)
        cases.append(("long_query_500k", r1["code"], r1["ms"]))
        r2 = c.req("POST", "/api/v1/search", {"query": "test", "limit": 2**40}, timeout=5)
        cases.append(("limit_overflow_2p40", r2["code"], r2["ms"]))
        r3 = c.mcp("recall", {"query": "预算测试", "max_chars": 2**62}, timeout=5)
        out_len = len(json.dumps(r3["payload"], ensure_ascii=False))
        cases.append(("max_chars_2p62", r3["code"], r3["ms"]))
        r4 = c.mcp("feedback", {"mode": "access", "action": "exposed", "operation_id": "op_nonexistent", "decision_id": "dec_nonexistent",
                                 "knowledge_ids": [f"kno_fake_{k}" for k in range(2500)]}, timeout=5)
        cases.append(("2500_ids_feedback", r4["code"], r4["ms"]))
        deep = "[" * 200 + "]" * 200
        raw_deep = ('{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"recall","arguments":{"query":' + deep + '}}}').encode()
        r5 = c.req("POST", "/api/v1/mcp", raw=raw_deep, timeout=5)
        cases.append(("deep_nesting_200", r5["code"], r5["ms"]))
        r6 = c.req("POST", "/api/v1/mcp", raw=b'{"jsonrpc":"2.0", broken', timeout=5)
        cases.append(("malformed_json", r6["code"], r6["ms"]))
        health_after = c.req("GET", "/api/v1/health")
        rss_after = int(subprocess.run(["ps", "-o", "rss=", "-p", str(int(Path(args.root, "server.pid").read_text().strip()))], capture_output=True, text=True).stdout.strip() or "0")
        slow_or_timeout = sum(1 for _, code, ms in cases if code == 0 or ms > 5000)
        record("C6_input_robustness_extremes", {
            "cases": cases, "server_healthy_after": health_after["ok"], "rss_delta_mb": round((rss_after - rss_before) / 1024, 1),
            "max_chars_2p62_output_bytes": out_len,
        }, {
            "no_timeout_or_crash": slow_or_timeout <= SLOS["input_timeout_or_crash_max"],
            "server_healthy_after": health_after["ok"] and health_after["data"].get("status") == "ok",
            "rss_growth_under_300mb": (rss_after - rss_before) < 300 * 1024,
            "overflow_limit_rejected_fast": cases[1][1] in (400, 422) or r2["ms"] < 1000,
        })
    except Exception as e:
        record("C6_input_robustness_extremes", {"exception": str(e)[:200]}, {"no_exception": False})

    # C7: 写入压力下 SIGKILL 崩溃恢复与「已确认写零丢失」
    try:
        pid_now = int(Path(args.root, "server.pid").read_text().strip())
        args_check = subprocess.run(["ps", "-p", str(pid_now), "-o", "args="], capture_output=True, text=True).stdout
        assert "18145" in args_check, f"refuse killing unexpected pid: {args_check}"
        stop_ev = threading.Event()
        ack_lock = threading.Lock()
        acked = []
        w_errors = []

        def ack_writer(wi):
            k = 0
            while not stop_ev.is_set():
                k += 1
                tag = f"ackcrash-{run_tag}-w{wi}-{k}"
                r = c.req("POST", "/api/v1/memory/capture", {"content": f"{tag} 已确认持久性测试载荷，验证崩溃不丢已确认写入。", "kind": "fact"}, timeout=10)
                if r["ok"]:
                    with ack_lock:
                        acked.append(tag)
                else:
                    with ack_lock:
                        w_errors.append(r["code"])

        writers = [threading.Thread(target=ack_writer, args=(wi,), daemon=True) for wi in range(6)]
        for t in writers: t.start()
        time.sleep(2.5)
        os.kill(pid_now, signal.SIGKILL)
        stop_ev.set()
        for t in writers: t.join(timeout=10)
        with ack_lock:
            acked_snapshot = list(acked)

        # Restart isolated server on same port 18145
        log_f = open(Path(args.root, "server-restart.log"), "w")
        t_kill = time.time()
        new_proc = subprocess.Popen(
            [args.bin, "serve", "--root", args.root,
             "--web", os.environ.get(
                 "GSWIKI_WEB_DIST",
                 str(Path(__file__).resolve().parents[2] / "web" / "dist"),
             ),
             "--listen", "127.0.0.1:18145"],
            stdout=log_f, stderr=subprocess.STDOUT, start_new_session=True,
        )
        Path(args.root, "server.pid").write_text(str(new_proc.pid))
        Path("/tmp/gs-stress-server-new-pid.txt").write_text(str(new_proc.pid))
        recovered = False
        while time.time() - t_kill < SLOS["sigkill_recovery_s_max"]:
            time.sleep(0.25)
            try:
                h = json.loads(urllib.request.urlopen(f"{args.base_url}/api/v1/health", timeout=2).read().decode())
                if h.get("status") == "ok":
                    recovered = True
                    break
            except Exception:
                pass
        recovery_s = round(time.time() - t_kill, 2)

        con = sqlite3.connect(f"file:{args.root}/gswiki.db?mode=ro", uri=True)
        ic = con.execute("PRAGMA integrity_check").fetchone()[0]
        tables = [r[0] for r in con.execute("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE '%captur%'")]
        cap_table = None
        for t in tables:
            cols = [r[1] for r in con.execute(f'PRAGMA table_info("{t}")')]
            if "capture_id" in cols:
                cap_table = t
                break
        missing = 0
        if cap_table:
            for tag in acked_snapshot:
                n = con.execute(f'SELECT COUNT(*) FROM "{cap_table}" WHERE capture_id=? OR content LIKE ?', (tag, f"%{tag}%")).fetchone()[0] if "content" in [r[1] for r in con.execute(f'PRAGMA table_info("{cap_table}")')] else con.execute(f'SELECT COUNT(*) FROM "{cap_table}" WHERE capture_id=?', (tag,)).fetchone()[0]
                # Verify by tag text in content column when available; capture_id is hashed id not tag text!
            cols = [r[1] for r in con.execute(f'PRAGMA table_info("{cap_table}")')]
            text_col = "content" if "content" in cols else ("text" if "text" in cols else None)
            if text_col:
                missing = sum(1 for tag in acked_snapshot if con.execute(f'SELECT COUNT(*) FROM "{cap_table}" WHERE "{text_col}" LIKE ?', (f"%{tag}%",)).fetchone()[0] == 0)
        con.close()
        post_write = c.req("POST", "/api/v1/memory/capture", {"content": f"post-crash-write-{run_tag} 崩溃恢复后新写入验证。", "kind": "fact"})
        record("C7_sigkill_crash_durability_under_load", {
            "acknowledged_writes_at_kill": len(acked_snapshot), "inflight_rejected_writes": len(w_errors),
            "recovered": recovered, "recovery_s": recovery_s, "integrity_check": ic, "cap_table": cap_table,
            "acknowledged_missing": missing, "post_restart_write_ok": post_write["ok"],
        }, {
            "recovered_in_budget": recovered and recovery_s <= SLOS["sigkill_recovery_s_max"],
            "integrity_ok": ic == "ok",
            "zero_acknowledged_write_lost": missing <= SLOS["sigkill_acknowledged_lost_max"],
            "post_restart_write_works": post_write["ok"],
        })
    except Exception as e:
        record("C7_sigkill_crash_durability_under_load", {"exception": str(e)[:200]}, {"no_exception": False})

    # C8: 真冷查询延迟（每次全新未缓存 query，防止链缓存命中掩盖真实新查询开销）
    try:
        words = ["审批超时", "库存预警", "汇率对冲", "光模块散热", "催化剂失活", "磁盘水位", "密钥轮换", "冷链温度", "灰度回滚", "会话粘滞",
                 "消息积压", "证书续期", "索引碎片", "批次重放", "配额熔断", "慢查询治理", "连接池耗尽", "缓存穿透", "死信队列", "幂等键冲突"]
        stamp = int(time.time() * 1000)
        def cold_q(q):
            r = c.mcp("recall", {"query": q + " 参数基线", "limit": 3, "max_chars": 1200}, timeout=30)
            return (not r["isError"] and r["code"] == 200), r["ms"]
        seq_lat = []
        for i, w in enumerate(words):
            ok, ms = cold_q(f"coldseq{stamp}{i}{w}")
            if ok:
                seq_lat.append(ms)
        with concurrent.futures.ThreadPoolExecutor(max_workers=16) as ex:
            t0 = time.perf_counter()
            cres = list(ex.map(lambda i: cold_q(f"coldconc{stamp}{i}{words[i]}"), range(16)))
            cwall = time.perf_counter() - t0
        conc_lat = sorted(x[1] for x in cres if x[0])
        seq_avg = round(statistics.mean(seq_lat), 1) if seq_lat else 99999.0
        record("C8_cold_query_latency_fresh", {
            "seq_unique_20_ms": {"avg": seq_avg, "p50": round(statistics.median(seq_lat), 1) if seq_lat else 0, "min": round(min(seq_lat), 1) if seq_lat else 0, "max": round(max(seq_lat), 1) if seq_lat else 0},
            "concurrent_unique_16": {"wall_s": round(cwall, 3), "avg_ms": round(statistics.mean(conc_lat), 1) if conc_lat else 0, "p95_ms": percentile(conc_lat, 0.95), "max_ms": round(max(conc_lat), 1) if conc_lat else 0},
            "all_ok": len(seq_lat) == 20 and len(conc_lat) == 16,
        }, {
            "all_requests_ok": len(seq_lat) == 20 and len(conc_lat) == 16,
            "cold_seq_avg_within_budget": seq_avg <= SLOS["cold_seq_avg_ms_max"],
            "cold_conc16_not_linearly_serialized": cwall <= SLOS["cold_conc16_wall_s_max"],
        })
    except Exception as e:
        record("C8_cold_query_latency_fresh", {"exception": str(e)[:200]}, {"no_exception": False})

    summary = {
        "label": args.label, "base_url": args.base_url, "build_commit": health0.get("build_commit"),
        "all_pass": passed_all,
        "pass_count": sum(1 for v in results.values() if v["pass"]), "total_groups": len(results),
        "groups": results, "slos": SLOS,
    }
    Path(args.out).write_text(json.dumps(summary, ensure_ascii=False, indent=2))
    print(f"\nSTRESS_SUMMARY label={args.label} groups={summary['pass_count']}/{summary['total_groups']} all_pass={passed_all} out={args.out}")
    raise SystemExit(0 if passed_all else 1)


if __name__ == "__main__":
    main()
