/**
 * [修改内容→影响范围→验证方式] 文档导入与合成示例加载、四阶段进度、失败阶段重试与完成后自动检索选中；
 * 只写导入对话框、#import-progress 与成功后搜索框/状态；验证：workbench-features.test.mjs + tsc。
 * 副作用说明：仅按钮 onclick/表单 onsubmit 覆写与请求在途布尔锁（finally 释放），无定时器泄漏。
 */
import { emitSelectKnowledge } from './review-panel';
import type { ApiCall, PostJsonCall } from './review-panel';

export interface ImportDeps {
  api: ApiCall;
  postJson: PostJsonCall;
  state?: { query?: string };
  document?: Document;
  intervalMs?: number;
  timeoutMs?: number;
  successCloseDelayMs?: number;
  sleep?: (ms: number) => Promise<void>;
}

/** Delay after a successful four-stage import so users can read the done state. */
export const successCloseDelayMs = 1000;

export type ImportStageKey = 'parse' | 'evidence' | 'index' | 'searchable';
export type ImportStageStatus = 'pending' | 'active' | 'done' | 'failed';

export const IMPORT_STAGES: Array<{ key: ImportStageKey; label: string }> = [
  { key: 'parse', label: '解析' },
  { key: 'evidence', label: '证据' },
  { key: 'index', label: '索引' },
  { key: 'searchable', label: '可检索' },
];

export function mapImportProgress(
  progress: unknown,
  jobState?: string,
): {
  stages: Array<{ key: ImportStageKey; label: string; status: ImportStageStatus }>;
  percent: number;
  label: string;
  currentStage: ImportStageKey | 'unknown';
  unknownStage?: string;
} {
  let parsed: any = progress;
  if (typeof progress === 'string') {
    try {
      parsed = JSON.parse(progress);
    } catch {
      parsed = progress === 'failed' ? {} : { stage: progress };
    }
  }

  const doneFlag =
    progress === 'done' ||
    progress === '"done"' ||
    parsed === 'done' ||
    jobState === 'succeeded' ||
    jobState === 'completed';
  const failedFlag =
    jobState === 'failed' ||
    jobState === 'cancelled' ||
    progress === 'failed' ||
    parsed === 'failed';

  const record = parsed && typeof parsed === 'object' ? parsed : {};
  const stageKey = typeof record.stage === 'string' ? record.stage : '';
  let index = IMPORT_STAGES.findIndex((stage) => stage.key === stageKey);
  const completed =
    typeof record.completed === 'number' && Number.isFinite(record.completed)
      ? record.completed
      : index >= 0
        ? index + 1
        : doneFlag
          ? 4
          : 1;
  const total = typeof record.total === 'number' && record.total > 0 ? record.total : 4;
  if (index < 0 && failedFlag) {
    return {
      stages: IMPORT_STAGES.map((stage) => ({ ...stage, status: 'pending' as const })),
      percent: Math.max(0, Math.min(100, Math.round((completed / total) * 100))),
      label: '失败阶段未提供',
      currentStage: 'unknown',
      unknownStage: '失败阶段未提供',
    };
  }
  if (index < 0) index = Math.max(0, Math.min(3, Math.floor(completed) - 1));

  const status: ImportStageStatus[] = IMPORT_STAGES.map((_, position) => {
    if (doneFlag) return 'done';
    if (position < index) return 'done';
    if (position === index) return failedFlag ? 'failed' : 'active';
    return 'pending';
  });

  const label =
    (typeof record.label === 'string' && record.label) || IMPORT_STAGES[index].label;
  const percent = doneFlag
    ? 100
    : Math.max(0, Math.min(100, Math.round((completed / total) * 100)));

  return {
    stages: IMPORT_STAGES.map((stage, position) => ({
      key: stage.key,
      label: stage.label,
      status: status[position],
    })),
    percent,
    label,
    currentStage: IMPORT_STAGES[index].key,
  };
}

export function importResultSummary(job: any): {
  firstKnowledgeId: string;
  queryHint: string;
  sourceKind: string;
  sourceLabel: string;
} {
  const result = job?.result ?? job ?? {};
  const firstKnowledgeId = String(
    result.first_knowledge_id ??
      (Array.isArray(result.knowledge_ids) ? result.knowledge_ids[0] : '') ??
      '',
  );
  const queryHint = String(result.query_hint ?? firstKnowledgeId ?? '');
  const sourceKind = String(result.source_kind ?? 'real');
  return {
    firstKnowledgeId,
    queryHint,
    sourceKind,
    sourceLabel: sourceKind === 'synthetic' ? '合成示例数据' : '真实文档数据',
  };
}

export function buildDocumentImportBody(filename: string, text: string): {
  filename: string;
  text: string;
} {
  return { filename: filename.trim() || 'document.md', text };
}

export function buildDemoJobBody(): { kind: string; params: Record<string, never> } {
  return { kind: 'demo.load', params: {} };
}

const TERMINAL = new Set(['succeeded', 'completed', 'failed', 'cancelled']);
let pollGeneration = 0;
let activeDismissImport: (() => void) | null = null;

function docOf(deps: { document?: Document }): Document {
  return deps.document ?? document;
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function openImportDialog(deps: ImportDeps): void {
  const dialog = docOf(deps).getElementById('import-dialog') as HTMLDialogElement | null;
  if (!dialog) return;
  dialog.classList.remove('hidden');
  (dialog as HTMLDialogElement & { hidden?: boolean }).hidden = false;
  dialog.setAttribute('aria-hidden', 'false');
  if (typeof dialog.showModal === 'function') {
    try {
      if (!dialog.open) dialog.showModal();
    } catch {
      dialog.setAttribute('open', '');
    }
  }
}

function closeImportDialog(deps: { document?: Document } = {}): void {
  const dialog = docOf(deps).getElementById('import-dialog') as HTMLDialogElement | null;
  if (!dialog) return;
  dialog.classList.add('hidden');
  (dialog as HTMLDialogElement & { hidden?: boolean }).hidden = true;
  dialog.setAttribute('aria-hidden', 'true');
  if (typeof dialog.close === 'function') {
    try {
      if (dialog.open) dialog.close();
    } catch {
      dialog.removeAttribute('open');
    }
  } else {
    dialog.removeAttribute('open');
  }
}

/** [修改内容→影响范围→验证方式] Esc/遮罩/cancel/关闭按钮共用取消轮询并隐藏弹窗的入口。 */
export function dismissImportDialog(deps?: ImportDeps): void {
  if (!deps && activeDismissImport) {
    activeDismissImport();
    return;
  }
  pollGeneration += 1;
  closeImportDialog(deps ?? {});
}

export function mountImportPanel(deps: ImportDeps): void {
  const doc = docOf(deps);
  let running = false;
  let lastAction: (() => Promise<any>) | null = null;
  let lastProgress: any = null;
  let lastJobState: string | undefined;

  const renderProgress = (options: {
    errorMessage?: string;
    canRetry?: boolean;
    doneMessage?: string;
  } = {}) => {
    const box = doc.getElementById('import-progress');
    if (!box) return;
    box.replaceChildren();
    const mapped = mapImportProgress(lastProgress, options.doneMessage ? 'succeeded' : lastJobState);

    const summary = doc.createElement('p');
    summary.className = 'import-stage-summary';
    summary.textContent = options.doneMessage
      ? `${options.doneMessage}（${mapped.percent}%）`
      : `${mapped.label} · ${mapped.percent}%`;
    box.append(summary);

    const list = doc.createElement('ol');
    list.className = 'import-stages';
    const statusNames: Record<ImportStageStatus, string> = {
      done: '已完成',
      active: '进行中',
      failed: '失败',
      pending: '等待',
    };
    for (const stage of mapped.stages) {
      const item = doc.createElement('li');
      item.className = `import-stage import-stage-${stage.status}`;
      item.dataset.stage = stage.key;
      item.dataset.status = stage.status;
      item.classList.toggle('active', stage.status === 'active');
      item.classList.toggle('done', stage.status === 'done');
      item.textContent = `${stage.label} · ${statusNames[stage.status]}`;
      list.append(item);
    }
    box.append(list);

    if (options.errorMessage) {
      const errorNode = doc.createElement('p');
      errorNode.className = 'import-error proposal-errors';
      errorNode.textContent = options.errorMessage;
      box.append(errorNode);
    }
    if (options.canRetry && lastAction) {
      const retryButton = doc.createElement('button');
      retryButton.type = 'button';
      retryButton.className = 'import-retry-button';
      retryButton.textContent = '重试';
      retryButton.disabled = running;
      retryButton.onclick = () => void executeLastAction();
      box.append(retryButton);
    }
  };

  const executeLastAction = async () => {
    if (running || !lastAction) return;
    running = true;
    lastProgress = null;
    lastJobState = 'queued';
    const generation = ++pollGeneration;
    const isActive = () => generation === pollGeneration;
    setButtonsDisabled(true);
    renderProgress();
    try {
      const created = await lastAction();
      const jobId = String(created?.job_id ?? created?.job?.job_id ?? '');
      if (!jobId) throw new Error('服务端未返回 job_id');
      const finished = await pollImportJob(jobId, deps, (job) => {
        if (job.progress !== undefined && job.progress !== null && job.progress !== 'failed') {
          lastProgress = job.progress;
        }
        lastJobState = job.state;
        renderProgress();
      }, isActive);
      if (finished.cancelled || !isActive()) return;
      lastJobState = finished.job.state;
      if (!finished.timedOut && (finished.job.state === 'succeeded' || finished.job.state === 'completed')) {
        const summary = importResultSummary(finished.job);
        renderProgress({
          doneMessage: `导入完成 · ${summary.sourceLabel}${summary.queryHint ? ` · 正在检索“${summary.queryHint}”` : ''}`,
        });
        const detailStatus = doc.getElementById('memory-action-status');
        if (detailStatus) {
          detailStatus.textContent = `导入完成：${summary.sourceLabel}，已自动检索并选中首条知识`;
        }
        const delayMs = deps.successCloseDelayMs ?? successCloseDelayMs;
        if (delayMs > 0) {
          const sleep = deps.sleep ?? ((ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms)));
          await sleep(delayMs);
          if (!isActive()) return;
        }
        closeImportDialog(deps);
        completeSearchAndSelect(doc, summary);
        return;
      }
      const failedStage = mapImportProgress(lastProgress, 'failed').currentStage;
      const stageLabel = IMPORT_STAGES.find((stage) => stage.key === failedStage)?.label;
      const reason = finished.timedOut
        ? finished.message
        : finished.job.error || finished.message || '任务未完成';
      renderProgress({
        errorMessage: finished.timedOut
          ? `导入超时：${reason}`
          : failedStage === 'unknown' || !stageLabel
            ? `失败阶段未提供：${reason}`
            : `阶段「${stageLabel}」失败：${reason}`,
        canRetry: true,
      });
    } catch (error) {
      if (isActive()) {
        renderProgress({
          errorMessage: `导入提交失败：${errorText(error)}（相同文本重试由后端幂等处理）`,
          canRetry: true,
        });
      }
    } finally {
      if (isActive()) {
        running = false;
        setButtonsDisabled(false);
        const retry = doc.querySelector('.import-retry-button') as HTMLButtonElement | null;
        if (retry) retry.disabled = false;
      }
    }
  };

  const setButtonsDisabled = (disabled: boolean) => {
    for (const id of ['import-submit-button', 'demo-load-button']) {
      const button = doc.getElementById(id) as HTMLButtonElement | null;
      if (button) button.disabled = disabled;
    }
  };

  const submitDocument = () => {
    const filenameInput = doc.getElementById('import-filename') as HTMLInputElement | null;
    const textInput = doc.getElementById('import-text') as HTMLInputElement | null;
    const filename = filenameInput?.value || 'document.md';
    const text = textInput?.value ?? '';
    if (!text.trim()) {
      lastProgress = null;
      lastJobState = 'failed';
      renderProgress({ errorMessage: '请输入要导入的文本内容后再提交' });
      return;
    }
    const body = buildDocumentImportBody(filename, text);
    lastAction = () => deps.postJson('/documents/import', body);
    void executeLastAction();
  };

  const runDemo = () => {
    openImportDialog(deps);
    const body = buildDemoJobBody();
    lastAction = () => deps.postJson('/jobs', body);
    void executeLastAction();
  };

  const openButton = doc.getElementById('import-open-button') as HTMLButtonElement | null;
  const reopen = () => {
    pollGeneration += 1;
    running = false;
    setButtonsDisabled(false);
    openImportDialog(deps);
  };
  if (openButton) openButton.onclick = reopen;
  const welcomeImport = doc.getElementById('welcome-import-button') as HTMLButtonElement | null;
  if (welcomeImport) welcomeImport.onclick = reopen;

  const cancelActivePoll = () => {
    pollGeneration += 1;
    running = false;
    setButtonsDisabled(false);
  };
  const dismiss = () => {
    cancelActivePoll();
    closeImportDialog(deps);
  };
  activeDismissImport = dismiss;
  const dialogElement = doc.getElementById('import-dialog');
  if (
    dialogElement &&
    typeof dialogElement.addEventListener === 'function' &&
    dialogElement.dataset.pollCancelBound !== '1'
  ) {
    dialogElement.dataset.pollCancelBound = '1';
    dialogElement.addEventListener('cancel', (event) => {
      event.preventDefault();
      dismissImportDialog();
    });
  }

  const closeButton = doc.getElementById('import-close-button') as HTMLButtonElement | null;
  if (closeButton) closeButton.onclick = dismiss;

  const form = doc.getElementById('import-form') as HTMLFormElement | null;
  if (form) {
    form.onsubmit = (event) => {
      event.preventDefault();
      submitDocument();
    };
  }
  const submitButton = doc.getElementById('import-submit-button') as HTMLButtonElement | null;
  if (submitButton) {
    submitButton.onclick = (event) => {
      if (form) {
        // form.onsubmit handles button type=submit; only handle plain buttons here.
        if (submitButton.type !== 'submit') {
          event.preventDefault();
          submitDocument();
        }
        return;
      }
      event.preventDefault();
      submitDocument();
    };
  }

  const demoButton = doc.getElementById('demo-load-button') as HTMLButtonElement | null;
  if (demoButton) demoButton.onclick = () => runDemo();
  const welcomeDemo = doc.getElementById('welcome-demo-button') as HTMLButtonElement | null;
  if (welcomeDemo) welcomeDemo.onclick = () => runDemo();
}

function completeSearchAndSelect(
  doc: Document,
  summary: { firstKnowledgeId: string; queryHint: string },
): void {
  const input = doc.getElementById('search-input') as HTMLInputElement | null;
  if (input && summary.queryHint) input.value = summary.queryHint;
  const form = doc.getElementById('search-form') as HTMLFormElement | null;
  if (form && summary.queryHint) {
    if (typeof form.requestSubmit === 'function') form.requestSubmit();
    else form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));
  }
  if (summary.firstKnowledgeId) emitSelectKnowledge(summary.firstKnowledgeId);
}

async function pollImportJob(
  jobId: string,
  deps: ImportDeps,
  onJob: (job: any) => void,
  isActive: () => boolean = () => true,
): Promise<{ job: any; timedOut: boolean; cancelled?: boolean; message: string }> {
  const intervalMs = deps.intervalMs ?? 1000;
  const timeoutMs = deps.timeoutMs ?? 10 * 60 * 1000;
  const sleep = deps.sleep ?? ((ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms)));
  const started = Date.now();
  let lastJob: any = { job_id: jobId, state: 'queued', progress: null };
  while (true) {
    if (!isActive()) return { job: lastJob, timedOut: false, cancelled: true, message: 'cancelled' };
    try {
      lastJob = await deps.api(`/jobs/${encodeURIComponent(jobId)}`);
      if (!isActive()) return { job: lastJob, timedOut: false, cancelled: true, message: 'cancelled' };
      onJob(lastJob);
      if (TERMINAL.has(lastJob.state)) {
        return {
          job: lastJob,
          timedOut: false,
          message: lastJob.error || lastJob.state,
        };
      }
    } catch (error) {
      lastJob = { ...lastJob, error: errorText(error) };
    }
    if (Date.now() - started >= timeoutMs) {
      return {
        job: lastJob,
        timedOut: true,
        message: `任务仍在服务端运行，稍后可在任务列表查看（job ${jobId}）`,
      };
    }
    await sleep(intervalMs);
  }
}
