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
    const body = await response.json().catch(() => ({}));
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
