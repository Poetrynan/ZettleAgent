/**
 * User-facing error text.
 *
 * Errors arrive from Rust as raw strings: an HTTP status with a JSON body, an
 * OS error code, a SQLite message, a reqwest transport error. Dozens of call
 * sites used to pass them straight to a toast (`String(err)`), so users saw
 * things like `LLM API error (401 Unauthorized): {"code":30014,...}`.
 *
 * - `describeError(e)` — plain-language text for one error. Use it wherever an
 *   error is shown inline (panels, banners).
 * - `sanitizeErrorMessage(msg)` — applied by `showToast` to every error toast,
 *   so a call site that still passes a raw error cannot leak it. A human prefix
 *   (`整理失败: …`, `Save failed: …`) is kept; the technical rest is replaced.
 *
 * The raw text is always logged, so the detail is still there for debugging.
 */
import { t } from './i18n';
import { classifyLlmError, friendlyLlmError } from './llmErrors';

/** Signs that a string is machine output rather than a sentence for people. */
const TECHNICAL: RegExp[] = [
  /[{[]\s*"/,                      // JSON payload
  /\(\d{3}(?: [A-Z][\w ]*)?\)/,    // "(401 Unauthorized)"
  /\bHTTP\s?\d{3}\b/i,
  /\bos error \d+/i,
  /\b[A-Z][a-z]+(?:[A-Z][a-z]+)*Error\b/, // TypeError, ParseError, …
  /\bLLM\b/,
  /\b(reqwest|rusqlite|sqlite|serde|tauri|tokio|anyhow)\b/i,
  /\w::\w/,                        // Rust paths
  /panicked at/,
  /\bat [\w$.]+ \(/,               // JS stack frame
  /\\\\\?\\/,                       // Windows verbatim path prefix
  /error sending request|connection refused|timed out/i,
];

export function looksTechnical(text: string): boolean {
  return TECHNICAL.some(re => re.test(text));
}

function rawText(error: unknown): string {
  if (error instanceof Error) return error.message;
  if (typeof error === 'string') return error;
  try {
    return JSON.stringify(error);
  } catch {
    return String(error);
  }
}

const isLlmError = (text: string) =>
  /\bLLM\b|model service|chat\/completions|api key/i.test(text) ||
  (classifyLlmError(text) !== 'unknown' && /\(\d{3}\b|error sending request|connection refused|timed out/i.test(text));

/** Plain-language description of one error. */
export function describeError(error: unknown): string {
  const text = rawText(error).trim();
  if (!text) return t('userError.generic');

  // Bundled model files absent (marker from embeddings.worker.ts), or the raw
  // symptom of it: a JSON fetch answered with an HTML page.
  if (text.includes('MODEL_FILES_MISSING')) return t('userError.modelMissing');
  if (/<!doctype/i.test(text) && /not valid json|unexpected token/i.test(text)) {
    return t('userError.resourceMissing');
  }

  if (isLlmError(text)) return friendlyLlmError(text, 'error');

  const lower = text.toLowerCase();
  if (/os error (2|3)\b|no such file|cannot find the (file|path)|系统找不到指定的/.test(lower)) {
    return t('userError.notFound');
  }
  if (/os error (5|13)\b|permission denied|access is denied|拒绝访问/.test(lower)) {
    return t('userError.permission');
  }
  if (/os error (17|183)\b|already exists|文件已存在/.test(lower)) {
    return t('userError.exists');
  }
  if (/os error 32\b|being used by another process|另一个程序正在使用/.test(lower)) {
    return t('userError.inUse');
  }
  if (/database is locked|database is busy|sqlite_busy/.test(lower)) {
    return t('userError.busy');
  }
  if (/no space left|disk full|os error 112\b|磁盘空间不足/.test(lower)) {
    return t('userError.diskFull');
  }

  if (looksTechnical(text)) {
    console.error('[error]', text);
    return t('userError.generic');
  }
  // Already a sentence (most backend refusals are written for people).
  return text.length > 240 ? `${text.slice(0, 240)}…` : text;
}

/**
 * Make an error toast safe to show. Messages that read as sentences pass
 * through untouched; a technical tail after a short human prefix is replaced
 * by its plain-language description.
 */
export function sanitizeErrorMessage(message: string): string {
  if (!looksTechnical(message)) return message;
  console.error('[toast] raw error:', message);

  // "整理失败: <raw>" / "Save failed: <raw>": keep what the user was doing.
  const m = message.match(/^([^:：\n]{1,40}?)\s*[:：]\s*([\s\S]+)$/);
  if (m && !looksTechnical(m[1])) {
    const sep = /[一-鿿]/.test(m[1]) ? '：' : ': ';
    return `${m[1]}${sep}${describeError(m[2])}`;
  }
  return describeError(message);
}
