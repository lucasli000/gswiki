# [修改内容→影响范围→验证方式]
# 受信沙箱 runner（内嵌于 Rust 二进制，写入临时 scratch 目录执行）。
# 参数固定：runner.py <candidate.py> <input.json> <output.json>
# 在设置 rlimit 后加载 candidate.py 并调用 solve(params)，原子写出结果 JSON。
import json
import math
import os
import resource
import sys
import time


def _apply_limits(limits):
    cpu_secs = max(1, int(limits.get("cpu_secs", 2)))
    max_out = max(1, int(limits.get("max_output_bytes", 262144)))
    try:
        resource.setrlimit(resource.RLIMIT_CPU, (cpu_secs, cpu_secs + 1))
    except (ValueError, OSError):
        pass
    try:
        resource.setrlimit(resource.RLIMIT_FSIZE, (max_out, max_out))
    except (ValueError, OSError):
        pass
    try:
        resource.setrlimit(resource.RLIMIT_NOFILE, (32, 32))
    except (ValueError, OSError):
        pass
    # macOS XNU 内核的 setrlimit(RLIMIT_AS)（以及 RLIMIT_DATA）直接返回 EINVAL，
    # Python 因此抛 ValueError；在支持的平台上仍优先设置内核 RLIMIT_AS，
    # macOS 上由下面的 ru_maxrss 执行期监控兜底拦截内存膨胀。
    mem_bytes = max(1, int(limits.get("memory_mb", 256))) * 1024 * 1024
    try:
        resource.setrlimit(resource.RLIMIT_AS, (mem_bytes, mem_bytes))
    except (ValueError, OSError):
        pass
    return max_out, mem_bytes


def _max_rss_bytes():
    rss = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    # macOS ru_maxrss 单位是字节，Linux 单位是 KiB。
    return int(rss) if sys.platform == "darwin" else int(rss) * 1024


def main():
    candidate_path = sys.argv[1]
    input_path = sys.argv[2]
    output_path = sys.argv[3]

    with open(input_path, "r", encoding="utf-8") as handle:
        payload_in = json.load(handle)
    max_out, mem_bytes = _apply_limits(payload_in.get("limits", {}))
    params = payload_in.get("params")

    started = time.monotonic()
    budget = max(mem_bytes, _max_rss_bytes() + 16 * 1024 * 1024)
    trace_state = [0, True]

    def _watch(frame, event, arg):
        if not trace_state[1]:
            return _watch
        if event == "line" or event == "call":
            trace_state[0] += 1
            if (trace_state[0] & 15) == 0 and _max_rss_bytes() > budget:
                trace_state[1] = False
                raise MemoryError("sandbox memory budget exceeded")
        return _watch

    try:
        sys.settrace(_watch)
        with open(candidate_path, "r", encoding="utf-8") as handle:
            source = handle.read()
        namespace = {"__name__": "candidate_skill", "__file__": candidate_path}
        code_obj = compile(source, candidate_path, "exec")
        exec(code_obj, namespace)
        solve_fn = namespace.get("solve")
        if not callable(solve_fn):
            raise RuntimeError("solve(params) is not defined")
        result = solve_fn(params)
        duration_ms = int(round((time.monotonic() - started) * 1000))
        trace_state[1] = False
        sys.settrace(None)
        body = json.dumps(
            {"ok": True, "output": result, "duration_ms": duration_ms},
            allow_nan=False,
            ensure_ascii=False,
        )
        if len(body.encode("utf-8")) > max_out:
            body = json.dumps(
                {
                    "ok": False,
                    "error": "output exceeds max_output_bytes",
                    "duration_ms": duration_ms,
                },
                allow_nan=False,
            )
    except BaseException as exc:
        trace_state[1] = False
        sys.settrace(None)
        duration_ms = int(round((time.monotonic() - started) * 1000))
        err_text = str(exc) or type(exc).__name__
        body = json.dumps(
            {
                "ok": False,
                "error": type(exc).__name__ + ": " + err_text,
                "duration_ms": duration_ms,
            },
            allow_nan=False,
            ensure_ascii=False,
        )
    finally:
        trace_state[1] = False
        sys.settrace(None)

    if len(body.encode("utf-8")) > max_out:
        body = '{"ok":false,"error":"output too large"}'
    tmp_path = output_path + ".tmp"
    with open(tmp_path, "w", encoding="utf-8") as handle:
        handle.write(body)
    os.replace(tmp_path, output_path)


if __name__ == "__main__":
    main()
