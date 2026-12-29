/**
 * [修改内容→影响范围→验证方式] 组合并挂载阶段3六个功能面板、左 tab 刷新、曝光上报与任务定时刷新；
 * 不修改 query/selectedId/reviewDrafts，不接管布局 hidden 切换；验证：workbench-features.test.mjs + tsc。
 * 副作用状态声明：定时器、window/document 事件订阅由 cleanup 对称销毁，并在 beforeunload 与 stopWorkbenchFeatures 释放。
 */
import { state } from './state';
import { api, postJson } from './api';
import {
  mountReviewPanel,
  refreshDuePanel,
  bindDetailMemoryActions,
  emitSelectKnowledge,
  type ReviewMemoryScope,
} from './review-panel';
import {
  mountGovernancePanel,
  refreshGovernancePanel,
  openGovernanceProposal,
} from './governance-panel';
import { mountJobsPanel, refreshJobsPanel } from './jobs-panel';
import { mountHarnessPanel, refreshHarnessPanel } from './harness-panel';
import { mountImportPanel } from './import-panel';

interface WorkbenchFeatureState {
  memoryScope?: ReviewMemoryScope | null;
  leftTab?: string;
  reviewDrafts?: Record<string, string>;
  selectedId?: string | null;
  detail?: any;
  outcome?: any;
  query?: string;
}

type TabKey = 'search' | 'review' | 'governance' | 'jobs' | 'harness' | 'brain' | 'unknown';

const JOBS_POLL_INTERVAL_MS = 25_000;
let cleanupMounted: (() => void) | null = null;

function normalizedTab(raw: string | undefined, labelText = ''): TabKey {
  const value = (raw ?? '').trim().toLowerCase();
  if (['review', 'due', 'memory-review'].includes(value)) return 'review';
  if (['governance', 'proposals', 'proposal', 'workshop', 'pending-review'].includes(value)) {
    return 'governance';
  }
  if (['jobs', 'job', 'tasks', 'task'].includes(value)) return 'jobs';
  if (['harness', 'connect', 'captures', 'access'].includes(value)) return 'harness';
  if (value === 'search') return 'search';
  if (value === 'brain' || labelText.includes('第三大脑')) return 'brain';
  if (labelText.includes('复习')) return 'review';
  if (labelText.includes('审核') || labelText.includes('提案')) return 'governance';
  if (labelText.includes('任务')) return 'jobs';
  if (labelText.includes('接入')) return 'harness';
  return 'unknown';
}

function buildPanelDeps() {
  const sharedState = state as unknown as WorkbenchFeatureState;
  return {
    api,
    postJson,
    state: sharedState,
    selectKnowledge: (id: string) => emitSelectKnowledge(id),
  };
}

/** 左 tab 切换后只拉取对应面板数据；绝不清空 query、reviewDrafts 或 selectedId。 */
export async function refreshWorkbenchFeatures(tab?: string): Promise<void> {
  const deps = buildPanelDeps();
  const requested = tab ?? (state as unknown as WorkbenchFeatureState).leftTab;
  const key = normalizedTab(requested);
  switch (key) {
    case 'review':
      await refreshDuePanel(deps);
      return;
    case 'governance':
      await refreshGovernancePanel(deps);
      return;
    case 'jobs':
      await refreshJobsPanel(deps, { quiet: true });
      return;
    case 'harness':
      await refreshHarnessPanel(deps);
      return;
    case 'search':
      if (tab !== undefined) return;
      await Promise.allSettled([
        refreshDuePanel(deps),
        refreshGovernancePanel(deps),
        refreshJobsPanel(deps, { quiet: true }),
        refreshHarnessPanel(deps),
      ]);
      return;
    case 'brain':
      // 「第三大脑」子工作台由 brain-workbench.ts 按子 tab 自行加载，避免触发其他面板刷新。
      return;
    default:
      await Promise.allSettled([
        refreshDuePanel(deps),
        refreshGovernancePanel(deps),
        refreshJobsPanel(deps, { quiet: true }),
        refreshHarnessPanel(deps),
      ]);
  }
}

export function stopWorkbenchFeatures(): void {
  cleanupMounted?.();
}

/**
 * Deduplicate search-card exposure reports by operationId. IDs rendered while
 * the search tab is hidden are not reported (and are not marked as reported).
 */
export function createSearchExposureHandler(
  send: (path: string, body: any) => Promise<unknown>,
  doc: Document,
  getDefaultScope: () => unknown = () => null,
): (event: Event) => void {
  const reportedByOperation = new Map<string, Set<string>>();
  return (event: Event) => {
    if (doc.getElementById('left-tab-search')?.classList.contains('hidden')) return;
    const detail = (event as CustomEvent).detail ?? {};
    const operationId = String(detail.operationId ?? '');
    const ids: string[] = Array.isArray(detail.ids)
      ? detail.ids.filter((id: unknown): id is string => typeof id === 'string' && id.length > 0)
      : [];
    if (!operationId || ids.length === 0) return;
    const reported = reportedByOperation.get(operationId) ?? new Set<string>();
    const freshIds: string[] = Array.from(new Set(ids.filter((id) => !reported.has(id))));
    if (freshIds.length === 0) return;
    for (const id of freshIds) reported.add(id);
    reportedByOperation.set(operationId, reported);

    const memoryScope = detail.memoryScope !== undefined ? detail.memoryScope : getDefaultScope();
    void send(`/search/${encodeURIComponent(operationId)}/exposed`, {
      knowledge_ids: freshIds,
      memory_scope: memoryScope,
    }).catch((error: unknown) => {
      const status = (error as { status?: number } | null)?.status;
      const message = error instanceof Error ? error.message : String(error);
      if (status === 401 || status === 403 || /\b(401|403)\b/.test(message)) return;
      console.warn('[workbench] 记录结果卡曝光失败（不影响界面操作）', error);
    });
  };
}

export async function mountWorkbenchFeatures(): Promise<void> {
  const deps = buildPanelDeps();
  mountReviewPanel(deps);
  mountGovernancePanel(deps);
  mountJobsPanel(deps);
  mountHarnessPanel(deps);
  mountImportPanel(deps);
  bindDetailMemoryActions(deps);

  if (!cleanupMounted) {
    const cleanups: Array<() => void> = [];
    const win = window;
    const doc = document;

    doc.querySelectorAll<HTMLElement>('[data-workbench-tab]').forEach((button) => {
      const onClick = () => {
        const key = normalizedTab(
          button.getAttribute('data-workbench-tab') ?? '',
          button.textContent ?? '',
        );
        // 等布局组 click 处理器先更新 leftTab 与 hidden，再异步拉取对应数据。
        win.setTimeout(() => {
          if (key !== 'unknown') void refreshWorkbenchFeatures(key);
        }, 0);
      };
      button.addEventListener('click', onClick);
      cleanups.push(() => button.removeEventListener('click', onClick));
    });

    const onSearchRendered = createSearchExposureHandler(
      // [修改内容→影响范围→验证方式] 后台曝光回执 401/403 由上层 catch 静默忽略，不触发全局登录框
      (path, body) => postJson(path, body, { suppressUnauthorizedPrompt: true }),
      doc,
      () => deps.state.memoryScope ?? null,
    );
    win.addEventListener('gswiki:search-rendered', onSearchRendered);
    cleanups.push(() => win.removeEventListener('gswiki:search-rendered', onSearchRendered));

    const onProposalOpen = (event: Event) => {
      const detail = (event as CustomEvent).detail;
      const proposalId =
        typeof detail === 'string' ? detail : String(detail?.proposalId ?? detail?.id ?? '');
      if (proposalId) void openGovernanceProposal(proposalId, deps);
    };
    win.addEventListener('gswiki:proposal-open', onProposalOpen);
    cleanups.push(() => win.removeEventListener('gswiki:proposal-open', onProposalOpen));

    const onWorkshopChanged = () => {
      void refreshGovernancePanel(deps);
    };
    win.addEventListener('gswiki:workshop-changed', onWorkshopChanged);
    cleanups.push(() => win.removeEventListener('gswiki:workshop-changed', onWorkshopChanged));

    const timer = win.setInterval(() => {
      if (doc.visibilityState !== 'hidden') {
        void refreshJobsPanel(deps, { quiet: true });
      }
    }, JOBS_POLL_INTERVAL_MS);
    cleanups.push(() => win.clearInterval(timer));

    const onVisibilityChange = () => {
      if (doc.visibilityState === 'visible') {
        void refreshJobsPanel(deps, { quiet: true });
      }
    };
    doc.addEventListener('visibilitychange', onVisibilityChange);
    cleanups.push(() => doc.removeEventListener('visibilitychange', onVisibilityChange));

    const onBeforeUnload = () => stopWorkbenchFeatures();
    win.addEventListener('beforeunload', onBeforeUnload);
    cleanups.push(() => win.removeEventListener('beforeunload', onBeforeUnload));

    cleanupMounted = () => {
      for (const dispose of cleanups.splice(0).reverse()) dispose();
      cleanupMounted = null;
    };
  }

  await Promise.allSettled([
    refreshDuePanel(deps),
    refreshGovernancePanel(deps),
    refreshJobsPanel(deps, { quiet: true }),
    refreshHarnessPanel(deps),
  ]);
}
