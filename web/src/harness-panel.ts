/**
 * [修改内容→影响范围→验证方式] 接入面板：pending captures、上下文决策摘要与预演/正式结算；
 * 只写 #captures-list、#harness-decision-summary、#harness-status；验证：workbench-features.test.mjs + tsc。
 * 副作用说明：仅按钮 onclick 覆写与请求时禁重入，无定时器或常驻订阅。
 */
import { emitSelectKnowledge, knowledgeIdString } from './review-panel';
import type { ApiCall, PostJsonCall, ReviewMemoryScope } from './review-panel';

export interface HarnessDeps {
  api: ApiCall;
  postJson: PostJsonCall;
  state: { query?: string; memoryScope?: ReviewMemoryScope | null };
  document?: Document;
  confirm?: (message: string) => boolean;
  selectKnowledge?: (id: string) => void;
}

export function normalizeCaptures(raw: any): any[] {
  if (Array.isArray(raw)) return raw;
  if (raw && Array.isArray(raw.captures)) return raw.captures;
  if (raw && Array.isArray(raw.items)) return raw.items;
  return [];
}

export function captureSummaryText(item: any): string {
  const content = String(item?.content ?? item?.summary ?? item?.subject ?? '（空捕获）').trim();
  return content.length > 140 ? `${content.slice(0, 140)}…` : content;
}

export function extractConsolidationKnowledgeIds(result: any): string[] {
  const source = result?.result && typeof result.result === 'object' ? result.result : result;
  if (!source || typeof source !== 'object') return [];
  const direct =
    (Array.isArray(result?.promoted_knowledge_ids) && result.promoted_knowledge_ids) ||
    (Array.isArray(source.promoted_knowledge_ids) && source.promoted_knowledge_ids) ||
    (Array.isArray(source.knowledge_ids) && source.knowledge_ids) ||
    (Array.isArray(source.promoted_ids) && source.promoted_ids) ||
    (Array.isArray(source.ids) && source.ids) ||
    null;
  const values: string[] = direct ? direct.map(String).filter(Boolean) : [];
  if (values.length === 0 && Array.isArray(source.items)) {
    for (const item of source.items) {
      const id = knowledgeIdString(item?.knowledge_id ?? item?.id);
      if (id) values.push(id);
    }
  }
  return Array.from(new Set(values));
}

export function formatConsolidateReport(result: any, dryRun: boolean): string {
  const data = result?.result && typeof result.result === 'object' ? result.result : (result ?? {});
  const prefix = dryRun ? '预演结算（未写入 Canonical）' : '正式结算完成';
  return (
    `${prefix}：晋升 ${data.promoted ?? 0} · 过期 ${data.expired ?? 0} · ` +
    `跳过 ${data.skipped ?? 0} · 合并 ${data.merged ?? 0}`
  );
}

let harnessDeps: HarnessDeps | null = null;

function docOf(deps: { document?: Document }): Document {
  return deps.document ?? document;
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export function mountHarnessPanel(deps: HarnessDeps): void {
  harnessDeps = deps;
  const doc = docOf(deps);
  const dryButton = doc.getElementById('consolidate-dry-run-button') as HTMLButtonElement | null;
  const runButton = doc.getElementById('consolidate-run-button') as HTMLButtonElement | null;
  if (dryButton) dryButton.onclick = () => void runConsolidate(deps, true, dryButton);
  if (runButton) runButton.onclick = () => void runConsolidate(deps, false, runButton);
  renderDecisionSummaryLoading(deps, '点击“预演结算”或下方按钮查看当前上下文的注入决策摘要。');
}

function renderDecisionSummaryLoading(deps: HarnessDeps, message: string): void {
  const doc = docOf(deps);
  const box = doc.getElementById('harness-decision-summary');
  if (!box) return;
  box.replaceChildren();
  const text = doc.createElement('p');
  text.className = 'decision-summary-text';
  text.textContent = message;
  const button = doc.createElement('button');
  button.type = 'button';
  button.className = 'context-summary-button';
  button.textContent = '查看上下文决策摘要';
  button.onclick = () => void loadContextDecisionSummary(deps);
  box.append(text, button);
}

export async function loadContextDecisionSummary(deps: HarnessDeps = harnessDeps!): Promise<void> {
  if (!deps) return;
  renderDecisionSummaryLoading(deps, '正在读取 /memory/context 决策摘要…');
  try {
    const body: Record<string, unknown> = {
      prompt: deps.state.query?.trim() || '工作台当前记忆上下文',
      memory_limit: 10,
    };
    if (deps.state.memoryScope) body.memory_scope = deps.state.memoryScope;
    const context = await deps.postJson('/memory/context', body);
    const text =
      `决策摘要：${context?.should_inject ? '建议注入' : '不建议注入'} · ` +
      `命中 ${context?.items?.length ?? 0} 条 · 到期复习 ${context?.due?.length ?? 0} 条` +
      (context?.decision_id ? ` · decision ${context.decision_id}` : '') +
      (context?.operation_id ? ` · operation ${context.operation_id}` : '') +
      (Array.isArray(context?.rendered_ids) && context.rendered_ids.length
        ? ` · 渲染对象：${context.rendered_ids.join('、')}`
        : '');
    renderDecisionSummaryLoading(deps, text);
  } catch (error) {
    renderDecisionSummaryLoading(deps, `上下文摘要读取失败：${errorText(error)}`);
  }
}

export async function refreshHarnessPanel(deps?: HarnessDeps): Promise<void> {
  const activeDeps = deps ?? harnessDeps;
  if (!activeDeps) return;
  harnessDeps = activeDeps;
  const doc = docOf(activeDeps);
  try {
    const raw = await activeDeps.api('/memory/captures?status=pending&limit=20');
    const captures = normalizeCaptures(raw);
    const list = doc.getElementById('captures-list');
    if (list) {
      list.replaceChildren();
      if (captures.length === 0) {
        const empty = doc.createElement('p');
        empty.className = 'empty-note';
        empty.textContent = '当前没有 pending 状态的暂存捕获。';
        list.append(empty);
      } else {
        for (const item of captures) {
          const card = doc.createElement('article');
          card.className = 'capture-card proposal-card';
          const content = doc.createElement('p');
          content.textContent = captureSummaryText(item);
          const meta = doc.createElement('small');
          const id = item.capture_id ?? item.id ?? '';
          meta.textContent =
            `ID ${id} · harness=${item.harness_id ?? '未提供'} · kind=${item.kind ?? '未提供'} · ` +
            `status=${item.status ?? 'pending'}` +
            (item.knowledge_id ? ` · knowledge=${item.knowledge_id}` : '');
          card.append(content, meta);
          list.append(card);
        }
      }
    }
  } catch (error) {
    const status = doc.getElementById('harness-status');
    if (status) status.textContent = `暂存捕获加载失败：${errorText(error)}`;
  }
}

async function runConsolidate(
  deps: HarnessDeps,
  dryRun: boolean,
  triggerButton?: HTMLButtonElement,
): Promise<void> {
  const doc = docOf(deps);
  const statusBox = doc.getElementById('harness-status');
  if (!dryRun) {
    const confirmFn =
      deps.confirm ??
      ((message: string) => typeof window !== 'undefined' && window.confirm(message));
    if (!confirmFn('确认执行正式结算？会将满足条件的暂存捕获晋升写入 Canonical，并保留捕获审计记录。')) {
      return;
    }
  }
  if (triggerButton) triggerButton.disabled = true;
  try {
    const result = await deps.postJson('/memory/consolidate', { dry_run: dryRun });
    const message = formatConsolidateReport(result, dryRun);
    if (statusBox) {
      statusBox.replaceChildren();
      const line = doc.createElement('p');
      line.textContent = message;
      statusBox.append(line);
      const ids = extractConsolidationKnowledgeIds(result);
      if (ids.length > 0) {
        const idRow = doc.createElement('div');
        idRow.className = 'promoted-id-list';
        for (const knowledgeId of ids) {
          const idButton = doc.createElement('button');
          idButton.type = 'button';
          idButton.className = 'promoted-id-button';
          idButton.textContent = knowledgeId;
          idButton.onclick = () => {
            if (deps.selectKnowledge) deps.selectKnowledge(knowledgeId);
            else emitSelectKnowledge(knowledgeId);
          };
          idRow.append(idButton);
        }
        statusBox.append(idRow);
      }
    }
    await refreshHarnessPanel(deps);
    await loadContextDecisionSummary(deps);
  } catch (error) {
    if (statusBox) {
      statusBox.textContent = `${dryRun ? '预演结算' : '正式结算'}失败：${errorText(error)}（原暂存列表已保留，可重试）`;
    }
  } finally {
    if (triggerButton) triggerButton.disabled = false;
  }
}
