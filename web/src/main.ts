//! 组合根：启动渲染器、绑定事件、恢复会话、初始化各面板模块。
//! 面板实现已拆分：state/search/detail/workshop/documents/settings/ops。

import './types';
import { state, element, toast, setLoading, showDrawer, closeDrawer, showReader,
  hideReader, applyTheme, download, setRenderer, renderer, hooks, emptyScene } from './state';
import { runSearch, clearScene, filteredScene, mergeScene, updateScene, renderResults } from './search';
import { selectKnowledge, renderAudit, switchTab } from './detail';
import { loadWorkshop, exportSnapshot } from './workshop';
import { loadDocuments, locateInDocument } from './documents';
import { loadSettings, bindSettings } from './settings';
import { refreshHealth, loadOps, loadSkillPanel, bindOps } from './ops';
import { api, setBearerToken, setCsrfToken, setUnauthorizedHandler, restoreBearerToken } from './api';
import { loadRenderer } from './lazy-renderer';

async function bootstrapRenderer() {
  const canvas = document.getElementById('canvas') as HTMLCanvasElement | null;
  if (!canvas) return;
  const loaded = await loadRenderer(canvas);
  if (!loaded) {
    document.body.classList.add('no-webgl');
    toast('当前环境不支持 WebGL，已切换为列表视图');
    return;
  }
  setRenderer(loaded);
  loaded.onSelect = (id) => void selectKnowledge(id);
  loaded.loadScene(filteredScene());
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
  document.querySelectorAll<HTMLButtonElement>('[data-query]').forEach((button) => {
    button.addEventListener('click', () => {
      state.query = button.dataset.query ?? '';
      element<HTMLInputElement>('search-input').value = state.query;
      void runSearch();
    });
  });
  document.querySelectorAll<HTMLButtonElement>('[data-nav]').forEach((button) => {
    button.addEventListener('click', () => {
      const target = button.dataset.nav;
      if (target === 'universe') showDrawer(null);
      if (target === 'results') showDrawer('results');
      if (target === 'workshop') { showDrawer('workshop'); void loadWorkshop(false); }
      if (target === 'audit') { renderAudit(); showDrawer('audit'); }
      if (target === 'reader') showReader();
    });
  });
  document.querySelectorAll<HTMLButtonElement>('[data-close]').forEach((button) => button.addEventListener('click', () => closeDrawer(button.dataset.close ?? '')));
  document.querySelectorAll<HTMLButtonElement>('[data-kind]').forEach((button) => {
    button.addEventListener('click', () => {
      state.kind = button.dataset.kind ?? 'all';
      document.querySelectorAll('[data-kind]').forEach((chip) => chip.classList.toggle('active', chip === button));
      renderResults();
      updateScene();
    });
  });
  document.querySelectorAll<HTMLButtonElement>('[data-tab]').forEach((button) => button.addEventListener('click', () => switchTab(button.dataset.tab ?? 'overview')));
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
  let readerSearchTimer = 0;
  element<HTMLInputElement>('reader-search-input').addEventListener('input', (event) => {
    const value = (event.target as HTMLInputElement).value;
    window.clearTimeout(readerSearchTimer);
    readerSearchTimer = window.setTimeout(() => void loadDocuments(value), 220);
  });
  element('detail-read-source').addEventListener('click', () => {
    if (state.selectedId) void locateInDocument(state.selectedId);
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
    if (event.key === '/' && document.activeElement !== element('search-input')) {
      event.preventDefault();
      element<HTMLInputElement>('search-input').focus();
    }
    if (event.key === 'Escape') {
      if (!element('reader-stage').classList.contains('hidden')) hideReader();
      showDrawer(null);
    }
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
        // No browser-session endpoint on this deployment: keep the credential in the
        // page session instead. Mutating calls then carry it as a bearer header.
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

/** Adopt an owner token supplied through the URL.
 *
 * `?token=...` lets an operator open the workbench with write access in one click,
 * and the token is then removed from the visible URL and kept in sessionStorage only.
 */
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
  void bootstrapRenderer();
  setUnauthorizedHandler(() => showLoginDialog());
  void restoreBrowserSession();
  void refreshHealth();
}

init();

/* ----------------------------- Model settings ----------------------------- */


