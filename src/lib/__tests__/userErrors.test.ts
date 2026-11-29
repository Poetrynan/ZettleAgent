import { describe, it, expect, beforeEach, vi } from 'vitest';
import { classifyLlmError, friendlyLlmError } from '../llmErrors';
import { describeError, looksTechnical, sanitizeErrorMessage } from '../userErrors';
import { setLang } from '../i18n';
import { zh } from '../i18n/zh';
import { en } from '../i18n/en';

beforeEach(() => {
  setLang('zh');
  vi.spyOn(console, 'error').mockImplementation(() => {});
});

// The exact string from the bug report.
const TOKEN_INVALID =
  'LLM request failed: LLM API error (401 Unauthorized): {"code":30014,"data":null,"message":"Token is invalid."}';

describe('classifyLlmError', () => {
  it.each([
    [TOKEN_INVALID, 'auth'],
    ['LLM API error (403 Forbidden): {"error":"model not allowed"}', 'forbidden'],
    ['LLM API error (404 Not Found): page not found', 'notFound'],
    ['LLM API error (429 Too Many Requests): slow down', 'rateLimit'],
    ['LLM API error (429 Too Many Requests): {"error":{"code":"insufficient_quota"}}', 'quota'],
    ['LLM API error (402 Payment Required): {"message":"Insufficient balance"}', 'quota'],
    ['LLM API error (400 Bad Request): maximum context length is 8192 tokens', 'contextLength'],
    ['LLM API error (400 Bad Request): {"error":"unknown parameter"}', 'badRequest'],
    ['LLM API error (502 Bad Gateway): upstream', 'server'],
    ['error sending request for url (http://localhost:11434/v1/chat/completions)', 'network'],
    ['tcp connect error: 由于目标计算机积极拒绝，无法连接。 (os error 10061)', 'network'],
    ['operation timed out', 'timeout'],
    ['LLM API returned an empty response body (HTTP 200).', 'empty'],
    ['something odd', 'unknown'],
  ])('%s → %s', (raw, kind) => {
    expect(classifyLlmError(raw)).toBe(kind);
  });

  it('accepts Error objects', () => {
    expect(classifyLlmError(new Error(TOKEN_INVALID))).toBe('auth');
  });
});

describe('friendly messages', () => {
  it('never contain the raw provider payload', () => {
    const msg = friendlyLlmError(TOKEN_INVALID);
    expect(msg).toBe(zh['llmError.auth']);
    expect(msg).not.toMatch(/30014|Unauthorized|\{/);
  });

  it('follow the interface language', () => {
    setLang('en');
    expect(friendlyLlmError(TOKEN_INVALID)).toBe(en['llmError.auth']);
  });
});

describe('describeError', () => {
  it('maps OS and database failures to sentences', () => {
    expect(describeError('系统找不到指定的文件。 (os error 2)')).toBe(zh['userError.notFound']);
    expect(describeError('Access is denied. (os error 5)')).toBe(zh['userError.permission']);
    expect(describeError('file already exists')).toBe(zh['userError.exists']);
    expect(describeError('The process cannot access the file because it is being used by another process. (os error 32)')).toBe(zh['userError.inUse']);
    expect(describeError('database is locked')).toBe(zh['userError.busy']);
  });

  it('explains missing model files instead of a JSON parse error', () => {
    // The exact text from the dashboard bug report.
    expect(describeError(`Error: Unexpected token '<', "<!DOCTYPE "... is not valid JSON`)).toBe(zh['userError.resourceMissing']);
    expect(describeError('Error: MODEL_FILES_MISSING: jinaai/jina-embeddings-v2-base-zh')).toBe(zh['userError.modelMissing']);
  });

  it('keeps messages that are already written for people', () => {
    expect(describeError('画布已被别处修改，请重新生成计划。')).toBe('画布已被别处修改，请重新生成计划。');
  });

  it('hides unrecognised machine output behind a generic sentence', () => {
    expect(describeError('called `Option::unwrap()` on a `None` value')).toBe(zh['userError.generic']);
    expect(describeError('{"error":"boom"}')).toBe(zh['userError.generic']);
  });
});

describe('sanitizeErrorMessage (applied to every error toast)', () => {
  it('keeps the human prefix and replaces the technical tail', () => {
    expect(sanitizeErrorMessage(`AI 请求失败：${TOKEN_INVALID}`)).toBe(`AI 请求失败：${zh['llmError.auth']}`);
    expect(sanitizeErrorMessage('整理失败: error sending request for url (http://x)')).toBe(`整理失败：${zh['llmError.network']}`);
    setLang('en');
    expect(sanitizeErrorMessage('Save failed: Access is denied. (os error 5)')).toBe(`Save failed: ${en['userError.permission']}`);
  });

  it('replaces a fully technical message outright', () => {
    expect(sanitizeErrorMessage(TOKEN_INVALID)).toBe(zh['llmError.auth']);
  });

  it('leaves ordinary messages alone', () => {
    for (const ok of ['请先选择知识库', '不能将文件夹移动到自身内部', 'Move failed: target folder is gone']) {
      expect(looksTechnical(ok)).toBe(false);
      expect(sanitizeErrorMessage(ok)).toBe(ok);
    }
  });
});
