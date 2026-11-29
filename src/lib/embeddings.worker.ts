import { pipeline, env } from '@huggingface/transformers';
import { LOCAL_EMBED_MODEL_ID, LOCAL_EMBED_DTYPE, formatForEmbedding } from './embeddingModel';

env.allowLocalModels = true;
env.allowRemoteModels = false;
env.useBrowserCache = true;

let extractorPromise: Promise<any> | null = null;
let extractorFailed = false;

function withTimeout<T>(promise: Promise<T>, ms: number, label: string): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`${label} timed out after ${ms}ms`)), ms);
    promise.then(
      (val) => { clearTimeout(timer); resolve(val); },
      (err) => { clearTimeout(timer); reject(err); },
    );
  });
}

/** Forward download progress from transformers.js to the main thread. */
function progressCallback(data: any) {
  if (data.status === 'progress' || data.status === 'download') {
    self.postMessage({
      type: 'progress',
      payload: {
        file: data.file || data.name || 'model',
        progress: data.progress ?? 0,
        loaded: data.loaded ?? 0,
        total: data.total ?? 0,
      },
    });
  } else if (data.status === 'done' || data.status === 'ready') {
    self.postMessage({
      type: 'progress',
      payload: { file: data.file || data.name || 'model', progress: 100, loaded: data.total ?? 0, total: data.total ?? 0 },
    });
  }
}

/**
 * Marker the UI maps to "local model files are missing" (see userErrors.ts).
 * Without this check a missing model surfaces as `Unexpected token '<',
 * "<!DOCTYPE"... is not valid JSON`: a dev server answers a missing file with
 * its index.html, and transformers.js tries to parse that as config.json.
 */
export const MODEL_FILES_MISSING = 'MODEL_FILES_MISSING';

/** Whether the bundled model's config.json is actually there (and is JSON). */
async function localModelPresent(): Promise<boolean> {
  const base = String(env.localModelPath || '/models/').replace(/\/?$/, '/');
  try {
    const res = await fetch(`${base}${LOCAL_EMBED_MODEL_ID}/config.json`, { cache: 'no-store' });
    if (!res.ok) return false;
    const text = await res.text();
    if (text.trimStart().startsWith('<')) return false;
    JSON.parse(text);
    return true;
  } catch {
    return false;
  }
}

function loadRemote() {
  env.allowRemoteModels = true;
  return withTimeout(
    pipeline('feature-extraction', LOCAL_EMBED_MODEL_ID, {
      device: 'wasm',
      dtype: LOCAL_EMBED_DTYPE,
      progress_callback: progressCallback,
    }),
    300000,
    'Remote WASM model loading',
  );
}

async function getExtractor() {
  if (extractorFailed) {
    extractorPromise = null;
    extractorFailed = false;
  }

  if (!extractorPromise && !(await localModelPresent())) {
    // No bundled files: skip the two local attempts (each would fail only after
    // parsing an HTML page) and go straight to the cached/remote copy. If that
    // fails too, say what is actually wrong.
    console.warn(`Bundled embedding model ${LOCAL_EMBED_MODEL_ID} not found; trying remote`);
    extractorPromise = loadRemote().catch((err) => {
      console.error('Embedding model unavailable (no local files, remote failed):', err);
      extractorFailed = true;
      throw new Error(`${MODEL_FILES_MISSING}: ${LOCAL_EMBED_MODEL_ID}`);
    });
  }

  if (!extractorPromise) {
    // 1. Try bundled local model first
    env.allowRemoteModels = false;
    extractorPromise = withTimeout(
      pipeline('feature-extraction', LOCAL_EMBED_MODEL_ID, {
        device: 'wasm',
        dtype: LOCAL_EMBED_DTYPE,
        progress_callback: progressCallback,
      }),
      60000,
      'Local WASM model loading',
    ).catch((err) => {
      console.warn('Local WASM embedding failed, trying WebGPU or fallback:', err);
      return withTimeout(
        pipeline('feature-extraction', LOCAL_EMBED_MODEL_ID, {
          device: 'webgpu',
          dtype: LOCAL_EMBED_DTYPE,
          progress_callback: progressCallback,
        }),
        60000,
        'Local WebGPU model loading',
      );
    }).catch((err) => {
      console.warn('Local model loading failed, trying remote with cache:', err);
      return loadRemote();
    }).catch((err) => {
      console.error('All embedding backends failed:', err);
      extractorFailed = true;
      throw err;
    });
  }
  return extractorPromise;
}

async function getEmbeddingsBatch(texts: string[], type: 'query' | 'document'): Promise<number[][]> {
  if (texts.length === 0) return [];

  const extractor = await getExtractor();
  const formattedTexts = texts.map((t) => formatForEmbedding(t, type));

  const output = await extractor(formattedTexts, {
    pooling: 'mean',
    normalize: true,
  });

  const flatData = output.data as Float32Array;
  const dim = output.dims[1]; // 768 (jina-embeddings-v2-base-zh)
  const result: number[][] = [];

  for (let i = 0; i < texts.length; i++) {
    const start = i * dim;
    const end = start + dim;
    result.push(Array.from(flatData.subarray(start, end)));
  }

  return result;
}

self.onmessage = async (e: MessageEvent) => {
  const { type, payload } = e.data;

  if (type === 'init') {
    const { modelPath, wasmPaths } = payload;
    env.localModelPath = modelPath;
    
    if (env.backends?.onnx?.wasm && wasmPaths) {
      env.backends.onnx.wasm.wasmPaths = wasmPaths;
    }

    try {
      await getExtractor();
      self.postMessage({ type: 'init-ok' });
    } catch (err: any) {
      self.postMessage({ type: 'init-error', payload: { error: err.message || String(err) } });
    }
  } else if (type === 'getEmbeddings') {
    const { id, texts, taskType } = payload;
    try {
      const embeddings = await getEmbeddingsBatch(texts, taskType);
      self.postMessage({ type: 'embeddings-ok', payload: { id, embeddings } });
    } catch (err: any) {
      self.postMessage({ type: 'error', payload: { id, error: err.message || String(err) } });
    }
  }
};
