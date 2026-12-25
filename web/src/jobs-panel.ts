/**
 * [修改内容→影响范围→验证方式] 持久任务列表、取消、原参数重试与只读重接管轮询（三态超时文案）；
 * 只写 #jobs-list 与 #jobs-status-note；验证：workbench-features.test.mjs + tsc --noEmit。
 * 副作用说明：重接管在途 Set 在完成后清理；本模块不自建常驻定时器，列表轮询由 features 统一管理。
 */
import { jobStateLabel } from './present';
import type { ApiCall, PostJsonCall } from './review-panel';

export interface JobsDeps {
  api: ApiCall;
  postJson: PostJsonCall;
  document?: Document;
}

export interface JobRowLike {
  job_id?: string;
  id?: string;
  kind?: string;
  state?: string;
  progress?: unknown;
  error?: string | null;
  params?: Record<string, unknown>;
  result?: unknown;
}

const TERMINAL_STATES = new Set(['succeeded', 'completed', 'failed', 'cancelled']);

export function parseJobProgress(progress: unknown): {
  stage?: string;
  label?: string;
  completed?: number;
  total?: number;
  text: string;
} {
  if (progress === undefined || progress === null || progress === '') return { text: '' };
  if (typeof progress === 'string' && progress.trim() === 'done') return { text: '已完成' };
  let parsed: unknown = progress;
  if (typeof progress === 'string') {
    try {
      parsed = JSON.parse(progress);
    } catch {
      return { text: progress };
    }
  }
  if (parsed === 'done') return { text: '已完成' };
  if (typeof parsed === 'string') {
    return parsed.trim() ? { text: parsed } : { text: String(progress) };
  }
  if (parsed && typeof parsed === 'object') {
    const record = parsed as Record<string, unknown>;
    const stage = typeof record.stage === 'string' && record.stage.trim() ? record.stage : undefined;
    const label = typeof record.label === 'string' && record.label.trim() ? record.label : undefined;
    const completed = typeof record.completed === 'number' ? record.completed : undefined;
    const total = typeof record.total === 'number' ? record.total : undefined;
    if (stage || label) {
      let text = label && stage && label !== stage ? `${label}（${stage}）` : (label ?? stage ?? '');
      if (completed !== undefined && total !== undefined) text += ` ${completed}/${total}`;
      return { stage, label, completed, total, text };
    }
  }
  const raw = typeof progress === 'string' ? progress : JSON.stringify(progress);
  return { text: raw };
}

export function jobActionFlags(job: { state?: string | null }) {
  const state = job.state ?? '';
  const active = state === 'queued' || state === 'running';
  return {
    canCancel: active,
    canRetry: state === 'failed' || state === 'cancelled',
    canReattach: active,
  };
}

export function jobTimeoutMessage(
  lastState: string | null | undefined,
  error?: string | null,
): string {
  const label = jobStateLabel(lastState, true, error);
  const detail = label === '已失败' && error ? `：${error}` : '';
  return `${label}${detail}；可在左侧任务列表刷新`;
}

function terminalJobMessage(job: JobRowLike): string {
  const label = jobStateLabel(job.state, false, job.error);
  const suffix = job.state === 'failed' && job.error ? `：${job.error}` : '';
  return `${label}${suffix}；可在左侧任务列表刷新`;
}

export async function pollExistingJob(
  jobId: string,
  deps: { api: ApiCall },
  options: {
    timeoutMs?: number;
    intervalMs?: number;
    sleep?: (ms: number) => Promise<void>;
    now?: () => number;
    onProgress?: (job: JobRowLike) => void;
  } = {},
): Promise<{ job: JobRowLike | null; timedOut: boolean; message: string }> {
  const timeoutMs = options.timeoutMs ?? 2 * 60 * 1000;
  const intervalMs = options.intervalMs ?? 1500;
  const sleep = options.sleep ?? ((ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms)));
  const now = options.now ?? (() => Date.now());
  const startedAt = now();
  let lastJob: JobRowLike | null = null;
  let lastState: string | null = null;
  let lastError: string | null = null;

  while (true) {
    try {
      const job = (await deps.api(`/jobs/${encodeURIComponent(jobId)}`)) as JobRowLike;
      lastJob = job;
      lastState = job.state ?? null;
      lastError = job.error ?? null;
      options.onProgress?.(job);
      if (TERMINAL_STATES.has(job.state ?? '')) {
        return { job, timedOut: false, message: terminalJobMessage(job) };
      }
    } catch (error) {
      lastError = error instanceof Error ? error.message : String(error);
      options.onProgress?.({ state: lastState ?? undefined, error: lastError });
    }
    if (now() - startedAt >= timeoutMs) {
      return {
        job: lastJob,
        timedOut: true,
        message: jobTimeoutMessage(lastState, lastError),
      };
    }
    await sleep(intervalMs);
  }
}

let jobsDeps: JobsDeps | null = null;
const watchingJobs = new Set<string>();

function docOf(deps: { document?: Document }): Document {
  return deps.document ?? document;
}

function setStatusNote(deps: JobsDeps, text: string): void {
  const note = docOf(deps).getElementById('jobs-status-note');
  if (note) note.textContent = text;
}

function jobIdOf(job: JobRowLike): string {
  return String(job.job_id ?? job.id ?? '');
}

export function mountJobsPanel(deps: JobsDeps): void {
  jobsDeps = deps;
  const doc = docOf(deps);
  const refreshButton = doc.getElementById('refresh-jobs-button') as HTMLButtonElement | null;
  if (refreshButton) refreshButton.onclick = () => void refreshJobsPanel(deps);
}

export async function refreshJobsPanel(deps?: JobsDeps, options: { quiet?: boolean } = {}): Promise<void> {
  const activeDeps = deps ?? jobsDeps;
  if (!activeDeps) return;
  jobsDeps = activeDeps;
  try {
    const raw = await activeDeps.api('/jobs?limit=50');
    const list = Array.isArray(raw) ? raw : Array.isArray(raw?.jobs) ? raw.jobs : [];
    renderJobsList(list);
    if (!options.quiet) {
      setStatusNote(activeDeps, `已加载 ${list.length} 个持久任务；运行中的任务每 25 秒自动刷新`);
    }
  } catch (error) {
    setStatusNote(
      activeDeps,
      `任务列表加载失败：${error instanceof Error ? error.message : String(error)}`,
    );
  }
}

function renderJobsList(jobs: JobRowLike[]): void {
  if (!jobsDeps) return;
  const doc = docOf(jobsDeps);
  const container = doc.getElementById('jobs-list');
  if (!container) return;
  container.replaceChildren();
  if (jobs.length === 0) {
    const empty = doc.createElement('p');
    empty.className = 'empty-note';
    empty.textContent = '暂无持久任务记录。';
    container.append(empty);
    return;
  }

  for (const job of jobs) {
    const id = jobIdOf(job);
    const row = doc.createElement('article');
    row.className = 'job-row proposal-card';
    row.dataset.jobId = id;

    const header = doc.createElement('div');
    header.className = 'proposal-top';
    const kind = doc.createElement('strong');
    kind.textContent = job.kind || '未知任务';
    const stateBadge = doc.createElement('span');
    stateBadge.className = `job-state job-state-${job.state ?? 'unknown'} proposal-badge`;
    stateBadge.textContent = jobStateLabel(job.state, false, job.error);
    header.append(kind, stateBadge);
    row.append(header);

    const progress = doc.createElement('p');
    progress.className = 'job-progress';
    progress.textContent = parseJobProgress(job.progress).text || '暂无进度';
    row.append(progress);

    if (job.error) {
      const errorLine = doc.createElement('p');
      errorLine.className = 'proposal-errors job-error';
      errorLine.textContent = String(job.error);
      row.append(errorLine);
    }

    const flags = jobActionFlags(job);
    const actions = doc.createElement('div');
    actions.className = 'job-actions proposal-actions';
    if (flags.canCancel) {
      const cancel = doc.createElement('button');
      cancel.type = 'button';
      cancel.textContent = '取消';
      cancel.onclick = async () => {
        cancel.disabled = true;
        try {
          await jobsDeps!.postJson(`/jobs/${encodeURIComponent(id)}/cancel`, {});
          setStatusNote(jobsDeps!, `已向任务 ${id} 发送取消请求`);
          await refreshJobsPanel(jobsDeps!, { quiet: true });
        } catch (error) {
          cancel.disabled = false;
          setStatusNote(jobsDeps!, `取消失败：${error instanceof Error ? error.message : String(error)}`);
        }
      };
      actions.append(cancel);
    }
    if (flags.canRetry) {
      const retry = doc.createElement('button');
      retry.type = 'button';
      retry.textContent = '按原参数重试';
      retry.onclick = async () => {
        retry.disabled = true;
        try {
          const created = (await jobsDeps!.postJson('/jobs', {
            kind: job.kind,
            params: job.params ?? {},
          })) as JobRowLike;
          const newId = jobIdOf(created) || id;
          setStatusNote(jobsDeps!, `已重新提交任务 ${newId}（沿用原 params）`);
          await refreshJobsPanel(jobsDeps!, { quiet: true });
          void watchExistingJob(newId);
        } catch (error) {
          retry.disabled = false;
          setStatusNote(jobsDeps!, `重试提交失败：${error instanceof Error ? error.message : String(error)}`);
        }
      };
      actions.append(retry);
    }
    if (flags.canReattach) {
      const reattach = doc.createElement('button');
      reattach.type = 'button';
      reattach.textContent = '重接管轮询';
      reattach.onclick = () => void watchExistingJob(id);
      actions.append(reattach);
    }
    row.append(actions);
    container.append(row);
  }
}

export async function watchExistingJob(jobId: string): Promise<void> {
  if (!jobsDeps || !jobId || watchingJobs.has(jobId)) return;
  const deps = jobsDeps;
  watchingJobs.add(jobId);
  try {
    const result = await pollExistingJob(jobId, deps, {
      onProgress: (job) => {
        const progressText = parseJobProgress(job.progress).text;
        setStatusNote(
          deps,
          `重接管 ${jobId}：${jobStateLabel(job.state, false, job.error)}${progressText ? ` · ${progressText}` : ''}`,
        );
      },
    });
    setStatusNote(deps, result.message);
    await refreshJobsPanel(deps, { quiet: true });
  } finally {
    watchingJobs.delete(jobId);
  }
}
