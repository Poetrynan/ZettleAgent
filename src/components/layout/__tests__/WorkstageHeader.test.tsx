import { render, screen, fireEvent } from '@testing-library/react';
import { describe, it, expect, vi } from 'vitest';
import '@testing-library/jest-dom';

vi.mock('../../../contexts/AppContext', () => ({
  useApp: () => ({ state: { lang: 'zh' } }),
}));

import { WorkstageHeader } from '../WorkstageHeader';

const base = {
  view: 'dashboard' as const,
  viewTitle: '总览',
  toggleSidebar: vi.fn(),
  toggleChat: vi.fn(),
  isSidebarOpen: true,
  isChatOpen: false,
};

describe('WorkstageHeader', () => {
  it('normal views show the sidebar and chat toggles, no Back', () => {
    render(<WorkstageHeader {...base} />);
    expect(screen.getByRole('button', { name: 'Toggle Sidebar' })).toBeInTheDocument();
    expect(screen.queryByTestId('workstage-back')).not.toBeInTheDocument();
    expect(screen.getAllByRole('button').length).toBeGreaterThanOrEqual(3);
  });

  it('full-screen views (Settings) get Back instead of the panel toggles', () => {
    const onBack = vi.fn();
    render(<WorkstageHeader {...base} view="settings" viewTitle="设置" onBack={onBack} />);

    expect(screen.queryByRole('button', { name: 'Toggle Sidebar' })).not.toBeInTheDocument();
    // Only Back and the command center remain: no chat toggle beside a screen
    // that hides the chat.
    expect(screen.getAllByRole('button')).toHaveLength(2);

    fireEvent.click(screen.getByTestId('workstage-back'));
    expect(onBack).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId('workstage-back')).toHaveTextContent('返回');
  });
});
