//! 组合根：启动渲染器、绑定事件、恢复会话、初始化各面板模块。
//! 面板实现已拆分：state/search/detail/workshop/documents/settings/ops/workbench-features。

import './types';
import { state, element, toast, showDrawer, closeDrawer, showLeftPanel, showReader,
  hideReader, applyTheme, download, setRenderer, renderer, emptyScene } from './state';
import { runSearch, clearScene, filteredScene, updateScene, renderResults } from './search';
import { selectKnowledge, renderAudit, switchTab } from './detail';
import { loadWorkshop, exportSnapshot } from './workshop';
import { loadDocuments, locateInDocument } from './documents';
import { loadSettings, bindSettings } from './settings';
import { refreshHealth, loadOps, bindOps } from './ops';
import { api, setBearerToken, setCsrfToken, setUnauthorizedHandler, restoreBearerToken } from './api';
import { loadRenderer } from './lazy-renderer';
import { switchLeftTab, applyListViewMode, memoryScopeForValue, WORKBENCH_TABS, isEditableTarget, type WorkbenchTab } from './workbench-layout';
import { mountWorkbenchFeatures } from './workbench-features';
import { dismissImportDialog } from './import-panel';
import { mountBrainWorkbench, refreshBrainWorkbench } from './brain-workbench';

// [修改内容→影响范围→验证方式] 绑定顶部查询/scope/导入入口、浮窗 tab、列表切换、移动端抽屉与
// gswiki:select-knowledge 事件；Escape/rail 只收 overlay 与抽屉，不清 selectedId/query/drafts。
// 副作用：仅 init 注册一次全局监听（window/beforeunload 与 document 随页面生命周期销毁）。
// 验证：node --test tests/layout-search.test.mjs、tests/present.test.mjs 与 tsc --noEmit。

let webglReady = false;

async function bootstrapRenderer() {
  const canvas = document.getElementById('canvas') as HTMLCanvasElement | null;
  const forceNoWebgl = (() => {
    try { return new URLSearchParams(window.location.search).get('no-webgl') === '1'; } catch { return false; }
  })();
  const loaded = canvas && !forceNoWebgl ? await loadRenderer(canvas) : null;
  webglReady = Boolean(loaded);
  if (loaded) {
    setRenderer(loaded);
    loaded.onSelect = (id) => void selectKnowledge(id);
    loaded.loadScene(filteredScene());
  } else {
    toast('当前环境不支持 WebGL，已切换为列表视图');
  }
  applyListViewMode({ webglReady, listRequested: state.listView });
  renderResults();
}

function bindEvents() {
  element('search-form').addEventListener('submit', (event) => {
    event.preventDefault();
    state.query = element<HTMLInputElement>('search-input').value;
    void runSearch();
  });
  element<HTMLInputElement>('search-input').addEventListener('input', (event) => {
    state.query = (event.target as HTMLInputElement).value;
  });
  element<HTMLSelectElement>('scope-select').addEventListener('change', (event) => {
    state.memoryScope = memoryScopeForValue((event.target as HTMLSelectElement).value);
    state.requestSequence += 1;
    if (state.query.trim()) void runSearch();
    else {
      element('loading').classList.add('hidden');
      element<HTMLButtonElement>('search-submit').disabled = false;
    }
    window.dispatchEvent(new CustomEvent('gswiki:scope-changed', { detail: { scope: state.memoryScope } }));
  });
  document.querySelectorAll<HTMLButtonElement>('[data-query]').forEach((button) => {
    button.addEventListener('click', () => {
      state.query = button.dataset.query ?? '';
      element<HTMLInputElement>('search-input').value = state.query;
      void runSearch();
    });
  });
  const toggleLeftFloating = (tab: WorkbenchTab) => {
    const left = element('workbench-left');
    if (!left.classList.contains('hidden') && state.leftTab === tab) {
      closeDrawer('workbench-left');
    } else {
      const tabButton = document.querySelector<HTMLButtonElement>(`[data-workbench-tab="${tab}"]`);
      if (tabButton) tabButton.click();
      else showLeftPanel(tab);
    }
  };
  document.querySelectorAll<HTMLButtonElement>('[data-workbench-tab]').forEach((button) => {
    button.addEventListener('click', () => {
      const tab = button.dataset.workbenchTab as WorkbenchTab;
      if (WORKBENCH_TABS.includes(tab)) {
        showLeftPanel(tab);
        if (tab === 'brain') void refreshBrainWorkbench();
      }
    });
  });
  mountBrainWorkbench({ doc: document, getSelectedId: () => state.selectedId });
  document.querySelectorAll<HTMLButtonElement>('[data-nav]').forEach((button) => {
    button.addEventListener('click', () => {
      const target = button.dataset.nav;
      if (target === 'universe') { hideReader(); showDrawer(null); }
      if (target === 'results') toggleLeftFloating('search');
      if (target === 'review') toggleLeftFloating('review');
      if (target === 'jobs') toggleLeftFloating('jobs');
      if (target === 'workshop') toggleLeftFloating('governance');
      if (target === 'audit') { renderAudit(); showDrawer('audit'); }
      if (target === 'reader') showReader();
    });
  });
  document.querySelectorAll<HTMLButtonElement>('[data-open-workshop]').forEach((button) => {
    button.addEventListener('click', () => { showDrawer('workshop'); void loadWorkshop(true); });
  });
  document.querySelectorAll<HTMLButtonElement>('[data-close]').forEach((button) => button.addEventListener('click', () => closeDrawer(button.dataset.close ?? '')));
  document.querySelectorAll<HTMLButtonElement>('[data-kind]').forEach((button) => {
    button.addEventListener('click', () => {
      state.kind = button.dataset.kind ?? 'all';
      document.querySelectorAll('[data-kind]').forEach((chip) => chip.classList.toggle('active', chip === button));
      if (state.outcome) updateScene();
      else renderResults();
    });
  });
  document.querySelectorAll<HTMLButtonElement>('[data-tab]').forEach((button) => button.addEventListener('click', () => switchTab(button.dataset.tab ?? 'overview')));
  element('list-view-button').addEventListener('click', () => {
    state.listView = !state.listView;
    applyListViewMode({ webglReady, listRequested: state.listView });
    renderResults();
  });
  element('mobile-left-toggle').addEventListener('click', () => {
    if (element('workbench-left').classList.contains('hidden')) showLeftPanel(state.leftTab);
    else closeDrawer('workbench-left');
  });
  element('mobile-right-toggle').addEventListener('click', () => {
    if (element('inspector-drawer').classList.contains('hidden')) showDrawer('inspector');
    else closeDrawer('inspector');
  });
  element('load-more').addEventListener('click', () => {
    const cursor = state.outcome?.slice.next_cursor;
    if (cursor) void runSearch(cursor);
  });
  element('clear-scene').addEventListener('click', clearScene);
  element('replay-button').addEventListener('click', () => renderer?.replayEmergence());
  element('rotate-button').addEventListener('click', () => {
    const button = element<HTMLButtonElement>('rotate-button');
    const enabled = button.getAttribute('aria-pressed') !== 'true';
    button.setAttribute('aria-pressed', String(enabled));
    renderer?.setAutoRotate(enabled);
  });
  element('edges-button').addEventListener('click', () => {
    const button = element<HTMLButtonElement>('edges-button');
    const enabled = button.getAttribute('aria-pressed') !== 'true';
    button.setAttribute('aria-pressed', String(enabled));
    renderer?.setEdgesVisible(enabled);
  });
  element('reset-button').addEventListener('click', () => renderer?.resetCamera());
  element('capture-button').addEventListener('click', () => {
    if (!state.outcome) { toast('先搜索并生成知识云'); return; }
    const image = renderer?.capture();
    if (image) download(`gswiki-${state.outcome.operation_id}.png`, image);
  });
  element<HTMLInputElement>('density').addEventListener('input', (event) => {
    const value = Number((event.target as HTMLInputElement).value);
    renderer?.setDensity(value / 100);
    element<HTMLOutputElement>('density-value').value = `${value}%`;
  });
  bindSettings();
  bindOps();
  void loadOps();
  element('theme-toggle').addEventListener('click', () => applyTheme(document.documentElement.dataset.theme === 'dark' ? 'light' : 'dark'));
  element('help-button').addEventListener('click', () => showDrawer('help'));
  element('settings-button').addEventListener('click', () => { showDrawer('settings'); void loadSettings(); });
  element('reader-close').addEventListener('click', () => hideReader());
  element('center-doc-back').addEventListener('click', () => hideReader());
  let readerSearchTimer = 0;
  element<HTMLInputElement>('reader-search-input').addEventListener('input', (event) => {
    const value = (event.target as HTMLInputElement).value;
    window.clearTimeout(readerSearchTimer);
    readerSearchTimer = window.setTimeout(() => void loadDocuments(value), 220);
  });
  // detail-read-source 唯一 click 监听：统一走 locateInDocument。
  element('detail-read-source').addEventListener('click', () => {
    if (state.selectedId) void locateInDocument(state.selectedId);
  });
  window.addEventListener('gswiki:select-knowledge', (event) => {
    const detail = (event as CustomEvent).detail;
    const id = typeof detail === 'string' ? detail : detail?.id ?? detail?.knowledge_id;
    if (id) void selectKnowledge(String(id));
  });
  element('mine-button').addEventListener('click', () => void loadWorkshop(true));
  element('refresh-workshop').addEventListener('click', () => void loadWorkshop(false));
  element('export-button').addEventListener('click', exportSnapshot);
  element('copy-id').addEventListener('click', () => {
    if (!state.selectedId) return;
    void navigator.clipboard.writeText(state.selectedId).then(() => toast('知识 ID 已复制')).catch(() => toast('浏览器未允许复制'));
  });
  element('manifest-button').addEventListener('click', async () => {
    if (!state.outcome) { toast('先完成一次检索'); return; }
    const view = element('manifest-view');
    view.classList.remove('hidden');
    view.textContent = '读取中…';
    try { view.textContent = JSON.stringify(await api(`/audit/${state.outcome!.operation_id}`), null, 2); }
    catch (error) { view.textContent = error instanceof Error ? error.message : String(error); }
  });
  document.addEventListener('keydown', (event) => {
    if (event.key === '/' && !event.metaKey && !event.ctrlKey && !event.altKey
      && !isEditableTarget(event.target) && document.activeElement !== element('search-input')) {
      event.preventDefault();
      element<HTMLInputElement>('search-input').focus();
    }
    if (event.key === 'Escape') {
      // 收起全部浮窗与导入弹窗，但不清 selectedId、query 或 reviewDrafts。
      dismissImportDialog();
      showDrawer(null);
    }
  });
  const importDialog = document.getElementById('import-dialog');
  importDialog?.addEventListener('click', (event) => {
    if (event.target === importDialog) dismissImportDialog();
  });
  window.addEventListener('beforeunload', () => renderer?.dispose(), { once: true });
}

/** Restore the CSRF secret after a reload when a browser session cookie is present. */
async function restoreBrowserSession() {
  try {
    const response = await fetch('./api/v1/session', { credentials: 'same-origin' });
    if (!response.ok) return;
    const body = (await response.json()) as {
      authenticated?: boolean;
      csrf_secret?: string;
    };
    if (body.authenticated && body.csrf_secret) setCsrfToken(body.csrf_secret);
  } catch {
    // Local-only deployments have no session endpoint; the UI keeps working as owner.
  }
}

/** LAN browser login: paste a token, exchange it for an HttpOnly session cookie. */
function showLoginDialog() {
  if (document.getElementById('login-overlay')) return;
  const overlay = document.createElement('div');
  overlay.id = 'login-overlay';
  overlay.className = 'login-overlay';
  const panel = document.createElement('form');
  panel.className = 'login-panel';
  panel.innerHTML = `
    <h2>登录 GS Wiki</h2>
    <p>粘贴管理员发给你的 token。它只用于换取短期浏览器会话，不会保存在 localStorage。</p>
    <input id="login-token" type="password" autocomplete="current-password" placeholder="gswiki_…" />
    <p id="login-error" class="login-error"></p>
    <button id="login-submit" type="submit">登录</button>`;
  overlay.append(panel);
  document.body.append(overlay);
  const input = panel.querySelector<HTMLInputElement>('#login-token');
  const button = panel.querySelector<HTMLButtonElement>('#login-submit');
  const error = panel.querySelector<HTMLParagraphElement>('#login-error');
  input?.focus();
  panel.addEventListener('submit', (event) => {
    event.preventDefault();
    const token = input?.value.trim() ?? '';
    if (!token) {
      if (error) error.textContent = '请输入 token';
      return;
    }
    if (button) button.disabled = true;
    void (async () => {
      try {
        const response = await fetch('./api/v1/session', {
          method: 'POST',
          credentials: 'same-origin',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ token }),
        });
        const body = (await response.json().catch(() => ({}))) as {
          csrf_secret?: string;
          error?: string;
        };
        if (response.ok && body.csrf_secret) {
          setCsrfToken(body.csrf_secret);
          overlay.remove();
          window.location.reload();
          return;
        }
        setBearerToken(token);
        overlay.remove();
        window.location.reload();
      } catch (failure) {
        if (error) error.textContent = failure instanceof Error ? failure.message : String(failure);
      } finally {
        if (button) button.disabled = false;
      }
    })();
  });
}

function adoptTokenFromUrl() {
  try {
    const params = new URLSearchParams(window.location.search);
    const token = params.get('token');
    if (!token) return;
    setBearerToken(token);
    params.delete('token');
    const query = params.toString();
    const next = `${window.location.pathname}${query ? `?${query}` : ''}${window.location.hash}`;
    window.history.replaceState({}, '', next);
  } catch {
    // A browser that refuses history access still keeps the in-memory token.
  }
}

function init() {
  let theme: 'light' | 'dark' = window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
  try {
    const saved = localStorage.getItem('gswiki-theme');
    if (saved === 'light' || saved === 'dark') theme = saved;
  } catch { /* Use the system theme. */ }
  applyTheme(theme);
  adoptTokenFromUrl();
  restoreBearerToken();
  bindEvents();
  renderAudit();
  switchLeftTab(state, state.leftTab);
  void bootstrapRenderer();
  setUnauthorizedHandler(() => showLoginDialog());
  void restoreBrowserSession();
  void refreshHealth();
  try {
    void Promise.resolve(mountWorkbenchFeatures()).catch((error) => {
      console.warn('workbench features mount rejected', error);
    });
  } catch (error) {
    console.warn('workbench features mount failed', error);
  }
}

init();
