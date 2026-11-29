/**
 * The MCP server card's load-bearing claims:
 *
 * - **No direct writes.** The backend exposes no writer (`EXPOSED_TOOLS` has
 *   none); external agents can only propose changes, which wait for approval.
 * - **stdio has no listener**, so its half of the card has no switch, port or
 *   token. Those controls exist only in the local HTTP panel, which is off by
 *   default and shows a token exactly once.
 */
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import '@testing-library/jest-dom';

import { McpServerExposeSection } from '../McpServerExposeSection';
import {
  getDbPath,
  mcpHttpClients,
  mcpHttpConfigure,
  mcpHttpCreateClient,
  mcpHttpRevokeClient,
  mcpHttpStatus,
  parseMcpServerCapabilities,
} from '../../../lib/tauri';
import { setLang } from '../../../lib/i18n';

vi.mock('../../../lib/tauri', async () => {
  const actual = await vi.importActual<typeof import('../../../lib/tauri')>('../../../lib/tauri');
  return {
    ...actual,
    getDbPath: vi.fn(),
    mcpServerClientConfig: vi.fn(),
    parseMcpServerCapabilities: vi.fn(),
    mcpHttpStatus: vi.fn(),
    mcpHttpConfigure: vi.fn(),
    mcpHttpClients: vi.fn(),
    mcpHttpCreateClient: vi.fn(),
    mcpHttpRevokeClient: vi.fn(),
  };
});

const mocked = <T,>(fn: T) => fn as unknown as ReturnType<typeof vi.fn>;
const dbPathMock = mocked(getDbPath);
const capsMock = mocked(parseMcpServerCapabilities);
const statusMock = mocked(mcpHttpStatus);
const configureMock = mocked(mcpHttpConfigure);
const clientsMock = mocked(mcpHttpClients);
const createMock = mocked(mcpHttpCreateClient);
const revokeMock = mocked(mcpHttpRevokeClient);

const CAPS = {
  protocolVersion: '2026-07-28',
  supportedVersions: ['2026-07-28', '2025-11-25'],
  readOnly: true,
  tools: ['search_notes', 'read_note'],
  resources: { scheme: 'zettel://', mimeType: 'text/markdown' },
  prompts: ['summarize_vault'],
};

const OFF = { enabled: false, running: false, port: 47821, url: 'http://127.0.0.1:47821/mcp', error: null };
const ON = { ...OFF, enabled: true, running: true };

const CLIENT = {
  id: 'c1',
  name: 'Claude Code',
  tokenHint: 'ab12',
  readOnly: false,
  createdAtMs: 1_700_000_000_000,
  lastUsedAtMs: null,
  revokedAtMs: null,
};

beforeEach(() => {
  setLang('en');
  for (const m of [dbPathMock, capsMock, statusMock, configureMock, clientsMock, createMock, revokeMock]) m.mockReset();
  dbPathMock.mockResolvedValue('C:/vault/.zettelagent/index.db');
  capsMock.mockResolvedValue(CAPS);
  statusMock.mockResolvedValue(OFF);
  clientsMock.mockResolvedValue([]);
});

describe('McpServerExposeSection', () => {
  it('says agents cannot write directly and that proposals wait for approval', async () => {
    render(<McpServerExposeSection />);

    await waitFor(() => expect(screen.getByTestId('mcp-readonly-note')).toBeInTheDocument());
    expect(screen.getByText('No direct writes')).toBeInTheDocument();
    expect(screen.getByText(/cannot create, edit, move or delete anything directly/)).toBeInTheDocument();
    expect(screen.getByText(/until you approve it in Change Review/)).toBeInTheDocument();
  });

  it('keeps switch, port and token controls out of the stdio half', async () => {
    const { container } = render(<McpServerExposeSection />);
    await waitFor(() => expect(screen.getByTestId('mcp-http-panel')).toBeInTheDocument());

    // Every input on the card belongs to the HTTP panel.
    const panel = screen.getByTestId('mcp-http-panel');
    const inputs = Array.from(container.querySelectorAll('input'));
    expect(inputs.length).toBeGreaterThan(0);
    for (const input of inputs) expect(panel).toContainElement(input);
  });

  it('renders the capability list the backend reports, not a hard-coded one', async () => {
    render(<McpServerExposeSection />);

    await waitFor(() => expect(screen.getByText('search_notes')).toBeInTheDocument());
    expect(screen.getByText('read_note')).toBeInTheDocument();
    expect(screen.getByText('summarize_vault')).toBeInTheDocument();
    expect(screen.getByText(/2026-07-28/)).toBeInTheDocument();
  });

  it('says so plainly when the build has no MCP server', async () => {
    capsMock.mockResolvedValue(null);

    render(<McpServerExposeSection />);

    await waitFor(() => {
      expect(screen.getByText(/not available in this build/)).toBeInTheDocument();
    });
    expect(screen.queryByTestId('mcp-readonly-note')).not.toBeInTheDocument();
    expect(screen.queryByTestId('mcp-http-panel')).not.toBeInTheDocument();
  });

  it('disables the copy button until the db path resolves', async () => {
    dbPathMock.mockRejectedValue(new Error('no vault'));

    render(<McpServerExposeSection />);

    await waitFor(() => expect(screen.getByTestId('mcp-readonly-note')).toBeInTheDocument());
    expect(screen.getByRole('button', { name: /Copy Claude Desktop config/ })).toBeDisabled();
  });
});

describe('local HTTP endpoint panel', () => {
  it('is off by default and says nothing is listening', async () => {
    render(<McpServerExposeSection />);
    await waitFor(() => expect(screen.getByTestId('mcp-http-status')).toHaveTextContent('Nothing is listening'));
    expect(screen.getByRole('checkbox', { name: 'Enable endpoint' })).not.toBeChecked();
  });

  it('turns on through the backend and shows the URL it listens on', async () => {
    configureMock.mockResolvedValue(ON);
    render(<McpServerExposeSection />);
    const toggle = await screen.findByRole('checkbox', { name: 'Enable endpoint' });

    fireEvent.click(toggle);

    await waitFor(() => expect(configureMock).toHaveBeenCalledWith(true, undefined));
    await waitFor(() =>
      expect(screen.getByTestId('mcp-http-status')).toHaveTextContent('Listening on http://127.0.0.1:47821/mcp'),
    );
  });

  it('reports why it is not running', async () => {
    statusMock.mockResolvedValue({ ...OFF, enabled: true, error: 'Cannot listen on 127.0.0.1:47821: in use' });
    render(<McpServerExposeSection />);
    await waitFor(() => expect(screen.getByTestId('mcp-http-status')).toHaveTextContent('Not running: Cannot listen'));
  });

  it('applies a new port only when it is valid', async () => {
    configureMock.mockResolvedValue({ ...OFF, port: 50000, url: 'http://127.0.0.1:50000/mcp' });
    render(<McpServerExposeSection />);
    const port = await screen.findByDisplayValue('47821');

    fireEvent.change(port, { target: { value: '80' } });
    expect(screen.getByRole('button', { name: 'Apply' })).toBeDisabled();
    expect(screen.getByText(/between 1024 and 65535/)).toBeInTheDocument();

    fireEvent.change(port, { target: { value: '50000' } });
    fireEvent.click(screen.getByRole('button', { name: 'Apply' }));
    await waitFor(() => expect(configureMock).toHaveBeenCalledWith(false, 50000));
  });

  it('shows a new token once, with setup snippets, and forgets it on Done', async () => {
    createMock.mockResolvedValue({
      client: CLIENT,
      token: 'zat_secret_ab12',
      url: OFF.url,
      claudeCodeCommand: 'claude mcp add --transport http zettelagent http://127.0.0.1:47821/mcp --header "Authorization: Bearer zat_secret_ab12"',
      jsonConfig: '{"mcpServers":{}}',
    });
    clientsMock.mockResolvedValueOnce([]).mockResolvedValue([CLIENT]);
    render(<McpServerExposeSection />);

    const name = await screen.findByRole('textbox', { name: 'Client name' });
    expect(screen.getByRole('button', { name: 'Create token' })).toBeDisabled();
    fireEvent.change(name, { target: { value: 'Claude Code' } });
    fireEvent.click(screen.getByRole('checkbox', { name: /Read-only/ }));
    fireEvent.click(screen.getByRole('button', { name: 'Create token' }));

    await waitFor(() => expect(createMock).toHaveBeenCalledWith('Claude Code', true));
    const reveal = await screen.findByTestId('mcp-http-token-reveal');
    expect(within(reveal).getByText('zat_secret_ab12')).toBeInTheDocument();
    expect(within(reveal).getByText(/claude mcp add/)).toBeInTheDocument();
    expect(within(reveal).getByText(/shown only once/)).toBeInTheDocument();
    // The endpoint is off, so say that before the user tries to connect.
    expect(within(reveal).getByText(/endpoint is off/)).toBeInTheDocument();

    await waitFor(() => expect(screen.getAllByTestId('mcp-http-client')).toHaveLength(1));
    fireEvent.click(within(reveal).getByRole('button', { name: 'Done' }));
    expect(screen.queryByTestId('mcp-http-token-reveal')).not.toBeInTheDocument();
    expect(screen.queryByText('zat_secret_ab12')).not.toBeInTheDocument();
    // The list only ever shows the hint.
    expect(screen.getByText('…ab12')).toBeInTheDocument();
  });

  it('revokes only after confirmation', async () => {
    clientsMock.mockResolvedValueOnce([CLIENT]).mockResolvedValue([{ ...CLIENT, revokedAtMs: 1_700_000_100_000 }]);
    revokeMock.mockResolvedValue(undefined);
    render(<McpServerExposeSection />);

    fireEvent.click(await screen.findByRole('button', { name: 'Revoke' }));
    expect(revokeMock).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: 'Confirm revoke' }));

    await waitFor(() => expect(revokeMock).toHaveBeenCalledWith('c1'));
    await waitFor(() => expect(screen.getByText('Revoked')).toBeInTheDocument());
    expect(screen.queryByRole('button', { name: 'Revoke' })).not.toBeInTheDocument();
  });
});
