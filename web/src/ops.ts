//! 运维面板：健康刷新、技能面板、挖掘作业与评估运行。

import { state, element, toast, setText } from './state';
import { api } from './api';
import { runJob } from './jobs';
import { runSearch } from './search';
import { loadWorkshop } from './workshop';
import type { OpsReport, AgentSummary, SkillReport } from './types';

export async function refreshHealth() {
  try {
    const [health, stats] = await Promise.all([
      api<{ status: string; version: string }>('/health'),
      api<{ knowledge: number; revisions: number; evidence: number }>('/stats'),
    ]);
    element('health-dot').className = 'online';
    element('health-text').textContent = `本地知识库已连接 · v${health.version}`;
    element('stat-knowledge').textContent = String(stats.knowledge);
    element('stat-revisions').textContent = String(stats.revisions);
    element('stat-evidence').textContent = String(stats.evidence);
    if (stats.knowledge > 0 && !state.outcome && !state.query.trim()) {
      state.query = '知识';
      element<HTMLInputElement>('search-input').value = state.query;
      void runSearch();
    }
  } catch {
    element('health-dot').className = 'offline';
    element('health-text').textContent = '本地服务未连接';
  }
}

/* ----------------------------- Reading view ----------------------------- */


export async function loadSkillPanel() {
  try {
    const report = await api<SkillReport>('/skills/report');
    setText('skill-total', String(report.total));
    setText('skill-invocable', String(report.model_invocable));
    setText(
      'skill-harness-note',
      report.by_harness.map((row) => `${row.harness} ${row.skills}`).join(' · '),
    );

    const issues = report.by_state
      .filter((row) => row.state !== 'ready')
      .reduce((total, row) => total + row.count, 0);
    setText('skill-issues', String(issues));
    setText(
      'skill-issue-note',
      `${report.with_declared_review}/${report.total} 声明审查 · 引用解析 ${
        report.references === 0
          ? 0
          : Math.round(((report.references - report.unresolved_references) / report.references) * 100)
      }%`,
    );
    element('skill-issues').parentElement?.classList.toggle('bad', issues > 0);

    const states = element('skill-states');
    states.replaceChildren();
    for (const row of report.by_state) {
      const chip = document.createElement('span');
      chip.textContent = row.state;
      const count = document.createElement('b');
      count.textContent = String(row.count);
      chip.append(count);
      states.append(chip);
    }

    // Trigger conflicts are the actionable signal now that catalogues are
    // harness-private: a same-name pair across harnesses is two independent skills,
    // not a defect worth colouring red.
    const conflicts = element('skill-conflicts');
    conflicts.replaceChildren();
    for (const row of report.trigger_conflicts.slice(0, 4)) {
      const line = document.createElement('div');
      line.className = 'conflict-row';
      const trigger = document.createElement('b');
      trigger.textContent = row.trigger;
      line.append(trigger, document.createTextNode(` 被 ${row.claimed_by} 个技能声明`));
      conflicts.append(line);
    }
  } catch (error) {
    setText('skill-issues', '—');
  }
}

export async function loadOps() {
  try {
    const [ops, evalRuns] = await Promise.all([
      api<OpsReport>('/relations/report'),
      api<{ runs: { variant: string; queries: number; recall_at_5: number; recall_at_10: number; mrr: number; ndcg_at_10: number }[] }>('/eval/runs'),
    ]);
    const grounding = ops.integrity.by_grounding ?? [];
    const single = grounding.find((row) => row.grounding === 'single_source')?.count ?? 0;
    const corroborated = grounding
      .filter((row) => row.grounding === 'corroborated' || row.grounding === 'well_corroborated')
      .reduce((total, row) => total + row.count, 0);
    setText('ops-integrity', `平均可用 ${(ops.integrity.average_usability * 100).toFixed(0)}%`);
    setText('ops-integrity-note', `${ops.integrity.claims} 条结论`);
    setText('ops-corroborated', String(corroborated));
    setText('ops-corroborated-note', single > 0 ? `${single} 条仅单源` : '无单源');
    setText('ops-conflicts', String(ops.integrity.conflicted_or_expired));
    setText('ops-relations', String(ops.report.chainable));
    setText(
      'ops-relations-note',
      `语义 ${ops.report.legacy.semantic_promoted}/${ops.report.legacy.semantic_relations} 已入图`,
    );
    element('ops-corroborated').parentElement?.classList.toggle('bad', corroborated === 0);
    element('ops-conflicts').parentElement?.classList.toggle('warn', ops.integrity.conflicted_or_expired > 0);

    const types = element('relation-types');
    types.replaceChildren();
    for (const row of (ops.report.type_diversity ?? []).slice(0, 10)) {
      const chip = document.createElement('span');
      chip.textContent = `${row.family}/${row.subfamily}`;
      const count = document.createElement('b');
      count.textContent = String(row.count);
      chip.append(count);
      types.append(chip);
    }

    const metrics = element('eval-metrics');
    metrics.replaceChildren();
    const latest = evalRuns.runs?.[0];
    if (latest) {
      for (const [label, value] of [
        ['R@5', latest.recall_at_5],
        ['R@10', latest.recall_at_10],
        ['MRR', latest.mrr],
        ['nDCG', latest.ndcg_at_10],
      ] as [string, number][]) {
        const chip = document.createElement('span');
        chip.textContent = `${label} ${value.toFixed(3)}`;
        metrics.append(chip);
      }
      const variant = document.createElement('span');
      variant.textContent = `${latest.variant} · ${latest.queries} 查询`;
      metrics.append(variant);
    }
    await loadSkillPanel();
    const runs = await api<{ count: number }>('/agent/runs?limit=1');
    setText('agent-run-count', String(runs.count));
  } catch (error) {
    setText('agent-run-status', error instanceof Error ? error.message : String(error));
  }
}


export async function runAgentTask(task: 'relations' | 'summaries' | 'duplicates') {
  const status = element('agent-run-status');
  status.classList.add('active');
  status.textContent = `正在运行 ${task}…（受预算限制，可能需要数分钟）`;
  try {
    const summary = await runJob<AgentSummary>('agent.run', { task, max_calls: 8, limit: 4 });
    status.classList.remove('active');
    status.textContent =
      `${task}: ${summary.state} · ${summary.calls} 次调用 · ${summary.tokens} tokens · ` +
      `生成 ${summary.proposals_created} 条提案 · ${(summary.elapsed_ms / 1000).toFixed(1)}s` +
      (summary.notes.length > 0 ? ` · ${summary.notes[0]}` : '');
    await loadOps();
    await loadWorkshop(false).catch(() => undefined);
  } catch (error) {
    status.classList.remove('active');
    status.textContent = error instanceof Error ? error.message : String(error);
  }
}

interface OrganizeSummary {
  publishing: boolean;
  published: number;
  skipped: number;
  elapsed_ms: number;
  runs: Array<{ task: string; state: string; calls: number; proposals_created: number }>;
  items: Array<{ proposal_id: string; kind: string; outcome: string; score: number }>;
}

/** Run the LLM tasks in preview mode; publication remains an explicit per-proposal action. */
export async function organizeAndPublish() {
  const button = element<HTMLButtonElement>('organize-button');
  button.textContent = '生成整理预演';
  const status = element('agent-run-status');
  button.disabled = true;
  status.classList.add('active');
  status.textContent = '正在生成整理预演（publish:false，不自动发布）…';
  try {
    const summary = await runJob<OrganizeSummary>('organize.publish', {
      tasks: ['relations', 'summaries'],
      limit: 5,
      max_calls: 12,
      publish: false,
      allow_destructive: false,
    });
    status.classList.remove('active');
    const runText = (summary.runs ?? [])
      .map((run) => `${run.task} ${run.state}(${run.calls} 次调用)`)
      .join(' · ');
    status.textContent =
      `整理预演完成（未发布）：候选 ${summary.items?.length ?? 0} 条，跳过 ${summary.skipped} 条 · ` +
      `${(summary.elapsed_ms / 1000).toFixed(1)}s · ${runText}`;
    const rejected = (summary.items ?? []).filter((item) => item.outcome !== 'applied');
    if (rejected.length > 0) {
      status.textContent += ` · 预演未通过示例：${rejected[0].outcome}`;
    }
    await loadOps().catch(() => undefined);
    await loadWorkshop(false).catch(() => undefined);
    window.dispatchEvent(new CustomEvent('gswiki:workshop-changed'));
  } catch (error) {
    status.classList.remove('active');
    status.textContent = error instanceof Error ? error.message : String(error);
  } finally {
    button.disabled = false;
    button.textContent = '生成整理预演';
  }
}

export async function runEvaluation() {
  const status = element('agent-run-status');
  status.classList.add('active');
  status.textContent = '正在评测检索质量…';
  try {
    await api('/eval/seed', { method: 'POST' });
    const metrics = await runJob<{ variant: string; queries: number; mrr: number; recall_at_5: number }>('eval.run', { limit: 150 });
    status.classList.remove('active');
    status.textContent = `评测完成：${metrics.variant} · ${metrics.queries} 查询 · R@5=${metrics.recall_at_5.toFixed(3)} · MRR=${metrics.mrr.toFixed(3)}`;
    await loadOps();
  } catch (error) {
    status.classList.remove('active');
    status.textContent = error instanceof Error ? error.message : String(error);
  }
}

export function bindOps() {
  element('agent-run-relations').addEventListener('click', () => void runAgentTask('relations'));
  element('agent-run-summaries').addEventListener('click', () => void runAgentTask('summaries'));
  element('agent-run-duplicates').addEventListener('click', () => void runAgentTask('duplicates'));
  element('eval-run-button').addEventListener('click', () => void runEvaluation());
  element<HTMLButtonElement>('organize-button').textContent = '生成整理预演';
  element('organize-button').addEventListener('click', () => void organizeAndPublish());
}
