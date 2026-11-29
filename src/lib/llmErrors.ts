/**
 * Turn a failed model request into something a person can act on.
 *
 * The backend reports failures as raw strings — `LLM API error (401
 * Unauthorized): {"code":30014,"message":"Token is invalid."}`, a reqwest
 * transport error, or an OS socket message (localized on Chinese Windows).
 * Showing that to a user is noise: they need to know *what* went wrong in their
 * terms and *where* to fix it. The raw text still goes to the console for
 * debugging; only the plain-language message reaches the UI.
 */
import { t, type TranslationKey } from './i18n';

export type LlmErrorKind =
  | 'auth'           // 401: key missing, wrong or expired
  | 'forbidden'      // 403: key valid but not allowed (model, region, plan)
  | 'notFound'       // 404: wrong endpoint URL or model name
  | 'quota'          // out of credit / balance / plan limit
  | 'rateLimit'      // 429: too many requests right now
  | 'contextLength'  // input too long for the model
  | 'badRequest'     // 400/422: the service rejected the request shape
  | 'server'         // 5xx: the provider is having problems
  | 'timeout'        // no answer in time
  | 'network'        // cannot reach the service at all
  | 'empty'          // answered, but with nothing
  | 'unknown';

function messageOf(error: unknown): string {
  if (error instanceof Error) return error.message;
  if (typeof error === 'string') return error;
  try {
    return JSON.stringify(error);
  } catch {
    return String(error);
  }
}

/** The HTTP status in a backend error string, if there is one. */
function statusOf(text: string): number | null {
  const m =
    text.match(/LLM API error \((\d{3})\b/) ??
    text.match(/\bHTTP[ /]?(\d{3})\b/i) ??
    text.match(/\bstatus(?: code)?[: ]+(\d{3})\b/i);
  return m ? Number(m[1]) : null;
}

const has = (text: string, ...needles: (string | RegExp)[]) =>
  needles.some(n => (typeof n === 'string' ? text.includes(n) : n.test(text)));

export function classifyLlmError(error: unknown): LlmErrorKind {
  const raw = messageOf(error);
  const text = raw.toLowerCase();
  const status = statusOf(raw);

  // Body hints beat the status: providers send 400/403/429 for "no balance"
  // and 400 for "context too long".
  if (has(text, 'insufficient_quota', 'insufficient balance', 'quota', 'balance', 'billing', 'credit', '余额', '欠费', '额度')) {
    return 'quota';
  }
  if (has(text, 'context length', 'context_length', 'maximum context', 'too many tokens', 'token limit', 'prompt is too long', '上下文长度', '超出最大')) {
    return 'contextLength';
  }

  if (status === 401) return 'auth';
  if (status === 403) return 'forbidden';
  if (status === 404) return 'notFound';
  if (status === 429) return 'rateLimit';
  if (status === 408 || status === 504) return 'timeout';
  if (status !== null && status >= 500) return 'server';
  if (status === 400 || status === 422) return 'badRequest';

  if (has(text, 'unauthorized', 'invalid api key', 'invalid_api_key', 'incorrect api key', 'token is invalid', 'authentication')) {
    return 'auth';
  }
  if (has(text, 'rate limit', 'too many requests')) return 'rateLimit';
  if (has(text, 'timed out', 'timeout', 'deadline', '超时')) return 'timeout';
  if (
    has(
      text,
      'error sending request',
      'connection refused',
      'connection reset',
      'failed to connect',
      'dns error',
      'failed to lookup address',
      'no such host',
      'network',
      'tcp connect',
      /os error 1006\d/, // Windows WSAECONNREFUSED (10061) and friends
      '积极拒绝',
      '无法连接',
      '连接被拒绝',
      '不知道这样的主机',
    )
  ) {
    return 'network';
  }
  if (has(text, 'empty response')) return 'empty';
  return 'unknown';
}

const KEYS: Record<LlmErrorKind, TranslationKey> = {
  auth: 'llmError.auth',
  forbidden: 'llmError.forbidden',
  notFound: 'llmError.notFound',
  quota: 'llmError.quota',
  rateLimit: 'llmError.rateLimit',
  contextLength: 'llmError.contextLength',
  badRequest: 'llmError.badRequest',
  server: 'llmError.server',
  timeout: 'llmError.timeout',
  network: 'llmError.network',
  empty: 'llmError.empty',
  unknown: 'llmError.unknown',
};

/**
 * Plain-language message for a failed model request. Logs the raw error, with
 * `context` naming the feature, so the technical detail is still findable.
 */
export function friendlyLlmError(error: unknown, context = 'AI request'): string {
  console.error(`[${context}] failed:`, error);
  return t(KEYS[classifyLlmError(error)]);
}

/** Whether the fix is in Settings → Models & connections. */
export function isConfigProblem(kind: LlmErrorKind): boolean {
  return kind === 'auth' || kind === 'forbidden' || kind === 'notFound' || kind === 'badRequest';
}
