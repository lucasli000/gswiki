/**
 * 纯展示映射函数：零 DOM、零 state 依赖，供卡片、详情、空结果、任务与审核 diff 共用。
 * 修改内容：集中映射证据/有效期/生命周期/召回/复习/任务状态、检索范围、空结果建议、
 * 来源缺失原因、排名解释与按行 LCS diff。
 * 影响范围：仅导出纯类型与纯函数，不修改任何外部状态。
 * 验证方式：node --test web/tests/present.test.mjs（内部用本地 tsc 编译本文件）。
 */

export interface GroundingLabelOptions {
  conflicted?: boolean;
}

export interface SearchScope {
  scope_type: string;
  scope_id: string;
}

export interface EmptySearchAdvice {
  title: string;
  detail: string;
  actions: string[];
}

export interface RankExplanationInput {
  directRelevance?: number | string | null;
  matchRoutes?: string[] | string | null;
  grounding?: string | null;
  usability?: string | null;
  validity?: string | null;
  memoryKind?: string | null;
  feedback?: unknown;
  dedupe?: unknown;
}

export interface RankExplanationRow {
  label: string;
  value: string;
}

export interface DiffLine {
  type: 'same' | 'added' | 'removed';
  text: string;
}

const NOT_PROVIDED = '未提供';

function isBlank(value: unknown): boolean {
  return value === undefined || value === null || (typeof value === 'string' && value.trim() === '');
}

function isEmptySignal(value: unknown): boolean {
  if (isBlank(value)) return true;
  return Array.isArray(value) && value.length === 0;
}

/** 证据状态：描述事实，绝不把 legacy verified 或单一来源称为“已核验”。 */
export function groundingLabel(
  grounding: string | null | undefined,
  opts?: GroundingLabelOptions,
): string {
  if (opts?.conflicted) return '存在冲突';
  if (isBlank(grounding)) return '无证据';
  switch (grounding!.trim()) {
    case 'unsupported':
    case 'none':
      return '无证据';
    case 'single_source':
      return '单一来源';
    case 'corroborated':
    case 'well_corroborated':
      return '交叉佐证';
    case 'sourced':
      return '有来源';
    case 'confirmed':
    case 'user_confirmed':
      return '用户确认';
    default:
      return grounding!.trim();
  }
}

/** 有效期：unknown 与 expired/invalid 严格区分；undefined 表示未提供。 */
export function validityLabel(validity?: string | null): string {
  if (validity === undefined) return NOT_PROVIDED;
  if (validity === null || validity.trim() === '') return '有效期未知';
  switch (validity.trim()) {
    case 'valid':
      return '有效期内';
    case 'invalid':
    case 'expired':
      return '已失效或过期（当前窗口不通过）';
    case 'unknown':
      return '有效期未知';
    default:
      return validity.trim();
  }
}

export function lifecycleLabel(value?: string | null): string {
  if (isBlank(value)) return NOT_PROVIDED;
  switch (value!.trim()) {
    case 'active':
      return '当前有效（属于当前知识投影）';
    case 'hidden':
      return '已隐藏（保留审计，不默认展示）';
    case 'retracted':
      return '已撤回（不再作为当前结论）';
    case 'retired':
      return '已退休（不再主动使用，保留历史）';
    default:
      return value!.trim();
  }
}

export function recallStatusLabel(value?: string | null): string {
  if (isBlank(value)) return NOT_PROVIDED;
  switch (value!.trim()) {
    case 'active':
      return '正常召回（参与默认召回与注入）';
    case 'cooling':
      return '冷却中（降低默认召回优先级）';
    case 'dormant':
      return '休眠中（暂停默认注入，仍可搜索恢复）';
    case 'retired':
      return '已退休（不再主动使用，保留历史可恢复）';
    default:
      return value!.trim();
  }
}

export function reviewStatusLabel(value?: string | null): string {
  if (isBlank(value)) return NOT_PROVIDED;
  switch (value!.trim()) {
    case 'due':
      return '待复习（已到复习时间）';
    case 'scheduled':
      return '已排程（未到下次复习时间）';
    case 'retired':
      return '已退休（不再安排复习）';
    default:
      return value!.trim();
  }
}

/**
 * 任务状态与超时三态：仍在运行 / 已失败 / 状态未知。
 * timedOut 只改变未终态任务或未知任务的提示，不能把已失败任务改写为仍在运行。
 */
export function jobStateLabel(
  state: string | null | undefined,
  timedOut?: boolean,
  error?: string | null,
): string {
  const normalized = typeof state === 'string' ? state.trim() : '';
  switch (normalized) {
    case 'queued':
    case 'running':
      return timedOut ? '仍在运行，可稍后回来查看' : '仍在运行';
    case 'succeeded':
    case 'completed':
      return '已完成';
    case 'failed':
      return '已失败';
    case 'cancelled':
      return '已取消';
    default:
      // 未知状态或查询出错（error 非空）时统一如实显示状态未知
      void error;
      return '状态未知';
  }
}

export function searchScopeSummary(scope?: SearchScope | null): string {
  if (!scope) return '未指定范围（兼容检索）';
  if (scope.scope_type === 'global') return '全局范围';
  return `${scope.scope_type}（${scope.scope_id}）`;
}

export function emptySearchAdvice(
  query: string,
  scope?: SearchScope | null,
  kind?: string | null,
): EmptySearchAdvice {
  const scopeText = searchScopeSummary(scope);
  const trimmedQuery = typeof query === 'string' ? query.trim() : '';
  const queryPart = trimmedQuery ? `查询“${trimmedQuery}”` : '当前空查询';
  const kindPart = kind && kind.trim() ? `，类型过滤 ${kind.trim()}` : '';
  return {
    title: '没有找到匹配的知识',
    detail: `已在${scopeText}下检索${queryPart}${kindPart}，无匹配结果。可调整条件后重试或补充知识。`,
    actions: ['clear_filters', 'shorten_query', 'import'],
  };
}

export function sourceMissingReason(status: number | string | null | undefined): string {
  if (status === 404 || status === '404') {
    return '未找到该知识的原文映射，可能是关系断言或尚未投影为文档';
  }
  const suffix = status !== undefined && status !== null && status !== '' ? `（状态 ${status}）` : '';
  return `原文加载失败${suffix}，可能是服务暂时不可用，请稍后重试`;
}

function formatSignalValue(value: unknown): string {
  if (typeof value === 'string') return value;
  if (typeof value === 'number' || typeof value === 'boolean') return String(value);
  if (Array.isArray(value)) return value.map((v) => formatSignalValue(v)).filter(Boolean).join('、');
  try {
    return JSON.stringify(value);
  } catch {
    return String(value);
  }
}

/** 排名解释固定 6 行：缺失/空数组一律“未提供”，0 分原样展示，不推断为低质量。 */
export function rankExplanation(input: RankExplanationInput): RankExplanationRow[] {
  const matchParts: string[] = [];
  if (!isBlank(input.directRelevance)) {
    matchParts.push(`直接相关度 ${formatSignalValue(input.directRelevance)}`);
  }
  if (!isEmptySignal(input.matchRoutes)) {
    matchParts.push(`命中路由 ${formatSignalValue(input.matchRoutes)}`);
  }

  const evidenceParts: string[] = [];
  if (!isBlank(input.grounding)) evidenceParts.push(groundingLabel(input.grounding));
  if (!isBlank(input.usability)) evidenceParts.push(`可用性 ${input.usability}`);

  return [
    { label: '查询匹配', value: matchParts.length ? matchParts.join('；') : NOT_PROVIDED },
    { label: '证据', value: evidenceParts.length ? evidenceParts.join('；') : NOT_PROVIDED },
    { label: '有效期', value: isBlank(input.validity) ? NOT_PROVIDED : validityLabel(input.validity) },
    { label: '记忆类型', value: isBlank(input.memoryKind) ? NOT_PROVIDED : String(input.memoryKind) },
    { label: '近期反馈', value: isEmptySignal(input.feedback) ? NOT_PROVIDED : formatSignalValue(input.feedback) || NOT_PROVIDED },
    { label: '去重影响', value: isEmptySignal(input.dedupe) ? NOT_PROVIDED : formatSignalValue(input.dedupe) || NOT_PROVIDED },
  ];
}

function splitLines(text: string): string[] {
  if (!text) return [];
  const lines = text.split('\n');
  if (text.endsWith('\n')) lines.pop();
  return lines;
}

/** 简单按行 LCS diff：空串与多行输入均稳定返回，不修改入参。 */
export function lineDiff(current: string, proposed: string): DiffLine[] {
  const a = splitLines(current ?? '');
  const b = splitLines(proposed ?? '');
  const m = a.length;
  const n = b.length;
  // dp[i][j] = a[i:] 与 b[j:] 的 LCS 长度
  const dp: number[][] = Array.from({ length: m + 1 }, () => new Array<number>(n + 1).fill(0));
  for (let i = m - 1; i >= 0; i--) {
    for (let j = n - 1; j >= 0; j--) {
      dp[i][j] = a[i] === b[j] ? dp[i + 1][j + 1] + 1 : Math.max(dp[i + 1][j], dp[i][j + 1]);
    }
  }
  const out: DiffLine[] = [];
  let i = 0;
  let j = 0;
  while (i < m && j < n) {
    if (a[i] === b[j]) {
      out.push({ type: 'same', text: a[i] });
      i++;
      j++;
    } else if (dp[i + 1][j] >= dp[i][j + 1]) {
      out.push({ type: 'removed', text: a[i] });
      i++;
    } else {
      out.push({ type: 'added', text: b[j] });
      j++;
    }
  }
  while (i < m) out.push({ type: 'removed', text: a[i++] });
  while (j < n) out.push({ type: 'added', text: b[j++] });
  return out;
}

/** 将 ISO 时间格式化为本地 YYYY-MM-DD HH:mm（无 T/毫秒，非法输入原样返回）。 */
export function formatLocalDateTime(value: string): string {
  const raw = typeof value === 'string' ? value.trim() : '';
  if (!raw) return raw;
  const d = new Date(raw);
  if (Number.isNaN(d.getTime())) return raw;
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

/** /settings/models 未必返回 config_path，缺字段时显示可读兜底而非 undefined。 */
export function formatConfigSourceText(settings?: { config_path?: string } | null): string {
  const p = typeof settings?.config_path === 'string' ? settings.config_path.trim() : '';
  return p ? `配置文件：${p}` : '本地模型配置文件（服务端托管）';
}
