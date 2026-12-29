//! 设置面板：模型角色配置、向量索引状态与操作。

import { element, toast, setLoading } from './state';
import { api } from './api';
import { runJob } from './jobs';
import { formatConfigSourceText } from './present';
import type { SettingsResponse, ProviderStatus } from './types';

export const ROLE_FIELDS: Record<string, string[]> = {
  embedding: ['provider', 'base_url', 'model', 'dim'],
  rerank: ['provider', 'base_url', 'model', 'top_n'],
  llm: ['provider', 'base_url', 'model', 'max_output_tokens'],
};

let settingsCache: SettingsResponse | null = null;

export function settingsCard(role: string): HTMLElement {
  return document.querySelector(`.settings-role[data-role="${role}"]`) as HTMLElement;
}

export function settingsField(role: string, field: string): HTMLInputElement | HTMLSelectElement {
  return settingsCard(role).querySelector(`[data-field="${field}"]`) as HTMLInputElement;
}

export async function loadSettings() {
  try {
    const settings = await api<SettingsResponse>('/settings/models');
    settingsCache = settings;
    element('settings-path').textContent = formatConfigSourceText(settings);
    ROLE_FIELDS.embedding.concat(['allow_remote']).forEach(() => undefined);
    (Object.keys(ROLE_FIELDS) as string[]).forEach((role) => {
      const config = (settings.config[role] ?? {}) as Record<string, unknown>;
      ROLE_FIELDS[role].forEach((field) => {
        const input = settingsField(role, field);
        if (!input || config[field] === undefined) return;
        (input as HTMLInputElement).value = String(config[field]);
      });
      const remote = settingsCard(role).querySelector('[data-field="allow_remote"]') as HTMLInputElement | null;
      if (remote) remote.checked = Boolean(config.allow_remote);
      const keyInput = settingsField(role, 'api_key') as HTMLInputElement | null;
      if (keyInput) {
        const key = config.api_key as { configured: boolean; mask: string | null } | undefined;
        keyInput.value = '';
        keyInput.placeholder = key?.configured ? `已配置 ${key.mask}` : '未配置';
      }
      renderRoleStatus(role, settings.status.find((entry) => entry.role === role));
    });
    renderVectorState(settings.vectors);
    if (settings.warnings.length > 0) {
      const warning = document.createElement('div');
      warning.className = 'settings-warning';
      warning.textContent = settings.warnings.join('；');
      const scroll = document.querySelector('#settings-drawer .drawer-scroll');
      scroll?.prepend(warning);
    }
  } catch (error) {
    toast(error instanceof Error ? error.message : String(error));
  }
}

export function renderRoleStatus(role: string, status: ProviderStatus | undefined) {
  const badge = document.querySelector(`[data-badge="${role}"]`) as HTMLElement | null;
  if (!badge) return;
  badge.className = 'settings-badge';
  if (!status) { badge.textContent = '未知'; return; }
  const state = status.state;
  if (state.state === 'disabled') { badge.textContent = '未配置'; return; }
  if (state.state === 'ready') {
    badge.classList.add('ok');
    badge.textContent = `已连接 ${state.latency_ms ?? 0}ms`;
    return;
  }
  if (state.state === 'unverified') {
    badge.classList.add('warn');
    badge.textContent = '未验证';
    return;
  }
  badge.classList.add('bad');
  badge.textContent = state.stage ? `失败：${state.stage}` : '失败';
  badge.title = state.message ?? '';
}

export function renderVectorState(vectors: SettingsResponse['vectors']) {
  const box = element('settings-vector-state');
  box.replaceChildren();
  const labels: Record<string, [string, string]> = {
    ready: ['语义检索已就绪', 'ok'],
    stale: ['向量与当前模型不匹配，语义检索已关闭', 'bad'],
    empty: ['尚未建立向量', 'warn'],
    disabled: ['未配置 embedding', ''],
  };
  const [text, cls] = labels[vectors.lifecycle] ?? ['未知状态', ''];
  const chip = document.createElement('span');
  if (cls) chip.classList.add(cls);
  chip.textContent = text;
  box.append(chip);
  const counter = document.createElement('span');
  counter.textContent = `${vectors.vectors} 条向量`;
  box.append(counter);
  if (vectors.lifecycle === 'stale' && vectors.index_model) {
    const detail = document.createElement('span');
    detail.classList.add('warn');
    detail.textContent = `索引：${vectors.index_model}/${vectors.index_dim} → 当前：${vectors.provider_model}/${vectors.provider_dim}`;
    box.append(detail);
  }
}

export async function saveRole(role: string) {
  const payload: Record<string, unknown> = {};
  const rolePayload: Record<string, unknown> = {};
  ROLE_FIELDS[role].forEach((field) => {
    const input = settingsField(role, field);
    if (!input || input.value === '') return;
    rolePayload[field] = field === 'dim' || field === 'top_n' || field === 'max_output_tokens'
      ? Number(input.value)
      : input.value;
  });
  const remote = settingsCard(role).querySelector('[data-field="allow_remote"]') as HTMLInputElement | null;
  if (remote) rolePayload.allow_remote = remote.checked;
  const keyInput = settingsField(role, 'api_key') as HTMLInputElement | null;
  if (keyInput && keyInput.value.trim() !== '') rolePayload.api_key = keyInput.value.trim();
  payload[role] = rolePayload;
  payload.apply = true;
  try {
    const result = await api<{ embedding_identity_changed: boolean; note: string }>('/settings/models', {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
    });
    toast(result.embedding_identity_changed ? '已保存；embedding 变更，需重建向量' : '已保存并应用');
    await loadSettings();
  } catch (error) {
    toast(error instanceof Error ? error.message : String(error));
  }
}

export async function probeRole(role: string) {
  try {
    const result = await api<{ state: { state: string }; hint: string; elapsed_ms: number }>(
      '/settings/models/probe',
      { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ role }) },
    );
    toast(`${role}: ${result.state.state} · ${result.elapsed_ms}ms · ${result.hint}`);
    await loadSettings();
  } catch (error) {
    toast(error instanceof Error ? error.message : String(error));
  }
}

export async function vectorAction(action: 'adopt' | 'rebuild' | 'clear') {
  const endpoints: Record<string, [string, string]> = {
    adopt: ['/models/vectors/adopt', JSON.stringify({ confirm: true })],
    rebuild: ['/models/vectors/rebuild', '{}'],
    clear: ['/models/vectors/clear', '{}'],
  };
  const [path, body] = endpoints[action];
  if (action !== 'adopt' && !window.confirm('这会重建或清空语义索引，可能需要较长时间。继续？')) return;
  try {
    if (action === 'rebuild') {
      // Long work belongs to the job queue: a page-level timeout must not abort a job
      // that the server would keep running anyway.
      toast('已提交向量重建作业…');
      await runJob('vectors.rebuild', {}, (job) => {
        if (job.state === 'running') toast(`向量重建中：${job.progress ?? '运行中'}`);
      });
    } else {
      toast('处理中…');
      await api(path, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body });
    }
    toast('完成');
    await loadSettings();
  } catch (error) {
    toast(error instanceof Error ? error.message : String(error));
  }
}

export function bindSettings() {
  document.querySelectorAll<HTMLButtonElement>('[data-action="probe"]').forEach((button) => {
    button.addEventListener('click', () => void probeRole(button.dataset.role ?? ''));
  });
  document.querySelectorAll<HTMLButtonElement>('[data-action="save"]').forEach((button) => {
    button.addEventListener('click', () => void saveRole(button.dataset.role ?? ''));
  });
  document.querySelectorAll<HTMLButtonElement>('[data-action="adopt"],[data-action="rebuild"],[data-action="clear"]').forEach((button) => {
    const action = button.dataset.action as 'adopt' | 'rebuild' | 'clear';
    button.addEventListener('click', () => void vectorAction(action));
  });
}

/* ---------------------------- Governance ops ---------------------------- */




/** Skill catalogue governance: what exists, what is risky, what disagrees. */
