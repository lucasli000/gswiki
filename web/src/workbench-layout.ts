/**
 * 工作台纯布局逻辑：左栏 tab 切换、列表回退模式与显式 scope 映射。
 * [修改内容→影响范围→验证方式] 仅操作传入 state 的 leftTab 与相关 DOM 的
 * hidden/aria-selected/body.no-webgl，不读写 query/selectedId/reviewDrafts，不发起副作用订阅；
 * 由 node --test web/tests/layout-search.test.mjs 在最小 DOM stub 下验证。
 */

export const WORKBENCH_TABS = ['search', 'review', 'governance', 'jobs', 'harness', 'brain'] as const;
export type WorkbenchTab = (typeof WORKBENCH_TABS)[number];

export interface MemoryScopeValue {
  scope_type: string;
  scope_id: string;
}

/** 显式映射顶部 scope 下拉值；绝不根据 URL、环境或其他状态自动推导。 */
export function memoryScopeForValue(value: string): MemoryScopeValue | null {
  switch (value) {
    case 'global':
      return { scope_type: 'global', scope_id: '' };
    case 'harness:workbench':
      return { scope_type: 'harness', scope_id: 'workbench' };
    case 'legacy':
    default:
      return null;
  }
}

/** 只切 leftTab、6 个面板 hidden 和 tab 按钮 aria-selected/active；不动查询、选中或草稿。 */
export function switchLeftTab(
  target: { leftTab: WorkbenchTab },
  tab: WorkbenchTab,
  doc: Document = document,
): void {
  target.leftTab = tab;
  for (const name of WORKBENCH_TABS) {
    doc.getElementById(`left-tab-${name}`)?.classList.toggle('hidden', name !== tab);
  }
  doc.querySelectorAll<HTMLElement>('[data-workbench-tab]').forEach((button) => {
    const selected = button.getAttribute('data-workbench-tab') === tab;
    button.setAttribute('aria-selected', String(selected));
    button.classList.toggle('active', selected);
  });
}

/**
 * 列表视图回退：无 WebGL 或用户主动选择列表时展示 #universe-list。
 * 同步 class 状态（body.no-webgl、canvas/scene-tools/universe-list 的 hidden）供样式与测试判定；
 * 返回最终是否处于列表模式，调用方据此立即渲染列表卡片。
 */
export function applyListViewMode(options: {
  webglReady: boolean;
  listRequested?: boolean;
  doc?: Document;
}): boolean {
  const doc = options.doc ?? document;
  const showList = !options.webglReady || Boolean(options.listRequested);
  doc.body.classList.toggle('no-webgl', !options.webglReady);
  doc.getElementById('universe-list')?.classList.toggle('hidden', !showList);
  doc.getElementById('canvas')?.classList.toggle('hidden', showList);
  doc.querySelectorAll<HTMLElement>('.scene-tools').forEach((tools) => {
    tools.classList.toggle('hidden', showList);
  });
  const toggle = doc.getElementById('list-view-button');
  if (toggle) {
    toggle.setAttribute('aria-pressed', String(showList));
    toggle.textContent = showList && options.webglReady ? '返回知识云' : '列表视图';
  }
  return showList;
}

/** 判断键盘事件目标是否为正在输入的表单控件（避免 "/" 快捷键抢走输入框光标）。 */
export function isEditableTarget(target: unknown): boolean {
  if (!target || typeof target !== 'object') return false;
  const el = target as { tagName?: unknown; isContentEditable?: unknown };
  const tag = String(el.tagName ?? '').toUpperCase();
  return tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || el.isContentEditable === true;
}
