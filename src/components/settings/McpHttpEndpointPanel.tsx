/**
 * The optional local HTTP endpoint of the MCP server, rendered inside
 * `McpServerExposeSection` under the stdio setup.
 *
 * Unlike stdio this *does* open a listener, so it gets the controls stdio
 * never needed: an on/off switch (off by default), a port, and per-client
 * tokens that can be revoked. Every claim here comes from the backend
 * (`src-tauri/src/tools/mcp_server/http.rs`):
 *
 * - it binds 127.0.0.1 only;
 * - a token is returned once, at creation, and only its hash is kept — so the
 *   reveal box is the only place the token ever appears, and dismissing it
 *   discards it;
 * - read-only clients get no proposal tools.
 */
import { useCallback, useEffect, useState } from 'react';
import { IconCheck, IconClipboard, IconKey, IconNetwork, IconTrash } from '../icons';
import { t, tf } from '../../lib/i18n';
import {
  mcpHttpClients,
  mcpHttpConfigure,
  mcpHttpCreateClient,
  mcpHttpRevokeClient,
  mcpHttpStatus,
  type CreatedMcpHttpClient,
  type McpHttpClient,
  type McpHttpStatus,
} from '../../lib/tauri';

const muted = { fontSize: 'var(--type-secondary)', color: 'var(--text-tertiary)', lineHeight: 1.6 } as const;
const mono = { fontFamily: 'var(--font-mono, monospace)', fontSize: 11 } as const;

function formatTime(ms: number): string {
  return new Date(ms).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' });
}

function errorText(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

export function McpHttpEndpointPanel() {
  const [status, setStatus] = useState<McpHttpStatus | null>(null);
  const [clients, setClients] = useState<McpHttpClient[]>([]);
  const [portDraft, setPortDraft] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const [newName, setNewName] = useState('');
  const [newReadOnly, setNewReadOnly] = useState(false);
  const [created, setCreated] = useState<CreatedMcpHttpClient | null>(null);
  const [confirmingRevoke, setConfirmingRevoke] = useState<string | null>(null);

  const refreshClients = useCallback(async () => {
    setClients(await mcpHttpClients());
  }, []);

  useEffect(() => {
    let alive = true;
    Promise.all([mcpHttpStatus(), mcpHttpClients()])
      .then(([s, c]) => {
        if (!alive) return;
        setStatus(s);
        setPortDraft(String(s.port));
        setClients(c);
      })
      .catch(e => { if (alive) setError(errorText(e)); });
    return () => { alive = false; };
  }, []);

  const configure = async (enabled: boolean, port?: number) => {
    setBusy(true);
    setError(null);
    try {
      const s = await mcpHttpConfigure(enabled, port);
      setStatus(s);
      setPortDraft(String(s.port));
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  const parsedPort = Number(portDraft);
  const portValid = Number.isInteger(parsedPort) && parsedPort >= 1024 && parsedPort <= 65535;
  const portChanged = status !== null && portDraft !== String(status.port);

  const create = async () => {
    setBusy(true);
    setError(null);
    try {
      const result = await mcpHttpCreateClient(newName, newReadOnly);
      setCreated(result);
      setNewName('');
      setNewReadOnly(false);
      await refreshClients();
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  const revoke = async (id: string) => {
    setBusy(true);
    setError(null);
    try {
      await mcpHttpRevokeClient(id);
      setConfirmingRevoke(null);
      await refreshClients();
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  if (status === null) {
    return error ? <div style={muted}>{tf('settings.mcpHttp.error', error)}</div> : null;
  }

  return (
    <div
      data-testid="mcp-http-panel"
      style={{
        borderTop: '1px solid var(--border-subtle)',
        marginTop: 'var(--space-3)',
        paddingTop: 'var(--space-3)',
        display: 'flex',
        flexDirection: 'column',
        gap: 'var(--space-3)',
      }}
    >
      <div>
        <div style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 'var(--type-secondary)', fontWeight: 600, marginBottom: 4 }}>
          <IconNetwork size={14} /> {t('settings.mcpHttp.title')}
        </div>
        <div style={muted}>{t('settings.mcpHttp.desc')}</div>
      </div>

      {/* On/off and port */}
      <div style={{ display: 'flex', alignItems: 'center', gap: 'var(--space-3)', flexWrap: 'wrap' }}>
        <label style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 'var(--type-secondary)', cursor: 'pointer' }}>
          <input
            type="checkbox"
            checked={status.enabled}
            disabled={busy}
            onChange={e => configure(e.target.checked)}
            aria-label={t('settings.mcpHttp.enable')}
          />
          {t('settings.mcpHttp.enable')}
        </label>
        <label style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 'var(--type-secondary)' }}>
          {t('settings.mcpHttp.port')}
          <input
            className="input"
            inputMode="numeric"
            value={portDraft}
            disabled={busy}
            onChange={e => setPortDraft(e.target.value.replace(/[^0-9]/g, ''))}
            style={{ width: 90 }}
            aria-invalid={!portValid}
          />
        </label>
        {portChanged && (
          <button
            className="btn btn-sm btn-secondary"
            disabled={busy || !portValid}
            onClick={() => configure(status.enabled, parsedPort)}
          >
            {t('settings.mcpHttp.applyPort')}
          </button>
        )}
      </div>
      {portChanged && !portValid && (
        <div style={{ ...muted, color: 'var(--danger)' }}>{t('settings.mcpHttp.portInvalid')}</div>
      )}

      <StatusLine status={status} />

      {error && <div style={{ ...muted, color: 'var(--danger)' }}>{tf('settings.mcpHttp.error', error)}</div>}

      {/* One-time token reveal */}
      {created && <TokenReveal created={created} running={status.running} onDone={() => setCreated(null)} />}

      {/* Clients */}
      <div style={{ display: 'flex', flexDirection: 'column', gap: 'var(--space-2)' }}>
        <span style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 'var(--type-secondary)', fontWeight: 600, color: 'var(--text-secondary)' }}>
          <IconKey size={14} /> {t('settings.mcpHttp.clients')}
        </span>

        {clients.length === 0 && <div style={muted}>{t('settings.mcpHttp.noClients')}</div>}

        {clients.map(client => {
          const revoked = client.revokedAtMs !== null;
          return (
            <div
              key={client.id}
              data-testid="mcp-http-client"
              style={{
                display: 'flex',
                alignItems: 'center',
                gap: 'var(--space-2)',
                flexWrap: 'wrap',
                padding: 'var(--space-2) var(--space-3)',
                border: '1px solid var(--border-subtle)',
                borderRadius: 'var(--radius-md)',
                opacity: revoked ? 0.6 : 1,
              }}
            >
              <span style={{ fontSize: 'var(--type-secondary)', fontWeight: 600 }}>{client.name}</span>
              <code style={mono}>…{client.tokenHint}</code>
              {client.readOnly && <span className="badge">{t('settings.mcpHttp.readOnlyTag')}</span>}
              {revoked && <span className="badge">{t('settings.mcpHttp.revokedTag')}</span>}
              <span style={{ ...muted, flex: 1, minWidth: 160 }}>
                {tf('settings.mcpHttp.created', formatTime(client.createdAtMs))}
                {' · '}
                {client.lastUsedAtMs !== null
                  ? tf('settings.mcpHttp.lastUsed', formatTime(client.lastUsedAtMs))
                  : t('settings.mcpHttp.neverUsed')}
              </span>
              {!revoked && confirmingRevoke !== client.id && (
                <button className="btn btn-sm btn-ghost" disabled={busy} onClick={() => setConfirmingRevoke(client.id)}>
                  <IconTrash size={14} /> {t('settings.mcpHttp.revoke')}
                </button>
              )}
              {!revoked && confirmingRevoke === client.id && (
                <span style={{ display: 'flex', gap: 'var(--space-1)' }}>
                  <button className="btn btn-sm btn-danger" disabled={busy} onClick={() => revoke(client.id)}>
                    {t('settings.mcpHttp.confirmRevoke')}
                  </button>
                  <button className="btn btn-sm btn-ghost" disabled={busy} onClick={() => setConfirmingRevoke(null)}>
                    {t('settings.mcpHttp.cancel')}
                  </button>
                </span>
              )}
            </div>
          );
        })}

        {/* New client */}
        <div style={{ display: 'flex', alignItems: 'center', gap: 'var(--space-2)', flexWrap: 'wrap' }}>
          <input
            className="input"
            value={newName}
            disabled={busy}
            onChange={e => setNewName(e.target.value)}
            onKeyDown={e => { if (e.key === 'Enter' && newName.trim()) create(); }}
            placeholder={t('settings.mcpHttp.clientNamePlaceholder')}
            aria-label={t('settings.mcpHttp.clientName')}
            maxLength={64}
            style={{ flex: 1, minWidth: 160 }}
          />
          <label style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 'var(--type-secondary)', cursor: 'pointer' }}>
            <input type="checkbox" checked={newReadOnly} disabled={busy} onChange={e => setNewReadOnly(e.target.checked)} />
            {t('settings.mcpHttp.readOnlyClient')}
          </label>
          <button className="btn btn-sm btn-primary" disabled={busy || !newName.trim()} onClick={create}>
            {t('settings.mcpHttp.create')}
          </button>
        </div>
      </div>
    </div>
  );
}

function StatusLine({ status }: { status: McpHttpStatus }) {
  const [copied, setCopied] = useState(false);
  if (status.running) {
    return (
      <div data-testid="mcp-http-status" style={{ display: 'flex', alignItems: 'center', gap: 'var(--space-2)', flexWrap: 'wrap' }}>
        <span style={{ ...muted, color: 'var(--success, var(--text-secondary))' }}>
          {tf('settings.mcpHttp.running', status.url)}
        </span>
        <button
          className="btn btn-sm btn-ghost"
          onClick={async () => {
            try {
              await navigator.clipboard.writeText(status.url);
              setCopied(true);
              setTimeout(() => setCopied(false), 2000);
            } catch { /* clipboard unavailable; the URL is visible anyway */ }
          }}
        >
          {copied ? <IconCheck size={14} /> : <IconClipboard size={14} />} {t('settings.mcpHttp.copyUrl')}
        </button>
      </div>
    );
  }
  if (status.enabled && status.error) {
    return (
      <div data-testid="mcp-http-status" style={{ ...muted, color: 'var(--danger)' }}>
        {tf('settings.mcpHttp.failed', status.error)}
      </div>
    );
  }
  return <div data-testid="mcp-http-status" style={muted}>{t('settings.mcpHttp.off')}</div>;
}

function TokenReveal({
  created,
  running,
  onDone,
}: {
  created: CreatedMcpHttpClient;
  running: boolean;
  onDone: () => void;
}) {
  return (
    <div
      data-testid="mcp-http-token-reveal"
      style={{
        border: '1px solid color-mix(in srgb, var(--warning, #d97706) 45%, transparent)',
        background: 'color-mix(in srgb, var(--warning, #d97706) 8%, transparent)',
        borderRadius: 'var(--radius-md)',
        padding: 'var(--space-3)',
        display: 'flex',
        flexDirection: 'column',
        gap: 'var(--space-2)',
      }}
    >
      <div style={{ fontSize: 'var(--type-secondary)', fontWeight: 600 }}>{t('settings.mcpHttp.tokenOnce')}</div>
      {!running && <div style={muted}>{t('settings.mcpHttp.notRunningHint')}</div>}
      <CopyField label={t('settings.mcpHttp.token')} value={created.token} />
      <CopyField label={t('settings.mcpHttp.claudeCode')} value={created.claudeCodeCommand} />
      <CopyField label={t('settings.mcpHttp.jsonConfig')} value={created.jsonConfig} multiline />
      <div>
        <button className="btn btn-sm btn-secondary" onClick={onDone}>{t('settings.mcpHttp.done')}</button>
      </div>
    </div>
  );
}

function CopyField({ label, value, multiline }: { label: string; value: string; multiline?: boolean }) {
  const [copied, setCopied] = useState(false);
  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 'var(--space-2)' }}>
        <span style={{ fontSize: 'var(--type-secondary)', color: 'var(--text-secondary)' }}>{label}</span>
        <button
          className="btn btn-sm btn-ghost"
          onClick={async () => {
            try {
              await navigator.clipboard.writeText(value);
              setCopied(true);
              setTimeout(() => setCopied(false), 2000);
            } catch { /* clipboard unavailable; the value is selectable */ }
          }}
        >
          {copied ? <IconCheck size={14} /> : <IconClipboard size={14} />}
          {' '}
          {copied ? t('settings.mcpHttp.copied') : t('settings.mcpHttp.copy')}
        </button>
      </div>
      <pre
        style={{
          ...mono,
          margin: 0,
          padding: 'var(--space-2)',
          background: 'var(--bg-primary)',
          border: '1px solid var(--border-subtle)',
          borderRadius: 'var(--radius-sm, 6px)',
          whiteSpace: multiline ? 'pre' : 'pre-wrap',
          wordBreak: 'break-all',
          overflowX: 'auto',
          userSelect: 'all',
        }}
      >
        {value}
      </pre>
    </div>
  );
}
