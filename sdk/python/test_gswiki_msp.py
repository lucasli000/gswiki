"""GSWiki MSP Python SDK 单元测试。

只依赖标准库：用 http.server 起假服务，验证信封、凭据发现与错误映射。
运行：python3 -m unittest sdk/python/test_gswiki_msp.py -v（仓库根目录）
"""

import json
import os
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from gswiki_msp import GSWiki, GSWikiError, PROTOCOL  # noqa: E402


class FakeServer:
    """记录最近一次请求并按预设响应。"""

    def __init__(self, status: int = 200, body: dict | None = None):
        self.last_request: dict = {}
        self.status = status
        self.body = body if body is not None else {"result": {"ok": True}}
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def _handle(self):
                length = int(self.headers.get("Content-Length") or 0)
                raw = self.rfile.read(length) if length else b""
                outer.last_request = {
                    "method": self.command,
                    "path": self.path,
                    "auth": self.headers.get("Authorization"),
                    "raw_body": raw,
                    "body": json.loads(raw.decode() or "{}"),
                }
                payload = json.dumps(outer.body).encode()
                self.send_response(outer.status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            do_GET = _handle
            do_POST = _handle

            def log_message(self, *args):  # 静默
                pass

        self.server = HTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    def close(self):
        self.server.shutdown()
        self.server.server_close()


class EnvelopeTest(unittest.TestCase):
    def setUp(self):
        self.server = FakeServer()
        self.addCleanup(self.server.close)
        self.wiki = GSWiki("test-harness", url=self.server.url, token="tk")

    def test_send_builds_full_envelope(self):
        result = self.wiki.with_session("s1").with_agent("a1").send(
            "signal.success", {"task": "t"}
        )
        self.assertEqual(result, {"ok": True})
        body = self.server.last_request["body"]
        self.assertEqual(body["protocol"], PROTOCOL)
        self.assertEqual(body["harness"], "test-harness")
        self.assertEqual(body["session_id"], "s1")
        self.assertEqual(body["agent_id"], "a1")
        self.assertEqual(body["event"], "signal.success")
        self.assertEqual(body["payload"], {"task": "t"})
        self.assertEqual(self.server.last_request["auth"], "Bearer tk")

    def test_per_call_overrides(self):
        self.wiki.with_session("s1").send("context.request", {}, session_id="s2")
        self.assertEqual(self.server.last_request["body"]["session_id"], "s2")

    def test_context_payload_and_allowlist(self):
        self.wiki.context("处理订单", memory_limit=5, allowlist=["k1", "k2"])
        body = self.server.last_request["body"]
        self.assertEqual(body["event"], "context.request")
        self.assertEqual(body["payload"]["prompt"], "处理订单")
        self.assertEqual(body["payload"]["memory_limit"], 5)
        self.assertEqual(body["payload"]["allowlist"], ["k1", "k2"])

    def test_context_exclude(self):
        self.wiki.context("再问一次", exclude=["k1", "k2"])
        body = self.server.last_request["body"]
        self.assertEqual(body["payload"]["exclude"], ["k1", "k2"])
        self.assertNotIn("allowlist", body["payload"])
        # 不传时字段缺席，与 allowlist 行为一致。
        self.wiki.context("再问一次")
        bare = self.server.last_request["body"]
        self.assertNotIn("exclude", bare["payload"])


    def test_end_session_event(self):
        self.wiki.end_session()
        self.assertEqual(self.server.last_request["body"]["event"], "lifecycle.end")

    def test_url_trailing_slash_stripped(self):
        wiki = GSWiki("h", url=self.server.url + "/", token="")
        self.assertFalse(wiki.url.endswith("/"))

    def test_context_memory_scope_only_when_non_null_and_not_derived(self):
        scope = {"scope_type": "session", "scope_id": "s1"}
        self.wiki.with_session("s1").with_agent("a1").context("q", memory_scope=scope)
        self.assertEqual(
            self.server.last_request["body"]["payload"]["memory_scope"], scope
        )
        for value in (None,):
            self.wiki.context("q", memory_scope=value)
            self.assertNotIn(
                "memory_scope", self.server.last_request["body"]["payload"]
            )
        self.wiki.context("q")
        self.assertNotIn("memory_scope", self.server.last_request["body"]["payload"])
        # Positional compatibility: exclude remains the 6th positional argument.
        self.wiki.context("q", 1200, 3, 2, ["k1"], ["k2"])
        payload = self.server.last_request["body"]["payload"]
        self.assertEqual(payload["exclude"], ["k2"])
        self.assertNotIn("memory_scope", payload)

    def test_review_posts_fields_and_stable_replay_body(self):
        scope = {"scope_type": "session", "scope_id": "s1"}
        result = self.wiki.review(
            "kno a/中",
            4,
            memory_scope=scope,
            event_id="ev-fixed-1",
            occurred_at="2026-12-24T09:00:00Z",
            importance=0.7,
        )
        self.assertEqual(result, {"result": {"ok": True}})
        req = self.server.last_request
        self.assertEqual(req["method"], "POST")
        self.assertEqual(
            req["path"],
            "/api/v1/memory/kno%20a%2F%E4%B8%AD/review",
        )
        self.assertEqual(
            req["body"],
            {
                "quality": 4,
                "harness_id": "sdk",
                "memory_scope": scope,
                "event_id": "ev-fixed-1",
                "occurred_at": "2026-12-24T09:00:00Z",
                "importance": 0.7,
            },
        )
        first_raw = req["raw_body"]
        self.wiki.review(
            "kno a/中",
            4,
            memory_scope=scope,
            event_id="ev-fixed-1",
            occurred_at="2026-12-24T09:00:00Z",
            importance=0.7,
        )
        self.assertEqual(self.server.last_request["raw_body"], first_raw)

        self.wiki.review("k1", 5)
        self.assertEqual(
            self.server.last_request["body"], {"quality": 5, "harness_id": "sdk"}
        )
        self.wiki.review(
            "k1",
            3,
            memory_scope={"scope_type": "harness", "scope_id": "claude"},
            event_id="ev-fixed-2",
        )
        generated = self.server.last_request["body"]
        self.assertEqual(generated["harness_id"], "claude")
        self.assertEqual(generated["event_id"], "ev-fixed-2")
        self.assertIsInstance(generated["occurred_at"], str)
        self.assertNotIn("importance", generated)

        self.wiki.review("k1", 3, memory_scope=None, harness_id="custom")
        self.assertEqual(
            self.server.last_request["body"], {"quality": 3, "harness_id": "custom"}
        )

    def test_memory_access_methods_fix_action_and_omit_absent_fields(self):
        for action in ("exposed", "opened", "applied"):
            method = getattr(self.wiki, action)
            result = method(
                {"operation_id": "op-1", "knowledge_ids": ["k1"], "action": "forged"}
            )
            self.assertEqual(result, {"ok": True})
            body = self.server.last_request["body"]
            self.assertEqual(body["event"], "memory.access")
            self.assertEqual(
                body["payload"],
                {"operation_id": "op-1", "knowledge_ids": ["k1"], "action": action},
            )


class TokenDiscoveryTest(unittest.TestCase):
    def test_env_token_wins(self):
        os.environ["GSWIKI_AUTH_TOKEN"] = "env-token"
        try:
            self.assertEqual(GSWiki("h", url="http://x").token, "env-token")
        finally:
            del os.environ["GSWIKI_AUTH_TOKEN"]

    def test_owner_token_file_fallback(self):
        os.environ.pop("GSWIKI_AUTH_TOKEN", None)
        with tempfile.TemporaryDirectory() as root:
            with open(os.path.join(root, "owner.token"), "w") as handle:
                handle.write("file-token\n")
            os.environ["GSWIKI_ROOT"] = root
            try:
                self.assertEqual(GSWiki("h", url="http://x").token, "file-token")
            finally:
                del os.environ["GSWIKI_ROOT"]

    def test_no_token_means_empty(self):
        os.environ.pop("GSWIKI_AUTH_TOKEN", None)
        with tempfile.TemporaryDirectory() as root:
            os.environ["GSWIKI_ROOT"] = root
            try:
                self.assertEqual(GSWiki("h", url="http://x").token, "")
            finally:
                del os.environ["GSWIKI_ROOT"]


class ErrorMappingTest(unittest.TestCase):
    def test_http_error_extracts_code(self):
        server = FakeServer(status=403, body={"error": "EFORBIDDEN: read only"})
        self.addCleanup(server.close)
        wiki = GSWiki("h", url=server.url, token="bad")
        with self.assertRaises(GSWikiError) as ctx:
            wiki.send("signal.success", {})
        self.assertEqual(ctx.exception.code, "EFORBIDDEN")
        self.assertEqual(ctx.exception.status, 403)
        self.assertEqual(ctx.exception.message, "read only")

    def test_http_error_without_code_prefix(self):
        server = FakeServer(status=500, body={"error": "boom"})
        self.addCleanup(server.close)
        wiki = GSWiki("h", url=server.url, token="")
        with self.assertRaises(GSWikiError) as ctx:
            wiki.send("context.request", {})
        self.assertEqual(ctx.exception.code, "EHTTP")
        self.assertEqual(ctx.exception.message, "boom")

    def test_connect_error(self):
        wiki = GSWiki("h", url="http://127.0.0.1:1", token="")  # 端口 1 不可达
        with self.assertRaises(GSWikiError) as ctx:
            wiki.send("context.request", {})
        self.assertEqual(ctx.exception.code, "ECONNECT")

    def test_review_caches_auto_occurred_at_for_identical_replay_body(self):
        import time

        server = FakeServer()
        self.addCleanup(server.close)
        wiki = GSWiki("h", url=server.url, token="")
        wiki.review("k1", 4, event_id="ev-auto-cache-py-1")
        first_raw = server.last_request["raw_body"]
        time.sleep(0.01)
        wiki.review("k1", 4, event_id="ev-auto-cache-py-1")
        self.assertEqual(server.last_request["raw_body"], first_raw)

        wiki.review(
            "k1", 4, event_id="ev-auto-cache-py-1", occurred_at="2026-01-01T00:00:00+00:00"
        )
        self.assertEqual(
            server.last_request["body"]["occurred_at"], "2026-01-01T00:00:00+00:00"
        )
        wiki.review(
            "k1", 4, event_id="ev-auto-cache-py-1", occurred_at="2026-02-02T00:00:00+00:00"
        )
        self.assertEqual(
            server.last_request["body"]["occurred_at"], "2026-02-02T00:00:00+00:00"
        )


if __name__ == "__main__":
    unittest.main()
