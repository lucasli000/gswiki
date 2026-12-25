"""GS Wiki Memory Service Protocol (MSP) client.

任何 Agent Harness 都能用这个文件接入 GS Wiki：

    from gswiki_msp import GSWiki
    wiki = GSWiki("my-harness")
    ctx = wiki.context("处理订单异常")
    print(ctx["injection"])

只有标准库依赖，复制即用。协议说明见 docs/MSP.md。
"""

from __future__ import annotations

import json
import os
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime, timezone
from typing import Any, Dict, Iterable, Optional

PROTOCOL = "msp/1"
DEFAULT_URL = "http://127.0.0.1:18092"


class GSWikiError(RuntimeError):
    """服务返回了错误。``code`` 是稳定的机器可读标识。"""

    def __init__(self, code: str, message: str, status: int = 0):
        super().__init__(f"{code}: {message}")
        self.code = code
        self.message = message
        self.status = status


class GSWiki:
    """MSP 客户端。

    参数
    ----
    harness:
        Harness 标识，会随每条事件上报，例如 ``"dsh"``、``"claude-code"``。
    url:
        服务地址，默认读环境变量 ``GSWIKI_URL``，再退回 ``127.0.0.1:18092``。
    token:
        写权限凭据。默认读环境变量 ``GSWIKI_AUTH_TOKEN``，再读
        ``GSWIKI_ROOT``（默认 ``~/.gswiki/data``）下的 ``owner.token``。
        只读接入不需要凭据。
    timeout:
        单次请求超时秒数。取上下文要快，建议 3 秒以内。
    """

    def __init__(
        self,
        harness: str,
        url: Optional[str] = None,
        token: Optional[str] = None,
        timeout: float = 5.0,
    ) -> None:
        self.harness = harness
        self.url = (url or os.environ.get("GSWIKI_URL") or DEFAULT_URL).rstrip("/")
        self.token = token or self._discover_token()
        self.timeout = timeout
        self.session_id: Optional[str] = None
        self.agent_id: Optional[str] = None
        self._auto_occurred_at_by_event_id: Dict[str, str] = {}

    # ── 配置 ────────────────────────────────────────────────────────

    @staticmethod
    def _discover_token() -> str:
        explicit = os.environ.get("GSWIKI_AUTH_TOKEN", "").strip()
        if explicit:
            return explicit
        root = os.environ.get("GSWIKI_ROOT", os.path.expanduser("~/.gswiki/data"))
        try:
            with open(os.path.join(root, "owner.token"), "r", encoding="utf-8") as handle:
                return handle.read().strip()
        except OSError:
            return ""

    def with_session(self, session_id: str) -> "GSWiki":
        self.session_id = session_id
        return self

    def with_agent(self, agent_id: str) -> "GSWiki":
        self.agent_id = agent_id
        return self

    # ── 协议 ────────────────────────────────────────────────────────

    def protocol(self) -> Dict[str, Any]:
        """服务端协议描述，用于确认版本与事件一致。"""
        return self._request("GET", "/api/v1/msp/protocol")

    def send(
        self,
        event: str,
        payload: Optional[Dict[str, Any]] = None,
        session_id: Optional[str] = None,
        agent_id: Optional[str] = None,
    ) -> Dict[str, Any]:
        """发送一条事件，返回 ``result`` 字典。

        事件名见 ``protocol()``：``context.request``、``signal.success``、
        ``signal.failure``、``signal.corrected``、``signal.feedback``、
        ``lifecycle.end``。
        """
        envelope = {
            "protocol": PROTOCOL,
            "harness": self.harness,
            "session_id": session_id if session_id is not None else self.session_id,
            "agent_id": agent_id if agent_id is not None else self.agent_id,
            "event": event,
            "payload": payload or {},
        }
        body = self._request("POST", "/api/v1/msp", envelope)
        return body.get("result", {})

    def context(
        self,
        prompt: str,
        max_chars: int = 1200,
        memory_limit: int = 3,
        due_limit: int = 2,
        allowlist: Optional[Iterable[str]] = None,
        exclude: Optional[Iterable[str]] = None,
        memory_scope: Optional[Dict[str, Any]] = None,
    ) -> Dict[str, Any]:
        """取注入上下文。

        返回 ``{"should_inject": bool, "injection": str, "hits": [...], "due": [...]}``。
        ``injection`` 可以直接放进 prompt。

        ``exclude`` 传同一会话最近注入过的知识对象 id：检索对重复 query 是无状态的，
        排除后让位给次优候选，避免同一批记忆逐轮重复注入。建议维护一个
        上限为 memory_limit*3 的滚动集，超窗后旧记忆仍可回归。
        """
        payload: Dict[str, Any] = {
            "prompt": prompt,
            "max_chars": max_chars,
            "memory_limit": memory_limit,
            "due_limit": due_limit,
        }
        if allowlist is not None:
            payload["allowlist"] = list(allowlist)
        if exclude is not None:
            payload["exclude"] = list(exclude)
        if memory_scope is not None:
            payload["memory_scope"] = memory_scope
        return self.send("context.request", payload)

    def exposed(self, input: Dict[str, Any]) -> Dict[str, Any]:
        """记录最终渲染内容的曝光反馈（``memory.access``）。"""
        return self.send("memory.access", {**input, "action": "exposed"})

    def opened(self, input: Dict[str, Any]) -> Dict[str, Any]:
        """记录对象被主动打开（``memory.access``）。"""
        return self.send("memory.access", {**input, "action": "opened"})

    def applied(self, input: Dict[str, Any]) -> Dict[str, Any]:
        """记录经验被实际采纳应用（``memory.access``）。"""
        return self.send("memory.access", {**input, "action": "applied"})

    def success(self, task: str, action: str, result: str) -> Dict[str, Any]:
        """记一次成功做法。"""
        return self.send(
            "signal.success", {"task": task, "action": action, "result": result}
        )

    def failure(
        self, task: str, action: str, result: str, correction: Optional[str] = None
    ) -> Dict[str, Any]:
        """记一次失败教训。``correction`` 是用户给出的正确做法。"""
        payload = {"task": task, "action": action, "result": result}
        if correction:
            payload["correction"] = correction
        return self.send("signal.failure", payload)

    def corrected(
        self, task: str, action: str, result: str, correction: str
    ) -> Dict[str, Any]:
        """记一次用户纠正。"""
        return self.send(
            "signal.corrected",
            {"task": task, "action": action, "result": result, "correction": correction},
        )

    def feedback(
        self, content: str, rating: int = 0, feedback_type: str = "general"
    ) -> Dict[str, Any]:
        """记录用户反馈。"""
        return self.send(
            "signal.feedback",
            {"content": content, "rating": rating, "feedback_type": feedback_type},
        )

    def end_session(self) -> Dict[str, Any]:
        """会话结束：把暂存区结算成知识对象。

        这一步必须调用，否则记住的观察停在暂存区，永远不会被检索到。
        """
        return self.send("lifecycle.end", {})

    def review(
        self,
        knowledge_id: str,
        quality: int,
        memory_scope: Optional[Dict[str, str]] = None,
        event_id: Optional[str] = None,
        occurred_at: Optional[str] = None,
        importance: Optional[float] = None,
        harness_id: Optional[str] = None,
    ) -> Dict[str, Any]:
        """复习一条记忆；传固定 ``event_id`` + ``occurred_at`` 时重投请求体一致。

        只传 ``event_id`` 时，实例内有界缓存（最多 512 条，超出淘汰最旧项）首次自动生成的
        ``occurred_at``，同一 ``event_id`` 重投复用该值；显式传 ``occurred_at`` 时直接使用且不写缓存。
        """
        scope_harness = (
            memory_scope.get("scope_id")
            if memory_scope and memory_scope.get("scope_type") == "harness"
            else None
        )
        body: Dict[str, Any] = {
            "quality": quality,
            "harness_id": harness_id or scope_harness or "sdk",
        }
        if importance is not None:
            body["importance"] = importance
        if memory_scope is not None:
            body["memory_scope"] = memory_scope
        if event_id:
            body["event_id"] = event_id
            if occurred_at:
                body["occurred_at"] = occurred_at
            else:
                cached = self._auto_occurred_at_by_event_id.get(event_id)
                if cached is None:
                    cached = datetime.now(timezone.utc).isoformat()
                    if len(self._auto_occurred_at_by_event_id) >= 512:
                        oldest_key = next(iter(self._auto_occurred_at_by_event_id))
                        self._auto_occurred_at_by_event_id.pop(oldest_key, None)
                    self._auto_occurred_at_by_event_id[event_id] = cached
                body["occurred_at"] = cached
        return self._request(
            "POST",
            f"/api/v1/memory/{urllib.parse.quote(knowledge_id, safe='')}/review",
            body,
        )

    # ── 传输 ────────────────────────────────────────────────────────

    def _request(
        self, method: str, path: str, body: Optional[Dict[str, Any]] = None
    ) -> Dict[str, Any]:
        url = f"{self.url}{path}"
        data = json.dumps(body).encode("utf-8") if body is not None else None
        headers = {"Accept": "application/json"}
        if data is not None:
            headers["Content-Type"] = "application/json"
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        request = urllib.request.Request(url, data=data, headers=headers, method=method)
        try:
            with urllib.request.urlopen(request, timeout=self.timeout) as response:
                return json.loads(response.read().decode("utf-8") or "{}")
        except urllib.error.HTTPError as failure:
            raw = failure.read().decode("utf-8", "replace")
            try:
                parsed = json.loads(raw or "{}")
            except json.JSONDecodeError:
                parsed = {}
            message = parsed.get("error") or raw or failure.reason
            code = "EHTTP"
            if message.startswith("E"):
                code, _, rest = message.partition(":")
                message = rest.strip() or message
            raise GSWikiError(code, message, failure.code) from failure
        except urllib.error.URLError as failure:
            raise GSWikiError(
                "ECONNECT", f"cannot reach GS Wiki at {url}: {failure.reason}"
            ) from failure
