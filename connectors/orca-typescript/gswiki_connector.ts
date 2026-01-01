/** GS Wiki memory connector for the orca harness.
 *
 * Wire these four calls into the harness's own loop:
 *
 *   context()    -> before the agent starts working (its pre-step / task-start hook)
 *   success()    -> after the agent finished a task successfully
 *   failure()    -> after the agent failed, ideally with the user's correction
 *   endSession() -> when the session ends (this is what settles the memory)
 *
 * The last call matters: without it the observations stay in staging and are never
 * retrieved again.
 */

import { GSWiki, GSWikiError } from "./gswiki_msp.ts";

export class MemoryConnector {
  private readonly wiki: GSWiki;

  constructor(sessionId?: string, agentId?: string) {
    this.wiki = new GSWiki("orca");
    if (sessionId) this.wiki.withSession(sessionId);
    if (agentId) this.wiki.withAgent(agentId);
  }

  /** Return the memory injection for a prompt, or an empty string. */
  async beforeTask(prompt: string): Promise<string> {
    try {
      const result = await this.wiki.context(prompt);
      if (!result.should_inject) return "";
      return result.injection ?? "";
    } catch (failure) {
      // Memory is an enhancement: never block the agent on it.
      console.error(`[gswiki] context unavailable: ${failure}`);
      return "";
    }
  }

  async afterSuccess(task: string, action: string, outcome: string): Promise<void> {
    await this.signal("signal.success", task, action, outcome);
  }

  async afterFailure(
    task: string,
    action: string,
    outcome: string,
    correction?: string,
  ): Promise<void> {
    await this.signal("signal.failure", task, action, outcome, correction);
  }

  private async signal(
    event: string,
    task: string,
    action: string,
    outcome: string,
    correction?: string,
  ): Promise<void> {
    try {
      const payload: Record<string, unknown> = { task, action, result: outcome };
      if (correction) payload.correction = correction;
      await this.wiki.send(event, payload);
    } catch (failure) {
      console.error(`[gswiki] signal not recorded: ${failure}`);
    }
  }

  /** Settle the staged observations into knowledge objects. */
  async endSession(): Promise<void> {
    try {
      await this.wiki.endSession();
    } catch (failure) {
      console.error(`[gswiki] session not settled: ${failure}`);
    }
  }
}
