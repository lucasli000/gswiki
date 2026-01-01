/** Durable job client: enqueue (202), then poll until terminal.
 *
 * Long operations used to run inside the request and were aborted by the page's
 * global 30s timeout. The server may commit them anyway, so the UI showed a
 * failure for work that actually happened. A job id removes that ambiguity.
 */
import { api, postJson } from './api';

export interface Job {
  job_id: string;
  kind: string;
  state: 'queued' | 'running' | 'succeeded' | 'failed' | 'cancelled';
  progress: string | null;
  error: string | null;
  result: unknown;
}

const TERMINAL = new Set(['succeeded', 'failed', 'cancelled']);

export async function startJob(kind: string, params: Record<string, unknown> = {}): Promise<Job> {
  return postJson<Job>('/jobs', { kind, params }, { timeoutMs: 15_000 });
}

export async function waitForJob(
  jobId: string,
  onProgress?: (job: Job) => void,
  timeoutMs = 45 * 60 * 1000,
): Promise<Job> {
  const started = Date.now();
  while (true) {
    const job = await api<Job>(`/jobs/${encodeURIComponent(jobId)}`, undefined, {
      timeoutMs: 15_000,
    });
    onProgress?.(job);
    if (TERMINAL.has(job.state)) {
      if (job.state !== 'succeeded') {
        throw new Error(job.error || `作业${job.state === 'cancelled' ? '已取消' : '失败'}`);
      }
      return job;
    }
    if (Date.now() - started > timeoutMs) {
      throw new Error('作业等待超时；服务端可能仍在运行，稍后可在作业列表查看');
    }
    await new Promise((resolve) => setTimeout(resolve, 1000));
  }
}

export async function runJob<T = unknown>(
  kind: string,
  params: Record<string, unknown> = {},
  onProgress?: (job: Job) => void,
): Promise<T> {
  const job = await startJob(kind, params);
  const finished = await waitForJob(job.job_id, onProgress);
  return finished.result as T;
}
