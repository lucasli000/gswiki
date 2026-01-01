"""GS Wiki memory connector for the antigravity harness.

Wire these four calls into the harness's own loop:

    context()  -> before the agent starts working (its pre-step / task-start hook)
    success()  -> after the agent finished a task successfully
    failure()  -> after the agent failed, ideally with the user's correction
    end_session() -> when the session ends (this is what settles the memory)

The last call matters: without it the observations stay in staging and are never
retrieved again.
"""

from gswiki_msp import GSWiki, GSWikiError


class MemoryConnector:
    def __init__(self, session_id: str = None, agent_id: str = None):
        self.wiki = GSWiki("antigravity")
        if session_id:
            self.wiki.with_session(session_id)
        if agent_id:
            self.wiki.with_agent(agent_id)

    def before_task(self, prompt: str) -> str:
        """Return the memory injection for a prompt, or an empty string."""
        try:
            result = self.wiki.context(prompt)
        except GSWikiError as failure:
            # Memory is an enhancement: never block the agent on it.
            print(f"[gswiki] context unavailable: {failure}")
            return ""
        if not result.get("should_inject"):
            return ""
        return result.get("injection", "")

    def after_success(self, task: str, action: str, outcome: str) -> None:
        self._signal("signal.success", task, action, outcome)

    def after_failure(self, task: str, action: str, outcome: str, correction: str = None) -> None:
        self._signal("signal.failure", task, action, outcome, correction)

    def _signal(self, event, task, action, outcome, correction=None):
        try:
            payload = {"task": task, "action": action, "result": outcome}
            if correction:
                payload["correction"] = correction
            self.wiki.send(event, payload)
        except GSWikiError as failure:
            print(f"[gswiki] signal not recorded: {failure}")

    def end_session(self) -> None:
        """Settle the staged observations into knowledge objects."""
        try:
            self.wiki.end_session()
        except GSWikiError as failure:
            print(f"[gswiki] session not settled: {failure}")
