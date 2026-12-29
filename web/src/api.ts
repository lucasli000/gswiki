/** HTTP boundary: one place that knows the base URL, JSON errors and timeouts. */
export const API_BASE = './api/v1';

export class ApiError extends Error {
  status: number;

  constructor(message: string, status: number) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
  }
}

let csrfToken: string | null = null;
let unauthorizedHandler: (() => void) | null = null;

/** Bearer credential for write-capable calls.
 *
 * GS Wiki treats loopback as a network location rather than an identity, so mutating
 * calls carry the local owner token. It lives in sessionStorage: a token that survives
 * a browser restart is a token that leaks with the profile.
 */
let bearerToken: string | null = null;

/** Session CSRF secret, held in memory only (never localStorage). */
export function setCsrfToken(token: string | null): void {
  csrfToken = token;
}

/** Set or clear the bearer credential used for mutating requests. */
export function setBearerToken(token: string | null): void {
  bearerToken = token && token.trim() ? token.trim() : null;
  try {
    if (bearerToken) sessionStorage.setItem('gswiki_bearer', bearerToken);
    else sessionStorage.removeItem('gswiki_bearer');
  } catch {
    // Private-mode browsers may refuse sessionStorage; the token still applies in memory.
  }
}

/** Restore a bearer credential persisted for this browser session. */
export function restoreBearerToken(): string | null {
  try {
    const stored = sessionStorage.getItem('gswiki_bearer');
    if (stored) bearerToken = stored;
  } catch {
    // Ignore: the UI simply stays in read-only mode.
  }
  return bearerToken;
}

/** Called once when an API request returns 401, so the page can ask for a token. */
export function setUnauthorizedHandler(handler: (() => void) | null): void {
  unauthorizedHandler = handler;
}

const MUTATING = new Set(["POST", "PUT", "PATCH", "DELETE"]);

export interface ApiOptions {
  /** Abort after this many milliseconds. Defaults to 30s for normal reads. */
  timeoutMs?: number;
  /** Best-effort background calls (e.g. exposure receipts) handle 401/403 themselves
   * without popping the global login dialog on anonymous loopback clients. */
  suppressUnauthorizedPrompt?: boolean;
}

/** Convert non-JSON HTTP error bodies (e.g. axum 422 plain text or proxy HTML) into a concise Chinese message. */
export function friendlyHttpErrorText(raw: string, status: number): string {
  const trimmed = (raw || '').trim();
  if (!trimmed) return '';
  if (trimmed.startsWith('<')) {
    const withoutTags = trimmed.replace(/<[^>]*>/g, ' ').replace(/\s+/g, ' ').trim();
    return withoutTags ? `请求失败 (${status})：${withoutTags.slice(0, 120)}` : '';
  }
  const prefix = 'Failed to deserialize the JSON body into the target type: ';
  if (trimmed.startsWith(prefix)) {
    const detail = trimmed.slice(prefix.length).replace(/\s+/g, ' ').trim();
    return `请求参数格式不符：${detail.slice(0, 160)}`;
  }
  const parsePrefix = 'Failed to parse the request body as JSON: ';
  if (trimmed.startsWith(parsePrefix)) {
    const detail = trimmed.slice(parsePrefix.length).replace(/\s+/g, ' ').trim();
    return `JSON 格式错误：${detail.slice(0, 160)}`;
  }
  return `请求失败 (${status})：${trimmed.replace(/\s+/g, ' ').slice(0, 160)}`;
}

export async function api<T>(
  path: string,
  init?: RequestInit,
  options: ApiOptions = {},
): Promise<T> {
  const controller = new AbortController();
  const timeoutMs = options.timeoutMs ?? 30_000;
  const timeout = window.setTimeout(() => controller.abort(), timeoutMs);
  const method = (init?.method ?? "GET").toUpperCase();
  const headers = new Headers(init?.headers);
  if (bearerToken) {
    headers.set('Authorization', `Bearer ${bearerToken}`);
  }
  if (MUTATING.has(method) && csrfToken) {
    // Double-submit CSRF: the secret lives in page memory and the server compares it
    // against the session row; a cross-site request cannot know it.
    headers.set("X-GSWIKI-CSRF", csrfToken);
  }
  try {
    const response = await fetch(`${API_BASE}${path}`, {
      ...init,
      headers,
      credentials: "same-origin",
      signal: init?.signal ?? controller.signal,
    });
    // Read a cloned text copy when available so non-JSON bodies (axum 422 plain text) still
    // surface their specific reason instead of only showing `请求失败 (status)`. Old test
    // mocks that only implement `.json()` remain fully supported.
    const rawText = typeof response.text === 'function' && typeof response.clone === 'function'
      ? await response.clone().text().catch(() => '')
      : '';
    const body = await response.json().catch(() => {
      const fallback = friendlyHttpErrorText(rawText, response.status);
      return fallback ? { error: fallback } : {};
    });
    if (
      !options.suppressUnauthorizedPrompt &&
      (response.status === 401 || (response.status === 403 && !bearerToken && !csrfToken))
    ) {
      unauthorizedHandler?.();
    }
    if (!response.ok) {
      throw new ApiError(body.error || `请求失败 (${response.status})`, response.status);
    }
    return body as T;
  } catch (error) {
    if (error instanceof DOMException && error.name === 'AbortError') {
      throw new Error(`请求超时（${Math.round(timeoutMs / 1000)}s）`);
    }
    throw error;
  } finally {
    window.clearTimeout(timeout);
  }
}

export function postJson<T>(path: string, body: unknown, options?: ApiOptions): Promise<T> {
  return api<T>(
    path,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    },
    options,
  );
}
